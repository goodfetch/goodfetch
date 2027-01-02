//! Decoding of stored work items shared by leasing and Partition handoff.

use goodfetch_protocol::foxhound::frontier::HttpMethod;
use rusqlite::{Error, Row, types::Type};
use serde::de::DeserializeOwned;

fn invalid_text(column: usize, error: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::FromSqlConversionFailure(column, Type::Text, Box::new(error))
}

pub(crate) fn http_method(row: &Row<'_>, column: usize) -> rusqlite::Result<HttpMethod> {
    HttpMethod::parse(&row.get::<_, String>(column)?).map_err(|error| invalid_text(column, error))
}

pub(crate) fn json<T: DeserializeOwned>(column: usize, text: &str) -> rusqlite::Result<T> {
    serde_json::from_str(text).map_err(|error| invalid_text(column, error))
}

pub(crate) fn optional_json<T: DeserializeOwned + Default>(
    row: &Row<'_>,
    column: usize,
) -> rusqlite::Result<T> {
    match row.get::<_, Option<String>>(column)? {
        Some(text) => json(column, &text),
        None => Ok(T::default()),
    }
}
