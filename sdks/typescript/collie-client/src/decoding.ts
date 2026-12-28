// A response body's text and JSON (ADR 0119), decoded from the canonical
// WHATWG Encoding name the engine resolved on `BodyHandle.encoding`.
// The platform's `TextDecoder` decodes every canonical name except
// `replacement`, which Node refuses, and `x-user-defined`, which it decodes
// otherwise; a matching BOM is left out and a byte that does not decode
// becomes U+FFFD. JSON is UTF-8 whatever the charset, a leading BOM ignored.
// Rust's `response/decoding.rs` and Python's `_decoding.py` are its twins.

import type { JSONValue } from "./json.ts";

const UTF_8 = "UTF-8";
const X_USER_DEFINED = "x-user-defined";
const REPLACEMENT = "replacement";

/**
 * `body` decoded with `encoding`, the canonical WHATWG Encoding name the
 * engine resolved on `BodyHandle.encoding`: a matching BOM is left out,
 * an undecodable byte becomes U+FFFD, and an unrecognized name falls back
 * to UTF-8.
 */
export function decode(body: Uint8Array, encoding: string): string {
  if (encoding === REPLACEMENT) {
    return body.length === 0 ? "" : "\uFFFD";
  }
  if (encoding === X_USER_DEFINED) {
    let decoded = "";
    for (const byte of body) {
      decoded += String.fromCharCode(byte < 0x80 ? byte : 0xf700 + byte);
    }
    return decoded;
  }
  try {
    return new TextDecoder(encoding).decode(body);
  } catch (error) {
    if (error instanceof RangeError) {
      return new TextDecoder(UTF_8).decode(body);
    }
    throw error;
  }
}

/**
 * `body` as JSON, decoded as UTF-8 whatever its charset, a leading BOM
 * ignored. Throws a `SyntaxError` for a body that is not JSON.
 */
export function jsonOf(body: Uint8Array): JSONValue {
  const parsed: JSONValue = JSON.parse(new TextDecoder(UTF_8).decode(body));
  return parsed;
}
