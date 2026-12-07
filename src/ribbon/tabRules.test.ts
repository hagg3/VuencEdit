import { describe, expect, it } from "vitest";
import { nextTab, type TabEvent } from "./tabRules";
import type { RibbonTab } from "./props";

const rows: [string, RibbonTab, TabEvent, RibbonTab][] = [
  ["new selection from nothing → Selection", "home", { kind: "selection", had: false, has: true }, "selection"],
  ["new selection while on Draw → Selection", "draw", { kind: "selection", had: false, has: true }, "selection"],
  ["refined selection keeps the tab (3D refine)", "view", { kind: "selection", had: true, has: true }, "view"],
  ["refined selection keeps Home", "home", { kind: "selection", had: true, has: true }, "home"],
  ["selection cleared on Selection → Home", "selection", { kind: "selection", had: true, has: false }, "home"],
  ["selection cleared elsewhere stays", "sculpt", { kind: "selection", had: true, has: false }, "sculpt"],
  ["no selection either side stays", "draw", { kind: "selection", had: false, has: false }, "draw"],
  ["clipboard cleared on Clipboard → Home", "paste", { kind: "clipboard", had: true, has: false }, "home"],
  ["clipboard cleared elsewhere stays", "view", { kind: "clipboard", had: true, has: false }, "view"],
  ["clipboard appearing never jumps", "home", { kind: "clipboard", had: false, has: true }, "home"],
  ["3D closed on 3D → Home (not View)", "3d", { kind: "pane3d", live: false }, "home"],
  ["3D closed elsewhere stays", "view", { kind: "pane3d", live: false }, "view"],
  ["3D opening never jumps", "home", { kind: "pane3d", live: true }, "home"],
];

describe("nextTab", () => {
  for (const [name, active, ev, want] of rows) it(name, () => expect(nextTab(active, ev)).toBe(want));
});
