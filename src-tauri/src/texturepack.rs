//! Texture-pack *loading*: unzip a pack of named PNGs (or slice the game's own atlas image), build
//! the grayscale modulation variants, and assemble the one-tile-wide atlas the 3D views sample.
//!
//! The atlas *layout contract* — `TexturePack`, `BLOCK_FACE_TEX`, `face_tile`, `face_color_and_row`,
//! `TILE` — lives in the shared `voxel-core` crate (plan PR-C), because `geometry` renders against
//! it and that layer is `tauri`-free. It is re-exported here so every `texturepack::…` call site in
//! this crate is unchanged; only the image/zip decoding below is app-side.
pub use voxel_core::texture::{TexturePack, TILE};
#[cfg(test)]
pub use voxel_core::texture::{face_color_and_row, BLOCK_FACE_TEX};

use std::collections::HashMap;
use std::io::Read;

/// Known canonical tile names (lowercased, without extension).
pub const KNOWN_TEX_NAMES: &[&str] = &[
    "grass_top", "grass_top2", "grass_side",
    "dirt", "sand", "stone", "bedrock", "dark_stone",
    "tree_side", "tree_vert", "wood", "leaves", "steel", "blocktnt",
    "tnt_side", "tnt_top",
    "brick", "cobblestone", "crystal", "lightbox",
    "ladder", "cloud", "vine", "shingle", "gradient", "ice",
    "glass", "weave", "water", "lava", "trampoline", "firework",
    // 112–127 (new-format blocks): tiles 32–47 of the Emod 64-tile atlas.png.
    "ore_sand", "space_stone", "carpet", "snakeskin", "obsidian", "cheese", "space_dirt",
    "space_grass", "moss", "dark_matter", "space_sand", "snow", "moonrock", "basalt",
    "dark_tile", "algae",
    // Tile 64 of the 128-tile Emod atlas: the 1.x flower patch (block 12 "Grass3 / Old Flower" top).
    "grass_flower",
    // Door slabs (66–70) and the portal front face (75–79): not in the game's `atlas.png`. Supplied
    // as a tall `door.png` / `portal.png` (height = 2 × width) that `split_tall` cuts into halves, or
    // as the four halves by name.
    "door_top", "door_bottom", "portal_top", "portal_bottom",
];

/// Stems of the tall (2:1) images `split_tall` cuts into `<stem>_top` / `<stem>_bottom` tiles.
const TALL_STEMS: &[&str] = &["door", "portal"];

/// Map from canonical (app) tile name → tile index in the game's `atlas.png` — a 32-wide vertical
/// strip of 32×32 tiles (32 tiles stock, 64 in the Emod atlas, whose 32–47 are blocks 112–127).
/// This is the **verified order of the shipped atlas.png** (top→bottom, 0-based):
///
///   0 grass_top, 1 grass_side(color), 2 grass_side, 3 dirt, 4 sand, 5 stone, 6 dark_stone,
///   7 trunk_side, 8 trunk_top, 9 wood, 10 tnt_side(color), 11 tnt_side, 12 tnt_top(color),
///   13 tnt_top, 14 weeds_top, 15 bedrock, 16 leaves, 17 steel, 18 expansion(color),
///   19 brick(color), 20 brick, 21 slate, 22 wallpaper, 23 lamp, 24 ladder, 25 cloud,
///   26 vine(color), 27 shingles, 28 neonsquare, 29 ice, 30 trampoline, 31 firework(color).
///
/// (This differs from the older `Constants.h` `BLOCK_TEXTURES` enum in a few slots — trust the
/// shipped atlas.) For blocks that have a distinct color variant we pick the **color** index; the
/// grayscale modulation variant is derived by us at assembly time. App-name aliases:
/// weeds_top→`grass_top2`, expansion→`blocktnt`, slate→`cobblestone`, wallpaper→`crystal`,
/// lamp→`lightbox`, neonsquare→`gradient` (see the `BLOCK_FACE_TEX` comments).
pub const ATLAS1_MAP: &[(&str, u32)] = &[
    ("grass_top", 0),
    ("grass_side", 1),   // color variant
    ("dirt", 3),
    ("sand", 4),
    ("stone", 5),
    ("dark_stone", 6),
    ("tree_side", 7),
    ("tree_vert", 8),
    ("wood", 9),
    ("tnt_side", 10),    // color variant
    ("tnt_top", 12),     // color variant
    ("grass_top2", 14),  // weeds top
    ("bedrock", 15),
    ("leaves", 16),
    ("steel", 17),
    ("blocktnt", 18),    // expansion (color)
    ("brick", 19),       // color variant
    ("cobblestone", 21), // slate
    ("crystal", 22),     // wallpaper
    ("lightbox", 23),    // lamp
    ("ladder", 24),
    ("cloud", 25),
    ("vine", 26),        // color variant
    ("shingle", 27),     // shingles
    ("gradient", 28),    // neonsquare
    ("ice", 29),
    ("trampoline", 30),
    ("firework", 31),    // color variant
    // 112–127: the Emod atlas (D.2t) grew the strip to 64 tiles with the 2026 game's art — 32–47
    // the full-colour tiles in id order, 48–63 the game's own greyscale copies (unused here: the
    // grayscale rows are derived, as for every tile). A stock 32-tile atlas simply lacks them.
    ("ore_sand", 32),      // 112 Ore Sand
    ("space_stone", 33),   // 113 Space Stone
    ("carpet", 34),        // 114 Carpet
    ("snakeskin", 35),     // 115 Snakeskin
    ("obsidian", 36),      // 116 Obsidian
    ("cheese", 37),        // 117 Cheese
    ("space_dirt", 38),    // 118 Space Dirt
    ("space_grass", 39),   // 119 Space Grass
    ("moss", 40),          // 120 Moss
    ("dark_matter", 41),   // 121 Dark Matter
    ("space_sand", 42),    // 122 Space Sand
    ("snow", 43),          // 123 Snow
    ("moonrock", 44),      // 124 Moonrock
    ("basalt", 45),        // 125 Basalt
    ("dark_tile", 46),     // 126 Dark Tile
    ("algae", 47),         // 127 Algae
    // Tile 64 (the strip is 128 tiles tall now): the 1.x flower patch, block 12's top.
    ("grass_flower", 64),
];

/// Map from canonical tile name → tile index in the game's `atlas2.png` (IS_ATLAS2 blocks). The
/// shipped atlas2 is four groups of 8 animation/edge variants: glass 0–7, weave/fence 8–15,
/// water 16–23, lava 24–31. We use the base (first) tile of each group.
pub const ATLAS2_MAP: &[(&str, u32)] = &[
    ("glass", 0),
    ("weave", 8),
    ("water", 16),
    ("lava", 24),
];

type Tile = image::RgbaImage;

/// Slice a vertical-strip atlas image (width = tile size, height = tile*count) into TILE×TILE
/// tiles and insert the ones named by `map`. Existing entries win (individually-named files take
/// precedence over atlas slices), so this uses `or_insert`.
fn slice_atlas_image(
    bytes: &[u8],
    map: &[(&str, u32)],
    out: &mut HashMap<String, Tile>,
) -> Result<(), String> {
    let img = image::load_from_memory(bytes)
        .map_err(|e| format!("Not a decodable atlas image: {e}"))?
        .to_rgba8();
    let w = img.width();
    let h = img.height();
    if w == 0 || h == 0 || h % w != 0 {
        return Err(format!(
            "Atlas image must be a vertical strip of square tiles (got {w}×{h}; height must be a multiple of width)"
        ));
    }
    let tile_px = w;
    let ntiles = h / w;
    for &(name, idx) in map {
        if idx >= ntiles {
            continue;
        }
        let sub = image::imageops::crop_imm(&img, 0, idx * tile_px, tile_px, tile_px).to_image();
        let resized =
            image::imageops::resize(&sub, TILE, TILE, image::imageops::FilterType::Nearest);
        out.entry(name.to_string()).or_insert(resized);
    }
    Ok(())
}

/// Cut a tall image (height = 2 × width) into `<name>_top` (upper half) and `<name>_bottom` tiles,
/// each resized to TILE×TILE. `Triangle` for the downscale: `Nearest` drops the 1-px rivets on
/// `portal.png` (64×128). Existing entries win (`or_insert`), so a half supplied by name beats the
/// split. Any other aspect ratio is ignored — a door's art is not a strip tile.
fn split_tall(name: &str, bytes: &[u8], out: &mut HashMap<String, Tile>) {
    let Ok(img) = image::load_from_memory(bytes) else { return };
    let img = img.to_rgba8();
    let w = img.width();
    if w == 0 || img.height() != 2 * w {
        return;
    }
    for (suffix, y) in [("top", 0), ("bottom", w)] {
        let half = image::imageops::crop_imm(&img, 0, y, w, w).to_image();
        let resized = image::imageops::resize(&half, TILE, TILE, image::imageops::FilterType::Triangle);
        out.entry(format!("{name}_{suffix}")).or_insert(resized);
    }
}

/// Derive a brightness-normalized grayscale variant of a full-color tile, for use as a paint
/// modulation base. Luminance-flattens each pixel, then scales so the tile's mean opaque
/// luminance maps to a bright neutral (`GRAY_TARGET`) — this keeps texture detail while letting
/// the paint colour dominate the final `paint × gray` product (avoids both "too dark" and
/// "washed out"). Alpha is preserved verbatim.
fn grayscale_tile(rgba: &[u8]) -> Vec<u8> {
    const GRAY_TARGET: f32 = 184.0;
    let lum = |px: &[u8]| 0.299 * px[0] as f32 + 0.587 * px[1] as f32 + 0.114 * px[2] as f32;

    let mut sum = 0.0f32;
    let mut count = 0u32;
    for px in rgba.chunks_exact(4) {
        if px[3] == 0 {
            continue;
        }
        sum += lum(px);
        count += 1;
    }
    let mean = if count > 0 { sum / count as f32 } else { 128.0 };
    let scale = if mean > 1.0 { GRAY_TARGET / mean } else { 1.0 };

    let mut out = vec![0u8; rgba.len()];
    for (px, o) in rgba.chunks_exact(4).zip(out.chunks_exact_mut(4)) {
        let g = (lum(px) * scale).clamp(0.0, 255.0) as u8;
        o[0] = g;
        o[1] = g;
        o[2] = g;
        o[3] = px[3];
    }
    out
}

/// The grayscale base for `door_*` tiles: Emod's *value channel* (`max(r,g,b)`, not normalised), so a
/// painted door has the brightness Emod's recolour (`max(r,g,b)/255 × paint`) gives it. Alpha kept.
fn value_tile(rgba: &[u8]) -> Vec<u8> {
    let mut out = rgba.to_vec();
    for px in out.chunks_exact_mut(4) {
        let v = px[0].max(px[1]).max(px[2]);
        px[0] = v;
        px[1] = v;
        px[2] = v;
    }
    out
}

/// A texture-pack entry is read through this cap, so a zip bomb can't expand without bound.
const MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024;

/// Collect TILE×TILE tiles from a zip texture pack: individually-named PNGs (`stone.png`, …) plus
/// any bundled `atlas.png` / `atlas2.png` (sliced via the game index maps). Named files take
/// precedence over atlas slices for the same block.
fn collect_tiles_from_zip(bytes: &[u8]) -> Result<HashMap<String, Tile>, String> {
    let reader = std::io::Cursor::new(bytes);
    let mut zip = zip::ZipArchive::new(reader).map_err(|e| format!("Not a valid zip: {e}"))?;

    let known_set: std::collections::HashSet<&str> = KNOWN_TEX_NAMES.iter().copied().collect();
    let mut tiles: HashMap<String, Tile> = HashMap::new();
    let mut atlas_bytes: HashMap<String, Vec<u8>> = HashMap::new(); // "atlas" / "atlas2"
    let mut tall_bytes: HashMap<String, Vec<u8>> = HashMap::new(); // "door" / "portal"

    for i in 0..zip.len() {
        let mut entry = match zip.by_index(i) {
            Ok(e) => e,
            Err(_) => continue,
        };
        if entry.is_dir() {
            continue;
        }
        // Strip any leading path components, lowercase, remove extension.
        let raw_name = entry.name().to_string();
        let filename = raw_name.rsplit(['/', '\\']).next().unwrap_or(&raw_name);
        let stem = match filename.rsplit_once('.') {
            Some((s, _ext)) => s.to_lowercase(),
            None => filename.to_lowercase(),
        };

        if stem == "atlas" || stem == "atlas2" {
            if let std::collections::hash_map::Entry::Vacant(e) = atlas_bytes.entry(stem) {
                let mut buf = Vec::new();
                if (&mut entry).take(MAX_ENTRY_BYTES).read_to_end(&mut buf).is_ok() {
                    e.insert(buf);
                }
            }
        } else if TALL_STEMS.contains(&stem.as_str()) {
            if let std::collections::hash_map::Entry::Vacant(e) = tall_bytes.entry(stem) {
                let mut buf = Vec::new();
                if (&mut entry).take(MAX_ENTRY_BYTES).read_to_end(&mut buf).is_ok() {
                    e.insert(buf);
                }
            }
        } else if known_set.contains(stem.as_str()) && !tiles.contains_key(&stem) {
            let mut buf = Vec::new();
            if (&mut entry).take(MAX_ENTRY_BYTES).read_to_end(&mut buf).is_ok() {
                if let Ok(img) = image::load_from_memory(&buf) {
                    let resized = image::imageops::resize(
                        &img.to_rgba8(),
                        TILE,
                        TILE,
                        image::imageops::FilterType::Nearest,
                    );
                    tiles.insert(stem, resized);
                }
            }
        }
    }

    // Split tall door/portal images and slice bundled atlas images last, so individually-named
    // tiles keep precedence.
    for (stem, b) in &tall_bytes {
        split_tall(stem, b, &mut tiles);
    }
    if let Some(b) = atlas_bytes.get("atlas") {
        slice_atlas_image(b, ATLAS1_MAP, &mut tiles)?;
    }
    if let Some(b) = atlas_bytes.get("atlas2") {
        slice_atlas_image(b, ATLAS2_MAP, &mut tiles)?;
    }
    Ok(tiles)
}

/// Assemble a `TexturePack` from collected tiles: row 0 = white sentinel, rows 1..=N = full-color
/// tiles (in `KNOWN_TEX_NAMES` order for a deterministic layout), rows N+1..=2N = their grayscale
/// modulation variants.
fn assemble(tiles: &HashMap<String, Tile>) -> Result<TexturePack, String> {
    // (color_row, rgba) in KNOWN_TEX_NAMES order.
    let mut row_tiles: Vec<(u32, bool, Vec<u8>)> = Vec::new();
    let mut name_to_row: HashMap<String, u32> = HashMap::new();
    let mut next_row: u32 = 1; // row 0 is blank white sentinel

    for &name in KNOWN_TEX_NAMES {
        if let Some(img) = tiles.get(name) {
            name_to_row.insert(name.to_string(), next_row);
            row_tiles.push((next_row, name.starts_with("door_"), img.as_raw().clone()));
            next_row += 1;
        }
    }

    if name_to_row.is_empty() {
        return Err("No recognizable tiles found in the texture pack".to_string());
    }

    let n_color = next_row - 1; // N
    let gray_row_offset = n_color;
    let atlas_rows = 1 + n_color * 2;
    let atlas_w = TILE;
    let atlas_h = TILE * atlas_rows;
    // Row 0 = blank white (all 255). Sampling row 0 → vertex colour passes through unchanged.
    let mut atlas_rgba = vec![255u8; (atlas_w * atlas_h * 4) as usize];

    let row_bytes = TILE as usize * 4;
    let mut blit = |row: u32, data: &[u8]| {
        let y_start = (row * TILE) as usize;
        for y in 0..TILE as usize {
            let src = y * row_bytes;
            let dst = (y_start + y) * atlas_w as usize * 4;
            atlas_rgba[dst..dst + row_bytes].copy_from_slice(&data[src..src + row_bytes]);
        }
    };

    for (row, is_door, tile_data) in &row_tiles {
        blit(*row, tile_data);
        let gray = if *is_door { value_tile(tile_data) } else { grayscale_tile(tile_data) };
        blit(row + gray_row_offset, &gray);
    }

    Ok(TexturePack {
        tile: TILE,
        atlas_rgba,
        atlas_rows,
        gray_row_offset,
        name_to_row,
    })
}

/// Load a texture pack from `path`. Two input formats are accepted:
///   - **Zip** (`.zip`): individually-named PNG tiles (`stone.png`, `textures/Brick.PNG`, …),
///     optionally including bundled `atlas.png` / `atlas2.png` game atlases.
///   - **Atlas image** (`.png`/any image): the game's `atlas.png` (sliced via `ATLAS1_MAP`) or
///     `atlas2.png` (sliced via `ATLAS2_MAP` — chosen when the filename stem is `atlas2`). When a
///     bare `atlas.png` is loaded, a sibling `atlas2.png` in the same folder is picked up
///     automatically so the IS_ATLAS2 blocks (glass/fence/water/lava) are textured too.
/// The format is detected by content (zip magic `PK`), not extension.
pub fn load_pack(path: &str) -> Result<TexturePack, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;

    let tiles = if bytes.starts_with(b"PK") {
        collect_tiles_from_zip(&bytes)?
    } else {
        collect_tiles_from_atlas_image(path, &bytes)?
    };

    assemble(&tiles)
}

/// Slice a bare atlas image. `atlas2*` filenames use `ATLAS2_MAP`; otherwise `ATLAS1_MAP`, and a
/// sibling `atlas2.*` image in the same directory is auto-included.
fn collect_tiles_from_atlas_image(path: &str, bytes: &[u8]) -> Result<HashMap<String, Tile>, String> {
    let p = std::path::Path::new(path);
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();

    let mut tiles: HashMap<String, Tile> = HashMap::new();

    if stem.starts_with("atlas2") {
        slice_atlas_image(bytes, ATLAS2_MAP, &mut tiles)?;
        return Ok(tiles);
    }

    slice_atlas_image(bytes, ATLAS1_MAP, &mut tiles)?;

    // Auto-include siblings (any case/extension) next to atlas.png: `atlas2` (sliced via
    // ATLAS2_MAP) and the tall `door` / `portal` images (split into halves).
    if let Some(dir) = p.parent() {
        if let Ok(rd) = std::fs::read_dir(dir) {
            let mut seen_atlas2 = false;
            for entry in rd.flatten() {
                let ep = entry.path();
                let Some(s) = ep.file_stem().and_then(|s| s.to_str()).map(|s| s.to_lowercase()) else { continue };
                if s == "atlas2" && !seen_atlas2 {
                    seen_atlas2 = true;
                    if let Ok(b) = std::fs::read(&ep) {
                        let _ = slice_atlas_image(&b, ATLAS2_MAP, &mut tiles);
                    }
                } else if TALL_STEMS.contains(&s.as_str()) {
                    if let Ok(b) = std::fs::read(&ep) {
                        split_tall(&s, &b, &mut tiles);
                    }
                }
            }
        }
    }

    Ok(tiles)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_tile(r: u8, g: u8, b: u8) -> Tile {
        image::RgbaImage::from_pixel(TILE, TILE, image::Rgba([r, g, b, 255]))
    }

    #[test]
    fn zip_entries_with_backslash_paths_resolve_to_their_file_name() {
        use std::io::Write;
        let mut png: Vec<u8> = Vec::new();
        solid_tile(10, 20, 30)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let mut zbytes = Vec::new();
        {
            let mut zw = zip::ZipWriter::new(std::io::Cursor::new(&mut zbytes));
            let opts = zip::write::SimpleFileOptions::default();
            // Windows-built packs often store `\` separators.
            zw.start_file("pack\\textures\\stone.png", opts).unwrap();
            zw.write_all(&png).unwrap();
            zw.finish().unwrap();
        }
        let tiles = collect_tiles_from_zip(&zbytes).unwrap();
        assert!(tiles.contains_key("stone"), "got {:?}", tiles.keys().collect::<Vec<_>>());
    }

    #[test]
    fn grayscale_is_achromatic_and_normalized() {
        // A dark-red brick-ish tile: luminance is low, so normalization must brighten it.
        let dark_red = solid_tile(120, 20, 20);
        let gray = grayscale_tile(dark_red.as_raw());
        for px in gray.chunks_exact(4) {
            assert_eq!(px[0], px[1], "r==g");
            assert_eq!(px[1], px[2], "g==b");
            assert_eq!(px[3], 255, "alpha preserved");
        }
        // Uniform tile → mean maps to GRAY_TARGET (184), so every pixel ≈ 184.
        assert!(
            (gray[0] as i32 - 184).abs() <= 1,
            "expected ~184, got {}",
            gray[0]
        );
    }

    #[test]
    fn grayscale_preserves_alpha() {
        let mut t = solid_tile(200, 200, 200);
        t.get_pixel_mut(0, 0).0[3] = 0; // one transparent pixel
        let gray = grayscale_tile(t.as_raw());
        assert_eq!(gray[3], 0, "transparent pixel stays transparent");
        assert_eq!(gray[7], 255, "opaque pixel stays opaque");
    }

    #[test]
    fn assemble_doubles_rows_with_gray_offset() {
        let mut tiles: HashMap<String, Tile> = HashMap::new();
        tiles.insert("stone".to_string(), solid_tile(128, 128, 128));
        tiles.insert("brick".to_string(), solid_tile(150, 40, 40));
        tiles.insert("dirt".to_string(), solid_tile(110, 80, 50));
        let pack = assemble(&tiles).unwrap();

        let n = tiles.len() as u32;
        assert_eq!(pack.gray_row_offset, n);
        assert_eq!(pack.atlas_rows, 2 * n + 1, "row 0 sentinel + N color + N gray");

        // A painted face resolves to the grayscale row (color_row + offset), which is achromatic.
        let brick_row = pack.name_to_row["brick"];
        let gray_row = brick_row + pack.gray_row_offset;
        let px = |row: u32| {
            let off = (row * TILE * TILE * 4) as usize; // first pixel of the row
            [pack.atlas_rgba[off], pack.atlas_rgba[off + 1], pack.atlas_rgba[off + 2]]
        };
        let g = px(gray_row);
        assert_eq!(g[0], g[1]);
        assert_eq!(g[1], g[2]);
    }

    #[test]
    fn slice_atlas_rejects_non_strip() {
        // 33×32 is not a vertical strip of square tiles (33 % 32 != 0 after transpose logic;
        // here height 32 % width 33 != 0).
        let img = image::RgbaImage::from_pixel(33, 32, image::Rgba([0, 0, 0, 255]));
        let mut bytes: Vec<u8> = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        let mut out: HashMap<String, Tile> = HashMap::new();
        assert!(slice_atlas_image(&bytes, ATLAS1_MAP, &mut out).is_err());
    }

    #[test]
    fn real_shipped_atlases_load_with_sibling_pickup() {
        // The shipped atlas.png + atlas2.png live in a private dev-only folder; skips when absent.
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../TEST WORLDS/ATLAS");
        let atlas1 = format!("{dir}/atlas.png");
        if !std::path::Path::new(&atlas1).exists() {
            return; // repo asset not present (e.g. slimmed checkout) — skip.
        }
        let pack = load_pack(&atlas1).expect("load shipped atlas.png");

        // 28 atlas1 names + 4 atlas2 names (sibling auto-pickup) = 32 tiles from a stock atlas;
        // the Emod 128-tile atlas adds the 16 new-format tiles (112–127) and the flower patch → 49.
        // The Emod 128-tile atlas adds the 16 new-format tiles (112–127) and the flower patch; the
        // sibling door.png / portal.png (when present) each add two halves.
        let n = pack.gray_row_offset;
        let siblings = ["door", "portal"].iter().filter(|s| std::path::Path::new(&format!("{dir}/{s}.png")).exists()).count() as u32 * 2;
        let base = n - siblings;
        assert!(base == 32 || base == 48 || base == 49, "28 atlas1 (+16 new-format, +flower) + 4 atlas2 sibling tiles + {siblings} door/portal halves, got {n}");
        assert_eq!(pack.atlas_rows, 2 * n + 1);
        for (stem, halves) in [("door", ["door_top", "door_bottom"]), ("portal", ["portal_top", "portal_bottom"])] {
            let present = std::path::Path::new(&format!("{dir}/{stem}.png")).exists();
            for h in halves { assert_eq!(pack.name_to_row.contains_key(h), present, "{h} follows {stem}.png"); }
        }
        if base >= 48 {
            // An unpainted new-format face draws its colour tile untinted (white vertex colour).
            let (rgb, row) = face_color_and_row(&pack, 117, 0, 2, [232, 194, 54]);
            assert_eq!(row, Some(pack.name_to_row["cheese"]));
            assert_eq!(rgb, [255, 255, 255]);
        }

        // Sanity: names present for both atlases.
        for name in ["brick", "dark_stone", "bedrock", "glass", "water", "lava", "weave"] {
            assert!(pack.name_to_row.contains_key(name), "missing tile {name}");
        }

        // A painted brick resolves to an achromatic grayscale row.
        let (_rgb, row) = face_color_and_row(&pack, 13, 5, 0, [0, 0, 0]);
        let row = row.expect("brick tile present");
        let off = (row * TILE * TILE * 4) as usize;
        assert_eq!(pack.atlas_rgba[off], pack.atlas_rgba[off + 1]);
        assert_eq!(pack.atlas_rgba[off + 1], pack.atlas_rgba[off + 2]);
    }

    #[test]
    fn slice_atlas_maps_indices_to_names() {
        // Build a 2-wide? No — strip is width×(width*count). Use width 2, 6 tiles tall (2×12),
        // and fill each tile row with a distinct value so we can verify the index→name mapping.
        let w = 2u32;
        let count = 30u32; // enough to cover brick at index 19
        let mut img = image::RgbaImage::new(w, w * count);
        for idx in 0..count {
            let v = idx as u8;
            for y in 0..w {
                for x in 0..w {
                    img.put_pixel(x, idx * w + y, image::Rgba([v, v, v, 255]));
                }
            }
        }
        let mut bytes: Vec<u8> = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        let mut out: HashMap<String, Tile> = HashMap::new();
        slice_atlas_image(&bytes, ATLAS1_MAP, &mut out).unwrap();

        // brick → index 19; the tile's pixels should all be value 19.
        let brick = out.get("brick").expect("brick sliced");
        assert_eq!(brick.get_pixel(0, 0).0[0], 19);
        // stone → index 5.
        assert_eq!(out.get("stone").unwrap().get_pixel(0, 0).0[0], 5);
    }

    #[test]
    fn new_format_colours_match_blockdefs_ts() {
        // BLOCK_RGB (authoritative) and the TS pre-fetch fallback in blockDefs.ts must not drift.
        let ts = concat!(env!("CARGO_MANIFEST_DIR"), "/../src/blockDefs.ts");
        let Ok(src) = std::fs::read_to_string(ts) else { return };
        let mut seen = 0;
        for line in src.lines() {
            let Some(rest) = line.trim().strip_prefix("{ type: ") else { continue };
            let Some((id, rest)) = rest.split_once(',') else { continue };
            let Ok(id) = id.trim().parse::<usize>() else { continue };
            if !(112..=127).contains(&id) { continue; }
            let nums: Vec<u8> = rest[rest.find("color: [").expect("color") + 8..]
                .split(']').next().unwrap().split(',').map(|n| n.trim().parse().unwrap()).collect();
            assert_eq!(nums, voxel_core::colors::BLOCK_RGB[id].to_vec(), "block {id} drifted from colors.rs");
            seen += 1;
        }
        assert_eq!(seen, 16, "expected all 16 new-format rows in blockDefs.ts");
    }

    fn png_bytes(img: &image::RgbaImage) -> Vec<u8> {
        let mut bytes = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png).unwrap();
        bytes
    }

    /// A `w × 2w` image whose upper half is `top` and lower half is `bottom`.
    fn tall(w: u32, top: [u8; 4], bottom: [u8; 4]) -> Vec<u8> {
        png_bytes(&image::RgbaImage::from_fn(w, 2 * w, |_, y| image::Rgba(if y < w { top } else { bottom })))
    }

    #[test]
    fn split_tall_cuts_a_two_to_one_image_into_named_halves() {
        for w in [32u32, 64] {
            let mut out: HashMap<String, Tile> = HashMap::new();
            split_tall("portal", &tall(w, [200, 0, 0, 255], [0, 0, 200, 255]), &mut out);
            assert_eq!(out.len(), 2);
            let (t, b) = (&out["portal_top"], &out["portal_bottom"]);
            assert_eq!((t.width(), t.height()), (TILE, TILE));
            assert_eq!(t.get_pixel(5, 5).0, [200, 0, 0, 255], "upper half → _top");
            assert_eq!(b.get_pixel(5, 5).0, [0, 0, 200, 255], "lower half → _bottom");
        }
        // Not 2:1 → ignored (a square door.png is not a strip tile); an existing half wins.
        let mut out: HashMap<String, Tile> = HashMap::new();
        split_tall("door", &png_bytes(&image::RgbaImage::new(32, 32)), &mut out);
        assert!(out.is_empty());
        out.insert("door_top".into(), solid_tile(1, 2, 3));
        split_tall("door", &tall(32, [9, 9, 9, 255], [8, 8, 8, 255]), &mut out);
        assert_eq!(out["door_top"].get_pixel(0, 0).0, [1, 2, 3, 255], "a named half keeps precedence");
        assert_eq!(out["door_bottom"].get_pixel(0, 0).0, [8, 8, 8, 255]);
    }

    #[test]
    fn zip_door_and_portal_images_split_but_named_halves_win() {
        use std::io::Write;
        let mut buf = Vec::new();
        {
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let o = zip::write::SimpleFileOptions::default();
            // Zip order puts the tall image *before* the named half: precedence must not depend on it.
            z.start_file("Door.PNG", o).unwrap();
            z.write_all(&tall(32, [10, 20, 30, 255], [40, 50, 60, 255])).unwrap();
            z.start_file("door_top.png", o).unwrap();
            z.write_all(&png_bytes(&solid_tile(7, 7, 7))).unwrap();
            z.start_file("portal.png", o).unwrap();
            z.write_all(&tall(64, [1, 1, 1, 255], [2, 2, 2, 255])).unwrap();
            z.finish().unwrap();
        }
        let tiles = collect_tiles_from_zip(&buf).unwrap();
        assert_eq!(tiles["door_top"].get_pixel(0, 0).0, [7, 7, 7, 255]);
        assert_eq!(tiles["door_bottom"].get_pixel(0, 0).0, [40, 50, 60, 255]);
        assert_eq!(tiles["portal_top"].get_pixel(0, 0).0, [1, 1, 1, 255]);
        let pack = assemble(&tiles).unwrap();
        for n in ["door_top", "door_bottom", "portal_top", "portal_bottom"] { assert!(pack.name_to_row.contains_key(n)); }
    }

    #[test]
    fn door_gray_rows_are_the_value_channel_not_the_normalised_luminance() {
        let mut tiles: HashMap<String, Tile> = HashMap::new();
        tiles.insert("door_bottom".into(), solid_tile(96, 60, 17));
        tiles.insert("stone".into(), solid_tile(96, 60, 17));
        let pack = assemble(&tiles).unwrap();
        let px = |name: &str| {
            let off = ((pack.name_to_row[name] + pack.gray_row_offset) * TILE * TILE * 4) as usize;
            [pack.atlas_rgba[off], pack.atlas_rgba[off + 1], pack.atlas_rgba[off + 2], pack.atlas_rgba[off + 3]]
        };
        assert_eq!(px("door_bottom"), [96, 96, 96, 255], "max(r,g,b), as Emod's recolour");
        assert!((px("stone")[0] as i32 - 184).abs() <= 1, "every other tile keeps the brightness-normalised gray");
    }

    #[test]
    fn sibling_door_and_portal_images_next_to_a_bare_atlas_are_picked_up() {
        let dir = std::env::temp_dir().join(format!("vuencedit-sibling-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A uniform 128-tile strip: enough for every ATLAS1_MAP slot to slice.
        let atlas = image::RgbaImage::from_pixel(32, 32 * 128, image::Rgba([90, 90, 90, 255]));
        std::fs::write(dir.join("atlas.png"), png_bytes(&atlas)).unwrap();
        std::fs::write(dir.join("Door.png"), tall(32, [10, 20, 30, 255], [40, 50, 60, 255])).unwrap();
        std::fs::write(dir.join("portal.png"), tall(64, [1, 1, 1, 255], [2, 2, 2, 255])).unwrap();
        let pack = load_pack(dir.join("atlas.png").to_str().unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        for n in ["door_top", "door_bottom", "portal_top", "portal_bottom", "stone"] {
            assert!(pack.name_to_row.contains_key(n), "missing {n}");
        }
    }

    /// The pack bundled as a Tauri resource must stay loadable and complete: every known tile
    /// (including the door/portal halves, which only the tall PNGs supply) resolves to a row.
    #[test]
    fn bundled_default_pack_loads_with_every_known_tile() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../default-textures/default.zip");
        let pack = load_pack(path).expect("bundled default pack loads");
        for name in KNOWN_TEX_NAMES {
            assert!(pack.name_to_row.contains_key(*name), "default pack is missing tile {name}");
        }
    }
}
