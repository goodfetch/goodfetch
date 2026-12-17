//! `dataset.page` (spec #593, story 205; ADR 0031): one page of a
//! Dataset's committed Records, paged by key, with filtering (the `wall`
//! marker of ADR 0052 included), sorting and column selection done here in
//! the engine, so a Client reads one page whatever the Dataset's size. Read
//! from the crawl's committed state through the engine's Run reader, never
//! its writer. Every page reads the Records numbered through the `through`
//! its first page answered, and goes on after the previous page's last
//! Record by its sort key, which never changes once committed, so Records
//! committed meanwhile never make a page repeat or skip one.

use std::fmt::Write as _;

use goodfetch_engine::run::{run_error, through_owner};
use goodfetch_engine::runs::RunError;
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_protocol::foxhound::dataset::DatasetRecord;
use goodfetch_protocol::foxhound::dataset_view::{
    DATASET_PAGE, DATASET_PAGE_DEFAULT, DATASET_PAGE_MOST, DATASET_POSITION_EXPIRED, DatasetPage,
    DatasetPageParams, DatasetPositionExpiredDetails, FieldCondition, RecordFilter, RecordSort,
    SortDirection, WallFilter,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, OptionalExtension as _};
use serde_json::Value;

use crate::open::open_dataset;
use crate::records::{RECORD_COLUMNS, dataset_record, last_number, wall_condition};

/// The handler of `dataset.page`.
pub(crate) fn handler() -> Handler {
    Handler::new(&DATASET_PAGE, page)
}

async fn page(params: DatasetPageParams, context: CallContext) -> Result<DatasetPage, CallError> {
    context.check_authority()?;
    if let Some(answer) = through_owner(&context, &DATASET_PAGE, &params.run_id, &params).await? {
        return Ok(answer);
    }
    let limit = params.limit.unwrap_or(DATASET_PAGE_DEFAULT);
    if !(1..=DATASET_PAGE_MOST).contains(&limit) {
        return Err(refused(format!(
            "`limit` is {limit}: a page holds from 1 to {DATASET_PAGE_MOST} Records"
        )));
    }
    let filter = params.filter.unwrap_or_default();
    let named = filter
        .fields
        .iter()
        .map(|condition| condition.field.as_str())
        .chain(params.sort.iter().map(|sort| sort.field.as_str()));
    for field in named {
        if field_path(field).is_none() {
            return Err(refused(format!(
                "the field `{field}` holds `\"`, which a filter or a sort cannot name"
            )));
        }
    }
    let failed = |error: RunError| run_error(error, &context);
    let mut reader = open_dataset(&context, params.run_id.clone(), &params.dataset).await?;
    context.check_authority()?;
    let dataset_name = params.dataset.clone();
    let (dataset, after, through, sort) =
        (params.dataset, params.after, params.through, params.sort);
    let (through, page_read) = reader
        .read(move |connection| {
            let transaction = connection.unchecked_transaction()?;
            let through = match through {
                Some(through) => through,
                None => last_number(&transaction, &dataset)?,
            };
            let paging = Paging {
                dataset: &dataset,
                after,
                through,
                filter: &filter,
                sort: sort.as_ref(),
                limit,
            };
            let result = read_page(&transaction, paging)?;
            transaction.finish()?;
            Ok((through, result))
        })
        .await
        .map_err(failed)?;
    let (mut records, has_more) = match page_read {
        PageRead::Page { records, has_more } => (records, has_more),
        PageRead::PositionExpired { after } => {
            return Err(position_expired(&dataset_name, after));
        }
    };
    if let Some(columns) = &params.columns {
        for record in &mut records {
            keep_columns(record, columns);
        }
    }
    let next = records
        .last()
        .filter(|_| has_more)
        .map(|record| record.number);
    Ok(DatasetPage {
        records,
        through,
        next,
    })
}

/// `invalid_params`, saying why.
fn refused(message: String) -> CallError {
    CallError::protocol(ProtocolFailure::InvalidParams, message)
}

/// `dataset_position_expired`, naming the Dataset and expired `after` anchor.
fn position_expired(dataset: &str, after: u64) -> CallError {
    CallError::new(
        &DATASET_POSITION_EXPIRED,
        format!(
            "the page position after Record {after} of Dataset `{dataset}` is no longer present in this view: start a fresh first page without `after`"
        ),
        &DatasetPositionExpiredDetails {
            dataset: dataset.to_owned(),
            after,
            fix: Some(
                "Call `dataset.page` without `after` to start a fresh first page.".to_owned(),
            ),
        },
    )
}

/// Keeps only `columns` of `record`'s value, when it is a JSON object, and
/// scopes `record`'s field-level Provenance to those same columns so a
/// projection never discloses unselected fields (ADR 0123, #4898).
fn keep_columns(record: &mut DatasetRecord, columns: &[String]) {
    if let Value::Object(fields) = &mut record.value {
        fields.retain(|field, _| columns.iter().any(|column| column == field));
    }
    record.provenance.scope_fields(columns);
}

/// One page of a Dataset's committed Records: those numbered through
/// `through` that meet `filter`, in the order of `sort`, after the Record
/// numbered `after` in that order.
#[derive(Clone, Copy, Debug)]
struct Paging<'a> {
    dataset: &'a str,
    after: Option<u64>,
    through: u64,
    filter: &'a RecordFilter,
    sort: Option<&'a RecordSort>,
    limit: u32,
}

/// The JSON path of the top-level field `field`, for SQLite's
/// `json_extract`; none for a name holding `"`, which no path quotes.
fn field_path(field: &str) -> Option<String> {
    (!field.contains('"')).then(|| format!("$.\"{field}\""))
}

/// The result of reading one page in a read transaction.
#[derive(Debug)]
enum PageRead {
    /// A page of matching Records and whether more follow within `through`.
    Page {
        records: Vec<DatasetRecord>,
        has_more: bool,
    },
    /// The `after` anchor required for a field-sorted page is absent from the
    /// authorized view.
    PositionExpired { after: u64 },
}

/// The page `paging` names, in its order, paired with whether at least one more
/// matching Record follows it within `through`. For a field-sorted continuation
/// (`sort.is_some()` and `after.is_some()`), the anchor's sort key is recovered
/// in the same authorized view (Dataset, `through`, Wall filter, and field
/// filters) so a missing anchor returns [`PageRead::PositionExpired`] even when
/// no later rows exist, while a present Record with a null or missing field
/// continues in the declared null-last order with `number` tie-breaker.
fn read_page(connection: &Connection, paging: Paging<'_>) -> rusqlite::Result<PageRead> {
    let number = |value: u64| Sql::Integer(i64::try_from(value).unwrap_or(i64::MAX));
    let path = |field: &str| Sql::Text(field_path(field).unwrap_or_default());
    let mut bound = vec![Sql::Text(paging.dataset.to_owned()), number(paging.through)];
    let mut view_where = String::from("dataset = ?1 AND number <= ?2");
    bound.push(match paging.filter.wall {
        Some(WallFilter::With) => Sql::Integer(1),
        Some(WallFilter::Without) => Sql::Integer(0),
        None => Sql::Null,
    });
    write!(view_where, " AND {}", wall_condition(bound.len()))
        .expect("invariant: a String takes any text");
    for condition in &paging.filter.fields {
        bound.push(path(&condition.field));
        let field = bound.len();
        match &condition.condition {
            FieldCondition::Equals { value } => {
                bound.push(Sql::Text(value.to_string()));
                let value = bound.len();
                write!(
                    view_where,
                    " AND json_extract(data, ?{field}) = json_extract(?{value}, '$')"
                )
                .expect("invariant: a String takes any text");
            }
            FieldCondition::Contains { text } => {
                bound.push(Sql::Text(text.clone()));
                let text = bound.len();
                write!(view_where, " AND json_type(data, ?{field}) = 'text' AND instr(json_extract(data, ?{field}), ?{text}) > 0").expect("invariant: a String takes any text");
            }
        }
    }
    let mut sql = format!("SELECT {RECORD_COLUMNS} FROM records WHERE {view_where}");
    let order = match paging.sort {
        None => {
            if let Some(after) = paging.after {
                bound.push(number(after));
                write!(sql, " AND number > ?{}", bound.len())
                    .expect("invariant: a String takes any text");
            }
            "number".to_owned()
        }
        Some(sort) => {
            bound.push(path(&sort.field));
            let key = format!("json_extract(data, ?{})", bound.len());
            let (beyond, direction) = match sort.direction {
                SortDirection::Ascending => (">", "ASC"),
                SortDirection::Descending => ("<", "DESC"),
            };
            if let Some(after) = paging.after {
                let mut anchor_bound = bound.clone();
                anchor_bound.push(number(after));
                let anchor_after = anchor_bound.len();
                let anchor_sql = format!(
                    "SELECT {key} FROM records WHERE {view_where} AND number = ?{anchor_after}"
                );
                let anchor_key: Option<Sql> = connection
                    .prepare_cached(&anchor_sql)?
                    .query_row(rusqlite::params_from_iter(anchor_bound), |row| row.get(0))
                    .optional()?;
                let Some(anchor_key) = anchor_key else {
                    return Ok(PageRead::PositionExpired { after });
                };
                bound.push(number(after));
                let after_idx = bound.len();
                match anchor_key {
                    Sql::Null => {
                        write!(sql, " AND ({key} IS NULL AND number > ?{after_idx})")
                            .expect("invariant: a String takes any text");
                    }
                    value => {
                        bound.push(value);
                        let anchor_val = bound.len();
                        write!(
                            sql,
                            " AND ({key} IS NULL OR {key} {beyond} ?{anchor_val} OR ({key} = ?{anchor_val} AND number > ?{after_idx}))"
                        )
                        .expect("invariant: a String takes any text");
                    }
                }
            }
            format!("({key} IS NULL), {key} {direction}, number")
        }
    };
    let lookahead = i64::from(paging.limit).saturating_add(1);
    bound.push(Sql::Integer(lookahead));
    write!(sql, " ORDER BY {order} LIMIT ?{}", bound.len())
        .expect("invariant: a String takes any text");
    let mut records: Vec<DatasetRecord> = connection
        .prepare_cached(&sql)?
        .query_map(rusqlite::params_from_iter(bound), dataset_record)?
        .collect::<rusqlite::Result<_>>()?;
    let limit = usize::try_from(paging.limit).unwrap_or(usize::MAX);
    let has_more = records.len() > limit;
    if has_more {
        records.truncate(limit);
    }
    Ok(PageRead::Page { records, has_more })
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "a test's own statements, on no Shared path (ADR 0140)"
)]
mod tests {
    use goodfetch_protocol::foxhound::dataset_view::{
        FieldCondition, FieldFilter, RecordFilter, RecordSort, SortDirection, WallFilter,
    };
    use rusqlite::Connection;
    use serde_json::json;

    use super::{PageRead, Paging, read_page};

    /// A run file holding `pages`' Records 1 to 3, the second read past a
    /// paywall: no crawl marks a Wall yet (ADR 0052), so the filter is
    /// checked on the run file's rows.
    fn run_file() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        for statement in crate::TABLES.statements {
            connection.execute(statement, []).unwrap();
        }
        for (number, provenance) in [
            (1, r#"{"request_id":"1"}"#),
            (2, r#"{"request_id":"2","wall":{"kind":"paywall"}}"#),
            (3, r#"{"request_id":"3"}"#),
        ] {
            connection
                .execute(
                    "INSERT INTO records VALUES ('pages', ?1, ?1, 'https://shop.test/', '2026-01-05T09:00:00Z', '{}', NULL, ?2)",
                    (number, provenance),
                )
                .unwrap();
        }
        connection
    }

    /// The numbers of the page that `wall` filters.
    fn numbers(wall: Option<WallFilter>) -> Vec<u64> {
        let filter = RecordFilter {
            fields: Vec::new(),
            wall,
        };
        let paging = Paging {
            dataset: "pages",
            after: None,
            through: 3,
            filter: &filter,
            sort: None,
            limit: 10,
        };
        let PageRead::Page { records, .. } = read_page(&run_file(), paging).unwrap() else {
            panic!("expected page");
        };
        records.iter().map(|record| record.number).collect()
    }

    /// The `wall` filter takes only the Records whose Provenance carries
    /// the Wall marker, or only those whose does not.
    ///
    /// Covers: story:12-205
    #[test]
    fn the_wall_filter_takes_records_by_the_wall_marker_their_provenance_carries() {
        assert_eq!(
            (
                numbers(Some(WallFilter::With)),
                numbers(Some(WallFilter::Without)),
                numbers(None)
            ),
            (vec![2], vec![1, 3], vec![1, 2, 3])
        );
    }

    /// Lookahead (`limit + 1`) reports `has_more = false` when the page hits
    /// the exact end of the Dataset and `has_more = true` when another Record
    /// remains within `through`.
    ///
    /// Covers: story:12-205
    #[test]
    fn lookahead_distinguishes_exact_limit_boundary_from_more_records() {
        let conn = run_file();
        let filter = RecordFilter::default();
        let PageRead::Page {
            records: exact_records,
            has_more: exact_more,
        } = read_page(
            &conn,
            Paging {
                dataset: "pages",
                after: None,
                through: 3,
                filter: &filter,
                sort: None,
                limit: 3,
            },
        )
        .unwrap()
        else {
            panic!("expected page");
        };
        assert_eq!(exact_records.len(), 3);
        assert!(!exact_more);

        let PageRead::Page {
            records: partial_records,
            has_more: partial_more,
        } = read_page(
            &conn,
            Paging {
                dataset: "pages",
                after: None,
                through: 3,
                filter: &filter,
                sort: None,
                limit: 2,
            },
        )
        .unwrap()
        else {
            panic!("expected page");
        };
        assert_eq!(partial_records.len(), 2);
        assert!(partial_more);
    }

    fn sparse_run_file() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        for statement in crate::TABLES.statements {
            connection.execute(statement, []).unwrap();
        }
        for (number, data, provenance) in [
            (1, r#"{"rank":20}"#, r#"{"request_id":"1"}"#),
            (2, r#"{"rank":10}"#, r#"{"request_id":"2"}"#),
            (3, r#"{"rank":10}"#, r#"{"request_id":"3"}"#),
            (4, r#"{"rank":null}"#, r#"{"request_id":"4"}"#),
            (5, r#"{"other":"x"}"#, r#"{"request_id":"5"}"#),
            (6, r#"{"rank":null}"#, r#"{"request_id":"6"}"#),
            (7, r#"{"rank":5}"#, r#"{"request_id":"7"}"#),
        ] {
            connection
                .execute(
                    "INSERT INTO records VALUES ('pages', ?1, ?1, 'https://shop.test/', '2026-01-05T09:00:00Z', ?2, NULL, ?3)",
                    (number, data, provenance),
                )
                .unwrap();
        }
        connection
    }

    fn collect_sorted(
        conn: &Connection,
        direction: SortDirection,
        through: u64,
        limit: u32,
    ) -> Vec<u64> {
        let filter = RecordFilter::default();
        let sort = RecordSort {
            field: "rank".to_owned(),
            direction,
        };
        let mut after = None;
        let mut out = Vec::new();
        loop {
            let PageRead::Page { records, has_more } = read_page(
                conn,
                Paging {
                    dataset: "pages",
                    after,
                    through,
                    filter: &filter,
                    sort: Some(&sort),
                    limit,
                },
            )
            .unwrap() else {
                panic!("unexpected position expired");
            };
            let last = records.last().map(|r| r.number);
            out.extend(records.into_iter().map(|r| r.number));
            if !has_more {
                break;
            }
            after = last;
        }
        out
    }

    /// Both ascending and descending sorts page across equal keys, a present
    /// JSON null, and a missing field with the number tie-breaker, ignoring
    /// appends above `through`.
    #[test]
    fn sparse_null_and_missing_fields_page_in_both_directions_within_through() {
        let conn = sparse_run_file();
        // Record 7 (rank: 5) is above through=6 and must be ignored.
        assert_eq!(
            collect_sorted(&conn, SortDirection::Ascending, 6, 1),
            vec![2, 3, 1, 4, 5, 6]
        );
        assert_eq!(
            collect_sorted(&conn, SortDirection::Descending, 6, 1),
            vec![1, 2, 3, 4, 5, 6]
        );
    }

    /// Deleting the anchor of a field-sorted page returns `PositionExpired`
    /// both when later rows remain and when no later rows remain, while a fresh
    /// first page succeeds and number-ordered continuation still works.
    #[test]
    fn deleted_sort_anchor_reports_position_expired_even_without_later_rows() {
        let conn = sparse_run_file();
        let filter = RecordFilter::default();
        let sort = RecordSort {
            field: "rank".to_owned(),
            direction: SortDirection::Ascending,
        };
        // Delete record 2 (first in ASC order); later rows (3, 1, 4, 5, 6) remain.
        conn.execute(
            "DELETE FROM records WHERE dataset = 'pages' AND number = 2",
            [],
        )
        .unwrap();
        let expired_with_later = read_page(
            &conn,
            Paging {
                dataset: "pages",
                after: Some(2),
                through: 6,
                filter: &filter,
                sort: Some(&sort),
                limit: 2,
            },
        )
        .unwrap();
        assert!(matches!(
            expired_with_later,
            PageRead::PositionExpired { after: 2 }
        ));

        // Fresh first page succeeds without retaining the deleted key.
        let fresh = read_page(
            &conn,
            Paging {
                dataset: "pages",
                after: None,
                through: 6,
                filter: &filter,
                sort: Some(&sort),
                limit: 2,
            },
        )
        .unwrap();
        let PageRead::Page { records, has_more } = fresh else {
            panic!("fresh page should succeed");
        };
        assert_eq!(
            records.iter().map(|r| r.number).collect::<Vec<_>>(),
            vec![3, 1]
        );
        assert!(has_more);

        // Number-ordered continuation succeeds after consumed anchor 2 expires.
        let by_number = read_page(
            &conn,
            Paging {
                dataset: "pages",
                after: Some(2),
                through: 6,
                filter: &filter,
                sort: None,
                limit: 2,
            },
        )
        .unwrap();
        let PageRead::Page { records, has_more } = by_number else {
            panic!("number-ordered continuation should succeed");
        };
        assert_eq!(
            records.iter().map(|r| r.number).collect::<Vec<_>>(),
            vec![3, 4]
        );
        assert!(has_more);

        // Delete record 6 (last in ASC order, no later rows) -> still PositionExpired!
        conn.execute(
            "DELETE FROM records WHERE dataset = 'pages' AND number = 6",
            [],
        )
        .unwrap();
        let expired_no_later = read_page(
            &conn,
            Paging {
                dataset: "pages",
                after: Some(6),
                through: 6,
                filter: &filter,
                sort: Some(&sort),
                limit: 2,
            },
        )
        .unwrap();
        assert!(matches!(
            expired_no_later,
            PageRead::PositionExpired { after: 6 }
        ));
    }

    /// Anchor lookup runs in the same authorized view (field filter, wall
    /// filter, and `through`), so an anchor outside the view expires.
    #[test]
    fn anchor_outside_view_reports_position_expired() {
        let conn = run_file();
        let sort = RecordSort {
            field: "rank".to_owned(),
            direction: SortDirection::Ascending,
        };
        // Record 2 has a wall marker, so under WallFilter::Without it is not in view.
        let filter = RecordFilter {
            fields: Vec::new(),
            wall: Some(WallFilter::Without),
        };
        let expired = read_page(
            &conn,
            Paging {
                dataset: "pages",
                after: Some(2),
                through: 3,
                filter: &filter,
                sort: Some(&sort),
                limit: 5,
            },
        )
        .unwrap();
        assert!(matches!(expired, PageRead::PositionExpired { after: 2 }));

        // Anchor above `through` is not in view.
        let filter_all = RecordFilter {
            fields: vec![FieldFilter {
                field: "missing".to_owned(),
                condition: FieldCondition::Equals {
                    value: json!("nope"),
                },
            }],
            wall: None,
        };
        let expired_field = read_page(
            &conn,
            Paging {
                dataset: "pages",
                after: Some(1),
                through: 3,
                filter: &filter_all,
                sort: Some(&sort),
                limit: 5,
            },
        )
        .unwrap();
        assert!(matches!(
            expired_field,
            PageRead::PositionExpired { after: 1 }
        ));
    }
}
