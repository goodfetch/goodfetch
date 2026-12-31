//! Metamorphic crawler and URL normalization tests (`MR-2` concurrency 1 vs N
//! equivalence, `MR-3` link/seed permutation invariance, `MR-5` redirect
//! deduplication, and `MR-9` WHATWG URL idempotence, spec `#4191` / `#4229`).
#![expect(
    clippy::disallowed_methods,
    reason = "in-process metamorphic tests using in-memory SQLite and pure Instant readings"
)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use encoding_rs::UTF_8;
use goodfetch_engine::admission::{Ended, Gate, Waiting};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::entropy::Entropy;
use goodfetch_protocol::foxhound::frontier::{Enqueued, HttpMethod, NotAddedReason};
use proptest::prelude::*;
use rusqlite::Connection;
use tokio::time::Instant;
use url::Url;

use crate::admit::{Candidate, admit};
use crate::bounds::{self, Bounds};
use crate::domain_key::DomainKeys;
use crate::identity::{self, Declared, Hop, VisitedStore, url_key};
use crate::invariants::Invariants;
use crate::queues::{DomainQueues, LANE_FIRST_VISIT};
use crate::rules;
use crate::scope::{self, Narrowing, Patterns, Scope, Strategy as ScopeStrategy};
use crate::url::{parse, parse_link};

fn run_file() -> Connection {
    let conn = Connection::open_in_memory().expect("in-memory sqlite");
    for stmt in identity::TABLES
        .statements
        .iter()
        .chain(scope::TABLES.statements)
        .chain(bounds::TABLES.statements)
        .chain(rules::TABLES.statements)
    {
        conn.execute(stmt, []).expect("create frontier table");
    }
    conn
}

fn allow_all_policy() -> Policy {
    Policy::new(&["*"], &[] as &[&str]).expect("allow-all policy")
}

fn any_host_scope() -> Scope {
    Scope::new(ScopeStrategy::All, Patterns::default(), Patterns::default())
}

fn declared_get(method: &HttpMethod) -> Declared<'_> {
    Declared {
        method,
        body: None,
        key: None,
        keeps_fragment: false,
    }
}

/// Directed crawl graph over 1..=3 hosts for `MR-2` and `MR-3`.
#[derive(Clone, Debug)]
struct CrawlGraph {
    nodes: Vec<String>,
    edges: BTreeMap<String, Vec<String>>,
    seeds: Vec<String>,
}

fn graph_strategy() -> impl Strategy<Value = CrawlGraph> {
    (3_usize..=10).prop_flat_map(|n| {
        let nodes: Vec<String> = (0..n)
            .map(|i| format!("https://host-{}.test/page/{i}", i % 3))
            .collect();
        let edge_lists = prop::collection::vec(prop::collection::vec(0..n, 0..=4), n);
        let seed_indices = prop::collection::vec(0..n, 1..=3);
        (Just(nodes), edge_lists, seed_indices).prop_map(|(nodes, edge_lists, seed_indices)| {
            let mut edges = BTreeMap::new();
            for (idx, targets) in edge_lists.into_iter().enumerate() {
                // Guarantee connectivity from node 0 -> node 1 -> node 2 so every
                // generated graph exercises multi-node traversal non-vacuously.
                let mut links: Vec<String> =
                    targets.into_iter().map(|t| nodes[t].clone()).collect();
                if idx + 1 < nodes.len() {
                    links.push(nodes[idx + 1].clone());
                }
                edges.insert(nodes[idx].clone(), links);
            }
            let mut seeds: Vec<String> =
                seed_indices.into_iter().map(|i| nodes[i].clone()).collect();
            if !seeds.contains(&nodes[0]) {
                seeds.push(nodes[0].clone());
            }
            if !seeds.contains(&nodes[1]) {
                seeds.push(nodes[1].clone());
            }
            CrawlGraph {
                nodes,
                edges,
                seeds,
            }
        })
    })
}

struct QueueHarness {
    conn: Connection,
    invariants: Invariants,
    policy: Policy,
    queues: DomainQueues,
    next_id: usize,
    order: i64,
    id_to_url: BTreeMap<String, String>,
}

impl QueueHarness {
    fn new() -> Self {
        Self {
            conn: run_file(),
            invariants: Invariants::new(any_host_scope(), Bounds::default()).expect("invariants"),
            policy: allow_all_policy(),
            queues: DomainQueues::new(DomainKeys::default(), 256, Entropy::seeded(7)),
            next_id: 0,
            order: 0,
            id_to_url: BTreeMap::new(),
        }
    }

    fn admit_and_enqueue(&mut self, candidate: Candidate<'_>) {
        let mut assigned = None;
        let next_id = &mut self.next_id;
        let enqueued = admit(
            &self.conn,
            &self.invariants,
            &self.policy,
            candidate,
            |parsed| {
                *next_id += 1;
                let id = format!("req-{next_id}");
                assigned = Some((id.clone(), parsed.to_string()));
                Ok(id)
            },
        )
        .expect("admit candidate");
        if matches!(enqueued, Enqueued::Added { .. })
            && let Some((id, url)) = assigned
        {
            let key = self.queues.key(&url);
            self.order += 1;
            self.id_to_url.insert(id.clone(), url);
            self.queues.enqueue(Waiting {
                id,
                key,
                priority: 0,
                order: self.order,
                forefront: false,
                lane: LANE_FIRST_VISIT,
            });
        }
    }
}

/// Runs an in-process Frontier crawl (`admit` + `DomainQueues`) with up to
/// `max_in_flight` concurrent workers, returning `(visited_urls, peak_in_flight)`.
fn run_frontier_crawl(graph: &CrawlGraph, max_in_flight: usize) -> (BTreeSet<String>, usize) {
    let mut harness = QueueHarness::new();
    let now = Instant::now();
    let method = HttpMethod::get();

    for seed in &graph.seeds {
        harness.admit_and_enqueue(Candidate::Seed {
            url: seed,
            declared: declared_get(&method),
        });
    }

    let mut visited = BTreeSet::new();
    let mut in_flight: VecDeque<(String, String)> = VecDeque::new();
    let mut peak_in_flight = 0_usize;
    let mut step = 0_usize;

    loop {
        while in_flight.len() < max_in_flight {
            let Some(admitted) = harness.queues.admit(now) else {
                break;
            };
            let url = harness
                .id_to_url
                .get(&admitted.id)
                .expect("admitted request has URL")
                .clone();
            in_flight.push_back((admitted.id, url));
        }
        peak_in_flight = peak_in_flight.max(in_flight.len());

        // Alternate FIFO and LIFO completion when N > 1 to exercise non-trivial interleaving.
        let popped = if step.is_multiple_of(2) {
            in_flight.pop_front()
        } else {
            in_flight.pop_back()
        };
        step += 1;

        let Some((_id, url)) = popped else {
            break;
        };
        let key = harness.queues.key(&url);
        harness.queues.ended(&key, now, Ended::Done);
        visited.insert(url.clone());

        let base = Url::parse(&url).expect("valid page URL");
        if let Some(links) = graph.edges.get(&url) {
            for href in links {
                harness.admit_and_enqueue(Candidate::Enqueue {
                    url: href,
                    base: &base,
                    from: &base,
                    declared: declared_get(&method),
                    narrowing: Narrowing::none(),
                    depth: 1,
                });
            }
        }
    }

    (visited, peak_in_flight)
}

proptest! {
    #![proptest_config(goodfetch_test_support::proptest_config())]

    /// `MR-2`: Concurrency 1 vs N (`2..=6`) yields the exact same canonical set
    /// of crawled URLs on arbitrary multi-host graphs with cycles and diamonds
    /// (#4229).
    #[test]
    fn mr2_concurrency_one_vs_n_visits_identical_url_set(
        graph in graph_strategy(),
        concurrency in 2_usize..=6,
    ) {
        let (visited_1, peak_1) = run_frontier_crawl(&graph, 1);
        let (visited_n, peak_n) = run_frontier_crawl(&graph, concurrency);

        prop_assert_eq!(&visited_1, &visited_n);
        prop_assert_eq!(peak_1, 1);
        // Non-vacuity: graph reached all nodes and concurrency > 1 actually ran concurrently.
        prop_assert!(visited_1.len() >= 3, "expected >= 3 visited nodes, got {}", visited_1.len());
        prop_assert!(peak_n >= 2 || graph.nodes.len() < 2);
    }

    /// `MR-3`: Permuting both the seed list and every page's outgoing links
    /// yields the exact same canonical set of crawled URLs (#4229).
    #[test]
    fn mr3_seed_and_link_permutation_preserves_visited_url_set(
        graph in graph_strategy(),
        rotate_by in 1_usize..17,
    ) {
        let mut permuted = graph.clone();
        if !permuted.seeds.is_empty() {
            permuted.seeds.reverse();
            let k = rotate_by % permuted.seeds.len();
            permuted.seeds.rotate_left(k);
        }
        for links in permuted.edges.values_mut() {
            if !links.is_empty() {
                links.reverse();
                let k = rotate_by % links.len();
                links.rotate_left(k);
            }
        }

        let (visited_original, _) = run_frontier_crawl(&graph, 1);
        let (visited_permuted, _) = run_frontier_crawl(&permuted, 1);

        prop_assert_eq!(&visited_original, &visited_permuted);
        // Non-vacuity: multi-node graph actually explored.
        prop_assert!(visited_original.len() >= 3);
    }

    /// `MR-5`: Redirect deduplication — whether target `C` is visited directly
    /// before redirect chain `A -> ... -> C` or reached via redirect first,
    /// `C` is deduplicated so it is never processed twice (#4229).
    #[test]
    fn mr5_redirect_chain_deduplicates_against_direct_visit_in_both_orders(
        hops in prop::collection::vec("[a-z]{2,6}", 1..=4),
        target_slug in "[a-z]{2,8}",
        tracker in prop::sample::select(vec!["utm_source=x", "gclid=99", "fbclid=abc"]),
    ) {
        let method = HttpMethod::get();
        let target_canonical = format!("https://shop.test/final/{target_slug}");
        let target_variant = format!("https://SHOP.TEST:443/final/{target_slug}?{tracker}#frag");
        let start_url = format!("https://shop.test/start/{}", hops[0]);
        let hop_urls: Vec<Url> = hops[1..]
            .iter()
            .enumerate()
            .map(|(i, h)| Url::parse(&format!("https://shop.test/hop/{i}/{h}")).expect("hop url"))
            .chain(std::iter::once(Url::parse(&target_variant).expect("target url")))
            .collect();

        // Order 1: direct visit to C first, then A -> ... -> C must detect Duplicate on final hop.
        {
            let conn = run_file();
            let scope = any_host_scope();
            let invariants = Invariants::new(scope.clone(), Bounds::default()).expect("inv");
            let policy = allow_all_policy();

            let direct = admit(
                &conn,
                &invariants,
                &policy,
                Candidate::Seed {
                    url: &target_canonical,
                    declared: declared_get(&method),
                },
                |_| Ok("req-direct".to_owned()),
            )
            .expect("admit direct");
            let direct_added = matches!(direct, Enqueued::Added { .. });
            prop_assert!(direct_added);

            let via_redirect = admit(
                &conn,
                &invariants,
                &policy,
                Candidate::Seed {
                    url: &start_url,
                    declared: declared_get(&method),
                },
                |_| Ok("req-redir".to_owned()),
            )
            .expect("admit start");
            let start_added = matches!(via_redirect, Enqueued::Added { .. });
            prop_assert!(start_added);

            let mut saw_duplicate = false;
            for hop_url in &hop_urls {
                let answer = identity::admit_hop(
                    &conn,
                    &scope,
                    None,
                    &policy,
                    "req-redir",
                    identity::HopRequest {
                        url: hop_url,
                        method: &method,
                        body: None,
                    },
                    true,
                )
                .expect("admit_hop");
                if answer == Hop::Duplicate {
                    saw_duplicate = true;
                    break;
                }
            }
            prop_assert!(saw_duplicate, "redirect to already-visited canonical target must deduplicate");
        }

        // Order 2: A -> ... -> C first (`admit_reached`), then direct visit to C must be Duplicate.
        {
            let conn = run_file();
            let scope = any_host_scope();
            let invariants = Invariants::new(scope.clone(), Bounds::default()).expect("inv");
            let policy = allow_all_policy();

            let via_redirect = admit(
                &conn,
                &invariants,
                &policy,
                Candidate::Seed {
                    url: &start_url,
                    declared: declared_get(&method),
                },
                |_| Ok("req-redir".to_owned()),
            )
            .expect("admit start");
            let start_added = matches!(via_redirect, Enqueued::Added { .. });
            prop_assert!(start_added);

            let store = VisitedStore::new(&conn);
            for hop_url in &hop_urls {
                let answer = identity::admit_hop(
                    &conn,
                    &scope,
                    None,
                    &policy,
                    "req-redir",
                    identity::HopRequest {
                        url: hop_url,
                        method: &method,
                        body: None,
                    },
                    true,
                )
                .expect("admit_hop");
                prop_assert_eq!(answer, Hop::Follow);
            }
            let final_url = hop_urls.last().expect("at least one hop");
            let reached = store
                .admit_reached(
                    "req-redir",
                    identity::HopRequest {
                        url: final_url,
                        method: &method,
                        body: None,
                    },
                )
                .expect("admit_reached");
            prop_assert_eq!(reached, Hop::Follow);

            let direct_after = admit(
                &conn,
                &invariants,
                &policy,
                Candidate::Seed {
                    url: &target_canonical,
                    declared: declared_get(&method),
                },
                |_| Ok("req-direct-after".to_owned()),
            )
            .expect("admit direct after redirect");
            let is_dup = matches!(
                direct_after,
                Enqueued::NotAdded {
                    reason: NotAddedReason::Duplicate,
                    ..
                }
            );
            prop_assert!(is_dup, "expected Duplicate after admit_reached, got {:?}", direct_after);
        }
    }

    /// `MR-9`: WHATWG URL parsing, link resolution, and fixed-rule URL key
    /// canonicalization are strictly idempotent across mixed-case hosts,
    /// default ports, dot segments, backslashes, tracking parameters,
    /// `;jsessionid=`, shuffled queries, Unicode, and fragments (#4229).
    #[test]
    fn mr9_whatwg_url_parse_and_url_key_are_idempotent(
        scheme in prop::sample::select(vec!["http", "HTTP", "https", "HTTPS"]),
        host in prop::sample::select(vec!["Example.COM", "bücher.example", "Sub.Domain.Test"]),
        port in prop::sample::select(vec!["", ":80", ":443", ":8080"]),
        seg1 in "[a-zA-Z0-9é]{1,6}",
        seg2 in "[a-zA-Z0-9]{1,6}",
        q_a in "[a-z0-9]{1,5}",
        q_b in "[a-z0-9]{1,5}",
        frag in "[a-z0-9]{0,5}",
    ) {
        let raw = format!(
            " {scheme}://{host}{port}/a/./{seg1}/../{seg2};jsessionid=ABC123?z={q_b}&utm_source=ad&a={q_a}&gclid=1#{frag} "
        );
        let once = parse(&raw, None).expect("valid http/https URL");
        let twice = parse(once.as_str(), None).expect("re-parse valid URL");
        prop_assert_eq!(twice.as_str(), once.as_str());

        let key_once = url_key(&once);
        let key_once_parsed = parse(&key_once, None).expect("url_key is a valid URL");
        let key_twice = url_key(&key_once_parsed);
        prop_assert_eq!(&key_twice, &key_once);

        // Link resolution idempotence against an arbitrary base.
        let base = Url::parse("https://other.test/dir/index.html").expect("base");
        let resolved_once = parse_link(once.as_str(), &base, UTF_8).expect("resolve once");
        let resolved_twice = parse_link(resolved_once.as_str(), &base, UTF_8).expect("resolve twice");
        prop_assert_eq!(resolved_twice.as_str(), resolved_once.as_str());

        // Non-vacuity: canonical key stripped tracking params, fragment, and jsessionid.
        prop_assert_ne!(raw.trim(), key_once.as_str());
        prop_assert!(!key_once.contains("utm_source"));
        prop_assert!(!key_once.contains("jsessionid"));
        prop_assert!(!key_once.contains('#'));
    }
}
