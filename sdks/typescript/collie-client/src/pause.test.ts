// Unit tests for Human pause `until` input conversion (ADRs 0092 and 0099).
import { describe, expect, test } from "vitest";
import { Page, Session } from "./generated/handles.ts";
import type { CollieOperationTypes } from "./generated/operations.ts";
import type { HandleHost, RunCopyConnection } from "./handle.ts";
import { pauseUntilOnWire } from "./pause.ts";
import type * as types from "./generated/types.ts";

function fakeHost<Id>(id: Id): HandleHost<Id, CollieOperationTypes> {
  const connection: RunCopyConnection = {
    engine: () => ({ kind: "attached" }),
    stream: () => {
      throw new Error("unexpected stream");
    },
  };
  return {
    id,
    connection,
    child: <ChildId>(childId: ChildId) => fakeHost(childId),
    call: async () => {
      throw new Error("unexpected call");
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
  };
}

function makePage(): Page {
  const session = new Session(fakeHost("sess-1"));
  return new Page(fakeHost("page-1"), session);
}

describe("pauseUntilOnWire", () => {
  test("passes undefined and null through unchanged", () => {
    expect(pauseUntilOnWire(undefined)).toBeUndefined();
    expect(pauseUntilOnWire(null)).toBeNull();
  });

  test("converts URL glob string, RegExp, and UrlMatcher to url PauseUntil", () => {
    expect(pauseUntilOnWire("**/account")).toEqual({
      kind: "url",
      url: { kind: "glob", pattern: "**/account" },
    } satisfies types.PauseUntil);

    expect(pauseUntilOnWire(/\/account\/\d+/i)).toEqual({
      kind: "url",
      url: { kind: "regex", pattern: "(?i:/account/(?-u:\\d)+)" },
    } satisfies types.PauseUntil);

    expect(pauseUntilOnWire({ kind: "glob", pattern: "https://example.test/**" })).toEqual({
      kind: "url",
      url: { kind: "glob", pattern: "https://example.test/**" },
    } satisfies types.PauseUntil);

    expect(pauseUntilOnWire({ kind: "regex", pattern: "^https://example\\.test/done$" })).toEqual({
      kind: "url",
      url: { kind: "regex", pattern: "^https://example\\.test/done$" },
    } satisfies types.PauseUntil);
  });

  test("converts plain and composed Locators to visible PauseUntil", () => {
    const page = makePage();

    expect(pauseUntilOnWire(page.locator("#dashboard"))).toEqual({
      kind: "visible",
      selector: "#dashboard",
    } satisfies types.PauseUntil);

    const semantic = page.getByRole("heading", { name: "Welcome" }).first();
    expect(pauseUntilOnWire(semantic)).toEqual({
      kind: "visible",
      by: { kind: "role", role: "heading", name: "Welcome" },
      steps: [{ kind: "first" }],
    } satisfies types.PauseUntil);
  });

  test("passes raw wire PauseUntil values through unchanged", () => {
    const visible: types.PauseUntil = { kind: "visible", selector: "#ready" };
    expect(pauseUntilOnWire(visible)).toBe(visible);

    const url: types.PauseUntil = {
      kind: "url",
      url: { kind: "glob", pattern: "**/dashboard" },
    };
    expect(pauseUntilOnWire(url)).toBe(url);
  });
});
