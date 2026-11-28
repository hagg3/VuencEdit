//! Read-only native `.emod` open (ROADMAP-EDIT 37.N2c; plans `TEST WORLDS/emod-native-plan-2026-11-18.md`
//! §3.3, `emod-native-save-plan-2026-11-18.md` §2.1, `emod-native-memory-plan-2026-11-18.md` §3.3/§5.3).
//!
//! The default `.emod` open since 37.N6 (the old env switch is gone). `emod::stage_emod`'s own-format
//! export (26.4) survives only for tests and legacy format-2 autosave bases.
//!
//! **Open** = copy the user's `.emod` to a **session file** in the claimed autosave dir, cut any torn
//! or uncommitted tail off the *copy*, map the committed prefix read-only, and serve the world
//! from a `ColumnArena` whose eager regions (header, creatures, directory, trailer) come from the
//! index (`eden_format::emod::own_eager`). Columns decode on first touch. The user's file is never
//! opened for writing and never mapped, so Emod's compaction rename can't be blocked by us.
//!
//! **Edits, no save yet (37.N3).** Every edit path works on the arena: a write pins its slot
//! (invariant E), and [`spill`] appends the pinned columns to the session file as one batch, so
//! they become evictable again and the RAM ceiling holds while editing. [`safe_point`] (safe point 1:
//! the end of every edit, undo, redo and sculpt commit) spills when pinned bytes pass half the
//! cap and evicts when resident passes the cap; [`mid_edit`] (from `EditView`) spills inside one
//! huge edit.
//!
//! **⌘S (37.N4a)** goes through `emod::save_in_place`'s native branch: [`spill`] everything under
//! the write guard, then copy the dirty columns' records verbatim from the session file into the
//! user's `.emod` (save plan §3). The open hands `load_world` an `EmodSession` for the user's file
//! ([`NativeOpen::session`]). Save As to a `.eden`/zip ([`SAVE_AS_REFUSAL`]) is refused (Save a Copy, 37.N4c); Save As `.emod` is [`save_as_emod`] (37.N4e).
//!
//! **Autosave + recovery (37.N4b, save plan §4):** the session file *is* the autosave. A tick is
//! [`spill`] + a format-3 meta naming the session file's committed length and last COMMIT
//! (`lib.rs`, `autosave_native_tick`); recovery truncates the file to that length and opens it
//! again ([`reopen_session_file`]), and [`payload_diff`] says what is still owed to the user's
//! `.emod`. So the session file lives beside the autosave, never in the system temp; a
//! `NativeSession` keeps its file on drop while the meta names it, and [`sweep_session_files`]
//! is the housekeeping. A spill never touches `DirtyState`: spilled is not saved.
//!
//! The verify pass (invariant D) is [`ArenaSource::verify`] run by [`spawn_verify`]: damage that lazy
//! decoding would only find on first touch is reported shortly after open. **37.N5a:** it is followed
//! on the same thread by [`prefill_overview`], which fills the zoomed-out map's raster from transient
//! decodes (never into the arena) so the fit view is complete about a second after open.

use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eden_format::emod::{self, Codecs, ReadStatus, RecordType, Store};
use memmap2::{Mmap, MmapOptions};

use crate::world_arena::{ArenaLayout, ArenaSource, ColumnArena, VerifyOutcome};
use crate::{
    is_cancel_err, read_ws, AppState, parse_world_bytes, stage_copy_kind, stage_copy_progress_kind, BaseStatus, CopyKind,
    FileIdentity, LoadedWorld, LongOpHandle, WorldBytes, LONG_OP_CANCELLED,
};

/// What a refused Save As says (37.N4a: ⌘S back into the `.emod` works; Save a Copy as `.eden`
/// (37.N4c) is its own command; Save As `.emod` is 37.N4e).
pub(crate) const SAVE_AS_REFUSAL: &str = "This Eden CE world was opened with the experimental native reader, which can save only \
    as an .emod (Save As) or back into its own file (⌘S). To get a .eden, use \"Save a Copy as .eden…\".";

/// The env override of the arena cap, in MB. It beats the memory preset (37.N5b), so a measurement
/// run (memory plan §6) or the cap-0 test leg holds whatever the Settings say.
pub(crate) const ENV_CAP_MB: &str = "VUENCEDIT_ARENA_CAP_MB";

/// The cap before the frontend has pushed a preset (and in tests): Balanced's 64 MB (memory plan
/// §4.1). Low is 32 MB and High 128 MB, set by `MEMORY_PRESETS.worldCacheBytes`.
pub(crate) const DEFAULT_CAP: usize = 64 << 20;

/// The least / most the `set_world_cache_budget` command accepts (memory plan §4.1): a bad frontend
/// value can't turn the cap off (0 is the env's, for tests) or exceed the owner's RAM ceiling.
pub(crate) const MIN_WORLD_CACHE: usize = 16 << 20;
pub(crate) const MAX_WORLD_CACHE: usize = 256 << 20;

/// The budget the command stores: `bytes` clamped to [`MIN_WORLD_CACHE`]..=[`MAX_WORLD_CACHE`].
pub(crate) fn clamp_world_cache(bytes: usize) -> usize {
    bytes.clamp(MIN_WORLD_CACHE, MAX_WORLD_CACHE)
}

/// Pure parse of [`ENV_CAP_MB`] (unit-testable): a whole number of MB, `0` allowed (evict everything
/// at every safe point). Anything else → `preset`, the cap the memory setting asks for.
pub(crate) fn cap_from(v: Option<&str>, preset: usize) -> usize {
    v.and_then(|s| s.trim().parse::<usize>().ok()).and_then(|mb| mb.checked_mul(1 << 20)).unwrap_or(preset)
}

/// The cap a session opens with: the env override, else `preset` (`WorldState::world_cache_budget`).
pub(crate) fn session_cap(preset: usize) -> usize {
    cap_from(std::env::var(ENV_CAP_MB).ok().as_deref(), preset)
}

/// Is the env override set to something that parses? Then the live budget command leaves the cap alone.
pub(crate) fn cap_overridden() -> bool {
    std::env::var(ENV_CAP_MB).ok().is_some_and(|s| s.trim().parse::<usize>().is_ok())
}

/// The copy notice appears only for a world at least this big (a small copy is not worth a toast).
pub(crate) const NOTICE_MIN_BYTES: u64 = 256 << 20;

/// `412 MB`, `1.4 GB`: binary units, one decimal from a gigabyte up.
fn fmt_size(bytes: u64) -> String {
    const MB: u64 = 1 << 20;
    const GB: u64 = 1 << 30;
    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else {
        format!("{} MB", (bytes + MB / 2) / MB)
    }
}

/// The non-blocking notice shown after opening (memory plan §5.3, owner answer): only when the
/// session file was a **real copy** (an APFS clone is free) **and** the `.emod` is at least
/// [`NOTICE_MIN_BYTES`], naming the size. The size is the `.emod`'s own length, known before the copy.
pub(crate) fn copy_notice(kind: CopyKind, emod_len: u64) -> Option<String> {
    (kind == CopyKind::Copy && emod_len >= NOTICE_MIN_BYTES).then(|| {
        format!(
            "Opening this world made a {} working copy in VuencEdit's app data. It's removed when you close the world.",
            fmt_size(emod_len)
        )
    })
}

// ── the session file ─────────────────────────────────────────────────────────────────────────

const SESSION_SUFFIX: &str = ".session.emod";

/// A live native session's file, its writable `Store` and its verify pass's cancel flag. Lives in
/// `LoadedWorld::native` (last field, so the arena that maps the file drops first). **Dropping it
/// cancels the verify pass and deletes the session file unless the autosave meta beside it names
/// it** (37.N4b: then it is the crash autosave, and recovery, discard or housekeeping owns it).
/// That covers close, load of another world and every error path. A file we can't delete
/// (Windows, the verify thread still mapping it) is left to [`sweep_session_files`].
pub(crate) struct NativeSession {
    path: PathBuf,
    cancel: Arc<AtomicBool>,
    /// The session file, open for appending (37.N3: every spill is one batch + `COMMIT`). Only
    /// ever used through `&mut LoadedWorld`; the `Mutex` (never contended, `get_mut`) just makes
    /// the session `Sync` without asking that of `Store`. `None` only while dropping.
    store: Option<Mutex<Store>>,
    /// The last spill failed (disk full, I/O error) with this many bytes pinned: don't retry at
    /// every safe point, only once pinned bytes have grown by another half cap.
    spill_failed_at: Option<usize>,
}

impl NativeSession {
    fn new(path: PathBuf, store: Store) -> NativeSession {
        NativeSession { path, cancel: Arc::new(AtomicBool::new(false)), store: Some(Mutex::new(store)), spill_failed_at: None }
    }

    /// The session file's path (in the claimed autosave dir; a format-3 meta names it).
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    fn store_mut(&mut self) -> Option<&mut Store> {
        self.store.as_mut().map(|m| m.get_mut().unwrap_or_else(|e| e.into_inner()))
    }

    /// The session file's committed state: its truncation point and last COMMIT, which is what an
    /// autosave meta records (save plan §4.1). `None` while dropping, or for a store with no commit.
    pub(crate) fn committed(&mut self) -> Option<(u64, emod::CommitRef)> {
        let s = self.store_mut()?;
        Some((s.truncation_point(), s.last_commit()?))
    }
}

impl Drop for NativeSession {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        drop(self.store.take()); // close our handle first (Windows won't delete an open file)
        if !named_beside(&self.path) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// True when the autosave meta in `path`'s own directory names `path` (the session file is a
/// crash autosave, 37.N4b).
fn named_beside(path: &Path) -> bool {
    match (path.parent(), path.file_name().and_then(|n| n.to_str())) {
        (Some(dir), Some(name)) => meta_names(dir, name),
        _ => false,
    }
}

/// True for a file name this module would give a session file (the meta's `session.file` is
/// only ever trusted, and deleted, when it is one of these in the autosave dir).
pub(crate) fn is_session_file_name(name: &str) -> bool {
    name.starts_with("vuencedit_") && name.ends_with(SESSION_SUFFIX)
}

fn session_name(pid: u32) -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    format!("vuencedit_{pid}_{nanos}{SESSION_SUFFIX}")
}

/// Housekeeping (save plan §2.1): deletes every `*.session.emod` (and its `.compact*` leftovers)
/// in `dir` whose owning pid is dead **and** that `named_by_meta` doesn't claim. A live
/// sibling's files (pid in the name, as for temps) are never touched. Returns how many it removed.
pub(crate) fn sweep_session_files(dir: &Path, alive: &dyn Fn(u32) -> bool, named_by_meta: &dyn Fn(&str) -> bool) -> usize {
    let Ok(rd) = fs::read_dir(dir) else { return 0 };
    let mut removed = 0;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with("vuencedit_") || !(name.ends_with(SESSION_SUFFIX) || name.contains(&format!("{SESSION_SUFFIX}.compact"))) {
            continue;
        }
        let Some(pid) = crate::temp_owner_pid(&name) else { continue };
        if alive(pid) || named_by_meta(&name) {
            continue;
        }
        if fs::remove_file(e.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// `named_by_meta` for a real autosave dir: does `autosave.meta.json` mention `file_name`? A format-3
/// meta (37.N4b) names the live autosave's session file; older formats never name one.
pub(crate) fn meta_names(dir: &Path, file_name: &str) -> bool {
    fs::read_to_string(dir.join("autosave.meta.json")).is_ok_and(|m| m.contains(file_name))
}

// ── open ─────────────────────────────────────────────────────────────────────────────────────

pub(crate) struct NativeOpen {
    pub(crate) world: LoadedWorld,
    /// The user's `.emod` as ⌘S needs it (37.N4a): `load_world` takes it into `WorldState::emod`.
    pub(crate) session: Option<crate::emod::EmodSession>,
    /// The `.emod`'s identity before the copy (keys the persisted overview raster, 18.15).
    pub(crate) identity: FileIdentity,
    pub(crate) notice: Option<String>,
    /// The store's damage list plus singleton records that didn't decode (for the banner).
    pub(crate) damage: Vec<String>,
    /// The last batch was torn and cut from the session copy (informational).
    pub(crate) torn: bool,
}

fn open_error(e: emod::Error) -> String {
    match e {
        emod::Error::Refused(why) => format!("This .emod file can't be opened ({why})."),
        e => format!("Failed to read the .emod file: {e}"),
    }
}

/// Opens the `.emod` at `src` natively: session file in `dir` (named for process `pid`), arena
/// with `cap` bytes of cache. On any error nothing is left behind.
///
/// Same refusals as staging (a palette world, a file the store refuses, an unreadable header or
/// creature block), plus one of its own: a world whose chunk size disagrees with the file's band
/// count, which the arena couldn't serve and staging would have parsed into overlapping garbage.
pub(crate) fn open_native(src: &Path, dir: &Path, pid: u32, cap: usize, op: Option<&LongOpHandle>) -> Result<NativeOpen, String> {
    // Identity before and after the copy (the same rule as `stage_emod_at`): the session must
    // describe the file we name.
    let md = fs::metadata(src).map_err(|e| format!("Failed to read file: {e}"))?;
    let identity = FileIdentity::of(src, &md);
    let emod_len = md.len();
    fs::create_dir_all(dir).map_err(|e| format!("Failed to create the session folder: {e}"))?;
    let dst = dir.join(session_name(pid));
    let kind = match op {
        Some(op) => stage_copy_progress_kind(src, &dst, op),
        None => stage_copy_kind(src, &dst),
    }
    .map_err(|e| {
        let _ = fs::remove_file(&dst);
        if is_cancel_err(&e) {
            LONG_OP_CANCELLED.to_string()
        } else {
            format!("Failed to copy the world: {e}. Opening a world makes a private working copy; check the free space in VuencEdit's app data folder.")
        }
    })?;
    // From here the guard owns the file: every `?` below deletes it.
    let guard = SessionFileGuard::new(dst.clone());
    if identity.check() != BaseStatus::Ok {
        return Err("The .emod file changed while it was being opened (is Emod saving it?). Try again.".into());
    }
    // A read-only original (a world on a read-only share) copies read-only; the session is ours.
    let mut perm = fs::metadata(&dst).map_err(|e| format!("Failed to read the working copy: {e}"))?.permissions();
    if perm.readonly() {
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        let _ = fs::set_permissions(&dst, perm);
    }
    let mut built = build_native_world(guard, cap, |_| {})?;
    let generator = built.world.bytes.as_arena().is_some_and(|a| a.source().index().has_record(RecordType::Generator));
    let store = built.world.native.as_mut().and_then(NativeSession::store_mut).expect("build_native_world sets the session store");
    let session = crate::emod::EmodSession::for_native(src, identity.clone(), store, generator, built.damage.clone(), built.torn);
    Ok(NativeOpen { world: built.world, session: Some(session), identity, notice: copy_notice(kind, emod_len), damage: built.damage, torn: built.torn })
}

/// Deletes the session file on drop until [`build_native_world`] hands it to a `NativeSession`,
/// unless it was made with [`SessionFileGuard::keep`] (recovery: the file is the autosave, so a
/// failed reopen must leave it for the next try).
pub(crate) struct SessionFileGuard {
    path: Option<PathBuf>,
    delete: bool,
}

impl SessionFileGuard {
    pub(crate) fn new(path: PathBuf) -> SessionFileGuard {
        SessionFileGuard { path: Some(path), delete: true }
    }

    pub(crate) fn keep(path: PathBuf) -> SessionFileGuard {
        SessionFileGuard { path: Some(path), delete: false }
    }
}

impl Drop for SessionFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take().filter(|_| self.delete) {
            let _ = fs::remove_file(p);
        }
    }
}

pub(crate) struct BuiltNative {
    pub(crate) world: LoadedWorld,
    pub(crate) damage: Vec<String>,
    pub(crate) torn: bool,
}

/// The second half of [`open_native`], shared with the test suite's arena leg: the session file
/// (ours, at `guard`'s path) → writable `Store`, torn tail cut, committed prefix mapped read-only,
/// arena + parse. `fix_layout` may adjust the eager regions before the arena is built (tests only:
/// their throwaway `.emod` keys columns away from `(0, 0)`).
pub(crate) fn build_native_world(
    mut guard: SessionFileGuard,
    cap: usize,
    fix_layout: impl FnOnce(&mut ArenaLayout),
) -> Result<BuiltNative, String> {
    let dst = guard.path.clone().expect("build_native_world: the guard names the session file");
    let mut store = Store::open_rw(&dst).map_err(open_error)?;
    let (torn, truncate_at, mut damage) = (store.torn(), store.truncation_point(), store.damage().to_vec());
    // Cut a torn or uncommitted tail off the **copy** before mapping anything: Windows refuses to
    // shrink a mapped file, and the first spill's `Store::commit` would try exactly that. The store
    // is reopened over the cut file, so its idea of the size is the file's.
    let file = fs::OpenOptions::new().read(true).write(true).open(&dst).map_err(|e| format!("Failed to open the working copy: {e}"))?;
    let len = file.metadata().map_err(|e| format!("Failed to read the working copy: {e}"))?.len();
    if len > truncate_at {
        drop(store);
        file.set_len(truncate_at).map_err(|e| format!("Failed to trim the working copy: {e}"))?;
        store = Store::open_rw(&dst).map_err(open_error)?;
    }
    let index = store.column_index();
    let map = map_session(&file, truncate_at)?;
    drop(file);

    let source = Arc::new(ArenaSource::new(map, index));
    let eager = emod::own_eager(source.index(), source.file(), &mut Codecs::new()).map_err(|e| match e {
        emod::Error::Damaged(why) => format!("This .emod file is too damaged to open ({why})."),
        e => format!("This .emod file can't be opened: {e}"),
    })?;
    for n in &eager.notes {
        source.note_damage(n.clone());
    }
    damage.extend(eager.notes.iter().cloned());
    let stride = source.index().column_len();
    let mut layout = ArenaLayout { header: eager.header, slots: eager.slots.iter().map(|&(x, z, _)| (x, z)).collect(), tail: eager.tail };
    fix_layout(&mut layout);
    let arena = ColumnArena::new(layout, source, cap)?;
    let mut world = parse_world_bytes(WorldBytes::Arena(Box::new(arena)))?;
    if world.chunk_size != stride {
        return Err(format!(
            "This .emod file's chunks are {} bytes, but its header describes {}-byte chunks, so it can't be read natively.",
            stride, world.chunk_size
        ));
    }
    guard.path = None;
    world.native = Some(NativeSession::new(dst, store));
    Ok(BuiltNative { world, damage, torn })
}

/// Maps the session file's committed prefix `[0, len)` read-only.
fn map_session(file: &fs::File, len: u64) -> Result<Mmap, String> {
    let map_len = usize::try_from(len).map_err(|_| "This .emod file is too large to map on this system.".to_string())?;
    // SAFETY: the session file is private to this process (named for our pid in our own app-data
    // folder, never handed to another program), and nothing rewrites the mapped prefix: the only
    // writer is our own `Store`, which appends past it (a spill, 37.N3) and only ever truncates a
    // torn tail, which `build_native_world` cut before the first map. The mapping covers only
    // committed bytes.
    unsafe { MmapOptions::new().len(map_len).map(file) }.map_err(|e| format!("Failed to map the working copy: {e}"))
}

// ── spill and the safe points (37.N3) ────────────────────────────────────────────────────────

/// What one spill wrote.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SpillOutcome {
    /// Pinned columns appended (and unpinned).
    pub(crate) columns: usize,
    /// `WORLD_HEADER` / `CREATURES` / `SIGN_TRAILER` appended because they differed from the
    /// session file's newest record.
    pub(crate) header: bool,
    pub(crate) creatures: bool,
    pub(crate) trailer: bool,
    /// Bytes the batch added to the session file.
    pub(crate) appended: u64,
    /// Phase timings (µs): encode, append + fsync, remap + reindex.
    pub(crate) encode_us: u64,
    pub(crate) commit_us: u64,
    pub(crate) remap_us: u64,
}

impl SpillOutcome {
    #[cfg(test)]
    pub(crate) fn total_us(&self) -> u64 {
        self.encode_us + self.commit_us + self.remap_us
    }
}

/// The singleton records a spill compares against: what the session file holds now (decoded from
/// the arena's current source, no syscalls). `None` = unreadable (then it's always rewritten).
fn session_record(src: &ArenaSource, t: RecordType, codecs: &mut Codecs) -> Option<Vec<u8>> {
    match src.index().read_record(src.file(), t, codecs) {
        (ReadStatus::Ok | ReadStatus::Fallback, v) => Some(v),
        (ReadStatus::Absent, _) => Some(Vec::new()),
        (ReadStatus::AirDamaged, _) => None,
    }
}

/// **Spill** (save plan §2.2, v1: everything under `&mut`): encode every pinned slot, append them
/// as **one batch** to the session file, plus `WORLD_HEADER` / `CREATURES` / `SIGN_TRAILER` when
/// they differ from the file's newest record (compared after undoing the export's header fix-ups,
/// exactly as ⌘S's `emod::save_in_place` does), `COMMIT` (+ fsync), remap the new committed prefix,
/// rebuild the index, and unpin the spilled slots (`ColumnArena::adopt_spill`).
///
/// `Ok(None)`: not a native session with a store, or nothing to write. On `Err` nothing changed:
/// the store is back at its last commit and every slot is still pinned (so still correct).
///
/// Sound in the middle of an edit (`EditView` calls it through [`mid_edit`]): the batch may hold a
/// half-finished edit, but those slots' bytes are exactly what was encoded, and a rollback just
/// writes (and so re-pins) them again. Never touches `DirtyState`: spilled ≠ saved.
pub(crate) fn spill(world: &mut LoadedWorld) -> Result<Option<SpillOutcome>, String> {
    if !world.native.as_ref().is_some_and(|n| n.store.is_some()) {
        return Ok(None);
    }
    let Some(arena) = world.bytes.as_arena() else { return Ok(None) };
    let t0 = Instant::now();
    let bands = world.num_bands;
    let stride = arena.stride();
    let src = arena.source().clone();
    let pinned: Vec<usize> = arena.pinned_slots().iter().map(|&i| i as usize).collect();
    let cols: Vec<(i32, i32, Cow<'_, [u8]>)> = pinned
        .iter()
        .map(|&i| {
            let (x, z) = arena.slot_key(i);
            (x, z, Cow::Borrowed(arena.slot_bytes(i)))
        })
        .collect();
    let encoded = crate::emod::encode_columns(&cols, bands)?;
    drop(cols);

    // The singletons, each only when it differs from the session file's.
    let mut codecs = Codecs::new();
    let orig_header = session_record(&src, RecordType::WorldHeader, &mut codecs).filter(|h| h.len() == emod::EDEN_HEADER_LEN);
    let has_generator = src.index().has_record(RecordType::Generator);
    let mut header = world.bytes[..emod::EDEN_HEADER_LEN].to_vec();
    if let Some(o) = &orig_header {
        // Undo the export's fix-ups (`directory_offset`, the GENERATOR mirror in `reserved[]`).
        header[32..40].copy_from_slice(&o[32..40]);
        if has_generator {
            header[emod::export::GEN_MIRROR_OFF..].copy_from_slice(&o[emod::export::GEN_MIRROR_OFF..]);
        }
    }
    let header = (orig_header.as_ref() != Some(&header)).then_some(header);
    // The export put the creature block right after the last slot (spec § Export); its length is
    // the record's, which no editor path changes.
    let creatures = session_record(&src, RecordType::Creatures, &mut codecs).and_then(|orig| {
        let at = emod::EDEN_HEADER_LEN + world.chunk_map.len() * stride;
        let now = world.bytes.get(at..at + orig.len())?;
        (now != &orig[..]).then(|| now.to_vec())
    });
    let trailer = {
        let now = world.file_tail();
        let orig = session_record(&src, RecordType::SignTrailer, &mut codecs);
        let fits = now.len().is_multiple_of(emod::EDEN_DIR_ROW) && now.len() <= emod::TRAILER_MAX;
        (orig.as_deref() != Some(&now[..]) && fits).then(|| now.into_owned())
    };
    if encoded.is_empty() && header.is_none() && creatures.is_none() && trailer.is_none() {
        return Ok(None);
    }
    let encode_us = t0.elapsed().as_micros() as u64;

    // One batch + COMMIT (+ fsync), then the remap and the new index.
    let t1 = Instant::now();
    let native = world.native.as_mut().expect("checked above");
    let path = native.path.clone();
    let store = native.store_mut().expect("checked above");
    let before = store.file_size();
    let estimate: u64 = encoded.iter().map(|(_, _, e)| e.payload.len() as u64 + 40).sum::<u64>() + 64 * 1024;
    crate::ensure_room_for(&path, estimate).map_err(|e| e.to_string())?;
    let put = |r: Result<(), emod::Error>| r.map_err(|e| format!("Failed to write VuencEdit's working copy: {e}"));
    store.begin_batch();
    let batch = (|| -> Result<(), String> {
        if let Some(h) = &header {
            put(store.put_record(RecordType::WorldHeader, h))?;
        }
        if let Some(c) = &creatures {
            put(store.put_record(RecordType::Creatures, c))?;
        }
        if let Some(t) = &trailer {
            put(store.put_record(RecordType::SignTrailer, t))?;
        }
        for (x, z, e) in &encoded {
            put(store.put_encoded_column(*x, *z, e))?;
        }
        #[cfg(test)]
        store.set_test_crash(SPILL_CRASH.with(|c| c.take()));
        put(store.commit())
    })();
    if let Err(e) = batch {
        store.abort_batch();
        return Err(e);
    }
    let commit_us = t1.elapsed().as_micros() as u64;

    let t2 = Instant::now();
    let committed = store.truncation_point();
    let appended = store.file_size() - before;
    let index = store.column_index();
    let file = fs::File::open(&path).map_err(|e| format!("Failed to reopen VuencEdit's working copy: {e}"))?;
    let map = map_session(&file, committed)?;
    let next = Arc::new(src.successor(map, index));
    let spilled: Vec<(usize, u16)> = pinned.iter().zip(&encoded).map(|(&i, (_, _, e))| (i, e.mask)).collect();
    world.bytes.as_arena_mut().expect("checked above").adopt_spill(next, &spilled);
    let out = SpillOutcome {
        columns: spilled.len(),
        header: header.is_some(),
        creatures: creatures.is_some(),
        trailer: trailer.is_some(),
        appended,
        encode_us,
        commit_us,
        remap_us: t2.elapsed().as_micros() as u64,
    };
    #[cfg(test)]
    SPILL_LOG.with(|l| l.borrow_mut().push(out));
    crate::timing_log!(
        "[ARENA] spill  columns={}  header={}  creatures={}  trailer={}  appended={} KB  encode={}µs  commit={}µs  remap={}µs",
        out.columns, out.header, out.creatures, out.trailer, out.appended >> 10, out.encode_us, out.commit_us, out.remap_us
    );
    Ok(Some(out))
}

// ── session-file compaction (37.N4d, save plan §2.3) ─────────────────────────────────────────

/// The session file is compacted only when its dead bytes pass this and half the file (Emod's
/// `should_compact` shape, with a 64 MiB floor instead of its 4 MiB), so a small world doesn't rewrite itself every tick.
pub(crate) const COMPACT_MIN_DEAD: u64 = 64 << 20;

/// What [`plan_compaction`] decided: compact the session file `src` as of `len` / `commit` into
/// `dest` (a fresh session-file name in the same directory).
pub(crate) struct CompactPlan {
    src: PathBuf,
    len: u64,
    commit: emod::CommitRef,
    dest: PathBuf,
}

/// Step 1 (write guard held, between commands): is the session file due? `dead > max(half the
/// file, min_dead)`, never while the store or the arena's damage log reports damage.
pub(crate) fn plan_compaction(world: &mut LoadedWorld, min_dead: u64) -> Option<CompactPlan> {
    let arena_damaged = world.bytes.as_arena().is_none_or(|a| !a.damage().is_empty());
    let native = world.native.as_mut()?;
    let (len, commit) = native.committed()?;
    let src = native.path.clone();
    let store = native.store_mut()?;
    if arena_damaged || store.damaged() || store.dead_bytes() <= (len / 2).max(min_dead) {
        return None;
    }
    let dir = src.parent()?;
    Some(CompactPlan { dest: dir.join(session_name(std::process::id())), src, len, commit })
}

/// Step 2 (**no lock held**): `compact_to` from a read-only store opened at the planned commit,
/// into `<dest>.compact`, then rename to `dest` (nothing maps either file yet). On any error
/// nothing is left behind.
pub(crate) fn build_compaction(plan: &CompactPlan) -> Result<(), String> {
    let mut tmp = plan.dest.as_os_str().to_owned();
    tmp.push(".compact");
    let tmp = PathBuf::from(tmp);
    let _ = fs::remove_file(&tmp);
    let opts = emod::OpenOptions { len_limit: Some(plan.len), ..emod::OpenOptions::default() };
    let r = (|| -> Result<(), String> {
        let mut ro = Store::open_with(&plan.src, opts).map_err(|e| e.to_string())?;
        if ro.last_commit() != Some(plan.commit) {
            return Err("the session file moved".into());
        }
        let need = plan.len.saturating_sub(ro.dead_bytes()) + (1 << 20);
        crate::ensure_room_for(&plan.dest, need).map_err(|e| e.to_string())?;
        ro.compact_to(&tmp).map_err(|e| e.to_string())?;
        drop(ro);
        fs::rename(&tmp, &plan.dest).map_err(|e| e.to_string())
    })();
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
        let _ = fs::remove_file(&plan.dest);
    }
    r
}

/// Deletes a built compaction that won't be swapped in (the world closed meanwhile).
pub(crate) fn discard_compaction(plan: &CompactPlan) {
    let _ = fs::remove_file(&plan.dest);
}

/// Step 3 (write guard held): if the session file still ends at the planned commit, switch to the
/// compacted file: reopen it writable, map it, rebuild the index and hand it to the arena. Returns
/// the old file's path for the caller to meta-switch and delete. `Ok(None)`: a spill appended
/// meanwhile (or the swap failed); the new file is deleted and the next tick tries again.
pub(crate) fn swap_compaction(world: &mut LoadedWorld, plan: &CompactPlan) -> Result<Option<PathBuf>, String> {
    let discard = || {
        let _ = fs::remove_file(&plan.dest);
    };
    let Some(native) = world.native.as_mut() else {
        discard();
        return Ok(None);
    };
    if native.path != plan.src || native.committed() != Some((plan.len, plan.commit)) || world.bytes.as_arena().is_none() {
        discard();
        return Ok(None);
    }
    let built = (|| -> Result<(Store, Mmap), String> {
        let store = Store::open_rw(&plan.dest).map_err(open_error)?;
        let len = store.truncation_point();
        if store.damaged() || store.last_commit().is_none() || fs::metadata(&plan.dest).map_err(|e| e.to_string())?.len() != len {
            return Err("the compacted session file doesn't read back clean".into());
        }
        let file = fs::File::open(&plan.dest).map_err(|e| e.to_string())?;
        let map = map_session(&file, len)?;
        Ok((store, map))
    })();
    let (store, map) = match built {
        Ok(v) => v,
        Err(e) => {
            discard();
            return Err(e);
        }
    };
    let index = store.column_index();
    let arena = world.bytes.as_arena_mut().expect("checked above");
    let next = Arc::new(arena.source().successor(map, index));
    arena.adopt_compaction(next);
    let native = world.native.as_mut().expect("checked above");
    let old = std::mem::replace(&mut native.path, plan.dest.clone());
    native.store = Some(Mutex::new(store)); // the old store closes here
    crate::timing_log!("[ARENA] session file compacted  {:?} -> {:?}", old, native.path);
    Ok(Some(old))
}

#[cfg(test)]
thread_local! {
    /// Every spill this thread ran, oldest first (tests and the azaz stall measurement).
    pub(crate) static SPILL_LOG: std::cell::RefCell<Vec<SpillOutcome>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Crash injection for the next spill's commit (`Store::set_test_crash`): `(bytes, zero_fill)`.
    /// One-shot. The session store is unusable afterwards, as after a real kill.
    pub(crate) static SPILL_CRASH: std::cell::Cell<Option<(usize, bool)>> = const { std::cell::Cell::new(None) };
}

/// Spill unless the last one failed and pinned bytes haven't grown by another half cap since.
fn spill_with_backoff(world: &mut LoadedWorld) {
    let (pinned, cap) = match world.bytes.as_arena() {
        Some(a) => (a.pinned_bytes(), a.cap()),
        None => return,
    };
    let Some(native) = world.native.as_ref() else { return };
    if native.spill_failed_at.is_some_and(|at| pinned < at.saturating_add((cap / 2).max(1 << 20))) {
        return;
    }
    let r = spill(world);
    let native = world.native.as_mut().expect("checked above");
    match r {
        Ok(_) => native.spill_failed_at = None,
        Err(e) => {
            crate::timing_log!("[ARENA] spill failed ({e}); {pinned} B stay pinned");
            native.spill_failed_at = Some(pinned);
        }
    }
}

/// The low-water mark eviction trims down to (memory plan §4.1: three quarters of the cap).
pub(crate) fn low_water(cap: usize) -> usize {
    cap / 4 * 3
}

/// Evict clean slots down to the low-water mark (or to the pinned bytes, if those alone are above
/// it) when resident is over `limit` **and** at least `min_clean` bytes (≥ 1) are clean, so a
/// check that can't free anything doesn't sweep the CLOCK for nothing. Cap 0 evicts every
/// unpinned slot. Returns how many slots went.
fn evict_if_over(world: &mut LoadedWorld, limit: usize, min_clean: usize) -> usize {
    let Some(a) = world.bytes.as_arena_mut() else { return 0 };
    let (resident, pinned) = (a.resident(), a.pinned_bytes());
    let clean = resident.saturating_sub(pinned);
    if resident <= limit || clean == 0 || clean < min_clean {
        return 0;
    }
    if a.cap() == 0 {
        a.evict_all()
    } else {
        a.evict_to(low_water(a.cap()).max(pinned))
    }
}

/// The hard limit (memory plan §4.1): 1.5 × the cap. Safe point 4 (inside an edit) and the trimmer's
/// blocking branch act above it; the cap is where the cheap safe points start.
pub(crate) fn hard_limit(cap: usize) -> usize {
    cap.saturating_add(cap / 2)
}

/// **Safe point 1** (native plan §3.5, memory plan §4.2): the end of every edit, undo, redo and
/// sculpt commit, with the write guard held and the patch already rendered. Spill when pinned
/// bytes pass half the cap, then evict (CLOCK) to the low-water mark when resident passes the cap.
/// A no-op on a mapped world. At cap 0 (the test leg) every pinned slot is spilled and every
/// unpinned one evicted, every time: the strongest check of invariant E.
pub(crate) fn safe_point(world: &mut LoadedWorld) {
    let Some(a) = world.bytes.as_arena() else { return };
    let (pinned, cap) = (a.pinned_bytes(), a.cap());
    if pinned > 0 && pinned > cap / 2 {
        spill_with_backoff(world);
    }
    evict_if_over(world, cap, 1);
}

/// The smallest batch [`mid_edit`] spills, and the least clean memory it evicts: a floor so a tiny
/// cap (the cap-0 test leg) doesn't append a batch, or sweep the CLOCK, for every band an edit
/// writes.
pub(crate) const MID_EDIT_MIN: usize = 1 << 20;

/// **Inside one edit** (`EditView`, at every band it captures; native plan §3.5 "one huge edit",
/// memory plan §4.2 #4): spill once pinned bytes pass the cap (and [`MID_EDIT_MIN`]), and evict
/// clean slots once resident passes the hard limit (1.5 × cap). So a ⌘A fill over more columns than
/// the cap holds stays within the hard limit plus one [`MID_EDIT_MIN`] batch and a column. The edit's own
/// pinned slots are never evicted; a spilled one is clean and may be, and its undo pre-image is in
/// the capture, not here. Two loads when nothing is due, so it is cheap next to the band copy
/// that triggers it.
pub(crate) fn mid_edit(world: &mut LoadedWorld) {
    let Some(a) = world.bytes.as_arena() else { return };
    let (pinned, cap) = (a.pinned_bytes(), a.cap());
    if pinned > cap.max(MID_EDIT_MIN) {
        spill_with_backoff(world);
    }
    evict_if_over(world, hard_limit(cap), MID_EDIT_MIN);
}

/// **Safe point 4, read side** (`EditView::checkpoint`, 37.N5b): a bulk loop that only reads has no
/// pinned bytes to spill, so this just evicts clean slots once resident passes the hard limit.
pub(crate) fn mid_edit_read(world: &mut LoadedWorld) {
    let Some(a) = world.bytes.as_arena() else { return };
    let limit = hard_limit(a.cap());
    evict_if_over(world, limit, MID_EDIT_MIN);
}

// ── safe points 2, 3 and 3b: the trimmer (37.N5b, memory plan §4.2) ─────────────────────────

/// What a read command's [`arena_trim`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trim {
    /// Not a native session, or resident is within the cap.
    NotNeeded,
    /// Evicted this many slots.
    Evicted(usize),
    /// Over the cap but a lock was busy: skipped, and the trimmer thread was signalled.
    Skipped,
}

/// Process-wide readout counters (37.N5c). They can't live on the arena: a skipped trim is
/// exactly the case where its lock was busy.
pub(crate) static TRIMS_SKIPPED: AtomicU64 = AtomicU64::new(0);
pub(crate) static TRIMS_BLOCKING: AtomicU64 = AtomicU64::new(0);
static PREFILL_MS: AtomicU64 = AtomicU64::new(0);
static PREFILL_DONE: AtomicBool = AtomicBool::new(false);

/// `MemStats.arena` (memory plan §5.1); `None` on mapped sessions. Fields the plan listed but this
/// doesn't carry: `transient_bytes` (per-thread scratch, no cheap total), `spill_ms`/`spill_bytes`
/// peaks (the `[ARENA] spill` log has them), `index_bytes`, `session_file_dead`.
#[derive(Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ArenaReadout {
    pub(crate) resident: u64,
    pub(crate) resident_peak: u64,
    pub(crate) pinned: u64,
    pub(crate) cap: u64,
    pub(crate) hard_limit: u64,
    pub(crate) slots_ready: u64,
    pub(crate) slots_pinned: u64,
    pub(crate) slots_total: u64,
    pub(crate) decodes: u64,
    pub(crate) redecodes: u64,
    pub(crate) transient_decodes: u64,
    pub(crate) evictions: u64,
    pub(crate) trims_skipped: u64,
    pub(crate) trims_blocking: u64,
    pub(crate) spills: u64,
    pub(crate) commit_charge: u64,
    pub(crate) session_file_bytes: u64,
    pub(crate) prefill_done: bool,
    pub(crate) prefill_ms: u64,
}

pub(crate) fn arena_readout(w: &LoadedWorld) -> Option<ArenaReadout> {
    let a = w.bytes.as_arena()?;
    let s = a.stats();
    let session_file_bytes = w.native.as_ref().and_then(|n| fs::metadata(n.path()).ok()).map_or(0, |m| m.len());
    Some(ArenaReadout {
        resident: s.resident as u64,
        resident_peak: s.resident_peak as u64,
        pinned: s.pinned as u64,
        cap: s.cap as u64,
        hard_limit: hard_limit(s.cap) as u64,
        slots_ready: s.ready_slots as u64,
        slots_pinned: s.slots_pinned as u64,
        slots_total: s.slots_total as u64,
        decodes: s.decodes,
        redecodes: s.redecodes,
        transient_decodes: s.transient_decodes,
        evictions: s.evictions,
        trims_skipped: TRIMS_SKIPPED.load(Ordering::Relaxed),
        trims_blocking: TRIMS_BLOCKING.load(Ordering::Relaxed),
        spills: s.spills,
        commit_charge: s.commit_charge as u64,
        session_file_bytes,
        prefill_done: PREFILL_DONE.load(Ordering::Relaxed),
        prefill_ms: PREFILL_MS.load(Ordering::Relaxed),
    })
}

/// The trimmer's wake-up: set by a skipped [`arena_trim`], waited on by [`run_trimmer`].
static TRIM_SIGNAL: (Mutex<bool>, std::sync::Condvar) = (Mutex::new(false), std::sync::Condvar::new());

/// Ask the trimmer thread to look at the arena now (a skipped `arena_trim`, or a test).
pub(crate) fn signal_trimmer() {
    *TRIM_SIGNAL.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
    TRIM_SIGNAL.1.notify_all();
}

fn arena_over_cap(ws: &crate::WorldState) -> bool {
    ws.world.as_ref().and_then(|w| w.bytes.as_arena()).is_some_and(|a| a.over_cap())
}

fn trim_locked(ws: &mut crate::WorldState) -> usize {
    ws.world.as_mut().map_or(0, |w| {
        let cap = w.bytes.as_arena().map_or(0, |a| a.cap());
        evict_if_over(w, cap, 1)
    })
}

fn traced_trim(ws: &mut crate::WorldState) -> usize {
    let before = ws.world.as_ref().and_then(|w| w.bytes.as_arena()).map_or(0, |a| a.resident());
    let n = trim_locked(ws);
    let after = ws.world.as_ref().and_then(|w| w.bytes.as_arena()).map_or(0, |a| a.resident());
    crate::timing_log!("[ARENA] arena_trim  resident {before} → {after}  evicted {n}");
    n
}

/// **Safe point 2.** Called by a read command that may have decoded (`fetch_tile`, chunk geometry,
/// previews, `copy_selection`) **after it dropped its read guard**. If the arena is over its cap it
/// takes the write guard with `try_write` and evicts to the low-water mark; if either lock is busy
/// it **never waits** — it signals the trimmer thread and returns, so a tile fetch can't stall behind
/// an edit and four overlapping fetches can't deadlock each other.
pub(crate) fn arena_trim(state: &AppState) -> Trim {
    use std::sync::TryLockError::{Poisoned, WouldBlock};
    let over = match state.try_read() {
        Ok(ws) => arena_over_cap(&ws),
        Err(Poisoned(p)) => arena_over_cap(&p.into_inner()),
        Err(WouldBlock) => {
            signal_trimmer();
            TRIMS_SKIPPED.fetch_add(1, Ordering::Relaxed);
            return Trim::Skipped;
        }
    };
    if !over {
        return Trim::NotNeeded;
    }
    match state.try_write() {
        Ok(mut ws) => Trim::Evicted(traced_trim(&mut ws)),
        Err(Poisoned(p)) => Trim::Evicted(traced_trim(&mut p.into_inner())),
        Err(WouldBlock) => {
            signal_trimmer();
            TRIMS_SKIPPED.fetch_add(1, Ordering::Relaxed);
            Trim::Skipped
        }
    }
}

/// Idle decay (safe point 3b): after [`IdleDecay::clear_after`] with no decode, clear the CLOCK
/// bits; after [`IdleDecay::evict_after`], evict every clean slot nothing touched since. An idle
/// session drifts down to its pinned bytes plus what was just looked at. Pinned bytes leave only by
/// a spill (the autosave tick's, or the cap's).
pub(crate) struct IdleDecay {
    pub(crate) clear_after: Duration,
    pub(crate) evict_after: Duration,
    last_decodes: u64,
    since: Instant,
    /// 0 = watching, 1 = bits cleared, 2 = evicted (nothing more until a decode).
    stage: u8,
}

impl IdleDecay {
    pub(crate) fn new(now: Instant) -> IdleDecay {
        IdleDecay { clear_after: Duration::from_secs(30), evict_after: Duration::from_secs(60), last_decodes: 0, since: now, stage: 0 }
    }
}

/// What one trimmer pass did (tests and the `[ARENA]` log).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TrimTick {
    /// The world is no longer this session: the thread should end.
    pub(crate) gone: bool,
    /// Slots evicted by the cap / hard-limit branch.
    pub(crate) evicted: usize,
    /// Took the write guard **blocking** (resident was above the hard limit).
    pub(crate) blocked: bool,
    /// Over the cap but the write guard was busy.
    pub(crate) skipped: bool,
    /// Slots idle decay evicted.
    pub(crate) decayed: usize,
}

/// One trimmer pass (safe point 3 + 3b), separated from the thread so tests drive it with a clock.
/// Above the cap it `try_write`s; **above the hard limit it blocks for the write guard**, because
/// with four overlapping tile fetches `try_write` can lose forever. It holds that guard only for the
/// eviction and no other lock, so it can't deadlock (rule L).
pub(crate) fn trim_tick(state: &AppState, session: &Arc<AtomicBool>, idle: &mut IdleDecay, now: Instant) -> TrimTick {
    use std::sync::TryLockError::{Poisoned, WouldBlock};
    let mut out = TrimTick::default();
    let live = |ws: &crate::WorldState| ws.world.as_ref().and_then(|w| w.native.as_ref()).is_some_and(|n| Arc::ptr_eq(&n.cancel, session));
    let (resident, cap, pinned, decodes) = {
        let ws = read_ws(state);
        let Some(a) = ws.world.as_ref().filter(|_| live(&ws)).and_then(|w| w.bytes.as_arena()) else {
            out.gone = true;
            return out;
        };
        let s = a.stats();
        (s.resident, s.cap, s.pinned, s.decodes)
    };
    if resident > hard_limit(cap) {
        let mut ws = crate::write_ws(state);
        if live(&ws) {
            out.evicted = trim_locked(&mut ws);
            out.blocked = true;
            TRIMS_BLOCKING.fetch_add(1, Ordering::Relaxed);
        }
    } else if resident > cap {
        let r = state.try_write();
        let mut ws = match r {
            Ok(g) => g,
            Err(Poisoned(p)) => p.into_inner(),
            Err(WouldBlock) => {
                TRIMS_SKIPPED.fetch_add(1, Ordering::Relaxed);
                out.skipped = true;
                return out;
            }
        };
        if live(&ws) {
            out.evicted = trim_locked(&mut ws);
        }
    }
    if out.evicted > 0 || out.blocked {
        crate::timing_log!("[ARENA] trimmer  resident {} → after {} evicted  blocking={}", resident, out.evicted, out.blocked);
    }

    // Idle decay: any decode restarts the clock.
    if decodes != idle.last_decodes {
        idle.last_decodes = decodes;
        idle.since = now;
        idle.stage = 0;
        return out;
    }
    let idle_for = now.saturating_duration_since(idle.since);
    let clean = resident.saturating_sub(pinned);
    if clean == 0 {
        return out;
    }
    if idle.stage == 0 && idle_for >= idle.clear_after {
        let ws = read_ws(state);
        if let Some(a) = ws.world.as_ref().filter(|_| live(&ws)).and_then(|w| w.bytes.as_arena()) {
            a.clear_referenced();
            idle.stage = 1;
        }
    }
    if idle.stage == 1 && idle_for >= idle.evict_after {
        match state.try_write() {
            Ok(mut ws) => out.decayed = decay_locked(&mut ws, session),
            Err(Poisoned(p)) => out.decayed = decay_locked(&mut p.into_inner(), session),
            Err(WouldBlock) => return out, // stay at stage 1; the next tick retries
        }
        idle.stage = 2;
        crate::timing_log!("[ARENA] idle decay evicted {} slots", out.decayed);
    }
    out
}

fn decay_locked(ws: &mut crate::WorldState, session: &Arc<AtomicBool>) -> usize {
    let live = ws.world.as_ref().and_then(|w| w.native.as_ref()).is_some_and(|n| Arc::ptr_eq(&n.cancel, session));
    if !live {
        return 0;
    }
    ws.world.as_mut().and_then(|w| w.bytes.as_arena_mut()).map_or(0, |a| a.evict_unreferenced())
}

/// How often the trimmer looks at the arena without a signal.
pub(crate) const TRIM_PERIOD: Duration = Duration::from_secs(5);

/// The trimmer thread's body: wait for a signal or [`TRIM_PERIOD`], run [`trim_tick`], end when the
/// session does (the world closed, replaced, or its cancel flag set).
pub(crate) fn run_trimmer(state: &AppState, session: &Arc<AtomicBool>, period: Duration) {
    let mut idle = IdleDecay::new(Instant::now());
    loop {
        {
            let (lock, cv) = &TRIM_SIGNAL;
            let g = lock.lock().unwrap_or_else(|p| p.into_inner());
            let (mut g, _) = cv.wait_timeout_while(g, period, |signalled| !*signalled).unwrap_or_else(|p| p.into_inner());
            *g = false;
        }
        if session.load(Ordering::Relaxed) {
            return;
        }
        if trim_tick(state, session, &mut idle, Instant::now()).gone {
            return;
        }
    }
}

/// Starts the trimmer for the loaded native world (called next to [`start_verify`]). Does nothing
/// for a mapped world. The `NativeSession`'s cancel flag ends it.
pub(crate) fn start_trimmer(app: &tauri::AppHandle, state: &AppState) {
    let session = {
        let ws = read_ws(state);
        let Some(w) = ws.world.as_ref() else { return };
        let (Some(n), Some(_)) = (w.native.as_ref(), w.bytes.as_arena()) else { return };
        n.cancel_flag()
    };
    let app = app.clone();
    let spawned = std::thread::Builder::new().name("emod-trimmer".into()).spawn(move || {
        let state = tauri::Manager::state::<AppState>(&app);
        run_trimmer(&state, &session, TRIM_PERIOD);
    });
    if let Err(e) = spawned {
        crate::timing_log!("[ARENA] trimmer not started: {e}");
    }
}

// ── recovery (37.N4b) ────────────────────────────────────────────────────────────────────────

/// Recovery's open (save plan §4.3 steps 1–2): checks that the session file's first `len` bytes end
/// exactly at `commit` (what the meta recorded at its tick), **truncates the file to `len`** (it's
/// ours; idempotent, so a crash during recovery just recovers again) and opens it as a native
/// world, exactly as an open does but with no copy step. Anything that doesn't check out is
/// refused with the files kept; a failed open never deletes the file ([`SessionFileGuard::keep`]).
///
/// Batches past `len` are a later spill that no meta covers: a mid-edit spill, a cap spill after
/// the tick, or a tick killed before its meta. Cutting them is what keeps a half-finished edit out
/// of recovery (§4.2).
pub(crate) fn reopen_session_file(file: &Path, len: u64, commit: emod::CommitRef, cap: usize) -> Result<BuiltNative, String> {
    let damaged = |why: &str| format!("This autosave is damaged ({why}), so it can't be recovered. It has been kept.");
    let at = Store::open_with(file, emod::OpenOptions { len_limit: Some(len), ..emod::OpenOptions::default() })
        .map_err(|e| damaged(&format!("its working copy can't be read: {e}")))?;
    if at.last_commit() != Some(commit) || at.truncation_point() != len {
        return Err(damaged("its working copy doesn't end at the autosaved state"));
    }
    drop(at);
    let f = fs::OpenOptions::new().write(true).open(file).map_err(|e| damaged(&format!("its working copy can't be opened: {e}")))?;
    let on_disk = f.metadata().map_err(|e| damaged(&e.to_string()))?.len();
    if on_disk > len {
        f.set_len(len).map_err(|e| format!("Failed to trim VuencEdit's working copy for recovery: {e}. The autosave has been kept."))?;
        let _ = f.sync_all();
    }
    drop(f);
    #[cfg(test)]
    if RECOVERY_CRASH.with(|c| c.take()) {
        return Err("test crash after the truncate".into());
    }
    build_native_world(SessionFileGuard::keep(file.to_path_buf()), cap, |_| {})
}

/// What a Save a Copy exports from (save plan §6.1): the session file's committed prefix after a
/// spill-all, plus the exact sizes the `.eden` will have.
pub(crate) struct CopySource {
    pub(crate) file: PathBuf,
    /// The commit's truncation point: the export reads the file as if it ended here, so edits
    /// (and autosave ticks) appending after it never leak in.
    pub(crate) len: u64,
    pub(crate) total_len: u64,
    pub(crate) occupied_len: u64,
}

/// Spill everything under the write guard (as ⌘S's step 2 does) and name the committed state to
/// export. The guard is released before the (slow) store open and preflight.
pub(crate) fn prepare_copy(state: &AppState) -> Result<CopySource, String> {
    let (file, len) = {
        let mut ws = crate::write_ws(state);
        let world = ws.world.as_mut().ok_or("No world loaded")?;
        if world.native.is_none() {
            return Err("Save a Copy as .eden is for Eden CE (.emod) worlds. Use Save As.".into());
        }
        spill(world)?;
        let n = world.native.as_mut().ok_or("No world loaded")?;
        let (len, _) = n.committed().ok_or("This world's working copy has no committed state yet.")?;
        (n.path().to_path_buf(), len)
    };
    let mut store = Store::open_with(&file, emod::OpenOptions { len_limit: Some(len), ..emod::OpenOptions::default() })
        .map_err(|e| format!("Failed to read VuencEdit's working copy: {e}"))?;
    let pre = emod::preflight_own(&mut store).map_err(|e| format!("This world can't be exported: {e}"))?;
    Ok(CopySource { file, len, total_len: pre.total_len, occupied_len: pre.occupied_len })
}

/// Export `src` to `out` as an own-format `.eden` (sparse), reporting per-column progress and
/// honouring Cancel. A whole-world pass that decodes into the exporter's buffer, **never the
/// arena** (P1 §3.5). On any error `out` does not exist.
pub(crate) fn export_copy(src: &CopySource, out: &Path, op: Option<&LongOpHandle>) -> Result<(), String> {
    let mut store = Store::open_with(&src.file, emod::OpenOptions { len_limit: Some(src.len), ..emod::OpenOptions::default() })
        .map_err(|e| format!("Failed to read VuencEdit's working copy: {e}"))?;
    let needed = if cfg!(windows) { src.total_len } else { src.occupied_len };
    crate::ensure_room_for(out, needed).map_err(|e| format!("Failed to write the copy: {e}"))?;
    let mut cancelled = false;
    let mut tick = |done: u64, total: u64| -> bool {
        // Progress is in columns scaled to bytes of the nominal size, so the bar matches the total.
        let Some(op) = op else { return true };
        let bytes = if total == 0 { 0 } else { (src.total_len as f64 * (done as f64 / total as f64)) as u64 };
        if op.step(bytes, "Writing copy").is_err() {
            cancelled = true;
            return false;
        }
        true
    };
    let r = emod::export_own_with(&mut store, out, emod::ExportOptions { sparse: true, fsync: true }, &mut tick);
    match r {
        Ok(_) => Ok(()),
        Err(_) if cancelled => Err(LONG_OP_CANCELLED.to_string()),
        Err(emod::Error::Damaged(why)) => Err(format!("This world is too damaged to export ({why}).")),
        Err(e) => Err(format!("Failed to write the copy: {e}")),
    }
}

/// Save As `.emod` from a native session (37.N4e, save plan §6.2): spill-all under the write
/// guard, then `compact_to(<dest>.savetmp)` from the session file's committed prefix with **no
/// lock held** (edits go on), fsync, `publish`. The new file then becomes the session's user file
/// (a fresh [`crate::emod::EmodSession`] on it), so ⌘S appends there from now on. Works for a
/// pathless session too (a recovered copy, §4.3), which is how it gets a home. Returns the dirty
/// `seq` the file holds: the caller re-bases autosave onto it. The user's old `.emod` is never touched.
pub(crate) fn save_as_emod(state: &AppState, dest: &Path, op: Option<&LongOpHandle>) -> Result<u64, String> {
    let step = |done: u64, phase: &str| op.map_or(Ok(()), |o| o.step(done, phase));
    step(0, "Preparing")?;
    let (file, len, commit, seq, generator) = {
        let mut ws = crate::write_ws(state);
        let seq = ws.dirty.seq;
        let world = ws.world.as_mut().ok_or("No world loaded")?;
        if world.native.is_none() {
            return Err("Save As .emod is for Eden CE worlds opened with the native reader.".into());
        }
        spill(world).map_err(|e| format!("Failed to save: VuencEdit couldn't update its working copy of the world ({e}). Nothing was written."))?;
        let arena = world.bytes.as_arena().ok_or("This world's native session has no column arena.")?;
        if !arena.pinned_slots().is_empty() {
            return Err("Failed to save: edits are still waiting to be written to VuencEdit's working copy. Nothing was written.".into());
        }
        if !arena.damage().is_empty() {
            return Err("This world has damaged columns, so it can't be saved as a clean .emod. Use \"Save a Copy as .eden…\" instead.".into());
        }
        let generator = arena.source().index().has_record(RecordType::Generator);
        let n = world.native.as_mut().ok_or("No world loaded")?;
        let (len, commit) = n.committed().ok_or("This world's working copy has no committed state yet.")?;
        (n.path().to_path_buf(), len, commit, seq, generator)
    };
    if file == dest {
        return Err("Choose a different file: that's VuencEdit's working copy.".into());
    }
    let mut tmp = dest.as_os_str().to_owned();
    tmp.push(".savetmp");
    let tmp = PathBuf::from(tmp);
    let _ = fs::remove_file(&tmp);
    let built = (|| -> Result<(), String> {
        let opts = emod::OpenOptions { len_limit: Some(len), ..emod::OpenOptions::default() };
        let mut ro = Store::open_with(&file, opts).map_err(|e| format!("Failed to read VuencEdit's working copy: {e}"))?;
        if ro.last_commit() != Some(commit) {
            return Err("VuencEdit's working copy moved while saving. Try again.".into());
        }
        let need = len.saturating_sub(ro.dead_bytes()) + (1 << 20);
        crate::ensure_room_for(dest, need).map_err(|e| format!("Failed to save: {e}"))?;
        step(0, "Writing")?;
        ro.compact_to(&tmp).map_err(|e| format!("Failed to write the .emod file: {e}"))?;
        drop(ro);
        crate::publish(&tmp, dest, "finalize the .emod file")
    })();
    if let Err(e) = built {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    // Adopt: the new file is the user's `.emod` now. It must read back clean before we say so.
    let store = Store::open(dest).map_err(|e| format!("The .emod was written but won't read back ({e}); it was kept at its new name."))?;
    if store.damaged() || store.last_commit().is_none() {
        return Err("The .emod was written but doesn't read back clean; it was kept at its new name.".into());
    }
    let md = fs::metadata(dest).map_err(|e| format!("Failed to stat the saved .emod file: {e}"))?;
    let session = crate::emod::EmodSession::for_native(dest, FileIdentity::of(dest, &md), &store, generator, Vec::new(), false);
    drop(store);
    let mut ws = crate::write_ws(state);
    if ws.world.as_ref().is_none_or(|w| w.native.is_none()) {
        return Ok(seq); // closed meanwhile (the save lock normally prevents it): the file is written
    }
    ws.emod = Some(session);
    // What the file holds is the world as of `seq`; a later edit stays owed to it.
    if ws.dirty.seq == seq {
        ws.dirty.since_disk.clear();
        ws.dirty.header_disk = false;
        ws.dirty.trailer_disk = false;
    }
    Ok(seq)
}

#[cfg(test)]
thread_local! {
    /// C12: recovery "crashes" right after truncating the session file, before the reopen and swap.
    pub(crate) static RECOVERY_CRASH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// What a recovered session still owes the user's `.emod` (save plan §4.3): every column whose
/// newest record differs (mask, codec or stored payload bytes) and whether `WORLD_HEADER` /
/// `SIGN_TRAILER` differ. Exact for our own saves (they copy records verbatim); a column Eden CE
/// encoded differently is over-marked, which only costs a rewrite.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SessionDiff {
    /// `.emod` keys (the arena's slot keys), in the session file's ord order.
    pub(crate) columns: Vec<(i32, i32)>,
    pub(crate) header: bool,
    pub(crate) trailer: bool,
}

impl SessionDiff {
    pub(crate) fn is_empty(&self) -> bool {
        self.columns.is_empty() && !self.header && !self.trailer
    }
}

/// Positioned read of exactly `buf.len()` bytes (the user's file is read, never mapped).
fn read_at(f: &fs::File, off: u64, buf: &mut [u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        f.read_exact_at(buf, off)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut done = 0;
        while done < buf.len() {
            match f.seek_read(&mut buf[done..], off + done as u64)? {
                0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                n => done += n,
            }
        }
        Ok(())
    }
}

/// [`SessionDiff`] of the session file (`source`, as the recovered arena maps it) against the
/// user's `.emod` at `user` as it is **now**. Records are compared by their index entries first;
/// only same-shaped ones read the user's payload (one positioned read each, in file order). A
/// user record that can't be read counts as different. Decodes nothing but the two small singletons.
pub(crate) fn payload_diff(source: &ArenaSource, user: &Path) -> Result<SessionDiff, String> {
    let fail = |e: &dyn std::fmt::Display| format!("Failed to compare the autosave with {}: {e}", user.display());
    let mut store = Store::open(user).map_err(|e| fail(&e))?;
    let uidx = store.column_index();
    let (sidx, sfile) = (source.index(), source.file());
    let mut out = SessionDiff::default();
    let mut same_shape = Vec::new();
    for c in sidx.columns() {
        let Some(&sv) = sidx.versions(c.x, c.z).first() else { continue };
        match uidx.versions(c.x, c.z).first() {
            Some(uv) if (uv.plen, uv.mask, uv.codec) == (sv.plen, sv.mask, sv.codec) => same_shape.push((uv.off, c.x, c.z, sv)),
            _ => out.columns.push((c.x, c.z)),
        }
    }
    same_shape.sort_unstable_by_key(|&(off, ..)| off);
    let f = fs::File::open(user).map_err(|e| fail(&e))?;
    let mut buf = Vec::new();
    for (uoff, x, z, sv) in same_shape {
        let start = sv.off + emod::RECORD_HEADER_LEN;
        let theirs = usize::try_from(start).ok().and_then(|a| sfile.get(a..a + sv.plen as usize));
        buf.resize(sv.plen as usize, 0);
        let same = theirs.is_some() && read_at(&f, uoff + emod::RECORD_HEADER_LEN, &mut buf).is_ok() && theirs == Some(&buf[..]);
        if !same {
            out.columns.push((x, z));
        }
    }
    let ord = |k: &(i32, i32)| sidx.get(k.0, k.1).map_or(u32::MAX, |c| c.ord);
    out.columns.sort_unstable_by_key(ord);
    let mut codecs = Codecs::new();
    let mut differs = |t: RecordType| {
        let ours = session_record(source, t, &mut codecs);
        let theirs = match store.read_record(t) {
            Ok((ReadStatus::Ok | ReadStatus::Fallback, v)) => Some(v),
            Ok((ReadStatus::Absent, _)) => Some(Vec::new()),
            _ => None,
        };
        ours.is_none() || ours != theirs
    };
    out.header = differs(RecordType::WorldHeader);
    out.trailer = differs(RecordType::SignTrailer);
    Ok(out)
}

// ── the verify pass ──────────────────────────────────────────────────────────────────────────

/// Starts the verify pass on its own thread: waits `delay` (so the first tiles win the CPU),
/// then decodes every column off-lock on half the cores ([`ArenaSource::verify`]) and, unless
/// `cancel` was set meanwhile, hands the outcome and the full damage list to `done`.
pub(crate) fn spawn_verify(
    source: Arc<ArenaSource>,
    cancel: Arc<AtomicBool>,
    delay: Duration,
    done: impl FnOnce(VerifyOutcome, Vec<String>) + Send + 'static,
) {
    let spawned = std::thread::Builder::new().name("emod-verify".into()).spawn(move || {
        let step = Duration::from_millis(25);
        let mut waited = Duration::ZERO;
        while waited < delay {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(step);
            waited += step;
        }
        let threads = std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1));
        let t0 = std::time::Instant::now();
        let outcome = source.verify(&cancel, threads);
        crate::timing_log!(
            "[LOAD] emod verify  columns={}  damaged={}  cancelled={}  t={}ms",
            outcome.checked, outcome.damaged, outcome.cancelled, t0.elapsed().as_millis()
        );
        if !outcome.cancelled && !cancel.load(Ordering::Relaxed) {
            done(outcome, source.damage());
        }
    });
    if let Err(e) = spawned {
        crate::timing_log!("[LOAD] emod verify not started: {e}");
    }
}

/// What a prefill pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PrefillOutcome {
    /// Chunks looked at.
    pub(crate) chunks: usize,
    /// Chunks whose cells it filled (cold, incomplete columns only).
    pub(crate) filled: usize,
    /// Stopped early (the world closed, another one loaded, or `cancel` was set).
    pub(crate) cancelled: bool,
}

/// Chunks per read-guard batch (P3 §3.3): an edit waits at most one batch.
const PREFILL_BATCH: usize = 1024;

/// **37.N5a, P3 §3.3: the overview prefill.** Builds the raster if the first tile hasn't, then walks
/// every chunk in slot order in batches under a **read guard** (dropped between batches), and for each
/// column that is *not decoded* and whose raster cells aren't all there, decodes it once into the
/// transient scratch and fills all its cells ([`crate::overview::fill_chunk_cells`]). A decoded slot
/// is skipped: it is the arena path's to fill on demand, and a pinned one holds edits the snapshot
/// doesn't, so reading the snapshot instead would draw the pre-edit world. The cold check and the
/// fill happen under the same guard, so no edit can land between them. Damage found here is noted
/// like a first touch. `session` is the world's cancel flag: the pass ends when it is set, or when
/// the loaded world is no longer that session.
///
/// **Deviation from P3 §3.3:** it runs *after* [`ArenaSource::verify`] on the same thread rather than
/// merged into it (the verify pass takes no lock and has no world; this one needs both), so the open
/// decodes every column twice (about 0.2 s each on azaz, off the UI thread).
pub(crate) fn prefill_overview(state: &AppState, session: &Arc<AtomicBool>, threads: usize) -> PrefillOutcome {
    use rayon::prelude::*;
    let mut out = PrefillOutcome::default();
    let live = |ws: &crate::WorldState| {
        ws.world.as_ref().and_then(|w| w.native.as_ref()).is_some_and(|n| Arc::ptr_eq(&n.cancel, session))
    };
    let chunks: Vec<(i32, i32)> = {
        let ws = read_ws(state);
        let Some(w) = ws.world.as_ref().filter(|_| live(&ws)) else {
            out.cancelled = true;
            return out;
        };
        if w.ensure_overview(ws.overview_budget).is_none() {
            return out;
        }
        let mut v: Vec<(usize, (i32, i32))> = w.chunk_map.iter().map(|(&k, &a)| (a, k)).collect();
        v.sort_unstable();
        v.into_iter().map(|(_, k)| k).collect()
    };
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads.max(1)).thread_name(|i| format!("emod-prefill-{i}")).build().ok();
    for batch in chunks.chunks(PREFILL_BATCH) {
        if session.load(Ordering::Relaxed) {
            out.cancelled = true;
            return out;
        }
        let ws = read_ws(state);
        let Some(w) = ws.world.as_ref().filter(|_| live(&ws)) else {
            out.cancelled = true;
            return out;
        };
        let Some(r) = w.overview() else { return out };
        let filled = std::sync::atomic::AtomicUsize::new(0);
        let work = || {
            batch.par_iter().for_each(|&(cx, cy)| {
                if crate::column_view::is_cold(w, cx, cy) && !r.chunk_complete(cx, cy) && crate::overview::fill_chunk_cells(r, w, cx, cy) {
                    filled.fetch_add(1, Ordering::Relaxed);
                }
            })
        };
        match &pool {
            Some(p) => p.install(work),
            None => work(),
        }
        out.chunks += batch.len();
        out.filled += filled.load(Ordering::Relaxed);
    }
    out
}

/// The `emod-verify` event: columns the verify pass found unreadable (shown as air).
#[derive(Clone, serde::Serialize)]
struct VerifyEvent {
    checked: usize,
    damaged: usize,
    damage: Vec<String>,
}

/// Starts the verify pass for the loaded native world (called by the `load_world` command after the
/// swap). The world's `NativeSession` owns the cancel flag, so closing or replacing the world stops
/// the pass and suppresses its event. Emits `emod-verify` only when something is damaged.
pub(crate) fn start_verify(app: &tauri::AppHandle, state: &AppState) {
    use tauri::Emitter;
    let (source, cancel) = {
        let ws = read_ws(state);
        let Some(w) = ws.world.as_ref() else { return };
        let (Some(n), Some(a)) = (w.native.as_ref(), w.bytes.as_arena()) else { return };
        (a.source().clone(), n.cancel_flag())
    };
    let app = app.clone();
    let session = cancel.clone();
    spawn_verify(source, cancel, Duration::from_millis(250), move |outcome, damage| {
        let columns: Vec<String> = damage.into_iter().filter(|m| m.starts_with("COLUMN (")).collect();
        if !columns.is_empty() {
            let _ = app.emit("emod-verify", VerifyEvent { checked: outcome.checked, damaged: columns.len(), damage: columns });
        }
        // 37.N5a: then fill the fit view (the pass ends if the world is closed meanwhile).
        let threads = std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1));
        let t0 = Instant::now();
        let state = tauri::Manager::state::<AppState>(&app);
        PREFILL_DONE.store(false, Ordering::Relaxed);
        let p = prefill_overview(&state, &session, threads);
        PREFILL_MS.store(t0.elapsed().as_millis() as u64, Ordering::Relaxed);
        PREFILL_DONE.store(!p.cancelled, Ordering::Relaxed);
        crate::timing_log!(
            "[ARENA] overview prefill  chunks={}  filled={}  cancelled={}  t={}ms",
            p.chunks, p.filled, p.cancelled, t0.elapsed().as_millis()
        );
    });
}
