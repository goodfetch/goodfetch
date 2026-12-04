//! The one way `xtask` runs Git: in a folder of the caller's choosing,
//! without the variables that point Git at a repository (`GIT_DIR`,
//! `GIT_WORK_TREE`, `GIT_INDEX_FILE`, …), so Git finds the repository from
//! that folder, as it does in a shell, even when a Git hook started `xtask`
//! with them set for the hook's own repository. A failure says which: Git
//! could not start, Git refused, or its output is no UTF-8 text.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-process ban targets async crates (STYLE.md)"
)]

use std::path::Path;
use std::process::Command;

/// The variables that name a repository or a part of one, which Git itself
/// clears before it enters another repository (`git rev-parse
/// --local-env-vars`, Git 2.53). That list's `GIT_CONFIG_PARAMETERS` and
/// `GIT_CONFIG_COUNT` stay set: they carry settings, not a repository, and
/// are how a container's script names its workspace `safe.directory`.
const REPOSITORY_VARIABLES: [&str; 13] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// Why a Git command gave no output.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    /// Git could not be started.
    #[error("running git {arguments}")]
    Start {
        arguments: String,
        source: std::io::Error,
    },
    /// Git ran and exited unsuccessfully, saying why on its standard error.
    #[error("git {arguments} failed: {stderr}")]
    Refused { arguments: String, stderr: String },
    /// Git's output is no UTF-8 text.
    #[error("git {arguments}'s output is no UTF-8 text")]
    NotText { arguments: String },
}

/// `git` as a command run in `folder`, without the repository variables:
/// for a caller that sets more of its environment or reads its status
/// itself.
pub(crate) fn command(folder: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(folder);
    for name in REPOSITORY_VARIABLES {
        command.env_remove(name);
    }
    command
}

/// What `git <arguments>` in `folder` prints on its standard output.
pub(crate) fn bytes(folder: &Path, arguments: &[&str]) -> Result<Vec<u8>, Error> {
    let joined = || arguments.join(" ");
    let output = command(folder)
        .args(arguments)
        .output()
        .map_err(|source| Error::Start {
            arguments: joined(),
            source,
        })?;
    if !output.status.success() {
        return Err(Error::Refused {
            arguments: joined(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    Ok(output.stdout)
}

/// Git config flags that bound stalled HTTP transfers (`ls-remote`, `fetch`,
/// `push`) so a half-open socket fails in 30 seconds instead of hanging forever.
pub(crate) const HTTP_LOW_SPEED_ARGS: [&str; 4] = [
    "-c",
    "http.lowSpeedLimit=1000",
    "-c",
    "http.lowSpeedTime=30",
];

/// What `git <arguments>` in `folder` prints, as text.
pub(crate) fn text(folder: &Path, arguments: &[&str]) -> Result<String, Error> {
    String::from_utf8(bytes(folder, arguments)?).map_err(|_| Error::NotText {
        arguments: arguments.join(" "),
    })
}

/// What `git -c http.lowSpeedLimit=1000 -c http.lowSpeedTime=30 <arguments>` in
/// `folder` prints, as text: for network Git commands (`ls-remote`, `fetch`,
/// `push`).
pub(crate) fn network_text(folder: &Path, arguments: &[&str]) -> Result<String, Error> {
    let mut full = Vec::with_capacity(HTTP_LOW_SPEED_ARGS.len() + arguments.len());
    full.extend_from_slice(&HTTP_LOW_SPEED_ARGS);
    full.extend_from_slice(arguments);
    text(folder, &full)
}

/// The one line `git <arguments>` in `folder` prints, without its line
/// end: an object name, a path.
pub(crate) fn line(folder: &Path, arguments: &[&str]) -> Result<String, Error> {
    Ok(text(folder, arguments)?.trim().to_owned())
}

/// The commit `revision` names in `folder`'s repository, which Git reads as
/// a revision whatever it starts with.
pub(crate) fn commit(folder: &Path, revision: &str) -> Result<String, Error> {
    line(
        folder,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{revision}^{{commit}}"),
        ],
    )
}

/// Whether `git <arguments>` in `folder` succeeds, for a question Git
/// answers by its status alone (`cat-file -e`, `rev-parse --verify`).
pub(crate) fn succeeds(folder: &Path, arguments: &[&str]) -> Result<bool, Error> {
    match bytes(folder, arguments) {
        Ok(_) => Ok(true),
        Err(Error::Refused { .. }) => Ok(false),
        Err(error) => Err(error),
    }
}
