//! Which generator fills a world's unsaved columns: the `GENERATOR` record, its `.eden` mirror, and
//! the rule that picks between them (ROADMAP-EDIT 38.2, plan `worldgen-rewrite-plan-2026-11-22.md`
//! §3.1).
//!
//! A port of Emod's `Classes/TerrainGenerator.{h,cpp}` (`ClassicGen`, `classic_legacy_params`,
//! `classic_default_params`, `classic_encode_record`/`classic_decode_record`,
//! `classic_encode_mirror`/`classic_decode_mirror`) and `Classes/FileManager.cpp`
//! (`fm_resolveGenerator` + the seed gate of `fm_setupGenerator`). Emod's code is the source of
//! truth; where its docs and its code disagree, this follows the code. GPL-3.0-only: listed in
//! `NOTICE.md` §1a.
//!
//! - **Record** (28 B, `.emod` `GENERATOR`): `u16 generator` (1 = Classic), `u16 revision` (1),
//!   `i32 seed`, then nine `u8` settings at 8..16, and bytes 17..27 zero. A decoder refuses anything
//!   else (a newer generator or revision, a non-zero tail byte, an out-of-range field, a wrong
//!   length): that world was made by a newer Emod, and its unsaved land is **void**.
//! - **Mirror** (36 B at header `reserved[]` @152, `.eden`): `"EMG1"` + the record + CRC-32 of those
//!   32 bytes. A mirror that fails its magic, CRC or record decode is simply absent.
//! - **[`resolve`]** is `fm_resolveGenerator`'s order. A record whose seed isn't `level_seed` is
//!   void; a **mirror** whose seed isn't `level_seed` is ignored (the legacy rule follows), exactly as
//!   Emod's code does.
//!
//! No `Serialize` here (crate rule): the app wraps [`Generator`] in its own JSON type.

use crate::emod::container::{crc32, GENERATOR_LEN};
use crate::emod::export::{generator_mirror, GEN_MIRROR_MAGIC};

/// `GENERATOR.generator` for Classic.
pub const GENERATOR_CLASSIC: u16 = 1;
/// The only Classic revision this build knows.
pub const CLASSIC_REVISION: u16 = 1;
/// Length of the `.eden` mirror (`"EMG1"` + record + CRC-32); the rest of `reserved[]` (4 B) is zero.
pub const MIRROR_LEN: usize = 36;
/// Length of the header's `reserved[]` (@152..192).
pub const RESERVED_LEN: usize = 40;
/// The bundled map's `level_seed` (`DEFAULT_LEVEL_SEED`, `TerrainGen2.h`): never Classic.
pub const DEFAULT_LEVEL_SEED: i32 = 333_333;

pub const CAVES_OFF: u8 = 0;
pub const CAVES_2011: u8 = 1;
pub const CAVES_DEEP: u8 = 2;
pub const PROFILE_NEW: u8 = 0;
pub const PROFILE_LEGACY: u8 = 1;
/// `flags` bit 0: the caves setting was detected from a legacy world's saved columns.
pub const FLAG_CAVES_DETECTED: u8 = 1;

/// The `GENERATOR` record's fields (Emod `struct ClassicGen`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClassicGen {
    /// = `level_seed`.
    pub seed: i32,
    /// Scale ×4: 4 (1×), 6, 8, 12, 16; above 4 only on 256z worlds.
    pub scale4: u8,
    /// 0 Plains, 1 Rolling, 2 Classic, 3 Rugged, 4 Wild.
    pub hilliness: u8,
    /// [`CAVES_OFF`], [`CAVES_2011`] or [`CAVES_DEEP`].
    pub caves: u8,
    /// 0 None, 1 Sparse, 2 Classic, 3 Dense.
    pub trees: u8,
    /// 0/1: block 12 patches.
    pub flowers: u8,
    /// 0/1.
    pub clouds: u8,
    /// 0 extended, 1 2880 square (Eden CE walls it).
    pub size: u8,
    /// [`PROFILE_NEW`] or [`PROFILE_LEGACY`].
    pub profile: u8,
    /// Bit 0: [`FLAG_CAVES_DETECTED`].
    pub flags: u8,
}

impl ClassicGen {
    /// `classic_legacy_params`: a 1.x world's terrain (caves off until detected).
    pub fn legacy(seed: i32) -> Self {
        ClassicGen {
            seed,
            scale4: 4,
            hilliness: 2,
            caves: CAVES_OFF,
            trees: 2,
            flowers: 1,
            clouds: 1,
            size: 0,
            profile: PROFILE_LEGACY,
            flags: 0,
        }
    }

    /// `classic_default_params`: a new world's defaults.
    pub fn default_new(seed: i32) -> Self {
        ClassicGen { profile: PROFILE_NEW, ..Self::legacy(seed) }
    }
}

/// `classic_encode_record`.
pub fn encode_record(g: &ClassicGen) -> [u8; GENERATOR_LEN] {
    let mut out = [0u8; GENERATOR_LEN];
    out[0..2].copy_from_slice(&GENERATOR_CLASSIC.to_le_bytes());
    out[2..4].copy_from_slice(&CLASSIC_REVISION.to_le_bytes());
    out[4..8].copy_from_slice(&g.seed.to_le_bytes());
    out[8..17].copy_from_slice(&[g.scale4, g.hilliness, g.caves, g.trees, g.flowers, g.clouds, g.size, g.profile, g.flags]);
    out
}

/// `classic_decode_record`: `Some` only for a Classic revision-1 record with every field in range.
pub fn decode_record(b: &[u8]) -> Option<ClassicGen> {
    if b.len() != GENERATOR_LEN {
        return None;
    }
    if b[0] != 1 || b[1] != 0 || b[2] != 1 || b[3] != 0 {
        return None;
    }
    if b[17..].iter().any(|&v| v != 0) {
        return None; // a revision this build does not know
    }
    let t = ClassicGen {
        seed: i32::from_le_bytes(b[4..8].try_into().expect("4 bytes")),
        scale4: b[8],
        hilliness: b[9],
        caves: b[10],
        trees: b[11],
        flowers: b[12],
        clouds: b[13],
        size: b[14],
        profile: b[15],
        flags: b[16],
    };
    if !matches!(t.scale4, 4 | 6 | 8 | 12 | 16) {
        return None;
    }
    if t.hilliness > 4
        || t.caves > 2
        || t.trees > 3
        || t.flowers > 1
        || t.clouds > 1
        || t.size > 1
        || t.profile > 1
        || t.flags & !FLAG_CAVES_DETECTED != 0
    {
        return None;
    }
    Some(t)
}

/// `classic_encode_mirror`: the 36 bytes for header @152 (the other 4 of `reserved[]` stay zero).
pub fn encode_mirror(g: &ClassicGen) -> [u8; MIRROR_LEN] {
    generator_mirror(&encode_record(g))
}

/// `classic_decode_mirror`: `Some` only for a valid magic, a matching CRC and a decodable record.
/// Takes the whole `reserved[]` (or at least its first 36 bytes).
pub fn decode_mirror(reserved: &[u8]) -> Option<ClassicGen> {
    let m = reserved.get(..MIRROR_LEN)?;
    if m[..4] != GEN_MIRROR_MAGIC {
        return None;
    }
    if crc32(&m[..32]).to_le_bytes() != m[32..36] {
        return None;
    }
    decode_record(&m[4..32])
}

/// Where a Classic world's settings came from (Emod `WP_GEN_RECORD` / `_MIRROR` / `_LEGACY`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The `.emod`'s live `GENERATOR` record.
    Record,
    /// The `.eden` header's `EMG1` mirror.
    Mirror,
    /// Neither: a 1.x random-seed world, legacy profile, caves detected from its saved columns.
    Legacy,
}

/// What fills a world's unsaved columns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Generator {
    /// `level_seed` 0 (flat beyond the saved area) or 333333 (the bundled map).
    None,
    /// Classic terrain from `g`.
    Classic { g: ClassicGen, source: Source },
    /// The world has a `GENERATOR` record this build can't use (a newer generator or revision, a
    /// record that doesn't decode, or a seed that isn't `level_seed`): Emod leaves its unsaved land
    /// empty. `raw` is the record as read (empty when it didn't decode at all), kept for display;
    /// the record itself is never rewritten.
    Void { raw: Vec<u8> },
}

/// `fm_resolveGenerator` with `fm_setupGenerator`'s seed gate in front.
///
/// - `seed`: the header's `level_seed`.
/// - `record`: `None` when the world has no `GENERATOR` record (every `.eden`); `Some(bytes)` when it
///   has one, with `bytes` **empty** if the record is present but doesn't read (Emod: `hasRecord` but
///   `readRecord` fails ⇒ void, never a fall-through to the mirror).
/// - `reserved`: header bytes 152..192.
/// - `legacy_caves`: runs only when the legacy rule applies. `Some(caves)` = detected from the saved
///   columns (`flags` gets bit 0); `None` = the world has no columns (caves stay off, `flags` 0).
pub fn resolve(
    seed: i32, record: Option<&[u8]>, reserved: &[u8; RESERVED_LEN], legacy_caves: impl FnOnce() -> Option<u8>,
) -> Generator {
    if seed == 0 || seed == DEFAULT_LEVEL_SEED {
        return Generator::None;
    }
    if let Some(rec) = record {
        return match decode_record(rec) {
            Some(g) if g.seed == seed => Generator::Classic { g, source: Source::Record },
            _ => Generator::Void { raw: rec.to_vec() },
        };
    }
    if let Some(g) = decode_mirror(reserved).filter(|g| g.seed == seed) {
        return Generator::Classic { g, source: Source::Mirror };
    }
    let mut g = ClassicGen::legacy(seed);
    if let Some(caves) = legacy_caves() {
        g.caves = caves;
        g.flags = FLAG_CAVES_DETECTED;
    }
    Generator::Classic { g, source: Source::Legacy }
}

/// `fm_detectLegacyCaves`' verdict from its vote totals: 2011 caves when at least 2,000 cells the
/// 2011 model carves were sampled and at least half of them are air in the save.
pub fn legacy_caves_verdict(cells: i64, air: i64) -> u8 {
    if cells >= 2000 && air * 2 >= cells {
        CAVES_2011
    } else {
        CAVES_OFF
    }
}

/// The ≤ 64 indices `fm_detectLegacyCaves` samples out of `n` saved columns (sorted by `ord`, i.e.
/// by file offset): every `n / 64`-th from 0 when `n > 64`, else all of them. A column whose read
/// fails still uses up its sample (Emod's loop `continue`s past it).
pub fn legacy_cave_sample(n: usize) -> impl Iterator<Item = usize> {
    let step = if n > 64 { n / 64 } else { 1 };
    (0..n).step_by(step).take(64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wild() -> ClassicGen {
        ClassicGen {
            seed: -123_456_789,
            scale4: 16,
            hilliness: 4,
            caves: CAVES_DEEP,
            trees: 3,
            flowers: 0,
            clouds: 1,
            size: 1,
            profile: PROFILE_NEW,
            flags: 1,
        }
    }

    fn reserved_with(m: &[u8; MIRROR_LEN]) -> [u8; RESERVED_LEN] {
        let mut r = [0u8; RESERVED_LEN];
        r[..MIRROR_LEN].copy_from_slice(m);
        r
    }

    #[test]
    fn generator_record_round_trip() {
        for g in [ClassicGen::legacy(295_449), ClassicGen::default_new(80_866), wild()] {
            let r = encode_record(&g);
            assert_eq!(&r[..4], &[1, 0, 1, 0]);
            assert!(r[17..].iter().all(|&b| b == 0));
            assert_eq!(decode_record(&r), Some(g));
            let m = encode_mirror(&g);
            assert_eq!(&m[..4], b"EMG1");
            assert_eq!(&m[4..32], &r[..]);
            assert_eq!(decode_mirror(&m), Some(g));
        }
        // Emod's byte layout, spelled out once.
        let r = encode_record(&wild());
        assert_eq!(&r[4..8], &(-123_456_789i32).to_le_bytes());
        assert_eq!(&r[8..17], &[16, 4, 2, 3, 0, 1, 1, 0, 1]);
    }

    #[test]
    fn generator_record_refuses_unknown() {
        let good = encode_record(&ClassicGen::default_new(7));
        let with = |i: usize, v: u8| {
            let mut r = good;
            r[i] = v;
            r
        };
        assert_eq!(decode_record(&with(0, 2)), None, "generator 2");
        assert_eq!(decode_record(&with(2, 2)), None, "revision 2");
        assert_eq!(decode_record(&with(1, 1)), None, "generator high byte");
        for i in 17..GENERATOR_LEN {
            assert_eq!(decode_record(&with(i, 1)), None, "non-zero byte {i}");
        }
        assert_eq!(decode_record(&with(8, 5)), None, "scale4 5");
        assert_eq!(decode_record(&with(9, 5)), None, "hilliness 5");
        assert_eq!(decode_record(&with(10, 3)), None, "caves 3");
        assert_eq!(decode_record(&with(11, 4)), None, "trees 4");
        assert_eq!(decode_record(&with(12, 2)), None, "flowers 2");
        assert_eq!(decode_record(&with(13, 2)), None, "clouds 2");
        assert_eq!(decode_record(&with(14, 2)), None, "size 2");
        assert_eq!(decode_record(&with(15, 2)), None, "profile 2");
        assert_eq!(decode_record(&with(16, 2)), None, "flags 2");
        assert_eq!(decode_record(&good[..27]), None, "length 27");
        let mut long = good.to_vec();
        long.push(0);
        assert_eq!(decode_record(&long), None, "length 29");
        assert_eq!(decode_record(&[]), None, "empty");
        for s in [4u8, 6, 8, 12, 16] {
            assert!(decode_record(&with(8, s)).is_some(), "scale4 {s} is valid");
        }
    }

    #[test]
    fn generator_mirror_refuses_bad_crc_and_garbage() {
        let m = encode_mirror(&ClassicGen::legacy(42));
        assert!(decode_mirror(&m).is_some());
        for i in 0..MIRROR_LEN {
            let mut b = m;
            b[i] ^= 1;
            assert_eq!(decode_mirror(&b), None, "a flipped bit at {i} must be refused");
        }
        assert_eq!(decode_mirror(&[0u8; RESERVED_LEN]), None, "all zero");
        assert_eq!(decode_mirror(&[0xA5u8; RESERVED_LEN]), None, "garbage");
        assert_eq!(decode_mirror(&m[..35]), None, "short");
        // A valid CRC over a record this build refuses is still refused.
        let mut r = encode_record(&ClassicGen::legacy(42));
        r[2] = 2;
        assert_eq!(decode_mirror(&generator_mirror(&r)), None, "revision 2 behind a good CRC");
    }

    #[test]
    fn resolve_order() {
        let seed = 295_449;
        let rec_g = ClassicGen { trees: 3, ..ClassicGen::default_new(seed) };
        let mir_g = ClassicGen { trees: 1, ..ClassicGen::default_new(seed) };
        let rec = encode_record(&rec_g);
        let mir = reserved_with(&encode_mirror(&mir_g));
        let none = [0u8; RESERVED_LEN];
        let no_detect = || -> Option<u8> { panic!("legacy detection must not run") };

        // record > mirror > legacy > none
        assert_eq!(resolve(seed, Some(&rec), &mir, no_detect), Generator::Classic { g: rec_g, source: Source::Record });
        assert_eq!(resolve(seed, None, &mir, no_detect), Generator::Classic { g: mir_g, source: Source::Mirror });
        let legacy = ClassicGen { caves: CAVES_2011, flags: 1, ..ClassicGen::legacy(seed) };
        assert_eq!(resolve(seed, None, &none, || Some(CAVES_2011)), Generator::Classic { g: legacy, source: Source::Legacy });
        assert_eq!(
            resolve(seed, None, &none, || None),
            Generator::Classic { g: ClassicGen::legacy(seed), source: Source::Legacy },
            "no saved columns: caves off, flags 0"
        );

        // Seed 0 / 333333 → None even with a mirror or a record.
        for s in [0, DEFAULT_LEVEL_SEED] {
            let m = reserved_with(&encode_mirror(&ClassicGen::legacy(s)));
            assert_eq!(resolve(s, None, &m, no_detect), Generator::None);
            assert_eq!(resolve(s, Some(&encode_record(&ClassicGen::legacy(s))), &m, no_detect), Generator::None);
        }

        // A record whose seed isn't level_seed → Void.
        assert_eq!(resolve(seed + 1, Some(&rec), &none, no_detect), Generator::Void { raw: rec.to_vec() });
        // An undecodable record with a valid mirror → Void, never the mirror.
        let mut bad = rec;
        bad[2] = 2;
        assert_eq!(resolve(seed, Some(&bad), &mir, no_detect), Generator::Void { raw: bad.to_vec() });
        // A record that is present but doesn't read (empty) → Void too.
        assert_eq!(resolve(seed, Some(&[]), &mir, no_detect), Generator::Void { raw: Vec::new() });
        // A mirror whose seed isn't level_seed is ignored: the legacy rule runs (Emod's code).
        assert_eq!(
            resolve(seed + 1, None, &mir, || Some(CAVES_OFF)),
            Generator::Classic { g: ClassicGen { flags: 1, ..ClassicGen::legacy(seed + 1) }, source: Source::Legacy }
        );
        // A damaged mirror is absent.
        let mut dm = mir;
        dm[20] ^= 1;
        assert!(matches!(resolve(seed, None, &dm, || None), Generator::Classic { source: Source::Legacy, .. }));
    }

    #[test]
    fn legacy_cave_sampling_and_verdict() {
        assert_eq!(legacy_cave_sample(3).collect::<Vec<_>>(), vec![0, 1, 2]);
        assert_eq!(legacy_cave_sample(64).count(), 64);
        let s: Vec<_> = legacy_cave_sample(159).collect();
        assert_eq!((s.len(), s[1], *s.last().unwrap()), (64, 2, 126));
        let s: Vec<_> = legacy_cave_sample(65).collect();
        assert_eq!((s.len(), s[63]), (64, 63));
        assert_eq!(legacy_caves_verdict(1999, 1999), CAVES_OFF);
        assert_eq!(legacy_caves_verdict(2000, 1000), CAVES_2011);
        assert_eq!(legacy_caves_verdict(2000, 999), CAVES_OFF);
    }
}
