// Unit tests for locator constructors, combinators, `TextMatch`, and `all()` (ADR 0085).
import { describe, expect, test } from "vitest";
import { PatternUnsupportedError } from "./generated/errors.ts";
import { idOfLocator, Page, Session } from "./generated/handles.ts";
import type { CollieOperationTypes } from "./generated/operations.ts";
import type { HandleHost, RunCopyConnection } from "./handle.ts";
import { pauseUntilOnWire } from "./locator.ts";
import type * as types from "./generated/types.ts";

interface RecordedCall {
  readonly operation: string;
  readonly params: unknown;
}

function fakeHost<Id>(
  id: Id,
  calls: RecordedCall[],
  countAnswer = 0,
): HandleHost<Id, CollieOperationTypes> {
  const connection: RunCopyConnection = {
    engine: () => ({ kind: "attached" }),
    stream: () => {
      throw new Error("unexpected stream");
    },
  };
  const answers: Partial<{
    [Name in keyof CollieOperationTypes]: CollieOperationTypes[Name]["result"];
  }> = {
    "locator.count": { count: countAnswer },
    "page.pause": { resolvedBy: "condition", waited: 0 },
  };
  return {
    id,
    connection,
    child: <ChildId>(childId: ChildId) => fakeHost(childId, calls, countAnswer),
    call: async (operation, params) => {
      calls.push({ operation, params });
      const answer = answers[operation];
      if (answer === undefined) {
        throw new Error(`unexpected operation: ${operation}`);
      }
      return answer;
    },
    raw: async () => {
      throw new Error("unexpected raw");
    },
    close: async () => {},
    listen: () => {
      throw new Error("unexpected listen");
    },
    listenPublished: () => {
      throw new Error("unexpected listenPublished");
    },
    waitEvent: () => {
      throw new Error("unexpected waitEvent");
    },
  };
}

function makePage(calls: RecordedCall[] = [], countAnswer = 0): Page {
  const session = new Session(fakeHost("sess-1", calls, countAnswer));
  return new Page(fakeHost("page-1", calls, countAnswer), session);
}

describe("locator constructors and combinators", () => {
  test("builds all seven semantic constructors on Page with selector empty", () => {
    const page = makePage();

    expect(
      idOfLocator(
        page.getByRole("button", {
          name: /save/i,
          exact: true,
          checked: false,
          disabled: false,
          expanded: true,
          includeHidden: true,
          level: 2,
          pressed: false,
          selected: true,
        }),
      ),
    ).toEqual({
      pageId: "page-1",
      selector: "",
      by: {
        kind: "role",
        role: "button",
        name: { pattern: "save", flags: "i" },
        exact: true,
        checked: false,
        disabled: false,
        expanded: true,
        includeHidden: true,
        level: 2,
        pressed: false,
        selected: true,
      },
    } satisfies types.Locator);

    expect(idOfLocator(page.getByText("Hello", { exact: true }))).toEqual({
      pageId: "page-1",
      selector: "",
      by: { kind: "text", text: "Hello", exact: true },
    });
    expect(idOfLocator(page.getByLabel(/email/))).toEqual({
      pageId: "page-1",
      selector: "",
      by: { kind: "label", text: { pattern: "email" } },
    });
    expect(idOfLocator(page.getByPlaceholder("Search..."))).toEqual({
      pageId: "page-1",
      selector: "",
      by: { kind: "placeholder", text: "Search..." },
    });
    expect(idOfLocator(page.getByAltText("Logo", { exact: false }))).toEqual({
      pageId: "page-1",
      selector: "",
      by: { kind: "alt_text", text: "Logo", exact: false },
    });
    expect(idOfLocator(page.getByTitle("Close"))).toEqual({
      pageId: "page-1",
      selector: "",
      by: { kind: "title", text: "Close" },
    });
    expect(idOfLocator(page.getByTestId("submit-btn"))).toEqual({
      pageId: "page-1",
      selector: "",
      by: { kind: "test_id", testId: "submit-btn" },
    });
  });

  test("chains nested constructors and combinators without mutating the base locator", () => {
    const page = makePage();
    const base = page.locator("ul");
    const composed = base
      .locator("li")
      .getByRole("link", { name: "Details" })
      .getByText("Open")
      .getByLabel("Row")
      .getByPlaceholder("Filter")
      .getByAltText("Icon")
      .getByTitle("Info")
      .getByTestId(/^row-/)
      .filter({
        hasText: "Active",
        hasNotText: /archived/i,
        has: page.locator(".badge"),
        hasNot: page.getByTestId("disabled"),
        visible: true,
      })
      .and(page.locator(".selected"))
      .or(page.getByRole("button", { name: "Fallback" }))
      .first()
      .last()
      .nth(-1);

    expect(idOfLocator(base)).toEqual({ pageId: "page-1", selector: "ul" });
    expect(idOfLocator(composed)).toEqual({
      pageId: "page-1",
      selector: "ul",
      steps: [
        { kind: "locator", locator: { selector: "li" } },
        { kind: "locator", locator: { by: { kind: "role", role: "link", name: "Details" } } },
        { kind: "locator", locator: { by: { kind: "text", text: "Open" } } },
        { kind: "locator", locator: { by: { kind: "label", text: "Row" } } },
        { kind: "locator", locator: { by: { kind: "placeholder", text: "Filter" } } },
        { kind: "locator", locator: { by: { kind: "alt_text", text: "Icon" } } },
        { kind: "locator", locator: { by: { kind: "title", text: "Info" } } },
        { kind: "locator", locator: { by: { kind: "test_id", testId: { pattern: "^row-" } } } },
        {
          kind: "filter",
          hasText: "Active",
          hasNotText: { pattern: "archived", flags: "i" },
          has: { selector: ".badge" },
          hasNot: { by: { kind: "test_id", testId: "disabled" } },
          visible: true,
        },
        { kind: "and", locator: { selector: ".selected" } },
        { kind: "or", locator: { by: { kind: "role", role: "button", name: "Fallback" } } },
        { kind: "first" },
        { kind: "last" },
        { kind: "nth", index: -1 },
      ],
    });
  });

  test("all() sends locator.count once and returns nth(0..n-1) locators", async () => {
    const calls: RecordedCall[] = [];
    const page = makePage(calls, 3);
    const items = page.locator("li");
    const all = await items.all();

    expect(calls).toEqual([
      {
        operation: "locator.count",
        params: { locator: { pageId: "page-1", selector: "li" } },
      },
    ]);
    expect(all.map((loc) => idOfLocator(loc))).toEqual([
      { pageId: "page-1", selector: "li", steps: [{ kind: "nth", index: 0 }] },
      { pageId: "page-1", selector: "li", steps: [{ kind: "nth", index: 1 }] },
      { pageId: "page-1", selector: "li", steps: [{ kind: "nth", index: 2 }] },
    ]);
  });

  test("pauseUntilOnWire and page.pause({ until }) translate every PauseUntilInput form", async () => {
    const calls: RecordedCall[] = [];
    const page = makePage(calls);
    const plain = page.locator("#dashboard-ready");
    const semantic = page.getByRole("button", { name: "Continue" }).first();

    expect(pauseUntilOnWire(undefined)).toBeUndefined();
    expect(pauseUntilOnWire(null)).toBeNull();
    expect(pauseUntilOnWire("**/dashboard**")).toEqual({
      kind: "url",
      url: { kind: "glob", pattern: "**/dashboard**" },
    });
    expect(pauseUntilOnWire(/\/dashboard$/i)).toEqual({
      kind: "url",
      url: { kind: "regex", pattern: "(?i:/dashboard$)" },
    });
    expect(pauseUntilOnWire({ kind: "glob", pattern: "**/account" })).toEqual({
      kind: "url",
      url: { kind: "glob", pattern: "**/account" },
    });
    expect(pauseUntilOnWire({ kind: "regex", pattern: "/account$" })).toEqual({
      kind: "url",
      url: { kind: "regex", pattern: "/account$" },
    });
    expect(pauseUntilOnWire(plain)).toEqual({
      kind: "visible",
      locator: { selector: "#dashboard-ready" },
    });
    expect(pauseUntilOnWire(semantic)).toEqual({
      kind: "visible",
      locator: {
        by: { kind: "role", role: "button", name: "Continue" },
        steps: [{ kind: "first" }],
      },
    });
    const wireVisible: types.PauseUntil = { kind: "visible", locator: { selector: ".done" } };
    expect(pauseUntilOnWire(wireVisible)).toBe(wireVisible);
    const wireUrl: types.PauseUntil = { kind: "url", url: { kind: "glob", pattern: "**/done" } };
    expect(pauseUntilOnWire(wireUrl)).toBe(wireUrl);
    expect(() => pauseUntilOnWire(/(?=lookahead)/)).toThrow(PatternUnsupportedError);

    await page.pause({ until: "**/dashboard**" });
    await page.pause({ until: /\/dashboard$/i });
    await page.pause({ until: { kind: "regex", pattern: "/account$" } });
    await page.pause({ until: semantic });
    await page.pause({ until: wireVisible });
    await page.pause({ until: null });

    expect(calls).toEqual([
      {
        operation: "page.pause",
        params: {
          pageId: "page-1",
          until: { kind: "url", url: { kind: "glob", pattern: "**/dashboard**" } },
        },
      },
      {
        operation: "page.pause",
        params: {
          pageId: "page-1",
          until: { kind: "url", url: { kind: "regex", pattern: "(?i:/dashboard$)" } },
        },
      },
      {
        operation: "page.pause",
        params: {
          pageId: "page-1",
          until: { kind: "url", url: { kind: "regex", pattern: "/account$" } },
        },
      },
      {
        operation: "page.pause",
        params: {
          pageId: "page-1",
          until: {
            kind: "visible",
            locator: {
              by: { kind: "role", role: "button", name: "Continue" },
              steps: [{ kind: "first" }],
            },
          },
        },
      },
      {
        operation: "page.pause",
        params: {
          pageId: "page-1",
          until: { kind: "visible", locator: { selector: ".done" } },
        },
      },
      {
        operation: "page.pause",
        params: {
          pageId: "page-1",
          until: null,
        },
      },
    ]);
  });
});
