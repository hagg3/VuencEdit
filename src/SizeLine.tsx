import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { MODAL_TEXT } from "./designTokens";
import { DANGER_HEX, RAMP, mix } from "./theme/theme";
import { FONT } from "./ribbon/tokens";
import type { OutputFormat } from "./outputFormat";

const RED_LIGHT = mix(RAMP.white, DANGER_HEX, 0.5);

export interface Hint { bytes: number; free: number | null }

/** GB above a gigabyte, MB below, so it never reads "0.0 GB". */
export function fmt(b: number): string {
  return b >= 2 ** 30 ? `${(b / 2 ** 30).toFixed(1)} GB` : `${Math.max(1, Math.round(b / 2 ** 20))} MB`;
}

/** The line's copy: "Needs ≈ 120 MB, 40 GB free." (the free part is dropped when unknown). */
export function sizeLineText(h: Hint): string {
  return `Needs ≈ ${fmt(h.bytes)}${h.free !== null ? `, ${fmt(h.free)} free` : ""}.`;
}

/** Rust `ExpandShape` (`worldgen/rebuild.rs`). */
export type ExpandShape = { kind: "preview" } | { kind: "grow"; n: number } | { kind: "holes" } | { kind: "square" };

/** One line before the file picker (41.4): the new file's size and the free space beside the open
 *  world. Red when it won't fit (`ensure_room_for` refuses the same case later). Pass `newChunks`
 *  (Materialize) or `expandShape` (Expand). */
export default function SizeLine({ newChunks, expandShape, format, rect, seed }: {
  newChunks?: number; expandShape?: ExpandShape;
  /** The output format (41.7b): `emod` is sized by the append writer. */
  format?: OutputFormat;
  /** Materialize's selection `[cx1, cy1, cx2, cy2]`, so an `.emod` estimate can sample real columns. */
  rect?: [number, number, number, number];
  /** A seed picked in the dialog (39.4): the land it will generate is what gets sized. */
  seed?: number | null;
}) {
  const [hint, setHint] = useState<Hint | null>(null);
  useEffect(() => {
    let live = true;
    invoke<Hint>("output_size_hint", {
      newChunks: newChunks ?? null, expandShape: expandShape ?? null, format: format ?? null, rect: rect ?? null,
      seed: seed ?? null,
    })
      .then(h => { if (live) setHint(h); })
      .catch(() => { if (live) setHint(null); });
    return () => { live = false; };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [newChunks, JSON.stringify(expandShape), format, rect?.join(","), seed]);
  if (!hint) return null;
  const tight = hint.free !== null && hint.free < hint.bytes + Math.min(hint.bytes / 16, 64 * 2 ** 20);
  return (
    <div style={{ fontSize: FONT.label, color: tight ? RED_LIGHT : MODAL_TEXT.label, marginBottom: 12 }}>
      {sizeLineText(hint)}
    </div>
  );
}
