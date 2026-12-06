"""J-168 on the `sdk-python` surface (ADRs 0063, 0078, 0079, 0081, 0093, 0103, 0112).

Spec #610, ticket #1507 (golden scenario 12): "Run a crawl inside a web service".
"""

from __future__ import annotations

import contextlib
import datetime
import json
import logging
import subprocess
import sys
import time
from pathlib import Path
from typing import TYPE_CHECKING, Annotated, Any, Literal, Protocol, cast
from urllib.parse import parse_qs, urlsplit

import anyio
import anyio.to_thread
import pytest
from foxhound_catalog import LISTING_FIELDS, PRODUCT_FIELDS
from goodfetch_collie_client.generated.models import (
    Completeness,
    Lifecycle,
    PageField,
)
from goodfetch_foxhound import (
    AsyncCrawl,
    AsyncCrawlContext,
    AsyncFoxhound,
    seed,
)
from goodfetch_test_support import JourneyRun, journey
from jupyter_client.manager import KernelManager
from pydantic import BaseModel, Field

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable

    from anyio.abc import SocketStream
    from goodfetch_collie_client.generated.models import PageRead
    from goodfetch_foxhound import AsyncCrawlRun
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

Category = Literal[
    "listing",
    "featured",
    "slow",
    "missing",
    "upstream-error",
    "bad-schema",
]

SLOW_RUN_ID = "py-j168-slow-disconnect"
KERNEL_TIMEOUT_SECONDS = 90.0


class HomePayload(BaseModel):
    """Payload routed through the `home` Label for `/books?category=<name>`."""

    category: Category


class BookRecord(BaseModel):
    """One book record whose price must have two decimal places."""

    id: str
    name: str
    price: Annotated[str, Field(pattern=r"^[0-9]+\.[0-9]{2}$")]


COOKIE_FIELDS: dict[str, PageField] = {
    "text": PageField.model_validate({"locator": {"kind": "css", "selector": "main"}}),
}

_COOKIE_TEXT_BY_RUN: dict[str, list[str]] = {}
_COOKIE_HOOKS_BY_URL: dict[str, Callable[[str], None]] = {}
_LISTING_HOOKS_BY_URL: dict[str, Callable[[], Awaitable[None]]] = {}
_SLOW_PAGE_TWO_HOOKS: list[anyio.Event] = []

BOOKS_CRAWL = AsyncCrawl()
"""Declared once at module load and shared across concurrent service calls."""
HOME_LABEL = BOOKS_CRAWL.label("home", payload=HomePayload)
LISTING_LABEL = BOOKS_CRAWL.label("listing")
COOKIE_LABEL = BOOKS_CRAWL.label("cookie")
BOOKS_DATASET = BOOKS_CRAWL.dataset("books", schema=BookRecord, key=["id"])


def _extract_listing_books(read: PageRead) -> list[BookRecord]:
    raw_ids: object = read.values.get("ids")
    raw_names: object = read.values.get("names")
    raw_prices: object = read.values.get("prices")
    if (
        not isinstance(raw_ids, list)
        or not isinstance(raw_names, list)
        or not isinstance(raw_prices, list)
    ):
        msg = "listing page missing book lists"
        raise ValueError(msg)
    ids = cast("list[object]", raw_ids)
    names = cast("list[object]", raw_names)
    prices = cast("list[object]", raw_prices)
    return [
        BookRecord(id=str(id_), name=str(name), price=str(price))
        for id_, name, price in zip(ids, names, prices, strict=True)
    ]


async def _crawl_listing_page(context: AsyncCrawlContext[Any]) -> None:
    hook = _LISTING_HOOKS_BY_URL.get(context.request.url)
    if hook is not None:
        await hook()
    read = await context.page.read(LISTING_FIELDS)
    for book in _extract_listing_books(read):
        await context.push(BOOKS_DATASET, book)
    next_page = read.values.get("next")
    if isinstance(next_page, str):
        await context.enqueue(next_page, LISTING_LABEL)


@BOOKS_CRAWL.handle(LISTING_LABEL)
async def _handle_listing(context: AsyncCrawlContext[None]) -> None:
    await _crawl_listing_page(context)


@BOOKS_CRAWL.handle(COOKIE_LABEL)
async def _handle_cookie(context: AsyncCrawlContext[None]) -> None:
    read = await context.page.read(COOKIE_FIELDS)
    text = str(read.values.get("text") or "")
    _COOKIE_TEXT_BY_RUN.setdefault(context.run.id, []).append(text)
    hook = _COOKIE_HOOKS_BY_URL.get(context.request.url)
    if hook is not None:
        hook(text)


@BOOKS_CRAWL.handle(HOME_LABEL)
async def _handle_home(context: AsyncCrawlContext[HomePayload]) -> None:
    category = context.request.payload.category
    if category == "missing":
        context.skip("unknown category")
    if category == "bad-schema":
        # Push a dict that violates `BookRecord`'s price pattern so `record_invalid`
        # escapes and fails the request without retry.
        broken: Any = {
            "id": "B-bad",
            "name": "Broken Book",
            "price": "not-a-price",
        }
        await context.push(BOOKS_DATASET, broken)
        return
    if category == "featured":
        read = await context.page.read(PRODUCT_FIELDS)
        await context.push(
            BOOKS_DATASET,
            BookRecord(
                id=str(read.values.get("id") or ""),
                name=str(read.values.get("name") or ""),
                price=str(read.values.get("price") or ""),
            ),
        )
        return
    if category == "slow":
        if context.request.url.endswith("/catalog/2"):
            for event in _SLOW_PAGE_TWO_HOOKS:
                event.set()
            await context.page.wait_for_function("() => false")
            return
        read = await context.page.read(
            {
                "next": PageField.model_validate(
                    {
                        "locator": {"kind": "css", "selector": "a[rel=next]"},
                        "attribute": "href",
                    }
                )
            }
        )
        next_page = read.values.get("next")
        if isinstance(next_page, str):
            await context.enqueue(next_page, HOME_LABEL, HomePayload(category="slow"))
        return
    await _crawl_listing_page(context)


def _site_settings(
    proving_ground: ProvingGround,
    tier: Literal["http", "browser"],
) -> CrawlSettings:
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    return {
        "fetch": {"tier": tier},
        "consent": {"handling": "off"},
        "politeness": {
            "domain": {
                "delay": datetime.timedelta(0),
                "concurrency": 2 if tier == "http" else 1,
            },
            "backoff": {"enabled": False},
        },
        "crawl": {
            "handler": {"concurrency": 2 if tier == "http" else 1},
            "retry": {"max": 0},
        },
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(resolve)},
    }


def _browser_processes(home: str) -> list[str]:
    if sys.platform == "win32":
        return []
    listed = subprocess.run(
        ["ps", "-axww", "-o", "pid=,args="],
        check=True,
        capture_output=True,
        text=True,
    )
    return [
        line
        for line in listed.stdout.splitlines()
        if home in line and "--user-data-dir=" in line
    ]


async def _live_run_count(foxhound: AsyncFoxhound) -> int:
    listed = cast("dict[str, object]", await foxhound.call("run.list", {}))
    runs = cast("list[dict[str, object]]", listed["runs"])
    return sum(1 for row in runs if row.get("lifecycle") == "running")


async def _collect_books(crawl_run: AsyncCrawlRun) -> list[dict[str, str]]:
    async with crawl_run.records(BOOKS_DATASET) as stream:
        return [
            {
                "id": record.value.id,
                "name": record.value.name,
                "price": record.value.price,
            }
            async for record in stream
        ]


async def _http_get_json(port: int, path: str) -> tuple[int, dict[str, object]]:
    stream = await anyio.connect_tcp("127.0.0.1", port)
    async with stream:
        req = f"GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        await stream.send(req.encode("ascii"))
        chunks: list[bytes] = []
        while True:
            try:
                chunk = await stream.receive(65536)
            except anyio.EndOfStream:
                break
            if not chunk:
                break
            chunks.append(chunk)
    raw = b"".join(chunks)
    head, _, body = raw.partition(b"\r\n\r\n")
    status_line = head.split(b"\r\n", 1)[0].decode("ascii")
    status_code = int(status_line.split(" ", 2)[1])
    parsed = cast("dict[str, object]", json.loads(body.decode("utf-8")))
    return status_code, parsed


class _CapturingLogHandler(logging.Handler):
    def __init__(self) -> None:
        super().__init__(level=logging.DEBUG)
        self.records: list[logging.LogRecord] = []

    def emit(self, record: logging.LogRecord) -> None:
        self.records.append(record)


class _KernelClient(Protocol):
    def execute(self, code: str) -> str: ...

    def get_shell_msg(self, *, timeout: float) -> dict[str, Any]: ...

    def get_iopub_msg(self, *, timeout: float) -> dict[str, Any]: ...


def _remaining_seconds(deadline: float, stage: str) -> float:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        msg = f"notebook kernel timed out after {KERNEL_TIMEOUT_SECONDS}s ({stage})"
        raise TimeoutError(msg)
    return remaining


def _execute_notebook_cell(kc: _KernelClient, code: str) -> tuple[str, str]:
    msg_id = kc.execute(code)
    deadline = time.monotonic() + KERNEL_TIMEOUT_SECONDS
    while True:
        reply = kc.get_shell_msg(timeout=_remaining_seconds(deadline, "shell reply"))
        parent = cast("dict[str, object]", reply.get("parent_header", {}))
        if parent.get("msg_id") == msg_id:
            content = cast("dict[str, object]", reply.get("content", {}))
            if content.get("status") != "ok":
                raw_tb = cast("list[str]", content.get("traceback", []))
                tb = "\n".join(raw_tb)
                msg = f"notebook cell failed: {content}\n{tb}"
                raise AssertionError(msg)
            break

    stdout_parts: list[str] = []
    stderr_parts: list[str] = []
    while True:
        msg_obj = kc.get_iopub_msg(timeout=_remaining_seconds(deadline, "iopub drain"))
        parent = cast("dict[str, object]", msg_obj.get("parent_header", {}))
        if parent.get("msg_id") != msg_id:
            continue
        msg_type = msg_obj.get("msg_type")
        content = cast("dict[str, object]", msg_obj.get("content", {}))
        if msg_type == "stream":
            text = str(content.get("text", ""))
            if content.get("name") == "stdout":
                stdout_parts.append(text)
            elif content.get("name") == "stderr":
                stderr_parts.append(text)
        elif msg_type == "status" and content.get("execution_state") == "idle":
            break
    return "".join(stdout_parts), "".join(stderr_parts)


def _run_notebook_cell_sync(
    env: dict[str, str],
    resolve_map: dict[str, list[str]],
    featured_url: str,
    work_dir: Path,
) -> tuple[str, str, dict[str, object]]:
    out_file = work_dir / "py-j168-notebook.json"
    jupyter_dir = work_dir / "jupyter"
    ipython_dir = work_dir / "ipython"
    jupyter_dir.mkdir(parents=True, exist_ok=True)
    ipython_dir.mkdir(parents=True, exist_ok=True)
    product_fields_json = {
        name: field.model_dump(mode="json", exclude_none=True)
        for name, field in PRODUCT_FIELDS.items()
    }
    kernel_env = {
        **env,
        "JUPYTER_RUNTIME_DIR": str(jupyter_dir / "runtime"),
        "JUPYTER_DATA_DIR": str(jupyter_dir / "data"),
        "JUPYTER_CONFIG_DIR": str(jupyter_dir / "config"),
        "IPYTHONDIR": str(ipython_dir),
    }
    km = KernelManager(kernel_name="python3")
    assert km.kernel_spec is not None
    km.kernel_spec.argv = [
        sys.executable,
        "-m",
        "ipykernel_launcher",
        "-f",
        "{connection_file}",
    ]
    kc: Any = None
    kernel_started = False
    nb_stdout = ""
    nb_stderr = ""
    try:
        km.start_kernel(env=kernel_env)
        kernel_started = True
        kc = km.client()
        kc.start_channels()
        kc.wait_for_ready(timeout=KERNEL_TIMEOUT_SECONDS)
        cell_code = f"""
import asyncio
import json
import logging
import warnings
from datetime import timedelta
from pathlib import Path
from goodfetch_collie_client.generated.models import PageField
from goodfetch_foxhound import AsyncCrawl, AsyncFoxhound, ExperimentalWarning, seed

warnings.filterwarnings("ignore", category=ExperimentalWarning)

captured = []
class Capture(logging.Handler):
    def emit(self, record):
        captured.append({{"logger": record.name, "level": record.levelno}})

logger = logging.getLogger("goodfetch")
logger.setLevel(logging.DEBUG)
logger.addHandler(Capture())

loop_before = asyncio.get_running_loop()
env_map = {json.dumps(env)}
resolve_map = {json.dumps(resolve_map)}
product_fields = {{
    k: PageField.model_validate(v)
    for k, v in {json.dumps(product_fields_json)}.items()
}}

crawl = AsyncCrawl()
home = crawl.label("home")
books = crawl.dataset("books", key=["id"])

@crawl.handle(home)
async def handle_home(ctx):
    read = await ctx.page.read(product_fields)
    await ctx.push(books, {{
        "id": str(read.values.get("id") or ""),
        "name": str(read.values.get("name") or ""),
        "price": str(read.values.get("price") or ""),
    }})

settings = {{
    "fetch": {{"tier": "http"}},
    "consent": {{"handling": "off"}},
    "network": {{"resolve": resolve_map}},
    "egress": {{"private_ranges": list(resolve_map)}},
    "politeness": {{"domain": {{"delay": timedelta(0), "concurrency": 2}}}},
}}
async with await AsyncFoxhound.connect(env=env_map) as foxhound:
    async with await foxhound.start_crawl(
        crawl,
        seeds=[seed({json.dumps(featured_url)}, home)],
        settings=settings,
    ) as crawl_run:
        report = await crawl_run.finish()
        async with crawl_run.records(books) as stream:
            recs = [record.value async for record in stream]

loop_after = asyncio.get_running_loop()
Path({json.dumps(str(out_file))}).write_text(
    json.dumps({{
        "lifecycle": report.lifecycle,
        "same_loop": loop_before is loop_after,
        "books": recs,
        "log_count": len(captured),
    }}),
    encoding="utf-8",
)
"""
        nb_stdout, nb_stderr = _execute_notebook_cell(
            cast("_KernelClient", kc), cell_code
        )
    finally:
        try:
            if kc is not None:
                kc.stop_channels()
        finally:
            if kernel_started:
                try:
                    km.shutdown_kernel(now=False)
                except Exception:
                    km.shutdown_kernel(now=True)
    return (
        nb_stdout,
        nb_stderr,
        cast("dict[str, object]", json.loads(out_file.read_text("utf-8"))),
    )


def _run_plain_script_sync(
    env: dict[str, str],
    resolve_map: dict[str, list[str]],
    featured_url: str,
    work_dir: Path,
) -> tuple[int, str, str, dict[str, object]]:
    out_file = work_dir / "py-j168-script.json"
    product_fields_json = {
        name: field.model_dump(mode="json", exclude_none=True)
        for name, field in PRODUCT_FIELDS.items()
    }
    script_code = f"""
import json
import logging
import warnings
from datetime import timedelta
from pathlib import Path
from goodfetch_collie_client.generated.models import PageField
from goodfetch_foxhound import Crawl, ExperimentalWarning, Foxhound, seed

warnings.filterwarnings("ignore", category=ExperimentalWarning)

captured = []
class Capture(logging.Handler):
    def emit(self, record):
        captured.append({{"logger": record.name, "level": record.levelno}})

logger = logging.getLogger("goodfetch")
logger.setLevel(logging.DEBUG)
logger.addHandler(Capture())

resolve_map = {json.dumps(resolve_map)}
product_fields = {{
    k: PageField.model_validate(v)
    for k, v in {json.dumps(product_fields_json)}.items()
}}

crawl = Crawl()
home = crawl.label("home")
books = crawl.dataset("books", key=["id"])

@crawl.handle(home)
def handle_home(ctx):
    read = ctx.page.read(product_fields)
    ctx.push(books, {{
        "id": str(read.values.get("id") or ""),
        "name": str(read.values.get("name") or ""),
        "price": str(read.values.get("price") or ""),
    }})

settings = {{
    "fetch": {{"tier": "http"}},
    "consent": {{"handling": "off"}},
    "network": {{"resolve": resolve_map}},
    "egress": {{"private_ranges": list(resolve_map)}},
    "politeness": {{"domain": {{"delay": timedelta(0), "concurrency": 2}}}},
}}
with Foxhound.connect(env={json.dumps(env)}) as foxhound:
    with foxhound.start_crawl(
        crawl,
        seeds=[seed({json.dumps(featured_url)}, home)],
        settings=settings,
    ) as crawl_run:
        report = crawl_run.finish()
        with crawl_run.records(books) as stream:
            recs = [record.value for record in stream]

Path({json.dumps(str(out_file))}).write_text(
    json.dumps({{
        "lifecycle": report.lifecycle,
        "books": recs,
        "log_count": len(captured),
    }}),
    encoding="utf-8",
)
"""
    proc = subprocess.run(
        [sys.executable, "-c", script_code],
        capture_output=True,
        env=env,
        timeout=60,
        check=False,
    )
    data = (
        cast("dict[str, object]", json.loads(out_file.read_text("utf-8")))
        if out_file.exists()
        else {}
    )
    return (
        proc.returncode,
        proc.stdout.decode(errors="replace"),
        proc.stderr.decode(errors="replace"),
        data,
    )


@pytest.mark.covers("story:11-1119", "story:11-1123")
@journey("J-168", "sdk-python", browser=True)
async def test_j168(run: JourneyRun) -> None:
    """J-168 on `sdk-python`."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-168 requires a Proving ground"
    home = run.env.get("GOODFETCH_HOME")
    assert home is not None, "GOODFETCH_HOME must be set"
    work_dir = Path(home).parent

    listing_url = await anyio.to_thread.run_sync(proving_ground.start_url, "catalog/1")
    featured_url = await anyio.to_thread.run_sync(proving_ground.start_url, "catalog/2")
    error_url = proving_ground.url("sitemap-seed.test", "/sitemaps/error.xml")
    set_cookie_url = proving_ground.url("cache.test", "/cookie/j168-call-one")
    check_cookie_two = proving_ground.url("cache.test", "/vary/j168-call-two")
    check_cookie_three = proving_ground.url("cache.test", "/vary/j168-call-three")

    goodfetch_logger = logging.getLogger("goodfetch")
    prev_level = goodfetch_logger.level
    service_log_handler = _CapturingLogHandler()

    slow_handler_settled = anyio.Event()

    async def send_json(
        client: SocketStream, status: int, payload: dict[str, object]
    ) -> None:
        reason = {
            200: "OK",
            400: "Bad Request",
            404: "Not Found",
            422: "Unprocessable Entity",
            500: "Internal Server Error",
            502: "Bad Gateway",
        }.get(status, "Error")
        body = json.dumps(payload).encode("utf-8")
        response = (
            f"HTTP/1.1 {status} {reason}\r\n"
            f"Content-Type: application/json\r\n"
            f"Content-Length: {len(body)}\r\n"
            f"Connection: close\r\n\r\n"
        ).encode("ascii") + body
        with contextlib.suppress(anyio.BrokenResourceError, anyio.ClosedResourceError):
            await client.send(response)

    async with contextlib.AsyncExitStack() as stack:
        goodfetch_logger.setLevel(logging.DEBUG)
        goodfetch_logger.addHandler(service_log_handler)

        def _restore_logger() -> None:
            goodfetch_logger.removeHandler(service_log_handler)
            goodfetch_logger.setLevel(prev_level)

        stack.callback(_restore_logger)
        stack.callback(_COOKIE_TEXT_BY_RUN.clear)
        stack.callback(_SLOW_PAGE_TWO_HOOKS.clear)

        foxhound = await stack.enter_async_context(
            await AsyncFoxhound.connect(env=run.env)
        )
        listener = await stack.enter_async_context(
            await anyio.create_tcp_listener(local_host="127.0.0.1", local_port=0)
        )
        port = cast(
            "tuple[str, int]", listener.extra(anyio.abc.SocketAttribute.local_address)
        )[1]

        async def handle_client(client: SocketStream) -> None:
            category = ""
            async with client:
                buf = b""
                while b"\r\n\r\n" not in buf:
                    try:
                        chunk = await client.receive(4096)
                    except anyio.EndOfStream:
                        return
                    if not chunk:
                        return
                    buf += chunk
                request_line = buf.split(b"\r\n", 1)[0].decode("ascii")
                raw_target = request_line.split(" ", 2)[1]
                parsed = urlsplit(raw_target)
                if parsed.path != "/books":
                    await send_json(client, 404, {"error": "not_found"})
                    return
                params = parse_qs(parsed.query)
                category = params.get("category", [""])[0]
                cookie_tag = params.get("cookie", [None])[0]

                tier: Literal["http", "browser"] = (
                    "browser" if category == "slow" else "http"
                )
                run_id: str | None = None
                if category == "listing":
                    seeds = [
                        seed(listing_url, HOME_LABEL, HomePayload(category="listing"))
                    ]
                    if cookie_tag == "set":
                        seeds.append(seed(set_cookie_url, COOKIE_LABEL))
                    elif cookie_tag == "three":
                        seeds.append(seed(check_cookie_three, COOKIE_LABEL))
                elif category == "featured":
                    seeds = [
                        seed(featured_url, HOME_LABEL, HomePayload(category="featured"))
                    ]
                    if cookie_tag == "two":
                        seeds.append(seed(check_cookie_two, COOKIE_LABEL))
                elif category == "slow":
                    run_id = SLOW_RUN_ID
                    seeds = [
                        seed(listing_url, HOME_LABEL, HomePayload(category="slow"))
                    ]
                elif category == "missing":
                    seeds = [
                        seed(featured_url, HOME_LABEL, HomePayload(category="missing"))
                    ]
                elif category == "upstream-error":
                    seeds = [
                        seed(
                            error_url,
                            HOME_LABEL,
                            HomePayload(category="upstream-error"),
                        )
                    ]
                elif category == "bad-schema":
                    seeds = [
                        seed(
                            featured_url, HOME_LABEL, HomePayload(category="bad-schema")
                        )
                    ]
                else:
                    await send_json(client, 400, {"error": "invalid_category"})
                    return

                crawl_scope = anyio.CancelScope()

                async def watch_disconnect() -> None:
                    with contextlib.suppress(
                        anyio.EndOfStream,
                        anyio.ClosedResourceError,
                        anyio.BrokenResourceError,
                    ):
                        while True:
                            data = await client.receive(1)
                            if not data:
                                break
                    crawl_scope.cancel()

                async def run_endpoint() -> None:
                    with crawl_scope:
                        async with await foxhound.start_crawl(
                            BOOKS_CRAWL,
                            seeds=seeds,
                            run_id=run_id,
                            settings=_site_settings(proving_ground, tier),
                        ) as crawl_run:
                            report = await crawl_run.finish()
                            reqs = report.requests
                            handler_skipped = reqs is not None and any(
                                entry.name == "handler" and entry.count > 0
                                for entry in (reqs.by_skip_reason or [])
                            )
                            if handler_skipped:
                                await send_json(
                                    client,
                                    404,
                                    {
                                        "error": "category_not_found",
                                        "skipReason": "handler",
                                        "runId": crawl_run.id,
                                    },
                                )
                                return

                            if reqs is not None and reqs.failed > 0:
                                failed = await crawl_run.failed_requests()
                                failed_codes = [
                                    item.root.error.code
                                    for item in failed
                                    if item.root.kind == "failed"
                                ]
                                is_record_invalid = (
                                    "record_invalid" in failed_codes
                                    or any(
                                        entry.name == "record_invalid"
                                        and entry.count > 0
                                        for entry in (reqs.by_error_code or [])
                                    )
                                )
                                if is_record_invalid:
                                    await send_json(
                                        client,
                                        422,
                                        {
                                            "error": "record_invalid",
                                            "code": "record_invalid",
                                            "runId": crawl_run.id,
                                        },
                                    )
                                    return
                                if failed_codes:
                                    first_code = failed_codes[0]
                                elif reqs.by_error_code:
                                    first_code = reqs.by_error_code[0].name
                                else:
                                    msg = "failed request carried no typed error code"
                                    raise AssertionError(msg)
                                await send_json(
                                    client,
                                    502,
                                    {
                                        "error": "upstream_failed",
                                        "code": first_code,
                                        "runId": crawl_run.id,
                                    },
                                )
                                return

                            books = await _collect_books(crawl_run)
                            await send_json(
                                client,
                                200,
                                {
                                    "category": category,
                                    "runId": crawl_run.id,
                                    "books": books,
                                },
                            )

                try:
                    async with anyio.create_task_group() as group:
                        group.start_soon(watch_disconnect)
                        await run_endpoint()
                        group.cancel_scope.cancel()
                finally:
                    if category == "slow":
                        slow_handler_settled.set()

        first_resp: tuple[int, dict[str, object]] | None = None
        second_resp: tuple[int, dict[str, object]] | None = None
        third_resp: tuple[int, dict[str, object]] | None = None
        first_books: list[dict[str, str]] = []
        second_books: list[dict[str, str]] = []
        third_books: list[dict[str, str]] = []

        saw_browser_during_slow = False
        stopped_lifecycle: Lifecycle | None = None
        stopped_completeness: Completeness | None = None
        stopped_has_checkpoint = False
        stopped_reason_kind = ""
        live_runs_after_disconnect = -1
        browsers_after_disconnect: list[str] = []

        missing_resp: tuple[int, dict[str, object]] | None = None
        upstream_resp: tuple[int, dict[str, object]] | None = None
        bad_schema_resp: tuple[int, dict[str, object]] | None = None

        script_exit = -1
        script_stdout = ""
        script_stderr = ""
        script_data: dict[str, object] = {}
        notebook_stdout = ""
        notebook_stderr = ""
        notebook_data: dict[str, object] = {}

        async with anyio.create_task_group() as server_group:
            server_group.start_soon(listener.serve, handle_client)
            try:

                async def step_concurrent_calls() -> None:
                    nonlocal first_resp, second_resp, third_resp
                    nonlocal first_books, second_books, third_books
                    cookie_set = anyio.Event()
                    second_done = anyio.Event()

                    def on_cookie(text: str) -> None:
                        if "Cookie: visitor=j168-call-one." in text:
                            cookie_set.set()

                    async def hold_listing() -> None:
                        await second_done.wait()

                    _COOKIE_HOOKS_BY_URL[set_cookie_url] = on_cookie
                    _LISTING_HOOKS_BY_URL[listing_url] = hold_listing
                    try:

                        async def call_one() -> None:
                            nonlocal first_resp
                            try:
                                first_resp = await _http_get_json(
                                    port, "/books?category=listing&cookie=set"
                                )
                            finally:
                                cookie_set.set()

                        async def call_two() -> None:
                            nonlocal second_resp
                            try:
                                await cookie_set.wait()
                                second_resp = await _http_get_json(
                                    port, "/books?category=featured&cookie=two"
                                )
                            finally:
                                second_done.set()

                        async with anyio.create_task_group() as req_group:
                            req_group.start_soon(call_one)
                            req_group.start_soon(call_two)
                        _LISTING_HOOKS_BY_URL.pop(listing_url, None)
                        third_resp = await _http_get_json(
                            port, "/books?category=listing&cookie=three"
                        )
                        assert first_resp is not None
                        assert second_resp is not None
                        assert third_resp is not None
                        first_books = cast(
                            "list[dict[str, str]]", first_resp[1]["books"]
                        )
                        second_books = cast(
                            "list[dict[str, str]]", second_resp[1]["books"]
                        )
                        third_books = cast(
                            "list[dict[str, str]]", third_resp[1]["books"]
                        )
                    finally:
                        _COOKIE_HOOKS_BY_URL.pop(set_cookie_url, None)
                        _LISTING_HOOKS_BY_URL.pop(listing_url, None)
                        second_done.set()

                await run.step(
                    "Start a web service sharing one Foxhound connection and call "
                    "`/books?category=listing` and `/books?category=featured` "
                    "simultaneously, then call `/books?category=listing` again",
                    step_concurrent_calls,
                )

                async def step_disconnect() -> None:
                    nonlocal saw_browser_during_slow
                    nonlocal stopped_lifecycle, stopped_completeness
                    nonlocal stopped_has_checkpoint, stopped_reason_kind
                    nonlocal live_runs_after_disconnect, browsers_after_disconnect

                    page_two_ready = anyio.Event()
                    _SLOW_PAGE_TWO_HOOKS.append(page_two_ready)
                    raw_client = await anyio.connect_tcp("127.0.0.1", port)
                    try:
                        await raw_client.send(
                            b"GET /books?category=slow HTTP/1.1\r\n"
                            b"Host: 127.0.0.1\r\n\r\n"
                        )
                        with anyio.fail_after(30):
                            await page_two_ready.wait()
                        saw_browser_during_slow = sys.platform == "win32" or bool(
                            await anyio.to_thread.run_sync(_browser_processes, home)
                        )
                    finally:
                        _SLOW_PAGE_TWO_HOOKS.clear()
                        await raw_client.aclose()

                    with anyio.fail_after(30):
                        await slow_handler_settled.wait()
                    view = await foxhound.open_crawl_run(SLOW_RUN_ID)
                    try:
                        report = await view.report()
                    finally:
                        await view.close()
                    stopped_lifecycle = report.lifecycle
                    stopped_completeness = report.completeness
                    stopped_has_checkpoint = report.checkpoint is not None
                    stopped_reason_kind = (
                        report.stop_reason.root.kind
                        if report.stop_reason is not None
                        else ""
                    )
                    live_runs_after_disconnect = await _live_run_count(foxhound)
                    browsers_after_disconnect = await anyio.to_thread.run_sync(
                        _browser_processes, home
                    )

                await run.step(
                    "Call `/books?category=slow` on the browser tier, disconnect the "
                    "caller mid-crawl, and inspect the stopped Run and lingering "
                    "resources",
                    step_disconnect,
                )

                async def step_typed_statuses() -> None:
                    nonlocal missing_resp, upstream_resp, bad_schema_resp
                    missing_resp = await _http_get_json(port, "/books?category=missing")
                    upstream_resp = await _http_get_json(
                        port, "/books?category=upstream-error"
                    )
                    bad_schema_resp = await _http_get_json(
                        port, "/books?category=bad-schema"
                    )

                await run.step(
                    "Call `/books?category=missing`, `/books?category=upstream-error` "
                    "and `/books?category=bad-schema` to map handler skip, failed "
                    "request and `record_invalid` to typed HTTP responses",
                    step_typed_statuses,
                )

                async def step_script_and_notebook() -> None:
                    nonlocal script_exit, script_stdout, script_stderr
                    nonlocal script_data, notebook_stdout, notebook_stderr
                    nonlocal notebook_data
                    resolve_map = {
                        host: [address]
                        for host, address in proving_ground.resolve.items()
                    }
                    env_dict = dict(run.env)
                    (
                        script_exit,
                        script_stdout,
                        script_stderr,
                        script_data,
                    ) = await anyio.to_thread.run_sync(
                        _run_plain_script_sync,
                        env_dict,
                        resolve_map,
                        featured_url,
                        work_dir,
                    )
                    (
                        notebook_stdout,
                        notebook_stderr,
                        notebook_data,
                    ) = await anyio.to_thread.run_sync(
                        _run_notebook_cell_sync,
                        env_dict,
                        resolve_map,
                        featured_url,
                        work_dir,
                    )

                await run.step(
                    "Run the same crawl outside the web service from a plain script "
                    "(and in Python also from a Jupyter notebook cell) with a custom "
                    "logger attached and inspect stdout and captured logs",
                    step_script_and_notebook,
                )

                async def check_concurrent() -> None:
                    assert first_resp is not None and first_resp[0] == 200
                    assert second_resp is not None and second_resp[0] == 200
                    assert third_resp is not None and third_resp[0] == 200
                    id1 = cast("str", first_resp[1]["runId"])
                    id2 = cast("str", second_resp[1]["runId"])
                    id3 = cast("str", third_resp[1]["runId"])
                    assert len({id1, id2, id3}) == 3
                    assert len(first_books) == 100
                    assert len(second_books) == 1
                    assert len(third_books) == 100
                    assert third_books == first_books
                    c1 = _COOKIE_TEXT_BY_RUN.get(id1, [])
                    c2 = _COOKIE_TEXT_BY_RUN.get(id2, [])
                    c3 = _COOKIE_TEXT_BY_RUN.get(id3, [])
                    assert any("Cookie: visitor=j168-call-one." in t for t in c1), c1
                    assert any("Cookie: none." in t for t in c2), c2
                    assert any("Cookie: none." in t for t in c3), c3

                await run.check(
                    "Two simultaneous calls and the later call return HTTP 200 with "
                    "distinct Run IDs, isolated sessions and the right books",
                    check_concurrent,
                )

                await run.expect_task(
                    "The oracle verifies the listing category's books",
                    {"status": "success", "records": first_books},
                )

                await run.expect_task(
                    "The oracle verifies the featured category's books",
                    {"status": "success", "records": second_books},
                )

                async def check_disconnect() -> None:
                    assert saw_browser_during_slow is True
                    assert stopped_lifecycle == Lifecycle.stopped
                    assert stopped_completeness == Completeness.incomplete
                    assert stopped_has_checkpoint is True
                    assert stopped_reason_kind == "abort"
                    assert live_runs_after_disconnect == 0
                    assert browsers_after_disconnect == []

                await run.check(
                    "The disconnected caller stops its crawl at a Checkpoint and "
                    "leaves zero live Runs and zero browser processes",
                    check_disconnect,
                )

                async def check_typed_statuses() -> None:
                    assert missing_resp is not None
                    assert missing_resp[0] == 404
                    assert missing_resp[1].get("skipReason") == "handler"
                    assert upstream_resp is not None
                    assert upstream_resp[0] == 502
                    assert upstream_resp[1].get("code") == "response_unavailable", (
                        upstream_resp
                    )
                    assert bad_schema_resp is not None
                    assert bad_schema_resp[0] == 422
                    assert bad_schema_resp[1].get("code") == "record_invalid"

                await run.check(
                    "A handler skip surfaces as `bySkipReason.handler` mapped to 404, "
                    "a failed request surfaces as a typed error mapped to 502, and a "
                    "Record failing its schema fails its request with `record_invalid` "
                    "mapped to 422",
                    check_typed_statuses,
                )

                async def check_script_and_notebook() -> None:
                    assert script_exit == 0, script_stderr
                    assert script_stdout == ""
                    assert script_stderr == ""
                    assert script_data.get("lifecycle") == "finished"
                    assert script_data.get("books") == second_books
                    log_count = script_data.get("log_count")
                    assert isinstance(log_count, int) and log_count > 0
                    assert len(service_log_handler.records) > 0
                    assert notebook_stdout == "", notebook_stdout
                    assert notebook_stderr == "", notebook_stderr
                    assert notebook_data.get("lifecycle") == "finished"
                    assert notebook_data.get("same_loop") is True
                    assert notebook_data.get("books") == second_books
                    nb_log_count = notebook_data.get("log_count")
                    assert isinstance(nb_log_count, int) and nb_log_count > 0

                await run.check(
                    "The same crawl runs from a plain script (and a Python notebook "
                    "cell) with library logs delivered to the service logger and "
                    "standard output empty",
                    check_script_and_notebook,
                )
            finally:
                server_group.cancel_scope.cancel()
