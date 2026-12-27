//! A drained lane resumes at its first missing place under all ended statuses.

use super::scheduled_visits;
use crate::queue_position::QueuePosition;
use crate::revisit::{DUE_WINDOW_LIMIT, RevisitRow, refill_window, upsert};

#[test]
fn a_refill_merges_ended_statuses_and_resumes_at_the_first_excluded_place() {
    let connection = scheduled_visits();
    connection
        .execute_batch(
            "ALTER TABLE work_items ADD COLUMN domain_key TEXT NOT NULL DEFAULT 'news.test';
             UPDATE work_items SET domain_key='other.test' WHERE id='5';",
        )
        .unwrap();
    connection
        .execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 10 UNION ALL SELECT i+1 FROM n WHERE i < 145)
             INSERT INTO work_items (id, position, label, priority, forefront, status)
               SELECT 'article-' || i, i, 'page', i % 2, CASE WHEN i > 140 THEN i END,
                      CASE i % 3 WHEN 0 THEN 'failed' WHEN 1 THEN 'succeeded' ELSE 'unchanged' END
               FROM n;",
        )
        .unwrap();
    for index in 10..=145 {
        upsert(
            &connection,
            &RevisitRow {
                work_item: format!("article-{index}"),
                domain_key: "news.test".into(),
                next_visit_at: Some(if index == 139 { 9000 } else { 1900 }),
                ..RevisitRow::default()
            },
        )
        .unwrap();
    }

    let from = QueuePosition {
        priority: 1,
        order: 143,
        forefront: true,
        source: false,
    };
    let mut ids = Vec::new();
    let mut cursor = Some(from);
    while let Some(excluded) = cursor {
        let window = refill_window(&connection, "news.test", excluded, 5000).unwrap();
        assert!(window.entries.len() <= DUE_WINDOW_LIMIT);
        ids.extend(window.entries.into_iter().map(|entry| entry.work_item));
        assert!(ids.len() < 150, "a refill repeated a position");
        cursor = window.next;
    }
    let expected = ["article-143", "article-142", "article-141", "1", "3"]
        .map(str::to_owned)
        .into_iter()
        .chain((11..139).step_by(2).map(|id| format!("article-{id}")))
        .chain((10..=140).step_by(2).map(|id| format!("article-{id}")))
        .collect::<Vec<_>>();
    assert_eq!(ids, expected);
}
