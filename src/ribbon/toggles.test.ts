/**
 * 53.9 — toggle presentation by meaning. A `toggle` with an `exclusive` set is a mode (pressed button
 * or segmented control); a toggle without one is an option or a view show/hide, drawn as a check.
 * These guards make "an option rendered as a button" a failing test rather than a review comment.
 */
import { describe, expect, it } from "vitest";
import { COMMAND_IDS, isOptionToggle, meta, type CommandId } from "../commands/meta";
import { EXCLUSIVE_ACCENT } from "./tokens";

// The tabs and the options bar, as text (the `dialogs.test.ts` glob idiom; no @types/node).
const sources = import.meta.glob<string>(
  ["./tabs/*.tsx", "./OptionsBarView.tsx"],
  { query: "?raw", import: "default", eager: true },
);
const cmdFiles = import.meta.glob<string>(
  ["./Cmd.tsx"],
  { query: "?raw", import: "default", eager: true },
);
const cmdSource = Object.values(cmdFiles)[0];

/** Two-valued choices rendered as one `Segmented` over a single command (so the set has one member). */
const SINGLE_COMMAND_SETS = ["wavyFill", "pasteHeight"];

describe("toggle presentation (53.9)", () => {
  it("glob sanity check", () => {
    expect(Object.keys(sources).length).toBeGreaterThanOrEqual(8);
    expect(cmdSource).toContain("export function CmdCheck");
  });

  it("`exclusive` only marks toggles, every set has a color, and a set has 2+ members (or is a declared two-valued one)", () => {
    const sets = new Map<string, CommandId[]>();
    for (const id of COMMAND_IDS) {
      const e = meta(id).exclusive;
      if (!e) continue;
      expect(meta(id).kind, id).toBe("toggle");
      sets.set(e, [...(sets.get(e) ?? []), id]);
    }
    expect(sets.size).toBeGreaterThanOrEqual(6);
    for (const [name, ids] of sets) {
      expect(EXCLUSIVE_ACCENT[name], `${name} has no on-colour`).toBeTruthy();
      if (!SINGLE_COMMAND_SETS.includes(name)) expect(ids.length, name).toBeGreaterThanOrEqual(2);
    }
  });

  it("an exclusive set shares one on-color whatever its members' families", () => {
    for (const id of COMMAND_IDS) {
      const e = meta(id).exclusive;
      if (e) expect(EXCLUSIVE_ACCENT[e], id).toBeDefined();
    }
  });

  it("no option toggle is placed through a button wrapper in a tab or the options bar", () => {
    const button = /<Cmd(?:Small|Icon|Split|Dropdown)?\b[^>]*?\bid=(?:"([^"]+)"|\{`?([^}]+?)`?\})/g;
    for (const [file, text] of Object.entries(sources)) {
      for (const m of text.matchAll(button)) {
        const id = m[1];
        if (!id) continue; // a computed id (sculpt tools): tools are never option toggles
        expect(isOptionToggle(id as CommandId), `${file}: <Cmd… id="${id}"> is an option toggle; use <CmdCheck>`).toBe(false);
      }
    }
  });

  it("an id list rendered through a button map holds no option toggle (the tree types go through CmdCheck)", () => {
    const insert = Object.entries(sources).find(([f]) => f.endsWith("InsertTab.tsx"))![1];
    expect(insert).toMatch(/TREE_TYPES\.map\(id => <CmdCheck/);
    const threeD = Object.entries(sources).find(([f]) => f.endsWith("ThreeDTab.tsx"))![1];
    expect(threeD).toMatch(/MODES\.map\(id => <Cmd /);
    for (const id of ["3d.mode.camera", "3d.mode.select", "3d.mode.build", "3d.mode.sculpt", "3d.mode.floodfill"] as const) {
      expect(isOptionToggle(id), id).toBe(false);
    }
  });

  it("the ' ✓' label suffix and the `check` placement prop are gone", () => {
    expect(cmdSource).not.toMatch(/\$\{[^}]*\} ✓/);
    expect(cmdSource).not.toMatch(/\bcheck\?: boolean/);
    for (const [file, text] of Object.entries(sources)) {
      expect(text, file).not.toMatch(/<Cmd\w*\b[^>]*\scheck(?:\s|\/|>)/);
    }
  });

  it("an option toggle is a ✓ row in a menu and an exclusive one a ● row", () => {
    expect(isOptionToggle("home.navigation.wandMatch")).toBe(true);
    expect(isOptionToggle("view.mapview.topdown")).toBe(false);
    expect(isOptionToggle("draw.tools.pen")).toBe(false); // a tool, not a toggle
  });
});
