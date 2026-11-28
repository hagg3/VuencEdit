import { describe, expect, it } from "vitest";
import { clampGrow, defaultShape, fmtCount, toShape } from "./expandShape";

describe("expand shape", () => {
  it("defaults to Preview for a seeded world, Square for a template or seed-0 world", () => {
    expect(defaultShape("classic", false)).toBe("preview");
    expect(defaultShape("unseeded", false)).toBe("square");
    expect(defaultShape("unseeded", true)).toBe("preview");
    expect(defaultShape(null, false)).toBe("square");
    expect(defaultShape("refused", false)).toBe("square");
  });
  it("clamps N to 1-32", () => {
    expect(clampGrow(0)).toBe(1);
    expect(clampGrow(99)).toBe(32);
    expect(clampGrow(7.4)).toBe(7);
    expect(clampGrow(NaN)).toBe(16);
  });
  it("builds the backend shape", () => {
    expect(toShape("grow", 40)).toEqual({ kind: "grow", n: 32 });
    expect(toShape("holes", 16)).toEqual({ kind: "holes" });
  });
  it("formats counts compactly", () => {
    expect(fmtCount(0)).toBe("0");
    expect(fmtCount(842)).toBe("842");
    expect(fmtCount(1234)).toBe("1.2k");
    expect(fmtCount(165698)).toBe("166k");
    expect(fmtCount(2_400_000)).toBe("2.4M");
  });
});
