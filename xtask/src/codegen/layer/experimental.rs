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

    let entry_stability = entry_stabilities(collie, foxhound);
    let (mut stable_roots, mut experimental_roots) = (Vec::new(), Vec::new());
    for projection in std::iter::once(collie).chain(foxhound) {
        collect_projection_roots(
            projection,
            &entry_stability,
            &mut stable_roots,
            &mut experimental_roots,
        );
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

fn entry_stabilities<'a>(
    collie: &'a Projection,
    foxhound: Option<&'a Projection>,
) -> BTreeMap<&'a str, Stability> {
    let mut entry_stability: BTreeMap<&'a str, Stability> = BTreeMap::new();
    for projection in std::iter::once(collie).chain(foxhound) {
        for (name, stability) in projection
            .operations
            .iter()
            .map(|op| (op.name.as_str(), op.stability))
            .chain(
                projection
                    .events
                    .iter()
                    .map(|event| (event.name.as_str(), event.stability)),
            )
        {
            entry_stability
                .entry(name)
                .and_modify(|existing| {
                    if stability == Stability::Stable {
                        *existing = Stability::Stable;
                    }
                })
                .or_insert(stability);
        }
    }
    entry_stability
}

fn collect_projection_roots(
    projection: &Projection,
    entry_stability: &BTreeMap<&str, Stability>,
    stable_roots: &mut Vec<Value>,
    experimental_roots: &mut Vec<Value>,
) {
    let mut push = |stability: Stability, name: &TypeName| {
        let value = serde_json::json!({ "$ref": format!("#/$defs/{}", name.0) });
        match stability {
            Stability::Stable => stable_roots.push(value),
            Stability::Experimental => experimental_roots.push(value),
        }
    };
    for operation in &projection.operations {
        push(operation.stability, &operation.params);
        push(operation.stability, &operation.result);
    }
    for event in &projection.events {
        push(event.stability, &event.payload);
    }
    for kind in &projection.plugin_kinds {
        for type_name in kind.type_names() {
            push(kind.stability, type_name);
        }
    }
    for request in &projection.handler_requests {
        push(request.stability, &request.params);
        push(request.stability, &request.result);
    }
    for code in &projection.error_codes {
        if let Some(details) = &code.details {
            push(Stability::Stable, details);
        }
    }
    for part in &projection.kind_parts {
        let stability = entry_stability
            .get(part.name.as_str())
            .copied()
            .unwrap_or(Stability::Stable);
        push(stability, &part.part);
    }
}
