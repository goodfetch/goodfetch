//! Shared Rust helpers for running extracted docs code samples (`trycmd`
//! console blocks and `rmcp` MCP request/answer pairs) against a local Proving
//! ground and writing runner case-count reports (ADRs 0068 and 0097).
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous test-support helper reading manifest files and running CLI commands in temp folders"
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Placeholder written by `xtask docs-samples extract` in place of the online
/// Proving ground origin.
pub const DOCS_ORIGIN_PLACEHOLDER: &str = "__GOODFETCH_DOCS_ORIGIN__";

/// Online Proving ground origin that no extracted or materialized sample may
/// ever reach.
pub const DOCS_ONLINE_ORIGIN: &str = "https://proving-ground.goodfetch.dev";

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
/// Returns an error string when the file cannot be read or parsed.
pub fn read_manifest(path: &Path) -> Result<Manifest, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|err| format!("reading {}: {err}", path.display()))?;
    serde_json::from_str(&raw).map_err(|err| format!("parsing {}: {err}", path.display()))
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
/// Returns an error string if the file cannot be read/written or still contains
/// the online Proving ground origin.
pub fn materialize_sample(source: &Path, target: &Path, origin: &str) -> Result<String, String> {
    let raw = std::fs::read_to_string(source)
        .map_err(|err| format!("reading {}: {err}", source.display()))?;
    let substituted = raw.replace(DOCS_ORIGIN_PLACEHOLDER, origin);
    if substituted.contains(DOCS_ONLINE_ORIGIN) {
        return Err(format!(
            "{}: still contains online origin {DOCS_ONLINE_ORIGIN}",
            source.display()
        ));
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("creating {}: {err}", parent.display()))?;
    }
    std::fs::write(target, &substituted)
        .map_err(|err| format!("writing {}: {err}", target.display()))?;
    Ok(substituted)
}

/// Writes a runner case-count JSON file for `xtask docs-samples check`.
///
/// # Errors
/// Returns an error string if the file cannot be written.
pub fn write_runner_count(path: &Path, report: &RunnerCountReport) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("creating {}: {err}", parent.display()))?;
    }
    let body = serde_json::to_string_pretty(report)
        .map_err(|err| format!("serializing runner count: {err}"))?;
    std::fs::write(path, format!("{body}\n"))
        .map_err(|err| format!("writing {}: {err}", path.display()))
}

/// Parses a `.trycmd` Markdown file containing one or more ` ```console `
/// sessions (`$ <cmd>`, optional `? <code>`, and expected stdout lines).
///
/// # Errors
/// Returns an error string when a `$ ` line has no program name or an invalid
/// `? <code>` exit status.
pub fn parse_trycmd(contents: &str) -> Result<Vec<TrycmdStep>, String> {
    let mut steps = Vec::new();
    let mut in_console = false;
    let mut current: Option<TrycmdStep> = None;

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
            continue;
        }
        if let Some(cmd) = line.strip_prefix("$ ") {
            if let Some(step) = current.take() {
                steps.push(step);
            }
            let words = split_shell_words(cmd);
            let Some((program, args)) = words.split_first() else {
                return Err("empty `$ ` command in trycmd block".to_owned());
            };
            current = Some(TrycmdStep {
                program: program.clone(),
                args: args.to_vec(),
                exit_code: 0,
                expected_stdout: Vec::new(),
            });
        } else if let Some(code_str) = line.strip_prefix("? ") {
            let code = code_str
                .trim()
                .parse::<i32>()
                .map_err(|err| format!("invalid exit code `{code_str}`: {err}"))?;
            if let Some(step) = current.as_mut() {
                step.exit_code = code;
            }
        } else if let Some(step) = current.as_mut() {
            step.expected_stdout.push(line.to_owned());
        }
    }
    if let Some(step) = current.take() {
        steps.push(step);
    }
    Ok(steps)
}

fn split_shell_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in input.chars() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => quote = Some(ch),
            (None, c) if c.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            (_, c) => current.push(c),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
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

/// Checks whether `actual` stdout matches `expected` trycmd lines (`...`
/// matches zero or more lines, `[..]` matches any substring within a line).
#[must_use]
pub fn output_matches_trycmd(expected: &[String], actual: &str) -> bool {
    let actual_lines: Vec<&str> = actual.lines().collect();
    match_lines(expected, &actual_lines)
}

fn match_lines(expected: &[String], actual: &[&str]) -> bool {
    match (expected.first(), actual.first()) {
        (None, None) => true,
        (Some(pat), _) if pat == "..." => {
            match_lines(&expected[1..], actual)
                || (!actual.is_empty() && match_lines(expected, &actual[1..]))
        }
        (Some(pat), Some(line)) => {
            line_matches_trycmd(pat, line) && match_lines(&expected[1..], &actual[1..])
        }
        _ => false,
    }
}

/// Runs one materialized `.trycmd` file, resolving command names in `binaries`
/// (e.g. `"goodfetch-collie"` -> executable path) and passing `env`.
///
/// # Errors
/// Returns an error describing any command, exit-code, or output mismatch.
pub fn run_trycmd_file(
    source: &Path,
    work_dir: &Path,
    origin: &str,
    binaries: &BTreeMap<String, PathBuf>,
    env: &[(String, String)],
) -> Result<(), String> {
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
        cmd.args(&step.args)
            .current_dir(work_dir)
            .env("GOODFETCH_DOCS_ORIGIN", origin);
        for (key, value) in env {
            cmd.env(key, value);
        }
        let output = cmd
            .output()
            .map_err(|err| format!("step {idx} (`{}`): failed to spawn: {err}", step.program))?;
        let status = output.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if status != step.exit_code {
            return Err(format!(
                "{} step {idx} (`{}`): expected exit {} but got {status}\nstdout:\n{stdout}\nstderr:\n{stderr}",
                source.display(),
                step.program,
                step.exit_code
            ));
        }
        if !output_matches_trycmd(&step.expected_stdout, &stdout) {
            return Err(format!(
                "{} step {idx} (`{}`): stdout mismatch\nexpected:\n{}\nactual:\n{stdout}",
                source.display(),
                step.program,
                step.expected_stdout.join("\n")
            ));
        }
    }
    Ok(())
}

/// Reads and materializes one MCP request/answer pair JSON file.
///
/// # Errors
/// Returns an error string if the file cannot be read, contains the online
/// origin, or fails JSON parsing.
pub fn read_mcp_pair(source: &Path, work_dir: &Path, origin: &str) -> Result<McpPair, String> {
    let name = source
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("pair.json");
    let target = work_dir.join(name);
    let contents = materialize_sample(source, &target, origin)?;
    serde_json::from_str(&contents).map_err(|err| format!("parsing {}: {err}", source.display()))
}

/// Checks whether `actual` JSON matches every field specified in `expected`
/// (objects match by subset of keys; arrays and scalars match exactly).
#[must_use]
pub fn json_matches_expected(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Object(exp_map), Value::Object(act_map)) => exp_map.iter().all(|(k, v)| {
            act_map
                .get(k)
                .is_some_and(|act_v| json_matches_expected(v, act_v))
        }),
        (Value::Array(exp_arr), Value::Array(act_arr)) => {
            exp_arr.len() == act_arr.len()
                && exp_arr
                    .iter()
                    .zip(act_arr.iter())
                    .all(|(e, a)| json_matches_expected(e, a))
        }
        _ => expected == actual,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trycmd_runner_substitutes_origin_matches_wildcards_and_fails_on_changed_output() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("sample.trycmd");
        std::fs::write(
            &source,
            "```console\n$ echo __GOODFETCH_DOCS_ORIGIN__/catalog\nhttp://127.0.0.1:[..]/catalog\n```\n",
        )
        .unwrap();

        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let bins = BTreeMap::new();
        run_trycmd_file(&source, &work, "http://127.0.0.1:43210", &bins, &[])
            .expect("matching trycmd sample should pass");

        // Mutate expected output so the runner fails when output changes.
        std::fs::write(
            &source,
            "```console\n$ echo __GOODFETCH_DOCS_ORIGIN__/catalog\nhttp://127.0.0.1:[..]/wrong\n```\n",
        )
        .unwrap();
        let err = run_trycmd_file(&source, &work, "http://127.0.0.1:43210", &bins, &[])
            .expect_err("changed trycmd output must fail");
        assert!(err.contains("stdout mismatch"), "unexpected error: {err}");
    }

    #[test]
    fn materialize_sample_refuses_online_origin() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("bad.trycmd");
        std::fs::write(
            &source,
            "$ collie fetch https://proving-ground.goodfetch.dev/x\n",
        )
        .unwrap();

        let err = materialize_sample(
            &source,
            &dir.path().join("out.trycmd"),
            "http://127.0.0.1:1",
        )
        .expect_err("online origin must be refused");
        assert!(err.contains("online origin"), "unexpected error: {err}");
    }

    #[test]
    fn mcp_pair_matching_passes_subset_and_fails_on_changed_answer() {
        let expected = json!({ "result": { "content": [{ "type": "text", "text": "ok" }] } });
        let actual_ok = json!({
            "result": {
                "content": [{ "type": "text", "text": "ok" }],
                "isError": false
            }
        });
        let actual_bad = json!({
            "result": {
                "content": [{ "type": "text", "text": "changed" }]
            }
        });
        assert!(json_matches_expected(&expected, &actual_ok));
        assert!(!json_matches_expected(&expected, &actual_bad));
    }
}
