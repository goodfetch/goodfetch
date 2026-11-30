// Playwright-style locator constructors, declarative filters, select-option
// normalization, and Secret placeholders (ADRs 0081, 0085 and 0092).
//
// Building and composing locators never talks to the engine: every helper
// returns a wire `Locator` value resolved in one page evaluation when an
// action, read or wait runs.
import type { Locator } from "./generated/handles.ts";
import type { Settings } from "./generated/settings.ts";
import type * as types from "./generated/types.ts";

/**
 * Text matched by `getByText`, `getByLabel`, `getByPlaceholder`, `getByAltText`,
 * `getByTitle`, `getByTestId`, `getByRole`'s `name`, or `filter`'s `hasText` /
 * `hasNotText` (ADRs 0081 and 0085).
 *
 * A `string` matches as a case-insensitive substring after whitespace is
 * normalized, or whole and case-sensitive with `exact: true`. A `RegExp` runs
 * in the engine in the `regex` crate's syntax (`pattern_unsupported` on
 * unsupported constructs such as look-around).
 */
export type TextMatch = string | RegExp;

/** Options for text-matching locator constructors (`getByText`, `getByLabel`, …). */
export interface TextOptions {
  /** When `true`, matches the whole normalized text case-sensitively. */
  readonly exact?: boolean | undefined;
}

/** Options for `getByRole` (ADR 0085). */
export interface GetByRoleOptions extends TextOptions {
  /** Optional accessible name matcher. */
  readonly name?: TextMatch | undefined;
  /** Filters by checked state (`checkbox`, `radio`, `switch`, …). */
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

/** Declarative filters for `locator()` and `locator.filter()` (ADR 0085). */
export interface FilterOptions {
  /** Keeps only elements whose normalized text matches. */
  readonly hasText?: TextMatch | undefined;
  /** Excludes elements whose normalized text matches. */
  readonly hasNotText?: TextMatch | undefined;
  /** Keeps only elements containing at least one match of this locator. */
  readonly has?: Locator | undefined;
  /** Excludes elements containing any match of this locator. */
  readonly hasNot?: Locator | undefined;
  /** When `true`, keeps only visible elements; when `false`, only hidden ones. */
  readonly visible?: boolean | undefined;
}

/** One `<option>` matcher passed to `locator.selectOption` (ADR 0085). */
export type SelectOptionValue = string | types.SelectOption;

/**
 * Browser permissions accepted by `browser.permissions`, generated from the
 * catalog's closed value list (ADRs 0083 and 0085).
 */
export type Permission = NonNullable<NonNullable<Settings["browser"]>["permissions"]>[number];

const SECRET_CONSTRUCTOR: unique symbol = Symbol("goodfetch.secretPlaceholder");

/**
 * A named Secret placeholder passed to positions that accept Secrets, such as
 * `locator.fill` and `locator.pressSequentially` (ADR 0092).
 *
 * Construct with `secret("name")`. Holds only the placeholder's name, never a
 * Secret value.
 */
export class SecretPlaceholder {
  readonly #name: string;

  /** @internal Use `secret("name")` to create a placeholder. */
  constructor(name: string, token: typeof SECRET_CONSTRUCTOR) {
    if (token !== SECRET_CONSTRUCTOR) {
      throw new TypeError("Use `secret(name)` to create a SecretPlaceholder.");
    }
    this.#name = name;
  }

  /** The placeholder's name, matching a `secrets.<name>` binding. */
  get name(): string {
    return this.#name;
  }

  /** Never shows a Secret value; shows only the placeholder name. */
  toString(): string {
    return `SecretPlaceholder(${JSON.stringify(this.#name)})`;
  }

  /** Refuses JSON serialization so a placeholder cannot cross into arbitrary JSON positions (ADR 0092). */
  toJSON(): never {
    throw new TypeError(
      `SecretPlaceholder(${JSON.stringify(this.#name)}) cannot be serialized to JSON; pass it only to Secret-taking fields such as fill() or pressSequentially().`,
    );
  }
}

/**
 * Builds a `SecretPlaceholder` naming the bound Secret `name` (ADR 0092).
 *
 * Pass the returned placeholder to `locator.fill` or
 * `locator.pressSequentially`; the engine resolves it at the moment of use only
 * on the placeholder's bound domains.
 */
export function secret(name: string): SecretPlaceholder {
  return new SecretPlaceholder(name, SECRET_CONSTRUCTOR);
}

/**
 * Text input accepted by `locator.fill` and `locator.pressSequentially`: either
 * a literal string or a `SecretPlaceholder` (ADRs 0085 and 0092).
 */
export type TextInput = string | SecretPlaceholder;

/** @internal Encodes `match` as a wire `LocatorText`. */
export function textMatchOnWire(match: TextMatch): types.LocatorText {
  if (typeof match === "string") {
    return match;
  }
  return match.flags.length > 0
    ? { pattern: match.source, flags: match.flags }
    : { pattern: match.source };
}

/** @internal Builds a wire `LocatorQuery` from a wire `Locator`. */
function queryOf(locator: types.Locator): types.LocatorQuery {
  const query: {
    selector?: string;
    by?: types.LocatorBy;
    steps?: types.LocatorStep[];
  } = {};
  if (locator.selector.length > 0) {
    query.selector = locator.selector;
  }
  if (locator.by !== undefined && locator.by !== null) {
    query.by = locator.by;
  }
  if (locator.steps !== undefined && locator.steps.length > 0) {
    query.steps = [...locator.steps];
  }
  return query;
}

/** @internal Builds a `LocatorStep` for `FilterOptions`, or `undefined` if empty. */
function filterStep(
  options: FilterOptions,
  wireOf: (locator: Locator) => types.Locator,
): types.LocatorStep | undefined {
  const step: {
    kind: "filter";
    hasText?: types.LocatorText;
    hasNotText?: types.LocatorText;
    has?: types.LocatorQuery;
    hasNot?: types.LocatorQuery;
    visible?: boolean;
  } = { kind: "filter" };
  let any = false;
  if (options.hasText !== undefined) {
    step.hasText = textMatchOnWire(options.hasText);
    any = true;
  }
  if (options.hasNotText !== undefined) {
    step.hasNotText = textMatchOnWire(options.hasNotText);
    any = true;
  }
  if (options.has !== undefined) {
    step.has = queryOf(wireOf(options.has));
    any = true;
  }
  if (options.hasNot !== undefined) {
    step.hasNot = queryOf(wireOf(options.hasNot));
    any = true;
  }
  if (options.visible !== undefined) {
    step.visible = options.visible;
    any = true;
  }
  return any ? step : undefined;
}

/** @internal Appends `step` to `parent` without mutating `parent`. */
function appendStep(parent: types.Locator, step: types.LocatorStep): types.Locator {
  return {
    ...parent,
    steps: [...(parent.steps ?? []), step],
  };
}

/** @internal Builds a root CSS/XPath `Locator` on `pageId`, with optional filter. */
export function locatorOnPage(
  pageId: types.PageId,
  selector: string,
  options: FilterOptions | undefined,
  wireOf: (locator: Locator) => types.Locator,
): types.Locator {
  const base: types.Locator = { pageId, selector };
  if (options === undefined) {
    return base;
  }
  const step = filterStep(options, wireOf);
  return step === undefined ? base : appendStep(base, step);
}

/** @internal Builds a root semantic `getBy*` `Locator` on `pageId`. */
export function locatorByOnPage(pageId: types.PageId, by: types.LocatorBy): types.Locator {
  return { pageId, selector: "", by };
}

/** @internal Builds a nested CSS/XPath `Locator` scoped under `parent`. */
export function locatorChild(
  parent: types.Locator,
  selector: string,
  options: FilterOptions | undefined,
  wireOf: (locator: Locator) => types.Locator,
): types.Locator {
  const nested = appendStep(parent, { kind: "locator", locator: { selector } });
  if (options === undefined) {
    return nested;
  }
  const step = filterStep(options, wireOf);
  return step === undefined ? nested : appendStep(nested, step);
}

/** @internal Builds a nested semantic `getBy*` `Locator` scoped under `parent`. */
export function locatorByChild(parent: types.Locator, by: types.LocatorBy): types.Locator {
  return appendStep(parent, { kind: "locator", locator: { by } });
}

/** @internal Appends a `filter` step onto `parent`. */
export function locatorFilter(
  parent: types.Locator,
  options: FilterOptions,
  wireOf: (locator: Locator) => types.Locator,
): types.Locator {
  const step = filterStep(options, wireOf);
  return step === undefined ? { ...parent } : appendStep(parent, step);
}

/** @internal Appends an `and` or `or` step combining `parent` with `other`. */
export function locatorCombine(
  parent: types.Locator,
  kind: "and" | "or",
  other: Locator,
  wireOf: (locator: Locator) => types.Locator,
): types.Locator {
  return appendStep(parent, { kind, locator: queryOf(wireOf(other)) });
}

/** @internal Appends `first`, `last`, or `nth` onto `parent`. */
export function locatorPick(
  parent: types.Locator,
  step:
    | { readonly kind: "first" }
    | { readonly kind: "last" }
    | { readonly kind: "nth"; readonly index: number },
): types.Locator {
  return appendStep(parent, step);
}

/** @internal Builds a `LocatorBy` for `getByRole`. */
export function byRole(role: types.AriaRole, options?: GetByRoleOptions): types.LocatorBy {
  const result: {
    kind: "role";
    role: types.AriaRole;
    name?: types.LocatorText;
    exact?: boolean;
    checked?: boolean;
    disabled?: boolean;
    expanded?: boolean;
    includeHidden?: boolean;
    level?: number;
    pressed?: boolean;
    selected?: boolean;
  } = { kind: "role", role };
  if (options?.name !== undefined) result.name = textMatchOnWire(options.name);
  if (options?.exact !== undefined) result.exact = options.exact;
  if (options?.checked !== undefined) result.checked = options.checked;
  if (options?.disabled !== undefined) result.disabled = options.disabled;
  if (options?.expanded !== undefined) result.expanded = options.expanded;
  if (options?.includeHidden !== undefined) result.includeHidden = options.includeHidden;
  if (options?.level !== undefined) result.level = options.level;
  if (options?.pressed !== undefined) result.pressed = options.pressed;
  if (options?.selected !== undefined) result.selected = options.selected;
  return result;
}

/** @internal Builds a `LocatorBy` for `getByText`, `getByLabel`, `getByPlaceholder`, `getByAltText`, or `getByTitle`. */
export function byText(
  kind: "text" | "label" | "placeholder" | "alt_text" | "title",
  text: TextMatch,
  options?: TextOptions,
): types.LocatorBy {
  const wired = textMatchOnWire(text);
  return options?.exact !== undefined
    ? { kind, text: wired, exact: options.exact }
    : { kind, text: wired };
}

/** @internal Builds a `LocatorBy` for `getByTestId`. */
export function byTestId(testId: TextMatch): types.LocatorBy {
  return { kind: "test_id", testId: textMatchOnWire(testId) };
}

/** @internal Normalizes `selectOption` values into wire `SelectOption[]`. */
export function selectOptionsOnWire(
  values: SelectOptionValue | readonly SelectOptionValue[],
): types.SelectOption[] {
  const list = Array.isArray(values) ? values : [values];
  return list.map((item) => (typeof item === "string" ? { value: item } : item));
}

/** @internal Splits `TextInput` into `[text, secretName]`. */
export function textInputOnWire(input: TextInput): readonly [string, string | undefined] {
  if (input instanceof SecretPlaceholder) {
    return ["", input.name];
  }
  return [input, undefined];
}
