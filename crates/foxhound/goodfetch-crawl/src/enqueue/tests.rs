//! A handler's enqueue measured against the scope the run file holds, in
//! process on a run file in memory (spec #581: pure rules and run state in
//! process).

#![expect(
    clippy::disallowed_methods,
    reason = "a test's own statements, on no Shared path (ADR 0140)"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::sync::Arc;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::mask::{Masks, Redaction};
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_frontier::payload::Payload;
use goodfetch_frontier::trap_links::{self, Mark, Seen, Sight};
use goodfetch_frontier::{
    BOUNDS_TABLES, Encoding, Narrowing, Patterns, SCOPE_TABLES, Scope, ScopeStrategy, Url,
    VISITED_TABLES,
};
use goodfetch_memory_site::{MemorySite, Page};
use goodfetch_protocol::foxhound::crawl::Seed;
use goodfetch_protocol::foxhound::frontier::{
    CrawlRequestEnqueueLinksParams, CrawlRequestEnqueueParams, Enqueued, EnqueuedLink,
    EnqueuedLinks, NotAddedReason,
};
use goodfetch_test_support::TestEnv;
use rusqlite::Connection;
use serde_json::{Value, json};

use super::links::{Chosen, Reading, mark_suspected};
use crate::invariants::{Invariants, fixture};
use crate::labels::Fragments;
use crate::run_state::admission::{LinksBatch, LinksRequest, enqueue as add, links as admit_links};
use crate::staging::{Marked, Staging};
use crate::start::tests::{Reply, crawl_on, dependencies, engine_with, run_file, run_folder};
use crate::work_items;

/// A run file in memory under a `same_domain` scope, holding the seed
/// `http://shop.test/` leased to its first attempt, with the lease epoch
/// of that attempt.
fn leased() -> (Connection, u64) {
    let connection = Connection::open_in_memory().unwrap();
    for statement in work_items::TABLES
        .statements
        .iter()
        .chain(crate::labels::TABLES.statements)
        .chain(goodfetch_dataset::TABLES.statements)
        .chain(VISITED_TABLES.statements)
        .chain(SCOPE_TABLES.statements)
        .chain(BOUNDS_TABLES.statements)
        .chain(goodfetch_frontier::RULES_TABLES.statements)
        .chain(goodfetch_frontier::payload::TABLES.statements)
        .chain(crate::invariants::fixture::PAGE_DECLARED.statements)
        .chain(goodfetch_frontier::sitemap::TABLES.statements)
        .chain(goodfetch_frontier::syndication::TABLES.statements)
        .chain(goodfetch_frontier::trap_links::TABLES.statements)
    {
        connection.execute(statement, []).unwrap();
    }
    let scope = Scope::new(
        ScopeStrategy::SameDomain,
        Patterns::default(),
        Patterns::default(),
    );
    scope.record(&connection).unwrap();
    let seed: Seed =
        serde_json::from_value(json!({ "url": "http://shop.test/", "label": "page" })).unwrap();
    let invariants = Invariants::read(&connection, Fragments::read(&connection).unwrap()).unwrap();
    work_items::admit_seeds(
        &connection,
        &mut work_items::Positions::of(&connection).unwrap(),
        &invariants,
        &every_host(),
        &fixture::checked(&invariants, [seed]),
    )
    .unwrap();
    let leased = work_items::lease(&connection, &["1".to_owned()]).unwrap();
    (connection, leased[0].lease_epoch)
}

fn every_host() -> Policy {
    Policy::new(&["*"], &[] as &[&str]).unwrap()
}

/// The scope a Run recorded as it began decides every enqueue of the Run,
/// since the invariants an enqueue is measured against read it from the run
/// file as the Run resumes, and from no setting, so a resume under other
/// `crawl.scope.*` values never moves it (ADR 0102):
/// a `same_domain` crawl's subdomain is added, a sister domain is not.
///
/// Covers: story:6-224, setting:crawl.scope.strategy
#[test]
fn an_enqueue_is_measured_against_the_scope_the_run_recorded() {
    let (connection, lease_epoch) = leased();
    let invariants = Invariants::read(&connection, Fragments::read(&connection).unwrap()).unwrap();
    let enqueue = |url: &str| {
        let params: CrawlRequestEnqueueParams = serde_json::from_value(json!({
            "run_id": "scoped",
            "crawl_request_id": "1",
            "lease_epoch": lease_epoch,
            "url": url,
            "label": "page",
        }))
        .unwrap();
        add(
            &connection,
            &mut work_items::Positions::of(&connection).unwrap(),
            (&every_host(), &invariants),
            (&params, None),
            None,
            &CountedWork::default(),
        )
        .unwrap()
        .unwrap()
        .map_err(|error| error.code())
        .unwrap()
    };

    let answers = [
        enqueue("http://cdn.shop.test/a"),
        enqueue("http://shop-outlet.test/a"),
    ];

    assert_eq!(
        answers,
        [
            Enqueued::Added {
                id: "2".to_owned(),
                url: "http://cdn.shop.test/a".to_owned()
            },
            Enqueued::NotAdded {
                reason: NotAddedReason::OutOfScope,
                url: "http://shop-outlet.test/a".to_owned()
            },
        ]
    );
}

/// A staged enqueue's Payload is checked against its Label's schema and
/// serialized once, as its call stages it: its attempt's commit adds the
/// request, with that Payload, at the ID the call answered, and validates,
/// serializes and compiles nothing, reading no invariant (#2069).
///
/// Covers: story:6-236
#[test]
fn a_staged_enqueue_is_checked_once_and_its_commit_adds_it_with_its_payload() {
    const ROWS: [Row; 5] = [
        Row::PayloadValidations,
        Row::PayloadSerializations,
        Row::PayloadCompilations,
        Row::BatchInvariantReads,
        Row::BatchCompilations,
    ];
    let (connection, lease_epoch) = leased();
    connection
        .execute(
            "UPDATE payload_labels SET schema = ?1, hash = 'h' WHERE label = 'page'",
            [json!({ "type": "object", "required": ["sku"] }).to_string()],
        )
        .unwrap();
    let invariants = Invariants::read(&connection, Fragments::read(&connection).unwrap()).unwrap();
    let work = CountedWork::default();
    let params: CrawlRequestEnqueueParams = serde_json::from_value(json!({
        "run_id": "scoped",
        "crawl_request_id": "1",
        "lease_epoch": lease_epoch,
        "url": "http://shop.test/a",
        "label": "page",
    }))
    .unwrap();
    let payload = Arc::new(Payload::of(json!({ "sku": 7 }), &work));
    let staging = Staging::default();
    staging.open(
        goodfetch_protocol::run::CrawlRequestRef {
            id: "1".to_owned(),
            url: "http://shop.test/a".to_owned(),
            label: "page".to_owned(),
        },
        lease_epoch,
    );

    let answered = staging
        .admit(&connection, "1", lease_epoch, |connection, positions| {
            add(
                connection,
                positions,
                (&every_host(), &invariants),
                (&params, Some(&payload)),
                None,
                &work,
            )
        })
        .unwrap()
        .unwrap()
        .map_err(|error| error.code())
        .unwrap();
    let staged = ROWS.map(|row| work.read(row));
    let held_before: Option<String> = work_items::url_of(&connection, "2").unwrap();
    let not_added = staging
        .take("1", lease_epoch)
        .admit(&connection, None)
        .unwrap()
        .not_added;

    assert_eq!(
        (
            answered,
            held_before,
            not_added,
            work_items::url_of(&connection, "2").unwrap(),
            goodfetch_frontier::payload::of_request(&connection, "2").unwrap(),
            staged,
            ROWS.map(|row| work.read(row)),
        ),
        (
            Enqueued::Added {
                id: "2".to_owned(),
                url: "http://shop.test/a".to_owned()
            },
            None,
            Vec::new(),
            Some("http://shop.test/a".to_owned()),
            Some(json!({ "sku": 7 })),
            [1, 1, 0, 0, 0],
            [1, 1, 0, 0, 0],
        )
    );
}

fn utf8() -> &'static Encoding {
    Encoding::for_label(b"utf-8").expect("invariant: utf-8 is a known encoding")
}

fn links_request(lease_epoch: u64, limit: Option<u64>) -> LinksRequest {
    let params: CrawlRequestEnqueueLinksParams = serde_json::from_value(json!({
        "run_id": "scoped",
        "crawl_request_id": "1",
        "lease_epoch": lease_epoch,
        "locator": { "page_id": "p1", "selector": "a[href]" },
        "label": "page",
        "limit": limit,
    }))
    .unwrap();
    LinksRequest::of(&params)
}

fn reading<'a>(
    invariants: &'a Invariants,
    egress: &'a Policy,
    base: &'a Url,
    work: &'a CountedWork,
) -> Reading<'a> {
    Reading {
        invariants,
        egress,
        label: "page",
        keeps_fragment: invariants.keeps_fragment("page"),
        avoids_trap_links: invariants.avoids_trap_links("page"),
        base,
        encoding: utf8(),
        narrowing: Narrowing::none(),
        work,
    }
}

fn added(id: &str, url: &str) -> EnqueuedLink {
    EnqueuedLink::Added {
        id: id.to_owned(),
        url: url.to_owned(),
    }
}

fn not_added(reason: NotAddedReason, url: &str) -> EnqueuedLink {
    EnqueuedLink::NotAdded {
        reason,
        url: url.to_owned(),
    }
}

/// Repeated `href`s in a single `Reading` batch invoke `key_link` only once
/// per unique `href`, preserving every occurrence's order, scope, and refusal
/// reason (#4793).
///
/// Covers: operation:crawl_request.enqueue_links
#[test]
fn repeated_addresses_are_keyed_once_per_batch_and_preserve_order_and_reasons() {
    let (connection, lease_epoch) = leased();
    let invariants = Invariants::read(&connection, Fragments::read(&connection).unwrap()).unwrap();
    let egress = every_host();
    let base = Url::parse("http://shop.test/catalog/").unwrap();
    let work = CountedWork::default();
    let reader = reading(&invariants, &egress, &base, &work);
    let visible = Sight::Markup(Seen::default());

    let mut refused = None;
    let mut key_calls = 0usize;
    let links = reader.read_with(
        [
            (Some("/item/1".to_owned()), visible, Chosen::Payload(None)),
            (Some("/item/1".to_owned()), visible, Chosen::Payload(None)),
            (None, visible, Chosen::Payload(None)),
            (Some("/item/1".to_owned()), visible, Chosen::Skipped),
            (
                Some("http://other.test/out".to_owned()),
                visible,
                Chosen::Payload(None),
            ),
            (
                Some("http://other.test/out".to_owned()),
                visible,
                Chosen::Payload(None),
            ),
            (
                Some("javascript:void(0)".to_owned()),
                visible,
                Chosen::Payload(None),
            ),
            (
                Some("javascript:void(0)".to_owned()),
                visible,
                Chosen::Payload(None),
            ),
        ],
        &mut refused,
        |href| {
            key_calls += 1;
            reader.key(href)
        },
    );
    assert!(refused.is_none());
    assert_eq!(key_calls, 3);

    let batch = LinksBatch {
        request: links_request(lease_epoch, None),
        invariants,
        links,
        refused_payload: refused,
    };
    let mut positions = work_items::Positions::of(&connection).unwrap();
    let admitted = admit_links(&connection, &mut positions, &batch)
        .unwrap()
        .unwrap()
        .unwrap();

    assert_eq!(
        admitted.links.links,
        vec![
            added("2", "http://shop.test/item/1"),
            not_added(NotAddedReason::Duplicate, "/item/1"),
            EnqueuedLink::NoLink,
            EnqueuedLink::SkippedByPayload {
                url: "/item/1".to_owned(),
            },
            not_added(NotAddedReason::OutOfScope, "http://other.test/out"),
            not_added(NotAddedReason::OutOfScope, "http://other.test/out"),
            not_added(NotAddedReason::UnsupportedScheme, "javascript:void(0)"),
            not_added(NotAddedReason::UnsupportedScheme, "javascript:void(0)"),
        ]
    );
}

/// Caching repeated `href`s preserves `limit` enforcement in document order
/// across repeated and unique links (#4793).
///
/// Covers: operation:crawl_request.enqueue_links
#[test]
fn repeated_addresses_still_enforce_link_limit_in_document_order() {
    let (connection, lease_epoch) = leased();
    let invariants = Invariants::read(&connection, Fragments::read(&connection).unwrap()).unwrap();
    let egress = every_host();
    let base = Url::parse("http://shop.test/catalog/").unwrap();
    let work = CountedWork::default();
    let reader = reading(&invariants, &egress, &base, &work);
    let visible = Sight::Markup(Seen::default());

    let mut refused = None;
    let mut key_calls = 0usize;
    let links = reader.read_with(
        [
            (Some("/item/1".to_owned()), visible, Chosen::Payload(None)),
            (Some("/item/1".to_owned()), visible, Chosen::Payload(None)),
            (Some("/item/2".to_owned()), visible, Chosen::Payload(None)),
            (Some("/item/2".to_owned()), visible, Chosen::Payload(None)),
        ],
        &mut refused,
        |href| {
            key_calls += 1;
            reader.key(href)
        },
    );
    assert_eq!(key_calls, 2);

    let batch = LinksBatch {
        request: links_request(lease_epoch, Some(1)),
        invariants,
        links,
        refused_payload: refused,
    };
    let mut positions = work_items::Positions::of(&connection).unwrap();
    let admitted = admit_links(&connection, &mut positions, &batch)
        .unwrap()
        .unwrap()
        .unwrap();

    assert_eq!(
        admitted.links.links,
        vec![
            added("2", "http://shop.test/item/1"),
            not_added(NotAddedReason::LinkLimit, "/item/1"),
            not_added(NotAddedReason::LinkLimit, "/item/2"),
            not_added(NotAddedReason::LinkLimit, "/item/2"),
        ]
    );
}

/// Caching a repeated `href` still runs Payload schema validation on every
/// occurrence so a bad Payload on a duplicate link refuses the batch (#4793).
///
/// Covers: operation:crawl_request.enqueue_links
#[test]
fn repeated_addresses_still_validate_each_occurrences_payload() {
    let (connection, _) = leased();
    connection
        .execute(
            "UPDATE payload_labels SET schema = ?1, hash = 'h' WHERE label = 'page'",
            [json!({ "type": "object", "required": ["sku"] }).to_string()],
        )
        .unwrap();
    let invariants = Invariants::read(&connection, Fragments::read(&connection).unwrap()).unwrap();
    let egress = every_host();
    let base = Url::parse("http://shop.test/catalog/").unwrap();
    let work = CountedWork::default();
    let reader = reading(&invariants, &egress, &base, &work);
    let visible = Sight::Markup(Seen::default());
    let valid_payload = Some(Arc::new(Payload::of(json!({ "sku": 1 }), &work)));
    let bad_payload = Some(Arc::new(Payload::of(json!({ "wrong": 1 }), &work)));

    let mut refused = None;
    let mut key_calls = 0usize;
    let _ = reader.read_with(
        [
            (
                Some("/item/1".to_owned()),
                visible,
                Chosen::Payload(valid_payload),
            ),
            (
                Some("/item/1".to_owned()),
                visible,
                Chosen::Payload(bad_payload),
            ),
        ],
        &mut refused,
        |href| {
            key_calls += 1;
            reader.key(href)
        },
    );

    assert_eq!(key_calls, 1);
    assert_eq!(
        refused.as_ref().map(goodfetch_engine::CallError::code),
        Some("payload_invalid")
    );
}

/// Caching is scoped strictly to one `Reading` batch, so identical relative
/// `href`s resolve against each document's own `<base>` URL (#4793).
///
/// Covers: operation:crawl_request.enqueue_links
#[test]
fn changed_base_resolves_identical_relative_hrefs_independently_across_batches() {
    let (connection, lease_epoch) = leased();
    let invariants = Invariants::read(&connection, Fragments::read(&connection).unwrap()).unwrap();
    let egress = every_host();
    let work = CountedWork::default();
    let visible = Sight::Markup(Seen::default());
    let mut positions = work_items::Positions::of(&connection).unwrap();

    let base_a = Url::parse("http://shop.test/a/").unwrap();
    let reader_a = reading(&invariants, &egress, &base_a, &work);
    let mut refused_a = None;
    let mut calls_a = 0usize;
    let links_a = reader_a.read_with(
        [
            (Some("item/42".to_owned()), visible, Chosen::Payload(None)),
            (Some("item/42".to_owned()), visible, Chosen::Payload(None)),
        ],
        &mut refused_a,
        |href| {
            calls_a += 1;
            reader_a.key(href)
        },
    );
    let admitted_a = admit_links(
        &connection,
        &mut positions,
        &LinksBatch {
            request: links_request(lease_epoch, None),
            invariants: invariants.clone(),
            links: links_a,
            refused_payload: refused_a,
        },
    )
    .unwrap()
    .unwrap()
    .unwrap();

    let base_b = Url::parse("http://shop.test/b/").unwrap();
    let reader_b = reading(&invariants, &egress, &base_b, &work);
    let mut refused_b = None;
    let mut calls_b = 0usize;
    let links_b = reader_b.read_with(
        [
            (Some("item/42".to_owned()), visible, Chosen::Payload(None)),
            (Some("item/42".to_owned()), visible, Chosen::Payload(None)),
        ],
        &mut refused_b,
        |href| {
            calls_b += 1;
            reader_b.key(href)
        },
    );
    let admitted_b = admit_links(
        &connection,
        &mut positions,
        &LinksBatch {
            request: links_request(lease_epoch, None),
            invariants,
            links: links_b,
            refused_payload: refused_b,
        },
    )
    .unwrap()
    .unwrap()
    .unwrap();

    assert_eq!((calls_a, calls_b), (1, 1));
    assert_eq!(
        admitted_a.links.links,
        vec![
            EnqueuedLink::Added {
                id: "2".to_owned(),
                url: "http://shop.test/a/item/42".to_owned(),
            },
            EnqueuedLink::NotAdded {
                reason: NotAddedReason::Duplicate,
                url: "item/42".to_owned(),
            },
        ]
    );
    assert_eq!(
        admitted_b.links.links,
        vec![
            EnqueuedLink::Added {
                id: "3".to_owned(),
                url: "http://shop.test/b/item/42".to_owned(),
            },
            EnqueuedLink::NotAdded {
                reason: NotAddedReason::Duplicate,
                url: "item/42".to_owned(),
            },
        ]
    );
}

/// Two differently hidden occurrences of the same `href` each keep their own
/// `Sight` trap verdict: browser layout traps are refused without entering the
/// key cache, while markup-hidden and revealable occurrences share the keyed
/// URL yet apply their own trap marks (#4793).
///
/// Covers: operation:crawl_request.enqueue_links
#[test]
fn two_differently_hidden_links_to_the_same_href_keep_each_occurrences_trap_verdict() {
    let (connection, lease_epoch) = leased();
    let invariants = Invariants::read(&connection, Fragments::read(&connection).unwrap()).unwrap();
    let egress = every_host();
    let base = Url::parse("http://shop.test/").unwrap();
    let work = CountedWork::default();
    let reader = reading(&invariants, &egress, &base, &work);

    let layout_no_box = Sight::Layout(Seen {
        no_box: true,
        ..Seen::default()
    });
    let layout_aria_hidden = Sight::Layout(Seen {
        aria_hidden: true,
        ..Seen::default()
    });
    let markup_no_box = Sight::Markup(Seen {
        no_box: true,
        ..Seen::default()
    });
    let markup_aria_hidden = Sight::Markup(Seen {
        aria_hidden: true,
        ..Seen::default()
    });
    let markup_revealable = Sight::Markup(Seen {
        no_box: true,
        revealable: true,
        ..Seen::default()
    });

    let mut refused = None;
    let mut key_calls = 0usize;
    let links = reader.read_with(
        [
            (
                Some("/trap".to_owned()),
                layout_no_box,
                Chosen::Payload(None),
            ),
            (
                Some("/trap".to_owned()),
                layout_aria_hidden,
                Chosen::Payload(None),
            ),
            (
                Some("/trap".to_owned()),
                markup_no_box,
                Chosen::Payload(None),
            ),
            (
                Some("/trap".to_owned()),
                markup_aria_hidden,
                Chosen::Payload(None),
            ),
            (
                Some("/trap".to_owned()),
                markup_revealable,
                Chosen::Payload(None),
            ),
        ],
        &mut refused,
        |href| {
            key_calls += 1;
            reader.key(href)
        },
    );
    // The two layout traps return `Link::Trap` before keying; the three markup
    // occurrences share one `key_link` call.
    assert_eq!(key_calls, 1);

    let mut positions = work_items::Positions::of(&connection).unwrap();
    let admitted = admit_links(
        &connection,
        &mut positions,
        &LinksBatch {
            request: links_request(lease_epoch, None),
            invariants,
            links,
            refused_payload: refused,
        },
    )
    .unwrap()
    .unwrap()
    .unwrap();

    assert_eq!(
        admitted.links.links,
        vec![
            not_added(NotAddedReason::TrapLink, "/trap"),
            not_added(NotAddedReason::TrapLink, "/trap"),
            added("2", "http://shop.test/trap"),
            not_added(NotAddedReason::Duplicate, "/trap"),
            not_added(NotAddedReason::Duplicate, "/trap"),
        ]
    );
    assert_eq!(
        admitted.suspected,
        vec![("2".to_owned(), "http://shop.test/trap".to_owned())]
    );
    // The 3rd keyed occurrence is revealable, upgrading the stored Hidden mark
    // to Revealable even though its `Keyed` value came from the batch cache.
    assert_eq!(
        trap_links::suspected(&connection, "2").unwrap(),
        Some(Mark::Revealable)
    );
}

/// A later visible occurrence of the same `href` clears a suspected trap mark,
/// both within the same cached batch and in a subsequent batch (#4793).
///
/// Covers: operation:crawl_request.enqueue_links
#[test]
fn a_later_visible_occurrence_clears_a_suspected_trap_mark_on_the_same_href() {
    let (connection, lease_epoch) = leased();
    let invariants = Invariants::read(&connection, Fragments::read(&connection).unwrap()).unwrap();
    let egress = every_host();
    let base = Url::parse("http://shop.test/").unwrap();
    let work = CountedWork::default();
    let reader = reading(&invariants, &egress, &base, &work);
    let hidden = Sight::Markup(Seen {
        no_box: true,
        ..Seen::default()
    });
    let visible = Sight::Markup(Seen::default());

    let mut refused = None;
    let mut key_calls = 0usize;
    let links = reader.read_with(
        [
            (Some("/promo".to_owned()), hidden, Chosen::Payload(None)),
            (Some("/promo".to_owned()), visible, Chosen::Payload(None)),
            (
                Some("/still-hidden".to_owned()),
                hidden,
                Chosen::Payload(None),
            ),
        ],
        &mut refused,
        |href| {
            key_calls += 1;
            reader.key(href)
        },
    );
    assert_eq!(key_calls, 2);

    let mut positions = work_items::Positions::of(&connection).unwrap();
    let admitted = admit_links(
        &connection,
        &mut positions,
        &LinksBatch {
            request: links_request(lease_epoch, None),
            invariants: invariants.clone(),
            links,
            refused_payload: refused,
        },
    )
    .unwrap()
    .unwrap()
    .unwrap();

    assert_eq!(
        admitted.links.links,
        vec![
            EnqueuedLink::Added {
                id: "2".to_owned(),
                url: "http://shop.test/promo".to_owned(),
            },
            EnqueuedLink::NotAdded {
                reason: NotAddedReason::Duplicate,
                url: "/promo".to_owned(),
            },
            EnqueuedLink::Added {
                id: "3".to_owned(),
                url: "http://shop.test/still-hidden".to_owned(),
            },
        ]
    );
    // Same-batch visible occurrence cleared "/promo", while "/still-hidden" stays Hidden.
    assert_eq!(trap_links::suspected(&connection, "2").unwrap(), None);
    assert_eq!(
        trap_links::suspected(&connection, "3").unwrap(),
        Some(Mark::Hidden)
    );

    // Later batch revealing "/still-hidden" clears its mark too.
    let mut refused_2 = None;
    let links_2 = reader.read(
        [(
            Some("/still-hidden".to_owned()),
            visible,
            Chosen::Payload(None),
        )],
        &mut refused_2,
    );
    let _ = admit_links(
        &connection,
        &mut positions,
        &LinksBatch {
            request: links_request(lease_epoch, None),
            invariants,
            links: links_2,
            refused_payload: refused_2,
        },
    )
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(trap_links::suspected(&connection, "3").unwrap(), None);
}

fn enqueue_selectors_on_html(
    env: &TestEnv,
    run_id: &str,
    html: &'static str,
    selectors: &[&'static str],
) -> Vec<EnqueuedLinks> {
    let site = MemorySite::new(move |url| match url.path() {
        "/" => Page::html(html),
        _ => Page::html("<html><body><p>leaf</p></body></html>"),
    });
    let engine = engine_with(site.tiers());
    let replies = crawl_on(
        &engine,
        || dependencies(env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": [{ "url": "https://shop.test/", "label": "page" }],
                        "labels": { "page": {} },
                        "settings": { "crawl": { "handler": { "concurrency": 1 } } },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler = |params: &Value| {
                if params["crawl_request"]["url"] != json!("https://shop.test/") {
                    return Reply::Records(vec![json!({ "ok": true })]);
                }
                let calls = selectors
                    .iter()
                    .map(|selector| {
                        (
                            "crawl_request.enqueue_links",
                            json!({
                                "run_id": params["run_id"],
                                "crawl_request_id": params["crawl_request"]["id"],
                                "lease_epoch": params["lease_epoch"],
                                "locator": { "page_id": params["page_id"], "selector": selector },
                                "label": "page",
                            }),
                        )
                    })
                    .collect();
                Reply::Calls(calls, Box::new(Reply::Records(vec![json!({ "ok": true })])))
            };
            client
                .call("run.finish", json!({ "run_id": run_id }), &mut handler)
                .await;
            client.replies.clone()
        },
    )
    .0;
    replies
        .into_iter()
        .map(|reply| serde_json::from_value(reply["result"].clone()).expect("EnqueuedLinks"))
        .collect()
}

/// Malformed HTML with `<base>`, repeated addresses, hidden ancestors, a later
/// reveal, and a structural-reader selector (`div.cards > a[href]`) preserves
/// every occurrence, order, resolved URL, reason, and suspected trap mark
/// (#4793).
///
/// Covers: operation:crawl_request.enqueue_links
#[test]
fn malformed_html_base_hidden_ancestors_later_reveal_and_structural_reader_fallback_preserve_every_link_decision()
 {
    let env = TestEnv::new();
    let malformed = concat!(
        "<!doctype html><head><base href=\"https://shop.test/catalog/\">",
        "<body><div style=\"display:none\"><p><a href=\"reveal-me\">hidden</a>",
        "<a href=\"stay-hidden\">still hidden</a></div>",
        "<details><div hidden><a href=\"menu-item\">menu</a></div></details>",
        "<div class=\"cards\"><a href=\"widget\">one</a><a href=\"widget\">two</a>",
        "<a href=\"reveal-me\">visible</a>",
        "<a href=\"https://other.test/ext\">ext1</a><a href=\"https://other.test/ext\">ext2</a>",
        "<a href=\"javascript:void(0)\">js1</a><a href=\"javascript:void(0)\">js2</a>",
        "<a href=\"broken\" unclosed>",
    );
    let replies = enqueue_selectors_on_html(
        &env,
        "malformed-links",
        malformed,
        &["a[href]", "div.cards > a[href]"],
    );
    assert_eq!(replies.len(), 2);
    assert_eq!(
        replies[0].links,
        vec![
            added("2", "https://shop.test/catalog/reveal-me"),
            added("3", "https://shop.test/catalog/stay-hidden"),
            added("4", "https://shop.test/catalog/menu-item"),
            added("5", "https://shop.test/catalog/widget"),
            not_added(NotAddedReason::Duplicate, "widget"),
            not_added(NotAddedReason::Duplicate, "reveal-me"),
            not_added(NotAddedReason::OutOfScope, "https://other.test/ext"),
            not_added(NotAddedReason::OutOfScope, "https://other.test/ext"),
            not_added(NotAddedReason::UnsupportedScheme, "javascript:void(0)"),
            not_added(NotAddedReason::UnsupportedScheme, "javascript:void(0)"),
            added("6", "https://shop.test/catalog/broken"),
        ]
    );
    assert_eq!(
        replies[1].links,
        vec![
            not_added(NotAddedReason::Duplicate, "widget"),
            not_added(NotAddedReason::Duplicate, "widget"),
            not_added(NotAddedReason::Duplicate, "reveal-me"),
            not_added(NotAddedReason::OutOfScope, "https://other.test/ext"),
            not_added(NotAddedReason::OutOfScope, "https://other.test/ext"),
            not_added(NotAddedReason::UnsupportedScheme, "javascript:void(0)"),
            not_added(NotAddedReason::UnsupportedScheme, "javascript:void(0)"),
            not_added(NotAddedReason::Duplicate, "broken"),
        ]
    );

    let conn = run_file(&env, "malformed-links");
    let mark_of = |url: &str| {
        let id: String = conn
            .query_row("SELECT id FROM work_items WHERE url = ?1", [url], |row| {
                row.get(0)
            })
            .unwrap();
        trap_links::suspected(&conn, &id).unwrap()
    };
    assert_eq!(mark_of("https://shop.test/catalog/reveal-me"), None);
    assert_eq!(
        mark_of("https://shop.test/catalog/stay-hidden"),
        Some(Mark::Hidden)
    );
    assert_eq!(
        mark_of("https://shop.test/catalog/menu-item"),
        Some(Mark::Revealable)
    );
}

/// `mark_suspected` writes `trap_link_suspected` Provenance entries when
/// `provenance.log` is on and exits early without opening or spawning the trace
/// writer when `provenance.log` is off (#4887).
///
/// Covers: setting:provenance.log, operation:crawl_request.enqueue_links
#[test]
fn mark_suspected_respects_provenance_log_setting() {
    let env = TestEnv::new();
    let suspected = vec![
        Marked {
            id: "2".to_owned(),
            url: "https://shop.test/hidden".to_owned(),
            mark: Mark::Hidden,
        },
        Marked {
            id: "3".to_owned(),
            url: "https://shop.test/menu".to_owned(),
            mark: Mark::Revealable,
        },
    ];

    let off_dir = env.home().join("trace-off");
    let on_dir = env.home().join("trace-on");
    let work_off = CountedWork::default();
    let work_on = CountedWork::default();

    goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let masks = Masks::new();
        let trace_off = RunTrace::new(
            Arc::clone(&owner),
            &off_dir,
            masks.for_run(Redaction::On),
            work_off.clone(),
            false,
        );
        mark_suspected(&trace_off, "1", &suspected).await;

        let trace_on = RunTrace::new(
            Arc::clone(&owner),
            &on_dir,
            masks.for_run(Redaction::On),
            work_on.clone(),
            true,
        );
        mark_suspected(&trace_on, "1", &suspected).await;

        drop(trace_off);
        drop(trace_on);
        owner.stop().await;
    });

    assert!(
        !off_dir.join("trace").join("provenance.jsonl").exists(),
        "provenance.log=false must not create provenance.jsonl"
    );
    assert_eq!(
        (
            work_off.read(Row::RunTraceFileOpens),
            work_off.read(Row::RunTraceRunFileOpens),
            work_off.read(Row::RunTraceSpawns),
            work_off.read(Row::RunTraceRunSpawns),
        ),
        (0, 0, 0, 0),
        "provenance.log=false must not open or spawn the RunTrace writer"
    );

    let logged: Vec<Value> = std::fs::read_to_string(on_dir.join("trace").join("provenance.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        logged,
        vec![
            json!({
                "action": trap_links::SUSPECTED_ACTION,
                "crawl_request_id": "2",
                "url": "https://shop.test/hidden",
                "from": "1",
                "revealable": false,
            }),
            json!({
                "action": trap_links::SUSPECTED_ACTION,
                "crawl_request_id": "3",
                "url": "https://shop.test/menu",
                "from": "1",
                "revealable": true,
            }),
        ]
    );
}

/// A code-free crawl with `provenance.log: false` and `dataset.records: false`
/// still stores suspected trap marks (`Hidden` and `Revealable`) in `run.sqlite`
/// without creating `trace/provenance.jsonl` (#4887).
///
/// Covers: setting:provenance.log, setting:dataset.records, operation:crawl_request.enqueue_links
#[test]
fn suspected_trap_marks_persist_when_provenance_log_and_records_are_off() {
    let env = TestEnv::new();
    let site = MemorySite::new(|url| match url.path() {
        "/" => Page::html(
            "<!doctype html><html><head></head><body>\
            <div style=\"display:none\"><a href=\"/hidden\">hidden</a></div>\
            <details><div hidden><a href=\"/menu\">menu</a></div></details>\
            </body></html>",
        ),
        _ => Page::html("<!doctype html><html><head></head><body><p>leaf</p></body></html>"),
    });
    let engine = engine_with(site.tiers());
    let report = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "suspected-prov-off",
                        "seeds": [{ "url": "https://shop.test/", "label": "page" }],
                        "datasets": [],
                        "extraction": { "formats": {}, "follow": "scope" },
                        "settings": {
                            "dataset": { "records": false },
                            "provenance": { "log": false },
                            "frontier": { "learning": false },
                            "fetch": { "tier": "http" },
                            "crawl": { "handler": { "concurrency": 1 } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "suspected-prov-off" }),
                    &mut |_| Reply::Silent,
                )
                .await["result"]
                .clone()
        },
    )
    .0;

    assert_eq!(report["requests"]["succeeded"], json!(3), "{report}");
    assert!(
        !run_folder(&env, "suspected-prov-off")
            .join("trace")
            .join("provenance.jsonl")
            .exists()
    );
    let conn = run_file(&env, "suspected-prov-off");
    let mark_of = |url: &str| {
        let id: String = conn
            .query_row("SELECT id FROM work_items WHERE url = ?1", [url], |row| {
                row.get(0)
            })
            .unwrap();
        trap_links::suspected(&conn, &id).unwrap()
    };
    assert_eq!(mark_of("https://shop.test/hidden"), Some(Mark::Hidden));
    assert_eq!(mark_of("https://shop.test/menu"), Some(Mark::Revealable));
}
