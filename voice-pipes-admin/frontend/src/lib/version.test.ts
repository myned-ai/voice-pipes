import { describe, expect, it } from "vitest";
import { ADMIN_UI_VERSION, formatVersion, isVersionMismatch, normalizeVersion } from "./version";

describe("version helpers", () => {
  it("injects a non-empty ADMIN_UI_VERSION from package.json", () => {
    expect(ADMIN_UI_VERSION.length).toBeGreaterThan(0);
    expect(ADMIN_UI_VERSION).not.toBe("dev");
  });

  it("normalizes and formats versions cleanly without double v prefixes", () => {
    expect(normalizeVersion("0.5.0")).toBe("0.5.0");
    expect(normalizeVersion("v0.5.0")).toBe("0.5.0");
    expect(normalizeVersion("  V0.5.0  ")).toBe("0.5.0");
    expect(normalizeVersion("")).toBeNull();
    expect(normalizeVersion("   ")).toBeNull();
    expect(normalizeVersion(null)).toBeNull();
    expect(normalizeVersion(undefined)).toBeNull();

    expect(formatVersion("0.5.0")).toBe("v0.5.0");
    expect(formatVersion("v0.5.0")).toBe("v0.5.0");
    expect(formatVersion(undefined)).toBeNull();
  });

  it("detects version mismatches only when both versions are present and differ", () => {
    expect(isVersionMismatch("0.5.0", "v0.5.0")).toBe(false);
    expect(isVersionMismatch("0.5.0", "0.4.0")).toBe(true);
    expect(isVersionMismatch("0.5.0", null)).toBe(false);
    expect(isVersionMismatch(undefined, "0.5.0")).toBe(false);
    expect(isVersionMismatch("", "0.5.0")).toBe(false);
  });
});
