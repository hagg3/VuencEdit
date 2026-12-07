import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { save } from "@tauri-apps/plugin-dialog";
import { listen } from "@tauri-apps/api/event";
import type { WorldMeta } from "./types";
import type { MaterializeSelectionBounds } from "./MapCanvas";
import { MAX_MATERIALIZE_CHUNKS } from "./MapCanvas";
import { MODAL_TEXT } from "./designTokens";
import { ACCENTS, DANGER_HEX, RAMP, armedRecipe, mix } from "./theme/theme";
import { Segmented, SliderRow } from "./ribbon/primitives";
import Dialog, { DialogButton } from "./ui/Dialog";
import ClassicTerrainNote, { PickedSeed, type ClassicFill } from "./ClassicTerrainNote";
import { useSeedField } from "./newWorld/SeedField";
import { FONT } from "./ribbon/tokens";
import SizeLine from "./SizeLine";
import { defaultFormat, outputName, saveFilter, saveFirstGate, showsFormatSelect, SAVE_FIRST_MESSAGE, type OutputFormat } from "./outputFormat";
import { confirmDialog } from "./ui/confirm";

// Lightened tints for text sitting directly on the warm modal surface (mechanical hex-literal
// migration, Stage 14.15) — plain accent/danger hex fails AA there; these clear it with margin.
const RED_LIGHT = mix(RAMP.white, DANGER_HEX, 0.5);
const GREEN_TEXT = armedRecipe(ACCENTS.clipboard).text;

interface Props {
  world: WorldMeta;
  bounds: MaterializeSelectionBounds;
  onClose: () => void;
  /** Tells the map's generated-land ghost which Classic seed this dialog has picked (null: the world's own). */
  onGhostPick?: (seed: number | null) => void;
  /** The unsaved-changes signal and App's ⌘S route (true = saved), for the `.emod` save-first gate. */
  isDirty: () => boolean;
  saveWorld: () => Promise<boolean>;
  /** Called once the write succeeds and the modal is ready for App to swap the session onto the
   *  new file (the locked-in "auto-reload after write" decision). */
  onMaterialized: (path: string) => void | Promise<void>;
}

interface MaterializeResult { chunksAdded: number; totalChunks: number }

/** `materialize_fill`: what the new chunks are filled with (Stage 39.1). The backend decides, so
 *  the dialog and the write agree. */
type MaterializeFill =
  | ClassicFill
  | { kind: "flat" }
  | { kind: "template"; loaded: boolean }
  | { kind: "refused"; reason: string };

/**
 * Confirm-first, non-undoable materialize flow. Owns the fill readout (a Classic world gets its own
 * terrain; a world with no generator chooses flat layers, with the depth inputs, or Classic from a
 * picked seed) and a stronger warning than Expand World's (this replaces the open session).
 */
export default function MaterializeModal({ world, bounds, onClose, onGhostPick, isDirty, saveWorld, onMaterialized }: Props) {
  const { cx1, cy1, cx2, cy2 } = bounds;
  const nChunks = (cx2 - cx1 + 1) * (cy2 - cy1 + 1);
  // `bounds` is in absolute chunk coords (see MaterializeSelectionBounds), so the current bbox it's
  // compared against is [abs_min, abs_min + size), not [0, size).
  const beyond = cx1 < world.abs_min_x || cy1 < world.abs_min_y
    || cx2 >= world.abs_min_x + world.width_chunks
    || cy2 >= world.abs_min_y + world.height_chunks;
  const tooLarge = nChunks > MAX_MATERIALIZE_CHUNKS;

  // The reloaded world's bbox is the union of the old one and this selection — a *span*, not a
  // count, so a thin selection reaching far away costs almost no write time but can multiply the
  // map's nominal dimensions (which every 2D view, tile fetch and elevation scan is sized by).
  // MAX_MATERIALIZE_CHUNKS caps the area written and says nothing about this, so show it up front.
  const newWChunks = Math.max(world.abs_min_x + world.width_chunks, cx2 + 1) - Math.min(world.abs_min_x, cx1);
  const newHChunks = Math.max(world.abs_min_y + world.height_chunks, cy2 + 1) - Math.min(world.abs_min_y, cy1);
  const growsBbox = newWChunks > world.width_chunks || newHChunks > world.height_chunks;
  // 4× the old area is well past "grew a bit at the edge" and into "this is now mostly empty space".
  const bboxBlowup = newWChunks * newHChunks > 4 * world.width_chunks * world.height_chunks;

  // Matched to the flat terrain the game itself generates, so materialized chunks sit flush with
  // the pre-existing ones instead of 12 blocks below them. Measured off a real world's chunk data:
  // bedrock z0, stone z1–15, dirt z16–31, grass z32 — i.e. stone 15, dirt 16, surface z32.
  // (New World ▸ Flat still defaults to 15/4 = surface z20; that's a standalone world, not one
  // being extended, so it isn't required to match — see the handoff doc's follow-ups.)
  const [stoneDepth, setStoneDepth] = useState(15);
  const [dirtDepth, setDirtDepth] = useState(16);
  const surfaceZ = 1 + stoneDepth + dirtDepth;

  const [fill, setFill] = useState<MaterializeFill | null>(null);
  useEffect(() => {
    let live = true;
    invoke<MaterializeFill>("materialize_fill")
      .then(f => { if (live) setFill(f); })
      .catch(e => { if (live) setFill({ kind: "refused", reason: String(e) }); });
    return () => { live = false; };
  }, []);
  // A world with no generator: flat layers, or Classic land from a picked seed (39.4); a bundled-map
  // world (40.0) defaults to the `Eden.eden` template the game fills it from.
  const [terrain, setTerrain] = useState<"template" | "flat" | "classic" | null>(null);
  const seedField = useSeedField();
  const bundled = fill?.kind === "template";
  const unseeded = fill?.kind === "flat" || bundled;
  const choice = terrain ?? (bundled ? "template" : "flat");
  const flat = unseeded && choice === "flat";
  const picked = unseeded && choice === "classic";
  const ghostSeed = picked ? seedField.seed : null;
  useEffect(() => {
    onGhostPick?.(ghostSeed);
    return () => onGhostPick?.(null);
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [ghostSeed]);
  const fromTemplate = bundled && choice === "template";
  const needsTemplate = fromTemplate && !fill.loaded;
  const refused = fill?.kind === "refused";
  // The depths only shape the flat fill; a Classic world ignores them.
  const depthTooLarge = flat && surfaceZ > world.max_z;

  const [format, setFormat] = useState<OutputFormat>(defaultFormat(world.container));
  const [running, setRunning] = useState(false);
  const [progress, setProgress] = useState(0);
  const [phase, setPhase] = useState<string | null>(null);
  const [result, setResult] = useState<MaterializeResult | null>(null);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  useEffect(() => {
    const unlisten = listen<{ pct: number; phase: string }>("materialize_progress", (e) => {
      setProgress(e.payload.pct);
      setPhase(e.payload.phase);
    });
    return () => { unlisten.then(f => f()); };
  }, []);

  async function run() {
    const go = await saveFirstGate({
      container: world.container, format, isDirty,
      ask: () => confirmDialog(SAVE_FIRST_MESSAGE, { title: "Unsaved changes", icon: "save", okLabel: "Save", cancelLabel: "Cancel" }),
      save: saveWorld,
    });
    if (!go) return;
    const defaultName = outputName(world.name, "materialized", format);
    const outPath = await save({ filters: [saveFilter(format)], defaultPath: defaultName });
    if (!outPath) return;
    setRunning(true);
    setProgress(0);
    setPhase(null);
    setErrorMsg(null);
    const coords: [number, number][] = [];
    for (let cy = cy1; cy <= cy2; cy++) {
      for (let cx = cx1; cx <= cx2; cx++) coords.push([cx, cy]);
    }
    try {
      const res = await invoke<{ chunks_added: number; total_chunks: number }>("materialize_chunks", {
        outputPath: outPath, coords, stoneDepth, dirtDepth, seed: picked ? seedField.seed : null,
        flatLayers: bundled && flat,
      });
      setResult({ chunksAdded: res.chunks_added, totalChunks: res.total_chunks });
      setPhase("Opening new world");
      setProgress(100);
      await onMaterialized(outPath);
    } catch (e) {
      if (String(e) !== "Cancelled") setErrorMsg(String(e));
    } finally {
      setRunning(false);
      setProgress(100);
    }
  }

  function cancel() {
    invoke("cancel_materialize").catch(() => {});
  }

  const footer = running ? (
    <DialogButton onClick={cancel}>Cancel</DialogButton>
  ) : (
    <>
      <DialogButton onClick={onClose}>Cancel</DialogButton>
      <DialogButton variant="primary" onClick={run} disabled={!fill || refused || tooLarge || depthTooLarge || needsTemplate}>
        Choose Output File &amp; Materialize
      </DialogButton>
    </>
  );

  return (
    <Dialog size="sm" icon="materialize" title="Materialize Selection" onClose={onClose} busy={running} footer={footer}>
      {!running && result === null && (
        <>
          <div style={{ fontSize: FONT.body, color: MODAL_TEXT.secondary, marginBottom: 14, lineHeight: 1.5 }}>
            Writes {nChunks.toLocaleString()} empty chunk{nChunks === 1 ? "" : "s"}{flat ? " as flat terrain" : fromTemplate ? " from the bundled map" : ""} to a
            <strong style={{ color: MODAL_TEXT.primary }}> new file</strong>{beyond ? ", growing the map" : ""}. This can't be undone.
          </div>
          <div style={{
            fontSize: FONT.body, color: RED_LIGHT, background: "rgba(220,38,38,0.12)",
            border: "1px solid rgba(220,38,38,0.35)", borderRadius: 6, padding: "8px 10px", marginBottom: 16, lineHeight: 1.5,
          }}>
            This <strong>replaces the open world</strong> with the new file, so save your work first.
            Large selections take a while.
          </div>

          {showsFormatSelect(world.container) && (
            <div style={{ marginBottom: 12 }}>
              <Segmented label="Format" ariaLabel="Format" value={format} onChange={setFormat}
                options={[{ id: "emod" as const, label: ".emod" }, { id: "eden" as const, label: ".eden" }]} />
            </div>
          )}
          <SizeLine newChunks={nChunks} format={format} rect={tooLarge ? undefined : [cx1, cy1, cx2, cy2]} seed={ghostSeed} />
          {fill?.kind === "classic" && <ClassicTerrainNote fill={fill} />}
          {unseeded && (
            <div style={{ marginBottom: 12 }}>
              <Segmented label="Terrain" ariaLabel="Terrain" value={choice} onChange={setTerrain}
                options={[
                  ...(bundled ? [{ id: "template" as const, label: "Bundled map" }] : []),
                  { id: "flat" as const, label: "Flat" }, { id: "classic" as const, label: "Classic" },
                ]} />
            </div>
          )}
          {needsTemplate && (
            <div style={{ fontSize: FONT.body, color: RED_LIGHT, marginBottom: 12, lineHeight: 1.5 }}>
              Load the Eden.eden template first (View ▸ Template).
            </div>
          )}
          {picked && <PickedSeed field={seedField} />}
          {refused && (
            <div style={{ fontSize: FONT.body, color: RED_LIGHT, marginBottom: 16, lineHeight: 1.5 }}>
              {fill.reason}
            </div>
          )}

          {flat && <div style={{ display: "flex", flexDirection: "column", gap: 10, marginBottom: 16 }}>
            <SliderRow label="Stone depth" min={0} max={Math.max(1, world.max_z - 6)} value={stoneDepth}
              onChange={setStoneDepth} width={260} labelWidth={80} />
            <SliderRow label="Dirt depth" min={0} max={Math.max(1, world.max_z - 6)} value={dirtDepth}
              onChange={setDirtDepth} width={260} labelWidth={80} />
            {/* The layers are only meaningful relative to the terrain being extended, and the
                mismatch is invisible from the top-down map — it only shows up in the 3D view or
                a slab once the world has already been rewritten. Surfacing the resulting z here
                makes it checkable against a neighbouring column beforehand. */}
            {!depthTooLarge && (
              <div style={{ fontSize: FONT.label, color: MODAL_TEXT.label, lineHeight: 1.5 }}>
                Bedrock z0
                {stoneDepth > 0 && ` · stone z1–${stoneDepth}`}
                {dirtDepth > 0 && ` · dirt z${1 + stoneDepth}–${surfaceZ - 1}`}
                {" · grass surface at "}
                <span style={{ color: MODAL_TEXT.secondary }}>z{surfaceZ}</span>
                {stoneDepth === 15 && dirtDepth === 16 && " (matches the game's flat terrain)"}
              </div>
            )}
          </div>}

          {tooLarge && (
            <div style={{ fontSize: FONT.body, color: RED_LIGHT, marginBottom: 12 }}>
              Selection too large: {nChunks.toLocaleString()} chunks (limit {MAX_MATERIALIZE_CHUNKS.toLocaleString()}).
            </div>
          )}
          {depthTooLarge && (
            <div style={{ fontSize: FONT.body, color: RED_LIGHT, marginBottom: 12 }}>
              Layer depths too large: surface would be at z={surfaceZ} but this world's max z is {world.max_z}.
            </div>
          )}
          {growsBbox && !tooLarge && (
            <div style={{
              fontSize: FONT.body, marginBottom: 12, lineHeight: 1.5,
              color: bboxBlowup ? RED_LIGHT : MODAL_TEXT.secondary,
              ...(bboxBlowup ? {
                background: "rgba(220,38,38,0.12)", border: "1px solid rgba(220,38,38,0.35)",
                borderRadius: 6, padding: "8px 10px",
              } : {}),
            }}>
              Map grows from {world.width_chunks}×{world.height_chunks} to {newWChunks}×{newHChunks} chunks
              ({(newWChunks * 16).toLocaleString()}×{(newHChunks * 16).toLocaleString()} blocks).
              {bboxBlowup && " That's mostly empty space, so the map will zoom far out and load slowly." +
                " Try a selection closer to the map."}
            </div>
          )}
        </>
      )}

      {running && (
        <>
          <div style={{ fontSize: FONT.body, color: MODAL_TEXT.secondary, marginBottom: 12 }}>
            {phase !== null && `${phase}… ${phase === "Opening new world" ? "" : `${progress}%`}`}
          </div>
          <div style={{ background: RAMP.mbtn1, borderRadius: 4, height: 8, overflow: "hidden" }}>
            <div style={{ height: "100%", background: ACCENTS.warm, borderRadius: 4, width: `${progress}%`, transition: "width 0.2s" }} />
          </div>
        </>
      )}

      {errorMsg && !running && (
        <div style={{ fontSize: FONT.body, color: RED_LIGHT, marginTop: 8 }}>{errorMsg}</div>
      )}

      {result !== null && !running && (
        <div style={{ fontSize: FONT.tab, color: GREEN_TEXT, marginTop: 12 }}>
          Done: {result.chunksAdded.toLocaleString()} chunks added ({result.totalChunks.toLocaleString()} total).
          Reloading…
        </div>
      )}
    </Dialog>
  );
}
