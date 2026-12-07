//! 37.N2b: the lazy column arena (`world_arena.rs`; plan `emod-native-plan-2026-11-18.md` §3.2,
//! §3.4, §5). Each arena here is built over a real `.emod` and compared with the world staging
//! would have produced: `export_own` of the same store, parsed as a mapped `.eden`.
//!
//! `Prepared::pair` takes the arena's eager regions from that export and swaps the arena in as the
//! parsed world's bytes; the layout equality of the real native open is `arena_layout_matches_export`
//! (37.N2c, below).

use super::*;
use crate::world_arena::{ArenaLayout, ArenaSource, ColumnArena, HEADER_LEN};
use eden_format::emod::{export_own, ExportOptions, RecordType, Store, BAND, RECORD_HEADER_LEN};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../packages/eden-format/tests/fixtures").join(name)
}

/// Removes its directory on drop.
pub(super) struct Tmp(PathBuf);
impl Tmp {
    pub(super) fn new(tag: &str) -> Tmp {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir()
            .join(format!("vuencedit-arena-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }
    pub(super) fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Everything needed to build arenas over one `.emod`, repeatedly.
pub(super) struct Prepared {
    /// The `.emod`'s bytes (the arena's source; tests may corrupt it).
    file: Vec<u8>,
    index: eden_format::emod::ColumnIndex,
    /// The own-format export (what staging maps).
    eden: Vec<u8>,
    slots: Vec<(i32, i32)>,
    stride: usize,
}

pub(super) fn prepare(emod: &Path) -> Prepared {
    let tmp = Tmp::new("export");
    let mut store = Store::open(emod).expect("open .emod");
    let index = store.column_index();
    let out = tmp.path("export.eden");
    let exp = export_own(&mut store, &out, ExportOptions::default()).expect("export_own");
    Prepared {
        file: std::fs::read(emod).unwrap(),
        index,
        eden: std::fs::read(&out).unwrap(),
        slots: exp.slots.iter().map(|&(x, z, _)| (x, z)).collect(),
        stride: store.column_len(),
    }
}

impl Prepared {
    fn arena(&self) -> ColumnArena {
        let tail_start = HEADER_LEN + self.slots.len() * self.stride;
        let layout = ArenaLayout {
            header: self.eden[..HEADER_LEN].try_into().unwrap(),
            slots: self.slots.clone(),
            tail: self.eden[tail_start..].to_vec(),
        };
        let source = Arc::new(ArenaSource::new(self.file.clone(), self.index.clone()));
        ColumnArena::new(layout, source, usize::MAX).expect("build arena")
    }

    /// `(mapped, arena)` worlds over the same content.
    pub(super) fn pair(&self) -> (LoadedWorld, LoadedWorld) {
        let mapped = mapped_world_from(self.eden.clone());
        let mut arena = mapped_world_from(self.eden.clone());
        arena.bytes = WorldBytes::Arena(Box::new(self.arena()));
        assert_eq!(arena.bytes.len(), mapped.bytes.len(), "the arena's logical length is the export's");
        (mapped, arena)
    }
}

pub(super) fn arena_of(w: &LoadedWorld) -> &ColumnArena {
    w.bytes.as_arena().expect("arena world")
}

pub(super) fn arena_mut(w: &mut LoadedWorld) -> &mut ColumnArena {
    w.bytes.as_arena_mut().expect("arena world")
}

/// A 256z world written by `eden-format` itself, `w × h` columns, terrain of varying height,
/// some all-air columns, some with a **paint-only** top band, and a second batch that rewrites a
/// few columns **lower** (so their version chain's older entry has the higher mask).
/// Column keys are offset by `(OX, OZ)`: `(0, 0)` is not an addressable `.emod` key.
const OX: i32 = 100;
const OZ: i32 = 200;

pub(super) fn synth_emod(dir: &Tmp, w: i32, h: i32) -> PathBuf {
    let path = dir.path("synth.emod");
    let mut s = Store::create(&path, 16, 1).unwrap();
    let mut header = vec![0u8; 192];
    header[40..45].copy_from_slice(b"synth");
    header[92..96].copy_from_slice(&5i32.to_le_bytes());
    s.begin_batch();
    s.put_record(RecordType::WorldHeader, &header).unwrap();
    s.put_record(RecordType::Creatures, &vec![0u8; 200 * 60]).unwrap();
    let col = |x: i32, z: i32, top: usize| -> Vec<u8> {
        let mut c = vec![0u8; 16 * BAND];
        for b in 0..top {
            for i in (0..4096).step_by(5 + (x + z).rem_euclid(3) as usize) {
                c[b * BAND + i] = [1u8, 2, 3, 7, 8][(i + x as usize * 7 + z as usize) % 5];
                if i % 3 == 0 {
                    c[b * BAND + 4096 + i] = 1 + (i % 40) as u8;
                }
            }
        }
        if (x + 2 * z) % 7 == 3 {
            // paint-only band well above the terrain: the mask says "occupied", the type plane is air
            c[(top + 3).min(15) * BAND + 4096 + 11] = 9;
        }
        c
    };
    for x in 0..w {
        for z in 0..h {
            let top = if (x * 3 + z) % 11 == 0 { 0 } else { 1 + ((x * 5 + z * 3) % 9) as usize };
            s.put_column(OX + x, OZ + z, &col(x, z, top)).unwrap();
        }
    }
    s.commit().unwrap();
    // Batch 2: a few columns rewritten one band tall (an older, taller version stays in the chain).
    s.begin_batch();
    for (x, z) in [(1, 1), (2, 3), (4, 0)] {
        if x < w && z < h {
            s.put_column(OX + x, OZ + z, &col(x, z, 1)).unwrap();
        }
    }
    s.commit().unwrap();
    drop(s);
    path
}

pub(super) fn real_fixtures() -> Vec<PathBuf> {
    ["f64-basic.zlib.emod", "f256-trailer.2batch.emod", "f64-reserved.emod", "f64-records.emod"]
        .iter()
        .map(|n| fixture(n))
        .collect()
}

/// Every chunk key with its absolute offset, in slot order.
fn chunks(w: &LoadedWorld) -> Vec<((i32, i32), usize)> {
    let mut v: Vec<_> = w.chunk_map.iter().map(|(&k, &a)| (k, a)).collect();
    v.sort_by_key(|&(_, a)| a);
    v
}

#[test]
fn arena_untouched_slots_cost_nothing() {
    let tmp = Tmp::new("cost");
    let p = prepare(&synth_emod(&tmp, 8, 8));
    let (_, w) = p.pair();
    let s = arena_of(&w).stats();
    assert_eq!((s.resident, s.ready_slots, s.decodes), (0, 0, 0), "open decodes nothing");

    // Touch one column with terrain in a few bands (and air above).
    let (i, &(x, z)) = p.slots.iter().enumerate().find(|(_, &(x, z))| p.index.get(x, z).unwrap().mask.count_ones() >= 3).unwrap();
    let mask = p.index.get(x, z).unwrap().mask;
    let _ = w.chunk_bytes(x, z).unwrap();
    let a = arena_of(&w);
    let s = a.stats();
    assert_eq!((s.ready_slots, s.decodes), (1, 1));
    assert_eq!(s.resident, a.pages_for_mask(mask), "resident = the set bands' pages at the OS page size");
    if a.page_size() == 4096 {
        assert_eq!(s.resident, mask.count_ones() as usize * BAND, "4 KB pages: popcount(mask) × 8 KB");
    }
    assert_eq!(a.slot_state(i), (true, false), "decoded, not pinned");

    // The OS agrees: air pages were never committed (nothing has read them yet).
    #[cfg(unix)]
    {
        let page = a.page_size();
        let pages = a.os_resident_pages(i).expect("mincore");
        for (k, &res) in pages.iter().enumerate().take(16 * BAND / page) {
            let band_lo = k * page / BAND;
            let band_hi = ((k + 1) * page - 1) / BAND;
            let occupied = (band_lo..=band_hi).any(|b| mask >> b & 1 != 0);
            if !occupied {
                assert!(!res, "page {k} holds only air bands but is resident (mask {mask:#06x})");
            } else {
                assert!(res, "page {k} holds a set band but isn't resident (mask {mask:#06x})");
            }
        }
    }
}

#[test]
fn arena_accounting_counts_pages() {
    let tmp = Tmp::new("acct");
    let p = prepare(&synth_emod(&tmp, 6, 5));
    let (_, mut w) = p.pair();
    let mut want = 0;
    for &((x, z), _) in &chunks(&w) {
        let _ = w.chunk_bytes(x, z).unwrap();
        want += arena_of(&w).pages_for_mask(p.index.get(x, z).unwrap().mask);
    }
    let s = arena_of(&w).stats();
    assert_eq!(s.ready_slots, p.slots.len());
    assert_eq!(s.resident, want, "every column's set-band pages, nothing for air");
    assert_eq!(s.pinned, 0);
    if cfg!(windows) {
        assert!(s.commit_charge >= p.slots.len() * p.stride, "Windows commits whole slots (charge, not RAM)");
    } else {
        assert_eq!(s.commit_charge, 0);
    }

    // A write into an air band pins the slot and adds exactly one page. Bands 14 and 15 both air,
    // so the page is new on 16 KB pages too (a page there holds two bands).
    let (x, z) = p.slots.iter().copied().find(|&(x, z)| p.index.get(x, z).unwrap().mask & 0xC000 == 0).unwrap();
    let (addr, _) = w.chunk_range(x, z).unwrap();
    let mask = p.index.get(x, z).unwrap().mask;
    let page = arena_of(&w).page_size();
    let band15 = addr + 15 * BAND;
    w.bytes[band15] = 2;
    let s = arena_of(&w).stats();
    assert_eq!(s.resident, want + page, "one byte written = one page");
    assert_eq!(s.pinned, arena_of(&w).pages_for_mask(mask) + page, "the pinned slot's pages");

    // Evict everything evictable: only the pinned slot stays.
    let n = arena_mut(&mut w).evict_all();
    assert_eq!(n, p.slots.len() - 1);
    let s = arena_of(&w).stats();
    assert_eq!(s.resident, s.pinned, "only pinned pages remain");
    assert_eq!(s.ready_slots, 1);
    assert_eq!(s.evictions, n as u64);
    if cfg!(windows) {
        assert!(s.commit_charge >= p.stride && s.commit_charge < 2 * p.stride + 4096);
    }
}

#[test]
fn arena_concurrent_first_touch() {
    let tmp = Tmp::new("rayon");
    let p = prepare(&synth_emod(&tmp, 24, 20));
    let (mapped, _) = p.pair();
    let (ww, wh) = (mapped.w_chunks as i32 * 16, mapped.h_chunks as i32 * 16);
    let want = render_pixels_patch(&mapped, 0, 0, ww - 1, wh - 1, None).pixels;
    let want_cap = render_pixels_patch(&mapped, 0, 0, ww - 1, wh - 1, Some(40)).pixels;
    for round in 0..50 {
        let mut w = mapped_world_from(p.eden.clone());
        w.bytes = WorldBytes::Arena(Box::new(p.arena()));
        // A fresh arena: every column is decoded for the first time by whichever rayon thread
        // reaches it first, the others waiting on the slot's OnceLock.
        let got = if round % 2 == 0 {
            render_pixels_patch(&w, 0, 0, ww - 1, wh - 1, None).pixels
        } else {
            render_pixels_patch(&w, 0, 0, ww - 1, wh - 1, Some(40)).pixels
        };
        assert!(got == *if round % 2 == 0 { &want } else { &want_cap }, "round {round}: render differs from mapped");
        let s = arena_of(&w).stats();
        assert_eq!(s.decodes as usize, s.ready_slots, "round {round}: each slot decoded exactly once");
    }
}

#[test]
fn arena_cross_region_index_panics() {
    let tmp = Tmp::new("regions");
    let p = prepare(&synth_emod(&tmp, 3, 3));
    let (_, w) = p.pair();
    let len = w.bytes.len();
    let slot0 = HEADER_LEN..HEADER_LEN + p.stride;
    let tail = HEADER_LEN + p.slots.len() * p.stride;
    // Allowed: the header, one whole slot, inside a slot, the tail, empty ranges at boundaries.
    assert_eq!(w.bytes[..192].len(), 192);
    assert_eq!(w.bytes[slot0.clone()].len(), p.stride);
    assert_eq!(w.bytes[slot0.start + 100..slot0.start + 200].len(), 100);
    assert_eq!(w.bytes[tail..].len(), len - tail);
    assert_eq!(w.bytes[slot0.end..slot0.end].len(), 0);
    assert_eq!(w.bytes[len..].len(), 0);
    assert_eq!(w.bytes.get(0..len + 1), None, "out of bounds is None, not a panic");

    let crossing: [(&str, std::ops::Range<usize>); 4] = [
        ("header into slot 0", 100..300),
        ("slot 0 into slot 1", slot0.end - 10..slot0.end + 10),
        ("last slot into the tail", tail - 1..tail + 1),
        ("whole image", 0..len),
    ];
    for (what, r) in crossing {
        let res = std::panic::catch_unwind(AssertUnwindSafe(|| w.bytes[r.clone()].len()));
        assert!(res.is_err(), "{what} ({r:?}) must panic");
    }
    let res = std::panic::catch_unwind(AssertUnwindSafe(|| w.bytes.get(100..300).map(|s| s.len())));
    assert!(res.is_err(), "`get` with a crossing range is a bug too, not a missing range");
}

#[test]
fn arena_evict_then_reread_is_identical() {
    let tmp = Tmp::new("evict");
    let mut paths = real_fixtures();
    paths.push(synth_emod(&tmp, 7, 6));
    for path in paths {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let p = prepare(&path);
        let (mapped, mut w) = p.pair();
        assert!(w.bytes.to_vec() == p.eden, "{name}: arena image == the export, byte for byte");
        assert!(mapped.bytes.to_vec() == p.eden);

        // Scribble into an air band of every decoded slot (where the decode never writes), so a
        // decommit that doesn't zero would show up after the re-read.
        for (i, &(x, z)) in p.slots.iter().enumerate() {
            let mask = p.index.get(x, z).unwrap().mask;
            if let Some(b) = (0..p.index.bands() as usize).find(|b| mask >> b & 1 == 0) {
                arena_mut(&mut w).scribble_unpinned(i, b * BAND + 1234, 0xA5);
            }
        }
        let n = arena_mut(&mut w).evict_all();
        assert_eq!(n, p.slots.len(), "{name}: nothing pinned, everything evicts");
        let s = arena_of(&w).stats();
        assert_eq!((s.resident, s.ready_slots), (0, 0), "{name}");
        assert!(w.bytes.to_vec() == p.eden, "{name}: re-read after eviction is identical (decommitted pages read as zeros)");
        assert_eq!(arena_of(&w).stats().decodes as usize, 2 * p.slots.len(), "{name}: decoded once, then once more after eviction");
        assert!(arena_of(&w).damage().is_empty(), "{name}: clean fixture");
    }
}

#[test]
fn arena_clock_evicts_to_target_and_keeps_pinned() {
    let tmp = Tmp::new("clock");
    let p = prepare(&synth_emod(&tmp, 6, 6));
    let (mapped, mut w) = p.pair();
    for &((x, z), _) in &chunks(&w) {
        let _ = w.chunk_bytes(x, z);
    }
    // Pin one slot with a real edit.
    let (x0, z0) = p.slots[5];
    let (a0, _) = w.chunk_range(x0, z0).unwrap();
    w.bytes[a0 + 3] = 42;
    let full = arena_of(&w).stats().resident;
    assert!(!arena_of(&w).over_cap());
    arena_mut(&mut w).set_cap(full / 2);
    assert!(arena_of(&w).over_cap());

    // Every slot is referenced: the first sweep only clears bits, the second evicts.
    let target = full / 2;
    arena_mut(&mut w).evict_to(target);
    let s = arena_of(&w).stats();
    assert!(s.resident <= target, "CLOCK brings resident to the target ({} > {target})", s.resident);
    assert!(s.ready_slots > 1, "and stops there instead of emptying the arena");
    assert_eq!(arena_of(&w).slot_state(5), (true, true), "the pinned slot is never evicted");

    // Down to zero: only the pinned slot survives, with its edit.
    arena_mut(&mut w).evict_to(0);
    let s = arena_of(&w).stats();
    assert_eq!(s.ready_slots, 1);
    assert_eq!(s.resident, s.pinned);
    assert_eq!(w.bytes[a0 + 3], 42, "the edit survived eviction");
    // Everything else re-reads as the export.
    for &((x, z), a) in &chunks(&w) {
        if (x, z) != (x0, z0) {
            assert_eq!(w.chunk_bytes(x, z).unwrap(), mapped.chunk_bytes(x, z).unwrap(), "chunk ({x},{z}) at {a}");
        }
    }
}

#[test]
fn arena_hint_from_mask_is_upper_bound() {
    let tmp = Tmp::new("hint");
    let mut paths = real_fixtures();
    paths.push(synth_emod(&tmp, 9, 7));
    for path in paths {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let p = prepare(&path);
        let (mapped, w) = p.pair();
        let mut paint_only_top = 0;
        for &((x, z), _) in &chunks(&w) {
            let truth = mapped.scan_top_band(x, z);
            let before = w.top_band_hint(x, z);
            assert!(before >= truth, "{name} ({x},{z}): mask hint {before} < byte scan {truth}");
            let (ready, _) = arena_of(&w).slot_state(p.slots.iter().position(|&k| k == (x, z)).unwrap());
            assert!(!ready, "{name} ({x},{z}): the hint must not decode");
            if before > truth {
                paint_only_top += 1;
            }
        }
        assert_eq!(arena_of(&w).stats().decodes, 0, "{name}: no hint decoded anything");
        if name == "synth.emod" {
            assert!(paint_only_top > 0, "the synthetic world has paint-only top bands; the hint must count them (too high, safe)");
        }
    }
}

#[test]
fn arena_hint_covers_a_fallback_to_an_older_taller_version() {
    let tmp = Tmp::new("fallback");
    let mut p = prepare(&synth_emod(&tmp, 6, 5));
    // (1,1) was rewritten one band tall in batch 2; its batch-1 version is taller. Break the
    // newest version's payload so the decode falls back to the taller one.
    let chain = p.index.versions(OX + 1, OZ + 1).to_vec();
    assert!(chain.len() >= 2 && chain[1].mask > chain[0].mask, "setup: an older, taller version");
    let at = (chain[0].off + RECORD_HEADER_LEN) as usize;
    for b in &mut p.file[at..at + 8] {
        *b ^= 0xFF;
    }
    let (_, w) = p.pair();
    let hint = w.top_band_hint(OX + 1, OZ + 1);
    let tall = 15 - chain[1].mask.leading_zeros() as usize;
    assert!(hint >= tall, "a not-yet-decoded slot's hint covers every version in its chain ({hint} < {tall})");
    // The decode really falls back, notes it, and still sits under the hint.
    let scan = w.scan_top_band(OX + 1, OZ + 1);
    let _ = w.chunk_bytes(OX + 1, OZ + 1).unwrap();
    let truth = {
        let (a, e) = w.chunk_range(OX + 1, OZ + 1).unwrap();
        (0..16).rev().find(|b| w.bytes[a..e][b * BAND..b * BAND + 4096].iter().any(|&v| v != 0)).unwrap_or(0)
    };
    assert!(scan >= truth && hint >= truth);
    assert!(truth > 0, "the older, taller version is what got decoded");
    let damage = arena_of(&w).damage();
    assert_eq!(damage.len(), 1, "{damage:?}");
    assert!(damage[0].contains(&format!("({},{})", OX + 1, OZ + 1)) && damage[0].contains("older"), "{damage:?}");
    assert_eq!(arena_of(&w).damage_seq(), 1);
}

#[test]
fn arena_pinned_slot_hint_uses_the_byte_scan() {
    let tmp = Tmp::new("pinhint");
    let p = prepare(&synth_emod(&tmp, 4, 4));
    let (_, mut w) = p.pair();
    let (x, z) = p.slots.iter().copied().find(|&(x, z)| p.index.get(x, z).unwrap().mask & 0x8000 == 0).unwrap();
    let (a, _) = w.chunk_range(x, z).unwrap();
    assert!(arena_of(&w).mask_top_band(a).is_some());
    w.bytes[a + 15 * BAND + 7] = 3; // a block in band 15, above the mask
    assert_eq!(arena_of(&w).mask_top_band(a), None, "pinned: the mask no longer describes the bytes");
    w.invalidate_derived(&[(x, z)]);
    assert_eq!(w.top_band_hint(x, z), 15, "the byte scan sees the write");
}

// ── 37.N2c: the native open (`emod_native.rs`) ───────────────────────────────────────────────────

use crate::emod_native::{self, NativeOpen, SAVE_AS_REFUSAL};
use std::sync::atomic::AtomicBool;

/// `open_native` on `emod`, session file in `<tmp>/sessions`, no cap.
fn open_at(tmp: &Tmp, emod: &Path) -> Result<NativeOpen, String> {
    emod_native::open_native(emod, &tmp.path("sessions"), std::process::id(), usize::MAX, None)
}

/// The session files currently in `<tmp>/sessions`.
fn session_files(tmp: &Tmp) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(tmp.path("sessions"))
        .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

#[test]
fn arena_layout_matches_export() {
    let tmp = Tmp::new("layout");
    let mut paths = real_fixtures();
    paths.push(synth_emod(&tmp, 9, 7));
    for path in paths {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let p = prepare(&path);
        let mapped = mapped_world_from(p.eden.clone());
        let open = open_at(&tmp, &path).unwrap_or_else(|e| panic!("{name}: {e}"));
        let w = open.world;
        assert_eq!(arena_of(&w).stats().decodes, 0, "{name}: opening decodes no column");

        assert_eq!(w.bytes.len(), mapped.bytes.len(), "{name}: len");
        assert_eq!(w.chunk_map, mapped.chunk_map, "{name}: chunk_map");
        assert_eq!(w.chunk_span, mapped.chunk_span, "{name}: chunk_span");
        assert_eq!((w.chunk_size, w.num_bands), (mapped.chunk_size, mapped.num_bands), "{name}");
        assert_eq!((w.min_x, w.min_y, w.w_chunks, w.h_chunks), (mapped.min_x, mapped.min_y, mapped.w_chunks, mapped.h_chunks), "{name}");
        assert_eq!((w.name.as_str(), w.sky, w.trailer_start), (mapped.name.as_str(), mapped.sky, mapped.trailer_start), "{name}");
        assert!(w.trailer_bytes() == mapped.trailer_bytes(), "{name}: trailer");
        assert!(w.file_tail() == mapped.file_tail(), "{name}: file_tail");
        assert!(w.bytes[..HEADER_LEN] == mapped.bytes[..HEADER_LEN], "{name}: header (dir_off + generator mirror)");
        let tail_start = HEADER_LEN + p.slots.len() * p.stride;
        assert!(w.bytes[tail_start..] == mapped.bytes[tail_start..], "{name}: creatures + directory + trailer");
        assert!(w.native.is_some() && mapped.native.is_none());

        // Every chunk's bytes, then the whole image.
        for (&(cx, cy), _) in &mapped.chunk_map {
            assert!(w.chunk_bytes(cx, cy) == mapped.chunk_bytes(cx, cy), "{name}: chunk ({cx},{cy})");
        }
        assert!(w.bytes.to_vec() == p.eden, "{name}: the arena image is the export, byte for byte");
        assert!(arena_of(&w).damage().is_empty(), "{name}: clean fixture");
    }
}

#[test]
fn native_open_cuts_a_torn_tail_off_the_copy_only() {
    let tmp = Tmp::new("torn");
    let clean = synth_emod(&tmp, 5, 4);
    let clean_len = std::fs::metadata(&clean).unwrap().len();
    let want = open_at(&tmp, &clean).unwrap().world.bytes.to_vec();
    assert_eq!(session_files(&tmp).len(), 0, "the first world was dropped, its session file is gone");

    // A save that never reached its COMMIT: garbage after the last commit.
    let torn = tmp.path("torn.emod");
    let mut bytes = std::fs::read(&clean).unwrap();
    bytes.extend(std::iter::repeat(0xAB).take(9000));
    std::fs::write(&torn, &bytes).unwrap();

    let open = open_at(&tmp, &torn).unwrap();
    assert!(open.damage.is_empty(), "a torn tail is not damage: {:?}", open.damage);
    assert!(open.world.bytes.to_vec() == want, "the torn world reads as the committed state");
    let sessions = session_files(&tmp);
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert!(sessions[0].starts_with(&format!("vuencedit_{}_", std::process::id())) && sessions[0].ends_with(".session.emod"));
    let session = open.world.native.as_ref().unwrap().path().to_path_buf();
    assert_eq!(std::fs::metadata(&session).unwrap().len(), clean_len, "the copy is cut to the truncation point before mapping");
    assert_eq!(std::fs::metadata(&torn).unwrap().len(), clean_len + 9000, "the user's file is never touched");
    drop(open);
    assert_eq!(session_files(&tmp).len(), 0, "closing the world deletes the session file");
}

#[test]
fn native_open_leaves_nothing_behind_on_refusal_and_works_on_a_read_only_original() {
    let tmp = Tmp::new("refuse");
    // A palette world is refused (37.8), before any column is touched.
    let e = open_at(&tmp, &fixture("f256-palette.2batch.emod")).err().expect("palette world is refused");
    assert!(e.contains("can't be opened") || e.contains("Eden CE"), "{e}");
    assert_eq!(session_files(&tmp).len(), 0, "a refused open deletes its session file");
    // Not an .emod at all.
    let junk = tmp.path("junk.emod");
    std::fs::write(&junk, vec![7u8; 5000]).unwrap();
    assert!(open_at(&tmp, &junk).is_err());
    assert_eq!(session_files(&tmp).len(), 0);

    // A read-only original (a world on a read-only share) copies read-only; the session is still ours to open.
    let ro = synth_emod(&tmp, 3, 3);
    let mut perm = std::fs::metadata(&ro).unwrap().permissions();
    perm.set_readonly(true);
    std::fs::set_permissions(&ro, perm).unwrap();
    let open = open_at(&tmp, &ro);
    let mut perm = std::fs::metadata(&ro).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(false);
    std::fs::set_permissions(&ro, perm).unwrap();
    assert!(open.is_ok(), "{:?}", open.err());
}

#[test]
fn arena_damage_reported_lazily_and_by_verify() {
    let tmp = Tmp::new("verify");
    let mut p = prepare(&synth_emod(&tmp, 6, 5));
    // A: a column with a single version, broken: reads as air. B: a column rewritten in batch 2,
    // newest version broken: falls back to the older one.
    let single = *p.slots.iter().find(|&&(x, z)| p.index.versions(x, z).len() == 1 && p.index.get(x, z).unwrap().mask != 0).unwrap();
    let rewritten = (OX + 1, OZ + 1);
    assert_eq!(p.index.versions(rewritten.0, rewritten.1).len(), 2);
    for k in [single, rewritten] {
        let at = (p.index.versions(k.0, k.1)[0].off + RECORD_HEADER_LEN) as usize;
        for b in &mut p.file[at..at + 8] {
            *b ^= 0xFF;
        }
    }
    let no_cancel = AtomicBool::new(false);

    // Lazily: nothing is found until a column is first touched, and then only that column.
    let (_, w) = p.pair();
    assert!(arena_of(&w).damage().is_empty(), "open found nothing");
    let _ = w.chunk_bytes(single.0, single.1).unwrap();
    let d = arena_of(&w).damage();
    assert_eq!(d.len(), 1, "{d:?}");
    assert!(d[0].contains(&format!("({},{})", single.0, single.1)) && d[0].contains("air"), "{d:?}");

    // The verify pass finds the rest without touching the arena, and doesn't repeat what was found.
    let (decodes_before, resident_before) = (arena_of(&w).stats().decodes, arena_of(&w).stats().resident);
    let out = arena_of(&w).source().verify(&no_cancel, 2);
    assert_eq!((out.checked, out.damaged, out.cancelled), (p.slots.len(), 1, false), "{out:?}: only B is new");
    assert_eq!(arena_of(&w).stats().decodes, decodes_before, "verify never decodes into the arena");
    assert_eq!(arena_of(&w).stats().resident, resident_before, "nor does it commit a page");
    let d = arena_of(&w).damage();
    assert_eq!(d.len(), 2, "{d:?}");
    assert!(d[1].contains(&format!("({},{})", rewritten.0, rewritten.1)) && d[1].contains("older"), "{d:?}");
    // Touching B now adds nothing (it is already noted); a second verify finds nothing new.
    let _ = w.chunk_bytes(rewritten.0, rewritten.1).unwrap();
    assert_eq!(arena_of(&w).damage().len(), 2);
    assert_eq!(arena_of(&w).source().verify(&no_cancel, 1).damaged, 0);
    assert_eq!(arena_of(&w).damage_seq(), 2);

    // From a fresh arena, verify alone finds both, in ord order, with nothing decoded.
    let (_, w2) = p.pair();
    let out = arena_of(&w2).source().verify(&no_cancel, 3);
    assert_eq!(out.damaged, 2);
    assert_eq!(arena_of(&w2).stats().decodes, 0);
    let d2 = arena_of(&w2).damage();
    assert_eq!(d2.len(), 2);
    let (ord_a, ord_b) = (p.index.get(single.0, single.1).unwrap().ord, p.index.get(rewritten.0, rewritten.1).unwrap().ord);
    assert_eq!(d2[0].contains(&format!("({},{})", single.0, single.1)), ord_a < ord_b, "batch order = ord order: {d2:?}");

    // A cancelled pass reports it, notes nothing and checks nothing.
    let (_, w3) = p.pair();
    let out = arena_of(&w3).source().verify(&AtomicBool::new(true), 2);
    assert_eq!((out.checked, out.damaged, out.cancelled), (0, 0, true));
    assert!(arena_of(&w3).damage().is_empty());
}

#[test]
fn spawn_verify_reports_once_and_stops_when_cancelled() {
    use std::sync::mpsc;
    use std::time::Duration;
    let tmp = Tmp::new("spawn");
    let p = prepare(&synth_emod(&tmp, 4, 4));
    let (_, w) = p.pair();
    let source = arena_of(&w).source().clone();

    let (tx, rx) = mpsc::channel();
    emod_native::spawn_verify(source.clone(), Arc::new(AtomicBool::new(false)), Duration::ZERO, move |o, d| {
        let _ = tx.send((o, d));
    });
    let (o, d) = rx.recv_timeout(Duration::from_secs(20)).expect("the pass finishes");
    assert_eq!((o.checked, o.damaged, o.cancelled), (p.slots.len(), 0, false));
    assert!(d.is_empty());

    // Cancelled during the start-up delay: never runs, never reports.
    let (tx, rx) = mpsc::channel::<()>();
    let cancel = Arc::new(AtomicBool::new(true));
    emod_native::spawn_verify(source, cancel, Duration::from_millis(100), move |_, _| {
        let _ = tx.send(());
    });
    assert!(rx.recv_timeout(Duration::from_millis(400)).is_err(), "a cancelled pass reports nothing");
}

/// Save plan §2.1 / §6.5 (named test of 37.N4b): dead + unnamed session files (and compaction
/// leftovers) are swept; a live pid's, or one the autosave meta names, are kept, both with a
/// hand-written meta and with a real format-3 meta (an absolute path, JSON-escaped on Windows).
#[test]
fn housekeeping_spares_live_and_named_session_files() {
    let tmp = Tmp::new("sweep");
    let dir = tmp.path("autosave");
    std::fs::create_dir_all(&dir).unwrap();
    let touch = |n: &str| std::fs::write(dir.join(n), b"x").unwrap();
    for n in [
        "vuencedit_1111_5.session.emod",         // dead pid, unnamed: swept
        "vuencedit_1111_6.session.emod.compact", // its compaction leftover: swept
        "vuencedit_1111_7.session.emod",         // dead pid but an autosave meta names it: kept
        "vuencedit_2222_5.session.emod",         // a live sibling's: kept
        "autosave.eden",                         // not ours
        "vuencedit_1111_8.eden",                 // a staging temp, `sweep_stale_temps`' job
        "vuencedit_x_9.session.emod",            // no pid in the name: left alone
    ] {
        touch(n);
    }
    std::fs::write(dir.join("autosave.meta.json"), br#"{"session":"vuencedit_1111_7.session.emod"}"#).unwrap();
    let removed = emod_native::sweep_session_files(&dir, &|pid| pid == 2222, &|n| emod_native::meta_names(&dir, n));
    assert_eq!(removed, 2);
    let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    left.sort();
    assert_eq!(
        left,
        ["autosave.eden", "autosave.meta.json", "vuencedit_1111_7.session.emod", "vuencedit_1111_8.eden", "vuencedit_2222_5.session.emod", "vuencedit_x_9.session.emod"]
    );

    // And it runs when the autosave dir is claimed: a dead process's session file goes, ours stays.
    let base = tmp.path("appdata");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(base.join("vuencedit_3333_1.session.emod"), b"x").unwrap();
    std::fs::write(base.join(format!("vuencedit_{}_1.session.emod", 4444)), b"x").unwrap();
    let claimed = crate::claim_autosave_dir(&base, 4444, &|pid| pid == 4444);
    assert_eq!(claimed, base);
    assert!(!base.join("vuencedit_3333_1.session.emod").exists(), "a dead process's session file is swept on claim");
    assert!(base.join("vuencedit_4444_1.session.emod").exists(), "the live process's own file is never touched");

    // A real format-3 meta (what a tick writes) names a dead process's file: kept on claim, and
    // swept once the meta is gone.
    let real = tmp.path("real");
    std::fs::create_dir_all(&real).unwrap();
    let named = real.join("vuencedit_5555_1.session.emod");
    std::fs::write(&named, b"x").unwrap();
    std::fs::write(real.join("vuencedit_5555_2.session.emod"), b"x").unwrap();
    let paths = autosave_paths_at(&real);
    write_autosave_meta(&paths.meta, &session_meta("w".into(), None, [0; 16], SessionBase::new(named.clone(), None, None))).unwrap();
    assert_eq!(claim_autosave_dir(&real, 6666, &|pid| pid == 6666), real);
    assert!(named.exists(), "the file a real meta names survives the claim");
    assert!(!real.join("vuencedit_5555_2.session.emod").exists(), "its unnamed sibling doesn't");
    std::fs::remove_file(&paths.meta).unwrap();
    std::fs::remove_file(real.join("autosave.owner")).unwrap();
    claim_autosave_dir(&real, 6666, &|pid| pid == 6666);
    assert!(!named.exists(), "no meta names it any more: swept");
}

#[test]
fn copy_notice_only_for_a_real_copy_of_a_big_world() {
    use crate::CopyKind::{Clone, Copy};
    const MB: u64 = 1 << 20;
    assert_eq!(emod_native::copy_notice(Clone, 9 << 30), None, "an APFS clone is free: no notice, however big");
    assert_eq!(emod_native::copy_notice(Copy, 255 * MB), None, "a small copy: no notice");
    let n = emod_native::copy_notice(Copy, 256 * MB).expect("at the threshold");
    assert!(n.contains("256 MB") && n.contains("working copy") && n.contains("removed when you close"), "{n}");
    let n = emod_native::copy_notice(Copy, 1536 * MB).unwrap();
    assert!(n.contains("1.5 GB"), "{n}");
    assert_eq!(emod_native::copy_notice(Copy, 412 * MB + 100_000).unwrap().matches("412 MB").count(), 1);
}

/// 37.N3/N4a: a native session edits (and undoes) like any world; it saves only back into its own
/// `.emod` (⌘S) or as a new `.emod` (Save As, 37.N4e); a `.eden`/zip destination is refused. (Its autosave is 37.N4b's, in `emod.rs`.)
#[test]
fn a_native_session_saves_only_into_its_own_emod() {
    let tmp = Tmp::new("ro");
    let src = synth_emod(&tmp, 3, 3);
    let mut open = open_at(&tmp, &src).unwrap();
    let mut ws = WorldState::new();
    let other = tmp.path("copy.eden");
    assert!(ws.refuse_save_as_if_native(&other).is_ok() && !ws.is_native(), "no world: nothing to refuse");
    ws.world = Some(open.world);
    ws.emod = open.session.take();
    assert!(ws.emod.as_ref().is_some_and(|s| s.native && s.path == src), "the open hands over the user file's session");
    assert!(ws.refuse_save_as_if_native(&src).is_ok(), "⌘S into its own .emod");
    assert_eq!(ws.refuse_save_as_if_native(&other).unwrap_err(), SAVE_AS_REFUSAL);
    assert!(ws.refuse_save_as_if_native(&tmp.path("other.emod")).is_ok(), "Save As .emod (37.N4e)");
    assert!(ws.is_native() && ws.live_session_file().is_some());
    let before = ws.world.as_ref().unwrap().bytes.to_vec();
    with_edit(&mut ws, "test", (0, 0, 1, 1), |w| {
        set_block_abs(w, 1, 1, 200, 7, 0);
        Ok(())
    })
    .expect("an edit on a native session runs");
    assert_eq!(read_block_abs(ws.world.as_ref().unwrap(), 1, 1, 200), 7);
    assert_eq!(ws.undo_stack.len(), 1);
    step_history(&mut ws, Dir::Undo).expect("undo");
    assert!(ws.world.as_ref().unwrap().bytes.to_vec() == before, "undo restores the opened world exactly");
    // A mapped (`.eden` / staged) world saves anywhere and autosaves, as before.
    let mut ws = WorldState::new();
    ws.world = Some(mapped_world_from(make_test_world()));
    assert!(ws.refuse_save_as_if_native(&other).is_ok() && ws.live_session_file().is_none());
}

#[test]
fn load_world_opens_natively_only_when_asked() {
    let tmp = Tmp::new("load");
    let emod = synth_emod(&tmp, 4, 3);
    let dir = tmp.path("sessions");
    let path = emod.to_str().unwrap().to_string();

    // Native: no staged temp, a native `EmodSession` for the user's file (⌘S, 37.N4a), one session
    // file in the given dir, Save As elsewhere refused.
    let state: AppState = RwLock::new(WorldState::new());
    let meta = load_world_dir(path.clone(), &state, None, Some(&dir), true).expect("native load");
    assert!(meta.native && meta.container == "emod" && meta.emod_notice.is_none() && meta.emod_damage.is_empty());
    {
        let ws = read_ws(&state);
        assert!(ws.temp_path.is_none() && ws.disk_image.is_none());
        let s = ws.emod.as_ref().expect("a native EmodSession");
        assert!(s.native && s.path == emod && s.len == std::fs::metadata(&emod).unwrap().len());
        assert_eq!(s.last_commit, Store::open(&emod).unwrap().last_commit());
        assert!(ws.world.as_ref().unwrap().native.is_some());
        assert!(ws.refuse_save_as_if_native(&emod).is_ok());
        assert!(ws.refuse_save_as_if_native(&tmp.path("w.eden")).is_err());
    }
    assert_eq!(session_files(&tmp).len(), 1);
    // The same world through staging (the default): saveable, a temp copy, an `EmodSession`.
    let staged: AppState = RwLock::new(WorldState::new());
    let sm = load_world_dir(path.clone(), &staged, None, Some(&dir), false).expect("staged load");
    assert!(!sm.native && sm.container == "emod");
    assert!(read_ws(&staged).emod.is_some() && read_ws(&staged).temp_path.is_some());
    assert_eq!(
        (meta.width_chunks, meta.height_chunks, meta.max_z, meta.abs_min_x, meta.abs_min_y, meta.version, &meta.name),
        (sm.width_chunks, sm.height_chunks, sm.max_z, sm.abs_min_x, sm.abs_min_y, sm.version, &sm.name),
        "both openings describe the same world"
    );
    assert_eq!(session_files(&tmp).len(), 1, "staging makes no session file");
    // Replacing / closing the native world deletes its session file.
    let old = write_ws(&state).world.take();
    drop(old);
    assert_eq!(session_files(&tmp).len(), 0);
    let stale = read_ws(&staged).temp_path.clone();
    drop(write_ws(&staged).world.take());
    if let Some(t) = stale {
        let _ = std::fs::remove_file(t);
    }
}

// ── 37.N3: edits, undo and spill on the arena ────────────────────────────────────────────────

/// A 64z grid world (`side × side` chunks, terrain to `z = 20`, i.e. bands 0–1) as an arena world
/// with a session store, at `cap` bytes.
pub(super) fn edit_world(side: i32, cap: usize) -> LoadedWorld {
    arena_world_with_cap(make_bumpy_world_grid(side, 8, |_, _| 20), cap)
}

pub(super) fn ws_of(w: LoadedWorld) -> WorldState {
    let mut ws = WorldState::new();
    ws.world = Some(w);
    ws
}

/// Slot index of chunk `(cx, cy)` (the arena's image is the export layout: slot *i* at 192 + i·stride).
pub(super) fn slot_of(w: &LoadedWorld, cx: i32, cy: i32) -> usize {
    (w.chunk_range(cx, cy).unwrap().0 - HEADER_LEN) / w.chunk_size
}

/// **Invariant E's guard.** A write pins its slot, and eviction never takes a pinned slot, so an
/// edit survives `evict_all` with no spill in between (cap ∞: the safe points do nothing).
/// Mutation-checked: with `ColumnArena::slice_mut`'s `pin` call removed, this fails (the edited
/// column is evicted and re-decodes as its pre-edit state).
#[test]
fn arena_write_pins_and_survives_eviction() {
    let mut ws = ws_of(edit_world(3, usize::MAX));
    let before = world_bytes(&ws); // decodes every slot
    with_edit(&mut ws, "place", (19, 3, 19, 3), |w| {
        set_block_abs(w, 19, 3, 50, 13, 2); // chunk (1, 0), band 3: above the column's mask top
        Ok(())
    })
    .expect("edit");
    let w = ws.world.as_mut().unwrap();
    let i = slot_of(w, 1, 0);
    assert_eq!(arena_of(w).slot_state(i), (true, true), "the written slot is ready and pinned");
    assert_eq!(arena_of(w).pinned_slots(), &[i as u32]);
    assert_eq!(arena_of(w).stats().spills, 0, "cap ∞: nothing spilled");
    let evicted = arena_mut(w).evict_all();
    assert_eq!(evicted, 8, "every other decoded slot went; the pinned one stayed");
    assert_eq!(arena_of(w).slot_state(i), (true, true));
    assert_eq!(read_block_abs(w, 19, 3, 50), 13, "the edit survived eviction");
    assert_eq!(read_block_abs(w, 19, 3, 20), 8, "and its column's old terrain with it");
    // Everything else re-decodes exactly as it was.
    let mut want = before;
    let at = w.chunk_range(1, 0).unwrap().0 + 3 * 8192 + 3 * 256 + 3 * 16 + 2; // band 3, lx 3, ly 3, lz 2
    want[at] = 13;
    want[at + 4096] = 2;
    assert!(w.bytes.to_vec() == want, "the image is the old one plus exactly the edit");
}

/// A-11: an edit that widens a slot (a write above the column's mask top) pins new pages, and the
/// peak must cover them: `resident_peak >= resident` after any edit.
#[test]
fn pin_growth_raises_resident_peak() {
    let mut ws = ws_of(edit_world(3, usize::MAX));
    with_edit(&mut ws, "place", (19, 3, 19, 3), |w| {
        set_block_abs(w, 19, 3, 50, 13, 2);
        Ok(())
    })
    .expect("edit");
    let st = arena_of(ws.world.as_ref().unwrap()).stats();
    assert!(st.resident_peak >= st.resident, "peak {} < resident {}", st.resident_peak, st.resident);
}

/// Undo and redo after eviction restore exactly, at cap 0 (every safe point spills every pinned
/// slot and evicts every unpinned one, so each step re-decodes from the session file) and at
/// cap ∞ with a manual `evict_all` between steps (pins only, no spill). Same for an edit that
/// fails half-way: its rollback re-pins and restores exactly.
#[test]
fn arena_undo_redo_pin() {
    for cap in [0usize, usize::MAX] {
        let mut ws = ws_of(edit_world(3, cap));
        let evict = |ws: &mut WorldState| {
            if cap != 0 {
                arena_mut(ws.world.as_mut().unwrap()).evict_all();
            }
        };
        let v0 = world_bytes(&ws);
        evict(&mut ws);
        with_edit(&mut ws, "dig", (0, 0, 47, 47), |w| {
            for x in 0..48 {
                for y in (x % 3..48).step_by(3) {
                    set_block_abs(w, x, y, 20, 0, 0); // dig the surface
                    set_block_abs(w, x, y, 40 + x % 20, 21, 1); // and float a block above it
                }
            }
            Ok(())
        })
        .expect("edit");
        let a = arena_of(ws.world.as_ref().unwrap());
        if cap == 0 {
            assert!(a.stats().spills >= 1 && a.pinned_bytes() == 0, "cap 0: the safe point spilled");
            assert_eq!((a.resident(), a.stats().ready_slots), (0, 0), "and evicted everything");
        }
        let v1 = world_bytes(&ws);
        assert!(v1 != v0);
        evict(&mut ws);
        step_history(&mut ws, Dir::Undo).expect("undo");
        evict(&mut ws);
        assert!(world_bytes(&ws) == v0, "cap {cap}: undo after eviction restores exactly");
        evict(&mut ws);
        step_history(&mut ws, Dir::Redo).expect("redo");
        evict(&mut ws);
        assert!(world_bytes(&ws) == v1, "cap {cap}: redo after eviction restores exactly");
        evict(&mut ws);
        // A failed edit: writes, then errs. Rolled back exactly, and still exact after eviction.
        let r = with_edit(&mut ws, "half", (0, 0, 47, 47), |w| {
            for x in 0..48 {
                set_block_abs(w, x, 7, 60, 4, 0);
            }
            Err("stop half-way".into())
        });
        assert_eq!(r.err().as_deref(), Some("stop half-way"));
        evict(&mut ws);
        assert!(world_bytes(&ws) == v1, "cap {cap}: a rolled-back edit leaves no trace after eviction");
        assert_eq!(ws.undo_stack.len(), 1);
        step_history(&mut ws, Dir::Undo).expect("undo");
        evict(&mut ws);
        assert!(world_bytes(&ws) == v0);
    }
}

/// The 18.12 case on the arena (invariant H): a block placed above a column's mask top shows in
/// the edit's own patch, which renders while the slot is pinned (byte scan). Then, at cap 0, the
/// safe point spills (the slot's decoded mask becomes the spilled one) and evicts (the unready
/// hint is the chain's OR, now including the raise), so later renders show it too.
#[test]
fn arena_hint_after_raise() {
    for cap in [usize::MAX, 0] {
        let mut ws = ws_of(edit_world(2, cap));
        let addr = ws.world.as_ref().unwrap().chunk_range(0, 0).unwrap().0;
        assert_eq!(surf(&ws, 3, 3), 20, "warm the ceiling cache at the pre-edit height");
        assert_eq!(arena_of(ws.world.as_ref().unwrap()).mask_top_band(addr), Some(1), "the mask says band 1");
        let result = with_edit(&mut ws, "place", (0, 0, 15, 15), |w| {
            set_block_abs(w, 3, 3, 50, 13, 0); // band 3, above the mask top
            Ok(())
        })
        .expect("edit");
        // Ground truth: the same edit on a mapped world.
        let mut m = ws_of(mapped_world_from(make_bumpy_world_grid(2, 8, |_, _| 20)));
        let want = with_edit(&mut m, "place", (0, 0, 15, 15), |w| {
            set_block_abs(w, 3, 3, 50, 13, 0);
            Ok(())
        })
        .unwrap();
        assert_eq!(result.patch.pixels, want.patch.pixels, "cap {cap}: the edit's own patch shows the raised block");
        let w = ws.world.as_ref().unwrap();
        assert!(arena_of(w).mask_top_band(addr).unwrap_or(3) >= 3, "cap {cap}: the hint never drops below the raise");
        assert_eq!(surf(&ws, 3, 3), 50);
        let tile = |w: &LoadedWorld| render_pixels_patch(w, 0, 0, 31, 31, None).pixels;
        assert_eq!(tile(w), tile(m.world.as_ref().unwrap()), "cap {cap}: a later render agrees too");
        if cap == usize::MAX {
            // Spilled but not evicted: ready and unpinned, so the hint is the decoded mask, which
            // the spill must have replaced with the spilled column's (band 3), not kept at band 1.
            let w = ws.world.as_mut().unwrap();
            emod_native::spill(w).unwrap().expect("one column");
            let i = slot_of(w, 0, 0);
            assert_eq!(arena_of(w).slot_state(i), (true, false), "spilled: ready, no longer pinned");
            assert_eq!(arena_of(w).mask_top_band(addr), Some(3), "the hint follows the spilled mask");
            w.invalidate_derived(&[(0, 0)]);
            assert_eq!(tile(w), tile(m.world.as_ref().unwrap()));
        }
    }
}

/// **Spill** (save plan §2.2, native plan §3.5): an edit touching more columns than the cap holds
/// spills mid-edit and at its safe point, so resident stays within the hard limit plus one batch of
/// bands during the edit and within the cap after it; then every slot can be evicted and every
/// edit comes back from the session file. Also: a spill writes `WORLD_HEADER` / `CREATURES` /
/// `SIGN_TRAILER` only when they differ from the session file's newest record.
#[test]
fn arena_spill_keeps_edits_and_frees_ram() {
    // ── a ⌘A-sized fill on a 16 × 16-chunk world (8 MB of columns) with a 256 KB cap
    let cap = 256 << 10;
    let mut ws = ws_of(edit_world(16, cap));
    let (bw, bh) = (256, 256);
    let mut peak = 0usize;
    with_edit(&mut ws, "fill", (0, 0, bw - 1, bh - 1), |w| {
        for x in 0..bw {
            for y in 0..bh {
                for z in 21..64 {
                    set_block_abs(w, x, y, z, 2 + (x + y + z).rem_euclid(5) as u8, (z % 4) as u8);
                }
            }
            peak = peak.max(w.bytes.as_arena().unwrap().resident());
        }
        Ok(())
    })
    .expect("fill");
    let column = 32768;
    assert!(
        peak <= cap + cap / 2 + emod_native::MID_EDIT_MIN + column,
        "during the edit: resident {peak} B ≤ the hard limit + one batch + a column (without spills: 8 MB)"
    );
    let s = arena_of(ws.world.as_ref().unwrap()).stats();
    assert!(s.spills >= 3, "mid-edit spills plus the safe point's ({})", s.spills);
    assert_eq!(s.pinned, 0, "the safe point spilled everything pinned");
    assert!(s.resident <= cap, "after the edit: resident {} B ≤ cap", s.resident);
    // Evict everything: RAM goes to zero and every edit is still there (decoded from the spills).
    let w = ws.world.as_mut().unwrap();
    arena_mut(w).evict_all();
    assert_eq!(arena_of(w).stats().resident, 0);
    for (x, y) in [(0, 0), (255, 255), (17, 200), (130, 64)] {
        for z in [21, 40, 63] {
            assert_eq!(read_block_abs(w, x, y, z), 2 + (x + y + z).rem_euclid(5) as u8, "({x},{y},{z})");
        }
        assert_eq!(read_block_abs(w, x, y, 20), 8, "the old surface is untouched");
    }
    // The whole image equals a mapped world given the same fill.
    let mut m = ws_of(mapped_world_from(make_bumpy_world_grid(16, 8, |_, _| 20)));
    with_edit(&mut m, "fill", (0, 0, bw - 1, bh - 1), |w| {
        for x in 0..bw {
            for y in 0..bh {
                for z in 21..64 {
                    set_block_abs(w, x, y, z, 2 + (x + y + z).rem_euclid(5) as u8, (z % 4) as u8);
                }
            }
        }
        Ok(())
    })
    .unwrap();
    for &(cx, cy) in m.world.as_ref().unwrap().chunk_map.keys() {
        assert!(ws.world.as_ref().unwrap().chunk_bytes(cx, cy) == m.world.as_ref().unwrap().chunk_bytes(cx, cy), "chunk ({cx},{cy})");
    }
    drop(ws);

    // ── the singletons: written only when they differ (a real native open, with creatures)
    let tmp = Tmp::new("spill");
    let mut w = open_at(&tmp, &synth_emod(&tmp, 3, 3)).unwrap().world;
    let none = |w: &mut LoadedWorld| emod_native::spill(w).expect("spill").is_none();
    assert!(none(&mut w), "nothing pinned, nothing changed: nothing written");
    let base_len = std::fs::metadata(w.native.as_ref().unwrap().path()).unwrap().len();
    {
        let mut v = EditView::unbounded(&mut w);
        set_block_abs(&mut v, 2, 2, 100, 9, 0);
    }
    let o = emod_native::spill(&mut w).unwrap().expect("one column");
    assert_eq!((o.columns, o.header, o.creatures, o.trailer), (1, false, false, false));
    assert!(o.appended > 0 && std::fs::metadata(w.native.as_ref().unwrap().path()).unwrap().len() == base_len + o.appended);
    assert!(none(&mut w));
    write_spawn(&mut w, 5.0, 6.0); // a header writer
    let o = emod_native::spill(&mut w).unwrap().expect("the header");
    assert_eq!((o.columns, o.header, o.creatures, o.trailer), (0, true, false, false));
    assert!(none(&mut w), "the header now equals the session file's");
    let at = HEADER_LEN + w.chunk_map.len() * w.chunk_size + 7; // inside the creature block
    w.bytes[at] ^= 0x5A;
    let o = emod_native::spill(&mut w).unwrap().expect("the creatures");
    assert_eq!((o.columns, o.header, o.creatures, o.trailer), (0, false, true, false));
    assert!(none(&mut w));
    let p = trailer::Pos::new(w.min_x * 16 + 3, w.min_y * 16 + 4, 21);
    w.trailer.add_cmd(p, b"say hi").unwrap();
    let o = emod_native::spill(&mut w).unwrap().expect("the trailer");
    assert_eq!((o.columns, o.header, o.creatures, o.trailer), (0, false, false, true));
    assert!(none(&mut w));
    // The session file now holds all of it, as a fresh reader sees it.
    let header = w.bytes[..HEADER_LEN].to_vec();
    let creatures = w.bytes[at - 7..at - 7 + 200 * 60].to_vec();
    let tail = w.file_tail().into_owned();
    let mut st = Store::open(w.native.as_ref().unwrap().path()).unwrap();
    let h = st.read_record(RecordType::WorldHeader).unwrap().1;
    assert_eq!((&h[..32], &h[40..]), (&header[..32], &header[40..]), "the header, export fix-ups undone (synth has no GENERATOR)");
    assert_eq!(st.read_record(RecordType::Creatures).unwrap().1, creatures);
    assert_eq!(st.read_record(RecordType::SignTrailer).unwrap().1, tail);
    let mut col = vec![0u8; st.column_len()];
    st.read_column(w.min_x, w.min_y, &mut col).unwrap(); // block (2, 2) is in the first chunk
    assert!(w.chunk_bytes(w.min_x, w.min_y).unwrap() == &col[..], "the spilled column");
    // And eviction + re-decode of the edited column comes back from the spill.
    arena_mut(&mut w).evict_all();
    assert_eq!(read_block_abs(&w, 2, 2, 100), 9);
}

/// **C3** (save plan §7, §4.2): cap 0, then one edit over the whole world, big enough that
/// `EditView` spills mid-way (a batch the last meta doesn't cover). Whether it then fails (and
/// rolls back) or completes with no tick after it, recovery is the last tick exactly: never the
/// half-finished edit, never the unticked one. (Here, not in `emod.rs`: the fixtures there are too
/// small to pass `MID_EDIT_MIN`.)
#[test]
fn mid_edit_spill_never_recovers_a_half_edit() {
    for fail in [true, false] {
        let tmp = Tmp::new("c3");
        let src = synth_emod(&tmp, 6, 6);
        let app = tmp.path("appdata");
        let paths = autosave_paths_at(&app);
        let mut open = emod_native::open_native(&src, &app, std::process::id(), 0, None).unwrap();
        let mut ws = WorldState::new();
        ws.world = Some(open.world);
        ws.emod = open.session.take();
        let state: AppState = RwLock::new(ws);
        with_edit(&mut write_ws(&state), "test", (0, 0, 1, 1), |w| {
            set_block_abs(w, 1, 1, 200, 7, 0);
            Ok(())
        })
        .unwrap();
        autosave_world_inner(&state, &paths, None, None).unwrap();
        let ticked = read_ws(&state).world.as_ref().unwrap().bytes.to_vec();
        let info: AutosaveInfo = serde_json::from_str(&std::fs::read_to_string(&paths.meta).unwrap()).unwrap();
        let sb = info.session.expect("a format-3 meta");
        let (w, h) = {
            let ws = read_ws(&state);
            let world = ws.world.as_ref().unwrap();
            (world.w_chunks as i32 * 16, world.h_chunks as i32 * 16)
        };
        emod_native::SPILL_LOG.with(|l| l.borrow_mut().clear());
        let r = with_edit(&mut write_ws(&state), "delete all", (0, 0, w - 1, h - 1), |e| {
            delete_blocks_inner(e, 0, 0, w - 1, h - 1, 0, 255, None);
            if fail { Err("boom".into()) } else { Ok(()) }
        });
        assert_eq!(r.is_err(), fail);
        // One spill at the safe point that ends the edit (or its rollback); the rest ran mid-edit.
        let spills = emod_native::SPILL_LOG.with(|l| l.borrow().len());
        assert!(spills >= 2, "fail={fail}: the edit spilled mid-way ({spills} spills)");
        assert!(std::fs::metadata(&sb.file).unwrap().len() > sb.len, "fail={fail}: batches past the meta's length");
        let live = read_ws(&state).world.as_ref().unwrap().bytes.to_vec();
        assert_eq!(live == ticked, fail, "fail={fail}: a failed edit rolls back, a completed one doesn't");
        drop(state); // a crash: the meta names the session file, so it stays
        let fresh: AppState = RwLock::new(WorldState::new());
        let meta = load_autosave_inner(&fresh, &paths).expect("recovery");
        assert!(meta.native);
        assert!(read_ws(&fresh).world.as_ref().unwrap().bytes.to_vec() == ticked, "fail={fail}: recovery is the last tick");
        assert_eq!(std::fs::metadata(&sb.file).unwrap().len(), sb.len, "the uncovered batches are cut");
    }
}

/// A session over a 6×6 `synth_emod` at cap 0, edited and ticked until more than half its file is
/// dead versions, with its autosave lineage live. Returns the state and the autosave paths.
fn compactable_session(tmp: &Tmp) -> (AppState, AutosavePaths) {
    let src = synth_emod(tmp, 6, 6);
    let app = tmp.path("appdata");
    let paths = autosave_paths_at(&app);
    let mut open = emod_native::open_native(&src, &app, std::process::id(), 0, None).unwrap();
    let mut ws = WorldState::new();
    ws.world = Some(open.world);
    ws.emod = open.session.take();
    let state: AppState = RwLock::new(ws);
    for i in 0..6u8 {
        with_edit(&mut write_ws(&state), "test", (0, 0, 95, 95), |w| {
            for x in (0..96).step_by(16) {
                for y in (0..96).step_by(16) {
                    set_block_abs(w, x, y, 200, 1 + i, 0);
                }
            }
            Ok(())
        })
        .unwrap();
        autosave_world_inner(&state, &paths, None, None).unwrap();
    }
    (state, paths)
}

fn session_files_in(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".session.emod"))
        .count()
}

fn session_path(state: &AppState) -> PathBuf {
    read_ws(state).world.as_ref().unwrap().native.as_ref().unwrap().path().to_path_buf()
}

/// **37.N4d**: compaction shrinks the session file, swaps it under the live arena (every byte
/// unchanged, edits and undo included), names it in the meta and deletes the old file; recovery
/// from the new file is the live world.
#[test]
fn session_compaction_keeps_the_world_and_recovers() {
    let tmp = Tmp::new("n4d");
    let (state, paths) = compactable_session(&tmp);
    let old = session_path(&state);
    let old_len = std::fs::metadata(&old).unwrap().len();
    let before = read_ws(&state).world.as_ref().unwrap().bytes.to_vec();
    assert!(compact_session_file(&state, &paths, None, 0).unwrap(), "due: more than half the file is dead");
    let new = session_path(&state);
    assert_ne!(new, old);
    assert!(!old.exists(), "the old file is deleted once the meta names the new one");
    assert!(std::fs::metadata(&new).unwrap().len() < old_len / 2 + 1, "dead versions are gone");
    assert!(emod_native::is_session_file_name(new.file_name().unwrap().to_str().unwrap()));
    let info: AutosaveInfo = serde_json::from_str(&std::fs::read_to_string(&paths.meta).unwrap()).unwrap();
    assert_eq!(info.session.as_ref().unwrap().file, new, "the meta names the new file");
    assert!(read_ws(&state).world.as_ref().unwrap().bytes.to_vec() == before, "not a byte changed");
    assert_eq!(session_files_in(&tmp.path("appdata")), 1, "exactly one session file");
    assert!(!compact_session_file(&state, &paths, None, 0).unwrap(), "nothing dead any more");

    // The new file keeps working: an edit, a tick, undo, then a crash and recovery.
    with_edit(&mut write_ws(&state), "after", (0, 0, 80, 80), |w| {
        set_block_abs(w, 5, 5, 201, 9, 0);
        Ok(())
    })
    .unwrap();
    autosave_world_inner(&state, &paths, None, None).unwrap();
    let ticked = read_ws(&state).world.as_ref().unwrap().bytes.to_vec();
    drop(state);
    let fresh: AppState = RwLock::new(WorldState::new());
    load_autosave_inner(&fresh, &paths).expect("recovery from the compacted file");
    assert!(read_ws(&fresh).world.as_ref().unwrap().bytes.to_vec() == ticked);
}

/// **C6** (save plan §7): a spill that lands between the build and the swap makes the swap drop
/// the new file (the next tick retries); and every step's leftovers are cleaned up.
#[test]
fn session_compaction_killed_at_each_step() {
    let tmp = Tmp::new("c6");
    let (state, paths) = compactable_session(&tmp);
    let old = session_path(&state);
    let plan = emod_native::plan_compaction(write_ws(&state).world.as_mut().unwrap(), 0).expect("due");

    // A mid-edit spill appends between build and swap: the swap refuses and deletes the new file.
    emod_native::build_compaction(&plan).unwrap();
    with_edit(&mut write_ws(&state), "meanwhile", (0, 0, 80, 80), |w| {
        set_block_abs(w, 7, 7, 202, 4, 0);
        Ok(())
    })
    .unwrap();
    {
        let mut ws = write_ws(&state);
        let w = ws.world.as_mut().unwrap();
        emod_native::spill(w).unwrap();
        assert_eq!(emod_native::swap_compaction(w, &plan).unwrap(), None);
    }
    assert_eq!(session_path(&state), old, "still on the old file");
    assert_eq!(session_files_in(&tmp.path("appdata")), 1, "the dropped copy is gone");
    assert!(compact_session_file(&state, &paths, None, 0).unwrap(), "the next tick retries and wins");

    // Killed after the swap but before the meta: the meta still names the old file, which still
    // exists, so recovery is exact. (Built on disk: no crash hook.)
    let tmp2 = Tmp::new("c6b");
    let (state2, paths2) = compactable_session(&tmp2);
    let old2 = session_path(&state2);
    let ticked = read_ws(&state2).world.as_ref().unwrap().bytes.to_vec();
    let plan2 = emod_native::plan_compaction(write_ws(&state2).world.as_mut().unwrap(), 0).unwrap();
    emod_native::build_compaction(&plan2).unwrap();
    {
        let mut ws = write_ws(&state2);
        assert!(emod_native::swap_compaction(ws.world.as_mut().unwrap(), &plan2).unwrap().is_some());
    }
    std::mem::forget(state2); // a kill: no destructors, no meta
    assert!(old2.exists());
    let fresh: AppState = RwLock::new(WorldState::new());
    load_autosave_inner(&fresh, &paths2).expect("recovery names the old file");
    assert!(read_ws(&fresh).world.as_ref().unwrap().bytes.to_vec() == ticked);
}

#[test]
fn arena_cap_env_parse() {
    use emod_native::{cap_from, DEFAULT_CAP};
    assert_eq!(cap_from(None, DEFAULT_CAP), DEFAULT_CAP);
    assert_eq!(cap_from(None, 128 << 20), 128 << 20, "no env: the memory preset's cap");
    assert_eq!(cap_from(Some("0"), DEFAULT_CAP), 0, "cap 0: evict everything at every safe point");
    assert_eq!(cap_from(Some(" 32 "), 128 << 20), 32 << 20, "the env beats the preset");
    assert_eq!(cap_from(Some("lots"), 128 << 20), 128 << 20);
}

/// Measurement, not a check (ROADMAP-EDIT 37.N2c): open a real `.emod` natively and print the
/// phases. `VUENCEDIT_BENCH_EMOD=/path/to/world.emod cargo test -p eden-world-editor --lib
/// native_open_timing -- --ignored --nocapture`. Target: < 0.5 s on azaz (staging took 18.7 s).
#[test]
#[ignore]
fn native_open_timing_on_a_real_world() {
    let Ok(path) = std::env::var("VUENCEDIT_BENCH_EMOD") else {
        eprintln!("set VUENCEDIT_BENCH_EMOD to an .emod path");
        return;
    };
    let tmp = Tmp::new("bench");
    let t = std::time::Instant::now();
    let open = open_at(&tmp, Path::new(&path)).expect("open");
    let opened = t.elapsed();
    let w = &open.world;
    let s = arena_of(w).stats();
    eprintln!(
        "[BENCH] open={opened:?} columns={} logical_image={} MB resident={} B decodes={} notice={:?} session_file={:?} B",
        w.chunk_map.len(), w.bytes.len() >> 20, s.resident, s.decodes, open.notice,
        std::fs::metadata(w.native.as_ref().unwrap().path()).map(|m| m.len()).ok()
    );
    let t = std::time::Instant::now();
    let out = arena_of(w).source().verify(&AtomicBool::new(false), 4);
    eprintln!("[BENCH] verify (4 threads, off-arena) = {:?}  {out:?}  damage={}", t.elapsed(), arena_of(w).damage().len());
    // Touch 1,000 chunks, as a tile fetch would: how much RAM does that cost?
    let keys: Vec<_> = w.chunk_map.keys().copied().take(1000).collect();
    let t = std::time::Instant::now();
    for &(cx, cy) in &keys {
        let _ = w.chunk_bytes(cx, cy);
    }
    eprintln!("[BENCH] decode 1000 chunks = {:?}  resident={} KB", t.elapsed(), arena_of(w).stats().resident >> 10);
}

/// Measurement, not a check (ROADMAP-EDIT 37.N3, save plan §2.2): the **spill stall** on a real
/// world at the Balanced cap (64 MB: a safe point spills once pinned passes 32 MB; one edit spills
/// mid-way once it alone pins 64 MB). Runs region edits across the world (8 × 8 chunks each, a
/// noisy block pattern over 40 layers, so zstd sees realistic entropy) until 30 safe-point spills
/// have happened, then one ⌘A-sized edit for the mid-edit case, and prints p50 / p95 / max with the
/// encode / append+fsync / remap+reindex split. Plan rule: p95 > 100 ms → v2 (two-phase spill).
/// `VUENCEDIT_BENCH_EMOD=/path/to/world.emod cargo test -p eden-world-editor --lib spill_stall --
/// --ignored --nocapture`. Writes ≈ 100–200 MB of spills into a temp session file, deleted at the end.
#[test]
#[ignore]
fn spill_stall_on_a_real_world() {
    use std::time::Duration;
    let Ok(path) = std::env::var("VUENCEDIT_BENCH_EMOD") else {
        eprintln!("set VUENCEDIT_BENCH_EMOD to an .emod path");
        return;
    };
    let tmp = Tmp::new("stall");
    let cap = emod_native::DEFAULT_CAP;
    let open = emod_native::open_native(Path::new(&path), &tmp.path("sessions"), std::process::id(), cap, None).expect("open");
    let mut ws = ws_of(open.world);
    let (keys, max_z) = {
        let w = ws.world.as_ref().unwrap();
        let mut k: Vec<(i32, i32)> = w.chunk_map.keys().copied().collect();
        k.sort_unstable();
        (k, (w.num_bands * 16) as i32 - 1)
    };
    let (z0, z1) = ((max_z / 4).max(1), (max_z / 4 + 40).min(max_z));
    let hash = |x: i32, y: i32, z: i32| ((x.wrapping_mul(73_856_093) ^ y.wrapping_mul(19_349_663) ^ z.wrapping_mul(83_492_791)) as u32 >> 7) % 23;
    let region_edit = |ws: &mut WorldState, cx: i32, cy: i32, n: i32, salt: u32| -> Duration {
        let (mx, my) = { let w = ws.world.as_ref().unwrap(); (w.min_x, w.min_y) };
        let (x0, y0) = ((cx - mx) * 16, (cy - my) * 16);
        let (x1, y1) = (x0 + n * 16 - 1, y0 + n * 16 - 1);
        let t = std::time::Instant::now();
        with_edit(ws, "bench", (x0, y0, x1, y1), |w| {
            for x in x0..=x1 {
                for y in y0..=y1 {
                    for z in z0..=z1 {
                        let h = hash(x, y, z) + salt;
                        if h % 3 != 0 {
                            set_block_abs(w, x, y, z, 1 + (h % 40) as u8, (h % 7) as u8);
                        }
                    }
                }
            }
            Ok(())
        })
        .expect("edit");
        t.elapsed()
    };
    emod_native::SPILL_LOG.with(|l| l.borrow_mut().clear());
    let mut edits = 0usize;
    let mut edit_time = Duration::ZERO;
    let mut peak_resident = 0usize;
    let mut i = 0usize;
    while emod_native::SPILL_LOG.with(|l| l.borrow().len()) < 30 && edits < 5000 {
        let (cx, cy) = keys[(i * 7919) % keys.len()];
        i += 1;
        edit_time += region_edit(&mut ws, cx, cy, 8, edits as u32);
        edits += 1;
        peak_resident = peak_resident.max(arena_of(ws.world.as_ref().unwrap()).resident());
    }
    let safe: Vec<emod_native::SpillOutcome> = emod_native::SPILL_LOG.with(|l| l.borrow_mut().drain(..).collect());
    // One ⌘A-sized edit: 64 × 64 chunks (or the world), which pins far more than the cap.
    let (cx, cy) = keys[0];
    let big = region_edit(&mut ws, cx, cy, 64, 99);
    let mid: Vec<emod_native::SpillOutcome> = emod_native::SPILL_LOG.with(|l| l.borrow_mut().drain(..).collect());
    let s = arena_of(ws.world.as_ref().unwrap()).stats();
    let session_len = std::fs::metadata(ws.world.as_ref().unwrap().native.as_ref().unwrap().path()).map(|m| m.len()).unwrap_or(0);

    let report = |name: &str, v: &[emod_native::SpillOutcome]| {
        if v.is_empty() {
            eprintln!("[BENCH] {name}: no spills");
            return;
        }
        let mut t: Vec<u64> = v.iter().map(|o| o.total_us()).collect();
        t.sort_unstable();
        let pct = |p: f64| t[((t.len() as f64 - 1.0) * p).round() as usize] as f64 / 1000.0;
        let avg = |f: fn(&emod_native::SpillOutcome) -> u64| v.iter().map(f).sum::<u64>() as f64 / v.len() as f64 / 1000.0;
        eprintln!(
            "[BENCH] {name}: n={}  p50={:.1} ms  p95={:.1} ms  max={:.1} ms  | avg encode={:.1} ms  append+fsync={:.1} ms  remap+reindex={:.1} ms  | avg columns={:.0}  avg appended={:.1} MB",
            v.len(), pct(0.5), pct(0.95), pct(1.0), avg(|o| o.encode_us), avg(|o| o.commit_us), avg(|o| o.remap_us),
            v.iter().map(|o| o.columns).sum::<usize>() as f64 / v.len() as f64,
            v.iter().map(|o| o.appended).sum::<u64>() as f64 / v.len() as f64 / (1 << 20) as f64,
        );
    };
    eprintln!(
        "[BENCH] world: {} columns, cap {} MB, {} region edits ({:.0} ms avg, spills included), peak resident {} MB",
        keys.len(), cap >> 20, edits, edit_time.as_secs_f64() * 1000.0 / edits as f64, peak_resident >> 20
    );
    report("safe-point spills (pinned > cap/2)", &safe);
    report("mid-edit spills (one 64×64-chunk edit)", &mid);
    eprintln!(
        "[BENCH] big edit {:.0} ms; after it: resident {} MB, pinned {} MB, spills {}, evictions {}; session file {} MB",
        big.as_secs_f64() * 1000.0, s.resident >> 20, s.pinned >> 20, s.spills, s.evictions, session_len >> 20
    );
}

/// 37.N4c: Save a Copy from a native session exports the session file's committed state: unsaved
/// edits (spilled first) are in the `.eden`, the session stays on its `.emod` with its dirty
/// state untouched, and the copy opens as the same world.
#[test]
fn save_a_copy_exports_the_edited_session() {
    let tmp = Tmp::new("copy");
    let emod = synth_emod(&tmp, 4, 3);
    let dir = tmp.path("sessions");
    let state: AppState = RwLock::new(WorldState::new());
    load_world_dir(emod.to_str().unwrap().to_string(), &state, None, Some(&dir), true).expect("native load");
    {
        let mut ws = write_ws(&state);
        with_edit(&mut ws, "test", (0, 0, 1, 1), |w| {
            set_block_abs(w, 1, 1, 200, 7, 0);
            Ok(())
        })
        .unwrap();
    }
    let dirty_before = read_ws(&state).dirty[Horizon::Disk].chunks.len();
    assert!(dirty_before > 0);
    let src = emod_native::prepare_copy(&state).expect("prepare");
    assert!(src.total_len >= src.occupied_len && src.occupied_len > 0);
    let out = tmp.path("copy.eden");
    emod_native::export_copy(&src, &out, None).expect("export");
    assert_eq!(std::fs::metadata(&out).unwrap().len(), src.total_len, "preflight = written size");
    {
        let ws = read_ws(&state);
        assert!(ws.is_native() && ws.emod.as_ref().is_some_and(|s| s.path == emod), "still editing the .emod");
        assert_eq!(ws.dirty[Horizon::Disk].chunks.len(), dirty_before, "a copy discharges nothing");
    }
    // The copy is a plain .eden holding the edit and the rest of the world.
    let copy: AppState = RwLock::new(WorldState::new());
    load_world_dir(out.to_str().unwrap().to_string(), &copy, None, Some(&tmp.path("sessions2")), false).expect("copy opens");
    let live = read_ws(&state);
    let cw = read_ws(&copy);
    assert_eq!(read_block_abs(cw.world.as_ref().unwrap(), 1, 1, 200), 7, "the unsaved edit is in the copy");
    assert_eq!(read_block_abs(cw.world.as_ref().unwrap(), 2, 1, 5), read_block_abs(live.world.as_ref().unwrap(), 2, 1, 5));
    // A second copy with no edits in between is identical (the export is deterministic).
    drop((live, cw));
    // The `.eden` copy opened as a staged world: its temp (`temp_world_path`, outside `tmp`) is ours to delete.
    let staged = read_ws(&copy).temp_path.clone();
    drop(copy);
    if let Some(t) = staged { let _ = std::fs::remove_file(t); }
    let src2 = emod_native::prepare_copy(&state).unwrap();
    let out2 = tmp.path("copy2.eden");
    emod_native::export_copy(&src2, &out2, None).unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), std::fs::read(&out2).unwrap());
    // Mapped worlds have nothing to copy this way.
    let mapped: AppState = RwLock::new(WorldState::new());
    write_ws(&mapped).world = Some(mapped_world_from(make_test_world()));
    assert!(emod_native::prepare_copy(&mapped).is_err());
}
