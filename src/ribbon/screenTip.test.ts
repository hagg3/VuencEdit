import { describe, expect, it } from "vitest";
import { placeTip, readTip, tipAttrs, tipFromCommand, tipFromTitle } from "./screenTip";

describe("tipFromCommand", () => {
  it("keeps name, shortcut, description and reason apart", () => {
    expect(tipFromCommand({ name: "Undo", shortcut: "⌘Z", help: "Undo the last edit", reason: "Nothing to undo" }))
      .toEqual({ name: "Undo", shortcut: "⌘Z", description: "Undo the last edit", disabledReason: "Nothing to undo" });
  });
  it("drops a description that only repeats the name", () => {
    expect(tipFromCommand({ name: "Fill", help: "Fill" })).toEqual({ name: "Fill" });
  });
});

describe("tipFromTitle", () => {
  it("splits a trailing chord and a detail", () => {
    expect(tipFromTitle("Undo (⌘Z) · 3 available")).toEqual({ name: "Undo", shortcut: "⌘Z", description: "3 available" });
    expect(tipFromTitle("Save (⌘S)")).toEqual({ name: "Save", shortcut: "⌘S" });
  });
  it("uses a differing aria-label as the name", () => {
    expect(tipFromTitle("Brush radius in blocks", "Radius")).toEqual({ name: "Radius", description: "Brush radius in blocks" });
  });
  it("a bare title is just a name; an empty one is no tip", () => {
    expect(tipFromTitle("Application menu")).toEqual({ name: "Application menu" });
    expect(tipFromTitle("  ")).toBeNull();
  });
});

describe("attributes round-trip", () => {
  it("tipAttrs → readTip", () => {
    const tip = { name: "Paste", shortcut: "⌘V", description: "Paste the clipboard", disabledReason: "Copy something first" };
    const fake = (attrs: Record<string, string | undefined>) => ({ getAttribute: (k: string) => attrs[k] ?? null });
    expect(readTip(fake(tipAttrs(tip)))).toEqual(tip);
    expect(readTip(fake({}))).toBeNull();
  });
});

describe("placeTip", () => {
  it("sits 5 px under the zone, aligned left, clamped into the window", () => {
    expect(placeTip({ left: 100 }, 130, { w: 1200 })).toEqual({ left: 100, top: 135 });
    expect(placeTip({ left: 1190 }, 130, { w: 1200 }).left).toBe(1200 - 260 - 4);
    expect(placeTip({ left: -20 }, 130, { w: 1200 }).left).toBe(4);
  });
});
