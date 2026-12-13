"""Layer 3 Crawlee Python (`crawlee==1.11.4`) competitor adapter.

Speaks symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
`ready` -> `run` -> `done` -> `quit`) protocols (spec #4144, ticket #4175;
fairness fixes in #4730: `MemoryStorageClient`, `HttpCrawler` + `lxml.html`,
and canonical `CHROME_BIN` version parity for browser-backed mode).
"""

from __future__ import annotations

import asyncio
import json
import os
import re
import subprocess
import sys
import time
from collections.abc import Mapping
from dataclasses import dataclass
from datetime import timedelta
from pathlib import Path
from typing import TYPE_CHECKING, Any
from urllib.parse import urljoin, urlparse

from crawlee import ConcurrencySettings, service_locator
from crawlee.configuration import Configuration
from crawlee.crawlers import HttpCrawler
from crawlee.events import LocalEventManager
from crawlee.storage_clients import MemoryStorageClient
from lxml import etree
from lxml import html as lxml_html

if TYPE_CHECKING:
    from crawlee.crawlers import HttpCrawlingContext, PlaywrightCrawlingContext


_CHROME_VERSION_RE = re.compile(r"\b(\d+\.\d+\.\d+\.\d+)\b")


@dataclass(frozen=True)
class ChromeBinaryInfo:
    """Verified canonical Chromium executable and probed `--version` metadata."""

    executable_path: str
    version_string: str
    numeric_version: str | None


_CHROME_VERSION_CACHE: dict[str, ChromeBinaryInfo] = {}


def _extract_chrome_numeric_version(version_text: str) -> str | None:
    match = _CHROME_VERSION_RE.search(version_text or "")
    return match.group(1) if match else None


def _probe_chrome_version(executable_path: str) -> ChromeBinaryInfo:
    cached = _CHROME_VERSION_CACHE.get(executable_path)
    if cached is not None:
        return cached
    try:
        proc = subprocess.run(
            [executable_path, "--version"],
            check=True,
            capture_output=True,
            text=True,
            timeout=10,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        msg = f"failed to probe Chrome version via `{executable_path} --version`: {exc}"
        raise RuntimeError(msg) from exc

    version_string = proc.stdout.strip()
    if not version_string:
        msg = f"`{executable_path} --version` returned an empty version string"
        raise RuntimeError(msg)

    info = ChromeBinaryInfo(
        executable_path=executable_path,
        version_string=version_string,
        numeric_version=_extract_chrome_numeric_version(version_string),
    )
    _CHROME_VERSION_CACHE[executable_path] = info
    return info


def _assert_chrome_version_matches(actual: ChromeBinaryInfo, expected_raw: str) -> None:
    expected = expected_raw.strip()
    if not expected:
        return
    expected_numeric = _extract_chrome_numeric_version(expected)
    matches_full = actual.version_string == expected
    matches_numeric = (
        expected_numeric is not None
        and actual.numeric_version is not None
        and expected == expected_numeric
        and actual.numeric_version == expected_numeric
    )
    if not matches_full and not matches_numeric:
        msg = (
            f"CHROME_BIN version mismatch for `{actual.executable_path}`: "
            f"expected `{expected}`, got `{actual.version_string}`"
        )
        raise RuntimeError(msg)


def resolve_canonical_chrome(
    spec: dict[str, Any] | None,
    *,
    env: Mapping[str, str] | None = None,
) -> ChromeBinaryInfo:
    """Resolve and verify the canonical Chromium executable and its `--version`."""
    source_env = os.environ if env is None else env
    env_bin = source_env.get("CHROME_BIN", "").strip()
    if env_bin:
        if not Path(env_bin).is_file():
            msg = f"injected CHROME_BIN does not exist: {env_bin}"
            raise RuntimeError(msg)
        executable_path = env_bin
    else:
        msg = (
            "no canonical Chromium binary available for crawlee-py browser mode "
            "(set CHROME_BIN)"
        )
        raise RuntimeError(msg)

    info = _probe_chrome_version(executable_path)
    extra = spec.get("extra") if isinstance(spec, dict) else None
    spec_expected = (
        str(extra.get("expected_chrome_version", ""))
        if isinstance(extra, dict) and extra.get("expected_chrome_version")
        else ""
    )
    expected_version = (
        spec_expected
        or source_env.get("GOODFETCH_EXPECTED_CHROME_VERSION", "")
        or source_env.get("EXPECTED_CHROME_VERSION", "")
    )
    _assert_chrome_version_matches(info, expected_version)
    return info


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


def _extract_links_lxml(body: bytes) -> list[str]:
    """Extract `<a href=...>` values using native `lxml.html`."""
    if not body or not body.strip():
        return []
    try:
        doc = lxml_html.fromstring(body)
    except (etree.ParserError, etree.XMLSyntaxError, ValueError):
        return []
    return [str(href) for href in doc.xpath("//a[@href]/@href")]


def _collapse_ws(text: str) -> str:
    return " ".join(text.split())


_ARTICLE_ITEM_XPATH = (
    "//article[contains(concat(' ', normalize-space(@class), ' '), ' item ')]"
)
_PAGES_LIST_XPATH = (
    "//ul[contains(concat(' ', normalize-space(@class), ' '), ' pages ')]"
)

_NAME_HEADING_XPATH = (
    f"{_ARTICLE_ITEM_XPATH}"
    "/h1[contains(concat(' ', normalize-space(@class), ' '), ' name ')]"
)

_HANDLED_FIELD_XPATHS: tuple[tuple[str, str, str | None], ...] = (
    ("title", "//title", None),
    ("name", _NAME_HEADING_XPATH, None),
    ("id", _ARTICLE_ITEM_XPATH, "data-id"),
    ("home", "//nav/a", "href"),
    ("home_label", "//nav/a", None),
    ("header", "//header/p", None),
    ("nav", "//nav/p", None),
    ("footer", "//footer/p", None),
    ("first_child", f"{_PAGES_LIST_XPATH}/li[1]/a", "href"),
    ("first_child_name", f"{_PAGES_LIST_XPATH}/li[1]/a", None),
    ("second_child", f"{_PAGES_LIST_XPATH}/li[2]/a", "href"),
    ("second_child_name", f"{_PAGES_LIST_XPATH}/li[2]/a", None),
    ("paragraph_1", f"{_ARTICLE_ITEM_XPATH}/p[1]", None),
    ("paragraph_2", f"{_ARTICLE_ITEM_XPATH}/p[2]", None),
    ("paragraph_3", f"{_ARTICLE_ITEM_XPATH}/p[3]", None),
    ("paragraph_4", f"{_ARTICLE_ITEM_XPATH}/p[4]", None),
    ("paragraph_5", f"{_ARTICLE_ITEM_XPATH}/p[5]", None),
    ("paragraph_6", f"{_ARTICLE_ITEM_XPATH}/p[6]", None),
    ("paragraph_7", f"{_ARTICLE_ITEM_XPATH}/p[7]", None),
    ("paragraph_8", f"{_ARTICLE_ITEM_XPATH}/p[8]", None),
)


def extract_handled_fields_lxml(body: bytes) -> dict[str, str | None]:
    """Extract all 20 handled fields from an `article.localhost` page via `lxml`."""
    if not body or not body.strip():
        return {name: None for name, _, _ in _HANDLED_FIELD_XPATHS}
    try:
        doc = lxml_html.fromstring(body)
    except (etree.ParserError, etree.XMLSyntaxError, ValueError):
        return {name: None for name, _, _ in _HANDLED_FIELD_XPATHS}
    fields: dict[str, str | None] = {}
    for name, expr, attr in _HANDLED_FIELD_XPATHS:
        matches = doc.xpath(expr)
        if not matches:
            fields[name] = None
            continue
        el = matches[0]
        if attr is not None:
            raw = el.get(attr)
            fields[name] = _collapse_ws(str(raw)) if raw is not None else None
        else:
            fields[name] = _collapse_ws(el.text_content())
    return fields


async def _run_browser_trial(spec: dict[str, Any], started: float) -> dict[str, Any]:
    """Run a browser-backed Crawlee trial with canonical `CHROME_BIN` parity."""
    chrome_info = resolve_canonical_chrome(spec)
    try:
        from crawlee.crawlers import PlaywrightCrawler
    except ImportError as exc:
        msg = (
            "crawlee-py browser mode requires `crawlee[playwright]` "
            f"(validated CHROME_BIN={chrome_info.executable_path})"
        )
        raise RuntimeError(msg) from exc

    seed_url = str(spec["seed_url"])
    target = max(1, int(spec.get("expected_pages", 1)))
    concurrency = max(1, int(spec.get("concurrency", 4)))
    raw_extra = spec.get("extra")
    extra = raw_extra if isinstance(raw_extra, Mapping) else {}
    raw_account = extra.get("account")
    account = raw_account if isinstance(raw_account, str) else "public"
    pg_addr = str(spec.get("proving_ground_addr", ""))
    launch_args: list[str] = []
    if extra.get("require_sandbox") is False:
        launch_args.append("--no-sandbox")
    if ":" in pg_addr:
        host_ip = pg_addr.rsplit(":", 1)[0]
        launch_args.append(
            f"--host-resolver-rules=MAP *.test {host_ip},MAP *.localhost {host_ip}",
        )
    sandbox = {"state": "disabled" if "--no-sandbox" in launch_args else "full"}

    items: list[dict[str, Any]] = []
    seen: set[str] = set()
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None
    service_locator.storage_instance_manager.clear_cache()
    config = Configuration(purge_on_start=True)
    storage_client = MemoryStorageClient()
    event_manager = LocalEventManager()

    crawler = PlaywrightCrawler(
        configuration=config,
        storage_client=storage_client,
        event_manager=event_manager,
        configure_logging=False,
        max_requests_per_crawl=max(target * 2, target + 8),
        max_request_retries=0,
        request_handler_timeout=timedelta(seconds=30),
        concurrency_settings=ConcurrencySettings(
            min_concurrency=concurrency,
            max_concurrency=concurrency,
            desired_concurrency=concurrency,
        ),
        browser_type="chromium",
        headless=True,
        browser_launch_options={
            "executable_path": chrome_info.executable_path,
            "args": launch_args,
        },
        browser_new_context_options={"ignore_https_errors": True},
    )

    @crawler.router.default_handler
    async def handle_rendered(context: PlaywrightCrawlingContext) -> None:
        nonlocal first_result_ms, last_consumed_ms
        url = context.request.loaded_url or context.request.url
        if len(items) >= target:
            return
        status = int(context.response.status) if context.response else 0
        html_text = await context.page.content()
        if status == 200 or status >= 400:
            seen.add(context.request.url)
            seen.add(url)
            page_evidence = await context.page.evaluate(
                "() => ({"
                " scriptMarker: document.querySelector('ul.pages')"
                "?.dataset?.renderedMarker ?? null,"
                " width: window.innerWidth,"
                " height: window.innerHeight"
                "})",
            )
            now_ms = (time.perf_counter() - started) * 1000.0
            if first_result_ms is None:
                first_result_ms = now_ms
            last_consumed_ms = now_ms
            rendered_page: dict[str, Any] = {
                "account": account,
                "sandbox": sandbox,
            }
            obs_w = page_evidence.get("width")
            obs_h = page_evidence.get("height")
            if (
                isinstance(obs_w, int)
                and obs_w > 0
                and isinstance(obs_h, int)
                and obs_h > 0
            ):
                rendered_page["viewport"] = {"width": obs_w, "height": obs_h}
            items.append(
                {
                    "url": url,
                    "status": status,
                    "script_marker": page_evidence.get("scriptMarker"),
                    "rendered_page": rendered_page,
                    "bytes": len(html_text.encode("utf-8")),
                },
            )
        if len(items) >= target:
            return
        hrefs = await context.page.eval_on_selector_all(
            "a[href]",
            "els => els.map(e => e.href)",
        )
        next_urls: list[str] = []
        for href in hrefs:
            resolved = str(href).split("#", 1)[0]
            parsed = urlparse(resolved)
            if parsed.scheme in {"http", "https"} and resolved not in seen:
                next_urls.append(resolved)
        if next_urls:
            await context.add_requests(next_urls)

    await crawler.run([seed_url])
    close_completed_ms = (time.perf_counter() - started) * 1000.0
    fetched = len(items)
    steady_rate_per_sec = _steady_rate(fetched, first_result_ms, last_consumed_ms)
    ok = fetched >= target
    return {
        "ok": ok,
        "error": None if ok else f"Crawlee-py fetched {fetched}/{target} pages",
        "pages_fetched": fetched,
        "items": items,
        "browser_launched": True,
        "elapsed_ms": close_completed_ms,
        "delivery_timing": {
            "first_result_ms": first_result_ms,
            "last_consumed_ms": last_consumed_ms,
            "close_completed_ms": close_completed_ms,
            "steady_rate_per_sec": steady_rate_per_sec,
        },
    }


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
    """Run one Crawlee Python trial using in-memory storage and fair parser parity."""
    started = time.perf_counter()
    if bool(spec.get("render_js", False)):
        return await _run_browser_trial(spec, started)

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
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None

    service_locator.storage_instance_manager.clear_cache()
    config = Configuration(purge_on_start=True)
    storage_client = MemoryStorageClient()
    event_manager = LocalEventManager()
    crawler = HttpCrawler(
        configuration=config,
        storage_client=storage_client,
        event_manager=event_manager,
        configure_logging=False,
        max_requests_per_crawl=max(target * 2, target + 8),
        max_request_retries=0,
        request_handler_timeout=timedelta(seconds=30),
        concurrency_settings=ConcurrencySettings(
            min_concurrency=concurrency,
            max_concurrency=concurrency,
            desired_concurrency=concurrency,
        ),
    )

    @crawler.router.default_handler
    async def handle_page(context: HttpCrawlingContext) -> None:
        nonlocal first_result_ms, last_consumed_ms
        url = context.request.loaded_url or context.request.url
        if len(items) >= target:
            return
        status = int(context.http_response.status_code)
        body = await context.http_response.read()
        if status == 200 or status >= 400:
            seen.add(context.request.url)
            seen.add(url)
            now_ms = (time.perf_counter() - started) * 1000.0
            if first_result_ms is None:
                first_result_ms = now_ms
            last_consumed_ms = now_ms
            if scenario == "handled" and status == 200:
                fields = extract_handled_fields_lxml(body)
                items.append(
                    {
                        "url": url,
                        "status": status,
                        "title": fields.get("title"),
                        "format": "fields",
                        "fields": fields,
                        "bytes": len(body),
                    },
                )
            else:
                items.append({"url": url, "status": status, "bytes": len(body)})

        if len(items) >= target:
            return

        next_urls: list[str] = []
        for href in _extract_links_lxml(body):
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

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    fetched = len(items)
    steady_rate_per_sec = _steady_rate(fetched, first_result_ms, last_consumed_ms)
    ok = fetched >= target
    return {
        "ok": ok,
        "error": None if ok else f"Crawlee-py fetched {fetched}/{target} pages",
        "pages_fetched": fetched,
        "items": items,
        "browser_launched": False,
        "elapsed_ms": close_completed_ms,
        "delivery_timing": {
            "first_result_ms": first_result_ms,
            "last_consumed_ms": last_consumed_ms,
            "close_completed_ms": close_completed_ms,
            "steady_rate_per_sec": steady_rate_per_sec,
        },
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
            try:
                result = await run_trial(msg["spec"])
                _emit({"type": "done", "id": msg["id"], "result": result})
            except Exception as exc:
                _emit({"type": "error", "id": msg["id"], "message": str(exc)})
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
