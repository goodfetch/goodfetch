#!/usr/bin/env bash
# Advisory Rust module structure check (`just deslop-please`, on-demand only;
# never run in the implementer loop or merge gate per owner decision OD-01):
# flags cycles of modules that use each other (`module-cycle`), items of a
# module and of its child that know each other (`tangle`), a struct field used
# outside its owner (`field-leak`), and a module whose callers use most of its
# functions (`shallow-module`).
# ci/deslop-please.allow lists the findings `main` and the spec branches open
# on 2026-11-26 held when the check came, each by deslop-please's key, which
# names modules and items, not lines. The check fails on a finding the list
# does not hold. A listed finding the tree no longer holds is a note, not a
# failure, so a spec branch the list was taken from stays green; remove it
# with `--shrink`. Spec #4005 fixes the listed findings crate by crate.
#
#   ci/deslop-please.sh            the check
#   ci/deslop-please.sh --shrink   removes from the list the findings that are
#                                  gone (`GOODFETCH_RUN_DESLOP=1 just deslop-please-shrink`);
#                                  it never adds one
#
# On-demand execution (`OD-01`):
#   - Never wired into `just lint`, the implementer loop, or merge gates.
#   - `GOODFETCH_RUN_DESLOP=0` skips cleanly (exit 0).
#   - Under `CI` (automated pipeline), skips unless `GOODFETCH_RUN_DESLOP=1`.
#   - Direct local invocation (`ci/deslop-please.sh`, or
#     `GOODFETCH_RUN_DESLOP=1 just deslop-please` through host `just` shims)
#     runs the check on demand.
#
# Left out: `long-file` and `wide-directory`, which deslop-please also
# reports. They are caps on a file's lines and a folder's entries, and ADR
# 0126 rejected a cap in favour of its `Size:` alarm (ADR 0126's note of
# 2026-11-26).
#
# Exempted from `shallow-module` only: pure wire-protocol DTO modules
# (`goodfetch_protocol::catalog`, `goodfetch_protocol::plugin`), whose public
# types are consumed directly across crates by design. `module-cycle`,
# `tangle`, and `field-leak` remain gated on them.
#
# Neither this script nor `ci/deslop-please.allow` is part of the merge gate
# (`OD-01`; `ci/protected-files.toml`). The check reads the tree alone, never
# the change's base.
set -euo pipefail
cd "$(dirname "$0")/.."

case "${GOODFETCH_RUN_DESLOP:-}" in
  "" | 1) ;;
  0)
    echo "deslop-please skipped (GOODFETCH_RUN_DESLOP=0; on-demand advisory only per OD-01)"
    exit 0
    ;;
  *)
    echo "error: GOODFETCH_RUN_DESLOP must be 0 or 1 (got: ${GOODFETCH_RUN_DESLOP})" >&2
    exit 2
    ;;
esac
if [[ -n ${CI:-} && ${GOODFETCH_RUN_DESLOP:-0} != "1" ]]; then
  echo "deslop-please skipped in CI (on-demand advisory only per OD-01; set GOODFETCH_RUN_DESLOP=1 to opt in)"
  exit 0
fi

list=ci/deslop-please.allow
ignored='["long-file", "wide-directory"]'
shallow_exempt='["goodfetch_protocol::catalog", "goodfetch_protocol::plugin"]'
gated=".diagnostics[] | select((.lint as \$lint | \$ignored | index(\$lint) | not) and (.lint != \"shallow-module\" or (.key as \$key | \$shallow_exempt | index(\$key) | not)))"

# deslop-please exits 1 whenever it reports a finding, with its JSON still
# whole; a run that wrote nothing failed on its own.
if [[ ${1:-} == --shrink ]]; then
  report=$(deslop-please --json) || [[ -n ${report:-} ]] || exit 1
  current=$(jq -r --argjson ignored "$ignored" --argjson shallow_exempt "$shallow_exempt" "$gated"' | "\(.lint) \(.key)"' <<< "$report" | LC_ALL=C sort -u)
  kept=$({ grep -v '^#' "$list" || true; } | LC_ALL=C sort -u | LC_ALL=C comm -12 - <(printf '%s\n' "$current"))
  {
    grep '^#' "$list" || true
    [[ -z $kept ]] || printf '%s\n' "$kept"
  } > "$list.new"
  mv "$list.new" "$list"
  echo "$list: $({ grep -vc '^#' "$list" || true; }) findings kept."
  exit 0
fi

report=$(deslop-please --allow "$list" --json) || [[ -n ${report:-} ]] || exit 1
new=$(jq -r --argjson ignored "$ignored" --argjson shallow_exempt "$shallow_exempt" "$gated"' | "error[\(.lint)]: \(.message)\n  --> \(.file // "?"):\(.line // 0)\n  key: \(.key)" + ((.notes // []) | map("\n  = note: " + .) | join(""))' <<< "$report")
gone=$(jq -r '.fixed_allowed' <<< "$report")

if [[ $gone != 0 ]]; then
  echo "note: $gone findings of $list are gone from the tree; \`ci/deslop-please.sh --shrink\` (or \`GOODFETCH_RUN_DESLOP=1 just deslop-please-shrink\`) removes them."
fi
if [[ -n $new ]]; then
  printf '%s\n' "$new"
  echo "error: deslop-please found module structure $list does not list. Fix it at the module's interface, not by a move that only hides it."
  exit 1
fi
