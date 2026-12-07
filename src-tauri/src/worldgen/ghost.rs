//! Stage 40.1: the ghost layer's backend. A preview, on the 2D map, of the land the world's
//! generator would make in a ring around the saved land and the edges of holes inside it
//! (plan `TEST WORLDS/ghost-reset-plan-2026-11-23.md` §1-2).
//!
//! The ghost is its **own layer end to end**: own command, own cache (`WorldState.ghost`, not
//! `LoadedWorld`), and it never touches `LoadedWorld.overview`/`top_bands`/`invalidate_derived`.
//!
//! A ghost *cell* is the 256 column [`Sample`]s of the chunk the fill would write: the whole chunk
//! is generated with the fill Materialize uses (`fill_classic_chunk` / `generate_flat_chunk` /
//! the template column, 64z into the lower four bands) and scanned with `voxel_core`'s own column
//! scan, so a ghost pixel is what `fetch_tile` draws after Materialize. The fill itself is
//! [`FillPlan`] from the per-world cache (`cached_fill_plan`), so the ghost can't disagree with
//! Materialize; while a dialog has a seed picked (`set_ghost_pick`) it is Classic land instead.

use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use voxel_core::render::{pixels_patch_styled_from, scan_column, Sample, SampleRow, SampleSource, EMPTY_SAMPLE, MAX_LOD};
use voxel_core::view::ViewMeta;

use super::layout::BAND;
use super::rebuild::{cached_fill_plan, fill_plan, plan_chunk, world_height, FillPlan, Template};
use crate::{is_chunk_coord, read_ws, LoadedWorld, WorldState, CHUNK_COORD_LIMIT};

/// How far the ghost reaches from saved land, in chunks (owner answer a).
pub(crate) const RING_WIDTH: i32 = 8;
/// The ghost cell cache's floor. A cell is 256 samples of 8 bytes. The live cap follows the memory
/// preset's overview budget (`cell_cache_bytes`): a big world's ring is ~20 k cells (41.2).
const CELL_CACHE_MIN_BYTES: usize = 8 << 20;
const CELL_BYTES: usize = 256 * std::mem::size_of::<Sample>();

/// One ghost chunk: its 256 column samples, indexed `lx * 16 + ly`.
pub(crate) type Cell = [Sample; 256];
/// A chunk's cell, or `None` where the fill makes no land.
type MaybeCell = Option<Arc<Cell>>;

/// The cell cache's cap for a memory preset: the overview raster's budget (32 MB default, 64 MB
/// High), never under [`CELL_CACHE_MIN_BYTES`].
pub(crate) fn cell_cache_bytes(overview_budget: usize) -> usize { overview_budget.max(CELL_CACHE_MIN_BYTES) }

// ── The ring ────────────────────────────────────────────────────────────────────────────────

/// Every chunk that is not saved and lies within [`RING_WIDTH`] chunks (Chebyshev) of a saved one,
/// clamped to the file's chunk coordinates (`0..CHUNK_COORD_LIMIT`). Stage 41.1: the ring follows
/// the world's bounding box, not the Expand square (Materialize can write anywhere; a Template
/// plan makes no land off its template, so its cells are simply empty).
pub(crate) struct Ring {
    /// Origin chunk and size of the bitset: the saved bbox padded by the ring width, clamped.
    x0: i32,
    y0: i32,
    w: i32,
    h: i32,
    bits: Vec<u64>,
    /// `(cx0, cy0, cx1, cy1)` of the set bits; `None` for an empty ring.
    pub(crate) bbox: Option<(i32, i32, i32, i32)>,
}

impl Ring {
    /// `width`: how far the ring reaches (the ghost's own is [`RING_WIDTH`]; Expand's Grow uses its N).
    pub(crate) fn compute(saved: impl Iterator<Item = (i32, i32)>, width: i32) -> Ring {
        let saved: Vec<(i32, i32)> = saved.filter(|&(x, y)| is_chunk_coord(x) && is_chunk_coord(y)).collect();
        let pad = width;
        let empty = Ring { x0: 0, y0: 0, w: 0, h: 0, bits: Vec::new(), bbox: None };
        let Some(&(fx, fy)) = saved.first() else { return empty };
        let (mut sx0, mut sy0, mut sx1, mut sy1) = (fx, fy, fx, fy);
        for &(x, y) in &saved {
            sx0 = sx0.min(x); sy0 = sy0.min(y); sx1 = sx1.max(x); sy1 = sy1.max(y);
        }
        // The padded bbox, clamped to valid chunk coordinates.
        let x0 = (sx0 - pad).max(0);
        let y0 = (sy0 - pad).max(0);
        let w = (sx1 + pad).min(CHUNK_COORD_LIMIT - 1) - x0 + 1;
        let h = (sy1 + pad).min(CHUNK_COORD_LIMIT - 1) - y0 + 1;
        let (wu, hu) = (w as usize, h as usize);
        // The saved set on the box padded again by the ring width, so a window centred on any box
        // cell stays in range for the prefix sums.
        let (pw, ph) = (wu + 2 * pad as usize, hu + 2 * pad as usize);
        let mut occ = vec![0u8; pw * ph];
        for &(cx, cy) in &saved {
            occ[(cy - y0 + pad) as usize * pw + (cx - x0 + pad) as usize] = 1;
        }
        // 2-D prefix sums: `ps[y*(pw+1)+x]` = saved count in `[0,x) × [0,y)`.
        let w1 = pw + 1;
        let mut ps = vec![0u32; w1 * (ph + 1)];
        for y in 0..ph {
            let mut row = 0u32;
            for x in 0..pw {
                row += occ[y * pw + x] as u32;
                ps[(y + 1) * w1 + x + 1] = ps[y * w1 + x + 1] + row;
            }
        }
        let count = |xa: usize, ya: usize, xb: usize, yb: usize| -> u32 {
            ps[yb * w1 + xb] + ps[ya * w1 + xa] - ps[ya * w1 + xb] - ps[yb * w1 + xa]
        };
        let mut bits = vec![0u64; (wu * hu).div_ceil(64)];
        let mut bbox: Option<(i32, i32, i32, i32)> = None;
        let span = 2 * pad as usize + 1;
        for iy in 0..hu {
            for ix in 0..wu {
                // Cell (ix, iy) sits at padded (ix + pad, iy + pad); its window is `span` wide.
                if occ[(iy + pad as usize) * pw + ix + pad as usize] != 0 { continue; }
                if count(ix, iy, ix + span, iy + span) == 0 { continue; }
                let i = iy * wu + ix;
                bits[i / 64] |= 1 << (i % 64);
                let (cx, cy) = (x0 + ix as i32, y0 + iy as i32);
                bbox = Some(match bbox {
                    None => (cx, cy, cx, cy),
                    Some((a, b, c, d)) => (a.min(cx), b.min(cy), c.max(cx), d.max(cy)),
                });
            }
        }
        Ring { x0, y0, w, h, bits, bbox }
    }

    pub(crate) fn contains(&self, cx: i32, cy: i32) -> bool {
        let (ix, iy) = (cx - self.x0, cy - self.y0);
        if ix < 0 || iy < 0 || ix >= self.w || iy >= self.h { return false; }
        let i = (iy * self.w + ix) as usize;
        self.bits[i / 64] >> (i % 64) & 1 != 0
    }

    /// Every set cell, row by row.
    pub(crate) fn coords(&self) -> Vec<(i32, i32)> {
        let mut out = Vec::new();
        for (wi, &word) in self.bits.iter().enumerate() {
            let mut m = word;
            while m != 0 {
                let i = wi * 64 + m.trailing_zeros() as usize;
                m &= m - 1;
                out.push((self.x0 + i as i32 % self.w, self.y0 + i as i32 / self.w));
            }
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn count(&self) -> usize {
        self.bits.iter().map(|w| w.count_ones() as usize).sum()
    }
}

// ── The state ───────────────────────────────────────────────────────────────────────────────

/// What a cell's generation depended on: the fill and the world height.
type GhostKey = (FillPlan, i32);

#[derive(Default)]
struct Inner {
    ring: Option<Arc<Ring>>,
    /// A seed a Materialize/Expand dialog has picked (`set_ghost_pick`).
    pick: Option<i32>,
    key: Option<GhostKey>,
    /// Chunk -> (cell or `None` for "the fill makes no land here", last-use tick).
    cells: HashMap<(i32, i32), (MaybeCell, u64)>,
    tick: u64,
}

impl Inner {
    fn evict(&mut self, cap_bytes: usize) {
        if self.cells.len() * CELL_BYTES <= cap_bytes { return; }
        let keep = cap_bytes / CELL_BYTES;
        let mut by_age: Vec<((i32, i32), u64)> = self.cells.iter().map(|(k, v)| (*k, v.1)).collect();
        by_age.sort_unstable_by_key(|&(_, t)| t);
        for (k, _) in by_age.into_iter().take(self.cells.len() - keep) {
            self.cells.remove(&k);
        }
    }
}

/// The ghost's per-world state, interior-mutable so a tile fetch fills it under the **read** guard
/// (as `template_surface_cache` is).
#[derive(Default)]
pub(crate) struct GhostState(Mutex<Inner>);

impl GhostState {
    fn lock(&self) -> MutexGuard<'_, Inner> { self.0.lock().unwrap_or_else(|e| e.into_inner()) }

    /// The world changed (load, close, recovery): forget everything, the dialog's pick included.
    pub(crate) fn clear(&self) { *self.lock() = Inner::default(); }

    /// The template loaded: the cells go; the ring and the pick stay.
    pub(crate) fn clear_cells(&self) {
        let mut g = self.lock();
        g.cells.clear();
        g.key = None;
    }

    pub(crate) fn set_pick(&self, seed: Option<i32>) {
        let mut g = self.lock();
        g.pick = seed;
        g.cells.clear();
        g.key = None;
    }

    #[cfg(test)]
    pub(crate) fn cell_count(&self) -> usize { self.lock().cells.len() }

    /// The dialog's seed pick (45.1's reset test observes it from outside this module).
    #[cfg(test)]
    pub(crate) fn pick(&self) -> Option<i32> { self.lock().pick }
}

// ── Generating a cell ───────────────────────────────────────────────────────────────────────

/// The chunk `plan` would write at `(cx, cy)`, scanned to its 256 column samples. `None`: the fill
/// makes no land there (a template that lacks the chunk). Pure.
pub(crate) fn ghost_cell(
    plan: &FillPlan, height: i32, chunk_size: usize, template: Option<Template<'_>>, cx: i32, cy: i32,
) -> Option<Cell> {
    let buf = plan_chunk(plan, height, chunk_size, template, cx, cy)?;
    let hi_band = chunk_size / BAND;
    let mut cell = [EMPTY_SAMPLE; 256];
    for lx in 0..16 {
        for ly in 0..16 {
            cell[lx * 16 + ly] = scan_column(&buf, lx, ly, hi_band, None);
        }
    }
    Some(cell)
}

// ── The tile ────────────────────────────────────────────────────────────────────────────────

/// A ghost tile: a `PixelPatch` whose origin can be negative (the ring reaches outside the
/// world's bounds), so its header carries `i32` coordinates.
pub(crate) struct GhostPatch {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) lod: u32,
    /// RGBA, row-major; alpha 0 where the ghost has nothing.
    pub(crate) pixels: Vec<u8>,
}

#[derive(serde::Serialize)]
struct GhostHeader { x: i32, y: i32, width: u32, height: u32, lod: u32 }

impl tauri::ipc::IpcResponse for GhostPatch {
    fn body(self) -> tauri::Result<tauri::ipc::InvokeResponseBody> {
        let h = GhostHeader { x: self.x, y: self.y, width: self.width, height: self.height, lod: self.lod };
        crate::ipc_envelope_one(&h, self.pixels)
    }
}

impl GhostPatch {
    fn empty(x: i32, y: i32, lod: u32) -> Self {
        GhostPatch { x, y, width: 1, height: 1, lod, pixels: vec![0; 4] }
    }
}

/// The ghost cells of a tile, in ring-box-local pixel coordinates (origin = the box's NW chunk).
struct GhostSource<'a> {
    cells: &'a FxHashMap<(i32, i32), Arc<Cell>>,
    cx0: i32,
    cy0: i32,
}

struct GhostRow<'a> {
    src: &'a GhostSource<'a>,
    cy: i32,
    ly: usize,
    last_cx: i32,
    cell: Option<&'a Cell>,
}

impl SampleSource for GhostSource<'_> {
    type Row<'a> = GhostRow<'a> where Self: 'a;
    fn row(&self, py: u32) -> GhostRow<'_> {
        GhostRow { src: self, cy: (py / 16) as i32 + self.cy0, ly: (py % 16) as usize, last_cx: i32::MIN, cell: None }
    }
}

impl SampleRow for GhostRow<'_> {
    #[inline]
    fn sample(&mut self, px: u32) -> Sample {
        let cx = (px / 16) as i32 + self.src.cx0;
        if cx != self.last_cx {
            self.last_cx = cx;
            self.cell = self.src.cells.get(&(cx, self.cy)).map(|c| &**c);
        }
        match self.cell {
            Some(c) => c[(px % 16) as usize * 16 + self.ly],
            None => EMPTY_SAMPLE,
        }
    }
}

/// The fill the ghost shows for `ws`'s world: a dialog's picked seed over a world with no
/// generator, else the cached plan. `None`: no ghost (void, or a bundled map with no template).
fn ghost_plan(ws: &WorldState, world: &LoadedWorld) -> Option<FillPlan> {
    let pick = ws.ghost.lock().pick;
    let plan = match pick.map(|s| fill_plan(world, Some(s))) {
        Some(Ok(p)) => p,
        // No pick, or a pick this world can't take (it already has a seed): its own plan.
        _ => cached_fill_plan(ws).ok()?,
    };
    (plan != FillPlan::Template || ws.template_bytes.is_some()).then_some(plan)
}

/// The tile behind `fetch_ghost_tile`, over a borrowed state (so tests drive it directly).
pub(crate) fn ghost_tile(
    ws: &WorldState, x1: i32, y1: i32, x2: i32, y2: i32, lod: u32,
) -> Result<GhostPatch, String> {
    let t0 = std::time::Instant::now();
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    let lod = lod.clamp(1, MAX_LOD);
    let (x1, x2) = (x1.min(x2), x1.max(x2));
    let (y1, y2) = (y1.min(y2), y1.max(y2));
    let empty = || Ok(GhostPatch::empty(x1, y1, lod));
    let Some(plan) = ghost_plan(ws, world) else { return empty() };
    let height = world_height(world);
    let key: GhostKey = (plan, height);

    // The ring (once per world) and the cells already generated, under the cache lock.
    let ring = {
        let mut g = ws.ghost.lock();
        if g.key != Some(key) {
            g.cells.clear();
            g.key = Some(key);
        }
        g.ring.get_or_insert_with(|| Arc::new(Ring::compute(world.chunk_map.keys().copied(), RING_WIDTH))).clone()
    };
    let Some((rx0, ry0, rx1, ry1)) = ring.bbox else { return empty() };

    // Clamp the request to the ring box in map-local pixels, keeping the tile's sampling phase
    // (the first sample is `x1 + k*lod`), then shift into ring-box-local pixels.
    let (ox, oy) = ((rx0 - world.min_x) * 16, (ry0 - world.min_y) * 16);
    let (bx2, by2) = ((rx1 - world.min_x + 1) * 16 - 1, (ry1 - world.min_y + 1) * 16 - 1);
    // i64 inside: `lo - v` wrapped for a far-negative `v` (audit LV1). The result is in `lo..lo+lod`,
    // so it narrows back to i32 exactly.
    let first = |v: i32, lo: i32| -> i32 {
        if v >= lo { return v; }
        let (v, lo, l) = (v as i64, lo as i64, lod as i64);
        (v + (lo - v + l - 1) / l * l) as i32
    };
    let (sx1, sy1) = (first(x1, ox), first(y1, oy));
    let (sx2, sy2) = (x2.min(bx2), y2.min(by2));
    if sx1 > sx2 || sy1 > sy2 { return empty(); }
    let (lx1, ly1, lx2, ly2) = (sx1 - ox, sy1 - oy, sx2 - ox, sy2 - oy);
    let (width, height_px) = (((lx2 - lx1) / lod as i32 + 1) as u32, ((ly2 - ly1) / lod as i32 + 1) as u32);

    // The ring chunks the sampled grid touches, with one step of apron before the first sample
    // (relief reads a pixel's west and north neighbours). At LOD >= 16 that is a sparse grid.
    let chunks_along = |l1: i32, n: u32, c0: i32| {
        let mut v: Vec<i32> = Vec::new();
        for k in -1..=n as i32 {
            let l = l1 + k * lod as i32;
            if l < 0 { continue; }
            let c = l / 16 + c0;
            if v.last() != Some(&c) { v.push(c); }
        }
        v
    };
    let (cxs, cys) = (chunks_along(lx1, width, rx0), chunks_along(ly1, height_px, ry0));
    let mut cells: FxHashMap<(i32, i32), Arc<Cell>> = FxHashMap::default();
    let mut missing: Vec<(i32, i32)> = Vec::new();
    {
        let mut g = ws.ghost.lock();
        g.tick += 1;
        let tick = g.tick;
        for &cy in &cys {
            for &cx in &cxs {
                if !ring.contains(cx, cy) { continue; }
                match g.cells.get_mut(&(cx, cy)) {
                    Some((cell, t)) => {
                        *t = tick;
                        if let Some(c) = cell { cells.insert((cx, cy), c.clone()); }
                    }
                    None => missing.push((cx, cy)),
                }
            }
        }
    }

    // Generate the rest in parallel (pure fills, nothing re-locks), then publish them.
    let template = ws.template_bytes.as_ref().map(|t| (t.as_ref().as_ref(), &ws.template_dir));
    let made: Vec<((i32, i32), MaybeCell)> = missing
        .par_iter()
        .map(|&(cx, cy)| ((cx, cy), ghost_cell(&plan, height, world.chunk_size, template, cx, cy).map(Arc::new)))
        .collect();
    {
        let mut g = ws.ghost.lock();
        // A pick or template load may have raced this tile; their key change already emptied the
        // cache, so only insert while the key still matches.
        let keep = g.key == Some(key);
        let tick = g.tick;
        for (k, c) in &made {
            if keep { g.cells.insert(*k, (c.clone(), tick)); }
            if let Some(c) = c { cells.insert(*k, c.clone()); }
        }
        if keep { g.evict(cell_cache_bytes(ws.overview_budget)); }
    }

    let meta = ViewMeta {
        w_chunks: (rx1 - rx0 + 1) as u32,
        h_chunks: (ry1 - ry0 + 1) as u32,
        sky: world.sky,
    };
    let src = GhostSource { cells: &cells, cx0: rx0, cy0: ry0 };
    let r = pixels_patch_styled_from(&src, meta, lx1, ly1, lx2, ly2, ws.map_style().relief, lod);
    crate::timing_log!(
        "[GHOST] tile lod={lod} {width}x{height_px}px  chunks_generated={}  cells={}  ms={}",
        missing.len(), cells.len(), t0.elapsed().as_millis(),
    );
    Ok(GhostPatch { x: r.x as i32 + ox, y: r.y as i32 + oy, width: r.width, height: r.height, lod: r.lod, pixels: r.pixels })
}

/// A ghost tile of the land the world's generator would make around the saved land.
///
/// Coordinates are map-local block pixels like `fetch_tile`'s, but **not clamped to the world**:
/// they may be negative or past its far edge, and are clamped to the ring's bounding box instead
/// (so the patch's `x`/`y` are signed). A 1x1 transparent patch when there is nothing to show
/// (void, a bundled map without its template, an empty ring, a request outside the box).
#[tauri::command(async)]
pub(crate) fn fetch_ghost_tile(
    x1: i32, y1: i32, x2: i32, y2: i32, lod: Option<u32>,
    state: tauri::State<'_, crate::AppState>,
) -> Result<GhostPatch, String> {
    let ws = read_ws(&state);
    ghost_tile(&ws, x1, y1, x2, y2, lod.unwrap_or(1))
}

/// A seed a Materialize/Expand dialog has picked: the ghost shows that Classic land instead of the
/// world's own plan (`None`: back to it). Empties the cells; the ring stays.
#[tauri::command(async)]
pub(crate) fn set_ghost_pick(seed: Option<i32>, state: tauri::State<'_, crate::AppState>) -> Result<(), String> {
    read_ws(&state).ghost.set_pick(seed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{mmap_from_bytes, world_from};
    use crate::worldgen::classic1x::CLASSIC_CAVES_2011;
    use crate::worldgen::rebuild::tests::{
        bundled_world, classic_world, eden_bytes, flat_params, loaded, tmp,
    };
    use crate::worldgen::rebuild::{materialize_with, VOID_REFUSAL};
    use eden_format::generator::{ClassicGen, Generator};
    use voxel_core::render::MapStyle;

    type TemplateParts = (Vec<u8>, FxHashMap<(i32, i32), usize>);

    /// A `WorldState` holding `world` (and `template`, when given).
    fn state_with(world: LoadedWorld, template: Option<TemplateParts>) -> WorldState {
        let mut ws = WorldState::new();
        ws.world = Some(world);
        if let Some((bytes, dir)) = template {
            ws.template_bytes = Some(Arc::new(mmap_from_bytes(bytes).make_read_only().unwrap()));
            ws.template_dir = dir;
        }
        ws
    }

    fn seed0_world() -> LoadedWorld {
        loaded(eden_bytes(&[0u8; 192], &[((4096, 4096), vec![7u8; 4 * BAND])]))
    }

    fn ring_of(ws: &WorldState) -> Arc<Ring> {
        let world = ws.world.as_ref().unwrap();
        Arc::new(Ring::compute(world.chunk_map.keys().copied(), RING_WIDTH))
    }

    /// The whole ring box as one tile, in map-local pixels.
    fn full_tile(ws: &WorldState, lod: u32) -> GhostPatch {
        let w = ws.world.as_ref().unwrap();
        let (x0, y0, x1, y1) = ring_of(ws).bbox.expect("a ring");
        ghost_tile(
            ws, (x0 - w.min_x) * 16, (y0 - w.min_y) * 16,
            (x1 - w.min_x + 1) * 16 - 1, (y1 - w.min_y + 1) * 16 - 1, lod,
        ).unwrap()
    }

    fn alpha(p: &GhostPatch, k: u32, j: u32) -> u8 { p.pixels[((j * p.width + k) * 4 + 3) as usize] }

    // ── the ring ──

    /// A 4x4 world's ring is the 20x20 band minus its 16 chunks; a 40-chunk hole shows an 8-wide
    /// rim; the ring follows the world's bbox (past the old Expand square, clamped to the file's
    /// chunk coordinates); an empty world has no ring.
    #[test]
    fn ghost_ring_follows_the_bbox() {
        let w = classic_world(&ClassicGen::default_new(5), 64, 4);
        assert_eq!(w.chunk_map.len(), 16);
        let r = Ring::compute(w.chunk_map.keys().copied(), RING_WIDTH);
        assert_eq!(r.count(), 20 * 20 - 16);
        assert_eq!(r.bbox, Some((4094 - 8, 4094 - 8, 4097 + 8, 4097 + 8)));
        assert!(!r.contains(4095, 4095), "a saved chunk is never ring");
        assert!(r.contains(4094 - 8, 4094) && !r.contains(4094 - 9, 4094));

        // A 100x100 land with a 40x40 hole: the hole shows only an 8-wide rim (40² - 24²).
        let saved = (4046..4146).flat_map(|y| (4046..4146).map(move |x| (x, y)))
            .filter(|&(x, y)| !((4076..4116).contains(&x) && (4076..4116).contains(&y)));
        let r = Ring::compute(saved, RING_WIDTH);
        let in_hole = (4076..4116).flat_map(|y| (4076..4116).map(move |x| (x, y))).filter(|&(x, y)| r.contains(x, y)).count();
        assert_eq!(in_hole, 40 * 40 - 24 * 24);
        assert!(!r.contains(4095, 4095), "the hole's middle is more than 8 from land");
        assert!(r.contains(4076, 4076) && r.contains(4083, 4095) && !r.contains(4084, 4095));

        // Land beyond the old square (4006..=4185) still gets its ring.
        let r = Ring::compute([(4006, 4006), (4185, 4185), (3003, 4100)].into_iter(), RING_WIDTH);
        let (x0, _, x1, y1) = r.bbox.unwrap();
        assert!(x0 == 3003 - 8 && x1 == 4185 + 8 && y1 == 4185 + 8);
        assert!(r.contains(3003 - 8, 4100) && !r.contains(3003 - 9, 4100) && r.contains(3003, 4101));
        // Land at the file's coordinate edges: the ring is clamped to 0..CHUNK_COORD_LIMIT.
        let r = Ring::compute([(0, 0), (CHUNK_COORD_LIMIT - 1, CHUNK_COORD_LIMIT - 1)].into_iter(), RING_WIDTH);
        let (x0, y0, x1, y1) = r.bbox.unwrap();
        assert!(x0 == 0 && y0 == 0 && x1 == CHUNK_COORD_LIMIT - 1 && y1 == CHUNK_COORD_LIMIT - 1);
        assert!(r.contains(1, 1) && !r.contains(-1, 0) && !r.contains(CHUNK_COORD_LIMIT, 0));
        // No saved land, no ring.
        let r = Ring::compute(std::iter::empty(), RING_WIDTH);
        assert!(r.bbox.is_none() && r.count() == 0 && !r.contains(4095, 4095));
    }

    // ── equal to what Materialize writes ──

    /// Materializes every ring chunk the fill can make into a temp world and checks the ghost tile
    /// against that world's `fetch_tile` pixels: over the new chunks they're equal, over saved
    /// chunks the ghost is transparent. With relief, pixels whose west/north neighbour is saved
    /// land are skipped (the ghost has no neighbour there to shade against).
    fn assert_ghost_equals_materialized(ws: &mut WorldState, pick: Option<i32>, tag: &str) {
        ws.ghost.set_pick(pick);
        let ring = ring_of(ws);
        let world = ws.world.as_ref().unwrap();
        let to_add: Vec<(i32, i32)> = {
            let (x0, y0, x1, y1) = ring.bbox.unwrap();
            (y0..=y1).flat_map(|y| (x0..=x1).map(move |x| (x, y))).filter(|&(x, y)| ring.contains(x, y)).collect()
        };
        let plan = fill_plan(world, pick).or_else(|_| cached_fill_plan(ws));
        let template = ws.template_bytes.as_ref().map(|t| (t.as_ref().as_ref(), &ws.template_dir));
        let p = tmp(tag);
        materialize_with(&crate::worldgen::write::WriteCtx::default(), p.to_str().unwrap(), world, &to_add, &flat_params(world), plan, template, || false, |_, _, _| {})
            .expect("materialize");
        let out = world_from(std::fs::read(&p).unwrap());
        let _ = std::fs::remove_file(&p);

        for relief in [None, Some(100u8)] {
            ws.view_relief = relief;
            for lod in [1u32, 4] {
                let g = full_tile(ws, lod);
                let r = render_out(&out, relief, lod);
                let mut compared = 0u32;
                for j in 0..g.height {
                    for k in 0..g.width {
                        // The ghost pixel's absolute block, then the same pixel in `out`.
                        let wx = g.x + (k * lod) as i32 + ws.world.as_ref().unwrap().min_x * 16;
                        let wy = g.y + (j * lod) as i32 + ws.world.as_ref().unwrap().min_y * 16;
                        let (cx, cy) = (wx.div_euclid(16), wy.div_euclid(16));
                        let gp = &g.pixels[((j * g.width + k) * 4) as usize..][..4];
                        if world_has(ws, cx, cy) {
                            assert_eq!(gp[3], 0, "{tag}: ghost over saved chunk ({cx},{cy})");
                            continue;
                        }
                        if relief.is_some() && (world_has(ws, (wx - lod as i32).div_euclid(16), cy)
                            || world_has(ws, cx, (wy - lod as i32).div_euclid(16))) {
                            continue;
                        }
                        let (ox, oy) = (wx - out.min_x * 16, wy - out.min_y * 16);
                        let want: [u8; 4] = if ox < 0 || oy < 0 || ox >= out.w_chunks as i32 * 16 || oy >= out.h_chunks as i32 * 16 {
                            [0; 4]
                        } else {
                            let (ok, oj) = (ox as u32 / lod, oy as u32 / lod);
                            assert_eq!((ox as u32 % lod, oy as u32 % lod), (0, 0));
                            r.pixels[((oj * r.width + ok) * 4) as usize..][..4].try_into().unwrap()
                        };
                        assert_eq!(gp, want, "{tag}: relief={relief:?} lod={lod} px=({wx},{wy})");
                        compared += (want[3] == 255) as u32;
                    }
                }
                assert!(compared > 0, "{tag}: nothing compared (lod {lod})");
            }
        }
        ws.view_relief = None;
    }

    fn world_has(ws: &WorldState, cx: i32, cy: i32) -> bool {
        ws.world.as_ref().unwrap().chunk_map.contains_key(&(cx, cy))
    }

    fn render_out(out: &LoadedWorld, relief: Option<u8>, lod: u32) -> voxel_core::render::Raster {
        let (w, h) = (out.w_chunks as i32 * 16, out.h_chunks as i32 * 16);
        voxel_core::render::pixels_patch_styled(out, out.meta(), 0, 0, w - 1, h - 1, MapStyle { cap: None, relief }, lod)
    }

    /// 41.2: the cache cap follows the overview budget, never under the 8 MB floor.
    #[test]
    fn cell_cache_cap_follows_the_budget() {
        assert_eq!(cell_cache_bytes(4 << 20), 8 << 20);
        assert_eq!(cell_cache_bytes(64 << 20), 64 << 20);
        let mut inner = Inner::default();
        for i in 0..100 { inner.cells.insert((i, 0), (None, i as u64)); }
        inner.evict(40 * CELL_BYTES);
        assert_eq!(inner.cells.len(), 40);
        assert!(inner.cells.contains_key(&(99, 0)) && !inner.cells.contains_key(&(0, 0)));
    }

    /// 41.2 measurement (run with `--ignored --nocapture`): one 256z Classic `ghost_cell`.
    #[test]
    #[ignore]
    fn measure_ghost_cell_256z() {
        let g = ClassicGen { scale4: 16, caves: CLASSIC_CAVES_2011, ..ClassicGen::default_new(777) };
        let plan = FillPlan::Classic { g, source: eden_format::generator::Source::Mirror, land: crate::worldgen::landcheck::Land::Matches };
        let t = std::time::Instant::now();
        let n = 64;
        for i in 0..n { ghost_cell(&plan, 256, 128 * 1024, None, 4000 + i, 4000); }
        eprintln!("ghost_cell 256z: {:.1} ms each (single thread)", t.elapsed().as_secs_f64() * 1000.0 / n as f64);
    }

    /// Plan §4: Classic 64z 1x, Classic 256z 4x, seed 0 and a bundled-map world with a template.
    #[test]
    fn ghost_equals_materialized_land() {
        let mut ws = state_with(classic_world(&ClassicGen::default_new(1_234_567), 64, 2), None);
        assert_ghost_equals_materialized(&mut ws, None, "gh_classic64");

        let g4 = ClassicGen { scale4: 16, caves: CLASSIC_CAVES_2011, ..ClassicGen::default_new(777) };
        let mut ws = state_with(classic_world(&g4, 256, 1), None);
        assert_ghost_equals_materialized(&mut ws, None, "gh_classic256");

        let mut ws = state_with(seed0_world(), None);
        assert_ghost_equals_materialized(&mut ws, None, "gh_flat");
        assert_ghost_equals_materialized(&mut ws, Some(4242), "gh_picked");

        for bands in [4usize, 16] {
            let (w, tmpl, tdir) = bundled_world(&vec![7u8; bands * BAND]);
            let mut ws = state_with(w, Some((tmpl, tdir)));
            assert_ghost_equals_materialized(&mut ws, None, &format!("gh_bundled{bands}"));
        }
    }

    /// Every ghost pixel over a saved chunk is transparent, holes inside the land are filled.
    #[test]
    fn ghost_never_covers_a_saved_chunk() {
        // 6x6 land with a 2x2 hole.
        let chunks: Vec<_> = (4093..4099).flat_map(|y| (4093..4099).map(move |x| (x, y)))
            .filter(|&(x, y)| !((4095..4097).contains(&x) && (4095..4097).contains(&y)))
            .map(|k| (k, vec![7u8; 4 * BAND])).collect();
        let ws = state_with(loaded(eden_bytes(&[0u8; 192], &chunks)), None);
        let (mnx, mny) = { let w = ws.world.as_ref().unwrap(); (w.min_x, w.min_y) };
        for lod in [1u32, 2, 16, 32] {
            let g = full_tile(&ws, lod);
            let (mut over_saved, mut over_hole) = (0, 0);
            for j in 0..g.height {
                for k in 0..g.width {
                    let (cx, cy) = ((g.x + (k * lod) as i32).div_euclid(16) + mnx, (g.y + (j * lod) as i32).div_euclid(16) + mny);
                    if world_has(&ws, cx, cy) {
                        assert_eq!(alpha(&g, k, j), 0, "lod {lod}: covers saved ({cx},{cy})");
                        over_saved += 1;
                    } else if (4095..4097).contains(&cx) && (4095..4097).contains(&cy) {
                        assert_eq!(alpha(&g, k, j), 255, "lod {lod}: hole ({cx},{cy}) unfilled");
                        over_hole += 1;
                    }
                }
            }
            assert!(over_saved > 0 && over_hole > 0, "lod {lod}");
        }
        // A tile entirely off the box, and one straddling its negative edge, are well-formed.
        let far = ghost_tile(&ws, -100_000, -100_000, -99_000, -99_000, 1).unwrap();
        assert_eq!((far.width, far.height, far.pixels.len()), (1, 1, 4));
        let edge = ghost_tile(&ws, -500, -500, 40, 40, 4).unwrap();
        assert!(edge.x < 0 || edge.y < 0 || edge.width > 0);
        // Audit LV1: `lo - v` wrapped i32 for a far-negative corner. Must stay well-formed (and not
        // panic in a debug build) at the i32 extremes, whatever the LOD.
        for lod in [1u32, 32] {
            let _ = ghost_tile(&ws, i32::MIN, i32::MIN, 40, 40, lod).unwrap();
            let _ = ghost_tile(&ws, i32::MIN, i32::MIN, i32::MAX, i32::MAX, lod).unwrap();
        }
    }

    /// Ghost fetches over the whole ring leave the overview raster and the hint table untouched:
    /// every `fetch_tile` byte matches a session that never fetched one.
    #[test]
    fn ghost_leaves_the_overview_raster_alone() {
        let bytes = crate::worldgen::rebuild::tests::classic_world_bytes(&ClassicGen::default_new(31), 64, 2);
        let with = state_with(loaded(bytes.clone()), None);
        let without = state_with(loaded(bytes), None);
        for lod in [1u32, 4, 16] {
            full_tile(&with, lod);
        }
        {
            let w = with.world.as_ref().unwrap();
            assert!(w.overview().is_none(), "a ghost fetch must not build the raster");
            for cy in 4090..4100 { for cx in 4090..4100 { assert!(w.top_bands.peek(cx, cy).is_none()); } }
        }
        for ws in [&with, &without] {
            ws.world.as_ref().unwrap().ensure_overview(ws.overview_budget);
        }
        for lod in [1u32, 2, 4, 8] {
            let a = crate::render_pixels_patch_styled(with.world.as_ref().unwrap(), 0, 0, 31, 31, MapStyle::default(), lod);
            let b = crate::render_pixels_patch_styled(without.world.as_ref().unwrap(), 0, 0, 31, 31, MapStyle::default(), lod);
            assert!(a.pixels == b.pixels && (a.x, a.y, a.width, a.height) == (b.x, b.y, b.width, b.height), "lod {lod}");
        }
        let (ra, rb) = (with.world.as_ref().unwrap().overview().unwrap(), without.world.as_ref().unwrap().overview().unwrap());
        // The hit/miss split is a race (parallel rows: whoever fills a chunk's cells first turns the
        // others' misses into hits); the total number of raster samples is not.
        let sum = |c: (u64, u64)| c.0 + c.1;
        assert_eq!(sum(ra.counters()), sum(rb.counters()));
    }

    // ── the pick, and when the cells go ──

    fn tile_bytes(ws: &WorldState) -> Vec<u8> { full_tile(ws, 1).pixels }

    #[test]
    fn ghost_follows_the_pick_and_clears() {
        let ws = state_with(seed0_world(), None);
        let flat = tile_bytes(&ws);
        assert!(flat.chunks(4).any(|p| p[3] == 255));
        assert!(ws.ghost.cell_count() > 0);

        // A pick: Classic land (equal to what Materialize writes with that seed, checked above).
        ws.ghost.set_pick(Some(4242));
        assert_eq!(ws.ghost.cell_count(), 0, "a pick empties the cells");
        let picked = tile_bytes(&ws);
        assert_ne!(picked, flat);
        let g = ClassicGen::default_new(4242);
        let c = ghost_cell(&FillPlan::Classic { g, source: eden_format::generator::Source::Mirror, land: crate::worldgen::landcheck::Land::Matches },
            64, 4 * BAND, None, 4096, 4097).unwrap();
        assert_eq!(c[0], full_cell_sample(&ws, 4096, 4097, 0), "tile cell == classic1x(4242) cell");
        ws.ghost.set_pick(None);
        assert_eq!(tile_bytes(&ws), flat, "None returns to flat");

        // The cells go with the world and the template; the ring is rebuilt for the new world.
        ws.ghost.clear();
        assert_eq!(ws.ghost.cell_count(), 0);
        tile_bytes(&ws);
        ws.ghost.clear_cells();
        assert_eq!(ws.ghost.cell_count(), 0);

        // A pick on a Classic world is ignored (it has its own seed).
        let cw = state_with(classic_world(&ClassicGen::default_new(9), 64, 1), None);
        let own = tile_bytes(&cw);
        cw.ghost.set_pick(Some(4242));
        assert_eq!(tile_bytes(&cw), own);

        // Void: nothing. Bundled map without a template: nothing; with one, land.
        let mut vw = loaded(eden_bytes(&[0u8; 192], &[((4096, 4096), vec![7u8; 4 * BAND])]));
        vw.generator = Generator::Void { raw: vec![2, 0, 1, 0] };
        let vs = state_with(vw, None);
        assert_eq!(cached_fill_plan(&vs).unwrap_err(), VOID_REFUSAL);
        let g = ghost_tile(&vs, 0, 0, 15, 15, 1).unwrap();
        assert!(g.pixels.chunks(4).all(|p| p[3] == 0));
        let (bw, tmpl, tdir) = bundled_world(&vec![7u8; 4 * BAND]);
        let mut bs = state_with(bw, None);
        assert!(tile_bytes(&bs).chunks(4).all(|p| p[3] == 0), "no template, no ghost");
        bs.template_bytes = Some(Arc::new(mmap_from_bytes(tmpl).make_read_only().unwrap()));
        bs.template_dir = tdir;
        bs.ghost.clear_cells(); // what `load_eden_template` does
        assert!(tile_bytes(&bs).chunks(4).any(|p| p[3] == 255), "the template's land shows");
        // A picked seed overrides the bundled map (and a template-less one shows it too).
        bs.template_bytes = None;
        bs.ghost.set_pick(Some(4242));
        assert!(tile_bytes(&bs).chunks(4).any(|p| p[3] == 255));
    }

    /// Sample `idx` of chunk `(cx, cy)` as the current tile cached it.
    fn full_cell_sample(ws: &WorldState, cx: i32, cy: i32, idx: usize) -> Sample {
        let g = ws.ghost.lock();
        g.cells[&(cx, cy)].0.as_ref().unwrap()[idx]
    }
}
