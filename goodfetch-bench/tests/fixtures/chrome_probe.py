#!/usr/bin/env python3
"""Record each probe and optionally swap the executable without changing its version."""

import os
import sys
from pathlib import Path

executable = Path(sys.argv[0])
with Path(os.environ["PROBE_LOG"]).open("a", encoding="utf-8") as log:
    print(sys.argv[1], file=log)
replacement = executable.with_suffix(".next")
if replacement.is_file():
    replacement.replace(executable)
sys.stdout.write(os.environ["PROBE_VERSION"] + "\n")
