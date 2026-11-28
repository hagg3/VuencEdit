import { describe, expect, it } from "vitest";
import {
  CLASSIC_CAVES, CLASSIC_DEFAULTS, CLASSIC_HILLS, CLASSIC_SCALES, CLASSIC_SIZES, CLASSIC_TREES, WORLD_HEIGHTS, optionLabel,
} from "./classicOptions";

const pairs = (o: readonly { label: string; value: number }[]) => o.map(x => [x.label, x.value]);

// Pinned to `~/emod/Classes/ClassicOptions.h` and `NewWorldMenu.cpp` kRows/kHeights (2026-11-22).
describe("Classic option tables = Emod's ClassicOptions.h", () => {
  it("labels and record values", () => {
    expect(pairs(CLASSIC_SCALES)).toEqual([["Classic 1x", 4], ["Big 1.5x", 6], ["Large 2x", 8], ["Huge 3x", 12], ["Extreme 4x", 16]]);
    expect(pairs(CLASSIC_HILLS)).toEqual([["Plains", 0], ["Rolling", 1], ["Classic", 2], ["Rugged", 3], ["Wild", 4]]);
    expect(pairs(CLASSIC_CAVES)).toEqual([["Off", 0], ["2011", 1], ["Deep", 2]]);
    expect(pairs(CLASSIC_TREES)).toEqual([["None", 0], ["Sparse", 1], ["Classic", 2], ["Dense", 3]]);
    expect(pairs(CLASSIC_SIZES)).toEqual([["Extended", 0], ["2880 square", 1]]);
    expect(pairs(WORLD_HEIGHTS)).toEqual([["New Dawn 256", 256], ["Original 64", 64]]);
  });
  it("defaults = kRows' and classic_default_params'", () => {
    expect(CLASSIC_DEFAULTS).toEqual({ scale4: 4, hilliness: 2, caves: 0, trees: 2, flowers: true, clouds: true });
  });
  it("optionLabel falls back to the first option", () => {
    expect(optionLabel(CLASSIC_CAVES, 2)).toBe("Deep");
    expect(optionLabel(CLASSIC_CAVES, 9)).toBe("Off");
  });
});
