import { describe, expect, it } from "vitest";
import { fmt, sizeLineText } from "./SizeLine";

describe("SizeLine copy (41.5c)", () => {
  it("reads Needs ≈ size, free", () => {
    expect(sizeLineText({ bytes: 120 * 2 ** 20, free: 40 * 2 ** 30 })).toBe("Needs ≈ 120 MB, 40.0 GB free.");
  });
  it("drops the free part when the volume can't be asked", () => {
    expect(sizeLineText({ bytes: 5 * 2 ** 30, free: null })).toBe("Needs ≈ 5.0 GB.");
  });
  it("never reads 0 MB or 0.0 GB", () => {
    expect(fmt(10)).toBe("1 MB");
    expect(fmt(2 ** 30)).toBe("1.0 GB");
  });
});
