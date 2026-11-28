//! Stage 37.11 (was 28.5): committed `.emod` fixtures for the record types the older pack lacks, so
//! 37.6–37.8 are tested in CI without `~/emod`.
//!
//! * `f64-records.emod` is written by **this crate** (`regen_records_fixture`, `--ignored`), not by
//!   `emod.py`: two batches, `SKY_CLOCK` / `WEATHER` / `LIGHTING` / `MOD_DATA` all present, the first
//!   `SKY_CLOCK` superseded by the second batch. Regenerate it only when the writer's output changes
//!   on purpose, then paste the printed `read` line into `expected.txt`.
//! * `f256-palette.2batch.emod` is copied verbatim from Emod's pack (flags bit 0 = block palette).
//!   VuencEdit can't edit that world, so the gate is the refusal.

mod common;

use common::*;
use eden_format::emod::{Error, ReadStatus, RecordType, Store};

const SKY_1: [u8; 16] = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
const SKY_2: [u8; 16] = [2, 0, 0, 0, 0, 0, 0, 0, 9, 8, 7, 6, 5, 4, 3, 2];
const LIGHTING: [u8; 8] = [1, 0, 1, 1, 1, 0, 0, 0];

fn weather() -> Vec<u8> {
    (0..32u8).map(|i| i ^ 0x5a).collect()
}

fn mod_data_rec() -> Vec<u8> {
    mod_data(&[("lamps", &[3, 1, 4, 1, 5, 9, 2, 6].repeat(40)), ("wires", b"state")])
}

/// Writes the fixture to `path`; the same bytes every run (`created_unix` 0, fixed RNG).
fn write_records_world(path: &std::path::Path) {
    let mut s = Store::create(path, 4, 0).unwrap();
    s.begin_batch();
    s.put_record(RecordType::WorldHeader, &eden_header(4, "f64-records")).unwrap();
    s.put_record(RecordType::Creatures, &vec![0u8; 200 * 60]).unwrap();
    let mut rng = Rng(0x37_11);
    for (x, z) in [(4100, 3950), (4101, 3950), (4100, 3951)] {
        s.put_column(x, z, &make_column(&mut rng, 4, 2)).unwrap();
    }
    s.put_record(RecordType::SkyClock, &SKY_1).unwrap();
    s.put_record(RecordType::Weather, &weather()).unwrap();
    s.commit().unwrap();
    s.begin_batch();
    s.put_record(RecordType::SkyClock, &SKY_2).unwrap();
    s.put_record(RecordType::Lighting, &LIGHTING).unwrap();
    s.put_record(RecordType::ModData, &mod_data_rec()).unwrap();
    s.commit().unwrap();
}

/// `cargo test -p eden-format --test records_fixture -- --ignored --nocapture`
#[test]
#[ignore = "regenerates tests/fixtures/f64-records.emod"]
fn regen_records_fixture() {
    let dest = fixtures_dir().join("f64-records.emod");
    let _ = std::fs::remove_file(&dest);
    write_records_world(&dest);
    let bytes = std::fs::read(&dest).unwrap();
    let (_, _, digest) = digest_of(&dest);
    println!("read f64-records.emod {} {digest}", sha256_hex(&bytes));
}

fn open_copy(tag: &str, name: &str) -> (TempDir, Store) {
    let tmp = TempDir::new(tag);
    let p = tmp.path(name);
    std::fs::write(&p, fixture(name)).unwrap();
    let s = Store::open_rw(&p).unwrap();
    (tmp, s)
}

#[test]
fn the_fixture_has_every_record_type_and_pins_their_bytes() {
    let (_tmp, mut s) = open_copy("rec-read", "f64-records.emod");
    assert!(!s.damaged() && !s.torn());
    assert_eq!((s.bands(), s.last_seq(), s.column_count()), (4, 2, 3));
    for t in [RecordType::SkyClock, RecordType::Weather, RecordType::ModData, RecordType::Lighting] {
        assert!(s.has_record(t), "{t:?}");
    }
    assert_eq!(s.read_record(RecordType::SkyClock).unwrap(), (ReadStatus::Ok, SKY_2.to_vec()), "newest SKY_CLOCK wins");
    assert_eq!(s.read_record(RecordType::Weather).unwrap(), (ReadStatus::Ok, weather()));
    assert_eq!(s.read_record(RecordType::Lighting).unwrap(), (ReadStatus::Ok, LIGHTING.to_vec()));
    let (st, md) = s.read_record(RecordType::ModData).unwrap();
    assert_eq!((st, md.as_slice()), (ReadStatus::Ok, mod_data_rec().as_slice()));
    let packs = eden_format::emod::parse_mod_data(&md).unwrap();
    assert_eq!(packs.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(), ["lamps", "wires"]);
    assert!(s.verify().unwrap().is_empty(), "all four are known types: verify is clean");
}

#[test]
fn compacting_keeps_all_four_in_order_and_drops_the_old_sky_clock() {
    let (tmp, mut s) = open_copy("rec-compact", "f64-records.emod");
    let digest = s.state_digest().unwrap();
    let skies = |f: &[u8]| walk(f).iter().filter(|r| r.rtype == 11).count();
    assert_eq!(skies(&std::fs::read(tmp.path("f64-records.emod")).unwrap()), 2, "the source supersedes SKY_CLOCK once");
    s.compact().unwrap();
    assert_eq!(s.state_digest().unwrap(), digest);
    assert_eq!((s.last_seq(), s.dead_bytes()), (1, 0));
    drop(s);
    let out = std::fs::read(tmp.path("f64-records.emod")).unwrap();
    assert_eq!(skies(&out), 1);
    let types: Vec<u8> = walk(&out).iter().map(|r| r.rtype).collect();
    // WORLD_HEADER, CREATURES, SKY_CLOCK, WEATHER, MOD_DATA, LIGHTING (type order: 2 3 11 12 13 14), then columns
    let rec = |t: u8| types.iter().position(|&x| x == t).unwrap();
    assert!(rec(2) < rec(3) && rec(3) < rec(11) && rec(11) < rec(12) && rec(12) < rec(13) && rec(13) < rec(14), "{types:?}");
    assert!(rec(14) < rec(1), "records precede the columns");
    let mut s = Store::open_rw(tmp.path("f64-records.emod")).unwrap();
    assert_eq!(s.read_record(RecordType::SkyClock).unwrap().1, SKY_2);
    s.compact().unwrap();
    drop(s);
    assert!(std::fs::read(tmp.path("f64-records.emod")).unwrap() == out, "idempotent");
}

#[test]
fn a_flagged_header_is_refused_with_the_open_in_eden_ce_message() {
    for e in expected().into_iter().filter(|e| e.kind == "refuse") {
        let bytes = fixture(&e.file);
        assert_eq!(sha256_hex(&bytes), e.sha256, "{}: pack file intact", e.file);
        assert_eq!(u32::from_le_bytes(bytes[12..16].try_into().unwrap()) & 1, 1, "{}: flags bit 0 set", e.file);
        let tmp = TempDir::new("refuse");
        let p = tmp.path(&e.file);
        std::fs::write(&p, &bytes).unwrap();
        match Store::open(&p) {
            Err(Error::Refused(m)) => {
                assert!(m.contains("custom (mod) blocks") && m.contains("Open it in Eden CE instead"), "{}: {m}", e.file);
            }
            other => panic!("{}: expected a refusal, got {:?}", e.file, other.map(|_| ())),
        }
        assert_eq!(std::fs::read(&p).unwrap(), bytes, "{}: refusal leaves the file alone", e.file);
    }
}
