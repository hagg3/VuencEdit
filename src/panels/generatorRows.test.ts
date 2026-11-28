import { describe, expect, it } from "vitest";
import { generatorRows } from "./WorldInfoPanel";

const classic = { kind: "classic", source: "mirror", seed: 12345, scale4: 8, hilliness: 2, caves: 2, trees: 2,
  flowers: 1, clouds: 0, size: 0, profile: 0, flags: 0 } as const;

describe("generatorRows (38.5)", () => {
  it("labels seed 0 flat and 333333 the bundled map", () => {
    expect(generatorRows({ kind: "none" }, 0)).toMatchObject({ type: "Flat", seed: "none" });
    expect(generatorRows({ kind: "none" }, 333333).type).toBe("Bundled map");
  });
  it("reads Classic settings through the shared option tables", () => {
    const r = generatorRows(classic, 12345);
    expect(r.type).toBe("Classic");
    expect(r.seed).toContain("12345");
    expect(r.classic).toContainEqual(["Scale", "Large 2x"]);
    expect(r.classic).toContainEqual(["Caves", "Deep"]);
    expect(r.classic).toContainEqual(["Clouds", "Off"]);
  });
  it("shows legacy worlds as 1.x with detected caves", () => {
    const r = generatorRows({ ...classic, source: "legacy", flags: 1 }, 5);
    expect(r.type).toBe("Classic (1.x)");
    expect(r.classic).toContainEqual(["Caves", "Detected"]);
  });
  it("flags an unusable record", () => {
    expect(generatorRows({ kind: "void", generator: 2, revision: 1 }, 7).type).toBe("Unknown generator");
  });
});
