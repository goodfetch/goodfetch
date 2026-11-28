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
        let (operations, fields) = if check_required {
            build_minor_tables()
        } else {
            (BTreeMap::new(), BTreeMap::new())
        };
        Ok(Self {
            engine,
            host,
            settled,
            check_required,
            operations,
            fields,
        })
    }

    /// Builds a table with explicit operation and field minors (used by unit
    /// tests to verify older-minor refusal across synthetic minor bumps).
    #[cfg(test)]
    fn with_tables(
        engine: ProtocolVersion,
        host: ProtocolVersion,
        operations: BTreeMap<String, ProtocolVersion>,
        fields: BTreeMap<String, BTreeMap<String, ProtocolVersion>>,
    ) -> Result<Self, String> {
        let mut table = Self::settle(engine, host)?;
        table.operations = operations;
        table.fields = fields;
        Ok(table)
    }

    /// Checks whether `operation` and the top-level fields present in `params`
    /// fit within the settled minor; fails with `browser_host_outdated` before
    /// any message is sent when the Browser host is older than required.
    pub(super) fn check_call(&self, operation: &str, params: &Value) -> Result<(), CallError> {
        if !self.check_required {
            return Ok(());
        }
        if let Some(&required) = self.operations.get(operation)
            && required > self.settled
        {
            return Err(self.outdated_error(operation, None, required));
        }
        if let Some(field_table) = self.fields.get(operation)
            && let Some(obj) = params.as_object()
        {
            for (field, value) in obj {
                if value.is_null() {
                    continue;
                }
                if let Some(&required) = field_table.get(field)
                    && required > self.settled
                {
                    return Err(self.outdated_error(operation, Some(field), required));
                }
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

/// Builds the per-operation and per-field `arrived_in` tables once from the
/// page catalog's operation definitions and parameter schemas.
fn build_minor_tables() -> (
    BTreeMap<String, ProtocolVersion>,
    BTreeMap<String, BTreeMap<String, ProtocolVersion>>,
) {
    let mut operations = BTreeMap::new();
    let mut fields = BTreeMap::new();
    for op in goodfetch_protocol::page::ENTRIES.operations {
        operations.insert(op.name.to_owned(), op.arrived_in);
        let op_fields = op.param_field_minors();
        if !op_fields.is_empty() {
            fields.insert(op.name.to_owned(), op_fields);
        }
    }
    (operations, fields)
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
    fn settles_on_lower_minor_refuses_newer_fields_and_rejects_different_major() {
        let v1_1 = ProtocolVersion { major: 1, minor: 1 };
        let v1_2 = ProtocolVersion { major: 1, minor: 2 };
        let v1_3 = ProtocolVersion { major: 1, minor: 3 };
        let v2_0 = ProtocolVersion { major: 2, minor: 0 };

        // Different major is refused.
        assert!(NegotiatedProtocol::settle(v1_3, v2_0).is_err());

        let mut ops = BTreeMap::new();
        ops.insert("page.goto".to_owned(), v1_1);
        ops.insert("page.new_feature".to_owned(), v1_2);

        let mut fields = BTreeMap::new();
        let mut goto_fields = BTreeMap::new();
        goto_fields.insert("url".to_owned(), v1_1);
        goto_fields.insert("added_in_1_2".to_owned(), v1_2);
        fields.insert("page.goto".to_owned(), goto_fields);

        let negotiated = NegotiatedProtocol::with_tables(v1_3, v1_1, ops, fields).unwrap();
        assert_eq!(negotiated.settled, v1_1);

        // Operation and fields within settled minor 1.1 pass.
        assert!(
            negotiated
                .check_call("page.goto", &json!({ "url": "https://site.test/" }))
                .is_ok()
        );

        // Field added in 1.2 fails with browser_host_outdated naming both minors.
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

        // Operation added in 1.2 fails with browser_host_outdated.
        let op_err = negotiated
            .check_call("page.new_feature", &json!({}))
            .expect_err("expected browser_host_outdated for newer operation");
        assert_eq!(op_err.code(), "browser_host_outdated");
        assert!(!op_err.retryable());
    }
}
