/**
 * The Classic generator's option tables, mirrored from Emod's `~/emod/Classes/ClassicOptions.h` (label,
 * `GENERATOR` record value) and the Classic rows of `NewWorldMenu.cpp`'s `kRows` (titles, defaults). The
 * New World dialog's Classic pane and World Properties' readout (38.5) both read these, so the two can
 * never show different values. `classicOptions.test.ts` pins them to the header.
 */

export interface ClassicOption { label: string; value: number }

/** Scale ×4. Above 1× needs a 256-tall world (Emod hides the row at 64 and writes 4). */
export const CLASSIC_SCALES: readonly ClassicOption[] = [
  { label: "Classic 1x", value: 4 }, { label: "Big 1.5x", value: 6 }, { label: "Large 2x", value: 8 },
  { label: "Huge 3x", value: 12 }, { label: "Extreme 4x", value: 16 },
];
export const CLASSIC_HILLS: readonly ClassicOption[] = [
  { label: "Plains", value: 0 }, { label: "Rolling", value: 1 }, { label: "Classic", value: 2 },
  { label: "Rugged", value: 3 }, { label: "Wild", value: 4 },
];
/** `CLASSIC_CAVES_OFF` / `_2011` / `_DEEP`. */
export const CLASSIC_CAVES: readonly ClassicOption[] = [
  { label: "Off", value: 0 }, { label: "2011", value: 1 }, { label: "Deep", value: 2 },
];
export const CLASSIC_TREES: readonly ClassicOption[] = [
  { label: "None", value: 0 }, { label: "Sparse", value: 1 }, { label: "Classic", value: 2 }, { label: "Dense", value: 3 },
];
/** Emod's `kSizes`. VuencEdit offers Extended only (owner, 2026-11-22), so new worlds write `size` 0;
 *  the table is here for World Properties' readout of worlds made in Eden CE. */
export const CLASSIC_SIZES: readonly ClassicOption[] = [
  { label: "Extended", value: 0 }, { label: "2880 square", value: 1 },
];

/** Emod's `kHeights`: New Dawn 256 first (the default). */
export const WORLD_HEIGHTS: readonly ClassicOption[] = [
  { label: "New Dawn 256", value: 256 }, { label: "Original 64", value: 64 },
];

/** The Classic settings a new world is made with (the `GENERATOR` record's user-facing fields). */
export interface ClassicSettings {
  scale4: number;
  hilliness: number;
  caves: number;
  trees: number;
  flowers: boolean;
  clouds: boolean;
}

/** `kRows` defaults: Classic 1×, Classic hills, caves Off, Classic trees, flowers and clouds on. */
export const CLASSIC_DEFAULTS: ClassicSettings = {
  scale4: 4, hilliness: 2, caves: 0, trees: 2, flowers: true, clouds: true,
};

/** `classic_option_index`: the option whose value is `v`, else the first. */
export function optionLabel(opts: readonly ClassicOption[], v: number): string {
  return (opts.find(o => o.value === v) ?? opts[0]).label;
}
