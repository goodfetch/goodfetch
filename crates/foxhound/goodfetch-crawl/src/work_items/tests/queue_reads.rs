//! Observe the reads that actually fill a domain queue, on the Run schema.
use std::cell::RefCell;

use goodfetch_frontier::queue_position::{self, PendingBound, QueuePosition};
use goodfetch_frontier::revisit::{DUE_WINDOW_LIMIT, due_window, refill_window};
use rstest::rstest;
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use rusqlite::{Connection, StatementStatus};

use super::Subject;

#[derive(Default)]
struct Reads {
    statements: Vec<String>,
    scan_steps: i64,
    sorts: i64,
}

thread_local! {
    static READS: RefCell<Reads> = RefCell::default();
}

fn trace(event: TraceEvent<'_>) {
    // SQLite keeps these counters across uses of one cached statement.
    let (statement, sign) = match event {
        TraceEvent::Stmt(statement, _) => (statement, -1_i64),
        TraceEvent::Profile(statement, _) => (statement, 1),
        _ => return,
    };
    READS.with_borrow_mut(|reads| {
        if sign < 0 {
            reads.statements.push(statement.expanded_sql().unwrap());
        }
        reads.scan_steps += sign * i64::from(statement.get_status(StatementStatus::FullscanStep));
        reads.sorts += sign * i64::from(statement.get_status(StatementStatus::Sort));
    });
}

fn observe<T>(
    db: &Connection,
    read: impl FnOnce() -> rusqlite::Result<T>,
) -> rusqlite::Result<(T, Reads)> {
    READS.with_borrow_mut(|reads| *reads = Reads::default());
    db.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT | TraceEventCodes::SQLITE_TRACE_PROFILE,
        Some(trace),
    );
    let answer = read();
    db.trace_v2(TraceEventCodes::empty(), None);
    Ok((answer?, READS.with_borrow_mut(std::mem::take)))
}

impl Reads {
    fn plan(&self, db: &Connection) -> rusqlite::Result<String> {
        let mut steps = Vec::new();
        for sql in &self.statements {
            let mut query = db.prepare_cached(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            for step in query.query_map([], |row| row.get::<_, String>(3))? {
                steps.push(step?);
            }
        }
        Ok(steps.join("\n"))
    }
}

fn scheduled() -> Subject {
    let subject = Subject::open();
    subject.write(|db| {
        db.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 196)
             INSERT INTO work_items
             (id, position, url, method, label, depth, status, attempts, retried_from,
              lease_epoch, domain_key, priority, forefront)
             SELECT i, i, 'https://news.test/' || i, 'GET', 'page', 0,
                    CASE i % 3 WHEN 0 THEN 'failed' WHEN 1 THEN 'succeeded' ELSE 'unchanged' END,
                    1, 0, 0, 'news.test', CASE WHEN i <= 130 THEN 4 ELSE 3 END,
                    CASE WHEN i <= 65 THEN i END
             FROM n;
             INSERT INTO revisits (work_item, identity, domain_key, next_visit_at, visits, changes)
             SELECT id, url, domain_key, 1000, 1, 1 FROM work_items;",
        )
    });
    subject
}

#[rstest]
#[case::forefront(65, true, -1)]
#[case::same_priority(66, false, 1)]
#[case::lower_priority(130, false, 1)]
fn a_dense_refill_seeks_past_earlier_visits_without_sorting_the_domain(
    #[case] order: i64,
    #[case] forefront: bool,
    #[case] step: i64,
) {
    let from = QueuePosition {
        priority: 4,
        order,
        forefront,
        source: false,
    };
    let (window, plan, sorts, scans) = scheduled().read(move |db| {
        let (window, reads) = observe(db, || refill_window(db, "news.test", from, 5000))?;
        Ok((window, reads.plan(db)?, reads.sorts, reads.scan_steps))
    });
    let count = i64::try_from(DUE_WINDOW_LIMIT).unwrap();
    let actual: Vec<_> = window
        .entries
        .iter()
        .map(|row| row.position.order)
        .collect();
    assert_eq!(
        actual,
        (0..count).map(|i| order + i * step).collect::<Vec<_>>()
    );
    assert_eq!(window.next.unwrap().order, order + count * step);
    assert!(
        plan.contains("USING COVERING INDEX revisits_due "),
        "{plan}"
    );
    assert!(plan.contains("USING INDEX work_items_by_domain "), "{plan}");
    assert_eq!((sorts, scans), (0, 0), "{plan}");
}

#[rstest]
#[case::one_domain(Some("news.test"), "revisits_due")]
#[case::all_domains(None, "revisits_next_due")]
fn a_date_window_reads_the_covering_index_before_looking_up_requests(
    #[case] key: Option<&'static str>,
    #[case] index: &str,
) {
    let (window, plan) = scheduled().read(move |db| {
        let (window, reads) = observe(db, || due_window(db, key, &Default::default(), 5000, 2))?;
        Ok((window, reads.plan(db)?))
    });
    assert_eq!(window.entries.len(), 2);
    assert!(
        plan.contains(&format!("USING COVERING INDEX {index} ")),
        "{plan}"
    );
    assert!(
        plan.contains("USING INDEX") && plan.contains("(id=?)"),
        "{plan}"
    );
}

#[test]
fn opening_many_domains_scans_their_source_registrations_only_once() {
    let subject = Subject::open();
    subject.write(|db| {
        db.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 192)
             INSERT INTO work_items
             (id, position, url, method, label, depth, status, attempts, retried_from,
              lease_epoch, domain_key, priority, forefront)
             SELECT i, i, 'https://news.test/' || i, 'GET', '', 0, 'pending', 0, 0, 0,
                    'site-' || ((i-1)/12), CASE WHEN i % 12 = 11 THEN -10 ELSE 0 END,
                    CASE WHEN i % 12 = 8 THEN i END
             FROM n;
             INSERT INTO sitemaps (work_item, url, seed, rules, read, nesting)
             SELECT id, url, url, '[]', 0, 0 FROM work_items WHERE position % 12 IN (2, 7, 9);
             INSERT INTO syndication_sources (work_item, url, rules, reads, failures)
             SELECT id, url, '[]', 0, 0 FROM work_items WHERE position % 12 IN (7, 11, 0);",
        )
    });
    let (items, reads) = subject.read(|db| {
        observe(db, || {
            queue_position::waiting(db, None, PendingBound::PerLane(4))
        })
    });
    let expected: Vec<_> = (0..16)
        .flat_map(|domain| [1, 2, 3, 4, 7, 8, 9, 12].map(|i| domain * 12 + i))
        .collect();
    assert_eq!(
        items.iter().map(|item| item.order).collect::<Vec<_>>(),
        expected
    );
    // Each site has 12 requests and 3 registrations of each kind.
    assert!(
        reads.scan_steps <= 16 * (12 + 3 + 3),
        "{} full-scan steps for 16 sites",
        reads.scan_steps
    );
}
