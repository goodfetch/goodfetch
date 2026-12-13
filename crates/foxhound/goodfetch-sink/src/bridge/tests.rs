//! Unit tests for Bridge Sinks (ADRs 0026, 0033 and 0127; issue 1134):
//! - ADR 0127 translation table with one named case per known runtime failure
//!   (rootful -> `confinement_unavailable`) plus an unknown failure ->
//!   `sink_unavailable`;
//! - Operator policy digest-pinned image admission and `needs_secret_value`
//!   credential release + Audit log recording + redaction;
//! - Confined container launch arguments and Airbyte/Singer JSONL framing.
#![expect(
    clippy::disallowed_methods,
    reason = "unit tests run on a Tokio current-thread runtime"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_engine::audit::AuditLog;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::Home;
use goodfetch_engine::mask::{Masks, Reach, Redaction, Scope};
use goodfetch_engine::secrets::{Carried, Keychain, Secrets};
use goodfetch_engine::settings::{Layers, Policy, Values, resolve};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound::sink::{SINK_UNAVAILABLE, WriteMode};
use goodfetch_protocol::plugin::CONFINEMENT_UNAVAILABLE;
use goodfetch_protocol::plugin::approvals::{
    PLUGIN_NOT_ALLOWED, PLUGIN_PERMISSION_DENIED, PLUGIN_SECRET_VALUE_RELEASED,
};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::{Map, Value, json};

use super::launcher::{
    ContainerInvocation, HostOs, PartyText, ReadOnlyMount, RuntimeFailure, RuntimeKind,
    build_run_args, translate_info_error, translate_run_exit_code, translate_spawn_error,
    verify_rootless_info,
};
use super::protocol::{
    AirbyteCheckOutcome, AirbyteWriteOutcome, DELIVERY_ID_FIELD, RUN_EPOCH_FIELD, airbyte_catalog,
    encode_airbyte_batch, encode_singer_batch, parse_airbyte_check, parse_airbyte_write,
    singer_state_confirmed,
};
use super::{ImageRef, admit_bridge_sink, release_bridge_config};
use crate::contract::{Batch, Delivered, RunCopy};

const VALID_DIGEST: &str =
    "sha256:0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";
const VALID_IMAGE: &str = "airbyte/destination-postgres@sha256:0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";
const OTHER_DIGEST: &str =
    "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CANARY_PASSWORD: &str = "bridge-canary-password-42";

/// ADR 0127 translation table: one named case per known container runtime
/// failure (the rootful one giving `confinement_unavailable`) plus an unknown
/// failure giving `sink_unavailable`.
///
/// Covers: story:7-214
#[rstest]
#[case::runtime_absent(
    translate_spawn_error(
        &io::Error::new(io::ErrorKind::NotFound, "podman: No such file or directory"),
        &Masks::default(),
    ),
    "runtime_absent",
    SINK_UNAVAILABLE.name,
)]
#[case::runtime_unreachable(
    translate_info_error(
        RuntimeKind::Docker,
        "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?",
        &Masks::default(),
    ),
    "runtime_unreachable",
    SINK_UNAVAILABLE.name,
)]
#[case::rootful_runtime(
    verify_rootless_info(
        RuntimeKind::Podman,
        HostOs::Linux,
        r#"{"host":{"security":{"rootless":false}}}"#,
        &Masks::default(),
    ).unwrap_err(),
    "rootful_runtime",
    CONFINEMENT_UNAVAILABLE.name,
)]
#[case::image_absent(
    translate_run_exit_code(
        RuntimeKind::Podman,
        VALID_IMAGE,
        Some(125),
        "Error: airbyte/destination-postgres@sha256:0f1e: image not known",
        &Masks::default(),
    ),
    "image_absent",
    SINK_UNAVAILABLE.name,
)]
#[case::start_failure(
    translate_run_exit_code(
        RuntimeKind::Podman,
        VALID_IMAGE,
        Some(126),
        "Error: crun: OCI runtime create failed: executable file not found in $PATH",
        &Masks::default(),
    ),
    "start_failure",
    SINK_UNAVAILABLE.name,
)]
#[case::container_exit(
    translate_run_exit_code(
        RuntimeKind::Podman,
        VALID_IMAGE,
        Some(1),
        "Traceback (most recent call last): connection error",
        &Masks::default(),
    ),
    "container_exit",
    SINK_UNAVAILABLE.name,
)]
#[case::unrecognized_unknown_failure(
    translate_run_exit_code(
        RuntimeKind::Podman,
        VALID_IMAGE,
        Some(42),
        "completely novel container runtime diagnostic from a future release",
        &Masks::default(),
    ),
    "unrecognized",
    SINK_UNAVAILABLE.name,
)]
fn runtime_failure_translation_table(
    #[case] failure: RuntimeFailure,
    #[case] expected_variant: &str,
    #[case] expected_code: &str,
) {
    let actual_variant = match &failure {
        RuntimeFailure::RuntimeAbsent(_) => "runtime_absent",
        RuntimeFailure::RuntimeUnreachable(_) => "runtime_unreachable",
        RuntimeFailure::RootfulRuntime { .. } => "rootful_runtime",
        RuntimeFailure::ImageAbsent { .. } => "image_absent",
        RuntimeFailure::StartFailure(_) => "start_failure",
        RuntimeFailure::ContainerExit { .. } => "container_exit",
        RuntimeFailure::Unrecognized(_) => "unrecognized",
    };
    assert_eq!(actual_variant, expected_variant, "failure={failure:?}");
    let call_error = failure.into_call_error("warehouse");
    assert_eq!(call_error.code(), expected_code);
}

#[test]
fn party_text_redacts_secrets_on_display_and_debug() {
    let masks = Masks::new();
    let run_mask = masks.for_run(Redaction::On);
    let secret = "gf-secret-canary-bridge-9876543210";
    run_mask.join("BRIDGE_SECRET", &SecretString::from(secret), Reach::Value);
    let text = PartyText::new(format!("runtime failed with {secret}"), masks);
    let displayed = format!("{text}");
    let debugged = format!("{text:?}");
    assert!(!displayed.contains(secret), "{displayed}");
    assert!(!debugged.contains(secret), "{debugged}");
}

/// Covers: story:7-214
#[rstest]
#[case::linux_podman_rootless(
    RuntimeKind::Podman,
    HostOs::Linux,
    r#"{"host":{"security":{"rootless":true}}}"#,
    true
)]
#[case::linux_podman_rootful(
    RuntimeKind::Podman,
    HostOs::Linux,
    r#"{"host":{"security":{"rootless":false}}}"#,
    false
)]
#[case::linux_docker_rootless_security_opt(
    RuntimeKind::Docker,
    HostOs::Linux,
    r#"{"SecurityOptions":["name=seccomp,profile=builtin","name=rootless"]}"#,
    true
)]
#[case::linux_docker_rootful(
    RuntimeKind::Docker,
    HostOs::Linux,
    r#"{"SecurityOptions":["name=seccomp,profile=builtin"]}"#,
    false
)]
#[case::desktop_docker_desktop(
    RuntimeKind::Docker,
    HostOs::DesktopVm,
    r#"{"OperatingSystem":"Docker Desktop","SecurityOptions":[]}"#,
    true
)]
#[case::desktop_podman_machine(
    RuntimeKind::Podman,
    HostOs::DesktopVm,
    r#"{"host":{"remoteSocket":{"exists":true},"security":{"rootless":false}}}"#,
    true
)]
fn verify_rootless_runtime_matrix(
    #[case] kind: RuntimeKind,
    #[case] host_os: HostOs,
    #[case] json_text: &str,
    #[case] allowed: bool,
) {
    let result = verify_rootless_info(kind, host_os, json_text, &Masks::default());
    assert_eq!(result.is_ok(), allowed, "{result:?}");
    if !allowed {
        assert!(matches!(result, Err(RuntimeFailure::RootfulRuntime { .. })));
    }
}

/// Covers: story:7-214
#[rstest]
#[case::valid_digest(VALID_IMAGE, true)]
#[case::tag_only("airbyte/destination-postgres:latest", false)]
#[case::no_digest("airbyte/destination-postgres", false)]
#[case::short_digest("airbyte/destination-postgres@sha256:0f1e2d", false)]
#[case::uppercase_digest(
    "airbyte/destination-postgres@sha256:0F1E2D3C4B5A69788796A5B4C3D2E1F00F1E2D3C4B5A69788796A5B4C3D2E1F0",
    false
)]
#[case::leading_dash(
    "-airbyte/destination-postgres@sha256:0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0",
    false
)]
#[case::empty("", false)]
fn image_ref_requires_exact_sha256_digest(#[case] raw: &str, #[case] valid: bool) {
    let parsed = ImageRef::parse(raw);
    assert_eq!(parsed.is_ok(), valid, "{parsed:?}");
    if let Ok(image) = parsed {
        assert_eq!(image.digest(), VALID_DIGEST);
    }
}

fn resolved_policy(plugins_entry: &Value) -> goodfetch_engine::settings::Resolved {
    let map: Map<String, Value> = json!({ "plugins": { "warehouse": plugins_entry } })
        .as_object()
        .cloned()
        .expect("object");
    let layers = Layers {
        operator_policy: Policy {
            settings: Values::read(SettingsLayer::OperatorPolicy, &map, Product::Foxhound)
                .expect("valid operator policy"),
            ..Policy::default()
        },
        ..Layers::default()
    };
    resolve(&layers, Product::Foxhound, Product::Foxhound).expect("policy resolves")
}

/// Covers: story:7-214, story:7-215
#[test]
fn operator_policy_enforces_digest_pin_and_needs_secret_value() {
    let image = ImageRef::parse(VALID_IMAGE).expect("valid image");
    let secrets = vec!["env:AIRBYTE_CONFIG".to_owned()];

    // Unapproved image is refused with plugin_not_allowed.
    let unapproved = resolved_policy(&json!({}));
    let err = admit_bridge_sink("warehouse", &image, &secrets, &unapproved).unwrap_err();
    assert_eq!(err.code(), PLUGIN_NOT_ALLOWED.name);

    // Mismatched digest is refused with plugin_not_allowed.
    let wrong_digest = resolved_policy(&json!({
        "allow": true,
        "digest": OTHER_DIGEST,
        "approved": {
            "bridge_sinks": [VALID_IMAGE],
            "secret_values": ["env:AIRBYTE_CONFIG"],
        }
    }));
    let err = admit_bridge_sink("warehouse", &image, &secrets, &wrong_digest).unwrap_err();
    assert_eq!(err.code(), PLUGIN_NOT_ALLOWED.name);

    // Allowed without bridge_sinks image approval is refused with plugin_permission_denied.
    let missing_bridge_approval = resolved_policy(&json!({
        "allow": true,
        "digest": VALID_DIGEST,
        "approved": {
            "secret_values": ["env:AIRBYTE_CONFIG"],
        }
    }));
    let err =
        admit_bridge_sink("warehouse", &image, &secrets, &missing_bridge_approval).unwrap_err();
    assert_eq!(err.code(), PLUGIN_PERMISSION_DENIED.name);

    // Approved image without needs_secret_value is refused with plugin_permission_denied.
    let missing_secret_approval = resolved_policy(&json!({
        "allow": true,
        "digest": VALID_DIGEST,
        "approved": {
            "bridge_sinks": [VALID_IMAGE],
        }
    }));
    let err =
        admit_bridge_sink("warehouse", &image, &secrets, &missing_secret_approval).unwrap_err();
    assert_eq!(err.code(), PLUGIN_PERMISSION_DENIED.name);

    // Full Operator policy approval succeeds.
    let approved = resolved_policy(&json!({
        "allow": true,
        "digest": VALID_DIGEST,
        "approved": {
            "bridge_sinks": [VALID_IMAGE],
            "secret_values": ["env:AIRBYTE_CONFIG"],
        }
    }));
    admit_bridge_sink("warehouse", &image, &secrets, &approved).expect("approved bridge sink");
}

/// Covers: story:7-215
#[test]
fn credential_release_audits_secret_value_and_masks_value() {
    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let audit = Arc::new(AuditLog::of(&home, None, Arc::clone(&owner)));
    let resolved = resolved_policy(&json!({
        "allow": true,
        "digest": VALID_DIGEST,
        "approved": {
            "bridge_sinks": [VALID_IMAGE],
            "secret_values": ["env:AIRBYTE_CONFIG"],
        }
    }));
    let secret_val = format!(r#"{{"host":"db.example","password":"{CANARY_PASSWORD}"}}"#);
    let run_id = RunId::parse("run_bridge_test_1").expect("run id");

    goodfetch_test_support::runtime().block_on(async {
        let run_secrets = Secrets::new(
            Carried {
                environment: BTreeMap::from([(
                    OsString::from("AIRBYTE_CONFIG"),
                    OsString::from(secret_val.as_str()),
                )]),
                keychain: Keychain::absent(),
                home,
                entropy: Entropy::seeded(env.seed()),
            },
            Arc::clone(&audit),
            Arc::clone(&owner),
            Clock::paused(env.start_time()),
        )
        .for_run_under(&resolved, Duration::from_secs(30), Redaction::On);

        let released = release_bridge_config(
            "warehouse",
            "env:AIRBYTE_CONFIG",
            &run_secrets,
            Some(&run_id),
            SettingsLayer::Run,
        )
        .await
        .expect("secret released");
        assert_eq!(released.expose_secret(), secret_val);

        // The released value joined the Run's redaction masks.
        let leaked = format!("leaked: {secret_val}");
        let redacted = run_secrets.mask().masks().apply(&leaked, Scope::Kept);
        assert!(!redacted.contains(CANARY_PASSWORD), "{redacted}");
    });

    // The Audit log recorded `plugin_secret_value_released` without the secret value.
    let entries: Vec<_> = audit
        .export()
        .expect("audit export")
        .into_iter()
        .map(|exported| exported.entry)
        .collect();
    let released_entries: Vec<_> = entries
        .iter()
        .filter(|entry| entry.kind == PLUGIN_SECRET_VALUE_RELEASED.name)
        .collect();
    assert_eq!(released_entries.len(), 1, "{entries:?}");
    assert_eq!(
        released_entries[0].details["reference"],
        json!("env:AIRBYTE_CONFIG")
    );
    assert!(!format!("{entries:?}").contains(CANARY_PASSWORD));
}

/// Covers: story:7-214
#[test]
fn build_run_args_enforces_every_confinement_flag() {
    let args = build_run_args(&ContainerInvocation {
        image: VALID_IMAGE.to_owned(),
        mounts: vec![ReadOnlyMount {
            source: PathBuf::from("/tmp/cfg/config.json"),
            destination: "/goodfetch/config.json".to_owned(),
        }],
        container_args: vec![
            "check".to_owned(),
            "--config".to_owned(),
            "/goodfetch/config.json".to_owned(),
        ],
        offline: true,
    });
    assert!(args.contains(&"--read-only".to_owned()), "{args:?}");
    assert!(args.contains(&"--cap-drop=ALL".to_owned()), "{args:?}");
    assert!(
        args.contains(&"--security-opt=no-new-privileges".to_owned()),
        "{args:?}"
    );
    assert!(args.contains(&"--pull=never".to_owned()), "{args:?}");
    assert!(
        args.iter()
            .any(|arg| arg.contains("destination=/goodfetch/config.json,readonly")),
        "{args:?}"
    );
    // Never disables seccomp, never publishes incoming ports, never uses host networking.
    assert!(
        !args.iter().any(|arg| arg.contains("seccomp=unconfined")),
        "{args:?}"
    );
    assert!(
        !args
            .iter()
            .any(|arg| arg == "-p" || arg == "-P" || arg.starts_with("--publish")),
        "{args:?}"
    );
    assert!(
        !args.iter().any(|arg| arg.contains("network=host")),
        "{args:?}"
    );
}

#[test]
fn airbyte_and_singer_protocol_framing_carries_delivery_id_and_run_epoch() {
    let delivered = Delivered::new(
        "run_bridge_1",
        "warehouse",
        "products",
        1,
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        json!({ "sku": "A1", "price": 19 }),
    );
    let expected_delivery_id = delivered.delivery_id.as_str().to_owned();
    let batch = Batch {
        run: RunCopy {
            run_id: "run_bridge_1".to_owned(),
            run_epoch: 7,
        },
        dataset: "products".to_owned(),
        declared_schema: None,
        records: std::sync::Arc::from([delivered]),
    };

    let catalog = airbyte_catalog("products", WriteMode::Upsert, Some(&["sku".to_owned()]));
    assert_eq!(
        catalog["streams"][0]["destination_sync_mode"],
        json!("append_dedup")
    );
    assert_eq!(
        catalog["streams"][0]["primary_key"],
        json!([[DELIVERY_ID_FIELD], ["sku"]])
    );

    let airbyte = encode_airbyte_batch(&batch);
    let lines: Vec<Value> = airbyte
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["type"], json!("RECORD"));
    assert_eq!(
        lines[0]["record"]["data"][DELIVERY_ID_FIELD],
        json!(expected_delivery_id)
    );
    assert_eq!(lines[0]["record"]["data"][RUN_EPOCH_FIELD], json!(7));
    assert_eq!(lines[1]["type"], json!("STATE"));

    assert_eq!(
        parse_airbyte_check(
            r#"{"type":"CONNECTION_STATUS","connectionStatus":{"status":"SUCCEEDED"}}"#
        ),
        AirbyteCheckOutcome::Succeeded
    );
    assert_eq!(
        parse_airbyte_write(r#"{"type":"STATE","state":{"type":"GLOBAL","data":{}}}"#),
        AirbyteWriteOutcome::StateConfirmed
    );
    assert!(matches!(
        parse_airbyte_write(
            r#"{"type":"TRACE","trace":{"type":"ERROR","error":{"message":"boom"}}}"#
        ),
        AirbyteWriteOutcome::ErrorTrace(msg) if msg == "boom"
    ));

    let singer = encode_singer_batch(&batch, Some(&["sku".to_owned()]));
    let s_lines: Vec<Value> = singer
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(s_lines.len(), 3);
    assert_eq!(s_lines[0]["type"], json!("SCHEMA"));
    assert_eq!(s_lines[1]["type"], json!("RECORD"));
    assert_eq!(
        s_lines[1]["record"][DELIVERY_ID_FIELD],
        json!(expected_delivery_id)
    );
    assert_eq!(s_lines[2]["type"], json!("STATE"));
    assert!(singer_state_confirmed(
        &format!(r#"{{"delivery_id":"{expected_delivery_id}","run_epoch":7}}"#),
        Some(&expected_delivery_id)
    ));
}

#[test]
fn bridge_sink_protocol_error_redacts_secrets_and_unrecognized_arg_is_container_exit() {
    let masks = Masks::new();
    let run_mask = masks.for_run(Redaction::On);
    run_mask.join(
        "bridge_secret",
        &SecretString::from(CANARY_PASSWORD),
        Reach::Value,
    );
    let err = super::BridgeSinkError::Protocol(PartyText::new(
        format!("destination failed with password={CANARY_PASSWORD}"),
        masks.clone(),
    ));
    assert!(!err.to_string().contains(CANARY_PASSWORD), "{err}");
    assert!(!format!("{err:?}").contains(CANARY_PASSWORD), "{err:?}");

    // A container application error whose text contains "unrecognized" classifies as
    // ContainerExit, not RuntimeFailure::Unrecognized.
    let classified = translate_run_exit_code(
        RuntimeKind::Podman,
        VALID_IMAGE,
        Some(2),
        "Error: unrecognized argument --foo",
        &masks,
    );
    assert!(
        matches!(
            classified,
            RuntimeFailure::ContainerExit {
                status: Some(2),
                ..
            }
        ),
        "expected ContainerExit, got {classified:?}"
    );
}

#[test]
fn private_config_dir_writes_catalog_repeatedly_without_eacces() {
    let base = tempfile::tempdir().unwrap();
    let dir = super::PrivateConfigDir::create(
        base.path(),
        "warehouse",
        &SecretString::from(r#"{"ok":true}"#),
    )
    .expect("create private config dir");
    let first = dir
        .write_catalog(r#"{"streams":[{"stream":{"name":"a"}}]}"#)
        .expect("first catalog write succeeds");
    let second = dir
        .write_catalog(r#"{"streams":[{"stream":{"name":"b"}}]}"#)
        .expect("second catalog write replaces 0444 catalog.json without EACCES");
    assert_eq!(first, second);
    assert!(std::fs::read_to_string(&second).unwrap().contains(r#""b""#));
}

mod bridge_messages_fuzz {
    goodfetch_test_support::fuzz_replay!(
        super::super::fuzz_bridge_messages,
        "fuzz/bridge_messages"
    );
}
