//! The Sessions table against a Run that stops while a Session opens
//! (#1763), and a page that ends past its memory cap: an in-process engine
//! of the engine's operations, the page crate's and the test's own, on the
//! test `Clock` and `Entropy` with blocking work inline, whose test
//! operations drive the table themselves, step by step. One opens a Run's
//! default Session and stops the Run while the open waits for its record in
//! run state: a Session left in the table past its Run's clean-up would
//! hold the Run, its browsers and its egress relay forever. The other ends
//! a page past its memory cap as its watch does: a page found in neither
//! the open pages nor the ended ones would answer `closed`. A last one
//! reads which Sessions interception alone holds (#2435), and one which
//! Session's end the run file waits for (#2168). Another panics in a task
//! of a Session's owner, which closes that Session alone (#3263), and one
//! in a task of a browser's owner, which is that browser's crash (#3265).
//! One more starts a Run and opens a Session of it through `run.new_session`
//! from its own source, whose domain lies below its registrable domain,
//! which the open refuses with `setting_invalid` (#1310). The last replaces
//! a page's request part (#2277): the page answers its new Page ID alone,
//! its earlier one raises `closed`, and the browser reads no command for it.
#![expect(
    clippy::disallowed_methods,
    reason = "tests run on the test Clock and Entropy (ADR 0059)"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::egress::CdpUrlOrigin;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::run_state::{RunStateError, RunStateOptions};
use goodfetch_engine::runs::{self, EndedBy, RunParts, Start, Started};
use goodfetch_engine::settings::{Opening, RunSettings};
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{
    CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine, Handler,
    Identity,
};
use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::governor::BROWSER_PAGE_MEMORY_CAP;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::session::NewSessionParams;
use goodfetch_protocol::run::{RunId, RunKind, StopReason, Tags};
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{SettingLimit, SettingsLayer};
use goodfetch_test_support::{
    CertifiedFakeCdp, CertifiedFakeCdpWs, OUTCOME_TARGET, TestEnv, capturing,
};
use rstest::rstest;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::watch;

use super::life::{Ending, PageLife};
use super::{EngineWork, Opener, ResolvedSource, Sessions, held_browser, set_outside_code};
use crate::access_mode::{AccessMode, SessionIdentityPlan};
use crate::approvals::Approvals;
use crate::browser_run::BrowserRun;
use crate::cdp::borrowed::CdpUrl;
use crate::cdp::launch::Launcher;
use crate::dialogs::Dialogs;
use crate::interception::{HeldBrowser, Interception};
use crate::page_value::{
    Admission, DocumentJudgment, DocumentResponse, HeldPlace, LeaseCheck, LeaseEnded, Navigation,
    NavigationGate, PageValue, Permit, ProgramPages, Sending,
};

/// A `standard` Session's plan, which no setting chose.
const STANDARD: SessionIdentityPlan = SessionIdentityPlan {
    mode: AccessMode::Standard,
    layer: SettingsLayer::Default,
    profile: None,
    signing: None,
};

/// Opens a Run's default Session and stops the Run while the open waits
/// for its record.
const STOPPED_OPEN: Operation = Operation {
    name: "test.stopped_open",
    description: "Stops a Run while its default Session opens.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
};

const CANCELLED_BORROWED_OPEN: Operation = Operation {
    name: "test.cancelled_borrowed_open",
    description: "Cancels open_held while record() is pending on a borrowed cdp_url and verifies a second Run can borrow it immediately.",
    ..STOPPED_OPEN
};

/// Ends a page past its memory cap and confirms its close, as the page's
/// watch does when its target's end arrives first.
const ENDED_PAST_CAP: Operation = Operation {
    name: "test.ended_past_cap",
    description: "Ends a page past its memory cap and reads it after.",
    ..STOPPED_OPEN
};

/// Opens a Session as its opener says and ends it.
const SESSION_ENDED: Operation = Operation {
    name: "test.session_ended",
    description: "Opens a Session and ends it, counting the commits its end made.",
    ..STOPPED_OPEN
};

/// Opens the Run's default Session and panics in a task of its owner.
const SESSION_PANICKED: Operation = Operation {
    name: "test.session_panicked",
    description: "Panics in a task of a Session's owner and calls the Session after.",
    ..STOPPED_OPEN
};

/// Panics in a task of the owner of a Session's browser.
const BROWSER_PANICKED: Operation = Operation {
    name: "test.browser_panicked",
    description: "Panics in a task of a browser's owner and reads what its Session and its pages meet.",
    ..STOPPED_OPEN
};

/// Starts a Run with a browser message reader task and a subscription reader
/// task that ends only when its subscription ends, then panics the reader task.
const READER_TASK_PANICKED: Operation = Operation {
    name: "test.reader_task_panicked",
    description: "Panics a Run's browser reader task while a subscription reader waits.",
    ..STOPPED_OPEN
};

/// Opens a page of a Session and replaces its request part.
const REQUEST_REPLACED: Operation = Operation {
    name: "test.request_replaced",
    description: "Opens a page, replaces its request part and calls each of its IDs after.",
    ..STOPPED_OPEN
};

/// Opens a page against a slow scripted browser under `timeout.navigation`.
const PAGE_OPEN_BOUNDED: Operation = Operation {
    name: "test.page_open_bounded",
    description: "Opens a page against a scripted browser whose commands each stay under `timeout.navigation`.",
    ..STOPPED_OPEN
};

/// Refuses an unsupported `session.page_check` pattern at Session open before
/// claiming a borrowed browser, advancing Session positions, or writing run
/// state, so a subsequent valid Session open succeeds cleanly.
const UNSUPPORTED_PAGE_CHECK_OPEN: Operation = Operation {
    name: "test.unsupported_page_check_open",
    description: "Refuses unsupported session.page_check at Session open without leaking claims or rows.",
    ..STOPPED_OPEN
};

const POOLED_SOURCE_ORIGIN: Operation = Operation {
    name: "test.pooled_source_origin",
    description: "Checks named_source preserves PooledSourceOrigin layer and for_model flags.",
    ..STOPPED_OPEN
};

const TEARDOWN_FLUSHES_LATE_FAILED: Operation = Operation {
    name: "test.teardown_flushes_late_failed",
    description: "Verifies page teardown flushes pending late witnessed Failed provenance without manual flush and prevents post-prune 2nd Ordinary emission.",
    ..STOPPED_OPEN
};

const RUN_STOP_FLUSHES_OPEN_PAGE_PROVENANCE: Operation = Operation {
    name: "test.run_stop_flushes_open_page_provenance",
    description: "Verifies run.stop() teardown flushes pending deferred ordinary and witnessed-failed provenance for open pages.",
    ..STOPPED_OPEN
};

const REOPEN_FAILED_ENFORCED: Operation = Operation {
    name: "test.reopen_failed_enforced",
    description: "Verifies reopen_failed refuses get/add/clear_cookies, reimport_source, and save_identity without launching open.seat.",
    ..STOPPED_OPEN
};

const PROFILE_DIRECTORY_REOPEN: Operation = Operation {
    name: "test.profile_directory_reopen",
    description: "Verifies profile_directory Sessions round-trip their descriptor and locale on reopen and fail closed when missing, locked, legacy, or setting-locked.",
    ..STOPPED_OPEN
};

const SOURCE_IDENTITY_AND_BORROWED_EGRESS_REOPEN: Operation = Operation {
    name: "test.source_identity_and_borrowed_egress_reopen",
    description: "Verifies SavedIdentity/InstalledBrowser locale/timezone/user_agent and Borrowed no_local_address_on survive reopen.",
    ..STOPPED_OPEN
};

const SAVED_IDENTITY_REOPEN_BINDINGS: Operation = Operation {
    name: "test.saved_identity_reopen_bindings",
    description: "Verifies run.resume enforces Saved identity access_mode and proxy_binding, scopes sticky tokens to matching providers, and preserves browser_family.",
    ..STOPPED_OPEN
};

const BORROWED_BROWSER_REOPEN_CONFLICT: Operation = Operation {
    name: "test.borrowed_browser_reopen_conflict",
    description: "Verifies reopened Borrowed Sessions enforce borrowed_browsers ownership and acquire/release external_driver.",
    ..STOPPED_OPEN
};

const REIMPORT_SOURCE_OFF_ORIGIN_SURVIVES_RESUME: Operation = Operation {
    name: "test.reimport_source_off_origin_survives_resume",
    description: "Verifies reimport_source preserves off-origin localStorage and extra storage across open-page and zero-page Sessions and run.resume.",
    ..STOPPED_OPEN
};

const BORROWED_REOPEN_REJECT_EFFECT_JOURNAL: Operation = Operation {
    name: "test.borrowed_reopen_reject_effect_journal",
    description: "Verifies browser_borrowed rejection during reopen does not mark open Effects sent in SQLite.",
    ..STOPPED_OPEN
};

const BORROWED_HTTP_DISCOVERY_REOPEN_OPS: Operation = Operation {
    name: "test.borrowed_http_discovery_reopen_ops",
    description: "Verifies reopened HTTP-discovery cdp_url enforces borrowed_browsers on cookie/page ops without leaking seat or marking Effects sent on conflict.",
    ..STOPPED_OPEN
};

const BORROWED_HTTP_DISCOVERY_REOPEN_CONCURRENT_RACE: Operation = Operation {
    name: "test.borrowed_http_discovery_reopen_concurrent_race",
    description: "Verifies concurrent ops on a reopened HTTP-discovery cdp_url Session serialize claim/lockout without leaking borrowed_browsers, ExternalDriverGuard, or SQLite effects when Run 1 releases mid-flight.",
    ..STOPPED_OPEN
};

const REIMPORT_SOURCE_ADDITIVE_MERGE: Operation = Operation {
    name: "test.reimport_source_additive_merge",
    description: "Verifies reimport_source merges off-origin localStorage additively by key instead of wiping pre-existing keys.",
    ..STOPPED_OPEN
};

const STRICT_HTTP_REOPEN_PERSISTED_SESSION: Operation = Operation {
    name: "test.strict_http_reopen_persisted_session",
    description: "Verifies a persisted Session reopened under fetch.strict_http refuses browser operations without launching a browser while session.close still succeeds.",
    ..STOPPED_OPEN
};

const SEAT_AND_RECORD_CLEAN_RUN_STOP: Operation = Operation {
    name: "test.seat_and_record_clean_run_stop",
    description: "Verifies clean Run stop racing seat_and_record, record, and end_session maps RunStateError::Closed to call_cancelled and cleans up open.",
    ..STOPPED_OPEN
};

const WRITER_PANIC_STILL_UNAVAILABLE_AND_CLEANS_UP: Operation = Operation {
    name: "test.writer_panic_still_unavailable_and_cleans_up",
    description: "Verifies run-state writer panic keeps run_state_unavailable (even after Run owner cancellation) and seat_and_record still cleans up open.",
    ..STOPPED_OPEN
};

const HELD_PAGES_NEWEST: Operation = Operation {
    name: "test.held_pages_newest",
    description: "Verifies HeldPages::newest tracks insertion order across page-9 vs page-10, close, and end.",
    ..STOPPED_OPEN
};

const FOCUS_WINDOW_BORROWED: Operation = Operation {
    name: "test.focus_window_borrowed",
    description: "Verifies Sessions::focus_window succeeds on borrowed cdp_url under default headless=true, picks newest page, and enforces open.life.call.",
    ..STOPPED_OPEN
};

const FOCUS_WINDOW_VISIBILITY: Operation = Operation {
    name: "test.focus_window_visibility",
    description: "Verifies Sessions::focus_window enforces visibility gating for headless vs headful and display presence.",
    ..STOPPED_OPEN
};

const FOCUS_WINDOW_SETTINGS_GATE: Operation = Operation {
    name: "test.focus_window_settings_gate",
    description: "Verifies Sessions::focus_window enforces live_view.enabled and live_view.tier machine settings.",
    ..STOPPED_OPEN
};

const MODEL_SESSION_PROXY_ISOLATION: Operation = Operation {
    name: "test.model_session_proxy_isolation",
    description: "Verifies model Session proxy override refuses before CDP launch while inherited model Session and direct program override succeed.",
    ..STOPPED_OPEN
};

const POOL_SESSION_STATE_PERSISTS_ACROSS_RESUME: Operation = Operation {
    name: "test.pool_session_state_persists_across_resume",
    description: "Verifies pool Session cookies and storage are sealed in pool_session_state, restored on resume even if a state_file is removed, and deleted on retirement.",
    ..STOPPED_OPEN
};

const POOL_SESSION_RETIRE_CLEANS_ALL_PATHS: Operation = Operation {
    name: "test.pool_session_retire_cleans_all_paths",
    description: "Verifies Sessions::retire cleans pool_session_state across pre-reopen (before and after reach), crashed sessions, end_session_with(crashed), and concurrent open races.",
    ..STOPPED_OPEN
};

const POOL_SESSION_PRESERVES_IDENTITY_ACROSS_RESUME: Operation = Operation {
    name: "test.pool_session_preserves_identity_across_resume",
    description: "Verifies pool_session_state preserves InstalledBrowser locale/timezone/machine_binding and deleted SavedIdentity metadata across resume and enforces session_bound_to_machine.",
    ..STOPPED_OPEN
};

const PRE_REACH_RETIRED_LIVENESS_AND_BOUNDEDNESS: Operation = Operation {
    name: "test.pre_reach_retired_liveness_and_boundedness",
    description: "Verifies pre_reach_retired is live-gated, skips strict_http, stays empty on cookieless unreached retires, cleans up on unreached Run end, and scopes by RunInstance.",
    ..STOPPED_OPEN
};

const POOL_SESSION_WRITE_CANCEL_SAFETY: Operation = Operation {
    name: "test.pool_session_write_cancel_safety",
    description: "Verifies cancelling write_pool_session_state after queuing INSERT keeps has_persisted_row and pool_has_saved_state true so clear and retire delete the SQLite row.",
    ..STOPPED_OPEN
};

const POOL_SESSION_CANCEL_REVERT_AND_CONSENT_SCOPE: Operation = Operation {
    name: "test.pool_session_cancel_revert_and_consent_scope",
    description: "Verifies cancelled INSERT revert/identity-clear, unconfirmed consent scope non-mutation in persist_observed_pool_navigation, and persist_carried clearing last_visible_cookies.",
    ..STOPPED_OPEN
};

const POOL_SESSION_R4_REGRESSIONS: Operation = Operation {
    name: "test.pool_session_r4_regressions",
    description: "Verifies R4 B3a staging across pool persistence siblings, B3b clearing last_visible_cookies on cookie capture, B4a fallback reconciliation on last_durable=None, and N4b write_session_state cancel safety preserving SessionRecoveryReport.",
    ..STOPPED_OPEN
};

const POOL_SESSION_R6_B5_INITIAL_SEAL: Operation = Operation {
    name: "test.pool_session_r6_b5_initial_seal",
    description: "Verifies R6 B5: failed initial keys.seal leaves last_durable None and retries on next clean nav for HttpOnly cookies, matching localStorage, and InstalledBrowser metadata-only rows.",
    ..STOPPED_OPEN
};

/// The Run `run_id`, started for the test's own operation.
async fn started(run_id: &RunId, context: &CallContext) -> Result<RunParts, CallError> {
    started_under(run_id, context, None).await
}

/// The Run `run_id`, started for the test's own operation under
/// `settings`, its resolved settings, when given.
async fn started_under(
    run_id: &RunId,
    context: &CallContext,
    settings: Option<RunSettings>,
) -> Result<RunParts, CallError> {
    let started = context
        .runs()
        .start(Start {
            run_id: Some(run_id.clone()),
            tags: Tags::default(),
            kind: RunKind::Collie,
            needs: Product::Collie,
            inputs: BTreeMap::new(),
            ended_by: EndedBy::Driver,
            initialize: None,
            initialize_sealed: None,
            policy_version: None,
            weakened: Vec::new(),
            binding: None,
            clean_up_digest: None,
            checkpoint_interval: None,
            timeout: None,
            settings,
            detached: false,
        })
        .await
        .map_err(goodfetch_engine::run::start_error)?;
    let Started::New(run) = started else {
        panic!("the Run began before");
    };
    Ok(run)
}

/// The page crate's record of `run`, as a Session holds it.
fn browser_run(run: &RunParts, context: &CallContext) -> Arc<BrowserRun> {
    BrowserRun::of(run, context.engine())
}

/// Ends `run` as its driver, the test, does once it let it go: its end
/// closes what its owner holds, its Sessions with it (ADR 0145).
async fn let_go(run: &RunParts) {
    run.end.end(runs::Ending::Finished(Vec::new())).await;
}

/// A Sessions table of its own for the test's operation.
fn table() -> Sessions {
    Sessions::new(
        (Vec::new(), Launcher::Executable),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    )
}

/// A fresh Session source with no domain bounds or login audit entry.
fn fresh_source() -> ResolvedSource {
    ResolvedSource {
        opened: super::OpenedSource::Fresh,
        source_domains: None,
        login_audit: None,
        presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
        reimport_source: None,
        source_layer: None,
    }
}

/// `test.ended_past_cap`: starts the Run `run_id` and reaches it in a
/// Sessions table of its own, then ends one of its pages past its memory
/// cap, confirms the close and acts on its end, as the page's watch does
/// when its target's end comes before the closing call's answer. Answers
/// the code a call on the page raises after.
async fn ended_past_cap(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let run = started(&run_id, &context).await?;
    let sessions = table();
    let browser = browser_run(&run, &context);
    sessions.reach(&browser, &context).await?;
    let page_id = PageId("page-1".to_owned());
    let life = PageLife::new(page_id.clone(), None, watch::channel(0).1);
    let limit = SettingLimit {
        key: BROWSER_PAGE_MEMORY_CAP.name.to_owned(),
        value: json!(32 << 20),
        layer: SettingsLayer::Run,
        origin: None,
    };
    life.end(&Ending::MemoryExceeded {
        memory: 64 << 20,
        limit,
    })?;
    let confirmed = life.end(&Ending::Destroyed)?;

    sessions.page_ended(&browser, &life, confirmed).await;

    let raised = sessions
        .page(&page_id)
        .await
        .err()
        .map(|error| error.code());
    let_go(&run).await;
    Ok(json!({ "raised": raised }))
}

/// `test.stopped_open`: starts the Run `run_id`, reaches it in a Sessions
/// table of its own and opens its default Session, polled by hand until it
/// took its position and waits; then stops the Run and lets the table's
/// clean-up take the Run out before the open goes on. Answers whether the
/// open succeeded, and how many Sessions of the Run the table holds after.
async fn stopped_open(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let run = started(&run_id, &context).await?;
    let sessions = table();
    let browser = browser_run(&run, &context);
    sessions.reach(&browser, &context).await?;
    let positioned = || {
        sessions
            .index
            .entries()
            .runs
            .get(run.identity.id())
            .is_some_and(|runs| runs.last > 0)
    };
    let opened = {
        let emulation = super::SessionEmulation::default();
        let fresh = fresh_source();
        let mut open = std::pin::pin!(sessions.open_held(
            &browser,
            &fresh,
            (&STANDARD, &emulation),
            Opener::Default,
            &context
        ));
        loop {
            let polled = std::future::poll_fn(|waker| Poll::Ready(open.as_mut().poll(waker))).await;
            assert!(polled.is_pending(), "the open ended before the Run stopped");
            if positioned() {
                break;
            }
            tokio::task::yield_now().await;
        }
        let_go(&run).await;
        while sessions.index.has_run(run.identity.id()) {
            tokio::task::yield_now().await;
        }
        open.await
    };
    let left = sessions.index.sessions_of(run.identity.id()).len();
    Ok(json!({ "opened": opened.is_ok(), "left": left }))
}

/// `test.session_ended`: starts the Run `run_id`, reaches it in a
/// Sessions table of its own and opens a Session as `opener` says, the
/// Run's default one or one of its crawl's Session pool; then ends it as a
/// close or a retirement does. Answers how many commits of the Run's run
/// state its end made.
async fn session_ended(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let run = started(&run_id, &context).await?;
    let sessions = table();
    let browser = browser_run(&run, &context);
    sessions.reach(&browser, &context).await?;
    let opener = match params["opener"].as_str().unwrap() {
        "default" => Opener::Default,
        _ => Opener::Pool {
            id: goodfetch_protocol::page::SessionId("session-1".to_owned()),
            address_ordinal: None,
            proxy_kind: None,
            local_cdp: None,
        },
    };
    let position = sessions
        .open_held(
            &browser,
            &fresh_source(),
            (&STANDARD, &super::SessionEmulation::default()),
            opener,
            &context,
        )
        .await?;
    let session = super::session_id(run.identity.id(), position);
    let open = sessions.index.session(&session).unwrap();
    let commits = run.state.commits();
    let before = *commits.borrow();

    sessions.session_ended(&open, &session).await.unwrap();

    let made = *commits.borrow() - before;
    let_go(&run).await;
    Ok(json!({ "commits": made }))
}

/// `test.session_panicked`: starts the Run `run_id`, reaches it in a
/// Sessions table of its own and opens its default Session, then panics in
/// a task of the Session's owner and lets the engine close the Session.
/// Answers whether the table still names it, what a call reading its pages
/// raises after, and whether the Run is still live.
async fn session_panicked(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let run = started(&run_id, &context).await?;
    let sessions = table();
    let browser = browser_run(&run, &context);
    sessions.reach(&browser, &context).await?;
    let position = sessions
        .open_held(
            &browser,
            &fresh_source(),
            (&STANDARD, &super::SessionEmulation::default()),
            Opener::Default,
            &context,
        )
        .await?;
    let session = super::session_id(run.identity.id(), position);
    let open = sessions.index.session(&session).unwrap();

    open.owner
        .spawn(async { panic!("a bug in a task of the Session's owner") });
    drop(open);

    // Bounded, so a Session the panic leaves open fails the test, never hangs it.
    for _ in 0..10_000 {
        if sessions.index.session(&session).is_none() {
            break;
        }
        tokio::task::yield_now().await;
    }
    let named = sessions.index.session(&session).is_some();
    let raised = sessions.pages(&session, &context).await.err();
    let run_live = context.runs().live(run.identity.id().clone()).await.is_ok();
    let_go(&run).await;
    Ok(json!({
        "session": session.0,
        "named": named,
        "raised": raised.as_ref().map(CallError::code),
        "details": raised.as_ref().and_then(CallError::details),
        "run_live": run_live,
    }))
}

/// Longer than a browser treated as crashed takes to say so.
const CRASH_KNOWN_WITHIN: Duration = Duration::from_secs(10);

/// `test.browser_panicked`: starts the Run `run_id` with its browsers
/// shown in a window, reaches it in a Sessions table of its own backed by
/// [`CertifiedFakeCdp`], and seats its default Session in the Run's first
/// browser; then panics in a task of that browser's owner. Answers how the
/// browser ended, as its pages read it, whether the Session took its crash,
/// and whether the Run is still live.
async fn browser_panicked(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(settings)).await?;
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let sessions = Sessions::new(
        (Vec::new(), launcher),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    let browser = browser_run(&run, &context);
    sessions.reach(&browser, &context).await?;
    let emulation = super::SessionEmulation::default();
    let position = sessions
        .open_held(
            &browser,
            &fresh_source(),
            (&STANDARD, &emulation),
            Opener::Default,
            &context,
        )
        .await?;
    let open = sessions
        .index
        .session(&super::session_id(run.identity.id(), position))
        .unwrap();
    let panicked = async {
        open.seat.open().await?;
        let browser = open.seat.browser(1).unwrap();
        browser
            .tasks()
            .spawn(async { panic!("a bug in a task of the browser's owner") });
        let ended = tokio::time::timeout(CRASH_KNOWN_WITHIN, browser.ended())
            .await
            .ok();
        // Bounded, so a crash the Session never takes fails the test, never
        // hangs it.
        for _ in 0..10_000 {
            if open.seat.crash_count_of(1).initialized() {
                break;
            }
            tokio::task::yield_now().await;
        }
        Ok::<_, CallError>(json!({
            "ended": ended.map(|lost| format!("{lost:?}")),
            "crash_taken": open.seat.crash_count_of(1).initialized(),
            "run_live": context.runs().live(run.identity.id().clone()).await.is_ok(),
        }))
    }
    .await;
    // The Run's end closes a browser the panic left open.
    let_go(&run).await;
    fake.shutdown();
    panicked
}

/// `test.request_replaced`: starts the Run `run_id` with its browsers
/// shown in a window, reaches it in a Sessions table of its own backed by
/// [`CertifiedFakeCdp`], and opens a pool page of its default Session, keeping
/// a world and arming per-request state in it; then releases the page into
/// live Spare state via [`Sessions::release_pool_page`] and reuses it through
/// [`Sessions::open_page`] with `PageRole::Pool { reuse_spare: true }` under
/// the next request's navigation gate and lease check. Answers the page's ID
/// before and after, what a call on each meets, whether the two name one
/// browser's page, how many commands the browser read during release and
/// reuse, the browser-page and per-request state after release and reuse, and
/// the navigation gate and lease check each handle of the page carries.
async fn request_replaced(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let opening = Opening {
        run: Some(Product::Collie),
        settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
        ..Opening::default()
    };
    let (settings, _) = context.engine().settings().open(opening).await.unwrap();
    let run = started_under(&run_id, &context, Some(settings)).await?;
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let gate_calls = Arc::new(crate::sync::Mutex::new(0_usize));
    let lease_ended = Arc::new(crate::sync::Mutex::new(false));
    let handler_pages = Arc::new(SpareReusePages {
        opens: crate::sync::Mutex::new(0),
        gate_calls: Arc::clone(&gate_calls),
        lease_ended: Arc::clone(&lease_ended),
    });
    let sessions = Sessions::new(
        (Vec::new(), launcher),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        handler_pages,
    );
    let browser = browser_run(&run, &context);
    sessions.reach(&browser, &context).await?;
    let emulation = super::SessionEmulation::default();
    let position = sessions
        .open_held(
            &browser,
            &fresh_source(),
            (&STANDARD, &emulation),
            Opener::Default,
            &context,
        )
        .await?;
    let session = super::session_id(run.identity.id(), position);
    let replaced = async {
        let opened = sessions
            .open_page(
                &session,
                &Map::new(),
                &HeldPlace::default(),
                super::PageRole::Pool { reuse_spare: true },
                super::PageOpening::own(None),
                &context,
            )
            .await?;
        let first = sessions.page(&opened.page_id).await?;
        let first_lease = first.lease().is_some();
        // Browser-page state (world, hiding) survives release and reuse,
        // while per-request state (Consent prompt wall, Challenge gate,
        // recovery attempts, pending Wall ask, observed document timestamp)
        // resets on release into Spare state.
        let frame = first.driver.main_frame();
        assert_eq!(
            first
                .driver
                .worlds()
                .get_or_create_main_guard(frame, || async { Ok::<_, ()>(7) })
                .await,
            Ok((7, false))
        );
        first.owner.note_consent_detected(Some("loader-first"));
        let challenge_guard = first
            .owner
            .enter_challenge()
            .expect("challenge gate should be idle");
        assert_eq!(first.owner.record_recovery_attempt(3), Some(1));
        first.owner.put_wall_ask(crate::wall_state::WallAsk {
            domain: "example.test".to_owned(),
            kind: goodfetch_protocol::wall::WallKind::Paywall,
            url: "https://example.test/article".to_owned(),
        });
        first
            .owner
            .record_navigation_observation(&first.clock, Some("loader-first"));
        assert!(first.owner.observed_at(&first.clock).is_some());

        let before = fake.received().len();
        sessions
            .release_pool_page(
                &opened.page_id,
                crate::page_value::ReleaseOptions::default(),
            )
            .await;
        let earlier = sessions.page(&opened.page_id).await.err();
        let challenge_active_after_release = first.owner.is_challenge_active();
        drop(challenge_guard);
        let wall_pending_after_release = first.owner.has_pending_consent();
        let observed_cleared_on_release = first.owner.observed_at(&first.clock).is_none();

        let next = sessions
            .open_page(
                &session,
                &Map::new(),
                &HeldPlace::default(),
                super::PageRole::Pool { reuse_spare: true },
                super::PageOpening::own(None),
                &context,
            )
            .await?
            .page_id;
        let read = fake.received().len() - before;
        let now = sessions.page(&next).await;
        let same_page = now
            .as_ref()
            .is_ok_and(|now| now.driver.main_frame() == first.driver.main_frame());
        let kept_world = kept_guard_world(now.as_ref().ok(), frame).await;
        let kept_wall_pending = now
            .as_ref()
            .is_ok_and(|now| now.owner.has_pending_consent());
        let challenge_active_after_reuse = now
            .as_ref()
            .is_ok_and(|now| now.owner.is_challenge_active());
        let recovery_count_after_reuse = now
            .as_ref()
            .map_or(u32::MAX, |now| now.owner.recovery_attempts());
        let wall_ask_after_reuse = now
            .as_ref()
            .is_ok_and(|now| now.owner.take_wall_ask().is_some());
        let nav = Navigation {
            url: "https://example.test/next".to_owned(),
            method: "GET".to_owned(),
            kind: crate::page_value::NavigationKind::Document,
        };
        let first_value = first.driver.value();
        let first_handle_gate_admitted = match first_value.gate() {
            Some(gate) => gate.admit(&nav).await.is_ok(),
            None => false,
        };
        let next_value = now.as_ref().ok().map(|now| now.driver.value());
        let next_gate_admitted = match next_value.as_ref().and_then(|value| value.gate()) {
            Some(gate) => gate.admit(&nav).await.is_ok(),
            None => false,
        };
        let gate_calls_count = *gate_calls.lock();
        *lease_ended.lock() = true;
        let ended = |lease: Option<Arc<dyn LeaseCheck>>| lease.map(|lease| lease.check().is_err());
        Ok::<_, CallError>(json!({
            "first": opened.page_id,
            "next": next,
            "earlier_raises": earlier.as_ref().map(CallError::code),
            "earlier_names": earlier.as_ref().and_then(CallError::details),
            "next_found": now.is_ok(),
            "same_page": same_page,
            "commands": read,
            "kept_world": kept_world,
            "kept_wall_pending": kept_wall_pending,
            "wall_pending_after_release": wall_pending_after_release,
            "challenge_active_after_release": challenge_active_after_release,
            "challenge_active_after_reuse": challenge_active_after_reuse,
            "recovery_count_after_reuse": recovery_count_after_reuse,
            "wall_ask_after_reuse": wall_ask_after_reuse,
            "observed_cleared_on_release": observed_cleared_on_release,
            "first_lease": first_lease,
            "first_handle_lease_ended": ended(first.lease()),
            "next_lease_ended": now.ok().and_then(|now| ended(now.lease())),
            "first_handle_gate_admitted": first_handle_gate_admitted,
            "next_gate_admitted": next_gate_admitted,
            "gate_calls": gate_calls_count,
        }))
    }
    .await;
    let_go(&run).await;
    fake.shutdown();
    replaced
}

/// [`HandlerPages`] seam for `test.request_replaced`: gives the first pool
/// open an empty [`PageValue`], and the Spare reuse open a [`PageValue`]
/// carrying [`Admits`] and [`ToggleLease`].
struct SpareReusePages {
    opens: crate::sync::Mutex<usize>,
    gate_calls: Arc<crate::sync::Mutex<usize>>,
    lease_ended: Arc<crate::sync::Mutex<bool>>,
}

impl crate::page_value::HandlerPages for SpareReusePages {
    fn value(
        &self,
        _run: &RunId,
        _session: &goodfetch_protocol::page::SessionId,
        _opening: super::PageOpening<'_>,
    ) -> PageValue {
        let mut opens = self.opens.lock();
        let n = *opens;
        *opens += 1;
        if n == 0 {
            PageValue::empty()
        } else {
            PageValue::new(
                Admits {
                    calls: Arc::clone(&self.gate_calls),
                },
                ToggleLease {
                    ended: Arc::clone(&self.lease_ended),
                },
            )
        }
    }

    fn observer(
        &self,
        _run: &RunId,
        _session: &goodfetch_protocol::page::SessionId,
        _opening: super::PageOpening<'_>,
    ) -> Option<crate::page_value::Observer> {
        None
    }
}

/// A navigation gate that counts and admits every request, the next request's
/// in `test.request_replaced`.
#[derive(Debug)]
struct Admits {
    calls: Arc<crate::sync::Mutex<usize>>,
}

impl NavigationGate for Admits {
    fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
        *self.calls.lock() += 1;
        Box::pin(async { Ok(Permit::unlimited()) })
    }

    fn sending<'a>(&'a self, _url: &'a str) -> Sending<'a> {
        Box::pin(async {})
    }

    fn judge_document<'a>(&'a self, _response: &'a DocumentResponse<'a>) -> DocumentJudgment<'a> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn reads_document_body(&self) -> bool {
        false
    }
}

/// A toggleable lease check for `test.request_replaced`: holds while the
/// Spare page is acquired, then transitions to ended so both the earlier and
/// reused handles prove they share the next request's lease check.
#[derive(Debug)]
struct ToggleLease {
    ended: Arc<crate::sync::Mutex<bool>>,
}

impl LeaseCheck for ToggleLease {
    fn check(&self) -> Result<(), LeaseEnded> {
        if *self.ended.lock() {
            Err(LeaseEnded::Lost)
        } else {
            Ok(())
        }
    }

    fn withheld(&self, _ended: LeaseEnded, method: &str) -> CallError {
        crate::errors::page_closed(&PageId(method.to_owned()))
    }
}

/// The engine's operations, the page crate's and the test's.
fn engine() -> Engine {
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(crate::contribution(Vec::new()))
        .with(
            Contribution::new("test")
                .with_handler(Handler::new(&STOPPED_OPEN, stopped_open))
                .with_handler(Handler::new(&ENDED_PAST_CAP, ended_past_cap))
                .with_handler(Handler::new(&SESSION_ENDED, session_ended))
                .with_handler(Handler::new(&SESSION_PANICKED, session_panicked))
                .with_handler(Handler::new(&BROWSER_PANICKED, browser_panicked))
                .with_handler(Handler::new(&READER_TASK_PANICKED, reader_task_panicked))
                .with_handler(Handler::new(&REQUEST_REPLACED, request_replaced))
                .with_handler(Handler::new(&PAGE_OPEN_BOUNDED, page_open_bounded))
                .with_handler(Handler::new(
                    &UNSUPPORTED_PAGE_CHECK_OPEN,
                    unsupported_page_check_open,
                ))
                .with_handler(Handler::new(&POOLED_SOURCE_ORIGIN, pooled_source_origin))
                .with_handler(Handler::new(
                    &CANCELLED_BORROWED_OPEN,
                    cancelled_borrowed_open,
                ))
                .with_handler(Handler::new(
                    &TEARDOWN_FLUSHES_LATE_FAILED,
                    teardown_flushes_late_failed,
                ))
                .with_handler(Handler::new(
                    &RUN_STOP_FLUSHES_OPEN_PAGE_PROVENANCE,
                    run_stop_flushes_open_page_provenance,
                ))
                .with_handler(Handler::new(
                    &REOPEN_FAILED_ENFORCED,
                    reopen_failed_enforced,
                ))
                .with_handler(Handler::new(
                    &PROFILE_DIRECTORY_REOPEN,
                    profile_directory_reopen,
                ))
                .with_handler(Handler::new(
                    &SOURCE_IDENTITY_AND_BORROWED_EGRESS_REOPEN,
                    source_identity_and_borrowed_egress_reopen,
                ))
                .with_handler(Handler::new(
                    &SAVED_IDENTITY_REOPEN_BINDINGS,
                    saved_identity_reopen_bindings,
                ))
                .with_handler(Handler::new(
                    &BORROWED_BROWSER_REOPEN_CONFLICT,
                    borrowed_browser_reopen_conflict,
                ))
                .with_handler(Handler::new(
                    &REIMPORT_SOURCE_OFF_ORIGIN_SURVIVES_RESUME,
                    reimport_source_off_origin_survives_resume,
                ))
                .with_handler(Handler::new(
                    &BORROWED_REOPEN_REJECT_EFFECT_JOURNAL,
                    borrowed_reopen_reject_effect_journal,
                ))
                .with_handler(Handler::new(
                    &BORROWED_HTTP_DISCOVERY_REOPEN_OPS,
                    borrowed_http_discovery_reopen_ops,
                ))
                .with_handler(Handler::new(
                    &BORROWED_HTTP_DISCOVERY_REOPEN_CONCURRENT_RACE,
                    borrowed_http_discovery_reopen_concurrent_race,
                ))
                .with_handler(Handler::new(
                    &REIMPORT_SOURCE_ADDITIVE_MERGE,
                    reimport_source_additive_merge,
                ))
                .with_handler(Handler::new(
                    &CHARSET_REFETCHER_CANCEL_AND_REFUSALS,
                    charset_refetcher_cancel_and_refusals,
                ))
                .with_handler(Handler::new(
                    &SEAT_AND_RECORD_CLEAN_RUN_STOP,
                    seat_and_record_clean_run_stop,
                ))
                .with_handler(Handler::new(
                    &WRITER_PANIC_STILL_UNAVAILABLE_AND_CLEANS_UP,
                    writer_panic_still_unavailable_and_cleans_up,
                ))
                .with_handler(Handler::new(&HELD_PAGES_NEWEST, held_pages_newest))
                .with_handler(Handler::new(&FOCUS_WINDOW_BORROWED, focus_window_borrowed))
                .with_handler(Handler::new(
                    &FOCUS_WINDOW_VISIBILITY,
                    focus_window_visibility,
                ))
                .with_handler(Handler::new(
                    &FOCUS_WINDOW_SETTINGS_GATE,
                    focus_window_settings_gate,
                ))
                .with_handler(Handler::new(
                    &MODEL_SESSION_PROXY_ISOLATION,
                    model_session_proxy_isolation,
                ))
                .with_handler(Handler::new(
                    &POOL_SESSION_STATE_PERSISTS_ACROSS_RESUME,
                    pool_session_state_persists_across_resume,
                ))
                .with_handler(Handler::new(
                    &POOL_SESSION_RETIRE_CLEANS_ALL_PATHS,
                    pool_session_retire_cleans_all_paths,
                ))
                .with_handler(Handler::new(
                    &POOL_SESSION_PRESERVES_IDENTITY_ACROSS_RESUME,
                    pool_session_preserves_identity_across_resume,
                ))
                .with_handler(Handler::new(
                    &PRE_REACH_RETIRED_LIVENESS_AND_BOUNDEDNESS,
                    pre_reach_retired_liveness_and_boundedness,
                ))
                .with_handler(Handler::new(
                    &POOL_SESSION_WRITE_CANCEL_SAFETY,
                    pool_session_write_cancel_safety,
                ))
                .with_handler(Handler::new(
                    &POOL_SESSION_CANCEL_REVERT_AND_CONSENT_SCOPE,
                    pool_session_cancel_revert_and_consent_scope,
                ))
                .with_handler(Handler::new(
                    &POOL_SESSION_R4_REGRESSIONS,
                    pool_session_r4_regressions,
                ))
                .with_handler(Handler::new(
                    &POOL_SESSION_R6_B5_INITIAL_SEAL,
                    pool_session_r6_b5_initial_seal,
                )),
        );
    Engine::new(identity, &composition).unwrap()
}

fn dependencies(env: &TestEnv, paused: bool) -> Dependencies {
    dependencies_with_env(env, paused, BTreeMap::new())
}

fn dependencies_with_env(
    env: &TestEnv,
    paused: bool,
    environment: BTreeMap<OsString, OsString>,
) -> Dependencies {
    Dependencies {
        environment,
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(env.home().to_owned()),
        clock: if paused {
            Clock::paused(env.start_time())
        } else {
            Clock::system()
        },
        entropy: Entropy::seeded(env.seed()),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    }
}

/// Runs the engine while a Client says `hello`, then calls `method` with
/// `params`, and answers the call's reply.
fn call(env: &TestEnv, method: &str, params: Value) -> Value {
    let [answer] = calls(env, [(method, params)]);
    answer
}

/// Like [`call`], but runs on the live system clock and unpaused runtime for
/// tests that connect to a loopback [`CertifiedFakeCdp`] WebSocket server.
fn call_live(env: &TestEnv, method: &str, params: Value) -> Value {
    let [answer] = calls_on(env, [(method, params)], false);
    answer
}

/// Like [`call_live`], with explicit engine environment variables (e.g.
/// `DISPLAY` for Linux display-presence checks).
fn call_live_with_env(
    env: &TestEnv,
    environment: BTreeMap<OsString, OsString>,
    method: &str,
    params: Value,
) -> Value {
    let [answer] = calls_on_with_env(env, [(method, params)], false, environment);
    answer
}

/// Connects over `dialer`, completes `hello` (with optional Connection
/// `settings`), sends each call of `sent` in turn, and returns their replies
/// in the same order.
async fn send_calls<const N: usize>(
    dialer: transport::InMemoryDialer,
    version: &str,
    hello_settings: Option<&Value>,
    sent: [(&str, Value); N],
) -> [Value; N] {
    let (reader, mut writer) = dialer.connect().await.unwrap().split();
    let mut lines = BufReader::new(reader).lines();
    let mut reply = async |id: i64, method: &str, params: Value| {
        let mut line = serde_json::to_vec(
            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
        )
        .unwrap();
        line.push(b'\n');
        writer.write_all(&line).await.unwrap();
        loop {
            let line = lines.next_line().await.unwrap().unwrap();
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == json!(id) {
                return message;
            }
        }
    };
    let mut hello_params = json!({
        "protocol_version": "0.1",
        "surface": "rust",
        "needs": "collie",
        "product_version": version,
    });
    if let Some(settings) = hello_settings {
        hello_params["settings"] = settings.clone();
    }
    let hello = reply(0, "hello", hello_params).await;
    assert_eq!(hello["result"]["product"], "collie");
    let mut answers = Vec::with_capacity(N);
    for (id, (method, params)) in (1_i64..).zip(sent) {
        answers.push(reply(id, method, params).await);
    }
    drop(reply);
    writer.shutdown().await.unwrap();
    <[Value; N]>::try_from(answers).unwrap()
}

/// Runs the engine while a Client says `hello`, then makes each call of
/// `sent` in turn, and answers their replies in the same order.
fn calls<const N: usize>(env: &TestEnv, sent: [(&str, Value); N]) -> [Value; N] {
    calls_on(env, sent, true)
}

fn calls_on<const N: usize>(env: &TestEnv, sent: [(&str, Value); N], paused: bool) -> [Value; N] {
    calls_on_with_env(env, sent, paused, BTreeMap::new())
}

fn calls_on_with_env<const N: usize>(
    env: &TestEnv,
    sent: [(&str, Value); N],
    paused: bool,
    environment: BTreeMap<OsString, OsString>,
) -> [Value; N] {
    let engine = engine();
    let rt = if paused {
        goodfetch_test_support::runtime()
    } else {
        goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .expect("invariant: runtime starts")
    };
    rt.block_on(async {
        let deps = dependencies_with_env(env, paused, environment);
        let (network, dialer) = transport::in_memory();
        let (served, answers) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            send_calls(dialer, "1.4.0", None, sent)
        );
        served.unwrap();
        answers
    })
}

/// A Run stopped while its default Session waits for its record in run
/// state leaves no Session of it in the table: the open, which took its
/// position before the Run stopped, finds the Run gone under the table's
/// lock and raises `run_not_found` instead of putting the Session in.
/// Covers: `story:5-60`
#[test]
fn a_default_session_whose_run_stops_while_it_opens_is_never_left_in_the_table() {
    let env = TestEnv::new();

    let reply = call(
        &env,
        "test.stopped_open",
        json!({ "run_id": "stopped-open" }),
    );

    assert_eq!(reply["result"], json!({ "opened": false, "left": 0 }));
}

/// A page the Resource governor ended past its memory cap, whose close is
/// confirmed, leaves the open pages straight for the ended ones its later
/// calls read, under one lock: a call on it raises `page_memory_exceeded`
/// again, never `closed`.
/// Covers: `story:3-59`
#[test]
fn a_page_ended_past_its_memory_cap_answers_page_memory_exceeded_once_its_close_is_confirmed() {
    let env = TestEnv::new();

    let reply = call(
        &env,
        "test.ended_past_cap",
        json!({ "run_id": "ended-past-cap" }),
    );

    assert_eq!(reply["result"], json!({ "raised": "page_memory_exceeded" }));
}

/// A Session's own source meets the rule `session.source` meets in every
/// layer (ADR 0056): a domain below its registrable domain is refused
/// where the Session opens, before anything is reached, with
/// `setting_invalid` naming the registrable domain to give instead.
/// Covers: `story:5-62`
#[test]
fn a_sessions_own_source_with_a_domain_below_its_registrable_domain_is_setting_invalid() {
    let env = TestEnv::new();

    let [started, opened] = calls(
        &env,
        [
            ("run.start", json!({ "run_id": "not-registrable" })),
            (
                "run.new_session",
                json!({
                    "run_id": "not-registrable",
                    "source": {
                        "kind": "cdp_url",
                        "url": "http://127.0.0.1:9222",
                        "domains": ["www.example.com"],
                    },
                }),
            ),
        ],
    );

    assert_eq!(started["error"], Value::Null, "{started}");
    assert_eq!(
        opened["error"]["data"],
        json!({
            "code": "setting_invalid",
            "retryable": false,
            "key": "session.source",
            "layer": "run",
            "reason": "`www.example.com` in `domains` is no registrable domain, whose is `example.com`",
            "fix": "Give `example.com` in `domains`",
        }),
        "{opened}"
    );
}

/// Interception alone holds a Session no egress relay is under, Borrowed
/// or launched, a launched one's unresolved names judged by whether a
/// proxy resolves them; a relayed Session gains no lookup of its own, its
/// relay checking each connection's address (#2435).
#[test]
fn interception_alone_holds_every_session_no_relay_is_under_and_never_a_relayed_one() {
    let cdp_url = CdpUrl {
        url: "ws://127.0.0.1:9222/devtools/browser/test".to_owned(),
        headers: BTreeMap::new(),
        origin: CdpUrlOrigin {
            layer: SettingsLayer::Run,
            acting_for_model: false,
        },
        exclusive: false,
    };
    let held = |borrowed, relayed, proxied| match held_browser(borrowed, relayed, proxied) {
        None => "relayed",
        Some(HeldBrowser::Borrowed(_)) => "borrowed",
        Some(HeldBrowser::Launched { proxied: false }) => "launched",
        Some(HeldBrowser::Launched { proxied: true }) => "launched behind a proxy",
    };

    let held_by = [
        held(None, true, false),
        held(None, true, true),
        held(None, false, false),
        held(None, false, true),
        held(Some(&cdp_url), false, false),
    ];

    assert_eq!(
        held_by,
        [
            "relayed",
            "relayed",
            "launched",
            "launched behind a proxy",
            "borrowed",
        ]
    );
}

/// A Session the Run's run file records, its default one, ends in a
/// commit of the run file, which records it closed; a Session of the
/// crawl's Session pool, which the run file never records, ends in none:
/// at `batch`, retiring one is no barrier that commits the open batch
/// (#2168).
#[rstest]
#[case::the_runs_default_session("default", 1)]
#[case::a_session_of_its_crawls_pool("pool", 0)]
fn only_a_session_the_run_file_records_commits_its_end(#[case] opener: &str, #[case] commits: u64) {
    let env = TestEnv::new();

    let reply = call(
        &env,
        "test.session_ended",
        json!({ "run_id": "session-ended", "opener": opener }),
    );

    assert_eq!(reply["result"], json!({ "commits": commits }), "{reply}");
}

/// A panic in a task of a Session's owner closes that Session alone: the
/// engine takes it out of the table, a later call on it raises
/// `engine_panicked` naming it, never `closed`, and its Run goes on
/// (ADR 0148, #3263).
#[test]
fn a_panic_in_a_sessions_task_closes_the_session_alone_and_its_calls_raise_engine_panicked() {
    let env = TestEnv::new();

    let reply = call(
        &env,
        "test.session_panicked",
        json!({ "run_id": "session-panicked" }),
    );

    let result = &reply["result"];
    assert_eq!(result["named"], json!(false), "{reply}");
    assert_eq!(result["raised"], json!("engine_panicked"), "{reply}");
    assert_eq!(result["details"]["ended"], json!("session"), "{reply}");
    assert_eq!(result["details"]["id"], result["session"], "{reply}");
    assert_eq!(result["run_live"], json!(true), "{reply}");
}

/// A panic in a task of a browser's owner is that browser's crash: the
/// browser's connection ends as a crash's, which its pages read as one and
/// raise `page_crashed` for, the Session seated in it takes the crash, the
/// Run trace records `engine_panicked` with `ended=browser`, and the Run
/// goes on (ADR 0148, #3265).
#[test]
fn a_panic_in_a_browsers_task_is_its_crash_and_its_run_goes_on() {
    let env = TestEnv::new();
    let (subscriber, captured) = capturing(&[(OUTCOME_TARGET, tracing::Level::TRACE)]);

    let reply = tracing::subscriber::with_default(subscriber, || {
        call_live(
            &env,
            "test.browser_panicked",
            json!({ "run_id": "browser-panicked" }),
        )
    });

    let result = &reply["result"];
    assert_eq!(result["ended"], json!("BrowserCrashed(None)"), "{reply}");
    assert_eq!(result["crash_taken"], json!(true), "{reply}");
    assert_eq!(result["run_live"], json!(true), "{reply}");
    let written = String::from_utf8(captured.written()).unwrap();
    let recorded: Vec<_> = written
        .lines()
        .filter(|line| line.contains("engine_panicked"))
        .collect();
    assert_eq!(recorded.len(), 1, "{written}");
    let ended = recorded[0].split("ended=").nth(1).unwrap_or_default();
    assert!(
        ended.trim_start_matches('"').starts_with("browser"),
        "{written}"
    );
}

/// A Page released into live Spare state and reused for its next request gets
/// a fresh Page ID naming the same browser page, raises `closed` on its
/// earlier ID, sends zero extra CDP commands under live Spare mode, keeps its
/// browser-page part (worlds and hiding), clears per-request state (Consent
/// prompt walls, Challenge gate, recovery count, Wall ask, observed document
/// time), and shares the next request's Lease check and Navigation gate across
/// handles (ADR 0143, ADR 0146; #2277, #5127).
#[test]
fn a_page_whose_request_part_is_replaced_answers_its_new_id_alone() {
    let env = TestEnv::new();

    let reply = call_live(
        &env,
        "test.request_replaced",
        json!({ "run_id": "request-replaced" }),
    );

    let result = &reply["result"];
    assert_ne!(result["next"], result["first"], "{reply}");
    assert_eq!(result["earlier_raises"], json!("closed"), "{reply}");
    assert_eq!(
        result["earlier_names"]["page_id"], result["first"],
        "{reply}"
    );
    assert_eq!(result["next_found"], json!(true), "{reply}");
    assert_eq!(result["same_page"], json!(true), "{reply}");
    assert_eq!(result["commands"], json!(0), "{reply}");
    // Browser-page state (worlds) is preserved across Spare reuse.
    assert_eq!(result["kept_world"], json!(7), "{reply}");
    // Per-request state is cleared on release into Spare state and stays clean
    // on reuse.
    assert_eq!(
        result["wall_pending_after_release"],
        json!(false),
        "{reply}"
    );
    assert_eq!(result["kept_wall_pending"], json!(false), "{reply}");
    assert_eq!(
        result["challenge_active_after_release"],
        json!(false),
        "{reply}"
    );
    assert_eq!(
        result["challenge_active_after_reuse"],
        json!(false),
        "{reply}"
    );
    assert_eq!(result["recovery_count_after_reuse"], json!(0), "{reply}");
    assert_eq!(result["wall_ask_after_reuse"], json!(false), "{reply}");
    assert_eq!(
        result["observed_cleared_on_release"],
        json!(true),
        "{reply}"
    );
    // Both handles share the next request's Lease check and Navigation gate.
    assert_eq!(result["first_lease"], json!(false), "{reply}");
    assert_eq!(result["first_handle_lease_ended"], json!(true), "{reply}");
    assert_eq!(result["next_lease_ended"], json!(true), "{reply}");
    assert_eq!(result["first_handle_gate_admitted"], json!(true), "{reply}");
    assert_eq!(result["next_gate_admitted"], json!(true), "{reply}");
    assert_eq!(result["gate_calls"], json!(2), "{reply}");
}

/// A setting a program's own code sets at no scope is refused at a
/// Session's or a page's opening with the place that does set it, never
/// the Run, which refuses it too (ADR 0083): only configuration sets
/// `proxy.providers`, only an Operator policy `stealth.allowed_builds`,
/// only the project file `timeout.connect`; one some scope sets is left to that scope's own advice.
#[rstest]
#[case::configuration_alone(
    "proxy.providers",
    Some("set it in configuration or an Operator policy, which alone set it")
)]
#[case::an_operator_policy_alone("stealth.allowed_builds", Some("set it in an Operator policy"))]
#[case::the_project_file_alone(
    "timeout.connect",
    Some("set it in the project file, which `connect()` and the CLI read before they connect")
)]
#[case::one_a_session_sets("browser.access_mode", None)]
#[case::one_a_run_sets("timeout.navigation", None)]
fn a_setting_no_scope_sets_is_refused_with_where_it_is_set(
    #[case] key: &str,
    #[case] fix: Option<&str>,
) {
    assert_eq!(set_outside_code(key), fix);
}

/// An `AsyncRead` that panics once triggered, standing for a bug in the
/// browser's message reader.
struct PanickingPipe {
    trigger: tokio::sync::oneshot::Receiver<()>,
}

impl tokio::io::AsyncRead for PanickingPipe {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        _buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match std::pin::Pin::new(&mut self.trigger).poll(context) {
            Poll::Ready(_) => panic!("browser reader bug"),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// `test.reader_task_panicked`: starts the Run `run_id`, starts a CDP message
/// reader task and a subscription reader task (which ends only when its
/// subscription ends and keeps a `Connection` handle alive) on the Run,
/// panics the reader task, and waits for the Run's end within a deadline.
async fn reader_task_panicked(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let run = started_under(&run_id, &context, None).await?;
    let (trigger, triggered) = tokio::sync::oneshot::channel();
    let (connection, driver) = goodfetch_cdp::Connection::new(
        PanickingPipe { trigger: triggered },
        tokio::io::sink(),
        run.identity.metrics().counted_work().clone(),
        None,
    );
    let mut events = connection.subscribe(None);
    // A reader that ends only when its subscription ends, keeping a handle to
    // the connection alive (like `service_workers::follow`).
    run.identity.spawn(async move {
        let _keep_connection = connection;
        while events.next().await.is_some() {}
    });
    run.identity.spawn(async move {
        let _ = driver.run().await;
    });
    tokio::task::yield_now().await;
    let _ = trigger.send(());
    let deadline = Duration::from_secs(5);
    let finished = tokio::time::timeout(deadline, context.runs().ended(run_id.clone())).await;
    Ok(match finished {
        Ok(Ok(report)) => json!({
            "completed_within_deadline": true,
            "lifecycle": report.lifecycle,
            "error_code": report.error.as_ref().map(|e| e.code.as_str()),
            "error_ended": report.error.as_ref().and_then(|e| e.details.get("ended")),
        }),
        Ok(Err(error)) => json!({
            "completed_within_deadline": true,
            "run_error": error.to_string(),
        }),
        Err(_) => json!({
            "completed_within_deadline": false,
        }),
    })
}

/// A Run whose browser's reader task panics ends `failed` within the test's
/// deadline, even while another task of the Run waits only for its
/// subscription to end (ADR 0148, #2429).
#[test]
fn a_run_whose_browser_reader_task_panics_ends_failed_within_the_deadline() {
    let env = TestEnv::new();

    let reply = call(
        &env,
        "test.reader_task_panicked",
        json!({ "run_id": "reader-panicked" }),
    );

    assert_eq!(
        reply["result"],
        json!({
            "completed_within_deadline": true,
            "lifecycle": "failed",
            "error_code": "engine_panicked",
            "error_ended": "run",
        }),
        "{reply}"
    );
}

/// Reads the guard world currently cached on `page` without creating one.
async fn kept_guard_world(page: Option<&super::OpenPage>, frame: &str) -> Option<i64> {
    let page = page?;
    page.driver
        .worlds()
        .get_or_create_main_guard(frame, || async { Err(()) })
        .await
        .ok()
        .map(|(context, _)| context)
}

/// Exclusive borrowed browser source used to verify failed opens leak no claim.
fn exclusive_borrowed_source() -> ResolvedSource {
    ResolvedSource {
        opened: super::OpenedSource::Borrowed(super::BorrowedTarget {
            cdp_url: CdpUrl {
                url: "ws://127.0.0.1:9222/devtools/browser/test".to_owned(),
                headers: BTreeMap::new(),
                origin: CdpUrlOrigin {
                    layer: SettingsLayer::Run,
                    acting_for_model: false,
                },
                exclusive: true,
            },
            running_browser_key: None,
            source_kind: "cdp_url",
        }),
        source_domains: None,
        login_audit: None,
        presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
        reimport_source: None,
        source_layer: Some(SettingsLayer::Run),
    }
}

fn page_check_settings(page_check: &Value) -> Map<String, Value> {
    serde_json::from_value(json!({ "session": { "page_check": page_check } })).unwrap()
}

/// `test.unsupported_page_check_open`: opens Sessions with unsupported
/// `session.page_check` patterns through both `open_held_with_settings` (on an
/// exclusive borrowed browser) and `new_session`, verifying `pattern_unsupported`
/// is returned before claiming the borrowed browser, advancing Session
/// positions, or launching a browser so subsequent valid opens succeed cleanly.
async fn unsupported_page_check_open(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(settings)).await?;
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let sessions = Sessions::new(
        (Vec::new(), launcher),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    let browser = browser_run(&run, &context);
    sessions.reach(&browser, &context).await?;

    let borrowed_source = exclusive_borrowed_source();
    let bad_regex_own = super::own_settings(
        &page_check_settings(&json!({ "login_page": { "kind": "regex", "pattern": "a(?=b)" } })),
        &browser,
        &context,
    )?;
    let held_err = sessions
        .open_held_with_settings(
            &browser,
            &borrowed_source,
            super::SessionPlans {
                identity: &STANDARD,
                emulation: &super::SessionEmulation::default(),
            },
            super::HeldSettings {
                own: &bad_regex_own,
                own_source: None,
                restored_from_state: false,
            },
            Opener::Default,
            &context,
        )
        .await
        .expect_err("unsupported regex page_check must fail at open_held_with_settings");

    let valid_glob_map = page_check_settings(
        &json!({ "login_page": { "kind": "glob", "pattern": "https://example.test/login" } }),
    );
    let valid_glob_own = super::own_settings(&valid_glob_map, &browser, &context)?;
    let held_position = sessions
        .open_held_with_settings(
            &browser,
            &borrowed_source,
            super::SessionPlans {
                identity: &STANDARD,
                emulation: &super::SessionEmulation::default(),
            },
            super::HeldSettings {
                own: &valid_glob_own,
                own_source: None,
                restored_from_state: false,
            },
            Opener::Default,
            &context,
        )
        .await?;

    let bad_glob_map = page_check_settings(
        &json!({ "expected_page": { "kind": "glob", "pattern": "**/{a,{b}}" } }),
    );
    let new_err = sessions
        .new_session(
            goodfetch_protocol::page::session::NewSessionParams {
                run_id: run_id.clone(),
                source: None,
                settings: bad_glob_map,
            },
            &context,
        )
        .await
        .expect_err("unsupported glob page_check must fail at new_session");

    let opened_next = sessions
        .new_session(
            goodfetch_protocol::page::session::NewSessionParams {
                run_id: run_id.clone(),
                source: None,
                settings: valid_glob_map,
            },
            &context,
        )
        .await;
    let_go(&run).await;
    fake.shutdown();
    Ok(json!({
        "held_err": held_err.code(),
        "held_position": held_position,
        "new_err": new_err.code(),
        "next_session": opened_next?.session_id,
    }))
}

/// Opening a Session with an unsupported `session.page_check` regex or glob
/// fails with `pattern_unsupported` before claiming a borrowed browser,
/// incrementing Session positions, or writing run state, so a subsequent valid
/// Session open succeeds cleanly (#3240).
#[test]
fn unsupported_page_check_fails_at_session_open_without_leaking_claims_or_positions() {
    let env = TestEnv::new();

    let reply = call_live(
        &env,
        "test.unsupported_page_check_open",
        json!({ "run_id": "bad-page-check" }),
    );

    assert_eq!(
        reply["result"],
        json!({
            "held_err": "pattern_unsupported",
            "held_position": 1,
            "new_err": "pattern_unsupported",
            "next_session": "bad-page-check.session-2",
        }),
        "{reply}"
    );
}

/// Whether `method` (without a target `sessionId`) belongs to bringing up the
/// browser itself (`LocalBrowser::connect`, under `timeout.launch`).
fn is_launch_command(method: &str, command: &Value) -> bool {
    method == "Browser.getVersion"
        || (method == "Target.setAutoAttach" && command.get("sessionId").is_none())
}

#[derive(Clone, Copy)]
enum PageOpenKind {
    Program,
    Engine,
}

/// Parameters for the `test.page_open_bounded` scripted-browser harness.
struct PageOpenScenario {
    run_id: RunId,
    timeout_ms: u64,
    launch_timeout_ms: Option<u64>,
    per_command: Duration,
    launch_per_command: Duration,
    delay_method: Option<String>,
    kind: PageOpenKind,
    listen_pages: bool,
    retry_after: bool,
    probe_seat_on_timeout: bool,
}

impl PageOpenScenario {
    fn from_params(params: &Value) -> Self {
        Self {
            run_id: RunId::parse(params["run_id"].as_str().unwrap()).unwrap(),
            timeout_ms: params["timeout_ms"].as_u64().unwrap(),
            launch_timeout_ms: params["launch_timeout_ms"].as_u64(),
            per_command: Duration::from_millis(params["per_command_ms"].as_u64().unwrap_or(0)),
            launch_per_command: Duration::from_millis(
                params["launch_per_command_ms"].as_u64().unwrap_or(0),
            ),
            delay_method: params["delay_method"].as_str().map(str::to_owned),
            kind: if params["engine_page"].as_bool().unwrap_or(false) {
                PageOpenKind::Engine
            } else {
                PageOpenKind::Program
            },
            listen_pages: params["listen_pages"].as_bool().unwrap_or(false),
            retry_after: params["retry_after"].as_bool().unwrap_or(false),
            probe_seat_on_timeout: params["probe_seat_on_timeout"].as_bool().unwrap_or(false),
        }
    }

    fn timeout_settings(&self) -> Value {
        let mut timeout = Map::new();
        timeout.insert("navigation".to_owned(), json!(self.timeout_ms));
        if let Some(launch_ms) = self.launch_timeout_ms {
            timeout.insert("launch".to_owned(), json!(launch_ms));
        }
        Value::Object(timeout)
    }
}

async fn open_page_once(
    sessions: &Sessions,
    session: &goodfetch_protocol::page::SessionId,
    kind: PageOpenKind,
    context: &CallContext,
) -> Result<(), CallError> {
    match kind {
        PageOpenKind::Engine => sessions
            .engine_page(session, &PageValue::empty(), EngineWork::Request)
            .await
            .map(drop),
        PageOpenKind::Program => sessions
            .new_page(
                session,
                &Map::new(),
                &HeldPlace::default(),
                crate::page_value::PageOpening::Program,
                context,
            )
            .await
            .map(drop),
    }
}

async fn run_timed_open(
    sessions: &Sessions,
    session: &goodfetch_protocol::page::SessionId,
    scenario: &PageOpenScenario,
    clock: Clock,
    context: &CallContext,
) -> (Result<(), CallError>, u64) {
    let started = clock.now();
    let outcome = open_page_once(sessions, session, scenario.kind, context).await;
    let elapsed = u64::try_from((clock.now() - started).as_millis()).unwrap();
    (outcome, elapsed)
}

#[expect(
    clippy::disallowed_types,
    reason = "unit test binds a loopback WebSocket listener for CertifiedFakeCdp (ADR 0060)"
)]
async fn play_delayed_browsers(
    listener: tokio::net::TcpListener,
    clock: Clock,
    scenario: &PageOpenScenario,
    delay_active: watch::Receiver<bool>,
    closed_targets: watch::Sender<Vec<String>>,
    stop: tokio_util::sync::CancellationToken,
) {
    use futures_util::{SinkExt as _, StreamExt as _};
    loop {
        let stream = tokio::select! {
            () = stop.cancelled() => return,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(_) => return,
            }
        };
        let _ = stream.set_nodelay(true);
        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
            continue;
        };
        let mut fake = CertifiedFakeCdp::new();
        while let Some(frame) = tokio::select! {
            () = stop.cancelled() => None,
            msg = ws.next() => msg,
        } {
            let Ok(tokio_tungstenite::tungstenite::Message::Text(text)) = frame else {
                continue;
            };
            let command: Value = serde_json::from_str(&text).unwrap();
            let method = command["method"].as_str().unwrap_or_default();
            if method == "Target.closeTarget"
                && let Some(target_id) = command
                    .get("params")
                    .and_then(|p| p.get("targetId"))
                    .and_then(Value::as_str)
            {
                let target_id = target_id.to_owned();
                closed_targets.send_modify(|closed| closed.push(target_id));
            }
            let delay = if !*delay_active.borrow() {
                Duration::ZERO
            } else if let Some(target_method) = scenario.delay_method.as_deref() {
                if method == target_method {
                    scenario.per_command
                } else {
                    Duration::ZERO
                }
            } else if is_launch_command(method, &command) {
                scenario.launch_per_command
            } else {
                scenario.per_command
            };
            if !delay.is_zero() {
                let mut active = delay_active.clone();
                tokio::select! {
                    () = clock.sleep_until(clock.now() + delay) => {}
                    _ = active.wait_for(|on| !*on) => {}
                    () = stop.cancelled() => return,
                }
            }
            let exchange = fake.handle_raw(&text);
            for msg in exchange.messages {
                if ws
                    .send(tokio_tungstenite::tungstenite::Message::Text(
                        msg.to_string().into(),
                    ))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            if exchange.close_transport || method == "Browser.close" {
                break;
            }
        }
    }
}

fn format_open_outcome(
    outcome: Result<(), CallError>,
    elapsed_ms: u64,
    extra: Map<String, Value>,
) -> Value {
    let mut result = match outcome {
        Ok(()) => json!({
            "ok": true,
            "elapsed_ms": elapsed_ms,
        }),
        Err(error) => json!({
            "ok": false,
            "code": error.code(),
            "retryable": error.retryable(),
            "limit_key": error.details().and_then(|d| d.get("limit")).and_then(|l| l.get("key")),
            "limit_value": error.details().and_then(|d| d.get("limit")).and_then(|l| l.get("value")),
            "waited_for": error.details().and_then(|d| d.get("waited_for")),
            "elapsed_ms": elapsed_ms,
        }),
    };
    if let Some(map) = result.as_object_mut() {
        map.extend(extra);
    }
    result
}

async fn verify_post_timeout_retry(
    sessions: &Sessions,
    session: &goodfetch_protocol::page::SessionId,
    scenario: &PageOpenScenario,
    closed_targets_rx: &mut watch::Receiver<Vec<String>>,
    context: &CallContext,
    extra: &mut Map<String, Value>,
) {
    let pages_after_timeout = sessions.pages(session, context).await.unwrap().pages.len();
    if !scenario.probe_seat_on_timeout {
        let _ = closed_targets_rx
            .wait_for(|closed| !closed.is_empty())
            .await;
    }
    let closed_before_teardown = closed_targets_rx.borrow().clone();
    let (hidden_after_timeout, attaching_after_timeout) = sessions
        .index
        .session(session)
        .and_then(|open| open.seat.browser(1))
        .map_or((0, 0), |b| (b.hidden_count(), b.attaching_count()));
    let retry = open_page_once(sessions, session, scenario.kind, context).await;
    let retry_ok = retry.is_ok();
    if let Err(error) = retry {
        extra.insert("retry_error".to_owned(), json!(error.code()));
    }
    extra.insert("pages_after_timeout".to_owned(), json!(pages_after_timeout));
    extra.insert(
        "closed_before_teardown".to_owned(),
        json!(closed_before_teardown),
    );
    extra.insert(
        "hidden_after_timeout".to_owned(),
        json!(hidden_after_timeout),
    );
    extra.insert(
        "attaching_after_timeout".to_owned(),
        json!(attaching_after_timeout),
    );
    extra.insert("retry_ok".to_owned(), json!(retry_ok));
}

/// `test.page_open_bounded`: starts a Run with `timeout.navigation` (and
/// optional `timeout.launch`), opens a held Session, and opens a program or
/// engine page against a scripted browser with configurable per-command
/// delays, optional state-lock contention, and post-timeout cleanup checks.
#[expect(
    clippy::disallowed_types,
    reason = "unit test binds a loopback WebSocket listener for CertifiedFakeCdp (ADR 0060)"
)]
async fn page_open_bounded(params: Value, context: CallContext) -> Result<Value, CallError> {
    let scenario = PageOpenScenario::from_params(&params);
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({
                "browser": { "headless": false },
                "timeout": scenario.timeout_settings(),
            }))
            .unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&scenario.run_id, &context, Some(settings)).await?;
    let clock = run.identity.clock();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback CDP listener");
    let cdp_url = format!(
        "ws://{}/devtools/browser/test",
        listener.local_addr().unwrap()
    );
    let launcher = Launcher::cdp_endpoint(cdp_url, None);
    let stop_browser = tokio_util::sync::CancellationToken::new();
    let sessions = Sessions::new(
        (Vec::new(), launcher),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    let browser = browser_run(&run, &context);
    sessions.reach(&browser, &context).await?;
    let position = sessions
        .open_held(
            &browser,
            &fresh_source(),
            (&STANDARD, &super::SessionEmulation::default()),
            Opener::Default,
            &context,
        )
        .await?;
    let session = super::session_id(run.identity.id(), position);
    // Pre-warm the embedded Clean-up rules, never-block list, and Consent
    // runner bundle outside the `timeout.navigation` window: in fresh debug
    // processes (nextest), cold decompression/deserialization can otherwise
    // exceed the timeout bound on the first program page.
    let _ = sessions
        .interception
        .served_cosmetic(&super::interception_run(&browser))
        .await;
    let _ = sessions.consent.runner(&run.identity).await;
    let _listening = scenario
        .listen_pages
        .then(|| sessions.listen_for_pages(&session));
    let (delay_active_tx, delay_active_rx) = watch::channel(true);
    let (closed_targets_tx, mut closed_targets_rx) = watch::channel(Vec::<String>::new());
    let opening = async {
        let (outcome, elapsed_ms) =
            run_timed_open(&sessions, &session, &scenario, clock, &context).await;
        let mut extra = Map::new();
        if scenario.probe_seat_on_timeout
            && let Some(open) = sessions.index.session(&session)
        {
            let probe_started = clock.now();
            let is_in = open.seat.is_in(1).await;
            let probe_ms = u64::try_from((clock.now() - probe_started).as_millis()).unwrap();
            extra.insert(
                "seat_probe".to_owned(),
                json!({ "is_in": is_in, "probe_ms": probe_ms }),
            );
        }
        // Release any active scripted delay so cleanup `Target.closeTarget`
        // and any retry attempt complete promptly.
        let _ = delay_active_tx.send(false);
        if scenario.retry_after {
            verify_post_timeout_retry(
                &sessions,
                &session,
                &scenario,
                &mut closed_targets_rx,
                &context,
                &mut extra,
            )
            .await;
        }
        let_go(&run).await;
        drop(sessions);
        stop_browser.cancel();
        format_open_outcome(outcome, elapsed_ms, extra)
    };
    let played = play_delayed_browsers(
        listener,
        clock,
        &scenario,
        delay_active_rx,
        closed_targets_tx,
        stop_browser.clone(),
    );
    let (answer, ()) = tokio::join!(opening, played);
    Ok(answer)
}

/// Opening a page (program or engine) is bounded as a whole by
/// `timeout.navigation`, even when every individual CDP command stays under
/// that limit: past it, the open fails with retryable `deadline_exceeded`
/// naming `timeout.navigation`, closes any already-created target and cleans
/// up `HiddenPages` / `popups.own.attaching`, and a subsequent open succeeds
/// cleanly (#2683).
#[rstest]
#[case::program_page(false)]
#[case::engine_page(true)]
fn page_opening_is_bounded_by_timeout_navigation(#[case] engine_page: bool) {
    let env = TestEnv::new();

    let reply = call_live(
        &env,
        "test.page_open_bounded",
        json!({
            "run_id": if engine_page { "engine-page-open-bounded" } else { "page-open-bounded" },
            "timeout_ms": 500,
            "per_command_ms": 200,
            "engine_page": engine_page,
            "retry_after": true,
        }),
    );

    let r = &reply["result"];
    assert_eq!(r["ok"], json!(false), "{reply}");
    assert_eq!(r["code"], json!("deadline_exceeded"), "{reply}");
    assert_eq!(r["retryable"], json!(true), "{reply}");
    assert_eq!(r["limit_key"], json!("timeout.navigation"), "{reply}");
    assert_eq!(r["limit_value"], json!(500), "{reply}");
    assert_eq!(r["waited_for"], json!("browser_answer"), "{reply}");
    assert_eq!(r["pages_after_timeout"], json!(0), "{reply}");
    assert!(
        r["closed_before_teardown"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "{reply}"
    );
    assert_eq!(r["hidden_after_timeout"], json!(0), "{reply}");
    assert_eq!(r["attaching_after_timeout"], json!(0), "{reply}");
    assert_eq!(r["retry_ok"], json!(true), "{reply}");
}

/// A page whose opening finishes within `timeout.navigation` opens normally
/// (#2683).
#[rstest]
#[case::program_page(false)]
#[case::engine_page(true)]
fn page_opening_within_timeout_navigation_succeeds(#[case] engine_page: bool) {
    let env = TestEnv::new();

    let reply = call_live(
        &env,
        "test.page_open_bounded",
        json!({
            "run_id": if engine_page { "engine-page-open-fast" } else { "page-open-fast" },
            "timeout_ms": 2000,
            "per_command_ms": 0,
            "engine_page": engine_page,
            "listen_pages": !engine_page,
        }),
    );

    assert_eq!(reply["result"]["ok"], json!(true), "{reply}");
}

/// Timing out during page opening — either before `TakenIn` is constructed
/// (preparing the newly created target at `Page.enable`) or during `hold`
/// (`Fetch.enable`) — closes the already-created target, leaves no ghost page
/// in the Session, and lets a subsequent open succeed cleanly (#2683).
#[rstest]
#[case::pre_taken_in("adopt-timeout-pre-taken-in", Some("Page.enable"), 3000)]
#[case::during_hold("adopt-timeout-hold", Some("Fetch.enable"), 3000)]
fn page_opening_timeout_during_adopt_cleans_up_target(
    #[case] run_id: &str,
    #[case] delay_method: Option<&str>,
    #[case] per_command_ms: u64,
) {
    let env = TestEnv::new();

    // Use an 800ms navigation budget so the unthrottled post-timeout retry
    // (and pre-adopt target creation) stay comfortably under budget even under
    // ASan (2-3x slower), while the 3000ms `Page.enable` / `Fetch.enable`
    // stalls deterministically trigger the timeout and cancel immediately once
    // it fires.
    let reply = call_live(
        &env,
        "test.page_open_bounded",
        json!({
            "run_id": run_id,
            "timeout_ms": 800,
            "per_command_ms": per_command_ms,
            "delay_method": delay_method,
            "listen_pages": true,
            "retry_after": true,
        }),
    );

    let r = &reply["result"];
    assert_eq!(r["ok"], json!(false), "{reply}");
    assert_eq!(r["code"], json!("deadline_exceeded"), "{reply}");
    assert_eq!(r["retryable"], json!(true), "{reply}");
    assert_eq!(r["limit_key"], json!("timeout.navigation"), "{reply}");
    assert_eq!(r["limit_value"], json!(800), "{reply}");
    assert_eq!(r["waited_for"], json!("browser_answer"), "{reply}");
    assert!(r["elapsed_ms"].as_u64().unwrap_or(0) >= 650, "{reply}");
    assert_eq!(r["pages_after_timeout"], json!(0), "{reply}");
    assert!(
        r["closed_before_teardown"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "{reply}"
    );
    assert_eq!(r["hidden_after_timeout"], json!(0), "{reply}");
    assert_eq!(r["attaching_after_timeout"], json!(0), "{reply}");
    assert_eq!(r["retry_ok"], json!(true), "{reply}");
}

/// Bringing a browser up on a cold seat stays under `timeout.launch` (#2813)
/// and does not spend `timeout.navigation`: a launch slower than
/// `timeout.navigation` still succeeds when within `timeout.launch`, and a
/// launch past `timeout.launch` names `timeout.launch` (#2683).
#[test]
fn page_opening_does_not_cap_browser_launch_under_timeout_navigation() {
    let env = TestEnv::new();

    let succeeded = call_live(
        &env,
        "test.page_open_bounded",
        json!({
            "run_id": "launch-outside-navigation-timeout",
            "timeout_ms": 250,
            "launch_timeout_ms": 3000,
            "launch_per_command_ms": 200,
            "per_command_ms": 0,
        }),
    );
    assert_eq!(succeeded["result"]["ok"], json!(true), "{succeeded}");
    assert!(
        succeeded["result"]["elapsed_ms"].as_u64().unwrap_or(0) >= 350,
        "{succeeded}"
    );

    let launch_timed_out = call_live(
        &env,
        "test.page_open_bounded",
        json!({
            "run_id": "launch-exceeds-timeout-launch",
            "timeout_ms": 3000,
            "launch_timeout_ms": 200,
            "launch_per_command_ms": 500,
            "per_command_ms": 0,
        }),
    );
    let r = &launch_timed_out["result"];
    assert_eq!(r["ok"], json!(false), "{launch_timed_out}");
    assert_eq!(r["code"], json!("deadline_exceeded"), "{launch_timed_out}");
    assert_eq!(r["retryable"], json!(true), "{launch_timed_out}");
    assert_eq!(
        r["limit_key"],
        json!("timeout.launch"),
        "{launch_timed_out}"
    );
    assert_eq!(r["limit_value"], json!(200), "{launch_timed_out}");
    assert_eq!(
        r["waited_for"],
        json!("browser_answer"),
        "{launch_timed_out}"
    );
    assert!(
        r["elapsed_ms"].as_u64().unwrap_or(0) >= 150,
        "{launch_timed_out}"
    );
}

/// When `timeout.navigation` expires while `keep_place` is creating the
/// Session's browser context, `keep_place` cancels the in-flight seating
/// immediately instead of staying blocked until the stalled command finishes,
/// and a subsequent page open succeeds (#2683).
#[test]
fn page_opening_timeout_in_seating_cancels_keep_place() {
    let env = TestEnv::new();

    let reply = call_live(
        &env,
        "test.page_open_bounded",
        json!({
            "run_id": "seating-timeout-cancels-keep-place",
            "timeout_ms": 800,
            "delay_method": "Target.createBrowserContext",
            "per_command_ms": 3000,
            "probe_seat_on_timeout": true,
            "retry_after": true,
        }),
    );

    let r = &reply["result"];
    assert_eq!(r["ok"], json!(false), "{reply}");
    assert_eq!(r["code"], json!("deadline_exceeded"), "{reply}");
    assert_eq!(r["retryable"], json!(true), "{reply}");
    assert_eq!(r["limit_key"], json!("timeout.navigation"), "{reply}");
    assert_eq!(r["limit_value"], json!(800), "{reply}");
    assert_eq!(r["waited_for"], json!("browser_answer"), "{reply}");
    assert!(r["elapsed_ms"].as_u64().unwrap_or(0) >= 650, "{reply}");
    assert_eq!(r["seat_probe"]["is_in"], json!(false), "{reply}");
    assert!(
        r["seat_probe"]["probe_ms"].as_u64().unwrap_or(u64::MAX) < 200,
        "{reply}"
    );
    assert_eq!(r["pages_after_timeout"], json!(0), "{reply}");
    assert_eq!(r["closed_before_teardown"], json!([]), "{reply}");
    assert_eq!(r["hidden_after_timeout"], json!(0), "{reply}");
    assert_eq!(r["attaching_after_timeout"], json!(0), "{reply}");
    assert_eq!(r["retry_ok"], json!(true), "{reply}");
}

fn scripted_calls_with_settings<const N: usize>(
    env: &TestEnv,
    version: &ProductVersion,
    hello_settings: &Value,
    sent: [(&str, Value); N],
) -> [Value; N] {
    scripted_calls_with_dependencies(dependencies(env, false), version, hello_settings, sent)
}

fn scripted_calls_with_dependencies<const N: usize>(
    deps: Dependencies,
    version: &ProductVersion,
    hello_settings: &Value,
    sent: [(&str, Value); N],
) -> [Value; N] {
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let identity = Identity {
        product: Product::Collie,
        product_version: version.clone(),
        channel: Channel::CratesIo,
    };
    let engine = {
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(crate::contribution_with(
                (Vec::new(), launcher),
                ProgramPages,
                Arc::new(crate::blocks::NoBlocks),
            ));
        Engine::new(identity, &composition).unwrap()
    };
    let version_text = version.to_string();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");
    let answers = rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let served_task = async move {
            let result = engine.run_attached(Network::InMemory(network), deps).await;
            drop(engine);
            result
        };
        let (served, answers) = tokio::join!(
            served_task,
            send_calls(dialer, &version_text, Some(hello_settings), sent),
        );
        served.unwrap();
        answers
    });
    drop(fake);
    answers
}

fn find_explained_setting<'a>(explained: &'a Value, key: &str) -> &'a Value {
    let settings = explained["result"]["settings"]
        .as_array()
        .unwrap_or_else(|| panic!("expected settings array: {explained}"));
    settings
        .iter()
        .find(|s| s["key"] == key)
        .unwrap_or_else(|| panic!("missing {key} in {explained}"))
}

fn write_empty_state_file(env: &TestEnv, name: &str) -> String {
    let state_file = env.home().join(name);
    std::fs::write(&state_file, r#"{"cookies":[],"origins":[]}"#).unwrap();
    state_file.to_string_lossy().into_owned()
}

fn assert_session_explain_result(explained: &Value, state_path: &str) {
    let color = find_explained_setting(explained, "browser.color_scheme");
    assert_eq!(color["value"], json!("dark"));
    assert_eq!(color["layer"], json!("run"));
    assert_eq!(color["origin"], json!("settings"));

    let headless = find_explained_setting(explained, "browser.headless");
    assert_eq!(headless["value"], json!(false));
    assert_eq!(headless["layer"], json!("operator_policy"));
    assert_eq!(headless["locked_by"], json!("operator_policy"));
    assert!(headless.get("yields_to").is_none());

    let expected_source = json!({ "kind": "state_file", "path": state_path });
    let source = find_explained_setting(explained, "session.source");
    assert_eq!(source["value"], expected_source);
    assert_eq!(source["layer"], json!("run"));
    assert_eq!(source["origin"], json!("argument"));

    for (key, value) in [
        ("browser.locale", "fr-FR"),
        ("browser.timezone_id", "Europe/Paris"),
    ] {
        let entry = find_explained_setting(explained, key);
        assert_eq!(entry["value"], json!(value));
        assert_eq!(entry["layer"], json!("run"));
        assert_eq!(entry["origin"], json!("settings"));
        assert_eq!(
            entry["yields_to"],
            json!({
                "key": "session.source",
                "value": expected_source,
                "layer": "run",
                "origin": "argument"
            }),
            "{entry}"
        );
    }

    let wait = find_explained_setting(explained, "timeout.wait");
    assert_eq!(wait["value"], json!(3000));
    assert_eq!(wait["layer"], json!("run"));
    assert_eq!(wait["origin"], json!("settings"));
}

/// `config.explain` with `session_id` explains the Session's own settings over
/// its Run's and Connection's, with value, layer, origin, `locked_by`, and
/// `yields_to` naming the identity-fixing setting when an inherited
/// `browser.*` setting yielded to it (ADR 0083).
/// Covers: `story:11-74`, `operation:config.explain`
#[test]
fn config_explain_for_a_session_names_its_settings_locks_and_identity_fixing_source() {
    let env = TestEnv::new();
    let version = ProductVersion::parse("1.4.0").unwrap();
    let files =
        goodfetch_engine::settings::SettingsFiles::of(&Home::new(env.home().to_owned()), &version);
    std::fs::create_dir_all(files.operator_policy().parent().unwrap()).unwrap();
    std::fs::write(
        files.operator_policy(),
        "version = \"0.1\"\n\n[lock.browser]\nheadless = false\n",
    )
    .unwrap();
    let state_path = write_empty_state_file(&env, "session-state.json");

    let [started, opened, explained, finished] = scripted_calls_with_settings(
        &env,
        &version,
        &json!({ "timeout": { "wait": 3000 } }),
        [
            (
                "run.start",
                json!({
                    "run_id": "session-explain",
                    "settings": { "browser": { "locale": "fr-FR", "timezone_id": "Europe/Paris", "color_scheme": "light" } }
                }),
            ),
            (
                "run.new_session",
                json!({
                    "run_id": "session-explain",
                    "source": { "kind": "state_file", "path": state_path },
                    "settings": { "browser": { "color_scheme": "dark" } }
                }),
            ),
            (
                "config.explain",
                json!({
                    "session_id": "session-explain.session-1",
                    "keys": ["browser.color_scheme", "browser.headless", "browser.locale", "browser.timezone_id", "session.source", "timeout.wait"]
                }),
            ),
            ("run.finish", json!({ "run_id": "session-explain" })),
        ],
    );

    assert!(started["result"].is_object(), "{started}");
    assert_eq!(
        opened["result"]["session_id"],
        json!("session-explain.session-1"),
        "{opened}"
    );
    assert_session_explain_result(&explained, &state_path);
    assert!(finished["result"].is_object(), "{finished}");
}

/// `config.explain` rejects `session_id` alongside `run_id` or `settings`
/// with `invalid_params` (ADR 0083).
/// Covers: `story:11-74`, `operation:config.explain`
#[rstest::rstest]
#[case::with_run_id(json!({ "run_id": "session-explain-invalid", "session_id": "session-explain-invalid.session-1" }))]
#[case::with_settings(json!({ "session_id": "session-explain-invalid.session-1", "settings": { "browser": { "color_scheme": "light" } } }))]
fn config_explain_rejects_session_id_with_incompatible_params(#[case] params: Value) {
    let env = TestEnv::new();
    let version = ProductVersion::parse("1.4.0").unwrap();

    let [started, opened, rejected, finished] = scripted_calls_with_settings(
        &env,
        &version,
        &json!({ "browser": { "headless": false } }),
        [
            ("run.start", json!({ "run_id": "session-explain-invalid" })),
            (
                "run.new_session",
                json!({ "run_id": "session-explain-invalid" }),
            ),
            ("config.explain", params),
            ("run.finish", json!({ "run_id": "session-explain-invalid" })),
        ],
    );

    assert!(started["result"].is_object(), "{started}");
    assert_eq!(
        opened["result"]["session_id"],
        json!("session-explain-invalid.session-1"),
        "{opened}"
    );
    assert_eq!(rejected["error"]["code"], json!(-32602), "{rejected}");
    assert!(finished["result"].is_object(), "{finished}");
}

/// `config.explain` for a closed Session fails with `closed` (ADR 0083).
/// Covers: `story:11-74`, `operation:config.explain`
#[test]
fn config_explain_for_a_closed_session_fails_with_closed() {
    let env = TestEnv::new();
    let version = ProductVersion::parse("1.4.0").unwrap();

    let [started, opened, closed, after_close, finished] = scripted_calls_with_settings(
        &env,
        &version,
        &json!({ "browser": { "headless": false } }),
        [
            ("run.start", json!({ "run_id": "session-explain-closed" })),
            (
                "run.new_session",
                json!({ "run_id": "session-explain-closed" }),
            ),
            (
                "session.close",
                json!({ "session_id": "session-explain-closed.session-1" }),
            ),
            (
                "config.explain",
                json!({ "session_id": "session-explain-closed.session-1" }),
            ),
            ("run.finish", json!({ "run_id": "session-explain-closed" })),
        ],
    );

    assert!(started["result"].is_object(), "{started}");
    assert!(opened["result"].is_object(), "{opened}");
    assert!(closed["result"].is_object(), "{closed}");
    assert_eq!(
        after_close["error"]["data"]["code"],
        json!("closed"),
        "{after_close}"
    );
    assert!(finished["result"].is_object(), "{finished}");
}

const SESSION_COOKIE_CANARY: &str = "goodfetch-test-session-cookie-canary";

/// `config.explain` for a Session opened from a `cookie_header` source never
/// exposes the raw cookie header in `session.source` or `yields_to`
/// (STYLE.md; ADR 0092).
/// Covers: `story:11-74`, `operation:config.explain`
#[test]
fn config_explain_for_a_cookie_header_session_never_exposes_raw_header() {
    let env = TestEnv::new();
    let version = ProductVersion::parse("1.4.0").unwrap();
    let raw_header = format!("sid={SESSION_COOKIE_CANARY}");

    let [started, opened, explained, finished] = scripted_calls_with_settings(
        &env,
        &version,
        &json!({ "browser": { "headless": false } }),
        [
            (
                "run.start",
                json!({
                    "run_id": "session-explain-cookie",
                    "settings": { "browser": { "locale": "fr-FR", "timezone_id": "Europe/Paris" } }
                }),
            ),
            (
                "run.new_session",
                json!({
                    "run_id": "session-explain-cookie",
                    "source": {
                        "kind": "cookie_header",
                        "header": raw_header,
                        "domain": "example.com"
                    }
                }),
            ),
            (
                "config.explain",
                json!({
                    "session_id": "session-explain-cookie.session-1",
                    "keys": ["browser.locale", "browser.timezone_id", "session.source"]
                }),
            ),
            ("run.finish", json!({ "run_id": "session-explain-cookie" })),
        ],
    );

    assert!(started["result"].is_object(), "{started}");
    assert!(opened["result"].is_object(), "{opened}");
    let body = explained.to_string();
    assert!(!body.contains(SESSION_COOKIE_CANARY), "{body}");
    let expected = json!({
        "kind": "cookie_header",
        "header": "[REDACTED]",
        "domain": "example.com"
    });
    assert_eq!(
        find_explained_setting(&explained, "session.source")["value"],
        expected
    );
    assert_eq!(
        find_explained_setting(&explained, "browser.locale")["yields_to"]["value"],
        expected
    );
    assert!(finished["result"].is_object(), "{finished}");
}

/// A Session opened with its own `source` keeps that source and its
/// `yields_to` in `config.explain` after `run.resume` (ADR 0083).
/// Covers: `story:11-74`, `operation:config.explain`
#[test]
fn resumed_session_retains_own_source_in_config_explain() {
    let env = TestEnv::new();
    let version = ProductVersion::parse("1.4.0").unwrap();
    let state_path = write_empty_state_file(&env, "resume-own-source.json");
    let windowed = json!({ "browser": { "headless": false } });

    let run_settings = json!({ "browser": { "locale": "fr-FR" } });

    let [started, opened, aborted] = scripted_calls_with_settings(
        &env,
        &version,
        &windowed,
        [
            (
                "run.start",
                json!({ "run_id": "resume-own", "settings": run_settings }),
            ),
            (
                "run.new_session",
                json!({
                    "run_id": "resume-own",
                    "source": { "kind": "state_file", "path": state_path }
                }),
            ),
            ("run.abort", json!({ "run_id": "resume-own" })),
        ],
    );
    assert!(started["result"].is_object(), "{started}");
    assert!(opened["result"].is_object(), "{opened}");
    assert!(aborted["result"].is_object(), "{aborted}");

    let [resumed, explained, finished] = scripted_calls_with_settings(
        &env,
        &version,
        &windowed,
        [
            (
                "run.resume",
                json!({ "run_id": "resume-own", "settings": run_settings }),
            ),
            (
                "config.explain",
                json!({
                    "session_id": "resume-own.session-1",
                    "keys": ["browser.locale", "session.source"]
                }),
            ),
            ("run.finish", json!({ "run_id": "resume-own" })),
        ],
    );
    assert!(resumed["result"].is_object(), "{resumed}");
    let expected = json!({ "kind": "state_file", "path": state_path });
    let source = find_explained_setting(&explained, "session.source");
    assert_eq!(source["value"], expected);
    assert_eq!(source["origin"], json!("argument"));
    assert_eq!(
        find_explained_setting(&explained, "browser.locale")["yields_to"],
        json!({
            "key": "session.source",
            "value": expected,
            "layer": "run",
            "origin": "argument"
        })
    );
    assert!(finished["result"].is_object(), "{finished}");
}

/// A Session opened with explicit `source: null` over a Run's `session.source`
/// keeps clearing that inherited source across `run.resume` (ADR 0083).
/// Covers: `story:11-74`, `operation:config.explain`
#[test]
fn resumed_session_retains_cleared_null_source_over_run_source() {
    let env = TestEnv::new();
    let version = ProductVersion::parse("1.4.0").unwrap();
    let run_state_path = write_empty_state_file(&env, "resume-run-source.json");
    let windowed = json!({ "browser": { "headless": false } });

    let run_settings = json!({
        "browser": { "locale": "fr-FR" },
        "session": { "source": { "kind": "state_file", "path": run_state_path } }
    });

    let [started, opened, aborted] = scripted_calls_with_settings(
        &env,
        &version,
        &windowed,
        [
            (
                "run.start",
                json!({ "run_id": "resume-null", "settings": run_settings }),
            ),
            (
                "run.new_session",
                json!({
                    "run_id": "resume-null",
                    "source": null
                }),
            ),
            ("run.abort", json!({ "run_id": "resume-null" })),
        ],
    );
    assert!(started["result"].is_object(), "{started}");
    assert!(opened["result"].is_object(), "{opened}");
    assert!(aborted["result"].is_object(), "{aborted}");

    let [resumed, explained, finished] = scripted_calls_with_settings(
        &env,
        &version,
        &windowed,
        [
            (
                "run.resume",
                json!({ "run_id": "resume-null", "settings": run_settings }),
            ),
            (
                "config.explain",
                json!({
                    "session_id": "resume-null.session-1",
                    "keys": ["browser.locale", "session.source"]
                }),
            ),
            ("run.finish", json!({ "run_id": "resume-null" })),
        ],
    );
    assert!(resumed["result"].is_object(), "{resumed}");
    let source = find_explained_setting(&explained, "session.source");
    assert_eq!(source["value"], Value::Null);
    assert_eq!(source["origin"], json!("argument"));
    assert!(
        find_explained_setting(&explained, "browser.locale")
            .get("yields_to")
            .is_none(),
        "{explained}"
    );
    assert!(finished["result"].is_object(), "{finished}");
}

/// A Session opened without `source` still inherits its Run's `session.source`
/// across `run.resume` (ADR 0083).
/// Covers: `story:11-74`, `operation:config.explain`
#[test]
fn resumed_session_keeps_inheriting_run_source_when_own_source_omitted() {
    let env = TestEnv::new();
    let version = ProductVersion::parse("1.4.0").unwrap();
    let run_state_path = write_empty_state_file(&env, "resume-inherited-source.json");
    let windowed = json!({ "browser": { "headless": false } });

    let run_settings = json!({
        "browser": { "locale": "fr-FR" },
        "session": { "source": { "kind": "state_file", "path": run_state_path } }
    });

    let [started, opened, aborted] = scripted_calls_with_settings(
        &env,
        &version,
        &windowed,
        [
            (
                "run.start",
                json!({ "run_id": "resume-inherit", "settings": run_settings }),
            ),
            ("run.new_session", json!({ "run_id": "resume-inherit" })),
            ("run.abort", json!({ "run_id": "resume-inherit" })),
        ],
    );
    assert!(started["result"].is_object(), "{started}");
    assert!(opened["result"].is_object(), "{opened}");
    assert!(aborted["result"].is_object(), "{aborted}");

    let [resumed, explained, finished] = scripted_calls_with_settings(
        &env,
        &version,
        &windowed,
        [
            (
                "run.resume",
                json!({ "run_id": "resume-inherit", "settings": run_settings }),
            ),
            (
                "config.explain",
                json!({
                    "session_id": "resume-inherit.session-1",
                    "keys": ["browser.locale", "session.source"]
                }),
            ),
            ("run.finish", json!({ "run_id": "resume-inherit" })),
        ],
    );
    assert!(resumed["result"].is_object(), "{resumed}");
    let expected = json!({ "kind": "state_file", "path": run_state_path });
    let source = find_explained_setting(&explained, "session.source");
    assert_eq!(source["value"], expected);
    assert_eq!(source["origin"], json!("settings"));
    assert_eq!(
        find_explained_setting(&explained, "browser.locale")["yields_to"],
        json!({
            "key": "session.source",
            "value": expected,
            "layer": "run",
            "origin": "settings"
        })
    );
    assert!(finished["result"].is_object(), "{finished}");
}

fn scripted_calls_on_product<const N: usize>(
    env: &TestEnv,
    product: Product,
    behind_gateway: bool,
    sent: [(&str, Value); N],
) -> [Value; N] {
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let version = ProductVersion::parse("1.4.0").unwrap();
    let identity = Identity {
        product,
        product_version: version.clone(),
        channel: Channel::CratesIo,
    };
    let engine = {
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(crate::contribution_with(
                (Vec::new(), launcher),
                ProgramPages,
                Arc::new(crate::blocks::NoBlocks),
            ));
        Engine::new(identity, &composition).unwrap()
    };
    let version_text = version.to_string();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");
    let answers = rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let served_task = async move {
            let result = engine
                .run_attached(Network::InMemory(network), dependencies(env, false))
                .await;
            drop(engine);
            result
        };
        let client_task = async move {
            let (reader, mut writer) = dialer.connect().await.unwrap().split();
            let mut lines = BufReader::new(reader).lines();
            let mut reply = async |id: i64, method: &str, params: Value| {
                let mut line = serde_json::to_vec(
                    &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
                )
                .unwrap();
                line.push(b'\n');
                writer.write_all(&line).await.unwrap();
                loop {
                    let line = lines.next_line().await.unwrap().unwrap();
                    let message: Value = serde_json::from_str(&line).unwrap();
                    if message["id"] == json!(id) {
                        return message;
                    }
                }
            };
            let hello = reply(
                0,
                "hello",
                json!({
                    "protocol_version": "0.1",
                    "surface": if behind_gateway { "cloud" } else { "rust" },
                    "needs": product.as_str(),
                    "product_version": version_text,
                    "settings": { "browser": { "headless": false } },
                }),
            )
            .await;
            assert_eq!(hello["result"]["product"], product.as_str(), "{hello}");
            let mut answers = Vec::with_capacity(N);
            for (id, (method, params)) in (1_i64..).zip(sent) {
                answers.push(reply(id, method, params).await);
            }
            drop(reply);
            writer.shutdown().await.unwrap();
            <[Value; N]>::try_from(answers).unwrap()
        };
        let (served, answers) = tokio::join!(served_task, client_task);
        served.unwrap();
        answers
    });
    drop(fake);
    answers
}

/// On a Collie-named Recipe run, Session and page `settings` refuse Foxhound
/// Plugin kinds (`fetch.backend`) and Hook stages (`sample_crawled_page`) with
/// Recipe-worded `not_in_product` on both Collie and Foxhound engines, while a
/// non-plugin Foxhound setting (`crawl.max_requests`) keeps
/// `setting_not_applicable` on Foxhound's engine (ADR 0096).
#[rstest]
#[case::collie_local(Product::Collie, false, true)]
#[case::collie_gateway(Product::Collie, true, false)]
#[case::foxhound_gateway(Product::Foxhound, true, false)]
fn collie_recipe_scope_settings_refuse_foxhound_plugin_and_hook(
    #[case] engine_product: Product,
    #[case] behind_gateway: bool,
    #[case] expect_install: bool,
) {
    let env = TestEnv::new();
    let manifest = json!({
        "version": "0.1",
        "name": "prices",
        "product": "collie",
        "entry": { "program": "index.js" },
        "runtime": { "language": "node", "version": "24" },
    });
    let [
        started,
        plugin_refused,
        hook_refused,
        crawl_setting,
        opened,
        page_plugin_refused,
        finished,
    ] = scripted_calls_on_product(
        &env,
        engine_product,
        behind_gateway,
        [
            (
                "run.start",
                json!({ "run_id": "recipe-scope", "recipe": manifest }),
            ),
            (
                "run.new_session",
                json!({
                    "run_id": "recipe-scope",
                    "settings": { "fetch": { "backend": "custom" } },
                }),
            ),
            (
                "run.new_session",
                json!({
                    "run_id": "recipe-scope",
                    "settings": {
                        "hooks": [{
                            "name": "sample",
                            "stage": "sample_crawled_page",
                            "plugin": "sampler",
                        }],
                    },
                }),
            ),
            (
                "run.new_session",
                json!({
                    "run_id": "recipe-scope",
                    "settings": { "crawl": { "max_requests": 10 } },
                }),
            ),
            ("run.new_session", json!({ "run_id": "recipe-scope" })),
            (
                "session.new_page",
                json!({
                    "session_id": "recipe-scope.session-1",
                    "settings": { "fetch": { "backend": "custom" } },
                }),
            ),
            ("run.finish", json!({ "run_id": "recipe-scope" })),
        ],
    );

    assert!(started["result"].is_object(), "{started}");
    assert!(opened["result"].is_object(), "{opened}");
    assert!(finished["result"].is_object(), "{finished}");

    for (label, reply, expected_requested) in [
        ("session fetch.backend", &plugin_refused, "fetch.backend"),
        (
            "session sample_crawled_page",
            &hook_refused,
            "sample_crawled_page",
        ),
        ("page fetch.backend", &page_plugin_refused, "fetch.backend"),
    ] {
        let data = &reply["error"]["data"];
        assert_eq!(data["code"], json!("not_in_product"), "{label}: {reply}");
        assert_eq!(data["product"], json!("collie"), "{label}: {reply}");
        assert_eq!(data["needs"], json!("foxhound"), "{label}: {reply}");
        assert_eq!(
            data["requested"],
            json!(expected_requested),
            "{label}: {reply}"
        );
        assert_eq!(data["recipe"], json!("prices"), "{label}: {reply}");
        assert!(
            data["fix"]
                .as_str()
                .is_some_and(|fix| fix.contains("product = \"foxhound\"")),
            "{label}: {reply}"
        );
        assert_eq!(
            data.get("install").is_some(),
            expect_install,
            "{label}: {reply}"
        );
    }

    if engine_product == Product::Foxhound {
        assert_eq!(
            crawl_setting["error"]["data"]["code"],
            json!("setting_not_applicable"),
            "{crawl_setting}"
        );
    }
}

async fn pooled_source_origin(params: Value, context: CallContext) -> Result<Value, CallError> {
    use goodfetch_protocol::settings::session_source::SessionSource;

    use crate::approvals::source_requires_approval;
    use crate::page_value::PooledSourceOrigin;

    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let run = started(&run_id, &context).await?;
    let browser = browser_run(&run, &context);
    let cdp_source = SessionSource::CdpUrl {
        url: "ws://127.0.0.1:9222/devtools/browser/test".to_owned(),
        headers: None,
        exclusive: None,
        domains: Some(vec!["example.com".to_owned()]),
    };

    let op_named = super::named_source(
        &browser,
        Some(Some(cdp_source.clone())),
        Some(PooledSourceOrigin {
            layer: SettingsLayer::OperatorPolicy,
            for_model: false,
        }),
        &context,
    )
    .expect("named source present");
    let op_requires_approval_for_model =
        source_requires_approval(&op_named.source, op_named.layer, true, false);
    let op_cdp_allowed_for_model = crate::cdp::borrowed::validate_cdp_url(
        &browser,
        &CdpUrl {
            url: "ws://127.0.0.1:9222/devtools/browser/test".to_owned(),
            headers: BTreeMap::new(),
            exclusive: false,
            origin: CdpUrlOrigin {
                layer: op_named.layer,
                acting_for_model: true,
            },
        },
    )
    .await
    .is_ok();

    let user_named = super::named_source(
        &browser,
        Some(Some(cdp_source.clone())),
        Some(PooledSourceOrigin {
            layer: SettingsLayer::UserConfiguration,
            for_model: false,
        }),
        &context,
    )
    .expect("named source present");
    let user_requires_approval_for_model =
        source_requires_approval(&user_named.source, user_named.layer, true, false);

    let model_named = super::named_source(
        &browser,
        Some(Some(cdp_source.clone())),
        Some(PooledSourceOrigin {
            layer: SettingsLayer::Run,
            for_model: true,
        }),
        &context,
    )
    .expect("named source present");
    let model_cdp_refused = crate::cdp::borrowed::validate_cdp_url(
        &browser,
        &CdpUrl {
            url: "ws://127.0.0.1:9222/devtools/browser/test".to_owned(),
            headers: BTreeMap::new(),
            exclusive: false,
            origin: CdpUrlOrigin {
                layer: model_named.layer,
                acting_for_model: model_named.acting_for_model,
            },
        },
    )
    .await
    .is_err();

    let label_named = super::named_source(&browser, Some(Some(cdp_source)), None, &context)
        .expect("named source present");

    let_go(&run).await;
    Ok(json!({
        "op_layer": format!("{:?}", op_named.layer),
        "op_for_model": op_named.acting_for_model,
        "op_requires_approval_for_model": op_requires_approval_for_model,
        "op_cdp_allowed_for_model": op_cdp_allowed_for_model,
        "user_layer": format!("{:?}", user_named.layer),
        "user_requires_approval_for_model": user_requires_approval_for_model,
        "model_layer": format!("{:?}", model_named.layer),
        "model_for_model": model_named.acting_for_model,
        "model_cdp_refused": model_cdp_refused,
        "label_layer": format!("{:?}", label_named.layer),
        "label_for_model": label_named.acting_for_model,
    }))
}

/// Run-level `session.pool.sources` preserves `OperatorPolicy`/`UserConfiguration`
/// and `for_model` through `PooledSession.source_origin` in `named_source`,
/// keeping operator-configured loopback `cdp_url` exempt from approval and
/// allowed on model runs while preserving `acting_for_model` when `for_model` is set.
///
/// Covers: `story:6-252`, `story:6-254`
#[test]
fn named_source_preserves_pooled_source_origin_layer_and_for_model() {
    let env = TestEnv::new();
    let reply = call(
        &env,
        "test.pooled_source_origin",
        json!({ "run_id": "pooled-source-origin" }),
    );
    let r = &reply["result"];
    assert_eq!(r["op_layer"], json!("OperatorPolicy"), "{reply}");
    assert_eq!(r["op_for_model"], json!(false), "{reply}");
    assert_eq!(r["op_requires_approval_for_model"], json!(false), "{reply}");
    assert_eq!(r["op_cdp_allowed_for_model"], json!(true), "{reply}");
    assert_eq!(r["user_layer"], json!("UserConfiguration"), "{reply}");
    assert_eq!(
        r["user_requires_approval_for_model"],
        json!(false),
        "{reply}"
    );
    assert_eq!(r["model_layer"], json!("Run"), "{reply}");
    assert_eq!(r["model_for_model"], json!(true), "{reply}");
    assert_eq!(r["model_cdp_refused"], json!(true), "{reply}");
    assert_eq!(r["label_layer"], json!("Run"), "{reply}");
    assert_eq!(r["label_for_model"], json!(false), "{reply}");
}

async fn cancelled_borrowed_open(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run1_id = RunId::parse(params["run1"].as_str().unwrap()).unwrap();
    let run2_id = RunId::parse(params["run2"].as_str().unwrap()).unwrap();
    let run1 = started(&run1_id, &context).await?;
    let run2 = started(&run2_id, &context).await?;
    let sessions = table();
    let browser1 = browser_run(&run1, &context);
    let browser2 = browser_run(&run2, &context);
    sessions.reach(&browser1, &context).await?;
    sessions.reach(&browser2, &context).await?;

    let emulation = super::SessionEmulation::default();
    let borrowed = exclusive_borrowed_source();
    let positioned = || {
        sessions
            .index
            .entries()
            .runs
            .get(run1.identity.id())
            .is_some_and(|runs| runs.last > 0)
    };
    {
        let mut open = std::pin::pin!(sessions.open_held(
            &browser1,
            &borrowed,
            (&STANDARD, &emulation),
            Opener::Default,
            &context
        ));
        loop {
            let polled = std::future::poll_fn(|waker| Poll::Ready(open.as_mut().poll(waker))).await;
            assert!(
                polled.is_pending(),
                "expected open_held to pause during record() before cancel"
            );
            if positioned() {
                break;
            }
            tokio::task::yield_now().await;
        }
        // Drop (cancel) `open` while Run 1 is still alive.
    }

    // Run 2 must immediately be able to borrow the same browser without `browser_borrowed`.
    let run2_opened = sessions
        .open_held(
            &browser2,
            &borrowed,
            (&STANDARD, &emulation),
            Opener::Default,
            &context,
        )
        .await;
    let run2_ok = run2_opened.is_ok();
    let run2_err = run2_opened.err().map(|e| e.code().to_owned());
    let_go(&run2).await;
    let_go(&run1).await;
    Ok(json!({ "run2_ok": run2_ok, "run2_err": run2_err }))
}

/// Dropping/cancelling `open_held` while `record()` is pending must not leak
/// `borrowed_browser_key` for the rest of Run 1's lifetime (#743).
///
/// Covers: `story:5-71`
#[test]
fn cancelled_open_held_does_not_leak_borrowed_browser_claim() {
    let env = TestEnv::new();
    let reply = call(
        &env,
        "test.cancelled_borrowed_open",
        json!({ "run1": "cancelled-borrow-1", "run2": "cancelled-borrow-2" }),
    );
    assert_eq!(reply["result"]["run2_ok"], json!(true), "{reply}");
    assert_eq!(reply["result"]["run2_err"], json!(null), "{reply}");
}

/// `cdp_url_is_exclusive` enforces ADR 0056's layer, model, and Recipe rules:
/// operator/user/group layers default exclusive, Recipes are always shared,
/// and run/project/default layers honour `exclusive: true` only for the
/// program's own code (`!acting_for_model && !is_recipe_run`).
///
/// Covers: `story:5-71`
#[test]
fn cdp_url_is_exclusive_honours_layer_model_and_recipe_rules() {
    for layer in [
        SettingsLayer::OperatorPolicy,
        SettingsLayer::UserConfiguration,
        SettingsLayer::GroupMember,
    ] {
        assert!(super::cdp_url_is_exclusive(layer, None, false, false));
        assert!(super::cdp_url_is_exclusive(layer, None, true, true));
        assert!(super::cdp_url_is_exclusive(layer, Some(true), true, true));
        assert!(!super::cdp_url_is_exclusive(
            layer,
            Some(false),
            false,
            false
        ));
    }

    for exclusive in [None, Some(true), Some(false)] {
        for acting_for_model in [false, true] {
            for is_recipe_run in [false, true] {
                assert!(!super::cdp_url_is_exclusive(
                    SettingsLayer::Recipe,
                    exclusive,
                    acting_for_model,
                    is_recipe_run,
                ));
            }
        }
    }

    for layer in [
        SettingsLayer::ProjectConfiguration,
        SettingsLayer::Run,
        SettingsLayer::Default,
    ] {
        assert!(!super::cdp_url_is_exclusive(layer, None, false, false));
        assert!(super::cdp_url_is_exclusive(layer, Some(true), false, false));
        assert!(!super::cdp_url_is_exclusive(layer, Some(true), true, false));
        assert!(!super::cdp_url_is_exclusive(layer, Some(true), false, true));
        assert!(!super::cdp_url_is_exclusive(layer, Some(true), true, true));
        assert!(!super::cdp_url_is_exclusive(
            layer,
            Some(false),
            false,
            false
        ));
    }
}

/// `SavedState` keeps `last_durable` independent from `latest_observation` so a
/// captured state that has not yet been confirmed written to SQLite never masks
/// a later durable write (#4784).
#[test]
fn saved_state_keeps_last_durable_distinct_from_latest_observation() {
    let initial = crate::cdp::carried::Carried::default();
    let mut state = super::SavedState::seeded(initial.clone());
    assert_eq!(state.last_durable.as_ref(), Some(&initial));
    assert_eq!(state.latest_observation, initial);

    let observed = crate::cdp::carried::Carried::from_captured_storage(
        crate::cdp::carried::Carried::default(),
        vec![(
            "https://origin-a.test".to_owned(),
            vec![("k".to_owned(), "v1".to_owned())],
        )],
    );
    state.latest_observation = observed.clone();
    // Until SQLite confirms the write, `last_durable` stays at the prior state.
    assert_eq!(state.last_durable.as_ref(), Some(&initial));
    assert_ne!(state.last_durable.as_ref(), Some(&state.latest_observation));

    state.last_durable = Some(observed.clone());
    assert_eq!(state.last_durable.as_ref(), Some(&observed));
}

/// `encode_session_source_blob` preserves `reimport_source_known`, explicit
/// `null` (`own_source: Some(None)`), `reimport_source`, `source_domains`,
/// `was_lent`, `is_profile_directory`, `holds_login`, and `accepted_consent`
/// across serialization (#4784).
#[test]
fn recorded_source_blob_preserves_source_authority_and_consent_scope() {
    let mut consent = crate::consent_walls::ConsentAcceptedState::default();
    let mut items = crate::cdp::ConsentAcceptedItems::default();
    items.cookies.insert((
        "consent.example".to_owned(),
        "/".to_owned(),
        "cmp".to_owned(),
    ));
    items
        .storage
        .insert(("https://consent.example".to_owned(), "gdpr".to_owned()));
    consent.record("consent.example", items);

    let bounds = crate::approvals::SourceDomains::from_snapshot(
        "cdp_url",
        true,
        vec!["allowed.example".to_owned()],
    );
    let own_source = Some(None);
    let reimport = (
        goodfetch_protocol::settings::session_source::SessionSource::CookieHeader {
            header: "sid=acct-b".to_owned(),
            domain: "allowed.example".to_owned(),
        },
        SettingsLayer::Run,
    );
    let encoded = super::encode_session_source_blob(
        &super::RecordedSourceBase::default(),
        own_source.as_ref(),
        Some("machine-1"),
        Some(&reimport),
        Some(&bounds),
        false,
        true,
        true,
        &consent,
        None,
    );
    let parsed: Value = serde_json::from_str(&encoded).expect("valid JSON");
    assert_eq!(parsed["reimport_source_known"], json!(true));
    assert_eq!(parsed["own_source"], json!(null));
    assert_eq!(parsed["was_lent"], json!(true));
    assert_eq!(parsed["holds_login"], json!(true));
    assert_eq!(
        parsed["source_domains"]["allowed"],
        json!(["allowed.example"])
    );
    assert_eq!(
        parsed["reimport_source"]["source"]["kind"],
        json!("cookie_header")
    );
    assert!(
        parsed["accepted_consent"]["consent.example"]["cookies"]
            .as_array()
            .is_some_and(|arr| arr.len() == 1)
    );
}

async fn teardown_flushes_late_failed(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let run = started(&run_id, &context).await?;
    let sessions = table();
    let browser = browser_run(&run, &context);
    sessions.reach(&browser, &context).await?;

    let page_id = PageId("page-late-fail".to_owned());
    let life = PageLife::new(page_id.clone(), None, watch::channel(0).1);
    let nav = crate::navigation_provenance::NavigationKey::new(page_id.clone(), "loader-late-fail");

    // 1. Ordinary already claimed after the first pass settled.
    assert!(browser.navigation_provenance.claim_ordinary(&nav).is_some());

    // 2. Late recheck() witnessed Failed arrives with no heuristic fallback and
    //    NO manual flush call before page teardown.
    browser.navigation_provenance.record_witness(
        &nav,
        crate::navigation_provenance::RunnerInterventionWitness::DeliveredInput {
            frame_id: "main".to_owned(),
        },
    );
    let decision = browser.navigation_provenance.record_consent_outcome(
        &nav,
        "main".to_owned(),
        "https://example.test/late-recheck".to_owned(),
        crate::navigation_provenance::ConsentOutcomeKind::Failed,
        "Onetrust".to_owned(),
        crate::navigation_provenance::ConsentVerification::Unverified,
    );
    assert_eq!(decision.slot, None);

    // 3. Real page teardown via `page_ended` (no manual flush).
    let closed = life.end(&Ending::Closed(
        goodfetch_protocol::connection::ClosedValue::Page,
    ))?;
    let confirmed = life.end(&Ending::Destroyed)?;
    let _ = closed;
    sessions.page_ended(&browser, &life, confirmed).await;

    // 4. Late in-flight outcome after teardown must NOT resurrect a 2nd Ordinary.
    let late_after_close = browser.navigation_provenance.record_consent_outcome(
        &nav,
        "main".to_owned(),
        "https://example.test/late-recheck".to_owned(),
        crate::navigation_provenance::ConsentOutcomeKind::Left,
        "heuristic".to_owned(),
        crate::navigation_provenance::ConsentVerification::Unknown,
    );

    let_go(&run).await;
    Ok(json!({
        "late_after_close_slot": late_after_close.slot,
    }))
}

/// Regression for Bugs 3 & 4: a late `recheck()` witnessed `Failed` outcome
/// with no fallback must flush into `ConsentExtra` on page teardown without
/// any manual flush call, and a late `recorded()` after teardown must never
/// emit a 2nd `Ordinary` C4 entry for the same `NavigationKey`.
#[test]
fn late_recheck_failed_flushes_on_page_teardown_without_manual_flush() {
    let env = TestEnv::new();
    let run_id = "teardown-flushes-late-failed";
    let reply = call(
        &env,
        "test.teardown_flushes_late_failed",
        json!({ "run_id": run_id }),
    );
    assert_eq!(
        reply["result"]["late_after_close_slot"],
        json!(null),
        "late outcome after page teardown must never emit a 2nd Ordinary slot: {reply}"
    );

    let version = ProductVersion::parse("1.4.0").unwrap();
    let prov_path = Home::new(env.home().to_owned())
        .runs(&version)
        .join(run_id)
        .join(goodfetch_protocol::home::RUN_TRACE_PROVENANCE);
    let text = std::fs::read_to_string(&prov_path)
        .unwrap_or_else(|err| panic!("provenance.jsonl missing at {}: {err}", prov_path.display()));
    let failed_entries: Vec<Value> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| {
            entry["action"] == json!("consent")
                && entry["loader_id"] == json!("loader-late-fail")
                && entry["answer"] == json!("failed")
        })
        .collect();
    assert_eq!(
        failed_entries.len(),
        1,
        "page teardown must flush late witnessed Failed into ConsentExtra: {text}"
    );
    assert_eq!(failed_entries[0]["slot"], json!("consent_extra"));
    assert_eq!(failed_entries[0]["witnessed_intervention"], json!(true));
    assert_eq!(failed_entries[0]["proves_visitor_choice"], json!(false));
}

async fn run_stop_flushes_open_page_provenance(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let opening = Opening {
        run: Some(Product::Collie),
        settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
        ..Opening::default()
    };
    let (settings, _) = context.engine().settings().open(opening).await.unwrap();
    let run = started_under(&run_id, &context, Some(settings)).await?;
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let sessions = Sessions::new(
        (Vec::new(), launcher),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    let browser = browser_run(&run, &context);
    sessions.reach(&browser, &context).await?;
    let emulation = super::SessionEmulation::default();
    let position = sessions
        .open_held(
            &browser,
            &fresh_source(),
            (&STANDARD, &emulation),
            Opener::Default,
            &context,
        )
        .await?;
    let session = super::session_id(run.identity.id(), position);
    let opened = sessions
        .new_page(
            &session,
            &Map::new(),
            &HeldPlace::default(),
            super::PageOpening::own(None),
            &context,
        )
        .await?;
    let page_id = opened.page_id;

    // 1. Pending deferred ordinary provenance on nav 1 (not flushed yet).
    let nav_ordinary = crate::navigation_provenance::NavigationKey::new(
        page_id.clone(),
        "loader-run-stop-ordinary",
    );
    browser.navigation_provenance.defer_ordinary(
        &nav_ordinary,
        crate::navigation_provenance::DeferredOrdinary {
            session_id: session.0.clone(),
            url: "https://example.test/open-on-stop".to_owned(),
            verdict: "ok",
        },
    );

    // 2. Pending witnessed Failed provenance on nav 2 (not flushed yet).
    let nav_failed =
        crate::navigation_provenance::NavigationKey::new(page_id.clone(), "loader-run-stop-failed");
    assert!(
        browser
            .navigation_provenance
            .claim_ordinary(&nav_failed)
            .is_some()
    );
    browser.navigation_provenance.record_witness(
        &nav_failed,
        crate::navigation_provenance::RunnerInterventionWitness::DeliveredInput {
            frame_id: "main".to_owned(),
        },
    );
    let decision = browser.navigation_provenance.record_consent_outcome(
        &nav_failed,
        "main".to_owned(),
        "https://example.test/open-on-stop-failed".to_owned(),
        crate::navigation_provenance::ConsentOutcomeKind::Failed,
        "Onetrust".to_owned(),
        crate::navigation_provenance::ConsentVerification::Unverified,
    );
    assert_eq!(decision.slot, None);

    // End the Run WITHOUT closing the page or session first (triggers `leave_with`
    // `stopping.cancelled()` teardown).
    let_go(&run).await;
    fake.shutdown();
    Ok(json!({ "page_id": page_id.0 }))
}

/// Regression for R4 Bug 3: `run.stop()` (`leave_with` / `stopping.cancelled()`
/// teardown) must flush and prune pending deferred ordinary and witnessed-failed
/// provenance for every open page ended by `open.pages.end()`.
#[test]
fn run_stop_flushes_pending_provenance_for_open_pages() {
    let env = TestEnv::new();
    let run_id = "run-stop-flushes-open-page";
    let reply = call_live(
        &env,
        "test.run_stop_flushes_open_page_provenance",
        json!({ "run_id": run_id }),
    );
    assert_eq!(reply["error"], Value::Null, "{reply}");

    let version = ProductVersion::parse("1.4.0").unwrap();
    let prov_path = Home::new(env.home().to_owned())
        .runs(&version)
        .join(run_id)
        .join(goodfetch_protocol::home::RUN_TRACE_PROVENANCE);
    let text = std::fs::read_to_string(&prov_path)
        .unwrap_or_else(|err| panic!("provenance.jsonl missing at {}: {err}", prov_path.display()));
    let entries: Vec<Value> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect();
    let ordinary_entries: Vec<&Value> = entries
        .iter()
        .filter(|entry| {
            entry["action"] == json!("page_weakly_checked")
                && entry["loader_id"] == json!("loader-run-stop-ordinary")
        })
        .collect();
    assert_eq!(
        ordinary_entries.len(),
        1,
        "run.stop() must flush deferred ordinary provenance for open pages: {text}"
    );
    let failed_entries: Vec<&Value> = entries
        .iter()
        .filter(|entry| {
            entry["action"] == json!("consent")
                && entry["loader_id"] == json!("loader-run-stop-failed")
                && entry["answer"] == json!("failed")
        })
        .collect();
    assert_eq!(
        failed_entries.len(),
        1,
        "run.stop() must flush witnessed Failed provenance for open pages: {text}"
    );
    assert_eq!(failed_entries[0]["slot"], json!("consent_extra"));
    assert_eq!(failed_entries[0]["witnessed_intervention"], json!(true));
}

#[test]
fn audit_consent_domains_scopes_entries_per_session_with_legacy_fallback() {
    let mut domains = super::AuditConsentDomains::default();
    let s1 = goodfetch_protocol::page::SessionId("run-1.session-1".to_owned());
    let s2 = goodfetch_protocol::page::SessionId("run-1.session-2".to_owned());
    domains
        .by_session
        .entry(s1.clone())
        .or_default()
        .insert("shop.example".to_owned());
    domains.run_wide_legacy.insert("legacy.example".to_owned());

    let for_s1 = domains.for_session(&s1);
    let for_s2 = domains.for_session(&s2);
    assert!(for_s1.contains("shop.example"));
    assert!(for_s1.contains("legacy.example"));
    assert!(
        !for_s2.contains("shop.example"),
        "session-scoped consent acceptance must not poison sibling sessions"
    );
    assert!(for_s2.contains("legacy.example"));
}

async fn reopen_failed_enforced(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let (run_settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(run_settings)).await?;
    let browser = browser_run(&run, &context);
    let bad_settings = json!({
        "session.page_check": {
            "login_page": {
                "kind": "regex",
                "pattern": "(?<=lookbehind)"
            }
        }
    })
    .to_string();
    // Insert two recorded open Sessions whose `Declared::of` fails on reopen:
    // 1) Normal savable Session (position 1)
    // 2) Borrowed Session (position 2, static `session_not_savable` must still win on save_identity)
    let borrowed_source = super::encode_session_source_blob(
        &super::RecordedSourceBase {
            borrowed: Some(super::BorrowedTarget {
                cdp_url: CdpUrl {
                    url: "ws://127.0.0.1:1/devtools/browser/reopen-fail".to_owned(),
                    headers: BTreeMap::new(),
                    origin: CdpUrlOrigin {
                        layer: SettingsLayer::Run,
                        acting_for_model: false,
                    },
                    exclusive: true,
                },
                running_browser_key: None,
                source_kind: "cdp_url",
            }),
            ..super::RecordedSourceBase::default()
        },
        None,
        None,
        None,
        None,
        false,
        false,
        true,
        &crate::consent_walls::ConsentAcceptedState::default(),
        None,
    );
    let sealed_borrowed = browser
        .keys
        .seal(&super::SOURCE, "2", borrowed_source.as_bytes())
        .await
        .expect("seal borrowed source");
    let bad_s1 = bad_settings.clone();
    let bad_s2 = bad_settings;
    browser
        .state
        .write(move |conn| {
            conn.execute(
                "INSERT INTO page_sessions (position, is_default, closed, settings, identity_seed, source, state) \
                 VALUES (1, 0, 0, ?1, 1, NULL, NULL)",
                rusqlite::params![bad_s1],
            )?;
            conn.execute(
                "INSERT INTO page_sessions (position, is_default, closed, settings, identity_seed, source, state) \
                 VALUES (2, 0, 0, ?1, 2, ?2, NULL)",
                rusqlite::params![bad_s2, sealed_borrowed],
            )?;
            Ok(())
        })
        .await
        .expect("insert failed-reopen rows");

    let sessions = table();
    sessions.reach(&browser, &context).await?;
    let s1 = super::session_id(&run_id, 1);
    let s2 = super::session_id(&run_id, 2);

    let err_code = |res: Result<Value, CallError>| res.err().map(|e| e.code().to_owned());
    let get_s1 = err_code(
        sessions
            .get_cookies(&s1, &context)
            .await
            .map(|c| json!(c.len())),
    );
    let add_s1 = err_code(
        sessions
            .add_cookies(&s1, Vec::new(), &context)
            .await
            .map(|()| json!(true)),
    );
    let clear_s1 = err_code(
        sessions
            .clear_cookies(&s1, true, |_| true, &context)
            .await
            .map(|()| json!(true)),
    );
    let reimport_s1 = err_code(
        sessions
            .reimport_source(&s1, None, &context)
            .await
            .map(|b| json!(b)),
    );
    let save_s1 = err_code(
        sessions
            .save_identity(&s1, "should-not-save", &context)
            .await
            .map(|_| json!(true)),
    );
    let get_s2 = err_code(
        sessions
            .get_cookies(&s2, &context)
            .await
            .map(|c| json!(c.len())),
    );
    let save_s2 = err_code(
        sessions
            .save_identity(&s2, "should-not-save-borrowed", &context)
            .await
            .map(|_| json!(true)),
    );
    let s1_seated = sessions
        .index
        .session(&s1)
        .and_then(|open| open.seat.browser(1))
        .is_some();

    let_go(&run).await;
    Ok(json!({
        "get_s1": get_s1,
        "add_s1": add_s1,
        "clear_s1": clear_s1,
        "reimport_s1": reimport_s1,
        "save_s1": save_s1,
        "get_s2": get_s2,
        "save_s2": save_s2,
        "s1_seated": s1_seated,
    }))
}

#[test]
fn reopen_failed_blocks_non_page_session_ops_without_launching_seat() {
    let env = TestEnv::new();
    let reply = call(
        &env,
        "test.reopen_failed_enforced",
        json!({ "run_id": "reopen-failed-enforced" }),
    );
    let r = &reply["result"];
    assert_eq!(r["get_s1"], json!("pattern_unsupported"), "{reply}");
    assert_eq!(r["add_s1"], json!("pattern_unsupported"), "{reply}");
    assert_eq!(r["clear_s1"], json!("pattern_unsupported"), "{reply}");
    assert_eq!(r["reimport_s1"], json!("pattern_unsupported"), "{reply}");
    assert_eq!(r["save_s1"], json!("pattern_unsupported"), "{reply}");
    assert_eq!(r["get_s2"], json!("pattern_unsupported"), "{reply}");
    assert_eq!(r["save_s2"], json!("session_not_savable"), "{reply}");
    assert_eq!(r["s1_seated"], json!(false), "{reply}");
}

fn browser_calls<const N: usize>(
    env: &TestEnv,
    config: &std::path::Path,
    sent: [(&str, Value); N],
) -> [Value; N] {
    let mut deps = dependencies(env, false);
    deps.environment
        .insert("XDG_CONFIG_HOME".into(), config.into());
    scripted_calls_with_dependencies(
        deps,
        &ProductVersion::parse("1.4.0").unwrap(),
        &json!({ "browser": { "headless": false } }),
        sent,
    )
}

fn new_profile_session(path: &std::path::Path) -> (&'static str, Value) {
    (
        "run.new_session",
        json!({
            "run_id": "profile",
            "source": {
                "kind": "profile_directory",
                "browser": "chromium",
                "path": path,
                "domains": ["example.com"],
            }
        }),
    )
}

/// Covers: `story:5-66`, `error:profile_directory_in_use`
#[test]
fn opening_a_profile_refuses_the_default_directory_in_the_engine_environment() {
    let env = TestEnv::new();
    let config = env.home().join("config");
    let profile = config.join("chromium");
    std::fs::create_dir_all(&profile).unwrap();

    let [started, opened, finished] = browser_calls(
        &env,
        &config,
        [
            ("run.start", json!({ "run_id": "profile" })),
            new_profile_session(&profile),
            ("run.finish", json!({ "run_id": "profile" })),
        ],
    );

    assert!(started["result"].is_object(), "{started}");
    let error = &opened["error"]["data"];
    assert_eq!(error["code"], "profile_directory_in_use", "{opened}");
    assert_eq!(error["reason"], "default_user_data_directory");
    assert!(finished["result"].is_object(), "{finished}");
}

/// Covers: `story:5-66`, `error:profile_directory_in_use`
#[test]
fn resuming_a_profile_refuses_the_default_directory_in_the_new_engine_environment() {
    let env = TestEnv::new();
    let config = env.home().join("config");
    let profile = config.join("chromium");
    std::fs::create_dir_all(&profile).unwrap();
    let [started, opened, aborted] = browser_calls(
        &env,
        &env.home().join("other-config"),
        [
            ("run.start", json!({ "run_id": "profile" })),
            new_profile_session(&profile),
            ("run.abort", json!({ "run_id": "profile" })),
        ],
    );
    assert!(started["result"].is_object(), "{started}");
    assert_eq!(
        opened["result"]["session_id"], "profile.session-1",
        "{opened}"
    );
    assert!(aborted["result"].is_object(), "{aborted}");

    let [resumed, cookies, finished] = browser_calls(
        &env,
        &config,
        [
            ("run.resume", json!({ "run_id": "profile" })),
            (
                "session.cookies",
                json!({ "session_id": "profile.session-1" }),
            ),
            ("run.finish", json!({ "run_id": "profile" })),
        ],
    );

    assert!(resumed["result"].is_object(), "{resumed}");
    let error = &cookies["error"]["data"];
    assert_eq!(error["code"], "profile_directory_in_use", "{cookies}");
    assert_eq!(error["reason"], "default_user_data_directory");
    assert!(finished["result"].is_object(), "{finished}");
}

/// Covers: `story:5-69`, `error:remote_debugging_disabled_by_policy`
#[cfg(target_os = "linux")]
#[test]
fn running_browser_checks_policy_in_the_engine_environment() {
    let env = TestEnv::new();
    let config = env.home().join("config");
    let managed = config.join("chromium/policies/managed");
    std::fs::create_dir_all(&managed).unwrap();
    std::fs::write(
        managed.join("policy.json"),
        r#"{"RemoteDebuggingAllowed":false}"#,
    )
    .unwrap();

    let [started, opened, finished] = browser_calls(
        &env,
        &config,
        [
            ("run.start", json!({ "run_id": "profile" })),
            (
                "run.new_session",
                json!({
                    "run_id": "profile",
                    "source": {
                        "kind": "running_browser",
                        "browser": "chromium",
                        "domains": ["example.com"]
                    }
                }),
            ),
            ("run.finish", json!({ "run_id": "profile" })),
        ],
    );

    assert!(started["result"].is_object(), "{started}");
    let error = &opened["error"]["data"];
    assert_eq!(
        error["code"], "remote_debugging_disabled_by_policy",
        "{opened}"
    );
    assert_eq!(error["policy_key"], "RemoteDebuggingAllowed");
    assert_eq!(error["policy_path"], json!(managed.join("policy.json")));
    assert!(finished["result"].is_object(), "{finished}");
}

#[cfg(target_os = "linux")]
#[rstest]
#[case::session("run.new_session", json!({ "run_id": "profile" }))]
#[case::saved_identity("identity.import", json!({ "name": "example" }))]
fn installed_browser_import_refuses_the_default_profile_in_the_engine_environment(
    #[case] method: &str,
    #[case] mut params: Value,
) {
    let env = TestEnv::new();
    let config = env.home().join("config");
    let profile = config.join("chromium");
    std::fs::create_dir_all(&profile).unwrap();
    params["source"] = json!({
        "kind": "installed_browser",
        "browser": "chromium",
        "domains": ["example.com"],
    });

    let [started, imported, finished] = browser_calls(
        &env,
        &config,
        [
            ("run.start", json!({ "run_id": "profile" })),
            (method, params),
            ("run.finish", json!({ "run_id": "profile" })),
        ],
    );

    assert!(started["result"].is_object(), "{started}");
    let error = &imported["error"]["data"];
    assert_eq!(error["code"], "profile_directory_in_use", "{imported}");
    assert_eq!(error["reason"], "default_user_data_directory");
    assert_eq!(error["path"], json!(profile), "{imported}");
    assert!(finished["result"].is_object(), "{finished}");
}

async fn profile_directory_reopen(params: Value, context: CallContext) -> Result<Value, CallError> {
    use goodfetch_protocol::page::session::NewSessionParams;
    use goodfetch_protocol::settings::session_source::{BrowserName, SessionSource};

    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let dir1 = std::path::PathBuf::from(params["dir1"].as_str().unwrap());
    let dir2 = std::path::PathBuf::from(params["dir2"].as_str().unwrap());
    let (run_settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(run_settings)).await?;
    let browser = browser_run(&run, &context);

    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    let sessions1 = Sessions::new(
        (Vec::new(), Launcher::cdp_endpoint(fake.url(), None)),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    sessions1.reach(&browser, &context).await?;
    let opened = sessions1
        .new_session(
            NewSessionParams {
                run_id: run_id.clone(),
                source: Some(Some(SessionSource::ProfileDirectory {
                    path: dir1.display().to_string(),
                    browser: BrowserName::Chromium,
                    chromium_profile: Some("Default".to_owned()),
                    domains: vec!["example.com".to_owned()],
                })),
                settings: Map::new(),
            },
            &context,
        )
        .await?;
    let s1 = opened.session_id;
    drop(sessions1);
    drop(fake);

    // Helper to read decrypted `page_sessions.source` JSON for position 1.
    let read_source_json = |pos: u32| {
        let browser = Arc::clone(&browser);
        async move {
            let sealed: Option<goodfetch_engine::run_key::Sealed> = browser
                .state
                .read(move |conn| {
                    conn.query_row(
                        "SELECT source FROM page_sessions WHERE position = ?1",
                        rusqlite::params![pos],
                        |row| row.get(0),
                    )
                })
                .await
                .expect("read page_sessions.source");
            let sealed = sealed.expect("sealed source present");
            let bytes = browser
                .keys
                .open(&super::SOURCE, &pos.to_string(), &sealed)
                .await
                .expect("open sealed source");
            serde_json::from_slice::<Value>(&bytes).expect("parse source JSON")
        }
    };
    let source_after_open = read_source_json(1).await;

    // Insert three additional recorded open rows:
    // - pos 2: valid dir2 (will be locked with SingletonLock)
    // - pos 3: legacy row (`is_profile_directory: true` without descriptor)
    // - pos 4: dir1 with explicit Session `browser.locale` (must fail closed with `setting_locked`)
    let sealed_dir2 = browser
        .keys
        .seal(
            &super::SOURCE,
            "2",
            json!({
                "reimport_source_known": true,
                "is_profile_directory": true,
                "profile_directory": {
                    "path": dir2.display().to_string(),
                    "browser": "chromium",
                    "chromium_profile": "Default",
                    "layer": "run"
                }
            })
            .to_string()
            .as_bytes(),
        )
        .await
        .expect("seal pos 2");
    let sealed_legacy = browser
        .keys
        .seal(
            &super::SOURCE,
            "3",
            json!({
                "reimport_source_known": true,
                "is_profile_directory": true
            })
            .to_string()
            .as_bytes(),
        )
        .await
        .expect("seal pos 3");
    let sealed_locked_locale = browser
        .keys
        .seal(
            &super::SOURCE,
            "4",
            json!({
                "reimport_source_known": true,
                "is_profile_directory": true,
                "profile_directory": {
                    "path": dir1.display().to_string(),
                    "browser": "chromium",
                    "chromium_profile": "Default",
                    "layer": "run"
                }
            })
            .to_string()
            .as_bytes(),
        )
        .await
        .expect("seal pos 4");
    let locale_settings = json!({ "browser.locale": "de-DE" }).to_string();
    browser
        .state
        .write(move |conn| {
            conn.execute(
                "INSERT INTO page_sessions (position, is_default, closed, settings, identity_seed, source, state) \
                 VALUES (2, 0, 0, '{}', 2, ?1, NULL)",
                rusqlite::params![sealed_dir2],
            )?;
            conn.execute(
                "INSERT INTO page_sessions (position, is_default, closed, settings, identity_seed, source, state) \
                 VALUES (3, 0, 0, '{}', 3, ?1, NULL)",
                rusqlite::params![sealed_legacy],
            )?;
            conn.execute(
                "INSERT INTO page_sessions (position, is_default, closed, settings, identity_seed, source, state) \
                 VALUES (4, 0, 0, ?1, 4, ?2, NULL)",
                rusqlite::params![locale_settings, sealed_locked_locale],
            )?;
            Ok(())
        })
        .await
        .expect("insert extra profile_directory rows");

    let sessions2 = table();
    sessions2.reach(&browser, &context).await?;
    let s2 = super::session_id(&run_id, 2);
    let s3 = super::session_id(&run_id, 3);
    let s4 = super::session_id(&run_id, 4);

    let open1 = sessions2.index.session(&s1).expect("s1 reopened");
    let reopened_locale = open1.effective_locale.clone();
    let reopened_is_profile = open1.is_profile_directory;
    let reopened_s1_err = open1.reopen_failed.get().map(|e| e.code().to_owned());
    super::update_recorded_source_open(&open1)
        .await
        .expect("re-seal reopened profile_directory source");
    let source_after_reseal = read_source_json(1).await;

    let err_code = |res: Result<Value, CallError>| res.err().map(|e| e.code().to_owned());
    let locked_get = err_code(
        sessions2
            .get_cookies(&s2, &context)
            .await
            .map(|c| json!(c.len())),
    );
    let legacy_get = err_code(
        sessions2
            .get_cookies(&s3, &context)
            .await
            .map(|c| json!(c.len())),
    );
    let legacy_add = err_code(
        sessions2
            .add_cookies(&s3, Vec::new(), &context)
            .await
            .map(|()| json!(true)),
    );
    let legacy_seated = sessions2
        .index
        .session(&s3)
        .and_then(|open| open.seat.browser(1))
        .is_some();
    let setting_locked_err = sessions2
        .index
        .session(&s4)
        .and_then(|open| open.reopen_failed.get().map(|e| e.code().to_owned()));
    drop(open1);
    drop(sessions2);

    // Now remove dir1 and verify reopening fails closed without launching a browser.
    std::fs::remove_dir_all(&dir1).expect("remove dir1");
    let sessions3 = table();
    sessions3.reach(&browser, &context).await?;
    let missing_get = err_code(
        sessions3
            .get_cookies(&s1, &context)
            .await
            .map(|c| json!(c.len())),
    );
    let missing_add = err_code(
        sessions3
            .add_cookies(&s1, Vec::new(), &context)
            .await
            .map(|()| json!(true)),
    );
    let missing_seated = sessions3
        .index
        .session(&s1)
        .and_then(|open| open.seat.browser(1))
        .is_some();

    let_go(&run).await;
    Ok(json!({
        "source_after_open_has_profile": source_after_open.get("profile_directory").is_some(),
        "source_after_reseal_has_profile": source_after_reseal.get("profile_directory").is_some(),
        "reopened_locale": reopened_locale,
        "reopened_is_profile": reopened_is_profile,
        "reopened_s1_err": reopened_s1_err,
        "locked_get": locked_get,
        "legacy_get": legacy_get,
        "legacy_add": legacy_add,
        "legacy_seated": legacy_seated,
        "setting_locked_err": setting_locked_err,
        "missing_get": missing_get,
        "missing_add": missing_add,
        "missing_seated": missing_seated,
    }))
}

#[test]
fn profile_directory_reopen_round_trips_descriptor_and_fails_closed_when_unavailable() {
    let env = TestEnv::new();
    let dir1 = tempfile::tempdir().expect("dir1");
    std::fs::create_dir_all(dir1.path().join("Default")).expect("Default dir");
    std::fs::write(
        dir1.path().join("Default").join("Preferences"),
        r#"{"intl":{"accept_languages":"fr-FR,en-US"}}"#,
    )
    .expect("Preferences");
    let dir2 = tempfile::tempdir().expect("dir2");
    std::fs::write(dir2.path().join("SingletonLock"), b"locked").expect("SingletonLock");

    let reply = call_live(
        &env,
        "test.profile_directory_reopen",
        json!({
            "run_id": "profile-dir-reopen",
            "dir1": dir1.path().display().to_string(),
            "dir2": dir2.path().display().to_string(),
        }),
    );
    let r = &reply["result"];
    assert_eq!(r["source_after_open_has_profile"], json!(true), "{reply}");
    assert_eq!(r["source_after_reseal_has_profile"], json!(true), "{reply}");
    assert_eq!(r["reopened_locale"], json!("fr-FR"), "{reply}");
    assert_eq!(r["reopened_is_profile"], json!(true), "{reply}");
    assert_eq!(r["reopened_s1_err"], Value::Null, "{reply}");
    assert_eq!(
        r["locked_get"],
        json!("profile_directory_in_use"),
        "{reply}"
    );
    assert_eq!(r["legacy_get"], json!("capability_unavailable"), "{reply}");
    assert_eq!(r["legacy_add"], json!("capability_unavailable"), "{reply}");
    assert_eq!(r["legacy_seated"], json!(false), "{reply}");
    assert_eq!(r["setting_locked_err"], json!("setting_locked"), "{reply}");
    assert_eq!(r["missing_get"], json!("invalid_params"), "{reply}");
    assert_eq!(r["missing_add"], json!("invalid_params"), "{reply}");
    assert_eq!(r["missing_seated"], json!(false), "{reply}");
}

async fn source_identity_and_borrowed_egress_reopen(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    use goodfetch_protocol::settings::session_source::SessionSource;

    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let (run_settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(run_settings)).await?;
    let browser = browser_run(&run, &context);

    let saved_loaded = crate::saved_identity::LoadedForSession {
        name: "tokyo-user".to_owned(),
        access_mode: "standard".to_owned(),
        browser_family: "chromium".to_owned(),
        user_agent: Some("SavedCustomUA/2.0".to_owned()),
        identity_seed: super::IdentitySeed(777_888_999),
        locale: Some("ja-JP".to_owned()),
        timezone_id: Some("Asia/Tokyo".to_owned()),
        proxy_binding: Some(goodfetch_protocol::session_export::SavedProxyBinding {
            server: Some("http://brd.superproxy.io:33335".to_owned()),
            provider: Some("bright_data".to_owned()),
            country: Some("JP".to_owned()),
            kind: Some(goodfetch_protocol::page::proxy::ProxyKind::Residential),
            sticky_session: Some("sticky0123456789".to_owned()),
        }),
        narrowing: Some(goodfetch_engine::saved_identities::SavedIdentityNarrowing {
            os: vec![crate::access_mode::HOST_OS.to_owned()],
            device: vec!["desktop".to_owned()],
            brand: vec!["chrome".to_owned()],
        }),
        machine_binding: None,
        was_lent: true,
        carried: crate::cdp::carried::Carried::default(),
    };
    let saved_debug = format!("{saved_loaded:?}");
    assert!(
        saved_debug.contains("identity_seed: \"[redacted]\""),
        "LoadedForSession Debug must redact identity_seed: {saved_debug}"
    );
    assert!(
        !saved_debug.contains("777888999"),
        "LoadedForSession Debug leaked numeric identity_seed: {saved_debug}"
    );
    assert!(
        !saved_debug.contains("sticky0123456789"),
        "LoadedForSession Debug leaked sticky_session: {saved_debug}"
    );
    let saved_resolved = ResolvedSource {
        opened: super::OpenedSource::SavedIdentity(Box::new(saved_loaded)),
        source_domains: None,
        login_audit: None,
        presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
        reimport_source: Some((
            SessionSource::SavedIdentity {
                name: "tokyo-user".to_owned(),
            },
            SettingsLayer::Run,
        )),
        source_layer: Some(SettingsLayer::Run),
    };
    let imported_resolved = ResolvedSource {
        opened: super::OpenedSource::Imported(Box::new(super::ImportedSession {
            carried: crate::cdp::carried::Carried::default(),
            locale: Some("es-ES".to_owned()),
            timezone_id: Some("Europe/Madrid".to_owned()),
            machine_binding: "m1".to_owned(),
            warnings: Vec::new(),
        })),
        source_domains: None,
        login_audit: None,
        presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
        reimport_source: None,
        source_layer: Some(SettingsLayer::Run),
    };

    let sessions1 = table();
    sessions1
        .record(
            &browser,
            super::SessionRow::opened(1, super::IdentitySeed(7)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &saved_resolved,
            None,
            &context,
        )
        .await?;
    sessions1
        .record(
            &browser,
            super::SessionRow::opened(2, super::IdentitySeed(8)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &imported_resolved,
            Some("m1"),
            &context,
        )
        .await?;
    drop(sessions1);

    let sessions2 = table();
    sessions2.reach(&browser, &context).await?;
    let s1 = super::session_id(&run_id, 1);
    let s2 = super::session_id(&run_id, 2);
    let open1 = sessions2.index.session(&s1).expect("s1 reopened");
    let open2 = sessions2.index.session(&s2).expect("s2 reopened");
    let s1_locale = open1.effective_locale.clone();
    let s1_tz = open1.effective_timezone.clone();
    let s1_ua = open1.effective_user_agent.clone();
    let s1_saved_was_lent = open1.saved_was_lent;
    let s1_direct_was_lent = open1.was_lent.get().is_some();
    let s1_ever_lent = open1.ever_lent();
    let s1_reopen_err = open1.reopen_failed.get().map(|e| e.code().to_owned());
    let s2_locale = open2.effective_locale.clone();
    let s2_tz = open2.effective_timezone.clone();
    super::update_recorded_source_open(&open1)
        .await
        .expect("re-seal s1 source");
    let sealed_s1: Option<goodfetch_engine::run_key::Sealed> = browser
        .state
        .read(|conn| {
            conn.query_row(
                "SELECT source FROM page_sessions WHERE position = 1",
                [],
                |row| row.get(0),
            )
        })
        .await
        .expect("read s1 source");
    let s1_bytes = browser
        .keys
        .open(&super::SOURCE, "1", &sealed_s1.expect("sealed s1"))
        .await
        .expect("open sealed s1");
    let s1_json: Value = serde_json::from_slice(&s1_bytes).expect("parse s1 JSON");
    drop(open1);
    drop(open2);
    drop(sessions2);
    let_go(&run).await;

    // Run 2: Borrowed Session reopened under `egress.local_addresses` must fail closed.
    let borrowed_run_id =
        RunId::parse(&format!("{}-borrowed-local-addr", run_id.as_str())).unwrap();
    let (borrowed_run_settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({
                "browser": { "headless": false },
                "egress": { "local_addresses": ["127.0.0.1"] }
            }))
            .unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let borrowed_run =
        started_under(&borrowed_run_id, &context, Some(borrowed_run_settings)).await?;
    let browser2 = browser_run(&borrowed_run, &context);
    let sessions3 = table();
    sessions3
        .record(
            &browser2,
            super::SessionRow::opened(1, super::IdentitySeed(9)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &exclusive_borrowed_source(),
            None,
            &context,
        )
        .await?;
    drop(sessions3);

    let sessions4 = table();
    sessions4.reach(&browser2, &context).await?;
    let sb = super::session_id(&borrowed_run_id, 1);
    let borrowed_reopen_err = sessions4
        .index
        .session(&sb)
        .and_then(|open| open.reopen_failed.get().map(|e| e.code().to_owned()));
    let borrowed_get_err = sessions4
        .get_cookies(&sb, &context)
        .await
        .err()
        .map(|e| e.code().to_owned());
    drop(sessions4);
    let_go(&borrowed_run).await;

    Ok(json!({
        "s1_locale": s1_locale,
        "s1_tz": s1_tz,
        "s1_ua": s1_ua,
        "s1_saved_was_lent": s1_saved_was_lent,
        "s1_direct_was_lent": s1_direct_was_lent,
        "s1_ever_lent": s1_ever_lent,
        "s1_reopen_err": s1_reopen_err,
        "s1_json_locale": s1_json.get("source_locale").cloned().unwrap_or(Value::Null),
        "s1_json_tz": s1_json.get("source_timezone_id").cloned().unwrap_or(Value::Null),
        "s1_json_ua": s1_json.get("source_user_agent").cloned().unwrap_or(Value::Null),
        "s1_json_saved_was_lent": s1_json.get("saved_was_lent").cloned().unwrap_or(Value::Null),
        "s1_json_access_mode": s1_json.get("saved_access_mode").cloned().unwrap_or(Value::Null),
        "s1_json_browser_family": s1_json.get("saved_browser_family").cloned().unwrap_or(Value::Null),
        "s1_json_sticky": s1_json
            .get("saved_proxy_binding")
            .and_then(|v| v.get("sticky_session"))
            .cloned()
            .unwrap_or(Value::Null),
        "s1_json_narrowing_brand": s1_json
            .get("identity_narrowing")
            .and_then(|v| v.get("brand"))
            .cloned()
            .unwrap_or(Value::Null),
        "s2_locale": s2_locale,
        "s2_tz": s2_tz,
        "borrowed_reopen_err": borrowed_reopen_err,
        "borrowed_get_err": borrowed_get_err,
    }))
}

#[test]
fn source_identity_metadata_and_borrowed_local_address_survive_reopen() {
    let env = TestEnv::new();
    let reply = call(
        &env,
        "test.source_identity_and_borrowed_egress_reopen",
        json!({ "run_id": "source-id-borrowed-egress" }),
    );
    let r = &reply["result"];
    assert_eq!(r["s1_locale"], json!("ja-JP"), "{reply}");
    assert_eq!(r["s1_tz"], json!("Asia/Tokyo"), "{reply}");
    assert_eq!(r["s1_ua"], json!("SavedCustomUA/2.0"), "{reply}");
    assert_eq!(r["s1_saved_was_lent"], json!(true), "{reply}");
    assert_eq!(r["s1_direct_was_lent"], json!(false), "{reply}");
    assert_eq!(r["s1_ever_lent"], json!(true), "{reply}");
    assert_eq!(
        r["s1_reopen_err"],
        json!("saved_identity_mismatch"),
        "{reply}"
    );
    assert_eq!(r["s1_json_locale"], json!("ja-JP"), "{reply}");
    assert_eq!(r["s1_json_tz"], json!("Asia/Tokyo"), "{reply}");
    assert_eq!(r["s1_json_ua"], json!("SavedCustomUA/2.0"), "{reply}");
    assert_eq!(r["s1_json_saved_was_lent"], json!(true), "{reply}");
    assert_eq!(r["s1_json_access_mode"], json!("standard"), "{reply}");
    assert_eq!(r["s1_json_browser_family"], json!("chromium"), "{reply}");
    assert_eq!(r["s1_json_sticky"], json!("sticky0123456789"), "{reply}");
    assert_eq!(r["s1_json_narrowing_brand"], json!(["chrome"]), "{reply}");
    assert_eq!(r["s2_locale"], json!("es-ES"), "{reply}");
    assert_eq!(r["s2_tz"], json!("Europe/Madrid"), "{reply}");
    assert_eq!(
        r["borrowed_reopen_err"],
        json!("local_address_unavailable"),
        "{reply}"
    );
    assert_eq!(
        r["borrowed_get_err"],
        json!("local_address_unavailable"),
        "{reply}"
    );
}

struct ReopenSavedOutcome {
    err_code: Option<String>,
    err_field: Option<String>,
    browser_family: &'static str,
    access_mode: &'static str,
    sticky_session: Option<String>,
    has_proxy: bool,
    get_cookies_err: Option<String>,
}

async fn reopen_saved_case(
    run_id_str: &str,
    run_settings_json: Value,
    saved_resolved: &ResolvedSource,
    seed: u64,
    context: &CallContext,
) -> Result<ReopenSavedOutcome, CallError> {
    let run_id = RunId::parse(run_id_str).unwrap();
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(run_settings_json).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, context, Some(settings)).await?;
    let browser = browser_run(&run, context);
    let recorder = table();
    recorder
        .record(
            &browser,
            super::SessionRow::opened(1, super::IdentitySeed(seed)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            saved_resolved,
            None,
            context,
        )
        .await?;
    drop(recorder);
    let resumed = table();
    resumed.reach(&browser, context).await?;
    let sid = super::session_id(&run_id, 1);
    let open = resumed.index.session(&sid).expect("session reopened");
    let err_code = open.reopen_failed.get().map(|e| e.code().to_owned());
    let err_field = open
        .reopen_failed
        .get()
        .and_then(|e| e.details())
        .and_then(|d| d.get("field").and_then(Value::as_str).map(str::to_owned));
    let browser_family = open.browser_family.as_str();
    let access_mode = open.access_mode.as_str();
    let sticky_session = open
        .proxy
        .as_deref()
        .and_then(|p| p.binding().sticky_session);
    let has_proxy = open.proxy.is_some();
    drop(open);
    let get_cookies_err = if err_code.is_some() {
        resumed
            .get_cookies(&sid, context)
            .await
            .err()
            .map(|e| e.code().to_owned())
    } else {
        None
    };
    drop(resumed);
    let_go(&run).await;
    Ok(ReopenSavedOutcome {
        err_code,
        err_field,
        browser_family,
        access_mode,
        sticky_session,
        has_proxy,
        get_cookies_err,
    })
}

async fn saved_identity_reopen_bindings(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    use goodfetch_protocol::page::proxy::ProxyKind;
    use goodfetch_protocol::session_export::SavedProxyBinding;

    let base_id = params["run_id"].as_str().unwrap();
    let stealth_saved = ResolvedSource {
        opened: super::OpenedSource::SavedIdentity(Box::new(
            crate::saved_identity::LoadedForSession {
                name: "stealth-ff".to_owned(),
                access_mode: "stealth".to_owned(),
                browser_family: "firefox".to_owned(),
                user_agent: None,
                identity_seed: super::IdentitySeed(111_222_333),
                locale: Some("en-US".to_owned()),
                timezone_id: Some("America/New_York".to_owned()),
                proxy_binding: Some(SavedProxyBinding {
                    server: Some("http://127.0.0.1:33335".to_owned()),
                    provider: Some("bright_data".to_owned()),
                    country: Some("US".to_owned()),
                    kind: Some(ProxyKind::Residential),
                    sticky_session: Some("stickytoken12345".to_owned()),
                }),
                narrowing: Some(goodfetch_engine::saved_identities::SavedIdentityNarrowing {
                    os: vec![crate::access_mode::HOST_OS.to_owned()],
                    device: vec!["desktop".to_owned()],
                    brand: vec!["chrome".to_owned()],
                }),
                machine_binding: None,
                was_lent: false,
                carried: crate::cdp::carried::Carried::default(),
            },
        )),
        source_domains: None,
        login_audit: None,
        presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
        reimport_source: Some((
            SessionSource::SavedIdentity {
                name: "stealth-ff".to_owned(),
            },
            SettingsLayer::Run,
        )),
        source_layer: Some(SettingsLayer::Run),
    };
    let direct_saved = ResolvedSource {
        opened: super::OpenedSource::SavedIdentity(Box::new(
            crate::saved_identity::LoadedForSession {
                name: "direct-wk".to_owned(),
                access_mode: "standard".to_owned(),
                browser_family: "webkit".to_owned(),
                user_agent: None,
                identity_seed: super::IdentitySeed(444_555_666),
                locale: None,
                timezone_id: None,
                proxy_binding: None,
                narrowing: None,
                machine_binding: None,
                was_lent: false,
                carried: crate::cdp::carried::Carried::default(),
            },
        )),
        source_domains: None,
        login_audit: None,
        presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
        reimport_source: Some((
            SessionSource::SavedIdentity {
                name: "direct-wk".to_owned(),
            },
            SettingsLayer::Run,
        )),
        source_layer: Some(SettingsLayer::Run),
    };

    let matched = reopen_saved_case(
        &format!("{base_id}-match"),
        json!({
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": { "fingerprint_method": "basic", "human_input": false },
            "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" }
        }),
        &stealth_saved,
        111_222_333,
        &context,
    )
    .await?;
    let mode_override = reopen_saved_case(
        &format!("{base_id}-mode-override"),
        json!({
            "browser": { "access_mode": "standard", "headless": true },
            "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" }
        }),
        &stealth_saved,
        111_222_333,
        &context,
    )
    .await?;
    let provider_override = reopen_saved_case(
        &format!("{base_id}-provider-override"),
        json!({
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": { "fingerprint_method": "basic", "human_input": false },
            "proxy": { "provider": "oxylabs", "kind": "residential", "country": "US" }
        }),
        &stealth_saved,
        111_222_333,
        &context,
    )
    .await?;
    let direct_ok = reopen_saved_case(
        &format!("{base_id}-direct-ok"),
        json!({ "browser": { "access_mode": "standard", "headless": true } }),
        &direct_saved,
        444_555_666,
        &context,
    )
    .await?;
    let direct_add_proxy = reopen_saved_case(
        &format!("{base_id}-direct-add-proxy"),
        json!({
            "browser": { "access_mode": "standard", "headless": true },
            "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" }
        }),
        &direct_saved,
        444_555_666,
        &context,
    )
    .await?;

    Ok(json!({
        "match_err": matched.err_code,
        "match_family": matched.browser_family,
        "match_mode": matched.access_mode,
        "match_sticky": matched.sticky_session,
        "mode_err": mode_override.err_code,
        "mode_field": mode_override.err_field,
        "mode_has_proxy": mode_override.has_proxy,
        "mode_get_err": mode_override.get_cookies_err,
        "provider_err": provider_override.err_code,
        "provider_field": provider_override.err_field,
        "provider_has_proxy": provider_override.has_proxy,
        "direct_ok_err": direct_ok.err_code,
        "direct_ok_family": direct_ok.browser_family,
        "direct_add_proxy_err": direct_add_proxy.err_code,
        "direct_add_proxy_has_proxy": direct_add_proxy.has_proxy,
    }))
}

#[test]
fn saved_identity_reopen_enforces_bindings_sticky_scope_and_browser_family() {
    let env = TestEnv::new();
    let version = ProductVersion::parse("1.4.0").unwrap();
    let files =
        goodfetch_engine::settings::SettingsFiles::of(&Home::new(env.home().to_owned()), &version);
    std::fs::create_dir_all(files.user_configuration().parent().unwrap()).unwrap();
    std::fs::write(
        files.user_configuration(),
        "version = \"0.1\"\n\n\
         [settings.proxy.providers.bright_data]\n\
         username = \"brduser\"\n\
         endpoint = \"http://127.0.0.1:33335\"\n\
         [settings.proxy.providers.oxylabs]\n\
         username = \"oxyuser\"\n\
         endpoint = \"http://127.0.0.1:7777\"\n",
    )
    .unwrap();
    let reply = call(
        &env,
        "test.saved_identity_reopen_bindings",
        json!({ "run_id": "saved-reopen-bindings" }),
    );
    let r = &reply["result"];
    assert_eq!(r["match_err"], Value::Null, "{reply}");
    assert_eq!(r["match_family"], json!("firefox"), "{reply}");
    assert_eq!(r["match_mode"], json!("stealth"), "{reply}");
    assert_eq!(r["match_sticky"], json!("stickytoken12345"), "{reply}");
    assert_eq!(r["mode_err"], json!("saved_identity_mismatch"), "{reply}");
    assert_eq!(r["mode_field"], json!("access_mode"), "{reply}");
    assert_eq!(r["mode_has_proxy"], json!(false), "{reply}");
    assert_eq!(
        r["mode_get_err"],
        json!("saved_identity_mismatch"),
        "{reply}"
    );
    assert_eq!(
        r["provider_err"],
        json!("saved_identity_mismatch"),
        "{reply}"
    );
    assert_eq!(r["provider_field"], json!("proxy"), "{reply}");
    assert_eq!(r["provider_has_proxy"], json!(false), "{reply}");
    assert_eq!(r["direct_ok_err"], Value::Null, "{reply}");
    assert_eq!(r["direct_ok_family"], json!("webkit"), "{reply}");
    assert_eq!(
        r["direct_add_proxy_err"],
        json!("saved_identity_mismatch"),
        "{reply}"
    );
    assert_eq!(r["direct_add_proxy_has_proxy"], json!(false), "{reply}");
}

fn borrowed_resolved_for(url: &str, exclusive: bool) -> ResolvedSource {
    ResolvedSource {
        opened: super::OpenedSource::Borrowed(super::BorrowedTarget {
            cdp_url: CdpUrl {
                url: url.to_owned(),
                headers: BTreeMap::new(),
                origin: CdpUrlOrigin {
                    layer: SettingsLayer::Run,
                    acting_for_model: false,
                },
                exclusive,
            },
            running_browser_key: None,
            source_kind: "cdp_url",
        }),
        source_domains: None,
        login_audit: None,
        presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
        reimport_source: None,
        source_layer: Some(SettingsLayer::Run),
    }
}

async fn borrowed_browser_reopen_conflict(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    let base_id = params["run_id"].as_str().unwrap();
    let borrowed_resolved = borrowed_resolved_for;
    let headless_false_settings = |extra: Value| {
        let mut settings = json!({ "browser": { "headless": false } });
        if let (Some(dst), Some(src)) = (settings.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(settings).unwrap(),
            ..Opening::default()
        }
    };

    let shared_url = "ws://127.0.0.1:1/devtools/browser/reopen-shared";
    let shared_key = format!("cdp_url:{shared_url}");
    let exclusive_url = "ws://127.0.0.1:1/devtools/browser/reopen-exclusive";
    let failed_url = "ws://127.0.0.1:1/devtools/browser/reopen-failed-local";
    let failed_key = format!("cdp_url:{failed_url}");

    // Record sessions on 4 Runs, then reopen them into one shared `Sessions` table.
    let run1_id = RunId::parse(&format!("{base_id}-r1")).unwrap();
    let (s1_cfg, _) = context
        .engine()
        .settings()
        .open(headless_false_settings(json!({})))
        .await
        .unwrap();
    let run1 = started_under(&run1_id, &context, Some(s1_cfg)).await?;
    let browser1 = browser_run(&run1, &context);

    let run2_id = RunId::parse(&format!("{base_id}-r2")).unwrap();
    let (s2_cfg, _) = context
        .engine()
        .settings()
        .open(headless_false_settings(json!({})))
        .await
        .unwrap();
    let run2 = started_under(&run2_id, &context, Some(s2_cfg)).await?;
    let browser2 = browser_run(&run2, &context);

    let run3_id = RunId::parse(&format!("{base_id}-r3")).unwrap();
    let (s3_cfg, _) = context
        .engine()
        .settings()
        .open(headless_false_settings(json!({})))
        .await
        .unwrap();
    let run3 = started_under(&run3_id, &context, Some(s3_cfg)).await?;
    let browser3 = browser_run(&run3, &context);

    let run4_id = RunId::parse(&format!("{base_id}-r4")).unwrap();
    let (s4_cfg, _) = context
        .engine()
        .settings()
        .open(headless_false_settings(json!({
            "egress": { "local_addresses": ["127.0.0.1"] }
        })))
        .await
        .unwrap();
    let run4 = started_under(&run4_id, &context, Some(s4_cfg)).await?;
    let browser4 = browser_run(&run4, &context);

    let recorder = table();
    recorder
        .record(
            &browser1,
            super::SessionRow::opened(1, super::IdentitySeed(11)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &borrowed_resolved(shared_url, false),
            None,
            &context,
        )
        .await?;
    recorder
        .record(
            &browser2,
            super::SessionRow::opened(1, super::IdentitySeed(12)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &borrowed_resolved(shared_url, false),
            None,
            &context,
        )
        .await?;
    recorder
        .record(
            &browser3,
            super::SessionRow::opened(1, super::IdentitySeed(13)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &borrowed_resolved(exclusive_url, true),
            None,
            &context,
        )
        .await?;
    recorder
        .record(
            &browser4,
            super::SessionRow::opened(1, super::IdentitySeed(14)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &borrowed_resolved(failed_url, false),
            None,
            &context,
        )
        .await?;
    drop(recorder);

    let reopened = table();
    reopened.reach(&browser1, &context).await?;
    reopened.reach(&browser2, &context).await?;
    reopened.reach(&browser3, &context).await?;
    reopened.reach(&browser4, &context).await?;

    let s1 = super::session_id(&run1_id, 1);
    let s2 = super::session_id(&run2_id, 1);
    let s3 = super::session_id(&run3_id, 1);
    let s4 = super::session_id(&run4_id, 1);

    let open1 = reopened.index.session(&s1).expect("s1 reopened");
    let open2 = reopened.index.session(&s2).expect("s2 reopened");
    let open3 = reopened.index.session(&s3).expect("s3 reopened");
    let open4 = reopened.index.session(&s4).expect("s4 reopened");

    let s1_reopen_err = open1.reopen_failed.get().map(|e| e.code().to_owned());
    let s1_key = open1.borrowed_browser_key.lock().clone();
    let s1_ext_driver = open1.external_driver.get().is_some();

    let s2_reopen_err = open2.reopen_failed.get().map(|e| e.code().to_owned());
    let s2_key = open2.borrowed_browser_key.lock().clone();
    let s2_ext_driver = open2.external_driver.get().is_some();
    let s2_get_err = reopened
        .get_cookies(&s2, &context)
        .await
        .err()
        .map(|e| e.code().to_owned());

    let s3_reopen_err = open3.reopen_failed.get().map(|e| e.code().to_owned());
    let s3_key = open3.borrowed_browser_key.lock().clone();
    let s3_ext_driver = open3.external_driver.get().is_some();

    let s4_reopen_err = open4.reopen_failed.get().map(|e| e.code().to_owned());
    let s4_key = open4.borrowed_browser_key.lock().clone();
    let s4_ext_driver = open4.external_driver.get().is_some();

    let (shared_owner, shared_count, failed_claimed) = {
        let entries = reopened.index.entries();
        let shared = entries.borrowed_browsers.get(&shared_key);
        let owner = shared.map(|(owner, _)| owner.as_str().to_owned());
        let count = shared.map(|(_, count)| *count);
        let failed = entries.borrowed_browsers.contains_key(&failed_key);
        (owner, count, failed)
    };

    drop(open1);
    drop(open2);
    drop(open3);
    drop(open4);
    drop(reopened);
    let_go(&run1).await;
    let_go(&run2).await;
    let_go(&run3).await;
    let_go(&run4).await;

    Ok(json!({
        "s1_reopen_err": s1_reopen_err,
        "s1_key": s1_key,
        "s1_ext_driver": s1_ext_driver,
        "s2_reopen_err": s2_reopen_err,
        "s2_key": s2_key,
        "s2_ext_driver": s2_ext_driver,
        "s2_get_err": s2_get_err,
        "s3_reopen_err": s3_reopen_err,
        "s3_key": s3_key,
        "s3_ext_driver": s3_ext_driver,
        "s4_reopen_err": s4_reopen_err,
        "s4_key": s4_key,
        "s4_ext_driver": s4_ext_driver,
        "shared_owner": shared_owner,
        "shared_count": shared_count,
        "failed_claimed": failed_claimed,
        "expected_shared_key": shared_key,
        "expected_r1": run1_id.as_str(),
    }))
}

#[test]
fn borrowed_browser_reopen_enforces_conflict_and_external_driver() {
    let env = TestEnv::new();
    let reply = call(
        &env,
        "test.borrowed_browser_reopen_conflict",
        json!({ "run_id": "borrowed-reopen-conflict" }),
    );
    let r = &reply["result"];
    assert_eq!(r["s1_reopen_err"], Value::Null, "{reply}");
    assert_eq!(r["s1_key"], r["expected_shared_key"], "{reply}");
    assert_eq!(r["s1_ext_driver"], json!(true), "{reply}");

    assert_eq!(r["s2_reopen_err"], json!("browser_borrowed"), "{reply}");
    assert_eq!(r["s2_key"], Value::Null, "{reply}");
    assert_eq!(r["s2_ext_driver"], json!(false), "{reply}");
    assert_eq!(r["s2_get_err"], json!("browser_borrowed"), "{reply}");

    assert_eq!(r["s3_reopen_err"], Value::Null, "{reply}");
    assert_eq!(
        r["s3_key"],
        json!("cdp_url:ws://127.0.0.1:1/devtools/browser/reopen-exclusive"),
        "{reply}"
    );
    assert_eq!(r["s3_ext_driver"], json!(false), "{reply}");

    assert_eq!(
        r["s4_reopen_err"],
        json!("local_address_unavailable"),
        "{reply}"
    );
    assert_eq!(r["s4_key"], Value::Null, "{reply}");
    assert_eq!(r["s4_ext_driver"], json!(false), "{reply}");

    assert_eq!(r["shared_owner"], r["expected_r1"], "{reply}");
    assert_eq!(r["shared_count"], json!(1), "{reply}");
    assert_eq!(r["failed_claimed"], json!(false), "{reply}");
}

fn start_fake_storage_cdp(default_origin: &'static str) -> CertifiedFakeCdpWs {
    use goodfetch_test_support::{CdpPipeAction, RecordedCdpCommand};

    #[derive(Default)]
    struct FakeStorage {
        session_origin: BTreeMap<String, String>,
        origin_storage: BTreeMap<String, Vec<(String, String)>>,
        cookies: Vec<Value>,
    }

    let fake_state = Arc::new(crate::sync::Mutex::new(FakeStorage::default()));
    let hook_state = Arc::clone(&fake_state);
    CertifiedFakeCdpWs::start_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(
            move |cmd: &RecordedCdpCommand, _fake: &mut CertifiedFakeCdp| {
                let Some(id) = cmd.id else {
                    return CdpPipeAction::Forward;
                };
                match cmd.method.as_str() {
                    "Page.navigate" => {
                        let raw_url = cmd
                            .params
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or("about:blank");
                        let origin = url::Url::parse(raw_url).ok().map_or_else(
                            || "null".to_owned(),
                            |parsed| parsed.origin().ascii_serialization(),
                        );
                        let host = url::Url::parse(raw_url)
                            .ok()
                            .and_then(|parsed| parsed.host_str().map(str::to_owned))
                            .unwrap_or_default();
                        if let Some(sid) = cmd.session_id.as_deref() {
                            hook_state
                                .lock()
                                .session_origin
                                .insert(sid.to_owned(), origin.clone());
                        }
                        CdpPipeAction::Respond {
                            messages: vec![
                                json!({
                                    "method": "Page.frameNavigated",
                                    "sessionId": cmd.session_id,
                                    "params": {
                                        "frame": {
                                            "id": "frame-nav",
                                            "loaderId": "loader-nav",
                                            "url": raw_url,
                                            "domainAndRegistry": host,
                                            "securityOrigin": origin,
                                            "mimeType": "text/html",
                                            "secureContextType": "Secure",
                                            "crossOriginIsolatedContextType": "NotIsolated",
                                            "gatedAPIFeatures": []
                                        },
                                        "type": "Navigation"
                                    }
                                }),
                                json!({
                                    "id": id,
                                    "sessionId": cmd.session_id,
                                    "result": {
                                        "frameId": "frame-nav",
                                        "loaderId": "loader-nav"
                                    }
                                }),
                            ],
                            close_transport: false,
                        }
                    }
                    "Storage.setCookies" => {
                        if let Some(list) = cmd.params.get("cookies").and_then(Value::as_array) {
                            let mut guard = hook_state.lock();
                            for item in list {
                                let name = item["name"].as_str().unwrap_or_default().to_owned();
                                let domain =
                                    item["domain"].as_str().unwrap_or("example.test").to_owned();
                                let path = item["path"].as_str().unwrap_or("/").to_owned();
                                guard.cookies.retain(|c| {
                                    !(c["name"] == name
                                        && c["domain"] == domain
                                        && c["path"] == path)
                                });
                                guard.cookies.push(json!({
                                    "name": name,
                                    "value": item["value"].as_str().unwrap_or_default(),
                                    "domain": domain,
                                    "path": path,
                                    "expires": -1.0,
                                    "size": 1,
                                    "httpOnly": item.get("httpOnly").and_then(Value::as_bool).unwrap_or(false),
                                    "secure": true,
                                    "session": true,
                                    "priority": "Medium",
                                    "sourceScheme": "Secure",
                                    "sourcePort": 443,
                                }));
                            }
                        }
                        CdpPipeAction::Respond {
                            messages: vec![json!({ "id": id, "result": {} })],
                            close_transport: false,
                        }
                    }
                    "Storage.getCookies" => {
                        let cookies = hook_state.lock().cookies.clone();
                        CdpPipeAction::Respond {
                            messages: vec![json!({ "id": id, "result": { "cookies": cookies } })],
                            close_transport: false,
                        }
                    }
                    "Runtime.callFunctionOn" => {
                        let decl = cmd
                            .params
                            .get("functionDeclaration")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if decl.contains("localStorage.setItem") {
                            let mut guard = hook_state.lock();
                            if let Some(origin) = cmd
                                .session_id
                                .as_deref()
                                .and_then(|sid| guard.session_origin.get(sid))
                                .cloned()
                            {
                                let entry = guard.origin_storage.entry(origin).or_default();
                                if let Some(items) = cmd
                                    .params
                                    .get("arguments")
                                    .and_then(Value::as_array)
                                    .and_then(|args| args.first())
                                    .and_then(|arg| arg.get("value"))
                                    .and_then(Value::as_array)
                                {
                                    for pair in items {
                                        if let Some(arr) = pair.as_array()
                                            && arr.len() == 2
                                            && let (Some(k), Some(v)) =
                                                (arr[0].as_str(), arr[1].as_str())
                                        {
                                            entry.retain(|(existing, _)| existing != k);
                                            entry.push((k.to_owned(), v.to_owned()));
                                        }
                                    }
                                }
                            }
                            return CdpPipeAction::Respond {
                                messages: vec![json!({
                                    "id": id,
                                    "sessionId": cmd.session_id,
                                    "result": { "result": { "type": "boolean", "value": true } }
                                })],
                                close_transport: false,
                            };
                        }
                        if decl.contains("const encoded = Boolean(payload") {
                            return CdpPipeAction::Respond {
                                messages: vec![json!({
                                    "id": id,
                                    "sessionId": cmd.session_id,
                                    "result": { "result": { "type": "boolean", "value": true } }
                                })],
                                close_transport: false,
                            };
                        }
                        if decl.contains("localStorageItems") {
                            let guard = hook_state.lock();
                            let items = cmd
                                .session_id
                                .as_deref()
                                .and_then(|sid| guard.session_origin.get(sid))
                                .and_then(|origin| guard.origin_storage.get(origin))
                                .cloned()
                                .unwrap_or_default();
                            return CdpPipeAction::Respond {
                                messages: vec![json!({
                                    "id": id,
                                    "sessionId": cmd.session_id,
                                    "result": {
                                        "result": {
                                            "type": "object",
                                            "value": { "localStorage": items, "indexedDB": [] }
                                        }
                                    }
                                })],
                                close_transport: false,
                            };
                        }
                        if decl.contains("localStorage") {
                            let guard = hook_state.lock();
                            let origin = cmd
                                .session_id
                                .as_deref()
                                .and_then(|sid| guard.session_origin.get(sid))
                                .cloned()
                                .unwrap_or_else(|| default_origin.to_owned());
                            let items = guard
                                .origin_storage
                                .get(&origin)
                                .cloned()
                                .unwrap_or_else(|| vec![("other_k".to_owned(), "stay".to_owned())]);
                            return CdpPipeAction::Respond {
                                messages: vec![json!({
                                    "id": id,
                                    "sessionId": cmd.session_id,
                                    "result": {
                                        "result": {
                                            "type": "object",
                                            "value": { "origin": origin, "items": items }
                                        }
                                    }
                                })],
                                close_transport: false,
                            };
                        }
                        CdpPipeAction::Forward
                    }
                    _ => CdpPipeAction::Forward,
                }
            },
        ),
    )
    .expect("CertifiedFakeCdpWs starts")
}

async fn reimport_source_off_origin_survives_resume(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    use goodfetch_protocol::page::session::NewSessionParams;
    use goodfetch_protocol::settings::session_source::SessionSource;

    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let state_file1 = params["state_file1"].as_str().unwrap().to_owned();
    let state_file2 = params["state_file2"].as_str().unwrap().to_owned();

    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(settings)).await?;
    let browser = browser_run(&run, &context);

    let fake = start_fake_storage_cdp("https://other1.example");

    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let sessions1 = Sessions::new(
        (Vec::new(), launcher.clone()),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    sessions1.reach(&browser, &context).await?;

    // Session 1: opened from state_file1 with an open page on `https://other1.example`.
    let opened1 = sessions1
        .new_session(
            NewSessionParams {
                run_id: run_id.clone(),
                source: Some(Some(SessionSource::StateFile {
                    path: Some(state_file1.clone()),
                    upload: None,
                    format: None,
                    key: None,
                    domains: None,
                })),
                settings: Map::new(),
            },
            &context,
        )
        .await?;
    let _p1 = sessions1
        .new_page(
            &opened1.session_id,
            &Map::new(),
            &HeldPlace::default(),
            super::PageOpening::own(None),
            &context,
        )
        .await?;

    // Session 2: opened from state_file2 with ZERO open pages (exercises Seat::restore_carried origins.seed).
    let opened2 = sessions1
        .new_session(
            NewSessionParams {
                run_id: run_id.clone(),
                source: Some(Some(SessionSource::StateFile {
                    path: Some(state_file2.clone()),
                    upload: None,
                    format: None,
                    key: None,
                    domains: None,
                })),
                settings: Map::new(),
            },
            &context,
        )
        .await?;

    // Update both state files on disk with updated + newly added off-origin storage.
    std::fs::write(
        &state_file1,
        serde_json::to_vec(&json!({
            "cookies": [{
                "name": "sid",
                "value": "v2",
                "domain": "app1.example",
                "path": "/",
                "expires": -1,
                "httpOnly": false,
                "secure": true,
                "sameSite": "Lax"
            }],
            "origins": [
                {
                    "origin": "https://app1.example",
                    "localStorage": [{ "name": "tok", "value": "v2" }],
                    "indexedDB": [{ "name": "db_reimported", "version": 1, "stores": [] }]
                },
                {
                    "origin": "https://billing1.example",
                    "localStorage": [{ "name": "plan", "value": "pro" }]
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        &state_file2,
        serde_json::to_vec(&json!({
            "cookies": [{
                "name": "sid2",
                "value": "v3",
                "domain": "app2.example",
                "path": "/",
                "expires": -1,
                "httpOnly": false,
                "secure": true,
                "sameSite": "Lax"
            }],
            "origins": [
                {
                    "origin": "https://app2.example",
                    "localStorage": [{ "name": "tok2", "value": "v3" }]
                },
                {
                    "origin": "https://billing2.example",
                    "localStorage": [{ "name": "tier", "value": "enterprise" }]
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let r1 = sessions1
        .reimport_source(&opened1.session_id, None, &context)
        .await?;
    let r2 = sessions1
        .reimport_source(&opened2.session_id, None, &context)
        .await?;
    drop(sessions1);

    // Simulate `run.resume`: reopen both Sessions into a fresh `Sessions` table.
    let sessions2 = Sessions::new(
        (Vec::new(), launcher),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    sessions2.reach(&browser, &context).await?;
    let reopened1 = sessions2
        .index
        .session(&opened1.session_id)
        .expect("s1 reopened");
    let reopened2 = sessions2
        .index
        .session(&opened2.session_id)
        .expect("s2 reopened");
    let s1_durable = reopened1
        .saved_state
        .lock()
        .await
        .last_durable
        .clone()
        .expect("reopened1 last_durable");
    let s2_durable = reopened2
        .saved_state
        .lock()
        .await
        .last_durable
        .clone()
        .expect("reopened2 last_durable");

    let s1_storage = s1_durable.storage_map();
    let s1_json: Value = serde_json::from_slice(&s1_durable.to_bytes().unwrap()).unwrap();
    let s1_idb_origins: Vec<String> = s1_json["indexed_db"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.as_array()?.first()?.as_str().map(str::to_owned))
        .collect();
    let s2_storage = s2_durable.storage_map();

    drop(reopened1);
    drop(reopened2);
    drop(sessions2);
    let_go(&run).await;
    fake.shutdown();

    Ok(json!({
        "reimported1": r1,
        "reimported2": r2,
        "s1_app": s1_storage.get("https://app1.example"),
        "s1_billing": s1_storage.get("https://billing1.example"),
        "s1_other": s1_storage.get("https://other1.example"),
        "s1_idb_origins": s1_idb_origins,
        "s2_app": s2_storage.get("https://app2.example"),
        "s2_billing": s2_storage.get("https://billing2.example"),
    }))
}

#[test]
fn reimport_source_preserves_off_origin_storage_across_resume() {
    let env = TestEnv::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let state_file1 = dir.path().join("state1.json");
    let state_file2 = dir.path().join("state2.json");
    std::fs::write(
        &state_file1,
        serde_json::to_vec(&json!({
            "cookies": [{
                "name": "sid",
                "value": "v1",
                "domain": "app1.example",
                "path": "/",
                "expires": -1,
                "httpOnly": false,
                "secure": true,
                "sameSite": "Lax"
            }],
            "origins": [{
                "origin": "https://app1.example",
                "localStorage": [{ "name": "tok", "value": "v1" }]
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        &state_file2,
        serde_json::to_vec(&json!({
            "cookies": [{
                "name": "sid2",
                "value": "v1",
                "domain": "app2.example",
                "path": "/",
                "expires": -1,
                "httpOnly": false,
                "secure": true,
                "sameSite": "Lax"
            }],
            "origins": [{
                "origin": "https://app2.example",
                "localStorage": [{ "name": "tok2", "value": "v1" }]
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let reply = call_live(
        &env,
        "test.reimport_source_off_origin_survives_resume",
        json!({
            "run_id": "reimport-off-origin",
            "state_file1": state_file1.display().to_string(),
            "state_file2": state_file2.display().to_string(),
        }),
    );
    let r = &reply["result"];
    assert_eq!(r["reimported1"], json!(true), "{reply}");
    assert_eq!(r["reimported2"], json!(true), "{reply}");
    assert_eq!(r["s1_app"], json!([["tok", "v2"]]), "{reply}");
    assert_eq!(r["s1_billing"], json!([["plan", "pro"]]), "{reply}");
    assert_eq!(r["s1_other"], json!([["other_k", "stay"]]), "{reply}");
    assert_eq!(
        r["s1_idb_origins"],
        json!(["https://app1.example"]),
        "{reply}"
    );
    assert_eq!(r["s2_app"], json!([["tok2", "v3"]]), "{reply}");
    assert_eq!(r["s2_billing"], json!([["tier", "enterprise"]]), "{reply}");
}

/// A Session with `egress.local_addresses` behind an `https://` proxy opens
/// cleanly without raising `local_address_unavailable`, because the egress
/// relay chains `https://` upstream proxies inside TLS (ADR 0044, #3753).
/// Covers: `story:4-48`
#[test]
fn a_session_with_local_addresses_behind_an_https_proxy_opens() {
    let env = TestEnv::new();
    let version = ProductVersion::parse("1.4.0").unwrap();

    let [started, opened, finished] = scripted_calls_with_settings(
        &env,
        &version,
        &json!({ "browser": { "headless": false } }),
        [
            (
                "run.start",
                json!({
                    "run_id": "https-proxy-local-address",
                    "settings": {
                        "egress": { "local_addresses": ["127.0.0.1"] },
                        "proxy": { "server": "https://proxy.test:8443" },
                        "network": { "resolve": { "proxy.test": ["192.31.196.1"] } },
                    },
                }),
            ),
            (
                "run.new_session",
                json!({ "run_id": "https-proxy-local-address" }),
            ),
            (
                "run.finish",
                json!({ "run_id": "https-proxy-local-address" }),
            ),
        ],
    );

    assert_eq!(started["error"], Value::Null, "{started}");
    assert_eq!(opened["error"], Value::Null, "{opened}");
    assert_eq!(
        opened["result"]["session_id"],
        json!("https-proxy-local-address.session-1"),
        "{opened}"
    );
    assert_eq!(finished["error"], Value::Null, "{finished}");
}

async fn read_effect_journal_rows(
    run: &RunParts,
) -> Result<Vec<(String, String, Option<String>)>, CallError> {
    let rows = run
        .state
        .read(|connection| {
            let mut stmt = connection
                .prepare("SELECT key, state, first_command FROM effect_journal ORDER BY entry")?;
            let mapped = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            mapped.collect::<Result<Vec<_>, _>>()
        })
        .await
        .expect("read effect_journal");
    Ok(rows)
}

async fn borrowed_reopen_reject_effect_journal(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    let run1_id = RunId::parse(params["run1_id"].as_str().unwrap()).unwrap();
    let run2_id = RunId::parse(params["run2_id"].as_str().unwrap()).unwrap();
    let run1 = context
        .runs()
        .live(run1_id.clone())
        .await
        .expect("run1 live");
    let run2 = context
        .runs()
        .live(run2_id.clone())
        .await
        .expect("run2 live");
    let browser1 = browser_run(&run1, &context);
    let browser2 = browser_run(&run2, &context);

    let shared_url = "ws://127.0.0.1:1/devtools/browser/reopen-effect-shared";
    let borrowed_resolved = || borrowed_resolved_for(shared_url, false);

    let recorder = table();
    recorder
        .record(
            &browser1,
            super::SessionRow::opened(1, super::IdentitySeed(21)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &borrowed_resolved(),
            None,
            &context,
        )
        .await?;
    recorder
        .record(
            &browser2,
            super::SessionRow::opened(1, super::IdentitySeed(22)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &borrowed_resolved(),
            None,
            &context,
        )
        .await?;
    drop(recorder);

    let reopened = table();
    reopened.reach(&browser1, &context).await?;
    reopened.reach(&browser2, &context).await?;

    let s2 = super::session_id(&run2_id, 1);
    let s2_reopen_err = reopened
        .index
        .session(&s2)
        .and_then(|open| open.reopen_failed.get().map(|e| e.code().to_owned()));

    let r1_effects = read_effect_journal_rows(&run1).await?;
    let r2_effects = read_effect_journal_rows(&run2).await?;
    drop(reopened);

    Ok(json!({
        "s2_reopen_err": s2_reopen_err,
        "r1_effects": r1_effects,
        "r2_effects": r2_effects,
    }))
}

#[test]
fn borrowed_browser_reopen_rejection_does_not_mark_open_effects_sent() {
    let env = TestEnv::new();
    let [start1, start2, eff1, eff2, checked, fin1, fin2] = calls(
        &env,
        [
            (
                "run.start",
                json!({
                    "run_id": "borrowed-reopen-eff-r1",
                    "settings": { "browser": { "headless": false } },
                }),
            ),
            (
                "run.start",
                json!({
                    "run_id": "borrowed-reopen-eff-r2",
                    "settings": { "browser": { "headless": false } },
                }),
            ),
            (
                "effect.open",
                json!({ "run_id": "borrowed-reopen-eff-r1", "key": "e1" }),
            ),
            (
                "effect.open",
                json!({ "run_id": "borrowed-reopen-eff-r2", "key": "e2" }),
            ),
            (
                "test.borrowed_reopen_reject_effect_journal",
                json!({
                    "run1_id": "borrowed-reopen-eff-r1",
                    "run2_id": "borrowed-reopen-eff-r2",
                }),
            ),
            ("run.finish", json!({ "run_id": "borrowed-reopen-eff-r1" })),
            ("run.finish", json!({ "run_id": "borrowed-reopen-eff-r2" })),
        ],
    );
    assert_eq!(start1["error"], Value::Null, "{start1}");
    assert_eq!(start2["error"], Value::Null, "{start2}");
    assert_eq!(eff1["result"]["answer"], json!("perform"), "{eff1}");
    assert_eq!(eff2["result"]["answer"], json!("perform"), "{eff2}");
    assert_eq!(checked["error"], Value::Null, "{checked}");
    assert_eq!(fin1["error"], Value::Null, "{fin1}");
    assert_eq!(fin2["error"], Value::Null, "{fin2}");

    let r = &checked["result"];
    assert_eq!(r["s2_reopen_err"], json!("browser_borrowed"), "{checked}");
    assert_eq!(
        r["r1_effects"],
        json!([["e1", "sent", "borrowed_browser"]]),
        "{checked}"
    );
    assert_eq!(r["r2_effects"], json!([["e2", "open", null]]), "{checked}");
}

#[expect(
    clippy::disallowed_types,
    reason = "unit test serves loopback /json/version HTTP discovery for CertifiedFakeCdpWs (ADR 0060)"
)]
async fn serve_http_discovery(
    listener: tokio::net::TcpListener,
    ws_url: String,
    stop: tokio_util::sync::CancellationToken,
) {
    use tokio::io::AsyncReadExt as _;
    loop {
        let stream = tokio::select! {
            () = stop.cancelled() => return,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(_) => return,
            }
        };
        let ws_url = ws_url.clone();
        tokio::spawn(async move {
            let mut stream = stream;
            let mut buf = [0_u8; 2048];
            let _ = stream.read(&mut buf).await;
            let body = json!({
                "Browser": "Chrome/130.0.0.0",
                "Protocol-Version": "1.3",
                "webSocketDebuggerUrl": ws_url,
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "unit test binds loopback /json/version HTTP discovery listener (ADR 0060)"
)]
async fn borrowed_http_discovery_reopen_ops(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    use goodfetch_protocol::page::storage::NewCookie;
    use goodfetch_test_support::{CdpPipeAction, RecordedCdpCommand};

    let run1_id = RunId::parse(params["run1_id"].as_str().unwrap()).unwrap();
    let run2_id = RunId::parse(params["run2_id"].as_str().unwrap()).unwrap();
    let run3_id = RunId::parse(params["run3_id"].as_str().unwrap()).unwrap();
    let run1 = context
        .runs()
        .live(run1_id.clone())
        .await
        .expect("run1 live");
    let run2 = context
        .runs()
        .live(run2_id.clone())
        .await
        .expect("run2 live");
    let run3 = context
        .runs()
        .live(run3_id.clone())
        .await
        .expect("run3 live");
    let browser1 = browser_run(&run1, &context);
    let browser2 = browser_run(&run2, &context);
    let browser3 = browser_run(&run3, &context);

    let touched_methods = Arc::new(crate::sync::Mutex::new(Vec::<String>::new()));
    let hook_methods = Arc::clone(&touched_methods);
    let fake_conflict = CertifiedFakeCdpWs::start_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(
            move |cmd: &RecordedCdpCommand, _fake: &mut CertifiedFakeCdp| {
                if matches!(
                    cmd.method.as_str(),
                    "Storage.getCookies"
                        | "Storage.setCookies"
                        | "Storage.clearCookies"
                        | "Network.deleteCookies"
                        | "Target.createTarget"
                ) {
                    hook_methods.lock().push(cmd.method.clone());
                }
                CdpPipeAction::Forward
            },
        ),
    )
    .expect("CertifiedFakeCdpWs conflict starts");

    let fake_free = CertifiedFakeCdpWs::start_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(|cmd: &RecordedCdpCommand, _fake: &mut CertifiedFakeCdp| {
            if let Some(id) = cmd.id
                && cmd.method == "Storage.getCookies"
            {
                return CdpPipeAction::Respond {
                    messages: vec![json!({ "id": id, "result": { "cookies": [] } })],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    )
    .expect("CertifiedFakeCdpWs free starts");

    let stop = tokio_util::sync::CancellationToken::new();
    let listener_conflict = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind conflict discovery listener");
    let http_conflict_url = format!("http://{}", listener_conflict.local_addr().unwrap());
    let discovery_conflict = tokio::spawn(serve_http_discovery(
        listener_conflict,
        fake_conflict.url().to_owned(),
        stop.clone(),
    ));

    let listener_free = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind free discovery listener");
    let http_free_url = format!("http://{}", listener_free.local_addr().unwrap());
    let discovery_free = tokio::spawn(serve_http_discovery(
        listener_free,
        fake_free.url().to_owned(),
        stop.clone(),
    ));

    let make_resolved = |url: &str| borrowed_resolved_for(url, false);

    let recorder = table();
    recorder
        .record(
            &browser1,
            super::SessionRow::opened(1, super::IdentitySeed(31)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &make_resolved(fake_conflict.url()),
            None,
            &context,
        )
        .await?;
    recorder
        .record(
            &browser2,
            super::SessionRow::opened(1, super::IdentitySeed(32)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &make_resolved(&http_conflict_url),
            None,
            &context,
        )
        .await?;
    recorder
        .record(
            &browser3,
            super::SessionRow::opened(1, super::IdentitySeed(33)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &make_resolved(&http_free_url),
            None,
            &context,
        )
        .await?;
    drop(recorder);

    let reopened = table();
    reopened.reach(&browser1, &context).await?;
    reopened.reach(&browser2, &context).await?;
    reopened.reach(&browser3, &context).await?;

    let s2 = super::session_id(&run2_id, 1);
    let s3 = super::session_id(&run3_id, 1);

    let r2_effects_before = read_effect_journal_rows(&run2).await?;
    let r3_effects_before = read_effect_journal_rows(&run3).await?;

    let s2_get_err = reopened
        .get_cookies(&s2, &context)
        .await
        .err()
        .map(|e| e.code().to_owned());
    let s2_add_err = reopened
        .add_cookies(
            &s2,
            vec![NewCookie {
                name: "x".to_owned(),
                value: "1".to_owned(),
                url: None,
                domain: Some("example.test".to_owned()),
                path: Some("/".to_owned()),
                expires: None,
                http_only: None,
                secure: None,
                same_site: None,
            }],
            &context,
        )
        .await
        .err()
        .map(|e| e.code().to_owned());
    let s2_clear_err = reopened
        .clear_cookies(&s2, true, |_| true, &context)
        .await
        .err()
        .map(|e| e.code().to_owned());
    let s2_page_err = reopened
        .new_page(
            &s2,
            &Map::new(),
            &HeldPlace::default(),
            super::PageOpening::own(None),
            &context,
        )
        .await
        .err()
        .map(|e| e.code().to_owned());
    let s2_reopen_failed_after = reopened
        .index
        .session(&s2)
        .and_then(|open| open.reopen_failed.get().map(|e| e.code().to_owned()));
    let r2_effects_after = read_effect_journal_rows(&run2).await?;
    let conflict_touched = touched_methods.lock().clone();

    let s3_get_ok = reopened.get_cookies(&s3, &context).await.is_ok();
    let r3_effects_after = read_effect_journal_rows(&run3).await?;

    drop(reopened);
    stop.cancel();
    let _ = discovery_conflict.await;
    let _ = discovery_free.await;
    fake_conflict.shutdown();
    fake_free.shutdown();

    Ok(json!({
        "r2_effects_before": r2_effects_before,
        "r2_effects_after": r2_effects_after,
        "s2_get_err": s2_get_err,
        "s2_add_err": s2_add_err,
        "s2_clear_err": s2_clear_err,
        "s2_page_err": s2_page_err,
        "s2_reopen_failed_after": s2_reopen_failed_after,
        "conflict_touched": conflict_touched,
        "r3_effects_before": r3_effects_before,
        "s3_get_ok": s3_get_ok,
        "r3_effects_after": r3_effects_after,
    }))
}

#[test]
fn borrowed_http_discovery_reopen_claims_on_cookie_ops_and_locks_out_on_conflict() {
    let env = TestEnv::new();
    let [
        start1,
        start2,
        start3,
        eff2,
        eff3,
        checked,
        fin1,
        fin2,
        fin3,
    ] = calls_on(
        &env,
        [
            (
                "run.start",
                json!({
                    "run_id": "borrowed-http-disc-r1",
                    "settings": { "browser": { "headless": false } },
                }),
            ),
            (
                "run.start",
                json!({
                    "run_id": "borrowed-http-disc-r2",
                    "settings": { "browser": { "headless": false } },
                }),
            ),
            (
                "run.start",
                json!({
                    "run_id": "borrowed-http-disc-r3",
                    "settings": { "browser": { "headless": false } },
                }),
            ),
            (
                "effect.open",
                json!({ "run_id": "borrowed-http-disc-r2", "key": "e2" }),
            ),
            (
                "effect.open",
                json!({ "run_id": "borrowed-http-disc-r3", "key": "e3" }),
            ),
            (
                "test.borrowed_http_discovery_reopen_ops",
                json!({
                    "run1_id": "borrowed-http-disc-r1",
                    "run2_id": "borrowed-http-disc-r2",
                    "run3_id": "borrowed-http-disc-r3",
                }),
            ),
            ("run.finish", json!({ "run_id": "borrowed-http-disc-r1" })),
            ("run.finish", json!({ "run_id": "borrowed-http-disc-r2" })),
            ("run.finish", json!({ "run_id": "borrowed-http-disc-r3" })),
        ],
        false,
    );
    assert_eq!(start1["error"], Value::Null, "{start1}");
    assert_eq!(start2["error"], Value::Null, "{start2}");
    assert_eq!(start3["error"], Value::Null, "{start3}");
    assert_eq!(eff2["result"]["answer"], json!("perform"), "{eff2}");
    assert_eq!(eff3["result"]["answer"], json!("perform"), "{eff3}");
    assert_eq!(checked["error"], Value::Null, "{checked}");
    assert_eq!(fin1["error"], Value::Null, "{fin1}");
    assert_eq!(fin2["error"], Value::Null, "{fin2}");
    assert_eq!(fin3["error"], Value::Null, "{fin3}");

    let r = &checked["result"];
    assert_eq!(
        r["r2_effects_before"],
        json!([["e2", "open", null]]),
        "{checked}"
    );
    assert_eq!(r["s2_get_err"], json!("browser_borrowed"), "{checked}");
    assert_eq!(r["s2_add_err"], json!("browser_borrowed"), "{checked}");
    assert_eq!(r["s2_clear_err"], json!("browser_borrowed"), "{checked}");
    assert_eq!(r["s2_page_err"], json!("browser_borrowed"), "{checked}");
    assert_eq!(
        r["s2_reopen_failed_after"],
        json!("browser_borrowed"),
        "{checked}"
    );
    assert_eq!(r["conflict_touched"], json!([]), "{checked}");
    assert_eq!(
        r["r2_effects_after"],
        json!([["e2", "open", null]]),
        "{checked}"
    );

    assert_eq!(
        r["r3_effects_before"],
        json!([["e3", "open", null]]),
        "{checked}"
    );
    assert_eq!(r["s3_get_ok"], json!(true), "{checked}");
    assert_eq!(
        r["r3_effects_after"],
        json!([["e3", "sent", "borrowed_browser"]]),
        "{checked}"
    );
}

#[expect(
    clippy::disallowed_types,
    reason = "unit test binds loopback /json/version HTTP discovery listener (ADR 0060)"
)]
async fn borrowed_http_discovery_reopen_concurrent_race(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    use goodfetch_test_support::{CdpPipeAction, RecordedCdpCommand};

    let run1_id = RunId::parse(params["run1_id"].as_str().unwrap()).unwrap();
    let run2_id = RunId::parse(params["run2_id"].as_str().unwrap()).unwrap();
    let run3_id = RunId::parse(params["run3_id"].as_str().unwrap()).unwrap();
    let run1 = context
        .runs()
        .live(run1_id.clone())
        .await
        .expect("run1 live");
    let run2 = context
        .runs()
        .live(run2_id.clone())
        .await
        .expect("run2 live");
    let run3 = context
        .runs()
        .live(run3_id.clone())
        .await
        .expect("run3 live");
    let (browser1, browser2, browser3) = (
        browser_run(&run1, &context),
        browser_run(&run2, &context),
        browser_run(&run3, &context),
    );
    let fake = CertifiedFakeCdpWs::start_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(|cmd: &RecordedCdpCommand, _fake: &mut CertifiedFakeCdp| {
            if let Some(id) = cmd.id
                && cmd.method == "Storage.getCookies"
            {
                return CdpPipeAction::Respond {
                    messages: vec![json!({ "id": id, "result": { "cookies": [] } })],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    )
    .expect("CertifiedFakeCdpWs starts");
    let stop = tokio_util::sync::CancellationToken::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind discovery listener");
    let http_url = format!("http://{}", listener.local_addr().unwrap());
    let discovery = tokio::spawn(serve_http_discovery(
        listener,
        fake.url().to_owned(),
        stop.clone(),
    ));
    let recorder = table();
    recorder
        .record(
            &browser1,
            super::SessionRow::opened(1, super::IdentitySeed(41)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &borrowed_resolved_for(fake.url(), false),
            None,
            &context,
        )
        .await?;
    recorder
        .record(
            &browser2,
            super::SessionRow::opened(1, super::IdentitySeed(42)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &borrowed_resolved_for(&http_url, false),
            None,
            &context,
        )
        .await?;
    recorder
        .record(
            &browser3,
            super::SessionRow::opened(1, super::IdentitySeed(43)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &borrowed_resolved_for(&http_url, false),
            None,
            &context,
        )
        .await?;
    drop(recorder);
    let reopened = table();
    reopened.reach(&browser1, &context).await?;
    reopened.reach(&browser2, &context).await?;
    reopened.reach(&browser3, &context).await?;
    let s1 = super::session_id(&run1_id, 1);
    let s2 = super::session_id(&run2_id, 1);
    let s3 = super::session_id(&run3_id, 1);
    let s2_open = reopened.index.session(&s2).expect("s2 indexed");
    // Open the seat before holding `borrowed_claim_lock` so I/O is finished
    // and the current_thread FIFO ordering across `t1`, `releaser`, and `t2`
    // is exact on the Session's real borrowed-browser claim lock:
    // 1. `t1` runs first while `s1` still holds the claim, fails with
    //    `browser_borrowed`, latches `reopen_failed`, and closes `s2`'s seat.
    // 2. `releaser` runs strictly between `t1` and `t2` and releases `s1`'s
    //    claim, making the browser free.
    // 3. `t2` acquires `borrowed_claim_lock` after the browser is free and
    //    must still observe `reopen_failed` without reclaiming or leaking
    //    effects, leaving `s3` free to claim the browser.
    s2_open.seat.open().await.expect("seat open");
    let claim_guard = s2_open.borrowed_claim_lock.lock().await;
    let (r_t1, ctx_t1, s2_t1) = (reopened.clone(), context.clone(), s2.clone());
    let t1 = tokio::spawn(async move { r_t1.get_cookies(&s2_t1, &ctx_t1).await });
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    let (r_rel, s1_rel, s2_rel) = (reopened.clone(), s1.clone(), Arc::clone(&s2_open));
    let releaser = tokio::spawn(async move {
        let _claim = s2_rel.borrowed_claim_lock.lock().await;
        if let Some(open1) = r_rel.index.session(&s1_rel) {
            r_rel.release_borrowed_browser_key(&open1);
        }
    });
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    let (r_t2, ctx_t2, s2_t2) = (reopened.clone(), context.clone(), s2.clone());
    let t2 = tokio::spawn(async move { r_t2.get_cookies(&s2_t2, &ctx_t2).await });
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    drop(claim_guard);
    let (res1, _, res2) = tokio::join!(t1, releaser, t2);
    let t1_err = res1.unwrap().err().map(|e| e.code().to_owned());
    let t2_err = res2.unwrap().err().map(|e| e.code().to_owned());
    let s2_reopen_failed = s2_open.reopen_failed.get().map(|e| e.code().to_owned());
    let s2_has_key = s2_open.borrowed_browser_key.lock().is_some();
    let s2_has_ext_driver = s2_open.external_driver.initialized();
    let r2_effects_after = read_effect_journal_rows(&run2).await?;
    let s3_get_ok = reopened.get_cookies(&s3, &context).await.is_ok();
    drop(reopened);
    stop.cancel();
    let _ = discovery.await;
    fake.shutdown();
    Ok(json!({
        "t1_err": t1_err,
        "t2_err": t2_err,
        "s2_reopen_failed": s2_reopen_failed,
        "s2_has_key": s2_has_key,
        "s2_has_ext_driver": s2_has_ext_driver,
        "r2_effects_after": r2_effects_after,
        "s3_get_ok": s3_get_ok,
    }))
}

#[test]
fn borrowed_http_discovery_reopen_concurrent_ops_do_not_leak_claim_or_effects() {
    let env = TestEnv::new();
    let [start1, start2, start3, eff2, checked, fin1, fin2, fin3] = calls_on(
        &env,
        [
            (
                "run.start",
                json!({
                    "run_id": "borrowed-http-race-r1",
                    "settings": { "browser": { "headless": false } },
                }),
            ),
            (
                "run.start",
                json!({
                    "run_id": "borrowed-http-race-r2",
                    "settings": { "browser": { "headless": false } },
                }),
            ),
            (
                "run.start",
                json!({
                    "run_id": "borrowed-http-race-r3",
                    "settings": { "browser": { "headless": false } },
                }),
            ),
            (
                "effect.open",
                json!({ "run_id": "borrowed-http-race-r2", "key": "e2" }),
            ),
            (
                "test.borrowed_http_discovery_reopen_concurrent_race",
                json!({
                    "run1_id": "borrowed-http-race-r1",
                    "run2_id": "borrowed-http-race-r2",
                    "run3_id": "borrowed-http-race-r3",
                }),
            ),
            ("run.finish", json!({ "run_id": "borrowed-http-race-r1" })),
            ("run.finish", json!({ "run_id": "borrowed-http-race-r2" })),
            ("run.finish", json!({ "run_id": "borrowed-http-race-r3" })),
        ],
        false,
    );
    assert_eq!(start1["error"], Value::Null, "{start1}");
    assert_eq!(start2["error"], Value::Null, "{start2}");
    assert_eq!(start3["error"], Value::Null, "{start3}");
    assert_eq!(eff2["result"]["answer"], json!("perform"), "{eff2}");
    assert_eq!(checked["error"], Value::Null, "{checked}");
    assert_eq!(fin1["error"], Value::Null, "{fin1}");
    assert_eq!(fin2["error"], Value::Null, "{fin2}");
    assert_eq!(fin3["error"], Value::Null, "{fin3}");

    let r = &checked["result"];
    assert_eq!(r["t1_err"], json!("browser_borrowed"), "{checked}");
    assert_eq!(r["t2_err"], json!("browser_borrowed"), "{checked}");
    assert_eq!(
        r["s2_reopen_failed"],
        json!("browser_borrowed"),
        "{checked}"
    );
    assert_eq!(r["s2_has_key"], json!(false), "{checked}");
    assert_eq!(r["s2_has_ext_driver"], json!(false), "{checked}");
    assert_eq!(
        r["r2_effects_after"],
        json!([["e2", "open", null]]),
        "{checked}"
    );
    assert_eq!(r["s3_get_ok"], json!(true), "{checked}");
}

async fn reimport_source_additive_merge(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    use goodfetch_protocol::page::session::NewSessionParams;
    use goodfetch_protocol::settings::session_source::SessionSource;

    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let state_file = params["state_file"].as_str().unwrap().to_owned();

    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(settings)).await?;
    let browser = browser_run(&run, &context);

    let fake = start_fake_storage_cdp("https://other.example");

    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let sessions1 = Sessions::new(
        (Vec::new(), launcher.clone()),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    sessions1.reach(&browser, &context).await?;

    let opened = sessions1
        .new_session(
            NewSessionParams {
                run_id: run_id.clone(),
                source: Some(Some(SessionSource::StateFile {
                    path: Some(state_file.clone()),
                    upload: None,
                    format: None,
                    key: None,
                    domains: None,
                })),
                settings: Map::new(),
            },
            &context,
        )
        .await?;
    let _page_on_b = sessions1
        .new_page(
            &opened.session_id,
            &Map::new(),
            &HeldPlace::default(),
            super::PageOpening::own(None),
            &context,
        )
        .await?;

    // Re-import only updates `tok` and adds `role` on off-origin A, omitting
    // pre-existing key `prefs` (which `WRITE_STORAGE` preserves via `setItem`).
    std::fs::write(
        &state_file,
        serde_json::to_vec(&json!({
            "cookies": [{
                "name": "sid",
                "value": "v2",
                "domain": "app.example",
                "path": "/",
                "expires": -1,
                "httpOnly": false,
                "secure": true,
                "sameSite": "Lax"
            }],
            "origins": [{
                "origin": "https://app.example",
                "localStorage": [
                    { "name": "tok", "value": "v2" },
                    { "name": "role", "value": "admin" }
                ]
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let reimported = sessions1
        .reimport_source(&opened.session_id, None, &context)
        .await?;
    drop(sessions1);

    let sessions2 = Sessions::new(
        (Vec::new(), launcher),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    sessions2.reach(&browser, &context).await?;
    let reopened = sessions2
        .index
        .session(&opened.session_id)
        .expect("reopened");
    let durable_map = reopened
        .saved_state
        .lock()
        .await
        .last_durable
        .as_ref()
        .expect("reopened last_durable")
        .storage_map();
    let latest_map = reopened
        .saved_state
        .lock()
        .await
        .latest_observation
        .storage_map();

    drop(reopened);
    drop(sessions2);
    let_go(&run).await;
    fake.shutdown();

    Ok(json!({
        "reimported": reimported,
        "durable_app": durable_map.get("https://app.example"),
        "latest_app": latest_map.get("https://app.example"),
        "durable_other": durable_map.get("https://other.example"),
    }))
}

#[test]
fn reimport_source_merges_off_origin_storage_additively_by_key() {
    let env = TestEnv::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let state_file = dir.path().join("state.json");
    std::fs::write(
        &state_file,
        serde_json::to_vec(&json!({
            "cookies": [{
                "name": "sid",
                "value": "v1",
                "domain": "app.example",
                "path": "/",
                "expires": -1,
                "httpOnly": false,
                "secure": true,
                "sameSite": "Lax"
            }],
            "origins": [{
                "origin": "https://app.example",
                "localStorage": [
                    { "name": "tok", "value": "v1" },
                    { "name": "prefs", "value": "dark" }
                ]
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let reply = call_live(
        &env,
        "test.reimport_source_additive_merge",
        json!({
            "run_id": "reimport-additive-merge",
            "state_file": state_file.display().to_string(),
        }),
    );
    let r = &reply["result"];
    assert_eq!(r["reimported"], json!(true), "{reply}");
    assert_eq!(
        r["durable_app"],
        json!([["tok", "v2"], ["prefs", "dark"], ["role", "admin"]]),
        "{reply}"
    );
    assert_eq!(
        r["latest_app"],
        json!([["tok", "v2"], ["prefs", "dark"], ["role", "admin"]]),
        "{reply}"
    );
    assert_eq!(r["durable_other"], json!([["other_k", "stay"]]), "{reply}");
}

const CHARSET_REFETCHER_CANCEL_AND_REFUSALS: Operation = Operation {
    name: "test.charset_refetcher_cancel_and_refusals",
    description: "Exercises Refetcher::verify cancel-before-send, denied Permit, broken proxy store, and active navigation deadline.",
    ..STOPPED_OPEN
};

async fn charset_refetcher_cancel_and_refusals(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    use goodfetch_sync::{AtomicUsize, Ordering};

    use goodfetch_counted_work::Row;
    use goodfetch_engine::deadline::Deadline;
    use goodfetch_protocol::page::SitePreference;
    use goodfetch_protocol::page::session::NewSessionParams;
    use goodfetch_protocol::settings::TIMEOUT_NAVIGATION;
    use goodfetch_test_support::{CdpPipeAction, RecordedCdpCommand};
    use tokio::sync::Notify;

    use super::charset_refetch::Refetcher;
    use crate::interception::{CharsetExpected, CharsetRefetch, CharsetVerification};

    #[derive(Debug)]
    struct BlockingGate {
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }

    impl NavigationGate for BlockingGate {
        fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
            let entered = Arc::clone(&self.entered);
            let release = Arc::clone(&self.release);
            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                Ok(Permit::unlimited())
            })
        }

        fn sending<'a>(&'a self, _url: &'a str) -> Sending<'a> {
            Box::pin(async {})
        }

        fn judge_document<'a>(
            &'a self,
            _response: &'a DocumentResponse<'a>,
        ) -> DocumentJudgment<'a> {
            Box::pin(std::future::ready(Ok(())))
        }

        fn reads_document_body(&self) -> bool {
            false
        }
    }

    #[derive(Debug)]
    struct DenyGate;

    impl NavigationGate for DenyGate {
        fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
            Box::pin(async {
                Err(crate::page_value::Refusal::Preference {
                    reason: SitePreference::RobotsTxt,
                    message: "disallowed by robots.txt".to_owned(),
                })
            })
        }

        fn sending<'a>(&'a self, _url: &'a str) -> Sending<'a> {
            Box::pin(async {})
        }

        fn judge_document<'a>(
            &'a self,
            _response: &'a DocumentResponse<'a>,
        ) -> DocumentJudgment<'a> {
            Box::pin(std::future::ready(Ok(())))
        }

        fn reads_document_body(&self) -> bool {
            false
        }
    }

    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let run = context.runs().live(run_id.clone()).await.expect("run live");
    let browser = browser_run(&run, &context);
    let continues = Arc::new(AtomicUsize::new(0));
    let continues_hook = Arc::clone(&continues);
    let pause_seq = Arc::new(AtomicUsize::new(0));
    let pause_hook = Arc::clone(&pause_seq);

    let fake = CertifiedFakeCdpWs::start_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(
            move |cmd: &RecordedCdpCommand, fake: &mut CertifiedFakeCdp| {
                let Some(id) = cmd.id else {
                    return CdpPipeAction::Forward;
                };
                match cmd.method.as_str() {
                    "Page.navigate" => {
                        let sid = cmd.session_id.as_deref().unwrap_or_default();
                        let frame_id = fake
                            .frame_id_for_session(sid)
                            .unwrap_or("TARGET-1")
                            .to_owned();
                        let raw_url = cmd
                            .params
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or("about:blank");
                        let n = pause_hook.fetch_add(1, Ordering::AcqRel) + 1;
                        CdpPipeAction::Respond {
                            messages: vec![
                                json!({
                                    "id": id,
                                    "sessionId": cmd.session_id,
                                    "result": {
                                        "frameId": frame_id,
                                        "loaderId": format!("loader-{n}")
                                    }
                                }),
                                json!({
                                    "method": "Fetch.requestPaused",
                                    "sessionId": cmd.session_id,
                                    "params": {
                                        "requestId": format!("paused-{n}"),
                                        "request": {
                                            "url": raw_url,
                                            "method": "GET",
                                            "headers": {},
                                            "initialPriority": "VeryHigh",
                                            "referrerPolicy": "strict-origin-when-cross-origin"
                                        },
                                        "frameId": frame_id,
                                        "resourceType": "Document",
                                        "networkId": format!("net-{n}")
                                    }
                                }),
                            ],
                            close_transport: false,
                        }
                    }
                    "Fetch.continueRequest" => {
                        continues_hook.fetch_add(1, Ordering::AcqRel);
                        CdpPipeAction::Forward
                    }
                    _ => CdpPipeAction::Forward,
                }
            },
        ),
    )
    .expect("fake cdp ws");

    let sessions = Sessions::new(
        (Vec::new(), Launcher::cdp_endpoint(fake.url(), None)),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    sessions.reach(&browser, &context).await?;
    let opened = sessions
        .new_session(
            NewSessionParams {
                run_id: run_id.clone(),
                source: None,
                settings: Map::new(),
            },
            &context,
        )
        .await?;
    let page_opened = sessions
        .new_page(
            &opened.session_id,
            &Map::new(),
            &HeldPlace::default(),
            super::PageOpening::own(None),
            &context,
        )
        .await?;
    let open_session = sessions
        .index
        .session(&opened.session_id)
        .expect("open session");
    let open_page = sessions.page_raw(&page_opened.page_id).expect("open page");
    let steps = open_page.owner.engine_requests().expect("engine requests");
    let expected = CharsetExpected {
        url: "https://site.test/doc",
        status: 200,
        body: b"body",
    };

    // 1. Cancel originating navigation while verification is blocked on a site Permit.
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    open_page
        .driver
        .replace_value(PageValue::gate_only(BlockingGate {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        }));
    let refetcher = Refetcher::of(
        Arc::downgrade(&open_session),
        open_page.owner.subscribe_page_id(),
        &opened.session_id,
        &open_page.driver,
        &browser,
    );
    let dl = Deadline::argument(&TIMEOUT_NAVIGATION, 5_000).expect("deadline");
    let waiting = open_page.driver.navigation_waiting(Some(&dl));
    let cancel_nav = open_page.driver.watch_navigation();
    let cancel_outcome = {
        let mut verify_fut = Box::pin(refetcher.verify(expected, &steps, cancel_nav));
        tokio::select! {
            _ = &mut verify_fut => panic!("verify must wait on BlockingGate"),
            () = entered.notified() => {}
        }
        // Dropping `NavigationCall` simulates cancelled `page.goto` while Run & page remain open.
        drop(waiting);
        verify_fut.await
    };
    let cancel_abandoned = matches!(cancel_outcome, CharsetVerification::Abandoned);

    // 2. Denied site Permit (`DenyGate`) through Refetcher -> 0 sends, 0 Usage, 0 C5.charset_refetches.
    open_page
        .driver
        .replace_value(PageValue::gate_only(DenyGate));
    let deny_nav = open_page.driver.watch_navigation();
    let deny_code = match refetcher.verify(expected, &steps, deny_nav).await {
        CharsetVerification::Failed(error) => error.code().to_owned(),
        _ => "unexpected".to_owned(),
    };

    // 3. Active navigation remaining deadline exhausted before sending -> `deadline_exceeded`.
    open_page.driver.replace_value(PageValue::empty());
    let short_dl = Deadline::argument(&TIMEOUT_NAVIGATION, 25).expect("short deadline");
    let spent_driver = open_page.driver.having_spent(Duration::from_millis(25));
    let expired_waiting = spent_driver.navigation_waiting(Some(&short_dl));
    let expired_nav = open_page.driver.watch_navigation();
    let deadline_code = match refetcher.verify(expected, &steps, expired_nav).await {
        CharsetVerification::Failed(error) => error.code().to_owned(),
        _ => "unexpected".to_owned(),
    };
    drop(expired_waiting);

    // 3b. Pre-abandoned Request-stage guard (even after a NEW `page.goto` started) ->
    //     `Abandoned` immediately with 0 sends, 0 Usage, 0 C5.charset_refetches.
    let stale_waiting = open_page.driver.navigation_waiting(Some(&dl));
    let stale_nav = open_page.driver.watch_navigation();
    drop(stale_waiting);
    let _superseding = open_page.driver.navigation_started();
    let new_waiting = open_page.driver.navigation_waiting(Some(&dl));
    let stale_abandoned = matches!(
        refetcher.verify(expected, &steps, stale_nav).await,
        CharsetVerification::Abandoned
    );
    drop(new_waiting);

    // 4. Broken proxy store (`run_state_unavailable`) through Refetcher -> 0 sends, 0 Usage, 0 C5.charset_refetches.
    let proxy_opened = sessions
        .new_session(
            NewSessionParams {
                run_id: run_id.clone(),
                source: None,
                settings: serde_json::from_value(json!({
                    "proxy": { "server": "http://127.0.0.1:3128", "username": "broken-refetch" }
                }))
                .unwrap(),
            },
            &context,
        )
        .await?;
    let proxy_page_opened = sessions
        .new_page(
            &proxy_opened.session_id,
            &Map::new(),
            &HeldPlace::default(),
            super::PageOpening::own(None),
            &context,
        )
        .await?;
    let proxy_open_session = sessions
        .index
        .session(&proxy_opened.session_id)
        .expect("proxy session");
    let proxy_page = sessions
        .page_raw(&proxy_page_opened.page_id)
        .expect("proxy page");
    let proxy_steps = proxy_page
        .owner
        .engine_requests()
        .expect("proxy engine requests");
    let proxy_refetcher = Refetcher::of(
        Arc::downgrade(&proxy_open_session),
        proxy_page.owner.subscribe_page_id(),
        &proxy_opened.session_id,
        &proxy_page.driver,
        &browser,
    );
    let proxy_nav = proxy_page.driver.watch_navigation();
    let proxy_code = match proxy_refetcher
        .verify(expected, &proxy_steps, proxy_nav)
        .await
    {
        CharsetVerification::Failed(error) => error.code().to_owned(),
        _ => "unexpected".to_owned(),
    };

    let charset_refetches = browser
        .identity
        .metrics()
        .counted_work()
        .read(Row::CharsetRefetches);
    let sent_continues = continues.load(Ordering::Acquire);

    drop((
        proxy_page,
        proxy_open_session,
        open_page,
        open_session,
        sessions,
    ));
    fake.shutdown();

    Ok(json!({
        "cancel_abandoned": cancel_abandoned,
        "stale_abandoned": stale_abandoned,
        "deny_code": deny_code,
        "deadline_code": deadline_code,
        "proxy_code": proxy_code,
        "charset_refetches": charset_refetches,
        "sent_continues": sent_continues,
    }))
}

#[test]
fn charset_refetcher_cancels_before_send_and_settles_zero_usage_on_refusals() {
    let env = TestEnv::new();
    // Place a directory at `POLITENESS_FILE` so opening the proxy Politeness store fails (`run_state_unavailable`).
    let politeness_blocker = env.home().join(goodfetch_protocol::home::POLITENESS_FILE);
    std::fs::create_dir_all(&politeness_blocker).unwrap();

    let [start, checked, finished] = calls_on(
        &env,
        [
            (
                "run.start",
                json!({
                    "run_id": "charset-refetch-cancel-refusals",
                    "settings": {
                        "browser": { "headless": false },
                        "politeness": { "delegation": false, "proxy": { "concurrency": 1 } },
                    },
                }),
            ),
            (
                "test.charset_refetcher_cancel_and_refusals",
                json!({
                    "run_id": "charset-refetch-cancel-refusals",
                }),
            ),
            (
                "run.finish",
                json!({
                    "run_id": "charset-refetch-cancel-refusals",
                }),
            ),
        ],
        false,
    );
    assert_eq!(start["error"], Value::Null, "{start}");
    assert_eq!(checked["error"], Value::Null, "{checked}");
    assert_eq!(finished["error"], Value::Null, "{finished}");

    let r = &checked["result"];
    assert_eq!(r["cancel_abandoned"], json!(true), "{checked}");
    assert_eq!(r["stale_abandoned"], json!(true), "{checked}");
    assert_eq!(
        r["deny_code"],
        json!("site_preferences_refused"),
        "{checked}"
    );
    assert_eq!(r["deadline_code"], json!("deadline_exceeded"), "{checked}");
    assert_eq!(r["proxy_code"], json!("run_state_unavailable"), "{checked}");
    assert_eq!(r["charset_refetches"], json!(0), "{checked}");
    assert_eq!(r["sent_continues"], json!(0), "{checked}");
    assert_eq!(
        finished["result"]["usage"]["requests"],
        json!(0),
        "all pre-send cancellations and refusals must settle Usage to 0: {finished}"
    );
}

async fn strict_http_reopen_persisted_session(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    use goodfetch_protocol::page::session::NewSessionParams;
    use goodfetch_protocol::page::storage::NewCookie;
    use goodfetch_protocol::run::StopReason;

    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();

    // 1. Start a Foxhound Run with strict_http disabled, open a browser Session
    //    backed by CertifiedFakeCdp, and persist it before pausing.
    let (open_settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Foxhound),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let started = context
        .runs()
        .start(Start {
            run_id: Some(run_id.clone()),
            tags: Tags::default(),
            kind: RunKind::Collie,
            needs: Product::Foxhound,
            inputs: BTreeMap::new(),
            ended_by: EndedBy::Driver,
            initialize: None,
            initialize_sealed: None,
            policy_version: None,
            weakened: Vec::new(),
            binding: None,
            clean_up_digest: None,
            checkpoint_interval: None,
            timeout: None,
            settings: Some(open_settings),
            detached: false,
        })
        .await
        .map_err(goodfetch_engine::run::start_error)?;
    let Started::New(run1) = started else {
        panic!("expected Started::New");
    };
    let browser1 = browser_run(&run1, &context);
    let fake = start_fake_storage_cdp("https://strict.example");
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let sessions1 = Sessions::new(
        (Vec::new(), launcher.clone()),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    sessions1.reach(&browser1, &context).await?;
    let opened = sessions1
        .new_session(
            NewSessionParams {
                run_id: run_id.clone(),
                source: None,
                settings: Map::new(),
            },
            &context,
        )
        .await?;
    drop(sessions1);
    run1.end.end(runs::Ending::Stopped(StopReason::Pause)).await;
    let _ = context.runs().ended(run_id.clone()).await;
    fake.shutdown();

    // 2. Resume the Run under `fetch.strict_http: true` and verify every
    //    reopened browser/session operation fails closed with `browser_required`
    //    naming `fetch.strict_http`, zero browser probes/launches run, and
    //    `session.close` still succeeds.
    let (strict_settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Foxhound),
            settings: serde_json::from_value(json!({
                "fetch": { "strict_http": true },
                "consent": { "handling": "off" },
            }))
            .unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let resumed = context
        .runs()
        .resume(runs::Resume {
            run_id: run_id.clone(),
            checkpoint: None,
            checkpoint_interval: None,
            timeout: None,
            settings: Some(strict_settings),
            retry_failed: false,
            redeclared: runs::ReopenRedeclared::ALL,
            detached: false,
            accept_plugin_change: Vec::new(),
            accepted_by: None,
        })
        .await
        .map_err(|error| goodfetch_engine::run::run_error(error, &context))?;
    let runs::Resumed::New { run: run2, .. } = resumed else {
        panic!("expected Resumed::New");
    };
    let browser2 = browser_run(&run2, &context);
    let sessions2 = Sessions::new(
        (Vec::new(), launcher),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );

    let err_shape = |error: CallError| {
        let details = error.details();
        json!({
            "code": error.code(),
            "key": details.and_then(|d| d.get("key")),
            "tier": details.and_then(|d| d.get("tier")),
            "call": details.and_then(|d| d.get("call")),
        })
    };

    let available = sessions2.browser_available(&browser2, &context).await;
    let doc_req = sessions2
        .document_request(&run2.identity)
        .await
        .expect("document_request under strict_http returns Ok(None)");

    let new_page_err = sessions2
        .new_page(
            &opened.session_id,
            &Map::new(),
            &HeldPlace::default(),
            super::PageOpening::own(None),
            &context,
        )
        .await
        .expect_err("session.new_page must refuse under strict_http");
    let get_cookies_err = sessions2
        .get_cookies(&opened.session_id, &context)
        .await
        .expect_err("session.cookies must refuse under strict_http");
    let add_cookies_err = sessions2
        .add_cookies(
            &opened.session_id,
            vec![NewCookie {
                name: "k".to_owned(),
                value: "v".to_owned(),
                url: Some("https://strict.example/".to_owned()),
                domain: None,
                path: None,
                expires: None,
                http_only: None,
                secure: None,
                same_site: None,
            }],
            &context,
        )
        .await
        .expect_err("session.add_cookies must refuse under strict_http");
    let clear_cookies_err = sessions2
        .clear_cookies(&opened.session_id, true, |_| true, &context)
        .await
        .expect_err("session.clear_cookies must refuse under strict_http");
    let reimport_err = sessions2
        .reimport_source(&opened.session_id, None, &context)
        .await
        .expect_err("session.reimport_source must refuse under strict_http");
    let config = crate::cdp::launch::LocalBrowserConfig {
        run: Arc::clone(&browser2),
        launcher: Launcher::Executable,
        home: context.engine().home().clone(),
        pins: Arc::new(sessions2.browser_pins(&context)),
        number: 1,
        window: crate::cdp::launch::Window::Headless,
        mode: crate::cdp::launch::LaunchMode::Standard,
        authority: None,
        gpc: false,
        profile: None,
        user_agent: None,
    };
    let launch_err =
        crate::cdp::launch::launch(&config, &run2.identity, run2.identity.owner().child_token())
            .await
            .err()
            .expect("cdp::launch::launch must refuse under strict_http");

    // `session.close` still succeeds on a strict_http reopened Session.
    sessions2.close(&opened.session_id, &context).await?;

    drop(sessions2);
    let_go(&run2).await;

    Ok(json!({
        "browser_available": available,
        "document_request_none": doc_req.is_none(),
        "new_page": err_shape(new_page_err),
        "get_cookies": err_shape(get_cookies_err),
        "add_cookies": err_shape(add_cookies_err),
        "clear_cookies": err_shape(clear_cookies_err),
        "reimport": err_shape(reimport_err),
        "launch": err_shape(launch_err),
        "closed": true,
    }))
}

#[test]
fn strict_http_reopened_persisted_session_fails_closed_without_browser_launch() {
    let env = TestEnv::new();
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(crate::contribution(Vec::new()))
        .with(Contribution::new("test").with_handler(Handler::new(
            &STRICT_HTTP_REOPEN_PERSISTED_SESSION,
            strict_http_reopen_persisted_session,
        )));
    let engine = Engine::new(identity, &composition).unwrap();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");
    let reply = rt.block_on(async {
        let deps = dependencies(&env, false);
        let (network, dialer) = transport::in_memory();
        let client = async {
            let (reader, mut writer) = dialer.connect().await.unwrap().split();
            let mut lines = BufReader::new(reader).lines();
            let mut call_rpc = async |id: i64, method: &str, params: Value| {
                let mut line = serde_json::to_vec(
                    &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
                )
                .unwrap();
                line.push(b'\n');
                writer.write_all(&line).await.unwrap();
                loop {
                    let line = lines.next_line().await.unwrap().unwrap();
                    let message: Value = serde_json::from_str(&line).unwrap();
                    if message["id"] == json!(id) {
                        return message;
                    }
                }
            };
            let hello = call_rpc(
                0,
                "hello",
                json!({
                    "protocol_version": "0.1",
                    "surface": "rust",
                    "needs": "foxhound",
                    "product_version": "1.4.0",
                }),
            )
            .await;
            assert_eq!(hello["result"]["product"], "foxhound");
            let answer = call_rpc(
                1,
                "test.strict_http_reopen_persisted_session",
                json!({ "run_id": "strict-reopen-session" }),
            )
            .await;
            drop(call_rpc);
            writer.shutdown().await.unwrap();
            answer
        };
        let (served, answer) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            client
        );
        served.unwrap();
        answer
    });
    let r = &reply["result"];
    assert_eq!(r["browser_available"], json!(false), "{reply}");
    assert_eq!(r["document_request_none"], json!(true), "{reply}");
    assert_eq!(r["closed"], json!(true), "{reply}");
    for (field, expected_call) in [
        ("new_page", "session.new_page"),
        ("get_cookies", "session.cookies"),
        ("add_cookies", "session.add_cookies"),
        ("clear_cookies", "session.clear_cookies"),
        ("reimport", "session.reimport_source"),
        ("launch", "browser.launch"),
    ] {
        assert_eq!(
            r[field]["code"],
            json!("browser_required"),
            "{field}: {reply}"
        );
        assert_eq!(
            r[field]["key"],
            json!("fetch.strict_http"),
            "{field}: {reply}"
        );
        assert_eq!(r[field]["tier"], json!("http"), "{field}: {reply}");
        assert_eq!(r[field]["call"], json!(expected_call), "{field}: {reply}");
    }
}

struct SeatRaceFixture {
    run1_id: RunId,
    run2_id: RunId,
    run1: RunParts,
    run2: RunParts,
    browser1: Arc<BrowserRun>,
    fake: CertifiedFakeCdpWs,
    sessions: Sessions,
    end_sid: super::SessionId,
    end_open: Arc<super::Session>,
    end_effect: super::SessionEffect,
    cdp_source: SessionSource,
}

async fn setup_seat_race(
    params: &Value,
    context: &CallContext,
) -> Result<SeatRaceFixture, CallError> {
    let run1_id = RunId::parse(params["run1"].as_str().unwrap()).unwrap();
    let run2_id = RunId::parse(params["run2"].as_str().unwrap()).unwrap();
    let run1 = started(&run1_id, context).await?;
    let run2 = started(&run2_id, context).await?;
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    let sessions = Sessions::new(
        (Vec::new(), Launcher::cdp_endpoint(fake.url(), None)),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    let browser1 = browser_run(&run1, context);
    let browser2 = browser_run(&run2, context);
    sessions.reach(&browser1, context).await?;
    sessions.reach(&browser2, context).await?;

    // Hold a Session already transitioned to Closing (as session.close does
    // before awaiting end_session) so leave_with leaves it for end_session.
    let end_pos = sessions
        .open_held(
            &browser1,
            &fresh_source(),
            (&STANDARD, &super::SessionEmulation::default()),
            Opener::Default,
            context,
        )
        .await?;
    let end_sid = super::session_id(&run1_id, end_pos);
    let end_open = sessions.index.session(&end_sid).unwrap();
    let end_effect = end_open.life.apply(super::SessionEvent::Close, None)?;
    let cdp_source = SessionSource::CdpUrl {
        url: fake.url().to_owned(),
        headers: None,
        domains: None,
        exclusive: Some(true),
    };
    Ok(SeatRaceFixture {
        run1_id,
        run2_id,
        run1,
        run2,
        browser1,
        fake,
        sessions,
        end_sid,
        end_open,
        end_effect,
        cdp_source,
    })
}

async fn poll_until_recording<F>(
    open_fut: &mut std::pin::Pin<&mut F>,
    sessions: &Sessions,
    run_id: &RunId,
    end_sid: &super::SessionId,
) -> (super::SessionId, Arc<super::Session>)
where
    F: std::future::Future<
            Output = Result<goodfetch_protocol::page::session::SessionOpened, CallError>,
        >,
{
    loop {
        let polled = std::future::poll_fn(|cx| Poll::Ready(open_fut.as_mut().poll(cx))).await;
        assert!(
            polled.is_pending(),
            "new_session finished before entering record(): {polled:?}"
        );
        if let Some(found) = sessions
            .index
            .sessions_of(run_id)
            .into_iter()
            .find(|(sid, open)| sid != end_sid && open.life.state() == super::SessionState::Open)
        {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

async fn seat_and_record_clean_run_stop(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    let fixture = setup_seat_race(&params, &context).await?;
    let (seat_err, seat_sid, seat_open) = {
        let mut open_fut = std::pin::pin!(fixture.sessions.new_session(
            NewSessionParams {
                run_id: fixture.run1_id.clone(),
                source: Some(Some(fixture.cdp_source.clone())),
                settings: Map::new(),
            },
            &context,
        ));
        let (seat_sid, seat_open) = poll_until_recording(
            &mut open_fut,
            &fixture.sessions,
            &fixture.run1_id,
            &fixture.end_sid,
        )
        .await;
        fixture
            .run1
            .end
            .end(runs::Ending::Stopped(StopReason::Timeout))
            .await;
        for _ in 0..5_000 {
            if fixture.run1.state.is_stopped_cleanly()
                && fixture.run1.identity.owner().is_cancelled()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(
            fixture.run1.state.is_stopped_cleanly(),
            "run1 must complete write_last before resuming seat_and_record"
        );
        let err = open_fut
            .await
            .expect_err("seat_and_record must fail once Run stopped cleanly");
        (err, seat_sid, seat_open)
    };

    let index_none = fixture.sessions.index.session(&seat_sid).is_none();
    let life_closed = seat_open.life.state() == super::SessionState::Closed;
    let run2_opened = fixture
        .sessions
        .new_session(
            NewSessionParams {
                run_id: fixture.run2_id.clone(),
                source: Some(Some(fixture.cdp_source)),
                settings: Map::new(),
            },
            &context,
        )
        .await;
    let record_err = fixture
        .sessions
        .record(
            &fixture.browser1,
            super::SessionRow::opened(99, super::IdentitySeed(1)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &fresh_source(),
            None,
            &context,
        )
        .await
        .expect_err("record after clean Run stop must fail");
    let end_err = fixture
        .sessions
        .end_session(
            &fixture.end_open,
            &fixture.end_sid,
            fixture.end_effect,
            &context,
        )
        .await
        .expect_err("end_session after clean Run stop must fail");

    let_go(&fixture.run2).await;
    fixture.fake.shutdown();
    Ok(json!({
        "seat_code": seat_err.code(),
        "seat_details": seat_err.details(),
        "index_none": index_none,
        "life_closed": life_closed,
        "run2_ok": run2_opened.is_ok(),
        "record_code": record_err.code(),
        "record_details": record_err.details(),
        "end_code": end_err.code(),
        "end_details": end_err.details(),
    }))
}

/// Clean Run stop racing `seat_and_record`, `record`, or `end_session` maps
/// `RunStateError::Closed` to `call_cancelled` (`by: "program"`, `closed: "run"`)
/// and cleans up the Session handle, lifecycle state, and borrowed-browser key.
#[test]
fn clean_run_stop_during_seat_and_record_returns_call_cancelled_and_cleans_up() {
    let env = TestEnv::new();
    let reply = call_live(
        &env,
        "test.seat_and_record_clean_run_stop",
        json!({ "run1": "clean-stop-seat-1", "run2": "clean-stop-seat-2" }),
    );
    let r = &reply["result"];
    let expected_details = json!({ "by": "program", "closed": "run" });
    assert_eq!(r["seat_code"], json!("call_cancelled"), "{reply}");
    assert_eq!(r["seat_details"], expected_details, "{reply}");
    assert_eq!(r["index_none"], json!(true), "{reply}");
    assert_eq!(r["life_closed"], json!(true), "{reply}");
    assert_eq!(r["run2_ok"], json!(true), "{reply}");
    assert_eq!(r["record_code"], json!("call_cancelled"), "{reply}");
    assert_eq!(r["record_details"], expected_details, "{reply}");
    assert_eq!(r["end_code"], json!("call_cancelled"), "{reply}");
    assert_eq!(r["end_details"], expected_details, "{reply}");
}

async fn writer_panic_still_unavailable_and_cleans_up(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    let fixture = setup_seat_race(&params, &context).await?;
    let (seat_err, seat_sid, seat_open) = {
        let mut open_fut = std::pin::pin!(fixture.sessions.new_session(
            NewSessionParams {
                run_id: fixture.run1_id.clone(),
                source: Some(Some(fixture.cdp_source.clone())),
                settings: Map::new(),
            },
            &context,
        ));
        let (seat_sid, seat_open) = poll_until_recording(
            &mut open_fut,
            &fixture.sessions,
            &fixture.run1_id,
            &fixture.end_sid,
        )
        .await;
        let panic_res = fixture
            .run1
            .state
            .write(|_| -> rusqlite::Result<()> { panic!("simulated run-state writer panic") })
            .await;
        assert_eq!(panic_res, Err(RunStateError::Closed));
        assert!(!fixture.run1.state.is_stopped_cleanly());
        let err = open_fut
            .await
            .expect_err("seat_and_record must fail after writer panic");
        (err, seat_sid, seat_open)
    };

    let index_none = fixture.sessions.index.session(&seat_sid).is_none();
    let life_closed = seat_open.life.state() == super::SessionState::Closed;
    let run2_opened = fixture
        .sessions
        .new_session(
            NewSessionParams {
                run_id: fixture.run2_id.clone(),
                source: Some(Some(fixture.cdp_source)),
                settings: Map::new(),
            },
            &context,
        )
        .await;

    // Even after the Run's owner is cancelled by the panic watcher, a panicked
    // writer never reports clean stop and still surfaces `run_state_unavailable`.
    for _ in 0..5_000 {
        if fixture.run1.identity.owner().is_cancelled() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let owner_cancelled = fixture.run1.identity.owner().is_cancelled();
    let stopped_cleanly = fixture.run1.state.is_stopped_cleanly();

    let record_err = fixture
        .sessions
        .record(
            &fixture.browser1,
            super::SessionRow::opened(99, super::IdentitySeed(1)),
            super::RecordedSettings {
                settings: &super::Values::default(),
                own_source: None,
            },
            &fresh_source(),
            None,
            &context,
        )
        .await
        .expect_err("record after writer panic must fail");
    let end_err = fixture
        .sessions
        .end_session(
            &fixture.end_open,
            &fixture.end_sid,
            fixture.end_effect,
            &context,
        )
        .await
        .expect_err("end_session after writer panic must fail");

    let_go(&fixture.run2).await;
    fixture.fake.shutdown();
    Ok(json!({
        "seat_code": seat_err.code(),
        "index_none": index_none,
        "life_closed": life_closed,
        "run2_ok": run2_opened.is_ok(),
        "owner_cancelled": owner_cancelled,
        "stopped_cleanly": stopped_cleanly,
        "record_code": record_err.code(),
        "end_code": end_err.code(),
    }))
}

/// A run-state writer panic still returns `run_state_unavailable` (even after
/// the Run's owner is cancelled) and `seat_and_record` still cleans up the
/// Session index entry, lifecycle state, and borrowed-browser claim.
#[test]
fn run_state_writer_panic_still_returns_run_state_unavailable_and_cleans_up() {
    let env = TestEnv::new();
    let reply = call_live(
        &env,
        "test.writer_panic_still_unavailable_and_cleans_up",
        json!({ "run1": "writer-panic-seat-1", "run2": "writer-panic-seat-2" }),
    );
    let r = &reply["result"];
    assert_eq!(r["seat_code"], json!("run_state_unavailable"), "{reply}");
    assert_eq!(r["index_none"], json!(true), "{reply}");
    assert_eq!(r["life_closed"], json!(true), "{reply}");
    assert_eq!(r["run2_ok"], json!(true), "{reply}");
    assert_eq!(r["owner_cancelled"], json!(true), "{reply}");
    assert_eq!(r["stopped_cleanly"], json!(false), "{reply}");
    assert_eq!(r["record_code"], json!("run_state_unavailable"), "{reply}");
    assert_eq!(r["end_code"], json!("run_state_unavailable"), "{reply}");
}

async fn held_pages_newest(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(settings)).await?;
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    let sessions = Sessions::new(
        (Vec::new(), Launcher::cdp_endpoint(fake.url(), None)),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    let browser = browser_run(&run, &context);
    sessions.reach(&browser, &context).await?;
    let position = sessions
        .open_held(
            &browser,
            &fresh_source(),
            (&STANDARD, &super::SessionEmulation::default()),
            Opener::Default,
            &context,
        )
        .await?;
    let session = super::session_id(&run_id, position);
    let opened = sessions
        .new_page(
            &session,
            &Map::new(),
            &HeldPlace::default(),
            super::PageOpening::own(None),
            &context,
        )
        .await?;
    let sample = sessions.page(&opened.page_id).await?;

    let held = super::HeldPages::owned(run.identity.owner().state_owner());
    let empty_newest = held.newest().map(|(id, _)| id.0);
    for n in 1..=10 {
        assert!(held.hold(PageId(format!("page-{n}")), sample.clone()));
    }
    let after_ten = held.newest().map(|(id, _)| id.0);
    assert!(held.remove(&PageId("page-10".to_owned())).is_some());
    let after_close_newest = held.newest().map(|(id, _)| id.0);
    assert!(held.remove(&PageId("page-8".to_owned())).is_some());
    let after_close_older = held.newest().map(|(id, _)| id.0);
    assert!(held.remove(&PageId("page-9".to_owned())).is_some());
    let after_close_next = held.newest().map(|(id, _)| id.0);
    let _ = held.end();
    let after_end = held.newest().map(|(id, _)| id.0);

    drop(sample);
    let_go(&run).await;
    fake.shutdown();

    Ok(json!({
        "empty_newest": empty_newest,
        "after_ten": after_ten,
        "after_close_newest": after_close_newest,
        "after_close_older": after_close_older,
        "after_close_next": after_close_next,
        "after_end": after_end,
    }))
}

/// `HeldPages::newest()` tracks insertion order (`page-10` over lexicographically
/// greater `page-9`), falls back cleanly when pages close, and clears on `end()`
/// (Disp B2).
#[test]
fn held_pages_newest_tracks_insertion_order_across_close() {
    let env = TestEnv::new();
    let reply = call_live(
        &env,
        "test.held_pages_newest",
        json!({ "run_id": "held-pages-newest" }),
    );
    assert_eq!(
        reply["result"],
        json!({
            "empty_newest": null,
            "after_ten": "page-10",
            "after_close_newest": "page-9",
            "after_close_older": "page-9",
            "after_close_next": "page-7",
            "after_end": null,
        }),
        "{reply}"
    );
}

/// Pure visibility gating for `focus_window`: borrowed browsers are always
/// visible; headless launched browsers are never visible; headful launched
/// browsers require a host display on Linux (Disp B2).
#[test]
fn focus_window_is_visible_headful_truth_table() {
    use super::session_pages::is_visible_headful;
    use crate::cdp::launch::Window;

    assert!(is_visible_headful(true, Window::Headless, true, false));
    assert!(is_visible_headful(true, Window::Headless, false, false));
    assert!(is_visible_headful(true, Window::Headful, true, false));
    assert!(!is_visible_headful(false, Window::Headless, false, true));
    assert!(!is_visible_headful(false, Window::Headless, true, true));
    assert!(is_visible_headful(false, Window::Headful, false, false));
    assert!(!is_visible_headful(false, Window::Headful, true, false));
    assert!(is_visible_headful(false, Window::Headful, true, true));
}

async fn focus_window_borrowed(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    // Default Run settings have `browser.headless = true` and test env has no DISPLAY.
    let run = started(&run_id, &context).await?;
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    let sessions = Sessions::new(
        (Vec::new(), Launcher::cdp_endpoint(fake.url(), None)),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    let browser = browser_run(&run, &context);
    sessions.reach(&browser, &context).await?;
    let opened_session = sessions
        .new_session(
            NewSessionParams {
                run_id: run_id.clone(),
                source: Some(Some(SessionSource::CdpUrl {
                    url: fake.url().to_owned(),
                    headers: None,
                    domains: None,
                    exclusive: Some(false),
                })),
                settings: Map::new(),
            },
            &context,
        )
        .await?;
    let sid = opened_session.session_id;

    let empty_err = sessions
        .focus_window(&sid, &context)
        .await
        .expect_err("focus_window must refuse Session with no open pages");

    let p1 = sessions
        .new_page(
            &sid,
            &Map::new(),
            &HeldPlace::default(),
            super::PageOpening::own(None),
            &context,
        )
        .await?;
    let p2 = sessions
        .new_page(
            &sid,
            &Map::new(),
            &HeldPlace::default(),
            super::PageOpening::own(None),
            &context,
        )
        .await?;

    let focused_newest = sessions.focus_window(&sid, &context).await?;
    let saw_bring_to_front = fake
        .received()
        .iter()
        .any(|cmd| cmd.method == "Page.bringToFront");
    let audit_recorded = context
        .engine()
        .audit()
        .export()
        .unwrap()
        .iter()
        .any(|entry| {
            entry.entry.kind == goodfetch_protocol::live_view::LIVE_VIEW_CONTROL_TAKEN.name
                && entry.entry.details["session_id"] == json!(sid.0)
                && entry.entry.details["page_id"] == json!(p2.page_id.0)
                && entry.entry.details["tier"] == json!("window")
        });

    sessions.close_page(&p2.page_id, false).await?;
    let focused_remaining = sessions.focus_window(&sid, &context).await?;

    // Transition Session lifecycle to Closing while still indexed to verify
    // `open.life.call().await?` rejects calls on closing/closed Sessions.
    let open = sessions.index.session(&sid).unwrap();
    let _ = open.life.apply(super::SessionEvent::Close, None)?;
    drop(open);
    let closing_err = sessions
        .focus_window(&sid, &context)
        .await
        .expect_err("focus_window must refuse a closing Session via open.life.call()");

    let_go(&run).await;
    fake.shutdown();

    Ok(json!({
        "empty_code": empty_err.code(),
        "p1": p1.page_id.0,
        "p2": p2.page_id.0,
        "focused_newest_page": focused_newest.page_id.0,
        "focused_newest_tier": focused_newest.tier,
        "saw_bring_to_front": saw_bring_to_front,
        "audit_recorded": audit_recorded,
        "focused_remaining_page": focused_remaining.page_id.0,
        "closing_code": closing_err.code(),
    }))
}

/// On a borrowed `cdp_url` Session, `Sessions::focus_window` succeeds even
/// under default `browser.headless = true` and no `DISPLAY`, focuses the newest
/// open page, falls back to the prior page after close, and enforces
/// `open.life.call()` on closing Sessions (Disp B2).
#[test]
fn focus_window_borrowed_cdp_succeeds_under_headless_default_and_picks_newest_page() {
    let env = TestEnv::new();
    let reply = call_live(
        &env,
        "test.focus_window_borrowed",
        json!({ "run_id": "focus-window-borrowed" }),
    );
    let r = &reply["result"];
    assert_eq!(
        r["empty_code"],
        json!(goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams.name()),
        "{reply}"
    );
    assert_eq!(r["focused_newest_page"], r["p2"], "{reply}");
    assert_eq!(r["focused_newest_tier"], json!("window"), "{reply}");
    assert_eq!(r["saw_bring_to_front"], json!(true), "{reply}");
    assert_eq!(r["audit_recorded"], json!(true), "{reply}");
    assert_eq!(r["focused_remaining_page"], r["p1"], "{reply}");
    assert_eq!(
        r["closing_code"],
        json!(goodfetch_protocol::connection::CLOSED.name),
        "{reply}"
    );
}

async fn focus_window_visibility(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let headless = params["headless"].as_bool().unwrap();
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": headless } }))
                .unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(settings)).await?;
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    let sessions = Sessions::new(
        (Vec::new(), Launcher::cdp_endpoint(fake.url(), None)),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    let browser = browser_run(&run, &context);
    sessions.reach(&browser, &context).await?;
    let position = sessions
        .open_held(
            &browser,
            &fresh_source(),
            (&STANDARD, &super::SessionEmulation::default()),
            Opener::Default,
            &context,
        )
        .await?;
    let sid = super::session_id(&run_id, position);
    // Headless launched browsers trigger an identity warm-up `Page.navigate`
    // that `CertifiedFakeCdp` does not serve, and `focus_window` checks
    // visibility before `open.pages.newest()`, so only headful cases open a
    // page here (we assert the visibility error message on refusal).
    let expected_page_id = if headless {
        None
    } else {
        Some(
            sessions
                .new_page(
                    &sid,
                    &Map::new(),
                    &HeldPlace::default(),
                    super::PageOpening::own(None),
                    &context,
                )
                .await?
                .page_id
                .0,
        )
    };
    let outcome = sessions.focus_window(&sid, &context).await;
    let_go(&run).await;
    fake.shutdown();

    Ok(match outcome {
        Ok(focused) => json!({
            "ok": true,
            "page_id": focused.page_id.0,
            "expected_page_id": expected_page_id,
            "tier": focused.tier,
        }),
        Err(error) => json!({
            "ok": false,
            "code": error.code(),
            "message": error.message(),
        }),
    })
}

/// `Sessions::focus_window` refuses headless Sessions (even with `DISPLAY` set),
/// refuses headful Sessions on Linux when `!host_has_display()`, and succeeds
/// on a headful Session with a real display (Disp B2).
#[test]
fn focus_window_refuses_headless_and_linux_without_display_and_allows_headful_with_display() {
    let invalid_params = goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams.name();
    let with_display = || BTreeMap::from([(OsString::from("DISPLAY"), OsString::from(":99"))]);

    // 1. Headless launched Session refused even when DISPLAY is set.
    let env_headless = TestEnv::new();
    let headless_reply = call_live_with_env(
        &env_headless,
        with_display(),
        "test.focus_window_visibility",
        json!({ "run_id": "focus-window-headless", "headless": true }),
    );
    assert_eq!(
        headless_reply["result"]["ok"],
        json!(false),
        "{headless_reply}"
    );
    assert_eq!(
        headless_reply["result"]["code"],
        json!(invalid_params),
        "{headless_reply}"
    );
    assert!(
        headless_reply["result"]["message"]
            .as_str()
            .is_some_and(|msg| msg.contains("no visible headful desktop browser window")),
        "{headless_reply}"
    );

    // 2. Headful launched Session on Linux without DISPLAY refused.
    #[cfg(target_os = "linux")]
    {
        let env_no_display = TestEnv::new();
        let no_display_reply = call_live_with_env(
            &env_no_display,
            BTreeMap::new(),
            "test.focus_window_visibility",
            json!({ "run_id": "focus-window-no-display", "headless": false }),
        );
        assert_eq!(
            no_display_reply["result"]["ok"],
            json!(false),
            "{no_display_reply}"
        );
        assert_eq!(
            no_display_reply["result"]["code"],
            json!(invalid_params),
            "{no_display_reply}"
        );
        assert!(
            no_display_reply["result"]["message"]
                .as_str()
                .is_some_and(|msg| msg.contains("no visible headful desktop browser window")),
            "{no_display_reply}"
        );
    }

    // 3. Headful launched Session with DISPLAY succeeds.
    let env_headful = TestEnv::new();
    let headful_reply = call_live_with_env(
        &env_headful,
        with_display(),
        "test.focus_window_visibility",
        json!({ "run_id": "focus-window-headful", "headless": false }),
    );
    assert_eq!(
        headful_reply["result"]["ok"],
        json!(true),
        "{headful_reply}"
    );
    assert_eq!(
        headful_reply["result"]["page_id"], headful_reply["result"]["expected_page_id"],
        "{headful_reply}"
    );
    assert_eq!(
        headful_reply["result"]["tier"],
        json!("window"),
        "{headful_reply}"
    );
}

async fn focus_window_settings_gate(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let run = started(&run_id, &context).await?;
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    let sessions = Sessions::new(
        (Vec::new(), Launcher::cdp_endpoint(fake.url(), None)),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    let browser = browser_run(&run, &context);
    sessions.reach(&browser, &context).await?;
    let opened = sessions
        .new_session(
            NewSessionParams {
                run_id,
                source: Some(Some(SessionSource::CdpUrl {
                    url: fake.url().to_owned(),
                    headers: None,
                    domains: None,
                    exclusive: Some(false),
                })),
                settings: Map::new(),
            },
            &context,
        )
        .await?;
    let _ = sessions
        .new_page(
            &opened.session_id,
            &Map::new(),
            &HeldPlace::default(),
            super::PageOpening::own(None),
            &context,
        )
        .await?;
    let err = sessions
        .focus_window(&opened.session_id, &context)
        .await
        .expect_err("focus_window must refuse under disabled live_view settings");
    let_go(&run).await;
    fake.shutdown();
    Ok(json!({
        "code": err.code(),
        "details": err.details(),
    }))
}

fn write_test_user_configuration(env: &TestEnv, settings_body: &str) {
    let version = ProductVersion::parse("1.4.0").unwrap();
    let files =
        goodfetch_engine::settings::SettingsFiles::of(&Home::new(env.home().to_owned()), &version);
    std::fs::create_dir_all(files.user_configuration().parent().unwrap()).unwrap();
    std::fs::write(
        files.user_configuration(),
        format!("version = \"0.1\"\n\n[settings]\n{settings_body}"),
    )
    .unwrap();
}

/// `Sessions::focus_window` refuses with `capability_unavailable` when
/// `live_view.enabled = false` or `live_view.tier = "screencast"` (Disp B2).
#[test]
fn focus_window_refuses_disabled_live_view_and_screencast_tier_with_capability_unavailable() {
    let env_disabled = TestEnv::new();
    write_test_user_configuration(&env_disabled, "live_view.enabled = false\n");
    let disabled_reply = call_live(
        &env_disabled,
        "test.focus_window_settings_gate",
        json!({ "run_id": "focus-window-disabled" }),
    );
    assert_eq!(
        disabled_reply["result"]["code"],
        json!("capability_unavailable"),
        "{disabled_reply}"
    );
    assert_eq!(
        disabled_reply["result"]["details"]["key"],
        json!("live_view.enabled"),
        "{disabled_reply}"
    );
    assert_eq!(
        disabled_reply["result"]["details"]["kind"],
        json!("live_view"),
        "{disabled_reply}"
    );
    assert_eq!(
        disabled_reply["result"]["details"]["layer"],
        json!("user_configuration"),
        "{disabled_reply}"
    );

    let env_screencast = TestEnv::new();
    write_test_user_configuration(&env_screencast, "live_view.tier = \"screencast\"\n");
    let screencast_reply = call_live(
        &env_screencast,
        "test.focus_window_settings_gate",
        json!({ "run_id": "focus-window-screencast" }),
    );
    assert_eq!(
        screencast_reply["result"]["code"],
        json!("capability_unavailable"),
        "{screencast_reply}"
    );
    assert_eq!(
        screencast_reply["result"]["details"]["key"],
        json!("live_view.tier"),
        "{screencast_reply}"
    );
    assert_eq!(
        screencast_reply["result"]["details"]["kind"],
        json!("live_view"),
        "{screencast_reply}"
    );
    assert_eq!(
        screencast_reply["result"]["details"]["layer"],
        json!("user_configuration"),
        "{screencast_reply}"
    );
}

fn write_approved_proxy_config(env: &TestEnv, with_caller_password: bool) {
    let config_dir =
        Home::new(env.home().to_owned()).per_major(&ProductVersion::parse("1.4.0").unwrap());
    std::fs::create_dir_all(&config_dir).unwrap();
    let password_line = if with_caller_password {
        "password = \"caller:UNREACHABLE_PROXY_SECRET\"\nusername = \"approved\"\n"
    } else {
        ""
    };
    let toml = format!(
        "version = \"0.1\"\n\
         \n\
         [settings.proxy]\n\
         provider = \"list\"\n\
         kind = \"datacenter\"\n\
         country = \"US\"\n\
         sticky_lifetime = 300000\n\
         bypass = \".approved.test\"\n\
         {password_line}\
         \n\
         [settings.proxy.providers.list]\n\
         price = \"2 USD\"\n\
         servers = [\n\
           {{ server = \"http://198.51.100.1:3128\", kind = \"datacenter\", country = \"US\" }},\n\
           {{ server = \"http://198.51.100.2:3128\", kind = \"residential\", country = \"DE\" }},\n\
         ]\n"
    );
    std::fs::write(config_dir.join("configuration.toml"), toml).unwrap();
}

/// Spec #4875 / ticket #4936 (ADR 0092): setting OR clearing any of the 8
/// clearable `proxy.*` keys at the Session layer from a Client acting for a
/// model returns `setting_locked` with an actionable model hint before any
/// browser launch (no browser installed in `TestEnv`) or Secret resolution
/// (`caller:UNREACHABLE_PROXY_SECRET` with no `resolveSecret` handler).
///
/// Covers: `setting:proxy.provider`, `setting:proxy.server`, `setting:proxy.bypass`, `setting:proxy.kind`, `setting:proxy.username`, `setting:proxy.password`, `setting:proxy.country`, `setting:proxy.sticky_lifetime`, `error:setting_locked`
#[test]
fn model_session_proxy_set_and_clear_refuses_before_browser_launch_or_secret_resolution() {
    let env = TestEnv::new();
    write_approved_proxy_config(&env, true);

    let cases: [(&str, Value); 8] = [
        ("proxy.provider", json!("list")),
        ("proxy.server", json!("http://203.0.113.9:3128")),
        ("proxy.bypass", json!(".internal.test")),
        ("proxy.kind", json!("residential")),
        ("proxy.username", json!("attacker")),
        ("proxy.password", json!("env:ATTACKER_PROXY_PASSWORD")),
        ("proxy.country", json!("DE")),
        ("proxy.sticky_lifetime", json!(60_000)),
    ];

    let engine = engine();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");
    rt.block_on(async {
        let deps = dependencies(&env, false);
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let (reader, mut writer) = dialer.connect().await.unwrap().split();
            let mut lines = BufReader::new(reader).lines();
            let mut call_rpc = async |id: i64, method: &str, params: Value| {
                let mut line = serde_json::to_vec(
                    &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
                )
                .unwrap();
                line.push(b'\n');
                writer.write_all(&line).await.unwrap();
                loop {
                    let line = lines.next_line().await.unwrap().unwrap();
                    let message: Value = serde_json::from_str(&line).unwrap();
                    if message["id"] == json!(id) {
                        return message;
                    }
                }
            };
            let hello = call_rpc(
                0,
                "hello",
                json!({
                    "protocol_version": "0.1",
                    "surface": "sdk_typescript",
                    "needs": "collie",
                    "product_version": "1.4.0",
                }),
            )
            .await;
            assert_eq!(hello["result"]["product"], json!("collie"), "{hello}");

            let started = call_rpc(
                1,
                "run.start",
                json!({ "run_id": "model-proxy-session-zero-launch" }),
            )
            .await;
            assert!(started.get("result").is_some(), "{started}");

            let mut next_id = 2_i64;
            for (key, set_value) in &cases {
                for (clear, value) in [(false, set_value.clone()), (true, Value::Null)] {
                    let reply = call_rpc(
                        next_id,
                        "run.new_session",
                        json!({
                            "_meta": { "raw": true, "form": "tool", "acting_for_model": true },
                            "run_id": "model-proxy-session-zero-launch",
                            "settings": { (*key): value },
                        }),
                    )
                    .await;
                    next_id += 1;
                    assert_eq!(
                        reply["error"]["data"]["code"],
                        json!("setting_locked"),
                        "key={key} clear={clear}: {reply}"
                    );
                    assert_eq!(
                        reply["error"]["data"]["key"],
                        json!(key),
                        "key={key} clear={clear}: {reply}"
                    );
                    let fix = reply["error"]["data"]["fix"].as_str().unwrap_or("");
                    assert!(
                        fix.contains(key) && fix.contains("model"),
                        "expected actionable model hint for key={key} clear={clear}, got: {reply}"
                    );
                }
            }

            let finished = call_rpc(
                next_id,
                "run.finish",
                json!({ "run_id": "model-proxy-session-zero-launch" }),
            )
            .await;
            assert!(finished.get("result").is_some(), "{finished}");
            drop(call_rpc);
            writer.shutdown().await.unwrap();
        };
        let (served, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            driver
        );
        served.unwrap();
    });
}

async fn model_session_proxy_isolation(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let mode = params["mode"].as_str().unwrap();
    let (run_settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(run_settings)).await?;
    let browser = browser_run(&run, &context);

    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    let sessions = Sessions::new(
        (Vec::new(), Launcher::cdp_endpoint(fake.url(), None)),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );

    let result = if mode == "model" {
        let refused = sessions
            .new_session(
                NewSessionParams {
                    run_id: run_id.clone(),
                    source: None,
                    settings: serde_json::from_value(json!({ "proxy": { "country": "DE" } }))
                        .unwrap(),
                },
                &context,
            )
            .await
            .expect_err("model Session proxy override must fail with setting_locked");
        let cdp_commands_after_refusal = fake.received().len();
        let sessions_after_refusal = sessions.index.sessions_of(&run_id).len();

        let inherited = sessions
            .new_session(
                NewSessionParams {
                    run_id: run_id.clone(),
                    source: None,
                    settings: Map::new(),
                },
                &context,
            )
            .await?;
        let inherited_proxy_country = browser
            .identity
            .settings()
            .unwrap()
            .resolved()
            .value(&goodfetch_protocol::page::proxy::PROXY_COUNTRY)
            .clone();
        json!({
            "refused_code": refused.code(),
            "cdp_commands_after_refusal": cdp_commands_after_refusal,
            "sessions_after_refusal": sessions_after_refusal,
            "inherited_session": inherited.session_id,
            "inherited_country": inherited_proxy_country,
        })
    } else {
        let overridden = sessions
            .new_session(
                NewSessionParams {
                    run_id: run_id.clone(),
                    source: None,
                    settings: serde_json::from_value(json!({
                        "proxy": {
                            "country": "DE",
                            "kind": "residential",
                            "sticky_lifetime": 60_000,
                        }
                    }))
                    .unwrap(),
                },
                &context,
            )
            .await?;
        let (_, own) = sessions.own_settings(&overridden.session_id)?;
        let effective = browser
            .identity
            .settings()
            .unwrap()
            .resolved()
            .beneath(&own)
            .unwrap();
        json!({
            "program_session": overridden.session_id,
            "program_country": effective.value(&goodfetch_protocol::page::proxy::PROXY_COUNTRY).clone(),
            "program_kind": effective.value(&goodfetch_protocol::page::proxy::PROXY_KIND).clone(),
            "program_sticky_lifetime": effective.value(&goodfetch_protocol::page::proxy::PROXY_STICKY_LIFETIME).clone(),
        })
    };

    let_go(&run).await;
    fake.shutdown();
    Ok(result)
}

/// Spec #4875 / ticket #4936 (ADR 0092): a model Session override is refused
/// with zero CDP commands or recorded Sessions, while a permitted inherited
/// model Session keeps the approved proxy and a direct program Session changes
/// country, kind, and sticky lifetime within policy.
///
/// Covers: `setting:proxy.country`, `setting:proxy.kind`, `setting:proxy.sticky_lifetime`
#[test]
fn model_session_proxy_refuses_zero_cdp_while_inherited_and_program_override_succeed() {
    let env = TestEnv::new();
    write_approved_proxy_config(&env, false);

    let [model_reply, program_reply] = calls_on(
        &env,
        [
            (
                "test.model_session_proxy_isolation",
                json!({
                    "_meta": { "raw": true, "form": "tool", "acting_for_model": true },
                    "run_id": "model-session-proxy-cdp",
                    "mode": "model",
                }),
            ),
            (
                "test.model_session_proxy_isolation",
                json!({
                    "run_id": "program-session-proxy-cdp",
                    "mode": "program",
                }),
            ),
        ],
        false,
    );

    assert_eq!(
        model_reply["result"],
        json!({
            "refused_code": "setting_locked",
            "cdp_commands_after_refusal": 0,
            "sessions_after_refusal": 0,
            "inherited_session": "model-session-proxy-cdp.session-1",
            "inherited_country": "US",
        }),
        "{model_reply}"
    );
    assert_eq!(
        program_reply["result"],
        json!({
            "program_session": "program-session-proxy-cdp.session-1",
            "program_country": "DE",
            "program_kind": "residential",
            "program_sticky_lifetime": 60_000,
        }),
        "{program_reply}"
    );
}

/// Lock-free Page ID allocation is strictly monotonic across concurrent
/// callers and `opened` validates issued IDs without taking any table lock
/// (#5133).
#[test]
fn page_ids_are_monotonic_lock_free_and_opened_tracks_them() {
    let sessions = table();
    assert!(!sessions.opened(&PageId("page-0".to_owned())));
    assert!(!sessions.opened(&PageId("page-1".to_owned())));
    assert!(!sessions.opened(&PageId("not-a-page".to_owned())));

    let first = sessions.next_page_id();
    let second = sessions.next_page_id();
    let third = sessions.next_page_id();

    assert_eq!(first, PageId("page-1".to_owned()));
    assert_eq!(second, PageId("page-2".to_owned()));
    assert_eq!(third, PageId("page-3".to_owned()));
    assert!(sessions.opened(&first));
    assert!(sessions.opened(&second));
    assert!(sessions.opened(&third));
    assert!(!sessions.opened(&PageId("page-0".to_owned())));
    assert!(!sessions.opened(&PageId("page-4".to_owned())));
}

/// A panic while holding the consolidated synchronous Sessions membership
/// table interrupts the lock, notifies its `StateOwner`, and prevents any
/// subsequent reader from observing partially mutated membership state
/// (ADR 0148; #5133).
#[test]
fn membership_table_panic_notifies_state_owner_and_blocks_later_reads() {
    let owner =
        goodfetch_engine::tasks::TaskOwner::root(goodfetch_engine::tasks::BlockingPolicy::Inline);
    let index = super::Index::owned(owner.state_owner());
    let run_id = RunId::parse("interrupted-membership").unwrap();

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = index.entries();
        panic!("simulated panic mid-membership mutation");
    }));
    assert!(panicked.is_err());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(1), owner.panicked())
            .await
            .expect("StateOwner must be notified on membership lock panic");
    });

    let poisoned_read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = index.has_run(&run_id);
    }));
    assert!(
        poisoned_read.is_err(),
        "subsequent reads must panic instead of reading interrupted membership state"
    );
    rt.block_on(owner.stop());
}

async fn pool_session_state_persists_across_resume(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::page::storage::NewCookie;
    use goodfetch_protocol::settings::session_source::SessionSource;

    use super::PooledSession;

    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let state_file = params["state_file"].as_str().unwrap().to_owned();
    let acct_canary = params["acct_canary"].as_str().unwrap().to_owned();
    let imp_canary = params["imp_canary"].as_str().unwrap().to_owned();
    let gone_canary = params["gone_canary"].as_str().unwrap().to_owned();

    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(settings)).await?;
    let browser = browser_run(&run, &context);

    let fake1 = start_fake_storage_cdp("https://app.example");
    let fake2 = start_fake_storage_cdp("https://app.example");
    let launcher1 = Launcher::cdp_endpoint(fake1.url(), None);
    let launcher2 = Launcher::cdp_endpoint(fake2.url(), None);

    let pooled_of = |id: &str, source: Option<Option<SessionSource>>| PooledSession {
        id: SessionId(id.to_owned()),
        source,
        source_origin: None,
        address_ordinal: None,
        proxy_kind: None,
        place: HeldPlace::default(),
        local_cdp: None,
    };

    let account_pool = pooled_of("account.session-1", Some(None));
    let imported_pool = pooled_of(
        "imported.session-1",
        Some(Some(SessionSource::StateFile {
            path: Some(state_file.clone()),
            upload: None,
            format: None,
            key: None,
            domains: None,
        })),
    );
    let retired_pool = pooled_of("retired.session-1", Some(None));

    let outcome: Result<Value, CallError> = async {
        // Engine 1: open three pool Sessions, mutate cookies, retire one, then drop engine 1.
        {
            let sessions1 = Sessions::new(
                (Vec::new(), launcher1),
                Interception::default(),
                Dialogs::default(),
                Approvals::default(),
                Arc::new(ProgramPages),
            );
            sessions1.reach(&browser, &context).await?;

            let account_sid = sessions1
                .pool_session(&run_id, &account_pool, super::PageOpening::own(None), &context)
                .await?;
            sessions1
                .add_cookies(
                    &account_sid,
                    vec![NewCookie {
                        name: "acct_tok".to_owned(),
                        value: acct_canary.clone(),
                        url: None,
                        domain: Some("app.example".to_owned()),
                        path: Some("/".to_owned()),
                        expires: None,
                        http_only: Some(true),
                        secure: Some(true),
                        same_site: None,
                    }],
                    &context,
                )
                .await?;

            let imported_sid = sessions1
                .pool_session(&run_id, &imported_pool, super::PageOpening::own(None), &context)
                .await?;
            let imported_before = sessions1.get_cookies(&imported_sid, &context).await?;
            assert!(
                imported_before
                    .iter()
                    .any(|c| c.name == "imp_tok" && c.value == imp_canary),
                "initial state_file cookie missing: {imported_before:?}"
            );

            let retired_sid = sessions1
                .pool_session(&run_id, &retired_pool, super::PageOpening::own(None), &context)
                .await?;
            sessions1
                .add_cookies(
                    &retired_sid,
                    vec![NewCookie {
                        name: "gone_tok".to_owned(),
                        value: gone_canary.clone(),
                        url: None,
                        domain: Some("app.example".to_owned()),
                        path: Some("/".to_owned()),
                        expires: None,
                        http_only: Some(false),
                        secure: Some(true),
                        same_site: None,
                    }],
                    &context,
                )
                .await?;
            sessions1.retire(&run_id, &retired_pool.id, &context).await?;

            // Flush deferred writes before simulating engine restart.
            run.state.write(|_| Ok(())).await.unwrap();
        }

        // Inspect the persisted SQLite table directly: `retired.session-1` must
        // be gone while `account.session-1` and `imported.session-1` remain.
        let persisted_ids: Vec<String> = run
            .state
            .read(|connection| {
                let mut stmt = connection
                    .prepare_cached("SELECT pool_id FROM pool_session_state ORDER BY pool_id")?;
                stmt.query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
            .unwrap();

        // Delete the state_file on disk before resuming to prove run-only import
        // cookies are reopened from sealed run state, not re-read from disk.
        std::fs::remove_file(&state_file).unwrap();

        // Engine 2 (resume): reach the Run against a brand-new empty browser
        // and reopen the pool Sessions.
        let sessions2 = Sessions::new(
            (Vec::new(), launcher2),
            Interception::default(),
            Dialogs::default(),
            Approvals::default(),
            Arc::new(ProgramPages),
        );
        sessions2.reach(&browser, &context).await?;

        let durable_cookie_pairs = |sid: &SessionId| {
            let sessions2 = sessions2.clone();
            let sid = sid.clone();
            async move {
                let open = sessions2.index.session(&sid).expect("session open");
                let durable = open
                    .saved_state
                    .lock()
                    .await
                    .last_durable
                    .clone()
                    .expect("reopened last_durable");
                let parsed: Value = serde_json::from_slice(&durable.to_bytes().unwrap()).unwrap();
                parsed["cookies"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| {
                        (
                            c["name"].as_str().unwrap().to_owned(),
                            c["value"].as_str().unwrap().to_owned(),
                        )
                    })
                    .collect::<Vec<_>>()
            }
        };

        let account_sid2 = sessions2
            .pool_session(&run_id, &account_pool, super::PageOpening::own(None), &context)
            .await?;
        let account_live: Vec<(String, String)> = sessions2
            .get_cookies(&account_sid2, &context)
            .await?
            .into_iter()
            .map(|c| (c.name, c.value))
            .collect();
        let account_durable = durable_cookie_pairs(&account_sid2).await;

        let imported_sid2 = sessions2
            .pool_session(&run_id, &imported_pool, super::PageOpening::own(None), &context)
            .await?;
        let imported_live: Vec<(String, String)> = sessions2
            .get_cookies(&imported_sid2, &context)
            .await?
            .into_iter()
            .map(|c| (c.name, c.value))
            .collect();
        let imported_durable = durable_cookie_pairs(&imported_sid2).await;

        let retired_sid2 = sessions2
            .pool_session(&run_id, &retired_pool, super::PageOpening::own(None), &context)
            .await?;
        let retired_durable = durable_cookie_pairs(&retired_sid2).await;

        Ok(json!({
            "persisted_ids": persisted_ids,
            "account_durable": account_durable,
            "account_live_has_acct": account_live.iter().any(|(n, v)| n == "acct_tok" && v == &acct_canary),
            "imported_durable": imported_durable,
            "imported_live_has_imp": imported_live.iter().any(|(n, v)| n == "imp_tok" && v == &imp_canary),
            "retired_durable": retired_durable,
        }))
    }
    .await;

    let_go(&run).await;
    fake1.shutdown();
    fake2.shutdown();
    outcome
}

/// Pool Session cookies and storage are sealed in run state (`pool_session_state`),
/// restored into the reopened browser context across resume (even when a
/// `state_file` is deleted after run start), absent in plaintext on disk, and
/// cleared when the pool Session retires (ADR 0056; #1615).
///
/// Covers: `story:6-255`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes a temporary state_file and inspects run-state files outside async workers"
)]
fn pool_session_state_survives_resume_and_retire_clears_it() {
    let env = TestEnv::new();
    let mut canaries = goodfetch_test_support::Canaries::new(env.seed());
    let acct_canary = canaries
        .plant(goodfetch_test_support::SecretKind::TypedPassword)
        .value()
        .to_owned();
    let imp_canary = canaries
        .plant(goodfetch_test_support::SecretKind::TypedPassword)
        .value()
        .to_owned();
    let gone_canary = canaries
        .plant(goodfetch_test_support::SecretKind::TypedPassword)
        .value()
        .to_owned();

    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("state.json");
    std::fs::write(
        &state_file,
        serde_json::to_vec(&json!({
            "cookies": [{
                "name": "imp_tok",
                "value": imp_canary,
                "domain": "app.example",
                "path": "/",
                "expires": -1,
                "httpOnly": true,
                "secure": true,
                "sameSite": "Lax",
            }],
            "origins": [],
        }))
        .unwrap(),
    )
    .unwrap();

    let reply = call_live(
        &env,
        "test.pool_session_state_persists_across_resume",
        json!({
            "run_id": "pool-state-resume",
            "state_file": state_file.to_string_lossy(),
            "acct_canary": acct_canary,
            "imp_canary": imp_canary,
            "gone_canary": gone_canary,
        }),
    );

    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(
        reply["result"],
        json!({
            "persisted_ids": ["account.session-1", "imported.session-1"],
            "account_durable": [["acct_tok", acct_canary]],
            "account_live_has_acct": true,
            "imported_durable": [["imp_tok", imp_canary]],
            "imported_live_has_imp": true,
            "retired_durable": [],
        }),
        "{reply}"
    );

    let leaks = canaries
        .leaks(&[goodfetch_test_support::Output::Path(env.home())])
        .unwrap();
    assert!(
        leaks.is_empty(),
        "pool Session state leaked plaintext onto disk: {leaks:?}"
    );
}

async fn pool_session_retire_cleans_all_paths(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::page::storage::NewCookie;

    use super::PooledSession;

    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(settings)).await?;
    let browser = browser_run(&run, &context);

    let fake1 = start_fake_storage_cdp("https://app.example");
    let fake2 = start_fake_storage_cdp("https://app.example");
    let fake3 = start_fake_storage_cdp("https://app.example");
    let make_sessions = |url: &str| {
        Sessions::new(
            (Vec::new(), Launcher::cdp_endpoint(url, None)),
            Interception::default(),
            Dialogs::default(),
            Approvals::default(),
            Arc::new(ProgramPages),
        )
    };
    let pooled_of = |id: &str| PooledSession {
        id: SessionId(id.to_owned()),
        source: Some(None),
        source_origin: None,
        address_ordinal: None,
        proxy_kind: None,
        place: HeldPlace::default(),
        local_cdp: None,
    };

    let read_persisted_ids = || {
        let state = run.state.clone();
        async move {
            state.write(|_| Ok(())).await.unwrap();
            state
                .read(|connection| {
                    let mut stmt = connection.prepare_cached(
                        "SELECT pool_id FROM pool_session_state ORDER BY pool_id",
                    )?;
                    stmt.query_map([], |row| row.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .await
                .unwrap()
        }
    };

    let pre_before = pooled_of("pre_before.session-1");
    let pre_after = pooled_of("pre_after.session-1");
    let crashed = pooled_of("crashed.session-1");
    let panicked = pooled_of("panicked.session-1");
    let raced = pooled_of("raced.session-1");

    let outcome: Result<Value, CallError> = async {
        // Phase 1: seed persisted state for all 5 pool Sessions.
        {
            let sessions1 = make_sessions(fake1.url());
            sessions1.reach(&browser, &context).await?;
            let seed_pools = vec![&pre_before, &pre_after, &crashed, &panicked, &raced];
            for (idx, pool) in seed_pools.into_iter().enumerate() {
                let sid = sessions1
                    .pool_session(&run_id, pool, super::PageOpening::own(None), &context)
                    .await?;
                sessions1
                    .add_cookies(
                        &sid,
                        vec![NewCookie {
                            name: format!("tok_{idx}"),
                            value: format!("val_{idx}"),
                            url: None,
                            domain: Some("app.example".to_owned()),
                            path: Some("/".to_owned()),
                            expires: None,
                            http_only: Some(true),
                            secure: Some(true),
                            same_site: None,
                        }],
                        &context,
                    )
                    .await?;
            }
        }
        assert_eq!(read_persisted_ids().await.len(), 5);

        // Path 1: pre-reopen retire BEFORE `reach`.
        {
            let sessions_unreached = make_sessions(fake2.url());
            sessions_unreached
                .retire(&run_id, &pre_before.id, &context)
                .await?;
            assert!(
                !read_persisted_ids()
                    .await
                    .contains(&pre_before.id.0),
                "retire before reach must delete pool_session_state row"
            );
            sessions_unreached.reach(&browser, &context).await?;
            assert!(
                sessions_unreached
                    .index
                    .peek_pool_session_state(&run_id, &pre_before.id)
                    .is_none(),
                "pre_before must not reappear in pooled_states on reach"
            );
        }

        // Paths 2, 3, 4 on resumed `sessions2`:
        {
            let sessions2 = make_sessions(fake2.url());
            sessions2.reach(&browser, &context).await?;

            // Path 2: pre-reopen retire AFTER `reach`.
            assert!(
                sessions2
                    .index
                    .peek_pool_session_state(&run_id, &pre_after.id)
                    .is_some()
            );
            sessions2.retire(&run_id, &pre_after.id, &context).await?;
            assert!(
                sessions2
                    .index
                    .peek_pool_session_state(&run_id, &pre_after.id)
                    .is_none(),
                "pre-reopen retire must clear runs.pooled_states"
            );
            assert!(
                !read_persisted_ids().await.contains(&pre_after.id.0),
                "pre-reopen retire must delete pool_session_state row"
            );

            // Path 3: Crashed session retired via `Sessions::retire`.
            let crashed_sid = sessions2
                .pool_session(&run_id, &crashed, super::PageOpening::own(None), &context)
                .await?;
            let crashed_open = sessions2.index.session(&crashed_sid).expect("crashed open");
            let _ = crashed_open
                .life
                .apply(super::SessionEvent::BrowserCrash, None)?;
            sessions2.retire(&run_id, &crashed.id, &context).await?;
            assert!(
                !read_persisted_ids().await.contains(&crashed.id.0),
                "retiring a Crashed pool Session must delete pool_session_state row"
            );

            // Path 4: `end_session_with` with `crashed == true` (`SessionEffect::Release`).
            let panicked_sid = sessions2
                .pool_session(&run_id, &panicked, super::PageOpening::own(None), &context)
                .await?;
            let panicked_open = sessions2
                .index
                .session(&panicked_sid)
                .expect("panicked open");
            let _ = panicked_open
                .life
                .apply(super::SessionEvent::BrowserCrash, None)?;
            let release_effect = panicked_open.life.apply(super::SessionEvent::Close, None)?;
            assert_eq!(release_effect, super::SessionEffect::Release);
            sessions2
                .end_session_with(
                    &panicked_open,
                    &panicked_sid,
                    release_effect,
                    &Ending::Closed(goodfetch_protocol::connection::ClosedValue::Session),
                )
                .await?
                .unwrap();
            assert!(
                !read_persisted_ids().await.contains(&panicked.id.0),
                "end_session_with(crashed=true) on pooled Session must delete pool_session_state row"
            );
        }

        // Path 5: concurrent retire racing in-flight `cell.get_or_try_init`.
        {
            let sessions3 = make_sessions(fake3.url());
            sessions3.reach(&browser, &context).await?;

            let cell = sessions3
                .index
                .pool_session_cell(&browser.identity, &raced.id)?;
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());

            let entered_task = Arc::clone(&entered);
            let release_task = Arc::clone(&release);
            let sessions3_open = sessions3.clone();
            let browser_open = Arc::clone(&browser);
            let context_open = context.clone();
            let raced_open = PooledSession {
                id: raced.id.clone(),
                source: Some(None),
                source_origin: None,
                address_ordinal: None,
                proxy_kind: None,
                place: HeldPlace::default(),
                local_cdp: None,
            };
            let init_task = tokio::spawn(async move {
                cell.get_or_try_init(|| async move {
                    entered_task.notify_one();
                    release_task.notified().await;
                    let sealed = sessions3_open
                        .index
                        .peek_pool_session_state(browser_open.identity.id(), &raced_open.id);
                    let carried = match sealed {
                        Some(s) => {
                            super::opened_pool_state(&s, &raced_open.id, &browser_open, &context_open)
                                .await?
                                .carried
                        }
                        None => crate::cdp::carried::Carried::default(),
                    };
                    let resolved = ResolvedSource {
                        opened: super::OpenedSource::Carried(carried),
                        source_domains: None,
                        login_audit: None,
                        presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
                        reimport_source: None,
                        source_layer: None,
                    };
                    let (identity, emulation) = super::session_plans(
                        &super::Values::default(),
                        &browser_open.identity,
                        None,
                        &context_open,
                    )?;
                    sessions3_open
                        .open_held_with_settings(
                            &browser_open,
                            &resolved,
                            super::SessionPlans {
                                identity: &identity,
                                emulation: &emulation,
                            },
                            super::HeldSettings {
                                own: &super::Values::default(),
                                own_source: Some(None),
                                restored_from_state: true,
                            },
                            super::Opener::Pool {
                                id: raced_open.id.clone(),
                                address_ordinal: None,
                                proxy_kind: None,
                                local_cdp: None,
                            },
                            &context_open,
                        )
                        .await
                })
                .await
                .copied()
            });

            entered.notified().await;
            let sessions3_retire = sessions3.clone();
            let run_id_retire = run_id.clone();
            let raced_id_retire = raced.id.clone();
            let context_retire = context.clone();
            let retire_task = tokio::spawn(async move {
                sessions3_retire
                    .retire(&run_id_retire, &raced_id_retire, &context_retire)
                    .await
            });
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert!(
                !retire_task.is_finished(),
                "retire must wait for in-flight get_or_try_init rather than returning early"
            );
            release.notify_one();
            let init_res = init_task.await.unwrap();
            let retire_res = retire_task.await.unwrap();
            assert!(retire_res.is_ok(), "retire failed: {retire_res:?}");
            if let Ok(pos) = init_res {
                let sid = super::session_id(&run_id, pos);
                assert!(
                    sessions3.index.session(&sid).is_none(),
                    "raced Session must be closed after concurrent retire"
                );
            }
        }

        let remaining = read_persisted_ids().await;
        Ok(json!({ "remaining": remaining }))
    }
    .await;

    let_go(&run).await;
    fake1.shutdown();
    fake2.shutdown();
    fake3.shutdown();
    outcome
}

/// `Sessions::retire` cleans up `runs.pooled_states` and `pool_session_state`
/// across pre-reopen retire (before and after `reach`), `Crashed` pool
/// Sessions, `end_session_with` with `crashed == true`, and concurrent
/// `cell.get_or_try_init` races (ADR 0056; #1615).
///
/// Covers: `story:6-255`
#[test]
fn pool_session_retire_cleans_pre_reopen_crash_and_concurrent_open() {
    let env = TestEnv::new();
    let reply = call_live(
        &env,
        "test.pool_session_retire_cleans_all_paths",
        json!({ "run_id": "pool-retire-all-paths" }),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"], json!({ "remaining": [] }), "{reply}");
}

async fn pool_session_preserves_identity_across_resume(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::settings::session_source::{BrowserName, SessionSource};

    use super::PooledSession;

    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(settings)).await?;
    let browser = browser_run(&run, &context);
    let current_machine = context.runs().machine().await.unwrap();

    let fake1 = start_fake_storage_cdp("https://app.example");
    let fake2 = start_fake_storage_cdp("https://app.example");
    let make_sessions = |url: &str| {
        Sessions::new(
            (Vec::new(), Launcher::cdp_endpoint(url, None)),
            Interception::default(),
            Dialogs::default(),
            Approvals::default(),
            Arc::new(ProgramPages),
        )
    };
    let carried_cookie = |name: &str, value: &str| {
        crate::cdp::carried::Carried::from_imported(crate::state_import::ImportedState {
            cookies: vec![crate::state_import::ImportedCookie {
                name: name.to_owned(),
                value: value.to_owned(),
                domain: "app.example".to_owned(),
                path: "/".to_owned(),
                expires: None,
                http_only: true,
                secure: true,
                same_site: None,
            }],
            origins: Vec::new(),
            virtual_authenticators: None,
        })
    };

    let installed_source = SessionSource::InstalledBrowser {
        browser: BrowserName::Chromium,
        chromium_profile: None,
        domains: vec!["app.example".to_owned()],
        path: Some("/nonexistent/profile/must-not-be-read".to_owned()),
        executable: Some("/nonexistent/chrome".to_owned()),
    };
    let saved_source = SessionSource::SavedIdentity {
        name: "deleted-alice".to_owned(),
    };
    let pooled_of = |id: &str, source: SessionSource| PooledSession {
        id: SessionId(id.to_owned()),
        source: Some(Some(source)),
        source_origin: None,
        address_ordinal: None,
        proxy_kind: None,
        place: HeldPlace::default(),
        local_cdp: None,
    };

    let imported_pool = pooled_of("installed.session-1", installed_source.clone());
    let wrong_machine_pool = pooled_of("wrong_machine.session-1", installed_source);
    let saved_del_pool = pooled_of("saved_del.session-1", saved_source);

    let outcome: Result<Value, CallError> = async {
        // Engine 1: persist all 3 pool Sessions via `open_held_with_settings`.
        {
            let sessions1 = make_sessions(fake1.url());
            sessions1.reach(&browser, &context).await?;
            let (identity, emulation) =
                super::session_plans(&super::Values::default(), &browser.identity, None, &context)?;

            let imported_resolved = ResolvedSource {
                opened: super::OpenedSource::Imported(Box::new(super::ImportedSession {
                    carried: carried_cookie("who", "imp_fr"),
                    locale: Some("fr-FR".to_owned()),
                    timezone_id: Some("Europe/Paris".to_owned()),
                    machine_binding: current_machine.clone(),
                    warnings: Vec::new(),
                })),
                source_domains: None,
                login_audit: None,
                presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
                reimport_source: None,
                source_layer: Some(SettingsLayer::Run),
            };
            sessions1
                .open_held_with_settings(
                    &browser,
                    &imported_resolved,
                    super::SessionPlans {
                        identity: &identity,
                        emulation: &emulation,
                    },
                    super::HeldSettings {
                        own: &super::Values::default(),
                        own_source: imported_pool.source.clone(),
                        restored_from_state: false,
                    },
                    super::Opener::Pool {
                        id: imported_pool.id.clone(),
                        address_ordinal: None,
                        proxy_kind: None,
                        local_cdp: None,
                    },
                    &context,
                )
                .await?;

            let wrong_machine_resolved = ResolvedSource {
                opened: super::OpenedSource::Imported(Box::new(super::ImportedSession {
                    carried: carried_cookie("who", "bound_other"),
                    locale: Some("fr-FR".to_owned()),
                    timezone_id: Some("Europe/Paris".to_owned()),
                    machine_binding: "other-machine-xyz".to_owned(),
                    warnings: Vec::new(),
                })),
                source_domains: None,
                login_audit: None,
                presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
                reimport_source: None,
                source_layer: Some(SettingsLayer::Run),
            };
            // Persist `wrong_machine.session-1` directly via `write_session_state`
            // (bypassing open-time check on Engine 1, simulating a Run started on
            // `other-machine-xyz` and resumed on `current_machine`).
            let wrong_cell_pos = sessions1
                .open_held_with_settings(
                    &browser,
                    &ResolvedSource {
                        opened: super::OpenedSource::Imported(Box::new(super::ImportedSession {
                            carried: carried_cookie("who", "bound_other"),
                            locale: Some("fr-FR".to_owned()),
                            timezone_id: Some("Europe/Paris".to_owned()),
                            machine_binding: current_machine.clone(),
                            warnings: Vec::new(),
                        })),
                        source_domains: None,
                        login_audit: None,
                        presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
                        reimport_source: None,
                        source_layer: Some(SettingsLayer::Run),
                    },
                    super::SessionPlans {
                        identity: &identity,
                        emulation: &emulation,
                    },
                    super::HeldSettings {
                        own: &super::Values::default(),
                        own_source: wrong_machine_pool.source.clone(),
                        restored_from_state: false,
                    },
                    super::Opener::Pool {
                        id: wrong_machine_pool.id.clone(),
                        address_ordinal: None,
                        proxy_kind: None,
                        local_cdp: None,
                    },
                    &context,
                )
                .await?;
            let _ = wrong_cell_pos;
            // Overwrite `wrong_machine.session-1`'s sealed row with `other-machine-xyz` binding.
            let wrong_payload = super::PersistedPoolSessionState {
                carried: wrong_machine_resolved.opened.carried().unwrap().clone(),
                identity: super::PersistedPoolIdentity::from_opened(&wrong_machine_resolved.opened),
            };
            let wrong_bytes = serde_json::to_vec(&wrong_payload).unwrap();
            let wrong_sealed = browser
                .keys
                .seal(
                    &super::POOL_SESSION_STATE,
                    &wrong_machine_pool.id.0,
                    &wrong_bytes,
                )
                .await
                .unwrap();
            let wrong_key = wrong_machine_pool.id.0.clone();
            run.state
                .write(move |connection| {
                    connection
                        .prepare_cached(
                            "INSERT INTO pool_session_state (pool_id, state) VALUES (?1, ?2) \
                             ON CONFLICT(pool_id) DO UPDATE SET state = excluded.state",
                        )?
                        .execute(rusqlite::params![wrong_key, wrong_sealed])
                        .map(drop)
                })
                .await
                .unwrap();

            let saved_resolved = ResolvedSource {
                opened: super::OpenedSource::SavedIdentity(Box::new(
                    crate::saved_identity::LoadedForSession {
                        name: "deleted-alice".to_owned(),
                        access_mode: "standard".to_owned(),
                        browser_family: "chromium".to_owned(),
                        user_agent: Some("PoolSavedUA/1.0".to_owned()),
                        identity_seed: super::IdentitySeed(42_4242),
                        locale: Some("de-DE".to_owned()),
                        timezone_id: Some("Europe/Berlin".to_owned()),
                        proxy_binding: None,
                        narrowing: None,
                        machine_binding: Some(current_machine.clone()),
                        was_lent: false,
                        carried: carried_cookie("who", "saved_de"),
                    },
                )),
                source_domains: None,
                login_audit: None,
                presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
                reimport_source: None,
                source_layer: Some(SettingsLayer::Run),
            };
            sessions1
                .open_held_with_settings(
                    &browser,
                    &saved_resolved,
                    super::SessionPlans {
                        identity: &identity,
                        emulation: &emulation,
                    },
                    super::HeldSettings {
                        own: &super::Values::default(),
                        own_source: saved_del_pool.source.clone(),
                        restored_from_state: false,
                    },
                    super::Opener::Pool {
                        id: saved_del_pool.id.clone(),
                        address_ordinal: None,
                        proxy_kind: None,
                        local_cdp: None,
                    },
                    &context,
                )
                .await?;

            run.state.write(|_| Ok(())).await.unwrap();
        }

        // Engine 2 (resume): reopen all 3 from `pool_session_state`.
        let sessions2 = make_sessions(fake2.url());
        sessions2.reach(&browser, &context).await?;

        let imp_sid = sessions2
            .pool_session(
                &run_id,
                &imported_pool,
                super::PageOpening::own(None),
                &context,
            )
            .await?;
        let imp_open = sessions2.index.session(&imp_sid).expect("imported open");
        let imp_locale = imp_open.effective_locale.clone();
        let imp_tz = imp_open.effective_timezone.clone();
        let imp_binding = imp_open.machine_binding.clone();
        let imp_cookies: Vec<(String, String)> = sessions2
            .get_cookies(&imp_sid, &context)
            .await?
            .into_iter()
            .map(|c| (c.name, c.value))
            .collect();

        let saved_sid = sessions2
            .pool_session(
                &run_id,
                &saved_del_pool,
                super::PageOpening::own(None),
                &context,
            )
            .await?;
        let saved_open = sessions2.index.session(&saved_sid).expect("saved open");
        let saved_locale = saved_open.effective_locale.clone();
        let saved_tz = saved_open.effective_timezone.clone();
        let saved_ua = saved_open.effective_user_agent.clone();
        let saved_seed = saved_open.identity_seed.0;
        let saved_cookies: Vec<(String, String)> = sessions2
            .get_cookies(&saved_sid, &context)
            .await?
            .into_iter()
            .map(|c| (c.name, c.value))
            .collect();

        let wrong_err = sessions2
            .pool_session(
                &run_id,
                &wrong_machine_pool,
                super::PageOpening::own(None),
                &context,
            )
            .await
            .expect_err("mismatched machine_binding must be refused")
            .code()
            .to_owned();

        Ok(json!({
            "imp_locale": imp_locale,
            "imp_tz": imp_tz,
            "imp_binding_matches": imp_binding.as_deref() == Some(current_machine.as_str()),
            "imp_has_cookie": imp_cookies.iter().any(|(n, v)| n == "who" && v == "imp_fr"),
            "saved_locale": saved_locale,
            "saved_tz": saved_tz,
            "saved_ua": saved_ua,
            "saved_seed": saved_seed,
            "saved_has_cookie": saved_cookies.iter().any(|(n, v)| n == "who" && v == "saved_de"),
            "wrong_err": wrong_err,
        }))
    }
    .await;

    let_go(&run).await;
    fake1.shutdown();
    fake2.shutdown();
    outcome
}

/// Persisted `pool_session_state` preserves `InstalledBrowser` `locale`,
/// `timezone_id`, and `machine_binding` (enforcing `session_bound_to_machine`
/// on mismatched machines) as well as `SavedIdentity` metadata even when the
/// Saved identity was deleted from disk before resume (ADR 0056; #1615).
///
/// Covers: `story:6-255`, `error:session_bound_to_machine`
#[test]
fn pool_session_preserves_installed_browser_identity_and_deleted_saved_identity_across_resume() {
    let env = TestEnv::new();
    let reply = call_live(
        &env,
        "test.pool_session_preserves_identity_across_resume",
        json!({ "run_id": "pool-identity-resume" }),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(
        reply["result"],
        json!({
            "imp_locale": "fr-FR",
            "imp_tz": "Europe/Paris",
            "imp_binding_matches": true,
            "imp_has_cookie": true,
            "saved_locale": "de-DE",
            "saved_tz": "Europe/Berlin",
            "saved_ua": "PoolSavedUA/1.0",
            "saved_seed": 42_4242,
            "saved_has_cookie": true,
            "wrong_err": "session_bound_to_machine",
        }),
        "{reply}"
    );
}

async fn pre_reach_retired_liveness_and_boundedness(
    _params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::run::RunInstance;

    let sessions = table();
    let seed_row = |run: &RunParts, pool_id: &str| {
        let key = pool_id.to_owned();
        let state = run.state.clone();
        async move {
            state
                .write(move |connection| {
                    connection
                        .prepare_cached(
                            "INSERT OR REPLACE INTO pool_session_state (pool_id, state) VALUES (?1, ?2)",
                        )?
                        .execute(rusqlite::params![key, vec![1_u8, 2, 3]])
                        .map(drop)
                })
                .await
                .unwrap();
        }
    };
    let persisted_ids = |run: &RunParts| {
        let state = run.state.clone();
        async move {
            state.write(|_| Ok(())).await.unwrap();
            state
                .read(|connection| {
                    let mut stmt = connection.prepare_cached(
                        "SELECT pool_id FROM pool_session_state ORDER BY pool_id",
                    )?;
                    stmt.query_map([], |row| row.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .await
                .unwrap()
        }
    };

    // 1. Unknown run_id leaves `pre_reach_retired` empty.
    let unknown_id = RunId::parse("unknown-pre-reach-run").unwrap();
    sessions
        .retire(&unknown_id, &SessionId("session-1".to_owned()), &context)
        .await?;
    assert!(
        sessions.index.entries().pre_reach_retired.is_empty(),
        "unknown run_id must not populate pre_reach_retired"
    );

    // 2. Ended run_id leaves `pre_reach_retired` empty.
    let ended_id = RunId::parse("ended-pre-reach-run").unwrap();
    let ended_run = started(&ended_id, &context).await?;
    let_go(&ended_run).await;
    let _ = context.runs().ended(ended_id.clone()).await.unwrap();
    sessions
        .retire(&ended_id, &SessionId("session-1".to_owned()), &context)
        .await?;
    assert!(
        sessions.index.entries().pre_reach_retired.is_empty(),
        "ended run_id must not populate pre_reach_retired"
    );

    // 3. `strict_http` Run skips SQLite completely and leaves `pre_reach_retired` empty.
    let strict_id = RunId::parse("strict-http-pre-reach-run").unwrap();
    let (strict_settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Foxhound),
            settings: serde_json::from_value(json!({ "fetch": { "strict_http": true } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let Started::New(strict_run) = context
        .runs()
        .start(Start {
            run_id: Some(strict_id.clone()),
            tags: Tags::default(),
            kind: RunKind::Crawl,
            needs: Product::Foxhound,
            inputs: BTreeMap::new(),
            ended_by: EndedBy::Driver,
            initialize: None,
            initialize_sealed: None,
            policy_version: None,
            weakened: Vec::new(),
            binding: None,
            clean_up_digest: None,
            checkpoint_interval: None,
            timeout: None,
            settings: Some(strict_settings),
            detached: false,
        })
        .await
        .map_err(goodfetch_engine::run::start_error)?
    else {
        panic!("expected fresh strict_http Run");
    };
    seed_row(&strict_run, "strict-s1").await;
    sessions
        .retire(&strict_id, &SessionId("strict-s1".to_owned()), &context)
        .await?;
    assert!(
        sessions.index.entries().pre_reach_retired.is_empty(),
        "strict_http Run must not populate pre_reach_retired"
    );
    assert_eq!(
        persisted_ids(&strict_run).await,
        vec!["strict-s1".to_owned()],
        "strict_http Run must perform 0 SQLite deletes/reads on retire"
    );
    let_go(&strict_run).await;

    // 4. 100 cookieless retires on a live unreached Run leave `pre_reach_retired` empty;
    // retiring a persisted session deletes the SQLite row, records the ID, and
    // cleans up `pre_reach_retired` automatically when the Run ends unreached.
    let unreached_id = RunId::parse("unreached-http-only-run").unwrap();
    let unreached_run = started(&unreached_id, &context).await?;
    for idx in 0..100 {
        sessions
            .retire(
                &unreached_id,
                &SessionId(format!("http.session-{idx}")),
                &context,
            )
            .await?;
    }
    assert!(
        sessions.index.entries().pre_reach_retired.is_empty(),
        "100 cookieless unreached retires must leave pre_reach_retired empty"
    );

    seed_row(&unreached_run, "persisted-s1").await;
    sessions
        .retire(
            &unreached_id,
            &SessionId("persisted-s1".to_owned()),
            &context,
        )
        .await?;
    assert!(
        persisted_ids(&unreached_run).await.is_empty(),
        "pre-reach retire must delete the persisted pool_session_state row"
    );
    assert!(
        sessions
            .index
            .entries()
            .pre_reach_retired
            .get(&unreached_id)
            .is_some_and(|(_, retired)| retired.contains(&SessionId("persisted-s1".to_owned()))),
        "pre-reach retire of a persisted row must record its ID until reach or Run end"
    );
    let_go(&unreached_run).await;
    let _ = context.runs().ended(unreached_id.clone()).await.unwrap();
    assert!(
        sessions.index.entries().pre_reach_retired.is_empty(),
        "ending an unreached Run must clean up pre_reach_retired automatically"
    );

    // 5. `reach_run` scopes `pre_reach_retired` by `Option<RunInstance>` so a
    // stale entry from a prior instance never poisons a newer Run with the same ID.
    let scoped_id = RunId::parse("scoped-instance-run").unwrap();
    let scoped_run = started(&scoped_id, &context).await?;
    seed_row(&scoped_run, "keep-me").await;
    {
        let mut entries = sessions.index.entries();
        entries.pre_reach_retired.insert(
            scoped_id.clone(),
            (
                Some(RunInstance::from_bytes([0xAB; 16])),
                std::collections::BTreeSet::from([SessionId("keep-me".to_owned())]),
            ),
        );
    }
    let scoped_browser = browser_run(&scoped_run, &context);
    sessions.reach(&scoped_browser, &context).await?;
    assert!(
        sessions
            .index
            .peek_pool_session_state(&scoped_id, &SessionId("keep-me".to_owned()))
            .is_some(),
        "stale pre_reach_retired entry with mismatched RunInstance must not discard new Run's pooled_states"
    );
    assert!(
        sessions.index.entries().pre_reach_retired.is_empty(),
        "reach_run must remove stale pre_reach_retired entry even on instance mismatch"
    );
    let_go(&scoped_run).await;

    Ok(json!({ "ok": true }))
}

/// `pre_reach_retired` is live-gated, skips `strict_http` Runs with zero
/// SQLite access, stays empty across 100 cookieless unreached retires, cleans
/// up automatically when an unreached Run ends, and scopes drains by
/// `RunInstance` (#1615).
///
/// Covers: `story:6-255`
#[test]
fn pre_reach_retired_is_live_gated_bounded_and_cleaned_on_run_end() {
    let env = TestEnv::new();
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(crate::contribution(Vec::new()))
        .with(Contribution::new("test").with_handler(Handler::new(
            &PRE_REACH_RETIRED_LIVENESS_AND_BOUNDEDNESS,
            pre_reach_retired_liveness_and_boundedness,
        )));
    let engine = Engine::new(identity, &composition).unwrap();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");
    let reply = rt.block_on(async {
        let deps = dependencies(&env, false);
        let (network, dialer) = transport::in_memory();
        let client = async {
            let (reader, mut writer) = dialer.connect().await.unwrap().split();
            let mut lines = BufReader::new(reader).lines();
            let mut call_rpc = async |id: i64, method: &str, params: Value| {
                let mut line = serde_json::to_vec(
                    &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
                )
                .unwrap();
                line.push(b'\n');
                writer.write_all(&line).await.unwrap();
                loop {
                    let line = lines.next_line().await.unwrap().unwrap();
                    let message: Value = serde_json::from_str(&line).unwrap();
                    if message["id"] == json!(id) {
                        return message;
                    }
                }
            };
            let hello = call_rpc(
                1,
                "hello",
                json!({
                    "protocol_version": "0.1",
                    "surface": "rust",
                    "needs": "foxhound",
                    "product_version": "1.4.0",
                }),
            )
            .await;
            assert!(hello.get("error").is_none(), "{hello}");
            call_rpc(
                2,
                PRE_REACH_RETIRED_LIVENESS_AND_BOUNDEDNESS.name,
                json!({}),
            )
            .await
        };
        let (ran, reply) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            client
        );
        ran.unwrap();
        reply
    });
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"], json!({ "ok": true }), "{reply}");
}

async fn pool_session_write_cancel_safety(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    use goodfetch_protocol::page::SessionId;

    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(settings)).await?;
    let browser = browser_run(&run, &context);
    let fake = start_fake_storage_cdp("https://app.example");
    let sessions = Sessions::new(
        (Vec::new(), Launcher::cdp_endpoint(fake.url(), None)),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    let read_persisted_ids = || {
        let state = run.state.clone();
        async move {
            state
                .read(|connection| {
                    let mut stmt = connection.prepare_cached(
                        "SELECT pool_id FROM pool_session_state ORDER BY pool_id",
                    )?;
                    stmt.query_map([], |row| row.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .await
                .unwrap()
        }
    };
    let carried_cookie = |value: &str| {
        crate::cdp::carried::Carried::from_imported(crate::state_import::ImportedState {
            cookies: vec![crate::state_import::ImportedCookie {
                name: "tok".to_owned(),
                value: value.to_owned(),
                domain: "app.example".to_owned(),
                path: "/".to_owned(),
                expires: None,
                http_only: false,
                secure: false,
                same_site: None,
            }],
            origins: Vec::new(),
            virtual_authenticators: None,
        })
    };

    let outcome: Result<Value, CallError> = async {
        sessions.reach(&browser, &context).await?;
        let pool_id = SessionId("cancel.session-1".to_owned());
        let (identity, emulation) =
            super::session_plans(&super::Values::default(), &browser.identity, None, &context)?;
        let pos = sessions
            .open_held_with_settings(
                &browser,
                &fresh_source(),
                super::SessionPlans {
                    identity: &identity,
                    emulation: &emulation,
                },
                super::HeldSettings {
                    own: &super::Values::default(),
                    own_source: Some(None),
                    restored_from_state: false,
                },
                super::Opener::Pool {
                    id: pool_id.clone(),
                    address_ordinal: None,
                    proxy_kind: None,
                    local_cdp: None,
                },
                &context,
            )
            .await?;
        let sid = super::session_id(&run_id, pos);
        let open = sessions.index.session(&sid).expect("pooled session open");
        assert!(
            !open.pool_has_saved_state.load(crate::sync::Ordering::Relaxed),
            "fresh anonymous pooled session starts without saved state"
        );

        // Pre-warm `run.keys` so `write_pool_session_state`'s first pending
        // point is the `write_deferred(INSERT ...)` await.
        let _ = browser
            .keys
            .seal(&super::POOL_SESSION_STATE, "warmup", b"{}")
            .await
            .unwrap();

        // Poll `write_pool_session_state` until `pool_has_saved_state` flips
        // and `write_deferred` returns `Poll::Pending`, then drop the future.
        let mut saved = open.saved_state.lock().await;
        assert!(!saved.has_persisted_row);
        {
            let mut fut = std::pin::pin!(super::write_pool_session_state(
                &open,
                carried_cookie("queued-before-cancel"),
                &mut saved,
            ));
            let cancelled_pending = std::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
                Poll::Pending if open.pool_has_saved_state.load(crate::sync::Ordering::Relaxed) => {
                    Poll::Ready(true)
                }
                Poll::Pending => Poll::Pending,
                Poll::Ready(_) => Poll::Ready(false),
            })
            .await;
            assert!(
                cancelled_pending,
                "expected write_pool_session_state to suspend at write_deferred after marking persisted"
            );
        }
        assert!(
            saved.has_persisted_row,
            "cancelled INSERT must keep has_persisted_row == true"
        );
        assert!(
            open.pool_has_saved_state.load(crate::sync::Ordering::Relaxed),
            "cancelled INSERT must keep pool_has_saved_state == true"
        );

        // Flush writer so the queued INSERT is confirmed on disk.
        run.state.write(|_| Ok(())).await.unwrap();
        assert_eq!(
            read_persisted_ids().await,
            vec!["cancel.session-1".to_owned()],
            "queued INSERT committed despite caller cancellation"
        );

        // Clearing to empty must now DELETE the committed row (not short-circuit).
        super::write_pool_session_state(&open, crate::cdp::carried::Carried::default(), &mut saved)
            .await
            .unwrap();
        assert!(!saved.has_persisted_row);
        assert!(!open.pool_has_saved_state.load(crate::sync::Ordering::Relaxed));
        run.state.write(|_| Ok(())).await.unwrap();
        assert!(
            read_persisted_ids().await.is_empty(),
            "subsequent empty write must DELETE the row written by the cancelled INSERT"
        );

        // Repeat cancel and prove `Sessions::retire` also deletes the row.
        {
            let mut fut = std::pin::pin!(super::write_pool_session_state(
                &open,
                carried_cookie("queued-before-retire"),
                &mut saved,
            ));
            let cancelled_pending = std::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
                Poll::Pending if open.pool_has_saved_state.load(crate::sync::Ordering::Relaxed) => {
                    Poll::Ready(true)
                }
                Poll::Pending => Poll::Pending,
                Poll::Ready(_) => Poll::Ready(false),
            })
            .await;
            assert!(cancelled_pending);
        }
        drop(saved);
        run.state.write(|_| Ok(())).await.unwrap();
        assert_eq!(
            read_persisted_ids().await,
            vec!["cancel.session-1".to_owned()]
        );
        sessions.retire(&run_id, &pool_id, &context).await?;
        run.state.write(|_| Ok(())).await.unwrap();
        assert!(
            read_persisted_ids().await.is_empty(),
            "retire after cancelled INSERT must delete the pool_session_state row"
        );
        Ok(json!({ "ok": true }))
    }
    .await;

    let_go(&run).await;
    fake.shutdown();
    outcome
}

/// Dropping `write_pool_session_state` while awaiting `write_deferred(INSERT)`
/// preserves `has_persisted_row == true` and `pool_has_saved_state == true` so
/// a subsequent clear or `Sessions::retire` still deletes the committed SQLite
/// row (#1615).
///
/// Covers: `story:6-255`
#[test]
fn cancelled_pool_session_write_keeps_has_persisted_row_true_so_retire_deletes_row() {
    let env = TestEnv::new();
    let reply = call_live(
        &env,
        "test.pool_session_write_cancel_safety",
        json!({ "run_id": "pool-write-cancel-safety" }),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"], json!({ "ok": true }), "{reply}");
}

async fn pool_session_cancel_revert_and_consent_scope(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::page::storage::NewCookie;

    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(settings)).await?;
    let browser = browser_run(&run, &context);
    let fake = start_fake_storage_cdp("https://app.example");
    let sessions = Sessions::new(
        (Vec::new(), Launcher::cdp_endpoint(fake.url(), None)),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    let carried_cookie = |value: &str| {
        crate::cdp::carried::Carried::from_imported(crate::state_import::ImportedState {
            cookies: vec![crate::state_import::ImportedCookie {
                name: "tok".to_owned(),
                value: value.to_owned(),
                domain: "app.example".to_owned(),
                path: "/".to_owned(),
                expires: None,
                http_only: false,
                secure: false,
                same_site: None,
            }],
            origins: Vec::new(),
            virtual_authenticators: None,
        })
    };
    let read_persisted = |pool_id: &SessionId| {
        let state = run.state.clone();
        let keys = browser.keys.clone();
        let key = pool_id.0.clone();
        let key_open = pool_id.0.clone();
        async move {
            state.write(|_| Ok(())).await.unwrap();
            let sealed: Option<super::Sealed> = state
                .read(move |connection| {
                    use rusqlite::OptionalExtension as _;
                    connection
                        .prepare_cached("SELECT state FROM pool_session_state WHERE pool_id = ?1")?
                        .query_row(rusqlite::params![key], |row| row.get(0))
                        .optional()
                })
                .await
                .unwrap();
            match sealed {
                None => None,
                Some(blob) => {
                    let bytes = keys
                        .open(&super::POOL_SESSION_STATE, &key_open, &blob)
                        .await
                        .unwrap();
                    let payload: super::PersistedPoolSessionState =
                        serde_json::from_slice(&bytes).unwrap();
                    Some(payload)
                }
            }
        }
    };
    let cancel_on_first_pending =
        |open: Arc<super::Session>, carried: crate::cdp::carried::Carried| async move {
            let mut saved = open.saved_state.lock().await;
            let mut fut =
                std::pin::pin!(super::write_pool_session_state(&open, carried, &mut saved));
            let suspended = std::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
                Poll::Pending => Poll::Ready(true),
                Poll::Ready(_) => Poll::Ready(false),
            })
            .await;
            assert!(
                suspended,
                "expected write_pool_session_state to suspend at write_deferred"
            );
        };

    let outcome: Result<Value, CallError> = async {
        sessions.reach(&browser, &context).await?;
        let (identity, emulation) =
            super::session_plans(&super::Values::default(), &browser.identity, None, &context)?;

        // Pre-warm `run.keys` so `seal` completes before the first `Poll::Pending`
        // at `write_deferred`.
        let _ = browser
            .keys
            .seal(&super::POOL_SESSION_STATE, "warmup", b"{}")
            .await
            .unwrap();

        // 1. Blocker 4 (anonymous pool): commit `c1`, cancel `INSERT c2-stale`,
        // then revert to `c1` — must overwrite `c2-stale` on disk, not short-circuit.
        let anon_pool = SessionId("revert.session-1".to_owned());
        let anon_pos = sessions
            .open_held_with_settings(
                &browser,
                &fresh_source(),
                super::SessionPlans {
                    identity: &identity,
                    emulation: &emulation,
                },
                super::HeldSettings {
                    own: &super::Values::default(),
                    own_source: Some(None),
                    restored_from_state: false,
                },
                super::Opener::Pool {
                    id: anon_pool.clone(),
                    address_ordinal: None,
                    proxy_kind: None,
                    local_cdp: None,
                },
                &context,
            )
            .await?;
        let anon_sid = super::session_id(&run_id, anon_pos);
        let anon_open = sessions.index.session(&anon_sid).expect("anon open");
        {
            let mut saved = anon_open.saved_state.lock().await;
            super::write_pool_session_state(&anon_open, carried_cookie("c1"), &mut saved)
                .await
                .unwrap();
        }
        cancel_on_first_pending(Arc::clone(&anon_open), carried_cookie("c2-stale")).await;
        let after_cancel_anon = read_persisted(&anon_pool)
            .await
            .expect("cancelled INSERT landed on disk");
        assert_eq!(after_cancel_anon.carried, carried_cookie("c2-stale"));

        {
            let mut saved = anon_open.saved_state.lock().await;
            super::write_pool_session_state(&anon_open, carried_cookie("c1"), &mut saved)
                .await
                .unwrap();
        }
        let after_revert_anon = read_persisted(&anon_pool)
            .await
            .expect("reverted row exists");
        assert_eq!(
            after_revert_anon.carried,
            carried_cookie("c1"),
            "reverting to prior last_durable after cancelled INSERT must overwrite stale row"
        );

        // 1b. Blocker 4 (cancelled DELETE): cancel `DELETE`, then re-insert `c1`.
        cancel_on_first_pending(
            Arc::clone(&anon_open),
            crate::cdp::carried::Carried::default(),
        )
        .await;
        assert!(
            read_persisted(&anon_pool).await.is_none(),
            "cancelled DELETE committed on disk"
        );
        {
            let mut saved = anon_open.saved_state.lock().await;
            super::write_pool_session_state(&anon_open, carried_cookie("c1"), &mut saved)
                .await
                .unwrap();
        }
        let after_reinsert = read_persisted(&anon_pool)
            .await
            .expect("re-insert after cancelled DELETE must write row");
        assert_eq!(after_reinsert.carried, carried_cookie("c1"));

        // 2. Blocker 4 (`pool_identity.is_some()`): start empty with Imported
        // identity, cancel `INSERT c2-stale`, then clear back to empty — must
        // overwrite `c2-stale` while preserving `identity`.
        let id_pool = SessionId("identity-clear.session-1".to_owned());
        let current_machine = context.runs().machine().await.unwrap();
        let imported_empty_source = ResolvedSource {
            opened: super::OpenedSource::Imported(Box::new(super::ImportedSession {
                carried: crate::cdp::carried::Carried::default(),
                locale: Some("en-US".to_owned()),
                timezone_id: Some("UTC".to_owned()),
                machine_binding: current_machine,
                warnings: Vec::new(),
            })),
            source_domains: None,
            login_audit: None,
            presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
            reimport_source: None,
            source_layer: Some(SettingsLayer::Run),
        };
        let id_pos = sessions
            .open_held_with_settings(
                &browser,
                &imported_empty_source,
                super::SessionPlans {
                    identity: &identity,
                    emulation: &emulation,
                },
                super::HeldSettings {
                    own: &super::Values::default(),
                    own_source: Some(None),
                    restored_from_state: false,
                },
                super::Opener::Pool {
                    id: id_pool.clone(),
                    address_ordinal: None,
                    proxy_kind: None,
                    local_cdp: None,
                },
                &context,
            )
            .await?;
        let id_sid = super::session_id(&run_id, id_pos);
        let id_open = sessions.index.session(&id_sid).expect("identity pool open");
        assert!(id_open.pool_identity.is_some());
        let initial_id_row = read_persisted(&id_pool)
            .await
            .expect("initial identity row persisted");
        assert!(initial_id_row.carried.is_empty());
        assert!(initial_id_row.identity.is_some());

        cancel_on_first_pending(Arc::clone(&id_open), carried_cookie("c2-stale")).await;
        let after_cancel_id = read_persisted(&id_pool)
            .await
            .expect("cancelled INSERT on identity pool landed");
        assert_eq!(after_cancel_id.carried, carried_cookie("c2-stale"));

        {
            let mut saved = id_open.saved_state.lock().await;
            super::write_pool_session_state(
                &id_open,
                crate::cdp::carried::Carried::default(),
                &mut saved,
            )
            .await
            .unwrap();
        }
        let after_clear_id = read_persisted(&id_pool)
            .await
            .expect("identity row retained after clear");
        assert!(
            after_clear_id.carried.is_empty(),
            "clearing identity pool to empty after cancelled INSERT must overwrite stale cookies: {:?}",
            after_clear_id.carried
        );
        assert!(after_clear_id.identity.is_some());

        // 3. Blocker 3: `persist_observed_pool_navigation` under unconfirmed
        // consent scope must NOT mutate `saved.storage` or
        // `saved.last_visible_cookies`, so repeating the same observation once
        // scope is confirmed persists it cleanly.
        let page_opened = sessions
            .new_page(
                &anon_sid,
                &Map::new(),
                &HeldPlace::default(),
                super::PageOpening::own(None),
                &context,
            )
            .await?;
        let open_page = sessions.page(&page_opened.page_id).await?;
        anon_open
            .accepted_consent
            .lock()
            .await
            .mark_scope_unconfirmed("app.example");
        {
            let mut saved = anon_open.saved_state.lock().await;
            super::persist_observed_pool_navigation(
                &open_page,
                &anon_open,
                &mut saved,
                crate::recovery::ObservedPoolState {
                    origin: "https://app.example".to_owned(),
                    cookie: String::new(),
                    items: vec![("stuck_key".to_owned(), "stuck_val".to_owned())],
                },
                false,
            )
            .await;
            assert!(
                !saved.storage.contains_key("https://app.example"),
                "unconfirmed consent scope must not mutate saved.storage"
            );
            assert!(
                !saved.last_visible_cookies.contains_key("https://app.example"),
                "unconfirmed consent scope must not mutate saved.last_visible_cookies"
            );
        }
        let during_unconfirmed = read_persisted(&anon_pool).await.expect("prior row kept");
        assert!(
            during_unconfirmed.carried.storage_map().is_empty(),
            "unconfirmed consent scope must withhold storage write"
        );

        *anon_open.accepted_consent.lock().await =
            crate::consent_walls::ConsentAcceptedState::default();
        {
            let mut saved = anon_open.saved_state.lock().await;
            super::persist_observed_pool_navigation(
                &open_page,
                &anon_open,
                &mut saved,
                crate::recovery::ObservedPoolState {
                    origin: "https://app.example".to_owned(),
                    cookie: String::new(),
                    items: vec![("stuck_key".to_owned(), "stuck_val".to_owned())],
                },
                false,
            )
            .await;
        }
        let after_confirmed = read_persisted(&anon_pool)
            .await
            .expect("confirmed storage persisted");
        assert_eq!(
            after_confirmed
                .carried
                .storage_map()
                .get("https://app.example"),
            Some(&vec![("stuck_key".to_owned(), "stuck_val".to_owned())]),
            "observing same storage after clearing unconfirmed scope must persist"
        );

        // 4. Tiny note 3: `persist_carried` (via `add_cookies`) clears
        // `saved.last_visible_cookies` so subsequent inline diffs do not read stale cookies.
        {
            let mut saved = anon_open.saved_state.lock().await;
            saved
                .last_visible_cookies
                .insert("https://app.example".to_owned(), "stale=1".to_owned());
        }
        sessions
            .add_cookies(
                &anon_sid,
                vec![NewCookie {
                    name: "added".to_owned(),
                    value: "v2".to_owned(),
                    url: None,
                    domain: Some("app.example".to_owned()),
                    path: Some("/".to_owned()),
                    expires: None,
                    http_only: Some(false),
                    secure: Some(false),
                    same_site: None,
                }],
                &context,
            )
            .await?;
        assert!(
            anon_open
                .saved_state
                .lock()
                .await
                .last_visible_cookies
                .is_empty(),
            "persist_carried must clear saved.last_visible_cookies"
        );

        Ok(json!({ "ok": true }))
    }
    .await;

    let_go(&run).await;
    fake.shutdown();
    outcome
}

/// Regression for R3 Blockers 3 & 4 and `persist_carried`:
/// - Cancelling `write_pool_session_state` mid-`write_deferred` (`INSERT` or `DELETE`)
///   invalidates `last_durable`, so reverting to prior state or clearing an
///   identity-backed pool to empty overwrites the stale SQLite row.
/// - `persist_observed_pool_navigation` leaves `saved.storage` and
///   `saved.last_visible_cookies` untouched when persistence is withheld by
///   unconfirmed consent scope, so repeating the observation after confirmation persists.
/// - `persist_carried` clears `saved.last_visible_cookies`.
///
/// Covers: `story:6-255`
#[test]
fn pool_session_cancel_revert_identity_clear_and_unconfirmed_consent_scope() {
    let env = TestEnv::new();
    let reply = call_live(
        &env,
        "test.pool_session_cancel_revert_and_consent_scope",
        json!({ "run_id": "pool-cancel-revert-consent" }),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"], json!({ "ok": true }), "{reply}");
}

async fn pool_session_r4_regressions(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    use goodfetch_protocol::page::SessionId;

    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(settings)).await?;
    let browser = browser_run(&run, &context);
    let fake = start_fake_storage_cdp("https://app.example");
    let sessions = Sessions::new(
        (Vec::new(), Launcher::cdp_endpoint(fake.url(), None)),
        Interception::default(),
        Dialogs::default(),
        Approvals::default(),
        Arc::new(ProgramPages),
    );
    let carried_cookie = |value: &str| {
        crate::cdp::carried::Carried::from_imported(crate::state_import::ImportedState {
            cookies: vec![crate::state_import::ImportedCookie {
                name: "tok".to_owned(),
                value: value.to_owned(),
                domain: "app.example".to_owned(),
                path: "/".to_owned(),
                expires: None,
                http_only: false,
                secure: false,
                same_site: None,
            }],
            origins: Vec::new(),
            virtual_authenticators: None,
        })
    };
    let read_pool_persisted = |pool_id: &SessionId| {
        let state = run.state.clone();
        let keys = browser.keys.clone();
        let key = pool_id.0.clone();
        let key_open = pool_id.0.clone();
        async move {
            state.write(|_| Ok(())).await.unwrap();
            let sealed: Option<super::Sealed> = state
                .read(move |connection| {
                    use rusqlite::OptionalExtension as _;
                    connection
                        .prepare_cached("SELECT state FROM pool_session_state WHERE pool_id = ?1")?
                        .query_row(rusqlite::params![key], |row| row.get(0))
                        .optional()
                })
                .await
                .unwrap();
            match sealed {
                None => None,
                Some(blob) => {
                    let bytes = keys
                        .open(&super::POOL_SESSION_STATE, &key_open, &blob)
                        .await
                        .unwrap();
                    let payload: super::PersistedPoolSessionState =
                        serde_json::from_slice(&bytes).unwrap();
                    Some(payload)
                }
            }
        }
    };
    let read_session_persisted = |position: u32| {
        let state = run.state.clone();
        let keys = browser.keys.clone();
        async move {
            state.write(|_| Ok(())).await.unwrap();
            let sealed: Option<super::Sealed> = state
                .read(move |connection| {
                    connection
                        .prepare_cached("SELECT state FROM page_sessions WHERE position = ?1")?
                        .query_row(rusqlite::params![position], |row| row.get(0))
                })
                .await
                .unwrap();
            match sealed {
                None => None,
                Some(blob) => {
                    let bytes = keys
                        .open(&super::SESSION_STATE, &position.to_string(), &blob)
                        .await
                        .unwrap();
                    Some(crate::cdp::carried::Carried::from_bytes(&bytes).unwrap())
                }
            }
        }
    };

    let outcome: Result<Value, CallError> = async {
        sessions.reach(&browser, &context).await?;
        let (identity, emulation) =
            super::session_plans(&super::Values::default(), &browser.identity, None, &context)?;

        // Pre-warm key sealers so `seal` resolves before SQLite write suspends.
        let _ = browser
            .keys
            .seal(&super::POOL_SESSION_STATE, "warmup", b"{}")
            .await
            .unwrap();
        let _ = browser
            .keys
            .seal(&super::SESSION_STATE, "warmup", b"{}")
            .await
            .unwrap();

        // 1. B3a: Under unconfirmed consent scope (`finish_pool_state_write` -> false),
        //    `persist_pool_page_state`, `persist_pool_navigation_state` fallback,
        //    `persist_pool_session_cookies_for_page`, and `persist_pool_session_cookies`
        //    must NOT mutate `saved.storage`, `saved.pending_departed`, or
        //    `saved.latest_observation`; once confirmed, state persists cleanly.
        let b3a_pool = SessionId("r4-b3a.session-1".to_owned());
        let b3a_pos = sessions
            .open_held_with_settings(
                &browser,
                &fresh_source(),
                super::SessionPlans {
                    identity: &identity,
                    emulation: &emulation,
                },
                super::HeldSettings {
                    own: &super::Values::default(),
                    own_source: Some(None),
                    restored_from_state: false,
                },
                super::Opener::Pool {
                    id: b3a_pool.clone(),
                    address_ordinal: None,
                    proxy_kind: None,
                    local_cdp: None,
                },
                &context,
            )
            .await?;
        let b3a_sid = super::session_id(&run_id, b3a_pos);
        let b3a_open = sessions.index.session(&b3a_sid).expect("b3a open");
        let b3a_page_opened = sessions
            .new_page(
                &b3a_sid,
                &Map::new(),
                &HeldPlace::default(),
                super::PageOpening::own(None),
                &context,
            )
            .await?;
        // Seed live browser localStorage for `https://departed.example` without
        // mutating `saved` so draining `pending_departed` produces non-empty items.
        b3a_open
            .seat
            .restore_carried(&crate::cdp::carried::Carried::from_imported(
                crate::state_import::ImportedState {
                    cookies: Vec::new(),
                    origins: vec![crate::state_import::ImportedOrigin {
                        origin: "https://departed.example".to_owned(),
                        local_storage: vec![("dep_k".to_owned(), "dep_v".to_owned())],
                        indexed_db: None,
                        opfs: None,
                    }],
                    virtual_authenticators: None,
                },
            ))
            .await?;
        {
            let mut saved = b3a_open.saved_state.lock().await;
            saved
                .pending_departed
                .insert("https://departed.example".to_owned());
        }
        b3a_open
            .accepted_consent
            .lock()
            .await
            .mark_scope_unconfirmed("app.example");

        let assert_b3a_unmodified = |label: &str, open: &super::Session| {
            let saved = open.saved_state.try_lock().expect("saved lock free");
            assert!(
                saved.storage.is_empty(),
                "B3a ({label}): withheld write must not mutate saved.storage: {:?}",
                saved.storage
            );
            assert!(
                saved.pending_departed.contains("https://departed.example"),
                "B3a ({label}): withheld write must not drain saved.pending_departed: {:?}",
                saved.pending_departed
            );
            assert!(
                saved.latest_observation.is_empty(),
                "B3a ({label}): withheld write must not mutate saved.latest_observation: {:?}",
                saved.latest_observation
            );
        };

        sessions
            .persist_pool_page_state(&b3a_page_opened.page_id)
            .await;
        assert_b3a_unmodified("persist_pool_page_state", &b3a_open);

        sessions
            .persist_pool_navigation_state(
                &b3a_page_opened.page_id,
                true,
                super::PoolNavigationObservation::UnknownNeedsCapture,
            )
            .await;
        assert_b3a_unmodified("persist_pool_navigation_state fallback", &b3a_open);

        // Seed a cookie into the fake browser context via CDP without going through
        // `persist_carried` so cookie-only paths capture non-empty cookies.
        let b3a_page = sessions.page(&b3a_page_opened.page_id).await?;
        b3a_open
            .seat
            .add_cookies(vec![goodfetch_protocol::page::storage::NewCookie {
                name: "sid".to_owned(),
                value: "v1".to_owned(),
                url: None,
                domain: Some("app.example".to_owned()),
                path: Some("/".to_owned()),
                expires: None,
                http_only: Some(false),
                secure: Some(true),
                same_site: None,
            }])
            .await?;

        sessions
            .persist_pool_session_cookies_for_page(&b3a_page_opened.page_id)
            .await;
        assert_b3a_unmodified("persist_pool_session_cookies_for_page", &b3a_open);

        sessions.persist_pool_session_cookies(&b3a_sid).await;
        assert_b3a_unmodified("persist_pool_session_cookies", &b3a_open);

        assert!(
            read_pool_persisted(&b3a_pool).await.is_none(),
            "B3a: withheld writes must leave pool_session_state empty"
        );

        // Confirm scope and retry `persist_pool_page_state` -> commits storage,
        // drains `pending_departed`, and updates `latest_observation` + SQLite.
        *b3a_open.accepted_consent.lock().await =
            crate::consent_walls::ConsentAcceptedState::default();
        sessions
            .persist_pool_page_state(&b3a_page_opened.page_id)
            .await;
        {
            let saved = b3a_open.saved_state.lock().await;
            assert!(
                saved.pending_departed.is_empty(),
                "B3a: confirmed write must drain pending_departed: {:?}",
                saved.pending_departed
            );
            assert!(
                saved.storage.contains_key("https://app.example")
                    && saved.storage.contains_key("https://departed.example"),
                "B3a: confirmed write must commit staged storage: {:?}",
                saved.storage
            );
            assert!(!saved.latest_observation.is_empty());
        }
        let b3a_persisted = read_pool_persisted(&b3a_pool)
            .await
            .expect("B3a: confirmed persist_pool_page_state wrote SQLite row");
        assert!(
            b3a_persisted
                .carried
                .storage_map()
                .contains_key("https://departed.example"),
            "B3a: departed origin storage must survive withheld write and persist on retry"
        );

        // 2. B3b: `persist_observed_pool_navigation` must clear stale other-origin
        //    entries in `last_visible_cookies` whenever cookie capture runs, while
        //    re-inserting the current origin; localStorage-only writes preserve
        //    other origins.
        {
            let mut saved = b3a_open.saved_state.lock().await;
            saved
                .last_visible_cookies
                .insert("https://a.example".to_owned(), "a=1".to_owned());
            super::persist_observed_pool_navigation(
                &b3a_page,
                &b3a_open,
                &mut saved,
                crate::recovery::ObservedPoolState {
                    origin: "https://b.example".to_owned(),
                    cookie: "b=1".to_owned(),
                    items: vec![("k".to_owned(), "v1".to_owned())],
                },
                true,
            )
            .await;
            assert!(
                !saved.last_visible_cookies.contains_key("https://a.example"),
                "B3b: cookie capture in persist_observed_pool_navigation must clear stale other-origin entries: {:?}",
                saved.last_visible_cookies
            );
            assert_eq!(
                saved
                    .last_visible_cookies
                    .get("https://b.example")
                    .map(String::as_str),
                Some("b=1"),
                "B3b: current origin must be re-inserted after clearing stale entries"
            );

            // LocalStorage-only update (`saw_set_cookie=false`, cookie unchanged,
            // no other departed, durable known) skips cookie capture and preserves
            // other origins in `last_visible_cookies`.
            saved
                .last_visible_cookies
                .insert("https://keep.example".to_owned(), "k=1".to_owned());
            super::persist_observed_pool_navigation(
                &b3a_page,
                &b3a_open,
                &mut saved,
                crate::recovery::ObservedPoolState {
                    origin: "https://b.example".to_owned(),
                    cookie: "b=1".to_owned(),
                    items: vec![("k".to_owned(), "v2".to_owned())],
                },
                false,
            )
            .await;
            assert_eq!(
                saved
                    .last_visible_cookies
                    .get("https://keep.example")
                    .map(String::as_str),
                Some("k=1"),
                "B3b: localStorage-only path without cookie capture must preserve other origins"
            );
        }

        // 3. B4a: When `saved.last_durable` is `None` (e.g. after a cancelled pool
        //    write), `persist_pool_navigation_state`'s fallback path (`observed: None`,
        //    `saw_set_cookie: false`, `read_ran: true`, `program_navigation: false`,
        //    empty `pending_departed`) must NOT short-circuit and must reconcile disk.
        {
            let mut saved = b3a_open.saved_state.lock().await;
            let suspended = {
                let mut fut = std::pin::pin!(super::write_pool_session_state(
                    &b3a_open,
                    carried_cookie("c2-stale"),
                    &mut saved,
                ));
                std::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
                    Poll::Pending => Poll::Ready(true),
                    Poll::Ready(_) => Poll::Ready(false),
                })
                .await
            };
            assert!(suspended, "B4a: expected cancel at write_deferred");
            assert!(saved.last_durable.is_none());
            assert!(saved.pending_departed.is_empty());
        }
        let stale_row = read_pool_persisted(&b3a_pool)
            .await
            .expect("B4a: cancelled write landed on disk");
        assert_eq!(stale_row.carried, carried_cookie("c2-stale"));

        sessions
            .persist_pool_navigation_state(
                &b3a_page_opened.page_id,
                false,
                super::PoolNavigationObservation::UnknownNeedsCapture,
            )
            .await;
        {
            let saved = b3a_open.saved_state.lock().await;
            assert!(
                saved.last_durable.is_some(),
                "B4a: fallback navigation persistence must reconcile when last_durable is None"
            );
        }
        let reconciled = read_pool_persisted(&b3a_pool)
            .await
            .expect("B4a: reconciled row exists");
        assert_ne!(
            reconciled.carried,
            carried_cookie("c2-stale"),
            "B4a: stale cancelled row must be overwritten with live browser state"
        );

        // 4. N4b: Non-pooled `write_session_state` invalidates `saved.last_durable`
        //    before awaiting SQLite (so cancel + revert overwrites stale disk state)
        //    while preserving `SessionRecoveryReport.last_durable` across SQLite
        //    `Storage` failure.
        let non_pool_pos = sessions
            .open_held_with_settings(
                &browser,
                &fresh_source(),
                super::SessionPlans {
                    identity: &identity,
                    emulation: &emulation,
                },
                super::HeldSettings {
                    own: &super::Values::default(),
                    own_source: Some(None),
                    restored_from_state: false,
                },
                super::Opener::Default,
                &context,
            )
            .await?;
        let non_pool_sid = super::session_id(&run_id, non_pool_pos);
        let non_pool_open = sessions.index.session(&non_pool_sid).expect("non-pool open");
        let non_pool_page_opened = sessions
            .new_page(
                &non_pool_sid,
                &Map::new(),
                &HeldPlace::default(),
                super::PageOpening::own(None),
                &context,
            )
            .await?;
        let non_pool_page = sessions.page(&non_pool_page_opened.page_id).await?;

        let s1 = carried_cookie("s1-durable");
        let s2 = carried_cookie("s2-cancelled");
        {
            let mut saved = non_pool_open.saved_state.lock().await;
            super::write_session_state(&non_pool_open, s1.clone(), &mut saved)
                .await
                .expect("N4b: initial s1 write succeeds");
        }
        assert_eq!(read_session_persisted(non_pool_pos).await, Some(s1.clone()));

        // Cancel non-pooled `write_session_state(s2)` mid-await.
        {
            let mut saved = non_pool_open.saved_state.lock().await;
            let suspended = {
                let mut fut = std::pin::pin!(super::write_session_state(
                    &non_pool_open,
                    s2.clone(),
                    &mut saved,
                ));
                std::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
                    Poll::Pending => Poll::Ready(true),
                    Poll::Ready(_) => Poll::Ready(false),
                })
                .await
            };
            assert!(suspended, "N4b: expected non-pooled write to suspend");
            assert!(
                saved.last_durable.is_none(),
                "N4b: write_session_state must clear saved.last_durable before awaiting write"
            );
            assert_eq!(
                saved.last_durable_summary(),
                s1.summary(),
                "N4b: last_durable_summary must stay at s1 after cancel for SessionRecoveryReport"
            );
        }
        assert_eq!(
            read_session_persisted(non_pool_pos).await,
            Some(s2.clone()),
            "N4b: cancelled non-pooled UPDATE landed on disk"
        );

        // Reverting to `s1` must overwrite stale `s2` on disk, not short-circuit.
        {
            let mut saved = non_pool_open.saved_state.lock().await;
            super::write_session_state(&non_pool_open, s1.clone(), &mut saved)
                .await
                .expect("N4b: revert to s1 succeeds");
        }
        assert_eq!(
            read_session_persisted(non_pool_pos).await,
            Some(s1.clone()),
            "N4b: reverting to s1 after cancelled write must overwrite stale s2 on disk"
        );

        // Trigger a real SQLite Storage failure during `persist_page_state` and
        // verify `SessionRecoveryReport.last_durable` still equals `s1.summary()`
        // while `saved.last_durable` is `None`.
        run.state
            .write(|connection| {
                connection.execute_batch(
                    "CREATE TRIGGER test_fail_session_state_update \
                     BEFORE UPDATE OF state ON page_sessions \
                     BEGIN SELECT RAISE(ABORT, 'simulated storage failure'); END;",
                )
            })
            .await
            .unwrap();
        let persist_err = sessions
            .persist_page_state(
                &non_pool_page,
                super::PersistContext::after_input("page.click"),
            )
            .await
            .expect_err("N4b: SQLite trigger must fail persist_page_state with Storage error");
        assert_eq!(
            persist_err.code(),
            goodfetch_protocol::page::session::SESSION_PERSISTENCE_FAILED.name
        );
        {
            let saved = non_pool_open.saved_state.lock().await;
            assert!(
                saved.last_durable.is_none(),
                "N4b: failed write_session_state must keep last_durable None"
            );
        }
        let reports = sessions.recovery_ledger.for_run(&run_id);
        let report = reports
            .iter()
            .find(|r| r.session_id == non_pool_sid)
            .expect("N4b: SessionRecoveryReport recorded in ledger");
        assert_eq!(
            report.last_durable,
            s1.summary(),
            "N4b: SessionRecoveryReport.last_durable must preserve confirmed s1 summary, not empty defaults"
        );

        Ok(json!({ "ok": true }))
    }
    .await;

    let_go(&run).await;
    fake.shutdown();
    outcome
}

/// Regression for R4 B3a, B3b, B4a, and N4b (#1615):
/// - B3a: `persist_pool_page_state` & siblings stage storage/departed/observation
///   and commit to `saved` only when `finish_pool_state_write` returns `true`.
/// - B3b: `persist_observed_pool_navigation` clears stale other-origin entries
///   in `last_visible_cookies` whenever cookie capture runs.
/// - B4a: `persist_pool_navigation_state` fallback reconciles disk when
///   `saved.last_durable` is `None`.
/// - N4b: non-pooled `write_session_state` invalidates `saved.last_durable`
///   before awaiting SQLite while preserving `SessionRecoveryReport.last_durable`.
///
/// Covers: `story:6-255`
#[test]
fn pool_session_r4_staging_cookies_durable_and_non_pool_recovery() {
    let env = TestEnv::new();
    let reply = call_live(
        &env,
        "test.pool_session_r4_regressions",
        json!({ "run_id": "pool-r4-regressions" }),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"], json!({ "ok": true }), "{reply}");
}

async fn pool_session_r6_b5_initial_seal(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    use goodfetch_protocol::page::SessionId;

    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Collie),
            settings: serde_json::from_value(json!({ "browser": { "headless": false } })).unwrap(),
            ..Opening::default()
        })
        .await
        .unwrap();
    let run = started_under(&run_id, &context, Some(settings)).await?;
    let browser = browser_run(&run, &context);
    let current_machine = context.runs().machine().await.unwrap();

    let read_pool_persisted = |pool_id: &SessionId| {
        let state = run.state.clone();
        let keys = browser.keys.clone();
        let key = pool_id.0.clone();
        let key_open = pool_id.0.clone();
        async move {
            state.write(|_| Ok(())).await.unwrap();
            let sealed: Option<super::Sealed> = state
                .read(move |connection| {
                    use rusqlite::OptionalExtension as _;
                    connection
                        .prepare_cached("SELECT state FROM pool_session_state WHERE pool_id = ?1")?
                        .query_row(rusqlite::params![key], |row| row.get(0))
                        .optional()
                })
                .await
                .unwrap();
            match sealed {
                None => None,
                Some(blob) => {
                    let bytes = keys
                        .open(&super::POOL_SESSION_STATE, &key_open, &blob)
                        .await
                        .unwrap();
                    let payload: super::PersistedPoolSessionState =
                        serde_json::from_slice(&bytes).unwrap();
                    Some(payload)
                }
            }
        }
    };

    // Fail `keys.seal` on initial pool opens by rejecting `run_key` creation.
    run.state
        .write(|connection| {
            connection
                .prepare_cached(
                    "CREATE TEMP TRIGGER fail_run_key_insert \
                     BEFORE INSERT ON run_key \
                     BEGIN SELECT RAISE(ABORT, 'simulated initial seal failure'); END",
                )?
                .execute([])
                .map(drop)
        })
        .await
        .unwrap();

    let fake_http_only = start_fake_storage_cdp("https://app.example");
    let fake_ls = start_fake_storage_cdp("https://app.example");
    let fake_meta = start_fake_storage_cdp("https://app.example");

    let make_sessions = |url: &str| {
        Sessions::new(
            (Vec::new(), Launcher::cdp_endpoint(url, None)),
            Interception::default(),
            Dialogs::default(),
            Approvals::default(),
            Arc::new(ProgramPages),
        )
    };

    let outcome: Result<Value, CallError> = async {
        let (identity, emulation) =
            super::session_plans(&super::Values::default(), &browser.identity, None, &context)?;

        // Case 1: HttpOnly-only cookie carried at open.
        let sessions_ho = make_sessions(fake_http_only.url());
        sessions_ho.reach(&browser, &context).await?;
        let pool_ho = SessionId("r6-b5-httponly.session-1".to_owned());
        let resolved_ho = ResolvedSource {
            opened: super::OpenedSource::Carried(crate::cdp::carried::Carried::from_imported(
                crate::state_import::ImportedState {
                    cookies: vec![crate::state_import::ImportedCookie {
                        name: "sid_ho".to_owned(),
                        value: "secret_v1".to_owned(),
                        domain: "app.example".to_owned(),
                        path: "/".to_owned(),
                        expires: None,
                        http_only: true,
                        secure: true,
                        same_site: None,
                    }],
                    origins: Vec::new(),
                    virtual_authenticators: None,
                },
            )),
            source_domains: None,
            login_audit: None,
            presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
            reimport_source: None,
            source_layer: Some(SettingsLayer::Run),
        };
        let pos_ho = sessions_ho
            .open_held_with_settings(
                &browser,
                &resolved_ho,
                super::SessionPlans {
                    identity: &identity,
                    emulation: &emulation,
                },
                super::HeldSettings {
                    own: &super::Values::default(),
                    own_source: Some(None),
                    restored_from_state: false,
                },
                super::Opener::Pool {
                    id: pool_ho.clone(),
                    address_ordinal: None,
                    proxy_kind: None,
                    local_cdp: None,
                },
                &context,
            )
            .await?;
        let sid_ho = super::session_id(&run_id, pos_ho);
        let open_ho = sessions_ho.index.session(&sid_ho).expect("ho open");
        let page_ho = sessions_ho
            .new_page(
                &sid_ho,
                &Map::new(),
                &HeldPlace::default(),
                super::PageOpening::own(None),
                &context,
            )
            .await?;

        // Case 2: matching localStorage carried at open.
        let sessions_ls = make_sessions(fake_ls.url());
        sessions_ls.reach(&browser, &context).await?;
        let pool_ls = SessionId("r6-b5-localstorage.session-1".to_owned());
        let resolved_ls = ResolvedSource {
            opened: super::OpenedSource::Carried(crate::cdp::carried::Carried::from_imported(
                crate::state_import::ImportedState {
                    cookies: Vec::new(),
                    origins: vec![crate::state_import::ImportedOrigin {
                        origin: "https://app.example".to_owned(),
                        local_storage: vec![("theme".to_owned(), "dark".to_owned())],
                        indexed_db: None,
                        opfs: None,
                    }],
                    virtual_authenticators: None,
                },
            )),
            source_domains: None,
            login_audit: None,
            presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
            reimport_source: None,
            source_layer: Some(SettingsLayer::Run),
        };
        let pos_ls = sessions_ls
            .open_held_with_settings(
                &browser,
                &resolved_ls,
                super::SessionPlans {
                    identity: &identity,
                    emulation: &emulation,
                },
                super::HeldSettings {
                    own: &super::Values::default(),
                    own_source: Some(None),
                    restored_from_state: false,
                },
                super::Opener::Pool {
                    id: pool_ls.clone(),
                    address_ordinal: None,
                    proxy_kind: None,
                    local_cdp: None,
                },
                &context,
            )
            .await?;
        let sid_ls = super::session_id(&run_id, pos_ls);
        let open_ls = sessions_ls.index.session(&sid_ls).expect("ls open");
        let page_ls = sessions_ls
            .new_page(
                &sid_ls,
                &Map::new(),
                &HeldPlace::default(),
                super::PageOpening::own(None),
                &context,
            )
            .await?;

        // Case 3: InstalledBrowser metadata-only (empty Carried, pool_identity = Some).
        let sessions_meta = make_sessions(fake_meta.url());
        sessions_meta.reach(&browser, &context).await?;
        let pool_meta = SessionId("r6-b5-installed-meta.session-1".to_owned());
        let resolved_meta = ResolvedSource {
            opened: super::OpenedSource::Imported(Box::new(super::ImportedSession {
                carried: crate::cdp::carried::Carried::default(),
                locale: Some("fr-FR".to_owned()),
                timezone_id: Some("Europe/Paris".to_owned()),
                machine_binding: current_machine.clone(),
                warnings: Vec::new(),
            })),
            source_domains: None,
            login_audit: None,
            presented_browser: crate::consent::gpc::PresentedBrowser::Chrome,
            reimport_source: None,
            source_layer: Some(SettingsLayer::Run),
        };
        let pos_meta = sessions_meta
            .open_held_with_settings(
                &browser,
                &resolved_meta,
                super::SessionPlans {
                    identity: &identity,
                    emulation: &emulation,
                },
                super::HeldSettings {
                    own: &super::Values::default(),
                    own_source: Some(None),
                    restored_from_state: false,
                },
                super::Opener::Pool {
                    id: pool_meta.clone(),
                    address_ordinal: None,
                    proxy_kind: None,
                    local_cdp: None,
                },
                &context,
            )
            .await?;
        let sid_meta = super::session_id(&run_id, pos_meta);
        let open_meta = sessions_meta.index.session(&sid_meta).expect("meta open");
        let page_meta = sessions_meta
            .new_page(
                &sid_meta,
                &Map::new(),
                &HeldPlace::default(),
                super::PageOpening::own(None),
                &context,
            )
            .await?;

        // All 3 failed initial `keys.seal`: `last_durable` must be `None` and zero rows on disk.
        assert!(
            open_ho.saved_state.lock().await.last_durable.is_none(),
            "B5 case 1 (HttpOnly): last_durable must stay None after failed initial seal"
        );
        assert!(
            open_ls.saved_state.lock().await.last_durable.is_none(),
            "B5 case 2 (localStorage): last_durable must stay None after failed initial seal"
        );
        assert!(
            open_meta.saved_state.lock().await.last_durable.is_none(),
            "B5 case 3 (InstalledBrowser metadata-only): last_durable must stay None after failed initial seal"
        );
        assert!(read_pool_persisted(&pool_ho).await.is_none());
        assert!(read_pool_persisted(&pool_ls).await.is_none());
        assert!(read_pool_persisted(&pool_meta).await.is_none());

        // Recover `keys.seal`.
        run.state
            .write(|connection| {
                connection
                    .prepare_cached("DROP TRIGGER fail_run_key_insert")?
                    .execute([])
                    .map(drop)
            })
            .await
            .unwrap();

        // Next clean navigation observes unchanged JS-visible state -> must retry & persist all 3.
        sessions_ho
            .persist_pool_navigation_state(
                &page_ho.page_id,
                false,
                super::PoolNavigationObservation::Observed {
                    state: crate::recovery::ObservedPoolState {
                        origin: "https://app.example".to_owned(),
                        cookie: String::new(),
                        items: Vec::new(),
                    },
                    saw_set_cookie: false,
                },
            )
            .await;
        sessions_ls
            .persist_pool_navigation_state(
                &page_ls.page_id,
                false,
                super::PoolNavigationObservation::Observed {
                    state: crate::recovery::ObservedPoolState {
                        origin: "https://app.example".to_owned(),
                        cookie: String::new(),
                        items: vec![("theme".to_owned(), "dark".to_owned())],
                    },
                    saw_set_cookie: false,
                },
            )
            .await;
        sessions_meta
            .persist_pool_navigation_state(
                &page_meta.page_id,
                false,
                super::PoolNavigationObservation::Observed {
                    state: crate::recovery::ObservedPoolState {
                        origin: "https://app.example".to_owned(),
                        cookie: String::new(),
                        items: Vec::new(),
                    },
                    saw_set_cookie: false,
                },
            )
            .await;

        let persisted_ho = read_pool_persisted(&pool_ho)
            .await
            .expect("B5 case 1: next clean nav must persist HttpOnly cookie after seal recovers");
        let ho_json = serde_json::to_value(&persisted_ho.carried).unwrap();
        assert!(
            ho_json["cookies"].as_array().is_some_and(|cookies| {
                cookies.iter().any(|c| {
                    c["name"] == json!("sid_ho")
                        && c["value"] == json!("secret_v1")
                        && c["httpOnly"] == json!(true)
                })
            }),
            "B5 case 1: persisted HttpOnly cookie mismatch: {ho_json}"
        );

        let persisted_ls = read_pool_persisted(&pool_ls)
            .await
            .expect("B5 case 2: next clean nav must persist matching localStorage after seal recovers");
        assert_eq!(
            persisted_ls.carried.storage_map().get("https://app.example"),
            Some(&vec![("theme".to_owned(), "dark".to_owned())]),
            "B5 case 2: persisted localStorage mismatch"
        );

        let persisted_meta = read_pool_persisted(&pool_meta)
            .await
            .expect("B5 case 3: next clean nav must persist InstalledBrowser metadata-only row after seal recovers");
        assert!(
            persisted_meta.identity.is_some(),
            "B5 case 3: persisted InstalledBrowser metadata missing"
        );

        Ok(json!({ "ok": true }))
    }
    .await;

    let_go(&run).await;
    fake_http_only.shutdown();
    fake_ls.shutdown();
    fake_meta.shutdown();
    outcome
}

/// Regression for R6 B5 (#1615): pooled open with failing initial `keys.seal`
/// leaves `last_durable` as `None` and retries on the next clean navigation
/// once `keys.seal` recovers for (1) `HttpOnly`-only cookies, (2) matching
/// `localStorage`, and (3) `InstalledBrowser` metadata-only rows.
///
/// Covers: `story:6-255`
#[test]
fn pool_session_initial_seal_failure_retries_on_next_clean_nav() {
    let env = TestEnv::new();
    let reply = call_live(
        &env,
        "test.pool_session_r6_b5_initial_seal",
        json!({ "run_id": "pool-r6-b5-initial-seal" }),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"], json!({ "ok": true }), "{reply}");
}

/// End-to-end regressions for R6 B1, B2a, and B2b (#1615) driving real
/// `page.goto` -> `complete_settled_navigation` -> `persist_pool_navigation_state`
/// over an in-process `Engine` + fake CDP server.
mod r6_nav_persistence {
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::OsString;
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::metrics::Metrics;
    use goodfetch_engine::politeness::PolitenessOptions;
    use goodfetch_engine::run_key::Sealed;
    use goodfetch_engine::run_state::{RunStateOptions, SecretColumn};
    use goodfetch_engine::secrets::Keychain;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter, Network};
    use goodfetch_engine::{
        CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine, Handler,
        Identity,
    };
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
    };
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::page::{PageId, SessionId};
    use goodfetch_protocol::run::RunId;
    use goodfetch_test_support::{
        CdpPipeAction, CertifiedFakeCdp, CertifiedFakeCdpWs, RecordedCdpCommand,
    };
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::sync::Notify;

    use crate::blocks::NoBlocks;
    use crate::cdp::launch::Launcher;
    use crate::page_value::{
        BrowserPages, HandlerPages, HeldPlace, Observer, PageOpening, PageValue, PooledSession,
        ReleaseOptions,
    };
    use crate::pages::build_contribution_and_pages;
    use crate::sync::Mutex;

    #[derive(Clone, Default)]
    struct CapturingPages {
        opener: Arc<std::sync::OnceLock<Arc<dyn BrowserPages>>>,
    }

    impl HandlerPages for CapturingPages {
        fn value(
            &self,
            _run: &RunId,
            _session: &SessionId,
            _opening: PageOpening<'_>,
        ) -> PageValue {
            PageValue::empty()
        }

        fn observer(
            &self,
            _run: &RunId,
            _session: &SessionId,
            _opening: PageOpening<'_>,
        ) -> Option<Observer> {
            None
        }

        fn opened(&self, pages: Arc<dyn BrowserPages>) {
            let _ = self.opener.set(pages);
        }
    }

    const POOL_COL: SecretColumn = SecretColumn {
        table: "pool_session_state",
        column: "state",
    };

    const R6_OPEN_POOL_PAGE: Operation = Operation {
        name: "test.r6_open_pool_page",
        description: "Opens a pooled page and inspects persisted pool_session_state / saved.storage.",
        class: OperationClass::Effect,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
    };

    #[derive(Clone, Copy)]
    enum PageCheckBehavior {
        CleanObserved,
        CleanSettledObserved,
        CleanSettledInFlight,
        WallWithPageLoadState,
        ConsentDetectingStalePreConsent,
        LateMainSettledStalePreConsent,
        ChildIframeCmpStalePreConsent,
        NavigatingWithSetCookieAndRefused,
        Unreadable,
        WorldGone,
    }

    struct FakeNavState {
        mode: PageCheckBehavior,
        cookies: Vec<Value>,
        storage_items: Vec<(String, String)>,
        post_consent_cookies: Vec<Value>,
        post_consent_storage: Vec<(String, String)>,
        consent_ctx_id: Option<i64>,
        child_ctx_id: Option<i64>,
        /// Optional `(ctx_is_child, barrier_id)` injected when `DOM.getOuterHTML`
        /// runs (simulating a late CMP settling after `page.goto` before the
        /// next `opened()` call).
        inject_late_cmp_on_html: Option<(bool, u64)>,
        /// When true, `READ_PAGE_STORAGE` returns a CDP error so full
        /// `persist_pool_page_state` fails and `Opener::release` must fall back
        /// to cookie-only capture.
        fail_read_storage: bool,
        /// Barrier IDs whose consent `answer()` has been received over CDP.
        answered_barriers: BTreeSet<u64>,
        /// Woken whenever `child_ctx_id` is recorded or a barrier is answered.
        event_notify: Arc<Notify>,
        get_cookies_calls: usize,
        read_storage_calls: usize,
        next_loader_seq: u64,
        session_url: BTreeMap<String, String>,
    }

    impl FakeNavState {
        fn new(mode: PageCheckBehavior) -> Self {
            Self {
                mode,
                cookies: Vec::new(),
                storage_items: Vec::new(),
                post_consent_cookies: Vec::new(),
                post_consent_storage: Vec::new(),
                consent_ctx_id: None,
                child_ctx_id: None,
                inject_late_cmp_on_html: None,
                fail_read_storage: false,
                answered_barriers: BTreeSet::new(),
                event_notify: Arc::new(Notify::new()),
                get_cookies_calls: 0,
                read_storage_calls: 0,
                next_loader_seq: 0,
                session_url: BTreeMap::new(),
            }
        }

        fn make_cookie(name: &str, value: &str, domain: &str) -> Value {
            json!({
                "name": name,
                "value": value,
                "domain": domain,
                "path": "/",
                "expires": -1.0,
                "size": name.len() + value.len(),
                "httpOnly": false,
                "secure": true,
                "session": true,
                "priority": "Medium",
                "sourceScheme": "Secure",
                "sourcePort": 443,
            })
        }
    }

    struct TestClient {
        lines: tokio::io::Lines<BufReader<ConnectionReader>>,
        writer: ConnectionWriter,
        next_id: u64,
        ahead: BTreeMap<u64, Value>,
    }

    impl TestClient {
        async fn connect(dialer: &transport::InMemoryDialer) -> Self {
            let (reader, writer) = dialer.connect().await.unwrap().split();
            let mut client = Self {
                lines: BufReader::new(reader).lines(),
                writer,
                next_id: 0,
                ahead: BTreeMap::new(),
            };
            let _ = client
                .call(
                    "hello",
                    &json!({
                        "protocol_version": "0.1",
                        "surface": "cli",
                        "needs": "collie",
                        "product_version": "0.0.0",
                        "token": "r6-nav-token",
                    }),
                )
                .await;
            client
        }

        async fn start(&mut self, method: &str, params: &Value) -> u64 {
            self.next_id += 1;
            let id = self.next_id;
            let line = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            });
            self.writer
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
            self.writer.flush().await.unwrap();
            id
        }

        async fn wait_for(&mut self, id: u64) -> Value {
            if let Some(reply) = self.ahead.remove(&id) {
                return reply;
            }
            loop {
                let line = self.lines.next_line().await.unwrap().expect("reply");
                let msg: Value = serde_json::from_str(&line).unwrap();
                if let Some(got) = msg.get("id").and_then(Value::as_u64) {
                    if got == id {
                        return msg;
                    }
                    self.ahead.insert(got, msg);
                }
            }
        }

        async fn call(&mut self, method: &str, params: &Value) -> Value {
            let id = self.start(method, params).await;
            self.wait_for(id).await
        }

        async fn close(mut self) {
            let _ = self.writer.shutdown().await;
            drop(self.lines);
        }
    }

    async fn wait_for_pause_id(client: &mut TestClient, pending_id: u64) -> String {
        for _ in 0..200 {
            if let Some(early) = client.ahead.get(&pending_id) {
                panic!("operation {pending_id} finished before pause appeared: {early}");
            }
            let list = client
                .call("needs_you.list", &json!({ "kinds": ["human_pause"] }))
                .await;
            if let Some(id) = list["result"]["items"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|p| p["id"].as_str())
            {
                return id.to_owned();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for active Human pause");
    }

    async fn wait_for_nav_event(
        state: &Arc<Mutex<FakeNavState>>,
        mut ready: impl FnMut(&FakeNavState) -> bool,
        what: &str,
    ) {
        let notify = Arc::clone(&state.lock().event_notify);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if ready(&state.lock()) {
                return;
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
        }
    }

    fn start_fake_nav_cdp(state: &Arc<Mutex<FakeNavState>>) -> CertifiedFakeCdpWs {
        let hook_state = Arc::clone(state);
        CertifiedFakeCdpWs::start_with_hook(
            CertifiedFakeCdp::new(),
            Box::new(
                move |cmd: &RecordedCdpCommand, fake: &mut CertifiedFakeCdp| {
                    let Some(id) = cmd.id else {
                        return CdpPipeAction::Forward;
                    };
                    let sid = cmd.session_id.as_deref();
                    let frame_id = sid
                        .and_then(|s| fake.frame_id_for_session(s))
                        .unwrap_or("frame-main")
                        .to_owned();
                    match cmd.method.as_str() {
                        "Page.navigate" => {
                            let url = cmd
                                .params
                                .get("url")
                                .and_then(Value::as_str)
                                .unwrap_or("https://site.test/")
                                .to_owned();
                            let mut st = hook_state.lock();
                            st.next_loader_seq += 1;
                            let loader = format!("loader-{}", st.next_loader_seq);
                            if let Some(s) = sid {
                                st.session_url.insert(s.to_owned(), url.clone());
                            }
                            let origin = url::Url::parse(&url).ok().map_or_else(
                                || "null".to_owned(),
                                |p| p.origin().ascii_serialization(),
                            );
                            let host = url::Url::parse(&url)
                                .ok()
                                .and_then(|p| p.host_str().map(str::to_owned))
                                .unwrap_or_default();
                            let mut messages = vec![
                                json!({
                                    "method": "Network.requestWillBeSent",
                                    "sessionId": sid,
                                    "params": {
                                        "requestId": loader,
                                        "loaderId": loader,
                                        "documentURL": url,
                                        "request": {
                                            "url": url,
                                            "method": "GET",
                                            "headers": {},
                                            "initialPriority": "VeryHigh",
                                            "referrerPolicy": "strict-origin-when-cross-origin",
                                        },
                                        "timestamp": 1.0,
                                        "wallTime": 1.0,
                                        "initiator": { "type": "other" },
                                        "redirectHasExtraInfo": false,
                                        "type": "Document",
                                        "frameId": frame_id,
                                    }
                                }),
                                json!({
                                    "method": "Network.responseReceived",
                                    "sessionId": sid,
                                    "params": {
                                        "requestId": loader,
                                        "loaderId": loader,
                                        "timestamp": 1.1,
                                        "type": "Document",
                                        "response": {
                                            "url": url,
                                            "status": 200,
                                            "statusText": "OK",
                                            "headers": {},
                                            "mimeType": "text/html",
                                            "charset": "utf-8",
                                            "connectionReused": false,
                                            "connectionId": 1.0,
                                            "encodedDataLength": 32.0,
                                            "securityState": "secure",
                                        },
                                        "hasExtraInfo": matches!(
                                            st.mode,
                                            PageCheckBehavior::NavigatingWithSetCookieAndRefused
                                        ),
                                        "frameId": frame_id,
                                    }
                                }),
                            ];
                            if matches!(
                                st.mode,
                                PageCheckBehavior::NavigatingWithSetCookieAndRefused
                            ) {
                                messages.push(json!({
                                    "method": "Network.responseReceivedExtraInfo",
                                    "sessionId": sid,
                                    "params": {
                                        "requestId": loader,
                                        "blockedCookies": [],
                                        "headers": { "set-cookie": "nav_sc=yes; Path=/; Secure" },
                                        "resourceIPAddressSpace": "Public",
                                        "statusCode": 200,
                                    }
                                }));
                            }
                            messages.extend([
                                json!({
                                    "method": "Network.loadingFinished",
                                    "sessionId": sid,
                                    "params": {
                                        "requestId": loader,
                                        "timestamp": 1.15,
                                        "encodedDataLength": 32.0,
                                    }
                                }),
                                json!({
                                    "method": "Page.frameNavigated",
                                    "sessionId": sid,
                                    "params": {
                                        "frame": {
                                            "id": frame_id,
                                            "loaderId": loader,
                                            "url": url,
                                            "domainAndRegistry": host,
                                            "securityOrigin": origin,
                                            "mimeType": "text/html",
                                            "secureContextType": "Secure",
                                            "crossOriginIsolatedContextType": "NotIsolated",
                                            "gatedAPIFeatures": [],
                                        },
                                        "type": "Navigation",
                                    }
                                }),
                            ]);
                            if matches!(
                                st.mode,
                                PageCheckBehavior::ChildIframeCmpStalePreConsent
                            ) || st.inject_late_cmp_on_html.is_some_and(|(is_child, _)| is_child)
                            {
                                let child_loader = format!("loader-child-{}", st.next_loader_seq);
                                messages.push(json!({
                                    "method": "Page.frameNavigated",
                                    "sessionId": sid,
                                    "params": {
                                        "frame": {
                                            "id": "frame-child",
                                            "parentId": frame_id,
                                            "loaderId": child_loader,
                                            "url": "https://cmp-frame.test/",
                                            "domainAndRegistry": "cmp-frame.test",
                                            "securityOrigin": "https://cmp-frame.test",
                                            "mimeType": "text/html",
                                            "secureContextType": "Secure",
                                            "crossOriginIsolatedContextType": "NotIsolated",
                                            "gatedAPIFeatures": [],
                                        },
                                        "type": "Navigation",
                                    }
                                }));
                            }
                            if !matches!(
                                st.mode,
                                PageCheckBehavior::NavigatingWithSetCookieAndRefused
                            ) {
                                messages.extend([
                                    json!({
                                        "method": "Page.domContentEventFired",
                                        "sessionId": sid,
                                        "params": { "timestamp": 1.2 }
                                    }),
                                    json!({
                                        "method": "Page.lifecycleEvent",
                                        "sessionId": sid,
                                        "params": {
                                            "frameId": frame_id,
                                            "loaderId": loader,
                                            "name": "DOMContentLoaded",
                                            "timestamp": 1.2,
                                        }
                                    }),
                                    json!({
                                        "method": "Page.loadEventFired",
                                        "sessionId": sid,
                                        "params": { "timestamp": 1.25 }
                                    }),
                                    json!({
                                        "method": "Page.lifecycleEvent",
                                        "sessionId": sid,
                                        "params": {
                                            "frameId": frame_id,
                                            "loaderId": loader,
                                            "name": "load",
                                            "timestamp": 1.25,
                                        }
                                    }),
                                ]);
                            }
                            messages.push(json!({
                                "id": id,
                                "sessionId": sid,
                                "result": { "frameId": frame_id, "loaderId": loader }
                            }));
                            CdpPipeAction::Respond {
                                messages,
                                close_transport: false,
                            }
                        }
                        "Page.createIsolatedWorld"
                            if cmd.params.get("frameId").and_then(Value::as_str)
                                == Some("frame-child") =>
                        {
                            let mut st = hook_state.lock();
                            let ctx_id = 9000 + i64::try_from(st.next_loader_seq).unwrap_or(0);
                            st.child_ctx_id = Some(ctx_id);
                            st.event_notify.notify_waiters();
                            CdpPipeAction::Respond {
                                messages: vec![json!({
                                    "id": id,
                                    "sessionId": sid,
                                    "result": { "executionContextId": ctx_id }
                                })],
                                close_transport: false,
                            }
                        }
                        "DOM.getDocument" => {
                            let st = hook_state.lock();
                            let url = sid
                                .and_then(|s| st.session_url.get(s).cloned())
                                .unwrap_or_else(|| "https://site.test/".to_owned());
                            CdpPipeAction::Respond {
                                messages: vec![json!({
                                    "id": id,
                                    "sessionId": sid,
                                    "result": {
                                        "root": {
                                            "nodeId": 1,
                                            "backendNodeId": 1,
                                            "nodeType": 9,
                                            "nodeName": "#document",
                                            "localName": "",
                                            "nodeValue": "",
                                            "documentURL": url,
                                            "baseURL": url,
                                        }
                                    }
                                })],
                                close_transport: false,
                            }
                        }
                        "DOM.getOuterHTML" => {
                            let mut st = hook_state.lock();
                            let url = sid
                                .and_then(|s| st.session_url.get(s).cloned())
                                .unwrap_or_else(|| "https://site.test/".to_owned());
                            let mut messages = Vec::new();
                            if let Some((is_child, barrier_id)) = st.inject_late_cmp_on_html.take()
                            {
                                st.cookies = st.post_consent_cookies.clone();
                                st.storage_items = st.post_consent_storage.clone();
                                let ctx_id = if is_child {
                                    st.child_ctx_id.expect("child iframe context started")
                                } else {
                                    st.consent_ctx_id.expect("main consent context started")
                                };
                                let outcome_url = if is_child {
                                    "https://cmp-frame.test/".to_owned()
                                } else {
                                    url
                                };
                                messages.push(json!({
                                    "method": "Runtime.bindingCalled",
                                    "sessionId": sid,
                                    "params": {
                                        "name": "__goodfetch_consent__",
                                        "payload": json!({
                                            "kind": "outcome",
                                            "url": outcome_url,
                                            "action": "refused",
                                            "rule": if is_child { "late-iframe-cmp" } else { "late-after-goto" },
                                        })
                                        .to_string(),
                                        "executionContextId": ctx_id,
                                    }
                                }));
                                messages.push(json!({
                                    "method": "Runtime.bindingCalled",
                                    "sessionId": sid,
                                    "params": {
                                        "name": "__goodfetch_consent__",
                                        "payload": json!({ "kind": "settled" }).to_string(),
                                        "executionContextId": ctx_id,
                                    }
                                }));
                                messages.push(json!({
                                    "method": "Runtime.bindingCalled",
                                    "sessionId": sid,
                                    "params": {
                                        "name": "__goodfetch_consent__",
                                        "payload": json!({
                                            "kind": "sheet",
                                            "id": barrier_id,
                                            "text": "",
                                        })
                                        .to_string(),
                                        "executionContextId": ctx_id,
                                    }
                                }));
                            }
                            messages.push(json!({
                                "id": id,
                                "sessionId": sid,
                                "result": { "outerHTML": "<html><body>ok</body></html>" }
                            }));
                            CdpPipeAction::Respond {
                                messages,
                                close_transport: false,
                            }
                        }
                        "Storage.getCookies" => {
                            let mut st = hook_state.lock();
                            st.get_cookies_calls += 1;
                            let cookies = st.cookies.clone();
                            CdpPipeAction::Respond {
                                messages: vec![json!({
                                    "id": id,
                                    "result": { "cookies": cookies }
                                })],
                                close_transport: false,
                            }
                        }
                        "Runtime.callFunctionOn" => {
                            let decl = cmd
                                .params
                                .get("functionDeclaration")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let mut st = hook_state.lock();
                            let url = sid
                                .and_then(|s| st.session_url.get(s).cloned())
                                .unwrap_or_else(|| "https://site.test/".to_owned());
                            let origin = url::Url::parse(&url).ok().map_or_else(
                                || "null".to_owned(),
                                |p| p.origin().ascii_serialization(),
                            );
                            if decl.contains("goodfetch.consent") && decl.contains(".start(") {
                                let ctx_id = cmd
                                    .params
                                    .get("executionContextId")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(1);
                                let is_child = st.child_ctx_id == Some(ctx_id);
                                if !is_child {
                                    st.consent_ctx_id = Some(ctx_id);
                                }
                                let mut messages = vec![json!({
                                    "id": id,
                                    "sessionId": sid,
                                    "result": { "result": { "type": "string", "value": "started" } }
                                })];
                                if !is_child
                                    && matches!(st.mode, PageCheckBehavior::CleanSettledObserved)
                                {
                                    messages.push(json!({
                                        "method": "Runtime.bindingCalled",
                                        "sessionId": sid,
                                        "params": {
                                            "name": "__goodfetch_consent__",
                                            "payload": json!({ "kind": "settled" }).to_string(),
                                            "executionContextId": ctx_id,
                                        }
                                    }));
                                } else if !is_child
                                    && matches!(
                                        st.mode,
                                        PageCheckBehavior::NavigatingWithSetCookieAndRefused
                                    )
                                {
                                    messages.push(json!({
                                        "method": "Runtime.bindingCalled",
                                        "sessionId": sid,
                                        "params": {
                                            "name": "__goodfetch_consent__",
                                            "payload": json!({
                                                "kind": "outcome",
                                                "url": url,
                                                "action": "refused",
                                                "rule": "nav-refused-cmp",
                                            })
                                            .to_string(),
                                            "executionContextId": ctx_id,
                                        }
                                    }));
                                    messages.push(json!({
                                        "method": "Runtime.bindingCalled",
                                        "sessionId": sid,
                                        "params": {
                                            "name": "__goodfetch_consent__",
                                            "payload": json!({
                                                "kind": "sheet",
                                                "id": 83,
                                                "text": "",
                                            })
                                            .to_string(),
                                            "executionContextId": ctx_id,
                                        }
                                    }));
                                } else if is_child
                                    && matches!(
                                        st.mode,
                                        PageCheckBehavior::ChildIframeCmpStalePreConsent
                                    )
                                {
                                    st.cookies = st.post_consent_cookies.clone();
                                    st.storage_items = st.post_consent_storage.clone();
                                    messages.push(json!({
                                        "method": "Runtime.bindingCalled",
                                        "sessionId": sid,
                                        "params": {
                                            "name": "__goodfetch_consent__",
                                            "payload": json!({
                                                "kind": "outcome",
                                                "url": "https://cmp-frame.test/",
                                                "action": "refused",
                                                "rule": "iframe-cmp",
                                            })
                                            .to_string(),
                                            "executionContextId": ctx_id,
                                        }
                                    }));
                                    messages.push(json!({
                                        "method": "Runtime.bindingCalled",
                                        "sessionId": sid,
                                        "params": {
                                            "name": "__goodfetch_consent__",
                                            "payload": json!({
                                                "kind": "sheet",
                                                "id": 77,
                                                "text": "",
                                            })
                                            .to_string(),
                                            "executionContextId": ctx_id,
                                        }
                                    }));
                                }
                                return CdpPipeAction::Respond {
                                    messages,
                                    close_transport: false,
                                };
                            }
                            if decl.contains("goodfetch.consent") && decl.contains(".answer(") {
                                let answer_id = cmd
                                    .params
                                    .get("arguments")
                                    .and_then(Value::as_array)
                                    .and_then(|args| args.first())
                                    .and_then(|a| a.get("value"))
                                    .and_then(|v| v.get("id"))
                                    .and_then(Value::as_u64);
                                let mut messages = vec![json!({
                                    "id": id,
                                    "sessionId": sid,
                                    "result": { "result": { "type": "boolean", "value": true } }
                                })];
                                if let Some(barrier_id) = answer_id {
                                    st.answered_barriers.insert(barrier_id);
                                    st.event_notify.notify_waiters();
                                    if barrier_id == 77
                                        && matches!(
                                            st.mode,
                                            PageCheckBehavior::ChildIframeCmpStalePreConsent
                                        )
                                        && let Some(main_ctx) = st.consent_ctx_id
                                    {
                                        messages.push(json!({
                                            "method": "Runtime.bindingCalled",
                                            "sessionId": sid,
                                            "params": {
                                                "name": "__goodfetch_consent__",
                                                "payload": json!({ "kind": "settled" }).to_string(),
                                                "executionContextId": main_ctx,
                                            }
                                        }));
                                    }
                                }
                                return CdpPipeAction::Respond {
                                    messages,
                                    close_transport: false,
                                };
                            }
                            if decl.contains("function pageCheck(") {
                                match st.mode {
                                    PageCheckBehavior::NavigatingWithSetCookieAndRefused
                                    | PageCheckBehavior::CleanObserved => {
                                        return CdpPipeAction::Respond {
                                            messages: vec![json!({
                                                "id": id,
                                                "sessionId": sid,
                                                "result": {
                                                    "result": {
                                                        "type": "object",
                                                        "value": {
                                                            "markers": [],
                                                            "found": [],
                                                            "password": false,
                                                            "robots": [],
                                                            "consent": "none",
                                                            "pool_state": {
                                                                "status": "observed",
                                                                "origin": origin,
                                                            }
                                                        }
                                                    }
                                                }
                                            })],
                                            close_transport: false,
                                        };
                                    }
                                    PageCheckBehavior::CleanSettledObserved => {
                                        return CdpPipeAction::Respond {
                                            messages: vec![json!({
                                                "id": id,
                                                "sessionId": sid,
                                                "result": {
                                                    "result": {
                                                        "type": "object",
                                                        "value": {
                                                            "markers": [],
                                                            "found": [],
                                                            "password": false,
                                                            "robots": [],
                                                            "consent": "settled",
                                                            "pool_state": {
                                                                "status": "observed",
                                                                "origin": origin,
                                                            }
                                                        }
                                                    }
                                                }
                                            })],
                                            close_transport: false,
                                        };
                                    }
                                    PageCheckBehavior::CleanSettledInFlight => {
                                        let ctx_id = st.consent_ctx_id.unwrap_or(1);
                                        return CdpPipeAction::Respond {
                                            messages: vec![
                                                json!({
                                                    "id": id,
                                                    "sessionId": sid,
                                                    "result": {
                                                        "result": {
                                                            "type": "object",
                                                            "value": {
                                                                "markers": [],
                                                                "found": [],
                                                                "password": false,
                                                                "robots": [],
                                                                "consent": "settled",
                                                                "pool_state": {
                                                                    "status": "observed",
                                                                    "origin": origin,
                                                                }
                                                            }
                                                        }
                                                    }
                                                }),
                                                json!({
                                                    "method": "Runtime.bindingCalled",
                                                    "sessionId": sid,
                                                    "params": {
                                                        "name": "__goodfetch_consent__",
                                                        "payload": json!({ "kind": "settled" }).to_string(),
                                                        "executionContextId": ctx_id,
                                                    }
                                                }),
                                            ],
                                            close_transport: false,
                                        };
                                    }
                                    PageCheckBehavior::LateMainSettledStalePreConsent => {
                                        let ctx_id = st.consent_ctx_id.unwrap_or(1);
                                        st.cookies = st.post_consent_cookies.clone();
                                        st.storage_items = st.post_consent_storage.clone();
                                        return CdpPipeAction::Respond {
                                            messages: vec![
                                                json!({
                                                    "id": id,
                                                    "sessionId": sid,
                                                    "result": {
                                                        "result": {
                                                            "type": "object",
                                                            "value": {
                                                                "markers": [],
                                                                "found": [],
                                                                "password": false,
                                                                "robots": [],
                                                                "consent": "settled",
                                                                "pool_state": {
                                                                    "status": "observed",
                                                                    "origin": origin,
                                                                    "cookie": "",
                                                                    "items": [["stage", "stale_pre_consent"]],
                                                                }
                                                            }
                                                        }
                                                    }
                                                }),
                                                json!({
                                                    "method": "Runtime.bindingCalled",
                                                    "sessionId": sid,
                                                    "params": {
                                                        "name": "__goodfetch_consent__",
                                                        "payload": json!({
                                                            "kind": "outcome",
                                                            "url": url,
                                                            "action": "refused",
                                                            "rule": "late-main-cmp",
                                                        })
                                                        .to_string(),
                                                        "executionContextId": ctx_id,
                                                    }
                                                }),
                                                json!({
                                                    "method": "Runtime.bindingCalled",
                                                    "sessionId": sid,
                                                    "params": {
                                                        "name": "__goodfetch_consent__",
                                                        "payload": json!({ "kind": "settled" }).to_string(),
                                                        "executionContextId": ctx_id,
                                                    }
                                                }),
                                            ],
                                            close_transport: false,
                                        };
                                    }
                                    PageCheckBehavior::ChildIframeCmpStalePreConsent => {
                                        return CdpPipeAction::Respond {
                                            messages: vec![json!({
                                                "id": id,
                                                "sessionId": sid,
                                                "result": {
                                                    "result": {
                                                        "type": "object",
                                                        "value": {
                                                            "markers": [],
                                                            "found": [],
                                                            "password": false,
                                                            "robots": [],
                                                            "consent": "settled",
                                                            "pool_state": {
                                                                "status": "observed",
                                                                "origin": origin,
                                                                "cookie": "",
                                                                "items": [["stage", "stale_pre_iframe"]],
                                                            }
                                                        }
                                                    }
                                                }
                                            })],
                                            close_transport: false,
                                        };
                                    }
                                    PageCheckBehavior::WallWithPageLoadState => {
                                        return CdpPipeAction::Respond {
                                            messages: vec![json!({
                                                "id": id,
                                                "sessionId": sid,
                                                "result": {
                                                    "result": {
                                                        "type": "object",
                                                        "value": {
                                                            "markers": [],
                                                            "found": [],
                                                            "password": false,
                                                            "robots": [],
                                                            "wall": {
                                                                "kind": "paywall",
                                                                "overlay_selector": ".paywall",
                                                                "paid_section_empty": true,
                                                                "main_words": 12
                                                            },
                                                            "consent": "none",
                                                            "pool_state": {
                                                                "status": "observed",
                                                                "origin": origin,
                                                                "cookie": "js_tok=v1",
                                                                "items": [["page_ls", "loaded"]],
                                                            }
                                                        }
                                                    }
                                                }
                                            })],
                                            close_transport: false,
                                        };
                                    }
                                    PageCheckBehavior::ConsentDetectingStalePreConsent => {
                                        let ctx_id = st.consent_ctx_id.unwrap_or(1);
                                        // Automated Consent runner mutates cookies & localStorage
                                        // and emits `settled` right after `pageCheck` ran.
                                        st.cookies = st.post_consent_cookies.clone();
                                        st.storage_items = st.post_consent_storage.clone();
                                        return CdpPipeAction::Respond {
                                            messages: vec![
                                                json!({
                                                    "id": id,
                                                    "sessionId": sid,
                                                    "result": {
                                                        "result": {
                                                            "type": "object",
                                                            "value": {
                                                                "markers": [],
                                                                "found": [],
                                                                "password": false,
                                                                "robots": [],
                                                                "consent": "detecting",
                                                                "pool_state": {
                                                                    "status": "observed",
                                                                    "origin": origin,
                                                                    "cookie": "",
                                                                    "items": [["stage", "stale_pre_consent"]],
                                                                }
                                                            }
                                                        }
                                                    }
                                                }),
                                                json!({
                                                    "method": "Runtime.bindingCalled",
                                                    "sessionId": sid,
                                                    "params": {
                                                        "name": "__goodfetch_consent__",
                                                        "payload": json!({ "kind": "settled" }).to_string(),
                                                        "executionContextId": ctx_id,
                                                    }
                                                }),
                                            ],
                                            close_transport: false,
                                        };
                                    }
                                    PageCheckBehavior::Unreadable => {
                                        return CdpPipeAction::Respond {
                                            messages: vec![json!({
                                                "id": id,
                                                "sessionId": sid,
                                                "result": {
                                                    "result": {
                                                        "type": "object",
                                                        "value": {
                                                            "markers": [],
                                                            "found": [],
                                                            "password": false,
                                                            "robots": [],
                                                            "consent": "none",
                                                            "pool_state": { "status": "unreadable" }
                                                        }
                                                    }
                                                }
                                            })],
                                            close_transport: false,
                                        };
                                    }
                                    PageCheckBehavior::WorldGone => {
                                        return CdpPipeAction::Respond {
                                            messages: vec![json!({
                                                "id": id,
                                                "sessionId": sid,
                                                "error": {
                                                    "code": -32000,
                                                    "message": "Cannot find context with specified id"
                                                }
                                            })],
                                            close_transport: false,
                                        };
                                    }
                                }
                            }
                            if decl.contains("Object.entries(localStorage)") {
                                st.read_storage_calls += 1;
                                if st.fail_read_storage {
                                    return CdpPipeAction::Respond {
                                        messages: vec![json!({
                                            "id": id,
                                            "sessionId": sid,
                                            "error": {
                                                "code": -32000,
                                                "message": "Execution context was destroyed."
                                            }
                                        })],
                                        close_transport: false,
                                    };
                                }
                                let items: Vec<Value> = st
                                    .storage_items
                                    .iter()
                                    .map(|(k, v)| json!([k, v]))
                                    .collect();
                                return CdpPipeAction::Respond {
                                    messages: vec![json!({
                                        "id": id,
                                        "sessionId": sid,
                                        "result": {
                                            "result": {
                                                "type": "object",
                                                "value": { "origin": origin, "items": items }
                                            }
                                        }
                                    })],
                                    close_transport: false,
                                };
                            }
                            CdpPipeAction::Forward
                        }
                        _ => CdpPipeAction::Forward,
                    }
                },
            ),
        )
        .expect("fake nav CDP starts")
    }

    fn run_with_nav_engine<F, Fut>(state: &Arc<Mutex<FakeNavState>>, seed: u64, driver: F)
    where
        F: FnOnce(TestClient) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let home = tempfile::tempdir().unwrap();
        let fake = start_fake_nav_cdp(state);
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let clock = Clock::system();
            let launcher = Launcher::cdp_endpoint(fake.url(), None);
            let capturing = CapturingPages::default();
            let (page_contrib, pages) = build_contribution_and_pages(
                (Vec::new(), launcher),
                capturing.clone(),
                Arc::new(NoBlocks),
            );
            let pages_for_handler = pages.clone();
            let opener_for_handler = Arc::clone(&capturing.opener);
            let test_contrib = Contribution::new("test-r6-nav").with_handler(Handler::new(
                &R6_OPEN_POOL_PAGE,
                move |params: Value, context: CallContext| {
                    let pages = pages_for_handler.clone();
                    let opener_cell = Arc::clone(&opener_for_handler);
                    async move {
                        if params
                            .get("close_opener")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                            || params
                                .get("release_opener")
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                        {
                            let page_id = PageId(params["page_id"].as_str().unwrap().to_owned());
                            let read_pool = params["read_pool"].as_str().unwrap();
                            let page = pages.sessions.page(&page_id).await?;
                            let was_navigating = page.life.navigating();
                            let run = Arc::clone(&page.run);
                            drop(page);
                            let opener = Arc::clone(
                                opener_cell
                                    .get()
                                    .expect("Opener captured via HandlerPages::opened"),
                            );
                            if params
                                .get("close_opener")
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                            {
                                opener.close(&page_id).await;
                            } else {
                                opener
                                    .release(
                                        &page_id,
                                        ReleaseOptions {
                                            reuse: false,
                                            ..ReleaseOptions::default()
                                        },
                                    )
                                    .await;
                            }
                            run.state.write(|_| Ok(())).await.unwrap();
                            let key = read_pool.to_owned();
                            let sealed: Option<Sealed> = run
                                .state
                                .read(move |conn| {
                                    use rusqlite::OptionalExtension as _;
                                    conn.prepare_cached(
                                        "SELECT state FROM pool_session_state WHERE pool_id = ?1",
                                    )?
                                    .query_row(rusqlite::params![key], |row| row.get(0))
                                    .optional()
                                })
                                .await
                                .unwrap();
                            let persisted = match sealed {
                                Some(blob) => {
                                    let bytes =
                                        run.keys.open(&POOL_COL, read_pool, &blob).await.unwrap();
                                    serde_json::from_slice::<Value>(&bytes).unwrap()
                                }
                                None => Value::Null,
                            };
                            return Ok::<Value, CallError>(json!({
                                "was_navigating": was_navigating,
                                "persisted": persisted,
                            }));
                        }
                        if let Some(read_pool) = params.get("read_pool").and_then(Value::as_str) {
                            let page_id = PageId(params["page_id"].as_str().unwrap().to_owned());
                            let page = pages.sessions.page(&page_id).await?;
                            page.run.state.write(|_| Ok(())).await.unwrap();
                            let key = read_pool.to_owned();
                            let sealed: Option<Sealed> = page
                                .run
                                .state
                                .read(move |conn| {
                                    use rusqlite::OptionalExtension as _;
                                    conn.prepare_cached(
                                        "SELECT state FROM pool_session_state WHERE pool_id = ?1",
                                    )?
                                    .query_row(rusqlite::params![key], |row| row.get(0))
                                    .optional()
                                })
                                .await
                                .unwrap();
                            let persisted = match sealed {
                                Some(blob) => {
                                    let bytes = page
                                        .run
                                        .keys
                                        .open(&POOL_COL, read_pool, &blob)
                                        .await
                                        .unwrap();
                                    serde_json::from_slice::<Value>(&bytes).unwrap()
                                }
                                None => Value::Null,
                            };
                            let saved_storage = {
                                let open = pages
                                    .sessions
                                    .index
                                    .session(&page.session)
                                    .expect("session open");
                                let saved = open.saved_state.lock().await;
                                serde_json::to_value(&saved.storage).unwrap()
                            };
                            return Ok::<Value, CallError>(json!({
                                "persisted": persisted,
                                "saved_storage": saved_storage,
                            }));
                        }
                        let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                        let pool_id = SessionId(params["pool_id"].as_str().unwrap().to_owned());
                        let opened = pages
                            .sessions
                            .new_pool_page(
                                &run_id,
                                &PooledSession {
                                    id: pool_id,
                                    source: Some(None),
                                    source_origin: None,
                                    address_ordinal: None,
                                    proxy_kind: None,
                                    place: HeldPlace::default(),
                                    local_cdp: None,
                                },
                                false,
                                PageOpening::own(None),
                                &context,
                            )
                            .await?;
                        Ok::<Value, CallError>(json!({ "page_id": opened.page_id.0 }))
                    }
                },
            ));
            let identity = Identity {
                product: Product::Collie,
                product_version: ProductVersion::parse("0.0.0").unwrap(),
                channel: Channel::CratesIo,
            };
            let composition = Composition::default()
                .with(goodfetch_engine::contribution())
                .with(page_contrib)
                .with(test_contrib);
            let engine = Engine::new(identity, &composition)
                .unwrap()
                .with_metrics(Metrics::none());
            let (network, dialer) = transport::in_memory();

            let client_task = async {
                let client = TestClient::connect(&dialer).await;
                driver(client).await;
            };

            let mut env: BTreeMap<OsString, OsString> = BTreeMap::new();
            env.insert(OsString::from("USER"), OsString::from("tester"));
            let dependencies = Dependencies {
                environment: env,
                keychain: Keychain::absent(),
                home: Home::new(home.path().to_path_buf()),
                clock,
                entropy: Entropy::seeded(seed),
                blocking: BlockingPolicy::Inline,
                run_state_location: RunStateLocation::PerMajor,
                run_state: RunStateOptions::default(),
                politeness: PolitenessOptions::default(),
            };
            let (ended, ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                client_task,
            );
            ended.expect("engine ended cleanly");
        });
        fake.shutdown();
    }

    /// Regression for R6 B1 (#1615): pooled navigation with `wall.on_wall: ask`
    /// that is declined OR timed out after page-load `localStorage` + JS
    /// `document.cookie` (with zero `Set-Cookie` header) must still persist the
    /// row with both cookie and `localStorage`.
    ///
    /// Covers: `story:6-255`
    #[test]
    fn pool_nav_wall_ask_declined_and_timed_out_persists_page_load_state() {
        let mut init = FakeNavState::new(PageCheckBehavior::WallWithPageLoadState);
        init.cookies
            .push(FakeNavState::make_cookie("js_tok", "v1", "wall.test"));
        init.storage_items = vec![("page_ls".to_owned(), "loaded".to_owned())];
        let state = Arc::new(Mutex::new(init));

        run_with_nav_engine(&state, 61, |mut client| async move {
            // 1. Declined `wall.on_wall: ask`.
            let run_decline = "r6-b1-decline";
            let started = client
                .call(
                    "run.start",
                    &json!({
                        "run_id": run_decline,
                        "settings": {
                            "browser": { "headless": false },
                            "wall": { "on_wall": "ask" },
                        },
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");
            let pool_decline = "b1-decline.session-1";
            let opened = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "run_id": run_decline, "pool_id": pool_decline }),
                )
                .await;
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();
            let goto_id = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": "https://wall.test/article" }),
                )
                .await;
            let pause_id = wait_for_pause_id(&mut client, goto_id).await;
            let ack = client
                .call(
                    "human_pause.answer",
                    &json!({ "pause": pause_id, "answer": "decline", "note": "no" }),
                )
                .await;
            assert_eq!(ack["result"]["accepted"], json!(true), "{ack}");
            let goto_res = client.wait_for(goto_id).await;
            assert!(
                goto_res.get("error").is_none(),
                "B1 decline goto: {goto_res}"
            );
            let read = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "page_id": page_id, "read_pool": pool_decline }),
                )
                .await;
            let persisted = &read["result"]["persisted"];
            assert!(
                persisted["cookies"].as_array().is_some_and(|c| c
                    .iter()
                    .any(|x| x["name"] == json!("js_tok") && x["value"] == json!("v1"))),
                "B1 decline: JS document.cookie must be persisted: {persisted}"
            );
            assert_eq!(
                persisted["storage"],
                json!([["https://wall.test", [["page_ls", "loaded"]]]]),
                "B1 decline: page-load localStorage must be persisted: {persisted}"
            );

            // Finish `run_decline` before starting `run_timeout` so `CertifiedFakeCdpWs`
            // (`serve_ws_single`) releases the browser WebSocket cleanly.
            let _ = client
                .call("run.finish", &json!({ "run_id": run_decline }))
                .await;

            // 2. Timed-out `wall.on_wall: ask`.
            let run_timeout = "r6-b1-timeout";
            let started_to = client
                .call(
                    "run.start",
                    &json!({
                        "run_id": run_timeout,
                        "settings": {
                            "browser": { "headless": false },
                            "wall": { "on_wall": "ask" },
                            "timeout": { "human_pause": 150 },
                        },
                    }),
                )
                .await;
            assert!(started_to.get("result").is_some(), "{started_to}");
            let pool_timeout = "b1-timeout.session-1";
            let opened_to = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "run_id": run_timeout, "pool_id": pool_timeout }),
                )
                .await;
            let page_id_to = opened_to["result"]["page_id"].as_str().unwrap().to_owned();
            let goto_to = client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_id_to, "url": "https://wall.test/article" }),
                )
                .await;
            assert!(goto_to.get("error").is_none(), "B1 timeout goto: {goto_to}");
            let read_to = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "page_id": page_id_to, "read_pool": pool_timeout }),
                )
                .await;
            let persisted_to = &read_to["result"]["persisted"];
            assert!(
                persisted_to["cookies"].as_array().is_some_and(|c| c
                    .iter()
                    .any(|x| x["name"] == json!("js_tok") && x["value"] == json!("v1"))),
                "B1 timeout: JS document.cookie must be persisted: {persisted_to}"
            );
            assert_eq!(
                persisted_to["storage"],
                json!([["https://wall.test", [["page_ls", "loaded"]]]]),
                "B1 timeout: page-load localStorage must be persisted: {persisted_to}"
            );

            let _ = client
                .call("run.finish", &json!({ "run_id": run_timeout }))
                .await;
            client.close().await;
        });
    }

    /// Regression for R6 B2a (#1615): pooled navigation where
    /// `consent_observed: Detected` and the automated Consent runner sets
    /// cookies + `localStorage` without a Human pause must persist the
    /// post-consent state and never overwrite `saved.storage` with the stale
    /// pre-consent inline snapshot.
    ///
    /// Covers: `story:6-255`
    #[test]
    fn pool_nav_consent_runner_settled_persists_post_consent_state_without_stale_overwrite() {
        let mut init = FakeNavState::new(PageCheckBehavior::ConsentDetectingStalePreConsent);
        init.post_consent_cookies.push(FakeNavState::make_cookie(
            "cmp_auto",
            "yes",
            "consent.test",
        ));
        init.post_consent_storage = vec![
            ("stage".to_owned(), "post_consent".to_owned()),
            ("prefs".to_owned(), "all".to_owned()),
        ];
        let state = Arc::new(Mutex::new(init));

        run_with_nav_engine(&state, 62, |mut client| async move {
            let run_id = "r6-b2a-consent-runner";
            let started = client
                .call(
                    "run.start",
                    &json!({
                        "run_id": run_id,
                        "settings": { "browser": { "headless": false } },
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");
            let pool_id = "b2a-runner.session-1";
            let opened = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "run_id": run_id, "pool_id": pool_id }),
                )
                .await;
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();
            let goto_res = client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": "https://consent.test/page" }),
                )
                .await;
            assert!(goto_res.get("error").is_none(), "B2a goto: {goto_res}");

            let read = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "page_id": page_id, "read_pool": pool_id }),
                )
                .await;
            let persisted = &read["result"]["persisted"];
            assert!(
                persisted["cookies"].as_array().is_some_and(|c| c
                    .iter()
                    .any(|x| x["name"] == json!("cmp_auto") && x["value"] == json!("yes"))),
                "B2a: automated consent runner cookie must be persisted: {persisted}"
            );
            assert_eq!(
                persisted["storage"],
                json!([[
                    "https://consent.test",
                    [["stage", "post_consent"], ["prefs", "all"]]
                ]]),
                "B2a: post-consent localStorage must be persisted: {persisted}"
            );
            assert_eq!(
                read["result"]["saved_storage"]["https://consent.test"],
                json!([["stage", "post_consent"], ["prefs", "all"]]),
                "B2a: stale pre-consent snapshot must never overwrite saved.storage: {}",
                read["result"]["saved_storage"]
            );

            let _ = client
                .call("run.finish", &json!({ "run_id": run_id }))
                .await;
            client.close().await;
        });
    }

    /// Regression for R6 B2b (#1615): clean pooled `{ status: "observed", origin }`
    /// emits 0 capture CDP commands and 0 SQLite writes, while `{ status: "unreadable" }`
    /// and `in_page_if_readable` `Ok(None)` (`WorldGone`) fall back to live
    /// capture and persist cookies + `localStorage`.
    ///
    /// Covers: `story:6-255`
    #[test]
    fn pool_nav_unreadable_and_world_gone_capture_while_clean_observed_emits_zero_work() {
        let state = Arc::new(Mutex::new(FakeNavState::new(
            PageCheckBehavior::CleanObserved,
        )));
        let state_driver = Arc::clone(&state);

        run_with_nav_engine(&state, 63, |mut client| async move {
            let run_id = "r6-b2b-nav";
            let started = client
                .call(
                    "run.start",
                    &json!({
                        "run_id": run_id,
                        "settings": { "browser": { "headless": false } },
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");

            // 1. Clean pooled `{ status: "observed", origin }` -> 0 capture CDP & 0 SQLite writes.
            let pool_clean = "b2b-clean.session-1";
            let opened_clean = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "run_id": run_id, "pool_id": pool_clean }),
                )
                .await;
            let page_clean = opened_clean["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let goto_clean = client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_clean, "url": "https://clean.test/" }),
                )
                .await;
            assert!(goto_clean.get("error").is_none(), "{goto_clean}");
            {
                let st = state_driver.lock();
                assert_eq!(
                    st.get_cookies_calls, 0,
                    "B2b clean observed: must send 0 Storage.getCookies"
                );
                assert_eq!(
                    st.read_storage_calls, 0,
                    "B2b clean observed: must send 0 READ_PAGE_STORAGE"
                );
            }
            let read_clean = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "page_id": page_clean, "read_pool": pool_clean }),
                )
                .await;
            assert!(
                read_clean["result"]["persisted"].is_null(),
                "B2b clean observed: must write 0 pool_session_state rows: {}",
                read_clean["result"]
            );

            // 2. `{ status: "unreadable" }` -> live capture persists cookie + localStorage.
            {
                let mut st = state_driver.lock();
                st.mode = PageCheckBehavior::Unreadable;
                st.cookies = vec![FakeNavState::make_cookie("u_tok", "1", "unreadable.test")];
                st.storage_items = vec![("u_k".to_owned(), "u_v".to_owned())];
            }
            let pool_unreadable = "b2b-unreadable.session-1";
            let opened_u = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "run_id": run_id, "pool_id": pool_unreadable }),
                )
                .await;
            let page_u = opened_u["result"]["page_id"].as_str().unwrap().to_owned();
            let goto_u = client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_u, "url": "https://unreadable.test/" }),
                )
                .await;
            assert!(goto_u.get("error").is_none(), "{goto_u}");
            let read_u = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "page_id": page_u, "read_pool": pool_unreadable }),
                )
                .await;
            let persisted_u = &read_u["result"]["persisted"];
            assert!(
                persisted_u["cookies"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|x| x["name"] == json!("u_tok"))),
                "B2b unreadable: live capture must persist cookie: {persisted_u}"
            );
            assert_eq!(
                persisted_u["storage"],
                json!([["https://unreadable.test", [["u_k", "u_v"]]]]),
                "B2b unreadable: live capture must persist localStorage: {persisted_u}"
            );

            // 3. `WorldGone` (`Ok(None)`) -> live capture persists cookie + localStorage.
            {
                let mut st = state_driver.lock();
                st.mode = PageCheckBehavior::WorldGone;
                st.cookies = vec![FakeNavState::make_cookie("g_tok", "2", "gone.test")];
                st.storage_items = vec![("g_k".to_owned(), "g_v".to_owned())];
            }
            let pool_gone = "b2b-world-gone.session-1";
            let opened_g = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "run_id": run_id, "pool_id": pool_gone }),
                )
                .await;
            let page_g = opened_g["result"]["page_id"].as_str().unwrap().to_owned();
            let goto_g = client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_g, "url": "https://gone.test/" }),
                )
                .await;
            assert!(goto_g.get("error").is_none(), "{goto_g}");
            let read_g = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "page_id": page_g, "read_pool": pool_gone }),
                )
                .await;
            let persisted_g = &read_g["result"]["persisted"];
            assert!(
                persisted_g["cookies"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|x| x["name"] == json!("g_tok"))),
                "B2b WorldGone: live capture must persist cookie: {persisted_g}"
            );
            assert_eq!(
                persisted_g["storage"],
                json!([["https://gone.test", [["g_k", "g_v"]]]]),
                "B2b WorldGone: live capture must persist localStorage: {persisted_g}"
            );

            let _ = client
                .call("run.finish", &json!({ "run_id": run_id }))
                .await;
            client.close().await;
        });
    }

    /// Regression for R7 Blocker 1 (#1615): real `consent/runner.js` emits
    /// `settled` and returns `"consent": "settled"` on every clean page with
    /// zero banner; clean pooled navigations must keep `PoolStateRead::Observed`
    /// and emit 0 capture CDP commands and 0 SQLite writes (both when
    /// `Message::Settled` arrived before `pageCheck` and while in flight).
    ///
    /// Covers: `story:6-255`
    #[test]
    fn pool_nav_clean_settled_consent_emits_zero_capture_cdp() {
        let state = Arc::new(Mutex::new(FakeNavState::new(
            PageCheckBehavior::CleanSettledObserved,
        )));
        let state_driver = Arc::clone(&state);

        run_with_nav_engine(&state, 64, |mut client| async move {
            let run_id = "r7-b1-clean-settled";
            let started = client
                .call(
                    "run.start",
                    &json!({
                        "run_id": run_id,
                        "settings": { "browser": { "headless": false } },
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");

            // 1. Clean page where `START` already emitted `settled` before `pageCheck`
            //    returns `"consent": "settled"`.
            let pool_a = "r7-clean-settled-a.session-1";
            let opened_a = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "run_id": run_id, "pool_id": pool_a }),
                )
                .await;
            let page_a = opened_a["result"]["page_id"].as_str().unwrap().to_owned();
            let goto_a = client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_a, "url": "https://clean-settled.test/" }),
                )
                .await;
            assert!(goto_a.get("error").is_none(), "{goto_a}");
            {
                let st = state_driver.lock();
                assert_eq!(
                    st.get_cookies_calls, 0,
                    "R7 clean settled: must send 0 Storage.getCookies"
                );
                assert_eq!(
                    st.read_storage_calls, 0,
                    "R7 clean settled: must send 0 READ_PAGE_STORAGE"
                );
            }
            let read_a = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "page_id": page_a, "read_pool": pool_a }),
                )
                .await;
            assert!(
                read_a["result"]["persisted"].is_null(),
                "R7 clean settled: must write 0 pool_session_state rows: {}",
                read_a["result"]
            );

            // 2. Clean page where `Message::Settled` is still in flight when
            //    `pageCheck` returns `"consent": "settled"`.
            state_driver.lock().mode = PageCheckBehavior::CleanSettledInFlight;
            let pool_b = "r7-clean-settled-b.session-1";
            let opened_b = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "run_id": run_id, "pool_id": pool_b }),
                )
                .await;
            let page_b = opened_b["result"]["page_id"].as_str().unwrap().to_owned();
            let goto_b = client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_b, "url": "https://clean-inflight.test/" }),
                )
                .await;
            assert!(goto_b.get("error").is_none(), "{goto_b}");
            {
                let st = state_driver.lock();
                assert_eq!(
                    st.get_cookies_calls, 0,
                    "R7 clean settled in-flight: must send 0 Storage.getCookies"
                );
                assert_eq!(
                    st.read_storage_calls, 0,
                    "R7 clean settled in-flight: must send 0 READ_PAGE_STORAGE"
                );
            }
            let read_b = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "page_id": page_b, "read_pool": pool_b }),
                )
                .await;
            assert!(
                read_b["result"]["persisted"].is_null(),
                "R7 clean settled in-flight: must write 0 pool_session_state rows: {}",
                read_b["result"]
            );

            let _ = client
                .call("run.finish", &json!({ "run_id": run_id }))
                .await;
            client.close().await;
        });
    }

    /// Regression for R7 Blocker 2 (#1615): late main-frame CMP settlement and
    /// child `<iframe>` CMP settlement during `page.goto` with stale
    /// pre-consent `PoolStateRead::Observed` must persist post-consent cookies
    /// & `localStorage` without stale pre-consent overwrite.
    ///
    /// Covers: `story:6-255`
    #[test]
    fn pool_nav_late_main_and_child_iframe_cmp_persists_post_consent_state() {
        let mut init = FakeNavState::new(PageCheckBehavior::LateMainSettledStalePreConsent);
        init.post_consent_cookies.push(FakeNavState::make_cookie(
            "cmp_late_main",
            "yes",
            "late-main.test",
        ));
        init.post_consent_storage = vec![("stage".to_owned(), "post_late_main".to_owned())];
        let state = Arc::new(Mutex::new(init));
        let state_driver = Arc::clone(&state);

        run_with_nav_engine(&state, 65, |mut client| async move {
            let run_id = "r7-b2-late-and-iframe-cmp";
            let started = client
                .call(
                    "run.start",
                    &json!({
                        "run_id": run_id,
                        "settings": { "browser": { "headless": false } },
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");

            // 1. Late main-frame CMP settling alongside `"consent": "settled"`
            //    and stale pre-consent snapshot during `page.goto`.
            let pool_main = "r7-late-main.session-1";
            let opened_main = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "run_id": run_id, "pool_id": pool_main }),
                )
                .await;
            let page_main = opened_main["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let goto_main = client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_main, "url": "https://late-main.test/page" }),
                )
                .await;
            assert!(goto_main.get("error").is_none(), "{goto_main}");
            let read_main = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "page_id": page_main, "read_pool": pool_main }),
                )
                .await;
            let persisted_main = &read_main["result"]["persisted"];
            assert!(
                persisted_main["cookies"].as_array().is_some_and(|c| c
                    .iter()
                    .any(|x| x["name"] == json!("cmp_late_main") && x["value"] == json!("yes"))),
                "R7 late main CMP cookie must be persisted: {persisted_main}"
            );
            assert_eq!(
                persisted_main["storage"],
                json!([["https://late-main.test", [["stage", "post_late_main"]]]]),
                "R7 late main CMP localStorage must be persisted: {persisted_main}"
            );
            assert_eq!(
                read_main["result"]["saved_storage"]["https://late-main.test"],
                json!([["stage", "post_late_main"]]),
                "R7 late main CMP must not leave stale pre-consent storage: {}",
                read_main["result"]["saved_storage"]
            );

            // 2. Child `<iframe>` CMP outcome during `page.goto` while main frame
            //    reports `"consent": "settled"` and stale pre-consent snapshot.
            {
                let mut st = state_driver.lock();
                st.mode = PageCheckBehavior::ChildIframeCmpStalePreConsent;
                st.cookies.clear();
                st.storage_items.clear();
                st.post_consent_cookies = vec![FakeNavState::make_cookie(
                    "cmp_iframe",
                    "yes",
                    "iframe-cmp.test",
                )];
                st.post_consent_storage = vec![("stage".to_owned(), "post_iframe_cmp".to_owned())];
                st.child_ctx_id = None;
            }
            let pool_iframe = "r7-child-iframe.session-1";
            let opened_iframe = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "run_id": run_id, "pool_id": pool_iframe }),
                )
                .await;
            let page_iframe = opened_iframe["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let goto_iframe = client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_iframe, "url": "https://iframe-cmp.test/page" }),
                )
                .await;
            assert!(goto_iframe.get("error").is_none(), "{goto_iframe}");
            let read_iframe = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "page_id": page_iframe, "read_pool": pool_iframe }),
                )
                .await;
            let persisted_iframe = &read_iframe["result"]["persisted"];
            assert!(
                persisted_iframe["cookies"].as_array().is_some_and(|c| c
                    .iter()
                    .any(|x| x["name"] == json!("cmp_iframe") && x["value"] == json!("yes"))),
                "R7 child-iframe CMP cookie must be persisted: {persisted_iframe}"
            );
            assert_eq!(
                persisted_iframe["storage"],
                json!([["https://iframe-cmp.test", [["stage", "post_iframe_cmp"]]]]),
                "R7 child-iframe CMP localStorage must be persisted: {persisted_iframe}"
            );
            assert_eq!(
                read_iframe["result"]["saved_storage"]["https://iframe-cmp.test"],
                json!([["stage", "post_iframe_cmp"]]),
                "R7 child-iframe CMP must not leave stale pre-consent storage: {}",
                read_iframe["result"]["saved_storage"]
            );

            let _ = client
                .call("run.finish", &json!({ "run_id": run_id }))
                .await;
            client.close().await;
        });
    }

    /// Regression for R7 Blocker 2 / R8 B3 (#1615): late async CMP settling
    /// AFTER `page.goto` returned, BEFORE `opened()` (parameterized over main
    /// frame and child `<iframe>`), persists post-consent cookies &
    /// `localStorage` and consumes the latch so a subsequent clean
    /// `page.content` emits zero capture CDP commands.
    ///
    /// Covers: `story:6-255`
    #[rstest::rstest]
    #[case::main_frame(false, "main", 81, 66)]
    #[case::child_iframe(true, "iframe", 82, 67)]
    fn pool_nav_late_cmp_after_goto_before_opened_persists_and_consumes_latch(
        #[case] is_child: bool,
        #[case] label: &str,
        #[case] barrier_id: u64,
        #[case] seed: u64,
    ) {
        let pool_late = format!("r7-after-goto-{label}.session-1");
        let url = format!("https://after-goto-{label}.test/");
        let domain = format!("after-goto-{label}.test");
        let cookie_name = format!("cmp_after_goto_{label}");
        let stage_val = format!("post_after_goto_{label}");

        let mut init = FakeNavState::new(PageCheckBehavior::CleanSettledObserved);
        init.post_consent_cookies = vec![FakeNavState::make_cookie(&cookie_name, "yes", &domain)];
        init.post_consent_storage = vec![("stage".to_owned(), stage_val.clone())];
        init.inject_late_cmp_on_html = Some((is_child, barrier_id));
        let state = Arc::new(Mutex::new(init));
        let state_driver = Arc::clone(&state);

        run_with_nav_engine(&state, seed, |mut client| async move {
            let run_id = format!("r7-b2-after-goto-{label}");
            let started = client
                .call(
                    "run.start",
                    &json!({
                        "run_id": run_id,
                        "settings": { "browser": { "headless": false } },
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");

            let opened_late = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "run_id": run_id, "pool_id": pool_late }),
                )
                .await;
            let page_late = opened_late["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let goto_late = client
                .call("page.goto", &json!({ "page_id": page_late, "url": url }))
                .await;
            assert!(goto_late.get("error").is_none(), "{goto_late}");
            if is_child {
                wait_for_nav_event(
                    &state_driver,
                    |st| st.child_ctx_id.is_some(),
                    "child iframe context to start before late CMP injection",
                )
                .await;
            }
            // `page.content` #1 runs `opened()` (before late CMP), then `DOM.getOuterHTML`
            // injects the late CMP outcome + settled + sheet barrier.
            let content_1 = client
                .call("page.content", &json!({ "page_id": page_late }))
                .await;
            assert!(content_1.get("error").is_none(), "{content_1}");
            wait_for_nav_event(
                &state_driver,
                |st| st.answered_barriers.contains(&barrier_id),
                "consent listener to process late CMP outcome before opened()",
            )
            .await;
            // `page.content` #2 enters `opened()` -> `consent_verdict(ConsentObserved::None)`
            // and must persist the post-consent cookies & localStorage.
            let content_2 = client
                .call("page.content", &json!({ "page_id": page_late }))
                .await;
            assert!(content_2.get("error").is_none(), "{content_2}");
            let read_late = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "page_id": page_late, "read_pool": pool_late }),
                )
                .await;
            let persisted_late = &read_late["result"]["persisted"];
            assert!(
                persisted_late["cookies"].as_array().is_some_and(|c| c
                    .iter()
                    .any(|x| x["name"] == json!(cookie_name) && x["value"] == json!("yes"))),
                "R7 late CMP before opened() (is_child={is_child}) must persist cookie: {persisted_late}"
            );
            let expected_origin = url.trim_end_matches('/');
            assert_eq!(
                persisted_late["storage"],
                json!([[expected_origin, [["stage", stage_val]]]]),
                "R7 late CMP before opened() (is_child={is_child}) must persist localStorage: {persisted_late}"
            );
            // Subsequent `page.content` #3 must NOT capture again (latch consumed).
            let (before_c, before_s) = {
                let st = state_driver.lock();
                (st.get_cookies_calls, st.read_storage_calls)
            };
            let content_3 = client
                .call("page.content", &json!({ "page_id": page_late }))
                .await;
            assert!(content_3.get("error").is_none(), "{content_3}");
            let (after_c, after_s) = {
                let st = state_driver.lock();
                (st.get_cookies_calls, st.read_storage_calls)
            };
            assert_eq!(
                (after_c, after_s),
                (before_c, before_s),
                "R7 latch must be consumed so next clean opened() emits 0 capture CDP"
            );

            let _ = client
                .call("run.finish", &json!({ "run_id": run_id }))
                .await;
            client.close().await;
        });
    }

    /// Regression for R8 B1 (#1615): when `Set-Cookie` and Consent
    /// `Outcome(Refused)` both arrive while the page is still `Navigating`,
    /// `Opener::close` must fall back from skipped `persist_pool_page_state`
    /// to `persist_pool_session_cookies_for_page` and persist the cookies, and
    /// `Opener::release` must likewise fall back when full page-state capture
    /// fails.
    ///
    /// Covers: `story:6-255`
    #[test]
    fn pool_nav_set_cookie_and_consent_refused_while_navigating_persists_on_opener_close() {
        let mut init = FakeNavState::new(PageCheckBehavior::NavigatingWithSetCookieAndRefused);
        init.cookies
            .push(FakeNavState::make_cookie("nav_sc", "yes", "nav-close.test"));
        init.storage_items = vec![("nav_ls".to_owned(), "v1".to_owned())];
        let state = Arc::new(Mutex::new(init));
        let state_driver = Arc::clone(&state);

        run_with_nav_engine(&state, 68, |mut client| async move {
            let run_id = "r8-b1-nav-close";
            let started = client
                .call(
                    "run.start",
                    &json!({
                        "run_id": run_id,
                        "settings": { "browser": { "headless": false } },
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");

            // 1. `Set-Cookie` + `Outcome(Refused)` while `Navigating` -> `Opener::close`.
            let pool_close = "r8-b1-close.session-1";
            let opened = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "run_id": run_id, "pool_id": pool_close }),
                )
                .await;
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();
            let goto_id = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": "https://nav-close.test/page" }),
                )
                .await;
            wait_for_nav_event(
                &state_driver,
                |st| st.answered_barriers.contains(&83),
                "Outcome(Refused) barrier 83 while Navigating",
            )
            .await;

            let closed = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({
                        "page_id": page_id,
                        "close_opener": true,
                        "read_pool": pool_close,
                    }),
                )
                .await;
            assert!(closed.get("error").is_none(), "{closed}");
            assert_eq!(
                closed["result"]["was_navigating"],
                json!(true),
                "page must be in Navigating state when Opener::close runs"
            );
            let persisted = &closed["result"]["persisted"];
            assert!(
                persisted["cookies"].as_array().is_some_and(|c| c
                    .iter()
                    .any(|x| x["name"] == json!("nav_sc") && x["value"] == json!("yes"))),
                "R8 B1 Opener::close while Navigating must persist cookies via fallback: {persisted}"
            );
            {
                let st = state_driver.lock();
                assert_eq!(
                    st.read_storage_calls, 0,
                    "full page-state capture must be skipped while Navigating"
                );
                assert_eq!(
                    st.get_cookies_calls, 1,
                    "cookie-only fallback must run once on Opener::close"
                );
            }
            let goto_res = client.wait_for(goto_id).await;
            assert!(
                goto_res.get("error").is_some(),
                "in-flight page.goto must end when Opener::close closes page: {goto_res}"
            );

            // 2. Open page where `consent_intervened` is armed and full capture
            //    (`READ_PAGE_STORAGE`) fails -> `Opener::release` falls back to
            //    cookie-only persistence inside `counted_as_releasing`.
            {
                let mut st = state_driver.lock();
                st.mode = PageCheckBehavior::CleanSettledObserved;
                st.cookies.clear();
                st.storage_items.clear();
                st.post_consent_cookies = vec![FakeNavState::make_cookie(
                    "rel_sc",
                    "yes",
                    "rel-fallback.test",
                )];
                st.post_consent_storage = vec![("k".to_owned(), "v".to_owned())];
                st.inject_late_cmp_on_html = Some((false, 84));
                st.fail_read_storage = true;
                st.get_cookies_calls = 0;
                st.read_storage_calls = 0;
            }
            let pool_release = "r8-b1-release.session-1";
            let opened_rel = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({ "run_id": run_id, "pool_id": pool_release }),
                )
                .await;
            let page_rel = opened_rel["result"]["page_id"].as_str().unwrap().to_owned();
            let release_goto = client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_rel, "url": "https://rel-fallback.test/page" }),
                )
                .await;
            assert!(release_goto.get("error").is_none(), "{release_goto}");
            let content_rel = client
                .call("page.content", &json!({ "page_id": page_rel }))
                .await;
            assert!(content_rel.get("error").is_none(), "{content_rel}");
            wait_for_nav_event(
                &state_driver,
                |st| st.answered_barriers.contains(&84),
                "late Outcome(Refused) barrier 84 before Opener::release",
            )
            .await;
            let released = client
                .call(
                    "test.r6_open_pool_page",
                    &json!({
                        "page_id": page_rel,
                        "release_opener": true,
                        "read_pool": pool_release,
                    }),
                )
                .await;
            assert!(released.get("error").is_none(), "{released}");
            let persisted_rel = &released["result"]["persisted"];
            assert!(
                persisted_rel["cookies"].as_array().is_some_and(|c| c
                    .iter()
                    .any(|x| x["name"] == json!("rel_sc") && x["value"] == json!("yes"))),
                "R8 B1 Opener::release must fall back to cookie-only persistence when full capture fails: {persisted_rel}"
            );

            let _ = client
                .call("run.finish", &json!({ "run_id": run_id }))
                .await;
            client.close().await;
        });
    }
}
