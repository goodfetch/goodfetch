//! Unit tests for source domain bounds and approval pause cancellation
//! invariants (ADRs 0056, 0092, 0117; tickets #745, #1079, #4939).

use std::collections::BTreeMap;
use std::task::Poll;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::runs::{self, EndedBy, Start, Started};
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
use goodfetch_protocol::page::pause::{
    HUMAN_PAUSE_ANSWER, HUMAN_PAUSE_KIND, HumanPauseAnswerChoice,
};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::{RunId, RunKind, Tags};
use goodfetch_protocol::settings::session_source::{BrowserName, SessionSource, StateFileFormat};
use goodfetch_test_support::TestEnv;
use serde_json::json;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::{
    ApprovalAction, ApprovalAnswerKind, ApprovalWait, Approvals, PendingApproval, SessionScope,
    SourceDomains, approval_cancelled, source_approval_domains, widened_identity_domains,
};
use crate::browser_run::BrowserRun;

/// `*` in `session.source.domains` allows any domain only when written
/// explicitly (ADR 0056).
/// Covers: story:12-91, setting:session.source
#[test]
fn source_domains_star_allows_all_only_when_explicitly_written() {
    let narrow = SourceDomains::for_navigation(
        &SessionSource::RunningBrowser {
            browser: BrowserName::Chrome,
            domains: vec!["example.com".to_owned()],
            path: None,
        },
        false,
    )
    .expect("bound source");
    assert!(narrow.check_url("https://app.example.com/home").is_ok());
    assert_eq!(
        narrow.check_url("https://other.test/page"),
        Err("other.test".to_owned())
    );

    let star = SourceDomains::for_navigation(
        &SessionSource::RunningBrowser {
            browser: BrowserName::Chrome,
            domains: vec!["*".to_owned()],
            path: None,
        },
        false,
    )
    .expect("star source");
    assert!(star.check_url("https://other.test/page").is_ok());
    assert!(star.check_domain(".other.test").is_ok());

    // Literal `*` survives snapshot/from_snapshot round-trip.
    let (kind, req, allowed) = star.snapshot();
    let restored = SourceDomains::from_snapshot(kind, req, allowed);
    assert_eq!(restored.allowed_list(), vec!["*".to_owned()]);
    assert!(restored.check_url("https://other.test/page").is_ok());

    // Fullwidth asterisk (`＊`) and confusables never smuggle `*`.
    let confusable = SourceDomains::for_navigation(
        &SessionSource::RunningBrowser {
            browser: BrowserName::Chrome,
            domains: vec!["＊".to_owned(), "＊.".to_owned(), "\u{200B}＊".to_owned()],
            path: None,
        },
        false,
    )
    .expect("bound source");
    assert_eq!(
        confusable.allowed_list(),
        Vec::<String>::new(),
        "confusable star must never insert `*`"
    );
    assert_eq!(
        confusable.check_url("https://other.test/page"),
        Err("other.test".to_owned())
    );

    let restored_confusable = SourceDomains::from_snapshot(
        "running_browser",
        false,
        vec!["＊".to_owned(), "\u{200B}＊".to_owned()],
    );
    assert_eq!(
        restored_confusable.allowed_list(),
        Vec::<String>::new(),
        "from_snapshot must reject confusable star"
    );
    assert_eq!(
        restored_confusable.check_url("https://other.test/page"),
        Err("other.test".to_owned())
    );
}

/// B1-1: `SourceDomains::check_url` must fail closed on non-LDH, double-dot,
/// leading-dot, and wildcard URL hosts unless the source explicitly holds `"*"`.
#[rstest::rstest]
#[case::underscore("https://my_sub.evil.test/login", "my_sub.evil.test")]
#[case::leading_hyphen("https://-evil.test/page", "-evil.test")]
#[case::double_trailing_dot("https://evil.test../login", "evil.test..")]
#[case::bang("https://evil.test!foo/login", "evil.test!foo")]
#[case::double_internal_dot("https://a..evil.test/login", "a..evil.test")]
#[case::semicolon("https://evil.test;foo=bar/page", "evil.test;foo=bar")]
#[case::leading_dot("https://.evil.test/login", ".evil.test")]
#[case::double_leading_dot("https://..evil.test/login", "..evil.test")]
#[case::star("https://*/login", "*")]
fn source_domains_check_url_fails_closed_on_non_ldh_and_double_dot_urls(
    #[case] url: &str,
    #[case] expected_host: &str,
) {
    let narrow = SourceDomains::for_navigation(
        &SessionSource::RunningBrowser {
            browser: BrowserName::Chrome,
            domains: vec!["example.com".to_owned()],
            path: None,
        },
        false,
    )
    .expect("bound source");
    let confusable = SourceDomains::for_navigation(
        &SessionSource::RunningBrowser {
            browser: BrowserName::Chrome,
            domains: vec!["＊".to_owned()],
            path: None,
        },
        false,
    )
    .expect("confusable source");
    let star = SourceDomains::for_navigation(
        &SessionSource::RunningBrowser {
            browser: BrowserName::Chrome,
            domains: vec!["*".to_owned()],
            path: None,
        },
        false,
    )
    .expect("star source");

    assert_eq!(
        narrow.check_url(url),
        Err(expected_host.to_owned()),
        "narrow SourceDomains must fail closed for {url}"
    );
    assert_eq!(
        confusable.check_url(url),
        Err(expected_host.to_owned()),
        "confusable SourceDomains must fail closed for {url}"
    );
    assert_eq!(
        star.check_url(url),
        Ok(()),
        "unrestricted `*` SourceDomains allows {url}"
    );
}

#[test]
fn source_approval_domains_never_emits_wildcard_for_cookie_header_or_raw_invalid_hosts() {
    let assert_empty_cookie_domain = |bad: &str| {
        assert_eq!(
            source_approval_domains(&SessionSource::CookieHeader {
                header: "k=v".to_owned(),
                domain: bad.to_owned(),
            }),
            Vec::<String>::new(),
            "cookie_header domain `{bad}` must never emit wildcard or raw fallback"
        );
    };
    assert_empty_cookie_domain("*");
    assert_empty_cookie_domain("＊");
    assert_empty_cookie_domain("\u{200B}＊");
    assert_empty_cookie_domain("evil.test;foo=bar");

    let dirty_state = json!({
        "cookies": [
            { "name": "a", "value": "1", "domain": "evil.test;foo=bar", "path": "/" },
            { "name": "b", "value": "2", "domain": "＊", "path": "/" },
            { "name": "c", "value": "3", "domain": "Bücher.Test", "path": "/" }
        ],
        "origins": []
    })
    .to_string();
    assert_eq!(
        source_approval_domains(&SessionSource::StateFile {
            path: None,
            upload: Some(dirty_state),
            format: Some(StateFileFormat::StorageState),
            key: None,
            domains: None,
        }),
        vec!["xn--bcher-kva.test".to_owned()]
    );
}

/// Overwriting an existing Saved identity with extra domains detects the
/// exact widened registrable domains (ADR 0056; #745/#1079).
#[test]
fn widened_identity_domains_detects_added_domains_only() {
    assert_eq!(
        widened_identity_domains(&["example.com".to_owned()], &["example.com".to_owned()]),
        Vec::<String>::new()
    );
    assert_eq!(
        widened_identity_domains(
            &["example.com".to_owned()],
            &["sub.example.com".to_owned(), "other.test".to_owned()],
        ),
        vec!["other.test".to_owned()]
    );
    assert_eq!(
        widened_identity_domains(&["*".to_owned()], &["other.test".to_owned()]),
        Vec::<String>::new()
    );
    assert_eq!(
        widened_identity_domains(&[], &["example.com".to_owned()]),
        Vec::<String>::new()
    );
}

/// Every approval pause publishes `domains` and its expected answer kind,
/// and `answer_human_pause` enforces the matching answer kind without
/// dropping the waiting pause on a mismatched choice (ADR 0056; #1079).
#[test]
fn approval_human_pause_validates_answer_kind_and_preserves_waiting_pause() {
    let approvals = Approvals::default();
    let now = std::time::SystemTime::UNIX_EPOCH;

    for (id, action, valid_choice, wrong_choice) in [
        (
            "approval-import",
            ApprovalAction::ImportLogin {
                source_kind: "cookie_header",
                domains: vec!["site.test".to_owned()],
                target: "Saved identity `acct`".to_owned(),
                added_domains: vec!["other.test".to_owned()],
            },
            HumanPauseAnswerChoice::Approve,
            HumanPauseAnswerChoice::AddDomain,
        ),
        (
            "approval-add",
            ApprovalAction::NavigateUnlistedDomain {
                session_id: SessionId("r.session-1".to_owned()),
                page_id: PageId("r.page-1".to_owned()),
                source_kind: "running_browser",
                domain: "other.test".to_owned(),
                url: "https://other.test/login".to_owned(),
                allowed: vec!["site.test".to_owned()],
            },
            HumanPauseAnswerChoice::AddDomain,
            HumanPauseAnswerChoice::Approve,
        ),
        (
            "approval-reimport",
            ApprovalAction::ReimportLogin {
                session_id: SessionId("r.session-1".to_owned()),
                page_id: Some(PageId("r.page-1".to_owned())),
                source_kind: "state_file",
                domains: vec!["site.test".to_owned()],
                target: "Session `r.session-1`".to_owned(),
            },
            HumanPauseAnswerChoice::ApproveReimport,
            HumanPauseAnswerChoice::Done,
        ),
        (
            "approval-delete",
            ApprovalAction::DeleteIdentity {
                name: "acct".to_owned(),
                domains: vec!["site.test".to_owned()],
            },
            HumanPauseAnswerChoice::Approve,
            HumanPauseAnswerChoice::ApproveReimport,
        ),
        (
            "approval-export",
            ApprovalAction::ExportIdentity {
                name: "acct".to_owned(),
                domains: vec!["site.test".to_owned()],
            },
            HumanPauseAnswerChoice::Approve,
            HumanPauseAnswerChoice::ThisRun,
        ),
    ] {
        let details = action.details("identity.import", "mcp", now, None);
        assert_eq!(
            details.get("operation"),
            Some(&json!("identity.import")),
            "approval {id} must include actual operation: {details:?}"
        );
        assert!(
            details.get("domains").is_some(),
            "approval {id} must include domains: {details:?}"
        );
        assert!(
            details.get("reason").is_some(),
            "approval {id} must include reason: {details:?}"
        );
        let (tx, mut rx) = oneshot::channel();
        let item = goodfetch_protocol::needs_you::NeedsYouItem {
            id: id.to_owned(),
            kind: HUMAN_PAUSE_KIND.to_owned(),
            since: now,
            run: None,
            schedule: None,
            summary: action.summary(),
            actions: vec![HUMAN_PAUSE_ANSWER.name.to_owned()],
            details,
        };
        approvals.0.pending.lock().insert(
            id.to_owned(),
            PendingApproval {
                item,
                page_id: action.page_id(),
                expected: action.expected_answer(),
                tx: Some(tx),
            },
        );
        let mismatched = approvals
            .answer_human_pause(id, wrong_choice, "alice".to_owned(), None)
            .expect("pending approval exists");
        assert!(
            mismatched.is_err(),
            "mismatched choice {wrong_choice:?} must fail for {id}"
        );
        assert!(
            rx.try_recv().is_err(),
            "mismatched choice must not resolve {id}"
        );

        let ok = approvals
            .answer_human_pause(id, valid_choice, "alice".to_owned(), None)
            .expect("approval still waiting after mismatch")
            .expect("matching choice succeeds");
        assert!(ok.accepted);
        let decision = rx.try_recv().expect("decision delivered");
        assert!(decision.approved);
        assert_eq!(decision.person, "alice");
        assert_eq!(
            action.expected_answer() == ApprovalAnswerKind::AddDomain,
            matches!(action, ApprovalAction::NavigateUnlistedDomain { .. })
        );
    }
}

/// `source_approval_domains` extracts domains from uploaded clear-text
/// `state_file` payloads in memory without reading disk paths or touching
/// encrypted `session_export` keys, and respects explicit `domains` (ADR 0056).
#[test]
fn source_approval_domains_inspects_uploaded_plaintext_without_decrypting_or_reading_disk() {
    let storage_state = json!({
        "cookies": [
            { "name": "sid", "value": "secret-val", "domain": ".app.alpha.test", "path": "/" }
        ],
        "origins": [
            { "origin": "https://portal.beta.test", "localStorage": [{ "name": "k", "value": "v" }] }
        ]
    })
    .to_string();
    assert_eq!(
        source_approval_domains(&SessionSource::StateFile {
            path: None,
            upload: Some(storage_state.clone()),
            format: None,
            key: None,
            domains: None,
        }),
        vec!["alpha.test".to_owned(), "beta.test".to_owned()]
    );

    // Explicit `domains` scopes the approval prompt directly.
    assert_eq!(
        source_approval_domains(&SessionSource::StateFile {
            path: None,
            upload: Some(storage_state),
            format: Some(StateFileFormat::StorageState),
            key: None,
            domains: Some(vec!["alpha.test".to_owned()]),
        }),
        vec!["alpha.test".to_owned()]
    );

    // Encrypted `session_export` never decrypts or resolves `key` pre-approval.
    assert_eq!(
        source_approval_domains(&SessionSource::StateFile {
            path: None,
            upload: Some(
                "-----BEGIN AGE ENCRYPTED FILE-----\nYWJj\n-----END AGE ENCRYPTED FILE-----\n"
                    .to_owned()
            ),
            format: None,
            key: Some("env:MUST_NOT_RESOLVE".to_owned()),
            domains: None,
        }),
        Vec::<String>::new()
    );

    // Disk `path` without explicit `domains` performs zero filesystem I/O.
    assert_eq!(
        source_approval_domains(&SessionSource::StateFile {
            path: Some("/nonexistent/path/must-not-be-read.json".to_owned()),
            upload: None,
            format: None,
            key: None,
            domains: None,
        }),
        Vec::<String>::new()
    );

    // Cookie header carries its domain without exposing cookie material.
    assert_eq!(
        source_approval_domains(&SessionSource::CookieHeader {
            header: "session=top-secret-canary".to_owned(),
            domain: "site.test".to_owned(),
        }),
        vec!["site.test".to_owned()]
    );

    // Whitespace-padded, leading-dot, and uppercase domains are normalized so
    // approval scope and widening detection always match post-approval parsing.
    assert_eq!(
        source_approval_domains(&SessionSource::CookieHeader {
            header: "k=v".to_owned(),
            domain: " evil.test ".to_owned(),
        }),
        vec!["evil.test".to_owned()]
    );
    assert_eq!(
        source_approval_domains(&SessionSource::CookieHeader {
            header: "k=v".to_owned(),
            domain: "\t.Sub.Evil.Test\n".to_owned(),
        }),
        vec!["evil.test".to_owned()]
    );
    assert_eq!(
        source_approval_domains(&SessionSource::StateFile {
            path: None,
            upload: Some("{}".to_owned()),
            format: None,
            key: None,
            domains: Some(vec![
                " sub.evil.test ".to_owned(),
                "\tevil.test\n".to_owned()
            ]),
        }),
        vec!["evil.test".to_owned()]
    );
    assert_eq!(
        widened_identity_domains(&["orig.test".to_owned()], &[" evil.test ".to_owned()]),
        vec!["evil.test".to_owned()]
    );
    assert_eq!(
        widened_identity_domains(&["orig.test".to_owned()], &["\tevil.test\n".to_owned()]),
        vec!["evil.test".to_owned()]
    );
}

/// Client-initiated cancellation of an approval pause outside a Run returns
/// `call_cancelled` with `by: "client"` and no fabricated closed Session.
#[test]
fn client_approval_cancellation_reports_client_by_without_closed_session() {
    let err = approval_cancelled(None, None);
    assert_eq!(err.code(), "call_cancelled");
    let details = err.details().expect("call_cancelled details");
    assert_eq!(details["by"], json!("client"));
    assert!(details.get("closed").is_none(), "{details:?}");
}

/// B3-3: when `tx.send(Approve)` and cancellation (`run`, `session`,
/// `cancellation`) become ready in the same turn while `wait_for_approval`
/// is parked, the next poll must prioritize cancellation and return
/// `Err(...)`, never `Ok`.
#[expect(
    clippy::disallowed_methods,
    reason = "test runs on the deterministic paused Clock and seeded Entropy (ADR 0059)"
)]
#[test]
fn wait_for_approval_prioritizes_cancellation_over_same_turn_approval() {
    const RACE_OP: Operation = Operation {
        name: "test.approval_cancel_race",
        description: "Races same-turn approval delivery against cancellation.",
        class: OperationClass::Effect,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<serde_json::Value>,
        result: schema_of::<serde_json::Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
    };

    async fn run_race(
        _params: serde_json::Value,
        context: CallContext,
    ) -> Result<serde_json::Value, CallError> {
        let approvals = Approvals::default();

        // 1. Race `tx.send(Approve)` + `cancellation.cancel()` in the same turn.
        let token = CancellationToken::new();
        let mut wait = Box::pin(approvals.wait_for_approval(ApprovalWait {
            action: ApprovalAction::ImportLogin {
                source_kind: "cookie_header",
                domains: vec!["site.test".to_owned()],
                target: "Saved identity `acct`".to_owned(),
                added_domains: Vec::new(),
            },
            operation: "identity.import",
            actor: "model (sdk_typescript)".to_owned(),
            run: None,
            session: None,
            engine: context.engine(),
            cancellation: token.clone(),
        }));
        let id1 = std::future::poll_fn(|cx| {
            assert!(
                wait.as_mut().poll(cx).is_pending(),
                "wait_for_approval must park before answer/cancel"
            );
            let id = approvals.0.pending.lock().keys().next().cloned();
            match id {
                Some(id) => Poll::Ready(id),
                None => Poll::Pending,
            }
        })
        .await;
        let ack = approvals.answer(&id1, true, "alice".to_owned(), None);
        assert!(ack.accepted, "approval must be accepted before cancel");
        token.cancel();
        let cancel_err = wait
            .await
            .expect_err("cancellation must beat same-turn Approve");
        assert_eq!(cancel_err.code(), "call_cancelled");

        // 2. Race `tx.send(Approve)` + `session` stopping in the same turn.
        let (session_ended_tx, session_ended_rx) = watch::channel(false);
        let session_owner = CancellationToken::new();
        let mut wait_session = Box::pin(approvals.wait_for_approval(ApprovalWait {
            action: ApprovalAction::SaveIdentity {
                session_id: SessionId("approval-race-session.session-1".to_owned()),
                name: "acct".to_owned(),
                domains: vec!["site.test".to_owned()],
                added_domains: Vec::new(),
            },
            operation: "session.save_identity",
            actor: "model (sdk_typescript)".to_owned(),
            run: None,
            session: Some(SessionScope {
                owner: session_owner.child_token(),
                ended: session_ended_rx,
            }),
            engine: context.engine(),
            cancellation: CancellationToken::new(),
        }));
        let id_sess = std::future::poll_fn(|cx| {
            assert!(
                wait_session.as_mut().poll(cx).is_pending(),
                "session-scoped wait_for_approval must park"
            );
            let id = approvals.0.pending.lock().keys().next().cloned();
            match id {
                Some(id) => Poll::Ready(id),
                None => Poll::Pending,
            }
        })
        .await;
        let ack_sess = approvals.answer(&id_sess, true, "alice".to_owned(), None);
        assert!(ack_sess.accepted);
        session_ended_tx.send_replace(true);
        session_owner.cancel();
        let sess_err = wait_session
            .await
            .expect_err("session cancel must beat same-turn Approve");
        assert_eq!(sess_err.code(), "call_cancelled");
        assert_eq!(
            sess_err.details().expect("details")["closed"],
            json!("session")
        );

        // 3. Race `tx.send(Approve)` + `run` stopping in the same turn.
        let run_id = RunId::parse("approval-race-run").unwrap();
        let Started::New(parts) = context
            .runs()
            .start(Start {
                run_id: Some(run_id),
                tags: Tags::default(),
                kind: RunKind::Collie,
                needs: Product::Collie,
                inputs: BTreeMap::new(),
                ended_by: EndedBy::Driver,
                initialize: None,
                policy_version: None,
                weakened: Vec::new(),
                binding: None,
                clean_up_digest: None,
                checkpoint_interval: None,
                timeout: None,
                settings: None,
                detached: false,
            })
            .await
            .map_err(goodfetch_engine::run::start_error)?
        else {
            panic!("expected fresh run");
        };
        let browser = BrowserRun::of(&parts, context.engine());
        let mut wait_run = Box::pin(approvals.wait_for_approval(ApprovalWait {
            action: ApprovalAction::ImportLogin {
                source_kind: "cookie_header",
                domains: vec!["site.test".to_owned()],
                target: "Run `approval-race-run`".to_owned(),
                added_domains: Vec::new(),
            },
            operation: "run.new_session",
            actor: "model (sdk_typescript)".to_owned(),
            run: Some(&browser),
            session: None,
            engine: context.engine(),
            cancellation: CancellationToken::new(),
        }));
        let id2 = std::future::poll_fn(|cx| {
            assert!(
                wait_run.as_mut().poll(cx).is_pending(),
                "run-scoped wait_for_approval must park"
            );
            let id = approvals.0.pending.lock().keys().next().cloned();
            match id {
                Some(id) => Poll::Ready(id),
                None => Poll::Pending,
            }
        })
        .await;
        let ack2 = approvals.answer(&id2, true, "alice".to_owned(), None);
        assert!(ack2.accepted);
        parts.end.end(runs::Ending::Finished(Vec::new())).await;
        browser.identity.owner().cancelled().await;
        let run_err = wait_run
            .await
            .expect_err("run stop must beat same-turn Approve");
        assert_eq!(run_err.code(), "call_cancelled");
        assert_eq!(run_err.details().expect("details")["closed"], json!("run"));

        Ok(json!({ "ok": true }))
    }

    let env = TestEnv::new();
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(Contribution::new("test").with_handler(Handler::new(&RACE_OP, run_race)));
    let engine = Engine::new(identity, &composition).unwrap();
    let rt = goodfetch_test_support::runtime();
    let reply = rt.block_on(async {
        let deps = Dependencies {
            environment: BTreeMap::new(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned()),
            clock: Clock::paused(env.start_time()),
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        };
        let (network, dialer) = transport::in_memory();
        let client = async {
            let (reader, mut writer) = dialer.connect().await.unwrap().split();
            let mut lines = BufReader::new(reader).lines();
            let mut send_and_wait = async |id: i64, method: &str, params: serde_json::Value| {
                let mut line = serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": method,
                    "params": params,
                }))
                .unwrap();
                line.push(b'\n');
                writer.write_all(&line).await.unwrap();
                loop {
                    let raw = lines.next_line().await.unwrap().unwrap();
                    let msg: serde_json::Value = serde_json::from_str(&raw).unwrap();
                    if msg["id"] == json!(id) {
                        return msg;
                    }
                }
            };
            let _ = send_and_wait(
                0,
                "hello",
                json!({
                    "protocol_version": "0.1",
                    "surface": "rust",
                    "needs": "collie",
                    "product_version": "1.4.0",
                }),
            )
            .await;
            let answer = send_and_wait(1, "test.approval_cancel_race", json!({})).await;
            writer.shutdown().await.unwrap();
            answer
        };
        let (served, answer) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            client,
        );
        served.unwrap();
        answer
    });
    assert_eq!(reply["result"], json!({ "ok": true }), "{reply}");
}
