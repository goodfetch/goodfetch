//! The crates.io side of the install harness (TESTING.md, Installed
//! packages): a temporary consumer project builds against what `cargo
//! package` put in a crate's `.crate` file, as a user's project builds
//! against the crate crates.io serves, so a file the package leaves out
//! fails the consumer's build rather than the user's.
//!
//! `cargo_consumer` packages the crate offline without verifying it, unpacks
//! the `.crate` file into the test's folder, and writes a binary project
//! there, its own workspace, whose one dependency is the unpacked crate by
//! path and whose `main.rs` the test gives, then builds it offline. Cargo
//! runs with the test's cleared map plus what it needs to find its toolchain
//! (`PATH`, Cargo's and rustup's homes, the toolchain the test was built
//! with), each build into a target folder of its own under the test's
//! folder. The consumer's build is returned, success or not, for the test
//! to judge; only a step before it that fails is an error. `cargo_install`
//! installs packaged crates into one root, as `cargo install --root` does,
//! so a test holds both Products' executables in one environment.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};

use crate::env::TestEnv;
use crate::variables::{
    TOOLCHAIN_VARIABLES, Variables, WINDOWS_CARGO_VARIABLES, WINDOWS_USER_VARIABLE,
};

/// The consumer project's package and executable name.
const CONSUMER: &str = "goodfetch-consumer";

/// A consumer project built against a packaged crate.
#[derive(Debug)]
pub struct Consumer {
    folder: PathBuf,
    build: CargoRun,
    executable: PathBuf,
}

impl Consumer {
    /// The consumer project's folder.
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Its `cargo build`.
    pub fn build(&self) -> &CargoRun {
        &self.build
    }

    /// The executable its build writes, which exists once the build
    /// succeeded.
    pub fn executable(&self) -> &Path {
        &self.executable
    }
}

/// What a Cargo command left: its exit status and output.
#[derive(Debug)]
pub struct CargoRun {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

impl CargoRun {
    fn of(output: Output) -> Self {
        Self {
            status: output.status,
            stdout: lossy(output.stdout),
            stderr: lossy(output.stderr),
        }
    }

    /// Whether it exited with status 0.
    pub fn success(&self) -> bool {
        self.status.success()
    }

    /// Its exit status.
    pub fn status(&self) -> ExitStatus {
        self.status
    }

    /// Its standard output.
    pub fn stdout(&self) -> &str {
        &self.stdout
    }

    /// Its standard error, where Cargo writes its progress and the
    /// compiler's errors.
    pub fn stderr(&self) -> &str {
        &self.stderr
    }
}

/// Why no consumer could be built.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConsumerError {
    /// `cargo package` failed.
    #[error("`cargo package` of {package} failed: {stderr}")]
    Package {
        /// The crate's folder.
        package: PathBuf,
        /// What Cargo wrote on stderr.
        stderr: String,
    },
    /// `cargo package` wrote not exactly one `.crate` file.
    #[error("`cargo package` wrote {count} `.crate` files in {folder}, not one")]
    CrateFiles {
        /// The folder it writes them in.
        folder: PathBuf,
        /// How many it holds.
        count: usize,
    },
    /// The `.crate` file cannot be unpacked.
    #[error("{crate_file} cannot be unpacked: {source}")]
    Unpack {
        /// The `.crate` file.
        crate_file: PathBuf,
        /// What reading it failed on.
        source: io::Error,
    },
    /// The packaged manifest names no package.
    #[error("{manifest} names no package: {reason}")]
    Manifest {
        /// The packaged `Cargo.toml`.
        manifest: PathBuf,
        /// What reading it failed on.
        reason: String,
    },
    /// A file of the consumer project cannot be written, or Cargo cannot
    /// start.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Packages the crate in `package` with `cargo package`, and builds a
/// consumer project against the packaged files whose `src/main.rs` is
/// `main_rs`, in a folder of the test's own.
///
/// # Errors
///
/// [`ConsumerError`] when packaging, unpacking or writing the project
/// fails, or Cargo cannot start. A consumer whose build fails is no error:
/// [`Consumer::build`] says so.
pub fn cargo_consumer(
    env: &TestEnv,
    package: &Path,
    main_rs: &str,
) -> Result<Consumer, ConsumerError> {
    let variables = Variables::from_process();
    let work = env.folder().join("cargo consumer");
    let unpacked = packed(env, &variables, package, &work)?;
    let name = package_name(&unpacked.join("Cargo.toml"))?;

    let folder = work.join("consumer");
    write_project(&folder, &name, &unpacked, main_rs)?;
    let target = folder.join("target");
    let build = cargo(env, &variables)
        .arg("build")
        .arg("--manifest-path")
        .arg(folder.join("Cargo.toml"))
        .args(["--offline", "--target-dir"])
        .arg(&target)
        .output()?;
    let executable = target
        .join("debug")
        .join(format!("{CONSUMER}{}", std::env::consts::EXE_SUFFIX));
    Ok(Consumer {
        folder,
        build: CargoRun::of(build),
        executable,
    })
}

/// Packages the crate in `package` with `cargo package` and installs it,
/// from the packaged files, into `root` with `cargo install --path`,
/// offline, as `cargo install --root` installs a crate crates.io serves:
/// its executables land in `root`'s `bin` folder. Installing a second
/// crate into the same `root` is how one environment holds both: Cargo
/// refuses a crate whose executable another crate installed there.
///
/// Each crate is packed and built in a folder of the test's named by
/// `package`'s last component, so two crates installed in one test have
/// folders of different names.
///
/// # Errors
///
/// [`ConsumerError`] when packaging or unpacking fails, or Cargo cannot
/// start. An install that fails is no error: the returned run says so.
pub fn cargo_install(
    env: &TestEnv,
    package: &Path,
    root: &Path,
) -> Result<CargoRun, ConsumerError> {
    let variables = Variables::from_process();
    let named = package.file_name().unwrap_or(package.as_os_str());
    let work = env.folder().join("cargo install").join(named);
    let unpacked = packed(env, &variables, package, &work)?;
    let installed = cargo(env, &variables)
        .arg("install")
        .arg("--path")
        .arg(&unpacked)
        .arg("--root")
        .arg(root)
        .args(["--offline", "--debug", "--target-dir"])
        .arg(work.join("target"))
        .output()?;
    Ok(CargoRun::of(installed))
}

/// Packs the crate in `package` offline into `work` and unpacks its
/// `.crate` file there, returning the unpacked crate's folder.
fn packed(
    env: &TestEnv,
    variables: &Variables,
    package: &Path,
    work: &Path,
) -> Result<PathBuf, ConsumerError> {
    std::fs::create_dir_all(work)?;
    let package_target = work.join("package target");
    let packaged = cargo(env, variables)
        .arg("package")
        .arg("--manifest-path")
        .arg(package.join("Cargo.toml"))
        .args(["--offline", "--no-verify", "--allow-dirty", "--target-dir"])
        .arg(&package_target)
        .output()?;
    if !packaged.status.success() {
        return Err(ConsumerError::Package {
            package: package.to_path_buf(),
            stderr: lossy(packaged.stderr),
        });
    }
    let crate_file = only_crate_file(&package_target.join("package"))?;
    unpack(&crate_file, &work.join("unpacked"))
}

/// `cargo` as the consumers' builds run it, in the test's folder, for a
/// test that builds a project of its own, such as a starter `init` wrote.
pub fn cargo_command(env: &TestEnv) -> Command {
    cargo(env, &Variables::from_process())
}

/// `cargo` with the test's map and what Cargo needs to find its toolchain:
/// the test's `HOME` is its own, so Cargo's and rustup's homes default to
/// the user's, where the toolchain is.
fn cargo(env: &TestEnv, variables: &Variables) -> Command {
    let mut command = env.process_command("cargo");
    apply_cargo_env(&mut command, variables, cfg!(windows));
    command
}

/// Applies Cargo toolchain and platform linker variables to `command`.
fn apply_cargo_env(command: &mut Command, variables: &Variables, is_windows: bool) {
    for name in TOOLCHAIN_VARIABLES {
        if let Some(value) = variables.get(name) {
            if is_windows && name == "PATH" {
                command.env(name, windows_cargo_path(value, variables));
            } else {
                command.env(name, value);
            }
        }
    }
    if is_windows {
        for name in WINDOWS_CARGO_VARIABLES {
            if let Some(value) = variables.get(name) {
                command.env(name, value);
            }
        }
    }
    let user = variables.get(if is_windows {
        WINDOWS_USER_VARIABLE
    } else {
        "HOME"
    });
    for (name, folder) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
        if variables.get(name).is_none()
            && let Some(user) = user
        {
            command.env(name, Path::new(user).join(folder));
        }
    }
}

/// Sanitizes `PATH` for a Windows `cargo` child: prepends MSVC's
/// `VCToolsInstallDir\bin\Host<arch>\<arch>` when present and demotes MSYS2 /
/// Cygwin / Git Bash directories containing a Unix `link.exe` to the tail so
/// `rustc` never invokes GNU `link.exe` instead of MSVC's linker.
fn windows_cargo_path(raw_path: &str, variables: &Variables) -> OsString {
    let vc_tools_dir = variables.get("VCToolsInstallDir").map(Path::new);
    let msvc_arch = msvc_host_target_arch(variables);
    let entries: Vec<PathBuf> = std::env::split_paths(raw_path).collect();
    let sanitized = sanitize_windows_path_entries(entries, vc_tools_dir, msvc_arch);
    std::env::join_paths(sanitized).unwrap_or_else(|_| OsString::from(raw_path))
}

fn sanitize_windows_path_entries(
    entries: Vec<PathBuf>,
    vc_tools_dir: Option<&Path>,
    msvc_arch: &str,
) -> Vec<PathBuf> {
    let msvc_bin = vc_tools_dir.and_then(|dir| msvc_bin_dir(dir, msvc_arch));
    let mut kept = Vec::with_capacity(entries.len());
    let mut demoted = Vec::new();
    for entry in entries {
        if msvc_bin
            .as_deref()
            .is_some_and(|bin| paths_same_location(&entry, bin))
        {
            continue;
        }
        if is_posix_link_dir(&entry) {
            demoted.push(entry);
        } else {
            kept.push(entry);
        }
    }
    let mut ordered =
        Vec::with_capacity(kept.len() + demoted.len() + usize::from(msvc_bin.is_some()));
    if let Some(bin) = msvc_bin {
        ordered.push(bin);
    }
    ordered.extend(kept);
    ordered.extend(demoted);
    ordered
}

fn msvc_host_target_arch(variables: &Variables) -> &'static str {
    for name in ["VSCMD_ARG_TGT_ARCH", "PROCESSOR_ARCHITECTURE"] {
        if let Some(value) = variables.get(name) {
            match value.trim().to_ascii_lowercase().as_str() {
                "arm64" | "aarch64" => return "arm64",
                "x86" => return "x86",
                "amd64" | "x64" | "x86_64" => return "x64",
                _ => {}
            }
        }
    }
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    }
}

fn msvc_bin_dir(vc_tools_dir: &Path, arch: &str) -> Option<PathBuf> {
    let native = vc_tools_dir
        .join("bin")
        .join(format!("Host{arch}"))
        .join(arch);
    if native.join("link.exe").is_file() {
        return Some(native);
    }
    if arch != "x64" {
        let cross = vc_tools_dir.join("bin").join("Hostx64").join(arch);
        if cross.join("link.exe").is_file() {
            return Some(cross);
        }
    }
    None
}

/// Whether `dir` holds a Unix/POSIX `link.exe` (Git Bash / MSYS2 / Cygwin)
/// rather than MSVC's linker.
fn is_posix_link_dir(dir: &Path) -> bool {
    if !dir.join("link.exe").is_file() {
        return false;
    }
    dir.join("msys-2.0.dll").is_file()
        || dir.join("cygwin1.dll").is_file()
        || dir.join("cygpath.exe").is_file()
        || (dir.join("sh.exe").is_file() && dir.join("uname.exe").is_file())
}

fn paths_same_location(left: &Path, right: &Path) -> bool {
    if cfg!(windows) {
        left.to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .eq_ignore_ascii_case(right.to_string_lossy().trim_end_matches(['\\', '/']))
    } else {
        left == right
    }
}

/// The one `.crate` file `cargo package` wrote in `folder`.
fn only_crate_file(folder: &Path) -> Result<PathBuf, ConsumerError> {
    let mut crate_files = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "crate")
        {
            crate_files.push(path);
        }
    }
    match <[PathBuf; 1]>::try_from(crate_files) {
        Ok([crate_file]) => Ok(crate_file),
        Err(crate_files) => Err(ConsumerError::CrateFiles {
            folder: folder.to_path_buf(),
            count: crate_files.len(),
        }),
    }
}

/// Unpacks `crate_file`, a gzipped tar whose one folder is
/// `<name>-<version>`, into `into`, and returns that folder.
fn unpack(crate_file: &Path, into: &Path) -> Result<PathBuf, ConsumerError> {
    let unpack_error = |source| ConsumerError::Unpack {
        crate_file: crate_file.to_path_buf(),
        source,
    };
    let file = File::open(crate_file).map_err(unpack_error)?;
    tar::Archive::new(flate2::read::GzDecoder::new(file))
        .unpack(into)
        .map_err(unpack_error)?;
    let stem = crate_file.file_stem().ok_or_else(|| {
        unpack_error(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the file has no name",
        ))
    })?;
    Ok(into.join(stem))
}

/// The `package.name` of a manifest.
fn package_name(manifest: &Path) -> Result<String, ConsumerError> {
    let manifest_error = |reason: String| ConsumerError::Manifest {
        manifest: manifest.to_path_buf(),
        reason,
    };
    let text =
        std::fs::read_to_string(manifest).map_err(|error| manifest_error(error.to_string()))?;
    let table: toml::Table = text
        .parse()
        .map_err(|error: toml::de::Error| manifest_error(error.to_string()))?;
    table
        .get("package")
        .and_then(|package| package.get("name"))
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| manifest_error("it has no `package.name`".to_owned()))
}

/// Writes the consumer project: its manifest, a workspace of its own whose
/// one dependency is the unpacked crate by path, and `src/main.rs`.
fn write_project(
    folder: &Path,
    dependency: &str,
    unpacked: &Path,
    main_rs: &str,
) -> Result<(), ConsumerError> {
    let path = unpacked.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not Unicode", unpacked.display()),
        )
    })?;
    // A JSON string is a TOML basic string: the path's backslashes and
    // quotes come out escaped.
    let path = serde_json::to_string(path).map_err(io::Error::other)?;
    let manifest = format!(
        "[package]\nname = \"{CONSUMER}\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n\
         [dependencies]\n{dependency} = {{ path = {path} }}\n\n[workspace]\n"
    );
    std::fs::create_dir_all(folder.join("src"))?;
    std::fs::write(folder.join("Cargo.toml"), manifest)?;
    std::fs::write(folder.join("src").join("main.rs"), main_rs)?;
    Ok(())
}

/// `bytes` as text, each invalid UTF-8 sequence replaced.
fn lossy(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::fs;

    use super::*;

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"").unwrap();
    }

    fn command_envs(command: &Command) -> BTreeMap<String, OsString> {
        command
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_owned())))
            .collect()
    }

    #[test]
    fn windows_cargo_path_prepends_msvc_bin_and_demotes_posix_link_dirs() {
        let env =
            TestEnv::create("cargo_consumer::tests::win_path", &Variables::default()).unwrap();
        let root = env.folder();

        let git_usr_bin = root.join("git-usr-bin");
        touch(&git_usr_bin.join("link.exe"));
        touch(&git_usr_bin.join("msys-2.0.dll"));

        let cygwin_bin = root.join("cygwin-bin");
        touch(&cygwin_bin.join("link.exe"));
        touch(&cygwin_bin.join("cygwin1.dll"));

        let cygpath_bin = root.join("cygpath-bin");
        touch(&cygpath_bin.join("link.exe"));
        touch(&cygpath_bin.join("cygpath.exe"));

        let sh_uname_bin = root.join("sh-uname-bin");
        touch(&sh_uname_bin.join("link.exe"));
        touch(&sh_uname_bin.join("sh.exe"));
        touch(&sh_uname_bin.join("uname.exe"));

        let plain_msvc_like = root.join("plain-linker-dir");
        touch(&plain_msvc_like.join("link.exe"));

        let regular_tools = root.join("regular-tools");
        fs::create_dir_all(&regular_tools).unwrap();

        let vc_tools = root.join("vc-tools");
        let msvc_x64_bin = vc_tools.join("bin").join("Hostx64").join("x64");
        touch(&msvc_x64_bin.join("link.exe"));

        let raw_path = std::env::join_paths([
            &git_usr_bin,
            &cygwin_bin,
            &plain_msvc_like,
            &cygpath_bin,
            &regular_tools,
            &sh_uname_bin,
            &msvc_x64_bin,
        ])
        .unwrap()
        .into_string()
        .unwrap();

        let variables = Variables::from_iter([
            ("PATH", raw_path.as_str()),
            ("VCToolsInstallDir", vc_tools.to_str().unwrap()),
            ("PROCESSOR_ARCHITECTURE", "AMD64"),
        ]);

        let sanitized = windows_cargo_path(&raw_path, &variables);
        let ordered: Vec<PathBuf> = std::env::split_paths(&sanitized).collect();

        assert_eq!(
            ordered,
            vec![
                msvc_x64_bin,
                plain_msvc_like,
                regular_tools,
                git_usr_bin,
                cygwin_bin,
                cygpath_bin,
                sh_uname_bin,
            ]
        );
    }

    #[test]
    fn windows_cargo_path_respects_arm64_target_arch() {
        let env =
            TestEnv::create("cargo_consumer::tests::win_arm64", &Variables::default()).unwrap();
        let vc_tools = env.folder().join("vc-tools");
        let msvc_arm64_bin = vc_tools.join("bin").join("Hostarm64").join("arm64");
        touch(&msvc_arm64_bin.join("link.exe"));
        let other = env.folder().join("other");
        fs::create_dir_all(&other).unwrap();

        let raw_path = std::env::join_paths([&other])
            .unwrap()
            .into_string()
            .unwrap();
        let variables = Variables::from_iter([
            ("PATH", raw_path.as_str()),
            ("VCToolsInstallDir", vc_tools.to_str().unwrap()),
            ("VSCMD_ARG_TGT_ARCH", "arm64"),
        ]);

        let sanitized = windows_cargo_path(&raw_path, &variables);
        let ordered: Vec<PathBuf> = std::env::split_paths(&sanitized).collect();

        assert_eq!(ordered, vec![msvc_arm64_bin, other]);
    }

    #[test]
    fn apply_cargo_env_forwards_windows_temp_localappdata_and_msvc_linkers() {
        let env =
            TestEnv::create("cargo_consumer::tests::cargo_env", &Variables::default()).unwrap();
        let git_usr_bin = env.folder().join("git-usr-bin");
        touch(&git_usr_bin.join("link.exe"));
        touch(&git_usr_bin.join("msys-2.0.dll"));
        let cargo_bin = env.folder().join("cargo-bin");
        fs::create_dir_all(&cargo_bin).unwrap();

        let raw_path = std::env::join_paths([&git_usr_bin, &cargo_bin])
            .unwrap()
            .into_string()
            .unwrap();
        let variables = Variables::from_iter([
            ("PATH", raw_path.as_str()),
            ("TEMP", "C:\\Temp"),
            ("TMP", "C:\\Tmp"),
            ("LOCALAPPDATA", "C:\\Users\\runner\\AppData\\Local"),
            ("USERPROFILE", "C:\\Users\\runner"),
            (
                "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER",
                "C:\\MSVC\\link.exe",
            ),
            (
                "CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_LINKER",
                "C:\\MSVC\\arm64\\link.exe",
            ),
        ]);

        let mut win_cmd = env.process_command("cargo");
        apply_cargo_env(&mut win_cmd, &variables, true);
        let win_envs = command_envs(&win_cmd);

        assert_eq!(win_envs.get("TEMP").unwrap(), "C:\\Temp");
        assert_eq!(win_envs.get("TMP").unwrap(), "C:\\Tmp");
        assert_eq!(
            win_envs.get("LOCALAPPDATA").unwrap(),
            "C:\\Users\\runner\\AppData\\Local"
        );
        assert_eq!(
            win_envs
                .get("CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER")
                .unwrap(),
            "C:\\MSVC\\link.exe"
        );
        assert_eq!(
            win_envs
                .get("CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_LINKER")
                .unwrap(),
            "C:\\MSVC\\arm64\\link.exe"
        );
        let win_path: Vec<PathBuf> = std::env::split_paths(win_envs.get("PATH").unwrap()).collect();
        assert_eq!(win_path, vec![cargo_bin.clone(), git_usr_bin.clone()]);

        let mut unix_cmd = env.process_command("cargo");
        apply_cargo_env(&mut unix_cmd, &variables, false);
        let unix_envs = command_envs(&unix_cmd);

        assert!(!unix_envs.contains_key("TEMP"));
        assert!(!unix_envs.contains_key("TMP"));
        assert!(!unix_envs.contains_key("LOCALAPPDATA"));
        assert_eq!(
            std::env::split_paths(unix_envs.get("PATH").unwrap()).collect::<Vec<_>>(),
            vec![git_usr_bin, cargo_bin]
        );
    }
}
