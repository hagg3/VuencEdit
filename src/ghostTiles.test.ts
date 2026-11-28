import { describe, expect, it } from "vitest";
import { ghostTileWindow, GHOST_RING_REACH } from "./ghostTiles";

describe("ghostTileWindow", () => {
  it("reaches negative tile indices left of and above the world", () => {
    const w = ghostTileWindow(-100, -100, 300, 300, 1000, 1000, 512, 0);
    expect(w.tx0).toBe(-1);
    expect(w.ty0).toBe(-1);
    expect(w.tx1).toBe(1);
  });
  it("clips to the world grown by the ring's reach", () => {
    const w = ghostTileWindow(-5000, -5000, 9000, 9000, 1000, 1000, 512, 0);
    expect(w.tx0).toBe(Math.floor(-GHOST_RING_REACH / 512));
    expect(w.tx1).toBe(Math.ceil((1000 + GHOST_RING_REACH) / 512));
  });
  it("is empty when the view is entirely beyond the ring", () => {
    const w = ghostTileWindow(-4000, 0, -1000, 500, 1000, 1000, 512, 1);
    expect(w.tx1).toBeLessThanOrEqual(w.tx0);
  });
  it("adds the prefetch buffer but never past the ring box", () => {
    const w = ghostTileWindow(400, 400, 600, 600, 1000, 1000, 512, 1);
    expect(w).toEqual({ tx0: -1, ty0: -1, tx1: 3, ty1: 3 });
  });
});
