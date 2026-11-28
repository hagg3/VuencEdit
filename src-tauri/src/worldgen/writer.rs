//! The new-world writer (38.2, plan `worldgen-rewrite-plan-2026-11-22.md` §3.1/§3.3): the header a new
//! world gets (seed + `EMG1` mirror + spawn) and a streaming `.eden` writer that never holds more than
//! one batch of chunk rows.
//!
//! - **Where the land sits.** The saved area is centred on chunk 4096,4096 ([`Area::centred`]), where
//!   Emod's spawn search and preview look.
//! - **Seed rule (plan §0 #7).** A non-zero `level_seed` is only ever written together with the
//!   matching mirror ([`new_world_header`] takes the seed *from* the `ClassicGen` it mirrors). Every
//!   other new world has seed 0 and an all-zero `reserved[]`.
//! - **Spawn (plan §0 #9).** Emod's `fm_classicSpawn` (`Classes/FileManager.cpp`, ported as
//!   `classic1x::classic_spawn`); if that column lies outside the saved area, the same ring search
//!   restricted to the area ([`classic_spawn_in`]). Written as both `pos` and `home`, in blocks.
//! - **Atomic:** `<dest>.tmp` → fsync → rename, the temp removed on any error or cancel.
//!
//! `worldgen::spec::create_world` (38.3) calls [`stream_world`] for Classic and Flat.

use rayon::prelude::*;
use std::io::Write;

use super::classic1x::{classic_generate_window, classic_spawn, classic_spawn_where, ClassicGen, CHUNK_SIZE};
use super::layout::{window_to_chunk, BAND};
use super::{gen_cancelled, set_gen_cancel, GEN_CANCELLED};
use eden_format::generator::encode_mirror;

/// The chunk a new world's saved area is centred on.
pub(crate) const CENTRE_CHUNK: i32 = 4096;
pub(crate) const HEADER_LEN: usize = 192;
/// The header's `name[50]` field; Emod (and plan 38.5) cap a name at 48 bytes.
pub(crate) const NAME_MAX: usize = 48;
/// `COLOR_NORMAL_BLUE`, every `skycolors[]` entry of a new world.
pub(crate) const SKY_NORMAL_BLUE: u8 = 14;
/// Rows of chunks generated per batch are sized to about this many bytes.
const BATCH_BYTES: usize = 256 << 20;

/// A new world's saved area, in chunks: `w × h` from `(x0, y0)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Area {
    pub(crate) x0: i32,
    pub(crate) y0: i32,
    pub(crate) w: u32,
    pub(crate) h: u32,
}

impl Area {
    /// `w × h` chunks centred on chunk 4096,4096: start = 4096 − ⌊w/2⌋ (likewise for `h`).
    pub(crate) fn centred(w: u32, h: u32) -> Area {
        Area { x0: CENTRE_CHUNK - (w / 2) as i32, y0: CENTRE_CHUNK - (h / 2) as i32, w, h }
    }
    /// Whether block column `(bx, by)` (file axes: Emod's `(x, z)`) is inside the area.
    pub(crate) fn contains_block(&self, bx: i32, by: i32) -> bool {
        let (x0, y0) = (self.x0 * CHUNK_SIZE, self.y0 * CHUNK_SIZE);
        bx >= x0 && by >= y0 && bx < x0 + self.w as i32 * CHUNK_SIZE && by < y0 + self.h as i32 * CHUNK_SIZE
    }
    fn chunks(&self) -> usize {
        self.w as usize * self.h as usize
    }
}

/// Bytes per chunk at `height` (64 or 256): `height/16` bands of 8,192.
pub(crate) fn chunk_len(height: i32) -> usize {
    height as usize / 16 * BAND
}

/// Emod's spawn for a Classic world, clamped into `area`: `fm_classicSpawn` exactly when its column
/// is inside the area, else the nearest qualifying column inside (same ring order), else the middle
/// of chunk 4096 (which a centred area always contains). Returns block `(x, y_up, z)`.
pub(crate) fn classic_spawn_in(g: &ClassicGen, height: i32, area: &Area) -> (i32, i32, i32) {
    let s = classic_spawn(g, height);
    if area.contains_block(s.0, s.2) {
        return s;
    }
    classic_spawn_where(g, height, |x, z| area.contains_block(x, z))
}

/// The 192-byte header of a new world. `gen` = `Some` for Classic (its seed becomes `level_seed`
/// and its mirror goes into `reserved[]`); `None` for every other generator (seed 0, no mirror).
/// `spawn` is block `(x, y_up, z)`, written as `pos` and `home`. `directory_offset` is left 0
/// ([`stream_world`] fills it).
pub(crate) fn new_world_header(name: &str, height: i32, gen: Option<&ClassicGen>, spawn: (i32, i32, i32)) -> Result<[u8; HEADER_LEN], String> {
    if height != 64 && height != 256 {
        return Err(format!("World height must be 64 or 256, not {height}"));
    }
    if let Some(g) = gen {
        if g.seed == 0 || g.seed == eden_format::generator::DEFAULT_LEVEL_SEED {
            return Err(format!("Seed {} is reserved (flat world / bundled map); pick another", g.seed));
        }
        if height == 64 && g.scale4 != 4 {
            return Err("Terrain scale above 1× needs a 256-block-tall world".into());
        }
        if eden_format::generator::decode_record(&eden_format::generator::encode_record(g)).is_none() {
            return Err("Classic settings out of range".into());
        }
    }
    let mut h = [0u8; HEADER_LEN];
    h[0..4].copy_from_slice(&gen.map_or(0, |g| g.seed).to_le_bytes());
    let v = [spawn.0 as f32, spawn.1 as f32, spawn.2 as f32];
    for start in [4usize, 16] {
        for (i, f) in v.iter().enumerate() {
            h[start + i * 4..start + i * 4 + 4].copy_from_slice(&f.to_le_bytes());
        }
    }
    let mut nb = name.len().min(NAME_MAX);
    while !name.is_char_boundary(nb) {
        nb -= 1;
    }
    h[40..40 + nb].copy_from_slice(&name.as_bytes()[..nb]);
    // 5 = New Dawn 256z, 4 = legacy 64z: the game picks the column format from it.
    let version: i32 = if height == 256 { 5 } else { 4 };
    h[92..96].copy_from_slice(&version.to_le_bytes());
    h[132..148].fill(SKY_NORMAL_BLUE);
    if let Some(g) = gen {
        h[152..152 + 36].copy_from_slice(&encode_mirror(g));
    }
    Ok(h)
}

/// The header of a new Classic world over `area`: [`new_world_header`] with [`classic_spawn_in`].
pub(crate) fn classic_world_header(name: &str, height: i32, g: &ClassicGen, area: &Area) -> Result<[u8; HEADER_LEN], String> {
    new_world_header(name, height, Some(g), classic_spawn_in(g, height, area))
}

/// One Classic chunk (file chunk `(cx, cy)` = Emod column `(cx, cz)`), decorated, into `chunk`.
pub(crate) fn fill_classic_chunk(g: &ClassicGen, height: i32, cx: i32, cy: i32, chunk: &mut [u8]) {
    let n = (CHUNK_SIZE * CHUNK_SIZE * height) as usize;
    let (mut t, mut c) = (vec![0u8; n], vec![0u8; n]);
    classic_generate_window(g, cx * CHUNK_SIZE, cy * CHUNK_SIZE, CHUNK_SIZE, CHUNK_SIZE, height, &mut t, &mut c, true);
    window_to_chunk(&t, &c, 16, 16, height as usize, 0, 0, chunk);
}

/// Streams a new world to `path`: `header` (its `directory_offset` patched), every chunk of `area`
/// row by row (`fill(cx, cy, zeroed chunk)`, generated a batch of rows at a time in parallel), then
/// the directory. Column-pure generators only: `fill` must depend on nothing but its arguments.
/// Atomic (`<path>.tmp` → fsync → rename); a cancel ([`super::cancel_world_gen`]) or any error
/// removes the temp and leaves `path` untouched.
pub(crate) fn stream_world(
    path: &str, mut header: [u8; HEADER_LEN], area: &Area, height: i32, fill: impl Fn(i32, i32, &mut [u8]) + Sync,
    progress: &mut dyn FnMut(&str, f32),
) -> Result<(), String> {
    if area.w == 0 || area.h == 0 {
        return Err("Dimensions must be at least 1×1 chunk".into());
    }
    set_gen_cancel(false);
    let clen = chunk_len(height);
    let n = area.chunks();
    let dir_off = HEADER_LEN as u64 + n as u64 * clen as u64;
    header[32..40].copy_from_slice(&dir_off.to_le_bytes());
    let rows_per_batch = (BATCH_BYTES / (area.w as usize * clen)).max(1);

    let tmp = format!("{path}.tmp");
    let write = |progress: &mut dyn FnMut(&str, f32)| -> Result<(), String> {
        let file = std::fs::File::create(&tmp).map_err(|e| format!("Failed to create file: {e}"))?;
        let mut w = std::io::BufWriter::with_capacity(1 << 20, file);
        let werr = |e: std::io::Error| format!("Write error: {e}");
        w.write_all(&header).map_err(werr)?;
        let mut dir = Vec::with_capacity(n * 16);
        let mut row = 0u32;
        while row < area.h {
            if gen_cancelled() {
                return Err(GEN_CANCELLED.into());
            }
            let rows = (rows_per_batch as u32).min(area.h - row);
            let coords: Vec<(i32, i32)> = (row..row + rows)
                .flat_map(|r| (0..area.w).map(move |c| (area.x0 + c as i32, area.y0 + r as i32)))
                .collect();
            let chunks: Vec<Vec<u8>> = coords
                .par_iter()
                .map(|&(cx, cy)| {
                    let mut b = vec![0u8; clen];
                    fill(cx, cy, &mut b);
                    b
                })
                .collect();
            for (&(cx, cy), b) in coords.iter().zip(&chunks) {
                let off = HEADER_LEN as u64 + (dir.len() / 16) as u64 * clen as u64;
                dir.extend_from_slice(&crate::encode_dir_entry(cx, cy, off));
                w.write_all(b).map_err(werr)?;
            }
            row += rows;
            progress("Generating terrain", 0.95 * row as f32 / area.h as f32);
        }
        if gen_cancelled() {
            return Err(GEN_CANCELLED.into());
        }
        progress("Writing file", 0.97);
        w.write_all(&dir).map_err(werr)?;
        let file = w.into_inner().map_err(|e| format!("Write error: {e}"))?;
        file.sync_all().map_err(werr)?;
        drop(file);
        crate::rename_logged(std::path::Path::new(&tmp), std::path::Path::new(path)).map_err(|e| format!("Failed to save world: {e}"))
    };
    let res = write(progress);
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    } else {
        progress("Done", 1.0);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worldgen::classic1x::{classic_height, classic_surface_top, CLASSIC_CAVES_2011};
    use eden_format::generator::{decode_mirror, resolve, Generator, Source};

    fn tmp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("vuencedit_writer_{tag}_{}.eden", std::process::id()))
    }
    fn f32_at(b: &[u8], o: usize) -> f32 {
        f32::from_le_bytes(b[o..o + 4].try_into().unwrap())
    }

    /// A spawn column qualifies as Emod's does: open sky over dirt (`surface_top == height − 1`).
    fn qualifies(g: &ClassicGen, height: i32, x: i32, z: i32) -> bool {
        let t = classic_surface_top(g, x, z, height);
        t > 0 && t == classic_height(g, x, z, height) - 1
    }

    #[test]
    fn area_is_centred_on_4096() {
        assert_eq!(Area::centred(1, 1), Area { x0: 4096, y0: 4096, w: 1, h: 1 });
        assert_eq!(Area::centred(4, 3), Area { x0: 4094, y0: 4095, w: 4, h: 3 });
        for (w, h) in [(1, 1), (2, 2), (5, 8), (128, 128)] {
            let a = Area::centred(w, h);
            assert!(a.contains_block(4096 * 16 + 8, 4096 * 16 + 8), "{w}×{h} holds Emod's search centre");
        }
    }

    #[test]
    fn new_classic_world_header() {
        for (height, g, side) in [
            (64, ClassicGen::default_new(1_234_567), 3u32),
            (256, ClassicGen { scale4: 16, caves: CLASSIC_CAVES_2011, ..ClassicGen::default_new(777) }, 2),
            (64, ClassicGen::legacy(295_449), 1),
        ] {
            let area = Area::centred(side, side);
            let p = tmp_path(&format!("classic_{height}_{side}"));
            let ps = p.to_str().unwrap();
            let hdr = classic_world_header("Classic Test", height, &g, &area).unwrap();
            stream_world(ps, hdr, &area, height, |cx, cy, b| fill_classic_chunk(&g, height, cx, cy, b), &mut |_, _| {}).unwrap();
            let b = std::fs::read(&p).unwrap();
            let _ = std::fs::remove_file(&p);
            assert!(!std::path::Path::new(&format!("{ps}.tmp")).exists());

            assert_eq!(i32::from_le_bytes(b[0..4].try_into().unwrap()), g.seed, "level_seed = the record's seed");
            assert_eq!(&b[152..188], &encode_mirror(&g), "mirror bytes");
            assert!(b[188..192].iter().all(|&v| v == 0), "reserved[36..40] zero");
            assert_eq!(i32::from_le_bytes(b[92..96].try_into().unwrap()), if height == 256 { 5 } else { 4 });
            assert!(b[132..148].iter().all(|&v| v == SKY_NORMAL_BLUE), "sky 14");
            assert_eq!(&b[40..53], b"Classic Test\0");
            let reserved: [u8; 40] = b[152..192].try_into().unwrap();
            assert_eq!(decode_mirror(&reserved), Some(g));
            assert_eq!(
                resolve(g.seed, None, &reserved, || panic!("no legacy detection")),
                Generator::Classic { g, source: Source::Mirror }
            );

            // Spawn: pos == home, inside the saved area, on a qualifying column, and Emod's own
            // answer whenever that is inside.
            let pos = [f32_at(&b, 4), f32_at(&b, 8), f32_at(&b, 12)];
            let home = [f32_at(&b, 16), f32_at(&b, 20), f32_at(&b, 24)];
            assert_eq!(pos, home);
            let (sx, sy, sz) = (pos[0] as i32, pos[1] as i32, pos[2] as i32);
            assert!(area.contains_block(sx, sz), "spawn ({sx},{sz}) outside {area:?}");
            let emod = classic_spawn(&g, height);
            if area.contains_block(emod.0, emod.2) {
                assert_eq!((sx, sy, sz), emod, "inside the area the spawn is fm_classicSpawn's");
            } else {
                assert!(qualifies(&g, height, sx, sz), "the clamped spawn still qualifies");
            }

            // The directory: w×h rows over the centred area, chunk bytes = the Classic column.
            let clen = chunk_len(height);
            let n = (side * side) as usize;
            let dir = u64::from_le_bytes(b[32..40].try_into().unwrap()) as usize;
            assert_eq!(dir, HEADER_LEN + n * clen);
            assert_eq!(b.len(), dir + n * 16);
            let row = &b[dir + (n - 1) * 16..dir + n * 16];
            let (cx, cy) = (i32::from_le_bytes(row[0..4].try_into().unwrap()), i32::from_le_bytes(row[4..8].try_into().unwrap()));
            assert_eq!((cx, cy), (area.x0 + side as i32 - 1, area.y0 + side as i32 - 1));
            let off = u64::from_le_bytes(row[8..16].try_into().unwrap()) as usize;
            let mut want = vec![0u8; clen];
            fill_classic_chunk(&g, height, cx, cy, &mut want);
            assert!(b[off..off + clen] == want[..], "chunk ({cx},{cy}) is the Classic column");
        }
    }

    /// A 1×1 area whose Emod spawn falls outside the chunk still spawns inside it.
    #[test]
    fn spawn_is_clamped_into_a_small_area() {
        let area = Area::centred(1, 1);
        let g = (1..400)
            .map(|s| ClassicGen::default_new(s * 7919))
            .find(|g| {
                let s = classic_spawn(g, 64);
                !area.contains_block(s.0, s.2)
            })
            .expect("some seed spawns outside chunk 4096");
        let (x, _, z) = classic_spawn_in(&g, 64, &area);
        assert!(area.contains_block(x, z));
        assert!(qualifies(&g, 64, x, z) || (x, z) == (4096 * 16 + 8, 4096 * 16 + 8));
    }

    #[test]
    fn non_classic_new_worlds_write_seed_zero() {
        // The new writer's Flat header.
        let area = Area::centred(2, 2);
        let flat = |_: i32, _: i32, b: &mut [u8]| {
            for x in 0..16 {
                for y in 0..16 {
                    b[x * 256 + y * 16] = 1;
                }
            }
        };
        let p = tmp_path("flat");
        let hdr = new_world_header("Flat", 64, None, (4096 * 16, 3, 4096 * 16)).unwrap();
        stream_world(p.to_str().unwrap(), hdr, &area, 64, flat, &mut |_, _| {}).unwrap();
        let b = std::fs::read(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(&b[0..4], &[0; 4], "Flat: seed 0");
        assert!(b[152..192].iter().all(|&v| v == 0), "Flat: no mirror");

        // The legacy generators (Natural, TG2) write through `write_world_file`, which never sets a
        // seed or a mirror.
        let p = tmp_path("old");
        let ps = p.to_str().unwrap().to_string();
        crate::worldgen::write_world_file(&ps, "Old", 1, 1, 32768, 4096, 4096, 5, &[vec![0u8; 32768]]).unwrap();
        let b = std::fs::read(&p).unwrap();
        assert_eq!(&b[0..4], &[0; 4], "write_world_file: seed 0");
        assert!(b[152..192].iter().all(|&v| v == 0), "write_world_file: no mirror");
        let _ = std::fs::remove_file(&p);
        let natural = crate::worldgen::NewWorldSpec::Natural {
            seed: 7, base_height: 28, roughness_level: 2, erosion_level: 1, terrain_scale_level: 1, extreme: false,
            water_mode: "lakes".into(), rivers: true, biome: "grassland".into(), biome_mode: 0, biome_scale_level: 1,
            snow_caps: true, tree_density: 2, cave_density: 1, cave_style: 0, caverns: true, flood_caves: false,
            ore_density: 1, vegetation: 1, structures: 1, clouds: true,
        };
        crate::worldgen::create_world_inner(&natural, &ps, "Old", 64, crate::worldgen::AreaArg { w: 1, h: 1 }, &mut |_, _| {})
            .unwrap();
        let b = std::fs::read(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(&b[0..4], &[0; 4], "Natural: seed 0");
        assert!(b[152..192].iter().all(|&v| v == 0), "Natural: no mirror");
    }

    #[test]
    fn header_refuses_what_eden_cant_continue() {
        assert!(new_world_header("x", 128, None, (0, 0, 0)).is_err());
        assert!(new_world_header("x", 64, Some(&ClassicGen::default_new(0)), (0, 0, 0)).is_err(), "seed 0 is flat");
        assert!(new_world_header("x", 64, Some(&ClassicGen::default_new(333_333)), (0, 0, 0)).is_err(), "bundled map");
        let x4 = ClassicGen { scale4: 16, ..ClassicGen::default_new(5) };
        assert!(new_world_header("x", 64, Some(&x4), (0, 0, 0)).is_err(), "scale at 64z");
        assert!(new_world_header("x", 256, Some(&x4), (0, 0, 0)).is_ok());
        assert!(new_world_header("x", 256, Some(&ClassicGen { trees: 9, ..x4 }), (0, 0, 0)).is_err());
        // The name is capped at 48 bytes, on a character boundary.
        let h = new_world_header(&"é".repeat(30), 64, None, (0, 0, 0)).unwrap();
        assert_eq!(h[40..88].iter().filter(|&&b| b != 0).count(), 48);
        assert_eq!(h[88], 0);
    }

    #[test]
    fn stream_world_cancel_leaves_no_file() {
        let p = tmp_path("cancel");
        let ps = p.to_str().unwrap();
        let _ = std::fs::remove_file(&p);
        let hdr = new_world_header("C", 64, None, (0, 0, 0)).unwrap();
        let r = stream_world(ps, hdr, &Area::centred(2, 2), 64, |_, _, _| {}, &mut |_, _| crate::worldgen::cancel_world_gen());
        assert_eq!(r.unwrap_err(), GEN_CANCELLED);
        set_gen_cancel(false);
        assert!(!p.exists() && !std::path::Path::new(&format!("{ps}.tmp")).exists());
    }
}
