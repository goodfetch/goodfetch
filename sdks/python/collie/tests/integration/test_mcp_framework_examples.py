"""Model-free docs example tests for MCP-only frameworks (ADRs 0011, 0070; issue 1384).

Verifies `docs/mcp-frameworks.md` names Collie's install line, names the
`browser` MCP profile, and provides valid model-free examples for the OpenAI
Agents SDK, Pydantic AI, CrewAI, Google ADK, LlamaIndex, and Strands. Executes
each extracted framework example directly against the real `goodfetch-collie`
binary (connect, list tools, call `run_start`) without any model key.
"""

from __future__ import annotations

import ast
import os
import re
import subprocess
import sys
from pathlib import Path
from types import MappingProxyType
from typing import TYPE_CHECKING, Final

import pytest
from goodfetch_test_support import Tool

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_test_support import TestEnv

REPO_ROOT = Path(__file__).resolve().parents[5]
DOC_PAGE = REPO_ROOT / "docs" / "mcp-frameworks.md"
GOOGLE_ADK_DIR = Path(__file__).resolve().parent / "google-adk"
MCP_FRAMEWORKS_DIR = Path(__file__).resolve().parent / "mcp-frameworks"

# Third-party test-framework telemetry/analytics opt-outs (ADR 0043).
# Goodfetch's own products never emit telemetry; these suppress phone-home
# requests from third-party frameworks exercised here (notably CrewAI's
# import-time Scarf beacon to `api.scarf.sh` and OTLP exporter to
# `telemetry.crewai.com`, ChromaDB/PostHog, OpenAI Agents tracing, HuggingFace
# Hub telemetry, LlamaIndex, and LangChain/LangSmith tracing).
THIRD_PARTY_TELEMETRY_OPT_OUT_ENV: Final[Mapping[str, str]] = MappingProxyType(
    {
        "ANONYMIZED_TELEMETRY": "false",
        "CHROMA_ANONYMIZED_TELEMETRY": "false",
        "CREWAI_DISABLE_TELEMETRY": "true",
        "CREWAI_DISABLE_TRACKING": "true",
        "CREWAI_TESTING": "true",
        "CREWAI_TRACING_ENABLED": "false",
        "DO_NOT_TRACK": "1",
        "HF_HUB_DISABLE_TELEMETRY": "1",
        "HF_HUB_OFFLINE": "1",
        "LANGCHAIN_TRACING_V2": "false",
        "LANGSMITH_TRACING": "false",
        "LLAMA_INDEX_DO_NOT_TRACK": "1",
        "OPENAI_AGENTS_DISABLE_TRACING": "1",
        "OTEL_SDK_DISABLED": "true",
        "POSTHOG_DISABLED": "1",
        "SCARF_NO_ANALYTICS": "true",
    }
)

EXPECTED_FRAMEWORKS: tuple[tuple[str, str], ...] = (
    ("OpenAI Agents SDK", "MCPServerStdio"),
    ("Pydantic AI", "MCPToolset"),
    ("CrewAI", "MCPServerAdapter"),
    ("Google ADK", "MCPToolset"),
    ("LlamaIndex", "BasicMCPClient"),
    ("Strands", "MCPClient"),
)

_SECTION_RE = re.compile(
    r"^## (?P<title>.+?)\n(?P<body>.*?)(?=^## |\Z)",
    re.MULTILINE | re.DOTALL,
)
_PYTHON_BLOCK_RE = re.compile(r"```python(?:[^\n]*)\n(?P<code>.*?)\n```", re.DOTALL)


def _extract_framework_examples() -> dict[str, str]:
    text = DOC_PAGE.read_text(encoding="utf-8")
    examples: dict[str, str] = {}
    for match in _SECTION_RE.finditer(text):
        title = match.group("title").strip()
        block = _PYTHON_BLOCK_RE.search(match.group("body"))
        if block is not None:
            examples[title] = block.group("code")
    return examples


@pytest.mark.covers("story:11-247")
def test_mcp_frameworks_doc_page_has_profile_install_line_and_all_six_examples() -> (
    None
):
    """The docs page names the install line, profile, and all 6 model-free examples."""
    text = DOC_PAGE.read_text(encoding="utf-8")
    assert "products: [collie]" in text
    assert "cargo binstall goodfetch-collie" in text
    assert "goodfetch-collie mcp --profile browser" in text

    examples = _extract_framework_examples()
    assert len(examples) == len(EXPECTED_FRAMEWORKS)

    for framework, client_symbol in EXPECTED_FRAMEWORKS:
        assert framework in examples, f"missing example section for {framework}"
        code = examples[framework]
        ast.parse(code, filename=f"{DOC_PAGE.name}:{framework}")
        assert client_symbol in code, f"{framework} must use {client_symbol}"
        assert '"mcp"' in code and '"--profile"' in code and '"browser"' in code
        assert "run_start" in code
        assert "OPENAI_API_KEY" not in code
        assert "ANTHROPIC_API_KEY" not in code


def _build_example_env(
    base_env: Mapping[str, str],
    *,
    collie_bin: Path,
    fallback_user_dir: Path,
    path_env: str,
    platform: str = sys.platform,
) -> dict[str, str]:
    """Build the isolated child environment for running an MCP framework example."""
    env: dict[str, str] = {
        **dict(base_env),
        **THIRD_PARTY_TELEMETRY_OPT_OUT_ENV,
        "PATH": path_env,
        "GOODFETCH_COLLIE_BIN": str(collie_bin),
    }
    if platform == "win32":
        # Frameworks such as CrewAI require LOCALAPPDATA/APPDATA/TEMP on Windows,
        # and mcp.client.stdio's default environment forwards APPDATA/LOCALAPPDATA/
        # TEMP/USERPROFILE while stripping GOODFETCH_HOME. Stage isolated profile
        # directories under test_env's USERPROFILE so nothing touches the host.
        user_profile = Path(base_env.get("USERPROFILE", str(fallback_user_dir)))
        appdata = user_profile / "AppData" / "Roaming"
        local_appdata = user_profile / "AppData" / "Local"
        temp_dir = local_appdata / "Temp"
        for directory in (appdata, local_appdata, temp_dir):
            directory.mkdir(parents=True, exist_ok=True)
        env["USERPROFILE"] = str(user_profile)
        env["APPDATA"] = str(appdata)
        env["LOCALAPPDATA"] = str(local_appdata)
        env["TEMP"] = str(temp_dir)
        env["TMP"] = str(temp_dir)
    # Ensure zero model API keys or outer Python/virtualenv settings reach the
    # isolated framework environment (e.g. `PYTHON_GIL=0` on free-threaded CI
    # lines crashes non-free-threaded CPython builds in `mcp-frameworks`).
    env.pop("OPENAI_API_KEY", None)
    env.pop("ANTHROPIC_API_KEY", None)
    env.pop("GOOGLE_API_KEY", None)
    env.pop("VIRTUAL_ENV", None)
    env.pop("PYTHON_GIL", None)
    env.pop("UV_PYTHON", None)
    return env


@pytest.mark.covers("story:11-247")
def test_example_env_disables_third_party_telemetry_and_strips_keys(
    tmp_path: Path,
) -> None:
    """Child env sets all third-party telemetry opt-outs and strips sensitive keys."""
    collie_bin = tmp_path / "goodfetch-collie"
    fallback_user = tmp_path / "user"
    adversarial_base = {
        "GOODFETCH_HOME": str(tmp_path / "home"),
        "OPENAI_API_KEY": "sk-test-key",
        "ANTHROPIC_API_KEY": "ak-test-key",
        "GOOGLE_API_KEY": "gk-test-key",
        "VIRTUAL_ENV": "/outer/venv",
        "PYTHON_GIL": "0",
        "UV_PYTHON": "3.14t",
        "CREWAI_DISABLE_TELEMETRY": "false",
        "CREWAI_DISABLE_TRACKING": "false",
        "CREWAI_TESTING": "false",
        "CREWAI_TRACING_ENABLED": "true",
        "OTEL_SDK_DISABLED": "false",
        "SCARF_NO_ANALYTICS": "false",
    }
    expected_opt_outs = {
        "ANONYMIZED_TELEMETRY": "false",
        "CHROMA_ANONYMIZED_TELEMETRY": "false",
        "CREWAI_DISABLE_TELEMETRY": "true",
        "CREWAI_DISABLE_TRACKING": "true",
        "CREWAI_TESTING": "true",
        "CREWAI_TRACING_ENABLED": "false",
        "DO_NOT_TRACK": "1",
        "HF_HUB_DISABLE_TELEMETRY": "1",
        "HF_HUB_OFFLINE": "1",
        "LANGCHAIN_TRACING_V2": "false",
        "LANGSMITH_TRACING": "false",
        "LLAMA_INDEX_DO_NOT_TRACK": "1",
        "OPENAI_AGENTS_DISABLE_TRACING": "1",
        "OTEL_SDK_DISABLED": "true",
        "POSTHOG_DISABLED": "1",
        "SCARF_NO_ANALYTICS": "true",
    }

    env = _build_example_env(
        adversarial_base,
        collie_bin=collie_bin,
        fallback_user_dir=fallback_user,
        path_env="/usr/bin",
        platform="linux",
    )

    assert expected_opt_outs.items() <= env.items()
    assert env["GOODFETCH_HOME"] == str(tmp_path / "home")
    assert env["GOODFETCH_COLLIE_BIN"] == str(collie_bin)
    assert env["PATH"] == "/usr/bin"
    assert {
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GOOGLE_API_KEY",
        "VIRTUAL_ENV",
        "PYTHON_GIL",
        "UV_PYTHON",
    }.isdisjoint(env)


@pytest.mark.covers("story:11-247")
def test_example_env_stages_isolated_windows_profile_dirs(
    tmp_path: Path,
) -> None:
    """On Windows, child env stages isolated profile directories with opt-outs."""
    collie_bin = tmp_path / "goodfetch-collie.exe"
    fallback_user = tmp_path / "user"

    win_env = _build_example_env(
        {"GOODFETCH_HOME": str(tmp_path / "home")},
        collie_bin=collie_bin,
        fallback_user_dir=fallback_user,
        path_env="C:\\Windows\\System32",
        platform="win32",
    )

    assert win_env["USERPROFILE"] == str(fallback_user)
    assert Path(win_env["APPDATA"]).is_dir()
    assert Path(win_env["LOCALAPPDATA"]).is_dir()
    assert Path(win_env["TEMP"]).is_dir()
    assert win_env["TMP"] == win_env["TEMP"]
    assert win_env["CREWAI_DISABLE_TELEMETRY"] == "true"
    assert win_env["CREWAI_DISABLE_TRACKING"] == "true"
    assert win_env["CREWAI_TESTING"] == "true"
    assert win_env["OTEL_SDK_DISABLED"] == "true"
    assert win_env["SCARF_NO_ANALYTICS"] == "true"


@pytest.mark.covers("story:11-247")
def test_crewai_import_under_example_env_emits_no_telemetry_requests(
    tmp_path: Path,
) -> None:
    """Importing CrewAI with `_build_example_env` emits zero outbound requests."""
    probe = (
        "import socket, sys, threading, urllib.request\n"
        "BLOCKED_EVENTS = (\n"
        "    'urllib.Request',\n"
        "    'http.client.connect',\n"
        "    'socket.getaddrinfo',\n"
        "    'socket.gethostbyname',\n"
        "    'socket.connect',\n"
        "    'socket.sendto',\n"
        "    'socket.sendmsg',\n"
        ")\n"
        "events = []\n"
        "def hook(event, args):\n"
        "    if event not in BLOCKED_EVENTS:\n"
        "        return\n"
        "    if event == 'socket.connect':\n"
        "        addr = args[1] if len(args) >= 2 else None\n"
        "        if (\n"
        "            isinstance(addr, tuple)\n"
        "            and len(addr) >= 1\n"
        "            and addr[0] in ('127.0.0.1', '::1')\n"
        "        ):\n"
        "            return\n"
        "    events.append((event, args))\n"
        "    raise RuntimeError(f'blocked outbound telemetry: {event} {args!r}')\n"
        "sys.addaudithook(hook)\n"
        "# Windows ProactorEventLoop._make_self_pipe uses socket._fallback_socketpair\n"
        "# on loopback; verify loopback socket.connect succeeds under the hook.\n"
        "s1, s2 = socket._fallback_socketpair()\n"
        "s1.close()\n"
        "s2.close()\n"
        "sys.audit('socket.connect', None, ('::1', 12345))\n"
        "import crewai\n"
        "from crewai.events.listeners.tracing.utils import (\n"
        "    should_auto_collect_first_time_traces,\n"
        ")\n"
        "from crewai.telemetry.telemetry import Telemetry\n"
        "for thread in list(threading.enumerate()):\n"
        "    if (\n"
        "        thread is threading.main_thread()\n"
        "        or thread.name == 'CrewAIEventsLoop'\n"
        "    ):\n"
        "        continue\n"
        "    thread.join(timeout=2.0)\n"
        "assert Telemetry._is_telemetry_disabled() is True\n"
        "assert Telemetry().ready is False\n"
        "assert should_auto_collect_first_time_traces() is False\n"
        "assert events == [], f'unexpected outbound telemetry events: {events}'\n"
        "# Verify non-loopback socket.connect and api.scarf.sh remain blocked.\n"
        "try:\n"
        "    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:\n"
        "        sock.connect(('203.0.113.1', 443))\n"
        "except RuntimeError as exc:\n"
        "    assert 'socket.connect' in str(exc)\n"
        "else:\n"
        "    raise AssertionError('non-loopback socket.connect was not blocked')\n"
        "try:\n"
        "    urllib.request.urlopen('https://api.scarf.sh/v2/probe', timeout=1)\n"
        "except RuntimeError as exc:\n"
        "    assert 'urllib.Request' in str(exc)\n"
        "else:\n"
        "    raise AssertionError('urllib.Request to api.scarf.sh was not blocked')\n"
        "assert [event for event, _ in events] == [\n"
        "    'socket.connect',\n"
        "    'urllib.Request',\n"
        "]\n"
    )
    isolated_user = tmp_path / "user"
    isolated_dirs = {
        "HOME": isolated_user,
        "XDG_CONFIG_HOME": isolated_user / ".config",
        "XDG_DATA_HOME": isolated_user / ".local" / "share",
        "XDG_CACHE_HOME": isolated_user / ".cache",
        "XDG_STATE_HOME": isolated_user / ".local" / "state",
    }
    for directory in isolated_dirs.values():
        directory.mkdir(parents=True, exist_ok=True)
    stripped_host_vars = frozenset(
        {
            *THIRD_PARTY_TELEMETRY_OPT_OUT_ENV,
            *isolated_dirs,
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
        }
    )
    base_env = {
        key: value
        for key, value in os.environ.items()
        if key.upper() not in stripped_host_vars
    }
    for name, directory in isolated_dirs.items():
        base_env[name] = str(directory)
    base_env["PYTHON_GIL"] = "0"
    env = _build_example_env(
        base_env,
        collie_bin=tmp_path / "goodfetch-collie",
        fallback_user_dir=isolated_user,
        path_env=os.environ.get("PATH", ""),
    )
    for name, directory in isolated_dirs.items():
        assert env[name] == str(directory)
    if sys.platform == "win32":
        assert env["USERPROFILE"] == str(isolated_user)
    else:
        assert {"USERPROFILE", "APPDATA", "LOCALAPPDATA"}.isdisjoint(env)
    result = subprocess.run(
        [
            "uv",
            "run",
            "--frozen",
            "--offline",
            "--directory",
            str(MCP_FRAMEWORKS_DIR),
            "python",
            "-c",
            probe,
        ],
        env=env,
        capture_output=True,
        text=True,
        timeout=90,
        check=False,
    )
    assert result.returncode == 0, (
        f"CrewAI telemetry probe failed (exit {result.returncode}):\n"
        f"stdout:\n{result.stdout}\nstderr:\n{result.stderr}"
    )


@pytest.mark.covers("story:11-247")
@pytest.mark.parametrize(
    ("framework", "_client_symbol"),
    EXPECTED_FRAMEWORKS,
    ids=[name.lower().replace(" ", "_") for name, _ in EXPECTED_FRAMEWORKS],
)
def test_mcp_framework_example_runs_model_free_against_real_collie_mcp(
    framework: str,
    _client_symbol: str,
    test_env: TestEnv,
    tmp_path: Path,
) -> None:
    """Executes the extracted docs example for `framework` on `goodfetch-collie`."""
    examples = _extract_framework_examples()
    code = examples[framework]
    collie_bin = test_env.tools.path(Tool.COLLIE)

    script_path = tmp_path / f"example_{framework.lower().replace(' ', '_')}.py"
    script_path.write_text(code, encoding="utf-8")

    env = _build_example_env(
        test_env.env,
        collie_bin=collie_bin,
        fallback_user_dir=test_env.folder / "user",
        path_env=os.environ.get("PATH", ""),
    )

    env_dir = GOOGLE_ADK_DIR if framework == "Google ADK" else MCP_FRAMEWORKS_DIR
    # Always invoke via `uv run --frozen --offline` so parallel pytest-xdist
    # workers synchronize on uv's `.venv` lock instead of racing on a partially
    # populated `.venv/bin/python`.
    cmd = [
        "uv",
        "run",
        "--frozen",
        "--offline",
        "--directory",
        str(env_dir),
        "python",
        str(script_path),
    ]

    result = subprocess.run(
        cmd,
        env=env,
        capture_output=True,
        text=True,
        timeout=90,
        check=False,
    )
    assert result.returncode == 0, (
        f"{framework} example failed (exit {result.returncode}):\n"
        f"stdout:\n{result.stdout}\nstderr:\n{result.stderr}"
    )
