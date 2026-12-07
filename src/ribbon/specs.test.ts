/**
 * Cross-tab `TAB_SPECS` invariants (UI redesign r4, Stages 15.3 + 15.4) — pure data, node-importable, no
 * DOM (same convention as `layout.test.ts`/`compactSpecs.test.ts`).
 */
import { describe, expect, it } from "vitest";
import conf from "../../src-tauri/tauri.conf.json";
import winConf from "../../src-tauri/tauri.windows.conf.json";
import { minRowWidth, rowWidth } from "./layout";
import type { RibbonTab } from "./props";
import { rowAvailable, solveRow, TAB_SPECS, tabMetrics } from "./specs";
import { OPTIONS_BAR_H, POPUP_GROUP_W, RIBBON_BODY_HEIGHT, TOP_BAR_HEIGHT } from "./tokens";

describe("specs: placement (53.4)", () => {
  it("no tab has a `block` group: Block lives in the options bar", () => {
    for (const [tab, spec] of Object.entries(TAB_SPECS)) {
      expect(spec.groups.find(gr => gr.id === "block"), tab).toBeUndefined();
    }
  });

  it("View has 7 groups (Render merged into Map View)", () => {
    expect(TAB_SPECS.view.groups.map(gr => gr.id)).toEqual(["mapview", "zoom", "guides", "layout", "windows", "template", "textures"]);
  });

  it("the contextual `paste` tab is labelled Paste", () => {
    expect(TAB_SPECS.paste.label).toBe("Paste");
  });

  it("no group label equals any tab label (W-RB-17)", () => {
    const tabLabels = new Set(Object.values(TAB_SPECS).map(t => t.label));
    for (const [tab, spec] of Object.entries(TAB_SPECS)) {
      for (const gr of spec.groups) expect(tabLabels.has(gr.label), `${tab}.${gr.id} "${gr.label}"`).toBe(false);
    }
  });
});

describe("specs: the ribbon never scrolls (Stage 15.4)", () => {
  // The window can't be narrower than tauri.conf.json's minWidth, and the ribbon body spans it.
  const MIN_WINDOW_W: number = conf.app.windows[0].minWidth;
  const TABS = Object.keys(TAB_SPECS) as RibbonTab[];
  /** Every group, conditional ones included — the widest a tab's row can ever be asked to hold. */
  const everything = (tab: RibbonTab) => tabMetrics(tab, TAB_SPECS[tab].groups.map(gr => gr.id));

  it("reads a sane minimum window width", () => {
    expect(MIN_WINDOW_W).toBeGreaterThanOrEqual(600);
  });

  it("the minimum window height leaves the map a usable work area (34.3a, U-03)", () => {
    // Expanded ribbon (top bar + body) + options bar + status bar (App.tsx STATUS_BAR_HEIGHT 22).
    const MIN_WINDOW_H: number = conf.app.windows[0].minHeight;
    // tauri.windows.conf.json replaces the window entry wholesale on Windows, so it must agree.
    expect(winConf.app.windows[0].minHeight).toBe(MIN_WINDOW_H);
    expect(winConf.app.windows[0].minWidth).toBe(MIN_WINDOW_W);
    const chrome = TOP_BAR_HEIGHT + RIBBON_BODY_HEIGHT + OPTIONS_BAR_H + 22;
    expect(MIN_WINDOW_H).toBeGreaterThanOrEqual(600);
    // Room for the default Hotbar (64) + an attached Lens (240) without overlapping each other.
    expect(MIN_WINDOW_H - chrome).toBeGreaterThanOrEqual(400);
  });

  it("popup widths are the fixed popup-button box, never a per-group number", () => {
    for (const tab of TABS) {
      for (const gr of TAB_SPECS[tab].groups) {
        expect(gr.widths.popup, `${tab}.${gr.id}`).toBe(POPUP_GROUP_W);
      }
    }
  });

  it("every tab, with all its contextual groups showing, fits the minimum window fully collapsed", () => {
    for (const tab of TABS) {
      const groups = everything(tab);
      expect(minRowWidth(groups), tab).toBeLessThanOrEqual(rowAvailable(groups.length, MIN_WINDOW_W));
    }
  });

  it("every tab's solved row fits its available width from the minimum window up", () => {
    for (const tab of TABS) {
      const variants = [tabMetrics(tab), everything(tab)];
      for (const groups of variants) {
        for (let w = MIN_WINDOW_W; w <= 2560; w += 20) {
          const tiers = solveRow(groups, w);
          expect(rowWidth(groups, tiers), `${tab} @ ${w}px`).toBeLessThanOrEqual(rowAvailable(groups.length, w));
        }
      }
    }
  });

  it("nothing collapses to a popup at the default 1440px window", () => {
    // tauri.conf.json's default size — the layout most users see first. (Declared widths, so this
    // is only as true as specs.ts; the width re-harvest debt applies.)
    for (const tab of TABS) {
      const tiers = solveRow(tabMetrics(tab), conf.app.windows[0].width);
      for (const [id, t] of Object.entries(tiers)) {
        if (TAB_SPECS[tab].groups.find(gr => gr.id === id)!.minTier === "popup") continue;
        expect(t, `${tab}.${id}`).not.toBe("popup");
      }
    }
  });
});
