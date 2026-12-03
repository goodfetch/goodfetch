#!/usr/bin/env bash
# Runs the visual projects of Vitest and Playwright inside the pinned
# Playwright image (ADR 0073), the only place they exist: ci/vm/visual.sh
# starts the image with GOODFETCH_VISUAL_IMAGE set to the pinned digest, and
# both runner configs define their `visual` project only when it is set.
#   run.sh install  installs pnpm and the locked packages, before ADR 0043's
#                   deny
#   run.sh test     compares every Reference screenshot; writes none. It
#                   skips the tests on the test quarantine list (ADR 0064),
#                   through target/visual/quarantine-<runner>.txt, one
#                   argument a line, which ci/vm/visual.sh install wrote
#                   from `xtask quarantine exclude`: the image has no Rust
#                   to run it
#   run.sh update   rewrites the Reference screenshots that changed or are
#                   missing (the `update-screenshots` workflow only)
#   run.sh measure <browser,…>
#                   the repeatability measurement (ADR 0073): every
#                   Playwright visual case 20 times on each browser, against
#                   a Reference it writes first. It rewrites References, so
#                   it runs only on the copy ci/visual/repeatability.sh makes
# Each Reference screenshot a test reads is recorded under target/visual/read/
# for the orphan check (`xtask screenshots orphans`).
set -uo pipefail

mode=${1:?usage: ci/visual/run.sh install|test|update|measure}
cd "$(dirname "$0")/../.." || exit 2

pinned=$(sed -n 's/^digest = "\(.*\)"$/\1/p' ci/visual/image.toml)
if [[ -z "${GOODFETCH_VISUAL_IMAGE:-}" || "$GOODFETCH_VISUAL_IMAGE" != "$pinned" ]]; then
  echo "error: the visual projects run only in the pinned Playwright image ($pinned), through ci/vm/visual.sh" >&2
  exit 2
fi

case "$mode" in
  install) ;;
  test)
    vitest_flags=()
    playwright_flags=()
    if [[ -f target/visual/quarantine-vitest.txt ]]; then
      while IFS= read -r argument; do vitest_flags+=("$argument"); done <target/visual/quarantine-vitest.txt
    fi
    if [[ -f target/visual/quarantine-playwright.txt ]]; then
      while IFS= read -r argument; do playwright_flags+=("$argument"); done <target/visual/quarantine-playwright.txt
    fi
    ;;
  update)
    vitest_flags=(--update)
    playwright_flags=(--update-snapshots=changed)
    ;;
  measure)
    browsers=${2:?usage: ci/visual/run.sh measure <browser,…>}
    ;;
  *)
    echo "error: the mode is install, test, update or measure, not $mode" >&2
    exit 2
    ;;
esac

# The image has Node and the browsers, not pnpm: install the version the
# repository pins once into the persistent `/var/tmp/pnpm-store` volume, then
# install the locked packages using pnpm 12's `pnpm_config_store_dir` /
# `--store-dir` (from `/cache/pnpm-store` when the cache-warming job filled
# it). Both the cached pnpm CLI and store persist across container runs.
export pnpm_config_store_dir=/var/tmp/pnpm-store
export npm_config_store_dir="$pnpm_config_store_dir"
pnpm_version=$(node -p 'require("./package.json").packageManager.split("@")[1]')
pnpm_cli_dir="$pnpm_config_store_dir/.pnpm-cli/$pnpm_version"
export PATH="$pnpm_cli_dir/bin:$PATH"
if [[ "$mode" == install ]]; then
  set -e
  mkdir -p "$pnpm_config_store_dir"
  if [[ -d /cache/pnpm-store ]]; then cp -a /cache/pnpm-store/. "$pnpm_config_store_dir/"; fi
  if [[ ! -x "$pnpm_cli_dir/bin/pnpm" ]]; then
    mkdir -p "$(dirname "$pnpm_cli_dir")"
    pnpm_cli_tmp="${pnpm_cli_dir}.tmp.$$"
    rm -rf "$pnpm_cli_tmp"
    npm install --global --prefix "$pnpm_cli_tmp" --silent "pnpm@$pnpm_version"
    rm -rf "$pnpm_cli_dir"
    mv "$pnpm_cli_tmp" "$pnpm_cli_dir"
  fi
  pnpm install --frozen-lockfile --store-dir "$pnpm_config_store_dir"
  exit 0
fi

rm -rf target/visual/read
mkdir -p target/visual/read

if [[ "$mode" == measure ]]; then
  exec node test-support/typescript/src/repeatability-main.ts 20 "$browsers"
fi

status=0
pnpm exec vitest run --project visual ${vitest_flags[@]+"${vitest_flags[@]}"} || status=1
# `visual*`: Chromium's `visual` project, and in the Release suite
# (GOODFETCH_TEST_SUITE=release) each other browser whose screenshots repeat
# (`visual-firefox`, `visual-webkit`; the shared visual config's REPEATABILITY).
pnpm exec playwright test --project 'visual*' ${playwright_flags[@]+"${playwright_flags[@]}"} || status=1
exit "$status"
