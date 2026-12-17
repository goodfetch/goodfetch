#![expect(
    clippy::disallowed_methods,
    reason = "unit tests set up in-memory SQLite run state directly"
)]

use rusqlite::Connection;

use super::{GapCheck, RecordsPage, has_unread, read_through_checked};
use crate::records::Query;
use crate::sequences;

fn run_file() -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    for statement in crate::TABLES.statements {
        connection.execute(statement, []).unwrap();
    }
    connection
}

fn insert_record(connection: &Connection, dataset: &str, wall: bool) -> u64 {
    let number = sequences::prepare_next_record(connection)
        .unwrap()
        .next(dataset)
        .unwrap();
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
        GapCheck::Always,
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
    assert_eq!(next_check, GapCheck::Always);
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
        GapCheck::Always,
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
        GapCheck::Always,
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
        GapCheck::Always,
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
        GapCheck::Always,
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
        GapCheck::FreshStart,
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
    assert_eq!(next_check, GapCheck::After(3));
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
        GapCheck::Always,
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
    assert_eq!(check_after_first, GapCheck::Always);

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
        GapCheck::Always,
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
        GapCheck::Always,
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
        GapCheck::Always,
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

#[test]
fn fresh_read_skips_preexisting_interior_holes_across_1_credit_and_page_boundaries() {
    // 1-credit pacing across {1, [2 erased], 3} must deliver [1, 3] without
    // reporting `dataset_gap`, and still catch gaps in newly committed Records.
    let conn = run_file();
    for _ in 0..3 {
        insert_record(&conn, "pages", false);
    }
    delete_record(&conn, "pages", 2);

    let mut after = 0;
    let mut gap_check = GapCheck::FreshStart;
    let mut seen = Vec::new();
    loop {
        let (page, next_after, next_gap_check) = read_through_checked(
            &conn,
            Query {
                dataset: "pages",
                after,
                through: None,
                wall: None,
            },
            1,
            gap_check,
        )
        .unwrap();
        after = next_after;
        gap_check = next_gap_check;
        match page {
            RecordsPage::Page { records, full, .. } => {
                seen.extend(records.into_iter().map(|r| r.number));
                if !full {
                    break;
                }
            }
            RecordsPage::Gap { .. } => {
                panic!("fresh read must not fail with dataset_gap on pre-existing interior hole");
            }
        }
    }
    assert_eq!(seen, vec![1, 3]);
    assert_eq!(gap_check, GapCheck::After(3));

    // A gap in newly committed Records above the fresh snapshot (4, [5 erased], 6)
    // is still detected after delivering intact Record 4.
    for _ in 0..3 {
        insert_record(&conn, "pages", false);
    }
    delete_record(&conn, "pages", 5);
    let (leading_page, after_leading, gap_after_leading) = read_through_checked(
        &conn,
        Query {
            dataset: "pages",
            after,
            through: None,
            wall: None,
        },
        10,
        gap_check,
    )
    .unwrap();
    match leading_page {
        RecordsPage::Page { records, full, .. } => {
            let numbers: Vec<u64> = records.into_iter().map(|r| r.number).collect();
            assert_eq!(numbers, vec![4]);
            assert!(full);
        }
        RecordsPage::Gap { .. } => panic!("expected intact Record 4 before new gap at 5"),
    }
    let (new_gap, _, _) = read_through_checked(
        &conn,
        Query {
            dataset: "pages",
            after: after_leading,
            through: None,
            wall: None,
        },
        10,
        gap_after_leading,
    )
    .unwrap();
    assert_eq!(
        new_gap,
        RecordsPage::Gap {
            after: 4,
            next_retained: Some(6),
        }
    );

    // Pre-existing interior hole past `PAGE = 256` (Record 258 erased out of 260)
    // must drain all 259 retained rows cleanly across 256-record chunks.
    let big = run_file();
    for _ in 0..260 {
        insert_record(&big, "bulk", false);
    }
    delete_record(&big, "bulk", 258);

    let mut big_after = 0;
    let mut big_gap = GapCheck::FreshStart;
    let mut big_seen = Vec::new();
    loop {
        let (page, next_after, next_gap) = read_through_checked(
            &big,
            Query {
                dataset: "bulk",
                after: big_after,
                through: None,
                wall: None,
            },
            crate::records::PAGE,
            big_gap,
        )
        .unwrap();
        big_after = next_after;
        big_gap = next_gap;
        match page {
            RecordsPage::Page { records, full, .. } => {
                big_seen.extend(records.into_iter().map(|r| r.number));
                if !full {
                    break;
                }
            }
            RecordsPage::Gap { .. } => {
                panic!("fresh read must not fail past PAGE boundary on pre-existing hole");
            }
        }
    }
    assert_eq!(big_seen.len(), 259);
    assert!(!big_seen.contains(&258));
    assert_eq!(big_seen.last(), Some(&260));
}

#[test]
fn non_fresh_start_from_zero_is_deterministic_across_credit_batch_sizes() {
    let conn = run_file();
    for _ in 0..3 {
        insert_record(&conn, "pages", false);
    }
    delete_record(&conn, "pages", 2);

    for most in [1_usize, 2, 10] {
        let (first, after_first, next_gap) = read_through_checked(
            &conn,
            Query {
                dataset: "pages",
                after: 0,
                through: None,
                wall: None,
            },
            most,
            GapCheck::Always,
        )
        .unwrap();
        match first {
            RecordsPage::Page { records, full, .. } => {
                let numbers: Vec<u64> = records.into_iter().map(|r| r.number).collect();
                assert_eq!(numbers, vec![1], "most={most}");
                assert!(full, "most={most}");
            }
            RecordsPage::Gap { .. } => panic!("expected intact leading Record 1 for most={most}"),
        }
        assert_eq!(after_first, 1);

        let (second, _, _) = read_through_checked(
            &conn,
            Query {
                dataset: "pages",
                after: after_first,
                through: None,
                wall: None,
            },
            most,
            next_gap,
        )
        .unwrap();
        assert_eq!(
            second,
            RecordsPage::Gap {
                after: 1,
                next_retained: Some(3),
            },
            "most={most}"
        );
    }
}

#[test]
fn wall_filtered_gap_reports_exact_anchor_and_next_retained_past_gap() {
    let conn = run_file();
    insert_record(&conn, "pages", false); // 1
    insert_record(&conn, "pages", true); // 2 (wall-excluded)
    insert_record(&conn, "pages", false); // 3 (will be erased)
    insert_record(&conn, "pages", false); // 4
    delete_record(&conn, "pages", 3);

    // Record 2 is intact (excluded by `wall: Some(false)`); Record 3 is missing.
    // Gap must anchor at 2 (`first_missing - 1`) and report `next_retained: Some(4)`.
    let (gap, next_after, _) = read_through_checked(
        &conn,
        Query {
            dataset: "pages",
            after: 1,
            through: None,
            wall: Some(false),
        },
        10,
        GapCheck::Always,
    )
    .unwrap();
    assert_eq!(
        gap,
        RecordsPage::Gap {
            after: 2,
            next_retained: Some(4),
        }
    );
    assert_eq!(next_after, 2);

    // Delete Record 4 as well (empty tail after missing Record 3):
    // `next_retained` must be `None`, never `Some(2)`.
    delete_record(&conn, "pages", 4);
    let (tail_gap, tail_after, _) = read_through_checked(
        &conn,
        Query {
            dataset: "pages",
            after: 1,
            through: None,
            wall: Some(false),
        },
        10,
        GapCheck::Always,
    )
    .unwrap();
    assert_eq!(
        tail_gap,
        RecordsPage::Gap {
            after: 2,
            next_retained: None,
        }
    );
    assert_eq!(tail_after, 2);
}

#[test]
fn has_unread_distinguishes_exhausted_bound_from_final_commit_or_gap() {
    let conn = run_file();
    insert_record(&conn, "pages", false);
    insert_record(&conn, "pages", false);
    insert_record(&conn, "pages", false);

    // All 3 committed records already read, bound is 5 -> nothing unread.
    assert!(
        !has_unread(
            &conn,
            Query {
                dataset: "pages",
                after: 3,
                through: Some(5),
                wall: None,
            },
            GapCheck::Always,
        )
        .unwrap()
    );

    // Writer commits Record 4 with wall=true while reader filters wall=false:
    // intact wall-excluded row needs no extra credit.
    insert_record(&conn, "pages", true);
    assert!(
        !has_unread(
            &conn,
            Query {
                dataset: "pages",
                after: 3,
                through: Some(5),
                wall: Some(false),
            },
            GapCheck::Always,
        )
        .unwrap()
    );

    // Unfiltered reader sees matching Record 4 -> must acquire credit to drain.
    assert!(
        has_unread(
            &conn,
            Query {
                dataset: "pages",
                after: 3,
                through: Some(5),
                wall: None,
            },
            GapCheck::Always,
        )
        .unwrap()
    );

    // Deleting Record 4 leaves a gap in (3, 4] -> wall-filtered reader must still surface it.
    delete_record(&conn, "pages", 4);
    assert!(
        has_unread(
            &conn,
            Query {
                dataset: "pages",
                after: 3,
                through: Some(5),
                wall: Some(false),
            },
            GapCheck::Always,
        )
        .unwrap()
    );
}

#[test]
fn legacy_db_without_dataset_sequences_honors_sink_acknowledgements_for_gaps() {
    let conn = run_file();
    conn.execute("DROP TABLE dataset_sequences", []).unwrap();
    conn.execute(
        "INSERT INTO sink_acknowledgements (dataset, sink, acknowledged_number) VALUES ('pages', 's1', 3)",
        [],
    )
    .unwrap();

    assert_eq!(sequences::last_record_number(&conn, "pages").unwrap(), 3);
    assert_eq!(
        sequences::prepare_next_record(&conn)
            .unwrap()
            .next("pages")
            .unwrap(),
        4
    );

    let (page, _, _) = read_through_checked(
        &conn,
        Query {
            dataset: "pages",
            after: 1,
            through: None,
            wall: None,
        },
        10,
        GapCheck::Always,
    )
    .unwrap();
    assert_eq!(
        page,
        RecordsPage::Gap {
            after: 1,
            next_retained: None,
        }
    );
}
