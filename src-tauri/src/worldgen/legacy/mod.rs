//! Legacy, VuencEdit-only whole-world generators (Natural, TG2), moved unchanged from
//! worldgen.rs in 38.3b; to be reviewed after Stage 38.
//!
//! This module holds the scaffolding they share: the `WorldGen` cross-chunk writer, the batched
//! parallel chunk fill, the create scaffold, the memory budget and the atomic world-file writer.
use super::{chunk_get, chunk_set, chunk_set_paint, gen_cancelled, set_gen_cancel, VoxelSink, GEN_CANCELLED};
use rayon::prelude::*;
use std::fs;

pub(crate) mod classic_noise;
pub(crate) mod natural;
pub(crate) mod tg2;

// Only the unit tests reach the old noise through `worldgen::*`; the generators import it by path.
#[cfg(test)]
pub(crate) use classic_noise::*;
pub(crate) use natural::*;
pub(crate) use tg2::*;

// ── Cross-chunk writer + feature placement ─────────────────────────────────────

pub(crate) struct WorldGen<'a> {
    pub(crate) chunks: &'a mut Vec<Vec<u8>>,
    pub(crate) wc: usize,
    pub(crate) hc: usize,
    pub(crate) t_height: usize,
    pub(crate) water_mask: &'a [bool], // length wc*16 * hc*16; true = column is under standing water
}
impl<'a> WorldGen<'a> {
    #[inline]
    pub(crate) fn in_bounds(&self, wx: i32, wy: i32, z: i32) -> bool {
        wx >= 0 && wy >= 0 && z >= 0
            && (wx as usize) < self.wc * 16
            && (wy as usize) < self.hc * 16
            && (z as usize) < self.t_height
    }
    #[inline]
    pub(crate) fn chunk_index(&self, wx: i32, wy: i32) -> usize {
        let cx = (wx as usize) / 16;
        let cy = (wy as usize) / 16;
        cy * self.wc + cx
    }
    #[inline]
    pub(crate) fn get(&self, wx: i32, wy: i32, z: i32) -> u8 {
        if !self.in_bounds(wx, wy, z) { return 0; }
        let ci = self.chunk_index(wx, wy);
        chunk_get(&self.chunks[ci], (wx as usize) % 16, (wy as usize) % 16, z as usize)
    }
    /// Set a block type, always clearing the paint byte so a new block never
    /// inherits the paint of whatever terrain/feature occupied the cell before.
    #[inline]
    pub(crate) fn set(&mut self, wx: i32, wy: i32, z: i32, bt: u8) {
        if !self.in_bounds(wx, wy, z) { return; }
        let ci = self.chunk_index(wx, wy);
        let (lx, ly) = ((wx as usize) % 16, (wy as usize) % 16);
        chunk_set(&mut self.chunks[ci], lx, ly, z as usize, bt);
        chunk_set_paint(&mut self.chunks[ci], lx, ly, z as usize, 0);
    }
    #[inline]
    pub(crate) fn set_paint(&mut self, wx: i32, wy: i32, z: i32, paint: u8) {
        if !self.in_bounds(wx, wy, z) { return; }
        let ci = self.chunk_index(wx, wy);
        chunk_set_paint(&mut self.chunks[ci], (wx as usize) % 16, (wy as usize) % 16, z as usize, paint);
    }
    /// Place a block only where the cell is currently air.
    #[inline]
    pub(crate) fn set_if_air(&mut self, wx: i32, wy: i32, z: i32, bt: u8) {
        if self.get(wx, wy, z) == 0 { self.set(wx, wy, z, bt); }
    }
    /// True if the column at (wx, wy) lies under standing water (lake/ocean/river).
    #[inline]
    pub(crate) fn column_is_water(&self, wx: i32, wy: i32) -> bool {
        if wx < 0 || wy < 0 { return false; }
        let bw = self.wc * 16;
        let (x, y) = (wx as usize, wy as usize);
        if x >= bw || y >= self.hc * 16 { return false; }
        self.water_mask[y * bw + x]
    }
}


impl<'a> VoxelSink for WorldGen<'a> {
    #[inline]
    fn put(&mut self, wx: i32, wy: i32, wz: i32, bt: u8, paint: u8) {
        // Foliage (leaves/trunk/weeds/cactus/flower) must never sit on, in, or
        // overhang water — skip the cell if its column is flooded or it already
        // holds a liquid.
        if matches!(bt, 5 | 6 | 11 | 16 | 73) {
            if self.column_is_water(wx, wy) { return; }
            if matches!(self.get(wx, wy, wz), 15 | 20 | 23 | 59..=64) { return; }
        }
        self.set(wx, wy, wz, bt);
        if paint != 0 { self.set_paint(wx, wy, wz, paint); }
    }
}

/// Fill `chunks` (row-major, `wc` per row) in parallel one batch of whole rows at a time, so
/// progress can be reported (`lo..hi`) and a cancel is noticed between batches. Returns `false`
/// if cancelled part-way. `fill(ci, chunk)` gets the global chunk index.
pub(crate) fn fill_chunks_batched(
    chunks: &mut [Vec<u8>], wc: usize,
    progress: &mut dyn FnMut(&str, f32), lo: f32, hi: f32,
    fill: impl Fn(usize, &mut Vec<u8>) + Sync,
) -> bool {
    let rows = chunks.len().div_ceil(wc.max(1));
    // Enough chunks per batch to keep every core busy even on a narrow world.
    let batch_rows = (64 / wc.max(1)).max(1);
    let mut done = 0usize;
    for batch in chunks.chunks_mut(wc.max(1) * batch_rows) {
        if gen_cancelled() { return false; }
        let base = done * wc;
        batch.par_iter_mut().enumerate().for_each(|(i, c)| fill(base + i, c));
        done += batch.len().div_ceil(wc.max(1));
        progress("Filling chunks", lo + (hi - lo) * done as f32 / rows as f32);
    }
    true
}

/// The one create scaffold all four generators share: memory-budget check, cancel reset, chunk
/// allocation, the generator itself (returns the centre surface z), a cancel gate, then an atomic
/// file write. `extra_bytes` is any generator workspace on top of the chunk output (Tg2's grid).
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_scaffold(
    path: &str, name: &str, width_chunks: u32, height_chunks: u32, chunk_size: usize,
    extra_bytes: u64, report: &mut dyn FnMut(&str, f32),
    generate: impl FnOnce(&mut Vec<Vec<u8>>, &mut dyn FnMut(&str, f32)) -> u32,
) -> Result<(), String> {
    const CENTER_CHUNK: i32 = 4096;
    let n_chunks = (width_chunks * height_chunks) as usize;
    check_worldgen_budget(n_chunks as u64 * chunk_size as u64 + extra_bytes)?;
    set_gen_cancel(false);
    let mut chunks: Vec<Vec<u8>> = (0..n_chunks).map(|_| vec![0u8; chunk_size]).collect();
    let surface_z = generate(&mut chunks, report);
    if gen_cancelled() { return Err(GEN_CANCELLED.into()); }
    report("Writing file", 0.97);
    write_world_file(path, name, width_chunks, height_chunks, chunk_size, CENTER_CHUNK, CENTER_CHUNK, surface_z, &chunks)?;
    report("Done", 1.0);
    Ok(())
}

/// Refuse, with a sized and named message, to start a generation whose peak transient memory
/// (output chunks plus any full-grid generator workspace) would likely exceed what a modest
/// machine can supply (audit E-2). Today the frontend/backend dimension caps (128×128, or 180×180
/// for Tg2 — `NewWorldModal.tsx`, and the `width_chunks`/`size_chunks` checks in each generator
/// below) are the only limits, and a failed allocation at that scale calls `handle_alloc_error`,
/// which **aborts** the whole process with no panic, no toast, no `Result` — the same failure mode
/// P-1 fixed for autosave. 6 GiB is generous headroom over the three non-Tg2 generators' worst case
/// (128×128 chunks × 131,072 B ≈ 2.1 GB, no comparable extra workspace — see `heights` above, a few
/// MB) while still refusing Tg2's pathological case: 180×180 at 256z is ~4.2 GB of chunk output
/// *plus* ~4.2 GB of `Tg2Grid` workspace (two full `gsize × gsize × t_height` arrays), ~8.5 GB total.
const MAX_WORLDGEN_BYTES: u64 = 6 * 1024 * 1024 * 1024;

/// D4 (31.5): `min(6 GiB, installed RAM / 2)`; 6 GiB when the probe reports nothing.
fn worldgen_limit() -> u64 {
    match crate::mem::system_memory().total_bytes {
        0 => MAX_WORLDGEN_BYTES,
        t => MAX_WORLDGEN_BYTES.min(t / 2),
    }
}

fn check_worldgen_budget(total_bytes: u64) -> Result<(), String> {
    let limit = worldgen_limit();
    if total_bytes > limit {
        let gb = |b: u64| b as f64 / (1u64 << 30) as f64;
        return Err(format!(
            "This world would need approximately {:.1} GB of memory to generate (limit \
             {:.1} GB). Reduce the world size or turn off extended (256z) height.",
            gb(total_bytes), gb(limit)
        ));
    }
    Ok(())
}

/// Write the world file atomically: stream to `<path>.tmp`, fsync, then rename over `path`, so a
/// full disk, a cancel or a crash leaves either the old file or nothing — never a truncated
/// `.eden` at the destination. The temp is removed on any failure.
pub(crate) fn write_world_file(
    path: &str, name: &str,
    width_chunks: u32, height_chunks: u32,
    chunk_size: usize,
    start_cx: i32, start_cy: i32,
    surface_z: u32,
    chunks: &[Vec<u8>],
) -> Result<(), String> {
    use std::io::Write;
    let n_chunks = chunks.len();
    let ptr_table_offset = 192 + chunk_size * n_chunks;
    // Chunk data offsets and the directory pointer are 64-bit in the file format (u64 at header
    // byte 32; u64 at directory-entry bytes [8..16]) — see `decode_dir_entry` in lib.rs — so there
    // is no 4 GiB ceiling here. The dialog caps dimensions well below that regardless.
    let mut header = vec![0u8; 192];
    header[32..40].copy_from_slice(&(ptr_table_offset as u64).to_le_bytes());
    // One name limit for every new world (Emod's 48 bytes, `writer::NAME_MAX`), on a char boundary.
    let mut nb = name.len().min(crate::worldgen::writer::NAME_MAX);
    while !name.is_char_boundary(nb) { nb -= 1; }
    header[40..40 + nb].copy_from_slice(&name.as_bytes()[..nb]);
    // version field at offset 92 (int, LE). Must be 1–1000 or the game applies
    // legacy block-ID conversion. The value also selects the column format the
    // game expects: 64z legacy worlds use 4 (16 384 block bytes / 4 sub-chunks),
    // New Dawn 256z worlds use 5+ (16 sub-chunks). Writing 4 for a 256z world makes
    // the game read it as 64z → totally misaligned ("conversion-bug" look).
    let version: u32 = if chunk_size >= 131_072 { 5 } else { 4 };
    header[92..96].copy_from_slice(&version.to_le_bytes());
    for b in &mut header[132..148] { *b = 14; }

    let spawn_x = (start_cx as f32 + width_chunks  as f32 * 0.5) * 16.0;
    let spawn_z = (start_cy as f32 + height_chunks as f32 * 0.5) * 16.0;
    let spawn_y = surface_z as f32 + 2.0;
    for (start, vals) in [(4usize, [spawn_x, spawn_y, spawn_z]), (16, [spawn_x, spawn_y, spawn_z])] {
        for (i, v) in vals.iter().enumerate() {
            header[start + i*4..start + i*4 + 4].copy_from_slice(&v.to_le_bytes());
        }
    }

    let mut ptr_table = vec![0u8; n_chunks * 16];
    for cy in 0..height_chunks {
        for cx in 0..width_chunks {
            let idx    = (cy * width_chunks + cx) as usize;
            let offset = (192 + idx * chunk_size) as u64;
            ptr_table[idx * 16..(idx + 1) * 16].copy_from_slice(
                &crate::encode_dir_entry(start_cx + cx as i32, start_cy + cy as i32, offset));
        }
    }

    let tmp = format!("{path}.tmp");
    let write = || -> Result<(), String> {
        let mut file = fs::File::create(&tmp).map_err(|e| format!("Failed to create file: {e}"))?;
        file.write_all(&header).map_err(|e| format!("Write error: {e}"))?;
        for chunk in chunks {
            if gen_cancelled() { return Err(GEN_CANCELLED.into()); }
            file.write_all(chunk).map_err(|e| format!("Write error: {e}"))?;
        }
        file.write_all(&ptr_table).map_err(|e| format!("Write error: {e}"))?;
        file.sync_all().map_err(|e| format!("Write error: {e}"))?;
        drop(file);
        crate::rename_logged(std::path::Path::new(&tmp), std::path::Path::new(path)).map_err(|e| format!("Failed to save world: {e}"))
    };
    let res = write();
    if res.is_err() { let _ = fs::remove_file(&tmp); }
    res
}
