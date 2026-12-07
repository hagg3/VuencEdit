//! The `.emod` world container (format version 1).
//!
//! An `.emod` holds exactly the content of a `.eden` world in a different container: columns are
//! compressed per column and store only their occupied 16-block bands, a save appends records and
//! never overwrites a committed byte (a COMMIT record makes a batch live, so a torn save rolls back
//! with no journal), and every record carries a CRC-32. The 192-byte `.eden` header, the creature
//! block and the sign trailer are stored verbatim.
//!
//! - [`container`]: the byte layout — constants, record types, codecs, CRC, band split/join.
//! - [`store`]: [`Store`], the reader / writer / compactor.
//! - [`export`]: the own-format export `.emod` → `.eden` ([`export_own`]), sparse or not.
//! - [`index`]: [`ColumnIndex`], an owned snapshot of the live state, and its pure `&self`
//!   [`ColumnIndex::decode_sparse`] (VuencEdit's lazy native open).
//!
//! **Naming:** the extension is `.emod`, never `.eden` (the shipped game would run its 1.x
//! conversion over the file and destroy it). Temps keep it: `x.emod.creating`, `x.emod.compact`.

pub mod container;
pub mod export;
mod fsutil;
pub mod index;
pub mod store;

pub use fsutil::{fsync_dir, read_exact_at, rename_with_retry, rename_with_retry_counted, replace_file};
pub use container::{
    addressable, decoded_max, join_bands, resync_budget, split_bands, Codec, Codecs, RecordType, BAND, COMMIT_LEN, CREATURE_LEN,
    EDEN_DIR_ROW, EDEN_HEADER_LEN, FILE_HEADER_LEN, FMT_VERSION, GENERATOR_LEN, SKY_CLOCK_LEN, WEATHER_LEN, MAGIC, MAX_CREATURE_SLOTS,
    LIGHTING_LEN, MAX_PAYLOAD, MOD_DATA_MAX, RECORD_HEADER_LEN, SUMMARY_LEN, TAG, TRAILER_MAX,
};
pub use index::{ColumnIndex, Version};
pub use export::{export_own, export_own_with, own_eager, preflight_own, ExportOptions, OwnEager, OwnExport, Preflight};
pub use store::{
    parse_mod_data, CommitRef, EncodedColumn, Error, OpenOptions, ReadStatus, Store, Summary,
    COMPACT_MIN_DEAD_BYTES,
};
