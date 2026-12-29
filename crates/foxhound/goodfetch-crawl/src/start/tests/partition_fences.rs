//! Cancel-safety tests for live Partition domain-handoff fence transitions
//! (#5204): dropping any caller future after dispatch leaves SQLite
//! `partition_domain_state` sentinels, `Invariants` fences, `UnwrittenVisits`
//! evictions, `PartitionHandoffs`, and `Admission` mutually consistent.

use std::collections::BTreeMap;
use std::future::Future;

use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::{Channel, Composition, Engine, Identity};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_protocol::home::RUN_FILE;
use goodfetch_protocol::run::{RUN_BUSY, RunId};
use goodfetch_test_support::TestEnv;
use rusqlite::Connection;
use serde_json::json;

use super::{Client, Reply, answer_all, crawl_on, dependencies, seeds, tiers};
use crate::partition::{DomainHandoffSnapshot, TransferredCrawlRequest, read_fenced_domains};
use crate::{CrawlRuntime, contribution_with};

fn engine_with_runtime(runtime: &CrawlRuntime) -> Engine {
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(crate::url_of))
        .with(contribution_with(runtime));
    Engine::new(identity, &composition).unwrap()
}

fn forwarded_request(url: &str) -> TransferredCrawlRequest {
    TransferredCrawlRequest {
        url: url.to_owned(),
        label: "page".to_owned(),
        payload: None,
        method: HttpMethod::get(),
        headers: BTreeMap::new(),
        secret_headers: BTreeMap::new(),
        body: None,
        key: None,
        priority: 0,
        forefront: false,
        depth: 0,
        is_seed: false,
        attempts: 0,
        retried_from: 0,
    }
}

/// Polls `future` exactly once (so it dispatches its first `.await` — either
/// the SQLite write before #5204 or the actor mailbox send after #5204) and
/// then drops it without polling again.
async fn poll_once_and_drop<F: Future>(future: F) {
    let mut future = std::pin::pin!(future);
    tokio::select! {
        biased;
        _ = &mut future => {}
        () = std::future::ready(()) => {}
    }
}

async fn start_keep_alive(client: &mut Client, run_id: &str) {
    let reply = client
        .call(
            "crawl.start",
            json!({
                "run_id": run_id,
                "seeds": seeds(1),
                "settings": { "crawl": { "keep_alive": true, "scope": { "strategy": "all" } } },
                "labels": { "page": {} },
            }),
            &mut |_| Reply::Silent,
        )
        .await;
    assert!(reply.get("error").is_none(), "crawl.start failed: {reply}");
    let outcomes = client
        .call("run.outcomes", json!({ "run_id": run_id }), &mut answer_all)
        .await;
    assert_eq!(
        outcomes["result"]["outcomes"][0]["kind"], "succeeded",
        "{outcomes}"
    );
}

fn sqlite_fences(run_file: &std::path::Path) -> (Vec<String>, Vec<String>) {
    let conn = Connection::open(run_file).unwrap();
    read_fenced_domains(&conn).unwrap()
}

fn sqlite_pending_count(run_file: &std::path::Path, domain_key: &str) -> i64 {
    let conn = Connection::open(run_file).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM work_items WHERE domain_key = ?1 AND status = 'pending'",
        [domain_key],
        |row| row.get(0),
    )
    .unwrap()
}

/// Dropping `IncomingHold::commit` immediately (even before polling once) still
/// fences all three stores atomically inside the delivery actor.
#[test]
fn dropped_incoming_hold_commit_fences_sqlite_and_actor_atomically() {
    let env = TestEnv::new();
    let runtime = CrawlRuntime::new(tiers(), goodfetch_sink::Sinks::new());
    let engine = engine_with_runtime(&runtime);
    let run_id = RunId::parse("fence-hold-drop").unwrap();

    crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            start_keep_alive(client, run_id.as_str()).await;
            let run_file = runtime.live_folder(&run_id).await.unwrap().join(RUN_FILE);

            let hold = runtime
                .reserve_incoming_hold(&run_id)
                .await
                .unwrap()
                .expect("partition is live");
            drop(hold.commit(vec!["held-drop.test".to_owned()]));

            // Actor barrier guarantees HoldIncoming ran to completion.
            let _ = runtime.seal_and_list_domains(&run_id).await.unwrap();

            let (held_domains, draining) = sqlite_fences(&run_file);
            assert_eq!(held_domains, vec!["held-drop.test".to_owned()]);
            assert_eq!(draining, Vec::<String>::new());

            let err = runtime
                .admit_forwarded(&run_id, vec![forwarded_request("https://held-drop.test/a")])
                .await
                .expect_err("held_incoming domain must refuse forwarded work");
            assert_eq!(err.code(), RUN_BUSY.name);

            runtime
                .unfence_domains(&run_id, vec!["held-drop.test".to_owned()])
                .await
                .unwrap();
            client
                .call(
                    "run.finish",
                    json!({ "run_id": run_id.as_str() }),
                    &mut answer_all,
                )
                .await;
        },
    );
}

/// Dropping `unfence_domains` or `activate_domain` after dispatch must leave
/// SQLite sentinels, `Invariants`, `PartitionHandoffs`, and `Admission`
/// mutually consistent (never clearing SQLite while leaving the actor fenced).
#[test]
fn dropped_unfence_and_activate_stay_consistent_across_sqlite_and_actor() {
    let env = TestEnv::new();
    let runtime = CrawlRuntime::new(tiers(), goodfetch_sink::Sinks::new());
    let engine = engine_with_runtime(&runtime);
    let run_id = RunId::parse("fence-unfence-activate-drop").unwrap();

    crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            start_keep_alive(client, run_id.as_str()).await;
            let run_file = runtime.live_folder(&run_id).await.unwrap().join(RUN_FILE);

            // Prepare `unfence.test` as held_incoming and `activate.test` with
            // both held_incoming and stale draining_out sentinels.
            runtime
                .hold_incoming_domains(
                    &run_id,
                    vec!["unfence.test".to_owned(), "activate.test".to_owned()],
                )
                .await
                .unwrap();
            runtime
                .mark_draining_out_durable(&run_id, "activate.test".to_owned())
                .await
                .unwrap();

            // Drop both futures after their first poll.
            poll_once_and_drop(runtime.unfence_domains(&run_id, vec!["unfence.test".to_owned()]))
                .await;
            poll_once_and_drop(runtime.activate_domain(&run_id, "activate.test".to_owned())).await;

            // Synchronize actor & SQLite writer.
            let _ = runtime.seal_and_list_domains(&run_id).await.unwrap();

            let (held, draining) = sqlite_fences(&run_file);
            assert!(
                !held.contains(&"unfence.test".to_owned()),
                "SQLite held_incoming should be cleared for unfence.test: {held:?}"
            );
            assert!(
                !held.contains(&"activate.test".to_owned())
                    && !draining.contains(&"activate.test".to_owned()),
                "SQLite sentinels should be cleared for activate.test: held={held:?}, draining={draining:?}"
            );

            // Live actor must agree with SQLite (no split-brain RUN_BUSY).
            let admitted_unfence = runtime
                .admit_forwarded(&run_id, vec![forwarded_request("https://unfence.test/p1")])
                .await
                .expect("actor must not stay fenced after dropped unfence_domains");
            assert_eq!(admitted_unfence, 1);

            let admitted_activate = runtime
                .admit_forwarded(&run_id, vec![forwarded_request("https://activate.test/p1")])
                .await
                .expect("actor must not stay fenced after dropped activate_domain");
            assert_eq!(admitted_activate, 1);

            client
                .call(
                    "run.finish",
                    json!({ "run_id": run_id.as_str() }),
                    &mut answer_all,
                )
                .await;
        },
    );
}

/// Dropping `mark_draining_out_durable`, `clear_draining_out_domain`, or
/// `rollback_drained_domains` after dispatch keeps SQLite and actor fences
/// mutually consistent.
#[test]
fn dropped_draining_out_transitions_stay_consistent_across_sqlite_and_actor() {
    let env = TestEnv::new();
    let runtime = CrawlRuntime::new(tiers(), goodfetch_sink::Sinks::new());
    let engine = engine_with_runtime(&runtime);
    let run_id = RunId::parse("fence-draining-drop").unwrap();

    crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            start_keep_alive(client, run_id.as_str()).await;
            let run_file = runtime.live_folder(&run_id).await.unwrap().join(RUN_FILE);

            // 1. Dropped `mark_draining_out_durable`: both SQLite AND actor must fence.
            poll_once_and_drop(runtime.mark_draining_out_durable(&run_id, "mark.test".to_owned()))
                .await;
            let _ = runtime.seal_and_list_domains(&run_id).await.unwrap();
            let (_, draining) = sqlite_fences(&run_file);
            assert!(draining.contains(&"mark.test".to_owned()));
            let err = runtime
                .admit_forwarded(&run_id, vec![forwarded_request("https://mark.test/p1")])
                .await
                .expect_err("actor must fence mark.test atomically with SQLite sentinel");
            assert_eq!(err.code(), RUN_BUSY.name);

            // 2. Dropped `clear_draining_out_domain` with preserve_held_incoming=false:
            //    both SQLite AND actor must unfence.
            poll_once_and_drop(runtime.clear_draining_out_domain(
                &run_id,
                "mark.test".to_owned(),
                false,
            ))
            .await;
            let _ = runtime.seal_and_list_domains(&run_id).await.unwrap();
            let (_, draining) = sqlite_fences(&run_file);
            assert!(!draining.contains(&"mark.test".to_owned()));
            let admitted = runtime
                .admit_forwarded(&run_id, vec![forwarded_request("https://mark.test/p1")])
                .await
                .expect(
                    "actor must lift draining_out atomically on dropped clear_draining_out_domain",
                );
            assert_eq!(admitted, 1);

            // 3. Dropped `clear_draining_out_domain` with preserve_held_incoming=true:
            //    draining_out clears while held_incoming stays intact across all stores.
            runtime
                .hold_incoming_domains(&run_id, vec!["keep-held.test".to_owned()])
                .await
                .unwrap();
            runtime
                .mark_draining_out_durable(&run_id, "keep-held.test".to_owned())
                .await
                .unwrap();
            poll_once_and_drop(runtime.clear_draining_out_domain(
                &run_id,
                "keep-held.test".to_owned(),
                true,
            ))
            .await;
            let _ = runtime.seal_and_list_domains(&run_id).await.unwrap();
            let (held, draining) = sqlite_fences(&run_file);
            assert!(held.contains(&"keep-held.test".to_owned()));
            assert!(!draining.contains(&"keep-held.test".to_owned()));
            let err = runtime
                .admit_forwarded(
                    &run_id,
                    vec![forwarded_request("https://keep-held.test/p1")],
                )
                .await
                .expect_err("held_incoming must stay active when preserve_held_incoming=true");
            assert_eq!(err.code(), RUN_BUSY.name);

            // 4. Dropped `rollback_drained_domains`: both SQLite AND actor unfence.
            runtime
                .mark_draining_out_durable(&run_id, "rollback.test".to_owned())
                .await
                .unwrap();
            poll_once_and_drop(
                runtime.rollback_drained_domains(&run_id, vec!["rollback.test".to_owned()]),
            )
            .await;
            let _ = runtime.seal_and_list_domains(&run_id).await.unwrap();
            let (_, draining) = sqlite_fences(&run_file);
            assert!(!draining.contains(&"rollback.test".to_owned()));
            let admitted = runtime
                .admit_forwarded(&run_id, vec![forwarded_request("https://rollback.test/p1")])
                .await
                .expect(
                    "actor must lift draining_out atomically on dropped rollback_drained_domains",
                );
            assert_eq!(admitted, 1);

            runtime
                .unfence_domains(&run_id, vec!["keep-held.test".to_owned()])
                .await
                .unwrap();
            client
                .call(
                    "run.finish",
                    json!({ "run_id": run_id.as_str() }),
                    &mut answer_all,
                )
                .await;
        },
    );
}

/// Dropping `commit_drained_domain` and `commit_drained_domain_preserving_held`
/// after dispatch atomically deletes SQLite rows, evicts `UnwrittenVisits`,
/// lifts `draining_out`, and (only for `preserving_held`) keeps newer-epoch
/// `held_incoming` intact across SQLite, `Invariants`, `PartitionHandoffs`, and
/// `Admission`.
#[test]
fn dropped_commit_drained_and_preserving_held_evict_visits_and_keep_state_consistent() {
    let env = TestEnv::new();
    let runtime = CrawlRuntime::new(tiers(), goodfetch_sink::Sinks::new());
    let engine = engine_with_runtime(&runtime);
    let run_id = RunId::parse("fence-commit-drop").unwrap();

    crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            start_keep_alive(client, run_id.as_str()).await;
            let run_file = runtime.live_folder(&run_id).await.unwrap().join(RUN_FILE);

            // Install pending work items on `commit.test` and `preserve.test`
            // (both held_incoming so nothing leases before drain), then drain
            // and mark draining_out durable.
            let setup_domains = ["commit.test", "preserve.test"];
            for domain in setup_domains {
                let installed = runtime
                    .install_domain_handoff(
                        &run_id,
                        DomainHandoffSnapshot {
                            domain_key: domain.to_owned(),
                            pending: vec![forwarded_request(&format!("https://{domain}/p1"))],
                            seen_fingerprints: Vec::new(),
                            domain_state: BTreeMap::new(),
                            useful_identities: Vec::new(),
                            scope_seeds: Vec::new(),
                        },
                    )
                    .await
                    .unwrap();
                assert_eq!(installed, 1);
                let _ = runtime
                    .fence_and_drain_domains(&run_id, vec![domain.to_owned()])
                    .await
                    .unwrap();
                runtime
                    .mark_draining_out_durable(&run_id, domain.to_owned())
                    .await
                    .unwrap();
            }

            // 1. Drop `commit_drained_domain` after first poll.
            poll_once_and_drop(runtime.commit_drained_domain(&run_id, "commit.test".to_owned()))
                .await;
            let _ = runtime.seal_and_list_domains(&run_id).await.unwrap();

            let (held, draining) = sqlite_fences(&run_file);
            assert!(!held.contains(&"commit.test".to_owned()));
            assert!(!draining.contains(&"commit.test".to_owned()));
            assert_eq!(sqlite_pending_count(&run_file, "commit.test"), 0);

            // Re-admitting the previously-drained URL must NOT return RUN_BUSY
            // and must NOT be dropped by stale UnwrittenVisits!
            let admitted = runtime
                .admit_forwarded(&run_id, vec![forwarded_request("https://commit.test/p1")])
                .await
                .expect("commit.test must be unfenced after dropped commit_drained_domain");
            assert_eq!(admitted, 1);
            // Seal and verify the URL was actually re-added (not dropped by stale UnwrittenVisits).
            let _ = runtime.seal_and_list_domains(&run_id).await.unwrap();
            let conn = Connection::open(&run_file).unwrap();
            let total_rows: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM work_items WHERE domain_key = 'commit.test'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                total_rows, 1,
                "stale UnwrittenVisits must be evicted atomically so re-admitted URL creates a work item"
            );

            // 2. Drop `commit_drained_domain_preserving_held` after first poll.
            poll_once_and_drop(
                runtime.commit_drained_domain_preserving_held(&run_id, "preserve.test".to_owned()),
            )
            .await;
            let _ = runtime.seal_and_list_domains(&run_id).await.unwrap();

            let (held, draining) = sqlite_fences(&run_file);
            assert!(
                held.contains(&"preserve.test".to_owned()),
                "SQLite held_incoming sentinel must survive commit_drained_domain_preserving_held"
            );
            assert!(
                !draining.contains(&"preserve.test".to_owned()),
                "SQLite draining_out sentinel must be removed"
            );
            assert_eq!(sqlite_pending_count(&run_file, "preserve.test"), 0);

            // Actor must STILL refuse forwarded work because newer-epoch held_incoming is preserved.
            let err = runtime
                .admit_forwarded(&run_id, vec![forwarded_request("https://preserve.test/p1")])
                .await
                .expect_err(
                    "held_incoming must stay active after commit_drained_domain_preserving_held",
                );
            assert_eq!(err.code(), RUN_BUSY.name);

            // Once activated, re-admitting the evicted URL must succeed cleanly.
            runtime
                .activate_domain(&run_id, "preserve.test".to_owned())
                .await
                .unwrap();
            let admitted = runtime
                .admit_forwarded(&run_id, vec![forwarded_request("https://preserve.test/p1")])
                .await
                .expect("preserve.test must accept work after activate_domain");
            assert_eq!(admitted, 1);
            let _ = runtime.seal_and_list_domains(&run_id).await.unwrap();
            let preserve_rows: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM work_items WHERE domain_key = 'preserve.test'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                preserve_rows, 1,
                "UnwrittenVisits must have been evicted during dropped commit_drained_domain_preserving_held"
            );

            client
                .call(
                    "run.finish",
                    json!({ "run_id": run_id.as_str() }),
                    &mut answer_all,
                )
                .await;
        },
    );
}
