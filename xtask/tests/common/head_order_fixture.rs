#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use super::workspace::Workspace;

/// Two tests that share state in one xdist loadgroup: `just test` runs pytest
/// with `-n <workers> --dist=loadgroup`, which distributes ungrouped tests
/// across separate worker processes; grouping them puts both on one worker in
/// `pytest-randomly`'s shuffled order, so `test_second` passes only after
/// `test_first` (about half the orders a seed gives).
const ORDER_DEPENDENT: &str = r#""""Two tests that share state."""

import pytest

pytestmark = pytest.mark.xdist_group("shared")

SEEN: list[int] = []


def test_first() -> None:
    """Records that it ran."""
    SEEN.append(1)


def test_second() -> None:
    """Passes only after test_first."""
    assert SEEN == [1], "test_second ran before test_first"
"#;

pub(crate) struct Fixture {
    pub(crate) workspace: Workspace,
    stand_ins: PathBuf,
}

/// The repository's justfile and `ci/` in a workspace with two uv members:
/// `ordered`, whose tests depend on their order, and `other`. cargo and
/// pnpm are stand-ins that record their arguments; cargo exits with the
/// status [`Fixture::fail`] gave its subcommand. uv's stand-in records
/// them too and runs `uv run pytest` with the repository's pytest.
pub(crate) fn fixture() -> Fixture {
    let workspace = Workspace::from_fixture("empty");
    workspace.link_installed_runners();
    workspace.copy_justfile_and_ci();
    workspace.write(".gitignore", b"node_modules\n.venv\ntarget\nstand-ins\n");
    workspace.write(
        "pyproject.toml",
        b"[tool.pytest.ini_options]\ntestpaths = [\"ordered\", \"other\"]\n",
    );
    for member in ["ordered", "other"] {
        workspace.write(
            &format!("{member}/pyproject.toml"),
            format!("[project]\nname = \"{member}\"\nversion = \"0.0.0\"\n").as_bytes(),
        );
    }
    workspace.write("ordered/tests/test_shared.py", ORDER_DEPENDENT.as_bytes());
    workspace.write(
        "other/tests/test_other.py",
        b"\"\"\"A test of another member.\"\"\"\n\n\ndef test_other() -> None:\n    \"\"\"Passes.\"\"\"\n",
    );
    let stand_ins = workspace.path().join("stand-ins");
    std::fs::create_dir_all(&stand_ins).unwrap();
    let calls = stand_ins.join("calls");
    let scripts = [
        (
            "cargo",
            format!(
                "#!/bin/sh\necho \"cargo $*\" >>\"{calls}\"\nmkdir -p target\necho '{{}}' >target/test-tools.json\nif [ -f \"{stand_ins}/$1.status\" ]; then exit \"$(cat \"{stand_ins}/$1.status\")\"; fi\n",
                calls = calls.display(),
                stand_ins = stand_ins.display()
            ),
        ),
        (
            "pnpm",
            format!("#!/bin/sh\necho \"pnpm $*\" >>\"{}\"\n", calls.display()),
        ),
        (
            "uv",
            format!(
                "#!/bin/sh\necho \"uv $*\" >>\"{calls}\"\nif [ \"$1\" = run ] && [ \"$2\" = pytest ]; then\n  shift 2\n  exec \"$PWD/.venv/bin/pytest\" -p no:cacheprovider \"$@\"\nfi\n",
                calls = calls.display()
            ),
        ),
    ];
    for (name, script) in scripts {
        let path = stand_ins.join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    Fixture {
        workspace,
        stand_ins,
    }
}

pub(crate) struct Run {
    pub(crate) code: Option<i32>,
    pub(crate) output: String,
    pub(crate) calls: Vec<String>,
}

impl Fixture {
    /// Makes the cargo stand-in exit with `status` when its subcommand is
    /// `subcommand` (`insta` for `cargo insta test`, `test` for `cargo test`).
    pub(crate) fn fail(&self, subcommand: &str, status: &str) {
        std::fs::write(self.stand_ins.join(format!("{subcommand}.status")), status).unwrap();
    }

    /// Runs the real `just test <args>` with the stand-ins first on PATH.
    pub(crate) fn test(&self, args: &[&str]) -> Run {
        self.test_with_env(args, &[])
    }

    /// Runs the real `just test <args>` as [`Fixture::test`] does, with
    /// these variables added.
    pub(crate) fn test_with_env(&self, args: &[&str], variables: &[(&str, &str)]) -> Run {
        let _ = std::fs::remove_file(self.stand_ins.join("calls"));
        let path = format!(
            "{}:{}",
            self.stand_ins.display(),
            std::env::var("PATH").unwrap()
        );
        let outer_home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let rustup_home = std::env::var_os("RUSTUP_HOME").or_else(|| {
            outer_home
                .as_ref()
                .map(|h| h.join(".rustup").into_os_string())
        });
        let cargo_home = std::env::var_os("CARGO_HOME").or_else(|| {
            outer_home
                .as_ref()
                .map(|h| h.join(".cargo").into_os_string())
        });
        let mut command = self.workspace.command("just");
        command.arg("test").args(args).env("PATH", path);
        if let Some(rustup_home) = rustup_home {
            command.env("RUSTUP_HOME", rustup_home);
        }
        if let Some(cargo_home) = cargo_home {
            command.env("CARGO_HOME", cargo_home);
        }
        let output = command
            .env("HOME", self.workspace.path())
            .envs(variables.iter().copied())
            .output()
            .unwrap();
        Run {
            code: output.status.code(),
            output: format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
            calls: std::fs::read_to_string(self.stand_ins.join("calls"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect(),
        }
    }

    /// The order seed of the tree under test, as `ci/order-seed.sh` gives it.
    pub(crate) fn seed(&self) -> String {
        let output = self
            .workspace
            .command(self.workspace.path().join("ci/order-seed.sh"))
            .env("PATH", std::env::var("PATH").unwrap())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }
}
