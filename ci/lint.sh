#!/usr/bin/env bash
# Runs `xtask lint` for a declared profile (`all`, `documents`, `drift`,
# `types`, `fmt`; spec #4334, #4335). Reuses `GOODFETCH_XTASK_BIN` when
# supplied; otherwise builds `xtask` once and runs its parallel declarative
# check table. If building `xtask` fails, executes a fallback formatting and
# non-Cargo lint lane via `ci/keep-going.sh`, marks `xtask`-dependent checks
# as skipped, and exits non-zero.
set -euo pipefail

profile=${1:?usage: ci/lint.sh <all|documents|drift|types|fmt> [cargo-profile]}
cargo_profile=${2:-}
if [[ -z $cargo_profile ]]; then
  if [[ -n ${CI:-} ]]; then
    cargo_profile='ci-test'
  else
    cargo_profile='test'
  fi
fi

case $profile in
  all) label=lint ;;
  documents) label=lint-documents ;;
  drift) label=lint-drift ;;
  types) label=lint-types ;;
  fmt) label=fmt-check ;;
  *)
    echo "ci/lint.sh: unknown profile '$profile'" >&2
    exit 2
    ;;
esac

if [[ ${GOODFETCH_STEPS_LIST:-} == 1 ]]; then
  if [[ -n ${GOODFETCH_XTASK_BIN:-} && -x $GOODFETCH_XTASK_BIN ]]; then
    exec "$GOODFETCH_XTASK_BIN" lint --profile "$profile" --cargo-profile "$cargo_profile" --list
  fi
  exec cargo run --quiet --bin xtask -- lint --profile "$profile" --cargo-profile "$cargo_profile" --list
fi

if [[ -n ${GOODFETCH_XTASK_BIN:-} && -x $GOODFETCH_XTASK_BIN ]]; then
  exec "$GOODFETCH_XTASK_BIN" lint --profile "$profile" --cargo-profile "$cargo_profile"
fi

build_log=$(mktemp "${TMPDIR:-/tmp}/goodfetch-xtask-build.XXXXXX")
trap 'rm -f "$build_log"' EXIT

if cargo build --quiet --bin xtask >"$build_log" 2>&1; then
  rm -f "$build_log"
  trap - EXIT
  target_dir=${CARGO_TARGET_DIR:-target}
  xtask_bin="$target_dir/debug/xtask"
  if [[ -x $xtask_bin ]]; then
    exec "$xtask_bin" lint --profile "$profile" --cargo-profile "$cargo_profile"
  fi
  exec cargo run --quiet --bin xtask -- lint --profile "$profile" --cargo-profile "$cargo_profile"
fi

# Fallback lane: `xtask` failed to compile. Run formatting and non-Cargo lint
# checks through `ci/keep-going.sh`, report `xtask`-dependent checks as
# skipped, and exit non-zero.
echo "== xtask: failed to compile; running fallback formatting and non-Cargo lint lane" >&2
_lint_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)
# shellcheck source=ci/keep-going.sh
source "$_lint_dir/keep-going.sh"
steps_begin "$label"
# Record the failed `xtask` build so `--after xtask` checks report as skipped.
step xtask "cat '$build_log' >&2; exit 1"

run_fmt_fallback() {
  step cargo-fmt 'cargo fmt --all --check'
  step kennel-fmt 'cd kennel && cargo fmt --check'
  step oxfmt 'pnpm exec oxfmt --check .'
  step ruff-format 'uv run ruff format --check .'
}

run_types_fallback() {
  step tsc 'pnpm exec tsc -p tsconfig.json'
  step pnpm-typecheck 'pnpm -r --if-present run typecheck'
  step pyright 'uv run pyright'
  step mypy 'uv run mypy .'
}

run_documents_fallback() {
  run_fmt_fallback
  step typos 'ci/tool.sh typos typos'
  step --after xtask xtask-register 'true'
  step --after xtask xtask-features 'true'
  step --after xtask xtask-wording 'true'
  step --after xtask xtask-nextest-parity 'true'
  step --after xtask xtask-journeys 'true'
  step --after xtask xtask-docs-samples 'true'
  step repository-files 'ci/repository-files.sh'
}

run_drift_fallback() {
  step fuzz-lock 'ci/fuzz-check.sh locked'
  step pnpm-lock 'pnpm install --lockfile-only --frozen-lockfile'
  step uv-lock 'uv lock --check --offline'
  step --after xtask xtask-modules 'true'
  step --after xtask xtask-codegen 'true'
  step --after xtask xtask-clients 'true'
  step --after xtask xtask-mcp 'true'
  step --after xtask xtask-sdk-manifests 'true'
  step --after xtask xtask-sdk-exports 'true'
  step --after xtask xtask-compat 'true'
  step --after xtask xtask-api-check 'true'
  step --after xtask xtask-sdk-api 'true'
}

case $profile in
  fmt)
    run_fmt_fallback
    ;;
  types)
    run_types_fallback
    ;;
  documents)
    run_documents_fallback
    ;;
  drift)
    run_drift_fallback
    ;;
  all)
    run_documents_fallback
    run_drift_fallback
    run_types_fallback
    step oxlint 'pnpm exec oxlint'
    step n8n-lint 'pnpm --dir integrations/collie/n8n run lint'
    step activepieces-lint 'pnpm --dir integrations/collie/activepieces run lint'
    step n8n-lint-foxhound 'pnpm --dir integrations/foxhound/n8n run lint'
    step activepieces-lint-foxhound 'pnpm --dir integrations/foxhound/activepieces run lint'
    step ruff 'uv run ruff check .'
    step copies 'ci/copies.sh'
    step zizmor 'env -u GITHUB_TOKEN -u GH_TOKEN -u ZIZMOR_GITHUB_TOKEN ci/tool.sh zizmor zizmor --config zizmor.yml --persona=regular .github/workflows .github/actions'
    step actionlint 'ci/tool.sh actionlint actionlint'
    step gitleaks 'ci/tool.sh gitleaks ci/canary-rule.sh'
    step tool-versions 'ci/tool-versions.sh'
    step ignored-sources 'ci/ignored-sources.sh'
    for xtask_step in \
      xtask-notices xtask-kennel-manifest xtask-workflow-policy xtask-egress \
      xtask-os-services xtask-fixture-size xtask-image-pins xtask-runtimes \
      xtask-output-scans xtask-screenshots xtask-dependency-direction \
      xtask-package-dependencies xtask-mocking-lockfile xtask-telemetry \
      xtask-no-retry xtask-test-seams xtask-test-tiers xtask-received-requests \
      xtask-recordings xtask-mask-writers xtask-interrupted-locks \
      xtask-expect-invariant xtask-quarantine xtask-chromium-surfaces \
      xtask-chromium-protocol xtask-probes xtask-seccomp xtask-containment; do
      step --after xtask "$xtask_step" 'true'
    done
    ;;
esac

steps_end
