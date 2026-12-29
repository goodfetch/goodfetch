use std::collections::BTreeSet;

use rstest::rstest;
use serde_json::json;

use super::{
    DeclaredKind, HelloRefusal, HookStageName, ManifestField, NetworkLevel, PLUGIN_PROTOCOL,
    PluginHelloParams, PluginHelloResult, PluginKindName, PluginManifest, PluginProtocolRange,
    check_hello,
};
use crate::catalog::{Product, ProtocolVersion};
use crate::error_code::ErrorCode;
use crate::run::RunId;

const fn version(major: u16, minor: u16) -> ProtocolVersion {
    ProtocolVersion { major, minor }
}

const fn range(min: ProtocolVersion, max: ProtocolVersion) -> PluginProtocolRange {
    PluginProtocolRange { min, max }
}

/// An approved Hook implementing `page_ready`, speaking plugin protocol 0.1.
fn approved() -> PluginManifest {
    PluginManifest::read(
        json!({
            "manifest_version": "0.1",
            "name": "shop-hooks",
            "version": "1.2.0",
            "kinds": ["hook"],
            "hook_stages": ["page_ready"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "shop-hooks",
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap()
}

/// The `hello` result that matches [`approved`].
fn matching() -> PluginHelloResult {
    PluginHelloResult {
        protocol_version: version(0, 1),
        name: "shop-hooks".to_owned(),
        version: "1.2.0".to_owned(),
        kinds: vec![DeclaredKind {
            kind: PluginKindName::HOOK,
            capabilities: Vec::new(),
        }],
        hook_stages: BTreeSet::from([HookStageName::PAGE_READY]),
        content_types: BTreeSet::new(),
        network_level: NetworkLevel::None,
    }
}

/// Covers: `story:7-77`, `story:7-100`
#[test]
fn a_hello_that_matches_the_approved_manifest_is_accepted() {
    assert_eq!(
        check_hello(PLUGIN_PROTOCOL, &approved(), &matching()),
        Ok(())
    );
}

/// Covers: `story:7-77`, `story:7-100`, `error:plugin_manifest_mismatch`
#[rstest]
#[case::another_kind(
    |hello: &mut PluginHelloResult| hello.kinds.push(DeclaredKind {
        kind: PluginKindName::EXTRACT,
        capabilities: Vec::new(),
    }),
    ManifestField::Kinds
)]
#[case::no_kind(|hello: &mut PluginHelloResult| hello.kinds.clear(), ManifestField::Kinds)]
#[case::the_same_kind_twice(
    |hello: &mut PluginHelloResult| hello.kinds.push(hello.kinds[0].clone()),
    ManifestField::Kinds
)]
#[case::another_stage(
    |hello: &mut PluginHelloResult| {
        hello.hook_stages.insert(HookStageName::BEFORE_NAVIGATION);
    },
    ManifestField::HookStages
)]
#[case::a_stage_left_out(
    |hello: &mut PluginHelloResult| hello.hook_stages.clear(),
    ManifestField::HookStages
)]
#[case::unexpected_content_type(
    |hello: &mut PluginHelloResult| {
        hello.content_types.insert("application/pdf".to_owned());
    },
    ManifestField::ContentTypes
)]
#[case::a_version_outside_the_approved_range(
    |hello: &mut PluginHelloResult| hello.protocol_version = version(0, 2),
    ManifestField::Protocol
)]
#[case::another_network_level(
    |hello: &mut PluginHelloResult| hello.network_level = NetworkLevel::ProxyTcp,
    ManifestField::NetworkLevel
)]
fn a_hello_that_differs_from_the_approved_manifest_is_refused_with_plugin_manifest_mismatch(
    #[case] fabricate: fn(&mut PluginHelloResult),
    #[case] field: ManifestField,
) {
    let mut hello = matching();
    fabricate(&mut hello);
    let engine = range(version(0, 1), version(0, 2));

    let refused = check_hello(engine, &approved(), &hello).unwrap_err();

    assert_eq!(
        (refused.code(), refused),
        (
            ErrorCode::PLUGIN_MANIFEST_MISMATCH,
            HelloRefusal::ManifestMismatch { field }
        )
    );
}

/// Covers: `story:7-77`, `story:7-100`, `error:plugin_protocol_unsupported`
#[rstest]
#[case::a_newer_minor(version(0, 2))]
#[case::a_newer_major(version(1, 0))]
#[case::an_older_version(version(0, 0))]
fn a_hello_in_a_version_the_engine_does_not_speak_is_refused_with_plugin_protocol_unsupported(
    #[case] found: ProtocolVersion,
) {
    let hello = PluginHelloResult {
        protocol_version: found,
        ..matching()
    };

    let refused = check_hello(PLUGIN_PROTOCOL, &approved(), &hello).unwrap_err();

    assert_eq!(
        (refused.code(), refused),
        (
            ErrorCode::PLUGIN_PROTOCOL_UNSUPPORTED,
            HelloRefusal::ProtocolUnsupported {
                found,
                engine: PLUGIN_PROTOCOL
            }
        )
    );
}

/// Covers: `story:7-77`
#[rstest]
#[case::the_same(range(version(0, 1), version(0, 3)), Some(version(0, 3)))]
#[case::overlapping(range(version(0, 2), version(0, 5)), Some(version(0, 3)))]
#[case::within(range(version(0, 2), version(0, 2)), Some(version(0, 2)))]
#[case::touching(range(version(0, 0), version(0, 1)), Some(version(0, 1)))]
#[case::newer(range(version(0, 4), version(1, 0)), None)]
#[case::older(range(version(0, 0), version(0, 0)), None)]
fn two_ranges_share_their_newest_common_version(
    #[case] other: PluginProtocolRange,
    #[case] shared: Option<ProtocolVersion>,
) {
    let ours = range(version(0, 1), version(0, 3));

    assert_eq!(
        (ours.newest_shared(other), other.newest_shared(ours)),
        (shared, shared)
    );
}

/// Covers: `story:7-77`
#[test]
fn hello_params_from_a_newer_engine_are_read_without_their_unknown_field() {
    let params: PluginHelloParams = serde_json::from_value(json!({
        "protocol": { "min": "0.1", "max": "0.2" },
        "product": "collie",
        "run_id": "checkout",
        "network_level": "proxy_tcp",
        "_meta": { "traceparent": "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01" },
        "added_in_a_minor": true,
    }))
    .unwrap();

    assert_eq!(
        (
            params.protocol,
            params.product,
            params.run_id.as_ref().map(RunId::as_str),
            params.network_level
        ),
        (
            range(version(0, 1), version(0, 2)),
            Product::Collie,
            Some("checkout"),
            NetworkLevel::ProxyTcp
        )
    );
}

/// Covers: `story:7-77`
#[test]
fn a_kind_or_a_stage_the_program_does_not_know_stays_a_value() {
    let hello: PluginHelloResult = serde_json::from_value(json!({
        "protocol_version": "0.1",
        "name": "crawl-sink",
        "version": "1.0.0",
        "kinds": [{ "kind": "sink", "capabilities": ["write"] }],
        "hook_stages": ["request_ended"],
    }))
    .unwrap();

    assert_eq!(
        (
            hello.kinds[0].kind.as_str(),
            hello
                .hook_stages
                .iter()
                .map(HookStageName::as_str)
                .collect::<Vec<_>>(),
            hello.network_level,
            serde_json::to_value(&hello).unwrap()["kinds"].clone(),
        ),
        (
            "sink",
            vec!["request_ended"],
            NetworkLevel::None,
            json!([{ "kind": "sink", "capabilities": ["write"] }]),
        )
    );
}

#[rstest]
#[case::empty("")]
#[case::upper("Hook")]
#[case::dash("plugin-kind")]
#[case::leading_digit("1kind")]
#[case::leading_underscore("_kind")]
fn empty_or_non_snake_case_plugin_kind_and_hook_stage_are_refused(#[case] raw: &str) {
    assert_eq!(PluginKindName::new(raw), None);
    assert!(serde_json::from_value::<PluginKindName>(json!(raw)).is_err());
    assert_eq!(HookStageName::new(raw), None);
    assert!(serde_json::from_value::<HookStageName>(json!(raw)).is_err());
}

#[test]
fn check_hello_verifies_declared_extractor_content_types_against_manifest() {
    let manifest = PluginManifest::read(
        json!({
            "manifest_version": "0.1",
            "name": "pdf-extractor",
            "version": "1.0.0",
            "kinds": ["extract"],
            "content_types": ["application/pdf"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "pdf-extractor",
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let matching_hello = PluginHelloResult {
        protocol_version: version(0, 1),
        name: "pdf-extractor".to_owned(),
        version: "1.0.0".to_owned(),
        kinds: vec![DeclaredKind {
            kind: PluginKindName::EXTRACT,
            capabilities: Vec::new(),
        }],
        hook_stages: BTreeSet::new(),
        content_types: BTreeSet::from(["application/pdf".to_owned()]),
        network_level: NetworkLevel::None,
    };
    assert_eq!(
        check_hello(PLUGIN_PROTOCOL, &manifest, &matching_hello),
        Ok(())
    );

    let missing_types_hello = PluginHelloResult {
        content_types: BTreeSet::new(),
        ..matching_hello.clone()
    };
    assert_eq!(
        check_hello(PLUGIN_PROTOCOL, &manifest, &missing_types_hello),
        Err(HelloRefusal::ManifestMismatch {
            field: ManifestField::ContentTypes,
        })
    );

    let conflicting_types_hello = PluginHelloResult {
        content_types: BTreeSet::from(["text/html".to_owned()]),
        ..matching_hello
    };
    assert_eq!(
        check_hello(PLUGIN_PROTOCOL, &manifest, &conflicting_types_hello),
        Err(HelloRefusal::ManifestMismatch {
            field: ManifestField::ContentTypes,
        })
    );
}

#[test]
fn challenge_solve_result_supports_needs_human_and_denies_unknown_fields() {
    use super::kinds::{ChallengeSolveParams, ChallengeSolveResult};

    let needs_human_only: ChallengeSolveResult =
        serde_json::from_value(json!({ "needs_human": true })).unwrap();
    assert_eq!(
        needs_human_only,
        ChallengeSolveResult {
            solved: false,
            token: None,
            needs_human: true,
            reason: None,
        }
    );
    assert_eq!(
        serde_json::to_value(&needs_human_only).unwrap(),
        json!({ "solved": false, "needs_human": true })
    );

    let with_reason: ChallengeSolveResult = serde_json::from_value(json!({
        "solved": false,
        "needs_human": true,
        "reason": "interactive verification required"
    }))
    .unwrap();
    assert_eq!(
        with_reason.reason.as_deref(),
        Some("interactive verification required")
    );

    let solved: ChallengeSolveResult =
        serde_json::from_value(json!({ "solved": true, "token": "tok-1" })).unwrap();
    assert!(solved.solved);
    assert!(!solved.needs_human);
    assert_eq!(solved.token.as_deref(), Some("tok-1"));
    assert_eq!(
        serde_json::to_value(&solved).unwrap(),
        json!({ "solved": true, "token": "tok-1" })
    );

    assert!(
        serde_json::from_value::<ChallengeSolveResult>(json!({
            "solved": false,
            "unexpected": 1
        }))
        .is_err()
    );

    let params: ChallengeSolveParams = serde_json::from_value(json!({
        "url": "https://example.test/challenge",
        "kind": "challenge",
        "session_id": "sess-1",
        "page_id": "page-1",
        "handler": "custom"
    }))
    .unwrap();
    assert_eq!(params.session_id.as_deref(), Some("sess-1"));
    assert_eq!(params.page_id.as_deref(), Some("page-1"));

    let legacy_params: ChallengeSolveParams = serde_json::from_value(json!({
        "url": "https://example.test/challenge",
        "kind": "challenge"
    }))
    .unwrap();
    assert_eq!(legacy_params.session_id, None);
    assert_eq!(legacy_params.page_id, None);
}
