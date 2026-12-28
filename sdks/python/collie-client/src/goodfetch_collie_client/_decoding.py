"""A response body's text and JSON (ADR 0119), decoded from `BodyHandle.encoding`.

The Engine resolves the response's canonical WHATWG Encoding name once per
stored body in Rust (`goodfetch-encoding`) and returns it on
`BodyHandle.encoding`. This module bridges Python's `codecs` gaps for those
canonical names: UTF-8 / UTF-16LE / UTF-16BE BOM removal, `replacement`,
`x-user-defined`, multi-byte and single-byte WHATWG codec mappings, the
`KOI8-U` and `windows-1255` byte departures, and the `0x80..=0x9F` C1 control
rule for `windows-*` codecs, with a defensive UTF-8 fallback for any
unrecognized name. JSON always decodes as UTF-8 ignoring a leading BOM.
"""

from __future__ import annotations

import codecs
import functools
import json
from typing import TYPE_CHECKING, Final

if TYPE_CHECKING:
    from goodfetch_collie_client.json_values import JSONValue

UTF_8: Final = "UTF-8"
UTF_16LE: Final = "UTF-16LE"
UTF_16BE: Final = "UTF-16BE"
X_USER_DEFINED: Final = "x-user-defined"
REPLACEMENT: Final = "replacement"

_SINGLE_BYTE: Final[dict[str, str]] = {
    "IBM866": "cp866",
    "ISO-8859-2": "iso8859_2",
    "ISO-8859-3": "iso8859_3",
    "ISO-8859-4": "iso8859_4",
    "ISO-8859-5": "iso8859_5",
    "ISO-8859-6": "iso8859_6",
    "ISO-8859-7": "iso8859_7",
    "ISO-8859-8": "iso8859_8",
    "ISO-8859-8-I": "iso8859_8",
    "ISO-8859-10": "iso8859_10",
    "ISO-8859-13": "iso8859_13",
    "ISO-8859-14": "iso8859_14",
    "ISO-8859-15": "iso8859_15",
    "ISO-8859-16": "iso8859_16",
    "KOI8-R": "koi8_r",
    "KOI8-U": "koi8_u",
    "macintosh": "mac_roman",
    "windows-874": "cp874",
    "windows-1250": "cp1250",
    "windows-1251": "cp1251",
    "windows-1252": "cp1252",
    "windows-1253": "cp1253",
    "windows-1254": "cp1254",
    "windows-1255": "cp1255",
    "windows-1256": "cp1256",
    "windows-1257": "cp1257",
    "windows-1258": "cp1258",
    "x-mac-cyrillic": "mac_cyrillic",
}
"""The Python codec of each single-byte encoding."""

_DEPARTURES: Final[dict[str, dict[int, str]]] = {
    "KOI8-U": {0xAE: "ў", 0xBE: "Ў"},
    "windows-1255": {0xCA: "ֺ"},
}
"""The bytes a codec of `_SINGLE_BYTE` maps otherwise than the standard's table.

Besides these, the standard maps each byte from 0x80 to 0x9F that a
`windows-` codec leaves undefined to the C1 control of that value.
"""

_MULTI_BYTE: Final[dict[str, str]] = {
    "Big5": "big5hkscs",
    "EUC-JP": "euc_jp",
    "EUC-KR": "cp949",
    "gb18030": "gb18030",
    "GBK": "gb18030",
    "ISO-2022-JP": "iso2022_jp",
    "Shift_JIS": "cp932",
}
"""The Python codec of each multi-byte encoding, the standard's decoder's closest."""

_BOMS: Final[dict[str, bytes]] = {
    UTF_8: b"\xef\xbb\xbf",
    UTF_16LE: b"\xff\xfe",
    UTF_16BE: b"\xfe\xff",
}

_UNICODE: Final[dict[str, str]] = {
    UTF_8: "utf-8",
    UTF_16LE: "utf-16-le",
    UTF_16BE: "utf-16-be",
}


def decode(body: bytes, encoding: str) -> str:
    """`body` decoded with `encoding`, its BOM left out, each bad byte U+FFFD.

    Falls back defensively to UTF-8 if an unrecognized encoding name arrives.
    """
    unicode = _UNICODE.get(encoding)
    if unicode is not None:
        return body.removeprefix(_BOMS[encoding]).decode(unicode, "replace")
    if encoding == REPLACEMENT:
        return "\ufffd" if body else ""
    multi_byte = _MULTI_BYTE.get(encoding)
    if multi_byte is not None:
        return body.decode(multi_byte, "replace")
    if encoding == X_USER_DEFINED or encoding in _SINGLE_BYTE:
        decoded, _ = codecs.charmap_decode(body, "replace", _table(encoding))
        return decoded
    return body.removeprefix(_BOMS[UTF_8]).decode("utf-8", "replace")


@functools.cache
def _table(encoding: str) -> dict[int, int]:
    """The decoding table of the single-byte `encoding`.

    Each byte's code point, none for a byte it leaves undefined.
    """
    if encoding == X_USER_DEFINED:
        return {byte: byte if byte < 0x80 else 0xF700 + byte for byte in range(256)}
    codec = _SINGLE_BYTE[encoding]
    departures = _DEPARTURES.get(encoding, {})

    def point(byte: int) -> int | None:
        departure = departures.get(byte)
        if departure is not None:
            return ord(departure)
        try:
            return ord(bytes([byte]).decode(codec))
        except UnicodeDecodeError:
            control = encoding.startswith("windows-") and 0x80 <= byte <= 0x9F
            return byte if control else None

    return {byte: code for byte in range(256) if (code := point(byte)) is not None}


def json_of(body: bytes) -> JSONValue:
    """`body` as JSON, decoded as UTF-8 whatever its charset, a leading BOM ignored.

    Raises:
        ValueError: The body is not JSON; `NaN` and `Infinity` are none.
    """
    parsed: JSONValue = json.loads(decode(body, UTF_8), parse_constant=_no_constant)
    return parsed


def _no_constant(constant: str) -> JSONValue:
    raise ValueError(f"`{constant}` is not JSON")
