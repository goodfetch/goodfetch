//! The write modes of ADR 0026 on the SQLite Sink, keyed on the Sink's own
//! key or each Dataset's (ADR 0103): what the destination holds once two
//! Runs delivered the same product.

use std::path::Path;

use goodfetch_dataset::Datasets;
use goodfetch_protocol::foxhound::dataset::DatasetDeclaration;
use goodfetch_protocol::foxhound::sink::WriteMode;
use goodfetch_sink::{Driver, RunCopy, Status};
use rstest::rstest;
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::run_files::{TARGET, commit_at, run_file, sink, user_columns, user_record_of};

pub(crate) mod row_store_parity;

/// The Sink's name in every test.
const SINK: &str = "warehouse";

/// When the first Run committed its Records.
const FIRST: &str = "2026-01-05T09:00:00Z";

/// When the second Run committed its Records.
const SECOND: &str = "2026-01-06T09:00:00Z";

fn destination() -> (TempDir, std::path::PathBuf) {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("destination.sqlite");
    (folder, file)
}

/// A run file declaring each of `datasets`, a name and its key, with no
/// schema.
fn declared(datasets: &[(&str, &[&str])]) -> Connection {
    let connection = run_file(&[]);
    let declarations: Vec<DatasetDeclaration> = datasets
        .iter()
        .map(|(name, key)| DatasetDeclaration {
            name: (*name).to_owned(),
            schema: None,
            key: key.iter().map(|&field| field.to_owned()).collect(),
        })
        .collect();
    Datasets::declare(&declarations)
        .unwrap()
        .record(&connection)
        .unwrap();
    connection
}

/// The copy `run_epoch` of the Run `run_id`.
fn copy_of(run_id: &str, run_epoch: u64) -> RunCopy {
    RunCopy {
        run_id: run_id.to_owned(),
        run_epoch,
    }
}

/// Delivers what `run_file` committed to `datasets` for the copy `run` of
/// a Run, under `mode` keyed on the Sink's `own` key, as the Sink's run
/// opens it; then finishes the Run when `finished`, as its end does.
fn deliver(
    destination: &Path,
    mode: WriteMode,
    own: Option<Vec<String>>,
    run: RunCopy,
    datasets: &[&str],
    run_file: &Connection,
    finished: bool,
) -> Status {
    let driver = Driver::new(
        SINK,
        sink(destination).with_mode(mode),
        run,
        datasets.iter().map(|&dataset| dataset.to_owned()).collect(),
    );
    let mut driver = if mode == WriteMode::Append {
        driver
    } else {
        driver.keyed(own)
    };
    let delivered = driver.deliver(run_file).unwrap();
    if finished && delivered == Status::Complete {
        return driver.finish();
    }
    delivered
}

/// The target's rows, in the order first written: each one's Run, Dataset
/// and Record.
fn held(destination: &Path) -> Vec<(String, String, Value)> {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let connection = Connection::open(destination).unwrap();
    let cols = user_columns(&connection, TARGET);
    let extra = if cols.is_empty() {
        String::new()
    } else {
        format!(
            ", {}",
            cols.iter()
                .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "the test's own SQLite read, on no Shared path (ADR 0138)"
    )]
    let mut select = connection
        .prepare(&format!(
            "SELECT _goodfetch_run_id, _goodfetch_dataset{extra} FROM \"{TARGET}\" ORDER BY rowid"
        ))
        .unwrap();
    select
        .query_map((), |row| {
            Ok((row.get(0)?, row.get(1)?, user_record_of(row, &cols, 2)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// The target's versions under `history`: each one's Record, key and
/// valid-from and valid-to times, in the order first written.
fn versions(destination: &Path) -> Vec<(Value, String, String, Option<String>)> {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let connection = Connection::open(destination).unwrap();
    let cols = user_columns(&connection, TARGET);
    let extra = if cols.is_empty() {
        String::new()
    } else {
        format!(
            ", {}",
            cols.iter()
                .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "the test's own SQLite read, on no Shared path (ADR 0138)"
    )]
    let mut select = connection
        .prepare(&format!(
            "SELECT _goodfetch_key, _goodfetch_valid_from, _goodfetch_valid_to{extra}
             FROM \"{TARGET}\" ORDER BY rowid"
        ))
        .unwrap();
    select
        .query_map((), |row| {
            Ok((
                user_record_of(row, &cols, 3)?,
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// The product `a` at 1 and `b` at 2, committed by the first Run, and `a`
/// at 3 by the second, keyed on the Dataset's `sku`.
fn two_runs() -> (Connection, Connection) {
    let first = declared(&[("products", &["sku"])]);
    commit_at(
        &first,
        "products",
        1,
        &[
            json!({"sku": "a", "price": 1}),
            json!({"sku": "b", "price": 2}),
        ],
        FIRST,
    );
    let second = declared(&[("products", &["sku"])]);
    commit_at(
        &second,
        "products",
        1,
        &[json!({"sku": "a", "price": 3})],
        SECOND,
    );
    (first, second)
}

/// The same product delivered by two finished Runs: `append` adds a row,
/// `upsert` keeps one row of it, `insert_only` ignores the second,
/// `replace` leaves the second Run's Records alone and `history` adds a
/// version.
///
/// Covers: story:6-286
#[rstest]
#[case::append(WriteMode::Append, &[("run-1", 1, "a"), ("run-1", 2, "b"), ("run-2", 3, "a")])]
#[case::upsert(WriteMode::Upsert, &[("run-2", 3, "a"), ("run-1", 2, "b")])]
#[case::insert_only(WriteMode::InsertOnly, &[("run-1", 1, "a"), ("run-1", 2, "b")])]
#[case::replace(WriteMode::Replace, &[("run-2", 3, "a")])]
#[case::history(WriteMode::History, &[("run-1", 1, "a"), ("run-1", 2, "b"), ("run-2", 3, "a")])]
fn the_same_product_from_two_runs_lands_as_its_write_mode_says(
    #[case] mode: WriteMode,
    #[case] expected: &[(&str, u64, &str)],
) {
    let (_folder, file) = destination();
    let (first, second) = two_runs();

    let delivered = [
        deliver(
            &file,
            mode,
            None,
            copy_of("run-1", 1),
            &["products"],
            &first,
            true,
        ),
        deliver(
            &file,
            mode,
            None,
            copy_of("run-2", 1),
            &["products"],
            &second,
            true,
        ),
    ];

    assert_eq!(delivered, [Status::Complete, Status::Complete]);
    let expected: Vec<(String, String, Value)> = expected
        .iter()
        .map(|&(run, price, sku)| {
            (
                run.to_owned(),
                "products".to_owned(),
                json!({"sku": sku, "price": price}),
            )
        })
        .collect();
    assert_eq!(held(&file), expected);
}

/// Under `history`, the second Run's product closes the first's version
/// at its own commit time and is valid from then; the product it did not
/// collect stays current.
///
/// Covers: story:6-286
#[test]
fn history_closes_the_earlier_version_where_the_later_begins() {
    let (_folder, file) = destination();
    let (first, second) = two_runs();

    for (run, run_file) in [("run-1", &first), ("run-2", &second)] {
        let delivered = deliver(
            &file,
            WriteMode::History,
            None,
            copy_of(run, 1),
            &["products"],
            run_file,
            true,
        );
        assert_eq!(delivered, Status::Complete);
    }

    assert_eq!(
        versions(&file),
        [
            (
                json!({"sku": "a", "price": 1}),
                r#"["a"]"#.to_owned(),
                FIRST.to_owned(),
                Some(SECOND.to_owned())
            ),
            (
                json!({"sku": "b", "price": 2}),
                r#"["b"]"#.to_owned(),
                FIRST.to_owned(),
                None
            ),
            (
                json!({"sku": "a", "price": 3}),
                r#"["a"]"#.to_owned(),
                SECOND.to_owned(),
                None
            ),
        ]
    );
}

/// Under `replace`, the target keeps what it held while a Run delivers and
/// until it finishes; its finish swaps the Run's Records in, and a second
/// finish, its answer lost, changes nothing; a Run that does not finish
/// never replaces the table.
///
/// Covers: story:6-286
#[test]
fn replace_swaps_a_finished_runs_records_in_at_its_end_once() {
    let (_folder, file) = destination();
    let (first, second) = two_runs();
    let first_held = || {
        vec![
            (
                "run-1".to_owned(),
                "products".to_owned(),
                json!({"sku": "a", "price": 1}),
            ),
            (
                "run-1".to_owned(),
                "products".to_owned(),
                json!({"sku": "b", "price": 2}),
            ),
        ]
    };
    deliver(
        &file,
        WriteMode::Replace,
        None,
        copy_of("run-1", 1),
        &["products"],
        &first,
        true,
    );
    let stopped = deliver(
        &file,
        WriteMode::Replace,
        None,
        copy_of("run-3", 1),
        &["products"],
        &second,
        false,
    );

    let mut driver = Driver::new(
        SINK,
        sink(&file).with_mode(WriteMode::Replace),
        copy_of("run-2", 1),
        vec!["products".to_owned()],
    )
    .keyed(None);
    let delivered = driver.deliver(&second).unwrap();
    let before_finish = held(&file);
    let staged = driver.delivered_count();
    let finished = [driver.finish(), driver.finish()];

    assert_eq!((stopped, delivered), (Status::Complete, Status::Complete));
    assert_eq!(before_finish, first_held());
    assert_eq!(staged, 0);
    assert_eq!(finished, [Status::Complete, Status::Complete]);
    assert_eq!(driver.delivered_count(), 1);
    assert_eq!(
        held(&file),
        [(
            "run-2".to_owned(),
            "products".to_owned(),
            json!({"sku": "a", "price": 3})
        )]
    );
}

/// Covers: story:6-286
#[test]
fn replace_counts_only_the_last_record_of_each_key_in_the_swap() {
    let (_folder, file) = destination();
    let records = run_file(&[(
        "products",
        vec![
            json!({"sku": "a", "price": 1}),
            json!({"sku": "a", "price": 2}),
        ],
    )]);
    let mut driver = Driver::new(
        SINK,
        sink(&file).with_mode(WriteMode::Replace),
        copy_of("run-1", 1),
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));

    assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    assert_eq!(driver.finish(), Status::Complete);

    assert_eq!(driver.delivered_count(), 1);
    assert_eq!(
        held(&file),
        [(
            "run-1".to_owned(),
            "products".to_owned(),
            json!({"sku": "a", "price": 2})
        )]
    );
}

/// Covers: story:6-286
#[test]
fn reusing_a_destination_does_not_credit_a_previous_runs_swap() {
    let (_folder, file) = destination();
    let (first, second) = two_runs();
    let open = |destination, run| {
        Driver::new(
            SINK,
            destination,
            copy_of(run, 1),
            vec!["products".to_owned()],
        )
        .keyed(None)
    };
    let mut previous = open(sink(&file).with_mode(WriteMode::Replace), "run-1");
    assert_eq!(previous.deliver(&first).unwrap(), Status::Complete);
    assert_eq!(previous.finish(), Status::Complete);
    assert_eq!(previous.delivered_count(), 2);

    let mut current = open(previous.into_sink(), "run-2");
    let before = current.delivered_count();
    assert_eq!(current.deliver(&second).unwrap(), Status::Complete);
    let staged = current.delivered_count();
    assert_eq!(current.finish(), Status::Complete);

    assert_eq!(held(&file).len(), 1);
    assert_eq!((before, staged, current.delivered_count()), (0, 0, 1));
}

/// Covers: story:6-286, story:6-292
#[test]
fn only_the_driver_that_commits_a_replacement_counts_the_staged_records() {
    let (_folder, file) = destination();
    let (records, _) = two_runs();
    let open = || {
        Driver::new(
            SINK,
            sink(&file).with_mode(WriteMode::Replace),
            copy_of("run-1", 1),
            vec!["products".to_owned()],
        )
        .keyed(None)
    };
    let mut first = open();
    assert_eq!(first.deliver(&records).unwrap(), Status::Complete);
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let destination = Connection::open(&file).unwrap();
    destination
        .execute_batch(
            "CREATE TRIGGER refuse_swap BEFORE INSERT ON _goodfetch_swaps
             BEGIN SELECT RAISE(ABORT, 'refuse after insertion'); END;",
        )
        .unwrap();

    assert!(matches!(first.finish(), Status::Failed(_)));
    assert_eq!(held(&file), Vec::new());
    let rolled_back = first.delivered_count();
    drop(first);
    destination
        .execute_batch("DROP TRIGGER refuse_swap")
        .unwrap();
    let mut resumed = open();
    assert_eq!(resumed.deliver(&records).unwrap(), Status::Complete);
    assert_eq!(resumed.finish(), Status::Complete);
    let mut replay = open();
    assert_eq!(replay.deliver(&records).unwrap(), Status::Complete);
    assert_eq!(replay.finish(), Status::Complete);

    assert_eq!(held(&file).len(), 2);
    assert_eq!(rolled_back, 0);
    assert_eq!(resumed.delivered_count(), 2);
    assert_eq!(replay.delivered_count(), 0);
}

/// Covers: story:6-286
#[test]
fn an_empty_replacement_fences_the_earlier_copy_without_counting_its_staged_records() {
    let (_folder, file) = destination();
    let (first, second) = two_runs();
    let empty = declared(&[("products", &["sku"])]);
    let open = |run| {
        Driver::new(
            SINK,
            sink(&file).with_mode(WriteMode::Replace),
            run,
            vec!["products".to_owned()],
        )
        .keyed(None)
    };
    let mut previous = open(copy_of("run-1", 1));
    assert_eq!(previous.deliver(&first).unwrap(), Status::Complete);
    assert_eq!(previous.finish(), Status::Complete);
    let mut stale = open(copy_of("run-2", 1));
    assert_eq!(stale.deliver(&second).unwrap(), Status::Complete);
    assert_eq!(held(&file).len(), 2);

    let mut current = open(copy_of("run-2", 2));
    assert_eq!(current.deliver(&empty).unwrap(), Status::Complete);
    assert_eq!(current.finish(), Status::Complete);
    let refused = stale.finish();

    assert_eq!(refused, Status::Superseded { run_epoch: 2 });
    assert_eq!(stale.delivered_count(), 0);
    assert_eq!(current.delivered_count(), 0);
    assert_eq!(held(&file), Vec::new());
}

/// A Sink fed two Datasets keyed differently keeps each Record of each
/// under its own Dataset's key: two reviews of one product stay two rows;
/// the Sink's own key, when it names one, keys both.
///
/// Covers: story:6-286
#[rstest]
#[case::each_datasets_key(None, &[("products", 3, "x"), ("reviews", 5, "x"), ("reviews", 2, "y")])]
#[case::the_sinks_own_key(Some(vec!["sku".to_owned()]), &[("products", 3, "x"), ("reviews", 5, "x")])]
fn each_dataset_is_keyed_on_its_own_key_unless_the_sink_names_one(
    #[case] own: Option<Vec<String>>,
    #[case] expected: &[(&str, u64, &str)],
) {
    let (_folder, file) = destination();
    let keys: &[(&str, &[&str])] = &[("products", &["sku"]), ("reviews", &["author", "sku"])];
    let first = declared(keys);
    commit_at(
        &first,
        "products",
        1,
        &[json!({"sku": "a", "author": "x", "price": 1})],
        FIRST,
    );
    commit_at(
        &first,
        "reviews",
        1,
        &[
            json!({"sku": "a", "author": "x", "price": 1}),
            json!({"sku": "a", "author": "y", "price": 2}),
        ],
        FIRST,
    );
    let second = declared(keys);
    commit_at(
        &second,
        "products",
        1,
        &[json!({"sku": "a", "author": "x", "price": 3})],
        SECOND,
    );
    commit_at(
        &second,
        "reviews",
        1,
        &[json!({"sku": "a", "author": "x", "price": 5})],
        SECOND,
    );

    for (run, run_file) in [("run-1", &first), ("run-2", &second)] {
        let delivered = deliver(
            &file,
            WriteMode::Upsert,
            own.clone(),
            copy_of(run, 1),
            &["products", "reviews"],
            run_file,
            true,
        );
        assert_eq!(delivered, Status::Complete);
    }

    let mut held: Vec<(String, u64, String)> = held(&file)
        .into_iter()
        .map(|(_, dataset, record)| {
            (
                dataset,
                record["price"].as_u64().unwrap(),
                record["author"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    held.sort_by(|left, right| (&left.0, &left.2).cmp(&(&right.0, &right.2)));
    let expected: Vec<(String, u64, String)> = expected
        .iter()
        .map(|&(dataset, price, author)| (dataset.to_owned(), price, author.to_owned()))
        .collect();
    assert_eq!(held, expected);
}

/// A Record of a Dataset with no schema that lacks a field of its key
/// joins the keyed Sink's dead letters while every keyed Record in the
/// batch is delivered (ADR 0103).
///
/// Covers: story:6-286, story:6-289
#[test]
fn a_record_without_its_key_joins_dead_letters() {
    let (_folder, file) = destination();
    let run_file = declared(&[("products", &["sku"])]);
    commit_at(
        &run_file,
        "products",
        1,
        &[
            json!({"sku": "a", "price": 1}),
            json!({"price": 2}),
            json!({"sku": "b", "price": 3}),
        ],
        FIRST,
    );

    let mut driver = Driver::new(
        SINK,
        sink(&file).with_mode(WriteMode::Upsert),
        copy_of("run-1", 1),
        vec!["products".to_owned()],
    )
    .keyed(None);
    let delivered = driver.deliver(&run_file).unwrap();

    assert_eq!(delivered, Status::CompleteWithRejections);
    let dead = driver.drain_side_effects().dead_letters;
    assert_eq!(dead.len(), 1);
    assert_eq!(dead[0].number, 2);
    assert!(dead[0].reason.contains("sku"));
    assert_eq!(
        held(&file),
        vec![
            (
                "run-1".to_owned(),
                "products".to_owned(),
                json!({"sku": "a", "price": 1})
            ),
            (
                "run-1".to_owned(),
                "products".to_owned(),
                json!({"sku": "b", "price": 3})
            ),
        ]
    );
}

/// Under `history`, a copy of a Run that takes over from an older copy
/// removes the versions the older one wrote, and the version one of them
/// closed is current again.
///
/// Covers: story:6-286
#[test]
fn a_takeover_under_history_reopens_what_the_older_copy_closed() {
    let (_folder, file) = destination();
    let earlier = declared(&[("products", &["sku"])]);
    commit_at(
        &earlier,
        "products",
        1,
        &[json!({"sku": "a", "price": 0})],
        FIRST,
    );
    deliver(
        &file,
        WriteMode::History,
        None,
        copy_of("run-0", 1),
        &["products"],
        &earlier,
        true,
    );
    let older = declared(&[("products", &["sku"])]);
    commit_at(
        &older,
        "products",
        1,
        &[json!({"sku": "a", "price": 1})],
        SECOND,
    );
    deliver(
        &file,
        WriteMode::History,
        None,
        copy_of("run-1", 1),
        &["products"],
        &older,
        false,
    );
    // The later copy's run file lost the older's Record of `a`, as a power
    // cut before its commit loses it.
    let later = declared(&[("products", &["sku"])]);
    commit_at(
        &later,
        "products",
        1,
        &[json!({"sku": "b", "price": 2})],
        SECOND,
    );

    let delivered = deliver(
        &file,
        WriteMode::History,
        None,
        copy_of("run-1", 2),
        &["products"],
        &later,
        true,
    );

    assert_eq!(delivered, Status::Complete);
    assert_eq!(
        versions(&file),
        [
            (
                json!({"sku": "a", "price": 0}),
                r#"["a"]"#.to_owned(),
                FIRST.to_owned(),
                None
            ),
            (
                json!({"sku": "b", "price": 2}),
                r#"["b"]"#.to_owned(),
                SECOND.to_owned(),
                None
            ),
        ]
    );
}
