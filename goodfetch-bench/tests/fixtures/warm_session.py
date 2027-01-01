#!/usr/bin/env python3
"""Replay one attached or handled session and record every request for the test."""

import json
import sys
from pathlib import Path

root = Path(__file__).parent
script, quit_code = json.loads((root / "session.json").read_text(encoding="utf-8"))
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
    (root / "closed").write_text(str(quit_code), encoding="utf-8")
    if quit_code:
        sys.stderr.write("late-failure\n")
    sys.exit(quit_code)
