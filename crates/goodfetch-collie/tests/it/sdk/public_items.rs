//! The check of the SDK's public items (ADRs 0081, 0095 and 0099): the
//! crate re-exports only Collie's items of `goodfetch-protocol`, the ones
//! Collie's catalog defines, never Foxhound's module nor a glob, its Block
//! cause type knows none of Foxhound's values, and no public type of the
//! SDK, its own or its client crate's, has a lifetime parameter.

#![expect(
    clippy::disallowed_methods,
    reason = "the check reads Collie's catalog on the test's own thread, never an async worker"
)]

use std::path::Path;

use goodfetch_protocol::block::BlockCause;
use goodfetch_test_support::{public_types_with_lifetimes, re_exports, sdk_sources};

/// The crate's own folder.
fn crate_folder() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// The names Collie's catalog defines.
fn collie_definitions() -> serde_json::Map<String, serde_json::Value> {
    let catalog = crate_folder().join("../goodfetch-protocol/generated/collie.json");
    let catalog: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(catalog).unwrap()).unwrap();
    catalog["$defs"].as_object().unwrap().clone()
}

#[test]
fn the_sdk_re_exports_only_collies_protocol_items() {
    let definitions = collie_definitions();
    let paths = re_exports(&crate_folder().join("src/lib.rs"));

    let protocol: Vec<&String> = paths
        .iter()
        .filter(|path| path.starts_with("goodfetch_protocol::"))
        .collect();
    assert!(!protocol.is_empty(), "{paths:?}");
    for path in protocol {
        let name = path.rsplit("::").next().unwrap();
        assert!(!path.contains("foxhound"), "{path} is Foxhound's");
        assert!(
            definitions.contains_key(name),
            "{path} is not in Collie's catalog"
        );
    }
    for path in &paths {
        assert!(!path.ends_with('*'), "{path} is a glob re-export");
    }
}

/// The Block cause type a Collie program reads keeps every value Foxhound's
/// catalog marks Foxhound's as unknown, as received (ADR 0095's note of
/// 2026-11-21): the public-item check lists types, not enum variants, so a
/// Foxhound value added back to Collie's type fails here.
#[test]
fn collies_block_cause_knows_no_value_of_foxhounds() {
    let catalog = crate_folder().join("../goodfetch-protocol/generated/foxhound.json");
    let catalog: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(catalog).unwrap()).unwrap();
    let foxhounds: Vec<&str> = catalog["shared_type_values"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|value| value["type"] == "block_cause" && value["product"] == "foxhound")
        .map(|value| value["name"].as_str().unwrap())
        .collect();
    assert!(foxhounds.contains(&"decoy"), "{foxhounds:?}");

    let known: Vec<&str> = foxhounds
        .into_iter()
        .filter(|name| {
            !matches!(
                serde_json::from_value(serde_json::json!(name)).unwrap(),
                BlockCause::Unknown(_)
            )
        })
        .collect();

    assert_eq!(known, Vec::<&str>::new());
}

#[test]
fn no_public_type_of_the_sdk_has_a_lifetime_parameter() {
    let mut files = sdk_sources(&crate_folder().join("src"));
    files.extend(sdk_sources(
        &crate_folder().join("../goodfetch-collie-client/src"),
    ));
    assert!(
        files.iter().any(|file| file.ends_with("collie.rs")),
        "{files:?}"
    );

    // An Effect's declaration (async and blocking) keeps a lifetime so its
    // body may borrow locals from the declaring scope: declarations, not
    // handles (ADR 0112's exception to ADR 0081).
    let mut found = public_types_with_lifetimes(&files);
    found.sort_unstable();
    assert_eq!(
        found,
        ["DeclareEffect".to_owned(), "DeclareEffect".to_owned()]
    );
}

#[test]
fn the_sdk_re_exports_human_pause_and_ending_types() {
    use goodfetch_collie::{
        CallCancelledDetails, CancelledBy, ClosedValue, DeadlineExceededDetails, HumanPause,
        HumanPauseDeclinedDetails, HumanPauseResult, PauseResolvedBy, PauseUntil, UrlMatcher,
        WaitedFor,
    };

    fn assert_exported<T>() {}

    assert_exported::<CallCancelledDetails>();
    assert_exported::<CancelledBy>();
    assert_exported::<ClosedValue>();
    assert_exported::<DeadlineExceededDetails>();
    assert_exported::<HumanPause>();
    assert_exported::<HumanPauseDeclinedDetails>();
    assert_exported::<HumanPauseResult>();
    assert_exported::<PauseResolvedBy>();
    assert_exported::<PauseUntil>();
    assert_exported::<UrlMatcher>();
    assert_exported::<WaitedFor>();
}

/// Covers: `story:11-88`
#[test]
fn cdp_session_is_exported_without_generated_cdp_types() {
    use goodfetch_collie::{CdpCommandRefusedDetails, CdpSession, ErrorCode, blocking};

    const fn assert_handle<T: Clone + Send + Sync + 'static>() {}
    assert_handle::<CdpSession>();
    assert_handle::<blocking::CdpSession>();
    assert_handle::<CdpCommandRefusedDetails>();
    assert_eq!(
        ErrorCode::CDP_COMMAND_REFUSED.as_str(),
        "cdp_command_refused"
    );

    let protocol_path = crate_folder().join("../goodfetch-cdp/protocol.json");
    let protocol: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(protocol_path).unwrap()).unwrap();
    let mut cdp_names = std::collections::BTreeSet::new();
    for domain in protocol["domains"].as_array().unwrap() {
        let prefix = domain["domain"].as_str().unwrap();
        for entry in domain["types"].as_array().into_iter().flatten() {
            cdp_names.insert(format!("{prefix}{}", entry["id"].as_str().unwrap()));
        }
        for entry in domain["commands"].as_array().into_iter().flatten() {
            let name = entry["name"].as_str().unwrap();
            let mut chars = name.chars();
            if let Some(first) = chars.next() {
                cdp_names.insert(format!(
                    "{prefix}{}{}",
                    first.to_uppercase(),
                    chars.as_str()
                ));
            }
        }
        for entry in domain["events"].as_array().into_iter().flatten() {
            let name = entry["name"].as_str().unwrap();
            let mut chars = name.chars();
            if let Some(first) = chars.next() {
                cdp_names.insert(format!(
                    "{prefix}{}{}",
                    first.to_uppercase(),
                    chars.as_str()
                ));
            }
        }
    }
    assert!(cdp_names.len() > 1000);

    let sources = [
        crate_folder().join("src/lib.rs"),
        crate_folder().join("src/blocking.rs"),
        crate_folder().join("../goodfetch-collie-client/src/lib.rs"),
        crate_folder().join("../goodfetch-collie-client/src/blocking.rs"),
    ];
    for source in sources {
        for path in re_exports(&source) {
            assert!(
                !path.starts_with("goodfetch_cdp::"),
                "{} re-exports goodfetch_cdp item `{path}`",
                source.display()
            );
            let item = path.rsplit("::").next().unwrap();
            assert!(
                !cdp_names.contains(item),
                "{} re-exports generated CDP type `{item}` (`{path}`)",
                source.display()
            );
        }
    }
}
