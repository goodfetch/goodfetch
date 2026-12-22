//! A fixture workspace in its own temporary folder, and `xtask` run on it.
//! Its per-test folder and cleared-environment commands stay here until the
//! Test infrastructure spec fills `goodfetch-test-support` (TESTING.md,
//! Shared helpers), whose interface that spec designs.

use std::path::{Path, PathBuf};
use std::process::Command;

mod fixture;

pub(crate) fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits directly under the workspace root")
}

pub(crate) struct Workspace {
    folder: tempfile::TempDir,
    /// The Cargo target folder this workspace builds into.
    target: TargetSlot,
}

/// One of the numbered target folders under `fixture-target/`, held through
/// a lock on its lock file for as long as the workspace lives. Copies of one
/// fixture crate share their artifacts' names, so two workspaces never build
/// into one folder at once; a folder keeps its dependencies built for the
/// next test that takes it.
///
/// A workspace takes its slot before it writes a file. Cargo calls a crate
/// fresh when its sources are older than its last build, so sources written
/// before an earlier holder's build would read that holder's test binary.
struct TargetSlot {
    folder: PathBuf,
    _lock: std::fs::File,
}

impl TargetSlot {
    /// The first slot no live workspace holds, in any test process.
    fn take() -> Self {
        let slots = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fixture-target");
        std::fs::create_dir_all(&slots).unwrap();
        for slot in 0.. {
            let lock = std::fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(slots.join(format!("{slot}.lock")))
                .unwrap();
            match lock.try_lock() {
                Ok(()) => {
                    return Self {
                        folder: slots.join(slot.to_string()),
                        _lock: lock,
                    };
                }
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(error)) => panic!("locking slot {slot}: {error}"),
            }
        }
        unreachable!("a slot is free once the slots outnumber the live workspaces")
    }
}

/// One problem a check reported: its kind and what it is about, read from an
/// `error[<kind>] <subject>: <message>` line. The message is never compared.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Finding {
    pub(crate) kind: String,
    pub(crate) subject: String,
}

pub(crate) struct Outcome {
    pub(crate) code: i32,
    pub(crate) stdout: String,
    /// What went wrong when the command could not reach a verdict; shown
    /// when an assertion on the exit code fails.
    pub(crate) stderr: String,
}

impl Outcome {
    pub(crate) fn findings(&self) -> Vec<Finding> {
        reported(&self.stdout, "error[")
    }

    /// The `note[<kind>] <subject>: <message>` lines a check printed beside
    /// its findings.
    pub(crate) fn notes(&self) -> Vec<Finding> {
        reported(&self.stdout, "note[")
    }

    /// The findings of a command whose stdout is its result, such as `xtask
    /// stress select`'s selection: it writes them on stderr.
    pub(crate) fn stderr_findings(&self) -> Vec<Finding> {
        reported(&self.stderr, "error[")
    }

    /// The notes such a command writes on stderr beside its findings.
    pub(crate) fn stderr_notes(&self) -> Vec<Finding> {
        reported(&self.stderr, "note[")
    }
}

fn reported(output: &str, prefix: &str) -> Vec<Finding> {
    output
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix(prefix)?;
            let (kind, rest) = rest.split_once("] ")?;
            let (subject, _message) = rest.split_once(": ")?;
            Some(Finding {
                kind: kind.to_owned(),
                subject: subject.to_owned(),
            })
        })
        .collect()
}

pub(crate) fn finding(kind: &str, subject: &str) -> Finding {
    Finding {
        kind: kind.to_owned(),
        subject: subject.to_owned(),
    }
}

/// Writes `contents` to `path` as an executable, as a stand-in on `PATH` is.
#[cfg(unix)]
pub(crate) fn write_executable(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A process a test started in the background, the leader of a process group
/// of its own. However the test ends, passed or failed, the group is told to
/// stop (TERM) and killed if its leader has not ended within 5 seconds, so
/// nothing it started outlives the test.
#[cfg(unix)]
pub(crate) struct Started(std::process::Child);

#[cfg(unix)]
impl Started {
    pub(crate) fn spawn(command: &mut Command) -> Self {
        use std::os::unix::process::CommandExt as _;
        Self(command.process_group(0).spawn().unwrap())
    }

    pub(crate) fn id(&self) -> u32 {
        self.0.id()
    }

    pub(crate) fn wait(&mut self) -> std::process::ExitStatus {
        self.0.wait().unwrap()
    }
}

#[cfg(unix)]
impl Drop for Started {
    fn drop(&mut self) {
        let group = format!("-{}", self.0.id());
        let signal = |name: &str| {
            // A group already gone has nothing left to signal.
            let _ = Command::new("kill")
                .args([name, "--", &group])
                .stderr(std::process::Stdio::null())
                .status();
        };
        signal("-TERM");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while matches!(self.0.try_wait(), Ok(None)) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        signal("-KILL");
        let _ = self.0.wait();
    }
}

/// What `cargo metadata` needs to run under rustup with the pinned toolchain.
const TOOLCHAIN_VARIABLES: [&str; 6] = [
    "PATH",
    "HOME",
    "CARGO",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
];

/// Offline and update-check suppression variables set by
/// `ci/egress/under-deny.sh`. Forwarding them keeps fixture subprocesses
/// offline when tests run under egress deny.
const OFFLINE_VARIABLES: [&str; 8] = [
    "CARGO_NET_OFFLINE",
    "UV_OFFLINE",
    "npm_config_offline",
    "PNPM_CONFIG_MANAGE_PACKAGE_MANAGER_VERSIONS",
    "NO_UPDATE_NOTIFIER",
    "npm_config_update_notifier",
    "PIP_DISABLE_PIP_VERSION_CHECK",
    "DENO_NO_UPDATE_CHECK",
];

/// What Windows needs in a cleared child environment to spawn processes
/// (Winsock, `cmd.exe` `.cmd` shims, `Path.home()` via `USERPROFILE`, and
/// system paths), matching `goodfetch-test-support`'s `WINDOWS_VARIABLES`.
const WINDOWS_VARIABLES: [&str; 6] = [
    "SystemRoot",
    "ComSpec",
    "PATHEXT",
    "SystemDrive",
    "WINDIR",
    "USERPROFILE",
];

/// Windows MSVC, COM/`vswhere`, and Windows SDK variables a direct `rustc`
/// invocation needs in a cleared environment to discover and run `link.exe`.
///
/// `VCINSTALLDIR` is intentionally omitted (see `docs/testing/cross-os-traps.md`
/// and `.github/actions/host-tools/action.yml`): `rustc`'s `find-msvc-tools`
/// inspects `VCINSTALLDIR` before COM/`vswhere` and would fall back to scanning
/// `PATH` into Git Bash's `/usr/bin/link.exe`.
const WINDOWS_MSVC_VARIABLES: [&str; 23] = [
    "LOCALAPPDATA",
    "ALLUSERSPROFILE",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "PROCESSOR_ARCHITECTURE",
    "VCToolsVersion",
    "VSCMD_ARG_TGT_ARCH",
    "VSCMD_ARG_HOST_ARCH",
    "WindowsSDKLibVersion",
    "LIB",
    "LIBPATH",
    "INCLUDE",
    "TEMP",
    "TMP",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramData",
    "VCToolsInstallDir",
    "VSINSTALLDIR",
    "WindowsSdkDir",
    "WindowsSDKVersion",
    "UniversalCRTSdkDir",
    "UCRTVersion",
];

/// Cargo's target-specific MSVC linker override for the running Windows host
/// architecture, forwarded to direct `rustc` calls as `-C linker=<path>`.
const fn windows_msvc_linker_variable() -> Option<&'static str> {
    if cfg!(all(windows, target_env = "msvc", target_arch = "aarch64")) {
        Some("CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_LINKER")
    } else if cfg!(all(windows, target_env = "msvc", target_arch = "x86_64")) {
        Some("CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER")
    } else {
        None
    }
}

/// Resolves the `pnpm` executable name: on Windows, an extensionless `#!/bin/sh`
/// `pnpm` shim may sit on `PATH` ahead of `pnpm.cmd` and fail `CreateProcessW`
/// with `os error 193`.
fn pnpm_program() -> &'static str {
    if cfg!(windows) {
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                if dir.join("pnpm.exe").is_file() {
                    return "pnpm.exe";
                }
                if dir.join("pnpm.cmd").is_file() {
                    return "pnpm.cmd";
                }
            }
        }
        "pnpm.cmd"
    } else {
        "pnpm"
    }
}

/// Where an xtask built for coverage writes its profile under `just
/// coverage` (ADR 0072): passed on, so the profile reaches cargo-llvm-cov's
/// report rather than landing in the fixture workspace as a new file.
const COVERAGE_VARIABLE: &str = "LLVM_PROFILE_FILE";

/// Reads the workspace's pinned `channel = "..."` from `rust-toolchain.toml`
/// once per test process, so temp-dir fixtures outside the repository still
/// resolve the pinned toolchain when run under `cargo-nextest --binaries-metadata`.
fn pinned_toolchain_channel() -> Option<&'static str> {
    static CHANNEL: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    CHANNEL
        .get_or_init(|| {
            let text = std::fs::read_to_string(repo_root().join("rust-toolchain.toml")).ok()?;
            text.lines().find_map(|line| {
                let rest = line
                    .trim()
                    .strip_prefix("channel")?
                    .trim()
                    .strip_prefix('=')?;
                Some(rest.trim().trim_matches('"').to_owned())
            })
        })
        .as_deref()
}

/// This nextest run and stress iteration, which every test of the run reads
/// alike (`NEXTEST_RUN_ID`, and `NEXTEST_STRESS_CURRENT`, `none` outside a
/// stress run); outside nextest, this test process.
fn run_key() -> String {
    static PROCESS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Ok(run) = std::env::var("NEXTEST_RUN_ID") {
        let iteration =
            std::env::var("NEXTEST_STRESS_CURRENT").unwrap_or_else(|_| "none".to_owned());
        return format!("{run}-{iteration}");
    }
    PROCESS
        .get_or_init(|| {
            let started = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("invariant: the clock is after 1970")
                .as_nanos();
            format!("process-{}-{started}", std::process::id())
        })
        .clone()
}

/// Removes the workspaces earlier runs made once, which no run reads after
/// it ends; a day is longer than any run.
fn remove_runs_older_than_a_day(runs: &Path) {
    let Ok(entries) = std::fs::read_dir(runs) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > std::time::Duration::from_hours(24));
        if old {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

impl Workspace {
    /// Assembles a fixture with its repository inputs in a new temporary folder.
    pub(crate) fn from_fixture(name: &str) -> Self {
        let target = TargetSlot::take();
        let folder = tempfile::tempdir().unwrap();
        fixture::assemble(repo_root(), name, folder.path()).unwrap();
        Self { folder, target }
    }

    /// A copy of the workspace `make` returns, which is made once per nextest
    /// run and stress iteration under `name` and never changed after: the
    /// first test to ask makes it, under a lock the others wait on, and each
    /// test gets its own copy, so it still owns and may change its data. A
    /// `make` that fails fails the test that called it, and the next test to
    /// ask makes it again.
    pub(crate) fn made_once_per_run(name: &str, make: fn() -> Self) -> Self {
        let run = run_key();
        let runs = Path::new(env!("CARGO_TARGET_TMPDIR")).join("made-once-per-run");
        let shared = runs.join(run);
        if !shared.exists() {
            remove_runs_older_than_a_day(&runs);
            std::fs::create_dir_all(&shared).unwrap();
        }
        let lock = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(shared.join(format!("{name}.lock")))
            .unwrap();
        lock.lock().unwrap();
        let stored = shared.join(name);
        if !stored.exists() {
            let staging = shared.join(format!("{name}.staging"));
            if staging.exists() {
                std::fs::remove_dir_all(&staging).unwrap();
            }
            fixture::copy_tree(make().path(), &staging).unwrap();
            std::fs::rename(&staging, &stored).unwrap();
        }
        drop(lock);
        let target = TargetSlot::take();
        let folder = tempfile::tempdir().unwrap();
        fixture::copy_tree(&stored, folder.path()).unwrap();
        Self { folder, target }
    }

    pub(crate) fn path(&self) -> &Path {
        self.folder.path()
    }

    /// Copies one fixture file to `relative` inside the workspace.
    pub(crate) fn add_fixture_file(&self, fixture: &str, relative: &str) {
        let target = self.path().join(relative);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::copy(fixture::folder(repo_root()).join(fixture), target).unwrap();
    }

    /// Links the repository's installed npm packages and Python environment
    /// into the workspace, so its runners run there as they do at the root.
    pub(crate) fn link_installed_runners(&self) {
        let repository = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        for folder in ["node_modules", ".venv"] {
            let target = repository.join(folder);
            assert!(
                target.is_dir(),
                "{} is missing: run `pnpm install` and `uv sync`",
                target.display()
            );
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, self.path().join(folder)).unwrap();
            #[cfg(windows)]
            std::os::windows::fs::symlink_dir(&target, self.path().join(folder)).unwrap();
        }
    }

    /// Installs the workspace's npm packages as a pnpm workspace and its
    /// Python environment as a uv workspace, offline. Their runners are the
    /// repository's installed ones: Vitest and Playwright through the
    /// `.toolchain` link, pytest through `.pytoolchain`'s `.pth` file, on
    /// the repository's interpreter that `.python-version` names. All three
    /// and the lockfiles are committed with the workspace, so a checkout of
    /// it installs the same.
    pub(crate) fn install_runners(&self) {
        let repository = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let node_modules = repository.join("node_modules");
        assert!(
            node_modules.is_dir(),
            "{} is missing: run `pnpm install`",
            node_modules.display()
        );
        let venv = repository.join(".venv");
        assert!(
            venv.is_dir(),
            "{} is missing: run `uv sync`",
            venv.display()
        );
        #[cfg(unix)]
        std::os::unix::fs::symlink(&node_modules, self.path().join(".toolchain")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&node_modules, self.path().join(".toolchain")).unwrap();
        let output = Command::new(pnpm_program())
            .args(["install", "--offline"])
            .env("PNPM_CONFIG_MANAGE_PACKAGE_MANAGER_VERSIONS", "false")
            .env("NO_UPDATE_NOTIFIER", "1")
            .env("npm_config_update_notifier", "false")
            .current_dir(self.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "pnpm install failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // The `.pth` line and the interpreter, one per line. `addsitedir`
        // reads the repository's own `.pth` files too, so the pytest plugins
        // it installs load.
        let output = Command::new(venv.join(venv_bin_rel("python")))
            .args([
                "-c",
                "import os, sys, sysconfig\n\
                 print(f\"import site; site.addsitedir({sysconfig.get_path('purelib')!r})\")\n\
                 print(os.path.realpath(sys.executable))",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let output = String::from_utf8(output.stdout).unwrap();
        let (pth, interpreter) = output.trim().split_once('\n').unwrap();
        self.write(
            ".pytoolchain/site/repository.pth",
            format!("{pth}\n").as_bytes(),
        );
        self.write(".python-version", format!("{interpreter}\n").as_bytes());
        for args in [
            &["lock", "--offline"][..],
            &["sync", "--frozen", "--offline"],
        ] {
            let output = self.command("uv").args(args).output().unwrap();
            assert!(
                output.status.success(),
                "uv {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    pub(crate) fn remove(&self, relative: &str) {
        std::fs::remove_file(self.path().join(relative)).unwrap();
    }

    /// Removes a folder of the workspace and everything in it.
    pub(crate) fn remove_folder(&self, relative: &str) {
        std::fs::remove_dir_all(self.path().join(relative)).unwrap();
    }

    /// A text file of the workspace, which must exist.
    pub(crate) fn read_text(&self, relative: &str) -> String {
        std::fs::read_to_string(self.path().join(relative)).unwrap()
    }

    /// Replaces the one occurrence of `from` in a file with `to`.
    pub(crate) fn edit(&self, relative: &str, from: &str, to: &str) {
        let contents = self.read_text(relative);
        assert_eq!(contents.matches(from).count(), 1, "{from:?} in {relative}");
        self.write(relative, contents.replace(from, to).as_bytes());
    }

    pub(crate) fn write(&self, relative: &str, contents: &[u8]) {
        let target = self.path().join(relative);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(target, contents).unwrap();
    }

    /// Appends `text`, after a line break, to a file of the workspace.
    pub(crate) fn append(&self, relative: &str, text: &str) {
        let target = self.path().join(relative);
        let mut contents = std::fs::read_to_string(&target).unwrap();
        contents.push('\n');
        contents.push_str(text);
        std::fs::write(target, contents).unwrap();
    }

    pub(crate) fn read(&self, relative: &str) -> Option<Vec<u8>> {
        std::fs::read(self.path().join(relative)).ok()
    }

    /// Writes a file of exactly `bytes` bytes without writing its contents
    /// (sparse where the file system allows), for sizes far over the fixture
    /// limit; only its length is ever read.
    pub(crate) fn write_sized(&self, relative: &str, bytes: u64) {
        let target = self.path().join(relative);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::File::create(target)
            .unwrap()
            .set_len(bytes)
            .unwrap();
    }

    /// Commits the workspace in its own Git repository and returns the
    /// commit's tree.
    pub(crate) fn commit(&self) -> String {
        self.commit_workspace("Fixture");
        self.git(&["rev-parse", "HEAD^{tree}"]).trim().to_owned()
    }

    /// Commits the workspace in its own Git repository and returns the new
    /// head commit.
    pub(crate) fn commit_all(&self) -> String {
        self.commit_all_with("Fixture")
    }

    /// Commits the workspace with `message`, whose trailers a check may read,
    /// and returns the new head commit.
    pub(crate) fn commit_all_with(&self, message: &str) -> String {
        self.commit_workspace(message);
        self.git(&["rev-parse", "HEAD"]).trim().to_owned()
    }

    /// Makes the repository on the first call (`git init` again is harmless),
    /// then commits everything in the workspace.
    fn commit_workspace(&self, message: &str) {
        self.git(&["init", "--quiet"]);
        self.git(&["config", "core.symlinks", "true"]);
        self.git(&["add", "--all"]);
        self.git(&[
            "commit",
            "--quiet",
            "--no-verify",
            "--allow-empty",
            "--message",
            message,
        ]);
    }

    /// Runs `git <args>` in the workspace, with no user or system
    /// configuration and a fixed author, and returns its output; panics if
    /// it fails.
    pub(crate) fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(self.path())
            .env_clear()
            .envs(std::env::var_os("PATH").map(|path| ("PATH", path)))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8(output.stdout).unwrap()
    }

    /// A command run in the workspace with a cleared environment, but for the
    /// variables that find and run the pinned Cargo toolchain and the
    /// coverage profile's.
    pub(crate) fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let windows = if cfg!(windows) {
            WINDOWS_VARIABLES.as_slice()
        } else {
            &[]
        };
        let toolchain = TOOLCHAIN_VARIABLES
            .iter()
            .chain([&COVERAGE_VARIABLE])
            .chain(&OFFLINE_VARIABLES)
            .chain(windows)
            .filter_map(|name| std::env::var_os(name).map(|value| (*name, value)));
        let mut command = Command::new(program);
        command.current_dir(self.path()).env_clear().envs(toolchain);
        // Under `cargo-nextest --binaries-metadata`, Cargo does not spawn the
        // test process, so `CARGO` and `RUSTUP_TOOLCHAIN` may be unset.
        if std::env::var_os("CARGO").is_none() {
            command.env("CARGO", env!("CARGO"));
        }
        if std::env::var_os("RUSTUP_TOOLCHAIN").is_none()
            && let Some(channel) = pinned_toolchain_channel()
        {
            command.env("RUSTUP_TOOLCHAIN", channel);
        }
        command
    }

    /// `rustc`, run in the workspace with the cleared toolchain environment
    /// plus the Windows MSVC/COM/SDK variables and `-C linker=<path>` override
    /// when invoking `rustc` directly outside Cargo on Windows.
    pub(crate) fn rustc(&self) -> Command {
        let mut command = self.command("rustc");
        if cfg!(windows) {
            let msvc = WINDOWS_MSVC_VARIABLES
                .iter()
                .filter_map(|name| std::env::var_os(name).map(|value| (*name, value)));
            command.envs(msvc);
            if let Some(linker) = windows_msvc_linker_variable()
                .and_then(std::env::var_os)
                .filter(|value| !value.is_empty())
            {
                let mut option = std::ffi::OsString::from("linker=");
                option.push(linker);
                command.arg("-C").arg(option);
            }
        }
        command
    }

    /// Copies the repository's root `justfile` and `ci/just/*.just` domain
    /// files as real files into this fixture workspace and symlinks all other
    /// `ci/*` entries to the repository's `ci/` so literal `import` directives
    /// and `git worktree` checkouts (such as `journeys --tag v1`) resolve
    /// cleanly without sharing a mutable directory symlink.
    #[cfg(unix)]
    pub(crate) fn copy_justfile_and_ci(&self) {
        let repository = repo_root();
        std::fs::copy(repository.join("justfile"), self.path().join("justfile")).unwrap();
        let ci_dst = self.path().join("ci");
        let just_dst = ci_dst.join("just");
        std::fs::create_dir_all(&just_dst).unwrap();
        for entry in std::fs::read_dir(repository.join("ci")).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            if name == "just" {
                for just_entry in std::fs::read_dir(entry.path()).unwrap() {
                    let just_entry = just_entry.unwrap();
                    if just_entry.file_type().unwrap().is_file() {
                        std::fs::copy(just_entry.path(), just_dst.join(just_entry.file_name()))
                            .unwrap();
                    }
                }
            } else {
                std::os::unix::fs::symlink(entry.path(), ci_dst.join(name)).unwrap();
            }
        }
    }

    /// `just`, run in the workspace on the repository's justfile, with the
    /// programs in `shims` found first on the path: stand-ins for those the
    /// recipe under test calls.
    #[cfg(unix)]
    pub(crate) fn just(&self, shims: &Path) -> Command {
        let path = std::env::join_paths(
            std::iter::once(shims.to_owned())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let mut command = self.command("just");
        command
            .arg("--justfile")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../justfile"))
            .arg("--working-directory")
            .arg(self.path())
            .env("PATH", path);
        command
    }

    /// Runs `xtask <args>` in the workspace. Cargo builds offline, into a
    /// target folder the workspace holds alone while it lives and later
    /// workspaces reuse, so a fixture's dependencies build once per folder
    /// and the tests that build a fixture crate can run at once
    /// (`.config/nextest.toml`, the `fixture-builds` group).
    pub(crate) fn xtask(&self, args: &[&str]) -> Outcome {
        self.xtask_with_env(args, &[])
    }

    /// Runs `cargo <args>` in the workspace, offline and into the target
    /// folder its `xtask` runs build into.
    pub(crate) fn cargo(&self, args: &[&str]) -> Outcome {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| env!("CARGO").into());
        let output = self
            .command(cargo)
            .args(args)
            .env("CARGO_TARGET_DIR", &self.target.folder)
            .env("CARGO_NET_OFFLINE", "true")
            .output()
            .unwrap();
        Outcome {
            code: output.status.code().unwrap(),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }

    /// Path to the shared test host gate key, outside every git tree.
    pub(crate) fn gate_key_path() -> PathBuf {
        Path::new(env!("CARGO_TARGET_TMPDIR")).join("test-gate-records.key")
    }

    /// Runs `xtask <args>` as `xtask` does, with these variables added.
    pub(crate) fn xtask_with_env(
        &self,
        args: &[&str],
        variables: &[(&str, &std::ffi::OsStr)],
    ) -> Outcome {
        let output = self
            .command(env!("CARGO_BIN_EXE_xtask"))
            .args(args)
            .env("GOODFETCH_GATE_KEY", Self::gate_key_path())
            .envs(variables.iter().copied())
            .env("CARGO_TARGET_DIR", &self.target.folder)
            .env("CARGO_NET_OFFLINE", "true")
            .output()
            .unwrap();
        Outcome {
            code: output.status.code().unwrap(),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }
}

/// Relative path to an executable inside a Python virtual environment
/// (`Scripts\<name>.exe` on Windows, `bin/<name>` on Unix).
pub(crate) fn venv_bin_rel(name: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from("Scripts").join(format!("{name}.exe"))
    } else {
        PathBuf::from("bin").join(name)
    }
}

/// Relative path to an executable inside `.venv/`
/// (`.venv\Scripts\<name>.exe` on Windows, `.venv/bin/<name>` on Unix).
pub(crate) fn venv_bin(name: &str) -> PathBuf {
    PathBuf::from(".venv").join(venv_bin_rel(name))
}

/// Relative path to an executable inside `node_modules/.bin/`
/// (`node_modules\.bin\<name>.cmd` on Windows, `node_modules/.bin/<name>` on Unix).
pub(crate) fn node_bin(name: &str) -> PathBuf {
    let base = PathBuf::from("node_modules").join(".bin");
    if cfg!(windows) {
        base.join(format!("{name}.cmd"))
    } else {
        base.join(name)
    }
}
