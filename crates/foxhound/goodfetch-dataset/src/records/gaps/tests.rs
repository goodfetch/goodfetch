#![expect(
    clippy::disallowed_methods,
    reason = "unit tests set up in-memory SQLite run state directly"
)]

use rusqlite::Connection;

use super::{RecordsPage, read_through_checked};
use crate::records::Query;
use crate::records::sequences;

fn run_file() -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    for statement in crate::TABLES.statements {
        connection.execute(statement, []).unwrap();
    }
    connection
}

fn insert_record(connection: &Connection, dataset: &str, wall: bool) -> u64 {
    let number = sequences::next_record_number(connection, dataset).unwrap();
    let provenance = if wall {
        r#"{"request_id":"1","wall":{"kind":"paywall"}}"#
    } else {
        r#"{"request_id":"1"}"#
    };
    connection
        .execute(
            "INSERT INTO records VALUES (?1, ?2, '1', 'https://shop.test/', '2026-01-05T09:00:00Z', '{}', NULL, ?3)",
            (dataset, number, provenance),
        )
        .unwrap();
    u64::try_from(number).unwrap()
}

fn delete_record(connection: &Connection, dataset: &str, number: u64) {
    sequences::preserve_record_sequence(connection, dataset).unwrap();
    connection
        .execute(
            "DELETE FROM records WHERE dataset = ?1 AND number = ?2",
            (dataset, i64::try_from(number).unwrap()),
        )
        .unwrap();
}

#[test]
fn expiring_only_consumed_records_does_not_create_a_gap() {
    let conn = run_file();
    assert_eq!(insert_record(&conn, "pages", false), 1);
    assert_eq!(insert_record(&conn, "pages", false), 2);
    assert_eq!(insert_record(&conn, "pages", false), 3);
    delete_record(&conn, "pages", 1);

    let (page, next_after, next_check) = read_through_checked(
        &conn,
        Query {
            dataset: "pages",
            after: 1,
            through: None,
            wall: None,
        },
        10,
        true,
    )
    .unwrap();

    match page {
        RecordsPage::Page { records, full, .. } => {
            let numbers: Vec<u64> = records.into_iter().map(|r| r.number).collect();
            assert_eq!(numbers, vec![2, 3]);
            assert!(!full);
        }
        RecordsPage::Gap { .. } => panic!("unexpected gap"),
    }
    assert_eq!(next_after, 3);
    assert!(next_check);
}

#[test]
fn removing_unread_record_reports_gap_before_later_records() {
    let conn = run_file();
    insert_record(&conn, "pages", false);
    insert_record(&conn, "pages", false);
    insert_record(&conn, "pages", false);
    delete_record(&conn, "pages", 2);

    let (page, next_after, _) = read_through_checked(
        &conn,
        Query {
            dataset: "pages",
            after: 1,
            through: None,
            wall: None,
        },
        10,
        true,
    )
    .unwrap();

    assert_eq!(
        page,
        RecordsPage::Gap {
            after: 1,
            next_retained: Some(3),
        }
    );
    assert_eq!(next_after, 1);
}

#[test]
fn removing_entire_unread_tail_reports_gap_before_completion() {
    let conn = run_file();
    insert_record(&conn, "pages", false);
    insert_record(&conn, "pages", false);
    insert_record(&conn, "pages", false);
    delete_record(&conn, "pages", 2);
    delete_record(&conn, "pages", 3);

    let (page, next_after, _) = read_through_checked(
        &conn,
        Query {
            dataset: "pages",
            after: 1,
            through: None,
            wall: None,
        },
        10,
        true,
    )
    .unwrap();

    assert_eq!(
        page,
        RecordsPage::Gap {
            after: 1,
            next_retained: None,
        }
    );
    assert_eq!(next_after, 1);
}

#[test]
fn intentional_wall_exclusion_does_not_create_a_gap() {
    let conn = run_file();
    insert_record(&conn, "pages", true);
    insert_record(&conn, "pages", false);
    insert_record(&conn, "pages", true);

    let (page, next_after, _) = read_through_checked(
        &conn,
        Query {
            dataset: "pages",
            after: 1,
            through: None,
            wall: Some(true),
        },
        10,
        true,
    )
    .unwrap();

    match page {
        RecordsPage::Page { records, full, .. } => {
            let numbers: Vec<u64> = records.into_iter().map(|r| r.number).collect();
            assert_eq!(numbers, vec![3]);
            assert!(!full);
        }
        RecordsPage::Gap { .. } => panic!("unexpected gap on wall exclusion"),
    }
    assert_eq!(next_after, 3);
}

#[test]
fn bounded_range_ignores_deletions_past_through() {
    let conn = run_file();
    insert_record(&conn, "pages", false);
    insert_record(&conn, "pages", false);
    insert_record(&conn, "pages", false);
    delete_record(&conn, "pages", 3);

    let (page, next_after, _) = read_through_checked(
        &conn,
        Query {
            dataset: "pages",
            after: 1,
            through: Some(2),
            wall: None,
        },
        10,
        true,
    )
    .unwrap();

    match page {
        RecordsPage::Page {
            records,
            full,
            committed,
        } => {
            let numbers: Vec<u64> = records.into_iter().map(|r| r.number).collect();
            assert_eq!(numbers, vec![2]);
            assert!(!full);
            assert!(committed);
        }
        RecordsPage::Gap { .. } => panic!("unexpected gap outside bound"),
    }
    assert_eq!(next_after, 2);
}

#[test]
fn fresh_read_reads_currently_retained_records_and_enables_gap_check_afterward() {
    let conn = run_file();
    insert_record(&conn, "pages", false);
    insert_record(&conn, "pages", false);
    insert_record(&conn, "pages", false);
    delete_record(&conn, "pages", 1);
    delete_record(&conn, "pages", 2);

    let (page, next_after, next_check) = read_through_checked(
        &conn,
        Query {
            dataset: "pages",
            after: 0,
            through: None,
            wall: None,
        },
        10,
        false,
    )
    .unwrap();

    match page {
        RecordsPage::Page { records, full, .. } => {
            let numbers: Vec<u64> = records.into_iter().map(|r| r.number).collect();
            assert_eq!(numbers, vec![3]);
            assert!(!full);
        }
        RecordsPage::Gap { .. } => panic!("fresh read should not fail with gap"),
    }
    assert_eq!(next_after, 3);
    assert!(next_check);
}

#[test]
fn intact_leading_record_is_delivered_before_reporting_a_later_gap() {
    let conn = run_file();
    insert_record(&conn, "pages", false);
    insert_record(&conn, "pages", false);
    insert_record(&conn, "pages", false);
    insert_record(&conn, "pages", false);
    delete_record(&conn, "pages", 3);

    let (first, after_first, check_after_first) = read_through_checked(
        &conn,
        Query {
            dataset: "pages",
            after: 1,
            through: None,
            wall: None,
        },
        10,
        true,
    )
    .unwrap();
    match first {
        RecordsPage::Page {
            records,
            full,
            committed,
        } => {
            let numbers: Vec<u64> = records.into_iter().map(|r| r.number).collect();
            assert_eq!(numbers, vec![2]);
            assert!(full);
            assert!(!committed);
        }
        RecordsPage::Gap { .. } => panic!("expected intact Record 2 before gap at 3"),
    }
    assert_eq!(after_first, 2);
    assert!(check_after_first);

    let (second, after_second, _) = read_through_checked(
        &conn,
        Query {
            dataset: "pages",
            after: after_first,
            through: None,
            wall: None,
        },
        10,
        check_after_first,
    )
    .unwrap();
    assert_eq!(
        second,
        RecordsPage::Gap {
            after: 2,
            next_retained: Some(4),
        }
    );
    assert_eq!(after_second, 2);
}

#[test]
fn exact_limit_reaching_last_assigned_record_is_not_full() {
    let conn = run_file();
    assert_eq!(insert_record(&conn, "pages", false), 1);
    assert_eq!(insert_record(&conn, "pages", false), 2);
    assert_eq!(insert_record(&conn, "pages", false), 3);

    // Reading exactly all 3 committed Records with `most = 3` reaches
    // `last_assigned`, so the caller must not loop waiting for a 4th credit.
    let (page, next_after, _) = read_through_checked(
        &conn,
        Query {
            dataset: "pages",
            after: 0,
            through: None,
            wall: None,
        },
        3,
        false,
    )
    .unwrap();
    match page {
        RecordsPage::Page { records, full, .. } => {
            let numbers: Vec<u64> = records.into_iter().map(|r| r.number).collect();
            assert_eq!(numbers, vec![1, 2, 3]);
            assert!(!full);
        }
        RecordsPage::Gap { .. } => panic!("unexpected gap"),
    }
    assert_eq!(next_after, 3);

    // Bounded read hitting `through` exactly with `most = 2` is also not full.
    let (bounded, bounded_after, _) = read_through_checked(
        &conn,
        Query {
            dataset: "pages",
            after: 0,
            through: Some(2),
            wall: None,
        },
        2,
        false,
    )
    .unwrap();
    match bounded {
        RecordsPage::Page {
            records,
            full,
            committed,
        } => {
            let numbers: Vec<u64> = records.into_iter().map(|r| r.number).collect();
            assert_eq!(numbers, vec![1, 2]);
            assert!(!full);
            assert!(committed);
        }
        RecordsPage::Gap { .. } => panic!("unexpected gap"),
    }
    assert_eq!(bounded_after, 2);

    // Reading only 2 of 3 committed Records still sets `full = true`.
    let (partial, partial_after, _) = read_through_checked(
        &conn,
        Query {
            dataset: "pages",
            after: 0,
            through: None,
            wall: None,
        },
        2,
        false,
    )
    .unwrap();
    match partial {
        RecordsPage::Page { records, full, .. } => {
            let numbers: Vec<u64> = records.into_iter().map(|r| r.number).collect();
            assert_eq!(numbers, vec![1, 2]);
            assert!(full);
        }
        RecordsPage::Gap { .. } => panic!("unexpected gap"),
    }
    assert_eq!(partial_after, 2);
}
