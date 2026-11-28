//! The Natural world generator (terrain, biomes, rivers, caves, ores, structures, clouds),
//! moved unchanged from worldgen.rs in 38.3b.
use super::classic_noise::*;
use super::*;
use crate::worldgen::noise::*;
use crate::worldgen::{chunk_get, chunk_set, chunk_set_paint, gen_cancelled, PreviewImage, VoxelSink};
use crate::colors::{block_color, grass_color};
use crate::{place_normal_tree, place_pine_tree, Rng64, NORMAL_LEAF_PAINTS, SNOW_FLOWER_PAINTS, SNOW_LEAF_PAINTS};

#[derive(Clone, Copy)]
pub(crate) struct NaturalConfig {
    pub(crate) seed: u32,
    pub(crate) base_height: usize,
    pub(crate) roughness: f64,          // 0..1 amplitude scale
    pub(crate) erosion: f64,            // 0..1 flatness strength: high-erosion regions get reduced relief
    pub(crate) terrain_scale: f64,      // base noise wavelength in blocks (larger = broader features)
    pub(crate) extreme: bool,           // 256z only: towering mountain relief + sharper ridges
    pub(crate) water_z: i32,            // -1 = no standing water
    pub(crate) rivers: bool,
    pub(crate) biome: u8,               // single-mode biome: 0 grassland, 1 desert, 2 snow, 3 lava, 4 classic hills
    pub(crate) biome_mode: u32,         // 0 single (use `biome`), 1 mixed (per-column climate blend)
    pub(crate) biome_scale: f64,        // mixed-mode biome region wavelength in blocks
    pub(crate) snow_caps: bool,
    pub(crate) tree_density_denom: u64, // 0 = none; else 1-in-N grass columns
    pub(crate) cave_density: u32,       // 0 none, 1 rare, 2 common
    pub(crate) cave_style: u32,         // 0 spaghetti tunnels, 1 classic 3D-noise caves
    pub(crate) caverns: bool,           // large open caverns + deep lava pools
    pub(crate) flood_caves: bool,       // false = cave air stays dry; true = water floods caves below water_z
    pub(crate) ore_density: u32,        // 0 none, 1 sparse, 2 rich
    pub(crate) vegetation: u32,         // 0 none, 1 light, 2 lush
    pub(crate) structures: u32,         // 0 none, 1 sparse, 2 common
    pub(crate) clouds: bool,
}

/// Vertical relief as a fraction of world height, and the ridged-mountain weight.
/// "Extreme" mode (256z only) pushes peaks far higher and sharpens ridges.
#[inline]
pub(crate) fn relief_factor(cfg: &NaturalConfig) -> f64 { if cfg.extreme { 0.62 } else { 0.42 } }
#[inline]
pub(crate) fn ridge_weight(cfg: &NaturalConfig) -> f64 { if cfg.extreme { 1.7 } else { 1.1 } }

#[inline] fn hash2(x: i32, y: i32, seed: u32) -> u64 { hash3(x, y, 0x5151, seed) }
#[inline] fn rand01(h: u64) -> f64 { ((h >> 11) as f64) / ((1u64 << 53) as f64) }

pub(crate) const FLOWER_PAINTS: [u8; 6] = [1, 2, 3, 6, 8, 16];

#[inline]
pub(crate) fn natural_sf(seed: u32) -> f64 { (seed as f64) * 0.0013 + 17.0 }

/// True if the column lies inside a river channel.
#[inline]
pub(crate) fn river_here(wx: f64, wy: f64, cfg: &NaturalConfig) -> bool {
    if !cfg.rivers { return false; }
    let sf = natural_sf(cfg.seed);
    let scale = cfg.terrain_scale.max(24.0);
    let rn = fbm2((wx + sf * 2.0) / (scale * 2.2), (wy + sf * 2.0) / (scale * 2.2), 2);
    rn.abs() < 0.055
}

/// World-space surface height for a column (domain-warped fBm + ridged mountains + rivers).
pub(crate) fn terrain_height(wx: f64, wy: f64, cfg: &NaturalConfig, t_height: usize) -> i32 {
    let sf = natural_sf(cfg.seed);
    let scale = cfg.terrain_scale.max(24.0);

    // Domain warp for organic, non-grid-aligned shapes.
    let warp = scale * 0.20;
    let wxw = wx + fbm2((wx + sf) / (scale * 1.7), (wy - sf) / (scale * 1.7), 2) * warp;
    let wyw = wy + fbm2((wx - sf) / (scale * 1.7), (wy + sf) / (scale * 1.7), 2) * warp;

    let cont  = fbm2((wxw + sf) / scale, (wyw + sf) / scale, 6);                                // -1..1 rolling base
    let ridge = ridged2((wx + sf * 1.3) / (scale * 0.55), (wy - sf * 1.3) / (scale * 0.55), 4); // 0..1 sharp peaks

    let max_relief = (t_height as f64) * relief_factor(cfg);
    let mut amp = cfg.roughness * max_relief;
    // Erosion: a low-frequency field flattens relief where it reads high, giving
    // Minecraft-like alternation between flat plains and rugged highlands over the
    // *same* continuous surface (no biome cliffs). 0 = uniform relief everywhere.
    if cfg.erosion > 0.0 {
        let er = fbm2((wx + sf * 4.0) / (scale * 2.5), (wy - sf * 4.0) / (scale * 2.5), 3);
        let flat = (er * 0.5 + 0.5).clamp(0.0, 1.0).powf(1.3); // 0..1, high = flat
        amp *= 1.0 - cfg.erosion * flat * 0.80; // up to 80% relief reduction
    }
    let peak_mask = (cont * 0.5 + 0.5).clamp(0.0, 1.0).powf(1.7);

    let h = cfg.base_height as f64
        + cont * amp * 0.65
        + ridge * peak_mask * amp * ridge_weight(cfg);

    let h = river_carved_height(h, wx, wy, cfg);
    (h.round() as i32).clamp(2, (t_height - 6) as i32)
}

/// Lower a column toward the river bed where it lies inside a river channel
/// (smoothstep from bank to centre). Shared by the natural and Classic+ heightmaps.
#[inline]
pub(crate) fn river_carved_height(h: f64, wx: f64, wy: f64, cfg: &NaturalConfig) -> f64 {
    if !cfg.rivers { return h; }
    let sf = natural_sf(cfg.seed);
    let scale = cfg.terrain_scale.max(24.0);
    let rn = fbm2((wx + sf * 2.0) / (scale * 2.2), (wy + sf * 2.0) / (scale * 2.2), 2);
    let d = rn.abs();
    let bank = 0.055;
    if d < bank {
        let river_bottom = cfg.base_height as f64 - 4.0;
        let t = (d / bank).clamp(0.0, 1.0);
        let s = t * t * (3.0 - 2.0 * t); // smoothstep: 0 at centre, 1 at bank
        let carved = river_bottom + (h - river_bottom) * s;
        return h.min(carved);
    }
    h
}

/// True if the cell should be carved to air (cave/tunnel/cavern).
#[inline]
pub(crate) fn carve_cave(wx: f64, wy: f64, z: f64, cfg: &NaturalConfig) -> bool {
    if cfg.cave_density == 0 { return false; }
    let s = natural_sf(cfg.seed) * 0.7 + 3.0;
    let scale = 26.0;
    let zc = z * 1.8; // flatten tunnels vertically
    // Spaghetti tunnels: two perlin fields both near zero => tube.
    let n1 = perlin3((wx + s) / scale, (wy - s) / scale, zc / scale);
    let n2 = perlin3((wx - s) / scale + 41.0, (wy + s) / scale - 17.0, zc / scale);
    let tube = if cfg.cave_density >= 2 { 0.10 } else { 0.072 };
    if n1.abs() < tube && n2.abs() < tube { return true; }
    if cfg.caverns {
        let cav = fbm3((wx + s) / 50.0, (wy - s) / 50.0, z / 30.0, 3);
        let thr = if cfg.cave_density >= 2 { -0.40 } else { -0.48 };
        if cav < thr { return true; }
    }
    false
}

/// Stone or an ore-ish block for a given underground cell.
#[inline]
pub(crate) fn ore_block(wx: i32, wy: i32, z: i32, surf_z: usize, cfg: &NaturalConfig) -> u8 {
    if cfg.ore_density == 0 { return 2; }
    let v = fbm3((wx as f64 + 5.0) / 20.0, (wy as f64 - 5.0) / 20.0, z as f64 / 14.0, 3);
    let thr = if cfg.ore_density >= 2 { 0.42 } else { 0.55 };
    if v <= thr { return 2; }
    let depth = surf_z as i32 - z;
    if depth <= 3 { return 2; } // keep ore away from the immediate surface
    let pick = hash3(wx, wy, z, cfg.seed) % 100;
    if (z as usize) < surf_z / 4 && pick < 5 { 57 }   // deep glowing crystal (neon square)
    else if pick < 55 { 10 }                          // dark "coal" stone
    else { 14 }                                       // slate "ore"
}

/// Low-frequency temperature & moisture fields (each ~ -1..1) used to lay out
/// biome regions in mixed mode. Domain offsets keep the two fields uncorrelated.
#[inline]
pub(crate) fn biome_climate(wx: i32, wy: i32, cfg: &NaturalConfig) -> (f64, f64) {
    let sf = natural_sf(cfg.seed);
    let scale = cfg.biome_scale.max(16.0);
    let temp  = fbm2((wx as f64 + sf * 3.0) / scale,        (wy as f64 - sf * 3.0) / scale,        3);
    let moist = fbm2((wx as f64 - sf * 5.0) / (scale * 1.3), (wy as f64 + sf * 5.0) / (scale * 1.3), 3);
    (temp, moist)
}

/// Per-column biome id. In single mode this is just `cfg.biome`; in mixed mode it
/// blends grassland / desert / snow by temperature, moisture and altitude (higher
/// ground reads colder, so peaks turn snowy). Lava & classic are single-mode only.
#[inline]
pub(crate) fn biome_at(wx: i32, wy: i32, surf_z: usize, cfg: &NaturalConfig, t_height: usize) -> u8 {
    if cfg.biome_mode == 0 { return cfg.biome; }
    let (temp, moist) = biome_climate(wx, wy, cfg);
    // Altitude lapse: ground above the base height cools down.
    let alt = ((surf_z as f64 - cfg.base_height as f64) / t_height as f64).max(0.0);
    // Per-column jitter scatters the climate values within a small band so biome
    // borders break up into a speckled transition (à la Minecraft) instead of a
    // crisp line. Deterministic per column, so every pass agrees on the result.
    pub(crate) const BIOME_DITHER: f64 = 0.16;
    let jw = (rand01(hash2(wx, wy, cfg.seed ^ 0x00BE)) - 0.5) * BIOME_DITHER;
    let jm = (rand01(hash2(wx, wy, cfg.seed ^ 0x00BF)) - 0.5) * BIOME_DITHER;
    let warmth = temp - alt * 1.6 + jw;
    let moist = moist + jm;
    if warmth < -0.28 { 2 }                                 // snow (cold / high)
    else if warmth > 0.18 && moist < -0.05 { 1 }            // desert (hot & dry)
    else { 0 }                                              // grassland
}

/// Max absolute surface-height difference to the 4-connected neighbours — a cheap
/// slope measure. Steep columns (≥ `CLIFF_SLOPE`) expose bare rock instead of soil.
#[inline]
pub(crate) fn column_slope(heights: &[u16], bw: usize, bh: usize, wx: i32, wy: i32) -> i32 {
    let h = heights[wy as usize * bw + wx as usize] as i32;
    let mut maxd = 0;
    for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
        let (nx, ny) = (wx + dx, wy + dy);
        if nx < 0 || ny < 0 || nx as usize >= bw || ny as usize >= bh { continue; }
        let nh = heights[ny as usize * bw + nx as usize] as i32;
        maxd = maxd.max((h - nh).abs());
    }
    maxd
}

/// Surface steeper than this (blocks of drop to a neighbour) shows bare stone.
pub(crate) const CLIFF_SLOPE: i32 = 2;

/// Surface block + paint for a dry-land column of the given (already-resolved) biome.
pub(crate) fn surface_block(biome: u8, cfg: &NaturalConfig, surf_z: usize, snowline: f64, near_water: bool, wx: i32, wy: i32) -> (u8, u8) {
    match biome {
        1 => (4, 0),                       // desert sand
        2 => (8, 9),                       // snow: grass painted white
        3 => (10, 0),                      // lava: charred stone
        _ => {
            if near_water { return (4, 0); }                                 // beach
            if cfg.snow_caps && surf_z as f64 >= snowline { return (8, 9); } // alpine snow cap
            // Subtle grass mottling for a less flat look.
            let r = rand01(hash2(wx, wy, cfg.seed ^ 0x00A5));
            if r < 0.14 { (8, 31) } else if r < 0.28 { (8, 22) } else { (8, 0) }
        }
    }
}

/// Fill one chunk's terrain body: bedrock, stone+caves+ore, soft layer, surface, water.
pub(crate) fn fill_chunk_terrain(
    data: &mut [u8],
    cx: usize, cy: usize, wc: usize,
    heights: &[u16],
    cfg: &NaturalConfig,
    noise: &ClassicNoise,
    t_height: usize,
) {
    if cfg.biome_mode == 0 && cfg.biome == BIOME_CLASSIC {
        fill_classic_biome_chunk(data, cx, cy, wc, heights, cfg, noise, t_height);
        return;
    }
    let bw = wc * 16;
    let bh = heights.len() / bw;
    let snowline = cfg.base_height as f64 + (t_height as f64) * relief_factor(cfg) * 0.60;
    let classic_caves = cfg.cave_style == 1 && cfg.cave_density > 0;
    let seedf = cfg.seed as f64;
    for lx in 0..16usize {
        for ly in 0..16usize {
            let wx = (cx * 16 + lx) as i32;
            let wy = (cy * 16 + ly) as i32;
            let surf_z = heights[(wy as usize) * bw + wx as usize] as usize;
            let b = biome_at(wx, wy, surf_z, cfg, t_height); // resolved per-column biome

            // Standing-water level for this column (lakes/ocean + rivers).
            let mut water_level = cfg.water_z;
            if river_here(wx as f64, wy as f64, cfg) {
                water_level = water_level.max(cfg.base_height as i32 - 1);
            }
            let underwater = (surf_z as i32) <= water_level;
            let near_water = water_level >= 0 && (surf_z as i32) <= water_level + 2;
            // Steep, dry columns expose bare rock (cliff faces, rocky mountainsides).
            let cliff = !underwater && !near_water && column_slope(heights, bw, bh, wx, wy) >= CLIFF_SLOPE;

            chunk_set(data, lx, ly, 0, 1); // bedrock

            let soft_start = surf_z.saturating_sub(4);
            let soft_bt: u8 = if cliff {
                2
            } else {
                match b {
                    1 => 4,
                    3 => 2,
                    _ => if near_water { 4 } else { 3 },
                }
            };

            // Body of the column with caves + ore.
            // Classic caves carve only the deeper band so the surface stays supported.
            let cave_top = surf_z.saturating_sub(6);
            for z in 1..surf_z {
                let mut bt = if z < soft_start {
                    ore_block(wx, wy, z as i32, surf_z, cfg)
                } else {
                    soft_bt
                };
                if classic_caves {
                    // Classic 3D-noise caves: air where the noise is non-positive,
                    // dark-stone lining where it is barely positive (keeps natural
                    // ore in the rest of the rock).
                    if z >= 2 && z < cave_top {
                        match classic_cave_block(noise, wx, wy, z as i32, 1.0, seedf) {
                            0 => {
                                if cfg.caverns && (z as i32) <= cfg.base_height as i32 / 4 + 2 {
                                    bt = 23; // lava floor deep down
                                } else {
                                    bt = 0;  // open cave
                                }
                            }
                            10 if z < soft_start => bt = 10, // dark-stone vein lining
                            _ => {}
                        }
                    }
                } else if z >= 2 && z + 2 < surf_z && carve_cave(wx as f64, wy as f64, z as f64, cfg) {
                    // Spaghetti tunnels never touch the top two layers.
                    if cfg.caverns && (z as i32) <= cfg.base_height as i32 / 4 + 2 {
                        bt = 23; // lava floor deep in caverns
                    } else {
                        bt = 0;  // open air
                    }
                }
                if bt != 0 { chunk_set(data, lx, ly, z, bt); }
            }

            // Surface block.
            if underwater {
                let bed = match b { 3 => 2, _ => 4 };
                chunk_set(data, lx, ly, surf_z, bed);
            } else if cliff {
                chunk_set(data, lx, ly, surf_z, 2); // bare rock on steep faces
            } else {
                let (bt, paint) = surface_block(b, cfg, surf_z, snowline, near_water, wx, wy);
                chunk_set(data, lx, ly, surf_z, bt);
                if paint > 0 { chunk_set_paint(data, lx, ly, surf_z, paint); }
            }

            // Standing water / ice / lava fill.
            // Only fill columns whose surface is submerged (underwater), unless
            // flood_caves is set — that preserves rivers/lakes while keeping inland
            // cave voids dry.
            if water_level >= 0 && (underwater || cfg.flood_caves) {
                let fill_bt = match b { 2 => 15, 3 => 23, _ => 20 };
                let top = (water_level as usize).min(t_height - 1);
                for z in 1..=top {
                    if chunk_get(data, lx, ly, z) == 0 {
                        chunk_set(data, lx, ly, z, fill_bt);
                    }
                }
            }
        }
    }
}

/// True where the Classic Hills surface is a bare-rock outcrop rather than soil.
/// Driven by the classic skin noise: where the holey dirt skin "holes out" at the
/// surface, that column is exposed rock. Shared by the fill + the preview so they
/// agree on where the top-down stone patches appear.
#[inline]
pub(crate) fn classic_biome_rocky(noise: &ClassicNoise, wx: i32, wy: i32, surf_z: i32, seed: f64) -> bool {
    classic_skin_block(noise, wx, wy, surf_z, seed) == 0
}

/// Classic Hills biome column fill: the legacy stone body + classic caves + the
/// bumpy, overhung holey dirt skin. Soil columns are capped with grass so the
/// natural decoration pass (trees, vegetation, structures) still finds a grassy
/// top; rock-outcrop columns (`classic_biome_rocky`) are solid stone capped with
/// stone, giving exposed stone patches visible from directly above. Shares the
/// classic noise helpers with the Classic terrain tab.
pub(crate) fn fill_classic_biome_chunk(
    data: &mut [u8],
    cx: usize, cy: usize, wc: usize,
    heights: &[u16],
    cfg: &NaturalConfig,
    noise: &ClassicNoise,
    t_height: usize,
) {
    let bw = wc * 16;
    let s = t_height as f64 / 64.0;
    let skin = (6.0 * s).round() as i32;
    let cave_margin = (16.0 * s).round() as i32;
    let seed = cfg.seed as f64;
    let gen_caves = cfg.cave_density > 0;
    for lx in 0..16usize {
        for ly in 0..16usize {
            let wx = (cx * 16 + lx) as i32;
            let wy = (cy * 16 + ly) as i32;
            let h = heights[(wy as usize) * bw + wx as usize] as i32;
            chunk_set(data, lx, ly, 0, 1); // bedrock
            let formation = h - skin;

            // Standing water (lakes/ocean + rivers) — classic terrain with modern water.
            let mut water_level = cfg.water_z;
            if river_here(wx as f64, wy as f64, cfg) {
                water_level = water_level.max(cfg.base_height as i32 - 1);
            }
            let underwater = h <= water_level;
            let near_water = water_level >= 0 && h <= water_level + 2;

            // Rock outcrops are solid stone in the skin zone (no holes → no floating
            // cap); soil columns keep the holey dirt skin.
            let rocky = classic_biome_rocky(noise, wx, wy, h, seed) && !underwater;
            for y in 1..h {
                let bt: u8 = if y < formation {
                    if gen_caves && y > (h % 2 + 1) && y < formation - cave_margin {
                        classic_cave_block(noise, wx, wy, y, 1.0, seed)
                    } else {
                        2
                    }
                } else if rocky {
                    2
                } else {
                    classic_skin_block(noise, wx, wy, y, seed)
                };
                if bt != 0 { chunk_set(data, lx, ly, y as usize, bt); }
            }
            if underwater {
                chunk_set(data, lx, ly, h as usize, 4); // sandy lake/sea bed
            } else if rocky {
                chunk_set(data, lx, ly, h as usize, 2); // stone outcrop cap
            } else {
                // Soil column: guarantee the cap rests on dirt (the holey skin can
                // leave a hole directly beneath the surface).
                if h > 1 && chunk_get(data, lx, ly, (h - 1) as usize) == 0 {
                    chunk_set(data, lx, ly, (h - 1) as usize, 3);
                }
                chunk_set(data, lx, ly, h as usize, if near_water { 4 } else { 8 }); // beach / grass
            }

            // Fill the column with water up to the standing-water level.
            if water_level >= 0 && (underwater || cfg.flood_caves) {
                let top = (water_level as usize).min(t_height - 1);
                for z in 1..=top {
                    if chunk_get(data, lx, ly, z) == 0 {
                        chunk_set(data, lx, ly, z, 20);
                    }
                }
            }
        }
    }
}

pub(crate) fn place_cactus(gen: &mut WorldGen, wx: i32, wy: i32, sz: i32, h: u64) {
    let ch = 2 + (h % 3) as i32;
    for i in 1..=ch {
        if sz + i >= gen.t_height as i32 { break; }
        gen.put(wx, wy, sz + i, 16, 22);
    }
}

pub(crate) fn place_boulder(gen: &mut WorldGen, wx: i32, wy: i32, sz: i32, h: u64) {
    let bt = if h & 1 == 0 { 2 } else { 14 };
    for dz in 1..=2i32 {
        let r = 2 - dz;
        for di in -r..=r {
            for dj in -r..=r {
                if di * di + dj * dj <= r * r && !gen.column_is_water(wx + di, wy + dj) {
                    gen.set(wx + di, wy + dj, sz + dz, bt);
                }
            }
        }
    }
}

pub(crate) fn decorate(gen: &mut WorldGen, heights: &[u16], cfg: &NaturalConfig) {
    let bw = gen.wc * 16;
    let bh = gen.hc * 16;
    for wy in 0..bh as i32 {
        for wx in 0..bw as i32 {
            let surf_z = heights[(wy as usize) * bw + wx as usize] as i32;
            let b = biome_at(wx, wy, surf_z as usize, cfg, gen.t_height); // resolved per-column biome
            let on = gen.get(wx, wy, surf_z);
            let above = gen.get(wx, wy, surf_z + 1);
            if above != 0 { continue; }        // occupied / underwater → never decorate
            if gen.column_is_water(wx, wy) { continue; }

            // Trees & cacti (reuse the editor's natural canopy generators).
            if cfg.tree_density_denom > 0 {
                let h = hash2(wx, wy, cfg.seed ^ 0x7777);
                if on == 8 && h.is_multiple_of(cfg.tree_density_denom) {
                    // Need vertical headroom for trunk + canopy.
                    if surf_z + 10 < gen.t_height as i32 {
                        let mut rng = Rng64::new(h | 1);
                        if b == 2 {
                            // Snow biome: frosted (white/light-gray) pine canopy.
                            let leaf = SNOW_LEAF_PAINTS[rng.range(0, 1) as usize];
                            place_pine_tree(gen, wx, wy, surf_z + 1, &mut rng, Some(leaf));
                        } else {
                            // Trunks 3–5 logs, varied leaf shade.
                            let trunk_h = rng.range(3, 5);
                            let leaf = NORMAL_LEAF_PAINTS[rng.range(0, 3) as usize];
                            place_normal_tree(gen, wx, wy, surf_z + 1, trunk_h, leaf);
                        }
                    }
                    continue;
                }
                if b == 1 && on == 4 && h.is_multiple_of(cfg.tree_density_denom * 2) {
                    place_cactus(gen, wx, wy, surf_z, h);
                    continue;
                }
            }

            // Ground vegetation.
            if cfg.vegetation > 0 && on == 8 {
                let h = hash2(wx, wy, cfg.seed ^ 0x1234);
                let r = rand01(h);
                let lush = if cfg.vegetation >= 2 { 1.0 } else { 0.45 };
                if r < 0.045 * lush {
                    // Cold flowers (white/blue) in snow, the warm palette elsewhere.
                    let paint = if b == 2 {
                        SNOW_FLOWER_PAINTS[((h >> 8) as usize) % SNOW_FLOWER_PAINTS.len()]
                    } else {
                        FLOWER_PAINTS[((h >> 8) as usize) % FLOWER_PAINTS.len()]
                    };
                    gen.put(wx, wy, surf_z + 1, 73, paint); // flower sprite sits above grass
                } else if r < (0.045 + if rand01(hash2(wx >> 3, wy >> 3, cfg.seed ^ 0x5678)) > 0.5 { 0.45 } else { 0.08 }) * lush {
                    // Weeds (11) are a solid grass variant — replace the surface block
                    // so they sit flush with the grass instead of floating above it.
                    // Painted white in snow so they match the snowy grass.
                    let weed_paint = if b == 2 { 9 } else { 0 };
                    gen.put(wx, wy, surf_z, 11, weed_paint);
                } else if r < 0.114 * lush {
                    place_boulder(gen, wx, wy, surf_z, h);
                }
            }
        }
    }
}

// ── Structures ─────────────────────────────────────────────────────────────────

/// (min, max) surface z over a rectangular footprint, or None if out of bounds.
pub(crate) fn pad_levels(heights: &[u16], bw: usize, bh: usize, x0: i32, y0: i32, w: i32, d: i32) -> Option<(i32, i32)> {
    let (mut mn, mut mx) = (i32::MAX, i32::MIN);
    for yy in y0..y0 + d {
        for xx in x0..x0 + w {
            if xx < 0 || yy < 0 || xx as usize >= bw || yy as usize >= bh { return None; }
            let z = heights[(yy as usize) * bw + xx as usize] as i32;
            mn = mn.min(z); mx = mx.max(z);
        }
    }
    Some((mn, mx))
}

/// Build a solid foundation up to `base_z` and clear terrain/vegetation above it.
pub(crate) fn prep_pad(gen: &mut WorldGen, heights: &[u16], bw: usize, x0: i32, y0: i32, w: i32, d: i32, base_z: i32, floor_bt: u8) {
    for yy in y0..y0 + d {
        for xx in x0..x0 + w {
            if xx < 0 || yy < 0 || xx as usize >= bw || yy as usize >= gen.hc * 16 { continue; }
            let s = heights[(yy as usize) * bw + xx as usize] as i32;
            for z in (s + 1)..=base_z { gen.set(xx, yy, z, floor_bt); }
            for z in (base_z + 1)..(base_z + 9) { gen.set(xx, yy, z, 0); }
        }
    }
}

// Weathered-gray paint shades for masonry (paint 18/27/36 = 80/60/40% gray).
pub(crate) const GRAY_PAINTS: [u8; 3] = [18, 27, 36];

/// Place a brick block tinted a natural weathered gray (so structures read as
/// stone masonry rather than the default red brick). Non-brick blocks pass through.
#[inline]
pub(crate) fn set_brick(gen: &mut WorldGen, x: i32, y: i32, z: i32, gray: u8) {
    gen.set(x, y, z, 13);
    gen.set_paint(x, y, z, gray);
}

pub(crate) fn build_cabin(gen: &mut WorldGen, heights: &[u16], bw: usize, x0: i32, y0: i32, base_z: i32) {
    let (w, d) = (6, 5);
    prep_pad(gen, heights, bw, x0, y0, w, d, base_z, 7);
    let wall_h = 4;
    for yy in y0..y0 + d { for xx in x0..x0 + w { gen.set(xx, yy, base_z, 7); } } // floor
    for z in 1..=wall_h {
        for xx in x0..x0 + w {
            gen.set(xx, y0, base_z + z, 7);
            gen.set(xx, y0 + d - 1, base_z + z, 7);
        }
        for yy in y0..y0 + d {
            gen.set(x0, yy, base_z + z, 7);
            gen.set(x0 + w - 1, yy, base_z + z, 7);
        }
    }
    let dx = x0 + w / 2;
    gen.set(dx, y0, base_z + 1, 66); // door
    gen.set(dx, y0, base_z + 2, 70); // door top
    gen.set(x0, y0 + d / 2, base_z + 2, 58);          // windows
    gen.set(x0 + w - 1, y0 + d / 2, base_z + 2, 58);
    let roof_z = base_z + wall_h + 1;
    for xx in (x0 - 1)..(x0 + w + 1) {
        for yy in (y0 - 1)..(y0 + d + 1) { gen.set(xx, yy, roof_z, 56); }
    }
    for xx in x0..x0 + w {
        for yy in (y0 + 1)..(y0 + d - 1) { gen.set(xx, yy, roof_z + 1, 56); }
    }
    gen.set(x0 + w / 2, y0 + d / 2, base_z + wall_h, 72); // interior light
}

pub(crate) fn build_well(gen: &mut WorldGen, heights: &[u16], bw: usize, x0: i32, y0: i32, base_z: i32, gray: u8) {
    let (w, d) = (3, 3);
    prep_pad(gen, heights, bw, x0, y0, w, d, base_z, 2);
    for yy in y0..y0 + d {
        for xx in x0..x0 + w {
            let edge = xx == x0 || xx == x0 + w - 1 || yy == y0 || yy == y0 + d - 1;
            if edge { set_brick(gen, xx, yy, base_z + 1, gray); }
            else { gen.set(xx, yy, base_z, 20); }
        }
    }
    let posts = [(x0, y0), (x0 + w - 1, y0), (x0, y0 + d - 1), (x0 + w - 1, y0 + d - 1)];
    for (px, py) in posts { for z in 2..=3 { gen.set(px, py, base_z + z, 21); } }
    for yy in y0..y0 + d { for xx in x0..x0 + w { gen.set(xx, yy, base_z + 4, 56); } }
}

pub(crate) fn build_tower(gen: &mut WorldGen, heights: &[u16], bw: usize, x0: i32, y0: i32, base_z: i32, h: u64, gray: u8) {
    let (w, d) = (4, 4);
    prep_pad(gen, heights, bw, x0, y0, w, d, base_z, 13);
    let th = 9 + (h % 5) as i32;
    for z in 1..=th {
        for xx in x0..x0 + w {
            for yy in y0..y0 + d {
                let edge = xx == x0 || xx == x0 + w - 1 || yy == y0 || yy == y0 + d - 1;
                if edge { set_brick(gen, xx, yy, base_z + z, gray); }
                else { gen.set(xx, yy, base_z + z, 0); }
            }
        }
    }
    for xx in x0..x0 + w {
        for yy in y0..y0 + d {
            let edge = xx == x0 || xx == x0 + w - 1 || yy == y0 || yy == y0 + d - 1;
            if edge && ((xx + yy) & 1 == 0) { set_brick(gen, xx, yy, base_z + th + 1, gray); }
        }
    }
    gen.set(x0 + 1, y0 + 1, base_z + th, 72); // beacon light
    gen.set(x0 + w / 2, y0, base_z + 1, 0);   // doorway
    gen.set(x0 + w / 2, y0, base_z + 2, 0);
}

pub(crate) fn build_ruins(gen: &mut WorldGen, x0: i32, y0: i32, base_z: i32, h: u64, mat: u8, gray: u8) {
    let cols = 4 + (h % 4) as i32;
    let mut hh = h;
    let nextr = |hh: &mut u64, m: i32| -> i32 {
        *hh = hh.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((*hh >> 33) as usize % m as usize) as i32
    };
    for _ in 0..cols {
        let px = x0 + nextr(&mut hh, 6);
        let py = y0 + nextr(&mut hh, 6);
        let ch = 2 + nextr(&mut hh, 5);
        for z in 1..=ch {
            if mat == 13 { set_brick(gen, px, py, base_z + z, gray); }
            else { gen.set(px, py, base_z + z, mat); }
        }
        if hh & 1 == 0 { gen.set(px, py, base_z + ch + 1, 14); } // slate capstone
    }
    for _ in 0..cols * 2 {
        let px = x0 + nextr(&mut hh, 7);
        let py = y0 + nextr(&mut hh, 7);
        gen.set(px, py, base_z + 1, 14); // slate rubble
    }
}

pub(crate) fn build_pyramid(gen: &mut WorldGen, heights: &[u16], bw: usize, x0: i32, y0: i32, base_z: i32) {
    let size = 9;
    prep_pad(gen, heights, bw, x0, y0, size, size, base_z, 4);
    let layers = size / 2 + 1;
    for l in 0..layers {
        let z = base_z + 1 + l;
        for yy in (y0 + l)..(y0 + size - l) {
            for xx in (x0 + l)..(x0 + size - l) {
                gen.set(xx, yy, z, 4); // natural sand (unpainted)
            }
        }
    }
    let (cx, cy) = (x0 + size / 2, y0 + size / 2);
    gen.set(cx, cy, base_z + 1, 71);                       // hidden treasure
    for dz in 1..=2 { gen.set(cx, cy, base_z + 1 + dz, 0); }
}

pub(crate) fn try_place_structure(gen: &mut WorldGen, heights: &[u16], bw: usize, bh: usize, ax: i32, ay: i32, cfg: &NaturalConfig, h: u64) {
    let fp = 9;
    let (mn, mx) = match pad_levels(heights, bw, bh, ax, ay, fp, fp) { Some(v) => v, None => return };
    if mx - mn > 3 { return; }                              // require flat-ish ground
    if cfg.water_z >= 0 && mn <= cfg.water_z + 1 { return; } // keep clear of standing water
    if river_here(ax as f64 + 4.0, ay as f64 + 4.0, cfg) { return; }

    let cz = heights[(ay as usize + 4) * bw + (ax as usize + 4)] as i32;
    if gen.get(ax + 4, ay + 4, cz) == 0 { return; }

    let base_z = mx;
    let gray = GRAY_PAINTS[(h % 3) as usize];
    let pick = h % 100;
    match cfg.biome {
        1 => { if pick < 45 { build_pyramid(gen, heights, bw, ax, ay, base_z); }
               else { build_ruins(gen, ax, ay, mn, h, 4, gray); } }
        3 => { build_ruins(gen, ax, ay, mn, h, 10, gray); }
        _ => {
            if pick < 30 { build_cabin(gen, heights, bw, ax, ay, base_z); }
            else if pick < 50 { build_well(gen, heights, bw, ax, ay, base_z, gray); }
            else if pick < 72 { build_tower(gen, heights, bw, ax, ay, base_z, h, gray); }
            else { build_ruins(gen, ax, ay, mn, h, 13, gray); }
        }
    }
}

pub(crate) fn place_structures(gen: &mut WorldGen, heights: &[u16], cfg: &NaturalConfig) {
    if cfg.structures == 0 { return; }
    let bw = gen.wc * 16;
    let bh = gen.hc * 16;
    let spacing: i32 = if cfg.structures >= 2 { 44 } else { 76 };
    let prob = if cfg.structures >= 2 { 0.6 } else { 0.42 };
    let mut gy = spacing / 2;
    while gy < bh as i32 {
        let mut gx = spacing / 2;
        while gx < bw as i32 {
            let h = hash2(gx, gy, cfg.seed ^ 0xBEEF);
            if rand01(h) < prob {
                let ax = gx + (((h >> 8) as usize % 11) as i32 - 5);
                let ay = gy + (((h >> 20) as usize % 11) as i32 - 5);
                try_place_structure(gen, heights, bw, bh, ax, ay, cfg, h);
            }
            gx += spacing;
        }
        gy += spacing;
    }
}

pub(crate) fn place_clouds(gen: &mut WorldGen, cfg: &NaturalConfig) {
    if !cfg.clouds { return; }
    let bw = gen.wc * 16;
    let bh = gen.hc * 16;
    let cz = gen.t_height as i32 - 4;
    if cz < 2 { return; }
    let sf = natural_sf(cfg.seed) * 0.5 + 9.0;
    for wy in 0..bh as i32 {
        for wx in 0..bw as i32 {
            let n = fbm2((wx as f64 + sf) / 42.0, (wy as f64 + sf) / 42.0, 3);
            if n > 0.42 {
                gen.set_if_air(wx, wy, cz, 19);
                if n > 0.6 { gen.set_if_air(wx, wy, cz - 1, 19); }
            }
        }
    }
}

/// Biome id for the "Classic Hills" biome: legacy Eden terrain shape (rolling
/// Perlin hills) with the classic holey dirt skin (exposed stone) and classic caves.
pub(crate) const BIOME_CLASSIC: u8 = 4;

/// Map a `NaturalConfig` onto a `ClassicConfig` so the stable classic heightmap /
/// cave / skin routines can drive the Classic Hills biome inside the natural
/// pipeline. Roughness picks the legacy `variance`; caves follow `cave_density`.
pub(crate) fn classic_cfg_for_natural(cfg: &NaturalConfig) -> ClassicConfig {
    ClassicConfig {
        seed: cfg.seed,
        variance: (1.0 + cfg.roughness * 4.0).clamp(1.0, 6.0),
        base_height: cfg.base_height,
    }
}

/// Whole-world procedural pipeline. Fills `chunks` (row-major cy*wc+cx) and
/// returns the surface z at the world centre (for spawn placement).
pub(crate) fn generate_natural_world(
    chunks: &mut Vec<Vec<u8>>,
    wc: usize, hc: usize,
    cfg: &NaturalConfig,
    t_height: usize,
    progress: &mut dyn FnMut(&str, f32),
) -> usize {
    let bw = wc * 16;
    let bh = hc * 16;

    // Classic-noise generator + derived config, used by the "Classic Hills" biome
    // (legacy heightmap / surface skin) and the classic cave style.
    let classic_noise = ClassicNoise::new(cfg.seed);
    let ccfg = classic_cfg_for_natural(cfg);

    // 1. Global heightmap (single source of truth for cross-chunk features). Each row is an
    // independent noise sample, so this parallelizes cleanly over rows.
    let mut heights = vec![0u16; bw * bh];
    heights.par_chunks_mut(bw).enumerate().for_each(|(wy, row)| {
        for (wx, h_out) in row.iter_mut().enumerate() {
            *h_out = if cfg.biome == BIOME_CLASSIC {
                let h = classic_height(&classic_noise, wx as f64, wy as f64, &ccfg, t_height) as f64;
                let h = river_carved_height(h, wx as f64, wy as f64, cfg);
                (h.round() as i32).clamp(2, (t_height - 6) as i32) as u16
            } else {
                terrain_height(wx as f64, wy as f64, cfg, t_height) as u16
            };
        }
    });
    progress("Shaping terrain", 0.08);

    // 1b. Water mask — which columns end up under standing water (lake/ocean/river).
    //     Used so vegetation and boulders never sit on or overhang water.
    let mut water_mask = vec![false; bw * bh];
    if cfg.water_z >= 0 || cfg.rivers {
        water_mask.par_chunks_mut(bw).enumerate().for_each(|(wy, row)| {
            for (wx, w_out) in row.iter_mut().enumerate() {
                let surf = heights[wy * bw + wx] as i32;
                let mut wl = cfg.water_z;
                if river_here(wx as f64, wy as f64, cfg) {
                    wl = wl.max(cfg.base_height as i32 - 1);
                }
                if surf <= wl { *w_out = true; }
            }
        });
    }

    progress("Filling chunks", 0.12);

    // 2. Per-chunk column fill (cache-friendly, continuous noise across borders). Chunks are
    // independent Vec<u8>s at disjoint indices, so fill each one in parallel, a batch of whole rows
    // at a time so progress and cancel are observed between batches.
    if !fill_chunks_batched(chunks, wc, progress, 0.12, 0.80, |ci, chunk| {
        fill_chunk_terrain(chunk, ci % wc, ci / wc, wc, &heights, cfg, &classic_noise, t_height);
    }) { return 0; }

    // 3. Cross-chunk features (trees, vegetation, structures, clouds).
    {
        let mut gen = WorldGen { chunks, wc, hc, t_height, water_mask: &water_mask };
        decorate(&mut gen, &heights, cfg);
        progress("Planting & decorating", 0.88);
        if gen_cancelled() { return 0; }
        place_structures(&mut gen, &heights, cfg);
        progress("Building structures", 0.93);
        if gen_cancelled() { return 0; }
        place_clouds(&mut gen, cfg);
    }
    progress("Finishing", 0.95);

    heights[(bh / 2) * bw + bw / 2] as usize
}

/// Build a `NaturalConfig` (and resolve `t_height`) from the raw GUI parameters.
/// Shared by `create_natural_world` and `preview_natural_world` so the two never
/// drift apart.
#[allow(clippy::too_many_arguments)]
pub(crate) fn natural_config_from_params(
    extended_z: bool, seed: u32, base_height: u32,
    roughness_level: u32, erosion_level: u32, terrain_scale_level: u32, extreme: bool,
    water_mode: &str, rivers: bool,
    biome: &str, biome_mode: u32, biome_scale_level: u32, snow_caps: bool,
    tree_density: u32, cave_density: u32, cave_style: u32, caverns: bool, flood_caves: bool,
    ore_density: u32, vegetation: u32, structures: u32, clouds: bool,
) -> (NaturalConfig, usize) {
    let t_height = (if extended_z { 255u32 } else { 63 } + 1) as usize;
    let base_h = (base_height as usize).min(t_height - 10).max(5);
    let roughness = match roughness_level { 0 => 0.0f64, 1 => 0.30, 2 => 0.55, 3 => 0.80, _ => 1.05 };
    let erosion = match erosion_level { 0 => 0.0f64, 1 => 0.45, 2 => 0.75, _ => 1.0 };
    let terrain_scale = match terrain_scale_level { 0 => 70.0f64, 1 => 120.0, 2 => 190.0, _ => 300.0 };
    let mut water_z: i32 = match water_mode {
        "ponds" => base_h as i32 - 8,
        "lakes" => base_h as i32 - 4,
        "ocean" => base_h as i32 - 1,
        _       => -1,
    };
    water_z = water_z.max(-1);
    let biome_id: u8 = match biome { "desert" => 1, "snow" => 2, "lava" => 3, "classic" => 4, _ => 0 };
    let tree_density_denom: u64 = match tree_density { 0 => 0, 1 => 80, 2 => 40, _ => 20 };
    let biome_scale = match biome_scale_level { 0 => 110.0f64, 1 => 200.0, _ => 340.0 };
    let extreme = extreme && extended_z;
    // Mixed mode blends grass/desert/snow only; lava & classic stay single-mode.
    let biome_mode = if biome_id == 4 { 0 } else { biome_mode };
    (NaturalConfig {
        seed, base_height: base_h, roughness, erosion, terrain_scale, extreme, water_z, rivers,
        biome: biome_id, biome_mode, biome_scale, snow_caps,
        tree_density_denom, cave_density, cave_style, caverns, flood_caves,
        ore_density, vegetation, structures, clouds,
    }, t_height)
}

/// Fast top-down preview of a natural world: samples the heightmap, biome and
/// surface colour on a downsampled grid (no chunk fill, caves or decoration) and
/// applies a light height/slope hillshade. Lets the New World dialog show the
/// terrain before committing to a full generate + file write.
#[allow(clippy::too_many_arguments)]
pub(crate) fn preview_natural_world(
    width_chunks: u32, height_chunks: u32, extended_z: bool,
    seed: u32, base_height: u32, roughness_level: u32, erosion_level: u32, terrain_scale_level: u32, extreme: bool,
    water_mode: String, rivers: bool,
    biome: String, biome_mode: u32, biome_scale_level: u32, snow_caps: bool,
    tree_density: u32, cave_density: u32, cave_style: u32, caverns: bool, flood_caves: bool,
    ore_density: u32, vegetation: u32, structures: u32, clouds: bool,
    max_px: u32,
) -> Result<PreviewImage, String> {
    if width_chunks == 0 || height_chunks == 0 { return Err("Dimensions must be at least 1×1 chunk".into()); }
    let (cfg, t_height) = natural_config_from_params(
        extended_z, seed, base_height, roughness_level, erosion_level, terrain_scale_level, extreme,
        &water_mode, rivers, &biome, biome_mode, biome_scale_level, snow_caps,
        tree_density, cave_density, cave_style, caverns, flood_caves, ore_density, vegetation, structures, clouds,
    );
    let bw = (width_chunks * 16) as i32;
    let bh = (height_chunks * 16) as i32;
    let cap = max_px.clamp(32, 512) as i32;
    let step = ((bw.max(bh) + cap - 1) / cap).max(1);
    let pw = ((bw + step - 1) / step).max(1);
    let ph = ((bh + step - 1) / step).max(1);

    let classic_noise = ClassicNoise::new(cfg.seed);
    let ccfg = classic_cfg_for_natural(&cfg);
    let is_classic = cfg.biome_mode == 0 && cfg.biome == BIOME_CLASSIC;
    let snowline = cfg.base_height as f64 + (t_height as f64) * relief_factor(&cfg) * 0.60;
    let sky = 14u8;

    // Surface heights for the sample grid, computed once per sample (the cliff test and the water
    // test both reuse them, rather than re-evaluating the noise for every neighbour).
    let surf_at = |wx: i32, wy: i32| -> i32 {
        if is_classic {
            let h = classic_height(&classic_noise, wx as f64, wy as f64, &ccfg, t_height) as f64;
            (river_carved_height(h, wx as f64, wy as f64, &cfg).round() as i32).clamp(2, (t_height - 6) as i32)
        } else {
            terrain_height(wx as f64, wy as f64, &cfg, t_height)
        }
    };
    let grid = preview_height_grid(bw, bh, step, pw, ph, surf_at);
    let gw = (pw + 2) as usize;

    let mut pixels = vec![0u8; (pw * ph * 4) as usize];
    pixels.par_chunks_mut((pw * 4) as usize).enumerate().for_each(|(py, row)| {
        for pxi in 0..pw as usize {
            let wx = pxi as i32 * step;
            let wy = py as i32 * step;
            let gi = (py + 1) * gw + pxi + 1;
            let surf = grid[gi];

            // Standing water for this column.
            let mut wl = cfg.water_z;
            if river_here(wx as f64, wy as f64, &cfg) { wl = wl.max(cfg.base_height as i32 - 1); }

            let mut rgb = if surf <= wl {
                // Frozen in snow regions, else water/lava.
                let b = biome_at(wx, wy, surf as usize, &cfg, t_height);
                let fill = match b { 2 => 15u8, 3 => 23, _ => 20 };
                block_color(fill, 0, sky)
            } else {
                let b = biome_at(wx, wy, surf as usize, &cfg, t_height);
                // Cliff (steep) → bare rock, matching the generator.
                let maxd = preview_max_slope(&grid, gi, gw, surf);
                // Slope is measured over `step` blocks here, so scale the threshold.
                if maxd >= CLIFF_SLOPE * step.max(1) {
                    block_color(2, 0, sky)
                } else if is_classic {
                    if classic_biome_rocky(&classic_noise, wx, wy, surf, cfg.seed as f64) {
                        block_color(2, 0, sky) // rock outcrop
                    } else {
                        grass_color(sky)
                    }
                } else {
                    let (bt, paint) = surface_block(b, &cfg, surf as usize, snowline, surf <= wl + 2, wx, wy);
                    block_color(bt, paint, sky)
                }
            };

            // Hillshade: brighten high ground, darken low, for readable relief.
            let span = (t_height as f64).max(1.0);
            let t = ((surf as f64 - cfg.base_height as f64) / (span * 0.5)).clamp(-0.6, 0.6);
            let shade = 1.0 + t * 0.45;
            for c in rgb.iter_mut() { *c = (*c as f64 * shade).clamp(0.0, 255.0) as u8; }

            row[pxi * 4..pxi * 4 + 3].copy_from_slice(&rgb);
            row[pxi * 4 + 3] = 255;
        }
    });

    Ok(PreviewImage { width: pw as u32, height: ph as u32, pixels })
}

/// Sentinel for a preview height-grid cell that lies outside the world.
const NO_SAMPLE: i32 = i32::MIN;

/// `(pw+2)×(ph+2)` grid of surface heights for a preview: cell `(i+1, j+1)` is the height at world
/// `(i·step, j·step)`; the one-cell margin holds the neighbours the slope tests read (`NO_SAMPLE`
/// where that neighbour is outside the world). Rows are independent noise samples → rayon.
pub(super) fn preview_height_grid(
    bw: i32, bh: i32, step: i32, pw: i32, ph: i32, surf: impl Fn(i32, i32) -> i32 + Sync,
) -> Vec<i32> {
    let gw = (pw + 2) as usize;
    let mut grid = vec![NO_SAMPLE; gw * (ph + 2) as usize];
    grid.par_chunks_mut(gw).enumerate().for_each(|(j, row)| {
        let wy = (j as i32 - 1) * step;
        if wy < 0 || wy >= bh { return; }
        for (i, out) in row.iter_mut().enumerate() {
            let wx = (i as i32 - 1) * step;
            if wx >= 0 && wx < bw { *out = surf(wx, wy); }
        }
    });
    grid
}

/// Largest height difference between `surf` and its four grid neighbours (the generator's cliff
/// test, measured on the preview's `step`-spaced grid). Neighbours outside the world are skipped.
pub(super) fn preview_max_slope(grid: &[i32], gi: usize, gw: usize, surf: i32) -> i32 {
    [gi - 1, gi + 1, gi - gw, gi + gw].into_iter()
        .map(|n| grid[n])
        .filter(|&h| h != NO_SAMPLE)
        .map(|h| (surf - h).abs())
        .max()
        .unwrap_or(0)
}

/// Generate a procedural natural world file at `path` (`worldgen::create_world`'s Natural arm).
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_natural_world(
    report: &mut dyn FnMut(&str, f32),
    path: String,
    name: String,
    width_chunks: u32,
    height_chunks: u32,
    extended_z: bool,
    seed: u32,
    base_height: u32,
    roughness_level: u32,     // 0=plains 1=rolling 2=hilly 3=rugged 4=jagged
    erosion_level: u32,       // 0=none 1=light 2=medium 3=strong (flattens high-erosion regions)
    terrain_scale_level: u32, // 0=small 1=medium 2=large 3=huge feature size
    extreme: bool,            // 256z only: towering mountain relief
    water_mode: String,       // "none"|"ponds"|"lakes"|"ocean"
    rivers: bool,
    biome: String,            // single-mode biome: "grassland"|"desert"|"snow"|"lava"|"classic"
    biome_mode: u32,          // 0=single 1=mixed (climate blend of grass/desert/snow)
    biome_scale_level: u32,   // 0=small 1=medium 2=large biome regions (mixed mode)
    snow_caps: bool,
    tree_density: u32,        // 0=none 1=sparse 2=normal 3=dense
    cave_density: u32,        // 0=none 1=rare 2=common
    cave_style: u32,          // 0=tunnels 1=classic 3D-noise caves
    caverns: bool,
    flood_caves: bool,        // false=dry caves (default); true=flood caves below water_z
    ore_density: u32,         // 0=none 1=sparse 2=rich
    vegetation: u32,          // 0=none 1=light 2=lush
    structures: u32,          // 0=none 1=sparse 2=common
    clouds: bool,
) -> Result<(), String> {
    if width_chunks == 0 || height_chunks == 0 { return Err("Dimensions must be at least 1×1 chunk".into()); }
    if width_chunks > 128 || height_chunks > 128 { return Err("Maximum world size is 128×128 chunks (2048×2048 blocks)".into()); }

    let chunk_size = if extended_z { 131_072usize } else { 32_768usize };

    let (cfg, t_height) = natural_config_from_params(
        extended_z, seed, base_height, roughness_level, erosion_level, terrain_scale_level, extreme,
        &water_mode, rivers, &biome, biome_mode, biome_scale_level, snow_caps,
        tree_density, cave_density, cave_style, caverns, flood_caves, ore_density, vegetation, structures, clouds,
    );

    create_scaffold(&path, &name, width_chunks, height_chunks, chunk_size, 0, report, |chunks, report| {
        generate_natural_world(chunks, width_chunks as usize, height_chunks as usize, &cfg, t_height, report) as u32
    })
}
