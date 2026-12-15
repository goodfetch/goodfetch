#!/usr/bin/env bash
# Reads ci/runtimes.toml, the runtime matrix of the SDKs' tests (ADR 0069),
# for .github/actions/host-tools and ci/host/fetch.sh:
#   ids <set>      each runtime ID of the set, one a line, in its order;
#   version <id>   the runtime's pinned version, or nothing for one without;
#   outputs <set>  `<id>=<version>` for each pinned runtime of the set, the
#                  step outputs host-tools installs from.
# Delegates to `xtask runtimes export` when a built xtask binary is available,
# falls back to a Python 3.11+ interpreter with stdlib `tomllib` when running
# before Cargo builds xtask (for example inside `.github/actions/host-tools` or
# standalone fixtures), and finally falls back to a pure-POSIX awk parser when
# only an older Python (such as stock macOS `/usr/bin/python3` 3.9) is present.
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

python_bin=""
for candidate in python3 python3.14 python3.13 python3.12 python3.11; do
  if command -v "$candidate" >/dev/null 2>&1 && "$candidate" -I -c 'import tomllib' 2>/dev/null; then
    python_bin="$candidate"
    break
  fi
done
if [[ -z "$python_bin" ]] && command -v uv >/dev/null 2>&1; then
  uv_python=$(UV_PYTHON_DOWNLOADS=never uv python find --no-project '>=3.11' 2>/dev/null || true)
  if [[ -n "$uv_python" && -x "$uv_python" ]] && "$uv_python" -I -c 'import tomllib' 2>/dev/null; then
    python_bin="$uv_python"
  fi
fi

if [[ -n "$python_bin" ]]; then
  exec "$python_bin" -I - "$file" "$command" "$arg" <<'PY'
import sys
import tomllib

if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(newline="\n")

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
fi

if [[ ! -r "$file" ]]; then
  echo "error: cannot read $file" >&2
  exit 2
fi

# Pure-POSIX awk fallback when neither a built xtask nor Python >=3.11
# (`tomllib`) is available (e.g. stock macOS `/usr/bin/python3` 3.9).
exec awk -v file="$file" -v cmd="$command" -v arg="$arg" '
function strip_comment(line,    i, n, ch, in_str, esc) {
  n = length(line)
  in_str = 0
  esc = 0
  for (i = 1; i <= n; i++) {
    ch = substr(line, i, 1)
    if (in_str) {
      if (esc) {
        esc = 0
      } else if (ch == "\\") {
        esc = 1
      } else if (ch == "\"") {
        in_str = 0
      }
    } else {
      if (ch == "\"") {
        in_str = 1
      } else if (ch == "#") {
        return substr(line, 1, i - 1)
      }
    }
  }
  return line
}

function trim(s) {
  sub(/^[ \t\r\n]+/, "", s)
  sub(/[ \t\r\n]+$/, "", s)
  return s
}

function unquote(s) {
  s = trim(s)
  if (length(s) >= 2 && substr(s, 1, 1) == "\"" && substr(s, length(s), 1) == "\"") {
    return substr(s, 2, length(s) - 2)
  }
  return s
}

function find_eq(s,    i, n, ch, in_str, esc) {
  n = length(s)
  in_str = 0
  esc = 0
  for (i = 1; i <= n; i++) {
    ch = substr(s, i, 1)
    if (in_str) {
      if (esc) {
        esc = 0
      } else if (ch == "\\") {
        esc = 1
      } else if (ch == "\"") {
        in_str = 0
      }
    } else {
      if (ch == "\"") {
        in_str = 1
      } else if (ch == "=") {
        return i
      }
    }
  }
  return 0
}

function extract_version(s,    rest, q1, q2) {
  if (match(s, /(^|[{, \t])version[ \t]*=[ \t]*"[^"]*"/)) {
    rest = substr(s, RSTART, RLENGTH)
    q1 = index(rest, "\"")
    rest = substr(rest, q1 + 1)
    q2 = index(rest, "\"")
    if (q2 > 1) {
      return substr(rest, 1, q2 - 1)
    }
  }
  return ""
}

function scan_array_chunk(chunk,    i, n, ch, in_str, esc, buf) {
  n = length(chunk)
  in_str = 0
  esc = 0
  buf = ""
  for (i = 1; i <= n; i++) {
    ch = substr(chunk, i, 1)
    if (in_str) {
      if (esc) {
        buf = buf ch
        esc = 0
      } else if (ch == "\\") {
        esc = 1
      } else if (ch == "\"") {
        in_str = 0
        set_count[cur_set]++
        set_items[cur_set, set_count[cur_set]] = buf
        buf = ""
      } else {
        buf = buf ch
      }
    } else {
      if (ch == "\"") {
        in_str = 1
        buf = ""
      } else if (ch == "]") {
        in_array = 0
        return
      }
    }
  }
}

{
  line = trim(strip_comment($0))
  if (line == "") next

  if (in_array) {
    scan_array_chunk(line)
    next
  }

  if (substr(line, 1, 1) == "[" && substr(line, length(line), 1) == "]") {
    header = trim(substr(line, 2, length(line) - 2))
    if (header == "runtimes") {
      section = "runtimes"
      sub_runtime = ""
    } else if (substr(header, 1, 9) == "runtimes.") {
      section = "runtime_table"
      sub_runtime = unquote(substr(header, 10))
    } else if (header == "sets") {
      section = "sets"
      sub_runtime = ""
    } else {
      section = "other"
      sub_runtime = ""
    }
    next
  }

  eq = find_eq(line)
  if (eq == 0) next
  key = unquote(substr(line, 1, eq - 1))
  val = trim(substr(line, eq + 1))

  if (section == "runtimes") {
    ver = extract_version(val)
    if (ver != "") {
      versions[key] = ver
    }
  } else if (section == "runtime_table") {
    if (key == "version") {
      ver = unquote(val)
      if (ver != "") {
        versions[sub_runtime] = ver
      }
    }
  } else if (section == "sets") {
    if (substr(val, 1, 1) == "[") {
      cur_set = key
      has_set[cur_set] = 1
      set_count[cur_set] = 0
      in_array = 1
      scan_array_chunk(substr(val, 2))
    }
  }
}

END {
  if (cmd == "ids") {
    if (!(arg in has_set)) {
      print "error: " file " has no set " arg > "/dev/stderr"
      exit 2
    }
    for (i = 1; i <= set_count[arg]; i++) {
      print set_items[arg, i]
    }
  } else if (cmd == "version") {
    if ((arg in versions) && versions[arg] != "") {
      print versions[arg]
    }
  } else if (cmd == "outputs") {
    if (!(arg in has_set)) {
      print "error: " file " has no set " arg > "/dev/stderr"
      exit 2
    }
    for (i = 1; i <= set_count[arg]; i++) {
      id = set_items[arg, i]
      if ((id in versions) && versions[id] != "") {
        print id "=" versions[id]
      }
    }
  }
}
' "$file"
