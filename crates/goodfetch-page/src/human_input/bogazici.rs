//! Boğaziçi University Mouse Dynamics Dataset CSV parser (Mendeley Data v2,
//! `DOI: 10.17632/w6cxr8yc7p.2`, `CC-BY-4.0`, 24 users; PMC8141654 Table 1;
//! #4624, #5008).
//!
//! Parses RFC-4180 7-column CSV streams (`Action Type, Timestamp, X, Y,
//! Button, State, Window Name`, headered or headerless), segments continuous
//! pointer trajectories across clicks, scrolls, idle pauses, window switches,
//! multi-user timestamp rollbacks, and button transitions, thins excessively
//! long segments to a bounded sample count, and converts UTC seconds into
//! relative milliseconds.

use std::borrow::Cow;

use super::Point;
use super::recordings::RecordingsError;

/// Number of CSV columns in PMC8141654 Table 1 Boğaziçi recordings:
/// `Action Type, Timestamp, X, Y, Button, State, Window Name`.
const BOGAZICI_COLUMNS: usize = 7;

/// Maximum idle gap (in seconds) between consecutive Boğaziçi `Move` samples
/// belonging to the same continuous trajectory segment.
const BOGAZICI_IDLE_GAP_SECS: f64 = 0.5;

/// Maximum number of samples retained per Boğaziçi trajectory segment at parse
/// time, bounding per-click reshaping work and memory under `PageHumanInput`'s
/// mutex while staying well above `EVENTS_PER_GESTURE` (100).
pub(super) const MAX_BOGAZICI_SEGMENT_SAMPLES: usize = 256;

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
    let mut builder = BogaziciBuilder::default();
    let mut first_record = true;

    while let Some(fields) = reader.next_record()? {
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

    fn next_record(&mut self) -> Result<Option<[Cow<'a, str>; BOGAZICI_COLUMNS]>, RecordingsError> {
        let len = self.bytes.len();
        loop {
            while self.pos < len && matches!(self.bytes[self.pos], b'\r' | b'\n') {
                self.pos += 1;
            }
            if self.pos >= len {
                return Ok(None);
            }
            let mut fields: [Cow<'a, str>; BOGAZICI_COLUMNS] =
                std::array::from_fn(|_| Cow::Borrowed(""));
            let mut count = 0usize;
            let mut had_quote = false;
            let mut had_comma = false;
            loop {
                if count >= BOGAZICI_COLUMNS {
                    return Err(RecordingsError::Format(format!(
                        "expected {BOGAZICI_COLUMNS} Boğaziçi CSV columns, got more"
                    )));
                }
                if self.pos < len && self.bytes[self.pos] == b'"' {
                    had_quote = true;
                    fields[count] = self.read_quoted_field()?;
                } else {
                    fields[count] = self.read_unquoted_field()?;
                }
                count += 1;
                if self.pos >= len {
                    break;
                }
                match self.bytes[self.pos] {
                    b',' => {
                        had_comma = true;
                        self.pos += 1;
                        if count >= BOGAZICI_COLUMNS {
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
            if count == 1 && !had_quote && !had_comma && fields[0].trim().is_empty() {
                continue;
            }
            if count != BOGAZICI_COLUMNS {
                return Err(RecordingsError::Format(format!(
                    "expected {BOGAZICI_COLUMNS} Boğaziçi CSV columns, got {count}"
                )));
            }
            return Ok(Some(fields));
        }
    }

    fn read_quoted_field(&mut self) -> Result<Cow<'a, str>, RecordingsError> {
        let len = self.bytes.len();
        self.pos += 1; // opening quote
        let content_start = self.pos;
        let mut owned: Option<String> = None;
        let mut seg_start = self.pos;
        loop {
            if self.pos >= len {
                return Err(RecordingsError::Format(
                    "unterminated quoted CSV field".to_owned(),
                ));
            }
            if self.bytes[self.pos] == b'"' {
                let end = self.pos;
                self.pos += 1;
                if self.pos < len && self.bytes[self.pos] == b'"' {
                    let buf = owned.get_or_insert_with(String::new);
                    buf.push_str(&self.text[seg_start..end]);
                    buf.push('"');
                    self.pos += 1;
                    seg_start = self.pos;
                } else {
                    if self.pos < len && !matches!(self.bytes[self.pos], b',' | b'\r' | b'\n') {
                        return Err(RecordingsError::Format(
                            "unexpected character after closing CSV quote".to_owned(),
                        ));
                    }
                    return Ok(match owned {
                        Some(mut buf) => {
                            buf.push_str(&self.text[seg_start..end]);
                            Cow::Owned(buf)
                        }
                        None => Cow::Borrowed(&self.text[content_start..end]),
                    });
                }
            } else {
                self.pos += 1;
            }
        }
    }

    fn read_unquoted_field(&mut self) -> Result<Cow<'a, str>, RecordingsError> {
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
        Ok(Cow::Borrowed(&self.text[start..self.pos]))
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

fn is_bogazici_header(fields: &[Cow<'_, str>; BOGAZICI_COLUMNS]) -> bool {
    let [c0, c1, c2, c3, c4, c5, c6] = fields.each_ref().map(|cell| normalize_header_cell(cell));
    let col0 = c0.starts_with("action") || matches!(c0.as_str(), "type" | "event");
    let col1 = c1.contains("time");
    let col2 = c2 == "x" || c2.starts_with("xcoord") || c2.starts_with("xpos");
    let col3 = c3 == "y" || c3.starts_with("ycoord") || c3.starts_with("ypos");
    let col4 = c4.contains("button");
    let col5 = c5.contains("state");
    let col6 = c6.contains("window");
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
    let value = raw.trim();
    if value.is_empty()
        || value.eq_ignore_ascii_case("none")
        || value.eq_ignore_ascii_case("nobutton")
        || value.eq_ignore_ascii_case("no")
    {
        Ok(BogaziciButton::None)
    } else if value.eq_ignore_ascii_case("left") {
        Ok(BogaziciButton::Left)
    } else if value.eq_ignore_ascii_case("right") {
        Ok(BogaziciButton::Right)
    } else if value.eq_ignore_ascii_case("middle") {
        Ok(BogaziciButton::Middle)
    } else if value.eq_ignore_ascii_case("scroll") || value.eq_ignore_ascii_case("wheel") {
        Ok(BogaziciButton::Scroll)
    } else if value.eq_ignore_ascii_case("x1")
        || value.eq_ignore_ascii_case("x2")
        || value.eq_ignore_ascii_case("xbutton1")
        || value.eq_ignore_ascii_case("xbutton2")
    {
        Ok(BogaziciButton::Other)
    } else {
        Err(RecordingsError::Format(format!(
            "unknown Boğaziçi button value: {value:?}"
        )))
    }
}

fn parse_bogazici_state(raw: &str) -> Result<BogaziciState, RecordingsError> {
    let value = raw.trim();
    if value.eq_ignore_ascii_case("move")
        || value.eq_ignore_ascii_case("moved")
        || value.eq_ignore_ascii_case("mousemove")
        || value.eq_ignore_ascii_case("drag")
    {
        Ok(BogaziciState::Move)
    } else if value.eq_ignore_ascii_case("press")
        || value.eq_ignore_ascii_case("pressed")
        || value.eq_ignore_ascii_case("release")
        || value.eq_ignore_ascii_case("released")
        || value.eq_ignore_ascii_case("down")
        || value.eq_ignore_ascii_case("up")
        || value.eq_ignore_ascii_case("click")
        || value.eq_ignore_ascii_case("scroll")
        || value.eq_ignore_ascii_case("wheel")
    {
        Ok(BogaziciState::Break)
    } else {
        Err(RecordingsError::Format(format!(
            "unknown Boğaziçi state value: {value:?}"
        )))
    }
}

/// Uniformly downsamples segments exceeding [`MAX_BOGAZICI_SEGMENT_SAMPLES`]
/// while preserving the exact first and last points and timestamps.
fn thin_segment(points: Vec<Point>, timestamps: Vec<f64>) -> (Vec<Point>, Vec<f64>) {
    let count = points.len();
    if count <= MAX_BOGAZICI_SEGMENT_SAMPLES {
        return (points, timestamps);
    }
    let mut kept_points = Vec::with_capacity(MAX_BOGAZICI_SEGMENT_SAMPLES);
    let mut kept_timestamps = Vec::with_capacity(MAX_BOGAZICI_SEGMENT_SAMPLES);
    let last_src = count - 1;
    let last_dst = MAX_BOGAZICI_SEGMENT_SAMPLES - 1;
    let stride_whole = last_src / last_dst;
    let stride_rem = last_src % last_dst;
    for slot in 0..MAX_BOGAZICI_SEGMENT_SAMPLES {
        let index = slot * stride_whole + (slot * stride_rem) / last_dst;
        kept_points.push(points[index]);
        kept_timestamps.push(timestamps[index]);
    }
    (kept_points, kept_timestamps)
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
    fn push_row(
        &mut self,
        fields: &[Cow<'_, str>; BOGAZICI_COLUMNS],
    ) -> Result<(), RecordingsError> {
        let [
            action_type,
            raw_ts,
            raw_x,
            raw_y,
            raw_button,
            raw_state,
            raw_window,
        ] = fields;
        let action_type = action_type.trim();
        let timestamp = parse_finite_f64(raw_ts, "timestamp")?;
        if timestamp < 0.0 {
            return Err(RecordingsError::Format(format!(
                "negative Boğaziçi timestamp: {raw_ts:?}"
            )));
        }
        let x = parse_finite_f64(raw_x, "x")?;
        let y = parse_finite_f64(raw_y, "y")?;
        let button = parse_bogazici_button(raw_button)?;

        if action_type.eq_ignore_ascii_case("scroll") || button == BogaziciButton::Scroll {
            self.flush();
            return Ok(());
        }

        let state = parse_bogazici_state(raw_state)?;
        if state == BogaziciState::Break {
            self.flush();
            return Ok(());
        }

        let window = raw_window.trim();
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
            let (points, timestamps) = thin_segment(points, timestamps);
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
