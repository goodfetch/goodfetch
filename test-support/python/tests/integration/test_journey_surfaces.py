"""Integration tests for Python Journey surface helpers (ADR 0070, #1549).

Covers `adapter-langchain-python` (`run_python_adapter_journey`) and
`integration-airbyte` (`run_airbyte_integration_journey`) against the real
Collie executable and Daemon HTTP listener.
"""

from __future__ import annotations

import os
from typing import TYPE_CHECKING

import anyio
from goodfetch_test_support import (
    WORKSPACE,
    run_airbyte_integration_journey,
    run_python_adapter_journey,
    start_journey_run,
)

if TYPE_CHECKING:
    from pathlib import Path


def _write_fixture_journey(tmp_path: Path, surface: str) -> Path:
    path = tmp_path / "J-965.toml"
    path.write_text(
        f"""id = "J-965"
title = "Inspect Python surface runner without a Proving ground"
goal = "A person drives a Python Journey surface helper against Collie."
area = 3
product = "collie"
status = "active"
covers = []

[surfaces]
{surface} = "M4"

[[steps]]
text = "Connect the surface runner to the Product's artifact"

[[expect]]
text = "The runner reports the Product's capabilities"
""",
        encoding="utf-8",
    )
    return path


def test_python_adapter_journey_helper_prepares_isolated_home(tmp_path: Path) -> None:
    """`run_python_adapter_journey` configures the isolated home for Collie."""
    journey_file = _write_fixture_journey(tmp_path, "adapter-langchain-python")

    async def body() -> None:
        with start_journey_run(
            journey_file,
            "adapter-langchain-python",
            test_name="test_python_adapter_journey_helper_prepares_isolated_home",
            environ=os.environ,
        ) as run:
            version_out = ""

            async def driver(ctx: object) -> None:
                nonlocal version_out
                from goodfetch_test_support import PythonAdapterJourneyContext

                assert isinstance(ctx, PythonAdapterJourneyContext)
                assert ctx.env["GOODFETCH_HOME"] == str(run.test_env.home)
                assert ctx.engine == run.engine

                async def connect_step() -> None:
                    nonlocal version_out
                    proc = run.command(["--version"])
                    stdout, _ = proc.communicate()
                    assert proc.returncode == 0
                    version_out = stdout.decode("utf-8").strip()

                await run.step(
                    "Connect the surface runner to the Product's artifact", connect_step
                )

                async def check_step() -> None:
                    assert version_out.startswith("goodfetch-collie ")

                await run.check(
                    "The runner reports the Product's capabilities", check_step
                )

            await run_python_adapter_journey(run, driver)
            finished = run.finish()
            finished.assert_proved()

    anyio.run(body, backend="asyncio")
    assert WORKSPACE.is_dir()


def test_airbyte_integration_journey_helper_drives_real_daemon_http_listener(
    tmp_path: Path,
) -> None:
    """`run_airbyte_integration_journey` calls the real Daemon HTTP listener."""
    journey_file = _write_fixture_journey(tmp_path, "integration-airbyte")

    async def body() -> None:
        with start_journey_run(
            journey_file,
            "integration-airbyte",
            test_name="test_airbyte_integration_journey_helper_drives_real_daemon_http_listener",
            environ=os.environ,
        ) as run:
            reported_product = ""

            async def driver(ctx: object) -> None:
                nonlocal reported_product
                from goodfetch_test_support import AirbyteIntegrationJourneyContext

                assert isinstance(ctx, AirbyteIntegrationJourneyContext)
                assert ctx.http_url.startswith("http://127.0.0.1:")
                assert ctx.http_token == ctx.daemon.http_token

                async def connect_step() -> None:
                    nonlocal reported_product
                    status = ctx.rpc("daemon.status")
                    reported_product = str(status.get("product", ""))

                await run.step(
                    "Connect the surface runner to the Product's artifact", connect_step
                )

                async def check_step() -> None:
                    assert reported_product == "collie"

                await run.check(
                    "The runner reports the Product's capabilities", check_step
                )

            await run_airbyte_integration_journey(run, driver)
            finished = run.finish()
            finished.assert_proved()

    anyio.run(body, backend="asyncio")
