"""URL regular expression translation to the engine's Rust `regex` syntax.

Implements #1300 and #3707 (ADRs 0081, 0117 and 0120): translates Python
`re.Pattern[str]` flags and constructs into Rust `regex` crate syntax, and
raises `PatternUnsupportedError` (`pattern_unsupported`) naming the construct
for unsupported flags or constructs (look-around, back-references, possessive
quantifiers, atomic or conditional groups, `re.LOCALE`).
"""

from __future__ import annotations

import re
from typing import Any, Literal, NoReturn, cast

from goodfetch_collie_client.generated.errors import PatternUnsupportedError

__all__ = ["link_pattern_on_wire", "translate_regex_pattern"]

_ASCII_PUNCTUATION = frozenset("!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~")
_OCTAL_DIGITS = frozenset("01234567")
_HEX_DIGITS = frozenset("0123456789abcdefABCDEF")
_QUANTIFIER_RE = re.compile(r"\{(?:\d+(?:,\d*)?|,\d+)\}")
_INLINE_FLAGS_RE = re.compile(r"\(\?([aiLmsux]*)(?:-([imsx]+))?([:)])")


def _unsupported(
    pattern: str,
    construct: Literal[
        "look_around", "backreference", "nested_braces", "unmatched_brace", "other"
    ],
    description: str,
) -> NoReturn:
    fix = (
        "Use a regular expression supported by the engine (no look-around, "
        "back-references, possessive quantifiers, or `re.LOCALE`), or filter "
        "links in code."
    )
    raise PatternUnsupportedError(
        f"the URL pattern {pattern!r} uses {description}, "
        "which the engine cannot match",
        fix=fix,
        details={"pattern": pattern, "construct": construct, "fix": fix},
    )


def _read_octal_escape(source: str, escape_index: int) -> tuple[str, int] | None:
    r"""Reads up to 3 octal digits starting at `escape_index`, returning `\xHH`."""
    digits = ""
    i = escape_index
    while i < len(source) and len(digits) < 3 and source[i] in _OCTAL_DIGITS:
        digits += source[i]
        i += 1
    if not digits:
        return None
    code = int(digits, 8) & 0xFF
    return f"\\x{code:02x}", i


def _translate_unicode_escape(source: str, escape_index: int) -> tuple[str, int] | None:
    r"""Translates Python `\uXXXX` or `\UXXXXXXXX` escapes to Rust `\x{...}`."""
    ch = source[escape_index]
    if ch == "u":
        hex_part = source[escape_index + 1 : escape_index + 5]
        if len(hex_part) == 4 and all(c in _HEX_DIGITS for c in hex_part):
            return f"\\x{{{hex_part}}}", escape_index + 5
    if ch == "U":
        hex_part = source[escape_index + 1 : escape_index + 9]
        if len(hex_part) == 8 and all(c in _HEX_DIGITS for c in hex_part):
            trimmed = hex_part.lstrip("0") or "0"
            return f"\\x{{{trimmed}}}", escape_index + 9
    if ch == "x":
        hex_part = source[escape_index + 1 : escape_index + 3]
        if len(hex_part) == 2 and all(c in _HEX_DIGITS for c in hex_part):
            return f"\\x{hex_part}", escape_index + 3
    return None


def _translate_class_escape(
    source: str, escape_index: int, *, ascii_mode: bool
) -> tuple[str, int]:
    if escape_index >= len(source):
        return "\\", escape_index
    unicode_escape = _translate_unicode_escape(source, escape_index)
    if unicode_escape is not None:
        return unicode_escape
    ch = source[escape_index]
    if ch in _OCTAL_DIGITS:
        octal = _read_octal_escape(source, escape_index)
        if octal is not None:
            return octal
    if ch == "b":
        return "\\x08", escape_index + 1
    if ascii_mode:
        ascii_map = {
            "d": "0-9",
            "w": "0-9A-Za-z_",
            "s": "\\t\\n\\x0B\\f\\r ",
            "D": "[^0-9]",
            "W": "[^0-9A-Za-z_]",
            "S": "[^\\t\\n\\x0B\\f\\r ]",
        }
        if ch in ascii_map:
            return ascii_map[ch], escape_index + 1
    if ch in {"d", "w", "s", "D", "W", "S", "a", "f", "n", "r", "t", "v"}:
        return f"\\{ch}", escape_index + 1
    if ch in _ASCII_PUNCTUATION:
        return f"\\{ch}", escape_index + 1
    return ch, escape_index + 1


def _translate_outer_escape(
    source: str, escape_index: int, raw_pattern: str, *, ascii_mode: bool
) -> tuple[str, int]:
    if escape_index >= len(source):
        return "\\", escape_index
    unicode_escape = _translate_unicode_escape(source, escape_index)
    if unicode_escape is not None:
        return unicode_escape
    ch = source[escape_index]
    if ch == "0":
        octal = _read_octal_escape(source, escape_index)
        if octal is not None:
            return octal
    if "1" <= ch <= "9":
        # Three octal digits (e.g. `\101`) are a character escape in Python;
        # one or two digits (`\1`..`\99`) are a numeric back-reference.
        three = source[escape_index : escape_index + 3]
        if len(three) == 3 and all(c in _OCTAL_DIGITS for c in three):
            code = int(three, 8) & 0xFF
            return f"\\x{code:02x}", escape_index + 3
        digits = ch
        if escape_index + 1 < len(source) and source[escape_index + 1].isdigit():
            digits += source[escape_index + 1]
        _unsupported(
            raw_pattern,
            "backreference",
            f"a back-reference (\\{digits})",
        )
    if ch == "Z":
        return "\\z", escape_index + 1
    if ch == "A":
        return "\\A", escape_index + 1
    if ascii_mode:
        ascii_map = {
            "d": "(?-u:\\d)",
            "w": "(?-u:\\w)",
            "s": "(?-u:\\s)",
            "b": "(?-u:\\b)",
            "B": "(?-u:\\B)",
            "D": "[^0-9]",
            "W": "[^0-9A-Za-z_]",
            "S": "[^\\t\\n\\x0B\\f\\r ]",
        }
        if ch in ascii_map:
            return ascii_map[ch], escape_index + 1
    if ch in {"d", "w", "s", "b", "B", "D", "W", "S", "a", "f", "n", "r", "t", "v"}:
        return f"\\{ch}", escape_index + 1
    if ch in _ASCII_PUNCTUATION:
        return f"\\{ch}", escape_index + 1
    return ch, escape_index + 1


def translate_regex_pattern(pattern: re.Pattern[Any]) -> str:
    """Translates a Python `re.Pattern[str]` into Rust `regex` crate syntax.

    Follows #1300 and #3707 (ADRs 0081 and 0120):
    - Keeps Unicode character classes unless `re.ASCII` is set (which maps
      shorthand classes to ASCII via `(?-u:...)` / ASCII ranges).
    - Maps `re.IGNORECASE`, `re.MULTILINE`, `re.DOTALL`, and `re.VERBOSE` to
      inline `i`, `m`, `s`, `x` flags.
    - Refuses `re.LOCALE`, look-around, back-references, possessive
      quantifiers, atomic groups, and conditional groups with
      `PatternUnsupportedError` (`pattern_unsupported`).
    """
    raw = pattern.pattern
    if not isinstance(raw, str):
        _unsupported(repr(raw), "other", "a bytes regular expression")

    flags = pattern.flags
    if flags & re.LOCALE:
        _unsupported(raw, "other", "`re.LOCALE`")

    inline_flags = ""
    if flags & re.IGNORECASE:
        inline_flags += "i"
    if flags & re.MULTILINE:
        inline_flags += "m"
    if flags & re.DOTALL:
        inline_flags += "s"
    if flags & re.VERBOSE:
        inline_flags += "x"

    ascii_mode = bool(flags & re.ASCII)
    verbose = bool(flags & re.VERBOSE)
    # Stack of (ascii_mode, verbose) per open group so scoped flags restore on `)`.
    group_stack: list[tuple[bool, bool]] = []

    out: list[str] = []
    in_class = False
    class_start = False
    after_quantifier = False
    i = 0
    length = len(raw)

    while i < length:
        ch = raw[i]
        if in_class:
            if ch == "\\":
                text, i = _translate_class_escape(raw, i + 1, ascii_mode=ascii_mode)
                out.append(text)
                class_start = False
                continue
            if ch == "]" and not class_start:
                out.append("]")
                in_class = False
                after_quantifier = False
                i += 1
                continue
            if ch == "]" and class_start:
                out.append("\\]")
                class_start = False
                i += 1
                continue
            if ch == "[":
                out.append("\\[")
                class_start = False
                i += 1
                continue
            if ch in {"&", "-", "~"} and i + 1 < length and raw[i + 1] == ch:
                out.append(f"\\{ch}{ch}")
                class_start = False
                i += 2
                continue
            out.append(ch)
            class_start = False
            i += 1
            continue

        if verbose and ch == "#":
            end = raw.find("\n", i)
            if end == -1:
                out.append(raw[i:])
                break
            out.append(raw[i : end + 1])
            i = end + 1
            continue

        if ch == "\\":
            text, i = _translate_outer_escape(raw, i + 1, raw, ascii_mode=ascii_mode)
            out.append(text)
            after_quantifier = False
            continue

        if ch == "[":
            out.append("[")
            in_class = True
            class_start = True
            after_quantifier = False
            i += 1
            if i < length and raw[i] == "^":
                out.append("^")
                i += 1
            continue

        if ch == "(":
            if i + 1 < length and raw[i + 1] == "?":
                rest = raw[i + 2 :]
                if rest.startswith(("=", "!")):
                    _unsupported(raw, "look_around", "look-around (a look-ahead)")
                if rest.startswith(("<=", "<!")):
                    _unsupported(raw, "look_around", "look-around (a look-behind)")
                if rest.startswith("P="):
                    _unsupported(
                        raw, "backreference", "a named back-reference ((?P=...))"
                    )
                if rest.startswith(">"):
                    _unsupported(raw, "other", "an atomic group ((?>...))")
                if rest.startswith("("):
                    _unsupported(raw, "other", "a conditional group ((?(...)))")
                if rest.startswith("#"):
                    close = raw.find(")", i + 3)
                    if close == -1:
                        _unsupported(raw, "other", "an unclosed comment group")
                    i = close + 1
                    continue
                flag_match = _INLINE_FLAGS_RE.match(raw, i)
                if flag_match is not None:
                    added = flag_match.group(1) or ""
                    removed = flag_match.group(2) or ""
                    terminator = flag_match.group(3)
                    if "L" in added:
                        _unsupported(raw, "other", "the inline `L` (`re.LOCALE`) flag")
                    next_ascii = ascii_mode
                    if "a" in added:
                        next_ascii = True
                    elif "u" in added:
                        next_ascii = False
                    next_verbose = verbose
                    if "x" in added:
                        next_verbose = True
                    elif "x" in removed:
                        next_verbose = False
                    rust_added = "".join(f for f in added if f in "imsx")
                    rust_removed = "".join(f for f in removed if f in "imsx")
                    neg = f"-{rust_removed}" if rust_removed else ""
                    flag_spec = rust_added + neg
                    if terminator == ":":
                        group_stack.append((ascii_mode, verbose))
                        ascii_mode = next_ascii
                        verbose = next_verbose
                        out.append(f"(?{flag_spec}:" if flag_spec else "(?:")
                    else:
                        ascii_mode = next_ascii
                        verbose = next_verbose
                        if flag_spec:
                            out.append(f"(?{flag_spec})")
                    after_quantifier = False
                    i = flag_match.end()
                    continue
            group_stack.append((ascii_mode, verbose))
            out.append("(")
            after_quantifier = False
            i += 1
            continue

        if ch == ")":
            if group_stack:
                ascii_mode, verbose = group_stack.pop()
            out.append(")")
            after_quantifier = False
            i += 1
            continue

        if ch == "+" and after_quantifier:
            _unsupported(raw, "other", "a possessive quantifier")

        if ch in {"*", "+"}:
            out.append(ch)
            after_quantifier = True
            i += 1
            continue

        if ch == "?":
            out.append(ch)
            after_quantifier = not after_quantifier
            i += 1
            continue

        if ch == "{":
            quant_match = _QUANTIFIER_RE.match(raw, i)
            if quant_match is not None:
                out.append(quant_match.group(0))
                after_quantifier = True
                i = quant_match.end()
                continue

        out.append(ch)
        after_quantifier = False
        i += 1

    body = "".join(out)
    if not inline_flags:
        return body
    suffix = "\n" if "x" in inline_flags and not body.endswith("\n") else ""
    return f"(?{inline_flags}:{body}{suffix})"


def link_pattern_on_wire(pattern: object) -> object:
    """Converts a glob string, `re.Pattern`, or wire matcher into wire form."""
    if isinstance(pattern, re.Pattern):
        raw = cast("re.Pattern[str] | re.Pattern[bytes]", pattern)
        if not isinstance(raw.pattern, str):
            msg = "URL regex patterns must be compiled from str, not bytes"
            raise TypeError(msg)
        return {
            "kind": "regex",
            "pattern": translate_regex_pattern(raw),
        }
    return pattern
