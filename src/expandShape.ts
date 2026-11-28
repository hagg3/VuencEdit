import type { ExpandShape } from "./SizeLine";

export type ShapeKind = ExpandShape["kind"];

/** Grow-by-N's range and default (Rust clamps to the same 1–32). */
export const GROW_MIN = 1;
export const GROW_MAX = 32;
export const GROW_DEFAULT = 16;

/** The dialog's radio rows, in order. */
export const SHAPE_LABELS: Record<ShapeKind, string> = {
  preview: "What the preview shows",
  grow: "Grow by",
  holes: "Fill holes",
  square: "180×180 square",
};
export const SHAPE_ORDER: ShapeKind[] = ["preview", "grow", "holes", "square"];

/** `expand_shape_counts` (Rust): chunks each shape would add. */
export interface ShapeCounts { preview: number; grow: number; holes: number; square: number }

export function clampGrow(n: number): number {
  return Number.isFinite(n) ? Math.min(GROW_MAX, Math.max(GROW_MIN, Math.round(n))) : GROW_DEFAULT;
}

/** The shape to start on: Preview when new land is generated from a seed (the world's own, or one
 *  picked here: the map ghost shows exactly those chunks), Square for a Template fill (the template's
 *  real extent). `fill` is `expand_fill`'s kind, or null while it loads. */
export function defaultShape(fill: "classic" | "unseeded" | "refused" | null, pickedSeed: boolean): ShapeKind {
  return fill === "classic" || (fill === "unseeded" && pickedSeed) ? "preview" : "square";
}

export function toShape(kind: ShapeKind, n: number): ExpandShape {
  return kind === "grow" ? { kind, n: clampGrow(n) } : ({ kind } as ExpandShape);
}

/** Compact chunk count: 842, 1.2k, 165.7k, 2.4M. */
export function fmtCount(n: number): string {
  if (n < 1000) return String(n);
  if (n < 1_000_000) return `${(n / 1000).toFixed(n < 10_000 ? 1 : n < 100_000 ? 1 : 0).replace(/\.0$/, "")}k`;
  return `${(n / 1_000_000).toFixed(1).replace(/\.0$/, "")}M`;
}
