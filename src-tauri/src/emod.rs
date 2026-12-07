//! Opening an `.emod` world (ROADMAP-EDIT 26.4).
//!
//! VuencEdit never edits an `.emod` in place. Opening one = an **own-format export into the private
//! staged temp** (`eden_format::emod::export_own`, sparse: only occupied bands are written), then the
//! normal `parse_world_inner` path, so every `.eden` tool (mapped temp, `chunk_range`, `EditView`,
//! undo, overview raster) works unchanged. The temp's slot *i* is the *i*-th live column in ord
//! order, which is what [`EmodSession`] records for the save path.
//!
//! "Emod" is the internal / file-format name; the UI calls these worlds **Eden CE** (Eden Community
//! Edition), so user-facing strings say that while code, `.emod` and `eden-format` keep "emod".
//!
//! Rules kept here:
//! - **A palette world is refused** (37.8): a header with `flags` bit 0 (custom/mod blocks) fails in
//!   `eden_format::emod::parse_file_header` with a message to open it in Eden CE instead; nothing
//!   is changed. Corrupt or oversized records are bounded by the store's read hardening (37.7: resync
//!   budget, per-type decoded ceilings), which surfaces as damage notes, not a hang or a huge alloc.
//! - Signs and command blocks come from `SIGN_TRAILER`, which the export puts in the temp's
//!   post-directory trailer (`LoadedWorld::trailer`). The game's sidecars beside an `.emod` are
//!   adopted like a `.eden`'s (27.0b, `signs::adopt_sidecars`; the trailer wins per section).
//!   An Eden CE world folder (`Worlds/<id>/world.emod`, 37.9) has plain `signs.eden.dat` /
//!   `cmd.eden.dat` beside it (`signs::folder_world_id` / `sidecar_paths`), and a blank header name
//!   falls back to the folder id (`signs::fallback_name`). Listing those folders is `emod_worlds.rs`.
//! - **A torn last batch or an uncommitted tail is not damage** (a normal crash outcome); only the
//!   store's damage list (media damage, a record that doesn't decode) reaches the UI's banner.
//! - **Saving back** (26.5, [`save_in_place`]) appends the dirty chunks as `COLUMN` records (plus
//!   `WORLD_HEADER` / `CREATURES` when they changed) in one batch + `COMMIT` + fsync: atomic by the
//!   container's own rules, so there is no WAL and no in-place patch. It refuses when the file is no
//!   longer the state we opened (another writer appended or compacted). `SIGN_TRAILER` goes in the
//!   batch when the trailer is owed (`dirty[Horizon::Disk].trailer`, 27.0b): `file_image().tail`, and
//!   an empty one removes the record. Only the session's own `.emod` can be saved this
//!   way; `save_world` refuses every other `*.emod` destination, and a successful Save As `.eden`
//!   drops the session.
//! - **Autosave** (26.6, [`EmodBase`]): the journal's base is "this `.emod` at this last COMMIT"
//!   (the committed prefix's length + the COMMIT's offset, CRC and seq), re-based by every save.
//!   Recovery re-exports that state and replays the journal onto it: in place when the file's last
//!   COMMIT is still that one, as an unsaved copy when another writer appended since (the
//!   append-only prefix still holds the base), and never onto any other state.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use eden_format::emod::{self, Codec, Codecs, CommitRef, EncodedColumn, ExportOptions, ReadStatus, RecordType, Store};
use rayon::prelude::*;
use rustc_hash::FxHashMap;

use eden_format::emod::OpenOptions;

use crate::{ensure_room_for, read_ws, write_ws, AppState, BaseStatus, FileIdentity, Horizon, LongOpHandle, WorldBytes};

/// True for a path whose extension is `.emod` (any case). The two-sided routing rule (plan §2.2)
/// is keyed on this: `.eden` bytes never go to a `*.emod` name.
pub(crate) fn is_emod_path(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("emod"))
}

/// What the save path (26.5) and autosave (26.6) need to know about the `.emod` a session was
/// opened from. Held in `WorldState::emod`; `None` for every `.eden`/zip session.
#[derive(Debug)]
#[allow(dead_code)] // some fields are informational
pub(crate) struct EmodSession {
    pub(crate) path: PathBuf,
    pub(crate) bands: u16,
    pub(crate) created_unix: u64,
    /// Live column → its ord (kept on rewrite; new columns take `next_ord`).
    pub(crate) ord_of: FxHashMap<(i32, i32), u32>,
    pub(crate) next_ord: u32,
    /// `PROVENANCE`'s source directory row order, for an export that matches the source's rows.
    pub(crate) prov_dir_order: Option<Vec<(i32, i32)>>,
    /// `GENERATOR`, raw (copied, never interpreted).
    pub(crate) generator: Option<[u8; emod::GENERATOR_LEN]>,
    /// The record for `generator::resolve` (38.2), staged sessions only: `None` = absent,
    /// `Some(empty)` = present but unreadable. A native session reads it from its arena instead.
    pub(crate) generator_record: Option<Vec<u8>>,
    /// File size + the last applied COMMIT at open, or as of our last save: the external-writer
    /// check (plan §2.4). Re-based by every save and compaction.
    pub(crate) len: u64,
    pub(crate) last_commit: Option<CommitRef>,
    /// `Store::truncation_point()` alongside `last_commit`: the prefix of the file that holds the
    /// committed state (26.6's base for a recovery as a copy).
    pub(crate) committed_len: u64,
    /// The length of this file's own-format export at `last_commit` — what an autosave recovery
    /// stages as the Emod base, and so the journal's `base_len`. The temp's length at open; a save
    /// that writes `SIGN_TRAILER` moves it (the export ends with the trailer, 27.0b).
    pub(crate) export_len: u64,
    /// The `.emod`'s `FileIdentity` at open (or our last save) — keys the persisted overview
    /// raster (18.15).
    pub(crate) file_identity: FileIdentity,
    /// Damage reported by the store (opening + reading every live record). Non-empty ⇒ the
    /// banner, and compaction (26.5) is blocked.
    pub(crate) damage: Vec<String>,
    /// The last batch was torn and rolled back (not damage; informational).
    pub(crate) torn: bool,
    pub(crate) dead_bytes: u64,
    /// The external-writer notice (save plan §6.3, [`external_change_notice`]) was shown: once per
    /// session.
    pub(crate) external_warned: bool,
    /// A native session (37.N2c/N4a): the world is a `ColumnArena` over the session file, not a
    /// staged export, so ⌘S copies records out of the session file. Staging-only fields
    /// (`ord_of`, `next_ord`, `prov_dir_order`, `export_len`) are empty / 0 then and unused.
    pub(crate) native: bool,
}

/// Stages the `.emod` at `src` into the private temp `temp` as an own-format `.eden` and returns
/// the session. Refuses (with a user-facing message) a file the store refuses, a store whose
/// `WORLD_HEADER`/`CREATURES` don't decode, a volume without room, or a file that changed while it
/// was being read. On error `temp` does not exist.
pub(crate) fn stage_emod(src: &Path, temp: &Path) -> Result<EmodSession, String> {
    stage_emod_at(src, temp, None)
}

/// [`stage_emod`] of the state held by the file's first `len_limit` bytes (an earlier truncation
/// point: the state before another writer appended). `None` = the whole file.
fn stage_emod_at(src: &Path, temp: &Path, len_limit: Option<u64>) -> Result<EmodSession, String> {
    let before = std::fs::metadata(src)
        .map(|md| FileIdentity::of(src, &md))
        .map_err(|e| format!("Failed to read file: {e}"))?;
    let mut store = Store::open_with(src, OpenOptions { len_limit, ..OpenOptions::default() }).map_err(|e| match e {
        emod::Error::Refused(why) => format!("This .emod file can't be opened ({why})."),
        e => format!("Failed to read the .emod file: {e}"),
    })?;
    let pre = emod::preflight_own(&mut store).map_err(|e| format!("This .emod file can't be opened: {e}"))?;
    // APFS keeps `set_len`'s holes sparse, so a sparse export only needs its occupied bytes. NTFS
    // allocates the whole length of a non-sparse file on extend, so ask for all of it there.
    let needed = if cfg!(windows) { pre.total_len } else { pre.occupied_len };
    ensure_room_for(temp, needed).map_err(|e| format!("Failed to stage world file: {e}"))?;
    let out = emod::export_own(&mut store, temp, ExportOptions { sparse: true, fsync: false }).map_err(|e| match e {
        emod::Error::Damaged(why) => format!("This .emod file is too damaged to open ({why})."),
        e => format!("Failed to stage world file: {e}"),
    })?;
    // The staged temp must describe the file we name (the same before/after rule as `.eden` staging).
    if before.check() != BaseStatus::Ok {
        let _ = std::fs::remove_file(temp);
        return Err("The .emod file changed while it was being opened (is Emod saving it?). Try again.".into());
    }
    let summary = store.summary();
    let export_len = std::fs::metadata(temp).map_err(|e| format!("Failed to stage world file: {e}"))?.len();
    Ok(EmodSession {
        export_len,
        path: src.to_path_buf(),
        bands: store.bands(),
        created_unix: store.created_unix(),
        ord_of: out.slots.iter().map(|&(x, z, ord)| ((x, z), ord)).collect(),
        next_ord: summary.next_ord,
        prov_dir_order: out.prov_dir_order,
        generator: out.generator,
        generator_record: out.generator_record,
        len: store.file_size(),
        last_commit: store.last_commit(),
        committed_len: store.truncation_point(),
        file_identity: before,
        damage: store.damage().iter().chain(&out.notes).cloned().collect(),
        torn: store.torn(),
        dead_bytes: store.dead_bytes(),
        external_warned: false,
        native: false,
    })
}

// ── 26.6: the autosave base ─────────────────────────────────────────────────────────────────

/// An autosave journal's base for an `.emod` session (ROADMAP-EDIT 26.6, plan §4 26.6): the
/// own-format export of this file's state at this COMMIT. Persisted in `autosave.meta.json`.
///
/// The export is deterministic and the session's temp layout never changes (columns sit in ord
/// order, ords survive appends and compaction, and nothing in a session adds or moves a chunk), so
/// re-exporting that state reproduces the temp the journal's offsets were taken from. Every save
/// re-bases onto its own commit.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct EmodBase {
    /// The file as of that commit. Only the autosave tick's cheap "nobody touched it" check;
    /// recovery decides on the commit fields, so a touched-but-unchanged file still recovers.
    pub(crate) file: FileIdentity,
    /// `Store::truncation_point()` at that commit: the prefix that holds the state.
    pub(crate) committed_len: u64,
    pub(crate) commit_offset: u64,
    pub(crate) commit_crc: u32,
    pub(crate) commit_seq: u32,
}

impl EmodBase {
    fn matches(&self, last_commit: Option<CommitRef>, committed_len: u64) -> bool {
        let want = CommitRef { offset: self.commit_offset, crc: self.commit_crc, seq: self.commit_seq };
        last_commit == Some(want) && committed_len == self.committed_len
    }

    pub(crate) fn path(&self) -> &Path {
        &self.file.path
    }
}

impl EmodSession {
    /// The session of a **native** open (37.N4a): the user's `.emod` at `path`, as `identity` saw
    /// it before the copy, and the session file's `store` right after the open. The session file
    /// started as a byte copy of the user's file (only a torn or uncommitted tail cut), so its last
    /// COMMIT and committed prefix are the user file's; `len` is the user file's whole length (the
    /// tail included), which is what ⌘S's identity check compares with the file on disk.
    pub(crate) fn for_native(path: &Path, identity: FileIdentity, store: &Store, generator: bool, damage: Vec<String>, torn: bool) -> EmodSession {
        EmodSession {
            path: path.to_path_buf(),
            bands: store.bands(),
            created_unix: store.created_unix(),
            ord_of: FxHashMap::default(),
            next_ord: 0,
            prov_dir_order: None,
            // Only `generator.is_some()` is read (⌘S restores the GENERATOR mirror in the header).
            generator: generator.then_some([0; emod::GENERATOR_LEN]),
            generator_record: None,
            len: identity.len,
            last_commit: store.last_commit(),
            committed_len: store.truncation_point(),
            export_len: 0,
            file_identity: identity,
            damage,
            torn,
            dead_bytes: store.dead_bytes(),
            external_warned: false,
            native: true,
        }
    }

    /// The session's current state as an autosave base. `None` when the file has no applied
    /// commit (its only batch is torn): there is no state to name, so autosave clones.
    pub(crate) fn autosave_base(&self) -> Option<EmodBase> {
        let c = self.last_commit?;
        Some(EmodBase {
            file: self.file_identity.clone(),
            committed_len: self.committed_len,
            commit_offset: c.offset,
            commit_crc: c.crc,
            commit_seq: c.seq,
        })
    }
}

/// Where an `.emod` autosave base stands, for the Recovery modal and recovery itself: `Ok` = the
/// file's last COMMIT is still the base (recover in place); `Copy` = another writer appended since
/// but the file's prefix still holds the base (recover as an unsaved copy); `Changed` = the base
/// state is gone (rewritten, compacted, truncated or replaced); `Missing` = no file.
pub(crate) fn base_status(base: &EmodBase) -> BaseStatus {
    if std::fs::metadata(base.path()).is_err() {
        return BaseStatus::Missing;
    }
    let at = |len_limit| {
        Store::open_with(base.path(), OpenOptions { len_limit, ..OpenOptions::default() })
            .is_ok_and(|s| base.matches(s.last_commit(), s.truncation_point()))
    };
    if at(None) {
        BaseStatus::Ok
    } else if at(Some(base.committed_len)) {
        BaseStatus::Copy
    } else {
        BaseStatus::Changed
    }
}

/// Recovery's staging (26.6): exports the base state into `temp` and returns the session plus
/// whether it is the file's current state (`true`: recover in place) or only its prefix (`false`:
/// another writer appended since, so the recovered world is an unsaved copy). Refuses anything
/// else; on error `temp` does not exist.
pub(crate) fn stage_autosave_base(base: &EmodBase, temp: &Path) -> Result<(EmodSession, bool), String> {
    let (limit, in_place) = match base_status(base) {
        BaseStatus::Ok => (None, true),
        BaseStatus::Copy => (Some(base.committed_len), false),
        BaseStatus::Missing => return Err(base_missing(base)),
        BaseStatus::Changed => return Err(base_changed(base)),
    };
    let session = stage_emod_at(base.path(), temp, limit)?;
    // The file could have moved on between the check and the export (Emod saving meanwhile).
    if !base.matches(session.last_commit, session.committed_len) {
        let _ = std::fs::remove_file(temp);
        return Err(base_changed(base));
    }
    Ok((session, in_place))
}

fn base_name(base: &EmodBase) -> String {
    base.path().file_name().map_or_else(|| base.path().display().to_string(), |n| n.to_string_lossy().into_owned())
}

pub(crate) fn base_missing(base: &EmodBase) -> String {
    format!(
        "Can't find the world file this autosave builds on: {}. Put the file back or reconnect its drive, then try again. The autosave has been kept.",
        base.path().display()
    )
}

pub(crate) fn base_changed(base: &EmodBase) -> String {
    format!(
        "{} was saved or changed after this autosave was taken, so the autosave no longer applies. Open the file instead.",
        base_name(base)
    )
}

/// True when `a` and `b` name the same file: equal paths, or both canonicalize to the same one
/// (a symlink, a `..`, a case-insensitive volume). Anything unresolvable is "different".
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

/// Temp suffixes an `.emod` writer (ours or Emod's) leaves beside `x.emod` if it dies mid-write:
/// compaction's, a new world's, and the converters'. The container's extension stays in the name.
pub(crate) const ORPHAN_SUFFIXES: [&str; 4] = [".compact", ".creating", ".converting", ".spill"];

/// Above this many dirty column bytes, [`save_in_place`] encodes straight out of the mapping
/// under the read guard instead of snapshotting them first (edits wait for the encode, as they do
/// for a `.eden` incremental save) — a ⌘A-sized edit must not cost a world-sized copy in RAM.
const SNAPSHOT_BUDGET: u64 = 256 << 20;

/// What an in-place `.emod` save did, for `save_world`'s log line and its post-save steps.
#[derive(Debug)]
pub(crate) struct EmodSave {
    /// `dirty.seq` as the save captured it (the seq gate for the re-base and the raster).
    pub(crate) seq: u64,
    pub(crate) columns: usize,
    pub(crate) header: bool,
    pub(crate) creatures: bool,
    /// The batch carried `SIGN_TRAILER` (27.0b).
    pub(crate) trailer: bool,
    /// Bytes the batch appended (0 when there was nothing to write).
    pub(crate) appended: u64,
    /// `Some(Ok(new size))` when the save compacted afterwards, `Some(Err)` when compaction was
    /// due but failed (the save itself still stands).
    pub(crate) compacted: Option<Result<u64, String>>,
}

/// The message for a file that is no longer the state this session opened. A native session has
/// no Save As yet (37.N4c/N4e), so it isn't offered there.
fn changed_elsewhere(path: &Path, native: bool) -> String {
    let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
    let way_out = if native {
        "Your edits are still open in VuencEdit."
    } else {
        "Use Save As to keep your edits as a .eden copy, or reopen the file."
    };
    format!(
        "{name} was changed by another program (is Eden CE open?) since VuencEdit opened it, so saving \
         here would mix the two. Nothing was written. {way_out}"
    )
}

/// The external-writer notice (save plan §6.3): `Some(message)` **once per session**, the first
/// time the autosave tick finds the session's `.emod` changed on disk since we opened or last saved
/// it (one `metadata()`), so the user hears that ⌘S is blocked before pressing it. `None` for a
/// session that isn't an `.emod`, an unchanged file, or one already warned about.
pub(crate) fn external_change_notice(state: &AppState) -> Option<String> {
    let (identity, native) = {
        let ws = read_ws(state);
        let s = ws.emod.as_ref().filter(|s| !s.external_warned)?;
        (s.file_identity.clone(), s.native)
    };
    if identity.check() == BaseStatus::Ok {
        return None;
    }
    let mut ws = write_ws(state);
    let s = ws.emod.as_mut().filter(|s| !s.external_warned && same_file(&s.path, &identity.path))?;
    s.external_warned = true;
    let name = identity.path.file_name().map_or_else(|| identity.path.display().to_string(), |n| n.to_string_lossy().into_owned());
    let way_out = if native {
        "Your edits stay open here, but they can't be saved into it."
    } else {
        "Save As keeps your edits as a .eden copy."
    };
    Some(format!("{name} was changed by another program (is Eden CE open?) since you opened it, so Save can't write to it any more. {way_out}"))
}

#[cfg(test)]
thread_local! {
    /// Crash injection for the save's append (`Store::set_test_crash`): `(bytes, zero_fill)`.
    static TEST_CRASH: std::cell::Cell<Option<(usize, bool)>> = const { std::cell::Cell::new(None) };
    /// Compact after the save even below Emod's 4 MiB floor (a fixture never gets near it).
    static TEST_FORCE_COMPACT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Runs once between a native save's gather (step 2) and its copy (step 3), with no guard
    /// held: an edit landing while the records are copied.
    static TEST_AFTER_GATHER: std::cell::Cell<Option<Box<dyn FnOnce(&AppState)>>> = const { std::cell::Cell::new(None) };
}

/// Encodes every column (rayon: a pure function over borrowed bytes, one codec context per worker).
pub(crate) fn encode_columns(cols: &[(i32, i32, Cow<'_, [u8]>)], bands: usize) -> Result<Vec<(i32, i32, EncodedColumn)>, String> {
    cols.par_iter()
        .map_init(Codecs::new, |codecs, (x, z, bytes)| {
            EncodedColumn::encode(bytes, bands, Codec::Zstd, codecs)
                .map(|e| (*x, *z, e))
                .map_err(|e| format!("Failed to compress chunk ({x},{z}): {e}"))
        })
        .collect()
}

/// A chunk's bytes as a full-stride column (an own-format export's spans are always full stride;
/// zero-padded if one somehow isn't, which is how the export reads a short span).
fn column_of(bytes: &WorldBytes, range: (usize, usize), stride: usize) -> Cow<'_, [u8]> {
    let s = &bytes[range.0..range.1.min(range.0 + stride)];
    if s.len() == stride {
        Cow::Borrowed(s)
    } else {
        let mut v = s.to_vec();
        v.resize(stride, 0);
        Cow::Owned(v)
    }
}

/// The dirty columns as step 2 of [`save_in_place`] captured them.
enum Gathered {
    /// Mapped session, small dirty set: copied out under the read guard, encoded after it.
    Snapshot(Vec<(i32, i32, Vec<u8>)>),
    /// Mapped session, big dirty set: encoded straight from the mapping under the guard.
    Encoded(Vec<(i32, i32, EncodedColumn)>),
    /// Native session (37.N4a): every dirty column's newest record in the session file, as of the
    /// spill under the write guard. `source` maps that commit; the keys are `.emod` keys.
    Records { source: std::sync::Arc<crate::world_arena::ArenaSource>, keys: Vec<(i32, i32)> },
}

/// What step 2 captured, under one guard.
struct Gather {
    seq: u64,
    header: Option<Vec<u8>>,
    /// 27.0b: `(trailer_start, bytes)` when owed.
    trailer: Option<(u64, Vec<u8>)>,
    creatures: Option<Vec<u8>>,
    columns: Gathered,
    /// The arena found damage on first touch or in the verify pass (blocks user-file compaction).
    arena_damaged: bool,
}

/// The header, creature block and trailer as the world would save them, plus the dirty keys in
/// the user file's ord order (`.emod` keys; a native world's slot keys, a staged world's chunk keys,
/// which are the same thing for a real world). Shared by both branches of step 2.
fn gather_common(
    ws: &crate::WorldState,
    world: &crate::LoadedWorld,
    store: &Store,
    orig_creatures: Option<&Vec<u8>>,
    key_of: impl Fn((i32, i32), (usize, usize)) -> Option<(i32, i32)>,
) -> (Option<Vec<u8>>, Option<(u64, Vec<u8>)>, Option<Vec<u8>>, Vec<((i32, i32), (usize, usize))>) {
    let stride = store.column_len();
    let header = ws.dirty[Horizon::Disk].header.then(|| world.bytes[..emod::EDEN_HEADER_LEN].to_vec());
    let trailer = ws.dirty[Horizon::Disk].trailer.then(|| (world.trailer_start, world.file_tail().into_owned()));
    // The export put the creature block right after the last column (spec § Export). Anchored on
    // the layout the export wrote (native: the arena's slots; staged: the export's slot list), never
    // on `chunk_map.len()`: that is the directory reader's count, which may differ (audit A-1).
    let slots = match world.bytes.as_arena() {
        Some(a) => a.slot_count(),
        None => ws.emod.as_ref().map_or(world.chunk_map.len(), |s| s.ord_of.len()),
    };
    let creatures = orig_creatures.and_then(|c| {
        let at = emod::EDEN_HEADER_LEN + slots * stride;
        world.bytes.get(at..at + c.len()).map(<[u8]>::to_vec)
    });
    let mut keys: Vec<((i32, i32), (usize, usize))> = ws.dirty[Horizon::Disk]
        .chunks
        .keys()
        .filter_map(|&k| world.chunk_range(k.0, k.1).and_then(|r| key_of(k, r).map(|key| (key, r))))
        .collect();
    keys.sort_unstable_by_key(|&((x, z), _)| (store.column_ord(x, z).unwrap_or(u32::MAX), x, z));
    (header, trailer, creatures, keys)
}

/// ⌘S on an `.emod` session (ROADMAP-EDIT 26.5; plan §4 26.5, §2.4, §2.5; native: 37.N4a, save
/// plan §3). The caller holds the durability mutex and has already made the first `x.emod.bak`.
///
/// 1. **Identity:** the file's size and last COMMIT must still be what we opened or last wrote;
///    otherwise refuse (never truncate a torn tail that belongs to someone else's state).
/// 2. **Gather** under one guard: every dirty chunk's column, the header (if a header writer ran)
///    and the creature block. *Staged:* the read guard; columns copied out when small, else
///    encoded in place under the guard. *Native:* the **write** guard; **spill everything**
///    (`emod_native::spill`), so no slot is pinned and the session file's newest record of every
///    dirty column holds its live bytes, then capture those records' source. Nothing is decoded.
/// 3. **Append unguarded:** one batch — `WORLD_HEADER`, `CREATURES` (each only if it differs from
///    the store's), then the columns in ord order — + `SUMMARY` + `COMMIT` + fsync. *Staged:* the
///    columns are encoded here. *Native:* each record's stored payload is **copied verbatim** out
///    of the session file (CRC-checked, `ColumnIndex::encoded_column`); edits may continue
///    meanwhile, since the session file is append-only and the captured source keeps its map.
/// 4. **Compact** if Emod's policy says so and nothing is damaged (`Store::compact`: a fresh file
///    into `x.emod.compact`, fsync, rename + parent fsync — the `publish` idiom). Non-fatal.
/// 5. **Discharge:** under a short write guard, re-base the session's identity and clear the dirty
///    flags only if `dirty.seq` hasn't moved (`record_full_write`'s rule).
///
/// A save with nothing dirty writes nothing (a native one may still spill pinned columns into the
/// session file, which never touches the user's).
#[cfg(test)]
pub(crate) fn save_in_place(state: &AppState, dest: &Path, op: Option<&LongOpHandle>) -> Result<EmodSave, String> {
    save_in_place_with(state, dest, op, None)
}

/// [`save_in_place`] with the autosave dir (37.N4b, save plan §3.1 step 2): a native session whose
/// autosave meta exists points it at the session file right after step 2's spill, under the same
/// guard (`crate::session_meta_at_save`). `None` while a crash autosave awaits a decision.
pub(crate) fn save_in_place_with(
    state: &AppState,
    dest: &Path,
    op: Option<&LongOpHandle>,
    autosave: Option<&crate::AutosavePaths>,
) -> Result<EmodSave, String> {
    let step = |done: u64, phase: &str| op.map_or(Ok(()), |o| o.step(done, phase));
    let (len, last_commit, damaged, generator, native) = {
        let ws = read_ws(state);
        let s = ws.emod.as_ref().filter(|s| same_file(&s.path, dest)).ok_or("This world wasn't opened from that .emod file.")?;
        (s.len, s.last_commit, !s.damage.is_empty(), s.generator.is_some(), s.native)
    };
    // ── 1. identity (a cheap size check first, then the full scan's last COMMIT)
    step(0, "Checking")?;
    let disk_len = std::fs::metadata(dest).map_err(|e| format!("Failed to read the .emod file: {e}"))?.len();
    if disk_len != len {
        return Err(changed_elsewhere(dest, native));
    }
    let mut store = Store::open_rw(dest).map_err(|e| format!("Failed to open the .emod file for saving: {e}"))?;
    if store.file_size() != len || store.last_commit() != last_commit {
        return Err(changed_elsewhere(dest, native));
    }
    let bands = store.bands() as usize;
    let stride = store.column_len();
    let orig_header = match store.read_record(RecordType::WorldHeader) {
        Ok((ReadStatus::Ok | ReadStatus::Fallback, h)) if h.len() == emod::EDEN_HEADER_LEN => Some(h),
        _ => None,
    };
    let orig_creatures = match store.read_record(RecordType::Creatures) {
        Ok((ReadStatus::Ok | ReadStatus::Fallback, c)) => Some(c),
        _ => None,
    };
    let mismatch = || "The open world doesn't match its .emod file's height; use Save As .eden.".to_string();

    // ── 2. gather under one guard
    let g = if native {
        // The write guard: the spill needs `&mut`, and no edit may pin a slot between the spill
        // and the capture (else its newest record wouldn't be its live bytes).
        let mut ws = crate::write_ws(state);
        let world = ws.world.as_mut().ok_or("No world loaded")?;
        if world.num_bands != bands || world.chunk_size != stride {
            return Err(mismatch());
        }
        crate::emod_native::spill(world)
            .map_err(|e| format!("Failed to save: VuencEdit couldn't update its working copy of the world ({e}). Nothing was written."))?;
        let arena = world.bytes.as_arena().ok_or("This world's native session has no column arena.")?;
        if !arena.pinned_slots().is_empty() {
            return Err("Failed to save: edits are still waiting to be written to VuencEdit's working copy. Nothing was written.".into());
        }
        let source = arena.source().clone();
        let arena_damaged = !arena.damage().is_empty();
        // The session file now holds exactly what this save writes: a meta naming it is a valid
        // tick (no edit can run under this guard).
        if let Some(paths) = autosave {
            crate::session_meta_at_save(&mut ws, paths, dest.to_str().map(str::to_string));
        }
        let world = ws.world.as_ref().expect("checked above");
        let arena = world.bytes.as_arena().expect("checked above");
        let (header, trailer, creatures, keys) =
            gather_common(&ws, world, &store, orig_creatures.as_ref(), |_, r| arena.slot_at(r.0).map(|i| arena.slot_key(i)));
        let keys = keys.into_iter().map(|(k, _)| k).collect();
        Gather { seq: ws.dirty.seq, header, trailer, creatures, columns: Gathered::Records { source, keys }, arena_damaged }
    } else {
        let ws = read_ws(state);
        let world = ws.world.as_ref().ok_or("No world loaded")?;
        if world.num_bands != bands || world.chunk_size != stride {
            return Err(mismatch());
        }
        let (header, trailer, creatures, keys) = gather_common(&ws, world, &store, orig_creatures.as_ref(), |k, _| Some(k));
        let cols = |owned: bool| -> Vec<(i32, i32, Cow<'_, [u8]>)> {
            keys.iter()
                .map(|&((x, z), r)| {
                    let c = column_of(&world.bytes, r, stride);
                    (x, z, if owned { Cow::Owned(c.into_owned()) } else { c })
                })
                .collect()
        };
        let columns = if (keys.len() * stride) as u64 <= SNAPSHOT_BUDGET {
            Gathered::Snapshot(cols(true).into_iter().map(|(x, z, c)| (x, z, c.into_owned())).collect())
        } else {
            Gathered::Encoded(encode_columns(&cols(false), bands)?)
        };
        Gather { seq: ws.dirty.seq, header, trailer, creatures, columns, arena_damaged: false }
    };
    let Gather { seq, header, trailer, creatures, columns, arena_damaged } = g;
    let damaged = damaged || arena_damaged;
    // ── 3. encode or copy the columns, then append — unguarded
    let n_dirty = match &columns {
        Gathered::Snapshot(v) => v.len(),
        Gathered::Encoded(v) => v.len(),
        Gathered::Records { keys, .. } => keys.len(),
    } as u64;
    step(0, if native { "Copying" } else { "Compressing" })?;
    let encoded = match columns {
        Gathered::Encoded(v) => v,
        Gathered::Snapshot(snap) => {
            let cols: Vec<_> = snap.iter().map(|(x, z, c)| (*x, *z, Cow::Borrowed(&c[..]))).collect();
            encode_columns(&cols, bands)?
        }
        Gathered::Records { source, keys } => {
            #[cfg(test)]
            let _ = TEST_AFTER_GATHER.with(|f| f.take()).map(|f| f(state));
            let index = source.index();
            let mut out = Vec::with_capacity(keys.len());
            for (x, z) in keys {
                let e = index.encoded_column(source.file(), x, z).map_err(|e| {
                    format!("VuencEdit's working copy of this world is damaged ({e}), so nothing was written. The .emod file still holds its last save.")
                })?;
                out.push((x, z, e));
            }
            out
        }
    };
    // The header the store keeps: the temp's, with the fields the export recomputed restored
    // (`directory_offset`, and the GENERATOR mirror in `reserved[]`).
    let header = header.map(|mut h| {
        if let Some(o) = &orig_header {
            h[32..40].copy_from_slice(&o[32..40]);
            if generator {
                h[152..].copy_from_slice(&o[152..]);
            }
        }
        h
    });
    let header = header.filter(|h| orig_header.as_ref() != Some(h));
    let creatures = creatures.filter(|c| orig_creatures.as_ref() != Some(c));
    // `SIGN_TRAILER` only when it differs from the store's (an absent record = an empty trailer).
    // The container requires whole 16-byte rows; a trailer the model rebuilt always is, and an
    // opaque (possibly ragged) one is never owed — skip rather than fail the save if one were.
    let orig_trailer = match store.read_record(RecordType::SignTrailer) {
        Ok((ReadStatus::Ok | ReadStatus::Fallback, t)) => Some(t),
        Ok((ReadStatus::Absent, _)) => Some(Vec::new()),
        _ => None,
    };
    let trailer = trailer.filter(|(_, t)| orig_trailer.as_ref() != Some(t)).filter(|(_, t)| {
        let ok = t.len().is_multiple_of(emod::EDEN_DIR_ROW) && t.len() <= emod::TRAILER_MAX;
        if !ok { eprintln!("[SAVE] emod: trailer of {} B can't be a SIGN_TRAILER; left as it was", t.len()); }
        ok
    });
    let mut out = EmodSave {
        seq,
        columns: encoded.len(),
        header: header.is_some(),
        creatures: creatures.is_some(),
        trailer: trailer.is_some(),
        appended: 0,
        compacted: None,
    };
    if !encoded.is_empty() || header.is_some() || creatures.is_some() || trailer.is_some() {
        step(n_dirty, "Writing")?;
        let estimate: u64 = encoded.iter().map(|(_, _, e)| e.payload.len() as u64 + 40).sum::<u64>()
            + header.as_ref().map_or(0, |h| h.len() as u64 + 40)
            + creatures.as_ref().map_or(0, |c| c.len() as u64 + 40)
            + trailer.as_ref().map_or(0, |(_, t)| t.len() as u64 + 40)
            + 4096;
        ensure_room_for(dest, estimate).map_err(|e| e.to_string())?;
        store.begin_batch();
        let put = |r: Result<(), emod::Error>| r.map_err(|e| format!("Failed to save the .emod file: {e}"));
        if let Some(h) = &header {
            put(store.put_record(RecordType::WorldHeader, h))?;
        }
        if let Some(c) = &creatures {
            put(store.put_record(RecordType::Creatures, c))?;
        }
        if let Some((_, t)) = &trailer {
            put(store.put_record(RecordType::SignTrailer, t))?; // empty = no trailer (the spec)
        }
        for (x, z, e) in &encoded {
            put(store.put_encoded_column(*x, *z, e))?;
        }
        // Last look before the append: nobody grew the file since our scan.
        if std::fs::metadata(dest).map(|m| m.len()).ok() != Some(store.file_size()) {
            return Err(changed_elsewhere(dest, native));
        }
        #[cfg(test)]
        store.set_test_crash(TEST_CRASH.with(|c| c.get()));
        let before = store.file_size();
        store.commit().map_err(|e| format!("Failed to save the .emod file (it still holds its last save): {e}"))?;
        out.appended = store.file_size() - before;
    }
    // ── 4. compaction (non-fatal: the commit above already made the save durable)
    #[cfg(test)]
    let due = store.should_compact() || TEST_FORCE_COMPACT.with(|c| c.get());
    #[cfg(not(test))]
    let due = store.should_compact();
    // A cancel here must not fail the save: the commit above already made it durable, and an `Err`
    // would skip the re-base below (A-8a). A cancelled step just skips this compaction.
    if !damaged && !store.damaged() && due && step(n_dirty, "Compacting").is_ok() {
        let live = store.file_size() - store.dead_bytes();
        let tmp = PathBuf::from(format!("{}.compact", dest.display()));
        let r = ensure_room_for(&tmp, live).map_err(|e| e.to_string()).and_then(|()| {
            store.compact().map_err(|e| format!("{e}"))
        });
        out.compacted = Some(r.map(|()| store.file_size()));
    }
    // ── 5. discharge + re-base the identity
    let md = std::fs::metadata(dest).map_err(|e| format!("Failed to stat the saved .emod file: {e}"))?;
    let mut ws = write_ws(state);
    if let Some(s) = ws.emod.as_mut().filter(|s| same_file(&s.path, dest)) {
        if let Some((at, t)) = &trailer {
            s.export_len = at + t.len() as u64; // the export ends with the trailer just committed
        }
        s.len = store.file_size();
        s.last_commit = store.last_commit();
        s.committed_len = store.truncation_point();
        s.file_identity = FileIdentity::of(dest, &md);
        s.dead_bytes = store.dead_bytes();
        s.torn = false;
    }
    let mut adopted = Vec::new();
    if ws.dirty.seq == seq {
        ws.dirty[Horizon::Disk].discharge();
        adopted = crate::take_adopted_for(&mut ws, dest);
    }
    drop(ws);
    crate::rename_adopted(&adopted);
    Ok(out)
}

/// The session fixtures other suites open `.emod` worlds with (41.7a, `tests/emod_append.rs`).
#[cfg(test)]
pub(crate) use tests::{edit, open_native, open_session, parse_file, scratch, FIXTURES};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{map_staged_temp_ex, parse_world_inner, temp_world_path, LoadedWorld};
    use std::io::Read;

    /// The `eden-format` crate's checked-in fixture pack (26.1).
    fn fixture(name: &str) -> Vec<u8> {
        let p = Path::new(eden_format::TEST_FIXTURES_DIR).join(name);
        let raw = std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        if name.ends_with(".gz") {
            let mut out = Vec::new();
            flate2::read::GzDecoder::new(&raw[..]).read_to_end(&mut out).unwrap();
            out
        } else {
            raw
        }
    }

    pub(crate) fn parse_file(p: &Path) -> LoadedWorld {
        parse_world_inner(map_staged_temp_ex(p).unwrap().0).unwrap()
    }

    /// Every chunk of `a` is in `b` with the same bytes (and vice versa), and the trailers match.
    fn assert_same_world(a: &LoadedWorld, b: &LoadedWorld) {
        assert_eq!(a.num_bands, b.num_bands);
        assert_eq!(a.chunk_map.len(), b.chunk_map.len());
        assert_eq!(a.trailer_bytes(), b.trailer_bytes());
        // The header, except `directory_offset` (32..39), which the export recomputes.
        assert_eq!((&a.bytes[..32], &a.bytes[40..192]), (&b.bytes[..32], &b.bytes[40..192]), "header");
        for &(x, y) in a.chunk_map.keys() {
            let (ra, rb) = (a.chunk_range(x, y).unwrap(), b.chunk_range(x, y).expect("chunk present"));
            let (sa, sb) = (&a.bytes[ra.0..ra.1], &b.bytes[rb.0..rb.1]);
            // A short span in the source reads as zero-filled in the export (spec § Conversion).
            assert_eq!(sa, &sb[..sa.len()], "chunk ({x},{y})");
            assert!(sb[sa.len()..].iter().all(|&v| v == 0), "chunk ({x},{y}) tail");
        }
    }

    // ── 26.5: saving in place ──────────────────────────────────────────────────────────────

    /// A scratch dir holding `name` (a fixture, ungzipped) as `w.emod`.
    pub(crate) fn scratch(tag: &str, name: &str) -> (PathBuf, PathBuf) {
        let bytes = fixture(name); // before the dir exists: a missing fixture must not leak a temp dir
        let dir = std::env::temp_dir().join(format!("vuencedit-emod-save-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("w.emod");
        std::fs::write(&src, bytes).unwrap();
        (dir, src)
    }

    /// A `WorldState` wired the way `load_world` leaves an `.emod` session: the staged temp mapped
    /// (MAP_SHARED, like the app) and the session set. Returns the state and the temp's path.
    pub(crate) fn open_session(src: &Path) -> (AppState, PathBuf) {
        // Beside the source, not `temp_world_path()`: that name is a timestamp, which parallel
        // tests can share.
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let temp = src.with_file_name(format!("staged-{}.eden", SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let session = stage_emod(src, &temp).unwrap();
        let mut ws = crate::WorldState::new();
        ws.world = Some(parse_file(&temp));
        ws.temp_path = Some(temp.clone());
        ws.emod = Some(session);
        (std::sync::RwLock::new(ws), temp)
    }

    /// Deletes the top 4 layers that hold anything in the world's first 24×24 blocks (a real
    /// `with_edit`, so the dirty sets are marked exactly as in the app; each call bites deeper)
    /// and renames the world (a header writer).
    pub(crate) fn edit(state: &AppState) {
        let mut ws = write_ws(state);
        let world = ws.world.as_ref().unwrap();
        let before = world.bytes.to_vec();
        let top = (0..24)
            .flat_map(|x| (0..24).map(move |y| (x, y)))
            .filter_map(|(x, y)| (0..world.num_bands as i32 * 16).rev().find(|&z| crate::read_block_abs(world, x, y, z) != 0))
            .max()
            .expect("the corner holds blocks");
        crate::with_edit(&mut ws, "delete", (0, 0, 23, 23), |w| {
            crate::delete_blocks_inner(w, 0, 0, 23, 23, (top - 3).max(0), top, None);
            Ok(())
        })
        .unwrap();
        let w = ws.world.as_mut().unwrap();
        assert!(w.bytes.to_vec() != before, "the test edit must change something");
        w.bytes[40..44].copy_from_slice(b"Edit");
        ws.dirty.mark_header();
    }

    fn live_bytes(state: &AppState) -> Vec<u8> {
        read_ws(state).world.as_ref().unwrap().bytes.to_vec()
    }

    fn digest(p: &Path) -> String {
        Store::open(p).unwrap().state_digest().unwrap()
    }

    fn cleanup(state: AppState, temp: &Path, dir: &Path) {
        drop(state);
        let _ = std::fs::remove_file(temp);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The core gate: edit → save → reopen gives exactly the live world (byte for byte, the
    /// trailer included), the dirty sets are discharged, and a save with nothing dirty writes nothing.
    #[test]
    fn save_in_place_round_trips_the_live_world() {
        for name in ["f64-basic.zlib.emod", "f256-trailer.none.emod.gz", "f256-trailer.2batch.emod"] {
            let (dir, src) = scratch("rt", name);
            let (state, temp) = open_session(&src);
            let trailer = read_ws(&state).world.as_ref().unwrap().trailer_bytes();
            let commits_before = Store::open(&src).unwrap().last_seq();
            edit(&state);
            let saved = save_in_place(&state, &src, None).unwrap();
            assert!(saved.columns > 0 && saved.header && !saved.creatures && saved.appended > 0, "{name}: {saved:?}");
            {
                let ws = read_ws(&state);
                assert!(ws.dirty[Horizon::Disk].chunks.is_empty() && !ws.dirty[Horizon::Disk].header, "{name}: dirty discharged");
                assert!(!ws.dirty[Horizon::Journal].chunks.is_empty(), "{name}: only the disk set is discharged");
                let s = ws.emod.as_ref().unwrap();
                assert_eq!(s.len, std::fs::metadata(&src).unwrap().len());
                assert_eq!(s.file_identity.check(), BaseStatus::Ok);
            }
            let mut store = Store::open(&src).unwrap();
            assert_eq!(store.last_seq(), commits_before + 1, "{name}: one batch appended");
            assert!(store.verify().unwrap().is_empty(), "{name}: the saved file verifies clean");
            drop(store);

            let temp2 = dir.join("reloaded.eden");
            stage_emod(&src, &temp2).unwrap();
            let reloaded = std::fs::read(&temp2).unwrap();
            assert_eq!(reloaded, live_bytes(&state), "{name}: reload == live world");
            assert_eq!(parse_file(&temp2).trailer_bytes(), trailer, "{name}: trailer kept");
            let _ = std::fs::remove_file(&temp2);

            let len = std::fs::metadata(&src).unwrap().len();
            let again = save_in_place(&state, &src, None).unwrap();
            assert_eq!((again.columns, again.appended), (0, 0), "{name}: nothing dirty → nothing written");
            assert_eq!(std::fs::metadata(&src).unwrap().len(), len);
            // …and the session's re-based identity accepts the next real save.
            edit(&state);
            save_in_place(&state, &src, None).unwrap();
            cleanup(state, &temp, &dir);
        }
    }

    /// Plan §2.4: a file another writer appended to (or that grew a tail) since we opened it is
    /// never saved over — nothing is written and the dirty sets stay owed.
    #[test]
    fn save_refuses_a_file_changed_elsewhere() {
        let (dir, src) = scratch("ext", "f256-trailer.none.emod.gz");
        let (state, temp) = open_session(&src);
        edit(&state);
        // Emod saves meanwhile: a real committed batch.
        {
            let mut other = Store::open_rw(&src).unwrap();
            let (_, c) = other.read_record(RecordType::Creatures).unwrap();
            other.begin_batch();
            other.put_record(RecordType::Creatures, &c).unwrap();
            other.commit().unwrap();
        }
        let theirs = std::fs::read(&src).unwrap();
        let e = save_in_place(&state, &src, None).unwrap_err();
        assert!(e.contains("changed by another program"), "{e}");
        assert_eq!(std::fs::read(&src).unwrap(), theirs, "a refused save writes nothing");
        assert!(!read_ws(&state).dirty[Horizon::Disk].chunks.is_empty(), "a refused save keeps the edits owed");
        cleanup(state, &temp, &dir);

        // An uncommitted tail someone else is writing: same size check, same refusal.
        let (dir, src) = scratch("tail", "f64-basic.zlib.emod");
        let (state, temp) = open_session(&src);
        edit(&state);
        let mut bytes = std::fs::read(&src).unwrap();
        bytes.extend_from_slice(&[0u8; 64]);
        std::fs::write(&src, &bytes).unwrap();
        assert!(save_in_place(&state, &src, None).unwrap_err().contains("changed by another program"));
        assert_eq!(std::fs::read(&src).unwrap(), bytes);
        cleanup(state, &temp, &dir);
    }

    /// Crash injection on the append: killed after any number of the batch's bytes (prefix, or
    /// the size persisted with the data zero-filled), the file reads as its old state, and the next
    /// session's save writes exactly the uncrashed result.
    #[test]
    fn a_crashed_save_reads_as_the_old_state() {
        let name = "f256-trailer.none.emod.gz";
        let (dir, src) = scratch("crash-ref", name);
        let old = digest(&src);
        let (state, temp) = open_session(&src);
        edit(&state);
        let n = save_in_place(&state, &src, None).unwrap().appended as usize;
        let new = digest(&src);
        assert_ne!(old, new);
        cleanup(state, &temp, &dir);

        let mut kills: Vec<usize> = (0..n).step_by((n / 48).max(1)).collect();
        kills.extend([1, n - 1]);
        for zero_fill in [false, true] {
            for &k in &kills {
                let (dir, src) = scratch(&format!("crash-{k}-{zero_fill}"), name);
                let (state, temp) = open_session(&src);
                edit(&state);
                TEST_CRASH.with(|c| c.set(Some((k, zero_fill))));
                let r = save_in_place(&state, &src, None);
                TEST_CRASH.with(|c| c.set(None));
                assert!(r.is_err(), "kill at {k}");
                assert!(!read_ws(&state).dirty[Horizon::Disk].chunks.is_empty(), "kill at {k}: edits still owed");
                let d = digest(&src);
                // A zero-filled kill at the very end can equal the whole batch (its last bytes are
                // zero anyway): then it is the new state. Never anything else.
                if zero_fill && d == new {
                    assert!(k + 8 >= n, "kill at {k} of {n} read as the new state");
                } else {
                    assert_eq!(d, old, "kill at {k} (zero-fill {zero_fill}) must read as the old state");
                }
                cleanup(state, &temp, &dir);
            }
        }
        // One full recovery round trip (the loop above only checks the read side).
        let (dir, src) = scratch("crash-recover", name);
        let (state, temp) = open_session(&src);
        edit(&state);
        TEST_CRASH.with(|c| c.set(Some((n / 2, true))));
        assert!(save_in_place(&state, &src, None).is_err());
        TEST_CRASH.with(|c| c.set(None));
        drop(state);
        let _ = std::fs::remove_file(&temp);
        let (state, temp) = open_session(&src);
        edit(&state);
        save_in_place(&state, &src, None).unwrap();
        assert_eq!(digest(&src), new, "the next save writes exactly the uncrashed state");
        cleanup(state, &temp, &dir);
    }

    /// Compaction after a save keeps the live state (digest), drops the dead bytes, keeps a
    /// GENERATOR record, re-bases the session (the next save is accepted), and the stored
    /// `WORLD_HEADER` keeps its own `directory_offset` / `reserved[]` rather than the export's.
    #[test]
    fn compaction_keeps_the_state_and_the_generator() {
        let gen = [7u8; emod::GENERATOR_LEN];
        let with_generator = |tag: &str| {
            let (dir, src) = scratch(tag, "f256-trailer.none.emod.gz");
            let mut s = Store::open_rw(&src).unwrap();
            s.begin_batch();
            s.put_record(RecordType::Generator, &gen).unwrap();
            s.commit().unwrap();
            (dir, src)
        };
        let (dir_a, a) = with_generator("compact-a");
        let (dir_b, b) = with_generator("compact-b");
        let orig_header = Store::open(&a).unwrap().read_record(RecordType::WorldHeader).unwrap().1;

        let (sa, ta) = open_session(&a);
        assert!(read_ws(&sa).world.as_ref().unwrap().bytes[152..156] == *b"EMG1", "export mirrors GENERATOR");
        edit(&sa);
        TEST_FORCE_COMPACT.with(|c| c.set(true));
        let saved = save_in_place(&sa, &a, None);
        TEST_FORCE_COMPACT.with(|c| c.set(false));
        let saved = saved.unwrap();
        assert!(matches!(saved.compacted, Some(Ok(_))), "{saved:?}");

        let (sb, tb) = open_session(&b);
        edit(&sb);
        assert!(save_in_place(&sb, &b, None).unwrap().compacted.is_none());

        assert_eq!(digest(&a), digest(&b), "compaction keeps the live state");
        let mut ca = Store::open(&a).unwrap();
        assert_eq!(ca.dead_bytes(), 0);
        assert!(std::fs::metadata(&a).unwrap().len() < std::fs::metadata(&b).unwrap().len());
        assert_eq!(ca.read_record(RecordType::Generator).unwrap().1, gen.to_vec(), "GENERATOR survives");
        let h = ca.read_record(RecordType::WorldHeader).unwrap().1;
        assert_eq!(&h[40..44], b"Edit", "the header edit landed");
        assert_eq!((&h[32..40], &h[152..]), (&orig_header[32..40], &orig_header[152..]), "export-only fields restored");
        drop(ca);
        assert!(!dir_a.join("w.emod.compact").exists());

        edit(&sa);
        save_in_place(&sa, &a, None).expect("the re-based identity accepts the next save");
        cleanup(sa, &ta, &dir_a);
        cleanup(sb, &tb, &dir_b);
    }

    /// 38.2: an `.emod` whose `GENERATOR` comes from a newer Eden CE (generator 2) resolves to
    /// **void**, staged and native alike, and its raw bytes ride through edit + ⌘S + compaction
    /// untouched (VuencEdit never rewrites a record it can't read). Extends the test above.
    #[test]
    fn unknown_record_passes_through() {
        let mut future = [0u8; emod::GENERATOR_LEN];
        future[0] = 2; // generator 2
        future[2] = 1; // revision 1
        future[4..8].copy_from_slice(&4242i32.to_le_bytes());
        future[20] = 9; // a field this build has never heard of
        let (dir, src) = scratch("unknown-gen", "f256-trailer.none.emod.gz");
        {
            let mut s = Store::open_rw(&src).unwrap();
            let mut h = s.read_record(RecordType::WorldHeader).unwrap().1;
            h[0..4].copy_from_slice(&4242i32.to_le_bytes()); // level_seed = the record's
            s.begin_batch();
            s.put_record(RecordType::WorldHeader, &h).unwrap();
            s.put_record(RecordType::Generator, &future).unwrap();
            s.commit().unwrap();
        }
        let void = crate::worldgen::resolve::GeneratorInfo::Void { generator: Some(2), revision: Some(1) };
        let load = |native: bool| {
            let st: AppState = std::sync::RwLock::new(crate::WorldState::new());
            let meta = crate::load_world_dir(src.to_str().unwrap().into(), &st, None, Some(&dir), native).unwrap();
            let temp = read_ws(&st).temp_path.clone();
            drop(st);
            if let Some(t) = temp {
                let _ = std::fs::remove_file(t);
            }
            meta.generator
        };
        assert_eq!(load(false), void, "staged");
        assert_eq!(load(true), void, "native");

        let (state, temp) = open_session(&src);
        edit(&state);
        TEST_FORCE_COMPACT.with(|c| c.set(true));
        let saved = save_in_place(&state, &src, None);
        TEST_FORCE_COMPACT.with(|c| c.set(false));
        assert!(matches!(saved.unwrap().compacted, Some(Ok(_))));
        assert_eq!(Store::open(&src).unwrap().read_record(RecordType::Generator).unwrap().1, future.to_vec(), "raw bytes kept");
        assert_eq!(load(false), void, "still void after edit + save + compaction");
        cleanup(state, &temp, &dir);
    }

    // ── 26.6: autosave + recovery ──────────────────────────────────────────────────────────

    /// The autosave sidecar dir beside a scratch world.
    fn autosave_dir(dir: &Path) -> crate::AutosavePaths {
        let app = dir.join("appdata");
        std::fs::create_dir_all(&app).unwrap();
        crate::autosave_paths_at(&app)
    }

    fn tick(state: &AppState, paths: &crate::AutosavePaths) {
        crate::autosave_world_inner(state, paths, None, None).expect("autosave tick");
    }

    fn meta_base(paths: &crate::AutosavePaths) -> crate::AutosaveBase {
        let info: crate::AutosaveInfo = serde_json::from_str(&std::fs::read_to_string(&paths.meta).unwrap()).unwrap();
        info.base.expect("format 2 names its base")
    }

    fn status(paths: &crate::AutosavePaths) -> Option<BaseStatus> {
        crate::autosave_info_at(paths).unwrap().expect("offered for recovery").base_status
    }

    /// Recovers into a fresh state and checks the world is exactly `expected`.
    fn recover(paths: &crate::AutosavePaths, expected: &[u8]) -> (AppState, crate::WorldMeta) {
        let fresh: AppState = std::sync::RwLock::new(crate::WorldState::new());
        let meta = crate::load_autosave_inner(&fresh, paths).expect("recovery");
        assert!(live_bytes(&fresh) == expected, "the recovered world must equal the last-ticked world");
        (fresh, meta)
    }

    fn drop_recovered(fresh: AppState) {
        let temp = read_ws(&fresh).temp_path.clone();
        drop(fresh);
        if let Some(t) = temp { let _ = std::fs::remove_file(t); }
    }

    /// A commit by another writer (Emod saving the same file): one creature byte flipped.
    fn emod_appends(src: &Path) {
        let mut other = Store::open_rw(src).unwrap();
        let (_, mut c) = other.read_record(RecordType::Creatures).unwrap();
        c[0] ^= 1;
        other.begin_batch();
        other.put_record(RecordType::Creatures, &c).unwrap();
        other.commit().unwrap();
    }

    /// The base is the file at its last COMMIT — no world-sized clone — and recovery replays onto
    /// a fresh export of it, byte for byte, in place: the session comes back, the replayed chunks
    /// are owed to the file, and ⌘S appends exactly the recovered world. A save of ours that
    /// crashed mid-append (a torn tail, no new commit) leaves the base in place.
    #[test]
    fn autosave_of_an_emod_session_recovers_in_place() {
        for name in ["f64-basic.zlib.emod", "f256-trailer.none.emod.gz"] {
            let (dir, src) = scratch("as-inplace", name);
            let paths = autosave_dir(&dir);
            let (state, temp) = open_session(&src);
            edit(&state);
            tick(&state, &paths);
            assert!(!paths.base.exists(), "{name}: an .emod lineage must not clone the world");
            let crate::AutosaveBase::Emod(b) = meta_base(&paths) else { panic!("{name}: expected an Emod base") };
            assert_eq!(b.path(), src.as_path());
            assert_eq!(status(&paths), Some(BaseStatus::Ok));

            TEST_CRASH.with(|c| c.set(Some((40, false))));
            assert!(save_in_place(&state, &src, None).is_err());
            TEST_CRASH.with(|c| c.set(None));
            assert_eq!(status(&paths), Some(BaseStatus::Ok), "{name}: a torn tail of ours is not a new state");

            let expected = live_bytes(&state);
            let (fresh, meta) = recover(&paths, &expected);
            assert_eq!(meta.container, "emod");
            {
                let ws = read_ws(&fresh);
                assert!(ws.emod.as_ref().is_some_and(|s| same_file(&s.path, &src)), "{name}: the session is back");
                assert!(matches!(ws.autosave.as_ref().map(|l| &l.base), Some(crate::AutosaveBase::Emod(_))));
                assert!(!ws.dirty[Horizon::Disk].chunks.is_empty() && ws.dirty[Horizon::Disk].header, "{name}: replayed work is owed to the file");
            }
            let saved = save_in_place(&fresh, &src, None).expect("⌘S after recovery");
            assert!(saved.appended > 0);
            let again = dir.join("again.eden");
            stage_emod(&src, &again).unwrap();
            assert!(std::fs::read(&again).unwrap() == expected, "{name}: the file now holds the recovered world");
            let _ = std::fs::remove_file(&again);
            drop_recovered(fresh);
            cleanup(state, &temp, &dir);
        }
    }

    /// Every in-place save re-bases onto its own commit: the old sidecars go, `Horizon::Base` resets,
    /// the next journal holds only later edits, and it recovers onto the new commit. A save that
    /// compacts re-bases the same way.
    #[test]
    fn an_emod_save_rebases_the_autosave() {
        let (dir, src) = scratch("as-rebase", "f256-trailer.none.emod.gz");
        let paths = autosave_dir(&dir);
        let (state, temp) = open_session(&src);
        edit(&state);
        tick(&state, &paths);
        let crate::AutosaveBase::Emod(before) = meta_base(&paths) else { panic!() };
        for compact in [false, true] {
            TEST_FORCE_COMPACT.with(|c| c.set(compact));
            let saved = save_in_place(&state, &src, None);
            TEST_FORCE_COMPACT.with(|c| c.set(false));
            let saved = saved.unwrap();
            assert_eq!(saved.compacted.is_some(), compact);
            crate::rebase_after_save_inner(&state, &paths, &src, false, saved.seq);
            assert!(!paths.meta.exists() && !paths.journal.exists(), "the re-base removes the old sidecars");
            {
                let ws = read_ws(&state);
                assert!(ws.dirty[Horizon::Base].chunks.is_empty() && !ws.dirty[Horizon::Base].header, "a seq-clean save resets Horizon::Base");
                let Some(crate::AutosaveBase::Emod(b)) = ws.autosave.as_ref().map(|l| l.base.clone()) else { panic!() };
                assert_ne!((b.commit_offset, b.commit_crc), (before.commit_offset, before.commit_crc), "the new commit is the base");
            }
            edit(&state);
            tick(&state, &paths);
            assert_eq!(status(&paths), Some(BaseStatus::Ok));
            let (fresh, meta) = recover(&paths, &live_bytes(&state));
            assert_eq!(meta.container, "emod");
            drop_recovered(fresh);
        }
        cleanup(state, &temp, &dir);
    }

    /// A base mismatch never replays onto a different state. Emod appended after the last tick →
    /// recovered as an unsaved copy from the file's prefix (the file untouched, no session); Emod
    /// compacted → the base is gone and recovery refuses, keeping the sidecars; a missing file is
    /// reported and recovers once it is back.
    #[test]
    fn an_emod_base_mismatch_recovers_as_a_copy_never_in_place() {
        let (dir, src) = scratch("as-copy", "f256-trailer.none.emod.gz");
        let paths = autosave_dir(&dir);
        let (state, temp) = open_session(&src);
        edit(&state);
        tick(&state, &paths);
        let expected = live_bytes(&state);

        let aside = dir.join("moved.emod");
        std::fs::rename(&src, &aside).unwrap();
        assert_eq!(status(&paths), Some(BaseStatus::Missing));
        let fresh: AppState = std::sync::RwLock::new(crate::WorldState::new());
        let e = crate::load_autosave_inner(&fresh, &paths).err().expect("recovery must refuse");
        assert!(e.contains("Can't find"), "{e}");
        std::fs::rename(&aside, &src).unwrap();

        emod_appends(&src);
        assert_eq!(status(&paths), Some(BaseStatus::Copy));
        let theirs = std::fs::read(&src).unwrap();
        let (fresh, meta) = recover(&paths, &expected);
        assert_eq!(meta.container, "eden", "a copy is not the .emod session");
        {
            let ws = read_ws(&fresh);
            assert!(ws.emod.is_none() && ws.disk_image.is_none() && ws.autosave.is_none());
        }
        assert_eq!(std::fs::read(&src).unwrap(), theirs, "recovery never writes the .emod");
        drop_recovered(fresh);

        let mut s = Store::open_rw(&src).unwrap();
        s.compact().unwrap();
        drop(s);
        assert_eq!(status(&paths), Some(BaseStatus::Changed));
        let fresh: AppState = std::sync::RwLock::new(crate::WorldState::new());
        let e = crate::load_autosave_inner(&fresh, &paths).err().expect("recovery must refuse");
        assert!(e.contains("saved or changed after this autosave"), "{e}");
        assert!(read_ws(&fresh).world.is_none());
        assert!(paths.meta.exists() && paths.journal.exists(), "sidecars are kept");
        cleanup(state, &temp, &dir);
    }

    /// Emod writing the file *during* the session: the next tick can't trust the base any more and
    /// falls back to a clone of the temp, which still recovers (as a copy).
    #[test]
    fn an_emod_written_mid_session_falls_back_to_a_clone() {
        let (dir, src) = scratch("as-clone", "f64-basic.zlib.emod");
        let paths = autosave_dir(&dir);
        let (state, temp) = open_session(&src);
        edit(&state);
        tick(&state, &paths);
        emod_appends(&src);
        edit(&state);
        tick(&state, &paths);
        assert_eq!(meta_base(&paths), crate::AutosaveBase::Clone);
        assert!(paths.base.exists());
        let (fresh, meta) = recover(&paths, &live_bytes(&state));
        assert_eq!(meta.container, "eden");
        drop_recovered(fresh);
        cleanup(state, &temp, &dir);
    }

    #[test]
    fn emod_backups_and_temps_keep_the_extension_last() {
        let (plain, zip) = crate::backup_paths(Path::new("/w/World.emod"));
        assert_eq!(plain, Path::new("/w/World.emod.bak"));
        assert_eq!(zip, Path::new("/w/World.emod.bak.zip"));
        for s in ORPHAN_SUFFIXES {
            assert!(!s.contains("eden"), "{s}");
        }
        assert!(!same_file(Path::new("/nonexistent/a.emod"), Path::new("/nonexistent/b.emod")));
    }

    #[test]
    fn emod_extension_routing() {
        assert!(is_emod_path(Path::new("/w/World.emod")));
        assert!(is_emod_path(Path::new("World.EMOD")));
        assert!(!is_emod_path(Path::new("World.emod.eden")));
        assert!(!is_emod_path(Path::new("World.eden")));
        assert!(!is_emod_path(Path::new("emod")));
    }

    /// 26.4's gate: staging an `.emod` gives the `.eden` it was converted from — byte for byte for
    /// the canonical fixtures — and it parses to the same world (chunks, trailer/signs).
    #[test]
    fn staging_an_emod_reproduces_its_source_world() {
        for (emod_name, eden_name) in [
            ("f64-basic.zlib.emod", "f64-basic.eden.gz"),
            ("f256-trailer.none.emod.gz", "f256-trailer.eden.gz"),
        ] {
            let (emod_bytes, eden_bytes) = (fixture(emod_name), fixture(eden_name));
            let dir = std::env::temp_dir().join(format!("vuencedit-emod-test-{}-{emod_name}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let src = dir.join("w.emod");
            let eden = dir.join("w.eden");
            std::fs::write(&src, emod_bytes).unwrap();
            std::fs::write(&eden, eden_bytes).unwrap();
            let temp = temp_world_path();
            let s = stage_emod(&src, &temp).unwrap();
            assert!(s.damage.is_empty() && !s.torn);
            assert_eq!(std::fs::read(&temp).unwrap(), std::fs::read(&eden).unwrap(), "{emod_name}");
            let (staged, source) = (parse_file(&temp), parse_file(&eden));
            assert_same_world(&source, &staged);
            assert_eq!(s.ord_of.len(), staged.chunk_map.len());
            assert_eq!(s.next_ord as usize, s.ord_of.len(), "a fresh conversion's ords are dense");
            drop(staged);
            let _ = std::fs::remove_file(&temp);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_two_batch_emod_stages_its_latest_state() {
        let bytes = fixture("f256-trailer.2batch.emod");
        let dir = std::env::temp_dir().join(format!("vuencedit-emod-2b-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("w.emod");
        std::fs::write(&src, bytes).unwrap();
        let temp = temp_world_path();
        let s = stage_emod(&src, &temp).unwrap();
        let w = parse_file(&temp);
        assert_eq!(w.chunk_map.len(), s.ord_of.len());
        let mut store = Store::open(&src).unwrap();
        let mut col = vec![0u8; store.column_len()];
        for (x, z) in store.column_keys() {
            store.read_column(x, z, &mut col).unwrap();
            let (a, b) = w.chunk_range(x, z).unwrap();
            assert_eq!(&w.bytes[a..b], &col[..], "column ({x},{z})");
        }
        drop(w);
        let _ = std::fs::remove_file(&temp);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_refused_file_leaves_no_temp() {
        let mut bytes = fixture("f64-basic.zlib.emod");
        let dir = std::env::temp_dir().join(format!("vuencedit-emod-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("bad.emod");
        bytes[60] ^= 1; // file-header CRC
        std::fs::write(&src, &bytes).unwrap();
        let temp = temp_world_path();
        let e = stage_emod(&src, &temp).unwrap_err();
        assert!(e.contains("can't be opened"), "{e}");
        assert!(!temp.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 26.4's measurement (plan §4): `VUENCEDIT_EMOD_MEASURE=<dir>` holding `X.eden` + `X.emod`
    /// pairs (`emod.py convert -o X.emod X.eden`). Times `.eden` staging (APFS clone / copy) against
    /// `.emod` staging (sparse export) and reports the temp's allocated bytes. Not CI.
    #[test]
    #[ignore]
    fn measure_emod_open() {
        let Ok(dir) = std::env::var("VUENCEDIT_EMOD_MEASURE") else { return };
        let mut pairs: Vec<PathBuf> = walk(Path::new(&dir)).into_iter().filter(|p| is_emod_path(p)).collect();
        pairs.sort();
        for emod_path in pairs {
            let eden = emod_path.with_extension("eden");
            if !eden.exists() { continue; }
            let t = std::time::Instant::now();
            let temp_e = temp_world_path();
            crate::stage_copy(&eden, &temp_e).unwrap();
            let we = parse_file(&temp_e);
            let eden_ms = t.elapsed().as_millis();
            let t = std::time::Instant::now();
            let temp_m = temp_world_path();
            stage_emod(&emod_path, &temp_m).unwrap();
            let stage_ms = t.elapsed().as_millis();
            let wm = parse_file(&temp_m);
            let emod_ms = t.elapsed().as_millis();
            assert_same_world(&we, &wm);
            println!(
                "{}: .eden {} B staged+parsed {} ms (alloc {} B) | .emod {} B staged {} ms, +parse {} ms (temp {} B, alloc {} B)",
                emod_path.file_name().unwrap().to_string_lossy(),
                std::fs::metadata(&eden).unwrap().len(), eden_ms, allocated(&temp_e),
                std::fs::metadata(&emod_path).unwrap().len(), stage_ms, emod_ms,
                std::fs::metadata(&temp_m).unwrap().len(), allocated(&temp_m),
            );
            drop((we, wm));
            let _ = std::fs::remove_file(&temp_e);
            let _ = std::fs::remove_file(&temp_m);
        }
    }

    fn walk(d: &Path) -> Vec<PathBuf> {
        let mut v = Vec::new();
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() { v.extend(walk(&p)) } else { v.push(p) }
        }
        v
    }

    /// Bytes the file actually occupies on disk (holes excluded; an APFS clone reports its own
    /// blocks even though it shares them, so the `.eden` figure is an upper bound).
    fn allocated(p: &Path) -> u64 {
        #[cfg(unix)]
        { use std::os::unix::fs::MetadataExt; std::fs::metadata(p).map_or(0, |m| m.blocks() * 512) }
        #[cfg(not(unix))]
        { std::fs::metadata(p).map_or(0, |m| m.len()) }
    }

    // ── 37.N4a: ⌘S on a native session (save plan §3) ─────────────────────────────────────────

    pub(crate) const FIXTURES: [&str; 3] = ["f64-basic.zlib.emod", "f256-trailer.none.emod.gz", "f256-trailer.2batch.emod"];

    /// A `WorldState` wired the way `load_world` leaves a **native** `.emod` session: the arena
    /// world (session file in `<dir>/appdata`, the autosave dir [`autosave_dir`] uses, as in the
    /// app; `cap` bytes of cache) and its `EmodSession`.
    pub(crate) fn open_native(src: &Path, cap: usize) -> AppState {
        let dir = src.parent().unwrap().join("appdata");
        let mut open = crate::emod_native::open_native(src, &dir, std::process::id(), cap, None).unwrap();
        let mut ws = crate::WorldState::new();
        ws.world = Some(open.world);
        ws.emod = open.session.take();
        std::sync::RwLock::new(ws)
    }

    fn session_path(state: &AppState) -> PathBuf {
        read_ws(state).world.as_ref().unwrap().native.as_ref().unwrap().path().to_path_buf()
    }

    fn arena_stats(state: &AppState) -> crate::world_arena::ArenaStats {
        read_ws(state).world.as_ref().unwrap().bytes.as_arena().unwrap().stats()
    }

    fn evict_all(state: &AppState) {
        write_ws(state).world.as_mut().unwrap().bytes.as_arena_mut().unwrap().evict_all();
    }

    /// The own-format export of the `.emod` at `p` (what a fresh open shows), as bytes.
    fn export_of(p: &Path, dir: &Path) -> Vec<u8> {
        let t = dir.join("export-of.eden");
        stage_emod(p, &t).unwrap();
        let b = std::fs::read(&t).unwrap();
        let _ = std::fs::remove_file(&t);
        b
    }

    /// Drops the session (which deletes its session file) and the scratch dir.
    fn cleanup_native(state: AppState, dir: &Path) {
        let session = session_path(&state);
        drop(state);
        assert!(!session.exists(), "closing a native session deletes its session file");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A crash, as far as the files go: the session ends without a close. Its drop keeps the
    /// session file when the autosave meta names it (37.N4b), which is what a kill leaves behind.
    fn crash(state: AppState) -> PathBuf {
        let session = session_path(&state);
        drop(state);
        session
    }

    fn blank() -> AppState {
        std::sync::RwLock::new(crate::WorldState::new())
    }

    /// **The core gate** (save plan §7). Cap 0: the first edit's safe point spills and evicts
    /// everything; a second edit (cap lifted, so its safe point does nothing) is still **pinned**
    /// when ⌘S runs. The saved file must reopen as exactly the live world, so ⌘S must have spilled
    /// the pinned columns first: skipping that spill makes this fail (mutation-checked, and the
    /// save refuses outright if anything is left pinned).
    #[test]
    fn arena_save_after_spill_and_evict_writes_the_live_world() {
        for name in FIXTURES {
            let (dir, src) = scratch("n4a-core", name);
            let state = open_native(&src, 0);
            edit(&state);
            let s = arena_stats(&state);
            assert!(s.spills >= 1 && s.pinned == 0 && s.evictions > 0, "{name}: cap 0 spilled and evicted: {s:?}");
            evict_all(&state); // (`edit`'s own check re-read every column)
            assert_eq!(arena_stats(&state).resident, 0);
            write_ws(&state).world.as_mut().unwrap().bytes.as_arena_mut().unwrap().set_cap(usize::MAX);
            edit(&state); // bites deeper into the same columns: their spilled version is now stale
            assert!(arena_stats(&state).pinned > 0, "{name}: the second edit is pinned, not spilled");
            let saved = save_in_place(&state, &src, None).unwrap();
            assert!(saved.columns > 0 && saved.header && saved.appended > 0, "{name}: {saved:?}");
            assert_eq!(arena_stats(&state).pinned, 0, "{name}: ⌘S spilled everything");
            evict_all(&state); // the live world now comes back from the session file alone
            let live = live_bytes(&state);
            assert!(export_of(&src, &dir) == live, "{name}: the saved .emod reopens as the live world");
            assert!(export_of(&session_path(&state), &dir) == live, "{name}: and so does the session file");
            cleanup_native(state, &dir);
        }
    }

    /// ⌘S copies records, it doesn't re-encode: afterwards every column's newest record in the
    /// user's file has the session file's exact stored payload (mask, codec, bytes), and the save
    /// decoded nothing and filled no arena slot. An edit landing while the records are copied
    /// (no guard held) isn't in the file and stays owed; the next ⌘S writes it.
    #[test]
    fn arena_save_copies_records_verbatim() {
        let (dir, src) = scratch("n4a-verbatim", "f256-trailer.2batch.emod");
        let state = open_native(&src, usize::MAX);
        edit(&state);
        let before = arena_stats(&state);
        assert!(before.pinned > 0);
        let gathered = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let g = gathered.clone();
        TEST_AFTER_GATHER.with(|h| h.set(Some(Box::new(move |st: &AppState| {
            *g.borrow_mut() = live_bytes(st); // the world as the save captured it
            let n = arena_stats(st).decodes;
            edit(st); // …and an edit while the records are copied
            assert!(arena_stats(st).decodes >= n);
        }))));
        let saved = save_in_place(&state, &src, None);
        TEST_AFTER_GATHER.with(|h| h.set(None));
        let saved = saved.unwrap();
        assert!(saved.columns > 0);
        // The hook decoded (its `live_bytes` reads every column); measure the save without it.
        assert!(export_of(&src, &dir) == *gathered.borrow(), "the file holds the world as of the gather, not the later edit");
        assert!(!read_ws(&state).dirty[Horizon::Disk].chunks.is_empty(), "the edit during the copy is still owed");
        evict_all(&state);
        let (d0, r0) = (arena_stats(&state).decodes, arena_stats(&state).resident);
        assert_eq!((before.decodes > 0, r0), (true, arena_stats(&state).pinned), "only pinned slots stay resident");
        let saved = save_in_place(&state, &src, None).unwrap();
        assert!(saved.columns > 0);
        let after = arena_stats(&state);
        assert_eq!(after.decodes, d0, "⌘S decoded no column");
        assert!(after.resident <= r0, "⌘S filled no arena slot ({} → {})", r0, after.resident);
        assert!(export_of(&src, &dir) == live_bytes(&state), "the second save wrote the later edit");
        // Every column: the user's newest record == the session file's, byte for byte.
        let (ufile, sfile) = (std::fs::read(&src).unwrap(), std::fs::read(session_path(&state)).unwrap());
        let (uidx, sidx) = (Store::open(&src).unwrap().column_index(), Store::open(&session_path(&state)).unwrap().column_index());
        assert_eq!(uidx.column_count(), sidx.column_count(), "ords in step: no column added on either side");
        for c in uidx.columns() {
            let (u, s) = (uidx.encoded_column(&ufile, c.x, c.z).unwrap(), sidx.encoded_column(&sfile, c.x, c.z).unwrap());
            assert_eq!(u, s, "column ({},{}): the user file's record is the session file's, verbatim", c.x, c.z);
            assert_eq!(c.ord, sidx.get(c.x, c.z).unwrap().ord);
        }
        cleanup_native(state, &dir);
    }

    /// 26.5's save tests on the arena, all three fixtures, cap 0 and cap ∞: edit → ⌘S → reopen ==
    /// live (the trailer included); dirty sets discharged; one batch appended; the file verifies;
    /// nothing dirty → nothing written; the re-based identity accepts the next save; a file another
    /// writer committed to is refused with nothing written. Then `SIGN_TRAILER` (add, then empty)
    /// and a forced compaction that keeps the state, the GENERATOR and the stored header's own
    /// export-only fields.
    #[test]
    fn arena_save_round_trips() {
        for name in FIXTURES {
            for cap in [0usize, usize::MAX] {
                let (dir, src) = scratch("n4a-rt", name);
                let state = open_native(&src, cap);
                let trailer = read_ws(&state).world.as_ref().unwrap().trailer_bytes();
                let commits_before = Store::open(&src).unwrap().last_seq();
                edit(&state);
                let saved = save_in_place(&state, &src, None).unwrap();
                assert!(saved.columns > 0 && saved.header && !saved.creatures && saved.appended > 0, "{name}/{cap}: {saved:?}");
                {
                    let ws = read_ws(&state);
                    assert!(ws.dirty[Horizon::Disk].chunks.is_empty() && !ws.dirty[Horizon::Disk].header, "{name}: dirty discharged");
                    assert!(!ws.dirty[Horizon::Journal].chunks.is_empty(), "{name}: only the disk set is discharged");
                    let s = ws.emod.as_ref().unwrap();
                    assert_eq!(s.len, std::fs::metadata(&src).unwrap().len());
                    assert_eq!(s.file_identity.check(), BaseStatus::Ok);
                }
                let mut store = Store::open(&src).unwrap();
                assert_eq!(store.last_seq(), commits_before + 1, "{name}: one batch appended");
                assert!(store.verify().unwrap().is_empty(), "{name}: the saved file verifies clean");
                drop(store);
                let reloaded = export_of(&src, &dir);
                assert!(reloaded == live_bytes(&state), "{name}/{cap}: reload == live world");
                let t2 = dir.join("reloaded.eden");
                std::fs::write(&t2, &reloaded).unwrap();
                assert_eq!(parse_file(&t2).trailer_bytes(), trailer, "{name}: trailer kept");
                let len = std::fs::metadata(&src).unwrap().len();
                let again = save_in_place(&state, &src, None).unwrap();
                assert_eq!((again.columns, again.appended), (0, 0), "{name}: nothing dirty → nothing written");
                assert_eq!(std::fs::metadata(&src).unwrap().len(), len);
                edit(&state);
                save_in_place(&state, &src, None).expect("the re-based identity accepts the next save");
                assert!(export_of(&src, &dir) == live_bytes(&state));
                // Another writer commits: refused, nothing written, still owed, no Save As offered.
                edit(&state);
                emod_appends(&src);
                let theirs = std::fs::read(&src).unwrap();
                let e = save_in_place(&state, &src, None).unwrap_err();
                assert!(e.contains("changed by another program") && !e.contains("Save As"), "{e}");
                assert_eq!(std::fs::read(&src).unwrap(), theirs, "a refused save writes nothing");
                assert!(!read_ws(&state).dirty[Horizon::Disk].chunks.is_empty(), "a refused save keeps the edits owed");
                cleanup_native(state, &dir);
            }
        }

        // SIGN_TRAILER (27.0b) on the arena.
        use eden_format::eden::trailer::Pos;
        let (dir, src) = scratch("n4a-trailer", "f64-basic.zlib.emod");
        let state = open_native(&src, 0);
        let tail = {
            let mut ws = write_ws(&state);
            let w = ws.world.as_mut().unwrap();
            assert!(w.trailer_bytes().is_empty(), "the fixture has no trailer");
            let p = Pos::new(w.min_x * 16 + 2, w.min_y * 16 + 2, 10);
            w.trailer.add_sign(p, 3, 2, 1, b"hello").unwrap();
            ws.dirty.mark_trailer();
            ws.world.as_ref().unwrap().trailer_bytes()
        };
        let saved = save_in_place(&state, &src, None).unwrap();
        assert!(saved.trailer && saved.columns == 0, "a trailer-only save appends just SIGN_TRAILER");
        assert!(!read_ws(&state).dirty[Horizon::Disk].trailer);
        assert_eq!(save_in_place(&state, &src, None).unwrap().appended, 0, "nothing owed: nothing written");
        let t = dir.join("reopen.eden");
        stage_emod(&src, &t).unwrap();
        let reopened = parse_file(&t);
        assert_eq!(reopened.trailer_bytes(), tail);
        assert_eq!(reopened.trailer.signs()[0].text(), b"hello");
        drop(reopened);
        {
            let mut ws = write_ws(&state);
            ws.world.as_mut().unwrap().trailer.remove_sign(0).unwrap();
            ws.dirty.mark_trailer();
        }
        assert!(save_in_place(&state, &src, None).unwrap().trailer);
        stage_emod(&src, &t).unwrap();
        assert!(parse_file(&t).trailer_bytes().is_empty(), "an empty SIGN_TRAILER = no trailer");
        cleanup_native(state, &dir);

        // Compaction after an arena save: same state as without, GENERATOR kept, the stored
        // header keeps its own `directory_offset` / `reserved[]` (the native open mirrors GENERATOR
        // into the arena's header exactly as staging does).
        let gen = [7u8; emod::GENERATOR_LEN];
        let with_generator = |tag: &str| {
            let (dir, src) = scratch(tag, "f256-trailer.none.emod.gz");
            let mut s = Store::open_rw(&src).unwrap();
            s.begin_batch();
            s.put_record(RecordType::Generator, &gen).unwrap();
            s.commit().unwrap();
            (dir, src)
        };
        let (dir_a, a) = with_generator("n4a-compact-a");
        let (dir_b, b) = with_generator("n4a-compact-b");
        let orig_header = Store::open(&a).unwrap().read_record(RecordType::WorldHeader).unwrap().1;
        let sa = open_native(&a, 0);
        assert!(read_ws(&sa).world.as_ref().unwrap().bytes[152..156] == *b"EMG1", "the arena's header mirrors GENERATOR");
        edit(&sa);
        TEST_FORCE_COMPACT.with(|c| c.set(true));
        let saved = save_in_place(&sa, &a, None);
        TEST_FORCE_COMPACT.with(|c| c.set(false));
        assert!(matches!(saved.unwrap().compacted, Some(Ok(_))));
        let sb = open_native(&b, 0);
        edit(&sb);
        assert!(save_in_place(&sb, &b, None).unwrap().compacted.is_none());
        assert_eq!(digest(&a), digest(&b), "compaction keeps the live state");
        let mut ca = Store::open(&a).unwrap();
        assert_eq!(ca.dead_bytes(), 0);
        assert_eq!(ca.read_record(RecordType::Generator).unwrap().1, gen.to_vec(), "GENERATOR survives");
        let h = ca.read_record(RecordType::WorldHeader).unwrap().1;
        assert_eq!(&h[40..44], b"Edit", "the header edit landed");
        assert_eq!((&h[32..40], &h[152..]), (&orig_header[32..40], &orig_header[152..]), "export-only fields restored");
        drop(ca);
        assert!(!dir_a.join("w.emod.compact").exists());
        edit(&sa);
        save_in_place(&sa, &a, None).expect("the re-based identity accepts the next save");
        assert!(export_of(&a, &dir_a) == live_bytes(&sa));
        cleanup_native(sa, &dir_a);
        cleanup_native(sb, &dir_b);
    }

    /// **C4** (save plan §7): ⌘S on the arena killed after any number of the batch's bytes (prefix,
    /// or zero-filled): the user's file reads as its old state and the edits stay owed. The save's
    /// own meta write (step 2, 37.N4b) named the spilled session file, so after the "crash"
    /// (dropping the session keeps the file the meta names) **in-place recovery gives the live
    /// world**, and its ⌘S writes exactly the uncrashed state (port of
    /// `a_crashed_save_reads_as_the_old_state`). A zero-filled kill that reads as the whole batch
    /// is the saved state: nothing to recover.
    #[test]
    fn arena_save_killed_at_any_byte() {
        let name = "f256-trailer.none.emod.gz";
        let (dir, src) = scratch("n4a-crash-ref", name);
        let old = digest(&src);
        let state = open_native(&src, 0);
        edit(&state);
        edit(&state);
        let n = save_in_place(&state, &src, None).unwrap().appended as usize;
        let new = digest(&src);
        assert_ne!(old, new);
        cleanup_native(state, &dir);

        let mut kills: Vec<usize> = (0..n).step_by((n / 24).max(1)).collect();
        kills.extend([1, n - 1]);
        for zero_fill in [false, true] {
            for &k in &kills {
                let (dir, src) = scratch(&format!("n4a-crash-{k}-{zero_fill}"), name);
                let paths = autosave_dir(&dir);
                let state = open_native(&src, 0);
                edit(&state);
                tick(&state, &paths);
                edit(&state);
                TEST_CRASH.with(|c| c.set(Some((k, zero_fill))));
                let r = save_in_place_with(&state, &src, None, Some(&paths));
                TEST_CRASH.with(|c| c.set(None));
                assert!(r.is_err(), "kill at {k}");
                assert!(!read_ws(&state).dirty[Horizon::Disk].chunks.is_empty(), "kill at {k}: edits still owed");
                let live = live_bytes(&state);
                assert!(export_of(&session_path(&state), &dir) == live, "kill at {k}: the session file holds the live world");
                crash(state);
                let d = digest(&src);
                let complete = zero_fill && d == new;
                if complete {
                    assert!(k + 8 >= n, "kill at {k} of {n} read as the new state");
                } else {
                    assert_eq!(d, old, "kill at {k} (zero-fill {zero_fill}) must read as the old state");
                }
                let fresh = blank();
                match crate::load_autosave_outcome(&fresh, &paths).unwrap() {
                    crate::Recovered::Nothing => {
                        assert!(complete, "kill at {k}: only a complete batch leaves nothing to recover");
                        assert!(!paths.meta.exists(), "nothing to recover: the autosave is deleted");
                    }
                    crate::Recovered::World(meta) => {
                        assert!(!complete && meta.native && meta.container == "emod", "kill at {k}: in place");
                        assert!(live_bytes(&fresh) == live, "kill at {k}: in-place recovery gives the live world");
                        save_in_place(&fresh, &src, None).unwrap();
                        assert_eq!(digest(&src), new, "kill at {k}: the next save writes exactly the uncrashed state");
                    }
                }
                drop(fresh);
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }

    /// **C7** (save plan §7): the user-file compaction after an arena save, cut short. `Store::compact`
    /// writes `x.emod.compact`, fsyncs, then renames over the file, so a kill leaves the file at
    /// either the saved state (a partial `.compact` beside it) or the compacted one. Both read as
    /// the saved world, reopen natively as it, and the next save (compacting again over the stale
    /// temp) works. No compaction crash hook exists in `eden-format`, so the two outcomes are
    /// built on disk.
    #[test]
    fn user_compaction_after_arena_save_killed() {
        let name = "f256-trailer.2batch.emod"; // two batches: compaction really drops dead bytes
        // Killed before the rename: the saved file + a partial temp.
        let (dir, src) = scratch("n4a-c7-before", name);
        let state = open_native(&src, 0);
        edit(&state);
        assert!(save_in_place(&state, &src, None).unwrap().compacted.is_none());
        let (saved_digest, live) = (digest(&src), live_bytes(&state));
        drop(state);
        let full = dir.join("full-compact.emod");
        std::fs::copy(&src, &full).unwrap();
        Store::open_rw(&full).unwrap().compact().unwrap();
        let partial = std::fs::read(&full).unwrap();
        std::fs::write(dir.join("w.emod.compact"), &partial[..partial.len() / 2]).unwrap();
        assert_eq!(digest(&src), saved_digest, "killed mid-compaction: the file is the saved state");
        let state = open_native(&src, 0);
        assert!(live_bytes(&state) == live, "and reopens as the saved world");
        edit(&state);
        TEST_FORCE_COMPACT.with(|c| c.set(true));
        let saved = save_in_place(&state, &src, None);
        TEST_FORCE_COMPACT.with(|c| c.set(false));
        assert!(matches!(saved.unwrap().compacted, Some(Ok(_))), "the next save compacts over the stale temp");
        assert!(!dir.join("w.emod.compact").exists());
        assert!(export_of(&src, &dir) == live_bytes(&state));
        cleanup_native(state, &dir);

        // Killed after the rename, before the discharge: the compacted file is the saved state.
        let (dir, src) = scratch("n4a-c7-after", name);
        let state = open_native(&src, 0);
        edit(&state);
        TEST_FORCE_COMPACT.with(|c| c.set(true));
        let saved = save_in_place(&state, &src, None);
        TEST_FORCE_COMPACT.with(|c| c.set(false));
        assert!(matches!(saved.unwrap().compacted, Some(Ok(_))));
        let live = live_bytes(&state);
        cleanup_native(state, &dir.join("unused")); // the session ends as a kill would end it
        assert_eq!(Store::open(&src).unwrap().dead_bytes(), 0);
        let state = open_native(&src, 0);
        assert!(live_bytes(&state) == live, "the compacted file reopens as the saved world");
        cleanup_native(state, &dir);
    }

    /// **C10** (save plan §7, §6.3): Eden CE appends to, or compacts, the user's file while a native
    /// session is open. The external-writer notice fires once (never for an unchanged file or after
    /// our own save), ⌘S is refused with nothing written and the edits kept, the autosave tick keeps
    /// working (format 3: the session file), and **recovery gives an exact copy** (37.N4b: the
    /// session file is self-contained, so `Changed` no longer refuses), never touching the `.emod`.
    #[test]
    fn emod_writes_mid_session() {
        for compact in [false, true] {
            let (dir, src) = scratch(&format!("n4a-c10-{compact}"), "f256-trailer.2batch.emod");
            let paths = autosave_dir(&dir);
            let state = open_native(&src, 0);
            assert_eq!(external_change_notice(&state), None, "an unchanged file: no notice");
            edit(&state);
            save_in_place(&state, &src, None).unwrap();
            assert_eq!(external_change_notice(&state), None, "our own save re-bases the identity: no notice");
            edit(&state);
            tick(&state, &paths);
            assert_eq!(meta_info(&paths).format, crate::AUTOSAVE_FORMAT_SESSION, "the tick runs on a native session");
            if compact {
                let mut s = Store::open_rw(&src).unwrap();
                s.compact().unwrap();
            } else {
                emod_appends(&src);
            }
            let theirs = std::fs::read(&src).unwrap();
            let notice = external_change_notice(&state).expect("the first check after the change warns");
            assert!(notice.contains("w.emod") && notice.contains("can't write") && !notice.contains("Save As"), "{notice}");
            assert_eq!(external_change_notice(&state), None, "once per session");
            let e = save_in_place(&state, &src, None).unwrap_err();
            assert!(e.contains("changed by another program"), "{e}");
            assert_eq!(std::fs::read(&src).unwrap(), theirs, "nothing written");
            assert!(!read_ws(&state).dirty[Horizon::Disk].chunks.is_empty(), "the edits stay owed");
            edit(&state);
            tick(&state, &paths);
            assert_eq!(status(&paths), Some(if compact { BaseStatus::Changed } else { BaseStatus::Copy }));
            let live = live_bytes(&state);
            crash(state);
            let (fresh, meta) = recover(&paths, &live);
            assert!(meta.container == "emod" && meta.native && meta.unsaved_copy, "compact={compact}: recovered as an unsaved copy");
            assert!(read_ws(&fresh).emod.is_none() && read_ws(&fresh).autosave.is_some());
            assert_eq!(std::fs::read(&src).unwrap(), theirs, "recovery never writes the .emod");
            drop_recovered(fresh);
            let _ = std::fs::remove_dir_all(&dir);
        }
        // A staged session gets the Save As wording.
        let (dir, src) = scratch("n4a-c10-staged", "f64-basic.zlib.emod");
        let (state, temp) = open_session(&src);
        emod_appends(&src);
        assert!(external_change_notice(&state).unwrap().contains("Save As"));
        cleanup(state, &temp, &dir);
    }

    // ── 37.N4b: autosave + recovery on the session file (save plan §4) ───────────────────────

    fn meta_info(paths: &crate::AutosavePaths) -> crate::AutosaveInfo {
        serde_json::from_str(&std::fs::read_to_string(&paths.meta).unwrap()).unwrap()
    }

    fn meta_session(paths: &crate::AutosavePaths) -> crate::SessionBase {
        meta_info(paths).session.expect("a format-3 meta names its session file")
    }

    fn file_len(p: &Path) -> u64 {
        std::fs::metadata(p).unwrap().len()
    }

    /// The world's extent in local blocks.
    fn extent(state: &AppState) -> (i32, i32) {
        let ws = read_ws(state);
        let w = ws.world.as_ref().unwrap();
        (w.w_chunks as i32 * 16, w.h_chunks as i32 * 16)
    }

    /// Deletes the top 4 layers holding anything in `rect` (a real `with_edit`); `fail` makes the
    /// edit return `Err` after writing them (so `EditView` rolls it back).
    fn edit_rect(state: &AppState, (x0, y0, x1, y1): (i32, i32, i32, i32), fail: bool) -> Result<(), String> {
        let mut ws = write_ws(state);
        let world = ws.world.as_ref().unwrap();
        let top = (x0..=x1)
            .flat_map(|x| (y0..=y1).map(move |y| (x, y)))
            .filter_map(|(x, y)| (0..world.num_bands as i32 * 16).rev().find(|&z| crate::read_block_abs(world, x, y, z) != 0))
            .max()
            .expect("the rect holds blocks");
        crate::with_edit(&mut ws, "delete", (x0, y0, x1, y1), |w| {
            crate::delete_blocks_inner(w, x0, y0, x1, y1, (top - 3).max(0), top, None);
            if fail { Err("boom".into()) } else { Ok(()) }
        })
        .map(|_| ())
    }

    /// A header writer (like `rename_world`): bytes 40..44 of the name.
    fn rename(state: &AppState, name: &[u8; 4]) {
        let mut ws = write_ws(state);
        ws.world.as_mut().unwrap().bytes[40..44].copy_from_slice(name);
        ws.dirty.mark_header();
    }

    /// A second edit that leaves the header to [`rename`]: the far corner, then a new name.
    fn edit2(state: &AppState) {
        let (w, h) = extent(state);
        edit_rect(state, (w - 24, h - 24, w - 1, h - 1), false).unwrap();
        rename(state, b"Tk02");
    }

    /// Ground truth for "owed": the chunks whose bytes differ between the live world and a fresh
    /// export of the user's `.emod` (the two share one layout: ords in step).
    fn changed_chunks(state: &AppState, src: &Path, dir: &Path) -> std::collections::BTreeSet<(i32, i32)> {
        let disk = export_of(src, dir);
        let ws = read_ws(state);
        let w = ws.world.as_ref().unwrap();
        let live = w.bytes.to_vec();
        w.chunk_map.keys().copied().filter(|&(x, y)| {
            let r = w.chunk_range(x, y).unwrap();
            live[r.0..r.1] != disk[r.0..r.1]
        }).collect()
    }

    fn owed_chunks(state: &AppState) -> std::collections::BTreeSet<(i32, i32)> {
        read_ws(state).dirty[Horizon::Disk].chunks.keys().copied().collect()
    }

    /// An arena tick writes a **format-3** meta naming the session file at exactly its committed
    /// state (length + last COMMIT, after the tick's own spill) and the user's `.emod`; no journal,
    /// no base image. Nothing edited → no meta; nothing new since the last meta → no rewrite; a
    /// session file outside the autosave dir (no app data at open) → no meta at all.
    #[test]
    fn arena_tick_writes_no_journal() {
        for cap in [0usize, usize::MAX] {
            let (dir, src) = scratch(&format!("n4b-tick-{cap}"), "f256-trailer.none.emod.gz");
            let paths = autosave_dir(&dir);
            let state = open_native(&src, cap);
            tick(&state, &paths);
            assert!(!paths.meta.exists(), "{cap}: nothing edited, nothing to recover: no meta");
            edit(&state);
            tick(&state, &paths);
            let info = meta_info(&paths);
            assert!(info.format == crate::AUTOSAVE_FORMAT_SESSION && info.base.is_none(), "{cap}: format 3, no format-2 base");
            let sb = info.session.unwrap();
            assert_eq!(sb.file, session_path(&state));
            assert_eq!(sb.user.as_ref().unwrap().path(), src.as_path());
            assert!(!paths.journal.exists() && !paths.base.exists(), "{cap}: no journal, no base image");
            let st = Store::open(&sb.file).unwrap();
            assert_eq!((st.truncation_point(), st.last_commit()), (sb.len, Some(sb.commit())), "{cap}: the meta names the session file's commit");
            assert_eq!(arena_stats(&state).pinned, 0, "{cap}: the tick spilled everything");
            {
                let ws = read_ws(&state);
                assert!(ws.dirty[Horizon::Journal].chunks.is_empty() && !ws.dirty[Horizon::Journal].header, "{cap}: the tick discharged");
                assert!(!ws.dirty[Horizon::Disk].chunks.is_empty(), "{cap}: still owed to the .emod");
                assert!(matches!(ws.autosave.as_ref().map(|l| (&l.base, l.journal_written)), Some((crate::AutosaveBase::Session(_), true))));
            }
            assert_eq!(status(&paths), Some(BaseStatus::Ok));
            std::fs::remove_file(&paths.meta).unwrap();
            tick(&state, &paths);
            assert!(!paths.meta.exists(), "{cap}: nothing new since the last meta: not rewritten");
            edit2(&state);
            tick(&state, &paths);
            assert!(meta_session(&paths).len > sb.len, "{cap}: a later tick names the later commit");
            crash(state);
            let _ = std::fs::remove_dir_all(&dir);
        }
        // Session file outside the autosave dir: the session works, the tick writes nothing.
        let (dir, src) = scratch("n4b-tick-elsewhere", "f64-basic.zlib.emod");
        let paths = autosave_dir(&dir);
        let mut open = crate::emod_native::open_native(&src, &dir.join("elsewhere"), std::process::id(), 0, None).unwrap();
        let mut ws = crate::WorldState::new();
        ws.world = Some(open.world);
        ws.emod = open.session.take();
        let state: AppState = std::sync::RwLock::new(ws);
        edit(&state);
        tick(&state, &paths);
        assert!(!paths.meta.exists());
        cleanup_native(state, &dir);
    }

    /// **C1**: the tick's session-file commit killed after any number of its bytes (prefix or
    /// zero-filled): no meta moves, and recovery is the previous tick's world exactly (the torn
    /// batch is cut), on the arena leg and the cap-0 leg.
    #[test]
    fn tick_killed_at_any_byte_recovers_the_previous_tick() {
        let name = "f256-trailer.none.emod.gz";
        for cap in [0usize, usize::MAX] {
            // The batch the killed tick would append.
            let (dir, src) = scratch(&format!("n4b-c1-ref-{cap}"), name);
            let paths = autosave_dir(&dir);
            let state = open_native(&src, cap);
            edit(&state);
            tick(&state, &paths);
            edit2(&state);
            crate::emod_native::SPILL_LOG.with(|l| l.borrow_mut().clear());
            tick(&state, &paths);
            let n = crate::emod_native::SPILL_LOG.with(|l| l.borrow().last().expect("the tick spilled").appended) as usize;
            crash(state);
            let _ = std::fs::remove_dir_all(&dir);

            let mut kills: Vec<usize> = (0..n).step_by((n / 12).max(1)).collect();
            kills.extend([1, n - 1]);
            for zero_fill in [false, true] {
                for &k in &kills {
                    let (dir, src) = scratch(&format!("n4b-c1-{cap}-{k}-{zero_fill}"), name);
                    let paths = autosave_dir(&dir);
                    let state = open_native(&src, cap);
                    edit(&state);
                    tick(&state, &paths);
                    let previous = live_bytes(&state);
                    let sb = meta_session(&paths);
                    edit2(&state);
                    crate::emod_native::SPILL_CRASH.with(|c| c.set(Some((k, zero_fill))));
                    let r = crate::autosave_world_inner(&state, &paths, None, None);
                    crate::emod_native::SPILL_CRASH.with(|c| c.set(None));
                    assert!(r.is_err(), "{cap}/{k}: the killed tick fails");
                    assert_eq!(meta_session(&paths), sb, "{cap}/{k}: the meta still names the previous tick");
                    let file = crash(state);
                    assert!(file_len(&file) > sb.len || (k == 0 && !zero_fill), "{cap}/{k}: the torn batch is on disk");
                    let (fresh, meta) = recover(&paths, &previous);
                    assert!(meta.native && meta.container == "emod");
                    assert_eq!(file_len(&file), sb.len, "{cap}/{k}: recovery cut the torn batch");
                    drop(fresh);
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
        }
    }

    /// **C2**: the tick's commit landed but its meta didn't (a spill with no meta after it): recovery
    /// is the previous tick, the extra batch is cut, and a later tick + recovery on the recovered
    /// session round-trips exactly.
    #[test]
    fn crash_between_session_commit_and_meta() {
        for cap in [0usize, usize::MAX] {
            let (dir, src) = scratch(&format!("n4b-c2-{cap}"), "f256-trailer.2batch.emod");
            let paths = autosave_dir(&dir);
            let state = open_native(&src, cap);
            edit(&state);
            tick(&state, &paths);
            let previous = live_bytes(&state);
            let sb = meta_session(&paths);
            edit2(&state);
            crate::emod_native::spill(write_ws(&state).world.as_mut().unwrap()).unwrap().expect("the commit lands");
            let file = crash(state);
            assert!(file_len(&file) > sb.len);
            let (fresh, _) = recover(&paths, &previous);
            assert_eq!(file_len(&file), sb.len, "{cap}: the uncovered batch is cut");
            edit2(&fresh);
            tick(&fresh, &paths);
            let later = live_bytes(&fresh);
            assert_ne!(later, previous);
            crash(fresh);
            let (again, meta) = recover(&paths, &later);
            assert!(meta.native, "{cap}: the second recovery is in place too");
            drop(again);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// **C5**: ⌘S writes the meta itself (save plan §3.1 step 2), naming the saved state. A crash
    /// after the save but before its re-base: the user file has our new commit (status `Copy`) and
    /// the diff is empty, so there's nothing to recover and the autosave is deleted. Killing the
    /// save's append instead: in place, owing exactly the columns the save was writing.
    #[test]
    fn crash_after_save_before_rebase_recovers_nothing() {
        let (dir, src) = scratch("n4b-c5-after", "f256-trailer.2batch.emod");
        let paths = autosave_dir(&dir);
        let state = open_native(&src, 0);
        edit(&state);
        tick(&state, &paths);
        let before = meta_session(&paths);
        edit2(&state);
        save_in_place_with(&state, &src, None, Some(&paths)).unwrap();
        let sb = meta_session(&paths);
        assert!(sb.len > before.len && sb.user == before.user, "the save moved the meta to the saved state");
        assert_eq!(status(&paths), Some(BaseStatus::Copy), "the user file holds our commit, past the meta's base");
        let file = crash(state);
        let fresh = blank();
        assert!(matches!(crate::load_autosave_outcome(&fresh, &paths).unwrap(), crate::Recovered::Nothing));
        assert!(read_ws(&fresh).world.is_none(), "nothing loaded");
        assert!(!paths.meta.exists() && !file.exists(), "the autosave and its session file are deleted");
        assert!(crate::autosave_info_at(&paths).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);

        let (dir, src) = scratch("n4b-c5-killed", "f256-trailer.2batch.emod");
        let paths = autosave_dir(&dir);
        let state = open_native(&src, 0);
        edit(&state);
        tick(&state, &paths);
        edit2(&state);
        let owed = changed_chunks(&state, &src, &dir);
        assert!(!owed.is_empty());
        TEST_CRASH.with(|c| c.set(Some((100, false))));
        assert!(save_in_place_with(&state, &src, None, Some(&paths)).is_err());
        TEST_CRASH.with(|c| c.set(None));
        let live = live_bytes(&state);
        crash(state);
        assert_eq!(status(&paths), Some(BaseStatus::Ok), "a torn tail of ours is not a new state");
        let (fresh, meta) = recover(&paths, &live);
        assert!(meta.native && meta.container == "emod", "in place");
        assert_eq!(owed_chunks(&fresh), owed, "owes exactly the columns the save was writing");
        assert!(read_ws(&fresh).dirty[Horizon::Disk].header, "and the renamed header");
        save_in_place(&fresh, &src, None).unwrap();
        assert!(export_of(&src, &dir) == live, "⌘S after recovery writes the recovered world");
        drop(fresh);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// After ⌘S (+ its re-base) and more edits, a crash recovers in place owing **exactly** the
    /// post-save edits: `Horizon::Disk` equals the chunks that differ from the saved file, and the
    /// header and trailer, unchanged since the save, aren't owed.
    #[test]
    fn arena_recovery_owed_set_is_exact() {
        for cap in [0usize, usize::MAX] {
            let (dir, src) = scratch(&format!("n4b-owed-{cap}"), "f256-trailer.none.emod.gz");
            let paths = autosave_dir(&dir);
            let state = open_native(&src, cap);
            edit(&state);
            tick(&state, &paths);
            let saved = save_in_place_with(&state, &src, None, Some(&paths)).unwrap();
            crate::rebase_after_save_inner(&state, &paths, &src, false, saved.seq);
            assert!(!paths.meta.exists() && session_path(&state).exists(), "{cap}: the re-base drops the meta, keeps the live file");
            let (w, h) = extent(&state);
            edit_rect(&state, (w - 24, h - 24, w - 1, h - 1), false).unwrap();
            tick(&state, &paths);
            let post = changed_chunks(&state, &src, &dir);
            assert!(!post.is_empty());
            assert_eq!(owed_chunks(&state), post, "{cap}: (sanity) the live session owes the post-save edits");
            let live = live_bytes(&state);
            crash(state);
            let (fresh, meta) = recover(&paths, &live);
            assert!(meta.native);
            assert_eq!(owed_chunks(&fresh), post, "{cap}: recovery owes exactly the post-save edits");
            let ws = read_ws(&fresh);
            assert!(!ws.dirty[Horizon::Disk].header && !ws.dirty[Horizon::Disk].trailer, "{cap}: header and trailer were saved");
            drop(ws);
            drop(fresh);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Eden CE compacted (or appended to) the user's file after the last tick: recovery is an
    /// unsaved copy equal to the ticked world: a **pathless native world** on the same session file
    /// (no `.emod` session, lineage kept with no user file), and the user's file is never written.
    /// It keeps autosaving format 3, and Save As `.emod` gives it a home (37.N4e).
    #[test]
    fn arena_recovery_after_emod_compacted_is_a_copy() {
        for compact in [true, false] {
            let (dir, src) = scratch(&format!("n4b-copy-{compact}"), "f256-trailer.2batch.emod");
            let paths = autosave_dir(&dir);
            let state = open_native(&src, 0);
            edit(&state);
            tick(&state, &paths);
            let ticked = live_bytes(&state);
            if compact {
                Store::open_rw(&src).unwrap().compact().unwrap();
            } else {
                emod_appends(&src);
            }
            let theirs = std::fs::read(&src).unwrap();
            assert_eq!(status(&paths), Some(if compact { BaseStatus::Changed } else { BaseStatus::Copy }));
            let file = crash(state);
            let (fresh, meta) = recover(&paths, &ticked);
            assert!(meta.container == "emod" && meta.native && meta.unsaved_copy, "a pathless native copy");
            {
                let ws = read_ws(&fresh);
                assert!(ws.emod.is_none() && ws.disk_image.is_none() && ws.temp_path.is_none());
                assert!(ws.dirty[Horizon::Disk].chunks.is_empty(), "nothing is owed to any file");
                assert_eq!(session_path(&fresh), file, "the copy runs on the recovered session file");
                assert!(matches!(ws.autosave.as_ref().map(|l| &l.base), Some(crate::AutosaveBase::Session(s)) if s.user.is_none()));
            }
            assert_eq!(std::fs::read(&src).unwrap(), theirs, "recovery never writes the .emod");
            assert!(file.exists());
            edit(&fresh);
            tick(&fresh, &paths);
            let info = meta_info(&paths);
            assert!(info.format == crate::AUTOSAVE_FORMAT_SESSION && info.session.is_some_and(|s| s.user.is_none() && s.file == file));
            // Save As `.emod`: the copy gets a home, the user's file is still untouched.
            let home = dir.join("home.emod");
            let live = live_bytes(&fresh);
            let seq = crate::emod_native::save_as_emod(&fresh, &home, None).unwrap();
            assert!(export_of(&home, &dir) == live, "the new file holds the recovered world");
            assert_eq!(std::fs::read(&src).unwrap(), theirs, "…and the old .emod is never written");
            assert!(read_ws(&fresh).emod.as_ref().is_some_and(|s| same_file(&s.path, &home) && s.native));
            assert!(read_ws(&fresh).dirty[Horizon::Disk].chunks.is_empty() && read_ws(&fresh).dirty.seq == seq);
            edit(&fresh);
            save_in_place(&fresh, &home, None).expect("⌘S now appends to the new file");
            assert!(export_of(&home, &dir) == live_bytes(&fresh));
            // `save_world`'s re-base: the meta goes, the live session file stays until the close.
            crate::rebase_after_save_inner(&fresh, &paths, &home, false, seq);
            assert!(!paths.meta.exists() && file.exists());
            cleanup_native(fresh, &dir);
        }
    }

    /// **37.N4e**: Save As `.emod` from a native session writes the live world (spilled and evicted
    /// or not) to a new `.emod`, leaves the old one byte-identical, adopts the new file as the
    /// session's (⌘S appends there, `Horizon::Disk` cleared), replaces an existing file at the name,
    /// and an edit made after the save stays owed to the new file.
    #[test]
    fn save_as_emod_writes_the_live_world_and_adopts_it() {
        for cap in [0usize, usize::MAX] {
            let (dir, src) = scratch(&format!("n4e-{cap}"), "f256-trailer.2batch.emod");
            let original = std::fs::read(&src).unwrap();
            let state = open_native(&src, cap);
            edit(&state);
            edit(&state);
            let live = live_bytes(&state);
            let home = dir.join("copy.emod");
            std::fs::write(&home, b"an older file").unwrap();
            let seq = crate::emod_native::save_as_emod(&state, &home, None).unwrap();
            assert!(export_of(&home, &dir) == live, "{cap}: the new .emod reopens as the live world");
            assert_eq!(std::fs::read(&src).unwrap(), original, "{cap}: the old .emod is untouched");
            assert!(!dir.join("copy.emod.savetmp").exists());
            {
                let ws = read_ws(&state);
                let s = ws.emod.as_ref().unwrap();
                assert!(same_file(&s.path, &home) && s.native && s.len == std::fs::metadata(&home).unwrap().len());
                assert!(ws.dirty[Horizon::Disk].chunks.is_empty() && !ws.dirty[Horizon::Disk].header && !ws.dirty[Horizon::Disk].trailer && ws.dirty.seq == seq);
            }
            // ⌘S into the old name is now refused as "not opened from that file"; into the new one it works.
            assert!(save_in_place(&state, &src, None).is_err());
            edit(&state);
            assert!(!read_ws(&state).dirty[Horizon::Disk].chunks.is_empty(), "{cap}: a later edit is owed to the new file");
            save_in_place(&state, &home, None).expect("⌘S on the adopted file");
            assert!(export_of(&home, &dir) == live_bytes(&state));
            assert_eq!(std::fs::read(&src).unwrap(), original);
            // Saving to the session file itself is refused.
            let sess = session_path(&state);
            assert!(crate::emod_native::save_as_emod(&state, &sess, None).is_err());
            cleanup_native(state, &dir);
        }
    }

    /// A re-base or a discard never deletes the live session's file; a discard after the session
    /// ended deletes the one the meta names; a meta naming anything that isn't one of our session
    /// files in the autosave dir is never followed.
    #[test]
    fn remove_autosave_files_keeps_the_live_session_file() {
        let (dir, src) = scratch("n4b-remove", "f64-basic.zlib.emod");
        let paths = autosave_dir(&dir);
        let state = open_native(&src, 0);
        let live = session_path(&state);
        edit(&state);
        tick(&state, &paths);
        crate::discard_autosave_inner(&state, &paths);
        assert!(!paths.meta.exists() && live.exists(), "discard keeps the live file");
        assert!(read_ws(&state).autosave.is_none());
        edit(&state);
        tick(&state, &paths);
        assert!(paths.meta.exists());
        let saved = save_in_place(&state, &src, None).unwrap();
        crate::rebase_after_save_inner(&state, &paths, &src, false, saved.seq);
        assert!(!paths.meta.exists() && live.exists(), "the re-base keeps the live file");
        assert!(matches!(read_ws(&state).autosave.as_ref().map(|l| (&l.base, l.journal_written)), Some((crate::AutosaveBase::Session(_), false))));
        edit(&state);
        tick(&state, &paths);
        assert_eq!(crash(state), live);
        assert!(live.exists(), "the meta names it: dropping the session keeps it");
        crate::discard_autosave_inner(&blank(), &paths);
        assert!(!paths.meta.exists() && !live.exists(), "discard deletes the file the meta named");

        // A tampered meta: never delete outside the autosave dir or a non-session name.
        let victim = dir.join("victim.emod");
        let inside = paths.meta.parent().unwrap().join("not-a-session.emod");
        for target in [&victim, &inside] {
            std::fs::write(target, b"keep me").unwrap();
            let sb = crate::SessionBase::new(target.to_path_buf(), None, None);
            crate::write_autosave_meta(&paths.meta, &crate::session_meta("w".into(), None, [0; 16], sb)).unwrap();
            crate::remove_autosave_files(&paths, None);
            assert!(target.exists() && !paths.meta.exists(), "{}: not followed", target.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **C11**: a format-2 `AutosaveBase::Emod` meta + journal (written by a staging-era build)
    /// still recovers, through the legacy re-export + replay, as a staged `.emod` session.
    #[test]
    fn legacy_emod_base_autosave_recovers() {
        let (dir, src) = scratch("n4b-c11", "f256-trailer.none.emod.gz");
        let paths = autosave_dir(&dir);
        let (state, temp) = open_session(&src);
        edit(&state);
        tick(&state, &paths);
        let info = meta_info(&paths);
        assert!(info.format == 2 && info.session.is_none() && matches!(info.base, Some(crate::AutosaveBase::Emod(_))));
        assert!(paths.journal.exists());
        assert_eq!(status(&paths), Some(BaseStatus::Ok));
        let (fresh, meta) = recover(&paths, &live_bytes(&state));
        assert!(meta.container == "emod" && !meta.native, "the legacy path: a staged session, not native");
        assert!(matches!(read_ws(&fresh).autosave.as_ref().map(|l| &l.base), Some(crate::AutosaveBase::Emod(_))));
        edit(&fresh);
        tick(&fresh, &paths);
        assert_eq!(meta_info(&paths).format, 2, "a recovered staged session keeps autosaving format 2");
        drop_recovered(fresh);
        cleanup(state, &temp, &dir);
    }

    /// **C12**: recovery killed right after truncating the session file (before the reopen and
    /// swap): the files stay, and recovering again gives the same world exactly. A recovery that
    /// fails later (the built world dropped before the swap) keeps the file too.
    #[test]
    fn recovery_killed_after_truncate() {
        let (dir, src) = scratch("n4b-c12", "f256-trailer.2batch.emod");
        let paths = autosave_dir(&dir);
        let state = open_native(&src, 0);
        edit(&state);
        tick(&state, &paths);
        let ticked = live_bytes(&state);
        let sb = meta_session(&paths);
        edit2(&state); // cap 0: spilled past the meta's length
        let file = crash(state);
        assert!(file_len(&file) > sb.len);
        crate::emod_native::RECOVERY_CRASH.with(|c| c.set(true));
        let e = crate::load_autosave_inner(&blank(), &paths).err().expect("recovery must refuse");
        assert!(e.contains("test crash"), "{e}");
        assert!(paths.meta.exists() && file.exists(), "a killed recovery keeps the autosave");
        assert_eq!(file_len(&file), sb.len, "it had truncated");
        let (fresh, _) = recover(&paths, &ticked);
        drop(fresh);
        let (fresh, _) = recover(&paths, &ticked);
        drop(fresh);
        // A meta naming anything but one of our session files is never opened (or truncated).
        let other = paths.meta.parent().unwrap().join("autosave.base.eden");
        std::fs::write(&other, b"not a session file").unwrap();
        let good = std::fs::read_to_string(&paths.meta).unwrap();
        let sb_other = crate::SessionBase { file: other.clone(), ..sb.clone() };
        crate::write_autosave_meta(&paths.meta, &crate::session_meta("w".into(), None, [0; 16], sb_other)).unwrap();
        assert!(crate::load_autosave_inner(&blank(), &paths).err().expect("refused").contains("damaged"));
        assert_eq!(std::fs::read(&other).unwrap(), b"not a session file", "never truncated");
        std::fs::write(&paths.meta, good).unwrap();
        // A damaged autosave (the file shorter than the meta says) refuses and keeps the files.
        let f = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
        f.set_len(sb.len - 1).unwrap();
        drop(f);
        let e = crate::load_autosave_inner(&blank(), &paths).err().expect("recovery must refuse");
        assert!(e.contains("damaged") && e.contains("kept"), "{e}");
        assert!(paths.meta.exists() && file.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 27.0b: SIGN_TRAILER ────────────────────────────────────────────────────────────────

    fn image(state: &AppState) -> Vec<u8> {
        let ws = read_ws(state);
        let i = ws.world.as_ref().unwrap().file_image().expect(".eden image");
        [i.head, &i.tail].concat()
    }

    /// A touched trailer is saved as `SIGN_TRAILER` (and reopens as the world's trailer), the
    /// session's export length follows it, an autosave on that Emod base recovers with the new
    /// length, and an emptied trailer removes the record.
    #[test]
    fn save_in_place_writes_sign_trailer() {
        use eden_format::eden::trailer::Pos;
        let (dir, src) = scratch("signtrailer", "f64-basic.zlib.emod");
        let (state, temp) = open_session(&src);
        let tail = {
            let mut ws = write_ws(&state);
            let w = ws.world.as_mut().unwrap();
            assert!(w.trailer_bytes().is_empty(), "the fixture has no trailer");
            let p = Pos::new(w.min_x * 16 + 2, w.min_y * 16 + 2, 10);
            w.trailer.add_sign(p, 3, 2, 1, b"hello").unwrap();
            ws.dirty.mark_trailer();
            ws.world.as_ref().unwrap().trailer_bytes()
        };
        let saved = save_in_place(&state, &src, None).unwrap();
        assert!(saved.trailer && saved.columns == 0, "a trailer-only save appends just SIGN_TRAILER");
        {
            let ws = read_ws(&state);
            assert!(!ws.dirty[Horizon::Disk].trailer);
            let w = ws.world.as_ref().unwrap();
            assert_eq!(ws.emod.as_ref().unwrap().export_len, w.trailer_start + tail.len() as u64);
        }
        let again = save_in_place(&state, &src, None).unwrap();
        assert_eq!(again.appended, 0, "nothing owed: nothing written");
        let temp2 = dir.join("reopen.eden");
        let session = stage_emod(&src, &temp2).unwrap();
        let reopened = parse_file(&temp2);
        assert_eq!(reopened.trailer_bytes(), tail);
        assert_eq!(reopened.trailer.signs()[0].text(), b"hello");
        assert_eq!(session.export_len, read_ws(&state).emod.as_ref().unwrap().export_len);
        drop(reopened);

        // Autosave on the Emod base: its export is now longer than the temp, and recovery agrees.
        let paths = autosave_dir(&dir);
        edit(&state);
        tick(&state, &paths);
        assert!(matches!(meta_base(&paths), crate::AutosaveBase::Emod(_)));
        let fresh: AppState = std::sync::RwLock::new(crate::WorldState::new());
        crate::load_autosave_inner(&fresh, &paths).expect("recovery onto the longer export");
        assert_eq!(image(&fresh), image(&state), "the recovered world is the ticked one");
        drop_recovered(fresh);

        // Empty the trailer: the record goes away.
        {
            let mut ws = write_ws(&state);
            ws.world.as_mut().unwrap().trailer.remove_sign(0).unwrap();
            ws.dirty.mark_trailer();
        }
        assert!(save_in_place(&state, &src, None).unwrap().trailer);
        let temp3 = dir.join("reopen2.eden");
        stage_emod(&src, &temp3).unwrap();
        assert!(parse_file(&temp3).trailer_bytes().is_empty(), "an empty SIGN_TRAILER = no trailer");
        cleanup(state, &temp, &dir);
    }

    // ── 45.4 (audit A-1): a store holding a key Eden can't address ─────────────────────────────

    /// Appends one committed batch to `src` with two columns no Eden or Emod build ever writes:
    /// `(0, 0)` (`twoToOne` key 0) and `(40000, 2)` (past 15 bits), terrain in band 0. They take
    /// the two highest ords, so `(40000, 2)` would be the export's **last** directory row.
    fn add_unaddressable_columns(src: &Path) {
        let mut s = Store::open_rw(src).unwrap();
        let mut col = vec![0u8; s.column_len()];
        col[..emod::BAND / 2].fill(3);
        s.begin_batch();
        s.put_column_unaddressable(0, 0, &col).unwrap();
        s.put_column_unaddressable(40000, 2, &col).unwrap();
        s.commit().unwrap();
    }

    /// The store's newest `CREATURES` and `SIGN_TRAILER` (an absent trailer reads as empty).
    fn creatures_and_trailer(p: &Path) -> (Vec<u8>, Vec<u8>) {
        let mut s = Store::open(p).unwrap();
        (s.read_record(RecordType::Creatures).unwrap().1, s.read_record(RecordType::SignTrailer).unwrap().1)
    }

    /// A-1: the export leaves both columns out and notes each as damage, so the world opens as if
    /// they weren't there (staged and native), and ⌘S anchors the creature block on the export's
    /// layout: before 45.4 it read the last slot's terrain as creatures and wrote it as a
    /// `CREATURES` record, and the native spill also re-read the `(40000, 2)` row as trailer and
    /// wrote that as `SIGN_TRAILER`. The store keeps both records (`verify` still reports them).
    #[test]
    fn unaddressable_columns_are_left_out_and_saves_keep_creatures_and_trailer() {
        let name = "f256-trailer.none.emod.gz";
        for native in [false, true] {
            let tag = if native { "a1-native" } else { "a1-staged" };
            let (dir, src) = scratch(tag, name);
            let clean = export_of(&src, &dir);
            add_unaddressable_columns(&src);
            let orig = creatures_and_trailer(&src);
            assert!(!orig.1.is_empty(), "the fixture has a sign trailer");
            let (state, temp) = if native { (open_native(&src, usize::MAX), None) } else {
                let (st, t) = open_session(&src);
                (st, Some(t))
            };
            {
                let ws = read_ws(&state);
                let damage = &ws.emod.as_ref().unwrap().damage;
                for k in ["(0,0)", "(40000,2)"] {
                    assert!(damage.iter().any(|d| d.contains(k)), "{tag}: {k} is reported: {damage:?}");
                }
                let w = ws.world.as_ref().unwrap();
                assert!(w.bytes.to_vec() == clean, "{tag}: the world is the export without those columns");
                assert!(!w.chunk_map.contains_key(&(0, 0)), "{tag}: (0,0) has no slot");
            }
            edit(&state);
            let saved = save_in_place(&state, &src, None).unwrap();
            assert!(saved.columns > 0 && !saved.creatures && !saved.trailer, "{tag}: {saved:?}");
            assert_eq!(creatures_and_trailer(&src), orig, "{tag}: CREATURES and SIGN_TRAILER untouched");
            if native {
                // The spill compares the singletons unconditionally and writes the session file.
                assert_eq!(creatures_and_trailer(&session_path(&state)), orig, "{tag}: and in the session file");
            }
            let errs = Store::open(&src).unwrap().verify().unwrap();
            assert_eq!(errs.len(), 2, "{tag}: only the two keys are invalid: {errs:?}");
            assert!(errs.iter().all(|e| e.contains("unaddressable")), "{tag}: {errs:?}");
            assert!(export_of(&src, &dir) == live_bytes(&state), "{tag}: the saved file reopens as the live world");
            if native {
                cleanup_native(state, &dir);
            } else {
                cleanup(state, &temp.unwrap(), &dir);
            }
        }
    }
}
