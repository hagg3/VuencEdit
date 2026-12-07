/**
 * The one ScreenTip renderer (Stage 53.7). Mounted once in App; it listens on `document`, so no
 * control subscribes to anything and a hover costs no React render until a tip actually shows.
 *
 * Scope: controls inside `.eden-ribbon` (the ribbon, the top bar and the options bar). Menus, dialogs
 * and the map keep native `title` tags — outside that zone the host does nothing.
 *
 * A control opts in with `data-tip-*` (`tipAttrs`). One that only carries a native `title` (the top
 * bar's buttons, the options bar's sliders) is adopted on first hover: the host moves the string
 * into a tip and removes the `title`, so the native tag never shows. Either way `aria-label` is
 * kept (and filled from the title when the control had none).
 *
 * Behaviour: ~900 ms hover delay, fixed width, 5 px below the zone and aligned to the control's left
 * edge; any click, key, scroll or leaving the control dismisses it, and moving to a neighbouring
 * control restarts the delay. Focus (keyboard) shows it too, after the same delay.
 */
import { useEffect, useRef, useState } from "react";
import { readTip, tipFromTitle, placeTip, TIP_DELAY_MS, TIP_W, type ScreenTipData } from "./screenTip";
import { FONT, RADIUS, TEXT, TEXT_DIM, TEXT_DANGER, BORDER } from "./tokens";
import { v } from "../theme/cssVars";
import { Keycap } from "./primitives";

const ZONE = ".eden-ribbon";

/** The control a pointer/focus target belongs to, with a tip ready to show (adopting a bare `title`). */
function tipTarget(t: EventTarget | null): { el: HTMLElement; tip: ScreenTipData } | null {
  if (!(t instanceof Element)) return null;
  const el = t.closest<HTMLElement>("[data-tip-name], [title], [data-tip-title]");
  if (!el || !el.closest(ZONE)) return null;
  if (!el.hasAttribute("data-tip-name")) {
    const title = el.getAttribute("title") ?? el.getAttribute("data-tip-title");
    if (title == null) return null;
    if (el.hasAttribute("title")) {
      el.setAttribute("data-tip-title", title);
      el.removeAttribute("title");
      if (!el.hasAttribute("aria-label") && title.trim()) el.setAttribute("aria-label", title.trim());
    }
    const tip = tipFromTitle(title, el.getAttribute("aria-label"));
    return tip ? { el, tip } : null;
  }
  const tip = readTip(el);
  return tip ? { el, tip } : null;
}

export default function ScreenTipHost() {
  const [shown, setShown] = useState<{ tip: ScreenTipData; left: number; top: number } | null>(null);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const current = useRef<HTMLElement | null>(null);

  useEffect(() => {
    const clear = () => { if (timer.current) { clearTimeout(timer.current); timer.current = null; } };
    const hide = () => { clear(); current.current = null; setShown(null); };
    const arm = (t: EventTarget | null) => {
      const hit = tipTarget(t);
      if (!hit) { if (current.current) hide(); return; }
      if (hit.el === current.current) return;
      hide();
      current.current = hit.el;
      timer.current = setTimeout(() => {
        timer.current = null;
        const el = current.current;
        const zone = el?.closest(ZONE);
        if (!el || !zone || !el.isConnected) return;
        // Re-read: a disabled reason or a count may have changed while the pointer rested.
        const fresh = tipTarget(el)?.tip ?? hit.tip;
        const pos = placeTip(el.getBoundingClientRect(), zone.getBoundingClientRect().bottom, { w: window.innerWidth });
        setShown({ tip: fresh, ...pos });
      }, TIP_DELAY_MS);
    };
    const onOver = (e: PointerEvent) => arm(e.target);
    const onFocus = (e: FocusEvent) => { if ((e.target as Element | null)?.matches?.(":focus-visible")) arm(e.target); };
    const onOut = (e: PointerEvent) => {
      const to = e.relatedTarget as Element | null;
      if (current.current && !(to && current.current.contains(to))) hide();
    };
    document.addEventListener("pointerover", onOver, true);
    document.addEventListener("pointerout", onOut, true);
    document.addEventListener("focusin", onFocus, true);
    document.addEventListener("pointerdown", hide, true);
    document.addEventListener("keydown", hide, true);
    document.addEventListener("wheel", hide, true);
    window.addEventListener("blur", hide);
    return () => {
      clear();
      document.removeEventListener("pointerover", onOver, true);
      document.removeEventListener("pointerout", onOut, true);
      document.removeEventListener("focusin", onFocus, true);
      document.removeEventListener("pointerdown", hide, true);
      document.removeEventListener("keydown", hide, true);
      document.removeEventListener("wheel", hide, true);
      window.removeEventListener("blur", hide);
    };
  }, []);

  if (!shown) return null;
  const { tip } = shown;
  return (
    <div role="tooltip" style={{
      position: "fixed", left: shown.left, top: shown.top, width: TIP_W, zIndex: 3000, pointerEvents: "none",
      boxSizing: "border-box", padding: "6px 9px", borderRadius: RADIUS.md,
      background: v("surface-popover"), color: TEXT, fontSize: FONT.body, lineHeight: "15px",
      boxShadow: `${v("pop-shadow")}, inset 0 0 0 1px ${BORDER.hairline}`,
    }}>
      <div style={{ display: "flex", alignItems: "baseline", gap: 8 }}>
        <b style={{ flex: 1, minWidth: 0, fontWeight: 600 }}>{tip.name}</b>
        {tip.shortcut && <Keycap text={tip.shortcut} small />}
      </div>
      {tip.description && <div style={{ color: TEXT_DIM, marginTop: 2 }}>{tip.description}</div>}
      {tip.disabledReason && <div style={{ color: TEXT_DANGER, marginTop: 3 }}>{tip.disabledReason}</div>}
    </div>
  );
}
