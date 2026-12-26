#!/usr/bin/env bash
# One cell of the Release suite in CI (ADRs 0061, 0094 and 0108), on its
# runner's own system, after .github/actions/host-tools:
#   build       before the deny: builds the
#               target's tests once with `cargo nextest archive`, the test
#               tool manifest of the executables tests run, and the `ci`
#               executables with the thin-LTO `ci` profile, both Products'
#               among them, from one invocation (ADR 0094), with the manifest
#               the resident-memory check runs and the size report reads;
#   build-tests before the deny: the test archive, `ci-test` test tool
#               manifest, quarantine exclusions and `trybuild` pre-warm half
#               of `build`, for parallel split build jobs;
#   build-bins  before the deny: the thin-LTO `ci` executables and `rss-tools`
#               manifest half of `build`, for parallel split build jobs;
#   tools       before the deny, for a job that runs no Rust test (the
#               nightly tier's free-threaded CPython, ADR 0069): the test
#               tool manifest and the quarantine's exclusions alone;
#   size        writes the target's size report of both Products, keyed by
#               the tree the cell tested (`xtask size`, ADR 0061), and on a
#               musl cell fails on an executable of theirs that is no
#               static-PIE with packed relocations (`xtask static-pie`, ADR
#               0024);
#   pack-handoff
#               packs the cell's built test archive, tool manifests,
#               quarantine exclusions, executables, and trybuild cache into
#               `target/release-suite/${CELL}-handoff.tar` for a split test
#               stage;
#   pack-tests-handoff
#               packs the cell's built test archive, `test-tools.json`,
#               quarantine exclusions, `ci-test` executables, and trybuild
#               cache into `target/release-suite/${CELL}-tests-handoff.tar`
#               for split `build-tests` jobs;
#   pack-bins-handoff
#               packs `rss-tools.json` and the `ci` executables it names into
#               `target/release-suite/${CELL}-bins-handoff.tar` for split
#               `build-bins` jobs;
#   unpack-handoff
#               unpacks `target/${CELL}-handoff/${CELL}-handoff.tar`, rewrites
#               manifest tool paths to the current workspace, and verifies
#               every manifest executable and `xtask` are executable;
#   unpack-tests-handoff
#               unpacks `target/${CELL}-tests-handoff/${CELL}-tests-handoff.tar`,
#               rewrites `test-tools.json` paths, and verifies every tool and
#               `xtask` are present;
#   unpack-bins-handoff
#               unpacks `target/${CELL}-bins-handoff/${CELL}-bins-handoff.tar`,
#               rewrites `rss-tools.json` paths, and verifies every tool is
#               present;
#   rust        one shard of the archive (`--partition hash:<k>/<n>`, never
#               by timings), then the doctests (unless `GOODFETCH_SKIP_DOCTESTS=1`),
#               of every crate but those GOODFETCH_RELEASE_REUSED names;
#   doctests    the workspace doctests (`cargo test --doc`) of every crate but
#               those GOODFETCH_RELEASE_REUSED names, for build stages that run
#               doctests while compiled workspace `.rlib`s are still on disk
#               (paired with `GOODFETCH_SKIP_DOCTESTS=1` in the test stage);
#   typescript  Vitest and Playwright, `--shard <k>/<n>`, on each Node line
#               host-tools recorded (excluding docs-site projects, which run in
#               the dedicated `docs-site` part); the Bun and Deno 2 of the
#               cell's set of ci/runtimes.toml are on PATH for the SDK smoke
#               scripts Vitest spawns on the primary Node line only
#               (`GOODFETCH_SMOKE_PRIMARY_NODE=1` on the first line, `0` on
#               secondary lines so Bun and Deno run once per cell, ADR 0069);
#   docs-site   Playwright's docs-site projects (`docs-site`,
#               `docs-site-firefox`, `docs-site-webkit`), `--shard <k>/<n>`,
#               against a prebuilt docs site (`GOODFETCH_DOCS_SITE_PREBUILT=1`);
#   python      pytest on each CPython host-tools recorded, split across
#               processes by pytest-xdist, with `PYTHON_GIL=0` on free-threaded
#               (`*t`) builds (ADR 0069);
#   lazyfs      on linux-x64-gnu, the LazyFS power cuts (ADR 0060): the
#               archive's `lazyfs::` tests, which nextest's profiles leave
#               out of `rust`, on the LazyFS ci/host/lazyfs.sh built;
#   rss         the resident-memory check (ADRs 0071, 0094 and 0134): each
#               scenario on each Product's `ci` executable it runs on, each
#               peak held to its ceiling in ci/rss-ceilings.toml, reporting
#               and gating nothing while that file does not exist; its JUnit
#               file and figures land in target/junit/.
# The test parts run under ADR 0043's deny through ci/egress/under-deny.sh,
# which the workflow step names. Each runner's JUnit file lands in
# target/junit/ under a name that says its runtime.
#
# It keeps to bash 3.2, which stock macOS runs on the owner's machine.
#
# Environment: CELL (the cell's name), TARGET (its Rust target), SHARD
# (`<k>/<n>`, 1/1 while one job holds the cell), host-tools'
# GOODFETCH_NODE_LINES and GOODFETCH_PYTHONS, and on linux-x64-gnu
# GOODFETCH_RELEASE_REUSED, the crates ci/release/reuse.sh found a hosted
# run passed on this tree, separated by spaces (#3384).
set -euo pipefail

# Writes a bash-3.2 wrapper around `cargo-zigbuild zig cc|c++` that strips any
# caller-supplied `--target` / `-target` flag (e.g. `aws-lc-sys` passing
# `--target=x86_64-unknown-linux-musl`, which Zig rejects with
# `UnknownOperatingSystem`) before delegating to `cargo-zigbuild zig <cmd> --
# -g -fno-sanitize=all -fPIC -target "$zig_target"` (so both C/C++ builds and
# `ci/musl/link-cc` static-PIE links, including `btls-sys`, work without
# duplicate `_start` symbols or non-PIC relocations).
write_zig_cc_wrapper() {
  local wrapper_path=$1 cargo_zigbuild_bin=$2 zig_bin=$3 zig_version=$4 subcommand=$5 zig_target=$6
  local omit_debug=${7:-0}
  local cargo_zigbuild_bin_q zig_bin_q zig_version_q zig_target_q
  cargo_zigbuild_bin_q=$(printf '%q' "$cargo_zigbuild_bin")
  zig_bin_q=$(printf '%q' "$zig_bin")
  zig_version_q=$(printf '%q' "$zig_version")
  zig_target_q=$(printf '%q' "$zig_target")
  {
    printf '#!/usr/bin/env bash\n'
    printf 'cargo_zigbuild_bin=%s\n' "$cargo_zigbuild_bin_q"
    printf 'export CARGO_ZIGBUILD_ZIG_COMMAND=%s\n' "$zig_bin_q"
    printf 'export CARGO_ZIGBUILD_ZIG_VERSION=%s\n' "$zig_version_q"
    printf 'zig_target=%s\n' "$zig_target_q"
    printf 'subcommand=%s\n' "$subcommand"
    if [[ "$omit_debug" == "1" ]]; then
      printf 'debug_args=()\n'
    else
      printf 'debug_args=(-g)\n'
    fi
    cat <<'EOF'
set -euo pipefail
args=()
skip_next=0
for arg in "$@"; do
  if [[ "$skip_next" -eq 1 ]]; then
    skip_next=0
    continue
  fi
  case "$arg" in
    --target=* | -target=*)
      ;;
    --target | -target)
      skip_next=1
      ;;
    *)
      args+=("$arg")
      ;;
  esac
done
exec "$cargo_zigbuild_bin" zig "$subcommand" -- ${debug_args[@]+"${debug_args[@]}"} -fno-sanitize=all -fPIC -target "$zig_target" ${args[@]+"${args[@]}"}
EOF
  } >"$wrapper_path"
}

if [[ "${1:-}" == "write-zig-cc-wrapper" ]]; then
  write_zig_cc_wrapper "${2:?missing wrapper path}" "${3:?missing cargo-zigbuild bin}" \
    "${4:?missing zig bin}" "${5:?missing zig version}" \
    "${6:?missing subcommand}" "${7:?missing zig target}" "${8:-0}"
  exit 0
fi

# Exports the Zig C/C++/linker wrapper environment for `*-linux-musl` targets so
# both `build` and `rust` (`trybuild`, `package_consumer`, `cargo test --doc`)
# share identical `CC_<target>`/`CXX_<target>`/`AR_<target>` fingerprints and
# link static-PIE binaries cleanly through `cargo-zigbuild` + `ci/musl/link-cc`.
export_musl_trybuild_env() {
  # shellcheck source=ci/musl/toolchain.sh
  source "$root/ci/musl/toolchain.sh"
  local musl_wrappers="$root/target/release-suite/musl-wrappers"
  mkdir -p "$musl_wrappers"
  local zig_target="${target/-unknown-/-}"
  local cargo_zigbuild_bin="${musl_toolchain:?ci/musl/toolchain.sh sets musl_toolchain}/bin/cargo-zigbuild"
  local zig_bin="${musl_toolchain}/zig/zig"
  local zig_version="${ZIG_VERSION:?ci/musl/toolchain.sh sets ZIG_VERSION}"
  local omit_debug=0
  if [[ "${CARGO_PROFILE_CI_TEST_DEBUG:-}" == "0" || "${CARGO_PROFILE_CI_DEBUG:-}" == "0" ]]; then
    omit_debug=1
  fi
  write_zig_cc_wrapper "$musl_wrappers/zig-cc" "$cargo_zigbuild_bin" "$zig_bin" "$zig_version" cc "$zig_target" "$omit_debug"
  write_zig_cc_wrapper "$musl_wrappers/zig-cxx" "$cargo_zigbuild_bin" "$zig_bin" "$zig_version" c++ "$zig_target" "$omit_debug"
  {
    printf '#!/usr/bin/env bash\n'
    printf 'exec %s ar "$@"\n' "$(printf '%q' "$zig_bin")"
  } >"$musl_wrappers/zig-ar"
  chmod +x "$musl_wrappers/zig-cc" "$musl_wrappers/zig-cxx" "$musl_wrappers/zig-ar"
  local target_snake="${target//-/_}"
  local target_upper
  target_upper=$(tr 'a-z-' 'A-Z_' <<<"$target")
  export CARGO_ZIGBUILD_ZIG_PATH="$zig_bin"
  export GOODFETCH_MUSL_LINK_TARGET="$target"
  export "CARGO_TARGET_${target_upper}_LINKER=$root/ci/musl/link-cc"
  export "CC_${target_snake}=$musl_wrappers/zig-cc"
  export "CXX_${target_snake}=$musl_wrappers/zig-cxx"
  export "AR_${target_snake}=$musl_wrappers/zig-ar"
}

part=${1:?usage: ci/release/cell.sh build|build-tests|build-bins|tools|size|pack-handoff|pack-tests-handoff|pack-bins-handoff|unpack-handoff|unpack-tests-handoff|unpack-bins-handoff|rust|doctests|lazyfs|typescript|docs-site|python|adapters-fetch|adapters|rss}
cell=${CELL:?the job sets CELL}
target=${TARGET:?the job sets TARGET}
shard=${SHARD:-1/1}
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

if [[ "$target" == *-pc-windows-msvc ]]; then
  # shellcheck source=ci/host/msvc-path.sh
  source "$root/ci/host/msvc-path.sh"
  ensure_windows_msvc_path
fi

archive=target/release-suite/tests.tar.zst
rss_tools="$root/target/release-suite/rss-tools.json"
rss_peaks=target/release-suite/rss-peaks.jsonl
exclusions=target/release-suite/quarantine.json
mkdir -p target/junit target/release-suite

# A selection may hold no test of a runner yet; every test it holds runs.
export NEXTEST_NO_TESTS=pass INSTA_UPDATE=no

# Every runner's tests read the suite, and find the commit's executables
# through the test tool manifest `build` writes, as under `just test`
# (ADRs 0062 and 0094).
export GOODFETCH_TEST_SUITE=release
export GOODFETCH_TEST_TOOLS="$root/target/release-suite/test-tools.json"
# Each Journey variant writes its result document, `<id>@<surface>.json`,
# into the JUnit folder, so the results store keeps it with the cell's
# JUnit files and `xtask journeys report` reads it (ADR 0063).
export GOODFETCH_TEST_RESULT_DOCUMENTS="$root/target/junit/result-documents"

# Vitest, Playwright and pytest order their tests by the tree under test's
# seed, as `just test` does (TESTING.md, Before merge).
GOODFETCH_ORDER_SEED=$(ci/order-seed.sh)
export GOODFETCH_ORDER_SEED

# Each runner skips the tests on the test quarantine list through its own
# filter (ADR 0064), as `just test` does; `build` writes the list's
# exclusions, `xtask quarantine exclude`'s JSON, before the deny.
skip() {
  [[ -f "$exclusions" ]] || {
    echo "error: $exclusions is missing; run ci/release/cell.sh build first" >&2
    exit 2
  }
  jq -r --arg runner "$1" '.[$runner][]' "$exclusions" | tr -d '\r'
}

# Pre-populates a Browser cache from Playwright's installed Chrome for Testing
# build when `GOODFETCH_BROWSERS_PATH` is unset and the host has a Chrome for
# Testing build (Linux x86_64 glibc, macOS arm64/x64, Windows x64). Never sets
# `GOODFETCH_BROWSERS_PATH` on Linux arm64 or musl hosts so Collie's
# `installed_browser_candidates` keeps falling back to `/usr/bin/chromium`.
prepare_browser_cache() {
  if [[ -n "${GOODFETCH_BROWSERS_PATH:-}" ]]; then
    return 0
  fi
  local host_os host_arch platform_key platform_folder pw_browsers pw_rev build digest
  host_os=$(uname -s)
  host_arch=$(uname -m)
  platform_key=""
  platform_folder=""
  case "$host_os:$host_arch" in
    Linux:x86_64)
      if [[ -r /usr/bin/ldd ]] && grep -aq 'GNU C Library' /usr/bin/ldd && ! grep -aq 'musl' /usr/bin/ldd; then
        platform_key="linux64"
        platform_folder="chrome-linux64"
      fi
      ;;
    Darwin:arm64)
      platform_key="mac-arm64"
      platform_folder="chrome-mac-arm64"
      ;;
    Darwin:x86_64)
      platform_key="mac-x64"
      platform_folder="chrome-mac-x64"
      ;;
    MINGW*:x86_64 | MSYS*:x86_64)
      platform_key="win64"
      platform_folder="chrome-win64"
      ;;
  esac
  if [[ -z "$platform_key" ]]; then
    return 0
  fi

  if [[ -n "${PLAYWRIGHT_BROWSERS_PATH:-}" ]]; then
    pw_browsers="$PLAYWRIGHT_BROWSERS_PATH"
    if command -v cygpath >/dev/null 2>&1; then
      pw_browsers=$(cygpath -u "$pw_browsers")
    fi
  else
    case "$host_os" in
      Darwin) pw_browsers="${HOME:?HOME must be set}/Library/Caches/ms-playwright" ;;
      MINGW* | MSYS*)
        [[ -n "${LOCALAPPDATA:-}" ]] || return 0
        pw_browsers="$(cygpath -u "$LOCALAPPDATA")/ms-playwright"
        ;;
      *) pw_browsers="${HOME:?HOME must be set}/.cache/ms-playwright" ;;
    esac
  fi

  pw_rev=$(sed -n 's/^const PLAYWRIGHT_REVISION: &str = "\([^"]*\)";$/\1/p' \
    "$root/crates/goodfetch-test-support/src/browsers.rs" | head -n 1 | tr -d '\r')
  build=$(jq -r '.chrome_for_testing.build' \
    "$root/crates/goodfetch-collie/src/pins.json" | tr -d '\r')
  digest=$(jq -r --arg p "$platform_key" '.chrome_for_testing.platforms[$p].digest' \
    "$root/crates/goodfetch-collie/src/pins.json" | tr -d '\r')
  if [[ -z "$pw_rev" || -z "$build" || "$build" == "null" || -z "$digest" || "$digest" == "null" ]]; then
    echo "error: could not resolve Chrome for Testing pin metadata for $platform_key" >&2
    return 1
  fi

  local src="$pw_browsers/chromium-$pw_rev/$platform_folder"
  if [[ ! -d "$src" ]]; then
    return 0
  fi

  local temp_root="${RUNNER_TEMP:-${TMPDIR:-/tmp}}"
  if command -v cygpath >/dev/null 2>&1; then
    temp_root=$(cygpath -u "$temp_root")
  fi
  local cache_root="${temp_root%/}/goodfetch-browsers-cache"
  local entry="$cache_root/browser/chrome-for-testing/$build"
  if [[ ! -f "$entry/entry.json" || ! -d "$entry/files/$platform_folder" ]]; then
    rm -rf "$entry"
    mkdir -p "$entry/files"
    if [[ "$host_os" == "Darwin" ]]; then
      if ! cp -cR "$src" "$entry/files/$platform_folder" 2>/dev/null; then
        rm -rf "$entry/files/$platform_folder"
        cp -a "$src" "$entry/files/$platform_folder"
      fi
    else
      if ! cp -al "$src" "$entry/files/$platform_folder" 2>/dev/null; then
        rm -rf "$entry/files/$platform_folder"
        cp -a "$src" "$entry/files/$platform_folder"
      fi
    fi
    touch "$entry/lock"
    local now
    now=$(date -u +%Y-%m-%dT%H:%M:%SZ)
    jq -n \
      --arg build "$build" \
      --arg digest "$digest" \
      --arg now "$now" \
      '{
        format_version: "0.1",
        artifact: {
          kind: "browser",
          name: "chrome-for-testing",
          build: $build
        },
        digest: $digest,
        installed_at: $now,
        used_at: $now
      }' >"$entry/entry.json"
  fi

  local export_path="$cache_root"
  if [[ "$host_os" == MINGW* || "$host_os" == MSYS* ]] && command -v cygpath >/dev/null 2>&1; then
    export_path=$(cygpath -w "$cache_root")
  fi
  export GOODFETCH_BROWSERS_PATH="$export_path"
}

to_native_path() {
  local path=$1
  case "$(uname -s)" in
    MINGW* | MSYS* | CYGWIN*)
      if command -v cygpath >/dev/null 2>&1; then
        cygpath -w "$path"
        return
      fi
      ;;
  esac
  printf '%s\n' "$path"
}

adapter_wheelhouse_native() {
  to_native_path "$root/target/release-suite/adapter-wheelhouse"
}

# Matches a full CPython version from GOODFETCH_PYTHONS (e.g. `3.14.2` or
# `3.14.2t`) against an optional GOODFETCH_PYTHON_FILTER (e.g. `3.14`, `3.14t`,
# or an exact version):
# - empty filter matches every version;
# - `<line>t` matches exact `<line>t` or `<line>.*t`;
# - non-`t` `<line>` matches exact `<line>` or `<line>.*` that does not end in `t`.
python_matches_filter() {
  local python=$1 filter=${2:-}
  [[ -z "$filter" ]] && return 0
  if [[ "$filter" == *t ]]; then
    local base=${filter%t}
    [[ "$python" == "$filter" || "$python" == "${base}."*t ]]
  else
    [[ "$python" != *t && ("$python" == "$filter" || "$python" == "${filter}."*) ]]
  fi
}

fetch_adapter_wheels() {
  local wheelhouse=$1 wheelhouse_native=$2 local_wheels_native=$3 python=${4:-}
  local locked="$wheelhouse/locked.txt"
  local external="$wheelhouse/external.txt"
  local locked_native external_native pyproject_native
  locked_native=$(to_native_path "$locked")
  external_native=$(to_native_path "$external")
  pyproject_native=$(to_native_path "$root/adapters/collie/langchain/pyproject.toml")
  local py_args=()
  if [[ -n "$python" ]]; then
    py_args=(--python "$python")
  fi
  # Resolve full transitive closure pinning the lowest direct langchain-core.
  # Pass `--no-sources` with the local workspace wheels via `--find-links` so
  # `uv pip compile` never relies on `[tool.uv.sources]` workspace discovery
  # (which breaks on Windows path canonicalization).
  uv pip compile --resolution lowest-direct --quiet --no-header --no-annotate \
    --no-sources --find-links "$local_wheels_native" \
    ${py_args[@]+"${py_args[@]}"} -o "$locked_native" \
    "$pyproject_native"
  tr -d '\r' <"$locked" \
    | grep -v -E '^(goodfetch[-_]collie|goodfetch[-_]collie[-_]client|goodfetch[-_]collie[-_]langchain|-e |file:|#|[[:space:]]*$)' \
    >"$external"
  uv run --frozen ${py_args[@]+"${py_args[@]}"} python -m pip download --quiet --only-binary=:all: \
    --dest "$wheelhouse_native" -r "$external_native"
  rm -f "$locked" "$external"
}

read_psi_avg10() {
  local file=$1
  if [[ ! -r "$file" ]]; then
    printf '0.00\n'
    return 0
  fi
  LC_ALL=C awk '
    $1 == "some" {
      for (i = 2; i <= NF; i++) {
        if (index($i, "avg10=") == 1) {
          print substr($i, 7)
          found = 1
          exit
        }
      }
    }
    END {
      if (!found) {
        print "0.00"
      }
    }
  ' "$file"
}

read_proc_uptime() {
  [[ -r /proc/uptime ]] || return 0
  LC_ALL=C awk '{ print $1; exit }' /proc/uptime
}

compute_elapsed_ms() {
  local before_uptime=$1 after_uptime=$2
  LC_ALL=C awk -v before="$before_uptime" -v after="$after_uptime" '
    BEGIN {
      if (before != "" && after != "") {
        delta_ms = ((after + 0) - (before + 0)) * 1000.0
        if (delta_ms > 0) {
          printf "%.1f\n", delta_ms
          exit
        }
      }
      print "1000.0"
    }
  '
}

# Matches `xtask/src/quiet_host.rs::parse_proc_stat_cpu`: aggregate `cpu `
# line, `idle = values[3] + values[4]` (idle + iowait), `total = sum(values)`.
read_proc_stat_cpu() {
  [[ -r /proc/stat ]] || return 0
  LC_ALL=C awk '
    $1 == "cpu" {
      n = 0
      total = 0
      for (i = 2; i <= NF; i++) {
        if ($i ~ /^[0-9]+$/) {
          n++
          vals[n] = $i + 0
          total += vals[n]
        }
      }
      if (n >= 4) {
        idle = vals[4] + (n >= 5 ? vals[5] : 0)
        printf "%.0f %.0f\n", idle, total
      }
      exit
    }
  ' /proc/stat
}

compute_cpu_idle_percent() {
  local before_stat=$1 after_stat=$2
  local before_idle="" before_total="" after_idle="" after_total=""
  read -r before_idle before_total <<<"$before_stat" || true
  read -r after_idle after_total <<<"$after_stat" || true
  LC_ALL=C awk \
    -v bi="$before_idle" -v bt="$before_total" \
    -v ai="$after_idle" -v at="$after_total" '
    BEGIN {
      if (bi == "" || bt == "" || ai == "" || at == "") {
        print "0.0"
        exit
      }
      total_delta = (at + 0) - (bt + 0)
      if (total_delta <= 0) {
        print "0.0"
        exit
      }
      idle_delta = (ai + 0) - (bi + 0)
      if (idle_delta < 0) idle_delta = 0
      pct = (idle_delta / total_delta) * 100.0
      if (pct > 100.0) pct = 100.0
      printf "%.1f\n", pct
    }
  '
}

# Matches `xtask/src/quiet_host.rs::read_disk_io_ms`: `/proc/diskstats`
# field 3 (device) and field 13 (`io_ms`), skipping `loop*` and `ram*`.
read_disk_io_ms() {
  [[ -r /proc/diskstats ]] || return 0
  LC_ALL=C awk '
    NF >= 13 && index($3, "loop") != 1 && index($3, "ram") != 1 && $13 ~ /^[0-9]+$/ {
      print $3, $13
    }
  ' /proc/diskstats
}

# Matches `xtask/src/quiet_host.rs::compute_disk_busy_percent`.
compute_disk_busy_percent() {
  local before_disk=$1 after_disk=$2 elapsed_ms=$3
  printf '%s\n---\n%s\n' "$before_disk" "$after_disk" | LC_ALL=C awk -v elapsed_ms="$elapsed_ms" '
    $0 == "---" { phase = 1; next }
    NF < 2 { next }
    phase == 0 {
      before[$1] = $2 + 0
      next
    }
    ($1 in before) {
      delta = ($2 + 0) - before[$1]
      if (delta < 0) delta = 0
      if (!seen || delta > max_delta) {
        max_delta = delta
        seen = 1
      }
    }
    END {
      if (!seen || elapsed_ms + 0 <= 0) {
        print "100.0"
        exit
      }
      busy = (max_delta / (elapsed_ms + 0)) * 100.0
      if (busy < 0) busy = 0
      if (busy > 100) busy = 100
      printf "%.1f\n", busy
    }
  '
}

# Matches `xtask/src/quiet_host.rs::parse_meminfo_available_percent`.
read_meminfo_available_percent() {
  if [[ ! -r /proc/meminfo ]]; then
    printf '0.0\n'
    return 0
  fi
  LC_ALL=C awk '
    $1 == "MemTotal:" && $2 ~ /^[0-9]+$/ { total = $2 + 0; has_total = 1 }
    $1 == "MemAvailable:" && $2 ~ /^[0-9]+$/ { avail = $2 + 0; has_avail = 1 }
    END {
      if (has_total && has_avail && total > 0) {
        printf "%.1f\n", (avail / total) * 100.0
      } else {
        print "0.0"
      }
    }
  ' /proc/meminfo
}

# Matches `xtask/src/quiet_host.rs::read_max_thermal_millic`.
read_max_thermal_millic() {
  local max_temp=0 zone_temp raw
  for zone_temp in /sys/class/thermal/thermal_zone*/temp; do
    [[ -r "$zone_temp" ]] || continue
    raw=$(LC_ALL=C awk '{ gsub(/[ \t\r\n]/, ""); print; exit }' "$zone_temp" 2>/dev/null || true)
    if [[ "$raw" =~ ^[0-9]+$ ]] && ((10#$raw > max_temp)); then
      max_temp=$((10#$raw))
    fi
  done
  printf '%s\n' "$max_temp"
}

settle_linux_host_for_rss() {
  [[ "$(uname -s)" == "Linux" ]] || return 0
  sync
  local elapsed=0
  local max_wait=60
  local before_uptime before_stat before_disk
  local after_uptime after_stat after_disk
  local elapsed_ms cpu_idle disk_busy cpu_psi io_psi mem_psi mem_avail max_temp thermal_note
  before_uptime=$(read_proc_uptime)
  before_stat=$(read_proc_stat_cpu)
  before_disk=$(read_disk_io_ms)
  while true; do
    sleep 1
    elapsed=$((elapsed + 1))
    after_uptime=$(read_proc_uptime)
    after_stat=$(read_proc_stat_cpu)
    after_disk=$(read_disk_io_ms)
    elapsed_ms=$(compute_elapsed_ms "$before_uptime" "$after_uptime")
    cpu_idle=$(compute_cpu_idle_percent "$before_stat" "$after_stat")
    disk_busy=$(compute_disk_busy_percent "$before_disk" "$after_disk" "$elapsed_ms")
    cpu_psi=$(read_psi_avg10 /proc/pressure/cpu)
    io_psi=$(read_psi_avg10 /proc/pressure/io)
    mem_psi=$(read_psi_avg10 /proc/pressure/memory)
    mem_avail=$(read_meminfo_available_percent)
    max_temp=$(read_max_thermal_millic)
    thermal_note=""
    if ((max_temp >= 85000)); then
      thermal_note=" thermal=${max_temp}mC"
    fi
    if LC_ALL=C awk \
      -v cpu_idle="$cpu_idle" \
      -v disk_busy="$disk_busy" \
      -v cpu_psi="$cpu_psi" \
      -v io_psi="$io_psi" \
      -v mem_psi="$mem_psi" \
      -v mem_avail="$mem_avail" \
      -v max_temp="$max_temp" \
      'BEGIN {
        if (cpu_idle + 0 < 92.0) exit 1
        if (disk_busy + 0 > 8.0) exit 1
        if (cpu_psi + 0 >= 1.50) exit 1
        if (io_psi + 0 >= 1.50) exit 1
        if (mem_psi + 0 >= 0.75) exit 1
        if (mem_avail + 0 < 16.0) exit 1
        if (max_temp + 0 >= 85000) exit 1
        exit 0
      }'; then
      echo "RSS host settle: calm after ${elapsed}s (cpu_idle=${cpu_idle}% disk_busy=${disk_busy}% mem_avail=${mem_avail}% PSI avg10 cpu=${cpu_psi}% io=${io_psi}% mem=${mem_psi}%)"
      return 0
    fi
    if ((elapsed >= max_wait)); then
      echo "RSS host settle: reached ${max_wait}s bound (cpu_idle=${cpu_idle}% disk_busy=${disk_busy}% mem_avail=${mem_avail}% PSI avg10 cpu=${cpu_psi}% io=${io_psi}% mem=${mem_psi}%${thermal_note}); proceeding to xtask rss measure" >&2
      return 0
    fi
    before_uptime=$after_uptime
    before_stat=$after_stat
    before_disk=$after_disk
  done
}

cell_cargo=(cargo)
if [[ "$target" == *-linux-musl ]]; then
  cell_cargo=("$root/ci/musl/cargo")
fi

prewarm_trybuild() {
  local prewarm_dir=$1 pkg=$2 manifest_rel=$3 test_name=$4
  local bin bin_posix bin_copy manifest_dir_native
  bin=$(
    "${cell_cargo[@]}" test --no-run --locked --target "$target" --profile ci-test \
      -p "$pkg" --test it --message-format=json \
      | jq -Rr 'fromjson? | objects | select(.reason == "compiler-artifact" and .target.name == "it" and .executable != null) | .executable' \
      | tail -n 1 | tr -d '\r'
  )
  if [[ -z "$bin" ]]; then
    echo "error: could not locate compiled test binary for $pkg (--test it)" >&2
    return 1
  fi
  bin_posix=$bin
  if command -v cygpath >/dev/null 2>&1; then
    bin_posix=$(cygpath -u "$bin")
  fi
  mkdir -p "$prewarm_dir/$pkg/deps"
  bin_copy="$prewarm_dir/$pkg/deps/$(basename "$bin_posix")"
  cp "$bin_posix" "$bin_copy"
  manifest_dir_native="$root/$manifest_rel"
  if command -v cygpath >/dev/null 2>&1; then
    manifest_dir_native=$(cygpath -w "$manifest_dir_native")
  fi
  local prewarm_env=(CARGO_MANIFEST_DIR="$manifest_dir_native")
  if [[ "$target" == *-linux-musl ]]; then
    prewarm_env+=(CARGO="$root/ci/musl/cargo")
  fi
  (
    cd "$root/$manifest_rel"
    env "${prewarm_env[@]}" "$bin_copy" --exact "$test_name"
  )
}

build_test_archive() {
  # A musl cell builds with the static musl toolchain (ADR 0024's note of
  # 2026-11-06): nextest runs its Cargo, ci/musl/cargo, through `CARGO`,
  # which `cargo nextest` would reset to Cargo itself; `test-tools` picks
  # it for the target.
  local nextest=(cargo nextest)
  local real_cargo=""
  if [[ "$target" == *-linux-musl ]]; then
    export_musl_trybuild_env
    real_cargo="$(rustup which cargo 2>/dev/null || command -v cargo)"
    export GOODFETCH_REAL_CARGO="$real_cargo"
    nextest=(env CARGO="$root/ci/musl/cargo" GOODFETCH_REAL_CARGO="$real_cargo" cargo-nextest nextest)
  fi
  "${nextest[@]}" archive --workspace --locked --target "$target" \
    --profile ci --cargo-profile ci-test --archive-file "$archive"
  # `test-tools` builds the `ci` executables itself, in one invocation of
  # their own (ADR 0094's note), so no `cargo build --workspace` of that
  # profile runs before it: its executables were built again and
  # overwritten there, and its xtask never ran (6.5 of the 15 minutes the
  # build took on the server on 2026-10-23).
  cargo run --quiet --locked --bin xtask -- test-tools build --cargo-profile ci-test \
    --target "$target" --out "$GOODFETCH_TEST_TOOLS"
  if [[ "$target" == *-linux-* ]]; then
    "${cell_cargo[@]}" build --locked --profile ci-test --target "$target" -p goodfetch-mcp-fixture-server
  fi
  "${cell_cargo[@]}" build --locked --profile ci-test --target "$target" -p goodfetch-plugin-sink-mongodb
  cargo run --quiet --locked --bin xtask -- quarantine exclude >"$exclusions"
  # Pre-warm `goodfetch-foxhound-compile-fail` and `goodfetch-collie-client`'s
  # `target/tests/trybuild` projects once before the deny without nextest's
  # 300s per-test kill, so heavy crates (`libduckdb-sys`, `ring`, `reqwest`,
  # etc.) compile once during `build` and all compile-fail tests run cleanly
  # from the warm trybuild cache under `rust` (#412).
  # Invoke each compiled `it` binary from a fresh temporary directory with no
  # sibling `.fingerprint` directory so `trybuild::features::find()` returns
  # `None`, matching `cargo nextest run --archive-file --extract-to` 1-for-1
  # (invoking via `cargo test` next to `.fingerprint` passes
  # `--no-default-features --features ...`, causing a full cold rebuild on
  # every OS during `rust`).
  (
    prewarm_dir=$(mktemp -d)
    trap 'rm -rf "$prewarm_dir"' EXIT
    prewarm_trybuild "$prewarm_dir" goodfetch-foxhound-compile-fail \
      crates/foxhound/goodfetch-foxhound-compile-fail \
      compile_fail::crawl::a_non_send_handler_and_a_misspelled_label_do_not_compile
    prewarm_trybuild "$prewarm_dir" goodfetch-collie-client \
      crates/goodfetch-collie-client \
      compile_fail::ai_work::taking_an_answer_without_how_the_work_ended_does_not_compile
  )
  # Every test executable is now inside `tests.tar.zst`, and the top-level
  # test tools live in `target/$target/ci-test/`; drop duplicate executables
  # in `deps/` before building the `ci` profile while keeping `.rlib`/`.rmeta`
  # and build-script outputs intact for `cargo test --doc`.
  if [[ -d "target/$target/ci-test/deps" ]]; then
    find "target/$target/ci-test/deps" -maxdepth 1 -type f \
      ! -name '*.rlib' ! -name '*.rmeta' ! -name '*.a' ! -name '*.so' \
      ! -name '*.dylib' ! -name '*.dll' ! -name '*.lib' ! -name '*.d' \
      -delete
    find "target/$target/ci-test/deps" -maxdepth 1 -type d -name '*.dSYM' -exec rm -rf {} +
  fi
  rm -rf "target/$target/ci-test/examples" "target/$target/ci-test/incremental" \
    "target/ci-test/incremental"
}

build_ci_binaries() {
  if [[ "$target" == *-linux-musl ]]; then
    export_musl_trybuild_env
    export GOODFETCH_REAL_CARGO="${GOODFETCH_REAL_CARGO:-$(rustup which cargo 2>/dev/null || command -v cargo)}"
  fi
  local ci_build_jobs="${CARGO_BUILD_JOBS:-}"
  if [[ -z "$ci_build_jobs" ]]; then
    local cpus=2
    if command -v nproc >/dev/null 2>&1; then
      cpus=$(nproc 2>/dev/null || echo 2)
    elif command -v sysctl >/dev/null 2>&1; then
      cpus=$(sysctl -n hw.ncpu 2>/dev/null || echo 2)
    elif [[ -n "${NUMBER_OF_PROCESSORS:-}" ]]; then
      cpus=$NUMBER_OF_PROCESSORS
    fi
    # Cap `*-linux-musl` (16 GiB thin-LTO RSS) and `aarch64-apple-darwin`
    # (7 GiB `macos-15` swap-thrash prevention; `codegen-units=16` still
    # saturates all 3 cores) at 2 parallel Cargo jobs.
    if [[ "$target" == *-linux-musl || "$target" == aarch64-apple-darwin ]] || ((cpus <= 2)); then
      ci_build_jobs=2
    else
      ci_build_jobs=3
    fi
  fi
  CARGO_BUILD_JOBS="$ci_build_jobs" cargo run --quiet --locked --bin xtask -- test-tools build \
    --cargo-profile ci --target "$target" \
    --tool collie --tool foxhound --tool proving_ground --out "$rss_tools"
}

pack_manifest_rel_path() {
  local abs_path=$1 pwd_logical=$2 pwd_physical=$3
  local norm rel_path
  abs_path=${abs_path%$'\r'}
  if [[ "$target" == *-windows-* ]]; then
    norm="${abs_path//\\//}"
    if [[ "$norm" != */target/* ]]; then
      echo "error: manifest path $abs_path has no /target/ segment" >&2
      return 1
    fi
    rel_path="target/${norm#*/target/}"
  else
    rel_path="${abs_path#"$pwd_logical/"}"
    if [[ "$rel_path" == "$abs_path" ]]; then
      rel_path="${abs_path#"$pwd_physical/"}"
    fi
    if [[ "$rel_path" == "$abs_path" ]]; then
      echo "error: manifest path $abs_path is outside workspace $pwd_physical" >&2
      return 1
    fi
  fi
  if [[ ! -f "$rel_path" ]]; then
    echo "error: manifest executable missing: $rel_path" >&2
    return 1
  fi
  printf '%s\n' "$rel_path"
}

rewrite_and_verify_manifest() {
  local manifest=$1
  if [[ ! -f "$manifest" ]]; then
    echo "error: missing $manifest after unpack" >&2
    return 1
  fi
  local tmp="$manifest.tmp"
  if [[ "$target" == *-windows-* ]]; then
    local win_root
    win_root=$(cygpath -w "$(pwd -P)")
    jq --arg root "$win_root" \
      'with_entries(.value |= (gsub("\\\\"; "/") | sub("^.*/target/"; ($root | gsub("\\\\"; "/")) + "/target/") | gsub("/"; "\\")))' \
      "$manifest" >"$tmp"
    mv "$tmp" "$manifest"
    while IFS= read -r exe; do
      exe=${exe%$'\r'}
      if [[ ! -f "$exe" ]]; then
        echo "error: missing tool from $manifest: $exe" >&2
        return 1
      fi
    done < <(jq -r '.[]' "$manifest")
  else
    local physical_root
    physical_root=$(pwd -P)
    jq --arg root "$physical_root" 'with_entries(.value |= sub("^.*/target/"; $root + "/target/"))' "$manifest" >"$tmp"
    mv "$tmp" "$manifest"
    while IFS= read -r exe; do
      if [[ ! -x "$exe" ]]; then
        echo "error: missing or non-executable tool from $manifest: $exe" >&2
        return 1
      fi
    done < <(jq -r '.[]' "$manifest")
  fi
}

create_handoff_tar() {
  local out_tar=$1
  shift
  if [[ "$(uname -s)" == "Darwin" ]]; then
    COPYFILE_DISABLE=1 tar -cf "$out_tar" "$@"
  else
    tar -cf "$out_tar" "$@"
  fi
  ls -lh "$out_tar"
}

# Runs `xtask` preferring `GOODFETCH_XTASK_BIN`, the unpacked cell
# `target/$target/ci-test/xtask`, or an already-built `debug/xtask` before
# falling back to `cargo run --quiet --locked --bin xtask --`.
run_xtask() {
  local xtask_suffix=""
  [[ "$target" == *-windows-* ]] && xtask_suffix=.exe
  if [[ -n "${GOODFETCH_XTASK_BIN:-}" && -x "$GOODFETCH_XTASK_BIN" ]]; then
    "$GOODFETCH_XTASK_BIN" "$@"
    return
  fi
  local candidate="target/$target/ci-test/xtask${xtask_suffix}"
  if [[ -x "$candidate" || (-n "$xtask_suffix" && -f "$candidate") ]]; then
    "$candidate" "$@"
    return
  fi
  local target_dir="${CARGO_TARGET_DIR:-$root/target}"
  if command -v cygpath >/dev/null 2>&1; then
    target_dir=$(cygpath -u "$target_dir")
  fi
  candidate="${target_dir%/}/debug/xtask${xtask_suffix}"
  if [[ -x "$candidate" || (-n "$xtask_suffix" && -f "$candidate") ]]; then
    "$candidate" "$@"
    return
  fi
  cargo run --quiet --locked --bin xtask -- "$@"
}

# Appends `(cell, runner, test_id, commit, run_url)` rows to
# `target/junit/release-flake-audit.{tsv,json}` after an ADR 0064 audited 1x
# targeted retry turns a failing test green (`FAIL -> PASS`).
record_release_flake_audit() {
  local runner=$1 inspect_json=$2
  local commit run_url audit_tsv audit_json new_entries tmp_json id_summary
  commit=$(git rev-parse HEAD 2>/dev/null || printf 'unknown')
  run_url=""
  if [[ -n "${GITHUB_RUN_ID:-}" && -n "${GITHUB_REPOSITORY:-}" ]]; then
    run_url="${GITHUB_SERVER_URL:-https://github.com}/${GITHUB_REPOSITORY}/actions/runs/${GITHUB_RUN_ID}"
  fi
  audit_tsv="target/junit/release-flake-audit.tsv"
  audit_json="target/junit/release-flake-audit.json"
  mkdir -p target/junit
  if [[ ! -f "$audit_tsv" ]]; then
    printf 'cell\trunner\ttest_id\tcommit\trun_url\n' >"$audit_tsv"
  fi
  jq -r --arg cell "$cell" --arg runner "$runner" --arg commit "$commit" --arg run_url "$run_url" \
    '.ids[] | [$cell, $runner, ., $commit, $run_url] | map(gsub("[\t\r\n]"; " ")) | @tsv' \
    <<<"$inspect_json" >>"$audit_tsv"
  new_entries=$(jq --arg cell "$cell" --arg runner "$runner" --arg commit "$commit" --arg run_url "$run_url" \
    '[.ids[] | {cell: $cell, runner: $runner, test_id: ., commit: $commit, run_url: $run_url}]' \
    <<<"$inspect_json")
  tmp_json="${audit_json}.tmp.$$"
  if [[ -f "$audit_json" ]]; then
    jq --argjson added "$new_entries" '. + $added' "$audit_json" >"$tmp_json"
  else
    printf '%s\n' "$new_entries" >"$tmp_json"
  fi
  mv "$tmp_json" "$audit_json"
  id_summary=$(jq -r '.ids | join(", ")' <<<"$inspect_json")
  echo "warning[adr-0064-release-retry-fail-to-pass] cell=$cell runner=$runner tests=[$id_summary] (merged into final JUnit; raw attempts in target/junit/raw-attempts/; recorded in $audit_json)" >&2
}

# Finalizes an ADR 0064 1x targeted retry: archives attempt 2, merges attempt 1
# + attempt 2 into `final_junit` via `xtask release-suite merge-retry-junit` so
# all other passing tests remain intact, records `release-flake-audit.{tsv,json}`,
# and returns 0. On attempt-2 or merge failure, archives attempt 2 if present,
# restores attempt 1 into `final_junit`, and returns 1.
finalize_release_retry() {
  local runner=$1 stem=$2 final_junit=$3 attempt1_xml=$4 retry_status=$5 inspect_json=$6
  local attempt2_xml="target/junit/raw-attempts/${stem}-attempt-2.xml"
  local merge_tmp="${final_junit}.merged.$$"
  local id_summary
  id_summary=$(jq -r '.ids | join(", ")' <<<"$inspect_json")
  if [[ -f "$final_junit" ]]; then
    cp "$final_junit" "$attempt2_xml"
  fi
  if [[ $retry_status -eq 0 && -f "$attempt2_xml" ]]; then
    if run_xtask release-suite merge-retry-junit --runner "$runner" \
      --attempt1 "$attempt1_xml" --attempt2 "$attempt2_xml" --out "$merge_tmp"; then
      mv "$merge_tmp" "$final_junit"
      record_release_flake_audit "$runner" "$inspect_json"
      return 0
    fi
    rm -f "$merge_tmp"
    echo "Release retry merge failed for $runner ($stem) [$id_summary]; restoring attempt-1 JUnit and failing" >&2
  else
    echo "Release 1x targeted retry FAILED for $runner ($stem) [$id_summary]; failing normally" >&2
  fi
  cp "$attempt1_xml" "$final_junit"
  return 1
}

# ADR 0064 audited 1x targeted retry for Vitest (`1..=2` isolated failures).
# Runs without `--shard` or quarantine `--testNamePattern` (attempt 1 already
# applied both, and the retry passes an anchored inclusion `--testNamePattern`).
retry_vitest_once() {
  local folder=$1 primary_node=$2 final_junit=$3 stem=$4
  shift 4
  [[ -f "$final_junit" ]] || return 1
  local inspect_json
  if ! inspect_json=$(run_xtask release-suite inspect-failures --runner vitest --junit "$final_junit"); then
    return 1
  fi
  mkdir -p target/junit/raw-attempts
  local attempt1_xml="target/junit/raw-attempts/${stem}-attempt-1.xml"
  cp "$final_junit" "$attempt1_xml"
  rm -f "$final_junit" "target/junit/raw-attempts/${stem}-attempt-2.xml"
  local retry_args=() arg
  while IFS= read -r arg; do
    retry_args+=("$arg")
  done < <(jq -r '.args[]' <<<"$inspect_json" | tr -d '\r')
  local id_summary
  id_summary=$(jq -r '.ids | join(", ")' <<<"$inspect_json")
  echo "Release: isolated failure(s) in vitest ($stem) [$id_summary]; running ADR 0064 audited 1x targeted retry" >&2
  local retry_status=0
  PATH="$folder:$PATH" GOODFETCH_SMOKE_PRIMARY_NODE="$primary_node" \
    pnpm exec vitest run ${@+"$@"} \
    --outputFile.junit="$final_junit" \
    ${retry_args[@]+"${retry_args[@]}"} || retry_status=$?
  finalize_release_retry vitest "$stem" "$final_junit" "$attempt1_xml" "$retry_status" "$inspect_json"
}

# ADR 0064 audited 1x targeted retry for Playwright (`1..=2` isolated failures).
# Runs without `--shard` or `--pass-with-no-tests` so a broken filter fails closed.
retry_playwright_once() {
  local folder=$1 exclude_docs_site=$2 docs_site_prebuilt=$3 final_junit=$4 stem=$5
  shift 5
  [[ -f "$final_junit" ]] || return 1
  local inspect_json
  if ! inspect_json=$(run_xtask release-suite inspect-failures --runner playwright --junit "$final_junit"); then
    return 1
  fi
  mkdir -p target/junit/raw-attempts
  local attempt1_xml="target/junit/raw-attempts/${stem}-attempt-1.xml"
  cp "$final_junit" "$attempt1_xml"
  rm -f "$final_junit" "target/junit/raw-attempts/${stem}-attempt-2.xml"
  local retry_args=() arg
  while IFS= read -r arg; do
    retry_args+=("$arg")
  done < <(jq -r '.args[]' <<<"$inspect_json" | tr -d '\r')
  local id_summary
  id_summary=$(jq -r '.ids | join(", ")' <<<"$inspect_json")
  echo "Release: isolated failure(s) in playwright ($stem) [$id_summary]; running ADR 0064 audited 1x targeted retry" >&2
  local retry_status=0
  if [[ "$docs_site_prebuilt" == "1" ]]; then
    GOODFETCH_DOCS_SITE_PREBUILT=1 \
      PLAYWRIGHT_JUNIT_OUTPUT_FILE="$final_junit" \
      pnpm exec playwright test \
      --project=docs-site --project=docs-site-firefox --project=docs-site-webkit \
      ${@+"$@"} ${retry_args[@]+"${retry_args[@]}"} || retry_status=$?
  else
    PATH="$folder:$PATH" GOODFETCH_EXCLUDE_DOCS_SITE="$exclude_docs_site" \
      PLAYWRIGHT_JUNIT_OUTPUT_FILE="$final_junit" \
      pnpm exec playwright test \
      ${@+"$@"} ${retry_args[@]+"${retry_args[@]}"} || retry_status=$?
  fi
  finalize_release_retry playwright "$stem" "$final_junit" "$attempt1_xml" "$retry_status" "$inspect_json"
}

# ADR 0064 audited 1x targeted retry for pytest (`1..=2` isolated failures).
# Runs directly on the exact failing node IDs (omitting `-n auto`), treating
# only exit code 0 (never exit 5 / no tests collected) as pass.
retry_pytest_once() {
  local python=$1 final_junit=$2 stem=$3
  shift 3
  [[ -f "$final_junit" ]] || return 1
  local inspect_json
  if ! inspect_json=$(run_xtask release-suite inspect-failures --runner pytest --junit "$final_junit"); then
    return 1
  fi
  mkdir -p target/junit/raw-attempts
  local attempt1_xml="target/junit/raw-attempts/${stem}-attempt-1.xml"
  cp "$final_junit" "$attempt1_xml"
  rm -f "$final_junit" "target/junit/raw-attempts/${stem}-attempt-2.xml"
  local retry_args=() arg
  while IFS= read -r arg; do
    retry_args+=("$arg")
  done < <(jq -r '.args[]' <<<"$inspect_json" | tr -d '\r')
  local id_summary
  id_summary=$(jq -r '.ids | join(", ")' <<<"$inspect_json")
  echo "Release: isolated failure(s) in pytest ($stem) [$id_summary]; running ADR 0064 audited 1x targeted retry" >&2
  local retry_cmd=(uv run --frozen --python "$python")
  local extra_args=()
  case "$python" in
    *t)
      retry_cmd=(env PYTHON_GIL=0 "${retry_cmd[@]}" --no-group langchain)
      extra_args=(
        --ignore=adapters/collie/langchain
        --ignore=adapters/foxhound/langchain
      )
      ;;
  esac
  local retry_status=0
  "${retry_cmd[@]}" pytest ${@+"$@"} \
    ${extra_args[@]+"${extra_args[@]}"} \
    --junitxml="$final_junit" \
    ${retry_args[@]+"${retry_args[@]}"} || retry_status=$?
  finalize_release_retry pytest "$stem" "$final_junit" "$attempt1_xml" "$retry_status" "$inspect_json"
}

case "$part" in
  build)
    build_test_archive
    build_ci_binaries
    # Only the top-level `ci` executables in `target/$target/ci/` are read by
    # `size` and `rss`. On Unix runners, remove `ci` intermediate build trees
    # to maximize disk headroom before test execution. On Windows
    # (`*-pc-windows-*`), keep `ci` deps/build/incremental/.fingerprint on the
    # 120 GB Dev Drive so `rust-cache` preserves the `[profile.ci]` build
    # across runs (#412).
    if [[ "$target" != *-pc-windows-* ]]; then
      rm -rf "target/$target/ci/deps" "target/$target/ci/build" \
        "target/$target/ci/examples" "target/$target/ci/incremental" \
        "target/$target/ci/.fingerprint" \
        "target/ci/deps" "target/ci/build" "target/ci/incremental" "target/ci/.fingerprint"
    else
      rm -rf "target/$target/ci/examples"
    fi
    ;;
  build-tests)
    build_test_archive
    ;;
  build-bins)
    build_ci_binaries
    rm -rf "target/$target/ci/examples"
    ;;
  tools)
    cargo run --quiet --locked --bin xtask -- test-tools build --cargo-profile ci-test \
      --target "$target" --out "$GOODFETCH_TEST_TOOLS"
    if [[ "$target" == *-linux-* ]]; then
      "${cell_cargo[@]}" build --locked --profile ci-test --target "$target" -p goodfetch-mcp-fixture-server
    fi
    "${cell_cargo[@]}" build --locked --profile ci-test --target "$target" -p goodfetch-plugin-sink-mongodb
    cargo run --quiet --locked --bin xtask -- quarantine exclude >"$exclusions"
    ;;
  size)
    tree=$(git rev-parse 'HEAD^{tree}')
    if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
      echo "tree=$tree" >>"$GITHUB_OUTPUT"
      if [[ "${GITHUB_EVENT_NAME:-}" == "merge_group" || "${GITHUB_REF:-}" == "refs/heads/main" ]]; then
        echo "save=true" >>"$GITHUB_OUTPUT"
      else
        echo "save=false" >>"$GITHUB_OUTPUT"
      fi
    fi
    mkdir -p target/release-suite/archives target/release-suite/crates target/release-suite/oci
    suffix=""
    [[ "$target" == *-windows-* ]] && suffix=.exe
    for product in collie foxhound; do
      exe="target/$target/ci/goodfetch-$product$suffix"
      if [[ -f "$exe" ]]; then
        tar -cJf "target/release-suite/archives/goodfetch-$product-$target.tar.xz" \
          -C "target/$target/ci" "goodfetch-$product$suffix"
      fi
    done
    size_mode=${GOODFETCH_SIZE_MODE:-estimate}
    if [[ "$size_mode" == "increase" ]]; then
      # Package published crates once on linux-x64-gnu for the 8 MiB ceiling check (ADR 0057).
      if [[ "$cell" == "linux-x64-gnu" ]]; then
        for pkg in goodfetch-collie-client goodfetch-collie goodfetch-foxhound; do
          cargo package --locked --no-verify --allow-dirty -p "$pkg" --target-dir target/release-suite/package-crates >/dev/null
        done
        cp target/release-suite/package-crates/package/*.crate target/release-suite/crates/
      fi
      # Export both Products' 5 OCI image tag manifests on Linux x64 and arm64 (+3 MB check, issue 204).
      if [[ "$target" == *-unknown-linux-musl ]]; then
        arch="amd64"
        [[ "$target" == aarch64-* ]] && arch="arm64"
        oci_ctx="target/release-suite/oci-ctx-$arch"
        rm -rf "$oci_ctx"
        mkdir -p "$oci_ctx/bin/$arch" "$oci_ctx/clean-up-rules" \
          "$oci_ctx/browsers/default" "$oci_ctx/browsers/full" \
          "$oci_ctx/sdk/npm/collie" "$oci_ctx/sdk/npm/foxhound" \
          "$oci_ctx/sdk/wheels/collie" "$oci_ctx/sdk/wheels/foxhound"
        cp "target/$target/ci/goodfetch-collie" "$oci_ctx/bin/$arch/goodfetch-collie"
        cp "target/$target/ci/goodfetch-foxhound" "$oci_ctx/bin/$arch/goodfetch-foxhound"
        cp -R crates/goodfetch-clean-up-rules/rules/. "$oci_ctx/clean-up-rules/"
        for product in collie foxhound; do
          for tag in default slim full node python; do
            oci_tar="target/release-suite/oci/$product-$tag.oci.tar"
            docker buildx build \
              --platform "linux/$arch" \
              --file packaging/oci/Containerfile \
              --target "$tag" \
              --build-arg "PRODUCT_EXECUTABLE=goodfetch-$product" \
              --build-arg "PRODUCT_KEY=$product" \
              --output "type=oci,dest=$oci_tar" \
              "$oci_ctx"
            # Extract the image manifest JSON from the OCI layout archive for `xtask size`.
            tmp_oci="target/release-suite/oci/extract-$product-$tag"
            rm -rf "$tmp_oci" && mkdir -p "$tmp_oci"
            tar -xf "$oci_tar" -C "$tmp_oci"
            digest=$(jq -r '.manifests[0].digest | sub("^sha256:"; "")' "$tmp_oci/index.json")
            cp "$tmp_oci/blobs/sha256/$digest" "target/release-suite/oci/$product-$tag.manifest.json"
            rm -rf "$tmp_oci" "$oci_tar"
          done
        done
      fi
    fi
    ci/release/size-manifest.sh "$target" >target/release-suite/size-files.toml
    size_args=(--files target/release-suite/size-files.toml --save "target/release-suite/size-report-$tree-$target.json")
    if [[ "$size_mode" == "increase" ]]; then
      main_report="${GOODFETCH_SIZE_MAIN_REPORT:-}"
      if [[ -z "$main_report" && -n "${GH_TOKEN:-}" && -n "${GITHUB_REPOSITORY:-}" ]]; then
        if main_tree=$(git rev-parse --verify --quiet 'origin/main^{tree}' 2>/dev/null); then
          artifact_name="size-report-${main_tree}-${target}"
          candidate="target/release-suite/${artifact_name}.json"
          artifact_id=$(
            gh api "repos/${GITHUB_REPOSITORY}/actions/artifacts?name=${artifact_name}&per_page=1" \
              --jq '.artifacts[0].id // empty' 2>/dev/null || true
          )
          if [[ -n "$artifact_id" ]]; then
            tmp_zip="target/release-suite/${artifact_name}.zip"
            if gh api "repos/${GITHUB_REPOSITORY}/actions/artifacts/${artifact_id}/zip" >"$tmp_zip" 2>/dev/null; then
              unzip -oq "$tmp_zip" -d target/release-suite/ || true
              [[ -f "$candidate" ]] && main_report="$candidate"
            fi
            rm -f "$tmp_zip"
          fi
        fi
      fi
      if [[ -n "$main_report" && -f "$main_report" ]]; then
        size_args+=(--main-report "$main_report" --main origin/main)
      fi
      size_pr="${GOODFETCH_SIZE_PR:-}"
      if [[ -z "$size_pr" && -n "${GH_TOKEN:-}" && -n "${GITHUB_REPOSITORY:-}" ]]; then
        size_pr=$(
          gh api "repos/${GITHUB_REPOSITORY}/commits/$(git rev-parse HEAD)/pulls" \
            --jq '.[0].number // empty' 2>/dev/null || true
        )
      fi
      if [[ -n "$size_pr" ]]; then
        size_args+=(--pull-request "$size_pr")
      fi
      cargo run --quiet --locked --bin xtask -- size increase "${size_args[@]}"
    else
      cargo run --quiet --locked --bin xtask -- size estimate "${size_args[@]}"
    fi
    # A musl cell's executables, both Products', are static-PIEs with
    # packed relocations (ADR 0024's note of 2026-11-12); the other cells'
    # are not read.
    cargo run --quiet --locked --bin xtask -- static-pie --target "$target" \
      --files target/release-suite/size-files.toml
    ;;
  rust)
    # Each test leaves its exercise record here, which `just features-audit`
    # reads after this step with nextest's JUnit file (ADR 0072), so it
    # judges the tests this run ran; a run starts with neither.
    rm -rf target/test-records target/nextest/ci/junit.xml
    export GOODFETCH_TEST_RECORDS="$root/target/test-records"
    status=0
    skipped=()
    while IFS= read -r argument; do skipped+=("$argument"); done < <(skip nextest)
    # The crates whose Pre-merge unit a hosted run passed on this tree
    # (ci/release/reuse.sh, #3384) run neither their tests nor their
    # doctests again. On cells other than `linux-x64-gnu`, skip `xtask`'s
    # self-tests (covered on `linux-x64-gnu`; the `xtask` binary itself stays
    # built and packed for CI steps).
    nextest_exclusions=()
    filter=()
    excluded=()
    for krate in ${GOODFETCH_RELEASE_REUSED:-}; do
      nextest_exclusions+=("package($krate)")
      excluded+=(--exclude "$krate")
    done
    if [[ -n "${GOODFETCH_RELEASE_REUSED:-}" ]]; then
      echo "Release: skipping the tests of the crates a hosted run passed on this tree: ${GOODFETCH_RELEASE_REUSED}"
    fi
    if [[ "$cell" != "linux-x64-gnu" ]]; then
      nextest_exclusions+=("package(xtask)")
      excluded+=(--exclude xtask)
      echo "Release: skipping xtask self-tests on $cell (covered on linux-x64-gnu; xtask binary stays built)"
    fi
    if [[ ${#nextest_exclusions[@]} -gt 0 ]]; then
      joined=$(printf ' | %s' "${nextest_exclusions[@]}")
      filter=(-E "not (${joined:3})")
    fi
    rm -rf "target/$target/ci/deps" "target/$target/ci/build" \
      "target/$target/ci/examples" "target/$target/ci/incremental" \
      "target/$target/ci/.fingerprint" \
      target/ci/deps target/ci/build target/ci/incremental target/ci/.fingerprint \
      target/lazyfs/work
    df -h || true
    # On musl targets, export the Zig C/C++/linker wrapper env and run nextest
    # with `CARGO=ci/musl/cargo` (matching `build`) so `trybuild` compile-fail
    # tests compile and link without host `*-linux-musl-gcc`.
    nextest=(cargo nextest)
    if [[ "$target" == *-linux-musl ]]; then
      export_musl_trybuild_env
      real_cargo="$(rustup which cargo 2>/dev/null || command -v cargo)"
      export GOODFETCH_REAL_CARGO="$real_cargo"
      nextest=(env CARGO="$root/ci/musl/cargo" GOODFETCH_REAL_CARGO="$real_cargo" cargo-nextest nextest)
    fi
    # macOS fork integration tests (`sdk::fork`, `notebooks_and_forks`) fork a
    # multi-threaded test binary linked against Objective-C/Security frameworks;
    # `libobjc` reads this before `main()`, while `TestEnv` clears env for
    # spawned product children.
    if [[ "$target" == *-apple-darwin ]]; then
      export OBJC_DISABLE_INITIALIZE_FORK_SAFETY=YES
    fi
    # Stage 1 prebuilds `goodfetch-plugin-sink-mongodb` into
    # `target/$target/ci-test/`, outside `tests.tar.zst`; export
    # `GOODFETCH_SINK_PROCESS_DIR` so extracted nextest binaries find it via
    # `default_search_dirs()` without falling back to a cold `cargo build`
    # under egress deny (#412).
    if [[ -d "$root/target/$target/ci-test" ]]; then
      sink_process_dir="$root/target/$target/ci-test"
      case "$(uname -s)" in
        MINGW* | MSYS* | CYGWIN*)
          if command -v cygpath >/dev/null 2>&1; then
            sink_process_dir=$(cygpath -w "$sink_process_dir")
          fi
          ;;
      esac
      export GOODFETCH_SINK_PROCESS_DIR="$sink_process_dir"
    fi
    extract_dir=$(mktemp -d)
    trap '[[ -n "${extract_dir:-}" ]] && rm -rf "$extract_dir"' EXIT
    extract_dir_native=$extract_dir
    if command -v cygpath >/dev/null 2>&1; then
      extract_dir_native=$(cygpath -m "$extract_dir")
    fi
    nextest_status=0
    GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA="$extract_dir_native/target/nextest/binaries-metadata.json" \
      GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA="$extract_dir_native/target/nextest/cargo-metadata.json" \
      GOODFETCH_GATE_RUNTIME_NEXTEST_TARGET_DIR_REMAP="$extract_dir_native/target" \
      "${nextest[@]}" run --archive-file "$archive" --extract-to "$extract_dir_native" --workspace-remap . \
      --profile ci --partition "hash:$shard" ${filter[@]+"${filter[@]}"} ${skipped[@]+"${skipped[@]}"} || nextest_status=$?
    rm -rf "$extract_dir"
    extract_dir=""
    if [[ $nextest_status -ne 0 && -f target/nextest/ci/junit.xml ]]; then
      if inspect_json=$(run_xtask release-suite inspect-failures --runner nextest --junit target/nextest/ci/junit.xml); then
        mkdir -p target/junit/raw-attempts
        attempt1_xml="target/junit/raw-attempts/nextest-$cell-attempt-1.xml"
        cp target/nextest/ci/junit.xml "$attempt1_xml"
        rm -f target/nextest/ci/junit.xml "target/junit/raw-attempts/nextest-$cell-attempt-2.xml"
        retry_args=()
        while IFS= read -r arg; do
          retry_args+=("$arg")
        done < <(jq -r '.args[]' <<<"$inspect_json" | tr -d '\r')
        id_summary=$(jq -r '.ids | join(", ")' <<<"$inspect_json")
        echo "Release: isolated failure(s) in nextest (nextest-$cell) [$id_summary]; running ADR 0064 audited 1x targeted retry" >&2
        extract_dir=$(mktemp -d)
        extract_dir_native=$extract_dir
        if command -v cygpath >/dev/null 2>&1; then
          extract_dir_native=$(cygpath -m "$extract_dir")
        fi
        retry_status=0
        NEXTEST_NO_TESTS=fail \
          GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA="$extract_dir_native/target/nextest/binaries-metadata.json" \
          GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA="$extract_dir_native/target/nextest/cargo-metadata.json" \
          GOODFETCH_GATE_RUNTIME_NEXTEST_TARGET_DIR_REMAP="$extract_dir_native/target" \
          "${nextest[@]}" run --archive-file "$archive" --extract-to "$extract_dir_native" --workspace-remap . \
          --profile ci ${retry_args[@]+"${retry_args[@]}"} || retry_status=$?
        rm -rf "$extract_dir"
        extract_dir=""
        if finalize_release_retry nextest "nextest-$cell" "target/nextest/ci/junit.xml" "$attempt1_xml" "$retry_status" "$inspect_json"; then
          nextest_status=0
        fi
      fi
    fi
    [[ $nextest_status -ne 0 ]] && status=$nextest_status
    [[ -f target/nextest/ci/junit.xml ]] && cp target/nextest/ci/junit.xml "target/junit/nextest-$cell.xml"
    # Reclaim transient `target/tests` build trees (incl. `trybuild`) and
    # (except on `linux-x64-gnu`, where `lazyfs` still reads the archive)
    # `tests.tar.zst` while keeping `target/$target/ci-test` intact for
    # `cargo test --doc`.
    rm -rf target/tests
    if [[ "$cell" != "linux-x64-gnu" || "$shard" != 1/* ]]; then
      rm -f "$archive"
    fi
    # nextest's archive holds no doctests; the first shard runs them unless
    # the build stage already ran `ci/release/cell.sh doctests`
    # (`GOODFETCH_SKIP_DOCTESTS=1`, #412).
    if [[ "$shard" == 1/* && "${GOODFETCH_SKIP_DOCTESTS:-0}" != "1" ]]; then
      "${cell_cargo[@]}" test --workspace ${excluded[@]+"${excluded[@]}"} --locked --doc --target "$target" --profile ci-test || status=$?
    fi
    exit "$status"
    ;;
  doctests)
    excluded=()
    for krate in ${GOODFETCH_RELEASE_REUSED:-}; do
      excluded+=(--exclude "$krate")
    done
    if [[ "$cell" != "linux-x64-gnu" ]]; then
      excluded+=(--exclude xtask)
    fi
    if [[ "$target" == *-linux-musl ]]; then
      export_musl_trybuild_env
      export GOODFETCH_REAL_CARGO="${GOODFETCH_REAL_CARGO:-$(rustup which cargo 2>/dev/null || command -v cargo)}"
    fi
    if [[ "$target" == *-apple-darwin ]]; then
      export OBJC_DISABLE_INITIALIZE_FORK_SAFETY=YES
    fi
    "${cell_cargo[@]}" test --workspace ${excluded[@]+"${excluded[@]}"} --locked --doc --target "$target" --profile ci-test
    ;;
  lazyfs)
    export GOODFETCH_LAZYFS="$root/target/lazyfs/bin/lazyfs"
    [[ -x "$GOODFETCH_LAZYFS" ]] || {
      echo "error: $GOODFETCH_LAZYFS is missing; run ci/host/lazyfs.sh before the deny" >&2
      exit 2
    }
    status=0
    cargo nextest run --archive-file "$archive" --workspace-remap . \
      --profile ci --ignore-default-filter -E 'kind(test) & test(/^lazyfs::/)' || status=$?
    [[ -f target/nextest/ci/junit.xml ]] && cp target/nextest/ci/junit.xml "target/junit/nextest-$cell-lazyfs.xml"
    rm -f "$archive"
    exit "$status"
    ;;
  typescript)
    prepare_browser_cache
    status=0
    skip_vitest=() skip_playwright=()
    while IFS= read -r argument; do skip_vitest+=("$argument"); done < <(skip vitest)
    while IFS= read -r argument; do skip_playwright+=("$argument"); done < <(skip playwright)
    vitest_order=()
    while IFS= read -r argument; do vitest_order+=("$argument"); done < <(ci/order-arguments.sh vitest)
    vitest_seed=""
    if [[ ${#vitest_order[@]} -ge 3 ]]; then
      vitest_seed="${vitest_order[2]#--sequence.seed=}"
    fi
    echo "Test order seed: $GOODFETCH_ORDER_SEED (Vitest seed: $vitest_seed)"
    playwright_order=()
    while IFS= read -r argument; do playwright_order+=("$argument"); done < <(ci/order-arguments.sh playwright)
    primary_node=1
    for entry in ${GOODFETCH_NODE_LINES:?host-tools sets GOODFETCH_NODE_LINES}; do
      line=${entry%%=*}
      folder=${entry#*=}
      echo "Node $line ($folder)"
      # Run Bun and Deno smoke scripts on the primary Node line only so each
      # Release cell executes them once instead of once per Node line (ADR 0069).
      vitest_junit="target/junit/vitest-node$line.xml"
      rm -f "$vitest_junit"
      vitest_status=0
      PATH="$folder:$PATH" GOODFETCH_SMOKE_PRIMARY_NODE="$primary_node" \
        pnpm exec vitest run --shard="$shard" ${vitest_order[@]+"${vitest_order[@]}"} \
        --outputFile.junit="$vitest_junit" \
        ${skip_vitest[@]+"${skip_vitest[@]}"} || vitest_status=$?
      if [[ $vitest_status -ne 0 ]]; then
        if retry_vitest_once "$folder" "$primary_node" "$vitest_junit" "vitest-node$line" \
          ${vitest_order[@]+"${vitest_order[@]}"}; then
          vitest_status=0
        fi
      fi
      [[ $vitest_status -ne 0 ]] && status=$vitest_status

      pw_junit="target/junit/playwright-node$line.xml"
      rm -f "$pw_junit"
      pw_status=0
      PATH="$folder:$PATH" GOODFETCH_EXCLUDE_DOCS_SITE=1 \
        PLAYWRIGHT_JUNIT_OUTPUT_FILE="$pw_junit" \
        pnpm exec playwright test --shard="$shard" --pass-with-no-tests \
        ${playwright_order[@]+"${playwright_order[@]}"} \
        ${skip_playwright[@]+"${skip_playwright[@]}"} || pw_status=$?
      if [[ $pw_status -ne 0 ]]; then
        if retry_playwright_once "$folder" "1" "0" "$pw_junit" "playwright-node$line" \
          ${playwright_order[@]+"${playwright_order[@]}"} \
          ${skip_playwright[@]+"${skip_playwright[@]}"}; then
          pw_status=0
        fi
      fi
      [[ $pw_status -ne 0 ]] && status=$pw_status
      primary_node=0
    done
    exit "$status"
    ;;
  docs-site)
    status=0
    skip_playwright=()
    while IFS= read -r argument; do skip_playwright+=("$argument"); done < <(skip playwright)
    playwright_order=()
    while IFS= read -r argument; do playwright_order+=("$argument"); done < <(ci/order-arguments.sh playwright)
    pw_junit="target/junit/playwright.xml"
    rm -f "$pw_junit"
    GOODFETCH_DOCS_SITE_PREBUILT=1 \
      PLAYWRIGHT_JUNIT_OUTPUT_FILE="$pw_junit" \
      pnpm exec playwright test \
      --project=docs-site --project=docs-site-firefox --project=docs-site-webkit \
      --shard="$shard" --pass-with-no-tests ${playwright_order[@]+"${playwright_order[@]}"} \
      ${skip_playwright[@]+"${skip_playwright[@]}"} || status=$?
    if [[ $status -ne 0 ]]; then
      if retry_playwright_once "" "0" "1" "$pw_junit" "playwright" \
        ${playwright_order[@]+"${playwright_order[@]}"} \
        ${skip_playwright[@]+"${skip_playwright[@]}"}; then
        status=0
      fi
    fi
    exit "$status"
    ;;
  python)
    prepare_browser_cache
    if [[ -z "${GOODFETCH_ADAPTER_WHEELHOUSE:-}" && -d "$root/target/release-suite/adapter-wheelhouse" ]]; then
      GOODFETCH_ADAPTER_WHEELHOUSE=$(adapter_wheelhouse_native)
      export GOODFETCH_ADAPTER_WHEELHOUSE
    fi
    status=0
    if [[ "$target" == *-apple-darwin ]]; then
      export OBJC_DISABLE_INITIALIZE_FORK_SAFETY=YES
    fi
    # Disable third-party test-framework telemetry/tracing/analytics beacons
    # (e.g. CrewAI's import-time Scarf pixel to `api.scarf.sh` and OTLP
    # exporter, ChromaDB/PostHog, OpenAI Agents tracing, HuggingFace Hub,
    # LlamaIndex, LangChain/LangSmith) so Release cells do not trigger
    # spurious ADR 0043 egress denies; Goodfetch's own products never emit
    # telemetry.
    export \
      ANONYMIZED_TELEMETRY=false \
      CHROMA_ANONYMIZED_TELEMETRY=false \
      CREWAI_DISABLE_TELEMETRY=true \
      CREWAI_DISABLE_TRACKING=true \
      CREWAI_TESTING=true \
      CREWAI_TRACING_ENABLED=false \
      DO_NOT_TRACK=1 \
      HF_HUB_DISABLE_TELEMETRY=1 \
      HF_HUB_OFFLINE=1 \
      LANGCHAIN_TRACING_V2=false \
      LANGSMITH_TRACING=false \
      LLAMA_INDEX_DO_NOT_TRACK=1 \
      OPENAI_AGENTS_DISABLE_TRACING=1 \
      OTEL_SDK_DISABLED=true \
      POSTHOG_DISABLED=1 \
      SCARF_NO_ANALYTICS=true
    skip_pytest=()
    while IFS= read -r argument; do skip_pytest+=("$argument"); done < <(skip pytest)
    pytest_order=()
    while IFS= read -r argument; do pytest_order+=("$argument"); done < <(ci/order-arguments.sh pytest)
    python_filter=${GOODFETCH_PYTHON_FILTER:-}
    python_filter=${python_filter%$'\r'}
    matched_pythons=0
    for python in ${GOODFETCH_PYTHONS:?host-tools sets GOODFETCH_PYTHONS}; do
      python=${python%$'\r'}
      if ! python_matches_filter "$python" "$python_filter"; then
        continue
      fi
      matched_pythons=$((matched_pythons + 1))
      echo "CPython $python"
      # pytest exits 5 when it collects no test, as before any Python test exists.
      code=0
      # A free-threaded line runs with PYTHON_GIL=0 (ADR 0069) and leaves out
      # LangChain, as ci/host/fetch.sh installed it (issue 3738).
      run_cmd=(uv run --frozen --python "$python")
      pytest_extra=()
      case "$python" in
        *t)
          run_cmd=(env PYTHON_GIL=0 "${run_cmd[@]}" --no-group langchain)
          pytest_extra=(
            --ignore=adapters/collie/langchain
            --ignore=adapters/foxhound/langchain
          )
          ;;
      esac
      pytest_junit="target/junit/pytest-$python.xml"
      rm -f "$pytest_junit"
      "${run_cmd[@]}" pytest -n auto ${pytest_order[@]+"${pytest_order[@]}"} \
        ${pytest_extra[@]+"${pytest_extra[@]}"} \
        --junitxml="$pytest_junit" ${skip_pytest[@]+"${skip_pytest[@]}"} || code=$?
      if [[ $code -ne 0 && $code -ne 5 ]]; then
        if retry_pytest_once "$python" "$pytest_junit" "pytest-$python" \
          ${pytest_order[@]+"${pytest_order[@]}"} \
          ${skip_pytest[@]+"${skip_pytest[@]}"}; then
          code=0
        fi
      fi
      [[ $code -eq 0 || $code -eq 5 ]] || status=$code
    done
    if [[ $matched_pythons -eq 0 ]]; then
      echo "error: GOODFETCH_PYTHON_FILTER=${python_filter:-<empty>} matched 0 CPython builds in GOODFETCH_PYTHONS (${GOODFETCH_PYTHONS})" >&2
      exit 2
    fi
    exit "$status"
    ;;
  adapters-fetch)
    # Prepare the offline wheelhouse for `goodfetch-collie-langchain`'s
    # lowest-direct peer-range check before ADR 0043's deny (ADR 0070;
    # issue 1382). Download wheels for every non-free-threaded CPython line in
    # GOODFETCH_PYTHONS (filtered by GOODFETCH_PYTHON_FILTER when set) so
    # ABI-specific wheels (cp311, cp314, etc.) are present for every line
    # tested in `python` and `adapters`.
    python_filter=${GOODFETCH_PYTHON_FILTER:-}
    python_filter=${python_filter%$'\r'}
    if [[ "$python_filter" == *t ]]; then
      echo "Skipping adapters-fetch for free-threaded CPython filter $python_filter"
      exit 0
    fi
    adapter_pythons=()
    uv_python_clean=${UV_PYTHON:-}
    uv_python_clean=${uv_python_clean%$'\r'}
    uv_python_deferred=""
    for python in ${GOODFETCH_PYTHONS:-}; do
      python=${python%$'\r'}
      case "$python" in
        "" | *t) continue ;;
      esac
      if ! python_matches_filter "$python" "$python_filter"; then
        continue
      fi
      # Run UV_PYTHON last so the workspace `.venv` stays synced to UV_PYTHON.
      if [[ -n "$uv_python_clean" && "$python" == "$uv_python_clean" ]]; then
        uv_python_deferred=$python
      else
        adapter_pythons+=("$python")
      fi
    done
    if [[ -n "$uv_python_deferred" ]]; then
      adapter_pythons+=("$uv_python_deferred")
    fi
    if [[ -n "$python_filter" && ${#adapter_pythons[@]} -eq 0 ]]; then
      echo "error: GOODFETCH_PYTHON_FILTER=$python_filter matched 0 non-free-threaded CPython builds in GOODFETCH_PYTHONS (${GOODFETCH_PYTHONS:-})" >&2
      exit 2
    fi
    if [[ ${#adapter_pythons[@]} -eq 0 && -n "$uv_python_clean" && "$uv_python_clean" != *t ]]; then
      adapter_pythons+=("$uv_python_clean")
    fi
    wheelhouse="$root/target/release-suite/adapter-wheelhouse"
    wheelhouse_native=$(adapter_wheelhouse_native)
    rm -rf "$wheelhouse"
    mkdir -p "$wheelhouse"
    local_wheels=$(mktemp -d)
    trap '[[ -n "${local_wheels:-}" ]] && rm -rf "$local_wheels"' EXIT
    local_wheels_native=$(to_native_path "$local_wheels")
    for pkg in sdks/python/collie-client sdks/python/collie adapters/collie/langchain; do
      uv build --wheel --no-build-isolation --out-dir "$local_wheels_native" "$pkg"
    done
    cp "$local_wheels/"*.whl "$wheelhouse/"
    if [[ ${#adapter_pythons[@]} -gt 0 ]]; then
      for python in "${adapter_pythons[@]}"; do
        fetch_adapter_wheels "$wheelhouse" "$wheelhouse_native" "$local_wheels_native" "$python"
      done
    else
      fetch_adapter_wheels "$wheelhouse" "$wheelhouse_native" "$local_wheels_native" ""
    fi
    rm -rf "$local_wheels"
    local_wheels=""
    if [[ -n "${GITHUB_ENV:-}" ]]; then
      printf 'GOODFETCH_ADAPTER_WHEELHOUSE=%s\n' "$wheelhouse_native" >>"$GITHUB_ENV"
    fi
    ;;
  adapters)
    # Adapter peer-range matrix (ADR 0070; issue 1382): highest peer versions,
    # pinned lowest-version TS packages, and Python uv `--resolution lowest-direct`.
    prepare_browser_cache
    status=0
    pnpm exec vitest run \
      adapters/collie/peer-ranges.test.ts \
      adapters/collie/ai-sdk/tests/lowest-version/peer-range.test.ts \
      adapters/collie/langchain/tests/lowest-version/peer-range.test.ts \
      adapters/collie/mastra/tests/lowest-version/peer-range.test.ts \
      --outputFile.junit="target/junit/vitest-adapters-peer-ranges.xml" || status=$?
    GOODFETCH_ADAPTER_WHEELHOUSE="${GOODFETCH_ADAPTER_WHEELHOUSE:-$(adapter_wheelhouse_native)}" \
      uv run --frozen pytest \
      adapters/collie/langchain/tests/integration/test_peer_range_integration.py \
      --junitxml="target/junit/pytest-adapters-peer-ranges.xml" || status=$?
    exit "$status"
    ;;
  pack-handoff)
    pwd_logical=$(pwd)
    pwd_physical=$(pwd -P)
    entries=(
      target/release-suite/tests.tar.zst
      target/release-suite/test-tools.json
      target/release-suite/rss-tools.json
      target/release-suite/quarantine.json
    )
    handoff_bins=()
    while IFS= read -r abs_path; do
      abs_path=${abs_path%$'\r'}
      [[ -n "$abs_path" ]] || continue
      rel_path=$(pack_manifest_rel_path "$abs_path" "$pwd_logical" "$pwd_physical")
      handoff_bins+=("$rel_path")
    done < <(
      jq -r '.[]' target/release-suite/test-tools.json target/release-suite/rss-tools.json \
        | tr -d '\r' | sort -u
    )
    if [[ "$target" == *-windows-* ]]; then
      for bin_path in "target/$target/ci-test/"*.exe; do
        [[ -f "$bin_path" ]] || continue
        handoff_bins+=("$bin_path")
      done
    else
      for bin_path in "target/$target/ci-test/"*; do
        [[ -f "$bin_path" && ! -L "$bin_path" && -x "$bin_path" ]] || continue
        handoff_bins+=("$bin_path")
      done
    fi
    packed_bins=0
    while IFS= read -r rel_path; do
      [[ -n "$rel_path" ]] || continue
      entries+=("$rel_path")
      packed_bins=$((packed_bins + 1))
    done < <(printf '%s\n' ${handoff_bins[@]+"${handoff_bins[@]}"} | LC_ALL=C sort -u)
    echo "Packing $packed_bins unique binary artifact(s) into $cell handoff"
    if [[ -d target/tests/trybuild ]]; then
      rm -rf target/tests/trybuild/target/debug/incremental
      entries+=(target/tests/trybuild)
    fi
    create_handoff_tar "target/release-suite/${cell}-handoff.tar" "${entries[@]}"
    ;;
  pack-tests-handoff)
    pwd_logical=$(pwd)
    pwd_physical=$(pwd -P)
    entries=(
      target/release-suite/tests.tar.zst
      target/release-suite/test-tools.json
      target/release-suite/quarantine.json
    )
    handoff_bins=()
    while IFS= read -r abs_path; do
      abs_path=${abs_path%$'\r'}
      [[ -n "$abs_path" ]] || continue
      rel_path=$(pack_manifest_rel_path "$abs_path" "$pwd_logical" "$pwd_physical")
      handoff_bins+=("$rel_path")
    done < <(jq -r '.[]' target/release-suite/test-tools.json | tr -d '\r' | sort -u)
    if [[ "$target" == *-windows-* ]]; then
      for bin_path in "target/$target/ci-test/"*.exe; do
        [[ -f "$bin_path" ]] || continue
        handoff_bins+=("$bin_path")
      done
    else
      for bin_path in "target/$target/ci-test/"*; do
        [[ -f "$bin_path" && ! -L "$bin_path" && -x "$bin_path" ]] || continue
        handoff_bins+=("$bin_path")
      done
    fi
    packed_bins=0
    while IFS= read -r rel_path; do
      [[ -n "$rel_path" ]] || continue
      entries+=("$rel_path")
      packed_bins=$((packed_bins + 1))
    done < <(printf '%s\n' ${handoff_bins[@]+"${handoff_bins[@]}"} | LC_ALL=C sort -u)
    echo "Packing $packed_bins unique binary artifact(s) into $cell tests handoff"
    if [[ -d target/tests/trybuild ]]; then
      rm -rf target/tests/trybuild/target/debug/incremental
      entries+=(target/tests/trybuild)
    fi
    create_handoff_tar "target/release-suite/${cell}-tests-handoff.tar" "${entries[@]}"
    ;;
  pack-bins-handoff)
    pwd_logical=$(pwd)
    pwd_physical=$(pwd -P)
    entries=(
      target/release-suite/rss-tools.json
    )
    handoff_bins=()
    while IFS= read -r abs_path; do
      abs_path=${abs_path%$'\r'}
      [[ -n "$abs_path" ]] || continue
      rel_path=$(pack_manifest_rel_path "$abs_path" "$pwd_logical" "$pwd_physical")
      handoff_bins+=("$rel_path")
    done < <(jq -r '.[]' target/release-suite/rss-tools.json | tr -d '\r' | sort -u)
    packed_bins=0
    while IFS= read -r rel_path; do
      [[ -n "$rel_path" ]] || continue
      entries+=("$rel_path")
      packed_bins=$((packed_bins + 1))
    done < <(printf '%s\n' ${handoff_bins[@]+"${handoff_bins[@]}"} | LC_ALL=C sort -u)
    echo "Packing $packed_bins unique binary artifact(s) into $cell bins handoff"
    create_handoff_tar "target/release-suite/${cell}-bins-handoff.tar" "${entries[@]}"
    ;;
  unpack-handoff)
    rm -f target/release-suite/*.inputs.json
    tar -xf "target/${cell}-handoff/${cell}-handoff.tar"
    rm -rf "target/${cell}-handoff"
    rm -f target/release-suite/*.inputs.json
    if [[ "$target" == *-windows-* ]]; then
      if [[ ! -f "target/$target/ci-test/xtask.exe" ]]; then
        echo "error: missing target/$target/ci-test/xtask.exe after unpack" >&2
        exit 1
      fi
    elif [[ ! -x "target/$target/ci-test/xtask" ]]; then
      echo "error: missing or non-executable target/$target/ci-test/xtask after unpack" >&2
      exit 1
    fi
    rewrite_and_verify_manifest target/release-suite/test-tools.json
    rewrite_and_verify_manifest target/release-suite/rss-tools.json
    ;;
  unpack-tests-handoff)
    rm -f target/release-suite/*.inputs.json
    tar -xf "target/${cell}-tests-handoff/${cell}-tests-handoff.tar"
    rm -rf "target/${cell}-tests-handoff"
    rm -f target/release-suite/*.inputs.json
    if [[ "$target" == *-windows-* ]]; then
      if [[ ! -f "target/$target/ci-test/xtask.exe" ]]; then
        echo "error: missing target/$target/ci-test/xtask.exe after unpack" >&2
        exit 1
      fi
    elif [[ ! -x "target/$target/ci-test/xtask" ]]; then
      echo "error: missing or non-executable target/$target/ci-test/xtask after unpack" >&2
      exit 1
    fi
    rewrite_and_verify_manifest target/release-suite/test-tools.json
    ;;
  unpack-bins-handoff)
    rm -f target/release-suite/*.inputs.json
    tar -xf "target/${cell}-bins-handoff/${cell}-bins-handoff.tar"
    rm -rf "target/${cell}-bins-handoff"
    rm -f target/release-suite/*.inputs.json
    rewrite_and_verify_manifest target/release-suite/rss-tools.json
    ;;
  rss)
    rm -f "$rss_peaks"
    # Prebuild `xtask` before settling so `cargo` itself does not spike Linux
    # host calm metrics right before `xtask rss measure` probes them (`quiet_host.rs`).
    cargo build --quiet --locked --bin xtask
    xtask_target_dir=${CARGO_TARGET_DIR:-"$root/target"}
    if command -v cygpath >/dev/null 2>&1; then
      xtask_target_dir=$(cygpath -u "$xtask_target_dir")
    fi
    xtask_suffix=""
    [[ "$target" == *-windows-* ]] && xtask_suffix=.exe
    xtask_bin="${xtask_target_dir%/}/debug/xtask${xtask_suffix}"
    if [[ ! -x "$xtask_bin" ]]; then
      echo "error: built xtask binary missing or not executable: $xtask_bin" >&2
      exit 2
    fi
    settle_linux_host_for_rss
    "$xtask_bin" rss measure --tools "$rss_tools" --out "$rss_peaks"
    summary=()
    [[ -n "${GITHUB_STEP_SUMMARY:-}" ]] && summary=(--summary "$GITHUB_STEP_SUMMARY")
    exec "$xtask_bin" rss check --peaks "$rss_peaks" ${summary[@]+"${summary[@]}"}
    ;;
  *)
    echo "error: the part is build, build-tests, build-bins, tools, size, pack-handoff, pack-tests-handoff, pack-bins-handoff, unpack-handoff, unpack-tests-handoff, unpack-bins-handoff, rust, doctests, lazyfs, typescript, docs-site, python, adapters-fetch, adapters or rss, not $part" >&2
    exit 2
    ;;
esac
