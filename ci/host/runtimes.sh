#!/usr/bin/env bash
# Reads ci/runtimes.toml, the runtime matrix of the SDKs' tests (ADR 0069),
# for .github/actions/host-tools and ci/host/fetch.sh:
#   ids <set>      each runtime ID of the set, one a line, in its order;
#   version <id>   the runtime's pinned version, or nothing for one without;
#   outputs <set>  `<id>=<version>` for each pinned runtime of the set, the
#                  step outputs host-tools installs from.
# Delegates to `xtask runtimes export` when a built xtask binary is available,
# and falls back to Python 3's stdlib `tomllib` when running before Cargo builds
# xtask (for example inside `.github/actions/host-tools` or standalone fixtures).
# Keeps to bash 3.2, which stock macOS runs on the owner's machine.
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
file="$root/ci/runtimes.toml"

command=${1:-}
case "$command" in
  ids) arg=${2:?usage: ci/host/runtimes.sh ids <set>} ;;
  version) arg=${2:?usage: ci/host/runtimes.sh version <id>} ;;
  outputs) arg=${2:?usage: ci/host/runtimes.sh outputs <set>} ;;
  *)
    echo "usage: ci/host/runtimes.sh ids|version|outputs <set or id>" >&2
    exit 2
    ;;
esac

xtask_bin=""
if [[ -n "${GOODFETCH_XTASK_BIN:-}" && -x "${GOODFETCH_XTASK_BIN}" ]]; then
  xtask_bin="${GOODFETCH_XTASK_BIN}"
elif [[ -n "${CARGO_TARGET_DIR:-}" && -x "${CARGO_TARGET_DIR}/debug/xtask" ]]; then
  xtask_bin="${CARGO_TARGET_DIR}/debug/xtask"
elif [[ -x "$root/target/debug/xtask" ]]; then
  xtask_bin="$root/target/debug/xtask"
fi

if [[ -n "$xtask_bin" ]]; then
  cd "$root"
  exec "$xtask_bin" runtimes export "$command" "$arg"
fi

exec python3 -I - "$file" "$command" "$arg" <<'PY'
import sys
import tomllib

file_path, command, arg = sys.argv[1], sys.argv[2], sys.argv[3]
with open(file_path, "rb") as fh:
    data = tomllib.load(fh)

runtimes = data.get("runtimes") if isinstance(data.get("runtimes"), dict) else {}
sets = data.get("sets") if isinstance(data.get("sets"), dict) else {}


def set_ids(name: str) -> list[str]:
    entries = sets.get(name)
    if not isinstance(entries, list) or not all(isinstance(item, str) for item in entries):
        print(f"error: {file_path} has no set {name}", file=sys.stderr)
        sys.exit(2)
    return entries


def runtime_version(runtime_id: str) -> str:
    entry = runtimes.get(runtime_id)
    if isinstance(entry, dict):
        version = entry.get("version")
        if isinstance(version, str) and version:
            return version
    return ""


if command == "ids":
    for runtime_id in set_ids(arg):
        print(runtime_id)
elif command == "version":
    version = runtime_version(arg)
    if version:
        print(version)
elif command == "outputs":
    for runtime_id in set_ids(arg):
        version = runtime_version(runtime_id)
        if version:
            print(f"{runtime_id}={version}")
PY
