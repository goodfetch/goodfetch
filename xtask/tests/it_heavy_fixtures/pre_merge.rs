//! The Pre-merge suite on a local host (`just pre-merge`, `ci/pre-merge.sh`),
//! which the local gate runs before every merge (ADR 0135): every check of
//! TESTING.md's Pre-merge tier runs, the ones that need Linux beside the host
//! steps, and the suite fails when any of them fails. The steps run through a
//! stand-in `just` that records each call. The local gate is repository
//! tooling, so the module declares no Feature.
#![cfg(unix)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use rstest::rstest;

use crate::common::helpers::value;
use crate::common::workspace::Workspace;
use crate::merge_pr::until;

/// One entry of a form's step list, as `xtask gate steps` gives it: its
/// name and its kind (`step`, `beside`, `after` or `command`).
struct Listed {
    name: String,
    kind: String,
}

/// The steps `just pre-merge <form>` runs, in their order, from the
/// repository's own `xtask gate steps`.
fn listed(workspace: &Workspace, form: &str) -> Vec<Listed> {
    let outcome = workspace.xtask(&["gate", "steps", "--form", form]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    value(&outcome, "steps")
        .split(' ')
        .map(|name| Listed {
            name: name.to_owned(),
            kind: value(&outcome, &format!("{name}.kind")),
        })
        .collect()
}

/// The calls `just pre-merge all` makes on the host, in their order. Each
/// form's calls are spelled here, never read from `xtask gate steps`: a step
/// that loses `--check` or `all` still runs and passes, with less of a check
/// behind its green, so it has to fail a test. The Pre-merge suite's step
/// runs the exercise audit after its suite. No full form runs the Quick
/// suite, whose every test the Pre-merge suite runs (ADR 0135's amendment of
/// 2026-11-22).
const ALL_HOST_CALLS: [&str; 28] = [
    "dco",
    "commit-messages",
    "floor-guard",
    "commit-leaks",
    "audit",
    "notices",
    "cross-compile",
    "lint",
    "feature-combinations",
    "fuzz-check",
    "proofs",
    "msrv",
    "journeys-tasks --check",
    "features-tests clients-tests",
    "docs-site-build",
    "docs-site-links",
    "docs-site-axe",
    "_docs-samples-extract",
    "_test-nextest-prepare ci target/t2-metadata",
    "test pre-merge --rust-only",
    "_test-tools",
    "test pre-merge --shuffled-all --playwright-only",
    "test pre-merge --shuffled-all --pytest-only",
    "test pre-merge --shuffled-all --vitest-only",
    "_docs-samples-check",
    "features-audit",
    "stress",
    "_kennel all",
];

fn is_split_non_rust_call(call: &str) -> bool {
    call.ends_with(" --vitest-only")
        || call.ends_with(" --playwright-only")
        || call.ends_with(" --pytest-only")
}

const STAGE2_CALL_ANCHORS: [&str; 12] = [
    "cross-compile",
    "lint",
    "lint-documents",
    "feature-combinations",
    "fuzz-check",
    "proofs",
    "msrv",
    "_suite quick all",
    "counts --fast",
    "journeys-tasks --check",
    "features-tests clients-tests",
    "codegen-tests",
];

const STAGE2_RECORD_ANCHORS: [&str; 12] = [
    "cross-compile",
    "lint",
    "lint-documents",
    "feature-combinations",
    "fuzz-check",
    "proofs",
    "msrv",
    "quick",
    "counts-fast",
    "journeys-tasks",
    "features-tests",
    "codegen-tests",
];

/// Normalizes concurrent non-Cargo steps (`audit` inside `Stage::PreFilter`,
/// `docs-site-build` -> `docs-site-links` inside `Stage::QuickAndLint`, and
/// post-`docs-site-build` non-Cargo consumers `docs-site-links` and
/// `docs-site-axe` immediately after `docs-site-build`) without masking stage
/// or dependency violations.
fn normalize_concurrent_stage_steps<T: AsRef<str>>(items: &mut Vec<T>, stage2_anchors: &[&str]) {
    let pos_of = |list: &[T], target: &str| list.iter().position(|item| item.as_ref() == target);
    let max_anchor = |list: &[T]| {
        stage2_anchors
            .iter()
            .filter_map(|anchor| pos_of(list, anchor))
            .max()
    };

    // 1. Normalize `audit` within `Stage::PreFilter` (strictly before any Stage 2 step).
    if let (Some(audit_pos), Some(notices_pos)) = (pos_of(items, "audit"), pos_of(items, "notices"))
    {
        let pre_filter_start = items
            .iter()
            .position(|item| {
                matches!(
                    item.as_ref(),
                    "dco"
                        | "commit-messages"
                        | "floor-guard"
                        | "commit-leaks"
                        | "audit"
                        | "notices"
                )
            })
            .unwrap_or(0);
        let stage2_start = stage2_anchors
            .iter()
            .chain(["docs-site-build", "docs-site-links"].iter())
            .filter_map(|anchor| pos_of(items, anchor))
            .min();
        if audit_pos >= pre_filter_start
            && stage2_start.is_none_or(|s2| audit_pos < s2)
            && audit_pos + 1 != notices_pos
        {
            let audit = items.remove(audit_pos);
            let new_notices_pos = pos_of(items, "notices").unwrap();
            items.insert(new_notices_pos, audit);
        }
    }

    // 2. Normalize `docs-site-build` -> `docs-site-links` within `Stage::QuickAndLint`.
    let pre_filter_end = pos_of(items, "notices").or_else(|| pos_of(items, "commit-leaks"));
    if let Some(build_pos) = pos_of(items, "docs-site-build") {
        let links_pos = pos_of(items, "docs-site-links");
        let stage_ok = pre_filter_end.is_none_or(|end| build_pos > end)
            && links_pos.is_none_or(|lp| lp > build_pos);
        if stage_ok && let Some(last_s2_pos) = max_anchor(items) {
            if let Some(lp) = links_pos
                && lp < last_s2_pos
            {
                let links = items.remove(lp);
                let anchor_pos = max_anchor(items).unwrap();
                items.insert(anchor_pos + 1, links);
            }
            let cur_build = pos_of(items, "docs-site-build").unwrap();
            let anchor_pos = max_anchor(items).unwrap();
            if cur_build < anchor_pos {
                let build = items.remove(cur_build);
                let new_anchor_pos = max_anchor(items).unwrap();
                items.insert(new_anchor_pos + 1, build);
            }
        }
    }

    // 3. Normalize concurrent non-Cargo post-`docs-site-build` consumers
    //    (`docs-site-links`, `docs-site-axe`) in canonical order immediately
    //    after `docs-site-build`, so any concurrent ordering with
    //    `docs-samples-changed` or later Stage 3 steps stays canonical without
    //    moving `docs-samples-changed` or masking dependency violations.
    if let Some(build_pos) = pos_of(items, "docs-site-build") {
        let mut insert_at = build_pos + 1;
        for step in ["docs-site-links", "docs-site-axe"] {
            if let Some(pos) = pos_of(items, step)
                && pos > build_pos
            {
                if pos != insert_at {
                    let item = items.remove(pos);
                    let target = if pos < insert_at {
                        insert_at - 1
                    } else {
                        insert_at
                    };
                    items.insert(target, item);
                }
                insert_at += 1;
            }
        }
    }
}

/// Normalizes the order of concurrent calls:
/// - contiguous split non-Rust runner calls (`--playwright-only`, `--pytest-only`, `--vitest-only`)
/// - `audit`, `docs-site-build`, `docs-site-links`, and `docs-site-axe` (`R-7`, `#4529`; `#4387`).
fn normalize_non_rust_order(mut calls: Vec<String>) -> Vec<String> {
    let mut i = 0;
    while i < calls.len() {
        if is_split_non_rust_call(&calls[i]) {
            let start = i;
            while i < calls.len() && is_split_non_rust_call(&calls[i]) {
                i += 1;
            }
            calls[start..i].sort();
        } else {
            i += 1;
        }
    }
    normalize_concurrent_stage_steps(&mut calls, &STAGE2_CALL_ANCHORS);
    calls
}

fn normalize_recorded_steps(mut recorded: Vec<&str>) -> Vec<&str> {
    normalize_concurrent_stage_steps(&mut recorded, &STAGE2_RECORD_ANCHORS);
    recorded
}

/// The calls `just pre-merge` alone makes on the host, in their order.
const CHANGED_HOST_CALLS: [&str; 21] = [
    "dco",
    "commit-messages",
    "floor-guard",
    "commit-leaks",
    "audit",
    "notices",
    "cross-compile",
    "lint",
    "feature-combinations",
    "fuzz-check",
    "proofs",
    "msrv",
    "journeys-tasks --check",
    "features-tests clients-tests",
    "docs-site-build",
    "docs-site-links",
    "docs-site-axe",
    "_suite pre-merge",
    "features-audit",
    "stress",
    "_kennel",
];

/// The calls of the steps the full gate and `just pre-merge` alone run beside
/// the host's, TLC's with `all` in the full gate, without it alone.
const BESIDE_CALLS: [&str; 10] = [
    "perf",
    "counted-rows",
    "linux",
    "visual",
    "_tlc all",
    "_tlc",
    "miri",
    "loom",
    "simulation",
    "windows",
];

/// The full gate's calls beside the host's, sorted.
const ALL_BESIDE_CALLS: [&str; 9] = [
    "_tlc all",
    "counted-rows",
    "linux",
    "loom",
    "miri",
    "perf",
    "simulation",
    "visual",
    "windows",
];

/// The calls `just pre-merge quick` makes, in their order: includes
/// `codegen-tests` and (when `Job::Docs` is selected) docs-site build, offline
/// links, and changed `docs-samples` (`N5`, #4344; `docs-site-axe` stays in
/// `docs`, `t2`, and `all`).
const QUICK_CALLS: [&str; 15] = [
    "dco",
    "commit-messages",
    "floor-guard",
    "commit-leaks",
    "audit",
    "notices",
    "cross-compile",
    "lint",
    "_suite quick all",
    "counts --fast",
    "journeys-tasks --check",
    "codegen-tests",
    "docs-site-build",
    "docs-site-links",
    "docs-samples-changed",
];

/// The calls `just pre-merge docs` makes, in their order (`N5`, #4344).
const DOCS_CALLS: [&str; 9] = [
    "dco",
    "commit-messages",
    "floor-guard",
    "commit-leaks",
    "lint-documents",
    "docs-site-build",
    "docs-site-links",
    "docs-site-axe",
    "docs-samples-changed",
];

/// `setup`, then `calls`, then `last`, as a run lists them.
fn calls_between(setup: &[&str], calls: &[&str], last: &[&str]) -> Vec<String> {
    [setup, calls, last]
        .concat()
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// An incremental gate's plan (ADR 0135), in `xtask gate plan`'s keys: each
/// step of the full and quick gates runs in full but those `actions` gives as
/// `(<step>, <action>, <members>, <why>)`, and the stress run compares the
/// head with the change's base (`stress.base=-`). A plan whose `head` is
/// `none` records nothing.
fn plan(
    workspace: &Workspace,
    previous: &str,
    head: &str,
    members: &str,
    unowned: &str,
    actions: &[(&str, &str, &str, &str)],
) -> String {
    let mut text = format!(
        "previous={previous}\nhead={head}\nmembers={members}\nunowned={unowned}\nperf.base=-\n"
    );
    let mut seen = std::collections::BTreeSet::new();
    for step in listed(workspace, "all")
        .into_iter()
        .chain(listed(workspace, "quick"))
        .chain(listed(workspace, "t2"))
        .chain(listed(workspace, "docs"))
        .filter(|step| step.kind != "command" && seen.insert(step.name.clone()))
    {
        let (action, members, why) = actions.iter().find(|(name, ..)| *name == step.name).map_or(
            ("run", "-", "no earlier run"),
            |(_, action, members, why)| (*action, *members, *why),
        );
        let name = step.name;
        let _ = write!(
            text,
            "{name}.action={action}\n{name}.members={members}\n{name}.why={why}\n"
        );
    }
    text
}

/// A plan with no earlier run, every step run in full, for `head`.
fn no_earlier_run(workspace: &Workspace, head: &str) -> String {
    plan(workspace, "none", head, "-", "-", &[])
}

/// The OS-service setup the suite runs first on a Linux host, which runs the
/// tests only Linux decides itself (`ci/linux.sh`); elsewhere `just linux`'s
/// container sets the services up for them.
const HOST_SETUP: &[&str] = if cfg!(target_os = "linux") {
    &["_os-services"]
} else {
    &[]
};

/// A stand-in `just` that appends its arguments to `calls`, and them with
/// the OS services' variables it was given to `variables`, and fails with
/// status 3 when they are `failing`'s content, or with the status a
/// `statuses` line `<arguments>=<status>` gives them; first it writes them
/// to the file a `leaving` line `<arguments>=<file>` gives them, as a step
/// leaves its result file or clears an earlier step's. As `just _gate-plan` it
/// prints `plan`'s content, the incremental gate's plan, when there is one,
/// else a plan that runs every step and records nothing; as `just
/// _gate-steps` it prints `listing`'s content when there is one, else runs
/// the repository's own `xtask gate steps`.
/// When they are `lingering`'s content, it starts a child, as `just perf`'s
/// recipe starts `xtask perf build` and its `cargo bench`, its output
/// thrown away, writes the child's process ID to `descendant` and waits for
/// it; the failing step then fails only once that child has started. When
/// they are `late`'s content, it fails with status 3 once the run's output
/// holds `awaiting`'s text, and when they are `slow`'s content it passes once
/// that output holds it. When `holding` lists them, one call a line, it
/// appends them to `held` and waits while `hold` exists.
fn stand_in_just(workspace: &Workspace) -> PathBuf {
    let folder = workspace.path().join("stand-in");
    std::fs::create_dir_all(&folder).unwrap();
    let script = format!(
        r#"#!/bin/sh
call_args="$*"
write_standin_manifest() {{
  case "$1" in
    _gate-*) return 0 ;;
  esac
  [ -n "${{GOODFETCH_EVIDENCE_DIR:-}}" ] || return 0
  if [ -f "{omit_manifest}" ] && grep -qxF -- "$call_args" "{omit_manifest}"; then
    return 0
  fi
  rc=${{2:-0}}
  mkdir -p "$GOODFETCH_EVIDENCE_DIR"
  inv=$(basename "$GOODFETCH_EVIDENCE_DIR")
  step="${{GOODFETCH_EVIDENCE_STEP:-step}}"
  runners=""
  add_xml() {{
    if [ -f "$2" ]; then
      cp "$2" "$GOODFETCH_EVIDENCE_DIR/$1.xml"
      [ -z "$runners" ] || runners="$runners,"
      runners="$runners{{\"runner\":\"$1\",\"exit_status\":$rc,\"junit_paths\":[\"$1.xml\"]}}"
    fi
  }}
  case "$call_args" in
    *"--vitest-only"*)
      add_xml vitest target/junit/vitest.xml
      ;;
    *"--playwright-only"*)
      add_xml playwright target/junit/playwright.xml
      ;;
    *"--pytest-only"*)
      add_xml pytest target/junit/pytest.xml
      ;;
    *"--rust-only"*)
      add_xml nextest target/nextest/t2/junit.xml
      add_xml nextest target/nextest/ci/junit.xml
      add_xml nextest target/nextest/quick/junit.xml
      ;;
    *)
      add_xml nextest target/nextest/t2/junit.xml
      add_xml nextest target/nextest/ci/junit.xml
      add_xml nextest target/nextest/quick/junit.xml
      add_xml vitest target/junit/vitest.xml
      add_xml playwright target/junit/playwright.xml
      add_xml pytest target/junit/pytest.xml
      ;;
  esac
  if [ "$step" = smoke-journeys ]; then
    for sxml in target/smoke-junit/*.xml; do
      [ -f "$sxml" ] || continue
      base=$(basename "$sxml")
      rname=${{base%.xml}}
      cp "$sxml" "$GOODFETCH_EVIDENCE_DIR/$base"
      [ -z "$runners" ] || runners="$runners,"
      runners="$runners{{\"runner\":\"$rname\",\"exit_status\":$rc,\"junit_paths\":[\"$base\"]}}"
    done
  fi
  printf '{{"schema_version":1,"invocation_id":"%s","step":"%s","exit_status":%s,"runners":[%s],"non_test_failures":[]}}\n' \
    "$inv" "$step" "$rc" "$runners" >"$GOODFETCH_EVIDENCE_DIR/manifest.json"
}}
first_arg="$1"
trap 'ec=$?; write_standin_manifest "$first_arg" "$ec"' EXIT
echo "$*" >>"{calls}"
echo "$*|${{DBUS_SESSION_BUS_ADDRESS:-}}|${{GOODFETCH_OS_SERVICES:-}}|${{GOODFETCH_TEST_DNS_NAMESPACE:-}}" >>"{variables}"
echo "$*|${{NEXTEST_TEST_THREADS-unset}}|${{CARGO_BUILD_JOBS-unset}}" >>"{caps}"
if [ -f "{leaving}" ]; then
  left=$(awk -v call="$*=" 'index($0, call) == 1 {{ print substr($0, length(call) + 1) }}' "{leaving}")
  if [ -n "$left" ]; then mkdir -p "$(dirname "$left")" && echo "$*" >"$left"; fi
fi
if [ "$1" = _gate-steps ]; then
  if [ -f "{listing}" ]; then cat "{listing}"; exit 0; fi
  exec "{xtask}" gate steps --form "$2"
fi
if [ "$1" = _gate-run ]; then shift; exec "{xtask}" gate run "$@"; fi
if [ "$1" = _gate-circuit-breaker ]; then shift; exec "{xtask}" gate circuit-breaker "$@"; fi
if [ "$1" = _gate-evaluate-ratchet ]; then shift; exec "{xtask}" gate evaluate-ratchet "$@"; fi
if [ "$1" = _gate-docs-axe ]; then shift; exec "{xtask}" gate docs-axe "$@"; fi
if [ "$1" = _gate-validate-evidence ]; then shift; exec "{xtask}" gate validate-evidence --dir "$1"; fi
if [ "$1" = _gate-inventory ]; then
  shift
  if [ -f "{inventory_listings}" ]; then
    exec "{xtask}" gate inventory --listings-dir "$(cat "{inventory_listings}")" "$@"
  fi
  exit 0
fi
if [ "$1" = _gate-ingest-results ] && [ -f "{real_ingest}" ]; then
  exec "{xtask}" results ingest --local --store "$(cat "{real_ingest}")" --form "$2" --status "$3"
fi
if [ "$1" = _gate-plan ]; then
  if [ -f "{plan}" ]; then cat "{plan}"; else cat "{default_plan}"; fi
fi
if [ -f "{statuses}" ]; then
  status=$(awk -v call="$*=" 'index($0, call) == 1 {{ print substr($0, length(call) + 1) }}' "{statuses}")
  [ -z "$status" ] || exit "$status"
fi
if [ -f "{failing}" ] && [ "$*" = "$(cat "{failing}")" ]; then
  waited=0
  while [ -f "{lingering}" ] && [ ! -s "{descendant}" ] && [ $waited -lt 300 ]; do
    sleep 0.1
    waited=$((waited + 1))
  done
  exit 3
fi
if [ -f "{late}" ] && [ "$*" = "$(cat "{late}")" ]; then
  waited=0
  while ! grep -qF -- "$(cat "{awaiting}")" "{stdout}" && [ $waited -lt 300 ]; do
    sleep 0.1
    waited=$((waited + 1))
  done
  exit 3
fi
if [ -f "{slow}" ] && [ "$*" = "$(cat "{slow}")" ]; then
  waited=0
  while ! grep -qF -- "$(cat "{awaiting}")" "{stdout}" && [ $waited -lt 300 ]; do
    sleep 0.1
    waited=$((waited + 1))
  done
  exit 0
fi
if [ -f "{lingering}" ] && [ "$*" = "$(cat "{lingering}")" ]; then
  sleep 300 >/dev/null 2>&1 &
  echo $! >"{descendant}"
  wait
fi
if [ -f "{holding}" ] && grep -qxF -- "$*" "{holding}"; then
  echo "$*" >>"{held}"
  while [ -f "{hold}" ]; do sleep 0.02; done
fi
if [ -f "{killing}" ] && [ "$*" = "$(cat "{killing}")" ]; then
  kill -KILL "$PPID"
  exit 0
fi
if [ -f "{orphan_step}" ] && [ "$*" = "$(cat "{orphan_step}")" ]; then
  if [ -e /dev/fd/8 ] || perl -e 'open(my $fh, ">>&=", 8) or exit 1; exit 0' 2>/dev/null; then
    echo "open" >"{fd8_state}"
  else
    echo "closed" >"{fd8_state}"
  fi
  sleep 30 </dev/null >/dev/null 2>&1 &
  echo $! >"{orphan_pid}"
fi
"#,
        calls = folder.join("calls").display(),
        variables = folder.join("variables").display(),
        caps = folder.join("caps").display(),
        listing = folder.join("listing").display(),
        plan = folder.join("plan").display(),
        default_plan = folder.join("default-plan").display(),
        xtask = env!("CARGO_BIN_EXE_xtask"),
        omit_manifest = folder.join("omit-manifest").display(),
        inventory_listings = folder.join("inventory-listings").display(),
        real_ingest = folder.join("real-ingest").display(),
        failing = folder.join("failing").display(),
        statuses = folder.join("statuses").display(),
        leaving = folder.join("leaving").display(),
        holding = folder.join("holding").display(),
        held = folder.join("held").display(),
        orphan_step = folder.join("orphan-step").display(),
        orphan_pid = folder.join("orphan-pid").display(),
        fd8_state = folder.join("fd8-state").display(),
        hold = folder.join("hold").display(),
        killing = folder.join("killing").display(),
        lingering = folder.join("lingering").display(),
        descendant = folder.join("descendant").display(),
        late = folder.join("late").display(),
        slow = folder.join("slow").display(),
        awaiting = folder.join("awaiting").display(),
        stdout = folder.join("stdout").display(),
    );
    std::fs::write(
        folder.join("default-plan"),
        no_earlier_run(workspace, "none"),
    )
    .unwrap();
    let just = folder.join("just");
    std::fs::write(&just, script).unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&just, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    folder
}

struct Run {
    code: Option<i32>,
    /// The steps' calls, the incremental gate's own aside.
    calls: Vec<String>,
    /// The incremental gate's calls: `_gate-plan`, `_gate-record <layer> <head> <step> <status>`;
    /// the step list's, `_gate-steps <form>`, are in neither.
    gate: Vec<String>,
    /// Signed run-closed marker calls (`_gate-close <head> ...`, `R3` / `P19`).
    close: Vec<String>,
    /// Local JUnit history ingest calls (`_gate-ingest-results <form> <status>`).
    ingest: Vec<String>,
    /// Each call as `<arguments>|<session bus>|<GOODFETCH_OS_SERVICES>|<GOODFETCH_TEST_DNS_NAMESPACE>`.
    variables: Vec<String>,
    stdout: String,
    stderr: String,
}

/// The session bus that the stand-in setup's environment file names.
const BUS: &str = "unix:path=/stand-in/bus";

/// Runs the repository's `ci/pre-merge.sh` in the workspace, with the
/// stand-in first on `PATH`.
fn pre_merge(workspace: &Workspace, stand_in: &Path, args: &[&str]) -> Run {
    pre_merge_with_env(workspace, stand_in, args, &[])
}

/// Runs `ci/pre-merge.sh` with these variables added, and the environment
/// file `ci/os-services.sh setup` writes in the workspace's temporary folder.
fn pre_merge_with_env(
    workspace: &Workspace,
    stand_in: &Path,
    args: &[&str],
    variables: &[(&str, &str)],
) -> Run {
    workspace.write(
        "runner-temp/goodfetch-os-services/env",
        format!("DBUS_SESSION_BUS_ADDRESS={BUS}\n").as_bytes(),
    );
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/pre-merge.sh");
    let path = format!("{}:/usr/bin:/bin", stand_in.display());
    // Its output goes to files, not pipes, so a process it leaves behind
    // holding them cannot keep the run from ending.
    let stdout = stand_in.join("stdout");
    let stderr = stand_in.join("stderr");
    let mut command = workspace.command(script);
    command.env_remove("GOODFETCH_GATE_IN_CGROUP");
    for (key, _) in std::env::vars() {
        if key.starts_with("GOODFETCH_GATE_RUNTIME_") {
            command.env_remove(key);
        }
    }
    let status = command
        .args(args)
        .env("PATH", path)
        .env("RUNNER_TEMP", workspace.path().join("runner-temp"))
        // The fixture is no repository, whose common directory holds the
        // records (ci/gate-records.sh).
        .env("GOODFETCH_GATE_RECORDS", "records")
        .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
        .envs(variables.iter().copied())
        .stdout(std::fs::File::create(&stdout).unwrap())
        .stderr(std::fs::File::create(&stderr).unwrap())
        .status()
        .unwrap();
    let read = |file: &str| -> Vec<String> {
        std::fs::read_to_string(stand_in.join(file))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    };
    let is_gate = |call: &String| call.starts_with("_gate-");
    let raw_calls = read("calls");
    let close: Vec<String> = raw_calls
        .iter()
        .filter(|call| call.starts_with("_gate-close "))
        .cloned()
        .collect();
    let ingest: Vec<String> = raw_calls
        .iter()
        .filter(|call| call.starts_with("_gate-ingest-results "))
        .cloned()
        .collect();
    let (gate, calls) = raw_calls
        .into_iter()
        .filter(|call| {
            !call.starts_with("_gate-steps ")
                && !call.starts_with("_gate-run ")
                && !call.starts_with("_gate-close ")
                && !call.starts_with("_gate-circuit-breaker ")
                && !call.starts_with("_gate-evaluate-ratchet ")
                && !call.starts_with("_gate-validate-evidence ")
                && !call.starts_with("_gate-inventory ")
                && !call.starts_with("_gate-ingest-results ")
        })
        .partition(is_gate);
    Run {
        code: status.code(),
        calls,
        gate,
        close,
        ingest,
        variables: read("variables")
            .into_iter()
            .filter(|call| !is_gate(call))
            .collect(),
        stdout: String::from_utf8_lossy(&std::fs::read(stdout).unwrap()).into_owned(),
        stderr: String::from_utf8_lossy(&std::fs::read(stderr).unwrap()).into_owned(),
    }
}

#[test]
fn every_pre_merge_check_runs_and_the_skipped_parts_are_listed_last() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let (mut beside, host): (Vec<String>, Vec<String>) = run
        .calls
        .into_iter()
        .partition(|call| BESIDE_CALLS.contains(&call.as_str()));
    beside.sort();
    assert_eq!(beside, ALL_BESIDE_CALLS);
    assert_eq!(
        normalize_non_rust_order(host),
        calls_between(HOST_SETUP, &ALL_HOST_CALLS, &["_skips-report"])
    );
}

#[test]
fn without_all_the_suites_run_over_what_changed() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);

    let run = pre_merge(&workspace, &stand_in, &[]);

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let (mut beside, host): (Vec<String>, Vec<String>) = run
        .calls
        .into_iter()
        .partition(|call| BESIDE_CALLS.contains(&call.as_str()));
    beside.sort();
    assert_eq!(
        beside,
        [
            "_tlc",
            "counted-rows",
            "linux",
            "loom",
            "miri",
            "perf",
            "simulation",
            "visual",
            "windows"
        ]
    );
    assert_eq!(
        normalize_non_rust_order(host),
        calls_between(HOST_SETUP, &CHANGED_HOST_CALLS, &["_skips-report"])
    );
}

#[test]
fn the_quick_form_runs_the_checks_every_change_needs_and_nothing_beside() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);

    let run = pre_merge(&workspace, &stand_in, &["quick"]);

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        normalize_non_rust_order(run.calls),
        calls_between(HOST_SETUP, &QUICK_CALLS, &["_skips-report"])
    );
}

/// The quick gate plans by its form and layer (ADR 0135's amendment of
/// 2026-11-22): it reuses what its plan reuses, reruns the Quick suite's
/// part over the members the plan names, ends red on a unit a hosted run
/// ended red on the head's tree without running it again, and records each
/// step it ran.
#[test]
fn the_quick_gate_follows_its_plan_and_records_each_step_it_runs() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let quick_plan = plan(
        &workspace,
        "earlier",
        "planned",
        "a b c :unowned",
        "website/pages.spec.ts",
        &[
            ("lint", "reuse", "-", "green on hosted"),
            (
                "quick",
                "part",
                "a b :unowned",
                "the tree changed since earlier",
            ),
            (
                "codegen-tests",
                "red",
                "-",
                "red in the hosted run on 1234567",
            ),
        ],
    );
    std::fs::write(stand_in.join("plan"), quick_plan).unwrap();

    let run = pre_merge(&workspace, &stand_in, &["quick"]);

    assert_eq!(run.code, Some(1), "{}", run.stderr);
    let ran: Vec<&str> = QUICK_CALLS[..7]
        .iter()
        .copied()
        .chain([
            "test quick --shuffled-all a b website/pages.spec.ts",
            "counts --fast",
            "journeys-tasks --check",
            "docs-site-build",
            "docs-site-links",
        ])
        .collect();
    assert_eq!(
        normalize_non_rust_order(run.calls),
        calls_between(HOST_SETUP, &ran, &["_skips-report"])
    );
    assert!(
        run.stderr
            .contains("codegen-tests (red in the hosted run on 1234567): exit status 1"),
        "{}",
        run.stderr
    );
    assert_eq!(
        run.gate.first().map(String::as_str),
        Some("_gate-plan quick merge")
    );
    let recorded_steps: Vec<&str> = run.gate[1..]
        .iter()
        .map(|line| {
            let mut parts = line.split(' ');
            assert_eq!(parts.next(), Some("_gate-record"));
            assert_eq!(parts.next(), Some("merge"));
            assert_eq!(parts.next(), Some("planned"));
            let step = parts.next().unwrap();
            assert_eq!(parts.next(), Some("pass"));
            step
        })
        .collect();
    assert_eq!(
        normalize_recorded_steps(recorded_steps),
        [
            "dco",
            "commit-messages",
            "floor-guard",
            "commit-leaks",
            "audit",
            "notices",
            "cross-compile",
            "quick",
            "counts-fast",
            "journeys-tasks",
            "docs-site-build",
            "docs-site-links",
        ]
    );
}

/// A hosted job plans by the layer `hosted`: it leaves each step another
/// layer owns to it, and, with `GOODFETCH_GATE_ONLY`, runs that one step of
/// its form and records it by its layer.
#[rstest]
#[case::every_hosted_step(None, &["lint", "_suite quick all", "journeys-tasks --check", "codegen-tests"])]
#[case::one_step(Some("journeys-tasks"), &["journeys-tasks --check"])]
fn a_hosted_job_runs_the_hosted_steps_and_leaves_the_others_to_their_layers(
    #[case] only: Option<&str>,
    #[case] ran: &[&str],
) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let left: Vec<(&str, &str, &str, &str)> = QUICK_CALLS[..7]
        .iter()
        .copied()
        .chain([
            "counts-fast",
            "docs-site-build",
            "docs-site-links",
            "docs-site-axe",
            "docs-samples-changed",
        ])
        .map(|step| (step, "left", "-", "the local layer owns it"))
        .collect();
    let hosted_plan = plan(&workspace, "none", "planned", "-", "-", &left);
    std::fs::write(stand_in.join("plan"), hosted_plan).unwrap();
    let mut variables = vec![("GOODFETCH_GATE_LAYER", "hosted")];
    variables.extend(only.map(|step| ("GOODFETCH_GATE_ONLY", step)));

    let run = pre_merge_with_env(&workspace, &stand_in, &["quick"], &variables);

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        run.calls,
        calls_between(HOST_SETUP, ran, &["_skips-report"])
    );
    let not_run = match only {
        Some(step) => format!("Gate step lint: not run (this job runs {step} alone)"),
        None => "Gate step dco: not run (the local layer owns it)".to_owned(),
    };
    assert!(run.stdout.contains(&not_run), "{}", run.stdout);
    assert_eq!(
        run.gate.first().map(String::as_str),
        Some("_gate-plan quick hosted")
    );
    let names = |call: &&str| call.split(' ').next().unwrap_or(call).to_owned();
    let recorded: Vec<String> = run.gate[1..].to_vec();
    let expected: Vec<String> = ran
        .iter()
        .map(|call| {
            let step = match names(call).as_str() {
                "_suite" => "quick".to_owned(),
                name => name.to_owned(),
            };
            format!("_gate-record hosted planned {step} pass")
        })
        .collect();
    assert_eq!(recorded, expected);
}

/// The docs form runs its planned, recorded steps for a change of documents
/// alone (`xtask affected`'s `gate=docs`, `N5`, #4344), in their order.
#[test]
fn the_docs_form_runs_only_the_checks_that_read_documents_and_commits() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);

    let run = pre_merge(&workspace, &stand_in, &["docs"]);

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        normalize_non_rust_order(run.calls),
        calls_between(HOST_SETUP, &DOCS_CALLS, &["_skips-report"])
    );
    assert_eq!(
        run.gate.first().map(String::as_str),
        Some("_gate-plan docs merge")
    );
}

/// `just preflight` runs the full gate's units only the gate host runs, the
/// counted rows beside the stress run, and records each by the layer
/// `preflight`, so the full gate on the same tree reuses them.
#[test]
fn the_preflight_form_runs_the_counted_rows_and_the_stress_run_and_records_them_as_preflight() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), no_earlier_run(&workspace, "planned")).unwrap();

    let run = pre_merge(&workspace, &stand_in, &["preflight"]);

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let (beside, host): (Vec<String>, Vec<String>) = run
        .calls
        .into_iter()
        .partition(|call| BESIDE_CALLS.contains(&call.as_str()));
    assert_eq!(beside, ["counted-rows"]);
    assert_eq!(
        host,
        calls_between(HOST_SETUP, &["stress"], &["_skips-report"])
    );
    let mut recorded = run.gate[1..].to_vec();
    recorded.sort();
    assert_eq!(
        recorded,
        [
            "_gate-record preflight planned counts pass",
            "_gate-record preflight planned stress pass",
        ]
    );
}

/// The line of the gate's end that names a red step with its exit status.
fn red_line(step: &str, status: i32) -> String {
    format!("  {step}: exit status {status}\n")
}

/// A red step ends no form of the gate (ADR 0135's amendment of 2026-11-10):
/// the quick and docs forms run every other check too, in the same order,
/// and fail with the red step's status, naming it last.
#[rstest]
#[case::quick("quick", HOST_SETUP, &QUICK_CALLS)]
#[case::docs("docs", HOST_SETUP, &DOCS_CALLS)]
fn a_red_check_leaves_every_other_check_of_the_quick_and_docs_forms_running(
    #[case] form: &str,
    #[case] setup: &[&str],
    #[case] calls: &[&str],
) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("failing"), "floor-guard").unwrap();

    // Under `GOODFETCH_GATE_FAIL_FAST=0` (T3 / diagnostic keep-going mode),
    // every check still runs across stages.
    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &[form],
        &[("GOODFETCH_GATE_FAIL_FAST", "0")],
    );

    assert_eq!(run.code, Some(3), "{}", run.stderr);
    assert_eq!(
        normalize_non_rust_order(run.calls),
        calls_between(setup, calls, &["_skips-report"])
    );
    assert!(
        run.stderr.ends_with(&format!(
            "error: the gate is red: 1 step failed, and every other step ran\n{}",
            red_line("floor-guard", 3)
        )),
        "{}",
        run.stderr
    );
}

/// The steps a full gate records, in the order it records them: the host's
/// as each ends, then the steps beside once it has waited for them.
const RECORDED_STEPS: [&str; 29] = [
    "dco",
    "commit-messages",
    "floor-guard",
    "commit-leaks",
    "audit",
    "notices",
    "cross-compile",
    "lint",
    "feature-combinations",
    "fuzz-check",
    "proofs",
    "msrv",
    "journeys-tasks",
    "features-tests",
    "docs-site-build",
    "docs-site-links",
    "docs-site-axe",
    "pre-merge",
    "stress",
    "kennel",
    "perf",
    "counts",
    "linux",
    "visual",
    "tlc",
    "miri",
    "loom",
    "simulation",
    "windows",
];

/// A full gate's calls on the host when its Pre-merge suite's tests fail
/// outright: a green gate's, without the exercise audit, which runs only
/// after green tests or after nextest's tests alone failed (status 100).
const HOST_CALLS_WITHOUT_THE_AUDIT: [&str; 27] = [
    "dco",
    "commit-messages",
    "floor-guard",
    "commit-leaks",
    "audit",
    "notices",
    "cross-compile",
    "lint",
    "feature-combinations",
    "fuzz-check",
    "proofs",
    "msrv",
    "journeys-tasks --check",
    "features-tests clients-tests",
    "docs-site-build",
    "docs-site-links",
    "docs-site-axe",
    "_docs-samples-extract",
    "_test-nextest-prepare ci target/t2-metadata",
    "test pre-merge --rust-only",
    "_test-tools",
    "test pre-merge --shuffled-all --playwright-only",
    "test pre-merge --shuffled-all --pytest-only",
    "test pre-merge --shuffled-all --vitest-only",
    "_docs-samples-check",
    "stress",
    "_kennel all",
];

/// One red step, whichever it is, leaves the full gate's verdict as it was,
/// red with that step's exit status, and stops no other step: the host's
/// calls are a green gate's, in a green gate's order, the steps beside all
/// run, every step is recorded, that step alone recorded as failed, and the
/// gate's end names it (ADR 0135's amendment of 2026-11-10). Each case fails
/// one call: the step it belongs to, the steps then recorded red and the
/// host's calls. The
/// cases take each way `ci/pre-merge.sh` runs a step once:
/// each step beside, a host step run with its `just` command (`lint`;
/// every plain host step takes that way, by its name alone), the stress run
/// with its evidence, and the Pre-merge suite, red in its tests or in its
/// exercise audit. The MSRV build, red before the suites and the stress
/// run, leaves them running (issue 2040).
#[rstest]
#[case::perf("perf", "perf", &["perf"], &ALL_HOST_CALLS)]
#[case::linux("linux", "linux", &["linux"], &ALL_HOST_CALLS)]
#[case::visual("visual", "visual", &["visual"], &ALL_HOST_CALLS)]
#[case::lint("lint", "lint", &["lint"], &ALL_HOST_CALLS)]
#[case::msrv("msrv", "msrv", &["msrv"], &ALL_HOST_CALLS)]
#[case::pre_merge(
    "test pre-merge --rust-only",
    "pre-merge",
    &["pre-merge"],
    &HOST_CALLS_WITHOUT_THE_AUDIT
)]
#[case::pre_merge_in_its_exercise_audit(
    "features-audit",
    "pre-merge",
    &["pre-merge"],
    &ALL_HOST_CALLS
)]
#[case::stress("stress", "stress", &["stress"], &ALL_HOST_CALLS)]
fn one_red_step_leaves_every_other_step_of_the_full_gate_running_and_recorded(
    #[case] call: &str,
    #[case] step: &str,
    #[case] recorded_red: &[&str],
    #[case] host_calls: &[&str],
) {
    one_red_step(call, step, recorded_red, host_calls);
}

/// The same for TLC, Miri (#2090's F7), loom (#2200) and the Simulation
/// (issue 359), which run beside the host's steps, and the Windows build
/// (#2767), which runs after them (#3780). Cases of their own, so the cases
/// above keep their names.
#[rstest]
#[case::tlc("_tlc all", "tlc")]
#[case::miri("miri", "miri")]
#[case::loom("loom", "loom")]
#[case::simulation("simulation", "simulation")]
#[case::windows("windows", "windows")]
fn a_red_step_beside_the_hosts_leaves_every_other_step_of_the_full_gate_running_and_recorded(
    #[case] call: &str,
    #[case] step: &str,
) {
    one_red_step(call, step, &[step], &ALL_HOST_CALLS);
}

/// A full gate in which `call` fails: `step` is the step it belongs to,
/// `recorded_red` the steps then recorded red and `host_calls` the host's
/// calls.
fn one_red_step(call: &str, step: &str, recorded_red: &[&str], host_calls: &[&str]) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), no_earlier_run(&workspace, "planned")).unwrap();
    std::fs::write(stand_in.join("failing"), call).unwrap();

    // T3 full keep-going mode (`GOODFETCH_GATE_FAIL_FAST=0`) keeps every step
    // running and recorded across all stages.
    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["all"],
        &[("GOODFETCH_GATE_FAIL_FAST", "0")],
    );

    assert_eq!(run.code, Some(3), "{}", run.stderr);
    let (mut beside, host): (Vec<String>, Vec<String>) = run
        .calls
        .into_iter()
        .partition(|ran| BESIDE_CALLS.contains(&ran.as_str()));
    beside.sort();
    assert_eq!(beside, ALL_BESIDE_CALLS);
    assert_eq!(
        normalize_non_rust_order(host),
        calls_between(HOST_SETUP, host_calls, &["_skips-report"])
    );
    // Each record is `_gate-record merge planned <step> <pass|fail>`, then a red
    // step's evidence.
    let records: Vec<(&str, &str)> = run.gate[1..]
        .iter()
        .map(|record| {
            let mut words = record.split(' ').skip(3);
            (words.next().unwrap(), words.next().unwrap())
        })
        .collect();
    let recorded: Vec<&str> =
        normalize_recorded_steps(records.iter().map(|(recorded, _)| *recorded).collect());
    assert_eq!(recorded, RECORDED_STEPS);
    assert!(
        records
            .iter()
            .all(|(_, status)| matches!(*status, "pass" | "fail")),
        "{records:?}"
    );
    let red: Vec<&str> = records
        .iter()
        .filter(|(_, status)| *status == "fail")
        .map(|(recorded, _)| *recorded)
        .collect();
    assert_eq!(red, recorded_red);
    assert!(
        run.stderr.ends_with(&format!(
            "error: the gate is red: 1 step failed, and every other step ran\n{}",
            red_line(step, 3)
        )),
        "{}",
        run.stderr
    );
}

/// A red suite's result files outlive the steps that now run after it: the
/// stress run clears nextest's JUnit files before each of its counts, and
/// each suite writes the other runners' anew. The gate copies them, as they
/// are when the red step ends, to `target/red-steps/<step>/`, where `just
/// merge` finds them for the failing gate's kept results (TESTING.md,
/// Commands); a green step leaves none.
#[rstest]
#[case::the_pre_merge_suites_vitest_file(
    "test pre-merge --shuffled-all --vitest-only",
    "pre-merge",
    "junit/vitest.xml"
)]
#[case::the_pre_merge_suites_nextest_file(
    "test pre-merge --rust-only",
    "pre-merge",
    "nextest/ci/junit.xml"
)]
#[case::the_stress_runs_own_files("stress", "stress", "junit/repeat-20/nextest-ci.xml")]
fn a_red_steps_result_files_are_kept_from_the_steps_after_it(
    #[case] call: &str,
    #[case] step: &str,
    #[case] file: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("failing"), call).unwrap();
    // The red step leaves the file, and a step after it writes over it.
    std::fs::write(
        stand_in.join("leaving"),
        format!("{call}=target/{file}\n_kennel all=target/{file}\n"),
    )
    .unwrap();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(3), "{}", run.stderr);
    let kept = workspace.path().join("target/red-steps");
    assert_eq!(
        std::fs::read_to_string(kept.join(step).join(file)).ok(),
        Some(format!("{call}\n")),
        "{}",
        run.stderr
    );
    let steps: Vec<String> = std::fs::read_dir(&kept)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(steps, [step]);
}

/// A gate with several red steps names each at its end, the host's in their
/// order and then the steps beside, and fails with the first one's status,
/// so one gate shows a change all its reds.
#[test]
fn the_gates_end_names_every_red_step_and_fails_with_the_first_ones_status() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(
        stand_in.join("statuses"),
        "visual=7\nfloor-guard=4\nlint=3\nmsrv=5\n",
    )
    .unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["all"],
        &[("GOODFETCH_GATE_FAIL_FAST", "0")],
    );

    assert_eq!(run.code, Some(4), "{}", run.stderr);
    assert!(
        run.stderr.ends_with(&format!(
            "error: the gate is red: 4 steps failed, and every other step ran\n{}{}{}{}",
            red_line("floor-guard", 4),
            red_line("lint", 3),
            red_line("msrv", 5),
            red_line("visual", 7)
        )),
        "{}",
        run.stderr
    );
}

/// A result that cannot be recorded still ends the gate where it is, red
/// step or not: the planned head is no longer the clean tree checked out, so
/// nothing after it would be this head's result (ADR 0135).
#[test]
fn a_result_that_cannot_be_recorded_ends_the_gate_there() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), no_earlier_run(&workspace, "planned")).unwrap();
    std::fs::write(
        stand_in.join("statuses"),
        "lint=3\n_gate-record merge planned lint fail=4\n",
    )
    .unwrap();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(4), "{}", run.stderr);
    assert!(
        !run.calls.iter().any(|call| call == "feature-combinations"),
        "{:?}",
        run.calls
    );
}

/// A plan with no earlier run for the full gate, with `from` replaced by `to`,
/// put where the stand-in gives it to the gate.
fn plan_with(workspace: &Workspace, stand_in: &Path, from: &str, to: &str) {
    let complete = no_earlier_run(workspace, "none");
    assert!(complete.contains(from), "{from} is not in:\n{complete}");
    std::fs::write(stand_in.join("plan"), complete.replacen(from, to, 1)).unwrap();
}

/// The calls a run made on the host, leaving out the steps it started beside
/// them, which a gate that stops may or may not have reached.
fn on_the_host(run: Run) -> Vec<String> {
    run.calls
        .into_iter()
        .filter(|call| !BESIDE_CALLS.contains(&call.as_str()))
        .collect()
}

/// `ci/pre-merge.sh` reads the plan through `ci/output-value.sh` so that a key
/// missing or doubled stops the gate at the step that needs it, rather than
/// skipping or rerunning that step. `ran` counts the host's calls before it.
#[rstest]
#[case::no_action("lint.action=run\n", "", 7, "`lint.action=`")]
#[case::its_action_twice(
    "lint.action=run\n",
    "lint.action=run\nlint.action=reuse\n",
    7,
    "`lint.action=`"
)]
#[case::no_members_for_a_part(
    "pre-merge.action=run\npre-merge.members=-\n",
    "pre-merge.action=part\n",
    17,
    "`pre-merge.members=`"
)]
#[case::no_reason_for_a_reuse(
    "lint.action=run\nlint.members=-\nlint.why=no earlier run\n",
    "lint.action=reuse\nlint.members=-\n",
    7,
    "`lint.why=`"
)]
#[case::no_members_for_a_part_of_the_stress_run(
    "stress.action=run\nstress.members=-\n",
    "stress.action=part\n",
    26,
    "`stress.members=`"
)]
#[case::no_action_for_a_step_beside("perf.action=run\n", "", 17, "`perf.action=`")]
fn a_plan_without_a_key_or_with_it_twice_ends_the_gate_at_the_step_that_needs_it(
    #[case] from: &str,
    #[case] to: &str,
    #[case] ran: usize,
    #[case] key: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    plan_with(&workspace, &stand_in, from, to);

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert!(run.stderr.contains(key), "{}", run.stderr);
    let mut actual = normalize_non_rust_order(on_the_host(run));
    let mut expected = calls_between(HOST_SETUP, &ALL_HOST_CALLS[..ran], &["_skips-report"]);
    // `docs-site-build` -> `docs-site-links` run concurrently alongside
    // `cross-compile`..`features-tests` in `Stage::QuickAndLint` (`R-7`, #4529),
    // so a gate halting mid-Stage-2 (e.g. missing `lint.action=`) may already
    // have started `docs-site-build` (and `docs-site-links`).
    if ran < 17 {
        for concurrent in ["docs-site-build", "docs-site-links"] {
            if !expected.iter().any(|c| c == concurrent) {
                actual.retain(|c| c != concurrent);
            }
        }
    }
    // `docs-site-axe` branches concurrently off `docs-site-build` (#4387) and is
    // not a prerequisite of `pre-merge` or `stress`, so a gate that halts after
    // `docs-site-build` may stop before `docs-site-axe` starts. When it does run,
    // `normalize_non_rust_order` only normalizes it if it ran after `docs-site-build`.
    if expected.iter().any(|call| call == "docs-site-axe")
        && !actual.iter().any(|call| call == "docs-site-axe")
    {
        expected.retain(|call| call != "docs-site-axe");
    }
    assert_eq!(actual, expected);
}

/// The plan's own lines come first: without them no step starts at all.
#[rstest]
#[case::no_previous("previous=none\n", "`previous=`")]
#[case::no_head("head=none\n", "`head=`")]
#[case::no_perf_base("perf.base=-\n", "`perf.base=`")]
fn a_plan_without_its_earlier_run_or_head_starts_no_step(#[case] line: &str, #[case] key: &str) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    plan_with(&workspace, &stand_in, line, "");

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert!(run.stderr.contains(key), "{}", run.stderr);
    assert_eq!(
        run.calls,
        calls_between(HOST_SETUP, &[], &["_skips-report"])
    );
}

/// An action the script does not know, or a part of a step that runs no
/// member's tests, ends the gate there: taking it for a run, or for nothing,
/// would rerun or skip the step on a plan the script cannot read.
#[rstest]
#[case::an_action_it_does_not_know("lint.action=later\n")]
#[case::a_part_of_a_step_with_no_members_tests("lint.action=part\n")]
fn a_plan_action_the_step_cannot_take_ends_the_gate_at_that_step(#[case] line: &str) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    plan_with(&workspace, &stand_in, "lint.action=run\n", line);

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(1), "{}", run.stderr);
    let mut actual = normalize_non_rust_order(on_the_host(run));
    for concurrent in ["docs-site-build", "docs-site-links"] {
        actual.retain(|c| c != concurrent);
    }
    assert_eq!(
        actual,
        calls_between(HOST_SETUP, &ALL_HOST_CALLS[..7], &["_skips-report"])
    );
}

/// `xtask gate steps`' list goes through the same reader, in every form: a
/// key missing or doubled fails the gate and never runs the step it names.
#[rstest]
#[case::all_without_its_steps("all", "dco.kind=step\ndco.just=dco\n", "`steps=`")]
#[case::all_with_its_steps_twice(
    "all",
    "steps=dco\nsteps=notices\ndco.kind=step\ndco.just=dco\n",
    "`steps=`"
)]
#[case::all_without_a_kind(
    "all",
    "steps=dco\ndco.stage=pre-filter\ndco.just=dco\n",
    "`dco.kind=`"
)]
#[case::all_without_a_command(
    "all",
    "steps=dco\ndco.stage=pre-filter\ndco.kind=step\n",
    "`dco.just=`"
)]
#[case::quick_without_a_command(
    "quick",
    "steps=dco\ndco.stage=pre-filter\ndco.kind=step\n",
    "`dco.just=`"
)]
#[case::docs_without_a_command(
    "docs",
    "steps=dco\ndco.stage=pre-filter\ndco.kind=step\n",
    "`dco.just=`"
)]
fn a_step_list_without_a_key_or_with_it_twice_fails_the_gate(
    #[case] form: &str,
    #[case] listing: &str,
    #[case] key: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("listing"), listing).unwrap();

    let run = pre_merge(&workspace, &stand_in, &[form]);

    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert!(run.stderr.contains(key), "{}", run.stderr);
    assert!(
        !run.calls
            .iter()
            .any(|call| call.is_empty() || call == "dco"),
        "{:?}",
        run.calls
    );
}

#[test]
fn a_step_of_a_kind_the_script_does_not_know_fails_the_gate_without_running() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(
        stand_in.join("listing"),
        "steps=dco\ndco.stage=pre-filter\ndco.kind=later\ndco.just=dco\n",
    )
    .unwrap();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert_eq!(
        run.calls,
        calls_between(HOST_SETUP, &[], &["_skips-report"])
    );
}

/// The Windows step starts only once every other step of the full gate has
/// ended and been recorded, the steps beside the host's with them, so its
/// tests under Wine start their Proving grounds on a host nothing else loads
/// (#3780). `perf` ends only once the host's last step has.
#[test]
fn the_windows_step_starts_once_every_other_step_has_ended_and_been_recorded() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), no_earlier_run(&workspace, "planned")).unwrap();
    std::fs::write(stand_in.join("slow"), "perf").unwrap();
    std::fs::write(stand_in.join("awaiting"), "Gate step kennel: ended at").unwrap();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let calls = std::fs::read_to_string(stand_in.join("calls")).unwrap();
    let after_windows: Vec<&str> = calls
        .lines()
        .skip_while(|call| *call != "windows")
        .collect();
    assert_eq!(
        after_windows,
        [
            "windows",
            "_gate-record merge planned windows pass",
            "_gate-close planned",
            "_gate-ingest-results all pass",
            "_skips-report"
        ],
        "{calls}"
    );
}

/// The gate's forms dynamically size `NEXTEST_TEST_THREADS` and
/// `CARGO_BUILD_JOBS` from the allocated core and RAM budget instead of
/// blindly unsetting them (spec #4186, #4201); a run over what changed keeps
/// the caller's caps.
#[rstest]
#[case::all("all", "|1|1", true)]
#[case::quick("quick", "|1|1", true)]
#[case::docs("docs", "|1|1", true)]
#[case::what_changed("", "|2|2", false)]
fn the_gate_forms_run_without_the_callers_thread_and_job_caps(
    #[case] form: &str,
    #[case] seen: &str,
    #[case] sized: bool,
) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let args: &[&str] = if form.is_empty() { &[] } else { &[form] };

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        args,
        &[
            ("NEXTEST_TEST_THREADS", "2"),
            ("CARGO_BUILD_JOBS", "2"),
            ("GOODFETCH_GATE_CORES", "1"),
            ("GOODFETCH_GATE_MEMORY_HIGH_GB", "4"),
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let caps = std::fs::read_to_string(stand_in.join("caps")).unwrap();
    for call in caps.lines() {
        assert!(call.ends_with(seen), "{call}");
    }
    assert_ne!(caps.lines().count(), 0, "no step ran");
    assert!(
        !run.stdout.contains("The gate removed NEXTEST_TEST_THREADS"),
        "blind unset must be gone:\n{}",
        run.stdout
    );
    assert_eq!(
        run.stdout.contains("NEXTEST_TEST_THREADS=1") && run.stdout.contains("CARGO_BUILD_JOBS=1"),
        sized,
        "{}",
        run.stdout
    );
}

/// When one step of a gate run started and ended, and its exit status, as
/// its log says.
#[derive(Debug)]
struct StepTimes {
    started: jiff::Timestamp,
    ended: jiff::Timestamp,
    seconds: i64,
    status: i32,
}

/// Each step's times in a gate run's output, by step: the `Gate step
/// <step>: started at <time>` and `… ended at <time> after <n> s, exit
/// status <code>` lines, a step beside the host's behind its `[<step>] `
/// mark, and the steps that started and never ended. A step logged twice,
/// or ended before it started, fails.
fn step_times(stdout: &str) -> (std::collections::BTreeMap<String, StepTimes>, Vec<String>) {
    let line = regex::Regex::new(
        r"^(?:\[[a-z]+\] )?Gate step ([a-z-]+): (?:started at (\S+)|ended at (\S+) after (\d+) s, exit status (\d+))$",
    )
    .unwrap();
    let mut started = std::collections::BTreeMap::new();
    let mut times = std::collections::BTreeMap::new();
    for captures in stdout.lines().filter_map(|text| line.captures(text)) {
        let step = captures[1].to_owned();
        if let Some(time) = captures.get(2) {
            let time: jiff::Timestamp = time.as_str().parse().unwrap();
            assert!(
                started.insert(step.clone(), time).is_none(),
                "{step} started twice"
            );
        } else {
            let start = started
                .remove(&step)
                .unwrap_or_else(|| panic!("{step} ended before it started"));
            let ended: jiff::Timestamp = captures[3].parse().unwrap();
            assert!(start <= ended, "{step} ended at {ended}, before {start}");
            let step_times = StepTimes {
                started: start,
                ended,
                seconds: captures[4].parse().unwrap(),
                status: captures[5].parse().unwrap(),
            };
            assert!(
                times.insert(step.clone(), step_times).is_none(),
                "{step} ended twice"
            );
        }
    }
    (times, started.into_keys().collect())
}

/// Each step of a gate run logs when it started and ended, so a gate log
/// says where its time went (the test-gate audit's option 6).
#[rstest]
#[case::all("all")]
#[case::quick("quick")]
#[case::docs("docs")]
fn each_step_logs_when_it_started_and_ended(#[case] form: &str) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let before = jiff::Timestamp::now();

    let run = pre_merge(&workspace, &stand_in, &[form]);

    let after = jiff::Timestamp::now();
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let (times, unended) = step_times(&run.stdout);
    assert!(unended.is_empty(), "never ended: {unended:?}");
    let mut expected: Vec<&str> = if cfg!(target_os = "linux") {
        vec!["os-services"]
    } else {
        vec![]
    };
    let steps = listed(&workspace, form);
    expected.extend(steps.iter().map(|step| step.name.as_str()));
    expected.sort_unstable();
    assert_eq!(
        times
            .keys()
            .map(String::as_str)
            .filter(|k| !k.starts_with("pre-merge-") && !k.starts_with("t2-suite-"))
            .collect::<Vec<_>>(),
        expected
    );
    // The log's times are whole seconds.
    let floor = before
        .checked_sub(jiff::SignedDuration::from_secs(1))
        .unwrap();
    for (step, step_times) in &times {
        assert!(
            floor <= step_times.started && step_times.ended <= after,
            "{step}: {step_times:?} outside {before}..{after}"
        );
        assert_eq!(step_times.status, 0, "{step}");
        assert!(
            step_times.seconds <= after.duration_since(before).as_secs() + 1,
            "{step}"
        );
    }
}

/// A failed step logs its end with its exit status, whether it ran on the
/// host or beside it.
#[rstest]
#[case::host_step("lint", "lint")]
#[case::beside("visual", "visual")]
#[case::suite("test pre-merge --rust-only", "pre-merge")]
fn a_failed_step_logs_its_end_with_its_exit_status(#[case] call: &str, #[case] step: &str) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("failing"), call).unwrap();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(3), "{}", run.stderr);
    let (times, _) = step_times(&run.stdout);
    assert_eq!(
        times.get(step).map(|times| times.status),
        Some(3),
        "{}",
        run.stdout
    );
}

#[test]
fn an_unknown_argument_is_refused_before_any_step() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);

    let run = pre_merge(&workspace, &stand_in, &["most"]);

    assert_eq!(run.code, Some(2), "{}", run.stderr);
    assert!(run.calls.is_empty(), "{:?}", run.calls);
}

/// On a Linux host every step after the setup meets the services it
/// started, and runs where a missing one fails instead of skipping its
/// tests (`ci/os-services.sh skipped`), with the DNS namespace's way
/// declared, so a silent fallback fails too.
#[cfg(target_os = "linux")]
#[rstest]
#[case::all("all")]
#[case::quick("quick")]
fn on_linux_every_step_runs_with_the_os_services_set_up(#[case] form: &str) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);

    let run = pre_merge(&workspace, &stand_in, &[form]);

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.calls.first().map(String::as_str), Some("_os-services"));
    let steps: Vec<(&str, &str)> = run
        .variables
        .iter()
        .filter_map(|line| line.split_once('|'))
        .filter(|(call, _)| !["_os-services", "_skips-report"].contains(call))
        .collect();
    assert!(steps.len() > 1, "{:?}", run.variables);
    for (call, variables) in steps {
        assert_eq!(variables, format!("{BUS}|required|sudo"), "{call}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn on_linux_a_declared_dns_namespace_way_is_kept() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["quick"],
        &[("GOODFETCH_TEST_DNS_NAMESPACE", "user_namespace")],
    );

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(
        run.variables
            .contains(&format!("lint|{BUS}|required|user_namespace")),
        "{:?}",
        run.variables
    );
}

#[cfg(target_os = "linux")]
#[test]
fn on_linux_a_failed_os_service_setup_stops_the_suite_before_any_step() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("failing"), "_os-services").unwrap();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(3), "{}", run.stderr);
    assert_eq!(run.calls, ["_os-services", "_skips-report"]);
}

/// A plan of the incremental gate (ADR 0135), as `xtask gate plan` prints
/// it: perf and TLC reused from an earlier run on `earlier`, the Pre-merge
/// suite rerun for two members and the stress run for one; every other step
/// runs.
fn incremental_plan(workspace: &Workspace) -> String {
    plan(
        workspace,
        "earlier",
        "planned",
        "a b c :unowned",
        "website/pages.spec.ts",
        &[
            ("perf", "reuse", "-", "green on earlier"),
            ("tlc", "reuse", "-", "green on earlier"),
            (
                "pre-merge",
                "part",
                "a b :unowned",
                "the change since earlier reaches it",
            ),
            (
                "stress",
                "part",
                "a :unowned",
                "the change since earlier reaches it",
            ),
        ],
    )
}

#[test]
fn the_incremental_gate_reruns_only_what_its_plan_reruns_and_records_each_result() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), incremental_plan(&workspace)).unwrap();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    for reused in ["perf", "_suite pre-merge all", "_tlc all"] {
        assert!(
            !run.calls.iter().any(|call| call == reused),
            "{reused} ran: {:?}",
            run.calls
        );
    }
    for rerun in [
        "test pre-merge a b",
        "test pre-merge --shuffled-all --vitest-only",
        "test pre-merge --shuffled-all --playwright-only",
        "test pre-merge --shuffled-all --pytest-only",
        "features-audit",
        "stress  earlier records/planned.earned  a :unowned",
        "lint",
        "linux",
        "visual",
        "msrv",
    ] {
        assert!(
            run.calls.iter().any(|call| call == rerun),
            "{rerun} did not run: {:?}",
            run.calls
        );
    }
    assert!(
        run.stdout.contains("perf: reused (green on earlier)"),
        "{}",
        run.stdout
    );
    assert_eq!(
        run.gate.first().map(String::as_str),
        Some("_gate-plan all merge")
    );
    let mut recorded = run.gate[1..].to_vec();
    recorded.sort();
    // Every step the plan runs, in full or in part, records its result.
    let mut expected: Vec<String> = listed(&workspace, "all")
        .into_iter()
        .filter(|step| step.kind != "command")
        .filter(|step| !["perf", "tlc"].contains(&step.name.as_str()))
        .map(|step| format!("_gate-record merge planned {} pass", step.name))
        .collect();
    expected.sort();
    assert_eq!(recorded, expected);
}

/// The calls of `just stress` a run made.
fn stress_calls(run: &Run) -> Vec<&str> {
    run.calls
        .iter()
        .map(String::as_str)
        .filter(|call| call.split(' ').next() == Some("stress"))
        .collect()
}

/// With cumulative `stress.base` walkback retired (spec #4186, #4205), a full
/// gate runs `just stress` against the current PR's own merge-base instead of
/// walking back to an older full gate across unrelated quick merges.
#[test]
fn a_full_gates_stress_run_uses_the_pull_requests_own_merge_base() {
    let (workspace, _folder, records, _full_gate) = crate::gate::quick_merges_since_a_full_gate();
    let plan = crate::gate::plan_text(&workspace, &records);
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), plan).unwrap();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(stress_calls(&run), ["stress"]);
}

/// A part of the stress run likewise uses an empty base (current PR merge-base)
/// rather than a cumulative `stress.base` walkback (#4205).
#[test]
fn a_part_of_the_stress_run_uses_the_pull_requests_own_merge_base_too() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let plan = incremental_plan(&workspace);
    std::fs::write(stand_in.join("plan"), plan).unwrap();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        stress_calls(&run),
        ["stress  earlier records/planned.earned  a :unowned"]
    );
}

/// When the gate plan emits `perf.base=<sha>`, `ci/pre-merge.sh` passes that
/// walkback base commit to `just perf <sha>`.
#[test]
fn perf_step_receives_perf_base_from_the_gate_plan() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let plan = no_earlier_run(&workspace, "planned").replacen(
        "perf.base=-",
        "perf.base=last-green-perf",
        1,
    );
    std::fs::write(stand_in.join("plan"), plan).unwrap();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(
        run.calls.iter().any(|call| call == "perf last-green-perf"),
        "expected `perf last-green-perf` in {:?}",
        run.calls
    );
}

/// A failed stress run hands `xtask gate record` the files its crates'
/// results are read from, and runs with none of them left from an earlier
/// run (the test-gate audit's option 4).
#[rstest]
#[case::stress(
    "stress",
    "stress fail --selection target/stress-selection.tsv --red-commands target/stress-red-commands.tsv --started ",
    "target/stress-red-commands.tsv"
)]
fn a_failed_step_run_per_member_is_recorded_with_its_own_evidence(
    #[case] call: &str,
    #[case] recorded: &str,
    #[case] earlier: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), no_earlier_run(&workspace, "planned")).unwrap();
    std::fs::write(stand_in.join("failing"), call).unwrap();
    workspace.write(earlier, b"an earlier run's");

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(3), "{}", run.stderr);
    let recorded = format!("_gate-record merge planned {recorded}");
    assert!(
        run.gate.iter().any(|call| call.starts_with(&recorded)),
        "{:?}",
        run.gate
    );
    assert!(!workspace.path().join(earlier).exists());
}

/// A red stress run says when it began, so its clean passes age from no later
/// than the first of them (ADR 0135), and the time is today's.
#[test]
fn a_failed_stress_run_is_recorded_with_when_it_began() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), no_earlier_run(&workspace, "planned")).unwrap();
    std::fs::write(stand_in.join("failing"), "stress").unwrap();
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    let started: u64 = run
        .gate
        .iter()
        .find_map(|call| call.split_once(" --started ").map(|(_, rest)| rest))
        .and_then(|rest| rest.split(' ').next())
        .and_then(|time| time.parse().ok())
        .unwrap_or_else(|| panic!("{:?}", run.gate));
    assert!(started >= before, "{started} {before}");
}

/// A Pre-merge suite that failed with 100, nextest's status for failed
/// tests, which the suite's recipe gives once its doctests passed after a
/// red nextest run, still runs the exercise audit; with the audit green, it
/// is recorded with its nextest file, so its crates that passed in full
/// record green (the test-gate audit's option 4b). A red audit, or another
/// failure, records every member red, and the step stays red throughout.
/// The stress run follows whichever it was.
#[rstest]
#[case::the_audit_passes("", Some(100), true, true)]
#[case::the_audit_fails("features-audit=1\n", Some(1), true, false)]
#[case::another_failure("test pre-merge --rust-only=3\n", Some(3), false, false)]
fn a_pre_merge_suite_red_in_nextest_alone_still_runs_the_exercise_audit(
    #[case] audit: &str,
    #[case] code: Option<i32>,
    #[case] audited: bool,
    #[case] expects_evidence: bool,
) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), no_earlier_run(&workspace, "planned")).unwrap();
    let suite = if audit.starts_with("test pre-merge") {
        String::new()
    } else {
        let junit_payload = stand_in.join("ci-junit.xml");
        std::fs::write(
            &junit_payload,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites>
  <testsuite name="goodfetch-engine::it" tests="2" failures="1">
    <testcase classname="goodfetch-engine::it" name="ok"/>
    <testcase classname="goodfetch-engine::it" name="boom"><failure message="red"/></testcase>
  </testsuite>
</testsuites>
"#,
        )
        .unwrap();
        let just_path = stand_in.join("just");
        let original = std::fs::read_to_string(&just_path).unwrap();
        let hook = format!(
            "if [ \"$*\" = \"test pre-merge --rust-only\" ]; then\n  mkdir -p target/nextest/ci\n  cp \"{}\" target/nextest/ci/junit.xml\n  exit 100\nfi\n",
            junit_payload.display()
        );
        let patched = original.replacen(
            "if [ \"$1\" = _gate-steps ]; then",
            &format!("{hook}if [ \"$1\" = _gate-steps ]; then"),
            1,
        );
        std::fs::write(&just_path, patched).unwrap();
        String::new()
    };
    std::fs::write(stand_in.join("statuses"), format!("{suite}{audit}")).unwrap();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, code, "{}", run.stderr);
    assert_eq!(
        run.calls.iter().any(|call| call == "features-audit"),
        audited,
        "{:?}",
        run.calls
    );
    if expects_evidence {
        let record = run
            .gate
            .iter()
            .find(|line| line.starts_with("_gate-record merge planned pre-merge fail "))
            .unwrap_or_else(|| {
                panic!(
                    "expected pre-merge fail record with evidence: {:?}",
                    run.gate
                )
            });
        let ev_dirs: Vec<&str> = record
            .split_whitespace()
            .skip_while(|&w| w != "--evidence-dir")
            .collect();
        assert!(
            record.contains("--evidence-dir target/gate-evidence/001-pre-merge-chunk-1")
                && record.contains("-pre-merge-vitest")
                && record.contains("-pre-merge-playwright")
                && record.contains("-pre-merge-pytest")
                && ev_dirs.iter().filter(|&&w| w == "--evidence-dir").count() == 4,
            "expected split pre-merge evidence dirs in record: {record}"
        );
    } else {
        assert!(
            run.gate
                .contains(&"_gate-record merge planned pre-merge fail".to_owned()),
            "{:?}",
            run.gate
        );
    }
    assert!(
        run.calls.iter().any(|call| call == "stress"),
        "{:?}",
        run.calls
    );
}

/// After a red nextest run, the Pre-merge suite's recipe still runs the
/// crates' doctests, then fails with 100 when they passed, and with their
/// status when they failed; Vitest, Playwright and pytest do not run after
/// it, as before (the test-gate audit's option 4b).
#[rstest]
#[case::the_doctests_pass(None, Some(100))]
#[case::the_doctests_fail(Some("101"), Some(101))]
fn after_a_red_nextest_run_the_pre_merge_suite_still_runs_the_doctests(
    #[case] doctests: Option<&str>,
    #[case] code: Option<i32>,
) {
    let fixture = crate::common::head_order_fixture::fixture();
    fixture.fail("insta", "1");
    if let Some(status) = doctests {
        fixture.fail("test", status);
    }
    fixture.workspace.commit_all();

    let run = fixture.test(&["pre-merge"]);

    assert_eq!(run.code, code, "{}", run.output);
    assert!(
        run.calls
            .iter()
            .any(|call| call.starts_with("cargo test ") && call.contains(" --doc ")),
        "{:?}",
        run.calls
    );
    assert!(
        !run.calls
            .iter()
            .any(|call| call.starts_with("pnpm exec") || call.starts_with("uv run pytest")),
        "{:?}",
        run.calls
    );
}

/// Under `GOODFETCH_TEST_KEEP_GOING`, which `just coverage` sets so one red
/// test still leaves a figure (ADR 0072), a red nextest run no longer stops
/// the suite: Vitest, Playwright and pytest still run, the failed runners are
/// named last, and the suite fails with the first failure's status.
#[rstest]
#[case::the_doctests_pass(None, Some(100), &["nextest"])]
#[case::the_doctests_fail(Some("101"), Some(101), &["doctests", "nextest"])]
fn under_keep_going_a_red_nextest_run_still_runs_every_other_runner(
    #[case] doctests: Option<&str>,
    #[case] code: Option<i32>,
    #[case] failed: &[&str],
) {
    let fixture = crate::common::head_order_fixture::fixture();
    fixture.fail("insta", "100");
    if let Some(status) = doctests {
        fixture.fail("test", status);
    }
    fixture.workspace.commit_all();

    let run = fixture.test_with_env(&["pre-merge"], &[("GOODFETCH_TEST_KEEP_GOING", "1")]);

    assert_eq!(run.code, code, "{}", run.output);
    for runner in [
        "pnpm exec vitest run",
        "pnpm exec playwright test",
        "uv run pytest",
    ] {
        assert!(
            run.calls.iter().any(|call| call.starts_with(runner)),
            "{runner}: {:?}",
            run.calls
        );
    }
    let named = run
        .output
        .lines()
        .find_map(|line| line.strip_prefix("Failed runners: "))
        .unwrap_or_default()
        .split(", ")
        .collect::<Vec<_>>();
    // pytest may fail too: the fixture's `ordered` member fails in about
    // half the orders a seed gives.
    for runner in failed {
        assert!(named.contains(runner), "{runner}: {}", run.output);
    }
}

/// A step beside the host's still running when a host step fails runs to its
/// own end and records its result, so the next run reuses it where the change
/// since does not reach it: on 2026-11-09 a red Pre-merge suite stopped perf
/// 42 minutes in, and the next gate ran it again for 52 (ADR 0135's amendment
/// of 2026-11-10).
#[test]
fn a_step_beside_still_running_when_a_host_step_fails_runs_to_its_end_and_is_recorded() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), no_earlier_run(&workspace, "planned")).unwrap();
    std::fs::write(stand_in.join("failing"), "test pre-merge --rust-only").unwrap();
    // `perf` ends, green, only once `pre-merge` has failed inside `t2-integration`.
    std::fs::write(stand_in.join("slow"), "perf").unwrap();
    std::fs::write(stand_in.join("awaiting"), "Gate step pre-merge: ended at").unwrap();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(3), "{}", run.stderr);
    for recorded in [
        "_gate-record merge planned pre-merge fail",
        "_gate-record merge planned perf pass",
    ] {
        assert!(
            run.gate.contains(&recorded.to_owned()),
            "{recorded}: {:?}\n{}",
            run.gate,
            run.stdout
        );
    }
}

/// A gate that ends on an error of its own, here a plan it cannot read,
/// still stops each step beside the host's where it is, and such a step
/// records nothing, so the next run reruns it.
#[test]
fn a_step_beside_still_running_when_the_gate_cannot_go_on_records_nothing() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let unreadable =
        no_earlier_run(&workspace, "planned").replacen("pre-merge.action=run\n", "", 1);
    std::fs::write(stand_in.join("plan"), unreadable).unwrap();
    std::fs::write(stand_in.join("lingering"), "perf").unwrap();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    if let Ok(descendant) = std::fs::read_to_string(stand_in.join("descendant")) {
        let _ = std::process::Command::new("kill")
            .arg(descendant.trim())
            .status();
    }
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert!(
        !run.gate.iter().any(|call| call.contains(" perf ")),
        "{:?}",
        run.gate
    );
}

#[rstest]
#[case::what_changed("", false)]
#[case::docs("docs", true)]
fn only_the_whole_workspace_gates_plan_and_record(
    #[case] form: &str,
    #[case] plans_and_records: bool,
) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), incremental_plan(&workspace)).unwrap();
    let args: &[&str] = if form.is_empty() { &[] } else { &[form] };

    let run = pre_merge(&workspace, &stand_in, args);

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(!run.gate.is_empty(), plans_and_records, "{:?}", run.gate);
}

/// A run stopped during the exercise audit leaves the Pre-merge suite's
/// step unrecorded, so the next run reruns it (the review's F4).
#[test]
fn a_run_stopped_during_the_exercise_audit_records_no_result_for_the_suite() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("killing"), "features-audit").unwrap();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_ne!(run.code, Some(0));
    assert!(
        run.calls.iter().any(|call| call == "features-audit"),
        "{:?}",
        run.calls
    );
    assert!(
        !run.gate.iter().any(|call| call.contains(" pre-merge ")),
        "{:?}",
        run.gate
    );
}

/// One gate run at a time in a workspace: a second waits for none and
/// fails before any step while the first's process lives (the review's F6).
#[test]
fn a_gate_run_while_another_holds_the_records_fails_before_any_step() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let mut holder = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    workspace.write("target/gate-lock/pid", holder.id().to_string().as_bytes());

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    holder.kill().unwrap();
    holder.wait().unwrap();
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert!(run.stderr.contains("another gate run"), "{}", run.stderr);
    assert!(
        run.calls.iter().all(|call| call == "_skips-report"),
        "{:?}",
        run.calls
    );
}

/// One gate run at a time on a head, in whichever worktree: every worktree
/// records into the one folder, where a second run would replace the plan
/// and record of the head the first still records into.
#[test]
fn a_gate_run_while_another_holds_the_heads_record_fails_before_any_step() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let mut holder = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    // The fixture is no repository, so its head is `none`.
    workspace.write("records/none.lock/pid", holder.id().to_string().as_bytes());

    let run = pre_merge(&workspace, &stand_in, &["preflight"]);

    holder.kill().unwrap();
    holder.wait().unwrap();
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert!(
        run.stderr.contains("holds the record of this head"),
        "{}",
        run.stderr
    );
    assert!(
        run.calls.iter().all(|call| call == "_skips-report"),
        "{:?}",
        run.calls
    );
}

/// A gate run that narrows what runs, swaps the executables under test or
/// lets a failing assertion pass fails before any step, so it records
/// nothing a normal run would reuse (ADR 0135; issue 1726): the test
/// selection, engine and order seed, pytest's added options and plugins,
/// every insta, Vitest and Playwright test-runner setting, and nextest
/// settings outside output and parallelism.
#[rstest]
#[case::selection("GOODFETCH_TEST_SELECTION")]
#[case::engine("GOODFETCH_TEST_ENGINE")]
#[case::order_seed("GOODFETCH_ORDER_SEED")]
#[case::pytest_options("PYTEST_ADDOPTS")]
#[case::pytest_plugins("PYTEST_PLUGINS")]
#[case::pytest_autoload("PYTEST_DISABLE_PLUGIN_AUTOLOAD")]
#[case::insta_force_pass("INSTA_FORCE_PASS")]
#[case::insta_glob_filter("INSTA_GLOB_FILTER")]
#[case::insta_update("INSTA_UPDATE")]
#[case::vitest("VITEST_MODE")]
#[case::playwright("PWTEST_SHARD")]
#[case::playwright_test("PW_TEST_REPORTER")]
#[case::nextest_retries("NEXTEST_RETRIES")]
#[case::nextest_flaky("NEXTEST_FLAKY_RESULT")]
#[case::nextest_profile("NEXTEST_PROFILE")]
#[case::nextest_no_tests("NEXTEST_NO_TESTS")]
fn a_whole_workspace_gate_run_that_narrows_what_runs_is_refused(#[case] variable: &str) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);

    let run = pre_merge_with_env(&workspace, &stand_in, &["all"], &[(variable, "1")]);

    assert_eq!(run.code, Some(2), "{}", run.stderr);
    assert!(run.stderr.contains(variable), "{}", run.stderr);
    assert!(
        run.calls.iter().all(|call| call == "_skips-report") && run.gate.is_empty(),
        "{:?} {:?}",
        run.calls,
        run.gate
    );
}

/// Nextest's output and parallelism settings and host-only settings such as
/// where Playwright's browsers live do not narrow what a gate run tests and
/// are not refused (ADR 0135; issue 1726).
#[rstest]
#[case::playwright_browsers("PLAYWRIGHT_BROWSERS_PATH", "/opt/browsers")]
#[case::nextest_threads("NEXTEST_TEST_THREADS", "4")]
#[case::nextest_double_spawn("NEXTEST_DOUBLE_SPAWN", "0")]
#[case::nextest_status_level("NEXTEST_STATUS_LEVEL", "pass")]
#[case::nextest_final_status_level("NEXTEST_FINAL_STATUS_LEVEL", "flaky")]
#[case::nextest_failure_output("NEXTEST_FAILURE_OUTPUT", "immediate")]
#[case::nextest_success_output("NEXTEST_SUCCESS_OUTPUT", "never")]
#[case::nextest_hide_progress("NEXTEST_HIDE_PROGRESS_BAR", "1")]
#[case::nextest_show_progress("NEXTEST_SHOW_PROGRESS", "bar")]
fn a_whole_workspace_gate_run_allows_output_parallelism_and_host_settings(
    #[case] variable: &str,
    #[case] value: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);

    let run = pre_merge_with_env(&workspace, &stand_in, &["all"], &[(variable, value)]);

    assert_eq!(run.code, Some(0), "{}", run.stderr);
}

/// Every gate run reruns the Vitest, Playwright and pytest tests of the
/// suites in the head's order, with every one of those runners' tests
/// (`--shuffled-all`), so a test that passed in an earlier run's order and
/// fails in the head's fails the gate (the owner's F8, option B).
#[test]
fn the_shuffling_runners_rerun_in_the_heads_order_and_their_failure_fails_the_gate() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(
        stand_in.join("plan"),
        plan(
            &workspace,
            "earlier",
            "planned",
            "crate test-support/typescript",
            "-",
            &[(
                "pre-merge",
                "part",
                "test-support/typescript",
                "Vitest, Playwright and pytest rerun every member in the head's test order",
            )],
        ),
    )
    .unwrap();
    let call = "test pre-merge --shuffled-all --vitest-only";
    std::fs::write(stand_in.join("failing"), call).unwrap();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    assert_eq!(run.code, Some(3), "{}", run.stderr);
    assert!(run.calls.iter().any(|ran| ran == call), "{:?}", run.calls);
    assert!(
        run.gate
            .contains(&"_gate-record merge planned pre-merge fail".to_owned()),
        "{:?}",
        run.gate
    );
}

/// Whether the process `id` still runs: a zombie, which has ended and waits
/// only for its parent to reap it, does not.
pub(crate) fn runs(id: &str) -> bool {
    let output = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", id])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&output.stdout);
    output.status.success() && !state.trim().is_empty() && !state.trim().starts_with('Z')
}

/// A gate that ends before its steps beside have, here on a result it cannot
/// record, stops each of them with every process that step started, so none
/// goes on building in the workspace a later gate run uses (fix-queue 102:
/// `xtask perf build` and its `cargo bench` outlived a stopped `just perf`
/// for 19 minutes).
#[test]
fn a_gate_that_cannot_go_on_stops_every_process_a_step_beside_started() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), no_earlier_run(&workspace, "planned")).unwrap();
    std::fs::write(stand_in.join("lingering"), "perf").unwrap();
    // `pre-merge` fails once `perf`'s child has started inside `t2-integration`,
    // and its red result is the one that cannot be recorded.
    std::fs::write(stand_in.join("failing"), "test pre-merge --rust-only").unwrap();
    std::fs::write(
        stand_in.join("statuses"),
        "_gate-record merge planned pre-merge fail=3\n",
    )
    .unwrap();

    let run = pre_merge(&workspace, &stand_in, &["all"]);

    let descendant = std::fs::read_to_string(stand_in.join("descendant")).unwrap();
    let descendant = descendant.trim();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while runs(descendant) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let survived = runs(descendant);
    if survived {
        std::process::Command::new("kill")
            .arg(descendant)
            .status()
            .unwrap();
    }
    assert_eq!(run.code, Some(3), "{}", run.stderr);
    assert!(
        !survived,
        "the child of the stopped `just perf` still runs: {}",
        run.stderr
    );
}

/// `just` passes a stop on to its recipe's shell, which the gate's stop has
/// already reached through its process group, so `ci/pre-merge.sh` gets
/// SIGTERM twice. The second must not cut its end short: the steps beside are
/// stopped and recorded, and the gate's records are released.
#[test]
fn a_second_sigterm_does_not_cut_the_suites_end_short() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), no_earlier_run(&workspace, "planned")).unwrap();
    std::fs::write(stand_in.join("hold"), "").unwrap();
    std::fs::write(
        stand_in.join("holding"),
        "test pre-merge --rust-only\n_gate-record merge planned perf pass\n",
    )
    .unwrap();
    workspace.write(
        "runner-temp/goodfetch-os-services/env",
        format!("DBUS_SESSION_BUS_ADDRESS={BUS}\n").as_bytes(),
    );
    let stdout = stand_in.join("stdout");
    let mut suite = workspace
        .command(Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/pre-merge.sh"))
        .arg("all")
        .env("PATH", format!("{}:/usr/bin:/bin", stand_in.display()))
        .env("RUNNER_TEMP", workspace.path().join("runner-temp"))
        .env("GOODFETCH_GATE_RECORDS", "records")
        .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
        .stdout(std::fs::File::create(&stdout).unwrap())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let held = |call: &str| {
        std::fs::read_to_string(stand_in.join("held"))
            .is_ok_and(|calls| calls.lines().any(|line| line == call))
    };
    let terminate = || {
        let sent = std::process::Command::new("kill")
            .args(["-TERM", &suite.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
    };
    until("the host step and `perf`'s end", || {
        held("test pre-merge --rust-only")
            && std::fs::read_to_string(&stdout)
                .is_ok_and(|output| output.contains("Gate step perf: ended"))
    });

    terminate();
    until("the suite's end recording `perf`", || {
        held("_gate-record merge planned perf pass")
    });
    terminate();
    std::fs::remove_file(stand_in.join("hold")).unwrap();
    suite.wait().unwrap();

    assert!(
        !workspace.path().join("target/gate-lock").exists(),
        "the gate's records stayed locked"
    );
}

#[test]
fn pre_merge_fails_closed_when_free_disk_is_below_floor() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["quick"],
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "1000000000"),
            ("GOODFETCH_GATE_CGROUP", "off"),
        ],
    );

    assert_eq!(
        run.code,
        Some(1),
        "stdout:\n{}\nstderr:\n{}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr.contains("under the 1000000000 GB"),
        "expected disk floor diagnostic in stderr:\n{}",
        run.stderr
    );
    assert!(run.calls.is_empty(), "no step may run: {:?}", run.calls);
}

#[test]
fn pre_merge_fails_closed_when_shared_quiet_share_lock_is_held() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let lock_path = workspace.path().join("goodfetch-bench-host.lock");
    let holder_path = workspace.path().join("goodfetch-bench-host.lock.holder");

    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    file.try_lock().unwrap();
    std::fs::write(&holder_path, "pid=99999 owner=bench-strict-exclusive\n").unwrap();

    let lock_arg = lock_path.to_str().unwrap();
    let blocked = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["quick"],
        &[
            ("GOODFETCH_QUIET_SHARE_LOCK", lock_arg),
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );
    assert_eq!(
        blocked.code,
        Some(1),
        "stdout:\n{}\nstderr:\n{}",
        blocked.stdout,
        blocked.stderr
    );
    assert!(
        blocked.stderr.contains("quiet-share") && blocked.stderr.contains("bench-strict-exclusive"),
        "expected quiet-share lock holder diagnostic in stderr:\n{}",
        blocked.stderr
    );
    assert!(
        blocked.calls.iter().all(|call| call == "_skips-report"),
        "no step may run while quiet-share lock is held: {:?}",
        blocked.calls
    );

    drop(file);
    let _ = std::fs::remove_file(&holder_path);

    let unblocked = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["quick"],
        &[
            ("GOODFETCH_QUIET_SHARE_LOCK", lock_arg),
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );
    assert_eq!(
        unblocked.code,
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        unblocked.stdout,
        unblocked.stderr
    );
}

#[cfg(target_os = "linux")]
#[test]
fn pre_merge_wraps_t1_and_t2_in_linux_cgroup_v2_scope_with_12_cores_and_memory_high() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let systemd_log = stand_in.join("systemd-run.log");
    let fake_systemd = stand_in.join("systemd-run");
    std::fs::write(
        &fake_systemd,
        format!(
            "#!/bin/sh\necho \"$*\" >>\"{log}\"\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = \"--\" ]; then shift; break; fi\n  shift\ndone\nexec \"$@\"\n",
            log = systemd_log.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&fake_systemd, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let cg_root = workspace.path().join("cg");
    std::fs::create_dir_all(&cg_root).unwrap();
    std::fs::write(cg_root.join("cpuset.cpus.effective"), "0-31\n").unwrap();
    std::fs::write(cg_root.join("memory.high"), format!("{}\n", 122u64 << 30)).unwrap();
    let proc_cg = workspace.path().join("proc-cgroup");
    std::fs::write(&proc_cg, "0::/\n").unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["quick"],
        &[
            ("GOODFETCH_GATE_CORES", "12"),
            ("GOODFETCH_GATE_MEMORY_HIGH_GB", "45"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GATE_CGROUP_ROOT", cg_root.to_str().unwrap()),
            ("GATE_PROC_CGROUP", proc_cg.to_str().unwrap()),
        ],
    );

    assert_eq!(
        run.code,
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        run.stdout,
        run.stderr
    );
    let logged = std::fs::read_to_string(&systemd_log).unwrap();
    assert!(
        logged.contains("--user")
            && logged.contains("--scope")
            && logged.contains("--slice=goodfetch-gate.slice")
            && logged.contains("AllowedCPUs=0-11")
            && logged.contains("MemoryAccounting=yes")
            && logged.contains("MemoryHigh=45G"),
        "expected systemd-run cgroup v2 flags, got:\n{logged}"
    );
}

#[test]
fn stage_fail_fast_skips_heavier_stages_while_keeping_keep_going_within_quick_and_lint() {
    // 1. Failure in `pre-filter` halts before the merged `quick-and-lint`
    // (`cross-compile`, `lint`, and siblings) and `t2-integration` stages.
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), no_earlier_run(&workspace, "planned")).unwrap();
    std::fs::write(stand_in.join("failing"), "floor-guard").unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["all"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );
    assert_eq!(run.code, Some(3), "{}", run.stderr);
    assert!(
        run.calls.contains(&"notices".to_owned()),
        "pre-filter keeps going within stage: {:?}",
        run.calls
    );
    assert!(
        !run.calls.contains(&"cross-compile".to_owned())
            && !run.calls.contains(&"lint".to_owned())
            && !run.calls.contains(&"_suite pre-merge all".to_owned()),
        "heavier stages must not start after red pre-filter: {:?}",
        run.calls
    );
    assert!(
        run.gate
            .contains(&"_gate-record merge planned dco pass".to_owned()),
        "green pre-filter steps must persist records: {:?}",
        run.gate
    );

    // 2. Failure in `quick-and-lint` (`lint`) keeps going within `quick-and-lint`
    // (runs `msrv`, `journeys-tasks`, `features-tests`) and halts before `t2-integration`.
    let workspace3 = Workspace::from_fixture("empty");
    let stand_in3 = stand_in_just(&workspace3);
    std::fs::write(
        stand_in3.join("plan"),
        no_earlier_run(&workspace3, "planned"),
    )
    .unwrap();
    std::fs::write(stand_in3.join("failing"), "lint").unwrap();
    let run3 = pre_merge_with_env(
        &workspace3,
        &stand_in3,
        &["all"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );
    assert_eq!(run3.code, Some(3), "{}", run3.stderr);
    assert!(
        run3.calls.contains(&"msrv".to_owned())
            && run3.calls.contains(&"journeys-tasks --check".to_owned()),
        "quick-and-lint must keep going within stage: {:?}",
        run3.calls
    );
    assert!(
        !run3.calls.contains(&"_suite pre-merge all".to_owned())
            && !run3.calls.contains(&"perf".to_owned())
            && !run3.calls.contains(&"windows".to_owned()),
        "t2-integration must not start after red quick-and-lint: {:?}",
        run3.calls
    );
    assert!(
        run3.gate
            .contains(&"_gate-record merge planned cross-compile pass".to_owned())
            && run3
                .gate
                .contains(&"_gate-record merge planned msrv pass".to_owned()),
        "green units before halt must persist records: {:?}",
        run3.gate
    );
}

#[test]
fn cross_compile_failure_keeps_going_through_lint_and_halts_before_t2_integration() {
    // P8 (#4332): failure in `cross-compile` keeps going across `lint` and the
    // remaining `quick-and-lint` siblings in one pass, reporting both failures
    // while halting before `t2-integration`.
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), no_earlier_run(&workspace, "planned")).unwrap();
    std::fs::write(stand_in.join("statuses"), "cross-compile=3\nlint=5\n").unwrap();
    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["all"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );
    assert_eq!(run.code, Some(3), "{}", run.stderr);
    assert!(
        run.calls.contains(&"cross-compile".to_owned())
            && run.calls.contains(&"lint".to_owned())
            && run.calls.contains(&"msrv".to_owned())
            && run.calls.contains(&"journeys-tasks --check".to_owned()),
        "merged quick-and-lint stage must keep going after red cross-compile: {:?}",
        run.calls
    );
    assert!(
        run.stderr.contains("cross-compile: exit status 3")
            && run.stderr.contains("lint: exit status 5"),
        "both cross-compile and lint failures must be reported in one pass:\n{}",
        run.stderr
    );
    assert!(
        !run.calls.contains(&"_suite pre-merge all".to_owned())
            && !run.calls.contains(&"perf".to_owned())
            && !run.calls.contains(&"windows".to_owned()),
        "t2-integration must not start after red merged quick-and-lint stage: {:?}",
        run.calls
    );
    assert!(
        run.gate
            .contains(&"_gate-record merge planned msrv pass".to_owned()),
        "green siblings in merged stage must persist records: {:?}",
        run.gate
    );
}

#[test]
fn t2_circuit_breaker_halts_remaining_chunks_and_steps_on_threshold_or_infra_fault() {
    // 1. OOM/SIGKILL (status 137) during `pre-merge` trips circuit breaker and
    // skips `stress`, `kennel`, and `windows`.
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), no_earlier_run(&workspace, "planned")).unwrap();
    std::fs::write(
        stand_in.join("statuses"),
        "test pre-merge --rust-only=137\n",
    )
    .unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["all"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );
    assert_eq!(run.code, Some(137), "{}", run.stderr);
    assert!(
        run.stderr.contains("circuit breaker tripped"),
        "expected circuit breaker diagnostic:\n{}",
        run.stderr
    );
    assert!(
        !run.calls.contains(&"stress".to_owned())
            && !run.calls.contains(&"_kennel all".to_owned())
            && !run.calls.contains(&"windows".to_owned()),
        "downstream t2 steps must be skipped after breaker trip: {:?}",
        run.calls
    );
}

#[test]
fn t2_circuit_breaker_halts_remaining_member_chunks_and_records_halted_evidence() {
    let workspace2 = Workspace::from_fixture("empty");
    let stand_in2 = stand_in_just(&workspace2);
    let part_plan = plan(
        &workspace2,
        "earlier",
        "planned",
        "crate-green crate-bad1 crate-bad2 crate-bad3 crate-unrun",
        "-",
        &[(
            "pre-merge",
            "part",
            "crate-green crate-bad1 crate-bad2 crate-bad3 crate-unrun",
            "members to rerun",
        )],
    );
    std::fs::write(stand_in2.join("plan"), part_plan).unwrap();

    // Custom stand-in behavior via wrapper script around `just` that writes
    // per-chunk JUnit XML for each member.
    let chunk_just = stand_in2.join("just");
    let base_script = std::fs::read_to_string(&chunk_just).unwrap();
    let hook = r#"
if [ "$1" = test ] && [ "$2" = pre-merge ] && [ "$3" != --shuffled-all ]; then
  member="$3"
  mkdir -p target/nextest/ci
  case "$member" in
    crate-green)
      printf '<?xml version="1.0" encoding="UTF-8"?><testsuites tests="1" failures="0"><testsuite name="crate-green::it" tests="1" failures="0"><testcase classname="crate-green::it" name="ok"/></testsuite></testsuites>\n' >target/nextest/ci/junit.xml
      exit 0
      ;;
    crate-bad*)
      printf '<?xml version="1.0" encoding="UTF-8"?><testsuites tests="1" failures="1"><testsuite name="%s::it" tests="1" failures="1"><testcase classname="%s::it" name="boom"><failure message="failed"/></testcase></testsuite></testsuites>\n' "$member" "$member" >target/nextest/ci/junit.xml
      exit 100
      ;;
    crate-unrun)
      printf '<?xml version="1.0" encoding="UTF-8"?><testsuites tests="1" failures="0"><testsuite name="crate-unrun::it" tests="1" failures="0"><testcase classname="crate-unrun::it" name="ok"/></testsuite></testsuites>\n' >target/nextest/ci/junit.xml
      exit 0
      ;;
  esac
fi
"#;
    let patched = base_script.replacen(
        "if [ \"$1\" = _gate-steps ]; then",
        &format!("{hook}\nif [ \"$1\" = _gate-steps ]; then"),
        1,
    );
    std::fs::write(&chunk_just, patched).unwrap();

    let run2 = pre_merge_with_env(
        &workspace2,
        &stand_in2,
        &["all"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_T2_CHUNK_SIZE", "1"),
        ],
    );
    assert_eq!(run2.code, Some(100), "{}", run2.stderr);
    assert!(
        run2.calls
            .contains(&"test pre-merge crate-green".to_owned())
            && run2.calls.contains(&"test pre-merge crate-bad3".to_owned()),
        "expected green and 3rd failing Rust-only chunk to run: {:?}",
        run2.calls
    );
    assert!(
        !run2
            .calls
            .iter()
            .any(|c| c.starts_with("test pre-merge --shuffled-all crate-")),
        "Rust chunks must not re-run --shuffled-all non-Rust suites: {:?}",
        run2.calls
    );
    assert!(
        !run2.calls.contains(&"features-audit".to_owned()),
        "features-audit must not run per chunk or after breaker trip: {:?}",
        run2.calls
    );
    assert!(
        !run2
            .calls
            .contains(&"test pre-merge crate-unrun".to_owned()),
        "unrun member chunk must be halted by 3-package circuit breaker: {:?}",
        run2.calls
    );
    assert!(
        run2.gate.iter().any(|g| {
            g.starts_with("_gate-record merge planned pre-merge fail ")
                && g.contains("--halted")
                && g.contains("--evidence-dir target/gate-evidence/001-pre-merge-chunk-1")
                && !g.contains("target/t2-junit/chunk-1.xml")
        }),
        "halted pre-merge must record immutable --evidence-dir with --halted (no duplicate legacy --junit): {:?}",
        run2.gate
    );
}

#[test]
fn t1_and_t2_gates_automatically_ingest_local_junit_on_both_pass_and_fail() {
    // 1. Passing T1 (`quick`) gate ingests with status `pass`.
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let pass_run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["quick"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );
    assert_eq!(pass_run.code, Some(0), "{}", pass_run.stderr);
    assert_eq!(pass_run.ingest, vec!["_gate-ingest-results quick pass"]);

    // 2. Failing T2 (`all`) test step (`pre-merge`) still ingests with status `fail`.
    let workspace2 = Workspace::from_fixture("empty");
    let stand_in2 = stand_in_just(&workspace2);
    std::fs::write(stand_in2.join("failing"), "test pre-merge --rust-only").unwrap();
    let fail_run = pre_merge_with_env(
        &workspace2,
        &stand_in2,
        &["all"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );
    assert_eq!(fail_run.code, Some(3), "{}", fail_run.stderr);
    assert_eq!(fail_run.ingest, vec!["_gate-ingest-results all fail"]);

    // 3. Early pre-filter halt clears stale JUnit XML and does NOT ingest.
    let workspace3 = Workspace::from_fixture("empty");
    let stand_in3 = stand_in_just(&workspace3);
    let stale_xml = workspace3.path().join("target/nextest/ci/junit.xml");
    std::fs::create_dir_all(stale_xml.parent().unwrap()).unwrap();
    std::fs::write(&stale_xml, "<testsuites/>").unwrap();
    std::fs::write(stand_in3.join("failing"), "dco").unwrap();
    let halted_run = pre_merge_with_env(
        &workspace3,
        &stand_in3,
        &["all"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );
    assert_eq!(halted_run.code, Some(3), "{}", halted_run.stderr);
    assert!(
        halted_run.ingest.is_empty(),
        "early pre-filter halt must not ingest stale JUnit: {:?}",
        halted_run.ingest
    );
    assert!(
        !stale_xml.exists(),
        "gate start must clear stale target/nextest/ci/junit.xml"
    );
}

fn run_t2_with_junit(known_manifest: &[u8], junit_xml: &str, exit_code: i32, observe: bool) -> Run {
    let workspace = Workspace::from_fixture("empty");
    workspace.write("ci/known-failures.toml", known_manifest);
    let stand_in = stand_in_just(&workspace);
    std::fs::write(
        stand_in.join("plan"),
        plan(&workspace, "earlier", "planned", "-", "-", &[]),
    )
    .unwrap();
    let junit_payload = stand_in.join("t2-junit.xml");
    std::fs::write(&junit_payload, junit_xml).unwrap();
    let just_path = stand_in.join("just");
    let original = std::fs::read_to_string(&just_path).unwrap();
    let hook = format!(
        "if [ \"$*\" = \"test t2 --rust-only\" ]; then\n  mkdir -p target/nextest/t2\n  cp \"{}\" target/nextest/t2/junit.xml\n  exit {exit_code}\nfi\n",
        junit_payload.display()
    );
    let patched = original.replacen(
        "if [ \"$1\" = _gate-steps ]; then",
        &format!("{hook}if [ \"$1\" = _gate-steps ]; then"),
        1,
    );
    std::fs::write(&just_path, patched).unwrap();
    let mut envs = vec![
        ("GOODFETCH_GATE_CGROUP", "off"),
        ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
    ];
    if observe {
        envs.push(("GOODFETCH_OBSERVE_T2", "1"));
    }
    pre_merge_with_env(&workspace, &stand_in, &["t2"], &envs)
}

const SAMPLE_KNOWN_MANIFEST: &[u8] = br#"
[[failure]]
runner = "nextest"
id = "goodfetch-engine::it lease::known_bug"
issue = 4257
recorded_at = "2026-11-30"
reason = "Captured in D9 baseline."

[[failure]]
runner = "nextest"
id = "goodfetch-engine::it lease::fixed_now"
issue = 4258
recorded_at = "2026-11-30"
reason = "Captured in D9 baseline."
"#;

#[test]
fn t2_ratchet_allows_known_failures_and_emits_cleanup_reminder() {
    let known_only_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites>
  <testsuite name="goodfetch-engine::it" tests="1" failures="1">
    <testcase classname="goodfetch-engine::it" name="lease::known_bug"><failure message="boom"/></testcase>
  </testsuite>
</testsuites>"#;
    let pass_known = run_t2_with_junit(SAMPLE_KNOWN_MANIFEST, known_only_xml, 100, false);
    assert_eq!(
        pass_known.code,
        Some(0),
        "known failure only must pass in T2 no-new-red mode:\nstdout:{}\nstderr:{}",
        pass_known.stdout,
        pass_known.stderr
    );
    assert!(
        pass_known.stdout.contains("note[known-failure]")
            && pass_known.stdout.contains("lease::known_bug")
            && pass_known.stdout.contains("(#4257)"),
        "expected known-failure note with Display IssueRef:\nstdout:{}\nstderr:{}",
        pass_known.stdout,
        pass_known.stderr
    );

    // When a recorded known failure (`lease::fixed_now`) passes in every observed run,
    // `evaluate-ratchet` must fail closed with `error[known-failure-unexpected-pass]` (CH-19).
    let unexpected_pass_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites>
  <testsuite name="goodfetch-engine::it" tests="2" failures="1">
    <testcase classname="goodfetch-engine::it" name="lease::known_bug"><failure message="boom"/></testcase>
    <testcase classname="goodfetch-engine::it" name="lease::fixed_now"/>
  </testsuite>
</testsuites>"#;
    let unexpected = run_t2_with_junit(SAMPLE_KNOWN_MANIFEST, unexpected_pass_xml, 100, false);
    assert_ne!(
        unexpected.code,
        Some(0),
        "unexpected pass of recorded known failure must fail closed in T2:\nstdout:{}\nstderr:{}",
        unexpected.stdout,
        unexpected.stderr
    );
    assert!(
        unexpected
            .stderr
            .contains("error[known-failure-unexpected-pass]")
            && unexpected.stderr.contains("lease::fixed_now")
            && unexpected.stderr.contains("(#4258)"),
        "expected known-failure-unexpected-pass error with Display IssueRef:\nstdout:{}\nstderr:{}",
        unexpected.stdout,
        unexpected.stderr
    );
}

#[test]
fn t2_ratchet_blocks_unlisted_new_failure() {
    let new_red_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites>
  <testsuite name="goodfetch-engine::it" tests="1" failures="1">
    <testcase classname="goodfetch-engine::it" name="lease::brand_new_red"><failure message="boom"/></testcase>
  </testsuite>
</testsuites>"#;
    let blocked = run_t2_with_junit(SAMPLE_KNOWN_MANIFEST, new_red_xml, 100, false);
    assert_ne!(
        blocked.code,
        Some(0),
        "unlisted failure must block T2 merge:\nstdout:{}\nstderr:{}",
        blocked.stdout,
        blocked.stderr
    );
    assert!(
        blocked.stderr.contains("error[new-failure]")
            && blocked.stderr.contains("lease::brand_new_red"),
        "expected error[new-failure] for unlisted test:\nstdout:{}\nstderr:{}",
        blocked.stdout,
        blocked.stderr
    );
}

#[test]
fn t2_ratchet_observe_t2_allows_unlisted_failure_non_blocking() {
    let new_red_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites>
  <testsuite name="goodfetch-engine::it" tests="1" failures="1">
    <testcase classname="goodfetch-engine::it" name="lease::brand_new_red"><failure message="boom"/></testcase>
  </testsuite>
</testsuites>"#;
    let observed = run_t2_with_junit(SAMPLE_KNOWN_MANIFEST, new_red_xml, 100, true);
    assert_eq!(
        observed.code,
        Some(0),
        "--observe-t2 must keep T2 non-blocking during observation ramp:\nstdout:{}\nstderr:{}",
        observed.stdout,
        observed.stderr
    );
    assert!(
        observed.stdout.contains("note[observe-t2]")
            && observed.stdout.contains("lease::brand_new_red"),
        "expected note[observe-t2] for observed failure:\nstdout:{}\nstderr:{}",
        observed.stdout,
        observed.stderr
    );
    assert!(
        observed
            .gate
            .iter()
            .any(|c| c.starts_with("_gate-record merge planned t2-suite waived")),
        "--observe-t2 unlisted JUnit failure must record `waived` (never `pass`): {:?}",
        observed.gate
    );
    assert!(
        !observed
            .gate
            .iter()
            .any(|c| c == "_gate-record merge planned t2-suite pass"),
        "--observe-t2 unlisted JUnit failure must NEVER record `pass`: {:?}",
        observed.gate
    );
}

/// A stale known failure in `target/nextest/t2/junit.xml` from `t2-suite` must
/// NEVER mask a new failure in `smoke-journeys` (`F4`, spec `#4187`).
#[test]
fn smoke_journeys_ratchet_does_not_inherit_stale_t2_suite_known_failures() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write("ci/known-failures.toml", SAMPLE_KNOWN_MANIFEST);
    let stand_in = stand_in_just(&workspace);
    let t2_xml = stand_in.join("t2-known.xml");
    std::fs::write(
        &t2_xml,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites>
  <testsuite name="goodfetch-engine::it" tests="1" failures="1">
    <testcase classname="goodfetch-engine::it" name="lease::known_bug"><failure message="known"/></testcase>
  </testsuite>
</testsuites>"#,
    )
    .unwrap();
    let smoke_xml = stand_in.join("smoke-new.xml");
    std::fs::write(
        &smoke_xml,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites>
  <testsuite name="goodfetch-collie::it" tests="1" failures="1">
    <testcase classname="goodfetch-collie::it" name="journeys::j001::cli"><failure message="smoke red"/></testcase>
  </testsuite>
</testsuites>"#,
    )
    .unwrap();
    let just_path = stand_in.join("just");
    let original = std::fs::read_to_string(&just_path).unwrap();
    let hook = format!(
        "if [ \"$*\" = \"test t2 --rust-only\" ]; then\n  mkdir -p target/nextest/t2\n  cp \"{}\" target/nextest/t2/junit.xml\n  exit 100\nfi\nif [ \"$*\" = \"journeys --smoke --junit target/smoke-junit\" ]; then\n  mkdir -p target/smoke-junit\n  cp \"{}\" target/smoke-junit/nextest.xml\n  exit 100\nfi\n",
        t2_xml.display(),
        smoke_xml.display()
    );
    let patched = original.replacen(
        "if [ \"$1\" = _gate-steps ]; then",
        &format!("{hook}if [ \"$1\" = _gate-steps ]; then"),
        1,
    );
    std::fs::write(&just_path, patched).unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );
    assert_ne!(
        run.code,
        Some(0),
        "new failure in smoke-journeys must block T2 even when t2-suite had a known failure:\nstdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr.contains("error[new-failure]") && run.stderr.contains("journeys::j001::cli"),
        "expected error[new-failure] for smoke journey:\nstdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
}

#[test]
fn t2_chunked_suite_excludes_top_level_non_rust_packages_from_rust_chunks() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write("website/package.json", b"{}\n");
    workspace.write("bench/package.json", b"{}\n");
    workspace.write("pypkg/pyproject.toml", b"[project]\n");
    workspace.write("README.md", b"# readme\n");

    let stand_in = stand_in_just(&workspace);
    let members = "crate-a crate-b crate-c website bench pypkg README.md sdks/typescript/collie";
    let part_plan = plan(
        &workspace,
        "earlier",
        "planned",
        members,
        "-",
        &[("t2-suite", "part", members, "members to rerun")],
    );
    std::fs::write(stand_in.join("plan"), part_plan).unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_T2_CHUNK_SIZE", "2"),
        ],
    );
    assert_eq!(
        run.code,
        Some(0),
        "stdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );

    let rust_chunk_calls: Vec<&String> = run
        .calls
        .iter()
        .filter(|c| {
            c.starts_with("test t2 ")
                && !c.contains("--non-rust-only")
                && !c.contains("--vitest-only")
                && !c.contains("--playwright-only")
                && !c.contains("--pytest-only")
        })
        .collect();
    assert_eq!(
        rust_chunk_calls,
        vec![
            &"test t2 crate-a crate-b".to_owned(),
            &"test t2 crate-c".to_owned(),
        ],
        "top-level non-Rust packages (website, bench, pypkg) must not enter Rust chunks: {:?}",
        run.calls
    );

    for expected in [
        "_test-tools",
        "test t2 --vitest-only website bench README.md sdks/typescript/collie",
        "test t2 --playwright-only website bench sdks/typescript/collie",
        "test t2 --pytest-only pypkg sdks/typescript/collie",
        "_docs-samples-check",
    ] {
        let count = run.calls.iter().filter(|c| c.as_str() == expected).count();
        assert_eq!(
            count, 1,
            "expected `{expected}` to run exactly once in member-scoped split non-Rust DAG: {:?}",
            run.calls
        );
    }
    assert!(
        !run.calls.iter().any(|c| c.contains("--shuffled-all")),
        "member-scoped T2 part must not pass --shuffled-all: {:?}",
        run.calls
    );
    assert!(
        !run.calls.iter().any(|c| c.contains("--non-rust-only")),
        "chunked T2 suite must split non-Rust runners instead of calling --non-rust-only: {:?}",
        run.calls
    );
}

/// `Form::Docs` runs through planning, narrowing-variable refusal, signed
/// recording, local JUnit ingestion, and skips docs-site steps cleanly when
/// the plan marks them `not-reached` (non-site Markdown fast path; `N5`, #4344).
#[test]
fn docs_form_enforces_narrowing_vars_records_steps_ingests_junit_and_honors_not_reached() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);

    // 1. Narrowing environment variables are refused on `docs` just like `quick`/`t2`/`all`.
    for (var, val) in [
        ("GOODFETCH_DOCS_AXE_PAGES_FILE", "pages.json"),
        ("GOODFETCH_DOCS_SAMPLES_FILTER", "filter.json"),
        ("GOODFETCH_DOCS_LINKS_SEPARATE", "1"),
        ("PWTEST_WORKERS", "1"),
    ] {
        let refused = pre_merge_with_env(&workspace, &stand_in, &["docs"], &[(var, val)]);
        assert_eq!(
            refused.code,
            Some(2),
            "{var} must be refused on docs gate: {}",
            refused.stderr
        );
        assert!(refused.stderr.contains(var), "{}", refused.stderr);
    }

    // 2. Planned docs run with `Job::Docs` selected records all 9 steps and ingests JUnit.
    std::fs::write(stand_in.join("plan"), no_earlier_run(&workspace, "planned")).unwrap();
    let full_docs = pre_merge(&workspace, &stand_in, &["docs"]);
    assert_eq!(full_docs.code, Some(0), "{}", full_docs.stderr);
    assert_eq!(
        normalize_non_rust_order(full_docs.calls),
        calls_between(HOST_SETUP, &DOCS_CALLS, &["_skips-report"])
    );
    assert_eq!(full_docs.gate[0], "_gate-plan docs merge");
    let actual_recorded: Vec<&str> = full_docs.gate[1..]
        .iter()
        .map(|line| {
            line.strip_prefix("_gate-record merge planned ")
                .and_then(|rest| rest.strip_suffix(" pass"))
                .unwrap_or_else(|| panic!("unexpected gate record line: {line}"))
        })
        .collect();
    assert_eq!(
        normalize_recorded_steps(actual_recorded),
        [
            "dco",
            "commit-messages",
            "floor-guard",
            "commit-leaks",
            "lint-documents",
            "docs-site-build",
            "docs-site-links",
            "docs-site-axe",
            "docs-samples-changed",
        ]
    );
    let raw_calls = std::fs::read_to_string(stand_in.join("calls")).unwrap();
    assert!(
        raw_calls
            .lines()
            .any(|l| l == "_gate-ingest-results docs pass"),
        "expected JUnit ingestion for docs gate:\n{raw_calls}"
    );

    // 3. Non-site Markdown fast path (`not-reached` on the 4 docs-site steps):
    //    skips build/links/axe/samples cleanly and records only commit checks + lint-documents.
    assert_docs_non_site_fast_path(&workspace, &stand_in);
}

fn assert_docs_non_site_fast_path(workspace: &Workspace, stand_in: &Path) {
    let _ = std::fs::remove_file(stand_in.join("calls"));
    let fast_plan = plan(
        workspace,
        "none",
        "planned",
        "-",
        "-",
        &[
            (
                "docs-site-build",
                "not-reached",
                "-",
                "does not select Job::Docs",
            ),
            (
                "docs-site-links",
                "not-reached",
                "-",
                "does not select Job::Docs",
            ),
            (
                "docs-site-axe",
                "not-reached",
                "-",
                "does not select Job::Docs",
            ),
            (
                "docs-samples-changed",
                "not-reached",
                "-",
                "does not select Job::Docs",
            ),
        ],
    );
    std::fs::write(stand_in.join("plan"), fast_plan).unwrap();
    let fast_docs = pre_merge(workspace, stand_in, &["docs"]);
    assert_eq!(fast_docs.code, Some(0), "{}", fast_docs.stderr);
    assert_eq!(
        fast_docs.calls,
        calls_between(
            HOST_SETUP,
            &[
                "dco",
                "commit-messages",
                "floor-guard",
                "commit-leaks",
                "lint-documents",
            ],
            &["_skips-report"]
        )
    );
    assert_eq!(
        fast_docs.gate[1..],
        [
            "_gate-record merge planned dco pass",
            "_gate-record merge planned commit-messages pass",
            "_gate-record merge planned floor-guard pass",
            "_gate-record merge planned commit-leaks pass",
            "_gate-record merge planned lint-documents pass",
        ]
    );
}

#[cfg(target_os = "linux")]
struct ElasticFixture {
    slot_run: std::path::PathBuf,
    slots: std::path::PathBuf,
    budget_file: std::path::PathBuf,
    cg_root: std::path::PathBuf,
    proc_cg: std::path::PathBuf,
    systemd_log: std::path::PathBuf,
}

#[cfg(target_os = "linux")]
fn setup_elastic_pre_merge_fixture(
    workspace: &Workspace,
    stand_in: &std::path::Path,
) -> ElasticFixture {
    use std::os::unix::fs::PermissionsExt as _;

    let slot_run = workspace.path().join("slot-run");
    let slots = slot_run.join("slots");
    for s in ["slot-1", "slot-2", "slot-3", "slot-4", "slot-5"] {
        std::fs::create_dir_all(slots.join(s)).unwrap();
    }
    for s in ["slot-1", "slot-2", "slot-3", "slot-4"] {
        std::fs::write(slots.join(s).join("owner"), format!("{s}-active\n")).unwrap();
    }
    std::fs::write(slots.join("slot-5/owner"), "free since 2026-12-02T00:00Z\n").unwrap();
    let budget_file = slot_run.join("job-budget-gate");
    std::fs::write(&budget_file, "20\n").unwrap();

    let cg_root = workspace.path().join("cg");
    let leaf = cg_root.join("gate.scope");
    std::fs::create_dir_all(&leaf).unwrap();
    std::fs::write(leaf.join("cpuset.cpus.effective"), "0-31\n").unwrap();
    std::fs::write(leaf.join("memory.high"), format!("{}\n", 122u64 << 30)).unwrap();
    let proc_cg = workspace.path().join("proc-cgroup");
    std::fs::write(&proc_cg, "0::/gate.scope\n").unwrap();

    let just_path = stand_in.join("just");
    let original_just = std::fs::read_to_string(&just_path).unwrap();
    let wrapped_just = original_just.replace(
        "echo \"$*\" >>",
        "if [ \"$1\" = \"_gate-plan\" ] || [ \"$1\" = \"_gate-run\" ]; then if [ -n \"${OBSERVE_BUDGET_OUT:-}\" ] && [ -f \"${GOODFETCH_GATE_SLOT_RUN_DIR}/job-budget-gate\" ]; then cat \"${GOODFETCH_GATE_SLOT_RUN_DIR}/job-budget-gate\" >\"$OBSERVE_BUDGET_OUT\"; fi; fi\necho \"$*\" >>",
    );
    std::fs::write(&just_path, wrapped_just).unwrap();

    let systemd_log = stand_in.join("systemd-run.log");
    let fake_systemd = stand_in.join("systemd-run");
    std::fs::write(
        &fake_systemd,
        format!(
            "#!/bin/sh\necho \"$*\" >>\"{log}\"\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = \"--\" ]; then shift; break; fi\n  shift\ndone\nexec \"$@\"\n",
            log = systemd_log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_systemd, std::fs::Permissions::from_mode(0o755)).unwrap();

    ElasticFixture {
        slot_run,
        slots,
        budget_file,
        cg_root,
        proc_cg,
        systemd_log,
    }
}

#[cfg(target_os = "linux")]
#[test]
fn pre_merge_elastic_sizing_preserves_launch_budget_across_cgroup_and_mirrors_slot_job_budget() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let fx = setup_elastic_pre_merge_fixture(&workspace, &stand_in);

    // 1. Shared host (4 active slots, 1 free slot): 32c -> 12c gate, 16 mirrored slot jobs.
    let observed_shared = workspace.path().join("observed-shared.txt");
    let shared_run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["quick"],
        &[
            ("GOODFETCH_GATE_HOST_SHELL_ONLY", "1"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_SLOT_RUN_DIR", fx.slot_run.to_str().unwrap()),
            ("GATE_CGROUP_ROOT", fx.cg_root.to_str().unwrap()),
            ("GATE_PROC_CGROUP", fx.proc_cg.to_str().unwrap()),
            ("OBSERVE_BUDGET_OUT", observed_shared.to_str().unwrap()),
        ],
    );
    assert_eq!(shared_run.code, Some(0), "stderr:\n{}", shared_run.stderr);
    let logged_shared = std::fs::read_to_string(&fx.systemd_log).unwrap();
    assert!(
        logged_shared.contains("AllowedCPUs=0-11")
            && logged_shared.contains("GOODFETCH_GATE_RUNTIME_LAUNCHER_ALLOCATED_CORES=12"),
        "expected shared 12-core cgroup launch budget, got:\n{logged_shared}"
    );
    assert_eq!(
        std::fs::read_to_string(&observed_shared).unwrap().trim(),
        "16"
    );
    assert_eq!(
        std::fs::read_to_string(&fx.budget_file).unwrap().trim(),
        "20"
    );
    assert_eq!(
        std::fs::read_to_string(fx.slots.join("slot-1/owner"))
            .unwrap()
            .trim(),
        "slot-1-active"
    );

    // 2. Idle host (all slots freed): 32c -> 28c gate, 1 mirrored slot job (never 0).
    for s in ["slot-1", "slot-2", "slot-3", "slot-4"] {
        std::fs::write(
            fx.slots.join(s).join("owner"),
            "free since 2026-12-02T01:00Z\n",
        )
        .unwrap();
    }
    std::fs::write(&fx.systemd_log, "").unwrap();
    let observed_idle = workspace.path().join("observed-idle.txt");
    let idle_run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["quick"],
        &[
            ("GOODFETCH_GATE_HOST_SHELL_ONLY", "1"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_SLOT_RUN_DIR", fx.slot_run.to_str().unwrap()),
            ("GATE_CGROUP_ROOT", fx.cg_root.to_str().unwrap()),
            ("GATE_PROC_CGROUP", fx.proc_cg.to_str().unwrap()),
            ("OBSERVE_BUDGET_OUT", observed_idle.to_str().unwrap()),
        ],
    );
    assert_eq!(idle_run.code, Some(0), "stderr:\n{}", idle_run.stderr);
    let logged_idle = std::fs::read_to_string(&fx.systemd_log).unwrap();
    assert!(
        logged_idle.contains("AllowedCPUs=0-27")
            && logged_idle.contains("GOODFETCH_GATE_RUNTIME_LAUNCHER_ALLOCATED_CORES=28"),
        "expected idle 28-core cgroup launch budget, got:\n{logged_idle}"
    );
    assert_eq!(std::fs::read_to_string(&observed_idle).unwrap().trim(), "1");
    assert_eq!(
        std::fs::read_to_string(&fx.budget_file).unwrap().trim(),
        "20"
    );
}

fn install_overlap_probe_hook(stand_in: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let grants_log = stand_in.join("non-rust-grants.log");
    let active_dir = stand_in.join("active-runners");
    let overlap_flag = stand_in.join("overlap-observed");
    let pw_overlap_flag = stand_in.join("pw-overlap-observed");
    let just_path = stand_in.join("just");
    let original = std::fs::read_to_string(&just_path).unwrap();
    let hook = format!(
        r#"case "$*" in
  *"--vitest-only"*|*"--playwright-only"*|*"--pytest-only"*)
    mkdir -p "{active_dir}"
    tag="unknown"
    case "$*" in
      *"--vitest-only"*) tag="vitest" ;;
      *"--playwright-only"*) tag="playwright" ;;
      *"--pytest-only"*) tag="pytest" ;;
    esac
    echo "$tag|pw=${{GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS:-}}|vt=${{GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS:-}}|py=${{GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS:-}}|ready=${{GOODFETCH_GATE_RUNTIME_TEST_TOOLS_READY:-}}|skip_docs=${{GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK:-}}" >>"{grants_log}"
    touch "{active_dir}/$tag"
    sleep 0.12
    active_count=$(ls -1 "{active_dir}" | wc -l | tr -d ' ')
    if [ "$active_count" -gt 1 ]; then
      echo "$tag:$active_count" >>"{overlap_flag}"
      if [ -f "{active_dir}/playwright" ]; then
        echo "$tag:$active_count" >>"{pw_overlap_flag}"
      fi
    fi
    sleep 0.12
    rm -f "{active_dir}/$tag"
    ;;
esac
"#,
        active_dir = active_dir.display(),
        grants_log = grants_log.display(),
        overlap_flag = overlap_flag.display(),
        pw_overlap_flag = pw_overlap_flag.display(),
    );
    let patched = original.replacen(
        "if [ \"$1\" = _gate-steps ]; then",
        &format!("{hook}if [ \"$1\" = _gate-steps ]; then"),
        1,
    );
    std::fs::write(&just_path, patched).unwrap();
    (grants_log, overlap_flag, pw_overlap_flag)
}

/// Installs a deterministic 32-core / 122 GiB host fixture so budget tests
/// never clamp against an enclosing merge-gate cgroup.
fn install_fake_32_core_host(workspace: &Workspace, stand_in: &Path) -> (PathBuf, PathBuf) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let fake_nproc = stand_in.join("nproc");
        std::fs::write(&fake_nproc, "#!/bin/sh\necho 32\n").unwrap();
        std::fs::set_permissions(&fake_nproc, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let cg_root = workspace.path().join("cg");
    let cg_leaf = cg_root.join("gate.scope");
    std::fs::create_dir_all(&cg_leaf).unwrap();
    std::fs::write(cg_leaf.join("cpuset.cpus.effective"), "0-31\n").unwrap();
    std::fs::write(cg_leaf.join("memory.high"), format!("{}\n", 122u64 << 30)).unwrap();
    let proc_cg = workspace.path().join("proc-cgroup");
    std::fs::write(&proc_cg, "0::/gate.scope\n").unwrap();
    (cg_root, proc_cg)
}

fn run_split_non_rust_overlap_probe(
    cores: usize,
    expect_overlap: bool,
    expected_pw: usize,
    expected_vitest: usize,
    expected_pytest: usize,
) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write("website/package.json", b"{}\n");
    workspace.write("pypkg/pyproject.toml", b"[project]\nname = \"pypkg\"\n");
    let stand_in = stand_in_just(&workspace);
    let members = "crate-a crate-b crate-c website pypkg";
    let part_plan = plan(
        &workspace,
        "earlier",
        "planned",
        members,
        "-",
        &[("t2-suite", "part", members, "members to rerun")],
    );
    std::fs::write(stand_in.join("plan"), part_plan).unwrap();
    let (grants_log, overlap_flag, pw_overlap_flag) = install_overlap_probe_hook(&stand_in);
    let (cg_root, proc_cg) = install_fake_32_core_host(&workspace, &stand_in);

    let cores_str = cores.to_string();
    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_HOST_SHELL_ONLY", "1"),
            ("GATE_CGROUP_ROOT", cg_root.to_str().unwrap()),
            ("GATE_PROC_CGROUP", proc_cg.to_str().unwrap()),
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_T2_CHUNK_SIZE", "2"),
            ("GOODFETCH_GATE_CORES", &cores_str),
            ("GOODFETCH_GATE_MEMORY_HIGH_GB", "64"),
        ],
    );
    assert_eq!(
        run.code,
        Some(0),
        "cores={cores} stdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );

    let grants_text = std::fs::read_to_string(&grants_log).unwrap_or_default();
    assert!(
        grants_text.contains(&format!("playwright|pw={expected_pw}|"))
            && grants_text.contains("|ready=1|skip_docs=1"),
        "missing expected playwright grant at {cores} cores:\n{grants_text}"
    );
    assert!(
        grants_text.contains("vitest|pw=")
            && grants_text.contains(&format!("|vt={expected_vitest}|")),
        "missing expected vitest grant at {cores} cores:\n{grants_text}"
    );
    assert!(
        grants_text.contains("pytest|pw=")
            && grants_text.contains(&format!("|py={expected_pytest}|")),
        "missing expected pytest grant at {cores} cores:\n{grants_text}"
    );

    if expect_overlap {
        assert!(
            pw_overlap_flag.is_file(),
            "expected Playwright to overlap with Vitest/pytest at {cores} cores:\ncalls={:?}\nstdout:{}\nstderr:{}",
            run.calls,
            run.stdout,
            run.stderr
        );
    } else {
        assert!(
            !overlap_flag.is_file(),
            "non-Rust runners must stay strictly serial at {cores} cores:\n{}",
            std::fs::read_to_string(&overlap_flag).unwrap_or_default()
        );
        let nr_seq: Vec<&str> = run
            .calls
            .iter()
            .filter_map(|c| {
                if c.contains("--vitest-only") {
                    Some("vitest")
                } else if c.contains("--playwright-only") {
                    Some("playwright")
                } else if c.contains("--pytest-only") {
                    Some("pytest")
                } else if c == "_docs-samples-check" {
                    Some("docs-samples-check")
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            nr_seq,
            vec!["vitest", "playwright", "pytest", "docs-samples-check"],
            "unexpected serial non-Rust order at {cores} cores"
        );
    }
}

#[rstest]
#[case::overlap_24(24, true, 6, 9, 9)]
#[case::overlap_12(12, true, 3, 4, 4)]
#[case::overlap_19(19, true, 4, 7, 7)]
#[case::serial_11(11, false, 5, 7, 7)]
fn t2_split_non_rust_dag_overlaps_at_12_19_24_cores_and_serializes_at_11_cores(
    #[case] cores: usize,
    #[case] expect_overlap: bool,
    #[case] expected_pw: usize,
    #[case] expected_vitest: usize,
    #[case] expected_pytest: usize,
) {
    run_split_non_rust_overlap_probe(
        cores,
        expect_overlap,
        expected_pw,
        expected_vitest,
        expected_pytest,
    );
}

#[rstest]
#[case::vitest("--vitest-only", "vitest.xml", "vitest::boom")]
#[case::playwright("--playwright-only", "playwright.xml", "playwright::boom")]
#[case::pytest("--pytest-only", "pytest.xml", "pytest::boom")]
fn t2_split_non_rust_single_unit_failure_is_isolated_with_junit_and_not_masked(
    #[case] failing_flag: &str,
    #[case] failing_xml: &str,
    #[case] failing_case: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    workspace.write("ci/known-failures.toml", b"");
    workspace.write("website/package.json", b"{}\n");
    workspace.write("pypkg/pyproject.toml", b"[project]\nname = \"pypkg\"\n");
    let stand_in = stand_in_just(&workspace);
    let members = "crate-a crate-b crate-c website pypkg";
    let part_plan = plan(
        &workspace,
        "earlier",
        "planned",
        members,
        "-",
        &[("t2-suite", "part", members, "members to rerun")],
    );
    std::fs::write(stand_in.join("plan"), part_plan).unwrap();

    let just_path = stand_in.join("just");
    let original = std::fs::read_to_string(&just_path).unwrap();
    let hook = format!(
        r#"case "$*" in
  *"--vitest-only"*)
    mkdir -p target/junit
    if [ "{failing_flag}" = "--vitest-only" ]; then
      printf '<?xml version="1.0"?><testsuites><testsuite name="vitest" tests="1" failures="1"><testcase classname="vitest" name="{failing_case}"><failure message="red"/></testcase></testsuite></testsuites>\n' >target/junit/vitest.xml
      exit 1
    else
      printf '<?xml version="1.0"?><testsuites><testsuite name="vitest" tests="1" failures="0"><testcase classname="vitest" name="ok"/></testsuite></testsuites>\n' >target/junit/vitest.xml
      exit 0
    fi
    ;;
  *"--playwright-only"*)
    mkdir -p target/junit
    if [ "{failing_flag}" = "--playwright-only" ]; then
      printf '<?xml version="1.0"?><testsuites><testsuite name="playwright" tests="1" failures="1"><testcase classname="playwright" name="{failing_case}"><failure message="red"/></testcase></testsuite></testsuites>\n' >target/junit/playwright.xml
      exit 1
    else
      printf '<?xml version="1.0"?><testsuites><testsuite name="playwright" tests="1" failures="0"><testcase classname="playwright" name="ok"/></testsuite></testsuites>\n' >target/junit/playwright.xml
      exit 0
    fi
    ;;
  *"--pytest-only"*)
    mkdir -p target/junit
    if [ "{failing_flag}" = "--pytest-only" ]; then
      printf '<?xml version="1.0"?><testsuites><testsuite name="pytest" tests="1" failures="1"><testcase classname="pytest" name="{failing_case}"><failure message="red"/></testcase></testsuite></testsuites>\n' >target/junit/pytest.xml
      exit 1
    else
      printf '<?xml version="1.0"?><testsuites><testsuite name="pytest" tests="1" failures="0"><testcase classname="pytest" name="ok"/></testsuite></testsuites>\n' >target/junit/pytest.xml
      exit 0
    fi
    ;;
esac
"#
    );
    let patched = original.replacen(
        "if [ \"$1\" = _gate-steps ]; then",
        &format!("{hook}if [ \"$1\" = _gate-steps ]; then"),
        1,
    );
    std::fs::write(&just_path, patched).unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_T2_CHUNK_SIZE", "2"),
            ("GOODFETCH_GATE_CORES", "24"),
            ("GOODFETCH_GATE_MEMORY_HIGH_GB", "64"),
        ],
    );
    assert_ne!(
        run.code,
        Some(0),
        "single failing non-Rust unit ({failing_flag}) must not be masked by passing siblings:\nstdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr.contains("error[new-failure]") && run.stderr.contains(failing_case),
        "expected error[new-failure] naming `{failing_case}`:\nstdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    assert!(
        workspace
            .path()
            .join("target/red-steps/t2-suite/junit")
            .join(failing_xml)
            .is_file(),
        "isolated JUnit evidence `{failing_xml}` must be preserved in target/red-steps/t2-suite/junit/"
    );
    if failing_flag == "--vitest-only" {
        assert!(
            !run.calls.iter().any(|c| c == "_docs-samples-check"),
            "_docs-samples-check must be skipped when Vitest fails: {:?}",
            run.calls
        );
    } else {
        assert!(
            run.calls.iter().any(|c| c == "_docs-samples-check"),
            "_docs-samples-check should still run when doctests and Vitest passed: {:?}",
            run.calls
        );
    }
}

#[test]
fn t2_split_non_rust_docs_samples_check_skips_when_rust_doctests_fail() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write("ci/known-failures.toml", b"");
    workspace.write("website/package.json", b"{}\n");
    workspace.write("pypkg/pyproject.toml", b"[project]\nname = \"pypkg\"\n");
    let stand_in = stand_in_just(&workspace);
    let members = "crate-a crate-b crate-c website pypkg";
    let part_plan = plan(
        &workspace,
        "earlier",
        "planned",
        members,
        "-",
        &[("t2-suite", "part", members, "members to rerun")],
    );
    std::fs::write(stand_in.join("plan"), part_plan).unwrap();

    let just_path = stand_in.join("just");
    let original = std::fs::read_to_string(&just_path).unwrap();
    let hook = r#"if [ "$*" = "test t2 crate-a crate-b" ]; then
  mkdir -p target
  echo "doctests:101" >>target/non-junit-failure.txt
  exit 101
fi
"#;
    let patched = original.replacen(
        "if [ \"$1\" = _gate-steps ]; then",
        &format!("{hook}if [ \"$1\" = _gate-steps ]; then"),
        1,
    );
    std::fs::write(&just_path, patched).unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_T2_CHUNK_SIZE", "2"),
            ("GOODFETCH_GATE_CORES", "24"),
            ("GOODFETCH_GATE_MEMORY_HIGH_GB", "64"),
        ],
    );
    assert_ne!(run.code, Some(0), "doctest failure must keep gate red");
    assert!(
        !run.calls.iter().any(|c| c == "_docs-samples-check"),
        "_docs-samples-check must be skipped after Rust doctest failure: {:?}",
        run.calls
    );
}

struct SignedLedgerFixture {
    workspace: Workspace,
    head1: String,
    _external_tmp: tempfile::TempDir,
    records: PathBuf,
    key: PathBuf,
    plan_dump: PathBuf,
    stand_in: PathBuf,
}

const SIGNED_LEDGER_CARGO_LOCK: &[u8] = b"# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"crate-a\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"crate-b\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"crate-c\"\nversion = \"0.1.0\"\n";

fn setup_signed_ledger_workspace() -> SignedLedgerFixture {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        "Cargo.toml",
        b"[workspace]\nresolver = \"2\"\nmembers = [\"crates/crate-a\", \"crates/crate-b\", \"crates/crate-c\"]\n",
    );
    for name in ["crate-a", "crate-b", "crate-c"] {
        workspace.write(
            &format!("crates/{name}/Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n")
                .as_bytes(),
        );
        workspace.write(
            &format!("crates/{name}/src/lib.rs"),
            b"pub fn ok() -> bool { true }\n",
        );
    }
    workspace.write("pnpm-workspace.yaml", b"packages:\n  - \"website\"\n");
    workspace.write(
        "website/package.json",
        b"{\"name\":\"@goodfetch/website\"}\n",
    );
    workspace.write(
        "pyproject.toml",
        b"[tool.uv.workspace]\nmembers = [\"pypkg\"]\n",
    );
    workspace.write(
        "pypkg/pyproject.toml",
        b"[project]\nname = \"pypkg\"\nversion = \"0.1.0\"\n",
    );
    workspace.write("Cargo.lock", SIGNED_LEDGER_CARGO_LOCK);
    workspace.write(
        ".gitignore",
        b"/target\n/stand-in\n/runner-temp\n/records\n/gate-records\n/gate.key\n",
    );
    workspace.git(&["init", "--quiet"]);
    workspace.git(&["add", "--all"]);
    workspace.git(&["commit", "--quiet", "--no-verify", "--message", "base"]);
    workspace.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let head1 = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let external_tmp = tempfile::TempDir::new().unwrap();
    let records = external_tmp.path().join("gate-records");
    let key = external_tmp.path().join("gate.key");
    let plan_dump = external_tmp.path().join("last-plan.txt");
    std::fs::create_dir_all(&records).unwrap();

    let stand_in = stand_in_just(&workspace);
    let just_path = stand_in.join("just");
    let original = std::fs::read_to_string(&just_path).unwrap();
    let real_gate_hook = format!(
        r#"if [ "$1" = _gate-plan ]; then
  "{xtask}" gate plan --records "{records}" --key "{key}" --now "${{TEST_GATE_NOW:-1700000000}}" --form "$2" --layer "$3" --head-repository "" --runner-image "" --environment "" | tee "{plan_dump}"
  exit $?
fi
if [ "$1" = _gate-record ]; then
  by="$2"; head="$3"; step="$4"; status="$5"; shift 5
  exec "{xtask}" gate record --records "{records}" --key "{key}" --by "$by" --head "$head" --now "${{TEST_GATE_NOW:-1700000000}}" --step "$step" --status "$status" "$@"
fi
if [ "$1" = _gate-close ]; then
  head="$2"; shift 2
  exec "{xtask}" gate close --records "{records}" --key "{key}" --head "$head" "$@"
fi
if [ "$1" = docs-site-build ]; then
  mkdir -p target/docs-site/build
  printf '<?xml version="1.0" encoding="UTF-8"?><urlset><url><loc>https://goodfetch.dev/docs/</loc></url></urlset>\n' >target/docs-site/build/sitemap.xml
  printf '<html><body>ok</body></html>\n' >target/docs-site/build/index.html
  exit 0
fi
if [ "$1" = docs-site-axe ]; then
  mkdir -p target/junit
  {{
    printf '<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="website/tests/pages.spec.ts">'
    for theme in light dark; do
      for shard in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16; do
        printf '<testcase classname="website/tests/pages.spec.ts" name="in the %s theme › every page of next passes axe (shard %s/16)" time="0.1"><system-out>goodfetch-docs-axe-pass\t%s\t/</system-out></testcase>' "$theme" "$shard" "$theme"
      done
    done
    printf '</testsuite></testsuites>\n'
  }} >target/junit/playwright-docs-axe.xml
  exit 0
fi
"#,
        xtask = env!("CARGO_BIN_EXE_xtask"),
        records = records.display(),
        key = key.display(),
        plan_dump = plan_dump.display(),
    );
    let patched = original.replacen(
        "if [ \"$1\" = _gate-steps ]; then",
        &format!("{real_gate_hook}if [ \"$1\" = _gate-steps ]; then"),
        1,
    );
    std::fs::write(&just_path, patched).unwrap();

    SignedLedgerFixture {
        workspace,
        head1,
        _external_tmp: external_tmp,
        records,
        key,
        plan_dump,
        stand_in,
    }
}

fn write_crate_dep_info(workspace: &Workspace) {
    for (crate_name, dep_stem) in [
        ("crate-a", "crate_a"),
        ("crate-b", "crate_b"),
        ("crate-c", "crate_c"),
    ] {
        let src = workspace
            .path()
            .join(format!("crates/{crate_name}/src/lib.rs"));
        workspace.write(
            &format!("target/debug/deps/lib{dep_stem}-0000000000000001.d"),
            format!(
                "target/debug/deps/lib{dep_stem}-0000000000000001.rlib: {}\n",
                src.display()
            )
            .as_bytes(),
        );
        workspace.write(
            &format!("target/debug/deps/{dep_stem}-0000000000000001.d"),
            format!(
                "target/debug/deps/{dep_stem}-0000000000000001: {}\n",
                src.display()
            )
            .as_bytes(),
        );
    }
}

fn verify_signed_t2(fx: &SignedLedgerFixture, head: &str, now: &str) -> String {
    let out = fx.workspace.xtask(&[
        "gate",
        "verify",
        "--records",
        fx.records.to_str().unwrap(),
        "--key",
        fx.key.to_str().unwrap(),
        "--form",
        "t2",
        "--head",
        head,
        "--now",
        now,
    ]);
    assert_eq!(
        out.code, 0,
        "xtask gate verify failed on {head}:\nstdout:{}\nstderr:{}",
        out.stdout, out.stderr
    );
    out.stdout
}

#[test]
fn split_non_rust_dag_preserves_signed_ledger_plan_record_verify_and_incremental_reuse() {
    let fx = setup_signed_ledger_workspace();

    let run1 = pre_merge_with_env(
        &fx.workspace,
        &fx.stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_T2_CHUNK_SIZE", "2"),
            ("GOODFETCH_GATE_CORES", "24"),
            ("GOODFETCH_GATE_MEMORY_HIGH_GB", "64"),
            ("GOODFETCH_GATE_RECORDS", fx.records.to_str().unwrap()),
            ("GOODFETCH_GATE_KEY", fx.key.to_str().unwrap()),
            ("CARGO", env!("CARGO")),
        ],
    );
    assert_eq!(
        run1.code,
        Some(0),
        "first T2 gate run failed:\nstdout:{}\nstderr:{}",
        run1.stdout,
        run1.stderr
    );
    for expected in [
        "test t2 --shuffled-all --vitest-only",
        "test t2 --shuffled-all --playwright-only",
        "test t2 --shuffled-all --pytest-only",
        "_docs-samples-check",
    ] {
        assert!(
            run1.calls.iter().any(|c| c == expected),
            "expected split non-Rust call `{expected}`: {:?}",
            run1.calls
        );
    }
    let _ = verify_signed_t2(&fx, &fx.head1, "1700000000");

    // Commit a Rust change touching only `crate-a`, supply Cargo dep-info, and
    // verify incremental reuse across a changed core budget (24c -> 12c).
    write_crate_dep_info(&fx.workspace);
    fx.workspace.write(
        "crates/crate-a/src/lib.rs",
        b"pub fn ok() -> bool { !false }\n",
    );
    fx.workspace.git(&["add", "crates/crate-a/src/lib.rs"]);
    fx.workspace.git(&[
        "commit",
        "--quiet",
        "--no-verify",
        "--message",
        "touch crate-a",
    ]);
    let head2 = fx.workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let run2 = pre_merge_with_env(
        &fx.workspace,
        &fx.stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_T2_CHUNK_SIZE", "2"),
            ("GOODFETCH_GATE_CORES", "12"),
            ("GOODFETCH_GATE_MEMORY_HIGH_GB", "45"),
            ("GOODFETCH_GATE_RECORDS", fx.records.to_str().unwrap()),
            ("GOODFETCH_GATE_KEY", fx.key.to_str().unwrap()),
            ("CARGO", env!("CARGO")),
            ("TEST_GATE_NOW", "1700000060"),
        ],
    );
    assert_eq!(
        run2.code,
        Some(0),
        "second incremental T2 gate run failed:\nstdout:{}\nstderr:{}",
        run2.stdout,
        run2.stderr
    );
    let plan2_text = std::fs::read_to_string(&fx.plan_dump).unwrap();
    assert!(
        plan2_text.contains(&format!("previous={}", fx.head1))
            && plan2_text.contains(&format!("head={head2}"))
            && plan2_text.contains("t2-suite.action=part"),
        "expected incremental part plan on head2:\n{plan2_text}"
    );
    let t2_members_line = plan2_text
        .lines()
        .find(|l| l.starts_with("t2-suite.members="))
        .expect("t2-suite.members line");
    assert!(
        t2_members_line.contains("crate-a")
            && !t2_members_line.contains("crate-b")
            && !t2_members_line.contains("crate-c"),
        "expected crate-b and crate-c to be incrementally reused while crate-a reruns: {t2_members_line}"
    );

    let verify2_out = verify_signed_t2(&fx, &head2, "1700000060");
    assert!(
        verify2_out.contains(&format!("origin\t{}", fx.head1)),
        "expected verify on head2 to attest reuse from head1:\n{verify2_out}"
    );
}

#[test]
fn real_just_gate_run_handles_docs_and_changed_without_empty_records_crash() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);

    // 1. Real `just _gate-run` with `[positional-arguments]` preserves empty arguments
    // and runs `xtask gate run` cleanly when `--records` is omitted for `docs`.
    let listing_path = workspace.path().join("docs.listing");
    let listing = std::process::Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["gate", "steps", "--form", "docs"])
        .output()
        .unwrap();
    assert!(listing.status.success());
    std::fs::write(&listing_path, &listing.stdout).unwrap();

    workspace.write(
        "justfile",
        format!("import '{}'\n", repo_root.join("justfile").display()).as_bytes(),
    );
    let real_just_bin = std::process::Command::new("which")
        .arg("just")
        .output()
        .unwrap();
    assert!(real_just_bin.status.success());
    let real_just_path = String::from_utf8_lossy(&real_just_bin.stdout)
        .trim()
        .to_owned();
    let out = workspace
        .command(&real_just_path)
        .args([
            "_gate-run",
            "--form",
            "docs",
            "--layer",
            "merge",
            "--listing-file",
            listing_path.to_str().unwrap(),
            "--budget-cores",
            "1",
            "--budget-memory-gib",
            "4",
            "--fail-fast",
            "true",
            "--t2-chunk-size",
            "8",
            "--min-free-gb",
            "0",
        ])
        .env("GOODFETCH_XTASK_BIN", env!("CARGO_BIN_EXE_xtask"))
        .env("GOODFETCH_GATE_ONLY", "dco")
        .env("PATH", format!("{}:/usr/bin:/bin", stand_in.display()))
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "real `just _gate-run` failed for docs:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. `ci/pre-merge.sh docs` and `ci/pre-merge.sh` (changed) both succeed cleanly.
    let docs_run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["docs"],
        &[("GOODFETCH_XTASK_BIN", env!("CARGO_BIN_EXE_xtask"))],
    );
    assert_eq!(docs_run.code, Some(0), "{}", docs_run.stderr);
    let changed_run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &[],
        &[("GOODFETCH_XTASK_BIN", env!("CARGO_BIN_EXE_xtask"))],
    );
    assert_eq!(changed_run.code, Some(0), "{}", changed_run.stderr);
}

#[test]
fn sigterm_with_direct_xtask_launch_releases_locks_and_restores_slot_job_budget() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let slot_run = workspace.path().join("slot-run");
    std::fs::create_dir_all(slot_run.join("slots/slot-1")).unwrap();
    std::fs::write(slot_run.join("slots/slot-1/owner"), "busy\n").unwrap();
    let budget_file = slot_run.join("job-budget-gate");
    std::fs::write(&budget_file, "16\n").unwrap();

    std::fs::write(stand_in.join("plan"), no_earlier_run(&workspace, "planned")).unwrap();
    std::fs::write(stand_in.join("hold"), "").unwrap();
    std::fs::write(stand_in.join("holding"), "test pre-merge --rust-only\n").unwrap();
    workspace.write(
        "runner-temp/goodfetch-os-services/env",
        format!("DBUS_SESSION_BUS_ADDRESS={BUS}\n").as_bytes(),
    );

    let mut suite = workspace
        .command(Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/pre-merge.sh"))
        .arg("all")
        .env("PATH", format!("{}:/usr/bin:/bin", stand_in.display()))
        .env("RUNNER_TEMP", workspace.path().join("runner-temp"))
        .env("GOODFETCH_GATE_RECORDS", "records")
        .env("GOODFETCH_GATE_CGROUP", "off")
        .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
        .env("GOODFETCH_GATE_SLOT_RUN_DIR", &slot_run)
        .env("GOODFETCH_XTASK_BIN", env!("CARGO_BIN_EXE_xtask"))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    until("held rust suite step", || {
        std::fs::read_to_string(stand_in.join("held")).is_ok_and(|calls| {
            calls
                .lines()
                .any(|line| line == "test pre-merge --rust-only")
        })
    });

    let sent = std::process::Command::new("kill")
        .args(["-TERM", &suite.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    let status = suite.wait().unwrap();
    assert_eq!(status.code(), Some(143));

    assert!(
        !workspace.path().join("target/gate-lock").exists(),
        "target/gate-lock must be released on SIGTERM"
    );
    assert_eq!(
        std::fs::read_to_string(&budget_file).unwrap(),
        "16\n",
        "job-budget-gate must be restored on SIGTERM"
    );
}

#[test]
fn sigterm_interrupting_chunked_t2_suite_after_chunk_one_does_not_record_t2_suite() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let plan = no_earlier_run(&workspace, "planned")
        .replace("members=-\n", "members=crate-a crate-b crate-c\n");
    std::fs::write(stand_in.join("plan"), plan).unwrap();
    std::fs::write(stand_in.join("hold"), "").unwrap();
    std::fs::write(stand_in.join("holding"), "test t2 crate-c\n").unwrap();
    workspace.write(
        "runner-temp/goodfetch-os-services/env",
        format!("DBUS_SESSION_BUS_ADDRESS={BUS}\n").as_bytes(),
    );

    let mut suite = workspace
        .command(Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/pre-merge.sh"))
        .arg("t2")
        .env("PATH", format!("{}:/usr/bin:/bin", stand_in.display()))
        .env("RUNNER_TEMP", workspace.path().join("runner-temp"))
        .env("GOODFETCH_GATE_RECORDS", "records")
        .env("GOODFETCH_GATE_CGROUP", "off")
        .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
        .env("GOODFETCH_GATE_T2_CHUNK_SIZE", "2")
        .env("GOODFETCH_XTASK_BIN", env!("CARGO_BIN_EXE_xtask"))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    until("chunk 2 held after chunk 1 passed", || {
        std::fs::read_to_string(stand_in.join("held"))
            .is_ok_and(|calls| calls.lines().any(|line| line == "test t2 crate-c"))
    });

    let sent = std::process::Command::new("kill")
        .args(["-TERM", &suite.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    let status = suite.wait().unwrap();
    assert_eq!(status.code(), Some(143));

    let calls = std::fs::read_to_string(stand_in.join("calls")).unwrap_or_default();
    assert!(
        calls.lines().any(|line| line == "test t2 crate-a crate-b"),
        "chunk 1 must have run before SIGTERM:\n{calls}"
    );
    assert!(
        !calls
            .lines()
            .any(|line| line.starts_with("_gate-record merge planned t2-suite ")),
        "interrupted chunked t2-suite must NOT be recorded:\n{calls}"
    );
}

#[test]
fn split_non_rust_dag_runs_for_small_prs_and_t3_and_extracts_docs_samples_when_missing() {
    // 1. Default t2_chunk_size=8 with 2 Rust crates still runs split non-Rust DAG
    // and runs `_docs-samples-extract` when manifest.json is missing.
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let plan =
        no_earlier_run(&workspace, "planned").replace("members=-\n", "members=crate-a crate-b\n");
    std::fs::write(stand_in.join("plan"), plan).unwrap();

    let run_small = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );
    assert_eq!(run_small.code, Some(0), "{}", run_small.stderr);
    for expected in [
        "_docs-samples-extract",
        "test t2 crate-a crate-b",
        "test t2 --shuffled-all --vitest-only",
        "test t2 --shuffled-all --playwright-only",
        "test t2 --shuffled-all --pytest-only",
        "_docs-samples-check",
    ] {
        assert!(
            run_small.calls.iter().any(|c| c == expected),
            "expected `{expected}` in small-PR T2 run: {:?}",
            run_small.calls
        );
    }

    // 2. When `target/docs-samples/manifest.json` already exists (e.g. from `lint`),
    // `_docs-samples-extract` is not re-run; and 0 Rust crates (`part` on website)
    // skips Rust chunks while still running the split non-Rust DAG.
    let workspace2 = Workspace::from_fixture("empty");
    workspace2.write("website/package.json", b"{}\n");
    workspace2.write("target/docs-samples/manifest.json", b"{\"samples\":[]}\n");
    let stand_in2 = stand_in_just(&workspace2);
    let part_plan = no_earlier_run(&workspace2, "planned").replace(
        "t2-suite.action=run\nt2-suite.members=-\n",
        "t2-suite.action=part\nt2-suite.members=website\n",
    );
    std::fs::write(stand_in2.join("plan"), part_plan).unwrap();

    let run_zero_rust = pre_merge_with_env(
        &workspace2,
        &stand_in2,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_FAIL_FAST", "0"),
        ],
    );
    assert_eq!(run_zero_rust.code, Some(0), "{}", run_zero_rust.stderr);
    assert!(
        !run_zero_rust
            .calls
            .iter()
            .any(|c| c == "_docs-samples-extract"),
        "_docs-samples-extract should not rerun when manifest.json already exists: {:?}",
        run_zero_rust.calls
    );
    assert!(
        !run_zero_rust.calls.iter().any(|c| c.starts_with("test t2 ")
            && !c.contains("--vitest-only")
            && !c.contains("--playwright-only")
            && !c.contains("--pytest-only")),
        "0-Rust-crate part run should not invoke Rust nextest batch: {:?}",
        run_zero_rust.calls
    );
    for expected in [
        "test t2 --vitest-only website",
        "test t2 --playwright-only website",
        "_docs-samples-check",
    ] {
        assert!(
            run_zero_rust.calls.iter().any(|c| c == expected),
            "expected `{expected}` in member-scoped 0-Rust T2 part run: {:?}",
            run_zero_rust.calls
        );
    }
    assert!(
        !run_zero_rust
            .calls
            .iter()
            .any(|c| c.contains("--pytest-only")),
        "TS-only T2 part run must not invoke pytest: {:?}",
        run_zero_rust.calls
    );
    assert!(
        !run_zero_rust
            .calls
            .iter()
            .any(|c| c.contains("--shuffled-all")),
        "member-scoped T2 part run must not pass --shuffled-all: {:?}",
        run_zero_rust.calls
    );
}

/// Leaf Rust-only `t2-suite.action=part` (`N7`, owner decision `P12`):
/// invokes ONLY the planned Rust crate and zero non-Rust runners.
#[test]
fn t2_leaf_rust_part_skips_all_non_rust_runners() {
    let workspace3 = Workspace::from_fixture("empty");
    workspace3.write("website/package.json", b"{}\n");
    workspace3.write("pypkg/pyproject.toml", b"[project]\nname = \"pypkg\"\n");
    workspace3.write("target/docs-samples/manifest.json", b"{\"samples\":[]}\n");
    let stand_in3 = stand_in_just(&workspace3);
    let rust_only_plan = plan(
        &workspace3,
        "earlier",
        "planned",
        "crate-leaf website pypkg",
        "-",
        &[("t2-suite", "part", "crate-leaf", "only crate-leaf changed")],
    );
    std::fs::write(stand_in3.join("plan"), rust_only_plan).unwrap();

    let run_rust_only = pre_merge_with_env(
        &workspace3,
        &stand_in3,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );
    assert_eq!(run_rust_only.code, Some(0), "{}", run_rust_only.stderr);
    assert!(
        run_rust_only
            .calls
            .iter()
            .any(|c| c == "test t2 crate-leaf"),
        "expected leaf Rust crate to run: {:?}",
        run_rust_only.calls
    );
    for forbidden in [
        "--vitest-only",
        "--playwright-only",
        "--pytest-only",
        "--shuffled-all",
        "_test-tools",
    ] {
        assert!(
            !run_rust_only.calls.iter().any(|c| c.contains(forbidden)),
            "leaf Rust-only T2 part must not invoke `{forbidden}`: {:?}",
            run_rust_only.calls
        );
    }
}

#[test]
fn xtask_gate_host_check_cli_matches_shell_fallback_and_gate_host_delegation_branch() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let xtask_bin = env!("CARGO_BIN_EXE_xtask");

    let strip_budget_env = |cmd: &mut std::process::Command| {
        for key in [
            "GOODFETCH_GATE_IN_CGROUP",
            "GOODFETCH_GATE_CORES",
            "GOODFETCH_GATE_CPUS",
            "GOODFETCH_GATE_MEMORY_HIGH_GB",
            "GOODFETCH_GATE_CO_TENANT_CORES",
            "GOODFETCH_GATE_RESERVE_PCT",
            "GOODFETCH_GATE_FLOOR_PCT",
            "GOODFETCH_GATE_CEILING_PCT",
            "GOODFETCH_GATE_CO_TENANT_SLOT_PCT",
            "GATE_CGROUP_ROOT",
            "GATE_PROC_CGROUP",
        ] {
            cmd.env_remove(key);
        }
        for (key, _) in std::env::vars() {
            if key.starts_with("GOODFETCH_GATE_RUNTIME_LAUNCHER_") {
                cmd.env_remove(&key);
            }
        }
    };

    // 1. Direct CLI invocation `xtask gate host-check --lock-held` matches shell fallback.
    let mut cli_cmd = std::process::Command::new(xtask_bin);
    strip_budget_env(&mut cli_cmd);
    let cli_out = cli_cmd
        .args([
            "gate",
            "host-check",
            "--lock-held",
            "--profile",
            "standard",
            "--co-tenant-slots",
            "0",
        ])
        .current_dir(&repo_root)
        .output()
        .unwrap();
    assert!(
        cli_out.status.success(),
        "xtask gate host-check failed:\n{}",
        String::from_utf8_lossy(&cli_out.stderr)
    );
    let cli_kv = String::from_utf8_lossy(&cli_out.stdout);

    let shell_probe = format!(
        r#"set -euo pipefail
source '{}'
gate_compute_budget standard
printf 'allocated_cpus=%s\nallowed_cpus=%s\nmemory_high_gib=%s\nnextest_test_threads=%s\ncargo_build_jobs=%s\nslot_job_budget=%s\n' \
  "$gate_cores" "$gate_cpus" "$gate_memory_high_gb" "$NEXTEST_TEST_THREADS" "$CARGO_BUILD_JOBS" "$gate_slot_job_budget"
"#,
        repo_root.join("ci/gate-host.sh").display()
    );
    let mut fallback_cmd = std::process::Command::new("bash");
    strip_budget_env(&mut fallback_cmd);
    let fallback_out = fallback_cmd
        .args(["-c", &shell_probe])
        .current_dir(&repo_root)
        .env("GOODFETCH_GATE_HOST_SHELL_ONLY", "1")
        .env("GOODFETCH_GATE_CO_TENANT_SLOTS", "0")
        .output()
        .unwrap();
    assert!(
        fallback_out.status.success(),
        "shell fallback failed:\n{}",
        String::from_utf8_lossy(&fallback_out.stderr)
    );
    let fallback_kv = String::from_utf8_lossy(&fallback_out.stdout);
    for line in fallback_kv.lines() {
        assert!(
            cli_kv.lines().any(|cli_line| cli_line == line),
            "CLI host-check output missing `{line}`:\nCLI:\n{cli_kv}\nShell:\n{fallback_kv}"
        );
    }

    // 2. Delegation branch in `ci/gate-host.sh` with `GOODFETCH_XTASK_BIN` (no SHELL_ONLY).
    let mut delegated_cmd = std::process::Command::new("bash");
    strip_budget_env(&mut delegated_cmd);
    let delegated_out = delegated_cmd
        .args(["-c", &shell_probe])
        .current_dir(&repo_root)
        .env("GOODFETCH_XTASK_BIN", xtask_bin)
        .env_remove("GOODFETCH_GATE_HOST_SHELL_ONLY")
        .env("GOODFETCH_GATE_CO_TENANT_SLOTS", "0")
        .output()
        .unwrap();
    assert!(
        delegated_out.status.success(),
        "delegated gate-host.sh failed:\n{}",
        String::from_utf8_lossy(&delegated_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&delegated_out.stdout),
        fallback_kv,
        "gate-host.sh xtask delegation branch must match shell fallback exactly"
    );
}

#[test]
fn chunked_suite_hoists_tools_quarantine_and_runs_doctests_and_unreferenced_once() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let members = "crate-a crate-b crate-c";
    let part_plan = plan(
        &workspace,
        "earlier",
        "planned",
        members,
        "-",
        &[("pre-merge", "part", members, "members to rerun")],
    );
    std::fs::write(stand_in.join("plan"), part_plan).unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["all"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_T2_CHUNK_SIZE", "2"),
        ],
    );
    assert_eq!(
        run.code,
        Some(0),
        "stdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );

    let tools_pos = run.calls.iter().position(|c| c == "_test-tools");
    let quarantine_pos = run.calls.iter().position(|c| c == "_quarantine-exclude");
    let chunk1_pos = run
        .calls
        .iter()
        .position(|c| c == "test pre-merge crate-a crate-b");
    let chunk2_pos = run.calls.iter().position(|c| c == "test pre-merge crate-c");
    let doctests_pos = run
        .calls
        .iter()
        .position(|c| c == "_test-doctests crate-a crate-b crate-c");
    let unref_pos = run.calls.iter().position(|c| {
        c.starts_with("_test-unreferenced-snapshots ") && c.ends_with(" crate-a crate-b crate-c")
    });

    assert_eq!(
        run.calls
            .iter()
            .filter(|c| c.as_str() == "_test-tools")
            .count(),
        1,
        "_test-tools must run exactly once: {:?}",
        run.calls
    );
    assert_eq!(
        run.calls
            .iter()
            .filter(|c| c.as_str() == "_quarantine-exclude")
            .count(),
        1,
        "_quarantine-exclude must run exactly once: {:?}",
        run.calls
    );
    assert!(
        tools_pos < chunk1_pos && quarantine_pos < chunk1_pos,
        "hoisted setup must precede chunk 1: {:?}",
        run.calls
    );
    assert!(
        chunk2_pos < doctests_pos && doctests_pos < unref_pos,
        "doctests and unreferenced snapshot judgment must run once after all chunks: {:?}",
        run.calls
    );
}

#[test]
fn chunked_suite_fails_closed_on_planted_doctest_failure() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let members = "crate-a crate-b crate-c";
    let part_plan = plan(
        &workspace,
        "earlier",
        "planned",
        members,
        "-",
        &[("t2-suite", "part", members, "members to rerun")],
    );
    std::fs::write(stand_in.join("plan"), part_plan).unwrap();
    std::fs::write(
        stand_in.join("statuses"),
        "_test-doctests crate-a crate-b crate-c=101\n",
    )
    .unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_T2_CHUNK_SIZE", "2"),
        ],
    );
    assert_eq!(
        run.code,
        Some(101),
        "planted doctest failure must turn the gate red:\nstdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.gate
            .iter()
            .any(|g| g == "_gate-record merge planned t2-suite fail"),
        "planted doctest failure must record t2-suite fail with no partial green JUnit: {:?}",
        run.gate
    );
}

#[test]
fn chunked_suite_compile_error_marks_every_planned_crate_red() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let members = "crate-green crate-compile-err crate-unrun";
    let part_plan = plan(
        &workspace,
        "earlier",
        "planned",
        members,
        "-",
        &[("t2-suite", "part", members, "members to rerun")],
    );
    std::fs::write(stand_in.join("plan"), part_plan).unwrap();

    let chunk_just = stand_in.join("just");
    let base_script = std::fs::read_to_string(&chunk_just).unwrap();
    let hook = r#"
if [ "$1" = test ] && [ "$2" = t2 ] && [ "$3" != --shuffled-all ]; then
  member="$3"
  mkdir -p target/nextest/t2
  case "$member" in
    crate-green)
      printf '<?xml version="1.0" encoding="UTF-8"?><testsuites tests="1" failures="0"><testsuite name="crate-green::it" tests="1" failures="0"><testcase classname="crate-green::it" name="ok"/></testsuite></testsuites>\n' >target/nextest/t2/junit.xml
      exit 0
      ;;
    crate-compile-err)
      exit 101
      ;;
  esac
fi
"#;
    let patched = base_script.replacen(
        "if [ \"$1\" = _gate-steps ]; then",
        &format!("{hook}\nif [ \"$1\" = _gate-steps ]; then"),
        1,
    );
    std::fs::write(&chunk_just, patched).unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_T2_CHUNK_SIZE", "1"),
        ],
    );
    assert_eq!(run.code, Some(101), "{}", run.stderr);
    assert!(
        !run.calls.iter().any(|c| c == "test t2 crate-unrun"),
        "compile error must halt remaining chunks: {:?}",
        run.calls
    );
    assert!(
        run.gate
            .iter()
            .any(|g| g == "_gate-record merge planned t2-suite fail"),
        "compile error must fail closed with zero --junit evidence so every planned crate is marked red: {:?}",
        run.gate
    );
}

#[test]
fn pre_merge_passes_explicit_xtask_arg_and_ignores_ambient_env() {
    use std::os::unix::fs::PermissionsExt as _;

    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    let xtask_calls = stand_in.join("explicit-xtask-calls");
    let explicit_xtask = stand_in.join("gated-xtask");
    let real_xtask = env!("CARGO_BIN_EXE_xtask");
    std::fs::write(
        &explicit_xtask,
        format!(
            "#!/bin/sh\necho \"$*\" >>\"{}\"\n\
             if [ \"$1\" = gate ] && [ \"$2\" = host-check ]; then\n\
               printf 'allocated_cpus=4\\nallowed_cpus=0-3\\nmemory_high_gib=8\\nnextest_test_threads=4\\ncargo_build_jobs=4\\n'\n\
             elif [ \"$1\" = gate ] && [ \"$2\" = run ]; then\n\
               exec \"{real_xtask}\" \"$@\"\n\
             fi\n",
            xtask_calls.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&explicit_xtask, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Update stand-in `just` to unwrap leading `xtask_bin=...` before dispatching `_gate-steps`.
    let just_path = stand_in.join("just");
    let just_script = std::fs::read_to_string(&just_path).unwrap();
    let unwrap = "echo \"$*\" >>";
    let patched = just_script.replacen(
        "if [ \"$1\" = _gate-steps ]; then",
        "case \"$1\" in xtask_bin=*) shift ;; esac\nif [ \"$1\" = _gate-steps ]; then",
        1,
    );
    assert!(patched.contains(unwrap));
    std::fs::write(&just_path, patched).unwrap();

    let ambient_stale = stand_in.join("ambient-stale-xtask");
    let ambient_log = stand_in.join("ambient-stale.log");
    std::fs::write(
        &ambient_stale,
        format!(
            "#!/bin/sh\necho \"$*\" >>\"{}\"\nexit 0\n",
            ambient_log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ambient_stale, std::fs::Permissions::from_mode(0o755)).unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["--xtask", explicit_xtask.to_str().unwrap(), "docs"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_XTASK_BIN", ambient_stale.to_str().unwrap()),
        ],
    );
    assert_eq!(
        run.code,
        Some(0),
        "stdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    assert!(
        !ambient_log.exists(),
        "gate_compute_budget must ignore ambient GOODFETCH_XTASK_BIN"
    );
    let explicit_log = std::fs::read_to_string(&xtask_calls).unwrap_or_default();
    assert!(
        explicit_log.contains("gate host-check --lock-held"),
        "expected explicit xtask binary to run host-check, got:\n{explicit_log}"
    );
    let expected_prefix = format!("xtask_bin={} ", explicit_xtask.display());
    assert!(
        run.calls
            .iter()
            .any(|c| c.starts_with(&expected_prefix) && c.contains("lint-documents")),
        "expected pre-merge.sh to pass explicit xtask_bin= to downstream just calls: {:?}",
        run.calls
    );
}

fn write_cgroup_v2_fixture(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("cpu.stat"),
        "usage_usec 10000\nuser_usec 7000\nsystem_usec 3000\nnr_throttled 1\nthrottled_usec 50\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("cpu.pressure"),
        "some avg10=0.10 avg60=0.20 avg300=0.30 total=100\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=20\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("memory.pressure"),
        "some avg10=0.05 avg60=0.05 avg300=0.05 total=200\nfull avg10=0.01 avg60=0.01 avg300=0.01 total=40\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("io.pressure"),
        "some avg10=0.02 avg60=0.02 avg300=0.02 total=300\nfull avg10=0.01 avg60=0.01 avg300=0.01 total=60\n",
    )
    .unwrap();
    std::fs::write(dir.join("memory.current"), "10485760\n").unwrap();
    std::fs::write(dir.join("memory.peak"), "20971520\n").unwrap();
}

#[test]
fn step_boundary_cgroup_v2_sampling_emits_structured_counters_and_degrades_to_null_when_absent() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);

    let cgroup_dir = workspace.path().join("cgroup-fixture");
    write_cgroup_v2_fixture(&cgroup_dir);

    // Mutate the fixture cgroup counters during `dco` so before != after.
    let just_path = stand_in.join("just");
    let just_orig = std::fs::read_to_string(&just_path).unwrap();
    let mutate = format!(
        "if [ \"$1\" = dco ] && [ -d \"{cg}\" ]; then\n\
           printf 'usage_usec 16500\\nuser_usec 11500\\nsystem_usec 5000\\nnr_throttled 2\\nthrottled_usec 175\\n' >\"{cg}/cpu.stat\"\n\
           printf 'some avg10=0.20 avg60=0.20 avg300=0.30 total=145\\nfull avg10=0.05 avg60=0.00 avg300=0.00 total=32\\n' >\"{cg}/cpu.pressure\"\n\
           printf 'some avg10=0.10 avg60=0.05 avg300=0.05 total=260\\nfull avg10=0.02 avg60=0.01 avg300=0.01 total=55\\n' >\"{cg}/memory.pressure\"\n\
           printf 'some avg10=0.04 avg60=0.02 avg300=0.02 total=390\\nfull avg10=0.02 avg60=0.01 avg300=0.01 total=85\\n' >\"{cg}/io.pressure\"\n\
           printf '15728640\\n' >\"{cg}/memory.current\"\n\
           printf '31457280\\n' >\"{cg}/memory.peak\"\n\
         fi\n",
        cg = cgroup_dir.display(),
    );
    let patched = just_orig.replacen("#!/bin/sh\n", &format!("#!/bin/sh\n{mutate}"), 1);
    std::fs::write(&just_path, patched).unwrap();

    let timing_with_cg = workspace.path().join("timings-cg.tsv");
    let run_cg = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["docs"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            (
                "GOODFETCH_GATE_TIMING_FILE",
                timing_with_cg.to_str().unwrap(),
            ),
            ("GOODFETCH_GATE_CGROUP_DIR", cgroup_dir.to_str().unwrap()),
        ],
    );
    assert_eq!(run_cg.code, Some(0), "{}{}", run_cg.stdout, run_cg.stderr);

    let events = std::fs::read_to_string(&timing_with_cg).unwrap();
    let dco_line = events
        .lines()
        .find(|line| line.starts_with("step\tdco\t"))
        .unwrap_or_else(|| panic!("missing dco step line in:\n{events}"));
    let cols: Vec<&str> = dco_line.splitn(7, '\t').collect();
    assert_eq!(cols.len(), 7, "expected 7th cgroup column: {dco_line}");
    let cg: serde_json::Value = serde_json::from_str(cols[6])
        .unwrap_or_else(|e| panic!("invalid cgroup JSON in `{}`: {e}", cols[6]));
    assert_eq!(cg["cpu_usage_delta_usec"], 6500);
    assert_eq!(cg["cpu_user_delta_usec"], 4500);
    assert_eq!(cg["cpu_system_delta_usec"], 2000);
    assert_eq!(cg["cpu_throttled_delta_usec"], 125);
    assert_eq!(cg["cpu_pressure_some_delta_usec"], 45);
    assert_eq!(cg["cpu_pressure_full_delta_usec"], 12);
    assert_eq!(cg["memory_pressure_some_delta_usec"], 60);
    assert_eq!(cg["memory_pressure_full_delta_usec"], 15);
    assert_eq!(cg["io_pressure_some_delta_usec"], 90);
    assert_eq!(cg["io_pressure_full_delta_usec"], 25);
    assert_eq!(cg["memory_peak_bytes"], 31_457_280);
    assert_eq!(cg["before"]["memory_current_bytes"], 10_485_760);
    assert_eq!(cg["after"]["memory_current_bytes"], 15_728_640);

    // Absent cgroup directory degrades cleanly to `null` with zero warning noise.
    let missing_cg = workspace.path().join("no-such-cgroup");
    let timing_absent = workspace.path().join("timings-absent.tsv");
    let run_absent = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["docs"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            (
                "GOODFETCH_GATE_TIMING_FILE",
                timing_absent.to_str().unwrap(),
            ),
            ("GOODFETCH_GATE_CGROUP_DIR", missing_cg.to_str().unwrap()),
        ],
    );
    assert_eq!(
        run_absent.code,
        Some(0),
        "{}{}",
        run_absent.stdout,
        run_absent.stderr
    );
    assert!(
        !run_absent.stderr.to_lowercase().contains("cgroup"),
        "absent cgroup must not emit warning noise: {}",
        run_absent.stderr
    );
    let absent_events = std::fs::read_to_string(&timing_absent).unwrap();
    let absent_dco = absent_events
        .lines()
        .find(|line| line.starts_with("step\tdco\t"))
        .unwrap_or_else(|| panic!("missing dco step line in:\n{absent_events}"));
    let absent_cols: Vec<&str> = absent_dco.splitn(7, '\t').collect();
    assert_eq!(
        absent_cols.len(),
        7,
        "expected 7th null column: {absent_dco}"
    );
    assert_eq!(absent_cols[6], "null");
}

#[test]
fn missing_evidence_manifest_fails_test_producing_step_red() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);
    std::fs::write(stand_in.join("plan"), no_earlier_run(&workspace, "planned")).unwrap();
    std::fs::write(
        stand_in.join("omit-manifest"),
        "journeys --smoke --junit target/smoke-junit\n",
    )
    .unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );

    assert_ne!(
        run.code,
        Some(0),
        "test-producing step without manifest.json must fail red:\nstdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr
            .contains("finished without a valid evidence manifest"),
        "expected missing-manifest error:\n{}",
        run.stderr
    );
    assert!(
        run.gate
            .contains(&"_gate-record merge planned smoke-journeys fail".to_owned()),
        "expected smoke-journeys recorded fail: {:?}",
        run.gate
    );
}

#[test]
fn immutable_evidence_folders_preserve_non_rust_junit_across_smoke_journeys_for_local_ingest() {
    let workspace = Workspace::from_fixture("empty");
    workspace.git(&["init", "--quiet"]);
    workspace.write("README.md", b"# fixture\n");
    workspace.write("website/package.json", b"{}\n");
    workspace.write("pypkg/pyproject.toml", b"[project]\nname = \"pypkg\"\n");
    workspace.git(&["add", "--all"]);
    workspace.git(&["commit", "--quiet", "--no-verify", "-m", "fixture"]);

    let stand_in = stand_in_just(&workspace);
    let store_dir = workspace.path().join("local-results-store");
    std::fs::write(
        stand_in.join("real-ingest"),
        format!("{}\n", store_dir.display()),
    )
    .unwrap();
    let part_plan = plan(
        &workspace,
        "earlier",
        "planned",
        "crate-a crate-b website pypkg",
        "-",
        &[(
            "t2-suite",
            "part",
            "crate-a crate-b website pypkg",
            "members to rerun",
        )],
    );
    std::fs::write(stand_in.join("plan"), part_plan).unwrap();

    // Hook stand-in just so chunk-1 writes nextest XML, non-rust writes Vitest +
    // Playwright + pytest XMLs, and smoke-journeys wipes `target/junit/*.xml`
    // (reproducing the historical bug!) while writing its own smoke nextest XML.
    let just_path = stand_in.join("just");
    let orig = std::fs::read_to_string(&just_path).unwrap();
    let hook = r#"
if [ "$1" = test ] && [ "$2" = t2 ] && [ "$3" = crate-a ]; then
  mkdir -p target/nextest/t2
  printf '<testsuites><testsuite name="crate-a::it"><testcase name="rust_ok" time="0.1"/></testsuite></testsuites>\n' >target/nextest/t2/junit.xml
elif [ "$1" = test ] && [ "$2" = t2 ] && [ "$3" = --vitest-only ]; then
  mkdir -p target/junit
  printf '<testsuites><testsuite name="sdks/ts"><testcase classname="a.test.ts" name="vitest_ok" time="0.1"/></testsuite></testsuites>\n' >target/junit/vitest.xml
elif [ "$1" = test ] && [ "$2" = t2 ] && [ "$3" = --playwright-only ]; then
  mkdir -p target/junit
  printf '<testsuites><testsuite name="docs/e2e"><testcase classname="docs.spec.ts" name="pw_ok" time="0.2"/></testsuite></testsuites>\n' >target/junit/playwright.xml
elif [ "$1" = test ] && [ "$2" = t2 ] && [ "$3" = --pytest-only ]; then
  mkdir -p target/junit
  printf '<testsuites><testsuite name="pytest"><testcase classname="tests.test_py" name="pytest_ok" time="0.1"/></testsuite></testsuites>\n' >target/junit/pytest.xml
elif [ "$1" = journeys ]; then
  rm -f target/junit/*.xml
  mkdir -p target/smoke-junit
  printf '<testsuites><testsuite name="journeys::smoke"><testcase name="smoke_ok" time="0.1"/></testsuite></testsuites>\n' >target/smoke-junit/nextest.xml
fi
"#;
    let patched = orig.replacen("#!/bin/sh\n", &format!("#!/bin/sh\n{hook}\n"), 1);
    std::fs::write(&just_path, patched).unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_T2_CHUNK_SIZE", "1"),
        ],
    );
    assert_eq!(
        run.code,
        Some(0),
        "stdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );

    // Every invocation has its own distinct immutable evidence folder + manifest.
    let ev_dirs: Vec<PathBuf> = std::fs::read_dir(workspace.path().join("target/gate-evidence"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|p| p.join("manifest.json").is_file())
        .collect();
    assert!(
        ev_dirs.len() >= 4,
        "expected distinct evidence dirs for chunks + non-rust + smoke: {ev_dirs:?}"
    );

    let index_text = std::fs::read_to_string(store_dir.join("index.jsonl"))
        .expect("local results index.jsonl must exist");
    for expected in ["rust_ok", "vitest_ok", "pw_ok", "pytest_ok", "smoke_ok"] {
        assert!(
            index_text.contains(expected),
            "expected `{expected}` persisted in local results index:\n{index_text}"
        );
    }
}

fn init_clean_git_fixture(workspace: &Workspace) {
    workspace.git(&["init", "--quiet"]);
    workspace.write(
        ".gitignore",
        b"/stand-in/\n/target/\n/records/\n/runner-temp/\n",
    );
    workspace.write("README.md", b"# clean fixture\n");
    workspace.git(&["add", "--all"]);
    workspace.git(&["commit", "--quiet", "--no-verify", "-m", "clean fixture"]);
}

#[test]
fn step_that_dirties_worktree_fails_immediately_names_files_and_does_not_record_green() {
    let workspace = Workspace::from_fixture("empty");
    init_clean_git_fixture(&workspace);
    let stand_in = stand_in_just(&workspace);
    // Reuse all other Stage 2 (`Stage::QuickAndLint`) siblings in `Form::Quick`
    // so `lint` runs strictly alone in Stage 2 (leaving only downstream `quick`
    // skipped after the dirty halt) and its dirty worktree cannot race any
    // sibling's `_gate-record` call (`R-7`, #4529).
    let dirty_plan = plan(
        &workspace,
        "earlier",
        "planned",
        "-",
        "-",
        &[
            ("cross-compile", "reuse", "-", "green earlier"),
            ("counts-fast", "reuse", "-", "green earlier"),
            ("journeys-tasks", "reuse", "-", "green earlier"),
            ("codegen-tests", "reuse", "-", "green earlier"),
            ("docs-site-build", "reuse", "-", "green earlier"),
            ("docs-site-links", "reuse", "-", "green earlier"),
        ],
    );
    std::fs::write(stand_in.join("plan"), dirty_plan).unwrap();

    let just_path = stand_in.join("just");
    let orig = std::fs::read_to_string(&just_path).unwrap();
    let hook = r#"
if [ "$1" = lint ]; then
  echo "dirty edit" >>README.md
  echo "untracked" >stray-artifact.tmp
fi
"#;
    let dirty_record_hook = r#"if [ "$1" = _gate-record ] && [ -n "$(git status --porcelain --untracked-files=all 2>/dev/null || true)" ]; then
  echo "error: refusing to record on dirty worktree" >&2
  exit 1
fi
"#;
    let patched = orig
        .replacen("#!/bin/sh\n", &format!("#!/bin/sh\n{hook}\n"), 1)
        .replacen(
            "if [ \"$1\" = _gate-steps ]; then",
            &format!("{dirty_record_hook}if [ \"$1\" = _gate-steps ]; then"),
            1,
        );
    std::fs::write(&just_path, patched).unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["quick"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );

    assert_ne!(
        run.code,
        Some(0),
        "step that dirtied worktree must fail red:\nstdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr.contains("lint")
            && run.stderr.contains("README.md")
            && run.stderr.contains("stray-artifact.tmp"),
        "stderr must name offending step and dirty files:\n{}",
        run.stderr
    );
    assert!(
        run.stderr
            .contains("error: the gate is red: 1 step failed (worktree dirtied by lint)"),
        "conclude summary must still run even when _gate-record exits 1 on dirty tree:\nstdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.gate
            .contains(&"_gate-record merge planned lint fail".to_owned())
            && !run
                .gate
                .contains(&"_gate-record merge planned lint pass".to_owned()),
        "dirty step must record fail, never pass: {:?}",
        run.gate
    );
    assert!(
        !run.calls.iter().any(|c| c.starts_with("_suite quick")),
        "downstream steps must not run after dirty worktree: {:?}",
        run.calls
    );
}

#[test]
fn chunk_that_dirties_worktree_fails_immediately_without_running_subsequent_chunks() {
    let workspace = Workspace::from_fixture("empty");
    init_clean_git_fixture(&workspace);
    let stand_in = stand_in_just(&workspace);
    let part_plan = plan(
        &workspace,
        "earlier",
        "planned",
        "crate-a crate-b crate-c",
        "-",
        &[(
            "t2-suite",
            "part",
            "crate-a crate-b crate-c",
            "members to rerun",
        )],
    );
    std::fs::write(stand_in.join("plan"), part_plan).unwrap();

    let just_path = stand_in.join("just");
    let orig = std::fs::read_to_string(&just_path).unwrap();
    let hook = r#"
if [ "$1" = test ] && [ "$2" = t2 ] && [ "$3" = crate-a ]; then
  echo "leaked" >leaked-by-chunk.txt
fi
"#;
    let patched = orig.replacen("#!/bin/sh\n", &format!("#!/bin/sh\n{hook}\n"), 1);
    std::fs::write(&just_path, patched).unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_T2_CHUNK_SIZE", "1"),
        ],
    );

    assert_ne!(
        run.code,
        Some(0),
        "chunk that dirtied worktree must fail red:\nstdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr.contains("t2-suite chunk-1") && run.stderr.contains("leaked-by-chunk.txt"),
        "stderr must name offending chunk and dirty file:\n{}",
        run.stderr
    );
    assert!(
        !run.calls.iter().any(|c| c.contains("crate-b")
            || c.contains("crate-c")
            || c.contains("--non-rust-only")),
        "subsequent chunks must not run on dirty tree: {:?}",
        run.calls
    );
    assert!(
        !run.gate
            .contains(&"_gate-record merge planned t2-suite pass".to_owned()),
        "dirty chunk must not record t2-suite green: {:?}",
        run.gate
    );
}

#[test]
fn observe_t2_does_not_turn_missing_manifest_green_in_chunked_t2_suite() {
    let workspace = Workspace::from_fixture("empty");
    init_clean_git_fixture(&workspace);
    let stand_in = stand_in_just(&workspace);
    let part_plan = plan(
        &workspace,
        "earlier",
        "planned",
        "crate-a crate-b",
        "-",
        &[("t2-suite", "part", "crate-a crate-b", "members to rerun")],
    );
    std::fs::write(stand_in.join("plan"), part_plan).unwrap();

    let just_path = stand_in.join("just");
    let orig = std::fs::read_to_string(&just_path).unwrap();
    // Simulate a missing manifest on chunk-1 and a circuit-breaker trip while --observe-t2 is active.
    let hook = r#"
if [ "$1" = _gate-validate-evidence ]; then
  echo "error: missing evidence manifest in $2" >&2
  exit 1
fi
if [ "$1" = _gate-circuit-breaker ]; then
  exit 1
fi
"#;
    let patched = orig.replacen(
        "if [ \"$1\" = _gate-steps ]; then",
        &format!("{hook}if [ \"$1\" = _gate-steps ]; then"),
        1,
    );
    std::fs::write(&just_path, patched).unwrap();

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_T2_CHUNK_SIZE", "1"),
            ("GOODFETCH_OBSERVE_T2", "1"),
        ],
    );

    assert_ne!(
        run.code,
        Some(0),
        "missing evidence manifest must stay red even under --observe-t2:\nstdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    assert!(
        !run.gate
            .contains(&"_gate-record merge planned t2-suite pass".to_owned()),
        "missing manifest must never record t2-suite pass under --observe-t2: {:?}",
        run.gate
    );
}

fn write_inventory_fixture_listings() -> tempfile::TempDir {
    let listings_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        listings_dir.path().join("nextest.json"),
        r#"{
          "rust-suites": {
            "crate-alpha::it": {
              "package-name": "crate-alpha",
              "kind": "test",
              "binary-name": "it",
              "testcases": { "ok_one": {}, "ok_two": {} }
            },
            "crate-silent::it": {
              "package-name": "crate-silent",
              "kind": "test",
              "binary-name": "it",
              "testcases": { "never_ran": {} }
            }
          }
        }"#,
    )
    .unwrap();
    listings_dir
}

fn run_inventory_fixture_gate(
    listings_str: &str,
    members: &str,
    observe_t2: bool,
    hook: &str,
) -> (Workspace, Run) {
    let ws = Workspace::from_fixture("empty");
    ws.write("ci/known-failures.toml", b"");
    let standin = stand_in_just(&ws);
    let part_plan = plan(
        &ws,
        "earlier",
        "planned",
        members,
        "-",
        &[("t2-suite", "part", members, "members to rerun")],
    );
    std::fs::write(standin.join("plan"), &part_plan).unwrap();
    std::fs::write(standin.join("inventory-listings"), listings_str).unwrap();
    let just = standin.join("just");
    let orig = std::fs::read_to_string(&just).unwrap();
    std::fs::write(
        &just,
        orig.replacen("#!/bin/sh\n", &format!("#!/bin/sh\n{hook}\n"), 1),
    )
    .unwrap();
    let mut env = vec![
        ("GOODFETCH_GATE_CGROUP", "off"),
        ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ("GOODFETCH_GATE_T2_CHUNK_SIZE", "0"),
    ];
    if observe_t2 {
        env.push(("GOODFETCH_OBSERVE_T2", "1"));
    }
    let run = pre_merge_with_env(&ws, &standin, &["t2"], &env);
    (ws, run)
}

/// Active test inventory guard (`E6`, #4308): a planned unit whose runner exits
/// `0` while producing zero observed JUnit test cases fails closed with an
/// explicit inventory diagnostic in BOTH strict `T2` and `--observe-t2` (never
/// waivable, never recorded `pass` or `waived`).
#[test]
fn active_inventory_guard_fails_closed_on_zero_test_unit_in_strict_and_observe_t2() {
    let listings_dir = write_inventory_fixture_listings();
    let listings_str = listings_dir.path().to_str().unwrap();
    let members = "crate-alpha crate-silent crate-empty";
    let zero_test_hook = r#"
if [ "$1" = test ] && [ "$2" = t2 ]; then
  mkdir -p target/nextest/t2
  cat >target/nextest/t2/junit.xml <<'XML'
<testsuites tests="2"><testsuite name="crate-alpha::it"><testcase classname="crate-alpha::it" name="ok_one"/><testcase classname="crate-alpha::it" name="ok_two"/></testsuite></testsuites>
XML
fi
"#;
    for observe_t2 in [false, true] {
        let (ws, run) =
            run_inventory_fixture_gate(listings_str, members, observe_t2, zero_test_hook);
        assert_ne!(
            run.code,
            Some(0),
            "unexpected zero-test unit must fail closed (observe_t2={observe_t2}):\nstdout:{}\nstderr:{}",
            run.stdout,
            run.stderr
        );
        assert!(
            run.gate
                .contains(&"_gate-record merge planned t2-suite fail".to_owned()),
            "inventory fault must record fail (observe_t2={observe_t2}): {:?}",
            run.gate
        );
        assert!(
            !run.gate
                .iter()
                .any(|c| c.contains("t2-suite pass") || c.contains("t2-suite waived")),
            "inventory fault must never record pass or waived (observe_t2={observe_t2}): {:?}",
            run.gate
        );
        assert!(
            run.stderr.contains(
                "error[inventory] step=t2-suite runner=nextest member=crate-silent expected=1 observed=0 status=zero-tests-executed missing=[crate-silent::it never_ran]"
            ),
            "expected explicit zero-test inventory diagnostic (observe_t2={observe_t2}):\n{}",
            run.stderr
        );
        assert!(
            run.stderr.contains("error[inventory-fault]"),
            "expected ratchet inventory-fault classification (observe_t2={observe_t2}):\n{}",
            run.stderr
        );
        assert!(
            !run.stderr.contains("member=crate-empty"),
            "legitimate zero-test unit crate-empty must NOT be flagged:\n{}",
            run.stderr
        );
        let summary_path = ws
            .path()
            .join("target/gate-evidence/t2-suite-inventory.json");
        let summary_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&summary_path).unwrap()).unwrap();
        assert_eq!(summary_json["zero_tests_count"], 1, "{summary_json}");
        assert_eq!(summary_json["ok_count"], 2, "{summary_json}");
    }
}

/// Regression for K1: when `smoke-journeys` is reused so `t2-suite` is the sole
/// failing step and its runner exits `0` while failing the active inventory
/// guard, `ci/pre-merge.sh` must exit `1` (never `0` false green).
#[test]
fn active_inventory_guard_exits_nonzero_when_smoke_journeys_is_reused() {
    let listings_dir = write_inventory_fixture_listings();
    let listings_str = listings_dir.path().to_str().unwrap();
    let members = "crate-alpha crate-silent crate-empty";
    let zero_test_hook = r#"
if [ "$1" = test ] && [ "$2" = t2 ]; then
  mkdir -p target/nextest/t2
  cat >target/nextest/t2/junit.xml <<'XML'
<testsuites tests="2"><testsuite name="crate-alpha::it"><testcase classname="crate-alpha::it" name="ok_one"/><testcase classname="crate-alpha::it" name="ok_two"/></testsuite></testsuites>
XML
fi
"#;
    for observe_t2 in [false, true] {
        let ws = Workspace::from_fixture("empty");
        ws.write("ci/known-failures.toml", b"");
        let standin = stand_in_just(&ws);
        let part_plan = plan(
            &ws,
            "earlier",
            "planned",
            members,
            "-",
            &[
                ("t2-suite", "part", members, "members to rerun"),
                ("smoke-journeys", "reuse", "-", "reused"),
            ],
        );
        std::fs::write(standin.join("plan"), &part_plan).unwrap();
        std::fs::write(standin.join("inventory-listings"), listings_str).unwrap();
        let just = standin.join("just");
        let orig = std::fs::read_to_string(&just).unwrap();
        std::fs::write(
            &just,
            orig.replacen("#!/bin/sh\n", &format!("#!/bin/sh\n{zero_test_hook}\n"), 1),
        )
        .unwrap();
        let mut env = vec![
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_T2_CHUNK_SIZE", "0"),
        ];
        if observe_t2 {
            env.push(("GOODFETCH_OBSERVE_T2", "1"));
        }
        let run = pre_merge_with_env(&ws, &standin, &["t2"], &env);
        assert_eq!(
            run.code,
            Some(1),
            "sole failing 0-exit t2-suite must exit 1 (observe_t2={observe_t2}):\nstdout:{}\nstderr:{}",
            run.stdout,
            run.stderr
        );
        assert!(
            run.stderr.contains("t2-suite: exit status 1"),
            "expected normalized exit status 1 in stderr (observe_t2={observe_t2}):\n{}",
            run.stderr
        );
    }
}

/// Regression for K1 (chunked): when a chunked `t2-suite` runner exits `0` but
/// leaves `target/non-junit-failure.txt` so `evaluate_t2_ratchet` fails the
/// chunk, the gate must exit non-zero (never `0`).
#[test]
fn chunked_t2_suite_exits_nonzero_when_zero_exit_chunk_leaves_non_junit_failure() {
    let ws = Workspace::from_fixture("empty");
    ws.write("ci/known-failures.toml", b"");
    let standin = stand_in_just(&ws);
    let members = "crate-alpha crate-beta";
    let part_plan = plan(
        &ws,
        "earlier",
        "planned",
        members,
        "-",
        &[
            ("t2-suite", "part", members, "members to rerun"),
            ("smoke-journeys", "reuse", "-", "reused"),
        ],
    );
    std::fs::write(standin.join("plan"), &part_plan).unwrap();
    let hook = r#"
if [ "$1" = test ] && [ "$2" = t2 ]; then
  mkdir -p target/nextest/t2
  printf '<testsuites tests="1"><testsuite name="crate-alpha::it"><testcase classname="crate-alpha::it" name="ok"/></testsuite></testsuites>' >target/nextest/t2/junit.xml
  printf 'non-junit-fault:1\n' >target/non-junit-failure.txt
  exit 0
fi
"#;
    let just = standin.join("just");
    let orig = std::fs::read_to_string(&just).unwrap();
    std::fs::write(
        &just,
        orig.replacen("#!/bin/sh\n", &format!("#!/bin/sh\n{hook}\n"), 1),
    )
    .unwrap();
    let run = pre_merge_with_env(
        &ws,
        &standin,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_T2_CHUNK_SIZE", "1"),
        ],
    );
    assert_ne!(
        run.code,
        Some(0),
        "0-exit chunk with non-junit failure must exit non-zero:\nstdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr.contains("t2-suite: exit status 1"),
        "expected normalized exit status 1 in stderr:\n{}",
        run.stderr
    );
}

/// Active test inventory guard (`E6`, #4308): a planted listing-to-JUnit
/// mismatch (dropped listed test) fails closed naming runner, member, and
/// missing ID even under `--observe-t2`, while a complete run with a legitimate
/// zero-expected planned unit passes cleanly.
#[test]
fn active_inventory_guard_fails_on_dropped_test_and_allows_legitimate_zero_expected() {
    let listings_dir = write_inventory_fixture_listings();
    let listings_str = listings_dir.path().to_str().unwrap();
    let members = "crate-alpha crate-silent crate-empty";

    let dropped_test_hook = r#"
if [ "$1" = test ] && [ "$2" = t2 ]; then
  mkdir -p target/nextest/t2
  cat >target/nextest/t2/junit.xml <<'XML'
<testsuites tests="2"><testsuite name="crate-alpha::it"><testcase classname="crate-alpha::it" name="ok_one"/></testsuite><testsuite name="crate-silent::it"><testcase classname="crate-silent::it" name="never_ran"/></testsuite></testsuites>
XML
fi
"#;
    let (_mismatch_ws, mismatch_run) =
        run_inventory_fixture_gate(listings_str, members, true, dropped_test_hook);
    assert_ne!(
        mismatch_run.code,
        Some(0),
        "dropped listed test must fail closed even under --observe-t2:\nstdout:{}\nstderr:{}",
        mismatch_run.stdout,
        mismatch_run.stderr
    );
    assert!(
        mismatch_run.stderr.contains(
            "error[inventory] step=t2-suite runner=nextest member=crate-alpha expected=2 observed=1 status=missing-tests missing=[crate-alpha::it ok_two]"
        ),
        "expected missing-tests diagnostic naming runner, member, and ID:\n{}",
        mismatch_run.stderr
    );

    let complete_hook = r#"
if [ "$1" = test ] && [ "$2" = t2 ]; then
  mkdir -p target/nextest/t2
  cat >target/nextest/t2/junit.xml <<'XML'
<testsuites tests="3"><testsuite name="crate-alpha::it"><testcase classname="crate-alpha::it" name="ok_one"/><testcase classname="crate-alpha::it" name="ok_two"/></testsuite><testsuite name="crate-silent::it"><testcase classname="crate-silent::it" name="never_ran"/></testsuite></testsuites>
XML
fi
"#;
    let (ok_ws, ok_run) = run_inventory_fixture_gate(listings_str, members, false, complete_hook);
    assert_eq!(
        ok_run.code,
        Some(0),
        "complete run with legitimate zero-expected member must pass:\nstdout:{}\nstderr:{}",
        ok_run.stdout,
        ok_run.stderr
    );
    assert!(
        ok_run
            .gate
            .contains(&"_gate-record merge planned t2-suite pass".to_owned()),
        "expected clean pass recorded: {:?}",
        ok_run.gate
    );
    let ok_summary: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            ok_ws
                .path()
                .join("target/gate-evidence/t2-suite-inventory.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(ok_summary["ok_count"], 3, "{ok_summary}");
    assert_eq!(ok_summary["zero_tests_count"], 0, "{ok_summary}");
    assert_eq!(ok_summary["missing_tests_count"], 0, "{ok_summary}");
}

struct T2SmokeDedupConfig<'a> {
    nextest_xml: Option<&'a str>,
    nextest_exit: i32,
    vitest_xml: Option<&'a str>,
    vitest_exit: i32,
    pytest_xml: Option<&'a str>,
    pytest_exit: i32,
    t2_reused: bool,
}

/// Fixture `T2` gate workspace with one smoke Journey (`J-001`) across
/// nextest, Vitest, and pytest, where `smoke-journeys` runs the real
/// `xtask journeys select --smoke` against the `GOODFETCH_T2_SMOKE_EVIDENCE`
/// handed off by `ci/pre-merge.sh`.
fn t2_smoke_dedup_fixture(cfg: &T2SmokeDedupConfig<'_>) -> (Workspace, PathBuf, PathBuf) {
    let workspace = Workspace::from_fixture("journey-listings");
    workspace.write("ci/known-failures.toml", SAMPLE_KNOWN_MANIFEST);
    workspace.edit(
        "journeys/J-001.toml",
        "status = \"active\"",
        "status = \"active\"\nsmoke = true",
    );
    workspace.write(
        "listings/nextest.json",
        br#"{ "rust-suites": { "goodfetch-collie::it": { "package-name": "goodfetch-collie", "kind": "test", "binary-name": "it", "testcases": { "journeys::j001::cli": {} } } } }"#,
    );
    workspace.write(
        "listings/vitest.json",
        br#"[{ "file": "sdks/typescript/collie/tests/journeys/J-001.test.ts", "name": "J-001@sdk-typescript", "tags": ["J-001", "sdk-typescript"] }]"#,
    );
    workspace.write(
        "listings/pytest.json",
        br#"{ "tests": [{ "id": "sdks/python/collie/tests/journeys/test_j001.py::test_j001_sdk_python", "journey": [{ "id": "J-001", "surface": "sdk-python" }] }] }"#,
    );
    workspace.commit_all();
    let stand_in = stand_in_just(&workspace);
    let selected_file = stand_in.join("smoke-selected.tsv");
    if let Some(xml) = cfg.nextest_xml {
        std::fs::write(stand_in.join("t2-nextest.xml"), xml).unwrap();
    }
    if let Some(xml) = cfg.vitest_xml {
        std::fs::write(stand_in.join("t2-vitest.xml"), xml).unwrap();
    }
    if let Some(xml) = cfg.pytest_xml {
        std::fs::write(stand_in.join("t2-pytest.xml"), xml).unwrap();
    }
    if cfg.t2_reused {
        let reused_plan = plan(
            &workspace,
            "earlier",
            "planned",
            "-",
            "-",
            &[("t2-suite", "reuse", "-", "reused from earlier")],
        );
        std::fs::write(stand_in.join("plan"), reused_plan).unwrap();
    }
    let just_path = stand_in.join("just");
    let original = std::fs::read_to_string(&just_path).unwrap();
    let xtask = env!("CARGO_BIN_EXE_xtask");
    let hook = format!(
        r#"if [ "$1" = test ] && [ "$2" = t2 ] && [ "$3" = --rust-only ]; then
  if [ -f "{nextest_src}" ]; then
    mkdir -p target/nextest/t2
    cp "{nextest_src}" target/nextest/t2/junit.xml
  fi
  exit {nextest_exit}
fi
if [ "$1" = test ] && [ "$2" = t2 ] && [ "$4" = --vitest-only ]; then
  if [ -f "{vitest_src}" ]; then
    mkdir -p target/junit
    cp "{vitest_src}" target/junit/vitest.xml
  fi
  exit {vitest_exit}
fi
if [ "$1" = test ] && [ "$2" = t2 ] && [ "$4" = --pytest-only ]; then
  if [ -f "{pytest_src}" ]; then
    mkdir -p target/junit
    cp "{pytest_src}" target/junit/pytest.xml
  fi
  exit {pytest_exit}
fi
if [ "$*" = "journeys --smoke --junit target/smoke-junit" ]; then
  if [ -n "${{GOODFETCH_T2_SMOKE_EVIDENCE:-}}" ]; then
    "{xtask}" journeys select --smoke --listings listings --t2-evidence "$GOODFETCH_T2_SMOKE_EVIDENCE" >"{selected}"
  else
    "{xtask}" journeys select --smoke --listings listings >"{selected}"
  fi
  exit 0
fi
"#,
        nextest_src = stand_in.join("t2-nextest.xml").display(),
        vitest_src = stand_in.join("t2-vitest.xml").display(),
        pytest_src = stand_in.join("t2-pytest.xml").display(),
        nextest_exit = cfg.nextest_exit,
        vitest_exit = cfg.vitest_exit,
        pytest_exit = cfg.pytest_exit,
        selected = selected_file.display(),
    );
    let patched = original.replacen(
        "if [ \"$1\" = _gate-steps ]; then",
        &format!("{hook}if [ \"$1\" = _gate-steps ]; then"),
        1,
    );
    std::fs::write(&just_path, patched).unwrap();
    (workspace, stand_in, selected_file)
}

#[test]
fn t2_gate_deduplicates_smoke_journeys_when_t2_suite_proves_all_smoke_variants() {
    let vitest_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites><testsuite name="vitest"><testcase classname="sdks/typescript/collie/tests/journeys/J-001.test.ts" name="J-001@sdk-typescript" time="0.1"/></testsuite></testsuites>"#;
    let pytest_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites><testsuite name="pytest"><testcase classname="sdks.python.collie.tests.journeys.test_j001" name="test_j001_sdk_python" time="0.1"/></testsuite></testsuites>"#;
    let (workspace, stand_in, selected_file) = t2_smoke_dedup_fixture(&T2SmokeDedupConfig {
        nextest_xml: None,
        nextest_exit: 0,
        vitest_xml: Some(vitest_xml),
        vitest_exit: 0,
        pytest_xml: Some(pytest_xml),
        pytest_exit: 0,
        t2_reused: false,
    });

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );

    assert_eq!(
        run.code,
        Some(0),
        "stdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    let selected = std::fs::read_to_string(&selected_file).unwrap();
    let runners: Vec<&str> = selected
        .lines()
        .filter_map(|line| line.split('\t').next())
        .collect();
    assert_eq!(
        runners,
        vec!["nextest"],
        "smoke-journeys must execute only nextest when t2-suite proved Vitest and pytest:\nselected:\n{selected}\nstderr:\n{}",
        run.stderr
    );
    assert!(
        run.stderr.contains("note[smoke-dedup] vitest:")
            && run.stderr.contains("note[smoke-dedup] pytest:"),
        "gate log must record verified t2-suite provenance for skipped halves:\n{}",
        run.stderr
    );
}

#[rstest]
#[case::waived_t2_suite(
    Some(r#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="vitest"><testcase classname="sdks/typescript/collie/tests/journeys/J-001.test.ts" name="J-001@sdk-typescript" time="0.1"/></testsuite></testsuites>"#),
    Some(r#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="pytest"><testcase classname="sdks.python.collie.tests.journeys.test_j001" name="test_j001_sdk_python" time="0.1"/></testsuite></testsuites>"#),
    100,
    false,
    true,
    &["nextest"]
)]
#[case::omitted_pytest_variant(
    Some(r#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="vitest"><testcase classname="sdks/typescript/collie/tests/journeys/J-001.test.ts" name="J-001@sdk-typescript" time="0.1"/></testsuite></testsuites>"#),
    Some(r#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="pytest"><testcase classname="sdks.python.collie.tests.test_other" name="test_other" time="0.1"/></testsuite></testsuites>"#),
    0,
    false,
    false,
    &["nextest", "pytest"]
)]
#[case::reused_t2_suite(None, None, 0, true, false, &["nextest", "vitest", "pytest"])]
fn t2_gate_smoke_journeys_fails_closed_when_t2_suite_proof_is_waived_incomplete_or_reused(
    #[case] vitest_xml: Option<&str>,
    #[case] pytest_xml: Option<&str>,
    #[case] t2_exit: i32,
    #[case] t2_reused: bool,
    #[case] observe_t2: bool,
    #[case] expected_runners: &[&str],
) {
    // When `t2_exit == 100`, put an unlisted failure in nextest JUnit with
    // `GOODFETCH_OBSERVE_T2=1` so `evaluate_t2_ratchet` records `waived`:
    // under GE5 (#4383), individually passing smoke variants in Vitest/pytest
    // still deduplicate while failing/omitted/reused proofs fail closed.
    let nextest_xml = (t2_exit == 100).then_some(
        r#"<testsuites><testsuite name="goodfetch-engine::it"><testcase classname="goodfetch-engine::it" name="lease::unlisted_new_bug"><failure message="new"/></testcase></testsuite></testsuites>"#,
    );
    let (workspace, stand_in, selected_file) = t2_smoke_dedup_fixture(&T2SmokeDedupConfig {
        nextest_xml,
        nextest_exit: t2_exit,
        vitest_xml,
        vitest_exit: 0,
        pytest_xml,
        pytest_exit: 0,
        t2_reused,
    });

    let mut env = vec![
        ("GOODFETCH_GATE_CGROUP", "off"),
        ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
    ];
    if observe_t2 {
        env.push(("GOODFETCH_OBSERVE_T2", "1"));
    }
    let run = pre_merge_with_env(&workspace, &stand_in, &["t2"], &env);

    assert_eq!(
        run.code,
        Some(0),
        "stdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    let selected = std::fs::read_to_string(&selected_file).unwrap();
    let mut runners: Vec<&str> = selected
        .lines()
        .filter_map(|line| line.split('\t').next())
        .collect();
    runners.dedup();
    assert_eq!(
        runners, expected_runners,
        "unexpected smoke-journeys runners:\nselected:\n{selected}\nstderr:\n{}",
        run.stderr
    );
}

fn run_t2_dedup_manifest_case(
    cfg: &T2SmokeDedupConfig<'_>,
    extra_known_toml: Option<&str>,
) -> (Run, Vec<String>) {
    let (workspace, stand_in, selected_file) = t2_smoke_dedup_fixture(cfg);
    if let Some(extra) = extra_known_toml {
        let merged = format!(
            "{}\n{extra}\n",
            std::str::from_utf8(SAMPLE_KNOWN_MANIFEST).unwrap()
        );
        workspace.write("ci/known-failures.toml", merged.as_bytes());
        workspace.commit_all();
    }
    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
        ],
    );
    let selected = std::fs::read_to_string(&selected_file).unwrap();
    let mut runners: Vec<String> = selected
        .lines()
        .filter_map(|line| line.split('\t').next())
        .map(str::to_owned)
        .collect();
    runners.dedup();
    (run, runners)
}

/// Regression for K8 (`#4309` N2): `capture_t2_smoke_evidence` reads per-runner
/// `exit_status == 0` and `junit_paths[0]` from immutable `$ev_dir/manifest.json`
/// so a known failure in `nextest` or a sibling non-Rust runner does not block
/// deduplication of cleanly passing non-Rust halves.
#[test]
fn t2_gate_deduplicates_clean_non_rust_runners_independently_from_manifest() {
    let vitest_ok = r#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="vitest"><testcase classname="sdks/typescript/collie/tests/journeys/J-001.test.ts" name="J-001@sdk-typescript" time="0.1"/></testsuite></testsuites>"#;
    let vitest_known_fail = r#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="vitest"><testcase classname="sdks/typescript/collie/tests/journeys/J-001.test.ts" name="J-001@sdk-typescript" time="0.1"/><testcase classname="sdks/typescript/collie/tests/other.test.ts" name="vitest_known_bug" time="0.1"><failure message="known"/></testcase></testsuite></testsuites>"#;
    let pytest_ok = r#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="pytest"><testcase classname="sdks.python.collie.tests.journeys.test_j001" name="test_j001_sdk_python" time="0.1"/></testsuite></testsuites>"#;
    let nextest_known_fail = r#"<testsuites><testsuite name="goodfetch-engine::it"><testcase classname="goodfetch-engine::it" name="lease::known_bug"><failure message="known"/></testcase></testsuite></testsuites>"#;

    // (a) strict T2 pass: nextest exits 100 (known failure), vitest/pytest exit 0 -> ["nextest"]
    let (run_a, runners_a) = run_t2_dedup_manifest_case(
        &T2SmokeDedupConfig {
            nextest_xml: Some(nextest_known_fail),
            nextest_exit: 100,
            vitest_xml: Some(vitest_ok),
            vitest_exit: 0,
            pytest_xml: Some(pytest_ok),
            pytest_exit: 0,
            t2_reused: false,
        },
        None,
    );
    assert_eq!(
        run_a.code,
        Some(0),
        "stdout:{}\nstderr:{}",
        run_a.stdout,
        run_a.stderr
    );
    assert_eq!(
        runners_a,
        vec!["nextest"],
        "clean vitest & pytest must deduplicate despite known nextest failure:\nstderr:\n{}",
        run_a.stderr
    );

    // (b) strict T2 pass: vitest exits 1 (unrelated known failure in
    // known-failures.toml while J-001@sdk-typescript passed), pytest exits 0
    // -> GE5 (#4383) deduplicates both vitest and pytest -> ["nextest"]
    let (run_b, runners_b) = run_t2_dedup_manifest_case(
        &T2SmokeDedupConfig {
            nextest_xml: None,
            nextest_exit: 0,
            vitest_xml: Some(vitest_known_fail),
            vitest_exit: 1,
            pytest_xml: Some(pytest_ok),
            pytest_exit: 0,
            t2_reused: false,
        },
        Some(
            "[[failure]]\nrunner = \"vitest\"\nid = \"vitest_known_bug\"\nissue = 4259\nrecorded_at = \"2026-11-30\"\nreason = \"Known vitest failure.\"",
        ),
    );
    assert_eq!(
        run_b.code,
        Some(0),
        "stdout:{}\nstderr:{}",
        run_b.stdout,
        run_b.stderr
    );
    assert_eq!(
        runners_b,
        vec!["nextest"],
        "passing smoke variant in vitest must deduplicate despite unrelated known vitest failure:\nstderr:\n{}",
        run_b.stderr
    );

    // (c) fail-closed: when the smoke variant itself fails (even if listed in
    // known-failures.toml), vitest MUST NOT be deduplicated -> ["nextest", "vitest"]
    let vitest_smoke_fail = r#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="vitest"><testcase classname="sdks/typescript/collie/tests/journeys/J-001.test.ts" name="J-001@sdk-typescript" time="0.1"><failure message="smoke broken"/></testcase></testsuite></testsuites>"#;
    let (run_c, runners_c) = run_t2_dedup_manifest_case(
        &T2SmokeDedupConfig {
            nextest_xml: None,
            nextest_exit: 0,
            vitest_xml: Some(vitest_smoke_fail),
            vitest_exit: 1,
            pytest_xml: Some(pytest_ok),
            pytest_exit: 0,
            t2_reused: false,
        },
        Some(
            "[[failure]]\nrunner = \"vitest\"\nid = \"J-001@sdk-typescript\"\nissue = 4259\nrecorded_at = \"2026-11-30\"\nreason = \"Smoke variant failing in T2.\"",
        ),
    );
    assert_eq!(
        run_c.code,
        Some(0),
        "stdout:{}\nstderr:{}",
        run_c.stdout,
        run_c.stderr
    );
    assert_eq!(
        runners_c,
        vec!["nextest", "vitest"],
        "failing smoke variant itself must never be deduplicated:\nstderr:\n{}",
        run_c.stderr
    );
}

#[test]
fn t2_gate_rejects_externally_injected_inventory_listing_dir_env() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_INVENTORY_LISTING_DIR", "/tmp/forged-listings"),
        ],
    );

    assert_eq!(
        run.code,
        Some(2),
        "stdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr
            .contains("GOODFETCH_INVENTORY_LISTING_DIR is set"),
        "expected narrowing error for GOODFETCH_INVENTORY_LISTING_DIR:\n{}",
        run.stderr
    );
}

#[test]
fn t2_gate_rejects_externally_injected_t2_smoke_evidence_env() {
    let workspace = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&workspace);

    let run = pre_merge_with_env(
        &workspace,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_T2_SMOKE_EVIDENCE", "/tmp/forged"),
        ],
    );

    assert_eq!(
        run.code,
        Some(2),
        "stdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr.contains("GOODFETCH_T2_SMOKE_EVIDENCE is set"),
        "expected narrowing error for GOODFETCH_T2_SMOKE_EVIDENCE:\n{}",
        run.stderr
    );
}

/// Under `--observe-t2` (`E7`, #4306), unlisted JUnit-only failures in
/// `t2-suite` record `waived`, keep raw exit status in timing telemetry, and
/// preserve failure artifacts on disk.
#[test]
fn observe_t2_records_waived_and_preserves_raw_telemetry_and_artifacts() {
    let ws = Workspace::from_fixture("empty");
    ws.write("ci/known-failures.toml", SAMPLE_KNOWN_MANIFEST);
    let stand_in = stand_in_just(&ws);
    std::fs::write(
        stand_in.join("plan"),
        plan(&ws, "earlier", "planned", "-", "-", &[]),
    )
    .unwrap();
    let timing_file = stand_in.join("timing.tsv");
    let just_path = stand_in.join("just");
    let orig = std::fs::read_to_string(&just_path).unwrap();
    let hook = r#"
if [ "$1" = test ] && [ "$2" = t2 ] && [ "$3" = --rust-only ]; then
  mkdir -p target/nextest/t2
  printf '<testsuites><testsuite name="goodfetch-engine::it"><testcase classname="goodfetch-engine::it" name="lease::brand_new_red"><failure message="boom"/></testcase></testsuite></testsuites>' >target/nextest/t2/junit.xml
  exit 100
fi
"#;
    std::fs::write(
        &just_path,
        orig.replacen(
            "if [ \"$1\" = _gate-steps ]; then",
            &format!("{hook}if [ \"$1\" = _gate-steps ]; then"),
            1,
        ),
    )
    .unwrap();
    let run = pre_merge_with_env(
        &ws,
        &stand_in,
        &["t2"],
        &[
            ("GOODFETCH_GATE_CGROUP", "off"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_OBSERVE_T2", "1"),
            ("GOODFETCH_GATE_TIMING_FILE", timing_file.to_str().unwrap()),
        ],
    );
    assert_eq!(
        run.code,
        Some(0),
        "stdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.gate
            .iter()
            .any(|c| c.starts_with("_gate-record merge planned t2-suite waived")),
        "expected waived record: {:?}",
        run.gate
    );
    let timing = std::fs::read_to_string(&timing_file).unwrap();
    assert!(
        timing
            .lines()
            .any(|line| line.starts_with("step\tt2-suite\t")
                && line.split('\t').nth(3) == Some("100")),
        "timing telemetry must preserve raw exit status 100 for waived t2-suite:\n{timing}"
    );
    assert!(
        ws.path().join("target/red-steps/t2-suite").exists(),
        "failure artifacts must be preserved for waived t2-suite"
    );
}

/// Under `--observe-t2` (`E7`, #4306), `stress`, beside formal checks (`tlc`),
/// non-JUnit crashes, and circuit-breaker halts stay blocking `fail`.
#[test]
fn observe_t2_keeps_stress_formal_crash_and_breaker_blocking() {
    for (label, step_name, fail_hook) in [
        (
            "stress",
            "stress",
            r#"if [ "$1" = stress ]; then exit 1; fi"#,
        ),
        ("tlc", "tlc", r#"if [ "$1" = _tlc ]; then exit 1; fi"#),
        (
            "crash",
            "t2-suite",
            r#"if [ "$1" = test ] && [ "$2" = t2 ] && [ "$3" = --rust-only ]; then exit 101; fi"#,
        ),
        (
            "breaker-halt",
            "t2-suite",
            r#"if [ "$1" = test ] && [ "$2" = t2 ] && [ "$3" = --rust-only ]; then
  mkdir -p target/nextest/t2
  printf '<testsuites><testsuite name="goodfetch-engine::it"><testcase classname="goodfetch-engine::it" name="lease::brand_new_red"><failure message="boom"/></testcase></testsuite></testsuites>' >target/nextest/t2/junit.xml
  exit 100
fi
if [ "$1" = _gate-circuit-breaker ]; then exit 1; fi"#,
        ),
    ] {
        let ws = Workspace::from_fixture("empty");
        ws.write("ci/known-failures.toml", SAMPLE_KNOWN_MANIFEST);
        let stand_in = stand_in_just(&ws);
        std::fs::write(
            stand_in.join("plan"),
            plan(&ws, "earlier", "planned", "-", "-", &[]),
        )
        .unwrap();
        let just_path = stand_in.join("just");
        let orig = std::fs::read_to_string(&just_path).unwrap();
        std::fs::write(
            &just_path,
            orig.replacen(
                "if [ \"$1\" = _gate-steps ]; then",
                &format!("{fail_hook}\nif [ \"$1\" = _gate-steps ]; then"),
                1,
            ),
        )
        .unwrap();
        let run = pre_merge_with_env(
            &ws,
            &stand_in,
            &["t2"],
            &[
                ("GOODFETCH_GATE_CGROUP", "off"),
                ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
                ("GOODFETCH_OBSERVE_T2", "1"),
            ],
        );
        assert_ne!(
            run.code,
            Some(0),
            "case `{label}` must stay blocking under --observe-t2:\nstdout:{}\nstderr:{}",
            run.stdout,
            run.stderr
        );
        assert!(
            run.gate
                .iter()
                .any(|c| c.starts_with(&format!("_gate-record merge planned {step_name} fail"))),
            "case `{label}` must record `fail` (not pass/waived): {:?}",
            run.gate
        );
    }
}

/// `R3` (`#4346`, owner decision `P19`): `xtask gate run` invokes `_gate-close`
/// when a planned run concludes normally (both overall pass and overall fail).
#[test]
fn dag_closes_record_on_normal_pass_and_fail() {
    let ws_pass = Workspace::from_fixture("empty");
    let stand_in_pass = stand_in_just(&ws_pass);
    std::fs::write(
        stand_in_pass.join("plan"),
        no_earlier_run(&ws_pass, "planned"),
    )
    .unwrap();
    let pass_run = pre_merge(&ws_pass, &stand_in_pass, &["quick"]);
    assert_eq!(pass_run.code, Some(0), "{}", pass_run.stderr);
    assert_eq!(
        pass_run.close,
        vec!["_gate-close planned".to_owned()],
        "passing planned run must emit _gate-close"
    );

    let ws_fail = Workspace::from_fixture("empty");
    let stand_in_fail = stand_in_just(&ws_fail);
    std::fs::write(
        stand_in_fail.join("plan"),
        no_earlier_run(&ws_fail, "planned"),
    )
    .unwrap();
    std::fs::write(stand_in_fail.join("failing"), "lint").unwrap();
    let fail_run = pre_merge(&ws_fail, &stand_in_fail, &["quick"]);
    assert_ne!(fail_run.code, Some(0));
    assert_eq!(
        fail_run.close,
        vec!["_gate-close planned".to_owned()],
        "failing planned run concluding normally must emit _gate-close"
    );
}
/// `#4370` (AS3): `ci/pre-merge.sh` closes FD 8 on spawned child processes so
/// a detached descendant that outlives the gate never holds the shared
/// `quiet share` lock (`unknown holder` lockout).
#[test]
fn pre_merge_closes_quiet_share_lock_fd_8_for_spawned_children() {
    struct KillPid(Option<String>);
    impl Drop for KillPid {
        fn drop(&mut self) {
            if let Some(pid) = self.0.as_deref() {
                let _ = std::process::Command::new("kill")
                    .args(["-9", pid])
                    .status();
            }
        }
    }

    let ws = Workspace::from_fixture("empty");
    let stand_in = stand_in_just(&ws);
    let lock_path = ws.path().join("quiet-share.lock");
    let lock_arg = lock_path.display().to_string();
    std::fs::write(stand_in.join("plan"), no_earlier_run(&ws, "planned")).unwrap();
    std::fs::write(stand_in.join("orphan-step"), "lint").unwrap();

    let run = pre_merge_with_env(
        &ws,
        &stand_in,
        &["quick"],
        &[("GOODFETCH_QUIET_SHARE_LOCK", &lock_arg)],
    );
    let orphan_pid: Option<String> = std::fs::read_to_string(stand_in.join("orphan-pid"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let _cleanup = KillPid(orphan_pid.clone());

    assert_eq!(
        run.code,
        Some(0),
        "stdout:{}\nstderr:{}",
        run.stdout,
        run.stderr
    );
    assert!(
        orphan_pid.is_some(),
        "stand-in lint step must have spawned the detached sleeper"
    );
    let fd8_state = std::fs::read_to_string(stand_in.join("fd8-state"))
        .unwrap_or_default()
        .trim()
        .to_owned();
    assert_eq!(
        fd8_state, "closed",
        "gate child process inherited FD 8 from ci/pre-merge.sh"
    );
    let probe = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&lock_path)
        .unwrap();
    assert!(
        probe.try_lock().is_ok(),
        "quiet-share lock remained held after ci/pre-merge.sh exited (orphaned child leaked FD 8)"
    );
}
