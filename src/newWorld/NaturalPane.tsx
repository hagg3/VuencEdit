import { Badge, Check, Segmented, SliderRow } from "../ribbon/primitives";
import { FONT, TEXT_DIM } from "../ribbon/tokens";
import { SectionHeading, SettingBlock } from "../ui/SettingRow";
import type { NaturalSpec } from "./spec";

/** Legacy Natural's settings: the old dialog's rows, unchanged (38.3b). */
export type NaturalSettings = Omit<NaturalSpec, "kind" | "seed">;

export const NATURAL_DEFAULTS: NaturalSettings = {
  baseHeight: 28, roughnessLevel: 2, erosionLevel: 1, terrainScaleLevel: 1, extreme: false,
  waterMode: "lakes", rivers: true, biome: "grassland", biomeMode: 0, biomeScaleLevel: 1, snowCaps: true,
  treeDensity: 2, caveDensity: 1, caveStyle: 0, caverns: true, floodCaves: false, oreDensity: 1,
  vegetation: 1, structures: 1, clouds: true,
};

/** Settings that change the preview (the rest only affect the full generate). */
export function naturalPreviewKey(n: NaturalSettings): unknown[] {
  return [n.baseHeight, n.roughnessLevel, n.erosionLevel, n.terrainScaleLevel, n.extreme, n.waterMode, n.rivers,
    n.biome, n.biomeMode, n.biomeScaleLevel, n.snowCaps];
}

const SLIDER = { width: 190, labelWidth: 80 } as const;

export function Levels({ ariaLabel, value, labels, onChange }: {
  ariaLabel: string; value: number; labels: string[]; onChange: (i: number) => void;
}) {
  return (
    <Segmented ariaLabel={ariaLabel} value={String(value)}
      options={labels.map((label, i) => ({ id: String(i), label }))} onChange={id => onChange(+id)} />
  );
}

const BIOMES: { id: NaturalSettings["biome"]; label: string }[] = [
  { id: "grassland", label: "Grassland" }, { id: "desert", label: "Desert" }, { id: "snow", label: "Snow" },
  { id: "lava", label: "Lava" }, { id: "classic", label: "Classic+" },
];

export default function NaturalPane({ value: n, onChange, tall }: {
  value: NaturalSettings; onChange: (v: NaturalSettings) => void; tall: boolean;
}) {
  const set = <K extends keyof NaturalSettings>(k: K) => (x: NaturalSettings[K]) => onChange({ ...n, [k]: x });
  return (<>
    <SectionHeading>Terrain</SectionHeading>
    <SettingBlock>
      <SliderRow label="Base height" min={5} max={tall ? 200 : 55} value={n.baseHeight}
        onChange={set("baseHeight")} format={x => `z=${x}`} {...SLIDER} />
    </SettingBlock>
    <SettingBlock label="Roughness">
      <Levels ariaLabel="Terrain roughness" value={n.roughnessLevel} onChange={set("roughnessLevel")}
        labels={["Plains", "Rolling", "Hilly", "Rugged", "Jagged"]} />
    </SettingBlock>
    <SettingBlock label="Erosion" description="Higher gives flat plains between rugged highlands.">
      <Levels ariaLabel="Erosion" value={n.erosionLevel} onChange={set("erosionLevel")} labels={["None", "Light", "Medium", "Strong"]} />
    </SettingBlock>
    <SettingBlock label="Feature scale" description="Larger gives broader continents and ranges.">
      <Levels ariaLabel="Feature scale" value={n.terrainScaleLevel} onChange={set("terrainScaleLevel")}
        labels={["Small", "Medium", "Large", "Huge"]} />
    </SettingBlock>
    {tall && (
      <SettingBlock>
        <Check checked={n.extreme} onChange={set("extreme")}
          label={<>Extreme mountains<Badge title="256 worlds only">256 only</Badge></>}
          hint="Uses the full 256-block height. Best with high roughness." />
      </SettingBlock>
    )}

    <SectionHeading>Water</SectionHeading>
    <SettingBlock last>
      <Segmented<NaturalSettings["waterMode"]> ariaLabel="Water" value={n.waterMode} onChange={set("waterMode")}
        options={[{ id: "none", label: "None" }, { id: "ponds", label: "Ponds" }, { id: "lakes", label: "Lakes" }, { id: "ocean", label: "Ocean" }]} />
      <Check checked={n.rivers} onChange={set("rivers")} label="Carve winding rivers" />
    </SettingBlock>

    <SectionHeading>Biome</SectionHeading>
    <SettingBlock last>
      <Levels ariaLabel="Biome mode" value={n.biomeMode} onChange={set("biomeMode")} labels={["Single", "Mixed"]} />
      {n.biomeMode === 0 ? (<>
        <Segmented<NaturalSettings["biome"]> ariaLabel="Biome" value={n.biome} onChange={set("biome")} options={BIOMES} />
        {n.biome === "grassland" && <Check checked={n.snowCaps} onChange={set("snowCaps")} label="Snow-capped peaks" />}
      </>) : (<>
        <span style={{ fontSize: FONT.label, color: TEXT_DIM }}>Biome size</span>
        <Levels ariaLabel="Biome size" value={n.biomeScaleLevel} onChange={set("biomeScaleLevel")} labels={["Small", "Medium", "Large"]} />
      </>)}
    </SettingBlock>

    <SectionHeading>Features</SectionHeading>
    <SettingBlock label="Tree density">
      <Levels ariaLabel="Tree density" value={n.treeDensity} onChange={set("treeDensity")} labels={["None", "Sparse", "Normal", "Dense"]} />
    </SettingBlock>
    <SettingBlock label="Caves">
      <Levels ariaLabel="Cave density" value={n.caveDensity} onChange={set("caveDensity")} labels={["None", "Rare", "Common"]} />
      {n.caveDensity > 0 && (<>
        <Levels ariaLabel="Cave style" value={n.caveStyle} onChange={set("caveStyle")} labels={["Tunnels", "Classic"]} />
        <Check checked={n.caverns} onChange={set("caverns")} label="Large caverns & deep lava pools" />
        {n.waterMode !== "none" && <Check checked={n.floodCaves} onChange={set("floodCaves")} label="Flood caves with water" />}
      </>)}
    </SettingBlock>
    <SettingBlock label="Minerals">
      <Levels ariaLabel="Minerals" value={n.oreDensity} onChange={set("oreDensity")} labels={["None", "Sparse", "Rich"]} />
    </SettingBlock>
    <SettingBlock label="Vegetation">
      <Levels ariaLabel="Vegetation" value={n.vegetation} onChange={set("vegetation")} labels={["None", "Light", "Lush"]} />
    </SettingBlock>
    <SettingBlock label="Structures" description="Cabins, wells, watchtowers, ruins and desert pyramids.">
      <Levels ariaLabel="Structures" value={n.structures} onChange={set("structures")} labels={["None", "Sparse", "Common"]} />
    </SettingBlock>
    <SettingBlock last>
      <Check checked={n.clouds} onChange={set("clouds")} label="Clouds" />
    </SettingBlock>
  </>);
}
