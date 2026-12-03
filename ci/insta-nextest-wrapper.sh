#!/usr/bin/env bash
# Wrapper passed via `INSTA_CARGO_NEXTEST_BIN` when `just test` invokes
# `cargo insta test --test-runner nextest` (`E5`, #4324): runs the real
# `cargo-nextest` binary and records its true raw exit status (0, 100 for test
# failures, or non-100 for compile/runner crashes) to
# `$GOODFETCH_NEXTEST_EXIT_FILE` before returning it to `cargo-insta`, so
# `cargo-insta`'s exit-1 collapse never hides nextest's real status or
# conflates snapshot rejections with nextest exit 100.
set -euo pipefail

resume_filter=
if [[ -n ${GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE:-} && -s ${GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE} ]]; then
  while IFS= read -r resume_line || [[ -n $resume_line ]]; do
    [[ -n $resume_line ]] || continue
    resume_filter="${resume_filter:+$resume_filter | }($resume_line)"
  done <"$GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE"
fi

rc=0
if [[ -n $resume_filter && $# -ge 1 ]]; then
  subcmd=$1
  shift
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
    combined="($existing_e) & ($resume_filter)"
  else
    combined=$resume_filter
  fi
  if [[ -n ${GOODFETCH_REAL_CARGO_NEXTEST:-} ]]; then
    "$GOODFETCH_REAL_CARGO_NEXTEST" nextest "$subcmd" -E "$combined" ${passthru[@]+"${passthru[@]}"} || rc=$?
  else
    "${CARGO:-cargo}" nextest "$subcmd" -E "$combined" ${passthru[@]+"${passthru[@]}"} || rc=$?
  fi
else
  if [[ -n ${GOODFETCH_REAL_CARGO_NEXTEST:-} ]]; then
    "$GOODFETCH_REAL_CARGO_NEXTEST" nextest "$@" || rc=$?
  else
    "${CARGO:-cargo}" nextest "$@" || rc=$?
  fi
fi
if [[ -n ${GOODFETCH_NEXTEST_EXIT_FILE:-} ]]; then
  printf '%s\n' "$rc" >"$GOODFETCH_NEXTEST_EXIT_FILE" || true
fi
exit "$rc"
