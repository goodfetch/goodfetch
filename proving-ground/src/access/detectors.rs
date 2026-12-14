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
const CREEPJS_ASSET: &str = concat!(
    include_str!("../../pages/access/detectors/vendor/creepjs.js.aa"),
    include_str!("../../pages/access/detectors/vendor/creepjs.js.ab"),
    include_str!("../../pages/access/detectors/vendor/creepjs.js.ac"),
);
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
           if (window.crypto && !window.crypto.subtle) {\n\
             const K = [\n\
               0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,\n\
               0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,\n\
               0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,\n\
               0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,\n\
               0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,\n\
               0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,\n\
               0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,\n\
               0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2\n\
             ];\n\
             const sha256 = (data) => {\n\
               const bytes = data instanceof ArrayBuffer ? new Uint8Array(data) : new Uint8Array(data.buffer, data.byteOffset, data.byteLength);\n\
               const H = [0x6a09e667,0xbb67ae85,0x3c6ef372,0xa54ff53a,0x510e527f,0x9b05688c,0x1f83d9ab,0x5be0cd19];\n\
               const bitLen = bytes.length * 8;\n\
               const paddedLen = (bytes.length + 9 + 63) & ~63;\n\
               const buf = new Uint8Array(paddedLen);\n\
               buf.set(bytes);\n\
               buf[bytes.length] = 0x80;\n\
               const view = new DataView(buf.buffer);\n\
               view.setUint32(paddedLen - 8, Math.floor(bitLen / 0x100000000), false);\n\
               view.setUint32(paddedLen - 4, bitLen >>> 0, false);\n\
               const W = new Uint32Array(64);\n\
               for (let off = 0; off < paddedLen; off += 64) {\n\
                 for (let i = 0; i < 16; i++) W[i] = view.getUint32(off + i * 4, false);\n\
                 for (let i = 16; i < 64; i++) {\n\
                   const s0 = ((W[i-15] >>> 7) | (W[i-15] << 25)) ^ ((W[i-15] >>> 18) | (W[i-15] << 14)) ^ (W[i-15] >>> 3);\n\
                   const s1 = ((W[i-2] >>> 17) | (W[i-2] << 15)) ^ ((W[i-2] >>> 19) | (W[i-2] << 13)) ^ (W[i-2] >>> 10);\n\
                   W[i] = (W[i-16] + s0 + W[i-7] + s1) >>> 0;\n\
                 }\n\
                 let [a,b,c,d,e,f,g,h] = H;\n\
                 for (let i = 0; i < 64; i++) {\n\
                   const S1 = ((e >>> 6) | (e << 26)) ^ ((e >>> 11) | (e << 21)) ^ ((e >>> 25) | (e << 7));\n\
                   const ch = (e & f) ^ (~e & g);\n\
                   const t1 = (h + S1 + ch + K[i] + W[i]) >>> 0;\n\
                   const S0 = ((a >>> 2) | (a << 30)) ^ ((a >>> 13) | (a << 19)) ^ ((a >>> 22) | (a << 10));\n\
                   const maj = (a & b) ^ (a & c) ^ (b & c);\n\
                   const t2 = (S0 + maj) >>> 0;\n\
                   h = g; g = f; f = e; e = (d + t1) >>> 0;\n\
                   d = c; c = b; b = a; a = (t1 + t2) >>> 0;\n\
                 }\n\
                 H[0]=(H[0]+a)>>>0; H[1]=(H[1]+b)>>>0; H[2]=(H[2]+c)>>>0; H[3]=(H[3]+d)>>>0;\n\
                 H[4]=(H[4]+e)>>>0; H[5]=(H[5]+f)>>>0; H[6]=(H[6]+g)>>>0; H[7]=(H[7]+h)>>>0;\n\
               }\n\
               const out = new Uint8Array(32);\n\
               const outView = new DataView(out.buffer);\n\
               for (let i = 0; i < 8; i++) outView.setUint32(i * 4, H[i], false);\n\
               return out.buffer;\n\
             };\n\
             Object.defineProperty(window.crypto, \"subtle\", {\n\
               value: { digest: (_algo, data) => Promise.resolve(sha256(data)) },\n\
               configurable: true,\n\
             });\n\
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
