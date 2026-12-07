// `colors` now lives in the shared `voxel-core` crate (plan PR-C). Re-exported under its old
// path so every `crate::colors::…` / `use colors::*` call site is unchanged.
pub(crate) use voxel_core::colors;
// The `VoxelView` abstraction and the block-addressing helpers built on it also live in
// `voxel-core` now (plan PR-C). Re-exported unqualified so the ~20 existing call sites — and the
// `impl VoxelView for LoadedWorld` / `for ChunkScratch` below, which stay here because those
// types are app-specific — read exactly as they did before the extraction.
pub(crate) use voxel_core::view::{
    get_block_at, read_block_abs, read_paint_abs, set_block_abs, surface_z,
    surface_z_capped, world_max_z, ViewMeta, VoxelView, VoxelViewMut,
};
// The rest of PR-C: the fluid block family, the shaped-selection footprint, the lamp spatial index
// and the whole 3D/2D render layer are all `voxel-core`'s now, generic over `VoxelView`. Each is
// re-exported under the path its ~200 existing call sites already use; what stayed here is the
// `LoadedWorld`-shaped glue (see `LoadedWorld::meta`, `apply_lamp_delta`, and the `render_*`
// wrappers that wrap a `Raster` back up as a `PixelPatch`).
pub(crate) use voxel_core::blocks::{fluid_base, fluid_level, fluid_type_for};
pub(crate) use voxel_core::lamps::LampIndex;
pub(crate) use voxel_core::mask::SelectionMask;
pub(crate) use voxel_core::render::{self as render, MapStyle, Raster, MAX_LOD};
// Test-only: the geometry/lamp internals this crate's own suite still exercises against a real
// parsed `LoadedWorld` (the crate's tests use a synthetic `VoxelView` instead).
#[cfg(test)]
pub(crate) use voxel_core::geometry::{obj_occludes, LAMP_BLOCK_TYPE};
#[cfg(test)]
pub(crate) use voxel_core::lamps::{scan_chunk_lamps, LampMap};

/// The populated chunks of a world. `VoxelView` deliberately doesn't enumerate chunks (a
/// network-backed world materialises them on demand), so the two whole-world lamp helpers below
/// take the list from the app that has one. Test-only — production builds the index lazily,
/// per-chunk, through `LampIndex::lamps_in_region`.
#[cfg(test)]
fn world_chunk_coords(world: &LoadedWorld) -> Vec<(i32, i32)> {
    world.chunk_map.keys().copied().collect()
}

/// Whole-world lamp scan — the parity oracle `LampIndex::lamps_in_region` is checked against.
#[cfg(test)]
fn build_lamp_index(world: &LoadedWorld) -> LampMap {
    voxel_core::lamps::build_lamp_index(world, &world_chunk_coords(world))
}

/// Force a full rebuild of `index` over every populated chunk of `world`.
#[cfg(test)]
fn lamp_build_now(index: &LampIndex, world: &LoadedWorld) {
    index.build_now(world, &world_chunk_coords(world));
}
mod geometry;
mod ids;
mod journal;
mod mem;
#[cfg(test)]
mod alloc_probe;
mod column_view;
mod emod;
mod emod_native;
mod emod_worlds;
mod network;
mod overview;
mod signs;
mod texturepack;
mod working_set;
mod world;
mod world_arena;
mod world_bytes;
mod worldgen;
pub(crate) use world::*;
pub(crate) use world_bytes::WorldBytes;

use colors::*;
use geometry::*;
use network::*;
use worldgen::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use memmap2::{Mmap, MmapMut, MmapOptions};
use serde::Serialize;
use crate::ids::{BlockId, PaintId, SculptMode};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::{HashMap, HashSet, VecDeque};
use std::borrow::Cow;
use std::fs;
use eden_format::eden::trailer::{self, Trailer};
use std::io::{Seek, SeekFrom, Write};
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Instant;
use tauri::Emitter;

// Lock/render timing instrumentation ([LOAD]/[LOCK]/[SCAN]/[PREVIEW]/[GEOM] lines).
// Debug builds only — release builds stay quiet on stderr.
// `#[macro_export]` (not just textual scope): the `mod` declarations above sit *before* this
// definition, so sibling modules can't see it textually — they call it as `crate::timing_log!`.
#[macro_export]
macro_rules! timing_log {
    ($($arg:tt)*) => { if cfg!(debug_assertions) { eprintln!($($arg)*); } };
}

// ── Raw binary IPC envelope (audit H2) ───────────────────────────────────────
//
// Every payload-carrying command used to serialize its byte buffers as base64 inside a JSON
// object: a +33% size inflation, a full encode pass in Rust, a JSON string the size of the whole
// payload, and a per-byte `atob` loop on the JS main thread. Tauri 2's `InvokeResponseBody::Raw`
// delivers a command's return value straight to JS as an `ArrayBuffer` instead, so none of that
// is needed — the frontend gets a `Uint8Array` view over bytes the webview already owns.
//
// The convention (one framing for every such command, decoded by `decodeEnvelope` in codec.ts):
//
//     [0..4]                u32 LE   header_len
//     [4 .. 4+header_len]   JSON     the scalar fields (dimensions, counts, labels)
//     [4+header_len ..]     raw      the byte buffers, concatenated in declaration order
//
// Multi-buffer payloads (geometry) put the per-buffer lengths in the JSON header so the JS side
// can slice them apart; single-buffer payloads just take the rest of the response.
//
// Payload types opt in by implementing `tauri::ipc::IpcResponse` — which the command macro uses
// for the `Ok` type of a `Result` — so **no command signature changes**: a command still returns
// `Result<PixelPatch, String>` and the framing happens at the IPC boundary.
pub(crate) fn ipc_envelope<H: serde::Serialize>(
    header: &H, bodies: &[&[u8]],
) -> tauri::Result<tauri::ipc::InvokeResponseBody> {
    let mut hdr = serde_json::to_vec(header)?;
    // Pad the header with spaces (JSON ignores trailing whitespace) so the body starts on a 4-byte
    // boundary. Geometry buffers are read on the JS side as `Float32Array` *views* over the response
    // — which requires 4-byte alignment — so without this the decoder would have to copy every
    // vertex stream whenever the header's length happened to be odd.
    while (4 + hdr.len()) % 4 != 0 { hdr.push(b' '); }
    let total = 4 + hdr.len() + bodies.iter().map(|b| b.len()).sum::<usize>();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(hdr.len() as u32).to_le_bytes());
    out.extend_from_slice(&hdr);
    for b in bodies { out.extend_from_slice(b); }
    Ok(tauri::ipc::InvokeResponseBody::Raw(out))
}

/// `ipc_envelope` for the common single-buffer payload, **moving** the body instead of copying it
/// (audit C2). `ipc_envelope` builds a fresh `Vec::with_capacity(total)` and copies every body into
/// it, so a 200 MB pixel payload is live twice in Rust at once, on top of whatever the webview then
/// allocates. Here the framing is spliced onto the front of the body the renderer already produced:
/// the reserve is exact, so there is no reallocation, and peak stays at one copy of the payload.
pub(crate) fn ipc_envelope_one<H: serde::Serialize>(
    header: &H, mut body: Vec<u8>,
) -> tauri::Result<tauri::ipc::InvokeResponseBody> {
    let mut hdr = serde_json::to_vec(header)?;
    while (4 + hdr.len()) % 4 != 0 { hdr.push(b' '); } // 4-byte body alignment — see `ipc_envelope`
    let mut prefix = Vec::with_capacity(4 + hdr.len());
    prefix.extend_from_slice(&(hdr.len() as u32).to_le_bytes());
    prefix.extend_from_slice(&hdr);
    body.reserve_exact(prefix.len());
    body.splice(0..0, prefix);
    Ok(tauri::ipc::InvokeResponseBody::Raw(body))
}

fn is_zip(buf: &[u8]) -> bool {
    buf.starts_with(&[0x50, 0x4B, 0x03, 0x04])
}

fn temp_world_path() -> std::path::PathBuf {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    // pid-scoped (21.14): `sweep_stale_temps` in another instance must be able to tell this file is
    // owned by a live process. The counter keeps two calls in one clock tick apart (macOS's clock
    // is microsecond-grained: two recoveries / stagings at once could otherwise share a name).
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("vuencedit_{}_{ts}_{n}.eden", std::process::id()))
}

/// The staging temp a load is currently writing/parsing (audit C-10 + P-10). Process-global so
/// `exit_cleanup` — which can't see `load_world_inner`'s locals, and skips when a load holds the
/// durability lock — can still delete it on quit. One slot is enough: loads are serialised by
/// `durability_lock`.
static STAGING_TEMP: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

fn staging_slot() -> std::sync::MutexGuard<'static, Option<std::path::PathBuf>> {
    STAGING_TEMP.lock().unwrap_or_else(|p| p.into_inner())
}

/// Owns a freshly named staging temp for the duration of a load: registers it in `STAGING_TEMP`
/// and deletes the file on drop (any `?`/error return) unless `release()` hands it to the world.
struct StagingGuard { path: Option<std::path::PathBuf> }

impl StagingGuard {
    fn new() -> Self {
        let path = temp_world_path();
        *staging_slot() = Some(path.clone());
        StagingGuard { path: Some(path) }
    }
    fn path(&self) -> &std::path::Path { self.path.as_deref().expect("released") }
    /// The load succeeded: the world now owns the temp (`ws.temp_path`). Deregister, don't delete.
    fn release(mut self) -> std::path::PathBuf {
        *staging_slot() = None;
        self.path.take().expect("released")
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            *staging_slot() = None;
            let _ = fs::remove_file(&p);
        }
    }
}

/// `exit_cleanup`'s half: delete a staging temp a quit interrupted mid-load. Best effort (Windows
/// refuses while it is still mapped; the next launch's `sweep_stale_temps` covers that).
fn remove_staging_temp() {
    if let Some(p) = staging_slot().take() { let _ = fs::remove_file(&p); }
}

// ── Multi-instance ownership (21.14) ─────────────────────────────────────────
//
// Design (chosen over `tauri-plugin-single-instance`, which would forbid the dev + release
// side-by-side the owner actually does): ownership by pid, with dead-owner takeover.
//  * Staging temps are named `vuencedit_<pid>_<ts>.eden` / `vuencedit_upload_<pid>_<ts>.gz`; the
//    startup sweep only deletes temps whose pid is dead (or that carry no pid: the pre-21.14 names).
//  * The shared autosave slot in `app_data_dir` is claimed through an `autosave.owner` file holding
//    the owner pid. A live owner keeps it; a second live instance autosaves into its own
//    `instance-<pid>/` subdir instead, so it can neither overwrite nor discard (nor be offered) the
//    first one's sidecars. A dead owner's slot is taken over, so crash recovery works as before.
//  * Caveat: a *secondary* instance's crash leaves `instance-<pid>/` unrecovered (never offered);
//    dirs with no pending meta are swept, ones with a meta are kept for manual rescue.

/// Is a process with this pid currently running? Pid reuse can make a dead owner look alive; the
/// cost is only a leaked temp / a second slot, never data loss.
fn pid_alive(pid: u32) -> bool {
    if pid == std::process::id() { return true; }
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only performs the existence/permission check.
        let r = unsafe { libc::kill(pid as libc::pid_t, 0) };
        r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut core::ffi::c_void;
            fn GetExitCodeProcess(h: *mut core::ffi::c_void, code: *mut u32) -> i32;
            fn CloseHandle(h: *mut core::ffi::c_void) -> i32;
        }
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        // SAFETY: plain handle open/query/close; the handle is closed on every path.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                // Access denied means it exists; anything else (invalid parameter) means gone.
                return std::io::Error::last_os_error().raw_os_error() == Some(5);
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(h, &mut code);
            CloseHandle(h);
            ok == 0 || code == STILL_ACTIVE
        }
    }
    #[cfg(not(any(unix, windows)))]
    { true }
}

/// The pid embedded in a staging-temp file name (`vuencedit_<pid>_…` or `vuencedit_upload_<pid>_…`),
/// or `None` for the pre-21.14 names (`vuencedit_<nanos>.eden`: no `_` after the number).
fn temp_owner_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("vuencedit_")?;
    let rest = rest.strip_prefix("upload_").unwrap_or(rest);
    let (num, _) = rest.split_once('_')?;
    num.parse::<u32>().ok()
}

fn read_owner_pid(file: &std::path::Path) -> Option<u32> {
    fs::read_to_string(file).ok()?.trim().parse().ok()
}

/// Decide which autosave directory this process uses. `base` is `app_data_dir`. Returns `base`
/// itself when we own (or just took over) the shared slot, else `base/instance-<pid>`.
fn claim_autosave_dir(base: &std::path::Path, me: u32, alive: &dyn Fn(u32) -> bool) -> std::path::PathBuf {
    let dir = claim_autosave_dir_slot(base, me, alive);
    // 37.N2c housekeeping: a crashed native `.emod` session leaves its session file here. Delete
    // the ones whose process is gone and that no autosave meta names (never a live sibling's).
    emod_native::sweep_session_files(&dir, alive, &|n| emod_native::meta_names(&dir, n));
    dir
}

fn claim_autosave_dir_slot(base: &std::path::Path, me: u32, alive: &dyn Fn(u32) -> bool) -> std::path::PathBuf {
    use std::io::Write as _;
    let owner = base.join("autosave.owner");
    let _ = fs::create_dir_all(base);
    for _ in 0..2 {
        match fs::OpenOptions::new().write(true).create_new(true).open(&owner) {
            Ok(mut f) => { let _ = write!(f, "{me}"); return base.to_path_buf(); }
            Err(_) => match read_owner_pid(&owner) {
                Some(p) if p == me => return base.to_path_buf(),
                Some(p) if alive(p) => break,
                // Dead owner, or an unreadable/empty file (a claimant mid-write is vanishingly
                // brief; a corrupt one must not wedge the slot): take over and retry atomically.
                _ => { let _ = fs::remove_file(&owner); }
            },
        }
    }
    let dir = base.join(format!("instance-{me}"));
    let _ = fs::create_dir_all(&dir);
    // Housekeeping: drop dead instances' empty slots; keep any holding a pending meta.
    if let Ok(rd) = fs::read_dir(base) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            let Some(pid) = n.strip_prefix("instance-").and_then(|s| s.parse::<u32>().ok()) else { continue };
            if pid != me && !alive(pid) && !e.path().join("autosave.meta.json").exists() {
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }
    dir
}

static AUTOSAVE_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Remove our ownership claim on a clean exit so the next launch needn't rely on pid-liveness.
fn release_autosave_owner(base: &std::path::Path) {
    let owner = base.join("autosave.owner");
    if read_owner_pid(&owner) == Some(std::process::id()) { let _ = fs::remove_file(owner); }
}

/// How a staging copy was made: an APFS clone costs no disk and no time; a real copy costs the
/// file's size (the native `.emod` open's notice turns on this, 37.N2c).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyKind {
    Clone,
    Copy,
}

#[cfg(target_os = "macos")]
fn stage_copy_kind(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<CopyKind> {
    use std::os::unix::ffi::OsStrExt;
    let src_c = std::ffi::CString::new(src.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let dst_c = std::ffi::CString::new(dst.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let rc = unsafe { libc::clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) };
    if rc == 0 {
        return Ok(CopyKind::Clone);
    }
    // The clone failed (different volume, unsupported filesystem, `dst` already exists), so this is
    // about to become a real byte-for-byte copy — which is the only case that needs the space.
    ensure_room_for(dst, fs::metadata(src).map(|m| m.len()).unwrap_or(0))?;
    fs::copy(src, dst).map(|_| CopyKind::Copy)
}

#[cfg(not(target_os = "macos"))]
fn stage_copy_kind(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<CopyKind> {
    ensure_room_for(dst, fs::metadata(src).map(|m| m.len()).unwrap_or(0))?;
    fs::copy(src, dst).map(|_| CopyKind::Copy)
}

/// Copies `src` to `dst` for the load-time private-temp-copy staging and `.bak` creation (audit
/// H4). On macOS, tries an APFS `clonefile(2)` first — a copy-on-write clone that's O(1) in time
/// and consumes no extra disk space until the copy diverges — instead of `std::fs::copy`'s real
/// byte-for-byte `fcopyfile`, which costs a full read+write of the world on every open and every
/// save's `.bak`. Falls back to a real copy on any clone failure (different volume — `temp_dir()`
/// isn't guaranteed to share a volume with the source — unsupported filesystem, or `dst` already
/// existing), so behaviour is identical to a plain copy everywhere clonefile isn't available.
fn stage_copy(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    stage_copy_kind(src, dst).map(|_| ())
}

/// Chunk size for the progress-reporting copies below: small enough that Cancel lands within a
/// few ms on any disk, large enough that the per-chunk overhead is noise.
const STAGE_COPY_CHUNK: usize = 8 << 20;

/// `LongOps` total of the `"load"` op: permille of the staging copy/extraction.
const LOAD_OP_TOTAL: u64 = 1000;

/// `std::io::copy` in `STAGE_COPY_CHUNK` pieces, reporting progress (of `size` bytes) to `op` and polling its
/// Cancel flag between pieces. A cancel comes back as an `Interrupted` error carrying
/// `LONG_OP_CANCELLED`; `load_world` maps it back to the plain cancel string (`cancel_err`).
fn copy_with_progress(
    r: &mut impl std::io::Read, w: &mut impl std::io::Write, size: u64, op: &LongOpHandle, phase: &str,
) -> std::io::Result<u64> {
    let mut buf = vec![0u8; STAGE_COPY_CHUNK];
    let mut done = 0u64;
    loop {
        // The load op counts permille, so the same handle serves a copy and a zip extraction.
        op.step(if size == 0 { 0 } else { (done.min(size) as u128 * LOAD_OP_TOTAL as u128 / size as u128) as u64 }, phase)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Interrupted, e))?;
        let n = r.read(&mut buf)?;
        if n == 0 { return Ok(done); }
        w.write_all(&buf[..n])?;
        done += n as u64;
    }
}

/// The cancel sentinel back out of an `io::Error` raised by `copy_with_progress`.
fn is_cancel_err(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::Interrupted && e.to_string() == LONG_OP_CANCELLED
}

/// `stage_copy` that reports byte progress and honours Cancel. On macOS the APFS clone is tried
/// first and is instant (no progress to show); only the real-copy fallback is chunked.
fn stage_copy_progress(src: &std::path::Path, dst: &std::path::Path, op: &LongOpHandle) -> std::io::Result<()> {
    stage_copy_progress_kind(src, dst, op).map(|_| ())
}

/// [`stage_copy_progress`], also reporting whether the copy was a clone.
fn stage_copy_progress_kind(src: &std::path::Path, dst: &std::path::Path, op: &LongOpHandle) -> std::io::Result<CopyKind> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        if let (Ok(s), Ok(d)) = (
            std::ffi::CString::new(src.as_os_str().as_bytes()),
            std::ffi::CString::new(dst.as_os_str().as_bytes()),
        ) {
            if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 0) } == 0 { return Ok(CopyKind::Clone); }
        }
    }
    ensure_room_for(dst, fs::metadata(src).map(|m| m.len()).unwrap_or(0))?;
    let mut r = fs::File::open(src)?;
    let mut w = fs::File::create(dst)?;
    let size = r.metadata().map(|m| m.len()).unwrap_or(0);
    copy_with_progress(&mut r, &mut w, size, op, "Copying world file").map(|_| CopyKind::Copy)
}

/// Free bytes available to this user on the volume holding `path`, or `None` when that can't be
/// determined. `path` need not exist — its parent directory is queried, which is what makes this
/// usable as a *pre*-flight for a file about to be created.
///
/// ⚠️ **`None` means "proceed"**, never "refuse". Every caller keeps that bias: a filesystem that
/// misreports (or refuses to report) free space must not become a world you can no longer open.
fn free_space_bytes(path: &std::path::Path) -> Option<u64> {
    // Query the containing directory: the file itself usually doesn't exist yet.
    let dir = if path.is_dir() { path } else { path.parent()? };

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut st) } != 0 { return None; }
        // `f_bavail` (available to an unprivileged user), not `f_bfree` (includes the reserve).
        Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        // kernel32 is already linked by std on MSVC targets — see `working_set` for the same
        // reasoning about declaring a stable entry point directly instead of vendoring bindings.
        #[link(name = "kernel32")]
        extern "system" {
            fn GetDiskFreeSpaceExW(
                lpDirectoryName: *const u16,
                lpFreeBytesAvailableToCaller: *mut u64,
                lpTotalNumberOfBytes: *mut u64,
                lpTotalNumberOfFreeBytes: *mut u64,
            ) -> i32;
        }
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let mut avail: u64 = 0;
        // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call; the three out
        // params are owned locals. Only the first is read back.
        let ok = unsafe {
            GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, std::ptr::null_mut(), std::ptr::null_mut())
        };
        (ok != 0).then_some(avail)
    }

    #[cfg(not(any(unix, windows)))]
    { let _ = dir; None }
}

/// Refuse, up front and with an explanation, to start a copy the destination volume can't hold.
///
/// Opening a world stages a private working copy of it (see `load_world`), so on Windows — where
/// `stage_copy` is a real `fs::copy`, with no APFS clone to fall back on — opening an 11.8 GB world
/// writes 11.8 GB into `%TEMP%`. Before this, that ran with no check and no feedback and surfaced as
/// a mid-copy `ENOSPC` (or a half-written temp) minutes in.
///
/// The slack over `needed` is **proportional** (1/16th, capped at 64 MB), not a flat margin. A flat
/// one would be a regression at the small end: refusing to back up a 1 MB world onto a volume with
/// 10 MB free would break a save that has always worked, to guard against a hazard only multi-GB
/// worlds have. Unknown free space proceeds — see `free_space_bytes`.
///
/// ⚠️ Also reached by `make_backup_if_absent` (a world-sized `.bak`, once per path per session).
/// **Not** transitively reached by every `.savetmp`/`.bak.zip.tmp`/download temp beyond the first —
/// `make_backup_if_absent` short-circuits once a backup already exists, so from the second save to a
/// path onward nothing upstream of `atomic_write_progress`/`save_world_compressed`/
/// `zip_file_contents`/`download_world` calls this at all (audit P-4). Each of those now calls it
/// directly for its own temp.
pub(crate) fn ensure_room_for(dst: &std::path::Path, needed: u64) -> std::io::Result<()> {
    let slack = (needed / 16).min(64 << 20);
    let Some(free) = free_space_bytes(dst) else { return Ok(()) };
    if free >= needed.saturating_add(slack) { return Ok(()); }
    // MB below a gigabyte, so a refusal never reads "this needs 0.0 GB".
    let size = |b: u64| if b >= 1 << 30 {
        format!("{:.1} GB", b as f64 / (1u64 << 30) as f64)
    } else {
        format!("{:.0} MB", b as f64 / (1u64 << 20) as f64)
    };
    Err(std::io::Error::new(
        std::io::ErrorKind::Other,
        format!(
            "not enough free space on the drive holding {}: this needs {} but only {} is \
             available. Free up space and try again.",
            dst.parent().unwrap_or(dst).display(), size(needed), size(free)
        ),
    ))
}

/// How the load-time staged temp copy gets mapped into `LoadedWorld::bytes`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MapMode {
    /// `MAP_SHARED` — edited pages stay file-backed by the temp and are reclaimable under memory
    /// pressure. The default.
    Shared,
    /// `MAP_PRIVATE` (copy-on-write) — every edited page becomes anonymous dirty RAM that can only
    /// go to swap. The pre-2026-08 behaviour, kept as the fallback.
    Private,
}

/// Whether the volume holding `path` has room for the staged temp to fully diverge from its clone.
///
/// Only meaningful on macOS, where `stage_copy` uses APFS `clonefile(2)`: the temp initially shares
/// its blocks with the source and consumes no extra space, so writing to a `MAP_SHARED` mapping of
/// it must allocate a fresh block per touched page. If the volume is full when that happens, the
/// kernel raises **SIGBUS** during writeback — an instant abort with no chance to save — whereas
/// `MAP_PRIVATE` would merely add swap pressure. Require ~1.25× the world's size free before
/// accepting that risk. An unreadable `statvfs` returns `true`: not being able to tell is not a
/// reason to give up the reclaimability win.
#[cfg(target_os = "macos")]
fn temp_volume_has_room_for(path: &std::path::Path, len: u64) -> bool {
    match free_space_bytes(path) {
        Some(free) => free >= len.saturating_add(len / 4),
        None => true,
    }
}

/// `VUENCEDIT_MAP=private|shared` overrides the choice; anything else falls through to the
/// free-space check. Deliberately an env var and not a Settings toggle — it would need a new
/// `load_world` parameter for a knob no user can reason about.
fn staged_map_mode(path: &std::path::Path) -> MapMode {
    match std::env::var("VUENCEDIT_MAP").ok().as_deref() {
        Some("private") => return MapMode::Private,
        Some("shared") => return MapMode::Shared,
        _ => {}
    }
    #[cfg(target_os = "macos")]
    {
        let len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if !temp_volume_has_room_for(path, len) {
            return MapMode::Private;
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = path;
    MapMode::Shared
}

/// Map the staged temp copy for `LoadedWorld::bytes` — the single entry point for all three load
/// paths (zip, raw, autosave recovery) so they can't drift apart.
///
/// `MAP_SHARED` by default: the temp is a private throwaway we already own, so letting edits land in
/// it costs nothing and keeps every touched page file-backed and evictable instead of accumulating
/// as anonymous dirty RAM for the life of the session. ⚠️ This means **the temp is no longer the
/// pristine as-loaded image** — `autosave_world_inner` establishes its base clone before capturing a
/// tick's spans precisely because of that (see the module doc there).
///
/// The file must be reopened read+write: `fs::File::open` is `O_RDONLY` and `map_mut` on it fails at
/// runtime with `EACCES` (`ERROR_ACCESS_DENIED` on Windows). Any failure to map shared — including a
/// filesystem that won't take a writable mapping — falls back to the old `map_copy` behaviour rather
/// than failing the load.
#[cfg(test)]
fn map_staged_temp(path: &std::path::Path) -> std::io::Result<MmapMut> {
    map_staged_temp_ex(path).map(|(m, _)| m)
}

/// `map_staged_temp` plus whether the mapping came out `MAP_SHARED` (file-backed by `path`). Only
/// then is the temp file, after an msync, a byte-exact image of the mapping — which is what lets
/// `save_world` produce a full save by cloning/copying the file (18.11) instead of writing every
/// page through the mapping. `MAP_PRIVATE` edits never reach the temp, so that path can't.
fn map_staged_temp_ex(path: &std::path::Path) -> std::io::Result<(MmapMut, bool)> {
    if staged_map_mode(path) == MapMode::Shared {
        // SAFETY: the temp file is private to this process, written by us, and stays alive for the
        // duration of the mapping (deleted only after the LoadedWorld holding it has been dropped).
        let shared = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .and_then(|file| unsafe { MmapOptions::new().map_mut(&file) });
        match shared {
            Ok(m) => {
                timing_log!("[LOAD] mapped staged temp MAP_SHARED  bytes={}B", m.len());
                return Ok((m, true));
            }
            Err(e) => {
                timing_log!("[LOAD] MAP_SHARED failed ({e}) — falling back to MAP_PRIVATE");
            }
        }
    }
    // SAFETY: as above.
    let file = fs::File::open(path)?;
    let m = unsafe { MmapOptions::new().map_copy(&file) }?;
    timing_log!("[LOAD] mapped staged temp MAP_PRIVATE  bytes={}B", m.len());
    Ok((m, false))
}

/// Delete `vuencedit_*` staging files left in the system temp dir by a previous session that quit
/// without loading another world (normal operation deletes the prior temp on the next load, so only
/// a clean quit leaks one), plus any `vuencedit_upload_*.gz` the streamed upload's own `TempFile`
/// guard couldn't remove because the process died mid-transfer (audit C4). Best-effort, run once at
/// startup. Deleting a file another running instance still has mapped is safe: Unix unlinks the name
/// while the inode stays live; Windows refuses to delete a mapped file and the error is ignored.
fn sweep_stale_temps() {
    let Ok(entries) = fs::read_dir(std::env::temp_dir()) else { return };
    for e in entries.flatten() {
        let p = e.path();
        let ext = p.extension().and_then(|x| x.to_str());
        let is_stale = matches!(ext, Some("eden") | Some("gz"))
            && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("vuencedit_"));
        // 21.14: never touch a live sibling instance's temp (pid-scoped names; pid-less = legacy).
        let live_owner = p.file_name().and_then(|n| n.to_str()).and_then(temp_owner_pid).is_some_and(pid_alive);
        if is_stale && !live_owner { let _ = fs::remove_file(&p); }
    }
}

// ── Public types ─────────────────────────────────────────────────────────────

/// Lightweight world metadata returned by load_world. No pixel buffer — the
/// frontend fetches tiles on demand via fetch_tile / render_zslice_patch.
#[derive(Serialize)]
pub struct WorldMeta {
    pub name: String,
    pub width_chunks: u32,
    pub height_chunks: u32,
    pub max_z: u32,
    pub was_compressed: bool,
    /// Spawn position in editor (0-indexed) coordinates. None if header bytes are zero (unset).
    pub spawn_px: Option<f32>,
    pub spawn_py: Option<f32>,
    /// Centroid of populated chunks, in editor (local) block coordinates. Used to spawn the 3D
    /// fly-through camera over actual geometry on sparse worlds (where the bounding-box centre is
    /// frequently empty). None only if there are no chunks (cannot happen post-parse).
    pub center_px: Option<f32>,
    pub center_py: Option<f32>,
    /// Absolute chunk coordinates of the world's top-left corner (min_x, min_y).
    /// Used by the frontend to align template overlay coords. Eden.eden covers 4006..4185.
    pub abs_min_x: i32,
    pub abs_min_y: i32,
    /// Sky color index (into the 54-entry paint palette) — used for grass tint and 3D-view fog color.
    pub sky: u8,
    /// Header `version` field (bytes 92–95) — lets the frontend distinguish `NewFormat256z`
    /// (256z, `version` not 5/6 — the 2026 game update) from `NewDawn256z` (256z, `version` 5 or
    /// 6) without a second `get_world_info` round trip.
    pub version: i32,
    /// Records brought in from the game's `signs_…`/`cmd_….eden.dat` sidecars on this load (27.0b,
    /// plan §6.2): they'll be written into the world on the next save. Zero when nothing was
    /// adopted (the usual case, and always for autosave recovery, which has no source path).
    pub records_adopted: RecordCounts,
    /// The container the world was opened from: `"eden"` (a `.eden` or a zip of one) or `"emod"`
    /// (26.4: staged through an own-format export; saving back to it lands in 26.5).
    pub container: &'static str,
    /// An `.emod`'s damage list (empty otherwise, and for a merely torn last batch): drives the
    /// non-blocking "damaged records" banner.
    pub emod_damage: Vec<String>,
    /// 37.N2c: the world was opened by the **native** `.emod` reader (always, since 37.N6).
    /// Edits work (37.N3) and ⌘S saves back into the `.emod` (37.N4a); Save As and autosave are
    /// refused until 37.N4c/N4e and N4b. Always `false` for
    /// staged `.emod`, `.eden` and zip.
    pub native: bool,
    /// A one-time, non-blocking notice to show after opening (the native open's working-copy
    /// size, memory plan §5.3), or `None`.
    pub emod_notice: Option<String>,
    /// 37.N4e: an autosave recovered as an **unsaved copy** (Eden CE appended to or compacted the
    /// user's `.emod`, or it has no file): a pathless native world. Save As `.emod` gives it a home.
    pub unsaved_copy: bool,
    /// What fills the world's unsaved land (38.2): none / Classic (record, mirror or legacy) / void.
    pub generator: worldgen::resolve::GeneratorInfo,
    /// The `WorldState::world_epoch` this world was installed under (45.1): every `EditResult`
    /// carries the epoch it committed on, so a reply from another world can be told apart.
    pub world_epoch: u64,
}

// ── Record lifecycle (27.8a-1), continued from world.rs (37.N1a moved the first half there) ──

/// The pre-edit byte at chunk-relative offset `off`, if this delta says it changed (`None` =
/// unchanged by the edit). Called on the raw deltas `finish_edit` holds, before `UndoEntry::new`
/// compresses them; a dense delta's span may include unchanged bytes, which compare equal.
fn delta_pre_byte(delta: &ChunkDelta, off: usize, scratch: &mut Vec<u8>) -> Option<u8> {
    if let Some(pairs) = delta.sparse_pairs() {
        // Every producer (`band_delta`, `diff_span`) emits pairs in ascending offset order.
        debug_assert!(pairs.windows(2).all(|w| w[0].0 < w[1].0));
        let k = pairs.binary_search_by_key(&(off as u32), |&(o, _)| o).ok()?;
        return Some(pairs[k].1);
    }
    let (start, data) = delta.full_bytes(scratch)?;
    data.get(off.checked_sub(start as usize)?).copied()
}

/// **The air rule (T5), exact:** drop every sign and command block whose anchor cell went
/// **non-air → air in this edit**, judged from the edit's own undo deltas (pre byte) against the
/// world (post byte). Not "is air now": a record already orphaned in air before the edit stays
/// (Emod fires the same hook on the write). A record whose block was retyped to another non-air
/// block stays too (T7). Skipped for an opaque trailer (T8: block edits are never refused for it).
///
/// Runs in `finish_edit`, i.e. after `with_edit_inner`'s closure **and** after `sculpt_split`'s
/// commit, so every byte-writing edit gets it with no per-command code. Ops the closure already
/// did aren't repeated (a removed record is gone). The drops land as one `RecordOp::Dropped` on
/// `log`; returns `(signs, cmds)` dropped, for O7's toast.
fn apply_air_rule(world: &mut LoadedWorld, snaps: &[ChunkSnapshot], log: &mut Vec<RecordOp>) -> (u32, u32) {
    let t = &world.trailer;
    if !t.parsed() || (t.signs().is_empty() && t.cmds().is_empty()) {
        return (0, 0);
    }
    let mut scratch = Vec::new();
    let (mut si, mut ci) = (Vec::new(), Vec::new());
    for snap in snaps {
        // Chunk-map keys and `Pos::column` are the same space: absolute chunk coordinates.
        let recs = t.in_column(snap.cx, snap.cy);
        if recs.is_empty() { continue; }
        let Some((addr, _)) = world.chunk_range(snap.cx, snap.cy) else { continue };
        let mut went_air = |p: trailer::Pos| {
            let Some((cx, cy, off)) = world.record_cell(p) else { return false };
            debug_assert_eq!((cx, cy), (snap.cx, snap.cy));
            world.bytes[addr + off] == 0 && delta_pre_byte(&snap.delta, off, &mut scratch).is_some_and(|pre| pre != 0)
        };
        si.extend(recs.signs.iter().copied().filter(|&i| went_air(t.signs()[i].pos)));
        ci.extend(recs.cmds.iter().copied().filter(|&i| went_air(t.cmds()[i].pos)));
    }
    if si.is_empty() && ci.is_empty() {
        return (0, 0);
    }
    si.sort_unstable();
    ci.sort_unstable();
    match world.trailer.remove_many(&si, &ci) {
        Ok((signs, cmds)) => {
            let n = (signs.len() as u32, cmds.len() as u32);
            log.push(RecordOp::Dropped { signs: si.into_iter().zip(signs).collect(), cmds: ci.into_iter().zip(cmds).collect() });
            n
        }
        Err(e) => {
            timing_log!("[EDIT] air rule: remove_many refused ({e}); records kept");
            (0, 0)
        }
    }
}

// ── end record writers ──────────────────────────────────────────────────────────────────────

/// Write every captured pre-band back into `world` — exact rollback of an edit that failed or
/// tripped — and return the chunks touched (their hints must be invalidated).
fn rollback_capture(world: &mut LoadedWorld, pre: &FxHashMap<(i32, i32), BandCopies>) -> Vec<(i32, i32)> {
    let mut chunks = Vec::with_capacity(pre.len());
    for (&(cx, cy), copies) in pre {
        chunks.push((cx, cy));
        let Some((addr, _)) = world.chunk_range(cx, cy) else { continue };
        for (band, slot) in copies.bands.iter().enumerate() {
            let Some(copy) = slot else { continue };
            let (lo, hi) = band_range(copies.span, band);
            world.bytes[addr + lo..addr + hi].copy_from_slice(copy);
        }
    }
    chunks.sort_unstable();
    chunks
}

/// The undo delta of a finished edit: one `ChunkSnapshot` per captured chunk that actually changed,
/// sorted by chunk.
fn capture_deltas(world: &LoadedWorld, pre: &FxHashMap<(i32, i32), BandCopies>) -> Vec<ChunkSnapshot> {
    let mut out: Vec<ChunkSnapshot> = pre.iter().filter_map(|(&(cx, cy), copies)| {
        let (addr, cend) = world.chunk_range(cx, cy)?;
        let (delta, _) = band_delta(&world.bytes[addr..cend], copies, true)?;
        Some(ChunkSnapshot { cx, cy, delta })
    }).collect();
    out.sort_unstable_by_key(|s| (s.cx, s.cy));
    out
}

/// Read the respawn/home position from header `home` field (bytes 16–27: X f32, Y f32, Z f32 LE).
/// Returns (px, py) in editor 0-indexed coordinates, or None if the home bytes are zero (unset).
fn read_spawn(world: &LoadedWorld) -> Option<(f32, f32)> {
    let b = &world.bytes;
    if b.len() < 28 { return None; }
    let abs_x = f32::from_le_bytes([b[16], b[17], b[18], b[19]]);
    let abs_z = f32::from_le_bytes([b[24], b[25], b[26], b[27]]);
    if abs_x == 0.0 && abs_z == 0.0 { return None; }
    let px = abs_x - world.min_x as f32 * 16.0;
    let py = abs_z - world.min_y as f32 * 16.0;
    Some((px, py))
}

/// Read the last-walked player position from the `pos` field (bytes 4–15: X f32, height f32,
/// Z f32 LE — game Z is editor Y). Returns (px, py) in editor 0-indexed coordinates, or None
/// when both are zero (never walked). Mirrors `read_spawn`'s convention exactly.
fn read_player_pos(world: &LoadedWorld) -> Option<(f32, f32)> {
    let b = &world.bytes;
    if b.len() < 16 { return None; }
    let abs_x = f32::from_le_bytes([b[4], b[5], b[6], b[7]]);
    let abs_z = f32::from_le_bytes([b[12], b[13], b[14], b[15]]);
    if abs_x == 0.0 && abs_z == 0.0 { return None; }
    let px = abs_x - world.min_x as f32 * 16.0;
    let py = abs_z - world.min_y as f32 * 16.0;
    Some((px, py))
}

/// Read the header's `version` field (bytes 92–95, i32 LE) — the raw byte, not a format
/// classification. `0` for anything too short to hold it (never a real world file).
fn read_world_version(bytes: &[u8]) -> i32 {
    if bytes.len() < 96 { return 0; }
    i32::from_le_bytes([bytes[92], bytes[93], bytes[94], bytes[95]])
}

/// Why an `.eden`-only whole-image path refused a world with no contiguous image (37.N1b; the
/// native `.emod` arena has none, and reaches these paths only through its own twins).
const EDEN_ONLY: &str = "This operation needs a contiguous .eden image";

/// `world.file_image()` for the `.eden`-only whole-image writers (class E, plan §3.6).
fn eden_file_image(world: &LoadedWorld) -> Result<FileImage<'_>, String> {
    world.file_image().ok_or_else(|| EDEN_ONLY.to_string())
}

/// `read_world_version` of a world's image: only the 192-byte header is read, so this works through
/// the `WorldBytes` seam without a whole-image slice (37.N1b).
fn world_version(w: &LoadedWorld) -> i32 {
    read_world_version(&w.bytes[..192.min(w.bytes.len())])
}

/// Write the last-walked player position to the `pos` field (bytes 4–15). Same abs/height
/// convention as `write_spawn`; deliberately does NOT touch `home` (bytes 16–27) — the two are
/// distinct header fields ("Start" vs "Home" in the ribbon's Set Point group).
fn write_player_pos(world: &mut LoadedWorld, px: f32, py: f32) {
    let abs_x = px + world.min_x as f32 * 16.0;
    let abs_z = py + world.min_y as f32 * 16.0;
    let height = surface_z(world, px as i32, py as i32)
        .map(|z| z as f32 + 2.0)
        .unwrap_or(34.0);
    if world.bytes.len() < 16 { return; }
    world.bytes[4..8].copy_from_slice(&abs_x.to_le_bytes());
    world.bytes[8..12].copy_from_slice(&height.to_le_bytes());
    world.bytes[12..16].copy_from_slice(&abs_z.to_le_bytes());
}

/// Write the respawn/home position to the `home` field (bytes 16–27). Height is set to
/// the eye/camera level above the surface at (px, py) — same convention as the game.
/// Does NOT touch `pos` (bytes 4–15), which is the game's last-walked position.
fn write_spawn(world: &mut LoadedWorld, px: f32, py: f32) {
    let abs_x = px + world.min_x as f32 * 16.0;
    let abs_z = py + world.min_y as f32 * 16.0;
    let height = surface_z(world, px as i32, py as i32)
        .map(|z| z as f32 + 2.0)
        .unwrap_or(34.0);
    if world.bytes.len() < 28 { return; }
    world.bytes[16..20].copy_from_slice(&abs_x.to_le_bytes());
    world.bytes[20..24].copy_from_slice(&height.to_le_bytes());
    world.bytes[24..28].copy_from_slice(&abs_z.to_le_bytes());
}

// ── Undo / Redo state ─────────────────────────────────────────────────────────

/// A chunk's undo payload. Most edits (single-block paint, small draw strokes) touch a tiny
/// fraction of a chunk's 32/131 KB, so `Sparse` stores only the changed (offset, original_byte)
/// pairs — restoring means writing each `orig` back at `addr+offset`. `Full` is a dense-edit
/// fallback (terrain gen, paste, fill covering most of the chunk) where per-byte entries would
/// cost more than just keeping the whole buffer; chosen in `band_delta` by comparing sizes.
pub(crate) enum ChunkDelta {
    Sparse(Vec<(u32, u8)>),
    /// `(start, data)` — `start` is the byte offset within the chunk (relative to its `addr`)
    /// where `data` begins. Edits capture only the bands they write (`EditView`, `ChunkScratch`),
    /// so a dense delta covers lowest..highest changed band and this is rarely 0.
    Full(u32, Vec<u8>),
    /// Deflated `Full` — `(start, deflated, raw_len)` (audit C1 step 2). Produced by
    /// `UndoEntry::new`, which is the only place a snapshot becomes long-lived, so every consumer
    /// that runs *before* an entry is pushed (`LampIndex::apply_delta`, `DirtyState::mark_chunks`)
    /// only ever sees the two uncompressed variants. A chunk filled with one block type deflates
    /// ~100×, which is exactly the ⌘A-fill case that used to park a world-sized copy in the stack.
    FullZ(u32, Vec<u8>, u32),
    /// Packed + deflated `Sparse` (ROADMAP-EDIT 18.5 / audit RAM-5) — `(deflated, entry_count)`.
    /// Payload before deflate: `entry_count` LEB128 varints of wrapping offset deltas (ascending
    /// offsets from `diff_span` cost ~1 byte each), then `entry_count` original bytes. ~1-2 B per
    /// changed byte vs the 8 B a `(u32, u8)` really occupies. Like `FullZ`, only `UndoEntry::new`
    /// produces it; pre-push consumers see plain `Sparse`.
    SparseZ(Vec<u8>, u32),
}

/// Pack sparse pairs (see `ChunkDelta::SparseZ`) and deflate. `None` if deflate fails.
fn pack_sparse(pairs: &[(u32, u8)]) -> Option<Vec<u8>> {
    let mut raw = Vec::with_capacity(pairs.len() * 2 + 8);
    let mut prev = 0u32;
    for &(off, _) in pairs {
        let mut d = off.wrapping_sub(prev);
        prev = off;
        while d >= 0x80 { raw.push((d as u8 & 0x7f) | 0x80); d >>= 7; }
        raw.push(d as u8);
    }
    raw.extend(pairs.iter().map(|&(_, v)| v));
    let mut enc = flate2::write::DeflateEncoder::new(
        Vec::with_capacity(raw.len() / 2 + 32), flate2::Compression::new(UNDO_DEFLATE_LEVEL));
    let mut z = std::io::Write::write_all(&mut enc, &raw).and_then(|_| enc.finish()).ok()?;
    z.shrink_to_fit();
    Some(z)
}

/// Inverse of `pack_sparse`. `None` on any malformed/truncated payload.
fn unpack_sparse(z: &[u8], count: u32) -> Option<Vec<(u32, u8)>> {
    let mut raw = Vec::new();
    std::io::Read::read_to_end(&mut flate2::read::DeflateDecoder::new(z), &mut raw).ok()?;
    let n = count as usize;
    let mut offs = Vec::with_capacity(n);
    let (mut pos, mut prev) = (0usize, 0u32);
    for _ in 0..n {
        let (mut d, mut shift) = (0u32, 0u32);
        loop {
            let b = *raw.get(pos)?;
            pos += 1;
            d |= ((b & 0x7f) as u32).checked_shl(shift)?;
            if b & 0x80 == 0 { break; }
            shift += 7;
            if shift > 28 { return None; }
        }
        prev = prev.wrapping_add(d);
        offs.push(prev);
    }
    let vals = raw.get(pos..pos + n)?;
    Some(offs.into_iter().zip(vals.iter().copied()).collect())
}

/// Deflate level for undo payloads. Level 1, not `journal.rs`'s 6: an undo entry is compressed
/// synchronously inside the edit that produced it, so throughput matters far more than ratio —
/// and the payloads that actually matter here (a uniformly filled or deleted chunk) are already
/// near-maximally compressible at level 1.
const UNDO_DEFLATE_LEVEL: u32 = 1;

impl ChunkDelta {
    /// Compress a delta, keeping whichever representation is smaller *by real heap cost*: `Full` ->
    /// `FullZ` when deflate wins; `Sparse` -> `SparseZ` when the packed+deflated form is smaller
    /// than the pairs' true 8 B each. Already-compressed variants pass through untouched.
    /// (`Sparse` vs `Full` is decided earlier, in `diff_span`, where the post bytes still exist.)
    fn compressed(self) -> ChunkDelta {
        let (start, data) = match self {
            ChunkDelta::Sparse(pairs) => {
                return match pack_sparse(&pairs) {
                    Some(z) if z.capacity() + 16 < pairs.capacity() * 8 =>
                        ChunkDelta::SparseZ(z, pairs.len() as u32),
                    _ => ChunkDelta::Sparse(pairs),
                };
            }
            ChunkDelta::Full(start, data) => (start, data),
            other => return other,
        };
        let raw_len = data.len();
        let mut enc = flate2::write::DeflateEncoder::new(
            Vec::with_capacity(raw_len / 4 + 64), flate2::Compression::new(UNDO_DEFLATE_LEVEL));
        match std::io::Write::write_all(&mut enc, &data).and_then(|_| enc.finish()) {
            // Incompressible payloads (already-noisy terrain) deflate to *more* than they started
            // as; keeping the raw form there costs one comparison and avoids paying decompression
            // on undo for nothing.
            Ok(mut z) if z.len() < raw_len => {
                z.shrink_to_fit();
                ChunkDelta::FullZ(start, z, raw_len as u32)
            }
            _ => ChunkDelta::Full(start, data),
        }
    }

    /// The bands this delta's bytes lie in (18.13): exactly the bands the edit (or the undo/redo
    /// restore that produced it) wrote, so the dirty masks are complete by construction. A dense
    /// delta covers its whole lowest..highest span, a safe superset. Only ever called on the raw
    /// variants (`finish_edit` before `UndoEntry::new`; `restore_and_invert`'s inverses);
    /// `SparseZ` would need an inflate, so it over-marks instead.
    fn band_mask(&self) -> BandMask {
        let dense = |start: u32, len: usize| {
            if len == 0 { BandMask::default() }
            else { BandMask::range(start as usize / BAND_SPAN, (start as usize + len - 1) / BAND_SPAN) }
        };
        match self {
            ChunkDelta::Sparse(v) => v.iter().fold(BandMask::default(), |m, &(off, _)| m | BandMask::band(off as usize / BAND_SPAN)),
            ChunkDelta::Full(start, data) => dense(*start, data.len()),
            ChunkDelta::FullZ(start, _, raw_len) => dense(*start, *raw_len as usize),
            ChunkDelta::SparseZ(..) => { debug_assert!(false, "band_mask on a compressed Sparse"); BandMask::ALL }
        }
    }

    /// The `(offset, original_byte)` pairs behind a `Sparse`/`SparseZ`; `None` for dense variants.
    fn sparse_pairs(&self) -> Option<std::borrow::Cow<'_, [(u32, u8)]>> {
        match self {
            ChunkDelta::Sparse(v) => Some(std::borrow::Cow::Borrowed(v.as_slice())),
            ChunkDelta::SparseZ(z, n) => match unpack_sparse(z, *n) {
                Some(v) => Some(std::borrow::Cow::Owned(v)),
                None => { timing_log!("[UNDO] sparse inflate failed; dropping this chunk's delta"); None }
            },
            _ => None,
        }
    }

    /// The `Full` payload behind this delta, inflating a `FullZ` into `scratch` and borrowing from
    /// it. `None` for `Sparse`. The borrow keeps the inflated buffer alive for exactly one chunk at
    /// a time — restoring a whole stack's worth at once would defeat the point of compressing them.
    fn full_bytes<'a>(&'a self, scratch: &'a mut Vec<u8>) -> Option<(u32, &'a [u8])> {
        match self {
            ChunkDelta::Sparse(_) | ChunkDelta::SparseZ(..) => None,
            ChunkDelta::Full(start, data) => Some((*start, data.as_slice())),
            ChunkDelta::FullZ(start, z, raw_len) => {
                scratch.clear();
                scratch.reserve(*raw_len as usize);
                let mut dec = flate2::read::DeflateDecoder::new(z.as_slice());
                match std::io::Read::read_to_end(&mut dec, scratch) {
                    Ok(_) => Some((*start, scratch.as_slice())),
                    // Unreachable in practice — the payload was deflated by this process moments
                    // ago and never left RAM. Dropping the delta loses one undo step; corrupting
                    // the world with a partial inflate would be far worse.
                    Err(e) => { timing_log!("[UNDO] inflate failed ({e}); dropping this chunk's delta"); None }
                }
            }
        }
    }
}

pub(crate) struct ChunkSnapshot {
    pub(crate) cx: i32,
    pub(crate) cy: i32,
    pub(crate) delta: ChunkDelta,
}

/// Real heap cost of one snapshot's delta. `(u32, u8)` is 8 bytes (align 4, padded), and the Vec
/// is `push`-grown so its capacity can run to 2× its length — so this counts `capacity()`, not
/// `len()`, and must be called *after* `diff_chunk`'s `shrink_to_fit()` or it overstates. `+40`
/// approximates the `Vec`/`ChunkSnapshot` spine overhead per entry.
fn chunk_snapshot_bytes(s: &ChunkSnapshot) -> usize {
    match &s.delta {
        ChunkDelta::Sparse(v) => v.capacity() * 8 + 40,
        ChunkDelta::Full(_, d) => d.capacity() + 40,
        ChunkDelta::FullZ(_, z, _) => z.capacity() + 40,
        ChunkDelta::SparseZ(z, _) => z.capacity() + 40,
    }
}

pub(crate) struct UndoEntry {
    pub(crate) operation: String,
    pub(crate) chunks: Vec<ChunkSnapshot>,
    /// Stroke-grouping marker. Sequential edits that share a `Some(g)` id undo/redo as one
    /// logical unit (a sculpt stroke = many timer-stamp edits). `None` = a standalone edit
    /// (every command except grouped sculpt stamps). Not a delta-merge — the chunk deltas stay
    /// separate; only undo/redo coalescing and the group count key off this. See
    /// `count_undo_groups`, `with_edit_grouped`, `step_history`.
    pub(crate) group: Option<u64>,
    /// Total byte cost of `chunks` **and** `records`, computed once here so `push_undo`'s budget
    /// accounting is O(1) per push instead of re-summing every chunk in the stack on every push
    /// (audit M2 — this used to make a long sculpt stroke's undo bookkeeping quadratic in stroke
    /// length).
    pub(crate) bytes: usize,
    /// The edit's trailer ops, **forward**, on both stacks (27.8a-1): undo replays their inverses
    /// in reverse, redo replays them in order (`replay_records`). Empty for most edits. An entry
    /// may have records and no chunks (a sign-text edit writes no block bytes).
    pub(crate) records: Vec<RecordOp>,
}

impl UndoEntry {
    /// The single place a set of snapshots becomes a *stored* undo entry — and therefore the one
    /// choke point where `Full` deltas are deflated (audit C1 step 2). Both callers
    /// (`with_edit_inner`, and `step_history` with their inverses) run every
    /// consumer that needs the raw bytes — `LampIndex::apply_delta`, `DirtyState::mark_chunks` —
    /// *before* reaching here, so nothing downstream has to know about `FullZ`. Test-only since
    /// 27.8a-1: production goes through `with_records`.
    #[cfg(test)]
    fn new(operation: impl Into<String>, chunks: Vec<ChunkSnapshot>, group: Option<u64>) -> Self {
        Self::with_records(operation, chunks, group, Vec::new())
    }

    /// `new` plus the edit's record ops (see `records`): the one constructor production uses.
    fn with_records(operation: impl Into<String>, chunks: Vec<ChunkSnapshot>, group: Option<u64>, records: Vec<RecordOp>) -> Self {
        let chunks: Vec<ChunkSnapshot> = chunks.into_iter()
            .map(|s| ChunkSnapshot { cx: s.cx, cy: s.cy, delta: s.delta.compressed() })
            .collect();
        let bytes = chunks.iter().map(chunk_snapshot_bytes).sum::<usize>()
            + records.iter().map(RecordOp::undo_bytes).sum::<usize>();
        UndoEntry { operation: operation.into(), chunks, group, bytes, records }
    }
}

// ── Clipboard ─────────────────────────────────────────────────────────────────

/// In-memory clipboard populated by copy_selection. Never serialised over IPC —
/// only ClipboardInfo (dimensions) is sent to the frontend.
pub(crate) struct Clipboard {
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) depth: i32,
    /// zMin from the copy selection; paste always restores blocks at z_anchor..z_anchor+depth-1.
    pub(crate) z_anchor: i32,
    /// Flat [dz * height * width + dy * width + dx]
    pub(crate) block_types: Vec<u8>,
    pub(crate) paints: Vec<u8>,
    /// Optional per-column footprint (a copy from a non-rectangular selection): a row-major
    /// `width*height` bitset, bit `dy*width+dx` set = that column pastes. `None` = full box (today's
    /// behaviour). This is deliberately separate from `ignore_air`: air (bt 0) is a real, pasteable
    /// value, so "outside the shape" and "an air voxel" must not collide. The dense block/paint
    /// arrays are still full `width*height*depth` — the mask only gates which columns get written.
    /// Rotated/mirrored in lockstep with the data (`rotate_clipboard_inner` et al.); persisted by
    /// prefab save (a shaped clipboard writes `EPFAB\x02` with a footprint section; rectangular
    /// clipboards stay on `EPFAB\x01`).
    pub(crate) mask: Option<Vec<u8>>,
    /// Where this clipboard came from in absolute/server coordinates (`.epfab` `ORGN` section,
    /// ROADMAP-LINK 21.6). Set by `copy_selection` / `load_prefab`; every rotate/mirror drops it
    /// (a transformed clipboard no longer corresponds to the box). Every other producer leaves it
    /// `None`.
    pub(crate) origin: Option<PrefabOrigin>,
}

/// `.epfab` provenance (`ORGN` section) — identical layout to VuencLink's `PrefabOrigin`
/// (`apps/vuenclink/src-tauri/src/world/prefab_interchange.rs`); the two codecs are pinned by the
/// same golden hex fixture. `dx → +ax`, `dy → +ay` (server z), `dz → +az` (height).
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PrefabOrigin {
    pub(crate) ax: i32,
    pub(crate) ay: i32,
    pub(crate) az: i32,
    /// 0 copied from a VuencEdit world · 1 copied inside a placement of a round-trip prefab ·
    /// 2 exported by VuencLink.
    pub(crate) source: u8,
    /// Round-trip id (VuencLink's base-store key); 0 = none.
    pub(crate) rtid: u64,
}

impl Clipboard {
    fn info(&self) -> ClipboardInfo {
        ClipboardInfo {
            width: self.width, height: self.height, depth: self.depth,
            z_anchor: self.z_anchor, masked: self.mask.is_some(),
            origin: self.origin,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct ClipboardInfo {
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) depth: i32,
    pub(crate) z_anchor: i32,
    /// True when the clipboard carries a non-rectangular footprint (paste skips unmasked columns).
    pub(crate) masked: bool,
    /// Provenance, `null` when the clipboard has none (serialises camelCase).
    pub(crate) origin: Option<PrefabOrigin>,
}

/// A paste that is known to equal a round-trip prefab cell for cell (ROADMAP-LINK 21.6 §3.2):
/// `(x, y, z)` is where the clipboard's `(0,0,0)` landed in world coordinates and `(ax, ay, az)`
/// the server coordinates that cell stands for. `copy_selection` uses it to derive an origin for a
/// sub-box copied out of the pasted area. Cleared on world load/close and on every undo/redo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Placement {
    pub(crate) x: i32, pub(crate) y: i32, pub(crate) z: i32,
    pub(crate) w: i32, pub(crate) h: i32, pub(crate) d: i32,
    pub(crate) ax: i32, pub(crate) ay: i32, pub(crate) az: i32,
    pub(crate) rtid: u64,
}

/// Newest-last cap for `WorldState.paste_placements`.
pub(crate) const MAX_PLACEMENTS: usize = 8;

/// The origin a copy of box `(x1,y1)..(x2,y2)`, `z_min..=z_max` should carry, given the recorded
/// placements and the world's absolute chunk offset (`abs_min_*16`). See §3.1.
pub(crate) fn derive_copy_origin(
    placements: &[Placement],
    abs_min_x: i32, abs_min_y: i32,
    x1: i32, y1: i32, x2: i32, y2: i32, z_min: i32, z_max: i32,
) -> Option<PrefabOrigin> {
    // Newest first: a later paste that merely overlaps the box makes the claim ambiguous even if
    // an older placement contains it (the newer paste overwrote part of it).
    for p in placements.iter().rev() {
        let inside = x1 >= p.x && x2 < p.x + p.w
            && y1 >= p.y && y2 < p.y + p.h
            && z_min >= p.z && z_max < p.z + p.d;
        if inside {
            return Some(PrefabOrigin {
                ax: p.ax + (x1 - p.x), ay: p.ay + (y1 - p.y), az: p.az + (z_min - p.z),
                source: 1, rtid: p.rtid,
            });
        }
        let disjoint = x2 < p.x || x1 >= p.x + p.w
            || y2 < p.y || y1 >= p.y + p.h
            || z_max < p.z || z_min >= p.z + p.d;
        if !disjoint { return None; }
    }
    Some(PrefabOrigin {
        ax: abs_min_x * 16 + x1, ay: abs_min_y * 16 + y1, az: z_min, source: 0, rtid: 0,
    })
}

/// Test a linear bit in a row-major bitset (used for clipboard footprints and selection masks).
#[inline]
fn bit_set(bits: &[u8], i: usize) -> bool {
    bits.get(i >> 3).is_some_and(|b| b & (1u8 << (i & 7)) != 0)
}

/// Resolve the mask an edit should honour, given the selection rect the frontend passed.
///
/// `SelectionMask` itself is `voxel-core`'s (the renderers and the mesher there consult it); what
/// lives here is *when the mask is trusted*. It sits on `WorldState` (same pattern as `view_cap_z`)
/// so mask-aware edit commands read it off state instead of growing a base64 IPC param on ~13
/// signatures, and it is cleared on world load/close (see `load_world`/`close_world`).
/// Returns an owned clone (5–122 KB) ONLY when a stored mask's bbox exactly matches the rect, so
/// the caller can then `world.take()` (mutably borrowing `ws`) while still holding the mask across
/// the edit closure. `None` → the command runs rect-only, its original behaviour. This is the single
/// place the fail-safe rect-equality rule is applied; every mask-aware command funnels through it.
pub(crate) fn active_mask(ws: &WorldState, x1: i32, y1: i32, x2: i32, y2: i32) -> Option<SelectionMask> {
    ws.selection_mask.as_ref().filter(|m| m.matches_rect(x1, y1, x2, y2)).cloned()
}

/// The mask a sculpt flush should shape-clip to: the stored mask when `clip_rect` is set and the
/// mask's bbox equals it (the usual `active_mask` rule), else `None` (rect-only).
fn sculpt_mask(ws: &WorldState, clip_rect: Option<[i32; 4]>) -> Option<std::sync::Arc<SelectionMask>> {
    let [x1, y1, x2, y2] = clip_rect?;
    active_mask(ws, x1, y1, x2, y2).map(std::sync::Arc::new)
}

/// A single block position for the paint_blocks command.
/// z = None → resolve surface_z in Rust; z = Some(v) → write at that exact level.
#[derive(serde::Deserialize)]
struct PaintBlock {
    x: i32,
    y: i32,
    z: Option<i32>,
}

/// Per-stroke float height workspace for live 2D sculpting (row 6). A sculpt stroke is a run of
/// `sculpt_terrain` calls sharing one `group_id`; integer heights would round away the sub-block
/// deltas of a soft/airbrush stamp on every call, freezing low-weight rim columns against a fixed
/// BAYER threshold. `fheight` caches each touched column's *precise* float height across the whole
/// stroke: mode math reads/writes it, and only its dithered round is committed to the world, so
/// fractions accumulate and a 0.3-weight column crosses the next integer every ~3 stamps.
///
/// ⚠️ It is a cache of "world height + residual" and is stale the instant the world changes under
/// it by anything that isn't this stroke. Invalidation (clear to `None`) is owned by four choke
/// points and MUST stay exhaustive: `with_edit_inner` on any group mismatch (incl. `None` — every
/// non-sculpt edit), `step_history`, `load_world`'s swap, and `close_world`.
/// Keyed by a monotonic `group_id` that can never be reused, so an abandoned session (stroke
/// released with no further calls) is safe to leave until the next non-matching edit reaps it.
///
/// `carve_ref` is Carve's own stroke state: the **pre-stroke** surface height of every column any
/// Carve stamp of this stroke has touched (plus a one-column gradient ring), captured lazily at
/// the start of each stamp before it writes. Carve cuts against this reference rather than the
/// live world, so a held click re-stamps the same hollow (idempotent) and a drag cuts an even
/// trench instead of compounding terraces. The two caches describe the same columns, so a stamp
/// of one kind invalidates the other: a Carve stamp clears `fheight`, any non-Carve stamp clears
/// `carve_ref` (a Shift → temporary-Smooth mid-stroke shares the `group_id`). Rock still leaves
/// no session behind (`sculpt_persists_session`); Carve does, but only when it has a group.
pub(crate) struct SculptSession {
    pub(crate) group_id: u64,
    pub(crate) fheight: HashMap<(i32, i32), f64>,
    pub(crate) carve_ref: HashMap<(i32, i32), i32>,
}

impl SculptSession {
    pub(crate) fn new(group_id: u64) -> Self {
        SculptSession { group_id, fheight: HashMap::new(), carve_ref: HashMap::new() }
    }
}

/// Bytes in one band (8 KiB: 4 KiB of block bytes, then 4 KiB of paint).
const BAND_SPAN: usize = 8192;

/// Which bands of one chunk changed — bit `b` = band `b`. `num_bands ≤ 16` for both real formats
/// (`parse_world_inner` refuses anything larger, so the mask can't silently truncate). Over-marking
/// a band costs a few KB of redundant I/O; under-marking is data loss, so every producer errs wide.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct BandMask(u16);

impl BandMask {
    const ALL: BandMask = BandMask(u16::MAX);
    const MAX_BANDS: usize = 16;

    fn band(b: usize) -> BandMask { BandMask(1 << b.min(Self::MAX_BANDS - 1)) }
    /// Bands `lo..=hi`.
    fn range(lo: usize, hi: usize) -> BandMask {
        let (lo, hi) = (lo.min(Self::MAX_BANDS - 1), hi.min(Self::MAX_BANDS - 1));
        BandMask(((1u32 << (hi + 1)) - (1u32 << lo)) as u16)
    }
    #[cfg(test)]
    fn contains(self, b: usize) -> bool { b < Self::MAX_BANDS && self.0 & (1 << b) != 0 }
    /// Maximal runs of set bits as inclusive `(first, last)` band pairs, ascending.
    fn runs(self) -> impl Iterator<Item = (usize, usize)> {
        let mut m = self.0 as u32;
        std::iter::from_fn(move || {
            if m == 0 { return None; }
            let lo = m.trailing_zeros();
            let run = (m >> lo).trailing_ones();
            m &= !(((1u32 << run) - 1) << lo);
            Some((lo as usize, (lo + run - 1) as usize))
        })
    }
}

impl std::ops::BitOr for BandMask {
    type Output = BandMask;
    fn bitor(self, o: BandMask) -> BandMask { BandMask(self.0 | o.0) }
}

/// A dirty set: chunk → the bands of it that changed.
type DirtyMap = FxHashMap<(i32, i32), BandMask>;

/// Bytes the set owes, clamped to each chunk's real span (so `BandMask::ALL` on a 64z world is 32 KB,
/// not 128 KB). Drives the compaction and incremental-save decline thresholds, which used to be
/// `chunks × chunk_size`.
fn dirty_bytes(world: &LoadedWorld, dirty: &DirtyMap) -> u64 {
    let mut total = 0u64;
    for (&(cx, cy), &mask) in dirty {
        let Some((addr, cend)) = world.chunk_range(cx, cy) else { continue };
        for (b0, b1) in mask.runs() {
            let s = addr + b0 * BAND_SPAN;
            if s < cend { total += ((addr + (b1 + 1) * BAND_SPAN).min(cend) - s) as u64; }
        }
    }
    total
}

/// The dirty set as absolute file spans `(file_off, cx, cy, bytes)`, one per maximal run of dirty
/// bands, sorted by offset. The one emitter all three sinks (journal tick, WAL, in-place save) share
/// so they can't drift. Borrowed from the mapping, never copied. ⚠️ Clamped to `chunk_range`'s real
/// end, never `bytes.len()` or the nominal chunk size: a short-span chunk ends early, and a run
/// reaching past it would capture the neighbour's bytes. Overlapping spans (a chunk overlapping its
/// neighbour) stay correct because every span is read from the same mapping at one instant.
fn dirty_spans<'a>(world: &'a LoadedWorld, dirty: &DirtyMap) -> Vec<(u64, i32, i32, &'a [u8])> {
    let mut out = Vec::with_capacity(dirty.len());
    for (&(cx, cy), &mask) in dirty {
        // A dirty coord the world doesn't have can't happen (the layout is fixed for a loaded
        // world's lifetime), but skipping beats writing at a bogus offset if it ever did.
        let Some((addr, cend)) = world.chunk_range(cx, cy) else { continue };
        for (b0, b1) in mask.runs() {
            let s = addr + b0 * BAND_SPAN;
            if s >= cend { continue; }
            let e = (addr + (b1 + 1) * BAND_SPAN).min(cend);
            out.push((s as u64, cx, cy, &world.bytes[s..e]));
        }
    }
    out.sort_unstable_by_key(|s| s.0);
    out
}

/// The four horizons a `DirtyState` tracks "changed since". They advance on their own cadence and
/// are discharged at different times — a chunk can be flushed to the journal (clearing `Journal`)
/// while still owing a write to `disk_image.path` (`Disk` untouched), still counting toward
/// journal-compaction accounting (`Base`, reset when a save re-bases a *Source* autosave lineage,
/// 18.9) and toward a *Clone* lineage's (`Load`, monotone for the session — see `AutosaveBase`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Horizon { Journal, Disk, Base, Load }

impl Horizon {
    /// Every horizon: what an edit, a header write or a trailer change marks.
    pub(crate) const ALL: [Horizon; 4] = [Horizon::Journal, Horizon::Disk, Horizon::Base, Horizon::Load];
    /// What adopting sidecars on load marks (plan §6.2): owed to the journal, the file and the
    /// autosave base, but **not** `Load` — the world isn't "unsaved" for that alone, and a *Clone*
    /// lineage compares the trailer against the temp's own tail (`tail_rewritten`) instead.
    pub(crate) const ADOPTED: [Horizon; 3] = [Horizon::Journal, Horizon::Disk, Horizon::Base];
}

/// What one `Horizon` is owed, i.e. what changed since it: chunk bands, header bytes 0..192, and the trailer.
#[derive(Default)]
pub(crate) struct Owed {
    /// Band-granular (18.13): a chunk maps to the `BandMask` of bands that changed, and a merge
    /// ORs the masks, so a one-block edit owes the journal/WAL/file one 8 KB band, not the chunk.
    chunks: DirtyMap,
    /// Header bytes 0..192 have no `(cx,cy)` of their own — `set_spawn_pos`/`rename_world` write
    /// header fields directly and bypass `with_edit`, so they mark this via `mark_header`.
    header: bool,
    /// The trailer (signs + command blocks) changed (27.0b). Set, cleared and seq-gated exactly
    /// like `header`; the trailer bytes themselves always come from `LoadedWorld::file_image`, so
    /// this only says *whether* a writer owes the tail.
    trailer: bool,
}

impl Owed {
    /// Nothing is owed to this horizon.
    pub(crate) fn is_clean(&self) -> bool { self.chunks.is_empty() && !self.header && !self.trailer }

    /// A writer caught this horizon up (chunks, header and trailer together). Callers gate it on
    /// `DirtyState::seq` — see that field.
    pub(crate) fn discharge(&mut self) {
        self.chunks.clear();
        self.header = false;
        self.trailer = false;
    }
}

/// Chunk-level (and header/trailer) dirty tracking for incremental autosave/save (audit C2): one
/// `Owed` per `Horizon`, indexed as `dirty[Horizon::Disk]`. `mark_*` loop over a horizon set
/// (`Horizon::ALL`, or `Horizon::ADOPTED` for sidecar adoption), so no site names a subset by hand.
#[derive(Default)]
pub(crate) struct DirtyState {
    horizons: [Owed; 4],
    /// Sidecars were adopted into the trailer on load (plan §6.2) and no save to the world's own
    /// path has written them in yet: that save renames them `*.adopted` (`WorldState::adopted`).
    trailer_adopt_pending: bool,
    /// Monotonic counter bumped by every `mark_*` **and** by `clear_all`, i.e. by every event that
    /// can make a previously-captured view of this struct stale. A flush that captured its work
    /// under a *read* guard and released it before mutating this struct (the save path in
    /// `try_incremental_save` / `record_full_write`) compares the value it saw against the current
    /// one: unchanged proves nothing interleaved, so the entries it wrote can be cleared. Changed
    /// means an edit — or a whole world load/close — landed in the window, and the sets are left
    /// **over-approximate** instead. That asymmetry is the point: re-writing a chunk that was
    /// already correct costs a few KB, while clearing one that wasn't written silently drops that
    /// edit from the user's file forever. Never reset (not even by `clear_all`), so a stale capture
    /// from before a world swap can never compare equal to a fresh counter.
    seq: u64,
    /// Bumped by every trailer change (`mark_trailer`) and nothing else: `EditResult.records.seq`
    /// and `get_records`' `seq`, which the frontend compares to know when to refetch the records.
    /// Separate from `seq` on purpose: that one means "something a save owes changed" and gates
    /// the save/sculpt staleness checks. Never reset, like `seq`.
    pub(crate) records_seq: u64,
}

/// Record that `chunks` bytes just changed: mark them dirty for the save/journal machinery **and**
/// drop their `top_band_hint` entries. Every edit path must go through this rather than calling
/// `DirtyState::mark_chunks` directly, because the two must never be done apart — a chunk whose
/// bytes changed without its hint being cleared can read as air forever after (`TopBandHints`).
///
/// ⚠️ **`mark_chunks` completeness is the hint's correctness proof.** That property is already
/// load-bearing for `try_incremental_save`, which self-detects a missed hook site ("⌘S becomes a
/// silent no-op") and is guarded by the ground-truth diff test in this file's suite. Two consumers,
/// one invariant, one existing test — a new edit path that forgets this breaks both at once, which
/// is the point.
///
/// `world` is passed explicitly rather than reached through `ws.world` because `step_history`
/// has `take()`n it out of the state by the time they call this.
///
/// Header-only writers (`set_spawn_pos`, `set_player_pos`, `rename_world`) touch
/// bytes 0..192 — no chunk's bytes, hence no hint — and correctly call `mark_header` instead.
fn mark_dirty_chunks(dirty: &mut DirtyState, world: Option<&LoadedWorld>, chunks: &[(i32, i32, BandMask)]) {
    if let Some(w) = world {
        for &(cx, cy, _) in chunks { w.invalidate_derived_one(cx, cy); }
    }
    dirty.mark_bands(chunks.iter().copied());
}

impl DirtyState {
    /// ⚠️ Call `mark_dirty_chunks` instead from any path that changed a chunk's **bytes** — this
    /// only updates the save/journal bookkeeping and leaves the `top_band_hint` cache stale.
    pub(crate) fn mark_bands<I: IntoIterator<Item = (i32, i32, BandMask)>>(&mut self, chunks: I) {
        self.seq = self.seq.wrapping_add(1);
        for (cx, cy, m) in chunks {
            for h in &mut self.horizons {
                let e = h.chunks.entry((cx, cy)).or_default();
                *e = *e | m;
            }
        }
    }

    /// Whole-chunk form of `mark_bands`, for callers that only know which chunks changed (journal
    /// recovery replays spans by offset) — over-marks every band, which is always safe.
    pub(crate) fn mark_chunks<I: IntoIterator<Item = (i32, i32)>>(&mut self, chunks: I) {
        self.mark_bands(chunks.into_iter().map(|(cx, cy)| (cx, cy, BandMask::ALL)));
    }

    pub(crate) fn mark_header(&mut self) {
        self.seq = self.seq.wrapping_add(1);
        for h in &mut self.horizons { h.header = true; }
    }

    /// A record edit (or a replayed tail) changed the trailer: every horizon owes it, and
    /// `records_seq` moves so the frontend refetches `get_records`. Called from `finish_edit` and
    /// undo/redo when their record op log is non-empty (27.8a-1).
    pub(crate) fn mark_trailer(&mut self) {
        self.seq = self.seq.wrapping_add(1);
        self.records_seq = self.records_seq.wrapping_add(1);
        self.mark_trailer_in(Horizon::ALL);
    }

    /// Sidecars were adopted on load (plan §6.2): the trailer is owed to `Horizon::ADOPTED` — every
    /// horizon but `Load`, since the world isn't "unsaved" for that alone.
    pub(crate) fn mark_adopted(&mut self) {
        self.seq = self.seq.wrapping_add(1);
        self.mark_trailer_in(Horizon::ADOPTED);
        self.trailer_adopt_pending = true;
    }

    fn mark_trailer_in<const N: usize>(&mut self, set: [Horizon; N]) {
        for s in set { self[s].trailer = true; }
    }

    /// Called on world load/close — nothing prior to this instant is owed to anything, since
    /// there's either no world or a brand-new one with no journal/disk-image history yet.
    pub(crate) fn clear_all(&mut self) {
        self.seq = self.seq.wrapping_add(1);
        for h in &mut self.horizons { h.discharge(); }
        self.trailer_adopt_pending = false;
    }
}

impl std::ops::Index<Horizon> for DirtyState {
    type Output = Owed;
    fn index(&self, s: Horizon) -> &Owed { &self.horizons[s as usize] }
}

impl std::ops::IndexMut<Horizon> for DirtyState {
    fn index_mut(&mut self, s: Horizon) -> &mut Owed { &mut self.horizons[s as usize] }
}

/// What we believe is currently on disk at `path`, byte-identical to `world.bytes` — established at
/// `load_world` for the non-zip case (the staged temp is an exact copy of the source file, which is
/// exactly `world.bytes`) and re-established by every successful save. Consumed by the
/// incremental-save eligibility check (`try_incremental_save`, audit C2 Stage 4), which is the only
/// reader: if this is `None`, or describes a different path, or no longer matches the file actually
/// on disk, the save falls back to a full atomic write.
pub(crate) struct DiskImage {
    path: std::path::PathBuf,
    /// Length and modification time as of our own last write. Re-checked against a fresh
    /// `metadata()` before any in-place save, so a destination that something else (the game, a
    /// sync client, a second editor instance) has touched since is detected and declined. Both are
    /// meaningless when `compressed` — eligibility rejects on that flag before consulting them.
    len: u64,
    mtime: std::time::SystemTime,
    /// Last write to `path` was a zip — an incremental in-place update is impossible from it.
    compressed: bool,
    /// `file_id_of` at the same instant (18.9) — what lets this image seed an autosave *Source*
    /// lineage (`FileIdentity`) without a second, racier `metadata()` call.
    file_id: (u64, u64),
}

/// Sidecars adopted on load (plan §6.2): the world path they belong to, the sidecar files, and
/// how many records each brought in (for `WorldMeta.records_adopted` / `get_records`).
#[derive(Clone, Debug, Default)]
pub(crate) struct AdoptedSidecars {
    pub(crate) world_path: std::path::PathBuf,
    pub(crate) files: Vec<std::path::PathBuf>,
    pub(crate) counts: RecordCounts,
}

#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
pub struct RecordCounts {
    pub signs: u32,
    pub cmds: u32,
}

impl DiskImage {
    fn from_metadata(path: &std::path::Path, md: &fs::Metadata, compressed: bool) -> Self {
        DiskImage {
            path: path.to_path_buf(),
            len: md.len(),
            mtime: md.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
            compressed,
            file_id: file_id_of(md),
        }
    }

    fn from_identity(id: FileIdentity, compressed: bool) -> Self {
        DiskImage {
            mtime: std::time::UNIX_EPOCH + std::time::Duration::from_nanos(id.mtime_ns),
            path: id.path, len: id.len, compressed, file_id: id.file_id,
        }
    }

    fn identity(&self) -> FileIdentity {
        FileIdentity { path: self.path.clone(), len: self.len, mtime_ns: system_time_ns(self.mtime), file_id: self.file_id, content: 0 }
    }
}

/// A stable-ish identity for a file on disk: `(dev, ino)` on Unix; on Windows `creation_time` from
/// the stable `MetadataExt` (`file_index` is still unstable). Our atomic saves rename a fresh file
/// into place, so this changes on every full save — it is what catches a sync client replacing the
/// file with an identical length and mtime. Belt and braces with `len` + `mtime`, never alone: NTFS
/// "tunnelling" can hand a replacement file the old creation time, and other platforms get `(0, 0)`.
fn file_id_of(md: &fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    { use std::os::unix::fs::MetadataExt; (md.dev(), md.ino()) }
    #[cfg(windows)]
    { use std::os::windows::fs::MetadataExt; (md.creation_time(), 0) }
    #[cfg(not(any(unix, windows)))]
    { let _ = md; (0, 0) }
}

fn system_time_ns(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

/// Identity of the user's world file as last written (or loaded) by us — the base an autosave
/// *Source* lineage replays onto (18.9). Persisted in `autosave.meta.json` so recovery can prove the
/// file is still byte-for-byte that base before replaying anything over it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub(crate) struct FileIdentity {
    path: std::path::PathBuf,
    len: u64,
    mtime_ns: u64,
    file_id: (u64, u64),
    /// 31.7: a content fingerprint the filesystem can't give — for a zip world, the entry's CRC-32 and
    /// uncompressed size. 0 for everything else. `check()` ignores it (it only re-stats the file).
    #[serde(default)]
    content: u64,
}

/// Whether an autosave base file still matches its recorded `FileIdentity`. Reported to the
/// Recovery modal as `base_status` so it can explain a refusal before the user clicks Recover.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum BaseStatus {
    Ok,
    /// The file exists but something (a later save, the game, a sync client) wrote it since.
    Changed,
    /// The file can't be stat'ed at all — moved, deleted, or on a drive that isn't mounted.
    Missing,
    /// `.emod` bases only (26.6): another writer appended to the file since, but its prefix still
    /// holds the base state, so recovery rebuilds it as an unsaved copy (never in place).
    Copy,
}

impl FileIdentity {
    fn of(path: &std::path::Path, md: &fs::Metadata) -> Self {
        FileIdentity {
            path: path.to_path_buf(),
            len: md.len(),
            mtime_ns: md.modified().map(system_time_ns).unwrap_or(0),
            file_id: file_id_of(md),
            content: 0,
        }
    }

    fn check(&self) -> BaseStatus {
        match fs::metadata(&self.path) {
            Err(_) => BaseStatus::Missing,
            Ok(md) if FileIdentity { content: self.content, ..FileIdentity::of(&self.path, &md) } == *self => BaseStatus::Ok,
            Ok(_) => BaseStatus::Changed,
        }
    }
}

/// Bound on `template_surface_cache` entries (§5, 2026-08 memory-efficiency pass): each entry is a
/// 1 KB decoded surface, and both callers (`composite_template_full`'s whole-footprint PNG export
/// overlay, `fetch_template_tile`'s panning fetches) could otherwise grow it to the size of the
/// whole template with no eviction — `export_png` with the overlay on used to cache a surface for
/// every chunk of Eden.eden's 180×180 grid in one shot (~32 MB).
const TEMPLATE_SURFACE_CACHE_LIMIT: usize = 16384; // ~16 MB

/// Bounded cache of decoded template surfaces, insertion-order eviction (like the frontend's
/// `swatchCache`) — a template surface is cheap to recompute (`decode_template_surface` just
/// re-decodes one RLE chunk column), so LRU-on-read precision isn't worth the bookkeeping.
/// `order` mirrors `map`'s keys exactly: every insert site checks `contains_key` first (never
/// re-inserting a live key), and eviction always pops both in lockstep.
#[derive(Default)]
struct TemplateSurfaceCacheState {
    map: HashMap<(i32, i32), Box<[[u8; 4]; 256]>>,
    order: VecDeque<(i32, i32)>,
}

/// Interior-mutable wrapper (audit H2) — mirrors `LampIndex`'s rationale exactly: the `Mutex` is
/// what lets `fetch_template_tile` (the panning hot path) memoise decoded surfaces while its
/// caller holds only a **read** guard on `WorldState`, instead of the exclusive write guard this
/// cache used to force on every tile fetch with the template overlay on.
#[derive(Default)]
pub(crate) struct TemplateSurfaceCache(Mutex<TemplateSurfaceCacheState>);

impl TemplateSurfaceCache {
    fn guard(&self) -> std::sync::MutexGuard<'_, TemplateSurfaceCacheState> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn contains_key(&self, key: &(i32, i32)) -> bool {
        self.guard().map.contains_key(key)
    }

    pub(crate) fn get(&self, key: &(i32, i32)) -> Option<Box<[[u8; 4]; 256]>> {
        self.guard().map.get(key).cloned()
    }

    /// Insert a freshly decoded surface. Caller must have already checked `contains_key` (every
    /// call site does, to skip re-decoding) — inserting an already-present key would desync
    /// `order` from `map`.
    pub(crate) fn insert(&self, key: (i32, i32), value: Box<[[u8; 4]; 256]>) {
        let mut g = self.guard();
        g.map.insert(key, value);
        g.order.push_back(key);
        while g.order.len() > TEMPLATE_SURFACE_CACHE_LIMIT {
            if let Some(evicted) = g.order.pop_front() {
                g.map.remove(&evicted);
            }
        }
    }

    pub(crate) fn clear(&self) {
        let mut g = self.guard();
        g.map.clear();
        g.order.clear();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.guard().map.len()
    }
}

/// Where an autosave journal's base image lives (ROADMAP-EDIT 18.9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum AutosaveBase {
    /// `autosave.base.eden`, a clone of the staged temp — the fallback for everything without a
    /// known on-disk twin (zip loads, recovered sessions, compressed saves, an externally modified
    /// source). Compacts from the monotone `Horizon::Load`: that is what makes a clone of a temp being
    /// mutated under MAP_SHARED (or stale under MAP_PRIVATE) sound — see `autosave_world_inner`.
    Clone,
    /// The user's world file itself, still matching this identity. No copy at all; compacts from
    /// `Horizon::Base`, which a save's re-base resets — that reset is what bounds compaction by the
    /// edits since the last save (Stage 8 P-1b).
    Source(FileIdentity),
    /// An `.emod` session's file at a given COMMIT (26.6): the journal replays onto the own-format
    /// export of that state, which reproduces the session's temp. No copy, like `Source` (compacts
    /// from `Horizon::Base`); every in-place `.emod` save re-bases onto its own commit.
    Emod(emod::EmodBase),
    /// 37.N4b: a native `.emod` session, whose session file is the autosave (format 3, save plan
    /// §4). **In memory only**: a format-3 meta carries it in `AutosaveInfo::session` with
    /// `base: None`, so a build that predates format 3 still parses the meta and refuses it. Its
    /// `len` / commit are those of the last meta this lineage wrote (meaningless until
    /// `journal_written`).
    #[serde(skip)]
    Session(SessionBase),
}

/// A format-3 autosave (37.N4b, save plan §4.1): the native session's own file, recoverable by
/// truncating it to `len` and opening it. Persisted as `AutosaveInfo::session`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub(crate) struct SessionBase {
    /// The session file, in the claimed autosave dir (beside the meta).
    pub(crate) file: std::path::PathBuf,
    /// Its truncation point after the tick's commit: recovery cuts everything after it.
    pub(crate) len: u64,
    /// That commit; recovery checks the file still ends there at `len`.
    pub(crate) commit_offset: u64,
    pub(crate) commit_crc: u32,
    pub(crate) commit_seq: u32,
    /// The user's `.emod` as of open or our last save (`None`: a world with no file of its own).
    pub(crate) user: Option<emod::EmodBase>,
}

impl SessionBase {
    fn new(file: std::path::PathBuf, committed: Option<(u64, eden_format::emod::CommitRef)>, user: Option<emod::EmodBase>) -> SessionBase {
        let (len, c) = committed.unwrap_or((0, eden_format::emod::CommitRef { offset: 0, crc: 0, seq: 0 }));
        SessionBase { file, len, commit_offset: c.offset, commit_crc: c.crc, commit_seq: c.seq, user }
    }

    pub(crate) fn commit(&self) -> eden_format::emod::CommitRef {
        eden_format::emod::CommitRef { offset: self.commit_offset, crc: self.commit_crc, seq: self.commit_seq }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct AutosaveLineage {
    base_id: [u8; 16],
    base: AutosaveBase,
    /// False until a tick has written this lineage's journal (a re-base or recovery establishes
    /// the lineage before any journal exists) — the next tick then writes a fresh one.
    journal_written: bool,
}

/// Everything a world carries in from its source, for [`WorldState::install_world`] (45.1).
/// `Default` = no source (close).
#[derive(Default)]
pub(crate) struct Provenance {
    pub(crate) temp: Option<std::path::PathBuf>,
    pub(crate) temp_shared: bool,
    pub(crate) disk_image: Option<DiskImage>,
    pub(crate) zip_identity: Option<FileIdentity>,
    pub(crate) emod: Option<emod::EmodSession>,
}

/// What [`WorldState::install_world`] swapped out. Drop it **outside** the world guard.
pub(crate) struct Swapped {
    pub(crate) old_world: Option<LoadedWorld>,
    pub(crate) old_temp: Option<std::path::PathBuf>,
    /// `overview_persist_candidate` of the outgoing world, taken before the reset.
    pub(crate) old_persist: Option<FileIdentity>,
    /// The new `world_epoch`.
    pub(crate) epoch: u64,
}

pub(crate) struct WorldState {
    pub(crate) world: Option<LoadedWorld>,
    pub(crate) clipboard: Option<Clipboard>,
    /// Round-trip paste placements (21.6 §3.2), newest last, capped at `MAX_PLACEMENTS`. Recorded
    /// only by `paste_at` when the pasted area equals the prefab cell for cell; **cleared on world
    /// load/close and on every undo/redo** (an undone paste must not leave a placement claiming
    /// unrelated content).
    pub(crate) paste_placements: Vec<Placement>,
    pub(crate) undo_stack: VecDeque<UndoEntry>,
    pub(crate) redo_stack: VecDeque<UndoEntry>,
    /// Running byte totals for `undo_stack`/`redo_stack`, kept in sync by `push_undo`/`pop_undo`
    /// (and reset to 0 wherever the stacks are `.clear()`'d) so budget accounting never re-sums
    /// the whole stack (audit M2).
    pub(crate) undo_bytes: usize,
    pub(crate) redo_bytes: usize,
    /// Cached logical-unit counts for `undo_stack`/`redo_stack` — what `count_undo_groups` would
    /// return, maintained incrementally by the same four functions that maintain
    /// `undo_bytes`/`redo_bytes` (`push_undo`/`pop_undo`/`trim_stack`, plus the two `clear_*`).
    /// Every `EditResult` reports both depths, so recomputing them meant walking the whole
    /// `VecDeque` twice per edit — and `trim_stack` won't evict a ~50-byte sparse entry until the
    /// stack holds ~2M of them, so that walk is unbounded in practice (3D-pipeline audit Finding
    /// 14; identical bug class to the byte accounting audit M2 fixed).
    ///
    /// ⚠️ This is **not** `stack.len()` — contiguous entries sharing the same `Some(g)` collapse.
    /// Every mutation therefore goes through `starts_new_group` against the *neighbouring* entry:
    /// the new back for a push/pop, the new front for a `trim_stack` eviction.
    pub(crate) undo_groups: usize,
    pub(crate) redo_groups: usize,
    /// Ceiling (bytes) each of `undo_stack`/`redo_stack` is trimmed to independently — see
    /// `trim_stack`. User-configurable via `set_undo_budget` (memory-budget presets, §1c of the
    /// 2026-08 memory-efficiency pass); clamped server-side to `16..=512 MB`.
    pub(crate) undo_budget: usize,
    /// Byte budget for the overview raster (18.15): the memory preset's Low 16 / Balanced 32 /
    /// High 64 MB, via `set_overview_budget`. Picks the raster's granularity when it is built.
    pub(crate) overview_budget: usize,
    /// The native `.emod` arena's cap (37.N5b): the memory preset's Low 32 / Balanced 64 / High 128 MB, via
    /// `set_world_cache_budget`. A session opens with it (`emod_native::session_cap`); the command also
    /// re-caps a live one. Kept for mapped worlds too, so an `.emod` opened later picks it up.
    pub(crate) world_cache_budget: usize,
    /// Path to the decompressed temp file when the current world was opened from a zip.
    /// Deleted after the mmap is dropped on next world load.
    pub(crate) temp_path: Option<std::path::PathBuf>,
    /// True when `world.bytes` is a `MAP_SHARED` mapping of `temp_path` (18.11), so after an msync
    /// the temp file *is* the world image and a full save can clone/copy it. False for
    /// `MAP_PRIVATE` fallback (edits never reach the temp) and for anything not staged by a load.
    pub(crate) temp_shared: bool,
    /// Read-only mmap of Eden.eden template (loaded on demand via load_eden_template).
    /// Arc'd so long-running readers (e.g. expand_world) can clone a cheap
    /// reference and release the AppState lock instead of holding it for the whole operation.
    pub(crate) template_bytes: Option<std::sync::Arc<Mmap>>,
    /// Absolute (tx, tz) chunk coords → byte offset into template_bytes.
    /// Eden.eden uses i32+i32+u64 directory, different from regular saves.
    pub(crate) template_dir: FxHashMap<(i32, i32), usize>,
    /// Per-chunk surface colors: [r,g,b,a] for each of the 256 (lx*16+ly) positions.
    /// a=255 = solid block; a=0 = air column. 1 KB/chunk vs 32 KB for full raw. Bounded (§5) —
    /// see `TemplateSurfaceCache`.
    pub(crate) template_surface_cache: TemplateSurfaceCache,
    /// Optional texture pack loaded by the user (world-independent).
    pub(crate) texture_pack: Option<texturepack::TexturePack>,
    /// Lazily-built lamp (block type 72) position index — see `LampIndex`. Empty until first needed
    /// (night lighting is opt-in); cleared on world load/close; kept current by
    /// `with_edit`/`undo_edit`/`redo_edit` replaying their undo deltas into it. Enables an O(lamps)
    /// gather instead of an O((16+2r)³) region scan, so the lamp radius can be a user slider.
    pub(crate) lamp_index: LampIndex,
    /// Cutaway view: when Some(cap), every top-down render and every surface-consulting edit path
    /// behaves as if the world ended at z == cap — the map shows the cave interior, and drawing /
    /// terrain-paste / the cursor readout target the highest block *at or below* the cap. `None`
    /// (the default) = normal "true surface" behaviour. Cleared on world load/close.
    pub(crate) view_cap_z: Option<i32>,
    /// Relief (hillshade) strength for the top-down map, percent of `render::RELIEF_BASE`; `None` =
    /// off (Stage 13.2). Same idiom as `view_cap_z` — backend state, so `fetch_tile` and every edit
    /// patch agree without a per-command argument — but a *preference*, not per-world: it survives
    /// world load/close, and the frontend re-sends it after every load anyway.
    pub(crate) view_relief: Option<u8>,
    /// The 2D map's current level-of-detail step, mirrored from the frontend by `set_view_lod`
    /// (audit M3). Edit patches are rendered at this LOD instead of always at full resolution:
    /// editing while zoomed out to 0.1 px/block used to ship 100× more pixels than the screen can
    /// display. Backend state rather than a per-command parameter for exactly the reason
    /// `view_cap_z` is — otherwise all 11 editing commands would grow a `lod` argument. 1 = full
    /// resolution (the value every non-tiled render mode reports, and the default).
    pub(crate) view_lod: u32,
    /// Live-sculpt-stroke float height workspace (see `SculptSession`). `None` between strokes.
    /// Invalidated at the four choke points enumerated on `SculptSession`.
    pub(crate) sculpt_session: Option<SculptSession>,
    /// Active non-rectangular selection footprint (see `SelectionMask`). `None` = plain rectangular
    /// selection (the default). Set by `magic_wand_select` / `set_selection_mask`; cleared by
    /// `clear_selection_mask` and on world load/close. Edit commands only honour it when its bbox
    /// exactly matches the rect they were passed (`active_mask`).
    pub(crate) selection_mask: Option<SelectionMask>,
    /// The per-world fill plan (`worldgen::rebuild::cached_fill_plan`, 40.0): `fill_plan(world, None)`,
    /// filled on first use under a read guard (hence the `Mutex`), emptied with the world — at every
    /// site that clears `selection_mask` on a world swap. The ghost, Reset Land, both dialogs and
    /// both writers read it so they can't disagree.
    pub(crate) fill_plan: std::sync::Mutex<Option<Result<worldgen::rebuild::FillPlan, String>>>,
    /// The ghost layer's ring + cell cache (`worldgen::ghost`, 40.1). Its own state, never part of
    /// `LoadedWorld`; cleared wherever `fill_plan` is.
    pub(crate) ghost: worldgen::ghost::GhostState,
    /// Chunks (+ header) changed since the last journal append / disk write / autosave base image —
    /// see `DirtyState`. Cleared on world load/close, alongside everything else session-scoped.
    pub(crate) dirty: DirtyState,
    /// What we believe is currently on disk at the loaded world's source path — see `DiskImage`.
    /// `None` until `load_world` establishes it (or after a zip load, where it stays `None`).
    pub(crate) disk_image: Option<DiskImage>,
    /// The journaled-autosave lineage this session is writing — which base the journal replays onto
    /// and under what id — or `None` if none is established. Set by an `autosave_world` tick's
    /// discharge, by a save's re-base (`rebase_after_save_inner`, 18.9) and by recovery; cleared on
    /// load/close/discard so the next world always starts its own lineage rather than silently
    /// extending a stale one. Every change bumps `lineage_gen`.
    pub(crate) autosave: Option<AutosaveLineage>,
    /// **Autosave lineage, not world identity; see `world_epoch`.** Bumped by every change to
    /// `autosave` other than a tick's own discharge (re-base, load, close, recovery, discard), so
    /// it moves on every ⌘S. A tick captures it before its I/O and discharges only if it is
    /// unchanged — otherwise a tick in flight across a save or discard would restore a lineage
    /// whose files were just deleted (18.9 phase 0, plan §1.1). Never reset.
    pub(crate) lineage_gen: u64,
    /// The loaded world's identity (45.1): bumped **only** by [`WorldState::install_world`], i.e.
    /// exactly when `world` gets a different `LoadedWorld` or `None` (open, recovery, close). A
    /// save, an autosave tick, an edit, undo and redo never move it, so an edit that straddles a
    /// save still belongs to the same world. Sent as `WorldMeta`/`EditResult` `world_epoch`.
    /// Never reset.
    pub(crate) world_epoch: u64,
    /// The game's sidecars (`signs_<stem>.eden.dat`, `cmd_<stem>.eden.dat`) adopted into the
    /// trailer on load (27.0b, plan §6.2), until a save to the world's own path writes them in and
    /// renames them `*.adopted`. `None` when nothing was adopted. Reset on world load/close.
    pub(crate) adopted: Option<AdoptedSidecars>,
    /// A recovered world can't say whether its source had sidecars adopted (the adoption list isn't
    /// persisted, A-5). Set by recovery, cleared by [`WorldState::install_world`]; the first save to
    /// a `.eden` retires that file's sidecars for each kind the trailer holds (`take_adopted_for`).
    pub(crate) recovered_adoption_unknown: bool,
    /// Set when the world was opened from an `.emod` (26.4) — see `emod::EmodSession`. Cleared on
    /// load/close/recovery and by any successful save to a `.eden`/zip; an in-place `.emod` save
    /// (26.5) re-bases it instead.
    pub(crate) emod: Option<emod::EmodSession>,
    /// 31.7: the loaded zip's identity (archive stat + entry CRC/size), keying its persisted overview
    /// raster. Only meaningful while the world is unedited and has no `disk_image`.
    pub(crate) zip_identity: Option<FileIdentity>,
}

impl WorldState {
    /// True while the loaded world is a native `.emod` session (37.N2c: a `ColumnArena` over the
    /// session file).
    pub(crate) fn is_native(&self) -> bool {
        self.world.as_ref().is_some_and(|w| w.native.is_some())
    }

    /// The live native session's file, if the loaded world is one (37.N4b: never deleted by a
    /// re-base or a discard).
    pub(crate) fn live_session_file(&self) -> Option<&std::path::Path> {
        self.world.as_ref().and_then(|w| w.native.as_ref()).map(emod_native::NativeSession::path)
    }

    /// 37.N4a/N4e: a native session saves into its own `.emod` (⌘S, `emod::save_in_place`'s native
    /// branch) or, as Save As, into any `.emod` ([`emod_native::save_as_emod`]). A `.eden`/zip
    /// destination is refused with [`emod_native::SAVE_AS_REFUSAL`]: that's Save a Copy (37.N4c).
    pub(crate) fn refuse_save_as_if_native(&self, dest: &std::path::Path) -> Result<(), String> {
        if self.is_native() && !emod::is_emod_path(dest) { Err(emod_native::SAVE_AS_REFUSAL.to_string()) } else { Ok(()) }
    }

    /// How every top-down render and edit patch should draw right now (cutaway cap + relief).
    pub(crate) fn map_style(&self) -> MapStyle {
        MapStyle { cap: self.view_cap_z, relief: self.view_relief }
    }

    pub(crate) fn new() -> Self {
        WorldState {
            world: None,
            clipboard: None,
            paste_placements: Vec::new(),
            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),
            undo_bytes: 0,
            redo_bytes: 0,
            undo_groups: 0,
            redo_groups: 0,
            undo_budget: DEFAULT_UNDO_BYTE_BUDGET,
            overview_budget: overview::DEFAULT_OVERVIEW_BUDGET,
            world_cache_budget: emod_native::DEFAULT_CAP,
            temp_path: None,
            temp_shared: false,
            template_bytes: None,
            template_dir: FxHashMap::default(),
            template_surface_cache: TemplateSurfaceCache::default(),
            texture_pack: None,
            lamp_index: LampIndex::default(),
            view_cap_z: None,
            view_relief: None,
            view_lod: 1,
            sculpt_session: None,
            selection_mask: None,
            fill_plan: std::sync::Mutex::new(None),
            ghost: worldgen::ghost::GhostState::default(),
            dirty: DirtyState::default(),
            disk_image: None,
            autosave: None,
            lineage_gen: 0,
            world_epoch: 0,
            adopted: None,
            recovered_adoption_unknown: false,
            emod: None,
            zip_identity: None,
        }
    }

    /// The one per-world reset (45.1): installs `world` (`None` = close) with every per-world field
    /// reset, takes `p`'s provenance fields (`zip_identity` included, A-2), and bumps `lineage_gen`
    /// and `world_epoch`. The caller holds `clipboard_exclusive()` and this write guard (and
    /// `durability_lock()` where it did before), runs its session-specific steps (`mark_adopted`,
    /// a kept lineage, dirty marks) after this under the same guard, and drops [`Swapped`] outside it
    /// (its old world's drop unmaps, and for a native world deletes the session file).
    pub(crate) fn install_world(&mut self, world: Option<LoadedWorld>, p: Provenance) -> Swapped {
        let old_persist = overview_persist_candidate(self); // before the dirty/disk state is reset
        let old_world = std::mem::replace(&mut self.world, world); // pointer swap; dealloc is the caller's, outside the guard
        self.clipboard = None;
        self.paste_placements.clear();
        self.clear_undo();
        self.clear_redo();
        self.lamp_index.clear(); // rebuilt lazily for the new world on first night-lit request
        self.template_surface_cache.clear(); // world-footprint-shaped, unlike template_bytes itself
        self.view_cap_z = None; // cutaway is per-world; the frontend also resets viewMode on load
        self.view_lod = 1;      // MapCanvas re-reports its LOD on the new world's first fit
        self.sculpt_session = None; // any in-flight live-sculpt workspace belongs to the old world
        self.selection_mask = None; // a wand/lasso shape belongs to the old world's coordinates
        *self.fill_plan.get_mut().unwrap_or_else(|e| e.into_inner()) = None; // the plan belongs to the old world
        self.ghost.clear(); // so do its ring and cells
        self.dirty.clear_all();
        self.autosave = None; // the new world's autosave lineage starts fresh, not the old one's
        self.adopted = None;
        self.recovered_adoption_unknown = false;
        let old_temp = std::mem::replace(&mut self.temp_path, p.temp);
        self.temp_shared = p.temp_shared;
        self.disk_image = p.disk_image;
        self.zip_identity = p.zip_identity;
        self.emod = p.emod;
        self.lineage_gen += 1;
        self.world_epoch += 1;
        Swapped { old_world, old_temp, old_persist, epoch: self.world_epoch }
    }

    /// Clear the redo stack and its byte counter together. Every clear site must pair them —
    /// leaving `redo_bytes` stale after `redo_stack.clear()` makes it ratchet up for the rest of
    /// the session until it exceeds the budget, at which point `push_undo` on the redo stack
    /// starts evicting to `len()==1` on every push and redo depth silently collapses to one.
    pub(crate) fn clear_redo(&mut self) {
        self.redo_stack.clear();
        self.redo_bytes = 0;
        self.redo_groups = 0;
    }

    /// Clear the undo stack and its byte counter together (mirrors `clear_redo`).
    pub(crate) fn clear_undo(&mut self) {
        self.undo_stack.clear();
        self.undo_bytes = 0;
        self.undo_groups = 0;
    }
}

// ── Lamp spatial index (bridge) ─────────────────────────────────────────────────
//
// The index itself — `LampIndex`, the per-chunk lazy scan, the pure gather — is `voxel-core`'s
// (plan PR-C), generic over `VoxelView`. What has to stay here is the one thing it can't be
// generic over: *this* app's undo delta. `LampDeltaBatch` is the crate's seam for that.

/// Bring the index in line with an edit, using the undo delta that edit just produced (audit H3):
/// `snaps` hold each changed byte's **previous** value, and `world` already holds the new one, so
/// the lamp set changes at exactly the offsets the delta lists. This replaces a full 65,536-probe
/// rescan of every affected chunk with O(bytes actually changed) — a large fill used to re-scan
/// thousands of whole chunks per edit once the index existed.
///
/// One `delta_batch()` for the whole edit, so a fill touching a thousand chunks is still one lock
/// acquisition. The unscanned-chunk skip and the paint-byte skip live in the crate; see
/// `voxel_core::lamps::LampDeltaBatch`.
pub(crate) fn apply_lamp_delta(index: &LampIndex, world: &LoadedWorld, snaps: &[ChunkSnapshot]) {
    let mut batch = index.delta_batch();
    // Reused inflate buffer for the `FullZ` case. In practice every caller runs before
    // `UndoEntry::new` has compressed anything, so this stays empty — it exists so the match below
    // is total rather than silently skipping a compressed delta's lamp transitions.
    let mut scratch: Vec<u8> = Vec::new();
    for snap in snaps {
        match &snap.delta {
            ChunkDelta::Sparse(pairs) => batch.sparse(world, snap.cx, snap.cy, pairs),
            ChunkDelta::SparseZ(..) => {
                if let Some(pairs) = snap.delta.sparse_pairs() { batch.sparse(world, snap.cx, snap.cy, &pairs); }
            }
            dense => {
                if let Some((start, pre)) = dense.full_bytes(&mut scratch) {
                    batch.dense(world, snap.cx, snap.cy, start, pre);
                }
            }
        }
    }
}

// ── The global world lock ──────────────────────────────────────────────────────
//
// `RwLock`, not `Mutex` (audit C1 step 2). Everything that only *reads* the world — tile fetches,
// every `render_*` command, cursor/surface queries, `describe_selection`, clipboard previews,
// `get_chunk_geometry`, and **`save_world`/`autosave_world`** — takes a shared read guard and runs
// concurrently. Only the ~30 mutating commands (the 11 editors, undo/redo, load/close, clipboard
// writes, template/texture-pack installs, selection-mask writes) take the exclusive write guard.
//
// The practical effect is the one the audit called for: panning, hovering and rendering keep
// working *during* a multi-second save or export, because those no longer serialise behind it.
//
// Two rules for anything added later:
//   1. **Never hold a read guard and then ask for the write guard** (or vice versa) in the same
//      call chain — `std::sync::RwLock` is not reentrant or upgradable, and a writer waiting in
//      between turns it into a deadlock. Where a read path needs to populate a lazily-built cache,
//      give that cache interior mutability instead (see `LampIndex`).
//   2. The existing "no re-locking `AppState` inside a rayon closure" rule still applies, and is
//      now stricter: a nested read guard is *not* safe just because reads are shared.
pub(crate) type AppState = RwLock<WorldState>;

/// Shared (read) guard on the world. Poison is deliberately ignored — a panic while some other
/// command held the lock must not brick every subsequent command (same convention the `Mutex`
/// version used).
#[inline]
pub(crate) fn read_ws(state: &AppState) -> RwLockReadGuard<'_, WorldState> {
    working_set::note_world_access();
    state.read().unwrap_or_else(|p| p.into_inner())
}

/// Exclusive (write) guard on the world. See `read_ws` for the poison policy.
#[inline]
pub(crate) fn write_ws(state: &AppState) -> RwLockWriteGuard<'_, WorldState> {
    working_set::note_world_access();
    state.write().unwrap_or_else(|p| p.into_inner())
}

// ── Split edits: plan under the read guard, commit under the write guard (45.2) ──────────────
//
// A long discovery (a flood fill's BFS, a sculpt flush's compute) runs under the shared guard so
// readers keep going, and only the commit takes the exclusive one. `RwLock` isn't upgradable, so
// the guard is dropped in between, and two things can happen in that gap: another edit lands on
// the same world (`dirty.seq` moves: the plan may be stale, so re-plan), or the world is swapped
// or closed (`world_epoch` moves: the plan belongs to another world, so refuse). `dirty.seq` alone
// can't tell them apart: `install_world` bumps it too, and an edit re-planned on the new world
// would commit there (A-4, B-2).

/// The error a split edit returns when its world was swapped or closed between its guards (45.2).
/// The frontend swallows it (45.3): the edit belonged to a world that is gone.
pub(crate) const WORLD_CHANGED: &str = "The world changed before the edit could apply";

/// What a split edit saw under its first guard (45.2).
#[derive(Clone, Copy, Debug)]
pub(crate) struct WorldStamp { epoch: u64, seq: u64 }

/// How the state moved since a [`WorldStamp`] was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Since {
    /// Nothing wrote: the plan holds.
    Same,
    /// Same world, but something wrote (an edit, a header write): re-plan.
    Edited,
    /// Another world (or none) is installed: refuse with [`WORLD_CHANGED`].
    Swapped,
}

impl WorldStamp {
    pub(crate) fn of(ws: &WorldState) -> Self {
        WorldStamp { epoch: ws.world_epoch, seq: ws.dirty.seq }
    }

    /// `Swapped` if `world_epoch` moved (or no world is loaded now); else `Edited` if `dirty.seq`
    /// moved. A save moves neither identity nor (necessarily) `seq`, so an edit straddling a save
    /// still commits (LV2: never key this on `lineage_gen`).
    pub(crate) fn since(self, ws: &WorldState) -> Since {
        if ws.world_epoch != self.epoch || ws.world.is_none() {
            Since::Swapped
        } else if ws.dirty.seq != self.seq {
            Since::Edited
        } else {
            Since::Same
        }
    }
}

#[cfg(test)]
thread_local! {
    /// One-shot test hook run by [`between_guards`]: the split-site tests use it to swap, close or
    /// edit the world in the gap. Thread-local, so parallel tests never see each other's hook.
    pub(crate) static BETWEEN_GUARDS: std::cell::RefCell<Option<Box<dyn FnOnce(&AppState)>>> =
        const { std::cell::RefCell::new(None) };
}

/// Called by every split edit with **no guard held**, right before it takes its commit guard.
/// A no-op outside tests.
#[inline]
fn between_guards(_state: &AppState) {
    #[cfg(test)]
    {
        let hook = BETWEEN_GUARDS.with(|h| h.borrow_mut().take());
        if let Some(f) = hook { f(_state); }
    }
}

/// Plan under the read guard, commit under the write guard (45.2). `plan` sees the state as well
/// as the world, so anything else it reads (`view_cap_z`) comes from the same guard.
///
/// Same stamp → the first plan is returned as is. `Edited` → re-plan **once**, under the write
/// guard: nothing else can write while it's held, so one re-plan can't go stale and nothing loops.
/// `Swapped` → `Err(WORLD_CHANGED)`. No world under the first guard → "No world loaded".
pub(crate) fn plan_then_commit<'a, P>(
    state: &'a AppState,
    tag: &'static str,
    plan: impl Fn(&WorldState, &LoadedWorld) -> Result<P, String>,
) -> Result<(RwLockWriteGuard<'a, WorldState>, P), String> {
    let (stamp, first) = {
        let ws = read_ws(state);
        let world = ws.world.as_ref().ok_or("No world loaded")?;
        (WorldStamp::of(&ws), plan(&ws, world)?)
    };
    between_guards(state);
    let ws = write_ws(state);
    match stamp.since(&ws) {
        Since::Same => Ok((ws, first)),
        Since::Swapped => {
            timing_log!("{tag} world swapped during planning — refused");
            Err(WORLD_CHANGED.into())
        }
        Since::Edited => {
            timing_log!("{tag} world edited during planning (seq {} -> {}) — re-planning under the write guard", stamp.seq, ws.dirty.seq);
            drop(first);
            let again = plan(&ws, ws.world.as_ref().ok_or("No world loaded")?)?;
            Ok((ws, again))
        }
    }
}

// ── Clipboard transform lock (23.8, audit E9) ────────────────────────────────
//
// Rotate/mirror `take()` the clipboard under a short world write guard, transform it with no world
// guard held, and put it back — so a seconds-long transform of a 256 MB clipboard no longer stalls
// every edit, render and save. While it's out, `ws.clipboard` reads `None`, so everything else that
// reads or replaces the clipboard takes this lock first: consumers (paste family, lens/preview,
// save prefab) share it and so wait for an in-flight transform instead of seeing "Clipboard is
// empty"; transforms and replacers (copy, load prefab, world load/close/recovery) take it
// exclusively, so nothing lands in the slot a transform is about to restore into. Lock order is
// always clipboard lock → world guard, never the reverse (taking it while holding a world guard
// can deadlock against a transform). Like `DURABILITY`, only Tauri commands take it; the `_inner`
// functions stay lock-free for tests. The memory-stats read doesn't take it (a transient 0 is fine).
static CLIPBOARD_LOCK: RwLock<()> = RwLock::new(());

fn clipboard_shared() -> std::sync::RwLockReadGuard<'static, ()> {
    CLIPBOARD_LOCK.read().unwrap_or_else(|p| p.into_inner())
}

fn clipboard_exclusive() -> std::sync::RwLockWriteGuard<'static, ()> {
    CLIPBOARD_LOCK.write().unwrap_or_else(|p| p.into_inner())
}

/// Run one clipboard transform off the world guard (23.8): take → transform unlocked → restore.
/// A panic inside `f` drops the clipboard rather than leaving a half-transformed one.
fn transform_clipboard(state: &AppState, f: impl FnOnce(&mut Clipboard)) -> Result<ClipboardInfo, String> {
    let _clip = clipboard_exclusive();
    let mut cb = write_ws(state).clipboard.take().ok_or("Clipboard is empty")?;
    f(&mut cb);
    let info = cb.info();
    write_ws(state).clipboard = Some(cb);
    Ok(info)
}

// ── Long-operation contract (audit C6 + M14) ─────────────────────────────────
//
// Before this, ten long-running operations had ten different stories: Expand and Materialize each
// had a cancel atomic, a progress event and a modal; VOX export had progress but no cancel; PNG
// export had an indeterminate shimmer; OBJ, JSON, full save and compressed save had nothing at all
// and were indistinguishable from a hang. `LongOps` is the one contract they now share — an id, a
// throttled `long-op` progress event, and a cooperative cancel flag — so the frontend has a single
// listener and a single modal instead of one per operation.
//
// Only one long operation runs at a time (every one of them is modal in the UI), so this is a
// single slot rather than a registry. `cancel` stores the *id* the user asked to cancel, not a
// bare bool: a cancel that arrives just after an operation finished can therefore never leak onto
// the next one.
#[derive(Default)]
pub(crate) struct LongOps {
    next_id: std::sync::atomic::AtomicU64,
    /// Shared with every live handle so the handle carries no lifetime — a command can hold it
    /// across its own `?` returns and pass it down to helpers.
    cancel: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

/// Progress events are throttled to whole percent *and* this minimum interval, so a fast operation
/// can't flood the IPC channel with events the UI can't render.
const LONG_OP_MIN_INTERVAL_MS: u128 = 80;

/// The error a cancelled operation returns. The frontend matches on it to close the modal quietly
/// instead of raising an error toast — a cancel the user asked for is not a failure.
pub(crate) const LONG_OP_CANCELLED: &str = "Cancelled";

impl LongOps {
    /// Start a long operation. `total` is the unit count `step` will report against (rows, voxels,
    /// bytes — whatever the operation counts); `cancellable` tells the UI whether to offer Cancel.
    pub(crate) fn begin(
        &self, app: &tauri::AppHandle, kind: &'static str, label: String, total: u64, cancellable: bool,
    ) -> LongOpHandle {
        use std::sync::atomic::Ordering::Relaxed;
        let id = self.next_id.fetch_add(1, Relaxed) + 1;
        let h = LongOpHandle {
            app: app.clone(),
            cancel: self.cancel.clone(),
            id, kind, total,
            last_pct: std::cell::Cell::new(-1),
            last_emit: std::cell::Cell::new(std::time::Instant::now()),
        };
        let _ = app.emit("long-op", serde_json::json!({
            "id": id, "kind": kind, "label": label, "phase": "",
            "done": 0u64, "total": total, "pct": 0, "cancellable": cancellable, "finished": false,
        }));
        h
    }
}

/// Turns WebView2's pinch-zoom back on so a precision-touchpad pinch reaches the page (34.7).
///
/// wry ties `IsPinchZoomEnabled` to `zoom_hotkeys_enabled` (off), and with it off Chromium drops
/// touchpad pinch gestures before the page sees them. With it on, a pinch arrives as a cancelable
/// Ctrl+wheel event: the map and the Lens turn it into their own zoom, and `installPinchGuard`
/// (`src/input/wheel.ts`) cancels it everywhere else so the UI itself never page-zooms. Touchscreen
/// pinch stays off via `touch-action` in `App.css`. The zoom hotkeys (`IsZoomControlEnabled`) stay
/// off. Best-effort: an older runtime without `ICoreWebView2Settings5` just keeps pinch off.
#[cfg(windows)]
fn enable_touchpad_pinch(window: &tauri::WebviewWindow) {
    let res = window.with_webview(|wv| unsafe {
        use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Settings5;
        use windows_core::Interface;
        let Ok(core) = wv.controller().CoreWebView2() else { return };
        let Ok(settings) = core.Settings() else { return };
        if let Ok(s5) = settings.cast::<ICoreWebView2Settings5>() {
            let _ = s5.SetIsPinchZoomEnabled(true);
        }
    });
    if let Err(e) = res { timing_log!("[INPUT] enable_touchpad_pinch failed: {e}"); }
}

/// Hides (or re-shows) macOS's native traffic lights. Backs Settings ▸ Experiments "Preview Windows
/// title-bar controls": with it on, the top bar draws the custom minimise/maximise/close cluster
/// Windows gets (`ribbon/WindowControls.tsx`), so the native buttons must get out of the way for a
/// faithful preview. A no-op everywhere else — Windows is frameless via `tauri.windows.conf.json`,
/// Linux keeps its native decorations.
/// 34.9: while armed (a world is open), stock Quit / Dock › Quit / logout — which reach us as
/// `ExitRequested { code: None }` and never fire the window's `CloseRequested` — are held and handed to
/// the frontend as `quit-requested`, so the unsaved-changes sheet can run. Disarmed by default, on
/// close world, and by the root error boundary, so a frontend that can't answer never wedges the app.
#[derive(Default)]
struct QuitGuard(std::sync::atomic::AtomicBool);

/// Pure so it's testable: hold only an OS-initiated exit (`code: None`) while armed.
fn should_hold_exit(armed: bool, code: Option<i32>) -> bool { armed && code.is_none() }

#[tauri::command]
fn set_quit_guard(guard: tauri::State<'_, QuitGuard>, armed: bool) {
    guard.0.store(armed, std::sync::atomic::Ordering::SeqCst);
}

#[tauri::command]
fn set_traffic_lights_hidden(window: tauri::WebviewWindow, hidden: bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        // AppKit is main-thread-only; the raw pointer crosses as a `usize` because `*mut c_void`
        // isn't `Send`. The window outlives this call (it's the caller's own window).
        let ptr = window.ns_window().map_err(|e| e.to_string())? as usize;
        window
            .run_on_main_thread(move || {
                use objc2_app_kit::{NSWindow, NSWindowButton};
                // SAFETY: `ptr` is the live NSWindow tauri handed us, used on the main thread.
                let ns: &NSWindow = unsafe { &*(ptr as *const NSWindow) };
                for kind in [
                    NSWindowButton::CloseButton,
                    NSWindowButton::MiniaturizeButton,
                    NSWindowButton::ZoomButton,
                ] {
                    if let Some(btn) = ns.standardWindowButton(kind) {
                        btn.setHidden(hidden);
                    }
                }
            })
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (window, hidden);
    Ok(())
}

/// 34.11: shows/clears the dot in the red close button (`NSWindow.setDocumentEdited`). macOS-only;
/// a no-op elsewhere. The frontend sends the same `dirty` boolean the status bar's Edited/Saved reads.
#[tauri::command]
fn set_document_edited(window: tauri::WebviewWindow, edited: bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let ptr = window.ns_window().map_err(|e| e.to_string())? as usize;
        window
            .run_on_main_thread(move || {
                use objc2_app_kit::NSWindow;
                // SAFETY: `ptr` is the live NSWindow tauri handed us, used on the main thread.
                let ns: &NSWindow = unsafe { &*(ptr as *const NSWindow) };
                ns.setDocumentEdited(edited);
            })
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (window, edited);
    Ok(())
}

/// Maps the raw `AppleActionOnDoubleClick` value to the frontend's action. Absent -> Maximize (the
/// system default); Fill (macOS 15) has no Tauri equivalent so it zooms.
fn map_double_click_action(raw: Option<&str>) -> &'static str {
    match raw {
        None | Some("Maximize") | Some("Fill") => "zoom",
        Some("Minimize") => "minimize",
        Some("None") | Some("Do Nothing") => "none",
        Some(_) => "zoom",
    }
}

/// 34.13: what a title-bar double-click should do per the system preference: "zoom" | "minimize" |
/// "none". Read per call (the preference can change while running). Always "zoom" off macOS.
#[tauri::command]
fn title_double_click_action() -> String {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::{NSString, NSUserDefaults};
        let defaults = NSUserDefaults::standardUserDefaults();
        let raw = defaults
            .stringForKey(&NSString::from_str("AppleActionOnDoubleClick"))
            .map(|s| s.to_string());
        return map_double_click_action(raw.as_deref()).to_string();
    }
    #[cfg(not(target_os = "macos"))]
    "zoom".to_string()
}

/// Forwards an Edit-menu action to the focused native control (34.1). The macOS menu bar's Edit items
/// are custom (they run VuencEdit's own Undo / Copy / …), which would otherwise break the native
/// text editing in every `<input>`: WKWebView's ⌘C/⌘V/⌘Z/⌘A work only because the *predefined* items
/// send `copy:` etc. down the responder chain. The frontend calls this instead of the map command
/// when a text field has focus. A no-op elsewhere (Windows has no menu bar).
#[tauri::command]
fn native_edit_action(window: tauri::WebviewWindow, action: String) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if !matches!(action.as_str(), "undo" | "redo" | "cut" | "copy" | "paste" | "selectAll") {
            return Err(format!("unknown edit action: {action}"));
        }
        window
            .run_on_main_thread(move || {
                use objc2_app_kit::NSApplication;
                let Some(mtm) = objc2::MainThreadMarker::new() else { return };
                // The selector is resolved here (not before the thread hop): `Sel` isn't `Send`.
                let sel = match action.as_str() {
                    "undo" => objc2::sel!(undo:),
                    "redo" => objc2::sel!(redo:),
                    "cut" => objc2::sel!(cut:),
                    "copy" => objc2::sel!(copy:),
                    "paste" => objc2::sel!(paste:),
                    _ => objc2::sel!(selectAll:),
                };
                let app = NSApplication::sharedApplication(mtm);
                // SAFETY: `sel` is a valid selector from `sel!`; a nil target + nil sender is
                // AppKit's documented "walk the responder chain from the key window" form.
                let _ = unsafe { app.sendAction_to_from(sel, None, None) };
            })
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (window, action);
    Ok(())
}

#[tauri::command]
fn cancel_long_op(id: u64, ops: tauri::State<'_, LongOps>) {
    ops.cancel.store(id, std::sync::atomic::Ordering::Relaxed);
}

/// Live handle on one long operation. Emits a `long-op` event on creation, on each throttled
/// `step`, and once more on drop with `finished: true`, so the frontend modal is driven entirely
/// by this stream and never has to guess when an operation ended.
pub(crate) struct LongOpHandle {
    app: tauri::AppHandle,
    id: u64,
    kind: &'static str,
    total: u64,
    /// The id the user has asked to cancel, shared with the owning `LongOps`.
    cancel: std::sync::Arc<std::sync::atomic::AtomicU64>,
    last_pct: std::cell::Cell<i32>,
    last_emit: std::cell::Cell<std::time::Instant>,
}

impl LongOpHandle {
    pub(crate) fn cancelled(&self) -> bool {
        self.cancel.load(std::sync::atomic::Ordering::Relaxed) == self.id
    }

    /// Report progress and check for cancellation in one call — the shape every operation's inner
    /// loop wants. `Err(LONG_OP_CANCELLED)` propagates straight out through the usual `?`.
    pub(crate) fn step(&self, done: u64, phase: &str) -> Result<(), String> {
        // A long save/export can hold one guard for many seconds; without this the idle
        // working-set trimmer would see that as inactivity and trim the mapping out from under it
        // (wasteful, not incorrect — but avoidable for free). See `working_set`.
        working_set::note_world_access();
        if self.cancelled() { return Err(LONG_OP_CANCELLED.into()); }
        let pct = if self.total == 0 { 0 } else {
            ((done.min(self.total) as f64 / self.total as f64) * 100.0).round() as i32
        };
        let now = std::time::Instant::now();
        if pct != self.last_pct.get()
            && now.duration_since(self.last_emit.get()).as_millis() >= LONG_OP_MIN_INTERVAL_MS
        {
            self.last_pct.set(pct);
            self.last_emit.set(now);
            let _ = self.app.emit("long-op", serde_json::json!({
                "id": self.id, "kind": self.kind, "phase": phase,
                "done": done, "total": self.total, "pct": pct, "finished": false,
            }));
        }
        Ok(())
    }
}

impl Drop for LongOpHandle {
    fn drop(&mut self) {
        let _ = self.app.emit("long-op", serde_json::json!({
            "id": self.id, "kind": self.kind, "finished": true,
        }));
    }
}

/// A cooperative cancel flag (B-14): a shared `AtomicBool`, cloneable into worker threads. Each is
/// its own managed state (never a `WorldState` field) so polling it never touches the world lock.
/// `ExpandCancel` and `NetCancel` wrap one; Expand and Materialize share `ExpandCancel` because both
/// dialogs lock the UI, so the two writes can't overlap. Each command clears it on entry.
#[derive(Default, Clone)]
pub(crate) struct CancelFlag(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl CancelFlag {
    pub(crate) fn cancelled(&self) -> bool { self.0.load(std::sync::atomic::Ordering::Relaxed) }
    pub(crate) fn reset(&self) { self.0.store(false, std::sync::atomic::Ordering::Relaxed) }
    pub(crate) fn request(&self) { self.0.store(true, std::sync::atomic::Ordering::Relaxed) }
}

/// Cancel flag shared by `expand_world` and `materialize_chunks`, checked between chunk writes.
/// (Both loops hold the world's *read* guard for the whole write since audit C3, so editing is
/// queued behind them; polling this flag is what lets the user stop one.)
#[derive(Default)]
pub(crate) struct ExpandCancel(CancelFlag);

impl std::ops::Deref for ExpandCancel {
    type Target = CancelFlag;
    fn deref(&self) -> &CancelFlag { &self.0 }
}

#[tauri::command]
fn cancel_expand(flag: tauri::State<'_, ExpandCancel>) {
    flag.request();
}

#[tauri::command]
fn cancel_materialize(flag: tauri::State<'_, ExpandCancel>) {
    flag.request();
}

/// Ceiling on how many chunks one `materialize_chunks` call may add, so a stray drag to the
/// map extremes in the loosened materialize-select clamp can't queue an absurd write. Matches
/// `create_world`'s existing 128×128 world-size cap (~2 GB worst case at 256z chunk size) — the
/// same order of magnitude the codebase already treats as "big but sane" for a single write.
pub(crate) const MAX_MATERIALIZE_CHUNKS: usize = 16_384;

// ── World parsing ─────────────────────────────────────────────────────────────

/// Decode one 16-byte chunk-pointer-table entry: `i32` X `[0..4]`, `i32` Y `[4..8]`, `u64` data
/// offset `[8..16]`. The single source of truth for that layout on the world-read path; shares it
/// with `load_eden_template`, which reads the identical structure out of the game's own template.
///
/// # Panics
/// If `e` is shorter than 16 bytes — callers slice exactly one entry.
fn decode_dir_entry(e: &[u8]) -> (i32, i32, u64) {
    (
        i32::from_le_bytes(e[0..4].try_into().unwrap()),
        i32::from_le_bytes(e[4..8].try_into().unwrap()),
        u64::from_le_bytes(e[8..16].try_into().unwrap()),
    )
}

/// Encode one 16-byte chunk-pointer-table entry — the exact inverse of `decode_dir_entry`, and the
/// single source of truth for that layout on the world-*write* path (`worldgen::writer::stream_world`,
/// `worldgen::rebuild`). Keeping both writers on this one function is what stops them
/// drifting back to the narrower `i16`+pad / `u32`+pad encoding they used before Stage 4.
pub(crate) fn encode_dir_entry(cx: i32, cy: i32, off: u64) -> [u8; 16] {
    let mut e = [0u8; 16];
    e[0..4].copy_from_slice(&cx.to_le_bytes());
    e[4..8].copy_from_slice(&cy.to_le_bytes());
    e[8..16].copy_from_slice(&off.to_le_bytes());
    e
}

/// Chunk coordinates Eden can actually index. The game keys its in-memory directory by
/// `twoToOne(x,z) = (x<<15)|z` (Emod's `Classes/Util.mm:1053`), which returns its own
/// "invalid/corrupt, skip" sentinel 0 for anything outside this range — so a directory row naming
/// a chunk outside it is unreachable in-game no matter what the file claims. The game's own reader
/// (`FileManager::readDirectory`) relies on exactly this to skip a trailing signs section written
/// into the same 16-byte-slot region, tagged `x = -1`; see `CHUNK_COORD_LIMIT` callers in
/// `parse_world_inner`/`decode_template_dir` for the read-side half of that contract.
///
/// Deliberately **looser than the game in one place**: chunk (0,0) is kept. `twoToOne` returns 0
/// for it too, but every generated world sits at `CENTER_CHUNK = 4096` and the test fixtures live
/// at (0,0) — dropping it costs tests and gains nothing real-world.
pub(crate) const CHUNK_COORD_LIMIT: i32 = 1 << 15;
#[inline]
pub(crate) fn is_chunk_coord(c: i32) -> bool { (0..CHUNK_COORD_LIMIT).contains(&c) }

/// Version-independent chunk-size detector (256z-format plan, Phase 2a). The game reserves a
/// **400-slot, 60-byte-per-slot `EntityData` creature block** (24,000 B) immediately before the
/// chunk directory whenever it has ever written one — so for the true `chunk_size`,
/// `directory_offset − (max_chunk_offset + chunk_size)` is either exactly `0` (no creature block —
/// every VuencEdit-generated world) or a whole number of those 60-byte slots, capped at 400. This
/// is the same arithmetic the patched game engine uses (`FileManager::deriveColumnSpans`) and,
/// unlike the min-gap heuristic below it, correctly identifies a **single-chunk** world, which has
/// no second offset to diff against.
///
/// Returns `None` if zero or both candidates pass (ambiguous — let the caller fall back).
fn detect_chunk_size_by_creature_gap(entries: &[(i32, i32, u64)], directory_offset: u64) -> Option<usize> {
    let max_off = entries.iter().map(|&(_, _, off)| off).max()?;
    let is_valid_gap = |cs: u64| {
        directory_offset.checked_sub(max_off + cs)
            .is_some_and(|gap| gap == 0 || (gap % 60 == 0 && gap / 60 <= 400))
    };
    match (is_valid_gap(131072), is_valid_gap(32768)) {
        (true, false) => Some(131072),
        (false, true) => Some(32768),
        _ => None, // neither, or ambiguously both
    }
}

/// Byte range `[start, end)` in `world.bytes` of the reserved creature block (see
/// `detect_chunk_size_by_creature_gap`) — up to 400 slots of 60-byte `EntityData` that the game
/// writes immediately before the chunk directory whenever it has ever done so. `start` is the end
/// of the highest-offset real chunk (`chunk_size`-wide, mirroring the gap detector's own
/// arithmetic); `end` is the directory offset read fresh from the header, since a handful of
/// callers (e.g. `get_creatures` after an in-place incremental save) may see it move. Empty
/// (`start == end`) for the overwhelming majority of worlds, which have no creature block at all —
/// `get_creatures` used to assume a hardcoded 200-slot/12,000-byte block regardless of what was
/// actually there, which read the wrong half of a 256z world's real 400-slot/24,000-byte block.
fn creature_block_range(world: &LoadedWorld) -> (usize, usize) {
    let max_chunk_end = world.chunk_map.values().copied().max()
        .map(|off| off + world.chunk_size)
        .unwrap_or(192);
    let dir_off = if world.bytes.len() >= 40 {
        u64::from_le_bytes(world.bytes[32..40].try_into().unwrap()) as usize
    } else {
        max_chunk_end
    };
    if dir_off > max_chunk_end { (max_chunk_end, dir_off) } else { (max_chunk_end, max_chunk_end) }
}

fn parse_world_inner(bytes: MmapMut) -> Result<LoadedWorld, String> {
    parse_world_bytes(WorldBytes::Mapped(bytes))
}

/// The parse behind both containers: a staged `.eden` temp (`Mapped`, `parse_world_inner`) and a
/// native `.emod` session's arena (`emod_native::open_native`, 37.N2c). It reads only the header,
/// the directory, the trailer and `len()`, which an arena holds in its eager regions, so it never
/// decodes a column and the two worlds can't parse differently (`arena_layout_matches_export`).
fn parse_world_bytes(bytes: WorldBytes) -> Result<LoadedWorld, String> {
    if bytes.len() < 36 {
        return Err("File too small to be a valid .eden world".into());
    }

    // Sky color: scan bytes 132–148, majority vote of non-14 values
    let sky = {
        let candidates: Vec<u8> = bytes[132..149.min(bytes.len())]
            .iter().copied().filter(|&b| b != 14).collect();
        if candidates.is_empty() {
            14u8
        } else {
            let mut counts = [0u32; 256];
            for &b in &candidates { counts[b as usize] += 1; }
            counts.iter().enumerate().max_by_key(|(_, &c)| c)
                .map(|(i, _)| i as u8).unwrap_or(14)
        }
    };

    // World name: `name[50]`, bytes 40–89, null-terminated ASCII
    let name_bytes = &bytes[40..90.min(bytes.len())];
    let name_end = name_bytes.iter().position(|&b| b == 0).unwrap_or(name_bytes.len());
    let name = String::from_utf8_lossy(&name_bytes[..name_end]).into_owned();

    // Chunk pointer table offset at bytes 32–39 (little-endian u64)
    let ptr_offset = u64::from_le_bytes([
        bytes[32], bytes[33], bytes[34], bytes[35],
        bytes[36], bytes[37], bytes[38], bytes[39],
    ]) as usize;

    // ── Pass A: decode every 16-byte directory entry, no filtering ────────────────────────────
    //
    // Entry layout (DIAGNOSE/DIAGNOSIS.md §1.2 — a census of 36,660 real entries, and the same
    // decode `load_eden_template` has always used for this identical structure):
    //   [0..4]   i32 chunk X
    //   [4..8]   i32 chunk Y
    //   [8..16]  u64 file offset of the chunk's data
    //
    // The offset is 64-bit. Reading only its low word (as this loop did before 2026-07-29)
    // resolves every chunk stored past the 4 GiB mark to `true_offset − 2^32`, landing
    // misaligned inside two unrelated chunks — the reported "mosaic" corruption, and worse, a
    // path where editing such a chunk overwrites innocent ones.
    //
    // Validation is deliberately deferred to Pass B: the only correct bound is
    // `off + chunk_size <= len`, and `chunk_size` isn't known until the offsets are.
    //
    // `ptr_offset` comes straight from the header with no validation of its own (audit M5). A
    // corrupt or hostile file — e.g. ptr_offset == 0 — would otherwise make this loop treat the
    // *entire file* as a directory: a 2 GB file yields ~134M entries (2.1 GB `Vec`), touching
    // every page of the mapping before Pass B ever gets a chance to reject it. The real header is
    // 192 bytes, so a directory can never start before that;
    // cap the entry count defensively at 4M (far more than any real world has chunks) so a bogus
    // offset fails fast with a clear error instead of allocating.
    const MAX_DIR_ENTRIES: usize = 4_000_000;
    // A directory that starts exactly at EOF is a well-formed world with zero stored columns (an Eden CE
    // Classic world nothing has been built in yet: the game generates its terrain on the fly).
    if ptr_offset >= 192 && ptr_offset == bytes.len() {
        return Err("This world has no stored terrain yet: Eden CE generates it as you explore. Build or break something in it first, then open it here.".into());
    }
    if ptr_offset < 192 || ptr_offset >= bytes.len() {
        return Err(format!(
            "Corrupt or unsupported world file: chunk directory offset {ptr_offset} is out of range for a {}-byte file",
            bytes.len()
        ));
    }
    let max_entries = ((bytes.len() - ptr_offset) / 16).min(MAX_DIR_ENTRIES);
    let mut entries: Vec<(i32, i32, u64)> = Vec::with_capacity(max_entries);
    let mut i = ptr_offset;
    while i.saturating_add(16) <= bytes.len() && entries.len() < MAX_DIR_ENTRIES {
        entries.push(decode_dir_entry(&bytes[i..i + 16]));
        i += 16;
    }

    // ── Pass A½: split off a trailing signs/metadata section from real chunk-pointer rows ────
    //
    // The game appends a `SGN1` signs section directly after the real chunk directory, using the
    // same 16-byte slot layout with every row's chunk-X tagged `-1` — see
    // `CHUNK_COORD_LIMIT`'s doc comment. Before this gate
    // existed those rows decoded as chunks at coordinates like `(-1, 1953719668)`, which corrupted
    // the world's reported bounding box (`w_chunks`/`h_chunks`) and everything downstream of it.
    //
    // Only a contiguous *trailing* run is the trailer and preserved verbatim; an
    // interior row that fails the gate is corruption, dropped outright and never appended to the
    // trailer (re-emitting garbage there could feed a real `SGN1` parser on the next load). This is
    // why the trailer is computed from `rposition` (last real entry) before any filtering — filtering
    // first would make the same row indices no longer line up with byte offsets.
    //
    // The trailer is **everything from the first row after the last real entry to EOF** (27.0b):
    // uncapped (27.1 — the adder's is 80,480 B), and including a ragged last row (< 16 bytes),
    // which the row loop above never decodes and an earlier capture silently dropped. It becomes
    // the `Trailer` model (≤ 1 MiB and well-formed ⇒ parsed, else opaque and kept verbatim), and
    // the bytes stay in the mapping — `file_image` writes them from there while untouched.
    let last_valid_entry = entries.iter()
        .rposition(|&(cx, cy, _)| is_chunk_coord(cx) && is_chunk_coord(cy));
    let kept_entries = last_valid_entry.map(|i| i + 1).unwrap_or(0);
    let trailer_start = (ptr_offset + kept_entries * 16).min(bytes.len());
    let trailer_bytes = &bytes[trailer_start..];
    let trailer = Trailer::load(trailer_bytes); // over the cap: opaque, and not copied
    entries.truncate(kept_entries);
    let pre_interior_filter = entries.len();
    entries.retain(|&(cx, cy, _)| is_chunk_coord(cx) && is_chunk_coord(cy));
    let interior_dropped = pre_interior_filter - entries.len();
    if !trailer_bytes.is_empty() || interior_dropped > 0 {
        timing_log!(
            "[WORLD] chunk directory: {} B of post-directory trailer ({}; {} signs, {} command blocks{}) ({} interior entries dropped as corrupt)",
            trailer_bytes.len(), if trailer.parsed() { "parsed" } else { "opaque" },
            trailer.signs().len(), trailer.cmds().len(),
            if trailer.why().is_empty() { String::new() } else { format!("; {}", trailer.why()) },
            interior_dropped
        );
    }

    // Detect whether this is a 64-layer world (32768 bytes/chunk, 4 bands) or a
    // 256-layer world (131072 bytes/chunk, 16 bands).
    //
    // Version field at bytes[92..96]:
    //   version >= 5       → 256z New Dawn, authoritative (versions 5 and 6 observed in the wild),
    //                        even for single-chunk worlds where the gap heuristics have nothing to go on
    //   version <= 4       → ambiguous: Eden 2.1-and-older 64z worlds, but the 2026-08 game update
    //                        also writes `version = 2` on genuine 256z worlds. Decided by the
    //                        creature-gap detector, then (if that's inconclusive) by the minimum gap
    //                        between sorted chunk offsets — a valid 256z file never has two chunks
    //                        closer than 131072 bytes apart.
    let version = if bytes.len() >= 96 {
        i32::from_le_bytes([bytes[92], bytes[93], bytes[94], bytes[95]])
    } else { 4 };
    let chunk_size = if version >= 5 {
        131072
    } else if let Some(cs) = detect_chunk_size_by_creature_gap(&entries, ptr_offset as u64) {
        // The updated game writes `version` values (2, seen so far) that predate the New Dawn
        // version field entirely but still uses 256z chunks — see `detect_chunk_size_by_creature_gap`
        // "NewFormat256z". The creature-gap test settles this even for a *single*-chunk world,
        // where the min-gap fallback below has no second offset to diff against and would
        // silently default to 32768 (unreadable past z=63).
        cs
    } else {
        // Legacy (version <= 4) worlds are the only ones that reach this fallback — which is
        // exactly why the truncation stayed invisible until >4 GiB (always version 5+) files
        // existed. Measured over Pass A's u64 offsets now, not a filtered map of truncated
        // usizes. Offsets past EOF are dropped (they can never name a real chunk, and one
        // sitting beside a valid offset could manufacture a spurious small gap) and duplicates
        // collapsed (a repeated offset would otherwise yield a gap of 0).
        let mut offsets: Vec<u64> = entries.iter()
            .map(|&(_, _, off)| off)
            .filter(|&off| off >= 192 && off < bytes.len() as u64)
            .collect();
        offsets.sort_unstable();
        offsets.dedup();
        let min_gap = offsets.windows(2).map(|w| w[1] - w[0]).min().unwrap_or(32768);
        if min_gap >= 131072 { 131072 } else { 32768 }
    };
    let num_bands = chunk_size / BAND_SPAN;
    // `BandMask` is a u16; a format with more bands would truncate dirty tracking (data loss).
    if num_bands > BandMask::MAX_BANDS {
        return Err(format!("Unsupported chunk size: {num_bands} bands (at most {} supported)", BandMask::MAX_BANDS));
    }

    // ── Pass B: validate against the now-known chunk_size, then index ─────────────────────────
    //
    // Replaces a hardcoded `off + 32768 <= len` guard, which on a 256z world admitted entries
    // within 128 KB of EOF whose band reads then fell out of bounds (DIAGNOSIS.md §1.10.2).
    // Stricter, never looser.
    let mut chunk_map: FxHashMap<(i32, i32), usize> = FxHashMap::with_capacity_and_hasher(entries.len(), Default::default());
    for (cx, cy, off) in entries {
        // Compared in u64 so a >4 GiB offset can't wrap on the way to the check — which also
        // makes the `as usize` provably lossless, since anything that passes is < bytes.len().
        // `off >= 192`: chunk data can never start inside the 192-byte header (mirrors the
        // `ptr_offset >= 192` check above).
        if off >= 192 && off.checked_add(chunk_size as u64).is_some_and(|end| end <= bytes.len() as u64) {
            chunk_map.insert((cx, cy), off as usize);
        }
    }

    if chunk_map.is_empty() {
        return Err("Corrupt or unsupported world file: every chunk directory entry named an \
            unaddressable coordinate or offset".into());
    }

    // ── Per-chunk spans: what each chunk really owns, not what its nominal size claims ─────────
    //
    // A chunk's data runs until whatever comes next in the file: the next chunk's offset, the
    // directory (chunk data can never overlap it), or EOF — whichever is nearest. Normally that's
    // `chunk_size` and this map stays empty. It isn't always: both real >4 GiB worlds have exactly
    // one chunk whose successor starts 107,072 B later instead of 131,072 (DIAGNOSIS.md §1.9), so
    // the last 24,000 bytes of its window are *the next chunk's* bytes. Reading them yields
    // nonsense; writing them corrupts an innocent chunk.
    //
    // Ties: duplicate offsets are deduped first, so two chunk coords pointing at the same data
    // both get the same span rather than one of them getting 0.
    let mut sorted: Vec<usize> = chunk_map.values().copied().collect();
    sorted.sort_unstable();
    sorted.dedup();
    let mut chunk_span: FxHashMap<(i32, i32), usize> = FxHashMap::default();
    for (&(cx, cy), &addr) in &chunk_map {
        let next = sorted
            .get(sorted.partition_point(|&o| o <= addr))
            .copied()
            .unwrap_or(bytes.len());
        // The directory terminates any chunk that starts before it.
        let barrier = if ptr_offset > addr { next.min(ptr_offset) } else { next };
        let span = chunk_size.min(barrier.saturating_sub(addr));
        if span < chunk_size {
            chunk_span.insert((cx, cy), span);
        }
    }
    if !chunk_span.is_empty() {
        // Loud, not silent: a short span means the file's own directory disagrees with its nominal
        // chunk size, which is worth seeing in a bug report. Capped so a pathological directory
        // can't spam thousands of lines.
        let mut listed: Vec<((i32, i32), usize)> =
            chunk_span.iter().map(|(&k, &v)| (k, v)).collect();
        listed.sort_unstable();
        eprintln!(
            "[WORLD] {} chunk(s) shorter than the nominal {chunk_size} B span — reads/writes are \
             clamped to the real span. First few: {:?}",
            listed.len(),
            &listed[..listed.len().min(8)]
        );
    }

    let min_x = chunk_map.keys().map(|&(x, _)| x).min().unwrap();
    let min_y = chunk_map.keys().map(|&(_, y)| y).min().unwrap();
    let max_x = chunk_map.keys().map(|&(x, _)| x).max().unwrap();
    let max_y = chunk_map.keys().map(|&(_, y)| y).max().unwrap();
    let w_chunks = (max_x - min_x + 1) as u32;
    let h_chunks = (max_y - min_y + 1) as u32;
    // Every key survived the `is_chunk_coord` gate above (0..CHUNK_COORD_LIMIT), so both bounds
    // are structurally <= CHUNK_COORD_LIMIT — this is what makes the ~27 unguarded
    // `(world.h_chunks * 16) as i32`-style expressions across the render paths provably safe from
    // the u32-overflow class that a stray `(-1, 1953719668)` "chunk" used to trigger.
    debug_assert!(w_chunks as i32 <= CHUNK_COORD_LIMIT && h_chunks as i32 <= CHUNK_COORD_LIMIT);

    Ok(LoadedWorld {
        bytes,
        chunk_map,
        chunk_span,
        chunk_size,
        num_bands,
        min_x,
        min_y,
        w_chunks,
        h_chunks,
        name,
        sky,
        trailer,
        trailer_start: trailer_start as u64,
        top_bands: TopBandHints::new(min_x, min_y, w_chunks, h_chunks),
        overview: std::sync::OnceLock::new(),
        generator: eden_format::generator::Generator::None,
        native: None,
    })
}


// ── Pixel patch (partial re-render returned by all edit commands) ─────────────
//
// Instead of re-serialising the entire world pixel map after every edit (which
// is 243 MB for a 451×528-chunk world → ~850 MB JSON → 1.9 GB JS heap), edit
// commands now return only the changed rectangle. The frontend applies it with
// putImageData at (x, y) on the existing offscreen canvas.
//
// The pixels themselves come from `voxel_core::render` (plan PR-C); `PixelPatch` is this app's IPC
// skin over the crate's `Raster`. The two can't be one type — `IpcResponse` is tauri's trait and
// `Raster` is the crate's, so an impl for the pair would be an orphan — and they must not be, since
// `voxel-core` stays `tauri`-free. Everything below `From<Raster>` is framing, not rendering.

struct PixelPatch {
    x: u32, y: u32,
    width: u32, height: u32,
    /// World blocks per output pixel (audit H6). 1 = full resolution; >1 means the patch was
    /// point-sampled every `lod`-th block on both axes, so it covers `width*lod × height*lod`
    /// world blocks starting at (x, y) and must be drawn upscaled by `lod`.
    lod: u32,
    pixels: Vec<u8>,  // RGBA, row-major, (y, x) order
}

impl From<Raster> for PixelPatch {
    fn from(r: Raster) -> Self {
        PixelPatch { x: r.x, y: r.y, width: r.width, height: r.height, lod: r.lod, pixels: r.pixels }
    }
}

#[derive(Serialize)]
struct PixelPatchHeader { x: u32, y: u32, width: u32, height: u32, lod: u32 }

impl PixelPatch {
    fn header(&self) -> PixelPatchHeader {
        PixelPatchHeader { x: self.x, y: self.y, width: self.width, height: self.height, lod: self.lod }
    }
}

impl tauri::ipc::IpcResponse for PixelPatch {
    fn body(self) -> tauri::Result<tauri::ipc::InvokeResponseBody> {
        ipc_envelope_one(&self.header(), self.pixels)
    }
}

/// Re-render just the sub-rectangle [px1,px2] × [py1,py2] of the top-down map.
///
/// `cap` is the cutaway ceiling (`WorldState::view_cap_z`): blocks above it are treated as absent.
fn render_pixels_patch(world: &LoadedWorld, px1: i32, py1: i32, px2: i32, py2: i32, cap: Option<i32>) -> PixelPatch {
    // The plain render is the styled one with no relief at LOD 1 (byte-identical, tested), so a
    // native `.emod` gets the same cap/4 routing.
    render_pixels_patch_styled(world, px1, py1, px2, py2, MapStyle::capped(cap), 1)
}

/// `render_pixels_patch` with a level-of-detail step (audit H6). Test-only since 13.2 — production
/// renders go through `render_pixels_patch_styled`.
#[cfg(test)]
fn render_pixels_patch_lod(
    world: &LoadedWorld, px1: i32, py1: i32, px2: i32, py2: i32, cap: Option<i32>, lod: u32,
) -> PixelPatch {
    render::pixels_patch_lod(world, world.meta(), px1, py1, px2, py2, cap, lod).into()
}

/// `render_pixels_patch_lod` with the full map style (cutaway cap + relief shading, Stage 13.2).
///
/// Uncapped renders at a LOD the overview raster covers read the raster instead of the world
/// (18.15) — byte-identical by construction (`overview.rs`). Tiles and edit/undo patches both land
/// here, so an edit patch refills the cells its own edit just invalidated.
fn render_pixels_patch_styled(
    world: &LoadedWorld, px1: i32, py1: i32, px2: i32, py2: i32, style: MapStyle, lod: u32,
) -> PixelPatch {
    if style.cap.is_none() {
        if let Some(r) = world.overview().filter(|r| r.serves(lod)) {
            let src = overview::RasterSource::new(r, world);
            return render::pixels_patch_styled_from(&src, world.meta(), px1, py1, px2, py2, style.relief, lod).into();
        }
    }
    // 37.N5a (P3 §3.5): a native `.emod` render that would decode more than cap/4 into the arena
    // reads through transient columns instead (the cutaway, a LOD the raster can't serve, a patch
    // over cold terrain). Under the limit the arena is a real cache for the next tile.
    if world.cold_decode_exceeds(px1, py1, px2, py2, world.cache_read_limit()) {
        let src = column_view::StripeSource::new(world, style.cap, px1, py1, px2, py2, lod);
        return render::pixels_patch_styled_from(&src, world.meta(), px1, py1, px2, py2, style.relief, lod).into();
    }
    render::pixels_patch_styled(world, world.meta(), px1, py1, px2, py2, style, lod).into()
}

/// Re-render a sub-rectangle of a z-slice cross-section.
fn render_zslice_patch_inner(world: &LoadedWorld, z: i32, px1: i32, py1: i32, px2: i32, py2: i32) -> PixelPatch {
    render::zslice_patch(world, world.meta(), z, px1, py1, px2, py2).into()
}

/// `render_zslice_patch_inner` with a level-of-detail step.
fn render_zslice_patch_lod(
    world: &LoadedWorld, z: i32, px1: i32, py1: i32, px2: i32, py2: i32, lod: u32,
) -> PixelPatch {
    render::zslice_patch_lod(world, world.meta(), z, px1, py1, px2, py2, lod).into()
}

/// Compute the pixel-space bounding box of a set of chunk coordinates and
/// return a freshly rendered top-down patch for that rectangle.
/// Used by undo/redo where the affected region is known only as chunk coords.
fn patch_from_chunk_coords(
    world: &LoadedWorld, chunks: &[(i32, i32)], style: MapStyle, lod: u32,
) -> (PixelPatch, bool) {
    if chunks.is_empty() {
        return (PixelPatch { x: 0, y: 0, width: 1, height: 1, lod: 1, pixels: vec![30, 30, 30, 255] }, false);
    }
    let px1 = chunks.iter().map(|&(cx, _)| (cx as i32 - world.min_x) * 16).min().unwrap();
    let py1 = chunks.iter().map(|&(_, cy)| (cy as i32 - world.min_y) * 16).min().unwrap();
    let px2 = chunks.iter().map(|&(cx, _)| (cx as i32 - world.min_x) * 16 + 15).max().unwrap();
    let py2 = chunks.iter().map(|&(_, cy)| (cy as i32 - world.min_y) * 16 + 15).max().unwrap();
    edit_patch(world, (px1, py1, px2, py2), style, lod)
}

/// Largest patch, in *output pixels*, any editing command will ship over IPC (audit C2). Above
/// this the patch is replaced by an `invalidate` rect and the frontend re-fetches the region
/// through the tile pipeline it already uses in z-slice mode — bounded by the viewport instead of
/// by the edit. 2 M pixels is 8 MB of RGBA: comfortably more than a 4K viewport can show at any
/// LOD, and ~30× below the 61 M-pixel (243 MB) patch a ⌘A fill on a 7216×8448 world used to build.
const MAX_EDIT_PATCH_PIXELS: u64 = 2_000_000;

/// Renders the post-edit pixel patch for `rect`, at `lod`, refusing to materialise one larger than
/// `MAX_EDIT_PATCH_PIXELS` (audit C2 + M3).
///
/// Returns `(patch, invalidate)`. When `invalidate` is true the patch carries the rect and LOD but
/// **no pixels**: the frontend must re-fetch that world region rather than blit it. The rect's
/// origin is floored to a multiple of `lod` so the patch point-samples the same block grid the
/// tiles at that LOD do — a patch whose origin sat mid-step would be half a step out of phase with
/// every tile it lands in, which nearest-neighbour blitting cannot correct for.
fn edit_patch(
    world: &LoadedWorld, rect: (i32, i32, i32, i32), style: MapStyle, lod: u32,
) -> (PixelPatch, bool) {
    edit_patch_capped(world, rect, style, lod, MAX_EDIT_PATCH_PIXELS)
}

/// `edit_patch` with an explicit pixel ceiling — the cap is a parameter purely so tests can drive
/// the oversized branch without a fixture world big enough to reach `MAX_EDIT_PATCH_PIXELS`.
fn edit_patch_capped(
    world: &LoadedWorld, rect: (i32, i32, i32, i32), style: MapStyle, lod: u32, max_pixels: u64,
) -> (PixelPatch, bool) {
    let lod = lod.clamp(1, MAX_LOD);
    let (px1, py1, mut px2, mut py2) = rect;
    // Relief (13.2): a sample's shade reads its W and N neighbours, so an edited column also changes
    // the samples one step **east and south** of it. Grow the rect by one LOD step there — before
    // the clamps, the LOD floor and the size ceiling, so all three see the rect actually rendered.
    // Every edit/undo/redo patch passes through here (`patch_from_chunk_coords` included).
    if style.relief_on().is_some() {
        px2 = px2.saturating_add(lod as i32);
        py2 = py2.saturating_add(lod as i32);
    }
    let world_w = (world.w_chunks * 16) as i32;
    let world_h = (world.h_chunks * 16) as i32;
    let x1 = px1.clamp(0, world_w - 1);
    let y1 = py1.clamp(0, world_h - 1);
    let x2 = px2.clamp(0, world_w - 1);
    let y2 = py2.clamp(0, world_h - 1);
    // Phase-align the origin with the LOD grid (see the doc comment). Flooring can only widen the
    // patch, never drop an edited block.
    let x1 = x1 - x1.rem_euclid(lod as i32);
    let y1 = y1 - y1.rem_euclid(lod as i32);
    if x1 > x2 || y1 > y2 {
        return (PixelPatch { x: 0, y: 0, width: 1, height: 1, lod: 1, pixels: vec![30, 30, 30, 255] }, false);
    }
    let width = ((x2 - x1) as u32) / lod + 1;
    let height = ((y2 - y1) as u32) / lod + 1;
    if width as u64 * height as u64 > max_pixels {
        timing_log!("[EDIT] patch {}x{} @lod{} exceeds {} px — sending invalidate rect instead",
                    width, height, lod, max_pixels);
        return (PixelPatch { x: x1 as u32, y: y1 as u32, width, height, lod, pixels: Vec::new() }, true);
    }
    (render_pixels_patch_styled(world, x1, y1, x2, y2, style, lod), false)
}

// ── Orthographic selection preview ────────────────────────────────────────────
//
// The projections themselves are `voxel_core::render::view_{front,side,top}` (plan PR-C); what
// stays here is `PreviewData`, this app's IPC skin for a bare (w, h, RGBA) raster.

struct PreviewData {
    width: u32,
    height: u32,
    /// World columns per pixel along each axis (1 = full resolution). Only the clipboard/prefab
    /// previews ever downsample; the paste ghost uses it to flag an approximate preview.
    lod: u32,
    pixels: Vec<u8>,
}

#[derive(Serialize)]
struct PreviewDataHeader { width: u32, height: u32, lod: u32 }

impl tauri::ipc::IpcResponse for PreviewData {
    fn body(self) -> tauri::Result<tauri::ipc::InvokeResponseBody> {
        ipc_envelope_one(&PreviewDataHeader { width: self.width, height: self.height, lod: self.lod }, self.pixels)
    }
}


// ── Tauri commands ─────────────────────────────────────────────────────────────

#[tauri::command(async)]
fn load_world(
    app: tauri::AppHandle, ops: tauri::State<'_, LongOps>, path: String, state: tauri::State<'_, AppState>,
) -> Result<WorldMeta, String> {
    // 37.1: progress + Cancel for the staging step (the copy / zip extraction). Cancel returns
    // before the swap, so the previous world is untouched and the staging guard deletes the temp.
    let op = ops.begin(&app, "load", "Opening world".into(), LOAD_OP_TOTAL, true);
    // 37.N2c: a native `.emod` session's file lives in the claimed autosave dir (resolving the path
    // claims it, once per process). No app-data dir → the loader falls back to the temp dir.
    let session_dir = autosave_paths(&app).ok().and_then(|_| AUTOSAVE_DIR.get().cloned());
    let r = load_world_dir(path, &state, Some(&op), session_dir.as_deref(), true);
    drop(op);
    mem::relieve_allocator(); // 31.3: the swap frees the previous world's transients
    if r.as_ref().is_ok_and(|m| m.native) {
        emod_native::start_verify(&app, &state);
        emod_native::start_trimmer(&app, &state);
    }
    r
}

/// `load_world` without the `tauri::State` wrapper, so tests can drive a real load (sidecar
/// adoption, the WAL roll-forward) against a bare `AppState`.
#[cfg(test)]
fn load_world_inner(path: String, state: &AppState, op: Option<&LongOpHandle>) -> Result<WorldMeta, String> {
    load_world_dir(path, state, op, None, false)
}

/// [`load_world_inner`] with the directory a native `.emod` session's file goes in (the claimed
/// autosave dir in the app; tests pass their own). `None` = the system temp dir. `native` = open an
/// `.emod` through the session file + arena instead of staging it (the app always passes `true` since 37.N6; tests still pass `false`
/// for the staged fixtures).
fn load_world_dir(
    path: String, state: &AppState, op: Option<&LongOpHandle>, session_dir: Option<&std::path::Path>, native: bool,
) -> Result<WorldMeta, String> {
    let t0 = Instant::now();
    let us = || t0.elapsed().as_micros();

    timing_log!("[LOAD] start");

    // A swap must not interleave with a save's re-base (21.3 / audit L5): a re-base landing after
    // this swap would point the new world's autosave lineage at the old world's file. Held for the
    // whole load, so an autosave tick meanwhile skips (`try_lock`) instead of journaling mid-swap.
    let _durable = durability_lock();

    // Step 1: File I/O + parse — no lock held, and critically, the previous world is left
    // untouched until parsing succeeds. A corrupt/wrong-type file must not destroy the current
    // session (it used to: the old world was cleared here before the file was even read).
    // Peek at the first 8 bytes to detect a zip or an `.emod` without reading the whole file.
    let mut magic = Vec::with_capacity(8);
    {
        use std::io::Read;
        if let Ok(f) = fs::File::open(&path) { let _ = f.take(8).read_to_end(&mut magic); }
    }
    let is_emod = magic == eden_format::emod::MAGIC;

    if !is_zip(&magic) && !is_emod {
        // An incremental save (audit C2 Stage 4) that was interrupted mid-write left a committed redo
        // log beside this file. Roll it forward *before* staging, so the copy we map — and therefore
        // everything downstream, including this session's autosave base — is the repaired file.
        recover_wal(std::path::Path::new(&path));
        sweep_orphan_save_temps(std::path::Path::new(&path));
    } else if is_emod {
        // An `.emod` never has a WAL (26.5), but a crashed compaction or backup leaves temps.
        sweep_orphan_save_temps(std::path::Path::new(&path));
    }

    let temp_shared;
    let mut staged_identity: Option<FileIdentity> = None;
    let mut emod_session: Option<emod::EmodSession> = None;
    let mut zip_identity: Option<FileIdentity> = None;
    // 37.N2c: an `.emod` opens through the session file + column arena instead of staging an export
    // (the default since 37.N6).
    let mut native_open: Option<emod_native::NativeOpen> = None;
    let (mmap, maybe_temp, was_compressed): (Option<MmapMut>, Option<StagingGuard>, bool) = if is_emod && native {
        let dir = session_dir.map_or_else(std::env::temp_dir, std::path::Path::to_path_buf);
        let native = emod_native::open_native(std::path::Path::new(&path), &dir, std::process::id(), emod_native::session_cap(read_ws(state).world_cache_budget), op)?;
        if let Some(op) = op { op.step(LOAD_OP_TOTAL, "Reading .emod")?; }
        timing_log!("[LOAD] emod native  columns={}  damaged={}  torn={}  notice={}  t=+{}µs",
            native.world.chunk_map.len(), native.damage.len(), native.torn, native.notice.is_some(), us());
        temp_shared = false; // no staged temp: the session file is the world's copy
        let mut native = native;
        emod_session = native.session.take(); // 37.N4a: ⌘S saves through it (the user file's identity + last COMMIT)
        native_open = Some(native);
        (None, None, false)
    } else if is_emod {
        // 26.4: an own-format export of the store's live state into the private temp (sparse: only
        // occupied bands are written), then the normal parse. The `.emod` itself is only read.
        let guard = StagingGuard::new();
        let temp_path = guard.path().to_path_buf();
        // No cooperative check point inside the own-format export: Cancel is honoured as soon as
        // staging returns (the overlay is indeterminate meanwhile).
        let session = emod::stage_emod(std::path::Path::new(&path), &temp_path)?;
        if let Some(op) = op { op.step(LOAD_OP_TOTAL, "Reading .emod")?; }
        timing_log!("[LOAD] emod staged  bytes={}B  damaged={}  torn={}  t=+{}µs",
            fs::metadata(&temp_path).map_or(0, |m| m.len()), !session.damage.is_empty(), session.torn, us());
        let (mmap, shared) = match map_staged_temp_ex(&temp_path) {
            Ok(m) => m,
            Err(e) => return Err(format!("Failed to map staged file: {e}")),
        };
        temp_shared = shared;
        emod_session = Some(session);
        (Some(mmap), Some(guard), false)
    } else if is_zip(&magic) {
        use zip::ZipArchive;
        timing_log!("[LOAD] detected zip archive, decompressing  t=+{}µs", us());
        // Stream from a `File`, not `fs::read` into a `Vec` first — the archive's compressed size
        // (1-2 GB on a large world) would otherwise be fully resident before extraction even starts
        // (audit P-3). `ZipArchive` only seeks to the central directory; a `BufReader` keeps that cheap.
        let file = fs::File::open(&path).map_err(|e| format!("Failed to read file: {e}"))?;
        // 31.7: the archive's identity, taken before the read, so a zip rewritten mid-load never gets a key.
        let zip_stat = file.metadata().ok().map(|md| FileIdentity::of(std::path::Path::new(&path), &md));
        let mut archive = ZipArchive::new(std::io::BufReader::new(file))
            .map_err(|e| format!("Invalid zip archive: {e}"))?;
        if archive.is_empty() { return Err("Zip archive contains no files".into()); }
        let idx = pick_world_zip_entry(&mut archive);
        let mut entry = archive.by_index(idx)
            .map_err(|e| format!("Failed to read zip entry: {e}"))?;
        // Entry CRC-32 + uncompressed size come from the central directory; the CRC is verified by
        // the zip reader at the end of the extraction below, so a key is only used if it checked out.
        zip_identity = zip_stat.map(|mut id| { id.content = (entry.crc32() as u64) | (entry.size() << 32); id });
        let guard = StagingGuard::new();
        let temp_path = guard.path().to_path_buf();
        // A compressed world decompresses to many times its own size — check against the entry's
        // declared uncompressed length, not the archive's, before writing a byte.
        ensure_room_for(&temp_path, entry.size())
            .map_err(|e| format!("Failed to stage world file: {e}"))?;
        {
            let mut tmp = fs::File::create(&temp_path)
                .map_err(|e| format!("Failed to create temp file: {e}"))?;
            let size = entry.size();
            match op {
                Some(op) => { copy_with_progress(&mut entry, &mut tmp, size, op, "Decompressing")
                    .map_err(|e| if is_cancel_err(&e) { LONG_OP_CANCELLED.to_string() } else { format!("Failed to decompress: {e}") })?; }
                None => { std::io::copy(&mut entry, &mut tmp).map_err(|e| format!("Failed to decompress: {e}"))?; }
            }
        } // tmp closed here before mmap
        timing_log!("[LOAD] decompressed to {:?}  t=+{}µs", temp_path, us());
        let (mmap, shared) = map_staged_temp_ex(&temp_path)
            .map_err(|e| format!("Failed to map temp file: {e}"))?;
        temp_shared = shared;
        (Some(mmap), Some(guard), true)
    } else {
        // Copy the source into a private temp file and map THAT — never the user's file directly.
        // On Windows a memory-mapped file is locked against replace/delete, so mapping the source
        // would make the atomic temp-file+rename save (see save_world_inner) fail with a sharing
        // violation whenever the destination is the file being edited. Mapping a throwaway copy
        // leaves the original unlocked so the rename can replace it. It also sidesteps the
        // undefined behaviour of writing over a still-mmapped file on Unix. Because the temp is
        // ours alone, `map_staged_temp` maps it MAP_SHARED — edits land in the temp and stay
        // file-backed and reclaimable rather than piling up as anonymous COW pages.
        let guard = StagingGuard::new();
        let temp_path = guard.path().to_path_buf();
        // Identity before and after the copy (18.9): the recorded `DiskImage` — and through it an
        // autosave Source lineage, whose recovery replays onto this very file — is only sound if the
        // file we staged is the file we then describe. Anything that wrote it mid-copy leaves no image.
        let before = fs::metadata(&path).ok().map(|md| FileIdentity::of(std::path::Path::new(&path), &md));
        let src = std::path::Path::new(&path);
        match op {
            Some(op) => stage_copy_progress(src, &temp_path, op),
            None => stage_copy(src, &temp_path),
        }.map_err(|e| if is_cancel_err(&e) { LONG_OP_CANCELLED.to_string() } else { format!(
            "Failed to stage world file: {e}. Opening a world creates a private working copy; check available space for another copy on the system temporary-files drive."
        ) })?;
        staged_identity = before.filter(|id| id.check() == BaseStatus::Ok);
        let (mmap, shared) = map_staged_temp_ex(&temp_path)
            .map_err(|e| format!("Failed to map staged file: {e}"))?;
        temp_shared = shared;
        (Some(mmap), Some(guard), false)
    };
    timing_log!("[LOAD] file_mmap  bytes={}B  compressed={}  t=+{}µs", mmap.as_ref().map_or(0, |m| m.len()), was_compressed, us());

    let (mut loaded, native_extra) = match (native_open.take(), mmap) {
        (Some(n), _) => (n.world, Some((n.identity, n.notice, n.damage))),
        (None, Some(mmap)) => match parse_world_inner(mmap) {
            Ok(l) => (l, None),
            Err(e) => {
                // The current session's world is untouched; dropping `maybe_temp` (the `StagingGuard`)
                // deletes the staged copy rather than leaking it until the next launch's sweep.
                drop(maybe_temp);
                return Err(e);
            }
        },
        (None, None) => unreachable!("every load branch yields a mapping or a native world"),
    };
    timing_log!("[LOAD] parsed  {}×{} chunks  count={}  world_bytes={}B  t=+{}µs",
        loaded.w_chunks, loaded.h_chunks, loaded.chunk_map.len(), loaded.bytes.len(), us());
    // 38.2: which generator fills the unsaved land (legacy cave detection reads ≤ 64 columns). No
    // guard is held: the world isn't installed yet.
    worldgen::resolve::resolve_world_generator(&mut loaded, emod_session.as_ref().and_then(|s| s.generator_record.as_deref()));

    // The overview raster persisted for exactly this file (18.15 phase 2), so the first zoomed-out
    // view reads tens of MB of `.vxr` instead of every chunk's pages. Only with a proven identity
    // (a non-zip load that didn't change mid-copy); a stale or damaged entry is dropped, never an error.
    // An `.emod` keys it on the `.emod`'s own identity (it never has a `DiskImage`).
    let overview_id = staged_identity.as_ref()
        .or(emod_session.as_ref().map(|s| &s.file_identity))
        .or(native_extra.as_ref().map(|(id, ..)| id))
        .or(zip_identity.as_ref());
    if let (Some(id), Some(dir)) = (overview_id, overview::store_dir()) {
        let budget = read_ws(state).overview_budget;
        if let Some(r) = overview::preload(&loaded, id, budget, dir) {
            loaded.overview = std::sync::OnceLock::from(Some(r));
        }
        timing_log!("[LOAD] overview preload  t=+{}µs", us());
    }

    // Sidecars (27.0b, plan §6.2): the game's `signs_…`/`cmd_….eden.dat` beside the *source* path
    // (never the staged temp), for an `.eden`, a zip and an `.emod` alike. The trailer wins per
    // section; what's adopted is owed to the next save (`mark_adopted` below), and a sidecar never
    // fails the load.
    let (adopted_files, records_adopted) = signs::adopt_sidecars(&mut loaded.trailer, std::path::Path::new(&path));

    // Capture metadata before moving loaded into state.
    // No render_pixels call — tiles are fetched on demand by the frontend.
    let spawn = read_spawn(&loaded);
    // Centroid of populated chunks in local block coords (chunk centres). Robust spawn target for
    // the 3D camera on sparse worlds where the bounding-box centre lands on empty space.
    let center = {
        let n = loaded.chunk_map.len();
        if n == 0 { None } else {
            let (sx, sy) = loaded.chunk_map.keys().fold((0i64, 0i64), |(ax, ay), &(cx, cy)| {
                (ax + ((cx - loaded.min_x) as i64 * 16 + 8),
                 ay + ((cy - loaded.min_y) as i64 * 16 + 8))
            });
            Some((sx as f32 / n as f32, sy as f32 / n as f32))
        }
    };
    let mut meta = WorldMeta {
        name:          if loaded.name.trim().is_empty() { signs::fallback_name(std::path::Path::new(&path)) } else { loaded.name.clone() },
        width_chunks:  loaded.w_chunks,
        height_chunks: loaded.h_chunks,
        max_z:         world_max_z(&loaded) as u32,
        was_compressed,
        spawn_px: spawn.map(|(x, _)| x),
        spawn_py: spawn.map(|(_, y)| y),
        center_px: center.map(|(x, _)| x),
        center_py: center.map(|(_, y)| y),
        abs_min_x: loaded.min_x,
        abs_min_y: loaded.min_y,
        sky: loaded.sky,
        version: world_version(&loaded),
        records_adopted,
        container: if is_emod { "emod" } else { "eden" },
        emod_damage: match (&emod_session, &native_extra) {
            (Some(s), _) => s.damage.clone(),
            (None, Some((.., damage))) => damage.clone(),
            _ => Vec::new(),
        },
        native: native_extra.is_some(),
        emod_notice: native_extra.as_ref().and_then(|(_, notice, _)| notice.clone()),
        unsaved_copy: false,
        generator: (&loaded.generator).into(),
        world_epoch: 0, // set from `install_world` after the swap
    };

    // Step 3: Swap in the new world and clear old session state (clipboard/undo/redo/lamp index/
    // temp file) in the same locked section — parsing already succeeded, so this is the first
    // point at which we commit to discarding the previous world.
    timing_log!("[LOCK] acquire_start  cmd=load_world/step3  t=+{}µs", us());
    let t_s3 = Instant::now();
    let (old_world, old_temp, old_persist) = {
        let _clip = clipboard_exclusive(); // 23.8: not mid-transform
        let mut ws = write_ws(state);
        let wait = t_s3.elapsed().as_micros();
        timing_log!("[LOCK] acquired  cmd=load_world/step3  wait={}µs  prev_undo={}B  prev_redo={}B",
            wait, ws.undo_bytes, ws.redo_bytes);
        let t_held = Instant::now();
        let swapped = ws.install_world(Some(loaded), Provenance {
            temp: maybe_temp.map(StagingGuard::release),
            temp_shared,
            // Non-zip loads: the staged temp is an exact copy of the source file, which is exactly
            // world.bytes, so the source path is a known-good disk image the instant load succeeds.
            // Zip loads leave this None — there is no uncompressed on-disk image to write into.
            disk_image: if was_compressed { None } else { staged_identity.map(|id| DiskImage::from_identity(id, false)) },
            zip_identity,
            emod: emod_session,
        });
        meta.world_epoch = swapped.epoch;
        if !adopted_files.is_empty() {
            ws.dirty.mark_adopted();
            ws.adopted = Some(AdoptedSidecars {
                world_path: std::path::PathBuf::from(&path),
                files: adopted_files,
                counts: records_adopted,
            });
        }
        drop(ws);
        timing_log!("[LOCK] released  cmd=load_world/step3  held={}µs  t=+{}µs", t_held.elapsed().as_micros(), us());
        (swapped.old_world, swapped.old_temp, swapped.old_persist)
    };
    persist_overview_on_close(old_world.as_ref(), old_persist);
    // Release the old mmap before unlinking its backing temp. This drop must be explicit: a named
    // binding lives to the end of the function, so `let (_old_world, ..)` left the mapping alive
    // across the remove_file below — contrary to what the comment here used to claim. `close_world`
    // already does it this way.
    drop(old_world);
    if let Some(p) = old_temp { let _ = fs::remove_file(&p); }
    timing_log!("[LOAD] end  total={}µs", us());

    Ok(meta)
}

#[derive(Serialize)]
struct WorldInfo {
    name: String,
    level_seed: i32,
    /// Last-walked position, converted to local block coords (editor X, editor Y, block Z/height).
    pos_local_x: f32, pos_local_y: f32, pos_height: f32,
    /// Spawn/home position, local block coords.
    home_local_x: f32, home_local_y: f32, home_height: f32,
    /// Unknown float at header byte 28 — possibly player heading/yaw.
    heading: f32,
    version: i32,
    sky_colors: Vec<u8>,
    golden_cubes: i32,
    width_chunks: u32, height_chunks: u32,
    max_z: u32, chunk_count: usize,
    abs_min_x: i32, abs_min_y: i32,
    spawn_px: Option<f32>, spawn_py: Option<f32>,
    /// `"emod"` while the session is an `.emod` (26.4), else `"eden"` — `WorldMeta::container`.
    container: &'static str,
    /// 38.5: what fills the unsaved land (same value as `WorldMeta.generator`).
    generator: worldgen::resolve::GeneratorInfo,
    /// 38.5: signs stored in the world's trailer.
    sign_count: usize,
}

#[tauri::command(async)]
fn get_world_info(state: tauri::State<'_, AppState>) -> Result<WorldInfo, String> {
    let ws = read_ws(&state);
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    let b = &world.bytes;

    macro_rules! read_i32 { ($o:expr) => { if b.len() >= $o + 4 { i32::from_le_bytes([b[$o],b[$o+1],b[$o+2],b[$o+3]]) } else { 0 } }; }
    macro_rules! read_f32 { ($o:expr) => { if b.len() >= $o + 4 { f32::from_le_bytes([b[$o],b[$o+1],b[$o+2],b[$o+3]]) } else { 0.0 } }; }

    let level_seed = read_i32!(0);
    // @4: last-walked position (abs game x, height-y, z) — game Z maps to editor Y
    let pos_abs_x = read_f32!(4);
    let pos_height = read_f32!(8);
    let pos_abs_z = read_f32!(12);
    let home_abs_x = read_f32!(16);
    let home_height = read_f32!(20);
    let home_abs_z = read_f32!(24);
    let heading = read_f32!(28);
    let version  = read_i32!(92);

    let sky_colors: Vec<u8> = if b.len() >= 148 { b[132..148].to_vec() } else { vec![14; 16] };
    let golden_cubes = read_i32!(148);

    // Convert absolute game coords → local block coords
    let origin_x = world.min_x as f32 * 16.0;
    let origin_y = world.min_y as f32 * 16.0;
    let pos_local_x = pos_abs_x - origin_x;
    let pos_local_y = pos_abs_z - origin_y;
    let home_local_x = home_abs_x - origin_x;
    let home_local_y = home_abs_z - origin_y;

    let spawn = read_spawn(world);

    Ok(WorldInfo {
        name: world.name.clone(), level_seed,
        pos_local_x, pos_local_y, pos_height,
        home_local_x, home_local_y, home_height,
        heading, version, sky_colors, golden_cubes,
        width_chunks: world.w_chunks, height_chunks: world.h_chunks,
        max_z: world_max_z(world) as u32, chunk_count: world.chunk_map.len(),
        abs_min_x: world.min_x, abs_min_y: world.min_y,
        spawn_px: spawn.map(|(x,_)| x), spawn_py: spawn.map(|(_,y)| y),
        container: if ws.emod.is_some() { "emod" } else { "eden" },
        generator: (&world.generator).into(),
        sign_count: world.trailer.signs().len(),
    })
}

/// Encode a row-major RGBA buffer to PNG bytes. Used by `export_png`; factored out so the encode
/// path is unit-testable without a Tauri State handle.
fn encode_rgba_png(buf: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    use image::codecs::png::PngEncoder;
    use image::ImageEncoder;
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(buf, width, height, image::ExtendedColorType::Rgba8)
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    Ok(out)
}

/// Composite Eden.eden template colours into `buf` wherever the user has no chunk (alpha == 0).
/// Mirrors the on-screen overlay and the old JS export loop, but done in Rust so no pixels cross IPC.
fn composite_template_full(ws: &WorldState, w: i32, h: i32, buf: &mut [u8]) {
    let (min_x, min_y, sky) = match ws.world.as_ref() {
        Some(world) => (world.min_x, world.min_y, world.sky),
        None => return,
    };
    let Some(tmpl) = ws.template_bytes.clone() else { return }; // Arc clone; frees the ws borrow
    let (cx0, cx1) = (min_x, min_x + w / 16 - 1);
    let (cz0, cz1) = (min_y, min_y + h / 16 - 1);
    for tx in cx0..=cx1 {
        for tz in cz0..=cz1 {
            if ws.template_surface_cache.contains_key(&(tx, tz)) { continue; }
            if let Some(&col_off) = ws.template_dir.get(&(tx, tz)) {
                if let Some(surf) = decode_template_surface(&tmpl[..], col_off, sky) {
                    ws.template_surface_cache.insert((tx, tz), surf);
                }
            }
        }
    }
    // Tile-major instead of pixel-major: resolve each tile's `template_surface_cache` entry once
    // (a hash lookup) and reuse it for its 256 pixels, instead of hashing on every one of the
    // buffer's 60M+ pixels for a large world (audit M4).
    for tz in cz0..=cz1 {
        for tx in cx0..=cx1 {
            let Some(surf) = ws.template_surface_cache.get(&(tx, tz)) else { continue };
            let base_px = (tx - min_x) * 16;
            let base_py = (tz - min_y) * 16;
            for ly in 0..16i32 {
                let py = base_py + ly;
                if py < 0 || py >= h { continue; }
                for lx in 0..16i32 {
                    let px = base_px + lx;
                    if px < 0 || px >= w { continue; }
                    let off = ((py * w + px) * 4) as usize;
                    if buf[off + 3] != 0 { continue; } // user pixel already present
                    let [r, g, b, a] = surf[lx as usize * 16 + ly as usize];
                    if a == 255 {
                        buf[off] = r; buf[off + 1] = g; buf[off + 2] = b; buf[off + 3] = 255;
                    }
                }
            }
        }
    }
}

/// Clamps an export rect to a `w`×`h` world; errors when it lies fully outside.
fn export_rect(r: [i32; 4], w: i32, h: i32) -> Result<(i32, i32, i32, i32), String> {
    let (x1, y1, x2, y2) = (r[0].max(0), r[1].max(0), r[2].min(w - 1), r[3].min(h - 1));
    if x2 < x1 || y2 < y1 { return Err("Selection is outside the world".into()); }
    Ok((x1, y1, x2, y2))
}

/// Copies the inclusive rect out of a `w`-wide RGBA buffer.
fn crop_rgba(buf: &[u8], w: i32, x1: i32, y1: i32, x2: i32, y2: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(((x2 - x1 + 1) * (y2 - y1 + 1) * 4) as usize);
    for y in y1..=y2 {
        let a = ((y * w + x1) * 4) as usize;
        out.extend_from_slice(&buf[a..a + ((x2 - x1 + 1) * 4) as usize]);
    }
    out
}

/// Nearest-neighbour integer upscale; refuses outputs past 256 Mpx (~1 GB RGBA).
fn scale_rgba(w: i32, h: i32, buf: Vec<u8>, k: u32) -> Result<(i32, i32, Vec<u8>), String> {
    if k <= 1 { return Ok((w, h, buf)); }
    let k = k as usize;
    let (ow, oh) = (w as usize * k, h as usize * k);
    if ow * oh > 256 * 1024 * 1024 {
        return Err(format!("{ow}×{oh} px is too large; pick a smaller scale or a selection"));
    }
    let mut out = vec![0u8; ow * oh * 4];
    for y in 0..oh {
        let src_row = &buf[(y / k) * w as usize * 4..][..w as usize * 4];
        let dst_row = &mut out[y * ow * 4..][..ow * 4];
        for x in 0..ow {
            dst_row[x * 4..x * 4 + 4].copy_from_slice(&src_row[(x / k) * 4..(x / k) * 4 + 4]);
        }
    }
    Ok((ow as i32, oh as i32, out))
}

/// Render the whole map to a PNG on disk, entirely in Rust. Replaces the old path that built the
/// full RGBA buffer in JS, then a binary string, then a base64 string (≈4× the map size in JS heap)
/// before shipping it back over IPC. Renders under the lock, then releases it before encoding+writing.
#[tauri::command(async)]
fn export_png(
    app: tauri::AppHandle,
    ops: tauri::State<'_, LongOps>,
    path: String,
    view: String,
    z: i32,
    use_template: bool,
    // Selection-only export (22.20): inclusive block rect `[x1, y1, x2, y2]`, clamped to the world.
    rect: Option<[i32; 4]>,
    // Integer nearest-neighbour upscale, 1–8 (None = 1).
    scale: Option<u32>,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    // Three coarse phases (render → composite → encode) rather than the old indeterminate shimmer.
    // Not cancellable: the render is one call into a rayon pass with no cooperative check point,
    // and the encode is a single `image` call — a Cancel button that did nothing until the
    // operation finished anyway would be worse than none (audit C6/M14).
    let op = ops.begin(&app, "png", "Exporting PNG".into(), 3, false);
    op.step(0, "Rendering")?;
    // The render itself only reads, so it takes a shared guard — a full-world PNG export no longer
    // blocks panning or hovering (audit C1 step 2). Only the template composite needs the exclusive
    // guard, because it memoises decoded surfaces into `template_surface_cache`.
    let render = |ws: &WorldState| -> Result<(i32, i32, Vec<u8>), String> {
        let cap = ws.view_cap_z;
        let world = ws.world.as_ref().ok_or("No world loaded")?;
        let (w, h) = ((world.w_chunks * 16) as i32, (world.h_chunks * 16) as i32);
        // With a template composite the full world is rendered and cropped afterwards (the
        // composite works on whole-world buffers); otherwise only the rect is rendered.
        let (rx1, ry1, rx2, ry2) = match (rect, use_template && view != "zslice") {
            (Some(r), false) => export_rect(r, w, h)?,
            _ => (0, 0, w - 1, h - 1),
        };
        let buf = if view == "zslice" {
            let max_z = world_max_z(world);
            if z < 0 || z > max_z { return Err(format!("Z must be 0–{max_z}, got {z}")); }
            render_zslice_patch_inner(world, z, rx1, ry1, rx2, ry2).pixels
        } else {
            // Cutaway is a top-down render with the cap applied, so the exported PNG matches
            // what's on screen without the frontend passing a separate view name.
            render_pixels_patch(world, rx1, ry1, rx2, ry2, cap).pixels
        };
        Ok((rx2 - rx1 + 1, ry2 - ry1 + 1, buf))
    };
    let (w, h, buf) = if use_template && view != "zslice" {
        let ws = read_ws(&state);
        let (w, h, mut buf) = render(&ws)?;
        if ws.template_bytes.is_some() {
            composite_template_full(&ws, w, h, &mut buf);
        }
        match rect {
            Some(r) => {
                let (x1, y1, x2, y2) = export_rect(r, w, h)?;
                (x2 - x1 + 1, y2 - y1 + 1, crop_rgba(&buf, w, x1, y1, x2, y2))
            }
            None => (w, h, buf),
        }
    } else {
        render(&read_ws(&state))?
    };
    let (w, h, buf) = scale_rgba(w, h, buf, scale.unwrap_or(1).clamp(1, 8))?;
    op.step(1, "Encoding PNG")?;
    let png = encode_rgba_png(&buf, w as u32, h as u32)?;
    op.step(2, "Writing file")?;
    fs::write(&path, &png).map_err(|e| format!("Failed to write PNG: {e}"))?;
    op.step(3, "Done")?;
    Ok(())
}


/// The whole world's top-down map (RGBA, full resolution), rendered one band of chunk rows at a
/// time. On a native `.emod` each band reads through transient columns (never into the arena) and
/// its samples are dropped before the next band, so the thumbnail of a whole world costs its own
/// pixels and nothing more. Bands are disjoint full-width rows, so they concatenate to exactly the
/// one-shot render.
fn render_world_in_bands(world: &LoadedWorld, cap: Option<i32>) -> Vec<u8> {
    const BAND_ROWS: i32 = 16 * 16;
    let (w, h) = ((world.w_chunks * 16) as i32, (world.h_chunks * 16) as i32);
    let mut pixels = Vec::with_capacity((w as usize) * (h as usize) * 4);
    let mut y = 0;
    while y < h {
        let y2 = (y + BAND_ROWS - 1).min(h - 1);
        pixels.extend(render_pixels_patch(world, 0, y, w - 1, y2, cap).pixels);
        y = y2 + 1;
    }
    pixels
}

/// Renders the top-down map to a temp PNG that fits the server's 2 MB preview limit (22.15):
/// halves the resolution (nearest-neighbour) until the encoded file is small enough. Returns the path.
#[tauri::command(async)]
fn render_upload_thumbnail(state: tauri::State<'_, AppState>) -> Result<String, String> {
    const LIMIT: usize = 2 * 1024 * 1024 - 64 * 1024;
    let (mut w, mut h, mut buf) = {
        let ws = read_ws(&state);
        let world = ws.world.as_ref().ok_or("No world loaded")?;
        let (w, h) = ((world.w_chunks * 16) as i32, (world.h_chunks * 16) as i32);
        (w, h, render_world_in_bands(world, ws.view_cap_z))
    };
    let mut png = encode_rgba_png(&buf, w as u32, h as u32)?;
    for _ in 0..4 {
        if png.len() <= LIMIT || w < 2 || h < 2 { break; }
        let (nw, nh) = (w / 2, h / 2);
        let mut out = Vec::with_capacity((nw * nh * 4) as usize);
        for y in 0..nh {
            for x in 0..nw {
                let i = (((y * 2) * w + x * 2) * 4) as usize;
                out.extend_from_slice(&buf[i..i + 4]);
            }
        }
        (w, h, buf) = (nw, nh, out);
        png = encode_rgba_png(&buf, w as u32, h as u32)?;
    }
    if png.len() > LIMIT { return Err("Map snapshot is still over 2 MB; choose a PNG by hand".into()); }
    let path = std::env::temp_dir().join(format!("vuencedit_thumb_{}.png", std::process::id()));
    fs::write(&path, &png).map_err(|e| format!("Failed to write snapshot: {e}"))?;
    Ok(path.to_string_lossy().into_owned())
}

// ── Selection ──────────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct SelectionInfo {
    x1: i32, y1: i32, x2: i32, y2: i32,
    z_min: i32, z_max: i32,
    width: i32,  // x2 - x1 + 1
    height: i32, // y2 - y1 + 1
    depth: i32,  // z_max - z_min + 1
    cell_count: Option<i32>, // Some(popcount) when a shaped mask matches this rect
    masked: bool,
}

/// What a rect command must stay inside: the loaded world's XY extent and top z. Built from the
/// world (`WorldLimits::of`), or the permissive no-world default, where the command's own "No world
/// loaded" error fires anyway.
#[derive(Clone, Copy, Debug)]
struct WorldLimits { width: i32, height: i32, max_z: i32 }

impl WorldLimits {
    fn of(world: Option<&LoadedWorld>) -> Self {
        match world {
            Some(w) => { let m = w.meta(); WorldLimits { width: m.width(), height: m.height(), max_z: world_max_z(w) } }
            None => WorldLimits { width: i32::MAX, height: i32::MAX, max_z: 63 },
        }
    }
}

/// A world-block XY rect that crossed the IPC boundary (audit B-3). `new` orders the corners, clips to
/// the world and hands back i64 extents, so `x2 - x1 + 1` can never wrap whatever the webview sent.
/// Edit commands that must not silently shrink a selection go through `validate_selection`, which
/// refuses a rect past the world instead; read/scatter commands that can sensibly clip use this.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IpcRect { x1: i32, y1: i32, x2: i32, y2: i32 }

impl IpcRect {
    /// `Err` when the clipped rect is empty (wholly outside the world).
    fn new(x1: i32, y1: i32, x2: i32, y2: i32, lim: WorldLimits) -> Result<IpcRect, String> {
        let (lo_x, hi_x) = (x1.min(x2), x1.max(x2));
        let (lo_y, hi_y) = (y1.min(y2), y1.max(y2));
        if hi_x < 0 || hi_y < 0 || lo_x >= lim.width || lo_y >= lim.height {
            return Err("Selection is outside the world".into());
        }
        Ok(IpcRect {
            x1: lo_x.max(0), y1: lo_y.max(0),
            x2: hi_x.min(lim.width - 1), y2: hi_y.min(lim.height - 1),
        })
    }
    fn width(&self) -> i64 { self.x2 as i64 - self.x1 as i64 + 1 }
    fn height(&self) -> i64 { self.y2 as i64 - self.y1 as i64 + 1 }
}

/// The edit commands' selection gate. Beyond ordering/sign checks it **refuses** a rect that reaches
/// past the world (B-3: `x2 = i32::MAX` used to wrap the extent negative and spin ~2³¹ columns under
/// the write guard), so every extent after this call fits an i32.
fn validate_selection(x1: i32, y1: i32, x2: i32, y2: i32, z_min: i32, z_max: i32, lim: WorldLimits) -> Result<(), String> {
    let max_z = lim.max_z;
    if x1 < 0 || y1 < 0 {
        return Err("Invalid XY bounds: x1/y1 must be >= 0".into());
    }
    if x2 < x1 || y2 < y1 {
        return Err("Invalid XY bounds: x2/y2 must be >= x1/y1".into());
    }
    if x2 >= lim.width || y2 >= lim.height {
        return Err(format!("Selection reaches past the world ({}×{} blocks)", lim.width, lim.height));
    }
    if z_min < 0 || z_max > max_z || z_max < z_min {
        return Err(format!("Invalid Z range {z_min}–{z_max}: must satisfy 0 ≤ zMin ≤ zMax ≤ {max_z}"));
    }
    Ok(())
}

/// Voxel cap for whole-volume allocations: 256M voxels ≈ 512 MB for a block_types+paints pair.
/// Originally clipboard-only (copy/move); also gates `delete_blocks`/`replace_blocks`/
/// `gradient_fill` (audit C1). It was added to bound their rect-sized undo snapshot; since 18.12 the
/// pre-image is copy-on-write and sized by the bands actually changed (`EditView`, with its own
/// trip), so this cap now bounds the edit's CPU time and returned patch instead. `width`/`height`/
/// `depth` are validated i32 selection extents, but the product must be computed in i64 — on a
/// large enough world it overflows i32 (and, cast to usize, sign-extends into a multi-exabyte
/// allocation request that aborts the process; see audit C3).
const MAX_CLIPBOARD_VOLUME: i64 = 256 * 1024 * 1024;

/// Clipboard voxel cap (31.6, D3), set per memory preset via `set_clipboard_cap`. Balanced default.
static CLIPBOARD_VOLUME_CAP: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(128 * 1024 * 1024);

#[tauri::command]
fn set_clipboard_cap(voxels: i64) {
    CLIPBOARD_VOLUME_CAP.store(
        voxels.clamp(16 * 1024 * 1024, MAX_CLIPBOARD_VOLUME),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// `validate_volume` with the per-preset clipboard cap (copy/cut and the paste-side buffers).
fn validate_clipboard_volume(width: i32, height: i32, depth: i32) -> Result<i64, String> {
    let vol = width as i64 * height as i64 * depth as i64;
    let cap = CLIPBOARD_VOLUME_CAP.load(std::sync::atomic::Ordering::Relaxed);
    if vol > cap {
        return Err(format!("Selection is {vol} blocks (limit {cap}). Select a smaller region."));
    }
    Ok(vol)
}

/// Computes width*height*depth in i64 and rejects selections whose voxel volume would blow the
/// transient-buffer budget shared by the clipboard and the undo-snapshot volume guard, before any
/// allocation is attempted.
fn validate_volume(width: i32, height: i32, depth: i32) -> Result<i64, String> {
    let vol = width as i64 * height as i64 * depth as i64;
    if vol > MAX_CLIPBOARD_VOLUME {
        return Err(format!(
            "Selection is {vol} blocks (limit {MAX_CLIPBOARD_VOLUME}). Select a smaller region."
        ));
    }
    Ok(vol)
}

/// Which voxel cap an edit's selection answers to (`Selection::open`).
#[derive(Clone, Copy)]
enum VolumeCap {
    /// `validate_volume`: the hard 256 M cap — an edit that buffers nothing (delete/replace/gradient/flow).
    Edit,
    /// `validate_clipboard_volume`: the per-preset clipboard cap — an edit that holds a source buffer (extrude/move).
    Clipboard,
}

/// A selection that passed the edit gate (48.1): the six corners, the world's top z and the shaped mask
/// that matches the rect (`active_mask`). Every selection edit opens one — **the single prologue** —
/// so a new edit command can't forget the bounds, the volume cap or the mask.
struct Selection {
    x1: i32, y1: i32, x2: i32, y2: i32,
    z_min: i32, z_max: i32,
    max_z: i32,
    mask: Option<SelectionMask>,
}

impl Selection {
    /// `[x1, y1, x2, y2, z_min, z_max]` as the command received them. `Err` when no world is loaded,
    /// the box reaches past the world (`validate_selection`) or its volume is over `cap`.
    fn open(ws: &WorldState, corners: [i32; 6], cap: VolumeCap) -> Result<Selection, String> {
        let [x1, y1, x2, y2, z_min, z_max] = corners;
        let world = ws.world.as_ref().ok_or("No world loaded")?;
        let lim = WorldLimits::of(Some(world));
        validate_selection(x1, y1, x2, y2, z_min, z_max, lim)?;
        let (w, h, d) = (x2 - x1 + 1, y2 - y1 + 1, z_max - z_min + 1);
        match cap {
            VolumeCap::Edit => validate_volume(w, h, d)?,
            VolumeCap::Clipboard => validate_clipboard_volume(w, h, d)?,
        };
        // Non-rectangular selection: a wand/lasso mask whose bbox equals this rect shapes the edit;
        // no match → rect-only (see `active_mask`).
        let mask = active_mask(ws, x1, y1, x2, y2);
        Ok(Selection { x1, y1, x2, y2, z_min, z_max, max_z: lim.max_z, mask })
    }
    fn width(&self) -> i32 { self.x2 - self.x1 + 1 }
    fn height(&self) -> i32 { self.y2 - self.y1 + 1 }
    fn depth(&self) -> i32 { self.z_max - self.z_min + 1 }
    fn rect(&self) -> (i32, i32, i32, i32) { (self.x1, self.y1, self.x2, self.y2) }
    /// The undo label: `"Delete 40×40×12"`.
    fn label(&self, verb: &str) -> String {
        format!("{verb} {}×{}×{}", self.width(), self.height(), self.depth())
    }
}

/// The selection edits that only rewrite the box (delete / replace / gradient): open the selection,
/// label it `"{verb} W×H×D"` and run `edit` through `with_edit`, whose patch is the selection itself.
fn selection_edit<F>(ws: &mut WorldState, corners: [i32; 6], verb: &str, edit: F) -> Result<EditResult, String>
where
    F: FnOnce(&mut EditView, &Selection) -> Result<(), String>,
{
    let sel = Selection::open(ws, corners, VolumeCap::Edit)?;
    with_edit(ws, &sel.label(verb), sel.rect(), |world| edit(world, &sel))
}

/// Validates and returns selection metadata. Every Phase 2b editing command
/// takes these same six parameters.
#[tauri::command(async)]
fn describe_selection(
    x1: i32, y1: i32, x2: i32, y2: i32,
    z_min: i32, z_max: i32,
    state: tauri::State<'_, AppState>,
) -> Result<SelectionInfo, String> {
    // Validate against the loaded world's real z ceiling (63 for 64z, 255 for 256z) rather than a
    // hardcoded 255 — otherwise a z range a 64z world can't hold would validate here.
    let (lim, cell_count) = {
        let ws = read_ws(&state);
        let mut lim = WorldLimits::of(ws.world.as_ref());
        if ws.world.is_none() { lim.max_z = 255; }
        // Not `active_mask(…).map(|m| m.count())` — that clones the whole bitset (up to 8 MB, audit
        // E-1) just to call `.count()` and drop it. `active_mask`'s owned-value contract stays for
        // its twelve other callers, which need it across a guard drop; this one doesn't.
        let cell_count = ws.selection_mask.as_ref()
            .filter(|m| m.matches_rect(x1, y1, x2, y2))
            .map(|m| m.count() as i32);
        (lim, cell_count)
    };
    validate_selection(x1, y1, x2, y2, z_min, z_max, lim)?;
    Ok(SelectionInfo {
        x1, y1, x2, y2, z_min, z_max,
        width:  x2 - x1 + 1,
        height: y2 - y1 + 1,
        depth:  z_max - z_min + 1,
        masked: cell_count.is_some(),
        cell_count,
    })
}

// ── Eden.eden template overlay ────────────────────────────────────────────────

/// Decode one column (4 RLE sub-chunks) from Eden.eden into a raw 32768-byte chunk.
/// Eden.eden voxel order: (lz, ly, lx) i.e. rle_i = lz*256 + ly*16 + lx.
/// Eden raw storage order: block at band*8192 + lx*256 + ly*16 + lz, paint at +4096.
pub(crate) fn decode_template_column(data: &[u8], col_offset: usize) -> Option<Box<[u8; 32768]>> {
    let mut raw = Box::new([0u8; 32768]);
    let mut pos = col_offset;
    for band in 0..4usize {
        if pos + 2 > data.len() { return None; }
        let size = (data[pos] as usize) * 256 + (data[pos + 1] as usize);
        if size < 2 || pos + size > data.len() { return None; }
        let payload = &data[pos + 2..pos + size];
        pos += size;
        let band_base = band * 8192;
        let mut rle_idx: usize = 0;
        let mut pi = 0usize;
        while pi + 2 < payload.len() && rle_idx < 4096 {
            let block = payload[pi];
            let paint = payload[pi + 1];
            let count = payload[pi + 2] as usize;
            pi += 3;
            for _ in 0..count {
                if rle_idx >= 4096 { break; }
                let lz = rle_idx / 256;
                let ly = (rle_idx % 256) / 16;
                let lx = rle_idx % 16;
                let storage = lx * 256 + ly * 16 + lz;
                raw[band_base + storage] = block;
                raw[band_base + 4096 + storage] = paint;
                rle_idx += 1;
            }
        }
    }
    Some(raw)
}

/// Decode a column's RLE directly to surface colors: one [r,g,b,a] per (lx*16+ly) position.
/// Scans bands from highest to lowest; within each band, a later (higher lz) non-air block
/// overwrites an earlier one. Stops filling positions once all 256 are covered.
/// Result: a=255 means a block exists at that column, a=0 means the entire column is air.
fn decode_template_surface(data: &[u8], col_offset: usize, sky: u8) -> Option<Box<[[u8; 4]; 256]>> {
    let mut surface = Box::new([[0u8; 4]; 256]);
    let mut filled = 0usize;

    // Collect sub-chunk offsets first (need to iterate bands highest-to-lowest)
    let mut offsets = [0usize; 4];
    let mut pos = col_offset;
    for band in 0..4usize {
        if pos + 2 > data.len() { return None; }
        let size = (data[pos] as usize) * 256 + (data[pos + 1] as usize);
        if size < 2 || pos + size > data.len() { return None; }
        offsets[band] = pos;
        pos += size;
    }

    // Process bands highest to lowest; within a band, last non-air block (highest lz) wins
    for band in (0..4usize).rev() {
        let pos0 = offsets[band];
        let size = (data[pos0] as usize) * 256 + (data[pos0 + 1] as usize);
        let payload = &data[pos0 + 2..pos0 + size];

        // Scan RLE forward; rle_idx = lz*256 + ly*16 + lx, so lz increases as rle_idx increases.
        // Overwrite band_top with each non-air block seen, so the last wins (highest lz).
        let mut band_top = [(0u8, 0u8); 256]; // (block_type, paint) per (lx*16+ly)
        let mut rle_idx: usize = 0;
        let mut pi = 0usize;
        while pi + 2 < payload.len() && rle_idx < 4096 {
            let block = payload[pi];
            let paint = payload[pi + 1];
            let count = payload[pi + 2] as usize;
            pi += 3;
            for _ in 0..count {
                if rle_idx >= 4096 { break; }
                let ly = (rle_idx % 256) / 16;
                let lx = rle_idx % 16;
                if block != 0 {
                    band_top[lx * 16 + ly] = (block, paint);
                }
                rle_idx += 1;
            }
        }

        // Merge into surface: only fill positions not already covered by a higher band
        for pos in 0..256 {
            let (bt, paint) = band_top[pos];
            if bt != 0 && surface[pos][3] == 0 {
                let [r, g, b] = block_color(bt, paint, sky);
                surface[pos] = [r, g, b, 255];
                filled += 1;
                if filled == 256 { break; }
            }
        }
        if filled == 256 { break; }
    }

    Some(surface)
}

/// Load an Eden.eden template file. Parses its i32+i32+u64 directory (different from
/// regular saves which use i16+u16+u32). Stores mmap + directory in WorldState.
/// Grab/release the OS cursor at the window level for the 3D pane's mouselook camera.
///
/// ⚠️ **Not identical across platforms, and the frontend now only calls this as a fallback.**
/// WKWebView on macOS doesn't grant the browser Pointer Lock API, so macOS always falls back to this
/// window-level grab: `set_cursor_grab` there disassociates the cursor via
/// `CGAssociateMouseAndMouseCursorPosition`, so mouse *delta* events keep flowing to JS
/// (`movementX/Y`) even while the cursor is frozen in place — exactly what the look camera reads.
/// On Windows, tao's `set_cursor_grab(true)` is `ClipCursor` to the whole window's *client rect*
/// (`CursorFlags::GRABBED`) — that **confines**, it doesn't lock: the hidden cursor keeps moving,
/// wanders off the 3D pane onto the ribbon/map/sidebar (clicks land there), and once it reaches the
/// window edge `movementX/Y` go to 0 so mouselook stops turning. WebView2 (Chromium) supports the
/// standard Pointer Lock API, which both confines *and* locks — `FlyView3D.tsx`'s
/// `setNativeCursorLock` tries `canvas.requestPointerLock()` first and only calls this command when
/// that's unavailable or refused (i.e. WKWebView). `set_cursor_visible(false)` hides the cursor
/// across the whole app while grabbed. The frontend must always release (`locked:false`) on
/// exit/blur/unmount, or the cursor stays frozen app-wide.
#[tauri::command]
fn set_cursor_lock(window: tauri::Window, locked: bool) -> Result<(), String> {
    window.set_cursor_grab(locked).map_err(|e| e.to_string())?;
    window.set_cursor_visible(!locked).map_err(|e| e.to_string())?;
    Ok(())
}

/// Decode a template's chunk-pointer directory, gated by `is_chunk_coord` like the world reader
/// (Phase 1f of the 256z-format plan) — provably a no-op on the shipped `Eden.eden` (every row is
/// in-range), but without it a corrupt/foreign row would make `expand_world` write a
/// garbage-RLE chunk at an unaddressable coordinate.
fn decode_template_dir(mmap: &[u8], dir_offset: usize) -> FxHashMap<(i32, i32), usize> {
    let n_entries = (mmap.len() - dir_offset) / 16;
    let mut template_dir: FxHashMap<(i32, i32), usize> = FxHashMap::with_capacity_and_hasher(n_entries, Default::default());
    let mut i = dir_offset;
    while i + 16 <= mmap.len() {
        let (tx, tz, offset) = decode_dir_entry(&mmap[i..i + 16]);
        let offset = offset as usize;
        if is_chunk_coord(tx) && is_chunk_coord(tz) && offset < mmap.len() {
            template_dir.insert((tx, tz), offset);
        }
        i += 16;
    }
    template_dir
}

#[tauri::command(async)]
fn load_eden_template(path: String, state: tauri::State<'_, AppState>) -> Result<u32, String> {
    let file = fs::File::open(&path).map_err(|e| format!("Cannot open template: {e}"))?;
    let mmap = unsafe { Mmap::map(&file).map_err(|e| format!("Cannot mmap template: {e}"))? };

    if mmap.len() < 192 {
        return Err("File too small to be a valid Eden.eden template".into());
    }

    let dir_offset = u64::from_le_bytes(
        mmap[32..40].try_into().map_err(|_| "Bad header")?
    ) as usize;

    if dir_offset >= mmap.len() || !(mmap.len() - dir_offset).is_multiple_of(16) {
        return Err("Invalid template directory offset".into());
    }

    let template_dir = decode_template_dir(&mmap, dir_offset);

    let chunk_count = template_dir.len() as u32;
    let mut ws = write_ws(&state);
    ws.template_bytes = Some(std::sync::Arc::new(mmap));
    ws.template_dir = template_dir;
    ws.template_surface_cache.clear();
    ws.ghost.clear_cells(); // a bundled-map ghost is the template's land
    Ok(chunk_count)
}

/// Render a top-down pixel patch from the Eden.eden template, aligned to the loaded world's
/// coordinate space. Returns RGBA pixels; alpha=0 where no template chunk exists.
/// Async: a first fetch over virgin template area can decode ~1,000 chunk columns (a 512px tile
/// spans 32×32 chunks) inline — off the main thread so it doesn't serialize other IPC behind it.
#[tauri::command(async)]
fn fetch_template_tile(
    x1: i32, y1: i32, x2: i32, y2: i32, lod: Option<u32>,
    state: tauri::State<'_, AppState>,
) -> Result<PixelPatch, String> {
    let lod = lod.unwrap_or(1).clamp(1, MAX_LOD);
    // Read guard only (audit H2) — `template_surface_cache` is interior-mutable now, so this no
    // longer serializes the whole backend behind an exclusive write guard on every panning tile.
    let ws = read_ws(&state);
    if ws.world.is_none() { return Err("No world loaded".into()); }
    if ws.template_bytes.is_none() { return Err("No template loaded".into()); }

    let min_x = ws.world.as_ref().unwrap().min_x;
    let min_y = ws.world.as_ref().unwrap().min_y;
    let sky    = ws.world.as_ref().unwrap().sky;
    let world_w = (ws.world.as_ref().unwrap().w_chunks * 16) as i32;
    let world_h = (ws.world.as_ref().unwrap().h_chunks * 16) as i32;

    let x1u = x1.clamp(0, world_w - 1) as u32;
    let y1u = y1.clamp(0, world_h - 1) as u32;
    let x2u = x2.clamp(0, world_w - 1) as u32;
    let y2u = y2.clamp(0, world_h - 1) as u32;
    let width  = (x2u - x1u) / lod + 1;
    let height = (y2u - y1u) / lod + 1;
    let mut pixels = vec![0u8; (width * height * 4) as usize];

    // Collect the chunks the *sampled* grid actually touches and decode the missing ones. At lod 1
    // that is every chunk in the tile's rect; at lod ≥ 16 only every (lod/16)-th chunk is sampled,
    // and enumerating the full rect instead would decode up to lod²× more template columns than the
    // tile can display (at lod 32 a tile spans 1024×1024 chunks but samples just 512×512 blocks).
    let mut txs: Vec<i32> = Vec::new();
    for ox in 0..width {
        let tx = ((x1u + ox * lod) / 16) as i32 + min_x;
        if txs.last() != Some(&tx) { txs.push(tx); }
    }
    let mut tzs: Vec<i32> = Vec::new();
    for oy in 0..height {
        let tz = ((y1u + oy * lod) / 16) as i32 + min_y;
        if tzs.last() != Some(&tz) { tzs.push(tz); }
    }
    for &tx in &txs {
        for &tz in &tzs {
            if ws.template_surface_cache.contains_key(&(tx, tz)) { continue; }
            if let Some(&col_off) = ws.template_dir.get(&(tx, tz)) {
                if let Some(surf) = decode_template_surface(ws.template_bytes.as_ref().unwrap(), col_off, sky) {
                    ws.template_surface_cache.insert((tx, tz), surf);
                }
            }
        }
    }

    for oy in 0..height {
        let py = y1u + oy * lod;
        let tz = (py / 16) as i32 + min_y;
        let ly = (py % 16) as usize;
        for ox in 0..width {
            let px = x1u + ox * lod;
            let tx = (px / 16) as i32 + min_x;
            let lx = (px % 16) as usize;

            if let Some(surf) = ws.template_surface_cache.get(&(tx, tz)) {
                let [r, g, b, a] = surf[lx * 16 + ly];
                if a == 255 {
                    let off = ((oy * width + ox) * 4) as usize;
                    pixels[off] = r; pixels[off+1] = g; pixels[off+2] = b; pixels[off+3] = 255;
                }
            }
        }
    }

    Ok(PixelPatch { x: x1u, y: y1u, width, height, lod, pixels })
}

/// Write one chunk's bytes, zero-padded up to `chunk_size` (audit C3), **leaving holes** (41.5b):
/// every all-zero 4 KB piece, and the padding, is seeked over rather than written, so a sparse file
/// stays sparse and the writer's disk cost is the output's non-zero pages. The writer must be
/// seekable and its end is only extended by a later write (or `set_len`): a chunk ending in a hole
/// leaves the position `chunk_size` further on and the length unchanged. A `BufWriter` flushes before
/// it seeks, so buffered bytes never land out of place. The source is a borrowed slice of the mmap,
/// so the padding can't be `resize`d onto an owned copy.
pub(crate) fn write_chunk_padded<W: Write + std::io::Seek>(writer: &mut W, src: &[u8], chunk_size: usize) -> Result<(), String> {
    const PIECE: usize = 4096;
    let werr = |e: std::io::Error| format!("Write error: {e}");
    let n = src.len().min(chunk_size);
    let mut hole = 0u64;
    for piece in src[..n].chunks(PIECE) {
        if piece.iter().all(|&b| b == 0) {
            hole += piece.len() as u64;
            continue;
        }
        if hole > 0 {
            writer.seek(std::io::SeekFrom::Current(hole as i64)).map_err(werr)?;
            hole = 0;
        }
        writer.write_all(piece).map_err(werr)?;
    }
    hole += (chunk_size - n) as u64;
    if hole > 0 {
        writer.seek(std::io::SeekFrom::Current(hole as i64)).map_err(werr)?;
    }
    Ok(())
}

/// Expand (39.2): the open world plus the missing chunks of the template's 180×180 square
/// (`shape`: ring, holes or the square), written to a **new** file. A Classic
/// world generates them from its seed; seed 0 / the bundled map copy them from the loaded
/// `Eden.eden`, or generate Classic from a picked `seed` (39.4); void is refused. The writer is `worldgen::rebuild` (see `expand` there).
#[tauri::command(async)]
fn expand_world(
    output_path: String,
    shape: worldgen::rebuild::ExpandShape,
    seed: Option<i32>,
    app_handle: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    cancel: tauri::State<'_, ExpandCancel>,
) -> Result<worldgen::rebuild::RebuildResult, String> {
    cancel.reset();
    // The **read** guard is held for the whole write (audit C3). This used to copy every user
    // chunk into a `Vec<(i32,i32,Vec<u8>)>` first — a second full copy of the world in RAM, for a
    // write whose own UI warns the output can be ~1 GB — purely so the guard could be dropped
    // before the loop. Holding a *shared* guard costs nothing that matters here: concurrent
    // readers (tile fetches, the 3D pane, cursor reads) still run, only edits queue, and the
    // operation already tells the user to save and stop editing before it starts. In exchange the
    // chunk bytes stream straight out of the mmap, so peak RAM is one batch rather than one world.
    // Nothing inside the write re-enters the lock — a nested acquire would deadlock behind any
    // writer that queued in between (`std::sync::RwLock` is neither reentrant nor upgradable).
    let ws = read_ws(&state);
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    refuse_source_overwrite(&ws, &output_path)?;
    let template = ws.template_bytes.as_ref().map(|t| (t.as_ref().as_ref(), &ws.template_dir));
    timing_log!(
        "[EXPAND] shape={shape:?}; template {}; generator {:?}; picked seed {seed:?}",
        template.is_some(), world.generator,
    );
    let plan = worldgen::rebuild::plan_with_pick(&ws, seed);
    worldgen::rebuild::expand_with(
        &worldgen::write::WriteCtx::of(&ws), &output_path, world, template, shape, plan,
        || cancel.cancelled(),
        |done, total, phase| emit_write_progress(&app_handle, "expand_progress", done, total, phase),
    )
}

/// Progress payload of Materialize/Expand (41.3): the writer's `done`/`total`, with the phase it
/// reports (41.5a: the writer knows; the clone writer starts at "Generating").
#[derive(Clone, serde::Serialize)]
struct WriteProgress { pct: u32, phase: &'static str }

fn emit_write_progress(app: &tauri::AppHandle, event: &str, done: usize, total: usize, phase: worldgen::write::Phase) {
    let pct = (done as f64 / total.max(1) as f64 * 100.0) as u32;
    let _ = app.emit(event, WriteProgress { pct, phase: phase.label() });
}

/// Stage-then-publish wrapper for the rebuilding writer, `worldgen::rebuild` (audit C-01, 29.1). `write` gets
/// `<out>.savetmp`; on `Ok` it is `publish`ed over `out`, on `Err` (cancel included) only the temp
/// is deleted — the destination, which may be the open world's own file, is never truncated.
fn with_staged_output<T>(
    output_path: &str, write: impl FnOnce(&str) -> Result<T, String>,
) -> Result<T, String> {
    let mut tmp = std::ffi::OsString::from(output_path);
    tmp.push(".savetmp");
    let tmp = std::path::PathBuf::from(tmp);
    let tmp_str = tmp.to_str().ok_or("Output path is not valid UTF-8")?;
    match write(tmp_str) {
        Ok(v) => { publish(&tmp, output_path, "finalize output file")?; Ok(v) }
        Err(e) => { let _ = fs::remove_file(&tmp); Err(e) }
    }
}

/// Refuse an output path that names the file the open world was loaded from (C-01).
fn refuse_source_overwrite(ws: &WorldState, output_path: &str) -> Result<(), String> {
    let out = std::path::Path::new(output_path);
    let src = ws.disk_image.as_ref().map(|d| d.path.as_path())
        .or_else(|| ws.adopted.as_ref().map(|a| a.world_path.as_path()));
    if src.is_some_and(|p| emod::same_file(p, out)) {
        return Err("That is the file you currently have open. Choose a different name for the new world.".into());
    }
    Ok(())
}

/// Materialize ungenerated chunk space (holes inside the current bounds, or growth beyond them)
/// into real chunks, written to a **sibling output file** — this never edits the loaded world in
/// place, so it never has to touch `with_edit`'s chunk-delta undo system (locked-in decision:
/// non-undoable, confirm-first on the frontend, with an auto-reload of `output_path` after a
/// successful write). The fill follows the world's resolved generator (Stage 39.1: Classic terrain
/// for a Classic world, flat otherwise, refused on void); the writer is `worldgen::rebuild`.
/// `stone_depth`/`dirt_depth` are used only by the flat fill; `seed` (39.4) picks Classic land for a
/// world with no generator instead.
#[tauri::command(async)]
#[allow(clippy::too_many_arguments)] // Tauri injects the last three
fn materialize_chunks(
    output_path: String,
    coords: Vec<(i32, i32)>,
    stone_depth: u8,
    dirt_depth: u8,
    seed: Option<i32>,
    flat_layers: Option<bool>,
    app_handle: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    cancel: tauri::State<'_, ExpandCancel>,
) -> Result<worldgen::rebuild::RebuildResult, String> {
    cancel.reset();
    if coords.is_empty() {
        return Err("No chunks selected".into());
    }
    if coords.len() > MAX_MATERIALIZE_CHUNKS {
        return Err(format!(
            "Selection too large: {} chunks exceeds the {} limit for a single materialize operation",
            coords.len(), MAX_MATERIALIZE_CHUNKS
        ));
    }

    if let Some(&(bad_x, bad_y)) = coords.iter().find(|&&(cx, cy)| !is_chunk_coord(cx) || !is_chunk_coord(cy)) {
        return Err(format!(
            "Chunk coordinate ({bad_x}, {bad_y}) is outside the addressable range \
             0..{CHUNK_COORD_LIMIT}, so the game cannot index it"
        ));
    }

    // Read guard held across the whole write, streaming each existing chunk out of the mmap —
    // see the identical rationale on `expand_world` (audit C3).
    let ws = read_ws(&state);
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    refuse_source_overwrite(&ws, &output_path)?;
    let chunk_size = world.chunk_size;
    let surface_z: u32 = 1 + stone_depth as u32 + dirt_depth as u32;
    let params = FlatChunkParams { chunk_size, stone_depth, dirt_depth, surface_z };

    // Existing chunks always win (the writer skips them); de-dupe the incoming list too (a selection
    // rect and a bystander drag could both name the same cell).
    let mut to_add: Vec<(i32, i32)> = coords.into_iter()
        .filter(|k| !world.chunk_map.contains_key(k))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    to_add.sort_unstable();

    // The reloaded world's bbox is the union of the old chunks and the new ones, and every 2D view
    // is sized by it. Log it: `coords` arrives from the frontend in **absolute** chunk coordinates
    // (a real Eden world sits near 4050,4150), and passing local 0-based indices instead writes the
    // terrain thousands of chunks away — a silent, file-persistent corruption whose only visible
    // symptom is a blank, sluggish 2D map. A one-line before/after makes that obvious on the spot.
    {
        let (mut ox0, mut oy0, mut ox1, mut oy1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for &(cx, cy) in world.chunk_map.keys() {
            ox0 = ox0.min(cx); oy0 = oy0.min(cy);
            ox1 = ox1.max(cx); oy1 = oy1.max(cy);
        }
        let (mut nx0, mut ny0, mut nx1, mut ny1) = (ox0, oy0, ox1, oy1);
        for &(cx, cy) in &to_add {
            nx0 = nx0.min(cx); ny0 = ny0.min(cy);
            nx1 = nx1.max(cx); ny1 = ny1.max(cy);
        }
        timing_log!(
            "[MATERIALIZE] adding {} chunk(s); generator {:?}; picked seed {seed:?}; bbox ({ox0},{oy0})–({ox1},{oy1}) [{}×{}] → \
             ({nx0},{ny0})–({nx1},{ny1}) [{}×{}]",
            to_add.len(),
            world.generator,
            ox1 - ox0 + 1, oy1 - oy0 + 1,
            nx1 - nx0 + 1, ny1 - ny0 + 1,
        );
    }

    // A bundled-map world may ask for flat layers instead of `Eden.eden` (`flat_layers`).
    let plan = match seed {
        None => worldgen::rebuild::cached_fill_plan(&ws).map(|p| match p {
            worldgen::rebuild::FillPlan::Template if flat_layers == Some(true) => worldgen::rebuild::FillPlan::Flat,
            p => p,
        }),
        Some(_) => worldgen::rebuild::fill_plan(world, seed),
    };
    let template = ws.template_bytes.as_ref().map(|t| (t.as_ref().as_ref(), &ws.template_dir));
    worldgen::rebuild::materialize_with(
        &worldgen::write::WriteCtx::of(&ws), &output_path, world, &to_add, &params, plan, template,
        || cancel.cancelled(),
        |done, total, phase| emit_write_progress(&app_handle, "materialize_progress", done, total, phase),
    )
}

/// Return a top-down pixel patch for the rectangle (x1,y1)–(x2,y2).
/// Used by the tiled frontend to fetch individual map tiles on demand.
///
/// `lod` (audit H6) is the world-blocks-per-pixel step: the frontend passes the largest power of
/// two that still keeps one output pixel ≤ one screen pixel, so zoomed-out tiles cost `lod²` less
/// to render and `lod²` less to ship. Omitted/`1` = full resolution (the pre-LOD behaviour).
#[tauri::command(async)]
fn fetch_tile(
    x1: i32, y1: i32, x2: i32, y2: i32, lod: Option<u32>,
    state: tauri::State<'_, AppState>,
) -> Result<PixelPatch, String> {
    let ws = read_ws(&state);
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    let style = ws.map_style();
    let lod = lod.unwrap_or(1);
    // The first zoomed-out, uncapped tile builds the overview raster (18.15); LOD 1 and cutaway
    // views never need one, so a session that stays zoomed in never allocates it.
    if lod >= 2 && style.cap.is_none() { world.ensure_overview(ws.overview_budget); }
    let patch = render_pixels_patch_styled(world, x1, y1, x2, y2, style, lod);
    // The renderers clip internally; the log walks chunks itself, so hand it the clipped rect too.
    let (cx1, cy1, cx2, cy2) = voxel_core::render::clamp_rect(world.meta(), x1, y1, x2, y2);
    log_band_scan_savings(world, cx1 as i32, cy1 as i32, cx2 as i32, cy2 as i32, lod, style.cap.is_none());
    drop(ws);
    emod_native::arena_trim(&state); // safe point 2 (37.N5b): never waits
    Ok(patch)
}

/// `[PAGES]` instrumentation for the H1 working-set work (Stage 0 of
/// `the-windows-mmap-working-set-lucid-heron.md`): how many band *block halves* — i.e. pages — a
/// tile's column scans were allowed to reach, versus how many they would have reached before the
/// `top_band_hint` ceiling existed. The ratio is the whole fix, expressed as a number.
///
/// ⚠️ Reads hints with `peek`, never `top_band_hint`: forcing a scan here would make the
/// instrumentation itself page in the chunks it is supposed to be measuring, and would report
/// savings the render did not actually take. Chunks the render never looked at show up as
/// `unknown` and are counted pessimistically (full band count), which is the honest direction.
///
/// Debug builds only, by `timing_log!`'s own definition.
fn log_band_scan_savings(world: &LoadedWorld, x1: i32, y1: i32, x2: i32, y2: i32, lod: u32, uncapped: bool) {
    // Same shape as `timing_log!` itself — a const-folded early return rather than a `#[cfg]`, so
    // the code still type-checks in release builds and the optimiser drops it.
    if !cfg!(debug_assertions) { return; }
    {
        let (x1, x2) = (x1.min(x2), x1.max(x2));
        let (y1, y2) = (y1.min(y2), y1.max(y2));
        let (cx1, cx2) = (x1.div_euclid(16) + world.min_x, x2.div_euclid(16) + world.min_x);
        let (cy1, cy2) = (y1.div_euclid(16) + world.min_y, y2.div_euclid(16) + world.min_y);
        let (mut chunks, mut unknown, mut hinted, mut full) = (0u64, 0u64, 0u64, 0u64);
        for cy in cy1..=cy2 {
            for cx in cx1..=cx2 {
                if world.chunk_map.get(&(cx, cy)).is_none() { continue; }
                chunks += 1;
                full += world.num_bands as u64;
                match world.top_bands.peek(cx, cy) {
                    Some(b) => hinted += b as u64 + 1,
                    None => { unknown += 1; hinted += world.num_bands as u64; }
                }
            }
        }
        if chunks > 0 {
            // `overview()` is a plain `OnceLock` read — it never builds the raster.
            let raster = world.overview();
            let served_by = uncapped && raster.is_some_and(|r| r.serves(lod));
            let (rs, rm) = raster.map_or((0, 0), |r| r.counters());
            timing_log!("[PAGES] fetch_tile  lod={lod}  chunks={chunks}  unknown_hints={unknown}  \
                         band_halves={hinted}/{full} ({:.0}%)  raster={}  raster_samples={rs}/{rm}",
                hinted as f64 / full.max(1) as f64 * 100.0,
                if served_by { "served" } else { "off" });
        }
    }
}

/// Cell cap for `chunk_occupancy`: 16 Mi chunks, far beyond any world's chunk grid.
const MAX_OCCUPANCY_CELLS: i64 = 16 * 1024 * 1024;

/// Report which chunks in the queried chunk-coordinate rectangle [x1,y1]–[x2,y2] actually exist
/// in `chunk_map`. Unlike `fetch_tile`, this is deliberately **not clamped** to the current world
/// bbox — it's the occupancy probe behind the materialize-select tool, which must be able to query
/// space outside today's bounds (that's the whole point: growth beyond bounds looks the same to
/// this command as a hole inside them, both come back 0). Row-major, one byte per queried chunk
/// cell: 1 = chunk present, 0 = absent ("ungenerated").
#[tauri::command(async)]
fn chunk_occupancy(
    x1: i32, y1: i32, x2: i32, y2: i32,
    state: tauri::State<'_, AppState>,
) -> Result<Vec<u8>, String> {
    let ws = read_ws(&state);
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    let (x1, x2) = (x1.min(x2), x1.max(x2));
    let (y1, y2) = (y1.min(y2), y1.max(y2));
    // i64 extents + a cap (B-3): `x2 - x1 + 1` wraps in i32, and the sign-extended `usize` is an
    // alloc abort. Unclamped on purpose (see above), so cap the count instead.
    let (w64, h64) = (x2 as i64 - x1 as i64 + 1, y2 as i64 - y1 as i64 + 1);
    if w64 * h64 > MAX_OCCUPANCY_CELLS {
        return Err(format!("Occupancy query is {} chunks (limit {MAX_OCCUPANCY_CELLS}).", w64 * h64));
    }
    let (w, h) = (w64 as usize, h64 as usize);
    let mut out = vec![0u8; w * h];
    for cy in y1..=y2 {
        for cx in x1..=x2 {
            let idx = (cy - y1) as usize * w + (cx - x1) as usize;
            out[idx] = world.chunk_map.contains_key(&(cx, cy)) as u8;
        }
    }
    Ok(out)
}

/// Set (or clear) the cutaway ceiling. `None` restores the normal "true surface" view.
/// Every top-down render and every surface-consulting edit path reads this off `WorldState`,
/// so the frontend only has to set it once per mode/slider change (then refetch its tiles).
/// Set the top-down map's relief (hillshade) strength — percent of the default, `None`/0 = off
/// (Stage 13.2). A preference, so it's allowed with no world loaded and survives loads; the
/// frontend refetches its tiles once this resolves, exactly as after `set_view_cap`.
#[tauri::command(async)]
fn set_view_relief(strength: Option<u8>, state: tauri::State<'_, AppState>) -> Result<(), String> {
    write_ws(&state).view_relief = strength.filter(|&s| s > 0);
    Ok(())
}

#[tauri::command(async)]
fn set_view_cap(cap: Option<i32>, state: tauri::State<'_, AppState>) -> Result<(), String> {
    let mut ws = write_ws(&state);
    let cap = match cap {
        None => None,
        Some(c) => {
            let world = ws.world.as_ref().ok_or("No world loaded")?;
            Some(c.clamp(0, world_max_z(world)))
        }
    };
    ws.view_cap_z = cap;
    Ok(())
}

/// Mirror the 2D map's current level-of-detail step into `WorldState` (audit M3). MapCanvas calls
/// this whenever `lodForScale(scale)` changes — and reports 1 whenever it isn't drawing LOD tiles
/// (any mode that isn't drawing LOD tiles — canvases are then 1:1), so an edit patch is never coarser than
/// the surface it will be blitted onto. Same rationale as `set_view_cap` for living on the state
/// rather than becoming an argument on all 11 editing commands.
#[tauri::command(async)]
fn set_view_lod(lod: u32, state: tauri::State<'_, AppState>) -> Result<(), String> {
    let mut ws = write_ws(&state);
    ws.view_lod = lod.clamp(1, MAX_LOD);
    Ok(())
}

/// Set the per-session undo/redo byte budget (memory-budget presets, §1c of the 2026-08
/// memory-efficiency pass) and immediately re-trim both stacks to it. Clamped server-side so a
/// malformed frontend value can't disable the ceiling entirely or starve undo to nothing.
#[tauri::command(async)]
fn set_undo_budget(bytes: usize, state: tauri::State<'_, AppState>) -> Result<(), String> {
    let mut ws = write_ws(&state);
    let budget = bytes.clamp(MIN_UNDO_BYTE_BUDGET, MAX_UNDO_BYTE_BUDGET);
    ws.undo_budget = budget;
    // Split the guard's single `DerefMut` into disjoint field borrows up front — the borrow
    // checker can't see through a custom Deref impl to know `undo_stack`/`redo_stack` don't alias.
    let WorldState { undo_stack, undo_bytes, undo_groups, redo_stack, redo_bytes, redo_groups, .. } = &mut *ws;
    trim_stack(undo_stack, undo_bytes, undo_groups, budget);
    trim_stack(redo_stack, redo_bytes, redo_groups, budget);
    Ok(())
}

/// Set the overview raster's byte budget (memory-budget preset, 18.15). Clamped server-side. If the
/// open world's raster would now get a different granularity it is dropped, and the next zoomed-out
/// tile rebuilds it (from the world — the cells aren't convertible between granularities).
#[tauri::command(async)]
fn set_overview_budget(bytes: usize, state: tauri::State<'_, AppState>) -> Result<(), String> {
    let mut ws = write_ws(&state);
    let budget = bytes.clamp(overview::MIN_OVERVIEW_BUDGET, overview::MAX_OVERVIEW_BUDGET);
    ws.overview_budget = budget;
    if let Some(w) = ws.world.as_mut() {
        let current = w.overview().map(|r| r.granularity());
        let grid = w.w_chunks as usize * w.h_chunks as usize;
        let wanted = overview::choose_granularity(w.chunk_map.len(), grid, budget);
        if w.overview.get().is_some() && current != wanted { w.overview = std::sync::OnceLock::new(); }
    }
    Ok(())
}

/// Set the native `.emod` arena's cap (memory preset, 37.N5b, memory plan §4.1), clamped to
/// 16–256 MB. A write-guard command, so lowering it evicts (and, if pinned bytes now pass half the
/// cap, spills) **right here**: safe point 1. `VUENCEDIT_ARENA_CAP_MB` overrides the live cap (a
/// measurement run holds its number whatever Settings say); the preset is still remembered.
#[tauri::command(async)]
fn set_world_cache_budget(bytes: usize, state: tauri::State<'_, AppState>) -> Result<(), String> {
    let mut ws = write_ws(&state);
    set_world_cache_budget_locked(&mut ws, emod_native::clamp_world_cache(bytes), emod_native::cap_overridden());
    Ok(())
}

/// [`set_world_cache_budget`] under a held write guard, with `budget` already clamped (tests call it
/// directly with small caps). `keep_cap`: the env override is set, so the live arena keeps its cap.
fn set_world_cache_budget_locked(ws: &mut WorldState, budget: usize, keep_cap: bool) {
    ws.world_cache_budget = budget;
    if keep_cap {
        return;
    }
    if let Some(a) = ws.world.as_mut().and_then(|w| w.bytes.as_arena_mut()) {
        a.set_cap(budget);
        arena_safe_point(ws);
    }
}

/// Return a z-slice patch for just the rectangle (x1,y1)–(x2,y2) at level z.
/// Used after edits when the frontend is in z-slice mode, avoiding a full 243 MB re-render.
#[tauri::command(async)]
fn render_zslice_patch(
    z: i32, x1: u32, y1: u32, x2: u32, y2: u32, lod: Option<u32>,
    state: tauri::State<'_, AppState>,
) -> Result<PixelPatch, String> {
    let ws = read_ws(&state);
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    let max_z = world_max_z(world);
    if z < 0 || z > max_z {
        return Err(format!("Z must be 0–{max_z}, got {z}"));
    }
    let patch = render_zslice_patch_lod(world, z, x1 as i32, y1 as i32, x2 as i32, y2 as i32, lod.unwrap_or(1));
    drop(ws);
    emod_native::arena_trim(&state); // safe point 2 (37.N5b)
    Ok(patch)
}

// ── Editing — pure inner functions (also called by tests) ─────────────────────

fn delete_blocks_inner(
    world: &mut impl VoxelViewMut,
    x1: i32, y1: i32, x2: i32, y2: i32,
    z_min: i32, z_max: i32,
    mask: Option<&SelectionMask>,
) {
    // Per column, per band run: probe the band read-only first and only ask for a writable band
    // when some cell in the run isn't already air — under `EditView` that's what keeps a delete over
    // air from capturing (and a `MAP_SHARED` page from being dirtied) for nothing (18.12).
    rewrite_column_runs(world, x1, y1, x2, y2, z_min, z_max, mask, |_, _| Some((0, 0)));
}

#[allow(clippy::too_many_arguments)]
fn replace_blocks_inner(
    world: &mut impl VoxelViewMut,
    x1: i32, y1: i32, x2: i32, y2: i32,
    z_min: i32, z_max: i32,
    new_block_type: u8,
    new_paint: u8,
    filter_block_type: Option<u8>,
    filter_paint: Option<u8>,
    filter_invert: bool,
    mask: Option<&SelectionMask>,
) {
    rewrite_column_runs(world, x1, y1, x2, y2, z_min, z_max, mask, |bt, pt| {
        let type_ok  = filter_block_type.is_none_or(|ft| bt == ft);
        let paint_ok = filter_paint.is_none_or(|fp| pt == fp);
        // passes==filter_invert means "skip": skip matching when normal, skip non-matching when inverted
        if (type_ok && paint_ok) == filter_invert { None } else { Some((new_block_type, new_paint)) }
    });
}

/// The shared loop behind delete/replace: for every (masked) column of the rect and every band run
/// of `z_min..=z_max`, `f(block, paint)` says what the cell becomes (`None` = leave it). Each run is
/// checked on the read-only band first; a writable band is requested only when some cell would
/// actually change, and only changed cells are stored.
#[allow(clippy::too_many_arguments)]
fn rewrite_column_runs(
    world: &mut impl VoxelViewMut,
    x1: i32, y1: i32, x2: i32, y2: i32,
    z_min: i32, z_max: i32,
    mask: Option<&SelectionMask>,
    f: impl Fn(u8, u8) -> Option<(u8, u8)>,
) {
    let (mnx, mny) = world.chunk_origin();
    let z_min = z_min.max(0);
    let changes = |bt: u8, pt: u8| f(bt, pt).is_some_and(|n| n != (bt, pt));
    for px in x1..=x2 {
        for py in y1..=y2 {
            if let Some(m) = mask { if !m.contains(px, py) { continue; } }
            // 37.N5b: no band slice is held here, so a native session may evict what this loop only read.
            world.checkpoint();
            let cx = px / 16 + mnx;
            let cy = py / 16 + mny;
            let col = (px % 16) as usize * 256 + (py % 16) as usize * 16;
            let mut z = z_min;
            while z <= z_max {
                let band = (z / 16) as usize;
                let z_end = z_max.min(band as i32 * 16 + 15);
                let (lz0, lz1) = ((z % 16) as usize, (z_end % 16) as usize);
                z = z_end + 1;
                let Some(b) = world.band_bytes(cx, cy, band) else { break };
                let any = (lz0..=lz1).any(|lz| {
                    let bi = col + lz;
                    bi + 4096 < b.len() && changes(b[bi], b[bi + 4096])
                });
                if !any { continue; }
                let Some(b) = world.band_bytes_mut(cx, cy, band) else { continue };
                for lz in lz0..=lz1 {
                    let (bi, pi) = (col + lz, col + lz + 4096);
                    if pi >= b.len() { continue; }
                    if let Some(n) = f(b[bi], b[pi]) {
                        if n != (b[bi], b[pi]) { b[bi] = n.0; b[pi] = n.1; }
                    }
                }
            }
        }
    }
}

/// Write `bytes` to `path` atomically: stage into a sibling `<path>.savetmp` file, then rename it
/// over the destination. rename() swaps the directory entry in one step (both POSIX and Windows
/// implement replace-if-exists), so a crash mid-write can never leave a half-written world on disk
/// — the previous file survives until the rename completes. Staging also means we never write over
/// a file that's currently memory-mapped: the loaded world is mapped from a private temp copy (see
/// load_world), never the destination, so on Windows the destination isn't locked and rename wins.
fn atomic_write(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    atomic_write_progress(path, &[bytes], None)
}

/// How much of a save is written between progress reports. Large enough that the chunking costs
/// nothing (one `write_all` per 16 MB), small enough that a 2 GB save reports ~128 times.
const SAVE_PROGRESS_CHUNK: usize = 16 * 1024 * 1024;

/// `atomic_write` with an optional progress handle (audit C6/M14). Saves are deliberately **not**
/// cancellable — `try_incremental_save` writes in place through a committed WAL that the next load
/// rolls forward, so "cancel" has no coherent meaning there, and stopping a full write halfway
/// would only mean throwing away work the user asked for. They do now report progress, which is
/// what makes a multi-minute save on a large world distinguishable from a hang.
///
/// `parts` are written back to back — a world is `[file_image.head, file_image.tail]` (27.0b).
fn atomic_write_progress(
    path: &std::path::Path, parts: &[&[u8]], op: Option<&LongOpHandle>,
) -> Result<(), String> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".savetmp");
    let tmp = std::path::PathBuf::from(tmp);
    let total: u64 = parts.iter().map(|p| p.len() as u64).sum();
    // audit P-4: not covered transitively by `make_backup_if_absent` past the first save to a path.
    ensure_room_for(&tmp, total).map_err(|e| e.to_string())?;
    let write_result = (|| -> Result<(), String> {
        let mut f = fs::File::create(&tmp).map_err(|e| format!("Failed to write temp file: {e}"))?;
        let mut done = 0u64;
        for bytes in parts {
            for part in bytes.chunks(SAVE_PROGRESS_CHUNK) {
                f.write_all(part).map_err(|e| format!("Failed to write temp file: {e}"))?;
                done += part.len() as u64;
                if let Some(op) = op { op.step(done, "Writing")?; }
            }
        }
        if let Some(op) = op { let _ = op.step(total, "Flushing"); }
        f.sync_all().map_err(|e| format!("Failed to sync temp file: {e}"))
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    publish(&tmp, path, "finalize save")
}

/// Full-save body for a `MAP_SHARED` world (18.11): `msync` the mapping so the temp file holds every
/// edit, then produce `<path>.savetmp` with `stage_copy` (APFS `clonefile` on macOS, a kernel copy
/// elsewhere) and rename it over the destination — same stage-then-rename atomicity as
/// `atomic_write_progress`. The mapping is only *flushed*, never read, so the save doesn't pull the
/// whole world into the working set. Caller holds the world read guard, so no edit lands between
/// the flush and the copy. Same on-disk bytes as writing `mmap` directly.
///
/// `tail` (27.0b): `Some((trailer_start, bytes))` when the trailer model is touched, so the temp's
/// own tail is stale — the clone then gets `bytes` written at `trailer_start` and is cut to end
/// right after them, before the fsync and rename. The temp itself is never changed.
fn atomic_copy_from_temp(
    mmap: &MmapMut, temp: &std::path::Path, path: &std::path::Path, op: Option<&LongOpHandle>,
    tail: Option<(u64, &[u8])>,
) -> Result<(), String> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".savetmp");
    let tmp = std::path::PathBuf::from(tmp);
    if let Some(op) = op { op.step(0, "Flushing")?; }
    mmap.flush().map_err(|e| format!("Failed to flush working copy: {e}"))?;
    if let Some(op) = op { op.step(0, "Copying")?; }
    let copy_result = (|| -> Result<(), String> {
        let _ = fs::remove_file(&tmp); // clonefile fails onto an existing destination
        // `stage_copy` does its own `ensure_room_for` (only when a clone isn't possible).
        stage_copy(temp, &tmp).map_err(|e| format!("Failed to write temp file: {e}"))?;
        let mut f = fs::OpenOptions::new().write(true).open(&tmp)
            .map_err(|e| format!("Failed to sync temp file: {e}"))?;
        if let Some((at, bytes)) = tail {
            f.set_len(at + bytes.len() as u64).map_err(|e| format!("Failed to write temp file: {e}"))?;
            f.seek(SeekFrom::Start(at)).map_err(|e| format!("Failed to write temp file: {e}"))?;
            f.write_all(bytes).map_err(|e| format!("Failed to write temp file: {e}"))?;
        }
        f.sync_all().map_err(|e| format!("Failed to sync temp file: {e}"))
    })();
    if let Err(e) = copy_result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    publish(&tmp, path, "finalize save")
}

/// Write `world.bytes` to `path`.  Before overwriting an existing file, copies
/// it to `path.bak` (or, when `backup_compressed`, zips it to `path.bak.zip`) — but only if that
/// backup doesn't already exist, so the first-save snapshot is preserved across multiple saves.
#[cfg(test)]
fn save_world_inner(world: &LoadedWorld, path: &str, backup_compressed: bool) -> Result<(), String> {
    save_world_progress(world, path, backup_compressed, None, None)
}

/// `save_world_inner` with an optional progress handle — see `atomic_write_progress`.
///
/// `shared_temp` (18.11): the staged temp file `world.bytes` is `MAP_SHARED` over, if any. When it's
/// given and the same length as the mapping, the destination is produced from that *file* — msync,
/// clone/copy, rename — so the write never streams the whole mapping through this process's working
/// set. Anything unexpected falls back to `atomic_write_progress` over the mapping.
fn save_world_progress(
    world: &LoadedWorld, path: &str, backup_compressed: bool, op: Option<&LongOpHandle>,
    shared_temp: Option<&std::path::Path>,
) -> Result<(), String> {
    if let Some(op) = op { op.step(0, "Backing up")?; }
    make_backup_if_absent(std::path::Path::new(path), backup_compressed)?;
    let image = eden_file_image(world)?; // E: `.eden`-only whole-image writer
    if let Some(temp) = shared_temp {
        if fs::metadata(temp).map(|m| m.len()).ok() == Some(world.bytes.len() as u64) {
            let tail = world.tail_rewritten().then(|| (world.trailer_start, &*image.tail));
            let mapped = world.bytes.as_mapped().ok_or(EDEN_ONLY)?;
            return atomic_copy_from_temp(mapped, temp, std::path::Path::new(path), op, tail);
        }
    }
    atomic_write_progress(std::path::Path::new(path), &[image.head, &image.tail], op)
}

/// Create a `.bak` (or `.bak.zip`) snapshot of `src` if neither already exists, and if `src` itself
/// exists (nothing to back up on a brand-new save target). Shared by every save path — full,
/// compressed, and the incremental step 1 — so the "only if absent" rule and the choice of backup
/// format can't drift between them.
fn make_backup_if_absent(src: &std::path::Path, backup_compressed: bool) -> Result<(), String> {
    if !src.exists() || existing_backup(src, backup_compressed).is_some() { return Ok(()); }
    let (plain_bak, zip_bak) = backup_paths(src);
    if backup_compressed {
        zip_file_contents(src, &zip_bak)
    } else {
        // Copy to `<bak>.tmp` and publish: `existing_backup` is just `.exists()`, so a copy that died
        // half-way under the final name would suppress every later backup (A-3).
        let mut tmp = plain_bak.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = std::path::PathBuf::from(tmp);
        if let Err(e) = stage_copy(src, &tmp) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("Failed to create backup: {e}"));
        }
        publish(&tmp, &plain_bak, "create backup")
    }
}

/// `(<src>.bak, <src>.bak.zip)`.
fn backup_paths(src: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let with = |ext: &str| { let mut b = src.as_os_str().to_owned(); b.push(ext); std::path::PathBuf::from(b) };
    (with(".bak"), with(".bak.zip"))
}

/// The backup that makes `make_backup_if_absent` a no-op for `src`, if any. With `backup_compressed`
/// a plain `.bak` from an earlier session with it off still counts as "already backed up" (don't
/// produce a second backup in the other format); without it only a plain `.bak` counts.
fn existing_backup(src: &std::path::Path, backup_compressed: bool) -> Option<std::path::PathBuf> {
    let (plain_bak, zip_bak) = backup_paths(src);
    if backup_compressed && zip_bak.exists() { return Some(zip_bak); }
    plain_bak.exists().then_some(plain_bak)
}

/// 18.8 (audit S-1 `.bak` policy): what the next save to `path` does about its one-time backup, so
/// the Save pane can say how big it is instead of changing the default. A plain `.bak` is a
/// world-sized copy that stays beside the user's file forever.
#[derive(Serialize)]
struct BackupStatus {
    /// File name of the backup already beside `path` (the next save leaves it alone), if any.
    existing_name: Option<String>,
    existing_bytes: u64,
    /// Current size of the file at `path` — what the next save copies (or zips) when there's no
    /// backup yet. 0 when `path` doesn't exist (a first save makes no backup).
    source_bytes: u64,
}

#[tauri::command(async)]
fn backup_status(path: String, backup_compressed: bool) -> BackupStatus {
    let src = std::path::Path::new(&path);
    let existing = existing_backup(src, backup_compressed);
    BackupStatus {
        existing_name: existing.as_ref()
            .and_then(|p| p.file_name()).map(|f| f.to_string_lossy().into_owned()),
        existing_bytes: existing.and_then(|p| fs::metadata(p).ok()).map_or(0, |m| m.len()),
        source_bytes: fs::metadata(src).map_or(0, |m| m.len()),
    }
}

/// Zip `src`'s *current on-disk contents* into `dst` at deflate level 6 (level 9 buys ~1% on voxel
/// data for several times the time — see `SAVE_DEFLATE_LEVEL`).
/// Used for `.bak.zip` backups, which must capture what's on disk *before* a save touches it — never
/// `world.bytes`, which is what's about to be written, not what's there now.
fn zip_file_contents(src: &std::path::Path, dst: &std::path::Path) -> Result<(), String> {
    use zip::write::{SimpleFileOptions, ZipWriter};
    let inner_name = src.file_name().and_then(|f| f.to_str()).unwrap_or("world.eden").to_string();
    let mut tmp = dst.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    // audit P-4: `needed` is the *uncompressed* source size — the deflated output is never larger,
    // so this over-estimates rather than under, keeping the "cannot tell ⇒ proceed" bias.
    if let Ok(md) = fs::metadata(src) {
        ensure_room_for(&tmp, md.len()).map_err(|e| e.to_string())?;
    }
    let write_result = (|| -> Result<(), String> {
        // Stream the source straight into the zip entry rather than `read_to_end`-ing it into a
        // `Vec` first (audit P-5) — `save_world_compressed` a few lines away already gets this right.
        let mut src_file = fs::File::open(src).map_err(|e| format!("Failed to read backup source: {e}"))?;
        let file = fs::File::create(&tmp).map_err(|e| format!("Failed to create backup file: {e}"))?;
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .compression_level(Some(SAVE_DEFLATE_LEVEL));
        zip.start_file(&inner_name, options).map_err(|e| format!("Zip error: {e}"))?;
        std::io::copy(&mut src_file, &mut zip).map_err(|e| format!("Write error: {e}"))?;
        let f = zip.finish().map_err(|e| format!("Zip finish error: {e}"))?;
        drop(f);
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    publish(&tmp, dst, "finalize backup")
}

// ── Incremental in-place save (audit C2 Stage 4) ──────────────────────────────
//
// A repeat ⌘S over the same file rewrites only the chunks that changed since that file was last
// written, instead of pushing the whole world (plus `atomic_write`'s staging copy) through the disk
// again. On a 2 GB world that's the difference between ~8 s of I/O and ~0.1 s.
//
// The price is `atomic_write`'s temp+rename guarantee: bytes go into the user's file in place, so a
// crash mid-write would otherwise leave it part-old/part-new with nothing to say which parts. A
// redo write-ahead log restores the guarantee:
//
//   1. `.bak` first (only if absent) — the pre-save file survives even a catastrophic outcome.
//   2. Write `<path>.wal`: every span this save will apply, then a commit record, then fsync the WAL
//      and its parent directory. Nothing has touched the destination yet.
//   3. Apply the spans in place, fsync the destination.
//   4. Retire the WAL (`retire_wal`: delete it, or zero its magic if the delete fails).
//
// The WAL's header binds it to the destination's identity (`wal_dest_id`, 29.4), so a log that
// outlives its save never replays over a file that has since replaced this one.
//
// Crash after 2 and before 4 → the next `load_world` finds a committed WAL and rolls it forward
// (`recover_wal`); the spans hold exactly the bytes that belong at their offsets, so replaying an
// already-applied WAL is a no-op. Crash *during* 2 → the WAL has no commit record, so it's discarded
// and the destination was never touched. Either way there is no state in which the file on disk is
// both incomplete and unrepairable.
//
// This works only because a loaded world's head layout is immutable: every writer emits
// `file_image()` = `bytes[..trailer_start]` + the trailer, so `chunk_map[(cx,cy)]` is a *file* offset
// as much as a memory offset, and nothing mutates the layout for the life of one `LoadedWorld` (world
// generation and template expansion write brand-new files and force a reload). The one thing that
// moves is the end of the file (27.0b): a touched trailer goes in as a tail record, applied first —
// `set_len` to the final length, then the bytes — so `wal_validate` accepts the old or the final
// length and nothing in between.

/// `<path>.wal` — the redo log for an in-place incremental save. A sibling of the destination, like
/// `.savetmp` and `.bak`, so it's guaranteed to be on the same filesystem.
fn wal_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".wal");
    std::path::PathBuf::from(p)
}

/// The destination identity a WAL is bound to (29.4 / audit C-03), stored in the journal header's
/// `dest_id`. Length alone can't tell "the file this log was written for" from "a newer file of the
/// same length" (a later full save, or the game rewriting it); a stale log replayed over the latter
/// rolls the covered chunks back with no prompt.
///
/// Deliberately narrower than `file_id_of`: the inode alone on Unix, not `(dev, ino)`, because this
/// must survive the reboot a crash mid-apply often implies, and an external drive can mount with a
/// different `dev` next time; a false mismatch there refuses a repair the file needs. Windows uses
/// the creation time, which lives in the file's own metadata. Our in-place applies keep both; every
/// rename-over (our full save, an atomic writer) changes both. 0 = no identity on this platform,
/// which the check reads as unbound.
fn wal_dest_id(md: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    { use std::os::unix::fs::MetadataExt; md.ino() }
    #[cfg(windows)]
    { use std::os::windows::fs::MetadataExt; md.creation_time() }
    #[cfg(not(any(unix, windows)))]
    { let _ = md; 0 }
}

/// Make sure no `<dest>.wal` can ever replay again: delete it, or, when the delete fails (on
/// Windows an AV scanner or sync client briefly holding the fresh log is enough), zero its magic so
/// `wal_validate` rejects it and the next load or save cleans it up. `Ok` when either worked or there
/// was no log; `Err` only when a possibly-committed log is still on disk, which the caller must
/// surface (audit C-03: the old `let _ = remove_file` left it there silently).
fn retire_wal(dest: &std::path::Path) -> Result<(), String> {
    let wal = wal_path(dest);
    let unlink = match fs::remove_file(&wal) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => e,
    };
    let neutralised = fs::OpenOptions::new().write(true).open(&wal)
        .and_then(|mut f| { f.write_all(&[0u8; 4])?; f.sync_all() });
    match neutralised {
        Ok(()) => {
            timing_log!("[SAVE] save log neutralised (delete failed: {})  wal={:?}", unlink, wal);
            Ok(())
        }
        Err(e) => Err(format!(
            "VuencEdit couldn't remove its save log {} ({unlink}; clearing it also failed: {e}).",
            wal.display()
        )),
    }
}

/// `fs::rename` that retries transient Windows failures (AV / indexer holding the file; P-6,
/// 29.10) via `eden_format::emod::rename_with_retry_counted`, logging one `[SAVE]` line when it
/// had to retry. Every non-test rename in the app goes through this.
pub(crate) fn rename_logged(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    let (r, retries) = eden_format::emod::rename_with_retry_counted(from, to);
    if retries > 0 {
        timing_log!("[SAVE] rename retried {}× ({}) {:?}", retries, if r.is_ok() { "ok" } else { "gave up" }, to);
    }
    r
}

/// Final step of every stage-then-rename write: rename `tmp` over `dest` (removing `tmp` if that
/// fails, error `"Failed to {what}: …"`), then fsync the parent so the new name is durable. The one
/// place a rename retry (P-6) belongs.
fn publish(tmp: &std::path::Path, dest: impl AsRef<std::path::Path>, what: &str) -> Result<(), String> {
    let dest = dest.as_ref();
    rename_logged(tmp, dest).map_err(|e| {
        let _ = fs::remove_file(tmp);
        format!("Failed to {what}: {e}")
    })?;
    if let Some(parent) = dest.parent() { eden_format::emod::fsync_dir(parent); }
    Ok(())
}

/// The incremental save's tail (27.0b), before its spans: make the file end at `at + bytes.len()`
/// (`set_len` first, so the file is only ever its old length or its final one), then write the
/// trailer at `at`. No fsync — `apply_spans_in_place` does one for both.
fn apply_tail_in_place(f: &mut fs::File, tail: Option<(u64, &[u8])>) -> std::io::Result<()> {
    let Some((at, bytes)) = tail else { return Ok(()) };
    f.set_len(at + bytes.len() as u64)?;
    f.seek(SeekFrom::Start(at))?;
    f.write_all(bytes)
}

/// Write `spans` into an already-existing file at their absolute offsets and fsync it — the
/// incremental save's step 3. `f` must have been opened `write(true)` with no truncate/append (every
/// write is positioned; the length only changes through `apply_tail_in_place`, before this — a
/// world's head layout is fixed, see the module note above). The caller opens it *before* committing the WAL (21.4), so a destination that
/// can't be opened at all never leaves a log behind.
fn apply_spans_in_place(f: &mut fs::File, spans: &[(u64, &[u8])]) -> std::io::Result<()> {
    for (off, payload) in spans {
        f.seek(SeekFrom::Start(*off))?;
        f.write_all(payload)?;
    }
    f.sync_all()
}

/// Roll a committed WAL forward into `dest`, or discard it. Called on the way into `load_world` for
/// every uncompressed path the user opens: if `<dest>.wal` exists, some previous session died
/// between committing the log and finishing (or cleaning up after) the in-place writes it describes.
///
/// Only a log that ends with a commit record is applied — that marker is what distinguishes "every
/// span here is complete and correct" from a log torn by a crash mid-write, and a torn log always
/// predates the first destination byte being touched. Bad magic, a `base_len` that doesn't match the
/// file we're about to open, or a corrupt tail all mean the same thing: throw it away.
///
/// Deliberately best-effort and silent. This runs before the user's file is even staged, and a
/// failure to repair must not stop them opening it — worst case they get the partially-written
/// version, exactly what they'd have got without any of this. The WAL is left in place on a *write*
/// failure specifically so the next open can retry (replay being idempotent makes that safe).
///
/// **Two passes, streamed** (audit P-2). The commit marker that gates the whole repair is a property
/// of the *end* of the log, so nothing can be applied until the log has been read through once —
/// but the collect-then-check form that made that easy held the whole thing in RAM twice over. The
/// WAL is **uncompressed** and `try_incremental_save` only declines past half the world
/// (`lib.rs`'s dirty-set check below), so on a 11.8 GB world that was a ~5.9 GB file plus ~5.9 GB of
/// owned spans — world-sized, on the path that runs precisely when the user's file is half-written.
/// Pass 1 validates with a no-op sink; pass 2 rewinds and pwrites. The second read is sequential and
/// comes straight out of page cache, which is a cheap price for a constant-memory recovery.
fn recover_wal(dest: &std::path::Path) {
    let wal = wal_path(dest);
    if !wal.exists() { return; }
    let Ok(dest_md) = fs::metadata(dest) else {
        // Nothing to repair — the destination was renamed or deleted since the crash, so this log
        // can never apply to anything.
        let _ = fs::remove_file(&wal);
        return;
    };
    // An unreadable log is a transient failure (permissions, a racing reader), not a corrupt one:
    // leave it alone rather than destroying recovery data we couldn't even look at.
    let Ok(file) = fs::File::open(&wal) else { return };
    let mut reader = std::io::BufReader::new(file);

    // ── Pass 1: validate. The sink does nothing, so the only question this pass answers is whether
    // the log is ours, intact, committed, and bound to this very file (29.4: a log left behind for
    // a file that has since been replaced must not roll the newer one back).
    let Some((base_len, summary)) = wal_validate(&mut reader, &dest_md) else {
        drop(reader); // Windows: an open handle blocks the delete
        let _ = fs::remove_file(&wal);
        return;
    };

    // ── Pass 2: apply. Same positioned-write discipline as `apply_spans_in_place` (which stays as
    // it is for `try_incremental_save`, whose spans are a genuine borrow of the mapping): open
    // `write(true)` with no truncate/append, seek per span, and fsync once at the end. A tail
    // record (27.0b) sets the length first, as `apply_tail_in_place` does.
    if reader.rewind().is_err() { return; }
    let Ok(mut f) = fs::OpenOptions::new().write(true).open(dest) else { return };
    timing_log!("[LOAD] recovering interrupted save  spans={}  dest={:?}", summary.spans, dest);
    let applied = journal::replay_each(&mut reader, base_len, |span| {
        if let Some(end) = span.tail_end() { f.set_len(end)?; }
        f.seek(SeekFrom::Start(span.file_off))?;
        f.write_all(span.payload)
    });
    // Anything short of a second clean, committed pass leaves the log on disk for the next open to
    // retry — including the should-be-impossible case of pass 2 disagreeing with pass 1, which
    // would mean something rewrote the log underneath us.
    match applied {
        Ok(s) if s.ended_with_commit && s.spans == summary.spans => {}
        _ => return,
    }
    if f.sync_all().is_ok() {
        drop(reader);
        // Repaired. A log that can't be deleted is neutralised; one that can't even be that is still
        // bound to this file's identity (29.4), so a later replacement of the file refuses it.
        if let Err(e) = retire_wal(dest) { timing_log!("[LOAD] {}", e); }
    }
}

/// Attempt an in-place incremental save of just the dirty chunks (+ the header, if a spawn/rename/sky
/// change touched it). `Ok(true)` means the file at `path` is fully up to date and the caller is
/// done; `Ok(false)` means this save wasn't eligible and the caller must fall back to the full
/// `save_world_inner` — declining is a normal outcome, not a failure, and the destination is
/// guaranteed untouched in that case. `Err` is reserved for a failure *after* the destination was
/// partially written, where the committed WAL (left on disk on purpose) is what repairs it.
///
/// Runs entirely under **one read guard**. That's deliberate: read guards are shared, so rendering,
/// panning and hovering keep working exactly as they do during a full save (audit C1's whole point),
/// while edits — which need the write guard — are excluded for the duration. Since no edit can
/// interleave, the dirty set can't shift underneath the write, and every span is read straight out of
/// the mapping with no intermediate copy (a plan-shaped "snapshot the bytes, drop the guard" variant
/// would allocate up to half the world before writing a byte).
#[cfg(test)]
fn try_incremental_save(state: &AppState, path: &str, backup_compressed: bool) -> Result<bool, String> {
    Ok(try_incremental_save_seq(state, path, backup_compressed)?.is_some())
}

/// A completed incremental save (`try_incremental_save_seq`'s `Some`).
struct IncrementalSaved {
    /// The `dirty.seq` the save captured, which `save_world` hands on to the autosave re-base (18.9).
    seq: u64,
    /// The file is saved, but its committed log is still on disk (`retire_wal` failed): shown to the
    /// user rather than swallowed (29.4 / audit C-03).
    warning: Option<String>,
}

/// `try_incremental_save`, returning what the save captured (`Some`) instead of `true`.
fn try_incremental_save_seq(state: &AppState, path: &str, backup_compressed: bool) -> Result<Option<IncrementalSaved>, String> {
    let dest = std::path::Path::new(path);
    let wal = wal_path(dest);

    let (seq_at_capture, span_count, warning) = {
        let ws = read_ws(state);
        let world = ws.world.as_ref().ok_or("No world loaded")?;

        // ── Eligibility. Every check below is a decline (`Ok(false)`), never an error: the caller's
        // full atomic write is always a correct way to save.
        let Some(di) = ws.disk_image.as_ref() else { return Ok(None) };
        if di.compressed { return Ok(None); }
        if di.path != dest {
            // Tolerate different spellings of the same file (a symlink, a `..`, a case-insensitive
            // volume) — but only when both sides actually resolve. Anything else declines.
            match (fs::canonicalize(&di.path), fs::canonicalize(dest)) {
                (Ok(a), Ok(b)) if a == b => {}
                _ => return Ok(None),
            }
        }
        // The recorded image must still describe both the world in memory and the file on disk. A
        // length or mtime that has moved means something outside this editor wrote to the
        // destination since our last save, and its contents are no longer a base we can patch.
        //
        // 27.0b: the file is `file_image()`, whose length moves with the trailer, so it is no longer
        // `bytes.len()`. With no trailer owed it must be exactly the image's length; with one owed
        // the file still holds the older tail, so it only has to hold the whole head.
        // E: `.eden`-only in-place writer; no contiguous image means the caller's full-write path.
        let Some(image) = world.file_image() else { return Ok(None) };
        let trailer_dirty = ws.dirty[Horizon::Disk].trailer;
        if di.len < world.trailer_start || (!trailer_dirty && di.len != image.len()) { return Ok(None); }
        let Ok(md) = fs::metadata(dest) else { return Ok(None) };
        if md.len() != di.len || md.modified().ok() != Some(di.mtime) { return Ok(None); }
        // Len + mtime alone miss a replacement that keeps both (exFAT/FAT timestamp granularity, SMB,
        // tools that preserve mtimes): patching our bands onto it would build a hybrid world (audit
        // C-04). The recorded `file_id` is what tells such a file apart; our own in-place writes
        // never change it, so this costs nothing on the happy path.
        if di.identity().check() != BaseStatus::Ok { return Ok(None); }
        // A tail over the journal's cap (an opaque one is never owed, so this is belt and braces)
        // takes the full write.
        if trailer_dirty && image.tail.len() > journal::MAX_TAIL_LEN { return Ok(None); }

        let dirty = &ws.dirty[Horizon::Disk].chunks;
        let header_dirty = ws.dirty[Horizon::Disk].header;
        // Nothing tracked as dirty. The file *should* already be byte-identical, but taking the full
        // write here is the cheap insurance against the one bug class this whole feature can't
        // self-detect: a missed `mark_chunks` hook site would otherwise turn ⌘S into a silent no-op.
        if dirty.is_empty() && !header_dirty && !trailer_dirty { return Ok(None); }
        // Past roughly half the world, patching stops paying for itself against a single sequential
        // rewrite — and a ⌘A-scale fill lands here by design (see the plan's manual check 6).
        if dirty_bytes(world, dirty) >= world.bytes.len() as u64 / 2 {
            return Ok(None);
        }
        if header_dirty && world.bytes.len() < 192 { return Ok(None); }

        // One span per run of dirty bands (18.13), not per chunk; `dirty_spans` clamps to each
        // chunk's real end.
        let band_spans = dirty_spans(world, dirty);
        let mut spans: Vec<(u64, &[u8])> = Vec::with_capacity(band_spans.len() + 1);
        let mut coords: Vec<(i32, i32)> = Vec::with_capacity(band_spans.len() + 1);
        if header_dirty {
            spans.push((0, &world.bytes[0..192]));
            coords.push(journal::HEADER_SPAN);
        }
        for (off, cx, cy, bytes) in band_spans {
            spans.push((off, bytes));
            coords.push((cx, cy));
        }

        // ── Step 1: `.bak`/`.bak.zip`, before anything is written. It matters more here than for a
        // full save: an in-place write mutates the user's file with no rename to fall back on. On
        // APFS the plain-copy form is a zero-byte clone, and writing into the destination afterwards
        // splits the shared blocks rather than following them, so the backup keeps the pre-save
        // contents either way.
        if make_backup_if_absent(dest, backup_compressed).is_err() {
            // Let the full-save path re-attempt it and own the error message.
            return Ok(None);
        }

        // ── Step 2a (21.4 / audit L3): open the destination for writing *before* the log exists. A
        // read-only file, a Windows sharing violation (the game, OneDrive) or a permissions error
        // fails here, with nothing written and no WAL — so it declines and the full atomic path
        // owns the error message. Opening it after the commit used to leave a log that replayed on
        // the next open (possibly over edits the user had since discarded) and claimed "partway".
        let Ok(mut dest_file) = fs::OpenOptions::new().write(true).open(dest) else {
            return Ok(None);
        };

        // ── Step 2b: the redo log, committed and fsynced before the destination is touched at all.
        // The tail record goes first (27.0b), and is applied first: `set_len` to the final length,
        // then the payload, then the spans — so a crash mid-apply leaves the file at either its
        // old length or its final one, which is exactly what `wal_validate` accepts.
        let tail: Option<(u64, &[u8])> = trailer_dirty.then(|| (world.trailer_start, &*image.tail));
        let wal_written = (|| -> Result<(), String> {
            let file = fs::File::create(&wal).map_err(|e| format!("Failed to create save log: {e}"))?;
            // `base_len` is the destination's length *before* this save (`di.len`, just checked
            // against the file), not `bytes.len()` — they differ once a save has moved the tail.
            // 29.4: bound to the file it patches (`md`, checked against `di` above), so a log that
            // outlives this save can never replay over a file that has since replaced it.
            let mut header = journal::JournalHeader::new(false, di.len, random_base_id())
                .with_dest_id(wal_dest_id(&md));
            if tail.is_some() { header = header.with_tail(); }
            let mut w = journal::JournalWriter::create_with(file, header)
                .map_err(|e| format!("Failed to write save log header: {e}"))?;
            if let Some((off, payload)) = tail {
                w.append_tail(off, payload).map_err(|e| format!("Failed to write save log: {e}"))?;
            }
            for (i, (off, payload)) in spans.iter().enumerate() {
                let (cx, cy) = coords[i];
                w.append_span(*off, cx, cy, payload).map_err(|e| format!("Failed to write save log: {e}"))?;
            }
            w.append_commit().map_err(|e| format!("Failed to commit save log: {e}"))?;
            w.flush().map_err(|e| format!("Failed to flush save log: {e}"))?;
            w.get_mut().sync_all().map_err(|e| format!("Failed to fsync save log: {e}"))
        })();
        if wal_written.is_err() {
            // The destination is still untouched, so the safest response is to leave it that way and
            // let the caller write the whole world atomically. (A commit record may have reached the
            // disk before the flush failed; the full save retires the log again before publishing.)
            let _ = retire_wal(dest);
            return Ok(None);
        }
        if let Some(parent) = dest.parent() { eden_format::emod::fsync_dir(parent); }

        // ── Step 3: apply in place. From here the destination is mid-mutation, which is exactly what
        // the committed log above covers — so a failure keeps the log (the next `load_world` rolls it
        // forward) and reports rather than pretending the save didn't happen.
        if let Err(e) = apply_tail_in_place(&mut dest_file, tail).and_then(|()| apply_spans_in_place(&mut dest_file, &spans)) {
            return Err(format!(
                "Save failed partway through writing {} changed regions. The file's change log was kept \
                 and will be applied automatically the next time it's opened. Underlying error: {e}",
                spans.len() + tail.is_some() as usize
            ));
        }
        drop(dest_file); // closed before the stat in `record_full_write` (Windows reports mtime on close)
        // ── Step 4: the log has served its purpose. The save itself is complete, so a log that
        // won't go away is a warning, not a failure (29.4 / audit C-03): it stays bound to this
        // file, but a same-length in-place rewrite by another program would still replay it.
        let warning = retire_wal(dest).err().map(|e| {
            timing_log!("[SAVE] {}", e);
            format!("Saved. {e} Delete it by hand before opening the world in Eden.")
        });

        (ws.dirty.seq, spans.len() + tail.is_some() as usize, warning)
    };
    // read guard dropped here.

    record_full_write(state, dest, false, seq_at_capture)?;
    timing_log!("[SAVE] incremental  spans={}  dest={:?}", span_count, dest);
    Ok(Some(IncrementalSaved { seq: seq_at_capture, warning }))
}

/// Record that `dest` now holds exactly the world that was in memory at the moment `seq_at_capture`
/// was read, and clear the dirty state that write discharged. Shared by both save paths — a full
/// atomic write establishes a known-good disk image just as much as an incremental one does, which
/// is what makes "Save As to a new file, then ⌘S" take the fast path on the second save.
///
/// The `seq` comparison is the safety valve. Both callers read their state under a read guard and
/// released it before reaching here (a `std::sync::RwLock` can be neither upgraded nor re-entered),
/// so an edit — or a whole world load/close — can land in the gap. If the counter moved, nothing is
/// cleared and no image is recorded: the dirty sets stay over-approximate and the next save either
/// re-writes a handful of already-correct chunks or falls back to a full write on the now-stale
/// mtime. Both are free; clearing a chunk that wasn't written would lose it silently.
fn record_full_write(
    state: &AppState,
    dest: &std::path::Path,
    compressed: bool,
    seq_at_capture: u64,
) -> Result<(), String> {
    let md = fs::metadata(dest).map_err(|e| format!("Failed to stat saved file: {e}"))?;
    let adopted = {
        let mut ws = write_ws(state);
        if ws.dirty.seq != seq_at_capture { return Ok(()); }
        ws.dirty[Horizon::Disk].discharge();
        ws.disk_image = Some(DiskImage::from_metadata(dest, &md, compressed));
        take_adopted_for(&mut ws, dest)
    };
    rename_adopted(&adopted);
    Ok(())
}

/// After a seq-clean save to `dest` that wrote the trailer, end a pending adoption and return the
/// sidecars `rename_adopted` may retire (29.5 / audit C-06):
///
/// - **Retire** only when `dest` is a `.eden` whose own sidecar names (`signs::sidecar_paths`) are
///   the adopted files: the game reads those sidecars for exactly that file, and it now holds the
///   records. That's the usual ⌘S on the `.eden` they came from (and a Save As onto it).
/// - **Read-only** for any other source: a `w.emod` or `w.eden.zip` beside the game's `w.eden`
///   shares its stem (`stem_of`), so it shows those sidecars' records, but its save — which wrote
///   them into *itself* — ends the adoption without renaming. The game's `w.eden` still relies on them.
/// - Anything else (a Save As elsewhere) leaves the adoption pending: the source still lacks them.
pub(crate) fn take_adopted_for(ws: &mut WorldState, dest: &std::path::Path) -> Vec<std::path::PathBuf> {
    // A-5: recovery lost the adoption list. A save to a `.eden` retires its own sidecars for each
    // kind the trailer holds (they're redundant: a reload ignores them while the kind has records),
    // so deleting every record later can't bring them back. A kind with none is left alone.
    if ws.recovered_adoption_unknown && !ws.dirty.trailer_adopt_pending && ws.adopted.is_none() {
        let own = signs::sidecar_paths(dest);
        if sidecars_belong_to(dest, &own) {
            ws.recovered_adoption_unknown = false;
            let Some(w) = ws.world.as_ref() else { return Vec::new() };
            let held = [w.trailer.signs().len(), w.trailer.cmds().len()];
            return own.into_iter().zip(held).filter(|(f, n)| *n > 0 && f.exists()).map(|(f, _)| f).collect();
        }
    }
    if !ws.dirty.trailer_adopt_pending { return Vec::new(); }
    let Some(a) = ws.adopted.as_ref() else { return Vec::new() };
    let retire = sidecars_belong_to(dest, &a.files);
    if !retire && !emod::same_file(&a.world_path, dest) { return Vec::new(); }
    ws.dirty.trailer_adopt_pending = false;
    let files = ws.adopted.take().map(|a| a.files).unwrap_or_default();
    if retire { files } else {
        timing_log!("[SAVE] sidecars written into {:?}; left in place (they belong to a .eden)", dest);
        Vec::new()
    }
}

/// `dest` is a `.eden` (not `.emod`, zip or gz) and every one of `files` is one of its own sidecars.
fn sidecars_belong_to(dest: &std::path::Path, files: &[std::path::PathBuf]) -> bool {
    // An Emod world folder's sidecars belong to that world alone (no game `.eden` shares them).
    let is_eden = signs::folder_world_id(dest).is_some()
        || dest.file_name().is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().ends_with(".eden"));
    let own = signs::sidecar_paths(dest);
    is_eden && !files.is_empty() && files.iter().all(|f| own.iter().any(|o| emod::same_file(o, f)))
}

/// Rename each adopted sidecar `<name>.adopted` (Emod's `trailerSaved`), so deleting every sign
/// later can't bring the sidecar's back on reload. Never replaces an existing `.adopted` from an
/// earlier adoption (C-06): the next free `<name>.<n>.adopted` is used instead. Best-effort: a
/// failed rename is logged, never an error — the save itself succeeded. Call with no world guard held.
pub(crate) fn rename_adopted(files: &[std::path::PathBuf]) {
    for f in files {
        let Some(to) = free_adopted_name(f) else {
            eprintln!("[SAVE] couldn't find a free .adopted name for {f:?}; left in place");
            continue;
        };
        match rename_logged(f, &to) {
            Ok(()) => timing_log!("[SAVE] sidecar {:?} written into the world; renamed {:?}", f, to),
            Err(e) => eprintln!("[SAVE] couldn't rename adopted sidecar {f:?}: {e}"),
        }
    }
}

/// `<f>.adopted`, else `<f>.2.adopted`, `<f>.3.adopted`, … — the first that doesn't exist.
/// (`symlink_metadata`, so a dangling link counts as taken.)
fn free_adopted_name(f: &std::path::Path) -> Option<std::path::PathBuf> {
    (1..1000u32).map(|n| {
        let mut to = f.as_os_str().to_owned();
        if n > 1 { to.push(format!(".{n}")); }
        to.push(".adopted");
        std::path::PathBuf::from(to)
    }).find(|p| fs::symlink_metadata(p).is_err())
}

// ── Undo / Redo helpers ────────────────────────────────────────────────────────

/// Default ceiling (bytes) held across all undo entries — the "Balanced" memory-budget preset.
/// Oldest entries are evicted when exceeded. Always keeps the most recent entry even if it alone
/// exceeds the budget, so undo still functions after very large operations (e.g. fill on a
/// 256-layer world). User-configurable per session via `set_undo_budget`; see `WorldState::undo_budget`.
const DEFAULT_UNDO_BYTE_BUDGET: usize = 96 * 1024 * 1024; // 96 MB
/// Server-side clamp for `set_undo_budget`.
const MIN_UNDO_BYTE_BUDGET: usize = 16 * 1024 * 1024; // 16 MB
const MAX_UNDO_BYTE_BUDGET: usize = 512 * 1024 * 1024; // 512 MB

/// Returns all chunk (cx, cy) coords whose x/y footprint overlaps the given pixel-space
/// rectangle. z_min/z_max are irrelevant here — Eden chunks span all z layers.
fn affected_chunk_coords(world: &LoadedWorld, x1: i32, y1: i32, x2: i32, y2: i32) -> Vec<(i32, i32)> {
    // Clamp to the world's pixel bounds so an out-of-range coordinate (e.g. a frontend bug passing
    // a huge value) can't make the cx/cy loops below iterate billions of empty chunk slots.
    let ww = (world.w_chunks * 16) as i32;
    let wh = (world.h_chunks * 16) as i32;
    let x1 = x1.clamp(0, ww - 1); let x2 = x2.clamp(0, ww - 1);
    let y1 = y1.clamp(0, wh - 1); let y2 = y2.clamp(0, wh - 1);
    if x1 > x2 || y1 > y2 { return vec![]; }
    let cx_lo = x1 / 16 + world.min_x;
    let cx_hi = x2 / 16 + world.min_x;
    let cy_lo = y1 / 16 + world.min_y;
    let cy_hi = y2 / 16 + world.min_y;
    let mut out = Vec::new();
    for cx in cx_lo..=cx_hi {
        for cy in cy_lo..=cy_hi {
            if world.chunk_map.contains_key(&(cx, cy)) {
                out.push((cx, cy));
            }
        }
    }
    out
}

/// **Test-only oracle** (ROADMAP-EDIT 18.12): the pre-CoW undo snapshot. Copies each listed chunk
/// (or, with `z_range`, just the bands `z_min..=z_max` overlap) *before* an edit, for `diff_chunk`
/// to compare against the post-edit bytes. Production captures its pre-image lazily through
/// `EditView` instead; `with_edit_inner_oracle` and the delta/compression tests still build deltas
/// this way, which is what the differential tests compare the CoW path against.
#[cfg(test)]
fn snapshot_chunks_full(
    world: &LoadedWorld,
    coords: &[(i32, i32)],
    z_range: Option<(i32, i32)>,
) -> Vec<(i32, i32, u32, Vec<u8>)> {
    coords.iter().filter_map(|&(cx, cy)| {
        let (addr, start, end) = preimage_span(world, cx, cy, z_range)?;
        let data = world.bytes[start..end].to_vec();
        Some((cx, cy, (start - addr) as u32, data))
    }).collect()
}

/// The absolute byte window `snapshot_chunks_full` captures for one chunk: `(chunk addr, start,
/// end)` — bounded by the chunk's *real* span (`chunk_range`), never `chunk_size`.
#[cfg(test)]
fn preimage_span(
    world: &LoadedWorld,
    cx: i32, cy: i32,
    z_range: Option<(i32, i32)>,
) -> Option<(usize, usize, usize)> {
    let (addr, cend) = world.chunk_range(cx, cy)?;
    let (start, end) = match z_range {
        Some((z_min, z_max)) => {
            let last_band = world.num_bands.saturating_sub(1);
            let band_lo = (z_min.max(0) as usize / 16).min(last_band);
            let band_hi = (z_max.max(0) as usize / 16).min(last_band);
            let s = (addr + band_lo * 8192).min(cend);
            let e = (addr + (band_hi + 1) * 8192).min(cend);
            (s, e)
        }
        None => (addr, cend),
    };
    if end <= start { return None; }
    Some((addr, start, end))
}

/// Multiple of `undo_budget` an edit's copy-on-write pre-image may reach before the edit is rolled
/// back and refused (audit RAM-1; rows 18.2 → 18.12). Since 18.12 this counts the bands the edit
/// actually **changed**, not its rect. The pre-image is transient and uncompressed while the stored
/// entry is usually far smaller, so this is deliberately looser than the budget itself — but an
/// edit whose pre-image alone is this large would have its (equally huge) undo entry dropped by
/// `finish_edit` anyway, and the allocation can abort the process on a low-memory machine.
const PREIMAGE_GUARD_FACTOR: usize = 4;

/// The refusal an edit gets when its pre-image passes `limit` (`EditView::tripped`).
fn preimage_trip_message(limit: usize) -> String {
    format!(
        "This edit changes more than {:.0} MB of world data, over the undo limit. Select a smaller region.",
        limit as f64 / (1024.0 * 1024.0)
    )
}

/// Compares `pre` (bytes captured before an edit, starting at chunk-relative offset `start_off`)
/// against the chunk's current bytes and builds a `ChunkSnapshot` describing only what changed.
/// Returns `None` if the edit left this span byte-for-byte unchanged. Test-only since 18.12 (the
/// oracle half of `snapshot_chunks_full`); production diffs captured bands in `band_delta`.
#[cfg(test)]
fn diff_chunk(world: &LoadedWorld, cx: i32, cy: i32, start_off: u32, pre: &[u8]) -> Option<ChunkSnapshot> {
    let (addr, cend) = world.chunk_range(cx, cy)?;
    let start = addr + start_off as usize;
    if start >= cend { return None; }
    let end = (start + pre.len()).min(cend);
    if end <= start { return None; }
    let delta = diff_span(start_off, &pre[..end - start], &world.bytes[start..end])?;
    Some(ChunkSnapshot { cx, cy, delta })
}

/// The byte-comparison half of `diff_chunk`, over two equal-length spans that both start at
/// chunk-relative offset `start_off`. Falls back to `Full` when the sparse encoding (5 bytes per
/// changed byte) wouldn't be smaller than keeping the whole span — the same rule `band_delta` uses.
#[cfg(test)]
fn diff_span(start_off: u32, pre: &[u8], post: &[u8]) -> Option<ChunkDelta> {
    debug_assert_eq!(pre.len(), post.len());
    if post == pre { return None; }
    let mut sparse: Vec<(u32, u8)> = Vec::new();
    let mut i = 0usize;
    while i + 8 <= pre.len() {
        if pre[i..i + 8] != post[i..i + 8] {
            for j in i..i + 8 {
                if pre[j] != post[j] { sparse.push((start_off + j as u32, pre[j])); }
            }
        }
        i += 8;
    }
    while i < pre.len() {
        if pre[i] != post[i] { sparse.push((start_off + i as u32, pre[i])); }
        i += 1;
    }
    if sparse.is_empty() { return None; }
    Some(if sparse.len() * 5 < pre.len() {
        sparse.shrink_to_fit();
        ChunkDelta::Sparse(sparse)
    } else {
        ChunkDelta::Full(start_off, pre.to_vec())
    })
}

#[cfg(test)]
thread_local! {
    /// 29.9b test seam: `Some(n)` makes the next `restore_and_invert` panic after restoring `n`
    /// chunks (a genuine half-applied undo). Thread-local, so parallel tests don't see it.
    static RESTORE_PANIC_AFTER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Applies each snapshot's delta to `world` (restoring the "before" state it captured) and
/// returns the inverse — a fresh set of snapshots that would restore the state `world` was in
/// just before this call. Used by both undo (apply old state, capture new-as-inverse for redo)
/// and redo (apply new state, capture old-as-inverse for undo). For `Sparse` deltas this reads
/// the current byte at each offset before overwriting it — O(changed bytes), no full-chunk diff
/// needed since we already know exactly which offsets are in play.
fn restore_and_invert(world: &mut LoadedWorld, entry: &UndoEntry) -> Vec<ChunkSnapshot> {
    entry.chunks.iter().filter_map(|snap| {
        #[cfg(test)]
        RESTORE_PANIC_AFTER.with(|c| match c.get() {
            Some(0) => { c.set(None); panic!("injected restore panic"); }
            Some(n) => c.set(Some(n - 1)),
            None => {}
        });
        let (addr, cend) = world.chunk_range(snap.cx, snap.cy)?;
        match &snap.delta {
            ChunkDelta::Sparse(_) | ChunkDelta::SparseZ(..) => {
                let pairs = snap.delta.sparse_pairs()?;
                let mut inverse = Vec::with_capacity(pairs.len());
                for &(off, orig) in pairs.iter() {
                    let idx = addr + off as usize;
                    if idx >= cend { continue; }
                    inverse.push((off, world.bytes[idx]));
                    world.bytes[idx] = orig;
                }
                Some(ChunkSnapshot { cx: snap.cx, cy: snap.cy, delta: ChunkDelta::Sparse(inverse) })
            }
            // `Full` and `FullZ` restore identically — `full_bytes` inflates the latter into
            // `scratch`, one chunk at a time, so a stack full of compressed deltas never has more
            // than a single chunk's worth of them expanded at once. The inverse is returned raw;
            // `UndoEntry::new` re-deflates it on the way onto the opposite stack.
            dense => {
                let mut scratch: Vec<u8> = Vec::new();
                let (start_off, data) = dense.full_bytes(&mut scratch)?;
                let start = addr + start_off as usize;
                if start >= cend { return None; }
                let end = (start + data.len()).min(cend);
                if end <= start { return None; }
                let data = &data[..end - start];
                let cur = world.bytes[start..end].to_vec();
                world.bytes[start..end].copy_from_slice(data);
                Some(ChunkSnapshot { cx: snap.cx, cy: snap.cy, delta: ChunkDelta::Full(start_off, cur) })
            }
        }
    }).collect()
}

/// Does an entry with group `entry` sit in a different logical undo unit from the adjacent entry
/// whose group is `neighbour` (`None` = there is no adjacent entry, i.e. the stack end)? This is
/// `count_undo_groups`'s collapsing rule expressed for a single boundary: only two contiguous
/// entries carrying the *same* `Some(g)` share a unit.
///
/// It is deliberately symmetric, so one predicate serves both ends of the deque: pushing/popping at
/// the back adds/removes a unit exactly when this is true against the new back, and `trim_stack`
/// evicting at the front removes one exactly when it is true against the new front.
fn starts_new_group(entry: Option<u64>, neighbour: Option<Option<u64>>) -> bool {
    !matches!((entry, neighbour), (Some(g), Some(Some(ng))) if g == ng)
}

/// Evict oldest entries until `running` is back under `budget`, always keeping at least one entry
/// (dropping the floor would make a single large edit non-undoable). Extracted from `push_undo` so
/// `set_undo_budget` can re-trim an already-populated stack when the user lowers the budget.
///
/// `groups` is the stack's cached logical-unit count (`WorldState::undo_groups`/`redo_groups`) —
/// evicting from the **front** only drops a unit when the evicted entry didn't already share one
/// with the entry that becomes the new front.
fn trim_stack(stack: &mut VecDeque<UndoEntry>, running: &mut usize, groups: &mut usize, budget: usize) {
    while *running > budget && stack.len() > 1 {
        if let Some(evicted) = stack.pop_front() {
            *running -= evicted.bytes;
            if starts_new_group(evicted.group, stack.front().map(|e| e.group)) {
                *groups -= 1;
            }
        }
    }
}

/// Push an entry onto an undo/redo stack, evicting oldest entries to keep it under `budget`. Used
/// for both `undo_stack` and `redo_stack` so neither can grow unbounded. `running` is the stack's
/// cached total (`WorldState::undo_bytes`/`redo_bytes`) and `groups` its cached logical-unit count
/// (`undo_groups`/`redo_groups`) — both updated incrementally here instead of re-walking the stack
/// on every push, which used to make bookkeeping for an n-stamp sculpt stroke O(n²) (audit M2 for
/// the bytes; 3D-pipeline audit Finding 14 for the group count).
///
/// ⚠️ One large edit's snapshot can still park arbitrarily far above `budget`: `trim_stack` keeps
/// a `len() > 1` floor, so a single ⌘A-fill entry that alone exceeds the budget is never evicted.
fn push_undo(stack: &mut VecDeque<UndoEntry>, running: &mut usize, groups: &mut usize, entry: UndoEntry, budget: usize) {
    if starts_new_group(entry.group, stack.back().map(|e| e.group)) {
        *groups += 1;
    }
    *running += entry.bytes;
    stack.push_back(entry);
    trim_stack(stack, running, groups, budget);
    if stack.len() == 1 && *running > budget {
        timing_log!("[UNDO] single entry ({} bytes) alone exceeds the {} byte budget; kept anyway", running, budget);
    }
}

/// Pops the most recent entry off an undo/redo stack, keeping `running`/`groups` (the stack's
/// cached byte total and logical-unit count) in sync. Counterpart to `push_undo` — every direct
/// `pop_back` on `undo_stack`/`redo_stack` must go through this so the caches never drift.
fn pop_undo(stack: &mut VecDeque<UndoEntry>, running: &mut usize, groups: &mut usize) -> Option<UndoEntry> {
    let entry = stack.pop_back()?;
    *running -= entry.bytes;
    if starts_new_group(entry.group, stack.back().map(|e| e.group)) {
        *groups -= 1;
    }
    Some(entry)
}

// ── EditResult — returned by every command that mutates world state ─────────────

struct EditResult {
    /// Pixel patch for only the changed region — replaces the old full WorldData
    /// returned on every edit. Applying this via putImageData is ~60× cheaper for
    /// large worlds than re-sending and re-parsing the entire pixel map.
    ///
    /// Rendered at `WorldState::view_lod`, and **empty** when `invalidate` is set (audit C2/M3).
    patch: PixelPatch,
    /// `true` = `patch` carries the changed rect but no pixels; the frontend must re-fetch that
    /// world region (`MapCanvas.refetchRegion`, the same path z-slice mode has always used) rather
    /// than blit it. Set when the patch would have exceeded `MAX_EDIT_PATCH_PIXELS` — see
    /// `edit_patch`. The rect is `patch.x/y` plus `patch.width/height × patch.lod` blocks.
    invalidate: bool,
    undo_depth: usize,
    redo_depth: usize,
    /// 53.5: the `operation` of the entry Undo would reverse / Redo would replay ("" when the stack is
    /// empty), so the menus can say "Undo Paste". Read-only: filled from the stacks, never stored.
    undo_top: String,
    redo_top: String,
    /// Human-readable label for the operation just performed (e.g. "Delete 40×40×12"),
    /// shown as a toast by the frontend. Empty string for undo/redo of no-op edits.
    operation: String,
    /// See `EditResultHeader::undo_dropped`. Only ever `true` for a fresh edit, never for
    /// undo/redo (those consume an entry that was already within budget when it was pushed).
    undo_dropped: bool,
    /// See `EditResultHeader::warnings`. Empty for undo/redo.
    warnings: Vec<String>,
    /// See `EditResultHeader::records`.
    records: RecordChange,
    /// See `EditResultHeader::changed_cells`.
    changed_cells: u64,
    /// See `EditResultHeader::world_epoch`.
    world_epoch: u64,
}

#[derive(Serialize)]
struct EditResultHeader {
    patch: PixelPatchHeader,
    invalidate: bool,
    undo_depth: usize,
    redo_depth: usize,
    undo_top: String,
    redo_top: String,
    operation: String,
    /// `true` = this edit's undo delta exceeded the whole undo budget and was dropped, taking the
    /// rest of the history with it (audit C1 step 3). The frontend warns; nothing is undoable.
    undo_dropped: bool,
    /// Non-fatal advisory toasts — currently just `risky_block_warnings` (dense doors/flowers in one
    /// footprint, a block family suspected of a fixed client-side capacity). The edit already applied;
    /// this doesn't block or undo anything, it just tells the user before they repeat the paste.
    warnings: Vec<String>,
    /// The records after this edit (27.8a-1): refetch `get_records` when `seq` moved; toast the
    /// air rule's `dropped_*` counts (always 0 for undo/redo).
    records: RecordChange,
    /// 22.3: cells whose block or paint byte this edit changed (`count_changed_cells`). A fresh edit
    /// with 0 here *and* no record change (`records.seq` unmoved) was a no-op — Delete over air,
    /// a fill with the block already there — and pushed no undo entry and marked nothing dirty, so
    /// the frontend must not count it as an unsaved edit. For undo/redo it is summed over the
    /// group's entries (a cell restored twice counts twice); those always changed something.
    changed_cells: u64,
    /// 45.1: the `WorldState::world_epoch` this edit committed on (or undo/redo ran on), so the
    /// frontend can drop a reply that belongs to a world it has since replaced (45.3).
    world_epoch: u64,
}

/// The label of the entry at the top of an undo/redo stack ("" when empty) — 53.5's "Undo Paste".
fn top_operation(stack: &VecDeque<UndoEntry>) -> String {
    stack.back().map(|e| e.operation.clone()).unwrap_or_default()
}

impl tauri::ipc::IpcResponse for EditResult {
    fn body(self) -> tauri::Result<tauri::ipc::InvokeResponseBody> {
        let header = EditResultHeader {
            patch: self.patch.header(),
            invalidate: self.invalidate,
            undo_depth: self.undo_depth,
            redo_depth: self.redo_depth,
            undo_top: self.undo_top,
            redo_top: self.redo_top,
            operation: self.operation,
            undo_dropped: self.undo_dropped,
            warnings: self.warnings,
            records: self.records,
            changed_cells: self.changed_cells,
            world_epoch: self.world_epoch,
        };
        ipc_envelope_one(&header, self.patch.pixels)
    }
}

// ── Editing commands ───────────────────────────────────────────────────────────
//
// Pattern for every editing command:
//  1. Validate inputs / pre-read anything needed from a shared `&World` borrow.
//  2. Call `with_edit()`, which owns take → run edit closure (capturing a copy-on-write
//     pre-image) → render patch → reinstall → push undo / clear redo → return EditResult.
//  3. The edit closure writes through `&mut EditView` (reads via `Deref` to `LoadedWorld`,
//     writes only via `VoxelViewMut`) and returns `Result<(), String>`.
//
// `with_edit()` is the single place that owns the take/reinstall sequence, so no call
// site can accidentally skip the reinstall on an early return (previously an audited
// invariant across 13 hand-written sites; see git history pre-2026-07 M2 for the old
// pattern). `undo_edit`/`redo_edit` don't go through it — they restore from their own
// stack rather than snapshotting a fresh edit — but have no fallible op between their
// take/reinstall either.
//
// Panics (29.9b): every take/reinstall window (`with_edit_inner`, undo/redo, `sculpt_split`'s
// commit) runs under `catch_unwind`, so a panic becomes an `Err` and never leaves `ws.world = None`.
// `with_edit_inner` rolls the capture back exactly, *before* reinstalling. Undo/redo/sculpt
// commit have no pre-image, so they keep the world as is and go through `keep_world_after_panic`
// (dirty-mark, clear both stacks).

/// Runs an edit against the currently loaded world, owning the take/capture/reinstall sequence.
/// `patch_rect` bounds the pixels returned to the frontend (some ops widen it past the selection,
/// e.g. tree canopies spilling ±3). The undo pre-image needs no bound: `EditView` captures exactly
/// the bands the edit writes (18.12). If `edit` returns `Err`, its writes are rolled back exactly
/// and the world is reinstalled before the error propagates — callers can bail mid-edit freely.
fn with_edit<F>(
    ws: &mut WorldState,
    operation: &str,
    patch_rect: (i32, i32, i32, i32),
    edit: F,
) -> Result<EditResult, String>
where
    F: FnOnce(&mut EditView) -> Result<(), String>,
{
    with_edit_inner(ws, operation, patch_rect, None, None, edit)
}

/// A capture ceiling and the refusal it gives, for [`with_edit_limited`].
pub(crate) struct EditLimit<'a> {
    pub(crate) bytes: usize,
    pub(crate) refusal: &'a str,
}

/// `with_edit` with a tighter pre-image ceiling than `PREIMAGE_GUARD_FACTOR × undo_budget`, and its
/// own refusal when it trips (40.3). For an edit that must stay undoable: Reset Land runs at
/// `undo_budget / 2`, so a reset that passes can't reach `finish_edit`'s "entry exceeds the
/// budget, drop history" path (a `Sparse` delta costs at most 1.6× the bands it covers).
pub(crate) fn with_edit_limited<F>(
    ws: &mut WorldState,
    operation: &str,
    patch_rect: (i32, i32, i32, i32),
    limit: EditLimit<'_>,
    edit: F,
) -> Result<EditResult, String>
where
    F: FnOnce(&mut EditView) -> Result<(), String>,
{
    with_edit_inner(ws, operation, patch_rect, None, Some(limit), edit)
}

/// Group-tagged sibling of `with_edit`: identical, but stamps the resulting `UndoEntry` with
/// `group` so a run of these (one sculpt stroke = many timer stamps, or one 3D build sweep = many
/// per-stamp paints) coalesces on undo/redo. Both funnel into `with_edit_inner` so there is one
/// owner of the take/reinstall sequence.
fn with_edit_grouped<F>(
    ws: &mut WorldState,
    operation: &str,
    patch_rect: (i32, i32, i32, i32),
    group: Option<u64>,
    edit: F,
) -> Result<EditResult, String>
where
    F: FnOnce(&mut EditView) -> Result<(), String>,
{
    with_edit_inner(ws, operation, patch_rect, group, None, edit)
}

fn with_edit_inner<F>(
    ws: &mut WorldState,
    operation: &str,
    patch_rect: (i32, i32, i32, i32),
    group: Option<u64>,
    limit: Option<EditLimit<'_>>,
    edit: F,
) -> Result<EditResult, String>
where
    F: FnOnce(&mut EditView) -> Result<(), String>,
{
    // Invalidate the live-sculpt float workspace whenever this edit isn't the stroke that owns it
    // (a different group, or `None` = any non-sculpt command). This is the single choke point every
    // one of the 11 editing commands funnels through, so foreign edits can't leave `fheight` stale.
    if ws.sculpt_session.as_ref().map(|s| s.group_id) != group {
        ws.sculpt_session = None;
    }

    let style = ws.map_style();
    let view_lod = ws.view_lod;
    let (limit, refusal) = match limit {
        Some(l) => (l.bytes, Some(l.refusal)),
        None => (ws.undo_budget.saturating_mul(PREIMAGE_GUARD_FACTOR), None),
    };
    let mut world = ws.world.take().ok_or("No world loaded")?;

    // 29.9b: a panic in the closure must not leave `ws.world = None` (the release profile unwinds,
    // and `write_ws` ignores poison, so every later command would see "No world loaded" and Save
    // would be impossible). `catch_unwind` turns the panic into an `Err` below. The capture survives
    // it intact, because `EditView::band_bytes_mut` stores a band's pre-image *before* it hands out
    // the writable slice. So the pre-image covers every byte the closure could have written.
    let mut view = EditView::new(&mut world, limit);
    let result = panic::catch_unwind(AssertUnwindSafe(|| edit(&mut view)))
        .unwrap_or_else(|p| Err(panic_edit_message(operation, &*p)));
    let cap = view.into_capture();
    mem::PEAKS.edit_preimage.record(cap.captured as u64);

    // A failed, panicked or over-limit edit is rolled back **exactly** (the trailer restored to its
    // pre-edit snapshot first, 27.8a-1, then every captured band written back), so it leaves no
    // partial writes behind. Before 18.12 an `Err` after the first write left
    // them in the world with no undo entry, no dirty mark and stale scan ceilings. Ordering (29.9b):
    // the rollback happens *before* the world goes back into `ws`, so no later delta is ever diffed
    // against half-written bytes. Undo/redo stacks are untouched: nothing was pushed or cleared yet.
    if result.is_err() || cap.tripped {
        let chunks = cap.roll_back(&mut world);
        world.invalidate_derived(&chunks);
        ws.world = Some(world);
        arena_safe_point(ws); // the rollback re-pinned what it restored (37.N3)
        return Err(match result {
            Err(e) => e,
            Ok(()) => refusal.map_or_else(|| preimage_trip_message(limit), str::to_string),
        });
    }

    // The bytes have changed, so every scan ceiling over a captured chunk is now suspect (and the
    // view raised some mid-edit) — clear them *here*, before `edit_patch` renders from the post-edit
    // world (see `invalidate_derived`). A captured chunk is a superset of a changed one.
    let mut captured_chunks: Vec<(i32, i32)> = cap.pre.keys().copied().collect();
    captured_chunks.sort_unstable();
    world.invalidate_derived(&captured_chunks);

    // Render + diff run with the world still taken, so they get the same guard. A panic here means
    // the edit itself succeeded but couldn't be recorded. Without an undo delta, keeping it would
    // leave bytes the history doesn't know about, so it is rolled back the same way.
    let rendered = panic::catch_unwind(AssertUnwindSafe(|| {
        let (patch, invalidate) = edit_patch(&world, patch_rect, style, view_lod);
        (patch, invalidate, capture_deltas(&world, &cap.pre))
    }));
    let (patch, invalidate, pre_snap) = match rendered {
        Ok(r) => r,
        Err(p) => {
            let chunks = cap.roll_back(&mut world);
            world.invalidate_derived(&chunks);
            ws.world = Some(world);
            arena_safe_point(ws);
            return Err(panic_edit_message(operation, &*p));
        }
    };
    let rec_log = cap.rec_log;
    ws.world = Some(world);
    finish_edit(ws, operation, group, patch, invalidate, pre_snap, rec_log)
}

/// **Safe point 1** for a native `.emod` session (37.N3; `emod_native::safe_point`): spill pinned
/// columns past half the cap, evict past the cap. Called with the write guard held, after the
/// patch rendered: the end of every edit (`finish_edit`, so sculpt commits too), undo, redo, and
/// a rolled-back edit. A no-op for a mapped world.
fn arena_safe_point(ws: &mut WorldState) {
    if let Some(w) = ws.world.as_mut() {
        emod_native::safe_point(w);
    }
}

/// The text of a caught panic's payload (`panic!("literal")` → `&str`, `panic!("{x}")` → `String`).
fn panic_payload_text(p: &(dyn std::any::Any + Send)) -> &str {
    p.downcast_ref::<&str>().copied()
        .or_else(|| p.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic")
}

/// 29.9b: the error a panicked `with_edit*` closure returns once its writes are rolled back.
fn panic_edit_message(operation: &str, p: &(dyn std::any::Any + Send)) -> String {
    format!("{operation} hit an internal error and was undone ({}). The world is unchanged.", panic_payload_text(p))
}

/// 29.9b: what undo, redo and the split sculpt commit do when their byte-writing step panics. Unlike
/// `with_edit_inner`, they have no copy-on-write pre-image. The bytes may be half-restored, and the
/// undo/redo entries being applied are already gone. So:
///  - keep the world, as it is: half an undo beats losing the whole session;
///  - mark every chunk the step could have touched dirty (every band) and drop its derived caches,
///    so a save writes those bytes and the map doesn't draw stale terrain;
///  - clear **both** history stacks. No delta in them can be trusted to describe these bytes, and
///    a later undo computed against half-written bytes is exactly the corruption this guards;
///  - clear the lamp index (rebuilt lazily) and the sculpt session, both derived from old bytes.
fn keep_world_after_panic(
    ws: &mut WorldState,
    world: LoadedWorld,
    chunks: &[(i32, i32)],
    what: &str,
    p: &(dyn std::any::Any + Send),
) -> String {
    let marks: Vec<(i32, i32, BandMask)> = chunks.iter().map(|&(cx, cy)| (cx, cy, BandMask::ALL)).collect();
    mark_dirty_chunks(&mut ws.dirty, Some(&world), &marks);
    // Undo/redo may have replayed part of an entry's record ops (27.8a-1): owe the trailer too.
    if world.trailer.is_touched() { ws.dirty.mark_trailer(); }
    ws.clear_undo();
    ws.clear_redo();
    ws.lamp_index.clear();
    ws.sculpt_session = None;
    ws.world = Some(world);
    let msg = panic_payload_text(p);
    timing_log!("[EDIT] {what} panicked ({msg}); world kept, {} chunk(s) marked dirty, history cleared", chunks.len());
    format!("{what} hit an internal error ({msg}). The world is kept but may be partly changed, \
             and undo history was cleared. Check the area before saving.")
}

/// **Test-only oracle** for the differential tests (ROADMAP-EDIT 18.12): the pre-CoW
/// `with_edit_inner` — snapshot every chunk under `snap_rect` (all bands, or the bands `z_range`
/// overlaps) up front, run the edit, diff. The closure still receives an `EditView` (unbounded) so
/// the very same writer code runs on both paths; its capture is simply discarded.
#[cfg(test)]
fn with_edit_inner_oracle<F>(
    ws: &mut WorldState,
    operation: &str,
    snap_rect: (i32, i32, i32, i32),
    patch_rect: (i32, i32, i32, i32),
    z_range: Option<(i32, i32)>,
    edit: F,
) -> Result<EditResult, String>
where
    F: FnOnce(&mut EditView) -> Result<(), String>,
{
    ws.sculpt_session = None;
    let style = ws.map_style();
    let view_lod = ws.view_lod;
    let mut world = ws.world.take().ok_or("No world loaded")?;
    let (sx1, sy1, sx2, sy2) = snap_rect;
    let affected = if sx1 > sx2 || sy1 > sy2 { vec![] } else { affected_chunk_coords(&world, sx1, sy1, sx2, sy2) };
    let pre_full = snapshot_chunks_full(&world, &affected, z_range);
    if let Err(e) = edit(&mut EditView::unbounded(&mut world)) {
        ws.world = Some(world);
        return Err(e);
    }
    world.invalidate_derived(&affected);
    let (patch, invalidate) = edit_patch(&world, patch_rect, style, view_lod);
    let pre_snap: Vec<ChunkSnapshot> = pre_full.into_iter()
        .filter_map(|(cx, cy, start_off, pre)| diff_chunk(&world, cx, cy, start_off, &pre))
        .collect();
    ws.world = Some(world);
    finish_edit(ws, operation, None, patch, invalidate, pre_snap, Vec::new())
}

/// A block-type family suspected of a fixed client-side capacity (verified empirically for doors —
/// see the ComBlock crash writeup — and reported historically for dense NewFlower placement during
/// worldgen work; the flower threshold is therefore a conservative guess, not a measured ceiling).
/// `threshold` is per contiguous edit footprint (one paste/fill/gen call), not a world total — the
/// crash only reproduced when many were packed into one visible area, not spread across the map.
struct RiskyBlockGroup {
    name: &'static str,
    types: &'static [u8],
    threshold: u32,
}

const RISKY_BLOCK_GROUPS: &[RiskyBlockGroup] = &[
    // Doors: 66–69 directional bases only — 70 (DoorTop) is deliberately excluded. paint_blocks
    // auto-places one DoorTop for every base placed (and paste/gen copy both halves together), so
    // counting both would double-count every real door; the interactive object the crash theory
    // implicates is keyed to the base block's position/direction, not the cosmetic top. 242 doors in
    // one ComBlock building, repeated along a road, reproducibly crashed Eden ~1s after the buildings
    // entered view — consistent with a fixed-size door/interactive-object array overflowing once too
    // many come into view at once.
    RiskyBlockGroup { name: "doors", types: &[66, 67, 68, 69], threshold: 120 },
    // NewFlower — anecdotally linked to worldgen crashes at high density. No confirmed threshold;
    // picked conservatively pending a reproduction like the door case above.
    RiskyBlockGroup { name: "New Flower blocks", types: &[73], threshold: 4000 },
    // Portals: 75–78 directional bases only — 79 (PortalTop) excluded for the same reason as
    // DoorTop above. Share the door family's S/W/N/E encoding and are the same kind of interactive
    // object (open/trigger state, likely teleport logic) — plausibly the same or a sibling
    // fixed-size array. Not independently reproduced; threshold mirrors doors' measured one pending
    // a dedicated repro.
    RiskyBlockGroup { name: "portals", types: &[75, 76, 77, 78], threshold: 120 },
    // Treasure Cube (71) — a single-ID spawnable/interactive object (loot logic), same suspected
    // class of fixed-capacity client array as doors/portals. No confirmed threshold.
    RiskyBlockGroup { name: "Treasure Cubes", types: &[71], threshold: 120 },
];

/// Tallies how many of each byte value 0–127 the changed offsets in `snaps` now hold (post-edit),
/// restricted to the block half of each band (paint bytes can't hold a block type). Mirrors
/// `LampIndex::apply_delta`'s delta-walk, including its `Full`/`FullZ` branch comparing every cell
/// against its pre-edit value — a `Full` delta stores the *whole* captured span, not just the cells
/// that changed (chosen once ≥20% of a band differs, per `diff_span`), so without that comparison a
/// large edit would count every pre-existing block in the span as "newly placed", not just its own.
fn count_new_block_types(world: &LoadedWorld, snaps: &[ChunkSnapshot]) -> [u32; 128] {
    let mut counts = [0u32; 128];
    let mut scratch: Vec<u8> = Vec::new();
    for snap in snaps {
        let Some((addr, cend)) = world.chunk_range(snap.cx, snap.cy) else { continue };
        match &snap.delta {
            ChunkDelta::Sparse(_) | ChunkDelta::SparseZ(..) => {
                let Some(pairs) = snap.delta.sparse_pairs() else { continue };
                for &(off, _prev) in pairs.iter() {
                    let off = off as usize;
                    if off % 8192 >= 4096 { continue; } // paint byte
                    let idx = addr + off;
                    if idx >= cend { continue; }
                    // `get_mut`: a block byte ≥ 128 (an unknown type in a damaged file) is not a panic.
                    if let Some(c) = counts.get_mut(world.bytes[idx] as usize) { *c += 1; }
                }
            }
            dense => {
                let Some((start_off, data)) = dense.full_bytes(&mut scratch) else { continue };
                let start = start_off as usize;
                let end = (start + data.len()).min(cend - addr);
                let mut band = start / 8192;
                while band * 8192 < end {
                    let lo = (band * 8192).max(start);
                    let hi = (band * 8192 + 4096).min(end); // block half only
                    band += 1;
                    if hi <= lo { continue; }
                    let pre = &data[lo - start..hi - start];
                    let post = &world.bytes[addr + lo..addr + hi];
                    for (&p, &q) in pre.iter().zip(post) {
                        if p != q { if let Some(c) = counts.get_mut(q as usize) { *c += 1; } }
                    }
                }
            }
        }
    }
    counts
}

/// 22.3: how many cells an edit changed — a cell counts once whether its block byte, its paint byte
/// or both moved. Read from the raw deltas (`Sparse`/`Full`, before `UndoEntry::new` compresses them)
/// against the post-edit world, like `count_new_block_types`. Every delta in `snaps` changed at least
/// one byte (`band_delta` drops unchanged chunks), so this is 0 exactly when `snaps` is empty.
fn count_changed_cells(world: &LoadedWorld, snaps: &[ChunkSnapshot]) -> u64 {
    const HALF: usize = BAND_SPAN / 2; // block bytes, then the same cells' paint bytes
    let mut total = 0u64;
    let mut scratch: Vec<u8> = Vec::new();
    let mut cells: Vec<u32> = Vec::new();
    for snap in snaps {
        match &snap.delta {
            ChunkDelta::Sparse(_) | ChunkDelta::SparseZ(..) => {
                let Some(pairs) = snap.delta.sparse_pairs() else { continue };
                cells.clear();
                cells.extend(pairs.iter().map(|&(off, _)| {
                    let off = off as usize;
                    ((off / BAND_SPAN) * HALF + (off % BAND_SPAN) % HALF) as u32
                }));
                cells.sort_unstable();
                cells.dedup();
                total += cells.len() as u64;
            }
            dense => {
                let Some((addr, cend)) = world.chunk_range(snap.cx, snap.cy) else { continue };
                let Some((start_off, data)) = dense.full_bytes(&mut scratch) else { continue };
                let start = start_off as usize;
                let end = (start + data.len()).min(cend - addr);
                let changed = |off: usize| off >= start && off < end && data[off - start] != world.bytes[addr + off];
                let mut band = start / BAND_SPAN;
                while band * BAND_SPAN < end {
                    let base = band * BAND_SPAN;
                    band += 1;
                    for i in 0..HALF {
                        if changed(base + i) || changed(base + HALF + i) { total += 1; }
                    }
                }
            }
        }
    }
    total
}

/// Human-readable warnings for whichever `RISKY_BLOCK_GROUPS` this edit's footprint exceeded.
fn risky_block_warnings(counts: &[u32; 128]) -> Vec<String> {
    RISKY_BLOCK_GROUPS.iter().filter_map(|g| {
        let total: u32 = g.types.iter().map(|&t| counts[t as usize]).sum();
        (total > g.threshold).then(|| format!(
            "This placed {total} {} in one area. Dense placements like this can crash Eden, so consider thinning them out.",
            g.name
        ))
    }).collect()
}

/// The tail every edit path shares, once the world has been mutated and the undo delta computed:
/// fold the delta into the lamp index and the dirty set, enforce the undo budget, and assemble the
/// `EditResult`. Split out of `with_edit_inner` (audit H1) so the sculpt read/write split — which
/// mutates the world through a `ChunkScratch` rather than an edit closure — reaches exactly the
/// same bookkeeping instead of a second, drift-prone copy of it.
///
/// ⚠️ `patch`/`invalidate` are passed in already rendered: `with_edit_inner` renders them while it
/// still owns the world, and `sculpt_split` renders them after the commit. Both must have been
/// produced by `edit_patch` against the *post*-edit world.
///
/// `rec_log` is the closure's record ops (27.8a-1; empty for sculpt). The air rule runs here, over
/// `pre_snap`, so every byte-writing path gets it; its drops join the log. A non-empty log marks
/// the trailer dirty and pushes an undo entry even when no byte changed.
fn finish_edit(
    ws: &mut WorldState,
    operation: &str,
    group: Option<u64>,
    patch: PixelPatch,
    invalidate: bool,
    pre_snap: Vec<ChunkSnapshot>,
    mut rec_log: Vec<RecordOp>,
) -> Result<EditResult, String> {
    // Records the closure dropped itself (Reset Land's `EditView::drop_records_in`, 40.3) toast
    // like the air rule's. Counted before the air rule adds its own `Dropped` op to the log.
    let (closure_signs, closure_cmds) = rec_log.iter().fold((0u32, 0u32), |(s, c), op| match op {
        RecordOp::Dropped { signs, cmds } => (s + signs.len() as u32, c + cmds.len() as u32),
        _ => (s, c),
    });
    // The air rule (T5) reads the raw deltas, so it runs before `UndoEntry::new` compresses them.
    let (air_signs, air_cmds) = match ws.world.as_mut() {
        Some(w) => apply_air_rule(w, &pre_snap, &mut rec_log),
        None => (0, 0),
    };
    let (dropped_signs, dropped_cmds) = (closure_signs + air_signs, closure_cmds + air_cmds);
    if !rec_log.is_empty() {
        ws.dirty.mark_trailer();
    }

    // Keep the lamp index (if built) current: a placed/removed lamp must update its bucket or night
    // lighting goes stale. Driven by the undo delta just computed (which lists exactly the changed
    // offsets and their pre-edit values), so this costs O(changed bytes) rather than a full rescan
    // of every affected chunk — audit H3.
    if let Some(w) = ws.world.as_ref() {
        apply_lamp_delta(&ws.lamp_index, w, &pre_snap);
    }

    // Risky-block density check (dense doors/flowers in one edit footprint — see
    // `RISKY_BLOCK_GROUPS`), computed the same way as the lamp index above: from the undo delta's
    // changed offsets against the post-edit world, before `pre_snap` is consumed by `UndoEntry::new`.
    let warnings = ws.world.as_ref()
        .map(|w| risky_block_warnings(&count_new_block_types(w, &pre_snap)))
        .unwrap_or_default();
    let changed_cells = ws.world.as_ref().map_or(0, |w| count_changed_cells(w, &pre_snap));

    // Dirty tracking for incremental autosave/save (audit C2): pre_snap is exactly the chunks
    // diff_chunk found to have actually changed, which is more precise than `affected` (a no-op
    // edit over a region touches nothing here).
    let touched: Vec<(i32, i32, BandMask)> = pre_snap.iter().map(|s| (s.cx, s.cy, s.delta.band_mask())).collect();
    // 22.3: a no-op edit leaves `DirtyState` alone entirely — not even its staleness `seq` moves.
    if !touched.is_empty() {
        mark_dirty_chunks(&mut ws.dirty, ws.world.as_ref(), &touched);
    }

    // Budget enforcement at accumulation time (audit C1 step 3). `UndoEntry::new` has already
    // deflated every `Full` delta and priced the entry at its real heap cost, so this is the first
    // point where the true size is known — a delta's size isn't predictable before the edit runs.
    // An entry that alone exceeds the whole budget used to be kept regardless (`trim_stack`'s
    // `len() > 1` floor), which is exactly the ⌘A-fill case that parks a world-sized allocation in
    // RAM for the rest of the session. It is now dropped instead — and dropping it invalidates the
    // *whole* history, because every older entry is a delta that would restore pre-edit bytes over
    // chunks this edit has since changed. The frontend warns loudly (`undo_dropped`).
    let mut undo_dropped = false;
    if !pre_snap.is_empty() || !rec_log.is_empty() {
        let budget = ws.undo_budget;
        let entry = UndoEntry::with_records(operation, pre_snap, group, rec_log);
        mem::PEAKS.edit_delta.record(entry.bytes as u64);
        if entry.bytes > budget {
            timing_log!("[UNDO] entry ({} bytes) exceeds the {} byte budget — dropping history", entry.bytes, budget);
            drop(entry);
            ws.clear_undo();
            ws.clear_redo();
            undo_dropped = true;
        } else {
            push_undo(&mut ws.undo_stack, &mut ws.undo_bytes, &mut ws.undo_groups, entry, budget);
            ws.clear_redo();
        }
    }
    arena_safe_point(ws);

    Ok(EditResult {
        patch,
        invalidate,
        undo_depth: ws.undo_groups,
        redo_depth: ws.redo_groups,
        undo_top: top_operation(&ws.undo_stack),
        redo_top: top_operation(&ws.redo_stack),
        operation: operation.into(),
        undo_dropped,
        warnings,
        records: RecordChange { seq: ws.dirty.records_seq, dropped_signs, dropped_cmds },
        changed_cells,
        world_epoch: ws.world_epoch,
    })
}

/// Count logical undo/redo units by walking the stack: contiguous entries sharing the same `Some(g)`
/// group collapse to one; `None`-group entries always count individually (never coalesce, including
/// with each other). This is what the Ribbon's undo/redo indicators reflect — strokes, not per-stamp
/// edits.
///
/// ⚠️ **Test-only oracle.** Production reads `WorldState::undo_groups`/`redo_groups`, which
/// `push_undo`/`pop_undo`/`trim_stack` maintain incrementally via `starts_new_group` — every
/// `EditResult` carries both depths, and this walk is O(stack), unbounded in practice (3D-pipeline
/// audit Finding 14). `test_cached_group_counts_match_the_oracle` pins the two against each other.
#[cfg(test)]
fn count_undo_groups(stack: &VecDeque<UndoEntry>) -> usize {
    let mut count = 0usize;
    let mut prev: Option<u64> = None;
    for entry in stack {
        match (entry.group, prev) {
            (Some(g), Some(pg)) if g == pg => {} // same contiguous group → already counted
            _ => count += 1,
        }
        prev = entry.group;
    }
    count
}

#[tauri::command(async)]
fn delete_blocks(
    x1: i32, y1: i32, x2: i32, y2: i32,
    z_min: i32, z_max: i32,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    // Volume guard (audit C1, in `Selection::open`): it no longer sizes the undo pre-image (18.12 —
    // `EditView` captures changed bands only, and trips on its own limit); it bounds this edit's CPU
    // time and patch.
    selection_edit(&mut write_ws(&state), [x1, y1, x2, y2, z_min, z_max], "Delete", |world, s| {
        delete_blocks_inner(world, s.x1, s.y1, s.x2, s.y2, s.z_min, s.z_max, s.mask.as_ref());
        Ok(())
    })
}

#[tauri::command(async)]
fn replace_blocks(
    x1: i32, y1: i32, x2: i32, y2: i32,
    z_min: i32, z_max: i32,
    new_block_type: BlockId,
    new_paint: PaintId,
    filter_block_type: Option<BlockId>,
    filter_paint: Option<PaintId>,
    filter_invert: bool,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    // Range-checked at deserialisation (`ids.rs`); plain bytes from here down.
    let (new_block_type, new_paint) = (new_block_type.get(), new_paint.get());
    let (filter_block_type, filter_paint) = (filter_block_type.map(BlockId::get), filter_paint.map(PaintId::get));
    // Fill / filtered-delete also honour the shaped selection (see `active_mask`).
    selection_edit(&mut write_ws(&state), [x1, y1, x2, y2, z_min, z_max], "Replace", |world, s| {
        replace_blocks_inner(world, s.x1, s.y1, s.x2, s.y2, s.z_min, s.z_max, new_block_type, new_paint, filter_block_type, filter_paint, filter_invert, s.mask.as_ref());
        Ok(())
    })
}

/// 8×8 ordered-dither (Bayer) matrix, values 0..63 — 64 density levels for a smooth,
/// Aseprite-style gradient boundary. Indexed purely by the screen-plane (x,y) so the dither
/// pattern is a clean, stable ordered grid (mixing in z would scramble it by surface height).
const BAYER8: [[u8; 8]; 8] = [
    [ 0, 32,  8, 40,  2, 34, 10, 42],
    [48, 16, 56, 24, 50, 18, 58, 26],
    [12, 44,  4, 36, 14, 46,  6, 38],
    [60, 28, 52, 20, 62, 30, 54, 22],
    [ 3, 35, 11, 43,  1, 33,  9, 41],
    [51, 19, 59, 27, 49, 17, 57, 25],
    [15, 47,  7, 39, 13, 45,  5, 37],
    [63, 31, 55, 23, 61, 29, 53, 21],
];

/// Fill a selection with a dithered gradient between block A and block B along an axis —
/// e.g. grass→stone across a slope. Only replaces existing (non-air) blocks by default so
/// the terrain's shape is preserved (a re-skin); `include_air` also fills gaps.
#[tauri::command(async)]
#[allow(clippy::too_many_arguments)]
fn gradient_fill(
    x1: i32, y1: i32, x2: i32, y2: i32,
    z_min: i32, z_max: i32,
    bt1: BlockId, paint1: PaintId,
    bt2: BlockId, paint2: PaintId,
    axis: String,
    include_air: bool,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    let (bt1, paint1, bt2, paint2) = (bt1.get(), paint1.get(), bt2.get(), paint2.get());
    // Non-rectangular selection: gate on the shaped footprint. The gradient fraction is still
    // measured over the full bbox (below) — the mask only clips which columns receive it, so the
    // colour ramp stays consistent with the visible selection box. No match → rect-only.
    selection_edit(&mut write_ws(&state), [x1, y1, x2, y2, z_min, z_max], "Gradient", |world, s| {
        gradient_fill_inner(world, s.x1, s.y1, s.x2, s.y2, s.z_min, s.z_max, bt1, paint1, bt2, paint2, &axis, include_air, s.mask.as_ref());
        Ok(())
    })
}

/// Core of `gradient_fill`: blend block A→B across an axis with an 8×8 Bayer dither, gated by an
/// optional shaped-selection mask. The gradient fraction is measured over the full bbox — the mask
/// only clips which columns receive it, so the colour ramp stays consistent with the selection box.
#[allow(clippy::too_many_arguments)]
fn gradient_fill_inner(
    world: &mut impl VoxelViewMut,
    x1: i32, y1: i32, x2: i32, y2: i32, z_min: i32, z_max: i32,
    bt1: u8, paint1: u8, bt2: u8, paint2: u8,
    axis: &str, include_air: bool, mask: Option<&SelectionMask>,
) {
    let (dx, dy, dz) = ((x2 - x1).max(1) as f64, (y2 - y1).max(1) as f64, (z_max - z_min).max(1) as f64);
    for z in z_min..=z_max {
        for y in y1..=y2 {
            for x in x1..=x2 {
                // Mask-before-air, mirroring paste: outside the shape is never touched.
                if mask.is_some_and(|m| !m.contains(x, y)) { continue; }
                if !include_air && read_block_abs(world, x, y, z) == 0 { continue; }
                // Position along the gradient: 0 at the A end, 1 at the B end.
                let f = match axis {
                    "x" => (x - x1) as f64 / dx,
                    "z" => (z - z_min) as f64 / dz,
                    _   => (y - y1) as f64 / dy,
                };
                let dith = (BAYER8[x.rem_euclid(8) as usize][y.rem_euclid(8) as usize] as f64 + 0.5) / 64.0;
                let (bt, pt) = if f < dith { (bt1, paint1) } else { (bt2, paint2) };
                set_block_abs(world, x, y, z, bt, pt);
            }
        }
    }
}

/// Paint a batch of blocks in one operation — one undo entry for the whole stroke.
/// For each block, if z is None the topmost non-air block at (x,y) is used (surface paint);
/// if z is Some the block is placed at that exact z level.
/// Positions outside existing chunk boundaries are silently skipped.
///
/// `z_offset` (a vertical nudge applied to every block) is optional — omitting it means "no
/// nudge", which is what every exact-coordinate caller wants (slice viewports, elevation panel,
/// 3D picking). It used to be required, and those callers all failed at runtime on the missing key.
#[tauri::command(async)]
fn paint_blocks(
    blocks: Vec<PaintBlock>,
    block_type: BlockId,
    paint: PaintId,
    z_offset: Option<i32>,
    mask_type: Option<BlockId>,
    mask_paint: Option<PaintId>,
    group: Option<u64>,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    paint_blocks_ws(
        &mut write_ws(&state), blocks, block_type.get(), paint.get(), z_offset,
        mask_type.map(BlockId::get), mask_paint.map(PaintId::get), group,
    )
}

/// Most cells one `paint_blocks` call takes. The 2D shape tools stop at 250 000 cells (symmetry
/// copies included, `MAX_SHAPE_CELLS` in `drawTools.ts`), so this only bites a caller that skipped
/// that check; it bounds the decoded `Vec<PaintBlock>` and the undo pre-image.
const MAX_PAINT_BLOCKS: usize = 1_000_000;

/// `paint_blocks` on a write guard the caller already holds (45.2: `fill_connected_face` commits
/// through it on the guard `plan_then_commit` returned).
#[allow(clippy::too_many_arguments)]
fn paint_blocks_ws(
    ws: &mut WorldState,
    blocks: Vec<PaintBlock>,
    block_type: u8,
    paint: u8,
    z_offset: Option<i32>,
    mask_type: Option<u8>,
    mask_paint: Option<u8>,
    group: Option<u64>,
) -> Result<EditResult, String> {
    let z_offset = z_offset.unwrap_or(0);
    if paint > 54 {
        return Err(format!("Invalid paint byte {paint}: must be 0–54"));
    }
    if blocks.is_empty() {
        return Err("No blocks to paint".into());
    }
    if blocks.len() > MAX_PAINT_BLOCKS {
        return Err(format!("Too many blocks to paint at once: {} (limit {MAX_PAINT_BLOCKS})", blocks.len()));
    }

    // Bounding rect for the patch render.
    let (mut x_min, mut y_min, mut x_max, mut y_max) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    for b in &blocks {
        x_min = x_min.min(b.x); y_min = y_min.min(b.y);
        x_max = x_max.max(b.x); y_max = y_max.max(b.y);
    }
    let rect = (x_min, y_min, x_max, y_max);

    let is_door   = (66..=69).contains(&block_type);
    let is_portal = (75..=78).contains(&block_type);
    let top_type: u8 = if is_door { 70 } else if is_portal { 79 } else { 0 };

    // In cutaway view the "surface" a z-less paint targets is the highest block under the cap —
    // so drawing underground behaves exactly like drawing on the true surface.
    let cap = ws.view_cap_z;
    let label = format!("Paint {} block{}", blocks.len(), if blocks.len() == 1 { "" } else { "s" });
    with_edit_grouped(ws, &label, rect, group, |world| {
        let max_z = world_max_z(world);
        for b in &blocks {
            let z = match b.z {
                Some(z) => {
                    if z < 0 || z > max_z { continue; }
                    z
                }
                None => match surface_z_capped(world, b.x, b.y, cap) {
                    Some(z) => {
                        // Doors/portals float one block above ground; top goes two above.
                        let elev = if is_door || is_portal { z_offset + 1 } else { z_offset };
                        let z2 = z + elev;
                        if z2 < 0 || z2 > max_z { continue; }
                        z2
                    }
                    None => continue,
                },
            };
            // Mask check: skip if current block doesn't match mask
            if let Some(mt) = mask_type {
                if read_block_abs(world, b.x, b.y, z) != mt { continue; }
            }
            if let Some(mp) = mask_paint {
                if read_paint_abs(world, b.x, b.y, z) != mp { continue; }
            }
            set_block_abs(world, b.x, b.y, z, block_type, paint);
            // Auto-place paired top block for doors and portals.
            if top_type != 0 && z < max_z {
                set_block_abs(world, b.x, b.y, z + 1, top_type, paint);
            }
        }
        Ok(())
    })
}

/// Shared breadth-first walk (B-13) over an `FxHashSet` (the chunk-key hasher, not SipHash — these
/// run on fills of 200 k cells). `accept` is asked once per popped cell and returns the output to
/// record (or `None` to drop the cell and not expand it); `neighbours` pushes an accepted cell's
/// candidates. A cell is queued once (marked seen on enqueue). Stops as soon as `max` cells are
/// recorded, and then also returns the still-queued candidates, the cell that would have been next
/// first, so a caller can tell whether the cap cut the walk short; empty when the walk ran dry.
fn bfs_cells<C: Copy + Eq + std::hash::Hash, T>(
    start: C,
    max: usize,
    mut accept: impl FnMut(C) -> Option<T>,
    mut neighbours: impl FnMut(C, &mut dyn FnMut(C)),
) -> (Vec<T>, VecDeque<C>) {
    let mut seen: FxHashSet<C> = FxHashSet::default();
    let mut queue: VecDeque<C> = VecDeque::new();
    let mut out: Vec<T> = Vec::new();
    seen.insert(start);
    queue.push_back(start);
    while let Some(c) = queue.pop_front() {
        if out.len() >= max {
            queue.push_front(c);
            return (out, queue);
        }
        let Some(t) = accept(c) else { continue };
        out.push(t);
        neighbours(c, &mut |n| { if seen.insert(n) { queue.push_back(n); } });
    }
    (out, VecDeque::new())
}

/// Pure BFS helper behind the B2 face-fill bucket (kept separate from the command so it's unit-
/// testable without a tauri `State`/mutex — mirrors how the editing commands split into `_inner`
/// logic elsewhere in this file). Flood-fills the contiguous, coplanar run of same-type (optionally
/// same-paint) blocks sharing the clicked face — a paint-bucket confined to one face plane in 3D,
/// instead of the whole 2D top-down surface `magic_wand_select` covers. `(x,y,z)` is the solid seed
/// block; `(nx,ny,nz)` is its clicked face normal (exactly one of the three is ±1, matching
/// `pick_block`'s output) and fixes which axis the flood-fill holds constant. A cell only joins the
/// run if its own face along that same normal is exposed (not a solid neighbour) — this keeps the
/// fill on one continuous visible wall/floor/ceiling instead of leaking around a corner into a
/// differently-facing run of the same block type. Returns an empty Vec if the seed itself is air.
fn find_connected_face_cells(
    world: &LoadedWorld,
    x: i32, y: i32, z: i32,
    nx: i32, ny: i32, nz: i32,
    match_paint: bool,
    max_cells: u32,
) -> Vec<(i32, i32, i32)> {
    let seed_bt = read_block_abs(world, x, y, z);
    if seed_bt == 0 { return Vec::new(); }
    let seed_paint = read_paint_abs(world, x, y, z);

    let ww = (world.w_chunks * 16) as i32;
    let wh = (world.h_chunks * 16) as i32;
    let max_z = world_max_z(world);
    let in_bounds = |cx: i32, cy: i32, cz: i32| cx >= 0 && cy >= 0 && cz >= 0 && cx < ww && cy < wh && cz <= max_z;

    // The two in-plane neighbour steps — whichever two axes the face normal is NOT aligned to.
    let steps: [(i32, i32, i32); 4] = if nx != 0 {
        [(0, 1, 0), (0, -1, 0), (0, 0, 1), (0, 0, -1)]
    } else if ny != 0 {
        [(1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1)]
    } else {
        [(1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, -1, 0)]
    };

    bfs_cells(
        (x, y, z),
        max_cells as usize,
        |(cx, cy, cz)| {
            if !in_bounds(cx, cy, cz) { return None; }
            if read_block_abs(world, cx, cy, cz) != seed_bt { return None; }
            if match_paint && read_paint_abs(world, cx, cy, cz) != seed_paint { return None; }
            let (fx, fy, fz) = (cx + nx, cy + ny, cz + nz);
            let face_exposed = !in_bounds(fx, fy, fz) || read_block_abs(world, fx, fy, fz) == 0;
            face_exposed.then_some((cx, cy, cz))
        },
        |(cx, cy, cz), push| for (dx, dy, dz) in steps { push((cx + dx, cy + dy, cz + dz)); },
    ).0
}

/// B2 (3D fly-view face-fill bucket) command: runs `find_connected_face_cells` under the read
/// guard, then re-skins the run to `(block_type, paint)` (or clears it to air when `block_type` is 0)
/// through `paint_blocks_ws` on the write guard, so undo/redo and the chunk-mesh edit sync come for
/// free. The two guards are joined by `plan_then_commit` (45.2), like the other split edits.
#[tauri::command(async)]
#[allow(clippy::too_many_arguments)]
fn fill_connected_face(
    x: i32, y: i32, z: i32,
    nx: i32, ny: i32, nz: i32,
    match_paint: bool,
    block_type: BlockId,
    paint: PaintId,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    fill_connected_face_inner(&state, x, y, z, nx, ny, nz, match_paint, block_type.get(), paint.get())
}

#[allow(clippy::too_many_arguments)]
fn fill_connected_face_inner(
    state: &AppState,
    x: i32, y: i32, z: i32,
    nx: i32, ny: i32, nz: i32,
    match_paint: bool,
    block_type: u8,
    paint: u8,
) -> Result<EditResult, String> {
    if paint > 54 {
        return Err(format!("Invalid paint byte {paint}: must be 0–54"));
    }
    const MAX_CELLS: u32 = 4_000;

    let (mut ws, matched) = plan_then_commit(state, "[FACE]", |_, world| {
        if read_block_abs(world, x, y, z) == 0 { return Err("No block at that face".into()); }
        let matched = find_connected_face_cells(world, x, y, z, nx, ny, nz, match_paint, MAX_CELLS);
        if matched.is_empty() { return Err("Nothing to fill".into()); }
        Ok(matched)
    })?;
    let blocks: Vec<PaintBlock> = matched.into_iter().map(|(x, y, z)| PaintBlock { x, y, z: Some(z) }).collect();
    paint_blocks_ws(&mut ws, blocks, block_type, paint, None, None, None, None)
}

/// Move the player spawn/home position to the given editor-coordinate pixel (px, py).
/// Height is resolved to one block above the surface. The change is written to the in-memory
/// mmap and persists the next time the world is saved.
#[tauri::command(async)]
fn set_spawn_pos(px: i32, py: i32, state: tauri::State<'_, AppState>) -> Result<(f32, f32), String> {
    let mut ws = write_ws(&state);
    let world = ws.world.as_mut().ok_or("No world loaded")?;
    write_spawn(world, px as f32, py as f32);
    ws.dirty.mark_header();
    Ok((px as f32, py as f32))
}

/// Move the *last-walked player position* (`pos`, header bytes 4–15) — the ribbon's
/// Home ▸ Set Point ▸ Start. Distinct from `set_spawn_pos`, which writes `home` (16–27).
/// Like it, this bypasses `with_edit` (no undo entry), so the caller must bump `editEpoch`
/// or the write is silently lost when the world closes.
#[tauri::command(async)]
fn set_player_pos(px: i32, py: i32, state: tauri::State<'_, AppState>) -> Result<(f32, f32), String> {
    let mut ws = write_ws(&state);
    let world = ws.world.as_mut().ok_or("No world loaded")?;
    write_player_pos(world, px as f32, py as f32);
    ws.dirty.mark_header();
    Ok((px as f32, py as f32))
}

/// Editor-coordinate `pos` readout for the Set Point group / world pill. `None` = never walked.
#[tauri::command(async)]
fn get_player_pos(state: tauri::State<'_, AppState>) -> Result<Option<(f32, f32)>, String> {
    let ws = read_ws(&state);
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    Ok(read_player_pos(world))
}

/// Deflate level for compressed saves and `.bak.zip` backups. 18.8 (audit C-4): was 9 for saves,
/// which buys ~1 % on voxel data for several times the time — minutes of one core, under the read
/// guard, on a multi-GB world. Any level decodes the same, so the game doesn't care.
const SAVE_DEFLATE_LEVEL: i64 = 6;

fn save_world_compressed(
    world: &LoadedWorld, path: &str, backup_compressed: bool, op: Option<&LongOpHandle>,
) -> Result<(), String> {
    make_backup_if_absent(std::path::Path::new(path), backup_compressed)?;
    let image = eden_file_image(world)?; // E: `.eden`-only whole-image writer
    write_zip_atomic(&mut std::io::Read::chain(image.head, &*image.tail), image.len(), path, op)
}

/// 23.9 (audit L7): an unguarded source for a compressed save. Under the caller's world read guard,
/// `msync` the `MAP_SHARED` mapping and `stage_copy` its temp file to a fresh pid-scoped sibling (an
/// O(1) APFS clone on macOS, a kernel copy elsewhere — either way far shorter than the deflate),
/// so the multi-minute deflate can then read the snapshot with **no** guard held and edits stop
/// queueing behind it. `None` (mapping not shared, stale temp length, flush/copy failure, no room)
/// means "deflate from the mapping under the guard as before". The snapshot deletes itself on drop;
/// a crash leaks it only until the next launch's `sweep_stale_temps` (same name shape as a staged
/// world).
fn snapshot_shared_temp(world: &LoadedWorld, temp: &std::path::Path) -> Option<SnapshotFile> {
    if fs::metadata(temp).map(|m| m.len()).ok() != Some(world.bytes.len() as u64) { return None; }
    world.bytes.as_mapped()?.flush().ok()?; // E: `.eden`-only (a temp mapping)
    let snap = SnapshotFile(temp.with_file_name(temp_world_path().file_name()?));
    stage_copy(temp, &snap.0).ok()?;
    Some(snap)
}

/// A save snapshot (23.9), removed when dropped.
struct SnapshotFile(std::path::PathBuf);
impl Drop for SnapshotFile {
    fn drop(&mut self) { let _ = fs::remove_file(&self.0); }
}

/// Deflate `total` bytes from `src` into `path` as a one-entry zip: stage into `<path>.savetmp`,
/// fsync, rename over the destination. Makes no backup — callers do that first.
fn write_zip_atomic(
    src: &mut dyn std::io::Read, total: u64, path: &str, op: Option<&LongOpHandle>,
) -> Result<(), String> {
    use zip::write::{SimpleFileOptions, ZipWriter};
    use std::io::Write;
    let inner_name = {
        let fname = std::path::Path::new(path)
            .file_name().and_then(|f| f.to_str()).unwrap_or("world.eden");
        // If saving as .eden.zip, the inner entry should be just .eden
        if fname.ends_with(".eden.zip") { fname[..fname.len() - 4].to_string() }
        else { fname.to_string() }
    };
    // Stage the zip into a sibling temp file, then rename over the destination — same atomic-save
    // rationale as save_world_inner (never truncate the destination in place; never touch a file
    // that might be mapped).
    let mut tmp = std::ffi::OsString::from(path);
    tmp.push(".savetmp");
    let tmp = std::path::PathBuf::from(tmp);
    // audit P-4: not covered transitively by `make_backup_if_absent` past the first save to a path.
    // `needed` is the uncompressed size — the deflated output is never larger.
    ensure_room_for(&tmp, total).map_err(|e| e.to_string())?;
    let write_result = (|| -> Result<(), String> {
        let file = fs::File::create(&tmp).map_err(|e| format!("Failed to create file: {e}"))?;
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .compression_level(Some(SAVE_DEFLATE_LEVEL));
        zip.start_file(&inner_name, options).map_err(|e| format!("Zip error: {e}"))?;
        // Copy through a fixed buffer, stepping progress every `SAVE_PROGRESS_CHUNK` bytes.
        let mut buf = vec![0u8; 1 << 20];
        let (mut done, mut next_step) = (0u64, SAVE_PROGRESS_CHUNK as u64);
        loop {
            let n = match src.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("Read error: {e}")),
            };
            zip.write_all(&buf[..n]).map_err(|e| format!("Write error: {e}"))?;
            done += n as u64;
            if let Some(op) = op {
                if done >= next_step || done == total {
                    op.step(done, "Compressing")?;
                    next_step = done + SAVE_PROGRESS_CHUNK as u64;
                }
            }
        }
        if done != total {
            return Err(format!("Save source ended early ({done} of {total} bytes)"));
        }
        // finish() returns the inner File; drop it so its handle is closed before the rename
        // (Windows can't rename a file that still has an open handle).
        let f = zip.finish().map_err(|e| format!("Zip finish error: {e}"))?;
        f.sync_all().map_err(|e| format!("Failed to sync temp file: {e}"))?;
        drop(f);
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    publish(&tmp, path, "finalize save")
}

/// 37.N4c: what a Save a Copy would write, for the > 4 GiB confirm (`total` = nominal `.eden` size,
/// `occupied` = what a sparse file really takes). Spills first, so it also makes the sizes exact.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SaveCopyPreflight { total: u64, occupied: u64 }

#[tauri::command(async)]
fn preflight_save_copy(state: tauri::State<'_, AppState>) -> Result<SaveCopyPreflight, String> {
    let src = emod_native::prepare_copy(&state)?;
    Ok(SaveCopyPreflight { total: src.total_len, occupied: src.occupied_len })
}

/// 37.N4c (save plan §6.1): **Save a Copy as `.eden` / `.eden.zip`** from a native `.emod` session.
/// The session stays on its `.emod` (title, dirty state and the ⌘S target are untouched); this only
/// writes `path`. Spill-all under the write guard, then an unguarded export of the session file's
/// committed prefix, so edits continue while it runs. Zip stages the `.eden` beside the target and
/// deflates it, as a zip save always has.
#[tauri::command(async)]
fn save_world_copy(
    app: tauri::AppHandle,
    ops: tauri::State<'_, LongOps>,
    path: String,
    compressed: bool,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let dest = std::path::PathBuf::from(&path);
    if emod::is_emod_path(&dest) {
        return Err("A copy is a .eden (or .eden.zip). Save As .emod isn't available yet.".into());
    }
    if read_ws(&state).emod.as_ref().is_some_and(|s| emod::same_file(&s.path, &dest)) {
        return Err("Choose a different file: that's the world you're editing.".into());
    }
    // `export_copy` reopens the session file by path: an autosave tick's compaction must not swap
    // and delete it between `prepare_copy` and then (A-6). A tick that lands meanwhile skips.
    let _durable = durability_lock();
    let src = emod_native::prepare_copy(&state)?;
    let op = ops.begin(&app, "save", "Writing copy".into(), src.total_len, true);
    let t0 = std::time::Instant::now();
    let mut tmp = std::ffi::OsString::from(&path);
    tmp.push(if compressed { ".stage" } else { ".savetmp" });
    let tmp = std::path::PathBuf::from(tmp);
    let r = (|| -> Result<(), String> {
        emod_native::export_copy(&src, &tmp, Some(&op))?;
        if compressed {
            let f = fs::File::open(&tmp).map_err(|e| format!("Failed to read the staged copy: {e}"))?;
            let len = f.metadata().map_err(|e| e.to_string())?.len();
            write_zip_atomic(&mut &f, len, &path, Some(&op))?;
            drop(f);
            let _ = fs::remove_file(&tmp);
            Ok(())
        } else {
            publish(&tmp, &dest, "finalize the copy")
        }
    })();
    if r.is_err() { let _ = fs::remove_file(&tmp); }
    drop(op);
    timing_log!("[SAVE] copy .eden  total={}B  occupied={}B  zip={}  ms={}  ok={}",
        src.total_len, src.occupied_len, compressed, t0.elapsed().as_millis(), r.is_ok());
    r
}

#[tauri::command(async)]
fn save_world(
    app: tauri::AppHandle,
    ops: tauri::State<'_, LongOps>,
    path: String,
    compressed: bool,
    backup_compressed: bool,
    state: tauri::State<'_, AppState>,
) -> Result<Option<String>, String> {
    // `Ok(Some(warning))`: the file is saved, but something the user should hear about went wrong
    // after it (29.4: the save log couldn't be cleared). The frontend shows it as a toast.
    // The whole save runs under the durability mutex (18.9): an autosave tick can't interleave with
    // it, and the re-base below can't race a tick's discharge.
    let _durable = durability_lock();
    let dest = std::path::PathBuf::from(&path);
    // 37.N4a: a native `.emod` session saves back into its own `.emod` only (⌘S, below).
    read_ws(&state).refuse_save_as_if_native(&dest)?;
    // Two-sided container rule (Stage 26 plan §2.2): the writers below only produce `.eden`/zip
    // bytes, which must never land under a `*.emod` name. The `.emod` we write is the session's
    // own, by appending (26.5, `save_emod` below), or, for a native session only, a new one by
    // Save As (37.N4e); converting a `.eden` (or a staged `.emod`) to `.emod` stays deferred.
    let own_emod = read_ws(&state).emod.as_ref().is_some_and(|s| emod::same_file(&s.path, &dest));
    let native = read_ws(&state).is_native();
    if emod::is_emod_path(&dest) && !own_emod && !native {
        return Err("VuencEdit can only save an .emod back to the file it was opened from. \
                    Use Save As and choose a .eden name; Emod can convert it to .emod.".into());
    }
    let t0 = std::time::Instant::now(); // 18.0 `save_*` counters
    // The file just written becomes the autosave journal's new base (or, compressed, no lineage) —
    // replaces the frontend's old post-save `discard_autosave`. Best effort: the save itself already
    // succeeded, and without a re-base the old lineage stays valid or falls back on its own.
    // Skipped while a crash autosave is undecided (21.5): the re-base deletes the sidecars, and
    // autosave is paused for the session anyway, so the lineage it would set is never used.
    let rebase_as = |seq: u64, compressed: bool| match autosave_paths(&app) {
        Ok(_) if recovery_held() => timing_log!("[AUTOSAVE] re-base skipped: recovery undecided"),
        Ok(paths) => rebase_after_save_inner(&state, &paths, &dest, compressed, seq),
        Err(e) => timing_log!("[AUTOSAVE] re-base skipped: {}", e),
    };
    let rebase = |seq: u64| rebase_as(seq, compressed);

    // 23.9 (audit L7): the first `.bak`/`.bak.zip` reads only the file on disk, so make it before
    // any world guard — a world-sized copy or zip no longer holds up edits. The durability mutex
    // keeps every other writer of `dest` out; every path below then finds it present (a no-op).
    if read_ws(&state).world.is_none() { return Err("No world loaded".into()); }
    if dest.exists() && existing_backup(&dest, backup_compressed).is_none() {
        let _op = ops.begin(&app, "save", "Backing up".into(),
            fs::metadata(&dest).map_or(0, |m| m.len()), false);
        make_backup_if_absent(&dest, backup_compressed)?;
    }

    // 26.5: the session's own `.emod` (the routing check above let nothing else through) is saved
    // by appending a batch, never through the WAL / in-place / full-rewrite paths below. The
    // `compressed` flag doesn't apply: the container is compressed per column already.
    // 37.N4e: Save As `.emod` from a native session: compact the session file into the new name
    // and adopt it as the user's file (a pathless recovered copy gets its home this way).
    if emod::is_emod_path(&dest) && !own_emod {
        let op = ops.begin(&app, "save", "Saving".into(), 0, false);
        let seq = emod_native::save_as_emod(&state, &dest, Some(&op))?;
        drop(op);
        timing_log!("[SAVE] emod save-as  dest={:?}  ms={}", dest, t0.elapsed().as_millis());
        rebase_as(seq, false);
        persist_overview_after_emod_save(&state, seq);
        mem::PEAKS.save_kind.store(4, std::sync::atomic::Ordering::Relaxed);
        mem::PEAKS.save_ms.record(t0.elapsed().as_millis() as u64);
        return Ok(None);
    }
    if emod::is_emod_path(&dest) {
        let op = ops.begin(&app, "save", "Saving".into(), read_ws(&state).dirty[Horizon::Disk].chunks.len() as u64, false);
        // 37.N4b: a native session's autosave meta moves to the saved state inside the save (not
        // while a crash autosave awaits a decision: that meta must survive, 21.5).
        let autosave = autosave_paths(&app).ok().filter(|_| !recovery_held());
        let saved = emod::save_in_place_with(&state, &dest, Some(&op), autosave.as_ref())?;
        drop(op);
        timing_log!("[SAVE] emod append  columns={}  header={}  creatures={}  trailer={}  appended={}B  compacted={:?}  dest={:?}",
            saved.columns, saved.header, saved.creatures, saved.trailer, saved.appended, saved.compacted, dest);
        // 26.6: the commit just made becomes the autosave base (an Emod lineage).
        rebase_as(saved.seq, false);
        persist_overview_after_emod_save(&state, saved.seq);
        mem::PEAKS.save_kind.store(4, std::sync::atomic::Ordering::Relaxed);
        mem::PEAKS.save_ms.record(t0.elapsed().as_millis() as u64);
        return Ok(None);
    }

    // Fast path: rewrite only what changed since this file was last written (audit C2 Stage 4). It
    // declines — falling through to the full write below — for a compressed target, an unknown or
    // stale on-disk image, an externally modified destination, or a dirty set too large to be worth
    // patching. Declining never touches the destination.
    if !compressed {
        if let Some(IncrementalSaved { seq, warning }) = try_incremental_save_seq(&state, &path, backup_compressed)? {
            write_ws(&state).emod = None; // the session now belongs to this `.eden`
            rebase(seq);
            persist_overview_after_save(&state, &dest, seq);
            mem::PEAKS.save_kind.store(1, std::sync::atomic::Ordering::Relaxed);
            mem::PEAKS.save_ms.record(t0.elapsed().as_millis() as u64);
            return Ok(warning);
        }
    }

    // A full write supersedes any redo log for this destination: once the rename publishes a whole,
    // self-consistent file, an older log's spans could only *revert* the chunks they cover. So the
    // log goes *before* publishing (29.4 / audit C-03): deleting it afterwards left a window, and a
    // silently failed delete left it for good, in which the next open rolled the new file back.
    // A log that can neither be deleted nor neutralised stops the save with nothing written.
    retire_wal(&dest).map_err(|e| format!("{e} Nothing was saved; try again in a moment."))?;

    let (seq_at_capture, op, snapshot) = {
        let ws = read_ws(&state);
        let world = ws.world.as_ref().ok_or("No world loaded")?;
        let seq = ws.dirty.seq;
        mem::PEAKS.save_bytes.record(world.bytes.len() as u64);
        let op = ops.begin(
            &app, "save",
            if compressed { "Saving (compressed)".into() } else { "Saving".into() },
            world.bytes.len() as u64, false,
        );
        let shared = if ws.temp_shared { ws.temp_path.as_deref() } else { None };
        let mut snapshot = None;
        if compressed {
            // 23.9: snapshot under the guard, deflate after it (below); deflate under it only when
            // there's nothing to snapshot from. The snapshot is the temp, so a rewritten trailer
            // (27.0b) is captured here too and replaces the snapshot's tail in the deflate.
            op.step(0, "Snapshotting")?;
            snapshot = shared.and_then(|t| snapshot_shared_temp(world, t)).map(|snap| {
                let tail = world.tail_rewritten().then(|| (world.trailer_start, world.file_tail().into_owned()));
                (snap, tail)
            });
            if snapshot.is_none() { save_world_compressed(world, &path, backup_compressed, Some(&op))? }
        } else {
            save_world_progress(world, &path, backup_compressed, Some(&op), shared)?
        }
        (seq, op, snapshot)
    };
    if let Some((snap, tail)) = snapshot {
        use std::io::Read as _;
        let f = fs::File::open(&snap.0).map_err(|e| format!("Failed to read save snapshot: {e}"))?;
        let len = f.metadata().map_err(|e| format!("Failed to read save snapshot: {e}"))?.len();
        match tail {
            None => write_zip_atomic(&mut &f, len, &path, Some(&op))?,
            Some((at, tail)) => {
                let total = at + tail.len() as u64;
                write_zip_atomic(&mut (&f).take(at).chain(&tail[..]), total, &path, Some(&op))?
            }
        }
    }
    drop(op);
    let r = record_full_write(&state, &dest, compressed, seq_at_capture);
    if r.is_ok() {
        write_ws(&state).emod = None; // Save As `.eden` from an `.emod` session leaves `.emod` mode
        rebase(seq_at_capture);
        if !compressed { persist_overview_after_save(&state, &dest, seq_at_capture); }
    }
    mem::PEAKS.save_kind.store(if compressed { 3 } else { 2 }, std::sync::atomic::Ordering::Relaxed);
    mem::PEAKS.save_ms.record(t0.elapsed().as_millis() as u64);
    r.map(|()| None)
}

/// The identity under which the open world's overview raster may be persisted when the world is
/// closed or replaced (18.15): no chunk changed since the last load or save, and that load/save was
/// an uncompressed file we know. The caller re-checks it against the file once the guard is gone.
fn overview_persist_candidate(ws: &WorldState) -> Option<FileIdentity> {
    if !ws.dirty[Horizon::Disk].chunks.is_empty() { return None; }
    ws.disk_image.as_ref().filter(|d| !d.compressed).map(DiskImage::identity)
        // 31.7: an unedited zip world (`Horizon::Load` is monotone: any chunk edit, even undone, disqualifies).
        .or_else(|| ws.zip_identity.clone().filter(|_| ws.disk_image.is_none() && ws.dirty[Horizon::Load].chunks.is_empty()))
        // An unedited `.emod` session (26.4): its raster is keyed on the `.emod` itself.
        .or_else(|| ws.emod.as_ref().map(|e| e.file_identity.clone()))
}

/// Persist the raster of a world being closed or switched away from, if `id` still names the file
/// on disk and the raster learned anything since it was loaded or last persisted.
fn persist_overview_on_close(world: Option<&LoadedWorld>, id: Option<FileIdentity>) {
    let (Some(w), Some(id), Some(dir)) = (world, id, overview::store_dir()) else { return };
    if id.check() != BaseStatus::Ok { return; }
    if let Some(job) = overview::PersistJob::capture(w, &id, false) { job.spawn_write(dir); }
}

/// After a successful uncompressed save: persist the raster under the file's new identity. Seq-gated
/// like `record_full_write` — if anything was edited since the save captured the world, the file no
/// longer equals the world and nothing is written.
fn persist_overview_after_save(state: &AppState, dest: &std::path::Path, seq: u64) {
    let Some(dir) = overview::store_dir() else { return };
    if let Some(job) = overview_job_after_save(state, dest, seq) { job.spawn_write(dir); }
}

/// `persist_overview_after_save` for an `.emod` session (26.5): the raster is keyed on the `.emod`'s
/// identity as re-based by the save, under the same seq gate.
fn persist_overview_after_emod_save(state: &AppState, seq: u64) {
    let Some(dir) = overview::store_dir() else { return };
    let job = {
        let ws = read_ws(state);
        if ws.dirty.seq != seq || !ws.dirty[Horizon::Disk].chunks.is_empty() { return; }
        let (Some(w), Some(e)) = (ws.world.as_ref(), ws.emod.as_ref()) else { return };
        overview::PersistJob::capture(w, &e.file_identity, true)
    };
    if let Some(job) = job { job.spawn_write(dir); }
}

fn overview_job_after_save(state: &AppState, dest: &std::path::Path, seq: u64) -> Option<overview::PersistJob> {
    let ws = read_ws(state);
    if ws.dirty.seq != seq || !ws.dirty[Horizon::Disk].chunks.is_empty() { return None; }
    let di = ws.disk_image.as_ref().filter(|d| !d.compressed && d.path == dest)?;
    overview::PersistJob::capture(ws.world.as_ref()?, &di.identity(), true)
}

/// Release the currently loaded world and everything tied to it — the mmap, clipboard, and the
/// undo/redo stacks (up to 256 MB) — and delete its staged temp file. Without this, closing a
/// world in the UI left all of that resident in the backend until the next `load_world`.
/// World-independent state (texture pack, Eden.eden template) is intentionally left loaded.
#[tauri::command(async)]
fn close_world(state: tauri::State<'_, AppState>) {
    close_world_inner(&state)
}

fn close_world_inner(state: &AppState) {
    let _durable = durability_lock(); // same reason as `load_world` (21.3 / audit L5)
    let (old_world, old_temp, old_persist) = {
        let _clip = clipboard_exclusive(); // 23.8: not mid-transform
        let s = write_ws(state).install_world(None, Provenance::default());
        (s.old_world, s.old_temp, s.old_persist)
    };
    persist_overview_on_close(old_world.as_ref(), old_persist);
    drop(old_world); // release the mmap before deleting its backing temp file
    if let Some(p) = old_temp { let _ = fs::remove_file(&p); }
    mem::relieve_allocator(); // 31.3
}

/// Best-effort cleanup on quit (23.10, audit L8): persist the overview raster (synchronously — a
/// spawned writer would die with the process), release the mapping, delete the staged temp (which is
/// world-sized on Windows and otherwise leaked until the next launch's `sweep_stale_temps`). Never
/// blocks the quit: a save/load holding the durability mutex, or any world guard still held, skips
/// it entirely and the next launch's sweep reclaims the temp as before.
fn exit_cleanup(state: &AppState, overview_dir: Option<&std::path::Path>) {
    // Before the durability try-lock: a quit mid-load finds that lock held and returns early below,
    // which is exactly when a world-sized staging temp is on disk (audit P-10).
    remove_staging_temp();
    let _durable = match DURABILITY.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            timing_log!("[EXIT] cleanup skipped: a save or load is running");
            return;
        }
    };
    let (world, temp, persist) = {
        let mut ws = match state.try_write() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                timing_log!("[EXIT] cleanup skipped: the world guard is held");
                return;
            }
        };
        let persist = overview_persist_candidate(&ws);
        ws.temp_shared = false;
        (ws.world.take(), ws.temp_path.take(), persist)
    };
    if let (Some(w), Some(id), Some(dir)) = (world.as_ref(), persist, overview_dir) {
        if id.check() == BaseStatus::Ok {
            if let Some(job) = overview::PersistJob::capture(w, &id, false) {
                if let Err(e) = job.write(dir) { timing_log!("[EXIT] overview persist failed: {e}"); }
            }
        }
    }
    drop(world); // release the mmap before deleting its backing temp file (Windows refuses otherwise)
    if let Some(p) = temp { let _ = fs::remove_file(&p); }
}

// ── Autosave / crash recovery (audit C2 Stage 3; re-based on the saved file in 18.9) ─────────
//
// Sidecars in `<app_data_dir>`, not the user's save file:
//   - `autosave.journal` — an append-only `journal::JournalWriter` stream of the chunk (+header)
//     spans that differ from the lineage's **base image**, compressed per-record. Ticks normally just
//     append; periodically (or on a lineage's first tick) the whole journal is rewritten — see
//     `autosave_world_inner`.
//   - The base image the journal replays onto (`AutosaveBase`, 18.9):
//       * **Source** — the user's world file itself, as last loaded or saved by us, pinned by a
//         `FileIdentity` (path, len, mtime, file id). No copy at all. Every uncompressed save
//         re-bases onto the file it just wrote (`rebase_after_save_inner`), so the journal only
//         ever holds edits since the last save. Recovery refuses if the file moved or changed.
//       * **Emod** (26.6) — an `.emod` session's file at its last COMMIT (`emod::EmodBase`). The
//         journal's offsets are into the own-format export of that state, which re-exporting
//         reproduces. Re-based by every in-place `.emod` save. Recovery is in place while the
//         file's last COMMIT is still the base, and an unsaved copy (rebuilt from the file's
//         append-only prefix) when another writer appended since; anything else refuses.
//       * **Clone** — `autosave.base.eden`, a clone of the staged temp (O(1) on APFS, a real copy
//         elsewhere). The fallback when the world has no known on-disk twin: zip loads, recovered
//         Clone sessions, compressed saves, a source file someone else wrote. ⚠️ The temp is **not**
//         a pristine as-loaded image (the world is mapped MAP_SHARED over it), so the clone can catch
//         a chunk mid-edit; what makes it sound is ordering — see step 0 of `autosave_world_inner`.
//   - `autosave.meta.json` — `AutosaveInfo`, written *last* (atomically) so its existence at next
//     launch means a tick's journal (and, for Clone, base) are already fully durable. Format 2 names
//     the base kind; format 1 (always Clone) is still read.
//   - `autosave.eden` — the pre-Stage-3 legacy format (one full-world copy per tick). No longer
//     written, but still recognised by `get_autosave_info`/`discard_autosave` so an autosave left
//     over from before this change is still offered for recovery (via the ordinary `load_world`
//     path) and still gets cleaned up.
//
// Written on a frontend timer while a world is loaded and dirty. A real Save/Save As re-bases the
// lineage in the backend (the frontend no longer discards after a save); close and a declined
// recovery prompt discard. If `autosave.meta.json` still exists at next launch, the previous session
// ended without a clean save (crash, force-quit, or forgot to save) and the frontend offers to
// recover it via `load_autosave` (formats 1–2; a format-0 meta offers nothing).
//
// **Durability mutex** (`DURABILITY`, 18.9 phase 0): save, autosave, discard and recovery all run
// under read guards or none, so without it a tick could interleave with a save's re-base and
// resurrect a lineage whose files were just deleted (plan §1.1). Lock order is always durability →
// world guard, never the reverse; readers and edits never take it. `lineage_gen` is the second
// line of defence, for tests (which call the `_inner` functions without it). Load and close take it
// too (21.3), so a world swap can't land between a save's guard drop and its re-base.

/// Serialises the autosave/save file lifecycle — see the module comment above. A plain static
/// rather than managed state so the `_inner` functions stay callable from tests without it (they
/// never take it; only the Tauri commands do).
static DURABILITY: Mutex<()> = Mutex::new(());

fn durability_lock() -> std::sync::MutexGuard<'static, ()> {
    DURABILITY.lock().unwrap_or_else(|p| p.into_inner())
}

/// Set while a crash autosave found at startup is undecided (21.5, audit L4). The prompt's "Not
/// now" promises the autosave is re-offered next launch, but every path that writes or clears the
/// sidecars would destroy it: an autosave tick's fresh lineage, a save's re-base, a close's discard.
/// While this is set those paths leave the sidecar files alone, so autosave is paused for the
/// session. Set by `get_autosave_info` when it offers one; cleared only by a decision: a successful
/// `load_autosave` or `discard_autosave(decided: true)`. The commands check it; the `_inner` functions don't.
static RECOVERY_HOLD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn recovery_held() -> bool {
    RECOVERY_HOLD.load(std::sync::atomic::Ordering::SeqCst)
}

fn set_recovery_hold(held: bool) {
    RECOVERY_HOLD.store(held, std::sync::atomic::Ordering::SeqCst);
}

#[derive(Serialize, serde::Deserialize, Clone)]
struct AutosaveInfo {
    world_name: String,
    source_path: Option<String>,
    timestamp: u64, // unix seconds
    /// 0 = legacy single-file autosave (`autosave.eden`); 1 = base+journal (`autosave.base.eden` +
    /// `autosave.journal`); 2 = journal + `base` naming its base image (18.9). Absent in metadata
    /// written before this field existed — `serde(default)` reads that back as 0, which is exactly
    /// the legacy format it describes. An older build rejects 2 and leaves the sidecar alone.
    #[serde(default)]
    format: u32,
    /// The journal's own `base_id`, duplicated here so `load_autosave` can refuse to replay a
    /// journal that doesn't actually belong to this lineage (formats 1–2).
    #[serde(default)]
    base_id: [u8; 16],
    /// Format 2: which image the journal replays onto. `None` for format 1.
    #[serde(default)]
    base: Option<AutosaveBase>,
    /// Computed by `get_autosave_info` for the Recovery modal, never meaningful on disk: whether a
    /// Source base still matches (`Ok` for a Clone base). `None` for format 1.
    #[serde(default)]
    base_status: Option<BaseStatus>,
    /// Format 3 (37.N4b): the native session file this autosave is. `base` is `None` then.
    #[serde(default)]
    session: Option<SessionBase>,
}

/// The current autosave format for a native `.emod` session (37.N4b). Formats 1–2 stay for every
/// other session.
const AUTOSAVE_FORMAT_SESSION: u32 = 3;

struct AutosavePaths {
    /// Legacy pre-Stage-3 single-file autosave (format 0). Never written and no longer recoverable;
    /// only deleted, so an old sidecar doesn't linger forever.
    legacy_data: std::path::PathBuf,
    meta: std::path::PathBuf,
    base: std::path::PathBuf,
    journal: std::path::PathBuf,
}

/// Pure path arithmetic, factored out of `autosave_paths` so it's callable from tests without a
/// `tauri::AppHandle` — mirrors the `_inner` convention used for `save_world_inner`/etc.
fn autosave_paths_at(dir: &std::path::Path) -> AutosavePaths {
    AutosavePaths {
        legacy_data: dir.join("autosave.eden"),
        meta: dir.join("autosave.meta.json"),
        base: dir.join("autosave.base.eden"),
        journal: dir.join("autosave.journal"),
    }
}

fn autosave_paths(app: &tauri::AppHandle) -> Result<AutosavePaths, String> {
    use tauri::Manager;
    let base = app.path().app_data_dir().map_err(|e| format!("Failed to resolve app data dir: {e}"))?;
    fs::create_dir_all(&base).map_err(|e| format!("Failed to create app data dir: {e}"))?;
    // 21.14: claimed once per process (shared slot if free/stale, else our own instance-<pid> dir).
    let dir = AUTOSAVE_DIR.get_or_init(|| claim_autosave_dir(&base, std::process::id(), &pid_alive));
    Ok(autosave_paths_at(dir))
}

/// Below this many bytes' worth of journal already on disk, an autosave tick just appends. Above
/// it (or when the tick's own pending chunks alone would already cross a quarter of the world's
/// size), the journal is rewritten from scratch from `Horizon::Base` instead — bounds both the
/// journal's own on-disk growth and the cost of any single append.
const AUTOSAVE_COMPACT_MIN_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;

/// Not cryptographic — this id only has to distinguish "this session's base image" from a stale
/// one left by a previous session, which nanosecond-resolution wall time plus the OS pid already
/// does far more than well enough. Avoids pulling in a `rand` dependency for a sanity-check field.
fn random_base_id() -> [u8; 16] {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id() as u128;
    (nanos ^ pid.rotate_left(64) ^ pid.wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes()
}

/// One tick's worth of journal records, borrowed straight out of the world mapping:
/// `(file_off, cx, cy, bytes)`. ⚠️ These are **borrows, not copies** — that is the whole point of
/// P-1 (see `autosave_world_inner`), so every writer below must be callable while the read guard
/// that produced them is still held.
type JournalSpans<'a> = [(u64, i32, i32, &'a [u8])];
/// A tick's tail record (27.0b): `(trailer_start, the trailer as the world saves it)`.
type JournalTail<'a> = Option<(u64, &'a [u8])>;

/// Shared record-emitting body of `write_fresh_journal`/`append_journal`. Reports progress against
/// `op` as it goes: `LongOpHandle::step` also stamps the working-set access clock, which matters
/// here because a world-sized tick can hold the read guard for minutes with no other lock traffic.
fn append_journal_records<W: std::io::Write>(
    writer: &mut journal::JournalWriter<W>,
    header: Option<&[u8]>,
    tail: JournalTail<'_>,
    spans: &JournalSpans<'_>,
    op: Option<&LongOpHandle>,
) -> Result<(), String> {
    let mut done: u64 = 0;
    if let Some((off, t)) = tail {
        writer.append_tail(off, t).map_err(|e| format!("Failed to append autosave journal trailer: {e}"))?;
        done += t.len() as u64;
    }
    if let Some(h) = header {
        writer.append_span(0, journal::HEADER_SPAN.0, journal::HEADER_SPAN.1, h)
            .map_err(|e| format!("Failed to append autosave journal header span: {e}"))?;
        done += h.len() as u64;
    }
    for (off, cx, cy, bytes) in spans {
        writer.append_span(*off, *cx, *cy, bytes)
            .map_err(|e| format!("Failed to append autosave journal span: {e}"))?;
        done += bytes.len() as u64;
        if let Some(op) = op { op.step(done, "")?; }
    }
    Ok(())
}

/// Write a brand-new journal (first tick of a session, or a compaction) atomically: build it as
/// `<journal>.tmp`, fsync, then rename over the destination. Without this, a crash partway through
/// a *compacting* rewrite (which truncates the file before it has written anything back) could
/// leave `autosave.journal` shorter than what it replaced — losing history a plain append's
/// truncation-tolerant replay was never at risk of losing in the first place.
fn write_fresh_journal(
    path: &std::path::Path,
    base_len: u64,
    base_id: [u8; 16],
    header: Option<&[u8]>,
    tail: JournalTail<'_>,
    spans: &JournalSpans<'_>,
    op: Option<&LongOpHandle>,
) -> Result<(), String> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    let written = (|| -> Result<(), String> {
        let file = fs::File::create(&tmp).map_err(|e| format!("Failed to create autosave journal: {e}"))?;
        // `FLAG_TAIL` on every autosave journal: a later tick may append a tail record to it, and
        // the flag only has to be a superset of what the journal holds (27.0b).
        let hdr = journal::JournalHeader::new(true, base_len, base_id).with_tail();
        let mut writer = journal::JournalWriter::create_with(file, hdr)
            .map_err(|e| format!("Failed to write autosave journal header: {e}"))?;
        append_journal_records(&mut writer, header, tail, spans, op)?;
        writer.flush().map_err(|e| format!("Failed to flush autosave journal: {e}"))?;
        writer.get_mut().sync_all().map_err(|e| format!("Failed to fsync autosave journal: {e}"))
    })();
    if let Err(e) = written {
        // Never leave a half-built `.tmp` behind — the next compaction would overwrite it anyway,
        // but on a failing volume it is world-sized garbage sitting in the app data dir.
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    publish(&tmp, path, "finalize autosave journal")
}

/// Append to an existing journal in place. Safe to leave torn on a crash mid-write — that's the
/// whole point of the journal's truncation-tolerant replay (see `journal::replay_each`) — so this
/// doesn't need the create-temp-then-rename treatment `write_fresh_journal` needs.
fn append_journal(
    path: &std::path::Path,
    header: Option<&[u8]>,
    tail: JournalTail<'_>,
    spans: &JournalSpans<'_>,
    op: Option<&LongOpHandle>,
) -> Result<(), String> {
    let file = fs::OpenOptions::new().append(true).open(path)
        .map_err(|e| format!("Failed to open autosave journal: {e}"))?;
    let mut writer = journal::JournalWriter::resume(file, true);
    append_journal_records(&mut writer, header, tail, spans, op)?;
    writer.flush().map_err(|e| format!("Failed to flush autosave journal: {e}"))?;
    writer.get_mut().sync_all().map_err(|e| format!("Failed to fsync autosave journal: {e}"))
}

/// Span bytes above which an autosave tick announces itself through `LongOps`. Below it the tick is
/// sub-second and an overlay every few minutes would be pure noise; above it the tick holds the read
/// guard long enough to visibly block editing (see `autosave_world_inner`), and an unexplained
/// freeze is worse than a progress bar. 64 MB is roughly 2–3 s of level-6 deflate.
const AUTOSAVE_PROGRESS_MIN_BYTES: u64 = 64 * 1024 * 1024;

/// What `autosave_world_inner` needs to open a `LongOpHandle` *after* it knows how big the tick is.
/// `None` in tests, which have no `tauri::AppHandle` — the same reason this whole `_inner` exists.
type AutosaveProgress<'a> = Option<(&'a tauri::AppHandle, &'a LongOps)>;

/// Record that the journal now contains everything that was owed to it as of `seq_at_capture`, and
/// that `lineage` is this session's autosave lineage. The twin of `record_full_write` for the
/// autosave journal, and deliberately the same shape — both flush paths capture their work under a
/// **read** guard, release it (a `std::sync::RwLock` is neither upgradable nor reentrant), and so
/// must both prove nothing interleaved before discharging anything.
///
/// ⚠️ **Nothing at all** happens if `lineage_gen` moved since the tick captured `gen_at_start`: a
/// save re-based, a discard deleted the files, or a load/close/recovery swapped the world. The
/// tick's journal then belongs to a lineage that no longer exists, and recording it would point
/// the next tick at deleted files (18.9 phase 0; the X-1 race of plan §1.1).
///
/// ⚠️ Otherwise the lineage is recorded **unconditionally**, outside the `seq` check: it records
/// which base on disk this session's journal belongs to, not which edits were flushed. Gating it
/// would make the next tick establish a new lineage — for a Clone, re-copying a multi-GB base.
///
/// ⚠️ The dirty clear is gated. A `seq` that moved means an edit landed after the capture, so
/// **nothing** is cleared and the sets stay over-approximate: the next tick re-appends a handful
/// of already-journalled chunks, which costs a few KB. Clearing one that wasn't written would drop
/// that edit from crash recovery silently. This replaced a retain-by-written-coords discharge that
/// had exactly that hole for any chunk re-dirtied during the I/O window — the same hole
/// `try_incremental_save` was fixed for in audit C2 Stage 4. Over-
/// approximate is free; under-approximate is data loss.
fn discharge_autosave_journal(state: &AppState, gen_at_start: u64, lineage: AutosaveLineage, seq_at_capture: u64) {
    let mut ws = write_ws(state);
    if ws.lineage_gen != gen_at_start { return; }
    ws.autosave = Some(AutosaveLineage { journal_written: true, ..lineage });
    if ws.dirty.seq != seq_at_capture { return; }
    ws.dirty[Horizon::Journal].discharge();
}

/// Write `autosave.meta.json` via a synced temp + rename, so a crash or power loss can't leave a torn meta
/// (which `get_autosave_info` would fail to parse, hiding a perfectly good journal).
fn write_autosave_meta(path: &std::path::Path, info: &AutosaveInfo) -> Result<(), String> {
    let json = serde_json::to_string(info).map_err(|e| format!("Failed to serialize autosave meta: {e}"))?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    let write = || -> std::io::Result<()> {
        use std::io::Write;
        let mut f = fs::File::create(&tmp)?;
        f.write_all(json.as_bytes())?;
        f.sync_all() // data durable before the rename is: no empty meta after a power loss
    };
    write().map_err(|e| { let _ = fs::remove_file(&tmp); format!("Failed to write autosave meta: {e}") })?;
    publish(&tmp, path, "write autosave meta")
}

/// Core of `autosave_world`, factored out so it's callable from tests with a bare `AppState` and a
/// plain directory instead of a `tauri::AppHandle` (mirrors the `_inner` convention used elsewhere
/// in this file). See the module doc above for the lineage model and guard discipline.
fn autosave_world_inner(
    state: &AppState,
    paths: &AutosavePaths,
    source_path: Option<String>,
    progress: AutosaveProgress<'_>,
) -> Result<(), String> {
    // 37.N4b: a native `.emod` session's autosave is its session file (format 3, no journal).
    if read_ws(state).is_native() {
        return autosave_native_tick(state, paths, source_path);
    }
    let t0 = std::time::Instant::now(); // 18.0 `autosave_*` counters
    // A native session's file the current meta names (another world's, 37.N4b): read before step
    // 0, which may delete the meta, and deleted once this tick's meta replaces it.
    let superseded = meta_session_file(paths);
    // ── Step 0: pick this tick's lineage (and, for a new Clone, establish its base image) BEFORE
    // step 1 captures the tick's spans.
    //
    // Source: the recorded base must still be the file on disk (one `metadata()`), else fall back
    // to a Clone. A `None` lineage becomes Source when the world has an uncompressed `DiskImage`
    // that still matches its file: `Horizon::Base` is only ever cleared together with that image being
    // (re-)established (load, or a seq-clean save's re-base), so it covers every chunk where the
    // world differs from that file.
    //
    // Clone: the world is mapped MAP_SHARED over the staged temp, so an edit landing while
    // `stage_copy` runs can be cloned into the base half-old and half-new (page granularity); under
    // MAP_PRIVATE the temp is simply stale. Cloning *first* is what makes both harmless: a Clone
    // compacts from `dirty[Horizon::Load]` (chunks and header), which are monotone for the session
    // (`mark_*` only insert; the only reset is `clear_all` on load/close). So every byte where the
    // base differs from the as-loaded image was written by an edit that called `mark_*` before
    // releasing its write guard — hence it is already in `Horizon::Load` when step 1's read guard
    // captures spans, ends up in `spans`, and is fully overwritten on replay. Reversing this order
    // would let an edit slip between capture and clone, landing in the base while being absent from
    // that tick's journal: a silently torn chunk that still loads. No guard is held across the I/O.
    let (gen_at_start, current, disk_ident, emod_ident, base_temp_path, trailer_start) = {
        let ws = read_ws(state);
        let world = ws.world.as_ref().ok_or("No world loaded")?;
        (
            ws.lineage_gen,
            ws.autosave.clone(),
            ws.disk_image.as_ref().filter(|d| !d.compressed).map(DiskImage::identity),
            // 26.6: an `.emod` session's base is its file at the last COMMIT (load or our save) —
            // `Horizon::Base` is cleared only together with that state being established, exactly as
            // for a `DiskImage`.
            ws.emod.as_ref().and_then(emod::EmodSession::autosave_base),
            ws.temp_path.clone(),
            world.trailer_start,
        )
    };
    // A Source base must be a UTF-8 path (the meta stores it as JSON) holding the world's whole head.
    // Its length is the head plus whatever trailer it was last saved with (27.0b), which needn't be
    // the temp's: the journal records the base's own length, and a tail record replays the rest.
    let source_usable = |id: &FileIdentity| {
        id.len >= trailer_start && id.path.to_str().is_some() && id.check() == BaseStatus::Ok
    };
    // An `.emod` base: the file untouched since that commit (one `metadata()`; anything else —
    // Emod saving meanwhile — falls back to a clone, like a changed Source).
    let emod_usable = |b: &emod::EmodBase| b.file.path.to_str().is_some() && b.file.check() == BaseStatus::Ok;
    let kept = match current {
        Some(l) => match &l.base {
            AutosaveBase::Source(id) if !source_usable(id) => {
                timing_log!("[AUTOSAVE] source base {:?} changed or missing; falling back to a clone", id.path);
                None
            }
            AutosaveBase::Emod(b) if !emod_usable(b) => {
                timing_log!("[AUTOSAVE] emod base {:?} changed or missing; falling back to a clone", b.file.path);
                None
            }
            // A native session's lineage never outlives its world (load/close/recovery reset it).
            AutosaveBase::Session(_) => None,
            _ => Some(l),
        },
        None => disk_ident.filter(|id| source_usable(id)).map(AutosaveBase::Source)
            .or_else(|| emod_ident.filter(|b| emod_usable(b)).map(AutosaveBase::Emod))
            .map(|base| AutosaveLineage { base_id: random_base_id(), base, journal_written: false }),
    };
    let lineage = match kept {
        Some(l) => l,
        None => {
            let temp_path = base_temp_path.ok_or("No staged world file to autosave from")?;
            // Never leave a meta on disk that describes the base about to be overwritten: a crash
            // mid-copy would otherwise replay an old journal onto a half-new base.
            let _ = fs::remove_file(&paths.meta);
            let _ = fs::remove_file(&paths.base); // stage_copy's clonefile fails if the destination exists
            stage_copy(&temp_path, &paths.base).map_err(|e| format!("Failed to stage autosave base: {e}"))?;
            AutosaveLineage { base_id: random_base_id(), base: AutosaveBase::Clone, journal_written: false }
        }
    };
    let is_clone = lineage.base == AutosaveBase::Clone;

    // ── Steps 1–3: ONE read guard, held across the whole journal write (audit P-1).
    //
    // Spans are **borrowed straight out of the mapping**, never copied. The copying form this
    // replaced allocated an uncompressed `Vec<u8>` per dirty chunk — and on a compact tick of a
    // Clone lineage the coord set is `Horizon::Load`, monotone for the session, so after a ⌘A + Fill
    // that is every chunk in the world (~11.8 GB on a 90k-chunk one). A failed `Vec` allocation
    // calls `handle_alloc_error`, which *aborts*: on Windows, where a multi-GB transient must come
    // out of commit charge rather than being absorbed by compressed memory, that is the editor
    // vanishing mid-session on a timer. `try_incremental_save` rejects the same shape for the same
    // reason, and is right.
    //
    // Read guards are shared, so rendering/panning/hovering and the 3D pane keep working for the
    // duration exactly as they do during a save (audit C1/C3); only edits, which need the write
    // guard, are excluded. Holding it is also what lets step 4 discharge with a plain `seq`
    // comparison instead of a retain — see `discharge_autosave_journal`.
    let journal_len_on_disk = if lineage.journal_written {
        fs::metadata(&paths.journal).map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };

    let tick = {
        let ws = read_ws(state);
        // A load/close/save/discard landed since step 0: this tick's lineage no longer exists.
        if ws.lineage_gen != gen_at_start { return Ok(()); }
        let world = ws.world.as_ref().ok_or("No world loaded")?;
        // The base image's own length — what recovery stages and checks the journal against. A
        // Clone is a copy of the temp (whose length never changes); a Source or Emod base is the
        // file as last loaded or saved, whose trailer may differ in length from the temp's (27.0b).
        let base_len = match &lineage.base {
            AutosaveBase::Clone => world.bytes.len() as u64,
            AutosaveBase::Source(id) => id.len,
            AutosaveBase::Emod(_) => ws.emod.as_ref().map_or(world.bytes.len() as u64, |e| e.export_len),
            AutosaveBase::Session(_) => unreachable!("step 0 never keeps a session lineage"),
        };
        let seq_at_capture = ws.dirty.seq;

        let dirty_now = dirty_bytes(world, &ws.dirty[Horizon::Journal].chunks);
        let compact_threshold = (world.bytes.len() as u64 / 10).max(AUTOSAVE_COMPACT_MIN_JOURNAL_BYTES);
        let compact = !lineage.journal_written
            || dirty_now > world.bytes.len() as u64 / 4
            || journal_len_on_disk > compact_threshold;

        // Compaction rewrites the journal from everything that differs from the base: since the
        // load for a Clone, since the last save for a Source or Emod base (the P-1b fix).
        //
        // The trailer (27.0b) follows the same horizons, except that a Clone compares against the
        // temp's own tail, which is stale exactly when the model is touched (`tail_rewritten`) —
        // `Load`'s trailer flag would miss sidecars adopted on load, which deliberately don't set
        // it (`Horizon::ADOPTED`).
        let horizon = &ws.dirty[if !compact { Horizon::Journal } else if is_clone { Horizon::Load } else { Horizon::Base }];
        let trailer_dirty = if compact && is_clone { world.tail_rewritten() } else { horizon.trailer };
        let (set, header_dirty) = (&horizon.chunks, horizon.header);
        let file_tail = world.file_tail();
        // Never a tail the replay would refuse (only an opaque trailer can be that big, and an
        // opaque one is never owed).
        let tail: JournalTail<'_> = (trailer_dirty && file_tail.len() <= journal::MAX_TAIL_LEN)
            .then(|| (world.trailer_start, &*file_tail));

        // One record per run of dirty bands (18.13), clamped to `chunk_range` — never
        // `bytes.len()`: a chunk's real span can be shorter than `chunk_size` (see "Per-chunk
        // spans"), and journalling the nominal window would capture a neighbour's bytes and replay
        // them over it.
        let spans = dirty_spans(world, set);
        let mut total_bytes: u64 = spans.iter().map(|s| s.3.len() as u64).sum();
        let header: Option<&[u8]> = if header_dirty && world.bytes.len() >= 192 {
            total_bytes += 192;
            Some(&world.bytes[0..192])
        } else {
            None
        };

        if let Some((_, t)) = tail { total_bytes += t.len() as u64; }

        if spans.is_empty() && header.is_none() && tail.is_none() && (lineage.journal_written || !is_clone) {
            // Nothing pending — matches the frontend's own dirty-gating, but a defensive no-op here
            // means a stray call can never create an empty journal or an unnecessary meta rewrite.
            // The Clone term is load-bearing: a tick that just cloned a base in step 0 must always
            // go on to write the journal and meta that make it recoverable. A Source lineage with
            // nothing to say just waits (the world *is* its base).
            None
        } else {
            // Only a tick big enough to visibly block editing announces itself; an overlay on every
            // ordinary few-chunk tick would be noise. `step` also stamps the working-set access
            // clock, so a long tick can't be mistaken for idleness by the Windows trimmer.
            let op = progress.filter(|_| total_bytes >= AUTOSAVE_PROGRESS_MIN_BYTES)
                .map(|(app, ops)| ops.begin(app, "autosave", "Autosaving".into(), total_bytes, false));

            if compact {
                write_fresh_journal(&paths.journal, base_len, lineage.base_id, header, tail, &spans, op.as_ref())?;
            } else {
                append_journal(&paths.journal, header, tail, &spans, op.as_ref())?;
            }
            let kind = match lineage.base {
                AutosaveBase::Clone => "clone",
                AutosaveBase::Source(_) => "source",
                AutosaveBase::Emod(_) => "emod",
                AutosaveBase::Session(_) => "session",
            };
            timing_log!("[SAVE] autosave  base={}  compact={}  spans={}  bytes={}", kind, compact, spans.len(), total_bytes);
            mem::PEAKS.autosave_bytes.record(total_bytes);
            if compact { mem::PEAKS.autosave_compactions.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
            Some((seq_at_capture, world.name.clone()))
        }
    };
    // read guard dropped here.

    let Some((seq_at_capture, world_name)) = tick else { return Ok(()) };

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    let info = AutosaveInfo {
        world_name, source_path, timestamp, format: 2, base_id: lineage.base_id,
        base: Some(lineage.base.clone()), base_status: None, session: None,
    };
    write_autosave_meta(&paths.meta, &info)?;
    // The sidecars are now fully durable. A stale legacy sidecar would otherwise shadow them, and a
    // Source lineage leaves any earlier lineage's world-sized clone unreferenced — reclaim both.
    // So does a native session's file that the replaced format-3 meta named (37.N4b).
    let _ = fs::remove_file(&paths.legacy_data);
    if !is_clone { let _ = fs::remove_file(&paths.base); }
    if let Some(f) = superseded { let _ = fs::remove_file(f); }

    // ── Step 4: write guard, strictly after the read guard above was dropped. The only window an
    // edit can land in is the small meta write just above, and `seq` covers it.
    discharge_autosave_journal(state, gen_at_start, lineage, seq_at_capture);
    mem::PEAKS.autosave_ms.record(t0.elapsed().as_millis() as u64);

    Ok(())
}

/// The session file a format-3 meta in `paths` names, if it is one of ours **in that same
/// directory** (a meta is never trusted to point anywhere else, since the file gets deleted).
fn meta_session_file(paths: &AutosavePaths) -> Option<std::path::PathBuf> {
    let info: AutosaveInfo = serde_json::from_str(&fs::read_to_string(&paths.meta).ok()?).ok()?;
    let file = info.session?.file;
    let name = file.file_name()?.to_str()?;
    (file.parent() == paths.meta.parent() && emod_native::is_session_file_name(name)).then_some(file)
}

/// The format-3 meta for `base` (37.N4b, save plan §4.1).
fn session_meta(world_name: String, source_path: Option<String>, base_id: [u8; 16], base: SessionBase) -> AutosaveInfo {
    let timestamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    AutosaveInfo {
        world_name, source_path, timestamp, format: AUTOSAVE_FORMAT_SESSION, base_id,
        base: None, base_status: None, session: Some(base),
    }
}

/// Writes a format-3 meta and clears what it replaces: a `.eden` session's journal / base / legacy
/// sidecar, and a session file an earlier meta named that isn't `live` (another world's, after a
/// load). Meta first, so a crash in between leaves the new autosave offered.
fn publish_session_meta(paths: &AutosavePaths, info: &AutosaveInfo, live: &std::path::Path) -> Result<(), String> {
    let superseded = meta_session_file(paths);
    write_autosave_meta(&paths.meta, info)?;
    let _ = fs::remove_file(&paths.journal);
    let _ = fs::remove_file(&paths.base);
    let _ = fs::remove_file(&paths.legacy_data);
    if let Some(f) = superseded.filter(|f| !emod::same_file(f, live)) {
        let _ = fs::remove_file(f);
    }
    Ok(())
}

/// The autosave tick of a native `.emod` session (37.N4b, save plan §4.2). Under the write guard,
/// [`emod_native::spill`] every pinned column into the session file (header / creatures / trailer
/// too when they changed) and read its committed length + last COMMIT; then, unguarded, write a
/// format-3 meta naming exactly that. **No journal and no base image.**
///
/// The meta only ever names a commit made *between commands* (this spill holds the write guard,
/// which no edit holds now), so the mid-edit and cap spills that land later sit past its `len`
/// and recovery cuts them: a half-finished edit is never recovered. Skipped when nothing is new
/// (no spill, and the session file still ends at the last meta's commit), when nothing is owed to
/// the user's file and no meta exists yet, and when the session file isn't in the autosave dir
/// (an app-data dir that couldn't be resolved at open: the session works but isn't recoverable).
/// The lineage is recorded and `Horizon::Journal` cleared under 18.9's `lineage_gen` / `seq` gates,
/// exactly as the journaled tick does (`discharge_autosave_journal`).
fn autosave_native_tick(state: &AppState, paths: &AutosavePaths, source_path: Option<String>) -> Result<(), String> {
    let t0 = std::time::Instant::now();
    let (gen_at_start, seq_at_capture, lineage, info, live) = {
        let mut ws = write_ws(state);
        let gen_at_start = ws.lineage_gen;
        let world = ws.world.as_mut().ok_or("No world loaded")?;
        let Some(live) = world.native.as_ref().map(|n| n.path().to_path_buf()) else { return Ok(()) };
        if live.parent() != paths.meta.parent() {
            timing_log!("[AUTOSAVE] native session file {:?} isn't in the autosave dir; not recoverable", live);
            return Ok(());
        }
        let spilled = emod_native::spill(world)
            .map_err(|e| format!("Autosave failed: VuencEdit couldn't update its working copy of the world ({e})."))?;
        emod_native::safe_point(world); // safe point 1 (37.N5b): the spill just made every column clean, so trim to the cap
        let Some((len, commit)) = world.native.as_mut().and_then(emod_native::NativeSession::committed) else { return Ok(()) };
        let world_name = world.name.clone();
        let lineage = match &ws.autosave {
            Some(l) if matches!(&l.base, AutosaveBase::Session(s) if s.file == live) => l.clone(),
            _ => AutosaveLineage {
                base_id: random_base_id(),
                base: AutosaveBase::Session(SessionBase::new(live.clone(), None, ws.emod.as_ref().and_then(emod::EmodSession::autosave_base))),
                journal_written: false,
            },
        };
        let AutosaveBase::Session(last) = &lineage.base else { unreachable!() };
        if lineage.journal_written && spilled.is_none() && last.len == len && last.commit() == commit {
            return Ok(()); // nothing new since the last meta
        }
        let owed = !ws.dirty[Horizon::Disk].is_clean();
        if !lineage.journal_written && !owed {
            return Ok(()); // the world is its file: nothing to recover yet
        }
        let base = SessionBase::new(live.clone(), Some((len, commit)), last.user.clone());
        let info = session_meta(world_name, source_path.clone(), lineage.base_id, base.clone());
        let lineage = AutosaveLineage { base: AutosaveBase::Session(base), ..lineage };
        (gen_at_start, ws.dirty.seq, lineage, info, live)
    };
    publish_session_meta(paths, &info, &live)?;
    if let Some(s) = &info.session {
        timing_log!("[SAVE] autosave  base=session  len={}  seq={}  t={}ms", s.len, s.commit_seq, t0.elapsed().as_millis());
    }
    discharge_autosave_journal(state, gen_at_start, lineage, seq_at_capture);
    mem::PEAKS.autosave_ms.record(t0.elapsed().as_millis() as u64);
    // A compaction failure never fails the tick (the session file just stays long).
    if let Err(e) = compact_session_file(state, paths, source_path, emod_native::COMPACT_MIN_DEAD) {
        timing_log!("[AUTOSAVE] session compaction skipped: {}", e);
    }
    Ok(())
}

/// Session-file compaction (37.N4d, save plan §2.3), run at the end of an autosave tick (so under
/// `DURABILITY`: no ⌘S can be copying records from the file). Plan under the write guard; build the
/// compacted file with **no lock held**; then, under the write guard, swap it in only if the session
/// file still ends at the planned commit (a mid-edit spill appended otherwise: drop it, retry next
/// tick). Then the meta names the new file (when a lineage is live; `publish_session_meta` deletes
/// the old file after the meta is down), else the old file is deleted outright unless a meta still
/// names it. A delete that fails (Windows, the verify pass still maps it) is housekeeping's.
/// Returns whether a swap happened.
fn compact_session_file(state: &AppState, paths: &AutosavePaths, source_path: Option<String>, min_dead: u64) -> Result<bool, String> {
    let plan = {
        let mut ws = write_ws(state);
        let Some(world) = ws.world.as_mut() else { return Ok(false) };
        match emod_native::plan_compaction(world, min_dead) {
            Some(p) => p,
            None => return Ok(false),
        }
    };
    emod_native::build_compaction(&plan)?;
    let mut ws = write_ws(state);
    let ws = &mut *ws;
    let Some(world) = ws.world.as_mut() else {
        emod_native::discard_compaction(&plan);
        return Ok(false);
    };
    let Some(old) = emod_native::swap_compaction(world, &plan)? else { return Ok(false) };
    let Some((len, commit)) = world.native.as_mut().and_then(emod_native::NativeSession::committed) else { return Ok(true) };
    let live = world.native.as_ref().map(|n| n.path().to_path_buf()).expect("just swapped");
    let name = world.name.clone();
    let named = old.file_name().and_then(|n| n.to_str()).is_some_and(|n| old.parent().is_some_and(|d| emod_native::meta_names(d, n)));
    let lineage = ws.autosave.as_mut().filter(|l| l.journal_written && matches!(&l.base, AutosaveBase::Session(s) if s.file == old));
    match lineage {
        Some(l) => {
            let AutosaveBase::Session(last) = &mut l.base else { unreachable!() };
            let base = SessionBase::new(live.clone(), Some((len, commit)), last.user.clone());
            match publish_session_meta(paths, &session_meta(name, source_path, l.base_id, base.clone()), &live) {
                Ok(()) => *last = base,
                Err(e) => {
                    // The meta still names the old file, which still exists: recovery works. Keep
                    // the lineage on it too; the next tick (whose live file is the new one) writes
                    // a fresh meta.
                    timing_log!("[AUTOSAVE] meta after compaction failed: {}", e);
                }
            }
        }
        None if !named => {
            let _ = fs::remove_file(&old);
        }
        None => {}
    }
    Ok(true)
}

/// ⌘S's own meta write (save plan §3.1 step 2, 37.N4b), from `emod::save_in_place`'s native
/// branch right after its spill, under the same write guard: if this session's autosave lineage
/// has a meta on disk, point it at the session file as of that spill (exactly the state being
/// saved). A crash during the save then recovers in place to it, and a crash after the save but
/// before the re-base finds nothing owed ("nothing to recover"). Best effort: a failure only
/// leaves the previous meta, which still recovers.
pub(crate) fn session_meta_at_save(ws: &mut WorldState, paths: &AutosavePaths, source_path: Option<String>) {
    let Some(world) = ws.world.as_mut() else { return };
    let Some(native) = world.native.as_mut() else { return };
    let live = native.path().to_path_buf();
    let Some(committed) = native.committed() else { return };
    let name = world.name.clone();
    let Some(lineage) = ws.autosave.as_mut().filter(|l| l.journal_written) else { return };
    let AutosaveBase::Session(last) = &mut lineage.base else { return };
    if last.file != live {
        return;
    }
    let base = SessionBase::new(live.clone(), Some(committed), last.user.clone());
    match publish_session_meta(paths, &session_meta(name, source_path, lineage.base_id, base.clone()), &live) {
        Ok(()) => *last = base,
        Err(e) => timing_log!("[AUTOSAVE] meta at save failed: {}", e),
    }
}

/// Returns whether a tick actually ran: `false` means it was skipped because a save (or another
/// durability operation) holds `DURABILITY` — the frontend then leaves its "autosaved" marker alone
/// so the next timer tick retries, rather than queueing a tick behind a multi-minute save.
#[tauri::command(async)]
fn autosave_world(
    app: tauri::AppHandle,
    ops: tauri::State<'_, LongOps>,
    source_path: Option<String>,
    state: tauri::State<'_, AppState>,
) -> Result<bool, String> {
    let _durable = match DURABILITY.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            timing_log!("[AUTOSAVE] tick skipped: a save is running");
            return Ok(false);
        }
    };
    if recovery_held() {
        timing_log!("[AUTOSAVE] tick skipped: a crash autosave is awaiting a recovery decision");
        return Ok(false);
    }
    // Save plan §6.3: the first tick that finds the session's `.emod` changed on disk (Eden CE
    // saved or compacted it) says so once, before the user meets the refusal at ⌘S.
    if let Some(message) = emod::external_change_notice(&state) {
        use tauri::Emitter;
        let _ = app.emit("emod-changed-elsewhere", message);
    }
    let paths = autosave_paths(&app)?;
    autosave_world_inner(&state, &paths, source_path, Some((&app, &ops)))?;
    Ok(true)
}

/// Re-base the autosave lineage onto the file a save just made durable (18.9 phase 2). Replaces
/// the frontend's old post-save `discard_autosave`, whose reset made the next tick re-copy the whole
/// world into a new Clone base after every save.
///
/// Runs after the destination is durable and after `record_full_write`, under `DURABILITY` (its
/// caller, `save_world`, holds it). Order matters:
/// 1. Under the write guard, remove the sidecars, **meta first** (`remove_autosave_files`) — a
///    crash between the deletes leaves nothing offered for recovery, never a meta pointing at a
///    half-deleted lineage. The file just saved holds everything they did. A native session's
///    own session file is **kept** (37.N4b: it is the world).
/// 2. Still under it: an uncompressed save becomes the new Source base (a fresh `base_id`, no
///    journal yet), an in-place `.emod` save the new Emod base (the commit it just made, as
///    `emod::save_in_place` re-based the session — 26.6), a native session's save a `Session`
///    lineage on the same session file whose user state is that commit (no meta until the next
///    tick, save plan §4.4); a compressed one leaves no lineage, so the next tick clones.
///    `lineage_gen` bumps either way, so a tick in flight can't resurrect the old lineage.
/// 3. `Horizon::Base` is cleared **only if `seq` is unchanged since the save captured the world**. If
///    it moved it stays over-approximate, which is safe: every chunk where the world now differs
///    from the saved file was edited after the capture, and every such edit marked it. The lineage
///    is set regardless — the file is a valid snapshot of the world at capture either way.
///    `Horizon::Load` is never touched (a later Clone fallback still needs it).
fn rebase_after_save_inner(
    state: &AppState,
    paths: &AutosavePaths,
    dest: &std::path::Path,
    compressed: bool,
    seq_at_capture: u64,
) {
    // `save_world`'s routing only lets the session's own `.emod` through to an `.emod` destination.
    let is_emod = emod::is_emod_path(dest);
    let identity = if compressed || is_emod {
        None
    } else {
        fs::metadata(dest).ok().map(|md| FileIdentity::of(dest, &md))
    };
    let mut ws = write_ws(state);
    // Under the guard, so the live session file read here is the one kept (37.N4b).
    remove_autosave_files(paths, ws.live_session_file());
    let base = if let Some(live) = ws.live_session_file() {
        // 37.N4b: a native session's lineage is its session file (format 3), kept across the save,
        // with the commit just made as the user file's state. No meta until the next tick.
        let user = ws.emod.as_ref().and_then(emod::EmodSession::autosave_base);
        Some(AutosaveBase::Session(SessionBase::new(live.to_path_buf(), None, user)))
    } else if is_emod {
        ws.emod.as_ref().and_then(emod::EmodSession::autosave_base).map(AutosaveBase::Emod)
    } else {
        identity.map(AutosaveBase::Source)
    };
    ws.autosave = base.map(|base| AutosaveLineage { base_id: random_base_id(), base, journal_written: false });
    ws.lineage_gen += 1;
    if ws.dirty.seq == seq_at_capture {
        ws.dirty[Horizon::Base].discharge();
    }
}

/// True if a committed, non-empty save WAL sits beside `dest` — i.e. `recover_wal` would roll it
/// forward and change the file. Read-only (pass 1 of `recover_wal` without its deletes), so
/// `get_autosave_info` can report a Source base as `Changed` before recovery touches anything.
fn has_committed_wal(dest: &std::path::Path) -> bool {
    let Ok(dest_md) = fs::metadata(dest) else { return false };
    let Ok(file) = fs::File::open(wal_path(dest)) else { return false };
    wal_validate(&mut std::io::BufReader::new(file), &dest_md).is_some()
}

/// Pass 1 of `recover_wal` (and all of `has_committed_wal`): `Some((base_len, summary))` when the
/// log is intact, committed, non-empty and belongs to the destination `dest_md` describes. Leaves
/// the reader wherever pass 1 stopped.
///
/// Belonging is two checks. **Identity** (29.4 / audit C-03): a bound log (`dest_id != 0`) must name
/// this very file (`wal_dest_id`); anything that replaced it since, our own full save included,
/// has another one. An unbound log (written before 29.4) falls back to length alone.
/// **Length** (27.0b): a log without a tail record needs `dest_len == base_len` (the file's length
/// never changed). One with a tail also accepts the final length, because the in-place apply sets
/// it before anything else (`apply_tail_in_place`): a crash after that leaves the file at its final
/// length with spans still owed, and replaying is what finishes it.
fn wal_validate(reader: &mut std::io::BufReader<fs::File>, dest_md: &fs::Metadata) -> Option<(u64, journal::ReplaySummary)> {
    use std::io::Read as _;
    let dest_len = dest_md.len();
    let mut hdr = [0u8; journal::HEADER_LEN];
    reader.read_exact(&mut hdr).ok()?;
    let header = journal::JournalHeader::decode(&hdr)?;
    if header.dest_id != 0 && header.dest_id != wal_dest_id(dest_md) {
        timing_log!("[LOAD] save log refused: it was written for a file that has since been replaced");
        return None;
    }
    let base_len = header.base_len;
    reader.rewind().ok()?;
    let summary = journal::replay_each(&mut *reader, base_len, |_| Ok::<(), std::convert::Infallible>(())).ok()?;
    let len_ok = dest_len == base_len || summary.tail_end == Some(dest_len);
    (summary.ended_with_commit && summary.spans > 0 && len_ok).then_some((base_len, summary))
}

/// `BaseStatus` of a Source base as recovery would see it: a committed WAL beside the file means an
/// incremental save happened after the last tick, so the file is about to become newer than the base.
fn source_base_status(id: &FileIdentity) -> BaseStatus {
    match id.check() {
        BaseStatus::Ok if has_committed_wal(&id.path) => BaseStatus::Changed,
        s => s,
    }
}

/// The refusal a Source-base recovery reports. The Recovery modal pre-checks `base_status` and
/// explains this before the user clicks; these strings cover the race where it changes in between.
fn source_base_error(id: &FileIdentity, status: BaseStatus) -> String {
    let name = id.path.file_name().map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| id.path.to_string_lossy().into_owned());
    match status {
        BaseStatus::Missing => format!(
            "Can't find the world file this autosave builds on: {}. Put the file back or reconnect its drive, then try again. The autosave has been kept.",
            id.path.display()
        ),
        _ => format!(
            "{name} was saved or changed after this autosave was taken, so the autosave no longer applies. Open the file instead."
        ),
    }
}

/// What a recovery did: a world is loaded, or (format 3) the autosave held nothing the user's
/// file doesn't already have, so it was deleted and nothing was loaded.
pub(crate) enum Recovered {
    World(WorldMeta),
    Nothing,
}

/// The message for [`Recovered::Nothing`] (tests; the frontend words its own toast).
#[cfg(test)]
const NOTHING_TO_RECOVER: &str = "Nothing to recover: the autosaved work is already in the saved file.";

/// Core of `load_autosave`; see that command for the recovery procedure. Factored out for testing
/// the same way `autosave_world_inner` is. Format 3 (a native session file, 37.N4b) goes to
/// [`recover_session`]; formats 1–2 replay a journal ([`load_autosave_journal`]).
fn load_autosave_outcome(state: &AppState, paths: &AutosavePaths) -> Result<Recovered, String> {
    let meta_json = fs::read_to_string(&paths.meta).map_err(|e| format!("Failed to read autosave meta: {e}"))?;
    let info: AutosaveInfo = serde_json::from_str(&meta_json).map_err(|e| format!("Failed to parse autosave meta: {e}"))?;
    match (info.format, &info.session) {
        (AUTOSAVE_FORMAT_SESSION, Some(sb)) => recover_session(state, paths, sb.clone(), info.base_id),
        (AUTOSAVE_FORMAT_SESSION, None) => Err("This autosave is damaged (its meta names no working copy), so it can't be recovered. It has been kept.".into()),
        _ => load_autosave_journal(state, paths, info).map(Recovered::World),
    }
}

/// [`load_autosave_outcome`] for tests that expect a world: [`Recovered::Nothing`] is an `Err`.
#[cfg(test)]
fn load_autosave_inner(state: &AppState, paths: &AutosavePaths) -> Result<WorldMeta, String> {
    match load_autosave_outcome(state, paths)? {
        Recovered::World(m) => Ok(m),
        Recovered::Nothing => Err(NOTHING_TO_RECOVER.into()),
    }
}

/// The `WorldMeta` of a recovered world (recovery has no source path, so it adopts no sidecars).
fn recovered_meta(loaded: &LoadedWorld, container: &'static str, native: bool, emod_damage: Vec<String>) -> WorldMeta {
    let spawn = read_spawn(loaded);
    let center = {
        let n = loaded.chunk_map.len();
        if n == 0 { None } else {
            let (sx, sy) = loaded.chunk_map.keys().fold((0i64, 0i64), |(ax, ay), &(cx, cy)| {
                (ax + ((cx - loaded.min_x) as i64 * 16 + 8),
                 ay + ((cy - loaded.min_y) as i64 * 16 + 8))
            });
            Some((sx as f32 / n as f32, sy as f32 / n as f32))
        }
    };
    WorldMeta {
        name:          loaded.name.clone(),
        width_chunks:  loaded.w_chunks,
        height_chunks: loaded.h_chunks,
        max_z:         world_max_z(loaded) as u32,
        was_compressed: false, // a recovered world is always raw (a staged temp or a session file)
        spawn_px: spawn.map(|(x, _)| x),
        spawn_py: spawn.map(|(_, y)| y),
        center_px: center.map(|(x, _)| x),
        center_py: center.map(|(_, y)| y),
        abs_min_x: loaded.min_x,
        abs_min_y: loaded.min_y,
        sky: loaded.sky,
        version: world_version(loaded),
        records_adopted: RecordCounts::default(), // recovery has no source path, so adopts nothing (§6.2)
        container,
        emod_damage,
        native,
        emod_notice: None,
        unsaved_copy: false,
        generator: (&loaded.generator).into(),
        world_epoch: 0, // set from `install_world` after the swap
    }
}

/// Recovery's locked swap: [`WorldState::install_world`] with only the temp as provenance, then
/// `finish` sets the session-specific fields (dirty sets, lineage, `.emod` session, disk image)
/// under the same guard. Returns the [`Swapped`] for the caller to drop **outside** the guard (a
/// native world's drop deletes its session file); recovery never persists the outgoing raster.
fn install_recovered(
    state: &AppState,
    loaded: LoadedWorld,
    temp: Option<std::path::PathBuf>,
    temp_shared: bool,
    finish: impl FnOnce(&mut WorldState),
) -> Swapped {
    let _clip = clipboard_exclusive(); // 23.8: not mid-transform
    let mut ws = write_ws(state);
    let swapped = ws.install_world(Some(loaded), Provenance { temp, temp_shared, ..Provenance::default() });
    ws.recovered_adoption_unknown = true; // A-5
    finish(&mut ws);
    swapped
}

/// Drop what a recovery swapped out (outside the guard): the old mapping first, then its temp.
fn drop_swapped(s: Swapped) {
    let Swapped { old_world, old_temp, .. } = s;
    drop(old_world); // explicit — the mmap must be gone before the unlink below (Windows)
    if let Some(p) = old_temp { let _ = fs::remove_file(&p); }
}

/// Format-3 recovery (37.N4b, save plan §4.3): the autosave **is** the native session file, so
/// recovery opens it rather than staging and replaying anything.
///
/// 1. The file must end exactly at the meta's commit after `len` bytes; anything else refuses with
///    the files kept. A missing user `.emod` refuses too (usually a disconnected drive).
/// 2. Truncate the file to `len` and reopen it as a native world ([`emod_native::reopen_session_file`];
///    about as long as an open).
/// 3. [`emod_native::payload_diff`] against the user's `.emod` **as it is now** decides the rest:
///    - **empty** → nothing to recover (we crashed after our own ⌘S, before its re-base): the
///      autosave is deleted and nothing is loaded ([`Recovered::Nothing`]);
///    - user file still at the meta's commit (`Ok`) → **in place**: the native session comes back
///      on that `.emod`, owing exactly the diff (`Horizon::Disk`, plus header / trailer), with the
///      lineage kept on the same session file;
///    - anything else (`Copy`: Eden CE appended; `Changed`: it compacted or rewrote the file) →
///      **an unsaved copy** ([`recover_session_as_copy`], 37.N4e): a pathless native world on the
///      same session file (no `.emod` session, lineage kept with no user file). Save As `.emod`
///      gives it a home; until then the meta keeps the work recoverable.
pub(crate) fn recover_session(state: &AppState, paths: &AutosavePaths, sb: SessionBase, base_id: [u8; 16]) -> Result<Recovered, String> {
    let damaged = || "This autosave is damaged (its working copy is missing or misplaced), so it can't be recovered. It has been kept.".to_string();
    // Recovery truncates this file: only ever one of our session files in the autosave dir.
    let ours = sb.file.file_name().and_then(|n| n.to_str()).is_some_and(emod_native::is_session_file_name);
    if !ours || sb.file.parent() != paths.meta.parent() || !sb.file.exists() {
        return Err(damaged());
    }
    let status = sb.user.as_ref().map(emod::base_status);
    if let (Some(BaseStatus::Missing), Some(u)) = (status, &sb.user) {
        return Err(emod::base_missing(u));
    }
    let built = emod_native::reopen_session_file(&sb.file, sb.len, sb.commit(), emod_native::session_cap(read_ws(state).world_cache_budget))?;
    let source = built.world.bytes.as_arena().map(|a| a.source().clone()).ok_or("The autosave didn't reopen as a native world.")?;
    // The diff is against the user's file as it is now. An unreadable user file over-marks
    // everything (safe: ⌘S rewrites what's owed) rather than failing the recovery.
    let diff = match &sb.user {
        Some(u) => emod_native::payload_diff(&source, u.path()).unwrap_or_else(|e| {
            timing_log!("[LOAD] autosave diff failed ({e}); every column is owed");
            emod_native::SessionDiff { columns: source.index().columns().map(|c| (c.x, c.z)).collect(), header: true, trailer: true }
        }),
        None => emod_native::SessionDiff { columns: vec![(i32::MIN, i32::MIN)], header: true, trailer: true }, // no file to match
    };
    timing_log!("[LOAD] autosave session  len={}  status={:?}  owed_columns={}  header={}  trailer={}",
        sb.len, status, diff.columns.len(), diff.header, diff.trailer);
    if diff.is_empty() {
        drop(source);
        drop(built); // the meta still names the file, so the drop keeps it: deleted just below
        remove_autosave_files(paths, read_ws(state).live_session_file());
        return Ok(Recovered::Nothing);
    }

    // In place: the user's `.emod` is still the state the autosave builds on (re-checked through
    // the store we hand the session, so a write since `base_status` falls back to a copy).
    let in_place = match (status, &sb.user) {
        (Some(BaseStatus::Ok), Some(u)) => fs::metadata(u.path()).ok().map(|md| FileIdentity::of(u.path(), &md)).and_then(|identity| {
            let store = eden_format::emod::Store::open(u.path()).ok()?;
            let at_base = store.last_commit() == Some(eden_format::emod::CommitRef { offset: u.commit_offset, crc: u.commit_crc, seq: u.commit_seq })
                && store.truncation_point() == u.committed_len;
            (at_base && identity.check() == BaseStatus::Ok).then(|| {
                let generator = source.index().has_record(eden_format::emod::RecordType::Generator);
                emod::EmodSession::for_native(u.path(), identity, &store, generator, built.damage.clone(), store.torn())
            })
        }),
        _ => None,
    };
    let Some(session) = in_place else {
        drop(source);
        return Ok(recover_session_as_copy(state, sb, base_id, built));
    };

    let mut world = built.world;
    let arena = world.bytes.as_arena().expect("checked above");
    let owed: FxHashSet<(i32, i32)> = diff.columns.iter().copied().collect();
    let coords: Vec<(i32, i32)> = world.chunk_map.keys().copied().filter(|&(cx, cy)| {
        world.chunk_range(cx, cy).and_then(|r| arena.slot_at(r.0)).is_some_and(|i| owed.contains(&arena.slot_key(i)))
    }).collect();
    drop(source);
    worldgen::resolve::resolve_world_generator(&mut world, None);
    let mut meta = recovered_meta(&world, "emod", true, built.damage.clone());
    let lineage = AutosaveLineage {
        base_id,
        base: AutosaveBase::Session(SessionBase { user: session.autosave_base(), ..sb }),
        journal_written: true, // the meta on disk names exactly this state
    };
    let swapped = install_recovered(state, world, None, false, |ws| {
        if !coords.is_empty() { ws.dirty.mark_chunks(coords); }
        if diff.header { ws.dirty.mark_header(); }
        if diff.trailer { ws.dirty.mark_trailer(); }
        ws.emod = Some(session);
        ws.autosave = Some(lineage);
    });
    meta.world_epoch = swapped.epoch;
    drop_swapped(swapped);
    Ok(Recovered::World(meta))
}

/// The copy branch of [`recover_session`] (37.N4e): the reopened session file becomes a **pathless
/// native world**: no `.emod` session (⌘S has no target, so the frontend asks for a name), the
/// lineage kept on the session file with no user file, and nothing owed to anyone. Save As `.emod`
/// ([`emod_native::save_as_emod`]) gives it a home; until then the meta keeps the work recoverable.
fn recover_session_as_copy(state: &AppState, sb: SessionBase, base_id: [u8; 16], built: emod_native::BuiltNative) -> Recovered {
    let emod_native::BuiltNative { mut world, damage, .. } = built;
    worldgen::resolve::resolve_world_generator(&mut world, None);
    let mut meta = recovered_meta(&world, "emod", true, damage);
    meta.unsaved_copy = true;
    let lineage = AutosaveLineage {
        base_id,
        base: AutosaveBase::Session(SessionBase { user: None, ..sb }),
        journal_written: true, // the meta on disk names exactly this state
    };
    let swapped = install_recovered(state, world, None, false, |ws| ws.autosave = Some(lineage));
    meta.world_epoch = swapped.epoch;
    drop_swapped(swapped);
    Recovered::World(meta)
}

/// Formats 1–2: stage the base and replay the journal (18.9 / 26.6; the format-2 `Emod` base is
/// 37.N4b's legacy path, kept for autosaves written before native sessions).
fn load_autosave_journal(state: &AppState, paths: &AutosavePaths, info: AutosaveInfo) -> Result<WorldMeta, String> {
    // Which file the journal replays onto, and (Source only) the identity it must still have.
    let source: Option<FileIdentity> = match (info.format, &info.base) {
        (0, _) => return Err("This autosave is in the legacy single-file format; open it directly instead of recovering".into()),
        (1, _) | (2, Some(AutosaveBase::Clone)) | (2, Some(AutosaveBase::Emod(_))) => None,
        (2, Some(AutosaveBase::Source(id))) => {
            // A committed WAL means an incremental save got at least as far as committing after
            // this autosave's last tick. Rolling it forward changes the file's identity, so the
            // check below reports it as changed; an uncommitted WAL is discarded and the file,
            // untouched, is still a valid base.
            recover_wal(&id.path);
            match id.check() {
                BaseStatus::Ok => Some(id.clone()),
                status => return Err(source_base_error(id, status)),
            }
        }
        _ => return Err("This autosave was written by a newer version of VuencEdit and can't be recovered here".into()),
    };

    // Stage into a fresh temp file exactly like load_world does, then replay the journal into
    // THAT file — never into a live mmap, and never into the user's file.
    let temp_path = temp_world_path();
    // 26.6: an `.emod` base is re-exported from the file (`emod::stage_autosave_base`): its state
    // at the recorded COMMIT, in place if that is still the file's last COMMIT, else as a copy
    // from the append-only prefix. `in_place` decides whether the recovered world keeps the session.
    let mut emod_base: Option<(emod::EmodSession, bool)> = None;
    let base_len = if let Some(AutosaveBase::Emod(b)) = &info.base {
        let (session, in_place) = emod::stage_autosave_base(b, &temp_path)?;
        emod_base = Some((session, in_place));
        fs::metadata(&temp_path).map_err(|e| {
            let _ = fs::remove_file(&temp_path);
            format!("Failed to stat autosave base: {e}")
        })?.len()
    } else {
        let (base_file, base_len) = match &source {
            Some(id) => (id.path.clone(), id.len),
            None => {
                let len = fs::metadata(&paths.base).map_err(|e| format!("Failed to stat autosave base: {e}"))?.len();
                (paths.base.clone(), len)
            }
        };
        stage_copy(&base_file, &temp_path).map_err(|e| format!("Failed to stage autosave base: {e}"))?;
        // TOCTOU: the user's file could have changed while it was being copied.
        if let Some(id) = &source {
            let status = id.check();
            if status != BaseStatus::Ok {
                let _ = fs::remove_file(&temp_path);
                return Err(source_base_error(id, status));
            }
        }
        base_len
    };
    let base_kind = match (&source, &emod_base) {
        (Some(_), _) => "source",
        (None, Some((_, true))) => "emod",
        (None, Some((_, false))) => "emod-copy",
        (None, None) => "clone",
    };

    // ── Replay, streamed (audit P-2). The journal is decoded one record at a time and each span is
    // pwritten into the staged temp as it arrives, so peak RAM here is the largest single *record*
    // (one chunk) rather than every decompressed span at once. That distinction is the whole point:
    // the journal is capped at base_len/10 *compressed*, voxel data deflates 5-20x, and a
    // world-sized allocation that fails calls `handle_alloc_error` — an abort, with no error to
    // show — on the one path that runs when the user has already lost a session to a crash.
    //
    // A span reaches the write below only after its bounds and CRC checks pass, so interleaving
    // decode with write never puts a corrupt record on disk. The on-disk result is identical to the
    // old decode-everything-then-write form, including for a torn journal: replay is documented to
    // apply the clean prefix and stop, which is exactly what a streaming sink does.
    use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
    let mut reader = fs::File::open(&paths.journal)
        .map(std::io::BufReader::new)
        .map_err(|e| {
            let _ = fs::remove_file(&temp_path);
            format!("Failed to read autosave journal: {e}")
        })?;
    {
        // A journal whose base_id doesn't match the meta sidecar belongs to a different lineage
        // (e.g. the base survived a crash mid-compaction while the meta pointed at an older journal
        // generation) — refuse rather than replay mismatched history onto the wrong base. A header
        // too short or malformed to decode is *not* handled here: it falls through to
        // `replay_each`, which owns that rejection and its message.
        let mut header_buf = [0u8; journal::HEADER_LEN];
        let hdr = reader.read_exact(&mut header_buf).ok()
            .and_then(|_| journal::JournalHeader::decode(&header_buf));
        if let Some(hdr) = hdr {
            if hdr.base_id != info.base_id {
                let _ = fs::remove_file(&temp_path);
                return Err("The autosave doesn't match its world file, so recovery stopped to keep the world safe.".into());
            }
        }
        // `replay_each` reads the header itself; rewind so it sees the stream from the top.
        reader.rewind().map_err(|e| {
            let _ = fs::remove_file(&temp_path);
            format!("Failed to read autosave journal: {e}")
        })?;
    }

    let mut temp_file = fs::OpenOptions::new().write(true).open(&temp_path).map_err(|e| {
        let _ = fs::remove_file(&temp_path);
        format!("Failed to open staged temp for replay: {e}")
    })?;
    // Which chunks (and whether the header) the replay changed relative to the base — for a Source
    // base, exactly where the recovered world differs from the user's file.
    let mut replayed: FxHashSet<(i32, i32)> = FxHashSet::default();
    let mut header_replayed = false;
    let mut tail_replayed = false;
    let summary = journal::replay_each(&mut reader, base_len, |span| {
        if let Some(end) = span.tail_end() {
            // 27.0b: the trailer as journaled, and the image ends right after it. Sets the length
            // of a fresh staged copy — never of a mapped temp (T3 holds for the session's temp).
            tail_replayed = true;
            temp_file.set_len(end)?;
        } else if span.is_header() {
            header_replayed = true;
        } else {
            replayed.insert((span.cx, span.cy));
        }
        temp_file.seek(SeekFrom::Start(span.file_off))?;
        temp_file.write_all(span.payload)
    })
    .map_err(|e| {
        let _ = fs::remove_file(&temp_path);
        match e {
            journal::ReplayAbort::Journal(journal::JournalError::BadMagic) =>
                "Autosave journal is corrupt (bad header)".to_string(),
            journal::ReplayAbort::Journal(journal::JournalError::BaseLenMismatch { expected, found }) => format!(
                "Autosave journal doesn't match its base image (base is {expected}B, journal expects {found}B)"
            ),
            journal::ReplayAbort::Journal(journal::JournalError::UnknownFlags(_)) =>
                "This autosave was written by a newer version of VuencEdit and can't be recovered here".to_string(),
            journal::ReplayAbort::Sink(e) => format!("Failed to replay autosave journal: {e}"),
        }
    })?;
    timing_log!("[LOAD] autosave replay  spans={}  truncated={}  base={}", summary.spans, summary.truncated, base_kind);

    if summary.spans > 0 {
        temp_file.sync_all().map_err(|e| format!("Failed to fsync staged temp: {e}"))?;
    }
    drop(temp_file);

    let (mmap, temp_shared) = map_staged_temp_ex(&temp_path)
        .map_err(|e| format!("Failed to map staged temp: {e}"))?;

    let mut loaded = match parse_world_inner(mmap) {
        Ok(l) => l,
        Err(e) => {
            let _ = fs::remove_file(&temp_path);
            return Err(e);
        }
    };
    worldgen::resolve::resolve_world_generator(&mut loaded, match &emod_base {
        Some((s, true)) => s.generator_record.as_deref(),
        _ => None,
    });

    // An `.emod` recovered in place is that `.emod` session again; a copy is an unsaved `.eden`.
    let mut meta = recovered_meta(
        &loaded,
        if matches!(emod_base, Some((_, true))) { "emod" } else { "eden" },
        false,
        match &emod_base { Some((s, true)) => s.damage.clone(), _ => Vec::new() },
    );

    // ── Locked swap: `install_recovered`, then what this recovery keeps (under the same guard).
    let swapped = install_recovered(state, loaded, Some(temp_path), temp_shared, |ws| {
        // Marking the replayed chunks dirty makes every set exact for a kept lineage — `Horizon::Disk`
        // (⌘S after recovery patches/appends to the file), `Horizon::Base` (the next tick's fresh
        // journal reproduces this one) and `Horizon::Load` (a later Clone fallback). The same `base_id`
        // is kept because the base is the same file, so a crash between that fresh journal's rename
        // and its meta write still recovers. `journal_written: false` makes that next tick write
        // fresh rather than append after a possibly torn tail.
        let mut keep_lineage = |ws: &mut WorldState, base: AutosaveBase| {
            let coords: Vec<(i32, i32)> = replayed.drain().collect();
            if !coords.is_empty() { ws.dirty.mark_chunks(coords); }
            if header_replayed { ws.dirty.mark_header(); }
            ws.autosave = Some(AutosaveLineage { base_id: info.base_id, base, journal_written: false });
        };
        match (source, emod_base) {
            // Source base (18.9 phase 3): the recovered world is *exactly* the user's file plus the
            // replayed spans, so keep that lineage, and the file is the session's disk image again.
            (Some(id), _) => {
                ws.disk_image = Some(DiskImage::from_identity(id.clone(), false));
                keep_lineage(ws, AutosaveBase::Source(id));
            }
            // An `.emod` recovered in place (26.6) is the Source case's twin: the world is exactly
            // that file's state at the base COMMIT plus the replayed spans, so the session comes
            // back too. The base is re-taken from the fresh session (same commit; its `FileIdentity`
            // is the file as it is now).
            (None, Some((session, true))) => {
                if let Some(b) = session.autosave_base() { keep_lineage(ws, AutosaveBase::Emod(b)); }
                ws.emod = Some(session);
            }
            // Clone base: the recovered world isn't known to correspond byte-for-byte to any file on
            // disk yet — no DiskImage until a real Save succeeds, and the first tick starts a fresh
            // Clone lineage rather than resuming appends into a journal whose bookkeeping no longer
            // matches this session's dirty sets. An `.emod` recovered as a copy (another writer
            // appended since) is the same: an unsaved world with no file of its own. `install_world`
            // already left both `None`.
            (None, _) => {}
        }
        // A replayed trailer (27.0b) is owed to every horizon, like the replayed chunks — and the
        // recovered session starts with `Horizon::Load`'s trailer flag set (plan §3.3).
        if tail_replayed { ws.dirty.mark_trailer(); }
    });
    meta.world_epoch = swapped.epoch;
    drop_swapped(swapped);

    Ok(meta)
}

/// `None` = nothing to recover (37.N4b: a native session's autosave whose work is already in its
/// `.emod`, e.g. a crash right after ⌘S); the autosave is gone and nothing was loaded.
#[tauri::command(async)]
fn load_autosave(app: tauri::AppHandle, state: tauri::State<'_, AppState>) -> Result<Option<WorldMeta>, String> {
    let _durable = durability_lock();
    let paths = autosave_paths(&app)?;
    let outcome = load_autosave_outcome(&state, &paths)?;
    set_recovery_hold(false); // decided: recovered (the lineage is live again, 21.5) or nothing left
    match outcome {
        Recovered::World(meta) => {
            if meta.native {
                emod_native::start_verify(&app, &state);
                emod_native::start_trimmer(&app, &state);
            }
            Ok(Some(meta))
        }
        Recovered::Nothing => Ok(None),
    }
}

/// Core of `get_autosave_info`: `None` if no autosave is pending recovery. Side-effect free (the
/// Source base is checked, never repaired). A Source lineage has no base sidecar — the user's file
/// is the base — so "sidecars present" means meta + journal there, and `base_status` says whether
/// that file can still be used.
fn autosave_info_at(paths: &AutosavePaths) -> Result<Option<AutosaveInfo>, String> {
    if !paths.meta.exists() {
        return Ok(None);
    }
    let json = fs::read_to_string(&paths.meta).map_err(|e| format!("Failed to read autosave meta: {e}"))?;
    let mut info: AutosaveInfo = serde_json::from_str(&json).map_err(|e| format!("Failed to parse autosave meta: {e}"))?;
    let sidecars_present = match (info.format, &info.base) {
        (0, _) => false, // legacy single-file autosave: no longer recoverable (23.15)
        // 37.N4b: the session file the meta names is the whole autosave.
        (AUTOSAVE_FORMAT_SESSION, _) => info.session.as_ref().is_some_and(|s| s.file.exists()),
        (2, Some(AutosaveBase::Source(_) | AutosaveBase::Emod(_))) => paths.journal.exists(),
        _ => paths.base.exists() && paths.journal.exists(),
    };
    if !sidecars_present {
        return Ok(None);
    }
    info.base_status = match (&info.base, &info.session) {
        (_, Some(s)) => s.user.as_ref().map(emod::base_status),
        (Some(AutosaveBase::Source(id)), _) => Some(source_base_status(id)),
        (Some(AutosaveBase::Emod(b)), _) => Some(emod::base_status(b)),
        (Some(AutosaveBase::Clone), _) => Some(BaseStatus::Ok),
        (Some(AutosaveBase::Session(_)), _) | (None, None) => None,
    };
    Ok(Some(info))
}

/// Checked once at startup. Returns `None` if no autosave is pending recovery. Async: the Source
/// check may read a save WAL beside the user's file, which must not stall the main thread.
#[tauri::command(async)]
fn get_autosave_info(app: tauri::AppHandle) -> Result<Option<AutosaveInfo>, String> {
    let paths = autosave_paths(&app)?;
    let info = autosave_info_at(&paths).inspect_err(|e| {
        // Unreadable meta: the files stay, and the cause is at least in the log (A-7).
        timing_log!("[AUTOSAVE] meta unreadable, recovery not offered: {e}");
    })?;
    if info.is_some() {
        set_recovery_hold(true); // 21.5: hands off the sidecars until the user decides
    }
    Ok(info)
}

/// Removes every autosave sidecar file (meta, journal and its `.tmp`, base, legacy data) and the
/// native session file a format-3 meta names, **unless it is `live`** (the loaded world's own
/// session file, 37.N4b: a re-base or discard must never pull it out from under the session).
/// Best effort. **Meta first**: its existence is what offers recovery, so a crash partway through
/// the deletes leaves nothing offered rather than a meta over half-deleted files.
fn remove_autosave_files(paths: &AutosavePaths, live: Option<&std::path::Path>) {
    let named = meta_session_file(paths).filter(|f| !live.is_some_and(|l| emod::same_file(f, l)));
    let _ = fs::remove_file(&paths.meta);
    if let Some(f) = named { let _ = fs::remove_file(f); }
    let _ = fs::remove_file(&paths.journal);
    let mut journal_tmp = paths.journal.as_os_str().to_owned();
    journal_tmp.push(".tmp");
    let _ = fs::remove_file(std::path::PathBuf::from(journal_tmp));
    let _ = fs::remove_file(&paths.base);
    let _ = fs::remove_file(&paths.legacy_data);
}

/// Deletes the autosave files **and** forgets the lineage (audit X-1). Once the files are gone the
/// lineage is a dangling reference, and the next tick would append to a missing journal or write a
/// journal against a missing base. Resetting it makes the next tick establish a fresh lineage
/// (Source if the world still matches its file, else a Clone). Files are removed *under* the write
/// guard so a tick can't read the old lineage with the files gone; `lineage_gen` makes a tick
/// already past that read discard its result. Takes only the write guard, never nests.
fn discard_autosave_inner(state: &AppState, paths: &AutosavePaths) {
    let mut ws = write_ws(state);
    remove_autosave_files(paths, ws.live_session_file());
    ws.autosave = None;
    ws.lineage_gen += 1;
}

/// Clears the pending autosave — every sidecar format might have left behind — and resets the
/// in-memory lineage with it. Called when the user declines the recovery prompt (`decided: true`)
/// and on world close (a save re-bases in the backend instead, 18.9). The single entry point so the
/// files and `WorldState::autosave` can never diverge. While a crash autosave is undecided (21.5),
/// only `decided: true` touches anything — a close must not delete the sidecar "Not now" kept.
#[tauri::command(async)]
fn discard_autosave(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    decided: Option<bool>,
) -> Result<(), String> {
    let _durable = durability_lock();
    if decided == Some(true) {
        set_recovery_hold(false);
    } else if recovery_held() {
        timing_log!("[AUTOSAVE] discard skipped: recovery undecided");
        return Ok(());
    }
    let paths = autosave_paths(&app)?;
    discard_autosave_inner(&state, &paths);
    timing_log!("[AUTOSAVE] discarded sidecar files, lineage reset");
    Ok(())
}

#[derive(serde::Serialize)]
struct UndoStackInfo {
    undo: Vec<String>,
    redo: Vec<String>,
}

/// Collapses a stack's entries into one label per logical operation (a grouped sculpt stroke's
/// stamps share one `group` id and one `operation` string, so they collapse to a single label),
/// mirroring `count_undo_groups`'s notion of a "unit". Oldest first, most-recent last.
fn undo_stack_labels(stack: &VecDeque<UndoEntry>) -> Vec<String> {
    let mut out = Vec::new();
    let mut prev: Option<u64> = None;
    for entry in stack {
        match (entry.group, prev) {
            (Some(g), Some(pg)) if g == pg => {} // same contiguous group, already represented
            _ => out.push(entry.operation.clone()),
        }
        prev = entry.group;
    }
    out
}

/// Read-only projection of the undo/redo stacks for the sidebar's History tab — labels only, no
/// chunk data, so it's cheap to poll after every edit.
#[tauri::command(async)]
fn list_undo_stack(state: tauri::State<'_, AppState>) -> Result<UndoStackInfo, String> {
    let ws = read_ws(&state);
    Ok(UndoStackInfo {
        undo: undo_stack_labels(&ws.undo_stack),
        redo: undo_stack_labels(&ws.redo_stack),
    })
}

/// `only_group` (21.9, audit S2): undo only if the top entry belongs to that group, else "Nothing to
/// undo" without touching anything. A cancelled live sculpt stroke passes its id: a stroke whose
/// flushes changed nothing pushed no entry, and a plain undo would pop the unrelated edit below it.
#[tauri::command(async)]
fn undo_edit(state: tauri::State<'_, AppState>, only_group: Option<u64>) -> Result<EditResult, String> {
    let mut ws = write_ws(&state);
    undo_edit_only(&mut ws, only_group)
}

fn undo_edit_only(ws: &mut WorldState, only_group: Option<u64>) -> Result<EditResult, String> {
    if let Some(g) = only_group {
        if ws.undo_stack.back().map(|e| e.group) != Some(Some(g)) {
            return Err("Nothing to undo".into());
        }
    }
    step_history(ws, Dir::Undo)
}

#[tauri::command(async)]
fn redo_edit(state: tauri::State<'_, AppState>) -> Result<EditResult, String> {
    let mut ws = write_ws(&state);
    step_history(&mut ws, Dir::Redo)
}

/// Which way `step_history` walks: `Undo` pops `undo_stack` and pushes inverses onto `redo_stack`;
/// `Redo` is the mirror.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Dir { Undo, Redo }

impl Dir {
    fn empty_msg(self) -> &'static str {
        match self { Dir::Undo => "Nothing to undo", Dir::Redo => "Nothing to redo" }
    }
    fn panic_label(self) -> &'static str {
        match self { Dir::Undo => "Undo", Dir::Redo => "Redo" }
    }
}

/// Undo or redo one logical unit: pop+restore the top `UndoEntry` of the source stack; if it
/// carries a group id, keep popping+restoring while the new source top shares that id (a whole
/// sculpt stroke). Each popped entry's inverse is pushed onto the other stack immediately in the
/// same iteration (carrying the same group tag) — because a stack holds a group's stamps in
/// chronological order (stampN on top) and we pop back-to-front, the opposite stack's order
/// replays correctly with no explicit reordering. See `test_grouped_undo_round_trip`.
///
/// The two directions differ only in which stack is popped/pushed and in `replay_records`'
/// `forward` flag (undo replays inverses in reverse; redo replays forward). No air rule on either
/// (plan §8): the log already holds every record the edit dropped.
pub(crate) fn step_history(ws: &mut WorldState, dir: Dir) -> Result<EditResult, String> {
    // This bypasses `with_edit_inner`, so it must clear the live-sculpt workspace itself — undoing
    // the very stroke that owns the session is the dangerous case (its `fheight` would now describe
    // heights the world no longer has). See `SculptSession`.
    ws.sculpt_session = None;
    ws.paste_placements.clear(); // 21.6: a stepped paste must not leave a placement behind
    // Take the world first: if none is loaded, error out before popping the source stack, so a
    // stray call with no world can't silently discard an entry (harmless today since the stacks
    // are cleared with the world, but fragile ordering otherwise).
    let mut world = ws.world.take().ok_or("No world loaded")?;
    let forward = dir == Dir::Redo;
    let budget = ws.undo_budget;
    let (style, lod) = (ws.map_style(), ws.view_lod); // read before `src`/`dst` borrow the stacks
    // Source and destination stacks as (entries, byte total, group count) triples.
    let (src, dst) = match dir {
        Dir::Undo => (
            (&mut ws.undo_stack, &mut ws.undo_bytes, &mut ws.undo_groups),
            (&mut ws.redo_stack, &mut ws.redo_bytes, &mut ws.redo_groups),
        ),
        Dir::Redo => (
            (&mut ws.redo_stack, &mut ws.redo_bytes, &mut ws.redo_groups),
            (&mut ws.undo_stack, &mut ws.undo_bytes, &mut ws.undo_groups),
        ),
    };
    let entry = match pop_undo(src.0, src.1, src.2) {
        Some(e) => e,
        None => { ws.world = Some(world); return Err(dir.empty_msg().into()); }
    };
    let group = entry.group;
    let label = entry.operation.clone();
    let mut affected: Vec<(i32, i32)> = Vec::new();
    let mut written: Vec<(i32, i32, BandMask)> = Vec::new();
    let mut records_changed = false;
    let mut changed_cells = 0u64;

    // 29.9b: the world is taken for the whole restore, so a panic in it goes through
    // `keep_world_after_panic`. `affected` is filled *before* each entry is restored, so it always
    // covers every chunk that could have been written.
    let run = panic::catch_unwind(AssertUnwindSafe(|| {
        let mut current = Some(entry);
        while let Some(entry) = current.take() {
            for s in &entry.chunks { affected.push((s.cx, s.cy)); }
            let inverse = restore_and_invert(&mut world, &entry);
            // 27.8a-1: the entry's record ops (inverted in reverse for undo, in order for redo).
            records_changed |= replay_records(&mut world.trailer, &entry.records, forward);
            // The inverse names exactly the bytes just rewritten (band-granular dirty marks, 18.13).
            written.extend(inverse.iter().map(|s| (s.cx, s.cy, s.delta.band_mask())));
            changed_cells += count_changed_cells(&world, &inverse);
            // Same delta-driven lamp maintenance as `with_edit_inner`: the inverse snapshots hold the
            // pre-restore bytes and `world` now holds the restored ones (audit H3).
            apply_lamp_delta(&ws.lamp_index, &world, &inverse);
            // The opposite stack's entry carries the same ops, still forward.
            push_undo(dst.0, dst.1, dst.2, UndoEntry::with_records(entry.operation, inverse, entry.group, entry.records), budget);
            // Continue only for a group whose next entry down matches the same id.
            if let Some(g) = group {
                if src.0.back().map(|e| e.group) == Some(Some(g)) {
                    current = pop_undo(src.0, src.1, src.2);
                }
            }
        }

        // `affected` stays the repaint/hint set; the dirty marks come from what was actually written.
        mark_dirty_chunks(&mut ws.dirty, Some(&world), &written);
        if records_changed { ws.dirty.mark_trailer(); }
        patch_from_chunk_coords(&world, &affected, style, lod)
    }));
    let (patch, invalidate) = match run {
        Ok(r) => r,
        Err(p) => return Err(keep_world_after_panic(ws, world, &affected, dir.panic_label(), &*p)),
    };
    ws.world = Some(world);
    arena_safe_point(ws);

    Ok(EditResult {
        patch,
        invalidate,
        undo_depth: ws.undo_groups,
        redo_depth: ws.redo_groups,
        undo_top: top_operation(&ws.undo_stack),
        redo_top: top_operation(&ws.redo_stack),
        operation: label,
        undo_dropped: false,
        warnings: Vec::new(),
        records: RecordChange { seq: ws.dirty.records_seq, ..Default::default() },
        changed_cells,
        world_epoch: ws.world_epoch,
    })
}

// ── Copy / Paste commands ──────────────────────────────────────────────────────

/// Capture all blocks in the selection volume into the in-memory clipboard.
/// No world mutation; no undo entry. Returns clipboard dimensions for the frontend.
#[tauri::command(async)]
fn copy_selection(
    x1: i32, y1: i32, x2: i32, y2: i32,
    z_min: i32, z_max: i32,
    state: tauri::State<'_, AppState>,
) -> Result<ClipboardInfo, String> {
    copy_selection_inner(&state, x1, y1, x2, y2, z_min, z_max)
}

/// `copy_selection` minus the tauri `State` (callable from tests, per the `_inner` convention).
fn copy_selection_inner(
    state: &AppState,
    x1: i32, y1: i32, x2: i32, y2: i32,
    z_min: i32, z_max: i32,
) -> Result<ClipboardInfo, String> {
    // The volume copy (audit H3) only needs a shared read guard — up to 512 MB of scanning that
    // used to hold the exclusive write guard for its entire duration, starving every edit/render.
    // Only the clipboard drop/install below need the write guard.
    let width  = x2 - x1 + 1;
    let height = y2 - y1 + 1;
    let depth  = z_max - z_min + 1;
    let check = |ws: &WorldState| -> Result<usize, String> {
        let lim = WorldLimits::of(ws.world.as_ref());
        validate_selection(x1, y1, x2, y2, z_min, z_max, lim)?;
        ws.world.as_ref().ok_or("No world loaded")?;
        Ok(validate_clipboard_volume(width, height, depth)? as usize)
    };
    // 18.6: drop the previous clipboard once the request is known-valid and *before* allocating the
    // new buffers, so a re-copy peaks at one clipboard, not old + new. A rejected copy (bad
    // selection, over the volume cap, no world) returns above this line and keeps the old one.
    // std's RwLock can't upgrade, so validate under a read guard, release, drop under a write
    // guard, then re-take the read guard and re-validate (the world may have changed in the gap).
    check(&read_ws(state))?;
    let old = { let _clip = clipboard_exclusive(); write_ws(state).clipboard.take() };
    drop(old);
    let cb = {
        let ws = read_ws(state);
        let vol = check(&ws)?;
        let world = ws.world.as_ref().ok_or("No world loaded")?;

        let mut block_types = vec![0u8; vol];
        let mut paints      = vec![0u8; vol];
        mem::PEAKS.clipboard_op.record(2 * vol as u64); // 18.0: the clipboard being built

        // Column-major bulk read (audit M8): one chunk lookup per (dx,dy) column instead of one per
        // voxel, and the z run copied via `read_column_bulk`'s per-band `copy_from_slice`s instead of
        // `width*height*depth` individual indexed reads. The clipboard's own flat layout is dz-outer
        // (`dz*height*width + dy*width + dx`, documented on `Clipboard`), so the column-contiguous read
        // lands in a small `tmp` buffer first and is scattered into that layout — still one lookup per
        // column rather than one per voxel, which was the dominant cost.
        let dstride = depth as usize;
        let mut tmp_bt = vec![0u8; dstride];
        let mut tmp_paint = vec![0u8; dstride];
        for dy in 0..height {
            for dx in 0..width {
                read_column_bulk(world, x1 + dx, y1 + dy, z_min, depth, &mut tmp_bt, &mut tmp_paint);
                for dz in 0..depth {
                    let idx = (dz * height * width + dy * width + dx) as usize;
                    block_types[idx] = tmp_bt[dz as usize];
                    paints[idx]      = tmp_paint[dz as usize];
                }
            }
        }

        // A shaped selection copies its footprint into the clipboard so paste reproduces the shape,
        // not the box. The mask's bitset layout (row-major over the bbox, bit (y-y1)*w+(x-x1)) is
        // exactly the clipboard's per-column layout (dy*width+dx), so the bits transfer verbatim.
        // `active_mask` applies the rect-equality fail-safe; a mismatched/absent mask → full-box copy.
        let mask = active_mask(&ws, x1, y1, x2, y2).map(|m| m.bits);
        // 21.6 §3.1: a copy carries where it came from — derived from a covering paste placement
        // when there is one, else this world's absolute coordinates.
        let origin = derive_copy_origin(
            &ws.paste_placements, world.min_x, world.min_y, x1, y1, x2, y2, z_min, z_max,
        );
        Clipboard { width, height, depth, z_anchor: z_min, block_types, paints, mask, origin }
    };
    let info = cb.info();
    let _clip = clipboard_exclusive(); // 23.8: never install over a transform's taken clipboard
    write_ws(state).clipboard = Some(cb);
    emod_native::arena_trim(state); // safe point 2 (37.N5b): the copy may have decoded a lot
    Ok(info)
}

/// Rotate a directional block ID 90° clockwise — the ID its cell becomes under the clipboard
/// rotation `(dx,dy) → (dy, w-1-dx)`. The facing tables live in `voxel_core::orient`
/// (ramps 24–39, wedges 40–55, doors 66–69, portals 75–78); this passes that cell map's matrix.
/// For every family the offset shifts by +3 mod 4 (S→E→N→W→S).
#[inline]
fn rotate_ramp_id_cw(bt: u8) -> u8 {
    voxel_core::orient::transform_id(bt, voxel_core::orient::ROT_CW)
}

/// Mirror a directional block ID on the X axis (left↔right on the map): E↔W, S/N unchanged;
/// wedges flip their east/west component.
#[inline]
fn mirror_ramp_id_x(bt: u8) -> u8 {
    voxel_core::orient::transform_id(bt, voxel_core::orient::MIRROR_X)
}

/// Mirror a directional block ID on the Y axis (top↔bottom on the map): S↔N, E/W unchanged;
/// wedges flip their north/south component.
#[inline]
fn mirror_ramp_id_y(bt: u8) -> u8 {
    voxel_core::orient::transform_id(bt, voxel_core::orient::MIRROR_Y)
}



#[tauri::command(async)]
fn rename_world(state: tauri::State<'_, AppState>, name: String) -> Result<(), String> {
    rename_world_inner(&mut write_ws(&state), name)
}

/// The one rule for a world name, at rename and at New World (owner, 2026-11-22): at most 48 bytes
/// (Emod's limit, `worldgen::writer::NAME_MAX`) of A–Z, a–z, 0–9, spaces and `'`.
pub(crate) fn validate_world_name(name: &str) -> Result<(), String> {
    if name.len() > worldgen::writer::NAME_MAX {
        return Err(format!("Name must be {} characters or fewer", worldgen::writer::NAME_MAX));
    }
    for ch in name.chars() {
        if !ch.is_ascii_alphabetic() && !ch.is_ascii_digit() && ch != '\'' && ch != ' ' {
            return Err(format!("Invalid character '{}'. Use only A–Z, a–z, 0–9, spaces and '.", ch));
        }
    }
    Ok(())
}

/// [`rename_world`] without the `tauri::State`: validates `name` and writes the header's `name[50]`.
fn rename_world_inner(ws: &mut WorldState, name: String) -> Result<(), String> {
    validate_world_name(&name)?;
    let world = ws.world.as_mut().ok_or("No world loaded")?;
    if world.bytes.len() < 90 {
        return Err("World file too small to contain name field".into());
    }
    let name_bytes = name.as_bytes();
    // The header's `name[50]` field (40..90); zero all of it so no tail of an older name survives.
    for i in 0..50usize {
        world.bytes[40 + i] = if i < name_bytes.len() { name_bytes[i] } else { 0 };
    }
    world.name = name;
    ws.dirty.mark_header();
    Ok(())
}

#[tauri::command(async)]
fn get_surface_z(state: tauri::State<'_, AppState>, x: i32, y: i32) -> Result<Option<i32>, String> {
    let ws = read_ws(&state);
    let world = ws.world.as_ref().ok_or("no world")?;
    Ok(surface_z(world, x, y))
}

#[derive(serde::Serialize)]
struct PickedBlock { block_type: u8, paint: u8 }

/// Return the surface Z, block type, and paint at (wx, wy). Used by status bar cursor info.
/// Returns None if no world loaded or column is empty.
#[tauri::command(async)]
fn get_cursor_block(state: tauri::State<'_, AppState>, wx: i32, wy: i32) -> Option<[i32; 3]> {
    let ws = read_ws(&state);
    let world = ws.world.as_ref()?;
    // Report the block the cutaway view is actually showing (and that a z-less draw would hit).
    let z = surface_z_capped(world, wx, wy, ws.view_cap_z)?;
    let (bt, paint) = get_block_at(world, wx, wy, z);
    Some([z, bt as i32, paint as i32])
}

/// Return the block type and paint at the surface of (wx, wy).
/// Returns air (0,0) if the column is empty or out of bounds.
#[tauri::command(async)]
fn pick_block_surface(state: tauri::State<'_, AppState>, wx: i32, wy: i32) -> Result<PickedBlock, String> {
    let ws = read_ws(&state);
    let world = ws.world.as_ref().ok_or("no world")?;
    let z = surface_z_capped(world, wx, wy, ws.view_cap_z).unwrap_or(0);
    let (bt, paint) = get_block_at(world, wx, wy, z);
    Ok(PickedBlock { block_type: bt, paint })
}

/// Rotate clipboard 90° clockwise in the XY plane.
/// Transform: (dx, dy, dz) → (new_dx=dy, new_dy=old_width-1-dx, dz).
/// New dimensions: new_width=old_height, new_height=old_width. Z range unchanged.
/// Directional block IDs (ramps 24–39, wedges 40–55, doors 66–69, portals 75–78) are remapped.
/// Does not touch world data; no undo entry required.
fn rotate_clipboard_inner(cb: &mut Clipboard) {
    cb.origin = None; // a transformed clipboard no longer corresponds to the copied box (21.6 §2)
    let old_w = cb.width as usize;
    let old_h = cb.height as usize;
    let depth = cb.depth as usize;
    let new_w = old_h;
    let new_h = old_w;
    // A z-slice is `w*h` bytes before and after the rotation (only its shape changes), so each
    // slice is rotated through one slice-sized scratch and written back over itself — the transient
    // is one slice per array, not a second copy of the clipboard (18.6).
    let slice = old_w * old_h;
    mem::PEAKS.clipboard_op.record(2 * slice as u64);
    let mut tmp_types = vec![0u8; slice];
    let mut tmp_paints = vec![0u8; slice];
    // Transform the footprint mask with the SAME (dx,dy)→(ndx,ndy) map as the data (dropping dz —
    // the mask is per-column), or corruption results: a paste would skip the wrong columns.
    let new_mask = cb.mask.as_ref().map(|old| {
        let mut nm = vec![0u8; (new_w * new_h).div_ceil(8)];
        for dy in 0..old_h {
            for dx in 0..old_w {
                if bit_set(old, dy * old_w + dx) {
                    let (ndx, ndy) = (dy, old_w - 1 - dx);
                    let ni = ndy * new_w + ndx;
                    nm[ni >> 3] |= 1u8 << (ni & 7);
                }
            }
        }
        nm
    });
    for dz in 0..depth {
        let base = dz * slice;
        let types = &mut cb.block_types[base..base + slice];
        let paints = &mut cb.paints[base..base + slice];
        for dy in 0..old_h {
            for dx in 0..old_w {
                let src = dy * old_w + dx;
                let dst = (old_w - 1 - dx) * new_w + dy;
                tmp_types[dst] = rotate_ramp_id_cw(types[src]);
                tmp_paints[dst] = paints[src];
            }
        }
        types.copy_from_slice(&tmp_types);
        paints.copy_from_slice(&tmp_paints);
    }
    cb.width = new_w as i32;
    cb.height = new_h as i32;
    cb.mask = new_mask;
}

#[tauri::command(async)]
fn rotate_clipboard(state: tauri::State<'_, AppState>) -> Result<ClipboardInfo, String> {
    transform_clipboard(&state, rotate_clipboard_inner)
}

fn mirror_clipboard_x_inner(cb: &mut Clipboard) {
    cb.origin = None; // a transformed clipboard no longer corresponds to the copied box (21.6 §2)
    let w = cb.width as usize;
    let h = cb.height as usize;
    let depth = cb.depth as usize;
    // In place (18.6): each row is reversed by swapping its mirrored pairs, so the data needs no
    // second copy — only the (tiny, per-column) footprint mask is rebuilt.
    mem::PEAKS.clipboard_op.record(0);
    if let Some(old) = cb.mask.as_ref() {
        let mut nm = vec![0u8; (w * h).div_ceil(8)];
        for dy in 0..h {
            for dx in 0..w {
                if bit_set(old, dy * w + dx) {
                    let ni = dy * w + (w - 1 - dx);
                    nm[ni >> 3] |= 1u8 << (ni & 7);
                }
            }
        }
        cb.mask = Some(nm);
    }
    for row in 0..depth * h {
        let r = row * w;
        for dx in 0..w / 2 {
            let (a, b) = (r + dx, r + w - 1 - dx);
            let (ta, tb) = (cb.block_types[a], cb.block_types[b]);
            cb.block_types[a] = mirror_ramp_id_x(tb);
            cb.block_types[b] = mirror_ramp_id_x(ta);
            cb.paints.swap(a, b);
        }
        if w % 2 == 1 {
            let m = r + w / 2;
            cb.block_types[m] = mirror_ramp_id_x(cb.block_types[m]);
        }
    }
}

/// Mirror clipboard on the X axis (left↔right on the map): (dx,dy,dz) → (width-1-dx, dy, dz).
/// Ramp IDs are remapped so E-facing ramps become W-facing and vice versa.
#[tauri::command(async)]
fn mirror_clipboard_x(state: tauri::State<'_, AppState>) -> Result<ClipboardInfo, String> {
    transform_clipboard(&state, mirror_clipboard_x_inner)
}

fn mirror_clipboard_y_inner(cb: &mut Clipboard) {
    cb.origin = None; // a transformed clipboard no longer corresponds to the copied box (21.6 §2)
    let w = cb.width as usize;
    let h = cb.height as usize;
    let depth = cb.depth as usize;
    // In place (18.6): swap each row with its mirror row; only the footprint mask is rebuilt.
    mem::PEAKS.clipboard_op.record(0);
    if let Some(old) = cb.mask.as_ref() {
        let mut nm = vec![0u8; (w * h).div_ceil(8)];
        for dy in 0..h {
            for dx in 0..w {
                if bit_set(old, dy * w + dx) {
                    let ni = (h - 1 - dy) * w + dx;
                    nm[ni >> 3] |= 1u8 << (ni & 7);
                }
            }
        }
        cb.mask = Some(nm);
    }
    for dz in 0..depth {
        let base = dz * h * w;
        for dy in 0..h / 2 {
            let (a, b) = (base + dy * w, base + (h - 1 - dy) * w);
            for dx in 0..w {
                let (ta, tb) = (cb.block_types[a + dx], cb.block_types[b + dx]);
                cb.block_types[a + dx] = mirror_ramp_id_y(tb);
                cb.block_types[b + dx] = mirror_ramp_id_y(ta);
                cb.paints.swap(a + dx, b + dx);
            }
        }
        if h % 2 == 1 {
            let m = base + (h / 2) * w;
            for dx in 0..w {
                cb.block_types[m + dx] = mirror_ramp_id_y(cb.block_types[m + dx]);
            }
        }
    }
}

/// Mirror clipboard on the Y axis (top↔bottom on the map): (dx,dy,dz) → (dx, height-1-dy, dz).
/// Ramp IDs are remapped so S-facing ramps become N-facing and vice versa.
#[tauri::command(async)]
fn mirror_clipboard_y(state: tauri::State<'_, AppState>) -> Result<ClipboardInfo, String> {
    transform_clipboard(&state, mirror_clipboard_y_inner)
}

/// Paste the clipboard at world pixel position (paste_x, paste_y).
/// The anchor is the top-left (min-x, min-y) corner.
/// elevation_offset shifts the z range at paste time (does not modify clipboard).
/// ignore_air = true skips clipboard voxels with block type 0 (air).
/// Blocks outside existing chunk boundaries are silently clipped.
/// Follows the full chunk-scoped undo contract.
#[tauri::command(async)]
fn paste_at(
    paste_x: i32, paste_y: i32,
    elevation_offset: i32,
    ignore_air: bool,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    let _clip = clipboard_shared();
    let mut ws = write_ws(&state);
    paste_at_inner(&mut ws, paste_x, paste_y, elevation_offset, ignore_air)
}

/// `paste_at` minus the tauri `State` (callable from tests, per the `_inner` convention).
fn paste_at_inner(
    ws: &mut WorldState,
    paste_x: i32, paste_y: i32,
    elevation_offset: i32,
    ignore_air: bool,
) -> Result<EditResult, String> {
    let mode = PasteMode { elevation_offset, ignore_air, terrain_above: None };
    let result = with_clipboard_edit(ws, mode, |cb| PastePlan {
        label: format!("Paste {}×{}×{}", cb.width, cb.height, cb.depth),
        rect: (paste_x, paste_y, paste_x + cb.width - 1, paste_y + cb.height - 1),
        placements: vec![(paste_x, paste_y)],
    });
    // 21.6 §3.2: remember what this paste put where — only when the pasted area equals the prefab
    // cell for cell (round-trip origin, unmasked, ignore-air off, the whole footprint inside the
    // world, committed Ok). Anything else — masked / ignore-air / clipped / terrain / scatter /
    // array pastes — never records. (`with_clipboard_edit` has put the clipboard back by now.)
    if result.is_ok() && !ignore_air {
        if let (Some(cb), Some(world)) = (ws.clipboard.as_ref(), ws.world.as_ref()) {
            if let (Some(o), None) = (cb.origin, cb.mask.as_ref()) {
                let (width, height, depth) = (cb.width, cb.height, cb.depth);
                let pz = cb.z_anchor + elevation_offset;
                let fits = o.rtid != 0
                    && paste_x >= 0 && paste_y >= 0
                    && (paste_x as i64 + width as i64) <= world.w_chunks as i64 * 16
                    && (paste_y as i64 + height as i64) <= world.h_chunks as i64 * 16
                    && pz >= 0 && pz + depth - 1 <= world_max_z(world);
                if fits {
                    ws.paste_placements.push(Placement {
                        x: paste_x, y: paste_y, z: pz, w: width, h: height, d: depth,
                        ax: o.ax, ay: o.ay, az: o.az, rtid: o.rtid,
                    });
                    let extra = ws.paste_placements.len().saturating_sub(MAX_PLACEMENTS);
                    if extra > 0 { ws.paste_placements.drain(..extra); }
                }
            }
        }
    }
    result
}

/// How every paste stamps the clipboard: shifted by `elevation_offset`, optionally skipping air, and
/// either flat at `z_anchor` (`terrain_above: None`) or following the surface (`Some(above)` — one
/// block above it when `above`).
#[derive(Clone, Copy)]
struct PasteMode {
    elevation_offset: i32,
    ignore_air: bool,
    terrain_above: Option<bool>,
}

/// What a paste does: the undo label, the rect its patch must cover (the *true* extent of every
/// placement, or chunks past it are never snapshotted and never repainted) and the top-left corners
/// to stamp the clipboard at, in order.
struct PastePlan {
    label: String,
    rect: (i32, i32, i32, i32),
    placements: Vec<(i32, i32)>,
}

/// One placement of the clipboard at `(px, py)` — flat or terrain-following per `mode`. Scatter, array,
/// terrain paste and plain paste all stamp through here, so they agree cell for cell. Returns the
/// clipped-cell count.
fn stamp_one(
    world: &mut (impl VoxelViewMut + VoxelView),
    cb: &Clipboard, mode: PasteMode, cap: Option<i32>, max_z: i32, (px, py): (i32, i32),
) -> u32 {
    let mask = cb.mask.as_deref();
    match mode.terrain_above {
        Some(above) => paste_terrain_at(world, px, py, &cb.block_types, &cb.paints,
            cb.width, cb.height, cb.depth, mode.elevation_offset, mode.ignore_air, max_z, mask, cap, above),
        None => paste_clipboard_at(world, px, py, &cb.block_types, &cb.paints,
            cb.width, cb.height, cb.depth, cb.z_anchor, mode.elevation_offset, mode.ignore_air, max_z, mask),
    }
}

/// The paste family's shared body (48.1): take the clipboard out, let `plan` say what to stamp where,
/// run the stamps in one `with_edit`, turn the clipped count into a warning, put the clipboard back.
///
/// The clipboard is *taken* rather than cloned (audit H4: its two arrays can be 256 MB each) — the edit
/// closure only ever needs `&Clipboard`, and it's restored before this returns, so `ws.clipboard` is never
/// observably absent to other code (nothing runs in between). Callers hold `clipboard_shared()` first
/// (lock order: durability → `CLIPBOARD_LOCK` → world).
fn with_clipboard_edit(
    ws: &mut WorldState,
    mode: PasteMode,
    plan: impl FnOnce(&Clipboard) -> PastePlan,
) -> Result<EditResult, String> {
    let cb = ws.clipboard.take().ok_or("Clipboard is empty")?;
    let PastePlan { label, rect, placements } = plan(&cb);
    // Cutaway: terrain pastes follow the sub-cap surface (cave floor), not the true surface.
    let cap = ws.view_cap_z;
    let mut clipped = 0u32;
    let mut result = with_edit(ws, &label, rect, |world| {
        let max_z = world_max_z(world);
        for &at in &placements {
            clipped += stamp_one(world, &cb, mode, cap, max_z, at);
        }
        Ok(())
    });
    if let Ok(r) = result.as_mut() { push_clip_warning(&mut r.warnings, clipped); }
    ws.clipboard = Some(cb);
    result
}

/// Paste clipboard terrain-aligned: per (x,y) column, the bottom clipboard layer
/// is placed at `surface_z + (if above_surface { 1 } else { 0 }) + elevation_offset`.
/// Columns with no surface (all air or outside world) are skipped.
/// Follows the same chunk-scoped undo contract as paste_at.
#[tauri::command(async)]
fn paste_terrain(
    paste_x: i32, paste_y: i32,
    elevation_offset: i32,
    ignore_air: bool,
    above_surface: bool,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    let _clip = clipboard_shared();
    let mut ws = write_ws(&state);
    paste_terrain_inner(&mut ws, paste_x, paste_y, elevation_offset, ignore_air, above_surface)
}

fn paste_terrain_inner(
    ws: &mut WorldState,
    paste_x: i32, paste_y: i32,
    elevation_offset: i32,
    ignore_air: bool,
    above_surface: bool,
) -> Result<EditResult, String> {
    let mode = PasteMode { elevation_offset, ignore_air, terrain_above: Some(above_surface) };
    with_clipboard_edit(ws, mode, |cb| PastePlan {
        label: format!("Paste (terrain) {}×{}×{}", cb.width, cb.height, cb.depth),
        rect: (paste_x, paste_y, paste_x + cb.width - 1, paste_y + cb.height - 1),
        placements: vec![(paste_x, paste_y)],
    })
}

/// One terrain-following stamp of the clipboard at `(paste_x, paste_y)`: per column, `dz = 0` lands
/// on `terrain_paste_base` + `elevation_offset`. Shared by `paste_terrain` (once) and
/// `scatter_paste`/`array_paste` (per placement, 22.6) — so all three follow terrain identically.
/// Columns outside the shape, the world, or with no surface are skipped.
fn paste_terrain_at(
    world: &mut (impl VoxelViewMut + VoxelView),
    paste_x: i32, paste_y: i32,
    block_types: &[u8], paints: &[u8],
    width: i32, height: i32, depth: i32,
    elevation_offset: i32, ignore_air: bool,
    max_z: i32,
    mask: Option<&[u8]>,
    cap: Option<i32>,
    above_surface: bool,
) -> u32 {
    stamp_columns(world, paste_x, paste_y, block_types, paints, width, height, depth, ignore_air, max_z,
        |dx, dy| mask.is_none_or(|m| bit_set(m, (dy * width + dx) as usize)),
        // `terrain_paste_base` is shared with `render_paste_lens`, so the lens can't drift. Each
        // column is read before it's written, and no other column of this stamp writes (px, py).
        |w, px, py| terrain_paste_base(w, px, py, cap, above_surface).map(|s| s + elevation_offset))
}

/// 23.12 (audit E12): **the** clipboard-stamp loop — paste, terrain paste, scatter, array and
/// extrude all write through it. Walks the source volume (dz-major: `idx = (dz*height + dy)*width +
/// dx`) one column at a time, gathers the column into a scratch run and writes it with
/// `write_column_bulk`: one chunk lookup and per-band slice copies (compare-first, so undo capture
/// is unchanged) instead of a `set_block_in_band` — two hash probes — per voxel.
/// - `include(dx, dy)` gates a whole source column (shaped clipboard / selection mask).
/// - `z_base(world, tx, ty)` is where the column's `dz = 0` cell lands; `None` skips the column
///   (terrain paste over an all-air column). Only asked for columns that are on the world.
/// - `ignore_air` skips source air cells, so such a column is written as its non-air runs.
///
/// Returns the 22.9 clipped count: cells meant to be written (included, not air-skipped) that had
/// nowhere to go — off an edge, a missing chunk, or outside `0..=max_z`.
#[allow(clippy::too_many_arguments)]
fn stamp_columns<W: VoxelViewMut>(
    world: &mut W,
    ox: i32, oy: i32,
    src_bt: &[u8], src_pt: &[u8],
    width: i32, height: i32, depth: i32,
    ignore_air: bool, max_z: i32,
    include: impl Fn(i32, i32) -> bool,
    mut z_base: impl FnMut(&W, i32, i32) -> Option<i32>,
) -> u32 {
    let (mnx, mny) = world.chunk_origin();
    let plane = (width * height) as usize;
    let d = depth.max(0) as usize;
    let mut col_bt = vec![0u8; d];
    let mut col_pt = vec![0u8; d];
    let mut clipped = 0u32;
    for dy in 0..height {
        let ty = oy + dy;
        for dx in 0..width {
            if !include(dx, dy) { continue; }
            let tx = ox + dx;
            let first = (dy * width + dx) as usize;
            let keep = |dz: usize| !(ignore_air && src_bt[first + dz * plane] == 0);
            let on_world = tx >= 0 && ty >= 0 && world.has_chunk(tx / 16 + mnx, ty / 16 + mny);
            if !on_world {
                clipped += (0..d).filter(|&dz| keep(dz)).count() as u32;
                continue;
            }
            let Some(z0) = z_base(&*world, tx, ty) else { continue };
            // Source rows a..b land inside 0..=max_z; the rest are clipped.
            let a = (-z0).clamp(0, depth) as usize;
            let b = (max_z - z0 + 1).clamp(a as i32, depth) as usize;
            clipped += (0..a).chain(b..d).filter(|&dz| keep(dz)).count() as u32;
            for dz in a..b {
                col_bt[dz] = src_bt[first + dz * plane];
                col_pt[dz] = src_pt[first + dz * plane];
            }
            let mut dz = a;
            while dz < b {
                if !keep(dz) { dz += 1; continue; }
                let s = dz;
                while dz < b && keep(dz) { dz += 1; }
                write_column_bulk(world, tx, ty, z0 + s as i32, (dz - s) as i32, &col_bt[s..dz], &col_pt[s..dz]);
            }
        }
    }
    clipped
}

/// 22.9: the toast for a paste whose cells fell outside the world. `clipped` = cells that were
/// meant to be written (inside the shape, not skipped by ignore-air) but had nowhere to go.
fn push_clip_warning(warnings: &mut Vec<String>, clipped: u32) {
    if clipped > 0 {
        warnings.push(format!(
            "{clipped} blocks of the paste fell outside the world (past an edge, a missing chunk, or the height limit) and were not placed."));
    }
}

/// Where a terrain paste puts column `(px, py)`'s `dz = 0` cell, before `elevation_offset`: the
/// (cutaway-capped) surface, plus one with `above_surface`. `None` = the column has no surface and
/// the paste skips it. ⚠️ **The single definition** — `paste_terrain` writes with it and
/// `render_paste_lens` previews with it, which is the whole guarantee the lens and the paste agree.
pub(crate) fn terrain_paste_base(
    world: &impl VoxelView, px: i32, py: i32, cap: Option<i32>, above_surface: bool,
) -> Option<i32> {
    surface_z_capped(world, px, py, cap).map(|s| s + i32::from(above_surface))
}

/// Copies the selection N times in the given axis direction.
/// axis: "z+" | "z-" | "x+" | "x-" | "y+" | "y-"
/// count: number of copies (not counting the original), 1–20.
/// ignore_air: if true, source air blocks are not written (gaps preserved).
/// All copies land in a single undo entry.
#[tauri::command(async)]
fn extrude_selection(
    x1: i32, y1: i32, x2: i32, y2: i32,
    z_min: i32, z_max: i32,
    axis: String,
    count: i32,
    ignore_air: bool,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    // Guard before taking the write lock: `count` is documented 1–20 but was never clamped backend-side.
    if count <= 0 { return Err("count must be at least 1".into()); }
    if count > 20 { return Err("count must be at most 20".into()); }
    let mut ws = write_ws(&state);
    // Non-rectangular selection: gate on the *source* footprint (mask only exists over the source
    // bbox). z± stacks the shape in place; x±/y± repeats the translated shape — each copy leaves
    // its unmasked cells untouched. Never evaluated at destination coords. No match → rect-only.
    // The source buffers below are n bytes each, so the same cap as copy/cut (21.11).
    let sel = Selection::open(&ws, [x1, y1, x2, y2, z_min, z_max], VolumeCap::Clipboard)?;
    let (width, height, depth) = (sel.width(), sel.height(), sel.depth());

    // Pre-buffer the source blocks under a read borrow, then release it before `with_edit` takes the world.
    let (src_types, src_paints) = read_selection_buffers(ws.world.as_ref().ok_or("No world loaded")?, &sel);

    // Full XY footprint covering source + all copies (the render patch).
    let (ax1, ay1, ax2, ay2) = match axis.as_str() {
        "x+" => (x1, y1, x2 + count * width,  y2),
        "x-" => ((x1 - count * width).max(0), y1, x2, y2),
        "y+" => (x1, y1, x2, y2 + count * height),
        "y-" => (x1, (y1 - count * height).max(0), x2, y2),
        _    => (x1, y1, x2, y2), // z+/z-: same XY footprint as source
    };
    let rect = (ax1, ay1, ax2, ay2);

    let label = format!("Extrude {axis} ×{count}");
    with_edit(&mut ws, &label, rect, |world| {
        extrude_write(world, x1, y1, &src_types, &src_paints, width, height, depth, z_min, sel.max_z, &axis, count, ignore_air, sel.mask.as_ref());
        Ok(())
    })
}

/// The selection's blocks and paints in `stamp_columns`' layout (`dz * height * width + dy * width + dx`),
/// read straight from the chunk bytes; cells over a missing chunk stay air. `sel` has passed the volume
/// cap, so the two buffers are at most that many bytes each.
fn read_selection_buffers(world: &LoadedWorld, sel: &Selection) -> (Vec<u8>, Vec<u8>) {
    let (width, height, depth) = (sel.width(), sel.height(), sel.depth());
    let n = (width as i64 * height as i64 * depth as i64) as usize;
    let mut src_types  = vec![0u8; n];
    let mut src_paints = vec![0u8; n];
    let mut chunk_key: Option<(i32, i32)> = None;
    let mut chunk: Option<&[u8]> = None;
    for dz in 0..depth {
        let z    = sel.z_min + dz;
        let band = (z as usize) / 16;
        let lz   = (z as usize) % 16;
        for dy in 0..height {
            let py     = sel.y1 + dy;
            let src_cy = py / 16 + world.min_y;
            let src_ly = (py % 16) as usize;
            for dx in 0..width {
                let px     = sel.x1 + dx;
                let src_cx = px / 16 + world.min_x;
                let src_lx = (px % 16) as usize;
                let idx    = (dz * height * width + dy * width + dx) as usize;
                // One chunk slice per run of cells in the same chunk (37.N1b), indexed inside it.
                if chunk_key != Some((src_cx, src_cy)) {
                    chunk_key = Some((src_cx, src_cy));
                    chunk = world.chunk_bytes(src_cx, src_cy);
                }
                if let Some(chunk) = chunk {
                    let bi = band * 8192 + src_lx * 256 + src_ly * 16 + lz;
                    let pi = bi + 4096;
                    if pi < chunk.len() {
                        src_types[idx]  = chunk[bi];
                        src_paints[idx] = chunk[pi];
                    }
                }
            }
        }
    }
    (src_types, src_paints)
}

/// Writes the N extrude copies of a pre-buffered source volume. The mask (if any) gates on the
/// *source* cell `(x1+dx, y1+dy)` — the shape is what repeats — and is never evaluated at
/// destination coords (it only exists over the source bbox).
#[allow(clippy::too_many_arguments)]
fn extrude_write(
    world: &mut impl VoxelViewMut,
    x1: i32, y1: i32, src_types: &[u8], src_paints: &[u8],
    width: i32, height: i32, depth: i32, z_min: i32, max_z: i32,
    axis: &str, count: i32, ignore_air: bool, mask: Option<&SelectionMask>,
) {
    for k in 1..=count {
        let (dx_step, dy_step, dz_step) = match axis {
            "x+" => ( k * width,   0,        0),
            "x-" => (-k * width,   0,        0),
            "y+" => ( 0,  k * height,        0),
            "y-" => ( 0, -k * height,        0),
            "z-" => ( 0,  0,       -k * depth),
            _    => ( 0,  0,        k * depth), // "z+"
        };
        // Gate on the source cell (x1+dx, y1+dy) — the shape is what repeats. Extrude has no clip
        // warning, so the count is dropped.
        stamp_columns(world, x1 + dx_step, y1 + dy_step, src_types, src_paints, width, height, depth,
            ignore_air, max_z,
            |dx, dy| mask.is_none_or(|m| m.contains(x1 + dx, y1 + dy)),
            |_, _, _| Some(z_min + dz_step));
    }
}

/// The edit body of `move_selection`: capture the source volume, clear the (masked) source, then
/// `stamp_columns` the buffer at `(x1+dx, y1+dy, z_min+dz)`. Returns the clipped-cell count. Split
/// out so the tests run the real code, not a copy of it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn move_columns(
    world: &mut EditView,
    x1: i32, y1: i32, width: i32, height: i32, z_min: i32, depth: i32,
    (dx, dy, dz): (i32, i32, i32), max_z: i32, mask: Option<&SelectionMask>,
) -> u32 {
    // Buffer in `stamp_columns`' layout: index `(ly * width + lx) + lz * plane` (z outermost).
    // Each source column is read with one `read_column_bulk` (a chunk lookup and per-band
    // `copy_from_slice`s) and scattered into it; the destination is then one `stamp_columns`.
    let n = (width * height * depth) as usize;
    let plane = (width * height) as usize;
    let d = depth as usize;
    let mut buf_bt = vec![0u8; n];
    let mut buf_paint = vec![0u8; n];
    let mut col_bt = vec![0u8; d];
    let mut col_paint = vec![0u8; d];
    for ly in 0..height {
        for lx in 0..width {
            read_column_bulk(world, x1 + lx, y1 + ly, z_min, depth, &mut col_bt, &mut col_paint);
            let first = (ly * width + lx) as usize;
            for lz in 0..d {
                buf_bt[first + lz * plane] = col_bt[lz];
                buf_paint[first + lz * plane] = col_paint[lz];
            }
        }
    }
    // Clear the (masked) source first, then write the (masked) dest — so an overlapping move
    // never clears a cell it just wrote. Both passes gate on the same source-column predicate.
    let zeros = vec![0u8; d];
    for lx in 0..width {
        for ly in 0..height {
            if let Some(m) = mask { if !m.contains(x1 + lx, y1 + ly) { continue; } }
            write_column_bulk(world, x1 + lx, y1 + ly, z_min, depth, &zeros, &zeros);
        }
    }
    stamp_columns(world, x1 + dx, y1 + dy, &buf_bt, &buf_paint, width, height, depth,
        false, max_z,
        |lx, ly| mask.is_none_or(|m| m.contains(x1 + lx, y1 + ly)),
        |_, _, _| Some(z_min + dz))
}

/// Moves the selection's contents by (dx, dy, dz) in one gesture: reads the source volume,
/// clears it to air, then writes the buffer at the shifted position — one undo entry, unlike
/// a manual cut+paste. Cells vacated by the move that fall inside the destination are simply
/// overwritten by the subsequent write, so overlapping moves (e.g. nudging by 1) are safe:
/// the whole source is captured into an in-memory buffer before anything is mutated.
#[tauri::command(async)]
fn move_selection(
    x1: i32, y1: i32, x2: i32, y2: i32,
    z_min: i32, z_max: i32,
    dx: i32, dy: i32, dz: i32,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    let mut ws = write_ws(&state);
    move_selection_inner(&mut ws, x1, y1, x2, y2, z_min, z_max, dx, dy, dz)
}

/// `move_selection` minus the tauri `State` (callable from tests, per the `_inner` convention).
///
/// The destination goes through `stamp_columns`, like paste: a column that lands off the east/south
/// edge, on a missing chunk or outside `0..=max_z` is counted and reported via `push_clip_warning`
/// instead of being written into the wrong chunk. The buffer is the preset clipboard cap's size
/// (`validate_clipboard_volume`), not the hard `MAX_CLIPBOARD_VOLUME`.
#[allow(clippy::too_many_arguments)]
fn move_selection_inner(
    ws: &mut WorldState,
    x1: i32, y1: i32, x2: i32, y2: i32,
    z_min: i32, z_max: i32,
    dx: i32, dy: i32, dz: i32,
) -> Result<EditResult, String> {
    // A shaped selection moves only its footprint (dragging the box was the wand bug's twin). The
    // mask is per-column, so the same local `(lx,ly)` gate applies to both the source clear and the
    // destination write; `mask.contains` reads absolute *source* coords `(x1+lx, y1+ly)`.
    let sel = Selection::open(ws, [x1, y1, x2, y2, z_min, z_max], VolumeCap::Clipboard)?;
    if dx == 0 && dy == 0 && dz == 0 {
        return Err("No movement".into());
    }
    let (width, height, depth, max_z) = (sel.width(), sel.height(), sel.depth(), sel.max_z);
    let (x1d, y1d, x2d, y2d) = (x1 + dx, y1 + dy, x2 + dx, y2 + dy);
    let patch_rect = (x1.min(x1d), y1.min(y1d), x2.max(x2d), y2.max(y2d));
    let label = sel.label("Move");
    let masked = sel.mask.is_some();

    let mut clipped = 0u32;
    let mut result = with_edit(ws, &label, patch_rect, |world| {
        clipped = move_columns(world, x1, y1, width, height, z_min, depth, (dx, dy, dz), max_z, sel.mask.as_ref());
        Ok(())
    });
    if let Ok(r) = result.as_mut() { push_clip_warning(&mut r.warnings, clipped); }
    let result = result?;

    // Shape-preserving move: the selection box shifts by (dx,dy) on the frontend, so shift the stored
    // mask's bbox to match (bits and z are unchanged — the mask is a 2D footprint). The frontend
    // updates `selectionMaskRectRef` to the same shifted rect so its clear-on-reshape effect sees a
    // match and leaves this shifted mask in place. `with_edit` never touches `selection_mask`, so
    // it's still present here. Only when a mask was actually active (rect matched).
    if masked {
        if let Some(m) = ws.selection_mask.as_mut() {
            m.x1 += dx; m.y1 += dy; m.x2 += dx; m.y2 += dy;
        }
    }
    Ok(result)
}

// ── Tree generation ───────────────────────────────────────────────────────────

/// Minimal xorshift64 RNG — avoids adding a rand dependency.
pub(crate) struct Rng64(u64);
impl Rng64 {
    pub(crate) fn new(seed: u64) -> Self { Self(if seed == 0 { 0xdeadbeef_cafebabe } else { seed }) }
    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    /// Returns a value in lo..=hi (inclusive).
    pub(crate) fn range(&mut self, lo: i32, hi: i32) -> i32 {
        (self.next() % (hi - lo + 1) as u64) as i32 + lo
    }
    /// Returns true with probability num/den.
    pub(crate) fn prob(&mut self, num: u64, den: u64) -> bool {
        self.next() % den < num
    }
}


#[inline]
fn place_leaf_abs(sink: &mut impl VoxelSink, wx: i32, wy: i32, wz: i32, paint: u8) {
    sink.put(wx, wy, wz, 5, paint);
}

/// Block types that trees should not grow on (air, water, lava, cloud, foliage).
fn is_plantable(bt: u8) -> bool {
    !matches!(bt, 0 | 5 | 6 | 19 | 20 | 23 | 59 | 60 | 61 | 62 | 63 | 64)
}

// Leaf paint palettes — indices into PAINTED (paint byte = index + 1).
// 0 = unpainted = dark green [10,63,13]; 22=[0,255,64]; 31=[0,191,48]; 40=[0,128,32]; 49=[0,64,16]
pub(crate) const NORMAL_LEAF_PAINTS: [u8; 4] = [0, 22, 31, 40];
const PINE_LEAF_PAINTS:   [u8; 3] = [31, 40, 49];

/// Deciduous mushroom-shaped tree (ported from NormalTree in reference, bug fixed: trunk placed
/// after leaves so the log shows through the canopy, not overwritten by leaf blocks).
/// `trunk_h` (log count) and `leaf_paint` are caller-chosen so both the editor tool and the
/// world generator can control trunk height / canopy tint.
pub(crate) fn place_normal_tree(world: &mut impl VoxelSink, wx: i32, wy: i32, z_base: i32, trunk_h: i32, leaf_paint: u8) {
    let z_leaves  = z_base + trunk_h;

    // 4 leaf layers above trunk (bottom-to-top: narrow → wide → narrow → tip)
    for dz in 0..4i32 {
        let wz = z_leaves + dz;
        for dx in -2i32..=2 {
            for dy in -2i32..=2 {
                let adx = dx.abs(); let ady = dy.abs();
                let place = match dz {
                    // narrow: cross@dist1 + center
                    0 | 2 => (adx == 1 && dy == 0) || (ady == 1 && dx == 0) || (dx == 0 && dy == 0),
                    // wide: cross@dist2 + inner 3×3
                    1     => (adx == 2 && dy == 0) || (ady == 2 && dx == 0) || (adx <= 1 && ady <= 1),
                    // tip: center only
                    _     => dx == 0 && dy == 0,
                };
                if place { place_leaf_abs(world, wx + dx, wy + dy, wz, leaf_paint); }
            }
        }
    }
    // Trunk written last so it punches through any leaf blocks at center.
    for dz in 0..trunk_h { world.put(wx, wy, z_base + dz, 6, 0); }
}

/// Tall terrain tree with wide ragged canopy (ported from NormalTerrainTree).
/// Bug fixed: trunk placed after leaves so it remains visible through canopy.
fn place_terrain_tree(world: &mut impl VoxelSink, wx: i32, wy: i32, z_base: i32, rng: &mut Rng64, leaf_paint: u8) {
    let tree_h    = rng.range(6, 11);
    let trunk_h   = 3 * tree_h / 4;
    let leaf_dz0  = 2 * tree_h / 3; // first leaf layer (rel to z_base)

    for dz in leaf_dz0..tree_h {
        let wz       = z_base + dz;
        let is_bot   = dz == leaf_dz0;
        let is_top   = dz == tree_h - 1;
        for dx in -2i32..=2 {
            for dy in -2i32..=2 {
                let is_edge   = dx.abs() == 2 || dy.abs() == 2;
                let is_corner = dx.abs() == 2 && dy.abs() == 2;
                let place = if is_edge {
                    // Skip corners on bottom & top layers; 50% random elsewhere on edges.
                    !(is_corner && (is_bot || is_top)) && rng.prob(1, 2)
                } else {
                    true // inner 3×3 always placed
                };
                if place { place_leaf_abs(world, wx + dx, wy + dy, wz, leaf_paint); }
            }
        }
    }
    for dz in 0..trunk_h { world.put(wx, wy, z_base + dz, 6, 0); }
}

/// Small conical pine tree (ported from PineTree). `leaf_override` forces a leaf
/// paint (e.g. frosted white in snow biomes); `None` picks a random green.
pub(crate) fn place_pine_tree(world: &mut impl VoxelSink, wx: i32, wy: i32, z_base: i32, rng: &mut Rng64, leaf_override: Option<u8>) {
    let leaf_paint = leaf_override.unwrap_or_else(|| PINE_LEAF_PAINTS[rng.range(0, 2) as usize]);

    // 8 leaf layers starting at dz=2 (trunk occupies dz=0..1)
    for dz in 2..10i32 {
        let wz = z_base + dz;
        for dx in -2i32..=2 {
            for dy in -2i32..=2 {
                let adx = dx.abs(); let ady = dy.abs();
                let place = match dz {
                    // wide tier: cross@dist2 + inner 3×3
                    2 | 4 => (adx == 2 && dy == 0) || (ady == 2 && dx == 0) || (adx < 2 && ady < 2),
                    // medium tier: cross@dist1 + center
                    3 | 5 | 7 => (adx == 1 && dy == 0) || (ady == 1 && dx == 0) || (dx == 0 && dy == 0),
                    // tip tiers: center only
                    _ => dx == 0 && dy == 0,
                };
                if place { place_leaf_abs(world, wx + dx, wy + dy, wz, leaf_paint); }
            }
        }
    }
    // Trunk: 2 blocks; written after leaves so they don't overwrite.
    world.put(wx, wy, z_base,     6, 0);
    world.put(wx, wy, z_base + 1, 6, 0);
}

/// Tall conical pine tree with 7×7 base tiers (ported from TallPineTree).
fn place_tall_pine_tree(world: &mut impl VoxelSink, wx: i32, wy: i32, z_base: i32, _rng: &mut Rng64, leaf_paint: u8) {

    // 11 leaf layers (dz 2..=12)
    for dz in 2..13i32 {
        let wz = z_base + dz;
        for dx in -3i32..=3 {
            for dy in -3i32..=3 {
                let adx = dx.abs(); let ady = dy.abs();
                match dz {
                    2 | 4 => {
                        // Wide tier: cardinal points at dist 3 + inner 5×5 minus diagonal corners
                        if (adx == 3 && dy == 0) || (ady == 3 && dx == 0) {
                            place_leaf_abs(world, wx + dx, wy + dy, wz, leaf_paint);
                        } else if adx <= 2 && ady <= 2 {
                            if adx == 2 && ady == 2 {
                                // Rounded corners: clear (air) per reference behaviour
                                world.put(wx + dx, wy + dy, wz, 0, 0);
                            } else {
                                place_leaf_abs(world, wx + dx, wy + dy, wz, leaf_paint);
                            }
                        }
                    }
                    3 | 5 | 7 => {
                        // Medium tier: cross@dist2 + inner 3×3
                        if (adx == 2 && dy == 0) || (ady == 2 && dx == 0) || (adx <= 1 && ady <= 1) {
                            place_leaf_abs(world, wx + dx, wy + dy, wz, leaf_paint);
                        }
                    }
                    6 | 8 | 10 => {
                        // Narrow tier: cross@dist1 + center
                        if (adx == 1 && dy == 0) || (ady == 1 && dx == 0) || (dx == 0 && dy == 0) {
                            place_leaf_abs(world, wx + dx, wy + dy, wz, leaf_paint);
                        }
                    }
                    _ => {
                        // Tip tiers (9, 11, 12): center only
                        if dx == 0 && dy == 0 {
                            place_leaf_abs(world, wx + dx, wy + dy, wz, leaf_paint);
                        }
                    }
                }
            }
        }
    }
    world.put(wx, wy, z_base,     6, 0);
    world.put(wx, wy, z_base + 1, 6, 0);
}

/// Pick a leaf paint from the user-supplied pool, falling back to the type's default pool.
fn pick_leaf_paint(user: &[u8], default: &[u8], rng: &mut Rng64) -> u8 {
    let pool = if user.is_empty() { default } else { user };
    pool[rng.range(0, pool.len() as i32 - 1) as usize]
}

/// Column cap for `generate_trees` (audit B-3): 64 Mi columns, an 8192² world's whole footprint.
const MAX_TREE_COLUMNS: i64 = 64 * 1024 * 1024;

/// Scatter trees across the XY footprint of the current selection.
/// Each column in (x1..=x2, y1..=y2) is independently rolled against `density` (0–1).
/// Trees are planted on the topmost solid block; columns over water, lava, cloud, or
/// existing foliage are skipped. `seed` = None uses a random timestamp-based seed.
/// `tree_types` may include multiple types; each column picks one randomly.
/// `leaf_paints` is the user's chosen paint pool; empty = type-appropriate defaults.
#[tauri::command(async)]
fn generate_trees(
    x1: i32, y1: i32, x2: i32, y2: i32,
    tree_types: Vec<String>,
    density: f32,
    leaf_paints: Vec<PaintId>,
    seed: Option<u64>,
    smart_placement: bool,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    let leaf_paints: Vec<u8> = leaf_paints.into_iter().map(PaintId::get).collect();
    if tree_types.is_empty() {
        return Err("No tree types selected".into());
    }
    for t in &tree_types {
        if !matches!(t.as_str(), "normal" | "terrain" | "pine" | "tall_pine") {
            return Err(format!("Unknown tree type '{t}'"));
        }
    }
    if density <= 0.0 || density > 1.0 {
        return Err("Density must be in range (0, 1]".into());
    }

    let seed = seed.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as u64
    });

    let mut ws = write_ws(&state);
    // Only XY matters; z is ignored (trees find the surface themselves). Order + clip to the world
    // (B-3), then cap the column count so the loop under the write guard stays bounded.
    let r = IpcRect::new(x1, y1, x2, y2, WorldLimits::of(ws.world.as_ref()))?;
    let (x1, y1, x2, y2) = (r.x1, r.y1, r.x2, r.y2);
    if r.width() * r.height() > MAX_TREE_COLUMNS {
        return Err(format!("Selection is {} columns (limit {MAX_TREE_COLUMNS}). Select a smaller region.", r.width() * r.height()));
    }
    // Non-rectangular selection: only plant inside the shaped footprint. Canopy spill outside the
    // mask is accepted, same as the existing ±3 rect spill. No match → rect-only.
    let mask = active_mask(&ws, x1, y1, x2, y2);

    // Expand the returned patch by 3 to include leaves that spill over — a patch limited to the
    // bare selection would leave spilled leaves invisible on the map until an unrelated refetch.
    let patch_rect = ((x1 - 3).max(0), (y1 - 3).max(0), x2 + 3, y2 + 3);

    let label = format!("Generate trees ({}×{})", x2 - x1 + 1, y2 - y1 + 1);
    // Cutaway: plant on the visible (sub-cap) surface, not the true one above it (22.2).
    let cap = ws.view_cap_z;
    with_edit(&mut ws, &label, patch_rect, |world| {
        generate_trees_inner(world, x1, y1, x2, y2, &tree_types, density, &leaf_paints, seed, smart_placement, mask.as_ref(), cap);
        Ok(())
    })
}

/// Core of `generate_trees`: scatter trees across the XY footprint, gated by an optional
/// shaped-selection mask (only plant inside the shape; canopy spill outside is accepted, same as the
/// existing ±3 rect spill).
#[allow(clippy::too_many_arguments)]
fn generate_trees_inner(
    world: &mut EditView,
    x1: i32, y1: i32, x2: i32, y2: i32,
    tree_types: &[String], density: f32, leaf_paints: &[u8], seed: u64,
    smart_placement: bool, mask: Option<&SelectionMask>, cap: Option<i32>,
) {
    let max_z = world_max_z(world);
    let mut rng = Rng64::new(seed);
    let density_num = (density.clamp(0.0, 1.0) * 1_000_000.0) as u64;

    for wx in x1..=x2 {
        for wy in y1..=y2 {
            if mask.is_some_and(|m| !m.contains(wx, wy)) { continue; }
            if !rng.prob(density_num, 1_000_000) { continue; }

            let sz = match surface_z_capped(world, wx, wy, cap) { Some(z) => z, None => continue };

            // Read surface block type to check plantability.
            let surf_bt = {
                let cx = wx.div_euclid(16) + world.min_x;
                let cy = wy.div_euclid(16) + world.min_y;
                // One chunk slice, indexed inside it (37.N1b): `get` is `bi < cend`, else 0.
                if let Some(chunk) = world.chunk_bytes(cx, cy) {
                    let lx   = wx.rem_euclid(16) as usize;
                    let ly   = wy.rem_euclid(16) as usize;
                    let band = sz as usize / 16;
                    let lz   = sz as usize % 16;
                    chunk.get(band * 8192 + lx * 256 + ly * 16 + lz).copied().unwrap_or(0)
                } else { 0 }
            };

            if smart_placement {
                if !matches!(surf_bt, 3 | 8) { continue; }
            } else if !is_plantable(surf_bt) { continue; }

            let z_base = sz + 1;
            if z_base > max_z { continue; }

            let chosen_type = &tree_types[rng.range(0, tree_types.len() as i32 - 1) as usize];
            match chosen_type.as_str() {
                "normal"    => {
                    let trunk_h = rng.range(3, 8);
                    let lp = pick_leaf_paint(leaf_paints, &NORMAL_LEAF_PAINTS, &mut rng);
                    place_normal_tree(world, wx, wy, z_base, trunk_h, lp);
                }
                "terrain"   => {
                    let lp = pick_leaf_paint(leaf_paints, &NORMAL_LEAF_PAINTS, &mut rng);
                    place_terrain_tree(world, wx, wy, z_base, &mut rng, lp);
                }
                "pine"      => {
                    let lp = pick_leaf_paint(leaf_paints, &PINE_LEAF_PAINTS, &mut rng);
                    place_pine_tree(world, wx, wy, z_base, &mut rng, Some(lp));
                }
                "tall_pine" => {
                    let lp = pick_leaf_paint(leaf_paints, &PINE_LEAF_PAINTS, &mut rng);
                    place_tall_pine_tree(world, wx, wy, z_base, &mut rng, lp);
                }
                _ => {}
            }
        }
    }
}

/// Used to show a block preview inside the paste ghost box.
/// Reads only from clipboard + sky — no world mutation.
///
/// `max_side` caps the long side (prefab-library-style thumbnails); `max_pixels` caps the pixel
/// count and stays 1:1 within it (the paste ghost, which users align block-for-block against
/// terrain). Both given → the coarser of the two; neither → 1:1.
#[tauri::command(async)]
fn render_clipboard_preview(
    max_side: Option<u32>,
    max_pixels: Option<u64>,
    state: tauri::State<'_, AppState>,
) -> Result<PreviewData, String> {
    let t0 = Instant::now();
    let _clip = clipboard_shared();
    let ws = read_ws(&state);
    let sky = ws.world.as_ref().map(|w| w.sky).unwrap_or(0);
    let cb  = ws.clipboard.as_ref().ok_or("Clipboard is empty")?;
    let lod = clipboard_preview_lod(cb, max_side, max_pixels);
    let pd = render_clipboard_preview_inner(cb, sky, lod);
    timing_log!("[PREVIEW] end  cmd=render_clipboard_preview  clip={}×{}×{}  lod={}  out={}×{}  pixels={}B  total={}ms",
        cb.width, cb.height, cb.depth, pd.lod, pd.width, pd.height, pd.pixels.len(), t0.elapsed().as_millis());
    Ok(pd)
}

/// Long-side cap (px) for prefab-library thumbnails (row 18.3).
const CLIPBOARD_PREVIEW_MAX_SIDE: u32 = 512;

/// Pixel budget for the paste ghost (the 18.3 follow-up): 1:1 up to this many pixels (≈ 2896²,
/// 32 MB of RGBA), downsampled only beyond it. The image is resident roughly three times at peak
/// — this `Vec` during the call, the JS envelope buffer in React state, and the ghost canvas's
/// backing store — so the budget is what bounds a select-all clipboard's WebView heap. The
/// frontend passes this value as `maxPixels`; keep `App.tsx`'s `CLIPBOARD_GHOST_MAX_PX` in step.
#[cfg_attr(not(test), allow(dead_code))]
const CLIPBOARD_GHOST_MAX_PX: u64 = 8 << 20;

/// The `lod` a clipboard preview renders at for the given caps (see `render_clipboard_preview`).
fn clipboard_preview_lod(cb: &Clipboard, max_side: Option<u32>, max_pixels: Option<u64>) -> u32 {
    let (w, h) = (cb.width as u32, cb.height as u32);
    let by_side = max_side.map_or(1, |m| render::axo_lod_for(w, h, m));
    let by_px = max_pixels.map_or(1, |m| render::lod_for_pixel_budget(w, h, m));
    by_side.max(by_px)
}

/// Top-down preview of a clipboard buffer (highest non-air block per column). Shared by
/// `render_clipboard_preview` (current clipboard) and `render_prefab_thumbnail` (a prefab
/// file on disk, deserialized without touching the clipboard/undo state).
///
/// `lod` (from `clipboard_preview_lod`; row 18.3) is world columns per output pixel: each output
/// pixel point-samples the column at the pixel's top-left, so a 61 M-column clipboard costs a
/// bounded number of columns instead of a 244 MB image. `1` = 1:1.
fn render_clipboard_preview_inner(cb: &Clipboard, sky: u8, lod: u32) -> PreviewData {
    let (w, h, d) = (cb.width, cb.height, cb.depth);
    let out_lod = lod.max(1);
    let lod = out_lod as usize;
    let (w, h, d) = (w as usize, h as usize, d as usize);
    let (ow, oh) = (w.div_ceil(lod), h.div_ceil(lod));
    const VOID: [u8; 4] = [20, 20, 35, 255];
    let mut pixels = vec![0u8; ow * oh * 4];
    // Shaped clipboard: leave unmasked columns fully transparent (alpha 0) so the paste ghost
    // shows only the traced footprint — masked-but-air columns keep the dark VOID look. A None
    // mask (prefab thumbnails, rectangular copies) fills the whole box with VOID as before.
    if cb.mask.is_none() {
        for p in pixels.chunks_exact_mut(4) { p.copy_from_slice(&VOID); }
    }
    for oy in 0..oh {
        let dy = oy * lod;
        for ox in 0..ow {
            let dx = ox * lod;
            let col = dy * w + dx;
            let po = (oy * ow + ox) * 4;
            if let Some(m) = &cb.mask {
                if !bit_set(m, col) { continue; } // outside footprint → stays alpha 0
                pixels[po..po + 4].copy_from_slice(&VOID); // masked → dark VOID base
            }
            for dz in (0..d).rev() { // highest dz = topmost z layer
                let idx = dz * h * w + col;
                let bt  = cb.block_types[idx];
                if bt != 0 {
                    let [r, g, b] = block_color(bt, cb.paints[idx], sky);
                    pixels[po] = r; pixels[po + 1] = g; pixels[po + 2] = b; pixels[po + 3] = 255;
                    break;
                }
            }
        }
    }
    PreviewData { width: ow as u32, height: oh as u32, lod: out_lod, pixels }
}

// ── Paste lens (UI redesign r3, 14.8) ────────────────────────────────────────────────────────
//
// The render is `voxel_core::render::paste_lens`; what lives here is the part that knows what a
// paste *is* — the per-column base Z, computed with the same code the paste commands write with —
// and the IPC skin.

/// Both elevations of the armed paste, from one call (20.3 §4): the bases are computed once.
/// ⚠️ Deliberately **not** `Serialize` — see `impl IpcResponse` below (a derive would let
/// tauri's blanket impl silently turn this back into base64-in-JSON). Only the headers serialise.
struct PasteLensPatch {
    front: PasteLensView,
    side: PasteLensView,
}

struct PasteLensView {
    header: PasteLensHeader,
    pixels: Vec<u8>,
}

#[derive(Serialize)]
struct PasteLensPatchHeader<'a> {
    front: &'a PasteLensHeader,
    side: &'a PasteLensHeader,
    /// Byte lengths of the front and side images, in that order.
    lens: [usize; 2],
}

#[derive(Serialize)]
struct PasteLensHeader {
    width: u32,
    height: u32,
    /// Image columns per world column (column axis only — Z rows are always 1:1).
    lod: u32,
    col_lo: i32,
    z_lo: i32,
    z_hi: i32,
    footprint_lo: i32,
    footprint_hi: i32,
    ghost_z_min: Option<i32>,
    ghost_z_max: Option<i32>,
    buried: u64,
    cleared: u64,
    floating_cols: u64,
    approx: bool,
}

impl tauri::ipc::IpcResponse for PasteLensPatch {
    fn body(self) -> tauri::Result<tauri::ipc::InvokeResponseBody> {
        let h = PasteLensPatchHeader {
            front: &self.front.header, side: &self.side.header,
            lens: [self.front.pixels.len(), self.side.pixels.len()],
        };
        ipc_envelope(&h, &[&self.front.pixels, &self.side.pixels])
    }
}

/// Per-column base Z for the lens (`render::LENS_SKIP` = not pasted), exactly as the paste
/// commands would place each column: `paste_at` → `z_anchor + offset`; `paste_terrain` →
/// [`terrain_paste_base`] + offset. Columns outside a shaped clipboard's footprint are skipped by both.
#[allow(clippy::too_many_arguments)]
fn paste_lens_bases(
    world: &LoadedWorld, cb: &Clipboard, x: i32, y: i32,
    terrain: bool, elevation_offset: i32, above_surface: bool, cap: Option<i32>,
) -> Vec<i32> {
    let (w, h) = (cb.width.max(0) as usize, cb.height.max(0) as usize);
    let mut base = vec![render::LENS_SKIP; w * h];
    for dy in 0..h {
        for dx in 0..w {
            let i = dy * w + dx;
            if cb.mask.as_ref().is_some_and(|m| !bit_set(m, i)) { continue; }
            base[i] = if terrain {
                let (px, py) = (x + dx as i32, y + dy as i32);
                if px < 0 || py < 0 { continue; } // paste_terrain skips these before anything else
                match terrain_paste_base(world, px, py, cap, above_surface) {
                    Some(b) => b + elevation_offset,
                    None => continue,
                }
            } else {
                cb.z_anchor + elevation_offset
            };
        }
    }
    base
}

#[allow(clippy::too_many_arguments)]
fn render_paste_lens_inner(
    ws: &WorldState, x: i32, y: i32, elevation_offset: i32, mode: &str,
    above_surface: bool, ignore_air: bool, context: i32, max_px: Option<u32>,
) -> Result<PasteLensPatch, String> {
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    let cb = ws.clipboard.as_ref().ok_or("Clipboard is empty")?;
    let terrain = match mode {
        "normal" => false,
        "terrain" => true,
        other => return Err(format!("Unknown paste mode: {other}")),
    };
    let base = paste_lens_bases(world, cb, x, y, terrain, elevation_offset, above_surface, ws.view_cap_z);
    let clip = render::ClipRef {
        w: cb.width as usize, h: cb.height as usize, d: cb.depth as usize,
        types: &cb.block_types, paints: &cb.paints, base: &base,
    };
    let (meta, context, max_px) = (world.meta(), context.clamp(0, 16), max_px.unwrap_or(512).clamp(16, 4096));
    let one = |view| {
        let (r, st) = render::paste_lens(world, meta, x, y, &clip, view, context, ignore_air, max_px);
        PasteLensView {
            header: PasteLensHeader {
                width: r.width, height: r.height, lod: r.lod,
                col_lo: st.col_lo, z_lo: st.z_lo, z_hi: st.z_hi,
                footprint_lo: st.footprint_lo, footprint_hi: st.footprint_hi,
                ghost_z_min: st.ghost_z_min, ghost_z_max: st.ghost_z_max,
                buried: st.buried, cleared: st.cleared, floating_cols: st.floating_cols, approx: st.approx,
            },
            pixels: r.pixels,
        }
    };
    // Both are pure renders over the same guard and the same bases.
    let (front, side) = rayon::join(|| one(render::LensView::Front), || one(render::LensView::Side));
    Ok(PasteLensPatch { front, side })
}

/// Front (looking north) and side (looking east) elevations of the armed paste at origin `(x, y)`,
/// in one envelope: terrain, the ghost at its paste Z, and the cells where they collide.
/// `mode` is `"normal"` (`paste_at`) or `"terrain"` (`paste_terrain`, which also takes
/// `above_surface`); `ignore_air` mirrors "Skip air". One read guard for the whole render — the
/// volume is footprint-bounded, so there's no scan-buffer clone to release it early for.
#[allow(clippy::too_many_arguments)]
#[tauri::command(async)]
fn render_paste_lens(
    x: i32, y: i32,
    elevation_offset: i32,
    mode: String,
    above_surface: bool,
    ignore_air: bool,
    context: i32,
    max_px: Option<u32>,
    state: tauri::State<'_, AppState>,
) -> Result<PasteLensPatch, String> {
    let _clip = clipboard_shared();
    let ws = read_ws(&state);
    render_paste_lens_inner(&ws, x, y, elevation_offset, &mode, above_surface, ignore_air, context, max_px)
}

// ── Selection lens (Stage 20.3/20.5) ─────────────────────────────────────────────────────────
//
// The no-clipboard mode of the lens: `voxel_core::render::selection_lens` (front + side) and
// `selection_top`.

/// ⚠️ Deliberately **not** `Serialize` (base64 trap — see `ipc_envelope`). Only the header serialises.
struct SelectionLensPatch {
    header: SelectionLensHeader,
    images: Vec<Vec<u8>>,
}

#[derive(Serialize)]
struct SelectionLensHeader {
    views: Vec<LensImageHeader>,
    /// Byte length of each image, in `views` order.
    lens: Vec<usize>,
    /// World Z of the elevations' bottom/top rows; the selection's own z range for `top`.
    z_lo: i32,
    z_hi: i32,
    terrain_z_hi: Option<i32>,
}

#[derive(Serialize)]
struct LensImageHeader {
    /// `"front"`, `"side"` or `"top"`.
    kind: &'static str,
    width: u32,
    height: u32,
    /// World columns per image column (elevations: column axis only; top: both axes).
    lod: u32,
    /// World coordinate of image column 0 (X for front/top, Y for side).
    col_lo: i32,
    /// Top only: world Y of image row 0.
    row_lo: Option<i32>,
    /// The selection's extent along the image's column axis.
    footprint_lo: i32,
    footprint_hi: i32,
}

impl tauri::ipc::IpcResponse for SelectionLensPatch {
    fn body(self) -> tauri::Result<tauri::ipc::InvokeResponseBody> {
        let bodies: Vec<&[u8]> = self.images.iter().map(|v| v.as_slice()).collect();
        ipc_envelope(&self.header, &bodies)
    }
}

#[allow(clippy::too_many_arguments)]
fn render_selection_lens_inner(
    ws: &WorldState, x1: i32, y1: i32, x2: i32, y2: i32, z_min: i32, z_max: i32,
    context: i32, max_px: Option<u32>, top: bool,
) -> Result<SelectionLensPatch, String> {
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    validate_selection(x1, y1, x2, y2, z_min, z_max, WorldLimits::of(Some(world)))?;
    let mask = active_mask(ws, x1, y1, x2, y2);
    let sel = render::SelRef { x1, y1, x2, y2, z_min, z_max, mask: mask.as_ref() };
    let context = context.clamp(0, 16);
    let max_px = max_px.unwrap_or(512).clamp(16, 4096);
    let meta = world.meta();

    if top {
        let (r, col_lo, row_lo) = render::selection_top(world, meta, &sel, context, max_px);
        let len = r.pixels.len();
        return Ok(SelectionLensPatch {
            header: SelectionLensHeader {
                views: vec![LensImageHeader {
                    kind: "top", width: r.width, height: r.height, lod: r.lod,
                    col_lo, row_lo: Some(row_lo), footprint_lo: x1, footprint_hi: x2,
                }],
                lens: vec![len],
                z_lo: z_min, z_hi: z_max, terrain_z_hi: None,
            },
            images: vec![r.pixels],
        });
    }

    // Both elevations are pure renders over the same read guard; run them side by side.
    let ((f, fs), (s, ss)) = rayon::join(
        || render::selection_lens(world, meta, &sel, render::LensView::Front, context, max_px),
        || render::selection_lens(world, meta, &sel, render::LensView::Side, context, max_px),
    );
    let image = |kind, r: &Raster, st: &render::SelLensStats| LensImageHeader {
        kind, width: r.width, height: r.height, lod: r.lod,
        col_lo: st.col_lo, row_lo: None, footprint_lo: st.footprint_lo, footprint_hi: st.footprint_hi,
    };
    Ok(SelectionLensPatch {
        header: SelectionLensHeader {
            views: vec![image("front", &f, &fs), image("side", &s, &ss)],
            lens: vec![f.pixels.len(), s.pixels.len()],
            z_lo: fs.z_lo, z_hi: fs.z_hi,
            terrain_z_hi: fs.terrain_z_hi.max(ss.terrain_z_hi),
        },
        images: vec![f.pixels, s.pixels],
    })
}

/// The selection lens (20.3): front + side full-height elevations of the selection plus `context`
/// columns, in one envelope; with `top`, only the top-down view of the selection's z range (20.5),
/// so the default fetch never pays for it. Shaped mask resolved fail-safe (exact bbox), as in
/// the old `render_selection_view`. Rows are 1:1 over the whole world height; columns LOD past `max_px`.
#[allow(clippy::too_many_arguments)]
#[tauri::command(async)]
fn render_selection_lens(
    x1: i32, y1: i32, x2: i32, y2: i32,
    z_min: i32, z_max: i32,
    context: i32,
    max_px: Option<u32>,
    top: bool,
    state: tauri::State<'_, AppState>,
) -> Result<SelectionLensPatch, String> {
    let t0 = Instant::now();
    timing_log!("[PREVIEW] start  cmd=render_selection_lens  top={top}  sel={}×{}  z={z_min}–{z_max}",
        x2 - x1 + 1, y2 - y1 + 1);
    let ws = read_ws(&state);
    let out = render_selection_lens_inner(&ws, x1, y1, x2, y2, z_min, z_max, context, max_px, top);
    drop(ws);
    if let Ok(p) = &out {
        timing_log!("[PREVIEW] end  cmd=render_selection_lens  top={top}  pixels={}B  total={}ms",
            p.header.lens.iter().sum::<usize>(), t0.elapsed().as_millis());
    }
    out
}

// ── Fluid Flow Toolkit ───────────────────────────────────────────────────────────
//
// Ports Eden's own water/lava flow rule (`Liquids.mm` `updateNode`) into the editor as a reusable
// flood engine, shared by three commands: Simulate Flow (grow flow from existing sources), Pool Fill
// (bucket-fill an enclosed basin), and Wavy Surface (procedural ¾/½/¼ ripple pattern — the manual
// "wavy water" trick, automated). Fluid block ids: water 20 (source, level 4) / 59·60·61 (¾·½·¼,
// levels 3·2·1); lava 23 (source) / 62·63·64 (¾·½·¼). Level 0 = air / not-a-fluid.

/// Safety cap on BFS pops for `simulate_fluid_field` — mirrors `magic_wand_select`'s cell cap.
const FLOW_MAX_STEPS: usize = 200_000;
/// Safety cap on flooded cells for `pool_fill` — a 3D volumetric flood, so larger than the wand's 2D cap.
const POOL_FILL_MAX_CELLS: usize = 200_000;

/// Cellular flood that reproduces `Liquids.mm`'s `updateNode`: seed with `sources` (each already
/// carrying its own resolved type/paint — level 4 for a fresh source, or a lower level to resume an
/// existing partial), then for every popped cell: **down** — if the cell below is air or a non-full
/// same-fluid cell, it becomes a full source there (no level loss, producing vertical waterfall
/// columns) and lateral spread is skipped for this pop, exactly matching the game (a falling column
/// doesn't spread sideways until it lands). **Out** — only once the cell's floor is blocked does a
/// level-`L` cell (`L > 1`) push `L-1` into each of its 4 lateral neighbors that are air or a
/// strictly-lower same-fluid cell, netting a lateral radius of 3 from a level-4 source (level 1 never
/// spreads further). Bounded to the `x1..=x2, y1..=y2, z_min..=z_max` region and a `max_steps` pop
/// budget. Returns only the cells whose resolved type/paint actually differ from what's already in
/// `world` — a source cell that's already there round-trips to a no-op write.
#[allow(clippy::too_many_arguments)]
pub(crate) fn simulate_fluid_field(
    world: &LoadedWorld,
    x1: i32, y1: i32, x2: i32, y2: i32, z_min: i32, z_max: i32,
    sources: &[(i32, i32, i32, u8, u8)],
    base: u8,
    max_steps: usize,
) -> Vec<(i32, i32, i32, u8, u8)> {
    let mut field: FxHashMap<(i32, i32, i32), (u8, u8)> = FxHashMap::default();
    let mut queue: VecDeque<(i32, i32, i32)> = VecDeque::new();

    let get = |field: &FxHashMap<(i32, i32, i32), (u8, u8)>, x: i32, y: i32, z: i32| -> (u8, u8) {
        field.get(&(x, y, z)).copied().unwrap_or_else(|| get_block_at(world, x, y, z))
    };

    for &(x, y, z, bt, paint) in sources {
        if x < x1 || x > x2 || y < y1 || y > y2 || z < z_min || z > z_max { continue; }
        if fluid_base(bt) != Some(base) { continue; }
        field.insert((x, y, z), (bt, paint));
        queue.push_back((x, y, z));
    }

    let mut steps = 0usize;
    while let Some((x, y, z)) = queue.pop_front() {
        if steps >= max_steps { break; }
        steps += 1;

        let (cur_bt, cur_paint) = get(&field, x, y, z);
        if fluid_base(cur_bt) != Some(base) { continue; }
        let level = fluid_level(cur_bt);

        // Down: an open (air) or non-full same-fluid cell below always wins — becomes a full source,
        // no lateral spread this pop (mirrors `updateNode`'s early return on that branch).
        if z - 1 >= z_min {
            let (below_bt, _) = get(&field, x, y, z - 1);
            let below_open = below_bt == 0 || fluid_base(below_bt).is_some();
            if below_open {
                if fluid_level(below_bt) < 4 {
                    field.insert((x, y, z - 1), (fluid_type_for(base, 4), cur_paint));
                    queue.push_back((x, y, z - 1));
                }
                continue;
            }
        }

        // Out: only once the floor below is blocked does the cell spread laterally, and only above
        // the minimum ¼ level (matches `if(level==1) return`).
        if level <= 1 { continue; }
        for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
            let (nx, ny) = (x + dx, y + dy);
            if nx < x1 || nx > x2 || ny < y1 || ny > y2 { continue; }
            let (n_bt, _) = get(&field, nx, ny, z);
            let n_open = n_bt == 0;
            let n_lower = fluid_base(n_bt) == Some(base) && fluid_level(n_bt) < level - 1;
            if n_open || n_lower {
                field.insert((nx, ny, z), (fluid_type_for(base, level - 1), cur_paint));
                queue.push_back((nx, ny, z));
            }
        }
    }

    field.into_iter()
        .filter(|&((x, y, z), (bt, paint))| get_block_at(world, x, y, z) != (bt, paint))
        .map(|((x, y, z), (bt, paint))| (x, y, z, bt, paint))
        .collect()
}

/// Grow water/lava flow from existing source blocks within the selection, reproducing the game's own
/// falling/spreading rule via `simulate_fluid_field`. `include_existing_sources` also re-seeds from any
/// partial fluid already in the selection (resuming a prior run after the terrain changed) instead of
/// only full source blocks.
#[tauri::command(async)]
fn simulate_flow(
    x1: i32, y1: i32, x2: i32, y2: i32,
    z_min: i32, z_max: i32,
    include_existing_sources: bool,
    base: u8,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    if base != 20 && base != 23 {
        return Err("base must be 20 (water) or 23 (lava)".into());
    }
    let mut ws = write_ws(&state);
    let sel = Selection::open(&ws, [x1, y1, x2, y2, z_min, z_max], VolumeCap::Edit)?;
    // Seed only from inside the selection, but let the flow spread up to 3 cells past its edges — a
    // level-4 source's full ¾/½/¼ falloff radius — so a snug selection drawn tight around the source
    // doesn't clip the outer ripple rings (the reported "last 1–2 flow states missing"). Mirrors the
    // tree-canopy ±3 spill: out-of-world writes no-op and `affected_chunk_coords` clamps, so padding
    // past the world edge is safe. A shaped mask keeps the spread inside its footprint (write-back
    // skips masked cells), so this only widens the plain-rectangle case.
    const FLOW_SPILL: i32 = 3;
    let (fx1, fy1) = ((x1 - FLOW_SPILL).max(0), (y1 - FLOW_SPILL).max(0));
    let (fx2, fy2) = (x2 + FLOW_SPILL, y2 + FLOW_SPILL);
    // The flood grid covers the padded rect over the full z range — cap it like any other volume op.
    validate_volume(fx2 - fx1 + 1, fy2 - fy1 + 1, z_max - z_min + 1)?;
    let label = format!(
        "Simulate {} flow ({}×{})",
        if base == 20 { "water" } else { "lava" }, sel.width(), sel.height(),
    );
    with_edit(&mut ws, &label, (fx1, fy1, fx2, fy2), |world| {
        simulate_flow_inner(world, x1, y1, x2, y2, fx1, fy1, fx2, fy2, z_min, z_max, include_existing_sources, base, sel.mask.as_ref());
        Ok(())
    })
}

/// Core of `simulate_flow`: scan the *selection* rect (`sx1..sx2`) for seed cells (mask-aware), run
/// the flood over the wider *flood* rect (`fx1..fx2`, the selection padded by the falloff radius), then
/// write back only the cells the mask still covers (the engine itself only knows the rect bbox).
#[allow(clippy::too_many_arguments)]
fn simulate_flow_inner(
    world: &mut EditView,
    sx1: i32, sy1: i32, sx2: i32, sy2: i32,
    fx1: i32, fy1: i32, fx2: i32, fy2: i32,
    z_min: i32, z_max: i32,
    include_existing_sources: bool, base: u8, mask: Option<&SelectionMask>,
) {
    let mut sources = Vec::new();
    for wx in sx1..=sx2 {
        for wy in sy1..=sy2 {
            if mask.is_some_and(|m| !m.contains(wx, wy)) { continue; }
            for wz in z_min..=z_max {
                let (bt, paint) = get_block_at(world, wx, wy, wz);
                if fluid_base(bt) != Some(base) { continue; }
                if fluid_level(bt) == 4 || include_existing_sources {
                    sources.push((wx, wy, wz, bt, paint));
                }
            }
        }
    }
    if sources.is_empty() { return; }
    let writes = simulate_fluid_field(world, fx1, fy1, fx2, fy2, z_min, z_max, &sources, base, FLOW_MAX_STEPS);
    for (wx, wy, wz, bt, paint) in writes {
        if mask.is_some_and(|m| !m.contains(wx, wy)) { continue; }
        set_block_abs(world, wx, wy, wz, bt, paint);
    }
}

/// Bucket-fills an enclosed basin: floods air cells 6-connected from `(click_x,click_y,click_z)`,
/// bounded to the selection rect and `z <= target_z`, then fills every reached cell with full-level
/// fluid. A lightweight surface pass softens the shoreline: any top-layer (`z == target_z`) cell that
/// borders a non-flooded neighbor in-plane (a wall, or the selection/mask boundary) downgrades to ¾
/// instead of staying a flat source. Errors if the click cell isn't air, or if the flood exceeds
/// `POOL_FILL_MAX_CELLS` cells — the basin isn't fully enclosed within the selection.
#[tauri::command(async)]
#[allow(clippy::too_many_arguments)]
fn pool_fill(
    x1: i32, y1: i32, x2: i32, y2: i32,
    click_x: i32, click_y: i32, click_z: i32,
    target_z: i32,
    base: BlockId,
    paint: PaintId,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    let (base, paint) = (base.get(), paint.get());
    if base != 20 && base != 23 {
        return Err("base must be 20 (water) or 23 (lava)".into());
    }
    let mut ws = write_ws(&state);
    let max_z = ws.world.as_ref().map(world_max_z).unwrap_or(63);
    if x1 < 0 || y1 < 0 || x2 < x1 || y2 < y1 {
        return Err("Invalid XY bounds: x1/y1 must be >= 0 and x2/y2 >= x1/y1".into());
    }
    if click_x < x1 || click_x > x2 || click_y < y1 || click_y > y2 {
        return Err("Floor click must be inside the selection".into());
    }
    if click_z < 0 || click_z > max_z || target_z < 0 || target_z > max_z {
        return Err(format!("Z must be within 0..={max_z}"));
    }
    if target_z < click_z {
        return Err("Target water level must be at or above the floor click".into());
    }
    let mask = active_mask(&ws, x1, y1, x2, y2);
    let rect = (x1, y1, x2, y2);
    let label = format!("Pool fill ({}×{})", x2 - x1 + 1, y2 - y1 + 1);
    with_edit(&mut ws, &label, rect, |world| {
        pool_fill_inner(world, x1, y1, x2, y2, click_x, click_y, click_z, target_z, base, paint, mask.as_ref())
    })
}

/// Core of `pool_fill`: 3D BFS through air, then flat fill + shoreline rim pass. See `pool_fill` doc.
#[allow(clippy::too_many_arguments)]
fn pool_fill_inner(
    world: &mut EditView,
    x1: i32, y1: i32, x2: i32, y2: i32,
    click_x: i32, click_y: i32, click_z: i32,
    target_z: i32,
    base: u8,
    paint: u8,
    mask: Option<&SelectionMask>,
) -> Result<(), String> {
    if mask.is_some_and(|m| !m.contains(click_x, click_y)) {
        return Err("Floor click must be inside the shaped selection".into());
    }
    let (start_bt, _) = get_block_at(world, click_x, click_y, click_z);
    if start_bt != 0 {
        return Err("Pool Fill must start on an empty (air) cell".into());
    }

    let mut visited: FxHashSet<(i32, i32, i32)> = FxHashSet::default();
    let mut queue: VecDeque<(i32, i32, i32)> = VecDeque::new();
    visited.insert((click_x, click_y, click_z));
    queue.push_back((click_x, click_y, click_z));

    while let Some((cx, cy, cz)) = queue.pop_front() {
        if visited.len() > POOL_FILL_MAX_CELLS {
            return Err(format!(
                "The basin isn't enclosed (the fill passed {POOL_FILL_MAX_CELLS} cells). Check the walls for gaps."
            ));
        }
        for (dx, dy, dz) in [(-1, 0, 0), (1, 0, 0), (0, -1, 0), (0, 1, 0), (0, 0, -1), (0, 0, 1)] {
            let (nx, ny, nz) = (cx + dx, cy + dy, cz + dz);
            if nx < x1 || nx > x2 || ny < y1 || ny > y2 || nz < 0 || nz > target_z { continue; }
            if mask.is_some_and(|m| !m.contains(nx, ny)) { continue; }
            if visited.contains(&(nx, ny, nz)) { continue; }
            let (nbt, _) = get_block_at(world, nx, ny, nz);
            if nbt != 0 { continue; }
            visited.insert((nx, ny, nz));
            queue.push_back((nx, ny, nz));
        }
    }

    let full = fluid_type_for(base, 4);
    for &(cx, cy, cz) in &visited {
        set_block_abs(world, cx, cy, cz, full, paint);
    }
    // Surface pass: soften the shoreline — a top-layer cell touching a non-flooded neighbor becomes ¾.
    let rim = fluid_type_for(base, 3);
    for &(cx, cy, cz) in &visited {
        if cz != target_z { continue; }
        let touches_wall = [(-1, 0), (1, 0), (0, -1), (0, 1)]
            .iter()
            .any(|(dx, dy)| !visited.contains(&(cx + dx, cy + dy, cz)));
        if touches_wall {
            set_block_abs(world, cx, cy, cz, rim, paint);
        }
    }
    Ok(())
}

/// Safety cap on flooded cells for `flood_fill_3d` — a 3D volumetric flood, mirrors `POOL_FILL_MAX_CELLS`.
const FLOOD_FILL_MAX_CELLS: usize = 200_000;

/// Read-only BFS through air connected to `(start_x,start_y,start_z)`, bounded to `limit` cells.
/// Neighbours are ±X/±Y/−Z only — never +Z — so the flood spreads across and down from the start cell
/// and never climbs back above it. Split out from `flood_fill_3d` so it can run against a bare
/// `LoadedWorld` in tests without a `tauri::State` lock (mirrors `pool_fill_inner`'s split).
fn flood_fill_bfs(
    world: &LoadedWorld,
    start_x: i32, start_y: i32, start_z: i32,
    limit: usize,
) -> Result<Vec<(i32, i32, i32)>, String> {
    let ww = (world.w_chunks * 16) as i32;
    let wh = (world.h_chunks * 16) as i32;
    let max_z = world_max_z(world);

    if start_x < 0 || start_x >= ww || start_y < 0 || start_y >= wh || start_z < 0 || start_z > max_z {
        return Err("Start cell is out of bounds".into());
    }
    let (start_bt, _) = get_block_at(world, start_x, start_y, start_z);
    if start_bt != 0 {
        return Err("Flood Fill must start on an empty (air) cell".into());
    }

    let mut visited: FxHashSet<(i32, i32, i32)> = FxHashSet::default();
    let mut queue: VecDeque<(i32, i32, i32)> = VecDeque::new();
    visited.insert((start_x, start_y, start_z));
    queue.push_back((start_x, start_y, start_z));

    'bfs: while let Some((cx, cy, cz)) = queue.pop_front() {
        for (dx, dy, dz) in [(-1, 0, 0), (1, 0, 0), (0, -1, 0), (0, 1, 0), (0, 0, -1)] {
            if visited.len() >= limit { break 'bfs; }
            let (nx, ny, nz) = (cx + dx, cy + dy, cz + dz);
            if nx < 0 || nx >= ww || ny < 0 || ny >= wh || nz < 0 || nz > max_z { continue; }
            if visited.contains(&(nx, ny, nz)) { continue; }
            let (nbt, _) = get_block_at(world, nx, ny, nz);
            if nbt != 0 { continue; }
            visited.insert((nx, ny, nz));
            queue.push_back((nx, ny, nz));
        }
    }
    Ok(visited.into_iter().collect())
}

/// Everything `flood_fill_3d` discovers under the read guard and consumes under the write guard.
struct FloodPlan {
    cells: Vec<(i32, i32, i32)>,
    rect: (i32, i32, i32, i32),
    /// Surface BFS stopped at its cap with matching cells left (22.2); always false for the 3D fill.
    truncated: bool,
}

/// Axiom-style flood fill for the 3D pane: spreads the armed block through air connected to
/// `(start_x,start_y,start_z)`, bounded to `limit` cells. Unlike Pool Fill, no selection or target Z
/// is needed: `limit` is the only safety bound, and an unenclosed basin simply stops at the cap
/// instead of erroring. See `flood_fill_bfs` for the traversal rule.
#[tauri::command(async)]
fn flood_fill_3d(
    start_x: i32, start_y: i32, start_z: i32,
    block_type: BlockId,
    paint: PaintId,
    limit: u32,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    flood_fill_3d_inner(&state, start_x, start_y, start_z, block_type.get(), paint.get(), limit)
}

fn flood_fill_3d_inner(
    state: &AppState,
    start_x: i32, start_y: i32, start_z: i32,
    block_type: u8,
    paint: u8,
    limit: u32,
) -> Result<EditResult, String> {
    if block_type == 0 {
        return Err("Flood Fill can't place air. Arm a block first.".into());
    }
    if (block_type as usize) >= BLOCK_RGB.len() {
        return Err(format!("Invalid block type {block_type}"));
    }
    if paint > 54 {
        return Err(format!("Invalid paint byte {paint}: must be 0–54"));
    }
    let limit = (limit as usize).clamp(1, FLOOD_FILL_MAX_CELLS);

    // Row 18.7: the BFS discovery runs under the *read* guard so tiles/3D fetches aren't stalled
    // behind a 200 k-cell flood; `plan_then_commit` (45.2) re-plans under the write guard if an
    // edit landed in the gap, and refuses if the world was swapped.
    let (mut ws, FloodPlan { cells, rect, .. }) = plan_then_commit(state, "[FLOOD]", |_, world| {
        let cells = flood_fill_bfs(world, start_x, start_y, start_z, limit)?;
        let (mut x_min, mut y_min, mut x_max, mut y_max) = (start_x, start_y, start_x, start_y);
        for &(x, y, _) in &cells {
            x_min = x_min.min(x); y_min = y_min.min(y);
            x_max = x_max.max(x); y_max = y_max.max(y);
        }
        Ok(FloodPlan { cells, rect: (x_min, y_min, x_max, y_max), truncated: false })
    })?;
    let n = cells.len();
    // `flood_fill_bfs` stops as soon as it reaches `limit`, so hitting it exactly (rather than the
    // BFS frontier simply running out first) means the fill was capped, not finished — surface that
    // in the toast label so a small Limit reads as "it stopped" rather than "that's everything".
    let label = if n >= limit {
        format!("Flood fill ({n} blocks, hit the limit)")
    } else {
        format!("Flood fill ({n} blocks)")
    };
    with_edit(&mut ws, &label, rect, |world| {
        for &(x, y, z) in &cells {
            set_block_abs(world, x, y, z, block_type, paint);
        }
        Ok(())
    })
}

/// Maps a normalized 0..1 height sample to a fluid level (1 = ¼ … 4 = full/source).
#[inline]
fn quantize_wavy_level(h01: f64) -> u8 {
    (1.0 + h01.clamp(0.0, 1.0) * 3.0).round().clamp(1.0, 4.0) as u8
}

/// Procedural ripple pattern for a fluid surface: quantizes an fbm noise field to the four fluid
/// levels (full/¾/½/¼) per column — automating the "wavy water" trick players do by hand on
/// high-quality shared worlds. `mode` `"existing"` only re-skins columns whose current topmost block
/// is already the chosen fluid (grows/shrinks the ripple in place); `"fill"` stamps a wavy surface one
/// block above the terrain in every column (flooding dry land), or re-skins in place if that column is
/// already the chosen fluid. `wavelength` is the noise's spatial period in blocks; `amplitude` (0–1)
/// scales how much of the level range the noise spans (0 = flat, 1 = full ¼-to-source swing).
#[tauri::command(async)]
#[allow(clippy::too_many_arguments)]
fn generate_wavy_surface(
    x1: i32, y1: i32, x2: i32, y2: i32,
    base: BlockId,
    paint: PaintId,
    wavelength: f32,
    amplitude: f32,
    seed: Option<u64>,
    mode: String,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    let (base, paint) = (base.get(), paint.get());
    if base != 20 && base != 23 {
        return Err("base must be 20 (water) or 23 (lava)".into());
    }
    if !matches!(mode.as_str(), "existing" | "fill") {
        return Err(format!("Unknown mode '{mode}': must be 'existing' or 'fill'"));
    }
    if !(wavelength > 0.0) {
        return Err("Wavelength must be > 0".into());
    }
    let mut ws = write_ws(&state);
    let max_z = ws.world.as_ref().map(world_max_z).unwrap_or(63);
    if x1 < 0 || y1 < 0 || x2 < x1 || y2 < y1 {
        return Err("Invalid XY bounds: x1/y1 must be >= 0 and x2/y2 >= x1/y1".into());
    }
    let seed = seed.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as u64
    });
    let mask = active_mask(&ws, x1, y1, x2, y2);
    let rect = (x1, y1, x2, y2);
    let label = format!(
        "Wavy {} surface ({}×{})",
        if base == 20 { "water" } else { "lava" }, x2 - x1 + 1, y2 - y1 + 1,
    );
    with_edit(&mut ws, &label, rect, |world| {
        generate_wavy_surface_inner(world, x1, y1, x2, y2, max_z, base, paint, wavelength, amplitude, seed, &mode, mask.as_ref());
        Ok(())
    })
}

/// Core of `generate_wavy_surface`: per column, resolve the target z (mode-dependent), sample fbm
/// noise, quantize to a fluid level, and stamp it.
#[allow(clippy::too_many_arguments)]
fn generate_wavy_surface_inner(
    world: &mut EditView,
    x1: i32, y1: i32, x2: i32, y2: i32, max_z: i32,
    base: u8, paint: u8, wavelength: f32, amplitude: f32, seed: u64, mode: &str,
    mask: Option<&SelectionMask>,
) {
    let sf = natural_sf(seed as u32);
    let wl = (wavelength as f64).max(1.0);
    let amp = (amplitude as f64).clamp(0.0, 1.0);

    for wx in x1..=x2 {
        for wy in y1..=y2 {
            if mask.is_some_and(|m| !m.contains(wx, wy)) { continue; }

            let Some(sz) = surface_z(world, wx, wy) else { continue };
            let (top_bt, _) = get_block_at(world, wx, wy, sz);
            let already_fluid = fluid_base(top_bt) == Some(base);

            let wz = if already_fluid {
                sz // re-skin the existing fluid top in place, whichever mode
            } else if mode == "fill" {
                if sz + 1 > max_z { continue; }
                sz + 1 // flood one block above dry terrain
            } else {
                continue; // "existing" mode: skip columns without a fluid surface already
            };

            let n = fbm2((wx as f64 + sf) / wl, (wy as f64 + sf) / wl, 3); // -1..1
            let h01 = (n * amp + 1.0) / 2.0;
            let level = quantize_wavy_level(h01);
            set_block_abs(world, wx, wy, wz, fluid_type_for(base, level), paint);
        }
    }
}

// ── Prefab serialization ───────────────────────────────────────────────────────

fn serialize_prefab(cb: &Clipboard) -> Vec<u8> {
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;
    let raw = serialize_prefab_raw(cb);
    let mut enc = GzEncoder::new(Vec::new(), Compression::new(6)); // 22.8: ~best's size for a fraction of the time (18.8's level)
    enc.write_all(&raw).unwrap();
    enc.finish().unwrap()
}

/// `.epfab` provenance section tag (ROADMAP-LINK 21.6 §2): `tag[4] len:u32 payload`, appended after
/// the body. Readers skip unknown tags and treat a truncated section as the end of the walk.
const EPFAB_TAG_ORGN: &[u8; 4] = b"ORGN";
const EPFAB_ORGN_LEN: usize = 21;

/// Walk tagged sections in `tail` and return the first valid `ORGN`. Unknown tags are skipped; a
/// truncated section ends the walk silently (the prefab is still valid, just without provenance).
fn parse_epfab_sections(tail: &[u8]) -> Option<PrefabOrigin> {
    let mut i = 0usize;
    while tail.len().saturating_sub(i) >= 8 {
        let tag = &tail[i..i + 4];
        let len = u32::from_le_bytes(tail[i + 4..i + 8].try_into().unwrap()) as usize;
        let start = i + 8;
        let end = start.checked_add(len)?;
        if end > tail.len() { return None; }
        if tag == EPFAB_TAG_ORGN && len >= EPFAB_ORGN_LEN {
            let p = &tail[start..end];
            return Some(PrefabOrigin {
                ax: i32::from_le_bytes(p[0..4].try_into().unwrap()),
                ay: i32::from_le_bytes(p[4..8].try_into().unwrap()),
                az: i32::from_le_bytes(p[8..12].try_into().unwrap()),
                source: p[12],
                rtid: u64::from_le_bytes(p[13..21].try_into().unwrap()),
            });
        }
        i = end;
    }
    None
}

/// The pre-gzip bytes of a prefab — split out so the golden fixture test can pin the exact layout
/// (gzip output isn't byte-stable across flate2 versions; the raw container is the contract).
fn serialize_prefab_raw(cb: &Clipboard) -> Vec<u8> {
    let n = (cb.width * cb.height * cb.depth) as usize;
    // A shaped prefab uses EPFAB\x02, appending a per-column footprint after the dense arrays.
    // Rectangular prefabs stay on EPFAB\x01 byte-for-byte, so existing files and older builds are
    // unaffected (the format is forward-compatible only, which is fine for a private tool).
    let mask_bytes: Option<&[u8]> = cb.mask.as_deref();
    let version: u8 = if mask_bytes.is_some() { 2 } else { 1 };
    let mut raw = Vec::with_capacity(22 + 2 * n + mask_bytes.map_or(0, |m| 1 + m.len()));
    raw.extend_from_slice(b"EPFAB");
    raw.push(version);
    for v in [cb.width, cb.height, cb.depth, cb.z_anchor] {
        raw.extend_from_slice(&v.to_le_bytes());
    }
    raw.extend_from_slice(&cb.block_types);
    raw.extend_from_slice(&cb.paints);
    if let Some(m) = mask_bytes {
        // Flag byte reserves room for a future maskless EPFAB\x02 (flag 0); today it's always 1.
        raw.push(1u8);
        raw.extend_from_slice(m);
    }
    if let Some(o) = cb.origin {
        raw.extend_from_slice(EPFAB_TAG_ORGN);
        raw.extend_from_slice(&(EPFAB_ORGN_LEN as u32).to_le_bytes());
        for v in [o.ax, o.ay, o.az] { raw.extend_from_slice(&v.to_le_bytes()); }
        raw.push(o.source);
        raw.extend_from_slice(&o.rtid.to_le_bytes());
    }
    raw
}

/// Largest prefab `deserialize_prefab` accepts (voxels). `save_prefab` refuses anything above it,
/// since the clipboard limit (`MAX_CLIPBOARD_VOLUME`) is 4x larger and such a file could never reload.
const MAX_PREFAB_VOXELS: i64 = 64 * 1024 * 1024;

fn check_prefab_savable(cb: &Clipboard) -> Result<(), String> {
    let vol = (cb.width as i64).saturating_mul(cb.height as i64).saturating_mul(cb.depth as i64);
    if vol > MAX_PREFAB_VOXELS {
        return Err(format!(
            "Prefab is {vol} blocks; prefabs are limited to {MAX_PREFAB_VOXELS} blocks (a larger file could not be loaded again). Copy a smaller region."
        ));
    }
    Ok(())
}

/// Remove `<dest>.savetmp`, `<dest>.bak.tmp` and `<dest>.bak.zip.tmp` left by a save/backup that crashed mid-write
/// (and, for an `*.emod`, the container writers' `.compact`/`.creating`/`.converting`/`.spill`).
/// Run at open time (after `recover_wal`), when nothing of ours is mid-save on this path.
///
/// 21.14: another running instance may be mid-save of the same world, so a temp touched within
/// `ORPHAN_TEMP_MIN_AGE` is left alone (a live save keeps modifying it; a crashed one goes stale and
/// is swept on the next open).
fn sweep_orphan_save_temps(dest: &std::path::Path) {
    sweep_orphan_save_temps_aged(dest, std::time::Duration::from_secs(120));
}

fn sweep_orphan_save_temps_aged(dest: &std::path::Path, min_age: std::time::Duration) {
    let emod_exts = if emod::is_emod_path(dest) { &emod::ORPHAN_SUFFIXES[..] } else { &[] };
    for ext in [".savetmp", ".bak.tmp", ".bak.zip.tmp"].iter().chain(emod_exts) {
        let mut p = dest.as_os_str().to_owned();
        p.push(ext);
        let p = std::path::PathBuf::from(p);
        let age = fs::metadata(&p).and_then(|m| m.modified()).ok()
            .and_then(|t| t.elapsed().ok()).unwrap_or(std::time::Duration::MAX);
        if age >= min_age { let _ = fs::remove_file(&p); }
    }
}

/// Index of the first `.eden` entry (by name, case-insensitive) in a world zip, else entry 0.
fn pick_world_zip_entry<R: std::io::Read + std::io::Seek>(archive: &mut zip::ZipArchive<R>) -> usize {
    for i in 0..archive.len() {
        if let Ok(e) = archive.by_index_raw(i) {
            if !e.is_dir() && e.name().to_ascii_lowercase().ends_with(".eden") { return i; }
        }
    }
    0
}

fn deserialize_prefab(data: &[u8]) -> Result<Clipboard, String> {
    use std::borrow::Cow;
    // Auto-detect gzip (new compressed format) vs raw (legacy uncompressed).
    // Cap the decompressed size so a tiny "gzip bomb" .epfab can't expand to gigabytes. The largest
    // legitimate prefab is 22-byte header + 2 bytes per voxel + an optional 1-byte flag and a
    // width*height footprint bitset (≤ voxels/8, and ≤ MAX_CELLS/8 in the worst case).
    const MAX_CELLS: i64 = MAX_PREFAB_VOXELS;
    const MAX_DECOMPRESSED: u64 = 22 + 2 * MAX_CELLS as u64 + 1 + MAX_CELLS as u64 / 8;
    let raw: Cow<[u8]> = if data.starts_with(&[0x1f, 0x8b]) {
        use flate2::read::GzDecoder;
        use std::io::Read;
        let mut out = Vec::new();
        GzDecoder::new(data).take(MAX_DECOMPRESSED + 1).read_to_end(&mut out)
            .map_err(|e| format!("Failed to decompress prefab: {e}"))?;
        if out.len() as u64 > MAX_DECOMPRESSED {
            return Err("Prefab is too large".into());
        }
        Cow::Owned(out)
    } else {
        Cow::Borrowed(data)
    };
    let data = raw.as_ref();
    if data.len() < 22 || &data[0..5] != b"EPFAB" {
        return Err("Not a valid .epfab file".into());
    }
    let version = data[5];
    if version != 1 && version != 2 {
        return Err("Unsupported .epfab version".into());
    }
    let width    = i32::from_le_bytes(data[6..10].try_into().unwrap());
    let height   = i32::from_le_bytes(data[10..14].try_into().unwrap());
    let depth    = i32::from_le_bytes(data[14..18].try_into().unwrap());
    let z_anchor = i32::from_le_bytes(data[18..22].try_into().unwrap());
    if width <= 0 || height <= 0 || depth <= 0 {
        return Err("Corrupt or truncated .epfab file".into());
    }
    // Volume in i64 so the multiply can't overflow i32 (which would wrap to a small n and pass the
    // truncation check with a bogus header). Cap it so a hostile header can't request a huge alloc.
    let vol = width as i64 * height as i64 * depth as i64;
    if vol > MAX_CELLS {
        return Err("Prefab dimensions too large".into());
    }
    let n = vol as usize;
    if data.len() < 22 + 2 * n {
        return Err("Corrupt or truncated .epfab file".into());
    }
    // EPFAB\x02 appends a per-column footprint: a 1-byte presence flag + a row-major width*height
    // bitset. v1 has no such section and stays rectangular (mask None). A malformed/short mask is
    // treated as "no shape" rather than an error — the prefab is still a valid full-box paste.
    // `body_end` is where tagged sections begin (§2); `None` = a malformed v2 tail, so no walk.
    let (mask, body_end) = if version == 2 {
        let mask_len = (width as usize * height as usize).div_ceil(8);
        let flag_off = 22 + 2 * n;
        if data.len() >= flag_off + 1 + mask_len && data[flag_off] == 1 {
            (Some(data[flag_off + 1..flag_off + 1 + mask_len].to_vec()), Some(flag_off + 1 + mask_len))
        } else if data.len() > flag_off && data[flag_off] == 0 {
            (None, Some(flag_off + 1))
        } else {
            (None, None)
        }
    } else {
        (None, Some(22 + 2 * n)) // .epfab v1 is rectangular — prefabs drop any shape (see Clipboard::mask)
    };
    let origin = body_end.and_then(|e| parse_epfab_sections(&data[e..]));
    Ok(Clipboard {
        width, height, depth, z_anchor,
        block_types: data[22..22 + n].to_vec(),
        paints:      data[22 + n..22 + 2 * n].to_vec(),
        mask,
        origin,
    })
}

#[tauri::command(async)]
fn save_prefab(path: String, state: tauri::State<'_, AppState>) -> Result<Vec<String>, String> {
    let _clip = clipboard_shared();
    let ws = read_ws(&state);
    save_prefab_ws(&ws, std::path::Path::new(&path))
}

/// `save_prefab` over a borrowed state, so a test drives the real path (audit C-13: a block byte
/// ≥ 128 from a damaged world or a crafted `.epfab` used to panic the tally *after* the file was written).
fn save_prefab_ws(ws: &WorldState, path: &std::path::Path) -> Result<Vec<String>, String> {
    let cb = ws.clipboard.as_ref().ok_or("Clipboard is empty")?;
    check_prefab_savable(cb)?;
    let bytes = serialize_prefab(cb);
    atomic_write(path, &bytes)?;
    let mut counts = [0u32; 128];
    for &b in &cb.block_types {
        if let Some(c) = counts.get_mut(b as usize) { *c += 1; }
    }
    Ok(risky_block_warnings(&counts))
}

#[tauri::command(async)]
fn load_prefab(path: String, state: tauri::State<'_, AppState>) -> Result<ClipboardInfo, String> {
    let data = fs::read(&path).map_err(|e| format!("Failed to read prefab: {e}"))?;
    let cb   = deserialize_prefab(&data)?;
    let info = cb.info();
    let _clip = clipboard_exclusive();
    let mut ws = write_ws(&state);
    ws.clipboard = Some(cb);
    Ok(info)
}

// ── Prefab library panel (E4) ───────────────────────────────────────────────
//
// A dockable panel that lists .epfab files from a user-chosen (or app-default) folder,
// with thumbnails and click-to-arm-paste. Read-only scan of the filesystem — doesn't
// touch WorldState except through the existing load_prefab command when a thumbnail is
// clicked (unchanged, still stages into the clipboard).

#[derive(Serialize)]
struct PrefabEntry {
    name: String,
    path: String,
    width: i32,
    height: i32,
    depth: i32,
    /// Last-modified time, milliseconds since the Unix epoch (0 if unavailable). Used by the
    /// gallery for "Newest" sorting and as a thumbnail-cache key so unchanged files aren't
    /// re-rendered on every re-list.
    modified: u64,
}

/// File mtime in milliseconds since the Unix epoch, or 0 if unavailable.
fn file_mtime_ms(path: &std::path::Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `<app_data_dir>/prefabs` — created on demand. Used when the user hasn't set a custom
/// `prefabDirectory` in Settings (mirrors the autosave sidecar's app-data-dir pattern).
#[tauri::command]
fn get_default_prefab_dir(app: tauri::AppHandle) -> Result<String, String> {
    use tauri::Manager;
    let dir = app.path().app_data_dir().map_err(|e| format!("Failed to resolve app data dir: {e}"))?.join("prefabs");
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create prefabs dir: {e}"))?;
    Ok(dir.to_string_lossy().into_owned())
}

/// Reads just enough of each .epfab file to report its dimensions — decodes the gzip
/// stream but only until the 22-byte header is available, not the (much larger)
/// block/paint payload.
fn read_prefab_header(path: &std::path::Path) -> Option<(i32, i32, i32)> {
    use std::io::Read;
    let mut magic = [0u8; 2];
    fs::File::open(path).ok()?.read_exact(&mut magic).ok()?;
    let mut header = [0u8; 22];
    if magic == [0x1f, 0x8b] {
        // Gzip-compressed (current format) — decode just the header.
        use flate2::read::GzDecoder;
        GzDecoder::new(fs::File::open(path).ok()?).read_exact(&mut header).ok()?;
    } else {
        // Legacy uncompressed .epfab (still loadable by deserialize_prefab). Reading it as gzip
        // would fail and drop it from the gallery, so read the raw header directly.
        fs::File::open(path).ok()?.read_exact(&mut header).ok()?;
    }
    // Accept both the rectangular v1 and the shaped v2 header (dims sit at identical offsets).
    if &header[0..5] != b"EPFAB" || !matches!(header[5], 1 | 2) { return None; }
    let width  = i32::from_le_bytes(header[6..10].try_into().ok()?);
    let height = i32::from_le_bytes(header[10..14].try_into().ok()?);
    let depth  = i32::from_le_bytes(header[14..18].try_into().ok()?);
    if width <= 0 || height <= 0 || depth <= 0 { return None; }
    Some((width, height, depth))
}

/// Scans `dir` (non-recursive) for `.epfab` files and reports their dimensions.
/// Skips anything that fails to parse rather than erroring the whole listing.
#[tauri::command(async)]
fn list_prefabs(dir: String) -> Result<Vec<PrefabEntry>, String> {
    let entries = fs::read_dir(&dir).map_err(|e| format!("Failed to read prefab directory: {e}"))?;
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("epfab") { continue; }
        let Some((width, height, depth)) = read_prefab_header(&path) else { continue };
        let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("prefab").to_string();
        let modified = file_mtime_ms(&path);
        out.push(PrefabEntry { name, path: path.to_string_lossy().into_owned(), width, height, depth, modified });
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    Ok(out)
}

/// Delete a `.epfab` file from disk. Guards on the extension so a bad `path` can't be used to
/// remove arbitrary files. Does not touch WorldState.
#[tauri::command(async)]
fn delete_prefab(path: String) -> Result<(), String> {
    let p = std::path::Path::new(&path);
    if p.extension().and_then(|e| e.to_str()) != Some("epfab") {
        return Err("Not a prefab file".into());
    }
    fs::remove_file(p).map_err(|e| format!("Failed to delete prefab: {e}"))
}

/// Rename a `.epfab` file to `new_name` (a bare stem, no path/extension) within its own folder.
/// Sanitizes the new name and returns the new full path. Errors if the target already exists so
/// the caller can decide whether to overwrite via a fresh save.
#[tauri::command(async)]
fn rename_prefab(path: String, new_name: String) -> Result<String, String> {
    let src = std::path::Path::new(&path);
    if src.extension().and_then(|e| e.to_str()) != Some("epfab") {
        return Err("Not a prefab file".into());
    }
    let stem: String = new_name.trim().chars().filter(|c| !matches!(c, '/' | '\\')).collect();
    let stem = stem.trim_end_matches(".epfab").trim();
    if stem.is_empty() { return Err("Name cannot be empty".into()); }
    let parent = src.parent().ok_or("Prefab has no parent folder")?;
    let dst = parent.join(format!("{stem}.epfab"));
    if dst == src { return Ok(dst.to_string_lossy().into_owned()); }
    if dst.exists() { return Err(format!("A prefab named “{stem}” already exists")); }
    rename_logged(src, &dst).map_err(|e| format!("Failed to rename prefab: {e}"))?;
    Ok(dst.to_string_lossy().into_owned())
}

/// Whether a file exists at `path` — the save-prefab overwrite warning, the Save As extension
/// check, and the recent-files "is it still there" probe.
#[tauri::command]
fn path_exists(path: String) -> bool {
    std::path::Path::new(&path).exists()
}

/// Canonical block/paint colour tables, shipped to the frontend at startup so the TS side
/// (`blockDefs.ts`) never hand-mirrors these values. Ends the Rust↔TS dual-maintenance drift (C6).
///
/// The tables themselves live in the shared `voxel-core` crate; only this IPC wrapper is
/// app-specific, which is what keeps that crate free of a Tauri dependency (plan PR-C).
#[tauri::command]
fn get_block_tables() -> colors::BlockTables {
    colors::block_tables()
}

/// Top-down thumbnail for a prefab file on disk — doesn't touch the clipboard or undo state.
#[tauri::command(async)]
fn render_prefab_thumbnail(path: String, state: tauri::State<'_, AppState>) -> Result<PreviewData, String> {
    let data = fs::read(&path).map_err(|e| format!("Failed to read prefab: {e}"))?;
    let cb = deserialize_prefab(&data)?;
    let ws = read_ws(&state);
    let sky = ws.world.as_ref().map(|w| w.sky).unwrap_or(0);
    Ok(render_clipboard_preview_inner(&cb, sky, clipboard_preview_lod(&cb, Some(CLIPBOARD_PREVIEW_MAX_SIDE), None)))
}

// ── Texture pack commands ────────────────────────────────────────────────────

struct TexturePackInfo {
    rows: u32,
    tile: u32,
    /// Number of full-color tiles N; a block's grayscale (painted) row = color_row + this offset.
    gray_row_offset: u32,
    atlas: Vec<u8>,
    name_to_row: HashMap<String, u32>,
}

#[derive(serde::Serialize)]
struct TexturePackHeader {
    rows: u32,
    tile: u32,
    gray_row_offset: u32,
    name_to_row: HashMap<String, u32>,
}

impl tauri::ipc::IpcResponse for TexturePackInfo {
    fn body(self) -> tauri::Result<tauri::ipc::InvokeResponseBody> {
        let header = TexturePackHeader {
            rows: self.rows, tile: self.tile,
            gray_row_offset: self.gray_row_offset,
            name_to_row: self.name_to_row,
        };
        ipc_envelope_one(&header, self.atlas)
    }
}

/// Install a freshly loaded pack in AppState and return its atlas payload.
fn install_texture_pack(pack: texturepack::TexturePack, state: &AppState) -> TexturePackInfo {
    let info = TexturePackInfo {
        rows: pack.atlas_rows,
        tile: pack.tile,
        gray_row_offset: pack.gray_row_offset,
        atlas: pack.atlas_rgba.clone(),
        name_to_row: pack.name_to_row.clone(),
    };
    write_ws(state).texture_pack = Some(pack);
    info
}

/// Load a texture pack zip and return the atlas RGBA + name→row map.
/// The pack is stored in AppState (world-independent) and automatically used by subsequent
/// get_chunk_geometry calls.
#[tauri::command(async)]
fn load_texture_pack(path: String, state: tauri::State<'_, AppState>) -> Result<TexturePackInfo, String> {
    Ok(install_texture_pack(texturepack::load_pack(&path)?, &state))
}

/// Load the pack bundled with the app (`default-textures/default.zip`, a Tauri resource) — what
/// the 3D views and block picker use when the user hasn't chosen their own.
#[tauri::command(async)]
fn load_default_texture_pack(app: tauri::AppHandle, state: tauri::State<'_, AppState>) -> Result<TexturePackInfo, String> {
    use tauri::Manager;
    let path = app.path()
        .resolve("default-textures/default.zip", tauri::path::BaseDirectory::Resource)
        .map_err(|e| format!("Failed to resolve the bundled texture pack: {e}"))?;
    Ok(install_texture_pack(texturepack::load_pack(&path.to_string_lossy())?, &state))
}

// ── App entry point ────────────────────────────────────────────────────────────

#[cfg_attr(mobile, tauri::mobile_entry_point)]
// ── Terrain helpers ───────────────────────────────────────────────────────────



/// Bulk column read: fills `out_bt[0..depth]`/`out_paint[0..depth]` with the block/paint bytes at
/// world column `(wx,wy)`, z levels `z0..z0+depth` (audit M8). One chunk lookup for the whole column
/// instead of one per voxel, and each run that stays within a single 16-z band (the common case) is
/// a slice `copy_from_slice` instead of `depth` indexed reads — `addr + band*8192 + lx*256 + ly*16 +
/// lz` means 16 consecutive `lz` are contiguous bytes in both the block and paint half. Falls back to
/// a per-byte, bounds-checked copy only for the tail of a short chunk span (rare — see `chunk_span`;
/// well-formed worlds have none), so behaviour matches `read_block_abs`/`read_paint_abs` exactly,
/// including the "missing chunk / past a short span → 0" convention. Caller guarantees
/// `0 <= z0` and `z0 + depth <= world.num_bands * 16` (both callers derive this from an
/// already-validated selection).
fn read_column_bulk(world: &LoadedWorld, wx: i32, wy: i32, z0: i32, depth: i32, out_bt: &mut [u8], out_paint: &mut [u8]) {
    let cx = wx.div_euclid(16) + world.min_x;
    let cy = wy.div_euclid(16) + world.min_y;
    // One chunk slice for the whole column (37.N1b): everything below indexes inside it, so no
    // access crosses a `WorldBytes` region. `chunk.len()` is the chunk's span (`cend - addr`).
    let Some(chunk) = world.chunk_bytes(cx, cy) else {
        out_bt.fill(0);
        out_paint.fill(0);
        return;
    };
    let clen = chunk.len();
    let lx = wx.rem_euclid(16) as usize;
    let ly = wy.rem_euclid(16) as usize;
    let depth = depth as usize;
    let mut z = z0 as usize;
    let mut i = 0usize;
    while i < depth {
        let band = z / 16;
        let lz0 = z % 16;
        let run = (16 - lz0).min(depth - i);
        let bt_start = band * 8192 + lx * 256 + ly * 16 + lz0;
        let pt_start = bt_start + 4096;
        if pt_start + run <= clen {
            out_bt[i..i + run].copy_from_slice(&chunk[bt_start..bt_start + run]);
            out_paint[i..i + run].copy_from_slice(&chunk[pt_start..pt_start + run]);
        } else {
            for k in 0..run {
                let (bi, pi) = (bt_start + k, pt_start + k);
                out_bt[i + k] = if pi < clen { chunk[bi] } else { 0 };
                out_paint[i + k] = if pi < clen { chunk[pi] } else { 0 };
            }
        }
        z += run;
        i += run;
    }
}

/// Bulk column write: the write-side twin of `read_column_bulk` (audit M8). Writes
/// `bt[0..depth]`/`paint[0..depth]` to world column `(wx,wy)`, z levels `z0..z0+depth`, one chunk
/// lookup and per-band `copy_from_slice` instead of `depth` calls to `set_block_abs`. Silently drops
/// writes to a missing chunk or past a short chunk span's tail, exactly like `set_block_abs`. Same
/// caller-guaranteed `z0`/`depth` bounds as `read_column_bulk`.
fn write_column_bulk(world: &mut impl VoxelViewMut, wx: i32, wy: i32, z0: i32, depth: i32, bt: &[u8], paint: &[u8]) {
    let (mnx, mny) = world.chunk_origin();
    let cx = wx.div_euclid(16) + mnx;
    let cy = wy.div_euclid(16) + mny;
    if !world.has_chunk(cx, cy) { return; }
    let col = wx.rem_euclid(16) as usize * 256 + wy.rem_euclid(16) as usize * 16;
    let depth = depth as usize;
    let mut z = z0 as usize;
    let mut i = 0usize;
    while i < depth {
        let band = z / 16;
        let lz0 = z % 16;
        let run = (16 - lz0).min(depth - i);
        let (b0, p0) = (col + lz0, col + lz0 + 4096);
        let (src_bt, src_pt) = (&bt[i..i + run], &paint[i..i + run]);
        z += run;
        i += run;
        // Compare first (18.12): an unchanged run asks for no writable band.
        let Some(cur) = world.band_bytes(cx, cy, band) else { continue };
        if p0 + run <= cur.len() && cur[b0..b0 + run] == *src_bt && cur[p0..p0 + run] == *src_pt { continue; }
        let Some(dst) = world.band_bytes_mut(cx, cy, band) else { continue };
        if p0 + run <= dst.len() {
            dst[b0..b0 + run].copy_from_slice(src_bt);
            dst[p0..p0 + run].copy_from_slice(src_pt);
        } else {
            // A short-span chunk's tail: write only the cells the band actually owns.
            for k in 0..run {
                if p0 + k < dst.len() {
                    dst[b0 + k] = src_bt[k];
                    dst[p0 + k] = src_pt[k];
                }
            }
        }
    }
}

/// Raise or lower a terrain column to target_z.
/// Raising: an explicit fill block is used verbatim; otherwise the surface block is
/// preserved as the cap and — for grass — the body below is layered with dirt so tall
/// raises look like natural ground (grass skin over a dirt core) rather than a solid
/// pillar of grass. Lowering deletes blocks above the new surface.
fn sculpt_column(world: &mut impl VoxelViewMut, wx: i32, wy: i32, cur_z: i32, target_z: i32, max_z: i32, surf_bt: u8, surf_paint: u8, fill_bt: Option<u8>, fill_paint: Option<u8>) {
    let target_z = target_z.clamp(1, max_z);
    if target_z == cur_z { return; }
    if target_z > cur_z {
        match fill_bt {
            Some(bt) => {
                let paint = fill_paint.unwrap_or(surf_paint);
                for z in (cur_z + 1)..=target_z {
                    set_block_abs(world, wx, wy, z, bt, paint);
                }
            }
            None if surf_bt == 8 => {
                // Grass surface → dirt body + grass cap (block layering for tall raises).
                for z in (cur_z + 1)..target_z {
                    set_block_abs(world, wx, wy, z, 3, 0);
                }
                set_block_abs(world, wx, wy, target_z, 8, surf_paint);
            }
            None => {
                for z in (cur_z + 1)..=target_z {
                    set_block_abs(world, wx, wy, z, surf_bt, surf_paint);
                }
            }
        }
    } else {
        for z in (target_z + 1)..=cur_z {
            set_block_abs(world, wx, wy, z, 0, 0);
        }
    }
}

/// Cubic smoothstep on a clamped [0,1] input.
#[inline]
fn smoothstep01(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Brush falloff curve: maps normalised depth `t` (0 = rim, 1 = core) → weight, per profile.
/// "smooth" = smoothstep dome (default); "linear" = cone; "sphere" = round bulge (rises fast
/// off the rim); "sharp" = narrow core over a wide soft skirt.
#[inline]
fn falloff_dome(t: f64, profile: &str) -> f64 {
    let t = t.clamp(0.0, 1.0);
    match profile {
        "linear" => t,
        "sphere" => (t * (2.0 - t)).sqrt(),
        "sharp"  => t * t,
        _        => t * t * (3.0 - 2.0 * t),
    }
}

/// 8-connected neighbour offsets, cardinals first (weight 1.0) then diagonals (√½).
const SCULPT_KERNEL: [((i32, i32), f64); 8] = [
    ((-1, 0), 1.0), ((1, 0), 1.0), ((0, -1), 1.0), ((0, 1), 1.0),
    ((-1, -1), 0.70710677), ((-1, 1), 0.70710677), ((1, -1), 0.70710677), ((1, 1), 0.70710677),
];

// ── Sculpt terrain command ────────────────────────────────────────────────────

#[derive(serde::Deserialize, Clone)]
struct SculptPoint { x: i32, y: i32 }

/// Parameters for the volumetric `rock`/`carve` sculpt modes (see `field_stamp`). One bundle
/// instead of several more positional args on the already-25-argument `sculpt_terrain`.
#[derive(serde::Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct RockParams {
    /// Displacement amplitude of the domain-warped fBm noise added to the base ellipsoid field,
    /// as a fraction of the fillet radius (`r_min`).
    noisiness: f64,
    /// Feature scale (world blocks) of that noise — larger = broader/blobbier, smaller = jagged.
    noise_radius: f64,
    /// Gaussian-ish blur strength (box-blur ×3 sigma), applied only to the noise displacement
    /// buffer (never to the analytic ellipsoid/terrain SDF) — the step that turns granular noise
    /// into cohesive lumps without sphericalizing the whole mass.
    smoothing: f64,
    /// Fillet radius between rock and terrain (in blocks, via `k = meld * 0.3 * r_min`, clamped
    /// 1..=14) — the smooth-min/-max blend width where rock flares into ground / carve rims roll
    /// over, replacing the old additive "flood the interior" meld.
    meld: f64,
    /// Vertical/horizontal radius ratio of the base ellipsoid (< 1 = squashed, never a sphere).
    flatten: f64,
    /// Fraction of the ellipsoid's vertical half-extent buried below the anchor surface.
    sink: f64,
    /// How strongly the rock's vertical frame near/below the surface drapes to follow local
    /// terrain height (0 = one flat anchor height for the whole blob, 1 = fully terrain-conformal
    /// near the surface) — the higher above the surface a cell is, the less this applies, so the
    /// emergent top keeps its own free-standing form.
    drape: f64,
    /// Amplitude (fraction of `r_min`) of low-frequency Z-only ridged noise added to the field,
    /// producing horizontal sedimentary-bedding ledges.
    strata: f64,
}

impl Default for RockParams {
    fn default() -> Self {
        RockParams {
            noisiness: 0.4, noise_radius: 12.0, smoothing: 1.0, meld: 1.0, flatten: 0.55,
            sink: 0.35, drape: 0.75, strata: 0.5,
        }
    }
}

/// IQ polynomial smooth-min. `k` is the fillet radius in blocks; `k <= 0` degrades to a hard min.
/// Negative = inside/solid by convention for every SDF this file combines with it.
#[inline]
fn smin(a: f64, b: f64, k: f64) -> f64 {
    if k <= 0.0 { return a.min(b); }
    let hh = (0.5 + 0.5 * (b - a) / k).clamp(0.0, 1.0);
    b * (1.0 - hh) + a * hh - k * hh * (1.0 - hh)
}
#[inline]
fn smax(a: f64, b: f64, k: f64) -> f64 { -smin(-a, -b, k) }

/// Separable approximate-Gaussian blur (3 box-blur passes per axis) over a dense `w*h*d` field,
/// box radius derived from `sigma`. This is Rock's cohesion step — it low-passes the noisy
/// ellipsoid+fBm density into large coherent forms before thresholding (§2 of the rock design:
/// without this step the result is granular pepper, not a mass).
fn box_blur3_separable(field: &mut [f32], w: usize, h: usize, d: usize, sigma: f64) {
    if sigma <= 0.0 { return; }
    let r = (sigma.round() as i32).max(1);
    for _ in 0..3 {
        box_blur_axis(field, w, h, d, r, 0);
        box_blur_axis(field, w, h, d, r, 1);
        box_blur_axis(field, w, h, d, r, 2);
    }
}

fn box_blur_axis(field: &mut [f32], w: usize, h: usize, d: usize, r: i32, axis: u8) {
    let idx = |ix: usize, iy: usize, iz: usize| iz * w * h + iy * w + ix;
    match axis {
        0 => {
            let mut line = vec![0f32; w];
            for iz in 0..d { for iy in 0..h {
                for ix in 0..w { line[ix] = field[idx(ix, iy, iz)]; }
                box_blur_1d(&mut line, r);
                for ix in 0..w { field[idx(ix, iy, iz)] = line[ix]; }
            }}
        }
        1 => {
            let mut line = vec![0f32; h];
            for iz in 0..d { for ix in 0..w {
                for iy in 0..h { line[iy] = field[idx(ix, iy, iz)]; }
                box_blur_1d(&mut line, r);
                for iy in 0..h { field[idx(ix, iy, iz)] = line[iy]; }
            }}
        }
        _ => {
            let mut line = vec![0f32; d];
            for iy in 0..h { for ix in 0..w {
                for iz in 0..d { line[iz] = field[idx(ix, iy, iz)]; }
                box_blur_1d(&mut line, r);
                for iz in 0..d { field[idx(ix, iy, iz)] = line[iz]; }
            }}
        }
    }
}

/// 1D box blur via prefix sums, clamped at the edges (no wraparound).
fn box_blur_1d(line: &mut [f32], r: i32) {
    let n = line.len();
    if n == 0 { return; }
    let mut prefix = vec![0f64; n + 1];
    for i in 0..n { prefix[i + 1] = prefix[i] + line[i] as f64; }
    for i in 0..n {
        let lo = (i as i32 - r).max(0) as usize;
        let hi = (i as i32 + r).min(n as i32 - 1) as usize;
        let sum = prefix[hi + 1] - prefix[lo];
        line[i] = (sum / (hi - lo + 1) as f64) as f32;
    }
}

/// Classify a new top block by local steepness (max height diff to an 8-neighbour): flat →
/// grass, moderate → dirt, steep → stone. Used by the `"stamp"` sculpt mode.
#[inline]
fn classify_by_slope(slope: i32) -> u8 {
    if slope >= 3 { 2 } else if slope == 2 { 3 } else { 8 }
}

/// The XY margin `field_stamp` writes *outside* its nominal `radius` — the wider of the noise
/// blur kernel and the terrain fillet radius, plus one. Derived here rather than inline so the
/// patch rect and the sculpt scratch (which must own every chunk the stamp writes to) are sized
/// from the same arithmetic the stamp itself uses (audit H1).
fn rock_stamp_pad(p: &RockParams, radius: i32) -> i32 {
    let r_xy = (radius.max(1)) as f64;
    let flatten = p.flatten.clamp(0.1, 1.5);
    let r_z = ((r_xy * flatten).round() as i32).max(1);
    let r_min = r_xy.min(r_z as f64);
    let sigma = p.smoothing.clamp(0.0, 5.0);
    let meld_k = p.meld.clamp(0.0, 3.0);
    let k = (meld_k * 0.3 * r_min).clamp(1.0, 14.0);
    let blur_pad = sigma.ceil() as i32 + 1;
    blur_pad.max(k.ceil() as i32) + 1
}

/// The XY rect a stamp with footprint bbox `(x_min..x_max, y_min..y_max)` and optional `dial`
/// can write to. Every heightmap mode writes only inside its own footprint; Rock/Carve stamps a
/// field across `rock_stamp_pad` blocks beyond it (see `field_stamp`), which used to fall outside
/// the `with_edit` snapshot rect entirely — so the outer ring of every rock stamp was applied but
/// never captured for undo. Both the snapshot rect and the sculpt scratch now come from here.
fn sculpt_write_rect(
    mode: SculptMode,
    dial: Option<(i32, i32, i32)>,
    rock: &Option<RockParams>,
    x_min: i32, y_min: i32, x_max: i32, y_max: i32,
) -> (i32, i32, i32, i32) {
    if !mode.is_field() { return (x_min, y_min, x_max, y_max); }
    let (rcx, rcy, rr) = field_dial(dial, (x_min, y_min, x_max, y_max));
    let pad = rock_stamp_pad(&rock.clone().unwrap_or_default(), rr);
    (
        x_min.min(rcx - rr - pad), y_min.min(rcy - rr - pad),
        x_max.max(rcx + rr + pad), y_max.max(rcy + rr + pad),
    )
}

/// The centre and radius a Rock/Carve stamp is centred on: its dial, or — for a stamp without one — the
/// footprint bbox's centre and half-extent. ⚠️ **The single definition**: `sculpt_write_rect` sizes the
/// undo snapshot/scratch with it and the field arm of `sculpt_stamp_body` stamps with it, and a mismatch
/// silently drops writes outside the captured rect (it used to be written twice, with a "Mirrors…" comment).
fn field_dial(dial: Option<(i32, i32, i32)>, (x_min, y_min, x_max, y_max): (i32, i32, i32, i32)) -> (i32, i32, i32) {
    match dial {
        Some((cx, cy, r)) => (cx, cy, r.max(1)),
        None => (
            (x_min + x_max) / 2,
            (y_min + y_max) / 2,
            ((x_max - x_min).max(y_max - y_min) / 2).max(1),
        ),
    }
}

/// Carve's view of the terrain for one stamp: the stroke's pre-stroke surface heights over the
/// stamp's write bbox plus a one-column ring, as an exact grid (`href`) and a blurred one (`hb`).
/// `href` places the terrain SDF (`sd_terr`) and sizes the Z range; `hb` steers the hollow (anchor,
/// drape frame, gradient) so one tree trunk or spike under the cursor can't. Both index with
/// `-1..=w` / `-1..=h` relative to the bbox origin.
struct CarveGrid {
    gw: usize,
    gh: usize,
    href: Vec<i32>,
    hb: Vec<f32>,
}

impl CarveGrid {
    /// Fill `cref` for every column of the padded bbox that it doesn't hold yet (reading the world
    /// *before* this stamp writes anything), then lift the grids out of it. A column that is
    /// unloaded takes the mean of the loaded ones (or 1) and is inserted too, so it stays fixed for
    /// the rest of the stroke.
    #[allow(clippy::too_many_arguments)]
    fn capture(
        world: &impl VoxelView,
        cref: &mut HashMap<(i32, i32), i32>,
        x0: i32, y0: i32, x1: i32, y1: i32,
        cap: Option<i32>,
        r_xy: f64,
    ) -> CarveGrid {
        let gw = (x1 - x0 + 3) as usize;
        let gh = (y1 - y0 + 3) as usize;
        let (mut sum, mut n) = (0i64, 0i64);
        let mut missing: Vec<(i32, i32)> = Vec::new();
        for wy in (y0 - 1)..=(y1 + 1) {
            for wx in (x0 - 1)..=(x1 + 1) {
                if let Some(&z) = cref.get(&(wx, wy)) {
                    sum += z as i64; n += 1;
                } else if let Some(z) = surface_z_capped(world, wx, wy, cap) {
                    cref.insert((wx, wy), z);
                    sum += z as i64; n += 1;
                } else {
                    missing.push((wx, wy));
                }
            }
        }
        let fallback = if n > 0 { (sum / n) as i32 } else { 1 };
        for c in missing { cref.insert(c, fallback); }

        let mut href = Vec::with_capacity(gw * gh);
        for wy in (y0 - 1)..=(y1 + 1) {
            for wx in (x0 - 1)..=(x1 + 1) { href.push(cref[&(wx, wy)]); }
        }
        // Two separable box-blur passes (rows, then columns).
        let br = (r_xy / 4.0).round().max(1.0) as i32;
        let mut hb: Vec<f32> = href.iter().map(|&v| v as f32).collect();
        for row in hb.chunks_mut(gw) { box_blur_1d(row, br); }
        let mut col = vec![0f32; gh];
        for ix in 0..gw {
            for iy in 0..gh { col[iy] = hb[iy * gw + ix]; }
            box_blur_1d(&mut col, br);
            for iy in 0..gh { hb[iy * gw + ix] = col[iy]; }
        }
        CarveGrid { gw, gh, href, hb }
    }

    #[inline]
    fn at(&self, ix: i32, iy: i32) -> usize {
        let cx = (ix + 1).clamp(0, self.gw as i32 - 1) as usize;
        let cy = (iy + 1).clamp(0, self.gh as i32 - 1) as usize;
        cy * self.gw + cx
    }
    /// Exact pre-stroke surface z of bbox column `(ix, iy)`.
    #[inline]
    fn href(&self, ix: i32, iy: i32) -> i32 { self.href[self.at(ix, iy)] }
    /// Blurred pre-stroke surface height of bbox column `(ix, iy)`.
    #[inline]
    fn hb(&self, ix: i32, iy: i32) -> f64 { self.hb[self.at(ix, iy)] as f64 }
    fn href_range(&self) -> (i32, i32) {
        (*self.href.iter().min().unwrap_or(&1), *self.href.iter().max().unwrap_or(&1))
    }
}

/// Volumetric Rock/Carve stamp — terrain and the rock mass are two signed-distance fields
/// combined with a smooth-min/-max fillet (`k`), so the mass fuses into the landscape instead of
/// sitting on top of it as a seamed object. Rock is a pure union (air → fill only, never
/// deletes); Carve is its inverse, cutting only sky-connected material so it can never open a
/// floating roof or a sealed cave. See the design doc for the full derivation.
#[allow(clippy::too_many_arguments)]
fn field_stamp(
    world: &mut impl VoxelViewMut,
    cx: i32, cy: i32, radius: i32,
    p: &RockParams,
    seed: u64,
    cap: Option<i32>,
    clip: Option<[i32; 4]>,
    mask: Option<&SelectionMask>,
    fill_bt: Option<u8>,
    fill_paint: Option<u8>,
    carve: bool,
    carve_ref: Option<&mut HashMap<(i32, i32), i32>>,
) {
    let max_z = world_max_z(world);
    let cz = surface_z_capped(world, cx, cy, cap).unwrap_or(1);

    let r_xy = (radius.max(1)) as f64;
    let flatten = p.flatten.clamp(0.1, 1.5);
    let r_z = ((r_xy * flatten).round() as i32).max(1);
    let r_zf = r_z as f64;
    let r_min = r_xy.min(r_zf);
    // Carve mirrors Rock's mass about the surface, so `sink` is the fraction of the hollow that
    // stands *above* ground; at 0 its top would only touch the surface and nothing would be cut.
    let sink = if carve { p.sink.clamp(0.15, 1.0) } else { p.sink.clamp(0.0, 1.0) };
    let drape = p.drape.clamp(0.0, 1.0);
    let strata = p.strata.clamp(0.0, 2.0);

    let sigma = p.smoothing.clamp(0.0, 5.0);
    let meld_k = p.meld.clamp(0.0, 3.0);
    // Fillet radius in blocks — the smin/smax blend width (§6 of the design doc).
    let k = (meld_k * 0.3 * r_min).clamp(1.0, 14.0);
    // ⚠️ Shared with `sculpt_write_rect`, which sizes both the returned patch and the sculpt
    // scratch off it. If the two ever disagree this stamp writes outside the region the scratch
    // owns — those writes are silently dropped (and, on the in-guard path, left off the patch).
    let pad = rock_stamp_pad(p, radius);

    // XY bbox depends only on cx/cy/radius/pad — never on any live-sampled height — so it (and
    // therefore the ring sampled just outside it, below) is already call-invariant.
    let x0 = cx - radius - pad;
    let x1 = cx + radius + pad;
    let y0 = cy - radius - pad;
    let y1 = cy + radius + pad;

    // Step 1 — estimate the terrain heightmap (and its slope-normalised gradient) once, sampled
    // strictly from *outside* this stamp's own writable bbox and bilinearly interpolated inward.
    //
    // Every quantity the field derives from "the terrain" — the rock's own drape frame
    // (`col_anchor`/`taper`), the Z bbox sizing below, *and* the terrain SDF it's fused against
    // (`sd_terr`/grad) — reads this estimate, never a live in-bbox (or live-at-the-exact-centre)
    // scan. That's the load-bearing invariant for idempotency: on a repeated identical stamp (same
    // cx/cy/radius/params), a live scan already reflects the previous application's own output, and
    // *every one* of the couplings below was verified as a real, measured runaway-growth bug during
    // implementation — not just the single-point ellipsoid anchor, but the terrain-normal gradient
    // reacting to the stamp's own newly-steep edge (each application manufactured a sharper
    // synthetic "cliff" at its own silhouette for the next application to fuse against — the larger,
    // non-converging coupling) and the Z-range itself (a taller `cz` after run 1 shifts the *window
    // of voxels evaluated at all* upward, so run 2 can solidify z-slices run 1 never even
    // considered). Sampling only the ring just outside the XY bbox — a set of points this stamp can
    // never itself have written to, since the bbox is a deterministic function of
    // cx/cy/radius/params — makes the whole field (and its Z extent) invariant across repeats. The
    // cost is losing pixel-exact fidelity to real cliffs *directly under* the stamp in favour of a
    // smooth local-slope estimate; every other design goal (draping over hills, fusing without a
    // seam, no floating mass) is unaffected.
    let w = (x1 - x0 + 1) as usize;
    let h = (y1 - y0 + 1) as usize;
    // Carve never reads the outside ring (nor `stable_h`): it cuts against the stroke's exact
    // pre-stroke heightmap instead (see `CarveGrid`), so the ring is sampled for Rock only.
    let (h_left, h_right, h_top, h_bot): (Vec<f32>, Vec<f32>, Vec<f32>, Vec<f32>) = if carve {
        (Vec::new(), Vec::new(), Vec::new(), Vec::new())
    } else {
        let raw_left: Vec<Option<i32>> = (y0..=y1).map(|wy| surface_z_capped(world, x0 - 1, wy, cap)).collect();
        let raw_right: Vec<Option<i32>> = (y0..=y1).map(|wy| surface_z_capped(world, x1 + 1, wy, cap)).collect();
        let raw_top: Vec<Option<i32>> = (x0..=x1).map(|wx| surface_z_capped(world, wx, y0 - 1, cap)).collect();
        let raw_bot: Vec<Option<i32>> = (x0..=x1).map(|wx| surface_z_capped(world, wx, y1 + 1, cap)).collect();
        // Fallback for an unloaded ring point (near a world/chunk boundary) must itself be
        // call-invariant — the mean of whatever *other* ring points *were* loaded (or a fixed
        // constant if none were), never the live (self-referential) `cz`.
        let ring_mean = {
            let (mut sum, mut n) = (0i64, 0i64);
            for v in raw_left.iter().chain(&raw_right).chain(&raw_top).chain(&raw_bot).flatten() {
                sum += *v as i64; n += 1;
            }
            if n > 0 { (sum / n) as i32 } else { 1 }
        };
        (
            raw_left.iter().map(|v| v.unwrap_or(ring_mean) as f32).collect(),
            raw_right.iter().map(|v| v.unwrap_or(ring_mean) as f32).collect(),
            raw_top.iter().map(|v| v.unwrap_or(ring_mean) as f32).collect(),
            raw_bot.iter().map(|v| v.unwrap_or(ring_mean) as f32).collect(),
        )
    };
    let stable_h = |ix: usize, iy: usize| -> f64 {
        let tx = if w > 1 { ix as f64 / (w - 1) as f64 } else { 0.5 };
        let ty = if h > 1 { iy as f64 / (h - 1) as f64 } else { 0.5 };
        let h_horiz = h_left[iy] as f64 * (1.0 - tx) + h_right[iy] as f64 * tx;
        let h_vert = h_top[ix] as f64 * (1.0 - ty) + h_bot[ix] as f64 * ty;
        (h_horiz + h_vert) * 0.5
    };
    let stable_h_c = |ix: i32, iy: i32| -> f64 {
        stable_h(ix.clamp(0, w as i32 - 1) as usize, iy.clamp(0, h as i32 - 1) as usize)
    };

    // Carve: capture (lazily, before any write) the pre-stroke surface of every column this stamp
    // can write plus a one-column ring, into the stroke's `carve_ref`. An ungrouped call has no
    // stroke, so it gets a throwaway map — i.e. the live world, a one-shot cut.
    let mut local_ref: HashMap<(i32, i32), i32> = HashMap::new();
    let carve_grid: Option<CarveGrid> = if carve {
        let cref = match carve_ref { Some(r) => r, None => &mut local_ref };
        Some(CarveGrid::capture(world, cref, x0, y0, x1, y1, cap, r_xy))
    } else {
        None
    };
    // Carve's frame lift. The blurred heights sit *below* a convex summit (a blur averages in the
    // lower flanks), which would leave the hollow's top (`anchor + r_z·sink`) under the real
    // surface face: the summit survives as a pillar, and the sky-connectivity rule shields
    // everything beneath it. So shift the whole blurred frame up by the constant that makes the
    // hollow reach the exact surface face under the centre. A constant shift keeps the drape and
    // gradient (relative quantities) intact; on flat ground `hb == href` and it is zero.
    let carve_lift = match &carve_grid {
        Some(g) => {
            let (icx, icy) = ((cx - x0) as i32, (cy - y0) as i32);
            (g.href(icx, icy) as f64 + 1.0 - r_zf * sink - g.hb(icx, icy)).max(0.0)
        }
        None => 0.0,
    };
    // The terrain frame the rock's drape/anchor/gradient read: Rock's outside-ring estimate
    // (call-invariant, see above), Carve's blurred pre-stroke heightmap.
    let frame_h = |ix: usize, iy: usize| -> f64 {
        match &carve_grid { Some(g) => g.hb(ix as i32, iy as i32) + carve_lift, None => stable_h(ix, iy) }
    };
    let frame_h_c = |ix: i32, iy: i32| -> f64 {
        match &carve_grid { Some(g) => g.hb(ix, iy) + carve_lift, None => stable_h_c(ix, iy) }
    };
    let h_anchor = frame_h((cx - x0) as usize, (cy - y0) as usize);

    // Z bbox, sized from the stable anchor (not live `cz`) so it too is call-invariant. Carve
    // sizes it from the pre-stroke heights instead — the draped hollow on a slope can reach below
    // the centre anchor's window — and never reaches bedrock (z<=1).
    let (z0, z1) = match &carve_grid {
        Some(g) => {
            let (lo, hi) = g.href_range();
            (
                ((lo as f64 - 2.0 * r_zf - pad as f64).floor() as i32).max(2),
                ((hi as f64 + r_zf + pad as f64).ceil() as i32).min(max_z),
            )
        }
        None => {
            let blob_cz_est = h_anchor + r_zf * (1.0 - sink);
            (
                ((blob_cz_est - r_zf - pad as f64).floor() as i32).max(1),
                ((blob_cz_est + r_zf + pad as f64).ceil() as i32).min(max_z),
            )
        }
    };
    if z1 < z0 || x1 < x0 || y1 < y0 { return; }
    let d = (z1 - z0 + 1) as usize;
    let idx = |ix: usize, iy: usize, iz: usize| iz * w * h + iy * w + ix;

    // Slope-normalised gradient magnitude of the frame heights, via central differences.
    let mut grad = vec![0f32; w * h];
    for iy in 0..h {
        for ix in 0..w {
            let hx = (frame_h_c(ix as i32 + 1, iy as i32) - frame_h_c(ix as i32 - 1, iy as i32)) * 0.5;
            let hy = (frame_h_c(ix as i32, iy as i32 + 1) - frame_h_c(ix as i32, iy as i32 - 1)) * 0.5;
            grad[iy * w + ix] = (1.0 + hx * hx + hy * hy).sqrt() as f32;
        }
    }
    let noise_radius = p.noise_radius.clamp(1.0, 128.0);
    let noisiness = p.noisiness.clamp(0.0, 2.0);
    // Deterministic per-position seed offset so a stamp at a given place is reproducible but
    // neighbouring stamps in a drag (different cx,cy) differ.
    let seed_off = (hash3(cx, cy, 0, (seed & 0xFFFF_FFFF) as u32) % 100_000) as f64 * 0.001;
    let warp_freq = 0.15;
    let f_strata = 0.09; // low-frequency Z-only bedding period, ~11 blocks

    // Per-stamp anisotropy: a random XY elongation ratio (0.7..1.4) and yaw, so the plan-view
    // footprint isn't a perfect circle regardless of noise amount (fixes cause #5's residual).
    let yaw = (hash3(cx, cy, 3, (seed & 0xFFFF_FFFF) as u32) % 62832) as f64 * 0.0001;
    let ratio = 0.7 + (hash3(cx, cy, 4, (seed & 0xFFFF_FFFF) as u32) % 1000) as f64 * 0.0007;
    let (cyaw, syaw) = (yaw.cos(), yaw.sin());

    // Step 4/5 — fill a buffer with the noise displacement alone, then blur *only* that buffer.
    // Cohering granular noise into lumps must not smooth away the ellipsoid's analytic shape
    // terms or the terrain surface itself (cause #5).
    let mut noise_buf = vec![0f32; w * h * d];
    for iz in 0..d {
        let wz = z0 + iz as i32;
        for iy in 0..h {
            let wy = y0 + iy as i32;
            for ix in 0..w {
                let wx = x0 + ix as i32;
                let wf = warp_freq;
                let warp_x = wx as f64 + fbm3(wx as f64 * wf + seed_off, wy as f64 * wf, wz as f64 * wf, 2) * r_xy * 0.3;
                let warp_y = wy as f64 + fbm3(wy as f64 * wf + seed_off, wz as f64 * wf, wx as f64 * wf, 2) * r_xy * 0.3;
                let warp_z = wz as f64 + fbm3(wz as f64 * wf + seed_off, wx as f64 * wf, wy as f64 * wf, 2) * r_zf * 0.3;
                let noise = fbm3(warp_x / noise_radius + seed_off, warp_y / noise_radius, warp_z / noise_radius, 3);
                noise_buf[idx(ix, iy, iz)] = (noisiness * r_min * 0.35 * noise) as f32;
            }
        }
    }
    box_blur3_separable(&mut noise_buf, w, h, d, sigma);

    // Step 3/6 — build the combined signed-distance field: rock ellipsoid (terrain-relative
    // `drape`d frame, blocks-scaled SDF, blurred noise + strata detail) smooth-min/-maxed against
    // the terrain SDF. `sd < 0` means solid, for both fields and the combination, uniformly.
    let mut field = vec![0f32; w * h * d];
    for iz in 0..d {
        let wz = z0 + iz as i32;
        for iy in 0..h {
            let wy = y0 + iy as i32;
            for ix in 0..w {
                let wx = x0 + ix as i32;
                let hxy_stable = frame_h(ix, iy);

                // Terrain-relative vertical frame: near/below the surface the rock's own frame is
                // locked to local terrain height (base drapes over the slope, from the stable
                // outside-bbox estimate — see `stable_h` above); well above it, the frame is
                // world-vertical so the emergent top keeps a free-standing form. Carve mirrors
                // this: the hollow hangs *below* the surface, its rim follows the terrain, and
                // the deep floor keeps its own shape.
                let (taper, blob_cz_col);
                if carve {
                    taper = 1.0 - smoothstep01((hxy_stable - wz as f64) / (1.5 * r_zf));
                    let col_anchor = h_anchor + (hxy_stable - h_anchor) * drape * taper;
                    blob_cz_col = col_anchor - r_zf * (1.0 - sink);
                } else {
                    taper = 1.0 - smoothstep01((wz as f64 - hxy_stable) / (1.5 * r_zf));
                    let col_anchor = h_anchor + (hxy_stable - h_anchor) * drape * taper;
                    blob_cz_col = col_anchor + r_zf * (1.0 - sink);
                }

                let dx0 = (wx - cx) as f64 / r_xy;
                let dy0 = (wy - cy) as f64 / r_xy;
                let dz = (wz as f64 - blob_cz_col) / r_zf;

                // Anisotropy + yaw, applied to the horizontal plane only.
                let rx = dx0 * cyaw + dy0 * syaw;
                let ry = -dx0 * syaw + dy0 * cyaw;
                let dx = rx * ratio;
                let dy = ry / ratio;

                let q = (dx * dx + dy * dy + dz * dz).sqrt();
                let mut sd_rock = (q - 1.0) * r_min;
                sd_rock -= noise_buf[idx(ix, iy, iz)] as f64;
                if strata > 0.0 {
                    let strata_n = ridged2(wz as f64 * f_strata + seed_off, seed_off * 0.5, 2);
                    sd_rock -= strata * r_min * 0.15 * strata_n;
                }

                let g = (grad[iy * w + ix] as f64).max(0.05);
                field[idx(ix, iy, iz)] = if let Some(cg) = &carve_grid {
                    // The terrain surface is the top *face* of the exact pre-stroke top block, so
                    // no solid cell sits on the zero level (that was the half-block that cut the
                    // top layer of the whole bbox). The `sd_rock <= k` gate is a safety net for a
                    // stale reference (mixed stroke, restamp): it keeps a cut inside the hollow's
                    // fillet band. A negative field means "keep".
                    let sd_terr = (wz as f64 - cg.href(ix as i32, iy as i32) as f64 - 0.5) / g;
                    if sd_rock <= k { smax(sd_terr, -sd_rock, k) as f32 } else { -1.0 }
                } else {
                    let sd_terr = (wz as f64 - hxy_stable) / g;
                    smin(sd_rock, sd_terr, k) as f32
                };
            }
        }
    }

    if !carve {
        // Step 7 (Rock) — pure union: air cells inside the combined field become the fill block.
        let bt = fill_bt.unwrap_or(2); // stone
        let pnt = fill_paint.unwrap_or(0);
        let mut new_cells: FxHashSet<(i32, i32, i32)> = FxHashSet::default();
        for iz in 0..d {
            let wz = z0 + iz as i32;
            for iy in 0..h {
                let wy = y0 + iy as i32;
                if let Some([_, cy1, _, cy2]) = clip { if wy < cy1 || wy > cy2 { continue; } }
                for ix in 0..w {
                    let wx = x0 + ix as i32;
                    if let Some([cx1, _, cx2, _]) = clip { if wx < cx1 || wx > cx2 { continue; } }
                    if mask.is_some_and(|m| !m.contains(wx, wy)) { continue; }
                    if field[idx(ix, iy, iz)] < 0.0 && read_block_abs(world, wx, wy, wz) == 0 {
                        set_block_abs(world, wx, wy, wz, bt, pnt);
                        new_cells.insert((wx, wy, wz));
                    }
                }
            }
        }

        // Step 8 — floater guard: BFS the newly-added cells from anything 6-adjacent to
        // pre-existing solid; drop any component the BFS never reaches. Bbox-sized and cheap —
        // turns "no floating blobs" from a hope into a guarantee.
        if !new_cells.is_empty() {
            const ADJ6: [(i32, i32, i32); 6] = [(-1,0,0),(1,0,0),(0,-1,0),(0,1,0),(0,0,-1),(0,0,1)];
            let mut keep: FxHashSet<(i32, i32, i32)> = FxHashSet::default();
            let mut queue: VecDeque<(i32, i32, i32)> = VecDeque::new();
            for &(x, y, z) in &new_cells {
                let touches_old = ADJ6.iter().any(|(dx, dy, dz)| {
                    let n = (x + dx, y + dy, z + dz);
                    !new_cells.contains(&n) && read_block_abs(world, n.0, n.1, n.2) != 0
                });
                if touches_old && keep.insert((x, y, z)) { queue.push_back((x, y, z)); }
            }
            while let Some((x, y, z)) = queue.pop_front() {
                for (dx, dy, dz) in ADJ6 {
                    let n = (x + dx, y + dy, z + dz);
                    if new_cells.contains(&n) && keep.insert(n) { queue.push_back(n); }
                }
            }
            for &c in &new_cells {
                if !keep.contains(&c) { set_block_abs(world, c.0, c.1, c.2, 0, 0); }
            }
        }
        return;
    }

    // Step 7 (Carve) — one z-descending pass per column so sky-connectivity is a single boolean:
    // only delete solid cells reachable from open sky (or from another just-deleted cell) without
    // crossing a surviving solid block first. Guarantees no floating roofs and no sealed caves.
    for iy in 0..h {
        let wy = y0 + iy as i32;
        if let Some([_, cy1, _, cy2]) = clip { if wy < cy1 || wy > cy2 { continue; } }
        for ix in 0..w {
            let wx = x0 + ix as i32;
            if let Some([cx1, _, cx2, _]) = clip { if wx < cx1 || wx > cx2 { continue; } }
            if mask.is_some_and(|m| !m.contains(wx, wy)) { continue; }
            // Real (live) surface height, not the pre-stroke reference — sky-connectivity gating
            // is about the actual current world, and unlike the field above this doesn't feed back
            // into the field's own shape, so it carries no idempotency risk.
            let hxy_live = surface_z_capped(world, wx, wy, cap).unwrap_or(cz);
            // Under a cutaway the world above the cap is not shown and must not be edited (a cave
            // ceiling would otherwise be reached as "open sky"), so start at the cap.
            let top_iz = match cap {
                Some(c) => {
                    let zt = z1.min(c);
                    if zt < z0 { continue; }
                    (zt - z0) as usize
                }
                None => d - 1,
            };
            let mut open = false;
            // The first (topmost) opaque block this column loses — the new floor takes its block
            // and paint, so a carved gully keeps the ground's own material.
            let mut floor: Option<(u8, u8)> = None;
            for iz in (0..=top_iz).rev() {
                let wz = z0 + iz as i32;
                if wz < 2 { break; } // never touch bedrock (z<=1)
                if wz >= hxy_live { open = true; }
                let bt_before = read_block_abs(world, wx, wy, wz);
                if bt_before == 1 { open = false; continue; } // never delete Bedrock
                let solid_before = bt_before != 0;
                if field[idx(ix, iy, iz)] >= 0.0 && solid_before && open {
                    if floor.is_none() && voxel_core::signs::is_opaque(bt_before) {
                        floor = Some((bt_before, read_paint_abs(world, wx, wy, wz)));
                    }
                    set_block_abs(world, wx, wy, wz, 0, 0);
                } else if solid_before {
                    open = false;
                }
            }
            // Nothing opaque removed (or nothing removed at all) → leave the floor alone. Never
            // re-skin Bedrock or a non-opaque new top (water, a plant).
            if let Some((bt, pnt)) = floor {
                if let Some(top) = surface_z_capped(world, wx, wy, cap) {
                    let top_bt = read_block_abs(world, wx, wy, top);
                    if top_bt != 1 && voxel_core::signs::is_opaque(top_bt) {
                        set_block_abs(world, wx, wy, top, bt, pnt);
                    }
                }
            }
        }
    }
}

/// Test-only entry point for the Rock sculpt mode — `field_stamp(.., carve = false)`. Production
/// code (the `"rock"`/`"carve"` match arms) calls `field_stamp` directly.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn rock_stamp(
    world: &mut impl VoxelViewMut,
    cx: i32, cy: i32, radius: i32,
    p: &RockParams,
    seed: u64,
    cap: Option<i32>,
    clip: Option<[i32; 4]>,
    fill_bt: Option<u8>,
    fill_paint: Option<u8>,
) {
    field_stamp(world, cx, cy, radius, p, seed, cap, clip, None, fill_bt, fill_paint, false, None);
}

/// Sculpt terrain at brush positions.
/// mode: "smooth" | "noise" | "flatten" | "thermal" | "raise" | "lower"
///      | "grab" (drag-controlled displacement, `grab_delta`)
///      | "hydro" (droplet hydraulic erosion) | "stamp" (retexture surface by slope/height)
///      | "terrace" (quantize height to `strength`-block steps)
///      | "sharpen" (unsharp mask — pushes columns away from their neighbour average)
///      | "slope" (planar flatten tilted by `slope_dx/slope_dy`, rise per block, around the
///        anchor column — a Flatten with tilt; excluded from the frontend's hold-to-build timer
///        for the same reason Flatten is: it converges in one shot from its anchor)
///      | "smear" (lateral height advection: pulls each column's height from `smear_dx/smear_dy`
///        blocks behind the drag direction, so terrain drags along with the brush)
///      | "rock" (volumetric SDF mass fused into terrain via a smooth-min fillet — bypasses the
///        heightmap `blend`/`round_dither` path entirely, see `field_stamp`; params in
///        `rock: Option<RockParams>`) | "carve" (rock's inverse: cuts sky-connected material only,
///        via smooth-max against the terrain SDF, never opening a floating roof or sealed cave;
///        shares `RockParams`/`field_stamp`)
///
/// `softness` (0..1) applies a radial falloff. By default it derives from a distance field over
/// the swept footprint (BFS silhouette dome): 0 = hard flat edges (legacy behaviour), 1 = a full
/// dome tapering the effect to nothing at the brush rim. `profile` picks the dome curve
/// (smooth/linear/sphere/sharp). `anchor_x/anchor_y` is the pointer-down column — Flatten (and
/// Slope) levels everything to/around that height.
///
/// **Per-stamp radial falloff:** when `stamp_cx/stamp_cy/stamp_radius` are all supplied (3D-pane
/// stamps, 2D hold-to-build timer ticks — anything with a single well-defined brush centre), the
/// BFS is skipped and the weight is a clean Euclidean dome around that centre. When they're absent
/// (2D one-shot click-drag strokes, shape fills) the BFS silhouette dome is used unchanged.
///
/// **Backend footprint generation:** if `points` is `None`/empty *and* a stamp centre+radius are
/// given, the disc footprint is generated here (frontend needn't ship a point list per timer tick)
/// — the same squared-distance disc as the frontend's `brushFootprint("circ")`.
///
/// `use_cap` (default `true`): when `false`, the true uncapped surface is sculpted regardless of
/// the 2D cutaway cap (the 3D pane isn't clipped by cutaway). `group_id` tags every stamp of one
/// stroke so they undo/redo as a single unit (see `with_edit_grouped`).
///
/// Round a precise float height to the integer committed to the world. Soft brushes (`softness > 0`)
/// dither the fractional part against a spatially-coherent threshold (a low-frequency `fbm2` field
/// over world `(x, y)`) rather than the old 8×8 Bayer tile: neighbouring columns share nearly the
/// same threshold, so a falloff's fractional band commits as contiguous wavy contour bands instead
/// of either concentric terrace rings (per-column exact rounding) or an 8×8 checkerboard of pepper
/// (the old fixed ordered-dither tile, which also reinforced the same pattern on every stamp of a
/// stroke since the threshold never varied per column). Hard brushes round exactly (audit's explicit
/// risk note) — `softness <= 0` is untouched so `frac == 0` never rounds up and determinism holds.
/// Shared by the live-stroke float-workspace commit and the legacy per-call blend.
fn round_dither(raw: f64, softness: f64, x: i32, y: i32) -> i32 {
    if softness <= 0.0 {
        raw.round() as i32
    } else {
        let base = raw.floor();
        let frac = raw - base;
        let dith = (0.5 - 0.45 * fbm2(x as f64 * 0.28, y as f64 * 0.28, 2)).clamp(0.05, 0.95);
        if frac >= dith { (base + 1.0) as i32 } else { base as i32 }
    }
}

/// Mode parameters for one sculpt flush — everything `sculpt_stamp_body` needs that isn't the
/// footprint itself. Resolved once per `sculpt_terrain` call and then shared by the in-guard path
/// (`sculpt_terrain_inner` / `sculpt_terrain_batch_inner`, still what the tests drive) and the
/// read/write-split path the command itself takes (`sculpt_split`, audit H1).
struct SculptArgs {
    mode: SculptMode,
    strength: i32,
    strength_eff: f64,
    seed: u64,
    block_type: Option<u8>,
    paint: Option<u8>,
    freq: Option<f64>,
    noise_mode: Option<String>,
    softness: f64,
    profile: String,
    grab_delta: Option<i32>,
    anchor_x: Option<i32>,
    anchor_y: Option<i32>,
    slope_dx: Option<f64>,
    slope_dy: Option<f64>,
    smear_dx: Option<i32>,
    smear_dy: Option<i32>,
    clip_rect: Option<[i32; 4]>,
    /// Active wand/lasso mask, only when its bbox equals `clip_rect` (see `active_mask`); `None` →
    /// rect-only. Arc so each stamp's weight closure shares it instead of cloning 5–122 KB.
    mask: Option<std::sync::Arc<SelectionMask>>,
    rock: Option<RockParams>,
    cap: Option<i32>,
}

/// One stamp in a flush: its footprint, and — when it has a well-defined centre/radius — its dial
/// (which drives the radial falloff and the Rock/Carve field extent).
struct SculptStamp {
    points: Vec<SculptPoint>,
    dial: Option<(i32, i32, i32)>,
}

impl SculptStamp {
    /// Footprint bounding box.
    fn bbox(&self) -> Option<(i32, i32, i32, i32)> {
        let (mut x1, mut y1, mut x2, mut y2) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for p in &self.points {
            x1 = x1.min(p.x); y1 = y1.min(p.y);
            x2 = x2.max(p.x); y2 = y2.max(p.y);
        }
        if x1 > x2 { None } else { Some((x1, y1, x2, y2)) }
    }
}

/// The rect a whole flush can write to: the union of every stamp's `sculpt_write_rect`. `None`
/// when no stamp has a footprint.
fn sculpt_flush_rect(args: &SculptArgs, stamps: &[SculptStamp]) -> Option<(i32, i32, i32, i32)> {
    let (mut x1, mut y1, mut x2, mut y2) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    for st in stamps {
        let (bx1, by1, bx2, by2) = st.bbox()?;
        let (wx1, wy1, wx2, wy2) = sculpt_write_rect(args.mode, st.dial, &args.rock, bx1, by1, bx2, by2);
        x1 = x1.min(wx1); y1 = y1.min(wy1);
        x2 = x2.max(wx2); y2 = y2.max(wy2);
    }
    if x1 > x2 { None } else { Some((x1, y1, x2, y2)) }
}

/// Apply every stamp in order to `view`, accumulating sub-block residuals into `session`. `view`
/// is either the live world (in-guard path) or a `ChunkScratch` over it (split path) — the stamp
/// code is identical either way, which is the whole point of `VoxelViewMut`.
fn run_sculpt_flush(
    view: &mut impl VoxelViewMut,
    session: &mut SculptSession,
    a: &SculptArgs,
    stamps: &[SculptStamp],
) -> Result<(), String> {
    for st in stamps {
        let Some(bbox) = st.bbox() else { continue };
        sculpt_stamp_body(view, session, a, st, bbox)?;
    }
    Ok(())
}

/// Rock writes a deterministic volumetric field rather than blending toward a float target, so it
/// never accumulates into `fheight` and must not leave a session behind. Carve is the exception:
/// it persists the session (for `carve_ref`, its pre-stroke heightmap) across a stroke's stamps.
fn sculpt_persists_session(mode: SculptMode, group: Option<u64>) -> bool {
    group.is_some() && mode != SculptMode::Rock
}

/// Pull the float workspace belonging to this stroke out of `ws`, or start a fresh one. Taken out
/// (rather than borrowed) so the stamp closure can hold it mutably alongside the world.
fn take_sculpt_session(ws: &mut WorldState, group: Option<u64>) -> SculptSession {
    match ws.sculpt_session.take() {
        Some(s) if Some(s.group_id) == group => s,
        _ => SculptSession::new(group.unwrap_or(0)),
    }
}

/// A sculpt flush as the webview sent it, before anything is resolved (48.2). `sculpt_terrain` builds one
/// from its wire arguments and the `#[cfg(test)]` entry points build the same, so the strength clamp,
/// the fractional strength, softness, the profile default, the dial and its footprint, the batched
/// centres and the label exist **once**, in [`SculptRequest::resolve`].
struct SculptRequest {
    points: Option<Vec<SculptPoint>>,
    mode: SculptMode,
    strength: i32,
    seed: u64,
    block_type: Option<u8>,
    paint: Option<u8>,
    freq: Option<f64>,
    noise_mode: Option<String>,
    softness: Option<f64>,
    profile: Option<String>,
    grab_delta: Option<i32>,
    anchor_x: Option<i32>,
    anchor_y: Option<i32>,
    stamp_cx: Option<i32>,
    stamp_cy: Option<i32>,
    stamp_radius: Option<i32>,
    use_cap: Option<bool>,
    slope_dx: Option<f64>,
    slope_dy: Option<f64>,
    smear_dx: Option<i32>,
    smear_dy: Option<i32>,
    /// Live-stroke batching (row 6): every stamp centre queued since the last flush, one stamp each.
    stamp_centers: Option<Vec<[i32; 2]>>,
    /// Row 6: server-side selection clip — cells outside get weight 0.
    clip_rect: Option<[i32; 4]>,
    /// Fractional per-stamp strength override for delta modes (the UI still ships the integer 1–8).
    strength_f: Option<f64>,
    rock: Option<RockParams>,
}

impl SculptRequest {
    /// The cutaway ceiling this flush sculpts under: normally the exposed sub-cap surface
    /// (`view_cap_z`); `use_cap: false` (3D pane, which is not clipped by cutaway) targets the true surface.
    fn cap_from(&self, view_cap_z: Option<i32>) -> Option<i32> {
        if self.use_cap.unwrap_or(true) { view_cap_z } else { None }
    }

    /// Resolve the request into its mode parameters, its stamps and the undo label. `cap` is
    /// [`cap_from`](Self::cap_from) and `mask` the stored selection mask for `clip_rect`
    /// ([`sculpt_mask`]) — the only world state resolution needs, so callers read it under their own
    /// guard and this builds the (possibly large) footprints without one.
    fn resolve(
        self,
        cap: Option<i32>,
        mask: Option<std::sync::Arc<SelectionMask>>,
    ) -> Result<(SculptArgs, Vec<SculptStamp>, String), String> {
        let strength = self.strength.clamp(1, 8);
        let args = SculptArgs {
            strength,
            // Fractional strength for additive modes when supplied, else the integer slider value.
            strength_eff: self.strength_f.map(|f| f.clamp(0.0, 64.0)).unwrap_or(strength as f64),
            softness: self.softness.unwrap_or(0.0).clamp(0.0, 1.0),
            profile: self.profile.unwrap_or_else(|| "smooth".into()),
            mode: self.mode, seed: self.seed, block_type: self.block_type, paint: self.paint, freq: self.freq,
            noise_mode: self.noise_mode, grab_delta: self.grab_delta, anchor_x: self.anchor_x, anchor_y: self.anchor_y,
            slope_dx: self.slope_dx, slope_dy: self.slope_dy, smear_dx: self.smear_dx, smear_dy: self.smear_dy,
            clip_rect: self.clip_rect, mask, rock: self.rock, cap,
        };
        let name = args.mode.label();

        // Live-stroke batching: each centre becomes its own stamp; they run sequentially inside one
        // flush, so each sees the previous one's result and the float session accumulates across them.
        if let Some(centers) = self.stamp_centers.filter(|c| !c.is_empty()) {
            if centers.len() > SCULPT_MAX_STAMPS {
                return Err(format!("Too many stamps in one flush ({}, limit {SCULPT_MAX_STAMPS})", centers.len()));
            }
            let r = self.stamp_radius.unwrap_or(0);
            let label = format!("{name} ({} stamps)", centers.len());
            let stamps = centers.into_iter()
                .map(|c| {
                    let (cx, cy, r) = sculpt_dial(c[0], c[1], r);
                    SculptStamp { points: dial_disc_points(cx, cy, r), dial: Some((cx, cy, r)) }
                })
                .collect();
            return Ok((args, stamps, label));
        }

        // A "dial" stamp is one with a single well-defined centre + radius: it drives the per-stamp
        // radial falloff and the backend disc footprint. Explicit non-empty points win; otherwise a
        // filled disc from the dial. Neither → "No points".
        let dial = match (self.stamp_cx, self.stamp_cy, self.stamp_radius) {
            (Some(cx), Some(cy), Some(r)) => Some(sculpt_dial(cx, cy, r)),
            _ => None,
        };
        let points = match self.points {
            Some(p) if !p.is_empty() => p,
            _ => match dial {
                Some((cx, cy, r)) => dial_disc_points(cx, cy, r),
                None => return Err("No points".into()),
            },
        };
        if points.is_empty() { return Err("No points".into()); }
        let label = format!("{name} ({} pts)", points.len());
        Ok((args, vec![SculptStamp { points, dial }], label))
    }
}

#[tauri::command(async)]
#[allow(clippy::too_many_arguments)]
fn sculpt_terrain(
    points: Option<Vec<SculptPoint>>,
    mode: SculptMode,
    strength: i32,
    seed: u64,
    block_type: Option<BlockId>,
    paint: Option<PaintId>,
    freq: Option<f64>,
    noise_mode: Option<String>,
    softness: Option<f64>,
    profile: Option<String>,
    grab_delta: Option<i32>,
    anchor_x: Option<i32>,
    anchor_y: Option<i32>,
    stamp_cx: Option<i32>,
    stamp_cy: Option<i32>,
    stamp_radius: Option<i32>,
    use_cap: Option<bool>,
    group_id: Option<u64>,
    slope_dx: Option<f64>,
    slope_dy: Option<f64>,
    smear_dx: Option<i32>,
    smear_dy: Option<i32>,
    stamp_centers: Option<Vec<[i32; 2]>>,
    clip_rect: Option<[i32; 4]>,
    strength_f: Option<f64>,
    rock: Option<RockParams>,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    let req = SculptRequest {
        points, mode, strength, seed, block_type: block_type.map(BlockId::get), paint: paint.map(PaintId::get),
        freq, noise_mode, softness, profile, grab_delta, anchor_x, anchor_y, stamp_cx, stamp_cy, stamp_radius,
        use_cap, slope_dx, slope_dy, smear_dx, smear_dy, stamp_centers, clip_rect, strength_f, rock,
    };
    // Phase 0 — shared, but only for as long as it takes to read the flush's inputs out of the
    // state. `view_cap_z` and the stored mask are the only world state the resolution below consults.
    let (cap, mask, seen) = {
        let ws = read_ws(&state);
        if ws.world.is_none() { return Err("No world loaded".into()); }
        (req.cap_from(ws.view_cap_z), sculpt_mask(&ws, req.clip_rect), WorldStamp::of(&ws))
    };
    let (args, stamps, label) = req.resolve(cap, mask)?;
    let rect = sculpt_flush_rect(&args, &stamps).ok_or("No points")?;
    sculpt_split(&state, seen, &label, rect, group_id, &args, &stamps)
}

/// Run one sculpt flush with its **compute phase under the shared read guard** and only its commit
/// under the exclusive write guard (audit H1).
///
/// A held brush is a near-continuous writer at ~10 flushes/second, and every one of those flushes
/// used to hold the exclusive guard across the whole stamp — the heightmap pre-read, the falloff
/// field, Rock/Carve's `w*h*d` f32 buffers and three separable blur passes, the chunk snapshot, the
/// diff and the patch render — so `fetch_tile`, `get_chunk_geometry`, `get_cursor_block` and every
/// `render_*` queued behind it for the duration of the stroke. Here the stamp runs against a
/// `ChunkScratch`: a private, writable copy of exactly the chunks `sculpt_flush_rect` says it can
/// write to, layered over the live world so reads outside that set still see real terrain. Readers
/// keep running for all of it; the write guard is taken only to memcpy the scratch back, which also
/// *is* the undo delta (`ScratchChunks::commit` diffs pre against post as it goes, so the snapshot
/// copy `with_edit_inner` makes up front disappears too).
///
/// ⚠️ This path bypasses `with_edit_inner`, so it owns the two invariants that lives there:
/// `ws.sculpt_session` is taken here and only reinstated for a stroke that should keep it (see
/// `SculptSession`), and the post-edit bookkeeping goes through the shared `finish_edit`.
///
/// **Staleness (45.2).** Between dropping the read guard and taking the write guard another writer
/// could land, which would make the scratch's pre-image stale and its wholesale write clobber that
/// edit, or the world could be swapped or closed. A [`WorldStamp`] is taken under the first guard
/// and checked under the commit guard, before the world is taken: `Swapped` refuses with
/// `WORLD_CHANGED` and drops the session (it belongs to the old world, A-4); `Edited` throws the
/// scratch away and re-runs the stamp under the write guard, with a fresh float workspace (a
/// foreign edit is exactly the condition `with_edit_inner` clears the session for). In practice
/// neither fires: the frontend keeps one sculpt flush in flight at a time and nothing else writes
/// while a brush is held. It doesn't fit `plan_then_commit`'s shape because phase 0 takes the
/// session mutably under a write guard.
///
/// `seen` is the caller's stamp from the guard it read the flush's inputs under (`view_cap_z`, the
/// mask), so a swap before phase 0 is refused too rather than sculpting the new world with the old
/// one's inputs.
fn sculpt_split(
    state: &AppState,
    seen: WorldStamp,
    operation: &str,
    rect: (i32, i32, i32, i32),
    group: Option<u64>,
    args: &SculptArgs,
    stamps: &[SculptStamp],
) -> Result<EditResult, String> {
    // The stamp is taken **here**, not in the compute phase, so the staleness check below covers
    // both windows the guard is released in: taking the session → building the scratch, and
    // building the scratch → committing it. The scratch itself would still be valid if a foreign
    // edit landed in the first window (it is built from whatever the world holds at that moment),
    // but the float workspace taken here would not be — `with_edit_inner` clears it on exactly that
    // event. The edit counter is monotonic, so one comparison against the earliest point covers both.
    let (mut session, stamp) = {
        let mut ws = write_ws(state);
        if seen.since(&ws) == Since::Swapped { return Err(WORLD_CHANGED.into()); }
        (take_sculpt_session(&mut ws, group), WorldStamp::of(&ws))
    };

    // ── Compute: shared guard. Nothing here touches the mmap's bytes mutably.
    let chunks = {
        let ws = read_ws(state);
        if stamp.since(&ws) == Since::Swapped { return Err(WORLD_CHANGED.into()); }
        let world = ws.world.as_ref().ok_or(WORLD_CHANGED)?;
        let coords = affected_chunk_coords(world, rect.0, rect.1, rect.2, rect.3);
        let mut scratch = ChunkScratch::new(world, &coords);
        // A failed stamp abandons the float workspace, exactly as the in-guard path does by never
        // writing it back — the `?` drops `session` along with the guard.
        let ran = run_sculpt_flush(&mut scratch, &mut session, args, stamps);
        mem::PEAKS.sculpt_scratch.record(scratch.buf_len() as u64); // bands copied (lazy, 18.10)
        ran?;
        scratch.into_chunks()
    };

    // ── Commit: exclusive guard, for the memcpy + bookkeeping only.
    between_guards(state);
    let mut ws = write_ws(state);
    // Checked before the world is taken: a swapped world is never touched (A-4).
    let restamp = match stamp.since(&ws) {
        Since::Swapped => {
            timing_log!("[SCULPT] world swapped during compute — refused");
            return Err(WORLD_CHANGED.into());
        }
        Since::Edited => true,
        Since::Same => false,
    };
    let mut world = ws.world.take().ok_or(WORLD_CHANGED)?;
    let (style, view_lod) = (ws.map_style(), ws.view_lod);
    // 29.9b: the world is taken from here to the patch render, so a panic in the commit (or the
    // restamp) goes through `keep_world_after_panic`. The scratch only ever owns chunks under
    // `rect`, so `affected_chunk_coords(rect)` covers every chunk the commit could have written.
    let run = panic::catch_unwind(AssertUnwindSafe(|| -> Result<_, String> {
        let pre_snap = if !restamp {
            chunks.commit(&mut world)
        } else {
            timing_log!("[SCULPT] world edited during compute — restamping under the write guard");
            drop(chunks);
            // A fresh session on purpose: for Carve this re-captures `carve_ref` from the current
            // (already-cut-by-someone-else) world, so this one flush can dig a step deeper than the
            // stroke's own reference. It only fires on a foreign edit mid-stroke; accepted.
            session = SculptSession::new(group.unwrap_or(0));
            let coords = affected_chunk_coords(&world, rect.0, rect.1, rect.2, rect.3);
            let mut scratch = ChunkScratch::new(&world, &coords);
            let ran = run_sculpt_flush(&mut scratch, &mut session, args, stamps);
            mem::PEAKS.sculpt_scratch.record(scratch.buf_len() as u64);
            ran?;
            scratch.into_chunks().commit(&mut world)
        };
        // Same ordering rule as `with_edit_inner`: the commit changed bytes, so the scan ceilings over
        // those chunks must go before the patch is rendered (see `invalidate_derived`).
        let committed: Vec<(i32, i32)> = pre_snap.iter().map(|s| (s.cx, s.cy)).collect();
        world.invalidate_derived(&committed);
        let (patch, invalidate) = edit_patch(&world, rect, style, view_lod);
        Ok((pre_snap, patch, invalidate))
    }));
    let (pre_snap, patch, invalidate) = match run {
        Ok(Ok(r)) => r,
        // The restamp failed before its commit: nothing was written.
        Ok(Err(e)) => { ws.world = Some(world); return Err(e); }
        Err(p) => {
            let coords = affected_chunk_coords(&world, rect.0, rect.1, rect.2, rect.3);
            return Err(keep_world_after_panic(&mut ws, world, &coords, operation, &*p));
        }
    };
    ws.world = Some(world);
    if sculpt_persists_session(args.mode, group) {
        ws.sculpt_session = Some(session);
    }
    finish_edit(&mut ws, operation, group, patch, invalidate, pre_snap, Vec::new())
}

/// Largest sculpt dial radius, centre-count per flush and centre coordinate (audit B-3). An unclamped
/// radius made `dial_disc_points` O(r²) with a wrapping `dx*dx` and `Rock`'s `w·h·d` f32 buffers an
/// OOM abort; 256 is far beyond the UI's brush. Clamp the dial **once, at the source**: the footprint,
/// the write rect and the Rock/Carve arm all read the same tuple, and a mismatch drops writes.
const SCULPT_MAX_RADIUS: i32 = 256;
const SCULPT_MAX_STAMPS: usize = 4096;
const SCULPT_COORD_LIM: i32 = 1 << 20;

fn sculpt_dial(cx: i32, cy: i32, r: i32) -> (i32, i32, i32) {
    (cx.clamp(-SCULPT_COORD_LIM, SCULPT_COORD_LIM), cy.clamp(-SCULPT_COORD_LIM, SCULPT_COORD_LIM),
     r.clamp(0, SCULPT_MAX_RADIUS))
}

/// Filled disc footprint around a dial stamp centre — same `(dx² + dy²) <= (r + 0.5)²` convention
/// as the frontend's `brushFootprint(size = r*2+1, "circ")` so 2D and 3D disc sizes match. Shared by
/// `sculpt_terrain_inner`'s single-stamp path and the batched multi-centre path (audit M1).
fn dial_disc_points(cx: i32, cy: i32, r: i32) -> Vec<SculptPoint> {
    let r = r.max(0);
    let rr = (r as f64 + 0.5).powi(2);
    let mut pts = Vec::new();
    for dy in -r..=r {
        for dx in -r..=r {
            if ((dx * dx + dy * dy) as f64) <= rr {
                pts.push(SculptPoint { x: cx + dx, y: cy + dy });
            }
        }
    }
    pts
}

/// One stamp's worth of sculpt mode logic, factored out of `sculpt_terrain_inner` so a batch of
/// live-stroke stamps can run inside a single `with_edit_grouped` closure — one snapshot/diff/render
/// for N stamps instead of N of each (audit M1). Mutates `world`/`session` in place; height_map and
/// weight are recomputed per call (cheap: footprint-sized, no chunk snapshot involved) so each stamp
/// in a batch reads the *previous* stamp's committed heights, exactly like N sequential single-stamp
/// calls would. `a` is the flush's mode parameters, `st` this stamp's footprint and dial, and `bbox`
/// the footprint's bounding box (`SculptStamp::bbox`, which the caller already holds).
fn sculpt_stamp_body(
    world: &mut impl VoxelViewMut,
    session: &mut SculptSession,
    a: &SculptArgs,
    st: &SculptStamp,
    (x_min, y_min, x_max, y_max): (i32, i32, i32, i32),
) -> Result<(), String> {
    // The arms below read the flush's parameters by their bare names.
    let (points, dial) = (&st.points[..], st.dial);
    let (mode, cap, softness, clip_rect) = (a.mode, a.cap, a.softness, a.clip_rect);
    let (strength, strength_eff, seed) = (a.strength, a.strength_eff, a.seed);
    let (block_type, paint, freq, grab_delta) = (a.block_type, a.paint, a.freq, a.grab_delta);
    let (anchor_x, anchor_y, slope_dx, slope_dy) = (a.anchor_x, a.anchor_y, a.slope_dx, a.slope_dy);
    let (smear_dx, smear_dy) = (a.smear_dx, a.smear_dy);
    let (profile, noise_mode, mask, rock) = (a.profile.as_str(), a.noise_mode.as_deref(), a.mask.as_ref(), &a.rock);
    // `carve_ref` describes the world as it was before this stroke's Carve stamps; any other mode
    // may change those heights (a Shift → Smooth mid-stroke shares the group), so drop it. The
    // Carve arm clears `fheight` for the mirror-image reason. See `SculptSession`.
    if mode != SculptMode::Carve { session.carve_ref.clear(); }
    // Pre-read all heights and surface blocks while we have a shared ref. Smooth/erode/
    // thermal read the full 8-neighbourhood, so widen the pre-read beyond the footprint.
    let height_map: HashMap<(i32, i32), (i32, u8, u8)> = {
        let w = &*world;
        let mut all_pts = std::collections::HashSet::new();
        for p in points {
            all_pts.insert((p.x, p.y));
            for (dx, dy) in SCULPT_KERNEL.map(|(o, _)| o) {
                all_pts.insert((p.x + dx, p.y + dy));
            }
        }
        all_pts.into_iter()
            .filter_map(|(x, y)| {
                surface_z_capped(w, x, y, cap).map(|z| {
                    let bt    = read_block_abs(w, x, y, z);
                    let paint = read_paint_abs(w, x, y, z);
                    ((x, y), (z, bt, paint))
                })
            })
            .collect()
    };

    // Radial falloff weights. Dial stamps use a clean Euclidean dome around the stamp centre;
    // otherwise a distance field (8-connected BFS inward from the footprint boundary) → normalised
    // dome, blended toward a flat edge by `softness`.
    let weight: Box<dyn Fn(i32, i32) -> f64> = if let Some((scx, scy, srad)) = dial {
        // Per-stamp radial dome: literal Euclidean distance from the stamp centre, not graph
        // distance to the silhouette edge. weight = (1-softness) + dome*softness, clamped [0,1].
        let r = srad.max(1) as f64;
        let s = softness;
        let prof = profile.to_string();
        Box::new(move |x, y| {
            if s <= 0.0 { return 1.0; }
            let d = (((x - scx) as f64).powi(2) + ((y - scy) as f64).powi(2)).sqrt();
            let dome = falloff_dome(1.0 - (d / r).min(1.0), &prof);
            ((1.0 - s) + dome * s).clamp(0.0, 1.0)
        })
    } else if softness <= 0.0 {
        Box::new(|_x, _y| 1.0) // hard edges
    } else {
        let members: HashSet<(i32, i32)> = points.iter().map(|p| (p.x, p.y)).collect();
        let mut dist: HashMap<(i32, i32), i32> = HashMap::new();
        let mut queue: VecDeque<(i32, i32)> = VecDeque::new();
        for &(x, y) in &members {
            let is_edge = SCULPT_KERNEL.iter().any(|((dx, dy), _)| !members.contains(&(x + dx, y + dy)));
            if is_edge { dist.insert((x, y), 1); queue.push_back((x, y)); }
        }
        while let Some((x, y)) = queue.pop_front() {
            let d = dist[&(x, y)];
            for ((dx, dy), _) in SCULPT_KERNEL {
                let n = (x + dx, y + dy);
                if members.contains(&n) && !dist.contains_key(&n) {
                    dist.insert(n, d + 1);
                    queue.push_back(n);
                }
            }
        }
        let max_dist = (*dist.values().max().unwrap_or(&1)).max(1) as f64;
        let profile_owned = profile.to_string();
        let weight_of: HashMap<(i32, i32), f64> = members.iter().map(|&(x, y)| {
            let d = *dist.get(&(x, y)).unwrap_or(&(max_dist as i32)) as f64;
            let dome = falloff_dome(d / max_dist, &profile_owned);
            ((x, y), (1.0 - softness) + dome * softness)
        }).collect();
        Box::new(move |x, y| *weight_of.get(&(x, y)).unwrap_or(&1.0))
    };

    // Server-side selection clip: a cell outside `clip_rect` gets weight 0, so blend leaves it at
    // its current height (no-op) — a true per-cell mask that supersedes the frontend point-filter
    // for the batched live path and upgrades the 3D pane's crude centre-in-bounds drop.
    // When a wand/lasso mask with the same bbox is active, cells whose bit is 0 are skipped too
    // (shape-clip, not just rect-clip).
    let weight: Box<dyn Fn(i32, i32) -> f64> = if let Some([cx1, cy1, cx2, cy2]) = clip_rect {
        let inner = weight;
        let mask = mask.cloned();
        Box::new(move |x, y| {
            if x >= cx1 && x <= cx2 && y >= cy1 && y <= cy2
                && mask.as_ref().is_none_or(|m| m.contains(x, y)) { inner(x, y) } else { 0.0 }
        })
    } else {
        weight
    };

    let max_z = world_max_z(world);
    // Blend `cur` toward the float `target` by the column's radial weight, accumulating the
    // precise result in the per-stroke float workspace and committing its dithered round. The
    // workspace seeds from `cur` (the world's current integer height) only on a column's FIRST
    // touch this stroke; later stamps read the retained float, so a 0.3-weight rim column gains
    // 0.3/stamp and crosses the next integer every ~3 stamps regardless of its fixed BAYER
    // threshold. Additive modes pass `target = cur + delta`; convergent modes pass the plane/
    // average target — both are the same `fh + (target - fh) * w` step.
    let mut blend = |cur: i32, target: f64, w: f64, x: i32, y: i32| -> i32 {
        let fh = session.fheight.entry((x, y)).or_insert(cur as f64);
        let raw = *fh + (target - *fh) * w;
        *fh = raw;
        round_dither(raw, softness, x, y)
    };
    match mode {
        SculptMode::Smooth => {
            // Iterated 8-connected averaging (cardinals 1, diagonals √½, centre 1). Runs
            // `strength` Jacobi passes over a local working copy seeded from `height_map`: each
            // pass reads the *previous* pass's heights (never values updated within the same
            // pass), so the result is independent of iteration order over `points`. Only the
            // final heights are committed to the world (sculpt_column bakes in surface-layering
            // side effects we don't want repeated per pass). Missing neighbours (world edge /
            // no surface) drop out of the average at every pass ("fix edges"); neighbours in
            // height_map but outside `points` act as fixed boundaries.
            // Passes run in float now (no per-pass rounding); the radial weight and the
            // float-workspace accumulation apply once at commit.
            let mut work: HashMap<(i32, i32), f64> =
                height_map.iter().map(|(&k, &(z, _, _))| (k, z as f64)).collect();
            for _ in 0..strength {
                let prev = work.clone();
                for p in points {
                    let Some(&cur_f) = prev.get(&(p.x, p.y)) else { continue };
                    let mut hsum = cur_f;
                    let mut wsum = 1.0;
                    for ((dx, dy), k) in SCULPT_KERNEL {
                        if let Some(&v) = prev.get(&(p.x + dx, p.y + dy)) {
                            hsum += v * k;
                            wsum += k;
                        }
                    }
                    if wsum <= 1.0 { continue; }
                    work.insert((p.x, p.y), hsum / wsum);
                }
            }
            for p in points {
                let Some(&(cur_z, surf_bt, surf_paint)) = height_map.get(&(p.x, p.y)) else { continue };
                let smoothed = *work.get(&(p.x, p.y)).unwrap_or(&(cur_z as f64));
                let final_z = blend(cur_z, smoothed, weight(p.x, p.y), p.x, p.y);
                sculpt_column(world, p.x, p.y, cur_z, final_z, max_z, surf_bt, surf_paint, block_type, paint);
            }
        }
        SculptMode::Raise | SculptMode::Lower => {
            let sign = if mode == SculptMode::Raise { 1 } else { -1 };
            for p in points {
                let Some(&(cur_z, surf_bt, surf_paint)) = height_map.get(&(p.x, p.y)) else { continue };
                let target = blend(cur_z, cur_z as f64 + sign as f64 * strength_eff, weight(p.x, p.y), p.x, p.y);
                sculpt_column(world, p.x, p.y, cur_z, target, max_z, surf_bt, surf_paint, block_type, paint);
            }
        }
        SculptMode::Noise => {
            // Coherent displacement (spatially correlated) instead of white noise.
            // "mountains" uses ridged multifractal (sharp ridgelines, pushes up);
            // "hills" (default) uses fbm (smooth rolling billows, ± around current).
            let freq = freq.unwrap_or(0.06).clamp(0.004, 0.5);
            let mountains = noise_mode == Some("mountains");
            let amp = strength as f64;
            // Per-stroke offset so successive strokes vary but a single stroke is coherent.
            let so = ((seed % 1_000_000) as f64) * 0.017 + 13.37;
            for p in points {
                let Some(&(cur_z, surf_bt, surf_paint)) = height_map.get(&(p.x, p.y)) else { continue };
                let fx = p.x as f64 * freq + so;
                let fy = p.y as f64 * freq + so;
                let raw = if mountains {
                    // ridged2 ∈ [0,1] → always builds upward, sharper peaks
                    ridged2(fx, fy, 4) * amp * 2.5
                } else {
                    // fbm2 ∈ [-1,1] → gentle rolling ups and downs
                    fbm2(fx, fy, 4) * amp
                };
                // Weight + float-workspace accumulation via blend; `raw` is the full displacement.
                let target = blend(cur_z, cur_z as f64 + raw, weight(p.x, p.y), p.x, p.y);
                if target != cur_z {
                    sculpt_column(world, p.x, p.y, cur_z, target, max_z, surf_bt, surf_paint, block_type, paint);
                }
            }
        }
        SculptMode::Flatten => {
            // Level to the pointer-down column's height (stroke-start), falling back to
            // the footprint average when no anchor was supplied.
            let target_z = anchor_x.zip(anchor_y)
                .and_then(|(ax, ay)| height_map.get(&(ax, ay)).map(|v| v.0))
                .or_else(|| {
                    let heights: Vec<i32> = points.iter()
                        .filter_map(|p| height_map.get(&(p.x, p.y)).map(|v| v.0))
                        .collect();
                    if heights.is_empty() { None }
                    else { Some((heights.iter().sum::<i32>() as f32 / heights.len() as f32).round() as i32) }
                });
            let Some(target_z) = target_z else { return Err("No surface".into()) };
            for p in points {
                let Some(&(cur_z, surf_bt, surf_paint)) = height_map.get(&(p.x, p.y)) else { continue };
                let target = blend(cur_z, target_z as f64, weight(p.x, p.y), p.x, p.y);
                sculpt_column(world, p.x, p.y, cur_z, target, max_z, surf_bt, surf_paint, block_type, paint);
            }
        }
        SculptMode::Thermal => {
            // Talus-angle erosion: any column whose drop to its lowest neighbour exceeds
            // the max stable slope (talus) sheds the excess, proportional to how far over
            // it is. `strength` sets the talus threshold (steeper allowed at low strength).
            let talus = (9 - strength).max(1); // strength 1..8 → talus 8..1
            for p in points {
                let Some(&(cur_z, surf_bt, surf_paint)) = height_map.get(&(p.x, p.y)) else { continue };
                let min_n = SCULPT_KERNEL.iter()
                    .filter_map(|((dx,dy),_)| height_map.get(&(p.x+dx, p.y+dy)).map(|v| v.0))
                    .min();
                if let Some(mn) = min_n {
                    let excess = cur_z - mn - talus;
                    if excess > 0 {
                        // Shed half the excess (rounded up), never below the neighbour.
                        let drop = ((excess as f64 * 0.5).ceil() as i32).clamp(1, cur_z - mn);
                        let eroded = cur_z - drop;
                        let target = blend(cur_z, eroded as f64, weight(p.x, p.y), p.x, p.y);
                        sculpt_column(world, p.x, p.y, cur_z, target, max_z, surf_bt, surf_paint, block_type, paint);
                    }
                }
            }
        }
        SculptMode::Grab => {
            // Drag-controlled displacement: raise (+) or lower (−) every column by the
            // vertical drag distance, shaped by the radial falloff so the pulled region
            // domes up / dishes down smoothly rather than as a flat plateau.
            let d = grab_delta.unwrap_or(0);
            if d == 0 { return Ok(()); }
            for p in points {
                let Some(&(cur_z, surf_bt, surf_paint)) = height_map.get(&(p.x, p.y)) else { continue };
                let target = blend(cur_z, (cur_z + d) as f64, weight(p.x, p.y), p.x, p.y);
                sculpt_column(world, p.x, p.y, cur_z, target, max_z, surf_bt, surf_paint, block_type, paint);
            }
        }
        SculptMode::Hydro => {
            // Beyer-style droplet hydraulic erosion (the standard SebLague formulation).
            // Droplets flow in *continuous* float position, steered by the bilinear-interpolated
            // height gradient with inertia; they erode downhill — spread over an erosion-radius
            // brush so channels are dendritic gullies, not 1-wide staircase trenches — and drop
            // sediment onto the four bilinear corner nodes where the flow slows or climbs.
            //
            // The simulation runs over a workspace expanded HYDRO_MARGIN cells past the footprint
            // (read fresh from the world, since the shared `height_map` is only footprint + its
            // 8-ring): droplets that wander off the brush erode into that margin instead of dying
            // unnaturally at the footprint boundary. Only footprint columns are committed — any
            // change that lands in the margin is discarded.
            const HYDRO_INERTIA: f64 = 0.05;
            const HYDRO_SEDIMENT_CAPACITY_FACTOR: f64 = 4.0;
            const HYDRO_MIN_SEDIMENT_CAPACITY: f64 = 0.01;
            const HYDRO_ERODE_SPEED: f64 = 0.3;
            const HYDRO_DEPOSIT_SPEED: f64 = 0.3;
            const HYDRO_EVAPORATE_SPEED: f64 = 0.02;
            const HYDRO_GRAVITY: f64 = 4.0;
            const HYDRO_MAX_LIFETIME: i32 = 32;
            const HYDRO_INITIAL_WATER: f64 = 1.0;
            const HYDRO_INITIAL_SPEED: f64 = 1.0;
            const HYDRO_EROSION_RADIUS: i32 = 3;
            const HYDRO_MARGIN: i32 = 16;

            let ws_x0 = x_min - HYDRO_MARGIN;
            let ws_y0 = y_min - HYDRO_MARGIN;
            let ws_w = (x_max - x_min + 1 + 2 * HYDRO_MARGIN) as usize;
            let ws_h = (y_max - y_min + 1 + 2 * HYDRO_MARGIN) as usize;

            // Dense workspace heightmap in float; `None` = no surface / outside the world, which
            // stops any droplet that reaches it. Read directly from the world (see comment above).
            let world_ref = &*world;
            let mut hmap: Vec<Option<f64>> = Vec::with_capacity(ws_w * ws_h);
            for gy in 0..ws_h {
                for gx in 0..ws_w {
                    let wx = ws_x0 + gx as i32;
                    let wy = ws_y0 + gy as i32;
                    hmap.push(surface_z_capped(world_ref, wx, wy, cap).map(|z| z as f64));
                }
            }

            // Grid accessors take `&hmap`/`&mut hmap` explicitly so they never hold a borrow
            // across the droplet loop's own mutations.
            let node_at = |hmap: &[Option<f64>], gx: i32, gy: i32| -> Option<f64> {
                if gx < 0 || gy < 0 || gx >= ws_w as i32 || gy >= ws_h as i32 { return None; }
                hmap[gy as usize * ws_w + gx as usize]
            };
            let modify = |hmap: &mut [Option<f64>], gx: i32, gy: i32, d: f64| {
                if gx < 0 || gy < 0 || gx >= ws_w as i32 || gy >= ws_h as i32 { return; }
                if let Some(h) = hmap[gy as usize * ws_w + gx as usize].as_mut() { *h += d; }
            };

            // Radial erosion brush: weight = max(0, radius - dist), normalised to sum 1. Precomputed
            // once (offsets are droplet-independent).
            let erosion_brush: Vec<(i32, i32, f64)> = {
                let r = HYDRO_EROSION_RADIUS;
                let mut v = Vec::new();
                let mut total = 0.0f64;
                for dy in -r..=r {
                    for dx in -r..=r {
                        let w = (r as f64 - ((dx * dx + dy * dy) as f64).sqrt()).max(0.0);
                        if w > 0.0 { v.push((dx, dy, w)); total += w; }
                    }
                }
                for e in v.iter_mut() { e.2 /= total; }
                v
            };

            // Rng64 has no float method; derive a uniform [0,1) from its top 53 bits.
            let rand01 = |rng: &mut Rng64| -> f64 { (rng.next() >> 11) as f64 / (1u64 << 53) as f64 };

            let n_droplets = points.len() * (strength as usize) / 2 + points.len();
            let mut rng = Rng64::new(seed ^ 0x9E37_79B9_7F4A_7C15);
            let member: Vec<(i32, i32)> = points.iter().map(|p| (p.x, p.y)).collect();
            for _ in 0..n_droplets {
                // Random continuous start within the footprint disc (a member node + sub-cell jitter).
                let (sx, sy) = member[(rng.next() as usize) % member.len()];
                let mut px = (sx - ws_x0) as f64 + rand01(&mut rng);
                let mut py = (sy - ws_y0) as f64 + rand01(&mut rng);
                let (mut dir_x, mut dir_y) = (0.0f64, 0.0f64);
                let mut speed = HYDRO_INITIAL_SPEED;
                let mut water = HYDRO_INITIAL_WATER;
                let mut sediment = 0.0f64;

                for _ in 0..HYDRO_MAX_LIFETIME {
                    let (nx, ny) = (px.floor() as i32, py.floor() as i32);
                    let (u, v) = (px - nx as f64, py - ny as f64);
                    let (Some(h00), Some(h10), Some(h01), Some(h11)) = (
                        node_at(&hmap, nx, ny),     node_at(&hmap, nx + 1, ny),
                        node_at(&hmap, nx, ny + 1), node_at(&hmap, nx + 1, ny + 1),
                    ) else { break };
                    let grad_x = (h10 - h00) * (1.0 - v) + (h11 - h01) * v;
                    let grad_y = (h01 - h00) * (1.0 - u) + (h11 - h10) * u;
                    let height_here = h00 * (1.0 - u) * (1.0 - v) + h10 * u * (1.0 - v)
                        + h01 * (1.0 - u) * v + h11 * u * v;

                    // Blend the running direction (inertia) with the downhill gradient, then
                    // normalise to a unit step. Flat + stalled → random unit dir so it explores.
                    dir_x = dir_x * HYDRO_INERTIA - grad_x * (1.0 - HYDRO_INERTIA);
                    dir_y = dir_y * HYDRO_INERTIA - grad_y * (1.0 - HYDRO_INERTIA);
                    let len = (dir_x * dir_x + dir_y * dir_y).sqrt();
                    if len <= 1e-8 {
                        let ang = rand01(&mut rng) * std::f64::consts::TAU;
                        dir_x = ang.cos();
                        dir_y = ang.sin();
                    } else {
                        dir_x /= len;
                        dir_y /= len;
                    }

                    let (old_px, old_py) = (px, py);
                    px += dir_x;
                    py += dir_y;

                    // Sample the new height (bilinear); leaving the workspace stops the droplet.
                    let (mx, my) = (px.floor() as i32, py.floor() as i32);
                    let (mu, mv) = (px - mx as f64, py - my as f64);
                    let (Some(n00), Some(n10), Some(n01), Some(n11)) = (
                        node_at(&hmap, mx, my),     node_at(&hmap, mx + 1, my),
                        node_at(&hmap, mx, my + 1), node_at(&hmap, mx + 1, my + 1),
                    ) else { break };
                    let new_height = n00 * (1.0 - mu) * (1.0 - mv) + n10 * mu * (1.0 - mv)
                        + n01 * (1.0 - mu) * mv + n11 * mu * mv;
                    let delta_height = new_height - height_here;

                    let capacity = (-delta_height * speed * water * HYDRO_SEDIMENT_CAPACITY_FACTOR)
                        .max(HYDRO_MIN_SEDIMENT_CAPACITY);

                    let (onx, ony) = (old_px.floor() as i32, old_py.floor() as i32);
                    let (ou, ov) = (old_px - onx as f64, old_py - ony as f64);
                    if delta_height > 0.0 || sediment > capacity {
                        // Deposit onto the four bilinear corners at the OLD position. Uphill: fill
                        // the pit, capped by carried sediment; else shed the over-capacity excess.
                        let amount = if delta_height > 0.0 {
                            delta_height.min(sediment)
                        } else {
                            (sediment - capacity) * HYDRO_DEPOSIT_SPEED
                        };
                        sediment -= amount;
                        modify(&mut hmap, onx,     ony,     amount * (1.0 - ou) * (1.0 - ov));
                        modify(&mut hmap, onx + 1, ony,     amount * ou * (1.0 - ov));
                        modify(&mut hmap, onx,     ony + 1, amount * (1.0 - ou) * ov);
                        modify(&mut hmap, onx + 1, ony + 1, amount * ou * ov);
                    } else {
                        // Erode, spread across the radial brush at the OLD position (never take
                        // more than the height drop). Cells outside the workspace drop out.
                        let amount = ((capacity - sediment) * HYDRO_ERODE_SPEED).min(-delta_height);
                        for &(dx, dy, bw) in &erosion_brush {
                            modify(&mut hmap, onx + dx, ony + dy, -amount * bw);
                        }
                        sediment += amount;
                    }

                    // deltaHeight is negative when descending → this speeds the droplet up; max(0)
                    // guards a NaN sqrt when climbing sharply. Evaporate, then stop if dry.
                    speed = (speed * speed + delta_height * HYDRO_GRAVITY).max(0.0).sqrt();
                    water *= 1.0 - HYDRO_EVAPORATE_SPEED;
                    if water < 0.01 { break; }
                }
            }

            // Commit final workspace heights back — footprint columns only (see arm comment).
            for p in points {
                let Some(&(cur_z, surf_bt, surf_paint)) = height_map.get(&(p.x, p.y)) else { continue };
                // Float into `blend` (22.10) — rounding first dropped sub-half-block erosion.
                let new_h = node_at(&hmap, p.x - ws_x0, p.y - ws_y0).unwrap_or(cur_z as f64);
                let target = blend(cur_z, new_h, weight(p.x, p.y), p.x, p.y);
                sculpt_column(world, p.x, p.y, cur_z, target, max_z, surf_bt, surf_paint, block_type, paint);
            }
        }
        SculptMode::Stamp => {
            // Retexture the surface block by local steepness (max height diff to an
            // 8-neighbour): flat → grass, moderate → dirt, steep → stone. Purely repaints
            // the top block; never changes heights. Ignores an explicit fill block.
            for p in points {
                let Some(&(cur_z, _surf_bt, _surf_paint)) = height_map.get(&(p.x, p.y)) else { continue };
                let slope = SCULPT_KERNEL.iter()
                    .filter_map(|((dx,dy),_)| height_map.get(&(p.x+dx, p.y+dy)).map(|v| (v.0 - cur_z).abs()))
                    .max().unwrap_or(0);
                set_block_abs(world, p.x, p.y, cur_z, classify_by_slope(slope), 0);
            }
        }
        SculptMode::Terrace => {
            // Quantize each column's height to N-block steps (Strength doubles as step size).
            let step = strength.max(1);
            for p in points {
                let Some(&(cur_z, surf_bt, surf_paint)) = height_map.get(&(p.x, p.y)) else { continue };
                let terraced = ((cur_z as f64 / step as f64).round() as i32) * step;
                let target = blend(cur_z, terraced as f64, weight(p.x, p.y), p.x, p.y);
                sculpt_column(world, p.x, p.y, cur_z, target, max_z, surf_bt, surf_paint, block_type, paint);
            }
        }
        SculptMode::Sharpen => {
            // Unsharp mask: push each column away from its 8-neighbour average — the inverse
            // of Smooth. Strength (1..8) scales how much of the deviation from the local
            // average gets amplified back in.
            let amount = strength as f64 / 8.0;
            for p in points {
                let Some(&(cur_z, surf_bt, surf_paint)) = height_map.get(&(p.x, p.y)) else { continue };
                let mut hsum = cur_z as f64;
                let mut wsum = 1.0;
                for ((dx, dy), k) in SCULPT_KERNEL {
                    if let Some(v) = height_map.get(&(p.x + dx, p.y + dy)) {
                        hsum += v.0 as f64 * k;
                        wsum += k;
                    }
                }
                if wsum <= 1.0 { continue; }
                let avg = hsum / wsum;
                // Float into `blend` (22.10): rounding here first swallowed any deviation under ~half a
                // block at the default strength, so sharpen did nothing on gentle terrain.
                let sharpened = cur_z as f64 + (cur_z as f64 - avg) * amount;
                let target = blend(cur_z, sharpened, weight(p.x, p.y), p.x, p.y);
                sculpt_column(world, p.x, p.y, cur_z, target, max_z, surf_bt, surf_paint, block_type, paint);
            }
        }
        SculptMode::Slope => {
            // Planar flatten: level toward an angled plane through the anchor column, tilted
            // by slope_dx/slope_dy (rise per block along X/Y). Requires an anchor, same as
            // Flatten — a flat (0-tilt) plane through the anchor is exactly Flatten's result.
            let (sdx, sdy) = (slope_dx.unwrap_or(0.0), slope_dy.unwrap_or(0.0));
            let anchor = anchor_x.zip(anchor_y);
            let anchor_z = anchor.and_then(|(ax, ay)| height_map.get(&(ax, ay)).map(|v| v.0));
            let Some(anchor_z) = anchor_z else { return Err("No surface".into()) };
            let (ax, ay) = anchor.unwrap();
            for p in points {
                let Some(&(cur_z, surf_bt, surf_paint)) = height_map.get(&(p.x, p.y)) else { continue };
                let plane_z = anchor_z as f64 + sdx * (p.x - ax) as f64 + sdy * (p.y - ay) as f64;
                let target = blend(cur_z, plane_z, weight(p.x, p.y), p.x, p.y);
                sculpt_column(world, p.x, p.y, cur_z, target, max_z, surf_bt, surf_paint, block_type, paint);
            }
        }
        SculptMode::Smear => {
            // Lateral height advection: pull each column's height from a position offset
            // opposite the drag direction, so terrain drags along with the brush like wet
            // paint. Sources are read fresh from the world (pre-mutation) for the whole
            // footprint first — points may overlap each other's sources within one stamp.
            let (sdx, sdy) = (smear_dx.unwrap_or(0), smear_dy.unwrap_or(0));
            if sdx == 0 && sdy == 0 { return Ok(()); }
            // Explicit shared reborrow: the `.map` closure only needs read access, and capturing
            // `world` (a `&mut LoadedWorld`) directly would move the unique borrow into the
            // closure, leaving it unusable for `sculpt_column` below.
            let world_ref = &*world;
            let sources: Vec<Option<(i32, u8, u8)>> = points.iter().map(|p| {
                let (sx, sy) = (p.x - sdx, p.y - sdy);
                surface_z_capped(world_ref, sx, sy, cap).map(|z| {
                    (z, read_block_abs(world_ref, sx, sy, z), read_paint_abs(world_ref, sx, sy, z))
                })
            }).collect();
            for (p, src) in points.iter().zip(sources.iter()) {
                let Some(&(cur_z, surf_bt, surf_paint)) = height_map.get(&(p.x, p.y)) else { continue };
                let Some((src_z, _, _)) = *src else { continue };
                let target = blend(cur_z, src_z as f64, weight(p.x, p.y), p.x, p.y);
                sculpt_column(world, p.x, p.y, cur_z, target, max_z, surf_bt, surf_paint, block_type, paint);
            }
        }
        SculptMode::Rock | SculptMode::Carve => {
            // Volumetric: bypasses points/height_map/weight/blend entirely — a 3D density
            // field stamped once around the dial centre (or the footprint's bbox centre when
            // no dial was supplied). Rock never touches the float workspace; Carve changes the
            // heights `fheight` caches, so it drops that cache and cuts against the stroke's
            // pre-stroke heightmap (`carve_ref`) instead.
            let (rcx, rcy, rr) = field_dial(dial, (x_min, y_min, x_max, y_max));
            let rp = rock.clone().unwrap_or_default();
            let carve = mode == SculptMode::Carve;
            if carve { session.fheight.clear(); }
            field_stamp(
                world, rcx, rcy, rr, &rp, seed, cap, clip_rect, mask.map(|m| &**m), block_type, paint, carve,
                carve.then_some(&mut session.carve_ref),
            );
        }
    }
    Ok(())
}

/// In-guard sculpt path: the whole flush (compute *and* commit) under one exclusive write guard,
/// via `with_edit_grouped`. The `sculpt_terrain` command no longer takes this route — it splits the
/// two phases across a read and a write guard (`sculpt_split`, audit H1) — but this is what the
/// unit tests drive, and it is the reference the split path is required to match byte for byte.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn sculpt_terrain_inner(
    ws: &mut WorldState,
    points: Option<Vec<SculptPoint>>,
    mode: String,
    strength: i32,
    seed: u64,
    block_type: Option<u8>,
    paint: Option<u8>,
    freq: Option<f64>,
    noise_mode: Option<String>,
    softness: Option<f64>,
    profile: Option<String>,
    grab_delta: Option<i32>,
    anchor_x: Option<i32>,
    anchor_y: Option<i32>,
    stamp_cx: Option<i32>,
    stamp_cy: Option<i32>,
    stamp_radius: Option<i32>,
    use_cap: Option<bool>,
    group_id: Option<u64>,
    slope_dx: Option<f64>,
    slope_dy: Option<f64>,
    smear_dx: Option<i32>,
    smear_dy: Option<i32>,
    // Row 6: `clip_rect` = server-side selection mask (cells outside get weight 0, i.e. skipped);
    // `strength_f` = fractional per-stamp strength override for delta modes (the float workspace
    // makes it meaningful — UI still ships the integer 1–8 slider).
    clip_rect: Option<[i32; 4]>,
    strength_f: Option<f64>,
    rock: Option<RockParams>,
) -> Result<EditResult, String> {
    let req = SculptRequest {
        points, mode: mode.parse()?, strength, seed, block_type, paint, freq, noise_mode, softness, profile,
        grab_delta, anchor_x, anchor_y, stamp_cx, stamp_cy, stamp_radius, use_cap, slope_dx, slope_dy,
        smear_dx, smear_dy, stamp_centers: None, clip_rect, strength_f, rock,
    };
    run_sculpt_request(ws, req, group_id)
}

/// Batched sibling of `sculpt_terrain_inner` (audit M1): applies every centre in `centers` inside a
/// *single* `with_edit_grouped` closure — each stamp sees the previous one's committed result and
/// the float session accumulates residuals across them, exactly as N separate same-group
/// `sculpt_terrain_inner` calls would, but with one chunk snapshot/diff/render for the whole flush
/// instead of N. The undo stack also gains one `UndoEntry` per flush instead of N — same observable
/// undo/redo granularity, since `count_undo_groups`/`step_history` already
/// collapse a run of same-`group_id` entries into one logical unit. Byte-for-byte equivalent to N
/// sequential `sculpt_terrain_inner` calls sharing `group_id`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn sculpt_terrain_batch_inner(
    ws: &mut WorldState,
    centers: Vec<[i32; 2]>,
    mode: String,
    strength: i32,
    seed: u64,
    block_type: Option<u8>,
    paint: Option<u8>,
    freq: Option<f64>,
    noise_mode: Option<String>,
    softness: Option<f64>,
    profile: Option<String>,
    grab_delta: Option<i32>,
    anchor_x: Option<i32>,
    anchor_y: Option<i32>,
    r: i32,
    use_cap: Option<bool>,
    group_id: Option<u64>,
    slope_dx: Option<f64>,
    slope_dy: Option<f64>,
    smear_dx: Option<i32>,
    smear_dy: Option<i32>,
    clip_rect: Option<[i32; 4]>,
    strength_f: Option<f64>,
    rock: Option<RockParams>,
) -> Result<EditResult, String> {
    let req = SculptRequest {
        points: None, mode: mode.parse()?, strength, seed, block_type, paint, freq, noise_mode, softness, profile,
        grab_delta, anchor_x, anchor_y, stamp_cx: None, stamp_cy: None, stamp_radius: Some(r), use_cap, slope_dx,
        slope_dy, smear_dx, smear_dy, stamp_centers: Some(centers), clip_rect, strength_f, rock,
    };
    run_sculpt_request(ws, req, group_id)
}

/// Resolve `req` against `ws` (its cutaway cap and stored mask) and run it through [`run_sculpt_in_guard`].
#[cfg(test)]
fn run_sculpt_request(ws: &mut WorldState, req: SculptRequest, group_id: Option<u64>) -> Result<EditResult, String> {
    let (cap, mask) = (req.cap_from(ws.view_cap_z), sculpt_mask(ws, req.clip_rect));
    let (args, stamps, label) = req.resolve(cap, mask)?;
    run_sculpt_in_guard(ws, &label, group_id, args, stamps)
}

/// Shared body of the two in-guard entry points: one `with_edit_grouped` over the whole flush.
#[cfg(test)]
fn run_sculpt_in_guard(
    ws: &mut WorldState,
    label: &str,
    group_id: Option<u64>,
    args: SculptArgs,
    stamps: Vec<SculptStamp>,
) -> Result<EditResult, String> {
    let rect = sculpt_flush_rect(&args, &stamps).ok_or("No points")?;
    // Live-stroke float workspace (row 6). Pull the session owned by this stroke's `group_id` (or
    // start fresh); mode math blends into `session.fheight` so sub-block deltas accumulate across
    // stamps instead of being rounded away every call. Taken out of `ws` here so the edit closure
    // can borrow it mutably alongside `world` (which `with_edit_inner` takes out of `ws`).
    let mut session = take_sculpt_session(ws, group_id);
    let result = with_edit_grouped(ws, label, rect, group_id, |world| {
        run_sculpt_flush(world, &mut session, &args, &stamps)
    });
    // Persist the float workspace only for a real (grouped) live stroke — a one-shot call (group
    // `None`: shape fills, Live-brush-OFF) has no successor stamp to accumulate into, so its session
    // is discarded and behaves exactly like the old per-call round. A foreign edit or undo/redo will
    // reap a persisted session at one of the invalidation choke points (see `SculptSession`).
    if sculpt_persists_session(args.mode, group_id) {
        ws.sculpt_session = Some(session);
    }
    result
}

// ── Fill surface (flood fill) ─────────────────────────────────────────────────

/// Read-only BFS over the 4-connected surface region matching the seed column's top block (and its
/// paint when `match_paint`), capped at `max` cells. Cells are `(x, y, surface_z)`. Errors only when
/// the seed has no surface / is air; an empty `Ok` can't happen for a valid seed but callers handle it.
/// `cap` is the cutaway ceiling (`view_cap_z`): surfaces are read below it, as the map shows them.
/// The `bool` is `true` when the cap stopped the walk with matching cells still unvisited (22.2).
/// Split out so `fill_surface` and `magic_wand_select` share it and it runs on a bare `LoadedWorld`.
fn surface_region_bfs(
    world: &LoadedWorld,
    wx: i32, wy: i32,
    match_paint: bool,
    max: u32,
    cap: Option<i32>,
) -> Result<(Vec<(i32, i32, i32)>, bool), &'static str> {
    let seed_z     = surface_z_capped(world, wx, wy, cap).ok_or("No surface at position")?;
    let seed_bt    = read_block_abs(world, wx, wy, seed_z);
    let seed_paint = read_paint_abs(world, wx, wy, seed_z);
    if seed_bt == 0 { return Err("No block at surface"); }
    let ww = (world.w_chunks * 16) as i32;
    let wh = (world.h_chunks * 16) as i32;

    let matches = |x: i32, y: i32| -> Option<i32> {
        let sz = surface_z_capped(world, x, y, cap)?;
        if read_block_abs(world, x, y, sz) != seed_bt { return None; }
        if match_paint && read_paint_abs(world, x, y, sz) != seed_paint { return None; }
        Some(sz)
    };
    let (cells, left) = bfs_cells(
        (wx, wy),
        max as usize,
        |(x, y)| matches(x, y).map(|sz| (x, y, sz)),
        |(x, y), push| for (dx, dy) in [(-1i32, 0i32), (1, 0), (0, -1), (0, 1)] {
            let (nx, ny) = (x + dx, y + dy);
            if nx >= 0 && ny >= 0 && nx < ww && ny < wh { push((nx, ny)); }
        },
    );
    // Truncated only if the cap stopped the walk with a matching cell still queued (22.2).
    let truncated = left.iter().any(|&(qx, qy)| matches(qx, qy).is_some());
    Ok((cells, truncated))
}

/// Flood-fill connected surface blocks of the same type as the seed position.
#[tauri::command(async)]
fn fill_surface(
    wx: i32, wy: i32,
    new_type: BlockId, new_paint: PaintId,
    max_fill: u32,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    fill_surface_inner(&state, wx, wy, new_type.get(), new_paint.get(), max_fill)
}

fn fill_surface_inner(
    state: &AppState,
    wx: i32, wy: i32,
    new_type: u8, new_paint: u8,
    max_fill: u32,
) -> Result<EditResult, String> {
    if new_paint > 54 { return Err("Invalid paint".into()); }
    let max_fill = max_fill.clamp(1, 50_000);

    // Row 18.7: discovery under the read guard, commit under the write guard (`plan_then_commit`,
    // 45.2). The cutaway cap is read under the same guard as the BFS, so a re-plan sees a fresh one.
    let (mut ws, FloodPlan { cells: fill_cells, rect, truncated }) = plan_then_commit(state, "[FLOOD]", |ws, world| {
        let (fill_cells, truncated) = surface_region_bfs(world, wx, wy, true, max_fill, ws.view_cap_z)?;
        if fill_cells.is_empty() {
            return Err("No fillable surface found".into());
        }
        let (x0, y0, x1, y1) = fill_cells.iter().fold(
            (i32::MAX, i32::MAX, i32::MIN, i32::MIN),
            |(x0,y0,x1,y1), &(x,y,_)| (x0.min(x), y0.min(y), x1.max(x), y1.max(y))
        );
        Ok(FloodPlan { cells: fill_cells, rect: (x0, y0, x1, y1), truncated })
    })?;
    let label = format!("Fill {} blocks", fill_cells.len());
    let mut result = with_edit(&mut ws, &label, rect, |world| {
        for &(x, y, z) in &fill_cells {
            set_block_abs(world, x, y, z, new_type, new_paint);
        }
        Ok(())
    })?;
    if truncated {
        result.warnings.push(format!("Fill stopped at the {max_fill}-block limit — the region is larger; fill again to continue."));
    }
    Ok(result)
}

// ── Selection helpers ─────────────────────────────────────────────────────────

#[derive(Serialize)]
struct SelectRect { x1: i32, y1: i32, x2: i32, y2: i32, truncated: bool }

/// Flood-fill select connected surface region matching (wx,wy).
/// When match_paint is false, only block type is compared (ignores paint colour).
/// Returns the bounding box of the selected region AND stores the exact matched footprint as the
/// active `SelectionMask` (keyed to that bbox), so a subsequent Delete/Fill affects only the shaped
/// cells — not the whole box, which was the long-standing "wand selects unrelated cells" bug (the
/// BFS already visited the true shape; it just used to be discarded once the bbox was computed).
#[tauri::command(async)]
fn magic_wand_select(
    wx: i32, wy: i32,
    match_paint: bool,
    state: tauri::State<'_, AppState>,
) -> Result<Option<SelectRect>, String> {
    magic_wand_select_inner(&state, wx, wy, match_paint)
}

fn magic_wand_select_inner(
    state: &AppState,
    wx: i32, wy: i32,
    match_paint: bool,
) -> Result<Option<SelectRect>, String> {
    // Row 18.7: BFS + mask rasterisation run under the *read* guard; only installing the mask takes
    // the write guard (`plan_then_commit`, 45.2: a swapped world installs no mask). Result:
    // `Ok(None)` = nothing matched (existing mask left alone).
    const MAX_CELLS: u32 = 50_000;
    let (mut ws, outcome) = plan_then_commit(state, "[WAND]", |ws, world| -> Result<Option<(SelectRect, Vec<u8>)>, String> {
        // Seed with no surface / air → no selection, same as an empty match.
        let (matched, truncated) = match surface_region_bfs(world, wx, wy, match_paint, MAX_CELLS, ws.view_cap_z) {
            Ok(m) => m,
            Err(_) => return Ok(None),
        };
        if matched.is_empty() { return Ok(None); }
        let (mut x_min, mut y_min, mut x_max, mut y_max) = (wx, wy, wx, wy);
        for &(x, y, _) in &matched {
            x_min = x_min.min(x); y_min = y_min.min(y);
            x_max = x_max.max(x); y_max = y_max.max(y);
        }
        let rect = SelectRect { x1: x_min, y1: y_min, x2: x_max, y2: y_max, truncated };
        // Rasterise the matched cells into a bitset over the bbox. `w`/`h` come from the BFS bbox,
        // which (unlike the BFS cell count) is not itself capped — a diagonal or ring-shaped run can
        // span the whole world, so the area must be computed in `usize`/`saturating_mul` (audit H8),
        // matching `set_selection_mask`'s sibling path, not `i32`.
        let w = (rect.x2 - rect.x1 + 1) as usize;
        let h = (rect.y2 - rect.y1 + 1) as usize;
        const MAX_MASK_BBOX_AREA: usize = 64 * 1024 * 1024; // 64M cells ≈ 8 MB bitset
        if w.saturating_mul(h) > MAX_MASK_BBOX_AREA {
            return Err(format!("Wand match bbox too large ({w}×{h}) to store as a shaped selection"));
        }
        let mut bits = vec![0u8; w.saturating_mul(h).div_ceil(8)];
        for (x, y, _) in matched {
            let idx = (y - rect.y1) as usize * w + (x - rect.x1) as usize;
            bits[idx >> 3] |= 1u8 << (idx & 7);
        }
        Ok(Some((rect, bits)))
    })?;
    let Some((rect, bits)) = outcome else { return Ok(None) };
    ws.selection_mask = Some(SelectionMask { x1: rect.x1, y1: rect.y1, x2: rect.x2, y2: rect.y2, bits });

    Ok(Some(rect))
}

/// Install an explicit non-rectangular selection footprint (used by the lasso tool). `bits_b64` is a
/// base64 row-major bitset over the bbox — `ceil(width*height/8)` bytes, bit `(y-y1)*width+(x-x1)`.
/// Rejects a size that doesn't match the bbox so a malformed payload can't produce an under-read
/// mask (`contains` would then silently treat missing bytes as unselected — a rejection is clearer).
#[tauri::command(async)]
fn set_selection_mask(
    x1: i32, y1: i32, x2: i32, y2: i32,
    bits_b64: String,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    if x2 < x1 || y2 < y1 {
        return Err("Invalid mask bbox: x2/y2 must be >= x1/y1".into());
    }
    let bits = STANDARD.decode(bits_b64.as_bytes()).map_err(|e| format!("Bad mask base64: {e}"))?;
    let w = (x2 - x1 + 1) as usize;
    let h = (y2 - y1 + 1) as usize;
    let need = w.saturating_mul(h).div_ceil(8);
    if bits.len() != need {
        return Err(format!("Mask size mismatch: got {} bytes, need {} for {w}×{h}", bits.len(), need));
    }
    let mut ws = write_ws(&state);
    ws.selection_mask = Some(SelectionMask { x1, y1, x2, y2, bits });
    Ok(())
}

/// Drop the active non-rectangular selection footprint. The frontend calls this on any selection
/// reshape (new marquee, edge resize, select-all, 3D two-click, clear) so a stale wand/lasso shape
/// never lingers; edits then behave rect-only. (The backend also re-checks the rect every edit, so
/// this is defense-in-depth, not the sole guard — see `SelectionMask`.)
#[tauri::command(async)]
fn clear_selection_mask(state: tauri::State<'_, AppState>) -> Result<(), String> {
    let mut ws = write_ws(&state);
    ws.selection_mask = None;
    Ok(())
}

/// Slide the active selection mask's bbox by (dx, dy) without touching its bits — the box-only
/// nudge path (22.1), so a wand/lasso shape survives a move of just the selection outline.
/// No mask → no-op.
#[tauri::command(async)]
fn shift_selection_mask(dx: i32, dy: i32, state: tauri::State<'_, AppState>) -> Result<(), String> {
    let mut ws = write_ws(&state);
    if let Some(m) = ws.selection_mask.as_mut() {
        m.x1 += dx; m.x2 += dx; m.y1 += dy; m.y2 += dy;
    }
    Ok(())
}

/// The active mask, or "no mask" — a single `IpcResponse` type rather than `Option<…>`, since the
/// binary envelope (audit H2) is framed by the payload type itself and `Option` has no framing of
/// its own. Absence is a `null` JSON header with an empty body; JS reads `header === null`.
struct SelectionMaskInfo {
    mask: Option<SelectionMaskHeader>,
    /// Row-major bitset over the bbox; empty when `mask` is `None`.
    bits: Vec<u8>,
}

#[derive(Serialize)]
struct SelectionMaskHeader { x1: i32, y1: i32, x2: i32, y2: i32 }

impl tauri::ipc::IpcResponse for SelectionMaskInfo {
    fn body(self) -> tauri::Result<tauri::ipc::InvokeResponseBody> {
        ipc_envelope_one(&self.mask, self.bits)
    }
}

/// Return the active non-rectangular selection footprint (bbox + bitset), or a null header when the
/// selection is a plain rectangle. The map-canvas overlay decodes this to fill only the shaped cells.
#[tauri::command(async)]
fn get_selection_mask(state: tauri::State<'_, AppState>) -> Result<SelectionMaskInfo, String> {
    let ws = read_ws(&state);
    Ok(match ws.selection_mask.as_ref() {
        Some(m) => SelectionMaskInfo {
            mask: Some(SelectionMaskHeader { x1: m.x1, y1: m.y1, x2: m.x2, y2: m.y2 }),
            bits: m.bits.clone(),
        },
        None => SelectionMaskInfo { mask: None, bits: Vec::new() },
    })
}

// ── Scatter / Array paste ─────────────────────────────────────────────────────

/// One flat stamp of the clipboard at `(px, py)`, `dz = 0` at `z_anchor + elevation_offset`. Shared by
/// `paste_at` (once) and `scatter_paste`/`array_paste` (per placement); returns the clipped count.
fn paste_clipboard_at(
    world: &mut (impl VoxelViewMut + VoxelView),
    px: i32, py: i32,
    block_types: &[u8], paints: &[u8],
    width: i32, height: i32, depth: i32, z_anchor: i32,
    elevation_offset: i32, ignore_air: bool,
    max_z: i32,
    mask: Option<&[u8]>,
) -> u32 {
    // Shaped clipboard: unmasked columns don't stamp (scatter/array honour the shape too).
    stamp_columns(world, px, py, block_types, paints, width, height, depth, ignore_air, max_z,
        |dx, dy| mask.is_none_or(|m| bit_set(m, (dy * width + dx) as usize)),
        |_, _, _| Some(z_anchor + elevation_offset))
}

/// The seeded placement sequence `scatter_paste` uses: `count` top-left positions drawn from
/// `x1..x1+range_x` × `y1..y1+range_y`.
fn scatter_placements(x1: i32, y1: i32, range_x: i32, range_y: i32, count: i32, seed: u64) -> Vec<(i32, i32)> {
    let (range_x, range_y) = (range_x.max(1) as u64, range_y.max(1) as u64);
    let mut rng = Rng64::new(if seed == 0 { 0xdeadbeef_cafebabe } else { seed });
    (0..count).map(|_| {
        let px = x1 + (rng.next() % range_x) as i32;
        let py = y1 + (rng.next() % range_y) as i32;
        (px, py)
    }).collect()
}

/// Paste clipboard at `count` random positions within the bounding box.
#[tauri::command(async)]
fn scatter_paste(
    x1: i32, y1: i32, x2: i32, y2: i32,
    count: i32,
    seed: u64,
    elevation_offset: i32,
    ignore_air: bool,
    terrain_above: Option<bool>,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    let _clip = clipboard_shared();
    scatter_paste_inner(&mut write_ws(&state), x1, y1, x2, y2, count, seed, elevation_offset, ignore_air, terrain_above)
}

/// `scatter_paste` minus the tauri `State` (callable from tests, per the `_inner` convention).
#[allow(clippy::too_many_arguments)]
fn scatter_paste_inner(
    ws: &mut WorldState,
    x1: i32, y1: i32, x2: i32, y2: i32,
    count: i32, seed: u64,
    elevation_offset: i32, ignore_air: bool, terrain_above: Option<bool>,
) -> Result<EditResult, String> {
    let count = count.clamp(1, 100);
    let mode = PasteMode { elevation_offset, ignore_air, terrain_above };
    with_clipboard_edit(ws, mode, |cb| {
        // Placement range clamps to 1 (all pastes land at x1/y1) when the clipboard is larger than the
        // scatter box, so the actual paste footprint can extend past x2/y2. Widen the snapshot/patch
        // rect to the true placement extent — otherwise chunks the paste touches beyond x2/y2 are
        // never snapshotted (breaks undo) and never included in the returned patch (stale map tiles).
        let range_x = (x2 - x1 - cb.width + 2).max(1);
        let range_y = (y2 - y1 - cb.height + 2).max(1);
        let max_px = x1 + range_x - 1;
        let max_py = y1 + range_y - 1;
        PastePlan {
            label: format!("Scatter paste ×{count}"),
            rect: (x1, y1, x2.max(max_px + cb.width - 1), y2.max(max_py + cb.height - 1)),
            placements: scatter_placements(x1, y1, range_x, range_y, count, seed),
        }
    })
}

/// Paste clipboard in a cols × rows grid with given spacing.
#[tauri::command(async)]
fn array_paste(
    origin_x: i32, origin_y: i32,
    cols: i32, rows: i32,
    spacing_x: i32, spacing_y: i32,
    elevation_offset: i32,
    ignore_air: bool,
    terrain_above: Option<bool>,
    state: tauri::State<'_, AppState>,
) -> Result<EditResult, String> {
    let _clip = clipboard_shared();
    array_paste_inner(&mut write_ws(&state), origin_x, origin_y, cols, rows, spacing_x, spacing_y, elevation_offset, ignore_air, terrain_above)
}

/// `array_paste` minus the tauri `State` (callable from tests, per the `_inner` convention).
#[allow(clippy::too_many_arguments)]
fn array_paste_inner(
    ws: &mut WorldState,
    origin_x: i32, origin_y: i32,
    cols: i32, rows: i32,
    spacing_x: i32, spacing_y: i32,
    elevation_offset: i32, ignore_air: bool, terrain_above: Option<bool>,
) -> Result<EditResult, String> {
    let cols = cols.clamp(1, 20);
    let rows = rows.clamp(1, 20);
    let mode = PasteMode { elevation_offset, ignore_air, terrain_above };
    with_clipboard_edit(ws, mode, |cb| {
        let step_x = if spacing_x > 0 { spacing_x } else { cb.width };
        let step_y = if spacing_y > 0 { spacing_y } else { cb.height };
        let x2 = origin_x + (cols - 1) * step_x + cb.width - 1;
        let y2 = origin_y + (rows - 1) * step_y + cb.height - 1;
        PastePlan {
            label: format!("Array paste {cols}×{rows}"),
            rect: (origin_x, origin_y, x2, y2),
            // Grid cells only (not the gaps between them), and only the clipboard's z bands (row 18.2).
            placements: (0..rows).flat_map(|row| (0..cols).map(move |col| (col, row)))
                .map(|(col, row)| (origin_x + col * step_x, origin_y + row * step_y))
                .collect(),
        }
    })
}

// ── Field diagnostics (ROADMAP-EDIT Stage 9.1) ──────────────────────────────

/// Backs the `Help ▸ Diagnostics…` panel's native-memory section. Sampled on demand only (the
/// panel's Refresh button) — never on a timer, per the "a diagnostic must never itself be a
/// performance problem" rule.
///
/// Deliberately carries **no path** — the frontend already holds `sourcePath` for the basename it
/// wants to show, and passing one through here would be one more place to remember the
/// full-path-leaks-a-username privacy rule.
#[derive(Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct MemStats {
    /// `std::env::consts::OS`/`ARCH` — cheap enough not to warrant `tauri_plugin_os` for two strings.
    os: &'static str,
    arch: &'static str,
    process: mem::ProcessMemory,
    system: mem::SystemMemory,
    platform: mem::PlatformState,
    world_loaded: bool,
    world_bytes: u64,
    chunk_size: u64,
    num_bands: u64,
    w_chunks: u32,
    h_chunks: u32,
    /// Header `version` field — see `WorldMeta::version`'s doc for how the frontend turns this
    /// (plus `max_z`) into a `NewFormat256z`/`NewDawn256z`/`Legacy64z` label.
    world_version: i32,
    undo_bytes: u64,
    redo_bytes: u64,
    undo_groups: u64,
    redo_groups: u64,
    undo_budget: u64,
    /// Live clipboard / selection-mask sizes (18.0). Read straight off `WorldState` — no counter.
    clipboard_bytes: u64,
    selection_mask_bytes: u64,
    /// Overview raster (18.15): heap bytes / granularity (0 = none built), lifetime
    /// served/scanned sample counts, and the configured budget.
    overview_bytes: u64,
    overview_granularity: u64,
    overview_served: u64,
    overview_scanned: u64,
    overview_budget: u64,
    /// The 18.0 peak counters (`mem::PEAKS`).
    peaks: mem::PeakSnapshot,
    /// `.emod` arena readout (37.N5c); `None` for a mapped world.
    arena: Option<emod_native::ArenaReadout>,
}

/// Installed RAM in bytes (0 = unknown). Lock-free; the frontend picks the stock memory preset
/// from it once per install (ROADMAP-EDIT 31.4).
#[tauri::command(async)]
fn system_ram_bytes() -> u64 {
    mem::system_memory().total_bytes
}

#[tauri::command(async)]
fn mem_stats(state: tauri::State<'_, AppState>) -> MemStats {
    let ws = read_ws(&state);
    let (world_loaded, world_bytes, chunk_size, num_bands, w_chunks, h_chunks, world_version) =
        match ws.world.as_ref() {
            Some(w) => (
                true,
                w.bytes.len() as u64,
                w.chunk_size as u64,
                w.num_bands as u64,
                w.w_chunks,
                w.h_chunks,
                world_version(w),
            ),
            None => (false, 0, 0, 0, 0, 0, 0),
        };
    let ov = ws.world.as_ref().and_then(|w| w.overview());
    MemStats {
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        process: mem::process_memory(),
        system: mem::system_memory(),
        platform: mem::platform_state(),
        world_loaded,
        world_bytes,
        chunk_size,
        num_bands,
        w_chunks,
        h_chunks,
        world_version,
        undo_bytes: ws.undo_bytes as u64,
        redo_bytes: ws.redo_bytes as u64,
        undo_groups: ws.undo_groups as u64,
        redo_groups: ws.redo_groups as u64,
        undo_budget: ws.undo_budget as u64,
        clipboard_bytes: ws.clipboard.as_ref().map_or(0, |c|
            (c.block_types.len() + c.paints.len() + c.mask.as_ref().map_or(0, |m| m.len())) as u64),
        selection_mask_bytes: ws.selection_mask.as_ref().map_or(0, |m| m.bits.len() as u64),
        overview_bytes: ov.map_or(0, |r| r.heap_bytes() as u64),
        overview_granularity: ov.map_or(0, |r| r.granularity() as u64),
        overview_served: ov.map_or(0, |r| r.counters().0),
        overview_scanned: ov.map_or(0, |r| r.counters().1),
        overview_budget: ws.overview_budget as u64,
        peaks: mem::PEAKS.snapshot(),
        arena: ws.world.as_ref().and_then(emod_native::arena_readout),
    }
}

/// Write text to a path the user picked in a save dialog — the Diagnostics panel's "Save as
/// .txt…" escape hatch. No `AppState`, so plain sync.
#[tauri::command]
fn write_text_file(path: String, contents: String) -> Result<(), String> {
    // Hardening (B-23): only plain-text report extensions, whatever the webview asks for.
    let ext = std::path::Path::new(&path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if !matches!(ext.as_deref(), Some("txt" | "log" | "json")) {
        return Err("write_text_file only writes .txt, .log or .json files".into());
    }
    fs::write(&path, contents).map_err(|e| format!("write {path}: {e}"))
}

pub fn run() {
    sweep_stale_temps(); // clear staging temps leaked by a previous clean quit
    tauri::Builder::default()
        // Must stay `AppState` (= `RwLock<WorldState>`), not a bare `RwLock::new` of some other
        // type: `manage` is generic, so a mismatch here compiles fine and fails at *runtime* on
        // the first `State<'_, AppState>` resolution.
        .manage(AppState::new(WorldState::new()))
        .manage(LongOps::default())
        .manage(QuitGuard::default())
        .manage(ExpandCancel::default())
        .manage(network::NetCancel::default())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            network::sweep_download_temps_at_startup(app.handle());
            // Windows-only, and only when `VUENCEDIT_TRIM=1` — see `working_set`.
            working_set::spawn_idle_trimmer(app.handle().clone());
            // Windows: let precision-touchpad pinches reach the page as Ctrl+wheel (34.7).
            #[cfg(windows)]
            {
                use tauri::Manager;
                for w in app.webview_windows().values() { enable_touchpad_pinch(w); }
            }
            // The persisted overview rasters (18.15), swept in the background.
            {
                use tauri::Manager;
                if let Ok(dir) = app.path().app_data_dir() { overview::init_store(dir.join("overview")); }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            set_traffic_lights_hidden,
            set_document_edited,
            title_double_click_action,
            set_quit_guard,
            native_edit_action,
            load_world,
            emod_worlds::list_emod_worlds,
            emod_worlds::read_emod_photo,
            get_world_info,
            backup_status,
            fetch_tile,
            chunk_occupancy,
            set_view_cap,
            set_view_relief,
            set_view_lod,
            set_undo_budget,
            set_clipboard_cap,
            set_overview_budget,
            set_world_cache_budget,
            export_png,
            describe_selection,
            delete_blocks,
            replace_blocks,
            gradient_fill,
            paint_blocks,
            fill_connected_face,
            save_world,
            preflight_save_copy,
            save_world_copy,
            close_world,
            autosave_world,
            load_autosave,
            get_autosave_info,
            discard_autosave,
            undo_edit,
            redo_edit,
            list_undo_stack,
            copy_selection,
            rotate_clipboard,
            mirror_clipboard_x,
            mirror_clipboard_y,
            paste_at,
            paste_terrain,
            render_zslice_patch,
            extrude_selection,
            move_selection,
            render_clipboard_preview,
            render_paste_lens,
            render_selection_lens,
            save_prefab,
            load_prefab,
            get_default_prefab_dir,
            list_prefabs,
            delete_prefab,
            rename_prefab,
            path_exists,
            render_prefab_thumbnail,
            generate_trees,
            simulate_flow,
            pool_fill,
            flood_fill_3d,
            generate_wavy_surface,
            search_worlds,
            list_worlds,
            fetch_featured_worlds,
            fetch_world_preview,
            download_world,
            cancel_net_transfer,
            render_upload_thumbnail,
            upload_world,
            check_for_update,
            get_surface_z,
            rename_world,
            sculpt_terrain,
            fill_surface,
            magic_wand_select,
            set_selection_mask,
            clear_selection_mask,
            get_selection_mask,
            shift_selection_mask,
            scatter_paste,
            array_paste,
            get_chunk_geometry,
            get_lamps_near,
            pick_block,
            set_cursor_lock,
            create_world,
            preview_world,
            cancel_world_gen,
            set_spawn_pos,
            set_player_pos,
            get_player_pos,
            get_records,
            get_record_overlay,
            pick_block_surface,
            get_cursor_block,
            load_eden_template,
            fetch_template_tile,
            expand_world,
            worldgen::rebuild::expand_fill,
            worldgen::ghost::fetch_ghost_tile,
            worldgen::ghost::set_ghost_pick,
            worldgen::reset::reset_land,
            cancel_long_op,
            cancel_expand,
            materialize_chunks,
            worldgen::rebuild::materialize_fill,
            worldgen::rebuild::output_size_hint,
            worldgen::rebuild::expand_shape_counts,
            cancel_materialize,
            load_texture_pack,
            load_default_texture_pack,
            get_block_tables,
            mem_stats,
            system_ram_bytes,
            write_text_file,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            use tauri::{Emitter, Manager};
            match event {
                tauri::RunEvent::ExitRequested { code, api, .. } => {
                    let armed = app.state::<QuitGuard>().0.load(std::sync::atomic::Ordering::SeqCst);
                    if should_hold_exit(armed, code) {
                        api.prevent_exit();
                        let _ = app.emit("quit-requested", ());
                    }
                }
                tauri::RunEvent::Exit => {
                    exit_cleanup(&app.state::<AppState>(), overview::store_dir());
                    if let Ok(base) = app.path().app_data_dir() { release_autosave_owner(&base); }
                }
                _ => {}
            }
        });
}

// ── Records: signs + command blocks (27.0b, plan §3.4) ─────────────────────────────

/// One sign for the frontend. `x`/`y` editor-local, `z` absolute (`LoadedWorld::record_to_local`);
/// `i` is its index in the trailer (what record edits will name, 27.8).
#[derive(Serialize)]
struct SignRecord {
    i: u32,
    x: i32,
    y: i32,
    z: i32,
    /// Anchor face: 0 −x, 1 +x, 2 bottom, 3 top, 4 −y, 5 +y.
    a: i32,
    /// Board colour: a paint byte, 1..=54.
    b: i32,
    /// The quarter turn the text faces: 0 −x, 1 −y, 2 +x, 3 +y.
    c: i32,
    /// For display only (lossy UTF-8 of the bytes before the NUL).
    text: String,
}

#[derive(Serialize)]
struct CmdRecord {
    i: u32,
    x: i32,
    y: i32,
    z: i32,
    flags: i32,
    script: String,
}

/// `get_records`' result. Small JSON (≤ 6.5k signs under the 1 MiB cap).
#[derive(Serialize)]
struct RecordsInfo {
    /// `"none"` (no trailer), `"parsed"`, or `"opaque"` (kept verbatim, not editable — see `why`).
    status: &'static str,
    why: String,
    /// The trailer's size as the next save writes it, and the cap.
    bytes: u64,
    cap: u64,
    signs: Vec<SignRecord>,
    cmds: Vec<CmdRecord>,
    /// Records adopted from sidecars on load and not yet saved into the world (plan §6.2).
    adopted: RecordCounts,
    /// `DirtyState::records_seq` as of this snapshot: the baseline the frontend compares each
    /// `EditResult.records.seq` against (27.8a-1).
    seq: u64,
}

/// The open world's signs and command blocks (replaces `get_signs`). Refetch after any edit whose
/// result reports a record change (27.8a).
#[tauri::command(async)]
fn get_records(state: tauri::State<'_, AppState>) -> Result<RecordsInfo, String> {
    let ws = read_ws(&state);
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    let mut info = records_info(world, ws.adopted.as_ref().filter(|_| ws.dirty.trailer_adopt_pending));
    info.seq = ws.dirty.records_seq;
    Ok(info)
}

fn records_info(world: &LoadedWorld, adopted: Option<&AdoptedSidecars>) -> RecordsInfo {
    let t = &world.trailer;
    let bytes = world.file_tail().len() as u64;
    let lossy = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    RecordsInfo {
        status: if !t.parsed() { "opaque" } else if bytes == 0 { "none" } else { "parsed" },
        why: t.why().to_string(),
        bytes,
        cap: trailer::MAX_BYTES as u64,
        signs: t.signs().iter().enumerate().map(|(i, s)| {
            let (x, y, z) = world.record_to_local(s.pos);
            SignRecord { i: i as u32, x, y, z, a: s.a, b: s.b, c: s.c, text: lossy(s.text()) }
        }).collect(),
        cmds: t.cmds().iter().enumerate().map(|(i, c)| {
            let (x, y, z) = world.record_to_local(c.pos);
            CmdRecord { i: i as u32, x, y, z, flags: c.flags, script: lossy(c.script()) }
        }).collect(),
        adopted: adopted.map(|a| a.counts).unwrap_or_default(),
        seq: 0,
    }
}

/// One drawable sign in `get_record_overlay`'s result (27.6a). Coordinates are editor-local blocks
/// in file axes (x, y horizontal, z height); geometry from `voxel_core::signs`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OverlaySign {
    /// Index into `get_records().signs`.
    i: u32,
    kind: voxel_core::signs::SignKind,
    /// The anchor block.
    pos: [i32; 3],
    /// The record's face code (0 -x, 1 +x, 3 top, 4 -y, 5 +y) and text direction.
    a: i32,
    c: i32,
    /// The record's paint byte as stored (may be out of 1..=54).
    b: i32,
    /// The board colour actually used (`PAINT_RGB[b]`, `b = 2`'s colour when out of range).
    colour: [u8; 3],
    text: String,
    vis: voxel_core::signs::SignVis,
    boxes: Vec<voxel_core::signs::SignBox>,
    quad: voxel_core::signs::Quad,
    font_px: f32,
}

#[derive(Serialize)]
struct OverlayCmd {
    i: u32,
    pos: [i32; 3],
    /// Exposed-face bitmask, bit = face code `a` (0 -x, 1 +x, 2 bottom, 3 top, 4 -y, 5 +y).
    faces: voxel_core::signs::FaceMask,
}

/// `get_record_overlay`'s result. Only signs that draw are listed (`vis` is always `"drawn"`);
/// the ones skipped are counted in `hiddenAir` / `hiddenFront`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OverlayInfo {
    signs: Vec<OverlaySign>,
    cmds: Vec<OverlayCmd>,
    hidden_air: u32,
    hidden_front: u32,
    /// A cap cut the nearest-first list short (signs or command blocks).
    truncated: bool,
}

const OVERLAY_MAX_SIGNS: usize = 512;
const OVERLAY_MAX_CMDS: usize = 256;

/// The overlay's data around `(cx, cy, cz)` (editor-local blocks, a camera position): signs within
/// `radius` and command blocks within `cmd_radius`, nearest first, capped. Read-only.
fn record_overlay(world: &LoadedWorld, cx: f64, cy: f64, cz: f64, radius: i32, cmd_radius: i32) -> OverlayInfo {
    use voxel_core::signs as sg;
    let mut out = OverlayInfo { signs: Vec::new(), cmds: Vec::new(), hidden_air: 0, hidden_front: 0, truncated: false };
    // An opaque trailer has no parsed records: signs()/cmds() are empty, so this is already the
    // empty result (never an error).
    let t = &world.trailer;
    let d2 = |p: (i32, i32, i32)| {
        let (dx, dy, dz) = (p.0 as f64 + 0.5 - cx, p.1 as f64 + 0.5 - cy, p.2 as f64 + 0.5 - cz);
        dx * dx + dy * dy + dz * dz
    };
    let (r2, c2) = ((radius as f64).powi(2), (cmd_radius as f64).powi(2));

    let mut sc: Vec<(f64, usize, (i32, i32, i32))> = t.signs().iter().enumerate()
        .filter(|(_, s)| matches!(s.a, 0 | 1 | 3 | 4 | 5))
        .map(|(i, s)| { let p = world.record_to_local(s.pos); (d2(p), i, p) })
        .filter(|&(d, _, _)| d <= r2)
        .collect();
    sc.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    for (_, i, p) in sc {
        let s = &t.signs()[i];
        let spec = sg::SignSpec { x: p.0, y: p.1, z: p.2, a: s.a, b: s.b, c: s.c, on_cmd: t.find_cmd(s.pos).is_some() };
        match sg::sign_visibility(world, &spec) {
            sg::SignVis::Drawn => {}
            sg::SignVis::HiddenAir => { out.hidden_air += 1; continue; }
            sg::SignVis::HiddenFront => { out.hidden_front += 1; continue; }
            sg::SignVis::Bottom => continue,
        }
        if out.signs.len() >= OVERLAY_MAX_SIGNS { out.truncated = true; continue; }
        let Some(g) = sg::sign_geometry(&spec) else { continue };
        out.signs.push(OverlaySign {
            i: i as u32, kind: g.kind, pos: [p.0, p.1, p.2], a: s.a, c: s.c, b: s.b,
            colour: sg::board_rgb(s.b),
            text: String::from_utf8_lossy(s.text()).into_owned(),
            vis: sg::SignVis::Drawn, boxes: g.boxes, quad: g.quad, font_px: g.font_px,
        });
    }

    let mut cc: Vec<(f64, usize, (i32, i32, i32))> = t.cmds().iter().enumerate()
        .map(|(i, c)| { let p = world.record_to_local(c.pos); (d2(p), i, p) })
        .filter(|&(d, _, _)| d <= c2)
        .collect();
    cc.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    for (_, i, p) in cc {
        if read_block_abs(world, p.0, p.1, p.2) == 0 { continue; }
        if out.cmds.len() >= OVERLAY_MAX_CMDS { out.truncated = true; break; }
        out.cmds.push(OverlayCmd { i: i as u32, pos: [p.0, p.1, p.2], faces: sg::cmd_faces(world, p.0, p.1, p.2) });
    }
    out
}

/// The 3D overlay's records near the camera: drawable signs (boards, posts, text quads, colour) and
/// command-block skin faces, nearest first (27.6a). `cx/cy/cz` are the camera in editor-local
/// blocks (the space `get_records` emits); `radiusOverride` replaces the sign radius (32; command
/// blocks then use twice it, default 64). Read lock only.
#[tauri::command(async)]
fn get_record_overlay(state: tauri::State<'_, AppState>, cx: f64, cy: f64, cz: f64, radius_override: Option<i32>) -> Result<OverlayInfo, String> {
    let ws = read_ws(&state);
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    let (r, cr) = match radius_override {
        Some(r) => { let r = r.clamp(1, 256); (r, r.saturating_mul(2)) }
        None => (voxel_core::signs::RADIUS, voxel_core::signs::CMD_RADIUS),
    };
    Ok(record_overlay(world, cx, cy, cz, r, cr))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod quit_guard_tests {
    use super::*;
    #[test]
    fn holds_only_os_exit_while_armed() {
        assert!(should_hold_exit(true, None));
        assert!(!should_hold_exit(false, None));
        assert!(!should_hold_exit(true, Some(0))); // programmatic exit() is never held
    }
    #[test]
    fn guard_arms_and_disarms() {
        let g = QuitGuard::default();
        g.0.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(g.0.load(std::sync::atomic::Ordering::SeqCst));
        g.0.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(!g.0.load(std::sync::atomic::Ordering::SeqCst));
    }
}
