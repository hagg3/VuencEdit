// Stage 41.5a: `worldgen::write` (writer selection, clone + append). Plan
// `TEST WORLDS/big-world-write-plan-2026-11-24.md` §3.4.
//
// The clone writer needs a world that is the `MAP_SHARED` mapping of a temp file, so these worlds
// are staged from real files (`staged`): mapped on every test backend, by nature. The arena leg is
// covered where it matters (`writer_picks_clone_then_stream`: an arena always streams).
use super::*;
use std::io::{Seek, SeekFrom, Write};
use super::format::{make_world_with_creature_block, QUARRY_SIGN_TRAILER};
use crate::worldgen::rebuild::tests::{classic_world_bytes, flat_params, legacy_world_bytes};
use crate::worldgen::rebuild::{fill_plan, materialize_with, plan_chunk, world_height, FillPlan, RebuildResult};
use crate::worldgen::resolve::resolve_world_generator;
use crate::worldgen::write::{last_writer, Phase, WriteCtx, sparse_copy, Writer, FORCE_STREAM, NO_CLONE};
use eden_format::generator::{encode_mirror, ClassicGen};

/// The writer a mapped, shared, same-volume world gets on this platform: `clonefile` works on
/// macOS only, so elsewhere the clone fails and the sparse copy runs (41.5b).
const CLONE_HERE: Writer = if cfg!(target_os = "macos") { Writer::Clone } else { Writer::Copy };

fn tmp_path(tag: &str, what: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("vuencedit_writers_{tag}_{}_{what}", std::process::id()))
}

/// A world staged the way `load_world` stages a `.eden`: a temp file, mapped `MAP_SHARED`, and
/// `ws.temp_path` / `ws.temp_shared` set. Dropping it drops the world, then deletes the temp.
struct Staged {
    ws: WorldState,
    path: std::path::PathBuf,
}

impl Drop for Staged {
    fn drop(&mut self) {
        self.ws.world = None;
        let _ = fs::remove_file(&self.path);
    }
}

impl Staged {
    fn world(&self) -> &LoadedWorld {
        self.ws.world.as_ref().unwrap()
    }
    fn temp_bytes(&self) -> Vec<u8> {
        fs::read(&self.path).unwrap()
    }
}

fn staged(bytes: &[u8], tag: &str) -> Staged {
    let path = tmp_path(tag, "src.eden");
    fs::write(&path, bytes).unwrap();
    let file = fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
    // SAFETY: a test-private temp, alive until `Staged` drops the world.
    let m = unsafe { MmapOptions::new().map_mut(&file) }.unwrap();
    let mut w = parse_world_inner(m).expect("parse");
    resolve_world_generator(&mut w, None);
    let mut ws = WorldState::new();
    ws.world = Some(w);
    ws.temp_path = Some(path.clone());
    ws.temp_shared = true;
    Staged { ws, path }
}

/// `bytes` (header, chunks, directory) with `creatures` inserted before the directory and
/// `trailer` appended after it, as the game lays them out.
fn with_creatures_and_trailer(bytes: &[u8], creatures: &[u8], trailer: &[u8]) -> Vec<u8> {
    let dir_off = u64::from_le_bytes(bytes[32..40].try_into().unwrap()) as usize;
    let mut b = bytes[..dir_off].to_vec();
    b.extend_from_slice(creatures);
    b.extend_from_slice(&bytes[dir_off..]);
    b.extend_from_slice(trailer);
    b[32..40].copy_from_slice(&((dir_off + creatures.len()) as u64).to_le_bytes());
    b
}

/// A pattern no fill makes, `n` bytes.
fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) | 1).collect()
}

/// Materialize through the production route (`materialize_with` + `WriteCtx::of`). Returns the
/// result, the writer chosen and the output's bytes (the file removed).
fn run(ws: &WorldState, add: &[(i32, i32)], tag: &str) -> (RebuildResult, Writer, Vec<u8>) {
    let out = tmp_path(tag, "out.eden");
    let w = ws.world.as_ref().unwrap();
    let r = materialize_with(
        &WriteCtx::of(ws), out.to_str().unwrap(), w, add, &flat_params(w), fill_plan(w, None), None, || false, |_, _, _| {},
    )
    .expect("materialize");
    let writer = last_writer().expect("a writer ran");
    let b = fs::read(&out).unwrap();
    let _ = fs::remove_file(&out);
    assert!(!out.with_extension("eden.savetmp").exists());
    (r, writer, b)
}

/// [`run`] with the clone + append preconditions failed (the stream writer, from the same staged world).
fn run_stream(ws: &WorldState, add: &[(i32, i32)], tag: &str) -> (RebuildResult, Vec<u8>) {
    FORCE_STREAM.with(|c| c.set(true));
    let (r, writer, b) = run(ws, add, tag);
    FORCE_STREAM.with(|c| c.set(false));
    assert_eq!(writer, Writer::Stream);
    (r, b)
}

/// [`run`] with the clone failed (the copy writer, from the same staged world).
fn run_copy(ws: &WorldState, add: &[(i32, i32)], tag: &str) -> (RebuildResult, Vec<u8>) {
    NO_CLONE.with(|c| c.set(true));
    let (r, writer, b) = run(ws, add, tag);
    NO_CLONE.with(|c| c.set(false));
    assert_eq!(writer, Writer::Copy);
    (r, b)
}

/// The chunks around a world's bounds, one ring out.
fn ring_around(w: &LoadedWorld) -> Vec<(i32, i32)> {
    let (x0, y0) = (w.min_x - 1, w.min_y - 1);
    let (x1, y1) = (w.min_x + w.w_chunks as i32, w.min_y + w.h_chunks as i32);
    (y0..=y1).flat_map(|y| (x0..=x1).map(move |x| (x, y))).filter(|&(x, y)| x == x0 || x == x1 || y == y0 || y == y1).collect()
}

fn chunk(w: &LoadedWorld, k: (i32, i32)) -> &[u8] {
    w.chunk_bytes(k.0, k.1).unwrap_or_else(|| panic!("chunk {k:?} missing"))
}

fn creature_bytes(w: &LoadedWorld) -> Vec<u8> {
    let (a, e) = creature_block_range(w);
    w.bytes[a..e].to_vec()
}

/// Every old chunk reads as in the source, at the same offset; every new one is `plan_chunk`; the
/// header gets the resolved settings' seed and mirror (a legacy world has none), as the stream writer's.
#[test]
fn clone_append_reads_as_the_source_plus_new_chunks() {
    let src = with_creatures_and_trailer(&legacy_world_bytes(295_449, 3), &pattern(180, 9), &QUARRY_SIGN_TRAILER);
    let s = staged(&src, "reads");
    let w = s.world();
    let Ok(plan @ FillPlan::Classic { g, .. }) = fill_plan(w, None) else { panic!("not Classic") };
    let add = ring_around(w);
    let (r, writer, out) = run(&s.ws, &add, "reads");
    assert_eq!(writer, CLONE_HERE);
    assert_eq!(r, RebuildResult { chunks_added: add.len() as u32, total_chunks: (3 + add.len()) as u32 });
    assert_eq!(out[0..4], g.seed.to_le_bytes());
    assert_eq!(out[152..188], encode_mirror(&g), "the mirror of the resolved settings");
    assert_eq!(out[40..152], src[40..152], "the rest of the header is the world's own");

    let o = mapped_world_from(out);
    for (&k, &off) in &w.chunk_map {
        assert_eq!(chunk(&o, k), chunk(w, k), "old {k:?} reads as the source");
        assert_eq!(o.chunk_map[&k], off, "old {k:?} keeps its offset (clone and copy both)");
    }
    let height = world_height(w);
    for &k in &add {
        assert_eq!(chunk(&o, k), &plan_chunk(&plan, height, w.chunk_size, None, k.0, k.1).unwrap()[..], "new {k:?}");
    }
    assert_eq!(creature_bytes(&o), pattern(180, 9));
    assert_eq!(o.trailer_bytes(), QUARRY_SIGN_TRAILER.to_vec());
}

/// On a world with no short spans, both writers' outputs parse to the same chunks with equal
/// bytes, the same creature block, trailer and header (bar the directory offset). 64z and 256z.
#[test]
fn clone_append_matches_rebuild_chunk_for_chunk() {
    for (height, g) in [(64, ClassicGen::default_new(1_234)), (256, ClassicGen { scale4: 16, ..ClassicGen::default_new(77) })] {
        let tag = format!("match{height}");
        let src = with_creatures_and_trailer(&classic_world_bytes(&g, height, 3), &pattern(240, 3), &QUARRY_SIGN_TRAILER);
        let s = staged(&src, &tag);
        let add = ring_around(s.world());
        let (rc, writer, clone) = run(&s.ws, &add, &tag);
        assert_eq!(writer, CLONE_HERE);
        let (rs, stream) = run_stream(&s.ws, &add, &tag);
        assert_eq!(rc, rs);
        assert_eq!((clone[..32].to_vec(), clone[40..192].to_vec()), (stream[..32].to_vec(), stream[40..192].to_vec()), "{height}: header");
        let (c, t) = (mapped_world_from(clone), mapped_world_from(stream));
        let mut keys: Vec<_> = c.chunk_map.keys().copied().collect();
        let mut tkeys: Vec<_> = t.chunk_map.keys().copied().collect();
        keys.sort_unstable();
        tkeys.sort_unstable();
        assert_eq!(keys, tkeys, "{height}: the same chunk set");
        for k in keys {
            assert!(chunk(&c, k) == chunk(&t, k), "{height}: chunk {k:?}");
        }
        assert_eq!(creature_bytes(&c), creature_bytes(&t));
        assert_eq!(c.trailer_bytes(), t.trailer_bytes());
        assert_eq!((c.chunk_size, c.num_bands), (t.chunk_size, t.num_bands));
    }
}

/// An unsaved edit (in the mapping, not yet in the temp file) is in the output: the writer msyncs.
#[test]
fn clone_append_includes_unsaved_edits() {
    let g = ClassicGen::default_new(4242);
    let mut s = staged(&classic_world_bytes(&g, 64, 2), "edits");
    let k = (s.world().min_x, s.world().min_y);
    let before = chunk(s.world(), k).to_vec();
    // Chunk k, local (3, 5), z 60: a block the generator didn't put there.
    with_edit(&mut s.ws, "test edit", (3, 5, 3, 5), |w| {
        set_block_abs(w, 3, 5, 60, 7, 5);
        Ok(())
    })
    .expect("edit");
    let edited = chunk(s.world(), k).to_vec();
    assert_ne!(edited, before);
    assert!(!s.ws.undo_stack.is_empty(), "an unsaved edit");
    let (_, writer, out) = run(&s.ws, &ring_around(s.world()), "edits");
    assert_eq!(writer, CLONE_HERE);
    assert_eq!(chunk(&mapped_world_from(out), k), &edited[..], "the output has the edit");
}

/// The source temp is never written: equal before and after a write, and after a cancel.
#[test]
fn clone_append_never_writes_the_source_temp() {
    let src = with_creatures_and_trailer(&classic_world_bytes(&ClassicGen::default_new(55), 64, 2), &pattern(120, 1), &QUARRY_SIGN_TRAILER);
    let s = staged(&src, "never");
    let before = s.temp_bytes();
    let add = ring_around(s.world());
    let (_, writer, _) = run(&s.ws, &add, "never");
    assert_eq!(writer, CLONE_HERE);
    assert!(s.temp_bytes() == before, "the temp is unchanged by a write");
    assert!(s.world().bytes.to_vec() == before, "and so is the mapping");

    let out = tmp_path("never", "cancel.eden");
    let w = s.world();
    let mut polls = 0;
    let r = materialize_with(
        &WriteCtx::of(&s.ws), out.to_str().unwrap(), w, &add, &flat_params(w), fill_plan(w, None), None,
        || { polls += 1; polls > 2 }, |_, _, _| {},
    );
    assert_eq!(r.unwrap_err(), "Cancelled");
    assert_eq!(last_writer(), Some(CLONE_HERE));
    assert!(s.temp_bytes() == before, "the temp is unchanged by a cancel");
}

/// A last chunk the old directory cut short (its span ends where the directory starts) reads its
/// own bytes then zeros, where it read nothing before: what the stream writer's padding gives.
#[test]
fn clone_append_zeroes_a_last_chunk_cut_by_the_directory() {
    const CS: usize = 32768;
    // Chunk (0,0) at 192, chunk (1,0) at 192 + CS; the directory starts `short` bytes into (1,0)'s
    // window, and the directory + trailer fill the rest of it exactly.
    let short = CS - 32 - QUARRY_SIGN_TRAILER.len();
    let dir_off = 192 + CS + short;
    let mut b = vec![0u8; dir_off];
    b[192..192 + CS].copy_from_slice(&pattern(CS, 5));
    b[192 + CS..dir_off].copy_from_slice(&pattern(short, 6));
    b[32..40].copy_from_slice(&(dir_off as u64).to_le_bytes());
    b.extend_from_slice(&encode_dir_entry(0, 0, 192));
    b.extend_from_slice(&encode_dir_entry(1, 0, (192 + CS) as u64));
    b.extend_from_slice(&QUARRY_SIGN_TRAILER);
    assert_eq!(b.len(), 192 + 2 * CS);

    let s = staged(&b, "short");
    assert_eq!(s.world().chunk_size, CS);
    assert_eq!(s.world().span_of(1, 0), short, "the fixture's last chunk is cut short");
    let add = [(2, 0), (0, 1)];
    let (_, writer, out) = run(&s.ws, &add, "short");
    assert_eq!(writer, CLONE_HERE);
    let (_, stream) = run_stream(&s.ws, &add, "short");
    let (o, t) = (mapped_world_from(out), mapped_world_from(stream));
    let c = chunk(&o, (1, 0));
    assert_eq!(c.len(), CS, "full window now");
    assert!(c[..short] == pattern(short, 6)[..] && c[short..].iter().all(|&x| x == 0), "own bytes, then zeros");
    for k in [(0, 0), (1, 0), (2, 0), (0, 1)] {
        assert!(chunk(&o, k) == chunk(&t, k), "{k:?} as the stream writer's");
    }
    assert_eq!(o.trailer_bytes(), QUARRY_SIGN_TRAILER.to_vec());
}

/// `version = 2` worlds (ambiguous, so the creature-gap detector decides) still detect their chunk
/// size after a write: the creature block sits directly after the highest chunk, as in the source.
#[test]
fn clone_append_keeps_creature_gap_detection() {
    for (cs, slots) in [(32768usize, 200usize), (131072, 400)] {
        let creatures = pattern(slots * 60, 2);
        let mut b = make_world_with_creature_block(1, cs, &creatures);
        b[92..96].copy_from_slice(&2i32.to_le_bytes());
        b[192..192 + 4096].copy_from_slice(&pattern(4096, 8));
        let s = staged(&b, &format!("gap{cs}"));
        assert_eq!(s.world().chunk_size, cs);
        let (r, writer, out) = run(&s.ws, &[(1, 0), (0, 1)], &format!("gap{cs}"));
        assert_eq!((r.chunks_added, writer), (2, CLONE_HERE));
        let o = mapped_world_from(out);
        assert_eq!((o.chunk_size, o.chunk_map.len()), (cs, 3), "{cs}: detected again");
        assert_eq!(creature_bytes(&o), creatures);
        assert_eq!(chunk(&o, (0, 0)), chunk(s.world(), (0, 0)));
    }
}

/// A cancel at any point leaves neither the output nor its `.savetmp`.
#[test]
fn clone_append_cancel_leaves_no_savetmp() {
    let s = staged(&classic_world_bytes(&ClassicGen::default_new(808), 64, 2), "cancel");
    let w = s.world();
    // > one batch (32 MB / 32 KB = 1024 chunks), so a cancel can land between batches as well.
    let add: Vec<(i32, i32)> = (0..40).flat_map(|y| (0..30).map(move |x| (5000 + x, 5000 + y))).collect();
    for after in [0, 1, 5, 1100] {
        let out = tmp_path(&format!("cancel{after}"), "out.eden");
        let mut polls = 0;
        let mut phases = Vec::new();
        let r = materialize_with(
            &WriteCtx::of(&s.ws), out.to_str().unwrap(), w, &add, &flat_params(w), fill_plan(w, None), None,
            || { polls += 1; polls > after }, |_, _, p| phases.push(p),
        );
        assert_eq!(r.unwrap_err(), "Cancelled", "cancel after {after} polls");
        assert_eq!(last_writer(), Some(CLONE_HERE));
        assert!(!out.exists() && !out.with_extension("eden.savetmp").exists(), "after {after}: nothing left");
        let first = if CLONE_HERE == Writer::Clone { Phase::Generating } else { Phase::Copying };
        assert_eq!(phases.first(), Some(&first), "the clone starts at Generating, the copy at Copying");
    }
}

/// Selection: mapped + shared → clone (macOS); a `MAP_PRIVATE` world, a temp that no longer
/// matches the mapping, a failed clone (copy), and an arena (native `.emod`) → stream. Every route
/// writes the same world.
#[test]
fn writer_picks_clone_then_stream() {
    let g = ClassicGen::default_new(99);
    let src = classic_world_bytes(&g, 64, 2);
    let mut s = staged(&src, "pick");
    let add = ring_around(s.world());
    let (_, writer, reference) = run(&s.ws, &add, "pick");
    assert_eq!(writer, CLONE_HERE);
    let reference = mapped_world_from(reference);
    let same = |out: Vec<u8>| {
        let o = mapped_world_from(out);
        assert_eq!(o.chunk_map.len(), reference.chunk_map.len());
        for &k in reference.chunk_map.keys() {
            assert!(chunk(&o, k) == chunk(&reference, k), "{k:?}");
        }
    };

    let (_, out) = run_stream(&s.ws, &add, "pick_stream");
    same(out);
    let (_, out) = run_copy(&s.ws, &add, "pick_copy");
    same(out);

    s.ws.temp_shared = false; // MAP_PRIVATE: the temp doesn't hold the edits
    let (_, writer, out) = run(&s.ws, &add, "pick_private");
    assert_eq!(writer, Writer::Stream);
    same(out);
    s.ws.temp_shared = true;

    fs::OpenOptions::new().append(true).open(&s.path).unwrap().write_all(&[0]).unwrap();
    let (_, writer, out) = run(&s.ws, &add, "pick_len");
    assert_eq!(writer, Writer::Stream, "a temp whose length isn't the mapping's");
    same(out);

    let mut ws = WorldState::new();
    let mut arena = super::arena_world_from(src, false);
    resolve_world_generator(&mut arena, None);
    ws.world = Some(arena);
    ws.temp_path = Some(s.path.clone());
    ws.temp_shared = true;
    let (_, writer, out) = run(&ws, &add, "pick_arena");
    assert_eq!(writer, Writer::Stream, "an arena has no image to clone");
    same(out);
}

/// Allocated bytes of `p` (unix `st_blocks * 512`), or its length elsewhere.
fn allocated(p: &std::path::Path) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(p).unwrap().blocks() * 512
    }
    #[cfg(not(unix))]
    {
        fs::metadata(p).unwrap().len()
    }
}

/// The copy writer's file is the clone writer's, byte for byte (macOS, where both exist); elsewhere
/// the copy is checked against the stream writer chunk by chunk, plus the copy's own offsets.
#[test]
fn copy_append_equals_clone_append() {
    let src = with_creatures_and_trailer(&classic_world_bytes(&ClassicGen::default_new(31), 64, 3), &pattern(150, 4), &QUARRY_SIGN_TRAILER);
    let s = staged(&src, "copyeq");
    let add = ring_around(s.world());
    let (rcopy, copy) = run_copy(&s.ws, &add, "copyeq");
    if cfg!(target_os = "macos") {
        let (rclone, writer, clone) = run(&s.ws, &add, "copyeq_clone");
        assert_eq!(writer, Writer::Clone);
        assert_eq!(rcopy, rclone);
        assert!(copy == clone, "copy + append equals clone + append byte for byte");
    } else {
        let (rs, stream) = run_stream(&s.ws, &add, "copyeq_stream");
        assert_eq!(rcopy, rs);
        let (c, t) = (mapped_world_from(copy), mapped_world_from(stream));
        assert_eq!(c.chunk_map.len(), t.chunk_map.len());
        for &k in t.chunk_map.keys() {
            assert!(chunk(&c, k) == chunk(&t, k), "{k:?}");
        }
        assert_eq!(creature_bytes(&c), creature_bytes(&t));
        assert_eq!(c.trailer_bytes(), t.trailer_bytes());
    }
}

/// Progress through the copy: one bar, Copying then Generating then Finishing, monotone, ending at
/// 100 %, and the source temp is untouched.
#[test]
fn copy_reports_one_monotone_bar() {
    let s = staged(&classic_world_bytes(&ClassicGen::default_new(12), 64, 2), "copybar");
    let before = s.temp_bytes();
    let out = tmp_path("copybar", "out.eden");
    let w = s.world();
    let add = ring_around(w);
    let mut seen: Vec<(usize, usize, Phase)> = Vec::new();
    NO_CLONE.with(|c| c.set(true));
    let r = materialize_with(
        &WriteCtx::of(&s.ws), out.to_str().unwrap(), w, &add, &flat_params(w), fill_plan(w, None), None, || false, |d, t, p| seen.push((d, t, p)),
    );
    NO_CLONE.with(|c| c.set(false));
    r.expect("materialize");
    let _ = fs::remove_file(&out);
    assert_eq!(last_writer(), Some(Writer::Copy));
    assert_eq!(seen.first().map(|x| (x.0, x.2)), Some((0, Phase::Copying)));
    let last = seen.last().unwrap();
    assert_eq!((last.0, last.2), (last.1, Phase::Finishing));
    assert!(seen.windows(2).all(|p| p[0].0 <= p[1].0 && p[0].1 == p[1].1), "monotone, one total");
    assert_eq!(last.1 as u64, s.temp_bytes().len() as u64 + add.len() as u64 * w.chunk_size as u64);
    assert!(s.temp_bytes() == before);
}

/// A cancel during or after the copy leaves neither the output nor its `.savetmp`.
#[test]
fn copy_cancel_leaves_no_savetmp() {
    let s = staged(&classic_world_bytes(&ClassicGen::default_new(808), 64, 2), "copycancel");
    let before = s.temp_bytes();
    let w = s.world();
    let add: Vec<(i32, i32)> = (0..10).flat_map(|y| (0..10).map(move |x| (5000 + x, 5000 + y))).collect();
    NO_CLONE.with(|c| c.set(true));
    // Poll 0 is inside the copy; later polls are in the generating phase.
    for after in [0, 1, 2, 30] {
        let out = tmp_path(&format!("copycancel{after}"), "out.eden");
        let mut polls = 0;
        let r = materialize_with(
            &WriteCtx::of(&s.ws), out.to_str().unwrap(), w, &add, &flat_params(w), fill_plan(w, None), None,
            || { polls += 1; polls > after }, |_, _, _| {},
        );
        assert_eq!(r.unwrap_err(), "Cancelled", "cancel after {after} polls");
        assert_eq!(last_writer(), Some(Writer::Copy));
        assert!(!out.exists() && !out.with_extension("eden.savetmp").exists(), "after {after}: nothing left");
    }
    NO_CLONE.with(|c| c.set(false));
    assert!(s.temp_bytes() == before, "the temp is unchanged");
}

/// `sparse_copy` copies exactly and keeps a large all-zero middle as a hole. (APFS only leaves a
/// hole when it is big, about 100 MB or more, so the zero middle is 128 MB: a sparse source, a few
/// pages of disk.)
#[test]
fn sparse_copy_keeps_holes() {
    const MB: u64 = 1 << 20;
    let (src, dst) = (tmp_path("sparse", "src.bin"), tmp_path("sparse", "dst.bin"));
    let len = 132 * MB;
    let head = pattern(100, 1);
    let tail = [1u8, 2, 3, 4, 5];
    {
        let mut f = fs::File::create(&src).unwrap();
        f.write_all(&head).unwrap();
        f.seek(SeekFrom::Start(len - 4 * MB - 5)).unwrap();
        f.write_all(&tail).unwrap();
        f.set_len(len).unwrap(); // the last 4 MB is never written either
    }
    let mut ticks = 0;
    let got = sparse_copy(&src, &dst, &mut || false, |d, t| {
        ticks += 1;
        assert!(d <= t);
    })
    .expect("copy");
    assert_eq!(got, len);
    assert!(ticks >= 132, "progress after every MB");
    assert_eq!(fs::metadata(&dst).unwrap().len(), len);
    {
        use std::io::Read;
        let mut f = fs::File::open(&dst).unwrap();
        let mut b = vec![0u8; head.len()];
        f.read_exact(&mut b).unwrap();
        assert!(b == head);
        f.seek(SeekFrom::Start(len - 4 * MB - 5)).unwrap();
        let mut b = [0u8; 5];
        f.read_exact(&mut b).unwrap();
        assert_eq!(b, tail);
        f.seek(SeekFrom::Start(len - 1)).unwrap();
        f.read_exact(&mut b[..1]).unwrap();
        assert_eq!(b[0], 0, "the trailing hole reads zeros");
    }
    #[cfg(unix)]
    assert!(allocated(&dst) < 5 * MB, "holes kept: {} allocated of {len}", allocated(&dst));
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        assert!(fs::metadata(&dst).unwrap().file_attributes() & 0x200 != 0, "FILE_ATTRIBUTE_SPARSE_FILE");
    }
    // A cancel stops it, and the source is untouched.
    let mut polls = 0;
    let r = sparse_copy(&src, &dst, &mut || { polls += 1; polls > 3 }, |_, _| {});
    assert_eq!(r.unwrap_err(), "Cancelled");
    let _ = (fs::remove_file(&src), fs::remove_file(&dst));
}

/// The stream writer seeks over zero runs: a world whose middle is 3998 empty chunks (a 128 MB run,
/// sparse in the source too) parses the same after the write, and the output allocates a few
/// pages (unix; APFS needs a run this long to leave a hole).
#[test]
fn stream_skips_zero_runs() {
    const CS: u64 = 32768;
    const N: u64 = 4000; // chunks (0,0)..=(N-1,0); the first and last hold data
    let path = tmp_path("zeros", "src.eden");
    let dir_off = HEADER as u64 + N * CS;
    let (first, last) = (pattern(CS as usize, 7), pattern(CS as usize, 8));
    {
        let mut f = fs::File::create(&path).unwrap();
        let mut head = vec![0u8; HEADER];
        head[32..40].copy_from_slice(&dir_off.to_le_bytes());
        f.write_all(&head).unwrap();
        f.write_all(&first).unwrap();
        f.seek(SeekFrom::Start(dir_off - CS)).unwrap();
        f.write_all(&last).unwrap();
        for x in 0..N {
            f.write_all(&encode_dir_entry(x as i32, 0, HEADER as u64 + x * CS)).unwrap();
        }
    }
    let out = tmp_path("zeros", "out.eden");
    let result = std::panic::catch_unwind(|| {
        let file = fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let world = parse_world_inner(unsafe { MmapOptions::new().map_mut(&file) }.unwrap()).expect("parse");
        assert_eq!((world.chunk_size as u64, world.chunk_map.len() as u64), (CS, N));
        let w = &world;
        // A default context: no temp, so the stream writer.
        materialize_with(&WriteCtx::default(), out.to_str().unwrap(), w, &[(N as i32, 0)], &flat_params(w), fill_plan(w, None), None, || false, |_, _, _| {})
            .expect("materialize");
        assert_eq!(last_writer(), Some(Writer::Stream));
        #[cfg(unix)]
        assert!(allocated(&out) < 5 << 20, "zero runs left as holes: {} allocated of {}", allocated(&out), fs::metadata(&out).unwrap().len());
        let f = fs::File::open(&out).unwrap();
        let o = parse_world_inner(unsafe { MmapOptions::new().map_copy(&f) }.unwrap()).expect("parse output");
        assert_eq!(o.chunk_map.len() as u64, N + 1);
        for x in [0, 1, 1999, N as i32 - 2, N as i32 - 1] {
            assert!(chunk(&o, (x, 0)) == chunk(w, (x, 0)), "chunk {x}");
        }
        assert!(chunk(&o, (N as i32 - 1, 0)) == &last[..]);
        assert!(chunk(&o, (N as i32, 0)).iter().any(|&b| b != 0), "the new chunk was generated");
    });
    let _ = (fs::remove_file(&path), fs::remove_file(&out));
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// The u64-offset invariant through clone + append: a source chunk past 4 GiB keeps its offset and
/// bytes, and the new chunk lands after it (past 4 GiB too). The source is sparse and the output a
/// clone of it, so this costs a few pages of disk. macOS only: elsewhere the stream writer would
/// write 4 GiB for real.
#[cfg(target_os = "macos")]
#[test]
fn clone_append_offsets_past_4gib() {
    const CS: u64 = 32768;
    let far: u64 = (1u64 << 32) + HEADER as u64;
    let dir_off = far + CS;
    let path = tmp_path("4gib", "src.eden");
    let data = pattern(CS as usize, 4);
    {
        let mut f = fs::File::create(&path).unwrap();
        let mut head = vec![0u8; HEADER];
        head[32..40].copy_from_slice(&dir_off.to_le_bytes());
        f.write_all(&head).unwrap();
        f.seek(SeekFrom::Start(far)).unwrap();
        f.write_all(&data).unwrap();
        f.write_all(&encode_dir_entry(0, 0, HEADER as u64)).unwrap();
        f.write_all(&encode_dir_entry(1, 0, far)).unwrap();
    }
    // Only if this volume clones: a stream fallback would write the whole 4 GiB.
    let probe = tmp_path("4gib", "probe.eden");
    let clones = {
        use std::os::unix::ffi::OsStrExt;
        let (a, b) = (std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap(), std::ffi::CString::new(probe.as_os_str().as_bytes()).unwrap());
        unsafe { libc::clonefile(a.as_ptr(), b.as_ptr(), 0) == 0 }
    };
    let _ = fs::remove_file(&probe);
    if !clones {
        let _ = fs::remove_file(&path);
        eprintln!("clone_append_offsets_past_4gib: temp dir can't clone; skipped");
        return;
    }
    let result = std::panic::catch_unwind(|| {
        let file = fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let world = parse_world_inner(unsafe { MmapOptions::new().map_mut(&file) }.unwrap()).expect("parse");
        assert_eq!(world.chunk_map[&(1, 0)] as u64, far);
        let mut ws = WorldState::new();
        ws.world = Some(world);
        ws.temp_path = Some(path.clone());
        ws.temp_shared = true;
        let (r, writer, _) = {
            // Not `run`: its `fs::read` would pull 4 GiB into RAM. Map the output instead.
            let out = tmp_path("4gib", "out.eden");
            let w = ws.world.as_ref().unwrap();
            let r = materialize_with(
                &WriteCtx::of(&ws), out.to_str().unwrap(), w, &[(2, 0)], &flat_params(w), fill_plan(w, None), None, || false, |_, _, _| {},
            );
            let writer = last_writer();
            let o = r.as_ref().ok().map(|_| {
                let f = fs::File::open(&out).unwrap();
                parse_world_inner(unsafe { MmapOptions::new().map_copy(&f) }.unwrap()).expect("parse output")
            });
            let _ = fs::remove_file(&out);
            let o = o.expect("materialize");
            assert_eq!(o.chunk_map[&(1, 0)] as u64, far, "the far chunk keeps its u64 offset");
            assert_eq!(o.chunk_map[&(2, 0)] as u64, far + CS, "the new chunk lands past 4 GiB");
            assert!(chunk(&o, (1, 0)) == &data[..]);
            assert!(chunk(&o, (2, 0)).iter().any(|&b| b != 0), "the new chunk was generated");
            (r.unwrap(), writer, ())
        };
        assert_eq!((r.chunks_added, writer), (1, Some(Writer::Clone)));
    });
    let _ = fs::remove_file(&path);
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// 41.5c: the size hint is the disk cost of the writer that will probably run.
#[test]
fn size_hint_is_the_appended_bytes_on_a_clone() {
    use crate::worldgen::rebuild::size_hint;
    let g = ClassicGen::default_new(99);
    let src = classic_world_bytes(&g, 64, 8);
    let mut s = staged(&src, "hint");
    // The "open file" sits beside the temp, so they share a volume.
    s.ws.adopted = Some(crate::AdoptedSidecars { world_path: tmp_path("hint", "open.eden"), ..Default::default() });
    let w = s.world();
    let (chunk, existing) = (w.chunk_size as u64, w.chunk_map.len() as u64);
    let (cb0, cb1) = crate::creature_block_range(w);
    let tail = (w.file_tail().len() + cb1 - cb0) as u64;
    let add = 2u64;
    let appended = add * chunk + tail + 16 * (existing + add);
    let stream = 192 + (existing + add) * chunk + tail;

    let h = size_hint(&s.ws, Some(add), None).unwrap().bytes;
    if cfg!(target_os = "macos") {
        assert_eq!(h, appended);
        assert!(h * 4 < stream, "{h} vs {stream}");
    } else {
        let alloc = fs::metadata(&s.path).unwrap();
        assert!(h >= appended && h <= appended + alloc.len());
    }

    s.ws.temp_shared = false; // MAP_PRIVATE: the stream writer, the whole file
    assert_eq!(size_hint(&s.ws, Some(add), None).unwrap().bytes, stream);
}
