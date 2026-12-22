// Unit tests for keyboard focus helpers in `focus.ts`.
import { describe, expect, test } from "vitest";
import { resolveTabKey } from "./focus.ts";

describe("resolveTabKey", () => {
  test("uses Alt+Tab on WebKit on macOS and Linux, and plain Tab on Windows", () => {
    expect(resolveTabKey({ browser: "webkit", direction: "forward", platform: "darwin" })).toBe(
      "Alt+Tab",
    );
    expect(resolveTabKey({ browser: "webkit", direction: "backward", platform: "darwin" })).toBe(
      "Shift+Alt+Tab",
    );
    expect(resolveTabKey({ browser: "webkit", direction: "forward", platform: "linux" })).toBe(
      "Alt+Tab",
    );
    expect(resolveTabKey({ browser: "webkit", direction: "backward", platform: "linux" })).toBe(
      "Shift+Alt+Tab",
    );
    expect(resolveTabKey({ browser: "webkit", direction: "forward", platform: "win32" })).toBe(
      "Tab",
    );
    expect(resolveTabKey({ browser: "webkit", direction: "backward", platform: "win32" })).toBe(
      "Shift+Tab",
    );
  });

  test("uses plain Tab on Chromium, Firefox, and unknown browsers across all platforms", () => {
    for (const browser of ["chromium", "firefox", undefined] as const) {
      for (const platform of ["darwin", "linux", "win32"] as const) {
        expect(resolveTabKey({ browser, direction: "forward", platform })).toBe("Tab");
        expect(resolveTabKey({ browser, direction: "backward", platform })).toBe("Shift+Tab");
      }
    }
  });
});
