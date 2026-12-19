//! The early `CrossCompile` guard step in the `T1` and full gate forms
//! (ADR 0135; spec #4185, issue 4195; restored to `quick` and `batch` on
//! 2026-11-30 23:45Z): proves `xtask gate steps` schedules `cross-compile` in
//! the `quick`, `batch`, `all`, and `changed` forms (and omits it in `docs`),
//! and proves `ci/cross-compile.sh` fails red when a `tests/it/` integration
//! binary, a benchmark target, or a Windows/musl target-gated module fails to
//! compile.
#![cfg(unix)]

use std::path::Path;
use std::process::Command;

use rstest::rstest;
use tempfile::TempDir;

use crate::common::helpers::value;
use crate::common::workspace::{Workspace, repo_root};

fn minimal_workspace(
    lib_rs: &str,
    main_rs: &str,
    it_rs: &str,
    bench_rs: &str,
    example_rs: &str,
) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let write = |rel: &str, content: &str| {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    write(
        "Cargo.toml",
        r#"[workspace]
members = ["sample"]
resolver = "3"
"#,
    );
    write(
        "sample/Cargo.toml",
        r#"[package]
name = "sample"
version = "0.0.0"
edition = "2024"

[[bench]]
name = "sample_bench"
harness = false
"#,
    );
    write("sample/src/lib.rs", lib_rs);
    write("sample/src/main.rs", main_rs);
    write("sample/tests/it.rs", it_rs);
    write("sample/benches/sample_bench.rs", bench_rs);
    write("sample/examples/sample_example.rs", example_rs);
    dir
}

fn run_cross_compile(workspace: &Path) -> std::process::Output {
    let script = repo_root().join("ci/cross-compile.sh");
    Command::new("bash")
        .arg(script)
        .current_dir(workspace)
        .env("GOODFETCH_CROSS_COMPILE_DIRECT", "1")
        .env("CARGO_TARGET_DIR", workspace.join("target"))
        .env_remove("CI")
        .env_remove("GOODFETCH_GATE_TIMING_FILE")
        .output()
        .expect("run ci/cross-compile.sh")
}

#[rstest]
#[case::quick("quick")]
#[case::t2("t2")]
#[case::batch("batch")]
#[case::all("all")]
#[case::changed("changed")]
fn gate_steps_include_cross_compile_before_lint(#[case] form: &str) {
    let workspace = Workspace::from_fixture("empty");

    let outcome = workspace.xtask(&["gate", "steps", "--form", form]);
    assert_eq!(outcome.code, 0, "form {form}: {}", outcome.stderr);
    let steps_raw = value(&outcome, "steps");
    let steps: Vec<&str> = steps_raw.split(' ').collect();
    let cross = steps
        .iter()
        .position(|step| *step == "cross-compile")
        .unwrap_or_else(|| panic!("form {form} missing cross-compile: {steps:?}"));
    let lint = steps
        .iter()
        .position(|step| *step == "lint")
        .unwrap_or_else(|| panic!("form {form} missing lint: {steps:?}"));
    assert!(
        cross < lint,
        "cross-compile must run before lint in form {form}: {steps:?}"
    );
    assert_eq!(value(&outcome, "cross-compile.just"), "cross-compile");
    assert_eq!(
        value(&outcome, "cross-compile.stage"),
        "quick-and-lint",
        "cross-compile must share the keep-going quick-and-lint stage in form {form}"
    );
    assert_eq!(
        value(&outcome, "lint.stage"),
        "quick-and-lint",
        "lint must share the keep-going quick-and-lint stage in form {form}"
    );
}

#[test]
fn gate_steps_omit_cross_compile_in_docs_form() {
    let workspace = Workspace::from_fixture("empty");

    let docs = workspace.xtask(&["gate", "steps", "--form", "docs"]);
    assert_eq!(docs.code, 0, "{}", docs.stderr);
    let docs_raw = value(&docs, "steps");
    let docs_steps: Vec<&str> = docs_raw.split(' ').collect();
    assert!(
        !docs_steps.contains(&"cross-compile"),
        "docs form must not run cross-compile: {docs_steps:?}"
    );
}

#[test]
fn cross_compile_passes_on_clean_workspace() {
    let workspace = minimal_workspace(
        r#"
pub fn answer() -> u32 { 42 }

#[cfg(windows)]
pub fn windows_only() -> u32 { 1 }

#[cfg(target_env = "musl")]
pub fn musl_only() -> u32 { 2 }
"#,
        "fn main() { let _ = sample::answer(); }\n",
        "#[test]\nfn it_compiles() { assert_eq!(sample::answer(), 42); }\n",
        "fn main() { let _ = sample::answer(); }\n",
        "fn main() { let _ = sample::answer(); }\n",
    );

    let output = run_cross_compile(workspace.path());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "expected clean workspace to pass\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !stdout.contains("== cross-compile[host-check]:"),
        "redundant host-check must be removed:\n{stdout}"
    );
    assert!(
        !stdout.contains("== cross-compile[benches]:"),
        "no-op benches subcheck must be removed:\n{stdout}"
    );
    let markers = [
        "== cross-compile[host-tests]:",
        "== cross-compile[host-benches-examples]:",
        "== cross-compile[linux-musl]:",
        "== cross-compile[windows]:",
    ];
    let positions: Vec<usize> = markers
        .iter()
        .map(|marker| {
            stdout
                .find(marker)
                .unwrap_or_else(|| panic!("missing `{marker}` in stdout:\n{stdout}"))
        })
        .collect();
    for pair in positions.windows(2) {
        assert!(
            pair[0] < pair[1],
            "cross-compile sub-checks must appear in deterministic order: {positions:?}\n{stdout}"
        );
    }
}

#[test]
fn cross_compile_emits_named_phase_timings_with_start_and_end_epochs() {
    let workspace = minimal_workspace(
        "pub fn answer() -> u32 { 42 }\n",
        "fn main() { let _ = sample::answer(); }\n",
        "#[test]\nfn it_compiles() { assert_eq!(sample::answer(), 42); }\n",
        "fn main() { let _ = sample::answer(); }\n",
        "fn main() { let _ = sample::answer(); }\n",
    );
    let timing_file = workspace.path().join("timing.tsv");
    let script = repo_root().join("ci/cross-compile.sh");
    let output = Command::new("bash")
        .arg(script)
        .current_dir(workspace.path())
        .env("GOODFETCH_CROSS_COMPILE_DIRECT", "1")
        .env("CARGO_TARGET_DIR", workspace.path().join("target"))
        .env("GOODFETCH_GATE_TIMING_FILE", &timing_file)
        .env_remove("CI")
        .output()
        .expect("run ci/cross-compile.sh");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let raw = std::fs::read_to_string(&timing_file).expect("timing file written");
    let mut seen: Vec<(String, String)> = Vec::new();
    for line in raw.lines().filter(|l| l.starts_with("phase\t")) {
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 7, "expected 7 TSV columns in `{line}`");
        let t0: u64 = cols[4].parse().expect("start epoch");
        let t1: u64 = cols[5].parse().expect("end epoch");
        assert!(t1 >= t0, "end epoch < start epoch in `{line}`");
        seen.push((cols[1].to_owned(), cols[6].to_owned()));
    }
    for (phase, name) in [
        ("link", "host-tests"),
        ("compile", "host-benches-examples"),
        ("compile", "linux-musl"),
        ("compile", "windows"),
    ] {
        assert!(
            seen.iter().any(|(p, n)| p == phase && n == name),
            "missing ({phase}, {name}) in {seen:?}"
        );
    }
    for removed in ["host-check", "benches"] {
        assert!(
            !seen.iter().any(|(_, n)| n == removed),
            "removed subcheck `{removed}` still emitted in {seen:?}"
        );
    }
}

fn run_logged_cargo_cross_compile(
    root: &Path,
    path_env: &std::ffi::OsStr,
    cargo_log: &Path,
    ci: Option<&str>,
) -> Vec<String> {
    let _ = std::fs::remove_file(cargo_log);
    let mut command = Command::new("bash");
    command
        .arg(repo_root().join("ci/cross-compile.sh"))
        .current_dir(root)
        .env("PATH", path_env)
        .env("GOODFETCH_CROSS_COMPILE_DIRECT", "1")
        .env("GOODFETCH_CROSS_COMPILE_SERIAL", "1")
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env_remove("GOODFETCH_GATE_TIMING_FILE");
    match ci {
        Some(value) => {
            command.env("CI", value);
        }
        None => {
            command.env_remove("CI");
        }
    }
    let out = command.output().expect("run ci/cross-compile.sh");
    assert!(
        out.status.success(),
        "run (CI={ci:?}) failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read_to_string(cargo_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn cross_compile_aligns_host_tests_profile_with_ci_env() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = minimal_workspace(
        "pub fn answer() -> u32 { 42 }\n",
        "fn main() {}\n",
        "#[test]\nfn ok() {}\n",
        "fn main() {}\n",
        "fn main() {}\n",
    );
    let root = dir.path();
    let stand_in = root.join("stand-in");
    std::fs::create_dir_all(&stand_in).unwrap();
    let cargo_log = root.join("cargo.log");
    let write_exec = |path: &Path, body: &str| {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    write_exec(
        &stand_in.join("cargo"),
        &format!(
            "#!/bin/sh\necho \"$*\" >>\"{}\"\nexit 0\n",
            cargo_log.display()
        ),
    );
    write_exec(
        &stand_in.join("rustc"),
        "#!/bin/sh\necho 'rustc 1.90.0 (test)'\n",
    );
    let path_env = std::env::join_paths(
        std::iter::once(stand_in).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    // 1. Local run (CI unset): default test profile, host-tests before host-benches-examples.
    let local_calls = run_logged_cargo_cross_compile(root, &path_env, &cargo_log, None);
    assert_eq!(
        local_calls.len(),
        4,
        "expected 4 cargo calls: {local_calls:?}"
    );
    assert!(
        local_calls[0].starts_with("test ")
            && local_calls[0].contains("--no-run")
            && !local_calls[0].contains("--profile"),
        "local host-tests should omit --profile: {:?}",
        local_calls[0]
    );
    assert!(
        local_calls[1].starts_with("check ")
            && local_calls[1].contains("--benches")
            && local_calls[1].contains("--examples"),
        "second call must be host-benches-examples: {:?}",
        local_calls[1]
    );

    // 2. CI run (CI=1): host-tests uses --profile ci-test.
    let ci_calls = run_logged_cargo_cross_compile(root, &path_env, &cargo_log, Some("1"));
    assert_eq!(ci_calls.len(), 4, "expected 4 cargo calls: {ci_calls:?}");
    assert!(
        ci_calls[0].starts_with("test ")
            && ci_calls[0].contains("--profile ci-test")
            && ci_calls[0].contains("--no-run"),
        "CI=1 host-tests must pass --profile ci-test: {:?}",
        ci_calls[0]
    );
}

#[rstest]
#[case::lib_error(
    "pub fn answer() -> u32 { \"not a u32\" }\n",
    "fn main() {}\n",
    "#[test]\nfn ok() {}\n",
    "fn main() {}\n",
    "fn main() {}\n"
)]
#[case::bin_error(
    "pub fn answer() -> u32 { 42 }\n",
    "fn main() { let _: u32 = \"not a u32\"; }\n",
    "#[test]\nfn ok() {}\n",
    "fn main() {}\n",
    "fn main() {}\n"
)]
#[case::integration_test_error(
    "pub fn answer() -> u32 { 42 }\n",
    "fn main() {}\n",
    "#[test]\nfn broken_it() { let _: u32 = \"not a u32\"; }\n",
    "fn main() {}\n",
    "fn main() {}\n"
)]
#[case::benchmark_error(
    "pub fn answer() -> u32 { 42 }\n",
    "fn main() {}\n",
    "#[test]\nfn ok() {}\n",
    "fn main() { let _: u32 = \"not a u32\"; }\n",
    "fn main() {}\n"
)]
#[case::example_error(
    "pub fn answer() -> u32 { 42 }\n",
    "fn main() {}\n",
    "#[test]\nfn ok() {}\n",
    "fn main() {}\n",
    "fn main() { let _: u32 = \"not a u32\"; }\n"
)]
#[case::windows_target_gated_error(
    "pub fn answer() -> u32 { 42 }\n#[cfg(windows)]\npub fn broken_win() -> u32 { \"not a u32\" }\n",
    "fn main() {}\n",
    "#[test]\nfn ok() {}\n",
    "fn main() {}\n",
    "fn main() {}\n"
)]
#[case::musl_target_gated_error(
    "pub fn answer() -> u32 { 42 }\n#[cfg(target_env = \"musl\")]\npub fn broken_musl() -> u32 { \"not a u32\" }\n",
    "fn main() {}\n",
    "#[test]\nfn ok() {}\n",
    "fn main() {}\n",
    "fn main() {}\n"
)]
fn cross_compile_fails_on_planted_compile_errors(
    #[case] lib_rs: &str,
    #[case] main_rs: &str,
    #[case] it_rs: &str,
    #[case] bench_rs: &str,
    #[case] example_rs: &str,
) {
    let workspace = minimal_workspace(lib_rs, main_rs, it_rs, bench_rs, example_rs);

    let output = run_cross_compile(workspace.path());
    assert!(
        !output.status.success(),
        "expected planted compile error to fail cross-compile\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

struct StampFixture {
    dir: TempDir,
    stand_in: std::path::PathBuf,
    xdg_data: std::path::PathBuf,
    xdg_cache: std::path::PathBuf,
    home_dir: std::path::PathBuf,
    xwin_cache: std::path::PathBuf,
    docker_digest: std::path::PathBuf,
    docker_run_args: std::path::PathBuf,
    zig_ver_file: std::path::PathBuf,
}

impl StampFixture {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = minimal_workspace(
            "pub fn answer() -> u32 { 42 }\n",
            "fn main() {}\n",
            "#[test]\nfn ok() {}\n",
            "fn main() {}\n",
            "fn main() {}\n",
        );
        let root = dir.path();
        let stand_in = root.join("stand-in");
        std::fs::create_dir_all(&stand_in).unwrap();

        let write_exec = |path: &Path, body: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };

        write_exec(&stand_in.join("cargo"), "#!/bin/sh\nexit 0\n");
        write_exec(
            &stand_in.join("rustc"),
            "#!/bin/sh\necho 'rustc 1.90.0 (test)'\n",
        );
        write_exec(
            &stand_in.join("uname"),
            "#!/bin/sh\ncase \"$1\" in\n  -s) echo Linux ;;\n  -m) echo x86_64 ;;\n  *) echo Linux ;;\nesac\n",
        );

        let docker_digest = root.join("docker-digest");
        std::fs::write(&docker_digest, "sha256:digest-v1\n").unwrap();
        let docker_run_args = root.join("docker-run-args");
        write_exec(
            &stand_in.join("docker"),
            &format!(
                "#!/bin/sh\ncase \"$1\" in\n  info) exit 0 ;;\n  image)\n    shift\n    if [ \"$1\" = \"inspect\" ]; then\n      for arg in \"$@\"; do\n        case \"$arg\" in\n          *'{{{{.Id}}}}'*) cat \"{}\"; exit 0 ;;\n        esac\n      done\n      exit 0\n    fi ;;\n  run)\n    shift\n    : >\"{}\"\n    for arg in \"$@\"; do\n      printf '%s\\n' \"$arg\" >>\"{}\"\n    done\n    exit 0 ;;\nesac\nexit 0\n",
                docker_digest.display(),
                docker_run_args.display(),
                docker_run_args.display(),
            ),
        );

        let toolchain_text =
            std::fs::read_to_string(repo_root().join("ci/musl/toolchain.sh")).unwrap();
        let extract_var = |name: &str| -> String {
            toolchain_text
                .lines()
                .find_map(|l| l.strip_prefix(&format!("export {name}=")))
                .unwrap()
                .trim()
                .to_owned()
        };
        let xdg_data = root.join("xdg-data");
        let xdg_cache = root.join("xdg-cache");
        let home_dir = root.join("home");
        std::fs::create_dir_all(&xdg_cache).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        let musl_tc = xdg_data.join(format!(
            "goodfetch/musl-toolchain/zig-{}-cargo-zigbuild-{}",
            extract_var("ZIG_VERSION"),
            extract_var("CARGO_ZIGBUILD_VERSION")
        ));
        let zig_ver_file = root.join("zig-ver");
        std::fs::write(&zig_ver_file, "0.17.1-v1\n").unwrap();
        write_exec(
            &musl_tc.join("zig/zig"),
            &format!("#!/bin/sh\ncat \"{}\"\n", zig_ver_file.display()),
        );
        write_exec(
            &musl_tc.join("bin/cargo-zigbuild"),
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'cargo-zigbuild 0.24.1'; fi\nexit 0\n",
        );

        let xwin_cache = root.join("xwin-cache");
        std::fs::create_dir_all(xwin_cache.join("xwin")).unwrap();
        std::fs::write(
            xwin_cache.join("xwin/DONE"),
            b"arches=x86_64\nsdk=10.0.22621\n",
        )
        .unwrap();

        Self {
            dir,
            stand_in,
            xdg_data,
            xdg_cache,
            home_dir,
            xwin_cache,
            docker_digest,
            docker_run_args,
            zig_ver_file,
        }
    }

    fn run_with_env(&self, extra_env: &[(&str, Option<&str>)]) -> std::process::Output {
        let _ = std::fs::remove_file(&self.docker_run_args);
        let path_env = std::env::join_paths(
            std::iter::once(self.stand_in.clone())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let mut cmd = Command::new("bash");
        cmd.arg(repo_root().join("ci/cross-compile.sh"))
            .current_dir(self.dir.path())
            .env("PATH", &path_env)
            .env("HOME", &self.home_dir)
            .env("XDG_DATA_HOME", &self.xdg_data)
            .env("XDG_CACHE_HOME", &self.xdg_cache)
            .env("GOODFETCH_XWIN_CACHE", &self.xwin_cache)
            .env("CARGO_TARGET_DIR", self.dir.path().join("target"))
            .env_remove("GOODFETCH_CROSS_COMPILE_DIRECT")
            .env_remove("GOODFETCH_GATE_TIMING_FILE")
            .env_remove("GOODFETCH_WINDOWS_SCCACHE")
            .env_remove("GOODFETCH_WINDOWS_SCCACHE_DIR")
            .env_remove("GOODFETCH_WINDOWS_SCCACHE_SIZE");
        for (k, v) in extra_env {
            match v {
                Some(val) => {
                    cmd.env(k, val);
                }
                None => {
                    cmd.env_remove(k);
                }
            }
        }
        cmd.output().expect("run ci/cross-compile.sh")
    }

    fn run(&self) -> std::process::Output {
        self.run_with_env(&[])
    }

    fn docker_args(&self) -> Vec<String> {
        std::fs::read_to_string(&self.docker_run_args)
            .expect("docker run args recorded")
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

#[test]
fn cross_compile_stamp_invalidation_empties_only_mutated_target_directory() {
    let fixture = StampFixture::new();
    let root = fixture.dir.path();

    let out = fixture.run();
    assert!(
        out.status.success(),
        "initial run failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let musl_sentinel = root.join("target/musl-check/sentinel");
    let win_sentinel = root.join("target/windows-check/sentinel");
    let host_sentinel = root.join("target/debug/sentinel");
    let kennel_sentinel = root.join("target/aarch64-apple-darwin/sentinel");
    for s in [
        &musl_sentinel,
        &win_sentinel,
        &host_sentinel,
        &kennel_sentinel,
    ] {
        std::fs::create_dir_all(s.parent().unwrap()).unwrap();
        std::fs::write(s, b"keep").unwrap();
    }

    // Unchanged inputs preserve all sentinels.
    assert!(fixture.run().status.success());
    assert!(musl_sentinel.exists());
    assert!(win_sentinel.exists());
    assert!(host_sentinel.exists());
    assert!(kennel_sentinel.exists());

    // Mutate musl zig version -> empties ONLY musl-check dir.
    std::fs::write(&fixture.zig_ver_file, "0.17.1-v2\n").unwrap();
    assert!(fixture.run().status.success());
    assert!(!musl_sentinel.exists());
    assert!(win_sentinel.exists());
    assert!(host_sentinel.exists());
    assert!(kennel_sentinel.exists());

    // Mutate Windows container digest -> empties ONLY windows-check.
    std::fs::write(&musl_sentinel, b"keep").unwrap();
    std::fs::write(&fixture.docker_digest, "sha256:digest-v2\n").unwrap();
    assert!(fixture.run().status.success());
    assert!(musl_sentinel.exists());
    assert!(!win_sentinel.exists());
    assert!(host_sentinel.exists());
    assert!(kennel_sentinel.exists());

    // Mutate xwin SDK cache xwin/DONE (real cargo-xwin marker) -> empties ONLY windows-check.
    std::fs::write(&win_sentinel, b"keep").unwrap();
    std::fs::write(
        fixture.xwin_cache.join("xwin/DONE"),
        b"arches=x86_64\nsdk=10.0.26100\n",
    )
    .unwrap();
    assert!(fixture.run().status.success());
    assert!(musl_sentinel.exists());
    assert!(!win_sentinel.exists());
    assert!(host_sentinel.exists());
    assert!(kennel_sentinel.exists());

    // Musl stamp lives under target/musl-check and includes Zig archive SHA-256 hashes.
    let musl_stamp_text =
        std::fs::read_to_string(root.join("target/musl-check/.goodfetch-input-stamp")).unwrap();
    assert!(
        musl_stamp_text.contains("zig_sha_x86_64=") && musl_stamp_text.contains("zig_sha_aarch64="),
        "musl stamp missing Zig archive SHA-256s:\n{musl_stamp_text}"
    );
}

fn install_stand_in_cargo(root: &Path, cargo_script: &str) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt as _;

    let stand_in = root.join("stand-in");
    std::fs::create_dir_all(&stand_in).unwrap();
    for (name, body) in [
        ("cargo", cargo_script),
        ("rustc", "#!/bin/sh\necho 'rustc 1.90.0 (test)'\n"),
    ] {
        let path = stand_in.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::env::join_paths(
        std::iter::once(stand_in).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap()
}

fn assert_markers_in_order(stdout: &str, markers: &[&str]) {
    let positions: Vec<usize> = markers
        .iter()
        .map(|m| {
            stdout
                .find(m)
                .unwrap_or_else(|| panic!("missing `{m}` in stdout:\n{stdout}"))
        })
        .collect();
    for pair in positions.windows(2) {
        assert!(
            pair[0] < pair[1],
            "markers out of deterministic order: {positions:?}\n{stdout}"
        );
    }
}

fn parallel_barrier_cargo_script(records: &Path, barrier: &Path) -> String {
    format!(
        r#"#!/bin/sh
set -eu
lane="host"
for arg in "$@"; do
  case "$arg" in
    *musl*) lane="musl" ;;
    *windows*) lane="windows" ;;
  esac
done
printf '%s\t%s\t%s\n' "$lane" "${{CARGO_BUILD_JOBS:-}}" "${{CARGO_TARGET_DIR:-}}" >>"{records}/$lane.tsv"
if [ "$1" = "test" ] || [ "$lane" != "host" ]; then
  : >"{barrier}/$lane.started"
  waited=0
  while [ ! -f "{barrier}/host.started" ] || [ ! -f "{barrier}/musl.started" ] || [ ! -f "{barrier}/windows.started" ]; do
    sleep 0.05
    waited=$((waited + 1))
    if [ "$waited" -ge 100 ]; then
      echo "barrier timeout waiting for parallel lanes" >&2
      exit 99
    fi
  done
fi
echo "lane-output:$lane:$1"
"#,
        records = records.display(),
        barrier = barrier.display(),
    )
}

#[test]
fn cross_compile_parallel_splits_budget_overlaps_and_orders_output() {
    let dir = minimal_workspace(
        "pub fn answer() -> u32 { 42 }\n",
        "fn main() {}\n",
        "#[test]\nfn ok() {}\n",
        "fn main() {}\n",
        "fn main() {}\n",
    );
    let root = dir.path();
    let barrier = root.join("barrier");
    let records = root.join("records");
    std::fs::create_dir_all(&barrier).unwrap();
    std::fs::create_dir_all(&records).unwrap();

    let cargo_script = parallel_barrier_cargo_script(&records, &barrier);
    let path_env = install_stand_in_cargo(root, &cargo_script);
    let timing_file = root.join("timing.tsv");
    let out = Command::new("bash")
        .arg(repo_root().join("ci/cross-compile.sh"))
        .current_dir(root)
        .env("PATH", &path_env)
        .env("GOODFETCH_CROSS_COMPILE_DIRECT", "1")
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env("CARGO_BUILD_JOBS", "12")
        .env("GOODFETCH_GATE_TIMING_FILE", &timing_file)
        .env_remove("GOODFETCH_CROSS_COMPILE_SERIAL")
        .env_remove("CI")
        .output()
        .expect("run parallel cross-compile");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "parallel cross-compile failed:\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let read_jobs = |lane: &str| -> (usize, String) {
        let content = std::fs::read_to_string(records.join(format!("{lane}.tsv"))).unwrap();
        let cols: Vec<&str> = content.lines().next().unwrap().split('\t').collect();
        (cols[1].parse().unwrap(), cols[2].to_owned())
    };
    let (host_jobs, host_target) = read_jobs("host");
    let (musl_jobs, musl_target) = read_jobs("musl");
    let (win_jobs, _) = read_jobs("windows");
    assert_eq!((host_jobs, musl_jobs, win_jobs), (6, 3, 3));
    assert!(musl_target.ends_with("/musl-check"), "{musl_target}");
    assert!(!host_target.ends_with("/musl-check"), "{host_target}");

    assert_markers_in_order(
        &stdout,
        &[
            "== cross-compile[host-tests]:",
            "== cross-compile[host-benches-examples]:",
            "== cross-compile[linux-musl]:",
            "== cross-compile[windows]:",
        ],
    );

    let raw = std::fs::read_to_string(&timing_file).unwrap();
    let phases: Vec<(String, u64, u64)> = raw
        .lines()
        .filter(|l| l.starts_with("phase\t"))
        .map(|line| {
            let cols: Vec<&str> = line.split('\t').collect();
            assert_eq!(cols.len(), 7, "malformed TSV row: `{line}`");
            let t0: u64 = cols[4].parse().unwrap();
            let t1: u64 = cols[5].parse().unwrap();
            assert!(t1 >= t0);
            (cols[6].to_owned(), t0, t1)
        })
        .collect();
    assert_eq!(phases.len(), 4, "expected 4 phase rows: {phases:?}");
    let span = |name: &str| -> (u64, u64) {
        phases
            .iter()
            .find(|p| p.0 == name)
            .map(|p| (p.1, p.2))
            .unwrap()
    };
    let (h0, h1) = span("host-tests");
    let (m0, m1) = span("linux-musl");
    let (w0, w1) = span("windows");
    assert!(
        h0.max(m0).max(w0) <= h1.min(m1).min(w1),
        "expected overlapping wall-clock intervals: {phases:?}"
    );
}

#[rstest]
#[case::budget_under_six("4", None)]
#[case::serial_override("12", Some("1"))]
fn cross_compile_falls_back_to_serial(#[case] jobs: &str, #[case] serial_env: Option<&str>) {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = minimal_workspace(
        "pub fn answer() -> u32 { 42 }\n",
        "fn main() {}\n",
        "#[test]\nfn ok() {}\n",
        "fn main() {}\n",
        "fn main() {}\n",
    );
    let root = dir.path();
    let stand_in = root.join("stand-in");
    let active_lock = root.join("active.lock");
    let jobs_log = root.join("jobs.log");
    std::fs::create_dir_all(&stand_in).unwrap();

    // Fails immediately if two invocations ever run concurrently.
    let cargo_script = format!(
        r#"#!/bin/sh
set -eu
if ! mkdir "{lock}" 2>/dev/null; then
  echo "overlap detected in serial mode" >&2
  exit 88
fi
trap 'rmdir "{lock}"' EXIT
printf '%s\n' "${{CARGO_BUILD_JOBS:-}}" >>"{jobs_log}"
sleep 0.05
"#,
        lock = active_lock.display(),
        jobs_log = jobs_log.display(),
    );
    std::fs::write(stand_in.join("cargo"), cargo_script).unwrap();
    std::fs::set_permissions(
        stand_in.join("cargo"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::write(
        stand_in.join("rustc"),
        "#!/bin/sh\necho 'rustc 1.90.0 (test)'\n",
    )
    .unwrap();
    std::fs::set_permissions(
        stand_in.join("rustc"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    let path_env = std::env::join_paths(
        std::iter::once(stand_in).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let timing_file = root.join("timing.tsv");
    let mut cmd = Command::new("bash");
    cmd.arg(repo_root().join("ci/cross-compile.sh"))
        .current_dir(root)
        .env("PATH", &path_env)
        .env("GOODFETCH_CROSS_COMPILE_DIRECT", "1")
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env("CARGO_BUILD_JOBS", jobs)
        .env("GOODFETCH_GATE_TIMING_FILE", &timing_file)
        .env_remove("CI");
    match serial_env {
        Some(v) => {
            cmd.env("GOODFETCH_CROSS_COMPILE_SERIAL", v);
        }
        None => {
            cmd.env_remove("GOODFETCH_CROSS_COMPILE_SERIAL");
        }
    }
    let out = cmd.output().expect("run serial cross-compile");
    assert!(
        out.status.success(),
        "serial fallback failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let recorded_jobs: Vec<String> = std::fs::read_to_string(&jobs_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(recorded_jobs, vec![jobs; 4]);

    let raw = std::fs::read_to_string(&timing_file).unwrap();
    let intervals: Vec<(u64, u64)> = raw
        .lines()
        .filter(|l| l.starts_with("phase\t"))
        .map(|l| {
            let cols: Vec<&str> = l.split('\t').collect();
            (cols[4].parse().unwrap(), cols[5].parse().unwrap())
        })
        .collect();
    assert_eq!(intervals.len(), 4);
    for pair in intervals.windows(2) {
        assert!(
            pair[0].1 <= pair[1].0,
            "serial intervals must be non-overlapping: {intervals:?}"
        );
    }
}

#[test]
fn cross_compile_parallel_keep_going_reports_remaining_lanes_on_musl_failure() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = minimal_workspace(
        "pub fn answer() -> u32 { 42 }\n",
        "fn main() {}\n",
        "#[test]\nfn ok() {}\n",
        "fn main() {}\n",
        "fn main() {}\n",
    );
    let root = dir.path();
    let stand_in = root.join("stand-in");
    std::fs::create_dir_all(&stand_in).unwrap();
    let cargo_script = r#"#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    *musl*) echo "planted musl failure" >&2; exit 1 ;;
  esac
done
exit 0
"#;
    std::fs::write(stand_in.join("cargo"), cargo_script).unwrap();
    std::fs::set_permissions(
        stand_in.join("cargo"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::write(
        stand_in.join("rustc"),
        "#!/bin/sh\necho 'rustc 1.90.0 (test)'\n",
    )
    .unwrap();
    std::fs::set_permissions(
        stand_in.join("rustc"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    let path_env = std::env::join_paths(
        std::iter::once(stand_in).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let timing_file = root.join("timing.tsv");
    let out = Command::new("bash")
        .arg(repo_root().join("ci/cross-compile.sh"))
        .current_dir(root)
        .env("PATH", &path_env)
        .env("GOODFETCH_CROSS_COMPILE_DIRECT", "1")
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env("CARGO_BUILD_JOBS", "12")
        .env("GOODFETCH_GATE_TIMING_FILE", &timing_file)
        .env_remove("GOODFETCH_CROSS_COMPILE_SERIAL")
        .env_remove("CI")
        .output()
        .expect("run parallel keep-going cross-compile");
    assert!(!out.status.success(), "expected failure on musl error");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("linux-musl"),
        "stderr must name failing linux-musl lane:\n{stderr}"
    );
    for marker in [
        "== cross-compile[host-tests]:",
        "== cross-compile[host-benches-examples]:",
        "== cross-compile[linux-musl]:",
        "== cross-compile[windows]:",
    ] {
        assert!(stdout.contains(marker), "missing {marker} in:\n{stdout}");
    }
    let raw = std::fs::read_to_string(&timing_file).unwrap();
    let results: Vec<(String, String)> = raw
        .lines()
        .filter(|l| l.starts_with("phase\t"))
        .map(|l| {
            let cols: Vec<&str> = l.split('\t').collect();
            (cols[6].to_owned(), cols[3].to_owned())
        })
        .collect();
    assert_eq!(
        results,
        vec![
            ("host-tests".to_owned(), "0".to_owned()),
            ("host-benches-examples".to_owned(), "0".to_owned()),
            ("linux-musl".to_owned(), "1".to_owned()),
            ("windows".to_owned(), "0".to_owned()),
        ]
    );
}

#[test]
fn cross_compile_musl_check_is_preserved_and_sweepable() {
    let registry_path = repo_root().join("ci/preserved-target-dirs.txt");
    let content = std::fs::read_to_string(&registry_path).unwrap();
    let entries: Vec<&str> = content
        .lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .filter(|line| !line.is_empty())
        .collect();
    assert!(
        entries.contains(&"musl-check"),
        "ci/preserved-target-dirs.txt must include musl-check: {entries:?}"
    );

    // Confirm `xtask sweep-target` discovers profile folders under
    // `target/musl-check/<triple>/debug` (depth 3 <= MAX_DEPTH = 4).
    let workspace = Workspace::from_fixture("empty");
    let profile = workspace
        .path()
        .join("target/musl-check/x86_64-unknown-linux-musl/debug");
    let dep = profile.join("deps/libstale-0123456789abcdef.rlib");
    let fp = profile.join(".fingerprint/stale-0123456789abcdef/dep-lib-stale");
    std::fs::create_dir_all(dep.parent().unwrap()).unwrap();
    std::fs::create_dir_all(fp.parent().unwrap()).unwrap();
    std::fs::write(&dep, b"artifact").unwrap();
    std::fs::write(&fp, b"fingerprint").unwrap();

    // Backdate files past 48h so sweep-target considers them unused.
    let old = std::time::SystemTime::now() - std::time::Duration::from_hours(72);
    let times = std::fs::FileTimes::new()
        .set_accessed(old)
        .set_modified(old);
    for path in [&dep, &fp] {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(times)
            .unwrap();
    }

    let out = workspace.xtask(&[
        "sweep-target",
        "--target",
        "target",
        "--unused-hours",
        "48",
        "--dry-run",
    ]);
    assert_eq!(out.code, 0, "sweep-target failed:\n{}", out.stderr);
    assert!(
        out.stdout.contains("libstale-0123456789abcdef.rlib")
            || out.stdout.contains("1 unit")
            || out.stdout.contains("stale-0123456789abcdef"),
        "expected sweep-target to discover stale unit under target/musl-check:\nstdout:\n{}\nstderr:\n{}",
        out.stdout,
        out.stderr
    );
}

#[test]
fn cross_compile_sigterm_terminates_parallel_lanes_cleanly() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = minimal_workspace(
        "pub fn answer() -> u32 { 42 }\n",
        "fn main() {}\n",
        "#[test]\nfn ok() {}\n",
        "fn main() {}\n",
        "fn main() {}\n",
    );
    let root = dir.path();
    let stand_in = root.join("stand-in");
    let pids_dir = root.join("pids");
    std::fs::create_dir_all(&stand_in).unwrap();
    std::fs::create_dir_all(&pids_dir).unwrap();

    let cargo_script = format!(
        r#"#!/bin/sh
sleep 60 &
child=$!
printf '%s\n' "$child" >"{pids}/$$.pid"
wait "$child"
"#,
        pids = pids_dir.display(),
    );
    std::fs::write(stand_in.join("cargo"), cargo_script).unwrap();
    std::fs::set_permissions(
        stand_in.join("cargo"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::write(
        stand_in.join("rustc"),
        "#!/bin/sh\necho 'rustc 1.90.0 (test)'\n",
    )
    .unwrap();
    std::fs::set_permissions(
        stand_in.join("rustc"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    let path_env = std::env::join_paths(
        std::iter::once(stand_in).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut child = Command::new("bash")
        .arg(repo_root().join("ci/cross-compile.sh"))
        .current_dir(root)
        .env("PATH", &path_env)
        .env("GOODFETCH_CROSS_COMPILE_DIRECT", "1")
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env("CARGO_BUILD_JOBS", "12")
        .env_remove("GOODFETCH_CROSS_COMPILE_SERIAL")
        .env_remove("CI")
        .spawn()
        .expect("spawn parallel cross-compile");

    // Wait until all 3 parallel lanes have spawned their sleep children.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut child_pids = Vec::new();
    while std::time::Instant::now() < deadline {
        child_pids = std::fs::read_dir(&pids_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|e| std::fs::read_to_string(e.path()).ok())
            .filter_map(|s| s.trim().parse::<u32>().ok())
            .collect();
        if child_pids.len() >= 3 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        child_pids.len() >= 3,
        "expected 3 parallel lane sleep children, got {child_pids:?}"
    );

    // Send SIGTERM to ci/cross-compile.sh and wait for exit.
    let kill_status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("send SIGTERM");
    assert!(kill_status.success());
    let status = child.wait().expect("wait for cross-compile");
    assert!(!status.success(), "terminated script must exit non-zero");

    // Verify zero orphan child processes remain alive.
    let reaped_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let alive: Vec<u32> = child_pids
            .iter()
            .copied()
            .filter(|pid| {
                Command::new("kill")
                    .args(["-0", &pid.to_string()])
                    .status()
                    .is_ok_and(|s| s.success())
            })
            .collect();
        if alive.is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < reaped_deadline,
            "orphan child processes survived SIGTERM: {alive:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn assert_pinned_sccache_containerfile() -> String {
    let containerfile =
        std::fs::read_to_string(repo_root().join("ci/windows/Containerfile")).unwrap();
    let sccache_ver = containerfile
        .lines()
        .find_map(|l| l.strip_prefix("ARG SCCACHE_VERSION="))
        .expect("ci/windows/Containerfile must pin ARG SCCACHE_VERSION=");
    assert_ne!(sccache_ver, "");
    let sccache_sha = containerfile
        .lines()
        .find_map(|l| l.strip_prefix("ARG SCCACHE_SHA256="))
        .expect("ci/windows/Containerfile must pin ARG SCCACHE_SHA256=");
    assert_eq!(
        sccache_sha.len(),
        64,
        "SCCACHE_SHA256 must be a 64-char hex digest, got `{sccache_sha}`"
    );
    assert!(
        sccache_sha.chars().all(|c| c.is_ascii_hexdigit()),
        "SCCACHE_SHA256 must be hex, got `{sccache_sha}`"
    );
    assert!(
        containerfile.contains("sha256sum -c -"),
        "ci/windows/Containerfile must verify SCCACHE_SHA256 with sha256sum -c -"
    );
    sccache_ver.to_owned()
}

#[test]
fn cross_compile_windows_mounts_dedicated_sccache_and_respects_opt_out() {
    let sccache_ver = assert_pinned_sccache_containerfile();
    let fixture = StampFixture::new();
    let root = fixture.dir.path();

    // 1. Default run mounts dedicated XDG sccache-windows dir, sets env, never uses host sccache or --network=host.
    let out = fixture.run();
    assert!(
        out.status.success(),
        "default windows run failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let args = fixture.docker_args();
    let default_cache_real =
        std::fs::canonicalize(fixture.xdg_cache.join("goodfetch/sccache-windows")).unwrap();
    let expected_mount = format!("{}:/var/tmp/sccache", default_cache_real.display());
    assert!(
        args.iter().any(|a| a == &expected_mount),
        "expected dedicated sccache mount `{expected_mount}` in {args:?}"
    );
    let host_sccache_dir = fixture.home_dir.join(".cache/sccache");
    assert!(
        !args
            .iter()
            .any(|a| a.contains(&host_sccache_dir.display().to_string()) || a == "--network=host"),
        "must never mount host ~/.cache/sccache or pass --network=host: {args:?}"
    );
    let workspace_real = std::fs::canonicalize(root).unwrap();
    for expected_env in [
        "RUSTC_WRAPPER=sccache".to_owned(),
        "SCCACHE_DIR=/var/tmp/sccache".to_owned(),
        "SCCACHE_CACHE_SIZE=15G".to_owned(),
        format!("SCCACHE_BASEDIRS={}", workspace_real.display()),
        "SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS=CARGO_MANIFEST_DIR,CARGO_MANIFEST_PATH,OUT_DIR,MIME_TYPES_GENERATED_PATH".to_owned(),
    ] {
        assert!(
            args.iter().any(|a| a == &expected_env),
            "missing `{expected_env}` in docker args: {args:?}"
        );
    }
    let container_cmd = args.last().expect("container command");
    assert!(
        container_cmd.contains("trap") && container_cmd.contains("sccache --stop-server"),
        "container command must stop sccache in an EXIT trap: `{container_cmd}`"
    );

    let win_stamp =
        std::fs::read_to_string(root.join("target/windows-check/.goodfetch-input-stamp")).unwrap();
    assert!(
        win_stamp.contains(&format!("sccache_pin={sccache_ver}")),
        "windows input stamp must record sccache_pin={sccache_ver}:\n{win_stamp}"
    );

    // 2. Explicit dir and size overrides are respected.
    let custom_dir = root.join("custom-win-sccache");
    let custom_dir_str = custom_dir.to_string_lossy().into_owned();
    let out = fixture.run_with_env(&[
        ("GOODFETCH_WINDOWS_SCCACHE_DIR", Some(&custom_dir_str)),
        ("GOODFETCH_WINDOWS_SCCACHE_SIZE", Some("8G")),
    ]);
    assert!(out.status.success());
    let custom_args = fixture.docker_args();
    let custom_real = std::fs::canonicalize(&custom_dir).unwrap();
    let custom_mount = format!("{}:/var/tmp/sccache", custom_real.display());
    assert!(
        custom_args.iter().any(|a| a == &custom_mount),
        "expected custom sccache mount `{custom_mount}` in {custom_args:?}"
    );
    assert!(
        custom_args.iter().any(|a| a == "SCCACHE_CACHE_SIZE=8G"),
        "expected custom cache size 8G in {custom_args:?}"
    );

    // 3. GOODFETCH_WINDOWS_SCCACHE=off omits the mount and RUSTC_WRAPPER cleanly.
    let out = fixture.run_with_env(&[("GOODFETCH_WINDOWS_SCCACHE", Some("off"))]);
    assert!(out.status.success());
    let off_args = fixture.docker_args();
    assert!(
        !off_args.iter().any(|a| a.contains("/var/tmp/sccache")),
        "GOODFETCH_WINDOWS_SCCACHE=off must omit /var/tmp/sccache mount: {off_args:?}"
    );
    assert!(
        !off_args.iter().any(|a| a.starts_with("RUSTC_WRAPPER=")),
        "GOODFETCH_WINDOWS_SCCACHE=off must omit RUSTC_WRAPPER: {off_args:?}"
    );
}

fn setup_windows_sh_fixture() -> (TempDir, std::ffi::OsString, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for rel in [
        "ci/windows.sh",
        "ci/container.sh",
        "ci/windows/Containerfile",
        "ci/windows/sccache-env.sh",
        "ci/windows/skips.toml",
    ] {
        let dst = root.join(rel);
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::fs::copy(repo_root().join(rel), &dst).unwrap_or_else(|e| panic!("copy {rel}: {e}"));
    }
    let write_exec = |path: &Path, body: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    write_exec(&root.join("ci/toxiproxy-fetch.sh"), "#!/bin/sh\nexit 0\n");
    write_exec(&root.join("ci/claude-code-fetch.sh"), "#!/bin/sh\nexit 0\n");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );

    let stand_in = root.join("stand-in");
    let docker_args_file = root.join("docker-args");
    write_exec(
        &stand_in.join("docker"),
        &format!(
            "#!/bin/sh\ncase \"$1\" in\n  info) exit 0 ;;\n  image) exit 0 ;;\n  run)\n    shift\n    : >\"{}\"\n    for arg in \"$@\"; do\n      printf '%s\\n' \"$arg\" >>\"{}\"\n    done\n    exit 0 ;;\nesac\nexit 0\n",
            docker_args_file.display(),
            docker_args_file.display(),
        ),
    );
    write_exec(&stand_in.join("uv"), "#!/bin/sh\nexit 0\n");
    let path_env = std::env::join_paths(
        std::iter::once(stand_in).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    (dir, path_env, docker_args_file)
}

#[test]
fn windows_sh_mounts_dedicated_sccache_and_respects_opt_out() {
    let (dir, path_env, docker_args_file) = setup_windows_sh_fixture();
    let root = dir.path();
    let xdg_cache = root.join("xdg-cache");
    let home_dir = root.join("home");
    std::fs::create_dir_all(&xdg_cache).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();

    let run_windows = |sccache_opt: Option<&str>| -> Vec<String> {
        let _ = std::fs::remove_file(&docker_args_file);
        let mut cmd = Command::new("bash");
        cmd.arg(root.join("ci/windows.sh"))
            .current_dir(root)
            .env("PATH", &path_env)
            .env("HOME", &home_dir)
            .env("XDG_CACHE_HOME", &xdg_cache)
            .env("GOODFETCH_XWIN_CACHE", root.join("xwin-cache"))
            .env("CARGO_TARGET_DIR", root.join("target"))
            .env_remove("GOODFETCH_WINDOWS_SCCACHE")
            .env_remove("GOODFETCH_WINDOWS_SCCACHE_DIR")
            .env_remove("GOODFETCH_WINDOWS_SCCACHE_SIZE");
        if let Some(v) = sccache_opt {
            cmd.env("GOODFETCH_WINDOWS_SCCACHE", v);
        }
        let out = cmd.output().expect("run ci/windows.sh");
        assert!(
            out.status.success(),
            "ci/windows.sh failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::read_to_string(&docker_args_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    };

    let on_args = run_windows(None);
    let default_cache_real =
        std::fs::canonicalize(xdg_cache.join("goodfetch/sccache-windows")).unwrap();
    let expected_mount = format!("{}:/var/tmp/sccache", default_cache_real.display());
    assert!(
        on_args.iter().any(|a| a == &expected_mount),
        "ci/windows.sh missing dedicated sccache mount `{expected_mount}`: {on_args:?}"
    );
    assert!(
        on_args.iter().any(|a| a == "RUSTC_WRAPPER=sccache"),
        "ci/windows.sh missing RUSTC_WRAPPER=sccache: {on_args:?}"
    );
    assert!(
        !on_args.iter().any(|a| a == "--network=host"),
        "ci/windows.sh must never pass --network=host: {on_args:?}"
    );

    let off_args = run_windows(Some("off"));
    assert!(
        !off_args.iter().any(|a| a.contains("/var/tmp/sccache")),
        "ci/windows.sh GOODFETCH_WINDOWS_SCCACHE=off must omit mount: {off_args:?}"
    );
    assert!(
        !off_args.iter().any(|a| a.starts_with("RUSTC_WRAPPER=")),
        "ci/windows.sh GOODFETCH_WINDOWS_SCCACHE=off must omit RUSTC_WRAPPER: {off_args:?}"
    );

    let windows_sh = std::fs::read_to_string(repo_root().join("ci/windows.sh")).unwrap();
    assert!(
        windows_sh.contains("trap 'sccache --stop-server >/dev/null 2>&1 || true' EXIT"),
        "ci/windows.sh in-container mode must stop sccache in an EXIT trap"
    );
}

fn two_crate_workspace(alpha_lib: &str, beta_lib: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let write = |rel: &str, content: &str| {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    write(
        "Cargo.toml",
        r#"[workspace]
members = ["alpha", "beta"]
resolver = "3"
"#,
    );
    write(
        "alpha/Cargo.toml",
        r#"[package]
name = "alpha"
version = "0.0.0"
edition = "2024"
"#,
    );
    write(
        "beta/Cargo.toml",
        r#"[package]
name = "beta"
version = "0.0.0"
edition = "2024"
"#,
    );
    write("alpha/src/lib.rs", alpha_lib);
    write("beta/src/lib.rs", beta_lib);
    dir
}

fn run_cross_compile_with_args(workspace: &Path, args: &[&str]) -> std::process::Output {
    let script = repo_root().join("ci/cross-compile.sh");
    Command::new("bash")
        .arg(script)
        .args(args)
        .current_dir(workspace)
        .env("GOODFETCH_CROSS_COMPILE_DIRECT", "1")
        .env("CARGO_TARGET_DIR", workspace.join("target"))
        .env_remove("CI")
        .env_remove("GOODFETCH_GATE_TIMING_FILE")
        .output()
        .expect("run ci/cross-compile.sh")
}

#[test]
fn cross_compile_scoped_packages_checks_selected_and_catches_planted_breaks() {
    let clean_alpha = r#"
pub fn alpha() -> u32 { 1 }
#[cfg(windows)]
pub fn alpha_win() -> u32 { 2 }
#[cfg(target_env = "musl")]
pub fn alpha_musl() -> u32 { 3 }
"#;
    let broken_beta = "pub fn beta() -> u32 { this_does_not_compile }\n";

    // 1. Scoped to `alpha` with `--skip-benches-examples` succeeds even when
    // untouched sibling `beta` does not compile, and omits `host-benches-examples`.
    let ws = two_crate_workspace(clean_alpha, broken_beta);
    let out = run_cross_compile_with_args(
        ws.path(),
        &["--packages", "alpha", "--skip-benches-examples"],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "scoped cross-compile for clean alpha failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stdout.contains("== cross-compile[host-benches-examples]:"),
        "expected host-benches-examples to be skipped:\n{stdout}"
    );
    assert!(
        stdout.contains("-p alpha") && stdout.contains("(scoped: alpha)"),
        "expected `-p alpha` and scoped summary:\n{stdout}"
    );

    // 2. Planted Windows-only compile break inside scoped `alpha` fails red.
    let broken_alpha_win = r"
pub fn alpha() -> u32 { 1 }
#[cfg(windows)]
pub fn alpha_win() -> u32 { windows_planted_break }
";
    std::fs::write(ws.path().join("alpha/src/lib.rs"), broken_alpha_win).unwrap();
    let out = run_cross_compile_with_args(
        ws.path(),
        &["--packages", "alpha", "--skip-benches-examples"],
    );
    assert!(
        !out.status.success(),
        "scoped cross-compile must fail on planted Windows break in alpha:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("windows"),
        "expected windows lane failure in stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2b. Planted musl-only compile break inside scoped `alpha` fails red in linux-musl.
    let broken_alpha_musl = r#"
pub fn alpha() -> u32 { 1 }
#[cfg(target_env = "musl")]
pub fn alpha_musl() -> u32 { musl_planted_break }
"#;
    std::fs::write(ws.path().join("alpha/src/lib.rs"), broken_alpha_musl).unwrap();
    let out = run_cross_compile_with_args(
        ws.path(),
        &["--packages", "alpha", "--skip-benches-examples"],
    );
    assert!(
        !out.status.success(),
        "scoped cross-compile must fail on planted musl break in alpha:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("linux-musl"),
        "expected linux-musl lane failure in stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2c. Planted host compile break inside scoped `alpha` fails red in host-tests.
    let broken_alpha_host = "pub fn alpha() -> u32 { host_planted_break }\n";
    std::fs::write(ws.path().join("alpha/src/lib.rs"), broken_alpha_host).unwrap();
    let out = run_cross_compile_with_args(
        ws.path(),
        &["--packages", "alpha", "--skip-benches-examples"],
    );
    assert!(
        !out.status.success(),
        "scoped cross-compile must fail on planted host break in alpha:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("host-tests"),
        "expected host-tests lane failure in stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 3. Invalid CLI flags fail closed with exit code 2.
    for bad in [
        &["--packages"][..],
        &["--packages", "../escape"][..],
        &["--features"][..],
        &["--features", "bad;cmd"][..],
        &["--unknown-flag"][..],
    ] {
        let out = run_cross_compile_with_args(ws.path(), bad);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {bad:?}, got {:?}:\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn cross_compile_parallel_lane_killed_by_signal_fails_closed() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = minimal_workspace(
        "pub fn answer() -> u32 { 42 }\n",
        "fn main() {}\n",
        "#[test]\nfn ok() {}\n",
        "fn main() {}\n",
        "fn main() {}\n",
    );
    let root = dir.path();
    let stand_in = root.join("stand-in");
    std::fs::create_dir_all(&stand_in).unwrap();

    // Stand-in `cargo` SIGKILLs its parent lane subshell on the musl target so the lane
    // terminates without ever writing `$tmp_dir/musl.failed`, simulating OOM/SIGKILL.
    let cargo_script = r#"#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "x86_64-unknown-linux-musl" ]; then
    kill -9 "$PPID"
    exit 137
  fi
done
exit 0
"#;
    std::fs::write(stand_in.join("cargo"), cargo_script).unwrap();
    std::fs::set_permissions(
        stand_in.join("cargo"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::write(
        stand_in.join("rustc"),
        "#!/bin/sh\necho 'rustc 1.90.0 (test)'\n",
    )
    .unwrap();
    std::fs::set_permissions(
        stand_in.join("rustc"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    let path_env = std::env::join_paths(
        std::iter::once(stand_in).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let out = Command::new("bash")
        .arg(repo_root().join("ci/cross-compile.sh"))
        .current_dir(root)
        .env("PATH", &path_env)
        .env("GOODFETCH_CROSS_COMPILE_DIRECT", "1")
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env("CARGO_BUILD_JOBS", "12")
        .env_remove("GOODFETCH_CROSS_COMPILE_SERIAL")
        .env_remove("CI")
        .output()
        .expect("run parallel cross-compile");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "parallel cross-compile must fail closed when a lane is SIGKILLed:\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        stderr.contains("musl (exit "),
        "expected killed musl lane and exit code in stderr:\n{stderr}"
    );
}
