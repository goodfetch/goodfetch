//! The order a crawl's pending work items wait in, in the run file, on
//! real SQLite through the crash VFS (ADR 0060; TESTING.md, Model-based
//! tests and crashes in one process): requests of three domains come with
//! any priority and `forefront`, are leased each domain's next first, and
//! end done or back to pending, until the process crashes or the power
//! goes. Each step reads as the delivery loop does, through the run file's
//! readers beside its writer (ADR 0138): the requests not keyed yet
//! (`unkeyed`) after the write that added them, a domain's next
//! (`waiting`) before its lease, and whether any is pending
//! (`any_pending`) after every step, each seeing the writes acknowledged
//! before it. A reference lines each domain's requests up by hand; every
//! lease takes the one it puts next, and after the crash the file the next
//! process opens, its leases recovered and its per-domain queues filled
//! again as a resume fills them, admits each domain's requests in the
//! reference's order. 16 cases in the Quick suite and 256 in the Pre-merge
//! suite (`proptest_config`).
#![expect(
    clippy::disallowed_methods,
    reason = "the queues' readings may start from any moment (ADR 0059); its SQL statements are its own, on no Shared path (ADR 0140)"
)]

use goodfetch_protocol::point_in_time;
use std::collections::BTreeMap;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::admission::{Ended, Gate as _, Keys, Waiting};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::run_state::{BatchRows as _, BatchWriter, RunState, RunStateOptions};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_frontier::queue_position::PendingBound;
use goodfetch_frontier::sitemap::Document;
use goodfetch_frontier::{
    BOUNDS_TABLES, Bounds, Candidate, Declared, DomainKeys, DomainQueues, SCOPE_TABLES, Scope,
    VISITED_TABLES, admit, queue_position,
};
use goodfetch_protocol::foxhound::crawl::{SitemapRule, SitemapSeed};
use goodfetch_protocol::foxhound::frontier::{Enqueued, HttpMethod};
use goodfetch_protocol::foxhound::report::SitemapReport;
use goodfetch_test_support::{CrashKind, CrashVfs, TestEnv, after_crash};
use proptest::prelude::*;
use proptest::sample::Index;
use rstest::rstest;
use rusqlite::Connection;

use super::{Adding, Changed, Failure, TABLES, Unsuccessful};

mod queue_reads;

#[rstest]
#[case::punctuation("Az09!#$%&'*+-.^_`|~", None, None)]
#[case::empty("", Some("invalid_params"), Some("header_forbidden"))]
#[case::separator("x:y", Some("invalid_params"), Some("header_forbidden"))]
#[case::non_ascii("xé", Some("invalid_params"), Some("header_forbidden"))]
#[case::line_break("x\ny", Some("header_value_invalid"), Some("header_forbidden"))]
#[case::reserved_name("Host", Some("header_forbidden"), None)]
fn request_header_names_and_authorization_schemes_keep_their_own_refusals(
    #[case] token: &str,
    #[case] name_error: Option<&str>,
    #[case] scheme_error: Option<&str>,
) {
    use goodfetch_protocol::page::request::SecretHeader;

    let plain = BTreeMap::from([(token.to_owned(), "value".to_owned())]);
    let secret = BTreeMap::from([(
        "Authorization".to_owned(),
        SecretHeader::Value {
            prefix: Some(format!("{token} ")),
            placeholder: "api_token".to_owned(),
        },
    )]);

    let name = super::check_headers(&plain, &BTreeMap::new());
    let scheme = super::check_headers(&BTreeMap::new(), &secret);
    assert_eq!(name.err().map(|error| error.code()), name_error);
    assert_eq!(scheme.err().map(|error| error.code()), scheme_error);
}

/// The bound of each domain's queue after the crash, small so that a
/// queue drains and fills again from the run file.
const BOUND: usize = 2;

#[derive(Clone, Debug)]
enum Step {
    /// A request of one of three domains comes.
    Comes {
        domain: usize,
        priority: i64,
        forefront: bool,
    },
    /// The next pending request of a domain is leased.
    Lease(usize),
    /// A leased request ends, done or back to pending for a retry.
    Ends { attempt: Index, retried: bool },
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => (0_usize..3, -2_i64..=2, any::<bool>()).prop_map(|(domain, priority, forefront)| Step::Comes { domain, priority, forefront }),
        2 => (0_usize..3).prop_map(Step::Lease),
        2 => (any::<Index>(), any::<bool>()).prop_map(|(attempt, retried)| Step::Ends { attempt, retried }),
    ]
}

/// A request in the reference's line of its domain.
#[derive(Clone, Debug)]
struct Lined {
    url: String,
    priority: i64,
    forefront: bool,
    leased: bool,
}

/// Lines `request` up by hand: a `forefront` one in front of the line, any
/// other one behind the `forefront` ones and every one of its priority or
/// higher.
fn line_up(line: &mut Vec<Lined>, request: Lined) {
    let at = if request.forefront {
        0
    } else {
        line.iter()
            .position(|lined| !lined.forefront && lined.priority < request.priority)
            .unwrap_or(line.len())
    };
    line.insert(at, request);
}

fn domain_url(domain: usize, request: usize) -> String {
    format!("https://d{domain}.test/{request}")
}

/// The run file under test, on the crash VFS, and its writer.
struct Subject {
    runtime: tokio::runtime::Runtime,
    _env: TestEnv,
    vfs: CrashVfs,
    path: String,
    owner: TaskOwner,
    state: Option<RunState>,
    keys: DomainKeys,
}

impl Subject {
    fn open() -> Self {
        let env = TestEnv::new();
        let folder = env
            .folder()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .replace(' ', "-");
        let vfs = CrashVfs::register(&format!("order-{folder}"), env.seed()).unwrap();
        let runtime = goodfetch_test_support::runtime();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let path = env.folder().join("run.sqlite");
        let state = runtime
            .block_on(RunState::open(
                path.clone(),
                &RunStateOptions {
                    vfs: Some(vfs.name().to_owned()),
                    ..RunStateOptions::default()
                },
                vec![
                    TABLES,
                    goodfetch_engine::effect::TABLES,
                    goodfetch_dataset::TABLES,
                    VISITED_TABLES,
                    SCOPE_TABLES,
                    BOUNDS_TABLES,
                    goodfetch_frontier::RULES_TABLES,
                    goodfetch_frontier::revisit::TABLES,
                    goodfetch_frontier::payload::TABLES,
                    goodfetch_frontier::sitemap::TABLES,
                    goodfetch_frontier::syndication::TABLES,
                    goodfetch_frontier::trap_links::TABLES,
                ],
                1,
                &owner,
            ))
            .unwrap();
        // The Run's start, as the engine's commits it: the first synced
        // commit, which covers the opening's tables, committed unsynced
        // (#2117). A crash before it leaves no Run to resume.
        runtime
            .block_on(state.write(|connection| {
                connection
                    .execute(
                        "INSERT INTO run (run_id, kind, needs, caller, epoch, inputs, lifecycle, started_at)
                         VALUES ('order', 'crawl', 'foxhound', 'os_user', 1, '{}', 'running', '2026-01-05T09:00:00Z')",
                        [],
                    )
                    .map(drop)
            }))
            .unwrap();
        Self {
            runtime,
            _env: env,
            vfs,
            path: path.to_string_lossy().into_owned(),
            owner,
            state: Some(state),
            keys: DomainKeys::default(),
        }
    }

    fn write<T: Send + 'static>(
        &self,
        write: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> T {
        let state = self
            .state
            .clone()
            .expect("invariant: the writer is open until the crash");
        self.runtime.block_on(state.write(write)).unwrap()
    }

    /// Reads the run file's committed state as the delivery loop does,
    /// through its readers, beside the writer.
    fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> T {
        let state = self
            .state
            .clone()
            .expect("invariant: the writer is open until the crash");
        self.runtime.block_on(state.read(read)).unwrap()
    }

    /// Whether any request is pending, as the delivery loop asks when idle.
    fn any_pending(&self) -> bool {
        !self
            .read(|connection| super::pending(connection, 1))
            .is_empty()
    }

    /// Adds a request of `url`, then reads the requests not keyed yet and
    /// keys them, as the delivery does.
    fn comes(&self, url: String, priority: i64, forefront: bool) {
        let key = self.keys.key(&url);
        self.write(move |connection| {
            let get = HttpMethod::get();
            let declared = Declared {
                method: &get,
                body: None,
                key: None,
                keeps_fragment: false,
            };
            admit(
                connection,
                &goodfetch_frontier::Invariants::new(Scope::default(), Bounds::read(connection)?)
                    .unwrap(),
                &Policy::new(&["*"], &[] as &[&str]).unwrap(),
                Candidate::Seed {
                    url: &url,
                    declared,
                },
                |request| {
                    super::admission::add(
                        connection,
                        &mut super::Positions::of(connection)?,
                        request,
                        Adding {
                            method: &get,
                            body: None,
                            headers: None,
                            secret_headers: None,
                            label: "page",
                            payload: None,
                            priority,
                            forefront,
                            depth: 0,
                            attempts: 0,
                            retried_from: 0,
                            initial_interval_ms: None,
                        },
                    )
                },
            )
            .map(drop)
        });
        let keys: Vec<(String, String)> = self
            .read(|connection| queue_position::unkeyed(connection, usize::MAX))
            .into_iter()
            .map(|(_, waiting)| (waiting.id, key.clone()))
            .collect();
        assert_eq!(
            keys.len(),
            1,
            "the request just added is read not keyed yet"
        );
        self.write(move |connection| super::DomainKeys(keys).write(&BatchWriter::over(connection)));
    }

    /// Leases the next pending request of `url`'s domain, as its queue fills
    /// from the run file: its URL, ID and lease epoch.
    fn lease(&self, url: &str) -> Option<(String, String, u64)> {
        let key = self.keys.key(url);
        let next: Vec<String> = self
            .read(move |connection| {
                queue_position::waiting(connection, Some(key.as_str()), PendingBound::PerDomain(1))
            })
            .into_iter()
            .map(|waiting| waiting.id)
            .collect();
        self.write(move |connection| {
            Ok(super::lease(connection, &next)?
                .into_iter()
                .next()
                .map(|leased| {
                    (
                        leased.crawl_request.url,
                        leased.crawl_request.id,
                        leased.lease_epoch,
                    )
                }))
        })
    }

    /// Ends the attempt of `id` under `lease_epoch`, done or retried.
    fn ends(&self, id: String, lease_epoch: u64, retried: bool) {
        self.write(move |connection| {
            let ended_at = point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap();
            if retried {
                super::end(
                    connection,
                    &id,
                    lease_epoch,
                    Unsuccessful::Retried(Failure {
                        code: "response_unavailable".to_owned(),
                        message: "a 503".to_owned(),
                        details: serde_json::Map::new(),
                    }),
                    ended_at,
                    &mut Changed::default(),
                )
            } else {
                let mut records = goodfetch_dataset::Checked::default();
                super::commit_counting(
                    connection,
                    &id,
                    lease_epoch,
                    super::Committed {
                        records: &mut records,
                        fetched: &super::Fetched::default(),
                        record_fields: &[],
                        masks: &goodfetch_engine::mask::Masks::new(),
                        ended_at,
                        not_added: &[],
                        work: &goodfetch_counted_work::CountedWork::default(),
                        keeps_records: true,
                        indexes_records: true,
                        clean_up_rules: &super::CleanUpRules::default(),
                        yield_policy: None,
                    },
                    &mut Changed::default(),
                )
                .map(|bytes| bytes.is_some())
            }
        });
    }

    /// Crashes, then opens the file the next process opens, recovers its
    /// leases and admits every pending request through per-domain queues
    /// filled as a resume fills them: each domain's URLs in admission order.
    fn crash_and_resume(mut self, kind: CrashKind) -> BTreeMap<String, Vec<String>> {
        self.vfs.crash(kind);
        self.state = None;
        self.runtime.block_on(self.owner.wait());
        let connection = after_crash(&self.vfs, &self.path).unwrap();
        let lost = Failure::new("handler_lost", "the handler was lost");
        let at = point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap();
        super::recover_leases(&connection, &lost, u32::MAX, at, &mut Changed::default()).unwrap();
        let now = tokio::time::Instant::now();
        let mut queues = DomainQueues::new(DomainKeys::default(), BOUND, Entropy::seeded(1));
        for waiting in
            queue_position::waiting(&connection, None, PendingBound::PerDomain(BOUND)).unwrap()
        {
            queues.enqueue(waiting);
        }
        let mut admitted: BTreeMap<String, Vec<String>> = BTreeMap::new();
        while let Some(next) = queues.admit(now) {
            let leased = super::lease(&connection, &[next.id]).unwrap();
            queues.ended(&next.key, now, Ended::Done);
            for leased in leased {
                admitted
                    .entry(next.key.clone())
                    .or_default()
                    .push(leased.crawl_request.url);
            }
            if next.refill.needed() {
                for waiting in queue_position::waiting(
                    &connection,
                    Some(next.key.as_str()),
                    PendingBound::PerDomain(BOUND),
                )
                .unwrap()
                {
                    queues.enqueue(waiting);
                }
            }
        }
        admitted
    }
}

/// What a sitemap seed's admission and its sitemap's read did, each in a
/// job of its own.
struct SitemapRead {
    /// The entries the read added, keyed.
    keyed: Vec<Waiting>,
    /// The URLs of the work items no job keyed.
    unkeyed: Vec<String>,
    /// What the seed's admission, then its sitemap's read, answered that
    /// they changed of the crawl's requests by state.
    changed: [Changed; 2],
}

#[derive(Clone, Copy)]
enum PendingRead {
    Added,
    Unkeyed,
    Waiting(Option<&'static str>),
}

#[rstest]
#[case::same_transaction(PendingRead::Added)]
#[case::keying(PendingRead::Unkeyed)]
#[case::all_queues(PendingRead::Waiting(None))]
#[case::one_domain(PendingRead::Waiting(Some("shop.test")))]
fn an_empty_page_label_does_not_make_a_request_a_source(#[case] read: PendingRead) {
    let subject = Subject::open();
    let lane = subject.write(move |connection| {
        let keys = Keys::new(|_| "shop.test".to_owned());
        let mut positions = match read {
            PendingRead::Unkeyed => super::Positions::of(connection)?,
            _ => super::Positions::keying(connection, keys)?,
        };
        super::admission::add(
            connection,
            &mut positions,
            &goodfetch_frontier::Url::parse("https://shop.test/empty-label").unwrap(),
            Adding {
                method: &HttpMethod::get(),
                headers: None,
                secret_headers: None,
                body: None,
                label: "",
                payload: None,
                priority: 10,
                forefront: false,
                depth: 0,
                attempts: 0,
                retried_from: 0,
                initial_interval_ms: None,
            },
        )?;
        let added = Changed::default().adds(&mut positions);
        Ok(match read {
            PendingRead::Added => super::leasable_added(connection, &added)?[0].waiting.lane,
            PendingRead::Unkeyed => queue_position::unkeyed(connection, 1)?[0].1.lane,
            PendingRead::Waiting(domain) => {
                queue_position::waiting(connection, domain, PendingBound::PerDomain(1))?[0].lane
            }
        })
    });
    assert_eq!(lane, goodfetch_frontier::LANE_FIRST_VISIT);
}

/// Admits the sitemap seed `https://shop.test/sitemap.xml`, leases its
/// fetch and reads its sitemap, which lists two pages.
fn sitemap_read() -> SitemapRead {
    let subject = Subject::open();
    subject.write(|connection| {
        let invariants =
            goodfetch_frontier::Invariants::new(Scope::default(), Bounds::read(connection)?)
                .unwrap();
        let policy = Policy::new(&["*"], &[] as &[&str]).unwrap();
        let keys = Keys::new(|_| "shop.test".to_owned());
        let seed = SitemapSeed {
            sitemap: "https://shop.test/sitemap.xml".to_owned(),
            rules: vec![SitemapRule {
                pattern: "https://shop.test/**".into(),
                label: "page".to_owned(),
            }],
        };
        invariants.know_sitemap_rules(&seed.rules).unwrap();
        let mut positions = super::Positions::keying(connection, keys.clone())?;
        let added = super::admission::admit_sitemap_seed(
            connection,
            &mut positions,
            &invariants,
            &policy,
            &seed,
        )?;
        let Enqueued::Added { id: fetch, .. } = added else {
            panic!("the sitemap seed was not added: {added:?}");
        };
        let mut seeded = Changed::default();
        seeded.adds(&mut positions);
        let seeded = seeded.with_sitemaps(connection)?;
        let leased = super::lease(connection, std::slice::from_ref(&fetch))?;
        let mut read = Changed::default();
        let work = CountedWork::default();
        let (keyed, _outcome) = super::read_sitemap(
            connection,
            super::SourceReadContext {
                invariants: &invariants,
                policy: &policy,
                attempt: super::AttemptKey::new(fetch.as_str(), leased[0].lease_epoch),
                options: goodfetch_frontier::sitemap::ReadOptions::default(),
                keys: &keys,
                work: &work,
            },
            &Document::Entries {
                entries: vec![
                    goodfetch_frontier::sitemap::SitemapEntry::loc("https://shop.test/a"),
                    goodfetch_frontier::sitemap::SitemapEntry::loc("https://shop.test/b"),
                ],
                is_news: false,
            },
            &super::SitemapHintPolicy::default(),
            &mut read,
        )?
        .expect("the fetch's lease holds");
        let unkeyed: Vec<String> = queue_position::unkeyed(connection, usize::MAX)?
            .into_iter()
            .map(|(url, _)| url)
            .collect();
        Ok(SitemapRead {
            keyed: super::leasable_added(connection, &keyed)?
                .into_iter()
                .map(|added| added.waiting)
                .collect(),
            unkeyed,
            changed: [seeded, read.with_sitemaps(connection)?],
        })
    })
}

/// A sitemap's read keys each entry it adds as it adds it, in its fetch's
/// outcome's one job, and answers them keyed for their domains' queues:
/// none of them waits for a write of its key (#2167).
#[test]
fn a_sitemaps_read_keys_each_entry_it_adds_in_its_own_job() {
    let SitemapRead { keyed, unkeyed, .. } = sitemap_read();

    assert_eq!(
        keyed
            .iter()
            .map(|waiting| waiting.key.as_str())
            .collect::<Vec<_>>(),
        ["shop.test", "shop.test"]
    );
    assert_eq!(unkeyed, Vec::<String>::new());
}

/// A sitemap seed's admission and its sitemap's read each answer what
/// they changed of the crawl's requests by state, for the crawl's Run
/// state to count with no read of the run file (#2167): the admission
/// added the seed's fetch, the read ended it, under no ending, and added
/// its two entries, and each read the seed's report as it left it.
#[test]
fn a_sitemap_seeds_admission_and_its_sitemaps_read_answer_what_they_changed() {
    let [seeded, read] = sitemap_read().changed;
    let report = |read, added| SitemapReport {
        seed: "https://shop.test/sitemap.xml".to_owned(),
        read,
        failed: 0,
        failures: Vec::new(),
        added,
        not_added: 0,
        not_added_by_reason: Vec::new(),
    };

    assert_eq!(
        (seeded, read),
        (
            Changed {
                added: 1,
                sitemap_seed: true,
                sitemaps: Some(vec![report(0, 0)]),
                ..Changed::default()
            },
            Changed {
                added: 2,
                fetches_ended: 1,
                sitemaps: Some(vec![report(1, 2)]),
                sources: Some(Vec::new()),
                ..Changed::default()
            },
        )
    );
}

proptest! {
    #![proptest_config(goodfetch_test_support::proptest_config())]

    /// Covers: story:6-215
    #[test]
    fn pending_requests_keep_their_order_in_each_domain_through_a_crash_and_a_resume(
        steps in proptest::collection::vec(step(), 1..40),
        crash in prop_oneof![Just(CrashKind::Process), Just(CrashKind::PowerCut)],
    ) {
        let subject = Subject::open();
        let mut lines: [Vec<Lined>; 3] = Default::default();
        let mut attempts: Vec<(usize, String, String, u64)> = Vec::new();
        for (request, step) in steps.into_iter().enumerate() {
            match step {
                Step::Comes { domain, priority, forefront } => {
                    let url = domain_url(domain, request);
                    subject.comes(url.clone(), priority, forefront);
                    line_up(&mut lines[domain], Lined { url, priority, forefront, leased: false });
                }
                Step::Lease(domain) => {
                    let leased = subject.lease(&domain_url(domain, 0));
                    let next = lines[domain].iter_mut().find(|lined| !lined.leased);
                    prop_assert_eq!(
                        leased.as_ref().map(|(url, _, _)| url),
                        next.as_ref().map(|lined| &lined.url)
                    );
                    if let (Some((url, id, epoch)), Some(next)) = (leased, next) {
                        next.leased = true;
                        attempts.push((domain, url, id, epoch));
                    }
                }
                Step::Ends { attempt, retried } => {
                    if attempts.is_empty() {
                        continue;
                    }
                    let (domain, url, id, epoch) = attempts.remove(attempt.index(attempts.len()));
                    subject.ends(id, epoch, retried);
                    let lined = lines[domain].iter().position(|lined| lined.url == url).unwrap();
                    if retried {
                        lines[domain][lined].leased = false;
                    } else {
                        lines[domain].remove(lined);
                    }
                }
            }
            let pending = lines.iter().flatten().any(|lined| !lined.leased);
            prop_assert_eq!(subject.any_pending(), pending);
        }

        let admitted = subject.crash_and_resume(crash);

        let expected: BTreeMap<String, Vec<String>> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| !line.is_empty())
            .map(|(domain, line)| {
                (format!("d{domain}.test"), line.iter().map(|lined| lined.url.clone()).collect())
            })
            .collect();
        prop_assert_eq!(admitted, expected);
    }
}

/// Regression for `#249` (`P20`) and `#4475`:
/// 1. `export_domains` is read-only and leaves pending `work_items`,
///    `payloads`, `visited`, `partition_domain_state`, and `request_counts`
///    intact pre-RPC.
/// 2. `remove_drained_domain` deletes pending rows & attached state, decodes
///    `o.outcome` JSON to decrement only the handed-off domain's exact
///    `(kind, name)` row in `request_counts`, and returns deleted pending
///    identities so `forget_visited` evicts them from `UnwrittenVisits`.
/// 3. `install_domain_handoff` computes canonical `visited.identity` (POST body
///    SHA-256 and declared `key:`) via `Key::of` + `Fixed::of`.
///
/// Covers: story:3-118
#[test]
fn handoff_preserves_request_counts_canonical_identity_and_evicts_unwritten_visits() {
    use goodfetch_frontier::canonical_identity;
    use goodfetch_protocol::foxhound::block::BlockCause;
    use goodfetch_protocol::foxhound::frontier::HttpBody;
    use goodfetch_protocol::foxhound::outcomes::SkipReason;

    let conn = Connection::open_in_memory().unwrap();
    for tables in [
        TABLES,
        VISITED_TABLES,
        SCOPE_TABLES,
        BOUNDS_TABLES,
        goodfetch_frontier::sitemap::TABLES,
        goodfetch_frontier::syndication::TABLES,
        goodfetch_frontier::trap_links::TABLES,
        goodfetch_frontier::payload::TABLES,
    ] {
        for stmt in tables.statements {
            conn.execute_batch(stmt).unwrap();
        }
    }

    let frontier =
        goodfetch_frontier::Invariants::new(Scope::default(), Bounds::default()).unwrap();
    let metrics = goodfetch_engine::metrics::Metrics::none();
    let _unwritten = frontier.hold_unwritten(
        goodfetch_frontier::SharedBudget::new(1024 * 1024),
        || 0,
        &metrics,
        Entropy::seeded(1),
    );
    let invariants = crate::invariants::Invariants::new(
        frontier,
        goodfetch_frontier::payload::PayloadRules::read(&conn).unwrap(),
        crate::labels::Fragments::default(),
    );

    let mut positions = super::Positions::of(&conn).unwrap();
    let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(100);
    let mut changed = Changed::default();

    // Add 1 skipped (`duplicate`) on moving.test, 1 skipped (`handler`) on
    // kept.test, and 1 blocked (`challenge`) on kept.test.
    let moving_skip_url = goodfetch_frontier::Url::parse("https://moving.test/dup").unwrap();
    let moving_skip_id = super::admission::add(
        &conn,
        &mut positions,
        &moving_skip_url,
        Adding {
            method: &HttpMethod::get(),
            headers: None,
            secret_headers: None,
            body: None,
            label: "page",
            payload: None,
            priority: 0,
            forefront: false,
            depth: 0,
            attempts: 0,
            retried_from: 0,
            initial_interval_ms: None,
        },
    )
    .unwrap();
    conn.execute(
        "UPDATE work_items SET domain_key = 'moving.test', status = 'leased', lease_epoch = 1 WHERE id = ?1",
        [moving_skip_id.as_str()],
    )
    .unwrap();
    super::end(
        &conn,
        &moving_skip_id,
        1,
        Unsuccessful::Skipped {
            reason: SkipReason::Duplicate,
            message: None,
        },
        now,
        &mut changed,
    )
    .unwrap();

    let kept_skip_url = goodfetch_frontier::Url::parse("https://kept.test/skip").unwrap();
    let kept_skip_id = super::admission::add(
        &conn,
        &mut positions,
        &kept_skip_url,
        Adding {
            method: &HttpMethod::get(),
            headers: None,
            secret_headers: None,
            body: None,
            label: "page",
            payload: None,
            priority: 0,
            forefront: false,
            depth: 0,
            attempts: 0,
            retried_from: 0,
            initial_interval_ms: None,
        },
    )
    .unwrap();
    conn.execute(
        "UPDATE work_items SET domain_key = 'kept.test', status = 'leased', lease_epoch = 1 WHERE id = ?1",
        [kept_skip_id.as_str()],
    )
    .unwrap();
    super::end(
        &conn,
        &kept_skip_id,
        1,
        Unsuccessful::Skipped {
            reason: SkipReason::Handler,
            message: Some("keep".to_owned()),
        },
        now,
        &mut changed,
    )
    .unwrap();

    let kept_block_url = goodfetch_frontier::Url::parse("https://kept.test/wall").unwrap();
    let kept_block_id = super::admission::add(
        &conn,
        &mut positions,
        &kept_block_url,
        Adding {
            method: &HttpMethod::get(),
            headers: None,
            secret_headers: None,
            body: None,
            label: "page",
            payload: None,
            priority: 0,
            forefront: false,
            depth: 0,
            attempts: 0,
            retried_from: 0,
            initial_interval_ms: None,
        },
    )
    .unwrap();
    conn.execute(
        "UPDATE work_items SET domain_key = 'kept.test', status = 'leased', lease_epoch = 1 WHERE id = ?1",
        [kept_block_id.as_str()],
    )
    .unwrap();
    super::end(
        &conn,
        &kept_block_id,
        1,
        Unsuccessful::Blocked(BlockCause::Challenge),
        now,
        &mut changed,
    )
    .unwrap();

    // Add a pending POST request with body + a pending request with declared key
    // on `moving.test`, and note them in `UnwrittenVisits`.
    let post_url = goodfetch_frontier::Url::parse("https://moving.test/submit#frag").unwrap();
    let post_body = HttpBody::new(b"hello=world".to_vec());
    let post_method = HttpMethod::parse("POST").unwrap();
    let post_id = super::admission::add(
        &conn,
        &mut positions,
        &post_url,
        Adding {
            method: &post_method,
            headers: None,
            secret_headers: None,
            body: Some(&post_body),
            label: "page",
            payload: None,
            priority: 0,
            forefront: false,
            depth: 0,
            attempts: 0,
            retried_from: 0,
            initial_interval_ms: None,
        },
    )
    .unwrap();
    conn.execute(
        "UPDATE work_items SET domain_key = 'moving.test' WHERE id = ?1",
        [post_id.as_str()],
    )
    .unwrap();
    let expected_post_identity = canonical_identity(
        &post_url,
        Declared {
            method: &post_method,
            body: Some(post_body.bytes()),
            key: None,
            keeps_fragment: false,
        },
    );
    conn.execute(
        "INSERT INTO visited (identity, crawl_request) VALUES (?1, ?2)",
        (expected_post_identity.as_str(), post_id.as_str()),
    )
    .unwrap();

    let keyed_url = goodfetch_frontier::Url::parse("https://moving.test/custom").unwrap();
    let keyed_id = super::admission::add(
        &conn,
        &mut positions,
        &keyed_url,
        Adding {
            method: &HttpMethod::get(),
            headers: None,
            secret_headers: None,
            body: None,
            label: "page",
            payload: None,
            priority: 0,
            forefront: false,
            depth: 0,
            attempts: 0,
            retried_from: 0,
            initial_interval_ms: None,
        },
    )
    .unwrap();
    conn.execute(
        "UPDATE work_items SET domain_key = 'moving.test' WHERE id = ?1",
        [keyed_id.as_str()],
    )
    .unwrap();
    let expected_declared_identity = canonical_identity(
        &keyed_url,
        Declared {
            method: &HttpMethod::get(),
            body: None,
            key: Some("custom-k1"),
            keeps_fragment: false,
        },
    );
    conn.execute(
        "INSERT INTO visited (identity, crawl_request) VALUES (?1, ?2)",
        (expected_declared_identity.as_str(), keyed_id.as_str()),
    )
    .unwrap();
    invariants
        .frontier()
        .unwritten()
        .unwrap()
        .note_transferred_visits(&[
            expected_post_identity.clone(),
            expected_declared_identity.clone(),
        ]);

    // Export `moving.test` read-only (#4475): zero rows deleted pre-RPC.
    let snapshots = super::export_domains(&conn, &["moving.test".to_owned()]).unwrap();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].pending.len(), 2);
    assert_eq!(snapshots[0].pending[1].key.as_deref(), Some("custom-k1"));
    let pending_before_commit: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM work_items WHERE domain_key = 'moving.test' AND status = 'pending'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        pending_before_commit, 2,
        "export_domains must leave pending work_items intact pre-RPC"
    );
    let visited_before_commit: i64 = conn
        .query_row("SELECT COUNT(*) FROM visited", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        visited_before_commit, 2,
        "export_domains must leave pending visited rows intact pre-RPC"
    );

    // Post-ack removal deletes pending rows, decrements request_counts, and
    // evicts deleted pending visits from `UnwrittenVisits`.
    let drained = super::remove_drained_domain(&conn, "moving.test").unwrap();
    assert_eq!(drained.tally_delta.deleted_pending, 2);
    invariants
        .frontier()
        .forget_visited(&drained.deleted_pending_visits);

    // 1. Exact request_counts preserved for `kept.test`, decremented for `moving.test`.
    let counts: BTreeMap<(String, String), i64> = conn
        .prepare("SELECT kind, name, count FROM request_counts")
        .unwrap()
        .query_map([], |r| {
            Ok((
                (r.get::<_, String>(0)?, r.get::<_, String>(1)?),
                r.get::<_, i64>(2)?,
            ))
        })
        .unwrap()
        .flatten()
        .collect();
    assert!(
        !counts.contains_key(&("skipped".to_owned(), "duplicate".to_owned())),
        "{counts:?}"
    );
    assert_eq!(
        counts.get(&("skipped".to_owned(), "handler".to_owned())),
        Some(&1),
        "{counts:?}"
    );
    assert_eq!(
        counts.get(&("blocked".to_owned(), "challenge".to_owned())),
        Some(&1),
        "{counts:?}"
    );

    // 2. Deleted pending visits were evicted from `UnwrittenVisits`, so re-installing
    //    `moving.test` back onto the same Partition succeeds with canonical identities!
    let mut dst_positions =
        super::Positions::committing(&conn, Some(Keys::new(|_| "moving.test".to_owned()))).unwrap();
    let installed =
        super::install_domain_handoff(&conn, &mut dst_positions, &invariants, &snapshots[0])
            .unwrap();
    assert_eq!(
        installed.added.len(),
        2,
        "both pending items must install with canonical identities"
    );
    let visited: std::collections::BTreeSet<String> = conn
        .prepare("SELECT identity FROM visited")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .flatten()
        .collect();
    assert!(
        visited.contains(&expected_post_identity),
        "POST body SHA-256 identity missing: {visited:?}"
    );
    assert!(
        visited.contains(&expected_declared_identity),
        "declared key: identity missing: {visited:?}"
    );
}

/// Regression for #4500: transferred `visited` rows store `handoff:<domain_key>`
/// with a partial index so 2nd-hop handoffs preserve `key:<declared>` and
/// custom `crawl.domain_keys` visits without substring matching or full scans,
/// and `distinct_domains` discovers visited-only transferred domains.
#[test]
fn second_hop_handoff_preserves_declared_key_and_custom_domain_key_visits() {
    let conn = Connection::open_in_memory().unwrap();
    for tables in [
        TABLES,
        VISITED_TABLES,
        SCOPE_TABLES,
        BOUNDS_TABLES,
        goodfetch_frontier::sitemap::TABLES,
        goodfetch_frontier::syndication::TABLES,
        goodfetch_frontier::trap_links::TABLES,
        goodfetch_frontier::payload::TABLES,
    ] {
        for stmt in tables.statements {
            conn.execute_batch(stmt).unwrap();
        }
    }
    let frontier =
        goodfetch_frontier::Invariants::new(Scope::default(), Bounds::default()).unwrap();
    let invariants = crate::invariants::Invariants::new(
        frontier,
        goodfetch_frontier::payload::PayloadRules::read(&conn).unwrap(),
        crate::labels::Fragments::default(),
    );
    let mut positions = super::Positions::of(&conn).unwrap();

    // Hop 1 install: opaque `key:` identity and custom `domain_keys` URL whose
    // text does not contain the domain key `"custom-group"`.
    let snap_custom = crate::partition::DomainHandoffSnapshot {
        domain_key: "custom-group".to_owned(),
        pending: Vec::new(),
        seen_fingerprints: vec![
            "key:opaque-record-42".to_owned(),
            "https://sub.example.org/item".to_owned(),
        ],
        domain_state: BTreeMap::new(),
        useful_identities: Vec::new(),
        scope_seeds: Vec::new(),
    };
    let snap_other = crate::partition::DomainHandoffSnapshot {
        domain_key: "other-group".to_owned(),
        pending: Vec::new(),
        seen_fingerprints: vec!["key:other-99".to_owned()],
        domain_state: BTreeMap::new(),
        useful_identities: Vec::new(),
        scope_seeds: Vec::new(),
    };
    super::install_domain_handoff(&conn, &mut positions, &invariants, &snap_custom).unwrap();
    super::install_domain_handoff(&conn, &mut positions, &invariants, &snap_other).unwrap();

    // Visited-only transferred domains must be discovered on hop 2.
    let domains = super::distinct_domains(&conn).unwrap();
    assert_eq!(
        domains,
        vec!["custom-group".to_owned(), "other-group".to_owned()],
        "distinct_domains must include visited-only transferred domains"
    );

    // Hop 2 export must preserve both opaque `key:` and custom-domain-key visits
    // without leaking `other-group`.
    let exported = super::export_domains(&conn, &["custom-group".to_owned()]).unwrap();
    assert_eq!(exported.len(), 1);
    assert_eq!(
        exported[0].seen_fingerprints,
        vec![
            "https://sub.example.org/item".to_owned(),
            "key:opaque-record-42".to_owned(),
        ]
    );

    // Partial index must be used by SQLite query planner (no full scan) for
    // both `collect_domain_seen_fingerprints` and `distinct_handoff_visited_domains`.
    for query in [
        "EXPLAIN QUERY PLAN SELECT identity FROM visited WHERE crawl_request >= 'handoff:' AND crawl_request < 'handoff;' AND crawl_request = 'handoff:custom-group'",
        "EXPLAIN QUERY PLAN SELECT DISTINCT substr(crawl_request, 9) FROM visited WHERE crawl_request >= 'handoff:' AND crawl_request < 'handoff;' AND length(crawl_request) > 8",
    ] {
        let plan: Vec<String> = conn
            .prepare(query)
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(
            plan.iter()
                .any(|line| line.contains("visited_by_handoff_domain")),
            "expected partial index visited_by_handoff_domain in query plan for `{query}`, got {plan:?}"
        );
    }
}

/// Regression for #4502: `install_domain_handoff` persists a durable
/// `__goodfetch_held_incoming` sentinel in `partition_domain_state` inside the
/// same transaction as the snapshot install, `Invariants::read` restores it on
/// `run.resume`, user exports and `distinct_domains` ignore the sentinel, and
/// `clear_held_incoming_domains` removes it upon activation.
#[test]
fn install_domain_handoff_persists_held_incoming_fence_across_resume() {
    let conn = Connection::open_in_memory().unwrap();
    for tables in [
        TABLES,
        VISITED_TABLES,
        SCOPE_TABLES,
        BOUNDS_TABLES,
        goodfetch_frontier::sitemap::TABLES,
        goodfetch_frontier::syndication::TABLES,
        goodfetch_frontier::trap_links::TABLES,
        goodfetch_frontier::payload::TABLES,
        crate::labels::TABLES,
    ] {
        for stmt in tables.statements {
            conn.execute_batch(stmt).unwrap();
        }
    }

    let frontier =
        goodfetch_frontier::Invariants::new(Scope::default(), Bounds::default()).unwrap();
    let invariants = crate::invariants::Invariants::new(
        frontier,
        goodfetch_frontier::payload::PayloadRules::read(&conn).unwrap(),
        crate::labels::Fragments::default(),
    );
    invariants.record(&conn).unwrap();
    let mut positions = super::Positions::of(&conn).unwrap();

    let mut domain_state = BTreeMap::new();
    domain_state.insert(
        "wall_allowance".to_owned(),
        serde_json::json!({ "refetch_stopped": true }),
    );
    let snapshot = crate::partition::DomainHandoffSnapshot {
        domain_key: "held.test".to_owned(),
        pending: vec![crate::partition::TransferredCrawlRequest {
            url: "https://held.test/page-1".to_owned(),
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
        }],
        seen_fingerprints: Vec::new(),
        domain_state,
        useful_identities: Vec::new(),
        scope_seeds: Vec::new(),
    };
    super::install_domain_handoff(&conn, &mut positions, &invariants, &snapshot).unwrap();

    // Exported user domain_state must NOT include the internal sentinel area.
    let exported = super::export_domains(&conn, &["held.test".to_owned()]).unwrap();
    assert_eq!(exported.len(), 1);
    assert_eq!(
        exported[0].domain_state.keys().cloned().collect::<Vec<_>>(),
        vec!["wall_allowance".to_owned()]
    );

    // Simulated `run.resume`: brand-new Invariants::read must restore `held.test`.
    let resumed =
        crate::invariants::Invariants::read(&conn, crate::labels::Fragments::default()).unwrap();
    assert!(resumed.has_held_incoming());
    assert!(resumed.is_held_incoming("held.test"));
    assert_eq!(
        resumed.held_incoming_domains(),
        vec!["held.test".to_owned()]
    );

    // Activation clears the durable sentinel so a later resume does not re-fence.
    crate::partition::clear_held_incoming_domains(&conn, &["held.test".to_owned()]).unwrap();
    let resumed_fences = resumed.claim_actor_fences().unwrap();
    assert!(
        resumed.claim_actor_fences().is_none(),
        "ActorFences must be single-owner per Invariants instance"
    );
    resumed_fences.clear_held_incoming(&["held.test".to_owned()]);
    assert!(!resumed.has_held_incoming());
    let resumed_after_clear =
        crate::invariants::Invariants::read(&conn, crate::labels::Fragments::default()).unwrap();
    assert!(!resumed_after_clear.has_held_incoming());
}

/// Regression for #4475 / #4502 (Disprove #2 & #3): `mark_draining_out_domain`
/// persists `__goodfetch_draining_out` in `partition_domain_state`,
/// `Invariants::read` restores it on `run.resume`, user exports and
/// `distinct_domains` ignore it, `clear_draining_out_domains` removes it on
/// rollback, and `remove_drained_domain` removes it atomically on commit.
#[test]
fn draining_out_sentinel_persists_across_resume_and_clears_on_rollback_or_commit() {
    let conn = Connection::open_in_memory().unwrap();
    for tables in [
        TABLES,
        VISITED_TABLES,
        SCOPE_TABLES,
        BOUNDS_TABLES,
        goodfetch_frontier::sitemap::TABLES,
        goodfetch_frontier::syndication::TABLES,
        goodfetch_frontier::trap_links::TABLES,
        goodfetch_frontier::payload::TABLES,
        crate::labels::TABLES,
    ] {
        for stmt in tables.statements {
            conn.execute_batch(stmt).unwrap();
        }
    }

    let frontier =
        goodfetch_frontier::Invariants::new(Scope::default(), Bounds::default()).unwrap();
    let invariants = crate::invariants::Invariants::new(
        frontier,
        goodfetch_frontier::payload::PayloadRules::read(&conn).unwrap(),
        crate::labels::Fragments::default(),
    );
    invariants.record(&conn).unwrap();

    crate::partition::mark_draining_out_domain(&conn, "drain.test").unwrap();
    assert!(
        super::distinct_domains(&conn).unwrap().is_empty(),
        "__goodfetch_draining_out sentinel must not appear in distinct_domains"
    );
    let resumed =
        crate::invariants::Invariants::read(&conn, crate::labels::Fragments::default()).unwrap();
    assert!(resumed.has_draining_out());
    assert!(resumed.is_draining_out("drain.test"));
    assert_eq!(
        resumed.draining_out_domains(),
        vec!["drain.test".to_owned()]
    );

    // Rollback clears the durable sentinel.
    crate::partition::clear_draining_out_domains(&conn, &["drain.test".to_owned()]).unwrap();
    let resumed_fences = resumed.claim_actor_fences().unwrap();
    resumed_fences.clear_draining_out(&["drain.test".to_owned()]);
    assert!(!resumed.has_draining_out());
    let after_rollback =
        crate::invariants::Invariants::read(&conn, crate::labels::Fragments::default()).unwrap();
    assert!(!after_rollback.has_draining_out());

    // Re-mark and verify `remove_drained_domain` removes it atomically.
    crate::partition::mark_draining_out_domain(&conn, "drain.test").unwrap();
    let _ = super::remove_drained_domain(&conn, "drain.test").unwrap();
    let after_commit =
        crate::invariants::Invariants::read(&conn, crate::labels::Fragments::default()).unwrap();
    assert!(!after_commit.has_draining_out());
}

fn open_handoff_purge_fixture() -> (Connection, crate::invariants::Invariants) {
    let conn = Connection::open_in_memory().unwrap();
    for stmt in [
        TABLES.statements,
        VISITED_TABLES.statements,
        SCOPE_TABLES.statements,
        BOUNDS_TABLES.statements,
        goodfetch_frontier::sitemap::TABLES.statements,
        goodfetch_frontier::syndication::TABLES.statements,
        goodfetch_frontier::trap_links::TABLES.statements,
        goodfetch_frontier::payload::TABLES.statements,
    ]
    .into_iter()
    .flatten()
    {
        conn.execute_batch(stmt).unwrap();
    }
    let invariants = crate::invariants::Invariants::new(
        goodfetch_frontier::Invariants::new(Scope::default(), Bounds::default()).unwrap(),
        goodfetch_frontier::payload::PayloadRules::read(&conn).unwrap(),
        crate::labels::Fragments::default(),
    );
    (conn, invariants)
}

fn add_pending_for_purge(
    conn: &Connection,
    positions: &mut super::Positions,
    (domain, url_str, method): (&str, &str, &HttpMethod),
    body: Option<&goodfetch_protocol::foxhound::frontier::HttpBody>,
    payload: Option<&std::sync::Arc<goodfetch_frontier::payload::Payload>>,
    visited_identity: Option<&str>,
) -> String {
    let parsed = goodfetch_frontier::Url::parse(url_str).unwrap();
    let id = super::admission::add(
        conn,
        positions,
        &parsed,
        Adding {
            method,
            headers: None,
            secret_headers: None,
            body,
            label: "page",
            payload,
            priority: 0,
            forefront: false,
            depth: 0,
            attempts: 0,
            retried_from: 0,
            initial_interval_ms: None,
        },
    )
    .unwrap();
    conn.execute(
        "UPDATE work_items SET domain_key = ?1 WHERE id = ?2",
        (domain, id.as_str()),
    )
    .unwrap();
    if let Some(ident) = visited_identity {
        conn.execute(
            "INSERT INTO visited (identity, crawl_request) VALUES (?1, ?2)",
            (ident, id.as_str()),
        )
        .unwrap();
    }
    id
}

fn assert_purged_and_exported(
    conn: &Connection,
    purged_ids: &[&str],
    kept_ids: &[&str],
    expected_seen: &[&str],
    expected_pending_urls: &[&str],
) {
    use std::collections::BTreeSet;

    let remaining_ids: BTreeSet<String> = conn
        .prepare("SELECT id FROM work_items")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for purged in purged_ids {
        assert!(!remaining_ids.contains(*purged), "{remaining_ids:?}");
        let payload_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM payloads WHERE request = ?1",
                [*purged],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(payload_count, 0);
    }
    for kept in kept_ids {
        assert!(remaining_ids.contains(*kept), "{remaining_ids:?}");
    }
    assert_eq!(remaining_ids.len(), kept_ids.len() + 1);

    let exported = super::export_domains(conn, &["moving.test".to_owned()]).unwrap();
    let actual_seen: BTreeSet<String> = exported[0].seen_fingerprints.iter().cloned().collect();
    let expected_seen: BTreeSet<String> = expected_seen.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(actual_seen, expected_seen);
    let exported_urls: BTreeSet<String> =
        exported[0].pending.iter().map(|i| i.url.clone()).collect();
    let expected_urls: BTreeSet<String> = expected_pending_urls
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    assert_eq!(exported_urls, expected_urls);
}

/// Regression for #4512 (Disprove R3 #2b): `install_domain_handoff` purges any
/// pre-existing `pending` rows in `work_items` (plus their `payloads` and
/// `visited` rows) for `domain_key` whose identity appears in
/// `snapshot.seen_fingerprints` — matching via `visited.identity` (regular URL
/// and custom `key:`) or `canonical_identity` fallback when no `visited` row
/// exists — BEFORE inserting `handoff:<domain_key>` visits so 2nd-hop
/// `export_domains` retains every purged fingerprint.
fn handoff_item(_domain_key: &str, url: &str) -> crate::partition::TransferredCrawlRequest {
    crate::partition::TransferredCrawlRequest {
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

#[test]
fn install_domain_handoff_purges_preexisting_pending_items_in_seen_fingerprints() {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use goodfetch_frontier::payload::Payload;
    use goodfetch_frontier::{Declared, canonical_identity};
    use goodfetch_protocol::foxhound::frontier::HttpBody;

    let (conn, invariants) = open_handoff_purge_fixture();
    let mut positions = super::Positions::of(&conn).unwrap();
    let (get, post) = (HttpMethod::get(), HttpMethod::parse("POST").unwrap());
    let mk_payload = |k: &str| {
        Arc::new(Payload::of(
            serde_json::json!({ "kind": k }),
            &CountedWork::default(),
        ))
    };
    let (stale_payload, keep_payload) = (mk_payload("stale"), mk_payload("keep"));
    let post_body = HttpBody::new(b"a=1".to_vec());
    let (seen_regular, seen_keyed, seen_fallback_url) = (
        "https://moving.test/seen-with-payload",
        "key:custom-seen-42",
        "https://moving.test/seen-no-visited",
    );
    let seen_fallback_ident = canonical_identity(
        &goodfetch_frontier::Url::parse(seen_fallback_url).unwrap(),
        Declared {
            method: &post,
            body: Some(post_body.bytes()),
            key: None,
            keeps_fragment: false,
        },
    );

    let mut add = |spec, body, payload, visited| {
        add_pending_for_purge(&conn, &mut positions, spec, body, payload, visited)
    };
    let id_regular = add(
        ("moving.test", seen_regular, &get),
        None,
        Some(&stale_payload),
        Some(seen_regular),
    );
    let id_keyed = add(
        ("moving.test", "https://moving.test/custom-url", &get),
        None,
        Some(&stale_payload),
        Some(seen_keyed),
    );
    let id_fallback = add(
        ("moving.test", seen_fallback_url, &post),
        Some(&post_body),
        Some(&stale_payload),
        None,
    );
    let id_keep_same = add(
        ("moving.test", "https://moving.test/still-pending", &get),
        None,
        Some(&keep_payload),
        Some("https://moving.test/still-pending"),
    );
    let id_keep_other = add(
        ("other.test", seen_regular, &get),
        None,
        Some(&keep_payload),
        None,
    );

    let snapshot = crate::partition::DomainHandoffSnapshot {
        domain_key: "moving.test".to_owned(),
        seen_fingerprints: vec![
            seen_regular.to_owned(),
            seen_keyed.to_owned(),
            seen_fallback_ident.clone(),
        ],
        pending: vec![handoff_item(
            "moving.test",
            "https://moving.test/new-from-handoff",
        )],
        domain_state: BTreeMap::new(),
        useful_identities: Vec::new(),
        scope_seeds: Vec::new(),
    };
    let keys = goodfetch_engine::admission::Keys::new(|_| "moving.test".to_owned());
    let mut dst_positions = super::Positions::committing(&conn, Some(keys)).unwrap();
    let installed =
        super::install_domain_handoff(&conn, &mut dst_positions, &invariants, &snapshot).unwrap();
    assert_eq!(
        installed.purged_ids.into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from([id_regular.clone(), id_keyed.clone(), id_fallback.clone()])
    );
    assert_eq!(installed.added.len(), 1);
    assert_purged_and_exported(
        &conn,
        &[&id_regular, &id_keyed, &id_fallback],
        &[&id_keep_same, &id_keep_other],
        &[seen_regular, seen_keyed, &seen_fallback_ident],
        &[
            "https://moving.test/still-pending",
            "https://moving.test/new-from-handoff",
        ],
    );
}

fn add_redirect_retried_pending(
    conn: &Connection,
    positions: &mut super::Positions,
    url: &str,
    payload: Option<&std::sync::Arc<goodfetch_frontier::payload::Payload>>,
    original_identity: &str,
    redirect_identity: &str,
) -> String {
    let get = HttpMethod::get();
    let id = add_pending_for_purge(
        conn,
        positions,
        ("moving.test", url, &get),
        None,
        payload,
        Some(original_identity),
    );
    conn.execute(
        "INSERT INTO visited (identity, crawl_request) VALUES (?1, ?2)",
        (redirect_identity, id.as_str()),
    )
    .unwrap();
    id
}

/// Regression for #4512 (Disprove R4 #663): after redirect + retry, a pending
/// `work_items` row has multiple `visited` rows (`crawl_request = w.id`) where
/// the redirect target (`GET .../a-target`) sorts lexicographically before the
/// original identity (`GET .../z-start` or `key:k1`). `install_domain_handoff`
/// must check every `visited` row for `w.id` (deduplicating `purged_ids`),
/// preserve 2nd-hop `handoff:<domain>` fingerprints, and avoid falling back to
/// URL identity when explicit `visited` rows exist.
#[test]
fn install_domain_handoff_purges_redirect_retried_pending_items_with_multi_row_visited() {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use goodfetch_frontier::payload::Payload;

    let (conn, invariants) = open_handoff_purge_fixture();
    let mut positions = super::Positions::of(&conn).unwrap();
    let stale_payload = Arc::new(Payload::of(
        serde_json::json!({ "kind": "stale" }),
        &CountedWork::default(),
    ));

    let id_url_redirect = add_redirect_retried_pending(
        &conn,
        &mut positions,
        "https://moving.test/z-start",
        Some(&stale_payload),
        "GET https://moving.test/z-start",
        "GET https://moving.test/a-target",
    );
    let id_keyed_redirect = add_redirect_retried_pending(
        &conn,
        &mut positions,
        "https://moving.test/custom-url",
        Some(&stale_payload),
        "key:k1",
        "GET https://moving.test/a-keyed-target",
    );
    let id_both_seen = add_redirect_retried_pending(
        &conn,
        &mut positions,
        "https://moving.test/z-both",
        None,
        "GET https://moving.test/z-both",
        "GET https://moving.test/a-both-target",
    );
    let _id_unseen_keyed = add_redirect_retried_pending(
        &conn,
        &mut positions,
        "https://moving.test/shared-url",
        None,
        "key:unseen-k2",
        "GET https://moving.test/a-unseen-target",
    );

    let snapshot = crate::partition::DomainHandoffSnapshot {
        domain_key: "moving.test".to_owned(),
        seen_fingerprints: vec![
            "GET https://moving.test/z-start".to_owned(),
            "key:k1".to_owned(),
            "GET https://moving.test/a-both-target".to_owned(),
            "GET https://moving.test/z-both".to_owned(),
            "GET https://moving.test/shared-url".to_owned(),
        ],
        pending: Vec::new(),
        domain_state: BTreeMap::new(),
        useful_identities: Vec::new(),
        scope_seeds: Vec::new(),
    };
    let keys = goodfetch_engine::admission::Keys::new(|_| "moving.test".to_owned());
    let mut dst_positions = super::Positions::committing(&conn, Some(keys)).unwrap();
    let installed =
        super::install_domain_handoff(&conn, &mut dst_positions, &invariants, &snapshot).unwrap();
    assert_eq!(installed.purged_ids.len(), 3, "{:?}", installed.purged_ids);
    assert_eq!(
        installed.purged_ids.into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from([id_url_redirect, id_keyed_redirect, id_both_seen])
    );

    for ident in [
        "GET https://moving.test/z-start",
        "key:k1",
        "GET https://moving.test/a-both-target",
        "GET https://moving.test/z-both",
    ] {
        let req: String = conn
            .query_row(
                "SELECT crawl_request FROM visited WHERE identity = ?1",
                [ident],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(req, "handoff:moving.test", "identity {ident} tag");
    }

    let exported = super::export_domains(&conn, &["moving.test".to_owned()]).unwrap();
    let exported_seen: BTreeSet<String> = exported[0].seen_fingerprints.iter().cloned().collect();
    assert!(exported_seen.contains("GET https://moving.test/z-start"));
    assert!(exported_seen.contains("key:k1"));
    assert_eq!(exported[0].pending.len(), 1);
    assert_eq!(exported[0].pending[0].url, "https://moving.test/shared-url");
    assert_eq!(exported[0].pending[0].key.as_deref(), Some("unseen-k2"));
}

/// Regression for #4512 (Disprove R4 #663): minimal offline schemas without
/// `work_items` fallback columns must also check every `visited` row per
/// `w.id` and deduplicate `purged_ids`.
#[test]
fn purge_seen_pending_work_items_minimal_schema_checks_all_visited_rows() {
    use std::collections::BTreeSet;

    let min_conn = Connection::open_in_memory().unwrap();
    min_conn
        .execute_batch(
            "CREATE TABLE work_items (
                 id TEXT NOT NULL PRIMARY KEY,
                 domain_key TEXT NOT NULL,
                 status TEXT NOT NULL
             );
             CREATE TABLE visited (
                 identity TEXT NOT NULL PRIMARY KEY,
                 crawl_request TEXT NOT NULL
             ) STRICT, WITHOUT ROWID;
             INSERT INTO work_items (id, domain_key, status) VALUES
                 ('w1', 'moving.test', 'pending'),
                 ('w2', 'moving.test', 'pending'),
                 ('w3', 'moving.test', 'pending'),
                 ('w4', 'moving.test', 'pending');
             INSERT INTO visited (identity, crawl_request) VALUES
                 ('GET https://moving.test/a-target', 'w1'),
                 ('GET https://moving.test/z-start', 'w1'),
                 ('GET https://moving.test/a-keyed', 'w2'),
                 ('key:k1', 'w2'),
                 ('GET https://moving.test/a-both', 'w3'),
                 ('GET https://moving.test/z-both', 'w3'),
                 ('GET https://moving.test/a-keep', 'w4'),
                 ('GET https://moving.test/z-keep', 'w4');",
        )
        .unwrap();
    let min_purged = crate::partition::purge_seen_pending_work_items(
        &min_conn,
        "moving.test",
        &[
            "GET https://moving.test/z-start".to_owned(),
            "key:k1".to_owned(),
            "GET https://moving.test/a-both".to_owned(),
            "GET https://moving.test/z-both".to_owned(),
        ],
        None,
    )
    .unwrap();
    assert_eq!(min_purged.len(), 3, "{min_purged:?}");
    assert_eq!(
        min_purged.into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from(["w1".to_owned(), "w2".to_owned(), "w3".to_owned()])
    );
}

fn pending_handoff_request(method: &str, depth: i64) -> Connection {
    let (conn, _invariants) = open_handoff_purge_fixture();
    let mut positions = super::Positions::of(&conn).unwrap();
    let id = add_pending_for_purge(
        &conn,
        &mut positions,
        (
            "moving.test",
            "https://moving.test/item",
            &HttpMethod::get(),
        ),
        None,
        None,
        None,
    );
    conn.execute(
        "UPDATE work_items SET method = ?1, depth = ?2 WHERE id = ?3",
        (method, depth, id),
    )
    .unwrap();
    conn
}

#[rstest]
#[case::invalid_token("BAD METHOD")]
#[case::forbidden("TRACE")]
fn exporting_a_domain_refuses_an_invalid_method(#[case] method: &str) {
    let conn = pending_handoff_request(method, 1);

    let error = super::export_domains(&conn, &["moving.test".to_owned()]).unwrap_err();

    assert!(matches!(
        error,
        rusqlite::Error::FromSqlConversionFailure(_, rusqlite::types::Type::Text, source)
            if source.is::<goodfetch_protocol::foxhound::frontier::HttpMethodInvalid>()
    ));
}

#[rstest]
#[case::negative(-1)]
#[case::overflow(4_294_967_296)]
fn exporting_a_domain_refuses_an_invalid_depth(#[case] depth: i64) {
    let conn = pending_handoff_request("POST", depth);

    let error = super::export_domains(&conn, &["moving.test".to_owned()]).unwrap_err();

    assert!(matches!(
        error,
        rusqlite::Error::IntegralValueOutOfRange(_, value) if value == depth
    ));
}

#[test]
fn a_corrupt_method_cannot_match_a_seen_get_during_handoff() {
    let conn = pending_handoff_request("BAD METHOD", 1);
    let seen = ["GET https://moving.test/item".to_owned()];

    let result = crate::partition::purge_seen_pending_work_items(&conn, "moving.test", &seen, None);

    let retained: String = conn
        .query_row("SELECT method FROM work_items", [], |row| row.get(0))
        .expect("an unreadable pending request must survive");
    assert_eq!(retained, "BAD METHOD");
    assert!(matches!(
        result,
        Err(rusqlite::Error::FromSqlConversionFailure(..))
    ));
}

#[test]
fn a_live_handoff_cannot_export_without_its_domain_fences() {
    let (conn, _invariants) = open_handoff_purge_fixture();
    conn.execute_batch("DROP TABLE IF EXISTS partition_domain_state")
        .unwrap();

    let result = super::export_domains(&conn, &["moving.test".to_owned()]);

    assert!(matches!(result, Err(rusqlite::Error::SqliteFailure(..))));
}

#[test]
fn exporting_a_domain_refuses_corrupt_attached_state() {
    let (conn, _invariants) = open_handoff_purge_fixture();
    conn.execute_batch("INSERT INTO partition_domain_state VALUES ('moving.test', 'wall', '{');")
        .unwrap();

    let result = super::export_domains(&conn, &["moving.test".to_owned()]);

    assert!(matches!(
        result,
        Err(rusqlite::Error::FromSqlConversionFailure(..))
    ));
}

/// Regression for #4512 (Disprove R4 #663): `export_domains` preserves a
/// pending item's declared `key:` even when a redirect+retry also wrote an
/// earlier-sorting `visited` row (`GET .../a-target` < `key:k1`) for the same
/// `crawl_request = w.id`.
#[test]
fn export_domains_preserves_declared_key_after_redirect_retry_multi_row_visited() {
    let (conn, _invariants) = open_handoff_purge_fixture();
    let mut positions = super::Positions::of(&conn).unwrap();
    let get = HttpMethod::get();

    let id_keyed = add_pending_for_purge(
        &conn,
        &mut positions,
        ("moving.test", "https://moving.test/z-start", &get),
        None,
        None,
        Some("key:k1"),
    );
    conn.execute(
        "INSERT INTO visited (identity, crawl_request) VALUES (?1, ?2)",
        ("GET https://moving.test/a-target", id_keyed.as_str()),
    )
    .unwrap();

    let id_plain = add_pending_for_purge(
        &conn,
        &mut positions,
        ("moving.test", "https://moving.test/z-plain", &get),
        None,
        None,
        Some("GET https://moving.test/z-plain"),
    );
    conn.execute(
        "INSERT INTO visited (identity, crawl_request) VALUES (?1, ?2)",
        ("GET https://moving.test/a-plain-target", id_plain.as_str()),
    )
    .unwrap();

    let exported = super::export_domains(&conn, &["moving.test".to_owned()]).unwrap();
    assert_eq!(exported.len(), 1);
    assert_eq!(exported[0].pending.len(), 2);
    assert_eq!(exported[0].pending[0].url, "https://moving.test/z-start");
    assert_eq!(exported[0].pending[0].key.as_deref(), Some("k1"));
    assert_eq!(exported[0].pending[1].url, "https://moving.test/z-plain");
    assert_eq!(exported[0].pending[1].key, None);
    assert!(
        exported[0].useful_identities.is_empty(),
        "disabled yield tracking must export empty useful_identities"
    );
}

/// Domain handoff carries `useful_documents` identity hashes when yield
/// checking is enabled and merges them without duplicate credit on the receiver
/// (#4847).
#[test]
fn domain_handoff_preserves_useful_identities_without_duplicates() {
    let (src_conn, _src_inv) = open_handoff_purge_fixture();
    let (dst_conn, dst_inv) = open_handoff_purge_fixture();
    let mut dst_positions = super::Positions::of(&dst_conn).unwrap();

    // Source recorded 3 qualifying document hashes for `moving.test` and 1 for `staying.test`;
    // receiver already has 1 overlapping hash.
    let shared_hash = "a".repeat(32);
    let src_only_1 = "b".repeat(32);
    let src_only_2 = "c".repeat(32);
    let staying_hash = "e".repeat(32);
    let dst_only = "d".repeat(32);

    crate::yield_check::insert_identities(
        &src_conn,
        "moving.test",
        &[shared_hash.clone(), src_only_1.clone(), src_only_2.clone()],
    )
    .unwrap();
    crate::yield_check::insert_identities(&src_conn, "staying.test", &[staying_hash]).unwrap();
    crate::yield_check::insert_identities(
        &dst_conn,
        "moving.test",
        &[shared_hash.clone(), dst_only.clone()],
    )
    .unwrap();

    let exported = super::export_domains(&src_conn, &["moving.test".to_owned()]).unwrap();
    assert_eq!(exported.len(), 1);
    assert_eq!(
        exported[0].useful_identities,
        vec![shared_hash.clone(), src_only_1.clone(), src_only_2.clone()],
        "domain handoff must export only identities belonging to the moving domain"
    );

    super::install_domain_handoff(&dst_conn, &mut dst_positions, &dst_inv, &exported[0]).unwrap();
    let merged: Vec<String> = dst_conn
        .prepare("SELECT identity FROM useful_documents ORDER BY identity")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        merged,
        vec![shared_hash, src_only_1, src_only_2, dst_only],
        "receiver useful_documents must contain the deduplicated union after handoff"
    );
}

fn add_pages<const N: usize>(
    connection: &Connection,
    paths: [&str; N],
) -> rusqlite::Result<[super::KeyedAdd; N]> {
    let invariants =
        goodfetch_frontier::Invariants::new(Scope::default(), Bounds::read(connection)?).unwrap();
    let policy = Policy::new(&["*"], &[] as &[&str]).unwrap();
    let keys = Keys::new(|_| "shop.test".to_owned());
    let mut positions = super::Positions::keying(connection, keys)?;
    let method = HttpMethod::default();
    for path in paths {
        let url = format!("https://shop.test/{path}");
        let declared = Declared {
            method: &method,
            body: None,
            key: None,
            keeps_fragment: false,
        };
        let Enqueued::Added { .. } = admit(
            connection,
            &invariants,
            &policy,
            Candidate::Seed {
                url: &url,
                declared,
            },
            |request| {
                super::admission::add(
                    connection,
                    &mut positions,
                    request,
                    Adding {
                        method: &method,
                        body: None,
                        headers: None,
                        secret_headers: None,
                        label: "page",
                        payload: None,
                        priority: 0,
                        forefront: false,
                        depth: 0,
                        attempts: 0,
                        retried_from: 0,
                        initial_interval_ms: None,
                    },
                )
            },
        )?
        else {
            panic!("candidate {url} must be added");
        };
    }
    Ok(Changed::default().adds(&mut positions).try_into().unwrap())
}

#[test]
fn same_transaction_leases_keep_their_own_parsed_url_in_request_order() {
    Subject::open().write(|connection| {
        let [a, b] = add_pages(connection, ["a", "b"])?;
        let rows = super::leasable_added(connection, &[b, a])?;
        let work = CountedWork::default();
        assert_eq!(rows.len(), 2);
        for (row, url) in rows
            .iter()
            .zip(["https://shop.test/b", "https://shop.test/a"])
        {
            assert_eq!(row.parsed_url(&work).unwrap().as_str(), url);
        }
        assert_eq!(work.read(Row::PageUrlParses), 0);
        Ok(())
    });
}

#[test]
fn a_mismatched_carried_url_falls_back_to_the_stored_request() {
    Subject::open().write(|connection| {
        let [mut item] = add_pages(connection, ["a"])?;
        item.url = goodfetch_frontier::ParsedUrl::parse("https://other.test/wrong").unwrap();
        let rows = super::leasable_added(connection, &[item])?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].url, None);
        let work = CountedWork::default();
        assert_eq!(
            rows[0].parsed_url(&work).unwrap().as_str(),
            "https://shop.test/a"
        );
        assert_eq!(work.read(Row::PageUrlParses), 1);
        Ok(())
    });
}

#[test]
fn a_cold_lease_read_counts_one_parse_and_keeps_it_for_delivery() {
    Subject::open().write(|connection| {
        let [item] = add_pages(connection, ["a"])?;
        let work = CountedWork::default();
        let rows = super::leasable(connection, &[item.id], &work)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(work.read(Row::PageUrlParses), 1);
        assert_eq!(
            rows[0].parsed_url(&work).unwrap().as_str(),
            "https://shop.test/a"
        );
        assert_eq!(work.read(Row::PageUrlParses), 1);
        Ok(())
    });
}

#[test]
fn claiming_a_row_leaves_url_parsing_to_the_consumer() {
    Subject::open().write(|connection| {
        let [item] = add_pages(connection, ["b"])?;
        let rows = super::lease(connection, &[item.id])?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].url, None);
        let work = CountedWork::default();
        assert_eq!(
            rows[0].parsed_url(&work).unwrap().as_str(),
            "https://shop.test/b"
        );
        assert_eq!(work.read(Row::PageUrlParses), 1);
        Ok(())
    });
}

/// `end_rate_limit_retry` consumes the one-time recovery allowance per
/// `retried_from`, rejects a second 429 and any item with a declared/uncertain
/// Effect, and keeps manual `readmit` (`retry_failed`) distinct (#4851).
#[test]
fn rate_limit_retry_consumes_once_and_rejects_second_429_and_effect() {
    let subject = Subject::open();
    subject.write(|connection| {
        let [id_normal, id_effect] = add_pages(connection, ["rl-1", "rl-effect"])?.map(|item| item.id);
        let mut changed = Changed::default();
        let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
        let failure = Failure::new("blocked", "site returned 429");

        // Attempt 1 qualifies and stages consumption in `rate_limit_retries`.
        let leased1 = super::lease(connection, std::slice::from_ref(&id_normal))?;
        let staged = super::end_rate_limit_retry(
            connection,
            &id_normal,
            leased1[0].lease_epoch,
            &failure,
            now,
            &mut changed,
        )?;
        assert_eq!(staged, Some(true));
        let status: String = connection.query_row(
            "SELECT status FROM work_items WHERE id = ?1",
            [&id_normal],
            |r| r.get(0),
        )?;
        assert_eq!(status, "pending");

        // Attempt 2 hitting a second 429 gets NO replacement and ends blocked.
        let leased2 = super::lease(connection, std::slice::from_ref(&id_normal))?;
        let second = super::end_rate_limit_retry(
            connection,
            &id_normal,
            leased2[0].lease_epoch,
            &failure,
            now,
            &mut changed,
        )?;
        assert_eq!(second, Some(false));
        let status2: String = connection.query_row(
            "SELECT status FROM work_items WHERE id = ?1",
            [&id_normal],
            |r| r.get(0),
        )?;
        assert_eq!(status2, "blocked");

        // Manual readmission (`readmit_ids` with `blocked = true`) advances `retried_from`,
        // keeping manual `retry_failed` distinct from automatic recovery.
        let readmitted = super::readmit_ids(
            connection,
            std::slice::from_ref(&id_normal),
            true,
            &mut changed,
        )?;
        assert_eq!(readmitted, vec![id_normal.clone()]);
        let leased3 = super::lease(connection, std::slice::from_ref(&id_normal))?;
        let after_manual = super::end_rate_limit_retry(
            connection,
            &id_normal,
            leased3[0].lease_epoch,
            &failure,
            now,
            &mut changed,
        )?;
        assert_eq!(after_manual, Some(true));

        // Work item with a declared/uncertain Effect in `effect_journal` is rejected.
        connection.execute(
            "INSERT INTO effect_journal (namespace, request_url, request_label, key, repeatable, state, since)
             VALUES (?1, 'https://example.test/effect', 'page', 'k1', 0, 'sent', '2026-01-05T09:00:00Z')",
            [&id_effect],
        )?;
        let leased_eff = super::lease(connection, std::slice::from_ref(&id_effect))?;
        let eff_res = super::end_rate_limit_retry(
            connection,
            &id_effect,
            leased_eff[0].lease_epoch,
            &failure,
            now,
            &mut changed,
        )?;
        assert_eq!(eff_res, Some(false));
        let eff_status: String = connection.query_row(
            "SELECT status FROM work_items WHERE id = ?1",
            [&id_effect],
            |r| r.get(0),
        )?;
        assert_eq!(eff_status, "blocked");

        Ok(())
    });
}

/// `finalize_unproved_rate_limit_block` restores terminal `blocked` (`rate_limit`)
/// and clears staging when durable batch proof did not complete in time, and
/// `recover_leases` grants no replacement on crash before or after sending while
/// leaving later ordinary retries intact (#4851).
#[test]
fn finalize_unproved_and_recover_leases_grant_no_replacement_on_crash() {
    let subject = Subject::open();
    subject.write(|connection| {
        let [id_unproved, id_before_send, id_after_send, id_later_503] = add_pages(
            connection,
            ["unproved", "crash-before", "crash-after", "later-503"],
        )?
        .map(|item| item.id);
        let mut changed = Changed::default();
        let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(2_000);
        let block_fail = Failure::new("blocked", "site returned 429");
        let lost_fail = Failure::new("handler_lost", "engine stopped");
        let err_503 = Failure::new("response_unavailable", "503");

        // 1. Unproved batch proof finalizes back to terminal `blocked` and clears staging.
        let l_unp = super::lease(connection, std::slice::from_ref(&id_unproved))?;
        assert_eq!(
            super::end_rate_limit_retry(
                connection,
                &id_unproved,
                l_unp[0].lease_epoch,
                &block_fail,
                now,
                &mut changed,
            )?,
            Some(true)
        );
        assert!(super::finalize_unproved_rate_limit_block(
            connection,
            &id_unproved,
            now,
            &mut changed,
        )?);
        let (st_unp, staged_rows): (String, i64) = connection.query_row(
            "SELECT w.status, (SELECT COUNT(*) FROM rate_limit_retries WHERE work_item = w.id)
             FROM work_items w WHERE w.id = ?1",
            [&id_unproved],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!((st_unp.as_str(), staged_rows), ("blocked", 0));

        // 2. Crash BEFORE sending (pending with attempts=1 < recovery_attempt=2).
        let l_before = super::lease(connection, std::slice::from_ref(&id_before_send))?;
        assert_eq!(
            super::end_rate_limit_retry(
                connection,
                &id_before_send,
                l_before[0].lease_epoch,
                &block_fail,
                now,
                &mut changed,
            )?,
            Some(true)
        );

        // 3. Crash AFTER sending (leased with attempts=2 == recovery_attempt=2).
        let l_after1 = super::lease(connection, std::slice::from_ref(&id_after_send))?;
        assert_eq!(
            super::end_rate_limit_retry(
                connection,
                &id_after_send,
                l_after1[0].lease_epoch,
                &block_fail,
                now,
                &mut changed,
            )?,
            Some(true)
        );
        let _l_after2 = super::lease(connection, std::slice::from_ref(&id_after_send))?;

        // 4. Recovery attempt ran (attempts=2) and ended with an ordinary retryable 503.
        let l_503_1 = super::lease(connection, std::slice::from_ref(&id_later_503))?;
        assert_eq!(
            super::end_rate_limit_retry(
                connection,
                &id_later_503,
                l_503_1[0].lease_epoch,
                &block_fail,
                now,
                &mut changed,
            )?,
            Some(true)
        );
        let l_503_2 = super::lease(connection, std::slice::from_ref(&id_later_503))?;
        super::end(
            connection,
            &id_later_503,
            l_503_2[0].lease_epoch,
            Unsuccessful::Retried(err_503),
            now,
            &mut changed,
        )?;

        // Resume recovery with generous retry_max=3 must NOT grant any replacement for #2 or #3,
        // while keeping #4's ordinary 503 retry pending.
        let recovered = super::recover_leases(connection, &lost_fail, 3, now, &mut changed)?;
        assert_eq!(recovered, 2);

        let status_of = |id: &str| -> String {
            connection
                .query_row("SELECT status FROM work_items WHERE id = ?1", [id], |r| {
                    r.get(0)
                })
                .unwrap()
        };
        assert_eq!(status_of(&id_before_send), "blocked");
        assert_eq!(status_of(&id_after_send), "failed");
        assert_eq!(status_of(&id_later_503), "pending");

        Ok(())
    });
}

#[test]
fn handoff_preserves_headers_secret_headers_attempts_retried_from_and_scope_seeds() {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use crate::sync::{AtomicU64, Ordering};

    use goodfetch_engine::egress::Policy;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::metrics::Metrics;
    use goodfetch_frontier::{Candidate, Declared, ScopeSeed, SharedBudget};
    use goodfetch_protocol::foxhound::frontier::{Enqueued, HttpBody};
    use goodfetch_protocol::page::request::SecretHeader;

    let (source_conn, source_inv) = open_handoff_purge_fixture();
    for stmt in crate::labels::TABLES.statements {
        source_conn.execute_batch(stmt).unwrap();
    }
    source_inv.record(&source_conn).unwrap();
    let mut source_pos = super::Positions::of(&source_conn).unwrap();

    // Widen source scope_seeds with a seed on moved.test.
    let policy = Policy::new(&["*"], &[] as &[&str]).unwrap();
    source_inv
        .frontier()
        .widen_initial_seed(&source_conn, &policy, "https://moved.test/seed")
        .unwrap();

    let mut headers = BTreeMap::new();
    headers.insert("x-custom".to_owned(), "val-1".to_owned());
    let mut secret_headers = BTreeMap::new();
    secret_headers.insert(
        "Authorization".to_owned(),
        SecretHeader::Value {
            prefix: Some("Bearer ".to_owned()),
            placeholder: "${secret:api_token}".to_owned(),
        },
    );
    let body = HttpBody::new(b"hello".to_vec());
    let payload = Arc::new(goodfetch_frontier::payload::Payload::of(
        serde_json::json!({"k": 1}),
        &CountedWork::default(),
    ));
    let parsed = goodfetch_frontier::Url::parse("https://moved.test/item").unwrap();
    let post = HttpMethod::parse("POST").unwrap();
    let id = super::admission::add(
        &source_conn,
        &mut source_pos,
        &parsed,
        Adding {
            method: &post,
            headers: Some(&headers),
            secret_headers: Some(&secret_headers),
            body: Some(&body),
            label: "page",
            payload: Some(&payload),
            priority: 5,
            forefront: true,
            depth: 2,
            attempts: 3,
            retried_from: 1,
            initial_interval_ms: None,
        },
    )
    .unwrap();
    source_conn
        .execute(
            "UPDATE work_items SET domain_key = 'moved.test' WHERE id = ?1",
            [id.as_str()],
        )
        .unwrap();
    source_conn
        .execute(
            "INSERT INTO visited (identity, crawl_request) VALUES ('key:decl-1', ?1)",
            [id.as_str()],
        )
        .unwrap();

    let exported = super::export_domains(&source_conn, &["moved.test".to_owned()]).unwrap();
    assert_eq!(exported.len(), 1);
    let snap = &exported[0];
    assert_eq!(snap.pending.len(), 1);
    let item = &snap.pending[0];
    assert_eq!(item.headers, headers);
    assert_eq!(item.secret_headers, secret_headers);
    assert_eq!(item.attempts, 3);
    assert_eq!(item.retried_from, 1);
    assert_eq!(item.depth, 2);
    assert_eq!(item.key.as_deref(), Some("decl-1"));
    assert_eq!(
        snap.scope_seeds,
        vec![ScopeSeed {
            host: "moved.test".to_owned(),
            port: 0,
            scheme: "https".to_owned(),
            domain: "moved.test".to_owned(),
        }]
    );

    // Install into a target Partition with UnwrittenVisits enabled (batched mode).
    let (target_conn, target_inv) = open_handoff_purge_fixture();
    for stmt in crate::labels::TABLES
        .statements
        .iter()
        .chain(goodfetch_frontier::RULES_TABLES.statements)
    {
        target_conn.execute_batch(stmt).unwrap();
    }
    target_inv.record(&target_conn).unwrap();
    let commits = Arc::new(AtomicU64::new(0));
    let commits_ref = Arc::clone(&commits);
    target_inv.frontier().hold_unwritten(
        SharedBudget::new(1 << 20),
        move || commits_ref.load(Ordering::SeqCst),
        &Metrics::none(),
        Entropy::seeded(7),
    );
    target_inv.frontier().fill_memory(&target_conn).unwrap();

    let keys = goodfetch_engine::admission::Keys::new(|_| "moved.test".to_owned());
    let mut target_pos = super::Positions::keying(&target_conn, keys).unwrap();
    let installed =
        super::install_domain_handoff(&target_conn, &mut target_pos, &target_inv, snap).unwrap();
    assert_eq!(installed.added.len(), 1);
    assert_eq!(installed.added[0].crawl_request.headers, headers);
    assert_eq!(installed.added[0].secret_headers, secret_headers);
    let (attempts, retried_from): (u32, u32) = target_conn
        .query_row(
            "SELECT attempts, retried_from FROM work_items WHERE id = ?1",
            [installed.added[0].crawl_request.id.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((attempts, retried_from), (3, 1));

    // Batched Scope::reached must see the handed-off scope seed immediately.
    let child_method = HttpMethod::get();
    let child = super::admit(
        &target_conn,
        &mut target_pos,
        &target_inv,
        &policy,
        Candidate::Forwarded {
            url: "https://moved.test/child",
            declared: Declared {
                method: &child_method,
                body: None,
                key: None,
                keeps_fragment: false,
            },
            depth: 1,
        },
        Adding {
            method: &child_method,
            headers: None,
            secret_headers: None,
            body: None,
            label: "page",
            payload: None,
            priority: 0,
            forefront: false,
            depth: 1,
            attempts: 0,
            retried_from: 0,
            initial_interval_ms: None,
        },
    )
    .unwrap();
    assert!(matches!(child, Enqueued::Added { .. }), "child={child:?}");
}

#[test]
fn admit_transferred_enforces_scope_depth_key_headers_and_seed_widening() {
    use std::collections::BTreeMap;

    use goodfetch_engine::egress::Policy;
    use goodfetch_protocol::foxhound::crawl::LabelDeclaration;
    use goodfetch_protocol::foxhound::frontier::{Enqueued, NotAddedReason};
    use goodfetch_protocol::page::request::SecretHeader;

    let conn = Connection::open_in_memory().unwrap();
    let table_sets = [
        TABLES.statements,
        VISITED_TABLES.statements,
        SCOPE_TABLES.statements,
        BOUNDS_TABLES.statements,
        goodfetch_frontier::RULES_TABLES.statements,
        goodfetch_frontier::sitemap::TABLES.statements,
        goodfetch_frontier::syndication::TABLES.statements,
        goodfetch_frontier::trap_links::TABLES.statements,
        goodfetch_frontier::payload::TABLES.statements,
        crate::labels::TABLES.statements,
    ];
    for stmt in table_sets.into_iter().flatten() {
        conn.execute_batch(stmt).unwrap();
    }
    let mut declared = BTreeMap::new();
    declared.insert("page".to_owned(), LabelDeclaration::default());
    crate::labels::record(&conn, &declared).unwrap();
    conn.execute("INSERT INTO payload_labels (label) VALUES ('page')", [])
        .unwrap();
    let bounds = Bounds {
        max_depth: Some(1),
        ..Bounds::default()
    };
    let frontier = goodfetch_frontier::Invariants::new(Scope::default(), bounds).unwrap();
    let invariants = crate::invariants::Invariants::new(
        frontier,
        goodfetch_frontier::payload::PayloadRules::read(&conn).unwrap(),
        crate::labels::Fragments::default(),
    );
    invariants.record(&conn).unwrap();
    let policy = Policy::new(&["*"], &[] as &[&str]).unwrap();
    invariants
        .frontier()
        .widen_initial_seed(&conn, &policy, "https://shop.test/")
        .unwrap();

    let mut headers = BTreeMap::new();
    headers.insert("x-trace".to_owned(), "abc".to_owned());
    let mut secret_headers = BTreeMap::new();
    secret_headers.insert(
        "Authorization".to_owned(),
        SecretHeader::Value {
            prefix: Some("Bearer ".to_owned()),
            placeholder: "${secret:tok}".to_owned(),
        },
    );

    let req = |url: &str, depth: u32, is_seed: bool, key: Option<&str>| {
        crate::partition::TransferredCrawlRequest {
            url: url.to_owned(),
            label: "page".to_owned(),
            payload: None,
            method: HttpMethod::get(),
            headers: headers.clone(),
            secret_headers: secret_headers.clone(),
            body: None,
            key: key.map(str::to_owned),
            priority: 0,
            forefront: false,
            depth,
            is_seed,
            attempts: 0,
            retried_from: 0,
        }
    };

    let batch = vec![
        req("https://evil.test/off", 1, false, None),
        req("https://shop.test/deep", 2, false, None),
        req("https://shop.test/ok1", 1, false, Some("k-1")),
        req("https://shop.test/ok2", 1, false, Some("k-1")),
        req("https://newsite.test/seed", 0, true, None),
        req("https://newsite.test/child", 1, false, None),
    ];
    let checked = super::check_transferred(&invariants, batch, &CountedWork::default()).unwrap();
    let mut positions = super::Positions::of(&conn).unwrap();
    let answers =
        super::admit_transferred(&conn, &mut positions, &invariants, &policy, &checked).unwrap();

    assert!(matches!(
        &answers[0],
        Enqueued::NotAdded {
            reason: NotAddedReason::OutOfScope,
            ..
        }
    ));
    assert!(matches!(
        &answers[1],
        Enqueued::NotAdded {
            reason: NotAddedReason::MaxDepth,
            ..
        }
    ));
    assert!(matches!(&answers[2], Enqueued::Added { .. }));
    assert!(matches!(
        &answers[3],
        Enqueued::NotAdded {
            reason: NotAddedReason::Duplicate,
            ..
        }
    ));
    assert!(matches!(&answers[4], Enqueued::Added { .. }));
    assert!(matches!(&answers[5], Enqueued::Added { .. }));
}

#[test]
fn coming_admit_routes_whole_transferred_request_through_partition_router() {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use crate::sync::Mutex;

    use goodfetch_engine::egress::Policy;
    use goodfetch_frontier::{Candidate, Declared, Narrowing};
    use goodfetch_protocol::page::request::SecretHeader;

    #[derive(Debug, Default)]
    struct CapturingRouter(Mutex<Vec<crate::partition::RoutedCrawlRequest>>);

    impl crate::partition::PartitionRouter for CapturingRouter {
        fn wait_for_start<'a>(
            &'a self,
            _run: &'a goodfetch_engine::run_identity::RunIdentity,
        ) -> std::pin::Pin<
            Box<dyn Future<Output = Option<goodfetch_protocol::run::StopReason>> + Send + 'a>,
        > {
            Box::pin(async { None })
        }

        fn map_epoch(&self) -> u64 {
            3
        }

        fn route_url(&self, url: &str) -> Option<(String, u32)> {
            url.contains("remote.test")
                .then(|| ("remote.test".to_owned(), 1))
        }

        fn forward(&self, items: Vec<crate::partition::RoutedCrawlRequest>) {
            self.0.lock().extend(items);
        }
    }

    let (conn, base_inv) = open_handoff_purge_fixture();
    let router = Arc::new(CapturingRouter::default());
    let router_dyn: Arc<dyn crate::partition::PartitionRouter> =
        Arc::<CapturingRouter>::clone(&router);
    let invariants = base_inv.with_partition_router(Some(router_dyn));
    let policy = Policy::new(&["*"], &[] as &[&str]).unwrap();
    let mut positions = super::Positions::of(&conn).unwrap();

    let mut headers = BTreeMap::new();
    headers.insert("x-hdr".to_owned(), "v".to_owned());
    let mut secret_headers = BTreeMap::new();
    secret_headers.insert(
        "Authorization".to_owned(),
        SecretHeader::Value {
            prefix: Some("Bearer ".to_owned()),
            placeholder: "${secret:sec}".to_owned(),
        },
    );
    let get = HttpMethod::get();
    let base = goodfetch_frontier::Url::parse("https://local.test/").unwrap();
    let _ = super::admit(
        &conn,
        &mut positions,
        &invariants,
        &policy,
        Candidate::Enqueue {
            url: "https://remote.test/p2",
            base: &base,
            from: &base,
            declared: Declared {
                method: &get,
                body: None,
                key: Some("decl-9"),
                keeps_fragment: false,
            },
            narrowing: Narrowing::none(),
            depth: 2,
        },
        Adding {
            method: &get,
            headers: Some(&headers),
            secret_headers: Some(&secret_headers),
            body: None,
            label: "page",
            payload: None,
            priority: 7,
            forefront: true,
            depth: 2,
            attempts: 0,
            retried_from: 0,
            initial_interval_ms: None,
        },
    )
    .unwrap();
    let _ = super::admit(
        &conn,
        &mut positions,
        &invariants,
        &policy,
        Candidate::Seed {
            url: "https://remote.test/seed",
            declared: Declared {
                method: &get,
                body: None,
                key: None,
                keeps_fragment: false,
            },
        },
        Adding {
            method: &get,
            headers: None,
            secret_headers: None,
            body: None,
            label: "page",
            payload: None,
            priority: 0,
            forefront: false,
            depth: 0,
            attempts: 0,
            retried_from: 0,
            initial_interval_ms: None,
        },
    )
    .unwrap();
    positions.flush_forwarded(invariants.partition_router());

    let captured = router.0.lock();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0].target_partition, 1);
    assert_eq!(captured[0].map_epoch, 3);
    assert!(!captured[0].request.is_seed);
    assert_eq!(captured[0].request.depth, 2);
    assert_eq!(captured[0].request.key.as_deref(), Some("decl-9"));
    assert_eq!(captured[0].request.headers, headers);
    assert_eq!(captured[0].request.secret_headers, secret_headers);
    assert!(captured[1].request.is_seed);
    assert_eq!(captured[1].request.depth, 0);
}

#[test]
fn read_domain_scope_seeds_exports_seeds_for_custom_opaque_domain_key() {
    use goodfetch_engine::egress::Policy;
    use goodfetch_frontier::ScopeSeed;

    let (conn, inv) = open_handoff_purge_fixture();
    for stmt in crate::labels::TABLES.statements {
        conn.execute_batch(stmt).unwrap();
    }
    inv.record(&conn).unwrap();
    let mut pos = super::Positions::of(&conn).unwrap();

    let policy = Policy::new(&["*"], &[] as &[&str]).unwrap();
    inv.frontier()
        .widen_initial_seed(&conn, &policy, "https://shop.example.test/seed")
        .unwrap();

    let parsed = goodfetch_frontier::Url::parse("https://shop.example.test/item").unwrap();
    let get = HttpMethod::parse("GET").unwrap();
    let id = super::admission::add(
        &conn,
        &mut pos,
        &parsed,
        Adding {
            method: &get,
            headers: None,
            secret_headers: None,
            body: None,
            label: "page",
            payload: None,
            priority: 0,
            forefront: false,
            depth: 0,
            attempts: 0,
            retried_from: 0,
            initial_interval_ms: None,
        },
    )
    .unwrap();
    conn.execute(
        "UPDATE work_items SET domain_key = 'custom-shop' WHERE id = ?1",
        [id.as_str()],
    )
    .unwrap();

    let seeds = crate::partition::read_domain_scope_seeds(&conn, "custom-shop").unwrap();
    assert_eq!(
        seeds,
        vec![ScopeSeed {
            host: "shop.example.test".to_owned(),
            port: 0,
            scheme: "https".to_owned(),
            domain: "example.test".to_owned(),
        }]
    );
}
