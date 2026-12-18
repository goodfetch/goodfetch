//! Bounded offline CSV and TSV parser (spec #4755, #4857; ADR 0119).
//!
//! Decodes input strictly via [`crate::bounded_io::decode_text_bytes_for`],
//! validates RFC 4180 quote framing in a single `O(N)` pass so malformed quotes
//! fail closed as data-level errors, parses rows with the workspace `csv`
//! crate, enforces row/column/cell/byte limits through [`ExpansionBudget`], and
//! assigns strictly monotonic `source_order` + 1-based `occurrence_index` so
//! adjacent identical rows never collapse.

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_protocol::page::Table;
use serde_json::Value;

use crate::bounded_io::{
    ExpansionBudget, checked_capacity, decode_text_bytes_for, limit_exceeded_error,
    unreadable_document_error,
};
use crate::convert_error::ConvertError;
use crate::feeds::render::{render_csv_markdown, render_csv_text};
use crate::feeds::{
    CSV_CONTENT_TYPE, CsvHeaderMode, CsvOptions, FeedDocument, FeedEncoding, FeedKind,
    FeedRowRecord, TSV_CONTENT_TYPE,
};

/// Maximum columns allowed in a single CSV/TSV row.
const MAX_CSV_COLUMNS: usize = 4_096;
/// Maximum total cells allowed across a single CSV/TSV document.
const MAX_CSV_CELLS: usize = 1_000_000;
/// Maximum initial row vector preallocation from untrusted input size.
const MAX_INITIAL_ROW_PREALLOC: usize = 1_024;

pub(super) fn parse_csv_bytes(
    bytes: &[u8],
    options: &CsvOptions<'_>,
    budget: &mut ExpansionBudget,
) -> Result<FeedDocument, ConvertError> {
    let (kind, content_type) = if options.delimiter == b'\t' {
        (FeedKind::Tsv, TSV_CONTENT_TYPE)
    } else {
        (FeedKind::Csv, CSV_CONTENT_TYPE)
    };

    let decoded = decode_text_bytes_for(
        bytes,
        content_type,
        options.forced_encoding,
        options.declared_charset,
    )?;
    let encoding = FeedEncoding::from_decoded(&decoded);

    if !decoded.text.is_empty() {
        budget.reserve_bytes(decoded.text.len())?;
    }

    if decoded.text.is_empty() {
        return Ok(empty_csv_document(kind, content_type, encoding));
    }

    if options.quoting {
        validate_csv_quotes(decoded.text.as_bytes(), options.delimiter)?;
    }

    let raw_rows = read_delimited_rows(&decoded.text, options, budget)?;
    if raw_rows.is_empty() {
        return Ok(empty_csv_document(kind, content_type, encoding));
    }

    let CsvTableParts {
        columns,
        records,
        body_rows,
    } = build_csv_records(&raw_rows, options.header_mode, budget)?;

    let include_header_row = options.header_mode == CsvHeaderMode::FirstRow;
    let header_rows = if include_header_row && !columns.is_empty() {
        vec![columns.clone()]
    } else {
        Vec::new()
    };

    let markdown = render_csv_markdown(&columns, &body_rows, budget)?;
    let text = render_csv_text(&columns, include_header_row, &body_rows, budget)?;

    let tables = if header_rows.is_empty() && body_rows.is_empty() {
        Vec::new()
    } else {
        vec![Table {
            caption: None,
            header_rows,
            body_rows,
        }]
    };

    Ok(FeedDocument {
        kind,
        content_type: content_type.to_owned(),
        title: None,
        description: None,
        lang: None,
        columns,
        records,
        text,
        markdown,
        tables,
        encoding,
        omissions: Vec::new(),
    })
}

fn empty_csv_document(kind: FeedKind, content_type: &str, encoding: FeedEncoding) -> FeedDocument {
    FeedDocument {
        kind,
        content_type: content_type.to_owned(),
        title: None,
        description: None,
        lang: None,
        columns: Vec::new(),
        records: Vec::new(),
        text: String::new(),
        markdown: String::new(),
        tables: Vec::new(),
        encoding,
        omissions: Vec::new(),
    }
}

struct CsvTableParts {
    columns: Vec<String>,
    records: Vec<FeedRowRecord>,
    body_rows: Vec<Vec<String>>,
}

fn build_csv_records(
    raw_rows: &[Vec<String>],
    header_mode: CsvHeaderMode,
    budget: &mut ExpansionBudget,
) -> Result<CsvTableParts, ConvertError> {
    let (mut columns, mut used_names, data_start) = match header_mode {
        CsvHeaderMode::FirstRow => {
            let (cols, used) = normalize_headers(&raw_rows[0]);
            (cols, used, 1)
        }
        CsvHeaderMode::Positional => (Vec::new(), BTreeSet::new(), 0),
    };

    let data_row_count = raw_rows.len().saturating_sub(data_start);
    let max_width = raw_rows.iter().map(Vec::len).max().unwrap_or(0);
    if data_row_count
        .checked_mul(max_width)
        .is_none_or(|cells| cells > MAX_CSV_CELLS)
    {
        return Err(limit_exceeded_error(format!(
            "CSV materialized cell count ({data_row_count} rows x {max_width} columns) exceeded limit ({MAX_CSV_CELLS})"
        )));
    }

    ensure_columns_for_width(&mut columns, &mut used_names, max_width)?;

    let col_width = columns.len();
    let column_key_bytes: usize = columns.iter().fold(0, |acc, col| {
        acc.saturating_add(col.len().saturating_add(1))
    });
    if column_key_bytes > 0 {
        budget.reserve_bytes(column_key_bytes)?;
    }

    let mut records =
        Vec::with_capacity(checked_capacity(data_row_count, MAX_INITIAL_ROW_PREALLOC));
    let mut body_rows =
        Vec::with_capacity(checked_capacity(data_row_count, MAX_INITIAL_ROW_PREALLOC));

    for (offset, row) in raw_rows[data_start..].iter().enumerate() {
        let present_cell_bytes: usize = row
            .iter()
            .fold(0, |acc, cell| acc.saturating_add(cell.len()));
        let padded_cells = col_width.saturating_sub(row.len());
        let raw_text_len = present_cell_bytes.saturating_add(row.len().saturating_sub(1));
        let row_bytes = column_key_bytes
            .saturating_add(present_cell_bytes)
            .saturating_add(padded_cells)
            .saturating_add(raw_text_len);
        if row_bytes > 0 {
            budget.reserve_bytes(row_bytes)?;
        }

        let mut fields = BTreeMap::new();
        for (col_idx, col_name) in columns.iter().enumerate() {
            let value = match row.get(col_idx) {
                Some(cell) => Value::String(cell.clone()),
                None => Value::Null,
            };
            fields.insert(col_name.clone(), value);
        }

        let source_order = u64::try_from(offset).unwrap_or(u64::MAX);
        let occurrence_index = source_order.saturating_add(1);
        let raw_text = row.join("\t");

        records.push(FeedRowRecord {
            occurrence_index,
            source_order,
            node_path: None,
            fields,
            raw_text,
        });

        let mut body_row = Vec::with_capacity(checked_capacity(col_width, MAX_CSV_COLUMNS));
        body_row.extend(row.iter().cloned());
        if body_row.len() < col_width {
            body_row.resize_with(col_width, String::new);
        }
        body_rows.push(body_row);
    }

    Ok(CsvTableParts {
        columns,
        records,
        body_rows,
    })
}

/// Strict `O(N)` RFC 4180 quote framing validator with guaranteed forward
/// cursor progress. Rejects unclosed quoted fields, stray unescaped quotes
/// inside unquoted fields, and trailing characters after a closing quote.
fn validate_csv_quotes(bytes: &[u8], delimiter: u8) -> Result<(), ConvertError> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        FieldStart,
        InUnquoted,
        InQuoted,
    }

    let mut state = State::FieldStart;
    let mut line: usize = 1;
    let mut i: usize = 0;

    while i < bytes.len() {
        let byte = bytes[i];
        match state {
            State::FieldStart => {
                if byte == b'"' {
                    state = State::InQuoted;
                    i += 1;
                } else if byte == delimiter {
                    i += 1;
                } else if is_line_break(byte) {
                    i = advance_line_break(bytes, i, &mut line);
                } else {
                    state = State::InUnquoted;
                    i += 1;
                }
            }
            State::InUnquoted => {
                if byte == b'"' {
                    return Err(unreadable_document_error(format!(
                        "malformed CSV: unexpected quote inside unquoted field at line {line}"
                    )));
                }
                if byte == delimiter {
                    state = State::FieldStart;
                    i += 1;
                } else if is_line_break(byte) {
                    state = State::FieldStart;
                    i = advance_line_break(bytes, i, &mut line);
                } else {
                    i += 1;
                }
            }
            State::InQuoted => {
                if byte == b'"' {
                    let (next_i, still_quoted) =
                        step_closing_quote(bytes, i, delimiter, &mut line)?;
                    i = next_i;
                    if !still_quoted {
                        state = State::FieldStart;
                    }
                } else if is_line_break(byte) {
                    i = advance_line_break(bytes, i, &mut line);
                } else {
                    i += 1;
                }
            }
        }
    }

    if state == State::InQuoted {
        return Err(unreadable_document_error(format!(
            "malformed CSV: unclosed quoted field reaching end of input (line {line})"
        )));
    }
    Ok(())
}

const fn is_line_break(byte: u8) -> bool {
    matches!(byte, b'\r' | b'\n')
}

fn advance_line_break(bytes: &[u8], i: usize, line: &mut usize) -> usize {
    *line += 1;
    if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
        i + 2
    } else {
        i + 1
    }
}

fn step_closing_quote(
    bytes: &[u8],
    i: usize,
    delimiter: u8,
    line: &mut usize,
) -> Result<(usize, bool), ConvertError> {
    match bytes.get(i + 1).copied() {
        Some(b'"') => Ok((i + 2, true)),
        None => Ok((i + 1, false)),
        Some(next) if next == delimiter => Ok((i + 2, false)),
        Some(next) if is_line_break(next) => Ok((advance_line_break(bytes, i + 1, line), false)),
        Some(_) => Err(unreadable_document_error(format!(
            "malformed CSV: unexpected character after closing quote at line {line}"
        ))),
    }
}

fn read_delimited_rows(
    text: &str,
    options: &CsvOptions<'_>,
    budget: &mut ExpansionBudget,
) -> Result<Vec<Vec<String>>, ConvertError> {
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(options.delimiter)
        .has_headers(false)
        .quoting(options.quoting)
        .flexible(!options.strict_columns)
        .from_reader(text.as_bytes());

    let max_cell_bytes = budget.limits().max_member_bytes;
    let mut rows = Vec::new();
    let mut total_cells: usize = 0;
    let mut record = csv::StringRecord::new();

    loop {
        let has_row = reader
            .read_record(&mut record)
            .map_err(|err| unreadable_document_error(format!("malformed delimited feed: {err}")))?;
        if !has_row {
            break;
        }

        budget.reserve_entry()?;

        let field_count = record.len();
        if field_count > MAX_CSV_COLUMNS {
            return Err(limit_exceeded_error(format!(
                "CSV row column count ({field_count}) exceeded limit ({MAX_CSV_COLUMNS})"
            )));
        }
        total_cells = total_cells.saturating_add(field_count);
        if total_cells > MAX_CSV_CELLS {
            return Err(limit_exceeded_error(format!(
                "CSV total cell count ({total_cells}) exceeded limit ({MAX_CSV_CELLS})"
            )));
        }

        let mut cells = Vec::with_capacity(checked_capacity(field_count, MAX_CSV_COLUMNS));
        for field in &record {
            if field.len() > max_cell_bytes {
                return Err(limit_exceeded_error(format!(
                    "CSV cell byte length ({}) exceeded per-member limit ({max_cell_bytes} bytes)",
                    field.len()
                )));
            }
            budget.reserve_bytes(field.len().saturating_add(1))?;
            cells.push(field.to_owned());
        }
        rows.push(cells);
    }

    Ok(rows)
}

fn normalize_headers(raw_headers: &[String]) -> (Vec<String>, BTreeSet<String>) {
    let mut normalized = Vec::with_capacity(checked_capacity(raw_headers.len(), MAX_CSV_COLUMNS));
    let mut used = BTreeSet::new();

    for (idx, raw) in raw_headers.iter().enumerate() {
        let trimmed = raw.trim();
        let base = if trimmed.is_empty() {
            format!("col_{}", idx + 1)
        } else {
            trimmed.to_owned()
        };
        let unique = make_unique_column_name(&base, &mut used);
        normalized.push(unique);
    }

    (normalized, used)
}

fn ensure_columns_for_width(
    columns: &mut Vec<String>,
    used: &mut BTreeSet<String>,
    width: usize,
) -> Result<(), ConvertError> {
    if width > MAX_CSV_COLUMNS {
        return Err(limit_exceeded_error(format!(
            "CSV row column count ({width}) exceeded limit ({MAX_CSV_COLUMNS})"
        )));
    }
    while columns.len() < width {
        let base = format!("col_{}", columns.len() + 1);
        let unique = make_unique_column_name(&base, used);
        columns.push(unique);
    }
    Ok(())
}

fn make_unique_column_name(base: &str, used: &mut BTreeSet<String>) -> String {
    if used.insert(base.to_owned()) {
        return base.to_owned();
    }
    let mut suffix: usize = 2;
    loop {
        let candidate = format!("{base}_{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix = suffix.saturating_add(1);
    }
}
