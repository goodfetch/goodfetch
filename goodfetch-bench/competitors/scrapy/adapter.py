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
import sys
import time
from collections.abc import Mapping
from pathlib import Path
from typing import TYPE_CHECKING, Any, TypeVar
from urllib.parse import urlparse

import scrapy
from scrapy.exceptions import IgnoreRequest
from scrapy.http.request import NO_CALLBACK
from scrapy.signals import request_reached_downloader

if TYPE_CHECKING:
    from collections.abc import AsyncIterator, Callable, Coroutine, Iterator
    from typing import Self

    from playwright.async_api import BrowserContext, Page
    from scrapy.crawler import Crawler
    from twisted.python.failure import Failure

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scaffolds" / "python"))

import runtime as rt
from http_frontier import http_client_evidence
from http_route import HttpRoute
from robots import OriginRobots

ChromeBinaryInfo = rt.ChromeBinaryInfo
_T = TypeVar("_T")
_REACTOR_LOOP: asyncio.AbstractEventLoop | None = None
_TRANSPORT_RETRY_STAT = "http_client/transport_retry_limit"


def resolve_canonical_chrome(
    spec: dict[str, Any] | None,
    *,
    env: Mapping[str, str] | None = None,
    fallback_executable_path: str | None = None,
) -> ChromeBinaryInfo:
    """Resolve and verify the canonical Chromium executable and its `--version`."""
    return rt.resolve_canonical_chrome(
        spec,
        env=env,
        fallback_executable_path=fallback_executable_path,
        missing_bin_message=(
            "no canonical Chromium binary available for Scrapy browser mode "
            f"(set CHROME_BIN or install Playwright Chromium; "
            f"fallback={fallback_executable_path or '<unset>'})"
        ),
    )


async def _resolve_playwright_chromium_path() -> str | None:
    from playwright.async_api import async_playwright

    async with async_playwright() as pw:
        return pw.chromium.executable_path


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


class _Forbidden(IgnoreRequest):
    """The origin excluded this page."""


class _TrialRobots:
    """Use Scrapy's downloader and share one policy across concurrent requests."""

    def __init__(self, crawler: Crawler) -> None:
        self.crawler = crawler
        self.robots = OriginRobots(self.fetch_rules)

    @classmethod
    def from_crawler(cls, crawler: Crawler) -> Self:
        return cls(crawler)

    async def fetch_rules(self, url: str) -> tuple[int, str]:
        request = scrapy.Request(
            url,
            callback=NO_CALLBACK,
            meta={"dont_obey_robotstxt": True},
        )
        response = await self.crawler.engine.download_async(request)
        return response.status, response.body.decode("utf-8", errors="replace")

    async def process_request(self, request: scrapy.Request) -> None:
        if request.meta.get("dont_obey_robotstxt"):
            return
        if not await self.robots.allows(request.url):
            raise _Forbidden


def build_scrapy_settings(
    spec: dict[str, Any],
    *,
    chrome_info: ChromeBinaryInfo | None,
) -> dict[str, Any]:
    """Build Scrapy settings for one HTTP or Playwright-rendered trial."""
    concurrency = max(1, int(spec.get("concurrency", 4)))
    respect_robots = bool(spec.get("respect_robots", False))
    render_js = bool(spec.get("render_js", False))
    timeout_ms = max(1, int(spec.get("timeout_ms", 30000)))
    matched = spec.get("guarantee_axis", "matched") == "matched"
    extra = spec.get("extra")
    if not isinstance(extra, Mapping):
        extra = {}

    settings: dict[str, Any] = {
        "LOG_ENABLED": False,
        "TELNETCONSOLE_ENABLED": False,
        # Every trial uses the direct route to the local Proving ground.
        "HTTPPROXY_ENABLED": False,
        "ROBOTSTXT_OBEY": respect_robots,
        "CONCURRENT_REQUESTS": concurrency,
        "CONCURRENT_REQUESTS_PER_DOMAIN": concurrency,
        "RETRY_ENABLED": False,
        "DOWNLOAD_TIMEOUT": timeout_ms / 1000,
        "HTTPERROR_ALLOWED_CODES": [s for s in range(400, 500) if s != 429],
        "COOKIES_ENABLED": False,
        "TWISTED_REACTOR": "twisted.internet.asyncioreactor.AsyncioSelectorReactor",
    }
    if respect_robots:
        # Scrapy's native middleware treats a failed rules download as
        # permission and waits on a single Deferred for concurrent readers.
        settings["DOWNLOADER_MIDDLEWARES"] = {
            "scrapy.downloadermiddlewares.robotstxt.RobotsTxtMiddleware": None,
            _TrialRobots: 100,
        }
    if render_js:
        from scrapy_playwright.handler import ScrapyPlaywrightDownloadHandler

        class TrialPlaywrightHandler(ScrapyPlaywrightDownloadHandler):
            def __init__(self, crawler: Crawler) -> None:
                super().__init__(crawler)
                self.config.target_closed_max_retries = 0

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
            "chromium_sandbox": extra.get("require_sandbox") is not False,
            "args": launch_args,
        }
        if matched:
            launch_options["timeout"] = timeout_ms
        viewport = rt.requested_viewport(spec)
        # Each scheme instantiates its own handler and startup context.
        scheme = urlparse(str(spec.get("seed_url", ""))).scheme or "http"
        settings["DOWNLOAD_HANDLERS"] = {scheme: TrialPlaywrightHandler}
        settings["PLAYWRIGHT_MAX_CONTEXTS"] = 1
        settings["PLAYWRIGHT_MAX_PAGES_PER_CONTEXT"] = concurrency
        settings["PLAYWRIGHT_DEFAULT_NAVIGATION_TIMEOUT"] = timeout_ms
        settings["PLAYWRIGHT_DOWNLOAD_TIMEOUT"] = timeout_ms
        settings["PLAYWRIGHT_RESTART_DISCONNECTED_BROWSER"] = False
        settings["PLAYWRIGHT_BROWSER_TYPE"] = "chromium"
        settings["PLAYWRIGHT_LAUNCH_OPTIONS"] = launch_options
        settings["PLAYWRIGHT_CONTEXTS"] = {
            "default": {"ignore_https_errors": True, "viewport": viewport},
        }
    else:
        from scrapy.core.downloader.handlers.http11 import HTTP11DownloadHandler

        class TrialHTTPHandler(HTTP11DownloadHandler):
            def __init__(self, crawler: Crawler) -> None:
                super().__init__(crawler)
                # Scrapy's RETRY_ENABLED does not affect Twisted's automatic
                # replay of an idempotent request on a reused connection.
                if matched:
                    self._pool.retryAutomatically = False
                # Each redirect starts a new request with its own replay.
                # The pool exposes no retry limit for the whole page dispatch.
                crawler.stats.set_value(
                    _TRANSPORT_RETRY_STAT, None if self._pool.retryAutomatically else 0
                )

        settings["DOWNLOAD_HANDLERS"] = {"http": TrialHTTPHandler}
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


def _http_client_evidence(crawler: Crawler, page_attempts: int) -> dict[str, Any]:
    """Read the settings Scrapy applied and the HTTP pool Twisted actually used."""
    settings = crawler.settings
    return http_client_evidence(
        page_attempts=page_attempts,
        worker_limit=settings.getint("CONCURRENT_REQUESTS"),
        request_timeout_ms=round(settings.getfloat("DOWNLOAD_TIMEOUT") * 1000),
        retry_limit=settings.getint("RETRY_TIMES")
        if settings.getbool("RETRY_ENABLED")
        else 0,
        transport_retry_limit=crawler.stats.get_value(_TRANSPORT_RETRY_STAT),
        respect_robots=settings.getbool("ROBOTSTXT_OBEY"),
        cache_enabled=settings.getbool("HTTPCACHE_ENABLED"),
    )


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
            fields[name] = rt.collapse_ws(raw) if raw is not None else None
        else:
            fields[name] = rt.collapse_ws("".join(first.css("::text").getall()))
    return fields


async def run_scrapy_trial(spec: dict[str, Any]) -> dict[str, Any]:
    """Execute one Scrapy crawl on the persistent `AsyncioSelectorReactor`."""
    from scrapy.crawler import CrawlerRunner

    started = time.perf_counter()
    seed_url = str(spec["seed_url"])
    scenario = str(spec.get("scenario", "raw"))
    target = max(1, int(spec.get("expected_pages", 1)))
    render_js = bool(spec.get("render_js", False))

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
    observed_context: BrowserContext | None = None
    observation: rt.BrowserObservation | None = None
    failure: str | None = None
    handler_calls = 0

    async def observe_page(page: Page, _request: scrapy.Request) -> None:
        nonlocal observed_context, observation, failure
        if observed_context is not None:
            if page.context is not observed_context:
                failure = "Scrapy restarted the browser context within one trial"
            return
        observed_context = page.context
        if chrome_info is None or page.context.browser is None:
            failure = "Scrapy could not identify the launched browser"
            return
        observation = rt.observe_browser(chrome_info.executable_path)
        try:
            rt.assert_launched_chrome_parity(
                page.context.browser.version, chrome_info, "Scrapy"
            )
        except RuntimeError as error:
            failure = str(error)

    def request_failed(error: Failure) -> None:
        nonlocal failure
        if not isinstance(error.value, _Forbidden):
            failure = failure or error.getErrorMessage()

    parsed = urlparse(seed_url)
    allowed_domain = parsed.hostname or "127.0.0.1"
    seed_port = parsed.port
    items: list[dict[str, Any]] = []
    seen: set[str] = set()
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None

    def _same_scope(url: str) -> bool:
        p = urlparse(url)
        if p.scheme != parsed.scheme:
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
        meta = (
            {
                "playwright": True,
                "playwright_context": "default",
                "playwright_page_init_callback": observe_page,
            }
            if render_js
            else {}
        )
        return scrapy.Request(url, callback=cb, errback=request_failed, meta=meta)

    class BenchSpider(scrapy.Spider):
        name = "goodfetch_bench_scrapy"

        async def start(self) -> AsyncIterator[scrapy.Request]:
            yield _make_request(seed_url, self.parse)

        def parse(
            self,
            response: scrapy.http.Response,
        ) -> Iterator[scrapy.Request]:
            nonlocal first_result_ms, last_consumed_ms, handler_calls
            if scenario == "handled":
                handler_calls += 1
            if len(items) >= target or response.url in seen:
                return
            url = response.url
            if response.status == 200 or (
                400 <= response.status < 500 and response.status != 429
            ):
                seen.add(url)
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
                        "account": "public",
                        "public_context_marker": response.css(
                            "ul.pages::attr(data-rendered-context)",
                        ).get(),
                        "sandbox": observation.sandbox
                        if observation
                        else {"state": "unknown"},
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
                now_ms = (time.perf_counter() - started) * 1000.0
                if first_result_ms is None:
                    first_result_ms = now_ms
                last_consumed_ms = now_ms
            if len(items) >= target or response.status != 200:
                return
            for href in response.css("a::attr(href)").getall():
                resolved = response.urljoin(href).split("#", 1)[0]
                if resolved not in seen and _same_scope(resolved):
                    yield _make_request(resolved, self.parse)

    runner = CrawlerRunner(settings=settings)
    crawler = runner.create_crawler(BenchSpider)
    page_attempts = 0
    loop = asyncio.get_running_loop()
    if render_js:
        await runner.crawl(crawler).asFuture(loop)
    else:
        from twisted.internet import reactor
        from twisted.internet.defer import Deferred, succeed
        from twisted.internet.interfaces import IResolverSimple
        from zope.interface import implementer

        route = HttpRoute(str(spec["proving_ground_addr"]))
        route.connect(seed_url)

        def count_page(request: scrapy.Request) -> None:
            nonlocal page_attempts
            # The downloader sees only requests admitted by the robots
            # middleware. Its own policy fetch uses NO_CALLBACK.
            if request.callback is NO_CALLBACK or request.meta.get("redirect_times"):
                return
            page_attempts += 1

        crawler.signals.connect(count_page, signal=request_reached_downloader)

        @implementer(IResolverSimple)
        class TrialResolver:
            def getHostByName(
                self, name: str, timeout: tuple[int, ...] = ()
            ) -> Deferred[str]:
                del name, timeout
                return succeed(route.host)

        # Twisted owns the socket pools, keyed by logical authority. Scope
        # resolution to this one job on the persistent, sequential reactor.
        previous = reactor.installResolver(TrialResolver())
        try:
            await runner.crawl(crawler).asFuture(loop)
        finally:
            reactor.installResolver(previous)

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    fetched = len(items)
    if render_js and observation is None:
        failure = failure or "Scrapy did not observe a browser context"
    ok = fetched == target and failure is None
    result: dict[str, Any] = {
        "ok": ok,
        "error": None if ok else failure or f"Scrapy fetched {fetched}/{target} pages",
        "pages_fetched": fetched,
        "items": items,
        "browser_launched": observation is not None,
        "elapsed_ms": close_completed_ms,
        "delivery_timing": rt.build_delivery_timing(
            fetched,
            first_result_ms,
            last_consumed_ms,
            close_completed_ms,
        ),
    }
    if scenario == "handled":
        result["handler_calls"] = handler_calls
    if not render_js:
        result["http_client"] = _http_client_evidence(crawler, page_attempts)
    if observation is not None:
        # The warm worker retains its reactor. Scrapy creates a new crawler
        # and Playwright driver (observed above) for every rendered job.
        result["rendered_lifetime"] = rt.build_rendered_lifetime(
            spec=spec,
            engine_instance_id=rt.next_instance_id("scrapy-engine"),
            browser_instance_id=rt.next_instance_id("scrapy-browser"),
            browser_processes=observation.browser_processes,
            engine_process=observation.engine_process,
            session_reuse="shared_within_job",
            sandbox=observation.sandbox,
            chrome_version=(
                chrome_info.version_string if chrome_info is not None else None
            ),
        )
    return result


async def _run_warm_loop() -> int:
    return await rt.run_async_warm_loop(
        run_scrapy_trial,
        read_stdin_in_executor=True,
        ignore_invalid_json=True,
    )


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
    warm, spec_path, out_path = rt.parse_adapter_cli_args()
    if warm:
        return int(_run_on_reactor(_run_warm_loop()))

    if spec_path is None or out_path is None:
        sys.stderr.write(
            "usage: adapter.py --spec <in.json> --out <out.json> | --warm\n",
        )
        return 2
    spec = json.loads(spec_path.read_text(encoding="utf-8"))
    result = _run_on_reactor(run_scrapy_trial(spec))
    out_path.write_text(json.dumps(result, indent=2), encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
