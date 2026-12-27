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
        let (AttemptPlan::Sample(sampled), _) =
            choices.serve_attempt(label, "shop.test", &url, HttpFrom::Browser, now)
        else {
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
            read.serve_attempt(label, "shop.test", url, HttpFrom::Browser, NOW)
                .0,
            AttemptPlan::On(TierChoice {
                tier: FetchTier::Http,
                forced: None,
            })
        );
    }
}
