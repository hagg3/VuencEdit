// Serialised "move selection contents" queue shared by the arrow-key nudge and the 3D gizmo.
//
// Held arrow keys fire faster than a move round-trip, so extra requests while one is in flight
// are coalesced into one pending delta and applied against the *current* selection once the
// in-flight move finishes. The bounds must be committed synchronously (`commit` writes the
// refs) before the loop reads them again: a React effect only refreshes them after commit,
// which does not happen inside an async continuation, so the next batch would move the old box.

export interface MoveBounds { x1: number; y1: number; x2: number; y2: number }
export interface MoveState { bounds: MoveBounds; zMin: number; zMax: number }
export interface MoveDelta { dx: number; dy: number; dz: number }

/** The world's extent in blocks: x/y in `0..=maxX/maxY`, z in `0..=maxZ`. */
export interface MoveLimits { maxX: number; maxY: number; maxZ: number }

/** Clamp `d` so the moved box stays inside the world (x/y/z), so a move never pushes contents past
 *  an edge or the height limit (the backend would clip and warn). Applied after coalescing, against
 *  the *current* box. */
export function clampMoveDelta(s: MoveState, d: MoveDelta, l: MoveLimits): MoveDelta {
  const b = s.bounds;
  const clamp = (v: number, lo: number, hi: number) => Math.max(lo, Math.min(hi, v));
  return {
    dx: clamp(d.dx, -b.x1, l.maxX - b.x2),
    dy: clamp(d.dy, -b.y1, l.maxY - b.y2),
    dz: clamp(d.dz, -s.zMin, l.maxZ - s.zMax),
  };
}

export function createSelectionMover(opts: {
  /** Live selection, or null when there is none. */
  read: () => MoveState | null;
  /** Run the backend move for `state` shifted by `d`. Never throws (App's `runEdit` reports its own
   *  errors): `true` = the move applied, `false` = refused, failed or dropped (45.3). */
  move: (state: MoveState, d: MoveDelta) => Promise<boolean>;
  /** The world's extent, or null when unknown (no clamp). When given, each batch is clamped to it
   *  after coalescing; a batch that clamps to nothing is skipped. */
  limits?: () => MoveLimits | null;
  /** Record the post-move selection; runs only when `move` returned true. Must update the refs
   *  synchronously. */
  commit: (next: MoveState) => void;
}): (d: MoveDelta) => Promise<void> {
  let busy = false;
  let pending: MoveDelta | null = null;
  return async (d0) => {
    if (busy) {
      pending = {
        dx: (pending?.dx ?? 0) + d0.dx,
        dy: (pending?.dy ?? 0) + d0.dy,
        dz: (pending?.dz ?? 0) + d0.dz,
      };
      return;
    }
    busy = true;
    try {
      let d = d0;
      for (;;) {
        const cur = opts.read();
        if (!cur) break;
        const lim = opts.limits?.();
        if (lim) d = clampMoveDelta(cur, d, lim);
        if ((d.dx || d.dy || d.dz) && await opts.move(cur, d)) {
          const b = cur.bounds;
          opts.commit({
            bounds: { x1: b.x1 + d.dx, y1: b.y1 + d.dy, x2: b.x2 + d.dx, y2: b.y2 + d.dy },
            zMin: cur.zMin + d.dz,
            zMax: cur.zMax + d.dz,
          });
        }
        if (!pending) break;
        d = pending;
        pending = null;
      }
    } finally {
      busy = false;
      pending = null;
    }
  };
}
