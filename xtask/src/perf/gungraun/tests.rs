use rstest::rstest;

use super::super::figure::{Figure, HeadValue, Measured};
use super::{read, read_joined, source};

/// A benchmark's ID reads back as its package, its bench file and its
/// function; a subject that is no benchmark's reads as none.
#[rstest]
#[case::a_benchmark(
    "goodfetch-frontier/instructions::frontier::push",
    Some(("goodfetch-frontier", "instructions", "push"))
)]
#[case::a_benchmark_with_an_id(
    "goodfetch-page/parse::html::parse/large",
    Some(("goodfetch-page", "parse", "parse"))
)]
#[case::no_group("goodfetch-page/parse::parse", None)]
#[case::no_package("instructions::frontier::push", None)]
#[case::a_size("goodfetch-sdk.js", None)]
fn a_benchmark_id_reads_back_as_where_it_is_written(
    #[case] subject: &str,
    #[case] written: Option<(&str, &str, &str)>,
) {
    assert_eq!(
        source(subject).map(|source| (source.package, source.file, source.function)),
        written
    );
}

fn summary_line(
    package_dir: &str,
    module_path: &str,
    id: Option<&str>,
    metrics: &[(&str, Option<u64>, Option<u64>)],
) -> String {
    let mut map = serde_json::Map::new();
    for (key, old, new) in metrics {
        let mut values = serde_json::Map::new();
        if let Some(old) = old {
            values.insert("old".to_owned(), serde_json::json!(old));
        }
        if let Some(new) = new {
            values.insert("new".to_owned(), serde_json::json!(new));
        }
        map.insert((*key).to_owned(), serde_json::json!({ "values": values }));
    }
    serde_json::json!({
        "version": "7",
        "module_path": module_path,
        "id": id,
        "package_dir": package_dir,
        "profiles": [{ "data": { "total": { "metrics": map } } }],
    })
    .to_string()
}

fn write_jsonl(path: &std::path::Path, lines: &[String]) {
    std::fs::write(path, format!("{}\n", lines.join("\n"))).expect("invariant: write jsonl");
}

fn write_join_fixtures(
    legacy_head: &std::path::Path,
    independent_base: &std::path::Path,
    independent_head: &std::path::Path,
) {
    let frontier = "crates/foxhound/goodfetch-frontier";
    let engine = "crates/goodfetch-engine";
    write_jsonl(
        legacy_head,
        &[
            summary_line(
                frontier,
                "instructions::frontier::push",
                None,
                &[("Ir", Some(1_000), Some(1_025))],
            ),
            summary_line(
                frontier,
                "heap::frontier::enqueue",
                Some("hundred_thousand_urls"),
                &[
                    ("TotalBlocks", Some(500), Some(510)),
                    ("TotalBytes", Some(120_000), Some(121_500)),
                    ("AtTGmaxBytes", Some(80_000), Some(80_400)),
                ],
            ),
            summary_line(
                engine,
                "instructions::dispatch::new_path",
                Some("small"),
                &[("Ir", None, Some(42_000))],
            ),
        ],
    );
    write_jsonl(
        independent_base,
        &[
            summary_line(
                frontier,
                "instructions::frontier::push",
                None,
                &[("Ir", None, Some(1_000))],
            ),
            summary_line(
                frontier,
                "heap::frontier::enqueue",
                Some("hundred_thousand_urls"),
                &[
                    ("TotalBlocks", None, Some(500)),
                    ("TotalBytes", None, Some(120_000)),
                    ("AtTGmaxBytes", None, Some(80_000)),
                ],
            ),
            summary_line(
                frontier,
                "instructions::frontier::removed",
                None,
                &[("Ir", None, Some(9_999))],
            ),
        ],
    );
    write_jsonl(
        independent_head,
        &[
            summary_line(
                frontier,
                "instructions::frontier::push",
                None,
                &[("Ir", None, Some(1_025))],
            ),
            summary_line(
                frontier,
                "heap::frontier::enqueue",
                Some("hundred_thousand_urls"),
                &[
                    ("TotalBlocks", None, Some(510)),
                    ("TotalBytes", None, Some(121_500)),
                    ("AtTGmaxBytes", None, Some(80_400)),
                ],
            ),
            summary_line(
                engine,
                "instructions::dispatch::new_path",
                Some("small"),
                &[("Ir", None, Some(42_000))],
            ),
        ],
    );
}

/// Joining independent `base.jsonl` and `head.jsonl` on `(benchmark_id, figure)`
/// produces the exact same measured `Measured` rows as legacy `--baseline=base`
/// `old`-field parsing across multi-metric summaries, parameterized IDs, and new
/// benchmarks (`base: None`), while explicitly surfacing base-only benchmarks as
/// [`HeadValue::Removed`].
#[test]
fn read_joined_matches_legacy_old_field_parsing_exactly() {
    let dir = tempfile::tempdir().expect("invariant: tempdir");
    let legacy_head = dir.path().join("legacy-head.jsonl");
    let independent_base = dir.path().join("base.jsonl");
    let independent_head = dir.path().join("head.jsonl");
    write_join_fixtures(&legacy_head, &independent_base, &independent_head);

    let from_legacy = read(&[&legacy_head]).expect("legacy read succeeds");
    let from_join =
        read_joined(&[&independent_base], &[&independent_head]).expect("read_joined succeeds");

    let head_present: Vec<Measured> = from_join
        .iter()
        .filter(|m| m.head != HeadValue::Removed)
        .cloned()
        .collect();
    assert_eq!(head_present, from_legacy);
    assert_eq!(
        from_join,
        vec![
            Measured {
                subject: "goodfetch-frontier/instructions::frontier::push".to_owned(),
                figure: Figure::Instructions,
                base: Some(1_000),
                head: HeadValue::Measured(1_025),
            },
            Measured {
                subject: "goodfetch-frontier/heap::frontier::enqueue/hundred_thousand_urls"
                    .to_owned(),
                figure: Figure::TotalAllocations,
                base: Some(500),
                head: HeadValue::Measured(510),
            },
            Measured {
                subject: "goodfetch-frontier/heap::frontier::enqueue/hundred_thousand_urls"
                    .to_owned(),
                figure: Figure::TotalBytes,
                base: Some(120_000),
                head: HeadValue::Measured(121_500),
            },
            Measured {
                subject: "goodfetch-frontier/heap::frontier::enqueue/hundred_thousand_urls"
                    .to_owned(),
                figure: Figure::GlobalMaximumBytes,
                base: Some(80_000),
                head: HeadValue::Measured(80_400),
            },
            Measured {
                subject: "goodfetch-engine/instructions::dispatch::new_path/small".to_owned(),
                figure: Figure::Instructions,
                base: None,
                head: HeadValue::Measured(42_000),
            },
            Measured {
                subject: "goodfetch-frontier/instructions::frontier::removed".to_owned(),
                figure: Figure::Instructions,
                base: Some(9_999),
                head: HeadValue::Removed,
            },
        ]
    );
}

#[test]
fn read_joined_marks_head_metric_without_new_value_as_missing() {
    let dir = tempfile::tempdir().expect("invariant: tempdir");
    let base = dir.path().join("base.jsonl");
    let head = dir.path().join("head.jsonl");
    let frontier = "crates/foxhound/goodfetch-frontier";
    write_jsonl(
        &base,
        &[summary_line(
            frontier,
            "instructions::frontier::push",
            None,
            &[("Ir", None, Some(1_000))],
        )],
    );
    write_jsonl(
        &head,
        &[summary_line(
            frontier,
            "instructions::frontier::push",
            None,
            &[("Ir", None, None)],
        )],
    );

    let joined = read_joined(&[&base], &[&head]).expect("read_joined succeeds");
    assert_eq!(
        joined,
        vec![Measured {
            subject: "goodfetch-frontier/instructions::frontier::push".to_owned(),
            figure: Figure::Instructions,
            base: Some(1_000),
            head: HeadValue::Missing,
        }]
    );
}
