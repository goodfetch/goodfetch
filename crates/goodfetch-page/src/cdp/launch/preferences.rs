//! The preferences a Run's browser starts on (ADR 0119): a PDF is
//! downloaded, never shown in the browser's viewer, so a navigation to one
//! is a download, Chromium's speculative network prediction is disabled
//! (`net.network_prediction_options = 2`, `NETWORK_PREDICTION_NEVER`) so
//! `LoadingPredictor` / `PreconnectManager` never open speculative TCP
//! connections ahead of CDP `Fetch.requestPaused` interception, and
//! Chromium's alternate error pages / captive-portal probes are disabled
//! (`alternate_error_pages.enabled = false`) so `CaptivePortalService` never
//! probes `connectivitycheck.gstatic.com/generate_204` outside CDP
//! interception (#304). They are set in the profile's `Preferences` file,
//! keeping every other preference it already holds; a file that is no JSON
//! object, which Chromium itself would discard, starts again.

use serde_json::{Map, Value};

/// Chromium's `prefetch::NetworkPredictionOptions::kDisabled`
/// (`NETWORK_PREDICTION_NEVER`).
const NETWORK_PREDICTION_NEVER: u64 = 2;

/// Ensures `preferences[key]` is a JSON object, replacing missing or
/// non-object values with an empty object.
fn ensure_object<'a>(preferences: &'a mut Map<String, Value>, key: &str) -> &'a mut Value {
    let entry = preferences.entry(key).or_insert(Value::Null);
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    entry
}

/// The `Preferences` file a launch writes, from the one the profile holds,
/// if any.
pub(super) fn starting_preferences(existing: Option<&str>) -> String {
    let mut preferences = existing
        .and_then(|text| serde_json::from_str::<Map<String, Value>>(text).ok())
        .unwrap_or_default();
    ensure_object(&mut preferences, "plugins")["always_open_pdf_externally"] = Value::Bool(true);
    ensure_object(&mut preferences, "net")["network_prediction_options"] =
        Value::from(NETWORK_PREDICTION_NEVER);
    ensure_object(&mut preferences, "alternate_error_pages")["enabled"] = Value::Bool(false);
    Value::Object(preferences).to_string()
}

#[cfg(test)]
mod tests;
