import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { save } from "@tauri-apps/plugin-dialog";
import { listen } from "@tauri-apps/api/event";
import type { WorldMeta } from "./types";
import { MODAL_TEXT } from "./designTokens";
import { ACCENTS, DANGER_HEX, RAMP, armedRecipe, mix } from "./theme/theme";
import { NumField, Segmented } from "./ribbon/primitives";
import { FONT, btnActive, btnBase } from "./ribbon/tokens";
import {
  GROW_DEFAULT, GROW_MAX, GROW_MIN, SHAPE_LABELS, SHAPE_ORDER, clampGrow, defaultShape, fmtCount, toShape,
  type ShapeCounts, type ShapeKind,
} from "./expandShape";
import Dialog, { DialogButton } from "./ui/Dialog";
import ClassicTerrainNote, { PickedSeed, type ClassicFill } from "./ClassicTerrainNote";
import { useSeedField } from "./newWorld/SeedField";
import SizeLine from "./SizeLine";
import { defaultFormat, outputName, saveFilter, saveFirstGate, showsFormatSelect, SAVE_FIRST_MESSAGE, type OutputFormat } from "./outputFormat";
import { confirmDialog } from "./ui/confirm";

// Same AA-safe tints as MaterializeModal: plain accent/danger hex fails contrast on the modal surface.
const RED_LIGHT = mix(RAMP.white, DANGER_HEX, 0.5);
const GREEN_TEXT = armedRecipe(ACCENTS.clipboard).text;

interface Props {
  world: WorldMeta;
  onClose: () => void;
  /** Tells the map's generated-land ghost which Classic seed this dialog has picked (null: the world's own). */
  onGhostPick?: (seed: number | null) => void;
  /** The unsaved-changes signal and App's ⌘S route (true = saved), for the `.emod` save-first gate. */
  isDirty: () => boolean;
  saveWorld: () => Promise<boolean>;
}

interface ExpandResult { chunks_added: number; total_chunks: number }

/** `expand_fill`: what the new chunks are filled with (Stage 39.2). The backend decides, so the
 *  dialog and the write agree. `unseeded` (no generator): the Eden.eden template (`template`:
 *  loaded) or Classic from a picked seed (39.4). */
type ExpandFill =
  | ClassicFill
  | { kind: "unseeded"; template: boolean }
  | { kind: "refused"; reason: string };

/**
 * Expand World: the open world plus the missing chunks of the chosen shape (preview / grow by N /
 * holes / 180×180 square, Stage 41.9), written to a new file. A Classic world generates them from its seed;
 * seed-0 / bundled-map worlds copy them from the loaded Eden.eden, or generate Classic land from a
 * seed picked here.
 */
export default function ExpandModal({ world, onClose, onGhostPick, isDirty, saveWorld }: Props) {
  const [fill, setFill] = useState<ExpandFill | null>(null);
  const [terrain, setTerrain] = useState<"template" | "classic">("template");
  const seedField = useSeedField();
  useEffect(() => {
    let live = true;
    invoke<ExpandFill>("expand_fill")
      .then(f => {
        if (!live) return;
        setFill(f);
        // Without a loaded template the only fill there is is a picked seed.
        if (f.kind === "unseeded" && !f.template) setTerrain("classic");
      })
      .catch(e => { if (live) setFill({ kind: "refused", reason: String(e) }); });
    return () => { live = false; };
  }, []);
  const unseeded = fill?.kind === "unseeded";
  const picked = unseeded && terrain === "classic";
  const ghostSeed = picked ? seedField.seed : null;
  useEffect(() => {
    onGhostPick?.(ghostSeed);
    return () => onGhostPick?.(null);
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [ghostSeed]);
  const [chosen, setChosen] = useState<ShapeKind | null>(null);
  const [n, setN] = useState(GROW_DEFAULT);
  const [counts, setCounts] = useState<ShapeCounts | null>(null);
  // Until the user picks a row the shape follows the fill (and, on an unseeded world, a picked seed).
  const kind = chosen ?? defaultShape(fill?.kind ?? null, picked);
  const shape = toShape(kind, n);
  useEffect(() => {
    let live = true;
    const t = window.setTimeout(() => {
      invoke<ShapeCounts>("expand_shape_counts", { n: clampGrow(n), seed: ghostSeed })
        .then(c => { if (live) setCounts(c); })
        .catch(() => { if (live) setCounts(null); });
    }, 150);
    return () => { live = false; window.clearTimeout(t); };
  }, [n, ghostSeed]);
  const noTemplate = fill?.kind === "unseeded" && terrain === "template" && !fill.template;
  const refused = fill?.kind === "refused";

  const [format, setFormat] = useState<OutputFormat>(defaultFormat(world.container));
  const [running, setRunning] = useState(false);
  const [progress, setProgress] = useState(0);
  const [phase, setPhase] = useState<string | null>(null);
  const [result, setResult] = useState<ExpandResult | null>(null);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  useEffect(() => {
    const unlisten = listen<{ pct: number; phase: string }>("expand_progress", (e) => {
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
    const defaultName = outputName(world.name, "expanded", format);
    const outPath = await save({ filters: [saveFilter(format)], defaultPath: defaultName });
    if (!outPath) return;
    setRunning(true);
    setProgress(0);
    setPhase(null);
    setErrorMsg(null);
    try {
      setResult(await invoke<ExpandResult>("expand_world", {
        outputPath: outPath, shape, seed: picked ? seedField.seed : null,
      }));
    } catch (e) {
      if (String(e) !== "Cancelled") setErrorMsg(String(e));
    } finally {
      setRunning(false);
      setProgress(100);
    }
  }

  function cancel() {
    invoke("cancel_expand").catch(() => {});
  }

  const footer = running ? (
    <DialogButton onClick={cancel}>Cancel</DialogButton>
  ) : result !== null ? (
    <DialogButton onClick={onClose}>Close</DialogButton>
  ) : (
    <>
      <DialogButton onClick={onClose}>Cancel</DialogButton>
      <DialogButton variant="primary" onClick={run} disabled={!fill || refused || noTemplate}>
        Choose Output File &amp; Expand
      </DialogButton>
    </>
  );

  return (
    <Dialog size="sm" icon="expandWorld" title="Expand World" onClose={onClose} busy={running} footer={footer}>
      {!running && result === null && (
        <>
          {fill?.kind === "classic" && <ClassicTerrainNote fill={fill} />}
          {unseeded && (
            <div style={{ marginBottom: 12 }}>
              <Segmented label="Terrain" ariaLabel="Terrain" value={terrain} onChange={setTerrain}
                options={[{ id: "template", label: "Eden.eden" }, { id: "classic", label: "Classic" }]} />
            </div>
          )}
          {picked && <PickedSeed field={seedField} />}
          {noTemplate && (
            <div style={{ fontSize: FONT.body, color: RED_LIGHT, marginBottom: 16, lineHeight: 1.5 }}>
              Load the Eden.eden template first (View ▸ Template).
            </div>
          )}
          {refused && (
            <div style={{ fontSize: FONT.body, color: RED_LIGHT, marginBottom: 16, lineHeight: 1.5 }}>
              {fill.reason}
            </div>
          )}

          <div role="radiogroup" aria-label="Expand shape" style={{ display: "flex", flexDirection: "column", gap: 4 }}>
            {SHAPE_ORDER.map((k, idx) => (
              <div key={k} style={{ display: "flex", alignItems: "center", gap: 8 }}>
                <button
                  type="button" role="radio" aria-checked={kind === k} className="rbn-btn"
                  tabIndex={kind === k ? 0 : -1}
                  onKeyDown={e => {
                    const d = e.key === "ArrowDown" || e.key === "ArrowRight" ? 1 : e.key === "ArrowUp" || e.key === "ArrowLeft" ? -1 : 0;
                    if (!d) return;
                    e.preventDefault(); e.stopPropagation();
                    const to = (idx + d + SHAPE_ORDER.length) % SHAPE_ORDER.length;
                    setChosen(SHAPE_ORDER[to]);
                    (e.currentTarget.closest('[role="radiogroup"]')?.querySelectorAll<HTMLElement>('[role="radio"]')[to])?.focus();
                  }}
                  onClick={() => setChosen(k)}
                  style={btnBase({
                    height: 24, flex: 1, padding: "0 8px", display: "flex", alignItems: "center",
                    justifyContent: "space-between", ...(kind === k ? btnActive() : null),
                  })}
                >
                  <span>{SHAPE_LABELS[k]}</span>
                  <span>{counts ? fmtCount(counts[k]) : ""}</span>
                </button>
                {k === "grow" && (
                  <NumField min={GROW_MIN} max={GROW_MAX} value={n} onChange={v => setN(clampGrow(v))}
                    ariaLabel="Grow by, in chunks" title="Chunks, 1 to 32" width={52} />
                )}
              </div>
            ))}
          </div>
          {showsFormatSelect(world.container) && (
            <div style={{ marginTop: 8 }}>
              <Segmented label="Format" ariaLabel="Format" value={format} onChange={setFormat}
                options={[{ id: "emod" as const, label: ".emod" }, { id: "eden" as const, label: ".eden" }]} />
            </div>
          )}
          <div style={{ marginTop: 8 }}><SizeLine expandShape={shape} format={format} seed={ghostSeed} /></div>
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
        <div style={{ fontSize: FONT.tab, color: GREEN_TEXT }}>
          Done. {result.chunks_added.toLocaleString()} chunks added ({result.total_chunks.toLocaleString()} total).
        </div>
      )}
    </Dialog>
  );
}
