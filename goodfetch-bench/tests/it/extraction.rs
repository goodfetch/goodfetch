//! Integration tests for Layer 2 5-template extraction corpus & F1/ROUGE-LSum
//! Pareto scorer (#4168).

use goodfetch_bench::extraction::{
    CORPUS_HOST, EXTRACTION_REPORT_SCHEMA_VERSION, ExtractionReport, ExtractorKind,
    evaluate_corpus, load_proving_ground_corpus,
};
use goodfetch_bench::proving_ground::ProvingGroundHandle;
use goodfetch_bench::types::ExecutionClass;
use goodfetch_test_support::{ArticleAnswers, ROUTES};
use tempfile::TempDir;

use crate::run_cli;

#[test]
fn proving_ground_serves_five_template_corpus_deterministically_beside_legacy_article_site() {
    let pg_a = ProvingGroundHandle::start(4168, None).expect("start proving-ground A");
    let pg_b = ProvingGroundHandle::start(4168, None).expect("start proving-ground B");

    // Verify legacy `article.localhost` and `/article-answers/<size>` remain completely intact.
    let legacy_answers: ArticleAnswers = pg_a
        .get_json(&format!("{}/10", ROUTES.article_answers))
        .expect("legacy article answers stay intact");
    assert_eq!(legacy_answers.pages.len(), 10);
    let (legacy_status, legacy_body) = pg_a
        .http_get(Some("article.localhost"), "/sites/10/1")
        .expect("legacy article.localhost page");
    assert_eq!(legacy_status, 200);
    assert!(String::from_utf8_lossy(&legacy_body).contains("ad-slot"));

    // Verify byte-identical cross-run determinism of HTML and seed-derived ground truth.
    let corpus_a = load_proving_ground_corpus(&pg_a, 8).expect("load corpus A");
    let corpus_b = load_proving_ground_corpus(&pg_b, 8).expect("load corpus B");
    assert_eq!(corpus_a.len(), 5 * 8);
    assert_eq!(corpus_a, corpus_b);

    let templates: std::collections::BTreeSet<&str> =
        corpus_a.iter().map(|p| p.template.as_str()).collect();
    assert_eq!(
        templates,
        std::collections::BTreeSet::from(["adversarial", "docs", "editorial", "forum", "product"])
    );

    // Non-triviality proof: a naive `<main>` text selector scores strictly below 0.75 macro-F1.
    let report = evaluate_corpus(
        format!("proving-ground:{CORPUS_HOST}"),
        Some(4168),
        Some(8),
        &corpus_a,
        &[
            ExtractorKind::DomSmoothie,
            ExtractorKind::DomSmoothieSingle,
            ExtractorKind::RsTrafilatura,
            ExtractorKind::LandmarksFallback,
            ExtractorKind::StreamingMain,
            ExtractorKind::NaiveMainSelector,
        ],
    )
    .expect("evaluate corpus");

    assert_eq!(report.schema_version, EXTRACTION_REPORT_SCHEMA_VERSION);
    assert_eq!(report.total_pages, 40);
    assert_ne!(report.pareto_frontier, Vec::<String>::new());

    let naive = report
        .evaluations
        .iter()
        .find(|e| e.extractor == "naive-main-selector")
        .expect("naive-main-selector evaluation");
    assert!(
        naive.macro_f1 < 0.75,
        "corpus must be non-trivial: naive `<main>` macro-F1 was {:.4} (expected < 0.75), by_template={:#?}",
        naive.macro_f1,
        naive.by_template
    );
    // Adversarial template has no `<main>` at all so naive selector gets 0.0 there.
    let adv_naive = naive
        .by_template
        .get("adversarial")
        .expect("adversarial breakdown");
    assert!(
        adv_naive.macro_f1 < 0.01,
        "expected adversarial naive F1 ~0, got {}",
        adv_naive.macro_f1
    );

    // Real extractors all produce valid finite quality and cost metrics.
    for required in [
        "dom-smoothie",
        "rs-trafilatura",
        "landmarks-fallback",
        "streaming-main",
    ] {
        let eval = report
            .evaluations
            .iter()
            .find(|e| e.extractor == required)
            .unwrap_or_else(|| panic!("missing evaluation for `{required}`"));
        assert_eq!(eval.pages_scored, 40);
        assert!(eval.micro_f1.is_finite() && (0.0..=1.0).contains(&eval.micro_f1));
        assert!(eval.macro_f1.is_finite() && (0.0..=1.0).contains(&eval.macro_f1));
        assert!(eval.macro_rouge_lsum.is_finite() && (0.0..=1.0).contains(&eval.macro_rouge_lsum));
        assert!(eval.cpu_s_per_1k_pages.is_finite() && eval.cpu_s_per_1k_pages >= 0.0);
        assert!(eval.ram_gb_s_per_1k_pages.is_finite() && eval.ram_gb_s_per_1k_pages >= 0.0);
        assert_eq!(eval.by_template.len(), 5);
    }
}

#[test]
fn cli_extraction_command_supports_local_corpus_hook() {
    let dir = TempDir::new().expect("temp dir");
    let corpus_dir = dir.path().join("open-corpus");
    std::fs::create_dir_all(&corpus_dir).expect("create corpus dir");
    std::fs::write(
        corpus_dir.join("doc1.html"),
        "<!doctype html><html><head><title>Open Doc</title></head><body><header><p>Subscribe now</p></header><main><article><h1>Granite Harbour Notes</h1><p>The coastal orchard shelters the granite harbour through every winter. The quiet lantern measures the tidal estuary beneath the eastern ridge.</p></article></main><footer><p>All rights reserved</p></footer></body></html>",
    )
    .expect("write doc1.html");
    std::fs::write(
        corpus_dir.join("doc1.json"),
        r#"{
            "template": "open-editorial",
            "title": "Granite Harbour Notes",
            "main_text": "Granite Harbour Notes\nThe coastal orchard shelters the granite harbour through every winter. The quiet lantern measures the tidal estuary beneath the eastern ridge."
        }"#,
    )
    .expect("write doc1.json");

    let json_path = dir.path().join("extraction.json");
    let lock_path = dir.path().join("extraction.lock");
    let out = run_cli(&[
        "extraction",
        "--local-corpus",
        corpus_dir.to_str().expect("utf-8"),
        "--allow-dev-slot",
        "--allow-invalidated-artifact",
        "--lock-path",
        lock_path.to_str().expect("utf-8"),
        "--json",
        json_path.to_str().expect("utf-8"),
    ]);
    assert!(
        out.status.success(),
        "extraction CLI failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Pareto"));

    let raw = std::fs::read_to_string(&json_path).expect("read extraction.json");
    let report: ExtractionReport = serde_json::from_str(&raw).expect("parse ExtractionReport");
    assert_eq!(report.total_pages, 1);
    assert_eq!(report.templates, vec!["open-editorial"]);
    assert_ne!(report.pareto_frontier, Vec::<String>::new());
    assert!(report.host_identity.is_some());
    assert_eq!(report.execution_class, Some(ExecutionClass::DevIsolated));
    assert!(!report.publishable);
}
