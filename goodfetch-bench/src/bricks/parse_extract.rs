//! Layer 1 `parse-extract` atomic microbenchmark brick family (#4164):
//! streaming `lol_html` vs full `dom_query` tree, `adblock` clean-up (`FilterLists`
//! and `host_cache` hit/miss with median-of-3 Callgrind), `dom_smoothie` vs
//! `rs-trafilatura`, and HTML/Markdown serialization through `goodfetch-extractor`.

use std::collections::BTreeMap;

use adblock::Engine as AdblockEngine;
use adblock::request::Request as AdblockRequest;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_extractor::{
    Attempts, BuiltIn, Chosen, Context, Document, Query, Serialization, StreamSelector, Streaming,
    formats,
};
use goodfetch_protocol::page::{
    Asked, FormatsRequest, HtmlFormat, MarkdownContent, MarkdownFormat, MarkdownOptions,
};

use crate::bricks::{BrickRunOptions, BrickSpec};
use crate::schema::{CountingVfsMetrics, MicroError, TrialMode, WorkerOutput};
use crate::telemetry::snapshot_counted_work;
use crate::workloads::{dev_url, generate_dev_html_specimen};

const EXTRACTOR_TARGET: &str = "goodfetch-extractor/benches/instructions";
const COUNTS_EXTRACTION_TARGET: &str = "goodfetch-foxhound/examples/counts-extraction";

/// Registered `parse-extract` atomic brick cases.
pub const BRICKS: [BrickSpec; 7] = [
    BrickSpec {
        family: "parse-extract",
        case: "lol-html-stream",
        description: "Streaming lol_html pass via goodfetch-extractor::Streaming without building a DOM tree",
        unit_label: "pages",
        default_scale: 80,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(EXTRACTOR_TARGET),
        run: run_lol_html_stream,
    },
    BrickSpec {
        family: "parse-extract",
        case: "dom-query-tree",
        description: "Full dom_query tree parse via CountedWork::parse_html + cached selector matching",
        unit_label: "pages",
        default_scale: 60,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(EXTRACTOR_TARGET),
        run: run_dom_query_tree,
    },
    BrickSpec {
        family: "parse-extract",
        case: "adblock-cleanup",
        description: "FilterLists network + cosmetic clean-up via adblock::Engine (median-of-3 Callgrind)",
        unit_label: "requests",
        default_scale: 200,
        adblock_seeded: true,
        opt_in_scale: false,
        workspace_target: Some(COUNTS_EXTRACTION_TARGET),
        run: run_adblock_cleanup,
    },
    BrickSpec {
        family: "parse-extract",
        case: "adblock-host-cache",
        description: "FilterLists host_cache hit vs miss lookup cost via adblock::Engine (median-of-3 Callgrind)",
        unit_label: "lookups",
        default_scale: 256,
        adblock_seeded: true,
        opt_in_scale: false,
        workspace_target: Some(COUNTS_EXTRACTION_TARGET),
        run: run_adblock_host_cache,
    },
    BrickSpec {
        family: "parse-extract",
        case: "dom-smoothie",
        description: "Main-content extraction via goodfetch-extractor BuiltIn::DomSmoothie",
        unit_label: "pages",
        default_scale: 24,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(EXTRACTOR_TARGET),
        run: run_dom_smoothie,
    },
    BrickSpec {
        family: "parse-extract",
        case: "rs-trafilatura",
        description: "Main-content extraction via goodfetch-extractor BuiltIn::Trafilatura",
        unit_label: "pages",
        default_scale: 24,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(EXTRACTOR_TARGET),
        run: run_rs_trafilatura,
    },
    BrickSpec {
        family: "parse-extract",
        case: "serialize-html-md",
        description: "Full HTML and Markdown serialization via goodfetch-extractor::formats",
        unit_label: "pages",
        default_scale: 24,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(EXTRACTOR_TARGET),
        run: run_serialize_html_md,
    },
];

fn scaled(options: &BrickRunOptions, counted_default: u64, wall_default: u64) -> u64 {
    options.scale_override.unwrap_or(match options.mode {
        TrialMode::Counted => counted_default,
        TrialMode::Wall => wall_default,
    })
}

fn run_lol_html_stream(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let pages = scaled(options, 12, 80);
    let html = generate_dev_html_specimen("parse-extract", "lol-html-stream", 40, true);
    let work = CountedWork::default();
    let streaming = Streaming::new(&work);
    let heading_sel = StreamSelector::of("h1", &work).ok_or_else(|| MicroError::WorkerFailed {
        brick: "parse-extract/lol-html-stream".to_owned(),
        detail: "failed to compile h1 stream selector".to_owned(),
    })?;
    let link_sel = StreamSelector::of("a", &work).ok_or_else(|| MicroError::WorkerFailed {
        brick: "parse-extract/lol-html-stream".to_owned(),
        detail: "failed to compile a stream selector".to_owned(),
    })?;
    let queries = [
        Query {
            selector: &heading_sel,
            first: true,
        },
        Query {
            selector: &link_sel,
            first: false,
        },
    ];

    let mut matched_elements = 0u64;
    for _ in 0..pages {
        if let Some(groups) = streaming.read(&html, &queries) {
            for group in &groups {
                matched_elements =
                    matched_elements.saturating_add(u64::try_from(group.len()).unwrap_or(0));
            }
            std::hint::black_box(&groups);
        }
    }

    let mut extra = BTreeMap::new();
    extra.insert(
        "matched_elements".to_owned(),
        serde_json::json!(matched_elements),
    );
    extra.insert("specimen_bytes".to_owned(), serde_json::json!(html.len()));

    Ok(WorkerOutput {
        family: "parse-extract".to_owned(),
        case: "lol-html-stream".to_owned(),
        units_completed: pages,
        unit_label: "pages".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

fn run_dom_query_tree(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let pages = scaled(options, 10, 60);
    let html = generate_dev_html_specimen("parse-extract", "dom-query-tree", 40, true);
    let work = CountedWork::default();
    let heading_matcher = work
        .compile_selector(Row::PageSelectorCompilations, "h1")
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: "parse-extract/dom-query-tree".to_owned(),
            detail: "failed to compile h1 selector".to_owned(),
        })?;
    let link_matcher = work
        .compile_selector(Row::PageSelectorCompilations, "a[href]")
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: "parse-extract/dom-query-tree".to_owned(),
            detail: "failed to compile a[href] selector".to_owned(),
        })?;

    let mut matched_elements = 0u64;
    for _ in 0..pages {
        #[expect(
            clippy::disallowed_methods,
            reason = "ADR 0138/0140: Layer 1 dom-query-tree microbenchmark explicitly measures CountedWork::parse_html"
        )]
        let parsed = work.parse_html(Row::PageParses, &html);
        let h1_count = parsed.select_matcher(&heading_matcher).length();
        let a_count = parsed.select_matcher(&link_matcher).length();
        matched_elements =
            matched_elements.saturating_add(u64::try_from(h1_count + a_count).unwrap_or(0));
        std::hint::black_box(&parsed);
    }

    let mut extra = BTreeMap::new();
    extra.insert(
        "matched_elements".to_owned(),
        serde_json::json!(matched_elements),
    );
    extra.insert("specimen_bytes".to_owned(), serde_json::json!(html.len()));

    Ok(WorkerOutput {
        family: "parse-extract".to_owned(),
        case: "dom-query-tree".to_owned(),
        units_completed: pages,
        unit_label: "pages".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

fn build_dev_adblock_engine() -> AdblockEngine {
    let rules = [
        "||metrics-collector-0.l1-dev.invalid^",
        "||metrics-collector-1.l1-dev.invalid^",
        "||metrics-collector-2.l1-dev.invalid^",
        "||metrics-collector-3.l1-dev.invalid^",
        "||telemetry-beacon.l1-dev.invalid^$script",
        "l1-dev.invalid##.l1-promo-box",
        "##aside[data-promo-id]",
    ];
    AdblockEngine::new_with_list_text(rules.join("\n"))
}

fn run_adblock_cleanup(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let requests = scaled(options, 40, 200);
    let engine = build_dev_adblock_engine();
    let source_url = dev_url("parse-extract", 0, 0);
    let mut blocked = 0u64;
    let mut cosmetic_hits = 0u64;

    for seq in 0..requests {
        let candidate = if seq % 2 == 0 {
            format!(
                "https://metrics-collector-{}.l1-dev.invalid/l1-micro/beacon-{seq}.js",
                seq % 4
            )
        } else {
            dev_url("parse-extract", seq % 8, seq)
        };
        let req = AdblockRequest::new(&candidate, &source_url, "script", "GET").map_err(|err| {
            MicroError::WorkerFailed {
                brick: "parse-extract/adblock-cleanup".to_owned(),
                detail: format!("invalid adblock request: {err}"),
            }
        })?;
        let result = engine.check_network_request(&req);
        if result.filter.is_some() {
            blocked = blocked.saturating_add(1);
        }
        let cosmetic = engine.url_cosmetic_resources(&source_url);
        if !cosmetic.hide_selectors.is_empty() {
            cosmetic_hits = cosmetic_hits.saturating_add(1);
        }
        std::hint::black_box(result.filter.is_some());
    }

    let mut extra = BTreeMap::new();
    extra.insert("blocked_requests".to_owned(), serde_json::json!(blocked));
    extra.insert("cosmetic_hits".to_owned(), serde_json::json!(cosmetic_hits));
    extra.insert("adblock_seeded".to_owned(), serde_json::json!(true));

    Ok(WorkerOutput {
        family: "parse-extract".to_owned(),
        case: "adblock-cleanup".to_owned(),
        units_completed: requests,
        unit_label: "requests".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_adblock_host_cache(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let lookups = scaled(options, 64, 256);
    let engine = build_dev_adblock_engine();
    let mut host_cache: BTreeMap<String, usize> = BTreeMap::new();
    let mut hits = 0u64;
    let mut misses = 0u64;

    for seq in 0..lookups {
        // Alternate between 4 hot hosts (cache hits) and distinct cold hosts (cache misses).
        let shard = if seq % 4 == 0 { seq } else { seq % 4 };
        let url = dev_url("parse-extract", shard, seq);
        let host = format!("bench-parse-extract-{shard}.l1-dev.invalid");
        if let Some(&selector_count) = host_cache.get(&host) {
            hits = hits.saturating_add(1);
            std::hint::black_box(selector_count);
        } else {
            misses = misses.saturating_add(1);
            let resources = engine.url_cosmetic_resources(&url);
            let count = resources.hide_selectors.len();
            host_cache.insert(host, count);
            std::hint::black_box(count);
        }
    }

    let mut extra = BTreeMap::new();
    extra.insert("host_cache_hits".to_owned(), serde_json::json!(hits));
    extra.insert("host_cache_misses".to_owned(), serde_json::json!(misses));
    extra.insert("adblock_seeded".to_owned(), serde_json::json!(true));

    Ok(WorkerOutput {
        family: "parse-extract".to_owned(),
        case: "adblock-host-cache".to_owned(),
        units_completed: lookups,
        unit_label: "lookups".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

fn run_extractor_builtin(
    case: &'static str,
    built_in: BuiltIn,
    options: &BrickRunOptions,
) -> WorkerOutput {
    let pages = scaled(options, 4, 24);
    let html = generate_dev_html_specimen("parse-extract", case, 48, true);
    let url = dev_url("parse-extract", 0, 1);
    let work = CountedWork::default();
    let chosen = Chosen {
        built_in,
        attempts: Attempts::SingleAttempt,
    };
    let request = FormatsRequest {
        markdown: Some(MarkdownFormat::Options(MarkdownOptions {
            content: MarkdownContent::Fit,
        })),
        ..Default::default()
    };

    let mut extracted_bytes = 0u64;
    for _ in 0..pages {
        let context = Context {
            clean_up: None,
            extractor: chosen.extractor(),
            work: work.clone(),
        };
        let document = Document {
            html: &html,
            url: &url,
            base_url: &url,
            serialization: Serialization::Served,
        };
        let out = formats(&document, &request, &context);
        if let Some(md) = out.markdown.as_deref() {
            extracted_bytes = extracted_bytes.saturating_add(u64::try_from(md.len()).unwrap_or(0));
        }
        std::hint::black_box(out);
    }

    let mut extra = BTreeMap::new();
    extra.insert(
        "extracted_bytes".to_owned(),
        serde_json::json!(extracted_bytes),
    );
    extra.insert("specimen_bytes".to_owned(), serde_json::json!(html.len()));

    WorkerOutput {
        family: "parse-extract".to_owned(),
        case: case.to_owned(),
        units_completed: pages,
        unit_label: "pages".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_dom_smoothie(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    Ok(run_extractor_builtin(
        "dom-smoothie",
        BuiltIn::DomSmoothie,
        options,
    ))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_rs_trafilatura(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    Ok(run_extractor_builtin(
        "rs-trafilatura",
        BuiltIn::Trafilatura,
        options,
    ))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_serialize_html_md(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let pages = scaled(options, 4, 24);
    let html = generate_dev_html_specimen("parse-extract", "serialize-html-md", 48, true);
    let url = dev_url("parse-extract", 0, 2);
    let work = CountedWork::default();
    let request = FormatsRequest {
        html: Some(HtmlFormat::Asked(Asked)),
        markdown: Some(MarkdownFormat::Options(MarkdownOptions {
            content: MarkdownContent::Fit,
        })),
        ..Default::default()
    };

    let mut html_bytes = 0u64;
    let mut md_bytes = 0u64;
    for _ in 0..pages {
        let context = Context {
            clean_up: None,
            extractor: Chosen::default().extractor(),
            work: work.clone(),
        };
        let document = Document {
            html: &html,
            url: &url,
            base_url: &url,
            serialization: Serialization::Served,
        };
        let out = formats(&document, &request, &context);
        if let Some(h) = out.html.as_deref() {
            html_bytes = html_bytes.saturating_add(u64::try_from(h.len()).unwrap_or(0));
        }
        if let Some(m) = out.markdown.as_deref() {
            md_bytes = md_bytes.saturating_add(u64::try_from(m.len()).unwrap_or(0));
        }
        std::hint::black_box(out);
    }

    let mut extra = BTreeMap::new();
    extra.insert(
        "serialized_html_bytes".to_owned(),
        serde_json::json!(html_bytes),
    );
    extra.insert(
        "serialized_markdown_bytes".to_owned(),
        serde_json::json!(md_bytes),
    );

    Ok(WorkerOutput {
        family: "parse-extract".to_owned(),
        case: "serialize-html-md".to_owned(),
        units_completed: pages,
        unit_label: "pages".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}
