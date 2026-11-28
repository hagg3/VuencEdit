import { resolveColor } from "../blockDefs";
import { ACCENT, FONT, SURFACE, TEXT_DANGER, TEXT_DIM } from "../ribbon/tokens";
import { SliderRow } from "../ribbon/primitives";
import { SectionHeading, SettingBlock } from "../ui/SettingRow";

export interface FlatSettings { stoneDepth: number; dirtDepth: number }
export const FLAT_DEFAULTS: FlatSettings = { stoneDepth: 15, dirtDepth: 4 };

const SLIDER = { width: 190, labelWidth: 80 } as const;

/** Bedrock at 0, then stone, dirt, and one grass layer. */
export function flatSurface(f: FlatSettings): number { return 1 + f.stoneDepth + f.dirtDepth; }

/** The two depth sliders. Their maxima follow the height, clamped when it shrinks (the shell). */
export default function FlatPane({ value, onChange, height }: {
  value: FlatSettings; onChange: (v: FlatSettings) => void; height: number;
}) {
  const tall = height === 256;
  return (<>
    <SectionHeading>Layers</SectionHeading>
    <SettingBlock>
      <SliderRow label="Stone" min={0} max={tall ? 100 : 40} value={value.stoneDepth}
        onChange={stoneDepth => onChange({ ...value, stoneDepth })} {...SLIDER} />
    </SettingBlock>
    <SettingBlock last>
      <SliderRow label="Dirt" min={0} max={tall ? 60 : 20} value={value.dirtDepth}
        onChange={dirtDepth => onChange({ ...value, dirtDepth })} {...SLIDER} />
    </SettingBlock>
  </>);
}

function swatch(bt: number): string {
  const [r, g, b] = resolveColor(bt, 0);
  return `rgb(${r},${g},${b})`;
}

/** The right-hand column for Flat: the layer stack, to scale. */
export function FlatStack({ value, height }: { value: FlatSettings; height: number }) {
  const surface = flatSurface(value);
  const ok = surface <= height - 1;
  const build = Math.max(1, height - 1 - surface);
  const rows: [string, number, string][] = [
    ["Build space", build, SURFACE.well], ["Grass", 1, swatch(8)], ["Dirt", value.dirtDepth, swatch(3)],
    ["Stone", value.stoneDepth, swatch(2)], ["Bedrock", 1, swatch(1)],
  ];
  const total = rows.reduce((n, r) => n + r[1], 0);
  return (
    <div style={{ display: "flex", gap: 10, height: 256, margin: "0 auto", width: 256 }}>
      <div style={{ width: 28, display: "flex", flexDirection: "column", borderRadius: 3, overflow: "hidden", gap: 1 }}>
        {rows.filter(r => r[1] > 0).map(([label, n, bg]) => (
          <div key={label} title={`${label}: ${n}`} style={{ flex: `${n / total} 0 2px`, background: bg }} />
        ))}
      </div>
      <div style={{ display: "flex", flexDirection: "column", justifyContent: "flex-end", gap: 4, fontSize: FONT.label, color: TEXT_DIM }}>
        <span style={{ color: ok ? ACCENT.clipboard : TEXT_DANGER, fontWeight: 600 }}>
          {ok ? `Surface z=${surface}` : `Surface z=${surface} is above the top (${height - 1})`}
        </span>
        {ok && <span>{height - 1 - surface} blocks of build space</span>}
      </div>
    </div>
  );
}
