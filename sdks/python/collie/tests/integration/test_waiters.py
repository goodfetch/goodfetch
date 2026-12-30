"""App-state waiters and the `wait_for_timeout` tombstone (ADRs 0080, 0081; #1299).

On an Attached engine and a Daemon playing the Scripted engine's script
(ADR 0069), three ways: async on asyncio, async on Trio, and through the sync
`Collie`. `expect_response` arms `page.wait_for_response` on the wire before
`locator.click`; `wait_for_request` (regex), `wait_for_request_finished` (glob),
`wait_for_url` (`domcontentloaded`), `wait_for_load_state` (`networkidle`,
`timeout=None`), `wait_for_function`, `locator.wait_for` (`visible`),
`locator.wait_for_count` (exact and bounded), `locator.wait_for_function`, and
`wait_for_event` (`console` with predicate filtering and `$/cancel` on match)
play their wire contracts; cancelling an in-flight `wait_for_url` sends
`$/cancel` naming its call id without surfacing `CallCancelledError`; and
`wait_for_timeout` raises `RemovedError` without wire traffic. TypeScript's
`waiters.test.ts` and Rust's `tests/it/waiters.rs` are its twins.
"""

from __future__ import annotations

import json
import re
import subprocess
import sys
from datetime import timedelta
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast

import anyio
import anyio.to_thread
import goodfetch_collie
import pytest
from collie_calls import engine_warnings, exit_code, locator_on, open_collie
from goodfetch_collie import (
    AsyncExchange,
    CallCancelledError,
    CountBounds,
    CountInput,
    Exchange,
    RemovedError,
    URLMatcherInput,
)
from goodfetch_test_support import (
    ClientCaseRecord,
    TestEnv,
    Way,
    scripted_engine_client_methods,
    scripted_engine_env,
    start_scripted_daemon,
    three_ways,
    until_scripted_engine_read,
)
from goodfetch_test_support import Product as ToolProduct

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Mapping

    from goodfetch_collie import EngineChoice

PROGRAMS = Path(__file__).parents[1] / "programs"
"""The folder of the host programs the sync cancellation tests start."""

PROGRAM_DEADLINE_SECONDS = 60.0
"""How long the sync host program may take."""

CANCELLED_WAIT_URL_COUNT = 2
"""The 1-based `page.wait_for_url` call index that the program cancels."""

COVERS_ALL = pytest.mark.covers(
    "story:11-44",
    "story:11-45",
    "story:11-46",
    "story:11-177",
    "error:removed",
    "operation:page.wait_for_url",
    "operation:page.wait_for_response",
    "operation:page.wait_for_request",
    "operation:page.wait_for_request_finished",
    "operation:page.wait_for_load_state",
    "operation:page.wait_for_function",
    "operation:locator.wait_for",
    "operation:locator.wait_for_count",
    "operation:locator.wait_for_function",
)

EXPORTED_WAITER_SYMBOLS: tuple[tuple[str, object], ...] = (
    ("AsyncExchange", AsyncExchange),
    ("CountBounds", CountBounds),
    ("CountInput", CountInput),
    ("Exchange", Exchange),
    ("RemovedError", RemovedError),
    ("URLMatcherInput", URLMatcherInput),
)

CLIENT_METHODS = [
    "hello",
    "run.start",
    "run.new_page",
    "page.wait_for_response",
    "locator.click",
    "page.wait_for_request",
    "page.wait_for_request_finished",
    "page.wait_for_url",
    "page.wait_for_load_state",
    "page.wait_for_function",
    "locator.wait_for",
    "locator.wait_for_count",
    "locator.wait_for_count",
    "locator.wait_for_function",
    "page.on",
    "$/credit",
    "$/cancel",
    "page.wait_for_url",
    "$/cancel",
    "run.finish",
]
"""Exact JSON-RPC method sequence expected by the Scripted engine."""


async def _cancelled_once_read(
    call: Callable[[], Awaitable[object]],
    home: Path,
    method: str,
    count: int,
) -> tuple[bool, bool]:
    """Cancels `call` once `home`'s engine has read `count` calls of `method`."""
    propagated = False
    raised_call_cancelled = False

    async def calling() -> None:
        nonlocal propagated, raised_call_cancelled
        try:
            await call()
        except anyio.get_cancelled_exc_class():
            propagated = True
            raise
        except CallCancelledError:
            raised_call_cancelled = True

    async with anyio.create_task_group() as calls:
        calls.start_soon(calling)
        await until_scripted_engine_read(home, method, count=count)
        calls.cancel_scope.cancel()
    return propagated, raised_call_cancelled


def _check_exports_and_warnings(
    client_case: ClientCaseRecord,
    warnings_seen: list[str],
) -> None:
    """Checks canonical `__all__` exports and absence of engine warnings."""
    with client_case.check(
        "waiter and tombstone symbols are exported in goodfetch_collie.__all__"
        " and the engine emitted no warnings"
    ):
        for name, imported in EXPORTED_WAITER_SYMBOLS:
            assert name in goodfetch_collie.__all__
            assert getattr(goodfetch_collie, name) is imported
        assert warnings_seen == []


def _run_sync_host(
    test_env: TestEnv, env: Mapping[str, str], engine: str
) -> tuple[int, bytes, bytes, dict[str, object]]:
    """Runs the sync `Collie` host program on its main thread and returns its report."""
    out = test_env.folder / "waiters-sync.json"
    host = subprocess.Popen(
        [
            sys.executable,
            str(PROGRAMS / "collie_waiters.py"),
            str(out),
            str(test_env.home),
            engine,
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        cwd=test_env.folder,
        env=dict(env),
    )
    try:
        stdout, stderr = host.communicate(timeout=PROGRAM_DEADLINE_SECONDS)
    finally:
        if host.poll() is None:
            host.kill()
            host.communicate()
    seen: dict[str, object] = (
        json.loads(out.read_text("utf-8")) if host.returncode == 0 else {}
    )
    return host.returncode, stdout, stderr, seen


async def _play_waiters_sync(
    test_env: TestEnv,
    env: Mapping[str, str],
    client_case: ClientCaseRecord,
    *,
    engine: EngineChoice = "auto",
) -> None:
    """Runs the sync way in a child host so Ctrl+C cancels the 2nd `wait_for_url`."""
    returncode, stdout, stderr, seen = await anyio.to_thread.run_sync(
        _run_sync_host, test_env, env, str(engine)
    )
    with client_case.check("the sync host played its calls cleanly and exited 0"):
        assert returncode == 0, stderr.decode(errors="replace")
        assert (stdout, stderr) == (b"", b"")

    with client_case.check(
        "wait_for_timeout raises RemovedError without sending wire traffic"
    ):
        removed_raw = seen["removed"]
        assert isinstance(removed_raw, dict)
        removed = cast("dict[str, object]", removed_raw)
        assert (removed["code"], removed["group"], removed["retryable"]) == (
            "removed",
            "program",
            False,
        )
        assert removed["sent_delta"] == 0
        fix = removed["fix"]
        assert isinstance(fix, str)
        assert "expect_response" in fix
        assert "time.sleep" in fix

    with client_case.check(
        "expect_response arms before click and wait_for_request /"
        " wait_for_request_finished return typed values"
    ):
        assert seen["submit_method"] == "POST"
        assert seen["submit_status"] == 201
        assert seen["req_url"] == "https://app.example.test/api/items-42"
        assert seen["finished_status"] == 200

    with client_case.check(
        "URL, load-state, function, and locator waiters resolve with expected values"
    ):
        assert seen["page_fn_value"] is True
        assert seen["exact_count"] == 1
        assert seen["range_count"] == 4
        assert seen["locator_fn_value"] is True

    with client_case.check(
        "wait_for_event skips non-matching console messages, resolves on match,"
        " and cancels page.on"
    ):
        assert seen["console_text"] == "ready"
        assert seen["console_type"] == "info"

    with client_case.check(
        "cancelling an in-flight wait_for_url sends $/cancel and propagates"
        " cancellation, never CallCancelledError"
    ):
        assert seen["program_cancelled"] is True
        assert seen["program_cancel_raised_call_cancelled"] is False
        assert scripted_engine_client_methods(test_env.home) == CLIENT_METHODS

    raw_warnings = seen["warnings"]
    assert isinstance(raw_warnings, list)
    warnings_list = cast("list[object]", raw_warnings)
    _check_exports_and_warnings(client_case, [str(item) for item in warnings_list])


async def _play_waiters(
    way: Way,
    test_env: TestEnv,
    env: Mapping[str, str],
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
    *,
    engine: EngineChoice = "auto",
) -> None:
    if way is Way.SYNC:
        await _play_waiters_sync(test_env, env, client_case, engine=engine)
        return

    collie = await open_collie(way, env, engine=engine)
    run = await collie.start()
    page = await run.new_page()

    # `wait_for_timeout` raises `RemovedError` locally without wire traffic.
    methods_before_tombstone = len(scripted_engine_client_methods(test_env.home))
    untyped: Any = page
    with pytest.raises(RemovedError) as removed_exc:
        await untyped.wait_for_timeout(100)
    removed_error = removed_exc.value
    methods_after_tombstone = len(scripted_engine_client_methods(test_env.home))

    # Arm `expect_response` before clicking `#submit`.
    async with page.expect_response("**/submit", timeout=timedelta(seconds=5)) as info:
        await locator_on(way, page, "#submit").click()
    submit_exchange = await info.value

    request = await page.wait_for_request(re.compile(r"items-[0-9]+"))
    finished = await page.wait_for_request_finished("**/items-*")

    await page.wait_for_url("**/done", wait_until="domcontentloaded")
    await page.wait_for_load_state("networkidle", timeout=None)
    page_fn_value = await page.wait_for_function("() => window.__ready")

    await locator_on(way, page, "#ready").wait_for(state="visible")
    exact_count = await locator_on(way, page, "#row").wait_for_count(1)
    range_count = await locator_on(way, page, "#items li").wait_for_count(
        {"min": 2, "max": 5}
    )
    locator_fn_value = await locator_on(way, page, "#status").wait_for_function(
        "(el) => el.textContent === 'ready'"
    )

    console_msg = await page.wait_for_event(
        "console", predicate=lambda msg: msg.text == "ready"
    )

    (
        program_cancelled,
        program_cancel_raised_call_cancelled,
    ) = await _cancelled_once_read(
        lambda: page.wait_for_url("**/never"),
        test_env.home,
        "page.wait_for_url",
        CANCELLED_WAIT_URL_COUNT,
    )

    await run.finish()
    await collie.close()

    with client_case.check(
        "wait_for_timeout raises RemovedError without sending wire traffic"
    ):
        assert (removed_error.code, removed_error.group, removed_error.retryable) == (
            "removed",
            "program",
            False,
        )
        assert removed_error.fix is not None
        assert "expect_response" in removed_error.fix
        assert "asyncio.sleep" in removed_error.fix
        assert methods_after_tombstone == methods_before_tombstone

    with client_case.check(
        "expect_response arms before click and wait_for_request /"
        " wait_for_request_finished return typed values"
    ):
        assert isinstance(submit_exchange, AsyncExchange)
        assert submit_exchange.request.method == "POST"
        assert submit_exchange.response.status == 201
        assert request.url == "https://app.example.test/api/items-42"
        assert isinstance(finished, AsyncExchange)
        assert finished.response.status == 200

    with client_case.check(
        "URL, load-state, function, and locator waiters resolve with expected values"
    ):
        assert page_fn_value is True
        assert exact_count == 1
        assert range_count == 4
        assert locator_fn_value is True

    with client_case.check(
        "wait_for_event skips non-matching console messages, resolves on match,"
        " and cancels page.on"
    ):
        assert console_msg.text == "ready"
        assert console_msg.type == "info"

    with client_case.check(
        "cancelling an in-flight wait_for_url sends $/cancel and propagates"
        " cancellation, never CallCancelledError"
    ):
        assert program_cancelled is True
        assert program_cancel_raised_call_cancelled is False
        assert scripted_engine_client_methods(test_env.home) == CLIENT_METHODS

    _check_exports_and_warnings(client_case, engine_warnings(caplog))


@COVERS_ALL
@pytest.mark.client_case(
    id="waiters-arm-when-called-and-wait-for-timeout-is-removed", mode="attached"
)
@three_ways
async def test_waiters_attached(
    way: Way,
    test_env: TestEnv,
    product: ToolProduct,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """App-state waiters and wait_for_timeout tombstone (attached)."""
    env = scripted_engine_env(
        test_env,
        product,
        "sdk-python/time/waiters-arm-when-called-and-wait-for-timeout-is-removed.json",
    )
    await _play_waiters(way, test_env, env, client_case, caplog)


@COVERS_ALL
@pytest.mark.client_case(
    id="waiters-arm-when-called-and-wait-for-timeout-is-removed", mode="daemon"
)
@three_ways
async def test_waiters_daemon(
    way: Way,
    test_env: TestEnv,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """App-state waiters and wait_for_timeout tombstone (daemon)."""
    daemon = start_scripted_daemon(
        test_env,
        "sdk-python/time/waiters-arm-when-called-and-wait-for-timeout-is-removed-from-a-daemon.json",
        "socket",
        recorded=True,
    )
    await _play_waiters(
        way, test_env, test_env.env, client_case, caplog, engine="daemon"
    )
    code = await exit_code(daemon.wait)
    with client_case.check("the Daemon played its script through"):
        assert code == 0
