import { describe, expect, test } from "vitest";
import { toJsonObject, toJsonValue, toRawParams } from "../../../shared/index.ts";

describe("shared adapter toJsonValue", () => {
  test("preserves exact JSON conversion output across nested values", () => {
    const input = {
      text: "hello",
      count: 42,
      active: true,
      empty: null,
      omitted: undefined,
      big: 9007199254740993n,
      nested: {
        items: [1, "two", { keep: "yes", drop: undefined }, null],
      },
    };

    expect(toJsonValue(input)).toEqual({
      text: "hello",
      count: 42,
      active: true,
      empty: null,
      big: "9007199254740993",
      nested: {
        items: [1, "two", { keep: "yes" }, null],
      },
    });
    expect(toJsonObject({ a: 1, b: undefined, c: { d: 2, e: undefined } })).toEqual({
      a: 1,
      c: { d: 2 },
    });
    expect(toRawParams(null)).toEqual({});
    expect(toRawParams([1, 2])).toEqual({});
    expect(toRawParams({ k: "v", skip: undefined })).toEqual({ k: "v" });
  });

  test("traverses each nested object once without intermediate Object.entries/fromEntries copy amplification", () => {
    const ownKeysCalls = new Map<string, number>();
    const propertyGets = new Map<string, number>();

    const track = <T extends Record<string, unknown>>(label: string, target: T): T =>
      new Proxy(target, {
        ownKeys(obj) {
          ownKeysCalls.set(label, (ownKeysCalls.get(label) ?? 0) + 1);
          return Reflect.ownKeys(obj);
        },
        get(obj, prop, receiver) {
          if (typeof prop === "string") {
            const key = `${label}.${prop}`;
            propertyGets.set(key, (propertyGets.get(key) ?? 0) + 1);
          }
          return Reflect.get(obj, prop, receiver);
        },
      });

    const leaf = track("leaf", { value: "ok", missing: undefined });
    const mid = track("mid", { leaf, list: [track("item", { n: 1 })] });
    const root = track("root", { mid });

    const out = toJsonValue(root);
    expect(out).toEqual({ mid: { leaf: { value: "ok" }, list: [{ n: 1 }] } });

    // Single-pass traversal enumerates each object's own keys once and reads each property once.
    expect(ownKeysCalls.get("root")).toBe(1);
    expect(ownKeysCalls.get("mid")).toBe(1);
    expect(ownKeysCalls.get("leaf")).toBe(1);
    expect(ownKeysCalls.get("item")).toBe(1);
    expect(propertyGets.get("leaf.value")).toBe(1);
    expect(propertyGets.get("mid.leaf")).toBe(1);
  });
});
