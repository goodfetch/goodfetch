"""Surface helpers for Python Journey variants (ADRs 0063, 0070; ticket #1549).

`xtask journeys select` routes `adapter-langchain-python`, `adapter-llamaindex`,
and `integration-airbyte` to `Runner::Pytest` (ADR 0070). These helpers
prepare the Journey's isolated home and Proving ground configuration for
Python framework adapter loops (`BindToolsChatModel` + Attached engine) and
drive the Airbyte Integration against the Journey's real Daemon HTTP listener.
"""

from __future__ import annotations

import json
import urllib.error
import urllib.request
from dataclasses import dataclass
from typing import TYPE_CHECKING, TypeVar, cast

from goodfetch_test_support.daemon import Daemon, DaemonNotRequested

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Mapping
    from pathlib import Path

    from goodfetch_test_support.journey import JourneyRun
    from goodfetch_test_support.proving_ground import ProvingGround

_T = TypeVar("_T")


class IntegrationRpcError(RuntimeError):
    """Raised when a Daemon HTTP JSON-RPC call in an Integration Journey fails."""


def configure_journey_proving_ground_access(run: JourneyRun) -> None:
    """Write `0.0/configuration.toml` in the Journey home for Proving ground access."""
    pg = run.proving_ground
    if pg is None:
        return
    config_dir = run.test_env.home / "0.0"
    config_dir.mkdir(parents=True, exist_ok=True)
    ranges = ", ".join(json.dumps(host) for host in pg.resolve)
    lines = [
        'version = "0.1"',
        "",
        "[settings.egress]",
        f"private_ranges = [{ranges}]",
        "",
        "[settings.network.resolve]",
    ]
    for host, addr in pg.resolve.items():
        lines.append(f"{json.dumps(host)} = [{json.dumps(addr)}]")
    lines.append("")
    (config_dir / "configuration.toml").write_text("\n".join(lines), encoding="utf-8")


def _clean_journey_env(run: JourneyRun) -> dict[str, str]:
    env = {
        k: v
        for k, v in run.test_env.env.items()
        if not k.startswith("GOODFETCH_") or k == "GOODFETCH_HOME"
    }
    env["GOODFETCH_HOME"] = str(run.test_env.home)
    env[run.product.engine_path_variable] = str(run.engine)
    return env


@dataclass(frozen=True)
class PythonAdapterJourneyContext:
    """Context passed to a Python Framework adapter Journey variant."""

    run: JourneyRun
    env: Mapping[str, str]
    engine: Path
    proving_ground: ProvingGround | None


async def run_python_adapter_journey(
    run: JourneyRun,
    driver: Callable[[PythonAdapterJourneyContext], Awaitable[_T]],
) -> _T:
    """Run a Python Framework adapter Journey in its isolated home."""
    configure_journey_proving_ground_access(run)
    ctx = PythonAdapterJourneyContext(
        run=run,
        env=_clean_journey_env(run),
        engine=run.engine,
        proving_ground=run.proving_ground,
    )
    return await driver(ctx)


@dataclass(frozen=True)
class AirbyteIntegrationJourneyContext:
    """Context passed to an `integration-airbyte` Journey with a real Daemon HTTP."""

    run: JourneyRun
    env: Mapping[str, str]
    daemon: Daemon
    http_url: str
    http_token: str

    def rpc(
        self, method: str, params: Mapping[str, object] | None = None
    ) -> dict[str, object]:
        """Send one JSON-RPC 2.0 request to the Daemon HTTP listener."""
        body = json.dumps(
            {"jsonrpc": "2.0", "id": 1, "method": method, "params": dict(params or {})}
        ).encode("utf-8")
        request = urllib.request.Request(
            f"{self.http_url}/v1/rpc",
            data=body,
            headers={
                "Content-Type": "application/json",
                "Accept": "application/json",
                "Goodfetch-Protocol": "0.1",
                "Goodfetch-Product": self.run.product.value,
                "Goodfetch-Form": "catalog",
                "Authorization": f"Bearer {self.http_token}",
            },
            method="POST",
        )
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                raw = response.read().decode("utf-8")
        except urllib.error.HTTPError as exc:
            detail = exc.read().decode("utf-8", errors="replace")
            msg = f"Daemon HTTP RPC `{method}` failed ({exc.code}): {detail}"
            raise IntegrationRpcError(msg) from exc
        except urllib.error.URLError as exc:
            msg = f"Daemon HTTP RPC `{method}` transport error: {exc}"
            raise IntegrationRpcError(msg) from exc
        parsed: object = json.loads(raw)
        if not isinstance(parsed, dict):
            msg = f"Daemon HTTP RPC `{method}` returned non-object JSON: {raw}"
            raise IntegrationRpcError(msg)
        obj = cast("dict[str, object]", parsed)
        if "error" in obj:
            msg = f"Daemon HTTP RPC `{method}` returned error: {obj['error']!r}"
            raise IntegrationRpcError(msg)
        result = obj.get("result")
        if not isinstance(result, dict):
            msg = f"Daemon HTTP RPC `{method}` missing result object: {raw}"
            raise IntegrationRpcError(msg)
        return cast("dict[str, object]", result)


async def run_airbyte_integration_journey(
    run: JourneyRun,
    driver: Callable[[AirbyteIntegrationJourneyContext], Awaitable[_T]],
) -> _T:
    """Run an `integration-airbyte` Journey against the real Daemon HTTP listener."""
    configure_journey_proving_ground_access(run)
    daemon = run.daemon
    if daemon is None or daemon.http is None or daemon.http_token is None:
        msg = (
            f"Integration Journey {run.id}@{run.surface} requires a started Daemon "
            "with an HTTP listener"
        )
        raise DaemonNotRequested(msg)
    ctx = AirbyteIntegrationJourneyContext(
        run=run,
        env=_clean_journey_env(run),
        daemon=daemon,
        http_url=daemon.http,
        http_token=daemon.http_token,
    )
    return await driver(ctx)
