//! Bounded Markdown and plain-text rendering for parsed CSV/TSV and XML feeds.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::Value;

use crate::bounded_io::ExpansionBudget;
use crate::convert_error::ConvertError;
use crate::feeds::{FeedRowRecord, MAX_XML_DEPTH};

/// Maximum recursion depth when formatting nested JSON values inside XML
/// Markdown rendering, aligned with [`MAX_XML_DEPTH`].
const MAX_RENDER_DEPTH: usize = MAX_XML_DEPTH;

/// Renders a CSV/TSV table as a valid GFM Markdown pipe table, escaping pipes
/// and embedded newlines (`<br>`) while charging every output byte to `budget`.
pub(super) fn render_csv_markdown(
    columns: &[String],
    rows: &[Vec<String>],
    budget: &mut ExpansionBudget,
) -> Result<String, ConvertError> {
    if columns.is_empty() && rows.is_empty() {
        return Ok(String::new());
    }

    let col_count = columns
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if col_count == 0 {
        return Ok(String::new());
    }

    let mut out = String::new();
    let mut line = String::new();

    // Header row
    line.push('|');
    for idx in 0..col_count {
        let header = columns.get(idx).map_or("", String::as_str);
        line.push(' ');
        push_md_table_cell(&mut line, header);
        line.push_str(" |");
    }
    line.push('\n');
    append_charged(&mut out, &line, budget)?;

    // Separator row
    line.clear();
    line.push('|');
    for _ in 0..col_count {
        line.push_str(" --- |");
    }
    line.push('\n');
    append_charged(&mut out, &line, budget)?;

    // Body rows
    for row in rows {
        line.clear();
        line.push('|');
        for idx in 0..col_count {
            let cell = row.get(idx).map_or("", String::as_str);
            line.push(' ');
            push_md_table_cell(&mut line, cell);
            line.push_str(" |");
        }
        line.push('\n');
        append_charged(&mut out, &line, budget)?;
    }

    Ok(out)
}

/// Renders CSV/TSV header and data rows as readable plain text, charging
/// output bytes to `budget`.
pub(super) fn render_csv_text(
    columns: &[String],
    include_header_line: bool,
    rows: &[Vec<String>],
    budget: &mut ExpansionBudget,
) -> Result<String, ConvertError> {
    if columns.is_empty() && rows.is_empty() {
        return Ok(String::new());
    }

    let mut out = String::new();
    let mut line = String::new();
    let mut wrote_any = false;

    if include_header_line && !columns.is_empty() {
        for (idx, col) in columns.iter().enumerate() {
            if idx > 0 {
                line.push('\t');
            }
            line.push_str(col);
        }
        append_charged(&mut out, &line, budget)?;
        wrote_any = true;
    }

    for row in rows {
        line.clear();
        if wrote_any {
            line.push('\n');
        }
        for (idx, cell) in row.iter().enumerate() {
            if idx > 0 {
                line.push('\t');
            }
            line.push_str(cell);
        }
        append_charged(&mut out, &line, budget)?;
        wrote_any = true;
    }

    Ok(out)
}

/// Renders selected XML feed records as structured Markdown in source order,
/// charging output bytes incrementally per line to `budget`.
pub(super) fn render_xml_markdown(
    title: Option<&str>,
    records: &[FeedRowRecord],
    budget: &mut ExpansionBudget,
) -> Result<String, ConvertError> {
    let mut out = String::new();
    let mut line = String::new();
    let mut sink = MarkdownSink {
        out: &mut out,
        line: &mut line,
        budget,
    };

    if let Some(feed_title) = title
        && !feed_title.is_empty()
    {
        sink.push_line(format_args!("# {}", single_line(feed_title)))?;
    }

    for record in records {
        if !sink.out.is_empty() {
            append_charged(sink.out, "\n", sink.budget)?;
        }
        let heading = record_heading(record);
        sink.push_line(format_args!("## {}", single_line(&heading)))?;
        render_fields_markdown(&record.fields, 0, &mut sink)?;
    }

    Ok(out)
}

/// Renders selected XML feed records as plain text in source order, charging
/// output bytes to `budget`.
pub(super) fn render_xml_text(
    title: Option<&str>,
    records: &[FeedRowRecord],
    budget: &mut ExpansionBudget,
) -> Result<String, ConvertError> {
    let mut out = String::new();

    if let Some(feed_title) = title
        && !feed_title.is_empty()
    {
        append_charged(&mut out, feed_title, budget)?;
    }

    for record in records {
        if record.raw_text.is_empty() {
            continue;
        }
        if !out.is_empty() {
            append_charged(&mut out, "\n\n", budget)?;
        }
        append_charged(&mut out, &record.raw_text, budget)?;
    }

    Ok(out)
}

fn append_charged(
    out: &mut String,
    chunk: &str,
    budget: &mut ExpansionBudget,
) -> Result<(), ConvertError> {
    if !chunk.is_empty() {
        budget.reserve_bytes(chunk.len())?;
        out.push_str(chunk);
    }
    Ok(())
}

fn push_md_table_cell(out: &mut String, cell: &str) {
    let mut chars = cell.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '|' => out.push_str("\\|"),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                out.push_str("<br>");
            }
            '\n' => out.push_str("<br>"),
            other => out.push(other),
        }
    }
}

fn single_line(text: &str) -> String {
    crate::whitespace::collapsed(text)
}

fn record_heading(record: &FeedRowRecord) -> String {
    for key in ["title", "name", "loc", "id"] {
        if let Some(value) = record.fields.get(key)
            && let Some(text) = extract_scalar_text(value)
            && !text.is_empty()
        {
            return text;
        }
    }
    format!("Record {}", record.occurrence_index)
}

fn extract_scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Object(map) => map.get("#text").and_then(Value::as_str).map(str::to_owned),
        _ => None,
    }
}

struct MarkdownSink<'a> {
    out: &'a mut String,
    line: &'a mut String,
    budget: &'a mut ExpansionBudget,
}

impl MarkdownSink<'_> {
    fn push_line(&mut self, args: std::fmt::Arguments<'_>) -> Result<(), ConvertError> {
        self.line.clear();
        let _ = self.line.write_fmt(args);
        self.line.push('\n');
        append_charged(self.out, self.line, self.budget)
    }
}

fn render_fields_markdown(
    fields: &BTreeMap<String, Value>,
    indent: usize,
    sink: &mut MarkdownSink<'_>,
) -> Result<(), ConvertError> {
    if indent >= MAX_RENDER_DEPTH {
        return Ok(());
    }
    let pad = "  ".repeat(indent);
    for (key, value) in fields {
        render_kv_markdown(&pad, key, value, indent, sink)?;
    }
    Ok(())
}

fn render_kv_markdown(
    pad: &str,
    key: &str,
    value: &Value,
    indent: usize,
    sink: &mut MarkdownSink<'_>,
) -> Result<(), ConvertError> {
    match value {
        Value::Null => {}
        Value::Bool(flag) => {
            sink.push_line(format_args!("{pad}- **{key}**: {flag}"))?;
        }
        Value::Number(num) => {
            sink.push_line(format_args!("{pad}- **{key}**: {num}"))?;
        }
        Value::String(text) => {
            sink.push_line(format_args!("{pad}- **{key}**: {}", single_line(text)))?;
        }
        Value::Array(items) => {
            if items.is_empty() {
                return Ok(());
            }
            sink.push_line(format_args!("{pad}- **{key}**:"))?;
            if indent + 1 >= MAX_RENDER_DEPTH {
                return Ok(());
            }
            let item_pad = "  ".repeat(indent + 1);
            for item in items {
                match item {
                    Value::Object(map) => {
                        sink.push_line(format_args!("{item_pad}-"))?;
                        render_json_map_markdown(map, indent + 2, sink)?;
                    }
                    Value::String(s) => {
                        sink.push_line(format_args!("{item_pad}- {}", single_line(s)))?;
                    }
                    other => {
                        sink.push_line(format_args!("{item_pad}- {other}"))?;
                    }
                }
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                return Ok(());
            }
            sink.push_line(format_args!("{pad}- **{key}**:"))?;
            render_json_map_markdown(map, indent + 1, sink)?;
        }
    }
    Ok(())
}

fn render_json_map_markdown(
    map: &serde_json::Map<String, Value>,
    indent: usize,
    sink: &mut MarkdownSink<'_>,
) -> Result<(), ConvertError> {
    if indent >= MAX_RENDER_DEPTH {
        return Ok(());
    }
    let pad = "  ".repeat(indent);
    for (key, value) in map {
        render_kv_markdown(&pad, key, value, indent, sink)?;
    }
    Ok(())
}
