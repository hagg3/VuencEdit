import { Check, Segmented } from "../ribbon/primitives";
import { SectionHeading, SettingBlock } from "../ui/SettingRow";
import {
  CLASSIC_CAVES, CLASSIC_HILLS, CLASSIC_SCALES, CLASSIC_TREES, type ClassicOption, type ClassicSettings,
} from "./classicOptions";

/** A `Segmented` over a Classic option table (record values as ids). */
function Options({ ariaLabel, opts, value, onChange, short }: {
  ariaLabel: string; opts: readonly ClassicOption[]; value: number; onChange: (v: number) => void;
  /** Shorter on-button labels (the full label stays as the tooltip). */
  short?: readonly string[];
}) {
  return (
    <Segmented ariaLabel={ariaLabel} value={String(value)}
      options={opts.map((o, i) => ({ id: String(o.value), label: short?.[i] ?? o.label, title: o.label }))}
      onChange={id => onChange(+id)} />
  );
}

const SCALE_SHORT = ["1×", "1.5×", "2×", "3×", "4×"] as const;

/** The Classic rows, in Emod's order (`NewWorldMenu.cpp` kRows). Scale only exists at 256. */
export default function ClassicPane({ value, onChange, tall }: {
  value: ClassicSettings; onChange: (v: ClassicSettings) => void; tall: boolean;
}) {
  const set = <K extends keyof ClassicSettings>(k: K) => (x: ClassicSettings[K]) => onChange({ ...value, [k]: x });
  const scale = CLASSIC_SCALES.find(o => o.value === value.scale4) ?? CLASSIC_SCALES[0];
  return (<>
    <SectionHeading>Terrain</SectionHeading>
    {tall && (
      <SettingBlock label="Scale"
        description={`${scale.label}: the landscape ${scale.value === 4 ? "of the original game" : "taller and wider"}.`}>
        <Options ariaLabel="Scale" opts={CLASSIC_SCALES} short={SCALE_SHORT} value={value.scale4} onChange={set("scale4")} />
      </SettingBlock>
    )}
    <SettingBlock label="Hilliness">
      <Options ariaLabel="Hilliness" opts={CLASSIC_HILLS} value={value.hilliness} onChange={set("hilliness")} />
    </SettingBlock>
    <SettingBlock label="Caves" description="2011: the first caves, opening into hillsides. Deep: further down.">
      <Options ariaLabel="Caves" opts={CLASSIC_CAVES} value={value.caves} onChange={set("caves")} />
    </SettingBlock>
    <SettingBlock label="Trees">
      <Options ariaLabel="Trees" opts={CLASSIC_TREES} value={value.trees} onChange={set("trees")} />
    </SettingBlock>
    <SettingBlock last>
      <Check checked={value.flowers} onChange={set("flowers")} label="Flowers" hint="The original blue flower patches." />
      <Check checked={value.clouds} onChange={set("clouds")} label="Clouds" hint="Low cloud slabs over the land." />
    </SettingBlock>
  </>);
}
