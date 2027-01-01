"""Run real local crawls and leave a profile the controller cannot remove."""

import json
import runpy
import signal
import sys
import tempfile
from pathlib import Path


def _emit(frame: dict[str, object]) -> None:
    sys.stdout.write(json.dumps(frame) + "\n")
    sys.stdout.flush()


adapter = sys.argv.pop(1)
interrupt = sys.argv.pop(1)
scratch = Path(tempfile.gettempdir())
if scratch.parent != Path(__file__).parent / "tmp":
    raise RuntimeError("expected private scratch")
profile = scratch / "locked-profile"
profile.mkdir()
(profile / "Preferences").write_text("{}", encoding="utf-8")
profile.chmod(0o500)

if interrupt == "startup":
    sys.stderr.write("startup failed before ready\n")
    raise SystemExit(25)

if "--warm" not in sys.argv:
    runpy.run_path(adapter, run_name="__main__")
else:
    _emit({"type": "ready", "protocol": 1})
    for ordinal, line in enumerate(sys.stdin, start=1):
        job = json.loads(line)
        if job["type"] == "quit":
            break
        spec = scratch / f"spec-{ordinal}.json"
        output = scratch / f"result-{ordinal}.json"
        spec.write_text(json.dumps(job["spec"]), encoding="utf-8")
        sys.argv = [adapter, "--spec", str(spec), "--out", str(output)]
        try:
            runpy.run_path(adapter, run_name="__main__")
        except SystemExit as result:
            if result.code != 0:
                raise
        reply = json.loads(output.read_text(encoding="utf-8"))
        if str(ordinal) == interrupt:
            # Leave the completed result unsent until the real deadline expires.
            signal.pause()
        _emit({"type": "done", "id": job["id"], "result": reply})
