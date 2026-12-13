//! The extractor's heap metrics, under gungraun's DHAT with the system
//! allocator (ADR 0071): `formats` over a 1 MiB page with every format
//! asked, a standalone Markdown-only benchmark, and per-stage DHAT
//! breakdowns (`parse`, `clean`, `extract`, `format`).

mod scenarios;

use std::hint::black_box;

use gungraun::Tool;
use gungraun::prelude::*;

#[library_benchmark]
#[bench::one_mebibyte_every_format(scenarios::page())]
fn every_format(html: String) -> usize {
    black_box(scenarios::read_every_format(black_box(&html)))
}

library_benchmark_group!(name = formats, benchmarks = every_format);

#[library_benchmark]
#[bench::one_mebibyte_markdown_full(scenarios::page())]
fn markdown_full(html: String) -> usize {
    black_box(scenarios::read_markdown_full(black_box(&html)))
}

library_benchmark_group!(name = markdown, benchmarks = markdown_full);

#[library_benchmark]
#[bench::one_mebibyte_parse(scenarios::page())]
fn stage_parse(html: String) -> usize {
    black_box(scenarios::stage_parse(black_box(&html)))
}

#[library_benchmark]
#[bench::one_mebibyte_clean(setup = scenarios::stage_input)]
fn stage_clean(input: scenarios::StageInput) -> usize {
    black_box(scenarios::stage_clean(black_box(&input)))
}

#[library_benchmark]
#[bench::one_mebibyte_extract(setup = scenarios::stage_input)]
fn stage_extract(input: scenarios::StageInput) -> usize {
    black_box(scenarios::stage_extract(black_box(input)))
}

#[library_benchmark]
#[bench::one_mebibyte_format(setup = scenarios::stage_input)]
fn stage_format(input: scenarios::StageInput) -> usize {
    black_box(scenarios::stage_format(black_box(&input)))
}

library_benchmark_group!(
    name = stages,
    benchmarks = [stage_parse, stage_clean, stage_extract, stage_format]
);

main!(
    config = LibraryBenchmarkConfig::default().default_tool(Tool::DHAT),
    library_benchmark_groups = [formats, markdown, stages]
);
