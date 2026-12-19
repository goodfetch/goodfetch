#!/usr/bin/env bash
# The rest of .github/actions/host-tools: pnpm at package.json's version, the
# CPython builds of $RUNTIMES, a set of ci/runtimes.toml, at their pinned
# versions, recorded in GOODFETCH_PYTHONS, then `just fetch` and the locked
# Playwright's browsers, every download before ADR 0043's deny.
set -euo pipefail

runtimes=${RUNTIMES:-pre-merge}
root=$(cd "$(dirname "$0")/../.." && pwd)
environment=${GITHUB_ENV:?the runner sets GITHUB_ENV}

pnpm_version=$(sed -n 's/^  "packageManager": "pnpm@\(.*\)"$/\1/p' "$root/package.json")
npm install --global "pnpm@$pnpm_version"

# uv's request of each CPython build: its version, with `t` for a
# free-threaded one, in the set's order.
ids=$("$root/ci/host/runtimes.sh" ids "$runtimes")
ids=${ids//$'\r'/}
lines=()
for id in $ids; do
  id=${id%$'\r'}
  [[ "$id" == cpython-* ]] || continue
  version=$("$root/ci/host/runtimes.sh" version "$id")
  version=${version%$'\r'}
  if [[ "$id" == *t ]]; then version="${version}t"; fi
  lines+=("$version")
done
if [[ ${#lines[@]} -eq 0 ]]; then
  echo "error: the set $runtimes holds no CPython build" >&2
  exit 2
fi

pythons=("${lines[@]}")
uv python install "${pythons[@]}"
echo "GOODFETCH_PYTHONS=${pythons[*]}" >>"$environment"

cd "$root"
# Each line's wheels reach uv's cache now, so the test steps can make each
# line's environment offline, under the deny. A free-threaded line leaves out
# the `langchain` group: `orjson`, which it needs, has no free-threaded build
# (issue 3738).
for python in "${pythons[@]:1}"; do
  groups=()
  if [[ "$python" == *t ]]; then groups=(--no-group langchain); fi
  uv sync --frozen --python "$python" ${groups[@]+"${groups[@]}"}
done
# The workspace's environment uses the set's first build, its oldest line,
# as users of it would.
export UV_PYTHON=${pythons[0]}
echo "UV_PYTHON=$UV_PYTHON" >>"$environment"
just fetch
# Warm pnpm's offline metadata cache for the TypeScript starter so platform
# optional dependencies (e.g. `@typescript/typescript-<os>-<arch>` packuments)
# are cached before ADR 0043's egress deny.
(
  ts_starter="$root/crates/goodfetch-collie/starters/browser/typescript/package.json"
  if [[ -f "$ts_starter" ]]; then
    pnpm_warm_tmp=$(mktemp -d)
    trap 'cd "$root" && rm -rf "$pnpm_warm_tmp"' EXIT
    ts_starter_native=$ts_starter
    if command -v cygpath >/dev/null 2>&1; then
      ts_starter_native=$(cygpath -m "$ts_starter")
    fi
    cd "$pnpm_warm_tmp"
    node -e '
      const fs = require("node:fs");
      const pkg = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
      const keep = (deps) => Object.fromEntries(
        Object.entries(deps || {}).filter(([k]) => !k.startsWith("@goodfetch/"))
      );
      const out = {
        name: "goodfetch-starter-cache-warm",
        version: "0.0.0",
        private: true,
        dependencies: keep(pkg.dependencies),
        devDependencies: keep(pkg.devDependencies),
      };
      fs.writeFileSync("package.json", JSON.stringify(out, null, 2) + "\n");
    ' "$ts_starter_native"
    pnpm install --ignore-scripts >/dev/null
  fi
)
# Warm uv's Simple Index cache (`$UV_CACHE_DIR/simple-v*/`) for `$UV_PYTHON`
# before the egress deny so offline `uv sync --offline` (e.g. Python starter
# init tests) resolves `pytest` and Python SDK dependencies without hitting PyPI.
uv export --frozen --no-hashes --all-packages --all-groups --no-emit-workspace --no-header --no-annotate \
  | uv pip compile --universal --quiet --python "$UV_PYTHON" - >/dev/null
# Warm `uv venv --seed` seed wheels (`pip`/`setuptools`/`wheel`) into
# `$UV_CACHE_DIR` before the egress deny so offline release rehearsal and
# Python index tests can create seeded virtual environments.
(
  seed_tmp=$(mktemp -d)
  trap 'cd "$root" && rm -rf "$seed_tmp"' EXIT
  cd "$seed_tmp"
  uv venv --quiet --seed --python "$UV_PYTHON" venv
)

# Pull Linux container test images into rootless Podman as well whenever Podman
# answers: under `ci/egress/under-deny.sh`'s isolated network namespace,
# `goodfetch-test-support`'s `container_engine()` prefers rootless Podman so
# published ports and `--network host` bind inside the namespace's loopback, and
# `goodfetch-sink`'s `bridge_sink` tests require a pinned Alpine image in
# rootless Podman. Also pull MongoDB (not part of `ci/fetch-assets.sh`) into
# every answering engine before the deny.
if [[ "$(uname -s)" == Linux ]]; then
  pull_image_into_engine() {
    local eng=$1 image=$2 attempt
    "$eng" image inspect "$image" >/dev/null 2>&1 && return 0
    for attempt in 1 2 3; do
      "$eng" pull --quiet "$image" >/dev/null && return 0
      echo "pulling $image with $eng failed (attempt $attempt of 3)" >&2
      sleep $((attempt * 5))
    done
    return 1
  }

  pull_pin_file_into_engine() {
    local eng=$1 pin_file=$2 repo digest
    repo=$(sed -n 's/^repository = "\(.*\)"$/\1/p' "$pin_file")
    digest=$(sed -n 's/^digest = "\(.*\)"$/\1/p' "$pin_file")
    pull_image_into_engine "$eng" "${repo}@${digest}"
  }

  for eng in docker podman; do
    if command -v "$eng" >/dev/null 2>&1 && "$eng" info >/dev/null 2>&1; then
      pull_pin_file_into_engine "$eng" "$root/crates/foxhound/goodfetch-sink/tests/it/mongodb-image.toml"
    fi
  done

  if command -v podman >/dev/null 2>&1 && podman info >/dev/null 2>&1; then
    podman_pins=(
      "$root/ci/alpine/image.toml"
      "$root/ci/valkey/image.toml"
      "$root/ci/rustfs/image.toml"
      "$root/ci/azurite/image.toml"
      "$root/ci/fake-gcs/image.toml"
      "$root/ci/postgres/image.toml"
      "$root/ci/mariadb/image.toml"
      "$root/ci/ftp/image.toml"
      "$root/ci/registry/image.toml"
      "$root/ci/pypiserver/image.toml"
    )
    # `atmoz/sftp:alpine` publishes only a linux/amd64 manifest; omit it from
    # Podman on aarch64 so `bridge_sink` resolves multi-arch `ci/ftp/image.toml`.
    if [[ "$(uname -m)" != aarch64 ]]; then
      podman_pins+=("$root/ci/sftp/image.toml")
    fi
    for pin_file in "${podman_pins[@]}"; do
      pull_pin_file_into_engine podman "$pin_file"
    done
    for section in rustfs azurite fake_gcs; do
      repo=$(awk -v s="[$section]" '$0==s{f=1;next} /^\[/{f=0} f && /^repository = /{gsub(/"/,"",$3); print $3}' "$root/ci/object-storage/images.toml")
      digest=$(awk -v s="[$section]" '$0==s{f=1;next} /^\[/{f=0} f && /^digest = /{gsub(/"/,"",$3); print $3}' "$root/ci/object-storage/images.toml")
      pull_image_into_engine podman "${repo}@${digest}"
    done
    if [[ "$(uname -m)" == x86_64 ]]; then
      sb_file="$root/ci/source-build/Containerfile"
      sb_image="goodfetch-source-build:$(sha256sum "$sb_file" | cut -c1-16)"
      if ! podman image inspect "$sb_image" >/dev/null 2>&1; then
        for attempt in 1 2 3; do
          if podman build --quiet --tag "$sb_image" --file "$sb_file" "$root/ci/source-build" >/dev/null; then
            break
          fi
          echo "building $sb_image with podman failed (attempt $attempt of 3)" >&2
          if [[ "$attempt" -eq 3 ]]; then exit 1; fi
          sleep $((attempt * 5))
        done
      fi
    fi
  fi
fi

# The browsers of the locked Playwright: the Release suite runs every
# Playwright test on Chromium, Firefox and WebKit (TESTING.md, Browsers), and
# none can be downloaded under the deny. On Linux, with the system libraries
# they need.
browsers=(chromium firefox webkit)
if [[ "$(uname -s)" == Linux ]]; then
  pnpm exec playwright install --with-deps "${browsers[@]}"
else
  pnpm exec playwright install "${browsers[@]}"
fi
