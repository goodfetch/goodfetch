// Human pause `until` input conversion (ADRs 0092 and 0099): accepts a
// `Locator`, URL glob string, `RegExp`, `UrlMatcher`, or raw `PauseUntil`
// value and lowers it to the wire `PauseUntil` union.
import { defined } from "./handle.ts";
import { LocatorMethods, wireLocatorOf } from "./locator.ts";
import { translateRegExp } from "./url-pattern.ts";
import type { Locator } from "./generated/handles.ts";
import type * as types from "./generated/types.ts";

/**
 * What `page.pause({ until })` accepts (ADR 0092): a `Locator` (plain or
 * composed/semantic), a URL glob string, a `RegExp`, a `UrlMatcher`, or a
 * wire `PauseUntil` value.
 */
export type PauseUntilInput = Locator | string | RegExp | types.UrlMatcher | types.PauseUntil;

/**
 * Lowers a `PauseUntilInput` to its wire `PauseUntil` representation.
 * Passes `undefined` and `null` through unchanged.
 */
export function pauseUntilOnWire(
  value: PauseUntilInput | null | undefined,
): types.PauseUntil | null | undefined {
  if (value === undefined || value === null) {
    return value;
  }
  if (typeof value === "string") {
    return { kind: "url", url: { kind: "glob", pattern: value } };
  }
  if (value instanceof RegExp) {
    return { kind: "url", url: { kind: "regex", pattern: translateRegExp(value) } };
  }
  if (value instanceof LocatorMethods) {
    const wire = wireLocatorOf(value);
    return defined({
      kind: "visible" as const,
      selector: wire.selector.length === 0 ? undefined : wire.selector,
      by: wire.by ?? undefined,
      steps: wire.steps === undefined || wire.steps.length === 0 ? undefined : wire.steps,
    });
  }
  switch (value.kind) {
    case "glob":
    case "regex":
      return { kind: "url", url: value };
    case "visible":
    case "url":
      return value;
    default: {
      const _exhaustive: never = value;
      return _exhaustive;
    }
  }
}
