// Unit tests for keyboard focus helpers in `focus.ts`.
import { describe, expect, test } from "vitest";
import { resolveTabKey, skipsNativeLinksOnKeyboardWalk } from "./focus.ts";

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

describe("skipsNativeLinksOnKeyboardWalk", () => {
  test("is enabled only for webkit on win32 at the pinned Playwright version", () => {
    expect(
      skipsNativeLinksOnKeyboardWalk({
        browser: "webkit",
        platform: "win32",
      }),
    ).toBe(true);
    expect(
      skipsNativeLinksOnKeyboardWalk({
        browser: "webkit",
        platform: "win32",
        playwright: "1.65.2",
      }),
    ).toBe(true);
  });

  test("is disabled for webkit on linux and darwin", () => {
    for (const platform of ["linux", "darwin"] as const) {
      expect(
        skipsNativeLinksOnKeyboardWalk({
          browser: "webkit",
          platform,
          playwright: "1.65.2",
        }),
      ).toBe(false);
    }
  });

  test("is disabled for chromium, firefox, and unknown browsers on every platform", () => {
    for (const browser of ["chromium", "firefox", undefined] as const) {
      for (const platform of ["win32", "linux", "darwin"] as const) {
        expect(
          skipsNativeLinksOnKeyboardWalk({
            browser,
            platform,
            playwright: "1.65.2",
          }),
        ).toBe(false);
      }
    }
  });

  test("disables itself automatically when Playwright moves off the pinned version", () => {
    for (const playwright of ["1.65.1", "1.65.3", "1.66.0", ""]) {
      expect(
        skipsNativeLinksOnKeyboardWalk({
          browser: "webkit",
          platform: "win32",
          playwright,
        }),
      ).toBe(false);
    }
  });
});
