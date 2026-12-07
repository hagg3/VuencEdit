/**
 * Ribbon ScreenTips (Stage 53.7) — the data side. **Pure** (no React, no DOM beyond `Element`'s
 * attribute API), so node vitest loads it.
 *
 * A ScreenTip is: a bold **name** with its **shortcut** beside it, a one-line **description**, and a
 * separate **disabled reason** line. `<Cmd>` builds one from the registry (`tipFromCommand`); a
 * control that only has a native-style title string (the top bar, the options bar's sliders)
 * reaches the same shape through `tipFromTitle`. `ScreenTipHost` is the one renderer.
 *
 * A control carries its tip in `data-tip-*` attributes instead of `title=`, which is also what keeps
 * the native tag from showing underneath ours. `aria-label` stays on the control (the tip is a
 * visual aid; the accessible name never depends on it).
 */

export interface ScreenTipData {
  name: string;
  /** Already formatted for display ("⌘Z"). */
  shortcut?: string;
  description?: string;
  /** Why the control is disabled; shown on its own line. */
  disabledReason?: string;
}

/** Registry-driven tip: `help` is the command's tooltip sentence, `reason` a disabled binding's text. */
export function tipFromCommand(o: { name: string; shortcut?: string; help?: string; reason?: string | null }): ScreenTipData {
  const description = o.help && o.help !== o.name ? o.help : undefined;
  return {
    name: o.name,
    ...(o.shortcut ? { shortcut: o.shortcut } : null),
    ...(description ? { description } : null),
    ...(o.reason ? { disabledReason: o.reason } : null),
  };
}

/**
 * A plain title string → a tip. "Undo (⌘Z) · 3 available" → name "Undo", shortcut "⌘Z", description
 * "3 available". With an `aria-label` that differs from the title (a slider's caption), the label
 * is the name and the title the description.
 */
export function tipFromTitle(title: string, label?: string | null): ScreenTipData | null {
  const t = title.trim();
  if (!t) return null;
  const m = /^(.*?)\s*\(([^()]+)\)\s*(?:[·—-]\s*(.*))?$/.exec(t);
  if (m && m[1]) {
    const desc = m[3]?.trim();
    return { name: m[1].trim(), shortcut: m[2].trim(), ...(desc ? { description: desc } : null) };
  }
  if (label && label.trim() && label.trim() !== t) return { name: label.trim(), description: t };
  return { name: t };
}

/** The attributes a control carries (spread onto the element; `undefined` values are omitted by React). */
export function tipAttrs(tip: ScreenTipData | undefined): Record<string, string | undefined> {
  if (!tip) return {};
  return {
    "data-tip-name": tip.name,
    "data-tip-key": tip.shortcut,
    "data-tip-desc": tip.description,
    "data-tip-why": tip.disabledReason,
  };
}

/** Inverse of `tipAttrs`, for the host. Null when the element carries no tip. */
export function readTip(el: Pick<Element, "getAttribute">): ScreenTipData | null {
  const name = el.getAttribute("data-tip-name");
  if (!name) return null;
  const shortcut = el.getAttribute("data-tip-key");
  const description = el.getAttribute("data-tip-desc");
  const disabledReason = el.getAttribute("data-tip-why");
  return {
    name,
    ...(shortcut ? { shortcut } : null),
    ...(description ? { description } : null),
    ...(disabledReason ? { disabledReason } : null),
  };
}

/** Where the tip sits: 5 px below the zone (ribbon / options bar), left-aligned to the control and
 *  kept inside the window. */
export const TIP_GAP = 5;
export const TIP_W = 260;
export const TIP_DELAY_MS = 900;

export function placeTip(control: { left: number }, zoneBottom: number, view: { w: number }): { left: number; top: number } {
  const maxLeft = Math.max(4, view.w - TIP_W - 4);
  return { left: Math.max(4, Math.min(control.left, maxLeft)), top: zoneBottom + TIP_GAP };
}
