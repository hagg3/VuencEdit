/**
 * The **Block** control (53.4) — the active block, pinned at the options bar's far right in every
 * context (the pinned-zone order is `… │ Cap Z │ Block`). Replaces the per-tab Block *groups* of
 * Stage 14.5: Build and Flood Fill read the same `fillBlockType` as Draw and Sculpt, so one control
 * serves them all. Two forms (`optionsBar.ts` `blockWidth`): `full` = swatch + ellipsised name +
 * caret; `compact` = swatch + caret, the name moves into the tooltip. It never folds into More.
 *
 * The Hotbar window keeps its own ▣ cell: it is a floating palette, not a ribbon tab.
 */
import { blockDisplayName, resolveColor } from "../blockDefs";
import { tintedSwatch } from "../texturePack";
import { useRibbon } from "./context";
import { useBinding } from "./Cmd";
import { Swatch } from "./primitives";
import { BORDER, ICON, RADIUS, SMALL_H, SPACE, TEXT_LABEL, btnActive, btnBase } from "./tokens";
import { Icon } from "./icons";
import type { BlockForm } from "./optionsBar";

/** Width of the full button itself (swatch + ellipsised name + caret). */
export const BLOCK_BUTTON_W = 120;
/** Max width of the name text before it ellipsises. */
const NAME_MAX_W = 58;
const TOOLS_HINT = "Used by the draw, fill, Rock and 3D build tools.";

export default function BlockSlot({ form, pushRight }: { form: BlockForm; pushRight: boolean }) {
  const { p } = useRibbon();
  const binding = useBinding("home.block.pick");
  const open = !!binding.armed;
  const swatchUrl = p.texturePack ? tintedSwatch(p.fillBlockType, p.fillPaint, p.texturePack) : null;
  const [r, g, b] = resolveColor(p.fillBlockType, p.fillPaint);
  const name = `${blockDisplayName(p.fillBlockType)}${p.fillPaint > 0 ? ` #${p.fillPaint}` : ""}`;
  const compact = form === "compact";

  return (
    <div data-bar-zone="block" data-cmd="home.block.pick" style={{
      display: "flex", alignItems: "center", flexShrink: 0, marginLeft: pushRight ? "auto" : undefined, paddingLeft: SPACE.lg, borderLeft: `1px solid ${BORDER.hairline}`,
    }}>
      <button
        className="rbn-btn" type="button" onClick={binding.run}
        title={`Active block: ${name}. Click to choose a block and paint. ${TOOLS_HINT}`}
        aria-label="Active block" data-active={open ? "true" : undefined}
        style={btnBase({
          height: SMALL_H, display: "flex", alignItems: "center", gap: SPACE.sm, padding: "0 7px",
          width: compact ? undefined : BLOCK_BUTTON_W,
          ...(open ? btnActive() : null),
        })}
      >
        <Swatch color={`rgb(${r},${g},${b})`} url={swatchUrl} size={20} style={{ borderRadius: RADIUS.md }} />
        {!compact && (<>
          <span style={{ maxWidth: NAME_MAX_W, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap", color: TEXT_LABEL }}>
            {name}
          </span>
          <span style={{ flex: 1 }} />
        </>)}
        <Icon name="split" size={ICON.xs} tone="inherit" />
      </button>
    </div>
  );
}
