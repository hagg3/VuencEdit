//! Which generator fills an opened world's unsaved columns (38.2, plan
//! `worldgen-rewrite-plan-2026-11-22.md` §3.3): `eden_format::generator::resolve` fed from a
//! [`LoadedWorld`], plus Emod's legacy cave detection over the world's saved columns.
//!
//! Runs once per load (and per autosave recovery) **before** the world is installed, so no
//! `AppState` guard is held. The answer is stored in [`LoadedWorld::generator`] and reported as
//! [`GeneratorInfo`] in `WorldMeta`. Nothing here writes: VuencEdit never adds a record or mirror to
//! a world it only opened (plan §0 #11).

use eden_format::emod::{Codecs, ReadStatus, RecordType, BAND};
use eden_format::generator::{legacy_cave_sample, legacy_caves_verdict, resolve, Generator, Source, RESERVED_LEN};
use serde::Serialize;

use super::classic1x::classic_cave_votes;
use crate::LoadedWorld;

/// `fm_detectLegacyCaves`' vote totals `(cells, air)` for `seed` over `world`'s saved columns, or
/// `None` when it has none. Columns are taken in file-offset order (Emod's `columnKeys()` order:
/// `ord`, i.e. the source `.eden`'s offset rank; for a native `.emod` the arena's slots are in `ord`
/// order too), at most 64, evenly strided. A column that doesn't read (a damaged `.emod` column) is
/// skipped but still uses its sample, as in Emod. Native worlds read cold columns into a local
/// buffer, never into the arena (no residency growth, the 37.N5a rule).
pub(crate) fn legacy_cave_votes(world: &LoadedWorld, seed: i32) -> Option<(i64, i64)> {
    let keys = keys_in_file_order(world);
    if keys.is_empty() {
        return None;
    }
    let (mut cells, mut air) = (0i64, 0i64);
    let mut scratch = Vec::new();
    for i in legacy_cave_sample(keys.len()) {
        let (cx, cy) = keys[i];
        with_saved_column(world, cx, cy, &mut scratch, |col| {
            // A short span (the neighbour overlaps it) votes over the bands it really has.
            let bands = world.num_bands.min(col.len() / BAND) as i32;
            // File chunk (cx, cy) is Emod's column (cx, cz).
            classic_cave_votes(seed, cx, cy, col, bands, &mut cells, &mut air);
        });
    }
    Some((cells, air))
}

/// The world's saved chunk keys in file-offset order (Emod's `columnKeys()` order, see
/// [`legacy_cave_votes`]).
pub(crate) fn keys_in_file_order(world: &LoadedWorld) -> Vec<(i32, i32)> {
    let mut keys: Vec<((i32, i32), usize)> = world.chunk_map.iter().map(|(&k, &a)| (k, a)).collect();
    keys.sort_unstable_by_key(|&(k, a)| (a, k));
    keys.into_iter().map(|(k, _)| k).collect()
}

/// Runs `f` over saved chunk `(cx, cy)`'s bytes (its span, which may be short), or returns `None`
/// when it has none or doesn't read (a damaged `.emod` column). A native world's cold column is
/// decoded into `scratch`, never into the arena (no residency growth, the 37.N5a rule).
pub(crate) fn with_saved_column<R>(
    world: &LoadedWorld, cx: i32, cy: i32, scratch: &mut Vec<u8>, f: impl FnOnce(&[u8]) -> R,
) -> Option<R> {
    let (addr, end) = world.chunk_range(cx, cy)?;
    match world.bytes.as_arena().and_then(|a| a.slot_at(addr).map(|s| (a, s))) {
        None => Some(f(&world.bytes[addr..end])),
        Some((a, slot)) => match a.peek_slot(slot) {
            Some(b) => Some(f(&b[..end - addr])),
            None => {
                scratch.clear();
                scratch.resize(a.stride(), 0);
                let (st, _) = a.decode_into(slot, scratch);
                matches!(st, ReadStatus::Ok | ReadStatus::Fallback).then(|| f(&scratch[..end - addr]))
            }
        },
    }
}

/// The world's `GENERATOR` record as `resolve` wants it: from the arena's source for a native
/// `.emod`, else `staged` (a staged `.emod` session's), else none (`.eden`, zip).
pub(crate) fn generator_record_of(world: &LoadedWorld, staged: Option<&[u8]>) -> Option<Vec<u8>> {
    let Some(a) = world.bytes.as_arena() else { return staged.map(<[u8]>::to_vec) };
    let src = a.source();
    match src.index().read_record(src.file(), RecordType::Generator, &mut Codecs::new()) {
        (ReadStatus::Absent, _) => None,
        (ReadStatus::AirDamaged, _) => Some(Vec::new()),
        (_, v) => Some(v),
    }
}

/// Resolves and stores `world.generator` (see the module doc). `staged` is a staged `.emod`
/// session's record ([`generator_record_of`]).
pub(crate) fn resolve_world_generator(world: &mut LoadedWorld, staged: Option<&[u8]>) {
    let t0 = std::time::Instant::now();
    let (seed, reserved) = {
        let h = &world.bytes[..192];
        (i32::from_le_bytes(h[0..4].try_into().expect("4 bytes")), <[u8; RESERVED_LEN]>::try_from(&h[152..192]).expect("40 bytes"))
    };
    let record = generator_record_of(world, staged);
    let mut votes = None;
    let g = resolve(seed, record.as_deref(), &reserved, || {
        votes = legacy_cave_votes(world, seed);
        votes.map(|(cells, air)| legacy_caves_verdict(cells, air))
    });
    if let Some((cells, air)) = votes {
        crate::timing_log!("[LOAD] generator: legacy cave detection {air}/{cells} carved cells are air  ms={}", t0.elapsed().as_millis());
    }
    crate::timing_log!("[LOAD] generator: {:?}", GeneratorInfo::from(&g));
    world.generator = g;
}

/// `WorldMeta.generator`: what fills the world's unsaved land, for the frontend (38.5's readout,
/// Stage 39). JSON-small, so `Serialize` is fine here (the crate's `Generator` stays serde-free).
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum GeneratorInfo {
    /// Seed 0 (flat beyond the saved area) or 333333 (the bundled map).
    None,
    /// Classic terrain. `source`: `"record"` (`.emod`), `"mirror"` (`.eden` header) or `"legacy"`
    /// (a 1.x world; `flags & 1` = its caves were detected).
    Classic {
        source: &'static str,
        seed: i32,
        scale4: u8,
        hilliness: u8,
        caves: u8,
        trees: u8,
        flowers: u8,
        clouds: u8,
        size: u8,
        profile: u8,
        flags: u8,
    },
    /// A `GENERATOR` record this build can't use (made by a newer Eden CE, or damaged): unsaved land
    /// stays empty in Emod. `generator`/`revision` are the record's first two fields when it has them.
    Void { generator: Option<u16>, revision: Option<u16> },
}

impl From<&Generator> for GeneratorInfo {
    fn from(g: &Generator) -> Self {
        match g {
            Generator::None => GeneratorInfo::None,
            Generator::Classic { g, source } => GeneratorInfo::Classic {
                source: match source {
                    Source::Record => "record",
                    Source::Mirror => "mirror",
                    Source::Legacy => "legacy",
                },
                seed: g.seed,
                scale4: g.scale4,
                hilliness: g.hilliness,
                caves: g.caves,
                trees: g.trees,
                flowers: g.flowers,
                clouds: g.clouds,
                size: g.size,
                profile: g.profile,
                flags: g.flags,
            },
            Generator::Void { raw } => {
                let u16_at = |o: usize| raw.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
                GeneratorInfo::Void { generator: u16_at(0), revision: u16_at(2) }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worldgen::classic1x::tests::load_fixture;
    use crate::worldgen::layout::window_to_chunk;
    use crate::{read_ws, AppState, WorldState};
    use eden_format::generator::{ClassicGen, CAVES_OFF};

    const CHUNK: usize = 4 * BAND; // 64z

    /// The fixture's columns as `.eden` chunks, in the fixture's order (Emod's selftest writes them
    /// in that order, so their `ord`, and its sample, follow it).
    fn fixture_chunks() -> (i32, Vec<((i32, i32), Vec<u8>)>) {
        let fx = load_fixture();
        let zero = vec![0u8; 256 * 64];
        let chunks = fx
            .keys
            .iter()
            .enumerate()
            .map(|(i, &k)| {
                let mut c = vec![0u8; CHUNK];
                window_to_chunk(&fx.types[i * 256 * 64..(i + 1) * 256 * 64], &zero, 16, 16, 64, 0, 0, &mut c);
                (k, c)
            })
            .collect();
        (fx.seed, chunks)
    }

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("vuencedit_resolve_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn load(path: &std::path::Path, dir: &std::path::Path, native: bool) -> (crate::WorldMeta, Option<(i64, i64)>) {
        let st: AppState = std::sync::RwLock::new(WorldState::new());
        let meta = crate::load_world_dir(path.to_str().unwrap().into(), &st, None, Some(dir), native).expect("load");
        let ws = read_ws(&st);
        let w = ws.world.as_ref().unwrap();
        let votes = legacy_cave_votes(w, i32::from_le_bytes(w.bytes[0..4].try_into().unwrap()));
        let temp = ws.temp_path.clone();
        drop(ws);
        drop(st);
        if let Some(t) = temp {
            let _ = std::fs::remove_file(t);
        }
        (meta, votes)
    }

    /// Emod's `--classic-selftest` leg 5(a) (`port/src/harness/mode_world.cpp`): the 1.x fixture world
    /// (seed 295449, 159 saved columns, no record, no mirror) loads as the legacy profile with caves
    /// detected **off**, `flags` 1, over ≥ 2,000 voting cells. Checked through `load_world` on a
    /// `.eden` and on a native `.emod` (the arena's transient read), and against votes taken straight
    /// from the fixture's own columns over the same sample.
    #[test]
    fn legacy_cave_detection_votes_like_emod() {
        let (seed, chunks) = fixture_chunks();
        assert_eq!((seed, chunks.len()), (295_449, 159));

        // Expected: the sample (every 2nd of 159, 64 of them) voted from the fixture directly.
        let (mut cells, mut air) = (0i64, 0i64);
        for i in legacy_cave_sample(chunks.len()) {
            let ((cx, cz), c) = &chunks[i];
            classic_cave_votes(seed, *cx, *cz, c, 4, &mut cells, &mut air);
        }
        assert!(cells >= 2000, "Emod's selftest needs ≥ 2,000 voting cells, got {cells}");
        assert_eq!(legacy_caves_verdict(cells, air), CAVES_OFF, "{air}/{cells} air");
        // Pinned from this port (Emod's selftest prints, but doesn't pin, its totals).
        assert_eq!((cells, air), (PINNED_CELLS, PINNED_AIR));
        let want = GeneratorInfo::from(&Generator::Classic {
            g: ClassicGen { flags: 1, ..ClassicGen::legacy(seed) },
            source: Source::Legacy,
        });

        let dir = tmp_dir("legacy");
        // A `.eden`: header (seed, version 4, no mirror), the chunks in order, the directory.
        let eden = dir.join("legacy.eden");
        {
            let n = chunks.len();
            let dir_off = 192 + n * CHUNK;
            let mut b = vec![0u8; 192];
            b[0..4].copy_from_slice(&seed.to_le_bytes());
            b[32..40].copy_from_slice(&(dir_off as u64).to_le_bytes());
            b[40..46].copy_from_slice(b"Legacy");
            b[92..96].copy_from_slice(&4i32.to_le_bytes());
            for (_, c) in &chunks {
                b.extend_from_slice(c);
            }
            for (i, ((cx, cy), _)) in chunks.iter().enumerate() {
                b.extend_from_slice(&crate::encode_dir_entry(*cx, *cy, (192 + i * CHUNK) as u64));
            }
            std::fs::write(&eden, b).unwrap();
        }
        let (meta, votes) = load(&eden, &dir, false);
        assert_eq!(meta.generator, want, ".eden");
        assert_eq!(votes, Some((cells, air)), ".eden votes");

        // The same world as an `.emod`, opened natively: cold columns decode outside the arena.
        let emod = dir.join("legacy.emod");
        {
            use eden_format::emod::Store;
            let mut s = Store::create(&emod, 4, 1).unwrap();
            let mut h = vec![0u8; 192];
            h[0..4].copy_from_slice(&seed.to_le_bytes());
            h[40..46].copy_from_slice(b"Legacy");
            h[92..96].copy_from_slice(&4i32.to_le_bytes());
            s.begin_batch();
            s.put_record(RecordType::WorldHeader, &h).unwrap();
            s.put_record(RecordType::Creatures, &[]).unwrap();
            for ((cx, cy), c) in &chunks {
                s.put_column(*cx, *cy, c).unwrap();
            }
            s.commit().unwrap();
        }
        let (meta, votes) = load(&emod, &dir, true);
        assert_eq!(meta.generator, want, "native .emod");
        assert_eq!(votes, Some((cells, air)), "native .emod votes");
        let (meta, _) = load(&emod, &dir, false);
        assert_eq!(meta.generator, want, "staged .emod");
        let _ = std::fs::remove_dir_all(&dir);
    }
    const PINNED_CELLS: i64 = 148_748;
    const PINNED_AIR: i64 = 0;

    #[test]
    fn worlds_without_a_seed_or_with_a_mirror_skip_detection() {
        let dir = tmp_dir("mirror");
        let mk = |seed: i32, mirror: Option<&ClassicGen>| {
            let mut b = vec![0u8; 192 + CHUNK + 16];
            b[0..4].copy_from_slice(&seed.to_le_bytes());
            b[32..40].copy_from_slice(&((192 + CHUNK) as u64).to_le_bytes());
            b[92..96].copy_from_slice(&4i32.to_le_bytes());
            if let Some(g) = mirror {
                b[152..188].copy_from_slice(&eden_format::generator::encode_mirror(g));
            }
            b[192 + CHUNK..].copy_from_slice(&crate::encode_dir_entry(4096, 4096, 192));
            let p = dir.join(format!("w{seed}.eden"));
            std::fs::write(&p, b).unwrap();
            p
        };
        assert_eq!(load(&mk(0, None), &dir, false).0.generator, GeneratorInfo::None);
        assert_eq!(load(&mk(333_333, None), &dir, false).0.generator, GeneratorInfo::None);
        let g = ClassicGen { trees: 3, ..ClassicGen::default_new(55) };
        assert_eq!(
            load(&mk(55, Some(&g)), &dir, false).0.generator,
            GeneratorInfo::from(&Generator::Classic { g, source: Source::Mirror })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
