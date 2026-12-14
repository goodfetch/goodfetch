#!/usr/bin/env bash
# Runs strict `pyright` against isolated Python environments outside the root
# `uv` workspace using each environment's own `.venv` interpreter (BUG-08).
# Fails closed if any environment checks zero files or reports diagnostics.
set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)

check_env() {
  local rel_dir=$1
  local min_files=$2
  local pkg_dir="$repo_root/$rel_dir"
  local venv_python="$pkg_dir/.venv/bin/python"
  if [[ ! -x $venv_python && -x "$pkg_dir/.venv/Scripts/python.exe" ]]; then
    venv_python="$pkg_dir/.venv/Scripts/python.exe"
  fi
  if [[ ! -x $venv_python ]]; then
    env -u VIRTUAL_ENV uv sync --frozen --offline --quiet --directory "$pkg_dir"
    if [[ ! -x $venv_python && -x "$pkg_dir/.venv/Scripts/python.exe" ]]; then
      venv_python="$pkg_dir/.venv/Scripts/python.exe"
    fi
  fi

  local out
  local rc=0
  out=$(
    uv run --project "$repo_root" python -m pyright \
      --outputjson \
      -p "$pkg_dir/pyproject.toml" \
      --pythonpath "$venv_python"
  ) || rc=$?

  PYRIGHT_JSON="$out" python3 -IB - "$rel_dir" "$min_files" "$rc" <<'PY'
import json
import os
import sys

rel_dir = sys.argv[1]
min_files = int(sys.argv[2])
rc = int(sys.argv[3])
raw = os.environ["PYRIGHT_JSON"]
try:
    report = json.loads(raw)
except json.JSONDecodeError as exc:
    sys.stderr.write(f"pyright-venvs: {rel_dir}: invalid JSON output ({exc}):\n{raw}\n")
    sys.exit(1)

summary = report.get("summary", {})
files = int(summary.get("filesAnalyzed", 0))
errors = int(summary.get("errorCount", 0))
warnings = int(summary.get("warningCount", 0))
diagnostics = report.get("generalDiagnostics", [])

if files < min_files:
    sys.stderr.write(
        f"pyright-venvs: {rel_dir}: expected at least {min_files} analyzed files, "
        f"got {files}\n"
    )
    sys.exit(1)

if rc != 0 or errors > 0 or warnings > 0:
    for diag in diagnostics:
        path = diag.get("file", "<unknown>")
        start = diag.get("range", {}).get("start", {})
        line = int(start.get("line", 0)) + 1
        col = int(start.get("character", 0)) + 1
        sev = diag.get("severity", "error")
        msg = diag.get("message", "")
        rule = diag.get("rule", "")
        suffix = f" ({rule})" if rule else ""
        sys.stderr.write(f"{path}:{line}:{col} - {sev}: {msg}{suffix}\n")
    sys.stderr.write(
        f"pyright-venvs: {rel_dir}: {errors} errors, {warnings} warnings "
        f"across {files} files\n"
    )
    sys.exit(1)

sys.stdout.write(f"pyright-venvs: {rel_dir}: {files} files checked, 0 errors\n")
PY
}

check_env "adapters/foxhound/llamaindex" 3
check_env "integrations/foxhound/airbyte/runtime" 1
