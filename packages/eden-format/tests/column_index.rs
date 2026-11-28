//! 37.N2a (`emod-native-plan` §3.7 / §5): `ColumnIndex` + `decode_sparse`, the pure `&self`
//! column decode the lazy `.emod` arena is built on. The reference is `Store::read_column`: the
//! two must agree on every fixture, including the fallback and air-damaged columns.

mod common;

use std::sync::Arc;

use common::*;
use eden_format::emod::{Codecs, ColumnIndex, ReadStatus, RecordType, Store, BAND};

const ALL_RECORDS: [RecordType; 12] = [
    RecordType::WorldHeader,
    RecordType::Creatures,
    RecordType::SignTrailer,
    RecordType::Provenance,
    RecordType::Summary,
    RecordType::Commit,
    RecordType::Index,
    RecordType::Generator,
    RecordType::SkyClock,
    RecordType::Weather,
    RecordType::ModData,
    RecordType::Lighting,
];

/// `decode_sparse` into a zeroed full column: `(status, mask, column)`.
fn sparse(idx: &ColumnIndex, file: &[u8], x: i32, z: i32, codecs: &mut Codecs) -> (ReadStatus, u16, Vec<u8>) {
    let mut col = vec![0u8; idx.column_len()];
    let (st, mask) = idx.decode_sparse(file, x, z, codecs, |b, band| {
        assert_eq!(band.len(), BAND);
        col[b * BAND..(b + 1) * BAND].copy_from_slice(band);
    });
    (st, mask, col)
}

/// Asserts the index agrees with `Store::read_column` / `read_record` on `path`, key by key.
/// Returns how many columns fell back or loaded as air, so callers can check their setup.
fn assert_same_as_store(path: &std::path::Path) -> (usize, usize) {
    let file = std::fs::read(path).unwrap();
    let mut s = Store::open(path).unwrap();
    let idx = s.column_index();
    assert_eq!(idx.bands(), s.bands());
    assert_eq!(idx.column_len(), s.column_len());
    assert_eq!(idx.column_count(), s.column_count());
    assert_eq!(idx.columns().collect::<Vec<_>>(), s.columns(), "same columns, same order, same masks");
    let mut codecs = Codecs::new();
    let (mut fell_back, mut air) = (0, 0);
    let mut want = vec![0xEEu8; s.column_len()];
    for c in s.columns() {
        let r = s.read_column(c.x, c.z, &mut want).unwrap();
        let (st, mask, got) = sparse(&idx, &file, c.x, c.z, &mut codecs);
        assert_eq!((st, mask), r, "{}: status/mask of ({},{})", path.display(), c.x, c.z);
        assert_eq!(got, want, "{}: bytes of ({},{})", path.display(), c.x, c.z);
        assert_eq!(idx.get(c.x, c.z), Some(c));
        assert_eq!(idx.versions(c.x, c.z)[0].mask, c.mask);
        match st {
            ReadStatus::Fallback => fell_back += 1,
            ReadStatus::AirDamaged => air += 1,
            _ => {}
        }
    }
    // an unknown key
    let (st, mask, got) = sparse(&idx, &file, 123_456, -654_321, &mut codecs);
    assert_eq!((st, mask), (ReadStatus::Absent, 0));
    assert!(got.iter().all(|&b| b == 0));
    assert!(idx.get(123_456, -654_321).is_none() && idx.versions(123_456, -654_321).is_empty());
    // the singletons (the arena's eager regions)
    for t in ALL_RECORDS {
        assert_eq!(idx.has_record(t), s.has_record(t), "has_record {t:?}");
        let r = s.read_record(t).unwrap();
        assert_eq!(idx.read_record(&file, t, &mut codecs), r, "{}: record {t:?}", path.display());
    }
    assert_eq!(idx.read_record(&file, RecordType::Column, &mut codecs), (ReadStatus::Absent, Vec::new()));
    (fell_back, air)
}

/// The store.rs fallback setup: the newest version of `keys[0]` and the only version of
/// `keys[1]` have broken zstd frames (resealed, so both still frame and commit).
fn write_damaged(path: &std::path::Path) -> Vec<(i32, i32)> {
    let full = fixture("f256-trailer.2batch.emod");
    let c1 = walk(&full).into_iter().find(|r| r.rtype == 7).unwrap();
    std::fs::write(path, &full[..c1.off + 56]).unwrap();
    let keys;
    {
        let mut s = Store::open_rw(path).unwrap();
        keys = s.column_keys();
        let mut v = vec![0u8; 16 * BAND];
        s.read_column(keys[0].0, keys[0].1, &mut v).unwrap();
        v[77] ^= 0x40;
        s.begin_batch();
        s.put_column(keys[0].0, keys[0].1, &v).unwrap();
        s.commit().unwrap();
    }
    let mut f = std::fs::read(path).unwrap();
    for r in walk(&f) {
        if r.rtype != 1 || r.plen < 16 {
            continue;
        }
        let k = (rd32(&f[r.off + 8..]) as i32, rd32(&f[r.off + 12..]) as i32);
        if (r.seq == 2 && k == keys[0]) || (r.seq == 1 && k == keys[1]) {
            f[r.poff + r.plen / 2] ^= 0xff;
            reseal(&mut f, r);
        }
    }
    std::fs::write(path, &f).unwrap();
    keys
}

#[test]
fn column_index_decodes_like_read_column() {
    let tmp = TempDir::new("colindex-fixtures");
    // every committed .emod fixture: zlib (f64), raw (none) and two-batch (a rewritten column, so
    // a 2-deep chain) at 256z, and the reserved-types file
    for name in ["f64-basic.zlib.emod", "f256-trailer.none.emod.gz", "f256-trailer.2batch.emod", "f64-reserved.emod"] {
        let p = tmp.path(name.trim_end_matches(".gz"));
        std::fs::write(&p, fixture(name)).unwrap();
        let (fell_back, air) = assert_same_as_store(&p);
        assert_eq!((fell_back, air), (0, 0), "{name} is clean");
    }
    // the rewritten column really has two versions in the index
    let p = tmp.path("f256-trailer.2batch.emod");
    let idx = Store::open(&p).unwrap().column_index();
    assert!(idx.columns().any(|c| idx.versions(c.x, c.z).len() == 2), "the two-batch file has a column with a 2-deep chain");

    // a fallback column and an air-damaged one
    let dp = tmp.path("damaged.emod");
    let keys = write_damaged(&dp);
    let (fell_back, air) = assert_same_as_store(&dp);
    assert_eq!((fell_back, air), (1, 1), "keys[0] falls back one version, keys[1] loads as air");
    // and the fallback is the older version (not just "some bytes")
    let idx = Store::open(&dp).unwrap().column_index();
    assert_eq!(idx.versions(keys[0].0, keys[0].1).len(), 2);
    let mut got_any = false;
    let air_status = idx.decode_sparse(&std::fs::read(&dp).unwrap(), keys[1].0, keys[1].1, &mut Codecs::new(), |_, _| got_any = true);
    assert_eq!(air_status, (ReadStatus::AirDamaged, 0));
    assert!(!got_any, "an air-damaged column puts no band at all");
}

/// A 256z world with gappy masks, a paint-only band, a full column and an empty one.
fn gappy_world(path: &std::path::Path) -> Vec<(i32, i32, u16)> {
    let mut r = Rng(0x5eed);
    let mut s = Store::create(path, 16, 1).unwrap();
    s.begin_batch();
    s.put_record(RecordType::WorldHeader, &eden_header(5, "gappy")).unwrap();
    s.put_record(RecordType::Creatures, &vec![0u8; 200 * 60]).unwrap();
    let mut cols = Vec::new();
    // bands 0, 3 and 15
    let mut a = vec![0u8; 16 * BAND];
    for b in [0usize, 3, 15] {
        a[b * BAND + 5] = 1 + r.below(50) as u8;
    }
    cols.push((1, 1, a));
    // a paint-only band (type plane all zero, paint plane non-zero) between two terrain bands
    let mut p = vec![0u8; 16 * BAND];
    p[BAND + 17] = 2;
    p[7 * BAND + BAND / 2 + 9] = 30; // paint plane only
    p[9 * BAND + 3] = 4;
    cols.push((2, 1, p));
    cols.push((3, 1, make_column(&mut r, 16, 16)));
    cols.push((4, 1, vec![0u8; 16 * BAND]));
    let mut out = Vec::new();
    for (x, z, c) in &cols {
        s.put_column(*x, *z, c).unwrap();
    }
    s.commit().unwrap();
    for (x, z, _) in &cols {
        out.push((*x, *z, s.column_mask(*x, *z)));
    }
    out
}

#[test]
fn decode_sparse_never_writes_cleared_bands() {
    let tmp = TempDir::new("colindex-sparse");
    let p = tmp.path("gappy.emod");
    let masks = gappy_world(&p);
    assert_eq!(masks[0].2, 1 | 1 << 3 | 1 << 15);
    assert_eq!(masks[1].2, 1 << 1 | 1 << 7 | 1 << 9, "the paint-only band is stored");
    assert_eq!(masks[3].2, 0, "an all-zero column stores no band");
    assert_same_as_store(&p);

    let file = std::fs::read(&p).unwrap();
    let idx = Store::open(&p).unwrap().column_index();
    let mut s = Store::open(&p).unwrap();
    let mut codecs = Codecs::new();
    const SENTINEL: u8 = 0xA5;
    for (x, z, mask) in masks {
        let mut out = vec![SENTINEL; idx.column_len()];
        let mut puts = Vec::new();
        let (st, got_mask) = idx.decode_sparse(&file, x, z, &mut codecs, |b, band| {
            puts.push(b);
            out[b * BAND..(b + 1) * BAND].copy_from_slice(band);
        });
        assert_eq!((st, got_mask), (ReadStatus::Ok, mask));
        let want_puts: Vec<usize> = (0..16).filter(|b| mask >> b & 1 != 0).collect();
        assert_eq!(puts, want_puts, "({x},{z}): exactly the set bands, ascending, each once");
        let mut want = vec![0u8; idx.column_len()];
        s.read_column(x, z, &mut want).unwrap();
        for b in 0..16 {
            let seg = &out[b * BAND..(b + 1) * BAND];
            if mask >> b & 1 != 0 {
                assert_eq!(seg, &want[b * BAND..(b + 1) * BAND], "({x},{z}) band {b} decoded");
            } else {
                assert!(seg.iter().all(|&v| v == SENTINEL), "({x},{z}) cleared band {b} was written");
            }
        }
    }
}

#[test]
fn decode_sparse_is_sync() {
    let tmp = TempDir::new("colindex-sync");
    let p = tmp.path("sync.emod");
    std::fs::write(&p, fixture("f256-trailer.2batch.emod")).unwrap();
    let mut store = Store::open(&p).unwrap();
    let keys = store.column_keys();
    let mut want = Vec::new();
    for &(x, z) in &keys {
        let mut col = vec![0u8; store.column_len()];
        let r = store.read_column(x, z, &mut col).unwrap();
        want.push((r, col));
    }
    let idx = Arc::new(store.column_index());
    let file = Arc::new(std::fs::read(&p).unwrap());
    let want = Arc::new(want);
    let keys = Arc::new(keys);
    // 8 threads; each decodes every column (same columns concurrently) starting at a different
    // offset (different columns at the same moment), twice over, with its own Codecs
    std::thread::scope(|sc| {
        for t in 0..8 {
            let (idx, file, want, keys) = (idx.clone(), file.clone(), want.clone(), keys.clone());
            sc.spawn(move || {
                let mut codecs = Codecs::new();
                for round in 0..2 * keys.len() {
                    let i = (round + t * 3) % keys.len();
                    let (x, z) = keys[i];
                    let (st, mask, col) = sparse(&idx, &file, x, z, &mut codecs);
                    assert_eq!((st, mask), want[i].0, "thread {t}: status of ({x},{z})");
                    assert!(col == want[i].1, "thread {t}: bytes of ({x},{z})");
                }
            });
        }
    });
}

#[test]
fn a_truncated_snapshot_reads_as_damage_never_a_panic() {
    // The index trusts nothing about the slice it is paired with: cut the file in the middle of
    // the records and every column whose payload no longer fits must be AirDamaged (no older
    // version to fall back to), the rest unchanged.
    let tmp = TempDir::new("colindex-trunc");
    let p = tmp.path("t.emod");
    std::fs::write(&p, fixture("f256-trailer.2batch.emod")).unwrap();
    let full = std::fs::read(&p).unwrap();
    let idx = Store::open(&p).unwrap().column_index();
    let mut codecs = Codecs::new();
    let cut = &full[..full.len() / 2];
    let mut cut_air = 0;
    for c in idx.columns() {
        let (st, _, col) = sparse(&idx, cut, c.x, c.z, &mut codecs);
        let (full_st, _, full_col) = sparse(&idx, &full, c.x, c.z, &mut codecs);
        assert_eq!(full_st, ReadStatus::Ok);
        match st {
            ReadStatus::Ok => assert_eq!(col, full_col),
            ReadStatus::Fallback => {}
            ReadStatus::AirDamaged => {
                cut_air += 1;
                assert!(col.iter().all(|&b| b == 0));
            }
            ReadStatus::Absent => panic!("a live key can't be absent"),
        }
    }
    assert!(cut_air > 0, "the cut must actually have removed a column's payload");
}

/// 37.N2c: `own_eager` (the arena's header + tail, built from the index and the file's bytes)
/// equals what `export_own` writes outside the column slots, on every committed `.emod` fixture
/// (zlib, raw, two-batch, trailer, reserved records; with and without PROVENANCE / GENERATOR).
#[test]
fn own_eager_equals_the_export_outside_the_slots() {
    use eden_format::emod::{export_own, own_eager, ExportOptions, EDEN_HEADER_LEN};
    let tmp = TempDir::new("own-eager");
    for name in ["f64-basic.zlib.emod", "f256-trailer.none.emod.gz", "f256-trailer.2batch.emod", "f64-reserved.emod", "f64-records.emod"] {
        let p = tmp.path(name.trim_end_matches(".gz"));
        std::fs::write(&p, fixture(name)).unwrap();
        let file = std::fs::read(&p).unwrap();
        let mut s = Store::open(&p).unwrap();
        let idx = s.column_index();
        let out = tmp.path("export.eden");
        let exp = export_own(&mut s, &out, ExportOptions::default()).unwrap();
        let eden = std::fs::read(&out).unwrap();
        let e = own_eager(&idx, &file, &mut Codecs::new()).unwrap();
        let stride = idx.column_len();
        let tail_start = EDEN_HEADER_LEN + exp.slots.len() * stride;
        assert_eq!(e.header[..], eden[..EDEN_HEADER_LEN], "{name}: header (directory offset + generator mirror)");
        assert_eq!(e.tail, eden[tail_start..], "{name}: creatures + directory + trailer");
        assert_eq!(e.slots, exp.slots, "{name}: slot order");
        assert_eq!(e.preflight, exp.preflight, "{name}: preflight");
        assert_eq!((e.prov_dir_order, e.prov_flags, e.generator), (exp.prov_dir_order, exp.prov_flags, exp.generator), "{name}");
        assert!(e.notes.is_empty(), "{name}: a clean file notes nothing, got {:?}", e.notes);
        std::fs::remove_file(&out).unwrap();
    }
}

/// 37.N4a (save plan §3.1 step 3): `encoded_column` hands back each column's newest **stored**
/// record (mask, codec, payload), byte for byte, with no decode; copied into another store through
/// `put_encoded_column`, the copy reads back as the same column. A flipped payload byte (CRC), a
/// record past the end of the slice, and an unknown key are errors, never a wrong record.
#[test]
fn encoded_column_copies_the_newest_record_verbatim() {
    let tmp = TempDir::new("colindex-encoded");
    for name in ["f64-basic.zlib.emod", "f256-trailer.none.emod.gz", "f256-trailer.2batch.emod"] {
        let src = tmp.path(name.trim_end_matches(".gz"));
        std::fs::write(&src, fixture(name)).unwrap();
        let file = std::fs::read(&src).unwrap();
        let mut s = Store::open(&src).unwrap();
        let idx = s.column_index();
        let dst = tmp.path(&format!("copy-{}", name.trim_end_matches(".gz")));
        let mut d = Store::create(&dst, s.bands(), 1).unwrap();
        d.begin_batch();
        d.put_record(RecordType::WorldHeader, &s.read_record(RecordType::WorldHeader).unwrap().1).unwrap();
        d.put_record(RecordType::Creatures, &s.read_record(RecordType::Creatures).unwrap().1).unwrap();
        for c in idx.columns() {
            let e = idx.encoded_column(&file, c.x, c.z).unwrap_or_else(|e| panic!("{name}: {e}"));
            let v = idx.versions(c.x, c.z)[0];
            let at = (v.off + 32) as usize;
            assert_eq!((e.mask, e.codec as u8), (v.mask, v.codec), "{name}: ({},{})", c.x, c.z);
            assert_eq!(&e.payload[..], &file[at..at + v.plen as usize], "{name}: the stored payload, verbatim");
            d.put_encoded_column(c.x, c.z, &e).unwrap();
        }
        d.commit().unwrap();
        drop(d);
        let mut d = Store::open(&dst).unwrap();
        let (mut a, mut b) = (vec![0u8; s.column_len()], vec![0u8; s.column_len()]);
        for c in s.columns() {
            assert_eq!(s.read_column(c.x, c.z, &mut a).unwrap().0, ReadStatus::Ok);
            assert_eq!(d.read_column(c.x, c.z, &mut b).unwrap().0, ReadStatus::Ok);
            assert_eq!(a, b, "{name}: ({},{}) reads back the same", c.x, c.z);
        }
        // Damage after the scan: a payload byte flipped (no reseal) is a CRC error.
        let c = idx.columns().find(|c| idx.versions(c.x, c.z)[0].plen > 0).unwrap();
        let v = idx.versions(c.x, c.z)[0];
        let mut bad = file.clone();
        bad[(v.off + 32) as usize + v.plen as usize / 2] ^= 0x40;
        let e = idx.encoded_column(&bad, c.x, c.z).unwrap_err();
        assert!(e.contains("CRC mismatch") && e.contains(&format!("({},{})", c.x, c.z)), "{e}");
        assert!(idx.encoded_column(&file[..(v.off + 40) as usize], c.x, c.z).unwrap_err().contains("past the end"));
        assert!(idx.encoded_column(&file, -5, -5).is_err(), "unknown key");
    }
}
