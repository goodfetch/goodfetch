"""Foxhound's Connection on the Scripted engine (ADR 0069).

Each test plays a script of the shared corpus over the in-memory transport,
as an Attached engine's stdio would carry it, so the hand-written runtime
runs with no process, three ways: async on asyncio, async on Trio and
through the sync `Foxhound`. The script fails the test on a message it does
not expect, `hello` included, and on a step left unused. Collie's
`test_collie.py` and TypeScript's `foxhound.test.ts` are its twins.
"""

from __future__ import annotations

import base64
import inspect
import json
import os
import signal
import subprocess
import sys
import threading
from typing import TYPE_CHECKING, Any

import anyio
import pytest
from anyio.abc import ByteStream
from collie_tracer import start_and_finish
from connection_library import finish_one_run
from goodfetch_collie import AsyncCollie, Collie
from goodfetch_collie.testing import (
    async_connect_over as collie_async_connect_over,
)
from goodfetch_collie.testing import (
    connect_over as collie_connect_over,
)
from goodfetch_collie_client._sdk_handlers import (
    declared_handlers,
    serve_async_handlers,
    serve_sync_handlers,
)
from goodfetch_collie_client.connection import EngineInfo
from goodfetch_collie_client.connection_type import AsyncConnection, Connection
from goodfetch_collie_client.generated.errors import (
    NotInProductError,
    UnavailableError,
)
from goodfetch_collie_client.generated.models import (
    ExtractContentParams,
    ExtractContentResult,
    Product,
    StartedAs,
)
from goodfetch_collie_client.goodfetch_error import BaseGoodfetchError
from goodfetch_collie_client.run import AsyncRun, Run
from goodfetch_foxhound import (
    AsyncFoxhound,
    BackendRequest,
    BackendResponse,
    Foxhound,
    SinkDelivery,
)
from goodfetch_foxhound._handler_server import (
    declared_foxhound_handlers,
    merge_declared_handlers,
    merge_served_handlers,
    serve_async_foxhound_handlers,
    serve_sync_foxhound_handlers,
)
from goodfetch_foxhound.generated.errors import ClientGoneError
from goodfetch_foxhound.testing import (
    AsyncTestEngine,
    TestEngine,
    async_connect_over,
    connect_over,
)
from goodfetch_test_support import (
    Closed,
    Finished,
    PlayedScript,
    Way,
    play_script,
    three_ways,
)

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable
    from pathlib import Path

    from anyio.streams.memory import MemoryObjectReceiveStream, MemoryObjectSendStream
    from goodfetch_collie_client.secrets import SecretRequest

# The signals a program's own handler may hold, which a Connection leaves be.
HANDLED_SIGNALS = [
    getattr(signal, name)
    for name in ("SIGINT", "SIGTERM", "SIGBREAK")
    if hasattr(signal, name)
]


async def foxhound_on(way: Way, script: str) -> tuple[AsyncFoxhound, PlayedScript]:
    """The Scripted engine playing `script`, and a Connection this way opened on it."""
    played = play_script(f"sdk-python/{script}")
    foxhound = await way.open(
        lambda: async_connect_over(played.transport),
        lambda: connect_over(played.transport),
    )
    return foxhound, played


async def failure(call: Awaitable[object]) -> BaseGoodfetchError:
    """The Goodfetch error `call` raises."""
    with pytest.raises(BaseGoodfetchError) as raised:
        await call
    return raised.value


def handlers() -> list[object]:
    """The process's handler of each signal a program may handle."""
    return [signal.getsignal(number) for number in HANDLED_SIGNALS]


@pytest.mark.covers("story:11-1002")
@three_ways
async def test_has_finished_hello_naming_foxhound_once_connect_returns(
    way: Way,
) -> None:
    """The Connection is open on a Foxhound engine, and says so, with no round trip."""
    foxhound, played = await foxhound_on(way, "connect/foxhound-accepted.json")

    engine = foxhound.engine
    await foxhound.close()

    assert engine == EngineInfo(
        kind="attached",
        product=Product.foxhound,
        version="0.0.0",
        protocol_version="0.1",
        project_file=None,
        home=None,
        engine_path=None,
        url=None,
        fallback=None,
    )
    assert played.done() == Finished()


@pytest.mark.covers("story:11-1002")
@three_ways
async def test_runs_beside_another_connection_installing_no_signal_handler(
    way: Way,
) -> None:
    """Two Connections open at once each finish a Run; no signal's handler changes."""
    before = handlers()
    first, first_played = await foxhound_on(
        way, "run/foxhound-started-and-finished.json"
    )
    second, second_played = await foxhound_on(
        way, "run/foxhound-started-and-finished.json"
    )
    while_open = handlers()

    traced = [await start_and_finish(first), await start_and_finish(second)]

    assert [trace.report.lifecycle for trace in traced] == ["finished", "finished"]
    assert [first_played.done(), second_played.done()] == [Finished(), Finished()]
    assert [while_open, handlers()] == [before, before]


@pytest.mark.covers("story:11-1002")
@three_ways
async def test_connects_again_after_a_close(way: Way) -> None:
    """A closed Connection leaves nothing behind that stops the next one."""
    first, first_played = await foxhound_on(way, "connect/foxhound-accepted.json")
    await first.close()

    second, second_played = await foxhound_on(
        way, "run/foxhound-started-and-finished.json"
    )
    traced = await start_and_finish(second)

    assert (traced.started_as, traced.report.lifecycle) == (StartedAs.new, "finished")
    assert [first_played.done(), second_played.done()] == [Finished(), Finished()]


def public_members(product: type[object]) -> set[str]:
    """The public members a Connection type carries, its own and inherited."""
    return {name for name in dir(product) if not name.startswith("_")}


@three_ways
async def test_test_engine_closes_and_removes_its_home_on_error(
    way: Way, tmp_path: Path
) -> None:
    """A failed test still closes its Scripted connection and removes its home."""
    home = tmp_path / "engine"
    home.mkdir()
    played = play_script("sdk-python/connect/foxhound-accepted.json")
    error = ValueError()

    def run_sync() -> None:
        with TestEngine(connect_over(played.transport), str(home)):
            raise error

    with pytest.raises(ValueError) as raised:
        if way is Way.SYNC:
            await anyio.to_thread.run_sync(run_sync)
        else:
            connection = await async_connect_over(played.transport)
            async with AsyncTestEngine(connection, str(home)):
                raise error

    assert raised.value is error
    assert played.done() == Finished()
    assert not home.exists()


@pytest.mark.parametrize("way", list(Way), ids=lambda way: way.value)
def test_test_engine_removes_its_home_if_reading_the_environment_fails(
    way: Way, tmp_path: Path
) -> None:
    """Use a fresh interpreter so only this test has its temporary directory."""
    script = """
import configparser, os, sys, tempfile
import anyio, pytest
from goodfetch_foxhound.testing import AsyncTestEngine, TestEngine

assert os.path.samefile(tempfile.gettempdir(), os.environ["TMPDIR"])
config = configparser.ConfigParser()
config.read_dict({"env": {"GOODFETCH_HOME": "%(missing)s"}})

async def start():
    await AsyncTestEngine.start(env=config["env"])

with pytest.raises(configparser.InterpolationMissingOptionError):
    if sys.argv[1] == "sync":
        TestEngine.start(env=config["env"])
    else:
        anyio.run(start, backend=sys.argv[1])
"""
    subprocess.run(
        [sys.executable, "-c", script, way.value],
        env={**os.environ, "TMPDIR": str(tmp_path)},
        check=True,
        timeout=30,
    )
    assert list(tmp_path.iterdir()) == []


@pytest.mark.parametrize("product", ["collie", "foxhound"], ids=str)
def test_cancelling_test_engine_start_during_home_creation_removes_the_home(
    product: str, tmp_path: Path
) -> None:
    """Keep the audit hook and the temporary directory in a fresh interpreter."""
    caller = tmp_path / "caller"
    caller.mkdir()
    marker = caller / "keep"
    marker.write_bytes(b"untouched")
    script = """
import asyncio, os, sys, tempfile, threading
import anyio, pytest
from goodfetch_collie import testing as collie
from goodfetch_foxhound import testing as foxhound

assert os.path.samefile(tempfile.gettempdir(), os.environ["TMPDIR"])
kit = {"collie": collie, "foxhound": foxhound}[sys.argv[1]]
workers = []

async def start():
    task = asyncio.current_task()
    token = object()

    def cancel(event, args):
        if event == "tempfile.mkdtemp":
            workers.append(threading.current_thread())
            anyio.from_thread.run_sync(task.cancel, token)

    sys.addaudithook(cancel)
    with pytest.raises(asyncio.CancelledError) as raised:
        async with kit.AsyncTestEngine.start(env={"GOODFETCH_HOME": sys.argv[2]}):
            pytest.fail("The engine started despite cancellation")
    assert raised.value.args == (token,)

asyncio.run(start())
# A worker abandoned by the cancelled task could still be making the directory.
worker, = workers
worker.join()
"""
    runtime = ("SYSTEMROOT", "PYTHONPATH", "MUTANT_UNDER_TEST", "PYTHON_GIL")
    subprocess.run(
        [sys.executable, "-c", script, product, str(caller)],
        env={
            **{key: os.environ[key] for key in runtime if key in os.environ},
            "TMPDIR": str(tmp_path),
            "HOME": str(caller),
            "USERPROFILE": str(caller),
            "XDG_RUNTIME_DIR": str(caller),
            "TZ": "UTC",
            "LANG": "C.UTF-8",
        },
        check=True,
        timeout=30,
    )
    assert list(tmp_path.iterdir()) == [caller]
    assert list(caller.iterdir()) == [marker]
    assert marker.read_bytes() == b"untouched"


@pytest.mark.covers("story:11-1003")
@pytest.mark.parametrize(
    ("base", "collie", "foxhound"),
    [
        pytest.param(AsyncConnection, AsyncCollie, AsyncFoxhound, id="async"),
        pytest.param(Connection, Collie, Foxhound, id="sync"),
    ],
)
def test_carries_every_member_of_collies_connection_under_the_same_name(
    base: type[object], collie: type[object], foxhound: type[object]
) -> None:
    """Foxhound's Connection extends the client package's, as Collie's does.

    It carries each of Collie's public members, `start` and `connect`
    included, and the scoped form's.
    """
    scoped = {"__aenter__", "__aexit__", "__enter__", "__exit__"}

    assert (
        issubclass(foxhound, base),
        public_members(collie) - public_members(foxhound),
        {name for name in scoped if hasattr(collie, name) != hasattr(foxhound, name)},
    ) == (True, set(), set())


@pytest.mark.covers("story:11-1003", "story:11-1004", "story:11-1011")
@three_ways
async def test_a_helper_typed_for_the_connection_takes_it_and_catches_its_error(
    way: Way,
) -> None:
    """A library's helper finishes a Run on it, then catches its `ClosedError`.

    `connection_library`'s helper takes the client package's
    `AsyncConnection` and catches the client package's `ClosedError`, as it
    does on Collie's Connection. The library takes the client package by a
    range of the Product's line, and Foxhound's package pins it exactly, so
    the environment's one copy is both's.
    """
    foxhound, played = await foxhound_on(way, "run/foxhound-started-and-finished.json")

    report = await finish_one_run(foxhound)
    await foxhound.close()
    answer = await finish_one_run(foxhound)

    assert not isinstance(report, str)
    assert (report.lifecycle, answer) == ("finished", "closed")
    assert played.done() == Finished()


@pytest.mark.covers("story:11-1004")
@three_ways
async def test_raises_the_class_of_a_code_only_foxhound_carries(way: Way) -> None:
    """Foxhound's own code raises its class, caught by the client package's group's."""
    foxhound, played = await foxhound_on(
        way, "run/foxhound-start-failed-with-a-foxhound-code.json"
    )

    error = await failure(foxhound.start())
    await foxhound.close()

    assert isinstance(error, ClientGoneError)
    assert isinstance(error, UnavailableError)
    assert (error.code, error.group, error.retryable) == (
        "client_gone",
        "unavailable",
        True,
    )
    assert played.done() == Finished()


@pytest.mark.covers("story:11-1004")
@pytest.mark.anyio
@pytest.mark.parametrize("anyio_backend", ["asyncio"])
async def test_hands_out_the_client_packages_own_runs() -> None:
    """A Run of either API is the client package's own type, as Collie's is."""
    async_played = play_script("sdk-python/run/foxhound-started-and-finished.json")
    sync_played = play_script("sdk-python/run/foxhound-started-and-finished.json")
    async_foxhound = await async_connect_over(async_played.transport)
    async_run = await async_foxhound.start()
    await async_run.finish()
    await async_foxhound.close()

    with connect_over(sync_played.transport) as foxhound:
        sync_run = foxhound.start()
        sync_run.finish()

    assert (type(async_run), type(sync_run)) == (AsyncRun, Run)
    assert [async_played.done(), sync_played.done()] == [Finished(), Finished()]


@pytest.mark.covers("story:11-1005")
@three_ways
async def test_fails_connect_on_a_collie_engine_with_not_in_product(way: Way) -> None:
    """A Collie engine refuses `hello`, which raises before any other call.

    The error's details name the Product needed, the engine's Product and
    version and the install command of the channel the Client came from,
    which its `fix` names.
    """
    played = play_script("sdk-python/connect/foxhound-refused-by-collie.json")

    error = await failure(
        way.open(
            lambda: async_connect_over(played.transport),
            lambda: connect_over(played.transport),
        )
    )

    assert isinstance(error, NotInProductError)
    assert (error.code, error.group, error.retryable) == (
        "not_in_product",
        "unavailable",
        False,
    )
    assert error.fix == (
        "Connect to a Foxhound engine, or run with Foxhound, which contains "
        "everything Collie does (`pip install goodfetch-foxhound`)."
    )
    assert error.details == {
        "needs": "foxhound",
        "product": "collie",
        "product_version": "0.0.0",
        "install": "pip install goodfetch-foxhound",
    }
    assert played.done() == Closed()


def summary(error: BaseGoodfetchError) -> dict[str, object]:
    """What a program reads of `error`."""
    return {
        "code": error.code,
        "group": error.group,
        "fix": error.fix,
        "details": error.details,
    }


@pytest.mark.covers("story:11-1007")
@three_ways
async def test_reads_only_foxhounds_engine_path_variable_never_collies(
    way: Way,
) -> None:
    """Collie's variable, a deployment variable it knows, moves no Foxhound program.

    It names an executable file, yet the Connection looks for Foxhound's
    platform wheel, which no unit test installs.
    """
    env = {"GOODFETCH_COLLIE_ENGINE_PATH": sys.executable}

    error = await failure(
        way.open(
            lambda: AsyncFoxhound.connect(env=env),
            lambda: Foxhound.connect(env=env),
        )
    )

    assert (error.code, error.group, error.fix) == (
        "engine_not_found",
        "unavailable",
        "Install goodfetch-foxhound's platform wheel for this system, which holds "
        "its engine, or set GOODFETCH_FOXHOUND_ENGINE_PATH to Foxhound's executable.",
    )


@pytest.mark.covers("story:11-1007", "error:engine_not_found")
@three_ways
async def test_starts_the_executable_its_engine_path_variable_names(
    way: Way,
) -> None:
    """The `fix` names the variable and the executable it should point at."""
    path = "/nonexistent/goodfetch-foxhound"
    env = {"GOODFETCH_FOXHOUND_ENGINE_PATH": path}

    error = await failure(
        way.open(
            lambda: AsyncFoxhound.connect(env=env),
            lambda: Foxhound.connect(env=env),
        )
    )

    assert summary(error) == {
        "code": "engine_not_found",
        "group": "unavailable",
        "fix": (
            f"GOODFETCH_FOXHOUND_ENGINE_PATH names {path}, which is no executable "
            "file: point it at Foxhound's executable, goodfetch-foxhound, or leave "
            "it unset to use the one goodfetch-foxhound installed."
        ),
        "details": {"path": path},
    }


@pytest.mark.covers("story:11-1007")
@three_ways
async def test_foxhounds_engine_path_variable_moves_no_collie_program(
    way: Way,
) -> None:
    """Foxhound's variable names an executable file, and Collie looks for its own."""
    env = {"GOODFETCH_FOXHOUND_ENGINE_PATH": sys.executable}

    error = await failure(
        way.open(
            lambda: AsyncCollie.connect(env=env),
            lambda: Collie.connect(env=env),
        )
    )

    assert (error.code, error.fix) == (
        "engine_not_found",
        "Install goodfetch-collie's platform wheel for this system, which holds "
        "its engine, or set GOODFETCH_COLLIE_ENGINE_PATH to Collie's executable.",
    )


@pytest.mark.covers("story:11-1003")
@pytest.mark.parametrize(
    ("collie_fn", "foxhound_fn"),
    [
        pytest.param(AsyncCollie.connect, AsyncFoxhound.connect, id="async-connect"),
        pytest.param(Collie.connect, Foxhound.connect, id="sync-connect"),
        pytest.param(
            collie_async_connect_over, async_connect_over, id="async-connect-over"
        ),
        pytest.param(collie_connect_over, connect_over, id="sync-connect-over"),
    ],
)
def test_connect_accepts_every_collie_connect_parameter(
    collie_fn: Callable[..., object], foxhound_fn: Callable[..., object]
) -> None:
    """Foxhound `connect` and `connect_over` accept Collie's options."""
    collie_params = set(inspect.signature(collie_fn).parameters)
    foxhound_params = set(inspect.signature(foxhound_fn).parameters)
    assert collie_params <= foxhound_params
    assert "resolve_secret" in foxhound_params
    assert "sdk_handlers" in foxhound_params


@pytest.mark.covers("story:11-1008")
def test_merge_handlers_combines_collie_sdk_handlers_with_foxhound_handlers() -> None:
    """Collie Plugin-kind handlers merge cleanly with Foxhound's `fetch`/`sink`."""

    async def _async_fetch(req: BackendRequest) -> BackendResponse:
        return BackendResponse(status=200, headers={}, body=req.url.encode("utf-8"))

    async def _async_sink(delivery: SinkDelivery) -> None:
        del delivery

    async def _async_extract(params: ExtractContentParams) -> ExtractContentResult:
        del params
        return ExtractContentResult(markdown="ok", metadata={}, text="ok")

    def _sync_fetch(req: BackendRequest) -> BackendResponse:
        return BackendResponse(status=200, headers={}, body=req.url.encode("utf-8"))

    def _sync_sink(delivery: SinkDelivery) -> None:
        del delivery

    def _sync_extract(params: ExtractContentParams) -> ExtractContentResult:
        del params
        return ExtractContentResult(markdown="ok", metadata={}, text="ok")

    declared = merge_declared_handlers(
        declared_handlers({"extractors": {"custom-extract": _async_extract}}),
        declared_foxhound_handlers(
            {"custom-fetch": _async_fetch}, {"custom-sink": _async_sink}
        ),
    )
    assert declared == {
        "extract": ["custom-extract"],
        "fetch": ["custom-fetch"],
        "sink": ["custom-sink"],
    }

    async_served = merge_served_handlers(
        serve_async_handlers({"extractors": {"custom-extract": _async_extract}}),
        serve_async_foxhound_handlers(
            {"custom-fetch": _async_fetch}, {"custom-sink": _async_sink}
        ),
    )
    assert async_served is not None
    assert set(async_served) == {
        "extract.content",
        "fetch.request",
        "sink.probe",
        "sink.deliver",
        "sink.finish",
    }

    sync_served = merge_served_handlers(
        serve_sync_handlers({"extractors": {"custom-extract": _sync_extract}}),
        serve_sync_foxhound_handlers(
            {"custom-fetch": _sync_fetch}, {"custom-sink": _sync_sink}
        ),
    )
    assert sync_served is not None
    assert set(sync_served) == {
        "extract.content",
        "fetch.request",
        "sink.probe",
        "sink.deliver",
        "sink.finish",
    }


class _MemoryByteStream(ByteStream):
    """Bidirectional in-memory byte stream for Foxhound handler runtime tests."""

    def __init__(
        self,
        incoming: MemoryObjectReceiveStream[bytes],
        outgoing: MemoryObjectSendStream[bytes],
    ) -> None:
        self._incoming = incoming
        self._outgoing = outgoing

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        return await self._incoming.receive()

    async def send(self, item: bytes) -> None:
        await self._outgoing.send(item)

    async def send_eof(self) -> None:
        await self._outgoing.aclose()

    async def aclose(self) -> None:
        await self._incoming.aclose()
        await self._outgoing.aclose()


class _FoxhoundScriptedPeer:
    """In-memory Foxhound engine peer reading/writing NDJSON JSON-RPC lines."""

    def __init__(self) -> None:
        c2e_send, c2e_recv = anyio.create_memory_object_stream[bytes](64)
        e2c_send, e2c_recv = anyio.create_memory_object_stream[bytes](64)
        self.client_stream = _MemoryByteStream(e2c_recv, c2e_send)
        self._from_client = c2e_recv
        self._to_client = e2c_send
        self._buf = b""

    async def send_from_engine(self, payload: dict[str, Any]) -> None:
        line = (json.dumps({"jsonrpc": "2.0", **payload}) + "\n").encode()
        await self._to_client.send(line)

    async def next_from_client(self) -> dict[str, Any]:
        while b"\n" not in self._buf:
            chunk = await self._from_client.receive()
            self._buf += chunk
        raw, self._buf = self._buf.split(b"\n", 1)
        result: dict[str, Any] = json.loads(raw.decode())
        return result

    async def close_engine(self) -> None:
        await self._to_client.aclose()


def _foxhound_hello_result() -> dict[str, Any]:
    return {
        "protocol_version": "0.1",
        "product": "foxhound",
        "product_version": "0.0.0",
        "engine_instance": "scripted-foxhound-py-1",
        "timeouts": [],
    }


@pytest.mark.covers("story:11-1008")
@pytest.mark.anyio
@pytest.mark.parametrize("anyio_backend", ["asyncio"])
async def test_async_connect_over_declares_and_dispatches_handlers() -> None:
    """`async_connect_over` declares and dispatches Foxhound and Collie handlers."""
    peer = _FoxhoundScriptedPeer()

    async def _async_fetch(req: BackendRequest) -> BackendResponse:
        return BackendResponse(
            status=200,
            headers={"x-from": "async-fetch"},
            body=f"fetched:{req.method}:{req.url}".encode(),
        )

    async def _async_sink(delivery: SinkDelivery) -> None:
        del delivery

    async def _async_extract(params: ExtractContentParams) -> ExtractContentResult:
        return ExtractContentResult(
            title="Async",
            text=f"async-text:{params.html}",
            markdown=f"# {params.html}",
            metadata={"url": params.url},
        )

    async def _async_secret(request: SecretRequest) -> str:
        return f"async-secret:{request.name}:{request.run_id}:{request.domain}"

    async def engine_driver() -> None:
        hello = await peer.next_from_client()
        assert hello["method"] == "hello"
        assert hello["params"]["handlers"] == {
            "extract": ["custom-extract"],
            "fetch": ["custom-fetch"],
            "sink": ["custom-sink"],
        }
        await peer.send_from_engine(
            {"id": hello["id"], "result": _foxhound_hello_result()}
        )

        req = await peer.next_from_client()
        assert req["method"] == "config.explain"

        await peer.send_from_engine(
            {
                "id": 501,
                "method": "extract.content",
                "params": {
                    "url": "https://example.test/page",
                    "html": "<p>hello</p>",
                    "handler": "custom-extract",
                },
            }
        )
        extract_reply = await peer.next_from_client()
        assert extract_reply["id"] == 501
        assert extract_reply["result"] == {
            "title": "Async",
            "text": "async-text:<p>hello</p>",
            "markdown": "# <p>hello</p>",
            "metadata": {"url": "https://example.test/page"},
        }

        await peer.send_from_engine(
            {
                "id": 502,
                "method": "fetch.request",
                "params": {
                    "url": "https://example.test/data",
                    "method": "GET",
                    "handler": "custom-fetch",
                },
            }
        )
        fetch_reply = await peer.next_from_client()
        assert fetch_reply["id"] == 502
        assert fetch_reply["result"] == {
            "status": 200,
            "headers": [{"name": "x-from", "value": "async-fetch"}],
            "body": base64.b64encode(b"fetched:GET:https://example.test/data").decode(
                "ascii"
            ),
        }

        await peer.send_from_engine(
            {
                "id": 503,
                "method": "secrets.resolve",
                "params": {
                    "name": "api_key",
                    "run_id": "r_async_1",
                    "domain": "example.test",
                },
            }
        )
        secret_reply = await peer.next_from_client()
        assert secret_reply["id"] == 503
        assert secret_reply["result"] == {
            "value": "async-secret:api_key:r_async_1:example.test"
        }

        await peer.send_from_engine(
            {"id": req["id"], "result": {"settings": [], "other_product": []}}
        )
        await peer.close_engine()

    async with anyio.create_task_group() as tg:
        tg.start_soon(engine_driver)
        async with async_connect_over(
            peer.client_stream,
            fetch_backends={"custom-fetch": _async_fetch},
            sinks={"custom-sink": _async_sink},
            extractors={"custom-extract": _async_extract},
            resolve_secret=_async_secret,
        ) as foxhound:
            await foxhound.explain_settings()


@pytest.mark.covers("story:11-1008")
def test_sync_connect_over_declares_and_dispatches_handlers() -> None:
    """`connect_over` declares and dispatches sync Foxhound and Collie handlers."""
    seen_replies: dict[int, dict[str, Any]] = {}
    hello_handlers: dict[str, list[str]] = {}

    class _SyncFoxhoundStream(ByteStream):
        """Queue-backed stream for driving sync Foxhound from a scripted engine."""

        def __init__(self) -> None:
            self._to_client: list[bytes] = []
            self._to_client_cond = threading.Condition()
            self._closed = False
            self._engine_buf = b""
            self._explain_id: object = None

        def _push_engine(self, payload: dict[str, Any]) -> None:
            raw = (json.dumps({"jsonrpc": "2.0", **payload}) + "\n").encode()
            with self._to_client_cond:
                self._to_client.append(raw)
                self._to_client_cond.notify_all()

        def _close_engine(self) -> None:
            with self._to_client_cond:
                self._closed = True
                self._to_client_cond.notify_all()

        async def receive(self, max_bytes: int = 65536) -> bytes:
            del max_bytes

            def pop() -> bytes | None:
                with self._to_client_cond:
                    while not self._to_client and not self._closed:
                        self._to_client_cond.wait(timeout=0.05)
                    if self._to_client:
                        return self._to_client.pop(0)
                    return None

            chunk = await anyio.to_thread.run_sync(pop)
            if chunk is None:
                raise anyio.EndOfStream
            return chunk

        async def send(self, item: bytes) -> None:
            self._engine_buf += item
            while b"\n" in self._engine_buf:
                raw, self._engine_buf = self._engine_buf.split(b"\n", 1)
                msg: dict[str, Any] = json.loads(raw.decode())
                self._on_client_message(msg)

        def _on_client_message(self, msg: dict[str, Any]) -> None:
            if msg.get("method") == "hello":
                hello_handlers.update(msg["params"]["handlers"])
                self._push_engine({"id": msg["id"], "result": _foxhound_hello_result()})
            elif msg.get("method") == "config.explain":
                self._explain_id = msg["id"]
                self._push_engine(
                    {
                        "id": 601,
                        "method": "extract.content",
                        "params": {
                            "url": "https://example.test/sync",
                            "html": "<p>sync</p>",
                            "handler": "custom-extract",
                        },
                    }
                )
            elif msg.get("id") == 601:
                seen_replies[601] = msg["result"]
                self._push_engine(
                    {
                        "id": 602,
                        "method": "fetch.request",
                        "params": {
                            "url": "https://example.test/sync-data",
                            "method": "POST",
                            "handler": "custom-fetch",
                        },
                    }
                )
            elif msg.get("id") == 602:
                seen_replies[602] = msg["result"]
                self._push_engine(
                    {
                        "id": 603,
                        "method": "secrets.resolve",
                        "params": {
                            "name": "sync_token",
                            "run_id": "r_sync_1",
                            "domain": "example.test",
                        },
                    }
                )
            elif msg.get("id") == 603:
                seen_replies[603] = msg["result"]
                self._push_engine(
                    {
                        "id": self._explain_id,
                        "result": {"settings": [], "other_product": []},
                    }
                )

        async def send_eof(self) -> None:
            self._close_engine()

        async def aclose(self) -> None:
            self._close_engine()

    def _sync_fetch(req: BackendRequest) -> BackendResponse:
        return BackendResponse(
            status=201,
            headers={"x-from": "sync-fetch"},
            body=f"sync-fetched:{req.method}:{req.url}".encode(),
        )

    def _sync_sink(delivery: SinkDelivery) -> None:
        del delivery

    def _sync_extract(params: ExtractContentParams) -> ExtractContentResult:
        return ExtractContentResult(
            title="Sync",
            text=f"sync-text:{params.html}",
            markdown=f"# {params.html}",
            metadata={"url": params.url},
        )

    def _sync_secret(request: SecretRequest) -> str:
        return f"sync-secret:{request.name}:{request.run_id}:{request.domain}"

    stream = _SyncFoxhoundStream()
    with connect_over(
        stream,
        fetch_backends={"custom-fetch": _sync_fetch},
        sinks={"custom-sink": _sync_sink},
        extractors={"custom-extract": _sync_extract},
        resolve_secret=_sync_secret,
    ) as foxhound:
        foxhound.explain_settings()

    assert hello_handlers == {
        "extract": ["custom-extract"],
        "fetch": ["custom-fetch"],
        "sink": ["custom-sink"],
    }
    assert seen_replies[601] == {
        "title": "Sync",
        "text": "sync-text:<p>sync</p>",
        "markdown": "# <p>sync</p>",
        "metadata": {"url": "https://example.test/sync"},
    }
    assert seen_replies[602] == {
        "status": 201,
        "headers": [{"name": "x-from", "value": "sync-fetch"}],
        "body": base64.b64encode(
            b"sync-fetched:POST:https://example.test/sync-data"
        ).decode("ascii"),
    }
    assert seen_replies[603] == {
        "value": "sync-secret:sync_token:r_sync_1:example.test"
    }
