// Stage 41.7a: `.emod` in → `.emod` out by append (`worldgen::write::emod_append`). Plan
// `TEST WORLDS/big-world-write-plan-2026-11-24.md` §6.5.
//
// Every test runs on the three session kinds the writer serves: **staged** (the `.emod` exported
// into a mapped temp), **native** (a column arena over a session file) and **arena cap 0** (the
// same, evicting everything at every safe point). The writer's source is the user's clean `.emod`
// in all three, so the outputs must agree.
use super::*;
use crate::emod::{edit, open_native, open_session, parse_file, scratch, FIXTURES};
use crate::worldgen::landcheck::Land;
use crate::worldgen::rebuild::tests::{flat_params, template_column};
use crate::worldgen::rebuild::{materialize_with, plan_chunk, world_height, FillPlan, RebuildResult};
use crate::worldgen::resolve::resolve_world_generator;
use crate::worldgen::write::{emod_append_estimate, last_writer, WriteCtx, Writer, CANCELLED, NO_CLONE, SAVE_FIRST};
use eden_format::emod::{ReadStatus, RecordType, Store};
use eden_format::generator::{encode_mirror, ClassicGen, Generator, Source};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug)]
enum Leg {
    Staged,
    Native,
    Cap0,
}

const LEGS: [Leg; 3] = [Leg::Staged, Leg::Native, Leg::Cap0];

/// An open session on `src` of kind `leg`. The staged temp (if any) lives in `src`'s dir, which
/// every test removes at the end.
fn open(leg: Leg, src: &Path) -> AppState {
    match leg {
        Leg::Staged => open_session(src).0,
        Leg::Native => open_native(src, usize::MAX),
        Leg::Cap0 => open_native(src, 0),
    }
}

/// Classic settings no fixture uses, so the header patch is visible.
fn classic() -> ClassicGen {
    ClassicGen::default_new(424_242)
}

fn classic_plan() -> FillPlan {
    FillPlan::Classic { g: classic(), source: Source::Mirror, land: Land::Matches }
}

/// `n` coordinates east of the world's chunks, rows of 40 (none of them the world's).
fn east_of(w: &LoadedWorld, n: usize) -> Vec<(i32, i32)> {
    let x0 = w.chunk_map.keys().map(|k| k.0).max().unwrap() + 1;
    let y0 = w.chunk_map.keys().map(|k| k.1).min().unwrap();
    (0..n).map(|i| (x0 + (i % 40) as i32, y0 + (i / 40) as i32)).collect()
}

fn savetmp(out: &Path) -> PathBuf {
    PathBuf::from(format!("{}.savetmp", out.display()))
}

/// Materialize `add` through the production route (`materialize_with` + `WriteCtx::of`) into
/// `out` with `plan` (and `template` for a Template fill).
fn run_with(
    state: &AppState,
    out: &Path,
    add: &[(i32, i32)],
    plan: FillPlan,
    template: Option<crate::worldgen::rebuild::Template<'_>>,
    cancelled: impl FnMut() -> bool,
) -> Result<RebuildResult, String> {
    let ws = read_ws(state);
    let w = ws.world.as_ref().unwrap();
    materialize_with(&WriteCtx::of(&ws), out.to_str().unwrap(), w, add, &flat_params(w), Ok(plan), template, cancelled, |_, _, _| {})
}

fn run(state: &AppState, out: &Path, add: &[(i32, i32)], plan: FillPlan) -> Result<RebuildResult, String> {
    run_with(state, out, add, plan, None, || false)
}

fn world_header(p: &Path) -> Vec<u8> {
    let (st, h) = Store::open(p).unwrap().read_record(RecordType::WorldHeader).unwrap();
    assert_eq!(st, ReadStatus::Ok);
    h
}

#[test]
fn emod_append_opens_and_verifies() {
    for name in FIXTURES {
        for leg in LEGS {
            let (dir, src) = scratch(&format!("ea-verify-{leg:?}"), name);
            let state = open(leg, &src);
            let (old, add) = {
                let ws = read_ws(&state);
                let w = ws.world.as_ref().unwrap();
                (w.chunk_map.len(), east_of(w, 30))
            };
            let out = dir.join("out.emod");
            let r = run(&state, &out, &add, classic_plan()).unwrap();
            assert_eq!(last_writer(), Some(Writer::Emod), "{name} {leg:?}");
            assert_eq!(r, RebuildResult { chunks_added: 30, total_chunks: (old + 30) as u32 }, "{name} {leg:?}");
            assert!(!savetmp(&out).exists());
            let mut store = Store::open(&out).unwrap();
            assert_eq!(store.verify().unwrap(), Vec::<String>::new(), "{name} {leg:?}: verifies clean");
            assert!(!store.has_record(RecordType::Generator) || Store::open(&src).unwrap().has_record(RecordType::Generator), "no GENERATOR added");
            // …and opens as a world with every column.
            let t = dir.join("reopen.eden");
            crate::emod::stage_emod(&out, &t).unwrap();
            assert_eq!(parse_file(&t).chunk_map.len(), old + 30, "{name} {leg:?}");
            drop(state);
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

#[test]
fn emod_append_copies_old_records_verbatim() {
    for name in FIXTURES {
        for leg in LEGS {
            let (dir, src) = scratch(&format!("ea-verbatim-{leg:?}"), name);
            let state = open(leg, &src);
            let add = east_of(read_ws(&state).world.as_ref().unwrap(), 12);
            let src_bytes = fs::read(&src).unwrap();
            let out = dir.join("out.emod");
            run(&state, &out, &add, classic_plan()).unwrap();
            let out_bytes = fs::read(&out).unwrap();
            let (mut s, mut o) = (Store::open(&src).unwrap(), Store::open(&out).unwrap());
            let (si, oi) = (s.column_index(), o.column_index());
            for c in s.columns() {
                assert_eq!(
                    si.encoded_column(&src_bytes, c.x, c.z).unwrap(),
                    oi.encoded_column(&out_bytes, c.x, c.z).unwrap(),
                    "{name} {leg:?}: column ({},{}) copied, not re-encoded", c.x, c.z,
                );
                assert_eq!(o.column_ord(c.x, c.z), Some(c.ord), "ord kept");
            }
            for t in [RecordType::Creatures, RecordType::SignTrailer, RecordType::ModData, RecordType::Lighting, RecordType::SkyClock, RecordType::Weather, RecordType::Generator] {
                assert_eq!(s.read_record(t).unwrap(), o.read_record(t).unwrap(), "{name} {leg:?}: {t:?} untouched");
            }
            // The copy's committed prefix is the source's, byte for byte.
            let cut = s.truncation_point() as usize;
            assert!(out_bytes[..cut] == src_bytes[..cut], "{name} {leg:?}: old bytes are a prefix");
            drop(state);
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

#[test]
fn emod_append_new_columns_are_plan_chunk() {
    for name in FIXTURES {
        for leg in LEGS {
            let (dir, src) = scratch(&format!("ea-plan-{leg:?}"), name);
            let state = open(leg, &src);
            let (add, height, cs) = {
                let ws = read_ws(&state);
                let w = ws.world.as_ref().unwrap();
                (east_of(w, 20), world_height(w), w.chunk_size)
            };
            let out = dir.join("out.emod");
            run(&state, &out, &add, classic_plan()).unwrap();
            let mut o = Store::open(&out).unwrap();
            let mut buf = vec![0u8; cs];
            for &(x, z) in &add {
                let (st, _) = o.read_column(x, z, &mut buf).unwrap();
                assert_eq!(st, ReadStatus::Ok);
                assert!(buf == plan_chunk(&classic_plan(), height, cs, None, x, z).unwrap(), "{name} {leg:?}: ({x},{z})");
                assert_eq!(o.column_index().versions(x, z).len(), 1, "a new column has one record");
            }
            drop(state);
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

#[test]
fn emod_append_classic_writes_seed_and_mirror() {
    for name in FIXTURES {
        for leg in LEGS {
            let (dir, src) = scratch(&format!("ea-seed-{leg:?}"), name);
            let state = open(leg, &src);
            let add = east_of(read_ws(&state).world.as_ref().unwrap(), 4);
            let out = dir.join("out.emod");
            run(&state, &out, &add, classic_plan()).unwrap();
            let g = classic();
            let (before, after) = (world_header(&src), world_header(&out));
            assert_eq!(&after[0..4], &g.seed.to_le_bytes(), "{name} {leg:?}: seed");
            assert_eq!(&after[152..188], &encode_mirror(&g)[..], "{name} {leg:?}: mirror");
            assert!(after[4..152] == before[4..152] && after[188..] == before[188..], "{name} {leg:?}: the rest kept");
            // Reopened, it resolves to the same Classic settings (unless a GENERATOR record wins).
            let mut s = Store::open(&out).unwrap();
            assert_eq!(s.has_record(RecordType::Generator), Store::open(&src).unwrap().has_record(RecordType::Generator));
            if !s.has_record(RecordType::Generator) {
                let t = dir.join("reopen.eden");
                crate::emod::stage_emod(&out, &t).unwrap();
                let mut w = parse_file(&t);
                resolve_world_generator(&mut w, None);
                assert!(matches!(w.generator, Generator::Classic { g: rg, .. } if rg == g), "{name} {leg:?}: {:?}", w.generator);
            }
            let _ = s.verify();
            drop(state);
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

#[test]
fn emod_append_flat_and_template_leave_the_header() {
    for name in FIXTURES {
        for leg in LEGS {
            let (dir, src) = scratch(&format!("ea-flat-{leg:?}"), name);
            let state = open(leg, &src);
            let add = east_of(read_ws(&state).world.as_ref().unwrap(), 3);
            let src_seq = Store::open(&src).unwrap().last_seq();

            let out = dir.join("flat.emod");
            let r = run(&state, &out, &add, FillPlan::Flat).unwrap();
            assert_eq!(r.chunks_added, 3);
            assert_eq!(world_header(&out), world_header(&src), "{name} {leg:?}: flat keeps the header");

            let mut tmpl = vec![0u8; 192];
            let mut tdir = rustc_hash::FxHashMap::default();
            for (i, &k) in add[..2].iter().enumerate() {
                tdir.insert(k, tmpl.len());
                tmpl.extend(template_column(10 + i as u8 * 4));
            }
            let out = dir.join("tmpl.emod");
            let r = run_with(&state, &out, &add, FillPlan::Template, Some((&tmpl, &tdir)), || false).unwrap();
            assert_eq!(r.chunks_added, 2, "{name} {leg:?}: the column off the template is skipped");
            assert_eq!(world_header(&out), world_header(&src), "{name} {leg:?}: template keeps the header");
            let mut o = Store::open(&out).unwrap();
            assert_eq!(o.last_seq(), src_seq + 1, "one batch, no header record");
            assert!(!o.has_column(add[2].0, add[2].1));
            let _ = o.verify();
            drop(state);
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

#[test]
fn emod_append_refuses_a_dirty_world() {
    for leg in LEGS {
        let (dir, src) = scratch(&format!("ea-dirty-{leg:?}"), "f64-basic.zlib.emod");
        let state = open(leg, &src);
        let src_bytes = fs::read(&src).unwrap();
        edit(&state);
        let add = east_of(read_ws(&state).world.as_ref().unwrap(), 2);
        let out = dir.join("out.emod");
        assert_eq!(run(&state, &out, &add, classic_plan()).unwrap_err(), SAVE_FIRST, "{leg:?}");
        assert!(!out.exists() && !savetmp(&out).exists());
        assert!(fs::read(&src).unwrap() == src_bytes);
        assert!(!read_ws(&state).dirty[Horizon::Disk].chunks.is_empty(), "the edits stay owed");
        // A `.eden` session asking for `.emod` output is refused as before.
        let ws = WorldState::new();
        let w = read_ws(&state);
        let r = crate::worldgen::write::write_new_world(
            &WriteCtx { emod: None, ..WriteCtx::of(&ws) }, out.to_str().unwrap(), w.world.as_ref().unwrap(), &add,
            |_, _, _| true, None, || false, |_, _, _| {},
        );
        assert!(r.unwrap_err().contains(".eden name"));
        drop(w);
        drop(state);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn emod_append_refuses_a_file_changed_elsewhere() {
    for leg in LEGS {
        let (dir, src) = scratch(&format!("ea-ext-{leg:?}"), "f256-trailer.none.emod.gz");
        let state = open(leg, &src);
        // Eden CE saves meanwhile: a real committed batch.
        {
            let mut other = Store::open_rw(&src).unwrap();
            let (_, c) = other.read_record(RecordType::Creatures).unwrap();
            other.begin_batch();
            other.put_record(RecordType::Creatures, &c).unwrap();
            other.commit().unwrap();
        }
        let src_bytes = fs::read(&src).unwrap();
        let add = east_of(read_ws(&state).world.as_ref().unwrap(), 2);
        let out = dir.join("out.emod");
        let e = run(&state, &out, &add, classic_plan()).unwrap_err();
        assert!(e.contains("changed by another program"), "{leg:?}: {e}");
        assert!(!out.exists() && !savetmp(&out).exists());
        assert!(fs::read(&src).unwrap() == src_bytes, "the user's file is only read");
        drop(state);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn emod_append_drops_a_torn_tail() {
    for leg in LEGS {
        let (dir, src) = scratch(&format!("ea-torn-{leg:?}"), "f64-basic.zlib.emod");
        let committed = fs::metadata(&src).unwrap().len();
        // A save that died before its COMMIT: bytes after the last commit.
        let mut bytes = fs::read(&src).unwrap();
        bytes.extend_from_slice(&[0xA5u8; 200]);
        fs::write(&src, &bytes).unwrap();
        let state = open(leg, &src);
        let add = east_of(read_ws(&state).world.as_ref().unwrap(), 5);
        let out = dir.join("out.emod");
        run(&state, &out, &add, classic_plan()).unwrap();
        let out_bytes = fs::read(&out).unwrap();
        assert!(out_bytes[..committed as usize] == bytes[..committed as usize]);
        assert!(out_bytes[committed as usize..committed as usize + 200] != [0xA5u8; 200], "{leg:?}: the tail is gone");
        let mut o = Store::open(&out).unwrap();
        assert!(o.tail_bytes() == 0 && !o.torn(), "{leg:?}");
        assert_eq!(o.verify().unwrap(), Vec::<String>::new());
        assert!(fs::read(&src).unwrap() == bytes, "the source keeps its tail");
        drop(state);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn emod_append_cancel_leaves_no_savetmp() {
    for leg in LEGS {
        for no_clone in [false, true] {
            let (dir, src) = scratch(&format!("ea-cancel-{leg:?}-{no_clone}"), "f256-trailer.none.emod.gz");
            let state = open(leg, &src);
            let src_bytes = fs::read(&src).unwrap();
            let add = east_of(read_ws(&state).world.as_ref().unwrap(), 600); // > 2 batches at 256z
            let out = dir.join("out.emod");
            let mut polls = 0;
            NO_CLONE.with(|c| c.set(no_clone));
            let r = run_with(&state, &out, &add, classic_plan(), None, || {
                polls += 1;
                polls > 300 // mid-way through the second batch
            });
            NO_CLONE.with(|c| c.set(false));
            assert_eq!(r.unwrap_err(), CANCELLED, "{leg:?}");
            assert!(!out.exists() && !savetmp(&out).exists(), "{leg:?}: nothing left behind");
            assert!(fs::read(&src).unwrap() == src_bytes);
            drop(state);
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

#[test]
fn emod_append_batches_bound_ram() {
    for leg in LEGS {
        let (dir, src) = scratch(&format!("ea-batches-{leg:?}"), "f256-trailer.none.emod.gz");
        let state = open(leg, &src);
        let (add, cs) = {
            let ws = read_ws(&state);
            let w = ws.world.as_ref().unwrap();
            (east_of(w, 1000), w.chunk_size)
        };
        let seq = Store::open(&src).unwrap().last_seq();
        let out = dir.join("out.emod");
        let r = run(&state, &out, &add, FillPlan::Flat).unwrap();
        assert_eq!(r.chunks_added, 1000);
        let per_batch = (32usize << 20) / cs;
        let o = Store::open(&out).unwrap();
        assert_eq!(o.last_seq() - seq, 1000u32.div_ceil(per_batch as u32), "{leg:?}: one commit per {per_batch} columns");
        assert!(o.last_seq() - seq > 1);
        drop(state);
        let _ = fs::remove_dir_all(&dir);
    }
}

/// The copy fallback (another volume, Windows) gives the same file as the clone.
#[test]
fn emod_append_copy_equals_clone() {
    let (dir, src) = scratch("ea-copy", "f256-trailer.2batch.emod");
    let state = open(Leg::Staged, &src);
    let add = east_of(read_ws(&state).world.as_ref().unwrap(), 40);
    let a = dir.join("clone.emod");
    run(&state, &a, &add, classic_plan()).unwrap();
    NO_CLONE.with(|c| c.set(true));
    let b = dir.join("copy.emod");
    let r = run(&state, &b, &add, classic_plan());
    NO_CLONE.with(|c| c.set(false));
    r.unwrap();
    // Same records; only COMMIT times could differ, and the container has none.
    assert!(fs::read(&a).unwrap() == fs::read(&b).unwrap());
    drop(state);
    let _ = fs::remove_dir_all(&dir);
}

/// Plan §6.4: the size line's estimate against what the writer really appends, on generated
/// Classic land at 64z and 256z: New World's defaults (caves off), and the heaviest settings
/// (Wild, deep caves; 4× scale at 256z). Prints the measured per-column sizes (41.7a's owed
/// measurement; recorded in ROADMAP-EDIT 41.7a).
#[test]
fn emod_append_estimate_tracks_the_real_size() {
    use eden_format::generator::CAVES_DEEP;
    for name in ["f64-basic.zlib.emod", "f256-trailer.none.emod.gz"] {
        let (dir, src) = scratch("ea-estimate", name);
        let state = open(Leg::Staged, &src);
        let (add, height, cs) = {
            let ws = read_ws(&state);
            let w = ws.world.as_ref().unwrap();
            (east_of(w, 400), world_height(w), w.chunk_size)
        };
        let heavy = ClassicGen { hilliness: 4, caves: CAVES_DEEP, scale4: if height == 256 { 16 } else { 4 }, ..classic() };
        for (label, g) in [("default", classic()), ("wild+deep caves", heavy)] {
            let fill = |cx: i32, cy: i32, b: &mut [u8]| {
                crate::worldgen::writer::fill_classic_chunk(&g, height, cx, cy, b);
                true
            };
            let t0 = std::time::Instant::now();
            let est = emod_append_estimate(&add, cs, &fill, None);
            let est_ms = t0.elapsed().as_millis();
            let before = Store::open(&src).unwrap().truncation_point();
            let out = dir.join("out.emod");
            let t0 = std::time::Instant::now();
            run(&state, &out, &add, FillPlan::Classic { g, source: Source::Mirror, land: Land::Matches }).unwrap();
            let write_ms = t0.elapsed().as_millis();
            let real = fs::metadata(&out).unwrap().len() - before;
            let _ = fs::remove_file(&out);
            eprintln!(
                "[41.7a] {height}z Classic {label}: {:.2} KB/column stored ({} columns, {real} B), estimate {:.2}× in {est_ms} ms, write {write_ms} ms",
                real as f64 / add.len() as f64 / 1024.0, add.len(), est as f64 / real as f64,
            );
            assert!(est as f64 >= real as f64 * 0.8 && est as f64 <= real as f64 * 1.6, "{name} {label}: estimate {est} vs real {real}");
            assert_eq!(emod_append_estimate(&add, cs, &fill, Some(1000)), est + 1000, "a copy adds the source size");
            assert_eq!(emod_append_estimate(&[], cs, &fill, None), 4096);
        }
        drop(state);
        let _ = fs::remove_dir_all(&dir);
    }
}

/// 41.7b: the size line's `.emod` hint (`size_hint_for` with `emod_out`, over a Materialize
/// selection rect) is within 2× of what the append really adds, on every session kind.
#[test]
fn emod_size_hint_tracks_a_real_append() {
    use crate::worldgen::rebuild::{cached_fill_plan, size_hint_for};
    let name = "f64-basic.zlib.emod";
    for leg in LEGS {
        let (dir, src) = scratch(&format!("ea-hint-{leg:?}"), name);
        let state = open(leg, &src);
        let (rect, add, plan) = {
            let ws = read_ws(&state);
            let w = ws.world.as_ref().unwrap();
            let x0 = w.chunk_map.keys().map(|k| k.0).max().unwrap() + 1;
            let y0 = w.chunk_map.keys().map(|k| k.1).min().unwrap();
            let add: Vec<(i32, i32)> = (y0..y0 + 10).flat_map(|cy| (x0..x0 + 10).map(move |cx| (cx, cy))).collect();
            (
                [x0, y0, x0 + 9, y0 + 9], add,
                cached_fill_plan(&ws).unwrap_or(FillPlan::Classic { g: classic(), source: Source::Mirror, land: Land::Matches }),
            )
        };
        let hint = size_hint_for(&read_ws(&state), None, None, Some(rect), true, None).unwrap().bytes;
        let before = Store::open(&src).unwrap().truncation_point();
        let out = dir.join("out.emod");
        run(&state, &out, &add, plan).unwrap();
        let real = fs::metadata(&out).unwrap().len() - before;
        // A copy (not macOS, or another volume) also costs the source file.
        let hint_new = if cfg!(target_os = "macos") { hint } else { hint.saturating_sub(fs::metadata(&src).unwrap().len()) };
        eprintln!("[41.7b] {leg:?}: hint {hint} B, real append {real} B");
        assert!(hint_new as f64 >= real as f64 * 0.5 && hint_new as f64 <= real as f64 * 2.0, "{leg:?}: hint {hint_new} vs real {real}");
        drop(state);
        let _ = fs::remove_dir_all(&dir);
    }
}
