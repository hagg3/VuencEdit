//! Stage 41.5: the one entry point Materialize and Expand write through, and the writers behind it
//! (plan `TEST WORLDS/big-world-write-plan-2026-11-24.md` §2–3).
//!
//! [`write_new_world`] picks the first writer whose preconditions hold:
//!
//! | Writer | When | Disk cost |
//! |---|---|---|
//! | **`.emod` append** ([`emod_append`], 41.7a) | the output name is `.emod`, the session is an `.emod` (staged or native) and nothing is owed to it | the new columns, compressed (+ the source `.emod` where it can't be cloned) |
//! | **clone + append** ([`prepare_base`] + [`append_to`], 41.5a) | macOS, the world is the `MAP_SHARED` mapping of its staged temp, and `clonefile(temp → <out>.savetmp)` succeeds | the new chunks + creature block + directory + trailer |
//! | **copy + append** ([`sparse_copy`] then the same steps, 41.5b) | as clone, but the clone failed (another volume, Windows, Linux) | the temp's *allocated* size + the new chunks |
//! | **stream** (`rebuild::rebuild_to_file`) | anything else: a native `.emod` arena, `MAP_PRIVATE` | the output's non-zero pages (zero runs are seeked over, never written) |
//!
//! **`.emod` append copies the user's `.emod` and appends to it.** The world must be clean (saved),
//! so the user's file *is* the open world and staged and native sessions share one rule; it is
//! identified as ⌘S identifies it (size + last COMMIT), cloned (else copied), cut at its truncation
//! point (a torn tail is dropped), then the new columns go on as ordinary `COLUMN` batches of
//! about [`BATCH_BYTES`] raw each, encoded on the rayon thread that generated them. A Classic fill
//! adds one `WORLD_HEADER` (the store's own, with the seed and its `EMG1` mirror) in the first
//! batch; never a `GENERATOR` record. Old records are copied verbatim, never re-encoded or
//! compacted, and no world byte is read (so no msync).
//!
//! **Clone + append keeps every old chunk where it was.** The output is the source temp cut at its
//! creature block, then the new chunks, the creature block, a directory naming every old chunk at
//! its original `u64` offset and the new ones after it, and the trailer (`file_tail()`, never the
//! temp's own). So, unlike the stream writer, dead space and file order are kept, a mid-file
//! short-span chunk keeps its neighbour as its barrier, and two coordinates aliasing one offset stay
//! aliased: every old chunk reads exactly as it does in the open world. The one place it differs
//! from the source file is a last chunk the old directory cut short: its window up to `chunk_size`
//! is zeroed (where it read nothing, it now reads zeros, as the stream writer's padding gives).
//!
//! Invariants both writers keep: the caller holds the **read** guard and nothing here re-locks;
//! only `<out>.savetmp` is written (removed on `Err` by `with_staged_output`, so a cancel leaves
//! nothing), never the source temp (a clone is copy-on-write) or the user's file; the header's
//! seed and `EMG1` mirror are patched only together.

use rayon::prelude::*;
use std::fs;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use eden_format::emod::{Codec, Codecs, EncodedColumn, ReadStatus, RecordType, Store, EDEN_HEADER_LEN, RECORD_HEADER_LEN};
use eden_format::generator::{encode_mirror, ClassicGen, MIRROR_LEN};

use super::rebuild::{rebuild_to_file, RebuildResult};
use crate::{creature_block_range, emod, encode_dir_entry, ensure_room_for, with_staged_output, LoadedWorld};

/// New chunks generated per parallel batch are sized to about this many bytes.
const BATCH_BYTES: usize = 32 << 20;
/// Where the `EMG1` mirror sits in the header (`reserved[0..36]`).
pub(crate) const MIRROR_OFF: usize = 152;
/// The least time between two progress reports (41.3).
const PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_millis(100);
/// The error a cancel comes back as.
pub(crate) const CANCELLED: &str = "Cancelled";

/// What a write is doing, for the dialog's progress line (41.5a; 41.3 guessed it from the count).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    /// The stream writer re-writing the old chunks (41.5b: the copy writer copying the temp).
    Copying,
    /// New chunks being generated and written.
    Generating,
    /// The creature block, directory and trailer: brief, reported once at 100 %.
    Finishing,
}

impl Phase {
    /// The frontend's phase string. Finishing reads as Generating: it lasts a moment, and the
    /// dialogs know only "Copying world" / "Generating" / "Opening new world" (plan §5).
    pub(crate) fn label(self) -> &'static str {
        match self {
            Phase::Copying => "Copying world",
            Phase::Generating | Phase::Finishing => "Generating",
        }
    }
}

/// Which writer ran (logged; tests read it back through [`last_writer`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Writer {
    /// `.emod` in → `.emod` out by append (41.7a).
    Emod,
    Clone,
    Copy,
    Stream,
}

impl Writer {
    fn name(self) -> &'static str {
        match self {
            Writer::Emod => "emod",
            Writer::Clone => "clone",
            Writer::Copy => "copy",
            Writer::Stream => "stream",
        }
    }
}

/// The `.emod` writer's refusal for a world with unsaved changes (the dialog asks first, 41.7b).
pub(crate) const SAVE_FIRST: &str = "Save your changes first.";

/// What [`prepare_base`] left at `tmp`.
enum Base<'a> {
    /// Preconditions unmet: the stream writer runs.
    None,
    /// `tmp` is a clone of the msynced temp.
    Cloned,
    /// Preconditions met but the clone failed: copy this (msynced) temp to `tmp`.
    Copy(&'a Path),
}

/// What the writers need from `WorldState`, and nothing else (plan §2).
#[derive(Clone, Copy, Default)]
pub(crate) struct WriteCtx<'a> {
    /// The staged temp `world.bytes` is a `MAP_SHARED` mapping of (`ws.temp_path` while
    /// `ws.temp_shared`): after an msync it holds the world's bytes, edits included.
    pub(crate) temp: Option<&'a Path>,
    /// The `.emod` the world was opened from, staged or native (41.7a: the `.emod` writer's source).
    pub(crate) emod: Option<&'a emod::EmodSession>,
    /// Nothing is owed to the world's file: no dirty chunk, header or trailer, and no adopted
    /// sidecars waiting to be written in. Only then is the user's `.emod` the open world.
    pub(crate) clean: bool,
}

impl<'a> WriteCtx<'a> {
    pub(crate) fn of(ws: &'a crate::WorldState) -> Self {
        let d = &ws.dirty;
        WriteCtx {
            temp: if ws.temp_shared { ws.temp_path.as_deref() } else { None },
            emod: ws.emod.as_ref(),
            clean: d.since_disk.is_empty() && !d.header_disk && !d.trailer_disk && !d.trailer_adopt_pending,
        }
    }
}

/// Rate-limited progress: `tick` reports at most every [`PROGRESS_EVERY`], `now` always.
struct Progress<F> {
    f: F,
    last: std::time::Instant,
}

impl<F: FnMut(usize, usize, Phase)> Progress<F> {
    fn new(f: F) -> Self {
        Progress { f, last: std::time::Instant::now() }
    }
    fn now(&mut self, done: usize, total: usize, phase: Phase) {
        (self.f)(done, total, phase);
        self.last = std::time::Instant::now();
    }
    fn tick(&mut self, done: usize, total: usize, phase: Phase) {
        if self.last.elapsed() >= PROGRESS_EVERY {
            self.now(done, total, phase);
        }
    }
}

/// The coordinates of `to_add` the world doesn't already have, sorted and de-duplicated: existing
/// chunks always win.
fn new_coords(world: &LoadedWorld, to_add: &[(i32, i32)]) -> Vec<(i32, i32)> {
    let mut new: Vec<(i32, i32)> = to_add.iter().copied().filter(|k| !world.chunk_map.contains_key(k)).collect();
    new.sort_unstable();
    new.dedup();
    new
}

/// Writes `world`'s chunks plus every coordinate of `to_add` it doesn't already have to
/// `output_path`, through the first writer whose preconditions hold (module doc). `fill(cx, cy,
/// zeroed chunk)` returns `false` to skip a coordinate (nothing is written for it). `gen` patches
/// the header: its seed into `level_seed` and its mirror into bytes 152..188. `cancelled` is polled
/// between chunks; `on_progress(done, total, phase)` is rate-limited, with a report at the start,
/// at each phase change and at the end.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_new_world(
    ctx: &WriteCtx<'_>,
    output_path: &str,
    world: &LoadedWorld,
    to_add: &[(i32, i32)],
    fill: impl Fn(i32, i32, &mut [u8]) -> bool + Sync,
    gen: Option<&ClassicGen>,
    mut cancelled: impl FnMut() -> bool,
    on_progress: impl FnMut(usize, usize, Phase),
) -> Result<RebuildResult, String> {
    // Only the `.emod` writer goes under a `*.emod` name; the others write `.eden` bytes, which
    // never do (26 §2.2).
    if emod::is_emod_path(Path::new(output_path)) {
        let Some(session) = ctx.emod else { return Err("Choose a .eden name for the new world file.".into()) };
        return write_emod(ctx, session, output_path, world, to_add, &fill, gen, cancelled, on_progress);
    }
    let new = new_coords(world, to_add);
    let t0 = std::time::Instant::now();
    let (r, writer) = with_staged_output(output_path, |tmp| {
        let tmp = Path::new(tmp);
        let base = prepare_base(ctx, world, tmp)?;
        let writer = match base {
            Base::Cloned => Writer::Clone,
            Base::Copy(_) => Writer::Copy,
            Base::None => Writer::Stream,
        };
        #[cfg(test)]
        LAST_WRITER.with(|w| w.set(Some(writer)));
        let chunk = world.chunk_size as u64;
        match base {
            Base::None => rebuild_to_file(&tmp.to_string_lossy(), world, &new, &fill, gen, cancelled, on_progress),
            Base::Cloned => {
                // One bar in bytes: nothing copied, then the new chunks.
                let mut progress = Progress::new(on_progress);
                append_to(tmp, world, &new, &fill, gen, &mut cancelled, &mut progress, 0)
            }
            Base::Copy(temp) => {
                let mut progress = Progress::new(on_progress);
                let len = fs::metadata(temp).map_err(|e| format!("Cannot read working copy: {e}"))?.len();
                let total = (len + new.len() as u64 * chunk) as usize;
                progress.now(0, total, Phase::Copying);
                sparse_copy(temp, tmp, &mut cancelled, |d, _| progress.tick(d as usize, total, Phase::Copying))?;
                append_to(tmp, world, &new, &fill, gen, &mut cancelled, &mut progress, len)
            }
        }
        .map(|r| (r, writer))
    })?;
    crate::timing_log!(
        "[MATERIALIZE] writer={} added {} of {} new, {} chunks in all, {} ms",
        writer.name(), r.chunks_added, new.len(), r.total_chunks, t0.elapsed().as_millis(),
    );
    Ok(r)
}

/// The temp a clone or copy writer can start from: `world` is the mapping of `ctx.temp` and the
/// file is the mapping's length. The one precondition check, shared by [`prepare_base`] and
/// [`expected_writer`].
fn base_temp<'a>(ctx: &WriteCtx<'a>, world: &LoadedWorld) -> Option<&'a Path> {
    let (temp, mmap) = (ctx.temp?, world.bytes.as_mapped()?);
    fs::metadata(temp).ok().filter(|m| m.len() == mmap.len() as u64).map(|_| temp)
}

/// The writer that will *probably* run, for the size hint (41.5c): the stream writer when no
/// temp base exists; otherwise the clone when this is macOS and `near` (the open file, where the
/// save picker starts) is on the temp's volume; otherwise the copy. Only a guess: the user may
/// pick another drive, and `clonefile` may still fail. [`prepare_base`] decides for real.
pub(crate) fn expected_writer(ctx: &WriteCtx<'_>, world: &LoadedWorld, near: Option<&Path>) -> Writer {
    let Some(temp) = base_temp(ctx, world) else { return Writer::Stream };
    if cfg!(target_os = "macos") && same_volume(temp, near) {
        Writer::Clone
    } else {
        Writer::Copy
    }
}

/// Whether `a` and the directory holding `b` share a device. `false` when either can't be read.
pub(crate) fn same_volume(a: &Path, b: Option<&Path>) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let dir = b.and_then(|b| b.parent()).map(|d| if d.as_os_str().is_empty() { Path::new(".") } else { d });
        match (fs::metadata(a), dir.map(fs::metadata)) {
            (Ok(x), Some(Ok(y))) => x.dev() == y.dev(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        false
    }
}

/// What the temp occupies on disk (`st_blocks * 512` on unix), for the copy writer's size hint.
pub(crate) fn temp_allocated(temp: &Path) -> Option<u64> {
    fs::metadata(temp).ok().map(|m| allocated_bytes(&m))
}

/// Clone / copy + append's first steps (plan §3.2): when the world is the shared mapping of
/// `ctx.temp` (same length), msync it so the temp holds every unsaved edit, then `clonefile` it to
/// `tmp`. [`Base::None`]: preconditions unmet (stream). [`Base::Copy`]: they hold but the clone
/// failed (another volume, not APFS, not macOS), so the caller sparse-copies. `Err`: the msync failed.
fn prepare_base<'a>(ctx: &WriteCtx<'a>, world: &LoadedWorld, tmp: &Path) -> Result<Base<'a>, String> {
    let Some(temp) = base_temp(ctx, world) else { return Ok(Base::None) };
    let mmap = world.bytes.as_mapped().expect("base_temp checked the mapping");
    #[cfg(test)]
    if FORCE_STREAM.with(|c| c.get()) {
        return Ok(Base::None);
    }
    // Under the caller's read guard no edit lands between this flush and the clone or copy (the
    // `atomic_copy_from_temp` argument, 18.11).
    mmap.flush().map_err(|e| format!("Failed to flush working copy: {e}"))?;
    #[cfg(test)]
    if NO_CLONE.with(|c| c.get()) {
        return Ok(Base::Copy(temp));
    }
    let _ = fs::remove_file(tmp); // clonefile fails onto an existing destination
    Ok(if clonefile(temp, tmp) { Base::Cloned } else { Base::Copy(temp) })
}

/// Marks `f` sparse on Windows, where NTFS otherwise fills a seek past the end with real zeros.
/// Failing to set it is not an error: the file is just dense. A no-op elsewhere (holes are free).
#[cfg(windows)]
pub(crate) fn set_sparse(f: &fs::File) {
    use std::os::windows::io::AsRawHandle;
    // kernel32 is already linked by std; declared directly as `free_space_bytes` does.
    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            hDevice: *mut std::ffi::c_void,
            dwIoControlCode: u32,
            lpInBuffer: *mut std::ffi::c_void,
            nInBufferSize: u32,
            lpOutBuffer: *mut std::ffi::c_void,
            nOutBufferSize: u32,
            lpBytesReturned: *mut u32,
            lpOverlapped: *mut std::ffi::c_void,
        ) -> i32;
    }
    // CTL_CODE(FILE_DEVICE_FILE_SYSTEM = 9, 49, METHOD_BUFFERED, FILE_ANY_ACCESS); with no input
    // buffer the flag is set.
    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    let mut returned = 0u32;
    // SAFETY: `f` is a live handle; every pointer is null or `returned`, as the call allows.
    unsafe {
        DeviceIoControl(
            f.as_raw_handle() as *mut _, FSCTL_SET_SPARSE, std::ptr::null_mut(), 0,
            std::ptr::null_mut(), 0, &mut returned, std::ptr::null_mut(),
        );
    }
}

#[cfg(not(windows))]
pub(crate) fn set_sparse(_: &fs::File) {}

/// What `meta`'s file really occupies on disk: `st_blocks * 512` on unix (a sparse temp is far
/// smaller than its length), the length elsewhere.
fn allocated_bytes(meta: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.blocks() * 512
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
}

/// Reads until `buf` is full or EOF; returns the bytes read.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Copies `src` to `dst` keeping its holes (41.5b): 1 MB reads, and each 64 KB piece that is all
/// zero is seeked over instead of written; `set_len` at the end gives a trailing hole its length.
/// `dst` is created or truncated, `src` is only read. Room is checked against `src`'s *allocated*
/// size. `progress(bytes_done, len)` runs after every MB; `cancelled` is polled at the same
/// points (well inside 8 MB). Returns the length.
pub(crate) fn sparse_copy(
    src: &Path,
    dst: &Path,
    cancelled: &mut impl FnMut() -> bool,
    mut progress: impl FnMut(u64, u64),
) -> Result<u64, String> {
    const READ: usize = 1 << 20;
    const PIECE: usize = 64 << 10;
    let werr = |e: std::io::Error| format!("Write error: {e}");
    let mut r = fs::File::open(src).map_err(|e| format!("Cannot read working copy: {e}"))?;
    let meta = r.metadata().map_err(|e| format!("Cannot read working copy: {e}"))?;
    let len = meta.len();
    ensure_room_for(dst, allocated_bytes(&meta)).map_err(|e| e.to_string())?;
    let mut w = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dst)
        .map_err(|e| format!("Cannot create output file: {e}"))?;
    set_sparse(&w);
    let mut buf = vec![0u8; READ];
    let mut done = 0u64;
    loop {
        if cancelled() {
            return Err(CANCELLED.into());
        }
        let n = read_full(&mut r, &mut buf).map_err(|e| format!("Read error: {e}"))?;
        if n == 0 {
            break;
        }
        for piece in buf[..n].chunks(PIECE) {
            if piece.iter().all(|&b| b == 0) {
                w.seek(SeekFrom::Current(piece.len() as i64)).map_err(werr)?;
            } else {
                w.write_all(piece).map_err(werr)?;
            }
        }
        done += n as u64;
        progress(done, len);
    }
    w.set_len(len).map_err(werr)?;
    Ok(len)
}

/// An APFS copy-on-write clone of `src` at `dst` (no time, no disk until either diverges).
#[cfg(target_os = "macos")]
fn clonefile(src: &Path, dst: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let (Ok(s), Ok(d)) = (std::ffi::CString::new(src.as_os_str().as_bytes()), std::ffi::CString::new(dst.as_os_str().as_bytes()))
    else {
        return false;
    };
    // SAFETY: both are NUL-terminated paths that outlive the call.
    unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 0) == 0 }
}

#[cfg(not(target_os = "macos"))]
fn clonefile(_: &Path, _: &Path) -> bool {
    false
}

/// Generates `new` (sorted) a parallel batch at a time ([`BATCH_BYTES`]; rayon over pure `fill`
/// calls, nothing re-locks) and hands each coordinate to `put` in order, with its bytes or `None`
/// where `fill` declined it. `cancelled` is polled before every batch and every chunk, so a
/// cancel waits for at most the batch in flight. Shared by every writer (plan §3.2 step 5).
pub(crate) fn generate_batches(
    new: &[(i32, i32)],
    chunk_size: usize,
    fill: &(impl Fn(i32, i32, &mut [u8]) -> bool + Sync),
    cancelled: &mut impl FnMut() -> bool,
    mut put: impl FnMut((i32, i32), Option<&[u8]>) -> Result<(), String>,
) -> Result<(), String> {
    generate_batches_with(new, chunk_size, fill, || (), |_, b| b, cancelled, |k, b| put(k, b.as_deref()))
}

/// [`generate_batches`] with a per-thread step: each generated chunk goes through `map` on the
/// rayon thread that made it, with that thread's own state from `init` (rayon's `map_init`), and
/// `put` gets what `map` returned. The `.emod` writer encodes there (one `Codecs` per thread), so a
/// batch's raw chunks never all sit in RAM beside their encodings.
#[allow(clippy::too_many_arguments)]
pub(crate) fn generate_batches_with<S, R: Send>(
    new: &[(i32, i32)],
    chunk_size: usize,
    fill: &(impl Fn(i32, i32, &mut [u8]) -> bool + Sync),
    init: impl Fn() -> S + Sync + Send,
    map: impl Fn(&mut S, Vec<u8>) -> R + Sync + Send,
    cancelled: &mut impl FnMut() -> bool,
    mut put: impl FnMut((i32, i32), Option<R>) -> Result<(), String>,
) -> Result<(), String> {
    let per_batch = (BATCH_BYTES / chunk_size).max(1);
    for batch in new.chunks(per_batch) {
        if cancelled() {
            return Err(CANCELLED.into());
        }
        let chunks: Vec<Option<R>> = batch
            .par_iter()
            .map_init(&init, |s, &(cx, cy)| {
                let mut b = vec![0u8; chunk_size];
                fill(cx, cy, &mut b).then(|| map(s, b))
            })
            .collect();
        for (&k, r) in batch.iter().zip(chunks) {
            if cancelled() {
                return Err(CANCELLED.into());
            }
            put(k, r)?;
        }
    }
    Ok(())
}

/// Patches the header of a written world at `f`: the directory offset (32..40) and, for a Classic
/// fill, `g`'s seed (0..4) and its mirror (152..188), always together.
pub(crate) fn patch_header(f: &mut fs::File, dir_off: u64, gen: Option<&ClassicGen>) -> Result<(), String> {
    let perr = |e: std::io::Error| format!("Patch error: {e}");
    f.seek(SeekFrom::Start(32)).map_err(perr)?;
    f.write_all(&dir_off.to_le_bytes()).map_err(perr)?;
    if let Some(g) = gen {
        f.seek(SeekFrom::Start(0)).map_err(perr)?;
        f.write_all(&g.seed.to_le_bytes()).map_err(perr)?;
        let mirror = encode_mirror(g);
        debug_assert_eq!(mirror.len(), MIRROR_LEN);
        f.seek(SeekFrom::Start(MIRROR_OFF as u64)).map_err(perr)?;
        f.write_all(&mirror).map_err(perr)?;
    }
    Ok(())
}

/// The shared tail of clone and copy + append, after [`prepare_base`] / [`sparse_copy`] made `tmp`
/// a copy of the msynced temp (plan §3.2 steps 3–7): cut at the creature block, zero a last chunk's
/// window the old directory cut short, append the new chunks, the creature block, the directory
/// (old chunks at their original offsets) and the trailer, then patch the header. Offsets are `u64`
/// end to end. Progress is in bytes: `base` already copied, then `chunk_size` per new chunk.
#[allow(clippy::too_many_arguments)]
fn append_to<F: FnMut(usize, usize, Phase)>(
    tmp: &Path,
    world: &LoadedWorld,
    new: &[(i32, i32)],
    fill: &(impl Fn(i32, i32, &mut [u8]) -> bool + Sync),
    gen: Option<&ClassicGen>,
    cancelled: &mut impl FnMut() -> bool,
    progress: &mut Progress<F>,
    base: u64,
) -> Result<RebuildResult, String> {
    let werr = |e: std::io::Error| format!("Write error: {e}");
    let mmap = world.bytes.as_mapped().ok_or("clone + append needs a mapped world")?;
    let chunk_size = world.chunk_size as u64;
    let total = (base + new.len() as u64 * chunk_size) as usize;
    progress.now(base as usize, total, Phase::Generating);

    // `cut`: the end of the highest chunk's full window, where the creature block (if any) starts
    // and new chunks will go. `live_end`: the end of what any old chunk actually owns.
    let (cut, cb_end) = creature_block_range(world);
    let live_end = world.chunk_map.keys().filter_map(|&(cx, cy)| world.chunk_range(cx, cy)).map(|(_, e)| e).max().unwrap_or(192);
    let tail = world.file_tail();
    let mut old: Vec<((i32, i32), u64)> = world.chunk_map.iter().map(|(&k, &a)| (k, a as u64)).collect();
    old.sort_unstable();

    let appended = new.len() as u64 * chunk_size
        + (cb_end - cut) as u64
        + ((old.len() + new.len()) * 16) as u64
        + tail.len() as u64;
    ensure_room_for(tmp, appended).map_err(|e| e.to_string())?;

    let mut f = fs::OpenOptions::new().write(true).open(tmp).map_err(|e| format!("Cannot open output file: {e}"))?;
    let len = f.metadata().map_err(werr)?.len();
    f.set_len(cut as u64).map_err(werr)?;
    // A last chunk cut short by the old directory: zero the rest of its window, so it reads zeros
    // where the directory was (what the stream writer's padding gives). Past the old EOF `set_len`
    // already reads zeros, so only the part inside it is written.
    let zero_end = (cut as u64).min(len);
    if (live_end as u64) < zero_end {
        f.seek(SeekFrom::Start(live_end as u64)).map_err(werr)?;
        f.write_all(&vec![0u8; (zero_end - live_end as u64) as usize]).map_err(werr)?;
    }

    f.seek(SeekFrom::Start(cut as u64)).map_err(werr)?;
    let mut w = BufWriter::with_capacity(4 << 20, f);
    let mut cur = cut as u64;
    let mut dir_new: Vec<((i32, i32), u64)> = Vec::with_capacity(new.len());
    let mut done = 0usize;
    generate_batches(new, world.chunk_size, fill, cancelled, |k, b| {
        if let Some(b) = b {
            w.write_all(b).map_err(werr)?;
            dir_new.push((k, cur));
            cur += chunk_size;
        }
        done += 1;
        progress.tick((base + done as u64 * chunk_size) as usize, total, Phase::Generating);
        Ok(())
    })?;
    progress.now(total, total, Phase::Finishing);

    // The creature block sits directly after the highest chunk, so the creature-gap detector sees
    // the same gap it saw in the source; then the directory and the trailer.
    w.write_all(&mmap[cut..cb_end]).map_err(werr)?;
    let dir_off = cur + (cb_end - cut) as u64;
    for &((cx, cy), off) in old.iter().chain(&dir_new) {
        w.write_all(&encode_dir_entry(cx, cy, off)).map_err(werr)?;
    }
    w.write_all(&tail).map_err(werr)?;
    let mut f = w.into_inner().map_err(|e| format!("Flush error: {e}"))?;
    patch_header(&mut f, dir_off, gen)?;
    f.sync_all().map_err(werr)?;

    Ok(RebuildResult { chunks_added: dir_new.len() as u32, total_chunks: (old.len() + dir_new.len()) as u32 })
}

/// The `.emod` writer's refusal for a source another program changed since the world opened.
fn emod_changed(src: &Path) -> String {
    let name = src.file_name().map_or_else(|| src.display().to_string(), |n| n.to_string_lossy().into_owned());
    format!("{name} was changed by another program since VuencEdit opened it. Reopen it, then try again.")
}

/// The `.emod` writer's refusal for a store whose height isn't the open world's.
const EMOD_HEIGHT_MISMATCH: &str = "The open world doesn't match its .emod file's height; choose .eden output.";

/// Path 1 (41.7a, plan §6): the preconditions [`emod_append`] can check before writing anything,
/// then the append through `with_staged_output`, logged like the other writers.
#[allow(clippy::too_many_arguments)]
fn write_emod(
    ctx: &WriteCtx<'_>,
    session: &emod::EmodSession,
    output_path: &str,
    world: &LoadedWorld,
    to_add: &[(i32, i32)],
    fill: &(impl Fn(i32, i32, &mut [u8]) -> bool + Sync),
    gen: Option<&ClassicGen>,
    mut cancelled: impl FnMut() -> bool,
    on_progress: impl FnMut(usize, usize, Phase),
) -> Result<RebuildResult, String> {
    if !ctx.clean {
        return Err(SAVE_FIRST.into());
    }
    let src = session.path.as_path();
    if emod::same_file(src, Path::new(output_path)) {
        return Err("That is the file you currently have open. Choose a different name for the new world.".into());
    }
    if world.num_bands != session.bands as usize {
        return Err(EMOD_HEIGHT_MISMATCH.into());
    }
    // The cheap half of ⌘S's identity check; the copy's last COMMIT is the other (in `emod_append`).
    let disk_len = fs::metadata(src).map_err(|e| format!("Failed to read the .emod file: {e}"))?.len();
    if disk_len != session.len {
        return Err(emod_changed(src));
    }
    let new = new_coords(world, to_add);
    let t0 = std::time::Instant::now();
    #[cfg(test)]
    LAST_WRITER.with(|w| w.set(Some(Writer::Emod)));
    let mut progress = Progress::new(on_progress);
    let r = with_staged_output(output_path, |tmp| {
        emod_append(session, Path::new(tmp), world.chunk_size, &new, fill, gen, &mut cancelled, &mut progress)
    })?;
    crate::timing_log!(
        "[MATERIALIZE] writer={} added {} of {} new, {} columns in all, {} ms",
        Writer::Emod.name(), r.chunks_added, new.len(), r.total_chunks, t0.elapsed().as_millis(),
    );
    Ok(r)
}

/// `.emod` in → `.emod` out by append (41.7a, plan §6.2) into `tmp` (`<out>.savetmp`, removed on
/// `Err` by the caller's `with_staged_output`):
///
/// 1. clone the user's `.emod` to `tmp` (else [`sparse_copy`] it);
/// 2. open the copy read-write and check it is the state the session identified (size + last
///    COMMIT, as ⌘S's step 1) and the world's height; cut a torn or uncommitted tail at the
///    truncation point and reopen;
/// 3. generate `new` (sorted, none the world has) through [`generate_batches_with`], encoding each
///    column on the thread that made it, and commit a batch per [`BATCH_BYTES`] of raw columns, so
///    RAM stays one batch and a crash mid-write leaves the copy at its last commit;
/// 4. a Classic fill (`gen`) puts the store's `WORLD_HEADER` back in the first batch with the seed
///    at 0..4 and its `EMG1` mirror at 152..188, together (never a `GENERATOR` record); Flat and
///    Template fills leave the header alone.
///
/// Old records are never re-encoded: they are the copied bytes. Each `commit` fsyncs.
#[allow(clippy::too_many_arguments)]
fn emod_append<F: FnMut(usize, usize, Phase)>(
    session: &emod::EmodSession,
    tmp: &Path,
    chunk_size: usize,
    new: &[(i32, i32)],
    fill: &(impl Fn(i32, i32, &mut [u8]) -> bool + Sync),
    gen: Option<&ClassicGen>,
    cancelled: &mut impl FnMut() -> bool,
    progress: &mut Progress<F>,
) -> Result<RebuildResult, String> {
    let src = session.path.as_path();
    let serr = |e: eden_format::emod::Error| format!("Failed to write the new .emod file: {e}");
    progress.now(0, new.len(), Phase::Generating);

    // 1. Clone (instant, no disk) or copy (the 36 MB `.emod`, not a world-sized image).
    let _ = fs::remove_file(tmp);
    #[cfg(test)]
    let clone_ok = !NO_CLONE.with(|c| c.get()) && clonefile(src, tmp);
    #[cfg(not(test))]
    let clone_ok = clonefile(src, tmp);
    if !clone_ok {
        sparse_copy(src, tmp, cancelled, |_, _| {})?;
    }

    // 2. The copy is the state we identified; drop a torn tail.
    let mut store = Store::open_rw(tmp).map_err(serr)?;
    if store.file_size() != session.len || store.last_commit() != session.last_commit {
        return Err(emod_changed(src));
    }
    if store.bands() != session.bands || store.column_len() != chunk_size {
        return Err(EMOD_HEIGHT_MISMATCH.into());
    }
    if store.truncation_point() < store.file_size() {
        let cut = store.truncation_point();
        drop(store);
        let f = fs::OpenOptions::new().write(true).open(tmp).map_err(|e| format!("Cannot open output file: {e}"))?;
        f.set_len(cut).map_err(|e| format!("Write error: {e}"))?;
        drop(f);
        store = Store::open_rw(tmp).map_err(serr)?;
        if store.last_commit() != session.last_commit {
            return Err(emod_changed(src));
        }
    }

    // 4. The Classic header, before anything is generated (a store without a readable one refuses).
    let mut header = match gen {
        None => None,
        Some(g) => {
            let h = match store.read_record(RecordType::WorldHeader).map_err(serr)? {
                (ReadStatus::Ok | ReadStatus::Fallback, h) if h.len() == EDEN_HEADER_LEN => h,
                _ => return Err("This .emod file's world header can't be read, so its seed can't be set.".into()),
            };
            let mut p = h.clone();
            p[0..4].copy_from_slice(&g.seed.to_le_bytes());
            let mirror = encode_mirror(g);
            debug_assert_eq!(mirror.len(), MIRROR_LEN);
            p[MIRROR_OFF..MIRROR_OFF + MIRROR_LEN].copy_from_slice(&mirror);
            (p != h).then_some(p)
        }
    };

    // 3. The new columns, a committed batch at a time. A column the store already holds is never
    // written over (the world is clean, so there are none, but the store is the truth here).
    let new: Vec<(i32, i32)> = new.iter().copied().filter(|&(x, z)| !store.has_column(x, z)).collect();
    let (bands, codec) = (store.bands() as usize, store.codec());
    let per_batch = (BATCH_BYTES / chunk_size).max(1);
    let mut batches: Vec<&[(i32, i32)]> = new.chunks(per_batch).collect();
    if batches.is_empty() && header.is_some() {
        batches.push(&[]);
    }
    let total = new.len();
    let (mut done, mut added) = (0usize, 0u32);
    for batch in batches {
        store.begin_batch();
        let mut bytes = 0u64;
        if let Some(h) = header.take() {
            bytes += h.len() as u64;
            store.put_record(RecordType::WorldHeader, &h).map_err(serr)?;
        }
        generate_batches_with(
            batch,
            chunk_size,
            fill,
            Codecs::new,
            |codecs, col| EncodedColumn::encode(&col, bands, codec, codecs).map_err(serr),
            cancelled,
            |(x, z), enc| {
                if let Some(enc) = enc {
                    let enc = enc?;
                    bytes += enc.payload.len() as u64 + RECORD_HEADER_LEN + 8;
                    store.put_encoded_column(x, z, &enc).map_err(serr)?;
                    added += 1;
                }
                done += 1;
                progress.tick(done, total, Phase::Generating);
                Ok(())
            },
        )?;
        if store.batch_len() > 0 {
            if cancelled() {
                return Err(CANCELLED.into());
            }
            ensure_room_for(tmp, bytes + 4096).map_err(|e| e.to_string())?;
            store.commit().map_err(serr)?;
        }
    }
    progress.now(total, total, Phase::Finishing);
    Ok(RebuildResult { chunks_added: added, total_chunks: store.column_count() as u32 })
}

/// What [`emod_append`] will probably add to disk (plan §6.4, for the size line): up to
/// [`ESTIMATE_SAMPLES`] of `new` (evenly spread) generated with `fill` and encoded on the calling
/// thread, extrapolated × 1.1, plus each record's header and 4 KB per batch for `SUMMARY` and
/// `COMMIT`. `src_len`: the source `.emod`'s size when a clone isn't expected (the copy costs it),
/// `None` when it is. Measured (41.7a): ~1 ms a sampled 256z Classic column, all in.
pub(crate) fn emod_append_estimate(
    new: &[(i32, i32)],
    chunk_size: usize,
    fill: &impl Fn(i32, i32, &mut [u8]) -> bool,
    src_len: Option<u64>,
) -> u64 {
    let n = new.len();
    let bands = chunk_size / eden_format::emod::BAND;
    let k = n.min(ESTIMATE_SAMPLES);
    let mut codecs = Codecs::new();
    let mut buf = vec![0u8; chunk_size];
    let mut sampled = 0u64;
    for i in 0..k {
        let (cx, cy) = new[i * n / k];
        buf.fill(0);
        if fill(cx, cy, &mut buf) {
            let p = EncodedColumn::encode(&buf, bands, Codec::Zstd, &mut codecs).map_or(chunk_size, |e| e.payload.len());
            sampled += p as u64 + RECORD_HEADER_LEN + 8;
        }
    }
    let columns = if k == 0 { 0 } else { (sampled as f64 * n as f64 / k as f64 * 1.1) as u64 };
    let batches = n.div_ceil((BATCH_BYTES / chunk_size).max(1)).max(1) as u64;
    columns + batches * 4096 + src_len.unwrap_or(0)
}

/// How many new columns [`emod_append_estimate`] encodes.
pub(crate) const ESTIMATE_SAMPLES: usize = 64;

#[cfg(test)]
thread_local! {
    /// The writer the last [`write_new_world`] on this thread chose (set before it runs, so a
    /// cancelled or failed write records it too).
    static LAST_WRITER: std::cell::Cell<Option<Writer>> = const { std::cell::Cell::new(None) };
    /// Test hook: make the clone fail, as on another volume: [`prepare_base`] answers [`Base::Copy`].
    pub(crate) static NO_CLONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test hook: make the clone + append preconditions fail, so the stream writer runs.
    pub(crate) static FORCE_STREAM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The writer the last [`write_new_world`] on this thread ran (tests).
#[cfg(test)]
pub(crate) fn last_writer() -> Option<Writer> {
    LAST_WRITER.with(|w| w.take())
}
