//! Whether a command an enforced or telemetry row names exists: a recipe or alias of the
//! justfile, a command of `xtask`, a file of the repository, or text a recipe
//! runs.

#![expect(
    clippy::disallowed_methods,
    reason = "xtask is a synchronous CLI binary checking whether register commands exist in justfile or xtask/src/lint/table.rs"
)]

use std::io::Read as _;
use std::path::{Component, Path};

use crate::justfile::Justfile;

/// `…` in a command elides arguments: each part is looked for on its own.
const ELISION: char = '…';

pub(crate) fn exists(
    command: &str,
    root: &Path,
    justfile: &Justfile,
    xtask: &clap::Command,
) -> bool {
    let mut words = command.split_whitespace();
    match words.next() {
        None => false,
        Some("just") => match words.next() {
            None => false,
            Some(name) => {
                justfile.has_recipe_or_alias(name)
                    || words
                        .next()
                        .is_some_and(|sub| justfile.has_recipe_or_alias(&format!("{name}::{sub}")))
            }
        },
        Some("xtask") => is_command(xtask, words),
        Some(program) if program.contains('/') => is_runnable_repo_file(root, program),
        Some(_) => {
            let parts: Vec<&str> = command
                .split(ELISION)
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .collect();
            justfile.runs_text(&parts) || {
                let lint_table = std::fs::read_to_string(root.join("xtask/src/lint/table.rs"))
                    .unwrap_or_default();
                !parts.is_empty() && parts.iter().all(|part| lint_table.contains(part))
            }
        }
    }
}

/// Whether `program` names a relative repository file (no absolute path or `..`
/// traversal) that exists and is runnable: starts with a `#!` shebang or has an
/// executable permission bit on Unix. Rejects arbitrary non-script repository
/// files such as `README.md`, `Cargo.toml`, or `docs/...`.
fn is_runnable_repo_file(root: &Path, program: &str) -> bool {
    let rel = Path::new(program);
    if rel.is_absolute()
        || rel.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return false;
    }
    let path = root.join(rel);
    if !path.is_file() {
        return false;
    }
    has_shebang(&path) || is_executable(&path)
}

fn has_shebang(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut prefix = [0u8; 2];
    file.read_exact(&mut prefix).is_ok() && prefix == *b"#!"
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::metadata(path).is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> bool {
    false
}

/// Whether `words` walk `xtask`'s commands: each word a subcommand while there
/// are any, each `--flag` / `-f` one its command takes (consuming its value
/// when the argument expects one), and positional arguments only when and up to
/// what the command accepts.
fn is_command<'a>(xtask: &clap::Command, words: impl Iterator<Item = &'a str>) -> bool {
    let mut command = xtask;
    let mut words = words;
    let mut seen_positional = false;
    let mut positional_count: usize = 0;

    while let Some(word) = words.next() {
        if word == "--" {
            for _ in words {
                if !accepts_positional(command, positional_count) {
                    return false;
                }
                positional_count += 1;
            }
            break;
        }
        if let Some(flag_part) = word.strip_prefix("--") {
            let (flag, has_inline_value) = match flag_part.split_once('=') {
                Some((name, _)) => (name, true),
                None => (flag_part, false),
            };
            let Some(argument) = command
                .get_arguments()
                .find(|argument| argument.get_long() == Some(flag))
            else {
                return false;
            };
            if !has_inline_value && argument.get_action().takes_values() && words.next().is_none() {
                return false;
            }
        } else if let Some(short_part) = word.strip_prefix('-')
            && !short_part.is_empty()
        {
            let short = short_part.chars().next();
            let Some(argument) = command
                .get_arguments()
                .find(|argument| argument.get_short() == short)
            else {
                return false;
            };
            let has_inline_value = short_part.len() > 1;
            if !has_inline_value && argument.get_action().takes_values() && words.next().is_none() {
                return false;
            }
        } else if !seen_positional && let Some(subcommand) = command.find_subcommand(word) {
            command = subcommand;
        } else if !seen_positional && command.is_subcommand_required_set() {
            return false;
        } else {
            if !accepts_positional(command, positional_count) {
                return false;
            }
            seen_positional = true;
            positional_count += 1;
        }
    }
    !command.is_subcommand_required_set()
}

fn accepts_positional(command: &clap::Command, seen: usize) -> bool {
    let max_positionals = command.get_positionals().fold(0usize, |acc, arg| {
        acc.saturating_add(arg.get_num_args().map_or(1, |range| range.max_values()))
    });
    seen < max_positionals
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cli() -> clap::Command {
        clap::Command::new("xtask")
            .subcommand_required(true)
            .subcommand(
                clap::Command::new("modules").arg(
                    clap::Arg::new("check")
                        .long("check")
                        .action(clap::ArgAction::SetTrue),
                ),
            )
            .subcommand(
                clap::Command::new("register")
                    .subcommand_required(true)
                    .subcommand(
                        clap::Command::new("check").arg(
                            clap::Arg::new("today")
                                .long("today")
                                .short('t')
                                .action(clap::ArgAction::Set),
                        ),
                    ),
            )
            .subcommand(clap::Command::new("runtimes").subcommand(clap::Command::new("export")))
            .subcommand(
                clap::Command::new("one-pos")
                    .arg(clap::Arg::new("target").num_args(1))
                    .arg(
                        clap::Arg::new("check")
                            .long("check")
                            .action(clap::ArgAction::SetTrue),
                    ),
            )
            .subcommand(
                clap::Command::new("multi-pos")
                    .arg(clap::Arg::new("items").num_args(1..))
                    .arg(
                        clap::Arg::new("strict")
                            .long("strict")
                            .action(clap::ArgAction::SetTrue),
                    ),
            )
    }

    fn minimal_justfile(root: &Path) -> Justfile {
        std::fs::write(root.join("justfile"), "lint:\n    cargo clippy\n").unwrap();
        Justfile::load(root).unwrap()
    }

    #[test]
    fn runnable_repo_paths_require_shebang_or_executable_and_reject_arbitrary_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("ci")).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("ci/check.sh"), "#!/bin/sh\n").unwrap();
        std::fs::write(root.join("README.md"), "# Goodfetch\n").unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(root.join("docs/guide.md"), "# Guide\n").unwrap();
        std::fs::write(root.join("ci/data.toml"), "version = 1\n").unwrap();

        let justfile = minimal_justfile(root);
        let cli = sample_cli();

        assert!(exists("ci/check.sh", root, &justfile, &cli));
        assert!(exists("ci/check.sh --fast", root, &justfile, &cli));
        assert!(!exists("ci/no-such.sh", root, &justfile, &cli));
        assert!(!exists("./README.md", root, &justfile, &cli));
        assert!(!exists("./Cargo.toml", root, &justfile, &cli));
        assert!(!exists("docs/guide.md", root, &justfile, &cli));
        assert!(!exists("ci/data.toml", root, &justfile, &cli));
        assert!(!exists("../etc/passwd", root, &justfile, &cli));
        assert!(!exists("/bin/sh", root, &justfile, &cli));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let bin = root.join("ci/runner");
            std::fs::write(&bin, b"\x7fELF").unwrap();
            assert!(!exists("ci/runner", root, &justfile, &cli));
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(exists("ci/runner", root, &justfile, &cli));
        }
    }

    #[test]
    fn is_command_validates_flags_after_positionals_and_rejects_unexpected_positionals() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let justfile = minimal_justfile(root);
        let cli = sample_cli();

        // Commands accepting no positional arguments reject extra positionals.
        assert!(exists("xtask modules", root, &justfile, &cli));
        assert!(exists("xtask modules --check", root, &justfile, &cli));
        assert!(!exists("xtask modules unexpected", root, &justfile, &cli));
        assert!(!exists(
            "xtask modules unexpected --no-such",
            root,
            &justfile,
            &cli
        ));

        // Flags taking values consume their value word and still validate subsequent flags.
        assert!(exists(
            "xtask register check --today 2026-11-01",
            root,
            &justfile,
            &cli
        ));
        assert!(exists(
            "xtask register check --today=2026-11-01",
            root,
            &justfile,
            &cli
        ));
        assert!(exists(
            "xtask register check -t 2026-11-01",
            root,
            &justfile,
            &cli
        ));
        assert!(!exists(
            "xtask register check --today",
            root,
            &justfile,
            &cli
        ));
        assert!(!exists(
            "xtask register check --today 2026-11-01 --bogus",
            root,
            &justfile,
            &cli
        ));
        assert!(!exists(
            "xtask register check --today 2026-11-01 extra-pos",
            root,
            &justfile,
            &cli
        ));

        // Positional args do not short-circuit flag validation or exceed positional capacity.
        assert!(exists("xtask one-pos foo", root, &justfile, &cli));
        assert!(exists("xtask one-pos foo --check", root, &justfile, &cli));
        assert!(!exists("xtask one-pos foo --bogus", root, &justfile, &cli));
        assert!(!exists("xtask one-pos foo bar", root, &justfile, &cli));

        // Variadic positionals still validate trailing flags.
        assert!(exists(
            "xtask multi-pos a b c --strict",
            root,
            &justfile,
            &cli
        ));
        assert!(!exists(
            "xtask multi-pos a b c --bogus",
            root,
            &justfile,
            &cli
        ));

        // Optional-subcommand commands (like `xtask runtimes`) pass both bare and with subcommand,
        // while required-subcommand commands (like `xtask register` and bare `xtask`) are rejected.
        assert!(!exists("xtask", root, &justfile, &cli));
        assert!(!exists("xtask register", root, &justfile, &cli));
        assert!(exists("xtask runtimes", root, &justfile, &cli));
        assert!(exists("xtask runtimes export", root, &justfile, &cli));
        assert!(!exists("xtask runtimes bogus", root, &justfile, &cli));

        // Verify against the real xtask CLI definition (`Runtimes { command: Option<...> }`).
        let real_cli = <crate::Cli as clap::CommandFactory>::command();
        assert!(exists("xtask runtimes", root, &justfile, &real_cli));
        assert!(!exists("xtask runtimes export", root, &justfile, &real_cli));
        assert!(exists(
            "xtask runtimes export ids pre-merge",
            root,
            &justfile,
            &real_cli
        ));
        assert!(!exists("xtask register", root, &justfile, &real_cli));
    }
}
