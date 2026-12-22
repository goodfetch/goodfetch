//! A linked connection whose `hello` needs a Product its engine does not
//! contain, as a Foxhound program that met a Collie engine would: the
//! engine refuses it at connect with `not_in_product` (ADRs 0087, 0090 and
//! 0095). A zero `max_listener_queue` is refused before the engine starts
//! (ADR 0081). A linked connection's close returns once its engine has stopped
//! (ADR 0078).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use goodfetch_collie_client::ErrorCode;
use goodfetch_engine::runs::ReportPart;
use goodfetch_engine::{Channel, Contribution};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::NotInProductDetails;
use goodfetch_protocol::run::RunReport;
use goodfetch_protocol::settings::SettingInvalidDetails;
use goodfetch_test_support::{TestEnv, real_time_runtime};
use rstest::rstest;

use super::{
    Composed, ConnectOptions, EnvironmentSource, HomePlatform, ProductConnection, home_for,
    home_in, version,
};
use crate::EngineChoice;

fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<OsString, OsString> {
    pairs
        .iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect()
}

/// Without `GOODFETCH_HOME`, `home_in()` resolves the OS data folder from the
/// passed environment map for both `Explicit` and `Inherited` sources rather
/// than leaking the host process's environment.
#[rstest]
#[case::explicit(EnvironmentSource::Explicit)]
#[case::inherited(EnvironmentSource::Inherited)]
fn home_in_reads_the_passed_environment_when_goodfetch_home_is_unset(
    #[case] source: EnvironmentSource,
) {
    let env = if cfg!(windows) {
        env_map(&[("APPDATA", r"C:\isolated\roaming")])
    } else if cfg!(target_os = "macos") {
        env_map(&[("HOME", "/isolated/home")])
    } else {
        env_map(&[("XDG_DATA_HOME", "/isolated/xdg")])
    };

    let expected = if cfg!(windows) {
        PathBuf::from(r"C:\isolated\roaming").join("goodfetch")
    } else if cfg!(target_os = "macos") {
        PathBuf::from("/isolated/home")
            .join("Library")
            .join("Application Support")
            .join("goodfetch")
    } else {
        PathBuf::from("/isolated/xdg").join("goodfetch")
    };

    let resolved = home_in(&env, source).expect("environment names a data folder");
    assert_eq!(resolved.root(), expected.as_path());
}

/// On Windows, when `GOODFETCH_HOME` is unset or empty, `APPDATA` (matched
/// case-insensitively) places the Goodfetch home at `<APPDATA>/goodfetch`
/// without consulting the host's `SHGetKnownFolderPath` fallback.
#[rstest]
#[case::uppercase_appdata(
    &[("APPDATA", r"C:\Users\ci\AppData\Roaming")],
    r"C:\Users\ci\AppData\Roaming",
)]
#[case::mixed_case_appdata(
    &[("AppData", r"C:\Users\ci\AppData\Roaming")],
    r"C:\Users\ci\AppData\Roaming",
)]
#[case::lowercase_appdata(
    &[("appdata", r"C:\Users\ci\AppData\Roaming")],
    r"C:\Users\ci\AppData\Roaming",
)]
#[case::empty_goodfetch_home_uses_appdata(
    &[("GOODFETCH_HOME", ""), ("AppData", r"C:\Users\ci\AppData\Roaming")],
    r"C:\Users\ci\AppData\Roaming",
)]
#[case::empty_exact_appdata_does_not_shadow_mixed_case(
    &[("APPDATA", ""), ("AppData", r"C:\Users\ci\AppData\Roaming")],
    r"C:\Users\ci\AppData\Roaming",
)]
#[case::empty_earlier_case_appdata_does_not_shadow_later_case(
    &[("AppData", ""), ("appdata", r"C:\Users\ci\AppData\Roaming")],
    r"C:\Users\ci\AppData\Roaming",
)]
#[case::exact_appdata_beats_other_case_when_non_empty(
    &[
        ("APPDATA", r"C:\Users\exact\AppData\Roaming"),
        ("AppData", r"C:\Users\mixed\AppData\Roaming"),
    ],
    r"C:\Users\exact\AppData\Roaming",
)]
fn windows_home_resolves_appdata_from_environment_before_os_fallback(
    #[case] pairs: &[(&str, &str)],
    #[case] expected_data_dir: &str,
) {
    let env = env_map(pairs);
    let resolved = home_for(&env, HomePlatform::Windows, || {
        panic!("OS fallback must not be consulted when APPDATA is present");
    })
    .expect("APPDATA resolves a Goodfetch home");

    assert_eq!(
        resolved.root(),
        PathBuf::from(expected_data_dir).join("goodfetch").as_path()
    );
    assert_eq!(resolved.browsers_path(), None);
}

/// On Windows, `GOODFETCH_HOME` takes precedence over `APPDATA`, and
/// `GOODFETCH_BROWSERS_PATH` is preserved alongside `APPDATA`.
#[test]
fn windows_home_prefers_goodfetch_home_and_preserves_browsers_path() {
    let explicit = env_map(&[
        ("GOODFETCH_HOME", r"C:\custom\goodfetch"),
        ("APPDATA", r"C:\Users\ci\AppData\Roaming"),
        ("GOODFETCH_BROWSERS_PATH", r"C:\custom\browsers"),
    ]);
    let resolved = home_for(&explicit, HomePlatform::Windows, || {
        panic!("OS fallback must not be consulted when GOODFETCH_HOME is set");
    })
    .expect("GOODFETCH_HOME resolves a Goodfetch home");
    assert_eq!(
        resolved.root(),
        PathBuf::from(r"C:\custom\goodfetch").as_path()
    );
    assert_eq!(
        resolved.browsers_path(),
        Some(PathBuf::from(r"C:\custom\browsers").as_path())
    );

    let from_appdata = env_map(&[
        ("AppData", r"C:\Users\ci\AppData\Roaming"),
        ("GOODFETCH_BROWSERS_PATH", r"C:\custom\browsers"),
    ]);
    let resolved = home_for(&from_appdata, HomePlatform::Windows, || {
        panic!("OS fallback must not be consulted when APPDATA is set");
    })
    .expect("APPDATA resolves a Goodfetch home");
    assert_eq!(
        resolved.root(),
        PathBuf::from(r"C:\Users\ci\AppData\Roaming")
            .join("goodfetch")
            .as_path()
    );
    assert_eq!(
        resolved.browsers_path(),
        Some(PathBuf::from(r"C:\custom\browsers").as_path())
    );
}

/// On Windows, an empty or absent `APPDATA` falls back to the OS data folder
/// (and returns `None` when that fallback also returns `None`).
#[rstest]
#[case::missing_appdata(&[("USERPROFILE", r"C:\Users\ci")])]
#[case::empty_uppercase_appdata(&[("APPDATA", "")])]
#[case::empty_mixed_case_appdata(&[("AppData", "")])]
#[case::all_appdata_variants_empty(&[("APPDATA", ""), ("AppData", ""), ("appdata", "")])]
fn windows_home_falls_back_when_appdata_is_absent_or_empty(#[case] pairs: &[(&str, &str)]) {
    let env = env_map(pairs);

    let with_fallback = home_for(&env, HomePlatform::Windows, || {
        Some(PathBuf::from(r"C:\Users\fallback\AppData\Roaming"))
    })
    .expect("fallback data folder resolves a Goodfetch home");
    assert_eq!(
        with_fallback.root(),
        PathBuf::from(r"C:\Users\fallback\AppData\Roaming")
            .join("goodfetch")
            .as_path()
    );

    let without_fallback = home_for(&env, HomePlatform::Windows, || None);
    assert_eq!(without_fallback, None);
}

/// On Unix, `XDG_DATA_HOME` (only when absolute) takes precedence over
/// `HOME/.local/share`, and macOS uses `HOME/Library/Application Support`,
/// both without consulting the OS fallback when satisfied by `environment`.
#[rstest]
#[case::unix_xdg_over_home(
    HomePlatform::Unix,
    &[("XDG_DATA_HOME", "/xdg/share"), ("HOME", "/home/ada")],
    PathBuf::from("/xdg/share").join("goodfetch"),
)]
#[case::unix_xdg_without_home(
    HomePlatform::Unix,
    &[("XDG_DATA_HOME", "/xdg/share")],
    PathBuf::from("/xdg/share").join("goodfetch"),
)]
#[case::unix_relative_xdg_ignored_for_home(
    HomePlatform::Unix,
    &[("XDG_DATA_HOME", "relative/share"), ("HOME", "/home/ada")],
    PathBuf::from("/home/ada").join(".local").join("share").join("goodfetch"),
)]
#[case::unix_empty_xdg_uses_home(
    HomePlatform::Unix,
    &[("XDG_DATA_HOME", ""), ("HOME", "/home/ada")],
    PathBuf::from("/home/ada").join(".local").join("share").join("goodfetch"),
)]
#[case::macos_home_ignores_xdg(
    HomePlatform::MacOs,
    &[("XDG_DATA_HOME", "/xdg/share"), ("HOME", "/Users/ada")],
    PathBuf::from("/Users/ada").join("Library").join("Application Support").join("goodfetch"),
)]
fn unix_and_macos_home_resolve_from_environment_before_os_fallback(
    #[case] platform: HomePlatform,
    #[case] pairs: &[(&str, &str)],
    #[case] expected: PathBuf,
) {
    let env = env_map(pairs);
    let resolved = home_for(&env, platform, || {
        panic!("OS fallback must not be consulted when environment names the data folder");
    })
    .expect("environment resolves a Goodfetch home");

    assert_eq!(resolved.root(), expected.as_path());
}

/// On Unix and macOS, missing or unusable environment variables consult the
/// fallback (for inherited environments, reaching `getpwuid_r` via
/// `dirs::data_dir`) and return `None` when no fallback is supplied (for
/// explicit environments).
#[rstest]
#[case::unix_empty(HomePlatform::Unix, &[])]
#[case::unix_relative_xdg_without_home(HomePlatform::Unix, &[("XDG_DATA_HOME", "relative/share")])]
#[case::unix_empty_xdg_and_home(HomePlatform::Unix, &[("XDG_DATA_HOME", ""), ("HOME", "")])]
#[case::macos_empty(HomePlatform::MacOs, &[])]
#[case::macos_empty_home(HomePlatform::MacOs, &[("HOME", "")])]
fn unix_and_macos_home_consult_fallback_only_when_environment_names_no_data_folder(
    #[case] platform: HomePlatform,
    #[case] pairs: &[(&str, &str)],
) {
    let env = env_map(pairs);

    let with_fallback = home_for(&env, platform, || Some(PathBuf::from("/os/fallback/data")))
        .expect("fallback data folder resolves a Goodfetch home");
    assert_eq!(
        with_fallback.root(),
        PathBuf::from("/os/fallback/data")
            .join("goodfetch")
            .as_path()
    );

    let without_fallback = home_for(&env, platform, || None);
    assert_eq!(without_fallback, None);
}

/// An explicit empty environment never leaks the host process's `$HOME`,
/// `$XDG_DATA_HOME`, or OS user database / Known Folder, whereas an inherited
/// environment falls back to `dirs::data_dir()` on every OS.
#[test]
fn home_in_isolates_explicit_empty_environment_and_falls_back_for_inherited() {
    let empty = BTreeMap::new();
    assert_eq!(home_in(&empty, EnvironmentSource::Explicit), None);

    let expected_inherited = dirs::data_dir().map(|dir| dir.join("goodfetch"));
    assert_eq!(
        home_in(&empty, EnvironmentSource::Inherited).map(|home| home.root().to_path_buf()),
        expected_inherited
    );
}

/// Connecting with an explicit empty environment fails with `engine_exited`
/// (`no Goodfetch home`) rather than leaking the host process's `$HOME` or
/// `$XDG_DATA_HOME`.
#[test]
fn connect_with_empty_environment_fails_without_leaking_host_home() {
    let options = ConnectOptions::default()
        .environment(BTreeMap::new())
        .engine(EngineChoice::Linked);

    let failed =
        real_time_runtime().block_on(ProductConnection::connect(Composed::COLLIE, options));

    let Err(error) = failed else {
        panic!("connected with an empty environment: {failed:?}");
    };
    assert_eq!(error.code(), ErrorCode::ENGINE_EXITED, "{error:?}");
}

/// The engine fails `hello` before any other call, with its Product and
/// version, the Product needed, and a fix that names the install command
/// of the crates.io channel the crate came from.
/// Covers: `story:11-1005`, `error:not_in_product`
#[test]
fn a_connection_that_needs_foxhound_fails_on_a_collie_engine_with_not_in_product() {
    let env = TestEnv::new();
    let options = ConnectOptions::default().environment(env.env_os());

    let failed = real_time_runtime().block_on(ProductConnection::connect_needing(
        Composed::COLLIE,
        Product::Foxhound,
        options,
    ));

    let Err(error) = failed else {
        panic!("connected: {failed:?}");
    };
    assert_eq!(error.code(), ErrorCode::NOT_IN_PRODUCT);
    let details: NotInProductDetails = error.details().unwrap();
    let install = Channel::CratesIo.install_command(Product::Foxhound);
    assert_eq!(
        (
            details.product,
            &details.product_version,
            details.needs,
            details.requested.as_deref(),
            details.install.as_deref(),
        ),
        (
            Product::Collie,
            &version(),
            Product::Foxhound,
            None,
            Some(install.as_str()),
        )
    );
    assert!(details.fix.contains(&install), "{details:?}");
}

/// A zero `max_listener_queue`, which would lose every event, fails the
/// connection with `setting_invalid` naming it, before the engine starts.
/// Covers: `error:setting_invalid`
#[test]
fn a_zero_max_listener_queue_fails_the_connection_with_setting_invalid() {
    let env = TestEnv::new();
    let options = ConnectOptions::default()
        .environment(env.env_os())
        .max_listener_queue(0);

    let failed = real_time_runtime().block_on(ProductConnection::connect_needing(
        Composed::COLLIE,
        Product::Collie,
        options,
    ));

    let Err(error) = failed else {
        panic!("connected: {failed:?}");
    };
    let details: SettingInvalidDetails = error.details().unwrap();
    assert_eq!(
        (error.code(), details.key.as_str()),
        (ErrorCode::SETTING_INVALID, "max_listener_queue")
    );
}

/// A linked connection's close returns only once its engine has stopped:
/// the engine, which the task serving its Connection owns, is dropped by
/// then.
/// Covers: `story:11-19`
#[test]
fn a_linked_close_returns_once_its_engine_has_stopped() {
    let env = TestEnv::new();
    let options = ConnectOptions::default()
        .environment(env.env_os())
        .engine(EngineChoice::Linked);

    let stopped = real_time_runtime().block_on(async {
        let linked = ProductConnection::connect(MARKED, options).await.unwrap();
        let _run = linked.connection().start().await.unwrap();
        linked.close().await.unwrap();
        ENGINE_DROPPED.get().is_some()
    });

    assert!(stopped, "the close returned before its engine stopped");
}

/// Whether [`MARKED`]'s engine has been dropped.
static ENGINE_DROPPED: OnceLock<()> = OnceLock::new();

/// Collie's engine, holding a [`DropMark`] that only it and its Runs hold.
const MARKED: Composed = Composed {
    product: Product::Collie,
    composition: || {
        crate::composition()
            .with(Contribution::new("drop-mark").with_report_part(Arc::new(DropMark)))
    },
};

/// A report part that adds nothing and sets [`ENGINE_DROPPED`] when it is
/// dropped.
struct DropMark;

impl ReportPart for DropMark {
    fn fill(
        &self,
        _connection: &rusqlite::Connection,
        _report: &mut RunReport,
    ) -> rusqlite::Result<()> {
        Ok(())
    }
}

impl Drop for DropMark {
    fn drop(&mut self) {
        let _first = ENGINE_DROPPED.set(());
    }
}
