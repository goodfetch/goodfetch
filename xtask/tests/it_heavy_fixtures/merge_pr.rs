//! `just merge` (`ci/merge-pr.sh`, AGENTS.md's Merging; TESTING.md's
//! Commands) around its gate: it refuses to start one while the file system
//! of the gate's `target/` is short of space (#1822), keeps a failing gate's
//! log and test results in the repository's common folder (#2087), and
//! sweeps the gate's `target/` after each gate, still holding its lock; it
//! gates a head without its base's tip merged with that tip, with what
//! `just codegen` writes on that merge and a conflict only in codegen's
//! folders settled (ADR 0135's note of 2026-11-26), and refuses one that
//! conflicts with it elsewhere, and one whose merge would close other issues
//! than its `Closes` lines name (#2249); a
//! gate waits for the run in the backstop's worktree, a test-health run or
//! the backstop's own, unless that one waits for it; it files the merge's stress
//! listings; it never asks GitHub about the pull-request workflow's hosted
//! runs (ADR 0135's note of 2026-11-25); and the gate outlives the shell
//! that started it, whose output it no longer needs. `gh`, `cargo` and
//! `just` are stand-ins that record each call, and
//! `date` one that gives the gate's start as [`STARTED`]. The local gate is
//! repository tooling, so the module declares no Feature.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rstest::rstest;

use crate::common::helpers::{commit_all, repository};
use crate::common::workspace::{Started, Workspace};
use crate::pre_merge::runs;

const NUMBER: &str = "7";

/// The Unix time the `date` stand-in gives for `date -u +%s`.
const STARTED: &str = "1800000000";

/// A process ID above every system's limit, so no process has it.
pub(crate) const NO_PROCESS: &str = "2147483646";

/// The one folder the `cargo` stand-in's `xtask codegen --folders` names.
const GENERATED: &str = "crates/protocol/generated";

/// A codegen input path the `cargo` stand-in's `xtask codegen --matching-inputs`
/// recognizes (under `crates/protocol/src/`).
const CODEGEN_INPUT: &str = "crates/protocol/src/types.rs";

/// A second codegen input path under `crates/protocol/src/` so a clean merge
/// can touch codegen inputs on both sides without a textual conflict.
const CODEGEN_INPUT_MAIN: &str = "crates/protocol/src/events.rs";

/// The file in [`GENERATED`] the `just` stand-in's `just codegen` writes,
/// with `written again`, when the stand-in folder holds `codegen-writes`.
const WRITTEN: &str = "output.json";

/// The `gh` stand-in of [`stand_ins`]: it reads the pull request from the
/// folder's files and answers the paged query of what the merge closes.
fn gh_stand_in(folder: &Path, calls: &Path, head: &str) -> String {
    let viewed = format!(
        "#!/bin/sh\necho \"gh $*\" >>\"{calls}\"\n\
         if [ \"$1 $2\" = \"pr view\" ]; then\n\
           case \" $* \" in\n\
             *\" --json mergeCommit \"*)\n\
               if [ -f \"{merged_oid}\" ]; then cat \"{merged_oid}\"; fi\n\
               ;;\n\
             *)\n\
               printf '%s\\t%s\\tmain\\t%s\\tA change\\n' \"$(cat \"{state}\" 2>/dev/null || printf 'OPEN\\tfalse')\" \"$(cat \"{pushed}\" 2>/dev/null || echo {head})\" \"$(cat \"{branch}\" 2>/dev/null || echo change)\"\n\
               ;;\n\
           esac\n\
         fi\n",
        calls = calls.display(),
        merged_oid = folder.join("merged-oid").display(),
        state = folder.join("state").display(),
        pushed = folder.join("pushed").display(),
        branch = folder.join("branch").display(),
    );
    viewed
        + &format!(
            "if [ \"$1 $2\" = \"api graphql\" ]; then\n\
           if [ -f \"{closing_unreadable}\" ]; then exit 1; fi\n\
           printf 'default\\t%s\\n' \"$(cat \"{default_branch}\" 2>/dev/null || echo main)\"\n\
           if [ -f \"{closes}\" ]; then awk '{{ print \"closes\\t\" $0 }}' \"{closes}\"; fi\n\
           if [ -f \"{body}\" ]; then awk '{{ print \"body\\t\" $0 }}' \"{body}\"; fi\n\
         fi\n\
         if [ \"$1 $2\" = \"pr merge\" ] && [ -f \"{merges_as}\" ]; then\n\
           merged=$(git -c user.name=GitHub -c user.email=noreply@example.test commit-tree \"$(cat \"{merges_as}\")^{{tree}}\" -p refs/heads/main -p {head} -m merged)\n\
           git update-ref refs/heads/main \"$merged\"\n\
           printf '%s\\n' \"$merged\" >\"{merged_oid}\"\n\
         fi\n",
            merges_as = folder.join("merges-as").display(),
            merged_oid = folder.join("merged-oid").display(),
            closing_unreadable = folder.join("closing-unreadable").display(),
            default_branch = folder.join("default-branch").display(),
            closes = folder.join("closes").display(),
            body = folder.join("body").display(),
        )
}

/// Stand-ins for `gh`, `cargo` and `just` that append each call to `calls`,
/// and for `date`, which gives [`STARTED`] for `-u +%s` and leaves every
/// other format to the system's `date`.
/// `gh pr view` shows an open pull request at the head of `change`, or at the
/// commit `pushed` names once a test pushed another, in the state and draft
/// state `state` gives (`<state>`, a tab, `<true|false>`) when it exists, from
/// the head branch `branch` names, `change` without it; `gh api graphql
/// --paginate`, the query of what the merge closes, answers as its filter
/// does, a line `default`, the
/// repository's default branch (`default-branch`'s content, `main` without
/// it), a line `closes` for each line of `closes`, the issues GitHub would
/// close, and a line `body` for each line of `body`, the pull request's body,
/// each kind and its value parted by a tab, and fails while
/// `closing-unreadable` exists; and `gh pr
/// merge` makes `main` a merge with the tree of the revision `merges-as` names,
/// when it exists; `cargo run … affected` prints `selection`'s content, else
/// `gate=quick` or the gate `gate` names, its sweep notes `sweeping` and waits
/// while `sweep-hold` exists, its `perf pull-request` fails while
/// `acceptance-unread` exists, and its `stress listings` writes the head's
/// listing unless `listing-fails` exists; `just pre-merge` writes the listing of
/// the base's tip while `base-listings` exists, the plan a full gate reads,
/// unless `no-plan` exists, and a JUnit file,
/// notes the signals it ignores in `signals` where the system lists them,
/// notes its process in `reached`, waits while `hold` exists, writes a line,
/// takes a second more while `lengthy` exists and, while `failing` exists,
/// leaves a red step's kept result file and fails with status 3; a `just
/// pre-merge` that starts while another runs
/// notes itself in `together`; and each `just` call given hosted records
/// notes their repository and files.
fn stand_ins(workspace: &Workspace, head: &str) -> PathBuf {
    let folder = workspace.path().join("stand-in");
    std::fs::create_dir_all(&folder).unwrap();
    let calls = folder.join("calls");
    let scripts = [
        ("gh", gh_stand_in(&folder, &calls, head)),
        (
            "cargo",
            format!(
                "#!/bin/sh\necho \"cargo $* in $PWD\" >>\"{calls}\"\n\
                 case \" $* \" in\n\
                   *\" codegen --folders \"*) echo {GENERATED} ;;\n\
                   *\" codegen --matching-inputs \"*)\n\
                     if [ -f \"{matching_inputs_fails}\" ]; then exit 1; fi\n\
                     grep -E '^crates/protocol/src/' || true\n\
                     ;;\n\
                   *\" affected \"*) if [ -f \"{selection}\" ]; then cat \"{selection}\"; elif [ -f \"{gate}\" ]; then echo gate=$(cat \"{gate}\"); else echo gate=quick; fi ;;\n\
                   *\" sweep-target \"*)\n\
                     : >\"{sweeping}\"\n\
                     while [ -f \"{sweep_hold}\" ]; do sleep 0.02; done\n\
                     ;;\n\
                   *\" perf pull-request \"*) if [ -f \"{acceptance_unread}\" ]; then exit 1; fi ;;\n\
                   *\" stress listings \"*)\n\
                     while [ $# -gt 0 ]; do if [ \"$1\" = --out ]; then out=$2; fi; shift; done\n\
                     if [ -f \"{listing_fails}\" ]; then\n\
                       mkdir -p \"$out/{head}\" && : >\"$out/{head}/partial\"\n\
                       exit 1\n\
                     fi\n\
                     mkdir -p \"$out/{head}\" && : >\"$out/{head}/listed\"\n\
                     ;;\n\
                 esac\n",
                calls = calls.display(),
                matching_inputs_fails = folder.join("matching-inputs-fails").display(),
                listing_fails = folder.join("listing-fails").display(),
                selection = folder.join("selection").display(),
                gate = folder.join("gate").display(),
                acceptance_unread = folder.join("acceptance-unread").display(),
                sweeping = folder.join("sweeping").display(),
                sweep_hold = folder.join("sweep-hold").display(),
            ),
        ),
        ("just", stand_in_just_script(&folder, &calls, head)),
        (
            "date",
            format!(
                "#!/bin/sh\nif [ \"$*\" = '-u +%s' ]; then echo {STARTED}; else exec /bin/date \"$@\"; fi\n"
            ),
        ),
    ];
    for (name, script) in scripts {
        let path = folder.join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    folder
}

fn stand_in_just_script(folder: &Path, calls: &Path, head: &str) -> String {
    format!(
        "#!/bin/sh\n\
         echo \"just $*\" >>\"{calls}\"\n\
         if [ \"$1\" = codegen ]; then\n\
           if [ -f \"{codegen_fails}\" ]; then exit 1; fi\n\
           if [ -f \"{codegen_locks}\" ]; then echo 'rewritten' >Cargo.lock; fi\n\
           if [ -f \"{codegen_writes}\" ]; then mkdir -p {GENERATED} && echo 'written again' >{GENERATED}/{WRITTEN}; fi\n\
         fi\n\
         if [ -n \"$GOODFETCH_PERF_PULL_REQUEST\" ]; then\n\
           echo \"acceptance $GOODFETCH_PERF_PULL_REQUEST\" >>\"{calls}\"\n\
         fi\n\
         if [ -n \"$GOODFETCH_GATE_HOSTED_RECORDS\" ]; then\n\
           echo \"hosted records of $GOODFETCH_GATE_REPOSITORY:$(cd \"$GOODFETCH_GATE_HOSTED_RECORDS\" && find . -type f | sort | tr '\\n' ' ')\" >>\"{calls}\"\n\
         fi\n\
         if [ -n \"${{GOODFETCH_GATE_NO_RESUME:-}}\" ] && [ -f \"{record_no_resume}\" ]; then\n\
           echo \"no-resume $GOODFETCH_GATE_NO_RESUME\" >>\"{calls}\"\n\
         fi\n\
         if [ \"$1\" = pre-merge ]; then\n\
           [ ! -f \"{write_skipped}\" ] || (mkdir -p target && printf 'gitleaks: skipped, missing\\n' >target/skipped.txt)\n\
           if [ -f \"{record_incremental_env}\" ]; then\n\
             pre_inc=absent\n\
             [ ! -d target/debug/incremental ] || pre_inc=present\n\
             printf 'CARGO_INCREMENTAL=%s\\nSCCACHE_ALLOW_INCREMENTAL=%s\\npre_incremental=%s\\n' \"${{CARGO_INCREMENTAL-unset}}\" \"${{SCCACHE_ALLOW_INCREMENTAL-unset}}\" \"$pre_inc\" >\"{record_incremental_env}.out\"\n\
             mkdir -p target/debug/incremental/during-gate && : >target/debug/incremental/during-gate/s.bin\n\
           fi\n\
           alone=\"\"\n\
           if mkdir \"{running}\" 2>/dev/null; then alone=1; else echo \"$*\" >>\"{together}\"; fi\n\
           if [ -f \"{base_listings}\" ]; then\n\
             tip=$(git rev-parse origin/main)\n\
             mkdir -p \"target/stress-listings/$tip\" && : >\"target/stress-listings/$tip/listed\"\n\
           fi\n\
           records=\"$(git rev-parse --path-format=absolute --git-common-dir)/goodfetch-gate-runs\"\n\
           mkdir -p \"$records\"\n\
           if [ ! -f \"{no_plan}\" ]; then echo previous=none >\"$records/{head}.plan\"; fi\n\
           mkdir -p target/nextest/quick && echo '<testsuites/>' >target/nextest/quick/junit.xml\n\
           if [ -r /proc/self/status ]; then grep '^SigIgn:' /proc/self/status >\"{signals}\"; fi\n\
           echo $$ >\"{reached}\"\n\
           while [ -f \"{hold}\" ]; do sleep 0.02; done\n\
           if [ -f \"{orphan_fd8}\" ]; then\n\
             if perl -e 'open(my $fh, \">>&=\", 8) or exit 1; exit 0' 2>/dev/null; then\n\
               echo \"open\" >\"{fd8_state}\"\n\
             else\n\
               echo \"closed\" >\"{fd8_state}\"\n\
             fi\n\
             sleep 30 </dev/null >/dev/null 2>&1 &\n\
             echo $! >\"{orphan_pid}\"\n\
           fi\n\
           echo 'the steps ran'\n\
           if [ -f \"{lengthy}\" ]; then sleep 1; fi\n\
           if [ -f \"{timing_events}\" ] && [ -n \"${{GOODFETCH_GATE_TIMING_FILE:-}}\" ]; then\n\
             cat \"{timing_events}\" >>\"$GOODFETCH_GATE_TIMING_FILE\"\n\
           fi\n\
           [ -z \"$alone\" ] || rmdir \"{running}\"\n\
           if [ -f \"{failing}\" ]; then\n\
             mkdir -p target/red-steps/quick/nextest/quick && echo '<testsuites/>' >target/red-steps/quick/nextest/quick/junit.xml\n\
             mkdir -p target/gate-evidence/001-quick && echo '<testsuites/>' >target/gate-evidence/001-quick/nextest.xml\n\
             printf '{{\"schema_version\":1,\"invocation_id\":\"001-quick\",\"step\":\"quick\",\"exit_status\":3,\"runners\":[{{\"runner\":\"nextest\",\"exit_status\":3,\"junit_paths\":[\"nextest.xml\"]}}],\"non_test_failures\":[]}}\\n' >target/gate-evidence/001-quick/manifest.json\n\
             mkdir -p target/steps/quick && echo 'a lint failed' >target/steps/quick/lint.log\n\
             if [ -s \"{failing}\" ]; then cat \"{failing}\"; fi\n\
             echo 'a test failed'; exit 3\n\
           fi\n\
         fi\n\
         if [ \"$1\" = dco ] || [ \"$1\" = commit-messages ] || [ \"$1\" = floor-guard ] || [ \"$1\" = commit-leaks ]; then\n\
           if [ -f \"{prefilter_fails}\" ] && grep -qx \"$1\" \"{prefilter_fails}\"; then\n\
             echo \"pre-filter $1 failed\" >&2; exit 1\n\
           fi\n\
         fi\n\
         if [ \"$1\" = _gate-verify ]; then\n\
           if [ -f \"{verdict_fails}\" ]; then\n\
             echo 'Gate verdict failed' >&2; exit 1\n\
           fi\n\
           if [ -f \"{verdict_origins}\" ]; then\n\
             cat \"{verdict_origins}\"\n\
           fi\n\
         fi\n",
        calls = calls.display(),
        codegen_fails = folder.join("codegen-fails").display(),
        codegen_locks = folder.join("codegen-locks").display(),
        codegen_writes = folder.join("codegen-writes").display(),
        running = folder.join("running").display(),
        together = folder.join("together").display(),
        lengthy = folder.join("lengthy").display(),
        timing_events = folder.join("timing-events").display(),
        base_listings = folder.join("base-listings").display(),
        no_plan = folder.join("no-plan").display(),
        signals = folder.join("signals").display(),
        reached = folder.join("reached").display(),
        hold = folder.join("hold").display(),
        failing = folder.join("failing").display(),
        verdict_fails = folder.join("verdict-fails").display(),
        verdict_origins = folder.join("verdict-origins").display(),
        prefilter_fails = folder.join("prefilter-fails").display(),
        orphan_fd8 = folder.join("orphan-fd8").display(),
        orphan_pid = folder.join("orphan-pid").display(),
        fd8_state = folder.join("fd8-state").display(),
        record_no_resume = folder.join("record-no-resume").display(),
        record_incremental_env = folder.join("record-incremental-env").display(),
        write_skipped = folder.join("write-skipped").display(),
    )
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    calls: Vec<String>,
}

/// What a T2 merge of a change a test reads says of its gate, in the gate's
/// log and in the merge's message (`D2`, spec `#4187` / `#4212`).
const A_TEST_READS_THE_CHANGE: &str = "`just pre-merge t2` (a test reads the change; T2 no-new-red ratchet mode, D2; full-gate-only steps such as perf, visual, Linux-only and heavy tests run only when the owner asks for `--full`)";

/// Lands a pull request on `main` as `just merge` does when a test reads its
/// change and it merged on the quick gate: a merge commit whose message says
/// so.
fn land_on_the_quick_gate(workspace: &Workspace) {
    let main = "refs/heads/main";
    let tree = format!("{main}^{{tree}}");
    let change = workspace.git(&["commit-tree", &tree, "-p", main, "-m", "A change"]);
    let change = change.trim();
    let message = format!(
        "A change (#1)\n\nMerged on the local gate: {A_TEST_READS_THE_CHANGE} passed at {change}.\n\nSigned-off-by: Fixture <fixture@example.invalid>"
    );
    let merge = workspace.git(&[
        "commit-tree",
        &tree,
        "-p",
        main,
        "-p",
        change,
        "-m",
        &message,
    ]);
    workspace.git(&["update-ref", main, merge.trim()]);
}

/// A repository whose `origin` is itself, with pull request #7 at a commit
/// on `change` that contains `main`; returns it with that head.
fn pull_request() -> (Workspace, String) {
    pull_request_after(0)
}

/// [`pull_request`], on a `main` that first took this many quick merges of
/// changes a test reads.
fn pull_request_after(quick_merges: usize) -> (Workspace, String) {
    let workspace = repository();
    let path = workspace.path().display().to_string();
    workspace.git(&["remote", "add", "origin", &path]);
    for _ in 0..quick_merges {
        land_on_the_quick_gate(&workspace);
    }
    workspace.git(&["merge", "--quiet", "--ff-only", "main"]);
    workspace.write("change.txt", b"a change\n");
    commit_all(&workspace, "A change");
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    workspace.git(&["update-ref", &format!("refs/pull/{NUMBER}/head"), &head]);
    (workspace, head)
}

/// The repository's `ci/merge-pr.sh` on #7, the stand-ins first on `PATH`,
/// with these variables added.
fn merge_command(workspace: &Workspace, stand_in: &Path, variables: &[(&str, &str)]) -> Command {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/merge-pr.sh");
    let mut command = workspace.command(script);
    command
        .arg(NUMBER)
        .env("PATH", format!("{}:/usr/bin:/bin", stand_in.display()))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
        .envs(variables.iter().copied());
    command
}

fn calls(stand_in: &Path) -> Vec<String> {
    std::fs::read_to_string(stand_in.join("calls"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Runs `merge_command` to its end.
fn merge(workspace: &Workspace, stand_in: &Path, variables: &[(&str, &str)]) -> Run {
    merge_with(workspace, stand_in, &[], variables)
}

/// Runs `merge_command` to its end with `--full`, the owner's request for the
/// full gate.
fn full_merge(workspace: &Workspace, stand_in: &Path, variables: &[(&str, &str)]) -> Run {
    merge_with(workspace, stand_in, &["--full"], variables)
}

/// Runs `merge_command` to its end with these options after the number, as
/// `just merge <number> <options>` passes them.
fn merge_with(
    workspace: &Workspace,
    stand_in: &Path,
    options: &[&str],
    variables: &[(&str, &str)],
) -> Run {
    let output = merge_command(workspace, stand_in, variables)
        .args(options)
        .output()
        .unwrap();
    Run {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        calls: calls(stand_in),
    }
}

/// Starts `merge_command` with its output in pipes, the leader of a process
/// group of its own, as a session's shell is, and waits until the gate's
/// steps run and wait on `hold`.
fn merge_up_to_its_steps(workspace: &Workspace, stand_in: &Path) -> Child {
    std::fs::write(stand_in.join("hold"), "").unwrap();
    let caller = merge_command(workspace, stand_in, &[("GOODFETCH_GATE_MIN_FREE_GB", "0")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    until("the gate's steps to start", || {
        std::fs::read_to_string(stand_in.join("reached")).is_ok_and(|pid| pid.ends_with('\n'))
    });
    caller
}

/// Waits, on the real clock, for something a process outside the test does.
pub(crate) fn until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(Instant::now() < deadline, "no sign of {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Sends `signal` to `target`, a process or, as `-<group>`, a process group.
fn signal(signal: &str, target: &str) {
    let sent = Command::new("kill")
        .args([signal, "--", target])
        .status()
        .unwrap();
    assert!(sent.success(), "kill {signal} {target}");
}

pub(crate) fn gate_lock(workspace: &Workspace) -> PathBuf {
    workspace.path().join(".claude/worktrees/merge-gate.lock")
}

/// Waits until the gate has merged, then let its lock go.
fn until_the_gate_merged(workspace: &Workspace, stand_in: &Path) {
    until("the gate's merge", || {
        calls(stand_in)
            .iter()
            .any(|call| call.starts_with("gh pr merge"))
    });
    until("the gate's lock to go", || !gate_lock(workspace).exists());
}

fn gate_worktree(workspace: &Workspace) -> PathBuf {
    workspace.path().join(".claude/worktrees/merge-gate")
}

/// The index of the first call that starts with `prefix`.
fn call(run: &Run, prefix: &str) -> usize {
    run.calls
        .iter()
        .position(|call| call.starts_with(prefix))
        .unwrap_or_else(|| panic!("no `{prefix}` call in {:?}", run.calls))
}

#[test]
fn a_gate_refuses_to_start_while_its_target_file_system_is_short_of_space() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "1000000000")],
    );

    assert_eq!(run.code, Some(1), "{}{}", run.stdout, run.stderr);
    assert!(
        run.stdout
            .contains("GB free, under the 1000000000 GB a gate's builds need"),
        "{}",
        run.stdout
    );
    assert!(
        !run.calls
            .iter()
            .any(|call| call.starts_with("just pre-merge")),
        "{:?}",
        run.calls
    );
    assert!(
        !run.calls.iter().any(|call| call.contains("sweep-target")),
        "{:?}",
        run.calls
    );
    assert!(!gate_lock(&workspace).exists());
}

/// The log of the workspace's one gate.
fn gate_log(workspace: &Workspace) -> String {
    let logs: Vec<PathBuf> = std::fs::read_dir(workspace.path().join(".git/goodfetch-gate-logs"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "log"))
        .collect();
    assert_eq!(logs.len(), 1, "{logs:?}");
    std::fs::read_to_string(&logs[0]).unwrap()
}

/// No gate starts a run as it ends, merged or red: what a quick merge skips
/// runs on a full gate alone, which the owner asks for (the owner's decisions
/// of 2026-11-18 and 2026-11-26, ADR 0135).
#[rstest]
#[case::merged(false, 0)]
#[case::red(true, 3)]
fn a_gate_starts_no_post_merge_run_as_it_ends(#[case] failing: bool, #[case] code: i32) {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    if failing {
        std::fs::write(stand_in.join("failing"), "").unwrap();
    }

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(code), "{}{}", run.stdout, run.stderr);
    let said = gate_log(&workspace);
    assert!(!said.contains("post-merge run"), "{said}");
}

/// A green gate merges, then sweeps the gate's `target/` before it lets
/// the lock go, keeping every unit read since the gate started, however
/// long it ran.
#[test]
fn after_a_green_gate_the_target_is_swept_under_the_gates_lock() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let sweep = call(
        &run,
        "cargo run --quiet --locked --bin xtask -- sweep-target",
    );
    let worktree = gate_worktree(&workspace);
    let worktree_canonical = std::fs::canonicalize(&worktree).unwrap_or_else(|_| worktree.clone());
    assert!(
        run.calls[sweep].ends_with(&format!(
            "sweep-target --read-since {STARTED} --leave competitors --leave miri --leave loom in {}",
            worktree.display()
        )) || run.calls[sweep].ends_with(&format!(
            "sweep-target --read-since {STARTED} --leave competitors --leave miri --leave loom in {}",
            worktree_canonical.display()
        )),
        "{}",
        run.calls[sweep]
    );
    assert!(call(&run, "just pre-merge quick") < sweep);
    assert!(call(&run, "gh pr merge") < sweep);
    let cache_gc = call(
        &run,
        "cargo run --quiet --locked --bin xtask -- gate cache-gc",
    );
    assert!(
        run.calls[cache_gc].contains("--max-age-hours 48 --max-gib 2"),
        "expected cache-gc with 48h/2GiB bounds: {}",
        run.calls[cache_gc]
    );
    assert!(sweep < cache_gc);
    assert!(!gate_lock(&workspace).exists());
}

#[test]
fn merge_pr_no_resume_forwards_env_and_runs_cache_gc_on_exit() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("record-no-resume"), "").unwrap();

    let run = merge_with(
        &workspace,
        &stand_in,
        &["--no-resume"],
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    assert!(
        run.calls.iter().any(|c| c == "no-resume 1"),
        "expected --no-resume to export GOODFETCH_GATE_NO_RESUME=1 to just pre-merge: {:?}",
        run.calls
    );
    assert!(
        run.calls
            .iter()
            .any(|c| c.contains("gate cache-gc --records")
                && c.contains("--max-age-hours 48 --max-gib 2")),
        "expected on_exit cache-gc invocation: {:?}",
        run.calls
    );
}

#[test]
fn a_failing_gate_keeps_its_log_and_test_results_and_is_swept_too() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("failing"), "").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(3), "{}{}", run.stdout, run.stderr);
    assert!(
        !run.calls.iter().any(|call| call.starts_with("gh pr merge")),
        "{:?}",
        run.calls
    );
    call(
        &run,
        "cargo run --quiet --locked --bin xtask -- sweep-target",
    );
    let failures = workspace.path().join(".git/goodfetch-gate-failures");
    let kept: Vec<PathBuf> = std::fs::read_dir(&failures)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    let name = kept[0].file_name().unwrap().to_str().unwrap();
    assert!(
        name.ends_with(&format!("-pr{NUMBER}-{}", &head[..12])),
        "{name}"
    );
    assert!(
        std::fs::read_to_string(kept[0].join("gate.log"))
            .unwrap()
            .contains("a test failed"),
        "{name}"
    );
    assert!(kept[0].join("nextest/quick/junit.xml").is_file());
    // What each red step left when it ended, which the steps after it clear.
    assert!(
        kept[0]
            .join("red-steps/quick/nextest/quick/junit.xml")
            .is_file()
    );
    // Each red step's own log, which the gate's summary names.
    assert_eq!(
        std::fs::read_to_string(kept[0].join("steps/quick/lint.log")).unwrap(),
        "a lint failed\n"
    );
    // Immutable per-invocation evidence folders and manifests (`E1`, #4320).
    assert!(
        kept[0]
            .join("gate-evidence/001-quick/manifest.json")
            .is_file()
    );
    assert!(
        kept[0]
            .join("gate-evidence/001-quick/nextest.xml")
            .is_file()
    );
    let kept_canonical = std::fs::canonicalize(&kept[0]).unwrap_or_else(|_| kept[0].clone());
    assert!(
        run.stdout
            .contains(&format!("kept in {}", kept[0].display()))
            || run
                .stdout
                .contains(&format!("kept in {}", kept_canonical.display())),
        "{}",
        run.stdout
    );
}

/// A session restart stops the shell that hosts `just merge`, with its
/// process group (2026-11-08: SIGTERM killed a gate 1 h 47 in). The gate is
/// past that reach and still merges.
#[test]
fn a_gate_merges_after_the_shell_that_started_it_dies() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let mut caller = merge_up_to_its_steps(&workspace, &stand_in);

    signal("-TERM", &format!("-{}", caller.id()));
    caller.wait().unwrap();
    std::fs::remove_file(stand_in.join("hold")).unwrap();

    until_the_gate_merged(&workspace, &stand_in);
}

/// Output the caller stops reading stops nothing: the gate's output goes to
/// its log.
#[test]
fn a_gate_merges_after_its_callers_output_closes() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let mut caller = merge_up_to_its_steps(&workspace, &stand_in);

    drop(caller.stdout.take());
    drop(caller.stderr.take());
    std::fs::remove_file(stand_in.join("hold")).unwrap();

    until_the_gate_merged(&workspace, &stand_in);
    caller.wait().unwrap();
}

/// While the caller lives it follows the gate: it shows the gate's output,
/// says where its log is, and ends with the gate's exit status.
#[test]
fn a_caller_shows_the_gates_output_and_log_and_ends_with_its_status() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("failing"), "").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(3), "{}{}", run.stdout, run.stderr);
    assert!(run.stdout.contains("a test failed"), "{}", run.stdout);
    let logs: Vec<PathBuf> = std::fs::read_dir(workspace.path().join(".git/goodfetch-gate-logs"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "log"))
        .collect();
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert!(
        std::fs::read_to_string(&logs[0])
            .unwrap()
            .contains("a test failed")
    );
    assert!(
        run.stdout.contains(&logs[0].display().to_string()),
        "{}",
        run.stdout
    );
}

/// A stop signal to the process the gate's lock names stops the gate's steps
/// and lets the lock go; nothing merges, and the caller ends with 143.
#[rstest]
#[case::sigterm("-TERM")]
#[case::sighup("-HUP")]
#[case::sigint("-INT")]
fn a_stop_signal_to_the_gate_stops_its_steps_and_releases_its_lock(#[case] stop: &str) {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let mut caller = merge_up_to_its_steps(&workspace, &stand_in);
    let gate = std::fs::read_to_string(gate_lock(&workspace).join("pid")).unwrap();
    let step = std::fs::read_to_string(stand_in.join("reached")).unwrap();

    signal(stop, gate.trim());

    until("the gate's lock to go", || !gate_lock(&workspace).exists());
    let code = caller.wait().unwrap().code();
    assert!(!runs(step.trim()), "the gate's step still runs");
    assert_eq!(code, Some(143));
    let said = gate_log(&workspace);
    assert!(said.contains("The gate was told to stop"), "{said}");
    assert!(
        !calls(&stand_in)
            .iter()
            .any(|call| call.starts_with("gh pr merge")),
        "{:?}",
        calls(&stand_in)
    );
}

/// A gate that has merged has nothing left to stop: SIGTERM during its sweep
/// neither cuts the sweep nor keeps the lock, and the caller ends with the
/// merge's status.
#[test]
fn sigterm_during_the_sweep_leaves_the_gates_end_whole() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("sweep-hold"), "").unwrap();
    let mut caller = merge_command(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    )
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .unwrap();
    until("the gate's sweep", || stand_in.join("sweeping").exists());
    let gate = std::fs::read_to_string(gate_lock(&workspace).join("pid")).unwrap();

    signal("-TERM", gate.trim());
    std::fs::remove_file(stand_in.join("sweep-hold")).unwrap();

    until("the gate's lock to go", || !gate_lock(&workspace).exists());
    assert_eq!(caller.wait().unwrap().code(), Some(0));
}

/// The gate starts as a background command, which ignores SIGINT and SIGQUIT,
/// from a caller that may ignore more; its steps, and so the tests' processes,
/// still get what a foreground command gets.
#[cfg(target_os = "linux")]
#[test]
fn a_gates_steps_ignore_no_signal_the_gates_start_would_have_them_ignore() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let signals = std::fs::read_to_string(stand_in.join("signals")).unwrap();
    let ignored = u64::from_str_radix(signals.trim_start_matches("SigIgn:").trim(), 16).unwrap();
    // SIGHUP, SIGINT, SIGQUIT, SIGPIPE and SIGTERM, bits 0, 1, 2, 12 and 14.
    assert_eq!(ignored & 0x5007, 0, "{signals}");
}

/// The stress run comes after the whole Pre-merge suite, and refuses a
/// selected LazyFS power cut unless `GOODFETCH_LAZYFS` names a LazyFS build
/// (two gates of 2026-11-08 died there, late). A full gate that lacks one
/// fails before any step, naming the variable. Only Linux has LazyFS.
#[cfg(target_os = "linux")]
#[rstest]
#[case::unset(None)]
#[case::no_such_file(Some("no-such-lazyfs"))]
#[case::not_executable(Some("stand-in/calls"))]
#[case::a_folder(Some("stand-in"))]
fn a_full_gate_without_a_lazyfs_build_fails_before_any_step(#[case] lazyfs: Option<&str>) {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let named = lazyfs.map(|path| workspace.path().join(path).display().to_string());
    let mut variables = vec![("GOODFETCH_GATE_MIN_FREE_GB", "0")];
    if let Some(named) = &named {
        variables.push(("GOODFETCH_LAZYFS", named));
    }

    let run = full_merge(&workspace, &stand_in, &variables);

    assert_eq!(run.code, Some(1), "{}{}", run.stdout, run.stderr);
    assert!(run.stdout.contains("GOODFETCH_LAZYFS"), "{}", run.stdout);
    assert!(
        !run.calls
            .iter()
            .any(|call| call.starts_with("just pre-merge")),
        "{:?}",
        run.calls
    );
    assert!(!gate_lock(&workspace).exists());
}

/// `xtask affected`'s selection decides which gate runs, so a selection the
/// script cannot read fails before any step: taking it for some gate would
/// merge on a gate nobody chose.
#[rstest]
#[case::no_gate("crates=a\n")]
#[case::its_gate_twice("gate=full\ngate=quick\n")]
fn a_selection_without_its_gate_or_with_it_twice_merges_nothing(#[case] selection: &str) {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("selection"), selection).unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(1), "{}{}", run.stdout, run.stderr);
    assert!(run.stdout.contains("`gate=`"), "{}", run.stdout);
    assert!(
        !run.calls
            .iter()
            .any(|call| call.starts_with("just pre-merge") || call.starts_with("gh pr merge")),
        "{:?}",
        run.calls
    );
    assert!(!gate_lock(&workspace).exists());
}

#[test]
fn a_gate_the_script_does_not_know_merges_nothing() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("gate"), "later").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(1), "{}{}", run.stdout, run.stderr);
    assert!(run.stdout.contains("gave the gate later"), "{}", run.stdout);
    assert!(
        !run.calls
            .iter()
            .any(|call| call.starts_with("just pre-merge") || call.starts_with("gh pr merge")),
        "{:?}",
        run.calls
    );
    assert!(!gate_lock(&workspace).exists());
}

/// Which gate `just merge` runs (ADR 0135's note of 2026-11-26, the owner's
/// rule « full gates seulement sur ma demande »). The full gate runs only
/// when the owner passes `--full`, whatever the change and its branch.
/// Without it, `xtask affected` says what the change is: documents alone take
/// the docs gate, and every other change the quick gate, a change a test
/// reads on a spec's `spec/<n>` branch included. No branch name and no count
/// of a spec's open sub-issues picks the full gate, so the gate asks GitHub
/// nothing about the spec. Only the full gate's stress run needs a LazyFS
/// build, so the quick and docs gates run without one.
#[rstest]
#[case::a_change_a_test_reads("full", "change", &[], "t2")]
#[case::a_specs_last_pull_request("full", "spec/130", &[], "t2")]
#[case::a_specs_documents("docs", "spec/130", &[], "docs")]
#[case::a_specs_change_no_test_reads("quick", "spec/130", &[], "quick")]
#[case::the_owners_full_gate("full", "change", &["--full"], "all")]
#[case::the_owners_full_gate_on_a_spec("full", "spec/130", &["--full"], "all")]
#[case::the_owners_full_gate_on_documents("docs", "change", &["--full"], "all")]
#[case::the_owners_full_gate_on_a_change_no_test_reads("quick", "change", &["--full"], "all")]
fn only_the_owners_full_option_takes_the_full_gate(
    #[case] affected: &str,
    #[case] branch: &str,
    #[case] options: &[&str],
    #[case] form: &str,
) {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let lazyfs = full_gate_with_lazyfs(&stand_in);
    std::fs::write(stand_in.join("gate"), affected).unwrap();
    std::fs::write(stand_in.join("branch"), branch).unwrap();
    let mut variables = vec![("GOODFETCH_GATE_MIN_FREE_GB", "0")];
    if form == "all" {
        variables.push(("GOODFETCH_LAZYFS", lazyfs.to_str().unwrap()));
    }

    let run = merge_with(&workspace, &stand_in, options, &variables);

    assert!(
        !run.calls
            .iter()
            .any(|call| call.starts_with("gh api graphql ") && !call.contains("--paginate")),
        "{:?}",
        run.calls
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    assert_eq!(forms(&run), [form], "{}", run.stdout);
}

/// A quick merge of a change a test reads is never recorded as a full one:
/// the gate's log and the merge's message name the quick gate, say why it
/// ran, and say what did not run.
#[test]
fn a_quick_merge_of_a_change_a_test_reads_says_what_it_did_not_run() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("gate"), "full").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let said = A_TEST_READS_THE_CHANGE;
    let merged = run
        .calls
        .iter()
        .find(|call| call.starts_with("gh pr merge "))
        .unwrap();
    assert!(
        merged.contains(&format!(
            "--body Merged on the local gate: {said} passed at {head}."
        )),
        "{merged}"
    );
    assert!(
        run.stdout.contains(&format!("The gate is {said}")),
        "{}",
        run.stdout
    );
}

/// A gate says in its log and in the merge's message which gate ran and why.
/// The backstop tells a merge a full gate passed, which leaves a record, from a
/// quick gate's, which leaves none, by the message's first words (`xtask gate
/// compare`, as `gate::FULL_GATE_MERGE` quotes them), so the reason comes
/// after them. A full gate names the owner's `--full`, so a full gate nobody
/// asked for shows in its log.
#[rstest]
#[case::the_owners_full_gate(
    "full",
    &["--full"],
    "`just pre-merge all` (the owner asked for it with `--full`)"
)]
#[case::a_change_no_test_reads(
    "quick",
    &[],
    "`just pre-merge quick` (no test, benchmark, model, container or Evaluation reads the change)"
)]
#[case::t2_observe_ramp(
    "full",
    &["--observe-t2"],
    "`just pre-merge t2` (a test reads the change; T2 no-new-red ratchet mode with `--observe-t2` observation window, D2; full-gate-only steps such as perf, visual, Linux-only and heavy tests run only when the owner asks for `--full`)"
)]
#[case::the_owners_quick_gate(
    "full",
    &["--quick=owner-approved hotfix"],
    "`just pre-merge quick` (the owner asked for it with `--quick`, reason: owner-approved hotfix; running T1 quick checks without T2 integration suites, 20x stress or smoke journeys)"
)]
fn a_gate_says_which_gate_ran_and_why(
    #[case] affected: &str,
    #[case] options: &[&str],
    #[case] said: &str,
) {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let lazyfs = full_gate_with_lazyfs(&stand_in);
    std::fs::write(stand_in.join("gate"), affected).unwrap();

    let run = merge_with(
        &workspace,
        &stand_in,
        options,
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_LAZYFS", lazyfs.to_str().unwrap()),
        ],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let merged = run
        .calls
        .iter()
        .find(|call| call.starts_with("gh pr merge "))
        .unwrap();
    assert!(
        merged.contains(&format!("--body Merged on the local gate: {said}")),
        "{merged}"
    );
    assert!(
        run.stdout.contains(&format!("The gate is {said}")),
        "{}",
        run.stdout
    );
}

/// No count sends a change to the full gate (ADR 0135's note of 2026-11-14,
/// which ended the tenth change's full gate of its amendment of 2026-11-10,
/// and its note of 2026-11-26: only the owner's `--full`): however many
/// changes a test reads merged on the quick gate before it, a change a test
/// reads takes the quick gate, from a branch that is no spec's or from a
/// spec's, and its gate's log and its merge's message announce no full gate
/// to come.
#[rstest]
#[case::after_nine_such_merges(9, "change")]
#[case::after_twelve_such_merges(12, "change")]
#[case::a_specs_after_nine(9, "spec/130")]
fn no_count_of_quick_merges_sends_a_change_to_the_full_gate(
    #[case] merged_on_the_quick_gate: usize,
    #[case] branch: &str,
) {
    let (workspace, head) = pull_request_after(merged_on_the_quick_gate);
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("gate"), "full").unwrap();
    std::fs::write(stand_in.join("branch"), branch).unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    assert_eq!(forms(&run), ["t2"], "{}", run.stdout);
    let merged = run
        .calls
        .iter()
        .find(|call| call.starts_with("gh pr merge "))
        .unwrap();
    assert!(!merged.contains("tenth"), "{merged}");
    assert!(!run.stdout.contains("tenth"), "{}", run.stdout);
}

/// The forms of `just pre-merge` a gate ran, in order.
fn forms(run: &Run) -> Vec<&str> {
    run.calls
        .iter()
        .filter_map(|call| call.strip_prefix("just pre-merge "))
        .collect()
}

/// `--past-cap`, `--full`, `--quick`, and `--observe-t2` are the gate's
/// options, in any order, and any other or mutually exclusive combination is
/// refused before the gate starts.
#[rstest]
#[case::past_cap(&["--past-cap"], Some(0), "t2")]
#[case::observe_t2(&["--observe-t2"], Some(0), "t2")]
#[case::no_resume(&["--no-resume"], Some(0), "t2")]
#[case::quick(&["--quick=urgent-doc-fix"], Some(0), "quick")]
#[case::quick_after_past_cap(&["--past-cap", "--quick=urgent-doc-fix"], Some(0), "quick")]
#[case::past_cap_after_quick(&["--quick=urgent-doc-fix", "--past-cap"], Some(0), "quick")]
#[case::quick_missing_reason(&["--quick"], Some(2), "")]
#[case::quick_empty_reason(&["--quick="], Some(2), "")]
#[case::quick_whitespace_reason(&["--quick=   "], Some(2), "")]
#[case::full(&["--full"], Some(0), "all")]
#[case::full_after_past_cap(&["--past-cap", "--full"], Some(0), "all")]
#[case::past_cap_after_full(&["--full", "--past-cap"], Some(0), "all")]
#[case::full_and_quick(&["--full", "--quick=urgent-doc-fix"], Some(2), "")]
#[case::quick_and_full(&["--quick=urgent-doc-fix", "--full"], Some(2), "")]
#[case::quick_and_observe_t2(&["--quick=urgent-doc-fix", "--observe-t2"], Some(2), "")]
#[case::observe_t2_and_quick(&["--observe-t2", "--quick=urgent-doc-fix"], Some(2), "")]
#[case::unknown(&["--fast"], Some(2), "")]
#[case::unknown_after_a_known_one(&["--past-cap", "--fast"], Some(2), "")]
#[case::unknown_after_full(&["--full", "--fast"], Some(2), "")]
fn past_cap_and_full_are_the_gates_options(
    #[case] options: &[&str],
    #[case] code: Option<i32>,
    #[case] form: &str,
) {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let lazyfs = full_gate_with_lazyfs(&stand_in);
    std::fs::write(stand_in.join("branch"), "change").unwrap();

    let run = merge_with(
        &workspace,
        &stand_in,
        options,
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_LAZYFS", lazyfs.to_str().unwrap()),
        ],
    );

    assert_eq!(run.code, code, "{}{}", run.stdout, run.stderr);
    let gates: Vec<&str> = run
        .calls
        .iter()
        .filter_map(|call| call.strip_prefix("just pre-merge "))
        .collect();
    let expected: Vec<&str> = form.split(' ').filter(|form| !form.is_empty()).collect();
    assert_eq!(gates, expected);
}

/// A `T2` merge of a change a test reads builds the test binaries and runs
/// `stress`, so it saves fresh stress listings for the merged head rather than
/// reusing stale base listings (`D2`, spec `#4187` / `#4212`).
#[test]
fn a_quick_merge_of_a_change_a_test_reads_hands_no_listings_to_the_merge() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("gate"), "full").unwrap();
    std::fs::write(stand_in.join("merges-as"), &head).unwrap();
    std::fs::write(stand_in.join("base-listings"), "").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    assert!(
        run.calls
            .iter()
            .any(|call| call.contains("stress listings")),
        "T2 gate builds test binaries and saves fresh stress listings: {:?}",
        run.calls
    );
    assert!(
        run.stdout.contains("Saved the stress listings of"),
        "{}",
        run.stdout
    );
}

/// A stand-in LazyFS build, which a full gate on Linux needs, for a change a
/// test reads.
fn full_gate_with_lazyfs(stand_in: &Path) -> PathBuf {
    std::fs::write(stand_in.join("gate"), "full").unwrap();
    let lazyfs = stand_in.join("lazyfs");
    std::fs::write(&lazyfs, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&lazyfs, std::fs::Permissions::from_mode(0o755)).unwrap();
    lazyfs
}

/// The read only marks figures accepted in the table, and no figure past its
/// threshold fails (ADR 0134): GitHub's API being down leaves the verdict to
/// the gate's steps.
#[test]
fn a_full_gate_runs_its_steps_when_the_pull_requests_acceptance_cannot_be_read() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let lazyfs = full_gate_with_lazyfs(&stand_in);
    std::fs::write(stand_in.join("acceptance-unread"), "").unwrap();

    let run = full_merge(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_LAZYFS", lazyfs.to_str().unwrap()),
        ],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    call(&run, "just pre-merge all");
    call(&run, "gh pr merge");
    // `just perf` would fail on a file that was never written, after every
    // other host step: the gate gets no such file to read.
    assert!(
        !run.calls.iter().any(|call| call.starts_with("acceptance ")),
        "{:?}",
        run.calls
    );
}

/// A read that worked hands `just perf` the file it wrote.
#[test]
fn a_full_gate_hands_its_steps_the_pull_requests_acceptance() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let lazyfs = full_gate_with_lazyfs(&stand_in);

    let run = full_merge(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_LAZYFS", lazyfs.to_str().unwrap()),
        ],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    assert!(
        run.calls[call(&run, "acceptance ")].ends_with("/target/perf-pull-request.json"),
        "{:?}",
        run.calls
    );
    // The gate builds the head's lockfile as committed, never one Cargo
    // rewrote.
    let unlocked: Vec<&String> = run
        .calls
        .iter()
        .filter(|call| call.starts_with("cargo ") && !call.contains(" --locked "))
        .collect();
    assert!(unlocked.is_empty(), "{unlocked:?}");
}

/// The plan only names the earlier run the merge's message credits, and a
/// dirty tree's gate leaves none.
#[test]
fn a_green_full_gate_merges_without_a_plan_to_read() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let lazyfs = full_gate_with_lazyfs(&stand_in);
    std::fs::write(stand_in.join("no-plan"), "").unwrap();

    let run = full_merge(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_LAZYFS", lazyfs.to_str().unwrap()),
        ],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    call(&run, "gh pr merge");
}

/// Runs a full gate on `head` to its end, its merge a commit with `merged_as`'s
/// tree, and answers what the merge left in `main`.
fn full_gate_merging_as(workspace: &Workspace, stand_in: &Path, merged_as: &str) -> (Run, String) {
    let lazyfs = full_gate_with_lazyfs(stand_in);
    std::fs::write(stand_in.join("merges-as"), merged_as).unwrap();
    let run = full_merge(
        workspace,
        stand_in,
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_LAZYFS", lazyfs.to_str().unwrap()),
        ],
    );
    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let merged = workspace.git(&["rev-parse", "refs/heads/main"]);
    (run, merged.trim().to_owned())
}

fn listings(workspace: &Workspace) -> PathBuf {
    gate_worktree(workspace).join("target/stress-listings")
}

/// The next stress run calls a test new when its base's listing lacks it, so
/// the listing of the merge's tree is filed under the merge, the base the next
/// gate reads.
#[test]
fn a_full_gate_files_its_listings_under_the_merge_it_made() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);

    let (run, merged) = full_gate_merging_as(&workspace, &stand_in, &head);

    assert_ne!(merged, head);
    assert!(
        listings(&workspace).join(&merged).join("listed").is_file(),
        "{}",
        run.stdout
    );
    assert!(!listings(&workspace).join(&head).exists());
    // H1-A: verified merge commit CAS-advances merge-gate HEAD from PR head to merged commit.
    let gate_head = Command::new("git")
        .args([
            "-C",
            gate_worktree(&workspace).to_str().unwrap(),
            "rev-parse",
            "HEAD",
        ])
        .output()
        .unwrap();
    assert!(gate_head.status.success());
    assert_eq!(
        String::from_utf8_lossy(&gate_head.stdout).trim(),
        merged,
        "merge-gate HEAD must CAS-advance to the verified merge commit:\n{}{}",
        run.stdout,
        run.stderr
    );
}

/// A base that moved during the gate gives the merge a tree the listing never
/// saw: filed under it, a test only the moved base holds would read as old, and
/// no stress run would repeat it.
#[test]
fn a_merge_with_another_tree_than_the_head_gets_no_listings() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);

    let (run, _) = full_gate_merging_as(&workspace, &stand_in, "refs/heads/main");

    assert!(!listings(&workspace).exists());
    assert!(
        !run.calls
            .iter()
            .any(|call| call.contains("stress listings")),
        "{:?}",
        run.calls
    );
    assert!(
        run.stdout
            .contains("the next stress run lists its base from a checkout"),
        "{}",
        run.stdout
    );
    // H1-A: merge commit whose tree diverges from $head must NOT advance merge-gate HEAD.
    let gate_head = Command::new("git")
        .args([
            "-C",
            gate_worktree(&workspace).to_str().unwrap(),
            "rev-parse",
            "HEAD",
        ])
        .output()
        .unwrap();
    assert!(gate_head.status.success());
    assert_eq!(
        String::from_utf8_lossy(&gate_head.stdout).trim(),
        head,
        "merge-gate HEAD must remain at $head when merge commit tree mismatches:\n{}{}",
        run.stdout,
        run.stderr
    );
}

#[test]
fn a_listing_that_fails_after_the_merge_leaves_none_and_only_warns() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("listing-fails"), "").unwrap();

    let (run, merged) = full_gate_merging_as(&workspace, &stand_in, &head);

    assert!(!listings(&workspace).join(&merged).exists());
    assert!(!listings(&workspace).join(&head).exists());
    assert!(
        run.stdout
            .contains("the next stress run lists its base from a checkout"),
        "{}",
        run.stdout
    );
}

/// No test reads a quick gate's change, so the listing of its base is copied
/// to the merge (preserving the base commit's listings without hard links).
/// A gate that holds none says so and files nothing.
#[rstest]
#[case::with_its_bases(true)]
#[case::without_them(false)]
fn a_quick_gate_hands_its_bases_listings_to_the_merge(#[case] saved: bool) {
    use std::os::unix::fs::MetadataExt as _;

    let (workspace, head) = pull_request();
    let base_tip = workspace
        .git(&["rev-parse", "refs/heads/main"])
        .trim()
        .to_owned();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("merges-as"), &head).unwrap();
    if saved {
        std::fs::write(stand_in.join("base-listings"), "").unwrap();
    }

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let merged = workspace
        .git(&["rev-parse", "refs/heads/main"])
        .trim()
        .to_owned();
    let merged_file = listings(&workspace).join(&merged).join("listed");
    assert_eq!(merged_file.is_file(), saved, "{}{}", run.stdout, run.stderr);
    if saved {
        let base_file = listings(&workspace).join(&base_tip).join("listed");
        assert!(
            base_file.is_file(),
            "quick/docs merge must preserve base_tip listings at {}",
            base_file.display()
        );
        assert_ne!(
            std::fs::metadata(&merged_file).unwrap().ino(),
            std::fs::metadata(&base_file).unwrap().ino(),
            "quick/docs merge must use plain copy (distinct inodes), never hard links"
        );
    }
    assert_eq!(
        run.stdout
            .contains("the next stress run lists its base from a checkout"),
        !saved,
        "{}",
        run.stdout
    );
}

/// Custom `CARGO_TARGET_DIR` is honored for post-merge stress-listings
/// maintenance, `quick` with `affected == full` removes only `$merged`, and
/// `quick`/`docs` copies preserve `$base_tip` without hard links and prune
/// older commit folders (`R-6b`, `X-26`, `#4526`).
#[test]
fn stress_listings_honors_cargo_target_dir_and_copies_atomically_with_pruning() {
    use std::os::unix::fs::MetadataExt as _;

    let older_sha = "1111111111111111111111111111111111111111";

    // (a) `quick` with `affected == full` removes only `$merged`, preserving `$base_tip` & `$older_sha`
    // under a custom `CARGO_TARGET_DIR`.
    {
        let (workspace, head) = pull_request();
        let base_tip = workspace
            .git(&["rev-parse", "refs/heads/main"])
            .trim()
            .to_owned();
        let stand_in = stand_ins(&workspace, &head);
        let custom_target = workspace.path().join("custom-target-a");
        let custom_listings = custom_target.join("stress-listings");
        std::fs::create_dir_all(custom_listings.join(older_sha)).unwrap();
        std::fs::write(custom_listings.join(older_sha).join("listed"), b"older").unwrap();
        std::fs::create_dir_all(custom_listings.join(&base_tip)).unwrap();
        std::fs::write(custom_listings.join(&base_tip).join("listed"), b"base").unwrap();
        std::fs::write(stand_in.join("gate"), "full").unwrap();
        std::fs::write(stand_in.join("merges-as"), &head).unwrap();

        let target_str = custom_target.to_str().unwrap();
        let run = merge_with(
            &workspace,
            &stand_in,
            &["--quick=custom-target-test"],
            &[
                ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
                ("CARGO_TARGET_DIR", target_str),
            ],
        );
        assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
        let merged = workspace
            .git(&["rev-parse", "refs/heads/main"])
            .trim()
            .to_owned();
        assert!(!custom_listings.join(&merged).exists());
        assert!(custom_listings.join(&base_tip).join("listed").is_file());
        assert!(custom_listings.join(older_sha).join("listed").is_file());
        assert!(!listings(&workspace).exists());
    }

    // (b) `quick` merge under custom `CARGO_TARGET_DIR` copies `$base_tip` -> `$merged`
    // atomically without hard links, preserves `$base_tip`, leaves no `.stage-*` dir,
    // and prunes excess older directories to 5 extras.
    {
        let (workspace, head) = pull_request();
        let base_tip = workspace
            .git(&["rev-parse", "refs/heads/main"])
            .trim()
            .to_owned();
        let stand_in = stand_ins(&workspace, &head);
        let custom_target = workspace.path().join("custom-target-b");
        let custom_listings = custom_target.join("stress-listings");
        std::fs::create_dir_all(custom_listings.join(&base_tip)).unwrap();
        std::fs::write(custom_listings.join(&base_tip).join("listed"), b"base").unwrap();
        for idx in 0..7u8 {
            let sha = format!("{idx:040x}");
            let dir = custom_listings.join(&sha);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("listed"), b"old").unwrap();
        }
        std::fs::write(stand_in.join("merges-as"), &head).unwrap();

        let target_str = custom_target.to_str().unwrap();
        let run = merge(
            &workspace,
            &stand_in,
            &[
                ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
                ("CARGO_TARGET_DIR", target_str),
            ],
        );
        assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
        let merged = workspace
            .git(&["rev-parse", "refs/heads/main"])
            .trim()
            .to_owned();
        let merged_file = custom_listings.join(&merged).join("listed");
        let base_file = custom_listings.join(&base_tip).join("listed");
        assert!(merged_file.is_file(), "{}{}", run.stdout, run.stderr);
        assert!(base_file.is_file(), "base_tip listings must be preserved");
        assert_ne!(
            std::fs::metadata(&merged_file).unwrap().ino(),
            std::fs::metadata(&base_file).unwrap().ino(),
            "copy must not use hard links"
        );
        let entries: Vec<String> = std::fs::read_dir(&custom_listings)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !entries.iter().any(|name| name.starts_with(".stage-")),
            "no staging directory may remain: {entries:?}"
        );
        // Kept: `$merged` + `$base_tip` + 5 newest extras = 7 directories.
        assert_eq!(
            entries.len(),
            7,
            "prune_stress_listings must retain merged + base_tip + 5 extras: {entries:?}"
        );
    }
}

/// Both `quick` copy failure and `t2`/full listing generation failure scope
/// cleanup to `$merged` / `$head`, preserving `$base_tip` and older commit
/// listings under custom `CARGO_TARGET_DIR` (`R-6b`, `X-26`, `#4526`).
#[test]
fn stress_listings_failure_branches_preserve_base_and_older_commits_under_cargo_target_dir() {
    let older_sha = "1111111111111111111111111111111111111111";

    // (a) `quick` copy failure (unreadable file inside `$base_tip`) leaves `$base_tip` and
    // `$older_sha` intact, removes `$merged`, and leaks no `.stage-*` directory.
    {
        let (workspace, head) = pull_request();
        let base_tip = workspace
            .git(&["rev-parse", "refs/heads/main"])
            .trim()
            .to_owned();
        let stand_in = stand_ins(&workspace, &head);
        let custom_target = workspace.path().join("custom-target-c");
        let custom_listings = custom_target.join("stress-listings");
        std::fs::create_dir_all(custom_listings.join(older_sha)).unwrap();
        std::fs::write(custom_listings.join(older_sha).join("listed"), b"older").unwrap();
        std::fs::create_dir_all(custom_listings.join(&base_tip)).unwrap();
        std::fs::write(custom_listings.join(&base_tip).join("listed"), b"base").unwrap();
        let blocked = custom_listings.join(&base_tip).join("unreadable");
        std::fs::write(&blocked, b"secret").unwrap();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::write(stand_in.join("merges-as"), &head).unwrap();

        let target_str = custom_target.to_str().unwrap();
        let run = merge(
            &workspace,
            &stand_in,
            &[
                ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
                ("CARGO_TARGET_DIR", target_str),
            ],
        );
        // Restore mode before assertions so TempDir cleanup always succeeds.
        let _ = std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o644));
        assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
        let merged = workspace
            .git(&["rev-parse", "refs/heads/main"])
            .trim()
            .to_owned();
        assert!(!custom_listings.join(&merged).exists());
        assert!(custom_listings.join(&base_tip).join("listed").is_file());
        assert!(custom_listings.join(older_sha).join("listed").is_file());
        let entries: Vec<String> = std::fs::read_dir(&custom_listings)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !entries.iter().any(|name| name.starts_with(".stage-")),
            "failed copy must clean up staging directory: {entries:?}"
        );
        assert!(
            run.stdout
                .contains("the next stress run lists its base from a checkout"),
            "{}",
            run.stdout
        );
    }

    // (b) `t2`/full listing generation failure removes partial `$head` and `$merged` while
    // preserving `$base_tip` and `$older_sha` under custom `CARGO_TARGET_DIR`.
    {
        let (workspace, head) = pull_request();
        let base_tip = workspace
            .git(&["rev-parse", "refs/heads/main"])
            .trim()
            .to_owned();
        let stand_in = stand_ins(&workspace, &head);
        let custom_target = workspace.path().join("custom-target-d");
        let custom_listings = custom_target.join("stress-listings");
        std::fs::create_dir_all(custom_listings.join(older_sha)).unwrap();
        std::fs::write(custom_listings.join(older_sha).join("listed"), b"older").unwrap();
        std::fs::create_dir_all(custom_listings.join(&base_tip)).unwrap();
        std::fs::write(custom_listings.join(&base_tip).join("listed"), b"base").unwrap();
        std::fs::write(stand_in.join("gate"), "full").unwrap();
        std::fs::write(stand_in.join("merges-as"), &head).unwrap();
        std::fs::write(stand_in.join("listing-fails"), "").unwrap();

        let target_str = custom_target.to_str().unwrap();
        let run = merge(
            &workspace,
            &stand_in,
            &[
                ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
                ("CARGO_TARGET_DIR", target_str),
            ],
        );
        assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
        let merged = workspace
            .git(&["rev-parse", "refs/heads/main"])
            .trim()
            .to_owned();
        assert!(!custom_listings.join(&merged).exists());
        assert!(!custom_listings.join(&head).exists());
        assert!(custom_listings.join(&base_tip).join("listed").is_file());
        assert!(custom_listings.join(older_sha).join("listed").is_file());
    }
}

/// Starts `merge_command`, its output in the file it answers with.
fn merge_writing_to_a_file(workspace: &Workspace, stand_in: &Path) -> (Child, PathBuf) {
    let output = stand_in.join("caller-output");
    let caller = merge_command(workspace, stand_in, &[("GOODFETCH_GATE_MIN_FREE_GB", "0")])
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(&output).unwrap())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    (caller, output)
}

/// Who holds the backstop's worktree, as its lock folder says it.
#[derive(Clone, Copy)]
enum HeldBy {
    /// A test-health run, which marks the lock it takes.
    TestHealth,
    /// The backstop's own run, in its full run.
    Backstop,
    /// The backstop's own run, which lets the gate of this process, running
    /// when it started, end first.
    BackstopWaitingFor(&'static str),
}

fn backstop_lock(workspace: &Workspace) -> PathBuf {
    workspace
        .path()
        .join(".claude/worktrees/gate-backstop.lock")
}

/// Leaves the backstop's worktree held by process `holder`, as `held` says.
fn hold_the_backstops_worktree(workspace: &Workspace, holder: &str, held: HeldBy) {
    let lock = backstop_lock(workspace);
    std::fs::create_dir_all(&lock).unwrap();
    std::fs::write(lock.join("pid"), holder).unwrap();
    match held {
        HeldBy::TestHealth => std::fs::write(lock.join("test-health"), "").unwrap(),
        HeldBy::Backstop => {}
        HeldBy::BackstopWaitingFor(gate) => {
            std::fs::write(lock.join("waits-for"), gate).unwrap();
        }
    }
}

/// A process that lives until the test ends it, to hold a lock.
fn holder() -> Child {
    Command::new("sleep")
        .arg("600")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// A test-health run takes the host's cores for hours, and on 2026-11-08 a
/// gate beside one failed on the load; the backstop's full run is a second
/// gate's worth of suites (ADR 0135's amendment of 2026-11-10). The gate says
/// which it waits for, starts no step until that run ends, then runs as
/// usual. A backstop that waits for an earlier gate was there first, so the
/// gate waits for it too.
#[rstest]
#[case::a_test_health_run(HeldBy::TestHealth, "the test-health run")]
#[case::the_backstop(HeldBy::Backstop, "the backstop")]
#[case::the_backstop_waiting_for_an_earlier_gate(
    HeldBy::BackstopWaitingFor(NO_PROCESS),
    "the backstop"
)]
fn a_gate_waits_for_the_run_in_the_backstops_worktree_and_says_so(
    #[case] held: HeldBy,
    #[case] named: &str,
) {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let mut run = holder();
    hold_the_backstops_worktree(&workspace, &run.id().to_string(), held);
    let (mut caller, output) = merge_writing_to_a_file(&workspace, &stand_in);
    let waiting = format!("Waiting for {named}, process {}", run.id());

    until("the gate's word that it waits", || {
        std::fs::read_to_string(&output).is_ok_and(|text| text.contains(&waiting))
    });

    let before_the_end = calls(&stand_in);
    run.kill().unwrap();
    run.wait().unwrap();
    until_the_gate_merged(&workspace, &stand_in);
    assert!(
        !before_the_end
            .iter()
            .any(|call| call.starts_with("just pre-merge")),
        "{before_the_end:?}"
    );
    assert!(caller.wait().unwrap().success());
}

/// The nightly fuzzing gives way to a gate (ci/fuzz-nightly.sh): the gate
/// tells the job holding its lock to stop and starts no step until it ended,
/// however long its stop takes.
#[test]
fn a_gate_stops_the_nightly_fuzzing_and_waits_for_its_stop() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let hold = stand_in.join("fuzzing-hold");
    let stopping = stand_in.join("fuzzing-stopping");
    std::fs::write(&hold, "").unwrap();
    let mut fuzzing = Started::spawn(
        Command::new("bash")
            .arg("-c")
        .arg(format!(
            r#"trap 'echo >"{stopping}"; while [ -f "{hold}" ]; do sleep 0.02; done; exit 143' TERM
while :; do sleep 0.02; done"#,
            stopping = stopping.display(),
            hold = hold.display(),
        ))
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    );
    let lock = workspace.path().join(".claude/worktrees/fuzz-nightly.lock");
    std::fs::create_dir_all(&lock).unwrap();
    std::fs::write(lock.join("pid"), fuzzing.id().to_string()).unwrap();
    let (mut caller, output) = merge_writing_to_a_file(&workspace, &stand_in);

    until("the fuzzing's stop", || stopping.exists());
    until("the gate's word that it stops the fuzzing", || {
        std::fs::read_to_string(&output).is_ok_and(|text| {
            text.contains(&format!(
                "Stopping the nightly fuzzing, process {}",
                fuzzing.id()
            ))
        })
    });
    let before_the_end = calls(&stand_in);
    std::fs::remove_file(&hold).unwrap();
    let ended = fuzzing.wait();

    until_the_gate_merged(&workspace, &stand_in);
    assert_eq!(ended.code(), Some(143));
    assert!(
        !before_the_end
            .iter()
            .any(|call| call.starts_with("just pre-merge")),
        "{before_the_end:?}"
    );
    assert!(caller.wait().unwrap().success());
}

/// A backstop that found this gate running lets it end first and says so in
/// its lock, so the two never wait for each other: the gate goes on while the
/// backstop still holds its worktree.
#[test]
fn a_gate_goes_first_once_the_backstop_says_it_waits_for_it() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let mut backstop = holder();
    hold_the_backstops_worktree(&workspace, &backstop.id().to_string(), HeldBy::Backstop);
    let (mut caller, output) = merge_writing_to_a_file(&workspace, &stand_in);
    until("the gate's word that it waits", || {
        std::fs::read_to_string(&output).is_ok_and(|text| text.contains("Waiting for the backstop"))
    });

    let gate = std::fs::read_to_string(gate_lock(&workspace).join("pid")).unwrap();
    std::fs::write(backstop_lock(&workspace).join("waits-for"), gate.trim()).unwrap();

    until_the_gate_merged(&workspace, &stand_in);
    assert!(caller.wait().unwrap().success());
    assert!(runs(&backstop.id().to_string()));
    backstop.kill().unwrap();
    backstop.wait().unwrap();
}

/// A gate behind a backstop can wait for hours, and its pull request may be
/// pushed meanwhile. The gate reads the pull request once its wait has ended,
/// so it judges and merges the head the pull request then has, not one read
/// before the wait, which `gh pr merge` would refuse after a whole gate.
#[test]
fn a_gate_judges_the_head_its_pull_request_has_once_its_wait_ends() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let mut backstop = holder();
    hold_the_backstops_worktree(&workspace, &backstop.id().to_string(), HeldBy::Backstop);
    let (mut caller, output) = merge_writing_to_a_file(&workspace, &stand_in);
    until("the gate's word that it waits", || {
        std::fs::read_to_string(&output).is_ok_and(|text| text.contains("Waiting for the backstop"))
    });
    workspace.write("change.txt", b"a later change\n");
    workspace.git(&["add", "change.txt"]);
    workspace.git(&["commit", "--quiet", "--message", "A later change"]);
    let pushed = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    workspace.git(&["update-ref", &format!("refs/pull/{NUMBER}/head"), &pushed]);
    std::fs::write(stand_in.join("pushed"), &pushed).unwrap();

    backstop.kill().unwrap();
    backstop.wait().unwrap();
    until_the_gate_merged(&workspace, &stand_in);

    assert!(caller.wait().unwrap().success());
    let merged: Vec<String> = calls(&stand_in)
        .into_iter()
        .filter(|call| call.starts_with("gh pr merge"))
        .collect();
    assert_eq!(merged.len(), 1, "{merged:?}");
    assert!(
        merged[0].contains(&format!("--match-head-commit {pushed}")),
        "{merged:?}"
    );
    let said = std::fs::read_to_string(&output).unwrap();
    assert!(
        said.contains(&format!(
            "Running the local gate (quick) on #{NUMBER} at {pushed}"
        )),
        "{said}"
    );
}

/// A lock names when its holder started, beside its process ID. A process
/// that took a dead run's number, as one may after a reboot, started at
/// another time: it holds no gate up, where the number alone would have kept
/// the gate waiting for ever.
#[test]
fn a_process_that_took_a_dead_runs_number_holds_no_gate_up() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    hold_the_backstops_worktree(
        &workspace,
        &std::process::id().to_string(),
        HeldBy::Backstop,
    );
    std::fs::write(
        backstop_lock(&workspace).join("started"),
        "Thu Jan  1 00:00:00 1970\n",
    )
    .unwrap();

    let (mut caller, output) = merge_writing_to_a_file(&workspace, &stand_in);

    until_the_gate_merged(&workspace, &stand_in);
    assert!(caller.wait().unwrap().success());
    let said = std::fs::read_to_string(&output).unwrap();
    assert!(!said.contains("Waiting for"), "{said}");
}

/// A lock that names its holder's true start, as the scripts write it, reads
/// as held: here the real `gate_worktree_lock` takes the backstop's worktree
/// for a process that then lives on, and the gate waits for that process.
#[test]
fn a_lock_naming_its_holders_true_start_holds_a_gate_up() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let take_the_lock = format!(
        "gate_worktree_name=gate-backstop; source '{}'; gate_worktree_lock; exec sleep 600",
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../ci/gate-worktree.sh")
            .display()
    );
    let mut backstop = workspace
        .command("bash")
        .args(["-c", &take_the_lock])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    until("the backstop's lock", || {
        std::fs::read_to_string(backstop_lock(&workspace).join("pid"))
            .is_ok_and(|process| process.trim() == backstop.id().to_string())
    });
    let (mut caller, output) = merge_writing_to_a_file(&workspace, &stand_in);
    let waiting = format!("Waiting for the backstop, process {}", backstop.id());

    until("the gate's word that it waits", || {
        std::fs::read_to_string(&output).is_ok_and(|text| text.contains(&waiting))
    });

    backstop.kill().unwrap();
    backstop.wait().unwrap();
    until_the_gate_merged(&workspace, &stand_in);
    assert!(caller.wait().unwrap().success());
}

/// A start that cannot be told, on either side, makes no lock stale: a live
/// lock read as stale would let two suites run together unseen, while a dead
/// one read as live makes a caller wait in sight, and its holder's number is
/// checked again each second. Only two readings that differ are another
/// process. Here the lock names no start, and the gate still waits.
#[test]
fn a_lock_whose_holders_start_cannot_be_told_is_judged_by_its_process() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let mut backstop = holder();
    hold_the_backstops_worktree(&workspace, &backstop.id().to_string(), HeldBy::Backstop);
    std::fs::write(backstop_lock(&workspace).join("started"), "").unwrap();
    let (mut caller, output) = merge_writing_to_a_file(&workspace, &stand_in);
    let waiting = format!("Waiting for the backstop, process {}", backstop.id());

    until("the gate's word that it waits", || {
        std::fs::read_to_string(&output).is_ok_and(|text| text.contains(&waiting))
    });

    backstop.kill().unwrap();
    backstop.wait().unwrap();
    until_the_gate_merged(&workspace, &stand_in);
    assert!(caller.wait().unwrap().success());
}

/// A pull request the gate will refuse is refused at once, before the gate
/// takes its lock and waits: behind a backstop the wait can last hours, and a
/// refusal should cost nothing. The gate reads the pull request again once a
/// wait has ended.
#[rstest]
#[case::closed("state", "CLOSED\tfalse", "is CLOSED, not open")]
#[case::a_draft("state", "OPEN\ttrue", "is a draft")]
#[case::closing_an_issue_no_line_names("closes", "12\n", "#12: GitHub closes it")]
fn a_pull_request_the_gate_refuses_is_refused_before_any_wait(
    #[case] file: &str,
    #[case] content: &str,
    #[case] refusal: &str,
) {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join(file), content).unwrap();
    let mut backstop = holder();
    hold_the_backstops_worktree(&workspace, &backstop.id().to_string(), HeldBy::Backstop);

    let (mut caller, output) = merge_writing_to_a_file(&workspace, &stand_in);
    until("the gate's refusal", || {
        std::fs::read_to_string(&output).is_ok_and(|text| text.contains(refusal))
    });
    let code = caller.wait().unwrap().code();
    let backstop_still_runs = runs(&backstop.id().to_string());
    backstop.kill().unwrap();
    backstop.wait().unwrap();

    assert_eq!(code, Some(1));
    assert!(backstop_still_runs);
    let said = std::fs::read_to_string(&output).unwrap();
    assert!(!said.contains("Waiting for"), "{said}");
    assert!(!gate_lock(&workspace).exists());
}

/// A run that died left its lock and its marks behind: it holds no gate up,
/// and the gate does not say it waits.
#[rstest]
#[case::a_test_health_run(HeldBy::TestHealth)]
#[case::the_backstop(HeldBy::Backstop)]
#[case::the_backstop_while_it_waited(HeldBy::BackstopWaitingFor(NO_PROCESS))]
fn a_gate_waits_for_no_run_that_died(#[case] held: HeldBy) {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    hold_the_backstops_worktree(&workspace, NO_PROCESS, held);

    let (mut caller, output) = merge_writing_to_a_file(&workspace, &stand_in);

    until_the_gate_merged(&workspace, &stand_in);
    assert!(caller.wait().unwrap().success());
    let said = std::fs::read_to_string(&output).unwrap();
    assert!(!said.contains("Waiting for"), "{said}");
    assert!(!said.contains("Stopped"), "{said}");
}

/// [`pull_request_behind_main`] where the pull request branch also adds a
/// commit writing `"on pr\n"` to `pr_file` before `main` advances with
/// `main_file`.
fn pull_request_behind_main_with_files(
    pr_file: Option<&str>,
    main_file: &str,
    main_content: &[u8],
) -> (Workspace, String, String) {
    let (workspace, mut head) = pull_request();
    workspace.git(&["config", "user.name", "Gate host"]);
    workspace.git(&["config", "user.email", "gate@example.invalid"]);
    if let Some(file) = pr_file {
        workspace.git(&["switch", "--quiet", "change"]);
        workspace.write(file, b"on pr\n");
        commit_all(&workspace, "PR change");
        workspace
            .git(&["rev-parse", "HEAD"])
            .trim()
            .clone_into(&mut head);
        workspace.git(&["update-ref", &format!("refs/pull/{NUMBER}/head"), &head]);
    }
    workspace.git(&["switch", "--quiet", "main"]);
    workspace.write(main_file, main_content);
    commit_all(&workspace, "Another change");
    let tip = workspace.git(&["rev-parse", "main"]).trim().to_owned();
    workspace.git(&["switch", "--quiet", "--detach"]);
    (workspace, head, tip)
}

/// [`pull_request`] whose `main` then took a commit that writes `content` to
/// `file`, so the head no longer holds the base's tip; the checkout is left
/// on no branch, as the gate host's never has the pull request's branch out,
/// and with an identity of its own, as the gate host's has. Returns the
/// repository, the head and `main`'s tip.
fn pull_request_behind_main(file: &str, content: &[u8]) -> (Workspace, String, String) {
    pull_request_behind_main_with_files(None, file, content)
}

/// A pull request whose head lacks its base's tip is gated on, and merged
/// at, the merge of its head and that tip, which the gate makes and pushes
/// to the pull request's branch: no one has to merge `main` into it and wait
/// for its checks again first (the owner's decision of 2026-11-17, ADR 0135).
#[test]
fn a_head_without_its_bases_tip_is_gated_and_merged_with_it() {
    let (workspace, head, tip) = pull_request_behind_main("main.txt", b"on main\n");
    let stand_in = stand_ins(&workspace, &head);

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let merged = workspace
        .git(&["rev-parse", "refs/heads/change"])
        .trim()
        .to_owned();
    let parents = workspace.git(&["rev-list", "--parents", "-n", "1", &merged]);
    assert_eq!(parents.trim(), format!("{merged} {head} {tip}"));
    let files = workspace.git(&["ls-tree", "--name-only", &merged]);
    assert!(files.lines().any(|file| file == "change.txt"), "{files}");
    assert!(files.lines().any(|file| file == "main.txt"), "{files}");
    let affected = &run.calls[call(&run, "cargo run --quiet --locked --bin xtask -- affected")];
    assert!(affected.contains(&format!("--head {merged}")), "{affected}");
    let gh_merge = &run.calls[call(&run, "gh pr merge ")];
    assert!(
        gh_merge.contains(&format!("--match-head-commit {merged}")),
        "{gh_merge}"
    );
}

fn assert_clean_merge_skips_codegen(pr_file: Option<&str>, main_file: &str, expected_log: &str) {
    let (workspace, head, tip) =
        pull_request_behind_main_with_files(pr_file, main_file, b"on main\n");
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("codegen-writes"), "").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let merged = workspace
        .git(&["rev-parse", "refs/heads/change"])
        .trim()
        .to_owned();
    let parents = workspace.git(&["rev-list", "--parents", "-n", "1", &merged]);
    assert_eq!(parents.trim(), format!("{merged} {head} {tip}"));
    assert!(
        !run.calls.iter().any(|entry| entry == "just codegen"),
        "{:?}",
        run.calls
    );
    assert!(run.stdout.contains(expected_log), "{}", run.stdout);
}

/// On a clean merge with the base's tip where neither side touched an input of
/// `xtask codegen`, the gate skips `just codegen` and logs why, noting that
/// `xtask codegen --check` in `gate lint` still enforces the invariant
/// (ADR 0135's notes of 2026-11-29 and 2026-12-01, P5).
#[test]
fn a_clean_merge_without_codegen_inputs_skips_codegen() {
    assert_clean_merge_skips_codegen(
        None,
        "main.txt",
        "Neither side of the merge touched an input of `xtask codegen`: skipped `just codegen` (`xtask codegen --check` in `gate lint` still enforces the invariant)",
    );
}

/// On a clean merge with the base's tip where only the pull request side
/// touched an input of `xtask codegen`, the gate skips `just codegen` and logs
/// why, noting that `xtask codegen --check` in `gate lint` still enforces the
/// invariant (ADR 0135's note of 2026-12-01, P5).
#[test]
fn a_clean_merge_where_only_pr_touches_a_codegen_input_skips_codegen() {
    assert_clean_merge_skips_codegen(
        Some(CODEGEN_INPUT),
        "main.txt",
        "Only the pull request side of the merge touched an input of `xtask codegen` (main did not): skipped `just codegen` (`xtask codegen --check` in `gate lint` still enforces the invariant)",
    );
}

/// On a clean merge with the base's tip where only `main`'s side touched an
/// input of `xtask codegen`, the gate skips `just codegen` and logs why, noting
/// that `xtask codegen --check` in `gate lint` still enforces the invariant
/// (ADR 0135's note of 2026-12-01, P5).
#[test]
fn a_clean_merge_where_only_base_touches_a_codegen_input_skips_codegen() {
    assert_clean_merge_skips_codegen(
        None,
        CODEGEN_INPUT,
        "Only main's side of the merge touched an input of `xtask codegen` (the pull request did not): skipped `just codegen` (`xtask codegen --check` in `gate lint` still enforces the invariant)",
    );
}

/// When both the pull request side and `main`'s side of a clean merge with the
/// base's tip touched an input of `xtask codegen`, the gate runs `just codegen`
/// on the merge before pushing and gating it (ADR 0135's notes of 2026-11-26
/// and 2026-12-01, P5).
#[test]
fn a_merge_with_the_bases_tip_holds_what_codegen_writes_on_it() {
    let (workspace, head, tip) =
        pull_request_behind_main_with_files(Some(CODEGEN_INPUT), CODEGEN_INPUT_MAIN, b"on main\n");
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("codegen-writes"), "").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let merged = workspace
        .git(&["rev-parse", "refs/heads/change"])
        .trim()
        .to_owned();
    let parents = workspace.git(&["rev-list", "--parents", "-n", "1", &merged]);
    assert_eq!(parents.trim(), format!("{merged} {head} {tip}"));
    assert_eq!(
        workspace.git(&["show", &format!("{merged}:{GENERATED}/{WRITTEN}")]),
        "written again\n"
    );
    assert!(call(&run, "just codegen") < call(&run, "just pre-merge"));
}

/// If `xtask codegen --matching-inputs` fails on a clean merge, the gate errs
/// on the side of running `just codegen` rather than skipping it, and logs the
/// fail-open fallback.
#[test]
fn a_clean_merge_runs_codegen_when_input_detection_fails() {
    let (workspace, head, _) = pull_request_behind_main("main.txt", b"on main\n");
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("matching-inputs-fails"), "").unwrap();
    std::fs::write(stand_in.join("codegen-writes"), "").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    assert!(call(&run, "just codegen") < call(&run, "just pre-merge"));
    assert!(
        run.stdout.contains(
            "Could not determine whether the merge touched an input of `xtask codegen`: running `just codegen` to be safe"
        ),
        "{}",
        run.stdout
    );
}

/// [`pull_request_behind_main`] where the head wrote its own contents to
/// each of `changed` and `removed`, files it shares with `main`, and `main`
/// then wrote its own to each of `changed` and removed each of `removed`.
fn pull_request_conflicting_with_main(
    changed: &[&str],
    removed: &[&str],
) -> (Workspace, String, String) {
    let workspace = repository();
    let path = workspace.path().display().to_string();
    workspace.git(&["remote", "add", "origin", &path]);
    workspace.git(&["config", "user.name", "Gate host"]);
    workspace.git(&["config", "user.email", "gate@example.invalid"]);
    workspace.git(&["switch", "--quiet", "main"]);
    for file in changed.iter().chain(removed) {
        workspace.write(file, b"shared\n");
    }
    commit_all(&workspace, "Shared files");
    workspace.git(&["switch", "--quiet", "change"]);
    workspace.git(&["merge", "--quiet", "--ff-only", "main"]);
    for file in changed.iter().chain(removed) {
        workspace.write(file, b"the head's\n");
    }
    commit_all(&workspace, "A change");
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    workspace.git(&["update-ref", &format!("refs/pull/{NUMBER}/head"), &head]);
    workspace.git(&["switch", "--quiet", "main"]);
    for file in changed {
        workspace.write(file, b"main's\n");
    }
    for file in removed {
        workspace.remove(file);
    }
    commit_all(&workspace, "Another change");
    let tip = workspace.git(&["rev-parse", "main"]).trim().to_owned();
    workspace.git(&["switch", "--quiet", "--detach"]);
    (workspace, head, tip)
}

/// A head that conflicts with its base's tip only in the folders
/// `xtask codegen` owns is merged with the tip's side there, which
/// `just codegen` then writes again: no one has to merge `main` into it and
/// run codegen first (ADR 0135's note of 2026-11-26).
#[test]
fn a_conflict_only_in_what_codegen_writes_is_settled_and_written_again() {
    let written = format!("{GENERATED}/{WRITTEN}");
    let taken = format!("{GENERATED}/taken.json");
    let gone = format!("{GENERATED}/gone.json");
    let (workspace, head, tip) = pull_request_conflicting_with_main(&[&written, &taken], &[&gone]);
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("codegen-writes"), "").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains(&format!(
            "conflicts with the tip of main only in what `xtask codegen` writes; the gate takes the tip's side there and writes it again:\n  {gone}\n  {written}\n  {taken}\n"
        )),
        "{}",
        run.stdout
    );
    let merged = workspace
        .git(&["rev-parse", "refs/heads/change"])
        .trim()
        .to_owned();
    let parents = workspace.git(&["rev-list", "--parents", "-n", "1", &merged]);
    assert_eq!(parents.trim(), format!("{merged} {head} {tip}"));
    assert_eq!(
        workspace.git(&["show", &format!("{merged}:{written}")]),
        "written again\n"
    );
    assert_eq!(
        workspace.git(&["show", &format!("{merged}:{taken}")]),
        "main's\n"
    );
    let files = workspace.git(&["ls-tree", "-r", "--name-only", &merged]);
    assert!(!files.lines().any(|file| file == gone), "{files}");
    assert!(call(&run, "just codegen") < call(&run, "just pre-merge"));
    let gh_merge = &run.calls[call(&run, "gh pr merge ")];
    assert!(
        gh_merge.contains(&format!("--match-head-commit {merged}")),
        "{gh_merge}"
    );
}

/// A merge on which `just codegen` fails, or rewrites `Cargo.lock`, which is
/// the author's, is pushed nowhere and gated never.
#[rstest]
#[case::codegen_fails("codegen-fails", "failed on")]
#[case::codegen_rewrites_the_lock("codegen-locks", "changed Cargo.lock on")]
fn a_merge_on_which_codegen_fails_or_rewrites_the_lock_is_refused_before_any_step(
    #[case] marker: &str,
    #[case] what: &str,
) {
    let (workspace, head, _) =
        pull_request_behind_main_with_files(Some(CODEGEN_INPUT), CODEGEN_INPUT_MAIN, b"on main\n");
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join(marker), "").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(1), "{}{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains(&format!(
            "error: `just codegen` {what} the merge of pull request #{NUMBER} and the tip of main"
        )),
        "{}",
        run.stdout
    );
    assert!(
        !run.calls
            .iter()
            .any(|call| call.starts_with("just pre-merge") || call.starts_with("gh pr merge")),
        "{:?}",
        run.calls
    );
    assert_eq!(
        workspace.git(&["rev-parse", "refs/heads/change"]).trim(),
        head
    );
    assert!(!gate_lock(&workspace).exists());
}

/// A head that conflicts with its base's tip outside the folders
/// `xtask codegen` owns merges nothing and runs no step, even when it also
/// conflicts inside them: the gate leaves that conflict to its author, says
/// what to do and names the paths.
#[rstest]
#[case::outside_alone(&["change.txt"])]
#[case::inside_and_outside(&["change.txt", "crates/protocol/generated/output.json"])]
fn a_head_that_conflicts_with_its_bases_tip_is_refused_before_any_step(#[case] files: &[&str]) {
    let (workspace, head, _) = pull_request_conflicting_with_main(files, &[]);
    let stand_in = stand_ins(&workspace, &head);

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(1), "{}{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains(&format!(
            "error: pull request #{NUMBER} conflicts with the tip of main; merge main into it and resolve the conflict\n  change.txt\n"
        )),
        "{}",
        run.stdout
    );
    assert!(
        !run.calls
            .iter()
            .any(|call| call.starts_with("just ") || call.starts_with("gh pr merge")),
        "{:?}",
        run.calls
    );
    assert_eq!(
        workspace.git(&["rev-parse", "refs/heads/change"]).trim(),
        head
    );
    assert!(!gate_lock(&workspace).exists());
}

/// [`pull_request`] whose body is `body` and whose merge, as GitHub reads
/// it, closes `closes`; with a commit on the base whose message is
/// `on_the_base`, which the head then merges, and a last commit on the head
/// whose message is `on_the_head`, when given. Returns the repository, its
/// stand-ins and the head.
fn pull_request_closing(
    body: &str,
    closes: &[u32],
    on_the_base: Option<&str>,
    on_the_head: Option<&str>,
) -> (Workspace, PathBuf, String) {
    let (workspace, _) = pull_request();
    if let Some(message) = on_the_base {
        workspace.git(&["switch", "--quiet", "main"]);
        workspace.write("main.txt", b"on main\n");
        commit_all(&workspace, message);
        workspace.git(&["update-ref", "refs/remotes/origin/main", "main"]);
        workspace.git(&["switch", "--quiet", "change"]);
        workspace.git(&["merge", "--quiet", "--no-edit", "main"]);
    }
    if let Some(message) = on_the_head {
        workspace.write("change.txt", b"a closing change\n");
        commit_all(&workspace, message);
    }
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    workspace.git(&["update-ref", &format!("refs/pull/{NUMBER}/head"), &head]);
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("body"), body).unwrap();
    let listed: Vec<String> = closes.iter().map(u32::to_string).collect();
    std::fs::write(stand_in.join("closes"), listed.join("\n")).unwrap();
    (workspace, stand_in, head)
}

/// Asserts that `run` was refused before the gate held anything: status 1,
/// no step, no merge and no lock.
fn assert_refused_before_the_lock(workspace: &Workspace, run: &Run) {
    assert_eq!(run.code, Some(1), "{}{}", run.stdout, run.stderr);
    assert_nothing_ran_or_held(workspace, &run.calls);
}

/// Asserts that these calls ran no step and merged nothing, and that no lock
/// is left.
fn assert_nothing_ran_or_held(workspace: &Workspace, calls: &[String]) {
    assert!(
        !calls
            .iter()
            .any(|call| call.starts_with("just pre-merge") || call.starts_with("gh pr merge")),
        "{calls:?}"
    );
    assert!(!gate_lock(workspace).exists());
}

/// GitHub closes every issue a closing keyword of the body names, prose
/// included, and its list holds none a commit message names (#2241 closed an
/// unbuilt ticket named in a sentence; #2223's commits closed nothing, for a
/// reason not established): the merge must close
/// what the body's `Closes` lines name, no more and no less, or the gate
/// refuses before it holds anything, with the three lists and the rule each
/// issue at fault breaks.
#[rstest]
#[case::a_keyword_in_prose(
    "A change that closes #12 along the way.\n",
    &[12],
    None,
    ["GitHub closes on merge: #12", "`Closes` lines of the body: none", "Closing keywords of its commits: none"],
    "#12: GitHub closes it, but no `Closes #12` line names it"
)]
#[case::a_line_github_does_not_read(
    "Closes #12\n",
    &[],
    None,
    ["GitHub closes on merge: none", "`Closes` lines of the body: #12", "Closing keywords of its commits: none"],
    "#12: a `Closes #12` line names it, but GitHub does not close it"
)]
#[case::a_keyword_in_a_commit_message(
    "",
    &[],
    Some("fix: #12 the change"),
    ["GitHub closes on merge: none", "`Closes` lines of the body: none", "Closing keywords of its commits: #12"],
    "#12: a closing keyword of a commit message names it, but no `Closes #12` line does"
)]
fn a_pull_request_whose_closing_lines_disagree_with_its_merge_is_refused(
    #[case] body: &str,
    #[case] closes: &[u32],
    #[case] on_the_head: Option<&str>,
    #[case] lists: [&str; 3],
    #[case] fault: &str,
) {
    let (workspace, stand_in, _) = pull_request_closing(body, closes, None, on_the_head);

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_refused_before_the_lock(&workspace, &run);
    for line in lists.into_iter().chain([fault]) {
        assert!(run.stdout.contains(line), "{line:?} in {}", run.stdout);
    }
}

/// Lists that agree merge as before: a batch's body names its members with
/// `Part of` and closes only what it finishes, and a commit message may name
/// an issue a `Closes` line names too. A closing keyword in a commit the base
/// already holds is not the pull request's.
#[rstest]
#[case::none_named_and_none_to_close("", &[], None, None)]
#[case::several_lines_github_holds_one_for_one(
    "A batch.\n\nCloses #12\n- Closes #13\r\n\nPart of #14\n- **PR 15**, part of #14: a member.\n",
    &[12, 13],
    Some("Fixes #99 on main"),
    Some("Fixes #13 in its last commit")
)]
fn a_pull_request_whose_closing_lines_agree_with_its_merge_merges(
    #[case] body: &str,
    #[case] closes: &[u32],
    #[case] on_the_base: Option<&str>,
    #[case] on_the_head: Option<&str>,
) {
    let (workspace, stand_in, head) = pull_request_closing(body, closes, on_the_base, on_the_head);

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let gh_merge = &run.calls[call(&run, "gh pr merge ")];
    assert!(
        gh_merge.contains(&format!("--match-head-commit {head}")),
        "{gh_merge}"
    );
}

/// What a merge closes that cannot be read is refused: read as nothing, it
/// would let any closing keyword through.
#[test]
fn what_a_merge_closes_that_cannot_be_read_merges_nothing() {
    let (workspace, stand_in, _) = pull_request_closing("", &[], None, None);
    std::fs::write(stand_in.join("closing-unreadable"), "").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_refused_before_the_lock(&workspace, &run);
    assert!(
        run.stdout.contains(&format!(
            "error: what pull request #{NUMBER}'s merge closes could not be read from GitHub"
        )),
        "{}",
        run.stdout
    );
}

/// A body edited while the gate waited is judged as it is once the wait
/// ends, as the head is.
#[test]
fn a_gate_judges_the_closing_lines_its_pull_request_has_once_its_wait_ends() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let mut backstop = holder();
    hold_the_backstops_worktree(&workspace, &backstop.id().to_string(), HeldBy::Backstop);
    let (mut caller, output) = merge_writing_to_a_file(&workspace, &stand_in);
    until("the gate's word that it waits", || {
        std::fs::read_to_string(&output).is_ok_and(|text| text.contains("Waiting for the backstop"))
    });
    std::fs::write(stand_in.join("body"), "A change that closes #12 too.\n").unwrap();
    std::fs::write(stand_in.join("closes"), "12\n").unwrap();

    backstop.kill().unwrap();
    backstop.wait().unwrap();
    let code = caller.wait().unwrap().code();

    assert_eq!(code, Some(1));
    let said = std::fs::read_to_string(&output).unwrap();
    assert!(
        said.contains("#12: GitHub closes it, but no `Closes #12` line names it"),
        "{said}"
    );
    assert_nothing_ran_or_held(&workspace, &calls(&stand_in));
}

/// GitHub acts on no closing keyword of a pull request whose base is not the
/// repository's default branch: the gate then refuses nothing for them, and
/// says so in one line.
#[test]
fn on_a_base_other_than_the_default_branch_no_closing_line_is_refused() {
    let (workspace, stand_in, head) = pull_request_closing("Closes #13\n", &[12], None, None);
    std::fs::write(stand_in.join("default-branch"), "trunk").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let said = "base, main, is not the repository's default branch, trunk";
    assert_eq!(run.stdout.matches(said).count(), 1, "{}", run.stdout);
    let gh_merge = &run.calls[call(&run, "gh pr merge ")];
    assert!(
        gh_merge.contains(&format!("--match-head-commit {head}")),
        "{gh_merge}"
    );
}

/// The gate runs every unit itself and never asks GitHub about the
/// pull-request workflow's hosted runs, on any gate: it neither waits for
/// one, nor reads its records, nor cancels it (ADR 0135's note of
/// 2026-11-25, the owner's « Fais-les en local, arrête le truc GitHub »). A
/// batch's and a full gate's pull requests were the ones that read them.
#[rstest]
#[case::a_batchs_quick_gate("batch/2026-11-25a", &[], "quick")]
#[case::a_specs_full_gate("spec/130", &["--full"], "all")]
fn the_gate_never_reads_waits_for_or_cancels_a_hosted_run(
    #[case] branch: &str,
    #[case] options: &[&str],
    #[case] suite: &str,
) {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let lazyfs = full_gate_with_lazyfs(&stand_in);
    if suite == "quick" {
        std::fs::write(stand_in.join("gate"), "quick").unwrap();
    }
    std::fs::write(stand_in.join("branch"), branch).unwrap();

    let run = merge_with(
        &workspace,
        &stand_in,
        options,
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_LAZYFS", lazyfs.to_str().unwrap()),
        ],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    call(&run, &format!("just pre-merge {suite}"));
    let asked = |call: &&String| {
        call.starts_with("gh api repos/")
            || call.starts_with("gh run ")
            || call.starts_with("hosted records")
    };
    assert!(
        !run.calls.iter().any(|call| asked(&call)),
        "{:?}",
        run.calls
    );
    assert!(!run.stdout.contains("hosted run"), "{}", run.stdout);
}

/// Before merging, `just merge` verifies the signed verdict of `head`
/// (`just _gate-verify`, ADR 0135; issue 1726). A verdict that fails refuses
/// to merge and keeps the failed gate logs.
#[test]
fn a_failing_gate_verdict_refuses_to_merge() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("verdict-fails"), "").unwrap();

    let run = merge(&workspace, &stand_in, &[]);

    assert_ne!(run.code, Some(0), "{}", run.stdout);
    assert!(
        run.calls
            .iter()
            .any(|c| c.starts_with("just _gate-verify quick ")),
        "{:?}",
        run.calls
    );
    assert!(
        !run.calls.iter().any(|c| c.starts_with("gh pr merge")),
        "a failed verdict must never merge: {:?}",
        run.calls
    );
}

/// Every reused origin `just _gate-verify` reports is listed in the merge
/// commit body, not only the nearest ancestor (ADR 0135; issue 1726).
#[test]
fn verified_reused_origins_appear_in_the_merge_commit_body() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(
        stand_in.join("verdict-origins"),
        "origin\taaa111\norigin\tbbb222\n",
    )
    .unwrap();

    let run = merge(&workspace, &stand_in, &[]);

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let merged = run
        .calls
        .iter()
        .find(|c| c.starts_with("gh pr merge"))
        .expect("merge call");
    assert!(
        merged.contains("aaa111, bbb222"),
        "merge commit must name every verified reused origin: {merged}"
    );
}

#[test]
fn verified_resume_audit_note_appears_in_the_merge_commit_body() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(
        stand_in.join("verdict-origins"),
        "origin\taaa111\nresume-audit\tADR 0064 resumed FAIL->PASS tests (1): nextest: crate-a::unit flaky\n",
    )
    .unwrap();

    let run = merge(&workspace, &stand_in, &[]);

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let all_calls = run.calls.join("\n");
    assert!(
        all_calls.contains("gh pr merge")
            && all_calls
                .contains("ADR 0064 resumed FAIL->PASS tests (1): nextest: crate-a::unit flaky"),
        "merge commit body must surface verified resume-audit note:\n{all_calls}"
    );
}

/// Pre-lock pre-filter (spec #4185, issue 4196): a pull request failing any of
/// `dco`, `commit-messages`, `floor-guard`, or `commit-leaks` exits non-zero
/// with a clear diagnostic and never creates or touches the merge worktree
/// lock or lock-guard file.
#[rstest]
#[case::dco("dco")]
#[case::commit_messages("commit-messages")]
#[case::floor_guard("floor-guard")]
#[case::commit_leaks("commit-leaks")]
fn pre_lock_filter_refuses_bad_commits_before_acquiring_the_merge_lock(#[case] failed_check: &str) {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(
        stand_in.join("prefilter-fails"),
        format!("{failed_check}\n"),
    )
    .unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(1), "{}{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains("pre-lock pre-filter") && run.stdout.contains(failed_check),
        "diagnostic must name pre-lock pre-filter and `{failed_check}`: {}",
        run.stdout
    );
    assert!(
        !gate_lock(&workspace).exists(),
        "merge lock folder must never be created on pre-lock failure"
    );
    assert!(
        !workspace
            .path()
            .join(".claude/worktrees/merge-gate.lock-guard")
            .exists(),
        "merge lock guard file must never be created or touched on pre-lock failure"
    );
    assert!(
        run.calls
            .iter()
            .any(|call| call == &format!("just {failed_check} origin/main {head}")),
        "pre-lock filter must invoke `just {failed_check} origin/main {head}`: {:?}",
        run.calls
    );
    assert!(
        !run.calls
            .iter()
            .any(|call| call.starts_with("just pre-merge") || call.starts_with("gh pr merge")),
        "a pre-lock rejection must never start the gate or merge: {:?}",
        run.calls
    );
}

/// When a pull request modifies `xtask/src/floor_guard/`, `pre_lock_filter`
/// defers `floor-guard` from `origin/main`'s older binary to the merged gate
/// worktree while still running `dco`, `commit-messages`, and `commit-leaks`
/// before acquiring the lock.
#[test]
fn pre_lock_filter_defers_floor_guard_when_pr_modifies_floor_guard_source() {
    let (workspace, _) = pull_request();
    workspace.write(
        "xtask/src/floor_guard/rules.rs",
        b"// updated floor-guard rule\n",
    );
    commit_all(&workspace, "Update floor-guard rule");
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    workspace.git(&["update-ref", &format!("refs/pull/{NUMBER}/head"), &head]);
    let stand_in = stand_ins(&workspace, &head);
    // Even if origin/main's pre-filter `floor-guard` would fail, it must be
    // deferred to the merged gate worktree rather than blocking pre-lock.
    std::fs::write(stand_in.join("prefilter-fails"), "floor-guard\n").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    assert!(
        run.stdout
            .contains("deferring `floor-guard` to the merged gate worktree"),
        "expected floor-guard deferral note in stdout:\n{}",
        run.stdout
    );
    assert!(
        !run.calls
            .iter()
            .any(|call| call.starts_with("just floor-guard ")),
        "pre-lock filter must not run origin/main's `just floor-guard`: {:?}",
        run.calls
    );
    for required in ["dco", "commit-messages", "commit-leaks"] {
        assert!(
            run.calls
                .iter()
                .any(|call| call == &format!("just {required} origin/main {head}")),
            "pre-lock filter must still run `{required}`: {:?}",
            run.calls
        );
    }
    assert!(
        run.calls
            .iter()
            .any(|call| call.starts_with("just pre-merge ")),
        "merged gate worktree must still run `just pre-merge`: {:?}",
        run.calls
    );
}

/// CH-18: pre-lock deferral covers every floor-guard and ratchet checker source
/// file (`floor_guard.rs`, `register.rs`, `register/`, `known_failures.rs`,
/// `quarantine.rs`), not only `xtask/src/floor_guard/`.
#[rstest]
#[case::floor_guard_root("xtask/src/floor_guard.rs")]
#[case::register_root("xtask/src/register.rs")]
#[case::register_sub("xtask/src/register/manifest.rs")]
#[case::known_failures("xtask/src/known_failures.rs")]
#[case::quarantine("xtask/src/quarantine.rs")]
fn pre_lock_filter_defers_floor_guard_for_all_ratchet_checker_sources(#[case] path: &str) {
    let (workspace, _) = pull_request();
    workspace.write(path, b"// updated checker\n");
    commit_all(&workspace, "Update ratchet checker");
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    workspace.git(&["update-ref", &format!("refs/pull/{NUMBER}/head"), &head]);
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("prefilter-fails"), "floor-guard\n").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    assert!(
        run.stdout
            .contains("deferring `floor-guard` to the merged gate worktree"),
        "expected floor-guard deferral for `{path}`:\n{}",
        run.stdout
    );
    assert!(
        !run.calls
            .iter()
            .any(|call| call.starts_with("just floor-guard ")),
        "pre-lock filter must defer `floor-guard` for `{path}`: {:?}",
        run.calls
    );
}

/// BUG-11: `just merge` refuses to merge when the gate leaves a non-empty
/// `target/skipped.txt`, even if `just pre-merge` exited 0.
#[test]
fn merge_refuses_non_empty_skipped_txt() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("write-skipped"), b"1\n").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(1), "{}{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains("target/skipped.txt is non-empty")
            || run.stderr.contains("target/skipped.txt is non-empty"),
        "expected non-empty target/skipped.txt refusal:\nstdout:\n{}\nstderr:\n{}",
        run.stdout,
        run.stderr
    );
    assert!(
        !run.calls
            .iter()
            .any(|call| call.starts_with("gh pr merge ")),
        "must not merge PR when target/skipped.txt is non-empty: {:?}",
        run.calls
    );
}

/// On any non-zero gate exit, `ci/merge-pr.sh` writes a compact
/// `<run>.summary.txt` alongside `<run>.log` and `<run>.status` with failed
/// step names, failing test names, and the last 40 lines of the log.
#[test]
fn merge_gate_writes_structured_failure_summary_on_red_gate() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(
        stand_in.join("timing-events"),
        "step\tlint\t12\t0\nstep\tt2-suite\t45\t101\n",
    )
    .unwrap();
    std::fs::write(stand_in.join("failing"), "").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(3), "{}{}", run.stdout, run.stderr);
    let logs_dir = workspace.path().join(".git/goodfetch-gate-logs");
    let summaries: Vec<PathBuf> = std::fs::read_dir(&logs_dir)
        .expect("gate logs dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.to_string_lossy().ends_with(".summary.txt"))
        .collect();
    assert_eq!(
        summaries.len(),
        1,
        "expected one .summary.txt alongside .log/.status in {}",
        logs_dir.display()
    );
    let summary = std::fs::read_to_string(&summaries[0]).expect("read summary");
    assert!(
        summary.contains(&format!("pr: #{NUMBER}"))
            && summary.contains("exit_status: 3")
            && summary.contains("t2-suite (exit 101)")
            && summary.contains("failing_tests:")
            && summary.contains("=== gate log (last 40 lines) ==="),
        "unexpected structured failure summary:\n{summary}"
    );
}

#[test]
fn merge_gate_summary_extracts_padded_nextest_counters_stress_retries_and_statuses() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(
        stand_in.join("failing"),
        concat!(
            "     TIMEOUT [ 180.004s] ( 2742/13004) goodfetch-collie executable::daemon::tests::stop_retries\n",
            "        FAIL [   1.234s] [ 1/12] (    1/21728) goodfetch-engine::it stress::concurrent_leases\n",
            "  TRY 2 FAIL [   0.512s] (   12/100) goodfetch-page::it cdp::session_retry\n",
            "   LEAK-FAIL [   0.900s] (  100/100) goodfetch-crawl warc::tests::leaked_child\n",
            "        PASS [   0.010s] ( 2743/13004) goodfetch-engine::it should_not_appear\n",
        ),
    )
    .unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(3), "{}{}", run.stdout, run.stderr);
    let logs_dir = workspace.path().join(".git/goodfetch-gate-logs");
    let summaries: Vec<PathBuf> = std::fs::read_dir(&logs_dir)
        .expect("gate logs dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.to_string_lossy().ends_with(".summary.txt"))
        .collect();
    assert_eq!(summaries.len(), 1);
    let summary = std::fs::read_to_string(&summaries[0]).expect("read summary");
    let failing_section = summary
        .split_once("failing_tests:\n")
        .and_then(|(_, rest)| rest.split_once("\n\n==="))
        .map_or_else(
            || panic!("missing failing_tests section in summary:\n{summary}"),
            |(section, _)| section,
        );
    for expected in [
        "  - goodfetch-collie executable::daemon::tests::stop_retries",
        "  - goodfetch-engine::it stress::concurrent_leases",
        "  - goodfetch-page::it cdp::session_retry",
        "  - goodfetch-crawl warc::tests::leaked_child",
    ] {
        assert!(
            failing_section.contains(expected),
            "expected `{expected}` in failing_tests section:\n{failing_section}"
        );
    }
    assert!(
        !failing_section.contains("should_not_appear"),
        "PASS line must not appear in failing_tests:\n{failing_section}"
    );
}

/// Gate timing telemetry (`T-A0`, spec #4185, issue 4197): every `ci/merge-pr.sh`
/// invocation (passed, pre-filter rejected, and failed gate step) writes a
/// structured JSONL record that `xtask budgets --timings` summarizes across
/// all-attempts and passed-only runs separately.
#[test]
fn merge_gate_records_structured_timing_telemetry_for_passed_and_failed_runs() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let timings_path = workspace.path().join("gate-timings.jsonl");
    let timings_arg = timings_path.to_str().unwrap().to_owned();

    // 1. Passing run with synthetic step, substep, and phase timing events.
    std::fs::write(
        stand_in.join("timing-events"),
        "phase\tcompile\t11\t0\nphase\tlink\t7\t0\nstep\tcross-compile\t18\t0\nsubstep\txtask-compat\t13\t0\nstep\tlint\t25\t0\n",
    )
    .unwrap();
    let pass_run = merge(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_TIMINGS", &timings_arg),
        ],
    );
    assert_eq!(
        pass_run.code,
        Some(0),
        "{}{}",
        pass_run.stdout,
        pass_run.stderr
    );

    // 2. Pre-lock filter rejection.
    std::fs::write(stand_in.join("prefilter-fails"), "dco\n").unwrap();
    let prefilter_run = merge(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_TIMINGS", &timings_arg),
        ],
    );
    assert_eq!(prefilter_run.code, Some(1));
    std::fs::remove_file(stand_in.join("prefilter-fails")).unwrap();

    // 3. Failing gate step.
    std::fs::write(stand_in.join("failing"), "").unwrap();
    let fail_run = merge(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_TIMINGS", &timings_arg),
        ],
    );
    assert_eq!(fail_run.code, Some(3));
    std::fs::remove_file(stand_in.join("failing")).unwrap();

    // 4. Prepare-stage failure (low disk space after pre-lock filter passed)
    // must record `"gate": "prepare"`, not `"pre-filter"`.
    let prepare_fail_run = merge(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "999999999"),
            ("GOODFETCH_GATE_TIMINGS", &timings_arg),
        ],
    );
    assert_eq!(prepare_fail_run.code, Some(1));

    let raw = std::fs::read_to_string(&timings_path).expect("timings JSONL written");
    let records: Vec<serde_json::Value> = raw
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("valid JSONL line"))
        .collect();
    assert_eq!(records.len(), 4, "raw:\n{raw}");
    assert_eq!(records[0]["outcome"], "pass");
    assert_eq!(records[0]["gate"], "quick");
    assert_eq!(records[0]["compile_seconds"], 11);
    assert_eq!(records[0]["link_seconds"], 7);
    assert_eq!(records[0]["compat_check_seconds"], 13);
    assert_eq!(records[0]["steps"].as_array().unwrap().len(), 2);
    assert_eq!(records[1]["outcome"], "fail");
    assert_eq!(records[1]["gate"], "pre-filter");
    assert_eq!(records[2]["outcome"], "fail");
    assert_eq!(records[2]["gate"], "quick");
    assert_eq!(records[2]["exit_status"], 3);
    assert_eq!(records[3]["outcome"], "fail");
    assert_eq!(records[3]["gate"], "prepare");

    // Feed the emitted file directly into `xtask budgets --timings`.
    let report = workspace.xtask(&["budgets", "--timings", "gate-timings.jsonl"]);
    assert_eq!(report.code, 0, "{}", report.stderr);
    assert!(
        report.stdout.contains("(4 runs, 3 failed)")
            && report.stdout.contains("(1 runs, 0 failed)")
            && report.stdout.contains("gate-timing compat-check:")
            && report.stdout.contains("gate-timing step/lint:"),
        "{}",
        report.stdout
    );
}

#[test]
fn merge_pr_fails_closed_when_shared_quiet_share_lock_is_held() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let lock_path = workspace.path().join(".git/goodfetch-bench-host.lock");
    let holder_path = workspace
        .path()
        .join(".git/goodfetch-bench-host.lock.holder");

    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    file.try_lock().unwrap();
    std::fs::write(&holder_path, "pid=55555 owner=bench-strict-exclusive\n").unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );
    assert_eq!(
        run.code,
        Some(1),
        "stdout:\n{}\nstderr:\n{}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stdout.contains("quiet-share") && run.stdout.contains("bench-strict-exclusive"),
        "expected quiet-share lock holder diagnostic:\n{}",
        run.stdout
    );
    assert!(
        !run.calls
            .iter()
            .any(|call| call.starts_with("just pre-merge")),
        "gate must not start while quiet-share lock is held: {:?}",
        run.calls
    );
    assert!(!gate_lock(&workspace).exists());
}

/// `N5` (#4344): `ci/merge-pr.sh` runs `just _gate-verify docs <head>` before
/// merging a `gate=docs` PR, refuses to merge when verification fails, and
/// includes verified reused origins in the merge commit message when it passes.
#[test]
fn merge_pr_verifies_docs_gate_verdict_and_reports_reused_origins() {
    // 1. Failing `_gate-verify` on `gate=docs` refuses the merge.
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("gate"), "docs").unwrap();
    std::fs::write(stand_in.join("verdict-fails"), "").unwrap();

    let red = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );
    assert_eq!(
        red.code,
        Some(1),
        "stdout:\n{}\nstderr:\n{}",
        red.stdout,
        red.stderr
    );
    assert!(
        red.calls
            .iter()
            .any(|call| call == &format!("just _gate-verify docs {head}")),
        "expected `_gate-verify docs {head}` call: {:?}",
        red.calls
    );
    assert!(
        !red.calls.iter().any(|call| call.starts_with("gh pr merge")),
        "failed docs verdict must refuse merge: {:?}",
        red.calls
    );

    // 2. Passing `_gate-verify` on `gate=docs` with reused origins reports them in merge body.
    std::fs::remove_file(stand_in.join("verdict-fails")).unwrap();
    std::fs::write(stand_in.join("verdict-origins"), "origin\tdeadbeef01\n").unwrap();

    let green = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );
    assert_eq!(
        green.code,
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        green.stdout,
        green.stderr
    );
    assert!(
        green
            .calls
            .iter()
            .any(|call| call == &format!("just _gate-verify docs {head}")),
        "expected `_gate-verify docs {head}` call: {:?}",
        green.calls
    );
    assert!(
        green
            .calls
            .iter()
            .any(|call| call.starts_with("gh pr merge") && call.contains("deadbeef01")),
        "docs merge commit must report verified reused origins: {:?}",
        green.calls
    );
}

fn plant_stale_and_gated_xtask_stand_ins(
    workspace: &Workspace,
    stand_in: &Path,
) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;

    let direct_calls = stand_in.join("direct-xtask-calls");
    let worktree_target_debug = workspace.path().join(".git/goodfetch-gate/target/debug");
    std::fs::create_dir_all(&worktree_target_debug).unwrap();
    let stale_xtask = worktree_target_debug.join("xtask");
    std::fs::write(
        &stale_xtask,
        "#!/bin/sh\necho \"STALE_XTASK $*\" >>\"$0.log\"\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&stale_xtask, std::fs::Permissions::from_mode(0o755)).unwrap();

    let cargo_path = stand_in.join("cargo");
    let cargo_script = std::fs::read_to_string(&cargo_path).unwrap();
    let build_hook = format!(
        "  *\" build --quiet --locked --bin xtask \"*)\n\
           mkdir -p \"$PWD/target/debug\"\n\
           cat >\"$PWD/target/debug/xtask\" <<'XTASK_EOF'\n\
#!/bin/sh\n\
echo \"direct $*\" >>\"{direct_calls}\"\n\
case \"$1\" in\n\
  affected) echo \"gate=quick\" ;;\n\
  planted-lint) echo \"planted lint failure from gated head\" >&2; exit 1 ;;\n\
  sweep-target) exit 0 ;;\n\
  *) exit 0 ;;\n\
esac\n\
XTASK_EOF\n\
           chmod +x \"$PWD/target/debug/xtask\"\n\
           exit 0\n\
           ;;\n",
        direct_calls = direct_calls.display()
    );
    let patched_cargo = cargo_script.replacen(
        "case \" $* \" in\n",
        &format!("case \" $* \" in\n{build_hook}"),
        1,
    );
    std::fs::write(&cargo_path, patched_cargo).unwrap();

    let just_path = stand_in.join("just");
    let just_script = std::fs::read_to_string(&just_path).unwrap();
    let just_hook = r#"
case "$1" in
  xtask_bin=*)
    xbin="${1#xtask_bin=}"
    shift
    if [ "$1" = pre-merge ]; then
      "$xbin" planted-lint
      exit $?
    fi
    ;;
esac
"#;
    let patched_just = just_script.replacen(
        "if [ \"$1\" = codegen ]; then",
        &format!("{just_hook}\nif [ \"$1\" = codegen ]; then"),
        1,
    );
    std::fs::write(&just_path, patched_just).unwrap();
    (stale_xtask, direct_calls)
}

#[test]
fn gate_builds_xtask_once_from_gated_head_replaces_stale_binary_and_fails_on_planted_lint() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let (stale_xtask, direct_calls) = plant_stale_and_gated_xtask_stand_ins(&workspace, &stand_in);

    let run = merge(
        &workspace,
        &stand_in,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_ne!(
        run.code,
        Some(0),
        "gate must turn red on planted lint from rebuilt gated xtask (not stale binary):\nstdout:\n{}\nstderr:\n{}",
        run.stdout,
        run.stderr
    );
    assert!(
        !stale_xtask.with_extension("log").exists(),
        "stale xtask binary from earlier commit must never run"
    );
    let build_calls: Vec<&String> = run
        .calls
        .iter()
        .filter(|c| c.starts_with("cargo build --quiet --locked --bin xtask "))
        .collect();
    assert_eq!(
        build_calls.len(),
        1,
        "gate must build xtask exactly once from gated worktree: {:?}",
        run.calls
    );
    assert!(
        !run.calls.iter().any(
            |c| c.contains("cargo run --quiet --locked --bin xtask -- affected")
                || c.contains("cargo run --quiet --locked --bin xtask -- sweep-target")
        ),
        "downstream affected and sweep-target must invoke the built xtask binary directly: {:?}",
        run.calls
    );
    assert!(
        run.calls.iter().any(|c| c.starts_with("just xtask_bin=")
            && c.contains("/target/debug/xtask pre-merge quick")),
        "merge-pr must pass resolved xtask path explicitly as xtask_bin=<path>: {:?}",
        run.calls
    );
    let direct = std::fs::read_to_string(&direct_calls).unwrap_or_default();
    assert!(
        direct.contains("direct affected ")
            && direct.contains("direct planted-lint")
            && direct.contains("direct sweep-target "),
        "expected direct invocations of rebuilt gated xtask binary, got:\n{direct}"
    );
}

fn install_stepping_clock_and_v2_pre_merge(stand_in: &Path) {
    let clock_file = stand_in.join("clock");
    std::fs::write(&clock_file, "1800000000\n").unwrap();
    let date_script = format!(
        "#!/bin/sh\n\
         if [ \"$*\" = '-u +%s' ]; then\n\
           now=$(cat \"{clock}\")\n\
           echo $((now + 1)) >\"{clock}\"\n\
           echo \"$now\"\n\
         else\n\
           exec /bin/date \"$@\"\n\
         fi\n",
        clock = clock_file.display(),
    );
    let date_path = stand_in.join("date");
    std::fs::write(&date_path, date_script).unwrap();
    std::fs::set_permissions(&date_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let just_path = stand_in.join("just");
    let just_orig = std::fs::read_to_string(&just_path).unwrap();
    let hook = format!(
        "if [ \"$1\" = pre-merge ] && [ -n \"${{GOODFETCH_GATE_TIMING_FILE:-}}\" ]; then\n\
           s0=$(cat \"{clock}\")\n\
           s1=$((s0 + 40))\n\
           s2=$((s1 + 60))\n\
           echo \"$s2\" >\"{clock}\"\n\
           printf 'phase\\tcompile\\t25\\t0\\t%s\\t%s\\thost-check\\n' \"$s0\" \"$((s0 + 25))\" >>\"$GOODFETCH_GATE_TIMING_FILE\"\n\
           printf 'phase\\tlink\\t15\\t0\\t%s\\t%s\\thost-tests\\n' \"$((s0 + 25))\" \"$s1\" >>\"$GOODFETCH_GATE_TIMING_FILE\"\n\
           printf 'step\\tcross-compile\\t40\\t0\\t%s\\t%s\\n' \"$s0\" \"$s1\" >>\"$GOODFETCH_GATE_TIMING_FILE\"\n\
           printf 'substep\\txtask-compat\\t12\\t0\\t%s\\t%s\\n' \"$s1\" \"$((s1 + 12))\" >>\"$GOODFETCH_GATE_TIMING_FILE\"\n\
           printf 'step\\tlint\\t60\\t0\\t%s\\t%s\\n' \"$s1\" \"$s2\" >>\"$GOODFETCH_GATE_TIMING_FILE\"\n\
         fi\n",
        clock = clock_file.display(),
    );
    let patched_just = just_orig.replacen(
        "echo 'the steps ran'\n",
        &format!("echo 'the steps ran'\n{hook}"),
        1,
    );
    std::fs::write(&just_path, patched_just).unwrap();
}

fn attributed_verdict_seconds(record: &serde_json::Value, rtv: u64) -> u64 {
    let mut intervals: Vec<(u64, u64)> = Vec::new();
    for key in ["lead_in", "steps", "substeps", "phases", "tail"] {
        for item in record[key].as_array().unwrap() {
            if let (Some(start), Some(end)) = (
                item["start_offset_seconds"].as_u64(),
                item["end_offset_seconds"].as_u64(),
            ) {
                let s = start.min(rtv);
                let e = end.min(rtv);
                if e > s {
                    intervals.push((s, e));
                }
            }
        }
    }
    intervals.sort_unstable();
    let mut covered = 0u64;
    if let Some(&(mut cur_s, mut cur_e)) = intervals.first() {
        for &(s, e) in intervals.iter().skip(1) {
            if s <= cur_e {
                cur_e = cur_e.max(e);
            } else {
                covered += cur_e - cur_s;
                cur_s = s;
                cur_e = e;
            }
        }
        covered += cur_e - cur_s;
    }
    covered
}

fn assert_telemetry_v2_attribution(rec: &serde_json::Value) {
    assert_eq!(rec["schema_version"], 2);
    assert_eq!(rec["compile_seconds"], 25);
    assert_eq!(rec["link_seconds"], 15);
    assert_eq!(rec["compat_check_seconds"], 12);
    let rtv = rec["request_to_verdict_seconds"].as_u64().unwrap();
    let covered = attributed_verdict_seconds(rec, rtv);
    assert!(
        rtv >= 100 && covered * 100 >= rtv * 98,
        "covered {covered}/{rtv}\nrecord: {rec}"
    );
    let has_name = |field: &str, expected: &str| {
        rec[field]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["name"].as_str() == Some(expected))
    };
    for expected in [
        "read-pr",
        "pre-filter",
        "lock-wait",
        "worktree-checkout",
        "affected",
        "compiler-cache",
        "fetch",
    ] {
        assert!(
            has_name("lead_in", expected),
            "missing lead_in `{expected}` in {rec}"
        );
    }
    for expected in ["verify", "merge-push", "stress-listings", "sweep-target"] {
        assert!(
            has_name("tail", expected),
            "missing tail `{expected}` in {rec}"
        );
    }
    assert!(!rec["cargo_builds"].as_array().unwrap().is_empty(), "{rec}");
    assert!(
        has_name("phases", "host-check") && has_name("substeps", "xtask-compat"),
        "{rec}"
    );
}

/// Telemetry v2 (`M1`, #4314): a fixture merge-gate run emits additive v2
/// JSONL records with start/end offsets for lead-in, steps, substeps, phases,
/// tail, execution mode, and per-Cargo-build events covering >= 98% of
/// `request_to_verdict_seconds`, and archives pre-existing legacy v1 lines to
/// `.v1.jsonl` without losing them in `xtask budgets --timings`.
#[test]
fn merge_gate_emits_telemetry_v2_with_full_offset_attribution_and_archives_v1() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let timings_path = workspace.path().join("gate-timings.jsonl");
    let archive_path = workspace.path().join("gate-timings.v1.jsonl");
    let timings_arg = timings_path.to_str().unwrap().to_owned();

    let legacy_v1 = r#"{"recorded_at":"2026-11-30T04:00:00Z","pr":1,"head":"legacy111","gate":"quick","outcome":"pass","exit_status":0,"pre_filter_seconds":2,"lock_wait_seconds":5,"compile_seconds":20,"link_seconds":10,"compat_check_seconds":15,"request_to_verdict_seconds":60,"steps":[{"name":"lint","duration_seconds":30,"exit_status":0}]}"#;
    std::fs::write(&timings_path, format!("{legacy_v1}\n")).unwrap();
    install_stepping_clock_and_v2_pre_merge(&stand_in);

    std::fs::write(stand_in.join("gate"), "full\n").unwrap();
    let observe_run = merge_with(
        &workspace,
        &stand_in,
        &["--observe-t2"],
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_TIMINGS", &timings_arg),
        ],
    );
    assert_eq!(
        observe_run.code,
        Some(0),
        "{}{}",
        observe_run.stdout,
        observe_run.stderr
    );

    std::fs::write(stand_in.join("gate"), "quick\n").unwrap();
    let standard_run = merge(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_TIMINGS", &timings_arg),
        ],
    );
    assert_eq!(
        standard_run.code,
        Some(0),
        "{}{}",
        standard_run.stdout,
        standard_run.stderr
    );

    assert_eq!(
        std::fs::read_to_string(&archive_path).unwrap().trim(),
        legacy_v1
    );
    let active_raw = std::fs::read_to_string(&timings_path).unwrap();
    let records: Vec<serde_json::Value> = active_raw
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("valid v2 JSONL"))
        .collect();
    assert_eq!(records.len(), 2, "active:\n{active_raw}");
    assert_eq!(records[0]["mode"], "observe-t2");
    assert_eq!(records[1]["mode"], "standard");
    assert_telemetry_v2_attribution(&records[0]);

    let report = workspace.xtask(&["budgets", "--timings", "gate-timings.jsonl"]);
    assert_eq!(report.code, 0, "{}", report.stderr);
    assert!(
        report.stdout.contains("(3 runs, 0 failed)"),
        "{}",
        report.stdout
    );
}

/// Telemetry v2 (`M2`, #4317): `ci/merge-pr.sh` records step-boundary cgroup
/// v2 counters into the JSONL record when present and explicit `null` when
/// absent, and `xtask budgets --timings` reads both records cleanly.
#[test]
fn merge_gate_emits_populated_and_null_step_cgroup_counters() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let timings_path = workspace.path().join("gate-timings-cg.jsonl");
    let timings_arg = timings_path.to_str().unwrap().to_owned();

    let cg_json = r#"{"before":{"cpu":{"usage_usec":100,"user_usec":80,"system_usec":20,"nr_throttled":0,"throttled_usec":0},"cpu_pressure":{"some_total_usec":1,"full_total_usec":0},"memory_pressure":{"some_total_usec":2,"full_total_usec":1},"io_pressure":{"some_total_usec":3,"full_total_usec":1},"memory_current_bytes":4096,"memory_peak_bytes":8192},"after":{"cpu":{"usage_usec":500,"user_usec":400,"system_usec":100,"nr_throttled":1,"throttled_usec":10},"cpu_pressure":{"some_total_usec":5,"full_total_usec":2},"memory_pressure":{"some_total_usec":6,"full_total_usec":3},"io_pressure":{"some_total_usec":9,"full_total_usec":4},"memory_current_bytes":8192,"memory_peak_bytes":16384},"cpu_usage_delta_usec":400,"cpu_user_delta_usec":320,"cpu_system_delta_usec":80,"cpu_throttled_delta_usec":10,"cpu_pressure_some_delta_usec":4,"cpu_pressure_full_delta_usec":2,"memory_pressure_some_delta_usec":4,"memory_pressure_full_delta_usec":2,"io_pressure_some_delta_usec":6,"io_pressure_full_delta_usec":3,"memory_peak_bytes":16384}"#;

    std::fs::write(
        stand_in.join("timing-events"),
        format!(
            "step\tlint\t12\t0\t1800000000\t1800000012\t{cg_json}\n\
             step\tdco\t1\t0\t1800000012\t1800000013\tnull\n\
             step\tnotices\t1\t0\t1800000013\t1800000014\n"
        ),
    )
    .unwrap();
    let run = merge(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_TIMINGS", &timings_arg),
        ],
    );
    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);

    let raw = std::fs::read_to_string(&timings_path).unwrap();
    let rec: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
    let steps = rec["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 3, "{rec}");
    assert_eq!(steps[0]["name"], "lint");
    assert_eq!(steps[0]["cgroup"]["cpu_usage_delta_usec"], 400);
    assert_eq!(steps[0]["cgroup"]["memory_peak_bytes"], 16_384);
    assert_eq!(steps[1]["name"], "dco");
    assert!(
        steps[1].as_object().unwrap().contains_key("cgroup") && steps[1]["cgroup"].is_null(),
        "expected explicit null cgroup on dco: {}",
        steps[1]
    );
    assert_eq!(steps[2]["name"], "notices");
    assert!(
        steps[2].as_object().unwrap().contains_key("cgroup") && steps[2]["cgroup"].is_null(),
        "expected explicit null cgroup on notices: {}",
        steps[2]
    );

    let report = workspace.xtask(&["budgets", "--timings", "gate-timings-cg.jsonl"]);
    assert_eq!(report.code, 0, "{}", report.stderr);
    assert!(
        report.stdout.contains("(1 runs, 0 failed)"),
        "{}",
        report.stdout
    );
}

/// Regression for K7 (`M1`): if opening/writing the `.v1.jsonl` archive fails,
/// `ci/merge-pr.sh` must NOT truncate `goodfetch-gate-timings.jsonl` and lose
/// existing legacy v1 telemetry lines.
#[test]
fn merge_gate_preserves_legacy_v1_timings_when_archive_write_fails() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let timings_path = workspace.path().join("gate-timings-keep.jsonl");
    let archive_blocker = workspace.path().join("gate-timings-keep.v1.jsonl");
    let timings_arg = timings_path.to_str().unwrap().to_owned();

    let legacy_line = r#"{"recorded_at":"2026-11-01T00:00:00Z","pr":99,"head":"deadbeef","gate":"quick","exit_status":0,"total_seconds":10}"#;
    std::fs::write(&timings_path, format!("{legacy_line}\n")).unwrap();
    // Make the archive path a directory so opening it for append fails.
    std::fs::create_dir(&archive_blocker).unwrap();

    let run = merge(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_TIMINGS", &timings_arg),
        ],
    );
    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);

    let after = std::fs::read_to_string(&timings_path).unwrap();
    assert!(
        after.contains(legacy_line),
        "legacy v1 record must not be truncated when archive fails:\n{after}"
    );
    assert!(
        after.contains(r#""schema_version":2"#),
        "new v2 record must still be appended:\n{after}"
    );
}

#[test]
fn merge_pr_passes_allow_observe_t2_waived_to_verify_only_under_observe_t2() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("branch"), "change").unwrap();
    std::fs::write(stand_in.join("gate"), "full").unwrap();

    let strict = merge_with(
        &workspace,
        &stand_in,
        &[],
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );
    assert_eq!(strict.code, Some(0), "{}{}", strict.stdout, strict.stderr);
    let strict_verify: Vec<&String> = strict
        .calls
        .iter()
        .filter(|c| c.starts_with("just _gate-verify t2 "))
        .collect();
    assert!(
        !strict_verify.is_empty()
            && strict_verify
                .iter()
                .all(|c| !c.contains("--allow-observe-t2-waived")),
        "strict T2 must call _gate-verify t2 without --allow-observe-t2-waived: {strict_verify:?}"
    );

    let (workspace2, head2) = pull_request();
    let stand_in2 = stand_ins(&workspace2, &head2);
    std::fs::write(stand_in2.join("branch"), "change").unwrap();
    std::fs::write(stand_in2.join("gate"), "full").unwrap();
    let observed = merge_with(
        &workspace2,
        &stand_in2,
        &["--observe-t2"],
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );
    assert_eq!(
        observed.code,
        Some(0),
        "{}{}",
        observed.stdout,
        observed.stderr
    );
    assert!(
        observed
            .calls
            .iter()
            .any(|c| c.starts_with("just _gate-verify t2 ")
                && c.contains("--allow-observe-t2-waived")),
        "--observe-t2 must pass --allow-observe-t2-waived explicitly to _gate-verify: {:?}",
        observed.calls
    );
}

/// End-to-end TC2 (`#4366`) lifecycle in `ci/merge-pr.sh`:
/// 1. First PR merge activates `pr-7` (`outcome=miss`), promotes it to `main-seed` on merge,
///    and records additive `target_pool` telemetry in `goodfetch-gate-timings.jsonl`.
/// 2. Second brand-new PR (`pr-8`) claims `main-seed` (`outcome=seed-hit`), promotes `pr-8`
///    to `main-seed` (replacing prior seed atomically), and `xtask budgets --timings` summarizes
///    both runs cleanly.
#[test]
fn merge_gate_promotes_slot_on_merge_and_records_target_pool_telemetry_for_budgets() {
    let (workspace, head) = pull_request();
    workspace.git(&["update-ref", "refs/pull/8/head", &head]);
    let stand_in = stand_ins(&workspace, &head);
    let pool_dir = workspace
        .path()
        .join(".claude/worktrees/merge-gate-targets");
    let pool_arg = pool_dir.to_str().unwrap().to_owned();
    let timings_path = workspace.path().join("gate-timings-pool.jsonl");
    let timings_arg = timings_path.to_str().unwrap().to_owned();
    let xtask_bin = env!("CARGO_BIN_EXE_xtask");

    // 1. Merge PR #7 -> miss, promoted to `main-seed` after `gh pr merge`.
    let run1 = merge(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_XTASK_BIN", xtask_bin),
            ("GOODFETCH_GATE_TARGET_CACHE_DIR", &pool_arg),
            ("GOODFETCH_GATE_TARGET_SLOTS", "2"),
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_TARGET_SLOT_HEADROOM_GB", "0"),
            ("GOODFETCH_GATE_TIMINGS", &timings_arg),
        ],
    );
    assert_eq!(run1.code, Some(0), "{}{}", run1.stdout, run1.stderr);
    assert!(
        pool_dir.join("slots/main-seed").is_dir(),
        "expected pr-7 slot promoted to main-seed after gh pr merge"
    );

    // 2. Merge brand-new PR #8 -> claims `main-seed` (`outcome=seed-hit`) and re-promotes to `main-seed`.
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/merge-pr.sh");
    let out2 = workspace
        .command(script)
        .arg("8")
        .env("PATH", format!("{}:/usr/bin:/bin", stand_in.display()))
        .env(
            "GOODFETCH_GATE_BACKSTOP_LOG",
            workspace.path().join("no-backstop"),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GOODFETCH_XTASK_BIN", xtask_bin)
        .env("GOODFETCH_GATE_TARGET_CACHE_DIR", &pool_arg)
        .env("GOODFETCH_GATE_TARGET_SLOTS", "2")
        .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
        .env("GOODFETCH_GATE_TARGET_SLOT_HEADROOM_GB", "0")
        .env("GOODFETCH_GATE_TIMINGS", &timings_arg)
        .output()
        .unwrap();
    assert!(
        out2.status.success(),
        "PR #8 merge failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out2.stdout),
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(
        pool_dir.join("slots/main-seed").is_dir(),
        "expected pr-8 slot promoted to main-seed after gh pr merge"
    );

    let raw = std::fs::read_to_string(&timings_path).expect("timings JSONL written");
    let records: Vec<serde_json::Value> = raw
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("valid v2 JSONL"))
        .collect();
    assert_eq!(records.len(), 2, "timings:\n{raw}");
    assert_eq!(records[0]["target_pool"]["slot_key"], "pr-7");
    assert_eq!(records[0]["target_pool"]["outcome"], "miss");
    assert_eq!(records[0]["target_pool"]["slots_active"], 1);
    assert_eq!(records[1]["target_pool"]["slot_key"], "pr-8");
    assert_eq!(records[1]["target_pool"]["outcome"], "seed-hit");
    assert_eq!(records[1]["target_pool"]["slots_active"], 1);

    // Feed emitted JSONL directly into `xtask budgets --timings`.
    let report = workspace.xtask(&["budgets", "--timings", "gate-timings-pool.jsonl"]);
    assert_eq!(report.code, 0, "{}", report.stderr);
    assert!(
        report.stdout.contains(
            "gate-timing target-pool: 2 runs, hit-rate 50.0% (hit 0, seed-hit 1, miss 1, evicted 0, degraded-single 0,"
        ),
        "expected target-pool summary in budgets --timings:\n{}",
        report.stdout
    );
}

/// `#4370` (AS3): `ci/merge-pr.sh` closes FD 8 on its spawned gate subshell so
/// a detached descendant that outlives the gate never holds the shared
/// `quiet share` lock (`unknown holder` lockout).
#[test]
fn merge_pr_closes_quiet_share_lock_fd_8_for_spawned_children() {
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

    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let lock_path = workspace.path().join("quiet-share.lock");
    let lock_arg = lock_path.display().to_string();
    std::fs::write(stand_in.join("branch"), "change").unwrap();
    std::fs::write(stand_in.join("gate"), "full").unwrap();
    std::fs::write(stand_in.join("orphan-fd8"), "1").unwrap();

    let run = merge_with(
        &workspace,
        &stand_in,
        &[],
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_QUIET_SHARE_LOCK", &lock_arg),
        ],
    );
    let orphan_pid: Option<String> = std::fs::read_to_string(stand_in.join("orphan-pid"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let _cleanup = KillPid(orphan_pid.clone());

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    assert!(
        orphan_pid.is_some(),
        "stand-in pre-merge must have spawned the detached sleeper"
    );
    let fd8_state = std::fs::read_to_string(stand_in.join("fd8-state"))
        .unwrap_or_default()
        .trim()
        .to_owned();
    assert_eq!(
        fd8_state, "closed",
        "gate subshell child inherited FD 8 from ci/merge-pr.sh"
    );
    let probe = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&lock_path)
        .unwrap();
    assert!(
        probe.try_lock().is_ok(),
        "quiet-share lock remained held after ci/merge-pr.sh exited (orphaned child leaked FD 8)"
    );
}

/// Owner `--quick` override: forces `just pre-merge quick` even when
/// `xtask affected` returns `full`, records `"mode":"quick"` in gate timing
/// telemetry (parsed cleanly by `xtask budgets --timings`), verifies the
/// `quick` signed verdict, drops stale `stress-listings` with a warning, and
/// merges with `--quick` noted in the merge commit body.
#[test]
fn quick_override_forces_quick_gate_on_full_affected_records_mode_verifies_and_drops_stale_listings()
 {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let timings_path = workspace.path().join("gate-timings-quick.jsonl");
    let timings_arg = timings_path.to_str().unwrap().to_owned();
    std::fs::write(stand_in.join("gate"), "full").unwrap();
    std::fs::write(stand_in.join("merges-as"), &head).unwrap();
    std::fs::write(stand_in.join("base-listings"), "").unwrap();

    let run = merge_with(
        &workspace,
        &stand_in,
        &["--quick=owner-approved hotfix"],
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_GATE_TIMINGS", &timings_arg),
        ],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    assert_eq!(forms(&run), ["quick"], "{:?}", run.calls);
    assert!(
        run.calls
            .iter()
            .any(|call| call == &format!("just _gate-verify quick {head}")),
        "expected `_gate-verify quick {head}`: {:?}",
        run.calls
    );
    assert!(
        !run.calls
            .iter()
            .any(|call| call.contains("--allow-observe-t2-waived")),
        "--quick must not pass --allow-observe-t2-waived: {:?}",
        run.calls
    );
    assert!(
        !run.calls
            .iter()
            .any(|call| call.contains("stress listings")),
        "--quick must not invoke stress listings: {:?}",
        run.calls
    );
    let expected_reason = "`just pre-merge quick` (the owner asked for it with `--quick`, reason: owner-approved hotfix; running T1 quick checks without T2 integration suites, 20x stress or smoke journeys)";
    let merged = run
        .calls
        .iter()
        .find(|call| call.starts_with("gh pr merge "))
        .expect("gh pr merge call");
    assert!(
        merged.contains(&format!(
            "--body Merged on the local gate: {expected_reason} passed at {head}."
        )),
        "{merged}"
    );
    assert!(
        run.stdout
            .contains(&format!("The gate is {expected_reason}")),
        "{}",
        run.stdout
    );
    let merged_sha = workspace
        .git(&["rev-parse", "refs/heads/main"])
        .trim()
        .to_owned();
    let base_tip = workspace
        .git(&["rev-parse", &format!("{merged_sha}^1")])
        .trim()
        .to_owned();
    assert!(
        !listings(&workspace).join(&merged_sha).exists(),
        "merged commit must not get stress-listings when --quick merges an affected=full change"
    );
    assert!(
        listings(&workspace)
            .join(&base_tip)
            .join("listed")
            .is_file(),
        "base_tip stress-listings must remain preserved when --quick merges an affected=full change"
    );
    assert!(
        run.stdout.contains(
            "warning: a test reads the change the quick gate merged, so no stress listings of"
        ),
        "expected dropped stress-listings warning:\n{}",
        run.stdout
    );

    let raw = std::fs::read_to_string(&timings_path).expect("timings JSONL written");
    let rec: serde_json::Value = serde_json::from_str(raw.trim()).expect("valid JSONL record");
    assert_eq!(rec["gate"], "quick", "{rec}");
    assert_eq!(rec["mode"], "quick", "{rec}");
    assert_eq!(rec["outcome"], "pass", "{rec}");

    let report = workspace.xtask(&["budgets", "--timings", "gate-timings-quick.jsonl"]);
    assert_eq!(report.code, 0, "{}{}", report.stdout, report.stderr);
    assert!(
        report.stdout.contains("(1 runs, 0 failed)"),
        "{}",
        report.stdout
    );
}

/// Mutually exclusive combinations (`--full` + `--quick` and `--quick` +
/// `--observe-t2`) fail immediately with exit code 2 and a clear stderr
/// message before starting any gate process or taking locks.
#[rstest]
#[case::full_and_quick(&["--full", "--quick=hotfix"], "--full and --quick")]
#[case::quick_and_full(&["--quick=hotfix", "--full"], "--full and --quick")]
#[case::quick_and_observe_t2(&["--quick=hotfix", "--observe-t2"], "--quick and --observe-t2")]
#[case::observe_t2_and_quick(&["--observe-t2", "--quick=hotfix"], "--quick and --observe-t2")]
fn quick_override_rejects_mutually_exclusive_flags_with_exit_2(
    #[case] options: &[&str],
    #[case] expected_pair: &str,
) {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);

    let run = merge_with(
        &workspace,
        &stand_in,
        options,
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(2), "{}{}", run.stdout, run.stderr);
    assert!(
        run.stderr.contains("mutually exclusive") && run.stderr.contains(expected_pair),
        "expected clear mutually-exclusive stderr naming `{expected_pair}`, got:\n{}",
        run.stderr
    );
    assert_nothing_ran_or_held(&workspace, &run.calls);
}

/// `#4546` (`RT04`): when the invoking checkout lags behind `origin/<base>` on
/// commits touching `ci/` or `justfile`, `ci/merge-pr.sh` emits a non-blocking
/// `warning:` and still completes the merge.
#[test]
fn stale_checkout_lagging_on_ci_or_justfile_emits_non_blocking_warning_and_merges() {
    let workspace = repository();
    let path = workspace.path().display().to_string();
    workspace.git(&["remote", "add", "origin", &path]);
    let old_base = workspace.git(&["rev-parse", "main"]).trim().to_owned();

    // Advance `main` with a commit touching `justfile` (so `origin/main` moves
    // ahead on merge tooling), branch the PR off that updated `main`, and then
    // detach the invoking checkout back at `old_base`.
    workspace.git(&["checkout", "--quiet", "main"]);
    workspace.write("justfile", b"# updated recipe\n");
    commit_all(&workspace, "Update justfile on main");
    workspace.git(&["checkout", "--quiet", "-b", "pr-change", "main"]);
    workspace.write("change.txt", b"a change\n");
    commit_all(&workspace, "A change");
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    workspace.git(&["update-ref", &format!("refs/pull/{NUMBER}/head"), &head]);
    workspace.git(&["checkout", "--quiet", "--detach", &old_base]);

    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("branch"), "pr-change").unwrap();
    std::fs::write(stand_in.join("gate"), "quick").unwrap();

    let run = merge_with(
        &workspace,
        &stand_in,
        &[],
        &[("GOODFETCH_GATE_MIN_FREE_GB", "0")],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let combined = format!("{}{}", run.stdout, run.stderr);
    assert!(
        combined.contains(
            "warning: invoking checkout lags origin/main by 1 commit(s) touching ci/ or justfile"
        ),
        "expected non-blocking stale-checkout warning, got:\n{combined}"
    );
    assert!(
        run.calls
            .iter()
            .any(|call| call.starts_with("gh pr merge ")),
        "merge must still succeed despite stale-checkout warning: {:?}",
        run.calls
    );
}

/// `#4546` (`RT04`): `GOODFETCH_POST_MERGE_HOOK` runs detached strictly after
/// releasing both quiet-share and worktree locks with FD 8 closed on a green
/// merge.
#[test]
fn post_merge_hook_runs_detached_after_unlock_with_fd8_closed() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let lock_path = workspace.path().join("quiet-share.lock");
    let lock_arg = lock_path.display().to_string();
    let worktree_lock = workspace.path().join(".claude/worktrees/merge-gate.lock");
    let marker = workspace.path().join("post-merge-hook.out");
    let hook_path = workspace.path().join("post-merge-hook.sh");
    let hook_script = format!(
        "#!/usr/bin/env bash\n\
         set -euo pipefail\n\
         if {{ : >&8; }} 2>/dev/null; then fd8=open; else fd8=closed; fi\n\
         if [[ -e '{}' ]]; then wt_lock=present; else wt_lock=absent; fi\n\
         if perl -MFcntl=:flock -e 'open(my $f, \">>\", $ARGV[0]) or exit 2; exit(flock($f, LOCK_EX | LOCK_NB) ? 0 : 1)' '{}'; then qs_lock=free; else qs_lock=held; fi\n\
         printf 'fd8=%s\\nwt_lock=%s\\nqs_lock=%s\\n' \"$fd8\" \"$wt_lock\" \"$qs_lock\" > '{}'\n",
        worktree_lock.display(),
        lock_path.display(),
        marker.display(),
    );
    std::fs::write(&hook_path, hook_script).unwrap();
    std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let hook_arg = hook_path.display().to_string();

    std::fs::write(stand_in.join("gate"), "quick").unwrap();

    let run = merge_with(
        &workspace,
        &stand_in,
        &[],
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_QUIET_SHARE_LOCK", &lock_arg),
            ("GOODFETCH_POST_MERGE_HOOK", &hook_arg),
        ],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !marker.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        marker.exists(),
        "post-merge hook did not write marker file within timeout"
    );
    let output = std::fs::read_to_string(&marker).unwrap();
    assert!(output.contains("fd8=closed"), "{output}");
    assert!(output.contains("wt_lock=absent"), "{output}");
    assert!(output.contains("qs_lock=free"), "{output}");
}

/// `#4546` (`RT04`): `GOODFETCH_POST_MERGE_HOOK` does not run when the gate
/// fails without merging.
#[test]
fn post_merge_hook_skips_on_red_gate() {
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    let marker = workspace.path().join("post-merge-hook-red.out");
    let hook_path = workspace.path().join("post-merge-hook-red.sh");
    let hook_script = format!("#!/usr/bin/env bash\necho fired > '{}'\n", marker.display());
    std::fs::write(&hook_path, hook_script).unwrap();
    std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let hook_arg = hook_path.display().to_string();

    std::fs::write(stand_in.join("gate"), "quick").unwrap();
    std::fs::write(stand_in.join("failing"), "1").unwrap();

    let run = merge_with(
        &workspace,
        &stand_in,
        &[],
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("GOODFETCH_POST_MERGE_HOOK", &hook_arg),
        ],
    );

    assert_ne!(run.code, Some(0), "expected red gate failure");
    assert!(
        !marker.exists(),
        "post-merge hook must not fire when the gate fails without merging"
    );
}

#[test]
fn merge_pr_forces_cargo_incremental_zero_unsets_sccache_incremental_and_prunes_stale_incremental()
{
    let (workspace, head) = pull_request();
    let stand_in = stand_ins(&workspace, &head);
    std::fs::write(stand_in.join("gate"), "quick").unwrap();
    let probe = stand_in.join("record-incremental-env");
    std::fs::write(&probe, "1").unwrap();

    // Pre-populate a stale incremental cache inside an existing merge-gate worktree's target/.
    workspace.git(&[
        "worktree",
        "add",
        "--quiet",
        "--detach",
        ".claude/worktrees/merge-gate",
        "origin/main",
    ]);
    let stale_inc = workspace
        .path()
        .join(".claude/worktrees/merge-gate/target/debug/incremental/stale-crate");
    std::fs::create_dir_all(&stale_inc).unwrap();
    std::fs::write(stale_inc.join("session.bin"), b"stale").unwrap();

    let run = merge_with(
        &workspace,
        &stand_in,
        &[],
        &[
            ("GOODFETCH_GATE_MIN_FREE_GB", "0"),
            ("CARGO_INCREMENTAL", "1"),
            ("SCCACHE_ALLOW_INCREMENTAL", "1"),
        ],
    );

    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let recorded = std::fs::read_to_string(stand_in.join("record-incremental-env.out")).unwrap();
    assert!(
        recorded.contains("CARGO_INCREMENTAL=0\n"),
        "merge-pr.sh must force CARGO_INCREMENTAL=0 even when caller sets 1:\n{recorded}"
    );
    assert!(
        recorded.contains("SCCACHE_ALLOW_INCREMENTAL=unset\n"),
        "merge-pr.sh must unset SCCACHE_ALLOW_INCREMENTAL:\n{recorded}"
    );
    assert!(
        recorded.contains("pre_incremental=absent\n"),
        "merge-pr.sh must remove stale target/debug/incremental before running pre-merge:\n{recorded}"
    );
    let post_inc = workspace
        .path()
        .join(".claude/worktrees/merge-gate/target/debug/incremental");
    assert!(
        !post_inc.exists(),
        "merge-pr.sh sweep must remove any target/debug/incremental created during the gate"
    );
}
