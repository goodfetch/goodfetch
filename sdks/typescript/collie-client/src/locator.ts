// Composed locator constructors and combinators (ADR 0085): `getByRole`,
// `getByText`, `getByLabel`, `getByPlaceholder`, `getByAltText`, `getByTitle`,
// `getByTestId`, `locator`, `filter`, `and`, `or`, `first`, `last`, `nth`, and
// `all`. Every constructor and combinator builds a lazy value without I/O;
// `all()` reads `count()` once without waiting and returns `nth(0..n-1)`.
import { defined } from "./handle.ts";
import { Handle } from "./raw-call.ts";
import { translateRegExp } from "./url-pattern.ts";
import type { Locator } from "./generated/handles.ts";
import type * as types from "./generated/types.ts";

/**
 * Text matched by a semantic locator constructor or filter (ADR 0085): a
 * string (case-insensitive whitespace-normalized substring by default, or an
 * exact match when `exact: true`, and exact for `getByTestId`) or a `RegExp`.
 */
export type TextMatch = string | RegExp;

/** Options for `getByRole` (ADR 0085). */
export interface RoleOptions {
  /** Optional accessible name matcher. */
  readonly name?: TextMatch | undefined;
  /** When `true`, `name` matches the whole normalized accessible name case-sensitively. */
  readonly exact?: boolean | undefined;
  /** Filters by checked state (`checkbox`, `radio`, `switch`, etc.). */
  readonly checked?: boolean | undefined;
  /** Filters by disabled state (`:disabled` or `aria-disabled="true"`). */
  readonly disabled?: boolean | undefined;
  /** Filters by `aria-expanded` (or `<details open>` for `<summary>`). */
  readonly expanded?: boolean | undefined;
  /** When `true`, includes elements normally hidden from the accessibility tree. */
  readonly includeHidden?: boolean | undefined;
  /** Filters headings by level (`h1`–`h6` or `aria-level`). */
  readonly level?: number | undefined;
  /** Filters by `aria-pressed`. */
  readonly pressed?: boolean | undefined;
  /** Filters by selected state (`<option selected>` or `aria-selected`). */
  readonly selected?: boolean | undefined;
}

/** Options for `getByText`, `getByLabel`, `getByPlaceholder`, `getByAltText`, and `getByTitle` (ADR 0085). */
export interface TextOptions {
  /** When `true`, matches the whole normalized text case-sensitively. */
  readonly exact?: boolean | undefined;
}

/** Options for `Locator.filter` (ADR 0085). */
export interface LocatorFilterOptions {
  /** Keeps elements whose normalized text matches. */
  readonly hasText?: TextMatch | undefined;
  /** Excludes elements whose normalized text matches. */
  readonly hasNotText?: TextMatch | undefined;
  /** Keeps elements that contain at least one match of this sub-locator. */
  readonly has?: Locator | undefined;
  /** Excludes elements that contain any match of this sub-locator. */
  readonly hasNot?: Locator | undefined;
  /** When `true`, keeps only visible elements; when `false`, keeps only hidden elements. */
  readonly visible?: boolean | undefined;
}

function textMatchOnWire(value: TextMatch): types.LocatorText {
  if (typeof value === "string") {
    return value;
  }
  return value.flags.length === 0
    ? { pattern: value.source }
    : { pattern: value.source, flags: value.flags };
}

function roleBy(role: types.AriaRole, options: RoleOptions | undefined): types.LocatorBy {
  return defined({
    kind: "role" as const,
    role,
    name: options?.name === undefined ? undefined : textMatchOnWire(options.name),
    exact: options?.exact,
    checked: options?.checked,
    disabled: options?.disabled,
    expanded: options?.expanded,
    includeHidden: options?.includeHidden,
    level: options?.level,
    pressed: options?.pressed,
    selected: options?.selected,
  });
}

function queryOf(locator: types.Locator): types.LocatorQuery {
  return defined({
    selector: locator.selector.length === 0 ? undefined : locator.selector,
    by: locator.by ?? undefined,
    steps: locator.steps === undefined || locator.steps.length === 0 ? undefined : locator.steps,
  });
}

/**
 * Hand-written semantic locator constructors inherited by generated `Page`
 * (ADR 0085).
 */
export abstract class PageLocators extends Handle {
  protected abstract pageId(): types.PageId;
  protected abstract makeLocator(value: types.Locator): Locator;

  #by(by: types.LocatorBy): Locator {
    return this.makeLocator({ pageId: this.pageId(), selector: "", by });
  }

  /** Matches elements by explicit or implicit WAI-ARIA role and optional accessible name or state (ADR 0085). */
  getByRole(role: types.AriaRole, options?: RoleOptions): Locator {
    return this.#by(roleBy(role, options));
  }

  /** Matches the deepest elements whose normalized text matches `text` (ADR 0085). */
  getByText(text: TextMatch, options?: TextOptions): Locator {
    return this.#by(
      defined({ kind: "text" as const, text: textMatchOnWire(text), exact: options?.exact }),
    );
  }

  /** Matches form controls associated with a `<label>`, `aria-labelledby`, or `aria-label` matching `text` (ADR 0085). */
  getByLabel(text: TextMatch, options?: TextOptions): Locator {
    return this.#by(
      defined({ kind: "label" as const, text: textMatchOnWire(text), exact: options?.exact }),
    );
  }

  /** Matches elements whose `placeholder` attribute matches `text` (ADR 0085). */
  getByPlaceholder(text: TextMatch, options?: TextOptions): Locator {
    return this.#by(
      defined({ kind: "placeholder" as const, text: textMatchOnWire(text), exact: options?.exact }),
    );
  }

  /** Matches elements whose `alt` attribute matches `text` (ADR 0085). */
  getByAltText(text: TextMatch, options?: TextOptions): Locator {
    return this.#by(
      defined({ kind: "alt_text" as const, text: textMatchOnWire(text), exact: options?.exact }),
    );
  }

  /** Matches elements whose `title` attribute matches `text` (ADR 0085). */
  getByTitle(text: TextMatch, options?: TextOptions): Locator {
    return this.#by(
      defined({ kind: "title" as const, text: textMatchOnWire(text), exact: options?.exact }),
    );
  }

  /** Matches elements whose configured `locator.test_id_attribute` (`data-testid` by default) matches `testId` (ADR 0085). */
  getByTestId(testId: TextMatch): Locator {
    return this.#by({ kind: "test_id", testId: textMatchOnWire(testId) });
  }
}

/**
 * Condition accepted by `page.pause({ until })` (ADRs 0092 and 0099): a
 * `Locator` becoming visible, a URL glob string, a `RegExp`, a `UrlMatcher`,
 * or a wire `PauseUntil`.
 */
export type PauseUntilInput = Locator | types.UrlMatcher | string | RegExp | types.PauseUntil;

let idOfLocatorHandle: (locator: LocatorMethods) => types.Locator;

/** Converts a `PauseUntilInput` into its wire `PauseUntil` shape (ADR 0092). */
export function pauseUntilOnWire(
  until: PauseUntilInput | null | undefined,
): types.PauseUntil | null | undefined {
  if (until === undefined || until === null) {
    return until;
  }
  if (typeof until === "string") {
    return { kind: "url", url: { kind: "glob", pattern: until } };
  }
  if (until instanceof RegExp) {
    return { kind: "url", url: { kind: "regex", pattern: translateRegExp(until) } };
  }
  if (until instanceof LocatorMethods) {
    return { kind: "visible", locator: queryOf(idOfLocatorHandle(until)) };
  }
  if (until.kind === "glob" || until.kind === "regex") {
    return { kind: "url", url: until };
  }
  return until;
}

/**
 * Hand-written locator chaining constructors and combinators inherited by
 * generated `Locator` (ADR 0085).
 */
export abstract class LocatorMethods extends Handle {
  static {
    idOfLocatorHandle = (locator) => locator.locatorId();
  }

  protected abstract locatorId(): types.Locator;
  protected abstract makeLocator(value: types.Locator): Locator;
  protected abstract countMatches(options?: {
    readonly signal?: AbortSignal | undefined;
  }): Promise<number>;

  static #idOf(locator: LocatorMethods): types.Locator {
    return locator.locatorId();
  }

  #withStep(step: types.LocatorStep): Locator {
    const current = this.locatorId();
    const steps = current.steps === undefined ? [step] : [...current.steps, step];
    return this.makeLocator(
      defined({
        pageId: current.pageId,
        selector: current.selector,
        by: current.by ?? undefined,
        steps,
        frames: current.frames ?? undefined,
      }),
    );
  }

  #nestedBy(by: types.LocatorBy): Locator {
    return this.#withStep({ kind: "locator", locator: { by } });
  }

  /**
   * Matches descendants of this locator by CSS selector (piercing open shadow
   * roots) or XPath (`//`, `..`, or `xpath=`, light DOM only; ADR 0085).
   * Whether it reaches inside a closed shadow root depends on the browser
   * (ADR 0121): on Chromium CSS and `getBy*` also reach closed author shadow
   * roots (never user-agent roots, never through XPath), so a locator unique
   * on Firefox or WebKit can raise `target_not_unique` there.
   */
  locator(selector: string): Locator {
    return this.#withStep({ kind: "locator", locator: { selector } });
  }

  /** Matches descendants by explicit or implicit WAI-ARIA role and optional accessible name or state (ADR 0085). */
  getByRole(role: types.AriaRole, options?: RoleOptions): Locator {
    return this.#nestedBy(roleBy(role, options));
  }

  /** Matches the deepest descendants whose normalized text matches `text` (ADR 0085). */
  getByText(text: TextMatch, options?: TextOptions): Locator {
    return this.#nestedBy(
      defined({ kind: "text" as const, text: textMatchOnWire(text), exact: options?.exact }),
    );
  }

  /** Matches descendant form controls associated with a `<label>`, `aria-labelledby`, or `aria-label` matching `text` (ADR 0085). */
  getByLabel(text: TextMatch, options?: TextOptions): Locator {
    return this.#nestedBy(
      defined({ kind: "label" as const, text: textMatchOnWire(text), exact: options?.exact }),
    );
  }

  /** Matches descendants whose `placeholder` attribute matches `text` (ADR 0085). */
  getByPlaceholder(text: TextMatch, options?: TextOptions): Locator {
    return this.#nestedBy(
      defined({ kind: "placeholder" as const, text: textMatchOnWire(text), exact: options?.exact }),
    );
  }

  /** Matches descendants whose `alt` attribute matches `text` (ADR 0085). */
  getByAltText(text: TextMatch, options?: TextOptions): Locator {
    return this.#nestedBy(
      defined({ kind: "alt_text" as const, text: textMatchOnWire(text), exact: options?.exact }),
    );
  }

  /** Matches descendants whose `title` attribute matches `text` (ADR 0085). */
  getByTitle(text: TextMatch, options?: TextOptions): Locator {
    return this.#nestedBy(
      defined({ kind: "title" as const, text: textMatchOnWire(text), exact: options?.exact }),
    );
  }

  /** Matches descendants whose configured `locator.test_id_attribute` (`data-testid` by default) matches `testId` (ADR 0085). */
  getByTestId(testId: TextMatch): Locator {
    return this.#nestedBy({ kind: "test_id", testId: textMatchOnWire(testId) });
  }

  /** Narrows matched elements by text, descendant locator, or visibility (ADR 0085). */
  filter(options: LocatorFilterOptions): Locator {
    return this.#withStep(
      defined({
        kind: "filter" as const,
        hasText: options.hasText === undefined ? undefined : textMatchOnWire(options.hasText),
        hasNotText:
          options.hasNotText === undefined ? undefined : textMatchOnWire(options.hasNotText),
        has: options.has === undefined ? undefined : queryOf(LocatorMethods.#idOf(options.has)),
        hasNot:
          options.hasNot === undefined ? undefined : queryOf(LocatorMethods.#idOf(options.hasNot)),
        visible: options.visible,
      }),
    );
  }

  /** Keeps only elements matched by both this locator and `locator` (ADR 0085). */
  and(locator: Locator): Locator {
    return this.#withStep({ kind: "and", locator: queryOf(LocatorMethods.#idOf(locator)) });
  }

  /** Matches elements matched by either this locator or `locator`, in document order without duplicates (ADR 0085). */
  or(locator: Locator): Locator {
    return this.#withStep({ kind: "or", locator: queryOf(LocatorMethods.#idOf(locator)) });
  }

  /** Picks the first matched element (index 0), or none if empty (ADR 0085). */
  first(): Locator {
    return this.#withStep({ kind: "first" });
  }

  /** Picks the last matched element, or none if empty (ADR 0085). */
  last(): Locator {
    return this.#withStep({ kind: "last" });
  }

  /** Picks the element at zero-based `index` (negative counts from the end; ADR 0085). */
  nth(index: number): Locator {
    return this.#withStep({ kind: "nth", index });
  }

  /**
   * Resolves every current match immediately, without waiting and without a
   * timeout, returning one `nth(i)` locator per match from `count()` (ADR 0085).
   */
  async all(options?: { readonly signal?: AbortSignal | undefined }): Promise<Locator[]> {
    const total = await this.countMatches(options);
    const matches: Locator[] = [];
    for (let index = 0; index < total; index += 1) {
      matches.push(this.nth(index));
    }
    return matches;
  }
}
