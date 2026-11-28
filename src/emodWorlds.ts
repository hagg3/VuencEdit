/** Pure helpers for the Emod world list (37.10). The IPC shape mirrors `emod_worlds.rs`. */
import { fmtBytes } from "./formatBytes";
import { timeAgo } from "./useRecentWorlds";

export interface EmodWorldEntry {
  path: string;
  name: string;
  sizeBytes: number;
  modifiedMs: number;
  hasPhoto: boolean;
  /** The header probe found no readable world header; `name` is the folder id / file stem. */
  unreadable: boolean;
}

export interface EmodWorldList {
  dir: string;
  exists: boolean;
  entries: EmodWorldEntry[];
}

export const EMOD_SITE_URL = "https://hagg3.github.io/edencom/";

/** "12.3 MB · 3d ago" (an unreadable header adds a warning). */
export function emodRowMeta(e: EmodWorldEntry, now = Date.now()): string {
  const parts = [fmtBytes(e.sizeBytes)];
  parts.push(e.modifiedMs > 0 ? timeAgo(Math.min(e.modifiedMs, now)) : "unknown date");
  if (e.unreadable) parts.push("header unreadable");
  return parts.join(" · ");
}

/** The empty state (no folder, or nothing in it) versus a real list. */
export function emodListIsEmpty(l: EmodWorldList | null): boolean {
  return !l || !l.exists || l.entries.length === 0;
}

/** Newest first, name as the tiebreak — the backend already sorts, this keeps the UI order stable
 *  if a caller ever merges lists. */
export function sortEmodEntries(es: readonly EmodWorldEntry[]): EmodWorldEntry[] {
  return [...es].sort((a, b) => b.modifiedMs - a.modifiedMs || a.name.localeCompare(b.name));
}
