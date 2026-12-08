"""Unit tests for #1300/#3707 Python `re.Pattern` -> Rust `regex` translation.

Covers: error:pattern_unsupported
"""

from __future__ import annotations

import re

import pytest
from goodfetch_collie_client.generated.errors import PatternUnsupportedError
from goodfetch_collie_client.settings import settings_on_wire
from goodfetch_collie_client.url_pattern import (
    link_pattern_on_wire,
    translate_regex_pattern,
)


@pytest.mark.parametrize(
    ("pattern", "expected"),
    [
        pytest.param(re.compile(r"/items/\d+"), r"/items/\d+", id="unicode_default"),
        pytest.param(
            re.compile(r"/items/\d+", re.ASCII),
            r"/items/(?-u:\d)+",
            id="ascii_digit",
        ),
        pytest.param(
            re.compile(r"/\w+\s\b\B", re.ASCII),
            r"/(?-u:\w)+(?-u:\s)(?-u:\b)(?-u:\B)",
            id="ascii_classes",
        ),
        pytest.param(
            re.compile(r"[\d\w_-]+", re.ASCII),
            r"[0-90-9A-Za-z__\-]+",
            id="ascii_inside_class",
        ),
        pytest.param(
            re.compile(r"\D\W\S", re.ASCII),
            r"[^0-9][^0-9A-Za-z_][^\t\n\x0B\f\r ]",
            id="ascii_negated_classes",
        ),
        pytest.param(
            re.compile(r"/about", re.IGNORECASE),
            r"(?i:/about)",
            id="ignorecase",
        ),
        pytest.param(
            re.compile(r"^/about$", re.MULTILINE),
            r"(?m:^/about$)",
            id="multiline",
        ),
        pytest.param(
            re.compile(r"a.b", re.DOTALL),
            r"(?s:a.b)",
            id="dotall",
        ),
        pytest.param(
            re.compile(r"/items/ \d+ # digits", re.VERBOSE),
            "(?x:/items/ \\d+ # digits\n)",
            id="verbose",
        ),
        pytest.param(
            re.compile(r"a.b", re.IGNORECASE | re.MULTILINE | re.DOTALL | re.VERBOSE),
            "(?imsx:a.b\n)",
            id="all_flags",
        ),
        pytest.param(
            re.compile(r"/items/\d+\Z"),
            r"/items/\d+\z",
            id="end_of_string_Z",
        ),
        pytest.param(
            re.compile(r"[]a]"),
            r"[\]a]",
            id="leading_closing_bracket_in_class",
        ),
        pytest.param(
            re.compile(r"a(?#comment)b"),
            r"ab",
            id="inline_comment_stripped",
        ),
        pytest.param(
            re.compile(r"(?a:\d+)\d+"),
            r"(?:(?-u:\d)+)\d+",
            id="scoped_inline_ascii",
        ),
        pytest.param(
            re.compile(r"[a&&b~~c[e]"),
            r"[a\&\&b\~\~c\[e]",
            id="escapes_rust_class_ops",
        ),
        pytest.param(
            re.compile(r"[--]"),
            r"[\-\-]",
            id="escapes_double_hyphen",
        ),
        pytest.param(
            re.compile(r"[---]"),
            r"[\--\-]",
            id="escapes_triple_hyphen",
        ),
        pytest.param(
            re.compile(r"[a&&&b]"),
            r"[a\&\&\&b]",
            id="escapes_triple_ampersand",
        ),
        pytest.param(
            re.compile(r"[~~~]"),
            r"[\~\~\~]",
            id="escapes_triple_tilde",
        ),
        pytest.param(
            re.compile(r"[!--]"),
            r"[!-\-]",
            id="preserves_range_ending_in_hyphen",
        ),
        pytest.param(
            re.compile(r"[!--z]"),
            r"[!-\-z]",
            id="preserves_range_ending_in_hyphen_before_char",
        ),
        pytest.param(
            re.compile(r"[--0]"),
            r"[\--0]",
            id="preserves_range_starting_at_hyphen",
        ),
        pytest.param(
            re.compile(r"/items/\d{,3}"),
            r"/items/\d{0,3}",
            id="rewrites_omitted_lower_bound_quantifier",
        ),
        pytest.param(
            re.compile(r"/items/\d{,3}?"),
            r"/items/\d{0,3}?",
            id="rewrites_lazy_omitted_lower_bound_quantifier",
        ),
        pytest.param(
            re.compile(r"/items/a{,}"),
            r"/items/a{0,}",
            id="rewrites_empty_bounds_quantifier",
        ),
        pytest.param(
            re.compile(r"/items/a{,}?"),
            r"/items/a{0,}?",
            id="rewrites_lazy_empty_bounds_quantifier",
        ),
        pytest.param(
            re.compile(r"[ ]", re.VERBOSE),
            "(?x:[\\x20]\n)",
            id="verbose_space_in_class",
        ),
        pytest.param(
            re.compile(r"[#?]", re.VERBOSE),
            "(?x:[\\#?]\n)",
            id="verbose_hash_in_class",
        ),
        pytest.param(
            re.compile(r"[a b]", re.VERBOSE),
            "(?x:[a\\x20b]\n)",
            id="verbose_char_and_space_in_class",
        ),
        pytest.param(
            re.compile(r"a\ b", re.VERBOSE),
            "(?x:a\\x20b\n)",
            id="verbose_escaped_space_outside_class",
        ),
        pytest.param(
            re.compile(r"(?x:a\ [a #b])c d"),
            r"(?x:a\x20[a\x20\#b])c d",
            id="scoped_inline_verbose_space_and_hash",
        ),
        pytest.param(
            re.compile(r"(?x)a\ [a #b]"),
            "(?x:(?x)a\\x20[a\\x20\\#b]\n)",
            id="top_level_inline_verbose_space_and_hash",
        ),
        pytest.param(
            re.compile(r"[\s]\S", re.ASCII | re.VERBOSE),
            "(?x:[\\t\\n\\x0B\\f\\r\\x20][^\\t\\n\\x0B\\f\\r\\x20]\n)",
            id="verbose_and_ascii_whitespace_shorthands",
        ),
        pytest.param(
            re.compile(r"a{foo}|b{}|c}"),
            r"a\{foo\}|b\{\}|c\}",
            id="escapes_non_quantifier_literal_braces",
        ),
    ],
)
def test_translate_regex_pattern(pattern: re.Pattern[str], expected: str) -> None:
    """Valid Python regex patterns translate to Rust `regex` syntax."""
    assert translate_regex_pattern(pattern) == expected


@pytest.mark.parametrize(
    ("pattern", "construct"),
    [
        pytest.param(re.compile(r"foo(?=bar)"), "look_around", id="pos_lookahead"),
        pytest.param(re.compile(r"foo(?!bar)"), "look_around", id="neg_lookahead"),
        pytest.param(re.compile(r"(?<=foo)bar"), "look_around", id="pos_lookbehind"),
        pytest.param(re.compile(r"(?<!foo)bar"), "look_around", id="neg_lookbehind"),
        pytest.param(re.compile(r"(a)\1"), "backreference", id="numeric_backref"),
        pytest.param(
            re.compile(r"(?P<x>a)(?P=x)"), "backreference", id="named_backref"
        ),
        pytest.param(re.compile(r"a++"), "other", id="possessive_plus"),
        pytest.param(re.compile(r"a*+"), "other", id="possessive_star"),
        pytest.param(re.compile(r"a?+"), "other", id="possessive_question"),
        pytest.param(re.compile(r"a{1,3}+"), "other", id="possessive_braces"),
        pytest.param(
            re.compile(r"a{,}+"), "other", id="possessive_empty_bounds_braces"
        ),
        pytest.param(re.compile(r"(?>a+)b"), "other", id="atomic_group"),
        pytest.param(re.compile(r"(a)?(?(1)b|c)"), "other", id="conditional_group"),
    ],
)
def test_translate_regex_pattern_refuses_unsupported(
    pattern: re.Pattern[str], construct: str
) -> None:
    """Unsupported regex constructs fail locally with `pattern_unsupported`."""
    with pytest.raises(PatternUnsupportedError) as exc_info:
        translate_regex_pattern(pattern)
    assert exc_info.value.code == "pattern_unsupported"
    assert exc_info.value.details is not None
    assert exc_info.value.details.get("construct") == construct


def test_verbose_comment_does_not_trigger_lookaround_refusal() -> None:
    """A look-around sequence inside a VERBOSE comment is not refused."""
    pattern = re.compile(r"/items/\d+  # not (?=lookahead)", re.VERBOSE)
    assert translate_regex_pattern(pattern) == "(?x:/items/\\d+  # not (?=lookahead)\n)"


def test_settings_on_wire_translates_nested_regex_patterns() -> None:
    """`settings_on_wire` translates nested `re.Pattern` values cleanly."""
    wire = settings_on_wire(
        {
            "crawl": {
                "scope": {
                    "include": ["**/about", re.compile(r"/items/\d+", re.ASCII)],
                },
                "path_budgets": [
                    {"pattern": re.compile(r"^/shop\?"), "max_requests": 20},
                ],
            }
        }
    )
    assert wire == {
        "crawl": {
            "scope": {
                "include": [
                    "**/about",
                    {"kind": "regex", "pattern": r"/items/(?-u:\d)+"},
                ],
            },
            "path_budgets": [
                {
                    "pattern": {"kind": "regex", "pattern": r"^/shop\?"},
                    "max_requests": 20,
                }
            ],
        }
    }
    assert link_pattern_on_wire("**/about") == "**/about"
