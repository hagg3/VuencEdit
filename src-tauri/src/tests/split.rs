use super::*;
use std::cell::RefCell;
use std::rc::Rc;

// ── 45.2: split edits against a swap, a close, an edit and a save between their guards ──────
//
// The five split sites plan under the read guard and commit under the write guard. The
// `BETWEEN_GUARDS` hook runs in the gap (no guard held), on this test thread, exactly once.

/// The test world: a 2×2-chunk grass plateau at z = 20.
fn plateau() -> Vec<u8> {
    make_bumpy_world_grid(2, 8, |_, _| 20)
}

fn state_with(bytes: Vec<u8>) -> AppState {
    RwLock::new(ws_with(bytes))
}

fn arm(f: impl FnOnce(&AppState) + 'static) {
    BETWEEN_GUARDS.with(|h| *h.borrow_mut() = Some(Box::new(f)));
}

/// The hook was consumed, i.e. the site really reached its gap (keeps every case non-vacuous).
fn hook_fired() -> bool {
    BETWEEN_GUARDS.with(|h| h.borrow().is_none())
}

fn sculpt_raise(state: &AppState) -> Result<(), String> {
    let args = SculptArgs {
        mode: "raise".into(), strength: 2, strength_eff: 2.0, seed: 1, block_type: None, paint: None,
        freq: None, noise_mode: None, softness: 0.0, profile: "smooth".into(), grab_delta: None,
        anchor_x: None, anchor_y: None, slope_dx: None, slope_dy: None, smear_dx: None, smear_dy: None,
        clip_rect: None, mask: None, rock: None, cap: None,
    };
    let stamps = vec![SculptStamp { points: disc_points(8, 8, 3), dial: Some((8, 8, 3)) }];
    let rect = sculpt_flush_rect(&args, &stamps).expect("rect");
    let seen = WorldStamp::of(&read_ws(state));
    // A grouped stroke, so a session would persist: the swap case checks it isn't re-installed.
    sculpt_split(state, seen, "Raise", rect, Some(7), &args, &stamps).map(drop)
}

type Site = (&'static str, fn(&AppState) -> Result<(), String>);

/// The five sites, each through its `_inner` (what its command shell calls).
const SITES: [Site; 5] = [
    ("flood_fill_3d", |s| flood_fill_3d_inner(s, 5, 5, 21, 2, 0, 50).map(drop)),
    ("fill_surface", |s| fill_surface_inner(s, 5, 5, 3, 0, 40).map(drop)),
    ("magic_wand_select", |s| magic_wand_select_inner(s, 5, 5, false).map(|r| assert!(r.is_some()))),
    ("fill_connected_face", |s| fill_connected_face_inner(s, 5, 5, 20, 0, 0, 1, false, 3, 0).map(drop)),
    ("sculpt_split", sculpt_raise),
];

/// Everything a refused edit must leave alone on whatever is installed afterwards.
fn assert_untouched(ws: &WorldState, name: &str) {
    assert!(ws.undo_stack.is_empty() && ws.redo_stack.is_empty(), "{name}: no undo entry");
    assert!(ws.sculpt_session.is_none(), "{name}: no sculpt session re-installed (A-4)");
    assert!(ws.selection_mask.is_none(), "{name}: no wand mask installed");
    assert!(ws.dirty[Horizon::Load].chunks.is_empty() && !ws.dirty[Horizon::Load].header, "{name}: dirty stays clean");
}

#[test]
fn swap_between_guards_is_refused() {
    for (name, run) in SITES {
        let state = state_with(plateau());
        let seen: Rc<RefCell<Option<(Vec<u8>, u64)>>> = Rc::default();
        let seen_in = seen.clone();
        arm(move |s| {
            let other = world_from(make_bumpy_world_grid(2, 8, |x, y| 18 + (x + y) % 4));
            let mut ws = write_ws(s);
            drop(ws.install_world(Some(other), Provenance::default()));
            *seen_in.borrow_mut() = Some((world_bytes(&ws), ws.dirty.seq));
        });
        assert_eq!(run(&state), Err(WORLD_CHANGED.to_string()), "{name}");
        assert!(hook_fired(), "{name}: the hook ran");
        let ws = read_ws(&state);
        let (bytes, seq) = seen.borrow_mut().take().unwrap();
        assert!(world_bytes(&ws) == bytes, "{name}: the new world's bytes are unchanged");
        assert_eq!(ws.dirty.seq, seq, "{name}: nothing marked the new world");
        assert_untouched(&ws, name);
    }
}

#[test]
fn close_between_guards_is_refused() {
    for (name, run) in SITES {
        let state = state_with(plateau());
        arm(close_world_inner);
        assert_eq!(run(&state), Err(WORLD_CHANGED.to_string()), "{name}: a close is a swap, not \"No world loaded\"");
        assert!(hook_fired(), "{name}: the hook ran");
        let ws = read_ws(&state);
        assert!(ws.world.is_none(), "{name}: nothing installed");
        assert_untouched(&ws, name);
    }
}

/// A same-world edit in the gap: stone on top of (6,5) and (8,8), inside every site's footprint.
/// A stale plan would paint over it (flood, face, fill), include it (wand) or clobber it (sculpt).
fn foreign_edit(state: &AppState) {
    let mut ws = write_ws(state);
    with_edit(&mut ws, "foreign", (6, 5, 8, 8), |w| {
        set_block_abs(w, 6, 5, 21, 1, 0);
        set_block_abs(w, 8, 8, 21, 1, 0);
        Ok(())
    }).expect("foreign edit");
}

fn mask_of(ws: &WorldState) -> Option<(i32, i32, i32, i32, Vec<u8>)> {
    ws.selection_mask.as_ref().map(|m| (m.x1, m.y1, m.x2, m.y2, m.bits.clone()))
}

/// B-21 #2: the first test that forces the re-plan branch. Differential: the site run across a
/// foreign edit equals the foreign edit followed by the site in one go.
#[test]
fn foreign_edit_between_guards_replans() {
    for (name, run) in SITES {
        let state = state_with(plateau());
        arm(foreign_edit);
        run(&state).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(hook_fired(), "{name}: the hook ran");

        let reference = state_with(plateau());
        foreign_edit(&reference);
        run(&reference).unwrap_or_else(|e| panic!("{name} (reference): {e}"));

        let (a, b) = (read_ws(&state), read_ws(&reference));
        assert!(world_bytes(&a) == world_bytes(&b), "{name}: the re-plan saw the foreign edit");
        assert_eq!(mask_of(&a), mask_of(&b), "{name}: same wand mask");
        assert_eq!(a.undo_stack.len(), b.undo_stack.len(), "{name}: the edit committed");
        assert_eq!(read_block_abs(a.world.as_ref().unwrap(), 6, 5, 21), 1, "{name}: the foreign stone survives");
    }
}

/// LV2's failure mode: a save re-bases the lineage (`lineage_gen` moves) but keeps the world, so an
/// edit straddling it commits normally.
#[test]
fn edit_straddling_a_save_commits() {
    for (name, run) in SITES {
        let (state, src, _paths, dir) = rebase_session(&format!("split_{name}"), 2);
        let (epoch, gen) = { let ws = read_ws(&state); (ws.world_epoch, ws.lineage_gen) };
        let appdata = dir.join("appdata");
        arm(move |s| rebase_full_save(s, &autosave_paths_at(&appdata), &src, false));
        run(&state).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(hook_fired(), "{name}: the hook ran");
        {
            let ws = read_ws(&state);
            assert!(ws.lineage_gen > gen, "{name}: the save re-based the lineage");
            assert_eq!(ws.world_epoch, epoch, "{name}: but not the world");
            if name == "magic_wand_select" {
                assert!(ws.selection_mask.is_some(), "{name}: mask installed");
            } else {
                assert_eq!(ws.undo_stack.len(), 1, "{name}: the edit committed");
            }
        }
        rebase_cleanup(None, &dir);
    }
}

/// `WorldStamp::since` itself: an edit is `Edited`, a save's re-base is not a swap, an install
/// and a close are.
#[test]
fn world_stamp_tells_an_edit_from_a_swap() {
    let state = state_with(plateau());
    let s0 = WorldStamp::of(&read_ws(&state));
    assert_eq!(s0.since(&read_ws(&state)), Since::Same);
    foreign_edit(&state);
    assert_eq!(s0.since(&read_ws(&state)), Since::Edited);
    let s1 = WorldStamp::of(&read_ws(&state));
    drop(write_ws(&state).install_world(Some(world_from(plateau())), Provenance::default()));
    assert_eq!(s1.since(&read_ws(&state)), Since::Swapped);
    let s2 = WorldStamp::of(&read_ws(&state));
    close_world_inner(&state);
    assert_eq!(s2.since(&read_ws(&state)), Since::Swapped);
}
