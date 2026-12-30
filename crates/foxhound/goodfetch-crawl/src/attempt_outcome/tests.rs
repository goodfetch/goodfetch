//! An attempt's outcome on a real run file, its page's lesson taught at
//! the end of its batch (#2169): learning fails alone, a failed attempt
//! keeps what it learned, and one page's failing outcome rolls back alone
//! in its group. Its crash model is the lease's (`lease::tests::model`),
//! whose commits are outcomes.
#![expect(
    clippy::disallowed_methods,
    reason = "tests read the test Clock (ADR 0059); its SQL statements are its own, on no Shared path (ADR 0140)"
)]

use goodfetch_protocol::point_in_time;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::mask::Masks;
use goodfetch_engine::run_state::{Durability, RunState, RunStateOptions, RunStateTables, Syncing};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_fetch_tier::{HttpFrom, TierChoice};
use goodfetch_protocol::foxhound::crawl::{RequestSeed, Seed};
use goodfetch_protocol::foxhound::dataset::{DatasetDeclaration, RecordData};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_test_support::TestEnv;
use rusqlite::Connection;
use serde_json::json;

use super::{Ended, Ending, Outcome, Written};
use crate::invariants::fixture;
use crate::lease::{Leases, WorkItemLease};
use crate::run_state::teacher::Teacher;
use crate::staging::Staging;
use crate::work_items::{self, Failure, Leased, Unsuccessful};

/// Two pages' work items leased in a run file under `env`, with their
/// leases, which stage in `staging`, and the Frontier's invariants their
/// lessons are noted with, which the end of each batch teaches;
/// `without_lessons`, the table of the pages the Frontier learned from is
/// gone, so no page can teach it.
struct Pages {
    state: RunState,
    owner: TaskOwner,
    staging: Staging,
    leased: Vec<(Leased, WorkItemLease)>,
    lessons: Arc<goodfetch_frontier::Invariants>,
}

/// Every table a crawl's outcome writes in.
fn tables() -> Vec<RunStateTables> {
    vec![
        work_items::TABLES,
        crate::labels::TABLES,
        crate::tier_choice::TABLES,
        goodfetch_dataset::TABLES,
        goodfetch_frontier::VISITED_TABLES,
        goodfetch_frontier::SCOPE_TABLES,
        goodfetch_frontier::BOUNDS_TABLES,
        goodfetch_frontier::payload::TABLES,
        crate::invariants::fixture::PAGE_DECLARED,
        goodfetch_frontier::sitemap::TABLES,
        goodfetch_frontier::syndication::TABLES,
        goodfetch_frontier::revisit::TABLES,
        goodfetch_frontier::lastmod_trust::TABLES,
        goodfetch_frontier::trap_links::TABLES,
        goodfetch_frontier::RULES_TABLES,
    ]
}

fn seed(url: &str) -> Seed {
    Seed::Request(RequestSeed {
        url: url.to_owned(),
        label: "page".to_owned(),
        payload: None,
        priority: 0,
        forefront: false,
        method: HttpMethod::get(),
        body: None,
        headers: std::collections::BTreeMap::new(),
        secret_headers: std::collections::BTreeMap::new(),
        key: None,
    })
}

fn ended_at() -> SystemTime {
    point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap()
}

async fn pages(env: &TestEnv, without_lessons: bool) -> Pages {
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let state = RunState::open(
        env.folder().join("run.sqlite"),
        &RunStateOptions::default(),
        tables(),
        1,
        &owner,
    )
    .await
    .unwrap();
    let datasets = goodfetch_dataset::Datasets::declare(&[DatasetDeclaration {
        name: "pages".to_owned(),
        schema: None,
        key: Vec::new(),
    }])
    .unwrap();
    let declared = datasets.clone();
    let leased = state
        .write(move |connection| {
            declared.record(connection)?;
            let invariants = fixture::within(connection, goodfetch_frontier::Scope::default())?;
            work_items::admit_seeds(
                connection,
                &mut work_items::Positions::of(connection)?,
                &invariants,
                &goodfetch_engine::egress::Policy::new(&["*"], &[] as &[&str]).unwrap(),
                &fixture::checked(
                    &invariants,
                    [seed("https://shop.test/1"), seed("https://shop.test/2")],
                ),
            )?;
            if without_lessons {
                connection.execute_batch("DROP TABLE rules_pages")?;
            }
            work_items::lease(connection, &["1".to_owned(), "2".to_owned()])
        })
        .await
        .unwrap();
    let lessons = teaching(&state, env).await;
    let staging = Staging::default();
    let granting = Leases::new(Clock::paused(env.start_time()), "outcome", 1)
        .checking_against(datasets)
        .staging_in(staging.clone());
    let leased = leased
        .into_iter()
        .map(|leased| {
            let lease = granting.grant(
                crate::lease::request_ref(&leased.crawl_request),
                leased.lease_epoch,
                Duration::from_secs(70),
            );
            (leased, lease)
        })
        .collect();
    Pages {
        state,
        owner,
        staging,
        leased,
        lessons,
    }
}

/// The Frontier's invariants of the run file `state` writes under `env`,
/// learning behind: the end of each batch `state` commits teaches what is
/// noted with them, as a crawl's Run state has it do.
async fn teaching(state: &RunState, env: &TestEnv) -> Arc<goodfetch_frontier::Invariants> {
    let invariants = state
        .read(|connection| fixture::within(connection, goodfetch_frontier::Scope::default()))
        .await
        .unwrap()
        .shared_frontier();
    invariants.learn_behind();
    state.end_batches_with(Arc::new(Teacher::new(
        Arc::clone(&invariants),
        (Clock::paused(env.start_time()), state.commits()),
        goodfetch_counted_work::CountedWork::default(),
    )));
    invariants
}

/// Notes with `lessons` what the page of `leased` teaches the Frontier,
/// read with `signature`.
fn noted(lessons: &goodfetch_frontier::Invariants, leased: &Leased, signature: u8) {
    let url = goodfetch_frontier::Url::parse(&leased.crawl_request.url).unwrap();
    let mut lesson = goodfetch_frontier::Lesson::default();
    lesson.page(goodfetch_frontier::PageSeen {
        crawl_request: &leased.crawl_request.id,
        url: &url,
        method: &leased.crawl_request.method,
        body: None,
        signature: [signature; 32],
        canonical: None,
    });
    lessons.note(lesson);
}

/// `leased`'s outcome under `lease`: one Record staged and committed.
fn committing(pages: &Pages, (leased, lease): &(Leased, WorkItemLease), signature: u8) -> Outcome {
    noted(&pages.lessons, leased, signature);
    let datasets = goodfetch_dataset::Datasets::declare(&[DatasetDeclaration {
        name: "pages".to_owned(),
        schema: None,
        key: Vec::new(),
    }])
    .unwrap();
    let checked = datasets
        .check_pushed(
            "pages",
            vec![RecordData::of(&json!({ "page": leased.crawl_request.id })).unwrap()],
            &goodfetch_counted_work::CountedWork::default(),
        )
        .unwrap();
    pages
        .staging
        .push_with_fields(&leased.crawl_request.id, leased.lease_epoch, checked, None)
        .unwrap()
        .unwrap();
    Outcome {
        scored: goodfetch_session_pool::Changes::default(),
        chosen: None,
        revisit: None,
        touch_visited: false,
        claim_judgement: None,
        discovered_feeds: None,
        warc_files: Vec::new(),
        ending: Ending::Commit(
            lease
                .committing(&pages.state, &Masks::new(), ended_at())
                .unwrap(),
        ),
    }
}

/// Each work item's ID and status, the pages the Frontier learned, and
/// the Records kept, as the run file holds them.
fn stored(env: &TestEnv, with_rules: bool) -> (Vec<(String, String)>, Vec<String>, usize) {
    let connection = Connection::open(env.folder().join("run.sqlite")).unwrap();
    let statuses = connection
        .prepare("SELECT id, status FROM work_items ORDER BY position")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let learned = if with_rules {
        connection
            .prepare("SELECT crawl_request FROM rules_pages ORDER BY crawl_request")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    } else {
        Vec::new()
    };
    let records: i64 = connection
        .query_row("SELECT count(*) FROM records", [], |row| row.get(0))
        .unwrap();
    (statuses, learned, usize::try_from(records).unwrap())
}

/// A page whose lesson the run file cannot take, here for want of the
/// table of the pages the Frontier learned from, still commits its
/// outcome: learning, at its batch's end, fails alone.
///
/// Covers: story:3-41
#[test]
fn an_outcome_whose_learning_fails_still_commits() {
    let env = TestEnv::new();
    goodfetch_test_support::runtime().block_on(async {
        let pages = pages(&env, true).await;
        let outcome = committing(&pages, &pages.leased[0], 1);

        let written = pages
            .state
            .write(move |connection| outcome.write_with_batch(connection, false))
            .await;

        assert!(
            matches!(
                written,
                Ok(Written {
                    ended: Ended::Committed(_),
                    ..
                })
            ),
            "the outcome did not commit: {written:?}"
        );
        drop(pages.leased);
        drop(pages.state);
        pages.owner.wait().await;
    });
    assert_eq!(
        stored(&env, false),
        (
            vec![
                ("1".to_owned(), "succeeded".to_owned()),
                ("2".to_owned(), "leased".to_owned())
            ],
            Vec::new(),
            1
        )
    );
}

/// An attempt that failed after its page was fetched keeps what its page
/// noted for the Frontier: its batch's end teaches it.
///
/// Covers: story:3-41
#[test]
fn a_failed_attempt_still_commits_what_it_learned() {
    let env = TestEnv::new();
    goodfetch_test_support::runtime().block_on(async {
        let pages = pages(&env, false).await;
        let (leased, _) = &pages.leased[0];
        noted(&pages.lessons, leased, 1);
        let outcome = Outcome {
            scored: goodfetch_session_pool::Changes::default(),
            chosen: None,
            revisit: None,
            touch_visited: false,
            claim_judgement: None,
            discovered_feeds: None,
            warc_files: Vec::new(),
            ending: Ending::End {
                work_item: leased.crawl_request.id.clone(),
                lease_epoch: leased.lease_epoch,
                unsuccessful: Unsuccessful::Failed(Failure::new("handler_failed", "it threw")),
                ended_at: ended_at(),
            },
        };

        let written = pages
            .state
            .write(move |connection| outcome.write_with_batch(connection, false))
            .await
            .unwrap();

        assert!(
            matches!(written.ended, Ended::Unsuccessful { ended: true, .. }),
            "{written:?}"
        );
        drop(pages.leased);
        drop(pages.state);
        pages.owner.wait().await;
    });
    assert_eq!(
        stored(&env, true),
        (
            vec![
                ("1".to_owned(), "failed".to_owned()),
                ("2".to_owned(), "leased".to_owned())
            ],
            vec!["1".to_owned()],
            0
        )
    );
}

/// Two pages' outcomes queued together, so the writer groups them: the
/// first's link cannot be admitted, and its outcome rolls back whole while
/// the second's commits. Each page's lesson, which no outcome holds, is
/// taught at the group's end.
///
/// Covers: story:3-41
#[test]
fn one_pages_failing_outcome_rolls_back_alone() {
    let env = TestEnv::new();
    goodfetch_test_support::runtime().block_on(async {
        let pages = pages(&env, false).await;
        let _ = pages
            .staging
            .defer("1", pages.leased[0].0.lease_epoch, |_, _| {
                Err(rusqlite::Error::InvalidQuery)
            })
            .unwrap();
        let first = committing(&pages, &pages.leased[0], 1);
        let second = committing(&pages, &pages.leased[1], 2);

        let first = pages
            .state
            .reserve()
            .await
            .unwrap()
            .write(move |connection| first.write_with_batch(connection, false));
        let second = pages
            .state
            .reserve()
            .await
            .unwrap()
            .write(move |connection| second.write_with_batch(connection, false));
        let (first, second) = tokio::join!(first, second);

        assert!(
            first.is_err()
                && matches!(
                    second,
                    Ok(Written {
                        ended: Ended::Committed(_),
                        ..
                    })
                ),
            "{first:?}, {second:?}"
        );
        drop(pages.leased);
        drop(pages.state);
        pages.owner.wait().await;
    });
    assert_eq!(
        stored(&env, true),
        (
            vec![
                ("1".to_owned(), "leased".to_owned()),
                ("2".to_owned(), "succeeded".to_owned())
            ],
            vec!["1".to_owned(), "2".to_owned()],
            1
        )
    );
}

/// Leases the pending work item `id` in `state`, as its attempt does.
async fn leased(state: &RunState, id: usize) -> Leased {
    state
        .write(move |connection| work_items::lease(connection, &[id.to_string()]))
        .await
        .unwrap()
        .pop()
        .expect("invariant: the work item is pending")
}

/// Teaches the Frontier in `state` the page of `leased`, read with
/// `signature`: noted with `lessons`, and taught at the end of a batch.
async fn taught(
    state: &RunState,
    lessons: &goodfetch_frontier::Invariants,
    leased: &Leased,
    signature: u8,
) {
    noted(lessons, leased, signature);
    state.write(|_| Ok(())).await.unwrap();
}

/// A pending work item that a learned parameter ended `skipped` with
/// `duplicate` is pending again once a contradicting pair stops the rule,
/// its outcome out of the ended requests' counts, so the crawl fetches it
/// (ADR 0005).
///
/// Covers: story:6-218
#[test]
fn a_work_item_a_stopped_rule_had_ended_is_pending_again() {
    let env = TestEnv::new();
    let item = |query: &str| format!("https://shop.test/item?{query}");
    let seeds: Vec<Seed> = [
        "n=7",
        "n=7&ref=x",
        "n=8",
        "n=8&ref=y",
        "n=1",
        "n=1&ref=a",
        "n=2",
        "n=2&ref=b",
        "n=3",
        "n=3&ref=c",
    ]
    .iter()
    .map(|query| seed(&item(query)))
    .collect();
    // The skipped work items' URLs, how many are left to deliver, and the
    // ended requests' counts.
    let read = |connection: &Connection| {
        let skipped: Vec<String> = connection
            .prepare("SELECT url FROM work_items WHERE status = 'skipped' ORDER BY position")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok((
            skipped,
            work_items::left(connection)?,
            work_items::ended_counts(connection)?.0,
        ))
    };
    let (learned, stopped) = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let state = RunState::open(
            env.folder().join("run.sqlite"),
            &RunStateOptions::default(),
            tables(),
            1,
            &owner,
        )
        .await
        .unwrap();
        state
            .write(move |connection| {
                let invariants = fixture::within(connection, goodfetch_frontier::Scope::default())?;
                work_items::admit_seeds(
                    connection,
                    &mut work_items::Positions::of(connection)?,
                    &invariants,
                    &goodfetch_engine::egress::Policy::new(&["*"], &[] as &[&str]).unwrap(),
                    &fixture::checked(&invariants, seeds),
                )
            })
            .await
            .unwrap();
        let lessons = teaching(&state, &env).await;
        // Item 7 is fetched, and item 7 under `ref` in flight, while three
        // pairs that read alike teach that `ref` has no effect, which ends
        // item 8 under `ref`, pending beside item 8.
        taught(&state, &lessons, &leased(&state, 1).await, 7).await;
        let in_flight = leased(&state, 2).await;
        for (id, signature) in [(5, 1), (6, 1), (7, 2), (8, 2), (9, 3), (10, 3)] {
            taught(&state, &lessons, &leased(&state, id).await, signature).await;
        }
        let learned = state.read(read).await.unwrap();

        // Item 7 under `ref` reads otherwise than item 7: the rule stops.
        taught(&state, &lessons, &in_flight, 70).await;
        let stopped = state.read(read).await.unwrap();
        drop(state);
        owner.wait().await;
        (learned, stopped)
    });

    assert_eq!(
        (learned, stopped),
        (
            (
                vec![item("n=8&ref=y")],
                9,
                vec![("skipped".to_owned(), "duplicate".to_owned(), 1)],
            ),
            (Vec::new(), 10, Vec::new()),
        )
    );
}

/// Opens two leased pages on a `Durability::BATCH` run file counting work
/// into `work`.
async fn batch_pages(env: &TestEnv, work: &CountedWork) -> Pages {
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let state = RunState::open(
        env.folder().join("run.sqlite"),
        &RunStateOptions {
            durability: Durability::BATCH,
            work: work.clone(),
            ..RunStateOptions::default()
        },
        tables(),
        1,
        &owner,
    )
    .await
    .unwrap();
    let datasets = goodfetch_dataset::Datasets::declare(&[DatasetDeclaration {
        name: "pages".to_owned(),
        schema: None,
        key: Vec::new(),
    }])
    .unwrap();
    let declared = datasets.clone();
    let leased = state
        .write(move |connection| {
            declared.record(connection)?;
            let invariants = fixture::within(connection, goodfetch_frontier::Scope::default())?;
            work_items::admit_seeds(
                connection,
                &mut work_items::Positions::of(connection)?,
                &invariants,
                &goodfetch_engine::egress::Policy::new(&["*"], &[] as &[&str]).unwrap(),
                &fixture::checked(
                    &invariants,
                    [seed("https://shop.test/1"), seed("https://shop.test/2")],
                ),
            )?;
            work_items::lease(connection, &["1".to_owned(), "2".to_owned()])
        })
        .await
        .unwrap();
    state.seal().await.unwrap();
    let lessons = teaching(&state, env).await;
    let staging = Staging::default();
    let granting = Leases::new(Clock::paused(env.start_time()), "outcome", 1)
        .checking_against(datasets)
        .staging_in(staging.clone());
    let leased = leased
        .into_iter()
        .map(|item| {
            let lease = granting.grant(
                crate::lease::request_ref(&item.crawl_request),
                item.lease_epoch,
                Duration::from_secs(70),
            );
            (item, lease)
        })
        .collect();
    Pages {
        state,
        owner,
        staging,
        leased,
        lessons,
    }
}

/// Learns `FetchTier::Http` for `label` on `shop.test` at `now` after three
/// matched samples.
fn learn_http_unit(label: &str, now: u64) -> crate::tier_choice::Unit {
    use crate::tier_choice::{AttemptPlan, TierChoices, Weighed};

    let mut choices = TierChoices::default();
    let mut unit = None;
    for page in 1..=3 {
        let url = format!("https://shop.test/{label}/{page}");
        let (AttemptPlan::Sample(sampled), _) = choices.serve_attempt(
            label,
            "shop.test",
            &url,
            crate::tier_choice::ServeAttempt {
                http_from: HttpFrom::Browser,
                holds_login: false,
                now,
            },
        ) else {
            panic!("expected sample for {url}");
        };
        unit = Some(
            choices
                .classify(&sampled, Weighed::Matched, false, now)
                .clone(),
        );
    }
    unit.expect("three samples produce a unit")
}

/// A learned tier choice carried by an attempt's `Outcome` rides the
/// Run-state batch at `Durability::BATCH` with zero page waits and no
/// separate transaction of its own, committing with the attempt's other
/// writes when the batch seals (issue 2384; ADR 0142).
///
/// Covers: story:5-114
#[test]
fn a_chosen_tier_rides_the_run_state_batch_with_zero_page_waits_and_no_extra_transaction() {
    use crate::tier_choice::{self, AttemptPlan};

    const NOW: u64 = 1_790_000_000_000;
    let env = TestEnv::new();
    let work = CountedWork::default();
    let (queued_waits, queued_txs, sealed_txs) =
        goodfetch_test_support::runtime().block_on(async {
            let pages = batch_pages(&env, &work).await;
            let mut first = committing(&pages, &pages.leased[0], 1);
            first.chosen = Some((
                "page".to_owned(),
                "shop.test".to_owned(),
                learn_http_unit("page", NOW),
            ));
            let mut second = committing(&pages, &pages.leased[1], 2);
            second.chosen = Some((
                "detail".to_owned(),
                "shop.test".to_owned(),
                learn_http_unit("detail", NOW),
            ));

            let waits_before = work.read(Row::RunPageWaits);
            let txs_before = work.read(Row::RunTransactions);
            let syncing = Syncing::Attempt { ended: 1, bytes: 0 };
            let w1 = pages
                .state
                .reserve()
                .await
                .unwrap()
                .write_with(syncing, move |connection| {
                    first.write_with_batch(connection, false)
                });
            let w2 = pages
                .state
                .reserve()
                .await
                .unwrap()
                .write_with(syncing, move |connection| {
                    second.write_with_batch(connection, false)
                });
            let (r1, r2) = tokio::join!(w1, w2);
            assert!(
                matches!(
                    (&r1, &r2),
                    (
                        Ok(Written {
                            ended: Ended::Committed(_),
                            ..
                        }),
                        Ok(Written {
                            ended: Ended::Committed(_),
                            ..
                        }),
                    )
                ),
                "both outcomes must commit: {r1:?}, {r2:?}"
            );
            let queued_waits = work.read(Row::RunPageWaits) - waits_before;
            let queued_txs = work.read(Row::RunTransactions) - txs_before;

            pages.state.seal().await.unwrap();
            let sealed_txs = work.read(Row::RunTransactions) - txs_before;
            drop(pages.leased);
            drop(pages.state);
            pages.owner.wait().await;
            (queued_waits, queued_txs, sealed_txs)
        });

    assert_eq!(
        (queued_waits, queued_txs, sealed_txs),
        (0, 0, 1),
        "both outcomes and their tier_choices rows must ride one batch transaction with zero page waits"
    );

    let connection = Connection::open(env.folder().join("run.sqlite")).unwrap();
    let mut read = tier_choice::read(&connection).unwrap();
    for (label, url) in [
        ("page", "https://shop.test/page/99"),
        ("detail", "https://shop.test/detail/99"),
    ] {
        assert_eq!(
            read.serve_attempt(
                label,
                "shop.test",
                url,
                crate::tier_choice::ServeAttempt {
                    http_from: HttpFrom::Browser,
                    holds_login: false,
                    now: NOW,
                },
            )
            .0,
            AttemptPlan::On(TierChoice {
                tier: FetchTier::Http,
                forced: None,
            })
        );
    }
}

/// Fixture input for one already-visited URL in a Standing source claim test.
struct VisitedFixture {
    url: &'static str,
    label: &'static str,
    last_fetched_at: Option<u64>,
    next_visit_at: Option<u64>,
    floor_at_ms: Option<u64>,
}

/// Standing source kind tested against the shared revisit-claim contract.
#[derive(Clone, Copy)]
enum ClaimSourceKind {
    Sitemap,
    Syndication,
}

fn seed_with_label(url: &str, label: &str) -> Seed {
    Seed::Request(RequestSeed {
        url: url.to_owned(),
        label: label.to_owned(),
        payload: None,
        priority: 0,
        forefront: false,
        method: HttpMethod::get(),
        body: None,
        headers: std::collections::BTreeMap::new(),
        secret_headers: std::collections::BTreeMap::new(),
        key: None,
    })
}

fn test_resolved_settings() -> goodfetch_engine::settings::Resolved {
    goodfetch_engine::settings::resolve(
        &goodfetch_engine::settings::Layers::default(),
        goodfetch_protocol::catalog::Product::Foxhound,
        goodfetch_protocol::catalog::Product::Foxhound,
    )
    .unwrap()
}

fn label_declaration(
    settings: &serde_json::Value,
) -> goodfetch_protocol::foxhound::crawl::LabelDeclaration {
    goodfetch_protocol::foxhound::crawl::LabelDeclaration {
        payload: None,
        settings: settings.as_object().cloned().unwrap(),
    }
}

fn test_domain_keys() -> goodfetch_engine::admission::Keys {
    goodfetch_engine::admission::Keys::new(|url| {
        goodfetch_frontier::Url::parse(url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(str::to_owned))
            .unwrap_or_default()
    })
}

fn default_standing_source_plan(
    source_url: &str,
    now_ms: u64,
    labels: Arc<crate::labels::Declared>,
    run_policy: goodfetch_protocol::foxhound::continuous::RevisitPolicy,
    run_hint: goodfetch_protocol::foxhound::continuous::LastmodHint,
) -> super::SourceRevisitPlan {
    use goodfetch_protocol::foxhound::continuous::RevisitPolicy;

    super::SourceRevisitPlan {
        sitemap_policy: RevisitPolicy::Every { interval: 60_000 },
        news_policy: RevisitPolicy::Every { interval: 60_000 },
        syndication_policy: RevisitPolicy::Every { interval: 60_000 },
        site_hints: goodfetch_frontier::revisit::SiteHintSwitches::default(),
        use_ttl: true,
        use_sy_update_period: true,
        now_ms,
        url: source_url.to_owned(),
        domain_key: goodfetch_frontier::Url::parse(source_url)
            .unwrap()
            .host_str()
            .unwrap()
            .to_owned(),
        previous: None,
        let_finish: false,
        lastmod: Some(Arc::new(super::LastmodClaimConfig {
            labels,
            run_policy,
            run_hint,
        })),
        subscription: None,
    }
}

struct StandingSourceResult {
    ended: Ended,
    next_visits: std::collections::BTreeMap<String, Option<u64>>,
    open_claims: std::collections::BTreeMap<String, String>,
    batch_counts: (u64, u64, u64),
}

fn read_source_claim_state(
    connection: &Connection,
) -> (
    std::collections::BTreeMap<String, Option<u64>>,
    std::collections::BTreeMap<String, String>,
) {
    let next_visits = connection
        .prepare("SELECT identity, next_visit_at FROM revisits")
        .unwrap()
        .query_map([], |row| {
            let identity: String = row.get(0)?;
            let next: Option<i64> = row.get(1)?;
            Ok((identity, next.map(|value| u64::try_from(value).unwrap())))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let open_claims = connection
        .prepare(
            "SELECT r.identity, c.kind
             FROM open_lastmod_claims c
             JOIN revisits r ON r.work_item = c.work_item",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    (next_visits, open_claims)
}

struct StandingSourceInput {
    source_seed: Seed,
    source_url: &'static str,
    labels:
        std::collections::BTreeMap<String, goodfetch_protocol::foxhound::crawl::LabelDeclaration>,
    visited: Vec<VisitedFixture>,
    trusted_hosts: Vec<&'static str>,
    document: super::SourceDocument,
    plan: super::SourceRevisitPlan,
}

fn run_standing_source(env: &TestEnv, input: StandingSourceInput) -> StandingSourceResult {
    use goodfetch_frontier::lastmod_trust::{self, ClaimKind, TrustThresholds};
    use goodfetch_frontier::revisit::{self, RevisitRow};

    let StandingSourceInput {
        source_seed,
        source_url,
        labels,
        visited,
        trusted_hosts,
        document,
        plan,
    } = input;
    let work = CountedWork::default();
    let resolved = test_resolved_settings();

    let (ended, batch_counts) = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let state = RunState::open(
            env.folder().join("run.sqlite"),
            &RunStateOptions {
                durability: Durability::BATCH,
                work: work.clone(),
                ..RunStateOptions::default()
            },
            tables(),
            1,
            &owner,
        )
        .await
        .unwrap();

        let (invariants, source_leased) = state
            .write(move |connection| {
                let frontier = goodfetch_frontier::Invariants::new(
                    goodfetch_frontier::Scope::default(),
                    goodfetch_frontier::Bounds::default(),
                )
                .unwrap();
                let payloads =
                    goodfetch_frontier::payload::PayloadRules::of(&resolved, &labels).unwrap();
                let invariants = crate::invariants::Invariants::new(
                    frontier,
                    payloads,
                    crate::labels::Fragments::default(),
                );
                invariants.record(connection)?;
                let mut seeds: Vec<Seed> = visited
                    .iter()
                    .map(|item| seed_with_label(item.url, item.label))
                    .collect();
                seeds.push(source_seed);
                work_items::admit_seeds(
                    connection,
                    &mut work_items::Positions::of(connection)?,
                    &invariants,
                    &goodfetch_engine::egress::Policy::new(&["*"], &[] as &[&str]).unwrap(),
                    &fixture::checked(&invariants, seeds),
                )?;
                let mut id_by_url: std::collections::BTreeMap<String, String> = connection
                    .prepare("SELECT url, id FROM work_items")?
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                for item in &visited {
                    let id = id_by_url.remove(item.url).unwrap();
                    let host = goodfetch_frontier::Url::parse(item.url)
                        .unwrap()
                        .host_str()
                        .unwrap()
                        .to_owned();
                    revisit::upsert(
                        connection,
                        &RevisitRow {
                            work_item: id,
                            identity: item.url.to_owned(),
                            domain_key: host,
                            next_visit_at: item.next_visit_at,
                            last_fetched_at: item.last_fetched_at,
                            visits: u64::from(item.last_fetched_at.is_some()),
                            floor_at_ms: item.floor_at_ms,
                            ..RevisitRow::default()
                        },
                    )?;
                }
                let thresholds = TrustThresholds {
                    min_claims: 1,
                    min_precision: 1.0,
                    window: 1,
                };
                for host in &trusted_hosts {
                    let seed_item = format!("trust-seed-{host}");
                    lastmod_trust::open_claim(
                        connection,
                        &seed_item,
                        host,
                        host,
                        ClaimKind::Lastmod,
                        1_000,
                    )?;
                    lastmod_trust::judge_visit(
                        connection, &seed_item, host, host, true, true, thresholds,
                    )?;
                }
                let source_id = id_by_url.remove(source_url).unwrap();
                let source_leased = work_items::lease(connection, &[source_id])?
                    .pop()
                    .expect("invariant: source seed is pending");
                Ok((invariants.shared_frontier(), source_leased))
            })
            .await
            .unwrap();
        state.seal().await.unwrap();

        let waits_before = work.read(Row::RunPageWaits);
        let txs_before = work.read(Row::RunTransactions);
        let outcome = Outcome {
            scored: goodfetch_session_pool::Changes::default(),
            chosen: None,
            revisit: None,
            touch_visited: false,
            claim_judgement: None,
            discovered_feeds: None,
            warc_files: Vec::new(),
            ending: Ending::Source {
                attempt: work_items::AttemptKey::new(
                    source_leased.crawl_request.id,
                    source_leased.lease_epoch,
                ),
                egress: Arc::new(
                    goodfetch_engine::egress::Policy::new(&["*"], &[] as &[&str]).unwrap(),
                ),
                invariants,
                document,
                options: Box::new(super::SourceReadOptions {
                    sitemap: goodfetch_frontier::sitemap::ReadOptions::default(),
                    hints: work_items::SitemapHintPolicy::default(),
                    revisit: Some(plan),
                }),
                keys: test_domain_keys(),
                work: work.clone(),
            },
        };
        let written = state
            .reserve()
            .await
            .unwrap()
            .write_with(Syncing::Attempt { ended: 1, bytes: 0 }, move |connection| {
                outcome.write_with_batch(connection, false)
            })
            .await
            .unwrap();
        let queued_waits = work.read(Row::RunPageWaits) - waits_before;
        let queued_txs = work.read(Row::RunTransactions) - txs_before;
        state.seal().await.unwrap();
        let sealed_txs = work.read(Row::RunTransactions) - txs_before;
        drop(state);
        owner.wait().await;
        (written.ended, (queued_waits, queued_txs, sealed_txs))
    });

    let connection = Connection::open(env.folder().join("run.sqlite")).unwrap();
    let (next_visits, open_claims) = read_source_claim_state(&connection);
    StandingSourceResult {
        ended,
        next_visits,
        open_claims,
        batch_counts,
    }
}

/// Sitemap claim evaluation enforces `LastmodHint::{Off, Learned, Always}`,
/// per-host trust learning, `<news:publication_date>` precedence over
/// `<lastmod>` (even on untrusted hosts with `lastmod: off`), fallback to
/// `<lastmod>` when `<news:publication_date>` is not later, relative URL
/// resolution, and skipping entries without `last_fetched_at` (ADR 0139).
#[test]
fn sitemap_source_claims_enforce_lastmod_hint_modes_news_precedence_and_trust_learning() {
    use std::collections::BTreeMap;

    use goodfetch_frontier::sitemap::{Document, SitemapDate, SitemapEntry};
    use goodfetch_protocol::foxhound::continuous::{LastmodHint, RevisitPolicy};
    use goodfetch_protocol::foxhound::crawl::{LabelDeclaration, SitemapRule, SitemapSeed};
    use goodfetch_protocol::foxhound::frontier::LinkPattern;

    const LAST_FETCHED: u64 = 1_000_000;
    const LATER_CLAIM: u64 = 1_500_000;
    const OLDER_CLAIM: u64 = 900_000;
    const NOW: u64 = 2_000_000;
    const FAR_DUE: u64 = 90_000_000;

    let env = TestEnv::new();
    let resolved = test_resolved_settings();
    let label_map = BTreeMap::from([
        ("page".to_owned(), LabelDeclaration::default()),
        (
            "off_hint".to_owned(),
            label_declaration(&json!({ "revisit": { "site_hints": { "lastmod": "off" } } })),
        ),
        (
            "always_hint".to_owned(),
            label_declaration(&json!({ "revisit": { "site_hints": { "lastmod": "always" } } })),
        ),
    ]);
    let declared = Arc::new(
        crate::labels::Declared::of(&label_map, crate::labels::Fragments::default(), &resolved)
            .unwrap(),
    );
    let source_url = "https://trusted.test/sitemap.xml";
    let source_seed = Seed::Sitemap(SitemapSeed {
        sitemap: source_url.to_owned(),
        rules: vec![SitemapRule {
            pattern: LinkPattern::glob("**"),
            label: "page".to_owned(),
        }],
    });
    let visited = [
        VisitedFixture {
            url: "https://trusted.test/learned",
            label: "page",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: None,
        },
        VisitedFixture {
            url: "https://untrusted.test/learned",
            label: "page",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: None,
        },
        VisitedFixture {
            url: "https://untrusted.test/off",
            label: "off_hint",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: None,
        },
        VisitedFixture {
            url: "https://untrusted.test/always",
            label: "always_hint",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: None,
        },
        VisitedFixture {
            url: "https://untrusted.test/news-wins",
            label: "off_hint",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: None,
        },
        VisitedFixture {
            url: "https://trusted.test/news-old-falls-back",
            label: "page",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: None,
        },
        VisitedFixture {
            url: "https://trusted.test/relative",
            label: "page",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: None,
        },
        VisitedFixture {
            url: "https://trusted.test/unfetched",
            label: "page",
            last_fetched_at: None,
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: None,
        },
    ];
    let later = Some(SitemapDate {
        ms: LATER_CLAIM,
        date_only: false,
    });
    let older = Some(SitemapDate {
        ms: OLDER_CLAIM,
        date_only: false,
    });
    let document = super::SourceDocument::Sitemap(Document::Entries {
        is_news: true,
        entries: vec![
            SitemapEntry {
                loc: "https://trusted.test/learned".to_owned(),
                lastmod: later,
                ..SitemapEntry::loc("")
            },
            SitemapEntry {
                loc: "https://untrusted.test/learned".to_owned(),
                lastmod: later,
                ..SitemapEntry::loc("")
            },
            SitemapEntry {
                loc: "https://untrusted.test/off".to_owned(),
                lastmod: later,
                ..SitemapEntry::loc("")
            },
            SitemapEntry {
                loc: "https://untrusted.test/always".to_owned(),
                lastmod: later,
                ..SitemapEntry::loc("")
            },
            SitemapEntry {
                loc: "https://untrusted.test/news-wins".to_owned(),
                lastmod: later,
                news_publication_date: later,
                ..SitemapEntry::loc("")
            },
            SitemapEntry {
                loc: "https://trusted.test/news-old-falls-back".to_owned(),
                lastmod: later,
                news_publication_date: older,
                ..SitemapEntry::loc("")
            },
            SitemapEntry {
                loc: "/relative".to_owned(),
                lastmod: later,
                ..SitemapEntry::loc("")
            },
            SitemapEntry {
                loc: "https://trusted.test/unfetched".to_owned(),
                lastmod: later,
                ..SitemapEntry::loc("")
            },
        ],
    });
    let plan = default_standing_source_plan(
        source_url,
        NOW,
        declared,
        RevisitPolicy::Every {
            interval: 86_400_000,
        },
        LastmodHint::Learned,
    );

    let result = run_standing_source(
        &env,
        StandingSourceInput {
            source_seed,
            source_url,
            labels: label_map,
            visited: visited.into(),
            trusted_hosts: vec!["trusted.test"],
            document,
            plan,
        },
    );

    let Ended::SourceRead {
        brought_forward,
        lastmod_generated,
        ..
    } = result.ended
    else {
        panic!("expected SourceRead, got {:?}", result.ended);
    };
    assert!(!lastmod_generated);
    assert_eq!(result.batch_counts, (0, 0, 1));
    let brought: BTreeMap<String, Option<u64>> = brought_forward
        .into_iter()
        .map(|item| (item.row.identity, item.row.next_visit_at))
        .collect();
    assert_eq!(
        brought,
        BTreeMap::from([
            ("https://trusted.test/learned".to_owned(), Some(NOW)),
            (
                "https://trusted.test/news-old-falls-back".to_owned(),
                Some(NOW),
            ),
            ("https://trusted.test/relative".to_owned(), Some(NOW)),
            ("https://untrusted.test/always".to_owned(), Some(NOW)),
            ("https://untrusted.test/news-wins".to_owned(), Some(NOW)),
        ])
    );
    assert_eq!(
        result.next_visits.get("https://untrusted.test/learned"),
        Some(&Some(FAR_DUE))
    );
    assert_eq!(
        result.next_visits.get("https://untrusted.test/off"),
        Some(&Some(FAR_DUE))
    );
    assert_eq!(
        result.next_visits.get("https://trusted.test/unfetched"),
        Some(&Some(FAR_DUE))
    );
    assert_eq!(
        result.open_claims,
        BTreeMap::from([
            (
                "https://trusted.test/learned".to_owned(),
                "lastmod".to_owned()
            ),
            (
                "https://trusted.test/news-old-falls-back".to_owned(),
                "lastmod".to_owned(),
            ),
            (
                "https://trusted.test/relative".to_owned(),
                "lastmod".to_owned()
            ),
            (
                "https://untrusted.test/always".to_owned(),
                "lastmod".to_owned()
            ),
            (
                "https://untrusted.test/learned".to_owned(),
                "lastmod".to_owned()
            ),
            (
                "https://untrusted.test/news-wins".to_owned(),
                "news".to_owned()
            ),
        ])
    );
}

/// A stamped sitemap (`>= 10` entries with `>= 90 %` sharing one `<lastmod>`)
/// flags `lastmod_generated`, opens no `<lastmod>` claims even on a trusted
/// host, and still honours `<news:publication_date>` claims (ADR 0139).
#[test]
fn stamped_sitemap_suppresses_lastmod_claims_while_preserving_news_publication_date() {
    use std::collections::BTreeMap;

    use goodfetch_frontier::sitemap::{Document, SitemapDate, SitemapEntry};
    use goodfetch_protocol::foxhound::continuous::{LastmodHint, RevisitPolicy};
    use goodfetch_protocol::foxhound::crawl::{LabelDeclaration, SitemapRule, SitemapSeed};
    use goodfetch_protocol::foxhound::frontier::LinkPattern;

    const LAST_FETCHED: u64 = 1_000_000;
    const STAMP: u64 = 1_500_000;
    const NOW: u64 = 2_000_000;
    const FAR_DUE: u64 = 90_000_000;

    let env = TestEnv::new();
    let resolved = test_resolved_settings();
    let label_map = BTreeMap::from([("page".to_owned(), LabelDeclaration::default())]);
    let declared = Arc::new(
        crate::labels::Declared::of(&label_map, crate::labels::Fragments::default(), &resolved)
            .unwrap(),
    );
    let source_url = "https://stamped.test/sitemap.xml";
    let source_seed = Seed::Sitemap(SitemapSeed {
        sitemap: source_url.to_owned(),
        rules: vec![SitemapRule {
            pattern: LinkPattern::glob("**"),
            label: "page".to_owned(),
        }],
    });
    let visited = [
        VisitedFixture {
            url: "https://stamped.test/p1",
            label: "page",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: None,
        },
        VisitedFixture {
            url: "https://stamped.test/p10",
            label: "page",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: None,
        },
    ];
    let stamp = Some(SitemapDate {
        ms: STAMP,
        date_only: false,
    });
    let mut entries: Vec<SitemapEntry> = (1..=9)
        .map(|i| SitemapEntry {
            loc: format!("https://stamped.test/p{i}"),
            lastmod: stamp,
            ..SitemapEntry::loc("")
        })
        .collect();
    entries.push(SitemapEntry {
        loc: "https://stamped.test/p10".to_owned(),
        lastmod: stamp,
        news_publication_date: stamp,
        ..SitemapEntry::loc("")
    });
    let document = super::SourceDocument::Sitemap(Document::Entries {
        is_news: true,
        entries,
    });
    let plan = default_standing_source_plan(
        source_url,
        NOW,
        declared,
        RevisitPolicy::Every {
            interval: 86_400_000,
        },
        LastmodHint::Always,
    );

    let result = run_standing_source(
        &env,
        StandingSourceInput {
            source_seed,
            source_url,
            labels: label_map,
            visited: visited.into(),
            trusted_hosts: vec!["stamped.test"],
            document,
            plan,
        },
    );

    let Ended::SourceRead {
        brought_forward,
        lastmod_generated,
        ..
    } = result.ended
    else {
        panic!("expected SourceRead, got {:?}", result.ended);
    };
    assert!(lastmod_generated);
    let brought: Vec<(String, Option<u64>)> = brought_forward
        .into_iter()
        .map(|item| (item.row.identity, item.row.next_visit_at))
        .collect();
    assert_eq!(
        brought,
        vec![("https://stamped.test/p10".to_owned(), Some(NOW))]
    );
    assert_eq!(
        result.next_visits.get("https://stamped.test/p1"),
        Some(&Some(FAR_DUE))
    );
    assert_eq!(
        result.open_claims,
        BTreeMap::from([("https://stamped.test/p10".to_owned(), "news".to_owned())])
    );
}

/// Both sitemap and syndication Standing source claims clamp brought-forward
/// due times by site floors and `policy.min`, leave `never` policies
/// unscheduled, only update `next_visit_at` when strictly earlier, resolve
/// relative URLs against the source URL, and skip hostless or unfetched
/// entries (ADR 0139).
#[rstest::rstest]
#[case::sitemap(ClaimSourceKind::Sitemap)]
#[case::syndication(ClaimSourceKind::Syndication)]
fn standing_source_claims_clamp_by_floor_and_min_preserve_never_and_update_earlier_only(
    #[case] kind: ClaimSourceKind,
) {
    use std::collections::BTreeMap;

    use goodfetch_frontier::sitemap::{Document, SitemapDate, SitemapEntry};
    use goodfetch_frontier::syndication::{FeedDocument, FeedEntry};
    use goodfetch_protocol::foxhound::continuous::{LastmodHint, RevisitPolicy};
    use goodfetch_protocol::foxhound::crawl::{SitemapRule, SitemapSeed, SyndicationSeed};
    use goodfetch_protocol::foxhound::frontier::LinkPattern;

    const LAST_FETCHED: u64 = 1_000_000;
    const CLAIM_AT: u64 = 1_050_000;
    const NOW: u64 = 1_100_000;
    const MIN_MS: u64 = 200_000; // last_fetched + min = 1_200_000 (> NOW)
    const FLOOR_AT: u64 = 1_300_000; // > last_fetched + min
    const FAR_DUE: u64 = 90_000_000;
    const EARLIER_DUE: u64 = 1_150_000; // < last_fetched + min (1_200_000)
    const EQUAL_DUE: u64 = 1_200_000; // == last_fetched + min

    let env = TestEnv::new();
    let resolved = test_resolved_settings();
    let label_map = BTreeMap::from([
        (
            "adaptive".to_owned(),
            label_declaration(&json!({
                "revisit": {
                    "policy": {
                        "kind": "adaptive",
                        "initial": 3_600_000,
                        "min": MIN_MS,
                        "max": 86_400_000
                    }
                }
            })),
        ),
        (
            "never_page".to_owned(),
            label_declaration(&json!({ "revisit": { "policy": { "kind": "never" } } })),
        ),
    ]);
    let declared = Arc::new(
        crate::labels::Declared::of(&label_map, crate::labels::Fragments::default(), &resolved)
            .unwrap(),
    );
    let rules = vec![SitemapRule {
        pattern: LinkPattern::glob("**"),
        label: "adaptive".to_owned(),
    }];
    let (source_url, source_seed) = match kind {
        ClaimSourceKind::Sitemap => (
            "https://shared.test/sitemap.xml",
            Seed::Sitemap(SitemapSeed {
                sitemap: "https://shared.test/sitemap.xml".to_owned(),
                rules,
            }),
        ),
        ClaimSourceKind::Syndication => (
            "https://shared.test/feed.xml",
            Seed::Syndication(SyndicationSeed {
                syndication: "https://shared.test/feed.xml".to_owned(),
                rules,
            }),
        ),
    };
    let visited = [
        VisitedFixture {
            url: "https://shared.test/min-clamped",
            label: "adaptive",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: None,
        },
        VisitedFixture {
            url: "https://shared.test/floor-clamped",
            label: "adaptive",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: Some(FLOOR_AT),
        },
        VisitedFixture {
            url: "https://shared.test/never",
            label: "never_page",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: None,
            floor_at_ms: None,
        },
        VisitedFixture {
            url: "https://shared.test/already-earlier",
            label: "adaptive",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(EARLIER_DUE),
            floor_at_ms: None,
        },
        VisitedFixture {
            url: "https://shared.test/already-equal",
            label: "adaptive",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(EQUAL_DUE),
            floor_at_ms: None,
        },
        VisitedFixture {
            url: "https://shared.test/relative",
            label: "adaptive",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: None,
        },
        VisitedFixture {
            url: "https://shared.test/unfetched",
            label: "adaptive",
            last_fetched_at: None,
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: None,
        },
    ];
    let claim_date = Some(SitemapDate {
        ms: CLAIM_AT,
        date_only: false,
    });
    let raw_urls = [
        "https://shared.test/min-clamped",
        "https://shared.test/floor-clamped",
        "https://shared.test/never",
        "https://shared.test/already-earlier",
        "https://shared.test/already-equal",
        "/relative",
        "https://shared.test/unfetched",
        "mailto:news@shared.test",
    ];
    let document = match kind {
        ClaimSourceKind::Sitemap => super::SourceDocument::Sitemap(Document::Entries {
            is_news: false,
            entries: raw_urls
                .iter()
                .map(|&loc| SitemapEntry {
                    loc: loc.to_owned(),
                    lastmod: claim_date,
                    ..SitemapEntry::loc("")
                })
                .collect(),
        }),
        ClaimSourceKind::Syndication => {
            super::SourceDocument::Syndication(Box::new(super::FeedRead {
                document: Some(FeedDocument {
                    entries: raw_urls
                        .iter()
                        .map(|&link| FeedEntry {
                            link: link.to_owned(),
                            updated_at: claim_date,
                        })
                        .collect(),
                    ..FeedDocument::default()
                }),
                headers: goodfetch_fetch_tier::SourceHeaders::default(),
            }))
        }
    };
    let plan = default_standing_source_plan(
        source_url,
        NOW,
        declared,
        RevisitPolicy::Every {
            interval: 86_400_000,
        },
        LastmodHint::Always,
    );

    let result = run_standing_source(
        &env,
        StandingSourceInput {
            source_seed,
            source_url,
            labels: label_map,
            visited: visited.into(),
            trusted_hosts: Vec::new(),
            document,
            plan,
        },
    );

    let Ended::SourceRead {
        brought_forward, ..
    } = result.ended
    else {
        panic!("expected SourceRead, got {:?}", result.ended);
    };
    assert_eq!(result.batch_counts, (0, 0, 1));
    let brought: BTreeMap<String, Option<u64>> = brought_forward
        .into_iter()
        .map(|item| (item.row.identity, item.row.next_visit_at))
        .collect();
    assert_eq!(
        brought,
        BTreeMap::from([
            (
                "https://shared.test/floor-clamped".to_owned(),
                Some(FLOOR_AT)
            ),
            (
                "https://shared.test/min-clamped".to_owned(),
                Some(1_200_000)
            ),
            ("https://shared.test/relative".to_owned(), Some(1_200_000)),
        ])
    );
    assert_eq!(
        result.next_visits.get("https://shared.test/never"),
        Some(&None)
    );
    assert_eq!(
        result
            .next_visits
            .get("https://shared.test/already-earlier"),
        Some(&Some(EARLIER_DUE))
    );
    assert_eq!(
        result.next_visits.get("https://shared.test/already-equal"),
        Some(&Some(EQUAL_DUE))
    );
    assert_eq!(
        result.next_visits.get("https://shared.test/unfetched"),
        Some(&Some(FAR_DUE))
    );
    assert!(
        !result
            .open_claims
            .contains_key("https://shared.test/unfetched")
    );
}

/// Syndication feed update claims open `ClaimKind::News` and bring revisits
/// forward regardless of `LastmodHint::Off` or host trust, and an unchanged
/// revisit increments `news_false_claims` without `<lastmod>` trust learning
/// (ADR 0139).
#[test]
fn syndication_update_claims_bring_forward_unlearned_and_count_news_false_claims() {
    use std::collections::BTreeMap;

    use goodfetch_frontier::lastmod_trust::{self, TrustThresholds};
    use goodfetch_frontier::sitemap::SitemapDate;
    use goodfetch_frontier::syndication::{FeedDocument, FeedEntry};
    use goodfetch_protocol::foxhound::continuous::{LastmodHint, RevisitPolicy};
    use goodfetch_protocol::foxhound::crawl::{LabelDeclaration, SitemapRule, SyndicationSeed};
    use goodfetch_protocol::foxhound::frontier::LinkPattern;

    const LAST_FETCHED: u64 = 1_000_000;
    const LATER_UPDATE: u64 = 1_500_000;
    const OLDER_UPDATE: u64 = 900_000;
    const NOW: u64 = 2_000_000;
    const FAR_DUE: u64 = 90_000_000;

    let env = TestEnv::new();
    let resolved = test_resolved_settings();
    let label_map = BTreeMap::from([("page".to_owned(), LabelDeclaration::default())]);
    let declared = Arc::new(
        crate::labels::Declared::of(&label_map, crate::labels::Fragments::default(), &resolved)
            .unwrap(),
    );
    let source_url = "https://feeds.test/rss.xml";
    let source_seed = Seed::Syndication(SyndicationSeed {
        syndication: source_url.to_owned(),
        rules: vec![SitemapRule {
            pattern: LinkPattern::glob("**"),
            label: "page".to_owned(),
        }],
    });
    let visited = [
        VisitedFixture {
            url: "https://feeds.test/updated",
            label: "page",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: None,
        },
        VisitedFixture {
            url: "https://feeds.test/stale",
            label: "page",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: None,
        },
        VisitedFixture {
            url: "https://feeds.test/undated",
            label: "page",
            last_fetched_at: Some(LAST_FETCHED),
            next_visit_at: Some(FAR_DUE),
            floor_at_ms: None,
        },
    ];
    let document = super::SourceDocument::Syndication(Box::new(super::FeedRead {
        document: Some(FeedDocument {
            entries: vec![
                FeedEntry {
                    link: "https://feeds.test/updated".to_owned(),
                    updated_at: Some(SitemapDate {
                        ms: LATER_UPDATE,
                        date_only: false,
                    }),
                },
                FeedEntry {
                    link: "https://feeds.test/stale".to_owned(),
                    updated_at: Some(SitemapDate {
                        ms: OLDER_UPDATE,
                        date_only: false,
                    }),
                },
                FeedEntry::link("https://feeds.test/undated"),
            ],
            ..FeedDocument::default()
        }),
        headers: goodfetch_fetch_tier::SourceHeaders::default(),
    }));
    let plan = default_standing_source_plan(
        source_url,
        NOW,
        declared,
        RevisitPolicy::Every {
            interval: 86_400_000,
        },
        LastmodHint::Off,
    );

    let result = run_standing_source(
        &env,
        StandingSourceInput {
            source_seed,
            source_url,
            labels: label_map,
            visited: visited.into(),
            trusted_hosts: Vec::new(),
            document,
            plan,
        },
    );

    let Ended::SourceRead {
        brought_forward,
        lastmod_generated,
        ..
    } = result.ended
    else {
        panic!("expected SourceRead, got {:?}", result.ended);
    };
    assert!(!lastmod_generated);
    assert_eq!(result.batch_counts, (0, 0, 1));
    assert_eq!(brought_forward.len(), 1);
    let updated_row = brought_forward[0].row.clone();
    assert_eq!(updated_row.identity, "https://feeds.test/updated");
    assert_eq!(updated_row.next_visit_at, Some(NOW));
    assert_eq!(
        result.next_visits.get("https://feeds.test/stale"),
        Some(&Some(FAR_DUE))
    );
    assert_eq!(
        result.next_visits.get("https://feeds.test/undated"),
        Some(&Some(FAR_DUE))
    );
    assert_eq!(
        result.open_claims,
        BTreeMap::from([("https://feeds.test/updated".to_owned(), "news".to_owned())])
    );

    // Judging the brought-forward revisit as unchanged counts one news false
    // claim for `feeds.test` without learning `<lastmod>` trust.
    let connection = Connection::open(env.folder().join("run.sqlite")).unwrap();
    let leased = work_items::lease(&connection, std::slice::from_ref(&updated_row.work_item))
        .unwrap()
        .pop()
        .expect("invariant: visited work item can be leased for revisit");
    let judge_outcome = Outcome {
        scored: goodfetch_session_pool::Changes::default(),
        chosen: None,
        revisit: Some(updated_row),
        touch_visited: false,
        claim_judgement: Some(super::ClaimJudgement {
            host: "feeds.test".to_owned(),
            domain_key: "feeds.test".to_owned(),
            changed: false,
            is_revisit: true,
            thresholds: TrustThresholds {
                min_claims: 1,
                min_precision: 0.5,
                window: 4,
            },
        }),
        discovered_feeds: None,
        warc_files: Vec::new(),
        ending: Ending::End {
            work_item: leased.crawl_request.id,
            lease_epoch: leased.lease_epoch,
            unsuccessful: Unsuccessful::Unchanged,
            ended_at: ended_at(),
        },
    };
    let written = judge_outcome.write_with_batch(&connection, false).unwrap();
    assert!(matches!(
        written.ended,
        Ended::Unsuccessful {
            ended: true,
            again: work_items::Again::Not,
            ..
        }
    ));
    let summary = lastmod_trust::summary(&connection).unwrap();
    assert_eq!(summary.trusted_hosts, Vec::<String>::new());
    assert_eq!(summary.hosts, Vec::new());
    assert_eq!(summary.news_false_claims.get("feeds.test"), Some(&1));
}
