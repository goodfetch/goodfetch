"""Unit tests for Playwright-style locator wire builders and SecretPlaceholder."""

import json
import re
from typing import Any

import pytest
from goodfetch_collie_client.generated import models
from goodfetch_collie_client.locator import (
    SecretPlaceholder,
    by_role,
    by_test_id,
    by_text,
    locator_by_child,
    locator_by_on_page,
    locator_child,
    locator_combine,
    locator_filter,
    locator_first,
    locator_last,
    locator_nth,
    locator_on_page,
    secret,
    select_options_on_wire,
    text_input_on_wire,
    text_match_on_wire,
)
from pydantic import BaseModel, TypeAdapter
from pydantic_core import PydanticSerializationError


def _dump(model: models.Locator) -> dict[str, object]:
    return model.model_dump(mode="json", by_alias=True, exclude_none=True)


def _wire_of(locator: object) -> models.Locator:
    assert isinstance(locator, models.Locator)
    return locator


@pytest.mark.covers("story:11-78", "story:11-80")
def test_locator_on_page_builds_root_and_optional_filter() -> None:
    """Builds a root CSS/XPath locator and appends a filter step when given."""
    simple = locator_on_page(models.PageId("page-1"), "#name", wire_of=_wire_of)
    assert _dump(simple) == {"page_id": "page-1", "selector": "#name"}

    filtered = locator_on_page(
        models.PageId("page-1"),
        "li.quote",
        has_text=re.compile("cleo", re.IGNORECASE | re.MULTILINE),
        visible=True,
        wire_of=_wire_of,
    )
    assert _dump(filtered) == {
        "page_id": "page-1",
        "selector": "li.quote",
        "steps": [
            {
                "kind": "filter",
                "has_text": {"pattern": "cleo", "flags": "im"},
                "visible": True,
            }
        ],
    }


@pytest.mark.covers("story:11-78")
def test_semantic_constructors_build_locator_by_variants() -> None:
    """Builds role, text/label, and test_id constructors with exact and regex."""
    role = locator_by_on_page(
        models.PageId("page-1"),
        by_role(
            "button",
            name=re.compile("^Search$", re.IGNORECASE),
            disabled=False,
            level=2,
        ),
    )
    assert _dump(role) == {
        "page_id": "page-1",
        "selector": "",
        "by": {
            "kind": "role",
            "role": "button",
            "name": {"pattern": "^Search$", "flags": "i"},
            "disabled": False,
            "level": 2,
        },
    }

    label = locator_by_on_page(
        models.PageId("page-1"), by_text("label", "Author", exact=True)
    )
    assert _dump(label) == {
        "page_id": "page-1",
        "selector": "",
        "by": {"kind": "label", "text": "Author", "exact": True},
    }

    test_id = locator_by_on_page(
        models.PageId("page-1"), by_test_id(re.compile(r"card-\d+"))
    )
    assert _dump(test_id) == {
        "page_id": "page-1",
        "selector": "",
        "by": {"kind": "test_id", "test_id": {"pattern": r"card-\d+"}},
    }


@pytest.mark.covers("story:11-78")
def test_composition_steps_are_immutable() -> None:
    """Chaining child, filter, and_, or_, first, last, nth never mutates the base."""
    base = locator_on_page(models.PageId("page-1"), "article", wire_of=_wire_of)
    child = locator_child(base, ".title", wire_of=_wire_of)
    by_child = locator_by_child(base, by_text("text", "Read more"))
    combined = locator_combine(base, "and", by_child, _wire_of)
    unioned = locator_combine(base, "or", child, _wire_of)
    filtered = locator_filter(base, has=child, has_not_text="draft", wire_of=_wire_of)
    picked = locator_nth(locator_last(locator_first(base)), -1)

    assert base.steps is None
    assert _dump(child)["steps"] == [
        {"kind": "locator", "locator": {"selector": ".title"}}
    ]
    assert _dump(by_child)["steps"] == [
        {"kind": "locator", "locator": {"by": {"kind": "text", "text": "Read more"}}}
    ]
    assert _dump(combined)["steps"] == [
        {
            "kind": "and",
            "locator": {
                "selector": "article",
                "steps": [
                    {
                        "kind": "locator",
                        "locator": {"by": {"kind": "text", "text": "Read more"}},
                    }
                ],
            },
        }
    ]
    assert _dump(unioned)["steps"] == [
        {
            "kind": "or",
            "locator": {
                "selector": "article",
                "steps": [{"kind": "locator", "locator": {"selector": ".title"}}],
            },
        }
    ]
    assert _dump(filtered)["steps"] == [
        {
            "kind": "filter",
            "has": {
                "selector": "article",
                "steps": [{"kind": "locator", "locator": {"selector": ".title"}}],
            },
            "has_not_text": "draft",
        }
    ]
    assert _dump(picked)["steps"] == [
        {"kind": "first"},
        {"kind": "last"},
        {"kind": "nth", "index": -1},
    ]


@pytest.mark.covers("story:11-78", "story:11-80")
def test_select_options_and_secret_placeholder() -> None:
    """Normalizes select_option arguments and SecretPlaceholder inputs."""
    assert select_options_on_wire("inspirational") == [
        models.SelectOption(value="inspirational")
    ]
    assert select_options_on_wire(label="Cleo Marsh") == [
        models.SelectOption(label="Cleo Marsh")
    ]
    assert select_options_on_wire(index=[0, 2]) == [
        models.SelectOption(index=0),
        models.SelectOption(index=2),
    ]
    assert select_options_on_wire([]) == []

    placeholder = secret("account_pw")
    assert isinstance(placeholder, SecretPlaceholder)
    assert placeholder.name == "account_pw"
    assert repr(placeholder) == "SecretPlaceholder('account_pw')"
    assert placeholder == secret("account_pw")
    assert placeholder != secret("other_pw")
    assert hash(placeholder) == hash(secret("account_pw"))
    assert text_input_on_wire("plain") == ("plain", None)
    assert text_input_on_wire(placeholder) == ("", "account_pw")

    with pytest.raises(AttributeError):
        placeholder.name = "mutated"  # type: ignore[misc]
    with pytest.raises(TypeError):
        json.dumps(placeholder)
    with pytest.raises(PydanticSerializationError):
        TypeAdapter(object).dump_json(placeholder)

    class _Payload(BaseModel):
        value: Any

    with pytest.raises(PydanticSerializationError):
        _Payload(value=placeholder).model_dump_json()


@pytest.mark.covers("story:11-78")
def test_regex_flags_forward_unsupported_re_flags() -> None:
    """Unsupported `re` flags are forwarded so engine validation rejects them."""
    plain = text_match_on_wire(re.compile("search")).model_dump(
        mode="json", exclude_none=True
    )
    assert plain == {"pattern": "search"}

    verbose = text_match_on_wire(re.compile("search", re.VERBOSE)).model_dump(
        mode="json", exclude_none=True
    )
    assert verbose == {"pattern": "search", "flags": "x"}

    ascii_and_ci = text_match_on_wire(
        re.compile("search", re.IGNORECASE | re.ASCII)
    ).model_dump(mode="json", exclude_none=True)
    assert ascii_and_ci == {"pattern": "search", "flags": "ia"}

    combo = text_match_on_wire(
        re.compile("search", re.IGNORECASE | re.MULTILINE | re.DOTALL | re.VERBOSE)
    ).model_dump(mode="json", exclude_none=True)
    assert combo == {"pattern": "search", "flags": "imsx"}
