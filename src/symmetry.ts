/**
 * Symmetry drawing maths (Stage 42.6). **Pure** — no canvas, no React. `MapCanvas` calls
 * `symmetryPoints` on the cells of a stroke / shape / polygon just before `onDrawStroke`, so every
 * copy rides in the *same* call (one stroke = one undo step), and strokes the axis guide from
 * `axisGuide`. Session-only state: nothing here is persisted.
 *
 * Cells are integer block coordinates; a cell `x` has its centre at `x + 0.5`. The axis centre is in
 * HALF-block units (`cx2 = 2 × world x`), so odd and even widths both mirror exactly:
 *   mirror X:  x → cx2 − 1 − x        (exact integer maths)
 *   radial:    rotate the cell centre about (cx2/2, cy2/2) by k·360/n, then floor. Multiples of 90°
 *              use exact integer swaps (no trig); 3/6/8-way use trig with a tiny epsilon, so a thin
 *              line can leave single-cell gaps (accepted; noted in Help).
 */
import type { WP } from "./drawTools";

export type RadialN = 2 | 3 | 4 | 6 | 8;
export const RADIAL_NS: readonly RadialN[] = [2, 3, 4, 6, 8];

export interface SymmetryConfig {
  on: boolean;
  mode: "mirror" | "radial";
  /** Mirror mode: either or both. */
  mirrorX: boolean;
  mirrorY: boolean;
  /** Radial mode. */
  n: RadialN;
  /** Radial + mirror = dihedral, 2n copies. */
  radialMirror: boolean;
  /** Axis centre in half-block units (2 × world coordinate). */
  cx2: number;
  cy2: number;
}

export const DEFAULT_SYMMETRY: SymmetryConfig = {
  on: false, mode: "mirror", mirrorX: true, mirrorY: false, n: 4, radialMirror: false, cx2: 0, cy2: 0,
};

/** Number of copies a stroke becomes (including the original). 1 when off. */
export function symmetryCopies(cfg: SymmetryConfig): number {
  if (!cfg.on) return 1;
  if (cfg.mode === "mirror") return (cfg.mirrorX ? 2 : 1) * (cfg.mirrorY ? 2 : 1);
  return cfg.radialMirror ? cfg.n * 2 : cfg.n;
}

/** True when the config would actually produce more than one copy. */
export const symmetryActive = (cfg: SymmetryConfig): boolean => symmetryCopies(cfg) > 1;

/** One transform: index `k` of `symmetryCopies(cfg)`. k = 0 is always the identity. */
type Xf = (x: number, y: number) => [number, number];

function transforms(cfg: SymmetryConfig): Xf[] {
  const { cx2, cy2 } = cfg;
  if (cfg.mode === "mirror") {
    const out: Xf[] = [(x, y) => [x, y]];
    if (cfg.mirrorX) out.push((x, y) => [cx2 - 1 - x, y]);
    if (cfg.mirrorY) out.push((x, y) => [x, cy2 - 1 - y]);
    if (cfg.mirrorX && cfg.mirrorY) out.push((x, y) => [cx2 - 1 - x, cy2 - 1 - y]);
    return out;
  }
  const out: Xf[] = [];
  const n = cfg.n;
  for (let k = 0; k < n; k++) {
    const rot = rotator(k, n, cx2, cy2);
    out.push(rot);
  }
  if (cfg.radialMirror) {
    for (let k = 0; k < n; k++) {
      const rot = rotator(k, n, cx2, cy2);
      // Reflect across the horizontal axis line through the centre, then rotate.
      out.push((x, y) => rot(x, cy2 - 1 - y));
    }
  }
  return out;
}

/** Rotate cell (x, y) by k·360/n about the half-block centre. Exact for multiples of 90°. */
function rotator(k: number, n: number, cx2: number, cy2: number): Xf {
  if (k === 0) return (x, y) => [x, y];
  // Cell centre relative to the axis centre, in half-blocks (integers): u = 2x + 1 − cx2.
  const quarter = (4 * k) % n === 0 ? ((4 * k) / n) % 4 : -1; // 90° steps, when k·360/n is one
  const toCell = (u: number, v: number): [number, number] =>
    [Math.floor((cx2 + u) / 2), Math.floor((cy2 + v) / 2)];
  if (quarter >= 0) {
    return (x, y) => {
      const u = 2 * x + 1 - cx2, v = 2 * y + 1 - cy2;
      switch (quarter) {
        case 1: return toCell(-v, u);
        case 2: return toCell(-u, -v);
        case 3: return toCell(v, -u);
        default: return toCell(u, v);
      }
    };
  }
  const th = (2 * Math.PI * k) / n;
  const c = Math.cos(th), s = Math.sin(th);
  const EPS = 1e-9;
  return (x, y) => {
    const u = 2 * x + 1 - cx2, v = 2 * y + 1 - cy2;
    return [Math.floor((cx2 + u * c - v * s) / 2 + EPS), Math.floor((cy2 + u * s + v * c) / 2 + EPS)];
  };
}

/**
 * Expand `pts` into every symmetric copy: original first, then each copy in order, deduplicated
 * (first-seen order) and clipped to `[0, mapW) × [0, mapH)`. `on: false` (or a config with one copy)
 * returns the input array itself, untouched.
 */
export function symmetryPoints(pts: WP[], cfg: SymmetryConfig, mapW: number, mapH: number): WP[] {
  if (!symmetryActive(cfg)) return pts;
  const xfs = transforms(cfg);
  const seen = new Set<number>();
  const out: WP[] = [];
  for (const f of xfs) {
    for (const p of pts) {
      const [x, y] = f(p.x, p.y);
      if (x < 0 || y < 0 || x >= mapW || y >= mapH) continue;
      const key = y * mapW + x;
      if (seen.has(key)) continue;
      seen.add(key);
      out.push({ x, y });
    }
  }
  return out;
}

/** A cache key covering everything that changes the copies (not `on`: an off config has one copy). */
export const symKey = (c: SymmetryConfig): string =>
  `${c.on ? 1 : 0}${c.mode}${c.mirrorX ? "x" : ""}${c.mirrorY ? "y" : ""}${c.n}${c.radialMirror ? "m" : ""}@${c.cx2},${c.cy2}`;

/** The name the stage brief uses for the same transform. */
export const mirrorPoints = symmetryPoints;

/** Tuple form for `onDrawStroke`'s `[x, y][]` payload. */
export function symmetryTuples(pts: WP[], cfg: SymmetryConfig, mapW: number, mapH: number): [number, number][] {
  return symmetryPoints(pts, cfg, mapW, mapH).map(p => [p.x, p.y] as [number, number]);
}

/** Bounding box (cell coords, inclusive) of each copy of the box `a`–`b`, for huge-ghost outlines. */
export function symmetryBoxes(a: WP, b: WP, cfg: SymmetryConfig): { x1: number; y1: number; x2: number; y2: number }[] {
  if (!symmetryActive(cfg)) return [];
  const corners: [number, number][] = [[a.x, a.y], [b.x, a.y], [a.x, b.y], [b.x, b.y]];
  return transforms(cfg).slice(1).map(f => {
    const q = corners.map(([x, y]) => f(x, y));
    return {
      x1: Math.min(...q.map(c => c[0])), y1: Math.min(...q.map(c => c[1])),
      x2: Math.max(...q.map(c => c[0])), y2: Math.max(...q.map(c => c[1])),
    };
  });
}

/** Above this many ghost cells (after copies) the ghost shows outlines instead of every cell. */
export const GHOST_CELL_LIMIT = 200_000;

// ── Axis placement ─────────────────────────────────────────────────────────────────────────────

/** World coordinate → half-block axis position, clamped to the map. */
export function snapAxis(w: number, mapSize: number): number {
  return Math.max(0, Math.min(2 * mapSize, Math.round(w * 2)));
}

/** Axis centred on a world-space point (view centre / selection centre), snapped to half-blocks. */
export function axisAt(cfg: SymmetryConfig, wx: number, wy: number, mapW: number, mapH: number): SymmetryConfig {
  return { ...cfg, cx2: snapAxis(wx, mapW), cy2: snapAxis(wy, mapH) };
}

// ── Axis guide (overlay maths) ─────────────────────────────────────────────────────────────────

export interface GuideLine { x1: number; y1: number; x2: number; y2: number; faint: boolean }
export interface AxisGuide { lines: GuideLine[]; handle: { x: number; y: number } }

/** Where the ray from (ox, oy) in direction (dx, dy) leaves the rectangle [0,w]×[0,h]. */
function rayExit(ox: number, oy: number, dx: number, dy: number, w: number, h: number): [number, number] {
  let t = Infinity;
  if (dx > 1e-9) t = Math.min(t, (w - ox) / dx); else if (dx < -1e-9) t = Math.min(t, (0 - ox) / dx);
  if (dy > 1e-9) t = Math.min(t, (h - oy) / dy); else if (dy < -1e-9) t = Math.min(t, (0 - oy) / dy);
  if (!Number.isFinite(t) || t < 0) t = 0;
  return [ox + dx * t, oy + dy * t];
}

/**
 * The guide in world (block) coordinates: mirror → the active X / Y lines; radial → n spokes from the
 * centre (faint), plus the mirror line when `radialMirror`. `handle` is the centre. Null when off.
 */
export function axisGuide(cfg: SymmetryConfig, mapW: number, mapH: number): AxisGuide | null {
  if (!cfg.on || !symmetryActive(cfg)) return null;
  const cx = cfg.cx2 / 2, cy = cfg.cy2 / 2;
  const lines: GuideLine[] = [];
  if (cfg.mode === "mirror") {
    if (cfg.mirrorX) lines.push({ x1: cx, y1: 0, x2: cx, y2: mapH, faint: false });
    if (cfg.mirrorY) lines.push({ x1: 0, y1: cy, x2: mapW, y2: cy, faint: false });
  } else {
    for (let k = 0; k < cfg.n; k++) {
      const th = (2 * Math.PI * k) / cfg.n;
      const [ex, ey] = rayExit(cx, cy, Math.cos(th), Math.sin(th), mapW, mapH);
      lines.push({ x1: cx, y1: cy, x2: ex, y2: ey, faint: true });
    }
    if (cfg.radialMirror) lines.push({ x1: 0, y1: cy, x2: mapW, y2: cy, faint: false });
  }
  return { lines, handle: { x: cx, y: cy } };
}

/** Is a screen point (CSS px) within `radiusPx` of the axis handle? `view` maps world → screen. */
export function hitAxisHandle(
  cfg: SymmetryConfig, sx: number, sy: number, view: { x: number; y: number; scale: number }, radiusPx = 8,
): boolean {
  if (!cfg.on || !symmetryActive(cfg)) return false;
  const hx = (cfg.cx2 / 2) * view.scale + view.x, hy = (cfg.cy2 / 2) * view.scale + view.y;
  return (sx - hx) ** 2 + (sy - hy) ** 2 <= radiusPx * radiusPx;
}

/** Short label for the options-bar button: "Mirror" off, "Sym: X", "Sym: XY", "Sym: 8" / "Sym: 8✱". */
export function symmetryLabel(cfg: SymmetryConfig): string {
  if (!cfg.on) return "Mirror";
  if (cfg.mode === "mirror") return cfg.mirrorX || cfg.mirrorY ? `Sym: ${cfg.mirrorX ? "X" : ""}${cfg.mirrorY ? "Y" : ""}` : "Mirror";
  return `Sym: ${cfg.n}${cfg.radialMirror ? "✱" : ""}`;
}
