//! Stage 37.7: read hardening. QA.13 (the resync budget keeps an open linear) and QA.4 (per-type
//! decoded-length ceilings, checked before any buffer is sized).

mod common;

use common::*;
use eden_format::emod::{decoded_max, resync_budget, ReadStatus, RecordType, Store, RECORD_HEADER_LEN, TAG};
use std::time::Instant;

#[test]
fn a_mebibyte_of_tags_opens_in_linear_time_and_reports_damage() {
    let tmp = TempDir::new("resync");
    let mut blob = fixture("f256-trailer.2batch.emod");
    assert_eq!(blob.len() % 8, 0);
    let base = blob.len();
    // 1 MiB where every 8-aligned offset is a tag whose payload_len claims "the rest of the file"
    blob.resize(base + (1 << 20), 0);
    let size = blob.len();
    for p in (base..size - 32).step_by(8) {
        blob[p..p + 4].copy_from_slice(&TAG);
        let plen = ((size - p - RECORD_HEADER_LEN as usize) & !7) as u32;
        blob[p + 20..p + 24].copy_from_slice(&plen.to_le_bytes());
    }
    let path = tmp.path("tags.emod");
    std::fs::write(&path, &blob).unwrap();
    let t = Instant::now();
    let s = Store::open(&path).unwrap();
    let took = t.elapsed();
    assert!(took.as_secs() < 5, "open took {took:?}: resync is not budgeted");
    assert!(s.damaged(), "a spent resync budget is damage");
    assert!(s.damage().iter().any(|d| d.contains("resync budget spent")), "{:?}", s.damage());
}

#[test]
fn the_budget_is_four_times_the_file_plus_64_mib() {
    assert_eq!(resync_budget(0), 64 << 20);
    assert_eq!(resync_budget(1000), 4000 + (64 << 20));
}

#[test]
fn the_ceiling_table_matches_the_spec() {
    assert_eq!(decoded_max(RecordType::Column as u8), 131_072);
    assert_eq!(decoded_max(RecordType::WorldHeader as u8), 192);
    assert_eq!(decoded_max(RecordType::Creatures as u8), 24_000);
    assert_eq!(decoded_max(RecordType::SignTrailer as u8), 1 << 20);
    assert_eq!(decoded_max(RecordType::Summary as u8), 16);
    assert_eq!(decoded_max(RecordType::Commit as u8), 24);
    assert_eq!(decoded_max(RecordType::Generator as u8), 28);
    assert_eq!(decoded_max(10), 8_712);
    assert_eq!(decoded_max(RecordType::SkyClock as u8), 16);
    assert_eq!(decoded_max(RecordType::Weather as u8), 32);
    assert_eq!(decoded_max(RecordType::ModData as u8), 1 << 20);
    assert_eq!(decoded_max(RecordType::Lighting as u8), 8);
    for t in [RecordType::Provenance as u8, RecordType::Index as u8, 15, 255] {
        assert_eq!(decoded_max(t), 16 << 20);
    }
}

#[test]
fn an_over_ceiling_record_is_damage_not_an_allocation() {
    let tmp = TempDir::new("ceiling");
    let mut blob = fixture("f256-trailer.2batch.emod");
    let r = *walk(&blob).iter().rfind(|r| r.rtype == RecordType::Creatures as u8).unwrap();
    // declare 24,001 decoded bytes (one over); `reseal` keeps the CRCs valid so only the ceiling can refuse it
    blob[r.off + 16..r.off + 20].copy_from_slice(&24_001u32.to_le_bytes());
    reseal(&mut blob, r);
    let path = tmp.path("over.emod");
    std::fs::write(&path, &blob).unwrap();
    let mut s = Store::open(&path).unwrap();
    let (status, _) = s.read_record(RecordType::Creatures).unwrap();
    assert!(matches!(status, ReadStatus::Fallback | ReadStatus::AirDamaged), "{status:?}");
    assert!(s.damaged());
}
