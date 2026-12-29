#![expect(
    clippy::disallowed_methods,
    reason = "unit tests create temporary project directories and files synchronously"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use goodfetch_collie_client::{ConnectTimeout, ErrorCode};
use goodfetch_engine::Channel;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{
    NOT_IN_PRODUCT, PROTOCOL_VERSION_UNSUPPORTED, ProductVersion,
};
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
use goodfetch_protocol::settings::{SettingsLayer, TOKEN_VARIABLE, URL_VARIABLE};
use rstest::rstest;
use serde_json::{Map, json};

use super::*;

fn env_of(pairs: &[(&str, &str)]) -> BTreeMap<OsString, OsString> {
    pairs
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect()
}

#[test]
fn validated_remote_from_environment_validates_url_token_and_ssl_cert_file() {
    let empty = env_of(&[]);
    assert!(ValidatedRemote::from_environment(&empty).unwrap().is_none());

    let bad_url = env_of(&[(URL_VARIABLE, "http://127.0.0.1:7878")]);
    assert!(matches!(
        ValidatedRemote::from_environment(&bad_url),
        Err(RemoteValidationError::InvalidUrl {
            source: URL_VARIABLE,
            ..
        })
    ));

    // Malformed URL is rejected even when GOODFETCH_TOKEN is also missing.
    let bad_url_no_token = env_of(&[(URL_VARIABLE, "ws://example.com:7878")]);
    assert!(matches!(
        ValidatedRemote::from_environment(&bad_url_no_token),
        Err(RemoteValidationError::InvalidUrl { .. })
    ));

    let missing_token = env_of(&[(URL_VARIABLE, "ws://127.0.0.1:7878")]);
    assert_eq!(
        ValidatedRemote::from_environment(&missing_token).unwrap_err(),
        RemoteValidationError::MissingToken
    );

    let valid = env_of(&[
        (URL_VARIABLE, "wss://daemon.example:8443"),
        (TOKEN_VARIABLE, "secret-tok"),
        ("SSL_CERT_FILE", "/etc/ssl/custom-ca.pem"),
    ]);
    let remote = ValidatedRemote::from_environment(&valid)
        .unwrap()
        .expect("validated remote");
    assert_eq!(remote.url, "wss://daemon.example:8443");
    assert_eq!(remote.exposed.host, "daemon.example");
    assert_eq!(remote.exposed.port, 8443);
    assert!(remote.exposed.tls);
    assert_eq!(
        remote.exposed.ca_file,
        Some(PathBuf::from("/etc/ssl/custom-ca.pem"))
    );
    assert_eq!(remote.token.expose(), "secret-tok");
    assert!(matches!(remote.endpoint(), Endpoint::Exposed(ref e) if e.tls && e.port == 8443));

    #[cfg(feature = "executable")]
    {
        let plain_env = env_of(&[
            (URL_VARIABLE, "ws://127.0.0.1:7878"),
            (TOKEN_VARIABLE, "secret-tok"),
        ]);
        let plain = ValidatedRemote::from_environment(&plain_env)
            .unwrap()
            .expect("loopback plain remote");
        assert_eq!(
            plain.plain_tcp_addr().unwrap(),
            SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 7878)
        );
    }
}

#[test]
fn discover_with_policy_enforces_surface_auto_start_and_remote_precedence() {
    let empty = env_of(&[]);

    // Linked SDK (Forbidden) never invokes auto-start.
    let mut started = false;
    let found = discover_with_policy::<&str, String>(
        DiscoveryPolicy {
            auto_start: AutoStartPolicy::Forbidden,
            check_remote_env: true,
        },
        &empty,
        |err| format!("{err:?}"),
        || Ok(None),
        || {
            started = true;
            Ok("started")
        },
    )
    .unwrap();
    assert!(found.is_none());
    assert!(!started);

    // Executable ExistingOnly never invokes auto-start.
    let found = discover_with_policy::<&str, String>(
        DiscoveryPolicy {
            auto_start: AutoStartPolicy::ExistingOnly,
            check_remote_env: true,
        },
        &empty,
        |err| format!("{err:?}"),
        || Ok(None),
        || {
            started = true;
            Ok("started")
        },
    )
    .unwrap();
    assert!(found.is_none());
    assert!(!started);

    // Executable StartIfMissing starts local Daemon when none runs.
    let found = discover_with_policy::<&str, String>(
        DiscoveryPolicy {
            auto_start: AutoStartPolicy::StartIfMissing,
            check_remote_env: true,
        },
        &empty,
        |err| format!("{err:?}"),
        || Ok(None),
        || {
            started = true;
            Ok("started")
        },
    )
    .unwrap();
    assert!(matches!(found, Some(DiscoveredDaemon::Local("started"))));
    assert!(started);

    // Configured remote Daemon wins and never invokes local lookup or start.
    let remote_env = env_of(&[
        (URL_VARIABLE, "ws://127.0.0.1:7878"),
        (TOKEN_VARIABLE, "tok"),
    ]);
    let mut find_called = false;
    let mut start_called = false;
    let found = discover_with_policy::<&str, String>(
        DiscoveryPolicy {
            auto_start: AutoStartPolicy::StartIfMissing,
            check_remote_env: true,
        },
        &remote_env,
        |err| format!("{err:?}"),
        || {
            find_called = true;
            Ok(Some("local"))
        },
        || {
            start_called = true;
            Ok("started")
        },
    )
    .unwrap();
    assert!(matches!(found, Some(DiscoveredDaemon::Remote(_))));
    assert!(!find_called && !start_called);
}

#[rstest]
#[case::zero(
    "version = \"0.1\"\n\n[settings.timeout]\nconnect = 0\n",
    ErrorCode::SETTING_INVALID
)]
#[case::string(
    "version = \"0.1\"\n\n[settings.timeout]\nconnect = \"30s\"\n",
    ErrorCode::SETTING_INVALID
)]
#[case::float(
    "version = \"0.1\"\n\n[settings.timeout]\nconnect = 1.5\n",
    ErrorCode::SETTING_INVALID
)]
#[case::malformed_toml("this is = [not valid toml", ErrorCode::SETTING_INVALID)]
#[case::unsupported_format_version(
    "version = \"99.0\"\n\n[settings.timeout]\nconnect = 500\n",
    ErrorCode::FORMAT_VERSION_UNSUPPORTED
)]
fn project_and_timeout_validation_rejects_invalid_files(
    #[case] contents: &str,
    #[case] expected_code: ErrorCode,
) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("goodfetch.toml"), contents).unwrap();

    let result = read_project_from_dir(Ok(dir.path().to_path_buf())).and_then(|project| {
        resolve_connect_timeout_with_project(ConnectTimeout::default(), project.as_ref())
    });

    let err = result.expect_err("invalid goodfetch.toml must fail");
    assert_eq!(err.code(), expected_code, "{err:?}");
}

#[test]
fn read_project_from_dir_rejects_unreadable_working_directory() {
    let err = read_project_from_dir(Err(io::Error::new(
        io::ErrorKind::NotFound,
        "working directory removed",
    )))
    .expect_err("unreadable cwd must fail");
    assert_eq!(err.code(), ErrorCode::SETTING_INVALID);
    let details: SettingInvalidDetails = err.details().expect("setting_invalid details");
    assert_eq!(details.layer, Some(SettingsLayer::ProjectConfiguration));
}

#[test]
fn read_project_from_dir_rejects_unreadable_project_path() {
    let dir = tempfile::tempdir().unwrap();
    // Invalid UTF-8 bytes make `goodfetch.toml` unreadable as UTF-8 TOML on every OS.
    std::fs::write(dir.path().join("goodfetch.toml"), [0xff_u8, 0xfe]).unwrap();
    let err = read_project_from_dir(Ok(dir.path().to_path_buf()))
        .expect_err("unreadable goodfetch.toml must fail");
    assert_eq!(err.code(), ErrorCode::SETTING_INVALID);

    // Explicitly naming a directory as a project file also fails with setting_invalid.
    let err =
        read_project_named(dir.path()).expect_err("directory named as project file must fail");
    assert_eq!(err.code(), ErrorCode::SETTING_INVALID);
}

#[test]
fn refusal_classification_and_surface_fix_enrichment_match_adr_0098() {
    let mut details = Map::new();
    details.insert("handover".to_owned(), json!(true));
    details.insert("fix".to_owned(), json!("Base fix."));
    let handover_obj = ErrorObject {
        code: -32000,
        message: "refused".to_owned(),
        data: ErrorData {
            code: PROTOCOL_VERSION_UNSUPPORTED.name.to_owned(),
            retryable: false,
            details,
        },
    };
    assert_eq!(
        classify_refusal_object(&handover_obj),
        Some(DaemonRefusalKind::Handover)
    );

    let mut non_handover = handover_obj.clone();
    non_handover
        .data
        .details
        .insert("handover".to_owned(), json!(false));
    non_handover.data.code = NOT_IN_PRODUCT.name.to_owned();
    assert_eq!(
        classify_refusal_object(&non_handover),
        Some(DaemonRefusalKind::NonHandover)
    );

    let version = ProductVersion::parse("0.1.0").unwrap();
    let linked_fix = enrich_refusal_fix(
        "Base fix.",
        RefusalSurface::Linked {
            product: Product::Collie,
            version: &version,
        },
    );
    assert!(linked_fix.contains("Base fix."), "{linked_fix}");
    assert!(linked_fix.contains("cargo install"), "{linked_fix}");
    assert!(linked_fix.contains("daemon restart"), "{linked_fix}");

    enrich_refusal_object(
        &mut non_handover,
        RefusalSurface::Executable {
            product: Product::Collie,
            version: &version,
            executable: Path::new("/usr/local/bin/goodfetch-collie"),
            channel: Channel::CratesIo,
            would_be_pick: true,
        },
    );
    let exe_fix = non_handover.data.details["fix"].as_str().unwrap();
    assert!(exe_fix.contains("Base fix."), "{exe_fix}");
    assert!(
        exe_fix.contains("/usr/local/bin/goodfetch-collie daemon restart"),
        "{exe_fix}"
    );
}

#[cfg(feature = "executable")]
#[test]
fn resolve_mcp_connect_timeout_defaults_and_reads_project() {
    let dir = tempfile::tempdir().unwrap();
    let default_timeout = resolve_mcp_connect_timeout(None, Ok(dir.path().to_path_buf())).unwrap();
    assert_eq!(default_timeout.remaining(), Some(Duration::from_secs(30)));

    std::fs::write(
        dir.path().join("goodfetch.toml"),
        "version = \"0.1\"\n\n[settings.timeout]\nconnect = 450\n",
    )
    .unwrap();
    let project_timeout = resolve_mcp_connect_timeout(None, Ok(dir.path().to_path_buf())).unwrap();
    assert_eq!(
        project_timeout,
        ConnectTimeout::project(Duration::from_millis(450))
    );
}
