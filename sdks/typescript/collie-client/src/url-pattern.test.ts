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
    { name: "ASCII shorthand inside class", input: /[\d\w_-]+/, expected: "[0-90-9A-Za-z__\\-]+" },
    { name: "backspace \\b inside class", input: /[\b]/, expected: "[\\x08]" },
    { name: "null \\0 becomes \\x00", input: /a\0b/, expected: "a\\x00b" },
    { name: "unicode escapes", input: /\u0041\u{1F600}/u, expected: "(?u:\\x{0041}\\x{1F600})" },
    {
      name: "empty and negated empty classes",
      input: new RegExp("[]|[^]"),
      expected: "[a&&b]|(?s:.)",
    },
    {
      name: "escapes Rust set ops in class",
      input: /[a&&b~~c[e]/,
      expected: "[a\\&\\&b\\~\\~c\\[e]",
    },
    { name: "escapes double hyphen in class", input: /[--]/, expected: "[\\-\\-]" },
    { name: "escapes triple hyphen in class", input: /[---]/, expected: "[\\--\\-]" },
    { name: "escapes triple ampersand in class", input: /[a&&&b]/, expected: "[a\\&\\&\\&b]" },
    { name: "escapes triple tilde in class", input: /[~~~]/, expected: "[\\~\\~\\~]" },
    { name: "preserves range ending in hyphen", input: /[!--]/, expected: "[!-\\-]" },
    { name: "preserves range ending in hyphen before char", input: /[!--z]/, expected: "[!-\\-z]" },
    { name: "preserves range starting at hyphen", input: /[--0]/, expected: "[\\--0]" },
    { name: "literal hyphen before shorthand class", input: /[a-\d]/, expected: "[a\\-0-9]" },
    {
      name: "literal hyphen before shorthand in range-like position",
      input: /[!-\d]/,
      expected: "[!\\-0-9]",
    },
    { name: "literal hyphen after shorthand class", input: /[\d-a]/, expected: "[0-9\\-a]" },
    {
      name: "non-/u \\u{3} is quantifier on literal u",
      input: new RegExp("\\u{3}"),
      expected: "u{3}",
    },
    {
      name: "non-/u \\u{1,3} is quantifier on literal u",
      input: new RegExp("\\u{1,3}"),
      expected: "u{1,3}",
    },
    { name: "non-/u \\p{L} is literal p{L}", input: new RegExp("\\p{L}"), expected: "p\\{L\\}" },
    {
      name: "non-/u literal braces outside quantifiers are escaped",
      input: new RegExp("a{,2}|b{foo}|c}"),
      expected: "a\\{,2\\}|b\\{foo\\}|c\\}",
    },
    {
      name: "non-/u [\\u{41}] is literal chars",
      input: new RegExp("[\\u{41}]"),
      expected: "[u{41}]",
    },
    {
      name: "/u \\u{00000041} trims leading zeros",
      input: /\u{00000041}/u,
      expected: "(?u:\\x{41})",
    },
    {
      name: "/u \\u{00000000} trims to single zero",
      // oxlint-disable-next-line no-control-regex -- intentionally verifying leading-zero trimming on U+0000.
      input: /\u{00000000}/u,
      expected: "(?u:\\x{0})",
    },
    {
      name: "/u surrogate pair combines to scalar",
      input: /\uD83D\uDE00/u,
      expected: "(?u:\\x{1F600})",
    },
    {
      name: "/u surrogate pair inside class",
      input: /[\uD83D\uDE00]/u,
      expected: "(?u:[\\x{1F600}])",
    },
    { name: "/u unicode property escape", input: /\p{Letter}/u, expected: "(?u:\\p{Letter})" },
    { name: "non-octal \\8 and \\9 inside class", input: new RegExp("[\\8\\9]"), expected: "[89]" },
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
    {
      name: "legacy octal \\1 inside class",
      // oxlint-disable-next-line no-control-regex -- intentionally verifying refusal of legacy octal escape \1 in class.
      input: new RegExp("[\\1]"),
      construct: "other",
    },
    {
      name: "legacy octal \\7 inside class",
      // oxlint-disable-next-line no-control-regex -- intentionally verifying refusal of legacy octal escape \7 in class.
      input: new RegExp("[\\7]"),
      construct: "other",
    },
    {
      name: "legacy octal \\07 inside class",
      input: new RegExp("[\\07]"),
      construct: "other",
    },
    {
      name: "unpaired high surrogate under /u",
      input: new RegExp("\\uD800", "u"),
      construct: "other",
    },
    {
      name: "unpaired low surrogate under /u",
      input: new RegExp("\\uDC00", "u"),
      construct: "other",
    },
    {
      name: "unpaired surrogate without /u",
      input: new RegExp("\\uD83D\\uDE00"),
      construct: "other",
    },
    {
      name: "braced high surrogate \\u{D800} under /u",
      input: new RegExp("\\u{D800}", "u"),
      construct: "other",
    },
    {
      name: "braced low surrogate \\u{DFFF} under /u",
      input: new RegExp("\\u{DFFF}", "u"),
      construct: "other",
    },
    {
      name: "braced surrogate inside class under /u",
      input: new RegExp("[\\u{D800}]", "u"),
      construct: "other",
    },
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
