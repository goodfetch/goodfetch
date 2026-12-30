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

use super::Query;
use super::gaps::{GapCheck, RecordsPage, read_through_checked};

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
        purpose: None,
        site_preferences: None,
        value_transforms: Vec::new(),
        unread_fields: Vec::new(),
    }
}

/// A read through a number answers a page and whether that number has
/// committed from one state of the run file: a Record committed between
/// its statements is in neither or in both, so the read never says the
/// bound committed while its page lacks the bound's Record.
///
/// Covers: `story:6-271`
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

    let (
        RecordsPage::Page {
            records: page,
            committed,
            ..
        },
        _,
        _,
    ) = read_through_checked(
        &reader,
        Query {
            dataset: "pages",
            after: 2,
            through: Some(3),
            wall: None,
        },
        10,
        GapCheck::Always,
    )
    .unwrap()
    else {
        panic!("expected a page, not a gap");
    };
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
/// Covers: `story:12-208`, `setting:dataset.search.index`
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
                    "price": 19.5,
                    "precise": 1.234_567_890_123_4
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
    assert_eq!(count("2345678901234"), 1);
    assert_eq!(count("2345678901234001"), 0);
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

#[test]
fn dropping_an_earlier_staged_record_preserves_every_remaining_records_schema_hash() {
    use goodfetch_counted_work::{CountedWork, Row};
    use goodfetch_engine::mask::Masks;
    use goodfetch_protocol::foxhound::dataset::{DatasetDeclaration, RecordData};
    use serde_json::json;

    let env = TestEnv::new();
    let connection = run_file(&env.home().join("run"));
    let datasets = crate::Datasets::declare(&[
        DatasetDeclaration {
            name: "books".to_owned(),
            schema: Some(json!({ "type": "object", "required": ["title"] })),
            key: Vec::new(),
        },
        DatasetDeclaration {
            name: "notes".to_owned(),
            schema: None,
            key: Vec::new(),
        },
        DatasetDeclaration {
            name: "items".to_owned(),
            schema: Some(json!({ "type": "object", "required": ["sku"] })),
            key: Vec::new(),
        },
    ])
    .unwrap();
    datasets.record(&connection).unwrap();

    let work = CountedWork::default();
    let mut checked = datasets
        .check_pushed(
            "books",
            vec![RecordData::of(&json!({ "title": "Dune" })).unwrap()],
            &work,
        )
        .unwrap();
    checked.append(
        datasets
            .check_pushed(
                "notes",
                vec![RecordData::of(&json!({ "body": "memo" })).unwrap()],
                &work,
            )
            .unwrap(),
    );
    checked.append(
        datasets
            .check_pushed(
                "items",
                vec![RecordData::of(&json!({ "sku": "A-1" })).unwrap()],
                &work,
            )
            .unwrap(),
    );

    let staged = checked.take_staged();
    let mut kept = super::StagedRecords::with_capacity(staged.len());
    for staged_record in staged {
        if staged_record.dataset() == "books" {
            checked.record_drop("books", "filtered".to_owned());
            continue;
        }
        kept.push(staged_record);
    }
    checked.restore_staged(kept);

    let at = point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap();
    let provenance = provenance();
    let masks = Masks::new();
    super::commit(
        &connection,
        super::Committing {
            request_id: "9",
            url: "https://shop.test/",
            at: &at,
            provenance: &provenance,
            masks: &masks,
            work: &work,
            index: false,
        },
        &checked,
    )
    .unwrap();

    let committed: Vec<(String, String, Option<String>)> = connection
        .prepare(
            "SELECT dataset, data, schema_hash FROM records
             WHERE work_item = '9' ORDER BY rowid",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let items_hash: Option<String> = connection
        .query_row(
            "SELECT schema_hash FROM datasets WHERE name = 'items'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(items_hash.is_some());
    assert_eq!(
        committed,
        vec![
            ("notes".to_owned(), r#"{"body":"memo"}"#.to_owned(), None),
            (
                "items".to_owned(),
                r#"{"sku":"A-1"}"#.to_owned(),
                items_hash
            ),
        ]
    );
    assert_eq!(work.read(Row::RecordDeepCopies), 0);
    assert_eq!(work.read(Row::RecordConstantLookups), 0);
}

#[test]
fn modifying_a_staged_record_preserves_its_schema_hash() {
    use goodfetch_counted_work::{CountedWork, Row};
    use goodfetch_engine::mask::Masks;
    use goodfetch_protocol::foxhound::dataset::{DatasetDeclaration, RecordData};
    use serde_json::json;

    let env = TestEnv::new();
    let connection = run_file(&env.home().join("run"));
    let datasets = crate::Datasets::declare(&[
        DatasetDeclaration {
            name: "books".to_owned(),
            schema: Some(json!({ "type": "object", "required": ["title"] })),
            key: Vec::new(),
        },
        DatasetDeclaration {
            name: "items".to_owned(),
            schema: Some(json!({ "type": "object", "required": ["sku"] })),
            key: Vec::new(),
        },
        DatasetDeclaration {
            name: "notes".to_owned(),
            schema: None,
            key: Vec::new(),
        },
    ])
    .unwrap();
    datasets.record(&connection).unwrap();

    let work = CountedWork::default();
    let mut checked = datasets
        .check_pushed(
            "books",
            vec![RecordData::of(&json!({ "title": "Dune" })).unwrap()],
            &work,
        )
        .unwrap();
    checked.append(
        datasets
            .check_pushed(
                "items",
                vec![
                    RecordData::of(&json!({ "sku": "BAD" })).unwrap(),
                    RecordData::of(&json!({ "sku": "HOOK-REJECT" })).unwrap(),
                    RecordData::of(&json!({ "sku": "KEEP" })).unwrap(),
                ],
                &work,
            )
            .unwrap(),
    );
    checked.append(
        datasets
            .check_pushed(
                "notes",
                vec![RecordData::of(&json!({ "body": "before" })).unwrap()],
                &work,
            )
            .unwrap(),
    );

    let staged = checked.take_staged();
    let mut kept = super::StagedRecords::with_capacity(staged.len());
    for mut staged_record in staged {
        match staged_record.dataset() {
            "books" => {
                assert_eq!(
                    staged_record.record().data.raw().get(),
                    r#"{"title":"Dune"}"#
                );
                staged_record.record_mut().data =
                    RecordData::of(&json!({ "title": "Dune Messiah" })).unwrap();
                let valid = staged_record
                    .try_map_data(|dataset, data| {
                        datasets.check_hook_record(dataset, data, "normalize", &work)
                    })
                    .unwrap();
                kept.push(valid);
            }
            "items" if staged_record.record().data.raw().get() == r#"{"sku":"BAD"}"# => {
                staged_record.record_mut().data =
                    RecordData::of(&json!({ "missing": true })).unwrap();
                let rejection = staged_record
                    .try_map_data(|dataset, data| {
                        datasets.check_hook_record(dataset, data, "normalize", &work)
                    })
                    .unwrap_err();
                checked.record_rejection(rejection);
            }
            "items" if staged_record.record().data.raw().get() == r#"{"sku":"HOOK-REJECT"}"# => {
                let record = staged_record.into_record();
                checked.record_rejection(crate::Rejection::from_hook(
                    record.dataset,
                    record.data,
                    "blocked".to_owned(),
                    "filter".to_owned(),
                ));
            }
            "notes" => {
                staged_record.record_mut().data =
                    RecordData::of(&json!({ "body": "after" })).unwrap();
                kept.push(staged_record);
            }
            _ => kept.push(staged_record),
        }
    }
    checked.restore_staged(kept);

    let at = point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap();
    let provenance = provenance();
    let masks = Masks::new();
    super::commit(
        &connection,
        super::Committing {
            request_id: "9",
            url: "https://shop.test/",
            at: &at,
            provenance: &provenance,
            masks: &masks,
            work: &work,
            index: false,
        },
        &checked,
    )
    .unwrap();

    let committed: Vec<(String, String, Option<String>)> = connection
        .prepare(
            "SELECT dataset, data, schema_hash FROM records
             WHERE work_item = '9' ORDER BY rowid",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let schema_hash = |name: &str| -> Option<String> {
        connection
            .query_row(
                "SELECT schema_hash FROM datasets WHERE name = ?1",
                [name],
                |row| row.get(0),
            )
            .unwrap()
    };
    let books_hash = schema_hash("books");
    let items_hash = schema_hash("items");
    assert_ne!(books_hash, items_hash);
    assert_eq!(
        committed,
        vec![
            (
                "books".to_owned(),
                r#"{"title":"Dune Messiah"}"#.to_owned(),
                books_hash,
            ),
            (
                "items".to_owned(),
                r#"{"sku":"KEEP"}"#.to_owned(),
                items_hash,
            ),
            ("notes".to_owned(), r#"{"body":"after"}"#.to_owned(), None),
        ]
    );
    assert_eq!(work.read(Row::RecordDeepCopies), 0);
}

#[test]
fn empty_and_round_trip_staging_work_identically() {
    use goodfetch_counted_work::{CountedWork, Row};
    use goodfetch_engine::mask::Masks;
    use goodfetch_protocol::foxhound::dataset::{DatasetDeclaration, RecordData};
    use serde_json::json;

    let env = TestEnv::new();
    let connection = run_file(&env.home().join("run"));
    let datasets = crate::Datasets::declare(&[
        DatasetDeclaration {
            name: "books".to_owned(),
            schema: Some(json!({ "type": "object", "required": ["title"] })),
            key: Vec::new(),
        },
        DatasetDeclaration {
            name: "notes".to_owned(),
            schema: None,
            key: Vec::new(),
        },
    ])
    .unwrap();
    datasets.record(&connection).unwrap();

    // Empty round-trip.
    let mut empty = crate::Checked::default();
    let taken_empty = empty.take_staged();
    assert!(taken_empty.is_empty());
    assert_eq!(taken_empty.len(), 0);
    assert_eq!(taken_empty.into_iter().count(), 0);
    empty.restore_staged(super::StagedRecords::default());
    assert_eq!(empty, crate::Checked::default());
    assert_eq!(empty.records(), []);

    // Non-empty round-trip across distinct schema/no-schema Datasets.
    let work = CountedWork::default();
    let mut checked = datasets
        .check_pushed(
            "books",
            vec![RecordData::of(&json!({ "title": "Dune" })).unwrap()],
            &work,
        )
        .unwrap();
    checked.append(
        datasets
            .check_pushed(
                "notes",
                vec![RecordData::of(&json!({ "body": "memo" })).unwrap()],
                &work,
            )
            .unwrap(),
    );
    let original = checked.clone();

    let staged = checked.take_staged();
    assert!(!staged.is_empty());
    assert_eq!(staged.len(), 2);
    assert_eq!(checked.records(), []);

    let mut kept = super::StagedRecords::with_capacity(staged.len());
    for staged_record in staged {
        kept.push(staged_record);
    }
    checked.restore_staged(kept);
    assert_eq!(checked, original);

    let at = point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap();
    let provenance = provenance();
    let masks = Masks::new();
    super::commit(
        &connection,
        super::Committing {
            request_id: "9",
            url: "https://shop.test/",
            at: &at,
            provenance: &provenance,
            masks: &masks,
            work: &work,
            index: false,
        },
        &checked,
    )
    .unwrap();

    let committed: Vec<(String, String, Option<String>)> = connection
        .prepare(
            "SELECT dataset, data, schema_hash FROM records
             WHERE work_item = '9' ORDER BY rowid",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let books_hash: Option<String> = connection
        .query_row(
            "SELECT schema_hash FROM datasets WHERE name = 'books'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        committed,
        vec![
            (
                "books".to_owned(),
                r#"{"title":"Dune"}"#.to_owned(),
                books_hash,
            ),
            ("notes".to_owned(), r#"{"body":"memo"}"#.to_owned(), None),
        ]
    );
    assert_eq!(work.read(Row::RecordDeepCopies), 0);
}
