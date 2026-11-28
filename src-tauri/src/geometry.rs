//! The Tauri shell around the shared 3D geometry pipeline.
//!
//! The pipeline itself — per-chunk face-culled/greedy-meshed mesh generation, directional
//! face-shading, night-lighting + baked shadows, voxel picking, and the lamp spatial index —
//! moved to `voxel-core` (plan PR-C): it is pure voxel work, generic over `VoxelView`, and knows
//! nothing about worlds, locks or IPC. What stays here is everything that does — the
//! `RwLock<WorldState>` guards, `LoadedWorld`, the texture pack, the cutaway cap, and the binary
//! IPC envelope.
//!
//! ⚠️ `ObjGeometryResult` is the crate's type, so its `IpcResponse` impl can't live on it (orphan
//! rule) — `ChunkGeometry` below is the newtype that carries the framing. Keep it free of
//! `Serialize`: tauri's blanket `impl<T: Serialize>` would silently win and revert the payload to
//! base64-in-JSON (audit H2).
use crate::{read_ws, AppState};
use voxel_core::geometry::{self, CompactGeometry, LightMode, LightingProfile, ObjGeometryResult, PickResult};
use voxel_core::lamps::{self, LampLight};
use voxel_core::shadow::ShadowMode;

/// IPC newtype over the crate's mesh result — see the module note on why this exists. One variant
/// per wire format: `get_chunk_geometry`'s `format` param picks it per call, which is what lets each
/// app move to v2 on its own schedule (ROADMAP-EDIT 18.14 — VuencEdit asks for v2, VuencLink's own
/// command still serves v1).
pub(crate) enum ChunkGeometry {
    /// v1: non-indexed LE `f32` streams.
    F32(ObjGeometryResult),
    /// v2: compact indexed (`Int16×4` position, `Uint8×4` colour, `Uint16×2` uv, `Uint16`/`Uint32`
    /// index) — see `voxel_core::geometry::CompactGeometry`.
    Compact(CompactGeometry),
}

impl ChunkGeometry {
    fn wire_bytes(&self) -> usize {
        match self { ChunkGeometry::F32(g) => g.wire_bytes(), ChunkGeometry::Compact(g) => g.wire_bytes() }
    }
    fn vertex_counts(&self) -> [u32; 3] {
        match self {
            ChunkGeometry::F32(g) => [g.vertex_count, g.vertex_count_t, g.vertex_count_e],
            ChunkGeometry::Compact(g) => g.streams.each_ref().map(|s| s.vertex_count),
        }
    }
}

/// Scalar half of the binary envelope (audit H2). `lens` gives the byte length of each of the nine
/// buffers, in the order they are concatenated into the body, so the JS side can slice them apart
/// without re-deriving sizes from the vertex counts (`uvs*` are empty when no texture pack is
/// loaded, and `colors_t` is 4 floats per vertex where the others are 3 or 2).
#[derive(serde::Serialize)]
struct ObjGeometryHeader {
    vertex_count: u32,
    vertex_count_t: u32,
    vertex_count_e: u32,
    lens: [u32; 9],
}

/// v2 header. The body is the twelve sections of `CompactGeometry::buffers` — per stream
/// (opaque, transparent, emissive): positions, colours, uvs, indices — each a multiple of 4 bytes, so
/// every section starts 4-aligned in the (4-aligned) body and the JS side views them in place.
/// `format` is what tells the decoder which header it has (v1's has none).
#[derive(serde::Serialize)]
struct CompactGeometryHeader {
    format: u8,
    /// Three-space mesh position; vertices are `origin + position * pos_scale`.
    origin: [f32; 3],
    pos_scale: f32,
    /// 0 = no texture pack. With one, the atlas texture maps the integer UVs with
    /// `repeat = (0.5, 1 / atlas_rows)`.
    atlas_rows: u32,
    streams: [CompactStreamHeader; 3],
}

#[derive(serde::Serialize)]
struct CompactStreamHeader {
    vertex_count: u32,
    index_count: u32,
    index_u32: bool,
    /// Byte lengths of positions, colours, uvs, indices.
    lens: [u32; 4],
}

impl tauri::ipc::IpcResponse for ChunkGeometry {
    fn body(self) -> tauri::Result<tauri::ipc::InvokeResponseBody> {
        match self {
            ChunkGeometry::F32(g) => {
                let bufs = g.buffers();
                let mut lens = [0u32; 9];
                for (i, b) in bufs.iter().enumerate() { lens[i] = b.len() as u32; }
                let header = ObjGeometryHeader {
                    vertex_count: g.vertex_count,
                    vertex_count_t: g.vertex_count_t,
                    vertex_count_e: g.vertex_count_e,
                    lens,
                };
                crate::ipc_envelope(&header, &bufs)
            }
            ChunkGeometry::Compact(g) => {
                let header = CompactGeometryHeader {
                    format: 2,
                    origin: g.origin,
                    pos_scale: 1.0 / geometry::COMPACT_POS_SUBDIV,
                    atlas_rows: g.atlas_rows,
                    streams: g.streams.each_ref().map(|s| CompactStreamHeader {
                        vertex_count: s.vertex_count,
                        index_count: s.index_count,
                        index_u32: s.index_u32,
                        lens: [s.positions.len(), s.colors.len(), s.uvs.len(), s.indices.len()].map(|n| n as u32),
                    }),
                };
                crate::ipc_envelope(&header, &g.buffers())
            }
        }
    }
}

/// Casts a ray through the voxel grid and returns the first non-air block it enters, or `None`.
///
/// Origin and direction are in **Eden** coords (X east, Y south, Z up) — the caller owns the
/// Three.js↔Eden transform, so this stays a pure world-space query usable by any viewport.
#[tauri::command(async)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn pick_block(
    state: tauri::State<'_, AppState>,
    ox: f32, oy: f32, oz: f32,
    dx: f32, dy: f32, dz: f32,
    max_dist: f32,
) -> Result<Option<PickResult>, String> {
    let ws = read_ws(&state);
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    geometry::pick_block_in(world, ox, oy, oz, dx, dy, dz, max_dist)
}

/// Face-culled geometry for a single chunk (16×16 XY × a z band). For the 3D fly-through pane, which
/// streams meshes per chunk near the camera.
///
/// `z_min`/`z_max` (Stage 3 of the 3D-pane crash fix) clip the emitted band; omitted = the full
/// `0..=world_max_z` column, i.e. the pre-Stage-3 behaviour. The frontend sends a camera-relative
/// band so a 256z world doesn't cost 4× a 64z one per chunk; the **cutaway cap is applied here**,
/// not by the caller — `view_cap_z` is backend state (see `set_view_cap`), so composing it server-
/// side keeps the one source of truth. Both only ever *narrow* the range, so they compose by `min`.
/// The frontend still has to invalidate its chunk cache when the cap changes (it does — `viewCapZ`
/// is a `reloadAllChunks()` trigger in FlyView3D), which is why the band itself stays an explicit
/// parameter rather than being derived here too.
///
/// `shadows`: the baked-shadow mode string, `"off" | "classic" | "smooth"` (`ShadowMode`'s serde
/// form); anything else fails the invoke. `gpu` still forces it off (`LightMode::resolve`).
///
/// `format`: 1 (default) = the v1 f32 streams, 2 = the compact indexed v2 (ROADMAP-EDIT 18.14,
/// ~2.5× smaller). VuencEdit's FlyView3D always asks for 2.
#[tauri::command(async)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn get_chunk_geometry(
    state: tauri::State<'_, AppState>,
    cx: i32, cy: i32,
    night: bool, shadows: ShadowMode, sun_t: f32,
    gpu: Option<bool>,
    lamp_radius: Option<f32>,
    lighting_profile: Option<LightingProfile>,
    z_min: Option<i32>, z_max: Option<i32>,
    format: Option<u8>,
) -> Result<ChunkGeometry, String> {
    let compact = match format.unwrap_or(1) {
        1 => false,
        2 => true,
        f => return Err(format!("Unknown geometry format {f}")),
    };
    // Read guard: the lazily-built lamp index is interior-mutable (`LampIndex`), so streaming
    // chunk geometry for the 3D pane never blocks — or is blocked by — other readers.
    let ws = read_ws(&state);
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    let meta = world.meta();
    let mode = LightMode::resolve(
        night, shadows, sun_t,
        gpu.unwrap_or(false), lamp_radius, lighting_profile.unwrap_or_default(),
    );
    // Baked night lamps are only gathered when night survived `resolve` (GPU night uses real point
    // lights on the frontend instead). `LampIndex::lamps_in_region` scans just the handful of chunks
    // this request needs, on demand — interior-mutable, so this whole command needs only a read guard.
    let (sx1, sy1) = (cx * 16, cy * 16);
    let lamps = if mode.night {
        lamps::lamps_with_color(&ws.lamp_index, world, meta, sx1, sy1, sx1 + 15, sy1 + 15, mode.lamp_radius)
    } else {
        Vec::new()
    };

    let t0 = std::time::Instant::now();
    let (sz1, sz2) = geometry::emitted_band(world, z_min, z_max, ws.view_cap_z);
    let pack = ws.texture_pack.as_ref();
    let res = if compact {
        ChunkGeometry::Compact(geometry::chunk_geometry_compact(world, meta, pack, &lamps, cx, cy, mode, z_min, z_max, ws.view_cap_z))
    } else {
        ChunkGeometry::F32(geometry::chunk_geometry(world, meta, pack, &lamps, cx, cy, mode, z_min, z_max, ws.view_cap_z))
    };
    let [vc, vc_t, vc_e] = res.vertex_counts();
    // Stage 0 instrumentation: per-chunk payload size, so a pathological chunk (a tall 256z cliff
    // face can emit >1 M verts / tens of MB) is identifiable next to the frontend's resident-bytes
    // HUD. Debug builds only — `timing_log!` compiles to nothing in release.
    crate::timing_log!(
        "[GEOM] chunk ({},{}) z{}..{} v{} verts {}/{}/{} payload {:.2} MB in {:?}",
        cx, cy, sz1, sz2, if compact { 2 } else { 1 },
        vc, vc_t, vc_e,
        res.wire_bytes() as f64 / (1 << 20) as f64,
        t0.elapsed(),
    );
    drop(ws);
    crate::emod_native::arena_trim(&state); // safe point 2 (37.N5b): never waits
    Ok(res)
}

/// Returns the lamp blocks within `radius` blocks of a point, nearest-first (capped), for the GPU
/// night path. Reads the chunk-keyed lamp index (built lazily), so this is O(nearby lamps) rather
/// than a voxel scan. The frontend assigns the nearest N to a fixed pool of point lights.
#[tauri::command(async)]
pub(crate) fn get_lamps_near(
    state: tauri::State<'_, AppState>,
    x: f32, y: f32, z: f32, radius: f32,
) -> Result<Vec<LampLight>, String> {
    let ws = read_ws(&state);
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    Ok(lamps::lamps_near(&ws.lamp_index, world, world.meta(), x, y, z, radius))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauri::ipc::{IpcResponse, InvokeResponseBody};

    /// The v2 envelope: the header's per-stream `lens` tile the body exactly, and every section starts
    /// 4-aligned (the JS decoder views `Int16`/`Uint16`/`Uint32` arrays in place).
    #[test]
    fn compact_envelope_sections_tile_the_body_aligned() {
        let ws = crate::tests::ws_with(crate::tests::make_bumpy_world_grid(2, 8, |x, y| 10 + (x + y) % 20));
        let world = ws.world.as_ref().unwrap();
        let g = geometry::chunk_geometry_compact(world, world.meta(), None, &[], 1, 0, LightMode::default(), None, None, None);
        assert!(g.streams[0].vertex_count > 0);
        let InvokeResponseBody::Raw(bytes) = ChunkGeometry::Compact(g).body().unwrap() else { panic!("raw body") };
        let hlen = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
        assert_eq!((4 + hlen) % 4, 0, "body starts 4-aligned");
        let h: serde_json::Value = serde_json::from_slice(&bytes[4..4 + hlen]).unwrap();
        assert_eq!(h["format"], 2);
        assert_eq!(h["origin"], serde_json::json!([16.0, 0.0, 0.0]));
        assert_eq!(h["pos_scale"], 1.0 / 16.0);
        let lens: Vec<u64> = h["streams"].as_array().unwrap().iter()
            .flat_map(|s| s["lens"].as_array().unwrap().iter().map(|l| l.as_u64().unwrap()).collect::<Vec<_>>())
            .collect();
        assert_eq!(lens.len(), 12);
        assert!(lens.iter().all(|l| l % 4 == 0), "every section is a multiple of 4 bytes: {lens:?}");
        assert_eq!(lens.iter().sum::<u64>() as usize, bytes.len() - 4 - hlen);
    }

    /// FNV-1a over a chunk's compact payload — every stream's positions, colours, uvs and indices.
    fn mesh_hash(ws: &crate::WorldState, cx: i32, cy: i32, shadows: ShadowMode) -> u64 {
        let world = ws.world.as_ref().unwrap();
        let mode = LightMode::resolve(false, shadows, 0.5, false, None, LightingProfile::default());
        let g = geometry::chunk_geometry_compact(world, world.meta(), None, &[], cx, cy, mode, None, None, None);
        let mut h: u64 = 0xcbf29ce484222325;
        for b in g.buffers() { for &x in b.iter() { h = (h ^ x as u64).wrapping_mul(0x100000001b3); } }
        h
    }

    /// The stale-shadow gate (plan §5.2, Emod's self-test transposed). A 3×3 leaf canopy placed in
    /// chunk (1,0) against the seam shades the +x edge column of chunk (0,0)'s floor, so (0,0)'s mesh
    /// must change; undoing the canopy must restore it exactly. The frontend half — that this edit
    /// rect's `editReloadPlan` includes (0,0) — is the matching case in `flySync.test.ts`.
    #[test]
    fn shadow_canopy_across_seam_remeshes_neighbour() {
        let mut ws = crate::tests::ws_with(crate::tests::make_bumpy_world_grid(2, 8, |_, _| 10));
        let h0 = mesh_hash(&ws, 0, 0, ShadowMode::Classic);
        let h0_smooth = mesh_hash(&ws, 0, 0, ShadowMode::Smooth);
        let h0_off = mesh_hash(&ws, 0, 0, ShadowMode::Off);

        // Leaves at x 16..=18, y 6..=8, z 14: gap 4 above the z-10 floor. Nothing touches chunk
        // (0,0)'s own voxels, so face culling can't be what changes its mesh.
        crate::with_edit(&mut ws, "canopy", (16, 6, 18, 8), |w| {
            for x in 16..=18 { for y in 6..=8 { voxel_core::view::set_block_abs(w, x, y, 14, 2, 0); } }
            Ok(())
        }).unwrap();
        assert_ne!(mesh_hash(&ws, 0, 0, ShadowMode::Classic), h0, "the canopy must shade chunk (0,0)'s edge");
        assert_ne!(mesh_hash(&ws, 0, 0, ShadowMode::Smooth), h0_smooth, "…in Smooth too");
        assert_eq!(mesh_hash(&ws, 0, 0, ShadowMode::Off), h0_off, "with shadows off nothing in (0,0) changes");

        crate::undo_edit_only(&mut ws, None).unwrap();
        assert_eq!(mesh_hash(&ws, 0, 0, ShadowMode::Classic), h0, "removing the canopy restores the mesh");
        assert_eq!(mesh_hash(&ws, 0, 0, ShadowMode::Smooth), h0_smooth);
    }

    /// 37.P5c's payload breakdown: what a render-distance stream-in actually sends, by section. Run by
    /// hand: `GEOM_PAYLOAD_WORLD=x.emod|x.eden GEOM_PAYLOAD_RADIUS=22 cargo test -p eden-world-editor
    /// geom_payload_breakdown -- --ignored --nocapture`. Meshes the chunk disc around the spawn (else
    /// the populated centroid), whole columns, day, Classic shadows, no texture pack (UVs are then
    /// estimated at 4 B per vertex). Stages an `.emod` into a sparse temp and deletes it after.
    #[test]
    #[ignore]
    fn geom_payload_breakdown() {
        let Ok(path) = std::env::var("GEOM_PAYLOAD_WORLD") else { return };
        let r: i32 = std::env::var("GEOM_PAYLOAD_RADIUS").ok().and_then(|s| s.parse().ok()).unwrap_or(22);
        let src = std::path::Path::new(&path);
        let temp = crate::temp_world_path();
        if crate::emod::is_emod_path(src) { crate::emod::stage_emod(src, &temp).unwrap(); } else { std::fs::copy(src, &temp).unwrap(); }
        let loaded = crate::parse_world_inner(crate::map_staged_temp_ex(&temp).unwrap().0).unwrap();
        let _ = std::fs::remove_file(&temp); // the mapping keeps it alive; unlinked now so it can't leak
        let mut ws = crate::WorldState::new();
        ws.world = Some(loaded);
        let world = ws.world.as_ref().unwrap();
        let meta = world.meta();
        let (px, py) = crate::read_spawn(world).unwrap_or_else(|| {
            let n = world.chunk_map.len() as f32;
            let (sx, sy) = world.chunk_map.keys().fold((0f32, 0f32), |(ax, ay), &(cx, cy)| {
                (ax + ((cx - world.min_x) * 16 + 8) as f32, ay + ((cy - world.min_y) * 16 + 8) as f32)
            });
            (sx / n, sy / n)
        });
        let (ccx, ccy) = ((px / 16.0).floor() as i32, (py / 16.0).floor() as i32);
        // GEOM_PAYLOAD_PACK=1: mesh with the bundled default pack (UVs real, greedy merging U-only).
        let pack = (std::env::var("GEOM_PAYLOAD_PACK").as_deref() == Ok("1")).then(|| crate::texturepack::load_pack(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../default-textures/default.zip")).unwrap());
        let mode = LightMode::resolve(false, ShadowMode::Classic, 0.5, false, None, LightingProfile::default());
        let mut disc = Vec::new();
        for dy in -r..=r { for dx in -r..=r {
            if dx * dx + dy * dy > r * r { continue; }
            let (cx, cy) = (ccx + dx, ccy + dy);
            if cx >= 0 && cy >= 0 && cx < meta.w_chunks as i32 && cy < meta.h_chunks as i32 { disc.push((cx, cy)); }
        } }
        // [positions, colours, uvs, indices] per stream, + vertex / index counts, + chunk counts.
        let (mut sec, mut verts, mut idx) = ([[0u64; 4]; 3], [0u64; 3], [0u64; 3]);
        let (mut non_empty, mut u32_streams, mut max_chunk, mut sizes) = (0u32, 0u32, 0usize, Vec::new());
        let (mut max_u, mut max_v) = (0u16, 0u16);
        for &(cx, cy) in &disc {
            let g = geometry::chunk_geometry_compact(world, meta, pack.as_ref(), &[], cx, cy, mode, None, None, None);
            let wb = g.wire_bytes();
            if wb > 0 { non_empty += 1; sizes.push(wb); }
            max_chunk = max_chunk.max(wb);
            for (i, s) in g.streams.iter().enumerate() {
                for (j, b) in [&s.positions, &s.colors, &s.uvs, &s.indices].iter().enumerate() { sec[i][j] += b.len() as u64; }
                verts[i] += s.vertex_count as u64;
                idx[i] += s.index_count as u64;
                u32_streams += s.index_u32 as u32;
                for c in s.uvs.chunks_exact(4) {
                    max_u = max_u.max(u16::from_le_bytes([c[0], c[1]]));
                    max_v = max_v.max(u16::from_le_bytes([c[2], c[3]]));
                }
            }
        }
        sizes.sort_unstable();
        let mib = |b: u64| b as f64 / (1 << 20) as f64;
        let total: u64 = sec.iter().flatten().sum();
        let v: u64 = verts.iter().sum();
        println!("{path}: radius {r} around chunk ({ccx},{ccy}), {} chunks in the disc, {non_empty} non-empty, max_z {}",
            disc.len(), voxel_core::view::world_max_z(world));
        println!("  total {:.1} MiB, {v} verts, {} indices ({u32_streams} Uint32 streams); per non-empty chunk: median {:.1} KiB, p95 {:.1} KiB, max {:.1} KiB",
            mib(total), idx.iter().sum::<u64>(),
            sizes.get(sizes.len() / 2).copied().unwrap_or(0) as f64 / 1024.0,
            sizes.get(sizes.len() * 95 / 100).copied().unwrap_or(0) as f64 / 1024.0,
            max_chunk as f64 / 1024.0);
        for (i, name) in ["opaque", "transparent", "emissive"].iter().enumerate() {
            println!("  {name:12} {:>8} verts  pos {:.1} / col {:.1} / uv {:.1} / idx {:.1} MiB",
                verts[i], mib(sec[i][0]), mib(sec[i][1]), mib(sec[i][2]), mib(sec[i][3]));
        }
        if let Some(p) = &pack { println!("  uv range: U ≤ {max_u} half-tiles, V ≤ {max_v} (atlas_rows {})", p.atlas_rows); }
        let col: [u64; 4] = std::array::from_fn(|j| sec.iter().map(|s| s[j]).sum());
        let pct = |b: u64| 100.0 * b as f64 / total as f64;
        println!("  share: pos {:.0}% (of which the Int16x4 pad {:.0}%), col {:.0}%, uv {:.0}%, idx {:.0}%",
            pct(col[0]), pct(2 * v), pct(col[1]), pct(col[2]), pct(col[3]));
    }

    /// Plan §5.3's Off / Classic / Smooth cost table on real worlds (27.4b). Not a gate — run by hand:
    /// `GEOM_BENCH_WORLDS="a.eden:b.eden" cargo test -p eden-world-editor geom_shadow_bench -- --ignored --nocapture`.
    /// Meshes up to 300 non-empty whole-column chunks per world (day, compact v2, no texture pack),
    /// each mode timed over the same set, best of 7 passes.
    #[test]
    #[ignore]
    fn geom_shadow_bench() {
        let Ok(paths) = std::env::var("GEOM_BENCH_WORLDS") else { return };
        for path in paths.split(':') {
            let ws = crate::tests::ws_with(std::fs::read(path).expect("read world"));
            let world = ws.world.as_ref().unwrap();
            let meta = world.meta();
            let mode = |s| LightMode::resolve(false, s, 0.5, false, None, LightingProfile::default());
            let (cw, ch) = (meta.w_chunks as i32, meta.h_chunks as i32);
            // Spiral-ish: nearest the centre first, so a sparse world still finds its built-up middle.
            let mut all: Vec<(i32, i32)> = (0..ch).flat_map(|cy| (0..cw).map(move |cx| (cx, cy))).collect();
            all.sort_by_key(|&(cx, cy)| (cx - cw / 2).pow(2) + (cy - ch / 2).pow(2));
            let chunks: Vec<(i32, i32)> = all.into_iter()
                .filter(|&(cx, cy)| geometry::chunk_geometry_compact(world, meta, None, &[], cx, cy, mode(ShadowMode::Off), None, None, None)
                    .streams.iter().any(|s| s.vertex_count > 0))
                .take(300).collect();
            println!("{path}: {} chunks, max_z {}", chunks.len(), voxel_core::view::world_max_z(world));
            for s in [ShadowMode::Off, ShadowMode::Classic, ShadowMode::Smooth] {
                let (mut best, mut bytes, mut verts) = (f64::MAX, 0usize, 0u64);
                for _ in 0..7 {
                    let t0 = std::time::Instant::now();
                    let (mut b, mut v) = (0usize, 0u64);
                    for &(cx, cy) in &chunks {
                        let g = geometry::chunk_geometry_compact(world, meta, None, &[], cx, cy, mode(s), None, None, None);
                        b += g.wire_bytes();
                        v += g.streams.iter().map(|s| s.vertex_count as u64).sum::<u64>();
                    }
                    best = best.min(t0.elapsed().as_secs_f64());
                    (bytes, verts) = (b, v);
                }
                let n = chunks.len().max(1) as f64;
                println!("  {s:?}: {:.3} ms/chunk, {:.1} KiB/chunk, {:.0} verts/chunk",
                    best * 1e3 / n, bytes as f64 / 1024.0 / n, verts as f64 / n);
            }
        }
    }
}
