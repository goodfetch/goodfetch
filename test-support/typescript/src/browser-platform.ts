// Whether Chrome for Testing ships a pinned build for a host platform,
// mirroring `crates/goodfetch-engine/src/browser_cache/platform.rs`
// (`default_source`). Platforms without a Chrome for Testing build (`linux` on
// `arm64`, or Linux with musl libc) use distribution Chromium instead of
// downloading a pinned Chrome for Testing archive.

/** Platform inputs for {@link hasChromeForTestingBuild}; each defaults to the current host. */
export interface BrowserPlatformInput {
  readonly platform?: NodeJS.Platform | undefined;
  readonly arch?: NodeJS.Architecture | undefined;
  readonly isMusl?: boolean | undefined;
}

let cachedHostIsMusl: boolean | undefined;

function readHostIsMusl(): boolean {
  if (cachedHostIsMusl !== undefined) {
    return cachedHostIsMusl;
  }
  if (process.platform !== "linux") {
    cachedHostIsMusl = false;
    return false;
  }
  const report: unknown = process.report?.getReport();
  if (typeof report !== "object" || report === null || !("header" in report)) {
    cachedHostIsMusl = false;
    return false;
  }
  const { header } = report;
  if (typeof header !== "object" || header === null) {
    cachedHostIsMusl = false;
    return false;
  }
  const glibcVersion = "glibcVersionRuntime" in header ? header.glibcVersionRuntime : undefined;
  cachedHostIsMusl = typeof glibcVersion !== "string" || glibcVersion.length === 0;
  return cachedHostIsMusl;
}

/**
 * Returns whether Chrome for Testing ships a pinned build for the given (or
 * current host) platform, matching `goodfetch-engine`'s `default_source`.
 */
export function hasChromeForTestingBuild(input: BrowserPlatformInput = {}): boolean {
  const platform = input.platform ?? process.platform;
  const arch = input.arch ?? process.arch;
  if (platform === "darwin" || platform === "win32") {
    return arch === "x64" || arch === "arm64";
  }
  if (platform === "linux") {
    if (arch !== "x64") {
      return false;
    }
    return !(input.isMusl ?? readHostIsMusl());
  }
  return false;
}
