"""Page lending (`page.lend()`, `AsyncCDPEndpoint`, `CDPEndpoint`) conformance tests.

Covers ADRs 0067, 0078 and 0089 (issue #1323):
- `page-lend-endpoint`: played three ways (asyncio, Trio, sync) against the
  Scripted engine as an Attached engine, a local Daemon (`socket`), and an
  Exposed Daemon (`websocket`).
- `page-lend-raw-websocket-on-proving-ground`: played three ways against a real
  Collie engine on the Proving ground using a raw `websockets` client (no
  third-party CDP library).
"""

from __future__ import annotations

import json
from typing import TYPE_CHECKING, Any, cast

import anyio.to_thread
import pytest
import websockets.exceptions
import websockets.sync.client as ws_sync
from collie_calls import engine_warnings, exit_code, failure, open_collie
from goodfetch_collie import (
    AsyncCDPEndpoint,
    AttachEndedError,
    CapabilityUnavailableError,
    CDPEndpoint,
    RefusedError,
    RemoteDaemon,
    SessionReservedError,
    UnavailableError,
)
from goodfetch_collie_client.generated.connection import WEBSOCKET_SUBPROTOCOL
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

if TYPE_CHECKING:
    from collections.abc import Mapping
    from contextlib import AbstractContextManager

    from goodfetch_collie import EngineChoice

CANARY_TOKEN = "lend-token-canary-9c3a7e1f2b4d"
DAEMON_TOKEN = "scripted-daemon-token"


def _unwrap_sync(handle: object) -> object:
    """Unwraps `Way.SYNC`'s `_InWorkerThread` proxy for `isinstance`/`repr` checks."""
    return getattr(handle, "_sync_api", handle)


class _RawCdpClient:
    """Minimal raw CDP WebSocket client on `websockets.sync.client`."""

    def __init__(
        self,
        cm: AbstractContextManager[ws_sync.ClientConnection],
        ws: ws_sync.ClientConnection,
    ) -> None:
        self._cm = cm
        self._ws = ws
        self._next_id = 1
        self._ended_reason: str | None = None

    @classmethod
    def connect_sync(
        cls, url: str, headers: Mapping[str, str] | None = None
    ) -> _RawCdpClient:
        cm = ws_sync.connect(
            url,
            additional_headers=dict(headers) if headers is not None else None,
            open_timeout=5,
            close_timeout=5,
        )
        ws = cm.__enter__()
        return cls(cm, ws)

    def send_sync(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        session_id: str | None = None,
    ) -> dict[str, Any]:
        if self._ended_reason is not None:
            message = f"attach_ended: {self._ended_reason}"
            raise RuntimeError(message)
        call_id = self._next_id
        self._next_id += 1
        frame: dict[str, Any] = {
            "id": call_id,
            "method": method,
            "params": params or {},
        }
        if session_id is not None:
            frame["sessionId"] = session_id
        try:
            self._ws.send(json.dumps(frame))
            while True:
                raw = self._ws.recv(timeout=10)
                if not isinstance(raw, str):
                    continue
                parsed = json.loads(raw)
                if parsed.get("id") == call_id:
                    if "error" in parsed:
                        raise RuntimeError(json.dumps(parsed["error"]))
                    return cast("dict[str, Any]", parsed.get("result", {}))
        except websockets.exceptions.ConnectionClosed as closed:
            reason = closed.rcvd.reason if closed.rcvd is not None else "closed"
            self._ended_reason = reason
            message = f"attach_ended: {reason}"
            raise RuntimeError(message) from closed

    def wait_close_sync(self) -> tuple[int, str]:
        try:
            while True:
                self._ws.recv(timeout=10)
        except websockets.exceptions.ConnectionClosed as closed:
            assert closed.rcvd is not None, "expected RFC 6455 CloseFrame"
            self._ended_reason = closed.rcvd.reason
            return closed.rcvd.code, closed.rcvd.reason

    def close_sync(self) -> None:
        self._cm.__exit__(None, None, None)


async def _ws_connect(
    url: str, headers: Mapping[str, str] | None = None
) -> _RawCdpClient:
    return await anyio.to_thread.run_sync(_RawCdpClient.connect_sync, url, headers)


async def _ws_send(
    client: _RawCdpClient,
    method: str,
    params: dict[str, Any] | None = None,
    session_id: str | None = None,
) -> dict[str, Any]:
    return await anyio.to_thread.run_sync(client.send_sync, method, params, session_id)


async def _ws_wait_close(client: _RawCdpClient) -> tuple[int, str]:
    return await anyio.to_thread.run_sync(client.wait_close_sync)


async def _play_page_lend(
    way: Way,
    env: Mapping[str, str],
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
    *,
    engine: EngineChoice = "auto",
) -> None:
    collie = await open_collie(way, env, engine=engine)
    run = await collie.start()
    page = await run.new_page()

    endpoint = await page.lend()
    actual_endpoint = _unwrap_sync(endpoint)
    reserved = await failure(page.lend())

    # Idempotent close: second close() must send nothing.
    await endpoint.close()
    await endpoint.close()

    ff_session = await run.new_session(
        source={"kind": "installed_browser", "browser": "firefox", "domains": []}
    )
    ff_page = await ff_session.new_page()
    firefox = await failure(ff_page.lend())

    wk_session = await run.new_session(
        source={"kind": "installed_browser", "browser": "safari", "domains": []}
    )
    wk_page = await wk_session.new_page()
    webkit = await failure(wk_page.lend())

    ended_errors = [await failure(page.lend()) for _ in range(5)]

    await run.finish()
    await collie.close()

    with client_case.check(
        "page.lend() returns CDPEndpoint with url/headers and redacted repr"
    ):
        assert isinstance(actual_endpoint, (AsyncCDPEndpoint, CDPEndpoint))
        assert endpoint.url == "ws://127.0.0.1:49152/devtools/browser/page-1.lend-1"
        assert CANARY_TOKEN not in endpoint.url
        assert endpoint.headers == {"Authorization": f"Bearer {CANARY_TOKEN}"}
        assert CANARY_TOKEN not in repr(actual_endpoint)

    with client_case.check("a second lend() raises SessionReservedError"):
        assert isinstance(reserved, SessionReservedError)
        assert isinstance(reserved, RefusedError)
        assert (reserved.code, reserved.group, reserved.retryable) == (
            "session_reserved",
            "refused",
            False,
        )
        assert reserved.typed_details is not None
        assert reserved.typed_details.session_id.root == "session-1"

    with client_case.check("Firefox and WebKit raise CapabilityUnavailableError"):
        for err, kind in ((firefox, "firefox"), (webkit, "webkit")):
            assert isinstance(err, CapabilityUnavailableError)
            assert isinstance(err, UnavailableError)
            assert (err.code, err.group, err.retryable) == (
                "capability_unavailable",
                "unavailable",
                False,
            )
            assert err.typed_details is not None
            assert err.typed_details.key == "page.lend"
            assert err.typed_details.kind == kind

    with client_case.check(
        "every ending reason (closed, lease, page_closed, run_ended) raises"
        " AttachEndedError"
    ):
        expected = [
            ("closed", None),
            ("lease", "wi-1"),
            ("page_closed", None),
            ("run_ended", None),
            ("future_reason", None),
        ]
        for err, (reason, work_item_id) in zip(ended_errors, expected, strict=True):
            assert isinstance(err, AttachEndedError)
            assert isinstance(err, RefusedError)
            assert (err.code, err.group, err.retryable) == (
                "attach_ended",
                "refused",
                False,
            )
            assert err.typed_details is not None
            assert err.typed_details.reason == reason
            assert err.typed_details.work_item_id == work_item_id

    with client_case.check("every call matched the script with zero engine warnings"):
        assert engine_warnings(caplog) == []


@pytest.mark.covers(
    "story:11-138",
    "story:11-141",
    "story:11-142",
    "story:11-143",
    "story:11-146",
    "operation:page.lend",
    "operation:cdp_endpoint.close",
    "error:session_reserved",
    "error:attach_ended",
    "error:capability_unavailable",
)
@pytest.mark.client_case(id="page-lend-endpoint", mode="attached")
@three_ways
async def test_page_lend_endpoint_attached(
    way: Way,
    test_env: TestEnv,
    product: ToolProduct,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """page.lend() and CDPEndpoint on an Attached Scripted engine."""
    env = scripted_engine_env(test_env, product, "sdk-python/run/page-lend.json")
    await _play_page_lend(way, env, client_case, caplog)


@pytest.mark.covers(
    "story:11-138",
    "story:11-141",
    "story:11-142",
    "story:11-143",
    "story:11-146",
    "operation:page.lend",
    "operation:cdp_endpoint.close",
    "error:session_reserved",
    "error:attach_ended",
    "error:capability_unavailable",
)
@pytest.mark.client_case(id="page-lend-endpoint", mode="daemon")
@three_ways
async def test_page_lend_endpoint_daemon_and_exposed_daemon(
    way: Way,
    test_env: TestEnv,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """page.lend() behaves identically through a local Daemon and an Exposed Daemon."""
    socket_daemon = start_scripted_daemon(
        test_env, "sdk-python/run/page-lend-from-a-daemon.json", "socket"
    )
    await _play_page_lend(way, test_env.env, client_case, caplog, engine="daemon")
    assert await exit_code(socket_daemon.wait) == 0

    exposed_daemon = start_scripted_daemon(
        test_env,
        "sdk-python/run/page-lend-from-a-daemon.json",
        "websocket",
        subprotocol=WEBSOCKET_SUBPROTOCOL,
    )
    await _play_page_lend(
        way,
        test_env.env,
        client_case,
        caplog,
        engine=RemoteDaemon(f"ws://{exposed_daemon.address}", DAEMON_TOKEN),
    )
    code = await exit_code(exposed_daemon.wait)
    with client_case.check("the Exposed Daemon played the identical script through"):
        assert code == 0


@pytest.fixture
def proving_ground_seed() -> int:
    """The Proving ground's own seed for lending tests."""
    return 1323


@pytest.fixture
def with_browser() -> bool:
    """Opens pages on the test home's Browser cache."""
    return True


@pytest.mark.covers(
    "story:11-138",
    "story:11-141",
    "story:11-142",
    "story:11-143",
    "story:11-146",
    "operation:page.lend",
    "operation:cdp_endpoint.close",
    "error:session_reserved",
)
@pytest.mark.client_case(
    id="page-lend-raw-websocket-on-proving-ground", mode="attached"
)
@three_ways
async def test_raw_websocket_attaches_to_lent_page_and_drives_proving_ground(
    way: Way,
    env: Mapping[str, str],
    proving_ground: ProvingGround,
    client_case: ClientCaseRecord,
) -> None:
    """Raw WebSocket client attaches with header token on a Proving ground page."""
    form_url = await anyio.to_thread.run_sync(
        proving_ground.start_url, "actionability/20"
    )
    status_url = await anyio.to_thread.run_sync(proving_ground.start_url, "statuses/1")
    collie = await open_collie(way, env)
    try:
        run = await collie.start()
        lent_page = await run.new_page()
        sibling_page = await run.new_page()
        other_session = await run.new_session()
        other_page = await other_session.new_page()

        await lent_page.goto(form_url)
        await other_page.goto(status_url)

        endpoint = await lent_page.lend()
        actual_endpoint = _unwrap_sync(endpoint)
        auth = endpoint.headers["Authorization"]
        token = auth.removeprefix("Bearer ")

        with client_case.check("token lives only in headers, never in url or repr"):
            assert auth.startswith("Bearer ")
            assert len(token) > 8
            assert token not in endpoint.url
            assert token not in repr(actual_endpoint)

        with pytest.raises((websockets.exceptions.WebSocketException, OSError)):
            await _ws_connect(endpoint.url, None)

        reserved = await failure(sibling_page.lend())

        ws = await _ws_connect(endpoint.url, endpoint.headers)
        contexts = await _ws_send(ws, "Target.getBrowserContexts")
        targets = await _ws_send(ws, "Target.getTargets")
        infos = cast("list[dict[str, Any]]", targets["targetInfos"])
        target_id = str(infos[0]["targetId"])
        attached = await _ws_send(
            ws, "Target.attachToTarget", {"targetId": target_id, "flatten": True}
        )
        cdp_sid = str(attached["sessionId"])

        eval_expr = (
            "(() => { const el = document.querySelector('#name'); "
            "el.value = 'PyRawWs'; return [location.href, el.value]; })()"
        )
        eval_result = await _ws_send(
            ws,
            "Runtime.evaluate",
            {
                "expression": eval_expr,
                "returnByValue": True,
            },
            session_id=cdp_sid,
        )

        # 1. Explicit idempotent close() -> CloseFrame 1008 ("closed") + revoked token.
        closed_url = endpoint.url
        closed_headers = endpoint.headers
        await endpoint.close()
        await endpoint.close()
        close_code_1, close_reason_1 = await _ws_wait_close(ws)
        with pytest.raises(RuntimeError, match="attach_ended: closed"):
            await _ws_send(ws, "Target.getTargets")
        await anyio.to_thread.run_sync(ws.close_sync)
        with pytest.raises((websockets.exceptions.WebSocketException, OSError)):
            await _ws_connect(closed_url, closed_headers)

        read_back = await lent_page.evaluate("document.querySelector('#name').value")

        # 1b. Library `Browser.close` answers `{}` and releases the Session.
        ep_bc = await lent_page.lend()
        ws_bc = await _ws_connect(ep_bc.url, ep_bc.headers)
        bc_res = await _ws_send(ws_bc, "Browser.close")
        assert bc_res == {}
        await anyio.to_thread.run_sync(ws_bc.close_sync)
        await ep_bc.close()

        # 2. page.close() -> CloseFrame 1008 ("page_closed").
        ep2 = await lent_page.lend()
        ws2 = await _ws_connect(ep2.url, ep2.headers)
        await lent_page.close()
        close_code_2, close_reason_2 = await _ws_wait_close(ws2)
        await anyio.to_thread.run_sync(ws2.close_sync)
        await ep2.close()

        # 3. run.finish() -> CloseFrame 1008 ("run_ended").
        ep3 = await sibling_page.lend()
        ws3 = await _ws_connect(ep3.url, ep3.headers)
        await run.finish()
        close_code_3, close_reason_3 = await _ws_wait_close(ws3)
        await anyio.to_thread.run_sync(ws3.close_sync)
        await ep3.close()

        with client_case.check("second lend() raises SessionReservedError"):
            assert isinstance(reserved, SessionReservedError)
        with client_case.check(
            "raw WebSocket client sees only the lent Session and drives the page"
        ):
            assert len(cast("list[str]", contexts["browserContextIds"])) == 1
            assert len(infos) == 1
            assert eval_result["result"]["value"] == [form_url, "PyRawWs"]
            assert read_back == "PyRawWs"
        with client_case.check(
            "closed, page_closed, and run_ended each cut the WS with Policy (1008)"
        ):
            assert (close_code_1, close_reason_1) == (1008, "closed")
            assert (close_code_2, close_reason_2) == (1008, "page_closed")
            assert (close_code_3, close_reason_3) == (1008, "run_ended")
    finally:
        await collie.close()
