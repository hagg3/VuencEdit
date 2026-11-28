import { describe, expect, it } from "vitest";
import { defaultFormat, needsSaveFirst, outputName, saveFilter, saveFirstGate, showsFormatSelect } from "./outputFormat";

describe("output format", () => {
  it("defaults to the container and shows the select only for .emod", () => {
    expect(defaultFormat("emod")).toBe("emod");
    expect(defaultFormat("eden")).toBe("eden");
    expect(showsFormatSelect("emod")).toBe(true);
    expect(showsFormatSelect("eden")).toBe(false);
  });
  it("names the file and picks the filter by format", () => {
    expect(outputName("Home", "expanded", "emod")).toBe("Home_expanded.emod");
    expect(outputName("", "materialized", "eden")).toBe("world_materialized.eden");
    expect(saveFilter("emod").extensions).toEqual(["emod"]);
    expect(saveFilter("eden").extensions).toEqual(["eden"]);
  });
  it("only an .emod world writing .emod, with edits, needs a save", () => {
    expect(needsSaveFirst("emod", "emod", true)).toBe(true);
    expect(needsSaveFirst("emod", "emod", false)).toBe(false);
    expect(needsSaveFirst("emod", "eden", true)).toBe(false);
    expect(needsSaveFirst("eden", "eden", true)).toBe(false);
  });
});

describe("saveFirstGate", () => {
  const mk = (over: Partial<Parameters<typeof saveFirstGate>[0]> & { log?: string[] } = {}) => {
    const log: string[] = over.log ?? [];
    let dirty = true;
    return {
      log,
      opts: {
        container: "emod" as const, format: "emod" as const,
        isDirty: () => dirty,
        ask: async () => { log.push("ask"); return true; },
        save: async () => { log.push("save"); dirty = false; return true; },
        ...over,
      },
    };
  };
  it("passes without asking when clean", async () => {
    const { opts, log } = mk({ isDirty: () => false });
    expect(await saveFirstGate(opts)).toBe(true);
    expect(log).toEqual([]);
  });
  it("passes without asking for .eden output", async () => {
    const { opts, log } = mk({ format: "eden" });
    expect(await saveFirstGate(opts)).toBe(true);
    expect(log).toEqual([]);
  });
  it("asks, saves, then continues", async () => {
    const { opts, log } = mk();
    expect(await saveFirstGate(opts)).toBe(true);
    expect(log).toEqual(["ask", "save"]);
  });
  it("stops on Cancel without saving", async () => {
    const { opts, log } = mk({ ask: async () => false });
    expect(await saveFirstGate(opts)).toBe(false);
    expect(log).toEqual([]);
  });
  it("stops when the save fails or leaves the world dirty", async () => {
    expect(await saveFirstGate(mk({ save: async () => false }).opts)).toBe(false);
    expect(await saveFirstGate(mk({ save: async () => true }).opts)).toBe(false);
  });
});
