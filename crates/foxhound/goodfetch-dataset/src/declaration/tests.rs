use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::foxhound::crawl::PushedRecord;
use goodfetch_protocol::foxhound::dataset::{DatasetDeclaration, RecordData};
use rusqlite::Connection;
use serde_json::{Value, json};

use super::{Datasets, Declarations};

fn data(value: &Value) -> RecordData {
    RecordData::of(value).unwrap()
}

/// The Datasets of a crawl declaring `books`, under a schema requiring
/// `title`, and `free`, under none.
fn declared() -> Datasets {
    Datasets::declare(&[
        DatasetDeclaration {
            name: "books".to_owned(),
            schema: Some(json!({ "type": "object", "required": ["title"] })),
            key: Vec::new(),
        },
        DatasetDeclaration {
            name: "free".to_owned(),
            schema: None,
            key: Vec::new(),
        },
    ])
    .unwrap()
}

fn pushed(dataset: &str, value: &Value) -> PushedRecord {
    PushedRecord {
        dataset: dataset.to_owned(),
        data: data(value),
    }
}

/// The validator builds, validations, and deep copies `work` counted.
fn counted(work: &CountedWork) -> (u64, u64) {
    (
        work.read(Row::RecordValidatorBuilds),
        work.read(Row::RecordValidations),
    )
}

/// F4's check validates once on both of its ways in, under a validator built
/// when the crawl starts, and a Dataset with no schema validates nothing;
/// building each schema's validator, once as the crawl starts, is no Record's
/// work (ADR 0138).
#[test]
fn a_records_check_validates_only_under_a_schema_and_builds_no_validator() {
    let datasets = declared();
    let work = CountedWork::default();
    assert_eq!(counted(&work), (0, 0));

    datasets
        .check(vec![pushed("books", &json!({ "title": "Dune" }))], &work)
        .unwrap();
    assert_eq!(counted(&work), (0, 1));

    datasets
        .check_pushed("books", vec![data(&json!({ "title": "Emma" }))], &work)
        .unwrap();
    assert_eq!(counted(&work), (0, 2));

    datasets
        .check_pushed("free", vec![data(&json!({ "title": "Kim" }))], &work)
        .unwrap();
    assert_eq!(counted(&work), (0, 2));
}

/// A refused push's rejection names the issues its one check found: each
/// Record of a push is validated once, refused or not (the audit's F4-1),
/// with no validator built.
#[test]
fn a_refused_push_validates_each_of_its_records_once() {
    let work = CountedWork::default();

    let refused = declared().check_pushed(
        "books",
        vec![
            data(&json!({ "title": "Emma", "isbn": "1" })),
            data(&json!({})),
            data(&json!({ "title": "Kim", "isbn": "3" })),
        ],
        &work,
    );

    assert!(refused.is_err());
    assert_eq!(counted(&work), (0, 3));
}

/// A run file no crawl wrote holds no Dataset's table, so it declares no
/// Dataset (as `dataset.list` answers), and a read of any Dataset in it
/// is refused with `dataset_unknown`, not as a Run whose state cannot be
/// read.
#[test]
fn a_run_file_no_crawl_wrote_declares_no_dataset() {
    let unwritten = Connection::open_in_memory().unwrap();

    let declared = Declarations::read(&unwritten).unwrap();

    assert_eq!(
        (
            declared.declarations().len(),
            declared.readable("books").unwrap_err().code()
        ),
        (0, "dataset_unknown")
    );
}

/// Top-level fields starting with `#` are reserved for the engine (such as
/// an Export's `#wall` marker) and refused with `record_invalid`, one issue
/// per such field, for Datasets with or without a schema, with zero deep
/// copies and zero validator builds. A `#` inside a field name (`a#b`) or
/// inside a nested object is accepted.
#[test]
fn top_level_hash_fields_are_refused_in_place_while_inner_and_nested_hashes_hold() {
    let datasets = declared();
    let work = CountedWork::default();

    // Accepted: `#` inside a top-level name and `#` in a nested object's field.
    datasets
        .check_pushed(
            "books",
            vec![data(&json!({
                "title": "Dune",
                "a#b": 1,
                "nested": { "#wall": true, "#other": "ok" }
            }))],
            &work,
        )
        .unwrap();
    datasets
        .check_pushed(
            "free",
            vec![data(&json!({
                "a#b": 1,
                "nested": { "#wall": true }
            }))],
            &work,
        )
        .unwrap();

    // Refused on a Dataset with a schema (including multiple `#`-prefixed fields).
    let with_schema = datasets
        .check_pushed(
            "books",
            vec![data(&json!({
                "title": "Dune",
                "#wall": { "kind": "paywall" },
                "#meta/a~b": 1
            }))],
            &work,
        )
        .unwrap_err();
    assert_eq!(with_schema.error.code(), "record_invalid");
    assert_eq!(with_schema.staged.records(), []);
    let issues = with_schema.error.details().unwrap()["records"][0]["issues"]
        .as_array()
        .unwrap();
    let paths: Vec<&str> = issues
        .iter()
        .map(|issue| issue["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["/#meta~1a~0b", "/#wall"]);
    assert!(issues.iter().all(|issue| {
        issue["message"]
            .as_str()
            .unwrap()
            .contains("reserved for the engine")
    }));

    // Refused on a Dataset without a schema, via both `check_pushed` and `check`.
    let without_schema = datasets
        .check_pushed("free", vec![data(&json!({ "#wall": "custom" }))], &work)
        .unwrap_err();
    assert_eq!(without_schema.error.code(), "record_invalid");
    assert_eq!(without_schema.staged.records(), []);
    let issues = without_schema.error.details().unwrap()["records"][0]["issues"]
        .as_array()
        .unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["path"], "/#wall");

    let via_check = datasets
        .check(vec![pushed("free", &json!({ "#wall": "custom" }))], &work)
        .unwrap_err();
    assert_eq!(via_check.code(), "record_invalid");

    // Shared paths (ADR 0140): 0 validator builds, 0 deep copies, 2 schema validations.
    assert_eq!(counted(&work), (0, 2));
    assert_eq!(work.read(Row::RecordDeepCopies), 0);
}
