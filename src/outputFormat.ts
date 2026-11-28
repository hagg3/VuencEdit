// Stage 41.7b: the output format of Materialize / Expand, and the save-first gate. Pure, so the
// rules are tested without a dialog. The backend picks its writer from the output file's extension.

export type OutputFormat = "emod" | "eden";

/** An `.emod` world defaults to `.emod` output (written by append); a `.eden` world has no choice. */
export function defaultFormat(container: "eden" | "emod"): OutputFormat {
  return container === "emod" ? "emod" : "eden";
}

/** Only a world opened from an `.emod` gets the Format select. */
export function showsFormatSelect(container: "eden" | "emod"): boolean {
  return container === "emod";
}

/** `<name>_<suffix>.<format>`; `fallback` when the world has no name. */
export function outputName(name: string | null | undefined, suffix: string, format: OutputFormat): string {
  return `${name || "world"}_${suffix}.${format}`;
}

/** The save picker's file filter. */
export function saveFilter(format: OutputFormat): { name: string; extensions: string[] } {
  return format === "emod"
    ? { name: "Eden CE World", extensions: ["emod"] }
    : { name: "Eden World", extensions: ["eden"] };
}

/** The `.emod` writer's source is the user's file on disk, so unsaved edits must be saved first. */
export function needsSaveFirst(container: "eden" | "emod", format: OutputFormat, dirty: boolean): boolean {
  return container === "emod" && format === "emod" && dirty;
}

export const SAVE_FIRST_MESSAGE = "Save your changes first.";

/**
 * The gate before the picker: `true` = go on. Clean (or `.eden` output) passes at once; otherwise ask
 * Save · Cancel (never a discard), run the app's save, and pass only if it left the world clean.
 */
export async function saveFirstGate(opts: {
  container: "eden" | "emod";
  format: OutputFormat;
  isDirty: () => boolean;
  ask: () => Promise<boolean>;
  save: () => Promise<boolean>;
}): Promise<boolean> {
  if (!needsSaveFirst(opts.container, opts.format, opts.isDirty())) return true;
  if (!(await opts.ask())) return false;
  if (!(await opts.save())) return false;
  return !opts.isDirty();
}
