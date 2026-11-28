import { useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { save } from "@tauri-apps/plugin-dialog";
import { ACCENT, FONT, SURFACE, TEXT_DIM } from "../ribbon/tokens";
import { Callout, NumField, Segmented, TextField } from "../ribbon/primitives";
import Dialog, { DialogButton } from "../ui/Dialog";
import { DialogNav, type DialogNavItem } from "../ui/DialogNav";
import { SectionHeading, SettingBlock } from "../ui/SettingRow";
import ClassicPane from "./ClassicPane";
import FlatPane, { FLAT_DEFAULTS, FlatStack, flatSurface, type FlatSettings } from "./FlatPane";
import NaturalPane, { NATURAL_DEFAULTS, naturalPreviewKey, type NaturalSettings } from "./NaturalPane";
import Tg2Pane, { TG2_DEFAULTS, tg2PreviewKey, type Tg2Settings } from "./Tg2Pane";
import { LegendItem, PreviewCanvas, useLivePreview } from "./Preview";
import { CLASSIC_DEFAULTS, WORLD_HEIGHTS, type ClassicSettings } from "./classicOptions";
import SeedField, { useSeedField } from "./SeedField";
import {
  LARGE_FILE_BYTES, MAX_AREA_SIDE, cleanWorldName, MAX_NATURAL_SIDE, createWorld, fileBytes, formatBytes, previewWorld,
  type Area, type NewWorldSpec, type WorldHeight,
} from "./spec";

/** `worldgen::GEN_CANCELLED`: the error a cancelled create rejects with. */
const CANCELLED = "Cancelled";

type TerrainType = NewWorldSpec["kind"];

const NAV_ITEMS: DialogNavItem[] = [
  { id: "classic", icon: "trees", label: "Classic", description: "Eden's original terrain" },
  { id: "flat", icon: "block", label: "Flat", description: "Stone, dirt and grass" },
  { id: "natural", icon: "relief", label: "Natural", description: "Biomes, rivers, structures", section: "Legacy" },
  { id: "tg2", icon: "world", label: "TG2", description: "Eden 2.0 terrain", section: "Legacy" },
];

interface GenProgress { phase: string; pct: number }

interface Props {
  onClose: () => void;
  onCreated: (path: string) => void;
}

export default function NewWorldModal({ onClose, onCreated }: Props) {
  const [type, setType] = useState<TerrainType>("classic");
  const [name, setName] = useState("My World");
  const [height, setHeight] = useState<WorldHeight>(256);
  const [area, setArea] = useState<Area>({ w: 16, h: 16 });
  const seedField = useSeedField();
  const [classic, setClassic] = useState<ClassicSettings>(CLASSIC_DEFAULTS);
  const [flat, setFlat] = useState<FlatSettings>(FLAT_DEFAULTS);
  const [natural, setNatural] = useState<NaturalSettings>(NATURAL_DEFAULTS);
  const [tg2, setTg2] = useState<Tg2Settings>(TG2_DEFAULTS);

  const [creating, setCreating] = useState(false);
  const [progress, setProgress] = useState<GenProgress | null>(null);
  const [error, setError] = useState<string | null>(null);
  const unlistenRef = useRef<(() => void) | null>(null);
  const mountedRef = useRef(true);
  useEffect(() => {
    // StrictMode mounts twice; the cleanup must not leave the real instance marked unmounted.
    mountedRef.current = true;
    return () => { mountedRef.current = false; unlistenRef.current?.(); };
  }, []);

  const tall = height === 256;
  const seed = seedField.seed;
  const seeded = type !== "flat";
  const maxSide = type === "natural" ? MAX_NATURAL_SIDE : MAX_AREA_SIDE;
  // The area the file gets: TG2 is square at its own size; the others clamp to their cap.
  const saved: Area = type === "tg2" ? { w: tg2.size, h: tg2.size } : { w: Math.min(area.w, maxSide), h: Math.min(area.h, maxSide) };

  const spec: NewWorldSpec = useMemo(() => {
    switch (type) {
      case "classic": return {
        kind: "classic", seed, ...classic, scale4: tall ? classic.scale4 : 4,
      };
      case "flat": return { kind: "flat", ...flat };
      case "natural": return { kind: "natural", seed, ...natural, extreme: tall && natural.extreme };
      case "tg2": {
        const { size: _size, customBiomes, ...rest } = tg2;
        return { kind: "tg2", seed, ...rest, customBiomes: tg2.terrainType === 9 ? [...customBiomes] : null };
      }
    }
  }, [type, seed, classic, flat, natural, tg2, tall]);

  // Only what changes the picture re-renders it (trees, caves etc. aren't drawn).
  const previewKey = JSON.stringify([
    type, height, seed, saved,
    type === "classic" ? [classic.scale4, classic.hilliness] : type === "natural" ? naturalPreviewKey(natural)
      : type === "tg2" ? tg2PreviewKey(tg2) : null,
  ]);
  const live = useLivePreview(!creating && seeded, previewKey, () => previewWorld(spec, height, saved), setError);
  const shown = live.preview && (type === "classic") === !!live.preview.area ? live.preview : null;

  const bytes = fileBytes(saved, height);
  const flatOk = flatSurface(flat) <= height - 1;
  const nameOk = name.trim().length > 0;
  const valid = nameOk && (type !== "flat" || flatOk);

  function changeHeight(h: WorldHeight) {
    setHeight(h);
    if (h === 64) {
      // Clamp the height-bound controls into 64.
      setFlat(f => ({ stoneDepth: Math.min(f.stoneDepth, 40), dirtDepth: Math.min(f.dirtDepth, 20) }));
      setNatural(n => ({ ...n, baseHeight: Math.min(n.baseHeight, 55), extreme: false }));
    }
  }

  async function handleCreate() {
    if (!valid || creating) return;
    const path = await save({
      filters: [{ name: "Eden World", extensions: ["eden"] }],
      defaultPath: `${name.trim().replace(/[^\w\s-]/g, "_")}.eden`,
    });
    if (!path) return;
    setCreating(true);
    setProgress({ phase: "Starting", pct: 0 });
    setError(null);
    unlistenRef.current?.();
    unlistenRef.current = await listen<GenProgress>("world-gen-progress", e => setProgress(e.payload));
    try {
      await createWorld({ spec, path, name: name.trim(), height, area: saved });
      if (mountedRef.current) onCreated(path);
    } catch (e) {
      // A cancel comes back as "Cancelled": back to the form, no banner.
      if (String(e) !== CANCELLED) setError(String(e));
      setCreating(false);
      setProgress(null);
    } finally {
      unlistenRef.current?.();
      unlistenRef.current = null;
    }
  }

  const legacy = type === "natural" || type === "tg2";

  return (
    <Dialog
      size="lg" icon="new" title="New World" meta={seeded ? `Seed ${seed}` : undefined}
      onClose={onClose} busy={creating}
      nav={<DialogNav items={NAV_ITEMS} value={type} onChange={id => { setType(id as TerrainType); setError(null); }} />}
      footer={<>
        <span style={{ marginRight: "auto", fontSize: FONT.label, color: TEXT_DIM }}>
          {saved.w}×{saved.h} chunks · {saved.w * 16}×{saved.h * 16} blocks · {formatBytes(bytes)}
        </span>
        <DialogButton
          onClick={creating ? () => { void invoke("cancel_world_gen"); } : onClose}
          title={creating ? "Stop and discard the partial world" : undefined}
        >
          {creating ? "Stop" : "Cancel"}
        </DialogButton>
        <DialogButton variant="primary" onClick={handleCreate} disabled={!valid || creating}
          title={!nameOk ? "Give the world a name first" : !valid ? "The layers don't fit in this height" : undefined}>
          {creating ? `Creating… ${Math.round(progress?.pct ?? 0)}%` : "Create World…"}
        </DialogButton>
      </>}
    >
      <div style={{ display: "flex", gap: 20, height: "100%", minHeight: 0 }}>
        {/* Options: scrolls on its own; the preview column stays put. */}
        <div style={{ flex: 1, minWidth: 0, height: "100%", overflowY: "auto", paddingRight: 4 }}>
          {legacy && (
            <Callout style={{ marginBottom: 4 }}>
              Legacy VuencEdit terrain. Past the saved area, Eden shows flat land.
            </Callout>
          )}
          <SettingBlock label="World name" description="Letters, digits, spaces and '.">
            <TextField value={name} onChange={s => setName(cleanWorldName(s))} placeholder="My World" ariaLabel="World name" />
          </SettingBlock>
          <SettingBlock label="Height" description="Original is the first game's; New Dawn is 4× taller.">
            <Segmented ariaLabel="Height" value={String(height)}
              options={WORLD_HEIGHTS.map(o => ({ id: String(o.value), label: o.label }))}
              onChange={id => changeHeight(+id as WorldHeight)} />
          </SettingBlock>
          {type !== "tg2" && (
            <SettingBlock label={type === "natural" ? "Size" : "Saved area"}
              description={type === "classic" ? "Chunks written into the file, around the spawn." : undefined}>
              <div style={{ display: "flex", alignItems: "center", gap: 8, fontSize: FONT.label, color: TEXT_DIM }}>
                <NumField min={1} max={maxSide} value={saved.w} onChange={w => setArea(a => ({ ...a, w }))} ariaLabel="Width in chunks" width={56} />
                <span>×</span>
                <NumField min={1} max={maxSide} value={saved.h} onChange={h => setArea(a => ({ ...a, h }))} ariaLabel="Length in chunks" width={56} />
                <span>chunks</span>
              </div>
            </SettingBlock>
          )}

          {type === "classic" && <ClassicPane value={classic} onChange={setClassic} tall={tall} />}
          {type === "flat" && <FlatPane value={flat} onChange={setFlat} height={height} />}
          {type === "natural" && <NaturalPane value={natural} onChange={setNatural} tall={tall} />}
          {type === "tg2" && <Tg2Pane value={tg2} onChange={setTg2} tall={tall} />}

          {bytes >= LARGE_FILE_BYTES && (
            <Callout tone="warn" style={{ marginTop: 12 }}>
              {legacy
                ? `Large world (${formatBytes(bytes)}): it is generated in memory, so it can be slow or fail.`
                : `Large file (${formatBytes(bytes)}).`}
            </Callout>
          )}
          {error && <Callout tone="danger" style={{ marginTop: 12 }}>{error}</Callout>}
          {creating && progress && (
            <div style={{ marginTop: 12 }}>
              <div style={{ display: "flex", justifyContent: "space-between", marginBottom: 5, fontSize: FONT.label, color: TEXT_DIM }}>
                <span style={{ fontWeight: 600 }}>{progress.phase}…</span>
                <span>{Math.round(progress.pct)}%</span>
              </div>
              <div style={{ height: 8, borderRadius: 4, background: SURFACE.well, overflow: "hidden" }}>
                <div style={{
                  width: `${Math.max(2, Math.min(100, progress.pct))}%`, height: "100%",
                  background: ACCENT.primary, transition: "width 0.15s linear",
                }} />
              </div>
            </div>
          )}
        </div>

        {/* Seed + preview (Flat: the layer stack). */}
        <div style={{ width: 280, flexShrink: 0, height: "100%", overflowY: "auto", display: "flex", flexDirection: "column", gap: 8 }}>
          {seeded && (<>
            <SectionHeading first>Seed</SectionHeading>
            <SeedField field={seedField} />
          </>)}
          <SectionHeading>{seeded ? "Preview" : "Layers"}</SectionHeading>
          {seeded ? <PreviewCanvas preview={shown} busy={live.busy} /> : <FlatStack value={flat} height={height} />}
          {type === "classic" && (<>
            <div style={{ display: "flex", gap: 14, justifyContent: "center" }}>
              <LegendItem swatch="box" label="Saved area" />
              <LegendItem swatch="cross" label="Spawn" />
            </div>
            <div style={{ fontSize: FONT.label, color: TEXT_DIM, lineHeight: 1.4, textAlign: "center" }}>
              Eden CE continues this terrain past the saved area; the Eden app shows flat land.
            </div>
          </>)}
        </div>
      </div>
    </Dialog>
  );
}
