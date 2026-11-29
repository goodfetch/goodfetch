"""The import cost of `goodfetch_collie_client` (ADR 0071; K09, P24).

A fresh interpreter imports the client package and prints every top-level
package outside the standard library that the import loaded; the snapshot
holds that counted set and confirms no Framework adapter, AI provider or
Playwright loads on import. `goodfetch_collie`'s twin lives in Collie's
`test_collie_attached.py`.
"""

from __future__ import annotations

import json
import subprocess
import sys

import pytest
from inline_snapshot import snapshot

PROGRAM_DEADLINE_SECONDS = 60.0
"""How long the importing interpreter may take."""

FORBIDDEN_TOP_LEVEL_MODULES = frozenset(
    {
        "agno",
        "anthropic",
        "crewai",
        "google",
        "langchain",
        "langchain_core",
        "openai",
        "playwright",
        "pydantic_ai",
    }
)
"""Framework adapters, AI providers and Playwright must never load on import."""


@pytest.mark.covers("story:11-12", "story:11-248")
def test_client_import_loads_no_adapter_ai_provider_or_playwright() -> None:
    """Each non-stdlib package loaded by `import goodfetch_collie_client`.

    No adapter, AI provider or Playwright is among them. `sysconfig`'s data
    module, named after the platform, is the standard library's own.
    """
    loaded = subprocess.run(
        [
            sys.executable,
            "-c",
            "import json, sys\n"
            "before = set(sys.modules)\n"
            "import goodfetch_collie_client\n"
            "top = {name.partition('.')[0] for name in set(sys.modules) - before}\n"
            "print(json.dumps(sorted(\n"
            "    name for name in top - set(sys.stdlib_module_names)\n"
            "    if not name.startswith('_sysconfigdata_')\n"
            ")))\n",
        ],
        capture_output=True,
        timeout=PROGRAM_DEADLINE_SECONDS,
        check=True,
    )

    modules: list[str] = json.loads(loaded.stdout)
    forbidden = sorted(FORBIDDEN_TOP_LEVEL_MODULES & set(modules))
    assert not forbidden, f"forbidden modules loaded on import: {forbidden}"
    assert modules == snapshot(["goodfetch_collie_client"])
