"""Shared Unix fork helper for pre-fork SDK tests (ADRs 0062, 0078)."""

from __future__ import annotations

import json
import os
import select
import signal
import warnings
from typing import TYPE_CHECKING, cast

if TYPE_CHECKING:
    from collections.abc import Callable

FORK_DEADLINE_SECONDS = 60.0
"""How long a forked child process may take before being killed."""

FORK_FIX = "connect in the child process"
"""What `connection_forked`'s fix says to do, in its own words."""


def run_in_forked_child(
    work: Callable[[], dict[str, object]],
    *,
    deadline_seconds: float = FORK_DEADLINE_SECONDS,
) -> dict[str, object]:
    """Runs `work` in a child created by `fork` and returns its JSON report.

    The child writes its report as JSON to a pipe and ends with `os._exit`,
    so nothing of the parent's runs again in it; a child silent past
    `deadline_seconds` is killed and raises `TimeoutError`.
    """
    reading, writing = os.pipe()
    with warnings.catch_warnings():
        # Python warns that forking a threaded process may deadlock the
        # child: here the child is the subject.
        warnings.simplefilter("ignore", DeprecationWarning)
        pid = os.fork()
    if pid == 0:
        os.close(reading)
        try:
            report: object = work()
        except BaseException as error:
            report = {"child_failed": repr(error)}
        os.write(writing, json.dumps(report).encode("utf-8"))
        os._exit(0)
    os.close(writing)
    data = b""
    try:
        while True:
            ready, _, _ = select.select([reading], [], [], deadline_seconds)
            if not ready:
                os.kill(pid, signal.SIGKILL)
                message = "the forked child reported nothing within its deadline"
                raise TimeoutError(message)
            chunk = os.read(reading, 65536)
            if not chunk:
                break
            data += chunk
    finally:
        os.close(reading)
        os.waitpid(pid, 0)
    return cast("dict[str, object]", json.loads(data.decode("utf-8")))
