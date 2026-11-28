import { describe, expect, it } from "vitest";
import { cleanWorldName, decodeWorldPreview, fileBytes, formatBytes } from "./spec";

describe("new-world spec helpers", () => {
  it("file size = header + chunks + directory", () => {
    expect(fileBytes({ w: 1, h: 1 }, 64)).toBe(192 + 32_768 + 16);
    expect(fileBytes({ w: 256, h: 256 }, 256)).toBe(192 + 65_536 * (131_072 + 16));
    expect(formatBytes(fileBytes({ w: 8, h: 8 }, 256))).toBe("8 MB");
    expect(formatBytes(fileBytes({ w: 256, h: 256 }, 256))).toBe("8.0 GB");
  });
  it("world names follow rename's rule", () => {
    expect(cleanWorldName("My World's 2")).toBe("My World's 2");
    expect(cleanWorldName("Café/World!")).toBe("CafWorld");
    expect(cleanWorldName("a".repeat(60))).toHaveLength(48);
  });
  it("decodes a preview envelope with its Classic marks", () => {
    const header = new TextEncoder().encode(JSON.stringify({ width: 2, height: 1, step: 4, area: [0, 0, 2, 1], spawn: [1, 0] }));
    const buf = new Uint8Array(4 + header.length + 8);
    new DataView(buf.buffer).setUint32(0, header.length, true);
    buf.set(header, 4);
    buf.fill(7, 4 + header.length);
    const p = decodeWorldPreview(buf);
    expect([p.width, p.height, p.step, p.spawn, p.area]).toEqual([2, 1, 4, [1, 0], [0, 0, 2, 1]]);
    expect(p.pixels.length).toBe(8);
  });
});
