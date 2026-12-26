//! Boğaziçi University Mouse Dynamics Dataset CSV parser (Mendeley Data v2,
//! `DOI: 10.17632/w6cxr8yc7p.2`, `CC-BY-4.0`, 24 users; PMC8141654 Table 1;
//! #4624, #5008).
//!
//! Parses RFC-4180 7-column CSV streams (`Action Type, Timestamp, X, Y,
//! Button, State, Window Name`, headered or headerless), segments continuous
//! pointer trajectories across clicks, scrolls, idle pauses, window switches,
//! multi-user timestamp rollbacks, and button transitions, and converts UTC
//! seconds into relative milliseconds.

use super::Point;
use super::recordings::RecordingsError;

/// Number of CSV columns in PMC8141654 Table 1 Boğaziçi recordings:
/// `Action Type, Timestamp, X, Y, Button, State, Window Name`.
const BOGAZICI_COLUMNS: usize = 7;

/// Maximum idle gap (in seconds) between consecutive Boğaziçi `Move` samples
/// belonging to the same continuous trajectory segment.
const BOGAZICI_IDLE_GAP_SECS: f64 = 0.5;

/// One continuous pointer trajectory segment: pixel samples and their relative
/// millisecond timestamps.
pub(super) struct Segment {
    pub(super) points: Vec<Point>,
    pub(super) timing_ms: Vec<f64>,
}

/// Parses UTF-8 Boğaziçi CSV text (stripping any leading UTF-8 BOM) into raw
/// segmented trajectories.
pub(super) fn parse_bogazici_csv(raw: &[u8]) -> Result<Vec<Segment>, RecordingsError> {
    let text =
        std::str::from_utf8(raw).map_err(|error| RecordingsError::Format(error.to_string()))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);

    let mut reader = CsvRecords::new(text);
    let mut fields = Vec::with_capacity(BOGAZICI_COLUMNS);
    let mut builder = BogaziciBuilder::default();
    let mut first_record = true;

    while reader.next_record(&mut fields)? {
        if fields.len() != BOGAZICI_COLUMNS {
            return Err(RecordingsError::Format(format!(
                "expected {BOGAZICI_COLUMNS} Boğaziçi CSV columns, got {}",
                fields.len()
            )));
        }
        if first_record {
            first_record = false;
            let looks_numeric = parse_finite_f64(&fields[1], "timestamp").is_ok()
                && parse_finite_f64(&fields[2], "x").is_ok()
                && parse_finite_f64(&fields[3], "y").is_ok();
            if !looks_numeric {
                if is_bogazici_header(&fields) {
                    continue;
                }
                return Err(RecordingsError::Format(
                    "unrecognized Boğaziçi CSV header or non-numeric row".to_owned(),
                ));
            }
        }
        builder.push_row(&fields)?;
    }

    Ok(builder.finish())
}

/// Streaming RFC-4180 CSV record parser handling quoted fields, `""` escapes,
/// commas/newlines inside quotes, and LF/CRLF/CR line endings.
struct CsvRecords<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> CsvRecords<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            pos: 0,
        }
    }

    fn next_record(&mut self, fields: &mut Vec<String>) -> Result<bool, RecordingsError> {
        let len = self.bytes.len();
        loop {
            while self.pos < len && matches!(self.bytes[self.pos], b'\r' | b'\n') {
                self.pos += 1;
            }
            if self.pos >= len {
                return Ok(false);
            }
            fields.clear();
            let mut had_quote = false;
            let mut had_comma = false;
            loop {
                if self.pos < len && self.bytes[self.pos] == b'"' {
                    had_quote = true;
                    fields.push(self.read_quoted_field()?);
                } else {
                    fields.push(self.read_unquoted_field()?);
                }
                if self.pos >= len {
                    break;
                }
                match self.bytes[self.pos] {
                    b',' => {
                        had_comma = true;
                        self.pos += 1;
                        if fields.len() >= BOGAZICI_COLUMNS {
                            return Err(RecordingsError::Format(format!(
                                "expected {BOGAZICI_COLUMNS} Boğaziçi CSV columns, got more"
                            )));
                        }
                    }
                    b'\r' => {
                        self.pos += 1;
                        if self.pos < len && self.bytes[self.pos] == b'\n' {
                            self.pos += 1;
                        }
                        break;
                    }
                    b'\n' => {
                        self.pos += 1;
                        break;
                    }
                    _ => {
                        return Err(RecordingsError::Format(
                            "unexpected character after CSV field".to_owned(),
                        ));
                    }
                }
            }
            if fields.len() == 1 && !had_quote && !had_comma && fields[0].trim().is_empty() {
                continue;
            }
            return Ok(true);
        }
    }

    fn read_quoted_field(&mut self) -> Result<String, RecordingsError> {
        let len = self.bytes.len();
        self.pos += 1; // opening quote
        let mut value = String::new();
        let mut seg_start = self.pos;
        loop {
            if self.pos >= len {
                return Err(RecordingsError::Format(
                    "unterminated quoted CSV field".to_owned(),
                ));
            }
            if self.bytes[self.pos] == b'"' {
                value.push_str(&self.text[seg_start..self.pos]);
                self.pos += 1;
                if self.pos < len && self.bytes[self.pos] == b'"' {
                    value.push('"');
                    self.pos += 1;
                    seg_start = self.pos;
                } else {
                    if self.pos < len && !matches!(self.bytes[self.pos], b',' | b'\r' | b'\n') {
                        return Err(RecordingsError::Format(
                            "unexpected character after closing CSV quote".to_owned(),
                        ));
                    }
                    return Ok(value);
                }
            } else {
                self.pos += 1;
            }
        }
    }

    fn read_unquoted_field(&mut self) -> Result<String, RecordingsError> {
        let len = self.bytes.len();
        let start = self.pos;
        while self.pos < len && !matches!(self.bytes[self.pos], b',' | b'\r' | b'\n') {
            if self.bytes[self.pos] == b'"' {
                return Err(RecordingsError::Format(
                    "unexpected quote in unquoted CSV field".to_owned(),
                ));
            }
            self.pos += 1;
        }
        Ok(self.text[start..self.pos].to_owned())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BogaziciButton {
    None,
    Left,
    Right,
    Middle,
    Scroll,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BogaziciState {
    Move,
    Break,
}

fn normalize_header_cell(raw: &str) -> String {
    raw.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

fn is_bogazici_header(fields: &[String]) -> bool {
    let norm: Vec<String> = fields.iter().map(|s| normalize_header_cell(s)).collect();
    let col0 = norm[0].starts_with("action") || matches!(norm[0].as_str(), "type" | "event");
    let col1 = norm[1].contains("time");
    let col2 = norm[2] == "x" || norm[2].starts_with("xcoord") || norm[2].starts_with("xpos");
    let col3 = norm[3] == "y" || norm[3].starts_with("ycoord") || norm[3].starts_with("ypos");
    let col4 = norm[4].contains("button");
    let col5 = norm[5].contains("state");
    let col6 = norm[6].contains("window");
    col0 && col1 && col2 && col3 && col4 && col5 && col6
}

fn parse_finite_f64(raw: &str, name: &str) -> Result<f64, RecordingsError> {
    let value: f64 = raw
        .trim()
        .parse()
        .map_err(|_| RecordingsError::Format(format!("invalid numeric {name}: {raw:?}")))?;
    if !value.is_finite() {
        return Err(RecordingsError::Format(format!(
            "non-finite {name}: {raw:?}"
        )));
    }
    Ok(value)
}

fn parse_bogazici_button(raw: &str) -> Result<BogaziciButton, RecordingsError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "none" | "nobutton" | "no" => Ok(BogaziciButton::None),
        "left" => Ok(BogaziciButton::Left),
        "right" => Ok(BogaziciButton::Right),
        "middle" => Ok(BogaziciButton::Middle),
        "scroll" | "wheel" => Ok(BogaziciButton::Scroll),
        "x1" | "x2" | "xbutton1" | "xbutton2" => Ok(BogaziciButton::Other),
        other => Err(RecordingsError::Format(format!(
            "unknown Boğaziçi button value: {other:?}"
        ))),
    }
}

fn parse_bogazici_state(raw: &str) -> Result<BogaziciState, RecordingsError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "move" | "moved" | "mousemove" | "drag" => Ok(BogaziciState::Move),
        "press" | "pressed" | "release" | "released" | "down" | "up" | "click" | "scroll"
        | "wheel" => Ok(BogaziciState::Break),
        other => Err(RecordingsError::Format(format!(
            "unknown Boğaziçi state value: {other:?}"
        ))),
    }
}

#[derive(Default)]
struct BogaziciBuilder {
    segments: Vec<Segment>,
    points: Vec<Point>,
    timestamps_secs: Vec<f64>,
    last_window: Option<String>,
    last_button: Option<BogaziciButton>,
}

impl BogaziciBuilder {
    fn push_row(&mut self, fields: &[String]) -> Result<(), RecordingsError> {
        let action_type = fields[0].trim();
        let timestamp = parse_finite_f64(&fields[1], "timestamp")?;
        let x = parse_finite_f64(&fields[2], "x")?;
        let y = parse_finite_f64(&fields[3], "y")?;
        let button = parse_bogazici_button(&fields[4])?;
        let state = parse_bogazici_state(&fields[5])?;
        let window = fields[6].trim();

        if state == BogaziciState::Break
            || button == BogaziciButton::Scroll
            || action_type.eq_ignore_ascii_case("scroll")
        {
            self.flush();
            return Ok(());
        }

        let should_split = self.timestamps_secs.last().is_some_and(|&prev| {
            let dt = timestamp - prev;
            !dt.is_finite() || dt < 0.0 || dt > BOGAZICI_IDLE_GAP_SECS
        }) || self
            .last_window
            .as_deref()
            .is_some_and(|prev| prev != window)
            || self.last_button.is_some_and(|prev| prev != button);

        if should_split {
            self.flush();
        }

        self.points.push(Point { x, y });
        self.timestamps_secs.push(timestamp);
        if self.last_window.as_deref() != Some(window) {
            self.last_window = Some(window.to_owned());
        }
        self.last_button = Some(button);
        Ok(())
    }

    fn flush(&mut self) {
        if self.points.len() >= 2 {
            let points = std::mem::take(&mut self.points);
            let timestamps = std::mem::take(&mut self.timestamps_secs);
            let start = timestamps[0];
            let timing_ms: Vec<f64> = timestamps.iter().map(|&at| (at - start) * 1000.0).collect();
            self.segments.push(Segment { points, timing_ms });
        } else {
            self.points.clear();
            self.timestamps_secs.clear();
        }
        self.last_window = None;
        self.last_button = None;
    }

    fn finish(mut self) -> Vec<Segment> {
        self.flush();
        self.segments
    }
}
