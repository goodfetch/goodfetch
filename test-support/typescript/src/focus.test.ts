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

  test.for([
    { label: "linux", platform: "linux" },
    { label: "darwin", platform: "darwin" },
  ] as const)("is disabled for webkit on $label", ({ platform }) => {
    expect(
      skipsNativeLinksOnKeyboardWalk({
        browser: "webkit",
        platform,
        playwright: "1.65.2",
      }),
    ).toBe(false);
  });

  test.for([
    { label: "chromium on win32", browser: "chromium", platform: "win32" },
    { label: "chromium on linux", browser: "chromium", platform: "linux" },
    { label: "chromium on darwin", browser: "chromium", platform: "darwin" },
    { label: "firefox on win32", browser: "firefox", platform: "win32" },
    { label: "firefox on linux", browser: "firefox", platform: "linux" },
    { label: "firefox on darwin", browser: "firefox", platform: "darwin" },
    { label: "unknown browser on win32", browser: undefined, platform: "win32" },
    { label: "unknown browser on linux", browser: undefined, platform: "linux" },
    { label: "unknown browser on darwin", browser: undefined, platform: "darwin" },
  ] as const)("is disabled for $label", ({ browser, platform }) => {
    expect(
      skipsNativeLinksOnKeyboardWalk({
        browser,
        platform,
        playwright: "1.65.2",
      }),
    ).toBe(false);
  });

  test.for([
    { label: "1.65.1", playwright: "1.65.1" },
    { label: "1.65.3", playwright: "1.65.3" },
    { label: "1.66.0", playwright: "1.66.0" },
    { label: "empty version", playwright: "" },
  ] as const)("disables itself automatically when Playwright is $label", ({ playwright }) => {
    expect(
      skipsNativeLinksOnKeyboardWalk({
        browser: "webkit",
        platform: "win32",
        playwright,
      }),
    ).toBe(false);
  });
});
