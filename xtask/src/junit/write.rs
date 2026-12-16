//! Shared JUnit XML serialization helpers backed by `quick_xml::Writer`.

use anyhow::{Context as _, Result};
use quick_xml::Writer;
use quick_xml::events::{BytesEnd, BytesStart, Event};

const XML_DECLARATION: &[u8] = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n";

/// Summary counts written onto a `<testsuite>` start element.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct TestSuiteCounts {
    pub(crate) tests: usize,
    pub(crate) failures: usize,
    pub(crate) errors: usize,
    pub(crate) skipped: usize,
    pub(crate) time_seconds: Option<f64>,
}

/// A synthetic `<testcase>` emitted by [`render_single_suite`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SyntheticTestCase<'a> {
    pub(crate) classname: &'a str,
    pub(crate) name: &'a str,
    pub(crate) time: Option<&'a str>,
    pub(crate) failure_message: Option<&'a str>,
}

/// Returns a minimal, well-formed zero-test JUnit XML document.
pub(crate) fn empty_junit_xml() -> String {
    wrap_testsuites(0, 0, 0, Some(0.0), &[])
        .expect("invariant: writing static zero-test JUnit XML into Vec<u8> is infallible")
}

/// Writes the `<testsuites ...>` start tag onto `out`.
pub(crate) fn write_testsuites_open(
    out: &mut Vec<u8>,
    tests: usize,
    failures: usize,
    errors: usize,
    time_seconds: Option<f64>,
) -> Result<()> {
    let mut root = BytesStart::new("testsuites");
    let (tests_s, failures_s, errors_s) =
        (tests.to_string(), failures.to_string(), errors.to_string());
    root.push_attribute(("tests", tests_s.as_str()));
    root.push_attribute(("failures", failures_s.as_str()));
    root.push_attribute(("errors", errors_s.as_str()));
    let time_s = time_seconds.map(|t| format!("{t:.3}"));
    if let Some(ref time_s) = time_s {
        root.push_attribute(("time", time_s.as_str()));
    }
    Writer::new(out)
        .write_event(Event::Start(root))
        .context("writing <testsuites> start")
}

fn wrap_testsuites_with(
    capacity: usize,
    tests: usize,
    failures: usize,
    errors: usize,
    time_seconds: Option<f64>,
    label: &str,
    write_body: impl FnOnce(&mut Vec<u8>),
) -> Result<String> {
    let mut out = Vec::with_capacity(capacity + 160);
    out.extend_from_slice(XML_DECLARATION);
    write_testsuites_open(&mut out, tests, failures, errors, time_seconds)?;
    write_body(&mut out);
    Writer::new(&mut out)
        .write_event(Event::End(BytesEnd::new("testsuites")))
        .context("writing </testsuites> end")?;
    out.push(b'\n');
    String::from_utf8(out).with_context(|| format!("encoding {label} JUnit XML as UTF-8"))
}

/// Wraps sliced byte ranges of existing `<testsuite>` elements in a JUnit document.
pub(crate) fn wrap_testsuites_ranges(
    input_bytes: &[u8],
    ranges: &[(usize, usize)],
    tests: usize,
    failures: usize,
    errors: usize,
    time_seconds: Option<f64>,
) -> Result<String> {
    let body_len: usize = ranges.iter().map(|(s, e)| e.saturating_sub(*s) + 1).sum();
    wrap_testsuites_with(
        body_len,
        tests,
        failures,
        errors,
        time_seconds,
        "split",
        |out| {
            if !ranges.is_empty() {
                for &(start, end) in ranges {
                    out.push(b'\n');
                    out.extend_from_slice(&input_bytes[start..end]);
                }
                out.push(b'\n');
            }
        },
    )
}

/// Wraps pre-serialized `<testsuite>` bytes in a JUnit XML document.
pub(crate) fn wrap_testsuites(
    tests: usize,
    failures: usize,
    errors: usize,
    time_seconds: Option<f64>,
    inner_suites: &[u8],
) -> Result<String> {
    wrap_testsuites_with(
        inner_suites.len(),
        tests,
        failures,
        errors,
        time_seconds,
        "wrapped",
        |out| {
            if !inner_suites.is_empty() {
                out.push(b'\n');
                out.extend_from_slice(inner_suites);
                if !inner_suites.ends_with(b"\n") {
                    out.push(b'\n');
                }
            }
        },
    )
}

/// Writes a `<testsuite>` containing pre-serialized raw `<testcase>` byte slices.
pub(crate) fn write_testsuite_raw_cases<'a>(
    out: &mut Vec<u8>,
    suite_name: &str,
    counts: TestSuiteCounts,
    raw_cases: impl IntoIterator<Item = &'a [u8]>,
    indent: &[u8],
) -> Result<()> {
    let (tests_s, failures_s, errors_s, skipped_s) = (
        counts.tests.to_string(),
        counts.failures.to_string(),
        counts.errors.to_string(),
        counts.skipped.to_string(),
    );
    let time_s = counts.time_seconds.map(|t| format!("{t:.3}"));
    let mut start = BytesStart::new("testsuite");
    start.push_attribute(("name", suite_name));
    start.push_attribute(("tests", tests_s.as_str()));
    start.push_attribute(("failures", failures_s.as_str()));
    start.push_attribute(("errors", errors_s.as_str()));
    start.push_attribute(("skipped", skipped_s.as_str()));
    if let Some(ref time_s) = time_s {
        start.push_attribute(("time", time_s.as_str()));
    }
    Writer::new(&mut *out)
        .write_event(Event::Start(start))
        .context("writing <testsuite> start")?;
    for case_bytes in raw_cases {
        out.push(b'\n');
        out.extend_from_slice(indent);
        out.extend_from_slice(case_bytes);
    }
    out.push(b'\n');
    Writer::new(&mut *out)
        .write_event(Event::End(BytesEnd::new("testsuite")))
        .context("writing </testsuite> end")
}

/// Renders a single-suite JUnit XML document from synthetic test cases,
/// escaping XML attributes through `quick_xml::Writer`.
pub(crate) fn render_single_suite(
    suite_name: &str,
    cases: &[SyntheticTestCase<'_>],
) -> Result<String> {
    let tests = cases.len();
    let failures = cases.iter().filter(|c| c.failure_message.is_some()).count();
    let (tests_s, failures_s) = (tests.to_string(), failures.to_string());
    let mut suite_xml = Vec::with_capacity(cases.len() * 96 + 128);
    suite_xml.extend_from_slice(b"  ");
    let mut suite = BytesStart::new("testsuite");
    suite.push_attribute(("name", suite_name));
    suite.push_attribute(("tests", tests_s.as_str()));
    suite.push_attribute(("failures", failures_s.as_str()));
    suite.push_attribute(("errors", "0"));
    Writer::new(&mut suite_xml)
        .write_event(Event::Start(suite))
        .context("writing synthetic <testsuite> start")?;
    suite_xml.push(b'\n');
    for case in cases {
        let mut el = BytesStart::new("testcase");
        el.push_attribute(("classname", case.classname));
        el.push_attribute(("name", case.name));
        if let Some(time) = case.time {
            el.push_attribute(("time", time));
        }
        suite_xml.extend_from_slice(b"    ");
        let mut w = Writer::new(&mut suite_xml);
        if let Some(message) = case.failure_message {
            w.write_event(Event::Start(el))?;
            w.get_mut().extend_from_slice(b"\n      ");
            let mut failure = BytesStart::new("failure");
            failure.push_attribute(("message", message));
            w.write_event(Event::Empty(failure))?;
            w.get_mut().extend_from_slice(b"\n    ");
            w.write_event(Event::End(BytesEnd::new("testcase")))?;
        } else {
            w.write_event(Event::Empty(el))?;
        }
        suite_xml.push(b'\n');
    }
    suite_xml.extend_from_slice(b"  ");
    Writer::new(&mut suite_xml)
        .write_event(Event::End(BytesEnd::new("testsuite")))
        .context("writing synthetic </testsuite>")?;
    wrap_testsuites(tests, failures, 0, None, &suite_xml)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::junit::{self, Ending};

    #[test]
    fn empty_and_wrapped_junit_round_trip() {
        let empty = empty_junit_xml();
        assert_eq!(
            empty,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites tests=\"0\" failures=\"0\" errors=\"0\" time=\"0.000\"></testsuites>\n"
        );
        assert_eq!(junit::declared_tests(&empty).unwrap(), Some(0));
        assert!(
            junit::test_case_outcomes("nextest", &empty)
                .unwrap()
                .is_empty()
        );

        let suite = br#"<testsuite name="pkg::it" tests="1" failures="0" errors="0"><testcase name="alpha" time="0.100"/></testsuite>"#;
        let wrapped = wrap_testsuites(1, 0, 0, Some(0.1), suite).unwrap();
        let outcomes = junit::test_case_outcomes("nextest", &wrapped).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].test, "pkg::it alpha");
        assert_eq!(outcomes[0].ending, Ending::Passed);
        let no_time = wrap_testsuites(1, 0, 0, None, suite).unwrap();
        assert!(no_time.contains(r#"<testsuites tests="1" failures="0" errors="0">"#));
        assert_eq!(
            wrap_testsuites_ranges(suite, &[(0, suite.len())], 1, 0, 0, Some(0.1)).unwrap(),
            wrapped
        );
    }

    #[test]
    fn raw_cases_and_single_suite_escape_xml_attributes() {
        let mut buf = Vec::new();
        let raw = br#"<testcase classname="c" name="t1" time="0.250"/>"#;
        let counts = TestSuiteCounts {
            tests: 1,
            time_seconds: Some(0.25),
            ..Default::default()
        };
        write_testsuite_raw_cases(
            &mut buf,
            r#"suite "a" & <b'>"#,
            counts,
            [raw.as_slice()],
            b"  ",
        )
        .unwrap();
        let raw_xml = wrap_testsuites(1, 0, 0, Some(0.25), &buf).unwrap();
        assert_eq!(
            junit::test_cases("pytest", &raw_xml).unwrap()[0].suite,
            r#"suite "a" & <b'>"#
        );

        let cases = [
            SyntheticTestCase {
                classname: "stress",
                name: r#"crate::a&b<"c">' (iter 1)"#,
                time: Some("0.001"),
                failure_message: None,
            },
            SyntheticTestCase {
                classname: "t3.metrology",
                name: "counts-deep",
                time: Some("0"),
                failure_message: Some(r#"failed with "code" <1> & 'err'"#),
            },
        ];
        let xml = render_single_suite("t3.metrology", &cases).unwrap();
        let parsed = junit::test_cases("metrology", &xml).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].ending, Ending::Passed);
        assert_eq!(parsed[0].test, r#"stress crate::a&b<"c">' (iter 1)"#);
        assert_eq!(parsed[1].ending, Ending::Failed);
        assert_eq!(
            parsed[1]
                .first_failure
                .as_ref()
                .and_then(|f| f.message.as_deref()),
            Some(r#"failed with "code" <1> & 'err'"#)
        );
    }
}
