//! `NewWorldSpec` and the two New World commands (38.3; plan `worldgen-rewrite-plan-2026-11-22.md`
//! §0 #2, §3.3): `create_world(spec, path, name, height, area)` and `preview_world(spec, height, area)`
//! replace the four `create_*` and three `preview_*` commands. A new terrain type is a new variant,
//! not a new command. The TS mirror is `src/newWorld/spec.ts`.
//!
//! - **Classic / Flat** are column-pure, so they stream through [`writer::stream_world`] over a saved
//!   area centred on chunk 4096,4096 (cap [`MAX_AREA_SIDE`] per side). Classic writes the seed and the
//!   `EMG1` mirror (plan §0 #7); Flat writes seed 0 and no mirror.
//! - **Natural / TG2** are the legacy whole-world generators (`legacy/`, bodies unchanged since 38.3b):
//!   their own caps, the memory-budget check, the area starting at 4096, seed 0, no mirror.

use serde::{Deserialize, Serialize};

use super::classic1x::ClassicGen;
use super::legacy::{create_natural_world, create_tg2_world, preview_natural_world, preview_tg2_world};
use super::preview::classic_preview;
use super::writer::{self, Area};
use super::{gen_progress_reporter, generate_flat_chunk, FlatChunkParams, PreviewImage};

/// Classic and Flat: chunks per side of the saved area (owner, 2026-11-22; 8 GiB at 256z).
pub(crate) const MAX_AREA_SIDE: u32 = 256;
/// Natural keeps its old whole-world cap (it holds every chunk in RAM).
const MAX_NATURAL_SIDE: u32 = 128;
/// Natural/TG2 previews keep their old resolution.
const LEGACY_PREVIEW_PX: u32 = 220;

/// The saved area's size in chunks (`spec.ts` `Area`).
#[derive(Deserialize, Clone, Copy, Debug)]
pub(crate) struct AreaArg {
    pub(crate) w: u32,
    pub(crate) h: u32,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum NewWorldSpec {
    /// Emod's seeded Classic (`classic1x`). `size` is always Extended (owner, 2026-11-22), so it isn't a field.
    Classic { seed: i32, scale4: u8, hilliness: u8, caves: u8, trees: u8, flowers: bool, clouds: bool },
    Flat { stone_depth: u8, dirt_depth: u8 },
    /// Legacy: the old `create_natural_world` parameters.
    Natural {
        seed: u32, base_height: u32, roughness_level: u32, erosion_level: u32, terrain_scale_level: u32,
        extreme: bool, water_mode: String, rivers: bool, biome: String, biome_mode: u32, biome_scale_level: u32,
        snow_caps: bool, tree_density: u32, cave_density: u32, cave_style: u32, caverns: bool, flood_caves: bool,
        ore_density: u32, vegetation: u32, structures: u32, clouds: bool,
    },
    /// Legacy: the old `create_tg2_world` parameters; always square (`area.w`).
    Tg2 {
        seed: u32, terrain_type: u8, sky_islands: bool, struct_freq: u32, clouds: bool, amplitude: f64,
        sea_level_off: i32, blend: bool, caves: bool, tall_caves: bool, custom_biomes: Option<Vec<u8>>,
    },
}

impl NewWorldSpec {
    /// The `ClassicGen` a Classic spec writes: Emod's new-world defaults with the dialog's choices.
    pub(crate) fn classic_gen(&self) -> Option<ClassicGen> {
        match *self {
            NewWorldSpec::Classic { seed, scale4, hilliness, caves, trees, flowers, clouds } => Some(ClassicGen {
                scale4, hilliness, caves, trees, flowers: flowers as u8, clouds: clouds as u8,
                ..ClassicGen::default_new(seed)
            }),
            _ => None,
        }
    }
}

fn check_height(height: i32) -> Result<bool, String> {
    match height {
        64 => Ok(false),
        256 => Ok(true),
        _ => Err(format!("World height must be 64 or 256, not {height}")),
    }
}

fn check_area(area: AreaArg, max: u32) -> Result<Area, String> {
    if area.w == 0 || area.h == 0 {
        return Err("The saved area must be at least 1×1 chunk".into());
    }
    if area.w > max || area.h > max {
        return Err(format!("The saved area can be at most {max}×{max} chunks"));
    }
    Ok(Area::centred(area.w, area.h))
}

/// The flat fill's parameters at `height`, refusing a surface above the top.
fn flat_params(height: i32, stone_depth: u8, dirt_depth: u8) -> Result<FlatChunkParams, String> {
    let surface_z = 1 + stone_depth as u32 + dirt_depth as u32;
    if surface_z > height as u32 - 1 {
        return Err(format!("Layer depths too large: surface would be at z={surface_z} but max z={}", height - 1));
    }
    Ok(FlatChunkParams { chunk_size: writer::chunk_len(height), stone_depth, dirt_depth, surface_z })
}

/// `create_world` without the `AppHandle` (tests call it). Atomic: `path` is either the finished world
/// or untouched; a cancel returns [`super::GEN_CANCELLED`].
pub(crate) fn create_world_inner(
    spec: &NewWorldSpec, path: &str, name: &str, height: i32, area: AreaArg, report: &mut dyn FnMut(&str, f32),
) -> Result<(), String> {
    let extended_z = check_height(height)?;
    crate::validate_world_name(name)?;
    match spec {
        NewWorldSpec::Classic { .. } => {
            let g = spec.classic_gen().expect("classic");
            let a = check_area(area, MAX_AREA_SIDE)?;
            let header = writer::classic_world_header(name, height, &g, &a)?;
            writer::stream_world(path, header, &a, height, |cx, cy, b| writer::fill_classic_chunk(&g, height, cx, cy, b), report)
        }
        &NewWorldSpec::Flat { stone_depth, dirt_depth } => {
            let p = flat_params(height, stone_depth, dirt_depth)?;
            let a = check_area(area, MAX_AREA_SIDE)?;
            // Spawn: the middle of chunk 4096 (inside every centred area), on the first air cell.
            let mid = writer::CENTRE_CHUNK * 16 + 8;
            let header = writer::new_world_header(name, height, None, (mid, p.surface_z as i32 + 1, mid))?;
            writer::stream_world(path, header, &a, height, |cx, cy, b| b.copy_from_slice(&generate_flat_chunk(cx, cy, &p)), report)
        }
        NewWorldSpec::Natural {
            seed, base_height, roughness_level, erosion_level, terrain_scale_level, extreme, water_mode, rivers, biome,
            biome_mode, biome_scale_level, snow_caps, tree_density, cave_density, cave_style, caverns, flood_caves,
            ore_density, vegetation, structures, clouds,
        } => {
            if area.w > MAX_NATURAL_SIDE || area.h > MAX_NATURAL_SIDE {
                return Err(format!("Natural worlds can be at most {MAX_NATURAL_SIDE}×{MAX_NATURAL_SIDE} chunks"));
            }
            create_natural_world(
                report, path.into(), name.into(), area.w, area.h, extended_z, *seed, *base_height, *roughness_level,
                *erosion_level, *terrain_scale_level, *extreme, water_mode.clone(), *rivers, biome.clone(), *biome_mode,
                *biome_scale_level, *snow_caps, *tree_density, *cave_density, *cave_style, *caverns, *flood_caves,
                *ore_density, *vegetation, *structures, *clouds,
            )
        }
        NewWorldSpec::Tg2 {
            seed, terrain_type, sky_islands, struct_freq, clouds, amplitude, sea_level_off, blend, caves, tall_caves,
            custom_biomes,
        } => create_tg2_world(
            report, path.into(), name.into(), area.w, extended_z, *seed, *terrain_type, *sky_islands, *struct_freq,
            *clouds, *amplitude, *sea_level_off, *blend, *caves, *tall_caves, custom_biomes.clone(),
        ),
    }
}

/// Create a new world file at `path` from `spec`. Progress arrives as `world-gen-progress` events;
/// `cancel_world_gen` stops it.
#[tauri::command(async)]
pub(crate) fn create_world(
    app: tauri::AppHandle, spec: NewWorldSpec, path: String, name: String, height: i32, area: AreaArg,
) -> Result<(), String> {
    let mut report = gen_progress_reporter(app);
    create_world_inner(&spec, &path, &name, height, area, &mut report)
}

/// `preview_world`'s image. Classic adds where the saved area and the spawn fall, in image pixels, and
/// how many blocks one pixel covers. Binary IPC (an envelope), so it must not derive `Serialize`.
pub(crate) struct WorldPreview {
    pub(crate) image: PreviewImage,
    pub(crate) marks: Option<PreviewMarks>,
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
pub(crate) struct PreviewMarks {
    /// `[x, y, w, h]`, unclipped (it may run past the image).
    pub(crate) area: [f32; 4],
    pub(crate) spawn: [f32; 2],
    pub(crate) step: i32,
}

#[derive(Serialize)]
struct WorldPreviewHeader {
    width: u32,
    height: u32,
    #[serde(flatten)]
    marks: Option<PreviewMarks>,
}

impl tauri::ipc::IpcResponse for WorldPreview {
    fn body(self) -> tauri::Result<tauri::ipc::InvokeResponseBody> {
        let h = WorldPreviewHeader { width: self.image.width, height: self.image.height, marks: self.marks };
        crate::ipc_envelope(&h, &[&self.image.pixels])
    }
}

/// A top-down preview of what `create_world(spec)` would make.
#[tauri::command(async)]
pub(crate) fn preview_world(spec: NewWorldSpec, height: i32, area: AreaArg) -> Result<WorldPreview, String> {
    let extended_z = check_height(height)?;
    match &spec {
        NewWorldSpec::Classic { .. } => {
            let g = spec.classic_gen().expect("classic");
            let a = check_area(area, MAX_AREA_SIDE)?;
            let (image, marks) = classic_preview(&g, height, &a);
            Ok(WorldPreview { image, marks: Some(marks) })
        }
        NewWorldSpec::Flat { .. } => Err("Flat worlds have no preview".into()),
        NewWorldSpec::Natural {
            seed, base_height, roughness_level, erosion_level, terrain_scale_level, extreme, water_mode, rivers, biome,
            biome_mode, biome_scale_level, snow_caps, tree_density, cave_density, cave_style, caverns, flood_caves,
            ore_density, vegetation, structures, clouds,
        } => preview_natural_world(
            area.w, area.h, extended_z, *seed, *base_height, *roughness_level, *erosion_level, *terrain_scale_level,
            *extreme, water_mode.clone(), *rivers, biome.clone(), *biome_mode, *biome_scale_level, *snow_caps,
            *tree_density, *cave_density, *cave_style, *caverns, *flood_caves, *ore_density, *vegetation, *structures,
            *clouds, LEGACY_PREVIEW_PX,
        )
        .map(|image| WorldPreview { image, marks: None }),
        NewWorldSpec::Tg2 { seed, terrain_type, custom_biomes, amplitude, sea_level_off, .. } => preview_tg2_world(
            area.w, *seed, *terrain_type, LEGACY_PREVIEW_PX, custom_biomes.clone(), Some(extended_z), Some(*amplitude),
            Some(*sea_level_off),
        )
        .map(|image| WorldPreview { image, marks: None }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_format::generator::{decode_mirror, encode_mirror};

    fn tmp(tag: &str) -> String {
        std::env::temp_dir().join(format!("vuencedit_spec_{tag}_{}.eden", std::process::id())).to_str().unwrap().into()
    }
    fn classic(seed: i32) -> NewWorldSpec {
        NewWorldSpec::Classic { seed, scale4: 4, hilliness: 2, caves: 0, trees: 2, flowers: true, clouds: true }
    }
    /// `(cx, cy, offset)` of every directory row.
    fn dir_rows(b: &[u8]) -> Vec<(i32, i32, usize)> {
        let d = u64::from_le_bytes(b[32..40].try_into().unwrap()) as usize;
        b[d..].chunks(16).map(|r| (
            i32::from_le_bytes(r[0..4].try_into().unwrap()),
            i32::from_le_bytes(r[4..8].try_into().unwrap()),
            u64::from_le_bytes(r[8..16].try_into().unwrap()) as usize,
        )).collect()
    }

    /// The JSON `src/newWorld/spec.ts` sends deserializes into each variant.
    #[test]
    fn spec_json_matches_spec_ts() {
        let c: NewWorldSpec = serde_json::from_str(
            r#"{"kind":"classic","seed":12345,"scale4":16,"hilliness":4,"caves":1,"trees":3,"flowers":false,"clouds":true}"#,
        ).unwrap();
        let g = c.classic_gen().unwrap();
        assert_eq!((g.seed, g.scale4, g.hilliness, g.caves, g.trees, g.flowers, g.clouds, g.size), (12345, 16, 4, 1, 3, 0, 1, 0));
        assert_eq!(g.profile, eden_format::generator::PROFILE_NEW);
        let f: NewWorldSpec = serde_json::from_str(r#"{"kind":"flat","stoneDepth":15,"dirtDepth":4}"#).unwrap();
        assert!(matches!(f, NewWorldSpec::Flat { stone_depth: 15, dirt_depth: 4 }));
        let t: NewWorldSpec = serde_json::from_str(
            r#"{"kind":"tg2","seed":1,"terrainType":7,"skyIslands":false,"structFreq":1,"clouds":false,"amplitude":1,
                "seaLevelOff":0,"blend":true,"caves":false,"tallCaves":false,"customBiomes":null}"#,
        ).unwrap();
        assert!(matches!(t, NewWorldSpec::Tg2 { terrain_type: 7, .. }));
        let a: AreaArg = serde_json::from_str(r#"{"w":3,"h":4}"#).unwrap();
        assert_eq!((a.w, a.h), (3, 4));
    }

    /// Plan §0 #6: the rewritten Flat writes the same chunk bytes as the old `generate_flat_chunk`,
    /// over an area centred on 4096, with seed 0 and no mirror.
    #[test]
    fn flat_new_world_equals_old_flat_chunks() {
        for height in [64, 256] {
            let p = tmp(&format!("flat{height}"));
            let spec = NewWorldSpec::Flat { stone_depth: 15, dirt_depth: 4 };
            create_world_inner(&spec, &p, "Flat", height, AreaArg { w: 3, h: 2 }, &mut |_, _| {}).unwrap();
            let b = std::fs::read(&p).unwrap();
            let _ = std::fs::remove_file(&p);
            assert_eq!(&b[0..4], &[0; 4]);
            assert!(b[152..192].iter().all(|&v| v == 0));
            let want = generate_flat_chunk(0, 0, &flat_params(height, 15, 4).unwrap());
            let rows = dir_rows(&b);
            assert_eq!(rows.len(), 6);
            let a = Area::centred(3, 2);
            for (i, &(cx, cy, off)) in rows.iter().enumerate() {
                assert_eq!((cx, cy), (a.x0 + i as i32 % 3, a.y0 + i as i32 / 3));
                assert!(b[off..off + want.len()] == want[..], "chunk ({cx},{cy})");
            }
            // Spawn on the first air cell over chunk 4096's middle.
            let f = |o: usize| f32::from_le_bytes(b[o..o + 4].try_into().unwrap());
            assert_eq!([f(4), f(8), f(12)], [65544.0, 21.0, 65544.0]);
        }
    }

    #[test]
    fn create_world_classic_writes_seed_and_mirror() {
        let p = tmp("classic");
        let spec = NewWorldSpec::Classic { seed: 4242, scale4: 8, hilliness: 3, caves: 2, trees: 1, flowers: false, clouds: true };
        create_world_inner(&spec, &p, "Classic", 256, AreaArg { w: 2, h: 2 }, &mut |_, _| {}).unwrap();
        let b = std::fs::read(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        let g = spec.classic_gen().unwrap();
        assert_eq!(i32::from_le_bytes(b[0..4].try_into().unwrap()), 4242);
        assert_eq!(&b[152..188], &encode_mirror(&g));
        assert_eq!(decode_mirror(&b[152..192]), Some(g));
        let (cx, cy, off) = dir_rows(&b)[3];
        let mut want = vec![0u8; writer::chunk_len(256)];
        writer::fill_classic_chunk(&g, 256, cx, cy, &mut want);
        assert!(b[off..off + want.len()] == want[..]);
    }

    #[test]
    fn create_world_refuses_what_it_cant_make() {
        let p = tmp("refuse");
        let mut r = |spec: &NewWorldSpec, h: i32, w: u32| create_world_inner(spec, &p, "x", h, AreaArg { w, h: w }, &mut |_, _| {});
        assert!(r(&classic(5), 128, 1).is_err(), "height");
        let named = |n: &str| create_world_inner(&classic(5), &p, n, 64, AreaArg { w: 1, h: 1 }, &mut |_, _| {});
        assert!(named("Bad/Name").is_err(), "rename's character rule");
        assert!(named(&"a".repeat(49)).is_err(), "48 bytes at most");
        assert!(r(&classic(5), 64, 0).is_err(), "empty area");
        assert!(r(&classic(5), 64, MAX_AREA_SIDE + 1).is_err(), "over the cap");
        assert!(r(&classic(0), 64, 1).is_err(), "seed 0 is flat");
        assert!(r(&classic(333_333), 64, 1).is_err(), "the bundled map's seed");
        let x4 = NewWorldSpec::Classic { seed: 5, scale4: 16, hilliness: 2, caves: 0, trees: 2, flowers: true, clouds: true };
        assert!(r(&x4, 64, 1).is_err(), "scale above 1× at 64");
        assert!(r(&NewWorldSpec::Flat { stone_depth: 40, dirt_depth: 30 }, 64, 1).is_err(), "surface above the top");
        assert!(!std::path::Path::new(&p).exists());
        assert!(preview_world(NewWorldSpec::Flat { stone_depth: 1, dirt_depth: 1 }, 64, AreaArg { w: 1, h: 1 }).is_err());
    }

    /// The preview follows Emod's sampling: one pixel per `scale4` blocks, so the saved area's box
    /// shrinks as the scale grows; it is identical for the same settings.
    #[test]
    fn classic_preview_scales_and_is_deterministic() {
        let a = AreaArg { w: 8, h: 8 };
        let p1 = preview_world(classic(99), 256, a).unwrap();
        let p2 = preview_world(classic(99), 256, a).unwrap();
        assert!(p1.image.pixels == p2.image.pixels);
        let big = NewWorldSpec::Classic { seed: 99, scale4: 16, hilliness: 2, caves: 0, trees: 2, flowers: true, clouds: true };
        let p4 = preview_world(big, 256, a).unwrap();
        assert_eq!(p1.marks.unwrap().area[2], 32.0);
        assert_eq!(p4.marks.unwrap().area[2], 8.0);
        assert!(p1.image.pixels != p4.image.pixels);
    }
}
