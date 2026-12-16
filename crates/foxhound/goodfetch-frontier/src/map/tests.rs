use goodfetch_engine::egress::Policy;
use goodfetch_engine::response_limits::Limits as ResponseLimits;
use goodfetch_protocol::foxhound::frontier::{NotAddedReason, PathBudget};
use goodfetch_protocol::foxhound::map::{
    AdmissionDecision, CandidateSourceOccurrence, MapLimits, MapOmissionKind, MapPriority,
    MapPriorityRule, MapSourceKind, MapSourceOutcome, MapStatus,
};
use rusqlite::Connection;
use url::Url;

use super::{
    CompiledPriority, EffectiveMapLimits, MapCandidateInput, MapCollector, SitemapQueueDecision,
    SitemapReadOutcome, evaluate_candidate, evaluate_redirect_hop, paginate_result,
};
use crate::{BOUNDS_TABLES, Bounds, Invariants, RULES_TABLES, SCOPE_TABLES, Scope, VISITED_TABLES};

fn setup_db() -> Connection {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let conn = Connection::open_in_memory().expect("in-memory sqlite");
    for tables in [
        &VISITED_TABLES,
        &SCOPE_TABLES,
        &BOUNDS_TABLES,
        &RULES_TABLES,
    ] {
        for stmt in tables.statements {
            conn.execute_batch(stmt).expect("create table");
        }
    }
    conn
}

fn table_count(conn: &Connection, table: &str) -> i64 {
    conn.prepare_cached(&format!("SELECT COUNT(*) FROM {table}"))
        .expect("prepare count")
        .query_row([], |row| row.get(0))
        .expect("count rows")
}

#[test]
fn evaluate_candidate_is_strictly_read_only_and_observes_live_rule_mutations() {
    let conn = setup_db();
    let scope = Scope::default();
    let bounds = Bounds {
        max_requests: Some(2),
        path_budgets: vec![PathBudget {
            pattern: goodfetch_protocol::foxhound::frontier::LinkPattern::Glob(
                "/blog/*".to_owned(),
            ),
            max_requests: 1,
        }],
        ..Bounds::default()
    };
    let invariants = Invariants::new(scope, bounds).expect("invariants");
    invariants.record(&conn).expect("record invariants");
    let policy = Policy::of_optional(None).expect("open policy");

    let seed = Url::parse("https://example.test/").expect("seed url");
    // Before Scope seed is recorded, non-seed URL is OutOfScope.
    let before = evaluate_candidate(
        &conn,
        &invariants,
        &policy,
        MapCandidateInput {
            raw_url: "https://example.test/blog/a",
            base: Some(&seed),
            is_seed: false,
            depth: 0,
        },
    )
    .expect("eval before seed");
    assert_eq!(before.decision, AdmissionDecision::Denied);
    assert_eq!(before.reason, Some(NotAddedReason::OutOfScope));

    // Mutate Scope seeds live (simulating mutation while a shared lookup is pending).
    Scope::widen(&conn, &Url::parse("https://example.test/").expect("seed")).expect("widen scope");

    let after_seed = evaluate_candidate(
        &conn,
        &invariants,
        &policy,
        MapCandidateInput {
            raw_url: "https://example.test/blog/a",
            base: Some(&seed),
            is_seed: false,
            depth: 0,
        },
    )
    .expect("eval after seed");
    assert_eq!(after_seed.decision, AdmissionDecision::Eligible);
    assert_eq!(after_seed.reason, None);

    // Mutate learned rules live: close a trap path under /trap/.
    conn.prepare_cached(
        "INSERT INTO learned_rules (id, kind, host, path, parameter, form, evidence, contradiction)
         VALUES (1, 'trap_path', 'example.test', '/trap/{number}', '', '', '{}', NULL)",
    )
    .expect("prepare trap rule")
    .execute([])
    .expect("insert trap rule");

    let trapped = evaluate_candidate(
        &conn,
        &invariants,
        &policy,
        MapCandidateInput {
            raw_url: "https://example.test/trap/42",
            base: Some(&seed),
            is_seed: false,
            depth: 0,
        },
    )
    .expect("eval trapped");
    assert_eq!(trapped.decision, AdmissionDecision::Denied);
    assert_eq!(trapped.reason, Some(NotAddedReason::TrapPath));

    // Mutate exact Bounds live: exhaust /blog/* path budget (1/1).
    conn.prepare_cached(
        "INSERT INTO bounds_path_counts (pattern, admitted, refused) VALUES ('/blog/*', 1, 0)",
    )
    .expect("prepare path budget")
    .execute([])
    .expect("exhaust path budget");

    let budgeted = evaluate_candidate(
        &conn,
        &invariants,
        &policy,
        MapCandidateInput {
            raw_url: "https://example.test/blog/b",
            base: Some(&seed),
            is_seed: false,
            depth: 0,
        },
    )
    .expect("eval budgeted");
    assert_eq!(budgeted.decision, AdmissionDecision::Denied);
    assert_eq!(budgeted.reason, Some(NotAddedReason::PathBudget));

    // Verify ZERO writes occurred to visited, learned_merges, or bounds_refusals.
    assert_eq!(table_count(&conn, "visited"), 0);
    assert_eq!(table_count(&conn, "learned_merges"), 0);
    assert_eq!(table_count(&conn, "bounds_refusals"), 0);
}

#[test]
fn failed_redirect_chain_leaves_final_destination_eligible() {
    let conn = setup_db();
    let invariants = Invariants::new(Scope::default(), Bounds::default()).expect("invariants");
    invariants.record(&conn).expect("record");
    Scope::widen(&conn, &Url::parse("https://example.test/").expect("seed")).expect("widen scope");
    let policy = Policy::of_optional(None).expect("open policy");

    // Redirect chain A -> B (off-site, denied) -> C (on-site).
    let hop_b = Url::parse("https://other.test/bounce").expect("hop b");
    let denied_b =
        evaluate_redirect_hop(&conn, &invariants, &policy, &hop_b, true).expect("eval hop b");
    assert_eq!(denied_b.decision, AdmissionDecision::Denied);
    assert_eq!(denied_b.reason, Some(NotAddedReason::OutOfScope));

    // C was never marked visited by the failed chain, so later direct discovery stays Eligible.
    let dest_c = Url::parse("https://example.test/final-article").expect("dest c");
    let eval_c = evaluate_candidate(
        &conn,
        &invariants,
        &policy,
        MapCandidateInput {
            raw_url: dest_c.as_str(),
            base: None,
            is_seed: false,
            depth: 0,
        },
    )
    .expect("eval c");
    assert_eq!(eval_c.decision, AdmissionDecision::Eligible);
    assert_eq!(table_count(&conn, "visited"), 0);
}

#[test]
fn limits_exhaust_independently_and_distinguish_source_outcomes() {
    let xml_entries =
        b"<?xml version=\"1.0\"?><urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\
        <url><loc>https://example.test/a</loc></url>\
        <url><loc>https://example.test/b</loc></url>\
        </urlset>";
    let xml_empty =
        b"<?xml version=\"1.0\"?><urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\"></urlset>";
    let xml_malformed = b"<urlset><url><loc>broken";

    // 1. Depth cap alone.
    let mut depth_collector = MapCollector::new(EffectiveMapLimits {
        max_sitemap_depth: 1,
        max_sitemap_requests: 10,
        max_sitemap_bytes: 1024 * 1024,
        max_candidates: 100,
    });
    assert_eq!(
        depth_collector.try_queue_sitemap("https://example.test/s0.xml", 0),
        SitemapQueueDecision::Queue
    );
    assert_eq!(
        depth_collector.try_queue_sitemap("https://example.test/s1.xml", 1),
        SitemapQueueDecision::Queue
    );
    assert_eq!(
        depth_collector.try_queue_sitemap("https://example.test/s2.xml", 2),
        SitemapQueueDecision::Omitted(MapOmissionKind::MaxSitemapDepth)
    );
    let res = depth_collector.finish("https://example.test/".to_owned(), None, None);
    assert_eq!(res.status, MapStatus::Truncated);
    assert!(
        res.omissions
            .iter()
            .any(|o| o.kind == MapOmissionKind::MaxSitemapDepth && o.count == 1)
    );

    // 2. Requests cap alone.
    let mut req_collector = MapCollector::new(EffectiveMapLimits {
        max_sitemap_depth: 5,
        max_sitemap_requests: 1,
        max_sitemap_bytes: 1024 * 1024,
        max_candidates: 100,
    });
    assert_eq!(
        req_collector.try_queue_sitemap("https://example.test/s0.xml", 0),
        SitemapQueueDecision::Queue
    );
    assert_eq!(
        req_collector.try_queue_sitemap("https://example.test/s1.xml", 0),
        SitemapQueueDecision::Omitted(MapOmissionKind::MaxSitemapRequests)
    );

    // 3. Bytes cap alone.
    let mut byte_collector = MapCollector::new(EffectiveMapLimits {
        max_sitemap_depth: 5,
        max_sitemap_requests: 10,
        max_sitemap_bytes: 50,
        max_candidates: 100,
    });
    assert_eq!(
        byte_collector.read_sitemap_body(
            "https://example.test/s0.xml",
            0,
            xml_entries,
            ResponseLimits::default(),
        ),
        SitemapReadOutcome::BytesExceeded
    );

    // 4. Valid empty vs malformed vs failed vs policy-excluded -> Partial.
    let mut status_collector = MapCollector::new(EffectiveMapLimits::resolve(
        MapLimits::default(),
        &Bounds::default(),
    ));
    assert!(matches!(
        status_collector.read_sitemap_body(
            "https://example.test/empty.xml",
            0,
            xml_empty,
            ResponseLimits::default(),
        ),
        SitemapReadOutcome::Entries(ref v) if v.is_empty()
    ));
    assert!(matches!(
        status_collector.read_sitemap_body(
            "https://example.test/bad.xml",
            1,
            xml_malformed,
            ResponseLimits::default(),
        ),
        SitemapReadOutcome::Malformed(_)
    ));
    status_collector.record_source_failed(
        MapSourceKind::Sitemap,
        "https://example.test/500.xml",
        1,
        "HTTP 500".to_owned(),
    );
    status_collector.record_source_policy_excluded(
        MapSourceKind::Sitemap,
        "https://blocked.test/s.xml",
        1,
        "domain_policy".to_owned(),
    );
    let partial = status_collector.finish("https://example.test/".to_owned(), None, None);
    assert_eq!(partial.status, MapStatus::Partial);
    assert_eq!(
        partial.sources_read[0].outcome,
        MapSourceOutcome::ValidEmpty
    );
    assert_eq!(partial.sources_read[1].outcome, MapSourceOutcome::Malformed);
    assert_eq!(partial.sources_read[2].outcome, MapSourceOutcome::Failed);
    assert_eq!(
        partial.sources_read[3].outcome,
        MapSourceOutcome::PolicyExcluded
    );
}

#[test]
fn duplicate_origins_optional_priority_and_count_byte_pagination_preserve_metadata() {
    let mut collector = MapCollector::new(EffectiveMapLimits {
        max_sitemap_depth: 5,
        max_sitemap_requests: 10,
        max_sitemap_bytes: 1024 * 1024,
        max_candidates: 2,
    });
    collector.record_source_read(MapSourceKind::SeedHtml, "https://example.test/", 0, 3, 120);

    let mk = |url: &str, decision: AdmissionDecision, reason: Option<NotAddedReason>| {
        super::EvaluatedCandidate {
            url: url.to_owned(),
            canonical_url: Some(url.to_owned()),
            decision,
            reason,
            detail: None,
        }
    };

    // Same URL from two distinct sources -> 1 candidate, 2 source occurrences.
    collector.record_candidate(
        mk(
            "https://example.test/docs/intro",
            AdmissionDecision::Eligible,
            None,
        ),
        CandidateSourceOccurrence {
            kind: MapSourceKind::Sitemap,
            source_url: "https://example.test/sitemap.xml".to_owned(),
            document_order: 0,
        },
    );
    collector.record_candidate(
        mk(
            "https://example.test/docs/intro",
            AdmissionDecision::Eligible,
            None,
        ),
        CandidateSourceOccurrence {
            kind: MapSourceKind::SeedHtml,
            source_url: "https://example.test/".to_owned(),
            document_order: 1,
        },
    );
    collector.record_candidate(
        mk(
            "https://example.test/blog/post",
            AdmissionDecision::Eligible,
            None,
        ),
        CandidateSourceOccurrence {
            kind: MapSourceKind::SeedHtml,
            source_url: "https://example.test/".to_owned(),
            document_order: 2,
        },
    );
    // Third distinct candidate exceeds max_candidates = 2.
    collector.record_candidate(
        mk(
            "https://example.test/extra",
            AdmissionDecision::Eligible,
            None,
        ),
        CandidateSourceOccurrence {
            kind: MapSourceKind::SeedHtml,
            source_url: "https://example.test/".to_owned(),
            document_order: 3,
        },
    );

    let compiled = CompiledPriority::compile(Some(&MapPriority {
        rules: vec![MapPriorityRule {
            pattern: "**/blog/*".to_owned(),
            priority: 50,
        }],
    }))
    .expect("compile priority");

    let full = collector.finish(
        "https://example.test/".to_owned(),
        Some("https://example.test/".to_owned()),
        compiled.as_ref(),
    );
    assert_eq!(full.status, MapStatus::Truncated);
    assert_eq!(full.candidates.len(), 2);
    // Presentation-only priority reorders /blog/post ahead of /docs/intro.
    assert_eq!(full.candidates[0].url, "https://example.test/blog/post");
    assert_eq!(full.candidates[0].priority_score, Some(50));
    assert_eq!(full.candidates[0].order, 0);
    assert_eq!(full.candidates[1].url, "https://example.test/docs/intro");
    assert_eq!(full.candidates[1].priority_score, Some(0));
    assert_eq!(full.candidates[1].order, 1);
    assert_eq!(full.candidates[1].sources.len(), 2);

    // Count + byte pagination preserves order, sources, limits, and omissions.
    let (page1, next1) = paginate_result(&full, 0, Some(1), Some(10_000));
    assert_eq!(page1.candidates.len(), 1);
    assert_eq!(page1.candidates[0].order, 0);
    assert_eq!(next1, Some(1));

    let (page2, next2) = paginate_result(&full, 1, Some(10), Some(10));
    assert_eq!(page2.candidates.len(), 1);
    assert_eq!(page2.candidates[0].order, 1);
    assert_eq!(page2.candidates[0].sources.len(), 2);
    assert_eq!(page2.limits_applied, full.limits_applied);
    assert_eq!(page2.omissions, full.omissions);
    assert_eq!(next2, None);

    // Zero-cost when priority is None.
    assert!(CompiledPriority::compile(None).expect("none").is_none());
}

#[test]
fn duplicate_candidate_verdict_merges_with_eligible_over_unknown_over_denied() {
    let conn = setup_db();
    let scope = Scope::default();
    let bounds = Bounds {
        max_depth: Some(0),
        ..Bounds::default()
    };
    let invariants = Invariants::new(scope, bounds).expect("invariants");
    invariants.record(&conn).expect("record invariants");
    let seed = Url::parse("https://example.test/").expect("seed url");
    Scope::widen(&conn, &seed).expect("widen seed");
    let policy = Policy::of_optional(None).expect("open policy");

    let mut collector = MapCollector::new(EffectiveMapLimits::resolve(
        MapLimits::default(),
        &Bounds::default(),
    ));
    collector.record_source_read(MapSourceKind::SeedHtml, seed.as_str(), 0, 1, 64);

    // Seed at depth 0 is Eligible; self-link `<a href="/">` at depth 1 is Denied(MaxDepth).
    let seed_eval = evaluate_candidate(
        &conn,
        &invariants,
        &policy,
        MapCandidateInput {
            raw_url: seed.as_str(),
            base: None,
            is_seed: true,
            depth: 0,
        },
    )
    .expect("seed eval");
    assert_eq!(seed_eval.decision, AdmissionDecision::Eligible);
    let self_link_eval = evaluate_candidate(
        &conn,
        &invariants,
        &policy,
        MapCandidateInput {
            raw_url: "/",
            base: Some(&seed),
            is_seed: false,
            depth: 1,
        },
    )
    .expect("self-link eval");
    assert_eq!(self_link_eval.decision, AdmissionDecision::Denied);
    assert_eq!(self_link_eval.reason, Some(NotAddedReason::MaxDepth));

    collector.record_candidate(
        seed_eval,
        CandidateSourceOccurrence {
            kind: MapSourceKind::Seed,
            source_url: seed.as_str().to_owned(),
            document_order: 0,
        },
    );
    collector.record_candidate(
        self_link_eval,
        CandidateSourceOccurrence {
            kind: MapSourceKind::SeedHtml,
            source_url: seed.as_str().to_owned(),
            document_order: 0,
        },
    );

    // Denied -> Unknown -> Eligible upgrades apply, and a later Unknown never downgrades Eligible.
    let target = "https://example.test/upgraded";
    collector.record_candidate(
        super::EvaluatedCandidate {
            url: target.to_owned(),
            canonical_url: Some(target.to_owned()),
            decision: AdmissionDecision::Denied,
            reason: Some(NotAddedReason::OutOfScope),
            detail: None,
        },
        CandidateSourceOccurrence {
            kind: MapSourceKind::Sitemap,
            source_url: "https://example.test/sitemap.xml".to_owned(),
            document_order: 0,
        },
    );
    collector.record_candidate(
        super::EvaluatedCandidate {
            url: target.to_owned(),
            canonical_url: Some(target.to_owned()),
            decision: AdmissionDecision::Unknown,
            reason: None,
            detail: Some("robots_txt_unreachable".to_owned()),
        },
        CandidateSourceOccurrence {
            kind: MapSourceKind::SeedHtml,
            source_url: seed.as_str().to_owned(),
            document_order: 1,
        },
    );
    collector.record_candidate(
        super::EvaluatedCandidate {
            url: target.to_owned(),
            canonical_url: Some(target.to_owned()),
            decision: AdmissionDecision::Eligible,
            reason: None,
            detail: None,
        },
        CandidateSourceOccurrence {
            kind: MapSourceKind::Seed,
            source_url: target.to_owned(),
            document_order: 0,
        },
    );
    collector.record_candidate(
        super::EvaluatedCandidate {
            url: target.to_owned(),
            canonical_url: Some(target.to_owned()),
            decision: AdmissionDecision::Unknown,
            reason: None,
            detail: Some("robots_txt_unreachable".to_owned()),
        },
        CandidateSourceOccurrence {
            kind: MapSourceKind::SeedHtml,
            source_url: seed.as_str().to_owned(),
            document_order: 2,
        },
    );

    let full = collector.finish(
        seed.as_str().to_owned(),
        Some(seed.as_str().to_owned()),
        None,
    );
    let seed_entry = full
        .candidates
        .iter()
        .find(|candidate| candidate.url == seed.as_str())
        .expect("seed entry present");
    assert_eq!(seed_entry.decision, AdmissionDecision::Eligible);
    assert_eq!(seed_entry.reason, None);
    assert_eq!(seed_entry.sources.len(), 2);

    let upgraded = full
        .candidates
        .iter()
        .find(|candidate| candidate.url == target)
        .expect("upgraded entry present");
    assert_eq!(upgraded.decision, AdmissionDecision::Eligible);
    assert_eq!(upgraded.reason, None);
    assert_eq!(upgraded.detail, None);
    assert_eq!(upgraded.sources.len(), 4);
}
