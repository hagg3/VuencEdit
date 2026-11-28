//! 37.N5a: the transient one-column view, the raster fill and `StripeSource`, the overview prefill
//! (`column_view.rs`, `overview.rs`, `emod_native::prefill_overview`; plan
//! `emod-native-memory-plan-2026-11-18.md` §2–§3). Every arena here is a real `ColumnArena` over a real
//! `.emod`, compared with the mapped world the staging path would have produced.

use super::arena::{arena_mut, arena_of, edit_world, prepare, real_fixtures, slot_of, synth_emod, ws_of, Prepared, Tmp};
use super::*;
use crate::column_view::{with_column, StripeSource};
use crate::emod_native::prefill_overview;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

fn synth_pair(w: i32, h: i32) -> (Tmp, Prepared, LoadedWorld, LoadedWorld) {
    let tmp = Tmp::new("cv");
    let p = prepare(&synth_emod(&tmp, w, h));
    let (m, a) = p.pair();
    (tmp, p, m, a)
}

/// Every chunk of the world as `(cx, cy)`, in slot order.
fn keys(w: &LoadedWorld) -> Vec<(i32, i32)> {
    let mut v: Vec<_> = w.chunk_map.iter().map(|(&k, &a)| (a, k)).collect();
    v.sort_unstable();
    v.into_iter().map(|(_, k)| k).collect()
}

/// The topmost band holding a non-air block, by scanning the bytes (the ground truth for a hint).
fn real_top(bytes: &[u8], bands: usize) -> usize {
    (0..bands).rev().find(|&b| bytes[b * 8192..b * 8192 + 4096].iter().any(|&x| x != 0)).unwrap_or(0)
}

fn px(w: &LoadedWorld, x1: i32, y1: i32, x2: i32, y2: i32, style: MapStyle, lod: u32) -> Vec<u8> {
    render_pixels_patch_styled(w, x1, y1, x2, y2, style, lod).pixels
}

/// A view reads exactly the bytes the world has, on both backends, whether the arena slot is cold
/// (decoded into the scratch) or ready (read in place), and its hint is never below the truth.
#[test]
fn column_view_matches_world() {
    let tmp = Tmp::new("cvm");
    let mut sources = vec![synth_emod(&tmp, 9, 7)];
    sources.extend(real_fixtures());
    for src in sources {
        let p = prepare(&src);
        let (mapped, arena) = p.pair();
        for pass in ["cold", "ready"] {
            for (cx, cy) in keys(&mapped) {
                let want = mapped.chunk_bytes(cx, cy).unwrap();
                for w in [&mapped, &arena] {
                    let got = with_column(w, cx, cy, |v| {
                        assert!(v.chunk_bytes(cx + 1, cy).is_none() && !v.has_chunk(cx, cy + 1), "a view answers for its own column only");
                        assert!(v.top_band_hint(cx, cy) >= real_top(v.chunk_bytes(cx, cy).unwrap(), w.num_bands), "{pass}: hint too low at ({cx},{cy})");
                        v.chunk_bytes(cx, cy).unwrap().to_vec()
                    })
                    .expect("chunk exists");
                    assert!(got == want, "{pass}: column ({cx},{cy}) differs from the mapped world");
                }
            }
            if pass == "cold" {
                let a = arena_of(&arena).stats();
                assert_eq!((a.decodes, a.ready_slots), (0, 0), "a cold view never populates the arena");
                assert_eq!(a.transient_decodes as usize, mapped.chunk_map.len());
                // Make every slot ready for the second pass.
                for (cx, cy) in keys(&arena) {
                    let _ = arena.chunk_bytes(cx, cy);
                }
            }
        }
        assert!(with_column(&arena, 9999, 9999, |_| ()).is_none(), "no chunk, no view");
    }
}

/// **R1.** A decoded (here pinned) slot is read from the arena: it holds an edit the session file
/// doesn't. Mutation-checked: with `with_column` always decoding from the snapshot this fails.
#[test]
fn column_view_prefers_pinned_arena_bytes() {
    let mut ws = ws_of(edit_world(3, usize::MAX));
    with_edit(&mut ws, "place", (19, 3, 19, 3), |w| {
        set_block_abs(w, 19, 3, 50, 13, 2); // chunk (1, 0), band 3
        Ok(())
    })
    .expect("edit");
    let w = ws.world.as_ref().unwrap();
    let i = slot_of(w, 1, 0);
    assert_eq!(arena_of(w).slot_state(i), (true, true), "pinned");
    let (addr, _) = w.chunk_range(1, 0).unwrap();
    let at = 3 * 8192 + 3 * 256 + 3 * 16 + 2;
    let seen = with_column(w, 1, 0, |v| v.chunk_bytes(1, 0).unwrap()[at]).unwrap();
    assert_eq!(seen, 13, "the view shows the unsaved edit");
    assert_eq!(w.bytes[addr + at], 13);
    // And the transient count didn't move for a ready slot.
    assert_eq!(arena_of(w).stats().transient_decodes, 0);
}

/// **R2.** The scratch zeroes the bands the previous column set. A tall column, then a short one
/// on the same thread: the short one's upper bands must read as air. Mutation-checked: dropping
/// the `stale` zeroing in `with_column` fails this.
#[test]
fn transient_scratch_never_leaks_previous_column() {
    let (_t, _p, mapped, arena) = synth_pair(9, 7);
    let mut by_height: Vec<_> = keys(&mapped).into_iter().map(|(cx, cy)| (real_top(mapped.chunk_bytes(cx, cy).unwrap(), 16), (cx, cy))).collect();
    by_height.sort();
    let (short, tall) = (by_height.iter().find(|h| h.0 == 0).copied().unwrap(), by_height.last().copied().unwrap());
    assert!(tall.0 >= 4, "the fixture has a tall column");
    for _ in 0..2 {
        for (_, (cx, cy)) in [tall, short, tall, short] {
            let got = with_column(&arena, cx, cy, |v| v.chunk_bytes(cx, cy).unwrap().to_vec()).unwrap();
            assert!(got == mapped.chunk_bytes(cx, cy).unwrap(), "column ({cx},{cy}) leaked its predecessor's bands");
        }
    }
    assert_eq!(arena_of(&arena).stats().decodes, 0);
}

/// The zoomed-out map over cold terrain fills the raster from transient decodes and leaves the arena
/// empty, with the same pixels the mapped world draws. Mutation-checked: removing the cold branch
/// in `RasterRow::sample` makes `ready_slots` non-zero.
#[test]
fn raster_fill_never_populates_the_arena() {
    let (_t, _p, mapped, arena) = synth_pair(9, 7);
    let budget = overview::DEFAULT_OVERVIEW_BUDGET;
    mapped.ensure_overview(budget);
    arena.ensure_overview(budget);
    let (w, h) = ((arena.w_chunks * 16) as i32, (arena.h_chunks * 16) as i32);
    for relief in [None, Some(100)] {
        for lod in [2u32, 4, 8, 16] {
            let style = MapStyle { cap: None, relief };
            assert!(arena.overview().unwrap().serves(lod));
            let a = px(&arena, 0, 0, w - 1, h - 1, style, lod);
            let m = px(&mapped, 0, 0, w - 1, h - 1, style, lod);
            assert!(a == m, "raster render differs from the mapped world at lod {lod}, relief {relief:?}");
        }
    }
    let s = arena_of(&arena).stats();
    assert_eq!((s.decodes, s.ready_slots), (0, 0), "the fit view decoded nothing into the arena");
    assert!(s.transient_decodes > 0);
    // Cells fill from the first sample's decode, so about one decode per column. Parallel fill workers
    // can race on a cold chunk (no per-chunk claim), so the bound is loose: it only has to stay far
    // below one decode per cell (256 per chunk).
    assert!(s.transient_decodes as usize <= 8 * arena.chunk_map.len(), "one decode per chunk, not per cell: {}", s.transient_decodes);
}

/// `StripeSource` is `WorldRow` over the same bytes: every rect, LOD, relief and cutaway cap draws
/// exactly what the mapped world draws, with cold columns and with some ready ones.
#[test]
fn stripe_render_equals_world_render() {
    let (_t, _p, mapped, arena) = synth_pair(9, 7);
    // Warm a few columns so the sources mix peeked and decoded ones.
    for &(cx, cy) in keys(&arena).iter().step_by(5) {
        let _ = arena.chunk_bytes(cx, cy);
    }
    let (w, h) = ((arena.w_chunks * 16) as i32, (arena.h_chunks * 16) as i32);
    let rects = [(0, 0, w - 1, h - 1), (5, 3, 70, 50), (16, 16, 47, 47), (33, 1, 33, 1), (-20, -20, 10, 10), (100, 90, w + 40, h + 40)];
    let mut n = 0;
    for &(x1, y1, x2, y2) in &rects {
        for lod in [1u32, 2, 3, 4, 8, 16] {
            for cap in [None, Some(40), Some(100)] {
                for relief in [None, Some(100)] {
                    let style = MapStyle { cap, relief };
                    let src = StripeSource::new(&arena, cap, x1, y1, x2, y2, lod);
                    let got = render::pixels_patch_styled_from(&src, arena.meta(), x1, y1, x2, y2, relief, lod).pixels;
                    let want = render::pixels_patch_styled(&mapped, mapped.meta(), x1, y1, x2, y2, style, lod).pixels;
                    assert!(got == want, "stripe render differs: rect {:?} lod {lod} cap {cap:?} relief {relief:?}", (x1, y1, x2, y2));
                    n += 1;
                }
            }
        }
    }
    assert!(n > 100);
}

/// A native render routes through stripes only when the cold decode would pass cap/4, and reads
/// the same pixels either way. Cap 0: nothing enters the arena. Cap ∞: the tile is cached.
#[test]
fn render_routes_by_the_cap_over_four() {
    let (_t, _p, mapped, mut arena) = synth_pair(9, 7);
    let (w, h) = ((arena.w_chunks * 16) as i32, (arena.h_chunks * 16) as i32);
    let want = px(&mapped, 0, 0, w - 1, h - 1, MapStyle::default(), 1);

    assert!(!arena.cold_decode_exceeds(0, 0, w - 1, h - 1, usize::MAX / 4), "cap ∞: under the limit");
    assert!(!mapped.cold_decode_exceeds(0, 0, w - 1, h - 1, 0), "a mapped world never routes");
    assert!(px(&arena, 0, 0, w - 1, h - 1, MapStyle::default(), 1) == want);
    assert!(arena_of(&arena).stats().ready_slots > 0, "under the limit the arena is the cache");

    arena_mut(&mut arena).evict_all();
    arena_mut(&mut arena).set_cap(0);
    assert!(arena.cold_decode_exceeds(0, 0, w - 1, h - 1, arena.cache_read_limit()), "cap 0: over the limit");
    assert!(px(&arena, 0, 0, w - 1, h - 1, MapStyle::default(), 1) == want);
    assert_eq!(arena_of(&arena).stats().ready_slots, 0, "over the limit the render went through transient columns");
    // The estimate is the cold column's set bands × 8 KB: exact at the boundary.
    arena_mut(&mut arena).evict_all();
    let (cx, cy) = keys(&arena).into_iter().find(|&(cx, cy)| real_top(mapped.chunk_bytes(cx, cy).unwrap(), 16) > 0).unwrap();
    let a = arena_of(&arena);
    let est = a.cold_bytes(slot_of(&arena, cx, cy));
    assert!(est >= 8192 && est % 8192 == 0);
    let (x, y) = (((cx - arena.min_x) * 16) as i32, ((cy - arena.min_y) * 16) as i32);
    assert!(arena.cold_decode_exceeds(x, y, x + 15, y + 15, est - 1));
    assert!(!arena.cold_decode_exceeds(x, y, x + 15, y + 15, est));
    let _ = arena.chunk_bytes(cx, cy); // decode it: nothing left to decode
    assert!(!arena.cold_decode_exceeds(x, y, x + 15, y + 15, 0));
}

/// The thumbnail's band loop is the one-shot render.
#[test]
fn bands_concatenate_to_the_whole_render() {
    // 18 chunk rows: two bands of 16 + 2 chunk rows.
    let (_t, _p, mapped, mut arena) = synth_pair(3, 18);
    arena_mut(&mut arena).set_cap(0);
    let (w, h) = ((mapped.w_chunks * 16) as i32, (mapped.h_chunks * 16) as i32);
    let one_shot = px(&mapped, 0, 0, w - 1, h - 1, MapStyle::default(), 1);
    assert!(render_world_in_bands(&mapped, None) == one_shot);
    assert!(render_world_in_bands(&arena, None) == one_shot);
    assert_eq!(arena_of(&arena).stats().ready_slots, 0, "the thumbnail never fills the arena");
}

fn state_of(w: LoadedWorld) -> (AppState, Arc<AtomicBool>) {
    let cancel = w.native.as_ref().expect("a native session").cancel_flag();
    let state: AppState = RwLock::new(ws_of(w));
    (state, cancel)
}

/// The prefill completes the fit view from transient decodes: nothing enters the arena, every
/// chunk's cells are there, and the map it draws is the world's.
#[test]
fn prefill_fills_the_fit_view_without_the_arena() {
    let w = edit_world(4, usize::MAX);
    let n = w.chunk_map.len();
    let (state, cancel) = state_of(w);
    let p = prefill_overview(&state, &cancel, 2);
    assert_eq!((p.chunks, p.filled, p.cancelled), (n, n, false));
    let ws = read_ws(&state);
    let w = ws.world.as_ref().unwrap();
    let s = arena_of(w).stats();
    assert_eq!((s.decodes, s.ready_slots), (0, 0), "prefill never decodes into the arena");
    assert_eq!(s.transient_decodes as usize, n, "one decode per column");
    let r = w.overview().expect("the prefill built the raster");
    assert!(keys(w).iter().all(|&(cx, cy)| r.chunk_complete(cx, cy)));
    let (side, lod) = ((w.w_chunks * 16) as i32, r.granularity().max(2));
    let fit = px(w, 0, 0, side - 1, side - 1, MapStyle::default(), lod);
    let truth = render::pixels_patch_styled(w, w.meta(), 0, 0, side - 1, side - 1, MapStyle::default(), lod).pixels;
    assert!(fit == truth, "the prefilled raster draws the world");
    assert_eq!(arena_of(w).stats().transient_decodes as usize, n, "and serving it from the raster decoded nothing more");
    // A second pass has nothing to do.
    drop(ws);
    assert_eq!(prefill_overview(&state, &cancel, 2).filled, 0);
}

/// A decoded column is the arena path's: the prefill leaves it alone (a pinned one holds edits the
/// snapshot doesn't), and the map still draws the edit. Mutation-checked: dropping the `is_cold`
/// test in `prefill_overview` fills the pinned chunk.
#[test]
fn prefill_skips_pinned_columns() {
    let mut ws = ws_of(edit_world(4, usize::MAX));
    ws.world.as_ref().unwrap().ensure_overview(overview::DEFAULT_OVERVIEW_BUDGET);
    with_edit(&mut ws, "place", (19, 3, 19, 3), |w| {
        set_block_abs(w, 19, 3, 60, 13, 2); // chunk (1, 0): above the terrain, a new top
        Ok(())
    })
    .expect("edit");
    let cancel = ws.world.as_ref().unwrap().native.as_ref().unwrap().cancel_flag();
    let state: AppState = RwLock::new(ws);
    let before = arena_of(read_ws(&state).world.as_ref().unwrap()).stats();
    let p = prefill_overview(&state, &cancel, 2);
    let ws = read_ws(&state);
    let w = ws.world.as_ref().unwrap();
    let r = w.overview().unwrap();
    let after = arena_of(w).stats();
    let cold: Vec<_> = keys(w).into_iter().filter(|&(cx, cy)| !arena_of(w).is_ready(slot_of(w, cx, cy))).collect();
    assert!(!r.chunk_complete(1, 0), "the pinned column was left to the arena path");
    assert!(cold.iter().all(|&(cx, cy)| r.chunk_complete(cx, cy)), "every cold column was filled");
    assert_eq!(p.filled, after.transient_decodes as usize - before.transient_decodes as usize);
    assert_eq!(after.decodes, before.decodes, "the prefill decoded nothing into the arena");
    // The map shows the edit, whichever path filled each chunk.
    let (side, lod) = ((w.w_chunks * 16) as i32, r.granularity().max(2));
    let fit = px(w, 0, 0, side - 1, side - 1, MapStyle::default(), lod);
    let truth = render::pixels_patch_styled(w, w.meta(), 0, 0, side - 1, side - 1, MapStyle::default(), lod).pixels;
    assert!(fit == truth);
}

/// The pass stops when its session is cancelled (the world closed) or is no longer the loaded one.
#[test]
fn prefill_cancelled_on_close() {
    let w = edit_world(4, usize::MAX);
    let (state, cancel) = state_of(w);
    cancel.store(true, Ordering::Relaxed);
    let p = prefill_overview(&state, &cancel, 2);
    assert_eq!((p.filled, p.cancelled), (0, true));
    let w = read_ws(&state);
    let w = w.world.as_ref().unwrap();
    assert_eq!(w.overview().map_or(0, |r| keys(w).iter().filter(|&&(cx, cy)| r.chunk_complete(cx, cy)).count()), 0);

    // Another world replaced it: the old session's pass must not fill the new one's raster.
    let (state, cancel) = state_of(edit_world(4, usize::MAX));
    write_ws(&state).world = Some(edit_world(4, usize::MAX));
    let p = prefill_overview(&state, &cancel, 2);
    assert_eq!((p.filled, p.cancelled), (0, true));
    write_ws(&state).world = None;
    assert!(prefill_overview(&state, &cancel, 2).cancelled, "closed");
}
