/**
 * Map grid overlay maths (Stage 42.1): which block / chunk lines are visible, where they land in
 * CSS px (snapped to device pixels so spacing never wobbles at fractional zoom or 1.5× DPR), and
 * how strongly the block lines show at the current zoom. Pure — `MapCanvas.draw()` only strokes
 * what this returns.
 */

/** Block lines fade in from this many px/block… */
export const BLOCK_GRID_FADE_START = 6;
/** …and reach full strength here. */
export const BLOCK_GRID_FADE_FULL = 10;
/** Chunk lines show from this zoom (unchanged from the pre-42 chunk grid). */
export const CHUNK_GRID_MIN_SCALE = 4;
/** A pass that would emit more lines than this is a bug (an 8K canvas at 6 px/block is ~1,300): draw nothing. */
export const MAX_GRID_LINES = 4000;

export interface GridView { x: number; y: number; scale: number; dpr: number; cw: number; ch: number }
/** Device-pixel-snapped CSS positions of the visible lines, and the pass's overall strength (0…1). */
export interface GridLines { xs: number[]; ys: number[]; alpha: number }
export interface GridResult {
  block: GridLines | null;
  chunk: GridLines | null;
  /** The viewport ∩ map rect the lines are clipped to (CSS px). */
  clip: { left: number; top: number; right: number; bottom: number };
}

/** 0 at/below 6 px/block, 1 at/above 10, linear between. */
export function blockGridAlpha(scale: number): number {
  const t = (scale - BLOCK_GRID_FADE_START) / (BLOCK_GRID_FADE_FULL - BLOCK_GRID_FADE_START);
  return t <= 0 ? 0 : t >= 1 ? 1 : t;
}

/** The second stroke of a two-tone line sits one device pixel right/below the first. */
export function gridLineOffset(dpr: number): number { return 1 / dpr; }

function pass(v: GridView, mapW: number, mapH: number, every: number, skip16: boolean, alpha: number): GridLines | null {
  const { x: vx, y: vy, scale, dpr, cw, ch } = v;
  const visX1 = -vx / scale, visY1 = -vy / scale, visX2 = (cw - vx) / scale, visY2 = (ch - vy) / scale;
  const gx1 = Math.max(0, Math.ceil(visX1 / every)), gx2 = Math.min(Math.floor(mapW / every), Math.floor(visX2 / every));
  const gy1 = Math.max(0, Math.ceil(visY1 / every)), gy2 = Math.min(Math.floor(mapH / every), Math.floor(visY2 / every));
  if (gx2 < gx1 && gy2 < gy1) return null;
  const count = Math.max(0, gx2 - gx1 + 1) + Math.max(0, gy2 - gy1 + 1);
  if (count > MAX_GRID_LINES) return null;
  const snap = (g: number, off: number) => (Math.round((g * every * scale + off) * dpr) + 0.5) / dpr;
  const xs: number[] = [], ys: number[] = [];
  for (let g = gx1; g <= gx2; g++) if (!(skip16 && (g * every) % 16 === 0)) xs.push(snap(g, vx));
  for (let g = gy1; g <= gy2; g++) if (!(skip16 && (g * every) % 16 === 0)) ys.push(snap(g, vy));
  return xs.length || ys.length ? { xs, ys, alpha } : null;
}

export function gridLines(v: GridView, mapW: number, mapH: number, o: { block: boolean; chunk: boolean }): GridResult {
  const clip = {
    left: Math.max(0, v.x), top: Math.max(0, v.y),
    right: Math.min(v.cw, mapW * v.scale + v.x), bottom: Math.min(v.ch, mapH * v.scale + v.y),
  };
  const chunkOn = o.chunk && v.scale >= CHUNK_GRID_MIN_SCALE;
  const a = o.block ? blockGridAlpha(v.scale) : 0;
  return {
    block: a > 0 ? pass(v, mapW, mapH, 1, chunkOn, a) : null,
    chunk: chunkOn ? pass(v, mapW, mapH, 16, false, 1) : null,
    clip,
  };
}

/** A device-pixel-snapped rect in CSS px. */
export interface CssRect { x: number; y: number; w: number; h: number }

/** The CSS-px rect of one cell, edges snapped to device pixels so neighbouring cells share edges exactly. */
function cellRect(v: GridView, cx: number, cy: number): CssRect {
  const e = (g: number, off: number) => Math.round((g * v.scale + off) * v.dpr) / v.dpr;
  const x1 = e(cx, v.x), x2 = e(cx + 1, v.x), y1 = e(cy, v.y), y2 = e(cy + 1, v.y);
  return { x: x1, y: y1, w: Math.max(x2 - x1, 1 / v.dpr), h: Math.max(y2 - y1, 1 / v.dpr) };
}

/** Hover outline (42.2): the cell under the cursor, or null when it lies outside the map. */
export function hoverCellRect(v: GridView, cell: { x: number; y: number }, mapW: number, mapH: number): CssRect | null {
  if (cell.x < 0 || cell.y < 0 || cell.x >= mapW || cell.y >= mapH) return null;
  return cellRect(v, cell.x, cell.y);
}

/** Crosshair (42.2): the cursor cell's row and column as two bands clipped to the map; empty when outside the map. */
export function crosshairBands(v: GridView, cell: { x: number; y: number }, mapW: number, mapH: number): CssRect[] {
  if (cell.x < 0 || cell.y < 0 || cell.x >= mapW || cell.y >= mapH) return [];
  const c = cellRect(v, cell.x, cell.y);
  const left = Math.max(0, v.x), top = Math.max(0, v.y);
  const right = Math.min(v.cw, mapW * v.scale + v.x), bottom = Math.min(v.ch, mapH * v.scale + v.y);
  const bands: CssRect[] = [];
  if (right > left) bands.push({ x: left, y: c.y, w: right - left, h: c.h });
  if (bottom > top) bands.push({ x: c.x, y: top, w: c.w, h: bottom - top });
  return bands;
}
