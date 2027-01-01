#!/usr/bin/env python3
"""Replay one attached or handled session and record every request for the test."""

import fcntl
import json
import os
import signal
import socket
import sys
import time
from pathlib import Path
from types import FrameType

root = Path(__file__).parent
script, quit_code = json.loads((root / "session.json").read_text(encoding="utf-8"))


def safety_exit(_signum: int, _frame: FrameType | None) -> None:
    """Release a stuck fixture and expose the missed deadline to its test."""
    (root / "escaped").touch()
    sys.exit(0)


def finish() -> None:
    """Hold the close marker until the worker has been stopped."""
    with (root / "closed").open("x", encoding="utf-8") as marker:
        fcntl.flock(marker, fcntl.LOCK_EX)
        marker.write(str(quit_code))
        marker.flush()
        if (root / "hold-stderr").exists():
            with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as channel:
                channel.bind(str(root / "writer"))
                channel.settimeout(10)
                channel.sendto(
                    os.getpid().to_bytes(4, "big"), str(root / "hold-stderr")
                )
                if channel.recv(2) != b"ok":
                    raise RuntimeError("stderr not held by test")
            sys.stderr.write("discarded-prefix" + "x" * 8192)
        if quit_code:
            sys.stderr.write("late-failure\n")
        hold = root / "hold"
        if hold.exists():
            signal.signal(signal.SIGALRM, safety_exit)
            signal.setitimer(
                signal.ITIMER_REAL, float(hold.read_text(encoding="utf-8"))
            )
            signal.pause()
    sys.exit(quit_code)


if (root / "record-args").exists():
    (root / "client-args.json").write_text(json.dumps(sys.argv[1:]), encoding="utf-8")

if "--url" in sys.argv:
    [(command, payload)] = script
    if command != "read":
        raise RuntimeError("expected a handled trial")
    line = json.dumps(payload)
    if (root / "slow").exists():
        # Active work can legitimately take longer than the shutdown grace.
        sys.stdout.write(line[:6])
        sys.stdout.flush()
        time.sleep(2.5)
        line = line[6:]
    sys.stdout.write(line + "\n")
    sys.stdout.flush()
    if (root / "observe-delivery").exists():
        # The controller's verified result must be visible while we still own
        # the worker. A partial write will fail decoding in the parent test.
        signal.signal(signal.SIGALRM, safety_exit)
        signal.alarm(12)
        published = Path(os.environ["TMPDIR"]) / "out.json"
        while not published.exists():
            time.sleep(0.01)
        (root / "observed.json").write_bytes(published.read_bytes())
        signal.alarm(0)
    finish()

# Opening once prevents a replacement child from replaying the warmup.
with (root / "requests.ndjson").open("x", encoding="utf-8") as trace:
    for method, response in script:
        request = json.loads(input())
        print(json.dumps(request), file=trace, flush=True)
        if response is None:
            sys.exit(22)
        if isinstance(response, str):
            sys.stdout.write(response)
            sys.exit(22)
        if response.pop("oversized", False):
            # Valid JSON whitespace tests the frame boundary independently of syntax.
            for _ in range(1024):
                sys.stdout.write(" " * 65536)
        if method != "read":
            response.update(jsonrpc="2.0", id=request["id"])
        sys.stdout.write(json.dumps(response) + "\n")
        sys.stdout.flush()

    ending = sys.stdin.readline()
    if script[-1][0] == "read":
        if json.loads(ending) != {"type": "quit"}:
            raise RuntimeError("expected quit")
    elif ending:
        raise RuntimeError("expected EOF")
    finish()
