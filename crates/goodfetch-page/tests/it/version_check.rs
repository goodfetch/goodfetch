//! The version check of a launched build (ADR 0035): the pinned Chrome for
//! Testing, launched on a day many Chrome majors after its own, is graded
//! against the shipped release table, outdated, and the Run goes on with
//! `browser_build_outdated` in its report.

use std::collections::BTreeMap;
use std::process::{Command, Stdio};
use std::time::SystemTime;

use goodfetch_engine::browser_cache::{BrowserChoice, BrowserSource, Platform, browser_source};
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_support::CHROME_FOR_TESTING_BUILD;
use serde_json::{Map, Value, json};

use crate::handler_page::{RUN, with_handler_page_on};

/// A day the shipped table schedules Chrome 170 for, months after the
/// pinned build's major.
fn far_ahead() -> SystemTime {
    let day: jiff::Timestamp = "2027-06-01T00:00:00Z".parse().expect("a literal timestamp");
    SystemTime::from(day)
}

/// Returns the expected Chrome/Chromium major version for the active platform:
/// the pinned Chrome for Testing major on pinned platforms, or the actual
/// detected major from `<chromium> --version` when `BrowserSource::Installed`
/// is active (Linux arm64 / musl).
#[expect(
    clippy::disallowed_methods,
    reason = "integration test reads `<chromium> --version` synchronously on its test thread"
)]
fn active_browser_major() -> String {
    match browser_source(
        Platform::current(),
        &BrowserChoice::Default,
        &BTreeMap::new(),
    ) {
        BrowserSource::Pinned { .. } => CHROME_FOR_TESTING_BUILD
            .split('.')
            .next()
            .expect("a build has a major")
            .to_owned(),
        BrowserSource::Installed { candidates, .. } => {
            let exe = candidates
                .into_iter()
                .find(|path| path.is_file())
                .expect("distribution Chromium is installed");
            let output = Command::new(&exe)
                .arg("--version")
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .expect("distribution Chromium answers --version");
            assert!(
                output.status.success(),
                "`{} --version` exited with {}",
                exe.display(),
                output.status
            );
            let text = String::from_utf8_lossy(&output.stdout);
            text.split_whitespace()
                .find_map(|token| {
                    let mut parts = token.split('.');
                    let major = parts.next()?;
                    let _minor = parts.next()?;
                    major
                        .parse::<u32>()
                        .ok()
                        .filter(|&n| n > 0)
                        .map(|n| n.to_string())
                })
                .unwrap_or_else(|| panic!("no major version in `{}`", text.trim()))
        }
    }
}

/// Covers: story:8-47, story:8-49
#[test]
fn a_pinned_build_many_majors_behind_warns_and_the_run_goes_on() {
    let gate = RecordingGate::new();
    let major = active_browser_major();
    with_handler_page_on(&gate, far_ahead(), Map::new(), async |program| {
        let evaluated = program
            .on_page("page.evaluate", json!({ "function": "() => 1 + 1" }))
            .await;
        let finished = program.call("run.finish", &json!({ "run_id": RUN })).await;

        let outdated: Vec<&Value> = finished["result"]["warnings"]
            .as_array()
            .unwrap_or_else(|| panic!("no Run report: {finished}"))
            .iter()
            .filter(|warning| warning["code"] == json!("browser_build_outdated"))
            .collect();
        let message = outdated
            .first()
            .and_then(|warning| warning["message"].as_str())
            .unwrap_or_default();
        assert_eq!(
            (
                evaluated["result"]["value"].clone(),
                outdated.len(),
                message.starts_with(&format!("The browser build, Chrome {major}, is outdated: ")),
                message.contains(" versions and ")
                    && message.contains(" weeks behind Chrome's Stable, "),
            ),
            (json!(2), 1, true, true),
            "{finished}"
        );
    });
}
