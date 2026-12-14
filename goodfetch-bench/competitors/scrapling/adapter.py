"""Layer 3 Scrapling (`scrapling==0.5.3`) competitor adapter (spec #4667, ticket #4670).

Speaks symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
`ready` -> `run` -> `done` -> `quit`) protocols across `raw`, `polite`,
`realistic`, `handled`, and `extraction` workloads on both `Default` and
`Matched` axes without launching a browser.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import sys
import time
from collections import deque
from pathlib import Path
from typing import TYPE_CHECKING, Any
from urllib.parse import urljoin, urlparse

from protego import Protego
from scrapling.fetchers import FetcherSession

if TYPE_CHECKING:
    from scrapling.engines.toolbelt.custom import Response

_PROTO_OUT = sys.stdout


def _collapse_ws(text: str) -> str:
    return " ".join(text.split())


def _opt_text(raw: str | None) -> str | None:
    if raw is None:
        return None
    cleaned = _collapse_ws(raw)
    return cleaned or None


def _extract_handled_fields(page: Response) -> dict[str, str | None]:
    """Extract all 20 handled fields from an `article.localhost` page via Scrapling."""

    def first_text(selector: str) -> str | None:
        found = page.css(selector)
        if not found:
            return None
        return _opt_text(found[0].get_all_text())

    def first_attr(selector: str, attr: str) -> str | None:
        found = page.css(selector)
        if not found:
            return None
        return _opt_text(found[0].attrib.get(attr))

    fields: dict[str, str | None] = {
        "title": first_text("title"),
        "name": first_text("article.item h1.name"),
        "id": first_attr("article.item", "data-id"),
        "home": first_attr("nav a", "href"),
        "home_label": first_text("nav a"),
        "header": first_text("header p"),
        "nav": first_text("nav p"),
        "footer": first_text("footer p"),
    }

    child_links = page.css("ul.pages li > a")
    if len(child_links) >= 1:
        fields["first_child"] = _opt_text(child_links[0].attrib.get("href"))
        fields["first_child_name"] = _opt_text(child_links[0].get_all_text())
    else:
        fields["first_child"] = None
        fields["first_child_name"] = None
    if len(child_links) >= 2:
        fields["second_child"] = _opt_text(child_links[1].attrib.get("href"))
        fields["second_child_name"] = _opt_text(child_links[1].get_all_text())
    else:
        fields["second_child"] = None
        fields["second_child_name"] = None

    paragraphs = page.css("article.item > p")
    for idx in range(1, 9):
        key = f"paragraph_{idx}"
        if idx - 1 < len(paragraphs):
            fields[key] = _opt_text(paragraphs[idx - 1].get_all_text())
        else:
            fields[key] = None
    return fields


def _extract_main_article(page: Response, requested_format: str) -> tuple[str, str]:
    """Extract title and multi-paragraph main content via Scrapling selectors."""
    title_nodes = page.css("title")
    title = _collapse_ws(title_nodes[0].get_all_text()) if title_nodes else ""

    paragraphs = [
        _collapse_ws(node.get_all_text())
        for node in page.css("article.item > p")
        if _collapse_ws(node.get_all_text())
    ]
    if not paragraphs:
        paragraphs = [
            _collapse_ws(node.get_all_text())
            for node in page.css("main p")
            if not node.css(".ad-slot") and _collapse_ws(node.get_all_text())
        ]

    if requested_format == "markdown":
        heading_nodes = page.css("article.item h1.name")
        heading = _collapse_ws(heading_nodes[0].get_all_text()) if heading_nodes else ""
        parts = ([f"# {heading}"] if heading else []) + paragraphs
        return title, "\n\n".join(parts)
    return title, "\n\n".join(paragraphs)


def _steady_rate(
    fetched: int,
    first_result_ms: float | None,
    last_consumed_ms: float | None,
) -> float | None:
    if (
        fetched < 2
        or first_result_ms is None
        or last_consumed_ms is None
        or last_consumed_ms <= first_result_ms
    ):
        return None
    return (fetched - 1) / ((last_consumed_ms - first_result_ms) / 1000.0)


async def run_trial(spec: dict[str, Any]) -> dict[str, Any]:
    """Run one Scrapling HTTP crawl or extraction trial against the Proving ground."""
    started = time.perf_counter()
    seed_url = str(spec["seed_url"])
    scenario = str(spec.get("scenario", "raw"))
    target = max(1, int(spec.get("expected_pages", 1)))
    concurrency = max(1, int(spec.get("concurrency", 4)))
    respect_robots = bool(spec.get("respect_robots", False))
    extract_main = (
        bool(spec.get("extract_main_content", False)) or scenario == "extraction"
    )
    guarantee_axis = str(spec.get("guarantee_axis", "matched"))
    timeout_s = max(1.0, float(spec.get("timeout_ms", 30000)) / 1000.0)
    extra = spec.get("extra") if isinstance(spec.get("extra"), dict) else {}
    raw_format = str(extra.get("format", "text")).strip()
    req_format = "markdown" if raw_format == "markdown" else "text"

    parsed_seed = urlparse(seed_url)
    seed_origin = parsed_seed.netloc
    seed_port = parsed_seed.port

    items: list[dict[str, Any]] = []
    seen_urls: set[str] = set()
    queued: set[str] = {seed_url}
    queue: deque[str] = deque([seed_url])
    robots_cache: dict[str, Protego | None] = {}
    robots_locks: dict[str, asyncio.Lock] = {}
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None
    handler_calls = 0

    stealthy_headers = guarantee_axis == "default"

    async with FetcherSession(
        impersonate=None,
        stealthy_headers=stealthy_headers,
        follow_redirects=True,
        retries=0,
        timeout=timeout_s,
    ) as session:

        async def _allowed_by_robots(url: str) -> bool:
            if not respect_robots:
                return True
            parsed = urlparse(url)
            origin = parsed.netloc
            if origin not in robots_cache:
                lock = robots_locks.setdefault(origin, asyncio.Lock())
                async with lock:
                    if origin not in robots_cache:
                        robots_url = f"{parsed.scheme}://{origin}/robots.txt"
                        try:
                            resp = await session.get(
                                robots_url,
                                timeout=min(5.0, timeout_s),
                            )
                            if resp.status == 200:
                                raw_robots = (
                                    resp.body.decode("utf-8", errors="replace")
                                    if resp.body
                                    else str(resp.text)
                                )
                                robots_cache[origin] = Protego.parse(raw_robots)
                            else:
                                robots_cache[origin] = None
                        except Exception:
                            robots_cache[origin] = None
            rules = robots_cache.get(origin)
            return True if rules is None else bool(rules.can_fetch(url, "*"))

        if respect_robots:
            await _allowed_by_robots(seed_url)

        sem = asyncio.Semaphore(concurrency)
        in_flight: set[asyncio.Task[None]] = set()

        async def _fetch_one(url: str) -> None:
            nonlocal first_result_ms, last_consumed_ms, handler_calls
            async with sem:
                if len(items) >= target:
                    return
                if not await _allowed_by_robots(url):
                    return
                try:
                    resp = await session.get(url, timeout=timeout_s)
                except Exception:
                    return
                final_url = str(resp.url or url)
                status = int(resp.status)
                body_len = (
                    len(resp.body) if resp.body else len(str(resp.text).encode("utf-8"))
                )

                if len(items) < target and (status == 200 or status >= 400):
                    if final_url not in seen_urls:
                        seen_urls.add(final_url)
                        seen_urls.add(url)
                        now_ms = (time.perf_counter() - started) * 1000.0
                        if first_result_ms is None:
                            first_result_ms = now_ms
                        last_consumed_ms = now_ms

                        item: dict[str, Any] = {
                            "url": final_url,
                            "status": status,
                            "bytes": body_len,
                        }
                        if scenario == "handled" and status == 200:
                            fields = _extract_handled_fields(resp)
                            item["title"] = fields.get("title")
                            item["format"] = "fields"
                            item["fields"] = fields
                            handler_calls += 1
                        elif extract_main and status == 200:
                            title, main_text = _extract_main_article(resp, req_format)
                            item["title"] = title
                            item["main_text"] = main_text
                            item["format"] = req_format
                        items.append(item)

                if len(items) >= target or status != 200:
                    return

                for href in resp.css("a[href]::attr(href)").getall():
                    resolved = urljoin(final_url, str(href)).split("#", 1)[0]
                    parsed = urlparse(resolved)
                    if parsed.scheme not in {"http", "https"}:
                        continue
                    if scenario == "polite":
                        host = parsed.hostname or ""
                        if not host.endswith(".localhost") or parsed.port != seed_port:
                            continue
                    elif parsed.netloc != seed_origin:
                        continue
                    if resolved not in queued:
                        queued.add(resolved)
                        queue.append(resolved)

        while (queue or in_flight) and len(items) < target:
            while queue and len(in_flight) < concurrency and len(items) < target:
                nxt = queue.popleft()
                task = asyncio.create_task(_fetch_one(nxt))
                in_flight.add(task)
                task.add_done_callback(in_flight.discard)
            if in_flight:
                await asyncio.wait(in_flight, return_when=asyncio.FIRST_COMPLETED)

        if in_flight:
            await asyncio.gather(*in_flight, return_exceptions=True)

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    fetched = len(items)
    ok = fetched >= target
    result: dict[str, Any] = {
        "ok": ok,
        "error": None if ok else f"Scrapling fetched {fetched}/{target} pages",
        "pages_fetched": fetched,
        "items": items,
        "browser_launched": False,
        "elapsed_ms": close_completed_ms,
        "delivery_timing": {
            "first_result_ms": first_result_ms,
            "last_consumed_ms": last_consumed_ms,
            "close_completed_ms": close_completed_ms,
            "steady_rate_per_sec": _steady_rate(
                fetched,
                first_result_ms,
                last_consumed_ms,
            ),
        },
    }
    if scenario == "handled":
        result["handler_calls"] = handler_calls
    return result


def _arg_value(args: list[str], flag: str) -> str | None:
    try:
        idx = args.index(flag)
    except ValueError:
        return None
    return args[idx + 1] if idx + 1 < len(args) else None


def _emit(payload: dict[str, Any]) -> None:
    _PROTO_OUT.write(json.dumps(payload) + "\n")
    _PROTO_OUT.flush()


async def _run_warm_loop() -> int:
    _emit({"type": "ready", "protocol": 1, "pid": os.getpid()})
    for raw in sys.stdin:
        trimmed = raw.strip()
        if not trimmed:
            continue
        try:
            msg = json.loads(trimmed)
        except json.JSONDecodeError:
            continue
        kind = msg.get("type")
        if kind == "quit":
            break
        if kind == "run":
            try:
                result = await run_trial(msg["spec"])
                _emit({"type": "done", "id": msg["id"], "result": result})
            except Exception as exc:
                _emit({"type": "error", "id": msg["id"], "message": str(exc)})
    return 0


def main() -> int:
    """CLI entry point for the Scrapling Layer 3 adapter."""
    sys.stdout = sys.stderr
    logging.getLogger("scrapling").setLevel(logging.CRITICAL)
    args = sys.argv[1:]
    if "--warm" in args:
        return asyncio.run(_run_warm_loop())

    spec_path = _arg_value(args, "--spec")
    out_path = _arg_value(args, "--out")
    if not spec_path or not out_path:
        sys.stderr.write(
            "usage: adapter.py --spec <in.json> --out <out.json> | --warm\n",
        )
        return 2
    spec = json.loads(Path(spec_path).read_text(encoding="utf-8"))
    result = asyncio.run(run_trial(spec))
    Path(out_path).write_text(json.dumps(result, indent=2), encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
