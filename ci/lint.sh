#!/usr/bin/env bash
# Runs `xtask lint` for a declared profile (`all`, `documents`, `drift`,
# `types`, `fmt`; spec #4334, #4335). Reuses `GOODFETCH_XTASK_BIN` when
# supplied; otherwise builds `xtask` once and runs its parallel declarative
# check table. If building `xtask` fails, executes a fallback non-xtask lint
# lane via `ci/keep-going.sh` (formatting, non-xtask linters, cargo-deny,
# cargo-shear, workspace-hack, lock/clippy checks), marks `xtask`-dependent
# checks as skipped, and exits non-zero.
set -euo pipefail

profile=${1:?usage: ci/lint.sh <all|documents|drift|types|fmt> [cargo-profile] [extra-args...]}
shift
cargo_profile=""
if [[ $# -gt 0 && $1 != --* ]]; then
  cargo_profile=$1
  shift
fi
extra_args=("$@")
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
    exec "$GOODFETCH_XTASK_BIN" lint --profile "$profile" --cargo-profile "$cargo_profile" --list ${extra_args[@]+"${extra_args[@]}"}
  fi
  exec cargo run --quiet --bin xtask -- lint --profile "$profile" --cargo-profile "$cargo_profile" --list ${extra_args[@]+"${extra_args[@]}"}
fi

if [[ -n ${GOODFETCH_XTASK_BIN:-} && -x $GOODFETCH_XTASK_BIN ]]; then
  exec "$GOODFETCH_XTASK_BIN" lint --profile "$profile" --cargo-profile "$cargo_profile" ${extra_args[@]+"${extra_args[@]}"}
fi

target_dir=${CARGO_TARGET_DIR:-target}
xtask_bin="$target_dir/debug/xtask"

# `fmt` and `types` contain zero `xtask` checks. Reuse a prebuilt `xtask`
# binary when available, and otherwise run their checks directly through
# `ci/keep-going.sh` without paying a Cargo build or failing when `xtask`
# does not compile (e.g. `.githooks/pre-commit`).
if [[ $profile == fmt || $profile == types ]]; then
  if [[ -x $xtask_bin ]]; then
    exec "$xtask_bin" lint --profile "$profile" --cargo-profile "$cargo_profile" ${extra_args[@]+"${extra_args[@]}"}
  fi
  _lint_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)
  # shellcheck source=ci/keep-going.sh
  source "$_lint_dir/keep-going.sh"
  steps_begin "$label"
  if [[ $profile == fmt ]]; then
    step cargo-fmt 'cargo fmt --all --check'
    step kennel-fmt 'cd kennel && cargo fmt --check'
    step oxfmt 'pnpm exec oxfmt --check .'
    step ruff-format 'uv run ruff format --check .'
  else
    step tsc 'pnpm exec tsc -p tsconfig.json'
    step pnpm-typecheck 'pnpm -r --if-present run typecheck'
    step pyright 'uv run pyright'
    step mypy 'uv run mypy .'
  fi
  _rc=0
  steps_end || _rc=$?
  exit "$_rc"
fi

build_log=$(mktemp "${TMPDIR:-/tmp}/goodfetch-xtask-build.XXXXXX")
trap 'rm -f "$build_log"' EXIT

_xtask_started=$(date -u +%s)
_xtask_rc=0
cargo build --quiet --bin xtask >"$build_log" 2>&1 || _xtask_rc=$?
_xtask_elapsed=$(($(date -u +%s) - _xtask_started))
((_xtask_elapsed >= 0)) || _xtask_elapsed=0
if [[ -n ${GOODFETCH_GATE_TIMING_FILE:-} ]]; then
  printf 'substep\txtask\t%s\t%s\n' "$_xtask_elapsed" "$_xtask_rc" >>"$GOODFETCH_GATE_TIMING_FILE" 2>/dev/null || true
fi

if ((_xtask_rc == 0)); then
  rm -f "$build_log"
  trap - EXIT
  if [[ -x $xtask_bin ]]; then
    exec "$xtask_bin" lint --profile "$profile" --cargo-profile "$cargo_profile" ${extra_args[@]+"${extra_args[@]}"}
  fi
  exec cargo run --quiet --bin xtask -- lint --profile "$profile" --cargo-profile "$cargo_profile" ${extra_args[@]+"${extra_args[@]}"}
fi

# Fallback lane: `xtask` failed to compile. Run all non-xtask checks
# (formatting, linters, cargo-deny, cargo-shear, workspace-hack, lock/clippy)
# through `ci/keep-going.sh`, report `xtask`-dependent checks as skipped, and
# exit non-zero.
echo "== xtask: failed to compile; running fallback non-xtask lint lane" >&2
_lint_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)
# shellcheck source=ci/keep-going.sh
source "$_lint_dir/keep-going.sh"
steps_begin "$label"
# Record the failed `xtask` build so `--after xtask` checks report as skipped,
# without emitting a duplicate `0s` substep timing row.
GOODFETCH_GATE_TIMING_FILE="" step xtask "cat '$build_log' >&2; exit 1"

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
  step --after xtask xtask-agents-drift 'true'
  step --after xtask xtask-journeys 'true'
  step --after xtask xtask-docs-samples 'true'
  step repository-files 'ci/repository-files.sh'
}

run_drift_fallback() {
  step fuzz-lock 'ci/fuzz-check.sh locked'
  step pnpm-lock 'pnpm install --lockfile-only --frozen-lockfile'
  step uv-lock 'uv lock --check --offline'
  step workspace-hack 'ci/tool.sh cargo-hakari ci/workspace-hack.sh check'
  step --after xtask xtask-modules 'true'
  step --after xtask xtask-codegen 'true'
  step --after xtask xtask-clients 'true'
  step --after xtask xtask-mcp 'true'
  step --after xtask xtask-sdk-manifests 'true'
  step --after xtask xtask-sdk-exports 'true'
  step --after xtask xtask-compat 'true'
  step --after xtask xtask-api-check 'true'
  step --after xtask xtask-sdk-api 'true'
  if [[ $profile != all ]]; then
    step --after xtask xtask-agents-drift 'true'
  fi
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
    IFS= read -r -d '' shellcheck_cmd <<'EOF' || true
{ git ls-files -z "*.sh" ":!rnd/" ":!vendor/"; printf "%s\0" ci/compiler-cache/sccache ci/musl/cargo ci/musl/link-cc ci/musl/stable-metadata/sccache .githooks/pre-commit .githooks/pre-push; } | { files=(); while IFS= read -r -d "" f; do if [[ -f $f ]]; then files+=("$f"); fi; done; (( ${#files[@]} == 0 )) || ci/tool.sh shellcheck shellcheck "${files[@]}"; }
EOF
    step shellcheck "${shellcheck_cmd%$'\n'}"
    step cargo-deny 'ci/tool.sh cargo-deny cargo deny check -A unused-wrapper -A license-not-encountered bans licenses sources'
    step cargo-deny-products 'ci/tool.sh cargo-deny ci/deny/products.sh'
    step cargo-deny-client 'ci/tool.sh cargo-deny cargo deny --manifest-path crates/goodfetch-collie-client/Cargo.toml --config ci/deny/collie-client.toml --all-features --exclude-dev check -A unused-wrapper bans'
    IFS= read -r -d '' deny_competitors_cmd <<'EOF' || true
for d in goodfetch-bench/competitors/*; do [[ -f "$d/competitor.toml" && -f "$d/Cargo.toml" ]] || continue; ci/tool.sh cargo-deny cargo deny --all-features --manifest-path "$d/Cargo.toml" --config deny.toml check -A license-not-encountered licenses; done
EOF
    step cargo-deny-competitors "${deny_competitors_cmd%$'\n'}"
    step cargo-deny-kennel-licenses 'ci/tool.sh cargo-deny cargo deny --manifest-path kennel/Cargo.toml --config deny.toml check -A license-not-encountered licenses'
    step cargo-deny-kennel 'ci/tool.sh cargo-deny cargo deny --manifest-path kennel/Cargo.toml --config kennel/deny.toml check bans sources'
    step cargo-shear 'ci/tool.sh cargo-shear cargo shear'
    step tool-versions 'ci/tool-versions.sh'
    step ignored-sources 'ci/ignored-sources.sh'
    step cargo-lock 'cargo metadata --locked --format-version 1 > /dev/null'
    step kennel-lock 'cd kennel && cargo metadata --locked --offline --format-version 1 > /dev/null'
    step --after cargo-lock clippy 'cargo clippy --workspace --lib --bins --all-features -- -D warnings && cargo clippy --workspace --tests --benches --examples --all-features -- -D warnings -A clippy::unwrap_used -A clippy::too_many_lines -A clippy::print_stdout -A clippy::print_stderr'
    step --after cargo-lock --after kennel-lock clippy-excluded 'ci/clippy-excluded.sh'
    for xtask_step in \
      xtask-notices xtask-kennel-manifest xtask-workflow-policy xtask-egress \
      xtask-os-services xtask-fixture-size xtask-image-pins xtask-runtimes \
      xtask-output-scans xtask-screenshots xtask-dependency-direction \
      xtask-package-dependencies xtask-mocking-lockfile xtask-telemetry \
      xtask-no-retry xtask-test-seams xtask-test-tiers xtask-received-requests \
      xtask-recordings xtask-mask-writers xtask-interrupted-locks \
      xtask-expect-invariant xtask-disallowed-methods xtask-debt-ratchets xtask-quarantine \
      xtask-chromium-surfaces xtask-chromium-protocol xtask-probes \
      xtask-seccomp xtask-containment xtask-container-rm xtask-child-cargo; do
      step --after xtask "$xtask_step" 'true'
    done
    ;;
esac

steps_end
