//! Foxhound's own MCP profile values (ADRs 0011, 0070, 0095; spec #611, issue
//! 1516): `crawl` (Foxhound's default) and `data` (read-only Datasets, Records,
//! Exports, `dataset.query` and Run index reads). Because this module lives
//! under `foxhound`, `xtask` marks `mcp-profile:crawl` and `mcp-profile:data`
//! as Foxhound-only Features while Collie keeps its five profiles unchanged.

use crate::catalog::{Entries, ProtocolVersion, SharedType, SharedTypeValue};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// The two Foxhound-only MCP profiles (spec #611, issue 1516).
pub const PROFILES: &[&str] = &["crawl", "data"];

/// The shared type values of `SharedType::McpProfile` for Foxhound's two
/// additional profiles (ADR 0095, issue 1516).
pub const PROFILE_VALUES: &[SharedTypeValue] = &[
    SharedTypeValue {
        shared_type: SharedType::McpProfile,
        name: "crawl",
        description: "Foxhound's default MCP profile: Collie's `browser` plus `crawl_start`, `crawl_read`, `crawl_map`, `run_outcomes`, `run_failed_requests`, `run_retry_failed`, `run_records`, `run_rejected_records`, `run_export`, `run_add_seed` and `run_report`.",
        arrived_in: ARRIVED_IN,
    },
    SharedTypeValue {
        shared_type: SharedType::McpProfile,
        name: "data",
        description: "Read-only Foxhound MCP profile: `run_records`, `run_rejected_records`, `run_export`, `dataset_query`, and the Run index and Dataset reads that find a Run.",
        arrived_in: ARRIVED_IN,
    },
];

/// Foxhound's MCP profile catalog entries.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[],
    events: &[],
    handler_requests: &[],
    error_codes: &[],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[],
    hook_stages: &[],
    shared_type_values: PROFILE_VALUES,
};

#[cfg(test)]
mod tests {
    use super::PROFILE_VALUES;
    use crate::catalog::Product;
    use crate::mcp_projection::{ProfileName, profile_tools};

    #[test]
    fn foxhound_profile_descriptions_name_only_projected_tools() {
        for value in PROFILE_VALUES {
            assert!(
                !value.description.contains("run_missing_records"),
                "profile `{}` description advertises non-existent run_missing_records",
                value.name
            );
            let profile = ProfileName::parse(value.name).expect("known Foxhound profile");
            let tools: Vec<String> = profile_tools(Product::Foxhound, profile)
                .into_iter()
                .map(|spec| spec.name)
                .collect();
            for token in value.description.split('`').skip(1).step_by(2) {
                if token.contains('_') {
                    assert!(
                        tools.iter().any(|name| name == token),
                        "profile `{}` description names `{token}` which is not in projected tools",
                        value.name
                    );
                }
            }
        }
    }
}
