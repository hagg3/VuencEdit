//! Stage 40.3: **Reset Land** (plan `TEST WORLDS/ghost-reset-plan-2026-11-23.md` §3). Puts the
//! selected columns (the rect, clipped by a lasso/wand mask) back to the land the world's generator
//! makes there, **in place, as one undoable edit** through `with_edit_limited`.
//!
//! - **Which columns:** the rect ∩ `active_mask`, **every z** (a reset is of whole columns), in
//!   **saved** chunks only: a missing chunk is Materialize's job and stays missing.
//! - **What goes in:** the cached [`FillPlan`] through [`plan_chunk`], the same function the ghost
//!   draws from, so a reset writes what the ghost showed. Void is refused; a bundled map needs the
//!   template; a template chunk that doesn't exist leaves its columns alone. No seed pick, and the
//!   header is never written (an undoable edit can't own it).
//! - **How:** chunks are generated a batch at a time (rayon, pure fills; nothing re-locks), then
//!   each selected column of each band is **compared first** and copied only on a difference, so
//!   an unchanged band is never captured: a reset over untouched land is a no-op (22.3) and costs
//!   no undo. Bands past a short chunk's span aren't writable, as for every edit.
//! - **Records:** every sign and command block anchored in a reset column is dropped, undoably, as
//!   one `RecordOp::Dropped` (`EditView::drop_records_in`; owner answer f).
//! - **Budget:** the pre-image limit is `undo_budget / 2`, so a reset that passes it can never hit
//!   `finish_edit`'s drop-history path; past it the edit rolls back exactly and is refused with
//!   [`TOO_BIG`].

use rayon::prelude::*;
use rustc_hash::FxHashSet;

use super::layout::BAND;
use super::rebuild::{cached_fill_plan, plan_chunk, world_height, FillPlan, NO_TEMPLATE};
use crate::{
    active_mask, validate_selection, validate_volume, with_edit_limited, write_ws, EditLimit, EditResult, EditView,
    SelectionMask, VoxelView, VoxelViewMut, WorldState,
};

/// Chunks generated per parallel batch: ≤ 8 MB transient at 256z.
const RESET_BATCH: usize = 64;
/// Paint bytes sit this far after a band's type bytes.
const PAINT: usize = 4096;

/// The refusal for a reset whose undo pre-image would pass `undo_budget / 2`.
pub(crate) const TOO_BIG: &str = "Too big to undo. Select a smaller area.";

/// Put the selected columns back to the land the world's generator makes there (one undoable edit).
#[tauri::command(async)]
pub(crate) fn reset_land(
    x1: i32, y1: i32, x2: i32, y2: i32,
    state: tauri::State<'_, crate::AppState>,
) -> Result<EditResult, String> {
    let mut ws = write_ws(&state);
    reset_land_ws(&mut ws, x1, y1, x2, y2)
}

/// [`reset_land`] over a borrowed state, so tests drive it directly.
pub(crate) fn reset_land_ws(ws: &mut WorldState, x1: i32, y1: i32, x2: i32, y2: i32) -> Result<EditResult, String> {
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    let max_z = voxel_core::view::world_max_z(world);
    validate_selection(x1, y1, x2, y2, 0, max_z, crate::WorldLimits::of(Some(world)))?;
    // Bounds the edit's CPU time and patch, as for Delete; the undo limit below bounds its memory.
    validate_volume(x2 - x1 + 1, y2 - y1 + 1, max_z + 1)?;
    let (height, chunk_size) = (world_height(world), world.chunk_size);
    // Void → `VOID_REFUSAL`, before anything is taken or written.
    let plan = cached_fill_plan(ws)?;
    let template = match plan {
        FillPlan::Template => Some((ws.template_bytes.clone().ok_or(NO_TEMPLATE)?, ws.template_dir.clone())),
        _ => None,
    };
    let mask = active_mask(ws, x1, y1, x2, y2);
    let limit = EditLimit { bytes: ws.undo_budget / 2, refusal: TOO_BIG };
    with_edit_limited(ws, "Reset Land", (x1, y1, x2, y2), limit, |view| {
        let tmpl = template.as_ref().map(|(b, d)| (b.as_ref().as_ref(), d));
        reset_columns(view, (x1, y1, x2, y2), mask.as_ref(), |cx, cy| plan_chunk(&plan, height, chunk_size, tmpl, cx, cy));
        Ok(())
    })
}

/// The edit behind Reset Land: every column of `rect` (map-local blocks) that `mask` keeps, in a
/// saved chunk, becomes the matching column of `gen(cx, cy)` (a whole chunk; `None` = leave that
/// chunk alone), all z, block and paint; then the records in those columns go. Stops at the first
/// refused capture (the view tripped its limit; `with_edit_limited` rolls everything back).
pub(crate) fn reset_columns(
    view: &mut EditView,
    (x1, y1, x2, y2): (i32, i32, i32, i32),
    mask: Option<&SelectionMask>,
    gen: impl Fn(i32, i32) -> Option<Vec<u8>> + Sync,
) {
    let t0 = std::time::Instant::now();
    let (mnx, mny) = (view.min_x, view.min_y);
    let (x2, y2) = (x2.min(view.w_chunks as i32 * 16 - 1), y2.min(view.h_chunks as i32 * 16 - 1));
    let (x1, y1) = (x1.max(0), y1.max(0));
    if x1 > x2 || y1 > y2 { return; }
    let selected = |px: i32, py: i32| {
        px >= x1 && px <= x2 && py >= y1 && py <= y2 && mask.is_none_or(|m| m.contains(px, py))
    };
    let chunk_selected = |cx: i32, cy: i32| {
        let (bx, by) = ((cx - mnx) * 16, (cy - mny) * 16);
        (0..16).any(|lx| (0..16).any(|ly| selected(bx + lx, by + ly)))
    };

    let mut chunks: Vec<(i32, i32)> = Vec::new();
    for cy in (y1 / 16 + mny)..=(y2 / 16 + mny) {
        for cx in (x1 / 16 + mnx)..=(x2 / 16 + mnx) {
            if view.has_chunk(cx, cy) && chunk_selected(cx, cy) { chunks.push((cx, cy)); }
        }
    }

    let nb = view.num_bands();
    let mut reset: FxHashSet<(i32, i32)> = FxHashSet::default();
    let mut tripped = false;
    'batches: for batch in chunks.chunks(RESET_BATCH) {
        let made: Vec<Option<Vec<u8>>> = batch.par_iter().map(|&(cx, cy)| gen(cx, cy)).collect();
        for (&(cx, cy), src) in batch.iter().zip(made) {
            let Some(src) = src else { continue };
            reset.insert((cx, cy));
            if !write_columns(view, cx, cy, &src, nb, |lx, ly| selected((cx - mnx) * 16 + lx, (cy - mny) * 16 + ly)) {
                tripped = true;
                break 'batches;
            }
        }
    }
    if tripped { return; }

    view.drop_records_in(|p| {
        reset.contains(&p.column()) && selected(p.x - mnx * 16, p.y - mny * 16)
    });
    crate::timing_log!("[EDIT] reset land: {} chunk(s) generated, {} ms", reset.len(), t0.elapsed().as_millis());
}

/// Copy chunk `(cx, cy)`'s selected columns from `src` (a whole generated chunk), comparing each
/// column's 16 type + 16 paint bytes per band first, so an unchanged band is never captured.
/// `false`: a capture was refused (the view tripped).
fn write_columns(
    view: &mut EditView, cx: i32, cy: i32, src: &[u8], nb: usize, selected: impl Fn(i32, i32) -> bool,
) -> bool {
    for lx in 0..16 {
        for ly in 0..16 {
            if !selected(lx, ly) { continue; }
            // 37.N5b: no band slice is held across this, so a native session may evict what was only read.
            view.checkpoint();
            let col = lx as usize * 256 + ly as usize * 16;
            for band in 0..nb {
                let Some(want) = src.get(band * BAND..(band + 1) * BAND) else { break };
                // A band past a short span reads short (or empty): only the bytes it owns compare.
                let differs = |b: &[u8]| {
                    [col, col + PAINT].iter().any(|&o| (o..o + 16).any(|i| i < b.len() && b[i] != want[i]))
                };
                let Some(b) = view.band_bytes(cx, cy, band) else { break };
                if !differs(b) { continue; }
                let Some(b) = view.band_bytes_mut(cx, cy, band) else { return false };
                for o in [col, col + PAINT] {
                    let end = (o + 16).min(b.len());
                    if o < end { b[o..end].copy_from_slice(&want[o..end]); }
                }
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::mmap_from_bytes;
    use crate::worldgen::rebuild::tests::{bundled_world, chunk_of, classic_world, eden_bytes, legacy_world_bytes, loaded};
    use crate::worldgen::rebuild::{game_flat, VOID_REFUSAL};
    use crate::{set_block_abs, step_history, with_edit, Dir, LoadedWorld};
    use eden_format::generator::{ClassicGen, Generator, DEFAULT_LEVEL_SEED};
    use std::sync::Arc;

    type TemplateParts = (Vec<u8>, rustc_hash::FxHashMap<(i32, i32), usize>);

    fn state_with(world: LoadedWorld, template: Option<TemplateParts>) -> WorldState {
        let mut ws = WorldState::new();
        ws.world = Some(world);
        if let Some((bytes, dir)) = template {
            ws.template_bytes = Some(Arc::new(mmap_from_bytes(bytes).make_read_only().unwrap()));
            ws.template_dir = dir;
        }
        ws
    }

    fn w(ws: &WorldState) -> &LoadedWorld { ws.world.as_ref().unwrap() }

    /// The refusal of an edit expected to fail (`EditResult` has no `Debug` for `unwrap_err`).
    fn refusal(r: Result<EditResult, String>) -> String {
        match r { Err(e) => e, Ok(_) => panic!("expected a refusal") }
    }

    /// The game's flat chunk at 64z.
    fn flat64() -> Vec<u8> { super::super::flat::generate_flat_chunk(0, 0, &game_flat(4 * BAND)) }

    /// A seed-0 64z world of `chunks` (absolute coordinates), each filled with `fill`.
    fn seed0_ws(chunks: &[(i32, i32)], fill: &[u8]) -> WorldState {
        let cs: Vec<_> = chunks.iter().map(|&k| (k, fill.to_vec())).collect();
        state_with(loaded(eden_bytes(&[0u8; 192], &cs)), None)
    }

    /// Every chunk's bytes, keyed by coordinate (backend-agnostic: no whole-image slice).
    fn snapshot(ws: &WorldState) -> Vec<((i32, i32), Vec<u8>)> {
        let world = w(ws);
        let mut keys: Vec<_> = world.chunk_map.keys().copied().collect();
        keys.sort_unstable();
        keys.into_iter().map(|(cx, cy)| ((cx, cy), chunk_of(world, cx, cy).to_vec())).collect()
    }

    /// Column `(lx, ly)` of a chunk: every band's 16 type + 16 paint bytes.
    fn column(chunk: &[u8], lx: usize, ly: usize) -> Vec<u8> {
        let col = lx * 256 + ly * 16;
        (0..chunk.len() / BAND)
            .flat_map(|b| {
                let base = b * BAND + col;
                chunk[base..base + 16].iter().chain(&chunk[base + PAINT..base + PAINT + 16]).copied().collect::<Vec<_>>()
            })
            .collect()
    }

    /// Writes junk into every column of `(x1..=x2, y1..=y2)`, z `zs`, as an ordinary edit.
    fn scribble(ws: &mut WorldState, (x1, y1, x2, y2): (i32, i32, i32, i32), zs: impl Iterator<Item = i32> + Clone) {
        with_edit(ws, "scribble", (x1, y1, x2, y2), |v| {
            for x in x1..=x2 { for y in y1..=y2 { for z in zs.clone() { set_block_abs(v, x, y, z, 9, 5); } } }
            Ok(())
        }).expect("scribble");
    }

    fn put_sign(ws: &mut WorldState, x: i32, y: i32, z: i32, text: &str) {
        let p = w(ws).local_to_record(x, y, z);
        ws.world.as_mut().unwrap().trailer.add_sign(p, 3, 2, 0, text.as_bytes()).expect("add sign");
    }

    fn put_cmd(ws: &mut WorldState, x: i32, y: i32, z: i32) {
        let p = w(ws).local_to_record(x, y, z);
        ws.world.as_mut().unwrap().trailer.add_cmd(p, b"say hi").expect("add cmd");
    }

    fn sign_texts(ws: &WorldState) -> Vec<String> {
        w(ws).trailer.signs().iter().map(|s| String::from_utf8_lossy(s.text()).into_owned()).collect()
    }

    /// Per fill kind, every selected column's bytes (all z, block + paint) equal the generated
    /// chunk's column: a Classic world (land-checked plan; also its own saved land), a seed-0 world
    /// (the game's flat layers) and a bundled-map world (the `Eden.eden` column; a saved chunk the
    /// template lacks is left alone).
    #[test]
    fn reset_equals_the_generated_land() {
        // Classic, 64z, 2×2 chunks: scribble a block of columns through every band, reset it.
        let g = ClassicGen::default_new(1_234_567);
        let mut ws = state_with(classic_world(&g, 64, 2), None);
        let before = snapshot(&ws);
        let rect = (3, 5, 20, 9); // crosses the chunk seam at x = 16
        scribble(&mut ws, rect, (0..64).step_by(5));
        let r = reset_land_ws(&mut ws, rect.0, rect.1, rect.2, rect.3).expect("reset");
        assert!(r.changed_cells > 0 && !r.undo_dropped);
        let plan = cached_fill_plan(&ws).unwrap();
        assert!(matches!(plan, FillPlan::Classic { g: pg, .. } if pg == g), "land-checked to the world's own settings");
        assert_eq!(snapshot(&ws), before, "a Classic world's saved land is its generator's land");
        let (mnx, mny) = (w(&ws).min_x, w(&ws).min_y);
        for &((cx, cy), ref c) in &snapshot(&ws) {
            let gen = plan_chunk(&plan, 64, 4 * BAND, None, cx, cy).unwrap();
            for lx in 0..16 { for ly in 0..16 {
                let (px, py) = ((cx - mnx) * 16 + lx, (cy - mny) * 16 + ly);
                if px < rect.0 || px > rect.2 || py < rect.1 || py > rect.3 { continue; }
                assert_eq!(column(c, lx as usize, ly as usize), column(&gen, lx as usize, ly as usize), "({px},{py})");
            } }
        }

        // Seed 0: a chunk of junk becomes the game's flat layers.
        let mut ws = seed0_ws(&[(4096, 4096)], &vec![7u8; 4 * BAND]);
        reset_land_ws(&mut ws, 0, 0, 15, 15).expect("reset");
        assert_eq!(chunk_of(w(&ws), 4096, 4096), &flat64()[..]);

        // Bundled map at 64z and 256z: (4097,4096) is in the template, (4096,4096) is not.
        for bands in [4usize, 16] {
            let (_, tmpl, tdir) = bundled_world(&vec![7u8; 4 * BAND]); // just its template
            let own = vec![7u8; bands * BAND];
            let mut h = [0u8; 192];
            h[0..4].copy_from_slice(&DEFAULT_LEVEL_SEED.to_le_bytes());
            let world = loaded(eden_bytes(&h, &[((4096, 4096), own.clone()), ((4097, 4096), own.clone())]));
            let want = crate::decode_template_column(&tmpl, tdir[&(4097, 4096)]).unwrap();
            let mut ws = state_with(world, Some((tmpl, tdir)));
            assert_eq!(cached_fill_plan(&ws), Ok(FillPlan::Template));
            reset_land_ws(&mut ws, 0, 0, 31, 15).expect("reset");
            let c = chunk_of(w(&ws), 4097, 4096);
            assert!(c[..4 * BAND] == want[..] && c[4 * BAND..].iter().all(|&b| b == 0), "{bands} bands: upper bands air");
            assert_eq!(chunk_of(w(&ws), 4096, 4096), &own[..], "a chunk the template lacks is left alone");
        }
    }

    /// A lasso inside one chunk: its unselected columns, and every other chunk, stay byte-equal; a
    /// missing chunk inside a reset rect stays missing; a rect over only missing land changes nothing.
    #[test]
    fn reset_touches_only_the_selected_columns() {
        // (4096,4096) and (4098,4096): (4097,4096) is a hole inside the bounds.
        let mut ws = seed0_ws(&[(4096, 4096), (4098, 4096)], &vec![7u8; 4 * BAND]);
        let before = snapshot(&ws);
        // A diagonal lasso over x 2..=9, y 2..=9 of the first chunk.
        let (x1, y1, x2, y2) = (2, 2, 9, 9);
        let wid = x2 - x1 + 1;
        let mut bits = vec![0u8; ((wid * (y2 - y1 + 1)) as usize).div_ceil(8)];
        let inside = |x: i32, y: i32| (x - y).abs() <= 1;
        for y in y1..=y2 { for x in x1..=x2 {
            if inside(x, y) { let i = ((y - y1) * wid + (x - x1)) as usize; bits[i >> 3] |= 1 << (i & 7); }
        } }
        ws.selection_mask = Some(SelectionMask { x1, y1, x2, y2, bits });
        let r = reset_land_ws(&mut ws, x1, y1, x2, y2).expect("reset");
        let c = chunk_of(w(&ws), 4096, 4096).to_vec();
        let (flat, pre) = (flat64(), &before[0].1);
        let mut n = 0;
        for lx in 0..16 { for ly in 0..16 {
            let sel = (x1..=x2).contains(&lx) && (y1..=y2).contains(&ly) && inside(lx, ly);
            let want = if sel { n += 1; &flat } else { pre };
            assert_eq!(column(&c, lx as usize, ly as usize), column(want, lx as usize, ly as usize), "({lx},{ly}) sel={sel}");
        } }
        assert!(n > 0 && r.changed_cells > 0);
        assert_eq!(snapshot(&ws)[1], before[1], "the other chunk is byte-equal");

        // A plain rect over all three chunk columns: the hole stays a hole.
        ws.selection_mask = None;
        reset_land_ws(&mut ws, 0, 0, 47, 15).expect("reset");
        assert!(!w(&ws).chunk_map.contains_key(&(4097, 4096)));
        assert_eq!(w(&ws).chunk_map.len(), 2);
        assert_eq!(chunk_of(w(&ws), 4098, 4096), &flat[..]);

        // Only missing land under the rect: the normal no-op.
        let r = reset_land_ws(&mut ws, 16, 0, 31, 15).expect("reset");
        assert_eq!(r.changed_cells, 0);
    }

    /// Undo restores the bytes and the trailer encode byte-identical; redo re-applies.
    #[test]
    fn reset_undo_and_redo_are_exact() {
        let mut ws = seed0_ws(&[(4096, 4096), (4097, 4096)], &flat64());
        scribble(&mut ws, (4, 4, 27, 11), [33, 34, 40, 50].into_iter());
        put_sign(&mut ws, 6, 6, 34, "in");
        put_cmd(&mut ws, 20, 8, 50);
        put_sign(&mut ws, 30, 14, 32, "out");
        let (bytes0, tail0) = (snapshot(&ws), w(&ws).trailer_bytes());
        let r = reset_land_ws(&mut ws, 0, 0, 27, 11).expect("reset");
        assert!(r.changed_cells > 0);
        let (bytes1, tail1) = (snapshot(&ws), w(&ws).trailer_bytes());
        assert_ne!(bytes1, bytes0);
        assert_ne!(tail1, tail0);

        step_history(&mut ws, Dir::Undo).expect("undo");
        assert_eq!(snapshot(&ws), bytes0, "undo restores every byte");
        assert_eq!(w(&ws).trailer_bytes(), tail0, "and the trailer, byte-identical");
        step_history(&mut ws, Dir::Redo).expect("redo");
        assert_eq!(snapshot(&ws), bytes1);
        assert_eq!(w(&ws).trailer_bytes(), tail1);
    }

    /// Signs and command blocks in reset columns go (counted once in `EditResult.records`, though the
    /// air rule would have caught the one whose block went to air too); ones beside the selection
    /// stay; undo brings them back.
    #[test]
    fn reset_drops_records_in_reset_columns() {
        let mut ws = seed0_ws(&[(4096, 4096), (4097, 4096)], &vec![7u8; 4 * BAND]);
        put_sign(&mut ws, 3, 3, 40, "air after"); // z 40 is air in the flat land
        put_sign(&mut ws, 4, 4, 10, "stone after"); // z 10 is stone
        put_cmd(&mut ws, 5, 5, 20);
        put_sign(&mut ws, 9, 3, 40, "beside"); // x 9: outside the rect
        put_sign(&mut ws, 20, 3, 40, "far");
        let tail0 = w(&ws).trailer_bytes();
        let r = reset_land_ws(&mut ws, 0, 0, 8, 8).expect("reset");
        assert_eq!((r.records.dropped_signs, r.records.dropped_cmds), (2, 1));
        assert_eq!(sign_texts(&ws), ["beside", "far"]);
        assert!(w(&ws).trailer.cmds().is_empty());
        let entry = ws.undo_stack.back().unwrap();
        assert!(matches!(entry.records.as_slice(), [crate::RecordOp::Dropped { .. }]), "one op, no air-rule repeat");

        let u = step_history(&mut ws, Dir::Undo).expect("undo");
        assert_eq!((u.records.dropped_signs, u.records.dropped_cmds), (0, 0), "undo never toasts");
        assert_eq!(w(&ws).trailer_bytes(), tail0);
    }

    /// Past `undo_budget / 2` the reset is refused with the one-line message: the world (and its
    /// records) byte-identical, both stacks untouched.
    #[test]
    fn reset_over_the_limit_rolls_back() {
        let mut ws = seed0_ws(&[(4096, 4096), (4097, 4096)], &vec![7u8; 4 * BAND]);
        scribble(&mut ws, (0, 0, 0, 0), [5].into_iter());
        scribble(&mut ws, (1, 0, 1, 0), [5].into_iter());
        step_history(&mut ws, Dir::Undo).expect("undo");
        put_sign(&mut ws, 3, 3, 40, "kept");
        let (bytes0, tail0) = (snapshot(&ws), w(&ws).trailer_bytes());
        let (undo0, redo0, seq0) = (ws.undo_stack.len(), ws.redo_stack.len(), ws.dirty.seq);
        // A limit of two bands; the reset changes all four bands of both chunks.
        ws.undo_budget = 4 * BAND;
        let e = refusal(reset_land_ws(&mut ws, 0, 0, 31, 15));
        assert_eq!(e, TOO_BIG);
        assert_eq!(snapshot(&ws), bytes0);
        assert_eq!(w(&ws).trailer_bytes(), tail0);
        assert_eq!((ws.undo_stack.len(), ws.redo_stack.len(), ws.dirty.seq), (undo0, redo0, seq0));
    }

    /// A reset whose pre-image is exactly `undo_budget / 2` passes and keeps its undo entry, dense
    /// (`Full`) or sparse (`Sparse` costs 8 B a pair, up to 1.6× the band, which is why the limit is
    /// half the budget).
    #[test]
    fn reset_that_fits_never_drops_history() {
        // Dense: a chunk of junk → flat changes nearly every byte of all four bands.
        // Sparse: three cells per column per band (18.75 % of each band's bytes).
        for sparse in [false, true] {
            let fill = if sparse { flat64() } else { vec![7u8; 4 * BAND] };
            let mut ws = seed0_ws(&[(4096, 4096)], &fill);
            if sparse { scribble(&mut ws, (0, 0, 15, 15), (0..64).filter(|z| [3, 7, 11].contains(&(z % 16)))); }
            let before = snapshot(&ws);
            ws.undo_budget = 2 * 4 * BAND;
            let r = reset_land_ws(&mut ws, 0, 0, 15, 15).expect("fits");
            assert!(!r.undo_dropped, "sparse={sparse}");
            assert!(ws.undo_bytes <= ws.undo_budget);
            assert_eq!(chunk_of(w(&ws), 4096, 4096), &flat64()[..]);
            step_history(&mut ws, Dir::Undo).expect("undo");
            assert_eq!(snapshot(&ws), before, "sparse={sparse}: the reset is undoable");
        }
    }

    /// Resetting land nobody changed: no cell changes, nothing dirty, no undo entry.
    #[test]
    fn reset_over_untouched_land_is_a_no_op() {
        let mut ws = state_with(classic_world(&ClassicGen::default_new(4242), 64, 2), None);
        let seq = ws.dirty.seq;
        let r = reset_land_ws(&mut ws, 0, 0, 31, 31).expect("reset");
        assert_eq!(r.changed_cells, 0);
        assert_eq!(ws.dirty.seq, seq, "nothing dirty");
        assert!(ws.undo_stack.is_empty() && !r.undo_dropped);
    }

    /// Void: `VOID_REFUSAL`; a bundled map with no template: `NO_TEMPLATE`. Nothing changes.
    #[test]
    fn reset_refuses_void_and_a_bundled_map_without_template() {
        let mut world = loaded(legacy_world_bytes(99, 1));
        world.generator = Generator::Void { raw: vec![2, 0, 1, 0] };
        let mut ws = state_with(world, None);
        let before = snapshot(&ws);
        assert_eq!(refusal(reset_land_ws(&mut ws, 0, 0, 15, 15)), VOID_REFUSAL);
        assert_eq!(snapshot(&ws), before);
        assert!(ws.undo_stack.is_empty());

        let (world, _, _) = bundled_world(&vec![7u8; 4 * BAND]);
        let mut ws = state_with(world, None);
        let before = snapshot(&ws);
        assert_eq!(refusal(reset_land_ws(&mut ws, 0, 0, 15, 15)), NO_TEMPLATE);
        assert_eq!(snapshot(&ws), before);
        assert!(ws.undo_stack.is_empty());
    }
}
