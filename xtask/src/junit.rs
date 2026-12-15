//! The test cases of a JUnit XML file, named the way each runner's own
//! listing names them (the test quarantine list's IDs, TESTING.md):
//! - nextest: `<binary ID> <test name>`, its test suite then its test case;
//! - Vitest: the test case's name, its suites and title joined by ` > `;
//! - Playwright: the file (the class name), then the name, joined by ` › `;
//! - pytest: the node ID, `<module path>.py::<name>`, from the dotted class
//!   name;
//! - any other runner: the class name and the name, joined by a space.
//!
//! Each case keeps its first failure and what it printed, which the failure
//! summary shows. A file that is not well-formed XML, or holds no test
//! suite, is an error, never an empty file.
//!
//! Size: one concern — JUnit XML parsing, canonical runner test-ID naming,
//! per-crate nextest splitting, and deterministic multi-attempt JUnit merging.

pub(crate) mod manifest;

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, bail, ensure};
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesEnd, BytesRef, BytesStart, Event};
use quick_xml::{Reader, Writer, XmlVersion};

/// How a test case ended, as its JUnit file says.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Ending {
    Passed,
    /// A `<failure>` or an `<error>`.
    Failed,
    Skipped,
}

pub(crate) struct TestCase {
    pub(crate) test: String,
    /// Enclosing `<testsuite name="...">` attribute (used for runner-specific member attribution).
    pub(crate) suite: String,
    /// `<testcase classname="...">` attribute (used for Vitest/Playwright/pytest file attribution).
    pub(crate) classname: String,
    pub(crate) ending: Ending,
    /// Its `<failure>` and `<error>` elements: one per failed run of a test
    /// Vitest repeated.
    pub(crate) failures: u32,
    pub(crate) duration_seconds: f64,
    /// Its first `<failure>` or `<error>`.
    pub(crate) first_failure: Option<Failure>,
    /// The text of its `<system-out>` and `<system-err>` elements, where a
    /// test prints its seed.
    pub(crate) output: String,
    /// The text of its `<system-out>` elements alone (excluding `<system-err>`),
    /// used when structured pass markers must come from stdout only.
    pub(crate) stdout: String,
}

/// Lightweight outcome-only record of a JUnit `<testcase>` parsed without
/// allocating `<system-out>`, `<system-err>`, `<failure>`, or `<error>` body
/// strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TestCaseOutcome {
    pub(crate) test: String,
    /// Enclosing `<testsuite name="...">` attribute (stress suffix stripped for nextest).
    pub(crate) suite: String,
    pub(crate) ending: Ending,
}

/// A `<failure>` or an `<error>` element.
pub(crate) struct Failure {
    /// Its `message` attribute, which runners fill with the failure's first
    /// line.
    pub(crate) message: Option<String>,
    /// Its text: the runner's report of the failure.
    pub(crate) text: String,
}

/// The runner that wrote a JUnit file, from its name: the part before the
/// first `-` or `.` (`nextest-ci.xml`, `vitest.xml`).
pub(crate) fn runner(file_name: &str) -> &str {
    let stem = file_name.strip_suffix(".xml").unwrap_or(file_name);
    stem.split(['-', '.']).next().unwrap_or(stem)
}

/// Strictly infers the canonical test runner (`nextest`, `vitest`,
/// `playwright`, `pytest`, `metrology`, or `windows`) from a JUnit XML file's
/// filename or path, returning `None` when the runner cannot be identified
/// (`N-07`).
pub(crate) fn infer_runner_strict(path: &std::path::Path) -> Option<&'static str> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    match runner(file_name) {
        "nextest" => Some("nextest"),
        "vitest" => Some("vitest"),
        "playwright" => Some("playwright"),
        "pytest" => Some("pytest"),
        "metrology" => Some("metrology"),
        "windows" => Some("windows"),
        _ => {
            if path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .is_some_and(|dir| matches!(dir, "counts-deep" | "perf"))
            {
                return Some("metrology");
            }
            let full = path.to_string_lossy();
            if full.contains("windows") {
                Some("windows")
            } else if full.contains("nextest")
                || full.contains("t2-junit")
                || file_name.starts_with("chunk-")
            {
                Some("nextest")
            } else if full.contains("vitest") {
                Some("vitest")
            } else if full.contains("playwright") {
                Some("playwright")
            } else if full.contains("pytest") {
                Some("pytest")
            } else {
                None
            }
        }
    }
}

/// Infers the canonical test runner (`nextest`, `vitest`, `playwright`,
/// `pytest`, `metrology`, or `windows`) from a JUnit XML file's filename or
/// path, falling back to `"nextest"` for chunk/default nextest paths.
pub(crate) fn infer_runner(path: &std::path::Path) -> &'static str {
    infer_runner_strict(path).unwrap_or("nextest")
}

/// The runtime a JUnit file's name adds after its runner (`vitest-node24.xml`,
/// `pytest-3.14t.xml`); none for nextest, metrology, or windows, whose suffix
/// names a profile, cell, or harness phase rather than a runtime.
pub(crate) fn file_runtime(file_name: &str) -> Option<&str> {
    let stem = file_name.strip_suffix(".xml").unwrap_or(file_name);
    let runner = runner(file_name);
    if matches!(runner, "nextest" | "metrology" | "windows") {
        return None;
    }
    let suffix = stem
        .strip_prefix(runner)?
        .strip_prefix('-')
        .filter(|runtime| !runtime.is_empty())?;
    // Level 2 raw attempt archives (`<runner>-attempt-<n>.xml`) share the host
    // config with normal single-attempt JUnit reports so `xtask results scan`
    // groups FAIL and PASS attempts together for flake detection (ADR 0064).
    if suffix
        .strip_prefix("attempt-")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some(suffix)
}

/// Where the text being read goes.
#[derive(Clone, Copy)]
enum Capture {
    FirstFailure,
    Stdout,
    Stderr,
}

/// Every test case of `text`, in document order.
pub(crate) fn test_cases(runner: &str, text: &str) -> Result<Vec<TestCase>> {
    let mut reader = Reader::from_str(text);
    let mut suite = String::new();
    let mut has_suite = false;
    let mut cases = Vec::new();
    let mut open: Option<TestCase> = None;
    let mut capture: Option<Capture> = None;
    // The elements open where the reader is: a file a killed runner left
    // unfinished ends with some still open, which quick-xml accepts.
    let mut depth = 0_usize;
    loop {
        let event = reader.read_event().context("parsing the JUnit XML")?;
        match &event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
        match event {
            Event::Start(element) | Event::Empty(element)
                if matches!(element.local_name().as_ref(), b"testsuite" | b"testsuites") =>
            {
                has_suite = true;
                if element.local_name().as_ref() == b"testsuite" {
                    suite = attribute(&element, "name")?.unwrap_or_default();
                }
            }
            Event::Start(element) if element.local_name().as_ref() == b"testcase" => {
                open = Some(test_case(runner, &suite, &element)?);
            }
            Event::Empty(element) if element.local_name().as_ref() == b"testcase" => {
                cases.push(test_case(runner, &suite, &element)?);
            }
            Event::Start(element) => {
                if let Some(case) = open.as_mut() {
                    capture = child(case, &element)?;
                }
            }
            Event::Empty(element) => {
                if let Some(case) = open.as_mut() {
                    child(case, &element)?;
                }
            }
            Event::End(element) if element.local_name().as_ref() == b"testcase" => {
                cases.extend(open.take());
                capture = None;
            }
            Event::End(_) => capture = None,
            Event::Text(text) => {
                append(
                    open.as_mut(),
                    capture,
                    &text.xml_content(XmlVersion::Implicit1_0)?,
                );
            }
            Event::CData(data) => {
                append(
                    open.as_mut(),
                    capture,
                    &data.xml_content(XmlVersion::Implicit1_0)?,
                );
            }
            Event::GeneralRef(reference) => {
                append(open.as_mut(), capture, &resolve(&reference)?);
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if depth > 0 {
        bail!("the file ends inside an element");
    }
    if !has_suite {
        bail!("the file holds no <testsuites> or <testsuite> element");
    }
    Ok(cases)
}

/// Lightweight outcome-only parse of `text` in document order.
///
/// Extracts `(test, suite, ending)` per `<testcase>` while skipping all
/// `<system-out>`, `<system-err>`, `<failure>`, and `<error>` body text so
/// pass/fail callers and round-trip verifiers avoid megabyte string
/// allocations.
pub(crate) fn test_case_outcomes(runner: &str, text: &str) -> Result<Vec<TestCaseOutcome>> {
    let mut reader = Reader::from_str(text);
    let mut suite = String::new();
    let mut has_suite = false;
    let mut cases = Vec::new();
    let mut open: Option<TestCaseOutcome> = None;
    let mut depth = 0_usize;
    loop {
        let event = reader.read_event().context("parsing the JUnit XML")?;
        match &event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
        match event {
            Event::Start(element) | Event::Empty(element)
                if matches!(element.local_name().as_ref(), b"testsuite" | b"testsuites") =>
            {
                has_suite = true;
                if element.local_name().as_ref() == b"testsuite" {
                    suite = attribute(&element, "name")?.unwrap_or_default();
                }
            }
            Event::Start(element) if element.local_name().as_ref() == b"testcase" => {
                open = Some(test_case_outcome(runner, &suite, &element)?);
            }
            Event::Empty(element) if element.local_name().as_ref() == b"testcase" => {
                cases.push(test_case_outcome(runner, &suite, &element)?);
            }
            Event::Start(element) | Event::Empty(element) => {
                if let Some(case) = open.as_mut() {
                    match element.local_name().as_ref() {
                        b"failure" | b"error" => case.ending = Ending::Failed,
                        b"skipped" if case.ending == Ending::Passed => {
                            case.ending = Ending::Skipped;
                        }
                        _ => {}
                    }
                }
            }
            Event::End(element) if element.local_name().as_ref() == b"testcase" => {
                cases.extend(open.take());
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if depth > 0 {
        bail!("the file ends inside an element");
    }
    if !has_suite {
        bail!("the file holds no <testsuites> or <testsuite> element");
    }
    Ok(cases)
}

/// Returns `(failures, errors)` declared at the `<testsuites>`/`<testsuite>`
/// level without double-counting nested `<testsuite>` summaries against their
/// enclosing `<testsuites>` or parent `<testsuite>`.
///
/// Fails closed on malformed XML, files with no `<testsuites>`/`<testsuite>`
/// element, or non-numeric `failures`/`errors` attribute values.
pub(crate) fn suite_failure_error_totals(text: &str) -> Result<(usize, usize)> {
    let mut reader = Reader::from_str(text);
    let mut has_suite = false;
    let mut root_failures = 0_usize;
    let mut root_errors = 0_usize;
    let mut top_suites_failures = 0_usize;
    let mut top_suites_errors = 0_usize;
    // Stack of open `<testsuite>` elements: `(declared_failures, declared_errors, child_failures_sum, child_errors_sum)`.
    let mut open_suites: Vec<(usize, usize, usize, usize)> = Vec::new();
    let mut depth = 0_usize;

    let parse_count = |element: &BytesStart<'_>, attr_name: &str| -> Result<usize> {
        match attribute(element, attr_name)? {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    Ok(0)
                } else {
                    trimmed.parse::<usize>().with_context(|| {
                        format!("invalid JUnit `{attr_name}` attribute value {raw:?}")
                    })
                }
            }
            None => Ok(0),
        }
    };

    loop {
        let event = reader.read_event().context("parsing the JUnit XML")?;
        match &event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
        match event {
            Event::Start(element) | Event::Empty(element)
                if element.local_name().as_ref() == b"testsuites" =>
            {
                has_suite = true;
                root_failures += parse_count(&element, "failures")?;
                root_errors += parse_count(&element, "errors")?;
            }
            Event::Start(element) if element.local_name().as_ref() == b"testsuite" => {
                has_suite = true;
                let f = parse_count(&element, "failures")?;
                let e = parse_count(&element, "errors")?;
                open_suites.push((f, e, 0, 0));
            }
            Event::Empty(element) if element.local_name().as_ref() == b"testsuite" => {
                has_suite = true;
                let f = parse_count(&element, "failures")?;
                let e = parse_count(&element, "errors")?;
                if let Some(parent) = open_suites.last_mut() {
                    parent.2 += f;
                    parent.3 += e;
                } else {
                    top_suites_failures += f;
                    top_suites_errors += e;
                }
            }
            Event::End(element) if element.local_name().as_ref() == b"testsuite" => {
                if let Some((f, e, child_f, child_e)) = open_suites.pop() {
                    let eff_f = f.max(child_f);
                    let eff_e = e.max(child_e);
                    if let Some(parent) = open_suites.last_mut() {
                        parent.2 += eff_f;
                        parent.3 += eff_e;
                    } else {
                        top_suites_failures += eff_f;
                        top_suites_errors += eff_e;
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if depth > 0 {
        bail!("the file ends inside an element");
    }
    if !has_suite {
        bail!("the file holds no <testsuites> or <testsuite> element");
    }
    Ok((
        top_suites_failures.max(root_failures),
        top_suites_errors.max(root_errors),
    ))
}

/// Returns `true` when any `<testsuites>` or `<testsuite>` element declares a
/// non-zero `failures` or `errors` attribute. Used alongside
/// [`test_case_outcomes`] so suite-level runner failures with zero `<testcase>`
/// children (e.g. pytest fatal startup/collection errors) are never mistaken
/// for passing runs.
pub(crate) fn has_suite_level_failure(text: &str) -> Result<bool> {
    let (failures, errors) = suite_failure_error_totals(text)?;
    Ok(failures > 0 || errors > 0)
}

/// How many test cases the file's `<testsuites>` element declares, its
/// `tests` attribute; none when it has no such element or attribute.
pub(crate) fn declared_tests(text: &str) -> Result<Option<usize>> {
    let mut reader = Reader::from_str(text);
    loop {
        match reader.read_event().context("parsing the JUnit XML")? {
            Event::Start(element) | Event::Empty(element)
                if element.local_name().as_ref() == b"testsuites" =>
            {
                return attribute(&element, "tests")?
                    .map(|tests| {
                        tests
                            .parse()
                            .with_context(|| format!("<testsuites> declares `{tests}` tests"))
                    })
                    .transpose();
            }
            Event::Start(_) | Event::Empty(_) | Event::Eof => return Ok(None),
            _ => {}
        }
    }
}

/// Records a child element of an open test case, and says where its text
/// goes.
fn child(case: &mut TestCase, element: &BytesStart<'_>) -> Result<Option<Capture>> {
    Ok(match element.local_name().as_ref() {
        b"failure" | b"error" => {
            case.ending = Ending::Failed;
            case.failures += 1;
            if case.first_failure.is_some() {
                None
            } else {
                case.first_failure = Some(Failure {
                    message: attribute(element, "message")?,
                    text: String::new(),
                });
                Some(Capture::FirstFailure)
            }
        }
        b"skipped" => {
            if case.ending == Ending::Passed {
                case.ending = Ending::Skipped;
            }
            None
        }
        b"system-out" => Some(Capture::Stdout),
        b"system-err" => Some(Capture::Stderr),
        _ => None,
    })
}

fn append(case: Option<&mut TestCase>, capture: Option<Capture>, text: &str) {
    let Some(case) = case else { return };
    match capture {
        Some(Capture::FirstFailure) => {
            if let Some(failure) = case.first_failure.as_mut() {
                failure.text.push_str(text);
            }
        }
        Some(Capture::Stdout) => {
            case.output.push_str(text);
            case.stdout.push_str(text);
        }
        Some(Capture::Stderr) => case.output.push_str(text),
        None => {}
    }
}

/// The text an entity or character reference stands for.
fn resolve(reference: &BytesRef<'_>) -> Result<String> {
    if let Some(character) = reference.resolve_char_ref()? {
        return Ok(character.to_string());
    }
    let name = reference.decode()?;
    match resolve_predefined_entity(&name) {
        Some(text) => Ok(text.to_owned()),
        None => bail!("the file uses the undeclared entity `&{name};`"),
    }
}

/// Strips the trailing `@stress-<digits>` suffix `cargo-nextest --stress-count`
/// appends to `<testsuite name="...">` so every stress iteration maps to the
/// same canonical `<binary> <test>` ID.
pub(crate) fn strip_nextest_stress_suffix(suite: &str) -> &str {
    match suite.rsplit_once("@stress-") {
        Some((base, digits))
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) =>
        {
            base
        }
        _ => suite,
    }
}

fn test_case_identity(
    runner: &str,
    suite: &str,
    element: &BytesStart<'_>,
) -> Result<(String, String, String)> {
    let suite = if runner == "nextest" {
        strip_nextest_stress_suffix(suite)
    } else {
        suite
    };
    let name = attribute(element, "name")?.context("a test case has no name")?;
    let class = attribute(element, "classname")?.unwrap_or_default();
    let test = match runner {
        "nextest" => format!("{suite} {name}"),
        "vitest" => name,
        "playwright" => format!("{class} › {name}"),
        "pytest" => pytest_node_id(&class, &name),
        _ if class.is_empty() => name,
        _ => format!("{class} {name}"),
    };
    Ok((test, suite.to_owned(), class))
}

fn test_case_outcome(
    runner: &str,
    suite: &str,
    element: &BytesStart<'_>,
) -> Result<TestCaseOutcome> {
    let (test, suite, _class) = test_case_identity(runner, suite, element)?;
    Ok(TestCaseOutcome {
        test,
        suite,
        ending: Ending::Passed,
    })
}

fn test_case(runner: &str, suite: &str, element: &BytesStart<'_>) -> Result<TestCase> {
    let (test, suite, class) = test_case_identity(runner, suite, element)?;
    let duration_seconds = match attribute(element, "time")? {
        Some(time) => time
            .parse()
            .with_context(|| format!("test case `{test}` has the time `{time}`"))?,
        None => 0.0,
    };
    Ok(TestCase {
        test,
        suite,
        classname: class,
        ending: Ending::Passed,
        failures: 0,
        duration_seconds,
        first_failure: None,
        output: String::new(),
        stdout: String::new(),
    })
}

/// Strips the `@<group>` suffix `pytest-xdist` (`--dist=loadgroup`) appends to
/// JUnit `<testcase name="...">` outside `[...]` parametrization brackets so
/// JUnit test IDs match `pytest --collect-only` node IDs.
fn strip_pytest_xdist_group(name: &str) -> &str {
    let search_start = name.rfind(']').map_or(0, |idx| idx + 1);
    match name[search_start..].rfind('@') {
        Some(rel) => &name[..search_start + rel],
        None => name,
    }
}

/// Splits a pytest JUnit `<testcase classname="...">` into its
/// repository-relative `.py` module path and any trailing `CamelCase`
/// test class names (`tests.test_page.TestTitle` gives
/// `("tests/test_page.py", vec!["TestTitle"])`).
fn split_pytest_classname(class: &str) -> (String, Vec<&str>) {
    let mut parts: Vec<&str> = class.split('.').collect();
    let mut classes = Vec::new();
    while parts.len() > 1
        && parts
            .last()
            .is_some_and(|part| part.starts_with(|first: char| first.is_ascii_uppercase()))
    {
        classes.extend(parts.pop());
    }
    classes.reverse();
    (format!("{}.py", parts.join("/")), classes)
}

/// Extracts the repository-relative `.py` module path from a pytest JUnit
/// `<testcase classname="...">` attribute.
pub(crate) fn pytest_module_file_path(class: &str) -> String {
    split_pytest_classname(class).0
}

/// pytest's node ID from its JUnit class name: `tests.test_page` gives
/// `tests/test_page.py::<name>`, and a last part in `CamelCase` is a class,
/// so `tests.test_page.TestTitle` gives `tests/test_page.py::TestTitle::<name>`.
fn pytest_node_id(class: &str, name: &str) -> String {
    let clean_name = strip_pytest_xdist_group(name);
    let (mut id, classes) = split_pytest_classname(class);
    for class in classes {
        id.push_str("::");
        id.push_str(class);
    }
    format!("{id}::{clean_name}")
}

/// Canonical binary suffix representing a crate's library / proc-macro unit
/// test binary inside `SubblockKind::{Nextest, T3Nextest}` (`nextest:<crate>::lib/crate`).
///
/// Uses a `/` separator so it can never collide with any Cargo integration
/// test target name (Cargo forbids `/` in target names) or with nextest's
/// `bin/<name>` executable unit-test suffix.
pub(crate) const NEXTEST_LIB_BINARY: &str = "lib/crate";

/// Extracts the owning Cargo crate name from a nextest `<testsuite name="...">`
/// attribute (stripping any trailing `@stress-<digits>` iteration suffix and
/// taking the prefix before `::`).
pub(crate) fn nextest_crate_of_suite(suite: &str) -> Result<&str> {
    let base = strip_nextest_stress_suffix(suite).trim();
    ensure!(
        !base.is_empty(),
        "nextest <testsuite> has an empty name attribute"
    );
    let krate = base.split_once("::").map_or(base, |(krate, _)| krate);
    ensure!(
        !krate.is_empty(),
        "nextest <testsuite name={suite:?}> has an empty crate prefix"
    );
    Ok(krate)
}

/// Extracts the canonical nextest `binary_id` from a `<testsuite name="...">`
/// attribute (stripping any trailing `@stress-<digits>` iteration suffix):
/// - `<crate>` for library / proc-macro unit tests
/// - `<crate>::bin/<bin>` for executable unit tests
/// - `<crate>::<test>` for integration test binaries
pub(crate) fn nextest_binary_id_of_suite(suite: &str) -> Result<&str> {
    let base = strip_nextest_stress_suffix(suite).trim();
    ensure!(
        !base.is_empty(),
        "nextest <testsuite> has an empty name attribute"
    );
    if let Some((krate, binary)) = base.split_once("::") {
        ensure!(
            !krate.is_empty(),
            "nextest <testsuite name={suite:?}> has an empty crate prefix"
        );
        ensure!(
            !binary.is_empty(),
            "nextest <testsuite name={suite:?}> has an empty binary suffix"
        );
    }
    Ok(base)
}

/// Maps `(krate, binary)` (where `binary` is [`NEXTEST_LIB_BINARY`] for a
/// crate's library / proc-macro target, `"bin/<name>"` for an executable
/// target, or `"<test>"` for an integration test target) to nextest's exact
/// `binary_id`.
pub(crate) fn nextest_binary_id(krate: &str, binary: &str) -> String {
    if binary == NEXTEST_LIB_BINARY {
        krate.to_owned()
    } else {
        format!("{krate}::{binary}")
    }
}

#[derive(Default)]
struct CrateSplitAcc {
    /// Raw byte ranges `[start..end]` in the input XML for each `<testsuite>`
    /// element belonging to this key (crate or nextest `binary_id`).
    suite_ranges: Vec<(usize, usize)>,
    tests: usize,
    failures: usize,
    errors: usize,
    time_seconds: f64,
}

struct ActiveSuite {
    key: String,
    start_depth: usize,
    start_byte: usize,
}

struct SplitState {
    key_fn: fn(&str) -> Result<&str>,
    by_key: BTreeMap<String, CrateSplitAcc>,
    depth: usize,
    active: Option<ActiveSuite>,
    active_case_depth: Option<usize>,
    case_failed: bool,
    case_errored: bool,
}

impl SplitState {
    fn new(key_fn: fn(&str) -> Result<&str>) -> Self {
        Self {
            key_fn,
            by_key: BTreeMap::new(),
            depth: 0,
            active: None,
            active_case_depth: None,
            case_failed: false,
            case_errored: false,
        }
    }

    fn handle_start(&mut self, element: &BytesStart<'_>, before: usize) -> Result<()> {
        if self.active.is_none() && element.local_name().as_ref() == b"testsuite" {
            let suite_name = attribute(element, "name")?
                .context("nextest <testsuite> is missing a `name` attribute")?;
            let key = (self.key_fn)(&suite_name)?.to_owned();
            self.by_key.entry(key.clone()).or_default();
            self.active = Some(ActiveSuite {
                key,
                start_depth: self.depth,
                start_byte: before,
            });
        } else if let Some(ref active) = self.active {
            let acc = self
                .by_key
                .get_mut(&active.key)
                .expect("invariant: active split key exists in accumulator");
            if element.local_name().as_ref() == b"testcase" {
                acc.tests += 1;
                if let Some(time) = attribute(element, "time")?
                    && let Ok(secs) = time.parse::<f64>()
                {
                    acc.time_seconds += secs;
                }
                self.active_case_depth = Some(self.depth);
                self.case_failed = false;
                self.case_errored = false;
            } else if self.active_case_depth.is_some() {
                record_case_outcome(
                    &mut self.case_failed,
                    &mut self.case_errored,
                    acc,
                    element.local_name().as_ref(),
                );
            }
        }
        self.depth += 1;
        Ok(())
    }

    fn handle_empty(
        &mut self,
        element: &BytesStart<'_>,
        before: usize,
        after: usize,
    ) -> Result<()> {
        if self.active.is_none() && element.local_name().as_ref() == b"testsuite" {
            let suite_name = attribute(element, "name")?
                .context("nextest <testsuite> is missing a `name` attribute")?;
            let key = (self.key_fn)(&suite_name)?.to_owned();
            self.by_key
                .entry(key)
                .or_default()
                .suite_ranges
                .push((before, after));
        } else if let Some(ref active) = self.active {
            let acc = self
                .by_key
                .get_mut(&active.key)
                .expect("invariant: active split key exists in accumulator");
            if element.local_name().as_ref() == b"testcase" {
                acc.tests += 1;
                if let Some(time) = attribute(element, "time")?
                    && let Ok(secs) = time.parse::<f64>()
                {
                    acc.time_seconds += secs;
                }
            } else if self.active_case_depth.is_some() {
                record_case_outcome(
                    &mut self.case_failed,
                    &mut self.case_errored,
                    acc,
                    element.local_name().as_ref(),
                );
            }
        }
        Ok(())
    }

    fn handle_end(&mut self, element: &BytesEnd<'_>, after: usize) {
        self.depth = self.depth.saturating_sub(1);
        if self.active_case_depth == Some(self.depth) {
            self.active_case_depth = None;
            self.case_failed = false;
            self.case_errored = false;
        }
        let closing_suite = self.active.as_ref().is_some_and(|active| {
            self.depth == active.start_depth && element.local_name().as_ref() == b"testsuite"
        });
        if closing_suite && let Some(active) = self.active.take() {
            let acc = self
                .by_key
                .get_mut(&active.key)
                .expect("invariant: active split key exists in accumulator");
            acc.suite_ranges.push((active.start_byte, after));
        }
    }
}

fn record_case_outcome(
    case_failed: &mut bool,
    case_errored: &mut bool,
    acc: &mut CrateSplitAcc,
    tag: &[u8],
) {
    match tag {
        b"failure" if !*case_failed => {
            acc.failures += 1;
            *case_failed = true;
        }
        b"error" if !*case_errored => {
            acc.errors += 1;
            *case_errored = true;
        }
        _ => {}
    }
}

/// Splits a batched nextest JUnit XML document into one well-formed JUnit XML
/// document per Cargo crate (`<testsuite name="<crate>::...">`), slicing raw
/// `<testsuite>...</testsuite>` byte ranges directly from `text` without
/// re-serializing XML events, recomputing each crate's `<testsuites>` summary
/// attributes, and verifying strict round-trip [`test_case_outcomes`] parity
/// (count and `(test_id, ending)` multiset) before returning (`#4373`).
pub(crate) fn split_nextest_by_crate(text: &str) -> Result<BTreeMap<String, String>> {
    split_nextest_by_key(text, nextest_crate_of_suite, "crate")
}

/// Splits a batched nextest JUnit XML document into one well-formed JUnit XML
/// document per exact nextest `binary_id` (`<crate>`, `<crate>::bin/<bin>`,
/// `<crate>::<test>`, stripping any trailing `@stress-<digits>` suffix),
/// slicing raw `<testsuite>...</testsuite>` byte ranges directly from `text`
/// without re-serializing XML events and verifying strict round-trip
/// [`test_case_outcomes`] parity before returning.
pub(crate) fn split_nextest_by_binary(text: &str) -> Result<BTreeMap<String, String>> {
    split_nextest_by_key(text, nextest_binary_id_of_suite, "binary")
}

fn split_nextest_by_key(
    text: &str,
    key_fn: fn(&str) -> Result<&str>,
    label: &str,
) -> Result<BTreeMap<String, String>> {
    let input_cases = test_case_outcomes("nextest", text)?;
    let mut state = SplitState::new(key_fn);
    let mut reader = Reader::from_str(text);

    loop {
        let before = usize::try_from(reader.buffer_position())
            .expect("invariant: XML buffer offset fits in usize");
        let event = reader.read_event().context("parsing the JUnit XML")?;
        let after = usize::try_from(reader.buffer_position())
            .expect("invariant: XML buffer offset fits in usize");
        match &event {
            Event::Eof => break,
            Event::Start(element) => state.handle_start(element, before)?,
            Event::Empty(element) => state.handle_empty(element, before, after)?,
            Event::End(element) => state.handle_end(element, after),
            _ => {}
        }
    }

    let input_bytes = text.as_bytes();
    let mut result = BTreeMap::new();
    for (key, acc) in state.by_key {
        let xml = wrap_testsuites_ranges(input_bytes, &acc)?;
        result.insert(key, xml);
    }

    verify_split_round_trip(&input_cases, &result, key_fn, label)?;
    Ok(result)
}

fn wrap_testsuites_ranges(input_bytes: &[u8], acc: &CrateSplitAcc) -> Result<String> {
    let body_len: usize = acc
        .suite_ranges
        .iter()
        .map(|(start, end)| end.saturating_sub(*start) + 1)
        .sum();
    let mut out = Vec::with_capacity(body_len + 160);
    out.extend_from_slice(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    write_testsuites_open(
        &mut out,
        acc.tests,
        acc.failures,
        acc.errors,
        acc.time_seconds,
    )?;
    if !acc.suite_ranges.is_empty() {
        for &(start, end) in &acc.suite_ranges {
            out.push(b'\n');
            out.extend_from_slice(&input_bytes[start..end]);
        }
        out.push(b'\n');
    }
    out.extend_from_slice(b"</testsuites>\n");
    String::from_utf8(out).context("encoding split JUnit XML as UTF-8")
}

fn write_testsuites_open(
    out: &mut Vec<u8>,
    tests: usize,
    failures: usize,
    errors: usize,
    time_seconds: f64,
) -> Result<()> {
    let mut root = BytesStart::new("testsuites");
    let tests_s = tests.to_string();
    let failures_s = failures.to_string();
    let errors_s = errors.to_string();
    let time_s = format!("{time_seconds:.3}");
    root.push_attribute(("tests", tests_s.as_str()));
    root.push_attribute(("failures", failures_s.as_str()));
    root.push_attribute(("errors", errors_s.as_str()));
    root.push_attribute(("time", time_s.as_str()));
    Writer::new(out)
        .write_event(Event::Start(root))
        .context("writing <testsuites> start")
}

fn wrap_testsuites(
    tests: usize,
    failures: usize,
    errors: usize,
    time_seconds: f64,
    inner_suites: &[u8],
) -> Result<String> {
    let mut out = Vec::with_capacity(inner_suites.len() + 160);
    out.extend_from_slice(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    write_testsuites_open(&mut out, tests, failures, errors, time_seconds)?;
    if !inner_suites.is_empty() {
        out.push(b'\n');
        out.extend_from_slice(inner_suites);
        out.push(b'\n');
    }
    out.extend_from_slice(b"</testsuites>\n");
    String::from_utf8(out).context("encoding split JUnit XML as UTF-8")
}

fn verify_split_round_trip(
    input_cases: &[TestCaseOutcome],
    split: &BTreeMap<String, String>,
    key_fn: fn(&str) -> Result<&str>,
    label: &str,
) -> Result<()> {
    let mut expected: BTreeMap<(&str, Ending), usize> = BTreeMap::new();
    for case in input_cases {
        *expected
            .entry((case.test.as_str(), case.ending))
            .or_default() += 1;
    }

    let mut actual_owned: BTreeMap<(String, Ending), usize> = BTreeMap::new();
    let mut total_split = 0_usize;
    for (key, xml) in split {
        let cases = test_case_outcomes("nextest", xml)
            .with_context(|| format!("round-trip parsing split JUnit XML for {label} `{key}`"))?;
        let declared = declared_tests(xml)
            .with_context(|| format!("reading split <testsuites tests=...> for `{key}`"))?;
        ensure!(
            declared == Some(cases.len()),
            "split JUnit XML for `{key}` declared {declared:?} tests but parsed {}",
            cases.len()
        );
        for case in &cases {
            let suite_key = key_fn(&case.suite)?;
            ensure!(
                suite_key == key,
                "split JUnit XML for `{key}` contained test `{}` belonging to `{suite_key}`",
                case.test
            );
            *actual_owned
                .entry((case.test.clone(), case.ending))
                .or_default() += 1;
        }
        total_split += cases.len();
    }

    ensure!(
        total_split == input_cases.len(),
        "nextest JUnit split lost or duplicated test cases: input had {}, split total had {total_split}",
        input_cases.len()
    );
    let actual_borrowed: BTreeMap<(&str, Ending), usize> = actual_owned
        .iter()
        .map(|((test, ending), count)| ((test.as_str(), *ending), *count))
        .collect();
    ensure!(
        actual_borrowed == expected,
        "nextest JUnit split round-trip mismatch between input and per-{label} test cases"
    );
    Ok(())
}

/// One chronological attempt's JUnit XML passed to [`merge_attempt_junits`].
#[derive(Clone, Debug)]
pub(crate) struct AttemptJunit<'a> {
    /// 1-based attempt number from the signed journal.
    pub(crate) attempt_n: u32,
    /// Raw JUnit XML text emitted by the runner for this attempt.
    pub(crate) xml: &'a str,
}

/// One raw `<failure>` or `<error>` record captured from an individual attempt
/// (preserved even when a later resumed attempt turns that test green, ADR 0064).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RawFailureRecord {
    pub(crate) attempt_n: u32,
    pub(crate) test: String,
    pub(crate) suite: String,
    pub(crate) classname: String,
    pub(crate) message: Option<String>,
    pub(crate) text: String,
}

/// A test that failed in an earlier attempt and passed in a later attempt
/// within the same merge sequence (ADR 0064).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MergedFailToPass {
    pub(crate) test: String,
    pub(crate) failed_attempt: u32,
    pub(crate) passed_attempt: u32,
}

/// Deterministic merged JUnit XML plus preserved raw failure history and
/// `FAIL -> PASS` transitions (`#4375`).
#[derive(Clone, Debug)]
pub(crate) struct MergedJunit {
    pub(crate) xml: String,
    pub(crate) tests: usize,
    pub(crate) failures: usize,
    pub(crate) errors: usize,
    pub(crate) skipped: usize,
    pub(crate) time_seconds: f64,
    pub(crate) raw_failure_records: Vec<RawFailureRecord>,
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "Phase B MR5 inspects fail_to_pass from merged JUnit (#4371)"
        )
    )]
    pub(crate) fail_to_pass: Vec<MergedFailToPass>,
}

struct CapturedCase {
    test: String,
    suite: String,
    ending: Ending,
    has_failure: bool,
    has_error: bool,
    time_seconds: f64,
    xml_bytes: Vec<u8>,
}

#[derive(Default)]
struct MergeAccumulator {
    latest_by_test: BTreeMap<String, Vec<CapturedCase>>,
    last_failed_attempt: BTreeMap<String, u32>,
    fail_to_pass: BTreeMap<String, MergedFailToPass>,
    raw_failure_records: Vec<RawFailureRecord>,
    unattributed_suite_failures: usize,
    unattributed_suite_errors: usize,
}

/// Deterministically merges chronological JUnit XML attempts for `runner`
/// using latest-attempt-wins per canonical test ID, recomputing `<testsuites>`
/// and `<testsuite>` summary counts, preserving every raw `<testcase>` XML
/// payload, retaining every raw failure record across attempts without
/// dropping prior failures (ADR 0064), and verifying strict round-trip
/// [`test_cases`] parity (`#4375`).
pub(crate) fn merge_attempt_junits(
    runner: &str,
    attempts: &[AttemptJunit<'_>],
) -> Result<MergedJunit> {
    ensure!(
        !attempts.is_empty(),
        "cannot merge JUnit attempts: at least one attempt XML is required"
    );
    let mut prev_attempt = 0_u32;
    for attempt in attempts {
        ensure!(
            attempt.attempt_n > prev_attempt,
            "JUnit merge attempts must have strictly increasing positive attempt numbers (got {} after {prev_attempt})",
            attempt.attempt_n
        );
        prev_attempt = attempt.attempt_n;
    }

    let mut acc = MergeAccumulator::default();
    for attempt in attempts {
        ingest_merge_attempt(runner, attempt, &mut acc)?;
    }

    render_merged_junit(runner, acc)
}

fn ingest_merge_attempt(
    runner: &str,
    attempt: &AttemptJunit<'_>,
    acc: &mut MergeAccumulator,
) -> Result<()> {
    let parsed = test_cases(runner, attempt.xml)
        .with_context(|| format!("parsing JUnit XML for attempt {}", attempt.attempt_n))?;
    for case in &parsed {
        if case.ending == Ending::Failed {
            let (message, text) = case
                .first_failure
                .as_ref()
                .map_or((None, String::new()), |f| {
                    (f.message.clone(), f.text.clone())
                });
            acc.raw_failure_records.push(RawFailureRecord {
                attempt_n: attempt.attempt_n,
                test: case.test.clone(),
                suite: case.suite.clone(),
                classname: case.classname.clone(),
                message,
                text,
            });
        }
    }

    let captured = capture_attempt_cases(runner, attempt.xml).with_context(|| {
        format!(
            "capturing raw <testcase> elements for attempt {}",
            attempt.attempt_n
        )
    })?;
    ensure!(
        captured.len() == parsed.len(),
        "JUnit capture count mismatch on attempt {}: captured {}, parsed {}",
        attempt.attempt_n,
        captured.len(),
        parsed.len()
    );

    let (declared_failures, declared_errors) = suite_failure_error_totals(attempt.xml)
        .with_context(|| {
            format!(
                "checking suite-level failure totals for attempt {}",
                attempt.attempt_n
            )
        })?;
    let case_failures = captured.iter().filter(|c| c.has_failure).count();
    let case_errors = captured.iter().filter(|c| c.has_error).count();
    acc.unattributed_suite_failures += declared_failures.saturating_sub(case_failures);
    acc.unattributed_suite_errors += declared_errors.saturating_sub(case_errors);

    let mut grouped: BTreeMap<String, Vec<CapturedCase>> = BTreeMap::new();
    for case in captured {
        grouped.entry(case.test.clone()).or_default().push(case);
    }

    for (test_id, cases) in grouped {
        let any_failed = cases.iter().any(|c| c.ending == Ending::Failed);
        let all_passed = !cases.is_empty() && cases.iter().all(|c| c.ending == Ending::Passed);
        if any_failed {
            acc.last_failed_attempt
                .insert(test_id.clone(), attempt.attempt_n);
        } else if all_passed && let Some(&failed_attempt) = acc.last_failed_attempt.get(&test_id) {
            acc.fail_to_pass.insert(
                test_id.clone(),
                MergedFailToPass {
                    test: test_id.clone(),
                    failed_attempt,
                    passed_attempt: attempt.attempt_n,
                },
            );
        }
        acc.latest_by_test.insert(test_id, cases);
    }
    Ok(())
}

fn render_merged_junit(runner: &str, acc: MergeAccumulator) -> Result<MergedJunit> {
    let mut by_suite: BTreeMap<String, Vec<CapturedCase>> = BTreeMap::new();
    let mut expected_multiset: BTreeMap<(String, Ending), usize> = BTreeMap::new();
    let mut total_tests = 0_usize;
    let mut total_failures = 0_usize;
    let mut total_errors = 0_usize;
    let mut total_skipped = 0_usize;
    let mut total_time = 0.0_f64;

    for cases in acc.latest_by_test.into_values() {
        for case in cases {
            total_tests += 1;
            if case.has_failure {
                total_failures += 1;
            }
            if case.has_error {
                total_errors += 1;
            }
            if case.ending == Ending::Skipped {
                total_skipped += 1;
            }
            total_time += case.time_seconds;
            *expected_multiset
                .entry((case.test.clone(), case.ending))
                .or_default() += 1;
            by_suite.entry(case.suite.clone()).or_default().push(case);
        }
    }

    total_failures += acc.unattributed_suite_failures;
    total_errors += acc.unattributed_suite_errors;

    let mut suites_xml = Vec::new();
    for (suite_name, cases) in &by_suite {
        if !suites_xml.is_empty() {
            suites_xml.push(b'\n');
        }
        write_merged_testsuite(suite_name, cases, &mut suites_xml)?;
    }
    let xml = wrap_testsuites(
        total_tests,
        total_failures,
        total_errors,
        total_time,
        &suites_xml,
    )?;

    verify_merge_round_trip(runner, &xml, total_tests, &expected_multiset)?;

    Ok(MergedJunit {
        xml,
        tests: total_tests,
        failures: total_failures,
        errors: total_errors,
        skipped: total_skipped,
        time_seconds: total_time,
        raw_failure_records: acc.raw_failure_records,
        fail_to_pass: acc.fail_to_pass.into_values().collect(),
    })
}

fn capture_attempt_cases(runner: &str, text: &str) -> Result<Vec<CapturedCase>> {
    let mut reader = Reader::from_str(text);
    let mut suite = String::new();
    let mut cases = Vec::new();
    let mut active: Option<(CapturedCase, usize)> = None;
    let mut depth = 0_usize;

    loop {
        let event = reader.read_event().context("parsing the JUnit XML")?;
        match event {
            Event::Eof => break,
            Event::Start(element) => {
                if active.is_none() && element.local_name().as_ref() == b"testsuite" {
                    let raw_suite = attribute(&element, "name")?.unwrap_or_default();
                    suite = if runner == "nextest" {
                        strip_nextest_stress_suffix(&raw_suite).to_owned()
                    } else {
                        raw_suite
                    };
                } else if active.is_none() && element.local_name().as_ref() == b"testcase" {
                    let parsed = test_case(runner, &suite, &element)?;
                    let mut xml_bytes = Vec::new();
                    Writer::new(&mut xml_bytes)
                        .write_event(Event::Start(element.to_owned()))
                        .context("writing captured <testcase> start")?;
                    active = Some((
                        CapturedCase {
                            test: parsed.test,
                            suite: parsed.suite,
                            ending: Ending::Passed,
                            has_failure: false,
                            has_error: false,
                            time_seconds: parsed.duration_seconds,
                            xml_bytes,
                        },
                        depth,
                    ));
                } else if let Some((ref mut case, _)) = active {
                    update_captured_outcome(case, element.local_name().as_ref());
                    Writer::new(&mut case.xml_bytes)
                        .write_event(Event::Start(element.to_owned()))
                        .context("writing captured <testcase> child start")?;
                }
                depth += 1;
            }
            Event::Empty(element) => {
                if active.is_none() && element.local_name().as_ref() == b"testsuite" {
                    let raw_suite = attribute(&element, "name")?.unwrap_or_default();
                    suite = if runner == "nextest" {
                        strip_nextest_stress_suffix(&raw_suite).to_owned()
                    } else {
                        raw_suite
                    };
                } else if active.is_none() && element.local_name().as_ref() == b"testcase" {
                    let parsed = test_case(runner, &suite, &element)?;
                    let mut xml_bytes = Vec::new();
                    Writer::new(&mut xml_bytes)
                        .write_event(Event::Empty(element.to_owned()))
                        .context("writing captured empty <testcase>")?;
                    cases.push(CapturedCase {
                        test: parsed.test,
                        suite: parsed.suite,
                        ending: Ending::Passed,
                        has_failure: false,
                        has_error: false,
                        time_seconds: parsed.duration_seconds,
                        xml_bytes,
                    });
                } else if let Some((ref mut case, _)) = active {
                    update_captured_outcome(case, element.local_name().as_ref());
                    Writer::new(&mut case.xml_bytes)
                        .write_event(Event::Empty(element.to_owned()))
                        .context("writing captured <testcase> child empty")?;
                }
            }
            Event::End(element) => {
                depth = depth.saturating_sub(1);
                if let Some((ref mut case, start_depth)) = active {
                    Writer::new(&mut case.xml_bytes)
                        .write_event(Event::End(element.clone()))
                        .context("writing captured <testcase> end")?;
                    if depth == start_depth
                        && element.local_name().as_ref() == b"testcase"
                        && let Some((finished, _)) = active.take()
                    {
                        cases.push(finished);
                    }
                }
            }
            other => {
                if let Some((ref mut case, _)) = active {
                    Writer::new(&mut case.xml_bytes)
                        .write_event(other.borrow())
                        .context("writing captured <testcase> content")?;
                }
            }
        }
    }
    Ok(cases)
}

fn update_captured_outcome(case: &mut CapturedCase, tag: &[u8]) {
    match tag {
        b"failure" => {
            case.ending = Ending::Failed;
            case.has_failure = true;
        }
        b"error" => {
            case.ending = Ending::Failed;
            case.has_error = true;
        }
        b"skipped" if case.ending == Ending::Passed => {
            case.ending = Ending::Skipped;
        }
        _ => {}
    }
}

fn write_merged_testsuite(
    suite_name: &str,
    cases: &[CapturedCase],
    out: &mut Vec<u8>,
) -> Result<()> {
    let tests_s = cases.len().to_string();
    let failures_s = cases.iter().filter(|c| c.has_failure).count().to_string();
    let errors_s = cases.iter().filter(|c| c.has_error).count().to_string();
    let skipped_s = cases
        .iter()
        .filter(|c| c.ending == Ending::Skipped)
        .count()
        .to_string();
    let time_s = format!("{:.3}", cases.iter().map(|c| c.time_seconds).sum::<f64>());

    let mut start = BytesStart::new("testsuite");
    start.push_attribute(("name", suite_name));
    start.push_attribute(("tests", tests_s.as_str()));
    start.push_attribute(("failures", failures_s.as_str()));
    start.push_attribute(("errors", errors_s.as_str()));
    start.push_attribute(("skipped", skipped_s.as_str()));
    start.push_attribute(("time", time_s.as_str()));
    Writer::new(&mut *out)
        .write_event(Event::Start(start))
        .context("writing merged <testsuite> start")?;
    for case in cases {
        out.extend_from_slice(b"\n  ");
        out.extend_from_slice(&case.xml_bytes);
    }
    out.push(b'\n');
    Writer::new(&mut *out)
        .write_event(Event::End(BytesEnd::new("testsuite")))
        .context("writing merged <testsuite> end")?;
    Ok(())
}

fn verify_merge_round_trip(
    runner: &str,
    merged_xml: &str,
    expected_total: usize,
    expected_multiset: &BTreeMap<(String, Ending), usize>,
) -> Result<()> {
    let parsed =
        test_case_outcomes(runner, merged_xml).context("round-trip parsing merged JUnit XML")?;
    let declared = declared_tests(merged_xml).context("reading merged <testsuites tests=...>")?;
    ensure!(
        declared == Some(parsed.len()),
        "merged JUnit XML declared {declared:?} tests but parsed {}",
        parsed.len()
    );
    ensure!(
        parsed.len() == expected_total,
        "merged JUnit XML lost or duplicated test cases: expected {expected_total}, got {}",
        parsed.len()
    );
    let mut actual_multiset: BTreeMap<(String, Ending), usize> = BTreeMap::new();
    for case in &parsed {
        *actual_multiset
            .entry((case.test.clone(), case.ending))
            .or_default() += 1;
    }
    ensure!(
        actual_multiset == *expected_multiset,
        "merged JUnit XML round-trip mismatch against expected latest-attempt-wins multiset"
    );
    Ok(())
}

fn attribute(element: &BytesStart<'_>, name: &str) -> Result<Option<String>> {
    for attribute in element.attributes() {
        let attribute = attribute.context("parsing an attribute")?;
        if attribute.key.local_name().as_ref() == name.as_bytes() {
            return Ok(Some(
                attribute
                    .normalized_value(XmlVersion::Implicit1_0)?
                    .into_owned(),
            ));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::{
        AttemptJunit, Ending, MergedFailToPass, NEXTEST_LIB_BINARY, declared_tests, file_runtime,
        merge_attempt_junits, nextest_binary_id, nextest_binary_id_of_suite, pytest_node_id,
        split_nextest_by_binary, split_nextest_by_crate, strip_nextest_stress_suffix,
        test_case_outcomes, test_cases,
    };

    #[rstest]
    #[case::module_function("tests.test_page", "test_title", "tests/test_page.py::test_title")]
    #[case::class_method(
        "tests.test_page.TestTitle",
        "test_shown",
        "tests/test_page.py::TestTitle::test_shown"
    )]
    #[case::nested_classes(
        "tests.test_page.TestTitle.TestEmpty",
        "test_shown",
        "tests/test_page.py::TestTitle::TestEmpty::test_shown"
    )]
    #[case::xdist_group_suffix(
        "tests.test_docs",
        "test_static@docs-samples-foxhound",
        "tests/test_docs.py::test_static"
    )]
    #[case::xdist_group_after_params(
        "tests.test_docs",
        "test_sample[docs/a.md:7]@docs-samples-collie",
        "tests/test_docs.py::test_sample[docs/a.md:7]"
    )]
    #[case::at_inside_params_preserved(
        "tests.test_urls",
        "test_refuses[wss://user:pass@127.0.0.1:7878]",
        "tests/test_urls.py::test_refuses[wss://user:pass@127.0.0.1:7878]"
    )]
    fn pytest_class_name_gives_its_node_id(
        #[case] class: &str,
        #[case] name: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(pytest_node_id(class, name), expected);
    }

    #[rstest]
    #[case::vitest_node_line("vitest-node24.xml", Some("node24"))]
    #[case::pytest_free_threaded("pytest-3.14t.xml", Some("3.14t"))]
    #[case::no_suffix("playwright.xml", None)]
    #[case::nextest_profile("nextest-ci.xml", None)]
    fn junit_file_name_gives_its_runtime(#[case] file: &str, #[case] expected: Option<&str>) {
        assert_eq!(file_runtime(file), expected);
    }

    #[rstest]
    #[case::stress_zero("goodfetch-engine::it@stress-0", "goodfetch-engine::it")]
    #[case::stress_multi_digit("goodfetch-engine::it@stress-19", "goodfetch-engine::it")]
    #[case::no_suffix("goodfetch-engine::it", "goodfetch-engine::it")]
    #[case::non_digit_preserved(
        "goodfetch-engine::it@stress-abc",
        "goodfetch-engine::it@stress-abc"
    )]
    #[case::empty_digits_preserved("goodfetch-engine::it@stress-", "goodfetch-engine::it@stress-")]
    fn nextest_stress_suffix_is_stripped_only_for_numeric_iterations(
        #[case] suite: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(strip_nextest_stress_suffix(suite), expected);
    }

    #[test]
    fn nextest_junit_strips_stress_suffix_from_suite_and_test_id() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="2" failures="1">
  <testsuite name="goodfetch-engine::it@stress-0" tests="1" failures="0">
    <testcase classname="goodfetch-engine::it" name="flaky::races" time="0.1"/>
  </testsuite>
  <testsuite name="goodfetch-engine::it@stress-1" tests="1" failures="1">
    <testcase classname="goodfetch-engine::it" name="flaky::races" time="0.2">
      <failure message="timed out">race lost</failure>
    </testcase>
  </testsuite>
</testsuites>"#;
        let cases = test_cases("nextest", xml).unwrap();
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].suite, "goodfetch-engine::it");
        assert_eq!(cases[0].test, "goodfetch-engine::it flaky::races");
        assert_eq!(cases[0].ending, Ending::Passed);
        assert_eq!(cases[1].suite, "goodfetch-engine::it");
        assert_eq!(cases[1].test, "goodfetch-engine::it flaky::races");
        assert_eq!(cases[1].ending, Ending::Failed);
    }

    #[test]
    fn split_nextest_by_crate_partitions_suites_recomputes_totals_and_preserves_payload() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="5" failures="1" errors="0" time="1.5">
  <testsuite name="goodfetch-engine" tests="2" failures="0" time="0.3">
    <testcase classname="goodfetch-engine" name="unit::alpha" time="0.1"/>
    <testcase classname="goodfetch-engine" name="unit::beta" time="0.2">
      <system-out><![CDATA[seed=42 & <ok>]]></system-out>
    </testcase>
  </testsuite>
  <testsuite name="goodfetch-page::it" tests="2" failures="1" time="0.9">
    <testcase classname="goodfetch-page::it" name="nav::passes" time="0.4"/>
    <testcase classname="goodfetch-page::it" name="nav::fails" time="0.5">
      <failure message="assertion &lt;failed&gt;">left != right &amp; more</failure>
    </testcase>
  </testsuite>
  <testsuite name="goodfetch-engine::it@stress-0" tests="1" failures="0" time="0.3">
    <testcase classname="goodfetch-engine::it" name="it::skipped_case" time="0.3">
      <skipped/>
    </testcase>
  </testsuite>
</testsuites>"#;

        let split = split_nextest_by_crate(xml).unwrap();
        assert_eq!(
            split.keys().cloned().collect::<Vec<_>>(),
            vec!["goodfetch-engine", "goodfetch-page"]
        );

        let engine_xml = &split["goodfetch-engine"];
        assert_eq!(declared_tests(engine_xml).unwrap(), Some(3));
        assert!(engine_xml.contains(r#"failures="0""#), "{engine_xml}");
        let engine_cases = test_cases("nextest", engine_xml).unwrap();
        assert_eq!(engine_cases.len(), 3);
        assert_eq!(engine_cases[0].test, "goodfetch-engine unit::alpha");
        assert_eq!(engine_cases[1].stdout, "seed=42 & <ok>");
        assert_eq!(
            engine_cases[2].test,
            "goodfetch-engine::it it::skipped_case"
        );
        assert_eq!(engine_cases[2].ending, Ending::Skipped);

        let page_xml = &split["goodfetch-page"];
        assert_eq!(declared_tests(page_xml).unwrap(), Some(2));
        assert!(page_xml.contains(r#"failures="1""#), "{page_xml}");
        let page_cases = test_cases("nextest", page_xml).unwrap();
        assert_eq!(page_cases.len(), 2);
        assert_eq!(page_cases[1].ending, Ending::Failed);
        assert_eq!(
            page_cases[1]
                .first_failure
                .as_ref()
                .and_then(|f| f.message.as_deref()),
            Some("assertion <failed>")
        );
        assert_eq!(
            page_cases[1]
                .first_failure
                .as_ref()
                .map(|f| f.text.as_str()),
            Some("left != right & more")
        );
    }

    #[test]
    fn split_nextest_by_crate_rejects_missing_suite_name_and_truncated_xml() {
        let missing_name = r#"<testsuites tests="1"><testsuite tests="1"><testcase name="a"/></testsuite></testsuites>"#;
        assert!(split_nextest_by_crate(missing_name).is_err());

        let truncated = r#"<testsuites tests="1"><testsuite name="crate::it"><testcase name="a"/>"#;
        assert!(split_nextest_by_crate(truncated).is_err());

        let empty = r#"<testsuites tests="0"/>"#;
        assert!(split_nextest_by_crate(empty).unwrap().is_empty());
    }

    #[test]
    fn split_nextest_by_crate_slices_self_closing_adjacent_and_utf8_suites_verbatim() {
        let suite_a = r#"<testsuite name="crate-a" tests="0" failures="0" time="0.0"/>"#;
        let suite_b = concat!(
            r#"<testsuite name="crate-b::it" tests="2" failures="1" errors="1" time="0.5">"#,
            "<!-- keep comment -->",
            r#"<testcase classname="crate-b::it" name="utf8::ok" time="0.2">"#,
            "<system-out><![CDATA[héllo › & <raw>]]></system-out>",
            "</testcase>",
            r#"<testcase classname="crate-b::it" name="utf8::err" time="0.3">"#,
            r#"<failure message="m &lt; 1">a &amp; b</failure>"#,
            r#"<error message="boom"/>"#,
            "</testcase>",
            "</testsuite>",
        );
        let suite_a2 = r#"<testsuite name="crate-a::it" tests="1" failures="0" time="0.1"><testcase classname="crate-a::it" name="only" time="0.1"/></testsuite>"#;
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites tests=\"3\" failures=\"1\" errors=\"1\" time=\"0.6\">{suite_a}{suite_b}{suite_a2}</testsuites>"
        );

        let split = split_nextest_by_crate(&xml).unwrap();
        assert_eq!(
            split.keys().cloned().collect::<Vec<_>>(),
            vec!["crate-a", "crate-b"]
        );
        assert!(split["crate-a"].contains(suite_a), "{}", split["crate-a"]);
        assert!(split["crate-a"].contains(suite_a2), "{}", split["crate-a"]);
        assert!(split["crate-b"].contains(suite_b), "{}", split["crate-b"]);
        assert_eq!(declared_tests(&split["crate-a"]).unwrap(), Some(1));
        assert_eq!(declared_tests(&split["crate-b"]).unwrap(), Some(2));
        assert!(
            split["crate-b"].contains(r#"failures="1" errors="1""#),
            "{}",
            split["crate-b"]
        );

        // Verify test_case_outcomes matches test_cases identically.
        let full = test_cases("nextest", &xml).unwrap();
        let outcomes = test_case_outcomes("nextest", &xml).unwrap();
        assert_eq!(outcomes.len(), full.len());
        for (o, f) in outcomes.iter().zip(full.iter()) {
            assert_eq!(o.test, f.test);
            assert_eq!(o.suite, f.suite);
            assert_eq!(o.ending, f.ending);
        }
    }

    #[test]
    fn merge_attempt_junits_combines_prior_pass_and_resumed_pass_while_keeping_raw_failures() {
        let attempt_1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="3" failures="1" errors="0" time="1.200">
  <testsuite name="goodfetch-engine::it" tests="3" failures="1" time="1.200">
    <testcase classname="goodfetch-engine::it" name="nav::beta" time="0.200">
      <system-out><![CDATA[seed=7 & <ok>]]></system-out>
    </testcase>
    <testcase classname="goodfetch-engine::it" name="nav::alpha" time="0.500">
      <failure message="timed out &lt;100ms&gt;">deadline exceeded &amp; closed</failure>
    </testcase>
    <testcase classname="goodfetch-engine::it" name="nav::gamma" time="0.500"/>
  </testsuite>
</testsuites>"#;
        let attempt_2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="2" failures="0" errors="0" time="0.400">
  <testsuite name="goodfetch-engine::it" tests="2" failures="0" time="0.400">
    <testcase classname="goodfetch-engine::it" name="nav::delta" time="0.150"/>
    <testcase classname="goodfetch-engine::it" name="nav::alpha" time="0.250"/>
  </testsuite>
</testsuites>"#;

        let merged = merge_attempt_junits(
            "nextest",
            &[
                AttemptJunit {
                    attempt_n: 1,
                    xml: attempt_1,
                },
                AttemptJunit {
                    attempt_n: 2,
                    xml: attempt_2,
                },
            ],
        )
        .unwrap();

        assert_eq!(merged.tests, 4);
        assert_eq!(merged.failures, 0);
        assert_eq!(merged.errors, 0);
        assert_eq!(merged.skipped, 0);
        assert!((merged.time_seconds - 1.100).abs() < 1e-6);
        assert_eq!(declared_tests(&merged.xml).unwrap(), Some(4));

        // Deterministic canonical order by test ID.
        let cases = test_cases("nextest", &merged.xml).unwrap();
        let ids: Vec<(&str, Ending)> = cases.iter().map(|c| (c.test.as_str(), c.ending)).collect();
        assert_eq!(
            ids,
            vec![
                ("goodfetch-engine::it nav::alpha", Ending::Passed),
                ("goodfetch-engine::it nav::beta", Ending::Passed),
                ("goodfetch-engine::it nav::delta", Ending::Passed),
                ("goodfetch-engine::it nav::gamma", Ending::Passed),
            ]
        );
        assert_eq!(cases[1].stdout, "seed=7 & <ok>");

        // Raw failure record from attempt 1 is NEVER dropped (ADR 0064).
        assert_eq!(merged.raw_failure_records.len(), 1);
        assert_eq!(merged.raw_failure_records[0].attempt_n, 1);
        assert_eq!(
            merged.raw_failure_records[0].test,
            "goodfetch-engine::it nav::alpha"
        );
        assert_eq!(
            merged.raw_failure_records[0].message.as_deref(),
            Some("timed out <100ms>")
        );
        assert_eq!(
            merged.raw_failure_records[0].text,
            "deadline exceeded & closed"
        );
        assert_eq!(
            merged.fail_to_pass,
            vec![MergedFailToPass {
                test: "goodfetch-engine::it nav::alpha".to_owned(),
                failed_attempt: 1,
                passed_attempt: 2,
            }]
        );

        // Byte-for-byte determinism across repeated merges.
        let merged_again = merge_attempt_junits(
            "nextest",
            &[
                AttemptJunit {
                    attempt_n: 1,
                    xml: attempt_1,
                },
                AttemptJunit {
                    attempt_n: 2,
                    xml: attempt_2,
                },
            ],
        )
        .unwrap();
        assert_eq!(merged.xml, merged_again.xml);
    }

    #[test]
    fn merge_attempt_junits_preserves_vitest_playwright_and_pytest_identities_and_persistent_failures()
     {
        let vitest_1 = r#"<testsuites tests="2" failures="1">
  <testsuite name="sdks/typescript/collie/src/a.test.ts" tests="2" failures="1">
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > ok" time="0.1"/>
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > flaky" time="0.2">
      <failure message="boom">err1</failure>
    </testcase>
  </testsuite>
</testsuites>"#;
        let vitest_2 = r#"<testsuites tests="1" failures="1">
  <testsuite name="sdks/typescript/collie/src/a.test.ts" tests="1" failures="1">
    <testcase classname="sdks/typescript/collie/src/a.test.ts" name="suite > flaky" time="0.2">
      <failure message="still boom">err2</failure>
    </testcase>
  </testsuite>
</testsuites>"#;
        let merged_v = merge_attempt_junits(
            "vitest",
            &[
                AttemptJunit {
                    attempt_n: 1,
                    xml: vitest_1,
                },
                AttemptJunit {
                    attempt_n: 2,
                    xml: vitest_2,
                },
            ],
        )
        .unwrap();
        assert_eq!(merged_v.tests, 2);
        assert_eq!(merged_v.failures, 1);
        assert_eq!(merged_v.fail_to_pass, []);
        assert_eq!(merged_v.raw_failure_records.len(), 2);

        let playwright_1 = r#"<testsuites tests="1" failures="0">
  <testsuite name="e2e/home.spec.ts" tests="1" failures="0">
    <testcase classname="e2e/home.spec.ts" name="Home › loads" time="0.3"/>
  </testsuite>
</testsuites>"#;
        let playwright_2 = r#"<testsuites tests="1" failures="0">
  <testsuite name="e2e/nav.spec.ts" tests="1" failures="0">
    <testcase classname="e2e/nav.spec.ts" name="Nav › clicks" time="0.2"/>
  </testsuite>
</testsuites>"#;
        let merged_playwright = merge_attempt_junits(
            "playwright",
            &[
                AttemptJunit {
                    attempt_n: 1,
                    xml: playwright_1,
                },
                AttemptJunit {
                    attempt_n: 2,
                    xml: playwright_2,
                },
            ],
        )
        .unwrap();
        let playwright_cases = test_cases("playwright", &merged_playwright.xml).unwrap();
        assert_eq!(
            playwright_cases
                .iter()
                .map(|c| c.test.as_str())
                .collect::<Vec<_>>(),
            vec![
                "e2e/home.spec.ts › Home › loads",
                "e2e/nav.spec.ts › Nav › clicks"
            ]
        );

        let pytest_1 = r#"<testsuites><testsuite name="pytest" tests="1" failures="0">
  <testcase classname="sdks.python.collie.tests.test_a" name="test_one" time="0.1"/>
</testsuite></testsuites>"#;
        let pytest_2 = r#"<testsuites><testsuite name="pytest" tests="1" failures="0">
  <testcase classname="sdks.python.collie.tests.test_b" name="test_two" time="0.2"/>
</testsuite></testsuites>"#;
        let merged_pytest = merge_attempt_junits(
            "pytest",
            &[
                AttemptJunit {
                    attempt_n: 1,
                    xml: pytest_1,
                },
                AttemptJunit {
                    attempt_n: 2,
                    xml: pytest_2,
                },
            ],
        )
        .unwrap();
        let pytest_cases = test_cases("pytest", &merged_pytest.xml).unwrap();
        assert_eq!(
            pytest_cases
                .iter()
                .map(|c| c.test.as_str())
                .collect::<Vec<_>>(),
            vec![
                "sdks/python/collie/tests/test_a.py::test_one",
                "sdks/python/collie/tests/test_b.py::test_two",
            ]
        );
    }

    #[test]
    fn merge_attempt_junits_rejects_empty_out_of_order_and_truncated_attempts() {
        assert!(merge_attempt_junits("nextest", &[]).is_err());

        let valid = r#"<testsuites tests="0"/>"#;
        assert!(
            merge_attempt_junits(
                "nextest",
                &[
                    AttemptJunit {
                        attempt_n: 2,
                        xml: valid
                    },
                    AttemptJunit {
                        attempt_n: 2,
                        xml: valid
                    },
                ],
            )
            .is_err()
        );
        assert!(
            merge_attempt_junits(
                "nextest",
                &[AttemptJunit {
                    attempt_n: 1,
                    xml: "<testsuites><testsuite name=\"a\"><testcase name=\"x\"/>"
                }],
            )
            .is_err()
        );
    }

    #[test]
    fn nextest_binary_id_helpers_round_trip_without_lib_collision() {
        let cases = [
            ("goodfetch-engine", "goodfetch-engine", NEXTEST_LIB_BINARY),
            ("goodfetch-engine::lib", "goodfetch-engine", "lib"),
            ("xtask::bin/xtask", "xtask", "bin/xtask"),
            ("xtask::it_gate", "xtask", "it_gate"),
            ("xtask::it_gate@stress-7", "xtask", "it_gate"),
        ];
        for (suite, expected_crate, expected_bin) in cases {
            assert_eq!(
                nextest_binary_id(expected_crate, expected_bin),
                nextest_binary_id_of_suite(suite).unwrap()
            );
        }
        assert_ne!(
            nextest_binary_id("goodfetch-engine", NEXTEST_LIB_BINARY),
            nextest_binary_id("goodfetch-engine", "lib")
        );
        assert!(nextest_binary_id_of_suite("").is_err());
        assert!(nextest_binary_id_of_suite("xtask::").is_err());
        assert!(nextest_binary_id_of_suite("::it_gate").is_err());
    }

    #[test]
    fn split_nextest_by_binary_slices_each_binary_verbatim_and_round_trips() {
        let suite_lib = r#"<testsuite name="goodfetch-engine" tests="1" failures="0" time="0.1"><testcase classname="goodfetch-engine" name="unit::alpha" time="0.1"/></testsuite>"#;
        let suite_bin = r#"<testsuite name="xtask::bin/xtask" tests="1" failures="0" time="0.2"><testcase classname="xtask::bin/xtask" name="gate::unit" time="0.2"><system-out><![CDATA[utf8 › & <ok>]]></system-out></testcase></testsuite>"#;
        let suite_gate_0 = r#"<testsuite name="xtask::it_gate@stress-0" tests="2" failures="1" time="0.5"><!-- keep --><testcase classname="xtask::it_gate" name="gate::ok" time="0.2"/><testcase classname="xtask::it_gate" name="gate::fail" time="0.3"><failure message="boom">bad &amp; worse</failure></testcase></testsuite>"#;
        let suite_gate_1 = r#"<testsuite name="xtask::it_gate@stress-1" tests="1" failures="0" time="0.1"><testcase classname="xtask::it_gate" name="gate::ok" time="0.1"/></testsuite>"#;
        let suite_release =
            r#"<testsuite name="xtask::it_release" tests="0" failures="0" time="0.0"/>"#;
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites tests=\"5\" failures=\"1\" errors=\"0\" time=\"0.9\">{suite_lib}{suite_bin}{suite_gate_0}{suite_release}{suite_gate_1}</testsuites>"
        );

        let split = split_nextest_by_binary(&xml).unwrap();
        assert_eq!(
            split.keys().cloned().collect::<Vec<_>>(),
            vec![
                "goodfetch-engine",
                "xtask::bin/xtask",
                "xtask::it_gate",
                "xtask::it_release",
            ]
        );
        assert!(split["goodfetch-engine"].contains(suite_lib));
        assert!(split["xtask::bin/xtask"].contains(suite_bin));
        assert!(split["xtask::it_gate"].contains(suite_gate_0));
        assert!(split["xtask::it_gate"].contains(suite_gate_1));
        assert!(split["xtask::it_release"].contains(suite_release));

        assert_eq!(declared_tests(&split["goodfetch-engine"]).unwrap(), Some(1));
        assert_eq!(declared_tests(&split["xtask::bin/xtask"]).unwrap(), Some(1));
        assert_eq!(declared_tests(&split["xtask::it_gate"]).unwrap(), Some(3));
        assert!(split["xtask::it_gate"].contains(r#"failures="1""#));
        assert_eq!(
            declared_tests(&split["xtask::it_release"]).unwrap(),
            Some(0)
        );

        // Reject malformed suite names or truncated XML.
        assert!(
            split_nextest_by_binary(
                r#"<testsuites><testsuite name="xtask::"><testcase name="a"/></testsuite></testsuites>"#
            )
            .is_err()
        );
        assert!(
            split_nextest_by_binary(r#"<testsuites><testsuite name="xtask::it_gate">"#).is_err()
        );
    }

    #[test]
    fn metrology_junit_infers_metrology_runner_without_fabricated_runtime() {
        use std::path::Path;

        use super::infer_runner;

        assert_eq!(
            infer_runner(Path::new(
                "target/t3-junit/counts-deep/metrology-counts-deep.xml"
            )),
            "metrology"
        );
        assert_eq!(
            infer_runner(Path::new("target/t3-junit/perf/metrology-perf.xml")),
            "metrology"
        );
        assert_eq!(
            infer_runner(Path::new("target/t3-junit/perf/custom-report.xml")),
            "metrology"
        );
        assert_eq!(file_runtime("metrology-counts-deep.xml"), None);
        assert_eq!(file_runtime("metrology-perf.xml"), None);
    }

    #[test]
    fn windows_junit_infers_windows_runner_without_fabricated_runtime() {
        use std::path::Path;

        use super::{infer_runner, infer_runner_strict};

        assert_eq!(
            infer_runner_strict(Path::new("windows.xml")),
            Some("windows")
        );
        assert_eq!(
            infer_runner_strict(Path::new("target/t2-junit/windows-wine.xml")),
            Some("windows")
        );
        assert_eq!(
            infer_runner(Path::new("target/windows/junit.xml")),
            "windows"
        );
        assert_eq!(file_runtime("windows-wine.xml"), None);
    }

    #[test]
    fn has_suite_level_failure_detects_empty_failure_and_error_suites() {
        use super::has_suite_level_failure;

        let empty_failure = r#"<testsuites><testsuite name="pytest" errors="0" failures="1" skipped="0" tests="0" time="0.0"></testsuite></testsuites>"#;
        assert!(has_suite_level_failure(empty_failure).unwrap());

        let empty_error = r#"<testsuites><testsuite name="pytest" errors="1" failures="0" tests="0"><system-err>fatal</system-err></testsuite></testsuites>"#;
        assert!(has_suite_level_failure(empty_error).unwrap());

        let self_closing_error =
            r#"<testsuites><testsuite name="pytest" errors="1" tests="0"/></testsuites>"#;
        assert!(has_suite_level_failure(self_closing_error).unwrap());

        let clean = r#"<testsuites tests="1" failures="0" errors="0"><testsuite name="pytest" tests="1" failures="0" errors="0"><testcase classname="t" name="ok"/></testsuite></testsuites>"#;
        assert!(!has_suite_level_failure(clean).unwrap());

        assert!(has_suite_level_failure("<root/>").is_err());
    }
}
