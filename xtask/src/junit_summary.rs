//! The failure summary on a job's page (ADR 0061; TESTING.md, Sharding,
//! caching and reports): every failed test of the job's JUnit files, with
//! its failure's first lines and the `goodfetch-test-seed=<n>` lines it
//! printed, so a contributor reads the failure without opening the logs.
//! Every test job runs it, pass or fail. A JUnit file it cannot read is
//! reported on the page and fails the command, never skipped.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result};

use crate::check::{self, Finding};
use crate::environment::Environment;
use crate::junit::{self, Ending, TestCase};
use crate::output;

/// How many of a failure's lines the page shows.
const FIRST_LINES: usize = 15;

/// How many failed tests the page lists; a job past it is broken, not
/// unlucky, and GitHub refuses a step summary over 1 MiB.
const LISTED_AT_MOST: usize = 100;

/// Maximum UTF-8 byte length of any single rendered line in the summary, so a
/// single massive assertion line cannot blow past GitHub's 1 MiB cap.
const MAX_LINE_BYTES: usize = 2048;

/// Maximum UTF-8 byte length of the entire rendered summary (half of GitHub's
/// 1 MiB `$GITHUB_STEP_SUMMARY` limit, leaving headroom for other steps).
const MAX_SUMMARY_BYTES: usize = 512 * 1024;

/// Maximum UTF-8 byte length reserved for the malformed-JUnit section.
const MAX_MALFORMED_BYTES: usize = 64 * 1024;

/// Maximum number of malformed JUnit findings listed before summarizing the rest.
const MALFORMED_AT_MOST: usize = 100;

/// The line test support prints when it creates a test's seed.
pub(crate) const SEED_PREFIX: &str = "goodfetch-test-seed=";

/// `xtask junit-summary`'s arguments.
#[derive(clap::Args)]
pub(crate) struct Arguments {
    /// The folder of the job's JUnit files, each `<runner>[-<suffix>].xml`.
    #[arg(long, default_value = "target/junit")]
    junit: PathBuf,
    /// The file the summary is appended to, such as `$GITHUB_STEP_SUMMARY`.
    #[arg(long)]
    summary: PathBuf,
}

/// A failed test, from the JUnit file that holds it.
struct Failed {
    file: String,
    case: TestCase,
}

pub(crate) fn run(arguments: &Arguments, environment: &Environment) -> Result<ExitCode> {
    let folder = environment.path(&arguments.junit);
    let files = junit_files(&folder)?;
    let mut failed = Vec::new();
    let mut malformed = Vec::new();
    for file in &files {
        let path = folder.join(file);
        match read(&path, file) {
            Ok(cases) => failed.extend(
                cases
                    .into_iter()
                    .filter(|case| case.ending == Ending::Failed)
                    .map(|case| Failed {
                        file: file.clone(),
                        case,
                    }),
            ),
            Err(error) => malformed.push(Finding::new(
                "malformed-junit",
                arguments
                    .junit
                    .join(file)
                    .to_string_lossy()
                    .replace('\\', "/"),
                format!("{error:#}"),
            )),
        }
    }
    output::append(
        &environment.path(&arguments.summary),
        &summary(files.len(), &failed, &malformed),
    )?;
    Ok(check::report(&malformed))
}

/// The `.xml` files directly in `folder` and in its `repeat-<count>/`
/// folders, where a job that ran tests several counts of times puts each
/// count's (`just stress`), as `/`-separated paths from `folder`, sorted;
/// none when the folder does not exist, as when the job stopped before its
/// tests.
fn junit_files(folder: &Path) -> Result<Vec<String>> {
    if !folder.is_dir() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for (name, path) in entries(folder)? {
        if path.is_file() && is_xml(&name) {
            files.push(name);
        } else if path.is_dir() && name.starts_with(REPEAT_FOLDER) {
            for (inner, inner_path) in entries(&path)? {
                if inner_path.is_file() && is_xml(&inner) {
                    files.push(format!("{name}/{inner}"));
                }
            }
        }
    }
    files.sort();
    Ok(files)
}

/// The prefix of a folder whose files ran its count of times.
const REPEAT_FOLDER: &str = "repeat-";

/// The UTF-8 names in `folder`, with their paths.
fn entries(folder: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut entries = Vec::new();
    for entry in
        std::fs::read_dir(folder).with_context(|| format!("listing {}", folder.display()))?
    {
        let entry = entry.with_context(|| format!("listing {}", folder.display()))?;
        if let Some(name) = entry.file_name().to_str() {
            entries.push((name.to_owned(), entry.path()));
        }
    }
    Ok(entries)
}

fn is_xml(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("xml"))
}

fn read(path: &Path, file: &str) -> Result<Vec<TestCase>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let name = file.rsplit('/').next().unwrap_or(file);
    junit::test_cases(junit::runner(name), &text)
}

fn omitted_failed_footer(remaining: usize, truncated_for_size: bool) -> String {
    if truncated_for_size {
        format!(
            "\n{} omitted from this summary (512 KiB limit); see the uploaded JUnit files.\n",
            count(remaining, "more failed test")
        )
    } else {
        format!(
            "\n{} are in the JUnit files the job uploads.\n",
            count(remaining, "more failed test")
        )
    }
}

fn omitted_malformed_footer(remaining: usize) -> String {
    format!(
        "\n{} omitted from this summary.\n",
        count(remaining, "more malformed JUnit file")
    )
}

fn malformed_section(malformed: &[Finding]) -> String {
    if malformed.is_empty() {
        return String::new();
    }
    let mut text = String::from("\n### Malformed JUnit files\n\n");
    let max_footer_bytes = omitted_malformed_footer(malformed.len()).len();
    let cap = malformed.len().min(MALFORMED_AT_MOST);
    let mut listed = 0;
    for finding in &malformed[..cap] {
        let subject = truncate_utf8(&finding.subject, MAX_LINE_BYTES);
        let message = truncate_utf8(&finding.message, MAX_LINE_BYTES);
        let line = format!("- `{subject}`: {message}\n");
        let is_last = listed + 1 == malformed.len();
        let reserved = if is_last { 0 } else { max_footer_bytes };
        if text.len() + line.len() + reserved > MAX_MALFORMED_BYTES {
            break;
        }
        text.push_str(&line);
        listed += 1;
    }
    if listed < malformed.len() {
        text.push_str(&omitted_malformed_footer(malformed.len() - listed));
    }
    text
}

fn summary(files: usize, failed: &[Failed], malformed: &[Finding]) -> String {
    let mut text = String::from("### Failed tests\n\n");
    if files == 0 {
        text.push_str("The job wrote no JUnit file.\n");
    } else if failed.is_empty() {
        let _ = writeln!(text, "No test failed in {}.", count(files, "JUnit file"));
    } else {
        let _ = writeln!(
            text,
            "{} failed in {}.",
            count(failed.len(), "test"),
            count(files, "JUnit file")
        );
    }
    let malformed_text = malformed_section(malformed);
    let max_failed_footer_bytes = omitted_failed_footer(failed.len(), true).len();
    let cap = failed.len().min(LISTED_AT_MOST);
    let mut listed = 0;
    let mut truncated_for_size = false;
    for item in &failed[..cap] {
        let entry = format!("\n{}", section(item));
        let is_last = listed + 1 == failed.len();
        let reserved = if is_last { 0 } else { max_failed_footer_bytes };
        if text.len() + entry.len() + reserved + malformed_text.len() > MAX_SUMMARY_BYTES {
            truncated_for_size = true;
            break;
        }
        text.push_str(&entry);
        listed += 1;
    }
    if listed < failed.len() {
        text.push_str(&omitted_failed_footer(
            failed.len() - listed,
            truncated_for_size,
        ));
    }
    text.push_str(&malformed_text);
    text
}

/// Truncates `text` to at most `max_bytes` UTF-8 bytes on a char boundary,
/// appending `…` when truncated.
fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    const ELLIPSIS: &str = "…";
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes < ELLIPSIS.len() {
        let mut end = max_bytes.min(text.len());
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_owned();
    }
    let mut end = max_bytes - ELLIPSIS.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = String::with_capacity(end + ELLIPSIS.len());
    truncated.push_str(&text[..end]);
    truncated.push_str(ELLIPSIS);
    truncated
}

/// `n` and `noun`, plural unless `n` is 1.
fn count(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// One failed test's heading, file, seeds and first lines.
fn section(failed: &Failed) -> String {
    let case = &failed.case;
    let mut text = format!("#### `{}`\n\n", truncate_utf8(&case.test, MAX_LINE_BYTES));
    let seeds = seeds(case);
    if seeds.is_empty() {
        let _ = writeln!(
            text,
            "In `{}`.",
            truncate_utf8(&failed.file, MAX_LINE_BYTES)
        );
    } else {
        let seeds: Vec<String> = seeds.iter().map(|seed| format!("`{seed}`")).collect();
        let line = format!("In `{}`, with {}.", failed.file, seeds.join(", "));
        let _ = writeln!(text, "{}", truncate_utf8(&line, MAX_LINE_BYTES));
    }
    let lines = first_lines(case);
    if !lines.is_empty() {
        let fence = fence(&lines);
        let _ = write!(text, "\n{fence}text\n{}\n{fence}\n", lines.join("\n"));
    }
    text
}

/// The seed lines the test printed, each once, in the order printed.
fn seeds(case: &TestCase) -> Vec<&str> {
    let failure = case
        .first_failure
        .as_ref()
        .map_or("", |failure| failure.text.as_str());
    let mut seeds = Vec::new();
    for line in case.output.lines().chain(failure.lines()) {
        let line = line.trim();
        let is_seed = line
            .strip_prefix(SEED_PREFIX)
            .is_some_and(|seed| !seed.is_empty() && seed.bytes().all(|byte| byte.is_ascii_digit()));
        if is_seed && !seeds.contains(&line) {
            seeds.push(line);
        }
    }
    seeds
}

/// Collects all distinct `goodfetch-test-seed=<u64>` values from a JUnit test
/// case's captured output, failure text, or failure message in first-seen order
/// (`F-04`, `SPEC-6`).
fn extract_test_seeds(case: &TestCase) -> Vec<u64> {
    let mut distinct = Vec::new();
    let mut push_unique = |seed: u64| {
        if !distinct.contains(&seed) {
            distinct.push(seed);
        }
    };
    for line in seeds(case) {
        if let Some(seed) = line
            .strip_prefix(SEED_PREFIX)
            .and_then(|raw| raw.parse::<u64>().ok())
        {
            push_unique(seed);
        }
    }
    let failure_text = case
        .first_failure
        .as_ref()
        .map_or("", |failure| failure.text.as_str());
    let failure_message = case
        .first_failure
        .as_ref()
        .and_then(|failure| failure.message.as_deref())
        .unwrap_or("");
    for text in [case.output.as_str(), failure_text, failure_message] {
        collect_test_seeds_from_text(text, &mut push_unique);
    }
    distinct
}

/// Extracts the first `goodfetch-test-seed=<u64>` value from a JUnit test case's
/// captured output, failure text, or failure message (`F-04`), emitting a
/// warning via `output::error` when conflicting seed values appear (`SPEC-6`).
pub(crate) fn extract_test_seed(case: &TestCase) -> Option<u64> {
    let distinct = extract_test_seeds(case);
    if distinct.len() > 1 {
        let seeds_list: Vec<String> = distinct.iter().map(u64::to_string).collect();
        output::error(&format!(
            "warning: conflicting `{SEED_PREFIX}` values for `{}` ({}); using first ({})",
            case.test,
            seeds_list.join(", "),
            distinct[0]
        ));
    }
    distinct.first().copied()
}

fn collect_test_seeds_from_text(text: &str, push_unique: &mut impl FnMut(u64)) {
    let mut rest = text;
    while let Some(idx) = rest.find(SEED_PREFIX) {
        let after = &rest[idx + SEED_PREFIX.len()..];
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty()
            && let Ok(seed) = digits.parse::<u64>()
        {
            push_unique(seed);
        }
        rest = after;
    }
}

/// The failure's first lines: its message, unless its text's first line
/// already says it, then its text, without the common indent.
fn first_lines(case: &TestCase) -> Vec<String> {
    let Some(failure) = case.first_failure.as_ref() else {
        return Vec::new();
    };
    let body: Vec<&str> = failure.text.lines().map(str::trim_end).collect();
    let start = body
        .iter()
        .position(|line| !line.is_empty())
        .unwrap_or(body.len());
    let end = body
        .iter()
        .rposition(|line| !line.is_empty())
        .map_or(start, |last| last + 1);
    let body = &body[start..end];
    let indent = body
        .iter()
        .filter(|line| !line.is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);
    let mut raw_lines: Vec<&str> = Vec::with_capacity(FIRST_LINES + 1);
    if let Some(message) = failure.message.as_deref().map(str::trim)
        && !message.is_empty()
        && !body.first().is_some_and(|first| first.contains(message))
    {
        for line in message.lines().map(str::trim_end) {
            raw_lines.push(line);
            if raw_lines.len() > FIRST_LINES {
                break;
            }
        }
    }
    if raw_lines.len() <= FIRST_LINES {
        for line in body {
            raw_lines.push(line.get(indent..).unwrap_or(""));
            if raw_lines.len() > FIRST_LINES {
                break;
            }
        }
    }
    let truncated_count = raw_lines.len() > FIRST_LINES;
    if truncated_count {
        raw_lines.truncate(FIRST_LINES);
    }
    let mut lines: Vec<String> = raw_lines
        .into_iter()
        .map(|line| truncate_utf8(line, MAX_LINE_BYTES))
        .collect();
    if truncated_count {
        lines.push("…".to_owned());
    }
    lines
}

/// A code fence longer than any run of backticks in `lines`.
fn fence(lines: &[String]) -> String {
    let longest = lines
        .iter()
        .flat_map(|line| line.split(|character| character != '`'))
        .map(str::len)
        .max()
        .unwrap_or(0);
    "`".repeat((longest + 1).max(3))
}

#[cfg(test)]
mod tests {
    use super::{extract_test_seed, extract_test_seeds};
    use crate::junit::{Ending, Failure, TestCase};

    fn case_with(output: &str, msg: Option<&str>, text: &str) -> TestCase {
        TestCase {
            test: "pkg::it seeded".to_owned(),
            suite: "pkg::it".to_owned(),
            classname: String::new(),
            ending: Ending::Failed,
            failures: 1,
            duration_seconds: 0.01,
            first_failure: Some(Failure {
                message: msg.map(str::to_owned),
                text: text.to_owned(),
            }),
            output: output.to_owned(),
            stdout: output.to_owned(),
        }
    }

    #[test]
    fn extract_test_seed_reads_from_output_failure_text_and_message() {
        assert_eq!(
            extract_test_seed(&case_with("goodfetch-test-seed=42424242\n", None, "")),
            Some(42_424_242)
        );
        assert_eq!(
            extract_test_seed(&case_with(
                "",
                None,
                "panic at line 10 (goodfetch-test-seed=987654321)"
            )),
            Some(987_654_321)
        );
        assert_eq!(
            extract_test_seed(&case_with("", Some("failed goodfetch-test-seed=777"), "")),
            Some(777)
        );
        assert_eq!(
            extract_test_seed(&case_with("goodfetch-test-seed=notanumber", None, "")),
            None
        );
        assert_eq!(
            extract_test_seed(&case_with("no seed here", None, "")),
            None
        );
    }

    #[test]
    fn extract_test_seeds_detects_conflicting_seeds_and_deduplicates_identical_values() {
        let conflicting = case_with(
            "goodfetch-test-seed=111\n",
            Some("failed goodfetch-test-seed=222"),
            "panic (goodfetch-test-seed=111)",
        );
        assert_eq!(extract_test_seeds(&conflicting), vec![111, 222]);
        assert_eq!(extract_test_seed(&conflicting), Some(111));

        let inline_conflict = case_with(
            "",
            None,
            "first goodfetch-test-seed=111 then goodfetch-test-seed=222",
        );
        assert_eq!(extract_test_seeds(&inline_conflict), vec![111, 222]);
        assert_eq!(extract_test_seed(&inline_conflict), Some(111));

        let duplicate = case_with(
            "goodfetch-test-seed=111\n",
            Some("goodfetch-test-seed=111"),
            "goodfetch-test-seed=111",
        );
        assert_eq!(extract_test_seeds(&duplicate), vec![111]);
    }
}
