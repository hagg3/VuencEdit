//! 37.N5a: the transient one-column view and the whole-world readers built on it (plan
//! `TEST WORLDS/emod-native-memory-plan-2026-11-18.md` §2, §3).
//!
//! **The problem.** On a native `.emod` the arena (`world_arena.rs`) decodes a column into a slot
//! the first time anything reads it, and a slot stays resident until a trim evicts it. That is
//! right for a close-zoom tile or the 3D view, which re-read the same columns. It is wrong for a
//! pass that touches *every* column once (the zoomed-out map, the upload thumbnail, the verify
//! pass): a fit-to-window view of a 72k-column world would decode ≈ 1.6 GB into the arena.
//!
//! **`ColumnView`** is a [`VoxelView`] over exactly one column, valid for one closure call:
//!
//! * *Mapped world, or an arena slot that is already decoded*: it borrows the bytes (zero copy).
//!   **R1:** a decoded slot is always read from the arena, because a pinned slot holds unsaved
//!   edits the snapshot doesn't, and an unpinned decoded slot equals its snapshot decode
//!   (invariant E), so the arena bytes are never wrong.
//! * *An arena slot that is not decoded*: it decodes into a **per-thread scratch** and never
//!   touches the arena (an undecoded slot is never pinned: pinning needs a write, which decodes).
//!
//! **R2** the scratch zeroes exactly the bands the previous column set and this one doesn't (the
//! decode writes only set bands). **R3** no nesting: the scratch is one `RefCell` per thread, so a
//! nested [`with_column`] on a cold column panics on the borrow instead of aliasing it; readers that
//! need two columns at once use [`StripeSource`], which finishes one column before the next.
//! **R4** the caller holds the world's read guard across the closure, so no writer changes the
//! column under it. **R5** the scratch is one column (128 KB at 256z) per thread and only its set
//! bands are ever written, so a thread costs about the occupied bands of the largest column it has
//! seen.

use crate::world_arena::ColumnArena;
use crate::LoadedWorld;
use eden_format::emod::BAND;
use std::cell::RefCell;
use std::sync::OnceLock;
use voxel_core::render::{Sample, SampleRow, SampleSource, WorldRow, EMPTY_SAMPLE};
use voxel_core::view::VoxelView;

/// One column, read-only. `chunk_bytes` answers for its own `(cx, cy)` only.
pub(crate) struct ColumnView<'a> {
    world: &'a LoadedWorld,
    cx: i32,
    cy: i32,
    bytes: &'a [u8],
    /// An upper bound on the topmost occupied band of this column (the `VoxelView` contract).
    top_band: usize,
}

impl VoxelView for ColumnView<'_> {
    #[inline]
    fn num_bands(&self) -> usize {
        self.world.num_bands
    }
    #[inline]
    fn chunk_origin(&self) -> (i32, i32) {
        (self.world.min_x, self.world.min_y)
    }
    #[inline]
    fn chunk_bytes(&self, cx: i32, cy: i32) -> Option<&[u8]> {
        (cx == self.cx && cy == self.cy).then_some(self.bytes)
    }
    #[inline]
    fn top_band_hint(&self, cx: i32, cy: i32) -> usize {
        if cx == self.cx && cy == self.cy { self.top_band } else { self.world.num_bands.saturating_sub(1) }
    }
}

/// The per-thread decode target: one column, plus which bands the last decode set.
struct Scratch {
    buf: Vec<u8>,
    /// Bands of `buf` the previous decode wrote (so the next one can zero what it doesn't set).
    mask: u16,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = const { RefCell::new(Scratch { buf: Vec::new(), mask: 0 }) };
}

/// Run `f` over column `(cx, cy)`: `None` if the world has no such chunk. On a cold arena slot the
/// column decodes into this thread's scratch (never into the arena); see the module doc for R1–R5.
pub(crate) fn with_column<R>(world: &LoadedWorld, cx: i32, cy: i32, f: impl FnOnce(&ColumnView<'_>) -> R) -> Option<R> {
    let (addr, end) = world.chunk_range(cx, cy)?;
    let Some(arena) = world.bytes.as_arena() else {
        // Mapped: borrow the chunk exactly as `chunk_bytes` does.
        return Some(f(&ColumnView { world, cx, cy, bytes: &world.bytes[addr..end], top_band: world.top_band_hint(cx, cy) }));
    };
    let Some(slot) = arena.slot_at(addr) else {
        return Some(f(&ColumnView { world, cx, cy, bytes: &world.bytes[addr..end], top_band: world.top_band_hint(cx, cy) }));
    };
    if let Some(bytes) = arena.peek_slot(slot) {
        // R1. The world's hint is the mask for an unpinned slot and a byte scan for a pinned one.
        return Some(f(&ColumnView { world, cx, cy, bytes: &bytes[..end - addr], top_band: world.top_band_hint(cx, cy) }));
    }
    SCRATCH.with(|s| {
        let mut s = s.try_borrow_mut().expect("with_column nested on one thread (R3): use StripeSource");
        let (stride, bands) = (arena.stride(), world.num_bands);
        if s.buf.len() != stride {
            s.buf = vec![0u8; stride];
            s.mask = 0;
        }
        let (_, mask) = arena.decode_into(slot, &mut s.buf);
        // R2: zero what the previous column set and this one doesn't.
        let stale = s.mask & !mask;
        for b in (0..bands.min(16)).filter(|b| stale >> b & 1 != 0) {
            s.buf[b * BAND..(b + 1) * BAND].fill(0);
        }
        s.mask = mask;
        let top = if mask == 0 { 0 } else { 15 - mask.leading_zeros() as usize };
        Some(f(&ColumnView { world, cx, cy, bytes: &s.buf[..end - addr], top_band: top.min(bands.saturating_sub(1)) }))
    })
}

/// Is chunk `(cx, cy)` an arena column that is not decoded (so a read through `ColumnView` decodes
/// into the scratch rather than reading the arena)? `false` for a mapped world, a missing chunk or
/// a decoded / pinned slot.
pub(crate) fn is_cold(world: &LoadedWorld, cx: i32, cy: i32) -> bool {
    let (Some(a), Some((addr, _))) = (world.bytes.as_arena(), world.chunk_range(cx, cy)) else { return false };
    a.slot_at(addr).is_some_and(|i| !a.is_ready(i))
}

impl LoadedWorld {
    /// Would decoding the chunks of the pixel rect `[px1, px2] × [py1, py2]` into the arena cost
    /// more than `limit` bytes? From the index alone (no decode): the set bands of every cold
    /// column × 8 KB (P3 §3.5). Stops counting as soon as it passes `limit`. `false` for a mapped
    /// world, whose reads are file pages.
    pub(crate) fn cold_decode_exceeds(&self, px1: i32, py1: i32, px2: i32, py2: i32, limit: usize) -> bool {
        let Some(a) = self.bytes.as_arena() else { return false };
        let (w, h) = ((self.w_chunks * 16) as i32, (self.h_chunks * 16) as i32);
        let (x1, y1) = (px1.clamp(0, w - 1), py1.clamp(0, h - 1));
        let (x2, y2) = (px2.clamp(0, w - 1), py2.clamp(0, h - 1));
        let mut sum = 0usize;
        for cy in (y1 / 16)..=(y2 / 16) {
            for cx in (x1 / 16)..=(x2 / 16) {
                let Some(&addr) = self.chunk_map.get(&(cx + self.min_x, cy + self.min_y)) else { continue };
                if let Some(i) = a.slot_at(addr) {
                    sum += a.cold_bytes(i);
                    if sum > limit {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// The arena cap/4 limit a cache read may add (P3 §3.5); `usize::MAX` on a mapped world.
    pub(crate) fn cache_read_limit(&self) -> usize {
        self.bytes.as_arena().map_or(usize::MAX, ColumnArena::cap).saturating_div(4)
    }
}

// ── StripeSource (§3.2) ──────────────────────────────────────────────────────────────────────

/// The samples of one chunk row, for every chunk the render touches, on the render's LOD grid.
struct Stripe {
    /// `per_chunk` samples per chunk in x order from `cx0`; [`EMPTY_SAMPLE`] where the world has no
    /// chunk (what [`WorldRow`] answers for one).
    samples: Vec<Sample>,
}

/// A [`SampleSource`] for a top-down render that would otherwise decode more than cap/4 into the
/// arena (P3 §3.2): each chunk row is computed **one column at a time through [`with_column`]**
/// (one decode per cold column, however many of its samples the render asks for), kept for the
/// render, and dropped with it. A render of the whole world is done in bands (the thumbnail), so a
/// source never holds more than a band's samples.
///
/// **Exact by construction, like the overview raster:** a sample is `WorldRow`'s scan over the same
/// bytes (R1), and any sample the stripe doesn't hold (outside the rect it was built for, or off
/// its LOD grid) falls through to the world's own scan.
pub(crate) struct StripeSource<'a> {
    world: &'a LoadedWorld,
    cap: Option<i32>,
    lod: u32,
    /// The grid: samples sit at world pixels `≡ phase (mod lod)`.
    phase_x: u32,
    phase_y: u32,
    /// Chunk-coordinate (absolute) range of the stripes, inclusive.
    cx0: i32,
    cx1: i32,
    cy0: i32,
    /// Samples a chunk holds per axis at most: `⌈16 / lod⌉`.
    per_axis: usize,
    stripes: Box<[OnceLock<Stripe>]>,
}

impl<'a> StripeSource<'a> {
    /// Built for a render of `[px1, px2] × [py1, py2]` at `lod` (the raw arguments the render gets:
    /// the same clamps are applied here). Reaches one `lod` step left of and above the rect for
    /// relief's neighbours.
    pub(crate) fn new(
        world: &'a LoadedWorld, cap: Option<i32>, px1: i32, py1: i32, px2: i32, py2: i32, lod: u32,
    ) -> StripeSource<'a> {
        let lod = lod.clamp(1, crate::MAX_LOD);
        let (w, h) = ((world.w_chunks * 16) as i32, (world.h_chunks * 16) as i32);
        let (x1, y1) = (px1.clamp(0, w - 1), py1.clamp(0, h - 1));
        let (x2, y2) = (px2.clamp(0, w - 1), py2.clamp(0, h - 1));
        let reach = lod as i32;
        let (lo_x, lo_y) = ((x1 - reach).max(0), (y1 - reach).max(0));
        let (cx0, cx1) = (lo_x / 16 + world.min_x, x2 / 16 + world.min_x);
        let (cy0, cy1) = (lo_y / 16 + world.min_y, y2 / 16 + world.min_y);
        StripeSource {
            world,
            cap,
            lod,
            phase_x: x1 as u32 % lod,
            phase_y: y1 as u32 % lod,
            cx0,
            cx1,
            cy0,
            per_axis: 16usize.div_ceil(lod as usize),
            stripes: (cy0..=cy1).map(|_| OnceLock::new()).collect(),
        }
    }

    /// First in-chunk offset on the grid for a chunk whose first pixel is `origin`, and how many.
    #[inline]
    fn axis(&self, origin: u32, phase: u32) -> (usize, usize) {
        let lod = self.lod;
        let first = (phase + lod - origin % lod) % lod;
        if first >= 16 { (0, 0) } else { (first as usize, (15 - first as usize) / lod as usize + 1) }
    }

    /// Compute chunk row `cy`'s stripe: serial on purpose (a nested rayon call inside a `OnceLock`
    /// init can steal a render row that waits on this very lock).
    fn compute(&self, cy: i32) -> Stripe {
        let world = self.world;
        let n = self.per_axis * self.per_axis;
        let chunks = (self.cx1 - self.cx0 + 1) as usize;
        let mut samples = vec![EMPTY_SAMPLE; chunks * n];
        let py0 = ((cy - world.min_y) * 16) as u32;
        let (fy, ny) = self.axis(py0, self.phase_y);
        for (k, cx) in (self.cx0..=self.cx1).enumerate() {
            let px0 = ((cx - world.min_x) * 16) as u32;
            let (fx, nx) = self.axis(px0, self.phase_x);
            let out = &mut samples[k * n..(k + 1) * n];
            with_column(world, cx, cy, |view| {
                for j in 0..ny {
                    let py = py0 + (fy + j * self.lod as usize) as u32;
                    let mut row = WorldRow::new(view, py, self.cap);
                    for i in 0..nx {
                        out[j * self.per_axis + i] = row.sample(px0 + (fx + i * self.lod as usize) as u32);
                    }
                }
            });
        }
        Stripe { samples }
    }
}

impl SampleSource for StripeSource<'_> {
    type Row<'r> = StripeRow<'r> where Self: 'r;
    fn row(&self, py: u32) -> StripeRow<'_> {
        StripeRow {
            src: self,
            py,
            fallback: WorldRow::new(self.world, py, self.cap),
            stripe: None,
            stripe_ok: None,
        }
    }
}

pub(crate) struct StripeRow<'a> {
    src: &'a StripeSource<'a>,
    py: u32,
    fallback: WorldRow<'a, LoadedWorld>,
    /// The stripe for this row's chunk row, fetched on the first sample (creating a row touches
    /// nothing, as `SampleSource::row` requires).
    stripe: Option<&'a Stripe>,
    /// `Some(false)` once this row is known to be off the grid or outside the stripes.
    stripe_ok: Option<bool>,
}

impl SampleRow for StripeRow<'_> {
    #[inline]
    fn sample(&mut self, px: u32) -> Sample {
        let s = self.src;
        let w = s.world;
        let ok = *self.stripe_ok.get_or_insert_with(|| {
            let cy = (self.py / 16) as i32 + w.min_y;
            let in_rows = cy >= s.cy0 && ((cy - s.cy0) as usize) < s.stripes.len();
            let on_grid = self.py % s.lod == s.phase_y;
            if in_rows && on_grid {
                self.stripe = Some(s.stripes[(cy - s.cy0) as usize].get_or_init(|| s.compute(cy)));
            }
            in_rows && on_grid
        });
        let cx = (px / 16) as i32 + w.min_x;
        if ok && px % s.lod == s.phase_x && cx >= s.cx0 && cx <= s.cx1 {
            let lx = (px % 16) as usize;
            let ly = (self.py % 16) as usize;
            let (fx, _) = s.axis(((cx - w.min_x) * 16) as u32, s.phase_x);
            let (fy, _) = s.axis(((self.py / 16) * 16) as u32, s.phase_y);
            let (i, j) = ((lx - fx) / s.lod as usize, (ly - fy) / s.lod as usize);
            let n = s.per_axis * s.per_axis;
            return self.stripe.expect("stripe fetched")
                .samples[(cx - s.cx0) as usize * n + j * s.per_axis + i];
        }
        self.fallback.sample(px)
    }
}
