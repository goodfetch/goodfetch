// URL regular expression translation to the engine's Rust `regex` syntax
// (ADRs 0081, 0117 and 0120; #1300 and #3707).
import { PatternUnsupportedError } from "./generated/errors.ts";
import type { PatternConstruct, UrlMatcher } from "./generated/types.ts";

/** What the wire accepts for a crawl's link pattern: a glob string or a tagged `UrlMatcher`. */
export type WireLinkPattern = string | UrlMatcher;

const ASCII_PUNCTUATION = /^[!"#$%&'()*+,\-./:;<=>?@[\\\]^_`{|}~]$/;
const HEX_QUAD = /^[0-9A-Fa-f]{4}$/;

function unsupported(
  regex: RegExp,
  construct: PatternConstruct,
  description: string,
): PatternUnsupportedError {
  const pattern = regex.toString();
  const fix =
    "Use a regular expression supported by the engine (no look-around, back-references, or `v` flag), or filter links in code.";
  return new PatternUnsupportedError(
    `the URL pattern ${pattern} uses ${description}, which the engine cannot match`,
    {
      fix,
      details: { pattern, construct, fix },
    },
  );
}

/** Whether `ch` is an ASCII decimal digit (`0`-`9`). */
function isAsciiDigit(ch: string | undefined): boolean {
  return ch !== undefined && ch >= "0" && ch <= "9";
}

/** Translates a JS `\uXXXX`, `\u{...}`, `\cX`, or `\xHH` escape starting at `escapeIndex` (the char after `\`). */
function translateSpecialEscape(
  source: string,
  escapeIndex: number,
  regex: RegExp,
): readonly [text: string, nextIndex: number] | undefined {
  const ch = source[escapeIndex];
  if (ch === "u") {
    if (source[escapeIndex + 1] === "{") {
      const close = source.indexOf("}", escapeIndex + 2);
      if (close !== -1) {
        const hex = source.slice(escapeIndex + 2, close);
        return [`\\x{${hex}}`, close + 1];
      }
    }
    const quad = source.slice(escapeIndex + 1, escapeIndex + 5);
    if (HEX_QUAD.test(quad)) {
      return [`\\x{${quad}}`, escapeIndex + 5];
    }
  }
  if (ch === "x") {
    const pair = source.slice(escapeIndex + 1, escapeIndex + 3);
    if (/^[0-9A-Fa-f]{2}$/.test(pair)) {
      return [`\\x${pair}`, escapeIndex + 3];
    }
  }
  if (ch === "c") {
    const letter = source[escapeIndex + 1];
    if (letter !== undefined && /^[A-Za-z]$/.test(letter)) {
      const code = (letter.charCodeAt(0) % 32).toString(16).padStart(2, "0");
      return [`\\x${code}`, escapeIndex + 2];
    }
  }
  if ((ch === "p" || ch === "P") && source[escapeIndex + 1] === "{") {
    const close = source.indexOf("}", escapeIndex + 2);
    if (close !== -1) {
      return [source.slice(escapeIndex - 1, close + 1), close + 1];
    }
  }
  if (ch === "0") {
    if (isAsciiDigit(source[escapeIndex + 1])) {
      throw unsupported(regex, "other", "a legacy octal escape");
    }
    return ["\\x00", escapeIndex + 1];
  }
  return undefined;
}

/** Translates one escape sequence inside a `[...]` character class. */
function translateClassEscape(
  source: string,
  escapeIndex: number,
  regex: RegExp,
): readonly [text: string, nextIndex: number] {
  const special = translateSpecialEscape(source, escapeIndex, regex);
  if (special !== undefined) {
    return special;
  }
  const ch = source[escapeIndex];
  if (ch === undefined) {
    return ["\\", escapeIndex];
  }
  switch (ch) {
    case "d":
      return ["0-9", escapeIndex + 1];
    case "w":
      return ["0-9A-Za-z_", escapeIndex + 1];
    case "s":
      return ["\\t\\n\\x0B\\f\\r ", escapeIndex + 1];
    case "D":
      return ["[^0-9]", escapeIndex + 1];
    case "W":
      return ["[^0-9A-Za-z_]", escapeIndex + 1];
    case "S":
      return ["[^\\t\\n\\x0B\\f\\r ]", escapeIndex + 1];
    case "b":
      return ["\\x08", escapeIndex + 1];
    case "n":
    case "r":
    case "t":
    case "f":
    case "v":
      return [`\\${ch}`, escapeIndex + 1];
    case "/":
      return ["/", escapeIndex + 1];
    default:
      return [ASCII_PUNCTUATION.test(ch) ? `\\${ch}` : ch, escapeIndex + 1];
  }
}

/** Translates one escape sequence outside a character class. */
function translateOuterEscape(
  source: string,
  escapeIndex: number,
  regex: RegExp,
): readonly [text: string, nextIndex: number] {
  const special = translateSpecialEscape(source, escapeIndex, regex);
  if (special !== undefined) {
    return special;
  }
  const ch = source[escapeIndex];
  if (ch === undefined) {
    return ["\\", escapeIndex];
  }
  if (ch >= "1" && ch <= "9") {
    throw unsupported(regex, "backreference", `a back-reference (\\${ch})`);
  }
  if (ch === "k" && source[escapeIndex + 1] === "<") {
    throw unsupported(regex, "backreference", "a named back-reference (\\k<...>)");
  }
  switch (ch) {
    case "d":
      return ["(?-u:\\d)", escapeIndex + 1];
    case "w":
      return ["(?-u:\\w)", escapeIndex + 1];
    case "s":
      return ["(?-u:\\s)", escapeIndex + 1];
    case "b":
      return ["(?-u:\\b)", escapeIndex + 1];
    case "B":
      return ["(?-u:\\B)", escapeIndex + 1];
    case "D":
      return ["[^0-9]", escapeIndex + 1];
    case "W":
      return ["[^0-9A-Za-z_]", escapeIndex + 1];
    case "S":
      return ["[^\\t\\n\\x0B\\f\\r ]", escapeIndex + 1];
    case "n":
    case "r":
    case "t":
    case "f":
    case "v":
      return [`\\${ch}`, escapeIndex + 1];
    case "/":
      return ["/", escapeIndex + 1];
    default:
      return [ASCII_PUNCTUATION.test(ch) ? `\\${ch}` : ch, escapeIndex + 1];
  }
}

/**
 * Translates a JavaScript `RegExp` into the engine's Rust `regex` syntax
 * (#1300; ADRs 0081 and 0120):
 * - `i`, `m`, `s`, `u` flags map to inline flags; `g`, `y`, `d` are ignored;
 *   `v` is refused with `pattern_unsupported`.
 * - `\d`, `\w`, `\s`, `\b` (and `\B`, `\D`, `\W`, `\S`) keep JavaScript's ASCII
 *   semantics through `(?-u:...)` / ASCII ranges.
 * - Look-around, back-references, atomic groups and possessive quantifiers
 *   fail with `pattern_unsupported` naming the construct.
 */
export function translateRegExp(regex: RegExp): string {
  let inlineFlags = "";
  for (const flag of regex.flags) {
    if (flag === "v") {
      throw unsupported(regex, "other", "the `v` (`unicodeSets`) flag");
    }
    if (flag === "i" || flag === "m" || flag === "s" || flag === "u") {
      inlineFlags += flag;
    }
    // `g`, `y`, and `d` do not alter pattern matching and are ignored.
  }

  const source = regex.source;
  let out = "";
  let inClass = false;
  let afterQuantifier = false;
  let i = 0;

  while (i < source.length) {
    const ch = source[i] ?? "";
    if (inClass) {
      if (ch === "\\") {
        const [text, next] = translateClassEscape(source, i + 1, regex);
        out += text;
        i = next;
        continue;
      }
      if (ch === "]") {
        out += "]";
        inClass = false;
        afterQuantifier = false;
        i += 1;
        continue;
      }
      if (ch === "[") {
        out += "\\[";
        i += 1;
        continue;
      }
      if ((ch === "&" || ch === "-" || ch === "~") && source[i + 1] === ch) {
        out += `\\${ch}${ch}`;
        i += 2;
        continue;
      }
      out += ch;
      i += 1;
      continue;
    }

    if (ch === "\\") {
      const [text, next] = translateOuterEscape(source, i + 1, regex);
      out += text;
      afterQuantifier = false;
      i = next;
      continue;
    }

    if (ch === "[") {
      if (source[i + 1] === "]") {
        // JS empty class `[]` matches nothing.
        out += "[a&&b]";
        afterQuantifier = false;
        i += 2;
        continue;
      }
      if (source[i + 1] === "^" && source[i + 2] === "]") {
        // JS `[^]` matches any character including line terminators.
        out += "(?s:.)";
        afterQuantifier = false;
        i += 3;
        continue;
      }
      out += "[";
      inClass = true;
      afterQuantifier = false;
      i += 1;
      if (source[i] === "^") {
        out += "^";
        i += 1;
      }
      continue;
    }

    if (ch === "(" && source[i + 1] === "?") {
      const next = source[i + 2];
      const nextTwo = source.slice(i + 2, i + 4);
      if (next === "=" || next === "!") {
        throw unsupported(regex, "look_around", "look-around (a look-ahead)");
      }
      if (nextTwo === "<=" || nextTwo === "<!") {
        throw unsupported(regex, "look_around", "look-around (a look-behind)");
      }
      if (next === ">") {
        throw unsupported(regex, "other", "an atomic group");
      }
      out += "(";
      afterQuantifier = false;
      i += 1;
      continue;
    }

    if (ch === "+" && afterQuantifier) {
      throw unsupported(regex, "other", "a possessive quantifier");
    }

    if (ch === "*" || ch === "+") {
      out += ch;
      afterQuantifier = true;
      i += 1;
      continue;
    }
    if (ch === "?") {
      out += ch;
      // `?` after a quantifier makes it lazy (`*?`), not a new quantifier base.
      afterQuantifier = !afterQuantifier;
      i += 1;
      continue;
    }
    if (ch === "{") {
      const match = /^\{(\d+)(?:,(\d*))?\}/.exec(source.slice(i));
      if (match !== null) {
        out += match[0];
        afterQuantifier = true;
        i += match[0].length;
        continue;
      }
    }

    out += ch;
    afterQuantifier = false;
    i += 1;
  }

  return inlineFlags.length > 0 ? `(?${inlineFlags}:${out})` : out;
}

/** Converts a glob string, a `RegExp`, or an explicit `UrlMatcher` to its wire `LinkPattern` form. */
export function linkPatternOnWire(pattern: string | RegExp | UrlMatcher): WireLinkPattern {
  if (typeof pattern === "string") {
    return pattern;
  }
  if (pattern instanceof RegExp) {
    return { kind: "regex", pattern: translateRegExp(pattern) };
  }
  return pattern;
}

/** Recursively translates any `RegExp` values inside a settings value into wire `{ kind: "regex", pattern }` matchers. */
export function translateRegExpsInValue(value: unknown): unknown {
  if (value instanceof RegExp) {
    return { kind: "regex", pattern: translateRegExp(value) };
  }
  if (Array.isArray(value)) {
    let changed = false;
    const translated = value.map((item: unknown) => {
      const next = translateRegExpsInValue(item);
      if (next !== item) {
        changed = true;
      }
      return next;
    });
    return changed ? translated : value;
  }
  if (typeof value === "object" && value !== null) {
    const prototype: unknown = Object.getPrototypeOf(value);
    if (prototype !== Object.prototype && prototype !== null) {
      return value;
    }
    let changed = false;
    const out: Record<string, unknown> = {};
    for (const [key, item] of Object.entries(value)) {
      const next = translateRegExpsInValue(item);
      if (next !== item) {
        changed = true;
      }
      Object.defineProperty(out, key, {
        value: next,
        enumerable: true,
        writable: true,
        configurable: true,
      });
    }
    return changed ? out : value;
  }
  return value;
}
