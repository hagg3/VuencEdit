/**
 * When the ribbon changes tab by itself (Stage 53.2, UH-01, owner decision D-4: follow Office).
 *
 * One pure reducer, so the rules are a test table rather than scattered effects:
 *  - Arming a draw or sculpt tool never changes the tab (the options bar shows the armed tool's settings).
 *  - Selection is selected only when a selection appears from nothing (null → new), never on a refine.
 *  - When a contextual tab (Selection / Clipboard / 3D) goes away while active, the result is **Home**.
 *  - Explicit requests (⌘K run/reveal, tour jumps, a tab click) are not events here: they call `setActiveTab`.
 */
import type { RibbonTab } from "./props";

export type TabEvent =
  /** The map selection changed: `had` / `has` are "a selection existed" before / after. */
  | { kind: "selection"; had: boolean; has: boolean }
  /** The clipboard changed. */
  | { kind: "clipboard"; had: boolean; has: boolean }
  /** The 3D pane opened or closed. */
  | { kind: "pane3d"; live: boolean };

/** The tab to show after `ev`, given the active one. Returns `active` when nothing should move. */
export function nextTab(active: RibbonTab, ev: TabEvent): RibbonTab {
  switch (ev.kind) {
    case "selection":
      if (!ev.had && ev.has) return "selection";
      if (ev.had && !ev.has && active === "selection") return "home";
      return active;
    case "clipboard":
      return ev.had && !ev.has && active === "paste" ? "home" : active;
    case "pane3d":
      return !ev.live && active === "3d" ? "home" : active;
  }
}
