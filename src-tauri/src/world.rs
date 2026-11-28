//! The in-memory world: `LoadedWorld`, its `VoxelView` impls, band scratch, and `EditView` (37.N1a, a pure move out of lib.rs).

use super::*;

// ── In-memory world state ────────────────────────────────────────────────────

pub(crate) struct LoadedWorld {
    /// Mapping of the *staged temp copy* of the world file — never the user's file. Normally
    /// `MAP_SHARED` (see `map_staged_temp`), so both reads and edited pages are file-backed by the
    /// temp and evictable under OS memory pressure; `MAP_PRIVATE` copy-on-write is the fallback,
    /// where an edited page becomes anonymous dirty RAM instead. Either way the user's original
    /// file on disk is never modified — saves are explicit writes through `save_world_inner`.
    /// ⚠️ Under `MAP_SHARED` the temp diverges from the as-loaded image as soon as anything is
    /// edited; nothing may assume it is pristine (see `autosave_world_inner`).
    pub(crate) bytes: WorldBytes,
    /// Maps (chunk_cx, chunk_cy) → byte offset of that chunk's data block in `bytes`.
    // FxHashMap: SipHash-1-3 (std's default) is needlessly slow for an (i32,i32) key hashed on
    // every voxel read/write/render — Fx is 3-5x faster and this map is the hottest lookup in
    // the program (audit M3 (2)). Not a security-sensitive map (no untrusted external keys).
    pub(crate) chunk_map: FxHashMap<(i32, i32), usize>,
    /// Chunks whose real span is **shorter** than `chunk_size` — i.e. the next chunk's data (or
    /// the directory, or EOF) starts before `offset + chunk_size`, so the tail of the nominal
    /// window belongs to someone else. Keyed like `chunk_map`; an absent key means the full
    /// `chunk_size` (the normal case, so this map is empty for every well-formed world).
    ///
    /// Real files do contain these: both worlds in `DIAGNOSE/DIAGNOSIS.md` have exactly one chunk
    /// whose successor sits 107,072 B later instead of 131,072 — a 24,000-byte overlap that a
    /// fixed-`chunk_size` write would scribble into the neighbour (§1.9). Read/write sites must
    /// bound themselves with `chunk_range`, not `bytes.len()`.
    pub(crate) chunk_span: FxHashMap<(i32, i32), usize>,
    /// Chunk block size in bytes: 32768 for 64-layer worlds, 131072 for 256-layer worlds.
    pub(crate) chunk_size: usize,
    /// Number of z-bands per chunk: 4 (64z) or 16 (256z). Each band covers 16 z-layers.
    pub(crate) num_bands: usize,
    pub(crate) min_x: i32,
    pub(crate) min_y: i32,
    pub(crate) w_chunks: u32,
    pub(crate) h_chunks: u32,
    pub(crate) name: String,
    pub(crate) sky: u8,
    /// The post-directory trailer (signs `SGN1` + command blocks `CMB1`) as a model (27.0b). Loaded
    /// from `bytes[trailer_start..]`; opaque (kept verbatim, every record edit refused) when it
    /// doesn't parse or is over the 1 MiB cap. ⚠️ **Writers never read this directly**: they go
    /// through `file_image()`, which knows when the temp's own tail is stale.
    pub(crate) trailer: Trailer,
    /// Where the trailer starts in `bytes` (and in the file): the directory offset + 16 × the real
    /// directory rows. Everything from here to EOF is the trailer — a ragged last row included.
    /// Equal to `bytes.len()` for the overwhelming majority of worlds, which have no trailer.
    pub(crate) trailer_start: u64,
    /// Per-chunk "topmost band that holds anything" ceiling — see `TopBandHints` and
    /// `VoxelView::top_band_hint`. Lazily filled, interior-mutable, and invalidated per chunk by
    /// `mark_dirty_chunks`. Lives *in* `LoadedWorld` so a world load/close disposes of it with the
    /// world it describes, the way `template_surface_cache` (which does not) has to be cleared by
    /// hand.
    pub(crate) top_bands: TopBandHints,
    /// The zoomed-out map's per-chunk scan summary (18.15, `overview.rs`). Built on the first tile
    /// fetch that can use it (`ensure_overview`), at the granularity the memory preset's budget
    /// allows; `Some(None)` = this world can't have one. Invalidated per chunk together with
    /// `top_bands` (`invalidate_derived`), and disposed with the world.
    pub(crate) overview: std::sync::OnceLock<Option<overview::OverviewRaster>>,
    /// What fills the unsaved land (38.2): resolved once by `load_world` / autosave recovery
    /// (`worldgen::resolve::resolve_world_generator`), before the world is installed; `None` until
    /// then. Never written back to the file.
    pub(crate) generator: eden_format::generator::Generator,
    /// `Some` for a native `.emod` session (37.N2c): the session file's guard and the verify pass's
    /// cancel flag. **Declared last on purpose**: fields drop in declaration order, so the arena
    /// (`bytes`, which maps the session file) is gone before the guard deletes the file, which is
    /// what Windows needs. `None` for every `.eden` / zip / staged-`.emod` world.
    pub(crate) native: Option<emod_native::NativeSession>,
}

/// The ceiling cache behind `impl VoxelView for LoadedWorld`'s `top_band_hint` (H1 remediation,
/// `the-windows-mmap-working-set-lucid-heron.md` Stage 1).
///
/// **The problem it solves.** Every top-down column scan — the 2D map render above all, which runs
/// per pixel of every tile — walks bands from the top of the world down. A 256z chunk is 16 bands
/// and each band's 4096-byte *block* half is exactly one page, so on a world whose terrain tops out
/// around z ≈ 64-96 every single rendered column touched ~10 pages of pure air before reaching
/// terrain. One tile fetch therefore paged in 64 KB of every chunk it covered regardless of how
/// much terrain was there, and re-paged it on every re-fetch of an evicted tile. That is what
/// dragged ~10 GB of an 11.8 GB world into the Windows working set and kept re-warming it.
///
/// **Shape.** A flat `w_chunks × h_chunks` grid of `AtomicU8`, `UNKNOWN` (`u8::MAX`) until computed.
/// Atomics rather than a `Mutex` because this is read from inside the render's rayon row loop while
/// only the `WorldState` **read** guard is held — the same interior-mutability reason `LampIndex`
/// has its own lock, except that a per-chunk mutex probe in *this* hot path would cost more than
/// the air pages it saves. Races are benign: two threads compute the same value from the same
/// bytes.
///
/// **Correctness.** The stored value is an *upper bound*, never an exact one (see the trait doc).
/// Invalidation goes back to `UNKNOWN`, never to a raised value — see `mark_dirty_chunks`.
pub(crate) struct TopBandHints {
    w: u32,
    h: u32,
    min_x: i32,
    min_y: i32,
    /// Allocated on the first *query*, not at parse time: throwaway `LoadedWorld`s (scan buffers,
    /// test fixtures) carry the real world's `w_chunks`/`h_chunks` but are never scanned through
    /// the hint, and eagerly allocating ~90 KB per one for a table nothing reads would be waste.
    cells: std::sync::OnceLock<Box<[std::sync::atomic::AtomicU8]>>,
}

impl TopBandHints {
    /// "Not computed yet". `u8::MAX` rather than a separate flag array so a hint read is one
    /// relaxed atomic load and one compare.
    const UNKNOWN: u8 = u8::MAX;

    /// Above this many cells the grid is abandoned and every query degrades to "no hint" (the
    /// always-correct default). Chunk coordinates are gated to `0..CHUNK_COORD_LIMIT` (1<<15), so a
    /// world with two far-flung chunks could otherwise declare a 32768×32768 grid — a 1 GB
    /// allocation to describe two chunks. 4 M cells is 4 MB and is already ~1000× larger than any
    /// real world's chunk grid (a 2048×2048-chunk world would be ~512 GB of voxels).
    const MAX_CELLS: usize = 4 << 20;

    pub(crate) fn new(min_x: i32, min_y: i32, w: u32, h: u32) -> Self {
        TopBandHints { w, h, min_x, min_y, cells: std::sync::OnceLock::new() }
    }

    /// `None` when the chunk is outside the grid or the grid is disabled (see `MAX_CELLS`).
    #[inline]
    fn index(&self, cx: i32, cy: i32) -> Option<usize> {
        let n = (self.w as usize).checked_mul(self.h as usize)?;
        if n == 0 || n > Self::MAX_CELLS { return None; }
        let ix = cx.checked_sub(self.min_x)?;
        let iy = cy.checked_sub(self.min_y)?;
        if ix < 0 || iy < 0 || ix as u32 >= self.w || iy as u32 >= self.h { return None; }
        Some(iy as usize * self.w as usize + ix as usize)
    }

    fn cells(&self) -> &[std::sync::atomic::AtomicU8] {
        self.cells.get_or_init(|| {
            let n = (self.w as usize * self.h as usize).min(Self::MAX_CELLS);
            (0..n).map(|_| std::sync::atomic::AtomicU8::new(Self::UNKNOWN)).collect()
        })
    }

    /// Read without computing — for instrumentation only, so a `[PAGES]` log line can report what
    /// the render actually knew instead of forcing scans the render itself would not have done.
    pub(crate) fn peek(&self, cx: i32, cy: i32) -> Option<usize> {
        let i = self.index(cx, cy)?;
        let v = self.cells.get()?[i].load(std::sync::atomic::Ordering::Relaxed);
        (v != Self::UNKNOWN).then_some(v as usize)
    }

    /// Drop chunk `(cx, cy)`'s entry back to `UNKNOWN`. Never raises a stored value — the next
    /// query recomputes from the world's actual bytes, which is the only source that cannot be
    /// wrong. Cheap and allocation-free when nothing has queried the grid yet.
    fn invalidate(&self, cx: i32, cy: i32) {
        let Some(cells) = self.cells.get() else { return };
        if let Some(i) = self.index(cx, cy) {
            cells[i].store(Self::UNKNOWN, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Lift chunk `(cx, cy)`'s stored ceiling to at least `band` — what `EditView::band_bytes_mut`
    /// does on every write, so a `surface_z` later in the *same* edit sees blocks it just placed
    /// above the old ceiling (18.12). `UNKNOWN` stays `UNKNOWN` (the next query scans the post-edit
    /// bytes). Raising is always safe — too high is the harmless direction — and the edit
    /// invalidates the cell once it finishes.
    #[inline]
    fn raise(&self, cx: i32, cy: i32, band: usize) {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(cells) = self.cells.get() else { return };
        let Some(i) = self.index(cx, cy) else { return };
        let v = cells[i].load(Relaxed);
        if v != Self::UNKNOWN && (v as usize) < band {
            cells[i].store(band.min(Self::UNKNOWN as usize - 1) as u8, Relaxed);
        }
    }
}

/// What a writer puts in a file for a world (27.0b, plan §3.2): `head` (= `bytes[..trailer_start]`)
/// then `tail` (the trailer). **Every file writer goes through this** — never `&world.bytes[..]` —
/// because once the trailer model is touched, the temp's own tail is stale (T3: the temp's length
/// never changes, so a trailer edit can't be applied to it).
pub(crate) struct FileImage<'a> {
    pub(crate) head: &'a [u8],
    pub(crate) tail: Cow<'a, [u8]>,
}

impl FileImage<'_> {
    pub(crate) fn len(&self) -> u64 {
        (self.head.len() + self.tail.len()) as u64
    }
}

impl LoadedWorld {
    /// The trailer as the next save writes it. While the trailer model is untouched this borrows
    /// the temp's own tail (verbatim at any size, ragged rows and all); once touched it is the
    /// model's encoding for the rest of the session (the model is never `mark_saved`, so
    /// `is_touched` doubles as "the temp's tail is stale"). Generic over `WorldBytes` (37.N1b).
    pub(crate) fn file_tail(&self) -> Cow<'_, [u8]> {
        if self.tail_rewritten() {
            self.trailer.encode()
        } else {
            let ts = (self.trailer_start as usize).min(self.bytes.len());
            Cow::Borrowed(&self.bytes[ts..])
        }
    }

    /// The file this world saves as — see `FileImage`: the head is `bytes[..trailer_start]` and
    /// the tail is `file_tail()`. The head is a whole-image slice, so this is `.eden`-only
    /// (`Mapped`); `None` for any variant that has no contiguous image. Callers that need only the
    /// trailer use `file_tail()`.
    pub(crate) fn file_image(&self) -> Option<FileImage<'_>> {
        let m = self.bytes.as_mapped()?;
        let ts = (self.trailer_start as usize).min(m.len());
        Some(FileImage { head: &m[..ts], tail: self.file_tail() })
    }

    /// The trailer as the next save writes it, owned (tests).
    #[cfg(test)]
    pub(crate) fn trailer_bytes(&self) -> Vec<u8> {
        self.file_tail().into_owned()
    }

    /// The saved tail differs from the temp's (see `file_image`).
    pub(crate) fn tail_rewritten(&self) -> bool {
        self.trailer.is_touched()
    }

    /// A record's anchor (absolute file order: x, y horizontal, z height) in editor-local block
    /// coordinates. The one conversion helper (plan §8).
    pub(crate) fn record_to_local(&self, p: trailer::Pos) -> (i32, i32, i32) {
        (p.x - self.min_x * 16, p.y - self.min_y * 16, p.z)
    }

    /// The inverse of `record_to_local`: editor-local block coordinates → a record anchor.
    #[cfg_attr(not(test), allow(dead_code))] // 27.8b's tools are the first production callers
    pub(crate) fn local_to_record(&self, x: i32, y: i32, z: i32) -> trailer::Pos {
        trailer::Pos::new(x + self.min_x * 16, y + self.min_y * 16, z)
    }

    /// Where a record's anchor block lives: its chunk (absolute chunk coordinates, the
    /// `chunk_map` key — the same space as `Pos::column`) and the chunk-relative offset of its
    /// **block-type** byte (`band·8192 + lx·256 + ly·16 + lz`). `None` when the chunk is missing,
    /// `z` is outside the world's height, or the byte lies past a short chunk's span.
    pub(crate) fn record_cell(&self, p: trailer::Pos) -> Option<(i32, i32, usize)> {
        if p.z < 0 || p.z as usize >= self.num_bands * 16 { return None; }
        let (cx, cy) = p.column();
        let (addr, end) = self.chunk_range(cx, cy)?;
        let (lx, ly, z) = (p.x.rem_euclid(16) as usize, p.y.rem_euclid(16) as usize, p.z as usize);
        let off = (z / 16) * 8192 + lx * 256 + ly * 16 + z % 16;
        (addr + off < end).then_some((cx, cy, off))
    }

    /// Bytes chunk `(cx, cy)` actually owns — `chunk_size` unless the directory says its data is
    /// cut short by whatever follows it (see `chunk_span`).
    #[inline]
    pub(crate) fn span_of(&self, cx: i32, cy: i32) -> usize {
        self.chunk_span.get(&(cx, cy)).copied().unwrap_or(self.chunk_size)
    }

    /// Resolve a chunk to the half-open byte range `[addr, end)` it owns, or `None` if the world
    /// has no such chunk. **This is the correct bound for every per-block index**: `end` is always
    /// `<= bytes.len()` (Pass B guarantees it), so checking `bi < end` is strictly stronger than
    /// the `bi < bytes.len()` guard it replaces, and it is the only thing stopping a write from
    /// running past a short-span chunk into its neighbour's data.
    #[inline]
    pub(crate) fn chunk_range(&self, cx: i32, cy: i32) -> Option<(usize, usize)> {
        let &addr = self.chunk_map.get(&(cx, cy))?;
        Some((addr, addr + self.span_of(cx, cy)))
    }

    /// The whole-world facts `voxel-core`'s renderers need beyond block addressing (plan PR-C).
    /// Cheap and `Copy`, so call sites pass it by value rather than caching it.
    #[inline]
    pub(crate) fn meta(&self) -> ViewMeta {
        ViewMeta { w_chunks: self.w_chunks, h_chunks: self.h_chunks, sky: self.sky }
    }
}

// ── Voxel views (audit H1) ────────────────────────────────────────────────────
//
// Every per-block accessor (`read_block_abs`, `set_block_abs`, `surface_z_capped`,
// `read_column_bulk`, `write_column_bulk`, …) needs exactly three things from whatever it is
// addressing: the band count, the world's chunk-origin, and "give me the bytes chunk (cx,cy)
// owns". `VoxelView`/`VoxelViewMut` name those three, so the same helpers serve both the live
// `LoadedWorld` and a `ChunkScratch` — a private, writable copy of a *bounded* set of chunks
// layered over the world.
//
// That indirection is what lets a sculpt stamp be **computed under the shared read guard** and
// only **applied under the exclusive write guard** (`sculpt_terrain`): the compute phase writes
// into the scratch, never into the mmap, so panning, hovering, tile fetches and 3D chunk
// streaming keep running for the ~99% of a stamp that is arithmetic.

impl VoxelView for LoadedWorld {
    #[inline]
    fn num_bands(&self) -> usize { self.num_bands }
    #[inline]
    fn chunk_origin(&self) -> (i32, i32) { (self.min_x, self.min_y) }
    #[inline]
    fn chunk_bytes(&self, cx: i32, cy: i32) -> Option<&[u8]> {
        let (a, e) = self.chunk_range(cx, cy)?;
        Some(&self.bytes[a..e])
    }
    /// See `TopBandHints`. Memoised per chunk; a miss costs one top-down walk of that chunk's band
    /// *block* halves, which is exactly the work one column scan used to do — except it now happens
    /// once per chunk per session instead of once per column per visit, so the air pages go cold
    /// and stay cold.
    #[inline]
    fn top_band_hint(&self, cx: i32, cy: i32) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(i) = self.top_bands.index(cx, cy) else { return self.num_bands.saturating_sub(1) };
        let cells = self.top_bands.cells();
        let v = cells[i].load(Relaxed);
        if v != TopBandHints::UNKNOWN { return v as usize; }
        let computed = self.scan_top_band(cx, cy);
        // A band index never exceeds 15 for either real format, but refuse to cache anything that
        // would collide with the UNKNOWN sentinel rather than storing a silently wrong ceiling.
        if computed < TopBandHints::UNKNOWN as usize {
            cells[i].store(computed as u8, Relaxed);
        }
        computed
    }
}

impl LoadedWorld {
    /// Drop everything cached *about* the listed chunks' bytes: the scan ceiling (`top_bands`) and
    /// the overview raster's cells (18.15). One hook for both, so no path can clear one and forget
    /// the other — the raster must be exact, and this is the choke point the hint's correctness
    /// already rests on.
    ///
    /// ⚠️ **Must be called at the moment the bytes change, before anything renders the post-edit
    /// world** — not merely before the next user-facing render. `with_edit_inner` builds the edit's
    /// own `PixelPatch` immediately after running the edit closure, so a ceiling cleared only later
    /// (in `finish_edit`) would leave that patch drawn from a stale one: an edit that raises terrain
    /// above the old ceiling would come back invisible in its own patch and stay that way until the
    /// tile was refetched. `mark_dirty_chunks` clears them again from the precise changed set, which
    /// is redundant by design — one wasted rescan is the price of the hook being impossible to miss.
    pub(crate) fn invalidate_derived(&self, chunks: &[(i32, i32)]) {
        for &(cx, cy) in chunks { self.invalidate_derived_one(cx, cy); }
    }

    #[inline]
    pub(crate) fn invalidate_derived_one(&self, cx: i32, cy: i32) {
        self.top_bands.invalidate(cx, cy);
        if let Some(Some(r)) = self.overview.get() { r.invalidate(cx, cy); }
    }

    /// The overview raster, if one has been built — renders use it only then; building it is
    /// `ensure_overview`'s job (the tile fetch, which knows the budget).
    #[inline]
    pub(crate) fn overview(&self) -> Option<&overview::OverviewRaster> {
        self.overview.get().and_then(Option::as_ref)
    }

    /// Build the overview raster on first use, at the finest granularity `budget` allows.
    pub(crate) fn ensure_overview(&self, budget: usize) -> Option<&overview::OverviewRaster> {
        self.overview.get_or_init(|| overview::OverviewRaster::build(self, budget)).as_ref()
    }

    /// Compute (never cache) chunk `(cx, cy)`'s topmost band holding any non-air block. `0` both
    /// for an all-air chunk and for one the world doesn't have — both are valid upper bounds on
    /// "nothing", and every scan site bails on a missing chunk before it gets here anyway.
    ///
    /// Walks only the 4096-byte **block** half of each band (the paint half can't make a column
    /// non-air) and stops at the first band with a non-zero byte, so a chunk whose terrain tops out
    /// in band 2 costs 14 half-band scans once and never again.
    ///
    /// **On an arena** (invariant H, 37.N2b) an unpinned slot answers from the `.emod` index's band
    /// masks with no decode (`ColumnArena::mask_top_band`); a pinned one has been written, so it
    /// takes the byte scan below like a mapped chunk.
    pub(crate) fn scan_top_band(&self, cx: i32, cy: i32) -> usize {
        let Some((addr, end)) = self.chunk_range(cx, cy) else { return 0 };
        if let Some(top) = self.bytes.as_arena().and_then(|a| a.mask_top_band(addr)) {
            return top;
        }
        for band in (0..self.num_bands).rev() {
            let lo = addr + band * 8192;
            let hi = (lo + 4096).min(end);
            // A short-span chunk (`chunk_span`) simply doesn't own its upper bands — keep walking
            // down rather than treating the missing bytes as terrain.
            if lo >= hi { continue; }
            if self.bytes[lo..hi].iter().any(|&b| b != 0) { return band; }
        }
        0
    }
}

// A-13: test-only. A production `&mut LoadedWorld` writer would bypass `EditView` and corrupt undo.
#[cfg(test)]
impl VoxelViewMut for LoadedWorld {
    #[inline]
    fn chunk_bytes_mut(&mut self, cx: i32, cy: i32) -> Option<&mut [u8]> {
        let (a, e) = self.chunk_range(cx, cy)?;
        Some(&mut self.bytes[a..e])
    }
}

/// A private, writable overlay of a bounded set of chunks, layered over a live world (audit H1),
/// **lazy and band-granular** (ROADMAP-EDIT 18.10 / audit RAM-2).
///
/// Construction copies nothing. A band (one 8 KiB block+paint pair, `band*8192 ..`) is copied out of
/// the world the first time something asks to *write* it (`band_bytes_mut`); reads of an owned
/// chunk see the scratch copy of a band if it has one and otherwise fall straight through to the
/// world's bytes (identical, because the world isn't mutated during the compute phase — the
/// `dirty.seq` staleness check guards that window). So a brush flush copies, holds and later diffs
/// only the bands it actually wrote, instead of every 128 KB chunk in its union rect, and the air
/// pages above the terrain are never touched.
///
/// Writes to a chunk the scratch does not own are **dropped**, which is why every caller must build
/// the scratch from a rect that provably covers the stamp's whole write extent
/// (`sculpt_write_rect`).
///
/// ⚠️ **Never call `chunk_bytes` on a scratch that has copied bands** — a whole-chunk slice can't
/// represent a chunk that is part scratch, part world, so it asserts. Every per-block accessor
/// goes through `band_bytes`/`band_bytes_mut`/`has_chunk` instead.
///
/// ⚠️ **`top_band_hint` must cover the scratch's own writes**: a stamp that raises terrain above
/// the world's hint would otherwise be read back as air by the very next `surface_z` in the same
/// flush. The hint here is `max(world hint, highest band made writable)` — too high is safe.
pub(crate) struct ChunkScratch<'a> {
    base: &'a LoadedWorld,
    owned: FxHashMap<(i32, i32), ScratchChunk>,
    /// Total bytes of copied bands (the 18.0 `sculpt_scratch` counter).
    copied: usize,
}

/// One chunk's lazily-copied bands: `bands[b]` is `Some` once band `b` has been copied out of the
/// world. `span` is the chunk's real span when the copies were started. Shared by `ChunkScratch`,
/// whose copies are the edit's **post**-image, and `EditView`, whose copies are its **pre**-image —
/// so both build their undo delta through the one `band_delta`.
pub(crate) struct BandCopies {
    pub(crate) span: usize,
    pub(crate) bands: Vec<Option<Box<[u8]>>>,
}

impl BandCopies {
    pub(crate) fn new(span: usize) -> Self {
        BandCopies { span, bands: vec![None; span.div_ceil(8192)] }
    }
}

/// One owned scratch chunk: its copied bands and the highest band ever made writable (the
/// `top_band_hint` floor).
struct ScratchChunk {
    copies: BandCopies,
    top_written: usize,
}

#[inline]
pub(crate) fn band_range(span: usize, band: usize) -> (usize, usize) {
    let lo = band.saturating_mul(8192).min(span);
    (lo, (lo + 8192).min(span))
}

/// Diff one chunk's copied bands against `chunk` (its bytes in the world) and build the undo delta.
/// `copies_are_pre`: the copies hold the pre-image and `chunk` the post-image (`EditView`), or the
/// reverse (`ChunkScratch`). Only copied bands are compared — an uncopied band was never written.
///
/// Returns `(delta, pairs)`, `pairs` being every changed byte as `(chunk-relative offset, pre
/// byte)`, or `None` when nothing changed. The delta is `Sparse`, or a band-scoped `Full` over the
/// lowest..highest changed band holding the pre bytes; an uncopied band between those two is
/// unchanged, so its current bytes *are* its pre bytes.
pub(crate) fn band_delta(chunk: &[u8], copies: &BandCopies, copies_are_pre: bool) -> Option<(ChunkDelta, Vec<(u32, u8)>)> {
    debug_assert_eq!(chunk.len(), copies.span);
    let mut pairs: Vec<(u32, u8)> = Vec::new();
    let (mut first, mut last) = (usize::MAX, 0usize);
    for (band, slot) in copies.bands.iter().enumerate() {
        let Some(copy) = slot else { continue };
        let (lo, hi) = band_range(copies.span, band);
        let cur = &chunk[lo..hi];
        let (pre, post): (&[u8], &[u8]) = if copies_are_pre { (copy, cur) } else { (cur, copy) };
        let before = pairs.len();
        let mut i = 0usize;
        while i + 8 <= pre.len() {
            if pre[i..i + 8] != post[i..i + 8] {
                for j in i..i + 8 {
                    if pre[j] != post[j] { pairs.push(((lo + j) as u32, pre[j])); }
                }
            }
            i += 8;
        }
        while i < pre.len() {
            if pre[i] != post[i] { pairs.push(((lo + i) as u32, pre[i])); }
            i += 1;
        }
        if pairs.len() != before {
            first = first.min(band);
            last = last.max(band);
        }
    }
    if pairs.is_empty() { return None; }
    let (rlo, _) = band_range(copies.span, first);
    let (_, rhi) = band_range(copies.span, last);
    let delta = if pairs.len() * 5 < rhi - rlo {
        // shrink_to_fit before the bytes are priced (see `diff_span`).
        pairs.shrink_to_fit();
        ChunkDelta::Sparse(pairs.clone())
    } else {
        let mut data = Vec::with_capacity(rhi - rlo);
        for band in first..=last {
            let (lo, hi) = band_range(copies.span, band);
            match (&copies.bands[band], copies_are_pre) {
                (Some(copy), true) => data.extend_from_slice(copy),
                _ => data.extend_from_slice(&chunk[lo..hi]),
            }
        }
        ChunkDelta::Full(rlo as u32, data)
    };
    Some((delta, pairs))
}

impl<'a> ChunkScratch<'a> {
    /// Own each listed chunk (copying nothing). Coordinates the world has no chunk for are skipped
    /// (reads there already returned air, writes there were already dropped).
    pub(crate) fn new(base: &'a LoadedWorld, chunks: &[(i32, i32)]) -> Self {
        let mut owned: FxHashMap<(i32, i32), ScratchChunk> = FxHashMap::default();
        for &(cx, cy) in chunks {
            if owned.contains_key(&(cx, cy)) { continue; }
            let Some((a, e)) = base.chunk_range(cx, cy) else { continue };
            owned.insert((cx, cy), ScratchChunk { copies: BandCopies::new(e - a), top_written: 0 });
        }
        ChunkScratch { base, owned, copied: 0 }
    }

    /// Bytes held by copied bands (18.0 `sculpt_scratch` counter). Only meaningful *after* the
    /// stamp has run — construction copies nothing.
    pub(crate) fn buf_len(&self) -> usize { self.copied }

    /// Drop the borrow of the world the copies came from, keeping the copies. This is what lets
    /// the compute phase run under a read guard and the commit under a write guard.
    pub(crate) fn into_chunks(self) -> ScratchChunks {
        ScratchChunks { owned: self.owned }
    }
}

/// A `ChunkScratch`'s copied bands, detached from the world they were copied out of (audit H1).
pub(crate) struct ScratchChunks {
    owned: FxHashMap<(i32, i32), ScratchChunk>,
}

impl ScratchChunks {
    /// Write every copied band back into `world`, returning one `ChunkSnapshot` per chunk whose
    /// bytes actually changed (the undo delta, holding the *pre*-write bytes). Only copied bands
    /// are compared (`band_delta`). Chunks whose span in `world` no longer matches are skipped
    /// rather than written back at the wrong length.
    pub(crate) fn commit(self, world: &mut LoadedWorld) -> Vec<ChunkSnapshot> {
        let mut out = Vec::new();
        for (&(cx, cy), sc) in self.owned.iter() {
            let Some((addr, cend)) = world.chunk_range(cx, cy) else { continue };
            if cend - addr != sc.copies.span { continue; }
            let Some((delta, pairs)) = band_delta(&world.bytes[addr..cend], &sc.copies, false) else { continue };
            // Write only the bytes that changed (a full-span write would dirty every page of a
            // MAP_SHARED mapping — ROADMAP-EDIT 11.1).
            for &(off, _) in &pairs {
                let off = off as usize;
                let post = sc.copies.bands[off / 8192].as_ref().expect("changed byte lives in a copied band");
                world.bytes[addr + off] = post[off % 8192];
            }
            out.push(ChunkSnapshot { cx, cy, delta });
        }
        // Deterministic order regardless of hash iteration order, so an undo entry's chunk list is
        // reproducible (tests compare them, and `patch_from_chunk_coords` folds them into a rect).
        out.sort_unstable_by_key(|s| (s.cx, s.cy));
        out
    }
}

impl VoxelView for ChunkScratch<'_> {
    #[inline]
    fn num_bands(&self) -> usize { self.base.num_bands }
    #[inline]
    fn chunk_origin(&self) -> (i32, i32) { (self.base.min_x, self.base.min_y) }
    fn chunk_bytes(&self, cx: i32, cy: i32) -> Option<&[u8]> {
        if let Some(sc) = self.owned.get(&(cx, cy)) {
            assert!(sc.copies.bands.iter().all(|b| b.is_none()),
                    "ChunkScratch::chunk_bytes on a chunk with copied bands — use band_bytes");
        }
        self.base.chunk_bytes(cx, cy)
    }
    #[inline]
    fn has_chunk(&self, cx: i32, cy: i32) -> bool { self.base.chunk_range(cx, cy).is_some() }
    #[inline]
    fn band_bytes(&self, cx: i32, cy: i32, band: usize) -> Option<&[u8]> {
        if let Some(sc) = self.owned.get(&(cx, cy)) {
            if let Some(Some(b)) = sc.copies.bands.get(band) { return Some(b); }
        }
        self.base.band_bytes(cx, cy, band)
    }
    #[inline]
    fn top_band_hint(&self, cx: i32, cy: i32) -> usize {
        let h = self.base.top_band_hint(cx, cy);
        match self.owned.get(&(cx, cy)) {
            Some(sc) => h.max(sc.top_written),
            None => h,
        }
    }
}

impl VoxelViewMut for ChunkScratch<'_> {
    fn chunk_bytes_mut(&mut self, _cx: i32, _cy: i32) -> Option<&mut [u8]> {
        unreachable!("ChunkScratch is band-granular — use band_bytes_mut")
    }
    #[inline]
    fn band_bytes_mut(&mut self, cx: i32, cy: i32, band: usize) -> Option<&mut [u8]> {
        let sc = self.owned.get_mut(&(cx, cy))?;
        let (lo, hi) = band_range(sc.copies.span, band);
        if lo >= hi { return Some(&mut []); }
        if sc.copies.bands[band].is_none() {
            let (addr, _) = self.base.chunk_range(cx, cy)?;
            sc.copies.bands[band] = Some(self.base.bytes[addr + lo..addr + hi].into());
            self.copied += hi - lo;
        }
        sc.top_written = sc.top_written.max(band);
        sc.copies.bands[band].as_deref_mut()
    }
}

// ── EditView: copy-on-write, band-granular edit pre-image (ROADMAP-EDIT 18.12) ─────────────────

/// What every `with_edit*` closure edits through: the live world, plus a **copy-on-write pre-image**
/// of exactly the bands the edit writes (audit RAM-1). The first `band_bytes_mut` of a band copies
/// that band's current (= pre-edit) bytes aside and then hands out the *world's* band, so:
///  - the world is the post-image at every instant, and **every read is correct for free** — through
///    the `VoxelView` impl, or through `Deref` to `&LoadedWorld` (`chunk_range`, `bytes[i]` as an
///    rvalue, `surface_z(&*view, ..)`);
///  - the undo pre-image is sized by what the edit **changed**, not by its rect — `set_block_in_band`
///    compares before it asks for a writable band, so a no-op write captures nothing;
///  - an edit that returns `Err` (or trips the limit) is rolled back **exactly** by writing the
///    captured bands back (`with_edit_inner`).
///
/// ⚠️ **`Deref`, deliberately no `DerefMut`.** A raw `view.bytes[i] = v` or a `&mut LoadedWorld`
/// helper call doesn't compile, so no write can bypass the capture — every writer goes through
/// `VoxelViewMut` (`set_block_abs`/`set_block_in_band`/`band_bytes_mut`).
///
/// ⚠️ **`top_band_hint`**: a write can raise terrain above a chunk's cached ceiling, and the next
/// `surface_z` in the same edit (trees stacking, flow, pool) would read the new blocks as air. An
/// override on this view alone isn't enough — `Deref` reads hit the world's own hint cell — so
/// `band_bytes_mut` **raises the world's cell** (`TopBandHints::raise`). Raising is always safe, and
/// no reader can observe it mid-edit (the edit holds the write guard); `with_edit_inner` then
/// invalidates every captured chunk back to `UNKNOWN` before the patch renders.
pub(crate) struct EditView<'w> {
    world: &'w mut LoadedWorld,
    /// Pre-images of every band written so far, per chunk.
    pre: FxHashMap<(i32, i32), BandCopies>,
    /// (cx, cy, band) most recently made writable — the per-voxel hot path is a compare, not a probe.
    last: Option<(i32, i32, usize)>,
    /// Bytes held in `pre` (the 18.0 `edit_preimage` counter).
    captured: usize,
    /// Capture ceiling (`PREIMAGE_GUARD_FACTOR × undo_budget`).
    limit: usize,
    /// A capture would have exceeded `limit`: every later write is dropped and the edit is rolled
    /// back and refused.
    tripped: bool,
    /// Every trailer change the closure made, in order (27.8a-1) — see `RecordOp`.
    rec_log: Vec<RecordOp>,
    /// The trailer as it was before the closure's first record op: what a failed edit restores.
    rec_pre: Option<Trailer>,
    /// `checkpoint` calls so far (37.N5b: every [`CHECKPOINT_EVERY`]th runs the read-side safe point).
    ticks: u32,
}

/// How many [`VoxelViewMut::checkpoint`] calls (one per column of a bulk loop) pass between two
/// looks at the arena's resident bytes (memory plan §4.2 #4).
const CHECKPOINT_EVERY: u32 = 256;

/// What an `EditView` leaves behind once the closure has run.
pub(crate) struct EditCapture {
    pub(crate) pre: FxHashMap<(i32, i32), BandCopies>,
    pub(crate) captured: usize,
    pub(crate) tripped: bool,
    pub(crate) rec_log: Vec<RecordOp>,
    pub(crate) rec_pre: Option<Trailer>,
}

impl EditCapture {
    /// Exact rollback of a failed / panicked / over-limit edit: the trailer first (27.8a-1), then
    /// every captured band. Returns the chunks touched (their derived caches must go).
    pub(crate) fn roll_back(self, world: &mut LoadedWorld) -> Vec<(i32, i32)> {
        if let Some(t) = self.rec_pre { world.trailer = t; }
        rollback_capture(world, &self.pre)
    }
}

impl<'w> EditView<'w> {
    pub(crate) fn new(world: &'w mut LoadedWorld, limit: usize) -> Self {
        EditView { world, pre: FxHashMap::default(), last: None, captured: 0, limit, tripped: false, rec_log: Vec::new(), rec_pre: None, ticks: 0 }
    }

    /// An `EditView` with no capture ceiling — for tests that drive a writer directly.
    #[cfg(test)]
    pub(crate) fn unbounded(world: &'w mut LoadedWorld) -> Self { Self::new(world, usize::MAX) }

    pub(crate) fn into_capture(self) -> EditCapture {
        EditCapture { pre: self.pre, captured: self.captured, tripped: self.tripped, rec_log: self.rec_log, rec_pre: self.rec_pre }
    }

    /// Test-only raw byte write at absolute offset `abs` (which must lie inside a chunk), captured
    /// like any other write — the replacement for the old `world.bytes[i] = v` in test closures.
    #[cfg(test)]
    pub(crate) fn set_byte(&mut self, abs: usize, v: u8) {
        let (cx, cy, addr) = self.world.chunk_map.iter()
            .map(|(&(cx, cy), &addr)| (cx, cy, addr))
            .find(|&(cx, cy, addr)| abs >= addr && abs < addr + self.world.span_of(cx, cy))
            .expect("set_byte: offset is not inside any chunk");
        let off = abs - addr;
        if self.world.bytes[abs] == v { return; }
        if let Some(b) = self.band_bytes_mut(cx, cy, off / 8192) { b[off % 8192] = v; }
    }
}

impl std::ops::Deref for EditView<'_> {
    type Target = LoadedWorld;
    #[inline]
    fn deref(&self) -> &LoadedWorld { self.world }
}

impl VoxelView for EditView<'_> {
    #[inline]
    fn num_bands(&self) -> usize { self.world.num_bands }
    #[inline]
    fn chunk_origin(&self) -> (i32, i32) { (self.world.min_x, self.world.min_y) }
    #[inline]
    fn chunk_bytes(&self, cx: i32, cy: i32) -> Option<&[u8]> { self.world.chunk_bytes(cx, cy) }
    #[inline]
    fn has_chunk(&self, cx: i32, cy: i32) -> bool { self.world.chunk_range(cx, cy).is_some() }
    #[inline]
    fn band_bytes(&self, cx: i32, cy: i32, band: usize) -> Option<&[u8]> { self.world.band_bytes(cx, cy, band) }
    #[inline]
    fn top_band_hint(&self, cx: i32, cy: i32) -> usize { self.world.top_band_hint(cx, cy) }
}

impl VoxelViewMut for EditView<'_> {
    /// **Safe point 4, the read side (37.N5b, memory plan §4.2).** A bulk loop that mostly *reads*
    /// (a ⌘A replace that changes 1 %) decodes every column it passes into the arena without ever
    /// capturing a band, so `band_bytes_mut`'s hook never runs. Every [`CHECKPOINT_EVERY`] columns this
    /// evicts clean slots once resident passes the hard limit; the edit's own pinned slots stay.
    #[inline]
    fn checkpoint(&mut self) {
        self.ticks = self.ticks.wrapping_add(1);
        if self.ticks.is_multiple_of(CHECKPOINT_EVERY) && self.world.bytes.as_arena().is_some() {
            emod_native::mid_edit_read(self.world);
        }
    }

    /// Correct but not lean: captures every band of the chunk. Nothing calls it today; it exists so
    /// a whole-chunk writer is still *correct* under the view.
    fn chunk_bytes_mut(&mut self, cx: i32, cy: i32) -> Option<&mut [u8]> {
        let (a, e) = self.world.chunk_range(cx, cy)?;
        for band in 0..(e - a).div_ceil(8192) {
            self.band_bytes_mut(cx, cy, band)?;
        }
        Some(&mut self.world.bytes[a..e])
    }

    #[inline]
    fn band_bytes_mut(&mut self, cx: i32, cy: i32, band: usize) -> Option<&mut [u8]> {
        if self.tripped { return None; }
        let (a, e) = self.world.chunk_range(cx, cy)?;
        let (lo, hi) = band_range(e - a, band);
        if lo >= hi { return Some(&mut []); }
        if self.last != Some((cx, cy, band)) {
            let copies = self.pre.entry((cx, cy)).or_insert_with(|| BandCopies::new(e - a));
            if copies.bands[band].is_none() {
                if self.captured + (hi - lo) > self.limit {
                    self.tripped = true;
                    return None;
                }
                copies.bands[band] = Some(self.world.bytes[a + lo..a + hi].into());
                self.captured += hi - lo;
                // 37.N3: one huge edit on an arena spills (and evicts clean slots) as it goes, so it
                // can't hold much more than the cap's hard limit. Sound mid-edit: the pre-image above
                // is already captured, and the slice below re-pins this slot.
                if self.world.bytes.as_arena().is_some() {
                    emod_native::mid_edit(self.world);
                }
            }
            self.last = Some((cx, cy, band));
        }
        self.world.top_bands.raise(cx, cy, band);
        Some(&mut self.world.bytes[a + lo..a + hi])
    }
}

// ── Record lifecycle (27.8a-1): the op log, the air rule, undo/redo replay ─────────────────────
//
// ⚠️ Everything between this banner and "end record writers" is the **only** code that mutates
// `world.trailer` outside load (sidecar adoption), journal replay and tests:
// `test_trailer_mutators_stay_in_the_funnel` greps for it. A record write anywhere else would
// change what a save writes with no undo entry, no dirty mark and no `records.seq` bump.

/// One logged trailer change (`stage27-build-plan` §1.1). Every variant carries the record(s) by
/// value, so applying it backwards is exact: `edit + undo ⇒ Trailer::encode()` byte-identical (T6).
/// `UndoEntry.records` holds an edit's ops **forward** on both stacks; undo applies them inverted
/// in reverse order, redo forward in order.
#[derive(Clone, Debug)]
pub(crate) enum RecordOp {
    SignInserted { i: usize, sign: trailer::Sign },
    SignRemoved { i: usize, sign: trailer::Sign },
    SignReplaced { i: usize, old: trailer::Sign, new: trailer::Sign },
    CmdInserted { i: usize, cmd: Box<trailer::Cmd> },
    CmdRemoved { i: usize, cmd: Box<trailer::Cmd> },
    CmdReplaced { i: usize, old: Box<trailer::Cmd>, new: Box<trailer::Cmd> },
    /// The air rule's drops as one op (`Trailer::remove_many`, one reindex for a delete over a
    /// sign field). Indices are as they were before the removal, ascending.
    Dropped { signs: Vec<(usize, trailer::Sign)>, cmds: Vec<(usize, trailer::Cmd)> },
}

/// Undo-budget price of one record (record bytes + index entries + spine), plan §1.2 step 4.
pub(crate) const UNDO_SIGN_BYTES: usize = 160;
pub(crate) const UNDO_CMD_BYTES: usize = 560;

impl RecordOp {
    /// What this op costs on an undo stack.
    pub(crate) fn undo_bytes(&self) -> usize {
        match self {
            RecordOp::SignInserted { .. } | RecordOp::SignRemoved { .. } => UNDO_SIGN_BYTES,
            RecordOp::SignReplaced { .. } => 2 * UNDO_SIGN_BYTES,
            RecordOp::CmdInserted { .. } | RecordOp::CmdRemoved { .. } => UNDO_CMD_BYTES,
            RecordOp::CmdReplaced { .. } => 2 * UNDO_CMD_BYTES,
            RecordOp::Dropped { signs, cmds } => signs.len() * UNDO_SIGN_BYTES + cmds.len() * UNDO_CMD_BYTES,
        }
    }

    /// Apply to `t`, forward (`true`: redo) or as its inverse (`false`: undo).
    fn apply(&self, t: &mut Trailer, forward: bool) -> Result<(), trailer::Refusal> {
        use RecordOp::*;
        match (self, forward) {
            (SignInserted { i, sign }, true) | (SignRemoved { i, sign }, false) => t.insert_sign_at(*i, sign.clone()),
            (SignRemoved { i, .. }, true) | (SignInserted { i, .. }, false) => t.remove_sign(*i).map(drop),
            (SignReplaced { i, new, .. }, true) | (SignReplaced { i, old: new, .. }, false) => t.replace_sign(*i, new.clone()).map(drop),
            (CmdInserted { i, cmd }, true) | (CmdRemoved { i, cmd }, false) => t.insert_cmd_at(*i, (**cmd).clone()),
            (CmdRemoved { i, .. }, true) | (CmdInserted { i, .. }, false) => t.remove_cmd(*i).map(drop),
            (CmdReplaced { i, new, .. }, true) | (CmdReplaced { i, old: new, .. }, false) => t.replace_cmd(*i, (**new).clone()).map(drop),
            (Dropped { signs, cmds }, true) => {
                let si: Vec<usize> = signs.iter().map(|(i, _)| *i).collect();
                let ci: Vec<usize> = cmds.iter().map(|(i, _)| *i).collect();
                t.remove_many(&si, &ci).map(drop)
            }
            (Dropped { signs, cmds }, false) => t.insert_many(signs, cmds),
        }
    }
}

/// Replay an entry's ops: redo applies them in order, undo their inverses in reverse. A refusal
/// means the trailer no longer matches the history (it can't happen while every write goes
/// through the funnel): logged and skipped, never a half-failed undo. Returns whether anything
/// was replayed.
pub(crate) fn replay_records(t: &mut Trailer, ops: &[RecordOp], forward: bool) -> bool {
    let mut run = |op: &RecordOp| {
        if let Err(e) = op.apply(t, forward) {
            timing_log!("[UNDO] record op {op:?} refused on {} ({e}); skipped", if forward { "redo" } else { "undo" });
        }
    };
    if forward { ops.iter().for_each(&mut run) } else { ops.iter().rev().for_each(&mut run) }
    !ops.is_empty()
}

/// What an edit did to the records, on every `EditResult` (plan §3.4 / §1.2 step 5). `seq` is
/// `DirtyState::records_seq` after the edit: the frontend refetches `get_records` when it moves.
/// The `dropped_*` counts are the air rule's plus Reset Land's (`drop_records_in`, 40.3); explicit
/// removals and undo/redo don't toast (O7).
#[derive(Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RecordChange {
    pub(crate) seq: u64,
    pub(crate) dropped_signs: u32,
    pub(crate) dropped_cmds: u32,
}

// The record writers a `with_edit*` closure uses (27.8b's tools are the first production callers;
// 27.8a-2's paste rule the next). Each applies to the world's trailer at once — later reads in the
// same closure see it — and logs the op; the first one also snapshots the trailer so a failed edit
// restores it exactly, `is_touched()` included (test 1.5-c). Refusals change nothing and log
// nothing.
#[cfg_attr(not(test), allow(dead_code))]
impl EditView<'_> {
    fn rec_begin(&mut self) {
        if self.rec_pre.is_none() {
            self.rec_pre = Some(self.world.trailer.clone());
        }
    }

    pub(crate) fn add_sign(&mut self, anchor: trailer::Pos, a: i32, b: i32, c: i32, text: &[u8]) -> Result<usize, trailer::Refusal> {
        self.rec_begin();
        let i = self.world.trailer.add_sign(anchor, a, b, c, text)?;
        self.rec_log.push(RecordOp::SignInserted { i, sign: self.world.trailer.signs()[i].clone() });
        Ok(i)
    }

    pub(crate) fn remove_sign(&mut self, i: usize) -> Result<trailer::Sign, trailer::Refusal> {
        self.rec_begin();
        let sign = self.world.trailer.remove_sign(i)?;
        self.rec_log.push(RecordOp::SignRemoved { i, sign: sign.clone() });
        Ok(sign)
    }

    pub(crate) fn set_sign_text(&mut self, i: usize, text: &[u8]) -> Result<(), trailer::Refusal> {
        self.rec_begin();
        let old = self.world.trailer.signs().get(i).cloned();
        self.world.trailer.set_sign_text(i, text)?;
        let (old, new) = (old.expect("set_sign_text succeeded"), self.world.trailer.signs()[i].clone());
        self.rec_log.push(RecordOp::SignReplaced { i, old, new });
        Ok(())
    }

    pub(crate) fn set_sign_colour(&mut self, i: usize, b: i32) -> Result<(), trailer::Refusal> {
        self.rec_begin();
        let old = self.world.trailer.signs().get(i).cloned();
        self.world.trailer.set_sign_colour(i, b)?;
        let (old, new) = (old.expect("set_sign_colour succeeded"), self.world.trailer.signs()[i].clone());
        self.rec_log.push(RecordOp::SignReplaced { i, old, new });
        Ok(())
    }

    pub(crate) fn add_cmd(&mut self, block: trailer::Pos, script: &[u8]) -> Result<usize, trailer::Refusal> {
        self.rec_begin();
        let i = self.world.trailer.add_cmd(block, script)?;
        self.rec_log.push(RecordOp::CmdInserted { i, cmd: Box::new(self.world.trailer.cmds()[i].clone()) });
        Ok(i)
    }

    pub(crate) fn remove_cmd(&mut self, i: usize) -> Result<trailer::Cmd, trailer::Refusal> {
        self.rec_begin();
        let cmd = self.world.trailer.remove_cmd(i)?;
        self.rec_log.push(RecordOp::CmdRemoved { i, cmd: Box::new(cmd.clone()) });
        Ok(cmd)
    }

    pub(crate) fn set_cmd_script(&mut self, i: usize, script: &[u8]) -> Result<(), trailer::Refusal> {
        self.rec_begin();
        let old = self.world.trailer.cmds().get(i).cloned();
        self.world.trailer.set_cmd_script(i, script)?;
        let (old, new) = (old.expect("set_cmd_script succeeded"), self.world.trailer.cmds()[i].clone());
        self.rec_log.push(RecordOp::CmdReplaced { i, old: Box::new(old), new: Box::new(new) });
        Ok(())
    }

    /// Reset Land's record rule (40.3, owner answer f): drop every sign and command block whose
    /// anchor `inside` accepts, as one `RecordOp::Dropped` (`remove_many`, one reindex) that undo
    /// restores byte-exact. `finish_edit` counts it into `EditResult.records` for the toast. An
    /// opaque trailer is left alone (T8). Returns `(signs, cmds)` dropped.
    pub(crate) fn drop_records_in(&mut self, inside: impl Fn(trailer::Pos) -> bool) -> (u32, u32) {
        let t = &self.world.trailer;
        if !t.parsed() { return (0, 0); }
        let si: Vec<usize> = t.signs().iter().enumerate().filter(|(_, s)| inside(s.pos)).map(|(i, _)| i).collect();
        let ci: Vec<usize> = t.cmds().iter().enumerate().filter(|(_, c)| inside(c.pos)).map(|(i, _)| i).collect();
        if si.is_empty() && ci.is_empty() { return (0, 0); }
        self.rec_begin();
        match self.world.trailer.remove_many(&si, &ci) {
            Ok((signs, cmds)) => {
                let n = (signs.len() as u32, cmds.len() as u32);
                self.rec_log.push(RecordOp::Dropped { signs: si.into_iter().zip(signs).collect(), cmds: ci.into_iter().zip(cmds).collect() });
                n
            }
            Err(e) => {
                timing_log!("[EDIT] drop_records_in: remove_many refused ({e}); records kept");
                (0, 0)
            }
        }
    }
}

