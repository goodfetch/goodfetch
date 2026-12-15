"""Test engine cleanup in a fresh interpreter with an isolated temporary folder."""

from __future__ import annotations

import subprocess
import sys
from typing import TYPE_CHECKING

import pytest
from goodfetch_test_support import Product, Way

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_test_support import TestEnv


def _check_home_cleanup(
    test_env: TestEnv, script: str, *args: str, env: Mapping[str, str] | None = None
) -> None:
    """Keep the caller's home separate from the test engine homes we observe."""
    if env is None:
        env = test_env.env
    homes = test_env.folder / "engine-homes"
    homes.mkdir()
    marker = test_env.home / "keep"
    marker.write_bytes(b"untouched")
    before = set(test_env.home.iterdir())
    subprocess.run(
        [sys.executable, "-c", script, *args],
        cwd=test_env.folder,
        env={**env, "TMPDIR": str(homes)},
        check=True,
        timeout=30,
    )
    assert list(homes.iterdir()) == []
    assert set(test_env.home.iterdir()) == before
    assert marker.read_bytes() == b"untouched"


@pytest.mark.parametrize("way", list(Way), ids=lambda way: way.value)
def test_test_engine_removes_its_home_if_reading_the_environment_fails(
    way: Way, test_env: TestEnv
) -> None:
    """Even a failure while preparing options must release the temporary home."""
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
    _check_home_cleanup(test_env, script, way.value)


@pytest.mark.parametrize("product", list(Product), ids=str)
def test_cancelling_a_failed_test_engine_start_removes_the_home(
    product: Product, test_env: TestEnv
) -> None:
    """Cancellation at the first await after an options error must allow cleanup."""
    script = """
import asyncio, configparser, os, sys, tempfile
import pytest
from goodfetch_collie import testing as collie
from goodfetch_foxhound import testing as foxhound

assert os.path.samefile(tempfile.gettempdir(), os.environ["TMPDIR"])
kit = {"collie": collie, "foxhound": foxhound}[sys.argv[1]]
token = object()

class CancelOnRead(configparser.BasicInterpolation):
    def before_get(self, *args):
        asyncio.get_running_loop().call_soon(asyncio.current_task().cancel, token)
        return super().before_get(*args)

config = configparser.ConfigParser(interpolation=CancelOnRead())
config.read_dict({"env": {"GOODFETCH_HOME": "%(missing)s"}})

async def start():
    await kit.AsyncTestEngine.start(env=config["env"])

with pytest.raises(asyncio.CancelledError) as raised:
    asyncio.run(start())
assert raised.value.args == (token,)
assert isinstance(
    raised.value.__context__, configparser.InterpolationMissingOptionError
)
"""
    _check_home_cleanup(test_env, script, product.value)


@pytest.mark.parametrize("product", list(Product), ids=str)
@pytest.mark.parametrize(
    "cancel",
    [
        pytest.param("caller", id=pytest.HIDDEN_PARAM),
        pytest.param("shutdown", id="shutdown"),
        pytest.param("twice", id="cancel-during-cleanup"),
    ],
)
def test_cancelling_test_engine_start_during_home_creation_removes_the_home(
    product: Product, cancel: str, test_env: TestEnv
) -> None:
    """Reclaim the home even when asyncio shuts down every task at once."""
    script = """
import asyncio, os, sys, tempfile, threading
import anyio, pytest
from goodfetch_collie import testing as collie
from goodfetch_foxhound import testing as foxhound

assert os.path.samefile(tempfile.gettempdir(), os.environ["TMPDIR"])
kit = {"collie": collie, "foxhound": foxhound}[sys.argv[1]]
env = {"GOODFETCH_HOME": os.environ["GOODFETCH_HOME"]}
shutdown = sys.argv[2] == "shutdown"
twice = sys.argv[2] == "twice"
release = threading.Event()
workers = []

async def start():
    async with kit.AsyncTestEngine.start(env=env):
        pytest.fail("The engine started despite cancellation")

async def main():
    loop = asyncio.get_running_loop()
    entered = asyncio.Event()
    token = object()
    task = asyncio.create_task(start())
    repeated = []

    def cancel_again():
        repeated.append(task.cancel(object()))

    def cancel(event, args):
        if event == "tempfile.mkdtemp":
            workers.append(threading.current_thread())
            if shutdown:
                loop.call_soon_threadsafe(entered.set)
                release.wait()
            else:
                anyio.from_thread.run_sync(task.cancel, token)
        if twice and event == "shutil.rmtree":
            assert threading.current_thread() is not threading.main_thread()
            loop.call_soon_threadsafe(cancel_again)

    sys.addaudithook(cancel)
    if shutdown:
        await entered.wait()
        # asyncio.run stops the loop when main returns and cancels all tasks
        # before running callbacks queued from main's completion callbacks.
        asyncio.current_task().add_done_callback(lambda _: loop.call_soon(release.set))
    else:
        with pytest.raises(asyncio.CancelledError) as raised:
            await task
        if twice:
            assert repeated == [True]
        assert raised.value.args == (token,)
    return task

task = asyncio.run(main())
assert task.cancelled()
# A worker abandoned by the cancelled task could still be making the directory.
worker, = workers
worker.join()
"""
    _check_home_cleanup(test_env, script, product.value, cancel)


@pytest.mark.parametrize("product", list(Product), ids=str)
def test_test_engine_close_propagates_cancellation_in_another_tasks_error_handler(
    product: Product, test_env: TestEnv, env: Mapping[str, str]
) -> None:
    """The closing task can be cancelled while handling another task's cancellation."""
    script = """
import asyncio, os, sys, tempfile, threading
import pytest
from goodfetch_collie import testing as collie
from goodfetch_foxhound import testing as foxhound

assert os.path.samefile(tempfile.gettempdir(), os.environ["TMPDIR"])
kit = {"collie": collie, "foxhound": foxhound}[sys.argv[1]]
token = object()
requests = []

async def close():
    engine = await kit.AsyncTestEngine.start(env=os.environ)
    home = engine.connection.engine.home
    loop = asyncio.get_running_loop()
    owner = asyncio.current_task()

    def cancel():
        requests.append(owner.cancel(token))

    def observe(event, args):
        if event == "shutil.rmtree" and args[0] == home:
            assert threading.current_thread() is not threading.main_thread()
            loop.call_soon_threadsafe(cancel)

    sys.addaudithook(observe)
    other = asyncio.create_task(asyncio.Event().wait())
    other.cancel()
    try:
        await other
    except asyncio.CancelledError:
        assert other.cancelled() and owner.cancelling() == 0
        await engine.close()

with pytest.raises(asyncio.CancelledError) as raised:
    asyncio.run(close())
assert requests == [True]
assert raised.value.args == (token,)
"""
    _check_home_cleanup(test_env, script, product.value, env=env)
