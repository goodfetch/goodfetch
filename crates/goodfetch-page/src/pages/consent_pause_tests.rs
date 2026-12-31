use goodfetch_protocol::audit::{Actor, CONSENT_WALL_ACCEPTED};
use goodfetch_protocol::connection::{ProductVersion, Surface};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::{TestEnv, runtime};
use serde_json::{Value, json};

use super::consent_pause::{ConsentPauseTarget, record_consent_pause_outcome};
use crate::cdp::carried::Carried;
use crate::cdp::driver::replay::{self, FRAME, Played};
use crate::consent::snapshot_consent_state;
use crate::consent_walls::ConsentAcceptedState;
use crate::live_run::{LiveRun, Served, played_page};
use crate::navigation_provenance::{
    ConsentOutcomeKind, ConsentVerification, NavigationKey, NonRunnerEvent, ProvenanceActor,
    ProvenanceSlot, RunnerInterventionWitness, parse_provenance_entries,
};
use crate::sync::AsyncMutex;

const WALL_DOMAIN: &str = "consent.test";
const WALL_URL: &str = "https://consent.test/wall";

fn cookie(name: &str, value: &str, domain: &str) -> Value {
    json!({
        "name": name,
        "value": value,
        "domain": domain,
        "path": "/",
        "expires": -1.0,
        "size": name.len() + value.len(),
        "httpOnly": false,
        "secure": false,
        "session": true,
        "priority": "Medium",
        "sourceScheme": "Secure",
        "sourcePort": 443,
    })
}

fn frame_tree_reply(loader_id: &str, url: &str) -> Value {
    json!({
        "frameTree": {
            "frame": {
                "id": FRAME,
                "loaderId": loader_id,
                "url": url,
                "domainAndRegistry": WALL_DOMAIN,
                "securityOrigin": "https://consent.test",
                "mimeType": "text/html",
                "secureContextType": "Secure",
                "crossOriginIsolatedContextType": "NotIsolated",
                "gatedAPIFeatures": [],
            }
        }
    })
}

#[derive(Clone)]
enum SnapshotBehavior {
    State {
        cookies: Vec<Value>,
        storage: Vec<(&'static str, &'static str)>,
    },
    Error,
    Timeout,
}

async fn drive_cdp<T>(
    played: &mut Played,
    engine: &mut Served,
    connection: &mut Served,
    behavior: &SnapshotBehavior,
    loader_id: &str,
    fut: impl std::future::Future<Output = T>,
) -> (T, usize) {
    tokio::pin!(fut);
    let mut cookie_reads = 0usize;
    loop {
        tokio::select! {
            biased;
            output = &mut fut => return (output, cookie_reads),
            cmd = played.command() => {
                match cmd["method"].as_str() {
                    Some("Storage.getCookies") => {
                        cookie_reads += 1;
                        match behavior {
                            SnapshotBehavior::State { cookies, .. } => {
                                played.send(&[replay::answer(&cmd, json!({ "cookies": cookies }))]).await;
                            }
                            SnapshotBehavior::Error => {
                                played.send(&[json!({
                                    "id": cmd["id"],
                                    "error": { "code": -32000, "message": "cookies unavailable" },
                                })]).await;
                            }
                            SnapshotBehavior::Timeout => {
                                played.send(&[replay::answer(&cmd, json!({ "cookies": [] }))]).await;
                            }
                        }
                    }
                    Some("Page.createIsolatedWorld") => {
                        played.send(&[replay::answer(&cmd, json!({ "executionContextId": 41 }))]).await;
                    }
                    Some("Runtime.callFunctionOn") => {
                        match behavior {
                            SnapshotBehavior::State { storage, .. } => {
                                let items: Vec<Value> = storage
                                    .iter()
                                    .map(|(k, v)| json!([k, v]))
                                    .collect();
                                played.send(&[replay::answer(&cmd, json!({
                                    "result": {
                                        "type": "object",
                                        "value": {
                                            "origin": "https://consent.test",
                                            "items": items,
                                        }
                                    }
                                }))]).await;
                            }
                            SnapshotBehavior::Error => {
                                played.send(&[json!({
                                    "id": cmd["id"],
                                    "error": { "code": -32000, "message": "storage unavailable" },
                                })]).await;
                            }
                            SnapshotBehavior::Timeout => {
                                // Leave unanswered so SNAPSHOT_TIMEOUT fires on the paused clock.
                            }
                        }
                    }
                    Some("Page.getFrameTree") => {
                        played.send(&[replay::answer(&cmd, frame_tree_reply(loader_id, WALL_URL))]).await;
                    }
                    other => panic!("unexpected CDP command during consent pause test: {other:?} ({cmd})"),
                }
            }
            () = &mut *engine => panic!("engine ended unexpectedly"),
            () = &mut *connection => panic!("CDP connection ended unexpectedly"),
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "unit test reads provenance.jsonl after the engine stops"
)]
fn read_provenance(env: &TestEnv, run_id: &RunId) -> Vec<Value> {
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION"))
        .expect("invariant: package version parses");
    let prov_path = goodfetch_engine::home::Home::new(env.home().to_owned())
        .runs(&version)
        .join(run_id.as_str())
        .join(goodfetch_protocol::home::RUN_TRACE_PROVENANCE);
    let text = std::fs::read_to_string(&prov_path)
        .unwrap_or_else(|err| panic!("provenance.jsonl missing at {}: {err}", prov_path.display()));
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn consent_audit_entries(live: &LiveRun) -> Vec<goodfetch_protocol::audit::ExportedAuditEntry> {
    live.run
        .engine
        .audit()
        .export()
        .expect("audit export succeeds")
        .into_iter()
        .filter(|entry| entry.entry.kind == CONSENT_WALL_ACCEPTED.name)
        .collect()
}

async fn capture_snapshot(
    driver: &crate::cdp::driver::PageDriver,
    played: &mut Played,
    engine: &mut Served,
    connection: &mut Served,
    behavior: &SnapshotBehavior,
    loader_id: &str,
) -> Option<Carried> {
    let (snap, _) = drive_cdp(
        played,
        engine,
        connection,
        behavior,
        loader_id,
        snapshot_consent_state(driver),
    )
    .await;
    snap
}

#[test]
fn consent_pause_confirmed_accepted_records_diff_person_provenance_and_single_audit() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (live, mut engine) = LiveRun::start(&env).await;
        let run_id = live.run.identity.id().clone();
        let (driver, mut played, mut connection) = played_page();
        let accepted_consent = AsyncMutex::new(ConsentAcceptedState::default());
        let page_id = PageId("page-confirm".to_owned());
        let session_id = SessionId("session-confirm".to_owned());

        let before_state = SnapshotBehavior::State {
            cookies: vec![cookie("session_login", "keep_login", WALL_DOMAIN)],
            storage: vec![("auth_token", "keep_token")],
        };
        let after_state = SnapshotBehavior::State {
            cookies: vec![
                cookie("session_login", "keep_login", WALL_DOMAIN),
                cookie("consent_choice", "accepted_all", WALL_DOMAIN),
            ],
            storage: vec![("auth_token", "keep_token"), ("consent_pref", "all")],
        };

        let before = capture_snapshot(
            &driver,
            &mut played,
            &mut engine,
            &mut connection,
            &before_state,
            "loader-confirmed",
        )
        .await;
        assert!(before.is_some());

        let target = ConsentPauseTarget {
            page_id: &page_id,
            session_id: &session_id,
            run: &live.run,
            driver: &driver,
            accepted_consent: &accepted_consent,
            domain: WALL_DOMAIN,
            loader_id: Some("loader-confirmed"),
            person: Some("alice"),
            surface: Some(Surface::Cli),
        };
        let (state_changed, cookie_reads) = drive_cdp(
            &mut played,
            &mut engine,
            &mut connection,
            &after_state,
            "loader-confirmed",
            record_consent_pause_outcome(&target, before.as_ref()),
        )
        .await;
        assert!(state_changed);
        assert_eq!(cookie_reads, 1);

        // Confirmed acceptance records only the consent diff and marks domain verified.
        let state = accepted_consent.lock().await;
        assert!(!state.is_empty());
        assert!(state.is_verified(WALL_DOMAIN));
        assert!(!state.has_unconfirmed_scope());
        let (_, recorded_items) = state.iter().next().expect("recorded domain items");
        assert!(recorded_items.cookies.contains(&(
            WALL_DOMAIN.to_owned(),
            "/".to_owned(),
            "consent_choice".to_owned(),
        )));
        assert!(
            !recorded_items
                .cookies
                .iter()
                .any(|(_, _, n)| n == "session_login")
        );
        assert!(
            recorded_items
                .storage
                .contains(&("https://consent.test".to_owned(), "consent_pref".to_owned()))
        );
        assert!(
            !recorded_items
                .storage
                .iter()
                .any(|(_, k)| k == "auth_token")
        );
        drop(state);

        // NavigationProvenance records a non-runner Person event without granting C4 runner credit.
        let nav_key = NavigationKey::new(page_id.clone(), "loader-confirmed");
        let nav_snap = live.run.navigation_provenance.snapshot();
        let nav = &nav_snap[&nav_key];
        assert!(!nav.consent_acted());
        assert_eq!(nav.total_c4_entries(), 0);
        assert_eq!(
            nav.non_runner_events,
            vec![NonRunnerEvent {
                actor: ProvenanceActor::Person,
                kind: "accepted_by_person".to_owned(),
                detail: Some(WALL_DOMAIN.to_owned()),
            }]
        );

        // Audit log has exactly one CONSENT_WALL_ACCEPTED entry naming the actual person.
        let audits = consent_audit_entries(&live);
        assert_eq!(audits.len(), 1, "expected 1 audit entry: {audits:?}");
        let audit = &audits[0].entry;
        assert_eq!(
            audit.actor,
            Actor::Person {
                name: "alice".to_owned()
            }
        );
        assert_eq!(audit.surface, Some(Surface::Cli));
        assert_eq!(audit.details["domain"], json!(WALL_DOMAIN));
        assert_eq!(audit.details["session_id"], json!(session_id.0));
        assert_eq!(audit.details["by"], json!("person"));
        assert_eq!(audit.details["verification"], json!("confirmed"));
        assert_eq!(audit.details["person"], json!("alice"));
        assert_eq!(audit.details["url"], json!(WALL_URL));

        // Also verify omitted `person` leaves `person` out of Provenance and Audit details.
        let anon_target = ConsentPauseTarget {
            page_id: &page_id,
            session_id: &session_id,
            run: &live.run,
            driver: &driver,
            accepted_consent: &accepted_consent,
            domain: WALL_DOMAIN,
            loader_id: Some("loader-confirmed-anon"),
            person: None,
            surface: None,
        };
        drive_cdp(
            &mut played,
            &mut engine,
            &mut connection,
            &after_state,
            "loader-confirmed-anon",
            record_consent_pause_outcome(&anon_target, before.as_ref()),
        )
        .await;
        let audits_after = consent_audit_entries(&live);
        assert_eq!(audits_after.len(), 2);
        assert_eq!(audits_after[1].entry.actor, Actor::Engine);
        assert!(audits_after[1].entry.details.get("person").is_none());

        drop(live);
        drop((driver, played));
        tokio::join!(engine, connection);

        let prov = read_provenance(&env, &run_id);
        let consent_entries: Vec<&Value> = prov
            .iter()
            .filter(|e| e.get("action") == Some(&json!("consent")))
            .collect();
        assert_eq!(consent_entries.len(), 2, "provenance: {prov:?}");
        assert_eq!(consent_entries[0]["actor"], json!("person"));
        assert_eq!(consent_entries[0]["person"], json!("alice"));
        assert_eq!(consent_entries[0]["answer"], json!("accepted_by_person"));
        assert_eq!(consent_entries[0]["verification"], json!("verified"));
        assert_eq!(consent_entries[0]["site_response"], json!("confirmed"));
        assert_eq!(consent_entries[0]["domain"], json!(WALL_DOMAIN));
        assert_eq!(consent_entries[0]["url"], json!(WALL_URL));
        assert_eq!(consent_entries[0]["loader_id"], json!("loader-confirmed"));
        assert!(consent_entries[1].get("person").is_none());
    });
}

#[test]
fn consent_pause_ended_no_change_records_no_acceptance_no_audit_and_no_identity_change() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (live, mut engine) = LiveRun::start(&env).await;
        let run_id = live.run.identity.id().clone();
        let (driver, mut played, mut connection) = played_page();
        let accepted_consent = AsyncMutex::new(ConsentAcceptedState::default());
        let page_id = PageId("page-no-change".to_owned());
        let session_id = SessionId("session-no-change".to_owned());

        let unchanged_state = SnapshotBehavior::State {
            cookies: vec![cookie("session_login", "keep_login", WALL_DOMAIN)],
            storage: vec![("auth_token", "keep_token")],
        };
        let before = capture_snapshot(
            &driver,
            &mut played,
            &mut engine,
            &mut connection,
            &unchanged_state,
            "loader-no-change",
        )
        .await;
        assert!(before.is_some());

        let target = ConsentPauseTarget {
            page_id: &page_id,
            session_id: &session_id,
            run: &live.run,
            driver: &driver,
            accepted_consent: &accepted_consent,
            domain: WALL_DOMAIN,
            loader_id: Some("loader-no-change"),
            person: Some("alice"),
            surface: Some(Surface::Cli),
        };
        let (state_changed, _) = drive_cdp(
            &mut played,
            &mut engine,
            &mut connection,
            &unchanged_state,
            "loader-no-change",
            record_consent_pause_outcome(&target, before.as_ref()),
        )
        .await;
        assert!(
            !state_changed,
            "EndedNoChange must not trigger persist_recorded_source"
        );

        // Neither `record` nor `mark_scope_unconfirmed` was called: no persistent consent,
        // no Saved identity change, and no spurious unconfirmed-scope block.
        let state = accepted_consent.lock().await;
        assert!(state.is_empty());
        assert!(!state.is_verified(WALL_DOMAIN));
        assert!(!state.has_unconfirmed_scope());
        assert!(state.verified_domains().is_empty());
        assert!(state.unconfirmed_domains().is_empty());
        drop(state);

        // Zero CONSENT_WALL_ACCEPTED Audit entries when nothing changed on the site.
        let audits = consent_audit_entries(&live);
        assert!(
            audits.is_empty(),
            "EndedNoChange must emit ZERO CONSENT_WALL_ACCEPTED audit entries: {audits:?}"
        );

        let nav_key = NavigationKey::new(page_id.clone(), "loader-no-change");
        let nav_snap = live.run.navigation_provenance.snapshot();
        let nav = &nav_snap[&nav_key];
        assert!(!nav.consent_acted());
        assert_eq!(
            nav.non_runner_events,
            vec![NonRunnerEvent {
                actor: ProvenanceActor::Person,
                kind: "pause_ended_no_change".to_owned(),
                detail: Some(WALL_DOMAIN.to_owned()),
            }]
        );

        drop(live);
        drop((driver, played));
        tokio::join!(engine, connection);

        let prov = read_provenance(&env, &run_id);
        let parsed = parse_provenance_entries(&prov);
        assert_eq!(parsed.total_c4_entries, 0);
        assert_eq!(parsed.total_non_runner_entries, 1);
        let consent = prov
            .iter()
            .find(|e| e.get("action") == Some(&json!("consent")))
            .expect("consent provenance entry present");
        assert_eq!(consent["actor"], json!("person"));
        assert_eq!(consent["person"], json!("alice"));
        assert_eq!(consent["answer"], json!("pause_ended_no_change"));
        assert_eq!(consent["verification"], json!("unverified"));
        assert_eq!(consent["site_response"], json!("none_observed"));
        assert_eq!(consent["domain"], json!(WALL_DOMAIN));
        assert_eq!(consent["url"], json!(WALL_URL));
        assert_eq!(consent["loader_id"], json!("loader-no-change"));
    });
}

fn assert_consent_pause_ended_unknown(
    case_name: &str,
    has_before: bool,
    post_behavior: &SnapshotBehavior,
) {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (live, mut engine) = LiveRun::start(&env).await;
        let run_id = live.run.identity.id().clone();
        let (driver, mut played, mut connection) = played_page();
        let accepted_consent = AsyncMutex::new(ConsentAcceptedState::default());
        let page_id = PageId(format!("page-{case_name}"));
        let session_id = SessionId(format!("session-{case_name}"));
        let loader = format!("loader-{case_name}");

        let before = if has_before {
            let pre_state = SnapshotBehavior::State {
                cookies: vec![cookie("session_login", "keep_login", WALL_DOMAIN)],
                storage: vec![("auth_token", "keep_token")],
            };
            capture_snapshot(
                &driver,
                &mut played,
                &mut engine,
                &mut connection,
                &pre_state,
                &loader,
            )
            .await
        } else {
            None
        };

        let target = ConsentPauseTarget {
            page_id: &page_id,
            session_id: &session_id,
            run: &live.run,
            driver: &driver,
            accepted_consent: &accepted_consent,
            domain: WALL_DOMAIN,
            loader_id: Some(&loader),
            person: Some("bob"),
            surface: Some(Surface::Cli),
        };
        let (state_changed, cookie_reads) = drive_cdp(
            &mut played,
            &mut engine,
            &mut connection,
            post_behavior,
            &loader,
            record_consent_pause_outcome(&target, before.as_ref()),
        )
        .await;
        assert!(
            state_changed,
            "{case_name}: EndedUnknown marks scope unconfirmed and requires persisting source"
        );
        if !has_before {
            assert_eq!(
                cookie_reads, 0,
                "{case_name}: missing pre-snapshot skips redundant post-snapshot read"
            );
        }

        // Retains #4748/#4785 fail-closed save checks without inventing an acceptance.
        let state = accepted_consent.lock().await;
        assert!(state.is_empty(), "{case_name}: no fabricated consent items");
        assert!(!state.is_verified(WALL_DOMAIN), "{case_name}: not verified");
        assert!(
            state.has_unconfirmed_scope(),
            "{case_name}: unknown outcome must mark scope unconfirmed"
        );
        assert!(state.unconfirmed_domains().contains(WALL_DOMAIN));
        drop(state);

        let audits = consent_audit_entries(&live);
        assert!(
            audits.is_empty(),
            "{case_name}: EndedUnknown must emit ZERO CONSENT_WALL_ACCEPTED audit entries: {audits:?}"
        );

        let nav_key = NavigationKey::new(page_id.clone(), loader.clone());
        let nav_snap = live.run.navigation_provenance.snapshot();
        let nav = &nav_snap[&nav_key];
        assert!(!nav.consent_acted());
        assert_eq!(
            nav.non_runner_events,
            vec![NonRunnerEvent {
                actor: ProvenanceActor::Person,
                kind: "pause_ended_unknown".to_owned(),
                detail: Some(WALL_DOMAIN.to_owned()),
            }]
        );

        drop(live);
        drop((driver, played));
        tokio::join!(engine, connection);

        let prov = read_provenance(&env, &run_id);
        let consent = prov
            .iter()
            .find(|e| e.get("action") == Some(&json!("consent")))
            .expect("consent provenance entry present");
        assert_eq!(consent["actor"], json!("person"), "{case_name}");
        assert_eq!(consent["person"], json!("bob"), "{case_name}");
        assert_eq!(
            consent["answer"],
            json!("pause_ended_unknown"),
            "{case_name}"
        );
        assert_eq!(consent["verification"], json!("unknown"), "{case_name}");
        assert_eq!(consent["site_response"], json!("unknown"), "{case_name}");
        assert_eq!(consent["domain"], json!(WALL_DOMAIN), "{case_name}");
    });
}

#[test]
fn consent_pause_ended_unknown_when_both_snapshots_unavailable_keeps_fail_closed_save_check() {
    assert_consent_pause_ended_unknown(
        "both_snapshots_unavailable",
        false,
        &SnapshotBehavior::Error,
    );
}

#[test]
fn consent_pause_ended_unknown_when_post_snapshot_errors_keeps_fail_closed_save_check() {
    assert_consent_pause_ended_unknown("post_snapshot_error", true, &SnapshotBehavior::Error);
}

#[test]
fn consent_pause_ended_unknown_when_post_snapshot_times_out_keeps_fail_closed_save_check() {
    assert_consent_pause_ended_unknown("post_snapshot_timeout", true, &SnapshotBehavior::Timeout);
}

#[test]
fn consent_pause_outcomes_stay_distinct_from_runner_accepted_and_failed_outcomes() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (live, mut engine) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let accepted_consent = AsyncMutex::new(ConsentAcceptedState::default());
        let page_id = PageId("page-contrast".to_owned());
        let session_id = SessionId("session-contrast".to_owned());

        // 1. Runner `Accepted` with independent VendorStateChange witness proves visitor choice.
        let nav_accepted = NavigationKey::new(page_id.clone(), "loader-runner-accepted");
        live.run.navigation_provenance.record_witness(
            &nav_accepted,
            RunnerInterventionWitness::VendorStateChange {
                frame_id: FRAME.to_owned(),
                detail: "storage_diff:consent.test".to_owned(),
            },
        );
        let runner_accepted = live.run.navigation_provenance.record_consent_outcome(
            &nav_accepted,
            FRAME.to_owned(),
            WALL_URL.to_owned(),
            ConsentOutcomeKind::Accepted,
            "Onetrust".to_owned(),
            ConsentVerification::Verified,
        );
        assert_eq!(runner_accepted.slot, Some(ProvenanceSlot::ConsentExtra));
        assert!(runner_accepted.witnessed_intervention);
        assert!(runner_accepted.proves_visitor_choice);

        // 2. Runner `Failed` with delivered input proves NO visitor choice.
        let nav_failed = NavigationKey::new(page_id.clone(), "loader-runner-failed");
        assert!(
            live.run
                .navigation_provenance
                .claim_ordinary(&nav_failed)
                .is_some()
        );
        live.run.navigation_provenance.record_witness(
            &nav_failed,
            RunnerInterventionWitness::DeliveredInput {
                frame_id: FRAME.to_owned(),
            },
        );
        let runner_failed = live.run.navigation_provenance.record_consent_outcome(
            &nav_failed,
            FRAME.to_owned(),
            WALL_URL.to_owned(),
            ConsentOutcomeKind::Failed,
            "Onetrust".to_owned(),
            ConsentVerification::Unverified,
        );
        assert!(!runner_failed.proves_visitor_choice);
        let flushed_failed = live
            .run
            .navigation_provenance
            .flush_pending_failed_for_frame(&nav_failed, FRAME)
            .expect("witnessed runner failure flushes");
        assert_eq!(
            flushed_failed.failed.verification,
            ConsentVerification::Unverified
        );
        assert_eq!(
            flushed_failed.ordered_outcomes[0].outcome,
            ConsentOutcomeKind::Failed
        );
        assert!(!flushed_failed.ordered_outcomes[0].proves_visitor_choice);

        // 3. Person pause ended without change on a third navigation records neither runner
        //    intervention nor site acceptance nor audit entry.
        let unchanged = SnapshotBehavior::State {
            cookies: vec![cookie("session_login", "keep_login", WALL_DOMAIN)],
            storage: vec![],
        };
        let before = capture_snapshot(
            &driver,
            &mut played,
            &mut engine,
            &mut connection,
            &unchanged,
            "loader-person-no-change",
        )
        .await;
        let target = ConsentPauseTarget {
            page_id: &page_id,
            session_id: &session_id,
            run: &live.run,
            driver: &driver,
            accepted_consent: &accepted_consent,
            domain: WALL_DOMAIN,
            loader_id: Some("loader-person-no-change"),
            person: Some("carol"),
            surface: Some(Surface::Cli),
        };
        drive_cdp(
            &mut played,
            &mut engine,
            &mut connection,
            &unchanged,
            "loader-person-no-change",
            record_consent_pause_outcome(&target, before.as_ref()),
        )
        .await;

        let snap = live.run.navigation_provenance.snapshot();
        assert!(snap[&nav_accepted].consent_acted());
        assert_eq!(
            snap[&nav_accepted].outcomes[0].actor,
            ProvenanceActor::Runner
        );
        assert!(snap[&nav_accepted].outcomes[0].proves_visitor_choice);

        assert!(snap[&nav_failed].consent_acted());
        assert_eq!(snap[&nav_failed].outcomes[0].actor, ProvenanceActor::Runner);
        assert!(!snap[&nav_failed].outcomes[0].proves_visitor_choice);

        let nav_person = NavigationKey::new(page_id.clone(), "loader-person-no-change");
        assert!(!snap[&nav_person].consent_acted());
        assert_eq!(snap[&nav_person].outcomes, []);
        assert_eq!(
            snap[&nav_person].non_runner_events,
            vec![NonRunnerEvent {
                actor: ProvenanceActor::Person,
                kind: "pause_ended_no_change".to_owned(),
                detail: Some(WALL_DOMAIN.to_owned()),
            }]
        );
        assert_eq!(consent_audit_entries(&live), []);

        drop(live);
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}
