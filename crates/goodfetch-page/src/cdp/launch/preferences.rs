//! The preferences a Run's browser starts on (ADR 0119): a PDF is
//! downloaded, never shown in the browser's viewer, so a navigation to one
//! is a download, and Chromium's speculative network prediction is disabled
//! (`net.network_prediction_options = 2`, `NETWORK_PREDICTION_NEVER`) so
//! `LoadingPredictor` / `PreconnectManager` never open speculative TCP
//! connections ahead of CDP `Fetch.requestPaused` interception. They are set
//! in the profile's `Preferences` file, keeping every other preference it
//! already holds; a file that is no JSON object, which Chromium itself would
//! discard, starts again.

use serde_json::{Map, Value};

/// Chromium's `prefetch::NetworkPredictionOptions::kDisabled`
/// (`NETWORK_PREDICTION_NEVER`).
const NETWORK_PREDICTION_NEVER: u64 = 2;

/// The `Preferences` file a launch writes, from the one the profile holds,
/// if any.
pub(super) fn starting_preferences(existing: Option<&str>) -> String {
    let mut preferences = existing
        .and_then(|text| serde_json::from_str::<Map<String, Value>>(text).ok())
        .unwrap_or_default();
    let plugins = preferences.entry("plugins").or_insert(Value::Null);
    if !plugins.is_object() {
        *plugins = Value::Object(Map::new());
    }
    plugins["always_open_pdf_externally"] = Value::Bool(true);
    let net = preferences.entry("net").or_insert(Value::Null);
    if !net.is_object() {
        *net = Value::Object(Map::new());
    }
    net["network_prediction_options"] = Value::from(NETWORK_PREDICTION_NEVER);
    Value::Object(preferences).to_string()
}

#[cfg(test)]
mod tests;
