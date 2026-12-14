//! Which generated types of a layer belong only to Experimental catalog
//! entries across both Products (ADRs 0030 and 0099).

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde_json::{Map, Value};

use super::{Projection, Stability, TypeName};
use crate::compat;

/// The types of `own` that are reached only by Experimental catalog entries
/// across both Products (ADRs 0030 and 0099): any type reachable from a
/// stable operation, event, Plugin kind, handler request, Error code details,
/// stable kind part, connection schema or client-read format in either
/// Product stays stable.
pub(super) fn experimental_types(
    bundle: &Value,
    collie: &Projection,
    foxhound: Option<&Projection>,
    own: &Map<String, Value>,
) -> Result<BTreeSet<String>> {
    let mut all_definitions = Map::new();
    if let Some(bundle_defs) = bundle.get("$defs").and_then(Value::as_object) {
        all_definitions.extend(bundle_defs.clone());
    }
    all_definitions.extend(collie.definitions.clone());
    if let Some(foxhound) = foxhound {
        all_definitions.extend(foxhound.definitions.clone());
    }

    let projections = std::iter::once(collie).chain(foxhound);
    let mut entry_stability: BTreeMap<&str, Stability> = BTreeMap::new();
    for projection in projections.clone() {
        for operation in &projection.operations {
            entry_stability
                .entry(operation.name.as_str())
                .and_modify(|existing| {
                    if operation.stability == Stability::Stable {
                        *existing = Stability::Stable;
                    }
                })
                .or_insert(operation.stability);
        }
        for event in &projection.events {
            entry_stability
                .entry(event.name.as_str())
                .and_modify(|existing| {
                    if event.stability == Stability::Stable {
                        *existing = Stability::Stable;
                    }
                })
                .or_insert(event.stability);
        }
    }

    let reference = |name: &TypeName| serde_json::json!({ "$ref": format!("#/$defs/{}", name.0) });
    let mut stable_roots = Vec::new();
    let mut experimental_roots = Vec::new();
    let push = |stability: Stability,
                value: Value,
                stable: &mut Vec<Value>,
                experimental: &mut Vec<Value>| match stability {
        Stability::Stable => stable.push(value),
        Stability::Experimental => experimental.push(value),
    };
    for projection in projections {
        for operation in &projection.operations {
            push(
                operation.stability,
                reference(&operation.params),
                &mut stable_roots,
                &mut experimental_roots,
            );
            push(
                operation.stability,
                reference(&operation.result),
                &mut stable_roots,
                &mut experimental_roots,
            );
        }
        for event in &projection.events {
            push(
                event.stability,
                reference(&event.payload),
                &mut stable_roots,
                &mut experimental_roots,
            );
        }
        for kind in &projection.plugin_kinds {
            for type_name in kind.type_names() {
                push(
                    kind.stability,
                    reference(type_name),
                    &mut stable_roots,
                    &mut experimental_roots,
                );
            }
        }
        for request in &projection.handler_requests {
            push(
                request.stability,
                reference(&request.params),
                &mut stable_roots,
                &mut experimental_roots,
            );
            push(
                request.stability,
                reference(&request.result),
                &mut stable_roots,
                &mut experimental_roots,
            );
        }
        for code in &projection.error_codes {
            if let Some(details) = &code.details {
                stable_roots.push(reference(details));
            }
        }
        for part in &projection.kind_parts {
            let stability = entry_stability
                .get(part.name.as_str())
                .copied()
                .unwrap_or(Stability::Stable);
            push(
                stability,
                reference(&part.part),
                &mut stable_roots,
                &mut experimental_roots,
            );
        }
    }
    if let Some(connection) = bundle.get("connection") {
        stable_roots.push(connection.clone());
    }
    for format_schema in crate::codegen::projection::client_read_formats(bundle) {
        stable_roots.push(format_schema.clone());
    }

    let stable_reached = compat::reached(&Value::Array(stable_roots), &all_definitions)?;
    let experimental_reached =
        compat::reached(&Value::Array(experimental_roots), &all_definitions)?;
    Ok(own
        .keys()
        .filter(|name| {
            experimental_reached.contains_key(name.as_str())
                && !stable_reached.contains_key(name.as_str())
        })
        .cloned()
        .collect())
}
