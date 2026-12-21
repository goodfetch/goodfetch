import { describe, expect, it } from "vitest";
import { hasChromeForTestingBuild } from "./browser-platform.ts";

describe("hasChromeForTestingBuild", () => {
  it("returns true for platforms with a pinned Chrome for Testing build", () => {
    expect(hasChromeForTestingBuild({ platform: "darwin", arch: "arm64" })).toBe(true);
    expect(hasChromeForTestingBuild({ platform: "darwin", arch: "x64" })).toBe(true);
    expect(hasChromeForTestingBuild({ platform: "win32", arch: "x64" })).toBe(true);
    expect(hasChromeForTestingBuild({ platform: "win32", arch: "arm64" })).toBe(true);
    expect(hasChromeForTestingBuild({ platform: "linux", arch: "x64", isMusl: false })).toBe(true);
  });

  it("returns false for linux/arm64, linux-musl, and unsupported platforms", () => {
    expect(hasChromeForTestingBuild({ platform: "linux", arch: "arm64", isMusl: false })).toBe(
      false,
    );
    expect(hasChromeForTestingBuild({ platform: "linux", arch: "arm64", isMusl: true })).toBe(
      false,
    );
    expect(hasChromeForTestingBuild({ platform: "linux", arch: "x64", isMusl: true })).toBe(false);
    expect(hasChromeForTestingBuild({ platform: "darwin", arch: "ia32" })).toBe(false);
    expect(hasChromeForTestingBuild({ platform: "win32", arch: "ia32" })).toBe(false);
    expect(hasChromeForTestingBuild({ platform: "freebsd", arch: "x64" })).toBe(false);
  });

  it("resolves the current host consistently across repeated calls", () => {
    const first = hasChromeForTestingBuild();
    const second = hasChromeForTestingBuild();
    expect(first).toBe(second);
    expect(first).toBe(
      hasChromeForTestingBuild({ platform: process.platform, arch: process.arch }),
    );
  });
});
