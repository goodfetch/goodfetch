"""Layer 3 Crawlee Python (`crawlee==1.11.4`) competitor adapter.

Speaks symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
`ready` -> `run` -> `done` -> `quit`) protocols (spec #4144, ticket #4175).
"""

from __future__ import annotations

import asyncio
import json
import os
import re
import sys
import tempfile
import time
from datetime import timedelta
from pathlib import Path
from typing import TYPE_CHECKING, Any
from urllib.parse import urljoin, urlparse

from crawlee import ConcurrencySettings
from crawlee.configuration import Configuration
from crawlee.crawlers import BeautifulSoupCrawler

if TYPE_CHECKING:
    from crawlee.crawlers import BeautifulSoupCrawlingContext


def _parse_disallow_rules(robots_txt: str) -> list[str]:
    """Parse `Disallow:` rules for `User-agent: *` (RFC 9309 wildcard-aware)."""
    rules: list[str] = []
    applies = False
    for raw in robots_txt.splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        low = line.lower()
        if low.startswith("user-agent:"):
            applies = line[len("user-agent:") :].strip() == "*"
        elif applies and low.startswith("disallow:"):
            pat = line[len("disallow:") :].strip()
            if pat:
                rules.append(pat)
    return rules


def _is_disallowed(pathname: str, rules: list[str]) -> bool:
    """Return True when `pathname` matches any RFC 9309 `Disallow:` rule."""
    for rule in rules:
        if "*" in rule:
            pattern = "^" + re.escape(rule).replace(r"\*", ".*")
            if re.search(pattern, pathname):
                return True
        elif pathname.startswith(rule):
            return True
    return False


async def _fetch_robots(seed_url: str) -> list[str]:
    """Fetch and parse `/robots.txt` `Disallow:` rules for the seed origin."""
    parsed = urlparse(seed_url)
    robots_url = f"{parsed.scheme}://{parsed.netloc}/robots.txt"
    try:
        import urllib.request

        def _read_robots() -> str:
            with urllib.request.urlopen(robots_url, timeout=5) as resp:
                return resp.read().decode("utf-8", errors="replace")

        text = await asyncio.to_thread(_read_robots)
    except OSError:
        return []
    else:
        return _parse_disallow_rules(text)


async def run_trial(spec: dict[str, Any]) -> dict[str, Any]:
    """Run one Crawlee Python BeautifulSoupCrawler trial against the Proving ground."""
    started = time.perf_counter()
    seed_url = str(spec["seed_url"])
    scenario = str(spec.get("scenario", "raw"))
    target = max(1, int(spec.get("expected_pages", 1)))
    concurrency = max(1, int(spec.get("concurrency", 4)))
    respect_robots = bool(spec.get("respect_robots", False))

    robots_cache: dict[str, list[str]] = {}
    parsed_seed = urlparse(seed_url)
    seed_origin = parsed_seed.netloc
    seed_port = parsed_seed.port

    async def _robots_for(url: str) -> list[str]:
        if not respect_robots:
            return []
        origin = urlparse(url).netloc
        if origin not in robots_cache:
            robots_cache[origin] = await _fetch_robots(url)
        return robots_cache[origin]

    if respect_robots:
        await _robots_for(seed_url)

    items: list[dict[str, Any]] = []
    seen: set[str] = set()

    with tempfile.TemporaryDirectory(prefix="gf-crawlee-py-") as storage_dir:
        config = Configuration(
            purge_on_start=True,
            storage_dir=storage_dir,
        )
        crawler = BeautifulSoupCrawler(
            configuration=config,
            max_requests_per_crawl=max(target * 2, target + 8),
            max_request_retries=0,
            request_handler_timeout=timedelta(seconds=30),
            concurrency_settings=ConcurrencySettings(
                min_concurrency=1,
                max_concurrency=concurrency,
                desired_concurrency=concurrency,
            ),
        )

        @crawler.router.default_handler
        async def handle_page(context: BeautifulSoupCrawlingContext) -> None:
            url = context.request.url
            if url in seen or len(items) >= target:
                return
            status = int(context.http_response.status_code)
            body = await context.http_response.read()
            if status == 200:
                seen.add(url)
                items.append({"url": url, "status": status, "bytes": len(body)})

            if len(items) >= target:
                return

            next_urls: list[str] = []
            for anchor in context.soup.find_all("a", href=True):
                href = str(anchor["href"])
                resolved = urljoin(url, href).split("#", 1)[0]
                parsed = urlparse(resolved)
                if parsed.scheme not in {"http", "https"}:
                    continue
                if scenario == "polite":
                    host = parsed.hostname or ""
                    if not host.endswith(".localhost") or parsed.port != seed_port:
                        continue
                elif parsed.netloc != seed_origin:
                    continue
                rules = await _robots_for(resolved)
                if rules and _is_disallowed(parsed.path, rules):
                    continue
                if resolved not in seen:
                    next_urls.append(resolved)
            if next_urls:
                await context.add_requests(next_urls)

        await crawler.run([seed_url])

    elapsed_ms = (time.perf_counter() - started) * 1000.0
    fetched = len(items)
    ok = fetched >= target
    return {
        "ok": ok,
        "error": None if ok else f"Crawlee-py fetched {fetched}/{target} pages",
        "pages_fetched": fetched,
        "items": items,
        "browser_launched": False,
        "elapsed_ms": elapsed_ms,
    }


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
            result = await run_trial(msg["spec"])
            _emit({"type": "done", "id": msg["id"], "result": result})
    return 0


def main() -> int:
    """CLI entry point for the Crawlee Python Layer 3 adapter."""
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
