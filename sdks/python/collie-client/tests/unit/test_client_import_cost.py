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


def test_runtime_modules_do_not_eagerly_import_generated_models() -> None:
    """Importing every client runtime module defers `generated.models`."""
    script = """
import importlib, json, pathlib, sys
import goodfetch_collie_client

pkg_dir = pathlib.Path(goodfetch_collie_client.__file__).parent
module_names = []
for path in sorted(pkg_dir.rglob("*.py")):
    rel = path.relative_to(pkg_dir)
    if rel == pathlib.Path("generated/models.py"):
        continue
    if rel.name == "__init__.py":
        parts = rel.parts[:-1]
    else:
        parts = (*rel.parts[:-1], rel.stem)
    name = ".".join(("goodfetch_collie_client", *parts))
    module_names.append(name)

for name in module_names:
    importlib.import_module(name)

print(json.dumps({
    "imported_count": len(module_names),
    "models_loaded": "goodfetch_collie_client.generated.models" in sys.modules,
}))
"""
    proc = subprocess.run(
        [sys.executable, "-X", "importtime", "-c", script],
        capture_output=True,
        text=True,
        timeout=PROGRAM_DEADLINE_SECONDS,
        check=True,
    )
    payload = json.loads(proc.stdout)
    assert payload["imported_count"] >= 30
    assert payload["models_loaded"] is False, (
        "generated.models was eagerly loaded during runtime module imports"
    )
    assert "goodfetch_collie_client.generated.models" not in proc.stderr


def test_goodfetch_collie_import_and_connect_defer_generated_models() -> None:
    """`import goodfetch_collie` and `async_connect_over` defer `generated.models`."""
    script = """
import json, sys
import anyio
import goodfetch_collie
from goodfetch_collie.testing import async_connect_over
from goodfetch_collie_client.generated.connection import PROTOCOL_VERSION

async def run() -> dict[str, object]:
    c2e_send, c2e_recv = anyio.create_memory_object_stream[bytes](16)
    e2c_send, e2c_recv = anyio.create_memory_object_stream[bytes](16)

    class _MemStream(anyio.abc.ByteStream):
        def __init__(self, r, s):
            self._r, self._s = r, s
        async def receive(self, max_bytes: int = 65536) -> bytes:
            del max_bytes
            return await self._r.receive()
        async def send(self, item: bytes) -> None:
            await self._s.send(bytes(item))
        async def send_eof(self) -> None:
            await self._s.aclose()
        async def aclose(self) -> None:
            await self._r.aclose()
            await self._s.aclose()

    async def engine() -> None:
        async with e2c_send, c2e_recv:
            buf = b""
            while b"\\n" not in buf:
                buf += await c2e_recv.receive()
            msg = json.loads(buf.split(b"\\n", 1)[0])
            reply = {
                "jsonrpc": "2.0",
                "id": msg["id"],
                "result": {
                    "protocol_version": PROTOCOL_VERSION,
                    "product": "collie",
                    "product_version": "0.0.0",
                },
            }
            await e2c_send.send((json.dumps(reply) + "\\n").encode())
            # Wait for client to close its side (EOF) so close() completes cleanly.
            while True:
                try:
                    await c2e_recv.receive()
                except anyio.EndOfStream:
                    break

    after_import = "goodfetch_collie_client.generated.models" in sys.modules
    async with anyio.create_task_group() as tg:
        tg.start_soon(engine)
        async with async_connect_over(_MemStream(e2c_recv, c2e_send)) as collie:
            product = str(collie.engine.product)
            after_connect = "goodfetch_collie_client.generated.models" in sys.modules
    return {
        "after_import": after_import,
        "after_connect": after_connect,
        "product": product,
    }

result = anyio.run(run)

# Lazy attribute resolution on demand still preserves runtime API.
from goodfetch_collie_client.generated.events import EVENTS
run_report = goodfetch_collie.RunReport
run_progress = EVENTS["run.progress"]
try:
    getattr(goodfetch_collie, "DefinitelyNotARealExport")
    missing_raised = False
except AttributeError:
    missing_raised = True

result["lazy_run_report"] = run_report.__name__
result["lazy_run_progress"] = run_progress.__name__
result["missing_raised"] = missing_raised
result["models_loaded_after_access"] = (
    "goodfetch_collie_client.generated.models" in sys.modules
)
print(json.dumps(result))
"""
    proc = subprocess.run(
        [sys.executable, "-X", "importtime", "-c", script],
        capture_output=True,
        text=True,
        timeout=PROGRAM_DEADLINE_SECONDS,
        check=True,
    )
    payload = json.loads(proc.stdout)
    assert payload == {
        "after_import": False,
        "after_connect": False,
        "product": "collie",
        "lazy_run_report": "RunReport",
        "lazy_run_progress": "RunProgress",
        "missing_raised": True,
        "models_loaded_after_access": True,
    }
