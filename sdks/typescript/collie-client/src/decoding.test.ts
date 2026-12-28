// A response's body as text and as JSON (ADR 0119), decoded from the canonical
// WHATWG Encoding name the engine resolved on `BodyHandle.encoding`: `decode`
// covers runtime edge cases and UTF-8 fallback, and `jsonOf` decodes UTF-8
// ignoring a leading BOM. Encoding precedence and HTML5 prescan tests live in
// Rust's `goodfetch-encoding` crate and Engine tests.
import { describe, expect, test } from "vitest";
import { decode, jsonOf } from "./decoding.ts";

/** 日本語 in `Shift_JIS`. */
const SHIFT_JIS_BYTES = [0x93, 0xfa, 0x96, 0x7b, 0x8c, 0xea];

/** `é` in windows-1252. */
const E_ACUTE = 0xe9;

/** The bytes of `parts`: a string's in UTF-8, a number's as one byte, an array's as its bytes. */
function bytes(...parts: readonly (string | number | readonly number[])[]): Uint8Array {
  const encoder = new TextEncoder();
  return Uint8Array.from(
    parts.flatMap((part) =>
      typeof part === "string"
        ? [...encoder.encode(part)]
        : typeof part === "number"
          ? [part]
          : [...part],
    ),
  );
}

describe("decode", () => {
  test.for([
    ["a UTF-8 BOM is left out", [0xef, 0xbb, 0xbf, 0x63, 0x61, 0x66, 0xc3, 0xa9], "UTF-8", "café"],
    ["a UTF-16 BOM is left out", [0xff, 0xfe, 0x61, 0x00], "UTF-16LE", "a"],
    ["a UTF-16BE BOM is left out", [0xfe, 0xff, 0x00, 0x61], "UTF-16BE", "a"],
    ["Shift_JIS", SHIFT_JIS_BYTES, "Shift_JIS", "日本語"],
    ["a C1 control", [0x80, 0x81], "windows-1252", "€\u0081"],
    ["the standard's KOI8-U", [0xae], "KOI8-U", "ў"],
    ["x-user-defined", [0xf8], "x-user-defined", String.fromCharCode(0xf7f8)],
    [
      "x-user-defined keeps ASCII and maps high bytes",
      [0x41, 0x80, 0xff],
      "x-user-defined",
      "A\uF780\uF7FF",
    ],
    ["empty replacement", [], "replacement", ""],
    ["replacement", [0x61, 0x62, 0x63], "replacement", "\uFFFD"],
    ["a byte the encoding leaves undefined", [0xa1], "ISO-8859-6", "\uFFFD"],
  ] as const)(
    "decodes as the Encoding Standard maps it: %s",
    { tags: ["story:11-85"] },
    ([, body, encoding, decoded]) => {
      expect(decode(bytes(body), encoding)).toBe(decoded);
    },
  );

  test(
    "falls back to UTF-8 when given an unrecognized encoding name",
    { tags: ["story:11-85"] },
    () => {
      expect(decode(bytes([0xef, 0xbb, 0xbf], "café"), "no-such-encoding")).toBe("café");
      expect(decode(bytes(E_ACUTE), "no-such-encoding")).toBe("\uFFFD");
    },
  );
});

describe("jsonOf", () => {
  test(
    "ignores a leading BOM and decodes UTF-8 whatever the charset",
    { tags: ["story:11-85"] },
    () => {
      const body = bytes([0xef, 0xbb, 0xbf], '{"name":"café"}');

      expect(jsonOf(body)).toEqual({ name: "café" });
    },
  );

  test.for(["<html></html>", "[NaN]"])(
    "fails on %s, which is no JSON",
    { tags: ["story:11-85"] },
    (body) => {
      expect(() => jsonOf(bytes(body))).toThrow(SyntaxError);
    },
  );
});
