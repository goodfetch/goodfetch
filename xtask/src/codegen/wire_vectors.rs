//! Rust-generated wire-format golden vectors (ADR 0038, ADR 0079, ADR 0092,
//! ADR 0149): serialized directly from `goodfetch-protocol`'s authoritative
//! Rust serde types and round-tripped back before writing. TypeScript and
//! Python tests read `crates/goodfetch-protocol/generated/wire_vectors.json`
//! so serde attribute drift (`tag`, `rename_all`, `flatten`, `point_in_time`,
//! `skip_serializing_if`) cannot diverge silently from SDK parsers.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, ensure};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::daemon::DaemonToken;
use goodfetch_protocol::jsonrpc::{
    ErrorData, ErrorObject, ErrorResponse, ProtocolFailure, RequestId, Version,
};
use goodfetch_protocol::live_view::{
    LIVE_VIEW_VIEWER_LIMIT, LiveViewControlAct, LiveViewEnd, LiveViewEngineMessage,
    LiveViewPauseAnswer, LiveViewScreen, LiveViewTab, LiveViewTier, LiveViewViewerMessage,
};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::{
    EngineStep, HumanPause, Lifecycle, PauseOrigin, ProgressMessage, RunId, RunProgress, RunWriter,
    StopReason,
};

/// Where the committed wire-format golden vectors live.
const OUTPUT: &str = "crates/goodfetch-protocol/generated/wire_vectors.json";

/// One protocol source module present only in the full workspace, not in
/// `xtask`'s minimal `codegen` fixture crate.
const LIVE_VIEW_SOURCE: &str = "crates/goodfetch-protocol/src/live_view.rs";

/// Serializes `value` with `serde_json` and checks that deserializing it back
/// recovers an equal Rust value.
fn round_trip<T>(name: &str, value: &T) -> Result<Value>
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let wire =
        serde_json::to_value(value).with_context(|| format!("serializing wire vector `{name}`"))?;
    let back: T = serde_json::from_value(wire.clone())
        .with_context(|| format!("deserializing wire vector `{name}`"))?;
    ensure!(
        &back == value,
        "wire vector `{name}` did not round-trip identically: expected {value:?}, got {back:?}"
    );
    Ok(wire)
}

fn utc_millis(seconds: u64, millis: u32) -> SystemTime {
    UNIX_EPOCH + Duration::new(seconds, millis * 1_000_000)
}

fn setting_invalid_error() -> ErrorObject {
    let mut details = Map::new();
    details.insert("fix".to_owned(), json!("Pass a timeout of 1 ms or more."));
    details.insert("operation".to_owned(), json!("page.goto"));
    details.insert("call_id".to_owned(), json!("call-7"));
    details.insert("run_id".to_owned(), json!("run-3"));
    details.insert(
        "target".to_owned(),
        json!("page.getByRole('button', { name: 'Buy' })"),
    );
    details.insert("url".to_owned(), json!("https://shop.example/cart"));
    details.insert("observed".to_owned(), json!("a button that is disabled"));
    details.insert(
        "limit".to_owned(),
        json!({ "key": "timeout", "value": 0, "layer": "run", "origin": "argument" }),
    );
    details.insert(
        "call_log".to_owned(),
        json!([
            "waiting for getByRole('button')",
            "  locator resolved to <button>"
        ]),
    );
    details.insert("reason".to_owned(), json!("below_least"));

    ErrorObject {
        code: ErrorGroup::Program.json_rpc_class(),
        message: "page.goto's timeout of 0 ms is below the least, 1 ms".to_owned(),
        data: ErrorData {
            code: "setting_invalid".to_owned(),
            retryable: false,
            details,
        },
    }
}

fn protocol_parse_error() -> ErrorObject {
    ErrorObject {
        code: ProtocolFailure::ParseError.code(),
        message: "invalid JSON".to_owned(),
        data: ErrorData {
            code: ProtocolFailure::ParseError.name().to_owned(),
            retryable: false,
            details: Map::new(),
        },
    }
}

fn unknown_future_page_error() -> ErrorObject {
    let mut details = Map::new();
    details.insert("future_field".to_owned(), json!("kept"));
    ErrorObject {
        code: ErrorGroup::Page.json_rpc_class(),
        message: "the page went away".to_owned(),
        data: ErrorData {
            code: "a_code_from_a_newer_engine".to_owned(),
            retryable: true,
            details,
        },
    }
}

fn live_view_limit_error() -> ErrorObject {
    let mut details = Map::new();
    details.insert(
        "limit".to_owned(),
        json!({ "key": "live_view.max_viewers", "value": 10, "layer": "default" }),
    );
    ErrorObject {
        code: LIVE_VIEW_VIEWER_LIMIT.group.json_rpc_class(),
        message: "viewer limit reached".to_owned(),
        data: ErrorData {
            code: LIVE_VIEW_VIEWER_LIMIT.name.to_owned(),
            retryable: LIVE_VIEW_VIEWER_LIMIT.retryable,
            details,
        },
    }
}

fn error_vectors() -> Result<(Value, Value)> {
    let setting_invalid = setting_invalid_error();
    let parse_error = protocol_parse_error();
    let unknown_page = unknown_future_page_error();
    let error_response = ErrorResponse {
        jsonrpc: Version,
        id: Some(RequestId::Number(7)),
        error: setting_invalid.clone(),
    };
    let error_response_null_id = ErrorResponse {
        jsonrpc: Version,
        id: None,
        error: parse_error.clone(),
    };

    let objects = json!({
        "setting_invalid_full": round_trip("error_objects.setting_invalid_full", &setting_invalid)?,
        "protocol_parse_error": round_trip("error_objects.protocol_parse_error", &parse_error)?,
        "unknown_future_page_error": round_trip("error_objects.unknown_future_page_error", &unknown_page)?,
    });
    let responses = json!({
        "numbered_id": round_trip("error_responses.numbered_id", &error_response)?,
        "null_id": round_trip("error_responses.null_id", &error_response_null_id)?,
    });
    Ok((objects, responses))
}

fn pause_origin_vectors() -> Result<Value> {
    Ok(json!({
        "program": round_trip("pause_origins.program", &PauseOrigin::Program)?,
        "engine_login_recovery": round_trip(
            "pause_origins.engine_login_recovery",
            &PauseOrigin::Engine { step: EngineStep::LoginRecovery },
        )?,
        "engine_challenge_ladder": round_trip(
            "pause_origins.engine_challenge_ladder",
            &PauseOrigin::Engine { step: EngineStep::ChallengeLadder },
        )?,
        "engine_approval": round_trip(
            "pause_origins.engine_approval",
            &PauseOrigin::Engine { step: EngineStep::Approval },
        )?,
        "engine_browser_offline": round_trip(
            "pause_origins.engine_browser_offline",
            &PauseOrigin::Engine { step: EngineStep::BrowserOffline },
        )?,
    }))
}

fn run_progress_vectors() -> Result<Value> {
    let run_id = RunId::parse("run-golden-1").context("parsing golden RunId")?;
    let progress_message =
        ProgressMessage::parse("waiting on verification").context("parsing golden message")?;
    // 2026-11-19T08:30:00.123Z, 08:25:00Z, 08:28:00Z, 08:40:00Z, 08:29:00Z
    let at = utc_millis(1_795_077_000, 123);
    let checkpoint_at = utc_millis(1_795_076_700, 0);
    let since_program = utc_millis(1_795_076_880, 0);
    let deadline_program = utc_millis(1_795_077_600, 0);
    let since_engine = utc_millis(1_795_076_940, 0);

    let mut kind_parts = Map::new();
    kind_parts.insert("queued".to_owned(), json!(4));

    let paused_live = RunProgress {
        run_id: run_id.clone(),
        run_instance: None,
        position: 3,
        at,
        lifecycle: Lifecycle::Running,
        writer: RunWriter::Live,
        epoch: 2,
        checkpoint_at: Some(checkpoint_at),
        pauses: vec![
            HumanPause {
                session: "session-1".to_owned(),
                page: "page-1".to_owned(),
                reason: Some("confirm checkout".to_owned()),
                until: Some("url matches /done".to_owned()),
                raised_by: PauseOrigin::Program,
                since: since_program,
                deadline: Some(deadline_program),
            },
            HumanPause {
                session: "session-1".to_owned(),
                page: "page-2".to_owned(),
                reason: Some("page check waiting".to_owned()),
                until: None,
                raised_by: PauseOrigin::Engine {
                    step: EngineStep::ChallengeLadder,
                },
                since: since_engine,
                deadline: None,
            },
        ],
        message: Some(progress_message),
        storage: None,
        warning: None,
        stop_reason: None,
        last: false,
        raw_cdp_attaches: Vec::new(),
        kind_parts,
    };

    let stopped_absent = RunProgress {
        run_id,
        run_instance: None,
        position: 9,
        at: deadline_program,
        lifecycle: Lifecycle::Stopped,
        writer: RunWriter::Absent,
        epoch: 2,
        checkpoint_at: None,
        pauses: Vec::new(),
        message: None,
        storage: None,
        warning: None,
        stop_reason: Some(StopReason::Timeout),
        last: true,
        raw_cdp_attaches: Vec::new(),
        kind_parts: Map::new(),
    };

    Ok(json!({
        "paused_live": round_trip("run_progress.paused_live", &paused_live)?,
        "stopped_absent": round_trip("run_progress.stopped_absent", &stopped_absent)?,
    }))
}

fn live_view_vectors() -> Result<(Value, Value)> {
    let session = SessionId("session-1".to_owned());
    let page = PageId("page-1".to_owned());
    let token = DaemonToken::new("golden-channel-token");
    let screen = LiveViewScreen {
        width: 1280,
        height: 720,
        device_pixel_ratio: 2.0,
    };

    let engine = json!({
        "opened": round_trip(
            "live_view_engine_messages.opened",
            &LiveViewEngineMessage::Opened {
                session: session.clone(),
                tier: LiveViewTier::Screencast,
            },
        )?,
        "tabs": round_trip(
            "live_view_engine_messages.tabs",
            &LiveViewEngineMessage::Tabs {
                tabs: vec![LiveViewTab {
                    page: page.clone(),
                    paused: false,
                }],
                shown: Some(page),
            },
        )?,
        "pause": round_trip(
            "live_view_engine_messages.pause",
            &LiveViewEngineMessage::Pause {
                pause: None,
                page: None,
                reason: Some("confirm checkout".to_owned()),
                until: None,
                raised_by: None,
                since: None,
                deadline: None,
            },
        )?,
        "redirect": round_trip(
            "live_view_engine_messages.redirect",
            &LiveViewEngineMessage::Redirect {
                url: "https://peer.example:7432".to_owned(),
                token: token.clone(),
                owner: "worker-2".to_owned(),
            },
        )?,
        "error": round_trip(
            "live_view_engine_messages.error",
            &LiveViewEngineMessage::Error {
                error: live_view_limit_error(),
            },
        )?,
        "ended": round_trip(
            "live_view_engine_messages.ended",
            &LiveViewEngineMessage::Ended {
                reason: LiveViewEnd::SessionClosed,
            },
        )?,
    });
    let viewer = json!({
        "open": round_trip(
            "live_view_viewer_messages.open",
            &LiveViewViewerMessage::Open {
                token,
                session,
                screen,
            },
        )?,
        "control_take": round_trip(
            "live_view_viewer_messages.control_take",
            &LiveViewViewerMessage::Control {
                act: LiveViewControlAct::Take,
            },
        )?,
        "pause_done": round_trip(
            "live_view_viewer_messages.pause_done",
            &LiveViewViewerMessage::Pause {
                answer: LiveViewPauseAnswer::Done,
            },
        )?,
        "pause_decline": round_trip(
            "live_view_viewer_messages.pause_decline",
            &LiveViewViewerMessage::Pause {
                answer: LiveViewPauseAnswer::Decline {
                    note: Some("not my account".to_owned()),
                },
            },
        )?,
    });
    Ok((engine, viewer))
}

/// Generates the golden wire-format vector file for the full workspace;
/// returns no files in a minimal fixture workspace that does not define the
/// protocol modules serialized here.
pub(super) fn generate(root: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    if !root.join(LIVE_VIEW_SOURCE).exists() {
        return Ok(BTreeMap::new());
    }
    Ok(BTreeMap::from([(OUTPUT.to_owned(), render()?)]))
}

fn render() -> Result<Vec<u8>> {
    let (error_objects, error_responses) = error_vectors()?;
    let (live_view_engine_messages, live_view_viewer_messages) = live_view_vectors()?;
    let document = json!({
        "generated_by": "xtask codegen",
        "error_objects": error_objects,
        "error_responses": error_responses,
        "pause_origins": pause_origin_vectors()?,
        "run_progress": run_progress_vectors()?,
        "live_view_engine_messages": live_view_engine_messages,
        "live_view_viewer_messages": live_view_viewer_messages,
    });
    let mut text = serde_json::to_string_pretty(&document)?;
    text.push('\n');
    Ok(text.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_round_tripped_wire_vectors() {
        let bytes = render().expect("wire vectors generate cleanly");
        let parsed: Value = serde_json::from_slice(&bytes).expect("valid JSON");

        assert_eq!(
            parsed["pause_origins"]["program"],
            json!({ "by": "program" })
        );
        assert_eq!(
            parsed["pause_origins"]["engine_challenge_ladder"],
            json!({ "by": "engine", "step": "challenge_ladder" })
        );
        assert_eq!(
            parsed["error_objects"]["setting_invalid_full"]["data"]["code"],
            json!("setting_invalid")
        );
        assert_eq!(
            parsed["live_view_engine_messages"]["error"]["kind"],
            json!("error")
        );
        assert_eq!(
            parsed["live_view_engine_messages"]["error"]["error"]["data"]["code"],
            json!("live_view_viewer_limit")
        );
    }
}
