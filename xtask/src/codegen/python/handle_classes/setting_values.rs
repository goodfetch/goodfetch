//! A member's parameter that takes a setting's value, as `run.new_session`'s
//! `source` takes `session.source`'s for one Session: its schema
//! references, alone or beside `null`, a definition that is the setting's
//! value once its own references are written out. The member takes the
//! settings module's classes, as `settings` does, and validates the value
//! into the model.

use std::collections::BTreeSet;

use anyhow::Result;
use serde_json::{Map, Value};

use super::super::super::layer::Layer;
use super::super::settings::value_classes;
use super::Imports;

/// A parameter that takes a setting's value.
pub(super) struct SettingValue {
    /// The settings module's classes the value is one of.
    classes: Vec<String>,
    /// The model the value is validated into.
    model: String,
    /// Whether the parameter also admits null, which is passed as is.
    nullable: bool,
}

impl SettingValue {
    /// The annotation of the parameter `name`, and the expression that
    /// passes it to the model, importing its classes.
    pub(super) fn spell(self, name: &str, imports: &mut Imports) -> (String, String) {
        let annotation = self.classes.join(" | ");
        imports.setting_values.extend(self.classes);
        let model = self.model;
        if self.nullable {
            (
                format!("{annotation} | None"),
                format!("None if {name} is None else {model}.model_validate({name})"),
            )
        } else {
            (annotation, format!("{model}.model_validate({name})"))
        }
    }
}

/// `schema`'s setting value, when it is a reference, alone or beside
/// `null`, to a definition that is one of `layer`'s settings' values.
pub(super) fn setting_value(
    schema: &Value,
    layer: &Layer,
    imports: &mut Imports,
) -> Result<Option<SettingValue>> {
    let (reference, nullable) = match schema["anyOf"].as_array() {
        Some(variants) => {
            let mut values = variants.iter().filter(|variant| variant["type"] != "null");
            let (Some(only), None) = (values.next(), values.next()) else {
                return Ok(None);
            };
            (only, variants.len() > 1)
        }
        None => (schema, false),
    };
    let Some(model) = reference["$ref"]
        .as_str()
        .and_then(|reference| reference.strip_prefix("#/$defs/"))
    else {
        return Ok(None);
    };
    let Some(definition) = layer.definitions.get(model) else {
        return Ok(None);
    };
    let mut seen = BTreeSet::from([model]);
    let Some(written_out) = written_out(definition, &layer.definitions, &mut seen) else {
        return Ok(None);
    };
    let Some(setting) = layer
        .settings
        .iter()
        .find(|setting| setting.value == written_out)
    else {
        return Ok(None);
    };
    Ok(Some(SettingValue {
        classes: value_classes(setting)?,
        model: imports.model(model),
        nullable,
    }))
}

/// `schema` with each reference to a definition replaced by that
/// definition, the referencing schema's own keywords over it, as the
/// catalog writes a setting's value. Returns `None` on a recursive `$ref`
/// cycle (such as `Locator` -> `LocatorStep` -> `LocatorQuery`), which no
/// setting value has.
fn written_out<'a>(
    schema: &'a Value,
    definitions: &'a Map<String, Value>,
    seen: &mut BTreeSet<&'a str>,
) -> Option<Value> {
    match schema {
        Value::Object(object) => {
            let referenced = object
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|reference| reference.strip_prefix("#/$defs/"))
                .and_then(|name| definitions.get(name).map(|def| (name, def)));
            let mut written = match referenced {
                Some((name, definition)) => {
                    if !seen.insert(name) {
                        return None;
                    }
                    let expanded = written_out(definition, definitions, seen);
                    seen.remove(name);
                    match expanded? {
                        Value::Object(definition) => definition,
                        _ => Map::new(),
                    }
                }
                None => Map::new(),
            };
            for (keyword, value) in object {
                if keyword == "$ref" && referenced.is_some() {
                    continue;
                }
                written.insert(keyword.clone(), written_out(value, definitions, seen)?);
            }
            Some(Value::Object(written))
        }
        Value::Array(items) => items
            .iter()
            .map(|item| written_out(item, definitions, seen))
            .collect::<Option<Vec<_>>>()
            .map(Value::Array),
        other => Some(other.clone()),
    }
}
