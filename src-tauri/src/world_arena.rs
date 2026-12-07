//! `ColumnArena`: the lazy column arena behind `WorldBytes::Arena` (ROADMAP-EDIT 37.N2b; plan
//! `TEST WORLDS/emod-native-plan-2026-11-18.md` §3.2, §3.4, §3.5).
//!
//! An `.emod` world served as if it were today's staged own-format `.eden` export, without the
//! export. The **logical** image is exactly `export_own`'s layout, so every byte offset (chunk
//! map, undo deltas, dirty spans, the 26.5 save) is what staging produces:
//!
//! ```text
//! logical:   [ header 192 | slot 0 | slot 1 | … | slot n−1 | tail (creatures | directory | trailer) ]
//!                eager      lazy, `stride` = bands × 8192 each           eager
//! ```
//!
//! The **physical** backing is one reserved, uncommitted anonymous range in which every region
//! starts on a page and every slot is `stride` rounded up to a page (`pstride`). That is the
//! plan's "page-aligned slots", done by mapping rather than by offsetting the reservation: since a
//! range never crosses a region (the region rule, `world_bytes.rs`), logical → physical is a
//! per-region offset, and a slot can be decommitted without touching a neighbour on any page size.
//!
//! - **Decode on first touch** (`&self`, any thread): `ensure` runs the slot's `OnceLock` init,
//!   which commits the slot (Windows only) and writes **only the set bands** of the newest
//!   decodable version (`ColumnIndex::decode_sparse`, with this thread's `Codecs`). Air bands are
//!   never written, so they stay untouched zero pages and cost no RAM.
//! - **Accounting** (`resident`) counts committed **pages**: the pages a slot's set bands cover
//!   (plus, for a written slot, the pages its `&mut` ranges cover), at the OS page size. On
//!   Windows the per-slot commit charge is tracked separately (`commit_charge`); it is not RAM and
//!   not counted against the cap.
//! - **Eviction** (`&mut self` only): CLOCK over ready, unpinned slots (`evict_to`), or all of
//!   them (`evict_all`, the cap-0 test leg). Decommit, then the slot is not ready again.
//! - **Pinning** (invariant E, §3.4): every `&mut` access to a slot pins it; a pinned slot is never
//!   evicted. Only a spill unpins (37.N3, `adopt_spill`): the session file then holds the slot's
//!   bytes as its newest version, so decoding it again gives them back.
//! - **Hint** (invariant H, §3.4): `mask_top_band` answers `top_band_hint` for an unpinned slot
//!   from the index masks with no decode.
//!
//! No policy lives here: the cap is whatever the constructor or `set_cap` says, `usize::MAX` meaning
//! none, and nothing evicts on its own. The safe points that spill and evict live in
//! `emod_native` (37.N3 / N5b: `safe_point`, `mid_edit`, `arena_trim`, the trimmer thread); the caps
//! come from the memory preset (`set_world_cache_budget`).
//!
//! ## Soundness (why `unsafe impl Send + Sync` holds)
//!
//! The arena owns a raw reservation, so the compiler can't check aliasing. These rules do:
//! - **S1:** no reference ever covers more than one region (`locate` panics on a crossing range,
//!   and there is no `Deref` to a whole image).
//! - **S2:** a slot's bytes are written only inside its own `OnceLock` init (one writer; every
//!   other thread waits in `get_or_init` and reads only after it returns, which is a
//!   happens-before edge) or through `&mut self` (`slice_mut`, eviction). The eager regions are
//!   written only at construction or through `&mut self`.
//! - **S3:** eviction and decommit take `&mut self`, so the borrow checker proves no slice of the
//!   arena is alive while pages go away.
//! - **S4:** the reservation is released in `Drop`, which runs after every borrow has ended.
//!
//! With those, a `&ColumnArena` shared across rayon threads only ever produces shared slices of
//! initialised memory nobody is writing, and `&mut` access is exclusive as usual.

// The open path is production code since 37.N2c, edits / spill / safe point 1 since 37.N3; what has no
// caller yet is the readout (`stats`, `damage_seq`, N5c). Drop this when it lands.
#![cfg_attr(not(test), allow(dead_code))]

use std::cell::RefCell;
use std::ops::{Deref, Range};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use eden_format::emod::{Codecs, ColumnIndex, ReadStatus, BAND, EDEN_HEADER_LEN};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as sys;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as sys;

/// The `.eden` header region: `[0, 192)`.
pub(crate) const HEADER_LEN: usize = EDEN_HEADER_LEN;

/// What a slot decodes from: the snapshot's bytes and the index the store built from them
/// (`Store::column_index`). Shared (`Arc`) so a background pass can decode from it too (invariant
/// D, the verify pass below) without touching the arena. It also owns the **damage log**, so a
/// column found damaged by a first-touch decode and again by the verify pass is reported once.
pub(crate) struct ArenaSource {
    file: Box<dyn Deref<Target = [u8]> + Send + Sync>,
    index: ColumnIndex,
    /// Shared by every generation of the source (a spill swaps in a successor, 37.N3), so a verify
    /// pass still reading an older generation reports into the same log.
    damage: Arc<DamageShared>,
}

#[derive(Default)]
struct DamageShared {
    log: Mutex<DamageLog>,
    seq: AtomicU64,
}

#[derive(Default)]
struct DamageLog {
    notes: Vec<String>,
    /// Columns already noted (a column is damaged at most once per session).
    columns: std::collections::HashSet<(i32, i32)>,
}

/// What a verify pass found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct VerifyOutcome {
    pub(crate) checked: usize,
    /// Columns whose status was not `Ok` (all of them are now in the damage log).
    pub(crate) damaged: usize,
    /// Stopped early because `cancel` was set.
    pub(crate) cancelled: bool,
}

/// The one-line damage note for a column read, or `None` when it read clean.
fn column_note(x: i32, z: i32, status: ReadStatus) -> Option<String> {
    match status {
        ReadStatus::Ok => None,
        ReadStatus::Fallback => Some(format!("COLUMN ({x},{z}): newest version does not decode; an older one is shown")),
        ReadStatus::AirDamaged => Some(format!("COLUMN ({x},{z}): no version decodes; shown as air")),
        ReadStatus::Absent => Some(format!("COLUMN ({x},{z}): not in the index; shown as air")),
    }
}

impl ArenaSource {
    /// `file` is the snapshot's bytes (a read-only `Mmap` in production, a `Vec` in tests); `index`
    /// must come from a `Store` that scanned that same file.
    pub(crate) fn new(file: impl Deref<Target = [u8]> + Send + Sync + 'static, index: ColumnIndex) -> ArenaSource {
        ArenaSource { file: Box::new(file), index, damage: Arc::default() }
    }

    /// The next generation after a spill (37.N3): the session file remapped over its new commit
    /// and the index rebuilt from the store, **sharing this one's damage log**.
    pub(crate) fn successor(&self, file: impl Deref<Target = [u8]> + Send + Sync + 'static, index: ColumnIndex) -> ArenaSource {
        ArenaSource { file: Box::new(file), index, damage: self.damage.clone() }
    }

    /// The snapshot's bytes.
    pub(crate) fn file(&self) -> &[u8] {
        &self.file
    }

    pub(crate) fn index(&self) -> &ColumnIndex {
        &self.index
    }

    /// Notes a free-form damage line (singleton records at open).
    pub(crate) fn note_damage(&self, msg: String) {
        self.damage.log.lock().unwrap_or_else(|e| e.into_inner()).notes.push(msg);
        self.damage.seq.fetch_add(1, Relaxed);
    }

    /// Notes column `(x, z)` as damaged unless it already was. `status == Ok` notes nothing.
    fn note_column(&self, x: i32, z: i32, status: ReadStatus) -> bool {
        let Some(msg) = column_note(x, z, status) else { return false };
        let mut log = self.damage.log.lock().unwrap_or_else(|e| e.into_inner());
        if !log.columns.insert((x, z)) {
            return false;
        }
        log.notes.push(msg);
        drop(log);
        self.damage.seq.fetch_add(1, Relaxed);
        true
    }

    /// Damage found so far (open-time singletons, first-touch decodes, the verify pass), oldest
    /// first.
    pub(crate) fn damage(&self) -> Vec<String> {
        self.damage.log.lock().unwrap_or_else(|e| e.into_inner()).notes.clone()
    }

    /// Bumps once per damage note, so a banner can tell something new was found.
    pub(crate) fn damage_seq(&self) -> u64 {
        self.damage.seq.load(Relaxed)
    }

    /// **Invariant D: the verify pass.** Decodes every live column once, **into a per-thread
    /// scratch, never into an arena** (it reads only this source), so damage that lazy decoding
    /// would only find when a column is first touched is reported at open. Takes no lock and
    /// touches no `LoadedWorld`; runs on `threads` workers of its own pool (the caller picks half
    /// the cores, so the first tiles win the CPU). Stops between batches once `cancel` is set.
    /// Findings are noted in batch order, so the log is deterministic.
    pub(crate) fn verify(&self, cancel: &AtomicBool, threads: usize) -> VerifyOutcome {
        use rayon::prelude::*;
        let cols: Vec<(i32, i32)> = self.index.columns().map(|c| (c.x, c.z)).collect();
        let work = |cols: &[(i32, i32)]| -> Vec<Option<Vec<(i32, i32, ReadStatus)>>> {
            cols.par_chunks(256)
                .map_init(Codecs::new, |codecs, batch| {
                    if cancel.load(Relaxed) {
                        return None;
                    }
                    let bad: Vec<_> = batch
                        .iter()
                        .filter_map(|&(x, z)| {
                            let (st, _) = self.index.decode_sparse(&self.file, x, z, codecs, |_, _| {});
                            (st != ReadStatus::Ok).then_some((x, z, st))
                        })
                        .collect();
                    Some(bad)
                })
                .collect()
        };
        let batches = match rayon::ThreadPoolBuilder::new().num_threads(threads.max(1)).thread_name(|i| format!("emod-verify-{i}")).build() {
            Ok(pool) => pool.install(|| work(&cols)),
            Err(_) => work(&cols), // no pool: the global one, still off-lock
        };
        let mut out = VerifyOutcome::default();
        for b in batches {
            match b {
                None => out.cancelled = true,
                Some(bad) => {
                    for (x, z, st) in bad {
                        out.damaged += self.note_column(x, z, st) as usize;
                    }
                }
            }
        }
        out.checked = if out.cancelled { 0 } else { cols.len() };
        out
    }
}

/// The eager regions and the slot order of the logical image, as `export_own` lays them out
/// (37.N2c builds this from the index; tests take it from a real export).
pub(crate) struct ArenaLayout {
    /// The export's header (with its `dir_off` and `GENERATOR` mirror fix-ups).
    pub(crate) header: [u8; HEADER_LEN],
    /// Column keys `(x, z)` in slot order (ascending ord): slot *i* is at `192 + i × stride`.
    pub(crate) slots: Vec<(i32, i32)>,
    /// Everything after the last slot: creatures, directory, trailer.
    pub(crate) tail: Vec<u8>,
}

/// What a decoded slot holds, for accounting and the hint.
#[derive(Clone, Copy, Debug)]
struct Decoded {
    /// Pages of the slot that may be committed (bit *k* = page *k* of the slot). Set from the
    /// decoded mask; widened by every `&mut` range.
    pages: u64,
    /// The band mask that actually decoded (0 for air / damage).
    mask: u16,
}

struct SlotState {
    /// `Some` once decoded. Set by `ensure` (`&self`, one writer), cleared by eviction (`&mut`).
    ready: OnceLock<Decoded>,
    /// The CLOCK bit: set on every access, cleared by a passing hand.
    referenced: AtomicBool,
    /// Evicted at least once: its next decode is a re-decode (the cap's real cost, 37.N5c).
    evicted_before: AtomicBool,
    /// Written since the snapshot (invariant E): never evicted. Changed only through `&mut`.
    pinned: bool,
}

/// Counters for the memory readout (37.N5c).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ArenaStats {
    /// Committed bytes of decoded slots, pinned included (page-accurate).
    pub(crate) resident: usize,
    /// The part of `resident` that is pinned.
    pub(crate) pinned: usize,
    /// Windows: `pstride` × committed slots (commit charge, not RAM). 0 elsewhere.
    pub(crate) commit_charge: usize,
    pub(crate) cap: usize,
    pub(crate) ready_slots: usize,
    pub(crate) decodes: u64,
    /// First touches of a slot evicted before (37.N5c).
    pub(crate) redecodes: u64,
    pub(crate) resident_peak: usize,
    pub(crate) slots_pinned: usize,
    pub(crate) slots_total: usize,
    /// Columns decoded through a transient scratch (`decode_into`), not into the arena (37.N5a).
    pub(crate) transient_decodes: u64,
    pub(crate) evictions: u64,
    /// Spills adopted (37.N3).
    pub(crate) spills: u64,
}

pub(crate) struct ColumnArena {
    /// Start of the reservation (= the header page).
    base: NonNull<u8>,
    reserved: usize,
    page: usize,
    /// Logical image length (= the export's length).
    len: usize,
    bands: usize,
    /// Logical bytes per slot (`bands × 8192`).
    stride: usize,
    /// Physical bytes per slot (`stride` rounded up to a page).
    pstride: usize,
    /// Physical offset of slot 0.
    slots_phys: usize,
    /// Logical / physical start of the tail.
    tail_start: usize,
    tail_phys: usize,
    keys: Box<[(i32, i32)]>,
    slots: Box<[SlotState]>,
    source: Arc<ArenaSource>,
    resident: AtomicUsize,
    ready_slots: AtomicUsize,
    commit_charge: AtomicUsize,
    decodes: AtomicU64,
    /// Decodes of a slot evicted before (37.N5c).
    redecodes: AtomicU64,
    /// High-water mark of `resident` (37.N5c).
    resident_peak: AtomicUsize,
    /// `decode_into` calls: columns read through a transient scratch, never into a slot (37.N5a).
    transient_decodes: AtomicU64,
    pinned_bytes: usize,
    /// The pinned slots, in pin order (37.N3: what a spill encodes, without walking every slot).
    pinned_list: Vec<u32>,
    evictions: u64,
    spills: u64,
    cap: usize,
    /// The CLOCK hand.
    hand: usize,
}

// SAFETY: see the module doc, rules S1–S4. Everything else in the struct is `Send + Sync` already.
unsafe impl Send for ColumnArena {}
unsafe impl Sync for ColumnArena {}

thread_local! {
    /// One codec context per thread: `decode_sparse` is pure apart from this scratch.
    static CODECS: RefCell<Codecs> = RefCell::new(Codecs::new());
}

#[inline]
fn round_up(n: usize, to: usize) -> Option<usize> {
    n.checked_add(to - 1).map(|v| v / to * to)
}

/// Bit set of the pages `[lo, hi)` touches inside a slot (`hi > lo`).
#[inline]
fn pages_of_range(lo: usize, hi: usize, page: usize) -> u64 {
    let first = lo / page;
    let last = (hi - 1) / page;
    let n = last - first + 1;
    let run = if n >= 64 { u64::MAX } else { (1u64 << n) - 1 };
    run << first
}

/// Bit set of the pages a band mask's set bands cover.
fn pages_of_mask(mask: u16, page: usize) -> u64 {
    (0..16).filter(|b| mask >> b & 1 != 0).fold(0, |acc, b| acc | pages_of_range(b * BAND, (b + 1) * BAND, page))
}

/// Topmost set band of `mask`, 0 for none (the same "nothing" answer as `scan_top_band`).
#[inline]
pub(crate) fn top_band(mask: u16) -> usize {
    if mask == 0 { 0 } else { 15 - mask.leading_zeros() as usize }
}

/// Zeroes a slot again if its decode unwinds half-way, so a retry never sees stray bytes in a
/// band it doesn't write (the decode relies on a zero slot).
struct ZeroOnUnwind {
    p: *mut u8,
    len: usize,
}

impl Drop for ZeroOnUnwind {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // SAFETY: the slot isn't ready, so nothing references it (S2).
            unsafe { sys::decommit(self.p, self.len) };
        }
    }
}

impl ColumnArena {
    /// Reserve the image and write its eager regions. Nothing is decoded and `resident` is 0.
    pub(crate) fn new(layout: ArenaLayout, source: Arc<ArenaSource>, cap: usize) -> Result<ColumnArena, String> {
        let page = sys::page_size();
        let bands = source.index.bands() as usize;
        let stride = source.index.column_len();
        if !(1..=16).contains(&bands) || stride != bands * BAND {
            return Err(format!("arena: unsupported band count {bands}"));
        }
        let pstride = round_up(stride, page).ok_or("arena: stride overflow")?;
        if pstride / page > 64 {
            return Err(format!("arena: a {stride} B slot is more than 64 pages of {page} B"));
        }
        let n = layout.slots.len();
        let overflow = || "arena: the image does not fit the address space".to_string();
        let slots_phys = round_up(HEADER_LEN, page).ok_or_else(overflow)?;
        let slot_bytes = n.checked_mul(stride).ok_or_else(overflow)?;
        let tail_start = HEADER_LEN.checked_add(slot_bytes).ok_or_else(overflow)?;
        let len = tail_start.checked_add(layout.tail.len()).ok_or_else(overflow)?;
        let tail_phys = n.checked_mul(pstride).and_then(|s| s.checked_add(slots_phys)).ok_or_else(overflow)?;
        let reserved = round_up(layout.tail.len().max(1), page)
            .and_then(|t| t.checked_add(tail_phys))
            .ok_or_else(overflow)?;

        let base = sys::reserve(reserved)?;
        let arena = ColumnArena {
            base,
            reserved,
            page,
            len,
            bands,
            stride,
            pstride,
            slots_phys,
            tail_start,
            tail_phys,
            keys: layout.slots.into_boxed_slice(),
            slots: (0..n)
                .map(|_| SlotState { ready: OnceLock::new(), referenced: AtomicBool::new(false), evicted_before: AtomicBool::new(false), pinned: false })
                .collect(),
            source,
            resident: AtomicUsize::new(0),
            ready_slots: AtomicUsize::new(0),
            commit_charge: AtomicUsize::new(0),
            decodes: AtomicU64::new(0),
            redecodes: AtomicU64::new(0),
            resident_peak: AtomicUsize::new(0),
            transient_decodes: AtomicU64::new(0),
            pinned_bytes: 0,
            pinned_list: Vec::new(),
            evictions: 0,
            spills: 0,
            cap,
            hand: 0,
        };
        // The eager regions: committed once, never evicted. Not counted in `resident` (they are
        // fixed overhead, like the index; plan P3 §4.1).
        let p = arena.base.as_ptr();
        let tail_len = round_up(layout.tail.len().max(1), page).ok_or_else(overflow)?;
        // SAFETY: both ranges lie inside the fresh reservation, which nothing references yet.
        unsafe {
            if !sys::commit(p, slots_phys) || !sys::commit(p.add(tail_phys), tail_len) {
                return Err("arena: could not commit the header and tail".into());
            }
            std::ptr::copy_nonoverlapping(layout.header.as_ptr(), p, HEADER_LEN);
            std::ptr::copy_nonoverlapping(layout.tail.as_ptr(), p.add(tail_phys), layout.tail.len());
        }
        Ok(arena)
    }

    /// Logical image length.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Physical offset of the start of `r` and, for a slot, `(slot, offset in slot)`. Panics like
    /// an out-of-bounds slice when `r` is out of bounds or crosses a region boundary (S1).
    #[inline]
    fn locate(&self, r: &Range<usize>) -> (usize, Option<(usize, usize)>) {
        if r.start > r.end || r.end > self.len {
            panic!("range {r:?} out of bounds for an arena image of length {}", self.len);
        }
        if r.end <= HEADER_LEN {
            return (r.start, None);
        }
        if r.start >= self.tail_start {
            return (self.tail_phys + (r.start - self.tail_start), None);
        }
        if r.start < HEADER_LEN {
            panic!("range {r:?} crosses from the header into slot 0 (arena region rule)");
        }
        let rel = r.start - HEADER_LEN;
        let (i, off) = (rel / self.stride, rel % self.stride);
        if r.end - r.start > self.stride - off {
            panic!("range {r:?} crosses out of slot {i} (arena region rule: one chunk per slice)");
        }
        (self.slots_phys + i * self.pstride + off, Some((i, off)))
    }

    #[inline]
    fn slot_ptr(&self, i: usize) -> *mut u8 {
        // SAFETY: slot `i` lies inside the reservation (`i < n`, checked by the caller's index).
        unsafe { self.base.as_ptr().add(self.slots_phys + i * self.pstride) }
    }

    /// Decode slot `i` if it isn't yet; any thread, any number at once (one decodes, the rest
    /// wait).
    #[inline]
    fn ensure(&self, i: usize) -> Decoded {
        let s = &self.slots[i];
        let d = match s.ready.get() {
            Some(d) => *d,
            None => *s.ready.get_or_init(|| {
                if s.evicted_before.load(Relaxed) {
                    self.redecodes.fetch_add(1, Relaxed);
                }
                self.decode_slot(i)
            }),
        };
        if !s.referenced.load(Relaxed) {
            s.referenced.store(true, Relaxed);
        }
        d
    }

    /// The `OnceLock` init: commit (Windows), write the set bands of the newest decodable version
    /// onto the zero slot, account the pages. Damage is noted, never fatal: the column reads as
    /// air (or as an older version), as `export_own` and `Store::read_column` do.
    fn decode_slot(&self, i: usize) -> Decoded {
        let p = self.slot_ptr(i);
        if sys::EXPLICIT_COMMIT {
            // SAFETY: the slot is inside the reservation and not ready, so unreferenced (S2).
            if !unsafe { sys::commit(p, self.pstride) } {
                panic!("out of memory: could not commit a {} B world column", self.pstride);
            }
        }
        let guard = ZeroOnUnwind { p, len: self.pstride };
        let (x, z) = self.keys[i];
        let bands = self.bands;
        let src = &*self.source;
        let (status, mask) = CODECS.with(|c| {
            src.index.decode_sparse(&src.file, x, z, &mut c.borrow_mut(), |b, band| {
                // `decode_sparse` only puts bands below the world's height, each one band long.
                if b < bands && band.len() == BAND {
                    // SAFETY: inside slot `i`, which this init alone writes (S2).
                    unsafe { std::ptr::copy_nonoverlapping(band.as_ptr(), p.add(b * BAND), BAND) };
                }
            })
        });
        std::mem::forget(guard);
        if sys::EXPLICIT_COMMIT {
            self.commit_charge.fetch_add(self.pstride, Relaxed);
        }
        // Damage is noted, never fatal. A fallback keeps the older version's mask; an air-damaged or
        // absent column reads as air (mask 0).
        src.note_column(x, z, status);
        let mask = match status {
            ReadStatus::Ok | ReadStatus::Fallback => mask,
            ReadStatus::AirDamaged | ReadStatus::Absent => 0,
        };
        let pages = pages_of_mask(mask, self.page);
        let now = self.resident.fetch_add(pages.count_ones() as usize * self.page, Relaxed) + pages.count_ones() as usize * self.page;
        self.resident_peak.fetch_max(now, Relaxed);
        self.ready_slots.fetch_add(1, Relaxed);
        self.decodes.fetch_add(1, Relaxed);
        Decoded { pages, mask }
    }

    /// A shared slice of `r` (decoding its slot first). Panics on a crossing range (S1).
    #[inline]
    pub(crate) fn slice(&self, r: Range<usize>) -> &[u8] {
        let (phys, slot) = self.locate(&r);
        if let Some((i, _)) = slot {
            self.ensure(i);
        }
        // SAFETY: `r` lies in one region (S1); a slot region is decoded (initialised, and on
        // Windows committed); nothing writes it while `&self` is borrowed (S2).
        unsafe { std::slice::from_raw_parts(self.base.as_ptr().add(phys), r.end - r.start) }
    }

    /// A mutable slice of `r`. A slot is decoded first and **pinned** (invariant E), and the pages
    /// `r` covers join its accounting (a write may commit them).
    #[inline]
    pub(crate) fn slice_mut(&mut self, r: Range<usize>) -> &mut [u8] {
        let (phys, slot) = self.locate(&r);
        if let Some((i, off)) = slot {
            self.ensure(i);
            if r.end > r.start {
                self.pin(i, off, off + (r.end - r.start));
            }
        }
        // SAFETY: as `slice`, and `&mut self` makes the borrow exclusive.
        unsafe { std::slice::from_raw_parts_mut(self.base.as_ptr().add(phys), r.end - r.start) }
    }

    /// Pin ready slot `i` and add the pages of `[lo, hi)` (slot-relative) to its accounting.
    fn pin(&mut self, i: usize, lo: usize, hi: usize) {
        let page = self.page;
        let add = pages_of_range(lo, hi, page);
        let s = &mut self.slots[i];
        let d = s.ready.get_mut().expect("pin: slot was just ensured");
        let before = d.pages;
        d.pages |= add;
        let new = (d.pages & !before).count_ones() as usize * page;
        let r = self.resident.get_mut();
        *r += new;
        let now = *r;
        let peak = self.resident_peak.get_mut();
        *peak = (*peak).max(now); // pinning grows residency too (A-11)
        if s.pinned {
            self.pinned_bytes += new;
        } else {
            s.pinned = true;
            self.pinned_bytes += d.pages.count_ones() as usize * page;
            self.pinned_list.push(i as u32);
        }
    }

    /// The pinned slots, in pin order: what a spill encodes (37.N3).
    pub(crate) fn pinned_slots(&self) -> &[u32] {
        &self.pinned_list
    }

    /// Column slots in the image (the export's `slots.len()`). The creature block starts right
    /// after the last one, at `192 + slot_count × stride`.
    #[inline]
    pub(crate) fn slot_count(&self) -> usize {
        self.keys.len()
    }

    /// The `.emod` key `(x, z)` of slot `i`.
    #[inline]
    pub(crate) fn slot_key(&self, i: usize) -> (i32, i32) {
        self.keys[i]
    }

    /// Slot `i`'s whole column (`stride` bytes), decoding it first if needed.
    pub(crate) fn slot_bytes(&self, i: usize) -> &[u8] {
        let a = HEADER_LEN + i * self.stride;
        self.slice(a..a + self.stride)
    }

    /// Bytes per column (`bands × 8192`).
    #[inline]
    pub(crate) fn stride(&self) -> usize {
        self.stride
    }

    /// Committed bytes of pinned slots (page-accurate, like `resident`).
    #[inline]
    pub(crate) fn pinned_bytes(&self) -> usize {
        self.pinned_bytes
    }

    /// Resident bytes (decoded + pinned, page-accurate). One relaxed load.
    #[inline]
    pub(crate) fn resident(&self) -> usize {
        self.resident.load(Relaxed)
    }

    #[inline]
    pub(crate) fn cap(&self) -> usize {
        self.cap
    }

    /// **The end of a spill (37.N3, invariant E).** `source` is the session file remapped over the
    /// commit that now holds every slot in `spilled` as its newest version, `(slot, mask that
    /// version has)`; each of them is unpinned (so evictable again: decoding it from `source` gives
    /// exactly its bytes) and its decoded mask becomes the spilled one (so the hint, invariant H,
    /// stays exact for it). Slots not listed keep their state: an unpinned one's newest version is
    /// unchanged in `source`, a pinned one stays pinned.
    ///
    /// Needs `&mut self`: no slice of the arena is alive, and no slot can be re-pinned between
    /// the encode and this call (v1 runs the whole spill under `&mut`, save plan §2.2).
    pub(crate) fn adopt_spill(&mut self, source: Arc<ArenaSource>, spilled: &[(usize, u16)]) {
        assert!(
            source.index.bands() as usize == self.bands && source.index.column_len() == self.stride,
            "adopt_spill: the new source describes a different world height"
        );
        self.source = source;
        let page = self.page;
        for &(i, mask) in spilled {
            let s = &mut self.slots[i];
            debug_assert!(s.pinned, "adopt_spill: slot {i} was not pinned");
            if !s.pinned {
                continue;
            }
            let d = s.ready.get_mut().expect("adopt_spill: a pinned slot is ready");
            d.mask = mask;
            s.pinned = false;
            self.pinned_bytes -= d.pages.count_ones() as usize * page;
        }
        let slots = &self.slots;
        self.pinned_list.retain(|&i| slots[i as usize].pinned);
        self.spills += 1;
    }

    /// **37.N4d.** Swap in a compacted copy of the session file. Every column's newest version is
    /// byte-identical in `source` and ords are kept, so unpinned slots stay valid and pinned ones
    /// stay pinned; nothing else changes (not a spill: the counter stays).
    pub(crate) fn adopt_compaction(&mut self, source: Arc<ArenaSource>) {
        assert!(
            source.index.bands() as usize == self.bands && source.index.column_len() == self.stride,
            "adopt_compaction: the new source describes a different world height"
        );
        self.source = source;
    }

    /// Slot index of a chunk that starts at logical `addr`, if `addr` is a slot start.
    #[inline]
    pub(crate) fn slot_at(&self, addr: usize) -> Option<usize> {
        let rel = addr.checked_sub(HEADER_LEN)?;
        (addr < self.tail_start && rel % self.stride == 0).then_some(rel / self.stride)
    }

    /// **37.N5a, the transient read (invariant R1).** Slot `i`'s bytes if it is already decoded
    /// (an `Acquire` load, never `get_or_init`: a peek must not populate the arena). A pinned slot
    /// is always ready, so unsaved edits are always seen here; `None` means "decode it yourself
    /// with [`decode_into`](Self::decode_into)".
    #[inline]
    pub(crate) fn peek_slot(&self, i: usize) -> Option<&[u8]> {
        let s = &self.slots[i];
        s.ready.get()?;
        if !s.referenced.load(Relaxed) {
            s.referenced.store(true, Relaxed);
        }
        // SAFETY: the slot is ready (initialised, and committed on Windows) and nothing writes it
        // while `&self` is borrowed (S2).
        Some(unsafe { std::slice::from_raw_parts(self.slot_ptr(i), self.stride) })
    }

    /// Decode slot `i`'s newest decodable version into the caller's `buf` (at least one column
    /// long) **without touching the arena**: the same `decode_sparse` + fallback chain and the
    /// same damage note as a first touch. Writes only the set bands, so the caller must hold a
    /// zero buffer or zero what the previous column left (the scratch in `column_view.rs`, R2).
    /// Returns the status and the mask that decoded (0 for air / damage), like `decode_slot`.
    pub(crate) fn decode_into(&self, i: usize, buf: &mut [u8]) -> (ReadStatus, u16) {
        assert!(buf.len() >= self.stride, "decode_into: buffer shorter than a column");
        let (x, z) = self.keys[i];
        let bands = self.bands;
        let src = &*self.source;
        let (status, mask) = CODECS.with(|c| {
            src.index.decode_sparse(&src.file, x, z, &mut c.borrow_mut(), |b, band| {
                if b < bands && band.len() == BAND {
                    buf[b * BAND..(b + 1) * BAND].copy_from_slice(band);
                }
            })
        });
        src.note_column(x, z, status);
        self.transient_decodes.fetch_add(1, Relaxed);
        let mask = match status {
            ReadStatus::Ok | ReadStatus::Fallback => mask,
            ReadStatus::AirDamaged | ReadStatus::Absent => 0,
        };
        (status, mask)
    }

    /// Is slot `i` decoded (pinned slots always are)?
    #[inline]
    pub(crate) fn is_ready(&self, i: usize) -> bool {
        self.slots[i].ready.get().is_some()
    }

    /// Every band any version in slot `i`'s chain sets (a fallback can show an older one), clipped
    /// to the world's bands. From the index alone, no decode.
    fn any_mask(&self, i: usize) -> u16 {
        let (x, z) = self.keys[i];
        let world = if self.bands >= 16 { u16::MAX } else { (1u16 << self.bands) - 1 };
        self.source.index.versions(x, z).iter().fold(0u16, |m, v| m | v.mask) & world
    }

    /// What decoding slot `i` into the arena would add, from the index alone (no decode): the set
    /// bands of every version in the chain (a fallback can show an older one) × 8 KB. `0` for a
    /// ready slot (nothing more to decode). The cap/4 routing estimate (P3 §3.5).
    pub(crate) fn cold_bytes(&self, i: usize) -> usize {
        if self.is_ready(i) {
            return 0;
        }
        self.any_mask(i).count_ones() as usize * BAND
    }

    /// Invariant H: an upper bound on the topmost non-air band of the chunk at `addr`, from the
    /// index with **no decode**, or `None` when the slot is pinned (its bytes may differ from any
    /// mask: use the byte scan) or `addr` is not a slot start.
    ///
    /// Not ready: the highest band any version in the chain sets, since a damaged newest version
    /// falls back to an older one (a mask that is too low here would hide real terrain). Ready:
    /// the mask that actually decoded. A set band may be paint-only, which only makes this too
    /// high, the safe direction.
    pub(crate) fn mask_top_band(&self, addr: usize) -> Option<usize> {
        let i = self.slot_at(addr)?;
        let s = &self.slots[i];
        if s.pinned {
            return None;
        }
        if let Some(d) = s.ready.get() {
            return Some(top_band(d.mask));
        }
        Some(top_band(self.any_mask(i)))
    }

    /// Evict slot `i` (ready, unpinned). Returns whether the OS took the pages back; if it
    /// didn't, the slot simply stays ready (its bytes still equal its decode, invariant E).
    fn evict_slot(&mut self, i: usize) -> bool {
        let p = self.slot_ptr(i);
        // SAFETY: `&mut self` proves no slice is alive (S3); the slot is page-aligned and whole.
        if !unsafe { sys::decommit(p, self.pstride) } {
            return false;
        }
        let s = &mut self.slots[i];
        let d = s.ready.take().expect("evict_slot: slot is ready");
        *s.referenced.get_mut() = false;
        *s.evicted_before.get_mut() = true;
        *self.resident.get_mut() -= d.pages.count_ones() as usize * self.page;
        *self.ready_slots.get_mut() -= 1;
        if sys::EXPLICIT_COMMIT {
            *self.commit_charge.get_mut() -= self.pstride;
        }
        self.evictions += 1;
        true
    }

    #[inline]
    fn evictable(&self, i: usize) -> bool {
        let s = &self.slots[i];
        !s.pinned && s.ready.get().is_some()
    }

    /// CLOCK eviction down to `target` resident bytes (the low-water mark is the caller's
    /// policy). A referenced slot gets a second chance; pinned and undecoded slots are skipped.
    /// Stops after two full sweeps even if pinned slots keep `resident` above `target`. Returns
    /// the number of slots evicted.
    pub(crate) fn evict_to(&mut self, target: usize) -> usize {
        let n = self.slots.len();
        let mut evicted = 0;
        let mut steps = 0;
        while *self.resident.get_mut() > target && steps < 2 * n {
            let i = self.hand;
            self.hand = (i + 1) % n;
            steps += 1;
            if !self.evictable(i) {
                continue;
            }
            let r = self.slots[i].referenced.get_mut();
            if *r {
                *r = false;
                continue;
            }
            if self.evict_slot(i) {
                evicted += 1;
            }
        }
        evicted
    }

    /// Evict every ready, unpinned slot, ignoring the CLOCK bits (the cap-0 test leg). Returns the
    /// number of slots evicted.
    pub(crate) fn evict_all(&mut self) -> usize {
        (0..self.slots.len()).filter(|&i| self.evictable(i) && self.evict_slot(i)).count()
    }

    /// Clear every CLOCK bit (idle decay's first step, 37.N5b: what is touched again in the next
    /// window gets its bit back). `&self`: the bits are atomics, so it needs no write guard.
    pub(crate) fn clear_referenced(&self) {
        for s in self.slots.iter() {
            s.referenced.store(false, Relaxed);
        }
    }

    /// Evict every ready, unpinned slot whose CLOCK bit is clear (idle decay's second step). Pinned
    /// slots (unsaved edits) never go; they leave only through a spill. Returns slots evicted.
    pub(crate) fn evict_unreferenced(&mut self) -> usize {
        (0..self.slots.len())
            .filter(|&i| self.evictable(i) && !*self.slots[i].referenced.get_mut() && self.evict_slot(i))
            .count()
    }

    /// `resident > cap`. One relaxed load, cheap enough for every safe point to ask.
    #[inline]
    pub(crate) fn over_cap(&self) -> bool {
        self.resident.load(Relaxed) > self.cap
    }

    pub(crate) fn set_cap(&mut self, cap: usize) {
        self.cap = cap;
    }

    pub(crate) fn stats(&self) -> ArenaStats {
        ArenaStats {
            resident: self.resident.load(Relaxed),
            pinned: self.pinned_bytes,
            commit_charge: self.commit_charge.load(Relaxed),
            cap: self.cap,
            ready_slots: self.ready_slots.load(Relaxed),
            decodes: self.decodes.load(Relaxed),
            redecodes: self.redecodes.load(Relaxed),
            resident_peak: self.resident_peak.load(Relaxed),
            slots_pinned: self.pinned_list.len(),
            slots_total: self.slots.len(),
            transient_decodes: self.transient_decodes.load(Relaxed),
            evictions: self.evictions,
            spills: self.spills,
        }
    }

    /// Damage found so far (see `ArenaSource::damage`), oldest first.
    pub(crate) fn damage(&self) -> Vec<String> {
        self.source.damage()
    }

    /// Bumps once per damage note, so a banner can tell something new was found.
    pub(crate) fn damage_seq(&self) -> u64 {
        self.source.damage_seq()
    }

    /// The decode source, to hand to the verify pass (an `Arc` clone; the arena stays untouched).
    pub(crate) fn source(&self) -> &Arc<ArenaSource> {
        &self.source
    }

    /// Is slot `i` decoded / pinned? (tests)
    #[cfg(test)]
    pub(crate) fn slot_state(&self, i: usize) -> (bool, bool) {
        (self.slots[i].ready.get().is_some(), self.slots[i].pinned)
    }

    /// The OS page size the accounting uses (tests).
    #[cfg(test)]
    pub(crate) fn page_size(&self) -> usize {
        self.page
    }

    /// Expected `resident` for a slot whose decoded mask is `mask` (tests).
    #[cfg(test)]
    pub(crate) fn pages_for_mask(&self, mask: u16) -> usize {
        pages_of_mask(mask, self.page).count_ones() as usize * self.page
    }

    /// Write into a ready slot **without pinning it** (tests only: lets a test prove that
    /// eviction zeroes the pages, by scribbling where the decode never writes).
    #[cfg(test)]
    pub(crate) fn scribble_unpinned(&mut self, slot: usize, off: usize, v: u8) {
        assert!(self.slots[slot].ready.get().is_some() && off < self.stride);
        // SAFETY: inside a ready (committed) slot, under `&mut self`.
        unsafe { *self.slot_ptr(slot).add(off) = v };
    }

    /// Which pages of slot `slot` the OS reports resident (tests, Unix only).
    #[cfg(all(test, unix))]
    pub(crate) fn os_resident_pages(&self, slot: usize) -> Option<Vec<bool>> {
        sys::resident_pages(self.slot_ptr(slot), self.pstride)
    }

    /// A copy of the whole logical image (tests). Decodes every slot into the arena.
    #[cfg(test)]
    pub(crate) fn to_vec(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(self.len);
        v.extend_from_slice(self.slice(0..HEADER_LEN));
        for i in 0..self.slots.len() {
            let a = HEADER_LEN + i * self.stride;
            v.extend_from_slice(self.slice(a..a + self.stride));
        }
        v.extend_from_slice(self.slice(self.tail_start..self.len));
        v
    }
}

impl Drop for ColumnArena {
    fn drop(&mut self) {
        // SAFETY: S4 — `&mut self` in `drop` means no borrow survives.
        unsafe { sys::release(self.base, self.reserved) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_sets_for_4k_and_16k_pages() {
        // 4 KB pages: a band is two pages.
        assert_eq!(pages_of_mask(0b1, 4096).count_ones(), 2);
        assert_eq!(pages_of_mask(0b101, 4096).count_ones(), 4);
        assert_eq!(pages_of_mask(0xFFFF, 4096).count_ones(), 32);
        // 16 KB pages: a page holds two bands, so bands 0 and 1 share one, band 2 needs another.
        assert_eq!(pages_of_mask(0b11, 16384).count_ones(), 1);
        assert_eq!(pages_of_mask(0b101, 16384).count_ones(), 2);
        assert_eq!(pages_of_mask(0b1000_0000_0000_0001, 16384), 0b1000_0001);
        assert_eq!(pages_of_range(0, 1, 4096), 1);
        assert_eq!(pages_of_range(4095, 4097, 4096), 0b11);
        assert_eq!(pages_of_range(8192, 8192 * 2, 16384), 0b1);
    }

    #[test]
    fn top_band_of_masks() {
        assert_eq!(top_band(0), 0);
        assert_eq!(top_band(1), 0);
        assert_eq!(top_band(0b1010), 3);
        assert_eq!(top_band(0x8000), 15);
    }

    #[test]
    fn the_arena_is_send_and_sync() {
        fn is<T: Send + Sync>() {}
        is::<ColumnArena>();
        is::<ArenaSource>();
    }
}
