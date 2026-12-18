//! A table Export's columns (pitfall D07): the union of the fields seen in
//! any of its Records, in first-seen order, and each Record's cells under
//! them. A Record's fields are taken in the order its committed JSON text
//! holds them; under [`Nested::Flatten`] an object's fields are columns of
//! their own, named by their dotted path.

use std::collections::HashMap;
use std::fmt;

use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::Value;
use serde_json::value::RawValue;

use super::EncodingError;

/// Two distinct source field paths that flatten to the same CSV column header
/// under [`Nested::Flatten`]; carries only header and path segments, never cell
/// values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CsvHeaderCollision {
    /// The flattened CSV header produced by both paths.
    pub header: String,
    /// The first source path (ordered field segments) seen for `header`.
    pub first: Vec<String>,
    /// The distinct source path (ordered field segments) that collided with `first`.
    pub second: Vec<String>,
}

impl fmt::Display for CsvHeaderCollision {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "flattened CSV header `{}` collides between source paths {:?} and {:?}",
            self.header, self.first, self.second
        )
    }
}

impl std::error::Error for CsvHeaderCollision {}

/// How a field whose value is an object is written, `export.csv.nested`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Nested {
    /// As its JSON text, in the field's column.
    Json,
    /// Each of its fields in a column of its own, named by its dotted path,
    /// at any depth; an empty object is its JSON text.
    Flatten,
}

impl Nested {
    /// The way `choice`, one of `CSV_NESTED_VALUES`, names.
    pub(crate) fn of(choice: &str) -> Option<Self> {
        match choice {
            "json" => Some(Self::Json),
            "flatten" => Some(Self::Flatten),
            _ => None,
        }
    }
}

/// One cell of a table Export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Cell {
    /// Nothing: `null`, or a field the Record lacks.
    Empty,
    /// A string's text.
    Text(String),
    /// A number as JSON writes it.
    Number(String),
    /// `true` or `false`.
    Boolean(bool),
    /// An object's or an array's JSON text.
    Json(String),
}

impl Cell {
    /// Its text in a text format: what a reader gives back.
    pub(crate) fn text(&self) -> &str {
        match self {
            Self::Empty => "",
            Self::Text(text) | Self::Number(text) | Self::Json(text) => text,
            Self::Boolean(true) => "true",
            Self::Boolean(false) => "false",
        }
    }
}

/// Whether `value` is exactly representable in IEEE 754 binary64 (`f64`)
/// without rounding: `0` or a significand of at most 53 bits once trailing
/// binary zeros are stripped.
pub(super) const fn is_exact_f64_i64(value: i64) -> bool {
    let magnitude = value.unsigned_abs();
    magnitude == 0 || (magnitude >> magnitude.trailing_zeros()) < (1_u64 << 53)
}

/// The type a typed format (Parquet, Avro, Arrow IPC) gives a column, from
/// every value seen in it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Kind {
    /// No value but `null` seen yet: a string column.
    #[default]
    Unseen,
    /// Only `true` and `false`.
    Boolean,
    /// Only signed 64-bit integers, each exactly representable as IEEE 754 `f64`.
    ExactFloatInteger,
    /// Only signed 64-bit integers, at least one not exactly representable as `f64`.
    LossyFloatInteger,
    /// Only numbers, with at least one fractional/float value and every integer
    /// exactly representable as `f64`.
    Float,
    /// Anything else (including non-`i64` integers or lossy integers mixed with
    /// floats): each cell's exact text.
    Text,
}

impl Kind {
    /// The kind of a column that held this kind's values and a value of
    /// `kind`.
    fn with(self, kind: Self) -> Self {
        match (self, kind) {
            (old, Self::Unseen) => old,
            (Self::Unseen, kind) => kind,
            (old, new) if old == new => old,
            (Self::ExactFloatInteger, Self::LossyFloatInteger)
            | (Self::LossyFloatInteger, Self::ExactFloatInteger) => Self::LossyFloatInteger,
            (Self::ExactFloatInteger, Self::Float) | (Self::Float, Self::ExactFloatInteger) => {
                Self::Float
            }
            _ => Self::Text,
        }
    }
}

/// The columns of a table Export, as its Records are seen.
#[derive(Clone, Debug)]
pub(crate) struct Columns {
    nested: Nested,
    names: Vec<String>,
    kinds: Vec<Kind>,
    index: HashMap<String, usize>,
    /// Canonical source path segments per column under [`Nested::Flatten`];
    /// empty under [`Nested::Json`] (zero allocation).
    paths: Vec<Vec<String>>,
    records: u64,
    longest: u64,
}

impl Columns {
    /// No column yet; objects written as `nested` says.
    #[must_use]
    pub(crate) fn new(nested: Nested) -> Self {
        Self {
            nested,
            names: Vec::new(),
            kinds: Vec::new(),
            index: HashMap::new(),
            paths: Vec::new(),
            records: 0,
            longest: 0,
        }
    }

    /// Adds the fields of the Record whose committed JSON text is `json`
    /// that no Record seen before had, after those.
    ///
    /// # Errors
    ///
    /// [`EncodingError::InvalidRecordJson`] when `json` is not valid JSON, or
    /// [`EncodingError::CsvHeaderCollision`] under [`Nested::Flatten`] when two
    /// distinct source paths flatten to the same column header.
    pub(crate) fn see(&mut self, json: &str) -> Result<(), EncodingError> {
        match self.nested {
            Nested::Json => {
                let mut parsed = Vec::new();
                for (name, value) in members(json)?.unwrap_or_default() {
                    let (cell, kind) = read(value)?;
                    parsed.push((name, cell, kind));
                }
                for (name, cell, kind) in parsed {
                    let column = if let Some(&column) = self.index.get(&name) {
                        column
                    } else {
                        self.measure(&name);
                        self.index.insert(name.clone(), self.names.len());
                        self.names.push(name);
                        self.kinds.push(Kind::Unseen);
                        self.names.len() - 1
                    };
                    self.measure(cell.text());
                    self.kinds[column] = self.kinds[column].with(kind);
                }
            }
            Nested::Flatten => {
                let mut leaves = Vec::new();
                let mut stack = Vec::new();
                for (name, value) in members(json)?.unwrap_or_default() {
                    stack.push(name);
                    collect_flattened(&mut stack, value, &mut leaves)?;
                    stack.pop();
                }
                let mut seen_in_record: HashMap<&str, &[String]> = HashMap::new();
                for (name, path, _) in &leaves {
                    if let Some(&column) = self.index.get(name) {
                        if self.paths[column] != *path {
                            return Err(EncodingError::CsvHeaderCollision(CsvHeaderCollision {
                                header: name.clone(),
                                first: self.paths[column].clone(),
                                second: path.clone(),
                            }));
                        }
                    } else if let Some(&prev) = seen_in_record.get(name.as_str()) {
                        if prev != path.as_slice() {
                            return Err(EncodingError::CsvHeaderCollision(CsvHeaderCollision {
                                header: name.clone(),
                                first: prev.to_vec(),
                                second: path.clone(),
                            }));
                        }
                    } else {
                        seen_in_record.insert(name.as_str(), path.as_slice());
                    }
                }
                let mut parsed = Vec::with_capacity(leaves.len());
                for (name, path, value) in leaves {
                    let (cell, kind) = read(value)?;
                    parsed.push((name, path, cell, kind));
                }
                for (name, path, cell, kind) in parsed {
                    let column = if let Some(&column) = self.index.get(&name) {
                        column
                    } else {
                        self.measure(&name);
                        self.index.insert(name.clone(), self.names.len());
                        self.names.push(name);
                        self.paths.push(path);
                        self.kinds.push(Kind::Unseen);
                        self.names.len() - 1
                    };
                    self.measure(cell.text());
                    self.kinds[column] = self.kinds[column].with(kind);
                }
            }
        }
        self.records += 1;
        Ok(())
    }

    /// Counts `text` in the longest cell's length when it is longer.
    fn measure(&mut self, text: &str) {
        // A character takes no more UTF-16 code units than UTF-8 bytes, so
        // a text of no more bytes than the longest is no longer than it.
        if u64::try_from(text.len()).unwrap_or(u64::MAX) > self.longest {
            let units = text.encode_utf16().count();
            self.longest = self.longest.max(u64::try_from(units).unwrap_or(u64::MAX));
        }
    }

    /// How many Records it saw.
    pub(crate) fn records(&self) -> u64 {
        self.records
    }

    /// The length of its longest cell, a column's name included, in UTF-16
    /// code units, as a spreadsheet counts a cell's characters.
    pub(crate) fn longest(&self) -> u64 {
        self.longest
    }

    /// Each column's name and inferred type, in first-seen order.
    pub(crate) fn schema(&self) -> impl ExactSizeIterator<Item = (&str, Kind)> + '_ {
        self.names
            .iter()
            .map(String::as_str)
            .zip(self.kinds.iter().copied())
    }

    /// The columns' names, in first-seen order.
    #[must_use]
    pub(crate) fn names(&self) -> &[String] {
        &self.names
    }

    /// The cells of the Record whose committed JSON text is `json`, one per
    /// column; a field no column names, which [`Columns::see`] never saw,
    /// is left out.
    ///
    /// # Errors
    ///
    /// [`EncodingError::InvalidRecordJson`] when `json` is not valid JSON.
    pub(crate) fn row(&self, json: &str) -> Result<Vec<Cell>, EncodingError> {
        let mut cells = vec![Cell::Empty; self.names.len()];
        for (name, value) in self.fields(json)? {
            if let Some(&column) = self.index.get(&name) {
                cells[column] = read(value)?.0;
            }
        }
        Ok(cells)
    }

    /// The fields of the Record whose committed JSON text is `json` as
    /// columns, in the order the text holds them: its own, or under
    /// [`Nested::Flatten`] each leaf of its objects by its dotted path.
    fn fields<'a>(&self, json: &'a str) -> Result<Vec<(String, &'a RawValue)>, EncodingError> {
        let mut fields = Vec::new();
        for (name, value) in members(json)?.unwrap_or_default() {
            self.field(name, value, &mut fields)?;
        }
        Ok(fields)
    }

    fn field<'a>(
        &self,
        name: String,
        value: &'a RawValue,
        fields: &mut Vec<(String, &'a RawValue)>,
    ) -> Result<(), EncodingError> {
        let object = match self.nested {
            Nested::Flatten => members(value.get())?.filter(|object| !object.is_empty()),
            Nested::Json => None,
        };
        match object {
            Some(object) => {
                for (inner, value) in object {
                    self.field(format!("{name}.{inner}"), value, fields)?;
                }
            }
            None => fields.push((name, value)),
        }
        Ok(())
    }
}

/// Collects each flattened leaf under [`Nested::Flatten`] as its dotted
/// header, its ordered path segments, and its raw JSON value.
fn collect_flattened<'a>(
    stack: &mut Vec<String>,
    value: &'a RawValue,
    leaves: &mut Vec<(String, Vec<String>, &'a RawValue)>,
) -> Result<(), EncodingError> {
    if let Some(object) = members(value.get())?.filter(|object| !object.is_empty()) {
        for (inner, child) in object {
            stack.push(inner);
            collect_flattened(stack, child, leaves)?;
            stack.pop();
        }
    } else {
        leaves.push((stack.join("."), stack.clone(), value));
    }
    Ok(())
}

/// The members of `json`, a committed Record's text or a field's within
/// it, in the order the text holds them, each with its value's text; none
/// when it is valid JSON other than an object.
fn members(json: &str) -> Result<Option<Vec<(String, &RawValue)>>, EncodingError> {
    let json = json.trim_start();
    if !json.starts_with('{') {
        serde_json::from_str::<IgnoredAny>(json).map_err(EncodingError::InvalidRecordJson)?;
        return Ok(None);
    }
    serde_json::from_str::<Members<'_>>(json)
        .map(|parsed| Some(parsed.0))
        .map_err(EncodingError::InvalidRecordJson)
}

/// A JSON object's members, in the order its text holds them.
struct Members<'a>(Vec<(String, &'a RawValue)>);

impl<'de> Deserialize<'de> for Members<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(MembersVisitor)
    }
}

struct MembersVisitor;

impl<'de> Visitor<'de> for MembersVisitor {
    type Value = Members<'de>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<Members<'de>, A::Error> {
        let mut read = Vec::with_capacity(members.size_hint().unwrap_or(0));
        while let Some(member) = members.next_entry()? {
            read.push(member);
        }
        Ok(Members(read))
    }
}

/// A field's cell, from its value's committed text, and the kind of
/// column its value alone makes: [`Kind::Unseen`] for `null`.
fn read(value: &RawValue) -> Result<(Cell, Kind), EncodingError> {
    let text = value.get().trim();
    if text.starts_with(['{', '[']) {
        return Ok((Cell::Json(text.to_owned()), Kind::Text));
    }
    let parsed = serde_json::from_str(text).map_err(EncodingError::InvalidRecordJson)?;
    Ok(match parsed {
        Value::Null => (Cell::Empty, Kind::Unseen),
        Value::String(text) => (Cell::Text(text), Kind::Text),
        Value::Bool(boolean) => (Cell::Boolean(boolean), Kind::Boolean),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                let kind = if is_exact_f64_i64(integer) {
                    Kind::ExactFloatInteger
                } else {
                    Kind::LossyFloatInteger
                };
                (Cell::Number(number.to_string()), kind)
            } else if number.is_u64() {
                (Cell::Number(number.to_string()), Kind::Text)
            } else if text != "-0" && !text.contains(['.', 'e', 'E']) {
                // Integer literal outside signed 64-bit range (e.g. below `i64::MIN`
                // or above `u64::MAX`): preserve the committed JSON digits as text
                // rather than rounding via `f64`. JSON `-0` is exact as IEEE 754 `-0.0`
                // and falls through to `Kind::Float`.
                (Cell::Number(text.to_owned()), Kind::Text)
            } else if number.is_f64() {
                (Cell::Number(number.to_string()), Kind::Float)
            } else {
                (Cell::Number(text.to_owned()), Kind::Text)
            }
        }
        Value::Array(_) | Value::Object(_) => (Cell::Json(text.to_owned()), Kind::Text),
    })
}

#[cfg(test)]
mod tests {
    use super::{Columns, Nested};

    #[test]
    fn path_tracking_is_bounded_per_column() {
        let mut json_cols = Columns::new(Nested::Json);
        let mut flat_cols = Columns::new(Nested::Flatten);
        for i in 0..100 {
            let rec = format!(r#"{{"a.b":{i},"nested":{{"k":{i}}}}}"#);
            json_cols.see(&rec).expect("json see");
            flat_cols.see(&rec).expect("flatten see");
        }
        assert_eq!(json_cols.paths.len(), 0);
        assert_eq!(flat_cols.paths.len(), flat_cols.names().len());
        assert_eq!(flat_cols.names(), &["a.b", "nested.k"]);
    }
}
