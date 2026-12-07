import { describe, expect, it } from "vitest";
import {
  DEFAULT_SYMMETRY, axisAt, axisGuide, hitAxisHandle, mirrorPoints, snapAxis, symmetryBoxes, symmetryCopies, symmetryLabel,
  symmetryPoints, type SymmetryConfig,
} from "./symmetry";

const cfg = (o: Partial<SymmetryConfig> = {}): SymmetryConfig => ({ ...DEFAULT_SYMMETRY, on: true, cx2: 20, cy2: 20, ...o });
const keys = (pts: { x: number; y: number }[]) => pts.map(p => `${p.x},${p.y}`);
const W = 100, H = 100;

describe("symmetryPoints", () => {
  it("off returns the very same array", () => {
    const pts = [{ x: 3, y: 4 }];
    expect(symmetryPoints(pts, { ...cfg(), on: false }, W, H)).toBe(pts);
    expect(mirrorPoints).toBe(symmetryPoints);
  });

  it("mirror X on an even axis (cx2 even): x -> cx2-1-x", () => {
    expect(keys(symmetryPoints([{ x: 12, y: 5 }], cfg({ cx2: 20 }), W, H))).toEqual(["12,5", "7,5"]);
  });

  it("mirror X on an odd axis (cx2 odd): axis through a cell center", () => {
    expect(keys(symmetryPoints([{ x: 12, y: 5 }], cfg({ cx2: 21 }), W, H))).toEqual(["12,5", "8,5"]);
    expect(keys(symmetryPoints([{ x: 10, y: 5 }], cfg({ cx2: 21 }), W, H))).toEqual(["10,5"]);
  });

  it("mirror Y", () => {
    expect(keys(symmetryPoints([{ x: 5, y: 12 }], cfg({ mirrorX: false, mirrorY: true }), W, H))).toEqual(["5,12", "5,7"]);
  });

  it("X+Y: 4 copies off-axis, 1 on the center cell (odd axis)", () => {
    const c = cfg({ mirrorY: true, cx2: 21, cy2: 21 });
    expect(symmetryPoints([{ x: 12, y: 13 }], c, W, H)).toHaveLength(4);
    expect(symmetryPoints([{ x: 10, y: 10 }], c, W, H)).toHaveLength(1);
    expect(symmetryCopies(c)).toBe(4);
  });

  it("radial 4 is exact: the orbit is closed over 1000 random cells", () => {
    let seed = 7;
    const rnd = () => (seed = (seed * 1103515245 + 12345) & 0x7fffffff) / 0x7fffffff;
    // Same-parity axes only: with mixed parity the centre isn't a lattice symmetry point, so floor can shift a cell.
    for (const [cx2, cy2] of [[100, 100], [101, 101], [100, 98], [99, 101]]) {
      const c = cfg({ mode: "radial", n: 4, cx2, cy2 });
      for (let i = 0; i < 250; i++) {
        const p = { x: Math.floor(rnd() * 90) + 5, y: Math.floor(rnd() * 90) + 5 };
        const out = symmetryPoints([p], c, 400, 400);
        expect(out[0]).toEqual(p);
        for (const q of out) for (const r of symmetryPoints([q], c, 400, 400)) expect(keys(out)).toContain(`${r.x},${r.y}`);
      }
    }
  });

  it("radial 4 rotates (x,y) about an even axis by 90 degrees", () => {
    // centre (10,10); cell (12,10) centre offset (2.5,.5) -> 90deg: (-.5,2.5) -> (9.5,12.5) -> cell (9,12)
    expect(keys(symmetryPoints([{ x: 12, y: 10 }], cfg({ mode: "radial", n: 4 }), W, H))[1]).toBe("9,12");
  });

  it("radial copy counts for a generic far-off cell", () => {
    for (const n of [2, 3, 4, 6, 8] as const) {
      const c = cfg({ mode: "radial", n, cx2: 100, cy2: 100 });
      expect(symmetryCopies(c)).toBe(n);
      const out = symmetryPoints([{ x: 70, y: 53 }], c, 200, 200);
      expect(out.length).toBeLessThanOrEqual(n);
      expect(out.length).toBeGreaterThanOrEqual(n - 1);
    }
  });

  it("radial 4 + mirror = 8 distinct for a generic cell", () => {
    const c = cfg({ mode: "radial", n: 4, radialMirror: true, cx2: 100, cy2: 100 });
    expect(symmetryCopies(c)).toBe(8);
    expect(new Set(keys(symmetryPoints([{ x: 70, y: 53 }], c, 200, 200))).size).toBe(8);
  });

  it("dedups, keeping first-seen order (originals first)", () => {
    const out = symmetryPoints([{ x: 12, y: 5 }, { x: 7, y: 5 }, { x: 13, y: 5 }], cfg({ cx2: 20 }), W, H);
    expect(keys(out)).toEqual(["12,5", "7,5", "13,5", "6,5"]);
  });

  it("clips out-of-world copies at all four edges", () => {
    expect(keys(symmetryPoints([{ x: 5, y: 5 }], cfg({ cx2: 20 }), 8, 8))).toEqual(["5,5"]);
    expect(keys(symmetryPoints([{ x: 15, y: 5 }], cfg({ cx2: 20 }), W, H))).toEqual(["15,5", "4,5"]);
    expect(keys(symmetryPoints([{ x: 15, y: 5 }], cfg({ cx2: 10 }), W, H))).toEqual(["15,5"]);
    const y = cfg({ mirrorX: false, mirrorY: true, cy2: 20 });
    expect(keys(symmetryPoints([{ x: 5, y: 5 }], y, W, 8))).toEqual(["5,5"]);
    expect(keys(symmetryPoints([{ x: 5, y: 15 }], { ...y, cy2: 10 }, W, H))).toEqual(["5,15"]);
  });
});

describe("symmetryCopies", () => {
  it("table", () => {
    expect(symmetryCopies({ ...cfg(), on: false })).toBe(1);
    expect(symmetryCopies(cfg())).toBe(2);
    expect(symmetryCopies(cfg({ mirrorY: true }))).toBe(4);
    expect(symmetryCopies(cfg({ mirrorX: false }))).toBe(1);
    for (const n of [2, 3, 4, 6, 8] as const) {
      expect(symmetryCopies(cfg({ mode: "radial", n }))).toBe(n);
      expect(symmetryCopies(cfg({ mode: "radial", n, radialMirror: true }))).toBe(2 * n);
    }
  });
});

describe("axis placement and guide", () => {
  it("snaps to half-blocks and clamps to the map", () => {
    expect(snapAxis(10.26, 100)).toBe(21);
    expect(snapAxis(10.24, 100)).toBe(20);
    expect(snapAxis(-5, 100)).toBe(0);
    expect(snapAxis(500, 100)).toBe(200);
    expect(axisAt(cfg(), 3.5, 4, 50, 50)).toMatchObject({ cx2: 7, cy2: 8 });
  });

  it("guide: null when off, lines for the active mirror axes, spokes for radial", () => {
    expect(axisGuide({ ...cfg(), on: false }, W, H)).toBeNull();
    expect(axisGuide(cfg(), W, H)!.lines).toEqual([{ x1: 10, y1: 0, x2: 10, y2: H, faint: false }]);
    expect(axisGuide(cfg({ mirrorY: true }), W, H)!.lines).toHaveLength(2);
    const g = axisGuide(cfg({ mode: "radial", n: 6, cx2: 100, cy2: 100 }), W, H)!;
    expect(g.lines).toHaveLength(6);
    expect(g.handle).toEqual({ x: 50, y: 50 });
    for (const l of g.lines) {
      expect(l.x2).toBeGreaterThanOrEqual(-1e-6); expect(l.x2).toBeLessThanOrEqual(W + 1e-6);
      expect(l.y2).toBeGreaterThanOrEqual(-1e-6); expect(l.y2).toBeLessThanOrEqual(H + 1e-6);
    }
  });

  it("hit-tests the handle within 8 CSS px", () => {
    const view = { x: 10, y: 20, scale: 4 };
    const c = cfg({ cx2: 20, cy2: 20 }); // handle at world (10,10) -> screen (50, 60)
    expect(hitAxisHandle(c, 55, 60, view)).toBe(true);
    expect(hitAxisHandle(c, 59, 60, view)).toBe(false);
    expect(hitAxisHandle({ ...c, on: false }, 50, 60, view)).toBe(false);
  });

  it("box outlines for the non-primary copies", () => {
    expect(symmetryBoxes({ x: 12, y: 2 }, { x: 14, y: 4 }, cfg())).toEqual([{ x1: 5, y1: 2, x2: 7, y2: 4 }]);
    expect(symmetryBoxes({ x: 1, y: 1 }, { x: 2, y: 2 }, { ...cfg(), on: false })).toEqual([]);
  });

  it("labels", () => {
    expect(symmetryLabel({ ...cfg(), on: false })).toBe("Mirror");
    expect(symmetryLabel(cfg())).toBe("Sym: X");
    expect(symmetryLabel(cfg({ mirrorY: true }))).toBe("Sym: XY");
    expect(symmetryLabel(cfg({ mode: "radial", n: 8, radialMirror: true }))).toBe("Sym: 8✱");
  });
});
