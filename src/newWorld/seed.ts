/**
 * The Classic seed field's rules, ported from Emod's New World screen (`~/emod/Classes/NewWorldMenu.cpp`
 * `nw_reduceSeed` / `seedFromText` / `rollSeed`; generator-plan §5.1), so a seed typed here makes the same
 * world as the same text typed in Eden CE.
 *
 * - Blank (or only spaces/tabs) → 0, meaning "use the rolled seed shown as the placeholder".
 * - Up to 18 ASCII digits → that number; anything else → FNV-1a 32 of its UTF-8 bytes.
 * - Either way reduced into [1, 2²⁴) (the float noise keeps its finest octave below ~2²⁰), never 333333
 *   (the bundled map's seed).
 */

const SEED_LIMIT = 1n << 24n;
/** `DEFAULT_LEVEL_SEED`: the bundled map. A Classic world can never have it. */
export const BUNDLED_MAP_SEED = 333_333;

/** `nw_reduceSeed`: any non-negative integer (as a `bigint`, it may be up to 18 digits) → [1, 2²⁴) \ {333333}. */
export function reduceSeed(v: bigint): number {
  let r = v >= 1n && v < SEED_LIMIT ? v : v % (SEED_LIMIT - 1n) + 1n;
  if (r === BigInt(BUNDLED_MAP_SEED)) r += 1n;
  return Number(r);
}

/** FNV-1a 32 over the UTF-8 bytes of `s` (Emod hashes the field's UTF-8 text). */
export function fnv1a32(s: string): number {
  let h = 2166136261;
  for (const b of new TextEncoder().encode(s)) {
    h ^= b;
    h = Math.imul(h, 16777619) >>> 0;
  }
  return h >>> 0;
}

/** `seedFromText`: the seed the field's text means, or 0 for a blank field. Trims spaces and tabs only. */
export function seedFromText(text: string): number {
  const t = text.replace(/^[ \t]+|[ \t]+$/g, "");
  if (t === "") return 0;
  if (t.length <= 18 && /^[0-9]+$/.test(t)) return reduceSeed(BigInt(t));
  return reduceSeed(BigInt(fnv1a32(t)));
}

/** `rollSeed`: a fresh random seed, reduced like a typed one (Emod: `(arc4random() << 8) ^ arc4random()`). */
export function rollSeed(random: () => number = Math.random): number {
  const r32 = () => BigInt(Math.floor(random() * 2 ** 32) >>> 0);
  return reduceSeed((r32() << 8n) ^ r32());
}

/** The seed a Classic world gets: the typed one, else the rolled placeholder. */
export function effectiveSeed(text: string, rolled: number): number {
  return seedFromText(text) || rolled;
}

/** `s` cut to at most `maxBytes` UTF-8 bytes on a character boundary (Emod's fields cap bytes, not
 *  characters: the seed at 24, the world name at 48). */
export function clampUtf8(s: string, maxBytes: number): string {
  const enc = new TextEncoder();
  if (enc.encode(s).length <= maxBytes) return s;
  let out = "", n = 0;
  for (const ch of s) {
    const b = enc.encode(ch).length;
    if (n + b > maxBytes) break;
    out += ch; n += b;
  }
  return out;
}

/** Emod's seed field length (`kRows` "seed" maxBytes). */
export const SEED_MAX_BYTES = 24;
