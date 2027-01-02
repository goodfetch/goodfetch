//! Integration tests for Layer 2 5-template extraction corpus & F1/ROUGE-LSum
//! Pareto scorer (#4168).

use std::collections::BTreeMap;

use goodfetch_bench::adapter::AdapterItem;
use goodfetch_bench::extraction::{
    CORPUS_HOST, EXTRACTION_REPORT_SCHEMA_VERSION, ExtractionReport, ExtractorKind,
    LicenseExclusionReason, SpdxGateDecision, WcxbCandidate, evaluate_corpus,
    gate_optional_wcxb_ingestion, load_proving_ground_article_corpus, load_proving_ground_corpus,
    load_webmainbench_corpus, score_webmainbench_page, verify_dataset_license_manifest,
    verify_multi_paragraph_dataset,
};
use goodfetch_bench::proving_ground::ProvingGroundHandle;
use goodfetch_bench::types::ExecutionClass;
use goodfetch_bench::witness::snapshot::{ExtractionFormat, verify_article_delivery};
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

fn write_webmainbench_apache_fixture(dir: &std::path::Path) {
    std::fs::create_dir_all(dir).expect("create webmainbench dir");
    std::fs::write(
        dir.join("license.toml"),
        r#"dataset_id = "webmainbench"
spdx_license = "Apache-2.0"
source_url = "https://github.com/opendatalab/WebMainBench"
version = "545-fixture"
notes = "Synthetic Apache-2.0 WebMainBench-schema fixture for multi-paragraph oracle verification"
"#,
    )
    .expect("write webmainbench license.toml");

    let row1 = serde_json::json!({
        "track_id": "wmb-0001",
        "url": "https://fixture.invalid/harbour-notes",
        "title": "Granite Harbour Almanac",
        "html": "<!doctype html><html><head><title>Granite Harbour Almanac</title></head><body><header><nav>Subscribe to daily alerts</nav></header><main><article><h1>Granite Harbour Almanac</h1><p>Granite breakwaters protect the eastern anchorage from autumn gales while timber pilings steady the inner quay.</p><p>Survey launches sound the main channel every fortnight and log tide heights beside the stone beacon.</p><p>Shipwrights caulk cedar planks inside the dry shed before hauling winter skiffs onto oak cradles.</p></article></main><footer><p>All rights reserved</p></footer></body></html>",
        "groundtruth_content": "Granite breakwaters protect the eastern anchorage from autumn gales while timber pilings steady the inner quay.\n\nSurvey launches sound the [main channel](https://fixture.invalid/channel) every fortnight and log tide heights beside the stone beacon.\n\nShipwrights caulk cedar planks inside the dry shed before hauling winter skiffs onto oak cradles.",
        "meta": { "level": "editorial", "language": "en" }
    });
    let row2 = serde_json::json!({
        "track_id": "wmb-0002",
        "url": "https://fixture.invalid/parser-guide",
        "title": "Streaming Parser Architecture",
        "html": "<!doctype html><html><head><title>Streaming Parser Architecture</title></head><body><aside>Sponsored banner ad</aside><main><article><h1>Streaming Parser Architecture</h1><p>Incremental tokenizers process byte chunks without buffering an entire document tree in resident memory.</p><p>Deterministic state transitions keep worst-case latency linear across hostile nested markup inputs.</p><p>Downstream extractors receive normalized paragraph blocks ready for token recall and precision scoring.</p></article></main></body></html>",
        "groundtruth_content": "Incremental tokenizers process byte chunks without buffering an entire document tree in resident memory.\n\nDeterministic state transitions keep worst-case latency linear across hostile nested markup inputs.\n\nDownstream extractors receive normalized paragraph blocks ready for token recall and precision scoring.",
        "meta": { "level": "docs", "language": "en" }
    });

    std::fs::write(dir.join("webmainbench.jsonl"), format!("{row1}\n{row2}\n"))
        .expect("write webmainbench.jsonl");
}

#[test]
fn cli_extraction_scores_webmainbench_and_proving_ground_paragraphs_while_skipping_nc_wcxb() {
    let dir = TempDir::new().expect("temp dir");
    let wmb_dir = dir.path().join("webmainbench");
    write_webmainbench_apache_fixture(&wmb_dir);

    // Optional WCXB candidate carrying a non-commercial CC-BY-NC-4.0 license and an
    // intentionally unparsable payload file — proves the SPDX gate skips WCXB BEFORE
    // reading/downloading any dataset file.
    let wcxb_dir = dir.path().join("wcxb");
    std::fs::create_dir_all(&wcxb_dir).expect("create wcxb dir");
    std::fs::write(
        wcxb_dir.join("license.toml"),
        r#"dataset_id = "wcxb"
spdx_license = "CC-BY-NC-4.0"
source_url = "https://example.invalid/wcxb"
version = "2026-05"
"#,
    )
    .expect("write wcxb license.toml");
    std::fs::write(wcxb_dir.join("wcxb.jsonl"), "{not valid json if ever read")
        .expect("write trap wcxb payload");

    let pg = ProvingGroundHandle::start(4673, None).expect("start proving-ground");
    let json_path = dir.path().join("extraction-4673.json");
    let lock_path = dir.path().join("extraction-4673.lock");

    let out = run_cli(&[
        "extraction",
        "--pages",
        "3",
        "--proving-ground-addr",
        &pg.address().to_string(),
        "--webmainbench",
        wmb_dir.to_str().expect("utf-8"),
        "--wcxb-manifest",
        wcxb_dir.to_str().expect("utf-8"),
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
    assert!(stdout.contains("Ingested Extraction Datasets"));
    assert!(stdout.contains("Excluded Optional Datasets"));
    assert!(stdout.contains("wcxb"));

    let raw = std::fs::read_to_string(&json_path).expect("read extraction JSON");
    let report: ExtractionReport = serde_json::from_str(&raw).expect("parse ExtractionReport");

    // 5 corpus templates * 3 + 3 article.localhost pages + 2 WebMainBench pages = 20 pages.
    assert_eq!(report.total_pages, 5 * 3 + 3 + 2);
    assert!(
        report
            .templates
            .iter()
            .any(|t| t == "proving-ground:article"),
        "expected Proving ground article.localhost paragraphs in templates: {:?}",
        report.templates
    );
    assert!(
        report
            .templates
            .iter()
            .any(|t| t == "webmainbench:editorial"),
        "expected WebMainBench editorial in templates: {:?}",
        report.templates
    );
    assert!(
        report.templates.iter().any(|t| t == "webmainbench:docs"),
        "expected WebMainBench docs in templates: {:?}",
        report.templates
    );

    // Every ingested dataset carries a verified OSI license manifest.
    let ingested_ids: Vec<&str> = report
        .ingested_datasets
        .iter()
        .map(|d| d.dataset_id.as_str())
        .collect();
    assert!(ingested_ids.contains(&"proving-ground-corpus"));
    assert!(ingested_ids.contains(&"proving-ground-articles"));
    assert!(ingested_ids.contains(&"webmainbench"));
    assert!(!ingested_ids.contains(&"wcxb"));
    for ds in &report.ingested_datasets {
        verify_dataset_license_manifest(ds).unwrap_or_else(|err| {
            panic!(
                "ingested dataset `{}` failed OSI check: {err:?}",
                ds.dataset_id
            )
        });
    }

    // Optional WCXB was skipped cleanly with a recorded exclusion note and zero download attempt.
    assert_eq!(report.excluded_datasets.len(), 1);
    let excl = &report.excluded_datasets[0];
    assert_eq!(excl.dataset_id, "wcxb");
    assert_eq!(excl.declared_spdx.as_deref(), Some("CC-BY-NC-4.0"));
    assert_eq!(excl.reason, LicenseExclusionReason::NonCommercial);
    assert!(!excl.download_attempted);
    assert!(excl.detail.contains("WebMainBench"));
}

fn adapter_items_from_answers(answers: &ArticleAnswers, full_body: bool) -> Vec<AdapterItem> {
    answers
        .pages
        .iter()
        .map(|ans| {
            let body = if full_body {
                ans.paragraphs.join("\n\n")
            } else {
                ans.title.clone()
            };
            AdapterItem {
                url: format!("http://article.localhost{}", ans.path),
                status: 200,
                title: Some(ans.title.clone()),
                bytes: body.len() as u64,
                main_text: Some(body),
                format: Some("text".to_owned()),
                fields: None,
                script_marker: None,
                rendered_page: None,
            }
        })
        .collect()
}

#[test]
fn multi_paragraph_oracle_rejects_title_only_and_partial_and_accepts_full_main_content() {
    let dir = TempDir::new().expect("temp dir");
    let wmb_dir = dir.path().join("webmainbench");
    write_webmainbench_apache_fixture(&wmb_dir);
    let (manifest, wmb_pages) =
        load_webmainbench_corpus(&wmb_dir).expect("load Apache-2.0 WebMainBench");
    assert_eq!(manifest.spdx_license, "Apache-2.0");
    assert_eq!(wmb_pages.len(), 2);

    // Load live Proving ground article.localhost answer.paragraphs gold truth as well.
    let pg = ProvingGroundHandle::start(4673, None).expect("start proving-ground");
    let pg_pages = load_proving_ground_article_corpus(&pg, 4).expect("load pg article paragraphs");
    assert_eq!(pg_pages.len(), 4);
    let pg_answers: ArticleAnswers = pg
        .get_json(&format!("{}/4", ROUTES.article_answers))
        .expect("fetch /article-answers/4");

    let mut combined_pages = wmb_pages.clone();
    combined_pages.extend(pg_pages);

    // 1. Partial title-only extraction MUST FAIL on both WebMainBench and Proving ground (L1 & L3).
    let title_only_map: BTreeMap<String, String> = combined_pages
        .iter()
        .map(|p| (p.path.clone(), p.title.clone()))
        .collect();
    let title_only_report = verify_multi_paragraph_dataset(
        "webmainbench+proving-ground",
        &combined_pages,
        &title_only_map,
    );
    assert!(
        !title_only_report.ok,
        "title-only extraction must fail multi-paragraph oracle: {title_only_report:#?}"
    );
    assert_eq!(title_only_report.verified_pages, 0);
    assert!(title_only_report.micro_recall < 0.25);
    assert!(title_only_report.mean_paragraph_coverage < 0.25);

    let l3_title_verdict = verify_article_delivery(
        &adapter_items_from_answers(&pg_answers, false),
        &pg_answers,
        4,
        Some(ExtractionFormat::Text),
        "http://article.localhost/sites/4/1",
    );
    assert!(!l3_title_verdict.ok);
    assert_eq!(l3_title_verdict.verified_pages, 0);

    // 2. Single-paragraph truncation on a 3-paragraph WebMainBench page MUST FAIL.
    let first_para_only = score_webmainbench_page(&wmb_pages[0].blocks[0].text, &wmb_pages[0]);
    assert!(
        !first_para_only.meets_article_oracle(),
        "single-paragraph truncation must fail multi-paragraph oracle: {first_para_only:?}"
    );
    assert_eq!(first_para_only.gold_paragraphs, 3);
    assert_eq!(first_para_only.covered_paragraphs, 1);

    // 3. Complete Main content extraction MUST PASS with deterministic precision & recall metrics.
    let full_body_map: BTreeMap<String, String> = combined_pages
        .iter()
        .map(|p| {
            let full = p
                .blocks
                .iter()
                .map(|b| b.text.as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            (p.path.clone(), full)
        })
        .collect();
    let pass_a = verify_multi_paragraph_dataset(
        "webmainbench+proving-ground",
        &combined_pages,
        &full_body_map,
    );
    let pass_b = verify_multi_paragraph_dataset(
        "webmainbench+proving-ground",
        &combined_pages,
        &full_body_map,
    );
    assert_eq!(
        pass_a, pass_b,
        "multi-paragraph precision/recall metrics must be strictly deterministic"
    );
    assert!(
        pass_a.ok,
        "complete Main content must pass multi-paragraph oracle: {pass_a:#?}"
    );
    assert_eq!(pass_a.verified_pages, combined_pages.len());
    assert!((pass_a.micro_precision - 1.0).abs() < 1e-9);
    assert!((pass_a.micro_recall - 1.0).abs() < 1e-9);
    assert!((pass_a.micro_f1 - 1.0).abs() < 1e-9);
    assert!((pass_a.mean_paragraph_coverage - 1.0).abs() < 1e-9);

    let l3_full_verdict = verify_article_delivery(
        &adapter_items_from_answers(&pg_answers, true),
        &pg_answers,
        4,
        Some(ExtractionFormat::Text),
        "http://article.localhost/sites/4/1",
    );
    assert!(
        l3_full_verdict.ok,
        "complete multi-paragraph body must pass Level 3 delivery oracle: {l3_full_verdict:#?}"
    );
    assert_eq!(l3_full_verdict.verified_pages, 4);
}

#[test]
fn spdx_license_allowlist_fails_closed_on_missing_or_non_osi_dataset_manifests() {
    let dir = TempDir::new().expect("temp dir");

    // 1. Missing license manifest fails closed on WebMainBench load.
    let missing_dir = dir.path().join("no-license");
    std::fs::create_dir_all(&missing_dir).expect("create no-license dir");
    std::fs::write(
        missing_dir.join("data.jsonl"),
        "{not parsed before license check",
    )
    .expect("write data.jsonl");
    let err = load_webmainbench_corpus(&missing_dir)
        .expect_err("WebMainBench without license manifest must fail closed");
    assert!(err.to_string().contains("license manifest"));

    // 2. Non-commercial or copyleft WebMainBench manifest fails closed before reading JSONL.
    for (name, spdx) in [("nc", "CC-BY-NC-4.0"), ("agpl", "AGPL-3.0-only")] {
        let bad_dir = dir.path().join(name);
        std::fs::create_dir_all(&bad_dir).expect("create bad dir");
        std::fs::write(
            bad_dir.join("license.toml"),
            format!(
                "dataset_id = \"bad-{name}\"\nspdx_license = \"{spdx}\"\nsource_url = \"https://example.invalid/{name}\"\nversion = \"1.0\"\n"
            ),
        )
        .expect("write bad license.toml");
        std::fs::write(bad_dir.join("data.jsonl"), "{invalid json never touched")
            .expect("write trap jsonl");
        let err = load_webmainbench_corpus(&bad_dir)
            .expect_err("non-OSI/NC dataset must fail closed before reading payload");
        assert!(
            err.to_string().contains("refusing to ingest"),
            "unexpected error for {spdx}: {err}"
        );
    }

    // 3. Optional WCXB pre-ingestion gate skips non-OSI, NC, NOASSERTION, and missing manifests.
    for (spdx, expected_reason) in [
        ("CC-BY-NC-4.0", LicenseExclusionReason::NonCommercial),
        ("CC-BY-NC-SA-4.0", LicenseExclusionReason::NonCommercial),
        ("GPL-3.0-only", LicenseExclusionReason::NotOnOsiAllowlist),
        ("NOASSERTION", LicenseExclusionReason::InvalidSpdxExpression),
    ] {
        let stub_path = dir.path().join(format!("wcxb-{spdx}.toml"));
        std::fs::write(
            &stub_path,
            format!(
                "dataset_id = \"wcxb\"\nspdx_license = \"{spdx}\"\nsource_url = \"https://example.invalid/wcxb\"\nversion = \"2026-05\"\n"
            ),
        )
        .expect("write wcxb stub");
        match gate_optional_wcxb_ingestion(&WcxbCandidate::Path(stub_path)) {
            SpdxGateDecision::Excluded(note) => {
                assert_eq!(note.reason, expected_reason);
                assert!(!note.download_attempted);
            }
            SpdxGateDecision::Approved(m) => {
                panic!("WCXB with `{spdx}` must be excluded, got approved: {m:?}");
            }
        }
    }

    match gate_optional_wcxb_ingestion(&WcxbCandidate::Path(dir.path().join("nonexistent-wcxb"))) {
        SpdxGateDecision::Excluded(note) => {
            assert_eq!(note.reason, LicenseExclusionReason::MissingManifest);
            assert!(!note.download_attempted);
        }
        SpdxGateDecision::Approved(_) => panic!("missing WCXB manifest must be excluded"),
    }
}
