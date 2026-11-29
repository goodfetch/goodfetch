//! Start-time validation for a crawl Run's Sinks (ADRs 0026 and 0103):
//! undeclared Datasets on Run-scoped Sinks (naming the closest declared
//! Dataset), keyed write modes without a key or naming a field not required
//! by the Dataset's schema, and webhook Sinks missing `webhook.signing_secret`.

use std::collections::BTreeSet;

use goodfetch_engine::{CallError, named};
use goodfetch_protocol::foxhound::dataset::DatasetDeclaration;
use goodfetch_protocol::foxhound::sink::{SINKS, SinkSettings, SinkType, WriteMode};
use goodfetch_protocol::settings::{SETTING_INVALID, SettingInvalidDetails, SettingsLayer};

/// Refuses a Sink set directly on the Run when it names a Dataset the crawl
/// does not declare, naming the closest declared Dataset if one is within
/// edit distance (ADR 0103).
pub(super) fn declared_datasets(
    name: &str,
    sink: &SinkSettings,
    layer: SettingsLayer,
    declared: &BTreeSet<&str>,
) -> Result<(), CallError> {
    let Some(missing) = sink
        .datasets
        .iter()
        .find(|dataset| !declared.contains(dataset.as_str()))
    else {
        return Ok(());
    };
    let closest = nearest_name(missing, declared.iter().copied());
    let key = format!("{}.{name}.datasets", SINKS.name);
    let reason = match closest {
        Some(closest) => {
            format!("names undeclared Dataset `{missing}`; did you mean `{closest}`?")
        }
        None => format!("names undeclared Dataset `{missing}`"),
    };
    let fix = match closest {
        Some(closest) => {
            format!(
                "replace `{missing}` with `{closest}`, or declare Dataset `{missing}` on the crawl"
            )
        }
        None if declared.is_empty() => format!("declare Dataset `{missing}` on the crawl"),
        None => {
            let available: Vec<&str> = declared.iter().copied().collect();
            format!(
                "name one of the crawl's declared Datasets ({}), or declare `{missing}`",
                available.join(", ")
            )
        }
    };
    Err(CallError::new(
        &SETTING_INVALID,
        format!(
            "`{}` is invalid: {reason}; {fix}.",
            named::setting_in(&key, layer)
        ),
        &SettingInvalidDetails {
            key,
            layer: Some(layer),
            reason,
            limit: None,
            fix: Some(fix),
        },
    ))
}

/// Refuses the Sink `name`, of entry `sink` set in `layer`, when its keyed
/// write mode has no key for a Dataset it receives among `declarations`,
/// or its own key names a field a schema of one of them does not require
/// (ADR 0103).
pub(super) fn keyed(
    name: &str,
    sink: &SinkSettings,
    layer: SettingsLayer,
    declarations: &[DatasetDeclaration],
) -> Result<(), CallError> {
    if sink.mode.unwrap_or_default() == WriteMode::Append {
        return Ok(());
    }
    let mut received = declarations
        .iter()
        .filter(|declaration| sink.datasets.contains(&declaration.name));
    let own = sink.key.as_deref().filter(|own| !own.is_empty());
    let refused = match own {
        None => received
            .find(|declaration| declaration.key.is_empty())
            .map(|declaration| {
                (
                    format!(
                        "its mode is keyed and it names no `key`, while the Dataset `{}` it receives declares none",
                        declaration.name
                    ),
                    format!(
                        "give the Sink a `key` of fields every Dataset it receives requires, declare a `key` on `{}`, or set `mode: append`",
                        declaration.name
                    ),
                )
            }),
        Some(own) => received.find_map(|declaration| {
            let required = goodfetch_dataset::required_fields(declaration.schema.as_ref()?);
            let field = own
                .iter()
                .find(|field| !required.contains(&field.as_str()))?;
            Some((
                format!(
                    "its `key` names `{field}`, which the schema of the Dataset `{}` it receives does not require",
                    declaration.name
                ),
                format!(
                    "key the Sink on fields the schema of `{}` requires, or require `{field}` there",
                    declaration.name
                ),
            ))
        }),
    };
    let Some((reason, fix)) = refused else {
        return Ok(());
    };
    let key = format!("{}.{name}.key", SINKS.name);
    Err(CallError::new(
        &SETTING_INVALID,
        format!(
            "`{}` is invalid: {reason}; {fix}.",
            named::setting_in(&key, layer)
        ),
        &SettingInvalidDetails {
            key,
            layer: Some(layer),
            reason,
            limit: None,
            fix: Some(fix),
        },
    ))
}

/// Refuses a webhook Sink with no `webhook.signing_secret` at start with
/// `setting_invalid` (ADRs 0008 and 0026; issue 1166).
pub(super) fn webhook(
    name: &str,
    sink: &SinkSettings,
    layer: SettingsLayer,
) -> Result<(), CallError> {
    if sink.sink_type != Some(SinkType::Webhook) {
        return Ok(());
    }
    let has_secret = sink
        .webhook
        .as_ref()
        .and_then(|w| w.signing_secret.as_deref())
        .is_some_and(|s| !s.trim().is_empty());
    if has_secret {
        return Ok(());
    }
    let key = format!("{}.{name}.webhook.signing_secret", SINKS.name);
    let reason =
        "a webhook Sink requires `webhook.signing_secret` to sign Standard Webhooks deliveries"
            .to_owned();
    let fix =
        format!("set `{key}` to a Secret reference holding a `whsec_` or `whsk_` signing key");
    Err(CallError::new(
        &SETTING_INVALID,
        format!(
            "`{}` is invalid: {reason}; {fix}.",
            named::setting_in(&key, layer)
        ),
        &SettingInvalidDetails {
            key,
            layer: Some(layer),
            reason,
            limit: None,
            fix: Some(fix),
        },
    ))
}

/// Refuses a `sinks.<name>` entry that sets `type` beside a registered SDK
/// Sink handler of the same name with `setting_invalid` (ADRs 0103 and 0104;
/// issue 1140).
pub(super) fn registered_sink_without_type(
    name: &str,
    sink: &SinkSettings,
    layer: SettingsLayer,
    registered_sinks: &BTreeSet<String>,
) -> Result<(), CallError> {
    if !registered_sinks.contains(name) || sink.sink_type.is_none() {
        return Ok(());
    }
    let key = format!("{}.{name}.type", SINKS.name);
    let reason = format!(
        "`{name}` is registered as a program Sink handler on this Connection and cannot also set `type`"
    );
    let fix = format!(
        "remove `{key}` so the registered Sink handler `{name}` serves it, or rename the Sink entry"
    );
    Err(CallError::new(
        &SETTING_INVALID,
        format!(
            "`{}` is invalid: {reason}; {fix}.",
            named::setting_in(&key, layer)
        ),
        &SettingInvalidDetails {
            key,
            layer: Some(layer),
            reason,
            limit: None,
            fix: Some(fix),
        },
    ))
}

/// Refuses a Bridge Sink (`airbyte` or `singer`) whose `image` is absent or
/// not pinned by digest (`<image>@sha256:<64 hex>`) with `setting_invalid`
/// (ADRs 0026 and 0033; issue 1134).
pub(super) fn bridge_image(
    name: &str,
    sink: &SinkSettings,
    layer: SettingsLayer,
) -> Result<(), CallError> {
    if !matches!(sink.sink_type, Some(SinkType::Airbyte | SinkType::Singer)) {
        return Ok(());
    }
    crate::bridge::parse_bridge_image(name, sink, layer).map(drop)
}

/// The name in `candidates` closest to `name` by Levenshtein distance when
/// within a third of `name`'s length (at least two edits).
fn nearest_name<'a>(name: &str, candidates: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let allowed = (name.chars().count() / 3).max(2);
    candidates
        .into_iter()
        .map(|candidate| (edit_distance(name, candidate), candidate))
        .filter(|(edits, _)| *edits <= allowed)
        .min()
        .map(|(_, candidate)| candidate)
}

/// Levenshtein edit distance by characters.
fn edit_distance(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    for (row, left_ch) in left.chars().enumerate() {
        let mut current = vec![row + 1];
        for (column, right_ch) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(left_ch != *right_ch);
            let insertion = current[column] + 1;
            let deletion = previous[column + 1] + 1;
            current.push(substitution.min(insertion).min(deletion));
        }
        previous = current;
    }
    previous[right.len()]
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use goodfetch_protocol::foxhound::sink::SinkSettings;
    use goodfetch_protocol::settings::{SETTING_INVALID, SettingsLayer};
    use serde_json::json;

    use super::registered_sink_without_type;

    /// Setting `sinks.<name>.type` beside a registered SDK Sink of the same
    /// name fails with `setting_invalid` naming `sinks.<name>.type`
    /// (ADRs 0026 and 0104; issue 1140).
    ///
    /// Covers: story:7-216
    #[test]
    fn registered_sink_with_type_fails_with_setting_invalid() {
        let registered = BTreeSet::from(["own-sink".to_owned()]);

        let untyped: SinkSettings =
            serde_json::from_value(json!({ "datasets": ["items"] })).unwrap();
        registered_sink_without_type("own-sink", &untyped, SettingsLayer::Run, &registered)
            .expect("omitting type beside registered SDK Sink passes");

        let typed: SinkSettings =
            serde_json::from_value(json!({ "type": "sqlite", "datasets": ["items"] })).unwrap();
        let err = registered_sink_without_type("own-sink", &typed, SettingsLayer::Run, &registered)
            .expect_err("setting type beside registered SDK Sink must fail");
        assert_eq!(err.code(), SETTING_INVALID.name);
        assert_eq!(
            err.details().and_then(|d| d["key"].as_str()),
            Some("sinks.own-sink.type")
        );

        // An unrelated Sink name may still set `type`.
        registered_sink_without_type("other-sink", &typed, SettingsLayer::Run, &registered)
            .expect("setting type on non-registered Sink passes");
    }
}
