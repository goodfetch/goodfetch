//! The fuzzing run (`just fuzz-nightly`, `ci/fuzz-nightly.sh`; TESTING.md,
//! Fuzzing): every `cargo-fuzz` target of the fuzz crates' manifests, run on
//! `main`'s head on the gate host, started by hand, giving way to a gate. The
//! script runs against stand-ins for `cargo` and `gh` that record each call, in
//! a throwaway repository holding `origin/main`'s script; the private fuzzing
//! repository is a local one. The local gate's tooling declares no Feature.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::common::helpers::repository;
use crate::common::helpers::runs;
use crate::common::helpers::until;
use crate::common::workspace::{Started, Workspace, write_executable};

/// Ambient fuzz/gate environment variables stripped before explicit `.env(...)`
/// overrides in dry-run subtests (`E11`).
const AMBIENT_FUZZ_ENV_VARS: &[&str] = &[
    "GOODFETCH_FUZZ_MODE",
    "GOODFETCH_FUZZ_ALLOW_SINGLE_ROUND",
    "GOODFETCH_FUZZ_STAGE",
    "GOODFETCH_FUZZ_DRY_RUN",
    "GOODFETCH_FUZZ_CMIN_TARGET_SECONDS",
    "GOODFETCH_FUZZ_UNIT_TIMEOUT_S",
    "GOODFETCH_FUZZ_TARGET_SECONDS",
    "GOODFETCH_GATE_CORES",
];

fn clear_ambient_fuzz_env(cmd: &mut Command) -> &mut Command {
    for var in AMBIENT_FUZZ_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd
}

/// The toolchain of the repository's `ci/sanitizer-toolchain.toml`, which the
/// fixture holds.
fn pinned_toolchain() -> String {
    let pins = repository_file("ci/sanitizer-toolchain.toml");
    let pins = String::from_utf8(pins).unwrap();
    pins.lines()
        .find_map(|line| line.strip_prefix("toolchain = \""))
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap()
        .to_owned()
}

/// A file of the repository, as the commit under test holds it.
fn repository_file(path: &str) -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(path)).unwrap()
}

/// A fuzz crate's manifest with these targets, a `cargo-fuzz` crate or not.
fn manifest(package: &str, fuzz: bool, targets: &[&str]) -> String {
    use std::fmt::Write as _;
    let mut text = format!(
        "[package]\nname = \"{package}\"\nversion = \"0.0.0\"\n\n[package.metadata]\ncargo-fuzz = {fuzz}\n\n[workspace]\n"
    );
    for target in targets {
        write!(
            text,
            "\n[[bin]]\nname = \"{target}\"\npath = \"fuzz_targets/{target}.rs\"\ntest = false\n"
        )
        .unwrap();
    }
    text
}

/// Initializes a fixture repository whose `origin` is itself, with `main`
/// holding the fuzz scripts, pinned toolchain, and `extra_files`.
fn fuzz_repository_with_files(extra_files: &[(&str, Vec<u8>)], commit_message: &str) -> Workspace {
    let workspace = repository();
    let path = workspace.path().display().to_string();
    workspace.git(&["remote", "add", "origin", &path]);
    workspace.git(&["switch", "--quiet", "main"]);
    let base_files: [(&str, Vec<u8>); 3] = [
        ("ci/fuzz-nightly.sh", repository_file("ci/fuzz-nightly.sh")),
        (
            "ci/gate-worktree.sh",
            repository_file("ci/gate-worktree.sh"),
        ),
        (
            "ci/sanitizer-toolchain.toml",
            repository_file("ci/sanitizer-toolchain.toml"),
        ),
    ];
    for (file, contents) in base_files.iter().chain(extra_files.iter()) {
        workspace.write(file, contents);
        workspace.git(&["add", file]);
    }
    workspace.git(&["commit", "--quiet", "--message", commit_message]);
    workspace.git(&["switch", "--quiet", "change"]);
    workspace
}

/// The fixture as a repository whose `origin` is itself, `main` holding the
/// script and two fuzz crates, `a` with targets `one` (with a dictionary) and
/// `two`, `b` with `three`, and a crate `c` whose `fuzz/` is no `cargo-fuzz`
/// crate.
fn fuzz_repository() -> Workspace {
    let files: Vec<(&str, Vec<u8>)> = vec![
        (
            "crates/a/fuzz/Cargo.toml",
            manifest("a-fuzz", true, &["one", "two"]).into_bytes(),
        ),
        ("crates/a/fuzz/one/seeds/seed", b"1".to_vec()),
        ("crates/a/fuzz/one/dictionary.dict", b"\"{\"\n".to_vec()),
        ("crates/a/fuzz/two/seeds/seed", b"2".to_vec()),
        (
            "crates/b/fuzz/Cargo.toml",
            manifest("b-fuzz", true, &["three"]).into_bytes(),
        ),
        ("crates/b/fuzz/three/seeds/seed", b"3".to_vec()),
        (
            "crates/c/fuzz/Cargo.toml",
            manifest("c-fuzz", false, &["not_a_target"]).into_bytes(),
        ),
    ];
    fuzz_repository_with_files(&files, "Add the fuzz crates")
}

/// Writes a stand-in `sudo` into `bin_dir` that denies reads of credential
/// files (`hosts.yml`, `.git-credentials`, `.env`) and executes any other
/// command.
fn write_isolated_sudo(bin_dir: &Path) {
    write_executable(
        &bin_dir.join("sudo"),
        r#"#!/bin/sh
# sudo -n -u goodfetch-fuzz -- env -i ... <cmd> [args...]
while [ "$1" != -- ] && [ $# -gt 0 ]; do shift; done
[ "$1" = -- ] && shift
for arg in "$@"; do
  case "$arg" in
    *hosts.yml|*git-credentials|*.env) exit 1 ;;
  esac
done
exec "$@"
"#,
    );
}

/// The input `cargo fuzz tmin`'s stand-in leaves, and its base64.
const SHRUNK: &str = "shrunk-input-9c2e";
const SHRUNK_IN_BASE64: &str = "c2hydW5rLWlucHV0LTljMmU=";

/// Stand-ins for `cargo` and `gh` that append each call to `calls` as
/// `<program> <arguments>|<token>|<HOME>|<folder>|<RUSTFLAGS>|<TMPDIR>` (for
/// `cargo`; `gh` records the first four fields), `<token>` being `token` when
/// `GITHUB_TOKEN` or `GH_TOKEN` is set and `none` otherwise.
///
/// `cargo +<toolchain> fuzz run` grows its first corpus by two inputs; for a
/// target `crashing` lists, it leaves a crash in its artifact prefix and fails;
/// for a target `holding` lists, it notes its process in `held` and waits while
/// `hold` exists, and told to stop meanwhile it notes in `stopped` whether the
/// job's lock is still `locked` or already `free`, and ends. `cargo fuzz tmin`
/// writes [`SHRUNK`] to its exact artifact path. `gh issue list` prints the
/// content of `open`, the open ticket's number its `--jq` would print, or
/// nothing; `gh issue create` notes its process in `gh-held` and waits while
/// `gh-hold` exists, then keeps its body as `body-<n>` and prints its issue's
/// address, `<n>` counting from 1; `gh issue comment` keeps its body as
/// `comment` and prints the comment's address.
fn stand_ins(workspace: &Workspace) -> PathBuf {
    let folder = workspace.path().join("stand-in");
    std::fs::create_dir_all(&folder).unwrap();
    let lock = workspace.path().join(".claude/worktrees/fuzz-nightly.lock");
    write_cargo_stand_in(&folder, &lock);
    write_gh_stand_in(&folder);
    folder
}

const CARGO_STAND_IN_TEMPLATE: &str = r#"#!/bin/sh
token=none
if [ -n "${GITHUB_TOKEN:-}${GH_TOKEN:-}" ]; then token=token; fi
echo "cargo $*|$token|$HOME|$PWD|${RUSTFLAGS:-}|${TMPDIR:-}" >>"__CALLS__"
[ "$2" = fuzz ] || exit 0
command=$3
shift 3
target="" corpus="" artifacts="" exact="" target_dir="" is_replay=0
while [ $# -gt 0 ]; do
  case $1 in
    --fuzz-dir) shift ;;
    --target-dir) shift; target_dir=$1 ;;
    -artifact_prefix=*) artifacts=${1#-artifact_prefix=} ;;
    -exact_artifact_path=*) exact=${1#-exact_artifact_path=} ;;
    -runs=0) is_replay=1 ;;
    -*) ;;
    *) if [ -z "$target" ]; then target=$1; elif [ -z "$corpus" ]; then corpus=$1; fi ;;
  esac
  shift
done
case $command in
  build)
    if [ -f "__FAILING_BUILD__" ] && grep -qxF "$(basename "$PWD")" "__FAILING_BUILD__"; then exit 1; fi
    if [ -f "__EMIT_ENGINE_RLIBS__" ] && [ -n "$target_dir" ]; then
      mkdir -p "$target_dir/release/deps"
      : >"$target_dir/release/deps/libgoodfetch_engine-$(basename "$PWD").rlib"
    fi
    if [ -f "__EMIT_ENGINE_RLIB_FIXED__" ] && [ -n "$target_dir" ]; then
      mkdir -p "$target_dir/release/deps"
      : >"$target_dir/release/deps/libgoodfetch_engine-$(cat "__EMIT_ENGINE_RLIB_FIXED__").rlib"
    fi
    ;;
  run)
    mkdir -p "$corpus"
    if [ "$is_replay" -eq 0 ]; then : >"$corpus/grown-1"; : >"$corpus/grown-2"; fi
    if [ -f "__SLOW_UNIT__" ] && grep -qxF "$target" "__SLOW_UNIT__"; then
      mkdir -p "$artifacts"
      printf 'slow-input-payload' >"${artifacts}slow-unit-deadbeef"
    fi
    if [ -f "__HOLDING__" ] && grep -qxF "$target" "__HOLDING__"; then
      trap 'held=free; if [ -f "__LOCK__/pid" ]; then held=locked; fi; echo $held >"__STOPPED__"; echo $held >"__STOPPED__-$target"; exit 143' TERM
      echo $$ >"__HELD__"; echo $$ >"__HELD__-$target"
      ticks=0
      while [ -f "__HOLD__" ] && [ "$ticks" -lt 6000 ]; do sleep 0.02; ticks=$((ticks + 1)); done
    fi
    if [ -f "__BLOCK_STATUS__" ] && grep -qxF "$target" "__BLOCK_STATUS__"; then
      night_dir=$(dirname "$(dirname "$(dirname "$artifacts")")")
      rel_key="$(basename "$(dirname "$artifacts")")/$target"
      rm -rf "$night_dir/status/$rel_key" && mkdir -p "$night_dir/status/$rel_key"
      exit 0
    fi
    if [ -f "__CRASHING__" ] && grep -qxF "$target" "__CRASHING__"; then
      i=1
      while [ "$i" -le 70 ]; do echo "crash-log-line-$i for $target"; i=$((i + 1)); done
      mkdir -p "$artifacts"
      printf 'the crashing input' >"${artifacts}crash-0a1b"
      exit 1
    fi
    ;;
  cmin)
    if [ -f "__CMIN_IGNORE_TERM__" ] && grep -qxF "$target" "__CMIN_IGNORE_TERM__"; then
      trap '' TERM
      echo $$ >"__CMIN_HELD__-$target"
      ticks=0
      while [ -f "__CMIN_HOLD__" ] && [ "$ticks" -lt 6000 ]; do sleep 0.02; ticks=$((ticks + 1)); done
    elif [ -f "__CMIN_HOLDING__" ] && grep -qxF "$target" "__CMIN_HOLDING__"; then
      trap 'held=free; if [ -f "__LOCK__/pid" ]; then held=locked; fi; echo $held >"__CMIN_STOPPED__-$target"; exit 143' TERM
      echo $$ >"__CMIN_HELD__-$target"
      ticks=0
      while [ -f "__CMIN_HOLD__" ] && [ "$ticks" -lt 6000 ]; do sleep 0.02; ticks=$((ticks + 1)); done
    fi
    ;;
  tmin) printf '__SHRUNK__' >"$exact" ;;
esac
"#;

fn write_cargo_stand_in(folder: &Path, lock: &Path) {
    let replacements = [
        ("__CALLS__", folder.join("calls").display().to_string()),
        (
            "__FAILING_BUILD__",
            folder.join("failing-build").display().to_string(),
        ),
        (
            "__EMIT_ENGINE_RLIBS__",
            folder.join("emit-engine-rlibs").display().to_string(),
        ),
        (
            "__EMIT_ENGINE_RLIB_FIXED__",
            folder.join("emit-engine-rlib-fixed").display().to_string(),
        ),
        (
            "__SLOW_UNIT__",
            folder.join("slow-unit").display().to_string(),
        ),
        ("__HOLDING__", folder.join("holding").display().to_string()),
        ("__HELD__", folder.join("held").display().to_string()),
        ("__HOLD__", folder.join("hold").display().to_string()),
        (
            "__CMIN_IGNORE_TERM__",
            folder.join("cmin-ignore-term").display().to_string(),
        ),
        (
            "__CMIN_HOLDING__",
            folder.join("cmin-holding").display().to_string(),
        ),
        (
            "__CMIN_HELD__",
            folder.join("cmin-held").display().to_string(),
        ),
        (
            "__CMIN_HOLD__",
            folder.join("cmin-hold").display().to_string(),
        ),
        (
            "__CMIN_STOPPED__",
            folder.join("cmin-stopped").display().to_string(),
        ),
        ("__STOPPED__", folder.join("stopped").display().to_string()),
        (
            "__BLOCK_STATUS__",
            folder.join("block-status").display().to_string(),
        ),
        (
            "__CRASHING__",
            folder.join("crashing").display().to_string(),
        ),
        ("__LOCK__", lock.display().to_string()),
        ("__SHRUNK__", SHRUNK.to_owned()),
    ];
    let mut cargo = CARGO_STAND_IN_TEMPLATE.to_owned();
    for (needle, value) in replacements {
        cargo = cargo.replace(needle, &value);
    }
    write_executable(&folder.join("cargo"), &cargo);
}

fn write_gh_stand_in(folder: &Path) {
    let gh = format!(
        r#"#!/bin/sh
token=none
if [ -n "${{GITHUB_TOKEN:-}}${{GH_TOKEN:-}}" ]; then token=token; fi
echo "gh $*|$token|$HOME|$PWD" >>"{calls}"
command="$1 $2"
issue=${{3:-}}
body=""
while [ $# -gt 0 ]; do
  if [ "$1" = --body-file ]; then body=$2; fi
  shift
done
case $command in
  "issue list") cat "{open}" 2>/dev/null || true ;;
  "issue create")
    if [ -f "{folder}/gh-hold" ]; then
      echo $$ >"{folder}/gh-held"
      ticks=0
      while [ -f "{folder}/gh-hold" ] && [ "$ticks" -lt 6000 ]; do sleep 0.02; ticks=$((ticks + 1)); done
    fi
    n=$(( $(cat "{count}" 2>/dev/null || echo 0) + 1 ))
    echo $n >"{count}"
    cp "$body" "{folder}/body-$n"
    echo "https://github.com/example/issues/$n"
    ;;
  "issue comment")
    cp "$body" "{folder}/comment"
    echo "https://github.com/example/issues/$issue#issuecomment-1"
    ;;
esac
"#,
        calls = folder.join("calls").display(),
        open = folder.join("open").display(),
        count = folder.join("count").display(),
        folder = folder.display(),
    );
    write_executable(&folder.join("gh"), &gh);
}

/// A clone of a private fuzzing repository, a local bare one, with one commit.
fn fuzzing_clone(workspace: &Workspace) -> (PathBuf, PathBuf) {
    let bare = workspace.path().join("fuzzing.git");
    let clone = workspace.path().join("fuzzing");
    workspace.git(&[
        "init",
        "--quiet",
        "--bare",
        "--initial-branch=main",
        "fuzzing.git",
    ]);
    workspace.git(&["clone", "--quiet", "fuzzing.git", "fuzzing"]);
    workspace.write("fuzzing/README.md", b"Fuzzing's inputs\n");
    workspace.git(&["-C", "fuzzing", "add", "README.md"]);
    workspace.git(&["-C", "fuzzing", "commit", "--quiet", "--message", "Start"]);
    workspace.git(&["-C", "fuzzing", "push", "--quiet", "origin", "main"]);
    (bare, clone)
}

struct Night {
    code: Option<i32>,
    calls: Vec<String>,
    results: String,
    log: String,
}

impl Night {
    /// The calls that start with `start`: a program, `cargo` or `gh`, and
    /// the first of its arguments.
    fn calls_of(&self, start: &str) -> Vec<&str> {
        self.calls
            .iter()
            .map(String::as_str)
            .filter(|call| call.starts_with(start))
            .collect()
    }
}

/// The job's command as cron runs it, with the stand-ins first on `PATH`, the
/// logs in the workspace, both tokens set, and these variables added. Its
/// untrusted steps run as the test's own user (an empty
/// `GOODFETCH_FUZZ_USER`), and its home is the workspace's `home/`.
fn job(workspace: &Workspace, stand_in: &Path, variables: &[(&str, &str)]) -> Command {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/fuzz-nightly.sh");
    let mut command = workspace.command("perl");
    command
        .args([
            "-e",
            "$SIG{$_} = \"DEFAULT\" for qw(HUP INT TERM); exec { $ARGV[0] } @ARGV or die $!;",
        ])
        .arg(script)
        .arg("origin/main")
        .env("PATH", format!("{}:/usr/bin:/bin", stand_in.display()))
        .env("HOME", workspace.path().join("home"))
        .env("GOODFETCH_FUZZ_USER", "")
        .env("GOODFETCH_FUZZ_LOG", workspace.path().join("logs"))
        .env(
            "GOODFETCH_FUZZ_REPOSITORY",
            workspace.path().join("fuzzing"),
        )
        .env("GOODFETCH_FUZZ_SECONDS", "60")
        .env("GOODFETCH_FUZZ_CORES", "2")
        .env("GITHUB_TOKEN", "a-token")
        .env("GH_TOKEN", "a-token")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Gate host")
        .env("GIT_AUTHOR_EMAIL", "gate@example.invalid")
        .env("GIT_COMMITTER_NAME", "Gate host")
        .env("GIT_COMMITTER_EMAIL", "gate@example.invalid")
        .env_remove("CARGO_HOME")
        .env_remove("RUSTUP_HOME")
        .envs(variables.iter().copied());
    command
}

/// Runs the job to its end.
fn night(workspace: &Workspace, stand_in: &Path) -> Night {
    let output = job(workspace, stand_in, &[]).output().unwrap();
    night_ended(workspace, stand_in, output.status.code())
}

/// What a night that ended with `code` left: its calls, its line and its log.
fn night_ended(workspace: &Workspace, stand_in: &Path, code: Option<i32>) -> Night {
    let logs = workspace.path().join("logs");
    let read = |path: PathBuf| std::fs::read_to_string(path).unwrap_or_default();
    let log = std::fs::read_dir(&logs)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "log"))
                .map(|entry| read(entry.path()))
                .collect()
        })
        .unwrap_or_default();
    Night {
        code,
        calls: read(stand_in.join("calls"))
            .lines()
            .map(str::to_owned)
            .collect(),
        results: read(logs.join("results.txt")),
        log,
    }
}

fn job_lock(workspace: &Workspace) -> PathBuf {
    workspace.path().join(".claude/worktrees/fuzz-nightly.lock")
}

/// The target and the time limit of a `cargo fuzz run` call.
fn target_and_limit(call: &str) -> (String, String) {
    let arguments: Vec<&str> = call.split('|').next().unwrap().split(' ').collect();
    let after_target_dir = arguments
        .iter()
        .position(|argument| *argument == "--target-dir")
        .unwrap()
        + 2;
    let limit = arguments
        .iter()
        .find_map(|argument| argument.strip_prefix("-max_total_time="))
        .unwrap();
    (arguments[after_target_dir].to_owned(), limit.to_owned())
}

/// Every target of every `cargo-fuzz` manifest runs once, on the pinned
/// toolchain, each for the same share of the night; the night's line counts
/// the targets and those whose corpus grew, and the job lets its lock go.
#[test]
fn each_target_of_the_manifests_runs_once_with_one_time_limit() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);

    let night = night(&workspace, &stand_in);

    assert_eq!(night.code, Some(0), "{}", night.log);
    let toolchain = pinned_toolchain();
    let runs = night.calls_of(&format!("cargo +{toolchain} fuzz run "));
    let mut ran: Vec<(String, String)> = runs.iter().map(|call| target_and_limit(call)).collect();
    ran.sort();
    // Three targets on two cores: two rounds of the night's 60 seconds.
    assert_eq!(
        ran,
        [("one", "30"), ("three", "30"), ("two", "30")]
            .map(|(target, limit)| (target.to_owned(), limit.to_owned())),
        "{:?}",
        night.calls
    );
    let commit = workspace.git(&["rev-parse", "main"]);
    assert!(
        night.results.ends_with(&format!(
            " {} fuzz=pass targets=3 seconds=30 grew=3/3 corpora=local (no clone of the fuzzing repository)\n",
            commit.trim()
        )),
        "{}",
        night.results
    );
    assert!(!job_lock(&workspace).exists());
}

/// A run lists the target's private corpus before its committed seeds, so it
/// grows the corpus and never the seeds, and passes the target's dictionary.
#[test]
fn a_run_lists_the_private_corpus_before_the_committed_seeds() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);

    let night = night(&workspace, &stand_in);

    let toolchain = pinned_toolchain();
    let runs = night.calls_of(&format!("cargo +{toolchain} fuzz run "));
    let one = runs.iter().find(|call| call.contains(" one ")).unwrap();
    let corpus = workspace.path().join("logs/corpus/a/one");
    assert!(
        one.contains(&format!(" one {} fuzz/one/seeds -- ", corpus.display())),
        "{one}"
    );
    assert!(one.contains(" -dict=fuzz/one/dictionary.dict"), "{one}");
}

/// The build, the runs and the pruning get no token, and a home of the
/// night's own, so they find no configuration of the user's that holds one.
#[test]
fn no_token_and_not_the_users_home_reach_what_builds_and_runs_the_targets() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);

    let night = night(&workspace, &stand_in);

    let logs = workspace.path().join("logs").display().to_string();
    let cargo = night.calls_of("cargo ");
    assert!(!cargo.is_empty(), "{}", night.log);
    for call in cargo {
        let fields: Vec<&str> = call.split('|').collect();
        assert_eq!(fields[1], "none", "a token reached {call}");
        assert!(
            fields[2].starts_with(&logs) && fields[2].ends_with("/home"),
            "the user's home reached {call}"
        );
    }
}

/// A night whose untrusted steps can read a file that holds the job's
/// credentials, gh's `hosts.yml` under the job user's home or the main
/// checkout's `.env`, builds and runs nothing, and its line names the file:
/// on the gate host they run as a user that cannot (`ci/fuzz-user.sh`).
#[rstest::rstest]
#[case::the_gh_hosts_file("home/.config/gh/hosts.yml")]
#[case::the_checkouts_env_file(".env")]
fn a_night_whose_untrusted_steps_can_read_a_credential_builds_nothing(#[case] secret: &str) {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    workspace.write(secret, b"a-token\n");

    let night = night(&workspace, &stand_in);

    assert_eq!(night.code, Some(1), "{}", night.log);
    assert!(night.calls_of("cargo ").is_empty(), "{:?}", night.calls);
    assert!(
        night
            .results
            .contains(" fuzz=fail (the untrusted steps can read ")
            && night.results.ends_with(&format!("/{secret})\n")),
        "{}",
        night.results
    );
}

/// After the runs, each target's corpus is pruned with `cargo fuzz cmin`.
#[test]
fn each_corpus_is_pruned_after_the_runs() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);

    let night = night(&workspace, &stand_in);

    let toolchain = pinned_toolchain();
    let corpora = workspace.path().join("logs/corpus");
    let prunes = night.calls_of(&format!("cargo +{toolchain} fuzz cmin "));
    for target in ["a/one", "a/two", "b/three"] {
        let (_, name) = target.split_once('/').unwrap();
        let corpus = format!(" {name} {}|", corpora.join(target).display());
        assert!(
            prunes.iter().any(|call| call.contains(&corpus)),
            "{target}: {:?}",
            night.calls
        );
    }
}

/// Who holds a lock the job gives way to.
#[derive(Clone, Copy)]
enum Busy {
    /// `just merge`'s gate.
    MergeGate,
    /// A test-health run, in the backstop's worktree.
    TestHealth,
    /// The backstop's full run.
    Backstop,
}

/// A night that finds a gate running, or a scheduled heavy run in the
/// backstop's worktree, starts nothing, writes its skipped line and lets its
/// own lock go: the job gives way, it never makes a gate wait.
#[rstest::rstest]
#[case::the_merge_gate(Busy::MergeGate, "the merge gate is running")]
#[case::a_test_health_run(Busy::TestHealth, "the backstop's worktree is busy")]
#[case::the_backstop(Busy::Backstop, "the backstop's worktree is busy")]
fn with_a_gate_or_a_heavy_run_holding_its_lock_the_night_starts_nothing(
    #[case] busy: Busy,
    #[case] said: &str,
) {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    let mut holder = Command::new("sleep")
        .arg("600")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let lock = match busy {
        Busy::MergeGate => ".claude/worktrees/merge-gate.lock",
        Busy::TestHealth | Busy::Backstop => ".claude/worktrees/gate-backstop.lock",
    };
    workspace.write(&format!("{lock}/pid"), holder.id().to_string().as_bytes());
    if let Busy::TestHealth = busy {
        workspace.write(&format!("{lock}/test-health"), b"");
    }

    let night = night(&workspace, &stand_in);

    holder.kill().unwrap();
    holder.wait().unwrap();
    assert_eq!(night.code, Some(1), "{}", night.log);
    assert!(night.calls_of("cargo ").is_empty(), "{:?}", night.calls);
    assert!(
        night
            .results
            .ends_with(&format!(" fuzz=skipped ({said})\n")),
        "{}",
        night.results
    );
    assert!(!job_lock(&workspace).exists());
}

/// Starts the job and leaves it running, until the test ends at the latest.
fn started_job(workspace: &Workspace, stand_in: &Path) -> Started {
    Started::spawn(
        job(workspace, stand_in, &[])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
}

/// A gate that starts during a night stops the job (`ci/merge-pr.sh`): the
/// job stops the target that runs and waits for it, writes its line, which
/// says stopped, and only then lets its lock go, which ends the gate's wait.
#[rstest::rstest]
#[case::sigterm("-TERM")]
#[case::sighup("-HUP")]
#[case::sigint("-INT")]
fn a_stop_ends_the_running_target_before_the_jobs_lock_goes(#[case] stop: &str) {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    std::fs::write(stand_in.join("hold"), "").unwrap();
    std::fs::write(stand_in.join("holding"), "one\n").unwrap();
    let mut job = started_job(&workspace, &stand_in);
    let held = stand_in.join("held");
    until("the target's run", || {
        std::fs::read_to_string(&held).is_ok_and(|process| process.ends_with('\n'))
    });
    let target = std::fs::read_to_string(&held).unwrap().trim().to_owned();
    // The process a gate signals: the one the job's lock names.
    let process = std::fs::read_to_string(job_lock(&workspace).join("pid")).unwrap();

    let sent = Command::new("kill")
        .args([stop, process.trim()])
        .status()
        .unwrap();
    let code = job.wait().code();
    // A target the stop did not reach would wait on for ever.
    std::fs::remove_file(stand_in.join("hold")).unwrap();

    assert!(sent.success());
    assert_eq!(code, Some(143));
    assert_eq!(
        std::fs::read_to_string(stand_in.join("stopped")).ok(),
        Some("locked\n".to_owned())
    );
    assert!(!runs(&target));
    assert!(!job_lock(&workspace).exists());
    let night = night_ended(&workspace, &stand_in, code);
    assert!(
        night.results.ends_with(" fuzz=stopped\n"),
        "{}",
        night.results
    );
    assert!(night.calls_of("gh ").is_empty(), "{:?}", night.calls);
}

/// A crash is shrunk with `cargo fuzz tmin`, filed with its input as an issue of
/// the private fuzzing repository, and named in a ticket of the main tracker
/// that links that issue without the input; the night's pruned corpora and the
/// input are pushed to the private repository. Filing and pushing hold the
/// token the run did not have.
#[test]
fn a_crash_is_shrunk_and_filed_privately_and_the_ticket_holds_no_input() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    let (bare, clone) = fuzzing_clone(&workspace);
    std::fs::write(stand_in.join("crashing"), "two\n").unwrap();

    let night = night(&workspace, &stand_in);

    assert_eq!(night.code, Some(1), "{}", night.log);
    let toolchain = pinned_toolchain();
    let shrinks = night.calls_of(&format!("cargo +{toolchain} fuzz tmin "));
    assert_eq!(shrinks.len(), 1, "{:?}", night.calls);
    assert!(shrinks[0].contains(" two "), "{}", shrinks[0]);
    assert!(
        shrinks[0].contains("--target-dir ") && shrinks[0].contains("/target/fuzz/shared/"),
        "expected keyed shared target-dir in {}",
        shrinks[0]
    );
    let created = night.calls_of("gh issue create ");
    assert_eq!(created.len(), 2, "{:?}", night.calls);
    for call in &created {
        assert!(call.contains("|token|"), "{call}");
    }
    assert!(
        created[0].ends_with(&format!("|{}", clone.display())),
        "{}",
        created[0]
    );
    let private = std::fs::read_to_string(stand_in.join("body-1")).unwrap();
    assert!(private.contains(SHRUNK_IN_BASE64), "{private}");
    assert!(!created[1].ends_with(&format!("|{}", clone.display())));
    let ticket = std::fs::read_to_string(stand_in.join("body-2")).unwrap();
    assert!(ticket.contains("`two`"), "{ticket}");
    assert!(
        ticket.contains("https://github.com/example/issues/1"),
        "{ticket}"
    );
    assert!(
        !ticket.contains(SHRUNK_IN_BASE64) && !ticket.contains(SHRUNK),
        "{ticket}"
    );
    assert!(
        night.results.contains(
            " fuzz=crash (two: https://github.com/example/issues/1, https://github.com/example/issues/2) "
        ),
        "{}",
        night.results
    );
    assert!(
        night.results.ends_with(" corpora=pushed\n"),
        "{}",
        night.results
    );
    let pushed = |path: &str| {
        Command::new("git")
            .args(["--git-dir", bare.to_str().unwrap(), "cat-file", "-e"])
            .arg(format!("main:{path}"))
            .status()
            .unwrap()
            .success()
    };
    assert!(pushed("corpus/a/one/grown-1"), "{}", night.log);
    assert!(pushed("corpus/b/three/grown-2"), "{}", night.log);
    let input = Command::new("git")
        .args([
            "--git-dir",
            bare.to_str().unwrap(),
            "ls-tree",
            "-r",
            "--name-only",
            "main",
            "crashes/a/two",
        ])
        .output()
        .unwrap();
    assert!(!input.stdout.is_empty(), "{}", night.log);
}

/// A new crash of a target whose ticket is still open gets its own private
/// issue, and a comment on that ticket links it in place of a second ticket.
#[test]
fn a_crash_of_a_target_whose_ticket_is_open_is_noted_on_that_ticket() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    fuzzing_clone(&workspace);
    std::fs::write(stand_in.join("crashing"), "two\n").unwrap();
    std::fs::write(stand_in.join("open"), "7\n").unwrap();

    let night = night(&workspace, &stand_in);

    assert_eq!(night.code, Some(1), "{}", night.log);
    assert_eq!(
        night.calls_of("gh issue create ").len(),
        1,
        "{:?}",
        night.calls
    );
    assert_eq!(
        night.calls_of("gh issue comment 7 ").len(),
        1,
        "{:?}",
        night.calls
    );
    let comment = std::fs::read_to_string(stand_in.join("comment")).unwrap();
    assert!(
        comment.contains("https://github.com/example/issues/1"),
        "{comment}"
    );
    assert!(!comment.contains(SHRUNK), "{comment}");
    assert!(
        night.results.contains(
            " fuzz=crash (two: https://github.com/example/issues/1, https://github.com/example/issues/7#issuecomment-1) "
        ),
        "{}",
        night.results
    );
}

/// A stop that comes while the night files a crash waits for the filing: the
/// private issue gets its ticket, and the line says what was filed.
#[test]
fn a_stop_while_the_night_files_waits_for_the_filing() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    fuzzing_clone(&workspace);
    std::fs::write(stand_in.join("crashing"), "two\n").unwrap();
    std::fs::write(stand_in.join("gh-hold"), "").unwrap();
    let mut job = started_job(&workspace, &stand_in);
    let held = stand_in.join("gh-held");
    until("the private issue's filing", || {
        std::fs::read_to_string(&held).is_ok_and(|process| process.ends_with('\n'))
    });
    let process = std::fs::read_to_string(job_lock(&workspace).join("pid")).unwrap();

    let sent = Command::new("kill")
        .args(["-TERM", process.trim()])
        .status()
        .unwrap();
    std::fs::remove_file(stand_in.join("gh-hold")).unwrap();
    let code = job.wait().code();

    assert!(sent.success());
    assert_eq!(code, Some(1));
    let night = night_ended(&workspace, &stand_in, code);
    assert_eq!(
        night.calls_of("gh issue create ").len(),
        2,
        "{:?}",
        night.calls
    );
    assert!(
        night.results.contains(
            " fuzz=crash (two: https://github.com/example/issues/1, https://github.com/example/issues/2) "
        ),
        "{}",
        night.results
    );
    assert!(!job_lock(&workspace).exists());
}

/// Without a clone of the private repository, a crash's shrunk input stays on
/// the host, named by path in the main tracker's ticket, and no private issue
/// is filed.
#[test]
fn without_a_clone_a_crash_stays_on_the_host_and_the_ticket_says_where() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    std::fs::write(stand_in.join("crashing"), "three\n").unwrap();

    let night = night(&workspace, &stand_in);

    assert_eq!(night.code, Some(1), "{}", night.log);
    let created = night.calls_of("gh issue create ");
    assert_eq!(created.len(), 1, "{:?}", night.calls);
    let ticket = std::fs::read_to_string(stand_in.join("body-1")).unwrap();
    assert!(ticket.contains("`three`"), "{ticket}");
    assert!(ticket.contains("on the gate host"), "{ticket}");
    assert!(!ticket.contains(SHRUNK), "{ticket}");
    let kept = workspace.path().join("logs/crashes/b/three");
    let inputs: Vec<_> = std::fs::read_dir(&kept).unwrap().collect();
    assert_eq!(inputs.len(), 1);
    assert!(
        night
            .results
            .ends_with(" corpora=local (no clone of the fuzzing repository)\n"),
        "{}",
        night.results
    );
}

/// `#4215` / `#4228`: dry-run inside `T3` discovers all 37 repository fuzz
/// targets across 11 crates, retires `nice 19` (`priority=normal`), and
/// enforces credential isolation (`goodfetch-fuzz` cannot read `.env` or `gh`
/// `hosts.yml`).
#[test]
fn dry_run_discovers_all_32_fuzz_targets_and_enforces_credential_isolation() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let script = repo_root.join("ci/fuzz-nightly.sh");
    let dir = tempfile::tempdir().unwrap();
    let gh_config = dir.path().join("gh");
    std::fs::create_dir_all(&gh_config).unwrap();
    let hosts_yml = gh_config.join("hosts.yml");
    std::fs::write(&hosts_yml, "github.com:\n  oauth_token: test-fixture\n").unwrap();

    // Stand-in `sudo` that enforces isolation: `goodfetch-fuzz` succeeds on
    // `true` and refuses reading `hosts.yml`, `.git-credentials`, or `.env`.
    let isolated_bin = dir.path().join("isolated-bin");
    std::fs::create_dir_all(&isolated_bin).unwrap();
    write_isolated_sudo(&isolated_bin);

    let mut ok_cmd = Command::new(&script);
    clear_ambient_fuzz_env(&mut ok_cmd)
        .arg("--dry-run")
        .current_dir(repo_root)
        .env("PATH", format!("{}:/usr/bin:/bin", isolated_bin.display()))
        .env("GOODFETCH_FUZZ_IN_T3", "1")
        .env("GOODFETCH_FUZZ_USER", "goodfetch-fuzz")
        .env("GH_CONFIG_DIR", &gh_config);
    let ok_out = ok_cmd.output().unwrap();
    let ok_stdout = String::from_utf8_lossy(&ok_out.stdout);
    let ok_stderr = String::from_utf8_lossy(&ok_out.stderr);
    assert!(
        ok_out.status.success(),
        "isolated dry-run failed:\nstdout:\n{ok_stdout}\nstderr:\n{ok_stderr}"
    );
    assert!(ok_stdout.contains("fuzz_dry_run=pass\n"), "{ok_stdout}");
    assert!(
        ok_stdout.contains("fuzz_user=goodfetch-fuzz\n"),
        "{ok_stdout}"
    );
    assert!(ok_stdout.contains("priority=normal\n"), "{ok_stdout}");
    assert!(ok_stdout.contains("crates=11\n"), "{ok_stdout}");
    assert!(ok_stdout.contains("targets=37\n"), "{ok_stdout}");
    let target_lines = ok_stdout
        .lines()
        .filter(|line| line.starts_with("target="))
        .count();
    assert_eq!(target_lines, 37, "{ok_stdout}");

    // Stand-in `sudo` where `goodfetch-fuzz` CAN read `hosts.yml` -> must fail closed.
    let leaky_bin = dir.path().join("leaky-bin");
    std::fs::create_dir_all(&leaky_bin).unwrap();
    write_executable(&leaky_bin.join("sudo"), "#!/bin/sh\nexit 0\n");

    let mut fail_cmd = Command::new(&script);
    clear_ambient_fuzz_env(&mut fail_cmd)
        .arg("--dry-run")
        .current_dir(repo_root)
        .env("PATH", format!("{}:/usr/bin:/bin", leaky_bin.display()))
        .env("GOODFETCH_FUZZ_IN_T3", "1")
        .env("GOODFETCH_FUZZ_USER", "goodfetch-fuzz")
        .env("GH_CONFIG_DIR", &gh_config);
    let fail_out = fail_cmd.output().unwrap();
    let fail_stderr = String::from_utf8_lossy(&fail_out.stderr);
    assert!(
        !fail_out.status.success(),
        "leaky dry-run unexpectedly passed:\n{}",
        String::from_utf8_lossy(&fail_out.stdout)
    );
    assert!(
        fail_stderr.contains("hosts.yml") && fail_stderr.contains("can read"),
        "{fail_stderr}"
    );
}

fn assert_setfacl_acl_boundaries(setfacl_calls: &[&str], logs_prefix: &str, home_str: &str) {
    let x_call = setfacl_calls
        .iter()
        .find(|call| call.contains("u:goodfetch-fuzz:x"))
        .unwrap_or_else(|| panic!("expected :x setfacl call, got: {setfacl_calls:?}"));
    let x_targets: Vec<&str> = x_call.split_whitespace().skip(3).collect();
    assert!(
        x_targets.iter().any(|p| p.ends_with("/target/fuzz")),
        "expected target/fuzz in :x setfacl targets: {x_targets:?}"
    );
    assert!(
        x_targets.iter().any(|p| p.ends_with("/target/fuzz/shared")),
        "expected target/fuzz/shared in :x setfacl targets: {x_targets:?}"
    );

    let k_call = setfacl_calls
        .iter()
        .find(|call| call.starts_with("setfacl -k "))
        .unwrap_or_else(|| panic!("expected setfacl -k call, got: {setfacl_calls:?}"));
    let k_targets: Vec<&str> = k_call.split_whitespace().skip(2).collect();
    assert!(
        k_targets.iter().any(|p| p.ends_with("/target/fuzz"))
            && k_targets.iter().any(|p| p.ends_with("/target/fuzz/shared")),
        "expected setfacl -k on target/fuzz and target/fuzz/shared: {k_targets:?}"
    );
    assert!(
        setfacl_calls
            .iter()
            .any(|c| c.starts_with("setfacl -b ") && c.contains("/target/fuzz/state")),
        "expected setfacl -b on target/fuzz/state: {setfacl_calls:?}"
    );
    assert!(
        setfacl_calls
            .iter()
            .any(|c| c.starts_with("setfacl -b ") && c.contains("/.cmin-done-")),
        "expected setfacl -b on $logs/.cmin-done-<day>: {setfacl_calls:?}"
    );

    let rwx_call = setfacl_calls
        .iter()
        .find(|call| call.contains("u:goodfetch-fuzz:rwx,d:u:goodfetch-fuzz:rwx"))
        .unwrap_or_else(|| panic!("expected rwx setfacl call, got: {setfacl_calls:?}"));
    let rwx_targets: Vec<&str> = rwx_call.split_whitespace().skip(3).collect();
    assert!(
        rwx_targets
            .iter()
            .any(|p| p.starts_with(logs_prefix) && p.ends_with("/home")),
        "expected $night/home in setfacl rwx targets: {rwx_targets:?}"
    );
    assert!(
        rwx_targets
            .iter()
            .any(|p| p.starts_with(logs_prefix) && p.ends_with("/tmp")),
        "expected $night/tmp in setfacl rwx targets: {rwx_targets:?}"
    );
    assert!(
        rwx_targets
            .iter()
            .any(|p| p.contains("/target/fuzz/shared/")),
        "expected keyed $shared_target_dir in setfacl rwx targets: {rwx_targets:?}"
    );
    for forbidden in ["/target/fuzz", "/target/fuzz/shared", "crates/c/fuzz"] {
        assert!(
            !rwx_targets.iter().any(|p| p.ends_with(forbidden)),
            "forbidden path {forbidden} must not be in setfacl rwx targets: {rwx_targets:?}"
        );
    }
    assert!(
        !rwx_targets.contains(&"fuzz"),
        "virtual workspace fuzz/ must not be in setfacl rwx targets: {rwx_targets:?}"
    );

    for call in setfacl_calls {
        for arg in call.split_whitespace().skip(2) {
            assert!(
                arg != home_str && !arg.starts_with(&format!("{home_str}/")),
                "setfacl must never be invoked on $HOME: {call}"
            );
            assert!(
                !arg.contains("hosts.yml") && !arg.contains(".env"),
                "setfacl must never be invoked on credential files: {call}"
            );
        }
    }
}

#[test]
fn fuzz_nightly_grants_acl_on_night_home_and_tmp() {
    use std::os::unix::fs::PermissionsExt as _;

    let workspace = fuzz_repository();
    workspace.git(&["switch", "--quiet", "main"]);
    workspace.write(
        "fuzz/Cargo.toml",
        b"[workspace]\nresolver = \"3\"\nmembers = [\"../crates/a/fuzz\"]\n",
    );
    workspace.git(&["add", "fuzz/Cargo.toml"]);
    workspace.git(&[
        "commit",
        "--quiet",
        "--message",
        "Add virtual fuzz workspace",
    ]);
    workspace.git(&["switch", "--quiet", "change"]);
    let stand_in = stand_ins(&workspace);

    let home = workspace.path().join("home");
    let gh_config = home.join(".config/gh");
    std::fs::create_dir_all(&gh_config).unwrap();
    std::fs::write(
        gh_config.join("hosts.yml"),
        "github.com:\n  oauth_token: test-fixture\n",
    )
    .unwrap();
    std::fs::write(workspace.path().join(".env"), "SECRET=1\n").unwrap();

    let setfacl = format!(
        "#!/bin/sh\necho \"setfacl $*\" >>\"{calls}\"\nexit 0\n",
        calls = stand_in.join("calls").display(),
    );
    write_executable(&stand_in.join("setfacl"), &setfacl);
    write_isolated_sudo(&stand_in);

    let output = job(
        &workspace,
        &stand_in,
        &[("GOODFETCH_FUZZ_USER", "goodfetch-fuzz")],
    )
    .output()
    .unwrap();
    let night = night_ended(&workspace, &stand_in, output.status.code());
    assert_eq!(night.code, Some(0), "{}", night.log);

    let setfacl_calls = night.calls_of("setfacl ");
    assert!(
        !setfacl_calls.is_empty(),
        "expected setfacl invocations under GOODFETCH_FUZZ_USER=goodfetch-fuzz; calls: {:?}",
        night.calls
    );
    let logs_dir = workspace.path().join("logs");
    let logs_prefix = format!("{}/", logs_dir.display());
    assert_setfacl_acl_boundaries(&setfacl_calls, &logs_prefix, &home.display().to_string());

    let state_dir = workspace
        .path()
        .join(".claude/worktrees/fuzz-nightly/target/fuzz/state");
    let mode = std::fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode,
        0o700,
        "expected 0700 on {}, got {mode:o}",
        state_dir.display()
    );
    let lingering_cmin_done = std::fs::read_dir(&logs_dir)
        .unwrap()
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().starts_with(".cmin-done-"));
    assert!(
        !lingering_cmin_done,
        "expected .cmin-done-<day> to be cleaned on EXIT"
    );
}

/// `#2564`: a symlink planted at `target/fuzz/shared` or `target/fuzz/state`
/// must fail closed before `find`, `mkdir`, `setfacl`, or `cargo` runs.
#[rstest::rstest]
#[case::shared("target/fuzz/shared")]
#[case::state("target/fuzz/state")]
fn symlink_at_fuzz_work_paths_fails_closed_before_setfacl(#[case] rel_symlink: &str) {
    use std::os::unix::fs::symlink;

    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    let setfacl = format!(
        "#!/bin/sh\necho \"setfacl $*\" >>\"{calls}\"\nexit 0\n",
        calls = stand_in.join("calls").display(),
    );
    write_executable(&stand_in.join("setfacl"), &setfacl);
    write_isolated_sudo(&stand_in);

    // Prime the worktree once, then replace `rel_symlink` with a symlink to a victim dir.
    let prime = job(&workspace, &stand_in, &[("GOODFETCH_FUZZ_STAGE", "build")])
        .output()
        .unwrap();
    assert_eq!(prime.status.code(), Some(0));
    let _ = std::fs::remove_file(stand_in.join("calls"));

    let victim = workspace.path().join("victim");
    std::fs::create_dir_all(&victim).unwrap();
    let target_path = workspace
        .path()
        .join(".claude/worktrees/fuzz-nightly")
        .join(rel_symlink);
    std::fs::remove_dir_all(&target_path).unwrap();
    symlink(&victim, &target_path).unwrap();

    let out = job(
        &workspace,
        &stand_in,
        &[("GOODFETCH_FUZZ_USER", "goodfetch-fuzz")],
    )
    .output()
    .unwrap();
    let night = night_ended(&workspace, &stand_in, out.status.code());
    assert_eq!(
        night.code,
        Some(1),
        "expected symlink rejection for {rel_symlink}:\n{}",
        night.log
    );
    assert!(
        night.results.contains("fail (symlink at "),
        "expected symlink failure in results.txt for {rel_symlink}:\n{}",
        night.results
    );
    assert!(
        night.calls_of("setfacl ").is_empty(),
        "setfacl must never run when {rel_symlink} is a symlink: {:?}",
        night.calls
    );
    assert!(
        night.calls_of("cargo ").is_empty(),
        "cargo must never run when {rel_symlink} is a symlink: {:?}",
        night.calls
    );
}

/// Fixture repository with one fuzz crate holding `targets`.
fn fuzz_repository_with_targets(targets: &[&str]) -> Workspace {
    let files = [(
        "crates/pool/fuzz/Cargo.toml",
        manifest("pool-fuzz", true, targets).into_bytes(),
    )];
    fuzz_repository_with_files(&files, "Add pool fuzz targets")
}

/// H1 scheduling math: with 37 tracked targets, 32 cores stays at 2 rounds
/// (`oversub_slack = 4`, `37 > 36`) while 33 cores oversubscribes into 1 round
/// (`37 <= 33 + 4`, `lanes=37, rounds=1, share=1800`) instead of a 30-minute
/// straggler round; `GOODFETCH_FUZZ_TARGET_SECONDS` overrides `share` directly;
/// and 37 targets on 4 cores stays at `lanes=4, rounds=10, share=360`.
#[test]
fn schedule_oversubscribes_33_targets_on_32_cores_into_one_round_and_honors_target_seconds_override()
 {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let script = repo_root.join("ci/fuzz-nightly.sh");
    let dir = tempfile::tempdir().unwrap();
    let isolated_bin = dir.path().join("isolated-bin");
    std::fs::create_dir_all(&isolated_bin).unwrap();
    write_isolated_sudo(&isolated_bin);

    let run_dry = |envs: &[(&str, &str)]| -> String {
        let mut cmd = Command::new(&script);
        clear_ambient_fuzz_env(&mut cmd)
            .arg("--dry-run")
            .current_dir(repo_root)
            .env("PATH", format!("{}:/usr/bin:/bin", isolated_bin.display()))
            .env("GOODFETCH_FUZZ_USER", "goodfetch-fuzz")
            .env("GOODFETCH_FUZZ_IN_T3", "1")
            .envs(envs.iter().copied());
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            out.status.success(),
            "dry-run failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        stdout
    };

    // 32 cores without opt-in stays conservative at 2 rounds (`oversub_slack = 4`,
    // `37 > 32 + 4`).
    let thirty_two_default = run_dry(&[
        ("GOODFETCH_FUZZ_CORES", "32"),
        ("GOODFETCH_FUZZ_SECONDS", "3600"),
    ]);
    assert!(
        thirty_two_default.contains("targets=37\n"),
        "{thirty_two_default}"
    );
    assert!(
        thirty_two_default.contains("cores=32\n"),
        "{thirty_two_default}"
    );
    assert!(
        thirty_two_default.contains("lanes=32\n"),
        "{thirty_two_default}"
    );
    assert!(
        thirty_two_default.contains("rounds=2\n"),
        "{thirty_two_default}"
    );
    assert!(
        thirty_two_default.contains("share=1800\n"),
        "{thirty_two_default}"
    );

    // 33 cores triggers mild default oversubscription (`oversub_slack = 4`,
    // `37 <= 33 + 4`) into 1 round while keeping the 2-round share (`1800s`).
    let oversub = run_dry(&[
        ("GOODFETCH_FUZZ_CORES", "33"),
        ("GOODFETCH_FUZZ_SECONDS", "3600"),
    ]);
    assert!(oversub.contains("targets=37\n"), "{oversub}");
    assert!(oversub.contains("cores=33\n"), "{oversub}");
    assert!(oversub.contains("lanes=37\n"), "{oversub}");
    assert!(oversub.contains("rounds=1\n"), "{oversub}");
    assert!(oversub.contains("share=1800\n"), "{oversub}");

    let override_out = run_dry(&[
        ("GOODFETCH_FUZZ_CORES", "33"),
        ("GOODFETCH_FUZZ_SECONDS", "3600"),
        ("GOODFETCH_FUZZ_TARGET_SECONDS", "3600"),
    ]);
    assert!(override_out.contains("lanes=37\n"), "{override_out}");
    assert!(override_out.contains("rounds=1\n"), "{override_out}");
    assert!(override_out.contains("share=3600\n"), "{override_out}");

    let four_cores = run_dry(&[
        ("GOODFETCH_FUZZ_CORES", "4"),
        ("GOODFETCH_FUZZ_SECONDS", "3600"),
    ]);
    assert!(four_cores.contains("lanes=4\n"), "{four_cores}");
    assert!(four_cores.contains("rounds=10\n"), "{four_cores}");
    assert!(four_cores.contains("share=360\n"), "{four_cores}");

    // 25 cores without `GOODFETCH_FUZZ_ALLOW_SINGLE_ROUND=1` stays conservative
    // at 2 rounds (`oversub_slack = 3`, `37 > 28`), while opting into
    // single-round oversubscription (`<= 1.5x`, `37 * 2 <= 25 * 3`) runs all
    // 37 targets in 1 round with the caller's scaled `2400s` share.
    let twenty_five_default = run_dry(&[
        ("GOODFETCH_FUZZ_CORES", "25"),
        ("GOODFETCH_FUZZ_SECONDS", "3600"),
    ]);
    assert!(
        twenty_five_default.contains("lanes=25\n"),
        "{twenty_five_default}"
    );
    assert!(
        twenty_five_default.contains("rounds=2\n"),
        "{twenty_five_default}"
    );
    assert!(
        twenty_five_default.contains("share=1800\n"),
        "{twenty_five_default}"
    );

    let twenty_five_single = run_dry(&[
        ("GOODFETCH_FUZZ_CORES", "25"),
        ("GOODFETCH_FUZZ_SECONDS", "3600"),
        ("GOODFETCH_FUZZ_ALLOW_SINGLE_ROUND", "1"),
        ("GOODFETCH_FUZZ_TARGET_SECONDS", "2400"),
    ]);
    assert!(
        twenty_five_single.contains("lanes=37\n"),
        "{twenty_five_single}"
    );
    assert!(
        twenty_five_single.contains("rounds=1\n"),
        "{twenty_five_single}"
    );
    assert!(
        twenty_five_single.contains("share=2400\n"),
        "{twenty_five_single}"
    );

    // Even with `GOODFETCH_FUZZ_ALLOW_SINGLE_ROUND=1`, never exceed 1.5x
    // oversubscription (`24 * 3 = 72 < 74 = 37 * 2` and `16 * 3 = 48 < 74` ->
    // both stay multi-round).
    let twenty_four_capped = run_dry(&[
        ("GOODFETCH_FUZZ_CORES", "24"),
        ("GOODFETCH_FUZZ_SECONDS", "3600"),
        ("GOODFETCH_FUZZ_ALLOW_SINGLE_ROUND", "1"),
    ]);
    assert!(
        twenty_four_capped.contains("lanes=24\n"),
        "{twenty_four_capped}"
    );
    assert!(
        twenty_four_capped.contains("rounds=2\n"),
        "{twenty_four_capped}"
    );
    assert!(
        twenty_four_capped.contains("share=1800\n"),
        "{twenty_four_capped}"
    );

    let sixteen_capped = run_dry(&[
        ("GOODFETCH_FUZZ_CORES", "16"),
        ("GOODFETCH_FUZZ_SECONDS", "3600"),
        ("GOODFETCH_FUZZ_ALLOW_SINGLE_ROUND", "1"),
    ]);
    assert!(sixteen_capped.contains("lanes=16\n"), "{sixteen_capped}");
    assert!(sixteen_capped.contains("rounds=3\n"), "{sixteen_capped}");

    // Invalid `GOODFETCH_FUZZ_TARGET_SECONDS` values and sub-1s computed shares
    // must fail closed rather than passing `-max_total_time=0` to libFuzzer.
    for bad in ["0", "-5", "abc"] {
        let mut bad_cmd = Command::new(&script);
        clear_ambient_fuzz_env(&mut bad_cmd)
            .arg("--dry-run")
            .current_dir(repo_root)
            .env("PATH", format!("{}:/usr/bin:/bin", isolated_bin.display()))
            .env("GOODFETCH_FUZZ_USER", "goodfetch-fuzz")
            .env("GOODFETCH_FUZZ_IN_T3", "1")
            .env("GOODFETCH_FUZZ_TARGET_SECONDS", bad);
        let out = bad_cmd.output().unwrap();
        assert!(
            !out.status.success(),
            "expected dry-run to fail closed for GOODFETCH_FUZZ_TARGET_SECONDS={bad}, stdout:\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("GOODFETCH_FUZZ_TARGET_SECONDS"),
            "expected diagnostic naming GOODFETCH_FUZZ_TARGET_SECONDS for {bad}, got:\n{stderr}"
        );
    }

    let mut zero_cmd = Command::new(&script);
    clear_ambient_fuzz_env(&mut zero_cmd)
        .arg("--dry-run")
        .current_dir(repo_root)
        .env("PATH", format!("{}:/usr/bin:/bin", isolated_bin.display()))
        .env("GOODFETCH_FUZZ_USER", "goodfetch-fuzz")
        .env("GOODFETCH_FUZZ_IN_T3", "1")
        .env("GOODFETCH_FUZZ_CORES", "4")
        .env("GOODFETCH_FUZZ_SECONDS", "1");
    let zero_share = zero_cmd.output().unwrap();
    assert!(
        !zero_share.status.success(),
        "expected dry-run to fail closed when computed share < 1, stdout:\n{}",
        String::from_utf8_lossy(&zero_share.stdout)
    );
    let zero_stderr = String::from_utf8_lossy(&zero_share.stderr);
    assert!(
        zero_stderr.contains("at least 1 second"),
        "expected diagnostic for share < 1, got:\n{zero_stderr}"
    );
}

/// H1/H2 live fixture run: `GOODFETCH_FUZZ_TARGET_SECONDS` overrides
/// `-max_total_time` and `results.txt`, and `build`/`run`/`cmin` share
/// `target/fuzz/shared`.
#[test]
fn target_seconds_override_and_shared_target_dir_apply_to_live_run() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    let output = job(
        &workspace,
        &stand_in,
        &[("GOODFETCH_FUZZ_TARGET_SECONDS", "42")],
    )
    .output()
    .unwrap();
    let night = night_ended(&workspace, &stand_in, output.status.code());
    assert_eq!(night.code, Some(0), "{}", night.log);
    let toolchain = pinned_toolchain();
    let runs = night.calls_of(&format!("cargo +{toolchain} fuzz run "));
    assert_eq!(runs.len(), 3, "{:?}", night.calls);
    for call in &runs {
        assert_eq!(target_and_limit(call).1, "42", "{call}");
        assert!(
            call.contains("--target-dir ") && call.contains("/target/fuzz/shared/"),
            "expected keyed shared target-dir in {call}"
        );
    }
    for prefix in [
        format!("cargo +{toolchain} fuzz build "),
        format!("cargo +{toolchain} fuzz cmin "),
    ] {
        let calls = night.calls_of(&prefix);
        assert!(!calls.is_empty(), "expected calls for {prefix}");
        for call in calls {
            assert!(
                call.contains("/target/fuzz/shared"),
                "expected shared target-dir in {call}"
            );
        }
    }
    assert!(
        night.results.contains(" targets=3 seconds=42 "),
        "{}",
        night.results
    );
}

/// H1 dynamic `wait -n` work-stealing pool: when an early target crashes in
/// slot 2 while slot 1 is held, queued targets (`t3`, `t4`, `t5`) dispatch
/// immediately without waiting for slot 1 to finish.
#[test]
fn work_stealing_pool_dispatches_next_target_immediately_when_early_target_crashes() {
    let workspace = fuzz_repository_with_targets(&["t1", "t2", "t3", "t4", "t5"]);
    let stand_in = stand_ins(&workspace);
    std::fs::write(stand_in.join("hold"), "").unwrap();
    std::fs::write(stand_in.join("holding"), "t1\n").unwrap();
    std::fs::write(stand_in.join("crashing"), "t2\n").unwrap();

    // 5 targets on 2 cores (`5 > 2 + 2`) => `lanes=2`, 3 queued targets behind initial 2.
    let mut running = Started::spawn(
        job(&workspace, &stand_in, &[("GOODFETCH_FUZZ_CORES", "2")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    );

    let calls_path = stand_in.join("calls");
    until("t3, t4, and t5 dispatched while t1 is still held", || {
        let calls = std::fs::read_to_string(&calls_path).unwrap_or_default();
        [" t3 ", " t4 ", " t5 "].iter().all(|needle| {
            calls
                .lines()
                .any(|line| line.contains(" fuzz run ") && line.contains(needle))
        })
    });

    // Release `t1` and confirm the night completes cleanly (exit 1 due to `t2` crash).
    std::fs::remove_file(stand_in.join("hold")).unwrap();
    let code = running.wait().code();
    let night = night_ended(&workspace, &stand_in, code);
    assert_eq!(night.code, Some(1), "{}", night.log);
    let toolchain = pinned_toolchain();
    let mut ran: Vec<String> = night
        .calls_of(&format!("cargo +{toolchain} fuzz run "))
        .iter()
        .map(|call| target_and_limit(call).0)
        .collect();
    ran.sort();
    assert_eq!(ran, ["t1", "t2", "t3", "t4", "t5"]);
}

/// H1 PGID tracking: `SIGTERM` stops every in-flight pool worker process group
/// cleanly before releasing the job lock and never dispatches remaining queued
/// targets.
#[test]
fn sigterm_stops_all_in_flight_pool_pgids_cleanly() {
    let workspace = fuzz_repository_with_targets(&["t1", "t2", "t3", "t4", "t5"]);
    let stand_in = stand_ins(&workspace);
    std::fs::write(stand_in.join("hold"), "").unwrap();
    std::fs::write(stand_in.join("holding"), "t1\nt2\n").unwrap();

    let mut running = Started::spawn(
        job(&workspace, &stand_in, &[("GOODFETCH_FUZZ_CORES", "2")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    );

    let held_t1 = stand_in.join("held-t1");
    let held_t2 = stand_in.join("held-t2");
    until("both pool workers in flight", || {
        std::fs::read_to_string(&held_t1).is_ok_and(|p| p.ends_with('\n'))
            && std::fs::read_to_string(&held_t2).is_ok_and(|p| p.ends_with('\n'))
    });
    let pid_t1 = std::fs::read_to_string(&held_t1).unwrap().trim().to_owned();
    let pid_t2 = std::fs::read_to_string(&held_t2).unwrap().trim().to_owned();
    let job_pid = std::fs::read_to_string(job_lock(&workspace).join("pid")).unwrap();

    let sent = Command::new("kill")
        .args(["-TERM", job_pid.trim()])
        .status()
        .unwrap();
    let code = running.wait().code();
    std::fs::remove_file(stand_in.join("hold")).unwrap();

    assert!(sent.success());
    assert_eq!(code, Some(143));
    assert_eq!(
        std::fs::read_to_string(stand_in.join("stopped-t1")).ok(),
        Some("locked\n".to_owned())
    );
    assert_eq!(
        std::fs::read_to_string(stand_in.join("stopped-t2")).ok(),
        Some("locked\n".to_owned())
    );
    assert!(!runs(&pid_t1));
    assert!(!runs(&pid_t2));
    assert!(!job_lock(&workspace).exists());
    let night = night_ended(&workspace, &stand_in, code);
    assert!(
        night.results.ends_with(" fuzz=stopped\n"),
        "{}",
        night.results
    );
    let toolchain = pinned_toolchain();
    let ran: Vec<String> = night
        .calls_of(&format!("cargo +{toolchain} fuzz run "))
        .iter()
        .map(|call| target_and_limit(call).0)
        .collect();
    assert!(
        !ran.iter().any(|t| matches!(t.as_str(), "t3" | "t4" | "t5")),
        "queued targets should not have dispatched after SIGTERM: {ran:?}"
    );
}

/// H2 fail-closed guard: every `[[bin]]` name across all tracked
/// `cargo-fuzz = true` manifests must be globally unique so all fuzz crates can
/// share `target/fuzz/shared` without binary output collisions.
#[test]
fn all_tracked_fuzz_manifest_bin_names_are_globally_unique() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let listed = Command::new("git")
        .args(["ls-files", "--", "fuzz/Cargo.toml", "*/fuzz/Cargo.toml"])
        .current_dir(repo_root)
        .output()
        .unwrap();
    assert!(
        listed.status.success(),
        "git ls-files failed: {}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let manifests = String::from_utf8(listed.stdout).unwrap();
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    let mut duplicates: Vec<String> = Vec::new();
    for rel in manifests.lines().filter(|l| !l.is_empty()) {
        let content = std::fs::read_to_string(repo_root.join(rel)).unwrap();
        if !content
            .lines()
            .any(|line| line.trim() == "cargo-fuzz = true")
        {
            continue;
        }
        let mut in_bin = false;
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed == "[[bin]]" {
                in_bin = true;
                continue;
            }
            if trimmed.starts_with('[') {
                in_bin = false;
                continue;
            }
            if in_bin
                && let Some(rest) = trimmed.strip_prefix("name")
                && let Some(rest) = rest.trim_start().strip_prefix('=')
                && let Some(rest) = rest.trim_start().strip_prefix('"')
                && let Some(name) = rest.split('"').next()
                && let Some(prev) = seen.insert(name.to_owned(), rel.to_owned())
            {
                duplicates.push(format!("{name}: {prev} and {rel}"));
            }
        }
    }
    assert!(
        duplicates.is_empty(),
        "duplicate [[bin]] names across fuzz manifests would collide in target/fuzz/shared:\n{}",
        duplicates.join("\n")
    );
    assert!(
        seen.len() >= 37,
        "expected at least 37 tracked fuzz targets, found {}",
        seen.len()
    );
}

/// H2 `mold` linker inside `untrusted()`: on Linux `x86_64` when `mold` is on
/// `PATH`, `untrusted()` passes `RUSTFLAGS=-C link-arg=-fuse-ld=mold` to every
/// cargo fuzz step while still enforcing `#2564` credential isolation.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn untrusted_passes_mold_linker_flags_on_linux_x86_64_while_preserving_credential_isolation() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);

    let home = workspace.path().join("home");
    let gh_config = home.join(".config/gh");
    std::fs::create_dir_all(&gh_config).unwrap();
    std::fs::write(
        gh_config.join("hosts.yml"),
        "github.com:\n  oauth_token: test-fixture\n",
    )
    .unwrap();
    std::fs::write(workspace.path().join(".env"), "SECRET=1\n").unwrap();

    write_executable(&stand_in.join("mold"), "#!/bin/sh\necho 'mold 2.42.1'\n");
    write_executable(&stand_in.join("setfacl"), "#!/bin/sh\nexit 0\n");
    write_isolated_sudo(&stand_in);

    let output = job(
        &workspace,
        &stand_in,
        &[("GOODFETCH_FUZZ_USER", "goodfetch-fuzz")],
    )
    .output()
    .unwrap();
    let night = night_ended(&workspace, &stand_in, output.status.code());

    assert_eq!(night.code, Some(0), "{}", night.log);
    let logs = workspace.path().join("logs").display().to_string();
    let cargo_calls = night.calls_of("cargo ");
    assert!(!cargo_calls.is_empty(), "{}", night.log);
    for call in &cargo_calls {
        let fields: Vec<&str> = call.split('|').collect();
        assert_eq!(fields[1], "none", "a token reached {call}");
        assert!(
            fields[2].starts_with(&logs) && fields[2].ends_with("/home"),
            "the user's home reached {call}"
        );
        assert_eq!(
            fields.get(4).copied(),
            Some("-C link-arg=-fuse-ld=mold"),
            "expected mold RUSTFLAGS in {call}"
        );
        assert!(
            fields[0].contains("/target/fuzz/shared"),
            "expected shared target-dir in {call}"
        );
    }

    // Without `mold` on `PATH`, `RUSTFLAGS` must not force `-fuse-ld=mold`.
    // Build a host-isolated bin dir excluding `mold` so hosts with
    // `/usr/bin/mold` (or usrmerge `/bin/mold`) cannot mask this check.
    std::fs::remove_file(stand_in.join("mold")).unwrap();
    std::fs::remove_file(stand_in.join("calls")).unwrap();
    let no_mold_bin = workspace.path().join("no-mold-bin");
    std::fs::create_dir_all(&no_mold_bin).unwrap();
    for sys_dir in ["/usr/bin", "/bin"] {
        let Ok(entries) = std::fs::read_dir(sys_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name == "mold" {
                continue;
            }
            let target = no_mold_bin.join(&name);
            if target.symlink_metadata().is_err() {
                let _ = std::os::unix::fs::symlink(entry.path(), target);
            }
        }
    }
    let no_mold_path = format!("{}:{}", stand_in.display(), no_mold_bin.display());
    let no_mold_out = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_USER", "goodfetch-fuzz"),
            ("PATH", &no_mold_path),
        ],
    )
    .output()
    .unwrap();
    let no_mold_night = night_ended(&workspace, &stand_in, no_mold_out.status.code());
    assert_eq!(no_mold_night.code, Some(0), "{}", no_mold_night.log);
    let no_mold_cargo_calls = no_mold_night.calls_of("cargo ");
    assert!(
        !no_mold_cargo_calls.is_empty(),
        "expected cargo calls without mold on PATH: {}",
        no_mold_night.log
    );
    for call in no_mold_cargo_calls {
        let fields: Vec<&str> = call.split('|').collect();
        assert_eq!(
            fields.get(4).copied().unwrap_or(""),
            "",
            "did not expect mold RUSTFLAGS without mold on PATH: {call}"
        );
    }
}

/// Invalid `GOODFETCH_FUZZ_MODE` fails closed with exit code `2` and an
/// actionable diagnostic on both `--dry-run` and live invocations.
#[test]
fn invalid_fuzz_mode_exits_with_code_2() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let script = repo_root.join("ci/fuzz-nightly.sh");

    for args in [&["--dry-run"][..], &["origin/main"][..]] {
        let out = Command::new(&script)
            .args(args)
            .current_dir(repo_root)
            .env("GOODFETCH_FUZZ_MODE", "bogus")
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for args={args:?}, stdout={}, stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("GOODFETCH_FUZZ_MODE") && stderr.contains("bogus"),
            "expected diagnostic naming GOODFETCH_FUZZ_MODE, got:\n{stderr}"
        );
    }
}

/// `GOODFETCH_FUZZ_MODE=replay` runs each target deterministically with
/// `-runs=0` (no `-max_total_time`), skips `cmin`, never pushes corpora even
/// with a private clone, and still fails closed on crashes.
#[test]
fn replay_mode_runs_with_runs_zero_skips_cmin_and_push_and_fails_on_crash() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    let (bare, _clone) = fuzzing_clone(&workspace);
    let toolchain = pinned_toolchain();

    // Passing replay run.
    let output = job(&workspace, &stand_in, &[("GOODFETCH_FUZZ_MODE", "replay")])
        .output()
        .unwrap();
    let night = night_ended(&workspace, &stand_in, output.status.code());
    assert_eq!(night.code, Some(0), "{}", night.log);

    let runs = night.calls_of(&format!("cargo +{toolchain} fuzz run "));
    assert_eq!(runs.len(), 3, "{:?}", night.calls);
    for call in &runs {
        assert!(call.contains(" -runs=0 "), "expected -runs=0 in {call}");
        assert!(
            !call.contains("-max_total_time="),
            "did not expect -max_total_time in replay call: {call}"
        );
    }
    assert!(
        night
            .calls_of(&format!("cargo +{toolchain} fuzz cmin "))
            .is_empty(),
        "replay mode must skip cmin: {:?}",
        night.calls
    );
    assert!(
        night
            .results
            .contains(" fuzz=pass targets=3 seconds=0 grew=0/3 corpora=local (replay mode)\n"),
        "{}",
        night.results
    );
    let pushed_corpus = Command::new("git")
        .args([
            "--git-dir",
            bare.to_str().unwrap(),
            "cat-file",
            "-e",
            "main:corpus",
        ])
        .status()
        .unwrap()
        .success();
    assert!(!pushed_corpus, "replay mode must not push corpora");

    // Crashing replay run fails closed.
    std::fs::remove_file(stand_in.join("calls")).unwrap();
    std::fs::write(stand_in.join("crashing"), "two\n").unwrap();
    let crash_out = job(&workspace, &stand_in, &[("GOODFETCH_FUZZ_MODE", "replay")])
        .output()
        .unwrap();
    let crash_night = night_ended(&workspace, &stand_in, crash_out.status.code());
    assert_eq!(crash_night.code, Some(1), "{}", crash_night.log);
    assert!(
        crash_night.results.contains(" fuzz=crash (two: "),
        "{}",
        crash_night.results
    );
    let private_body = std::fs::read_to_string(stand_in.join("body-1")).unwrap();
    assert!(
        !private_body.contains("in this repository at `crashes/a/two/"),
        "replay mode must not claim the input is in this repository at crashes/a/two/:\n{private_body}"
    );
    assert!(
        private_body.contains("The input is kept on the gate host at `")
            && private_body.contains("(not pushed: local (replay mode))"),
        "replay mode private issue should explain the input was not pushed:\n{private_body}"
    );
}

/// `GOODFETCH_FUZZ_MODE=quick` defaults to 600s per target when
/// `GOODFETCH_FUZZ_TARGET_SECONDS` is unset, skips `cmin`, and still checks
/// crashes and pushes grown corpora.
#[test]
fn quick_mode_defaults_to_600s_skips_cmin_and_pushes_corpora() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    let (bare, _clone) = fuzzing_clone(&workspace);
    let toolchain = pinned_toolchain();

    let output = job(&workspace, &stand_in, &[("GOODFETCH_FUZZ_MODE", "quick")])
        .env_remove("GOODFETCH_FUZZ_TARGET_SECONDS")
        .output()
        .unwrap();
    let night = night_ended(&workspace, &stand_in, output.status.code());
    assert_eq!(night.code, Some(0), "{}", night.log);

    let runs = night.calls_of(&format!("cargo +{toolchain} fuzz run "));
    assert_eq!(runs.len(), 3, "{:?}", night.calls);
    for call in &runs {
        assert_eq!(target_and_limit(call).1, "600", "{call}");
    }
    assert!(
        night
            .calls_of(&format!("cargo +{toolchain} fuzz cmin "))
            .is_empty(),
        "quick mode must skip cmin: {:?}",
        night.calls
    );
    assert!(
        night
            .results
            .contains(" fuzz=pass targets=3 seconds=600 grew=3/3 corpora=pushed\n"),
        "{}",
        night.results
    );
    let pushed = Command::new("git")
        .args([
            "--git-dir",
            bare.to_str().unwrap(),
            "cat-file",
            "-e",
            "main:corpus/a/one/grown-1",
        ])
        .status()
        .unwrap()
        .success();
    assert!(pushed, "quick mode must push grown corpora");
}

/// `deep` mode runs `cargo fuzz cmin` in parallel across `lanes` with isolated
/// per-target `TMPDIR` folders under `$night/tmp/`.
#[test]
fn deep_mode_runs_cmin_in_parallel_with_isolated_temp_dirs() {
    let workspace = fuzz_repository_with_targets(&["t1", "t2", "t3", "t4", "t5"]);
    let stand_in = stand_ins(&workspace);
    std::fs::write(stand_in.join("cmin-hold"), "").unwrap();
    std::fs::write(stand_in.join("cmin-holding"), "t1\n").unwrap();

    let mut running = Started::spawn(
        job(
            &workspace,
            &stand_in,
            &[
                ("GOODFETCH_FUZZ_MODE", "deep"),
                ("GOODFETCH_FUZZ_CORES", "2"),
            ],
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null()),
    );

    let calls_path = stand_in.join("calls");
    until("t2..t5 cmin dispatched while t1 cmin is held", || {
        let calls = std::fs::read_to_string(&calls_path).unwrap_or_default();
        [" t2 ", " t3 ", " t4 ", " t5 "].iter().all(|needle| {
            calls
                .lines()
                .any(|line| line.contains(" fuzz cmin ") && line.contains(needle))
        })
    });

    std::fs::remove_file(stand_in.join("cmin-hold")).unwrap();
    let code = running.wait().code();
    let night = night_ended(&workspace, &stand_in, code);
    assert_eq!(night.code, Some(0), "{}", night.log);

    let toolchain = pinned_toolchain();
    let cmin_calls = night.calls_of(&format!("cargo +{toolchain} fuzz cmin "));
    assert_eq!(cmin_calls.len(), 5, "{cmin_calls:?}");
    let mut tmpdirs: Vec<String> = cmin_calls
        .iter()
        .map(|call| call.split('|').nth(5).unwrap_or("").to_owned())
        .collect();
    for tmp in &tmpdirs {
        assert!(
            tmp.contains("/tmp/cmin/pool/"),
            "expected isolated per-target TMPDIR under $night/tmp/cmin/, got: {tmp}"
        );
    }
    tmpdirs.sort();
    tmpdirs.dedup();
    assert_eq!(tmpdirs.len(), 5, "each target must get a unique TMPDIR");
}

/// Parallel `cmin` PGID tracking: `SIGTERM` stops every in-flight `cmin`
/// worker process group cleanly before releasing the job lock and never
/// dispatches remaining queued `cmin` targets.
#[test]
fn sigterm_stops_all_in_flight_cmin_pgids_cleanly() {
    let workspace = fuzz_repository_with_targets(&["t1", "t2", "t3", "t4", "t5"]);
    let stand_in = stand_ins(&workspace);
    std::fs::write(stand_in.join("cmin-hold"), "").unwrap();
    std::fs::write(stand_in.join("cmin-holding"), "t1\nt2\n").unwrap();

    let mut running = Started::spawn(
        job(
            &workspace,
            &stand_in,
            &[
                ("GOODFETCH_FUZZ_MODE", "deep"),
                ("GOODFETCH_FUZZ_CORES", "2"),
            ],
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null()),
    );

    let held_t1 = stand_in.join("cmin-held-t1");
    let held_t2 = stand_in.join("cmin-held-t2");
    until("both cmin pool workers in flight", || {
        std::fs::read_to_string(&held_t1).is_ok_and(|p| p.ends_with('\n'))
            && std::fs::read_to_string(&held_t2).is_ok_and(|p| p.ends_with('\n'))
    });
    let pid_t1 = std::fs::read_to_string(&held_t1).unwrap().trim().to_owned();
    let pid_t2 = std::fs::read_to_string(&held_t2).unwrap().trim().to_owned();
    let job_pid = std::fs::read_to_string(job_lock(&workspace).join("pid")).unwrap();

    let sent = Command::new("kill")
        .args(["-TERM", job_pid.trim()])
        .status()
        .unwrap();
    let code = running.wait().code();
    std::fs::remove_file(stand_in.join("cmin-hold")).unwrap();

    assert!(sent.success());
    assert_eq!(code, Some(143));
    assert_eq!(
        std::fs::read_to_string(stand_in.join("cmin-stopped-t1")).ok(),
        Some("locked\n".to_owned())
    );
    assert_eq!(
        std::fs::read_to_string(stand_in.join("cmin-stopped-t2")).ok(),
        Some("locked\n".to_owned())
    );
    assert!(!runs(&pid_t1));
    assert!(!runs(&pid_t2));
    assert!(!job_lock(&workspace).exists());
    let night = night_ended(&workspace, &stand_in, code);
    assert!(
        night.results.ends_with(" fuzz=stopped\n"),
        "{}",
        night.results
    );
    let toolchain = pinned_toolchain();
    let cmin_ran: Vec<&str> = night.calls_of(&format!("cargo +{toolchain} fuzz cmin "));
    assert!(
        !cmin_ran
            .iter()
            .any(|call| [" t3 ", " t4 ", " t5 "].iter().any(|t| call.contains(t))),
        "queued cmin targets should not have dispatched after SIGTERM: {cmin_ran:?}"
    );
}

/// When both a target crash AND a crate build failure occur in the same run,
/// `results.txt` records both without masking the build failure, and the script
/// exits non-zero.
#[test]
fn crash_and_build_failure_are_both_recorded_in_results() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    std::fs::write(stand_in.join("crashing"), "one\n").unwrap();
    std::fs::write(stand_in.join("failing-build"), "b\n").unwrap();

    let night = night(&workspace, &stand_in);

    assert_eq!(night.code, Some(1), "{}", night.log);
    assert!(
        night.results.contains(" fuzz=crash (one: ")
            && night.results.contains(" fail (build of crates/b/fuzz) "),
        "expected both crash and build failure in results.txt, got:\n{}",
        night.results
    );
}

/// Pre-build cargo registry readability check fixes caller-owned 0600 crate
/// files so `fuzz_user` can read them, and fails closed with an actionable
/// message when `fuzz_user` still cannot read `$CARGO_HOME/registry/src`.
#[test]
fn pre_build_cargo_registry_readability_check_fixes_owned_files_and_fails_closed_when_unreadable() {
    use std::os::unix::fs::PermissionsExt as _;

    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    write_executable(&stand_in.join("setfacl"), "#!/bin/sh\nexit 0\n");
    write_isolated_sudo(&stand_in);

    let cargo_home = workspace.path().join("home/.cargo");
    let cargo_home_str = cargo_home.display().to_string();
    let crate_dir = cargo_home.join("registry/src/index/fnv-1.0.7");
    std::fs::create_dir_all(&crate_dir).unwrap();
    let lib_rs = crate_dir.join("lib.rs");
    std::fs::write(&lib_rs, "// fnv\n").unwrap();
    std::fs::set_permissions(&lib_rs, std::fs::Permissions::from_mode(0o600)).unwrap();

    // Case 1: caller-owned 0600 file is fixed to world-readable before build.
    let ok_out = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_USER", "goodfetch-fuzz"),
            ("CARGO_HOME", &cargo_home_str),
        ],
    )
    .output()
    .unwrap();
    let ok_night = night_ended(&workspace, &stand_in, ok_out.status.code());
    assert_eq!(ok_night.code, Some(0), "{}", ok_night.log);
    let fixed_mode = std::fs::metadata(&lib_rs).unwrap().permissions().mode();
    assert_ne!(
        fixed_mode & 0o004,
        0,
        "expected lib.rs to become world-readable, mode={fixed_mode:o}"
    );

    // Case 2: `fuzz_user` cannot read `$CARGO_HOME/registry/src` -> fails closed before build.
    std::fs::remove_file(stand_in.join("calls")).unwrap();
    write_executable(
        &stand_in.join("sudo"),
        r#"#!/bin/sh
while [ "$1" != -- ] && [ $# -gt 0 ]; do shift; done
[ "$1" = -- ] && shift
for arg in "$@"; do
  case "$arg" in
    *hosts.yml|*git-credentials|*.env|*/registry/src) exit 1 ;;
  esac
done
exec "$@"
"#,
    );
    let fail_out = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_USER", "goodfetch-fuzz"),
            ("CARGO_HOME", &cargo_home_str),
        ],
    )
    .output()
    .unwrap();
    let fail_night = night_ended(&workspace, &stand_in, fail_out.status.code());
    assert_eq!(fail_night.code, Some(1), "{}", fail_night.log);
    assert!(
        fail_night.calls_of("cargo ").is_empty(),
        "must not start cargo builds when registry is unreadable: {:?}",
        fail_night.calls
    );
    assert!(
        fail_night
            .results
            .contains(" fuzz=fail (cargo registry not readable by goodfetch-fuzz)"),
        "{}",
        fail_night.results
    );
}

/// Pre-build cargo registry readability check fails closed naming the offending
/// path when an entry remains unreadable after the caller-owned chmod pass, and
/// follows a symlinked `$CARGO_HOME/registry/src` via `find -H`.
#[test]
fn pre_build_cargo_registry_readability_check_fails_on_unreadable_entry_and_follows_symlink() {
    use std::os::unix::fs::PermissionsExt as _;

    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    write_executable(&stand_in.join("setfacl"), "#!/bin/sh\nexit 0\n");
    write_isolated_sudo(&stand_in);

    // Case 3: an entry remains unreadable after the caller-owned chmod pass
    // (simulated with a no-op `chmod` stand-in) -> fails closed naming the
    // offending path and never invokes `cargo`.
    let cargo_home = workspace.path().join("home/.cargo");
    let cargo_home_str = cargo_home.display().to_string();
    let crate_dir = cargo_home.join("registry/src/index/fnv-1.0.7");
    std::fs::create_dir_all(&crate_dir).unwrap();
    let lib_rs = crate_dir.join("lib.rs");
    std::fs::write(&lib_rs, "// fnv\n").unwrap();
    std::fs::set_permissions(&lib_rs, std::fs::Permissions::from_mode(0o600)).unwrap();
    write_executable(&stand_in.join("chmod"), "#!/bin/sh\nexit 0\n");

    let unreadable_out = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_USER", "goodfetch-fuzz"),
            ("CARGO_HOME", &cargo_home_str),
        ],
    )
    .output()
    .unwrap();
    let unreadable_night = night_ended(&workspace, &stand_in, unreadable_out.status.code());
    assert_eq!(unreadable_night.code, Some(1), "{}", unreadable_night.log);
    assert!(
        unreadable_night.calls_of("cargo ").is_empty(),
        "must not start cargo builds when a registry entry remains unreadable: {:?}",
        unreadable_night.calls
    );
    let expected_unreadable = format!(
        " fuzz=fail (cargo registry not readable by goodfetch-fuzz: {})",
        lib_rs.display()
    );
    assert!(
        unreadable_night.results.contains(&expected_unreadable),
        "expected {expected_unreadable:?} in:\n{}",
        unreadable_night.results
    );

    // Case 4: symlinked `$CARGO_HOME/registry/src` is traversed via `find -H`
    // and its 0600 files are fixed before build.
    std::fs::remove_file(stand_in.join("chmod")).unwrap();
    let real_src = workspace.path().join("real-registry-src/index/fnv-1.0.7");
    std::fs::create_dir_all(&real_src).unwrap();
    let sym_lib = real_src.join("lib.rs");
    std::fs::write(&sym_lib, "// symlinked fnv\n").unwrap();
    std::fs::set_permissions(&sym_lib, std::fs::Permissions::from_mode(0o600)).unwrap();
    let sym_cargo_home = workspace.path().join("home/.cargo-symlinked");
    std::fs::create_dir_all(sym_cargo_home.join("registry")).unwrap();
    std::os::unix::fs::symlink(
        workspace.path().join("real-registry-src"),
        sym_cargo_home.join("registry/src"),
    )
    .unwrap();
    let sym_cargo_home_str = sym_cargo_home.display().to_string();
    let sym_out = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_USER", "goodfetch-fuzz"),
            ("CARGO_HOME", &sym_cargo_home_str),
        ],
    )
    .output()
    .unwrap();
    let sym_night = night_ended(&workspace, &stand_in, sym_out.status.code());
    assert_eq!(sym_night.code, Some(0), "{}", sym_night.log);
    let sym_fixed_mode = std::fs::metadata(&sym_lib).unwrap().permissions().mode();
    assert_ne!(
        sym_fixed_mode & 0o004,
        0,
        "expected symlinked registry/src lib.rs to become world-readable, mode={sym_fixed_mode:o}"
    );
}

/// W2-B `cmin` watchdog + `GOODFETCH_FUZZ_UNIT_TIMEOUT_S`: a hung `cmin`
/// target is terminated via `signal()` (never GNU `timeout`) after
/// `GOODFETCH_FUZZ_CMIN_TARGET_SECONDS`, its corpus stays unpruned, and crash
/// filing + corpus pushing complete normally; optional
/// `GOODFETCH_FUZZ_UNIT_TIMEOUT_S` passes `-timeout=N` to `run` and
/// `-- -timeout=N` to `cmin`.
#[test]
fn cmin_watchdog_stops_hung_target_via_signal_retains_corpus_and_completes_filing() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let script = repo_root.join("ci/fuzz-nightly.sh");
    for (var, bad) in [
        ("GOODFETCH_FUZZ_CMIN_TARGET_SECONDS", "0"),
        ("GOODFETCH_FUZZ_CMIN_TARGET_SECONDS", "abc"),
        ("GOODFETCH_FUZZ_UNIT_TIMEOUT_S", "0"),
        ("GOODFETCH_FUZZ_UNIT_TIMEOUT_S", "-3"),
    ] {
        let out = Command::new(&script)
            .arg("--dry-run")
            .current_dir(repo_root)
            .env(var, bad)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {var}={bad}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    let (_bare, _clone) = fuzzing_clone(&workspace);
    std::fs::write(stand_in.join("cmin-hold"), "").unwrap();
    std::fs::write(stand_in.join("cmin-holding"), "one\n").unwrap();
    std::fs::write(stand_in.join("crashing"), "two\n").unwrap();

    let output = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_MODE", "deep"),
            ("GOODFETCH_FUZZ_CMIN_TARGET_SECONDS", "1"),
            ("GOODFETCH_FUZZ_UNIT_TIMEOUT_S", "25"),
        ],
    )
    .output()
    .unwrap();
    let _ = std::fs::remove_file(stand_in.join("cmin-hold"));
    let night = night_ended(&workspace, &stand_in, output.status.code());

    assert_eq!(night.code, Some(1), "{}", night.log);
    assert_eq!(
        std::fs::read_to_string(stand_in.join("cmin-stopped-one")).ok(),
        Some("locked\n".to_owned()),
        "expected cmin watchdog to signal hung target via signal() while locked:\n{}",
        night.log
    );
    let pid_one = std::fs::read_to_string(stand_in.join("cmin-held-one"))
        .unwrap()
        .trim()
        .to_owned();
    assert!(!runs(&pid_one), "hung cmin process {pid_one} still running");
    assert!(!job_lock(&workspace).exists());
    assert!(
        night.log.contains("warning: cmin of a/one exceeded 1s"),
        "expected watchdog warning in log:\n{}",
        night.log
    );
    assert!(
        workspace.path().join("logs/corpus/a/one/grown-1").is_file()
            && workspace.path().join("logs/corpus/a/one/grown-2").is_file(),
        "expected a/one corpus to remain unpruned after cmin watchdog expiry"
    );
    assert_eq!(
        night.calls_of("gh issue create ").len(),
        2,
        "expected crash filing to complete after cmin watchdog expiry: {:?}",
        night.calls
    );
    assert!(
        night.results.contains(" fuzz=crash (two: ")
            && night.results.ends_with(" corpora=pushed\n"),
        "expected crash filing + pushed corpora in results.txt:\n{}",
        night.results
    );

    let toolchain = pinned_toolchain();
    for call in night.calls_of(&format!("cargo +{toolchain} fuzz run ")) {
        assert!(
            call.contains(" -timeout=25"),
            "expected -timeout=25 in fuzz run call: {call}"
        );
    }
    for call in night.calls_of(&format!("cargo +{toolchain} fuzz cmin ")) {
        assert!(
            call.contains(" -- -timeout=25|"),
            "expected -- -timeout=25 in fuzz cmin call: {call}"
        );
    }
}

/// W2-B `stop()` during `cmin`: `SIGTERM` stops every in-flight `cmin` worker
/// PGID AND every `cmin` watchdog PGID (including its `sleep` child) before
/// releasing the job lock.
#[test]
fn stop_during_cmin_kills_cmin_and_watchdog_pgids_before_unlock() {
    let workspace = fuzz_repository_with_targets(&["t1", "t2", "t3", "t4", "t5"]);
    let stand_in = stand_ins(&workspace);
    let wd_sleeper_pids = stand_in.join("wd-sleeper-pids");
    write_executable(
        &stand_in.join("sleep"),
        &format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"43219\" ]; then\n\
               echo $$ >>\"{pids}\"\n\
             fi\n\
             if [ -x /bin/sleep ]; then exec /bin/sleep \"$@\"; else exec /usr/bin/sleep \"$@\"; fi\n",
            pids = wd_sleeper_pids.display(),
        ),
    );
    std::fs::write(stand_in.join("cmin-hold"), "").unwrap();
    std::fs::write(stand_in.join("cmin-holding"), "t1\nt2\n").unwrap();

    let mut running = Started::spawn(
        job(
            &workspace,
            &stand_in,
            &[
                ("GOODFETCH_FUZZ_MODE", "deep"),
                ("GOODFETCH_FUZZ_CORES", "2"),
                ("GOODFETCH_FUZZ_CMIN_TARGET_SECONDS", "43219"),
            ],
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null()),
    );

    let held_t1 = stand_in.join("cmin-held-t1");
    let held_t2 = stand_in.join("cmin-held-t2");
    until("both cmin workers and both watchdogs in flight", || {
        std::fs::read_to_string(&held_t1).is_ok_and(|p| p.ends_with('\n'))
            && std::fs::read_to_string(&held_t2).is_ok_and(|p| p.ends_with('\n'))
            && std::fs::read_to_string(&wd_sleeper_pids)
                .is_ok_and(|s| s.lines().filter(|l| !l.trim().is_empty()).count() >= 2)
    });
    let pid_t1 = std::fs::read_to_string(&held_t1).unwrap().trim().to_owned();
    let pid_t2 = std::fs::read_to_string(&held_t2).unwrap().trim().to_owned();
    let wd_pids: Vec<String> = std::fs::read_to_string(&wd_sleeper_pids)
        .unwrap()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    let job_pid = std::fs::read_to_string(job_lock(&workspace).join("pid")).unwrap();

    let sent = Command::new("kill")
        .args(["-TERM", job_pid.trim()])
        .status()
        .unwrap();
    let code = running.wait().code();
    let _ = std::fs::remove_file(stand_in.join("cmin-hold"));

    assert!(sent.success());
    assert_eq!(code, Some(143));
    assert_eq!(
        std::fs::read_to_string(stand_in.join("cmin-stopped-t1")).ok(),
        Some("locked\n".to_owned())
    );
    assert_eq!(
        std::fs::read_to_string(stand_in.join("cmin-stopped-t2")).ok(),
        Some("locked\n".to_owned())
    );
    assert!(!runs(&pid_t1));
    assert!(!runs(&pid_t2));
    for wd_pid in &wd_pids {
        assert!(!runs(wd_pid), "watchdog sleep pid {wd_pid} survived stop()");
    }
    assert!(!job_lock(&workspace).exists());
    let night = night_ended(&workspace, &stand_in, code);
    assert!(
        night.results.ends_with(" fuzz=stopped\n"),
        "{}",
        night.results
    );
}

/// W2-B `slow-unit-*` collection: every `slow-unit-*` artifact is copied to
/// `$logs/slow-units/<key>/<day>-<basename>`, survives a same-day rerun's
/// `rm -rf "$night"`, is pushed in `push_corpora`, and does NOT mark the
/// target crashed.
#[test]
fn slow_unit_artifacts_are_collected_survive_same_day_rerun_and_push_without_failing() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    let (bare, _clone) = fuzzing_clone(&workspace);
    std::fs::write(stand_in.join("slow-unit"), "one\n").unwrap();

    let first = night(&workspace, &stand_in);
    assert_eq!(first.code, Some(0), "{}", first.log);
    assert!(
        first.results.contains(" fuzz=pass ") && first.results.ends_with(" corpora=pushed\n"),
        "slow-unit must not fail or crash the night:\n{}",
        first.results
    );
    assert!(
        first.calls_of("gh issue create ").is_empty(),
        "slow-unit must not open crash issues: {:?}",
        first.calls
    );

    let slow_dir = workspace.path().join("logs/slow-units/a/one");
    let entries: Vec<PathBuf> = std::fs::read_dir(&slow_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "expected 1 collected slow-unit: {entries:?}"
    );
    let slow_file = &entries[0];
    assert!(
        slow_file
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with("-slow-unit-deadbeef"),
        "unexpected slow-unit filename: {}",
        slow_file.display()
    );
    assert_eq!(
        std::fs::read_to_string(slow_file).unwrap(),
        "slow-input-payload"
    );

    let pushed_slow = Command::new("git")
        .args([
            "--git-dir",
            bare.to_str().unwrap(),
            "ls-tree",
            "-r",
            "--name-only",
            "main",
            "slow-units/a/one",
        ])
        .output()
        .unwrap();
    assert!(
        !pushed_slow.stdout.is_empty(),
        "expected slow-units/a/one to be pushed to private repo:\n{}",
        first.log
    );

    // Same-day rerun removes `$night`; collected slow-units under `$logs/slow-units/` must survive.
    std::fs::remove_file(stand_in.join("slow-unit")).unwrap();
    let second = night(&workspace, &stand_in);
    assert_eq!(second.code, Some(0), "{}", second.log);
    assert!(
        slow_file.is_file(),
        "expected {} to survive same-day rerun",
        slow_file.display()
    );
}

/// W2-B engine-unit check: if a build creates/modifies more than one
/// `libgoodfetch_engine-*.rlib` under `$shared_target_dir`, the night fails
/// closed before running any target.
#[test]
fn multiple_goodfetch_engine_rlibs_fail_night_closed() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    std::fs::write(stand_in.join("emit-engine-rlibs"), "1\n").unwrap();

    let night = night(&workspace, &stand_in);

    assert_eq!(night.code, Some(1), "{}", night.log);
    assert!(
        night
            .results
            .ends_with(" fuzz=fail (multiple goodfetch-engine units (2))\n"),
        "expected engine-unit failure in results.txt:\n{}",
        night.results
    );
    let toolchain = pinned_toolchain();
    assert!(
        night
            .calls_of(&format!("cargo +{toolchain} fuzz run "))
            .is_empty(),
        "must fail closed before running targets: {:?}",
        night.calls
    );
}

fn assert_stage_dry_run_flags(repo_root: &Path) {
    let script = repo_root.join("ci/fuzz-nightly.sh");
    let dir = tempfile::tempdir().unwrap();
    let isolated_bin = dir.path().join("isolated-bin");
    std::fs::create_dir_all(&isolated_bin).unwrap();
    write_isolated_sudo(&isolated_bin);

    let mut dry_build_cmd = Command::new(&script);
    clear_ambient_fuzz_env(&mut dry_build_cmd)
        .args(["--dry-run", "--stage", "build"])
        .current_dir(repo_root)
        .env("PATH", format!("{}:/usr/bin:/bin", isolated_bin.display()))
        .env("GOODFETCH_FUZZ_USER", "goodfetch-fuzz")
        .env("GOODFETCH_FUZZ_IN_T3", "1");
    let dry_build = dry_build_cmd.output().unwrap();
    assert!(
        dry_build.status.success(),
        "dry-run --stage build failed: {}",
        String::from_utf8_lossy(&dry_build.stderr)
    );
    assert!(
        String::from_utf8_lossy(&dry_build.stdout).contains("stage=build\n"),
        "expected stage=build in dry-run output:\n{}",
        String::from_utf8_lossy(&dry_build.stdout)
    );

    let mut bad_stage_cmd = Command::new(&script);
    clear_ambient_fuzz_env(&mut bad_stage_cmd)
        .args(["--dry-run", "--stage", "bogus"])
        .current_dir(repo_root);
    let bad_stage = bad_stage_cmd.output().unwrap();
    assert_eq!(bad_stage.status.code(), Some(2));
}

fn run_cli_stage_build(workspace: &Workspace, stand_in: &Path) -> Night {
    let script_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/fuzz-nightly.sh");
    let output = workspace
        .command(&script_path)
        .args(["--stage", "build", "origin/main"])
        .env("PATH", format!("{}:/usr/bin:/bin", stand_in.display()))
        .env("HOME", workspace.path().join("home"))
        .env("GOODFETCH_FUZZ_USER", "")
        .env("GOODFETCH_FUZZ_LOG", workspace.path().join("logs"))
        .env(
            "GOODFETCH_FUZZ_REPOSITORY",
            workspace.path().join("fuzzing"),
        )
        .env("GOODFETCH_FUZZ_SECONDS", "60")
        .env("GOODFETCH_FUZZ_CORES", "2")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("CARGO_HOME")
        .env_remove("RUSTUP_HOME")
        .env_remove("GOODFETCH_FUZZ_STAGE")
        .output()
        .unwrap();
    night_ended(workspace, stand_in, output.status.code())
}

fn assert_missing_built_state_fails_stage_run(
    workspace: &Workspace,
    stand_in: &Path,
    shared_root: &Path,
) {
    use std::os::unix::fs::PermissionsExt as _;

    // `.built-state` must NOT live inside `goodfetch-fuzz`-writable `target/fuzz/shared/<key>/`.
    let leaked_in_shared = std::fs::read_dir(shared_root)
        .unwrap()
        .filter_map(Result::ok)
        .any(|entry| entry.path().join(".built-state").exists());
    assert!(
        !leaked_in_shared,
        ".built-state must not live under shared target root"
    );

    let state_dir = shared_root.parent().unwrap().join("state");
    let mode = std::fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode,
        0o700,
        "expected 0700 on {}, got {mode:o}",
        state_dir.display()
    );
    let state_file = std::fs::read_dir(&state_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "built-state"))
        .expect("expected <cache_key>.built-state under target/fuzz/state");
    std::fs::remove_file(&state_file).unwrap();
    let missing_out = job(workspace, stand_in, &[("GOODFETCH_FUZZ_STAGE", "run")])
        .output()
        .unwrap();
    let missing_night = night_ended(workspace, stand_in, missing_out.status.code());
    assert_eq!(missing_night.code, Some(1), "{}", missing_night.log);
    assert!(
        missing_night
            .results
            .contains("missing .built-state for --stage run")
    );
}

/// W2-B `--stage build` / `--stage run` split and keyed target-dir purge:
/// `--dry-run --stage build` prints `stage=build`; `--stage build` builds,
/// purges stale keys under `target/fuzz/shared/`, writes `.built-state`, and
/// exits `fuzz=build-pass` without running targets; `--stage run` skips all
/// builds, keeps `$night/build-*.log`, and runs targets + `cmin`.
#[test]
fn stage_build_and_stage_run_split_preserves_build_logs_and_purges_stale_cache_keys() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    assert_stage_dry_run_flags(repo_root);

    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    let toolchain = pinned_toolchain();

    let build_out = job(&workspace, &stand_in, &[("GOODFETCH_FUZZ_STAGE", "build")])
        .output()
        .unwrap();
    let build_night = night_ended(&workspace, &stand_in, build_out.status.code());
    assert_eq!(build_night.code, Some(0), "{}", build_night.log);
    assert!(
        build_night.results.ends_with(" fuzz=build-pass\n"),
        "expected fuzz=build-pass:\n{}",
        build_night.results
    );
    assert_eq!(
        build_night
            .calls_of(&format!("cargo +{toolchain} fuzz build "))
            .len(),
        2
    );
    assert_eq!(
        build_night
            .calls_of(&format!("cargo +{toolchain} fuzz run "))
            .len(),
        0
    );

    // Plant a stale cache-key dir under `target/fuzz/shared/` and rerun via CLI `--stage build`.
    let shared_root = workspace
        .path()
        .join(".claude/worktrees/fuzz-nightly/target/fuzz/shared");
    let stale_key = shared_root.join("0000000000000000");
    std::fs::create_dir_all(&stale_key).unwrap();
    std::fs::write(stale_key.join("stale"), b"old\n").unwrap();

    std::fs::remove_file(stand_in.join("calls")).unwrap();
    let cli_night = run_cli_stage_build(&workspace, &stand_in);
    assert_eq!(cli_night.code, Some(0), "{}", cli_night.log);
    assert!(cli_night.results.ends_with(" fuzz=build-pass\n"));
    assert_eq!(
        cli_night
            .calls_of(&format!("cargo +{toolchain} fuzz run "))
            .len(),
        0
    );
    assert!(
        !stale_key.exists(),
        "expected stale cache-key dir {} to be purged",
        stale_key.display()
    );

    let logs_dir = workspace.path().join("logs");
    let day_dir = std::fs::read_dir(&logs_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.is_dir() && path.join("build-crates-a-fuzz.log").is_file())
        .expect("expected $night/build-crates-a-fuzz.log");
    let build_log = day_dir.join("build-crates-a-fuzz.log");
    std::fs::write(&build_log, "BUILD_LOG_SENTINEL\n").unwrap();

    // Run `--stage run`: skips builds, keeps `$night/build-*.log`, runs targets + cmin.
    std::fs::remove_file(stand_in.join("calls")).unwrap();
    let run_out = job(&workspace, &stand_in, &[("GOODFETCH_FUZZ_STAGE", "run")])
        .output()
        .unwrap();
    let run_night = night_ended(&workspace, &stand_in, run_out.status.code());
    assert_eq!(run_night.code, Some(0), "{}", run_night.log);
    assert_eq!(
        run_night
            .calls_of(&format!("cargo +{toolchain} fuzz build "))
            .len(),
        0
    );
    assert_eq!(
        run_night
            .calls_of(&format!("cargo +{toolchain} fuzz run "))
            .len(),
        3
    );
    assert_eq!(
        run_night
            .calls_of(&format!("cargo +{toolchain} fuzz cmin "))
            .len(),
        3
    );
    assert_eq!(
        std::fs::read_to_string(&build_log).unwrap(),
        "BUILD_LOG_SENTINEL\n"
    );
    assert!(run_night.results.contains(" fuzz=pass targets=3 "));

    assert_missing_built_state_fails_stage_run(&workspace, &stand_in, &shared_root);
}

/// W2-B `ci/fuzz-check.sh locked`: under the unified `fuzz/` workspace, catches
/// version drift and source drift (e.g. registry vs vendored path) against root
/// `Cargo.lock`, and rejects stray per-crate `crates/**/fuzz/Cargo.lock` files.
#[test]
fn fuzz_check_locked_catches_version_and_source_drift_and_stray_per_crate_locks() {
    let workspace = repository();
    workspace.write("ci/fuzz-check.sh", &repository_file("ci/fuzz-check.sh"));
    workspace.write(
        "ci/sanitizer-toolchain.toml",
        &repository_file("ci/sanitizer-toolchain.toml"),
    );
    workspace.write(
        "fuzz/Cargo.toml",
        b"[workspace]\nresolver = \"3\"\nmembers = [\"../crates/a/fuzz\"]\n",
    );
    workspace.write(
        "crates/a/fuzz/Cargo.toml",
        manifest("a-fuzz", true, &["one"]).as_bytes(),
    );
    let root_lock = r#"version = 4

[[package]]
name = "serde"
version = "1.0.210"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "reqwest"
version = "0.13.5+goodfetch.1"
"#;
    let aligned_fuzz_lock = r#"version = 4

[[package]]
name = "serde"
version = "1.0.210"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "reqwest"
version = "0.13.5+goodfetch.1"

[[package]]
name = "libfuzzer-sys"
version = "0.4.9"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;
    workspace.write("Cargo.lock", root_lock.as_bytes());
    workspace.write("fuzz/Cargo.lock", aligned_fuzz_lock.as_bytes());
    workspace.git(&[
        "add",
        "ci/fuzz-check.sh",
        "ci/sanitizer-toolchain.toml",
        "fuzz/Cargo.toml",
        "crates/a/fuzz/Cargo.toml",
        "Cargo.lock",
        "fuzz/Cargo.lock",
    ]);
    workspace.git(&["commit", "--quiet", "--message", "Add unified fuzz fixture"]);

    let bin_dir = workspace.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    write_executable(&bin_dir.join("cargo"), "#!/bin/sh\nexit 0\n");
    let path_env = format!("{}:/usr/bin:/bin", bin_dir.display());

    let run_locked = || {
        Command::new("bash")
            .args(["ci/fuzz-check.sh", "locked"])
            .current_dir(workspace.path())
            .env("PATH", &path_env)
            .output()
            .unwrap()
    };

    // 1. Aligned lockfiles pass.
    let ok = run_locked();
    assert!(
        ok.status.success(),
        "expected aligned lockfiles to pass, stderr:\n{}",
        String::from_utf8_lossy(&ok.stderr)
    );

    // 2. Version drift fails naming the drifted package.
    let version_drift = aligned_fuzz_lock.replace("1.0.210", "1.0.200");
    workspace.write("fuzz/Cargo.lock", version_drift.as_bytes());
    let ver_fail = run_locked();
    assert!(!ver_fail.status.success(), "expected version drift to fail");
    let ver_stderr = String::from_utf8_lossy(&ver_fail.stderr);
    assert!(
        ver_stderr.contains("drifted") && ver_stderr.contains("serde"),
        "expected serde drift diagnostic, got:\n{ver_stderr}"
    );

    // 3. Source drift (registry vs vendored path) fails naming the drifted package.
    let source_drift = aligned_fuzz_lock.replace(
        "name = \"reqwest\"\nversion = \"0.13.5+goodfetch.1\"\n",
        "name = \"reqwest\"\nversion = \"0.13.5+goodfetch.1\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
    );
    workspace.write("fuzz/Cargo.lock", source_drift.as_bytes());
    let src_fail = run_locked();
    assert!(!src_fail.status.success(), "expected source drift to fail");
    let src_stderr = String::from_utf8_lossy(&src_fail.stderr);
    assert!(
        src_stderr.contains("drifted") && src_stderr.contains("reqwest"),
        "expected reqwest source drift diagnostic, got:\n{src_stderr}"
    );

    // 4. Stray per-crate Cargo.lock under crates/ fails.
    workspace.write("fuzz/Cargo.lock", aligned_fuzz_lock.as_bytes());
    workspace.write("crates/a/fuzz/Cargo.lock", b"version = 4\n");
    let stray_fail = run_locked();
    assert!(
        !stray_fail.status.success(),
        "expected stray per-crate lockfile to fail"
    );
    let stray_stderr = String::from_utf8_lossy(&stray_fail.stderr);
    assert!(
        stray_stderr.contains("stray") && stray_stderr.contains("crates/a/fuzz/Cargo.lock"),
        "expected stray lock diagnostic, got:\n{stray_stderr}"
    );
}

/// `cmin_watchdog` SIGKILL escalation: when a hung `cmin` child ignores
/// `SIGTERM`, `cmin_target` exits immediately on `SIGTERM` (leaving no
/// `$done_file`), the parent must NOT kill the active watchdog early, and the
/// watchdog escalates to `SIGKILL` cleanly leaving zero orphan PGIDs.
#[test]
fn cmin_watchdog_escalates_to_sigkill_on_sigterm_ignoring_cmin_child() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    std::fs::write(stand_in.join("cmin-hold"), "").unwrap();
    std::fs::write(stand_in.join("cmin-ignore-term"), "one\n").unwrap();

    let output = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_MODE", "deep"),
            ("GOODFETCH_FUZZ_CMIN_TARGET_SECONDS", "1"),
        ],
    )
    .output()
    .unwrap();
    let _ = std::fs::remove_file(stand_in.join("cmin-hold"));
    let night = night_ended(&workspace, &stand_in, output.status.code());

    assert_eq!(night.code, Some(0), "{}", night.log);
    assert!(
        night.log.contains("warning: cmin of a/one exceeded 1s"),
        "expected watchdog warning in log:\n{}",
        night.log
    );
    let pid_one = std::fs::read_to_string(stand_in.join("cmin-held-one"))
        .unwrap()
        .trim()
        .to_owned();
    assert!(
        !runs(&pid_one),
        "SIGTERM-ignoring cmin child {pid_one} survived watchdog SIGKILL escalation"
    );
    assert!(!job_lock(&workspace).exists());
    assert!(
        workspace.path().join("logs/corpus/a/one/grown-1").is_file()
            && workspace.path().join("logs/corpus/a/one/grown-2").is_file(),
        "expected a/one corpus to stay unpruned after watchdog SIGKILL"
    );
}

/// Warm-cache 1-engine-unit check + `manifest_hash`: on an unchanged warm
/// cache, adding a second `libgoodfetch_engine-*.rlib` fails closed (and
/// ignores symlinks); changing a workspace crate `Cargo.toml` changes
/// `manifest_hash` without changing `cache_key`, selectively unlinking only
/// old regular engine `.rlib`s while preserving unrelated cached deps.
#[test]
fn warm_cache_engine_rlib_drift_fails_closed_and_manifest_hash_cleans_engine_only() {
    use std::os::unix::fs::symlink;

    let workspace = fuzz_repository();
    workspace.git(&["switch", "--quiet", "main"]);
    workspace.write(
        "crates/goodfetch-engine/Cargo.toml",
        b"[package]\nname = \"goodfetch-engine\"\nversion = \"0.1.0\"\n",
    );
    workspace.git(&["add", "crates/goodfetch-engine/Cargo.toml"]);
    workspace.git(&["commit", "--quiet", "--message", "Add engine manifest"]);
    workspace.git(&["switch", "--quiet", "change"]);
    let stand_in = stand_ins(&workspace);

    // 1. Cold build emitting unified `HASH_A`.
    std::fs::write(stand_in.join("emit-engine-rlib-fixed"), "HASH_A").unwrap();
    let first_out = job(&workspace, &stand_in, &[("GOODFETCH_FUZZ_STAGE", "build")])
        .output()
        .unwrap();
    let first = night_ended(&workspace, &stand_in, first_out.status.code());
    assert_eq!(first.code, Some(0), "{}", first.log);

    let shared_root = workspace
        .path()
        .join(".claude/worktrees/fuzz-nightly/target/fuzz/shared");
    let key_dir = std::fs::read_dir(&shared_root)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .expect("expected active cache_key dir");
    let deps_dir = key_dir.join("release/deps");
    let keep_dep = deps_dir.join("libduckdb_sys-keep.rlib");
    std::fs::write(&keep_dep, b"warm-dep").unwrap();
    let outside = workspace.path().join("outside-rlib-target");
    std::fs::write(&outside, b"do-not-delete").unwrap();
    symlink(&outside, deps_dir.join("libgoodfetch_engine-symlink.rlib")).unwrap();

    // 2. Warm rerun emitting `HASH_B` alongside existing `HASH_A` -> 2 unique rlibs -> fail closed.
    std::fs::write(stand_in.join("emit-engine-rlib-fixed"), "HASH_B").unwrap();
    let second_out = job(&workspace, &stand_in, &[("GOODFETCH_FUZZ_STAGE", "build")])
        .output()
        .unwrap();
    let second = night_ended(&workspace, &stand_in, second_out.status.code());
    assert_eq!(second.code, Some(1), "{}", second.log);
    assert!(
        second
            .results
            .ends_with(" fuzz=fail (multiple goodfetch-engine units (2))\n"),
        "expected warm-cache drift failure:\n{}",
        second.results
    );

    // 3. Edit `crates/goodfetch-engine/Cargo.toml` -> `manifest_hash` changes while `cache_key` stays warm.
    workspace.git(&["switch", "--quiet", "main"]);
    workspace.write(
        "crates/goodfetch-engine/Cargo.toml",
        b"[package]\nname = \"goodfetch-engine\"\nversion = \"0.1.1\"\n",
    );
    workspace.git(&["add", "crates/goodfetch-engine/Cargo.toml"]);
    workspace.git(&["commit", "--quiet", "--message", "Bump engine manifest"]);
    workspace.git(&["switch", "--quiet", "change"]);
    std::fs::write(stand_in.join("emit-engine-rlib-fixed"), "HASH_C").unwrap();

    let third_out = job(&workspace, &stand_in, &[("GOODFETCH_FUZZ_STAGE", "build")])
        .output()
        .unwrap();
    let third = night_ended(&workspace, &stand_in, third_out.status.code());
    assert_eq!(third.code, Some(0), "{}", third.log);
    assert!(
        key_dir.is_dir(),
        "cache_key dir must remain warm across engine manifest edit"
    );
    assert!(
        keep_dep.is_file(),
        "non-engine cached dep must survive manifest_hash cleanup"
    );
    assert!(outside.is_file(), "symlink target must never be unlinked");
    assert!(!deps_dir.join("libgoodfetch_engine-HASH_A.rlib").exists());
    assert!(!deps_dir.join("libgoodfetch_engine-HASH_B.rlib").exists());
    assert!(deps_dir.join("libgoodfetch_engine-HASH_C.rlib").is_file());
}

/// CLI `--stage all` must override an exported `GOODFETCH_FUZZ_STAGE=build`
/// across the script's self-re-exec into the archived commit's `ci/`.
#[test]
fn cli_stage_all_overrides_exported_goodfetch_fuzz_stage_on_reexec() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/fuzz-nightly.sh");

    let out = workspace
        .command("perl")
        .args([
            "-e",
            "$SIG{$_} = \"DEFAULT\" for qw(HUP INT TERM); exec { $ARGV[0] } @ARGV or die $!;",
        ])
        .arg(&script)
        .args(["--stage", "all", "origin/main"])
        .env("PATH", format!("{}:/usr/bin:/bin", stand_in.display()))
        .env("HOME", workspace.path().join("home"))
        .env("GOODFETCH_FUZZ_USER", "")
        .env("GOODFETCH_FUZZ_LOG", workspace.path().join("logs"))
        .env(
            "GOODFETCH_FUZZ_REPOSITORY",
            workspace.path().join("fuzzing"),
        )
        .env("GOODFETCH_FUZZ_SECONDS", "60")
        .env("GOODFETCH_FUZZ_CORES", "2")
        .env("GOODFETCH_FUZZ_STAGE", "build")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("CARGO_HOME")
        .env_remove("RUSTUP_HOME")
        .output()
        .unwrap();
    let night = night_ended(&workspace, &stand_in, out.status.code());

    assert_eq!(night.code, Some(0), "{}", night.log);
    assert!(
        night.results.contains(" fuzz=pass targets=3 "),
        "expected full fuzz=pass (not build-pass) when --stage all overrides GOODFETCH_FUZZ_STAGE=build:\n{}",
        night.results
    );
    let toolchain = pinned_toolchain();
    assert_eq!(
        night
            .calls_of(&format!("cargo +{toolchain} fuzz run "))
            .len(),
        3
    );
}

/// `#2564`-safe stale cache-key rotation: `goodfetch-fuzz` clears contents
/// inside stale `$shared_target_root/<old_key>` dirs (including `0555`
/// subtrees simulating `libduckdb-sys`'s lowered POSIX ACL mask) via
/// `find -P ... -mindepth 1`, never follows symlinks inside stale dirs,
/// rejects top-level symlinks under `$shared_target_root`, and keeps
/// `$shared_target_root` traverse-only (`u:goodfetch-fuzz:x`).
#[test]
fn stale_shared_target_rotation_clears_restricted_subtrees_as_fuzz_user_and_rejects_symlinks() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    let sudo_log = stand_in.join("sudo-calls");
    let setfacl_log = stand_in.join("setfacl-calls");

    write_executable(
        &stand_in.join("setfacl"),
        &format!(
            "#!/bin/sh\necho \"setfacl $*\" >>\"{}\"\nexit 0\n",
            setfacl_log.display()
        ),
    );
    write_executable(
        &stand_in.join("sudo"),
        &format!(
            r#"#!/bin/sh
echo "sudo $*" >>"{}"
while [ "$1" != -- ] && [ $# -gt 0 ]; do shift; done
[ "$1" = -- ] && shift
for arg in "$@"; do
  case "$arg" in
    *hosts.yml|*git-credentials|*.env) exit 1 ;;
  esac
done
exec "$@"
"#,
            sudo_log.display()
        ),
    );

    // 1. Cold build to establish the fuzz worktree and active cache key.
    let first_out = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_USER", "goodfetch-fuzz"),
            ("GOODFETCH_FUZZ_STAGE", "build"),
        ],
    )
    .output()
    .unwrap();
    let first = night_ended(&workspace, &stand_in, first_out.status.code());
    assert_eq!(first.code, Some(0), "{}", first.log);

    // 2. Plant a stale cache-key dir containing a restrictive `0555` subtree
    //    plus an internal symlink pointing outside the worktree.
    let shared_root = workspace
        .path()
        .join(".claude/worktrees/fuzz-nightly/target/fuzz/shared");
    let stale_key = shared_root.join("0000000000000000");
    let restricted_dir = stale_key.join("release/build/libduckdb-sys/out/duckdb");
    std::fs::create_dir_all(&restricted_dir).unwrap();
    std::fs::write(restricted_dir.join("duckdb.cpp"), b"int x;\n").unwrap();
    let locked_parent = stale_key.join("locked-parent");
    let locked_child = locked_parent.join("restricted-child");
    std::fs::create_dir_all(&locked_child).unwrap();
    std::fs::write(locked_child.join("nested.txt"), b"nested\n").unwrap();
    let outside = workspace.path().join("outside-stale-target");
    std::fs::create_dir_all(&outside).unwrap();
    let outside_file = outside.join("keep.txt");
    std::fs::write(&outside_file, b"untouched\n").unwrap();
    symlink(&outside, stale_key.join("escape-link")).unwrap();
    std::fs::set_permissions(&restricted_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    std::fs::set_permissions(&locked_child, std::fs::Permissions::from_mode(0o555)).unwrap();
    std::fs::set_permissions(&locked_parent, std::fs::Permissions::from_mode(0o000)).unwrap();

    std::fs::remove_file(&sudo_log).unwrap();
    std::fs::remove_file(&setfacl_log).unwrap();
    let second_out = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_USER", "goodfetch-fuzz"),
            ("GOODFETCH_FUZZ_STAGE", "build"),
        ],
    )
    .output()
    .unwrap();
    let second = night_ended(&workspace, &stand_in, second_out.status.code());
    assert_eq!(second.code, Some(0), "{}", second.log);
    assert!(
        !stale_key.exists(),
        "stale cache-key dir with 0555 subtree must be purged"
    );
    assert!(
        outside_file.is_file(),
        "symlink target outside stale cache-key dir must remain untouched"
    );

    let sudo_calls = std::fs::read_to_string(&sudo_log).unwrap();
    assert!(
        sudo_calls.contains("find -P")
            && sudo_calls.contains("-mindepth 1 -type d -exec chmod 0775")
            && sudo_calls.contains("-depth -mindepth 1 -delete"),
        "expected untrusted find -P chmod/delete cleanup calls, got:\n{sudo_calls}"
    );
    let setfacl_calls_text = std::fs::read_to_string(&setfacl_log).unwrap();
    let setfacl_calls: Vec<&str> = setfacl_calls_text.lines().collect();
    let rwx_call = setfacl_calls
        .iter()
        .find(|call| call.contains("u:goodfetch-fuzz:rwx"))
        .unwrap_or_else(|| panic!("expected rwx setfacl call: {setfacl_calls:?}"));
    assert!(
        !rwx_call
            .split_whitespace()
            .skip(3)
            .any(|p| p.ends_with("/target/fuzz/shared")),
        "target/fuzz/shared must stay traverse-only, got: {rwx_call}"
    );

    // 3. A top-level symlink directly under `target/fuzz/shared/` must fail closed.
    let bad_link = shared_root.join("1111111111111111");
    symlink(&outside, &bad_link).unwrap();
    let third_out = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_USER", "goodfetch-fuzz"),
            ("GOODFETCH_FUZZ_STAGE", "build"),
        ],
    )
    .output()
    .unwrap();
    let third = night_ended(&workspace, &stand_in, third_out.status.code());
    assert_eq!(third.code, Some(1), "{}", third.log);
    assert!(
        third.results.contains("fuzz=fail (symlink at "),
        "expected symlink refusal in results:\n{}",
        third.results
    );
    assert!(
        outside_file.is_file(),
        "top-level symlink target must never be deleted"
    );
    let _ = std::fs::remove_file(&bad_link);
}

#[test]
fn fuzz_nightly_prints_per_target_corpus_delta_summary_to_stdout() {
    let crate_a = "crates/alpha/fuzz";
    let workspace = fuzz_repository_with_files(
        &[
            (
                &format!("{crate_a}/Cargo.toml"),
                manifest("alpha-fuzz", true, &["parse_a", "parse_b"]).into_bytes(),
            ),
            (
                &format!("{crate_a}/fuzz_targets/parse_a.rs"),
                b"fn main() {}\n".to_vec(),
            ),
            (
                &format!("{crate_a}/fuzz_targets/parse_b.rs"),
                b"fn main() {}\n".to_vec(),
            ),
        ],
        "Add two fuzz targets for N-16 corpus delta summary",
    );
    let stand_in = stand_ins(&workspace);

    let logs = workspace.path().join("fuzz-logs");
    let seed_corpus_a = logs.join("corpus/alpha/parse_a");
    std::fs::create_dir_all(&seed_corpus_a).unwrap();
    std::fs::write(seed_corpus_a.join("seed0"), b"12345").unwrap();

    let out = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_LOG", &logs.display().to_string()),
            ("GOODFETCH_FUZZ_MODE", "quick"),
            ("GOODFETCH_FUZZ_TARGET_SECONDS", "1"),
        ],
    )
    .output()
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "fuzz-nightly quick run failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("== corpus delta summary (units, bytes)"),
        "expected N-16 corpus delta header in stdout:\n{stdout}"
    );
    assert!(
        stdout
            .contains("corpus_delta target=alpha/parse_a units=1->3 (+2) bytes=5->5 (+0) status=0"),
        "expected parse_a corpus delta line in stdout:\n{stdout}"
    );
    assert!(
        stdout
            .contains("corpus_delta target=alpha/parse_b units=0->2 (+2) bytes=0->0 (+0) status=0"),
        "expected parse_b corpus delta line in stdout:\n{stdout}"
    );
}

#[test]
fn fuzz_nightly_fails_closed_when_worker_misses_status_receipt() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);
    std::fs::write(stand_in.join("block-status"), "two\n").unwrap();
    let receipt_path = workspace.path().join("t3-receipt/fuzz-receipt.json");

    let out = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_MODE", "quick"),
            ("GOODFETCH_FUZZ_TARGET_SECONDS", "1"),
            (
                "GOODFETCH_FUZZ_RECEIPT_PATH",
                &receipt_path.display().to_string(),
            ),
        ],
    )
    .output()
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let night = night_ended(&workspace, &stand_in, out.status.code());
    assert_eq!(
        night.code,
        Some(1),
        "missing worker status receipt must fail closed, never pass:\nresults:\n{}\nstdout:\n{stdout}\nlog:\n{}",
        night.results,
        night.log
    );
    assert!(
        !night.results.contains("fuzz=pass"),
        "must never record fuzz=pass when a target receipt is missing:\n{}",
        night.results
    );
    assert!(
        night.results.contains("fuzz=fail"),
        "expected fuzz=fail in results:\n{}",
        night.results
    );
    assert!(
        stdout.contains("a/two") && stdout.contains("missing-receipt"),
        "expected fd 3 failure summary for missing receipt:\n{stdout}"
    );
    let receipt: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&receipt_path).unwrap()).unwrap();
    assert_eq!(receipt["schema_version"], 1);
    assert_eq!(receipt["status"], "fail");
    let failures = receipt["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 1, "expected 1 failure receipt: {receipt}");
    assert_eq!(failures[0]["target_key"], "a/two");
    assert_eq!(failures[0]["failure_class"], "missing-receipt");
}

#[test]
fn stage_run_rejects_incomplete_or_truncated_built_state() {
    let workspace = fuzz_repository();
    let stand_in = stand_ins(&workspace);

    let build_out = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_STAGE", "build"),
            ("GOODFETCH_FUZZ_MODE", "quick"),
            ("GOODFETCH_FUZZ_TARGET_SECONDS", "1"),
        ],
    )
    .output()
    .unwrap();
    let build_night = night_ended(&workspace, &stand_in, build_out.status.code());
    assert_eq!(build_night.code, Some(0), "{}", build_night.log);

    let state_dir = workspace
        .path()
        .join(".claude/worktrees/fuzz-nightly/target/fuzz/state");
    let built_state = std::fs::read_dir(&state_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "built-state"))
        .expect("expected .built-state file");
    let leftover_tmps: Vec<_> = std::fs::read_dir(&state_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(
        leftover_tmps.is_empty(),
        "atomic write must not leave temp files: {leftover_tmps:?}"
    );

    let original = std::fs::read_to_string(&built_state).unwrap();
    let incomplete = original
        .lines()
        .map(|line| {
            if line.starts_with("built=") {
                "built= crates/a/fuzz "
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&built_state, &incomplete).unwrap();
    let _ = std::fs::remove_file(stand_in.join("calls"));

    let run_out = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_STAGE", "run"),
            ("GOODFETCH_FUZZ_MODE", "quick"),
            ("GOODFETCH_FUZZ_TARGET_SECONDS", "1"),
        ],
    )
    .output()
    .unwrap();
    let run_night = night_ended(&workspace, &stand_in, run_out.status.code());
    assert_eq!(run_night.code, Some(1), "{}", run_night.log);
    assert!(
        run_night.calls_of("cargo").is_empty(),
        "incomplete .built-state must fail closed before running targets: {:?}",
        run_night.calls
    );

    // Truncated .built-state (missing built= line) must also fail closed.
    let truncated = original
        .lines()
        .filter(|line| !line.starts_with("built="))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&built_state, &truncated).unwrap();
    let _ = std::fs::remove_file(stand_in.join("calls"));
    let trunc_out = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_STAGE", "run"),
            ("GOODFETCH_FUZZ_MODE", "quick"),
            ("GOODFETCH_FUZZ_TARGET_SECONDS", "1"),
        ],
    )
    .output()
    .unwrap();
    let trunc_night = night_ended(&workspace, &stand_in, trunc_out.status.code());
    assert_eq!(trunc_night.code, Some(1), "{}", trunc_night.log);
    assert_eq!(trunc_night.calls_of("cargo"), [] as [&str; 0]);
}

fn assert_t3_crash_fd3_and_receipt(stdout: &str, receipt_path: &Path) {
    let toolchain = pinned_toolchain();
    assert!(
        stdout.contains("target=a/one") && stdout.contains("class=crash"),
        "expected target key and failure class on fd 3:\n{stdout}"
    );
    assert!(
        stdout.contains(&format!("cargo +{toolchain} fuzz run --fuzz-dir fuzz one")),
        "expected exact replay command on fd 3:\n{stdout}"
    );
    assert!(stdout.contains("crash-log-line-70 for one"), "{stdout}");
    assert!(!stdout.contains("crash-log-line-1 for one"), "{stdout}");

    let receipt: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(receipt_path).unwrap()).unwrap();
    assert_eq!(receipt["schema_version"], 1);
    assert_eq!(receipt["status"], "fail");
    let failures = receipt["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["target_key"], "a/one");
    assert_eq!(failures[0]["failure_class"], "crash");
    let artifact_path = failures[0]["artifact_path"].as_str().unwrap();
    assert!(
        Path::new(artifact_path).is_file(),
        "missing {artifact_path}"
    );
    assert!(stdout.contains(artifact_path), "{stdout}");
    assert!(
        failures[0]["replay_command"]
            .as_str()
            .unwrap()
            .contains(artifact_path)
    );
}

#[test]
fn fuzz_nightly_in_t3_emits_fd3_crash_summary_receipt_and_skips_publish_until_opted_in() {
    let workspace = fuzz_repository();
    let (bare, clone) = fuzzing_clone(&workspace);
    let stand_in = stand_ins(&workspace);
    std::fs::write(stand_in.join("crashing"), "one\n").unwrap();
    let receipt_path = workspace.path().join("t3-receipt/fuzz-receipt.json");
    let before_bare_head = workspace.git(&["-C", &bare.display().to_string(), "rev-parse", "main"]);

    let out = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_IN_T3", "1"),
            ("GOODFETCH_FUZZ_MODE", "quick"),
            ("GOODFETCH_FUZZ_TARGET_SECONDS", "1"),
            ("GOODFETCH_FUZZ_REPOSITORY", &clone.display().to_string()),
            (
                "GOODFETCH_FUZZ_RECEIPT_PATH",
                &receipt_path.display().to_string(),
            ),
        ],
    )
    .output()
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let night = night_ended(&workspace, &stand_in, out.status.code());
    assert_eq!(night.code, Some(1), "{}", night.log);
    assert_eq!(night.calls_of("gh"), [] as [&str; 0]);
    let after_bare_head = workspace.git(&["-C", &bare.display().to_string(), "rev-parse", "main"]);
    assert_eq!(before_bare_head.trim(), after_bare_head.trim());
    assert!(night.results.contains("corpora=local (t3 no-publish)"));
    assert!(night.results.contains("not filed (t3 no-publish)"));
    assert_t3_crash_fd3_and_receipt(&stdout, &receipt_path);

    let _ = std::fs::remove_file(stand_in.join("calls"));
    let pub_out = job(
        &workspace,
        &stand_in,
        &[
            ("GOODFETCH_FUZZ_IN_T3", "1"),
            ("GOODFETCH_FUZZ_PUBLISH", "1"),
            ("GOODFETCH_FUZZ_MODE", "quick"),
            ("GOODFETCH_FUZZ_TARGET_SECONDS", "1"),
            ("GOODFETCH_FUZZ_REPOSITORY", &clone.display().to_string()),
        ],
    )
    .output()
    .unwrap();
    let pub_night = night_ended(&workspace, &stand_in, pub_out.status.code());
    assert_eq!(pub_night.code, Some(1), "{}", pub_night.log);
    assert_ne!(pub_night.calls_of("gh"), [] as [&str; 0]);
    let published_bare_head =
        workspace.git(&["-C", &bare.display().to_string(), "rev-parse", "main"]);
    assert_ne!(before_bare_head.trim(), published_bare_head.trim());
}
