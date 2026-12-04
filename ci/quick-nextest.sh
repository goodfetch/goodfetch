#!/usr/bin/env bash
# The `cargo nextest` that the Quick suite's `cargo insta test` runs, through
# INSTA_CARGO_NEXTEST_BIN: `cargo nextest` with the arguments cargo-insta
# gives, and with a filterset that keeps the tests of the workspace members
# GOODFETCH_QUICK_PACKAGES names, space-separated, when it names any. `just
# test quick` builds every member's in-process tests, so its build is the
# same whatever changed, and selects through this filterset, which
# cargo-insta has no option for: it hands its trailing arguments to the test
# binaries. With no member named, every test runs.
# It keeps to bash 3.2, which stock macOS runs.
set -euo pipefail

cargo=${CARGO:-cargo}
command=$1
shift
filter=
for name in ${GOODFETCH_QUICK_PACKAGES:-}; do
  filter="${filter:+$filter | }package(=$name)"
done
passthru=()
existing_e=
seen_dd=0
while [[ $# -gt 0 ]]; do
  if (( seen_dd )); then
    passthru+=("$1")
    shift
    continue
  fi
  case "$1" in
    --)
      seen_dd=1
      passthru+=("$1")
      shift
      ;;
    -E|--filterset)
      if [[ $# -ge 2 ]]; then
        existing_e="${existing_e:+$existing_e | }($2)"
        shift 2
      else
        passthru+=("$1")
        shift
      fi
      ;;
    --filterset=*)
      val=${1#--filterset=}
      existing_e="${existing_e:+$existing_e | }($val)"
      shift
      ;;
    *)
      passthru+=("$1")
      shift
      ;;
  esac
done
if [[ -n $existing_e ]]; then
  if [[ -n $filter ]]; then
    filter="($filter) & ($existing_e)"
  else
    filter=$existing_e
  fi
fi
resume_filter=
if [[ -n ${GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE:-} && -s ${GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE} ]]; then
  while IFS= read -r resume_line || [[ -n $resume_line ]]; do
    [[ -n $resume_line ]] || continue
    resume_filter="${resume_filter:+$resume_filter | }($resume_line)"
  done <"$GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE"
fi
if [[ -n $resume_filter ]]; then
  if [[ -n $filter ]]; then
    filter="($filter) & ($resume_filter)"
  else
    filter=$resume_filter
  fi
fi
rc=0
if [[ -z $filter ]]; then
  if [[ -n ${GOODFETCH_REAL_CARGO_NEXTEST:-} ]]; then
    "$GOODFETCH_REAL_CARGO_NEXTEST" nextest "$command" ${passthru[@]+"${passthru[@]}"} || rc=$?
  else
    "$cargo" nextest "$command" ${passthru[@]+"${passthru[@]}"} || rc=$?
  fi
else
  if [[ -n ${GOODFETCH_REAL_CARGO_NEXTEST:-} ]]; then
    "$GOODFETCH_REAL_CARGO_NEXTEST" nextest "$command" -E "$filter" ${passthru[@]+"${passthru[@]}"} || rc=$?
  else
    "$cargo" nextest "$command" -E "$filter" ${passthru[@]+"${passthru[@]}"} || rc=$?
  fi
fi
if [[ -n ${GOODFETCH_NEXTEST_EXIT_FILE:-} ]]; then
  printf '%s\n' "$rc" >"$GOODFETCH_NEXTEST_EXIT_FILE" || true
fi
exit "$rc"
