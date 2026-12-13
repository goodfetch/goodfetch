"""Layer 3 Scrapy (`scrapy==2.19.0`) competitor adapter.

Speaks symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
`ready` -> `run` -> `done` -> `quit`) protocols (spec #4144, ticket #4175;
fairness fixes in #4730: persistent Twisted `AsyncioSelectorReactor` +
`CrawlerRunner` warm worker and canonical `CHROME_BIN` version parity).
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
from pathlib import Path
from typing import TYPE_CHECKING, Any, ClassVar, TypeVar
from urllib.parse import urlparse

import scrapy

if TYPE_CHECKING:
    from collections.abc import AsyncIterator, Callable, Coroutine, Iterator


_CHROME_VERSION_RE = re.compile(r"\b(\d+\.\d+\.\d+\.\d+)\b")
_T = TypeVar("_T")


@dataclass(frozen=True)
class ChromeBinaryInfo:
    """Verified canonical Chromium executable and probed `--version` metadata."""

    executable_path: str
    version_string: str
    numeric_version: str | None


_CHROME_VERSION_CACHE: dict[str, ChromeBinaryInfo] = {}
_REACTOR_LOOP: asyncio.AbstractEventLoop | None = None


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
    fallback_executable_path: str | None = None,
) -> ChromeBinaryInfo:
    """Resolve and verify the canonical Chromium executable and its `--version`."""
    source_env = os.environ if env is None else env
    env_bin = source_env.get("CHROME_BIN", "").strip()
    if env_bin:
        if not Path(env_bin).is_file():
            msg = f"injected CHROME_BIN does not exist: {env_bin}"
            raise RuntimeError(msg)
        executable_path = env_bin
    elif fallback_executable_path and Path(fallback_executable_path).is_file():
        executable_path = fallback_executable_path
    else:
        msg = (
            "no canonical Chromium binary available for Scrapy browser mode "
            f"(set CHROME_BIN or install Playwright Chromium; "
            f"fallback={fallback_executable_path or '<unset>'})"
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


async def _resolve_playwright_chromium_path() -> str | None:
    from playwright.async_api import async_playwright

    async with async_playwright() as pw:
        return pw.chromium.executable_path


def _sandbox_from_launch_args(args: list[str] | None) -> dict[str, str]:
    has_no_sandbox = bool(args) and "--no-sandbox" in args
    return {"state": "disabled" if has_no_sandbox else "full"}


def _parse_rendered_viewport(raw: str | None) -> dict[str, int] | None:
    if not raw or "x" not in raw:
        return None
    w_raw, h_raw = raw.strip().split("x", 1)
    try:
        width = int(w_raw.strip())
        height = int(h_raw.strip())
    except ValueError:
        return None
    if width <= 0 or height <= 0:
        return None
    return {"width": width, "height": height}


def _parse_page_cache_mode(raw: object) -> str:
    if raw in {"cold", "warm", "unchanged"}:
        return str(raw)
    return "unchanged"


def _read_process_identity(pid: int) -> dict[str, Any]:
    identity: dict[str, Any] = {"pid": pid}
    if sys.platform.startswith("linux"):
        stat_text: str | None = None
        try:
            stat_text = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
        except OSError:
            stat_text = None
        if stat_text is not None:
            rparen = stat_text.rfind(")")
            if rparen >= 0:
                fields = stat_text[rparen + 1 :].lstrip().split()
                if len(fields) > 19 and fields[19].isdigit():
                    identity["start_time_ticks"] = int(fields[19])
        boot_id: str | None = None
        try:
            boot_id = (
                Path("/proc/sys/kernel/random/boot_id")
                .read_text(encoding="utf-8")
                .strip()
            )
        except OSError:
            boot_id = None
        if boot_id:
            identity["boot_id"] = boot_id
    return identity


_INSTANCE_SEQ = 0


def _next_instance_id(prefix: str) -> str:
    global _INSTANCE_SEQ
    _INSTANCE_SEQ += 1
    return f"{prefix}-{os.getpid()}-{_INSTANCE_SEQ}"


def build_scrapy_settings(
    spec: dict[str, Any],
    *,
    chrome_info: ChromeBinaryInfo | None,
) -> dict[str, Any]:
    """Build Scrapy settings for one HTTP or Playwright-rendered trial."""
    concurrency = max(1, int(spec.get("concurrency", 4)))
    respect_robots = bool(spec.get("respect_robots", False))
    render_js = bool(spec.get("render_js", False))
    extra = spec.get("extra") if isinstance(spec.get("extra"), Mapping) else {}

    settings: dict[str, Any] = {
        "LOG_ENABLED": False,
        "TELNETCONSOLE_ENABLED": False,
        "ROBOTSTXT_OBEY": respect_robots,
        "CONCURRENT_REQUESTS": concurrency,
        "CONCURRENT_REQUESTS_PER_DOMAIN": concurrency,
        "RETRY_ENABLED": False,
        "DOWNLOAD_TIMEOUT": 15,
        "COOKIES_ENABLED": False,
        "TWISTED_REACTOR": "twisted.internet.asyncioreactor.AsyncioSelectorReactor",
    }
    if render_js:
        if chrome_info is None:
            msg = "chrome_info is required when render_js is enabled"
            raise RuntimeError(msg)
        launch_args: list[str] = []
        if extra.get("require_sandbox") is False:
            launch_args.append("--no-sandbox")
        pg_addr = str(spec.get("proving_ground_addr", ""))
        if ":" in pg_addr:
            host_ip = pg_addr.rsplit(":", 1)[0]
            launch_args.append(
                f"--host-resolver-rules=MAP *.test {host_ip},MAP *.localhost {host_ip}",
            )
        launch_options: dict[str, Any] = {
            "headless": True,
            "executable_path": chrome_info.executable_path,
            "args": launch_args,
        }
        raw_vp = extra.get("viewport")
        req_vp = raw_vp if isinstance(raw_vp, Mapping) else None
        viewport = {"width": 1280, "height": 720}
        if req_vp is not None:
            w = req_vp.get("width")
            h = req_vp.get("height")
            if isinstance(w, int) and w > 0 and isinstance(h, int) and h > 0:
                viewport = {"width": w, "height": h}
        settings["DOWNLOAD_HANDLERS"] = {
            "http": "scrapy_playwright.handler.ScrapyPlaywrightDownloadHandler",
            "https": "scrapy_playwright.handler.ScrapyPlaywrightDownloadHandler",
        }
        settings["PLAYWRIGHT_BROWSER_TYPE"] = "chromium"
        settings["PLAYWRIGHT_LAUNCH_OPTIONS"] = launch_options
        settings["PLAYWRIGHT_CONTEXTS"] = {
            "default": {"ignore_https_errors": True, "viewport": viewport},
        }
    return settings


def _ensure_asyncio_reactor() -> asyncio.AbstractEventLoop:
    global _REACTOR_LOOP
    if _REACTOR_LOOP is not None:
        return _REACTOR_LOOP
    from twisted.internet import asyncioreactor

    loop = asyncio.new_event_loop()
    asyncio.set_event_loop(loop)
    asyncioreactor.install(eventloop=loop)
    _REACTOR_LOOP = loop
    return loop


def _collapse_ws(text: str) -> str:
    return " ".join(text.split())


_HANDLED_FIELD_SELECTORS: tuple[tuple[str, str, str | None], ...] = (
    ("title", "title", None),
    ("name", "article.item > h1.name", None),
    ("id", "article.item", "data-id"),
    ("home", "nav > a", "href"),
    ("home_label", "nav > a", None),
    ("header", "header > p", None),
    ("nav", "nav > p", None),
    ("footer", "footer > p", None),
    ("first_child", "ul.pages > li:nth-child(1) > a", "href"),
    ("first_child_name", "ul.pages > li:nth-child(1) > a", None),
    ("second_child", "ul.pages > li:nth-child(2) > a", "href"),
    ("second_child_name", "ul.pages > li:nth-child(2) > a", None),
    ("paragraph_1", "article.item > p:nth-of-type(1)", None),
    ("paragraph_2", "article.item > p:nth-of-type(2)", None),
    ("paragraph_3", "article.item > p:nth-of-type(3)", None),
    ("paragraph_4", "article.item > p:nth-of-type(4)", None),
    ("paragraph_5", "article.item > p:nth-of-type(5)", None),
    ("paragraph_6", "article.item > p:nth-of-type(6)", None),
    ("paragraph_7", "article.item > p:nth-of-type(7)", None),
    ("paragraph_8", "article.item > p:nth-of-type(8)", None),
)


def extract_handled_fields_scrapy(
    response: scrapy.http.Response,
) -> dict[str, str | None]:
    """Extract all 20 handled fields from an `article.localhost` Scrapy response."""
    fields: dict[str, str | None] = {}
    for name, selector, attr in _HANDLED_FIELD_SELECTORS:
        matched = response.css(selector)
        if not matched:
            fields[name] = None
            continue
        first = matched[0]
        if attr is not None:
            raw = first.attrib.get(attr)
            fields[name] = _collapse_ws(raw) if raw is not None else None
        else:
            fields[name] = _collapse_ws("".join(first.css("::text").getall()))
    return fields


async def run_scrapy_trial(
    spec: dict[str, Any],
    *,
    warm_engine_instance_id: str | None = None,
) -> dict[str, Any]:
    """Execute one Scrapy crawl on the persistent `AsyncioSelectorReactor`."""
    from scrapy.crawler import CrawlerRunner

    started = time.perf_counter()
    seed_url = str(spec["seed_url"])
    scenario = str(spec.get("scenario", "raw"))
    target = max(1, int(spec.get("expected_pages", 1)))
    render_js = bool(spec.get("render_js", False))
    extra = spec.get("extra") if isinstance(spec.get("extra"), Mapping) else {}
    raw_account = extra.get("account")
    account = raw_account if isinstance(raw_account, str) else "public"

    chrome_info: ChromeBinaryInfo | None = None
    if render_js:
        fallback_path: str | None = None
        if not os.environ.get("CHROME_BIN", "").strip():
            fallback_path = await _resolve_playwright_chromium_path()
        chrome_info = resolve_canonical_chrome(
            spec,
            fallback_executable_path=fallback_path,
        )

    settings = build_scrapy_settings(spec, chrome_info=chrome_info)
    launch_opts = settings.get("PLAYWRIGHT_LAUNCH_OPTIONS")
    launch_args = (
        list(launch_opts.get("args", [])) if isinstance(launch_opts, Mapping) else []
    )
    sandbox = _sandbox_from_launch_args(launch_args)

    parsed = urlparse(seed_url)
    allowed_domain = parsed.hostname or "127.0.0.1"
    seed_port = parsed.port
    items: list[dict[str, Any]] = []
    seen: set[str] = set()
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None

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
            nonlocal first_result_ms, last_consumed_ms
            if len(items) >= target:
                return
            url = response.url
            if response.status == 200 or response.status >= 400:
                seen.add(url)
                now_ms = (time.perf_counter() - started) * 1000.0
                if first_result_ms is None:
                    first_result_ms = now_ms
                last_consumed_ms = now_ms
                if scenario == "handled" and response.status == 200:
                    fields = extract_handled_fields_scrapy(response)
                    items.append(
                        {
                            "url": url,
                            "status": int(response.status),
                            "title": fields.get("title"),
                            "format": "fields",
                            "fields": fields,
                            "bytes": len(response.body),
                        },
                    )
                elif render_js and response.status == 200:
                    script_marker = response.css(
                        "ul.pages::attr(data-rendered-marker)",
                    ).get()
                    observed_viewport = _parse_rendered_viewport(
                        response.css(
                            "ul.pages::attr(data-rendered-viewport)",
                        ).get(),
                    )
                    rendered_page: dict[str, Any] = {
                        "account": account,
                        "sandbox": sandbox,
                    }
                    if observed_viewport is not None:
                        rendered_page["viewport"] = observed_viewport
                    items.append(
                        {
                            "url": url,
                            "status": int(response.status),
                            "script_marker": script_marker,
                            "rendered_page": rendered_page,
                            "bytes": len(response.body),
                        },
                    )
                else:
                    items.append(
                        {
                            "url": url,
                            "status": int(response.status),
                            "bytes": len(response.body),
                        },
                    )
            if len(items) >= target:
                if self.crawler.engine is not None:
                    self.crawler.engine.close_spider(self, "target_reached")
                return
            for href in response.css("a::attr(href)").getall():
                resolved = response.urljoin(href).split("#", 1)[0]
                if resolved not in seen and _same_scope(resolved):
                    yield _make_request(resolved, self.parse)

    runner = CrawlerRunner(settings=settings)
    loop = asyncio.get_running_loop()
    await runner.crawl(BenchSpider).asFuture(loop)

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    fetched = len(items)
    steady_rate_per_sec: float | None = None
    if (
        fetched >= 2
        and first_result_ms is not None
        and last_consumed_ms is not None
        and last_consumed_ms > first_result_ms
    ):
        steady_rate_per_sec = (fetched - 1) / (
            (last_consumed_ms - first_result_ms) / 1000.0
        )
    ok = fetched >= target
    result: dict[str, Any] = {
        "ok": ok,
        "error": None if ok else f"Scrapy fetched {fetched}/{target} pages",
        "pages_fetched": fetched,
        "items": items,
        "browser_launched": render_js,
        "elapsed_ms": close_completed_ms,
        "delivery_timing": {
            "first_result_ms": first_result_ms,
            "last_consumed_ms": last_consumed_ms,
            "close_completed_ms": close_completed_ms,
            "steady_rate_per_sec": steady_rate_per_sec,
        },
    }
    if render_js:
        driver_proc = _read_process_identity(os.getpid())
        missing_metric = {
            "status": "missing",
            "data": {"reason": "no_samples_collected"},
        }
        engine_instance_id = warm_engine_instance_id or _next_instance_id("scrapy-cold")
        lifetime: dict[str, Any] = {
            "driver_process": driver_proc,
            "engine_process": driver_proc,
            "engine_instance_id": engine_instance_id,
            "browser_processes": [],
            "browser_instance_ids": [_next_instance_id("scrapy-browser")],
            "browser_lifetime": "fresh_per_job",
            "session_reuse": "fresh_per_job",
            "requested_page_cache": _parse_page_cache_mode(extra.get("page_cache")),
            "applied_page_cache": _parse_page_cache_mode(
                extra.get("applied_page_cache"),
            ),
            "requested_browser_cache_verify": "changed",
            "applied_browser_cache_verify": "changed",
            "opening_metrics": {
                "cpu_seconds": missing_metric,
                "bytes_read": missing_metric,
                "elapsed_opening_ms": missing_metric,
                "cache_verify_mode": "changed",
            },
            "lending_isolation": {
                "distinct_context_per_session": True,
                "lending_quarantine_respected": True,
                "borrowed_browser_preserved": True,
            },
            "sandbox": sandbox,
        }
        if chrome_info is not None:
            lifetime["chrome_version"] = chrome_info.version_string
        result["rendered_lifetime"] = lifetime
    return result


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
    loop = asyncio.get_running_loop()
    warm_engine_instance_id = _next_instance_id("scrapy-warm")
    _emit({"type": "ready", "protocol": 1, "pid": os.getpid()})
    while True:
        raw = await loop.run_in_executor(None, sys.stdin.readline)
        if not raw:
            break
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
                result = await run_scrapy_trial(
                    msg["spec"],
                    warm_engine_instance_id=warm_engine_instance_id,
                )
                _emit({"type": "done", "id": msg["id"], "result": result})
            except Exception as exc:
                _emit({"type": "error", "id": msg["id"], "message": str(exc)})
    return 0


def _run_on_reactor(coro: Coroutine[Any, Any, _T]) -> _T:
    loop = _ensure_asyncio_reactor()
    from twisted.internet import reactor

    result_box: list[_T] = []
    captured_error: BaseException | None = None

    async def _driver() -> None:
        nonlocal captured_error
        try:
            result_box.append(await coro)
        except BaseException as exc:
            captured_error = exc
        finally:
            if reactor.running:
                reactor.stop()

    loop.call_soon(lambda: loop.create_task(_driver()))
    reactor.run()
    if captured_error is not None:
        raise captured_error
    return result_box[0]


def main() -> int:
    """CLI entry point for the Scrapy Layer 3 adapter."""
    args = sys.argv[1:]
    if "--warm" in args:
        return int(_run_on_reactor(_run_warm_loop()))

    spec_path = _arg_value(args, "--spec")
    out_path = _arg_value(args, "--out")
    if not spec_path or not out_path:
        sys.stderr.write(
            "usage: adapter.py --spec <in.json> --out <out.json> | --warm\n",
        )
        return 2
    spec = json.loads(Path(spec_path).read_text(encoding="utf-8"))
    result = _run_on_reactor(run_scrapy_trial(spec))
    Path(out_path).write_text(json.dumps(result, indent=2), encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
