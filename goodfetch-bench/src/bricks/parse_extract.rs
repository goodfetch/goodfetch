//! Layer 1 `parse-extract` atomic microbenchmark brick family (#4164):
//! streaming `lol_html` vs full `dom_query` tree, real `goodfetch-clean-up-rules`
//! (`FilterLists::embedded`, `matching::judge`, `removal::remove`, and
//! `HostCache` hit/miss with median-of-3 Callgrind and `CountedWork`),
//! `dom_smoothie` vs `rs-trafilatura`, and HTML/Markdown serialization through
//! `goodfetch-extractor`.

use std::collections::BTreeMap;

use goodfetch_clean_up_rules::matching::{Choices, Request as RuleRequest, ResourceKind, judge};
use goodfetch_clean_up_rules::never_block::NeverBlock;
use goodfetch_clean_up_rules::removal::{HostCache, Rules, remove};
use goodfetch_clean_up_rules::rules::FilterLists;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_extractor::{
    Attempts, BuiltIn, Chosen, Context, Document, Query, Serialization, StreamSelector, Streaming,
    formats,
};
use goodfetch_protocol::page::{
    Asked, FormatsRequest, HtmlFormat, MarkdownContent, MarkdownFormat, MarkdownOptions,
};

use crate::bricks::{BrickRunOptions, BrickSpec};
use crate::schema::{MicroError, WorkerOutput};
use crate::telemetry::snapshot_counted_work;
use crate::types::Metric;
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
        description: "Real FilterLists::embedded network matching and cosmetic DOM removal via goodfetch-clean-up-rules (median-of-3 Callgrind)",
        unit_label: "pages",
        default_scale: 24,
        adblock_seeded: true,
        opt_in_scale: false,
        workspace_target: Some(COUNTS_EXTRACTION_TARGET),
        run: run_adblock_cleanup,
    },
    BrickSpec {
        family: "parse-extract",
        case: "adblock-host-cache",
        description: "Real goodfetch-clean-up-rules HostCache hit (bounded) vs miss (bound=0) with CountedWork F1.rule_list_builds (median-of-3 Callgrind)",
        unit_label: "pages",
        default_scale: 24,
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

fn run_lol_html_stream(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let pages = options.scale(12, 80);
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
    extra.insert("engine".to_owned(), serde_json::json!("lol_html"));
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
        counting_vfs: Metric::NotApplicable,
        tokio_runtime: None,
        extra,
    })
}

fn run_dom_query_tree(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let pages = options.scale(8, 60);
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
            reason = "Layer 1 dom-query-tree microbenchmark explicitly measures CountedWork::parse_html (ADR 0138)"
        )]
        let parsed = work.parse_html(Row::PageParses, &html);
        let h1_count = parsed.select_matcher(&heading_matcher).length();
        let a_count = parsed.select_matcher(&link_matcher).length();
        matched_elements =
            matched_elements.saturating_add(u64::try_from(h1_count + a_count).unwrap_or(0));
        std::hint::black_box(&parsed);
    }

    let mut extra = BTreeMap::new();
    extra.insert("engine".to_owned(), serde_json::json!("dom_query"));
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
        counting_vfs: Metric::NotApplicable,
        tokio_runtime: None,
        extra,
    })
}

fn default_cleanup_choices() -> Choices {
    Choices {
        ads: true,
        trackers: true,
        annoyances: true,
        extra: false,
        first_party_scripts: true,
        block_resources: Vec::new(),
    }
}

fn load_embedded_lists(brick: &str) -> Result<FilterLists, MicroError> {
    FilterLists::embedded().map_err(|err| MicroError::WorkerFailed {
        brick: brick.to_owned(),
        detail: format!("FilterLists::embedded() failed: {err}"),
    })
}

fn run_adblock_cleanup(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let pages = options.scale(4, 24);
    let lists = load_embedded_lists("parse-extract/adblock-cleanup")?;
    let choices = default_cleanup_choices();
    let never_block = NeverBlock::default();
    let host_cache = HostCache::new(64);
    let work = CountedWork::default();
    let html = generate_dev_html_specimen("parse-extract", "adblock-cleanup", 20, true);
    let source_url = dev_url("parse-extract", 1, 1);

    let subresources = [
        (
            "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js",
            ResourceKind::Script,
        ),
        (
            "https://www.google-analytics.com/analytics.js",
            ResourceKind::Script,
        ),
        (
            "https://cdn.l1-dev.invalid/assets/style.css",
            ResourceKind::Stylesheet,
        ),
        (
            "https://cdn.l1-dev.invalid/images/hero.webp",
            ResourceKind::Image,
        ),
    ];

    let mut blocked_requests = 0u64;
    let mut removed_elements = 0u64;
    for idx in 0..pages {
        for (url, kind) in subresources {
            let verdict = judge(
                &RuleRequest {
                    url,
                    source_url: &source_url,
                    kind,
                    method: "GET",
                },
                &never_block,
                Some(&lists),
                &choices,
            );
            if !verdict.sends_on() {
                blocked_requests = blocked_requests.saturating_add(1);
            }
        }
        let page_url = dev_url("parse-extract", 1, idx);
        #[expect(
            clippy::disallowed_methods,
            reason = "Layer 1 adblock-cleanup microbenchmark explicitly parses HTML for removal::remove (ADR 0138)"
        )]
        let parsed = work.parse_html(Row::PageParses, &html);
        let removal = remove(
            &parsed,
            &page_url,
            Rules {
                lists: &lists,
                version: "embedded-l1",
                choices: &choices,
                hosts: &host_cache,
            },
            &work,
        );
        removed_elements = removed_elements.saturating_add(removal.removed.len() as u64);
    }

    let mut extra = BTreeMap::new();
    extra.insert("adblock_seeded".to_owned(), serde_json::json!(true));
    extra.insert(
        "blocked_requests".to_owned(),
        serde_json::json!(blocked_requests),
    );
    extra.insert(
        "removed_elements".to_owned(),
        serde_json::json!(removed_elements),
    );
    extra.insert(
        "host_cache_entries".to_owned(),
        serde_json::json!(host_cache.entries()),
    );

    Ok(WorkerOutput {
        family: "parse-extract".to_owned(),
        case: "adblock-cleanup".to_owned(),
        units_completed: pages,
        unit_label: "pages".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: Metric::NotApplicable,
        tokio_runtime: None,
        extra,
    })
}

fn run_adblock_host_cache(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let pages = options.scale(4, 24);
    let lists = load_embedded_lists("parse-extract/adblock-host-cache")?;
    let choices = default_cleanup_choices();
    let html = generate_dev_html_specimen("parse-extract", "adblock-host-cache", 12, true);
    let page_url = dev_url("parse-extract", 2, 0);

    // Bounded cache (`host_cache = 64`): builds rule list once for the host, then hits every page.
    let work_hit = CountedWork::default();
    let bounded_cache = HostCache::new(64);
    for _ in 0..pages {
        #[expect(
            clippy::disallowed_methods,
            reason = "Layer 1 adblock-host-cache microbenchmark explicitly parses HTML for HostCache comparison (ADR 0138)"
        )]
        let parsed = work_hit.parse_html(Row::PageParses, &html);
        let _ = remove(
            &parsed,
            &page_url,
            Rules {
                lists: &lists,
                version: "embedded-l1",
                choices: &choices,
                hosts: &bounded_cache,
            },
            &work_hit,
        );
    }

    // Disabled cache (`host_cache = 0`): rebuilds rule list on every single page.
    let work_miss = CountedWork::default();
    let uncached = HostCache::new(0);
    for _ in 0..pages {
        #[expect(
            clippy::disallowed_methods,
            reason = "Layer 1 adblock-host-cache microbenchmark explicitly parses HTML for uncached comparison (ADR 0138)"
        )]
        let parsed = work_miss.parse_html(Row::PageParses, &html);
        let _ = remove(
            &parsed,
            &page_url,
            Rules {
                lists: &lists,
                version: "embedded-l1",
                choices: &choices,
                hosts: &uncached,
            },
            &work_miss,
        );
    }

    let hit_counts = snapshot_counted_work(&work_hit);
    let miss_counts = snapshot_counted_work(&work_miss);
    let hit_rule_list_builds = hit_counts
        .value()
        .and_then(|m| m.get("F1.rule_list_builds"))
        .copied()
        .unwrap_or(0);
    let miss_rule_list_builds = miss_counts
        .value()
        .and_then(|m| m.get("F1.rule_list_builds"))
        .copied()
        .unwrap_or(0);

    let mut extra = BTreeMap::new();
    extra.insert("adblock_seeded".to_owned(), serde_json::json!(true));
    extra.insert(
        "hit_rule_list_builds".to_owned(),
        serde_json::json!(hit_rule_list_builds),
    );
    extra.insert(
        "miss_rule_list_builds".to_owned(),
        serde_json::json!(miss_rule_list_builds),
    );
    extra.insert(
        "host_cache_entries".to_owned(),
        serde_json::json!(bounded_cache.entries()),
    );
    extra.insert(
        "host_cache_bytes".to_owned(),
        serde_json::json!(bounded_cache.bytes()),
    );

    Ok(WorkerOutput {
        family: "parse-extract".to_owned(),
        case: "adblock-host-cache".to_owned(),
        units_completed: pages.saturating_mul(2),
        unit_label: "pages".to_owned(),
        counted_work: hit_counts,
        counting_vfs: Metric::NotApplicable,
        tokio_runtime: None,
        extra,
    })
}

fn run_extractor_builtin(
    case: &'static str,
    built_in: BuiltIn,
    options: &BrickRunOptions,
) -> WorkerOutput {
    let pages = options.scale(4, 24);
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
            numbered_links: false,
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
        counting_vfs: Metric::NotApplicable,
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
    let pages = options.scale(4, 24);
    let html = generate_dev_html_specimen("parse-extract", "serialize-html-md", 48, true);
    let url = dev_url("parse-extract", 0, 2);
    let work = CountedWork::default();
    let request = FormatsRequest {
        html: Some(HtmlFormat::Asked(Asked)),
        markdown: Some(MarkdownFormat::Options(MarkdownOptions {
            content: MarkdownContent::Fit,
            numbered_links: false,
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
        counting_vfs: Metric::NotApplicable,
        tokio_runtime: None,
        extra,
    })
}
