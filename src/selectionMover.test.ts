import { describe, it, expect } from "vitest";
import { clampMoveDelta, createSelectionMover, type MoveState } from "./selectionMover";

describe("createSelectionMover", () => {
  it("applies queued nudges against the already-moved box", async () => {
    let state: MoveState | null = { bounds: { x1: 10, y1: 0, x2: 19, y2: 0 }, zMin: 0, zMax: 5 };
    const seen: number[] = [];
    const resolvers: (() => void)[] = [];
    const run = createSelectionMover({
      read: () => state,
      move: (s) => new Promise<boolean>((r) => { seen.push(s.bounds.x1); resolvers.push(() => r(true)); }),
      commit: (n) => { state = n; },
    });
    const first = run({ dx: 1, dy: 0, dz: 0 });
    void run({ dx: 1, dy: 0, dz: 0 });
    void run({ dx: 1, dy: 0, dz: 0 });
    resolvers[0]();
    await new Promise((r) => setTimeout(r, 0));
    resolvers[1]();
    await first;
    expect(seen).toEqual([10, 11]); // second batch (dx=2) starts from the moved box
    expect(state!.bounds).toEqual({ x1: 13, y1: 0, x2: 22, y2: 0 });
  });

  it("shifts z with dz and recovers after a refused move", async () => {
    let state: MoveState | null = { bounds: { x1: 0, y1: 0, x2: 1, y2: 1 }, zMin: 2, zMax: 4 };
    let fail = true;
    const run = createSelectionMover({
      read: () => state,
      move: async () => { if (fail) { fail = false; return false; } return true; },
      commit: (n) => { state = n; },
    });
    await run({ dx: 0, dy: 0, dz: 1 });
    expect(state!.zMin).toBe(2);
    await run({ dx: 0, dy: 0, dz: 1 });
    expect(state!.zMin).toBe(3);
    expect(state!.zMax).toBe(5);
  });

  // 45.3: a move that returns false (a load/save running, another world's reply, an error) skips
  // `commit`, and the queued batch still runs against the unmoved box, then the queue drains.
  it("skips commit on a false move and drains the queue", async () => {
    let state: MoveState | null = { bounds: { x1: 0, y1: 0, x2: 1, y2: 1 }, zMin: 0, zMax: 0 };
    const seen: number[] = [];
    const resolvers: ((ok: boolean) => void)[] = [];
    let commits = 0;
    const run = createSelectionMover({
      read: () => state,
      move: (s) => new Promise<boolean>((r) => { seen.push(s.bounds.x1); resolvers.push(r); }),
      commit: (n) => { commits++; state = n; },
    });
    const first = run({ dx: 1, dy: 0, dz: 0 });
    void run({ dx: 2, dy: 0, dz: 0 });
    resolvers[0](false);
    await new Promise((r) => setTimeout(r, 0));
    resolvers[1](false);
    await first;
    expect(seen).toEqual([0, 0]);
    expect(commits).toBe(0);
    expect(state!.bounds.x1).toBe(0);
    // Drained: a fresh request starts a new loop rather than queueing behind a stuck one.
    const again = run({ dx: 1, dy: 0, dz: 0 });
    resolvers[2](true);
    await again;
    expect(state!.bounds.x1).toBe(1);
  });

  it("clamps a coalesced batch to the world and skips a move that clamps to nothing", async () => {
    let state: MoveState | null = { bounds: { x1: 10, y1: 0, x2: 19, y2: 0 }, zMin: 0, zMax: 5 };
    const sent: number[] = [];
    const resolvers: (() => void)[] = [];
    const run = createSelectionMover({
      read: () => state,
      limits: () => ({ maxX: 21, maxY: 9, maxZ: 7 }),
      move: (_s, d) => new Promise<boolean>((r) => { sent.push(d.dx); resolvers.push(() => r(true)); }),
      commit: (n) => { state = n; },
    });
    const first = run({ dx: 1, dy: 0, dz: 0 });
    void run({ dx: 5, dy: 0, dz: 0 });
    void run({ dx: 5, dy: 0, dz: 0 });
    resolvers[0]();
    await new Promise((r) => setTimeout(r, 0));
    resolvers[1]();
    await first;
    expect(sent).toEqual([1, 1]); // the coalesced +10 is clamped to the 1 column left
    expect(state!.bounds.x2).toBe(21);
    await run({ dx: 3, dy: 0, dz: 0 }); // already at the east edge: nothing to send
    expect(sent).toEqual([1, 1]);
  });
});

describe("clampMoveDelta", () => {
  const s: MoveState = { bounds: { x1: 2, y1: 3, x2: 5, y2: 6 }, zMin: 10, zMax: 12 };
  const l = { maxX: 100, maxY: 100, maxZ: 63 };
  it("passes an in-range delta through", () => {
    expect(clampMoveDelta(s, { dx: 4, dy: -3, dz: 5 }, l)).toEqual({ dx: 4, dy: -3, dz: 5 });
  });
  it("stops at every edge, and at 0 / maxZ", () => {
    expect(clampMoveDelta(s, { dx: -9, dy: -9, dz: -99 }, l)).toEqual({ dx: -2, dy: -3, dz: -10 });
    expect(clampMoveDelta(s, { dx: 999, dy: 999, dz: 999 }, l)).toEqual({ dx: 95, dy: 94, dz: 51 });
  });
});
