"""Test engine startup in a fresh interpreter with an isolated temporary folder."""

from __future__ import annotations

import subprocess
import sys
from typing import TYPE_CHECKING

import pytest
from goodfetch_test_support import Product, Way

if TYPE_CHECKING:
    from goodfetch_test_support import TestEnv


def _check_start_failure(test_env: TestEnv, script: str, *args: str) -> None:
    """Keep the caller's home separate from the test engine homes we observe."""
    homes = test_env.folder / "engine-homes"
    homes.mkdir()
    marker = test_env.home / "keep"
    marker.write_bytes(b"untouched")
    before = set(test_env.home.iterdir())
    subprocess.run(
        [sys.executable, "-c", script, *args],
        cwd=test_env.folder,
        env={**test_env.env, "TMPDIR": str(homes)},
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
    _check_start_failure(test_env, script, way.value)


@pytest.mark.parametrize("product", list(Product), ids=str)
def test_cancelling_test_engine_start_during_home_creation_removes_the_home(
    product: Product, test_env: TestEnv
) -> None:
    """Cancellation during directory creation preserves the caller's token."""
    script = """
import asyncio, os, sys, tempfile, threading
import anyio, pytest
from goodfetch_collie import testing as collie
from goodfetch_foxhound import testing as foxhound

assert os.path.samefile(tempfile.gettempdir(), os.environ["TMPDIR"])
kit = {"collie": collie, "foxhound": foxhound}[sys.argv[1]]
env = {"GOODFETCH_HOME": os.environ["GOODFETCH_HOME"]}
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
        async with kit.AsyncTestEngine.start(env=env):
            pytest.fail("The engine started despite cancellation")
    assert raised.value.args == (token,)

asyncio.run(start())
# A worker abandoned by the cancelled task could still be making the directory.
worker, = workers
worker.join()
"""
    _check_start_failure(test_env, script, product.value)
