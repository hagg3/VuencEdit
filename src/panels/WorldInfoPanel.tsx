/**
 * The full header readout, extracted from `WorldInfoModal` so the application menu's Properties
 * pane and the modal show the same data from the same fetch.
 */
import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { PAINT_COLORS } from "../blockDefs";
import { classifyWorldFormat, type GeneratorInfo } from "../types";
import { CLASSIC_SCALES, CLASSIC_HILLS, CLASSIC_CAVES, CLASSIC_TREES, CLASSIC_SIZES, optionLabel } from "../newWorld/classicOptions";
import { MODAL_TEXT } from "../designTokens";
import { ACCENTS, DANGER_HEX, RAMP, mix } from "../theme/theme";
import { FONT } from "../ribbon/tokens";

/** Lightened danger tint for text on the warm modal surface (mechanical hex-literal migration,
 *  Stage 14.15) — plain `DANGER_HEX` fails AA there. */
const RED_LIGHT = mix(RAMP.white, DANGER_HEX, 0.5);

export interface WorldInfo {
  name: string;
  level_seed: number;
  pos_local_x: number; pos_local_y: number; pos_height: number;
  home_local_x: number; home_local_y: number; home_height: number;
  heading: number;
  version: number;
  sky_colors: number[];
  golden_cubes: number;
  width_chunks: number; height_chunks: number;
  max_z: number; chunk_count: number;
  abs_min_x: number; abs_min_y: number;
  spawn_px: number | null; spawn_py: number | null;
  /** `"emod"` while the session was opened from an `.emod` (Stage 26.4). */
  container: "eden" | "emod";
  /** 38.5: what fills the unsaved land. */
  generator: GeneratorInfo;
  /** 38.5: signs stored in the world. */
  sign_count: number;
}

const SOURCE_LABEL = {
  record: "Stored in the .emod",
  mirror: "Stored in the .eden header",
  legacy: "Inferred (1.x world)",
} as const;

/** Terrain type + seed meaning for the Properties pane (read-only; plan §8). */
export function generatorRows(g: GeneratorInfo, seed: number): { type: string; seed: string; classic?: [string, string][]; title?: string } {
  switch (g.kind) {
    case "none":
      return seed === 333333
        ? { type: "Bundled map", seed: "333333 (the game's bundled map)" }
        : { type: "Flat", seed: seed === 0 ? "none" : String(seed) };
    case "void":
      return { type: "Unknown generator", seed: String(seed),
        title: `Made by a newer Eden CE (generator ${g.generator ?? "?"}, revision ${g.revision ?? "?"}); unsaved land stays empty.` };
    case "classic": {
      const legacy = g.source === "legacy";
      return {
        type: legacy ? "Classic (1.x)" : "Classic",
        seed: `${g.seed} · ${SOURCE_LABEL[g.source]}`,
        classic: [
          ["Scale", optionLabel(CLASSIC_SCALES, g.scale4)],
          ["Hills", optionLabel(CLASSIC_HILLS, g.hilliness)],
          ["Caves", legacy ? (g.flags & 1 ? "Detected" : "Not detected") : optionLabel(CLASSIC_CAVES, g.caves)],
          ["Trees", optionLabel(CLASSIC_TREES, g.trees)],
          ["Flowers", g.flowers ? "On" : "Off"],
          ["Clouds", g.clouds ? "On" : "Off"],
          ["Size", optionLabel(CLASSIC_SIZES, g.size)],
        ],
      };
    }
  }
}

function paintColor(idx: number): string {
  if (idx === 0 || idx === 14) return ACCENTS.selection; // default sky blue
  if (idx < 1 || idx > 54) return RAMP.mbtn1;
  const [r, g, b] = PAINT_COLORS[idx - 1];
  return `rgb(${r},${g},${b})`;
}

function fmt1(n: number) { return n.toFixed(1); }

/** Display text for the Properties pane's Format row — `classifyWorldFormat` (types.ts) owns the
 *  actual max_z/version logic; this just picks wording. */
export function formatLabel(info: WorldInfo): { label: string; title: string } {
  const f = heightFormatLabel(info);
  return info.container === "emod"
    ? { label: `${f.label} · .emod`, title: `${f.title}. Opened from an Eden CE .emod file: Save writes back to it, Save As makes a .eden copy for the game.` }
    : f;
}

function heightFormatLabel(info: WorldInfo): { label: string; title: string } {
  switch (classifyWorldFormat(info)) {
    case "legacy64z":
      return { label: "Legacy 64z", title: "Legacy (64z) format: worlds up to 64 blocks tall" };
    case "newDawn256z":
      return { label: "New Dawn 256z", title: "New Dawn (256z) format: worlds up to 256 blocks tall" };
    case "newFormat256z":
      return {
        label: "NewFormat256z",
        title: `256z format from a 2026 game update. Adds blocks 112–127.`,
      };
  }
}

const rowStyle: React.CSSProperties = {
  display: "flex", justifyContent: "space-between", alignItems: "baseline",
  padding: "2px 0", gap: 12,
};

function Row({ k, v }: { k: string; v: React.ReactNode }) {
  return (
    <div style={rowStyle}>
      <span style={{ color: MODAL_TEXT.secondary, flexShrink: 0 }}>{k}</span>
      <span style={{ color: MODAL_TEXT.primary, textAlign: "right", wordBreak: "break-all" }}>{v}</span>
    </div>
  );
}

const section: React.CSSProperties = { marginBottom: 14 };
const sectionLabel: React.CSSProperties = {
  fontSize: FONT.micro, fontWeight: 700, letterSpacing: "0.08em",
  color: MODAL_TEXT.label, textTransform: "uppercase", marginBottom: 6,
  borderBottom: `1px solid ${RAMP.mbtn1}`, paddingBottom: 3,
};

/** `get_world_info`, re-fetched whenever `refreshKey` changes. `debounceMs` makes it trailing-edge
 *  (the sidebar's World tab keys it on `editEpoch`, which bumps once per stamp during a 3D build
 *  sweep — the HistoryTab idiom). Every header write (rename, Set Point Home/Start) bumps
 *  `editEpoch` in App, so keying on it is what keeps Home/Start/name/chunks-saved current. The last
 *  good `info` is kept while a re-fetch is in flight so the readout doesn't flash "Loading…". */
export function useWorldInfo(refreshKey: unknown, debounceMs = 0): { info: WorldInfo | null; err: string | null } {
  const [info, setInfo] = useState<WorldInfo | null>(null);
  const [err, setErr] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    const fetchInfo = () => invoke<WorldInfo>("get_world_info")
      .then(i => { if (!cancelled) { setInfo(i); setErr(null); } })
      .catch(e => { if (!cancelled) setErr(String(e)); });
    if (debounceMs <= 0) { fetchInfo(); return () => { cancelled = true; }; }
    const t = setTimeout(fetchInfo, debounceMs);
    return () => { cancelled = true; clearTimeout(t); };
  }, [refreshKey, debounceMs]);

  return { info, err };
}

/** `refreshKey` re-fetches — the menu bumps it after a rename so the pane doesn't go stale. */
export default function WorldInfoPanel({ refreshKey = 0 }: { refreshKey?: number }) {
  const { info, err } = useWorldInfo(refreshKey);

  return (
    <div style={{ color: MODAL_TEXT.primary, fontFamily: "monospace", fontSize: FONT.body }}>
      {err && <div style={{ color: RED_LIGHT, marginBottom: 12 }}>{err}</div>}
      {!info && !err && <div style={{ color: MODAL_TEXT.label }}>Loading…</div>}

      {info && <>
        <div style={section}>
          <div style={sectionLabel}>Identity</div>
          <Row k="Name" v={info.name || "—"} />
          <Row k="Format" v={
            <span title={formatLabel(info).title}>{formatLabel(info).label}</span>
          } />
          <Row k="Version" v={info.version} />
          <Row k="Signs" v={info.sign_count} />
        </div>

        {(() => {
          const t = generatorRows(info.generator, info.level_seed);
          return (
            <div style={section}>
              <div style={sectionLabel}>Terrain</div>
              <Row k="Type" v={<span title={t.title}>{t.type}</span>} />
              <Row k="Seed" v={t.seed} />
              {t.classic?.map(([k, v]) => <Row key={k} k={k} v={v} />)}
            </div>
          );
        })()}

        <div style={section}>
          <div style={sectionLabel}>Dimensions</div>
          <Row k="Size (chunks)" v={`${info.width_chunks} × ${info.height_chunks}`} />
          <Row k="Size (blocks)" v={`${info.width_chunks * 16} × ${info.height_chunks * 16}`} />
          <Row k="Height" v={`${info.max_z + 1} layers (Z 0–${info.max_z})`} />
          <Row k="Chunks saved" v={`${info.chunk_count} of ${info.width_chunks * info.height_chunks}`} />
          <Row k="Chunk origin" v={`(${info.abs_min_x}, ${info.abs_min_y})`} />
        </div>

        <div style={section}>
          <div style={sectionLabel}>Positions</div>
          {info.spawn_px != null
            ? <Row k="Home / spawn (XY)" v={`(${fmt1(info.spawn_px)}, ${fmt1(info.spawn_py!)})`} />
            : <Row k="Home / spawn" v={<span style={{ color: MODAL_TEXT.label }}>not set</span>} />}
          <Row k="Home height (Z)" v={fmt1(info.home_height)} />
          <Row k="Start / last pos (XY)" v={`(${fmt1(info.pos_local_x)}, ${fmt1(info.pos_local_y)})`} />
          <Row k="Start height (Z)" v={fmt1(info.pos_height)} />
          <Row k="Heading (@28)" v={<span title="Unknown, possibly player yaw">{fmt1(info.heading)}°?</span>} />
        </div>

        <div style={section}>
          <div style={sectionLabel}>Progress</div>
          <Row k="Golden cubes" v={info.golden_cubes === 0
            ? <span style={{ color: MODAL_TEXT.label }}>0</span>
            : <span style={{ color: ACCENTS.warm }}>⬡ {info.golden_cubes}</span>} />
        </div>

        <div style={section}>
          <div style={sectionLabel}>Sky colours (16 altitude bands)</div>
          <div style={{ display: "flex", gap: 3, flexWrap: "wrap", marginTop: 4 }}>
            {info.sky_colors.map((idx, i) => {
              const color = paintColor(idx);
              const isDefault = idx === 14 || idx === 0;
              return (
                <div key={i} title={`Band ${i}: paint ${idx}${isDefault ? " (default)" : ""}`}
                  style={{
                    width: 20, height: 20, borderRadius: 3, background: color,
                    border: isDefault ? `1px solid ${RAMP.mbtn0}` : "1px solid rgba(255,255,255,0.2)",
                    position: "relative",
                  }}>
                  <span style={{ position: "absolute", bottom: 0, right: 1, fontSize: FONT.nano, color: "rgba(0,0,0,0.5)", lineHeight: 1 }}>{i}</span>
                </div>
              );
            })}
          </div>
        </div>
      </>}
    </div>
  );
}
