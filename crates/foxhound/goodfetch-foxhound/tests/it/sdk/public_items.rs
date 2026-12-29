//! The check of the SDK's public items (ADRs 0081, 0095 and 0117): the
//! crate re-exports only items of Foxhound's catalog from
//! `goodfetch-protocol`, and its `foxhound::error_code` module of
//! Foxhound's Error codes (ADR 0099), every value a connection hands out from
//! `goodfetch-collie-client`, never a glob; its connections carry Collie's
//! members under the same names; and no public type of its own has a
//! lifetime parameter.

#![expect(
    clippy::disallowed_methods,
    reason = "the check reads Foxhound's catalog on the test's own thread, never an async worker"
)]

use std::path::Path;

use goodfetch_test_support::{
    public_methods, public_types_with_lifetimes, re_exports, sdk_sources,
};

/// The module of Foxhound's Error codes, re-exported from `goodfetch-protocol`
/// (ADR 0099).
const ERROR_CODES: &str = "goodfetch_protocol::foxhound::error_code";

/// The module of Foxhound's Notification events, re-exported from
/// `goodfetch-protocol` (ADR 0095).
const NOTIFICATION_EVENTS: &str = "goodfetch_protocol::foxhound::notifications";

/// Structured setting value types whose JSON Schemas are inlined into
/// `foxhound.json["settings"]` rather than top-level `$defs`, mapped to the
/// catalog setting name that owns each type.
const SETTING_VALUE_TYPES: &[(&str, &str)] = &[
    ("DatasetSettings", "datasets"),
    ("DeliveredAs", "sinks"),
    ("OnSinkFailure", "crawl.on_sink_failure"),
    ("PathBudget", "crawl.path_budgets"),
    ("SchemaContract", "sinks"),
    ("SinkBatch", "sinks"),
    ("SinkEmbedding", "sinks"),
    ("SinkFilePart", "sinks"),
    ("SinkFiles", "sinks"),
    ("SinkRate", "sinks"),
    ("SinkSchema", "sinks"),
    ("SinkSettings", "sinks"),
    ("SinkType", "sinks"),
    ("SinkWebhook", "sinks"),
    ("WebhookPayload", "sinks"),
    ("ScheduleCatchUp", "schedule.catch_up"),
    ("ScheduleOverlap", "schedule.overlap"),
    ("SchedulePauseTimeout", "schedule.pause_timeout"),
];

/// Protocol-defined scalar limit constants re-exported from `goodfetch-protocol`
/// (not JSON Schema `$defs` types in `foxhound.json`).
const PROTOCOL_CONSTANTS: &[&str] = &[
    "BATCH_APPEND_MAX_BYTES",
    "BATCH_APPEND_MAX_INPUTS",
    "BATCH_DEFAULT_MAX_BYTES",
    "BATCH_DEFAULT_PAGE_LIMIT",
    "BATCH_MAX_PAGE_LIMIT",
];

/// The crate's own folder.
fn crate_folder() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// The names Foxhound's catalog defines (`$defs` and setting names).
fn foxhound_catalog() -> (
    serde_json::Map<String, serde_json::Value>,
    std::collections::BTreeSet<String>,
) {
    let catalog = crate_folder().join("../../goodfetch-protocol/generated/foxhound.json");
    let catalog: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(catalog).unwrap()).unwrap();
    let defs = catalog["$defs"].as_object().unwrap().clone();
    let settings = catalog["settings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["name"].as_str().map(str::to_owned))
        .collect();
    (defs, settings)
}

/// Covers: story:11-1004
#[test]
fn the_sdk_re_exports_the_client_crates_values_and_foxhounds_protocol_items() {
    let (definitions, settings) = foxhound_catalog();
    let paths = re_exports(&crate_folder().join("src/lib.rs"));

    let protocol: Vec<&String> = paths
        .iter()
        .filter(|path| {
            path.starts_with("goodfetch_protocol::")
                && *path != ERROR_CODES
                && *path != NOTIFICATION_EVENTS
        })
        .collect();
    assert!(!protocol.is_empty(), "{paths:?}");
    assert!(
        paths.iter().any(|path| path == ERROR_CODES),
        "{ERROR_CODES} is not re-exported: {paths:?}"
    );
    for path in protocol {
        let name = path.rsplit("::").next().unwrap();
        let in_settings = SETTING_VALUE_TYPES
            .iter()
            .find(|&&(type_name, _)| type_name == name)
            .is_some_and(|&(_, setting)| settings.contains(setting));
        assert!(
            definitions.contains_key(name) || in_settings || PROTOCOL_CONSTANTS.contains(&name),
            "{path} is not in Foxhound's catalog"
        );
    }
    for path in &paths {
        assert!(!path.ends_with('*'), "{path} is a glob re-export");
    }
    for value in [
        "CdpSession",
        "Connection",
        "Error",
        "Locator",
        "Page",
        "Run",
        "Session",
    ] {
        let path = format!("goodfetch_collie_client::{value}");
        assert!(
            paths.contains(&path),
            "{path} is not re-exported: {paths:?}"
        );
    }
    for path in &paths {
        assert!(
            !path.starts_with("goodfetch_cdp::"),
            "goodfetch-foxhound re-exports goodfetch_cdp item `{path}`"
        );
    }
}

/// `Foxhound` and `blocking::Foxhound` have the public methods of Collie's
/// `Collie` and `blocking::Collie`, under the same names.
/// Covers: story:11-1003
#[test]
fn each_foxhound_connection_has_the_members_of_its_collie_twin() {
    let collie = crate_folder().join("../../goodfetch-collie/src");
    let foxhound = crate_folder().join("src");

    let members = [
        (
            public_methods(&foxhound.join("foxhound.rs"), "Foxhound"),
            public_methods(&collie.join("collie.rs"), "Collie"),
        ),
        (
            public_methods(&foxhound.join("blocking.rs"), "Foxhound"),
            public_methods(&collie.join("blocking.rs"), "Collie"),
        ),
    ];

    for (foxhounds, collies) in members {
        assert!(collies.contains("start"), "{collies:?}");
        let missing: Vec<&String> = collies.difference(&foxhounds).collect();
        assert!(
            missing.is_empty(),
            "Foxhound connection missing Collie twin members {missing:?}: foxhound={foxhounds:?}, collie={collies:?}"
        );
    }
}

/// Collie's crate checks its own types and the client crate's.
#[test]
fn no_public_type_of_the_sdk_has_a_lifetime_parameter() {
    let files = sdk_sources(&crate_folder().join("src"));
    assert!(
        files.iter().any(|file| file.ends_with("foxhound.rs")),
        "{files:?}"
    );

    // A crawl's lifetime is the one its handlers borrow for, so a handler
    // may borrow from the scope that serves it, and a Label's declaration
    // keeps it for its login step: declarations, not handles (ADR 0112's
    // exception).
    let mut found = public_types_with_lifetimes(&files);
    found.sort_unstable();
    assert_eq!(found, ["Crawl".to_owned(), "LabelDeclaration".to_owned()]);
}

/// `CrawlContext` and `blocking::CrawlContext` exclude `log`, `session`,
/// `send_request`, selector helpers and `extend_timeout` in both source and
/// manifest (ADR 0093).
/// Covers: story:11-1032
#[test]
fn crawl_context_excludes_forbidden_members_in_source_and_manifest() {
    let excluded = [
        "log",
        "session",
        "send_request",
        "locator",
        "select",
        "query_selector",
        "extend_timeout",
    ];
    for source_path in ["src/crawl/context.rs", "src/blocking/crawl.rs"] {
        let source = std::fs::read_to_string(crate_folder().join(source_path)).unwrap();
        assert!(source.contains("pub fn page("), "{source_path}");
        for forbidden in excluded {
            let sig = format!("pub fn {forbidden}(");
            assert!(
                !source.contains(&sig),
                "{source_path} unexpectedly exposes `{sig}`"
            );
        }
    }

    let manifest: toml::Value =
        toml::from_str(&std::fs::read_to_string(crate_folder().join("manifest.toml")).unwrap())
            .unwrap();
    let members = manifest["member"].as_array().unwrap();
    for receiver in ["CrawlContext", "blocking::CrawlContext"] {
        let declared: Vec<&str> = members
            .iter()
            .filter(|entry| entry.get("receiver").and_then(toml::Value::as_str) == Some(receiver))
            .filter_map(|entry| entry.get("member").and_then(toml::Value::as_str))
            .collect();
        assert!(!declared.is_empty(), "no manifest entries for {receiver}");
        for forbidden in excluded {
            assert!(
                !declared.contains(&forbidden),
                "manifest for {receiver} unexpectedly lists `{forbidden}`: {declared:?}"
            );
        }
    }
}
