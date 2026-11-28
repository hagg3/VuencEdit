// No inline <style>/<script> in index.html: release builds hash it into `style-src`, which
// disables 'unsafe-inline' and blocks every runtime-injected <style> (devCsp: null hides it in dev).
import { describe, expect, it } from "vitest";

const html = Object.values(
  import.meta.glob<string>("../index.html", { query: "?raw", import: "default", eager: true }),
)[0];

describe("index.html", () => {
  it("has no inline <style>", () => {
    expect(html).not.toMatch(/<style[\s>]/i);
  });
  it("has no <script> without src", () => {
    const scripts = html.match(/<script\b[^>]*>/gi) ?? [];
    expect(scripts.length).toBeGreaterThan(0);
    for (const s of scripts) expect(s).toMatch(/\ssrc=/i);
  });
});
