"""End-to-end integration tests for `lend_to_playwright` and `lend_to_browser_use`.

Runs pinned Playwright (sync + async) and pinned Browser Use (`BrowserSession`)
inside `lending-libraries`'s isolated uv environment against a real
`goodfetch-collie` engine, real Chromium, and the local Proving ground
(ADRs 0089, 0099; issue #1326), and verifies strict `pyright` and `mypy` type
checks against those real library packages.
"""

from __future__ import annotations

import json
import os
import subprocess
from pathlib import Path
from types import MappingProxyType
from typing import TYPE_CHECKING, Any, Final

import pytest

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_test_support import ProvingGround

LENDING_ENV_DIR: Final[Path] = Path(__file__).resolve().parent / "lending-libraries"
RUNNER_PATH: Final[Path] = LENDING_ENV_DIR / "_runner.py"

THIRD_PARTY_TELEMETRY_OPT_OUT_ENV: Final[Mapping[str, str]] = MappingProxyType(
    {
        "ANONYMIZED_TELEMETRY": "false",
        "BROWSER_USE_SETUP_LOGGING": "false",
        "DO_NOT_TRACK": "1",
        "OTEL_SDK_DISABLED": "true",
        "POSTHOG_DISABLED": "1",
        "PYRIGHT_PYTHON_IGNORE_WARNINGS": "1",
    }
)

pytestmark = pytest.mark.xdist_group("lending-libraries")


@pytest.fixture
def proving_ground_seed() -> int:
    """The Proving ground's own seed for lending helper integration tests."""
    return 1326


@pytest.fixture
def with_browser() -> bool:
    """Opens pages on the test home's Browser cache."""
    return True


def _isolated_uv_env() -> dict[str, str]:
    env = dict(os.environ)
    env.update(THIRD_PARTY_TELEMETRY_OPT_OUT_ENV)
    env.pop("VIRTUAL_ENV", None)
    env.pop("PYTHON_GIL", None)
    env.pop("UV_PYTHON", None)
    return env


def _run_lending_scenario(
    command: str,
    *,
    collie_env: Mapping[str, str],
    form_url: str,
    status_url: str,
) -> dict[str, Any]:
    cmd = [
        "uv",
        "run",
        "--frozen",
        "--offline",
        "--directory",
        str(LENDING_ENV_DIR),
        "python",
        str(RUNNER_PATH),
        command,
    ]
    payload = {
        "env": dict(collie_env),
        "form_url": form_url,
        "status_url": status_url,
    }
    completed = subprocess.run(
        cmd,
        input=json.dumps(payload),
        capture_output=True,
        text=True,
        timeout=120,
        env=_isolated_uv_env(),
        check=False,
    )
    assert completed.returncode == 0, (
        f"lending runner `{command}` failed (exit {completed.returncode}):\n"
        f"stdout:\n{completed.stdout}\nstderr:\n{completed.stderr}"
    )
    lines = [line for line in completed.stdout.splitlines() if line.strip()]
    assert lines, f"lending runner `{command}` returned empty stdout"
    result: dict[str, Any] = json.loads(lines[-1])
    assert result["ok"] is True
    return result


@pytest.mark.covers("story:11-140")
def test_sync_playwright_drives_lent_proving_ground_page_and_leaves_browser_open(
    env: Mapping[str, str],
    proving_ground: ProvingGround,
) -> None:
    """Sync `lend_to_playwright` drives a lent page and ends attach on close."""
    form_url = proving_ground.start_url("actionability/20")
    status_url = proving_ground.start_url("statuses/1")

    result = _run_lending_scenario(
        "sync-playwright",
        collie_env=env,
        form_url=form_url,
        status_url=status_url,
    )

    assert result["collie_read_1"] == "SyncPlaywright"
    assert result["collie_read_2"] == "SyncPlaywrightScoped"
    assert result["reserved_code"] == "session_reserved"


@pytest.mark.covers("story:11-140")
def test_async_playwright_drives_lent_proving_ground_page_and_leaves_browser_open(
    env: Mapping[str, str],
    proving_ground: ProvingGround,
) -> None:
    """Async `lend_to_playwright` drives a lent page and ends attach on close."""
    form_url = proving_ground.start_url("actionability/20")
    status_url = proving_ground.start_url("statuses/1")

    result = _run_lending_scenario(
        "async-playwright",
        collie_env=env,
        form_url=form_url,
        status_url=status_url,
    )

    assert result["collie_read_1"] == "AsyncPlaywright"
    assert result["collie_read_2"] == "AsyncPlaywrightScoped"
    assert result["reserved_code"] == "session_reserved"


@pytest.mark.covers("story:11-140")
def test_browser_use_drives_lent_proving_ground_page_with_empty_permissions(
    env: Mapping[str, str],
    proving_ground: ProvingGround,
) -> None:
    """Async `lend_to_browser_use` connects with `permissions=[]` and ends attach."""
    form_url = proving_ground.start_url("actionability/20")
    status_url = proving_ground.start_url("statuses/1")

    result = _run_lending_scenario(
        "browser-use",
        collie_env=env,
        form_url=form_url,
        status_url=status_url,
    )

    assert result["permissions"] == []
    assert result["collie_read"] == "BrowserUseLent"
    assert result["reserved_code"] == "session_reserved"


@pytest.mark.covers("story:11-140")
def test_lending_helpers_real_library_types_pass_pyright_and_mypy() -> None:
    """Real Playwright & Browser Use types pass strict pyright and mypy checks."""
    child_env = _isolated_uv_env()

    pyright_proc = subprocess.run(
        [
            "uv",
            "run",
            "--frozen",
            "--offline",
            "--directory",
            str(LENDING_ENV_DIR),
            "pyright",
            "--outputjson",
        ],
        capture_output=True,
        text=True,
        timeout=90,
        env=child_env,
        check=False,
    )
    assert pyright_proc.returncode == 0, (
        f"isolated pyright failed (exit {pyright_proc.returncode}):\n"
        f"stdout:\n{pyright_proc.stdout}\nstderr:\n{pyright_proc.stderr}"
    )
    report = json.loads(pyright_proc.stdout)
    assert report["summary"]["filesAnalyzed"] >= 2
    assert report["summary"]["errorCount"] == 0

    mypy_proc = subprocess.run(
        [
            "uv",
            "run",
            "--frozen",
            "--offline",
            "--directory",
            str(LENDING_ENV_DIR),
            "mypy",
            "lending_real_types.py",
        ],
        capture_output=True,
        text=True,
        timeout=90,
        env=child_env,
        check=False,
    )
    assert mypy_proc.returncode == 0, (
        f"isolated mypy failed (exit {mypy_proc.returncode}):\n"
        f"stdout:\n{mypy_proc.stdout}\nstderr:\n{mypy_proc.stderr}"
    )
