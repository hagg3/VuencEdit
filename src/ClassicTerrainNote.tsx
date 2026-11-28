import { MODAL_TEXT } from "./designTokens";
import { DANGER_HEX, RAMP, mix } from "./theme/theme";
import { FONT } from "./ribbon/tokens";
import SeedField, { type useSeedField } from "./newWorld/SeedField";

const RED_LIGHT = mix(RAMP.white, DANGER_HEX, 0.5);

/** The Classic arm of `materialize_fill` / `expand_fill` (Rust `MaterializeFill`/`ExpandFill`).
 *  `land` (39.3b): how the settings compare with the world's saved land; `detected` = the file had
 *  lost them (no mirror), so they were worked out from the land. */
export interface ClassicFill {
  kind: "classic";
  seed: number;
  /** Scale ×4: 4 (1×) … 16 (4×). */
  scale4: number;
  land: "matches" | "detected" | "mismatch";
}

/** The "Terrain: Classic · seed N" block Materialize and Expand World show for a seeded world. */
export default function ClassicTerrainNote({ fill }: { fill: ClassicFill }) {
  const scale = fill.scale4 === 4 ? "" : ` · ${fill.scale4 / 4}× scale`;
  return (
    <div style={{ fontSize: FONT.body, color: MODAL_TEXT.secondary, marginBottom: 16, lineHeight: 1.5 }}>
      <span style={{ color: MODAL_TEXT.primary }}>Terrain: Classic · seed {fill.seed}{scale}</span>
      <br />
      {fill.land === "matches" && "The same land Eden CE generates here, so it joins the existing land."}
      {fill.land === "detected" && (
        "The file had lost its terrain settings, so they were worked out from the saved land."
      )}
      {fill.land === "mismatch" && (
        <span style={{ color: RED_LIGHT }}>
          The saved land doesn't match this seed's terrain, so the new land may not join it.
        </span>
      )}
    </div>
  );
}

/** Stage 39.4: the seed picked for a world with no generator (Materialize/Expand World's
 *  "Classic" choice). The new file gets the seed, so Eden CE carries on the same land. */
export function PickedSeed({ field }: { field: ReturnType<typeof useSeedField> }) {
  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 6, marginBottom: 16 }}>
      <SeedField field={field} />
      <div style={{ fontSize: FONT.label, color: MODAL_TEXT.label, lineHeight: 1.5 }}>
        The new file keeps this seed, so Eden CE carries it on.
      </div>
    </div>
  );
}
