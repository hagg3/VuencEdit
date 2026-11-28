//! [`ColumnIndex`]: an owned, immutable snapshot of a [`Store`](super::Store)'s live state, and
//! [`ColumnIndex::decode_sparse`], the pure, `&self` column decode that works from the file's bytes
//! (an `Mmap` of a snapshot) instead of from a `File` + `&mut Store`.
//!
//! This is the `eden-format` half of VuencEdit's lazy `.emod` open (`emod-native-plan` §3.7,
//! ROADMAP-EDIT 37.N2a): the column arena decodes a column the first time anything touches it,
//! from any thread, so the decode can't go through `Store` (one owner, `&mut self`, positioned
//! reads). `Store` itself is unchanged; this module only adds a second way to read what its scan
//! already found, and `read_column` stays the reference the tests compare against.
//!
//! Everything here follows the file's offsets as `u64` and bounds-checks every record against the
//! slice it is given, so a hostile or short snapshot reads as "does not decode", never a panic.

use std::collections::HashMap;

use super::container::{crc32, crc32_update, decoded_max, rd16, rd32, Codec, Codecs, RecordType, BAND, RECORD_HEADER_LEN, TAG};
use super::store::{ColumnInfo, EncodedColumn, ReadStatus};

/// One applied version of a column or singleton record: where its payload sits and how to decode
/// it. Plain data, copied out of the store's scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Version {
    /// File offset of the **record header** (the payload starts [`RECORD_HEADER_LEN`] later).
    pub off: u64,
    /// Stored payload length.
    pub plen: u32,
    /// The record's `aux` field: a COLUMN's ord, a singleton's decoded length.
    pub aux: u32,
    /// COLUMN `band_mask` (0 for a singleton).
    pub mask: u16,
    /// Codec byte (0 raw, 1 zstd, 2 zlib; anything else never decodes).
    pub codec: u8,
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    x: i32,
    z: i32,
    ord: u32,
    /// `versions[first .. first + len]`, newest → oldest.
    first: u32,
    len: u32,
}

/// The live state of an `.emod`, owned and cheap to `Arc`: per live column its ord and version
/// chain (newest → oldest), and the version chain of each singleton record type.
///
/// Built by [`Store::column_index`](super::Store::column_index); `Send + Sync`, never mutated
/// afterwards. It holds **no** file bytes: pair it with the bytes of the same file the store
/// scanned (the snapshot) when decoding.
#[derive(Clone, Debug)]
pub struct ColumnIndex {
    bands: u16,
    /// Live columns in ord order (ties, never present in a valid file, by key).
    slots: Vec<Slot>,
    by_key: HashMap<(i32, i32), u32>,
    /// All chains, back to back.
    versions: Vec<Version>,
    /// Per record type byte: `(first, len)` into `versions`; `len == 0` = no such record.
    singles: [(u32, u32); 256],
}

impl ColumnIndex {
    pub(crate) fn new(bands: u16) -> ColumnIndex {
        ColumnIndex { bands, slots: Vec::new(), by_key: HashMap::new(), versions: Vec::new(), singles: [(0, 0); 256] }
    }

    /// Appends a column. Callers push in ord order.
    pub(crate) fn push_column(&mut self, x: i32, z: i32, ord: u32, chain: &[Version]) {
        let first = self.versions.len() as u32;
        self.versions.extend_from_slice(chain);
        self.by_key.insert((x, z), self.slots.len() as u32);
        self.slots.push(Slot { x, z, ord, first, len: chain.len() as u32 });
    }

    pub(crate) fn set_single(&mut self, rtype: u8, chain: &[Version]) {
        let first = self.versions.len() as u32;
        self.versions.extend_from_slice(chain);
        self.singles[rtype as usize] = (first, chain.len() as u32);
    }

    fn chain(&self, first: u32, len: u32) -> &[Version] {
        &self.versions[first as usize..(first + len) as usize]
    }

    pub fn bands(&self) -> u16 {
        self.bands
    }

    /// Bytes of one full column (`bands × 8,192`).
    pub fn column_len(&self) -> usize {
        self.bands as usize * BAND
    }

    pub fn column_count(&self) -> usize {
        self.slots.len()
    }

    fn info(&self, s: &Slot) -> ColumnInfo {
        let newest = self.versions[s.first as usize];
        ColumnInfo { x: s.x, z: s.z, ord: s.ord, mask: newest.mask }
    }

    /// Every live column in ord order, with the newest version's mask (what `Store::columns`
    /// returns, so the two can be compared directly).
    pub fn columns(&self) -> impl ExactSizeIterator<Item = ColumnInfo> + '_ {
        self.slots.iter().map(|s| self.info(s))
    }

    pub fn get(&self, x: i32, z: i32) -> Option<ColumnInfo> {
        self.by_key.get(&(x, z)).map(|&i| self.info(&self.slots[i as usize]))
    }

    /// The column's versions, newest → oldest (empty if absent). `chain[0].mask` is the mask the
    /// column has when its newest version decodes, with no decode.
    pub fn versions(&self, x: i32, z: i32) -> &[Version] {
        match self.by_key.get(&(x, z)) {
            Some(&i) => {
                let s = &self.slots[i as usize];
                self.chain(s.first, s.len)
            }
            None => &[],
        }
    }

    pub fn has_record(&self, t: RecordType) -> bool {
        self.singles[t as usize].1 != 0
    }

    /// Decodes column `(x, z)` from `file` (the snapshot's bytes) and hands each **set** band to
    /// `put_band(band index, 8,192 bytes)`. Returns the status and the mask of the version used,
    /// exactly as [`Store::read_column`](super::Store::read_column) does, with the same fallback
    /// chain: the newest version that decodes (strictly: see `Codecs::decode`) and whose mask fits
    /// the world's bands; an older one if the newest doesn't ([`ReadStatus::Fallback`]); else
    /// [`ReadStatus::AirDamaged`] — and then **no band is put**, the caller must leave the column
    /// as air and must not mark it modified. [`ReadStatus::Absent`] for an unknown key.
    ///
    /// **Cleared bands are never written** (that is the point: the arena's slot is a fresh zero
    /// page, so an untouched band stays uncommitted). The QA.4 ceiling is checked before the
    /// decode buffer is sized, so a hostile `mask`/`aux` can't make this allocate more than the
    /// record type's ceiling. Pure: no state is read or written besides `codecs`' scratch, so any
    /// number of threads may decode from one `Arc<ColumnIndex>` (each with its own `Codecs`).
    ///
    /// The decode can't report *why* it fell back; the status is all the arena needs for its
    /// damage note (`COLUMN (x,z) …`).
    pub fn decode_sparse(
        &self,
        file: &[u8],
        x: i32,
        z: i32,
        codecs: &mut Codecs,
        mut put_band: impl FnMut(usize, &[u8]),
    ) -> (ReadStatus, u16) {
        let Some(&si) = self.by_key.get(&(x, z)) else { return (ReadStatus::Absent, 0) };
        let slot = &self.slots[si as usize];
        let mut buf = Vec::new();
        let Some((j, back)) = decode_newest(self.chain(slot.first, slot.len), RecordType::Column as u8, file, codecs, &mut buf)
        else {
            return (ReadStatus::AirDamaged, 0);
        };
        let mask = self.versions[slot.first as usize + j].mask;
        if (mask as u32) >> self.bands != 0 {
            // a damaged mask that still framed: never put a band past the world's height
            return (ReadStatus::AirDamaged, 0);
        }
        let mut p = 0;
        for b in 0..self.bands as usize {
            if mask >> b & 1 != 0 {
                put_band(b, &buf[p..p + BAND]);
                p += BAND;
            }
        }
        (if back > 0 { ReadStatus::Fallback } else { ReadStatus::Ok }, mask)
    }

    /// The **stored** form of column `(x, z)`'s newest version, copied out of `file` (the bytes the
    /// index was built from, or any later committed prefix of the same append-only file) without
    /// decoding it: `mask`, codec and payload, ready for
    /// [`Store::put_encoded_column`](super::Store::put_encoded_column) into another store. This is
    /// how VuencEdit's ⌘S copies a native session's records verbatim into the user's `.emod`
    /// (save plan §3.1 step 3): the new store frames the same payload with its own seq and CRC.
    ///
    /// The record is checked before it is trusted, since `file` may have been damaged since the
    /// scan: it must lie inside `file`, its header must be a `COLUMN` record for this key with the
    /// index's codec, mask and length, and its CRC (header + payload) must match. Any failure is an
    /// `Err` naming the column, and nothing is returned for it. `Err` too for an unknown key.
    pub fn encoded_column(&self, file: &[u8], x: i32, z: i32) -> Result<EncodedColumn, String> {
        let Some(v) = self.versions(x, z).first() else { return Err(format!("COLUMN ({x},{z}) is not in the file")) };
        let bad = |why: &str| Err(format!("COLUMN ({x},{z}) @{}: {why}", v.off));
        let Some(end) = v.off.checked_add(RECORD_HEADER_LEN).and_then(|p| p.checked_add(v.plen as u64)) else {
            return bad("offset overflows");
        };
        if end > file.len() as u64 {
            return bad("record runs past the end of the file");
        }
        let (start, end) = (v.off as usize, end as usize);
        let h = &file[start..start + RECORD_HEADER_LEN as usize];
        let payload = &file[start + RECORD_HEADER_LEN as usize..end];
        let rd_i32 = |o: usize| rd32(&h[o..]) as i32;
        if h[0..4] != TAG || h[4] != RecordType::Column as u8 || h[5] != v.codec || rd16(&h[6..]) != v.mask {
            return bad("record header doesn't match the index");
        }
        if (rd_i32(8), rd_i32(12)) != (x, z) || rd32(&h[20..]) != v.plen {
            return bad("record header doesn't match the index");
        }
        if crc32_update(crc32(&h[..28]), payload) != rd32(&h[28..]) {
            return bad("CRC mismatch");
        }
        let Some(codec) = Codec::from_u8(v.codec) else { return bad("unknown codec") };
        Ok(EncodedColumn { mask: v.mask, codec, payload: payload.to_vec() })
    }

    /// The newest decodable committed version of singleton `t` (`WORLD_HEADER`, `CREATURES`, …),
    /// like [`Store::read_record`](super::Store::read_record) but from `file`'s bytes. This is how
    /// the arena gets its eager regions. `COLUMN` has no singleton chain: it reads as
    /// [`ReadStatus::Absent`] (use [`ColumnIndex::decode_sparse`]).
    pub fn read_record(&self, file: &[u8], t: RecordType, codecs: &mut Codecs) -> (ReadStatus, Vec<u8>) {
        let (first, len) = self.singles[t as usize];
        if t == RecordType::Column || len == 0 {
            return (ReadStatus::Absent, Vec::new());
        }
        let mut out = Vec::new();
        match decode_newest(self.chain(first, len), t as u8, file, codecs, &mut out) {
            None => (ReadStatus::AirDamaged, Vec::new()),
            Some((_, 0)) => (ReadStatus::Ok, out),
            Some(_) => (ReadStatus::Fallback, out),
        }
    }
}

/// Mirrors `Store::decode_entry`: the decoded length is the mask's popcount × a band (COLUMN) or
/// the record's `aux`; it is checked against the QA.4 ceiling **before** `out` is sized; the
/// payload must lie wholly inside `file`.
fn decode_version(v: &Version, rtype: u8, file: &[u8], codecs: &mut Codecs, out: &mut Vec<u8>) -> bool {
    let expect = if rtype == RecordType::Column as u8 { v.mask.count_ones() as usize * BAND } else { v.aux as usize };
    if expect > decoded_max(rtype) {
        return false;
    }
    let Some(start) = v.off.checked_add(RECORD_HEADER_LEN) else { return false };
    let Some(end) = start.checked_add(v.plen as u64) else { return false };
    if end > file.len() as u64 {
        return false;
    }
    out.clear();
    out.resize(expect, 0);
    codecs.decode(v.codec, &file[start as usize..end as usize], out)
}

/// `(index into chain, versions back)` of the newest version that decodes into `out`.
fn decode_newest(chain: &[Version], rtype: u8, file: &[u8], codecs: &mut Codecs, out: &mut Vec<u8>) -> Option<(usize, usize)> {
    chain.iter().enumerate().find(|&(_, v)| decode_version(v, rtype, file, codecs, out)).map(|(j, _)| (j, j))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_index_is_send_and_sync() {
        fn is<T: Send + Sync>() {}
        is::<ColumnIndex>();
    }

    #[test]
    fn an_out_of_range_record_does_not_decode() {
        let mut codecs = Codecs::new();
        let mut out = Vec::new();
        let near_max = Version { off: u64::MAX - 8, plen: 100, aux: 0, mask: 1, codec: 0 };
        assert!(!decode_version(&near_max, 1, &[0u8; 64], &mut codecs, &mut out), "offset + header overflows u64");
        let past_end = Version { off: 0, plen: 1000, aux: 0, mask: 1, codec: 0 };
        assert!(!decode_version(&past_end, 1, &[0u8; 64], &mut codecs, &mut out), "payload runs past the slice");
    }

    #[test]
    fn an_over_ceiling_singleton_is_refused_before_sizing_a_buffer() {
        let mut codecs = Codecs::new();
        let mut out = Vec::new();
        // WORLD_HEADER (type 2) may decode to 192 bytes; ask for a gigabyte
        let v = Version { off: 0, plen: 0, aux: 1 << 30, mask: 0, codec: 1 };
        assert!(!decode_version(&v, 2, &[0u8; 64], &mut codecs, &mut out));
        assert!(out.capacity() < 1 << 20, "no allocation was made for the declared size");
    }
}
