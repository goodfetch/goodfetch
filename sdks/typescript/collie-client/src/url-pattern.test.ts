// Unit tests for #1300/#3707 TypeScript RegExp -> Rust `regex` translation
// (ADRs 0081, 0117 and 0120).
// Covers: error:pattern_unsupported
import { describe, expect, test } from "vitest";
import { PatternUnsupportedError } from "./generated/errors.ts";
import { linkPatternOnWire, translateRegExp, translateRegExpsInValue } from "./url-pattern.ts";

describe("translateRegExp", () => {
  test.for([
    { name: "plain literal", input: /\/items\/42/, expected: "/items/42" },
    { name: "i flag", input: /\/about/i, expected: "(?i:/about)" },
    { name: "m flag", input: /^\/about$/m, expected: "(?m:^/about$)" },
    { name: "s flag", input: /a.b/s, expected: "(?s:a.b)" },
    { name: "u flag", input: /\/items/u, expected: "(?u:/items)" },
    { name: "i+m+s+u flags combined", input: /a.b/imsu, expected: "(?imsu:a.b)" },
    { name: "g and y flags ignored", input: /\/items/gy, expected: "/items" },
    { name: "g and y ignored while keeping i", input: /\/items/giy, expected: "(?i:/items)" },
    { name: "d flag ignored", input: /\/items/d, expected: "/items" },
    { name: "ASCII \\d outside class", input: /\/items\/\d+/, expected: "/items/(?-u:\\d)+" },
    { name: "ASCII \\w outside class", input: /\/\w+/, expected: "/(?-u:\\w)+" },
    { name: "ASCII \\s outside class", input: /a\sb/, expected: "a(?-u:\\s)b" },
    { name: "ASCII \\b and \\B", input: /\bshop\B/, expected: "(?-u:\\b)shop(?-u:\\B)" },
    {
      name: "negated \\D \\W \\S",
      input: /\D\W\S/,
      expected: "[^0-9][^0-9A-Za-z_][^\\t\\n\\x0B\\f\\r ]",
    },
    { name: "ASCII shorthand inside class", input: /[\d\w_-]+/, expected: "[0-90-9A-Za-z__-]+" },
    { name: "backspace \\b inside class", input: /[\b]/, expected: "[\\x08]" },
    { name: "null \\0 becomes \\x00", input: /a\0b/, expected: "a\\x00b" },
    { name: "unicode escapes", input: /\u0041\u{1F600}/u, expected: "(?u:\\x{0041}\\x{1F600})" },
    {
      name: "empty and negated empty classes",
      input: new RegExp("[]|[^]"),
      expected: "[a&&b]|(?s:.)",
    },
    { name: "escapes Rust set ops in class", input: /[a&&b~~c[e]/, expected: "[a\\&&b\\~~c\\[e]" },
    { name: "escapes double hyphen in class", input: /[--]/, expected: "[\\--]" },
  ])("translates $name", ({ input, expected }) => {
    expect(translateRegExp(input)).toBe(expected);
  });

  test.for([
    { name: "v flag", input: new RegExp("a", "v"), construct: "other" },
    { name: "positive look-ahead", input: /foo(?=bar)/, construct: "look_around" },
    { name: "negative look-ahead", input: /foo(?!bar)/, construct: "look_around" },
    { name: "positive look-behind", input: /(?<=foo)bar/, construct: "look_around" },
    { name: "negative look-behind", input: /(?<!foo)bar/, construct: "look_around" },
    { name: "numeric back-reference", input: /(a)\1/, construct: "backreference" },
    { name: "named back-reference", input: /(?<x>a)\k<x>/, construct: "backreference" },
  ])("refuses $name with pattern_unsupported", ({ input, construct }) => {
    let caught: unknown;
    try {
      translateRegExp(input);
    } catch (error) {
      caught = error;
    }
    expect(caught).toBeInstanceOf(PatternUnsupportedError);
    expect(caught).toMatchObject({
      code: "pattern_unsupported",
      typedDetails: { construct },
    });
  });
});

describe("linkPatternOnWire and translateRegExpsInValue", () => {
  test("passes glob strings and explicit UrlMatchers through, translates RegExp", () => {
    expect(linkPatternOnWire("**/about")).toBe("**/about");
    expect(linkPatternOnWire({ kind: "glob", pattern: "**/about" })).toEqual({
      kind: "glob",
      pattern: "**/about",
    });
    expect(linkPatternOnWire(/\/items\/\d+/i)).toEqual({
      kind: "regex",
      pattern: "(?i:/items/(?-u:\\d)+)",
    });
  });

  test("translates nested RegExp entries inside settings objects without mutating inputs", () => {
    const input = {
      include: ["**/about", /\/items\/\d+/],
      path_budgets: [{ pattern: /^\/shop\?/i, max_requests: 20 }],
    };
    const wire = translateRegExpsInValue(input);
    expect(wire).toEqual({
      include: ["**/about", { kind: "regex", pattern: "/items/(?-u:\\d)+" }],
      path_budgets: [{ pattern: { kind: "regex", pattern: "(?i:^/shop\\?)" }, max_requests: 20 }],
    });
    expect(input.include[1]).toBeInstanceOf(RegExp);
  });
});
