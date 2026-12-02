// Version formatting, mismatch detection, and build-time Admin UI version.

declare const __APP_VERSION__: string | undefined;

/** Build-time version of the Admin UI, injected from `package.json` by Vite. */
export const ADMIN_UI_VERSION: string =
  typeof __APP_VERSION__ === "string" && __APP_VERSION__.trim().length > 0
    ? __APP_VERSION__.trim()
    : "dev";

/** Normalize a version string by stripping whitespace and any leading `v`/`V`. */
export function normalizeVersion(version: string | null | undefined): string | null {
  if (typeof version !== "string") return null;
  const trimmed = version.trim().replace(/^[vV]+/, "");
  return trimmed.length > 0 ? trimmed : null;
}

/** Format a version for display (e.g. `"0.5.0"` -> `"v0.5.0"`), or `null` if absent. */
export function formatVersion(version: string | null | undefined): string | null {
  const norm = normalizeVersion(version);
  return norm ? `v${norm}` : null;
}

/** True when both versions are known and differ after normalization. */
export function isVersionMismatch(
  a: string | null | undefined,
  b: string | null | undefined,
): boolean {
  const na = normalizeVersion(a);
  const nb = normalizeVersion(b);
  return na !== null && nb !== null && na !== nb;
}
