//! Foxhound's crawl heap metrics, under gungraun's DHAT with the system
//! allocator (ADR 0071): DHAT counts allocations by replacing `malloc`.
//!
//! ADR 0134's bytes allocated per crawled page: `xtask perf` divides
//! `crawl::in_memory_pages`' total bytes by the body bytes
//! `pages.source.toml` records and holds the quotient at 2× or under. The
//! whole process counts, as the Frontier's benchmark does: an allocation of
//! SQLite's page cache, or of a page's parse deep in the crawl's tasks, sits
//! deeper than DHAT's 25 callers below the benchmark function, where the
//! default entry point would leave it out. The benchmark takes no
//! argument, so its ID is the one the ceiling reads, and its site's bodies
//! are borrowed from a static fixture, so serving them allocates nothing.
//!
//! `admit_seeds`: the allocations of a crawl's seed admission, a thousand
//! seeds the Run's start admits through the crawl's Run state (#2167).
//!
//! `residual`: whole-process diagnostic isolation cells (#4792) that keep
//! `crawl::in_memory_pages` (and its 2× ceiling / Exception X3) untouched while
//! separating fixed process setup, small-page per-page overhead, streaming
//! links-only, text extraction, and Markdown extraction (#4696 overlap only).
#![expect(clippy::disallowed_methods, reason = "benchmark harness, ADR 0071")]

#[expect(
    dead_code,
    reason = "the fixture's counts cell, which the counts benchmark runs and this one does not"
)]
mod scenarios;

use std::hint::black_box;

use goodfetch_engine::metrics::Metrics;
use gungraun::prelude::*;
use gungraun::{Dhat, EntryPoint, Tool};
use scenarios::ResidualDiagnostic;

#[library_benchmark(
    config = LibraryBenchmarkConfig::default()
        .tool(Dhat::default().entry_point(EntryPoint::None))
)]
fn in_memory_pages() -> usize {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let crawled = scenarios::crawl(home.path(), std::time::UNIX_EPOCH, 0);
    assert_eq!(
        crawled.body_bytes,
        scenarios::body_bytes(),
        "invariant: the site sends each body once"
    );
    assert_eq!(
        crawled.attempts,
        u64::try_from(scenarios::PAGES.len() + 1).unwrap_or(u64::MAX),
        "the site serves each page to one attempt"
    );
    black_box(crawled.records.len())
}

library_benchmark_group!(name = crawl, benchmarks = in_memory_pages);

// `admit_seeds`: a crawl started with a thousand seeds, its allocations
// bounded to the seed admission of the crawl's Run state, as
// `instructions.rs` bounds its count (#2167).
#[library_benchmark(
    config = LibraryBenchmarkConfig::default().tool(Dhat::default().entry_point(
        EntryPoint::Custom("goodfetch_crawl::run_state::admission::admit_seeds".to_owned())
    ))
)]
#[bench::a_thousand_shop_links(scenarios::shop_links(1_000))]
fn admit_seeds(links: Vec<String>) -> usize {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    black_box(scenarios::start_with_seeds(
        home.path(),
        std::time::UNIX_EPOCH,
        0,
        black_box(&links),
    ))
}

library_benchmark_group!(name = seeds, benchmarks = admit_seeds);

fn run_residual(kind: ResidualDiagnostic, expect_full_body: bool) -> usize {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let crawled = scenarios::crawl_diagnostic(
        home.path(),
        std::time::UNIX_EPOCH,
        0,
        kind,
        Metrics::default(),
    );
    if expect_full_body {
        assert_eq!(
            crawled.body_bytes,
            scenarios::body_bytes(),
            "invariant: the site sends each body once"
        );
    }
    assert_eq!(
        crawled.attempts,
        u64::try_from(scenarios::PAGES.len() + 1).unwrap_or(u64::MAX),
        "the site serves each page to one attempt"
    );
    black_box(crawled.records.len())
}

#[library_benchmark(
    config = LibraryBenchmarkConfig::default()
        .tool(Dhat::default().entry_point(EntryPoint::None))
)]
fn fixed_setup() -> u64 {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    black_box(scenarios::fixed_setup(
        home.path(),
        std::time::UNIX_EPOCH,
        0,
    ))
}

#[library_benchmark(
    config = LibraryBenchmarkConfig::default()
        .tool(Dhat::default().entry_point(EntryPoint::None))
)]
fn small_pages() -> usize {
    run_residual(ResidualDiagnostic::SmallPages, false)
}

#[library_benchmark(
    config = LibraryBenchmarkConfig::default()
        .tool(Dhat::default().entry_point(EntryPoint::None))
)]
fn links_only() -> usize {
    run_residual(ResidualDiagnostic::LinksOnlyStreaming, true)
}

#[library_benchmark(
    config = LibraryBenchmarkConfig::default()
        .tool(Dhat::default().entry_point(EntryPoint::None))
)]
fn text_format() -> usize {
    run_residual(ResidualDiagnostic::TextFormat, true)
}

#[library_benchmark(
    config = LibraryBenchmarkConfig::default()
        .tool(Dhat::default().entry_point(EntryPoint::None))
)]
fn markdown_format() -> usize {
    run_residual(ResidualDiagnostic::MarkdownFormat, true)
}

library_benchmark_group!(
    name = residual,
    benchmarks = [
        fixed_setup,
        small_pages,
        links_only,
        text_format,
        markdown_format
    ]
);

// BoringSSL, which goodfetch-page's egress relay links, brings libstdc++,
// whose emergency exception pool is allocated while the loader starts the
// process, on a stack DHAT unwinds into frames with no location, which
// gungraun cannot read: the pool is left out, as no benchmark throws a C++
// exception.
main!(
    config = LibraryBenchmarkConfig::default()
        .default_tool(Tool::DHAT)
        .env("GLIBCXX_TUNABLES", "glibcxx.eh_pool.obj_count=0"),
    library_benchmark_groups = [crawl, seeds, residual]
);
