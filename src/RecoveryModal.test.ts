import { describe, expect, it } from "vitest";
import { recoveryBasePath, recoveryStatus } from "./RecoveryModal";
import type { AutosaveInfo } from "./types";

const base: AutosaveInfo = { world_name: "w", source_path: "/w/world.emod", timestamp: 0, format: 2, base_id: [] };
const user = { file: { path: "/w/world.emod" }, committed_len: 1, commit_offset: 0, commit_crc: 0, commit_seq: 1 };
const session = { file: "/app/vuencedit_1_2.session.emod", len: 10, user };

describe("RecoveryModal status (Stage 37.N4b)", () => {
  it("recovers a format-3 autosave as a copy when its .emod changed", () => {
    expect(recoveryStatus({ ...base, format: 3, session, base_status: "changed" })).toBe("copy");
    expect(recoveryStatus({ ...base, format: 3, session, base_status: "copy" })).toBe("copy");
    expect(recoveryStatus({ ...base, format: 3, session, base_status: "missing" })).toBe("missing");
    expect(recoveryStatus({ ...base, format: 3, session, base_status: "ok" })).toBe("ok");
  });

  it("keeps format 2's meaning: a changed base no longer applies", () => {
    expect(recoveryStatus({ ...base, base: { kind: "emod", ...user }, base_status: "changed" })).toBe("changed");
    expect(recoveryStatus({ ...base, base: { kind: "clone" } })).toBe("ok");
  });

  it("names the .emod a session autosave builds on", () => {
    expect(recoveryBasePath({ ...base, format: 3, session })).toBe("/w/world.emod");
    expect(recoveryBasePath({ ...base, format: 3, session: { ...session, user: null } })).toBeNull();
    expect(recoveryBasePath({ ...base, base: { kind: "emod", ...user } })).toBe("/w/world.emod");
  });
});
