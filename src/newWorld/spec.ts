/**
 * `NewWorldSpec`: the TS side of Rust's `worldgen::NewWorldSpec` serde enum (`#[serde(tag = "kind")]`,
 * camelCase fields). One `create_world` and one `preview_world` invoke take it, so a new terrain type is a
 * new variant here and in Rust, never a new command (plan `worldgen-rewrite-plan-2026-11-22.md` §0 #2).
 */
import { invoke } from "@tauri-apps/api/core";
import { decodeEnvelope, type IpcBinary } from "../codec";

export type WorldHeight = 64 | 256;

export interface ClassicSpec {
  kind: "classic";
  seed: number;
  scale4: number;
  hilliness: number;
  caves: number;
  trees: number;
  flowers: boolean;
  clouds: boolean;
}

export interface FlatSpec { kind: "flat"; stoneDepth: number; dirtDepth: number }

/** Legacy (VuencEdit-only, whole-world): the old `create_natural_world` parameters, unchanged. */
export interface NaturalSpec {
  kind: "natural";
  seed: number; baseHeight: number; roughnessLevel: number; erosionLevel: number; terrainScaleLevel: number;
  extreme: boolean; waterMode: "none" | "ponds" | "lakes" | "ocean"; rivers: boolean;
  biome: "grassland" | "desert" | "snow" | "lava" | "classic"; biomeMode: number; biomeScaleLevel: number;
  snowCaps: boolean; treeDensity: number; caveDensity: number; caveStyle: number; caverns: boolean;
  floodCaves: boolean; oreDensity: number; vegetation: number; structures: number; clouds: boolean;
}

/** Legacy (VuencEdit-only, whole-world, always square): the old `create_tg2_world` parameters, unchanged. */
export interface Tg2Spec {
  kind: "tg2";
  seed: number; terrainType: number; skyIslands: boolean; structFreq: number; clouds: boolean;
  amplitude: number; seaLevelOff: number; blend: boolean; caves: boolean; tallCaves: boolean;
  customBiomes: number[] | null;
}

export type NewWorldSpec = ClassicSpec | FlatSpec | NaturalSpec | Tg2Spec;

/** The saved area in chunks (Classic/Flat: centred on chunk 4096,4096). */
export interface Area { w: number; h: number }

/** Hard cap per side (owner, 2026-11-22). Classic and Flat stream, so RAM isn't the limit. */
export const MAX_AREA_SIDE = 256;
/** Natural keeps its old whole-world cap; TG2 its own square cap. */
export const MAX_NATURAL_SIDE = 128;
export const MAX_TG2_SIDE = 180;
/** Past this the size readout turns into a warning. */
export const LARGE_FILE_BYTES = 1 << 30;

/** The `.eden` file's size: header + chunks + 16-byte directory rows. */
export function fileBytes(area: Area, height: WorldHeight): number {
  const n = area.w * area.h;
  return 192 + n * (height === 256 ? 131_072 : 32_768) + n * 16;
}

export function formatBytes(b: number): string {
  if (b >= 1 << 30) return `${(b / (1 << 30)).toFixed(1)} GB`;
  if (b >= 1 << 20) return `${Math.round(b / (1 << 20))} MB`;
  return `${Math.max(1, Math.round(b / 1024))} KB`;
}

/** What a preview shows. Classic adds where the saved area and spawn fall, in image pixels. */
export interface WorldPreview {
  width: number;
  height: number;
  pixels: Uint8Array;
  /** Classic only: the saved area's rectangle `[x, y, w, h]`, clipped to the image (absent when it
   *  lies wholly outside), and the spawn pixel. */
  area?: [number, number, number, number];
  spawn?: [number, number];
  /** Classic only: blocks per preview pixel. */
  step?: number;
}

export function decodeWorldPreview(buf: IpcBinary): WorldPreview {
  const { header, body } = decodeEnvelope<Omit<WorldPreview, "pixels">>(buf);
  return { ...header, pixels: body };
}

export interface CreateArgs { spec: NewWorldSpec; path: string; name: string; height: WorldHeight; area: Area }

export function createWorld(args: CreateArgs): Promise<void> {
  return invoke("create_world", { ...args });
}

export async function previewWorld(spec: NewWorldSpec, height: WorldHeight, area: Area): Promise<WorldPreview> {
  return decodeWorldPreview(await invoke<ArrayBuffer>("preview_world", { spec, height, area }));
}

/** The world-name rule shared with rename (`validate_world_name` in lib.rs): at most 48 characters of
 *  A–Z, a–z, 0–9, spaces and `'`. Anything else is dropped as it is typed. */
export const NAME_MAX = 48;
export function cleanWorldName(s: string): string {
  return s.replace(/[^A-Za-z0-9' ]/g, "").slice(0, NAME_MAX);
}
