// URL regular expression translation to the engine's Rust `regex` syntax
// (ADRs 0081, 0117 and 0120; #1300 and #3707).
import { PatternUnsupportedError } from "./generated/errors.ts";
import type { PatternConstruct, UrlMatcher } from "./generated/types.ts";
import { markLocalValidation } from "./goodfetch-error.ts";

/** What the wire accepts for a crawl's link pattern: a glob string or a tagged `UrlMatcher`. */
export type WireLinkPattern = string | UrlMatcher;

const ASCII_PUNCTUATION = /^[!"#$%&'()*+,\-./:;<=>?@[\\\]^_`{|}~]$/;
const HEX_QUAD = /^[0-9A-Fa-f]{4}$/;
const HEX_RUN = /^[0-9A-Fa-f]+$/;

interface EscapeTranslation {
  readonly text: string;
  readonly nextIndex: number;
  readonly isClassShorthand: boolean;
}

interface ClassAtom {
  readonly text: string;
  readonly isRawHyphen: boolean;
  readonly isClassShorthand: boolean;
}

function unsupported(
  regex: RegExp,
  construct: PatternConstruct,
  description: string,
): PatternUnsupportedError {
  const pattern = regex.toString();
  const fix =
    "Use a regular expression supported by the engine (no look-around, back-references, or `v` flag), or filter links in code.";
  return markLocalValidation(
    new PatternUnsupportedError(
      `the URL pattern ${pattern} uses ${description}, which the engine cannot match`,
      {
        fix,
        details: { pattern, construct, fix },
      },
    ),
  );
}

/** Whether `ch` is an ASCII decimal digit (`0`-`9`). */
function isAsciiDigit(ch: string | undefined): boolean {
  return ch !== undefined && ch >= "0" && ch <= "9";
}

/** Translates a JS `\uXXXX`, `\u{...}`, `\p{...}`, `\cX`, `\xHH`, or `\0` escape starting at `escapeIndex` (the char after `\`). */
function translateSpecialEscape(
  source: string,
  escapeIndex: number,
  regex: RegExp,
): EscapeTranslation | undefined {
  const ch = source[escapeIndex];
  if (ch === "u") {
    if (regex.unicode && source[escapeIndex + 1] === "{") {
      const close = source.indexOf("}", escapeIndex + 2);
      if (close !== -1) {
        const hex = source.slice(escapeIndex + 2, close);
        if (HEX_RUN.test(hex)) {
          const codePoint = Number.parseInt(hex, 16);
          if (codePoint >= 0xd800 && codePoint <= 0xdfff) {
            throw unsupported(regex, "other", "a UTF-16 surrogate escape");
          }
          const trimmed = hex.replace(/^0+/, "") || "0";
          return { text: `\\x{${trimmed}}`, nextIndex: close + 1, isClassShorthand: false };
        }
      }
    }
    const quad = source.slice(escapeIndex + 1, escapeIndex + 5);
    if (HEX_QUAD.test(quad)) {
      const code = Number.parseInt(quad, 16);
      if (code >= 0xd800 && code <= 0xdbff) {
        if (regex.unicode && source[escapeIndex + 5] === "\\" && source[escapeIndex + 6] === "u") {
          const lowQuad = source.slice(escapeIndex + 7, escapeIndex + 11);
          if (HEX_QUAD.test(lowQuad)) {
            const low = Number.parseInt(lowQuad, 16);
            if (low >= 0xdc00 && low <= 0xdfff) {
              const codePoint = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
              return {
                text: `\\x{${codePoint.toString(16).toUpperCase()}}`,
                nextIndex: escapeIndex + 11,
                isClassShorthand: false,
              };
            }
          }
        }
        throw unsupported(regex, "other", "an unpaired UTF-16 surrogate escape");
      }
      if (code >= 0xdc00 && code <= 0xdfff) {
        throw unsupported(regex, "other", "an unpaired UTF-16 surrogate escape");
      }
      return { text: `\\x{${quad}}`, nextIndex: escapeIndex + 5, isClassShorthand: false };
    }
  }
  if (ch === "x") {
    const pair = source.slice(escapeIndex + 1, escapeIndex + 3);
    if (/^[0-9A-Fa-f]{2}$/.test(pair)) {
      return { text: `\\x${pair}`, nextIndex: escapeIndex + 3, isClassShorthand: false };
    }
  }
  if (ch === "c") {
    const letter = source[escapeIndex + 1];
    if (letter !== undefined && /^[A-Za-z]$/.test(letter)) {
      const code = (letter.charCodeAt(0) % 32).toString(16).padStart(2, "0");
      return { text: `\\x${code}`, nextIndex: escapeIndex + 2, isClassShorthand: false };
    }
  }
  if (regex.unicode && (ch === "p" || ch === "P") && source[escapeIndex + 1] === "{") {
    const close = source.indexOf("}", escapeIndex + 2);
    if (close !== -1) {
      return {
        text: source.slice(escapeIndex - 1, close + 1),
        nextIndex: close + 1,
        isClassShorthand: true,
      };
    }
  }
  if (ch === "0") {
    if (isAsciiDigit(source[escapeIndex + 1])) {
      throw unsupported(regex, "other", "a legacy octal escape");
    }
    return { text: "\\x00", nextIndex: escapeIndex + 1, isClassShorthand: false };
  }
  return undefined;
}

/** Translates one escape sequence inside a `[...]` character class. */
function translateClassEscape(
  source: string,
  escapeIndex: number,
  regex: RegExp,
): EscapeTranslation {
  const special = translateSpecialEscape(source, escapeIndex, regex);
  if (special !== undefined) {
    return special;
  }
  const ch = source[escapeIndex];
  if (ch === undefined) {
    return { text: "\\", nextIndex: escapeIndex, isClassShorthand: false };
  }
  if (ch >= "1" && ch <= "7") {
    throw unsupported(regex, "other", "a legacy octal escape");
  }
  switch (ch) {
    case "d":
      return { text: "0-9", nextIndex: escapeIndex + 1, isClassShorthand: true };
    case "w":
      return { text: "0-9A-Za-z_", nextIndex: escapeIndex + 1, isClassShorthand: true };
    case "s":
      return { text: "\\t\\n\\x0B\\f\\r ", nextIndex: escapeIndex + 1, isClassShorthand: true };
    case "D":
      return { text: "[^0-9]", nextIndex: escapeIndex + 1, isClassShorthand: true };
    case "W":
      return { text: "[^0-9A-Za-z_]", nextIndex: escapeIndex + 1, isClassShorthand: true };
    case "S":
      return {
        text: "[^\\t\\n\\x0B\\f\\r ]",
        nextIndex: escapeIndex + 1,
        isClassShorthand: true,
      };
    case "b":
      return { text: "\\x08", nextIndex: escapeIndex + 1, isClassShorthand: false };
    case "n":
    case "r":
    case "t":
    case "f":
    case "v":
      return { text: `\\${ch}`, nextIndex: escapeIndex + 1, isClassShorthand: false };
    case "/":
      return { text: "/", nextIndex: escapeIndex + 1, isClassShorthand: false };
    default:
      return {
        text: ASCII_PUNCTUATION.test(ch) ? `\\${ch}` : ch,
        nextIndex: escapeIndex + 1,
        isClassShorthand: false,
      };
  }
}

/** Translates a non-empty `[...]` character class starting right after `[`. */
function translateCharClass(
  source: string,
  startIndex: number,
  regex: RegExp,
): readonly [text: string, nextIndex: number] {
  let i = startIndex;
  let negated = false;
  if (source[i] === "^") {
    negated = true;
    i += 1;
  }

  const atoms: ClassAtom[] = [];
  while (i < source.length) {
    const ch = source[i] ?? "";
    if (ch === "\\") {
      const translated = translateClassEscape(source, i + 1, regex);
      atoms.push({
        text: translated.text,
        isRawHyphen: false,
        isClassShorthand: translated.isClassShorthand,
      });
      i = translated.nextIndex;
      continue;
    }
    if (ch === "]") {
      i += 1;
      break;
    }
    if (ch === "[") {
      atoms.push({ text: "\\[", isRawHyphen: false, isClassShorthand: false });
      i += 1;
      continue;
    }
    if (ch === "-") {
      atoms.push({ text: "\\-", isRawHyphen: true, isClassShorthand: false });
      i += 1;
      continue;
    }
    if (ch === "&" || ch === "~") {
      atoms.push({ text: `\\${ch}`, isRawHyphen: false, isClassShorthand: false });
      i += 1;
      continue;
    }
    atoms.push({ text: ch, isRawHyphen: false, isClassShorthand: false });
    i += 1;
  }

  let out = negated ? "[^" : "[";
  let k = 0;
  while (k < atoms.length) {
    const left = atoms[k];
    if (left === undefined) {
      break;
    }
    const mid = atoms[k + 1];
    const right = atoms[k + 2];
    if (mid !== undefined && mid.isRawHyphen && right !== undefined) {
      if (!left.isClassShorthand && !right.isClassShorthand) {
        out += `${left.text}-${right.text}`;
      } else {
        out += `${left.text}\\-${right.text}`;
      }
      k += 3;
    } else {
      out += left.text;
      k += 1;
    }
  }
  out += "]";
  return [out, i];
}

/** Translates one escape sequence outside a character class. */
function translateOuterEscape(
  source: string,
  escapeIndex: number,
  regex: RegExp,
): readonly [text: string, nextIndex: number] {
  const special = translateSpecialEscape(source, escapeIndex, regex);
  if (special !== undefined) {
    return [special.text, special.nextIndex];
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
  let afterQuantifier = false;
  let i = 0;

  while (i < source.length) {
    const ch = source[i] ?? "";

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
      const [classText, next] = translateCharClass(source, i + 1, regex);
      out += classText;
      afterQuantifier = false;
      i = next;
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
      out += "\\{";
      afterQuantifier = false;
      i += 1;
      continue;
    }
    if (ch === "}") {
      out += "\\}";
      afterQuantifier = false;
      i += 1;
      continue;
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
