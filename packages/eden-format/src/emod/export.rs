//! The **own-format** export `.emod` → `.eden` (spec § Export to `.eden`; `emod.py export`).
//!
//! Columns go in ascending ord, the *i*-th at `192 + i × stride`, full stride; then the creature
//! block, one directory row per live column (`PROVENANCE`'s source row order first, then the rest
//! in ord order) and the sign trailer. `directory_offset` (header bytes 32..39) is recomputed, and a
//! live `GENERATOR` is mirrored into the header's `reserved[]` @152 as `EMG1`. When
//! `PROVENANCE.flags` = 0 and nothing was saved since conversion, the output is byte-identical to
//! the source `.eden`.
//!
//! **Only addressable columns are exported** (`exported_columns`, audit A-1): a live column whose
//! key fails Eden's `twoToOne` gate gets no slot and no directory row, and is noted as damage.
//!
//! The other three targets (Legacy64z / NewDawn256z / NewFormat256z) are ROADMAP-EDIT 26.3, which
//! is deferred; VuencEdit only needs this one to open an `.emod` (26.4).
//!
//! **Sparse output** ([`ExportOptions::sparse`]): the file is sized with `set_len` and only the
//! occupied bands are written, so absent bands stay holes that read as zeros. That is what lets
//! VuencEdit stage an `.emod` without writing the nominal `.eden` size (a 1 MB `.emod` can be a
//! 266 MB `.eden`). The bytes read back are identical either way.

use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::Path;

use super::container::*;
use super::fsutil::write_all_at;
use super::index::ColumnIndex;
use super::store::{ColumnInfo, ReadStatus, Result, Store};
use super::Error;

/// Header offset of the `GENERATOR` mirror (`EMG1` + 28-byte record + CRC-32 = 36 of `reserved[]`'s 40 B).
pub const GEN_MIRROR_OFF: usize = 152;
pub const GEN_MIRROR_MAGIC: [u8; 4] = *b"EMG1";
/// `directory_offset` inside the 192-byte `.eden` header.
const DIR_OFF_FIELD: usize = 32;

#[derive(Clone, Copy, Debug, Default)]
pub struct ExportOptions {
    /// Write only occupied bands into a pre-sized file (holes for the rest). See the module doc.
    pub sparse: bool,
    /// `fsync` the output before returning (a user-visible export wants it; a private temp doesn't).
    pub fsync: bool,
}

/// The exact sizes an own-format export will produce (spec step 1, "Pre-flight, exact").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preflight {
    /// `192 + n × stride + creature bytes + 16 × n + trailer bytes`.
    pub total_len: u64,
    /// Bytes a sparse export actually writes: the header, every *occupied* band, the creatures, the
    /// directory and the trailer. What a free-space check should ask for.
    pub occupied_len: u64,
    pub columns: u32,
}

/// What an export wrote, for the caller that then maps the output (VuencEdit's `EmodSession`).
#[derive(Clone, Debug)]
pub struct OwnExport {
    pub preflight: Preflight,
    /// Live columns in slot order (= ascending ord): `(x, z, ord)`. Slot *i* sits at
    /// `192 + i × stride` in the output.
    pub slots: Vec<(i32, i32, u32)>,
    /// `PROVENANCE`'s source directory row order, when the store has a readable one.
    pub prov_dir_order: Option<Vec<(i32, i32)>>,
    /// `PROVENANCE.flags` (0 ⇔ a fresh conversion exports byte-identical to its source).
    pub prov_flags: Option<u32>,
    /// The live `GENERATOR` record, raw (never interpreted here), when it reads and is 28 bytes.
    pub generator: Option<[u8; GENERATOR_LEN]>,
    /// The `GENERATOR` record as `generator::resolve` wants it: `None` = the store has none;
    /// `Some(bytes)` = it has one, `bytes` empty when it doesn't read (Emod: void, not "absent").
    pub generator_record: Option<Vec<u8>>,
    /// Columns that read as air because no version decodes (spec: damage; never marked modified).
    pub air_columns: Vec<(i32, i32)>,
    /// Columns served by an earlier version because the newest doesn't decode (damage).
    pub fallback_columns: Vec<(i32, i32)>,
    /// Damage the export worked around: one line per live column it left out
    /// (`exported_columns`). Empty for a file that obeys the spec.
    pub notes: Vec<String>,
}

/// The parts of `PROVENANCE` the exporter needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProvenanceInfo {
    pub flags: u32,
    pub source_name: String,
    pub dir_order: Vec<(i32, i32)>,
}

/// Parses a `PROVENANCE` payload (spec § PROVENANCE). `None` if it is malformed.
pub fn parse_provenance(p: &[u8]) -> Option<ProvenanceInfo> {
    // u32 prov_version, u32 flags, u64 size, i64 mtime, [u8;32] hash, u32 version, u32 rows, u64 dead, u32 slots
    const FIXED: usize = 4 + 4 + 8 + 8 + 32 + 4 + 4 + 8 + 4;
    let take = |o: &mut usize, n: usize| -> Option<&[u8]> {
        let s = p.get(*o..o.checked_add(n)?)?;
        *o += n;
        Some(s)
    };
    let mut o = 0usize;
    let fixed = take(&mut o, FIXED)?;
    if rd32(fixed) != 1 {
        return None;
    }
    let flags = rd32(&fixed[4..]);
    let nl = rd32(take(&mut o, 4)?) as usize;
    let source_name = String::from_utf8_lossy(take(&mut o, nl)?).into_owned();
    let ns = rd32(take(&mut o, 4)?) as usize;
    take(&mut o, ns.checked_mul(12)?)?;
    let nd = rd32(take(&mut o, 4)?) as usize;
    let rows = take(&mut o, nd.checked_mul(8)?)?;
    if o != p.len() {
        return None;
    }
    let dir_order = rows.chunks_exact(8).map(|r| (rd32(r) as i32, rd32(&r[4..]) as i32)).collect();
    Some(ProvenanceInfo { flags, source_name, dir_order })
}

/// The 36-byte `.eden` mirror of a `GENERATOR` record: `"EMG1"` + record + CRC-32 of those 32 B.
pub fn generator_mirror(g: &[u8; GENERATOR_LEN]) -> [u8; 36] {
    let mut b = [0u8; 36];
    b[..4].copy_from_slice(&GEN_MIRROR_MAGIC);
    b[4..32].copy_from_slice(g);
    let crc = crc32(&b[..32]);
    b[32..].copy_from_slice(&crc.to_le_bytes());
    b
}

fn singleton(store: &mut Store, t: RecordType, what: &str) -> Result<Option<Vec<u8>>> {
    match store.read_record(t)? {
        (ReadStatus::Ok | ReadStatus::Fallback, v) => Ok(Some(v)),
        (ReadStatus::Absent, _) => Ok(None),
        (ReadStatus::AirDamaged, _) => Err(Error::Damaged(format!("{what} does not decode"))),
    }
}

/// `SIGN_TRAILER`, or empty when absent or undecodable (the store logs the damage; I/O errors still fail).
fn trailer_or_empty(store: &mut Store) -> Result<Vec<u8>> {
    Ok(store.read_record(RecordType::SignTrailer)?.1)
}

/// The live columns an export lays out, still in ord order: those whose key Eden can address
/// ([`addressable`]: `0 ≤ x, z < 32768`, not `(0, 0)`). The spec makes that an invariant of every
/// live column, but the store only enforces it on write, so a damaged or crafted file can still
/// hold another key. The engine's `twoToOne` drops such a column on load, so it is unreachable
/// in-game. VuencEdit's directory reader (`parse_world_bytes`) drops its row too (and keeps `(0, 0)`,
/// which can't reach it from here). Exporting it anyway gives the image a slot and a row the
/// reader discards, so anything anchored on the reader's chunk count (the creature block) lands
/// one stride short, and a bad last row is read as trailer (audit A-1). So it is left out, with one
/// note each; the store keeps the record, and `verify` reports it.
///
/// [`own_eager`], [`export_own`] and [`preflight_own`] all go through here, so the lazy native
/// layout and the export can't disagree.
fn exported_columns(cols: impl IntoIterator<Item = ColumnInfo>, notes: &mut Vec<String>) -> Vec<ColumnInfo> {
    cols.into_iter()
        .filter(|c| {
            let ok = addressable(c.x, c.z);
            if !ok {
                notes.push(format!("column ({},{}) has a key Eden can't address, so it is left out of the world", c.x, c.z));
            }
            ok
        })
        .collect()
}

/// The exact pre-flight of an own-format export, without decoding any column.
pub fn preflight_own(store: &mut Store) -> Result<Preflight> {
    let creatures = singleton(store, RecordType::Creatures, "CREATURES")?.map_or(0, |c| c.len()) as u64;
    // A damaged trailer degrades to empty (`read_record` already logged the damage).
    let trailer = trailer_or_empty(store)?.len() as u64;
    let cols = exported_columns(store.columns(), &mut Vec::new());
    let n = cols.len() as u64;
    let stride = store.column_len() as u64;
    let fixed = EDEN_HEADER_LEN as u64 + creatures + n * EDEN_DIR_ROW as u64 + trailer;
    let bands: u64 = cols.iter().map(|c| c.mask.count_ones() as u64).sum();
    Ok(Preflight { total_len: fixed + n * stride, occupied_len: fixed + bands * BAND as u64, columns: n as u32 })
}

/// The export's header: `WORLD_HEADER` with `directory_offset` recomputed and a live `GENERATOR`
/// mirrored into `reserved[]` (see the module doc). Shared by [`export_own`] and [`own_eager`], so
/// the two can't drift.
fn export_header(mut hdr: [u8; EDEN_HEADER_LEN], dir_off: u64, generator: Option<&[u8; GENERATOR_LEN]>) -> [u8; EDEN_HEADER_LEN] {
    hdr[DIR_OFF_FIELD..DIR_OFF_FIELD + 8].copy_from_slice(&dir_off.to_le_bytes());
    if let Some(g) = generator {
        hdr[GEN_MIRROR_OFF..GEN_MIRROR_OFF + 36].copy_from_slice(&generator_mirror(g));
        hdr[GEN_MIRROR_OFF + 36..EDEN_HEADER_LEN].fill(0);
    }
    hdr
}

/// The export's directory: `PROVENANCE`'s live keys in source row order, then the rest in ord
/// order, each row `x, z, slot offset`. `keys` are the live columns in ord order (slot *i* at
/// `192 + i × stride`).
fn export_directory(keys: &[(i32, i32)], stride: u64, prov: Option<&ProvenanceInfo>) -> Vec<u8> {
    let slot_of: std::collections::HashMap<(i32, i32), u64> =
        keys.iter().enumerate().map(|(i, &k)| (k, EDEN_HEADER_LEN as u64 + i as u64 * stride)).collect();
    let mut rows: Vec<(i32, i32)> = Vec::with_capacity(keys.len());
    let mut seen = std::collections::HashSet::with_capacity(keys.len());
    for &k in prov.map_or(&[][..], |p| &p.dir_order[..]) {
        if slot_of.contains_key(&k) && seen.insert(k) {
            rows.push(k);
        }
    }
    rows.extend(keys.iter().copied().filter(|k| !seen.contains(k)));
    let mut dir = Vec::with_capacity(rows.len() * EDEN_DIR_ROW);
    for (x, z) in &rows {
        dir.extend_from_slice(&x.to_le_bytes());
        dir.extend_from_slice(&z.to_le_bytes());
        dir.extend_from_slice(&slot_of[&(*x, *z)].to_le_bytes());
    }
    dir
}

/// Everything an own-format export holds **outside the column slots**, built from a
/// [`ColumnIndex`] and the bytes of the file it indexes (no `Store`, no I/O): what VuencEdit's
/// lazy native open puts in the arena's eager regions (ROADMAP-EDIT 37.N2c). Byte for byte what
/// [`export_own`] writes for the same state (the `arena_layout_matches_export` test).
#[derive(Clone, Debug)]
pub struct OwnEager {
    /// The export's 192-byte header (`directory_offset` and the `GENERATOR` mirror fixed up).
    pub header: [u8; EDEN_HEADER_LEN],
    /// Live columns in slot order (= ascending ord): `(x, z, ord)`.
    pub slots: Vec<(i32, i32, u32)>,
    /// What follows the last slot: creatures, directory, sign trailer.
    pub tail: Vec<u8>,
    pub preflight: Preflight,
    pub prov_dir_order: Option<Vec<(i32, i32)>>,
    pub prov_flags: Option<u32>,
    pub generator: Option<[u8; GENERATOR_LEN]>,
    /// Damage found while reading the singleton records (a newest version that didn't decode, an
    /// undecodable trailer). The store reports the same cases through its damage list.
    pub notes: Vec<String>,
}

/// Builds the [`OwnEager`] regions from `index` + `file` (the bytes the index was built from). An
/// unreadable `WORLD_HEADER` or `CREATURES` refuses, as in [`export_own`]; a trailer that doesn't
/// decode degrades to none (noted).
pub fn own_eager(index: &ColumnIndex, file: &[u8], codecs: &mut Codecs) -> Result<OwnEager> {
    let mut notes = Vec::new();
    let mut single = |t: RecordType, what: &str, notes: &mut Vec<String>| -> Result<Option<Vec<u8>>> {
        match index.read_record(file, t, codecs) {
            (ReadStatus::Ok, v) => Ok(Some(v)),
            (ReadStatus::Fallback, v) => {
                notes.push(format!("{what}: the newest version does not decode; an older one is used"));
                Ok(Some(v))
            }
            (ReadStatus::Absent, _) => Ok(None),
            (ReadStatus::AirDamaged, _) => Err(Error::Damaged(format!("{what} does not decode"))),
        }
    };
    let header = single(RecordType::WorldHeader, "WORLD_HEADER", &mut notes)?
        .ok_or_else(|| Error::Damaged("no WORLD_HEADER".into()))?;
    let header: [u8; EDEN_HEADER_LEN] = header
        .as_slice()
        .try_into()
        .map_err(|_| Error::Damaged(format!("WORLD_HEADER is {} bytes, not 192", header.len())))?;
    let creatures = single(RecordType::Creatures, "CREATURES", &mut notes)?
        .ok_or_else(|| Error::Damaged("no CREATURES".into()))?;
    let trailer = match single(RecordType::SignTrailer, "SIGN_TRAILER", &mut notes) {
        Ok(t) => t.unwrap_or_default(),
        Err(_) => {
            notes.push("SIGN_TRAILER does not decode; the world has no signs or command blocks".into());
            Vec::new()
        }
    };
    let prov = single(RecordType::Provenance, "PROVENANCE", &mut Vec::new()).ok().flatten().and_then(|p| parse_provenance(&p));
    let generator: Option<[u8; GENERATOR_LEN]> =
        single(RecordType::Generator, "GENERATOR", &mut Vec::new()).ok().flatten().and_then(|g| g.as_slice().try_into().ok());

    let cols = exported_columns(index.columns(), &mut notes);
    let n = cols.len() as u64;
    let stride = index.column_len() as u64;
    let dir_off = EDEN_HEADER_LEN as u64 + n * stride + creatures.len() as u64;
    let total = dir_off + n * EDEN_DIR_ROW as u64 + trailer.len() as u64;
    let occupied_bands: u64 = cols.iter().map(|c| c.mask.count_ones() as u64).sum();
    let preflight = Preflight { total_len: total, occupied_len: total - n * stride + occupied_bands * BAND as u64, columns: n as u32 };

    let keys: Vec<(i32, i32)> = cols.iter().map(|c| (c.x, c.z)).collect();
    let dir = export_directory(&keys, stride, prov.as_ref());
    let mut tail = Vec::with_capacity(creatures.len() + dir.len() + trailer.len());
    tail.extend_from_slice(&creatures);
    tail.extend_from_slice(&dir);
    tail.extend_from_slice(&trailer);
    Ok(OwnEager {
        header: export_header(header, dir_off, generator.as_ref()),
        slots: cols.iter().map(|c| (c.x, c.z, c.ord)).collect(),
        tail,
        preflight,
        prov_dir_order: prov.as_ref().map(|p| p.dir_order.clone()),
        prov_flags: prov.as_ref().map(|p| p.flags),
        generator,
        notes,
    })
}

fn cancelled() -> Error {
    Error::Io(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"))
}

/// Exports the store's live state to `out` as an own-format `.eden` (see the module doc). `out` is
/// created or truncated. A damaged store exports what decodes (a column with no decodable version
/// is air), as `emod.py export --force` does; an unreadable `WORLD_HEADER` or `CREATURES` refuses.
/// On any error the partial `out` is removed.
pub fn export_own(store: &mut Store, out: &Path, opts: ExportOptions) -> Result<OwnExport> {
    export_own_with(store, out, opts, &mut |_, _| true)
}

/// [`export_own`] with a progress hook: `tick(columns_done, columns_total)` runs after every
/// column, and returning `false` cancels (an `Io` error of kind `Interrupted`, message
/// `"Cancelled"`, which the app maps to its cancel string). The partial `out` is removed.
pub fn export_own_with(
    store: &mut Store, out: &Path, opts: ExportOptions, tick: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<OwnExport> {
    let r = export_own_inner(store, out, opts, tick);
    if r.is_err() {
        let _ = fs::remove_file(out);
    }
    r
}

fn export_own_inner(
    store: &mut Store, out: &Path, opts: ExportOptions, tick: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<OwnExport> {
    let header = singleton(store, RecordType::WorldHeader, "WORLD_HEADER")?
        .ok_or_else(|| Error::Damaged("no WORLD_HEADER".into()))?;
    if header.len() != EDEN_HEADER_LEN {
        return Err(Error::Damaged(format!("WORLD_HEADER is {} bytes, not 192", header.len())));
    }
    let creatures = singleton(store, RecordType::Creatures, "CREATURES")?
        .ok_or_else(|| Error::Damaged("no CREATURES".into()))?;
    let trailer = trailer_or_empty(store)?;
    // A malformed PROVENANCE only costs the row order (rows then follow ord order).
    let prov = singleton(store, RecordType::Provenance, "PROVENANCE").ok().flatten().and_then(|p| parse_provenance(&p));
    let generator_record: Option<Vec<u8>> = match store.read_record(RecordType::Generator) {
        Ok((ReadStatus::Absent, _)) => None,
        Ok((ReadStatus::AirDamaged, _)) | Err(_) => Some(Vec::new()),
        Ok((_, g)) => Some(g),
    };
    let generator: Option<[u8; GENERATOR_LEN]> = generator_record.as_deref().and_then(|g| g.try_into().ok());

    let mut notes = Vec::new();
    let cols = exported_columns(store.columns(), &mut notes); // ord order
    let n = cols.len() as u64;
    let stride = store.column_len() as u64;
    let bands = store.bands() as usize;
    let dir_off = EDEN_HEADER_LEN as u64 + n * stride + creatures.len() as u64;
    let total = dir_off + n * EDEN_DIR_ROW as u64 + trailer.len() as u64;
    let occupied_bands: u64 = cols.iter().map(|c| c.mask.count_ones() as u64).sum();
    let preflight = Preflight {
        total_len: total,
        occupied_len: total - n * stride + occupied_bands * BAND as u64,
        columns: n as u32,
    };

    let hdr = export_header(header.as_slice().try_into().expect("length checked above"), dir_off, generator.as_ref());

    // Directory rows: PROVENANCE's live keys in source row order, then the rest in ord order.
    let keys: Vec<(i32, i32)> = cols.iter().map(|c| (c.x, c.z)).collect();
    let dir = export_directory(&keys, stride, prov.as_ref());

    let file = File::create(out)?;
    let mut col = vec![0u8; stride as usize];
    let mut air_columns = Vec::new();
    let mut fallback_columns = Vec::new();
    let mut read = |store: &mut Store, x: i32, z: i32, col: &mut [u8]| -> Result<u16> {
        let (st, mask) = store.read_column(x, z, col)?;
        match st {
            ReadStatus::AirDamaged => air_columns.push((x, z)),
            ReadStatus::Fallback => fallback_columns.push((x, z)),
            _ => {}
        }
        Ok(mask)
    };
    if opts.sparse {
        file.set_len(total)?;
        write_all_at(&file, 0, &hdr)?;
        for (i, c) in cols.iter().enumerate() {
            let mask = read(store, c.x, c.z, &mut col)?;
            let base = EDEN_HEADER_LEN as u64 + i as u64 * stride;
            for b in (0..bands).filter(|b| mask >> b & 1 != 0) {
                write_all_at(&file, base + (b * BAND) as u64, &col[b * BAND..(b + 1) * BAND])?;
            }
            if !tick(i as u64 + 1, n) {
                return Err(cancelled());
            }
        }
        write_all_at(&file, n * stride + EDEN_HEADER_LEN as u64, &creatures)?;
        write_all_at(&file, dir_off, &dir)?;
        write_all_at(&file, dir_off + dir.len() as u64, &trailer)?;
    } else {
        let mut w = BufWriter::with_capacity(1 << 20, &file);
        w.write_all(&hdr)?;
        for (i, c) in cols.iter().enumerate() {
            read(store, c.x, c.z, &mut col)?;
            w.write_all(&col)?;
            if !tick(i as u64 + 1, n) {
                return Err(cancelled());
            }
        }
        w.write_all(&creatures)?;
        w.write_all(&dir)?;
        w.write_all(&trailer)?;
        w.flush().map_err(io::Error::from)?;
    }
    if opts.fsync {
        file.sync_all()?;
    }
    let written = file.metadata()?.len();
    if written != total {
        return Err(Error::Invalid(format!("export wrote {written} B, pre-flight said {total} B")));
    }
    Ok(OwnExport {
        preflight,
        slots: cols.iter().map(|c| (c.x, c.z, c.ord)).collect(),
        prov_dir_order: prov.as_ref().map(|p| p.dir_order.clone()),
        prov_flags: prov.as_ref().map(|p| p.flags),
        generator,
        generator_record,
        air_columns,
        fallback_columns,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A scratch dir, removed on drop.
    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A 4-band column with terrain in band 0 only, every byte `v`.
    fn column(v: u8) -> Vec<u8> {
        let mut c = vec![0u8; 4 * BAND];
        c[..BAND / 2].fill(v);
        c
    }

    /// A 4-band store: three addressable columns `(10..=12, 5)`, a trailer and creatures, plus (when
    /// `bad`) four live columns Eden can't address, interleaved so they take ords before, between
    /// and after the good ones. Built with the test-only writer (raw `append_record`, no key gate).
    fn build(path: &Path, bad: bool) {
        let mut s = Store::create(path, 4, 1).unwrap();
        let mut hdr = vec![0u8; EDEN_HEADER_LEN];
        hdr[40..42].copy_from_slice(b"a1");
        hdr[92..96].copy_from_slice(&4i32.to_le_bytes());
        s.begin_batch();
        s.put_record(RecordType::WorldHeader, &hdr).unwrap();
        s.put_record(RecordType::Creatures, &[0u8; 3 * 60]).unwrap();
        s.put_record(RecordType::SignTrailer, &[0xFFu8; 32]).unwrap();
        for (i, (x, k)) in [(10, (0, 0)), (11, (40000, 2)), (12, (-1, 7))].into_iter().enumerate() {
            if bad {
                s.put_column_unaddressable(k.0, k.1, &column(9)).unwrap();
            }
            s.put_column(x, 5, &column(1 + i as u8)).unwrap();
        }
        if bad {
            s.put_column_unaddressable(40001, 3, &column(9)).unwrap();
        }
        s.commit().unwrap();
    }

    /// 45.4 (audit A-1): a store can hold a live column whose key Eden can't address (the gate is
    /// enforced on write only). The export leaves every such column out (`(0, 0)`, past 15 bits,
    /// negative), with one note each, and `own_eager` and `export_own` agree: the same slots,
    /// header, creatures + directory + trailer and preflight, and byte for byte the export of the
    /// store without those columns. The store keeps the records (`verify` still reports them).
    #[test]
    fn unaddressable_columns_are_left_out_of_both_exports() {
        let dir = Tmp(std::env::temp_dir().join(format!("eden-format-a1-{}", std::process::id())));
        let _ = fs::remove_dir_all(&dir.0);
        fs::create_dir_all(&dir.0).unwrap();
        let (bad, clean) = (dir.0.join("bad.emod"), dir.0.join("clean.emod"));
        build(&bad, true);
        build(&clean, false);

        let file = fs::read(&bad).unwrap();
        let mut s = Store::open(&bad).unwrap();
        assert_eq!(s.columns().len(), 7, "the store keeps every live key");
        let idx = s.column_index();
        let out = dir.0.join("bad.eden");
        let exp = export_own(&mut s, &out, ExportOptions::default()).unwrap();
        let eden = fs::read(&out).unwrap();
        let e = own_eager(&idx, &file, &mut Codecs::new()).unwrap();
        let keys: Vec<(i32, i32)> = exp.slots.iter().map(|&(x, z, _)| (x, z)).collect();
        assert_eq!(keys, [(10, 5), (11, 5), (12, 5)], "only the addressable columns get slots");
        assert_eq!(e.slots, exp.slots);
        assert_eq!(e.preflight, exp.preflight);
        assert_eq!(preflight_own(&mut s).unwrap(), exp.preflight, "the preflight counts the same columns");
        assert_eq!(exp.preflight.columns, 3);
        let tail_start = EDEN_HEADER_LEN + exp.slots.len() * idx.column_len();
        assert_eq!(e.header[..], eden[..EDEN_HEADER_LEN]);
        assert_eq!(e.tail, eden[tail_start..], "creatures + directory + trailer");
        for n in [&e.notes, &exp.notes] {
            assert_eq!(n.len(), 4, "{n:?}");
            for k in ["(0,0)", "(40000,2)", "(-1,7)", "(40001,3)"] {
                assert!(n.iter().any(|m| m.contains(k)), "{k} noted: {n:?}");
            }
        }

        let mut c = Store::open(&clean).unwrap();
        let cout = dir.0.join("clean.eden");
        let cexp = export_own(&mut c, &cout, ExportOptions::default()).unwrap();
        assert!(cexp.notes.is_empty());
        assert!(eden == fs::read(&cout).unwrap(), "the export is the clean store's, byte for byte");

        let errs = s.verify().unwrap();
        assert_eq!(errs.iter().filter(|m| m.contains("unaddressable")).count(), 4, "{errs:?}");
    }
}
