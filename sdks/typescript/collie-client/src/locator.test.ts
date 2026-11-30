// Unit tests for Playwright-style locator wire builders, declarative filters,
// select-option normalization, and SecretPlaceholder (ADRs 0081, 0085, 0092).
import { describe, expect, test } from "vitest";
import { Locator, idOfLocator } from "./generated/handles.ts";
import type { CollieOperationTypes } from "./generated/operations.ts";
import type * as types from "./generated/types.ts";
import type { HandleHost } from "./handle.ts";
import {
  SecretPlaceholder,
  byRole,
  byTestId,
  byText,
  locatorByChild,
  locatorByOnPage,
  locatorChild,
  locatorCombine,
  locatorFilter,
  locatorOnPage,
  locatorPick,
  secret,
  selectOptionsOnWire,
  textInputOnWire,
} from "./locator.ts";

function fakeHost<Id>(id: Id): HandleHost<Id, CollieOperationTypes> {
  return {
    id,
    connection: {
      engine: () => ({ kind: "test" }),
      stream: () => ({
        result: Promise.reject(new Error("unexpected stream")),
        grant: () => {},
      }),
    },
    call: () => Promise.reject(new Error("unexpected call")),
    close: () => Promise.reject(new Error("unexpected close")),
    raw: () => Promise.reject(new Error("unexpected raw")),
    child: <Child>(childId: Child) => fakeHost(childId),
    listen: () => ({ close: () => {}, [Symbol.dispose]: () => {} }),
    listenPublished: () => ({ close: () => {}, [Symbol.dispose]: () => {} }),
  };
}

function fakeLocator(wire: types.Locator): Locator {
  return new Locator(fakeHost(wire));
}

// Covers: story:11-78, story:11-80
describe("locator wire builders", () => {
  test("locatorOnPage builds CSS/XPath root and optional filter step", () => {
    const simple = locatorOnPage("page-1", "#name", undefined, idOfLocator);
    expect(simple).toEqual({ pageId: "page-1", selector: "#name" });

    const filtered = locatorOnPage(
      "page-1",
      "li.quote",
      { hasText: /cleo/im, visible: true },
      idOfLocator,
    );
    expect(filtered).toEqual({
      pageId: "page-1",
      selector: "li.quote",
      steps: [
        {
          kind: "filter",
          hasText: { pattern: "cleo", flags: "im" },
          visible: true,
        },
      ],
    });
  });

  test("semantic constructors build LocatorBy variants with exact and regex", () => {
    const role = locatorByOnPage(
      "page-1",
      byRole("button", { name: /^Search$/i, disabled: false, level: 2 }),
    );
    expect(role).toEqual({
      pageId: "page-1",
      selector: "",
      by: {
        kind: "role",
        role: "button",
        name: { pattern: "^Search$", flags: "i" },
        disabled: false,
        level: 2,
      },
    });

    const label = locatorByOnPage("page-1", byText("label", "Author", { exact: true }));
    expect(label).toEqual({
      pageId: "page-1",
      selector: "",
      by: { kind: "label", text: "Author", exact: true },
    });

    const testId = locatorByOnPage("page-1", byTestId(/card-\d+/));
    expect(testId).toEqual({
      pageId: "page-1",
      selector: "",
      by: { kind: "test_id", testId: { pattern: "card-\\d+" } },
    });
  });

  test("composition appends child, filter, and, or, first, last, nth steps immutably", () => {
    const base = locatorOnPage("page-1", "article", undefined, idOfLocator);
    const child = locatorChild(base, ".title", undefined, idOfLocator);
    const byChild = locatorByChild(base, byText("text", "Read more"));
    const combined = locatorCombine(base, "and", fakeLocator(byChild), idOfLocator);
    const unioned = locatorCombine(base, "or", fakeLocator(child), idOfLocator);
    const filtered = locatorFilter(
      base,
      { has: fakeLocator(child), hasNotText: "draft" },
      idOfLocator,
    );
    const picked = locatorPick(
      locatorPick(locatorPick(base, { kind: "first" }), { kind: "last" }),
      { kind: "nth", index: -1 },
    );

    expect(base.steps).toBeUndefined();
    expect(child.steps).toEqual([{ kind: "locator", locator: { selector: ".title" } }]);
    expect(byChild.steps).toEqual([
      { kind: "locator", locator: { by: { kind: "text", text: "Read more" } } },
    ]);
    expect(combined.steps).toEqual([
      {
        kind: "and",
        locator: {
          selector: "article",
          steps: [{ kind: "locator", locator: { by: { kind: "text", text: "Read more" } } }],
        },
      },
    ]);
    expect(unioned.steps).toEqual([
      {
        kind: "or",
        locator: {
          selector: "article",
          steps: [{ kind: "locator", locator: { selector: ".title" } }],
        },
      },
    ]);
    expect(filtered.steps).toEqual([
      {
        kind: "filter",
        has: {
          selector: "article",
          steps: [{ kind: "locator", locator: { selector: ".title" } }],
        },
        hasNotText: "draft",
      },
    ]);
    expect(picked.steps).toEqual([{ kind: "first" }, { kind: "last" }, { kind: "nth", index: -1 }]);
  });

  test("selectOptionsOnWire normalizes string, object, and array inputs", () => {
    expect(selectOptionsOnWire("inspirational")).toEqual([{ value: "inspirational" }]);
    expect(selectOptionsOnWire({ label: "Cleo Marsh" })).toEqual([{ label: "Cleo Marsh" }]);
    expect(selectOptionsOnWire(["a", { index: 2 }])).toEqual([{ value: "a" }, { index: 2 }]);
    expect(selectOptionsOnWire([])).toEqual([]);
  });

  test("secret() creates a SecretPlaceholder that never constructs directly or serializes to JSON", () => {
    const placeholder = secret("account_pw");
    expect(placeholder).toBeInstanceOf(SecretPlaceholder);
    expect(placeholder.name).toBe("account_pw");
    expect(placeholder.toString()).toBe('SecretPlaceholder("account_pw")');
    expect(textInputOnWire("plain")).toEqual(["plain", undefined]);
    expect(textInputOnWire(placeholder)).toEqual(["", "account_pw"]);
    expect(() => Reflect.construct(SecretPlaceholder, ["x"])).toThrow(TypeError);
    expect(() => JSON.stringify(placeholder)).toThrow(TypeError);
    expect(() => JSON.stringify({ password: placeholder })).toThrow(TypeError);
  });
});
