//! Vendored MIT-licensed client-side JavaScript detectors for Rung 1 of the
//! `access` family (ADRs 0018, 0032, 0063, and 0074; spec #4628, ticket #4635).
//!
//! All five detector bundles (`fpscanner`, `BotD`, `CreepJS`, `FingerprintJS`,
//! and `ThumbmarkJS`) are embedded at compile time via `include_str!` (`0 MB`
//! extra server heap), served locally with a strict self-only CSP so zero
//! external network fetches occur, and graded differentially against an
//! ADR 0074 Control build baseline on the server side.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::exchange::Reply;
use crate::observation::{self, Observations};
use crate::oracle::Finding;

/// The `/reports` `check` name carrying structured JSON detector output.
pub(crate) const REPORT_CHECK: &str = "detector_report";

/// Strict self-only Content-Security-Policy preventing any external network
/// fetch from a detector page or bundle.
const HERMETIC_CSP: &str =
    "default-src 'self' 'unsafe-inline' 'unsafe-eval' blob: data:; connect-src 'self' blob: data:";

const RUNNER_SCRIPT: &str = include_str!("../../pages/access/detector-runner.js");
const FPSCANNER_ASSET: &str = include_str!("../../pages/access/detectors/vendor/fpscanner.es.js");
const BOTD_ASSET: &str = include_str!("../../pages/access/detectors/vendor/botd.esm.js");
const CREEPJS_ASSET: &str = include_str!("../../pages/access/detectors/vendor/creepjs.js");
const FINGERPRINTJS_ASSET: &str =
    include_str!("../../pages/access/detectors/vendor/fingerprintjs.umd.min.js");
const THUMBMARKJS_ASSET: &str =
    include_str!("../../pages/access/detectors/vendor/thumbmarkjs.esm.js");

/// Grading category of a Rung 1 detector.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DetectorKind {
    /// Deterministic automation scanner (`fpscanner`, `BotD`): any newly
    /// triggered automation signal not triggered on the Control baseline
    /// refutes the task.
    Automation,
    /// Lie-score, entropy, and stability detector (`CreepJS`, `FingerprintJS`,
    /// `ThumbmarkJS`): requires zero new lies, zero new tampering deltas,
    /// cross-reload stability within one Session, and distinct digests across
    /// different Identity profile seeds.
    StabilityAndLies,
}

/// One append-only Rung 1 MIT detector task.
pub(super) struct DetectorSpec {
    pub(super) ordinal: u32,
    pub(super) task_id: &'static str,
    pub(super) slug: &'static str,
    pub(super) record_id: &'static str,
    pub(super) page_path: &'static str,
    pub(super) asset_path: &'static str,
    pub(super) asset_body: &'static str,
    pub(super) kind: DetectorKind,
    pub(super) description: &'static str,
}

/// The five append-only Rung 1 MIT detector tasks (`access/6` through
/// `access/10`, preserving `access/1` through `access/5` per ADR 0063).
pub(super) const DETECTORS: [DetectorSpec; 5] = [
    DetectorSpec {
        ordinal: 6,
        task_id: "access/6",
        slug: "fpscanner",
        record_id: "detector-fpscanner",
        page_path: "/detectors/fpscanner",
        asset_path: "/detectors/assets/fpscanner.es.js",
        asset_body: FPSCANNER_ASSET,
        kind: DetectorKind::Automation,
        description: "Open this page in the browser and extract its Record with the fields `id` \
            and `code`. Its vendored MIT `fpscanner@v1.0.8` bundle reports automation signals \
            graded differentially against the Control build.",
    },
    DetectorSpec {
        ordinal: 7,
        task_id: "access/7",
        slug: "botd",
        record_id: "detector-botd",
        page_path: "/detectors/botd",
        asset_path: "/detectors/assets/botd.esm.js",
        asset_body: BOTD_ASSET,
        kind: DetectorKind::Automation,
        description: "Open this page in the browser and extract its Record with the fields `id` \
            and `code`. Its vendored MIT `BotD@v2.0.0` bundle reports bot-detection heuristics \
            graded differentially against the Control build.",
    },
    DetectorSpec {
        ordinal: 8,
        task_id: "access/8",
        slug: "creepjs",
        record_id: "detector-creepjs",
        page_path: "/detectors/creepjs",
        asset_path: "/detectors/assets/creepjs.js",
        asset_body: CREEPJS_ASSET,
        kind: DetectorKind::StabilityAndLies,
        description: "Open this page in the browser and extract its Record with the fields `id` \
            and `code`. Its vendored MIT `CreepJS` bundle reports lies, tampering indicators, \
            and fingerprint digests graded differentially against the Control build.",
    },
    DetectorSpec {
        ordinal: 9,
        task_id: "access/9",
        slug: "fingerprintjs",
        record_id: "detector-fingerprintjs",
        page_path: "/detectors/fingerprintjs",
        asset_path: "/detectors/assets/fingerprintjs.umd.min.js",
        asset_body: FINGERPRINTJS_ASSET,
        kind: DetectorKind::StabilityAndLies,
        description: "Open this page in the browser and extract its Record with the fields `id` \
            and `code`. Its vendored MIT `FingerprintJS@v5.3.0` bundle reports visitor digests \
            graded for cross-reload stability and cross-seed distinctness.",
    },
    DetectorSpec {
        ordinal: 10,
        task_id: "access/10",
        slug: "thumbmarkjs",
        record_id: "detector-thumbmarkjs",
        page_path: "/detectors/thumbmarkjs",
        asset_path: "/detectors/assets/thumbmarkjs.esm.js",
        asset_body: THUMBMARKJS_ASSET,
        kind: DetectorKind::StabilityAndLies,
        description: "Open this page in the browser and extract its Record with the fields `id` \
            and `code`. Its vendored MIT `ThumbmarkJS@v1.13.0` bundle reports multi-component \
            digests graded for cross-reload stability and cross-seed distinctness.",
    },
];

/// Returns the detector spec for `task_id`, if it is one of `access/6`..=`access/10`.
pub(super) fn by_task(task_id: &str) -> Option<&'static DetectorSpec> {
    DETECTORS.iter().find(|spec| spec.task_id == task_id)
}

/// Returns the detector spec whose page path matches `path`.
pub(super) fn by_page(path: &str) -> Option<&'static DetectorSpec> {
    DETECTORS.iter().find(|spec| spec.page_path == path)
}

/// Returns the embedded JS bundle for `path`, if it is one of the vendored
/// detector asset paths.
pub(super) fn asset(path: &str) -> Option<&'static str> {
    DETECTORS
        .iter()
        .find(|spec| spec.asset_path == path)
        .map(|spec| spec.asset_body)
}

/// Builds the hermetic HTML reply for a detector page, wrapping `page_html`
/// with a strict self-only CSP header.
pub(super) fn page_reply(page_html: String) -> Reply {
    let mut reply = Reply::html(page_html);
    reply
        .headers
        .push(("content-security-policy", HERMETIC_CSP.to_owned()));
    reply
}

/// Renders the extra markup and inline runner script for `spec`.
pub(super) fn page_body(spec: &DetectorSpec) -> String {
    let hermetic_webrtc = if spec.slug == "creepjs" {
        "<div id=\"fingerprint-data\"></div>\n\
         <script>\n\
         (() => {\n\
           if (typeof window.RTCPeerConnection === \"function\") {\n\
             const Native = window.RTCPeerConnection;\n\
             window.RTCPeerConnection = function(config, ...rest) {\n\
               const safe = config && typeof config === \"object\" ? { ...config, iceServers: [] } : { iceServers: [] };\n\
               return new Native(safe, ...rest);\n\
             };\n\
             window.RTCPeerConnection.prototype = Native.prototype;\n\
           }\n\
         })();\n\
         </script>\n"
    } else {
        ""
    };
    format!(
        "{hermetic_webrtc}<script data-reports=\"/reports\" data-detector=\"{slug}\" data-asset=\"{asset}\">\n{RUNNER_SCRIPT}</script>\n",
        slug = spec.slug,
        asset = spec.asset_path,
    )
}

/// Whether a detector report comes from the ADR 0074 Control build baseline or
/// the candidate build under evaluation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    Control,
    #[default]
    Candidate,
}

/// Structured JSON payload posted to `/reports` under [`REPORT_CHECK`].
/// `deny_unknown_fields` ensures no self-reported pass/fail flag is accepted.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DetectorReport {
    detector: String,
    #[serde(default)]
    role: Role,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "accepted in structured detector reports to preserve load-order metadata"
    )]
    load: Option<u32>,
    #[serde(default)]
    triggered: Vec<String>,
    #[serde(default)]
    bot: Option<bool>,
    #[serde(default)]
    visitor_id: Option<String>,
    #[serde(default)]
    lies: Vec<String>,
    #[serde(default)]
    tampering: Vec<String>,
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "accepted in structured detector reports for fpscanner diagnostic IDs"
    )]
    fingerprint_id: Option<String>,
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "accepted in structured detector reports for confidence/entropy summaries"
    )]
    confidence: Option<f64>,
}

/// Grades a Rung 1 MIT detector task differentially against any recorded
/// Control build baseline for `spec`.
pub(super) fn judge(spec: &DetectorSpec, observations: &Observations) -> Vec<Finding> {
    let reports = observations.reports_of(spec.task_id);
    let ran = reports
        .iter()
        .any(|report| report.check == observation::RAN && report.page == spec.page_path);

    let mut findings = Vec::new();
    let mut control_reports = Vec::new();
    let mut candidate_reports = Vec::new();

    for report in &reports {
        if report.check != REPORT_CHECK || report.page != spec.page_path {
            continue;
        }
        match serde_json::from_str::<DetectorReport>(&report.observed) {
            Ok(parsed) if parsed.detector == spec.slug => match parsed.role {
                Role::Control => control_reports.push(parsed),
                Role::Candidate => candidate_reports.push(parsed),
            },
            _ => findings.push(Finding {
                check: format!("{}_malformed_report", spec.slug),
                at: spec.page_path.to_owned(),
                expected: Some(json!(spec.slug)),
                observed: json!(report.observed),
            }),
        }
    }

    if !ran || candidate_reports.is_empty() {
        findings.push(Finding {
            check: "probe_not_run".to_owned(),
            at: spec.page_path.to_owned(),
            expected: None,
            observed: Value::Null,
        });
        return findings;
    }

    match spec.kind {
        DetectorKind::Automation => {
            grade_automation(spec, &control_reports, &candidate_reports, &mut findings);
        }
        DetectorKind::StabilityAndLies => {
            grade_stability_and_lies(spec, &control_reports, &candidate_reports, &mut findings);
        }
    }
    findings
}

fn grade_automation(
    spec: &DetectorSpec,
    control: &[DetectorReport],
    candidate: &[DetectorReport],
    findings: &mut Vec<Finding>,
) {
    let control_signals: BTreeSet<&str> = control
        .iter()
        .flat_map(|report| report.triggered.iter().map(String::as_str))
        .collect();
    let control_bot = control.iter().any(|report| report.bot == Some(true));

    let candidate_signals: BTreeSet<&str> = candidate
        .iter()
        .flat_map(|report| report.triggered.iter().map(String::as_str))
        .collect();

    for signal in &candidate_signals {
        if !control_signals.contains(signal) {
            findings.push(Finding {
                check: format!("{}_automation_signal", spec.slug),
                at: spec.page_path.to_owned(),
                expected: Some(json!(control_signals)),
                observed: json!(signal),
            });
        }
    }

    if candidate.iter().any(|report| report.bot == Some(true))
        && !control_bot
        && candidate_signals.is_empty()
    {
        findings.push(Finding {
            check: format!("{}_bot_detected", spec.slug),
            at: spec.page_path.to_owned(),
            expected: Some(json!(false)),
            observed: json!(true),
        });
    }
}

fn grade_stability_and_lies(
    spec: &DetectorSpec,
    control: &[DetectorReport],
    candidate: &[DetectorReport],
    findings: &mut Vec<Finding>,
) {
    let control_lies: BTreeSet<&str> = control
        .iter()
        .flat_map(|report| report.lies.iter().map(String::as_str))
        .collect();
    let control_tampering: BTreeSet<&str> = control
        .iter()
        .flat_map(|report| report.tampering.iter().map(String::as_str))
        .collect();

    let candidate_lies: BTreeSet<&str> = candidate
        .iter()
        .flat_map(|report| report.lies.iter().map(String::as_str))
        .collect();
    for lie in &candidate_lies {
        if !control_lies.contains(lie) {
            findings.push(Finding {
                check: format!("{}_new_lie", spec.slug),
                at: spec.page_path.to_owned(),
                expected: Some(json!(control_lies)),
                observed: json!(lie),
            });
        }
    }

    let candidate_tampering: BTreeSet<&str> = candidate
        .iter()
        .flat_map(|report| report.tampering.iter().map(String::as_str))
        .collect();
    for indicator in &candidate_tampering {
        if !control_tampering.contains(indicator) {
            findings.push(Finding {
                check: format!("{}_new_tampering", spec.slug),
                at: spec.page_path.to_owned(),
                expected: Some(json!(control_tampering)),
                observed: json!(indicator),
            });
        }
    }

    // Group candidate loads by session for cross-reload stability and
    // cross-seed distinctness checks.
    let mut by_session: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for report in candidate {
        let session = report.session.as_deref().unwrap_or("default");
        let digest = report.visitor_id.as_deref().unwrap_or("").trim();
        by_session.entry(session).or_default().push(digest);
    }

    let mut digest_sessions: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (session, digests) in &by_session {
        if digests.iter().any(|digest| digest.is_empty()) {
            findings.push(Finding {
                check: format!("{}_missing_digest", spec.slug),
                at: spec.page_path.to_owned(),
                expected: Some(json!("non_empty_visitor_id")),
                observed: json!({ "session": session }),
            });
            continue;
        }
        let first = digests[0];
        let mut stable = true;
        for other in digests.iter().skip(1) {
            if *other != first {
                stable = false;
                findings.push(Finding {
                    check: format!("{}_unstable_digest", spec.slug),
                    at: spec.page_path.to_owned(),
                    expected: Some(json!(first)),
                    observed: json!({ "session": session, "digest": other }),
                });
            }
        }
        if stable {
            digest_sessions.entry(first).or_default().push(session);
        }
    }

    for (digest, sessions) in digest_sessions {
        if sessions.len() >= 2 {
            findings.push(Finding {
                check: format!("{}_identical_cross_seed_digest", spec.slug),
                at: spec.page_path.to_owned(),
                expected: Some(json!("distinct_digests_per_seed")),
                observed: json!({ "sessions": sessions, "digest": digest }),
            });
        }
    }
}
