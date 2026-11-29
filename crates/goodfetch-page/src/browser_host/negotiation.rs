//! Protocol minor negotiation and pre-send compatibility checks for a Browser
//! host link (ADR 0096; ticket #755).
//!
//! Built once per Browser host link when `hello` settles on the lower minor
//! within one major. When the settled minor equals or exceeds the engine's
//! protocol version (the common case), `check_call` is a single boolean check
//! with zero lookups or allocations (shared paths E1). When the Browser host
//! is on an older minor, `check_call` checks the operation's `arrived_in` and
//! any present parameter field's `arrived_in` from the pre-built table and
//! fails with non-retryable `browser_host_outdated` before any message is
//! sent.

use std::collections::BTreeMap;

use goodfetch_engine::CallError;
use goodfetch_protocol::catalog::ProtocolVersion;
use goodfetch_protocol::page::BROWSER_HOST_OUTDATED;
use goodfetch_protocol::page::session::RUN_NEW_SESSION;
use goodfetch_protocol::run::RUN_START;
use serde_json::{Value, json};

/// Negotiated protocol versions and pre-built minor table for one Browser host
/// link (ADR 0096; ticket #755).
#[derive(Clone, Debug)]
pub(super) struct NegotiatedProtocol {
    engine: ProtocolVersion,
    host: ProtocolVersion,
    settled: ProtocolVersion,
    /// `true` only when `settled < engine`, so same-minor links skip all table
    /// lookups on the hot path.
    check_required: bool,
    operations: BTreeMap<String, ProtocolVersion>,
    fields: BTreeMap<String, BTreeMap<String, ProtocolVersion>>,
    settings: BTreeMap<String, ProtocolVersion>,
}

impl NegotiatedProtocol {
    /// Settles on the lower minor between `engine` and `host` within one major
    /// (ADR 0096). Returns `Err` when the majors differ.
    pub(super) fn settle(engine: ProtocolVersion, host: ProtocolVersion) -> Result<Self, String> {
        if engine.major != host.major {
            return Err(format!(
                "Browser host speaks protocol {host}, which is a different major from engine protocol {engine}"
            ));
        }
        let settled = ProtocolVersion {
            major: engine.major,
            minor: engine.minor.min(host.minor),
        };
        let check_required = settled < engine;
        let tables = if check_required {
            build_minor_tables()
        } else {
            MinorTables::default()
        };
        Ok(Self {
            engine,
            host,
            settled,
            check_required,
            operations: tables.operations,
            fields: tables.fields,
            settings: tables.settings,
        })
    }

    /// Builds a table with explicit operation, field, and setting minors (used
    /// by unit tests to verify older-minor refusal across synthetic minor bumps).
    #[cfg(test)]
    fn with_tables(
        engine: ProtocolVersion,
        host: ProtocolVersion,
        operations: BTreeMap<String, ProtocolVersion>,
        fields: BTreeMap<String, BTreeMap<String, ProtocolVersion>>,
        settings: BTreeMap<String, ProtocolVersion>,
    ) -> Result<Self, String> {
        let mut table = Self::settle(engine, host)?;
        table.operations = operations;
        table.fields = fields;
        table.settings = settings;
        Ok(table)
    }

    /// Checks whether `operation`, every present parameter field (including
    /// nested objects and array items), and any forwarded settings in
    /// `run.start` / `run.new_session` fit within the settled minor; fails
    /// with `browser_host_outdated` before any message is sent when the
    /// Browser host is older than required.
    pub(super) fn check_call(&self, operation: &str, params: &Value) -> Result<(), CallError> {
        if !self.check_required {
            return Ok(());
        }
        if let Some(&required) = self.operations.get(operation)
            && required > self.settled
        {
            return Err(self.outdated_error(operation, None, required));
        }
        if let Some(field_table) = self.fields.get(operation) {
            self.check_nested_fields(operation, field_table, "", params)?;
        }
        if (operation == RUN_START.name || operation == RUN_NEW_SESSION.name)
            && let Some(settings_value) = params.get("settings")
        {
            self.check_forwarded_settings(operation, "", settings_value)?;
        }
        Ok(())
    }

    fn check_nested_fields(
        &self,
        operation: &str,
        field_table: &BTreeMap<String, ProtocolVersion>,
        prefix: &str,
        value: &Value,
    ) -> Result<(), CallError> {
        match value {
            Value::Object(obj) => {
                for (key, child) in obj {
                    if child.is_null() {
                        continue;
                    }
                    let path = if prefix.is_empty() {
                        key.clone()
                    } else {
                        format!("{prefix}.{key}")
                    };
                    if let Some(&required) = field_table.get(&path)
                        && required > self.settled
                    {
                        return Err(self.outdated_error(operation, Some(&path), required));
                    }
                    self.check_nested_fields(operation, field_table, &path, child)?;
                }
            }
            Value::Array(items) => {
                let item_prefix = if prefix.is_empty() {
                    "*".to_owned()
                } else {
                    format!("{prefix}.*")
                };
                for item in items {
                    if !item.is_null() {
                        self.check_nested_fields(operation, field_table, &item_prefix, item)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn check_forwarded_settings(
        &self,
        operation: &str,
        prefix: &str,
        value: &Value,
    ) -> Result<(), CallError> {
        let Some(obj) = value.as_object() else {
            return Ok(());
        };
        for (key, child) in obj {
            if child.is_null() {
                continue;
            }
            let path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            if let Some(&required) = self.settings.get(&path) {
                if required > self.settled {
                    return Err(self.outdated_error(
                        operation,
                        Some(&format!("settings.{path}")),
                        required,
                    ));
                }
            } else if child.is_object() {
                self.check_forwarded_settings(operation, &path, child)?;
            }
        }
        Ok(())
    }

    fn outdated_error(
        &self,
        operation: &str,
        field: Option<&str>,
        required: ProtocolVersion,
    ) -> CallError {
        let subject = match field {
            Some(name) => format!("`{operation}` field `{name}`"),
            None => format!("operation `{operation}`"),
        };
        CallError::new(
            &BROWSER_HOST_OUTDATED,
            format!(
                "Browser host speaks protocol {} (settled {} with engine {}), which predates {subject} (added in {}): upgrade the Browser host",
                self.host, self.settled, self.engine, required
            ),
            &json!({
                "engine_protocol_version": self.engine,
                "browser_host_protocol_version": self.host,
                "settled_protocol_version": self.settled,
                "required_protocol_version": required,
                "operation": operation,
                "field": field,
                "fix": "Upgrade the Browser host (`browser-host`) to a version that supports this engine's protocol minor.",
            }),
        )
    }
}

#[derive(Default)]
struct MinorTables {
    operations: BTreeMap<String, ProtocolVersion>,
    fields: BTreeMap<String, BTreeMap<String, ProtocolVersion>>,
    settings: BTreeMap<String, ProtocolVersion>,
}

/// Builds the per-operation, per-field, and per-setting `arrived_in` tables
/// once from the catalog's operation definitions, parameter schemas, and
/// settings (ADR 0096; ticket #755).
fn build_minor_tables() -> MinorTables {
    let mut tables = MinorTables::default();
    for module in goodfetch_protocol::entries::MODULES {
        for op in module.operations {
            tables.operations.insert(op.name.to_owned(), op.arrived_in);
            let op_fields = op.param_field_minors();
            if !op_fields.is_empty() {
                tables.fields.insert(op.name.to_owned(), op_fields);
            }
        }
        for setting in module.settings {
            tables
                .settings
                .insert(setting.name.to_owned(), setting.arrived_in);
        }
    }
    tables
}

#[cfg(test)]
#[expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
mod tests {
    use super::*;
    use goodfetch_protocol::catalog::ErrorGroup;

    /// Covers: story:5-110, error:browser_host_outdated
    #[test]
    fn browser_host_outdated_is_unavailable_and_not_retryable() {
        assert_eq!(BROWSER_HOST_OUTDATED.name, "browser_host_outdated");
        assert_eq!(BROWSER_HOST_OUTDATED.group, ErrorGroup::Unavailable);
        const { assert!(!BROWSER_HOST_OUTDATED.retryable) };
    }

    /// Covers: story:5-110, error:browser_host_outdated
    #[test]
    fn settles_on_lower_minor_refuses_newer_fields_nested_fields_and_settings() {
        let v1_1 = ProtocolVersion { major: 1, minor: 1 };
        let v1_2 = ProtocolVersion { major: 1, minor: 2 };
        let v1_3 = ProtocolVersion { major: 1, minor: 3 };
        let v2_0 = ProtocolVersion { major: 2, minor: 0 };

        // Different major is refused.
        assert!(NegotiatedProtocol::settle(v1_3, v2_0).is_err());

        let mut ops = BTreeMap::new();
        ops.insert("page.goto".to_owned(), v1_1);
        ops.insert("page.new_feature".to_owned(), v1_2);
        ops.insert("run.start".to_owned(), v1_1);
        ops.insert("run.new_session".to_owned(), v1_1);

        let mut fields = BTreeMap::new();
        let mut goto_fields = BTreeMap::new();
        goto_fields.insert("url".to_owned(), v1_1);
        goto_fields.insert("added_in_1_2".to_owned(), v1_2);
        goto_fields.insert("options.nested_new".to_owned(), v1_2);
        fields.insert("page.goto".to_owned(), goto_fields);

        let mut settings = BTreeMap::new();
        settings.insert("browser.future_flag".to_owned(), v1_2);
        settings.insert("browser.old_flag".to_owned(), v1_1);

        let negotiated =
            NegotiatedProtocol::with_tables(v1_3, v1_1, ops, fields, settings).unwrap();
        assert_eq!(negotiated.settled, v1_1);

        // Operation, fields, and settings within settled minor 1.1 pass.
        assert!(
            negotiated
                .check_call("page.goto", &json!({ "url": "https://site.test/" }))
                .is_ok()
        );
        assert!(
            negotiated
                .check_call(
                    "run.start",
                    &json!({ "run_id": "r1", "settings": { "browser": { "old_flag": true } } })
                )
                .is_ok()
        );

        // Top-level field added in 1.2 fails with browser_host_outdated naming both minors.
        let field_err = negotiated
            .check_call(
                "page.goto",
                &json!({ "url": "https://site.test/", "added_in_1_2": true }),
            )
            .expect_err("expected browser_host_outdated for newer field");
        assert_eq!(field_err.code(), "browser_host_outdated");
        assert!(!field_err.retryable());
        assert!(field_err.message().contains("1.1"));
        assert!(field_err.message().contains("1.3"));

        // Nested sub-object field added in 1.2 fails with browser_host_outdated.
        let nested_err = negotiated
            .check_call(
                "page.goto",
                &json!({ "url": "https://site.test/", "options": { "nested_new": true } }),
            )
            .expect_err("expected browser_host_outdated for newer nested field");
        assert_eq!(nested_err.code(), "browser_host_outdated");
        assert!(nested_err.message().contains("options.nested_new"));

        // Forwarded setting added in 1.2 fails on run.start and run.new_session.
        for op in ["run.start", "run.new_session"] {
            let setting_err = negotiated
                .check_call(
                    op,
                    &json!({ "run_id": "r1", "settings": { "browser": { "future_flag": true } } }),
                )
                .expect_err("expected browser_host_outdated for newer forwarded setting");
            assert_eq!(setting_err.code(), "browser_host_outdated");
            assert!(
                setting_err
                    .message()
                    .contains("settings.browser.future_flag")
            );
        }

        // Operation added in 1.2 fails with browser_host_outdated.
        let op_err = negotiated
            .check_call("page.new_feature", &json!({}))
            .expect_err("expected browser_host_outdated for newer operation");
        assert_eq!(op_err.code(), "browser_host_outdated");
        assert!(!op_err.retryable());
    }

    /// Covers: story:5-110
    #[test]
    fn catalog_param_field_minors_includes_nested_properties() {
        let tables = build_minor_tables();
        assert!(
            tables.settings.contains_key("browser.host"),
            "expected settings table to include catalog settings"
        );
        // Verify nested schema extraction finds dotted sub-object fields.
        let has_nested = tables
            .fields
            .values()
            .any(|map| map.keys().any(|k| k.contains('.')));
        assert!(
            has_nested,
            "expected recursive param_field_minors to discover nested fields"
        );
    }
}
