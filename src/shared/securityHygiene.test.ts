import { describe, expect, it } from "vitest";
import indexHtml from "../../index.html?raw";
import tauriConfRaw from "../../src-tauri/tauri.conf.json?raw";
import capabilitiesRaw from "../../src-tauri/capabilities/default.json?raw";
import { buildReviewDemo } from "../features/review/reviewDemoData";

describe("security hygiene", () => {
  it("index.html has no external Google Fonts or inline scripts", () => {
    expect(indexHtml).not.toMatch(/fonts\.googleapis\.com/i);
    expect(indexHtml).not.toMatch(/fonts\.gstatic\.com/i);
    const scripts = [
      ...indexHtml.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script>/gi),
    ];
    expect(scripts.length).toBeGreaterThan(0);
    for (const [, attrs, body] of scripts) {
      expect(attrs).toMatch(/\bsrc=/i);
      expect(body.trim()).toBe("");
    }
  });

  it("tauri.conf.json configures a strict non-null offline CSP", () => {
    const conf = JSON.parse(tauriConfRaw);
    const csp: string = conf?.app?.security?.csp;
    expect(typeof csp).toBe("string");
    expect(csp).toContain("default-src 'self'");
    expect(csp).toContain("script-src 'self'");
    expect(csp).not.toContain("unsafe-inline");
    expect(csp).not.toContain("unsafe-eval");
  });

  it("capabilities/default.json does not grant opener permissions", () => {
    const cap = JSON.parse(capabilitiesRaw);
    const perms: string[] = cap?.permissions ?? [];
    expect(perms.some((p) => p.includes("opener"))).toBe(false);
  });

  it("demo fixtures do not embed personal user profile paths", () => {
    const { result } = buildReviewDemo();
    expect(result.thisPc).not.toMatch(/\/Users\/naveen/i);
    expect(result.broughtOver).not.toMatch(/\/Users\/naveen/i);
  });
});
