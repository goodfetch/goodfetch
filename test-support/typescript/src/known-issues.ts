// The known issues of the test tools (ADR 0068: a tool failure is replaced
// or reported, never worked around in the product):
// - Page errors a tool's own injected code raises (`ToolIssue`), which
//   `failOnErrors` tolerates only around the one action that raises them
//   (`PageErrorWatch.tolerating`), only on the browser they were seen on, and
//   only while the Playwright version they were seen on runs.
// - Browser/platform behavioral faults of Playwright (`BrowserPlatformToolIssue`),
//   tolerated only on the exact browser, OS platform, and Playwright version
//   they were seen on.
// A Vitest test fails when the installed Playwright moves, so a bump checks
// each entry again: drop it once the fault is gone, or record the new version
// once it is seen there.
import { createRequire } from "node:module";
import type { Page } from "@playwright/test";
import { watchOf, type KnownIssue, type PageError } from "./page-errors.ts";

/** A known issue of Playwright on one browser. */
export interface ToolIssue extends KnownIssue {
  /** The browser it happens on, as `browserType().name()` names it. */
  readonly browser: "chromium" | "firefox" | "webkit";
  /** The Playwright version it was seen on; on any other it is not tolerated. */
  readonly playwright: string;
}

/** A known behavioral fault of Playwright on one browser and OS platform. */
export interface BrowserPlatformToolIssue {
  /** A short name for it. */
  readonly id: string;
  /** The browser it happens on, as `browserType().name()` names it. */
  readonly browser: "chromium" | "firefox" | "webkit";
  /** The OS platform it happens on, as `process.platform` names it. */
  readonly platform: NodeJS.Platform;
  /** The Playwright version it was seen on; on any other it is not tolerated. */
  readonly playwright: string;
  /** Where it is tracked upstream. */
  readonly upstream: string;
}

/** Runtime context checked against a {@link BrowserPlatformToolIssue}. */
export interface BrowserPlatformContext {
  readonly browser: string | undefined;
  readonly platform?: NodeJS.Platform | undefined;
  readonly playwright?: string | undefined;
}

/**
 * On Windows, Playwright's WebKit build (`webkit-2388`) leaves
 * `KeyboardAccessTabsToLinks` disabled with no protocol override, and WebKit's
 * `EventHandler::eventInvertsTabsToLinksClientCallResult` is
 * `#if PLATFORM(COCOA)`-only (returning `false` on Windows). Neither `Tab` nor
 * `Alt+Tab` reaches native `<a href>` / `<area href>` links without an explicit
 * `tabindex`.
 */
export const WEBKIT_WIN32_TABS_SKIP_LINKS: BrowserPlatformToolIssue = {
  id: "webkit-win32-tabs-skip-links",
  browser: "webkit",
  platform: "win32",
  playwright: "1.65.2",
  upstream: "https://github.com/microsoft/playwright/issues/44323",
};

/** The text WebKit logs for an inline style its page's CSP refuses. */
const WEBKIT_REFUSED_STYLE =
  "Refused to apply a stylesheet because its hash, its nonce, or 'unsafe-inline' does not appear in the style-src directive of the Content Security Policy.";

/** A `style-src-elem` refusal of inline code from no source file: code no page script inserted. */
const UNSOURCED_INLINE_STYLE = /^style-src-elem refused inline at :\d+$/u;

/**
 * Before every screenshot on WebKit, Playwright inserts `<style>body {}</style>`
 * from its utility world to sync animations (`inPagePrepareForScreenshots`,
 * `shouldToggleStyleSheetToSyncAnimations`), and the page's CSP refuses it:
 * one `style-src-elem` violation with no source file, its console message
 * and its report. The pixels are unaffected (20 of 20 repeated, #389).
 */
export const WEBKIT_SCREENSHOT_INLINE_STYLE: ToolIssue = {
  id: "webkit-screenshot-inline-style",
  browser: "webkit",
  playwright: "1.65.2",
  upstream:
    "not reported upstream yet: a Playwright issue (https://github.com/microsoft/playwright/issues) asking that WebKit's screenshot sync its animations without inserting a style the page's CSP refuses",
  matches: (error: PageError) => {
    switch (error.kind) {
      case "console":
        return error.text === WEBKIT_REFUSED_STYLE;
      case "csp_violation":
        return UNSOURCED_INLINE_STYLE.test(error.text);
      case "csp_report":
        return isUnsourcedInlineStyleReport(error.text);
      default:
        return false;
    }
  },
};

/** The known issues of the shared screenshot helper. */
const SCREENSHOT_ISSUES: readonly ToolIssue[] = [WEBKIT_SCREENSHOT_INLINE_STYLE];

const PLAYWRIGHT_VERSION_RAW: unknown = createRequire(import.meta.url)(
  "@playwright/test/package.json",
).version;

/** The Playwright version the tests run on. */
export const PLAYWRIGHT_VERSION: string | undefined =
  typeof PLAYWRIGHT_VERSION_RAW === "string" ? PLAYWRIGHT_VERSION_RAW : undefined;

/**
 * Whether `issue` applies to the given browser, OS platform, and Playwright
 * version (defaulting to the running platform and installed Playwright).
 */
export function matchesBrowserPlatformToolIssue(
  issue: BrowserPlatformToolIssue,
  context: BrowserPlatformContext,
): boolean {
  const platform = context.platform ?? process.platform;
  const playwright = context.playwright ?? PLAYWRIGHT_VERSION;
  return (
    context.browser === issue.browser &&
    platform === issue.platform &&
    playwright === issue.playwright
  );
}

/**
 * Runs `action`, a screenshot of `page`, tolerating on the errors watch of
 * its context the known issue of its browser and Playwright version, if any.
 */
export async function toleratingToolIssues<T>(page: Page, action: () => Promise<T>): Promise<T> {
  const watch = watchOf(page.context());
  const browser = page.context().browser()?.browserType().name();
  const issue = SCREENSHOT_ISSUES.find(
    (known) => known.browser === browser && known.playwright === PLAYWRIGHT_VERSION,
  );
  if (watch === undefined || issue === undefined) {
    return action();
  }
  return watch.tolerating(issue, action);
}

/** Whether a CSP report's body refuses inline code under `style-src-elem` with no source file. */
function isUnsourcedInlineStyleReport(body: string): boolean {
  let parsed: unknown;
  try {
    parsed = JSON.parse(body);
  } catch {
    return false;
  }
  const report: unknown =
    typeof parsed === "object" && parsed !== null ? Reflect.get(parsed, "csp-report") : undefined;
  if (typeof report !== "object" || report === null) {
    return false;
  }
  return (
    Reflect.get(report, "effective-directive") === "style-src-elem" &&
    Reflect.get(report, "blocked-uri") === "inline" &&
    !Reflect.has(report, "source-file")
  );
}
