//! 37.N5b: cap policy and safe points on a native `.emod` arena (`emod_native::{arena_trim, trim_tick,
//! run_trimmer, hard_limit, mid_edit_read}`, `lib.rs::set_world_cache_budget_locked`,
//! `EditView::checkpoint`; plan `emod-native-memory-plan-2026-11-18.md` §4). Every world is a real
//! `ColumnArena` over a real `.emod` (a 64z grid: terrain to z = 20 → two bands, ≈ 16 KB a decoded column).

use super::arena::{arena_mut, arena_of, edit_world, slot_of, ws_of};
use super::*;
use crate::emod_native::{self, hard_limit, IdleDecay, Trim};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, RwLock};
use std::time::{Duration, Instant};

/// Every chunk of the world, in no particular order.
fn keys(w: &LoadedWorld) -> Vec<(i32, i32)> {
    w.chunk_map.keys().copied().collect()
}

/// Decode every column into the arena by reading it.
fn touch_all(w: &LoadedWorld) {
    for (cx, cy) in keys(w) {
        assert!(w.chunk_bytes(cx, cy).is_some());
    }
}

fn state_of(w: LoadedWorld) -> (AppState, Arc<AtomicBool>) {
    let cancel = w.native.as_ref().expect("a native session").cancel_flag();
    (RwLock::new(ws_of(w)), cancel)
}

fn resident(state: &AppState) -> usize {
    arena_of(read_ws(state).world.as_ref().unwrap()).resident()
}

/// The limits the table in memory plan §4.1 names, for the three presets.
#[test]
fn cap_limits_follow_the_preset_table() {
    for (cap_mb, hard_mb, low_mb) in [(32usize, 48usize, 24usize), (64, 96, 48), (128, 192, 96)] {
        assert_eq!(hard_limit(cap_mb << 20), hard_mb << 20, "hard limit = 1.5 × cap");
        assert_eq!(emod_native::low_water(cap_mb << 20), low_mb << 20, "low water = 3/4 × cap");
    }
    assert_eq!(emod_native::clamp_world_cache(0), 16 << 20);
    assert_eq!(emod_native::clamp_world_cache(usize::MAX), 256 << 20);
    assert_eq!(emod_native::clamp_world_cache(64 << 20), 64 << 20);
}

/// **P1's `arena_trim_never_blocks`.** Over the cap, `arena_trim` takes the write guard only with
/// `try_write`: a reader on another thread (or a writer) makes it return `Skipped` at once and evict
/// nothing; with the lock free it evicts down to the low-water mark and keeps pinned slots.
/// Mutation-checked: with `try_write` swapped for `write_ws` this hangs behind the held reader.
#[test]
fn arena_trim_never_blocks() {
    let cap = 64 << 10;
    let (state, _c) = state_of(edit_world(6, cap));
    {
        let ws = read_ws(&state);
        touch_all(ws.world.as_ref().unwrap());
    }
    let before = resident(&state);
    assert!(before > cap, "the fixture must start over the cap ({before} ≤ {cap})");

    let (held_tx, held_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    std::thread::scope(|sc| {
        let st = &state;
        sc.spawn(move || {
            let _g = read_ws(st);
            held_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        held_rx.recv().unwrap();
        assert_eq!(emod_native::arena_trim(&state), Trim::Skipped, "a reader holds the lock: skip, don't wait");
        assert_eq!(resident(&state), before, "nothing evicted");
        release_tx.send(()).unwrap();
    });
    // A writer holding the lock blocks even the cheap read peek: also a skip.
    {
        let _w = write_ws(&state);
        std::thread::scope(|sc| {
            let r = sc.spawn(|| emod_native::arena_trim(&state)).join().unwrap();
            assert_eq!(r, Trim::Skipped);
        });
    }
    let Trim::Evicted(n) = emod_native::arena_trim(&state) else { panic!("free lock, over the cap: evicts") };
    assert!(n > 0);
    assert!(resident(&state) <= emod_native::low_water(cap), "down to the low-water mark");
    assert_eq!(emod_native::arena_trim(&state), Trim::NotNeeded, "under the cap now");
}

/// A pinned slot is never trimmed, however far over the cap: trimming frees clean slots only.
#[test]
fn arena_trim_keeps_pinned_slots() {
    let mut ws = ws_of(edit_world(6, usize::MAX));
    touch_all(ws.world.as_ref().unwrap());
    with_edit(&mut ws, "place", (19, 3, 19, 3), |w| {
        set_block_abs(w, 19, 3, 50, 13, 2);
        Ok(())
    })
    .unwrap();
    let i = slot_of(ws.world.as_ref().unwrap(), 1, 0);
    arena_mut(ws.world.as_mut().unwrap()).set_cap(16 << 10);
    let state: AppState = RwLock::new(ws);
    assert!(matches!(emod_native::arena_trim(&state), Trim::Evicted(n) if n > 0));
    let ws = read_ws(&state);
    let w = ws.world.as_ref().unwrap();
    assert_eq!(arena_of(w).slot_state(i), (true, true), "still ready and pinned");
    assert_eq!(read_block_abs(w, 19, 3, 50), 13, "the edit is intact");
}

/// **`trimmer_blocking_write_bounds_resident`** (memory plan §4.2 #3). Between the cap and the hard
/// limit the trimmer only `try_write`s, so a long reader makes it skip; above the hard limit it
/// **blocks** for the write guard and evicts the moment the reader lets go. A soak with overlapping
/// readers and the real thread loop then ends back at the cap, and the thread ends with its session.
/// Mutation-checked: with the blocking branch changed to `try_write`, phase B fails (`blocked` is false
/// and resident stays above the hard limit).
#[test]
fn trimmer_blocking_write_bounds_resident() {
    let cap = 64 << 10; // hard limit 96 KB; a decoded column is 16 KB, so 6 columns are over it
    let (state, cancel) = state_of(edit_world(6, cap));
    let mut idle = IdleDecay::new(Instant::now());
    let hold = |ms: u64, f: &mut dyn FnMut()| {
        let (held_tx, held_rx) = mpsc::channel();
        std::thread::scope(|sc| {
            sc.spawn(|| {
                let _g = read_ws(&state);
                held_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(ms));
            });
            held_rx.recv().unwrap();
            f();
        });
    };

    // Phase A: over the cap, under the hard limit, a reader holds the lock → skipped, nothing evicted.
    {
        let ws = read_ws(&state);
        let w = ws.world.as_ref().unwrap();
        for (cx, cy) in keys(w).into_iter().take(5) {
            w.chunk_bytes(cx, cy);
        }
    }
    let a = resident(&state);
    assert!(a > cap && a <= hard_limit(cap), "phase A starts between cap and hard limit ({a})");
    hold(150, &mut || {
        let t = emod_native::trim_tick(&state, &cancel, &mut idle, Instant::now());
        assert!(t.skipped && !t.blocked && t.evicted == 0, "{t:?}");
    });
    assert_eq!(resident(&state), a);

    // Phase B: above the hard limit the tick waits for the reader, then evicts.
    {
        let ws = read_ws(&state);
        touch_all(ws.world.as_ref().unwrap());
    }
    assert!(resident(&state) > hard_limit(cap));
    let t0 = Instant::now();
    hold(150, &mut || {
        let t = emod_native::trim_tick(&state, &cancel, &mut idle, Instant::now());
        assert!(t.blocked && !t.skipped && t.evicted > 0, "{t:?}");
        assert!(t0.elapsed() >= Duration::from_millis(100), "it waited for the reader");
    });
    assert!(resident(&state) <= cap, "evicted to the low-water mark: {}", resident(&state));

    // Soak: readers keep decoding in overlapping short guards while the real thread loop trims.
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        sc.spawn(|| emod_native::run_trimmer(&state, &cancel, Duration::from_millis(2)));
        for r in 0..3 {
            let (state, stop) = (&state, &stop);
            sc.spawn(move || {
                let mut i = r;
                while !stop.load(Ordering::Relaxed) {
                    let ws = read_ws(state);
                    let w = ws.world.as_ref().unwrap();
                    let ks = keys(w);
                    w.chunk_bytes(ks[i % ks.len()].0, ks[i % ks.len()].1);
                    drop(ws);
                    emod_native::signal_trimmer();
                    i += 3;
                    std::thread::sleep(Duration::from_micros(300));
                }
            });
        }
        std::thread::sleep(Duration::from_millis(300));
        stop.store(true, Ordering::Relaxed);
        // The readers are done; the trimmer settles the arena back to the cap …
        let settle = Instant::now();
        while resident(&state) > cap && settle.elapsed() < Duration::from_secs(2) {
            emod_native::signal_trimmer();
            std::thread::sleep(Duration::from_millis(5));
        }
        // … and ends when its session does (the scope joins it).
        cancel.store(true, Ordering::Relaxed);
        emod_native::signal_trimmer();
    });
    // A reader may land one more decode after the settle check, so the bound is the hard limit (the world is 576 KB).
    assert!(resident(&state) <= hard_limit(cap), "the trimmer kept up: {}", resident(&state));
}

/// The trimmer ends when its world closes (it must not spin on, or trim, a successor).
#[test]
fn trimmer_ends_with_its_session() {
    let (state, cancel) = state_of(edit_world(3, 64 << 10));
    let handle = {
        let state = Arc::new(state);
        let (s2, c2) = (state.clone(), cancel.clone());
        let h = std::thread::spawn(move || emod_native::run_trimmer(&s2, &c2, Duration::from_millis(5)));
        std::thread::sleep(Duration::from_millis(30));
        assert!(!h.is_finished(), "running while the world is open");
        write_ws(&state).world = None; // closed
        h
    };
    let t0 = Instant::now();
    while !handle.is_finished() && t0.elapsed() < Duration::from_secs(2) {
        emod_native::signal_trimmer();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(handle.is_finished(), "the trimmer exits once its world is gone");
    handle.join().unwrap();
}

/// **`lowering_the_budget_evicts_now`** (memory plan §4.1 "Wiring"): `set_world_cache_budget` re-caps
/// the live arena and trims it right there; pinned bytes past half the new cap spill; the env override
/// keeps the cap but remembers the preset.
#[test]
fn lowering_the_budget_evicts_now() {
    let mut ws = ws_of(edit_world(6, usize::MAX));
    touch_all(ws.world.as_ref().unwrap());
    let all = arena_of(ws.world.as_ref().unwrap()).resident();
    assert!(all > 100 << 10);

    // The env override wins: the preset is remembered, the live cap isn't touched.
    set_world_cache_budget_locked(&mut ws, 32 << 10, true);
    assert_eq!(ws.world_cache_budget, 32 << 10);
    assert_eq!(arena_of(ws.world.as_ref().unwrap()).cap(), usize::MAX);
    assert_eq!(arena_of(ws.world.as_ref().unwrap()).resident(), all);

    set_world_cache_budget_locked(&mut ws, 64 << 10, false);
    let a = arena_of(ws.world.as_ref().unwrap());
    assert_eq!(a.cap(), 64 << 10);
    assert!(a.resident() <= emod_native::low_water(64 << 10), "evicted by the command itself: {}", a.resident());

    // Raising it again evicts nothing and the arena just fills as far as the new cap.
    set_world_cache_budget_locked(&mut ws, 1 << 30, false);
    assert_eq!(arena_of(ws.world.as_ref().unwrap()).cap(), 1 << 30);

    // Pinned bytes past half the new cap spill (safe point 1), so a lowered cap can't strand edits in RAM.
    for cx in 0..4 {
        with_edit(&mut ws, "place", (cx * 16 + 3, 3, cx * 16 + 3, 3), |w| {
            set_block_abs(w, cx * 16 + 3, 3, 50, 13, 2);
            Ok(())
        })
        .unwrap();
    }
    let a = arena_of(ws.world.as_ref().unwrap());
    let pinned = a.pinned_bytes();
    assert!(pinned > 0 && a.stats().spills == 0, "four pinned columns, no spill at cap 1 GiB");
    set_world_cache_budget_locked(&mut ws, pinned, false);
    let a = arena_of(ws.world.as_ref().unwrap());
    assert!(a.stats().spills >= 1 && a.pinned_bytes() == 0, "pinned {pinned} > cap/2: spilled");
    assert_eq!(read_block_abs(ws.world.as_ref().unwrap(), 3, 3, 50), 13, "and the edit survived the spill");
}

/// **`idle_decay_keeps_pinned`** (memory plan §4.2 #3b). With a clock: a decode restarts it; after
/// `clear_after` the CLOCK bits clear (nothing evicted); after `evict_after` every clean slot nothing
/// touched since goes, **but pinned slots and the one touched in between stay**.
#[test]
fn idle_decay_keeps_pinned() {
    let mut ws = ws_of(edit_world(4, usize::MAX));
    touch_all(ws.world.as_ref().unwrap());
    with_edit(&mut ws, "place", (19, 3, 19, 3), |w| {
        set_block_abs(w, 19, 3, 50, 13, 2);
        Ok(())
    })
    .unwrap();
    let (state, cancel) = state_of_ws(ws);
    let t0 = Instant::now();
    let mut idle = IdleDecay::new(t0);
    let (pinned_slot, touched_slot, other_slot) = {
        let ws = read_ws(&state);
        let w = ws.world.as_ref().unwrap();
        (slot_of(w, 1, 0), slot_of(w, 3, 3), slot_of(w, 2, 2))
    };

    // First tick sees decodes it hadn't seen: the clock starts at t0.
    let t = emod_native::trim_tick(&state, &cancel, &mut idle, t0);
    assert_eq!(t.decayed, 0);
    // 29 s: still watching. 31 s: bits cleared, nothing evicted yet.
    assert_eq!(emod_native::trim_tick(&state, &cancel, &mut idle, t0 + Duration::from_secs(29)), Default::default());
    assert_eq!(emod_native::trim_tick(&state, &cancel, &mut idle, t0 + Duration::from_secs(31)).decayed, 0);
    // Somebody looks at one column in the second window: its bit comes back.
    {
        let ws = read_ws(&state);
        let w = ws.world.as_ref().unwrap();
        w.chunk_bytes(3, 3);
    }
    // 59 s: not yet. 61 s: the rest goes.
    assert_eq!(emod_native::trim_tick(&state, &cancel, &mut idle, t0 + Duration::from_secs(59)).decayed, 0);
    let total_slots = 16;
    let t = emod_native::trim_tick(&state, &cancel, &mut idle, t0 + Duration::from_secs(61));
    assert_eq!(t.decayed, total_slots - 2, "everything but the pinned slot and the touched one");
    {
        let ws = read_ws(&state);
        let w = ws.world.as_ref().unwrap();
        assert_eq!(arena_of(w).slot_state(pinned_slot), (true, true), "pinned slots never decay");
        assert_eq!(arena_of(w).slot_state(touched_slot).0, true, "touched in the second window: kept");
        assert_eq!(arena_of(w).slot_state(other_slot).0, false, "idle: evicted");
        assert_eq!(read_block_abs(w, 19, 3, 50), 13, "the edit is intact");
    }
    // Nothing more happens until something decodes again.
    assert_eq!(emod_native::trim_tick(&state, &cancel, &mut idle, t0 + Duration::from_secs(300)).decayed, 0);
    // A decode restarts the clock: re-read the evicted one, and the next window starts over.
    {
        let ws = read_ws(&state);
        ws.world.as_ref().unwrap().chunk_bytes(2, 2);
    }
    emod_native::trim_tick(&state, &cancel, &mut idle, t0 + Duration::from_secs(301));
    assert_eq!(emod_native::trim_tick(&state, &cancel, &mut idle, t0 + Duration::from_secs(320)).decayed, 0, "19 s after the decode");
}

fn state_of_ws(ws: WorldState) -> (AppState, Arc<AtomicBool>) {
    let cancel = ws.world.as_ref().unwrap().native.as_ref().expect("a native session").cancel_flag();
    (RwLock::new(ws), cancel)
}

/// **`edit_reads_evict_mid_edit`** (memory plan §4.2 #4, read side). A replace that matches nothing
/// reads every column of the world and writes none, so `band_bytes_mut`'s hook never runs; the loop's
/// checkpoint is what keeps resident near the hard limit (+ the floor `MID_EDIT_MIN` and one chunk).
/// Mutation-checked: with `EditView::checkpoint` made a no-op the peak is the whole world.
#[test]
fn edit_reads_evict_mid_edit() {
    let side = 14;
    let cap = 256 << 10;
    let mut ws = ws_of(edit_world(side, cap));
    let (w, h) = {
        let w = ws.world.as_ref().unwrap();
        (w.w_chunks as i32 * 16, w.h_chunks as i32 * 16)
    };
    let whole = ws.world.as_ref().unwrap().chunk_map.len() * 16 * 1024;
    let bound = hard_limit(cap) + emod_native::MID_EDIT_MIN + 64 * 1024;
    assert!(whole > bound + (512 << 10), "the fixture must be clearly bigger than the bound ({whole} vs {bound})");

    let peak = std::cell::Cell::new(0usize);
    with_edit(&mut ws, "replace", (0, 0, w - 1, h - 1), |e| {
        // One chunk per call, so the sample after each is at most one chunk past a checkpoint.
        for cy in 0..side {
            for cx in 0..side {
                let (x, y) = (cx * 16, cy * 16);
                replace_blocks_inner(e, x, y, x + 15, y + 15, 0, 255, 5, 0, Some(250), None, false, None);
                peak.set(peak.get().max(arena_of(e).resident()));
            }
        }
        Ok(())
    })
    .unwrap();
    assert!(peak.get() <= bound, "peak {} KB > hard limit + one batch {} KB", peak.get() >> 10, bound >> 10);
    assert!(peak.get() > hard_limit(cap), "…and it did climb past the hard limit first ({} KB)", peak.get() >> 10);
    let a = arena_of(ws.world.as_ref().unwrap());
    assert!(a.resident() <= cap, "the safe point that ends the edit trims to the cap");
    assert_eq!(a.pinned_bytes(), 0, "a replace that matched nothing pinned nothing");
}

/// 37.N5c: `mem_stats`'s arena block moves as the counters should — decodes, then evictions, then
/// re-decodes of the evicted slots, a peak that never drops, and the hard limit from the cap.
#[test]
fn mem_stats_reports_arena() {
    let cap = 64 << 10;
    let (state, _c) = state_of(edit_world(6, cap));
    let r0 = emod_native::arena_readout(read_ws(&state).world.as_ref().unwrap()).expect("native world has an arena");
    assert_eq!((r0.decodes, r0.redecodes, r0.evictions), (0, 0, 0));
    assert_eq!(r0.hard_limit, hard_limit(cap) as u64);
    assert!(r0.slots_total > 0 && r0.session_file_bytes > 0);

    touch_all(read_ws(&state).world.as_ref().unwrap());
    let r1 = emod_native::arena_readout(read_ws(&state).world.as_ref().unwrap()).unwrap();
    assert_eq!(r1.decodes, r1.slots_ready, "every first touch is a decode");
    assert_eq!(r1.redecodes, 0);
    assert_eq!(r1.resident_peak, r1.resident);

    assert!(matches!(emod_native::arena_trim(&state), Trim::Evicted(n) if n > 0));
    let r2 = emod_native::arena_readout(read_ws(&state).world.as_ref().unwrap()).unwrap();
    assert!(r2.evictions > 0 && r2.resident < r1.resident);
    assert_eq!(r2.resident_peak, r1.resident_peak, "the peak survives eviction");

    touch_all(read_ws(&state).world.as_ref().unwrap());
    let r3 = emod_native::arena_readout(read_ws(&state).world.as_ref().unwrap()).unwrap();
    assert_eq!(r3.redecodes, r2.evictions, "each evicted slot decodes again once");
}
