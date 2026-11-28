import { describe, expect, it } from "vitest";
import { clampUtf8, effectiveSeed, fnv1a32, reduceSeed, rollSeed, seedFromText } from "./seed";

// Vectors from Emod's rules (`NewWorldMenu.cpp` nw_reduceSeed / seedFromText; generator-plan §5.1).
describe("seedFromText", () => {
  it("blank means the rolled seed", () => {
    expect(seedFromText("")).toBe(0);
    expect(seedFromText(" \t ")).toBe(0);
    expect(effectiveSeed("", 777)).toBe(777);
    expect(effectiveSeed("12", 777)).toBe(12);
  });
  it("digits are the number, reduced into [1, 2^24) and never 333333", () => {
    expect(seedFromText("12345")).toBe(12345);
    expect(seedFromText("0")).toBe(1);
    expect(seedFromText("333333")).toBe(333334);
    expect(seedFromText("16777215")).toBe(16777215);
    expect(seedFromText("16777216")).toBe(2);
    expect(seedFromText("999999999999999999")).toBe(1753480); // 18 digits: still a number
    expect(seedFromText("  42 ")).toBe(42);
    expect(seedFromText("\t42\t")).toBe(42);
  });
  it("anything else is FNV-1a 32 of the UTF-8 text", () => {
    expect(fnv1a32("hello")).toBe(0x4f9f2cab);
    expect(seedFromText("hello")).toBe(10431739);
    expect(seedFromText("1234567890123456789")).toBe(9113573); // 19 digits: hashed
    expect(seedFromText("héllo")).toBe(10782091);
    expect(seedFromText("-5")).toBe(reduceSeed(BigInt(fnv1a32("-5"))));
    expect(seedFromText(" hello ")).toBe(seedFromText("hello")); // trimmed first
  });
  it("rolled seeds are always valid", () => {
    for (const r of [0, 0.25, 0.999999, 1 - 1e-12]) {
      const s = rollSeed(() => r);
      expect(s).toBeGreaterThanOrEqual(1);
      expect(s).toBeLessThan(1 << 24);
      expect(s).not.toBe(333333);
    }
  });
});

describe("clampUtf8", () => {
  it("caps bytes on a character boundary", () => {
    expect(clampUtf8("abc", 48)).toBe("abc");
    expect(clampUtf8("é".repeat(30), 48)).toBe("é".repeat(24));
    expect(clampUtf8("aé", 2)).toBe("a");
  });
});
