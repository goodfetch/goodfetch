//! Unit tests for `profile_directory` pre-launch checks (ADR 0056; ticket
//! #737): default data dir refusal, browser family mismatch, lock detection
//! (including dangling Linux `SingletonLock` symlinks), version downgrade
//! refusal, and `browser.locale` conflict (`setting_locked`).
#![expect(
    clippy::disallowed_methods,
    reason = "unit tests create temporary profile directories on disk"
)]

use std::collections::BTreeMap;

use goodfetch_engine::BrowserRoots;
use goodfetch_protocol::page::session::{
    PROFILE_DIRECTORY_BROWSER_MISMATCH, PROFILE_DIRECTORY_IN_USE,
    PROFILE_DIRECTORY_NEWER_THAN_BROWSER,
};
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_protocol::settings::session_source::BrowserName;
use rstest::rstest;

use super::inspect;

#[rstest]
#[case::profile(" nl-NL ,nl", "nl-NL")]
#[case::local_state("  ", "en-GB")]
fn inspection_uses_the_named_profiles_first_language_then_the_app_locale(
    #[case] languages: &str,
    #[case] expected: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("Profile 2");
    std::fs::create_dir(&profile).unwrap();
    std::fs::write(
        dir.path().join("Local State"),
        r#"{"intl":{"app_locale":"en-GB"}}"#,
    )
    .unwrap();
    std::fs::write(
        profile.join("Preferences"),
        serde_json::json!({"intl": {"accept_languages": languages}}).to_string(),
    )
    .unwrap();

    let checked = inspect(
        &BrowserRoots::from_environment(&BTreeMap::new()),
        dir.path(),
        BrowserName::Chrome,
        Some("Profile 2"),
        None,
        SettingsLayer::Run,
    )
    .unwrap();

    assert_eq!(checked.locale.as_deref(), Some(expected));
}

/// Covers: `story:5-66`, `error:profile_directory_in_use`
#[rstest]
#[case::xdg("xdg/google-chrome/Default")]
#[case::beta("xdg/google-chrome-beta")]
#[case::home_even_with_xdg("home/.config/chromium")]
#[case::macos("home/Library/Application Support/Google/Chrome")]
#[case::windows("local/Microsoft/Edge/User Data")]
fn inspection_rejects_default_profile_locations_on_every_platform(#[case] relative: &str) {
    let dir = tempfile::tempdir().unwrap();
    let roots = BrowserRoots::from_environment(&BTreeMap::from([
        ("HOME".into(), dir.path().join("home").into_os_string()),
        (
            "XDG_CONFIG_HOME".into(),
            dir.path().join("xdg").into_os_string(),
        ),
        (
            "LOCALAPPDATA".into(),
            dir.path().join("local").into_os_string(),
        ),
    ]));
    let path = dir.path().join(relative);
    std::fs::create_dir_all(&path).unwrap();

    let error = inspect(
        &roots,
        &path,
        BrowserName::Chrome,
        None,
        None,
        SettingsLayer::Run,
    )
    .unwrap_err();

    assert_eq!(error.code(), PROFILE_DIRECTORY_IN_USE.name);
    assert_eq!(
        error.details().unwrap()["reason"],
        "default_user_data_directory"
    );
}

#[cfg(not(any(windows, target_os = "macos")))]
#[rstest]
#[case::configured("xdg", "xdg/google-chrome")]
#[case::empty("", "home/.config/google-chrome")]
fn chrome_uses_a_nonempty_config_home_before_the_home_directory(
    #[case] config: &str,
    #[case] expected: &str,
) {
    let roots = BrowserRoots::from_environment(&BTreeMap::from([
        ("HOME".into(), "home".into()),
        ("XDG_CONFIG_HOME".into(), config.into()),
    ]));

    assert_eq!(
        super::default_user_data_dir(&roots, BrowserName::Chrome),
        Some(expected.into())
    );
}

#[cfg(windows)]
#[test]
fn windows_recognizes_the_supplied_mixed_case_installation_folders() {
    let roots = BrowserRoots::from_environment(&BTreeMap::from([
        ("ProgramFiles".into(), "programs".into()),
        ("ProgramFiles(x86)".into(), "x86".into()),
    ]));

    assert_eq!(
        roots.windows_executable_bases().collect::<Vec<_>>(),
        ["programs", "x86"].map(std::path::Path::new),
    );
}

#[test]
fn windows_checks_the_users_install_before_the_machine_installs() {
    let roots = BrowserRoots::from_environment(&BTreeMap::from([
        ("LOCALAPPDATA".into(), "local".into()),
        ("PROGRAMFILES".into(), "programs".into()),
        ("PROGRAMFILES(X86)".into(), "x86".into()),
    ]));

    assert_eq!(
        roots.windows_executable_bases().collect::<Vec<_>>(),
        ["local", "programs", "x86"].map(std::path::Path::new),
    );
}

/// Covers: `story:5-66`, `error:profile_directory_in_use`
#[test]
fn refuses_locked_profile_directory_including_singleton_lock_and_lockfile() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Local State"), "{}").unwrap();
    std::fs::write(dir.path().join("SingletonLock"), "pid").unwrap();

    let err = inspect(
        &BrowserRoots::from_environment(&BTreeMap::new()),
        dir.path(),
        BrowserName::Chrome,
        None,
        Some(135),
        SettingsLayer::Run,
    )
    .unwrap_err();
    assert_eq!(err.code(), PROFILE_DIRECTORY_IN_USE.name);
    const {
        assert!(!PROFILE_DIRECTORY_IN_USE.retryable);
    }

    std::fs::remove_file(dir.path().join("SingletonLock")).unwrap();
    std::fs::write(dir.path().join("lockfile"), "").unwrap();
    let err2 = inspect(
        &BrowserRoots::from_environment(&BTreeMap::new()),
        dir.path(),
        BrowserName::Chromium,
        None,
        Some(135),
        SettingsLayer::Run,
    )
    .unwrap_err();
    assert_eq!(err2.code(), PROFILE_DIRECTORY_IN_USE.name);
}

/// Covers: `story:5-66`, `error:profile_directory_browser_mismatch`
#[test]
fn refuses_browser_family_mismatch_between_firefox_and_chromium_and_chromium_brands() {
    let ff = tempfile::tempdir().unwrap();
    std::fs::write(ff.path().join("compatibility.ini"), "[Compatibility]\n").unwrap();
    let err = inspect(
        &BrowserRoots::from_environment(&BTreeMap::new()),
        ff.path(),
        BrowserName::Chrome,
        None,
        Some(135),
        SettingsLayer::Run,
    )
    .unwrap_err();
    assert_eq!(err.code(), PROFILE_DIRECTORY_BROWSER_MISMATCH.name);
    assert_eq!(err.details().unwrap()["found"], "firefox");
    const {
        assert!(!PROFILE_DIRECTORY_BROWSER_MISMATCH.retryable);
    }

    let cr = tempfile::tempdir().unwrap();
    std::fs::write(cr.path().join("Local State"), "{}").unwrap();
    let err2 = inspect(
        &BrowserRoots::from_environment(&BTreeMap::new()),
        cr.path(),
        BrowserName::Firefox,
        None,
        Some(135),
        SettingsLayer::Run,
    )
    .unwrap_err();
    assert_eq!(err2.code(), PROFILE_DIRECTORY_BROWSER_MISMATCH.name);
    assert_eq!(err2.details().unwrap()["found"], "chromium");

    let brave = tempfile::tempdir().unwrap();
    std::fs::write(
        brave.path().join("Local State"),
        r#"{"brave":{"enabled":true}}"#,
    )
    .unwrap();
    let err3 = inspect(
        &BrowserRoots::from_environment(&BTreeMap::new()),
        brave.path(),
        BrowserName::Chrome,
        None,
        Some(135),
        SettingsLayer::Run,
    )
    .unwrap_err();
    assert_eq!(err3.code(), PROFILE_DIRECTORY_BROWSER_MISMATCH.name);
    assert_eq!(err3.details().unwrap()["found"], "brave");

    let edge = tempfile::tempdir().unwrap();
    std::fs::write(
        edge.path().join("Local State"),
        r#"{"edge":{"sidebar":true}}"#,
    )
    .unwrap();
    let err4 = inspect(
        &BrowserRoots::from_environment(&BTreeMap::new()),
        edge.path(),
        BrowserName::Chrome,
        None,
        Some(135),
        SettingsLayer::Run,
    )
    .unwrap_err();
    assert_eq!(err4.code(), PROFILE_DIRECTORY_BROWSER_MISMATCH.name);
    assert_eq!(err4.details().unwrap()["found"], "edge");
}

/// Covers: `story:5-66`, `error:profile_directory_newer_than_browser`
#[test]
fn refuses_profile_written_by_newer_browser_version() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Local State"), "{}").unwrap();
    std::fs::write(dir.path().join("Last Version"), "199.0.9999.0").unwrap();

    let err = inspect(
        &BrowserRoots::from_environment(&BTreeMap::new()),
        dir.path(),
        BrowserName::Chrome,
        None,
        Some(135),
        SettingsLayer::Run,
    )
    .unwrap_err();
    assert_eq!(err.code(), PROFILE_DIRECTORY_NEWER_THAN_BROWSER.name);
    const {
        assert!(!PROFILE_DIRECTORY_NEWER_THAN_BROWSER.retryable);
    }
}

/// Covers: `story:5-66`, `story:5-76`
#[test]
fn reads_profile_locale_and_rejects_traversal_in_chromium_profile() {
    let dir = tempfile::tempdir().unwrap();
    let default_dir = dir.path().join("Default");
    std::fs::create_dir_all(&default_dir).unwrap();
    std::fs::write(
        default_dir.join("Preferences"),
        r#"{"intl":{"accept_languages":"fr-FR,fr"}}"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("Last Version"), "135.0.0.0").unwrap();

    let traversal = inspect(
        &BrowserRoots::from_environment(&BTreeMap::new()),
        dir.path(),
        BrowserName::Chrome,
        Some("../escape"),
        Some(135),
        SettingsLayer::Run,
    )
    .unwrap_err();
    assert_eq!(traversal.code(), "invalid_params");

    let ok = inspect(
        &BrowserRoots::from_environment(&BTreeMap::new()),
        dir.path(),
        BrowserName::Chrome,
        Some("Default"),
        Some(135),
        SettingsLayer::Run,
    )
    .unwrap();
    assert_eq!(ok.path, dir.path());
    assert_eq!(ok.chromium_profile.as_deref(), Some("Default"));
    assert_eq!(ok.locale.as_deref(), Some("fr-FR"));
}
