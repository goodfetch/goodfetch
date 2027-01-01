"""Run the standard Python scaffold, then exercise the warm quit boundary."""

import runpy
import signal
import subprocess
import sys
from itertools import count
from pathlib import Path
from typing import Any

adapter = sys.argv.pop(1)
shutdown = sys.argv.pop(1)
warm = "--warm" in sys.argv
with Path(__file__).with_name("starts").open("a", encoding="utf-8") as starts:
    starts.write("warm\n" if warm else "cold\n")

if warm and shutdown in {"child", "error_with_child"}:
    # Start before the first reply. The development launcher can then record
    # the live member before quit, even without a delegated Linux cgroup.
    wait = "import signal; signal.alarm(20); signal.pause()"
    child = subprocess.Popen(
        [sys.executable, "-I", "-S", "-c", wait],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )

if not warm:
    runpy.run_path(adapter, run_name="__main__")

scaffold = runpy.run_path(adapter)
dispatches = count(1)


def _reply(spec: dict[str, Any]) -> dict[str, Any]:
    delivered: dict[str, Any] = scaffold["_run_trial"](spec)
    ordinal = next(dispatches)
    if shutdown == "missing" and ordinal == 1:
        raise SystemExit(0)
    if shutdown == "malformed" and ordinal == 2:
        sys.stdout.write("invalid result\n")
        sys.stdout.flush()
        raise SystemExit(0)
    if shutdown == "negative" and ordinal == 1:
        delivered.update(ok=False, error="driver declined the completed work")
    return delivered


def _quit_driver() -> None:
    if shutdown == "ignore":
        signal.alarm(20)
        signal.pause()
    if shutdown in {"error", "error_with_child"}:
        raise SystemExit(25)


raise SystemExit(scaffold["rt"].run_sync_warm_loop(_reply, on_before_quit=_quit_driver))
