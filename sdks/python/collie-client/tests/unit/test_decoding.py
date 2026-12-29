"""A response's body as text and as JSON (ADR 0119), decoded from `BodyHandle.encoding`.

The Engine resolves canonical WHATWG Encoding precedence once in Rust
(`goodfetch-encoding`). These tests verify Python's `decode` codec bridge,
`json_of`, and single-RPC `BodyHandle.encoding` dispatch on `AsyncResponse`
and `Response`.
"""

from __future__ import annotations

import hashlib
from typing import TYPE_CHECKING, cast

import pytest
from goodfetch_collie_client._decoding import UTF_8, decode, json_of
from goodfetch_collie_client.generated import models
from goodfetch_collie_client.generated.errors import (
    BodyUnavailableError,
    ResponseNotJSONError,
)
from goodfetch_collie_client.response import AsyncResponse, Response

if TYPE_CHECKING:
    from pathlib import Path

    from goodfetch_collie_client.handle import AsyncHandleHost, HandleHost
    from pydantic import BaseModel

SHIFT_JIS_BYTES = bytes([0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA])
"""日本語 in `Shift_JIS`."""

SHIFT_JIS = "Shift_JIS"


@pytest.mark.covers("story:11-85")
@pytest.mark.parametrize(
    ("body", "encoding", "decoded"),
    [
        pytest.param(
            b"\xef\xbb\xbf" + "café".encode(),
            "UTF-8",
            "café",
            id="a UTF-8 BOM is left out",
        ),
        pytest.param(b"\xff\xfea\x00", "UTF-16LE", "a", id="a UTF-16 BOM is left out"),
        pytest.param(
            b"\xfe\xff\x00a", "UTF-16BE", "a", id="a UTF-16BE BOM is left out"
        ),
        pytest.param(SHIFT_JIS_BYTES, "Shift_JIS", "日本語", id="Shift_JIS"),
        pytest.param(b"\x80\x81", "windows-1252", "€\x81", id="a C1 control"),
        pytest.param(b"\xae", "KOI8-U", "ў", id="the standard's KOI8-U"),
        pytest.param(b"\xbe", "KOI8-U", "Ў", id="the standard's KOI8-U uppercase"),
        pytest.param(b"\xca", "windows-1255", "ֺ", id="the standard's windows-1255"),
        pytest.param(b"\xf8", "x-user-defined", "", id="x-user-defined"),
        pytest.param(b"abc", "replacement", "\ufffd", id="replacement"),
        pytest.param(b"", "replacement", "", id="empty replacement"),
        pytest.param(
            b"\xa1", "ISO-8859-6", "\ufffd", id="a byte the encoding leaves undefined"
        ),
        pytest.param(
            b"\xef\xbb\xbf" + "café".encode() + b"\xff",
            "no-such-encoding",
            "café\ufffd",
            id="unrecognized encoding falls back to UTF-8",
        ),
    ],
)
def test_an_encoding_decodes_as_the_encoding_standard_maps_it(
    body: bytes, encoding: str, decoded: str
) -> None:
    """Each encoding decodes as `encoding_rs` does, where Python's codec departs."""
    assert decode(body, encoding) == decoded


@pytest.mark.covers("story:11-85")
def test_json_ignores_a_leading_bom_and_decodes_utf_8_whatever_the_charset() -> None:
    """A BOM before JSON is no JSON error."""
    body = b"\xef\xbb\xbf" + '{"name":"café"}'.encode()

    assert json_of(body) == {"name": "café"}


@pytest.mark.covers("story:11-85")
@pytest.mark.parametrize(
    "body",
    [pytest.param(b"<html></html>", id="html"), pytest.param(b"[NaN]", id="a NaN")],
)
def test_json_of_a_body_that_is_no_json_fails(body: bytes) -> None:
    """HTML, or a `NaN` Python's own reader would take, is no JSON."""
    with pytest.raises(ValueError, match=r"."):
        json_of(body)


def _body_handle_wire(path: Path, body: bytes, encoding: str) -> dict[str, object]:
    """Builds a valid wire `BodyHandle` payload for `path` holding `body`."""
    return {
        "run_id": "run-1",
        "body": hashlib.sha256(body).hexdigest(),
        "path": str(path),
        "size": len(body),
        "encoding": encoding,
    }


def _page_response(
    *,
    url: str = "https://example.test/page",
    encoding: str | None = None,
    headers: dict[str, str] | None = None,
    request_id: str = "req-1",
) -> models.PageResponse:
    """Builds a `PageResponse` with controllable head fields."""
    return models.PageResponse(
        url=url,
        status=200,
        status_text="OK",
        headers=headers if headers is not None else {},
        encoding=encoding,
        request_id=request_id,
        from_service_worker=False,
    )


class _LocalEngineStub:
    """Minimal local `EngineInfo` stand-in for single-RPC decoding tests."""

    kind = "attached"


class _LocalConnectionStub:
    """Minimal local `ClientConnection` stand-in for single-RPC decoding tests."""

    engine = _LocalEngineStub()


class _AsyncBodyHost:
    """Local `AsyncHandleHost` stand-in recording `response.body` calls."""

    def __init__(self, reply: dict[str, object]) -> None:
        self.id = models.PageId("page-1")
        self.connection = _LocalConnectionStub()
        self._reply = reply
        self.calls: list[tuple[str, BaseModel, str | None]] = []

    async def call(
        self, operation: str, params: BaseModel, *, timeout_setting: str | None = None
    ) -> object:
        self.calls.append((operation, params, timeout_setting))
        return self._reply


class _SyncBodyHost:
    """Local `HandleHost` stand-in recording `response.body` calls."""

    def __init__(self, reply: dict[str, object]) -> None:
        self.id = models.PageId("page-1")
        self.connection = _LocalConnectionStub()
        self._reply = reply
        self.calls: list[tuple[str, BaseModel, str | None]] = []

    def call(
        self, operation: str, params: BaseModel, *, timeout_setting: str | None = None
    ) -> object:
        self.calls.append((operation, params, timeout_setting))
        return self._reply


@pytest.mark.anyio
@pytest.mark.covers("story:11-85", "operation:response.body")
async def test_async_response_text_decodes_from_body_handle_encoding_in_one_rpc(
    tmp_path: Path,
) -> None:
    """`AsyncResponse.text()` uses `BodyHandle.encoding` via one `response.body` RPC."""
    body_file = tmp_path / "body.bin"
    body_file.write_bytes(SHIFT_JIS_BYTES)
    host = _AsyncBodyHost(_body_handle_wire(body_file, SHIFT_JIS_BYTES, SHIFT_JIS))
    response = AsyncResponse(
        cast("AsyncHandleHost[models.PageId]", host),
        _page_response(
            encoding="UTF-8",
            headers={"content-type": "text/plain; charset=utf-8"},
            request_id="req-async-1",
        ),
    )

    decoded = await response.text()

    assert decoded == "日本語"
    assert response.encoding == "UTF-8"
    assert host.calls == [
        (
            "response.body",
            models.ResponseBodyParams(
                page_id=models.PageId("page-1"), request_id="req-async-1"
            ),
            "timeout.wait",
        )
    ]


@pytest.mark.covers("story:11-85", "operation:response.body")
def test_sync_response_text_decodes_from_body_handle_encoding_in_one_rpc(
    tmp_path: Path,
) -> None:
    """`Response.text()` uses `BodyHandle.encoding` via one `response.body` RPC."""
    body_file = tmp_path / "body.bin"
    body_file.write_bytes(SHIFT_JIS_BYTES)
    host = _SyncBodyHost(_body_handle_wire(body_file, SHIFT_JIS_BYTES, SHIFT_JIS))
    response = Response(
        cast("HandleHost[models.PageId]", host),
        _page_response(
            encoding=None,
            headers={"content-type": "text/plain; charset=utf-8"},
            request_id="req-sync-1",
        ),
    )

    decoded = response.text()

    assert decoded == "日本語"
    assert response.encoding is None
    assert host.calls == [
        (
            "response.body",
            models.ResponseBodyParams(
                page_id=models.PageId("page-1"), request_id="req-sync-1"
            ),
            "timeout.wait",
        )
    ]


@pytest.mark.anyio
@pytest.mark.covers("story:11-85", "operation:response.body")
async def test_async_response_body_returns_raw_bytes_in_one_rpc(
    tmp_path: Path,
) -> None:
    """`AsyncResponse.body()` returns raw bytes via one `response.body` RPC."""
    body_file = tmp_path / "raw.bin"
    body_file.write_bytes(SHIFT_JIS_BYTES)
    host = _AsyncBodyHost(_body_handle_wire(body_file, SHIFT_JIS_BYTES, SHIFT_JIS))
    response = AsyncResponse(
        cast("AsyncHandleHost[models.PageId]", host),
        _page_response(request_id="req-async-raw"),
    )

    raw = await response.body()

    assert raw == SHIFT_JIS_BYTES
    assert host.calls == [
        (
            "response.body",
            models.ResponseBodyParams(
                page_id=models.PageId("page-1"), request_id="req-async-raw"
            ),
            "timeout.wait",
        )
    ]


@pytest.mark.covers("story:11-85", "operation:response.body")
def test_sync_response_body_returns_raw_bytes_in_one_rpc(tmp_path: Path) -> None:
    """`Response.body()` returns raw bytes via one `response.body` RPC."""
    body_file = tmp_path / "raw.bin"
    body_file.write_bytes(SHIFT_JIS_BYTES)
    host = _SyncBodyHost(_body_handle_wire(body_file, SHIFT_JIS_BYTES, SHIFT_JIS))
    response = Response(
        cast("HandleHost[models.PageId]", host),
        _page_response(request_id="req-sync-raw"),
    )

    raw = response.body()

    assert raw == SHIFT_JIS_BYTES
    assert host.calls == [
        (
            "response.body",
            models.ResponseBodyParams(
                page_id=models.PageId("page-1"), request_id="req-sync-raw"
            ),
            "timeout.wait",
        )
    ]


@pytest.mark.anyio
@pytest.mark.covers("story:11-85", "operation:response.body")
async def test_async_response_json_decodes_utf8_ignoring_bom_and_handle_encoding(
    tmp_path: Path,
) -> None:
    """`AsyncResponse.json()` parses UTF-8 ignoring a BOM and handle encoding."""
    raw = b"\xef\xbb\xbf" + '{"name":"café"}'.encode()
    body_file = tmp_path / "data.json"
    body_file.write_bytes(raw)
    host = _AsyncBodyHost(_body_handle_wire(body_file, raw, "windows-1252"))
    response = AsyncResponse(
        cast("AsyncHandleHost[models.PageId]", host),
        _page_response(url="https://example.test/data.json"),
    )

    parsed = await response.json()

    assert parsed == {"name": "café"}
    assert len(host.calls) == 1


@pytest.mark.covers("story:11-85", "operation:response.body")
def test_sync_response_json_decodes_utf8_ignoring_bom_and_handle_encoding(
    tmp_path: Path,
) -> None:
    """`Response.json()` parses UTF-8 ignoring a BOM and handle encoding."""
    raw = b"\xef\xbb\xbf" + '{"name":"café"}'.encode()
    body_file = tmp_path / "data.json"
    body_file.write_bytes(raw)
    host = _SyncBodyHost(_body_handle_wire(body_file, raw, "windows-1252"))
    response = Response(
        cast("HandleHost[models.PageId]", host),
        _page_response(url="https://example.test/data.json"),
    )

    parsed = response.json()

    assert parsed == {"name": "café"}
    assert len(host.calls) == 1


@pytest.mark.anyio
@pytest.mark.covers("story:11-85", "operation:response.body", "error:response_not_json")
async def test_async_response_json_raises_response_not_json_naming_url(
    tmp_path: Path,
) -> None:
    """`AsyncResponse.json()` raises `ResponseNotJSONError` naming the URL."""
    invalid = b"<html></html>"
    body_file = tmp_path / "invalid.json"
    body_file.write_bytes(invalid)
    host = _AsyncBodyHost(_body_handle_wire(body_file, invalid, UTF_8))
    response = AsyncResponse(
        cast("AsyncHandleHost[models.PageId]", host),
        _page_response(url="https://example.test/not-json"),
    )

    with pytest.raises(ResponseNotJSONError) as exc_info:
        await response.json()

    assert exc_info.value.code == "response_not_json"
    assert exc_info.value.url == "https://example.test/not-json"


@pytest.mark.covers("story:11-85", "operation:response.body", "error:response_not_json")
def test_sync_response_json_raises_response_not_json_naming_url(
    tmp_path: Path,
) -> None:
    """`Response.json()` raises `ResponseNotJSONError` naming the URL."""
    invalid = b"[NaN]"
    body_file = tmp_path / "nan.json"
    body_file.write_bytes(invalid)
    host = _SyncBodyHost(_body_handle_wire(body_file, invalid, UTF_8))
    response = Response(
        cast("HandleHost[models.PageId]", host),
        _page_response(url="https://example.test/nan"),
    )

    with pytest.raises(ResponseNotJSONError) as exc_info:
        response.json()

    assert exc_info.value.code == "response_not_json"
    assert exc_info.value.url == "https://example.test/nan"


@pytest.mark.anyio
@pytest.mark.covers("story:11-85", "operation:response.body", "error:body_unavailable")
async def test_async_response_text_raises_body_unavailable_when_file_size_mismatches(
    tmp_path: Path,
) -> None:
    """An async handle whose on-disk size disagrees raises `BodyUnavailableError`."""
    body_file = tmp_path / "short.bin"
    body_file.write_bytes(b"abc")
    wire = _body_handle_wire(body_file, b"abc", UTF_8)
    wire["size"] = 99
    host = _AsyncBodyHost(wire)
    response = AsyncResponse(
        cast("AsyncHandleHost[models.PageId]", host), _page_response()
    )

    with pytest.raises(BodyUnavailableError) as exc_info:
        await response.text()

    assert exc_info.value.code == "body_unavailable"


@pytest.mark.covers("story:11-85", "operation:response.body", "error:body_unavailable")
def test_sync_response_text_raises_body_unavailable_when_file_size_mismatches(
    tmp_path: Path,
) -> None:
    """A sync handle whose on-disk size disagrees raises `BodyUnavailableError`."""
    body_file = tmp_path / "short.bin"
    body_file.write_bytes(b"abc")
    wire = _body_handle_wire(body_file, b"abc", UTF_8)
    wire["size"] = 99
    host = _SyncBodyHost(wire)
    response = Response(cast("HandleHost[models.PageId]", host), _page_response())

    with pytest.raises(BodyUnavailableError) as exc_info:
        response.text()

    assert exc_info.value.code == "body_unavailable"
