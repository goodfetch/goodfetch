//! An issue's acceptance criteria ask no proof under artificial load
//! (TESTING.md, A flaky test found after merge; owner, 2026-11-18): a flaky
//! or timing fix is proven by its cause named and removed, one normal run and
//! the gate, never by `stress-ng`, busy loops or a count of runs in a row
//! (ten or more, or `just repeat` with such a count: a product's own rules
//! count fewer).
//! `just load-proofs <issue>` checks one issue before it takes
//! `ready-for-agent` and before a run or relay takes it; the sweep checks
//! every open issue.
//!
//! Only what an issue asks for is checked: the lines of a section whose
//! heading names its acceptance criteria, down to the next heading as high
//! or higher, and every task-list item. A description of what happened under
//! load asks for nothing.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is a repository tool on no Shared path: ADR 0140 counts the regex compiles of product code, through CountedWork"
)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::LazyLock;

use anyhow::{Context as _, Result, bail};
use regex::Regex;
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::check::{self, Finding};
use crate::environment::Environment;
use crate::github::{self, List};

/// `xtask load-proofs`'s commands.
#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Checks one issue's acceptance criteria and task-list items: fails on
    /// each line that asks for `stress-ng`, busy loops or runs in a row.
    /// With `--file`, checks a local Markdown draft offline without calling GitHub.
    Check {
        /// The issue's number (mutually exclusive with `--file`).
        #[arg(required_unless_present = "file", conflicts_with = "file")]
        issue: Option<u64>,
        /// Check a local Markdown draft file offline without GitHub authentication.
        #[arg(long, value_name = "PATH", conflicts_with = "issue")]
        file: Option<PathBuf>,
        #[command(flatten)]
        github: github::Arguments,
    },
    /// The same check over every open issue; changes nothing in the tracker.
    Sweep {
        #[command(flatten)]
        github: github::Arguments,
    },
}

pub(crate) fn run(command: Command, environment: &Environment) -> Result<ExitCode> {
    match command {
        Command::Check {
            issue: _,
            file: Some(file),
            github: _,
        } => {
            let resolved = environment.path(&file);
            let body = std::fs::read_to_string(&resolved)
                .with_context(|| format!("reading draft {}", resolved.display()))?;
            let label = file.display().to_string();
            Ok(check::report(&findings_for(&label, &body)))
        }
        Command::Check {
            issue: Some(issue),
            file: None,
            github,
        } => {
            let issue: Issue = github
                .authenticated(environment.token())?
                .get(&format!("/repos/{}/issues/{issue}", github.repository))?;
            Ok(check::report(&issue.check_findings()?))
        }
        Command::Check {
            issue: None,
            file: None,
            ..
        } => bail!("either an issue number or `--file <path>` is required"),
        Command::Sweep { github } => {
            let issues: Vec<Issue> = github.authenticated(environment.token())?.get_all(
                &format!("/repos/{}/issues?state=open", github.repository),
                List::Array,
            )?;
            let findings: Vec<Finding> = issues.iter().flat_map(Issue::sweep_findings).collect();
            Ok(check::report(&findings))
        }
    }
}

/// An issue as GitHub's REST interface answers it.
#[derive(Deserialize)]
struct Issue {
    number: u64,
    body: Option<String>,
    /// Present when the "issue" is a pull request.
    pull_request: Option<IgnoredAny>,
}

impl Issue {
    fn check_findings(&self) -> Result<Vec<Finding>> {
        if self.pull_request.is_some() {
            bail!("#{} is a pull request, not an issue", self.number);
        }
        Ok(self.findings())
    }

    fn sweep_findings(&self) -> Vec<Finding> {
        if self.pull_request.is_some() {
            return Vec::new();
        }
        self.findings()
    }

    fn findings(&self) -> Vec<Finding> {
        findings_for(
            &format!("#{}", self.number),
            self.body.as_deref().unwrap_or_default(),
        )
    }
}

fn findings_for(subject_prefix: &str, body: &str) -> Vec<Finding> {
    asks(body)
        .into_iter()
        .map(|ask| {
            Finding::new(
                "load-proof",
                format!("{subject_prefix} line {}", ask.line),
                format!(
                    "asks for \"{}\": a flaky or timing fix is proven by its cause named and removed, one normal run and the gate, never under artificial load (TESTING.md, A flaky test found after merge)",
                    ask.words
                ),
            )
        })
        .collect()
}

/// One line that asks for a proof under artificial load.
#[derive(Debug, PartialEq, Eq)]
struct Ask {
    /// From 1.
    line: usize,
    /// The words that ask, as written.
    words: String,
}

/// A count of ten or more, in digits or in the words an issue spells one
/// with: a product's own rules count fewer ("retries three times in a row").
const COUNT: &str = r"(?:[1-9]\d+|ten|twenty|fifty|a hundred|hundred)";

/// What a passing run may be called between its count and its noun; a run
/// called anything else ("failed runs in a row") counts a product's runs.
const PASSING: &str = r"(?:(?:passing|green|clean|successful|normal)\s+)?";

static PROOF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\bstress-ng\b|\bbusy[- ]?(?:loops?|wait(?:s|ing)?)\b|\b{COUNT}\s+{PASSING}(?:runs?|passes|iterations|times)\s+(?:in\s+a\s+row|back[- ]to[- ]back)\b|\b{COUNT}\s+consecutive\s+{PASSING}(?:runs?|passes|iterations)\b|\bjust\s+repeat\s+{COUNT}\b"
    ))
    .expect("invariant: a valid pattern")
});

/// A Markdown heading, its `#`s captured, or a line that is only bold text,
/// as `**Acceptance criteria**` heads a section in older issues.
static HEADING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(#{1,6})\s+.*|\*\*[^*]+\*\*:?)\s*$").expect("invariant: a valid pattern")
});

/// A bold-only line heads a section below every Markdown heading.
const BOLD_LEVEL: usize = 7;

static TASK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*[-*+]\s+\[[ xX]\]").expect("invariant: a valid pattern"));

/// Determiners and adjectives that may sit directly between a negation cue
/// and the load-proof phrase it modifies.
const NEGATED_MODIFIERS: &str = concat!(
    r"(?:\s+(?:any|a|an|the|more|extra|additional|further|artificial|manual|",
    r"explicit|new|remaining|unbounded|synchronous|blocking)){0,2}",
);

/// Matches a negation directly governing the load-proof phrase immediately
/// after it within the same clause (e.g. `"zero busy-wait loops"`,
/// `"without `stress-ng`"`, `"does not use busy loops"`,
/// `"avoid busy-wait"`). Does not cross punctuation boundaries (`,`, `;`,
/// `.`, `:`, `/`), conjunctions (`and`, `or`), arbitrary nouns, or bare
/// exit-status `0` (`"Exits 0 on 50 runs in a row"`, `"Zero failures, 50
/// runs in a row"`, `"No busy-wait and 50 runs in a row"` all fail).
static NEGATION_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        concat!(
            r"(?i)(?:^|[\s(\[\u{{2013}}\u{{2014}}])",
            r"(?:",
            r"(?:no|zero|without|never|not|avoids?|avoiding|bans?|banning|",
            r"forbids?|forbidding|prohibits?|prohibiting|",
            r"eliminates?|eliminating|removes?|removing|removed|free\s+of)",
            r"|",
            r"(?:never|not|don't|doesn't|didn't|won't|cannot|can't)",
            r"\s+(?:use|using|uses|run|running|runs|add|adding|adds|have|having|has|",
            r"need|needs|needing|require|requires|requiring|",
            r"contain|contains|containing|introduce|introduces|introducing)",
            r"|",
            r"without\s+(?:using|running|adding|having|needing|requiring|",
            r"containing|introducing)",
            r")",
            r"{mods}",
            r"\s+[`'\x22]*$",
        ),
        mods = NEGATED_MODIFIERS,
    ))
    .expect("invariant: a valid pattern")
});

/// Narrow allowance for a negated wait-mechanism pair immediately before a
/// `busy-wait` / `busy-loop` match (e.g. `"no sleep or busy-wait loops"`,
/// `"without polling or busy-waiting"`). Never applies to run counts,
/// `stress-ng`, or `just repeat`, and never crosses commas, slashes, or `and`.
static BUSY_WAIT_PAIR_NEGATION_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        concat!(
            r"(?i)(?:^|[\s(\[\u{{2013}}\u{{2014}}])",
            r"(?:no|zero|without|never|not|avoids?|avoiding|bans?|banning|",
            r"forbids?|forbidding|prohibits?|prohibiting|",
            r"eliminates?|eliminating|removes?|removing|removed|free\s+of)",
            r"{mods}",
            r"\s+[`'\x22]?(?:sleep(?:s|ing)?|poll(?:s|ing)?)[`'\x22]?",
            r"\s+(?:or|nor)",
            r"{mods}",
            r"\s+[`'\x22]*$",
        ),
        mods = NEGATED_MODIFIERS,
    ))
    .expect("invariant: a valid pattern")
});

fn is_busy_wait_match(matched: &str) -> bool {
    matched
        .as_bytes()
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"busy"))
}

/// Whether `matched` starting at byte offset `start` in `line` is directly
/// negated within its own clause.
fn is_negated(line: &str, start: usize, matched: &str) -> bool {
    let prefix = &line[..start];
    let clause = prefix
        .rsplit_once(['.', ';', '!', '?', ',', ':', '/'])
        .map_or(prefix, |(_, tail)| tail);
    NEGATION_PREFIX.is_match(clause)
        || (is_busy_wait_match(matched) && BUSY_WAIT_PAIR_NEGATION_PREFIX.is_match(clause))
}

/// Each line of `body` that asks for a proof under artificial load.
fn asks(body: &str) -> Vec<Ask> {
    // The level of the heading that opened the acceptance criteria, while
    // their section lasts.
    let mut acceptance: Option<usize> = None;
    let mut in_code = false;
    let mut asks = Vec::new();
    for (index, line) in body.lines().enumerate() {
        if line.trim_start().starts_with("```") {
            in_code = !in_code;
        } else if !in_code && let Some(heading) = HEADING.captures(line) {
            let level = heading.get(1).map_or(BOLD_LEVEL, |hashes| hashes.len());
            if acceptance.is_some_and(|opened| level <= opened) {
                acceptance = None;
            }
            if acceptance.is_none() && line.to_lowercase().contains("acceptance") {
                acceptance = Some(level);
            }
            continue;
        }
        if !(acceptance.is_some() || TASK.is_match(line)) {
            continue;
        }
        if let Some(found) = PROOF
            .find_iter(line)
            .find(|m| !is_negated(line, m.start(), m.as_str()))
        {
            asks.push(Ask {
                line: index + 1,
                words: found.as_str().to_owned(),
            });
        }
    }
    asks
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A heading that names the acceptance criteria starts their section, a
    /// heading as high or higher ends it, a deeper one or a line in a code
    /// block does not, and a bold-only line is the deepest heading.
    #[rstest::rstest]
    #[case::the_next_heading("### Acceptance criteria\n\nIt passes 50 runs in a row.\n\n### Notes\n\nIt failed 50 runs in a row.\n", &[3])]
    #[case::a_deeper_heading("## Acceptance criteria\n\n### Timing\n\nIt passes 50 runs in a row.\n\n# Notes\n\nIt failed 50 runs in a row.\n", &[5])]
    #[case::a_code_block("## Acceptance criteria\n\n```sh\n# run it\n```\n\nIt passes 50 runs in a row.\n", &[7])]
    #[case::bold_headings("**Acceptance criteria**\n\nIt passes 50 runs in a row.\n\n**Notes**\n\nIt failed 50 runs in a row.\n", &[3])]
    #[case::bold_inside("## Acceptance criteria\n\n**Timing**\n\nIt passes 50 runs in a row.\n", &[5])]
    fn the_acceptance_section_holds_its_lines(#[case] body: &str, #[case] lines: &[usize]) {
        let found: Vec<usize> = asks(body).iter().map(|ask| ask.line).collect();

        assert_eq!(found, lines);
    }

    #[rstest::rstest]
    #[case::zero_busy_wait_loops("- [ ] Uses zero busy-wait loops in the poll loop.\n")]
    #[case::no_busy_waiting("- [ ] No busy-waiting or sleep calls remain.\n")]
    #[case::no_sleep_or_busy_wait("- [ ] No sleep or busy-wait loops in shutdown.\n")]
    #[case::without_polling("- [ ] Resolves without polling or busy-waiting.\n")]
    #[case::without_stress_ng("- [ ] Verified without `stress-ng`.\n")]
    #[case::do_not_use_busy_loop("- [ ] Does not use busy loops when waiting for readiness.\n")]
    #[case::avoid_busy_wait("- [ ] Avoid busy-wait loops on the connection path.\n")]
    #[case::eliminates_busy_wait("- [ ] Eliminates busy-wait loops on the connection path.\n")]
    #[case::no_sleep_plain("- [ ] No sleep in tests; waits on an explicit channel signal.\n")]
    #[case::no_sleeps_or_polling("- [ ] No sleeps or polling in the readiness wait.\n")]
    fn negated_load_terms_are_allowed(#[case] body: &str) {
        assert_eq!(asks(body), vec![]);
    }

    #[rstest::rstest]
    #[case::zero_failures_in_runs(
        "- [ ] Zero failures across 50 runs in a row.\n",
        "50 runs in a row"
    )]
    #[case::never_flakes_consecutive(
        "- [ ] Never flakes over 20 consecutive runs.\n",
        "20 consecutive runs"
    )]
    #[case::no_errors_under_stress_ng("- [ ] No errors under `stress-ng --cpu 8`.\n", "stress-ng")]
    #[case::negated_then_positive(
        "- [ ] Zero busy-wait loops, and passes 50 runs in a row.\n",
        "50 runs in a row"
    )]
    #[case::zero_failures_comma_runs(
        "- [ ] Zero failures, 50 runs in a row.\n",
        "50 runs in a row"
    )]
    #[case::no_busy_wait_and_runs("- [ ] No busy-wait and 50 runs in a row.\n", "50 runs in a row")]
    #[case::zero_busy_wait_comma_runs(
        "- [ ] Zero busy-wait, 50 runs in a row.\n",
        "50 runs in a row"
    )]
    #[case::no_busy_wait_comma_stress_ng("- [ ] No busy-wait, stress-ng --cpu 4.\n", "stress-ng")]
    #[case::never_flakes_comma_consecutive(
        "- [ ] Never flakes, 20 consecutive runs.\n",
        "20 consecutive runs"
    )]
    #[case::exits_zero_on_runs("- [ ] Exits 0 on 50 runs in a row.\n", "50 runs in a row")]
    #[case::exits_zero_for_runs("- [ ] Exits 0 for 50 runs in a row.\n", "50 runs in a row")]
    #[case::no_failures_comma_repeat("- [ ] No failures, just repeat 50.\n", "just repeat 50")]
    #[case::no_sleep_or_runs("- [ ] No sleep or 50 runs in a row.\n", "50 runs in a row")]
    #[case::no_failures_colon_runs("- [ ] No failures: 50 runs in a row.\n", "50 runs in a row")]
    #[case::no_failures_slash_runs("- [ ] No failures / 50 runs in a row.\n", "50 runs in a row")]
    #[case::no_failures_or_busy_wait("- [ ] No failures or busy-wait.\n", "busy-wait")]
    #[case::no_sleep_comma_busy_wait("- [ ] No sleep, busy-wait.\n", "busy-wait")]
    #[case::no_sleep_and_busy_wait("- [ ] No sleep and busy-wait.\n", "busy-wait")]
    #[case::no_busy_wait_or_runs("- [ ] No busy-wait or 50 runs in a row.\n", "50 runs in a row")]
    fn positive_load_proofs_beside_negation_still_fail(
        #[case] body: &str,
        #[case] expected_words: &str,
    ) {
        let found = asks(body);
        assert_eq!(found.len(), 1, "unexpected findings: {found:?}");
        assert_eq!(found[0].words, expected_words);
    }
}
