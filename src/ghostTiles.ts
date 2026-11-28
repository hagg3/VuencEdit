/** Ghost layer (Stage 40.2): the tile window of the "Generated Land" preview.
 *
 *  Unlike the world's own tiles, ghost tiles may sit **outside** the world: the ring of missing
 *  land reaches up to 8 chunks (128 blocks) past the saved land, so tile indices can be negative
 *  and run past the world's far edge. The backend clamps each request to the ring's box and answers
 *  a 1×1 transparent patch when there is nothing, so this window only has to be a safe superset. */

/** Farthest the ring reaches beyond the world's bounds, in blocks (8 chunks). */
export const GHOST_RING_REACH = 8 * 16;

export interface TileWindow { tx0: number; ty0: number; tx1: number; ty1: number }

/** Tile indices (half-open `[tx0, tx1)`) covering the visible rect (world blocks) ∩ the world box
 *  grown by the ring's reach, plus `buffer` tiles of prefetch, for tiles `span` blocks wide. May be
 *  empty (`tx1 <= tx0`) when the view is entirely beyond the ring. */
export function ghostTileWindow(
  visX1: number, visY1: number, visX2: number, visY2: number,
  mapW: number, mapH: number, span: number, buffer: number,
): TileWindow {
  const lo = (v: number) => Math.floor(v / span);
  const hi = (v: number) => Math.ceil(v / span);
  const ax1 = Math.max(visX1, -GHOST_RING_REACH), ay1 = Math.max(visY1, -GHOST_RING_REACH);
  const ax2 = Math.min(visX2, mapW + GHOST_RING_REACH), ay2 = Math.min(visY2, mapH + GHOST_RING_REACH);
  if (ax2 <= ax1 || ay2 <= ay1) return { tx0: 0, ty0: 0, tx1: 0, ty1: 0 };
  const tx0 = Math.max(lo(ax1) - buffer, lo(-GHOST_RING_REACH));
  const ty0 = Math.max(lo(ay1) - buffer, lo(-GHOST_RING_REACH));
  const tx1 = Math.min(hi(ax2) + buffer, hi(mapW + GHOST_RING_REACH));
  const ty1 = Math.min(hi(ay2) + buffer, hi(mapH + GHOST_RING_REACH));
  return { tx0, ty0, tx1, ty1 };
}
