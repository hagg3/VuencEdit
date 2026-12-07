import { describe, it, expect } from "vitest";
import { WORLD_CHANGED } from "./types";

/**
 * 45.3 (world-identity plan §4): every EditResult command goes through App's `runEdit`, which is
 * the only caller of `applyEditResult` (the epoch check lives there), and the TS `WORLD_CHANGED`
 * matches the backend's refusal string. Source scans, the `dialogs.test.ts` glob idiom.
 */
const appSrc = Object.values(
  import.meta.glob<string>("./App.tsx", { query: "?raw", import: "default", eager: true }),
)[0];
const libRs = Object.values(
  import.meta.glob<string>("../src-tauri/src/lib.rs", { query: "?raw", import: "default", eager: true }),
)[0];

/** The EditResult commands App calls (plan §4's 27 sites). */
const EDIT_COMMANDS = [
  "generate_trees", "extrude_selection", "simulate_flow", "pool_fill", "generate_wavy_surface",
  "move_selection", "paste_terrain", "paste_at", "sculpt_terrain", "fill_surface", "paint_blocks",
  "scatter_paste", "array_paste", "flood_fill_3d", "fill_connected_face", "undo_edit", "redo_edit",
  "replace_blocks", "delete_blocks", "reset_land", "gradient_fill",
];
/** App's binary invokes that aren't EditResults. A new one is either added here or is an edit. */
const NON_EDIT_BINARY = ["get_selection_mask", "render_clipboard_preview", "load_texture_pack", "load_default_texture_pack"];

describe("edit replies (45.3)", () => {
  it("world_changed_matches_rust", () => {
    const m = libRs.match(/pub\(crate\) const WORLD_CHANGED: &str = "([^"]*)";/);
    expect(m, "WORLD_CHANGED const not found in lib.rs").not.toBeNull();
    expect(WORLD_CHANGED).toBe(m![1]);
  });

  it("edit_replies_go_through_runEdit", () => {
    // One call outside the definition: runEdit's.
    expect(appSrc.match(/applyEditResult\(/g)).toHaveLength(1);
    expect(appSrc).toMatch(/const applyEditResult = useCallback\(/);
    // No EditResult command is invoked bare; each is reached through runEdit.
    const bare = [...appSrc.matchAll(/invoke<ArrayBuffer>\("(\w+)"/g)].map(m => m[1]);
    expect(bare.filter(c => !NON_EDIT_BINARY.includes(c))).toEqual([]);
    for (const c of EDIT_COMMANDS) expect(appSrc, c).toContain(`runEdit("${c}"`);
    // runEdit's own invoke takes a variable command, so it's the one non-literal binary invoke.
    expect(appSrc.match(/invoke<ArrayBuffer>\((?!")/g)).toHaveLength(1);
  });
});
