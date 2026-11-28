import { Badge, Check, Select, SliderRow } from "../ribbon/primitives";
import { FONT, TEXT_DIM } from "../ribbon/tokens";
import { DialogButton } from "../ui/Dialog";
import { SectionHeading, SettingBlock } from "../ui/SettingRow";
import { MAX_TG2_SIDE, type Tg2Spec } from "./spec";
import { Levels } from "./NaturalPane";

/** Legacy TG2's settings: the old dialog's rows, unchanged (38.3b). `size` is the square side in chunks. */
export type Tg2Settings = Omit<Tg2Spec, "kind" | "seed" | "customBiomes"> & {
  size: number; customBiomes: [number, number, number, number];
};

export const TG2_DEFAULTS: Tg2Settings = {
  terrainType: 7, size: 19, skyIslands: false, structFreq: 1, clouds: false, amplitude: 1, seaLevelOff: 0,
  blend: true, caves: false, tallCaves: false, customBiomes: [0, 6, 4, 2],
};

export function tg2PreviewKey(t: Tg2Settings): unknown[] {
  return [t.terrainType, t.size, t.customBiomes, t.amplitude, t.seaLevelOff];
}

const TYPES = ["Plains", "Mars", "River+Forest", "Mtn+River", "Desert", "Ponies", "Beach", "Mix", "Flat", "Custom Mix"];
const SLIDER = { width: 190, labelWidth: 80 } as const;

export default function Tg2Pane({ value: t, onChange, tall }: {
  value: Tg2Settings; onChange: (v: Tg2Settings) => void; tall: boolean;
}) {
  const set = <K extends keyof Tg2Settings>(k: K) => (x: Tg2Settings[K]) => onChange({ ...t, [k]: x });
  const flat = t.terrainType === 8;
  return (<>
    <SectionHeading>Terrain</SectionHeading>
    <SettingBlock label="Terrain type">
      <Select<string> ariaLabel="Terrain type" width={200} value={String(t.terrainType)}
        options={TYPES.map((label, i) => ({ id: String(i), label }))} onChange={id => set("terrainType")(+id)} />
    </SettingBlock>
    {t.terrainType === 9 && (
      <SettingBlock label="Quadrant biomes">
        <div style={{ display: "grid", gridTemplateColumns: "1fr 1fr", gap: 8 }}>
          {["NW", "NE", "SW", "SE"].map((ql, qi) => (
            <div key={ql} style={{ display: "flex", flexDirection: "column", gap: 3 }}>
              <span style={{ fontSize: FONT.label, color: TEXT_DIM }}>{ql}</span>
              <Select<string> ariaLabel={`${ql} quadrant biome`} width={140} value={String(t.customBiomes[qi])}
                options={TYPES.slice(0, 7).map((label, bi) => ({ id: String(bi), label }))}
                onChange={id => {
                  const next = [...t.customBiomes] as Tg2Settings["customBiomes"];
                  next[qi] = +id;
                  set("customBiomes")(next);
                }} />
            </div>
          ))}
        </div>
      </SettingBlock>
    )}
    <SettingBlock>
      <SliderRow label="World size" min={5} max={MAX_TG2_SIDE} value={t.size} onChange={set("size")}
        format={x => `${x * 16}×${x * 16}`} {...SLIDER} />
      <div>
        <DialogButton onClick={() => set("size")(MAX_TG2_SIDE)} disabled={t.size === MAX_TG2_SIDE}
          title="Eden's standard size (2880×2880 blocks)" style={{ height: 24 }}>
          Use default size
        </DialogButton>
      </div>
    </SettingBlock>
    {!flat && (
      <SettingBlock badge={<Badge>exp</Badge>} description={tall ? "Also scales to the full 256 height." : undefined}>
        <SliderRow label="Amplitude" min={0.5} max={3} step={0.1} value={t.amplitude} onChange={set("amplitude")}
          format={x => `${x.toFixed(1)}×`} {...SLIDER} />
      </SettingBlock>
    )}
    {[2, 3, 4, 6, 7, 9].includes(t.terrainType) && (
      <SettingBlock>
        <SliderRow label="Sea level" min={-12} max={24} value={t.seaLevelOff} onChange={set("seaLevelOff")}
          format={x => (x > 0 ? `+${x}` : String(x))} {...SLIDER} />
      </SettingBlock>
    )}
    {[4, 7, 9].includes(t.terrainType) && (
      <SettingBlock label="Structure density" description="Pyramids and volcanoes.">
        <Levels ariaLabel="Structure density" value={t.structFreq} onChange={set("structFreq")} labels={["Sparse", "Normal", "Dense"]} />
      </SettingBlock>
    )}
    <SectionHeading>Options</SectionHeading>
    <SettingBlock last>
      <Check checked={t.skyIslands} onChange={set("skyIslands")} label="Sky islands" />
      <Check checked={t.clouds} onChange={set("clouds")} label="Clouds" />
      {!flat && <Check checked={t.caves} onChange={x => onChange({ ...t, caves: x, tallCaves: x && t.tallCaves })} label="Caves" />}
      {t.caves && !flat && <Check checked={t.tallCaves} onChange={set("tallCaves")} label="Tall caves" />}
      {[3, 7, 9].includes(t.terrainType) && (
        <Check checked={t.blend} onChange={set("blend")} label={<>Blend biome seams<Badge>exp</Badge></>}
          hint="Smooth slopes between zones instead of cliffs." />
      )}
    </SettingBlock>
  </>);
}
