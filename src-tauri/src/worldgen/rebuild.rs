//! Stage 39's rebuild (plan `worldgen-rewrite-plan-2026-11-22.md` §7): an open world's chunks plus
//! new ones, written to a **new** `.eden`, and what fills the new ones.
//!
//! Materialize and Expand write through `write::write_new_world` (41.5a), which picks the writer:
//! clone + append where the staged temp can be cloned, else [`rebuild_to_file`] here, the stream
//! writer. The stream writer replaced the old `materialize_flat_chunks_to_file` (39.1) and
//! `expand_world_to_file` (39.2) and keeps every invariant they carried:
//! - the caller holds the **read** guard for the whole write, and existing chunks stream straight
//!   out of the world's image, span-clamped (`chunk_range`) and zero-padded (`write_chunk_padded`):
//!   peak RAM is one batch of new chunks, never a copy of the world;
//! - existing chunks always win: a coordinate the world already has is never generated;
//! - the creature block is re-emitted before the directory and the trailer after it, the directory
//!   is the full-width `i32, i32, u64` form (`encode_dir_entry`), and the header is the world's own
//!   (so a mirror at `reserved[]` rides along) except where the caller patches the mirror in;
//! - output goes through `with_staged_output` (`<out>.savetmp`, published only on `Ok`), so a cancel
//!   or error never touches the destination; `.emod` names are refused (the bytes are `.eden`).
//!
//! New chunks are column-pure, so they are generated a batch at a time in parallel (rayon, pure
//! closures only, nothing re-locks) and written in sorted order.
//!
//! What fills a new chunk (plan §7.2) is [`fill_plan`]: the world's resolved generator. Classic
//! worlds get `classic1x` terrain, the same bytes Eden CE generates for those columns, and the output
//! carries the `EMG1` mirror so Eden CE keeps generating it (plan §0 #11: a legacy or `.emod`-record
//! world has none in its header). The settings are first checked against the saved land
//! (`landcheck`, 39.3b): a world whose mirror was wiped gets the settings its land was made with.
//! A world with no generator (seed 0 or the bundled map) gets the old fill (Materialize: flat;
//! Expand: the `Eden.eden` template) unless the user picks a seed (39.4), which gives it Classic
//! terrain and writes that seed + its mirror into the output, so Eden CE continues it. A world whose
//! record this build can't use (void) is refused.

use serde::Serialize;
use std::fs;
use std::io::{BufWriter, Write};

use eden_format::generator::{ClassicGen, Generator, Source, DEFAULT_LEVEL_SEED};

use super::flat::{generate_flat_chunk, FlatChunkParams};
use super::ghost::{Ring, RING_WIDTH};
use super::landcheck::{check_saved_land, Land};
use super::layout::BAND;
use super::write::{generate_batches, patch_header, set_sparse, write_new_world, Phase, WriteCtx, CANCELLED};
use super::writer::fill_classic_chunk;
use crate::{creature_block_range, decode_template_column, encode_dir_entry, ensure_room_for, write_chunk_padded, LoadedWorld};

/// The least time between two progress reports (41.3).
const PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Serialize, Debug, PartialEq, Eq)]
pub(crate) struct RebuildResult {
    pub(crate) chunks_added: u32,
    pub(crate) total_chunks: u32,
}

/// What fills the chunks Materialize and Expand add (plan §7.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FillPlan {
    /// Classic terrain; the output header gets `g`'s seed and mirror. `land`: how `g` compares with
    /// the saved land (always `Matches` from [`plan_for`], which doesn't look, and for a picked seed,
    /// which is never compared: the user chose it over flat land).
    Classic { g: ClassicGen, source: Source, land: Land },
    /// Seed 0: the game's flat layers (Expand copies the template instead).
    Flat,
    /// The bundled map (`level_seed` 333 333): the game fills these worlds' unsaved land from
    /// `Eden.eden`, so Materialize and Expand copy the template (40.0).
    Template,
}

/// The refusal for a world whose `GENERATOR` record this build can't use.
pub(crate) const VOID_REFUSAL: &str = "This world's terrain settings come from a newer Eden CE (or are damaged), \
     so VuencEdit can't generate its land. Eden CE leaves that land empty too.";

/// The fill for a world resolved to `gen` (plan §7.2), before any look at its land. `Err` =
/// refused, with the reason.
fn plan_for(gen: &Generator, level_seed: i32) -> Result<FillPlan, String> {
    match gen {
        Generator::Classic { g, source } => Ok(FillPlan::Classic { g: *g, source: *source, land: Land::Matches }),
        Generator::None if level_seed == DEFAULT_LEVEL_SEED => Ok(FillPlan::Template),
        Generator::None => Ok(FillPlan::Flat),
        Generator::Void { .. } => Err(VOID_REFUSAL.into()),
    }
}

/// The fill for `world`: [`plan_for`] its resolved generator, with Classic settings checked against
/// (and, for a header that lost them, detected from) its saved land ([`check_saved_land`], 39.3b).
/// `pick` (39.4): a seed the user chose for a world with no generator; refused on any other world.
pub(crate) fn fill_plan(world: &LoadedWorld, pick: Option<i32>) -> Result<FillPlan, String> {
    match (plan_for(&world.generator, level_seed(world))?, pick) {
        (FillPlan::Classic { .. }, Some(_)) => Err("This world already has a seed.".into()),
        (FillPlan::Classic { g, source, .. }, None) => {
            let (g, land) = check_saved_land(world, g, source);
            Ok(FillPlan::Classic { g, source, land })
        }
        (FillPlan::Flat | FillPlan::Template, Some(seed)) => {
            Ok(FillPlan::Classic { g: picked_gen(seed)?, source: Source::Mirror, land: Land::Matches })
        }
        (plan @ (FillPlan::Flat | FillPlan::Template), None) => Ok(plan),
    }
}

/// The header's `level_seed` (bytes 0..4); 0 for a truncated image.
fn level_seed(world: &LoadedWorld) -> i32 {
    world.bytes.get(0..4).map_or(0, |b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// The per-world plan cache's read side: [`fill_plan`]`(world, None)`, computed on first use
/// (the land check costs ~100 ms on a detected world) and kept in `ws.fill_plan` until the world
/// changes. The ghost, Reset Land, both dialogs and both writers read this, so they can't disagree.
pub(crate) fn cached_fill_plan(ws: &crate::WorldState) -> Result<FillPlan, String> {
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    let mut slot = ws.fill_plan.lock().unwrap_or_else(|e| e.into_inner());
    slot.get_or_insert_with(|| fill_plan(world, None)).clone()
}

/// The fill a run with `pick` uses, as `expand_world` / `materialize_chunks` choose it: the cached
/// plan, or [`fill_plan`] with the picked seed (39.4). The counts and the size line go through this
/// too, so a picked seed sizes the land it will really write (41.9b).
pub(crate) fn plan_with_pick(ws: &crate::WorldState, pick: Option<i32>) -> Result<FillPlan, String> {
    match pick {
        None => cached_fill_plan(ws),
        Some(_) => fill_plan(ws.world.as_ref().ok_or("No world loaded")?, pick),
    }
}

/// A picked seed's settings: New World's Classic defaults (1×, the same at 64z and 256z).
fn picked_gen(seed: i32) -> Result<ClassicGen, String> {
    if seed <= 0 || seed == DEFAULT_LEVEL_SEED {
        return Err(format!("Seed {seed} is reserved; pick another"));
    }
    Ok(ClassicGen::default_new(seed))
}

/// The world's height in blocks (64 or 256), from its chunk size.
pub(crate) fn world_height(world: &LoadedWorld) -> i32 {
    (world.chunk_size / BAND * 16) as i32
}

/// The stream writer (`write_new_world`'s fallback, 41.5a): `world`'s chunks in sorted coordinate
/// order, streamed from the image and zero-padded to `chunk_size` (`write_chunk_padded`), then
/// `new` (already filtered by `write_new_world`: sorted, de-duplicated, none the world has), the
/// creature block, the directory and the trailer, written whole to `output_path` (the `.savetmp`).
/// Progress counts existing + new chunks (equal bytes each): Copying, then Generating.
pub(crate) fn rebuild_to_file(
    output_path: &str,
    world: &LoadedWorld,
    new: &[(i32, i32)],
    fill: impl Fn(i32, i32, &mut [u8]) -> bool + Sync,
    gen: Option<&ClassicGen>,
    mut cancelled: impl FnMut() -> bool,
    mut on_progress: impl FnMut(usize, usize, Phase),
) -> Result<RebuildResult, String> {
    let chunk_size = world.chunk_size;
    let werr = |e: std::io::Error| format!("Write error: {e}");

    // The world's own header; the seed, mirror and directory offset are patched at the end.
    let header = &world.bytes[..192];
    // The trailer as the world saves it (27.0b), and the reserved creature block, both re-emitted.
    let tail = world.file_tail();
    let (cb_start, cb_end) = creature_block_range(world);
    let creature_block = &world.bytes[cb_start..cb_end];

    // Existing chunks (coordinates only; bytes stream from the image in the loop). Chunks whose span
    // can't be resolved are dropped, as the old writers dropped them.
    let mut existing: Vec<(i32, i32)> =
        world.chunk_map.keys().copied().filter(|&(cx, cy)| world.chunk_range(cx, cy).is_some()).collect();
    existing.sort_unstable();

    let total = existing.len() + new.len();
    ensure_room_for(
        std::path::Path::new(output_path),
        192 + total as u64 * chunk_size as u64 + (creature_block.len() + tail.len()) as u64,
    )
    .map_err(|e| e.to_string())?;
    let file = fs::File::create(output_path).map_err(|e| format!("Cannot create output file: {e}"))?;
    set_sparse(&file); // zero runs are seeked over, not written (41.5b)
    let mut w = BufWriter::with_capacity(4 << 20, file);
    w.write_all(header).map_err(werr)?;
    let mut cur: u64 = 192;
    let mut dir: Vec<(i32, i32, u64)> = Vec::with_capacity(total);

    // Progress over every chunk written, old and new, rate-limited by time rather than count.
    let mut last = std::time::Instant::now();
    on_progress(0, total, Phase::Copying);
    for (i, &(cx, cy)) in existing.iter().enumerate() {
        let Some((off, end)) = world.chunk_range(cx, cy) else { continue };
        write_chunk_padded(&mut w, &world.bytes[off..end], chunk_size)?;
        dir.push((cx, cy, cur));
        cur += chunk_size as u64;
        if last.elapsed() >= PROGRESS_EVERY {
            if cancelled() {
                return Err(CANCELLED.into());
            }
            on_progress(i + 1, total, Phase::Copying);
            last = std::time::Instant::now();
        }
    }
    on_progress(existing.len(), total, Phase::Generating);

    // New chunks, a parallel batch at a time. A cancel leaves only the temp (removed by
    // `with_staged_output`); the batch in flight finishes first, which is bounded by its size.
    let (mut done, mut added) = (0usize, 0u32);
    generate_batches(new, chunk_size, &fill, &mut cancelled, |(cx, cy), b| {
        if let Some(b) = b {
            write_chunk_padded(&mut w, b, chunk_size)?;
            dir.push((cx, cy, cur));
            cur += chunk_size as u64;
            added += 1;
        }
        done += 1;
        if last.elapsed() >= PROGRESS_EVERY {
            on_progress(existing.len() + done, total, Phase::Generating);
            last = std::time::Instant::now();
        }
        Ok(())
    })?;

    on_progress(total, total, Phase::Finishing);

    // The creature block sits directly before the directory, where the game reserves it.
    w.write_all(creature_block).map_err(werr)?;
    cur += creature_block.len() as u64;
    let dir_off = cur;
    for &(cx, cy, off) in &dir {
        w.write_all(&encode_dir_entry(cx, cy, off)).map_err(werr)?;
    }
    // The post-directory trailer (signs + command blocks), where `parse_world_inner` expects it.
    w.write_all(&tail).map_err(werr)?;
    let mut f = w.into_inner().map_err(|e| format!("Flush error: {e}"))?;
    // A hole at the very end has no bytes behind it: pin the length to where the writes ended.
    let end = std::io::Seek::stream_position(&mut f).map_err(werr)?;
    f.set_len(end).map_err(werr)?;
    patch_header(&mut f, dir_off, gen)?;
    f.sync_all().map_err(werr)?;

    Ok(RebuildResult { chunks_added: added, total_chunks: dir.len() as u32 })
}

/// Materialize's core (39.1), below the command's input checks and lock: picks the fill for
/// `world` ([`fill_plan`]), then writes through `write_new_world`. `flat` is used only by the flat fill.
/// Tests only: the app calls the `_with` form.
#[cfg(test)]
pub(crate) fn materialize(
    output_path: &str,
    world: &LoadedWorld,
    to_add: &[(i32, i32)],
    flat: &FlatChunkParams,
    cancelled: impl FnMut() -> bool,
    on_progress: impl FnMut(usize, usize, Phase),
) -> Result<RebuildResult, String> {
    materialize_with(&WriteCtx::default(), output_path, world, to_add, flat, fill_plan(world, None), None, cancelled, on_progress)
}

/// [`materialize`] with the fill already chosen: the cached [`cached_fill_plan`], or [`fill_plan`]
/// with a picked seed (39.4). `template` is read only by [`FillPlan::Template`] (40.0).
#[allow(clippy::too_many_arguments)]
pub(crate) fn materialize_with(
    ctx: &WriteCtx<'_>,
    output_path: &str,
    world: &LoadedWorld,
    to_add: &[(i32, i32)],
    flat: &FlatChunkParams,
    plan: Result<FillPlan, String>,
    template: Option<Template<'_>>,
    cancelled: impl FnMut() -> bool,
    on_progress: impl FnMut(usize, usize, Phase),
) -> Result<RebuildResult, String> {
    match plan? {
        FillPlan::Classic { g, .. } => {
            let height = world_height(world);
            let fill = |cx: i32, cy: i32, b: &mut [u8]| {
                fill_classic_chunk(&g, height, cx, cy, b);
                true
            };
            write_new_world(ctx, output_path, world, to_add, fill, Some(&g), cancelled, on_progress)
        }
        FillPlan::Template => {
            let (tmpl, tdir) = template.ok_or(NO_TEMPLATE)?;
            write_new_world(ctx, output_path, world, to_add, template_fill(tmpl, tdir), None, cancelled, on_progress)
        }
        FillPlan::Flat => {
            let max_z = (world_height(world) - 1) as u32;
            if flat.surface_z > max_z {
                return Err(format!("Layer depths too large: surface would be at z={} but max z={max_z}", flat.surface_z));
            }
            let fill = |cx: i32, cy: i32, b: &mut [u8]| {
                let src = generate_flat_chunk(cx, cy, flat);
                let n = src.len().min(b.len());
                b[..n].copy_from_slice(&src[..n]);
                true
            };
            write_new_world(ctx, output_path, world, to_add, fill, None, cancelled, on_progress)
        }
    }
}

/// Expand's range: the bundled template's 180×180 square (chunks 4006..=4185 on both axes), the
/// same square whether it is filled from the template or generated.
pub(crate) const EXPAND_SIDE: u32 = 180;

/// The refusal for an Expand that needs the template when none is loaded.
pub(crate) const NO_TEMPLATE: &str = "Load the Eden.eden template first (View ▸ Template).";

/// The template Expand fills from: the `Eden.eden` image and its directory (`load_eden_template`).
pub(crate) type Template<'a> = (&'a [u8], &'a rustc_hash::FxHashMap<(i32, i32), usize>);

/// Expand's core (39.2), below the command's lock: the world's chunks plus every missing chunk of
/// the chunks of `shape` (preview ring, grow ring, holes, 180×180 square). A Classic
/// world generates them (`classic1x` + the mirror, as Materialize); anything else copies them from
/// `template` (refused without one); void is refused.
/// Tests only: the app calls the `_with` form.
#[cfg(test)]
pub(crate) fn expand(
    output_path: &str,
    world: &LoadedWorld,
    template: Option<Template<'_>>,
    shape: ExpandShape,
    cancelled: impl FnMut() -> bool,
    on_progress: impl FnMut(usize, usize, Phase),
) -> Result<RebuildResult, String> {
    expand_with(&WriteCtx::default(), output_path, world, template, shape, fill_plan(world, None), cancelled, on_progress)
}

/// [`expand`] with the fill already chosen (the cached plan, or one with a picked seed, 39.4: Classic,
/// no template needed).
#[allow(clippy::too_many_arguments)]
pub(crate) fn expand_with(
    ctx: &WriteCtx<'_>,
    output_path: &str,
    world: &LoadedWorld,
    template: Option<Template<'_>>,
    shape: ExpandShape,
    plan: Result<FillPlan, String>,
    cancelled: impl FnMut() -> bool,
    on_progress: impl FnMut(usize, usize, Phase),
) -> Result<RebuildResult, String> {
    let plan = plan?;
    let to_add = expand_coords(world, shape, Some(&plan), template);
    match plan {
        FillPlan::Classic { g, .. } => {
            let height = world_height(world);
            let fill = |cx: i32, cy: i32, b: &mut [u8]| {
                fill_classic_chunk(&g, height, cx, cy, b);
                true
            };
            write_new_world(ctx, output_path, world, &to_add, fill, Some(&g), cancelled, on_progress)
        }
        // Seed 0 and the bundled map both copy the template.
        FillPlan::Flat | FillPlan::Template => {
            let (tmpl, tdir) = template.ok_or(NO_TEMPLATE)?;
            write_new_world(ctx, output_path, world, &to_add, template_fill(tmpl, tdir), None, cancelled, on_progress)
        }
    }
}

/// Which chunks Expand adds (41.9). JSON: `{"kind":"preview"}`, `{"kind":"grow","n":16}`,
/// `{"kind":"holes"}`, `{"kind":"square"}`.
#[derive(Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum ExpandShape {
    /// The ghost's ring (width [`RING_WIDTH`]): what the 2D map shows.
    Preview,
    /// The ring at width `n` (clamped to 1..=32).
    Grow { n: u8 },
    /// Missing chunks inside the world's bounds.
    Holes,
    /// The 180×180 square (the template's footprint).
    Square,
}

/// The chunks `shape` adds to `world`: never the world's own, always in the file's chunk range. For a
/// template fill (`plan` Flat/Template with a `template`) every shape keeps only the template's
/// keys (no land off the template, as the ghost); `plan: None` skips that. Pure, order unspecified.
pub(crate) fn expand_coords(
    world: &LoadedWorld, shape: ExpandShape, plan: Option<&FillPlan>, template: Option<Template<'_>>,
) -> Vec<(i32, i32)> {
    let own = |k: &(i32, i32)| !world.chunk_map.contains_key(k);
    let on_template = match (plan, template) {
        (Some(FillPlan::Flat | FillPlan::Template), Some((_, tdir))) => Some(tdir),
        _ => None,
    };
    let mut v: Vec<(i32, i32)> = match shape {
        ExpandShape::Preview => Ring::compute(world.chunk_map.keys().copied(), RING_WIDTH).coords(),
        ExpandShape::Grow { n } => {
            Ring::compute(world.chunk_map.keys().copied(), (n as i32).clamp(1, MAX_GROW as i32)).coords()
        }
        ExpandShape::Holes => {
            let (x1, y1) = (world.min_x + world.w_chunks as i32, world.min_y + world.h_chunks as i32);
            (world.min_y..y1).flat_map(|cy| (world.min_x..x1).map(move |cx| (cx, cy)))
                .filter(|&(x, y)| crate::is_chunk_coord(x) && crate::is_chunk_coord(y) && own(&(x, y)))
                .collect()
        }
        // A template's own keys *are* the square (`Eden.eden`'s extent), as before 41.9.
        ExpandShape::Square if on_template.is_some() => {
            on_template.into_iter().flat_map(|t| t.keys().copied()).filter(own).collect()
        }
        ExpandShape::Square => {
            let a = super::writer::Area::centred(EXPAND_SIDE, EXPAND_SIDE);
            (a.y0..a.y0 + a.h as i32).flat_map(|cy| (a.x0..a.x0 + a.w as i32).map(move |cx| (cx, cy)))
                .filter(own)
                .collect()
        }
    };
    if let Some(tdir) = on_template {
        v.retain(|k| tdir.contains_key(k));
    }
    v
}

/// Grow's largest N.
const MAX_GROW: u8 = 32;

/// `expand_coords(…).len()` without building the list for Holes, whose bounding box can span the
/// whole coordinate range: its count is the clipped box's cells minus the world's own chunks
/// (O(chunks)), or, on a template, the template's keys inside the box that are not the world's own.
pub(crate) fn expand_count(
    world: &LoadedWorld, shape: ExpandShape, plan: Option<&FillPlan>, template: Option<Template<'_>>,
) -> u64 {
    if shape != ExpandShape::Holes {
        return expand_coords(world, shape, plan, template).len() as u64;
    }
    let lim = crate::CHUNK_COORD_LIMIT;
    let (x0, x1) = (world.min_x.max(0), (world.min_x + world.w_chunks as i32).min(lim));
    let (y0, y1) = (world.min_y.max(0), (world.min_y + world.h_chunks as i32).min(lim));
    if x1 <= x0 || y1 <= y0 { return 0; }
    let inside = |&(x, y): &(i32, i32)| (x0..x1).contains(&x) && (y0..y1).contains(&y);
    match (plan, template) {
        (Some(FillPlan::Flat | FillPlan::Template), Some((_, tdir))) => {
            tdir.keys().filter(|k| inside(k) && !world.chunk_map.contains_key(*k)).count() as u64
        }
        _ => {
            let cells = (x1 - x0) as u64 * (y1 - y0) as u64;
            cells - world.chunk_map.keys().filter(|k| inside(k)).count() as u64
        }
    }
}

/// Above this many new chunks `size_hint_for` stops enumerating coordinates for an `.emod` estimate
/// and falls back to the per-chunk arithmetic (the enumeration is a `Vec` of every coordinate).
const MAX_HINT_ENUM: u64 = 1 << 20;

/// `expand_shape_counts`' answer: how many chunks each shape adds. JSON-small.
#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExpandShapeCounts {
    pub preview: u64,
    pub grow: u64,
    pub holes: u64,
    pub square: u64,
}

/// The four shapes' chunk counts for Grow width `n`, for the open world and its cached fill.
#[tauri::command(async)]
pub(crate) fn expand_shape_counts(
    n: u8, seed: Option<i32>, state: tauri::State<'_, crate::AppState>,
) -> Result<ExpandShapeCounts, String> {
    let ws = crate::read_ws(&state);
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    let plan = plan_with_pick(&ws, seed).ok();
    let template = ws.template_bytes.as_ref().map(|t| (t.as_ref().as_ref(), &ws.template_dir));
    let c = |shape| expand_count(world, shape, plan.as_ref(), template);
    Ok(ExpandShapeCounts {
        preview: c(ExpandShape::Preview),
        grow: c(ExpandShape::Grow { n }),
        holes: c(ExpandShape::Holes),
        square: c(ExpandShape::Square),
    })
}

/// The `Eden.eden` fill, shared by Expand and a bundled-map Materialize: the file is always 64z
/// (four bands); a 256z world's upper bands stay air, and band b sits at b·8192 in both layouts.
/// An undecodable column is skipped (`false`).
pub(crate) fn template_fill<'a>(
    tmpl: &'a [u8], tdir: &'a rustc_hash::FxHashMap<(i32, i32), usize>,
) -> impl Fn(i32, i32, &mut [u8]) -> bool + 'a {
    move |cx, cy, b| {
        let Some(raw) = tdir.get(&(cx, cy)).and_then(|&off| decode_template_column(tmpl, off)) else {
            return false;
        };
        let n = raw.len().min(b.len());
        b[..n].copy_from_slice(&raw[..n]);
        true
    }
}

/// The game's flat layers on a seed-0 world (bedrock, stone to 15, dirt to 31, grass at 32): what
/// the ghost shows and Reset Land writes. Materialize uses the dialog's depths instead.
pub(crate) fn game_flat(chunk_size: usize) -> FlatChunkParams {
    FlatChunkParams { chunk_size, stone_depth: 15, dirt_depth: 16, surface_z: 32 }
}

/// The whole chunk `plan` makes at `(cx, cy)`, `chunk_size` bytes, or `None` where it makes no land
/// (a bundled map with no template, or a template that lacks the chunk). Pure. The ghost (40.1)
/// and Reset Land (40.3) both generate through this, so a reset writes exactly what the ghost
/// showed; the flat fill is [`game_flat`].
pub(crate) fn plan_chunk(
    plan: &FillPlan, height: i32, chunk_size: usize, template: Option<Template<'_>>, cx: i32, cy: i32,
) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; chunk_size];
    match plan {
        FillPlan::Classic { g, .. } => fill_classic_chunk(g, height, cx, cy, &mut buf),
        FillPlan::Flat => {
            let src = generate_flat_chunk(cx, cy, &game_flat(chunk_size));
            let n = src.len().min(buf.len());
            buf[..n].copy_from_slice(&src[..n]);
        }
        FillPlan::Template => {
            let (tmpl, tdir) = template?;
            if !template_fill(tmpl, tdir)(cx, cy, &mut buf) { return None; }
        }
    }
    Some(buf)
}

/// `expand_fill`'s answer: what Expand would fill this world with (the dialog's "Terrain" line).
#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum ExpandFill {
    /// `scale4`: the generating scale ×4; `land`: how it compares with the saved land (39.3b).
    Classic { seed: i32, scale4: u8, land: Land },
    /// No generator (seed 0 / the bundled map): the `Eden.eden` template (`template`: loaded), or
    /// Classic from a seed the user picks (39.4).
    Unseeded { template: bool },
    Refused { reason: String },
}

impl ExpandFill {
    pub(crate) fn of(plan: Result<FillPlan, String>, template_loaded: bool) -> Self {
        match plan {
            Ok(FillPlan::Classic { g, land, .. }) => ExpandFill::Classic { seed: g.seed, scale4: g.scale4, land },
            Ok(FillPlan::Flat | FillPlan::Template) => ExpandFill::Unseeded { template: template_loaded },
            Err(reason) => ExpandFill::Refused { reason },
        }
    }
}

/// What Expand will fill the open world with.
#[tauri::command(async)]
pub(crate) fn expand_fill(state: tauri::State<'_, crate::AppState>) -> Result<ExpandFill, String> {
    let ws = crate::read_ws(&state);
    Ok(ExpandFill::of(cached_fill_plan(&ws), ws.template_bytes.is_some()))
}

/// `output_size_hint`'s answer (41.4): the new `.eden`'s size and the free space beside the open file.
#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SizeHint {
    pub bytes: u64,
    /// `None` when the volume can't be asked (the write then just proceeds, as `ensure_room_for`).
    pub free: Option<u64>,
}

/// What a rebuild adding `new_chunks` (Materialize) or Expand's chunks (`expand_shape`) would cost on disk, by the writer that will probably run (41.5c): the
/// appended bytes for a clone, the temp's allocated size plus them for a copy, the whole file for
/// the stream writer. Free space is read beside the open file: the destination isn't chosen yet.
#[tauri::command(async)]
pub(crate) fn output_size_hint(
    new_chunks: Option<u64>,
    expand_shape: Option<ExpandShape>,
    format: Option<String>,
    rect: Option<[i32; 4]>,
    seed: Option<i32>,
    state: tauri::State<'_, crate::AppState>,
) -> Result<SizeHint, String> {
    let ws = crate::read_ws(&state);
    size_hint_for(&ws, new_chunks, expand_shape, rect, format.as_deref() == Some("emod"), seed)
}

/// [`output_size_hint`] over a `WorldState` (the command is a read guard and this).
#[cfg(test)]
pub(crate) fn size_hint(
    ws: &crate::WorldState,
    new_chunks: Option<u64>,
    expand_shape: Option<ExpandShape>,
) -> Result<SizeHint, String> {
    size_hint_for(ws, new_chunks, expand_shape, None, false, None)
}

/// [`size_hint`] with the output format (41.7b). `emod_out` on a world opened from an `.emod` is
/// sized by [`super::write::emod_append_estimate`] over the new coordinates: Expand's are computed
/// here; Materialize passes its selection `rect` (`[cx1, cy1, cx2, cy2]`, absolute chunks, minus
/// the world's own), since a bare count says nothing about what the columns hold.
pub(crate) fn size_hint_for(
    ws: &crate::WorldState,
    new_chunks: Option<u64>,
    expand_shape: Option<ExpandShape>,
    rect: Option<[i32; 4]>,
    emod_out: bool,
    seed: Option<i32>,
) -> Result<SizeHint, String> {
    let world = ws.world.as_ref().ok_or("No world loaded")?;
    let template = ws.template_bytes.as_ref().map(|t| (t.as_ref().as_ref(), &ws.template_dir));
    let shape_plan = plan_with_pick(ws, seed).ok();
    let shape_count = expand_shape.map(|s| expand_count(world, s, shape_plan.as_ref(), template));
    let add = shape_count.or(new_chunks).unwrap_or(0);
    // Only an `.emod` estimate needs the coordinates, and only while the list stays small.
    let rect_cells = rect.map_or(0, |[x1, y1, x2, y2]| {
        ((x2 as i64 - x1 as i64 + 1).max(0) * (y2 as i64 - y1 as i64 + 1).max(0)) as u64
    });
    let enumerable = shape_count.unwrap_or(rect_cells) <= MAX_HINT_ENUM;
    let shape_new: Option<Vec<(i32, i32)>> = match expand_shape {
        Some(s) if emod_out && ws.emod.is_some() && enumerable => {
            Some(expand_coords(world, s, shape_plan.as_ref(), template))
        }
        _ => None,
    };
    let src = ws.disk_image.as_ref().map(|d| d.path.as_path())
        .or_else(|| ws.adopted.as_ref().map(|a| a.world_path.as_path()));
    if let (true, Some(session), true) = (emod_out, ws.emod.as_ref(), enumerable) {
        if let Some(plan) = shape_plan {
            let new: Vec<(i32, i32)> = match (shape_new, rect) {
                (Some(v), _) => v,
                (None, Some([x1, y1, x2, y2])) => (y1..=y2)
                    .flat_map(|cy| (x1..=x2).map(move |cx| (cx, cy)))
                    .filter(|k| !world.chunk_map.contains_key(k))
                    .collect(),
                (None, None) => Vec::new(),
            };
            let (height, cs) = (world_height(world), world.chunk_size);
            let fill = |cx: i32, cy: i32, b: &mut [u8]| match plan_chunk(&plan, height, cs, template, cx, cy) {
                Some(c) => { b.copy_from_slice(&c); true }
                None => false,
            };
            // A clone costs nothing; elsewhere the copy costs the whole `.emod`.
            let clone = cfg!(target_os = "macos") && super::write::same_volume(&session.path, Some(&session.path));
            let src_len = if clone { None } else { std::fs::metadata(&session.path).ok().map(|m| m.len()) };
            let bytes = super::write::emod_append_estimate(&new, cs, &fill, src_len);
            return Ok(SizeHint { bytes, free: crate::free_space_bytes(&session.path) });
        }
    }
    let (cb_start, cb_end) = creature_block_range(world);
    let chunk = world.chunk_size as u64;
    let existing = world.chunk_map.len() as u64;
    let tail = (cb_end - cb_start) as u64 + world.file_tail().len() as u64;
    // New chunks, the creature block, the tail and the full-width directory (16 B an entry).
    let appended = add * chunk + tail + 16 * (existing + add);
    let ctx = super::write::WriteCtx::of(ws);
    let bytes = match super::write::expected_writer(&ctx, world, src) {
        super::write::Writer::Clone => appended,
        super::write::Writer::Copy => {
            let temp = ctx.temp.expect("a copy has a temp");
            super::write::temp_allocated(temp).unwrap_or(world.bytes.len() as u64) + appended
        }
        super::write::Writer::Stream => 192 + (existing + add) * chunk + tail,
        // `expected_writer` never answers it: `.emod` output is sized above, by `emod_append_estimate`.
        super::write::Writer::Emod => appended,
    };
    Ok(SizeHint { bytes, free: src.and_then(crate::free_space_bytes) })
}

/// `materialize_fill`'s answer: what Materialize would fill this world with (the dialog's
/// "Terrain" line). JSON-small, so `Serialize` is fine.
#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum MaterializeFill {
    /// As [`ExpandFill::Classic`].
    Classic { seed: i32, scale4: u8, land: Land },
    /// Seed 0: flat layers, or Classic from a seed the user picks (39.4).
    Flat,
    /// The bundled map: filled from `Eden.eden` (`loaded`), or flat / a picked seed (40.0).
    Template { loaded: bool },
    Refused { reason: String },
}

impl MaterializeFill {
    pub(crate) fn of(plan: Result<FillPlan, String>, template_loaded: bool) -> Self {
        match plan {
            Ok(FillPlan::Classic { g, land, .. }) => MaterializeFill::Classic { seed: g.seed, scale4: g.scale4, land },
            Ok(FillPlan::Flat) => MaterializeFill::Flat,
            Ok(FillPlan::Template) => MaterializeFill::Template { loaded: template_loaded },
            Err(reason) => MaterializeFill::Refused { reason },
        }
    }
}

/// What Materialize will fill the open world with (the dialog's Terrain line).
#[tauri::command(async)]
pub(crate) fn materialize_fill(state: tauri::State<'_, crate::AppState>) -> Result<MaterializeFill, String> {
    let ws = crate::read_ws(&state);
    Ok(MaterializeFill::of(cached_fill_plan(&ws), ws.template_bytes.is_some()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tests::world_from;
    use crate::worldgen::classic1x::CLASSIC_CAVES_2011;
    use crate::worldgen::resolve::resolve_world_generator;
    use crate::worldgen::writer::{classic_world_header, Area};
    use eden_format::generator::{decode_mirror, encode_mirror, PROFILE_LEGACY};

    pub(crate) fn tmp(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("vuencedit_rebuild_{tag}_{}.eden", std::process::id()))
    }

    /// A `.eden` image: `header` (directory offset patched), `chunks` in order, the directory.
    pub(crate) fn eden_bytes(header: &[u8], chunks: &[((i32, i32), Vec<u8>)]) -> Vec<u8> {
        let mut b = header[..192].to_vec();
        let clen = chunks.first().map_or(0, |(_, c)| c.len());
        let dir = 192 + chunks.len() * clen;
        b[32..40].copy_from_slice(&(dir as u64).to_le_bytes());
        for (_, c) in chunks {
            b.extend_from_slice(c);
        }
        for (i, ((cx, cy), _)) in chunks.iter().enumerate() {
            b.extend_from_slice(&encode_dir_entry(*cx, *cy, (192 + i * clen) as u64));
        }
        b
    }

    fn classic_chunk(g: &ClassicGen, height: i32, cx: i32, cy: i32) -> Vec<u8> {
        let mut c = vec![0u8; height as usize / 16 * BAND];
        fill_classic_chunk(g, height, cx, cy, &mut c);
        c
    }

    /// A Classic world's `.eden` bytes (header + mirror, as New World writes it): `side × side`
    /// chunks centred on 4096, row by row from byte 192.
    pub(crate) fn classic_world_bytes(g: &ClassicGen, height: i32, side: u32) -> Vec<u8> {
        let area = Area::centred(side, side);
        let hdr = classic_world_header("Classic", height, g, &area).unwrap();
        let chunks: Vec<_> = (0..side as i32)
            .flat_map(|y| (0..side as i32).map(move |x| (area.x0 + x, area.y0 + y)))
            .map(|(cx, cy)| ((cx, cy), classic_chunk(g, height, cx, cy)))
            .collect();
        eden_bytes(&hdr, &chunks)
    }

    pub(crate) fn loaded(bytes: Vec<u8>) -> LoadedWorld {
        let mut w = world_from(bytes);
        resolve_world_generator(&mut w, None);
        w
    }

    /// [`classic_world_bytes`], loaded and resolved.
    pub(crate) fn classic_world(g: &ClassicGen, height: i32, side: u32) -> LoadedWorld {
        loaded(classic_world_bytes(g, height, side))
    }

    /// A 1.x world's bytes: `seed` in the header, no mirror, `n` saved Classic legacy columns
    /// (4096 + i, 4096), in order from byte 192.
    pub(crate) fn legacy_world_bytes(seed: i32, n: i32) -> Vec<u8> {
        let mut hdr = [0u8; 192];
        hdr[0..4].copy_from_slice(&seed.to_le_bytes());
        hdr[40..46].copy_from_slice(b"Legacy");
        hdr[92..96].copy_from_slice(&4i32.to_le_bytes());
        let g = ClassicGen::legacy(seed);
        let chunks: Vec<_> = (0..n).map(|i| ((4096 + i, 4096), classic_chunk(&g, 64, 4096 + i, 4096))).collect();
        eden_bytes(&hdr, &chunks)
    }

    /// [`legacy_world_bytes`], loaded and resolved.
    fn legacy_world(seed: i32, n: i32) -> LoadedWorld {
        loaded(legacy_world_bytes(seed, n))
    }

    pub(crate) fn flat_params(w: &LoadedWorld) -> FlatChunkParams {
        FlatChunkParams { chunk_size: w.chunk_size, stone_depth: 15, dirt_depth: 16, surface_z: 32 }
    }

    /// Runs [`materialize`] to a temp file and returns the output bytes (the file removed).
    fn run(w: &LoadedWorld, to_add: &[(i32, i32)], tag: &str) -> (RebuildResult, Vec<u8>) {
        let p = tmp(tag);
        let r = materialize(p.to_str().unwrap(), w, to_add, &flat_params(w), || false, |_, _, _| {}).expect("materialize");
        let b = fs::read(&p).unwrap();
        let _ = fs::remove_file(&p);
        (r, b)
    }

    pub(crate) fn chunk_of(w: &LoadedWorld, cx: i32, cy: i32) -> &[u8] {
        let (a, e) = w.chunk_range(cx, cy).unwrap_or_else(|| panic!("chunk ({cx},{cy}) missing"));
        &w.bytes[a..e]
    }

    /// A ring of chunks around a `side × side` centred area (the new land Materialize adds).
    fn ring(side: u32) -> Vec<(i32, i32)> {
        let a = Area::centred(side, side);
        let (x0, y0, x1, y1) = (a.x0 - 1, a.y0 - 1, a.x0 + side as i32, a.y0 + side as i32);
        (y0..=y1).flat_map(|y| (x0..=x1).map(move |x| (x, y))).filter(|&(x, y)| x == x0 || x == x1 || y == y0 || y == y1).collect()
    }

    /// Plan §7.3: every added chunk of a Classic world is `classic1x`'s chunk for the same
    /// coordinates (at 64z 1× and 256z 4× 2011 caves), the header is the world's own, and the
    /// output resolves to the same generator.
    #[test]
    fn materialize_classic_chunk_equals_generator() {
        for (height, g) in [
            (64, ClassicGen::default_new(1_234_567)),
            (256, ClassicGen { scale4: 16, caves: CLASSIC_CAVES_2011, ..ClassicGen::default_new(777) }),
        ] {
            let w = classic_world(&g, height, 2);
            assert_eq!(w.generator, Generator::Classic { g, source: Source::Mirror });
            let add = ring(2);
            let (r, out) = run(&w, &add, &format!("classic{height}"));
            assert_eq!(r, RebuildResult { chunks_added: add.len() as u32, total_chunks: 4 + add.len() as u32 });
            assert_eq!(out[..32], w.bytes[..32], "header before the directory offset");
            assert_eq!(out[40..192], w.bytes[40..192], "header after it (the mirror included)");
            let mut o = world_from(out);
            for &(cx, cy) in &add {
                assert!(chunk_of(&o, cx, cy) == classic_chunk(&g, height, cx, cy), "{height}: chunk ({cx},{cy})");
            }
            resolve_world_generator(&mut o, None);
            assert_eq!(o.generator, w.generator, "the output continues the same terrain");
        }
    }

    /// Existing chunks are copied byte-equal, even when edited away from what the generator would
    /// make, and a requested coordinate the world already has is never regenerated.
    #[test]
    fn materialize_keeps_existing_chunks_byte_equal() {
        let g = ClassicGen::default_new(4242);
        let area = Area::centred(2, 2);
        let hdr = classic_world_header("Edited", 64, &g, &area).unwrap();
        let mut chunks: Vec<_> = [(0, 0), (1, 0), (0, 1), (1, 1)]
            .iter()
            .map(|&(x, y)| ((area.x0 + x, area.y0 + y), classic_chunk(&g, 64, area.x0 + x, area.y0 + y)))
            .collect();
        for (i, b) in chunks[1].1.iter_mut().enumerate() {
            *b = (i % 97) as u8; // an "edited" chunk the generator can't produce
        }
        let mut w = world_from(eden_bytes(&hdr, &chunks));
        resolve_world_generator(&mut w, None);
        let mut add = ring(2);
        add.push(chunks[1].0); // already present: must stay the edited bytes
        add.push(add[0]); // a duplicate
        let (r, out) = run(&w, &add, "keep");
        assert_eq!(r.chunks_added, ring(2).len() as u32);
        let o = world_from(out);
        assert_eq!(o.chunk_map.len(), 4 + ring(2).len());
        for ((cx, cy), _) in &chunks {
            assert!(chunk_of(&o, *cx, *cy) == chunk_of(&w, *cx, *cy), "existing ({cx},{cy}) byte-equal");
        }
    }

    /// Plan §0 #11: a 1.x world (no mirror, legacy profile, caves detected) gets the mirror of the
    /// settings it was generated with, so Eden CE continues with the same caves; so does an `.emod`
    /// record world written out as `.eden`. The seed is untouched and the rest of `reserved[]` stays.
    #[test]
    fn materialize_legacy_writes_mirror() {
        let w = legacy_world(295_449, 3);
        let Generator::Classic { g, source: Source::Legacy } = w.generator else { panic!("{:?}", w.generator) };
        assert_eq!((g.profile, g.flags), (PROFILE_LEGACY, 1), "legacy profile, caves detected");
        assert!(w.bytes[152..192].iter().all(|&b| b == 0), "no mirror before");
        let (_, out) = run(&w, &[(4099, 4096), (4096, 4097)], "legacy");
        assert_eq!(out[0..4], w.bytes[0..4], "seed kept");
        assert_eq!(out[152..188], encode_mirror(&g), "mirror of the resolved settings");
        assert!(out[188..192].iter().all(|&b| b == 0));
        assert_eq!(decode_mirror(&out[152..192]), Some(g));
        let mut o = world_from(out);
        assert!(chunk_of(&o, 4099, 4096) == classic_chunk(&g, 64, 4099, 4096));
        resolve_world_generator(&mut o, None);
        assert_eq!(o.generator, Generator::Classic { g, source: Source::Mirror });

        // A record world (a native `.emod` session) written out as `.eden` gets the mirror too.
        let mut w = legacy_world(31_337, 1);
        let rg = ClassicGen { trees: 3, ..ClassicGen::default_new(31_337) };
        w.generator = Generator::Classic { g: rg, source: Source::Record };
        let (_, out) = run(&w, &[(4097, 4096)], "record");
        assert_eq!(decode_mirror(&out[152..192]), Some(rg));
        assert!(chunk_of(&world_from(out), 4097, 4096) == classic_chunk(&rg, 64, 4097, 4096));
    }

    /// A world whose record this build can't use is refused (Emod fills void there),
    /// and nothing is written.
    #[test]
    fn materialize_refuses_void() {
        let mut w = legacy_world(99, 1);
        w.generator = Generator::Void { raw: vec![2, 0, 1, 0] };
        let p = tmp("void");
        let r = materialize(p.to_str().unwrap(), &w, &[(4097, 4096)], &flat_params(&w), || false, |_, _, _| {});
        assert_eq!(r.unwrap_err(), VOID_REFUSAL);
        assert!(!p.exists() && !p.with_extension("eden.savetmp").exists());
        assert_eq!(MaterializeFill::of(fill_plan(&w, None), false), MaterializeFill::Refused { reason: VOID_REFUSAL.into() });
    }

    /// A seed-0 world (no generator) gets the flat fill and its header unchanged.
    #[test]
    fn materialize_seed0_keeps_flat() {
        let w = world_from(eden_bytes(&[0u8; 192], &[((4096, 4096), vec![0u8; 4 * BAND])]));
        assert_eq!(w.generator, Generator::None);
        let (_, out) = run(&w, &[(4097, 4096)], "seed0");
        assert_eq!(out[152..192], w.bytes[152..192], "no mirror");
        assert!(chunk_of(&world_from(out), 4097, 4096) == generate_flat_chunk(0, 0, &flat_params(&w)));
    }

    /// 40.0: seed 0 → flat layers, 333 333 → the bundled map, a pick → Classic either way; the
    /// dialog's JSON.
    #[test]
    fn fill_plan_splits_flat_and_template() {
        let seeded = |seed: i32| {
            let mut h = [0u8; 192];
            h[0..4].copy_from_slice(&seed.to_le_bytes());
            loaded(eden_bytes(&h, &[((4096, 4096), vec![0u8; 4 * BAND])]))
        };
        assert_eq!(plan_for(&Generator::None, 0), Ok(FillPlan::Flat));
        assert_eq!(plan_for(&Generator::None, DEFAULT_LEVEL_SEED), Ok(FillPlan::Template));
        assert_eq!(fill_plan(&seeded(0), None), Ok(FillPlan::Flat));
        assert_eq!(fill_plan(&seeded(DEFAULT_LEVEL_SEED), None), Ok(FillPlan::Template));
        for w in [seeded(0), seeded(DEFAULT_LEVEL_SEED)] {
            let picked = Ok(FillPlan::Classic { g: ClassicGen::default_new(77), source: Source::Mirror, land: Land::Matches });
            assert_eq!(fill_plan(&w, Some(77)), picked, "a pick turns either into Classic");
        }
        let json = |f: MaterializeFill| serde_json::to_string(&f).unwrap();
        let t = seeded(DEFAULT_LEVEL_SEED);
        assert_eq!(json(MaterializeFill::of(fill_plan(&t, None), true)), r#"{"kind":"template","loaded":true}"#);
        assert_eq!(json(MaterializeFill::of(fill_plan(&seeded(0), None), true)), r#"{"kind":"flat"}"#);
        assert_eq!(ExpandFill::of(fill_plan(&t, None), true), ExpandFill::Unseeded { template: true });
    }

    #[test]
    fn fill_plan_follows_the_generator() {
        let g = ClassicGen::default_new(12);
        let classic = Generator::Classic { g, source: Source::Mirror };
        assert_eq!(plan_for(&classic, 12), Ok(FillPlan::Classic { g, source: Source::Mirror, land: Land::Matches }));
        assert!(plan_for(&Generator::Void { raw: vec![] }, 7).is_err());
        // The dialog's JSON.
        let json = |f: MaterializeFill| serde_json::to_string(&f).unwrap();
        assert_eq!(json(MaterializeFill::of(plan_for(&classic, 12), false)), r#"{"kind":"classic","seed":12,"scale4":4,"land":"matches"}"#);
        assert_eq!(json(MaterializeFill::Flat), r#"{"kind":"flat"}"#);
        assert_eq!(json(MaterializeFill::Refused { reason: "x".into() }), r#"{"kind":"refused","reason":"x"}"#);
    }

    /// Runs [`expand`] to a temp file and returns the output bytes (the file removed).
    fn run_expand(w: &LoadedWorld, t: Option<Template<'_>>, full: ExpandShape, tag: &str) -> (RebuildResult, Vec<u8>) {
        let p = tmp(&format!("expand_{tag}"));
        let r = expand(p.to_str().unwrap(), w, t, full, || false, |_, _, _| {}).expect("expand");
        let b = fs::read(&p).unwrap();
        let _ = fs::remove_file(&p);
        (r, b)
    }

    /// Plan §7.3: Expand on a Classic world generates the whole 180×180 square (the template's
    /// footprint, 4006..=4185) from the seed, keeps the existing chunks byte-equal and keeps the
    /// mirror. "Current bounds" fills only the gaps inside both the bounds and the square.
    #[test]
    fn expand_classic_fills_footprint() {
        let g = ClassicGen::default_new(8_675_309);
        let w = classic_world(&g, 64, 2);
        let (r, out) = run_expand(&w, None, ExpandShape::Square, "full");
        assert_eq!(r, RebuildResult { chunks_added: 180 * 180 - 4, total_chunks: 180 * 180 });
        assert_eq!(out[152..192], w.bytes[152..192], "mirror kept");
        let mut o = world_from(out);
        assert_eq!((o.min_x, o.min_y, o.w_chunks, o.h_chunks), (4006, 4006, 180, 180), "the template's square");
        for (cx, cy) in [(4095, 4095), (4096, 4095), (4095, 4096), (4096, 4096)] {
            assert!(chunk_of(&o, cx, cy) == chunk_of(&w, cx, cy), "existing ({cx},{cy}) byte-equal");
        }
        for (cx, cy) in [(4006, 4006), (4185, 4185), (4006, 4185), (4185, 4006), (4094, 4095), (4140, 4020)] {
            assert!(chunk_of(&o, cx, cy) == classic_chunk(&g, 64, cx, cy), "({cx},{cy}) is the generator's");
        }
        resolve_world_generator(&mut o, None);
        assert_eq!(o.generator, w.generator);

        // Holes, on a world reaching outside the square: (4003, 4010) and (4007, 4012) span
        // x 4003..=4007 × y 4010..=4012: 15 cells minus the two present are added (256z, 4× 2011
        // caves). Holes is not clipped to the square (41.9).
        let g = ClassicGen { scale4: 16, caves: CLASSIC_CAVES_2011, ..ClassicGen::default_new(31) };
        let hdr = classic_world_header("Edge", 256, &g, &Area::centred(2, 2)).unwrap();
        let chunks: Vec<_> = [(4003, 4010), (4007, 4012)].map(|(x, y)| ((x, y), classic_chunk(&g, 256, x, y))).into();
        let mut w = world_from(eden_bytes(&hdr, &chunks));
        resolve_world_generator(&mut w, None);
        let (r, out) = run_expand(&w, None, ExpandShape::Holes, "bounds");
        assert_eq!(r, RebuildResult { chunks_added: 13, total_chunks: 15 });
        let o = world_from(out);
        for cy in 4010..=4012 {
            for cx in 4003..=4007 {
                assert!(chunk_of(&o, cx, cy) == classic_chunk(&g, 256, cx, cy), "({cx},{cy})");
            }
            assert!(o.chunk_range(4002, cy).is_none(), "outside the bounds stays empty");
        }
    }

    /// 41.9a: Preview is the ghost's ring, cell for cell.
    #[test]
    fn expand_preview_equals_the_ghost_ring() {
        let g = ClassicGen::default_new(7);
        let w = classic_world(&g, 64, 2);
        let mut got = expand_coords(&w, ExpandShape::Preview, None, None);
        let mut want = Ring::compute(w.chunk_map.keys().copied(), RING_WIDTH).coords();
        got.sort(); want.sort();
        assert_eq!(got, want);
        assert_eq!(got.len(), 18 * 18 - 4, "a 2x2 world padded by 8");
        assert!(got.iter().all(|k| !w.chunk_map.contains_key(k)));
    }

    /// Grow{n} is the ring at width n (clamped to 1..=32), without the world's own chunks.
    #[test]
    fn expand_grow_n_is_the_ring_at_width_n() {
        let g = ClassicGen::default_new(7);
        let w = classic_world(&g, 64, 2);
        for n in [1u8, 3, 16, 32] {
            let mut got = expand_coords(&w, ExpandShape::Grow { n }, None, None);
            let side = 2 + 2 * n as usize;
            assert_eq!(got.len(), side * side - 4, "n = {n}");
            let mut want = Ring::compute(w.chunk_map.keys().copied(), n as i32).coords();
            got.sort(); want.sort();
            assert_eq!(got, want);
        }
        assert_eq!(expand_coords(&w, ExpandShape::Grow { n: 200 }, None, None).len(), 66 * 66 - 4, "clamped to 32");
        assert_eq!(expand_coords(&w, ExpandShape::Grow { n: 8 }, None, None).len(),
                   expand_coords(&w, ExpandShape::Preview, None, None).len());
    }

    /// Holes: exactly the missing cells of the bounding box.
    #[test]
    fn expand_holes_are_missing_in_bounds() {
        let g = ClassicGen { scale4: 16, caves: CLASSIC_CAVES_2011, ..ClassicGen::default_new(31) };
        let hdr = classic_world_header("Edge", 256, &g, &Area::centred(2, 2)).unwrap();
        let chunks: Vec<_> = [(4003, 4010), (4007, 4012)].map(|(x, y)| ((x, y), classic_chunk(&g, 256, x, y))).into();
        let w = world_from(eden_bytes(&hdr, &chunks));
        let mut got = expand_coords(&w, ExpandShape::Holes, None, None);
        got.sort();
        let mut want: Vec<(i32, i32)> = (4010..=4012).flat_map(|y| (4003..=4007).map(move |x| (x, y)))
            .filter(|k| !w.chunk_map.contains_key(k)).collect();
        want.sort();
        assert_eq!(got, want);
        assert_eq!(got.len(), 13);
        // A full world has none.
        let full = classic_world(&ClassicGen::default_new(1), 64, 2);
        assert!(expand_coords(&full, ExpandShape::Holes, None, None).is_empty());
    }

    /// 46.7: the O(chunks) Holes count and the command's counts agree with the coordinate lists.
    #[test]
    fn expand_shape_counts_match_expand_coords_len() {
        let g = ClassicGen { scale4: 16, caves: CLASSIC_CAVES_2011, ..ClassicGen::default_new(31) };
        let hdr = classic_world_header("Edge", 256, &g, &Area::centred(2, 2)).unwrap();
        let chunks: Vec<_> = [(4003, 4010), (4007, 4012)].map(|(x, y)| ((x, y), classic_chunk(&g, 256, x, y))).into();
        let w = world_from(eden_bytes(&hdr, &chunks));
        let full = classic_world(&ClassicGen::default_new(1), 64, 2);
        for world in [&w, &full] {
            for shape in [ExpandShape::Preview, ExpandShape::Grow { n: 5 }, ExpandShape::Holes, ExpandShape::Square] {
                assert_eq!(expand_count(world, shape, None, None), expand_coords(world, shape, None, None).len() as u64, "{shape:?}");
            }
        }
    }

    /// Square is today's `full_extent = true`: the 180x180 square minus the world's chunks, and the
    /// written file matches it.
    #[test]
    fn expand_square_unchanged() {
        let g = ClassicGen::default_new(8_675_309);
        let w = classic_world(&g, 64, 2);
        let sq = expand_coords(&w, ExpandShape::Square, None, None);
        assert_eq!(sq.len(), 180 * 180 - 4);
        assert!(sq.iter().all(|&(x, y)| (4006..4186).contains(&x) && (4006..4186).contains(&y)));
        let (r, out) = run_expand(&w, None, ExpandShape::Square, "square_shape");
        assert_eq!(r, RebuildResult { chunks_added: 180 * 180 - 4, total_chunks: 180 * 180 });
        let o = world_from(out);
        assert_eq!((o.min_x, o.min_y, o.w_chunks, o.h_chunks), (4006, 4006, 180, 180));
        assert!(chunk_of(&o, 4006, 4006) == classic_chunk(&g, 64, 4006, 4006));
    }

    /// With a template fill every shape stays on the template's keys.
    #[test]
    fn expand_template_shapes_stay_on_the_template() {
        let mut tmpl = vec![0u8; 192];
        let mut tdir = rustc_hash::FxHashMap::default();
        // Three template chunks near the world (one inside the ring, one inside the bounds hole,
        // one far outside) plus the world's own.
        for (i, k) in [(4096, 4096), (4098, 4096), (4101, 4097), (4180, 4180)].into_iter().enumerate() {
            tdir.insert(k, tmpl.len());
            tmpl.extend(template_column(10 + i as u8 * 4));
        }
        let own = vec![7u8; 16 * BAND];
        let w = world_from(eden_bytes(&[0u8; 192], &[((4096, 4096), own.clone()), ((4099, 4096), own.clone())]));
        let t: Template<'_> = (&tmpl, &tdir);
        let plan = FillPlan::Template;
        let keys = |s| { let mut v = expand_coords(&w, s, Some(&plan), Some(t)); v.sort(); v };
        assert_eq!(keys(ExpandShape::Holes), vec![(4098, 4096)]);
        assert_eq!(keys(ExpandShape::Preview), vec![(4098, 4096), (4101, 4097)]);
        assert_eq!(keys(ExpandShape::Grow { n: 1 }), vec![(4098, 4096)]);
        assert_eq!(keys(ExpandShape::Square), vec![(4098, 4096), (4101, 4097), (4180, 4180)]);
        // Without the template filter the ring is far larger.
        assert!(expand_coords(&w, ExpandShape::Preview, None, None).len() > 10);
    }

    /// 41.9b: the counts and the size line use the fill a run will (`plan_with_pick`): on a
    /// bundled-map world, no pick is the template (shapes stay on it), a picked seed is Classic
    /// (the whole shape is generated). A refused pick sizes nothing filtered.
    #[test]
    fn expand_counts_follow_a_picked_seed() {
        let (w, tmpl, tdir) = bundled_world(&vec![7u8; 4 * BAND]);
        let mut ws = crate::WorldState::new();
        ws.world = Some(w);
        assert_eq!(plan_with_pick(&ws, None), Ok(FillPlan::Template));
        let picked = plan_with_pick(&ws, Some(4242)).unwrap();
        assert!(matches!(picked, FillPlan::Classic { g, .. } if g.seed == 4242));
        assert!(plan_with_pick(&ws, Some(DEFAULT_LEVEL_SEED)).is_err(), "a reserved seed is refused");
        let w = ws.world.as_ref().unwrap();
        let t: Template<'_> = (&tmpl, &tdir);
        let on_tmpl = expand_coords(w, ExpandShape::Square, Some(&FillPlan::Template), Some(t)).len();
        let seeded = expand_coords(w, ExpandShape::Square, Some(&picked), Some(t)).len();
        assert_eq!(on_tmpl, 3, "the template's three columns");
        assert_eq!(seeded, (EXPAND_SIDE * EXPAND_SIDE) as usize - 1, "the whole square but the world's own chunk");
    }

    /// The serde shape the dialog sends.
    #[test]
    fn expand_shape_serde_shape() {
        assert_eq!(serde_json::to_string(&ExpandShape::Grow { n: 16 }).unwrap(), r#"{"kind":"grow","n":16}"#);
        assert_eq!(serde_json::from_str::<ExpandShape>(r#"{"kind":"holes"}"#).unwrap(), ExpandShape::Holes);
        let c = ExpandShapeCounts { preview: 1, grow: 2, holes: 3, square: 4 };
        assert_eq!(serde_json::to_string(&c).unwrap(), r#"{"preview":1,"grow":2,"holes":3,"square":4}"#);
    }

    /// One template column whose four bands are RLE runs (2-byte big-endian size, then
    /// block/paint/count triples).
    pub(crate) fn template_column(block: u8) -> Vec<u8> {
        let mut c = Vec::new();
        for band in 0..4u8 {
            c.extend_from_slice(&[0, 8, block + band, 3, 200, 9, 1, 50]);
        }
        c
    }

    /// Seed 0 / the bundled map copies the template, as Expand
    /// always did: existing chunks win, a 256z world's upper bands stay air, the header is the
    /// world's own (no mirror added), and no template is refused.
    #[test]
    fn expand_template_copies_eden_eden() {
        let mut tmpl = vec![0u8; 192];
        let mut tdir = rustc_hash::FxHashMap::default();
        for (i, k) in [(4096, 4096), (4097, 4096), (4098, 4096), (5000, 5000)].into_iter().enumerate() {
            tdir.insert(k, tmpl.len());
            tmpl.extend(template_column(10 + i as u8 * 4));
        }
        let want = |k: (i32, i32)| decode_template_column(&tmpl, tdir[&k]).unwrap();
        // Seed 0, 256z: (4096,4096) is the world's own; bounds = x 4096..=4098.
        let own = vec![7u8; 16 * BAND];
        let w = world_from(eden_bytes(&[0u8; 192], &[((4096, 4096), own.clone()), ((4098, 4096), own.clone())]));
        assert_eq!((w.generator.clone(), w.chunk_size), (Generator::None, 16 * BAND));
        let (r, out) = run_expand(&w, Some((&tmpl, &tdir)), ExpandShape::Holes, "tmpl_bounds");
        assert_eq!(r, RebuildResult { chunks_added: 1, total_chunks: 3 });
        let o = world_from(out);
        assert!(chunk_of(&o, 4096, 4096) == &own[..], "existing chunk wins");
        let c = chunk_of(&o, 4097, 4096);
        assert!(c[..4 * BAND] == want((4097, 4096))[..] && c[4 * BAND..].iter().all(|&b| b == 0));
        let (r, _) = run_expand(&w, Some((&tmpl, &tdir)), ExpandShape::Square, "tmpl_full");
        assert_eq!(r.chunks_added, 2, "full extent: every template chunk the world lacks");

        let w = world_from(eden_bytes(&[0u8; 192], &[((4096, 4096), own.clone())]));
        // No template: refused, nothing written.
        let p = tmp("expand_none");
        let r = expand(p.to_str().unwrap(), &w, None, ExpandShape::Square, || false, |_, _, _| {});
        assert_eq!(r.unwrap_err(), NO_TEMPLATE);
        assert!(!p.exists());
        assert_eq!(ExpandFill::of(fill_plan(&w, None), false), ExpandFill::Unseeded { template: false });
    }

    /// A bundled-map world (seed 333 333) and a template of three columns.
    pub(crate) fn bundled_world(own: &[u8]) -> (LoadedWorld, Vec<u8>, rustc_hash::FxHashMap<(i32, i32), usize>) {
        let mut h = [0u8; 192];
        h[0..4].copy_from_slice(&DEFAULT_LEVEL_SEED.to_le_bytes());
        let w = loaded(eden_bytes(&h, &[((4096, 4096), own.to_vec())]));
        let mut tmpl = vec![0u8; 192];
        let mut tdir = rustc_hash::FxHashMap::default();
        for (i, k) in [(4097, 4096), (4098, 4096), (4096, 4097)].into_iter().enumerate() {
            tdir.insert(k, tmpl.len());
            tmpl.extend(template_column(10 + i as u8 * 4));
        }
        (w, tmpl, tdir)
    }

    /// 40.0: Materialize on a bundled-map world copies the template columns (a 256z world's upper
    /// bands stay air), keeps old chunks byte-equal and the header unchanged.
    #[test]
    fn materialize_bundled_map_fills_from_template() {
        for bands in [4usize, 16] {
            let own = vec![7u8; bands * BAND];
            let (w, tmpl, tdir) = bundled_world(&own);
            assert_eq!(fill_plan(&w, None), Ok(FillPlan::Template));
            let add = [(4097, 4096), (4096, 4097), (4099, 4099)];
            let p = tmp(&format!("bundled_{bands}"));
            let r = materialize_with(
                &WriteCtx::default(), p.to_str().unwrap(), &w, &add, &flat_params(&w), fill_plan(&w, None), Some((&tmpl, &tdir)), || false, |_, _, _| {},
            ).expect("materialize");
            let out = fs::read(&p).unwrap();
            let _ = fs::remove_file(&p);
            assert_eq!(r.chunks_added, 2, "(4099,4099) isn't in the template, so it is skipped");
            assert!(out[..32] == w.bytes[..32] && out[40..192] == w.bytes[40..192], "header unchanged (bar the directory offset)");
            let o = world_from(out);
            assert!(chunk_of(&o, 4096, 4096) == &own[..], "old chunk byte-equal");
            for k in [(4097, 4096), (4096, 4097)] {
                let want = decode_template_column(&tmpl, tdir[&k]).unwrap();
                let c = chunk_of(&o, k.0, k.1);
                assert!(c[..4 * BAND] == want[..] && c[4 * BAND..].iter().all(|&b| b == 0), "{k:?}");
            }
        }
    }

    /// 40.0: no template loaded → `NO_TEMPLATE`, no file written.
    #[test]
    fn materialize_bundled_map_without_template_is_refused() {
        let (w, _, _) = bundled_world(&vec![7u8; 4 * BAND]);
        let p = tmp("bundled_none");
        let r = materialize_with(&WriteCtx::default(), p.to_str().unwrap(), &w, &[(4097, 4096)], &flat_params(&w), fill_plan(&w, None), None, || false, |_, _, _| {});
        assert_eq!(r.unwrap_err(), NO_TEMPLATE);
        assert!(!p.exists() && !p.with_extension("eden.savetmp").exists());
    }

    /// Void is refused, template or not; the dialog's JSON.
    #[test]
    fn expand_refuses_void_and_reports_fill() {
        let mut w = legacy_world(99, 1);
        w.generator = Generator::Void { raw: vec![2, 0, 1, 0] };
        let tdir = rustc_hash::FxHashMap::default();
        let p = tmp("expand_void");
        let r = expand(p.to_str().unwrap(), &w, Some((&[], &tdir)), ExpandShape::Square, || false, |_, _, _| {});
        assert_eq!(r.unwrap_err(), VOID_REFUSAL);
        assert!(!p.exists());
        let json = |f: ExpandFill| serde_json::to_string(&f).unwrap();
        let classic = Generator::Classic { g: ClassicGen::default_new(12), source: Source::Legacy };
        assert_eq!(json(ExpandFill::of(plan_for(&classic, 12), false)), r#"{"kind":"classic","seed":12,"scale4":4,"land":"matches"}"#);
        assert_eq!(json(ExpandFill::of(plan_for(&Generator::None, 0), true)), r#"{"kind":"unseeded","template":true}"#);
        let detected = Ok(FillPlan::Classic { g: ClassicGen { scale4: 16, ..ClassicGen::default_new(5) }, source: Source::Legacy, land: Land::Detected });
        assert_eq!(json(ExpandFill::of(detected, false)), r#"{"kind":"classic","seed":5,"scale4":16,"land":"detected"}"#);
    }

    /// The median |Δ top| across the join: each new chunk's edge columns against the facing edge
    /// of an old neighbour (`old`), over the output `o`. The median, because a tree or a cloud
    /// (~150 above the ground at 4×) makes single pairs jump. The generator's own step is a block
    /// or two; a cliff (39.3b: 4× land continued at 1×) is ~100.
    pub(crate) fn join_step(o: &LoadedWorld, old: &std::collections::HashSet<(i32, i32)>, new: &[(i32, i32)]) -> i64 {
        let h = world_height(o) as usize;
        let mut steps = Vec::new();
        for &(cx, cy) in new {
            let tn = super::super::landcheck::tops(chunk_of(o, cx, cy), h);
            // (neighbour offset, this chunk's edge column, the neighbour's facing column), as [x*16 + y].
            type Side = ((i32, i32), fn(usize) -> usize, fn(usize) -> usize);
            let sides: [Side; 4] = [
                ((-1, 0), |i| i, |i| 15 * 16 + i),
                ((1, 0), |i| 15 * 16 + i, |i| i),
                ((0, -1), |i| i * 16, |i| i * 16 + 15),
                ((0, 1), |i| i * 16 + 15, |i| i * 16),
            ];
            for ((dx, dy), mine, theirs) in sides {
                if !old.contains(&(cx + dx, cy + dy)) {
                    continue;
                }
                let te = super::super::landcheck::tops(chunk_of(o, cx + dx, cy + dy), h);
                steps.extend((0..16).map(|i| (tn[mine(i)] as i64 - te[theirs(i)] as i64).abs()));
            }
        }
        assert!(!steps.is_empty(), "no new chunk touches an old one");
        steps.sort_unstable();
        steps[steps.len() / 2]
    }

    /// 39.3b: a 256z 4× world whose mirror the 2026 app wiped (so it resolves as 1.x legacy, 1×)
    /// is continued at the settings its land was made with, not ~100 blocks lower: Materialize and
    /// Expand both generate the 4× chunks, the join has no cliff, and the output gets the mirror back.
    #[test]
    fn wiped_mirror_world_joins_its_land() {
        let g = ClassicGen { scale4: 16, caves: CLASSIC_CAVES_2011, ..ClassicGen::default_new(12_345) };
        let mut b = classic_world_bytes(&g, 256, 2);
        b[152..192].fill(0);
        let w = loaded(b);
        assert!(matches!(w.generator, Generator::Classic { source: Source::Legacy, .. }), "{:?}", w.generator);
        assert_eq!(
            MaterializeFill::of(fill_plan(&w, None), false),
            MaterializeFill::Classic { seed: 12_345, scale4: 16, land: Land::Detected }
        );
        let old: std::collections::HashSet<_> = w.chunk_map.keys().copied().collect();

        let add = ring(2);
        let (_, out) = run(&w, &add, "wiped");
        assert_eq!(decode_mirror(&out[152..192]), Some(g), "the mirror is written back");
        let mut o = world_from(out);
        for &(cx, cy) in &add {
            assert!(chunk_of(&o, cx, cy) == classic_chunk(&g, 256, cx, cy), "({cx},{cy}) is the 4× land");
        }
        let step = join_step(&o, &old, &add);
        // The 1× fill this replaced gave ~100.
        assert!(step <= 3, "median step across the join {step}");
        resolve_world_generator(&mut o, None);
        assert_eq!(o.generator, Generator::Classic { g, source: Source::Mirror });

        // Expand, current bounds: nothing to add inside a 2×2 world, so go full and spot-check.
        let (_, out) = run_expand(&w, None, ExpandShape::Square, "wiped");
        let o = world_from(out);
        let near: Vec<_> = add.iter().copied().filter(|k| o.chunk_map.contains_key(k)).collect();
        assert!(join_step(&o, &old, &near) <= 3);
        assert!(chunk_of(&o, 4006, 4006) == classic_chunk(&g, 256, 4006, 4006));
    }

    /// 39.4: a seed picked for a world with no generator (seed 0 here, the bundled map alike) gives
    /// Materialize and Expand Classic land at New World's defaults, with no template needed, and
    /// the output gets that seed + its mirror, so it resolves (and Eden CE continues) as Classic.
    /// Old chunks stay byte-equal. A pick is refused on a seeded world and for a reserved seed.
    #[test]
    fn picked_seed_gives_an_unseeded_world_classic_land() {
        let own = vec![7u8; 4 * BAND];
        let w = world_from(eden_bytes(&[0u8; 192], &[((4096, 4096), own.clone())]));
        assert_eq!(w.generator, Generator::None);
        let g = ClassicGen::default_new(4242);
        let check = |out: Vec<u8>, add: &[(i32, i32)]| {
            assert_eq!(out[0..4], 4242i32.to_le_bytes(), "level_seed");
            assert_eq!(decode_mirror(&out[152..192]), Some(g));
            let mut o = world_from(out);
            assert!(chunk_of(&o, 4096, 4096) == &own[..], "old chunk byte-equal");
            for &(cx, cy) in add {
                assert!(chunk_of(&o, cx, cy) == classic_chunk(&g, 64, cx, cy), "({cx},{cy})");
            }
            resolve_world_generator(&mut o, None);
            assert_eq!(o.generator, Generator::Classic { g, source: Source::Mirror });
        };

        let p = tmp("picked");
        let add = [(4097, 4096), (4096, 4097)];
        materialize_with(&WriteCtx::default(), p.to_str().unwrap(), &w, &add, &flat_params(&w), fill_plan(&w, Some(4242)), None, || false, |_, _, _| {}).unwrap();
        check(fs::read(&p).unwrap(), &add);
        let _ = fs::remove_file(&p);

        let p = tmp("picked_expand");
        let r = expand_with(&WriteCtx::default(), p.to_str().unwrap(), &w, None, ExpandShape::Square, fill_plan(&w, Some(4242)), || false, |_, _, _| {}).unwrap();
        assert_eq!(r.total_chunks, 180 * 180);
        check(fs::read(&p).unwrap(), &[(4006, 4006), (4185, 4185)]);
        let _ = fs::remove_file(&p);

        for bad in [0, DEFAULT_LEVEL_SEED, -5] {
            assert!(fill_plan(&w, Some(bad)).is_err(), "seed {bad}");
        }
        let seeded = classic_world(&ClassicGen::default_new(9), 64, 1);
        assert_eq!(fill_plan(&seeded, Some(4242)).unwrap_err(), "This world already has a seed.");
    }

    /// 48.6: a raised cancel flag aborts both writers with `CANCELLED` (the plumbing behind
    /// `cancel_expand`/`cancel_materialize`, which share one `CancelFlag`).
    #[test]
    fn expand_and_materialize_cancel_return_cancelled() {
        let w = classic_world(&ClassicGen::default_new(9), 64, 1);
        let flag = crate::CancelFlag::default();
        flag.request();
        let p = tmp("cancel_materialize");
        let r = materialize_with(&WriteCtx::default(), p.to_str().unwrap(), &w, &[(4097, 4096)], &flat_params(&w), fill_plan(&w, None), None, || flag.cancelled(), |_, _, _| {});
        assert_eq!(r.unwrap_err(), CANCELLED);
        let _ = fs::remove_file(&p);
        let p = tmp("cancel_expand");
        let r = expand_with(&WriteCtx::default(), p.to_str().unwrap(), &w, None, ExpandShape::Square, fill_plan(&w, None), || flag.cancelled(), |_, _, _| {});
        assert_eq!(r.unwrap_err(), CANCELLED);
        let _ = fs::remove_file(&p);
        flag.reset();
        assert!(!flag.cancelled());
    }

    /// 41.3: a 1-chunk Materialize on a many-chunk world reports progress (existing chunks count)
    /// before the end, from 0 up to `total`.
    #[test]
    fn progress_counts_existing_chunks() {
        let w = classic_world(&ClassicGen::default_new(5), 64, 6);
        let p = tmp("progress");
        let mut seen: Vec<(usize, usize)> = Vec::new();
        materialize(p.to_str().unwrap(), &w, &[(5000, 5000)], &flat_params(&w), || false, |d, t, _| seen.push((d, t))).unwrap();
        let _ = std::fs::remove_file(&p);
        let total = w.chunk_map.len() + 1;
        assert_eq!(seen.first(), Some(&(0, total)));
        assert!(seen.iter().any(|&(d, t)| t == total && d == w.chunk_map.len()), "end-of-copy report: {seen:?}");
        assert_eq!(seen.last(), Some(&(total, total)));
        assert!(seen.windows(2).all(|p| p[0].0 <= p[1].0));
    }

    #[test]
    fn rebuild_refuses_an_emod_name() {
        let w = legacy_world(77, 1);
        let p = std::env::temp_dir().join(format!("vuencedit_rebuild_{}.emod", std::process::id()));
        let r = write_new_world(&WriteCtx::default(), p.to_str().unwrap(), &w, &[], |_, _, _| true, None, || false, |_, _, _| {});
        assert!(r.unwrap_err().contains(".eden"));
        assert!(!p.exists());
    }

    /// Stage 39.3 (manual): `VERIFY_WORLD=/path/world.eden cargo test -p eden-world-editor
    /// verify_real_world -- --ignored --nocapture`. Materializes a ring of chunks around the real
    /// world's bounds and Expands it (current bounds), then checks every added chunk equals
    /// `classic1x` (at the settings `fill_plan` picks) for the same coordinates, every old chunk is
    /// byte-equal, and the join has no cliff (39.3b).
    #[test]
    #[ignore]
    fn verify_real_world() {
        let path = std::env::var("VERIFY_WORLD").expect("set VERIFY_WORLD");
        let mut w = world_from(fs::read(&path).unwrap());
        resolve_world_generator(&mut w, None);
        let Ok(FillPlan::Classic { g, source, land }) = fill_plan(&w, None) else { panic!("not Classic: {:?}", w.generator) };
        let height = world_height(&w);
        println!("resolved {:?}", w.generator);
        println!("fills with {g:?} (via {source:?}, land {land:?}), height {height}, chunks {}", w.chunk_map.len());
        let have: Vec<(i32, i32)> = w.chunk_map.keys().copied().collect();
        let haveset: std::collections::HashSet<(i32, i32)> = have.iter().copied().collect();
        let (x0, x1) = (have.iter().map(|k| k.0).min().unwrap(), have.iter().map(|k| k.0).max().unwrap());
        let (y0, y1) = (have.iter().map(|k| k.1).min().unwrap(), have.iter().map(|k| k.1).max().unwrap());
        let to_add: Vec<(i32, i32)> = (y0 - 2..=y1 + 2)
            .flat_map(|y| (x0 - 2..=x1 + 2).map(move |x| (x, y)))
            .filter(|k| !haveset.contains(k))
            .take(400)
            .collect();
        let (r, out) = run(&w, &to_add, "real");
        println!("materialize added {} of {} requested", r.chunks_added, to_add.len());
        let o = world_from(out);
        for &(cx, cy) in &to_add {
            assert!(chunk_of(&o, cx, cy) == classic_chunk(&g, height, cx, cy), "chunk ({cx},{cy}) differs");
        }
        for &(cx, cy) in have.iter().take(300) {
            assert!(chunk_of(&o, cx, cy) == chunk_of(&w, cx, cy), "old chunk ({cx},{cy}) changed");
        }
        println!("materialize OK: {} new chunks == classic1x, old chunks byte-equal", to_add.len());
        let step = join_step(&o, &haveset, &to_add);
        println!("median |Δ top| across the join: {step}");
        assert!(step <= 3, "cliff at the join: median step {step}");
        drop(o);

        // Expand, current bounds: the gaps inside bounds ∩ the 180x180 square.
        let p = tmp("real_expand");
        let r = expand(p.to_str().unwrap(), &w, None, ExpandShape::Holes, || false, |_, _, _| {}).expect("expand");
        let o = world_from(fs::read(&p).unwrap());
        let _ = fs::remove_file(&p);
        let mut checked = 0;
        for (&(cx, cy), _) in o.chunk_map.iter() {
            if haveset.contains(&(cx, cy)) {
                if checked < 300 { assert!(chunk_of(&o, cx, cy) == chunk_of(&w, cx, cy), "old ({cx},{cy}) changed"); }
            } else {
                assert!(chunk_of(&o, cx, cy) == classic_chunk(&g, height, cx, cy), "expanded ({cx},{cy}) differs");
                checked += 1;
            }
        }
        println!("expand OK: added {} (total {}), all == classic1x", r.chunks_added, r.total_chunks);
    }
}
