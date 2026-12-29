//! MySQL and MariaDB SQL statement builders, schema introspection/evolution
//! DDL, `history` version close/reopen queries, and row writes for
//! [`super::MySqlDialect`] (ADRs 0026 and 0103).

use std::collections::HashMap;
use std::fmt::Write as _;

use goodfetch_protocol::foxhound::sink::WriteMode;
use mysql_async::Value as MySqlValue;
use mysql_async::prelude::Queryable as _;

use super::MySqlError;
use crate::contract::RunCopy;
use crate::row_store::{PlannedRow, conflict_key_digest};
use crate::schema::{ColumnType, ColumnValue, SchemaChange};

pub(super) fn quote_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

pub(super) fn mysql_type(ty: ColumnType) -> &'static str {
    match ty {
        ColumnType::Bool => "TINYINT(1)",
        ColumnType::Integer => "BIGINT",
        ColumnType::Float => "DOUBLE",
        ColumnType::Text | ColumnType::Json => "LONGTEXT",
    }
}

pub(super) fn from_mysql_type(ty: &str) -> ColumnType {
    match ty.to_ascii_lowercase().as_str() {
        "tinyint" | "bit" => ColumnType::Bool,
        "bigint" | "int" | "integer" | "smallint" | "mediumint" => ColumnType::Integer,
        "double" | "float" | "decimal" => ColumnType::Float,
        "json" => ColumnType::Json,
        _ => ColumnType::Text,
    }
}

pub(super) async fn list_mysql_columns(
    conn: &mut mysql_async::Conn,
    table: &str,
) -> Result<Vec<(String, ColumnType)>, MySqlError> {
    let rows: Vec<(String, String)> = conn
        .exec(
            "SELECT COLUMN_NAME, DATA_TYPE FROM INFORMATION_SCHEMA.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
            (table,),
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|(name, ty)| (name, from_mysql_type(&ty)))
        .collect())
}

pub(super) async fn sync_mysql_target_columns(
    conn: &mut mysql_async::Conn,
    staging: &str,
    target: &str,
    target_q: &str,
) -> Result<String, MySqlError> {
    let staging_cols = list_mysql_columns(conn, staging).await?;
    let target_cols: HashMap<String, ColumnType> = list_mysql_columns(conn, target)
        .await?
        .into_iter()
        .collect();

    let mut col_names = Vec::with_capacity(staging_cols.len());
    for (name, stage_ty) in &staging_cols {
        if !name.starts_with("_goodfetch_") {
            match target_cols.get(name).copied() {
                None => {
                    add_mysql_column_if_missing(conn, target_q, name, mysql_type(*stage_ty))
                        .await?;
                }
                Some(existing_ty) if existing_ty != *stage_ty => {
                    let col_q = quote_ident(name);
                    let sql_ty = mysql_type(*stage_ty);
                    conn.query_drop(format!(
                        "ALTER TABLE {target_q} MODIFY COLUMN {col_q} {sql_ty}"
                    ))
                    .await?;
                }
                Some(_) => {}
            }
        }
        col_names.push(quote_ident(name));
    }
    Ok(col_names.join(", "))
}

pub(super) fn mysql_table_index_clause(mode: WriteMode, keyed: bool) -> &'static str {
    if !keyed {
        return "";
    }
    match mode {
        WriteMode::Upsert | WriteMode::InsertOnly | WriteMode::Replace => {
            ", UNIQUE KEY `uq_gf_key` (`_goodfetch_key_hash`)"
        }
        WriteMode::History => {
            ", INDEX `idx_gf_history` (`_goodfetch_key_hash`, `_goodfetch_valid_to`)"
        }
        WriteMode::Append => "",
    }
}

pub(super) async fn create_mysql_table(
    conn: &mut mysql_async::Conn,
    table: &str,
    mode: WriteMode,
    keyed: bool,
) -> Result<(), MySqlError> {
    let table_q = quote_ident(table);
    let index_clause = mysql_table_index_clause(mode, keyed);
    conn.query_drop(format!(
        "CREATE TABLE IF NOT EXISTS {table_q} (
            `_goodfetch_delivery_id` VARCHAR(512) PRIMARY KEY,
            `_goodfetch_dataset` LONGTEXT NOT NULL,
            `_goodfetch_record_number` BIGINT NOT NULL,
            `_goodfetch_run_id` VARCHAR(255) NOT NULL,
            `_goodfetch_run_epoch` BIGINT NOT NULL,
            `_goodfetch_committed_at` VARCHAR(64) NOT NULL,
            `_goodfetch_meta` LONGTEXT,
            `_goodfetch_key` LONGTEXT,
            `_goodfetch_deleted` TINYINT(1) NOT NULL DEFAULT 0,
            `_goodfetch_valid_from` VARCHAR(64),
            `_goodfetch_valid_to` VARCHAR(64),
            `_goodfetch_key_hash` BINARY(32){index_clause}
        ) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin"
    ))
    .await?;
    Ok(())
}

/// Closes pre-existing open `history` versions for each `(key_text, valid_to)`
/// in `history_closes`, combining indexed `_goodfetch_key_hash` lookup with
/// exact `_goodfetch_dataset` and `_goodfetch_key` equality.
pub(super) async fn close_mysql_history_keys(
    tx: &mut mysql_async::Transaction<'_>,
    table_q: &str,
    run_id: &str,
    dataset: &str,
    history_closes: &[(String, &str)],
) -> Result<(), MySqlError> {
    let close_sql = format!(
        "UPDATE {table_q} SET `_goodfetch_valid_to` = ?
         WHERE `_goodfetch_key_hash` = ?
           AND `_goodfetch_dataset` = ?
           AND `_goodfetch_key` = ?
           AND `_goodfetch_valid_to` IS NULL"
    );
    for (key_text, first_committed_at) in history_closes {
        let key_hash = conflict_key_digest(WriteMode::History, run_id, dataset, key_text);
        tx.exec_drop(
            &close_sql,
            (*first_committed_at, key_hash.as_slice(), dataset, key_text),
        )
        .await?;
    }
    Ok(())
}

/// For each `(dataset, key)` whose stale-epoch rows were deleted on takeover,
/// reopens its single latest remaining version in portable order only when no
/// open version (`_goodfetch_valid_to IS NULL`) remains.
pub(super) async fn reopen_mysql_history_keys(
    tx: &mut mysql_async::Transaction<'_>,
    write_q: &str,
    affected_keys: &[(String, String)],
) -> Result<(), MySqlError> {
    let open_sql = format!(
        "SELECT 1 FROM {write_q}
         WHERE `_goodfetch_key_hash` = ?
           AND `_goodfetch_dataset` = ?
           AND `_goodfetch_key` = ?
           AND `_goodfetch_valid_to` IS NULL
         LIMIT 1"
    );
    let latest_sql = format!(
        "SELECT `_goodfetch_delivery_id` FROM {write_q}
         WHERE `_goodfetch_key_hash` = ?
           AND `_goodfetch_dataset` = ?
           AND `_goodfetch_key` = ?
         ORDER BY `_goodfetch_valid_to` DESC,
                  `_goodfetch_valid_from` DESC,
                  `_goodfetch_record_number` DESC,
                  `_goodfetch_delivery_id` DESC
         LIMIT 1"
    );
    let reopen_sql = format!(
        "UPDATE {write_q}
         SET `_goodfetch_valid_to` = NULL
         WHERE `_goodfetch_delivery_id` = ?"
    );
    for (dataset, key) in affected_keys {
        let key_hash = conflict_key_digest(WriteMode::History, "", dataset, key);
        let open_exists: Option<i64> = tx
            .exec_first(&open_sql, (key_hash.as_slice(), dataset, key))
            .await?;
        if open_exists.is_some() {
            continue;
        }
        let winner: Option<String> = tx
            .exec_first(&latest_sql, (key_hash.as_slice(), dataset, key))
            .await?;
        if let Some(delivery_id) = winner {
            tx.exec_drop(&reopen_sql, (delivery_id,)).await?;
        }
    }
    Ok(())
}

pub(super) async fn add_mysql_column_if_missing(
    conn: &mut mysql_async::Conn,
    table_q: &str,
    name: &str,
    ty: &str,
) -> Result<(), MySqlError> {
    let col_q = quote_ident(name);
    match conn
        .query_drop(format!("ALTER TABLE {table_q} ADD COLUMN {col_q} {ty}"))
        .await
    {
        Ok(()) => Ok(()),
        // 1060 = ER_DUP_FIELDNAME (portable across Oracle MySQL 8.0/8.4 and MariaDB).
        Err(mysql_async::Error::Server(ref s)) if s.code == 1060 => Ok(()),
        Err(err) => Err(MySqlError::Db(err)),
    }
}

pub(super) async fn apply_mysql_changes(
    conn: &mut mysql_async::Conn,
    table: &str,
    changes: &[SchemaChange],
) -> Result<(), MySqlError> {
    let table_q = quote_ident(table);
    for change in changes {
        match change {
            SchemaChange::AddedColumn { name, column_type }
            | SchemaChange::AddedVariantColumn {
                name, column_type, ..
            } => {
                add_mysql_column_if_missing(conn, &table_q, name, mysql_type(*column_type)).await?;
            }
            SchemaChange::WidenedColumn { name, to, .. } => {
                let col_q = quote_ident(name);
                let ty = mysql_type(*to);
                conn.query_drop(format!("ALTER TABLE {table_q} MODIFY COLUMN {col_q} {ty}"))
                    .await?;
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "widened DOUBLE column receives integer value as f64"
)]
fn to_mysql_value(val: Option<&ColumnValue>, target_ty: ColumnType) -> MySqlValue {
    match (val, target_ty) {
        (None | Some(ColumnValue::Null), _) => MySqlValue::NULL,
        (Some(ColumnValue::Bool(b)), ColumnType::Text | ColumnType::Json) => {
            MySqlValue::from(b.to_string())
        }
        (Some(ColumnValue::Bool(b)), _) => MySqlValue::from(i8::from(*b)),
        (Some(ColumnValue::Integer(i)), ColumnType::Float) => MySqlValue::from(*i as f64),
        (Some(ColumnValue::Integer(i)), ColumnType::Text | ColumnType::Json) => {
            MySqlValue::from(i.to_string())
        }
        (Some(ColumnValue::Integer(i)), _) => MySqlValue::from(*i),
        (Some(ColumnValue::Float(f)), ColumnType::Text | ColumnType::Json) => {
            MySqlValue::from(f.to_string())
        }
        (Some(ColumnValue::Float(f)), _) => MySqlValue::from(*f),
        (Some(ColumnValue::Text(s) | ColumnValue::Json(s)), _) => MySqlValue::from(s.as_str()),
    }
}

pub(super) fn build_mysql_insert_sql(
    table_q: &str,
    mode: WriteMode,
    user_cols: &[(&str, ColumnType)],
) -> String {
    let mut cols: Vec<String> = vec![
        "`_goodfetch_delivery_id`".into(),
        "`_goodfetch_dataset`".into(),
        "`_goodfetch_record_number`".into(),
        "`_goodfetch_run_id`".into(),
        "`_goodfetch_run_epoch`".into(),
        "`_goodfetch_committed_at`".into(),
        "`_goodfetch_meta`".into(),
        "`_goodfetch_key`".into(),
        "`_goodfetch_deleted`".into(),
        "`_goodfetch_valid_from`".into(),
        "`_goodfetch_valid_to`".into(),
        "`_goodfetch_key_hash`".into(),
    ];
    for &(col, _) in user_cols {
        cols.push(quote_ident(col));
    }
    let placeholders = vec!["?"; cols.len()].join(", ");
    let mut sql = format!(
        "INSERT INTO {table_q} ({}) VALUES ({placeholders})",
        cols.join(", ")
    );
    match mode {
        WriteMode::Upsert | WriteMode::Replace => {
            let mut updates = vec![
                "`_goodfetch_delivery_id` = VALUES(`_goodfetch_delivery_id`)".to_owned(),
                "`_goodfetch_dataset` = VALUES(`_goodfetch_dataset`)".to_owned(),
                "`_goodfetch_record_number` = VALUES(`_goodfetch_record_number`)".to_owned(),
                "`_goodfetch_run_id` = VALUES(`_goodfetch_run_id`)".to_owned(),
                "`_goodfetch_run_epoch` = VALUES(`_goodfetch_run_epoch`)".to_owned(),
                "`_goodfetch_committed_at` = VALUES(`_goodfetch_committed_at`)".to_owned(),
                "`_goodfetch_meta` = VALUES(`_goodfetch_meta`)".to_owned(),
                "`_goodfetch_key` = VALUES(`_goodfetch_key`)".to_owned(),
                "`_goodfetch_deleted` = VALUES(`_goodfetch_deleted`)".to_owned(),
            ];
            for &(u, _) in user_cols {
                let q = quote_ident(u);
                updates.push(format!("{q} = VALUES({q})"));
            }
            let _ = write!(sql, " ON DUPLICATE KEY UPDATE {}", updates.join(", "));
        }
        WriteMode::InsertOnly | WriteMode::Append | WriteMode::History => {
            sql.push_str(
                " ON DUPLICATE KEY UPDATE `_goodfetch_delivery_id` = `_goodfetch_delivery_id`",
            );
        }
    }
    sql
}

pub(super) async fn insert_mysql_row(
    tx: &mut mysql_async::Transaction<'_>,
    insert_sql: &str,
    mode: WriteMode,
    run: &RunCopy,
    dataset: &str,
    planned: &PlannedRow<'_>,
    user_cols: &[(&str, ColumnType)],
) -> Result<(), MySqlError> {
    let record = planned.record;
    let key_hash = if mode == WriteMode::Append {
        MySqlValue::NULL
    } else {
        planned.key_text.as_deref().map_or(MySqlValue::NULL, |key| {
            MySqlValue::Bytes(conflict_key_digest(mode, &run.run_id, dataset, key).to_vec())
        })
    };

    let mut vals: Vec<MySqlValue> = Vec::with_capacity(12 + user_cols.len());
    vals.extend([
        MySqlValue::from(record.delivery_id.as_str()),
        MySqlValue::from(dataset),
        MySqlValue::from(i64::try_from(record.number).unwrap_or(i64::MAX)),
        MySqlValue::from(run.run_id.as_str()),
        MySqlValue::from(i64::try_from(run.run_epoch).unwrap_or(i64::MAX)),
        MySqlValue::from(record.committed_at.as_str()),
        planned
            .row
            .meta
            .as_ref()
            .map_or(MySqlValue::NULL, |m| MySqlValue::from(m.to_string())),
        planned
            .key_text
            .as_deref()
            .map_or(MySqlValue::NULL, MySqlValue::from),
        MySqlValue::from(0_i8),
        if mode == WriteMode::History {
            MySqlValue::from(record.committed_at.as_str())
        } else {
            MySqlValue::NULL
        },
        planned.valid_to.map_or(MySqlValue::NULL, MySqlValue::from),
        key_hash,
    ]);
    for &(col, col_ty) in user_cols {
        vals.push(to_mysql_value(planned.row.columns.get(col), col_ty));
    }
    tx.exec_drop(insert_sql, mysql_async::Params::Positional(vals))
        .await?;
    Ok(())
}
