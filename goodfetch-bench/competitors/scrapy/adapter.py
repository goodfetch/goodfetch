"""Layer 3 Scrapy (`scrapy==2.19.0`) competitor adapter.

Speaks symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
`ready` -> `run` -> `done` -> `quit`) protocols (spec #4144, ticket #4175).
Because Twisted's reactor cannot be restarted inside one Python process, the
`--warm` host dispatches each trial to a short-lived worker subprocess and
reaps it completely before emitting `done` so zero children survive.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import TYPE_CHECKING, Any, ClassVar
from urllib.parse import urlparse

import scrapy
from scrapy.crawler import CrawlerProcess

if TYPE_CHECKING:
    from collections.abc import AsyncIterator, Callable, Iterator


def run_scrapy_in_process(spec: dict[str, Any]) -> dict[str, Any]:
    """Execute one Scrapy crawl inside the current process."""
    started = time.perf_counter()
    seed_url = str(spec["seed_url"])
    scenario = str(spec.get("scenario", "raw"))
    target = max(1, int(spec.get("expected_pages", 1)))
    concurrency = max(1, int(spec.get("concurrency", 4)))
    respect_robots = bool(spec.get("respect_robots", False))
    render_js = bool(spec.get("render_js", False))

    parsed = urlparse(seed_url)
    allowed_domain = parsed.hostname or "127.0.0.1"
    seed_port = parsed.port
    items: list[dict[str, Any]] = []
    seen: set[str] = set()

    def _same_scope(url: str) -> bool:
        p = urlparse(url)
        if p.scheme not in {"http", "https"}:
            return False
        if seed_port is not None and p.port != seed_port:
            return False
        host = p.hostname or ""
        if scenario == "polite":
            return host.endswith(".localhost")
        return host == allowed_domain

    def _make_request(
        url: str,
        cb: Callable[[scrapy.http.Response], Iterator[scrapy.Request]],
    ) -> scrapy.Request:
        meta = {"playwright": True} if render_js else {}
        return scrapy.Request(url, callback=cb, meta=meta)

    class BenchSpider(scrapy.Spider):
        name = "goodfetch_bench_scrapy"
        start_urls: ClassVar[list[str]] = [seed_url]

        async def start(self) -> AsyncIterator[scrapy.Request]:
            yield _make_request(seed_url, self.parse)

        def parse(
            self,
            response: scrapy.http.Response,
        ) -> Iterator[scrapy.Request]:
            if len(items) >= target:
                return
            url = response.url
            if response.status == 200 and url not in seen:
                seen.add(url)
                items.append(
                    {
                        "url": url,
                        "status": int(response.status),
                        "bytes": len(response.body),
                    },
                )
            if len(items) >= target:
                return
            for href in response.css("a::attr(href)").getall():
                resolved = response.urljoin(href).split("#", 1)[0]
                if resolved not in seen and _same_scope(resolved):
                    yield _make_request(resolved, self.parse)

    settings: dict[str, Any] = {
        "LOG_ENABLED": False,
        "TELNETCONSOLE_ENABLED": False,
        "ROBOTSTXT_OBEY": respect_robots,
        "CONCURRENT_REQUESTS": concurrency,
        "CONCURRENT_REQUESTS_PER_DOMAIN": concurrency,
        "RETRY_ENABLED": False,
        "CLOSESPIDER_PAGECOUNT": target,
        "DOWNLOAD_TIMEOUT": 15,
        "COOKIES_ENABLED": False,
    }
    if render_js:
        settings["DOWNLOAD_HANDLERS"] = {
            "http": "scrapy_playwright.handler.ScrapyPlaywrightDownloadHandler",
            "https": "scrapy_playwright.handler.ScrapyPlaywrightDownloadHandler",
        }
        settings["TWISTED_REACTOR"] = (
            "twisted.internet.asyncioreactor.AsyncioSelectorReactor"
        )

    process = CrawlerProcess(settings=settings)
    process.crawl(BenchSpider)
    process.start()

    elapsed_ms = (time.perf_counter() - started) * 1000.0
    fetched = len(items)
    ok = fetched >= target
    return {
        "ok": ok,
        "error": None if ok else f"Scrapy fetched {fetched}/{target} pages",
        "pages_fetched": fetched,
        "items": items,
        "browser_launched": render_js,
        "elapsed_ms": elapsed_ms,
    }


def _run_warm_trial(spec: dict[str, Any]) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="gf-scrapy-warm-") as tmp:
        spec_file = Path(tmp) / "spec.json"
        out_file = Path(tmp) / "out.json"
        spec_file.write_text(json.dumps(spec), encoding="utf-8")
        proc = subprocess.run(
            [
                sys.executable,
                str(Path(__file__).resolve()),
                "--spec",
                str(spec_file),
                "--out",
                str(out_file),
            ],
            check=False,
            capture_output=True,
            text=True,
        )
        if proc.returncode != 0 or not out_file.exists():
            stderr_msg = proc.stderr.strip()
            return {
                "ok": False,
                "error": f"scrapy worker exited {proc.returncode}: {stderr_msg}",
                "pages_fetched": 0,
                "items": [],
                "browser_launched": False,
                "elapsed_ms": 0.0,
            }
        return json.loads(out_file.read_text(encoding="utf-8"))


def _arg_value(args: list[str], flag: str) -> str | None:
    try:
        idx = args.index(flag)
    except ValueError:
        return None
    if idx + 1 >= len(args):
        return None
    return args[idx + 1]


def _emit(payload: dict[str, Any]) -> None:
    sys.stdout.write(json.dumps(payload) + "\n")
    sys.stdout.flush()


def main() -> int:
    """CLI entry point for the Scrapy Layer 3 adapter."""
    args = sys.argv[1:]
    if "--warm" in args:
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
                result = _run_warm_trial(msg["spec"])
                _emit({"type": "done", "id": msg["id"], "result": result})
        return 0

    spec_path = _arg_value(args, "--spec")
    out_path = _arg_value(args, "--out")
    if not spec_path or not out_path:
        sys.stderr.write(
            "usage: adapter.py --spec <in.json> --out <out.json> | --warm\n",
        )
        return 2
    spec = json.loads(Path(spec_path).read_text(encoding="utf-8"))
    result = run_scrapy_in_process(spec)
    Path(out_path).write_text(json.dumps(result, indent=2), encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
