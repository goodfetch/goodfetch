"""Raw CDP sessions (`page.new_cdp_session()`, ADRs 0085 and 0099; issue 1304).

- Scripted engine (`cdp-session-protocol-and-refusals`, attached and daemon,
  three ways: asyncio, Trio and sync): opens `CDPSession`, sends raw commands
  with and without `params`, delivers CDP events as JSON through `on`, refuses
  `Target.closeTarget` with `cdp_command_refused`, stops delivering events and
  rejects later calls with `closed` after `close()`, and raises
  `capability_unavailable` on Firefox and WebKit.
- Proving ground (`cdp-session-on-a-page`, attached with real Chromium, three
  ways): round-trips raw CDP commands (`Emulation.setCPUThrottlingRate`,
  `Runtime.evaluate`, `Page.getLayoutMetrics`) and a real CDP event
  (`Page.frameNavigated`) as JSON, refuses `Target.closeTarget` with
  `cdp_command_refused`, and ends events on `close()`.
- Public-items check: `AsyncCDPSession`, `CDPSession`, and
  `CDPCommandRefusedError` are exported and zero generated CDP types from
  `crates/goodfetch-cdp/protocol.json` appear in `goodfetch_collie` or
  `goodfetch_foxhound`.
"""

from __future__ import annotations

import functools
import json
from pathlib import Path
from typing import TYPE_CHECKING, Any

import anyio.to_thread
import goodfetch_collie
import goodfetch_foxhound
import pytest
from collie_calls import engine_warnings, exit_code, failure, open_collie
from goodfetch_collie import (
    AsyncCDPSession,
    CapabilityUnavailableError,
    CDPCommandRefusedError,
    CDPSession,
    ClosedError,
    JSONValue,
)
from goodfetch_test_support import (
    ClientCaseRecord,
    ProvingGround,
    TestEnv,
    Way,
    scripted_engine_env,
    start_scripted_daemon,
    three_ways,
)
from goodfetch_test_support import Product as ToolProduct
from goodfetch_test_support import until as shared_until

if TYPE_CHECKING:
    from collections.abc import Mapping

REPO_ROOT = Path(__file__).resolve().parents[5]
WAIT_SECONDS = 30.0
POLL_SECONDS = 0.01
until = functools.partial(shared_until, within=WAIT_SECONDS, every=POLL_SECONDS)

COVERS_PROTOCOL = pytest.mark.covers(
    "story:11-88",
    "operation:page.new_cdp_session",
    "operation:cdp_session.send",
    "operation:cdp_session.on",
    "operation:cdp_session.close",
    "event:cdp_session.event",
    "error:cdp_command_refused",
    "error:capability_unavailable",
)

COVERS_LIVE = pytest.mark.covers(
    "story:11-88",
    "operation:page.new_cdp_session",
    "operation:cdp_session.send",
    "operation:cdp_session.on",
    "operation:cdp_session.close",
    "event:cdp_session.event",
    "error:cdp_command_refused",
)


def _generated_cdp_identifiers() -> set[str]:
    """Qualified CDP type, command and event identifiers from `protocol.json`."""
    raw = (REPO_ROOT / "crates" / "goodfetch-cdp" / "protocol.json").read_text("utf-8")
    parsed: dict[str, Any] = json.loads(raw)
    names: set[str] = set()
    for domain in parsed["domains"]:
        prefix: str = domain["domain"]
        for entry in domain.get("types", []):
            names.add(f"{prefix}{entry['id']}")
        for entry in domain.get("commands", []):
            name: str = entry["name"]
            names.add(f"{prefix}{name[:1].upper()}{name[1:]}")
        for entry in domain.get("events", []):
            name = entry["name"]
            names.add(f"{prefix}{name[:1].upper()}{name[1:]}")
    return names


def _assert_no_generated_cdp_types() -> None:
    """Asserts CDPSession is exported and zero generated CDP types leak."""
    cdp_names = _generated_cdp_identifiers()
    assert len(cdp_names) > 1000
    assert AsyncCDPSession.__name__ == "AsyncCDPSession"
    assert CDPSession.__name__ == "CDPSession"
    assert "AsyncCDPSession" in goodfetch_collie.__all__
    assert "CDPSession" in goodfetch_collie.__all__
    assert "CDPCommandRefusedError" in goodfetch_collie.__all__
    assert "AsyncCDPSession" in goodfetch_foxhound.__all__
    assert "CDPSession" in goodfetch_foxhound.__all__
    for module in (goodfetch_collie, goodfetch_foxhound):
        leaked = [name for name in module.__all__ if name in cdp_names]
        assert leaked == [], f"{module.__name__} leaked CDP types: {leaked}"


async def _exercise_scripted_cdp_session(
    collie: goodfetch_collie.AsyncCollie,
) -> dict[str, object]:
    """Runs the scripted CDP session conformance sequence."""
    run = await collie.start()
    page = await run.new_page()
    cdp = await page.new_cdp_session()

    throttle = await cdp.send("Emulation.setCPUThrottlingRate", {"rate": 4})
    metrics = await cdp.send("Page.getLayoutMetrics")

    events: list[JSONValue] = []
    cdp.on("Page.frameNavigated", events.append)
    await until(lambda: len(events) >= 1, "first CDP event")

    refused = await failure(cdp.send("Target.closeTarget", {"targetId": "TARGET-2"}))

    await cdp.close()
    # Second close is idempotent and sends nothing on the wire.
    await cdp.close()
    send_after_close = await failure(
        cdp.send("Emulation.setCPUThrottlingRate", {"rate": 1})
    )
    on_after_close: BaseException | None = None
    try:
        cdp.on("Page.frameNavigated", events.append)
    except ClosedError as error:
        on_after_close = error

    firefox_session = await run.new_session()
    firefox_page = await firefox_session.new_page()
    firefox_refused = await failure(firefox_page.new_cdp_session())

    webkit_session = await run.new_session()
    webkit_page = await webkit_session.new_page()
    webkit_refused = await failure(webkit_page.new_cdp_session())

    await run.finish()
    await collie.close()

    return {
        "throttle": throttle,
        "metrics": metrics,
        "events": events,
        "refused": refused,
        "send_after_close": send_after_close,
        "on_after_close": on_after_close,
        "firefox_refused": firefox_refused,
        "webkit_refused": webkit_refused,
    }


@COVERS_PROTOCOL
@pytest.mark.client_case(id="cdp-session-protocol-and-refusals", mode="attached")
@three_ways
async def test_cdp_session_protocol_and_refusals_attached(
    way: Way,
    test_env: TestEnv,
    product: ToolProduct,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Scripted CDP session round-trip and refusals on an Attached engine."""
    env = scripted_engine_env(
        test_env, product, "sdk-python/page/cdp-session-protocol-and-refusals.json"
    )
    collie = await open_collie(way, env)
    outcome = await _exercise_scripted_cdp_session(collie)

    with client_case.check("script played through cleanly"):
        assert engine_warnings(caplog) == []
    with client_case.check(
        "raw CDP commands return JSON values with and without params"
    ):
        assert outcome["throttle"] == {}
        assert outcome["metrics"] == {
            "cssLayoutViewport": {"clientWidth": 1280, "clientHeight": 720}
        }
    with client_case.check(
        "on delivers CDP event params as JSON and close ends delivery"
    ):
        assert outcome["events"] == [
            {"frame": {"id": "F1", "url": "https://example.test/one"}}
        ]
    with client_case.check("Target.closeTarget raises cdp_command_refused"):
        refused = outcome["refused"]
        assert isinstance(refused, CDPCommandRefusedError)
        assert (refused.code, refused.group, refused.retryable) == (
            "cdp_command_refused",
            "refused",
            False,
        )
        assert refused.details["method"] == "Target.closeTarget"
    with client_case.check("send and on after close raise closed"):
        assert isinstance(outcome["send_after_close"], ClosedError)
        assert isinstance(outcome["on_after_close"], ClosedError)
    with client_case.check("Firefox and WebKit raise capability_unavailable"):
        firefox_refused = outcome["firefox_refused"]
        webkit_refused = outcome["webkit_refused"]
        assert isinstance(firefox_refused, CapabilityUnavailableError)
        assert firefox_refused.details["kind"] == "firefox"
        assert isinstance(webkit_refused, CapabilityUnavailableError)
        assert webkit_refused.details["kind"] == "webkit"
    with client_case.check("no generated CDP types appear in public items"):
        _assert_no_generated_cdp_types()


@COVERS_PROTOCOL
@pytest.mark.client_case(id="cdp-session-protocol-and-refusals", mode="daemon")
@three_ways
async def test_cdp_session_protocol_and_refusals_daemon(
    way: Way,
    test_env: TestEnv,
    client_case: ClientCaseRecord,
) -> None:
    """Scripted CDP session round-trip and refusals against a Daemon."""
    daemon = start_scripted_daemon(
        test_env,
        "sdk-python/page/cdp-session-protocol-and-refusals-from-a-daemon.json",
        "socket",
    )
    collie = await open_collie(way, test_env.env, engine="daemon")
    outcome = await _exercise_scripted_cdp_session(collie)
    code = await exit_code(daemon.wait)

    with client_case.check("the Daemon played its script through"):
        assert code == 0
    with client_case.check(
        "on delivers CDP event params as JSON and close ends delivery"
    ):
        assert outcome["events"] == [
            {"frame": {"id": "F1", "url": "https://example.test/one"}}
        ]
    with client_case.check("Target.closeTarget raises cdp_command_refused"):
        assert isinstance(outcome["refused"], CDPCommandRefusedError)
    with client_case.check("Firefox and WebKit raise capability_unavailable"):
        assert isinstance(outcome["firefox_refused"], CapabilityUnavailableError)
        assert isinstance(outcome["webkit_refused"], CapabilityUnavailableError)
    with client_case.check("no generated CDP types appear in public items"):
        _assert_no_generated_cdp_types()


class TestCdpSessionOnProvingGround:
    """Raw CDP session against real Chromium on the Proving ground."""

    @pytest.fixture
    def proving_ground_seed(self) -> int:
        """The Proving ground's own seed for these tests."""
        return 1304

    @pytest.fixture
    def with_browser(self) -> bool:
        """The engine opens pages on the Browser cache laid out in the test's home."""
        return True

    @COVERS_LIVE
    @pytest.mark.client_case(id="cdp-session-on-a-page", mode="attached")
    @three_ways
    async def test_cdp_session_on_a_real_chromium_page(
        self,
        way: Way,
        env: Mapping[str, str],
        proving_ground: ProvingGround,
        client_case: ClientCaseRecord,
    ) -> None:
        """Commands and events round-trip on real Chromium; close ends events."""
        first_url = await anyio.to_thread.run_sync(
            proving_ground.start_url, "catalog/1"
        )
        second_url = await anyio.to_thread.run_sync(
            proving_ground.start_url, "catalog/2"
        )
        collie = await open_collie(way, env)
        run = await collie.start()
        page = await run.new_page()
        cdp = await page.new_cdp_session()

        await cdp.send("Emulation.setCPUThrottlingRate", {"rate": 4})
        eval_result = await cdp.send("Runtime.evaluate", {"expression": "20 + 22"})
        metrics = await cdp.send("Page.getLayoutMetrics")

        frame_urls: list[str] = []

        def on_frame(params: JSONValue) -> None:
            if isinstance(params, dict):
                frame = params.get("frame")
                if isinstance(frame, dict):
                    url = frame.get("url")
                    if isinstance(url, str):
                        frame_urls.append(url)

        cdp.on("Page.frameNavigated", on_frame)
        await cdp.send("Page.navigate", {"url": first_url})
        await until(
            lambda: first_url in frame_urls,
            "Page.frameNavigated for first URL",
        )

        refused = await failure(
            cdp.send("Target.closeTarget", {"targetId": "TARGET-OTHER"})
        )

        await cdp.close()
        count_at_close = len(frame_urls)
        send_after_close = await failure(
            cdp.send("Emulation.setCPUThrottlingRate", {"rate": 1})
        )

        await page.goto(second_url)
        await run.finish()
        await collie.close()

        with client_case.check("raw CDP commands round-trip as JSON values"):
            assert isinstance(eval_result, dict)
            inner = eval_result["result"]
            assert isinstance(inner, dict)
            assert inner["value"] == 42
            assert isinstance(metrics, dict)
            assert "cssLayoutViewport" in metrics
        with client_case.check("raw CDP event round-trips as JSON"):
            assert first_url in frame_urls
        with client_case.check("Target.closeTarget raises cdp_command_refused"):
            assert isinstance(refused, CDPCommandRefusedError)
            assert refused.details["method"] == "Target.closeTarget"
        with client_case.check(
            "closing the CDP session ends its events and closes later calls"
        ):
            assert len(frame_urls) == count_at_close
            assert second_url not in frame_urls
            assert isinstance(send_after_close, ClosedError)
        with client_case.check("no generated CDP types appear in public items"):
            _assert_no_generated_cdp_types()
