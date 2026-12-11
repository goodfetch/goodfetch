//! Whether a command an enforced or telemetry row names exists: a recipe or alias of the
//! justfile, a command of `xtask`, a file of the repository, or text a recipe
//! runs.

#![expect(
    clippy::disallowed_methods,
    reason = "xtask is a synchronous CLI binary checking whether register commands exist in justfile or xtask/src/lint/table.rs"
)]

use std::path::Path;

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
        Some(program) if program.contains('/') => root.join(program).is_file(),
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

/// Whether `words` walk `xtask`'s commands: each word a subcommand while there
/// are any, each `--flag` one its command takes. A word past the last
/// subcommand is that command's value.
fn is_command<'a>(xtask: &clap::Command, words: impl Iterator<Item = &'a str>) -> bool {
    let mut command = xtask;
    for word in words {
        if let Some(flag) = word.strip_prefix("--") {
            let flag = flag.split('=').next().unwrap_or(flag);
            if !command
                .get_arguments()
                .any(|argument| argument.get_long() == Some(flag))
            {
                return false;
            }
        } else if command.has_subcommands() {
            match command.find_subcommand(word) {
                Some(subcommand) => command = subcommand,
                None => return false,
            }
        } else {
            return true;
        }
    }
    !command.has_subcommands()
}
