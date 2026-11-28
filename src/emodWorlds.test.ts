import { describe, it, expect } from "vitest";
import { emodRowMeta, emodListIsEmpty, sortEmodEntries, type EmodWorldEntry } from "./emodWorlds";

const e = (name: string, modifiedMs: number, extra: Partial<EmodWorldEntry> = {}): EmodWorldEntry =>
  ({ path: `/w/${name}/world.emod`, name, sizeBytes: 3 << 20, modifiedMs, hasPhoto: false, unreadable: false, ...extra });

describe("emod world list helpers", () => {
  it("formats size and age, flagging an unreadable header", () => {
    const now = Date.now(); // timeAgo reads the real clock
    expect(emodRowMeta(e("a", now - 3 * 3600_000), now)).toBe("3.0 MB · 3h ago");
    expect(emodRowMeta(e("a", 0), now)).toBe("3.0 MB · unknown date");
    expect(emodRowMeta(e("a", now, { unreadable: true }), now)).toContain("header unreadable");
  });
  it("treats a missing dir or no entries as the empty state", () => {
    expect(emodListIsEmpty(null)).toBe(true);
    expect(emodListIsEmpty({ dir: "/x", exists: false, entries: [] })).toBe(true);
    expect(emodListIsEmpty({ dir: "/x", exists: true, entries: [] })).toBe(true);
    expect(emodListIsEmpty({ dir: "/x", exists: true, entries: [e("a", 1)] })).toBe(false);
  });
  it("sorts newest first, then by name", () => {
    expect(sortEmodEntries([e("b", 1), e("c", 5), e("a", 1)]).map((x) => x.name)).toEqual(["c", "a", "b"]);
  });
});
