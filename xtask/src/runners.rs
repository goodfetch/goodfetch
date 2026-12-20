//! The workspace's four test runners, nextest, Vitest, Playwright and
//! pytest, as every command that names a test knows them: a test's ID as its
//! runner names it, each runner's listing of the workspace's tests
//! ([`listing`]), and the patterns that select tests on its command line.
//! The quarantine list, the stress run, the Journey check, the gate and
//! `xtask repeat` all name tests this way.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs, process, and std::env::var* (ADR 0059) bans target async/library crates (STYLE.md)"
)]

mod cache;
pub(crate) mod listing;

use std::fmt;
use std::path::Path;

use anyhow::{Result, bail};
use serde::Deserialize;

/// Options controlling how a runner lists workspace tests.
#[derive(Default)]
pub(crate) struct ListingOptions<'a> {
    pub(crate) cargo_profile: Option<&'a str>,
    pub(crate) nextest_profile: Option<&'a str>,
    pub(crate) target_directory: Option<&'a Path>,
    pub(crate) changed_since: Option<&'a str>,
    pub(crate) test_suite: Option<&'a str>,
    pub(crate) quick: bool,
    pub(crate) extra_args: &'a [String],
    pub(crate) extra_env: &'a [(&'a str, &'a str)],
}

/// A test runner: the quarantine list, the stress run and the gate name
/// tests by it.
#[derive(clap::ValueEnum, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
#[value(rename_all = "lowercase")]
pub(crate) enum Runner {
    Nextest,
    Vitest,
    Playwright,
    Pytest,
}

impl Runner {
    pub(crate) const ALL: [Self; 4] = [Self::Nextest, Self::Vitest, Self::Playwright, Self::Pytest];

    /// The runner of `name`, as the list writes it.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|runner| runner.name() == name)
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Nextest => "nextest",
            Self::Vitest => "vitest",
            Self::Playwright => "playwright",
            Self::Pytest => "pytest",
        }
    }
}

/// A test as its runner names it:
/// - nextest: `<binary ID> <test name>`, as `cargo nextest list` prints it;
/// - Vitest: the full name, its suites and title joined by ` > `;
/// - Playwright: the file, then its suites and title, joined by ` › `;
/// - pytest: the node ID, `tests/test_page.py::test_title`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TestId(String);

impl TestId {
    /// The ID of a test of `runner`; a nextest ID names its binary and its test.
    pub(crate) fn parse(runner: Runner, id: &str) -> Result<Self> {
        if id.trim().is_empty() {
            bail!("a test ID is empty");
        }
        if runner == Runner::Nextest && !id.contains(' ') {
            bail!("nextest test `{id}` is not `<binary ID> <test name>`");
        }
        Ok(Self(id.to_owned()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// The test's name within its binary, which nextest's `--skip` matches.
    pub(crate) fn nextest_name(&self) -> &str {
        self.0.split_once(' ').map_or(&self.0, |(_, name)| name)
    }

    /// The nextest binary's ID, the part before the first space.
    pub(crate) fn nextest_binary(&self) -> &str {
        self.0.split_once(' ').map_or(&self.0, |(binary, _)| binary)
    }
}

impl fmt::Display for TestId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The pattern that matches exactly `tests` of Playwright, which matches a
/// pattern against the project, the file and the titles joined by spaces.
pub(crate) fn playwright_pattern(tests: &[&TestId]) -> String {
    wrap_pattern(
        tests.iter().map(|test| playwright_alternative(test)),
        PLAYWRIGHT_AROUND,
    )
}

/// Playwright patterns matching `tests`, in order, each at most `max_bytes`
/// bytes long, so every test appears in exactly one pattern.
pub(crate) fn playwright_patterns_within(
    tests: &[&TestId],
    max_bytes: usize,
) -> Result<Vec<String>> {
    chunk_patterns(
        tests.iter().map(|test| playwright_alternative(test)),
        PLAYWRIGHT_AROUND,
        max_bytes,
    )
}

/// The pattern that matches exactly `tests` of Vitest by their full names.
pub(crate) fn vitest_pattern(tests: &[&TestId]) -> String {
    wrap_pattern(
        tests.iter().map(|test| vitest_alternative(test)),
        VITEST_AROUND,
    )
}

/// The pattern that matches every Vitest test except `tests`.
pub(crate) fn vitest_exclude_pattern(tests: &[&TestId]) -> String {
    wrap_pattern(
        tests.iter().map(|test| vitest_alternative(test)),
        VITEST_EXCLUDE_AROUND,
    )
}

/// Vitest patterns matching `tests`, in order, each at most `max_bytes`
/// bytes long, so every test appears in exactly one pattern.
pub(crate) fn vitest_patterns_within(tests: &[&TestId], max_bytes: usize) -> Result<Vec<String>> {
    chunk_patterns(
        tests.iter().map(|test| vitest_alternative(test)),
        VITEST_AROUND,
        max_bytes,
    )
}

/// What a Playwright pattern of tests puts before and after their
/// alternatives, joined by `|`, so that each matches a whole path.
const PLAYWRIGHT_AROUND: (&str, &str) = ("(?:^| )(?:", ")(?: |$)");

/// What a Vitest inclusion pattern puts before and after its alternatives.
const VITEST_AROUND: (&str, &str) = ("^(?:", ")$");

/// What a Vitest exclusion pattern puts before and after its alternatives.
const VITEST_EXCLUDE_AROUND: (&str, &str) = ("^(?!(?:", ")$)");

/// A Playwright test's alternative in a pattern: its path, literal, matching
/// either `/` or `\` in the file segment because Playwright's `--grep` /
/// `--grep-invert` tests `path.relative(rootDir, file)` (which uses `\` on
/// Windows) while [`TestId`] normalizes file paths to `/`.
fn playwright_alternative(test: &TestId) -> String {
    match test.0.split_once(" › ") {
        Some((file, titles)) => {
            let file_pattern = escape_regex_literal(file).replace('/', r"[/\\]");
            let titles_pattern = escape_regex_literal(&titles.replace(" › ", " "));
            format!("{file_pattern} {titles_pattern}")
        }
        None => escape_regex_literal(&test.0),
    }
}

/// A Vitest test's alternative in a pattern: its full name, literal.
fn vitest_alternative(test: &TestId) -> String {
    escape_regex_literal(test.as_str())
}

/// Escapes JavaScript regular expression metacharacters in `text`.
fn escape_regex_literal(text: &str) -> String {
    text.chars()
        .flat_map(|character| {
            let escaped = "\\^$.|?*+()[]{}".contains(character);
            escaped.then_some('\\').into_iter().chain([character])
        })
        .collect()
}

/// The alternatives joined by `|` as a JavaScript regular expression.
fn alternation(texts: impl Iterator<Item = String>) -> String {
    texts.collect::<Vec<_>>().join("|")
}

/// Wraps `alternatives`, joined by `|`, with `before` and `after`.
fn wrap_pattern(
    alternatives: impl Iterator<Item = String>,
    (before, after): (&str, &str),
) -> String {
    let joined = alternation(alternatives);
    format!("{before}{joined}{after}")
}

/// Returns whether appending `|{alternative}{after}` to `open` fits in `max_bytes`.
fn fits_in_open(open: &str, alternative: &str, after: &str, max_bytes: usize) -> bool {
    open.len() + 1 + alternative.len() + after.len() <= max_bytes
}

/// Packs `alternatives`, in order, into `before<alt1|alt2|…>after` patterns
/// each at most `max_bytes` bytes long.
fn chunk_patterns(
    alternatives: impl IntoIterator<Item = String>,
    (before, after): (&str, &str),
    max_bytes: usize,
) -> Result<Vec<String>> {
    let mut patterns = Vec::new();
    let mut open = String::new();
    for alternative in alternatives {
        if !open.is_empty() {
            if fits_in_open(&open, &alternative, after, max_bytes) {
                open.push('|');
                open.push_str(&alternative);
                continue;
            }
            open.push_str(after);
            patterns.push(std::mem::take(&mut open));
        }
        if before.len() + alternative.len() + after.len() > max_bytes {
            bail!("`{alternative}` alone passes the {max_bytes} bytes one pattern may hold");
        }
        open.push_str(before);
        open.push_str(&alternative);
    }
    if !open.is_empty() {
        open.push_str(after);
        patterns.push(open);
    }
    Ok(patterns)
}

/// Classifies whether a test belongs to the heavy (`browser`, `container`,
/// `registry`, E2E, `lazyfs`, `soak`, `journeys`, trybuild `compile_fail`,
/// confirmed slow E2E / Valgrind / harness modules) tier deferred to
/// asynchronous `T3` stress and `20x` `T3` quarantine exit (#4205, #4214;
/// spec `#4339` / N6; ADR 0064 amendment `#4368`).
#[cfg(test)]
pub(crate) fn is_heavy_test(runner: Runner, test: &TestId, test_file: Option<&str>) -> bool {
    is_heavy_test_with_tags(runner, test, test_file, &[])
}

/// Classifies whether a test belongs to the heavy tier using confirmed slow
/// E2E overrides first, then declarative tags when available (Vitest
/// `hermetic`, `browser`, `container`, `registry` cost tags; spec `#4339` /
/// N6), falling back to path/name rules otherwise.
pub(crate) fn is_heavy_test_with_tags(
    runner: Runner,
    test: &TestId,
    test_file: Option<&str>,
    tags: &[String],
) -> bool {
    match runner {
        Runner::Playwright => true,
        Runner::Nextest => is_heavy_nextest(test) || test_file.is_some_and(is_heavy_path),
        Runner::Vitest => {
            if is_heavy_script_e2e(test, test_file, tags) {
                return true;
            }
            if let Some(heavy) = is_heavy_vitest_tags(tags) {
                heavy
            } else {
                test_file.is_some_and(is_heavy_vitest_path)
            }
        }
        Runner::Pytest => {
            is_heavy_script_e2e(test, test_file, tags)
                || test_file.is_some_and(is_heavy_path)
                || is_heavy_path(test.as_str())
        }
    }
}

/// Confirmed slow TypeScript / Python E2E or container harness tests deferred
/// to `HeavyT3` even when tagged `hermetic` (ADR 0064 amendment, 2026-12-02,
/// `#4368`).
fn is_heavy_script_e2e(test: &TestId, test_file: Option<&str>, tags: &[String]) -> bool {
    if tags
        .iter()
        .any(|tag| matches!(tag.as_str(), "J-164" | "J-131" | "j-164" | "j-131"))
    {
        return true;
    }
    let matches_marker = |raw: &str| {
        let normalized = raw.replace('\\', "/").to_ascii_lowercase();
        normalized.contains("j-164")
            || normalized.contains("j164")
            || normalized.contains("j-131")
            || normalized.contains("j131")
            || normalized.contains("n8n-integration")
            || normalized == "test-support/typescript/tests/integrations.test.ts"
            || normalized.ends_with("/test-support/typescript/tests/integrations.test.ts")
            || is_mcp_client_matrix_test(&normalized)
            || normalized == "conformance/mcp/tests/inspector.test.ts"
            || normalized.ends_with("/conformance/mcp/tests/inspector.test.ts")
    };
    test_file.is_some_and(matches_marker) || matches_marker(test.as_str())
}

fn is_mcp_client_matrix_test(normalized: &str) -> bool {
    let tail = normalized
        .strip_prefix("conformance/mcp/tests/")
        .or_else(|| {
            normalized
                .rsplit_once("/conformance/mcp/tests/")
                .map(|(_, tail)| tail)
        });
    tail.is_some_and(|file| {
        !file.contains('/') && file.starts_with("client-matrix") && file.ends_with(".test.ts")
    })
}

/// Evaluates Vitest declarative cost tags: `browser`, `container`, and
/// `registry` classify as heavy (`Some(true)`); `hermetic` classifies as
/// lightweight (`Some(false)`); tests without a cost tag return `None`.
pub(crate) fn is_heavy_vitest_tags(tags: &[String]) -> Option<bool> {
    if tags
        .iter()
        .any(|tag| matches!(tag.as_str(), "browser" | "container" | "registry"))
    {
        return Some(true);
    }
    if tags.iter().any(|tag| tag == "hermetic") {
        return Some(false);
    }
    None
}

fn is_heavy_nextest(test: &TestId) -> bool {
    let name = test.nextest_name();
    let binary = test.nextest_binary();
    is_heavy_nextest_name(name)
        || is_heavy_sink_container(binary, name)
        || is_heavy_collie_browser(binary, name)
        || is_heavy_foxhound_e2e(binary, name)
        || is_heavy_bench_valgrind(binary, name)
        || is_heavy_xtask_harness(binary, name)
        || is_heavy_nextest_binary(binary)
}

fn is_heavy_foxhound_e2e(binary: &str, name: &str) -> bool {
    binary == "goodfetch-foxhound::it"
        && has_segment_prefix(
            name,
            &[
                "exports::",
                "foxhound_heavy::",
                "outcomes::",
                "learned_rules::",
                "governor::",
                "pacing_browser::",
                "partition_handoff::",
                "seeds::",
            ],
        )
}

fn is_heavy_bench_valgrind(binary: &str, name: &str) -> bool {
    binary == "goodfetch-bench::it" && has_segment_prefix(name, &["http_parse::"])
}

fn is_heavy_xtask_harness(binary: &str, name: &str) -> bool {
    (binary == "xtask::it" || binary.starts_with("xtask::it_"))
        && has_segment_prefix(
            name,
            &[
                "stress::",
                "gate_hardening::",
                "pre_merge::",
                "merge_pr::",
                "subblock_resume::",
                "gate::",
                "quick::",
                "test_recipe::",
                "t3_triage::",
            ],
        )
}

fn is_heavy_nextest_name(name: &str) -> bool {
    has_segment_prefix(
        name,
        &[
            "lazyfs::",
            "soak::",
            "journeys::",
            "browser_",
            "browsers::",
            "light_browser::",
            "background_traffic::",
            "container::",
            "docker::",
            "launch::",
            "proxy::",
            "service_manager::",
            "virtual_display::",
            "compile_fail::",
            "endpoint_timing::",
        ],
    )
}

fn is_heavy_sink_container(binary: &str, name: &str) -> bool {
    binary == "goodfetch-sink::it"
        && has_segment_prefix(
            name,
            &[
                "containers::",
                "postgres::",
                "cloud_stores::",
                "mysql_duckdb_smtp::",
                "sftp_ftp::",
            ],
        )
}

fn is_heavy_collie_browser(binary: &str, name: &str) -> bool {
    binary == "goodfetch-collie::it"
        && has_segment_prefix(
            name,
            &[
                "navigation_egress::",
                "request_kinds::",
                "page::",
                "page_events::",
                "locator::",
                "sessions::",
                "source_build::",
            ],
        )
}

fn is_heavy_nextest_binary(binary: &str) -> bool {
    matches!(
        binary,
        "goodfetch-proving-ground::it"
            | "goodfetch-conformance::it"
            | "goodfetch-foxhound-compile-fail::it"
    )
}

fn has_segment_prefix(name: &str, prefixes: &[&str]) -> bool {
    prefixes
        .iter()
        .any(|prefix| name.starts_with(prefix) || name.contains(&format!("::{prefix}")))
}

/// Classifies a Vitest test file path against `vitest.config.ts`'s project
/// layout: `unit` tests live under `src/**/*.test.ts` (lightweight `T2`),
/// whereas `integration` (`**/tests/**/*.test.ts`), `install`
/// (`*.install.test.ts`), `component` (`*.test.tsx`, Playwright Browser Mode),
/// and `visual` (`*.visual.test.ts[x]`) projects are heavy (`T3`).
fn is_heavy_vitest_path(path: &str) -> bool {
    if is_heavy_path(path) {
        return true;
    }
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    normalized.starts_with("tests/")
        || normalized.contains("/tests/")
        || normalized.ends_with(".install.test.ts")
        || normalized.ends_with(".test.tsx")
        || normalized.ends_with(".visual.test.ts")
}

fn is_heavy_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("/e2e/")
        || lower.starts_with("e2e/")
        || lower.contains("/browser/")
        || lower.contains("/browsers/")
        || lower.contains("/container/")
        || lower.contains("/containers/")
        || lower.contains("/integration/")
        || lower.contains("/journeys/")
        || lower.contains("/visual/")
        || lower.contains("lazyfs")
        || lower.contains("soak")
}

#[cfg(test)]
mod tests {
    use super::{
        Runner, TestId, is_heavy_test, is_heavy_test_with_tags, playwright_pattern,
        playwright_patterns_within, vitest_exclude_pattern, vitest_pattern, vitest_patterns_within,
    };

    #[test]
    fn playwright_pattern_escapes_metacharacters_and_joins_segments() {
        let first = TestId::parse(Runner::Playwright, "e2e/home.spec.ts › Home (v1)").unwrap();
        let second = TestId::parse(Runner::Playwright, "e2e/nav.spec.ts › Go [fast]").unwrap();
        let pattern = playwright_pattern(&[&first, &second]);
        assert_eq!(
            pattern,
            r"(?:^| )(?:e2e[/\\]home\.spec\.ts Home \(v1\)|e2e[/\\]nav\.spec\.ts Go \[fast\])(?: |$)"
        );
        let compiled = regex::Regex::new(&pattern).unwrap();
        assert!(compiled.is_match("chromium e2e/home.spec.ts Home (v1)"));
        assert!(compiled.is_match(r"chromium e2e\home.spec.ts Home (v1)"));
        assert!(compiled.is_match(r"e2e\nav.spec.ts Go [fast]"));
        assert!(!compiled.is_match(r"e2e\home.spec.ts Home (v2)"));
    }

    #[test]
    fn playwright_patterns_within_splits_at_byte_limit_and_preserves_order() {
        let first = TestId::parse(Runner::Playwright, "a.spec.ts › one").unwrap();
        let second = TestId::parse(Runner::Playwright, "b.spec.ts › two").unwrap();
        let third = TestId::parse(Runner::Playwright, "c.spec.ts › three").unwrap();

        assert_eq!(
            playwright_patterns_within(&[], 64).unwrap(),
            Vec::<String>::new()
        );

        let single = playwright_pattern(&[&first]);
        let two = playwright_pattern(&[&first, &second]);
        let patterns = playwright_patterns_within(&[&first, &second, &third], two.len()).unwrap();
        assert_eq!(patterns, vec![two, playwright_pattern(&[&third])]);
        assert!(
            patterns
                .iter()
                .all(|pattern| pattern.len() <= playwright_pattern(&[&first, &second]).len())
        );

        let err = playwright_patterns_within(&[&first], single.len() - 1).unwrap_err();
        assert!(err.to_string().contains("passes the"), "{err}");
    }

    #[test]
    fn vitest_patterns_anchor_include_exclude_and_chunk() {
        let first = TestId::parse(Runner::Vitest, "client.test.ts > reconnect (fast)").unwrap();
        let second = TestId::parse(Runner::Vitest, "client.test.ts > retry [1]").unwrap();

        assert_eq!(
            vitest_pattern(&[&first]),
            r"^(?:client\.test\.ts > reconnect \(fast\))$"
        );
        assert_eq!(
            vitest_exclude_pattern(&[&first, &second]),
            r"^(?!(?:client\.test\.ts > reconnect \(fast\)|client\.test\.ts > retry \[1\])$)"
        );

        let one = vitest_pattern(&[&first]);
        let chunked = vitest_patterns_within(&[&first, &second], one.len()).unwrap();
        assert_eq!(chunked, vec![one.clone(), vitest_pattern(&[&second])]);
        assert!(vitest_patterns_within(&[&first], one.len() - 1).is_err());
    }

    #[test]
    fn vitest_heavy_classification_matches_vitest_projects() {
        let id = TestId::parse(Runner::Vitest, "suite > case").unwrap();

        let lightweight_paths = [
            "sdks/typescript/collie/src/collie.test.ts",
            "adapters/collie/ai-sdk/src/index.test.ts",
            "bench/src/stats.test.ts",
            "website/src/search.test.ts",
            "test-support/typescript/src/daemon.test.ts",
        ];
        for path in lightweight_paths {
            assert!(
                !is_heavy_test(Runner::Vitest, &id, Some(path)),
                "expected lightweight T2 classification for `{path}`"
            );
        }

        let heavy_paths = [
            "sdks/typescript/collie/tests/attached.test.ts",
            "sdks/typescript/foxhound/tests/code-free.test.ts",
            "adapters/foxhound/ai-sdk/tests/live.test.ts",
            "test-support/typescript/tests/daemon.test.ts",
            "sdks/typescript/collie/tests/install.install.test.ts",
            "test-support/typescript/tests/browser-state.test.tsx",
            "website/src/hero.visual.test.ts",
            "tests/smoke.test.ts",
        ];
        for path in heavy_paths {
            assert!(
                is_heavy_test(Runner::Vitest, &id, Some(path)),
                "expected heavy T3 classification for `{path}`"
            );
        }

        let pytest_id = TestId::parse(
            Runner::Pytest,
            "sdks/python/collie/tests/test_unit.py::test_ok",
        )
        .unwrap();
        assert!(
            !is_heavy_test(
                Runner::Pytest,
                &pytest_id,
                Some("sdks/python/collie/tests/test_unit.py"),
            ),
            "Vitest `/tests/` rule must not classify Python unit tests as heavy"
        );
    }

    #[test]
    fn vitest_cost_tags_override_path_heuristics() {
        let id = TestId::parse(Runner::Vitest, "suite > case").unwrap();
        let integration_path = Some("sdks/typescript/collie/tests/attached.test.ts");

        assert!(
            !is_heavy_test_with_tags(
                Runner::Vitest,
                &id,
                integration_path,
                &["hermetic".to_owned(), "attached".to_owned()],
            ),
            "hermetic Vitest integration tests must classify as lightweight"
        );

        for heavy_tag in ["browser", "container", "registry"] {
            assert!(
                is_heavy_test_with_tags(
                    Runner::Vitest,
                    &id,
                    integration_path,
                    &[heavy_tag.to_owned()],
                ),
                "`{heavy_tag}` Vitest tests must classify as heavy"
            );
        }
    }

    #[test]
    fn heavy_t3_classifies_confirmed_slow_e2e_valgrind_and_harness_modules() {
        let nextest_heavy = [
            "goodfetch-foxhound::it exports::an_export_answered_is_whole_after_the_engine_is_killed_during_the_next_call",
            "goodfetch-foxhound::it foxhound_heavy::an_export_answered_is_whole_after_the_engine_is_killed_during_the_next_call",
            "goodfetch-foxhound::it outcomes::a_reader_that_stalls_does_not_hold_back_a_crawl_of_the_proving_ground",
            "goodfetch-foxhound::it learned_rules::a_calendar_trap_closes_after_a_hundred_months_and_leaves_the_run_unverified",
            "goodfetch-foxhound::it governor::two_crawls_take_the_governors_http_admissions_in_turn",
            "goodfetch-foxhound::it pacing_browser::a_browser_tier_crawl_lengthens_its_gaps_under_the_adaptive_delay",
            "goodfetch-foxhound::it partition_handoff::membership_changes_hand_off_domains_fenced_with_no_concurrent_fetches",
            "goodfetch-foxhound::it seeds::a_million_seeds_stream_through_add_seeds",
            "goodfetch-bench::it http_parse::parse_extract_runs_wall_and_adblock_median_of_3_when_valgrind_available",
            "xtask::it_heavy_fixtures stress::a_green_stress_run_runs_every_iteration_of_each_count_on_one_test_tools_build",
            "xtask::it_heavy_fixtures gate_hardening::every_gate_step_turns_red_on_a_planted_break",
            "xtask::it_heavy_fixtures pre_merge::runs_chunked_t2_suite",
            "xtask::it_heavy_fixtures merge_pr::surfaces_resume_audit_in_commit_body",
            "xtask::it_gate subblock_resume::l2_nextest_resume_fail_to_pass_blocks_l1_emits_audit_and_ingests_raw_attempts",
            "xtask::it_heavy_fixtures gate::plan_reuses_green_steps",
            "xtask::it_heavy_fixtures quick::a_push_to_a_spec_branch_checks_its_commits_and_static_steps_and_runs_no_quick",
            "xtask::it_gate test_recipe::runs_selected_packages",
            "xtask::it_gate t3_triage::classifies_flaky_and_bisects_deterministic",
        ];
        for raw in nextest_heavy {
            let id = TestId::parse(Runner::Nextest, raw).unwrap();
            assert!(
                is_heavy_test(Runner::Nextest, &id, None),
                "expected HeavyT3 classification for `{raw}`"
            );
        }

        // Slow Vitest E2E / container files stay HeavyT3 even when tagged `hermetic`.
        let vitest_id = TestId::parse(Runner::Vitest, "journey > runs").unwrap();
        for (path, tags) in [
            (
                "sdks/typescript/foxhound/tests/journeys/J-164.test.ts",
                vec!["hermetic".to_owned(), "J-164".to_owned()],
            ),
            (
                "sdks/typescript/collie/tests/journeys/J-131.test.ts",
                vec!["hermetic".to_owned(), "J-131".to_owned()],
            ),
            (
                "integrations/foxhound/core/tests/n8n-integration.test.ts",
                vec!["hermetic".to_owned()],
            ),
            (
                "integrations/collie/core/tests/n8n-integration.test.ts",
                vec!["container".to_owned()],
            ),
            (
                "test-support/typescript/tests/integrations.test.ts",
                vec!["hermetic".to_owned()],
            ),
            (
                "conformance/mcp/tests/client-matrix-collie-stdio.test.ts",
                vec!["hermetic".to_owned()],
            ),
            (
                "conformance/mcp/tests/client-matrix-collie-http.test.ts",
                vec!["hermetic".to_owned()],
            ),
            (
                "conformance/mcp/tests/client-matrix-foxhound-stdio.test.ts",
                vec!["hermetic".to_owned()],
            ),
            (
                "conformance/mcp/tests/client-matrix-foxhound-http.test.ts",
                vec!["hermetic".to_owned()],
            ),
            (
                "conformance/mcp/tests/client-matrix-negotiation.test.ts",
                vec!["hermetic".to_owned()],
            ),
            (
                "conformance/mcp/tests/inspector.test.ts",
                vec!["hermetic".to_owned()],
            ),
        ] {
            assert!(
                is_heavy_test_with_tags(Runner::Vitest, &vitest_id, Some(path), &tags),
                "expected HeavyT3 classification for Vitest `{path}`"
            );
        }
        assert!(
            !is_heavy_test_with_tags(
                Runner::Vitest,
                &vitest_id,
                Some("conformance/mcp/tests/conformance.test.ts"),
                &["hermetic".to_owned()],
            ),
            "unrelated conformance.test.ts must stay lightweight"
        );

        // Heavy Python journeys stay HeavyT3 with or without an explicit test_file.
        for raw in [
            "sdks/python/foxhound/tests/journeys/test_j164.py::test_j164",
            "sdks/python/collie/tests/journeys/test_j131.py::test_j131",
        ] {
            let id = TestId::parse(Runner::Pytest, raw).unwrap();
            assert!(
                is_heavy_test(Runner::Pytest, &id, None),
                "expected HeavyT3 classification for pytest `{raw}`"
            );
        }

        // Unrelated fast modules stay lightweight.
        let fast = TestId::parse(Runner::Nextest, "xtask::it repeat::batches").unwrap();
        assert!(!is_heavy_test(Runner::Nextest, &fast, None));
    }
}
