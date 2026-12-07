// Shared fixtures for the per-area test modules (moved out of lib.rs, ROADMAP 33.5).
use super::*;

#[allow(unused_imports)]
use super::*;

/// Build an anonymous MmapMut from a byte vector (tests only — no file on disk).
pub(super) fn mmap_from_bytes(data: Vec<u8>) -> MmapMut {
    let mut m = MmapMut::map_anon(data.len()).expect("anon mmap");
    m.copy_from_slice(&data);
    m
}

/// Which `WorldBytes` backend `world_from` builds (ROADMAP 37.N1c, native plan §5).
///
/// `VUENCEDIT_TEST_BACKEND` unset / `mapped` → today's anonymous map. `arena` → the lazy column
/// arena, which does not exist before 37.N2 (see [`ARENA_BUILT`]). `VUENCEDIT_TEST_ARENA_CAP=0`
/// is the cap-0 leg (evict every unpinned slot at every safe point); it implies `arena`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum TestBackend {
    Mapped,
    Arena { cap_zero: bool },
}

/// 37.N2c: the arena exists, so `world_from`'s arena branch builds a real arena world
/// ([`arena_world_from`]). Only the `arena` / `ARENA_CAP=0` legs ever take it; the default leg is
/// mapped, as before.
pub(super) const ARENA_BUILT: bool = true;

/// Pure parse of the two env values, so the selection is unit-testable without touching the process env.
pub(super) fn parse_test_backend(backend: Option<&str>, arena_cap: Option<&str>) -> TestBackend {
    let cap_zero = arena_cap.map(str::trim) == Some("0");
    match backend.map(|b| b.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("mapped") if !cap_zero => TestBackend::Mapped,
        None | Some("") | Some("mapped") | Some("arena") => TestBackend::Arena { cap_zero },
        Some(other) => panic!("VUENCEDIT_TEST_BACKEND must be `mapped` or `arena`, got `{other}`"),
    }
}

pub(super) fn test_backend() -> TestBackend {
    parse_test_backend(
        std::env::var("VUENCEDIT_TEST_BACKEND").ok().as_deref(),
        std::env::var("VUENCEDIT_TEST_ARENA_CAP").ok().as_deref(),
    )
}

/// Parse a world on the **mapped** backend regardless of the env switch. For tests that are
/// mapped-only by nature (native plan §5): parse/format tests, short-span chunks, > 4 GiB offsets,
/// WAL, incremental save, staging, the Windows trim.
pub(crate) fn mapped_world_from(bytes: Vec<u8>) -> LoadedWorld {
    parse_world_inner(mmap_from_bytes(bytes)).expect("parse")
}

/// Build a world from `.eden` bytes on the backend the env selects. The one construction every
/// backend-agnostic test uses; anything that must stay mapped calls [`mapped_world_from`].
///
/// On the arena legs the bytes become a throwaway in-memory `.emod` served by a real
/// `ColumnArena` ([`arena_world_from`]), so the world's **layout is the export's**, not the
/// input's: tests must find chunks with `chunk_range` / `chunk_map`, never by an offset they
/// computed from the `.eden` they built. A test whose world an `.emod` can't hold (short chunk
/// spans, a chunk the arena can't address) must call `mapped_world_from` and say why.
pub(crate) fn world_from(bytes: Vec<u8>) -> LoadedWorld {
    match test_backend() {
        TestBackend::Mapped => mapped_world_from(bytes),
        TestBackend::Arena { cap_zero } => {
            debug_assert!(ARENA_BUILT);
            arena_world_from(bytes, cap_zero)
        }
    }
}

/// `(0, 0)` isn't an addressable `.emod` key (`eden_format::emod::addressable`), but test worlds
/// put a chunk there all the time. So the throwaway `.emod` keys every column at `(cx + SHIFT,
/// cy + SHIFT)` and the arena's **directory rows are put back to the real coordinates** before
/// the world is parsed. Test-only: a real `.emod` never needs it.
const ARENA_KEY_SHIFT: i32 = 1000;

/// Converts `.eden` bytes into a throwaway `.emod` (`Store::create` + `put_column` + `commit` in
/// the temp dir) and opens it the way a native session does (`emod_native::build_native_world`):
/// the file becomes the world's **session file**, with a writable store, so edits spill into it
/// (37.N3) and dropping the world deletes it. With `cap_zero` the arena's cap is 0: every safe
/// point spills every pinned slot and evicts every unpinned one.
pub(super) fn arena_world_from(bytes: Vec<u8>, cap_zero: bool) -> LoadedWorld {
    arena_world_with_cap(bytes, if cap_zero { 0 } else { usize::MAX })
}

/// [`arena_world_from`] with an explicit cap (bytes).
pub(super) fn arena_world_with_cap(bytes: Vec<u8>, cap: usize) -> LoadedWorld {
    use eden_format::emod::{RecordType, Store};
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);

    let mapped = mapped_world_from(bytes.clone());
    assert!(
        mapped.chunk_span.is_empty(),
        "world_from(arena): a short chunk span can't live in an .emod column (always full stride); this test must use mapped_world_from"
    );
    assert!(bytes.len() >= 192, "world_from(arena): a world shorter than the 192-byte header can't be an .emod");
    let ptr_offset = u64::from_le_bytes(bytes[32..40].try_into().unwrap()) as usize;
    let mut chunks: Vec<((i32, i32), usize)> = mapped.chunk_map.iter().map(|(&k, &a)| (k, a)).collect();
    chunks.sort_by_key(|&(k, a)| (a, k));
    let last_end = chunks.iter().map(|&(_, a)| a + mapped.chunk_size).max().unwrap_or(192);
    let creatures = if last_end <= ptr_offset { &bytes[last_end..ptr_offset] } else { &bytes[..0] };
    let trailer = &bytes[mapped.trailer_start as usize..];

    let path = std::env::temp_dir().join(format!("vuencedit_{}_wf{}.session.emod", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_file(&path);
    let guard = emod_native::SessionFileGuard::new(path.clone());
    {
        let mut s = Store::create(&path, mapped.num_bands as u16, 1).expect("world_from(arena): create .emod");
        s.begin_batch();
        s.put_record(RecordType::WorldHeader, &bytes[..192]).unwrap();
        s.put_record(RecordType::Creatures, creatures).unwrap();
        if !trailer.is_empty() {
            s.put_record(RecordType::SignTrailer, trailer).unwrap();
        }
        for &((cx, cy), a) in &chunks {
            s.put_column(cx + ARENA_KEY_SHIFT, cy + ARENA_KEY_SHIFT, &bytes[a..a + mapped.chunk_size]).expect("world_from(arena): put_column");
        }
        s.commit().expect("world_from(arena): commit");
    }
    let fix = |layout: &mut crate::world_arena::ArenaLayout| {
        let stride = mapped.chunk_size;
        let tail_start = 192 + layout.slots.len() * stride;
        let dir_at = u64::from_le_bytes(layout.header[32..40].try_into().unwrap()) as usize - tail_start;
        let n = layout.slots.len();
        for row in layout.tail[dir_at..dir_at + n * 16].chunks_exact_mut(16) {
            for off in [0, 4] {
                let v = i32::from_le_bytes(row[off..off + 4].try_into().unwrap()) - ARENA_KEY_SHIFT;
                row[off..off + 4].copy_from_slice(&v.to_le_bytes());
            }
        }
    };
    emod_native::build_native_world(guard, cap, fix).expect("world_from(arena): open").world
}

/// The arena leg's constructor really builds an arena over the same content (so the suite on
/// `VUENCEDIT_TEST_BACKEND=arena` isn't silently running mapped), at the export layout, with chunk
/// (0,0) (which an `.emod` can't key) put back by the directory fix-up.
#[test]
fn arena_world_from_builds_a_real_arena() {
    let (m, a) = (mapped_world_from(make_test_world()), arena_world_from(make_test_world(), false));
    assert!(a.bytes.as_arena().is_some() && m.bytes.as_arena().is_none());
    assert_eq!(a.chunk_map.keys().collect::<Vec<_>>(), m.chunk_map.keys().collect::<Vec<_>>());
    assert_eq!((chunk0(&m), chunk0(&a)), (HEADER, 192), "the arena's image is the export layout");
    assert_eq!(a.bytes[at(&a, blk(3, 5, 0))], 7);
    assert!(a.chunk_bytes(0, 0) == m.chunk_bytes(0, 0));
    assert_eq!(a.bytes.as_arena().unwrap().stats().ready_slots, 1, "only the touched column decoded");
    assert!(arena_world_from(make_test_world(), true).bytes.as_arena().unwrap().over_cap() == false, "cap 0 but nothing decoded yet");
}

#[test]
fn test_backend_env_selection() {
    use TestBackend::*;
    assert_eq!(parse_test_backend(None, None), Mapped);
    assert_eq!(parse_test_backend(Some("mapped"), None), Mapped);
    assert_eq!(parse_test_backend(Some(""), Some("1")), Mapped);
    assert_eq!(parse_test_backend(Some("arena"), None), Arena { cap_zero: false });
    assert_eq!(parse_test_backend(Some("ARENA"), Some("0")), Arena { cap_zero: true });
    assert_eq!(parse_test_backend(None, Some("0")), Arena { cap_zero: true }, "cap 0 implies arena");
    assert_eq!(parse_test_backend(Some("mapped"), Some("0")), Arena { cap_zero: true });
}

/// Build the smallest valid .eden binary that exercises the parser and editor:
///   - 4 096-byte header section (pointer-table offset + name + padding)
///   - 32 768-byte chunk block at offset 4 096, chunk coord (0, 0)
///   - 16-byte pointer-table entry at offset 36 864
///
/// Test blocks pre-placed (all in column lx=3, ly=5 of chunk (0,0)):
///   z=0  (band 0, lz 0) → Wood  (type 7)   — tests z_min boundary
///   z=17 (band 1, lz 1) → Stone (type 2) + paint byte 5
///   z=48 (band 3, lz 0) → Dirt  (type 3)   — tests z_max boundary
///
/// Bystander block (different column, must survive delete):
///   lx=7, ly=2, z=32 (band 2, lz 0) → Grass (type 8)
pub(super) fn make_test_world() -> Vec<u8> {
    const HEADER: usize = 4096;
    const CHUNK:  usize = 32768;
    const ENTRY:  usize = 16;

    let chunk_off:   u32 = HEADER as u32;
    let ptr_off:     u32 = (HEADER + CHUNK) as u32;
    let total:       usize = HEADER + CHUNK + ENTRY;

    let mut b = vec![0u8; total];

    // Header: pointer-table offset at bytes 32–35 (little-endian u32)
    b[32..36].copy_from_slice(&ptr_off.to_le_bytes());
    // World name at 40–48
    b[40..49].copy_from_slice(b"TestWorld");

    // Helper: absolute byte index of block at (lx, ly, z) inside the chunk
    let block = |lx: usize, ly: usize, z: i32| -> usize {
        let band = (z / 16) as usize;
        let lz   = (z % 16) as usize;
        HEADER + band * 8192 + lx * 256 + ly * 16 + lz
    };
    let paint = |lx: usize, ly: usize, z: i32| block(lx, ly, z) + 4096;

    // Column under test: lx=3, ly=5
    b[block(3, 5,  0)] = 7; // Wood  — z_min boundary
    b[block(3, 5, 17)] = 2; // Stone
    b[paint(3, 5, 17)] = 5; // paint
    b[block(3, 5, 48)] = 3; // Dirt  — z_max boundary

    // Bystander: lx=7, ly=2, z=32
    b[block(7, 2, 32)] = 8; // Grass — must not be touched by delete

    // Pointer-table entry: (cx=0, cy=0) → chunk_off
    let pe = (HEADER + CHUNK) as usize;
    b[pe..pe+2].copy_from_slice(&0i16.to_le_bytes());   // cx
    b[pe+4..pe+6].copy_from_slice(&0i16.to_le_bytes()); // cy
    b[pe+8..pe+12].copy_from_slice(&chunk_off.to_le_bytes()); // file offset

    b
}

// Byte index of block/paint for lx=3,ly=5 relative to file start (chunk at 4096)
pub(super) const HEADER: usize = 4096;
pub(super) fn blk(lx: usize, ly: usize, z: i32) -> usize {
    let band = (z / 16) as usize;
    let lz   = (z % 16) as usize;
    HEADER + band * 8192 + lx * 256 + ly * 16 + lz
}
pub(super) fn pnt(lx: usize, ly: usize, z: i32) -> usize { blk(lx, ly, z) + 4096 }

/// Where chunk (0,0)'s data starts in `world`: `HEADER` for a mapped `make_test_world()`, 192 on the
/// arena (whose image is the export layout, not the input's).
pub(super) fn chunk0(world: &LoadedWorld) -> usize {
    world.chunk_range(0, 0).expect("chunk (0,0)").0
}

/// Translates an absolute offset laid out for `make_test_world()` (`blk`, `pnt`, `HEADER + i`) into
/// `world`'s real layout. The identity on a mapped world, so a test using it runs on every backend.
pub(super) fn at(world: &LoadedWorld, abs: usize) -> usize {
    chunk0(world) + (abs - HEADER)
}

/// `world.bytes[at(world, abs)] = v` (which the borrow checker won't take in one expression).
pub(super) fn put(world: &mut LoadedWorld, abs: usize, v: u8) {
    let a = at(world, abs);
    world.bytes[a] = v;
}

/// Lamp buckets are `FxHashSet`s (unordered); tests compare a sorted `Vec`.
pub(super) fn sorted_lamps(s: &FxHashSet<[i32; 3]>) -> Vec<[i32; 3]> {
    let mut v: Vec<[i32; 3]> = s.iter().copied().collect();
    v.sort_unstable();
    v
}

/// `make_test_world()` plus a *second* directory entry for chunk (1, 0) whose offset carries a
/// nonzero high word (`chunk_off + 2^32`) — the signature of a chunk stored past the 4 GiB
/// mark, as seen on the real corrupted-mosaic worlds in `DIAGNOSE/DIAGNOSIS.md`. Chunk (0, 0)
/// still parses normally so the world loads at all; the bogus entry is correctly decoded as a
/// >4 GiB offset and then rejected by Pass B for pointing past EOF.
pub(super) fn make_test_world_with_high_offset_entry() -> Vec<u8> {
    let mut b = make_test_world();
    let mut entry = vec![0u8; 16];
    entry[0..4].copy_from_slice(&1i32.to_le_bytes());                      // cx = 1
    entry[4..8].copy_from_slice(&0i32.to_le_bytes());                      // cy = 0
    entry[8..16].copy_from_slice(&(HEADER as u64 + (1u64 << 32)).to_le_bytes());
    b.extend_from_slice(&entry);
    b
}

/// A directory entry whose high offset word (bytes [12..16]) is nonzero names a chunk stored
/// past the 4 GiB mark. Pass B must reject it for pointing past EOF (never inserted into
/// `chunk_map`) while the file's other, valid chunk still loads normally.
#[test]
pub(super) fn test_parse_rejects_bogus_high_offset_entry_but_loads_valid_chunk() {
    let world = mapped_world_from(make_test_world_with_high_offset_entry());
    assert!(world.chunk_map.contains_key(&(0, 0)), "the valid chunk must still load");
    assert!(!world.chunk_map.contains_key(&(1, 0)), "the bogus >4 GiB entry must be excluded");
}

/// Stage 0 originally forced worlds like this into a read-only mode (since lifted once Stages
/// 1/3/5 closed the underlying corruption vectors — see the plan doc's "Lift the flag at the
/// end of Stage 5" note). Regression guard: editing the valid chunk in a world that carries a
/// stray >4 GiB directory entry elsewhere must succeed like any other edit.
#[test]
pub(super) fn test_with_edit_succeeds_despite_bogus_high_offset_entry() {
    let world = mapped_world_from(make_test_world_with_high_offset_entry());

    let mut ws = WorldState::new();
    ws.world = Some(world);

    let result = with_edit(&mut ws, "delete", (0, 0, 15, 15), |world| {
        delete_blocks_inner(world, 0, 0, 15, 15, 0, 63, None);
        Ok(())
    });

    assert!(result.is_ok(), "edit must succeed: {:?}", result.err());
    assert_eq!(ws.world.as_ref().unwrap().bytes[blk(3, 5, 0)], 0, "chunk (0,0) must have been edited");
    assert!(!ws.undo_stack.is_empty(), "a normal edit must push an undo entry");
}

/// The u64-offset invariant, positive path (30.1 / audit C-05): a chunk stored past the 4 GiB
/// mark must parse, edit and undo with every byte landing at its true address. The file is
/// sparse (`set_len`), so it costs a few pages of disk. Unix only: NTFS sparseness needs
/// verifying on CI before this runs there.
#[cfg(unix)]
#[test]
pub(super) fn test_chunk_past_4gib_parses_edits_and_undoes() {
    use std::io::{Seek, SeekFrom, Write};
    const CHUNK: u64 = 32768;
    let far_off: u64 = (1u64 << 32) + HEADER as u64;
    let dir_off: u64 = far_off + CHUNK;
    let path = std::env::temp_dir().join(format!("vuencedit-4gib-{}.eden", std::process::id()));
    {
        let mut f = fs::File::create(&path).unwrap();
        let mut head = vec![0u8; HEADER];
        head[32..40].copy_from_slice(&dir_off.to_le_bytes()); // directory offset: u64
        head[40..49].copy_from_slice(b"TestWorld");
        f.write_all(&head).unwrap();
        // Near chunk (0,0) at HEADER stays zeros; the far chunk (1,0) is the one under test.
        let mut dir = Vec::new();
        for (cx, off) in [(0i32, HEADER as u64), (1, far_off)] {
            dir.extend_from_slice(&cx.to_le_bytes());
            dir.extend_from_slice(&0i32.to_le_bytes());
            dir.extend_from_slice(&off.to_le_bytes());
        }
        f.seek(SeekFrom::Start(dir_off)).unwrap();
        f.write_all(&dir).unwrap();
        f.set_len(dir_off + dir.len() as u64).unwrap();
    }
    let result = std::panic::catch_unwind(|| {
        let world = parse_world_inner(map_staged_temp_ex(&path).unwrap().0).expect("parse");
        assert_eq!(world.chunk_map.get(&(1, 0)).copied(), Some(far_off as usize), "far chunk keeps its full u64 offset");
        let mut ws = WorldState::new();
        ws.world = Some(world);
        let (ex, ey) = (16 + 3, 5); // chunk (1,0), local (3,5) — world coords are min_x-relative
        let min_x = ws.world.as_ref().unwrap().min_x;
        let ex = ex + (0 - min_x) * 16;
        let at = far_off as usize + 3 * 256 + 5 * 16 + 1; // band 0, lz 1
        with_edit(&mut ws, "far-edit", (ex, ey, ex, ey), |w| {
            set_block_abs(w, ex, ey, 1, 7, 5);
            Ok(())
        })
        .expect("edit");
        assert_eq!(ws.world.as_ref().unwrap().bytes[at], 7, "edit landed at the >4 GiB address");
        assert_eq!(ws.world.as_ref().unwrap().bytes[HEADER + 3 * 256 + 5 * 16 + 1], 0, "near chunk untouched");
        step_history(&mut ws, Dir::Undo).expect("undo");
        assert_eq!(ws.world.as_ref().unwrap().bytes[at], 0, "undo restored the far byte");
    });
    let _ = fs::remove_file(&path);
    if let Err(e) = result { std::panic::resume_unwind(e); }
}

mod format;
mod undo;
mod save;
mod sculpt;
mod selection;
mod terrain;
mod epfab;
mod records;
mod arena;
mod column_view;
mod trim;
mod writers;
mod emod_append;
mod split;
mod fs_helpers;

pub(crate) use sculpt::{make_bumpy_world_grid, ws_with};
#[allow(unused_imports)]
pub(crate) use format::*;
#[allow(unused_imports)]
pub(crate) use undo::*;
#[allow(unused_imports)]
pub(crate) use save::*;
#[allow(unused_imports)]
pub(crate) use sculpt::*;
#[allow(unused_imports)]
pub(crate) use selection::*;
#[allow(unused_imports)]
pub(crate) use terrain::*;
#[allow(unused_imports)]
pub(crate) use epfab::*;
