// Shared IPC-shape types, mirroring their Rust counterparts (see the IPC
// Architecture / Color System). Previously each consumer re-declared these locally,
// which is exactly the kind of drift that bit the color tables before C6 — declare
// once here and import everywhere instead.

import { asI16, asU16, asU32, decodeEnvelope, splitBody, type IpcBinary } from "./codec";

// ---- World metadata (Rust `WorldMeta`, returned by load_world) ----

export interface WorldMeta {
  name: string;
  width_chunks: number;
  height_chunks: number;
  max_z: number;
  was_compressed: boolean;
  spawn_px: number | null;
  spawn_py: number | null;
  center_px: number | null;
  center_py: number | null;
  abs_min_x: number;
  abs_min_y: number;
  sky: number;
  /** Header `version` field — distinguishes `NewFormat256z` (256z, not version 5/6 — the 2026
   *  game update) from `NewDawn256z` (256z, version 5 or 6) without a second IPC round trip. */
  version: number;
  /** Records brought in from the game's `signs_…`/`cmd_….eden.dat` sidecars on this load (27.0b).
   *  They're written into the world on the next save; App says so once. Zero when none. */
  records_adopted: RecordCounts;
  /** The container the world was opened from (Stage 26.4). An `.emod` is staged as a `.eden`
   *  internally; Save appends the changes back to the `.emod` (26.5), Save As writes a `.eden`. */
  container: "eden" | "emod";
  /** An `.emod`'s damaged-record reports (empty when clean, and for a merely torn last save). */
  emod_damage: string[];
  /** 37.N2c: opened by the native `.emod` reader (the default since 37.N6). Edits work
   *  (37.N3); save and autosave are refused by the backend until 37.N4. Always false for staged `.emod`,
   *  `.eden`, zip. */
  native: boolean;
  /** A one-time, non-blocking notice to show after opening (the native open's working-copy size). */
  emod_notice: string | null;
  /** 37.N4e: an autosave recovered as an unsaved copy (a pathless native world): ⌘S asks for a `.emod` name. */
  unsaved_copy: boolean;
  /** 38.2: what fills the world's unsaved land (Rust `worldgen::resolve::GeneratorInfo`). Read-only
   *  information; nothing shows it yet (38.5). */
  generator: GeneratorInfo;
  /** 45.1: the backend's `WorldState::world_epoch` this world was installed under. Every `EditResult`
   *  carries the epoch it committed on; `applyEditResult` drops a reply whose epoch differs. Not App's
   *  `worldEpoch` state (a view-reset counter). */
  world_epoch: number;
}

/** Rust `GeneratorInfo`: seed 0 / 333333 → none; Classic from the `.emod` record, the `.eden` header's
 *  `EMG1` mirror, or the legacy 1.x rule (`flags & 1` = caves detected); void = a record from a newer
 *  Eden CE (or damaged), whose unsaved land Emod leaves empty. */
export type GeneratorInfo =
  | { kind: "none" }
  | {
      kind: "classic";
      source: "record" | "mirror" | "legacy";
      seed: number;
      scale4: number;
      hilliness: number;
      caves: number;
      trees: number;
      flowers: number;
      clouds: number;
      size: number;
      profile: number;
      flags: number;
    }
  | { kind: "void"; generator: number | null; revision: number | null };

export interface RecentWorld { path: string; name: string; timestamp: number; }

/** The three world-format classes. The one thing every format-labeled
 *  UI spot (status bar, world pill, Properties) must agree on, so it lives in one place rather
 *  than three copies of "max_z === 255 && version is/isn't 5 or 6" that could silently drift. */
export type WorldFormatClass = "legacy64z" | "newDawn256z" | "newFormat256z";

/** Baked 3D shadows — mirrors voxel-core `shadow::ShadowMode`'s serde form (`get_chunk_geometry`'s
 *  `shadows` param). Classic = one shade per top face, Smooth = shaded per corner (27.4b). */
export type ShadowMode = "off" | "classic" | "smooth";
/** The two "on" styles: what the Shadows toggle turns back on to. */
export type ShadowStyle = Exclude<ShadowMode, "off">;
/** Coerce a stored/unknown value; anything unrecognised is the default, Classic. */
export function asShadowMode(v: unknown): ShadowMode {
  return v === "off" || v === "smooth" ? v : "classic";
}
export function asShadowStyle(v: unknown): ShadowStyle {
  return v === "smooth" ? v : "classic";
}

/** `newFormat256z` = 256z but `version` isn't the New Dawn 5/6 you'd expect — the 2026 game
 *  update's variant (16 new block types, signs stored differently), predating the version bump it
 *  should have gotten. Labeled distinctly from "New Dawn 256z" since players associate "New Dawn"
 *  with the pre-2026 format specifically. */
export function classifyWorldFormat(meta: { max_z: number; version: number }): WorldFormatClass {
  if (meta.max_z !== 255) return "legacy64z";
  if (meta.version === 5 || meta.version === 6) return "newDawn256z";
  return "newFormat256z";
}

// ---- Pixel patches (partial re-renders returned by edit/render commands) ----

/** A decoded pixel patch. `lod` is world blocks per pixel (audit H6): 1 for every edit patch and
 *  every full-resolution render, >1 only for zoomed-out map tiles, which must be drawn upscaled by
 *  that factor. `pixels` is a view over the IPC response bytes, not a copy. */
export interface PixelPatch { x: number; y: number; width: number; height: number; lod: number; pixels: Uint8Array; }

type PixelPatchHeader = { x: number; y: number; width: number; height: number; lod: number };

/** Decode a `PixelPatch`-returning command's binary response (audit H2). */
export function decodePixelPatch(buf: IpcBinary): PixelPatch {
  const { header, body } = decodeEnvelope<PixelPatchHeader>(buf);
  return { ...header, pixels: body };
}

/** Returned by every editing command. */
export interface EditResult {
  patch: PixelPatch;
  /** Audit C2: the patch would have been larger than the backend's ceiling, so it carries the
   *  changed rect (`patch.x/y` + `patch.width/height × patch.lod` blocks) and **no pixels** —
   *  re-fetch that region instead of blitting it. */
  invalidate: boolean;
  undo_depth: number; redo_depth: number; operation: string;
  /** 53.5: the operation Undo / Redo would reverse / replay next ("" when the stack is empty). */
  undo_top: string; redo_top: string;
  /** Audit C1 step 3: this edit's undo delta exceeded the whole undo budget, so it was dropped and
   *  the rest of the history with it. The edit itself applied; nothing is undoable. */
  undo_dropped: boolean;
  /** Non-fatal advisory toasts — e.g. dense doors/flowers packed into this edit's footprint, a block
   *  family suspected of a fixed client-side capacity (see the ComBlock crash writeup). The edit
   *  already applied; this is informational only. Empty for undo/redo. */
  warnings: string[];
  /** 27.8a-1: the records after this edit. Refetch `get_records` when `seq` differs from the last
   *  one seen; toast the air rule's drops (always 0 for undo/redo). */
  records: RecordChange;
  /** 22.3: cells whose block or paint this edit changed. 0 on a fresh edit whose `records.seq`
   *  didn't move either = a no-op (Delete over air): no undo entry, nothing unsaved. Summed over a
   *  group's entries for undo/redo. See `isNoOpEdit`. */
  changed_cells: number;
  /** 45.1: the backend `world_epoch` this edit committed on (or undo/redo ran on). A reply whose
   *  epoch isn't the open world's belongs to another world and is dropped (45.3). */
  world_epoch: number;
}

/** The backend's refusal when a load or close landed between a split edit's plan and its commit
 *  (45.2). Must equal `lib.rs`'s `WORLD_CHANGED` (`types.test.ts`). Nothing was written, so
 *  `reportError` swallows it. */
export const WORLD_CHANGED = "The world changed before the edit could apply";

/** 22.3: a fresh edit that changed no cell and no record — the backend pushed no undo entry and
 *  marked nothing dirty, so it must not bump `editEpoch` (that would mark the world unsaved). */
export function isNoOpEdit(r: Pick<EditResult, "changed_cells" | "records">, lastRecordsSeq: number | null): boolean {
  return r.changed_cells === 0 && r.records.seq === lastRecordsSeq;
}

/** `EditResult.records` (Rust `RecordChange`). `seq` is the backend's records sequence after the
 *  edit (never reset, also on `RecordsInfo`); `droppedSigns`/`droppedCmds` count the records the
 *  edit removed because their block became air (O7's toast). */
export interface RecordChange { seq: number; droppedSigns: number; droppedCmds: number; }

type EditResultHeader = {
  patch: PixelPatchHeader; invalidate: boolean;
  undo_depth: number; redo_depth: number; undo_top: string; redo_top: string; operation: string; undo_dropped: boolean;
  warnings: string[]; records: RecordChange; changed_cells: number; world_epoch: number;
};

export function decodeEditResult(buf: IpcBinary): EditResult {
  const { header, body } = decodeEnvelope<EditResultHeader>(buf);
  return {
    patch: { ...header.patch, pixels: body },
    invalidate: header.invalidate,
    undo_depth: header.undo_depth,
    redo_depth: header.redo_depth,
    undo_top: header.undo_top,
    redo_top: header.redo_top,
    operation: header.operation,
    undo_dropped: header.undo_dropped,
    warnings: header.warnings,
    records: header.records,
    changed_cells: header.changed_cells,
    world_epoch: header.world_epoch,
  };
}

/** O7: the toast for records an edit dropped — "Removed 12 signs, 1 command block (⌘Z restores)".
 *  A zero part is left out; `null` when nothing was dropped. */
export function recordsDroppedMessage(r: RecordChange, undoChord: string): string | null {
  const parts = [
    r.droppedSigns > 0 ? `${r.droppedSigns} sign${r.droppedSigns === 1 ? "" : "s"}` : "",
    r.droppedCmds > 0 ? `${r.droppedCmds} command block${r.droppedCmds === 1 ? "" : "s"}` : "",
  ].filter(Boolean);
  return parts.length ? `Removed ${parts.join(", ")} (${undoChord} restores)` : null;
}

// ---- Preview images (clipboard, prefab and new-world previews) ----

/** `lod` = world columns per pixel (1 = full resolution); only clipboard/prefab previews ever
 *  downsample, and a header without it (e.g. `PreviewImage`) decodes as 1. */
export interface PreviewData { width: number; height: number; lod: number; pixels: Uint8Array; }

/** Decode a `PreviewData`/`PreviewImage`-returning command's binary response (audit H2). */
export function decodePreviewData(buf: IpcBinary): PreviewData {
  const { header, body } = decodeEnvelope<{ width: number; height: number; lod?: number }>(buf);
  return { width: header.width, height: header.height, lod: header.lod ?? 1, pixels: body };
}

// ---- Voxel geometry (get_chunk_geometry, format 2) ----

/** One stream of a compact (v2, ROADMAP-EDIT 18.14) chunk mesh: typed views over the IPC response,
 *  ready to hand straight to `THREE.BufferAttribute`. */
export interface GeometryStream {
  /** `Int16 × 4` per vertex — fixed-point x, y, z (three-space) plus a 0 pad (D3D/ANGLE has no
   *  3×16-bit vertex format). Place the mesh at `origin`, scaled by `posScale`. */
  positions: Int16Array;
  /** `Uint8 × 4` per vertex, normalised RGBA (alpha 255 outside the transparent stream). */
  colors: Uint8Array;
  /** `Uint16 × 2` per vertex, integer: U in half-tiles, V = atlas row. Empty without a texture pack;
   *  with one, the atlas texture's `repeat = (0.5, 1 / atlasRows)` maps them exactly. */
  uvs: Uint16Array;
  /** Triangle indices (`Uint32` once a stream reaches 65 535 vertices), already cut to `indexCount`. */
  indices: Uint16Array | Uint32Array;
  vertexCount: number;
  /** Wire bytes behind this stream (all four sections) — FlyView3D's geometry budget counts these:
   *  a GPU buffer is exactly the size of the array it was uploaded from. */
  bytes: number;
}

/** Decoded `get_chunk_geometry` (format 2) result. */
export interface VoxelGeometry {
  /** Three-space position of the mesh (the chunk's corner). */
  origin: [number, number, number];
  /** Scale that turns the fixed-point positions into blocks (1/16). */
  posScale: number;
  /** Atlas height in tiles; 0 = no texture pack. */
  atlasRows: number;
  /** Opaque, transparent (water/glass/fence/new-flower), emissive (lamp faces, GPU mode only). */
  streams: [GeometryStream, GeometryStream, GeometryStream];
}

type GeometryStreamHeader = {
  vertex_count: number; index_count: number; index_u32: boolean;
  /** Byte lengths of positions, colours, uvs, indices (each a multiple of 4). */
  lens: [number, number, number, number];
};
type VoxelGeometryHeader = {
  format: number;
  origin: [number, number, number]; pos_scale: number; atlas_rows: number;
  streams: [GeometryStreamHeader, GeometryStreamHeader, GeometryStreamHeader];
};

export function decodeGeometry(buf: IpcBinary): VoxelGeometry {
  const { header, body } = decodeEnvelope<VoxelGeometryHeader>(buf);
  if (header.format !== 2) throw new Error(`Unexpected geometry format ${header.format}`);
  const sections = splitBody(body, header.streams.flatMap((s) => s.lens));
  const stream = (i: number): GeometryStream => {
    const h = header.streams[i];
    const [p, c, u, x] = sections.slice(i * 4, i * 4 + 4);
    return {
      positions: asI16(p),
      colors: c,
      uvs: asU16(u),
      indices: h.index_u32 ? asU32(x, h.index_count) : asU16(x, h.index_count),
      vertexCount: h.vertex_count,
      bytes: h.lens[0] + h.lens[1] + h.lens[2] + h.lens[3],
    };
  };
  return {
    origin: header.origin, posScale: header.pos_scale, atlasRows: header.atlas_rows,
    streams: [stream(0), stream(1), stream(2)],
  };
}

// ---- Selection / clipboard ----

export interface SelectionInfo {
  x1: number; y1: number; x2: number; y2: number;
  z_min: number; z_max: number;
  width: number; height: number; depth: number;
  /** Popcount of the shaped mask when one matches this rect exactly; null for a plain box selection. */
  cell_count: number | null;
  masked: boolean;
}

/** Decoded `get_selection_mask` result — null when the selection is a plain rectangle. */
export interface SelectionMaskInfo {
  x1: number; y1: number; x2: number; y2: number;
  bits: Uint8Array;
}

export function decodeSelectionMask(buf: IpcBinary): SelectionMaskInfo | null {
  const { header, body } = decodeEnvelope<{ x1: number; y1: number; x2: number; y2: number } | null>(buf);
  return header === null ? null : { ...header, bits: body };
}

// ---- Paste lens (UI redesign r3, Stage 14.9 — `render_paste_lens`) ----

/**
 * One decoded front/side elevation from `render_paste_lens`. `pixels` is RGBA, row-major, already
 * coloured server-side (terrain / ghost tinted toward clipboard green / buried red / cleared amber
 * hatch — see the backend's `voxel_core::render::paste_lens` doc comment) — the frontend only blits
 * it and draws the Z ruler + ghost-bottom line on top; it does no compositing of its own.
 *
 * `lod` is world columns per output-image column (Z rows are always 1:1, per `PixelPatch`'s LOD
 * convention elsewhere in this file). `colLo` is the world coordinate (X for front, Y for side) of
 * image column 0; `zLo`/`zHi` are the world Z of the image's last/first row. `ghostZMin`/`ghostZMax`
 * are null when every clipboard column is skipped (nothing would be pasted — e.g. every column
 * fell outside a shaped clipboard's mask, or terrain mode found no surface anywhere).
 */
export interface PasteLensResult {
  width: number; height: number; lod: number;
  colLo: number; zLo: number; zHi: number;
  footprintLo: number; footprintHi: number;
  ghostZMin: number | null; ghostZMax: number | null;
  /** Cell counts over the whole clipboard volume (not pixels) — see `approx`. */
  buried: number; cleared: number; floatingCols: number;
  /** The three counts above were estimated from a strided sample (a huge clipboard) — show "≈". */
  approx: boolean;
  pixels: Uint8Array;
}

type PasteLensHeader = {
  width: number; height: number; lod: number;
  col_lo: number; z_lo: number; z_hi: number;
  footprint_lo: number; footprint_hi: number;
  ghost_z_min: number | null; ghost_z_max: number | null;
  buried: number; cleared: number; floating_cols: number;
  approx: boolean;
};

function pasteLensView(h: PasteLensHeader, pixels: Uint8Array): PasteLensResult {
  return {
    width: h.width, height: h.height, lod: h.lod,
    colLo: h.col_lo, zLo: h.z_lo, zHi: h.z_hi,
    footprintLo: h.footprint_lo, footprintHi: h.footprint_hi,
    ghostZMin: h.ghost_z_min, ghostZMax: h.ghost_z_max,
    buried: h.buried, cleared: h.cleared, floatingCols: h.floating_cols,
    approx: h.approx,
    pixels,
  };
}

/** Decode a `render_paste_lens` binary response (audit H2 framing — see codec.ts): both views from
 *  one call (20.3). They share the Z window and the cell counts. */
export function decodePasteLensPair(buf: IpcBinary): { front: PasteLensResult; side: PasteLensResult } {
  const { header: h, body } = decodeEnvelope<{ front: PasteLensHeader; side: PasteLensHeader; lens: [number, number] }>(buf);
  const [front, side] = splitBody(body, h.lens);
  return { front: pasteLensView(h.front, front), side: pasteLensView(h.side, side) };
}

// ---- Selection lens (Stage 20.3/20.5 — `render_selection_lens`) ----

/** One image from `render_selection_lens`. RGBA, row-major. Elevations (`front`/`side`) are full
 *  world height with rows 1:1 and `lod` world columns per image column; `top` is point-sampled
 *  every `lod` blocks on both axes and also has `rowLo` (world Y of image row 0). `colLo` is the
 *  world X (front/top) or Y (side) of image column 0; `footprintLo/Hi` is the selection along that
 *  axis. A selected block is drawn at alpha 255, context / masked-out terrain at 128. */
export interface SelectionLensImage {
  width: number; height: number; lod: number;
  colLo: number; rowLo: number | null;
  footprintLo: number; footprintHi: number;
  pixels: Uint8Array;
}

/** `render_selection_lens`'s reply: front + side (`top: false`) or top only (`top: true`).
 *  `zLo`/`zHi` are the elevations' bottom/top rows (the selection's own z range for top);
 *  `terrainZHi` is the highest block on either elevation, for the initial framing. */
export interface SelectionLensResult {
  front: SelectionLensImage | null;
  side: SelectionLensImage | null;
  top: SelectionLensImage | null;
  zLo: number; zHi: number; terrainZHi: number | null;
}

type SelectionLensHeader = {
  views: {
    kind: "front" | "side" | "top"; width: number; height: number; lod: number;
    col_lo: number; row_lo: number | null; footprint_lo: number; footprint_hi: number;
  }[];
  lens: number[];
  z_lo: number; z_hi: number; terrain_z_hi: number | null;
};

export function decodeSelectionLens(buf: IpcBinary): SelectionLensResult {
  const { header: h, body } = decodeEnvelope<SelectionLensHeader>(buf);
  const parts = splitBody(body, h.lens);
  const out: SelectionLensResult = { front: null, side: null, top: null, zLo: h.z_lo, zHi: h.z_hi, terrainZHi: h.terrain_z_hi };
  h.views.forEach((v, i) => {
    out[v.kind] = {
      width: v.width, height: v.height, lod: v.lod,
      colLo: v.col_lo, rowLo: v.row_lo,
      footprintLo: v.footprint_lo, footprintHi: v.footprint_hi,
      pixels: parts[i],
    };
  });
  return out;
}

export interface ClipboardInfo {
  width: number;
  height: number;
  depth: number;
  z_anchor: number;
  /** True when the clipboard carries a non-rectangular footprint (paste skips unmasked columns). */
  masked: boolean;
  /** `.epfab` ORGN provenance (ROADMAP-LINK 21.6) — absolute/server coordinates of the copied box;
   *  `null`/absent when unknown. `source`: 0 a VuencEdit world · 1 inside a round-trip placement ·
   *  2 exported by VuencLink. Not surfaced in the UI yet. */
  origin?: { ax: number; ay: number; az: number; source: number; rtid: number } | null;
}

export type ExtrudeAxis = "z+" | "z-" | "x+" | "x-" | "y+" | "y-";
export type LongOpKind = "png" | "save" | "autosave" | "load";

// ---- Signs (256z-format plan, Phase 4) ----

/** One sign from `get_records` (27.0b). `x`/`y` are editor-local (min_x/min_y offset applied on
 *  the Rust side); `z` is an absolute height. `i` is the record's index in the world's trailer. */
export interface SignInfo {
  i: number;
  x: number;
  y: number;
  z: number;
  /** Anchor face: 0 −x, 1 +x, 2 bottom, 3 top, 4 −y, 5 +y. */
  a: number;
  /** Board colour: a paint byte, 1..54. */
  b: number;
  /** The quarter turn the text faces: 0 −x, 1 −y, 2 +x, 3 +y. */
  c: number;
  text: string;
}

/** One command block from `get_records` (same coordinates as `SignInfo`). */
export interface CmdInfo {
  i: number;
  x: number;
  y: number;
  z: number;
  flags: number;
  script: string;
}

export interface RecordCounts { signs: number; cmds: number; }

/** `get_records`: the world's signs + command blocks (its post-directory trailer, 27.0b). */
export interface RecordsInfo {
  /** "none" (no trailer), "parsed", or "opaque" (kept as is, can't be edited; `why` says why). */
  status: "none" | "parsed" | "opaque";
  why: string;
  /** The trailer's size as the next save writes it, and the cap (1 MiB). */
  bytes: number;
  cap: number;
  signs: SignInfo[];
  cmds: CmdInfo[];
  /** Records brought in from the game's sidecar files on load and not yet saved into the world. */
  adopted: RecordCounts;
  /** The backend's records sequence at this snapshot (27.8a-1): the baseline `EditResult.records.seq`
   *  is compared against. */
  seq: number;
}

export interface AutosaveInfo {
  world_name: string;
  source_path: string | null;
  timestamp: number; // unix seconds
  /** 1 = journaled base+journal sidecars; 2 = journal + `base` naming its base image (18.9);
   *  3 = a native Eden CE session's own working copy (`session`, Stage 37.N4b). All recover via
   *  `load_autosave`. (Format 0, the legacy single file, is no longer offered.) */
  format: number;
  /** Journal's own base id, 16 bytes — only meaningful when `format >= 1`. */
  base_id: number[];
  /** Format 2: the image the journal replays onto — the user's world file (`source`), an `.emod`
   *  at a given commit (`emod`, Stage 26.6) or a private copy in the app data dir (`clone`). Absent
   *  for format 1. */
  base?:
    | { kind: "clone" }
    | { kind: "source"; path: string; len: number; mtime_ns: number; file_id: [number, number] }
    | { kind: "emod"; file: { path: string }; committed_len: number; commit_offset: number; commit_crc: number; commit_seq: number }
    | null;
  /** Format 2: whether that base can still be used. `changed`/`missing` only happen for a `source`
   *  or `emod` base (the file was saved/edited since, or moved/deleted/offline). `copy` is `emod`
   *  only: another program saved the `.emod` since, but the autosave can still be recovered as an
   *  unsaved copy. */
  base_status?: "ok" | "changed" | "missing" | "copy" | null;
  /** Format 3: the working copy the autosave is, and the `.emod` it was opened from (`user`, `null`
   *  for a world with no file). `base_status` describes `user`; for a session both `copy` and
   *  `changed` recover as an unsaved copy (the working copy holds the whole world). */
  session?: {
    file: string;
    len: number;
    user: { file: { path: string }; committed_len: number; commit_offset: number; commit_crc: number; commit_seq: number } | null;
  } | null;
}
