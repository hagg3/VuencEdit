import { describe, it, expect } from "vitest";
import { blockGridAlpha, gridLines, hoverCellRect, crosshairBands, MAX_GRID_LINES, type GridView } from "./mapGrid";

const view = (o: Partial<GridView> = {}): GridView => ({ x: 0, y: 0, scale: 10, dpr: 1, cw: 200, ch: 100, ...o });

describe("blockGridAlpha", () => {
  it("is 0 at/below 6, 1 at/above 10, monotone between", () => {
    expect(blockGridAlpha(1)).toBe(0);
    expect(blockGridAlpha(6)).toBe(0);
    expect(blockGridAlpha(10)).toBe(1);
    expect(blockGridAlpha(32)).toBe(1);
    let last = 0;
    for (let s = 6; s <= 10; s += 0.25) { const a = blockGridAlpha(s); expect(a).toBeGreaterThanOrEqual(last); last = a; }
    expect(blockGridAlpha(8)).toBeCloseTo(0.5);
  });
});

describe("gridLines", () => {
  it("lists the visible block lines with first/last positions (scale 10, DPR 1)", () => {
    const r = gridLines(view(), 1000, 1000, { block: true, chunk: false });
    expect(r.block!.xs.length).toBe(21);          // 0…200 px → blocks 0…20
    expect(r.block!.xs[0]).toBe(0.5);
    expect(r.block!.xs[r.block!.xs.length - 1]).toBe(200.5);
    expect(r.block!.ys.length).toBe(11);
    expect(r.block!.alpha).toBe(1);
  });
  it("handles fractional scale and offset", () => {
    const r = gridLines(view({ x: -13.3, scale: 8.7 }), 1000, 1000, { block: true, chunk: false });
    expect(r.block!.xs[0]).toBe(Math.round(2 * 8.7 - 13.3) + 0.5); // first visible block is x=2 (visX1 = 1.53)
    expect(r.block!.alpha).toBeCloseTo(blockGridAlpha(8.7));
  });
  it("keeps constant device-pixel spacing at DPR 1, 1.5 and 2", () => {
    for (const dpr of [1, 1.5, 2]) {
      const r = gridLines(view({ dpr, scale: 8 }), 1000, 1000, { block: true, chunk: false });
      const dev = r.block!.xs.map(x => Math.round(x * dpr - 0.5));
      expect(new Set(dev.slice(1).map((d, i) => d - dev[i])).size).toBe(1);
      for (const x of r.block!.xs) expect((x * dpr) % 1).toBeCloseTo(0.5);
    }
  });
  it("clips to the map rect when the map is smaller than the viewport", () => {
    const r = gridLines(view({ x: 20, y: 10 }), 5, 4, { block: true, chunk: false });
    expect(r.clip).toEqual({ left: 20, top: 10, right: 70, bottom: 50 });
    expect(r.block!.xs.length).toBe(6);
    expect(r.block!.ys.length).toBe(5);
  });
  it("block pass omits multiples of 16 while the chunk grid is on, keeps them when off", () => {
    const v = view({ cw: 400, ch: 400 });
    const on = gridLines(v, 1000, 1000, { block: true, chunk: true });
    const off = gridLines(v, 1000, 1000, { block: true, chunk: false });
    expect(on.block!.xs).not.toContain(160.5);
    expect(off.block!.xs).toContain(160.5);
    expect(on.chunk!.xs).toEqual([0.5, 160.5, 320.5]);
    expect(on.chunk!.alpha).toBe(1);
  });
  it("block pass is null under the fade threshold; chunk pass needs scale ≥ 4", () => {
    expect(gridLines(view({ scale: 6 }), 1000, 1000, { block: true, chunk: false }).block).toBeNull();
    expect(gridLines(view({ scale: 3 }), 1000, 1000, { block: false, chunk: true }).chunk).toBeNull();
    expect(gridLines(view({ scale: 4, cw: 400 }), 1000, 1000, { block: false, chunk: true }).chunk).not.toBeNull();
  });
  it("returns null for a pass over the line cap", () => {
    const big = gridLines(view({ cw: 100000, ch: 100000, scale: 10 }), 1e6, 1e6, { block: true, chunk: false });
    expect(MAX_GRID_LINES).toBe(4000);
    expect(big.block).toBeNull();
  });
});

describe("hoverCellRect / crosshairBands (42.2)", () => {
  const v = { x: 10.3, y: 5.7, scale: 7.4, dpr: 2, cw: 400, ch: 300 };
  it("snaps edges to device pixels and width = round(scale) on average", () => {
    const r = hoverCellRect(v, { x: 3, y: 2 }, 100, 100)!;
    expect(r.x * 2).toBeCloseTo(Math.round(r.x * 2));
    expect((r.x + r.w) * 2).toBeCloseTo(Math.round((r.x + r.w) * 2));
    expect(Math.abs(r.w - 7.4)).toBeLessThanOrEqual(0.5);
  });
  it("adjacent cells share an edge", () => {
    const a = hoverCellRect(v, { x: 3, y: 2 }, 100, 100)!, b = hoverCellRect(v, { x: 4, y: 2 }, 100, 100)!;
    expect(a.x + a.w).toBeCloseTo(b.x);
  });
  it("is null outside the map", () => {
    expect(hoverCellRect(v, { x: -1, y: 0 }, 100, 100)).toBeNull();
    expect(hoverCellRect(v, { x: 100, y: 0 }, 100, 100)).toBeNull();
    expect(crosshairBands(v, { x: 0, y: 100 }, 100, 100)).toEqual([]);
  });
  it("crosshair bands are clipped to the map", () => {
    const [row, col] = crosshairBands({ ...v, cw: 2000, ch: 2000 }, { x: 3, y: 2 }, 20, 10);
    expect(row.x).toBeCloseTo(10.3);
    expect(row.x + row.w).toBeCloseTo(20 * 7.4 + 10.3);
    expect(col.y).toBeCloseTo(5.7);
    expect(col.y + col.h).toBeCloseTo(10 * 7.4 + 5.7);
  });
});
