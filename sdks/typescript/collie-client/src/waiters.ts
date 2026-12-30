// Page wait helpers and input converters (ADRs 0080 and 0081): `PageWaiters`
// adds `waitForEvent` (sync-arming `page.on` closed after one matching event)
// and the `waitForTimeout` tombstone (`never` parameter, runtime `RemovedError`)
// on top of `PageLocators`. `urlMatcherOnWire` and `countOnWire` accept
// Playwright-familiar strings/`RegExp` and exact integers alongside wire types.
import { RemovedError } from "./generated/errors.ts";
import type { PageEvents } from "./generated/handles.ts";
import type * as types from "./generated/types.ts";
import type { WaitForEventOptions } from "./handle.ts";
import { PageLocators } from "./locator.ts";
import { translateRegExp } from "./url-pattern.ts";

export type { WaitForEventOptions } from "./handle.ts";

/**
 * A URL pattern accepted by a page wait (ADRs 0080 and 0081): a glob string,
 * a `RegExp` (translated to the engine's Rust `regex` syntax), or an explicit
 * wire `UrlMatcher`.
 */
export type URLMatcherInput = string | RegExp | types.UrlMatcher;

/**
 * A match count accepted by `locator.waitForCount` (ADR 0080): an exact count
 * (`{ min: n, max: n }`) or explicit `{ min?, max? }` bounds.
 */
export type CountInput = number | types.Count;

/** Converts a glob string, a `RegExp`, or an explicit `UrlMatcher` to its wire `UrlMatcher` form. */
export function urlMatcherOnWire(pattern: URLMatcherInput): types.UrlMatcher {
  if (typeof pattern === "string") {
    return { kind: "glob", pattern };
  }
  if (pattern instanceof RegExp) {
    return { kind: "regex", pattern: translateRegExp(pattern) };
  }
  return pattern;
}

/** Converts an exact count or `{ min?, max? }` bounds to its wire `Count` form. */
export function countOnWire(count: CountInput): types.Count {
  return typeof count === "number" ? { min: count, max: count } : count;
}

const WAIT_FOR_TIMEOUT_FIX =
  "Use an app-state wait (`waitForURL`, `waitForResponse`, `waitForRequest`, `waitForRequestFinished`, `waitForLoadState`, `waitForFunction`, `waitForEvent`, `locator.waitFor`, or `locator.waitForCount`), or the host's own timer (`setTimeout` / `timers/promises`) when a deliberate delay is truly needed.";

function removedWaitForTimeoutError(): RemovedError {
  return new RemovedError(
    `\`page.waitForTimeout\` is removed: a fixed sleep waits for nothing in particular (ADR 0080). ${WAIT_FOR_TIMEOUT_FIX}`,
    { fix: WAIT_FOR_TIMEOUT_FIX },
  );
}

/**
 * Hand-written page wait helpers inherited by generated `Page` (ADRs 0080 and 0081).
 */
export abstract class PageWaiters extends PageLocators {
  protected abstract waitForPageEvent<Name extends keyof PageEvents>(
    event: Name,
    options: WaitForEventOptions<PageEvents[Name]> | undefined,
  ): Promise<PageEvents[Name]>;

  /**
   * Waits for one matching event of `event` on this page (ADRs 0080 and 0081):
   * arms `page.on` synchronously when called, cancels it as soon as a matching
   * event arrives or the wait times out or aborts, and skips events for which
   * `predicate` returns `false`.
   *
   * @experimental
   */
  waitForEvent<Name extends keyof PageEvents>(
    event: Name,
    options?: WaitForEventOptions<PageEvents[Name]>,
  ): Promise<PageEvents[Name]> {
    return this.waitForPageEvent(event, options);
  }

  /**
   * Removed: a fixed sleep waits for nothing in particular (ADR 0080).
   *
   * Use an app-state wait (`waitForURL`, `waitForResponse`, `waitForRequest`,
   * `waitForRequestFinished`, `waitForLoadState`, `waitForFunction`,
   * `waitForEvent`, `locator.waitFor`, or `locator.waitForCount`), or the
   * host's own timer (`setTimeout` / `timers/promises`) when a deliberate
   * delay is truly needed.
   *
   * @deprecated Fixed sleeps are removed (ADR 0080): use an app-state wait (`waitForURL`, `waitForResponse`, `waitForRequest`, `waitForRequestFinished`, `waitForLoadState`, `waitForFunction`, `waitForEvent`, `locator.waitFor`, `locator.waitForCount`), or the host's own timer (`setTimeout` / `timers/promises`).
   */
  waitForTimeout(_ms: never): Promise<never> {
    return Promise.reject(removedWaitForTimeoutError());
  }
}
