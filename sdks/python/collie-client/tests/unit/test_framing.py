"""Unit tests for zero-copy JSON-RPC line framing (`_framing.py`)."""

from __future__ import annotations

import json

import pytest
from goodfetch_collie_client._framing import (
    Failure,
    Invalid,
    LineReader,
    Notification,
    Request,
    Result,
    object_members,
    parse_line,
)
from goodfetch_collie_client._rpc import error_of_reply
from goodfetch_collie_client.generated.errors import ERROR_CLASSES


def test_object_members_returns_str_keyed_dict_without_copying() -> None:
    """`object_members` avoids allocating a copy when keys are already strings."""
    payload: dict[str, object] = {"jsonrpc": "2.0", "id": 1, "result": {"ok": True}}
    members = object_members(payload)
    assert members is payload


def test_object_members_handles_non_dict_and_non_str_keys() -> None:
    """Non-dicts yield `None`; dicts with non-string keys coerce keys safely."""
    assert object_members(None) is None
    assert object_members([1, 2, 3]) is None
    assert object_members("hello") is None
    assert object_members({1: "one", "two": 2}) == {"1": "one", "two": 2}


def test_parse_line_decodes_valid_messages_and_preserves_nested_objects() -> None:
    """Valid requests, notifications, results, and failures decode accurately."""
    req = parse_line(
        '{"jsonrpc":"2.0","id":7,"method":"page.goto","params":{"url":"https://a.test"}}'
    )
    assert req == Request(7, "page.goto", {"url": "https://a.test"})

    notif = parse_line(
        '{"jsonrpc":"2.0","method":"$/chunk","params":{"id":1,"data":"YWJj"}}'
    )
    assert notif == Notification("$/chunk", {"id": 1, "data": "YWJj"})

    res = parse_line('{"jsonrpc":"2.0","id":"r1","result":{"written":true}}')
    assert res == Result("r1", {"written": True})

    fail = parse_line(
        '{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"boom","data":{"code":"internal"}}}'
    )
    assert fail == Failure(
        2, {"code": -32000, "message": "boom", "data": {"code": "internal"}}
    )


@pytest.mark.parametrize(
    "line",
    [
        "",
        " ",
        ' {"jsonrpc":"2.0","id":1,"result":null}',
        '{"jsonrpc":"2.0","id":1,"result":null} ',
        "not json",
        '{"jsonrpc":"2.0","id":1,"result":NaN}',
        '{"jsonrpc":"2.0","id":1,"result":Infinity}',
        "[]",
        '"text"',
        '{"jsonrpc":"1.0","id":1,"result":null}',
        '{"jsonrpc":"2.0","id":1,"result":null,"extra":true}',
        '{"jsonrpc":"2.0","id":true,"result":null}',
        '{"jsonrpc":"2.0","method":123}',
        '{"jsonrpc":"2.0","method":"x","params":"bad"}',
        '{"jsonrpc":"2.0","method":"x","result":1}',
        '{"jsonrpc":"2.0","id":true,"method":"x"}',
        '{"jsonrpc":"2.0","id":1}',
        '{"jsonrpc":"2.0","id":1,"result":1,"error":{"code":-1,"message":"x"}}',
        '{"jsonrpc":"2.0","id":1,"error":"not-a-dict"}',
        '{"jsonrpc":"2.0","id":1,"error":{"code":"-1","message":"x"}}',
        '{"jsonrpc":"2.0","id":1,"error":{"code":true,"message":"x"}}',
        '{"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":123}}',
    ],
)
def test_parse_line_rejects_malformed_messages(line: str) -> None:
    """Malformed JSON-RPC lines return `None` with identical error semantics."""
    assert parse_line(line) is None


def test_line_reader_reports_invalid_utf8_and_malformed_lines() -> None:
    """`LineReader` emits `Invalid` on malformed lines and decodes valid frames."""
    reader = LineReader()
    valid = json.dumps({"jsonrpc": "2.0", "id": 1, "result": {"ok": True}}).encode()
    frames = list(reader.feed(b"\xff\xfe\nnot-json\n" + valid + b"\n"))
    assert isinstance(frames[0], Invalid)
    assert frames[1] == Invalid("not-json")
    assert frames[2] == Result(1, {"ok": True})


def test_error_of_reply_does_not_mutate_error_data_mapping() -> None:
    """`error_of_reply` must not pop keys out of a shared error data dict."""
    data: dict[str, object] = {"code": "closed", "retryable": False, "extra": 1}
    error: dict[str, object] = {"code": -32000, "message": "closed", "data": data}
    err = error_of_reply(error, ERROR_CLASSES)
    assert err.code == "closed"
    assert data == {"code": "closed", "retryable": False, "extra": 1}
