import { useEffect, useRef, useState } from "react";
import { MAP, RAMP } from "../theme/theme";
import { v } from "../theme/cssVars";
import { spinnerStyle } from "../designTokens";
import { FONT, TEXT_DIM } from "../ribbon/tokens";
import { putPatchPixels } from "../viewportUtils";
import type { WorldPreview } from "./spec";

/** Re-render this long after the last change (seed hunting stays one click per roll). */
const PREVIEW_DEBOUNCE_MS = 250;

/**
 * Live preview: fetches `PREVIEW_DEBOUNCE_MS` after `key` last changed, keeping the previous image on
 * screen meanwhile. A response a newer change has overtaken is dropped.
 */
export function useLivePreview(
  active: boolean, key: string, fetcher: () => Promise<WorldPreview>, onError: (msg: string) => void,
) {
  const [preview, setPreview] = useState<WorldPreview | null>(null);
  // The key whose request last finished (well or badly): busy until it catches up with `key`.
  const [doneKey, setDoneKey] = useState<string | null>(null);
  const latest = useRef({ fetcher, onError });
  useEffect(() => { latest.current = { fetcher, onError }; });
  useEffect(() => {
    if (!active) return;
    let stale = false;
    const timer = setTimeout(async () => {
      try {
        const p = await latest.current.fetcher();
        if (!stale) setPreview(p);
      } catch (e) {
        if (!stale) latest.current.onError(String(e));
      } finally {
        if (!stale) setDoneKey(key);
      }
    }, PREVIEW_DEBOUNCE_MS);
    return () => { stale = true; clearTimeout(timer); };
  }, [active, key]);
  return { preview, busy: active && doneKey !== key };
}

/** The preview's on-screen box (CSS px). */
const BOX = 256;

/**
 * A preview image fitted into `BOX`, nearest-neighbour. A Classic preview also gets the saved area's
 * outline and a spawn cross (the image runs past the saved area: Classic land doesn't stop there).
 */
export function PreviewCanvas({ preview, busy }: { preview: WorldPreview | null; busy: boolean }) {
  const ref = useRef<HTMLCanvasElement>(null);
  const scale = preview ? Math.min(BOX / preview.width, BOX / preview.height) : 1;
  const w = preview ? Math.round(preview.width * scale) : BOX;
  const h = preview ? Math.round(preview.height * scale) : BOX;
  useEffect(() => {
    const c = ref.current;
    if (!c || !preview) return;
    const dpr = window.devicePixelRatio || 1;
    c.width = Math.round(w * dpr); c.height = Math.round(h * dpr);
    const ctx = c.getContext("2d");
    if (!ctx) return;
    // `pixels` is a view over the IPC envelope: `putPatchPixels` honours its byteOffset (codec.test.ts).
    const src = document.createElement("canvas");
    src.width = preview.width; src.height = preview.height;
    const sctx = src.getContext("2d");
    if (!sctx) return;
    putPatchPixels(sctx, preview, 0, 0);
    ctx.imageSmoothingEnabled = false;
    ctx.drawImage(src, 0, 0, c.width, c.height);
    const k = scale * dpr;
    if (preview.area) {
      const [x, y, aw, ah] = preview.area;
      ctx.lineWidth = Math.max(1, Math.round(1.5 * dpr));
      ctx.strokeStyle = RAMP.mapBg;
      ctx.strokeRect(x * k, y * k, aw * k, ah * k);
      ctx.setLineDash([4 * dpr, 3 * dpr]);
      ctx.strokeStyle = MAP.lensBand;
      ctx.strokeRect(x * k, y * k, aw * k, ah * k);
      ctx.setLineDash([]);
    }
    if (preview.spawn) {
      const [sx, sy] = preview.spawn.map(p => (p + 0.5) * k);
      const r = 5 * dpr;
      ctx.lineCap = "round";
      for (const [lw, col] of [[3.5 * dpr, RAMP.mapBg], [1.5 * dpr, RAMP.white]] as const) {
        ctx.lineWidth = lw; ctx.strokeStyle = col;
        ctx.beginPath();
        ctx.moveTo(sx - r, sy); ctx.lineTo(sx + r, sy);
        ctx.moveTo(sx, sy - r); ctx.lineTo(sx, sy + r);
        ctx.stroke();
      }
    }
  }, [preview, w, h, scale]);
  return (
    <div style={{ position: "relative", width: BOX, height: BOX, margin: "0 auto", display: "flex", alignItems: "center", justifyContent: "center" }}>
      {preview ? (
        <canvas ref={ref} style={{
          width: w, height: h, display: "block", opacity: busy ? 0.6 : 1, transition: "opacity 0.12s",
          boxShadow: `0 0 0 1px ${v("border-modalHairline")}`, borderRadius: 3,
        }} />
      ) : (
        <div style={{ width: BOX, height: BOX, borderRadius: 3, background: v("surface-well"), boxShadow: `inset 0 0 0 1px ${v("border-modalHairline")}` }} />
      )}
      {busy && <div style={{ position: "absolute", top: 8, right: 8, ...spinnerStyle(14) }} />}
    </div>
  );
}

/** One legend entry under the Classic preview. */
export function LegendItem({ swatch, label }: { swatch: "box" | "cross"; label: string }) {
  return (
    <span style={{ display: "inline-flex", alignItems: "center", gap: 5, fontSize: FONT.label, color: TEXT_DIM }}>
      {swatch === "box"
        ? <span style={{ width: 10, height: 8, border: `1.5px dashed ${MAP.lensBand}`, borderRadius: 1 }} />
        : <span style={{ fontWeight: 700, color: RAMP.white, lineHeight: 1 }}>+</span>}
      {label}
    </span>
  );
}
