#![expect(
    clippy::disallowed_methods,
    reason = "a test's own statements, on no Shared path (ADR 0140)"
)]

use goodfetch_protocol::foxhound::provenance::RecordProvenance;
use goodfetch_protocol::point_in_time;
use std::cell::RefCell;
use std::path::Path;

use goodfetch_test_support::TestEnv;
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use rusqlite::{Connection, OpenFlags};

use super::{Query, read_through};

/// The `pages` Record numbered `number`, as the run file keeps it.
const INSERT: &str = "INSERT INTO records VALUES ('pages', ?1, ?1, 'https://shop.test/', '2026-01-05T09:00:00Z', '{}', NULL, '{}')";

thread_local! {
    /// The writer that commits `pages`' next Record once the traced reader
    /// of this thread starts its second statement over `records`, and how
    /// many it started.
    static WRITER: RefCell<Option<(Connection, u32)>> = const { RefCell::new(None) };
}

/// Commits the Record numbered 3 when the reader's second statement over
/// `records` begins, before that statement reads anything.
#[expect(
    clippy::needless_pass_by_value,
    reason = "trace_v2 takes a function of a TraceEvent by value"
)]
fn commit_before_the_second_read(event: TraceEvent<'_>) {
    let TraceEvent::Stmt(_, sql) = event else {
        return;
    };
    if sql.starts_with("--") || !sql.contains("FROM records") {
        return;
    }
    WRITER.with_borrow_mut(|writer| {
        let (connection, started) = writer.as_mut().expect("the test set a writer");
        *started += 1;
        if *started == 2 {
            connection.execute(INSERT, [3]).unwrap();
        }
    });
}

/// A run file in WAL mode at `file` holding `pages`' Records 1 and 2, and
/// its writer.
fn run_file(file: &Path) -> Connection {
    let writer = Connection::open(file).unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "the test's own new run file, which no other connection opens yet"
    )]
    writer
        .pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))
        .unwrap();
    for statement in crate::TABLES.statements {
        writer.execute(statement, []).unwrap();
    }
    for number in [1, 2] {
        writer.execute(INSERT, [number]).unwrap();
    }
    writer
}

/// The Provenance of the test attempt `9`'s Records.
fn provenance() -> RecordProvenance {
    RecordProvenance {
        request_id: "9".to_owned(),
        tier: None,
        encoding: None,
        origin: None,
        clean_up_rules: None,
        wall: None,
        payment: None,
        certificate_exception: None,
        robots_txt: None,
        value_transforms: Vec::new(),
        unread_fields: Vec::new(),
    }
}

/// A read through a number answers a page and whether that number has
/// committed from one state of the run file: a Record committed between
/// its statements is in neither or in both, so the read never says the
/// bound committed while its page lacks the bound's Record.
///
/// Covers: story:6-271
#[test]
fn a_read_through_a_number_answers_its_page_and_whether_it_committed_from_one_state() {
    let env = TestEnv::in_memory();
    let file = env.folder().join("run.sqlite");
    let writer = run_file(&file);
    let reader = Connection::open_with_flags(
        &file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    WRITER.with_borrow_mut(|slot| *slot = Some((writer, 0)));
    reader.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(commit_before_the_second_read),
    );

    let (page, committed) = read_through(
        &reader,
        Query {
            dataset: "pages",
            after: 2,
            through: Some(3),
            wall: None,
        },
        10,
    )
    .unwrap();
    reader.trace_v2(TraceEventCodes::empty(), None);
    let numbers: Vec<u64> = page.iter().map(|record| record.number).collect();
    let started = WRITER.with_borrow_mut(|slot| slot.take().map(|(_, started)| started));

    assert_eq!(
        (started, (numbers.as_slice(), committed)),
        (Some(2), (&[][..], false)),
        "the Record committed between the read's statements is in its page \
         exactly when the read says it committed"
    );
}

/// Each Record `commit` writes counts its serialization, once, and neither
/// a copy of its data nor a lookup of a value constant for the Run: it
/// takes the hash of the schema it was checked against, the one its
/// Dataset's row holds. It writes a Record's fields in the order they were
/// pushed (issue 2394).
#[test]
fn a_commit_counts_each_records_work_and_a_commit_of_none_counts_nothing() {
    use goodfetch_counted_work::{CountedWork, Row};
    use goodfetch_engine::mask::Masks;
    use goodfetch_protocol::foxhound::dataset::{DatasetDeclaration, RecordData};
    use serde_json::json;

    let env = TestEnv::new();
    let connection = run_file(&env.home().join("run"));
    let datasets = crate::Datasets::declare(&[DatasetDeclaration {
        name: "pages".to_owned(),
        schema: Some(json!({ "type": "object", "required": ["title"] })),
        key: Vec::new(),
    }])
    .unwrap();
    datasets.record(&connection).unwrap();
    let work = CountedWork::default();
    let records: Vec<RecordData> = (0..2)
        .map(|_| serde_json::from_str(r#"{ "title": "Dune", "price": 9 }"#).unwrap())
        .collect();
    let checked = datasets.check_pushed("pages", records, &work).unwrap();
    let (at, masks) = (
        point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap(),
        Masks::new(),
    );
    let provenance = provenance();
    let committing = super::Committing {
        request_id: "9",
        url: "https://shop.test/",
        at: &at,
        provenance: &provenance,
        masks: &masks,
        work: &work,
        index: true,
    };
    let read = || {
        [
            Row::RecordDeepCopies,
            Row::RecordSerializations,
            Row::RecordConstantLookups,
        ]
        .map(|row| work.read(row))
    };

    super::commit(&connection, committing, &crate::Checked::default()).unwrap();
    assert_eq!(read(), [0, 0, 0]);

    super::commit(&connection, committing, &checked).unwrap();
    let committed: Vec<(String, Option<String>, Option<String>)> = connection
        .prepare(
            "SELECT data, schema_hash, (SELECT schema_hash FROM datasets WHERE name = 'pages')
             FROM records WHERE work_item = '9' ORDER BY number",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    // The SHA-256 of `{"required":["title"],"type":"object"}`.
    let hash = Some("7db5dcaef9c7f2b340069704aea676e028b6c80dee2a0902cf163794b547f1d1".to_owned());
    assert_eq!(
        (read(), committed),
        (
            [0, 2, 0],
            vec![
                (
                    r#"{"title":"Dune","price":9}"#.to_owned(),
                    hash.clone(),
                    hash
                );
                2
            ]
        )
    );
}

/// A commit with indexing on writes each Record's values into
/// `record_search`, where any of its words finds it, whatever the script,
/// case, normalization or the invisible marks around it; with indexing
/// off, it writes no index row.
///
/// Covers: story:12-208, setting:dataset.search.index
#[test]
fn a_commit_indexes_each_records_words_only_while_indexing_is_on() {
    use goodfetch_counted_work::CountedWork;
    use goodfetch_engine::mask::Masks;
    use goodfetch_protocol::foxhound::dataset::{DatasetDeclaration, RecordData};
    use goodfetch_test_support::unicode_record;
    use serde_json::{Map, Value};

    let env = TestEnv::new();
    let connection = run_file(&env.home().join("run"));
    let datasets = crate::Datasets::declare(&[DatasetDeclaration {
        name: "pages".to_owned(),
        schema: None,
        key: Vec::new(),
    }])
    .unwrap();
    datasets.record(&connection).unwrap();
    let work = CountedWork::default();
    let unicode = Value::Object(
        unicode_record()
            .fields
            .into_iter()
            .map(|field| (field.name, Value::String(field.text)))
            .collect::<Map<_, _>>(),
    );
    let (at, masks) = (
        point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap(),
        Masks::new(),
    );
    let provenance = provenance();
    for (value, index) in [
        (unicode, true),
        (serde_json::json!({ "title": "Dune", "pages": 412 }), false),
    ] {
        let checked = datasets
            .check_pushed("pages", vec![RecordData::of(&value).unwrap()], &work)
            .unwrap();
        let committing = super::Committing {
            request_id: "9",
            url: "https://shop.test/",
            at: &at,
            provenance: &provenance,
            masks: &masks,
            work: &work,
            index,
        };
        super::commit(&connection, committing, &checked).unwrap();
    }
    let found = |words: &str| -> Vec<(String, i64)> {
        connection
            .prepare("SELECT dataset, number FROM record_search WHERE record_search MATCH ?1")
            .unwrap()
            .query_map([words], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let words = [
        "שלום",
        "world",
        "مرحبا",
        "עברית",
        "end",
        "café",
        "cafe\u{301}",
        "CAFE",
        "leads",
        "\"byte order\"",
        "three",
        "Dune",
        "412",
    ];

    assert_eq!(
        words.map(|words| (words, found(words))),
        words.map(|words| {
            let unicode = !matches!(words, "Dune" | "412");
            (
                words,
                if unicode {
                    // After the run file's Records 1 and 2.
                    vec![("pages".to_owned(), 3)]
                } else {
                    Vec::new()
                },
            )
        }),
        "each word of the indexed Record finds it, and none of the Record \
         committed with indexing off is indexed"
    );
}

#[test]
fn prune_acknowledged_removes_only_records_every_sink_acknowledged_past_retention() {
    use std::time::{Duration, UNIX_EPOCH};

    use goodfetch_counted_work::CountedWork;
    use goodfetch_engine::mask::Masks;
    use goodfetch_protocol::foxhound::dataset::{DatasetDeclaration, RecordData};

    let connection = Connection::open_in_memory().unwrap();
    for statement in crate::TABLES.statements {
        connection.execute(statement, []).unwrap();
    }
    let datasets = crate::Datasets::declare(&[DatasetDeclaration {
        name: "pages".to_owned(),
        schema: None,
        key: Vec::new(),
    }])
    .unwrap();
    datasets.record(&connection).unwrap();

    let t0 = UNIX_EPOCH + Duration::from_secs(1_000_000);
    let t1 = t0 + Duration::from_secs(3_600);
    let t2 = t0 + Duration::from_secs(10_000);
    let work = CountedWork::default();
    let masks = Masks::new();
    let provenance = provenance();
    let push = |req: &str, at: std::time::SystemTime, title: &str| {
        let checked = datasets
            .check_pushed(
                "pages",
                vec![RecordData::of(&serde_json::json!({ "title": title })).unwrap()],
                &work,
            )
            .unwrap();
        super::commit(
            &connection,
            super::Committing {
                request_id: req,
                url: "https://shop.test/",
                at: &at,
                provenance: &provenance,
                masks: &masks,
                work: &work,
                index: true,
            },
            &checked,
        )
        .unwrap();
    };
    push("r1", t0, "alpha");
    push("r2", t0, "beta");
    push("r3", t2, "gamma");

    let read_all = || {
        super::read(
            &connection,
            Query {
                dataset: "pages",
                after: 0,
                through: None,
                wall: None,
            },
            10,
        )
        .unwrap()
    };

    // With no Sink registered, nothing is ever pruned even past retention.
    assert_eq!(super::prune_acknowledged(&connection, t2).unwrap(), 0);
    assert_eq!(read_all().len(), 3);

    // Two Sinks registered; only one acknowledges through 2 -> min_ack is 0 -> nothing pruned.
    super::register_sink(&connection, "pages", "warehouse").unwrap();
    super::register_sink(&connection, "pages", "archive").unwrap();
    super::acknowledge_sink(&connection, "pages", "warehouse", 2).unwrap();
    assert_eq!(super::prune_acknowledged(&connection, t1).unwrap(), 0);

    // Second Sink acknowledges through 1 -> only Record 1 (at t0 <= t1) is pruned.
    super::acknowledge_sink(&connection, "pages", "archive", 1).unwrap();
    assert_eq!(super::prune_acknowledged(&connection, t1).unwrap(), 1);

    // Second Sink acknowledges through 3 -> Record 2 (t0 <= t1) pruned; Record 3 (t2 > t1) kept.
    super::acknowledge_sink(&connection, "pages", "archive", 3).unwrap();
    assert_eq!(super::prune_acknowledged(&connection, t1).unwrap(), 1);
    let remaining = read_all();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].number, 3);

    // Even past t2, warehouse has only acknowledged through 2, so Record 3 stays.
    assert_eq!(super::prune_acknowledged(&connection, t2).unwrap(), 0);

    // Once warehouse acknowledges 3 as well, Record 3 is pruned; a new commit takes number 4 (never 1).
    super::acknowledge_sink(&connection, "pages", "warehouse", 3).unwrap();
    assert_eq!(super::prune_acknowledged(&connection, t2).unwrap(), 1);
    push("r4", t2, "delta");
    let after = read_all();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].number, 4);
}

#[test]
fn warm_search_index_commits_nothing_leaves_index_empty_and_skips_missing_or_populated_tables() {
    use std::sync::Arc;

    // Without `record_search`, warming is a no-op.
    let bare = Connection::open_in_memory().unwrap();
    super::warm_search_index(&bare).unwrap();

    // Fresh run file with `record_search`: warming commits zero transactions and leaves zero rows.
    let connection = Connection::open_in_memory().unwrap();
    for statement in crate::TABLES.statements {
        connection.execute(statement, []).unwrap();
    }
    let commits = Arc::new(crate::sync::Mutex::new(0_u64));
    let counted = Arc::clone(&commits);
    connection
        .commit_hook(Some(move || {
            *counted.lock() += 1;
            false
        }))
        .unwrap();
    let rollbacks = Arc::new(crate::sync::Mutex::new(0_u64));
    let rolled_back = Arc::clone(&rollbacks);
    connection
        .rollback_hook(Some(move || {
            *rolled_back.lock() += 1;
        }))
        .unwrap();

    super::warm_search_index(&connection).unwrap();
    assert_eq!(*commits.lock(), 0);
    assert_eq!(*rollbacks.lock(), 1);
    let idx_rows: i64 = connection
        .query_row("SELECT count(*) FROM record_search_idx", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(idx_rows, 0);
    connection
        .execute(
            "INSERT INTO record_search (record_search, rank) VALUES ('integrity-check', 1)",
            [],
        )
        .unwrap();

    // Warming inside an already-open transaction rolls back only its savepoint.
    connection.execute("BEGIN IMMEDIATE", []).unwrap();
    connection
        .execute(
            "INSERT INTO datasets (name, position, schema, schema_hash, key) VALUES ('pages', 0, NULL, NULL, '[]')",
            [],
        )
        .unwrap();
    super::warm_search_index(&connection).unwrap();
    connection.execute("COMMIT", []).unwrap();
    let dataset_count: i64 = connection
        .query_row("SELECT count(*) FROM datasets", [], |row| row.get(0))
        .unwrap();
    assert_eq!(dataset_count, 1);

    // Populated index: first real row starts at rowid 1 (no drift), and
    // warming leaves existing indexed rows untouched.
    connection
        .execute(
            "INSERT INTO record_search (dataset, number, text) VALUES ('pages', 1, 'hello world')",
            [],
        )
        .unwrap();
    assert_eq!(connection.last_insert_rowid(), 1);
    let commits_before = *commits.lock();
    super::warm_search_index(&connection).unwrap();
    assert_eq!(*commits.lock(), commits_before);
    assert_eq!(*rollbacks.lock(), 1);
    let found: i64 = connection
        .query_row(
            "SELECT number FROM record_search WHERE record_search MATCH 'hello'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(found, 1);
}

#[rstest::rstest]
#[case::nested_objects_and_arrays_keep_key_order(
    r#"{"z":"first","a":{"m":"second","b":["third",4]},"k":"fifth"}"#,
    Some("first second third 4 fifth")
)]
#[case::scalars_include_text_integer_and_real(
    r#"{"s":"Dune","i":42,"neg":-7,"z":0,"f":12.5,"zero_f":0.0}"#,
    Some("Dune 42 -7 0 12.5 0.0")
)]
#[case::booleans_and_null_are_excluded(
    r#"{"a":null,"b":true,"c":false,"d":[null,true,false],"e":"kept"}"#,
    Some("kept")
)]
#[case::only_excluded_types_and_empty_containers_yield_none(
    r#"{"a":null,"b":true,"c":false,"d":[],"e":{}}"#,
    None
)]
#[case::empty_object_yields_none("{}", None)]
#[case::empty_array_yields_none("[]", None)]
#[case::single_empty_string_yields_empty_some(r#"{"a":""}"#, Some(""))]
#[case::empty_strings_preserve_group_concat_separators(
    r#"{"a":"","b":"x","c":"","d":"y"}"#,
    Some(" x  y")
)]
#[case::root_scalar_string(r#""standalone""#, Some("standalone"))]
#[case::root_scalar_integer("42", Some("42"))]
#[case::root_scalar_null_yields_none("null", None)]
#[case::keys_are_not_indexed(
    r#"{"hidden_key":"visible_value","123":456,"k\"ey":"after"}"#,
    Some("visible_value 456 after")
)]
#[case::unicode_and_json_escapes(
    r#"{"u":"café שלום مرحبا","e":"🚀","s":"\uD83D\uDE00","esc":"a\"b\\c\/d\ne\tf\rg\bh\fi\u001fj"}"#,
    Some("café שלום مرحبا 🚀 😀 a\"b\\c/d\ne\tf\rg\u{0008}h\u{000c}i\u{001f}j")
)]
#[case::boundary_and_scientific_numbers(
    "[9223372036854775807,-9223372036854775808,9223372036854775808,-9223372036854775809,18446744073709551615,0.0,-0.0,-0,0.1,1e-1,0.2,0.3,0.7,1.1,12.3,49.47,4947e-2,1e5,1e14,1e15,1e16,1e17,1e20,9.999999999999998e16,9.999999999999999e-5,1e-4,1e-5,0.0001,0.00001,-0.0001,-0.00001,1.2e-5,1e100,1e-100,999999999999999.0,9999999999999999.0,0.30000000000000004,1.23456789012345,0.123456789012345,0.12345678901234,1.2345678901234567,1.50]",
    None
)]
fn search_text_extraction_matches_sqlite_json_tree(
    #[case] json: &str,
    #[case] expected_literal: Option<&str>,
) {
    let connection = Connection::open_in_memory().unwrap();
    let sqlite_text: Option<String> = connection
        .query_row(
            "SELECT group_concat(value, ' ') FROM json_tree(?1) WHERE type IN ('text', 'integer', 'real')",
            [json],
            |row| row.get(0),
        )
        .unwrap();
    let mut buffer = String::new();

    let extracted = super::extract_search_text(json, &mut buffer);

    if let Some(expected) = expected_literal {
        assert_eq!(sqlite_text.as_deref(), Some(expected));
    }
    assert_eq!(extracted, sqlite_text.as_deref());
}

#[test]
fn search_text_extraction_handles_deeply_nested_json_without_stack_overflow() {
    let depth = 5_000;
    let mut json = String::with_capacity(depth * 7 + 16);
    for _ in 0..depth {
        json.push_str(r#"{"a":["#);
    }
    json.push_str(r#""deep-leaf""#);
    for _ in 0..depth {
        json.push_str("]}");
    }
    let mut buffer = String::new();

    let extracted = super::extract_search_text(&json, &mut buffer);

    assert_eq!(extracted, Some("deep-leaf"));
}

#[test]
fn search_text_extraction_reuses_buffer_across_records() {
    let mut buffer = String::new();

    let first = super::extract_search_text(r#"{"a":"long-first-value-here"}"#, &mut buffer)
        .map(str::to_owned);
    let capacity_after_first = buffer.capacity();
    let second = super::extract_search_text(r#"{"a":"tiny"}"#, &mut buffer).map(str::to_owned);

    assert_eq!(first.as_deref(), Some("long-first-value-here"));
    assert_eq!(second.as_deref(), Some("tiny"));
    assert_eq!(buffer.capacity(), capacity_after_first);
}

#[test]
fn a_commit_masks_secrets_in_the_search_index_and_excludes_keys_and_booleans() {
    use goodfetch_counted_work::{CountedWork, Row};
    use goodfetch_engine::mask::{Masks, Reach, Redaction};
    use goodfetch_protocol::foxhound::dataset::{DatasetDeclaration, RecordData};

    let env = TestEnv::new();
    let connection = run_file(&env.home().join("run"));
    let datasets = crate::Datasets::declare(&[DatasetDeclaration {
        name: "pages".to_owned(),
        schema: None,
        key: Vec::new(),
    }])
    .unwrap();
    datasets.record(&connection).unwrap();
    let masks = Masks::new();
    let run_mask = masks.for_run(Redaction::On);
    run_mask.join("api_token", &"supersecretcanaryvalue".into(), Reach::Value);
    let work = CountedWork::default();
    let checked = datasets
        .check_pushed(
            "pages",
            vec![
                RecordData::of(&serde_json::json!({
                    "onlykeyname": "visibleword",
                    "token_field": "prefix supersecretcanaryvalue suffix",
                    "flag": true,
                    "absent": null,
                    "price": 19.5
                }))
                .unwrap(),
            ],
            &work,
        )
        .unwrap();
    let at = point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap();
    let provenance = provenance();

    super::commit(
        &connection,
        super::Committing {
            request_id: "9",
            url: "https://shop.test/",
            at: &at,
            provenance: &provenance,
            masks: &masks,
            work: &work,
            index: true,
        },
        &checked,
    )
    .unwrap();

    let count = |term: &str| -> i64 {
        connection
            .query_row(
                "SELECT count(*) FROM record_search WHERE record_search MATCH ?1",
                [term],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!(count("supersecretcanaryvalue"), 0);
    assert_eq!(count("onlykeyname"), 0);
    assert_eq!(count("true"), 0);
    assert_eq!(count("null"), 0);
    assert_eq!(count("visibleword"), 1);
    assert_eq!(count("api_token"), 1);
    assert_eq!(count("19"), 1);
    assert_eq!(work.read(Row::RecordSerializations), 1);
    assert_eq!(work.read(Row::RecordDeepCopies), 0);
    assert_eq!(work.read(Row::RecordConstantLookups), 0);
}

#[test]
fn a_commit_with_no_indexable_scalars_still_inserts_its_search_row() {
    use goodfetch_counted_work::CountedWork;
    use goodfetch_engine::mask::Masks;
    use goodfetch_protocol::foxhound::dataset::{DatasetDeclaration, RecordData};

    let env = TestEnv::new();
    let connection = run_file(&env.home().join("run"));
    let datasets = crate::Datasets::declare(&[DatasetDeclaration {
        name: "pages".to_owned(),
        schema: None,
        key: Vec::new(),
    }])
    .unwrap();
    datasets.record(&connection).unwrap();
    let work = CountedWork::default();
    let checked = datasets
        .check_pushed(
            "pages",
            vec![
                RecordData::of(&serde_json::json!({
                    "flag": true,
                    "other": false,
                    "empty": null,
                    "nested": []
                }))
                .unwrap(),
            ],
            &work,
        )
        .unwrap();
    let at = point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap();
    let provenance = provenance();

    super::commit(
        &connection,
        super::Committing {
            request_id: "9",
            url: "https://shop.test/",
            at: &at,
            provenance: &provenance,
            masks: &Masks::new(),
            work: &work,
            index: true,
        },
        &checked,
    )
    .unwrap();

    let rows: i64 = connection
        .query_row(
            "SELECT count(*) FROM record_search WHERE dataset = 'pages' AND number = 3",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1);
}
