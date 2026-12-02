//! Shared Rust helpers for running extracted docs code samples (`trycmd`
//! console blocks, `rmcp` MCP request/answer pairs, and `rustdoc` fixtures)
//! against a local Proving ground and writing runner case-count reports
//! (ADRs 0068, 0070 and 0097).
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous test-support helper reading manifest files and running CLI/MCP commands in temp folders"
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::Value;

mod mcp;
mod suites;

pub use mcp::{json_matches_expected, play_mcp_pair, play_mcp_requests, read_mcp_pair};
pub use suites::{
    run_rmcp_docs_samples, run_rustdoc_proving_ground_fixture, run_rustdoc_wrong_import_fixture,
    run_trycmd_docs_samples,
};

/// Placeholder written by `xtask docs-samples extract` in place of the online
/// Proving ground origin.
pub const DOCS_ORIGIN_PLACEHOLDER: &str = "__GOODFETCH_DOCS_ORIGIN__";

/// Online Proving ground origin that no extracted or materialized sample may
/// ever reach.
pub const DOCS_ONLINE_ORIGIN: &str = "https://proving-ground.goodfetch.dev";

/// Details of a `.trycmd` command that exited with an unexpected status code.
#[derive(Debug)]
pub struct TrycmdExitFailure {
    /// Source `.trycmd` file.
    pub source_path: PathBuf,
    /// Zero-based step index.
    pub step: usize,
    /// Program name.
    pub program: String,
    /// Expected exit status.
    pub expected: i32,
    /// Actual exit status.
    pub actual: i32,
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
}

/// Details of a `.trycmd` stdout or stderr output mismatch.
#[derive(Debug)]
pub struct TrycmdOutputMismatch {
    /// Source `.trycmd` file.
    pub source_path: PathBuf,
    /// Zero-based step index.
    pub step: usize,
    /// Program name.
    pub program: String,
    /// Expected output text.
    pub expected: String,
    /// Actual output text.
    pub actual: String,
    /// Captured stderr (populated for stdout mismatches).
    pub stderr: String,
}

/// Typed errors returned by the docs-samples helpers (STYLE.md).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DocsSamplesError {
    /// Reading, writing, or creating a file or directory failed.
    #[error("I/O error while {context} `{}`: {source}", path.display())]
    Io {
        /// Short operation label (`reading`, `writing`, `creating`).
        context: &'static str,
        /// Path involved.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Parsing a manifest or MCP pair JSON file failed.
    #[error("invalid JSON in `{}`: {source}", path.display())]
    Json {
        /// Path of the JSON file.
        path: PathBuf,
        /// Underlying JSON parse error.
        #[source]
        source: serde_json::Error,
    },
    /// Serializing JSON failed.
    #[error("JSON serialization failed: {0}")]
    Serialize(#[from] serde_json::Error),
    /// A materialized sample still referenced the online Proving ground origin.
    #[error("{}: still contains online origin {DOCS_ONLINE_ORIGIN}", path.display())]
    OnlineOrigin {
        /// Source sample path.
        path: PathBuf,
    },
    /// A `.trycmd` block had malformed command or exit-status syntax.
    #[error("invalid trycmd syntax: {message}")]
    TrycmdParse {
        /// Human-readable parse error.
        message: String,
    },
    /// Spawning a command step failed.
    #[error("step {step} (`{program}`): failed to spawn: {source}")]
    Spawn {
        /// Zero-based step index.
        step: usize,
        /// Program name.
        program: String,
        /// Underlying spawn error.
        #[source]
        source: std::io::Error,
    },
    /// A `.trycmd` command exited with an unexpected status code.
    #[error(
        "{} step {} (`{}`): expected exit {} but got {}\nstdout:\n{}\nstderr:\n{}",
        .0.source_path.display(),
        .0.step,
        .0.program,
        .0.expected,
        .0.actual,
        .0.stdout,
        .0.stderr
    )]
    ExitStatus(Box<TrycmdExitFailure>),
    /// A `.trycmd` command's stdout did not match its expected output.
    #[error(
        "{} step {} (`{}`): stdout mismatch\nexpected:\n{}\nactual:\n{}\nstderr:\n{}",
        .0.source_path.display(),
        .0.step,
        .0.program,
        .0.expected,
        .0.actual,
        .0.stderr
    )]
    StdoutMismatch(Box<TrycmdOutputMismatch>),
    /// A `.trycmd` command's stderr did not match its expected output.
    #[error(
        "{} step {} (`{}`): stderr mismatch\nexpected:\n{}\nactual:\n{}",
        .0.source_path.display(),
        .0.step,
        .0.program,
        .0.expected,
        .0.actual
    )]
    StderrMismatch(Box<TrycmdOutputMismatch>),
    /// Playing an MCP request/answer pair failed.
    #[error("MCP docs sample failure: {message}")]
    Mcp {
        /// Failure detail.
        message: String,
    },
    /// Child stdout emitted non-JSON-RPC bytes during an MCP session.
    #[error("MCP stdout framing violation: {message}")]
    StrictStdoutViolation {
        /// Offending line and child stderr.
        message: String,
    },
    /// Starting or configuring the Proving ground / Daemon / browser cache failed.
    #[error("test environment setup failed: {message}")]
    Setup {
        /// Failure detail.
        message: String,
    },
    /// One or more extracted samples failed in a batch run.
    #[error("one or more docs samples failed:\n{details}")]
    BatchFailed {
        /// Combined per-sample diagnostics.
        details: String,
    },
}

/// Parsed `target/docs-samples/manifest.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    /// Every extracted sample entry.
    pub samples: Vec<Sample>,
}

/// One entry of `target/docs-samples/manifest.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct Sample {
    /// Source page or README path.
    pub page: String,
    /// Product rendering (`collie` or `foxhound`).
    pub rendering: String,
    /// Opening fence line in the source.
    pub line: usize,
    /// Fence language.
    pub language: String,
    /// Fence markers.
    pub markers: Vec<String>,
    /// Runner name (`vitest`, `pytest`, `rustdoc`, `trycmd`, `rmcp`).
    pub runner: String,
    /// Product whose executable/packages run or check the sample.
    pub product: String,
    /// Check mode (`run`, `static`, `listed`).
    pub check: SampleCheck,
    /// Relative path under `target/docs-samples/`.
    pub file: Option<String>,
    /// Source lines where the online origin was replaced.
    pub origin: Vec<usize>,
}

/// How a sample is verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SampleCheck {
    /// Executed against a local Proving ground.
    Run,
    /// Statically checked only.
    Static,
    /// Listed only.
    Listed,
}

/// Runner case-count report read by `xtask docs-samples check --runner-counts`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunnerCountReport {
    /// Runner name (`trycmd`, `rmcp`, etc.).
    pub runner: String,
    /// Product (`collie` or `foxhound`).
    pub product: String,
    /// Number of cases executed.
    pub count: usize,
    /// Active gate or suite run ID, when set via `GOODFETCH_DOCS_SAMPLES_RUN_ID`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

/// Returns the external per-run counts directory for docs-samples runner
/// reports (`GOODFETCH_DOCS_SAMPLES_COUNTS_DIR` when set, otherwise
/// `<target>/docs-samples-counts` beside `manifest_dir`).
#[must_use]
pub fn docs_samples_counts_dir(manifest_dir: &Path) -> PathBuf {
    if let Ok(dir) = std::env::var("GOODFETCH_DOCS_SAMPLES_COUNTS_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    manifest_dir
        .parent()
        .unwrap_or(manifest_dir)
        .join("docs-samples-counts")
}

/// Returns the active docs-samples run ID from `GOODFETCH_DOCS_SAMPLES_RUN_ID`
/// when set and non-empty.
#[must_use]
pub fn active_docs_samples_run_id() -> Option<String> {
    std::env::var("GOODFETCH_DOCS_SAMPLES_RUN_ID")
        .ok()
        .filter(|value| !value.is_empty())
}

/// Parsed `.trycmd` console command block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrycmdStep {
    /// Program name (first word after `$ `).
    pub program: String,
    /// Arguments passed to `program`.
    pub args: Vec<String>,
    /// Expected exit code (`0` when omitted).
    pub exit_code: i32,
    /// Expected stdout lines (`...` matches zero or more lines; `[..]` matches
    /// any substring within a line).
    pub expected_stdout: Vec<String>,
    /// Expected stderr lines when specified (`None` means stderr must be empty
    /// when `exit_code == 0`).
    pub expected_stderr: Option<Vec<String>>,
}

/// Parsed MCP request/answer pair from `target/docs-samples/mcp/`.
#[derive(Debug, Clone, Deserialize)]
pub struct McpPair {
    /// JSON-RPC request object (`method`, `params`).
    pub request: Value,
    /// Expected JSON-RPC response subset (`result` or `error`).
    pub answer: Value,
}

/// Reads `manifest.json` from `path`.
///
/// # Errors
/// Returns [`DocsSamplesError`] when the file cannot be read or parsed.
pub fn read_manifest(path: &Path) -> Result<Manifest, DocsSamplesError> {
    let raw = std::fs::read_to_string(path).map_err(|source| DocsSamplesError::Io {
        context: "reading",
        path: path.to_path_buf(),
        source,
    })?;
    serde_json::from_str(&raw).map_err(|source| DocsSamplesError::Json {
        path: path.to_path_buf(),
        source,
    })
}

/// Selects manifest entries for `runner`, `product`, and `check`.
#[must_use]
pub fn select_samples<'a>(
    manifest: &'a Manifest,
    runner: &str,
    product: &str,
    check: SampleCheck,
) -> Vec<&'a Sample> {
    manifest
        .samples
        .iter()
        .filter(|sample| {
            sample.runner == runner && sample.product == product && sample.check == check
        })
        .collect()
}

/// Copies `source` to `target` with `__GOODFETCH_DOCS_ORIGIN__` replaced by
/// `origin`, failing if the online origin still appears.
///
/// # Errors
/// Returns [`DocsSamplesError`] if the file cannot be read/written or still
/// contains the online Proving ground origin.
pub fn materialize_sample(
    source: &Path,
    target: &Path,
    origin: &str,
) -> Result<String, DocsSamplesError> {
    let raw = std::fs::read_to_string(source).map_err(|source_err| DocsSamplesError::Io {
        context: "reading",
        path: source.to_path_buf(),
        source: source_err,
    })?;
    let substituted = raw.replace(DOCS_ORIGIN_PLACEHOLDER, origin);
    if substituted.contains(DOCS_ONLINE_ORIGIN) {
        return Err(DocsSamplesError::OnlineOrigin {
            path: source.to_path_buf(),
        });
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|source_err| DocsSamplesError::Io {
            context: "creating",
            path: parent.to_path_buf(),
            source: source_err,
        })?;
    }
    std::fs::write(target, &substituted).map_err(|source_err| DocsSamplesError::Io {
        context: "writing",
        path: target.to_path_buf(),
        source: source_err,
    })?;
    Ok(substituted)
}

/// Writes a runner case-count JSON file for `xtask docs-samples check`.
///
/// # Errors
/// Returns [`DocsSamplesError`] if the file cannot be serialized or written.
pub fn write_runner_count(path: &Path, report: &RunnerCountReport) -> Result<(), DocsSamplesError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| DocsSamplesError::Io {
            context: "creating",
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let body = serde_json::to_string_pretty(report)?;
    std::fs::write(path, format!("{body}\n")).map_err(|source| DocsSamplesError::Io {
        context: "writing",
        path: path.to_path_buf(),
        source,
    })
}

/// Parses a `.trycmd` Markdown file containing one or more ` ```console `
/// sessions (`$ <cmd>`, optional `? <code>`, optional `? stderr`, and expected
/// output lines).
///
/// # Errors
/// Returns [`DocsSamplesError::TrycmdParse`] when a `$ ` line has no program
/// name, has invalid shell quoting, or has an invalid `? <code>` exit status.
pub fn parse_trycmd(contents: &str) -> Result<Vec<TrycmdStep>, DocsSamplesError> {
    let mut steps = Vec::new();
    let mut in_console = false;
    let mut current: Option<TrycmdStep> = None;
    let mut in_stderr = false;

    for line in contents.lines() {
        let trimmed = line.trim();
        if !in_console {
            if trimmed.starts_with("```console") {
                in_console = true;
            }
            continue;
        }
        if trimmed == "```" {
            if let Some(step) = current.take() {
                steps.push(step);
            }
            in_console = false;
            in_stderr = false;
            continue;
        }
        if let Some(cmd) = line.strip_prefix("$ ") {
            if let Some(step) = current.take() {
                steps.push(step);
            }
            in_stderr = false;
            let words = split_shell_words(cmd)?;
            let Some((program, args)) = words.split_first() else {
                return Err(DocsSamplesError::TrycmdParse {
                    message: "empty `$ ` command in trycmd block".to_owned(),
                });
            };
            current = Some(TrycmdStep {
                program: program.clone(),
                args: args.to_vec(),
                exit_code: 0,
                expected_stdout: Vec::new(),
                expected_stderr: None,
            });
        } else if line == "? stderr" {
            if let Some(step) = current.as_mut() {
                step.expected_stderr = Some(Vec::new());
                in_stderr = true;
            }
        } else if let Some(code_str) = line.strip_prefix("? ") {
            let code =
                code_str
                    .trim()
                    .parse::<i32>()
                    .map_err(|err| DocsSamplesError::TrycmdParse {
                        message: format!("invalid exit code `{code_str}`: {err}"),
                    })?;
            if let Some(step) = current.as_mut() {
                step.exit_code = code;
            }
        } else if let Some(step) = current.as_mut() {
            if in_stderr {
                if let Some(stderr_lines) = step.expected_stderr.as_mut() {
                    stderr_lines.push(line.to_owned());
                }
            } else {
                step.expected_stdout.push(line.to_owned());
            }
        }
    }
    if let Some(step) = current.take() {
        steps.push(step);
    }
    Ok(steps)
}

/// Splits a shell command line into words, preserving empty quoted arguments
/// (`""` / `''`) and supporting backslash escapes outside single quotes.
fn split_shell_words(input: &str) -> Result<Vec<String>, DocsSamplesError> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some('\''), '\'') | (Some('"'), '"') => {
                quote = None;
                has_token = true;
            }
            (Some('"'), '\\') => {
                match chars.peek().copied() {
                    Some(escaped @ ('"' | '\\' | '$' | '`')) => {
                        chars.next();
                        current.push(escaped);
                    }
                    Some(_) => current.push('\\'),
                    None => {
                        return Err(DocsSamplesError::TrycmdParse {
                            message: "trailing backslash inside double-quoted argument".to_owned(),
                        });
                    }
                }
                has_token = true;
            }
            (None, '"' | '\'') => {
                quote = Some(ch);
                has_token = true;
            }
            (None, '\\') => {
                let Some(escaped) = chars.next() else {
                    return Err(DocsSamplesError::TrycmdParse {
                        message: "trailing backslash in command line".to_owned(),
                    });
                };
                current.push(escaped);
                has_token = true;
            }
            (None, c) if c.is_whitespace() => {
                if has_token {
                    words.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            (_, c) => {
                current.push(c);
                has_token = true;
            }
        }
    }
    if let Some(open) = quote {
        return Err(DocsSamplesError::TrycmdParse {
            message: format!("unclosed `{open}` quote in command line"),
        });
    }
    if has_token {
        words.push(current);
    }
    Ok(words)
}

/// Checks whether a single actual line matches a trycmd expected line with
/// `[..]` inline wildcards.
#[must_use]
pub fn line_matches_trycmd(expected: &str, actual: &str) -> bool {
    let parts: Vec<&str> = expected.split("[..]").collect();
    if parts.len() == 1 {
        return expected == actual;
    }
    let Some((first, rest)) = parts.split_first() else {
        return true;
    };
    let Some(mut remaining) = actual.strip_prefix(first) else {
        return false;
    };
    let Some((last, middle)) = rest.split_last() else {
        return remaining.is_empty();
    };
    for segment in middle {
        let Some(pos) = remaining.find(segment) else {
            return false;
        };
        remaining = &remaining[pos + segment.len()..];
    }
    remaining.ends_with(last)
}

/// Checks whether `actual` output matches `expected` trycmd lines (`...`
/// matches zero or more lines; `[..]` matches any substring within a line) in
/// O(m * n) time via dynamic programming.
#[must_use]
pub fn output_matches_trycmd(expected: &[String], actual: &str) -> bool {
    let actual_lines: Vec<&str> = actual.lines().collect();
    let n = actual_lines.len();
    let mut dp = vec![false; n + 1];
    dp[0] = true;

    for pat in expected {
        let mut next = vec![false; n + 1];
        if pat == "..." {
            next[0] = dp[0];
            for j in 1..=n {
                next[j] = dp[j] || next[j - 1];
            }
        } else {
            for j in 1..=n {
                if dp[j - 1] && line_matches_trycmd(pat, actual_lines[j - 1]) {
                    next[j] = true;
                }
            }
        }
        dp = next;
    }
    dp[n]
}

/// Runs one materialized `.trycmd` file with a cleared environment (only `env`
/// is passed; no ambient host `GOODFETCH_*` variables or `GOODFETCH_DOCS_ORIGIN`
/// leak into the child), resolving command names in `binaries`.
///
/// # Errors
/// Returns [`DocsSamplesError`] describing any parse, spawn, exit-code, stdout,
/// or stderr mismatch.
pub fn run_trycmd_file(
    source: &Path,
    work_dir: &Path,
    origin: &str,
    binaries: &BTreeMap<String, PathBuf>,
    env: &[(String, String)],
) -> Result<(), DocsSamplesError> {
    let name = source
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sample.trycmd");
    let target = work_dir.join(name);
    let contents = materialize_sample(source, &target, origin)?;
    let steps = parse_trycmd(&contents)?;
    for (idx, step) in steps.iter().enumerate() {
        let program_path = binaries
            .get(&step.program)
            .cloned()
            .unwrap_or_else(|| PathBuf::from(&step.program));
        let mut cmd = Command::new(&program_path);
        cmd.env_clear().args(&step.args).current_dir(work_dir);
        for (key, value) in env {
            cmd.env(key, value);
        }
        let output = cmd.output().map_err(|err| DocsSamplesError::Spawn {
            step: idx,
            program: step.program.clone(),
            source: err,
        })?;
        let status = output.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if status != step.exit_code {
            return Err(DocsSamplesError::ExitStatus(Box::new(TrycmdExitFailure {
                source_path: source.to_path_buf(),
                step: idx,
                program: step.program.clone(),
                expected: step.exit_code,
                actual: status,
                stdout,
                stderr,
            })));
        }
        if !output_matches_trycmd(&step.expected_stdout, &stdout) {
            return Err(DocsSamplesError::StdoutMismatch(Box::new(
                TrycmdOutputMismatch {
                    source_path: source.to_path_buf(),
                    step: idx,
                    program: step.program.clone(),
                    expected: step.expected_stdout.join("\n"),
                    actual: stdout,
                    stderr,
                },
            )));
        }
        match &step.expected_stderr {
            Some(expected_err) => {
                if !output_matches_trycmd(expected_err, &stderr) {
                    return Err(DocsSamplesError::StderrMismatch(Box::new(
                        TrycmdOutputMismatch {
                            source_path: source.to_path_buf(),
                            step: idx,
                            program: step.program.clone(),
                            expected: expected_err.join("\n"),
                            actual: stderr,
                            stderr: String::new(),
                        },
                    )));
                }
            }
            None if step.exit_code == 0 && !stderr.is_empty() => {
                return Err(DocsSamplesError::StderrMismatch(Box::new(
                    TrycmdOutputMismatch {
                        source_path: source.to_path_buf(),
                        step: idx,
                        program: step.program.clone(),
                        expected: String::new(),
                        actual: stderr,
                        stderr: String::new(),
                    },
                )));
            }
            None => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
