import { describe, expect, it } from "vitest";
import { destroyWindowAndQuit } from "./quitWindow";

describe("destroyWindowAndQuit (37.P5a)", () => {
  it("disarms the quit guard before destroying the window", async () => {
    const calls: string[] = [];
    await destroyWindowAndQuit(
      { destroy: async () => { calls.push("destroy"); } },
      async (armed) => { calls.push(`guard:${armed}`); },
    );
    expect(calls).toEqual(["guard:false", "destroy"]);
  });
  it("still destroys if disarming fails", async () => {
    let destroyed = false;
    await destroyWindowAndQuit(
      { destroy: async () => { destroyed = true; } },
      async () => { throw new Error("ipc down"); },
    );
    expect(destroyed).toBe(true);
  });
  it("re-arms the guard if destroy fails", async () => {
    const calls: string[] = [];
    await expect(destroyWindowAndQuit(
      { destroy: async () => { throw new Error("nope"); } },
      async (armed) => { calls.push(`guard:${armed}`); },
    )).rejects.toThrow("nope");
    expect(calls).toEqual(["guard:false", "guard:true"]);
  });
});
