"""Shared JSON-line protocol runtime and typed outcomes for Python bench adapters."""

from __future__ import annotations

import http.client
import json
import re
import sys
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, Literal, TypeAlias, TypedDict
from urllib.parse import urlsplit

if TYPE_CHECKING:
    from collections.abc import Callable

__all__ = [
    "AdapterRunResult",
    "AdapterTask",
    "FailureError",
    "FailureResult",
    "PreparedContext",
    "SuccessResult",
    "UnsupportedResult",
    "call_fake_model_extract",
    "fetch_proving_ground_page",
    "parse_catalog_listing_html",
    "parse_catalog_product_html",
    "serve_competitor_adapter",
    "split_address",
    "watch_schedule_http",
]

_LISTING_ITEM_RE = re.compile(
    r'<li class="product" data-id="([^"]+)"><a href="[^"]+">([^<]+)</a>'
    r'\s*<span class="price">\$([0-9]+\.[0-9]{2})</span></li>'
)
_NEXT_HREF_RE = re.compile(r'<a rel="next" href="([^"]+)">')
_PRODUCT_ID_RE = re.compile(r'<article class="product" data-id="([^"]+)"')
_PRODUCT_NAME_RE = re.compile(r'<h1 class="name">([^<]+)</h1>')
_PRODUCT_PRICE_RE = re.compile(r'data-price="([^"]+)"')
_NOTICE_REV_RE = re.compile(r'<article class="notice" data-revision="([^"]+)"')
_NOTICE_HEADLINE_RE = re.compile(r'<h1 class="headline">([^<]+)</h1>')


class SuccessResult(TypedDict):
    """Successful adapter run outcome with extracted records."""

    status: Literal["success"]
    records: list[dict[str, Any]]


class UnsupportedResult(TypedDict):
    """Unsupported task outcome with reason."""

    status: Literal["unsupported"]
    reason: str


class FailureError(TypedDict):
    """Structured error code for a failed run outcome."""

    code: str


class FailureResult(TypedDict):
    """Failed adapter run outcome."""

    status: Literal["failure"]
    records: list[dict[str, Any]]
    error: FailureError


AdapterRunResult: TypeAlias = SuccessResult | UnsupportedResult | FailureResult


@dataclass(frozen=True)
class AdapterTask:
    """One task delivered to an adapter's `run` method."""

    id: str
    kind: str
    start_url: str
    family: str | None = None
    description: str | None = None


@dataclass(frozen=True)
class PreparedContext:
    """Prepared session state handed to an adapter."""

    proving_ground_address: str
    concurrency: int


def split_address(address: str) -> tuple[str, int]:
    """Splits a `host:port` proving-ground address into `(host, port)`."""
    sep = address.rfind(":")
    if sep <= 0:
        raise ValueError(f"invalid proving_ground address: {address}")
    raw_port = address[sep + 1 :]
    if not raw_port.isdigit():
        raise ValueError(f"invalid proving_ground port: {address}")
    port = int(raw_port)
    if port < 1 or port > 65535:
        raise ValueError(f"invalid proving_ground port: {address}")
    return address[:sep], port


def fetch_proving_ground_page(
    url: str,
    proving_ground_address: str,
    *,
    method: str = "GET",
    headers: dict[str, str] | None = None,
    body: bytes | None = None,
) -> tuple[int, str]:
    """Fetches `url` through the Proving ground loopback with its `Host` header."""
    host, port = split_address(proving_ground_address)
    parsed = urlsplit(url)
    path = parsed.path or "/"
    if parsed.query:
        path = f"{path}?{parsed.query}"
    req_headers: dict[str, str] = {"Host": parsed.netloc, "Connection": "close"}
    if headers:
        req_headers.update(headers)
    conn = http.client.HTTPConnection(host, port, timeout=30)
    try:
        conn.request(method, path, body=body, headers=req_headers)
        response = conn.getresponse()
        text = response.read().decode("utf-8", errors="replace")
        return response.status, text
    finally:
        conn.close()


def parse_catalog_listing_html(html: str) -> tuple[list[dict[str, str]], str | None]:
    """Extracts catalog product records and optional `rel="next"` href from HTML."""
    records = [
        {"id": match.group(1), "name": match.group(2), "price": match.group(3)}
        for match in _LISTING_ITEM_RE.finditer(html)
    ]
    next_match = _NEXT_HREF_RE.search(html)
    return records, next_match.group(1) if next_match else None


def parse_catalog_product_html(html: str) -> dict[str, str]:
    """Extracts a single product record from catalog product HTML."""
    id_match = _PRODUCT_ID_RE.search(html)
    name_match = _PRODUCT_NAME_RE.search(html)
    price_match = _PRODUCT_PRICE_RE.search(html)
    return {
        "id": id_match.group(1) if id_match else "",
        "name": name_match.group(1) if name_match else "",
        "price": price_match.group(1) if price_match else "",
    }


def call_fake_model_extract(
    task: AdapterTask, proving_ground_address: str
) -> list[dict[str, Any]]:
    """Temporary helper removed in Group 4 once AI adapters use real libraries."""
    _, port = split_address(proving_ground_address)
    _, html = fetch_proving_ground_page(task.start_url, proving_ground_address)
    body = json.dumps(
        {
            "model": "fake-model",
            "messages": [
                {
                    "role": "user",
                    "content": f"Extract records for {task.start_url}\n{html[:512]}",
                }
            ],
        }
    ).encode("utf-8")
    status, text = fetch_proving_ground_page(
        f"http://model.test:{port}/v1/chat/completions",
        proving_ground_address,
        method="POST",
        headers={
            "Content-Type": "application/json",
            "Content-Length": str(len(body)),
        },
        body=body,
    )
    if status != 200:
        raise RuntimeError(f"fake model returned status {status}: {text[:200]}")
    payload: dict[str, Any] = json.loads(text)
    content = str(payload["choices"][0]["message"]["content"])
    parsed: dict[str, Any] = json.loads(content)
    records: list[dict[str, Any]] = parsed.get("records", [])
    return records


def watch_schedule_http(
    start_url: str, proving_ground_address: str, *, steps: int = 6
) -> list[dict[str, str]]:
    """Temporary helper removed in Group 4 once changedetection uses real library."""
    seen_revisions: set[str] = set()
    records: list[dict[str, str]] = []
    for step in range(steps):
        step_body = json.dumps({"step": step}).encode("utf-8")
        status, _ = fetch_proving_ground_page(
            f"http://{proving_ground_address}/time-step",
            proving_ground_address,
            method="PUT",
            headers={
                "Content-Type": "application/json",
                "Content-Length": str(len(step_body)),
            },
            body=step_body,
        )
        if status not in (200, 204):
            raise RuntimeError(f"PUT /time-step {step} failed with status {status}")
        _, html = fetch_proving_ground_page(start_url, proving_ground_address)
        rev_m = _NOTICE_REV_RE.search(html)
        head_m = _NOTICE_HEADLINE_RE.search(html)
        price_m = _PRODUCT_PRICE_RE.search(html)
        rev = rev_m.group(1) if rev_m else ""
        if rev and rev not in seen_revisions:
            seen_revisions.add(rev)
            records.append(
                {
                    "id": rev,
                    "headline": head_m.group(1) if head_m else "",
                    "price": price_m.group(1) if price_m else "",
                }
            )
    return records


def _write_json_line(payload: dict[str, Any]) -> None:
    sys.stdout.write(json.dumps(payload, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def serve_competitor_adapter(
    *,
    capabilities: list[str],
    max_concurrency: int,
    run_task: Callable[[AdapterTask, PreparedContext], AdapterRunResult],
    prepare: Callable[[PreparedContext], object] | None = None,
) -> None:
    """Runs the bench JSON-line adapter protocol on stdin/stdout."""
    ctx: PreparedContext | None = None
    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        try:
            message: dict[str, Any] = json.loads(line)
            msg_id = message["id"]
            method = message["method"]
            params: dict[str, Any] = message.get("params") or {}
        except Exception as exc:
            _write_json_line(
                {"version": 1, "id": 0, "error": f"invalid request: {exc}"}
            )
            continue
        if method == "hello":
            _write_json_line(
                {
                    "version": 1,
                    "id": msg_id,
                    "result": {
                        "capabilities": capabilities,
                        "max_concurrency": max_concurrency,
                    },
                }
            )
        elif method == "prepare":
            try:
                pg = params["proving_ground"]
                conc = int(params.get("concurrency", 1))
                prepared_ctx = PreparedContext(
                    proving_ground_address=str(pg["address"]), concurrency=conc
                )
                if prepare is not None:
                    prepare(prepared_ctx)
                ctx = prepared_ctx
            except Exception as exc:
                _write_json_line({"version": 1, "id": msg_id, "error": str(exc)})
            else:
                _write_json_line({"version": 1, "id": msg_id, "result": {}})
        elif method == "run":
            if ctx is None:
                _write_json_line(
                    {"version": 1, "id": msg_id, "error": "run before prepare"}
                )
                continue
            try:
                raw_task = params["task"]
                task = AdapterTask(
                    id=str(raw_task["id"]),
                    kind=str(raw_task["kind"]),
                    start_url=str(raw_task["start_url"]),
                    family=str(raw_task["family"]) if "family" in raw_task else None,
                    description=str(raw_task["description"])
                    if "description" in raw_task
                    else None,
                )
                result = run_task(task, ctx)
            except Exception as exc:
                _write_json_line({"version": 1, "id": msg_id, "error": str(exc)})
            else:
                _write_json_line({"version": 1, "id": msg_id, "result": result})
        elif method == "close":
            _write_json_line({"version": 1, "id": msg_id, "result": {}})
            return
        else:
            _write_json_line(
                {"version": 1, "id": msg_id, "error": f"unknown method {method}"}
            )
