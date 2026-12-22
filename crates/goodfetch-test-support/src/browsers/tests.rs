use std::ffi::OsStr;
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;

use rstest::rstest;

use crate::env::TestEnv;
use crate::facts::CHROME_FOR_TESTING_BUILD;
use crate::variables::Variables;

use super::{
    BACKGROUND_TRAFFIC_DISABLED_FEATURES, BACKGROUND_TRAFFIC_FLAGS, BROWSERS_PATH_VARIABLE,
    BrowserCacheError, DISABLE_FIELD_TRIAL_CONFIG, INSTALLED_BROWSER_LINK,
    INVALID_HOST_RESOLVER_RULE, ServedBrowserSetup, WINDOWS_DEBUGGED_DISABLED_FEATURES,
    WINDOWS_DUMPING_DOM_DISABLED_FEATURES, build_copy, chrome_for_testing,
    chrome_for_testing_at_with, chrome_headless, debugged_platform_disabled_features,
    debugged_platform_switches, debugged_switches, distribution_chromium_executable_in,
    dumping_dom_platform_disabled_features, dumping_dom_platform_switches, dumping_dom_switches,
    empty_browser_cache, lightpanda_asset_for, linux_host_is_glibc_from_ldd,
    linux_x64_platform_folder, prepare_served_browser_download_with, resolve_headless_executable,
    seed_quiet_profile_preferences,
};

const PLATFORM: &str = "chrome-linux64";

/// A stand-in build at `folder`: an executable, a file in a folder of its
/// own and a symbolic link to it.
fn lay_out_build(folder: &Path) {
    fs::create_dir_all(folder.join("locales")).unwrap();
    fs::write(folder.join("chrome"), "the executable").unwrap();
    fs::write(folder.join("locales").join("fr.pak"), "the locale").unwrap();
    super::symlink(Path::new("chrome"), &folder.join("chrome-wrapper")).unwrap();
}

/// The names in `folder`, sorted.
fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn the_builds_copy_is_laid_out_whole_once_and_kept_for_later_tests() {
    let env = TestEnv::create("browsers::tests::copy", &Variables::default()).unwrap();
    let source = env.folder().join("source");
    lay_out_build(&source);
    let tests_folder = env.folder().join("tests");
    fs::create_dir(&tests_folder).unwrap();

    let first = build_copy(&source, &tests_folder, PLATFORM).unwrap();
    fs::write(first.join("laid-out-once"), "").unwrap();
    let second = build_copy(&source, &tests_folder, PLATFORM).unwrap();

    let name = format!("goodfetch-chrome-for-testing-{CHROME_FOR_TESTING_BUILD}-{PLATFORM}");
    assert_eq!(first, tests_folder.join(&name));
    assert_eq!(second, first);
    assert!(second.join("laid-out-once").is_file());
    assert_eq!(
        fs::read_to_string(second.join("chrome")).unwrap(),
        "the executable"
    );
    assert_eq!(
        fs::read_to_string(second.join("locales").join("fr.pak")).unwrap(),
        "the locale"
    );
    assert_eq!(
        fs::read_link(second.join("chrome-wrapper")).unwrap(),
        Path::new("chrome")
    );
    assert_eq!(names(&tests_folder), [name.clone(), format!("{name}.lock")]);
}

/// A test killed while it laid out the copy leaves a part of one, which no
/// teardown removes; the next layout removes it.
#[test]
fn a_part_left_by_a_killed_layout_goes_with_the_next_layout() {
    let env = TestEnv::create("browsers::tests::part", &Variables::default()).unwrap();
    let source = env.folder().join("source");
    lay_out_build(&source);
    let tests_folder = env.folder().join("tests");
    let name = format!("goodfetch-chrome-for-testing-{CHROME_FOR_TESTING_BUILD}-{PLATFORM}");
    let part = tests_folder.join(format!(".{name}-killed")).join(PLATFORM);
    fs::create_dir_all(&part).unwrap();
    fs::write(part.join("chrome"), "the executable, half").unwrap();

    build_copy(&source, &tests_folder, PLATFORM).unwrap();

    assert_eq!(names(&tests_folder), [name.clone(), format!("{name}.lock")]);
}

#[test]
fn distribution_chromium_links_opt_in_executable_when_cft_has_no_build() {
    let env = TestEnv::create("browsers::tests::distro_link", &Variables::default()).unwrap();
    let fake_chromium = env.folder().join("chromium");
    fs::write(&fake_chromium, "#!/bin/sh\n").unwrap();
    let missing = env.folder().join("missing-chromium");
    let found = distribution_chromium_executable_in(&[&missing, &fake_chromium]);
    assert_eq!(found.as_deref(), Some(fake_chromium.as_path()));

    let cache_root = env.folder().join("distro-cache");
    let laid_out = chrome_for_testing_at_with(
        cache_root.clone(),
        env.folder(),
        &Variables::default(),
        None,
        found.as_deref(),
    )
    .expect("distribution Chromium fallback links opt-in executable");
    assert_eq!(laid_out, cache_root);
    assert!(cache_root.is_dir());
    let link = cache_root.join(INSTALLED_BROWSER_LINK);
    assert_eq!(names(&cache_root), vec![INSTALLED_BROWSER_LINK.to_owned()]);
    assert_eq!(fs::read_link(&link).unwrap(), fake_chromium);
    assert_eq!(chrome_for_testing(&cache_root), link);
    assert_eq!(chrome_headless(&cache_root), link);
    assert_eq!(resolve_headless_executable(&cache_root), Some(link));

    // Calling again on the same cache root is idempotent.
    let again = chrome_for_testing_at_with(
        cache_root.clone(),
        env.folder(),
        &Variables::default(),
        None,
        found.as_deref(),
    )
    .expect("second layout is idempotent");
    assert_eq!(again, cache_root);

    // An empty browser cache has no opt-in link so tests stay isolated.
    let (_env, empty_root) = empty_browser_cache(env).unwrap();
    assert!(!empty_root.join(INSTALLED_BROWSER_LINK).exists());

    // Without distribution Chromium, a platform with no CfT build still fails with NoBuild.
    let no_fallback_env =
        TestEnv::create("browsers::tests::no_fallback", &Variables::default()).unwrap();
    let err = chrome_for_testing_at_with(
        no_fallback_env.folder().join("no-fallback-cache"),
        no_fallback_env.folder(),
        &Variables::default(),
        None,
        None,
    )
    .expect_err("must fail with NoBuild when neither CfT nor distribution Chromium exists");
    assert!(matches!(err, BrowserCacheError::NoBuild), "{err:?}");
}

#[test]
fn distribution_chromium_links_opt_in_executable_when_playwright_build_is_absent() {
    let env = TestEnv::create("browsers::tests::musl_link", &Variables::default()).unwrap();
    let fake_chromium = env.folder().join("chromium");
    fs::write(&fake_chromium, "#!/bin/sh\n").unwrap();
    let cache_root = env.folder().join("musl-cache");
    let vars: Variables = [("PLAYWRIGHT_BROWSERS_PATH", env.folder().to_str().unwrap())]
        .into_iter()
        .collect();

    let laid_out = chrome_for_testing_at_with(
        cache_root.clone(),
        env.folder(),
        &vars,
        Some(PLATFORM),
        Some(&fake_chromium),
    )
    .expect("musl fallback links opt-in executable when Playwright CfT is absent");
    assert_eq!(laid_out, cache_root);
    assert!(cache_root.is_dir());
    assert_eq!(names(&cache_root), vec![INSTALLED_BROWSER_LINK.to_owned()]);
    assert_eq!(
        fs::read_link(cache_root.join(INSTALLED_BROWSER_LINK)).unwrap(),
        fake_chromium
    );

    let err = chrome_for_testing_at_with(
        env.folder().join("strict-cache"),
        env.folder(),
        &vars,
        Some(PLATFORM),
        None,
    )
    .expect_err("platforms with CfT and no distro fallback still fail with NotInstalled");
    assert!(matches!(err, BrowserCacheError::NotInstalled(_)), "{err:?}");
}

#[test]
fn linux_host_ldd_detection_matches_engine_platform_rules() {
    let glibc_ldd =
        b"#!/bin/bash\n# Copyright (C) GNU C Library\nexec /lib64/ld-linux-x86-64.so.2\n";
    let musl_ldd = b"#!/bin/sh\nexec /lib/ld-musl-x86_64.so.1 --list \"$@\"\n";
    let gcompat_ldd = b"#!/bin/sh\n# GNU C Library compat over musl\n";

    assert!(linux_host_is_glibc_from_ldd(Some(glibc_ldd)));
    assert!(!linux_host_is_glibc_from_ldd(Some(musl_ldd)));
    assert!(!linux_host_is_glibc_from_ldd(Some(gcompat_ldd)));
    assert!(!linux_host_is_glibc_from_ldd(None));

    assert_eq!(linux_x64_platform_folder(true), Some("chrome-linux64"));
    assert_eq!(linux_x64_platform_folder(false), None);

    assert_eq!(
        lightpanda_asset_for("linux", "x86_64", true),
        Some("lightpanda-x86_64-linux")
    );
    assert_eq!(
        lightpanda_asset_for("linux", "aarch64", true),
        Some("lightpanda-aarch64-linux")
    );
    assert_eq!(lightpanda_asset_for("linux", "x86_64", false), None);
    assert_eq!(lightpanda_asset_for("linux", "aarch64", false), None);
    assert_eq!(
        lightpanda_asset_for("macos", "aarch64", false),
        Some("lightpanda-aarch64-macos")
    );
    assert_eq!(lightpanda_asset_for("windows", "x86_64", false), None);
}

#[test]
fn platform_switches_disable_gpu_for_macos_and_windows_dom_dumps_and_pass_test_type_on_macos() {
    assert_eq!(
        dumping_dom_platform_switches("macos"),
        &["--test-type", "--disable-gpu"]
    );
    assert_eq!(dumping_dom_platform_switches("linux"), [] as [&str; 0]);
    assert_eq!(dumping_dom_platform_switches("windows"), &["--disable-gpu"]);

    assert_eq!(debugged_platform_switches("macos"), &["--test-type"]);
    assert_eq!(debugged_platform_switches("linux"), [] as [&str; 0]);
    assert_eq!(debugged_platform_switches("windows"), [] as [&str; 0]);

    assert_eq!(
        dumping_dom_platform_disabled_features("windows"),
        WINDOWS_DUMPING_DOM_DISABLED_FEATURES
    );
    assert_eq!(
        dumping_dom_platform_disabled_features("linux"),
        [] as [&str; 0]
    );
    assert_eq!(
        dumping_dom_platform_disabled_features("macos"),
        [] as [&str; 0]
    );

    assert_eq!(
        debugged_platform_disabled_features("windows"),
        WINDOWS_DEBUGGED_DISABLED_FEATURES
    );
    assert_eq!(
        debugged_platform_disabled_features("linux"),
        [] as [&str; 0]
    );
    assert_eq!(
        debugged_platform_disabled_features("macos"),
        [] as [&str; 0]
    );
}

#[test]
fn prepare_served_browser_download_serves_builds_into_empty_cache_when_available() {
    let env = TestEnv::create("browsers::tests::served_builds", &Variables::default()).unwrap();
    let builds_dir = env.folder().join("browser-builds");

    let (env, setup) =
        prepare_served_browser_download_with(env, Ok(builds_dir.clone()), None).unwrap();

    let expected_cache = env.folder().join("browsers");
    assert_eq!(
        setup,
        ServedBrowserSetup::ServeBuilds {
            builds: builds_dir,
            cache: expected_cache.clone(),
        }
    );
    assert!(expected_cache.is_dir());
    assert!(!expected_cache.join(INSTALLED_BROWSER_LINK).exists());
    assert_eq!(
        env.env_os()
            .get(OsStr::new(BROWSERS_PATH_VARIABLE))
            .map(std::ffi::OsString::as_os_str),
        Some(expected_cache.as_os_str())
    );
}

#[test]
fn prepare_served_browser_download_falls_back_to_distribution_chromium_only_on_no_build() {
    let env = TestEnv::create("browsers::tests::served_distro", &Variables::default()).unwrap();
    let fake_chromium = env.folder().join("chromium");
    fs::write(&fake_chromium, "#!/bin/sh\n").unwrap();

    let (env, setup) = prepare_served_browser_download_with(
        env,
        Err(BrowserCacheError::NoBuild),
        Some(&fake_chromium),
    )
    .expect("NoBuild falls back to distribution Chromium when installed");

    let expected_cache = env.folder().join("browsers");
    assert_eq!(
        setup,
        ServedBrowserSetup::DistributionChromium {
            cache: expected_cache.clone(),
        }
    );
    assert_eq!(
        fs::read_link(expected_cache.join(INSTALLED_BROWSER_LINK)).unwrap(),
        fake_chromium
    );
    assert_eq!(
        env.env_os()
            .get(OsStr::new(BROWSERS_PATH_VARIABLE))
            .map(std::ffi::OsString::as_os_str),
        Some(expected_cache.as_os_str())
    );

    let no_distro_env =
        TestEnv::create("browsers::tests::served_no_distro", &Variables::default()).unwrap();
    let err =
        prepare_served_browser_download_with(no_distro_env, Err(BrowserCacheError::NoBuild), None)
            .map(|(_, setup)| setup)
            .expect_err("NoBuild without distribution Chromium must fail");
    assert!(matches!(err, BrowserCacheError::NoBuild), "{err:?}");

    let unfetched_env =
        TestEnv::create("browsers::tests::served_unfetched", &Variables::default()).unwrap();
    let missing = unfetched_env.folder().join("missing-archive.zip");
    let err = prepare_served_browser_download_with(
        unfetched_env,
        Err(BrowserCacheError::ChromeForTestingNotFetched(
            missing.clone(),
        )),
        Some(&fake_chromium),
    )
    .map(|(_, setup)| setup)
    .expect_err("ChromeForTestingNotFetched must never fall back to distribution Chromium");
    assert!(
        matches!(err, BrowserCacheError::ChromeForTestingNotFetched(ref path) if *path == missing),
        "{err:?}"
    );
}

#[test]
fn dumping_dom_switches_silence_background_traffic_without_disabling_field_trials_and_merge_lists()
{
    let switches: Vec<String> = dumping_dom_switches(
        "linux",
        ("1.access.test", IpAddr::V4(Ipv4Addr::LOCALHOST)),
        &[
            "--disable-features=Translate,CustomFeature",
            "--host-resolver-rules=MAP extra.test 127.0.0.2",
            "--disable-background-networking",
        ],
    )
    .into_iter()
    .map(|arg| arg.into_string().unwrap())
    .collect();

    for flag in BACKGROUND_TRAFFIC_FLAGS {
        assert_eq!(
            switches.iter().filter(|arg| arg.as_str() == *flag).count(),
            1,
            "expected unique background-traffic flag {flag}: {switches:?}"
        );
    }
    assert!(
        !switches.iter().any(|arg| arg == DISABLE_FIELD_TRIAL_CONFIG),
        "chrome_for_testing_dumping_dom must keep stock field-trial TLS extension 0x12e0: {switches:?}"
    );

    let disable_features: Vec<&str> = switches
        .iter()
        .filter_map(|arg| arg.strip_prefix("--disable-features="))
        .collect();
    assert_eq!(disable_features.len(), 1, "{switches:?}");
    let features: Vec<&str> = disable_features[0].split(',').collect();
    for expected in BACKGROUND_TRAFFIC_DISABLED_FEATURES {
        assert_eq!(
            features.iter().filter(|f| **f == *expected).count(),
            1,
            "expected unique disabled feature {expected}: {features:?}"
        );
    }
    assert!(features.contains(&"CustomFeature"), "{features:?}");

    let host_rules: Vec<&str> = switches
        .iter()
        .filter_map(|arg| arg.strip_prefix("--host-resolver-rules="))
        .collect();
    assert_eq!(host_rules.len(), 1, "{switches:?}");
    assert_eq!(
        host_rules[0],
        format!(
            "MAP 1.access.test 127.0.0.1, MAP extra.test 127.0.0.2, {INVALID_HOST_RESOLVER_RULE}"
        )
    );
}

#[test]
fn debugged_switches_disable_field_trials_and_merge_caller_resolver_and_feature_lists() {
    let switches: Vec<String> = debugged_switches(
        "linux",
        [
            "--ignore-certificate-errors",
            "--host-resolver-rules=MAP *.test 127.0.0.1",
            "--disable-features=CustomFeature,MediaRouter",
        ],
    )
    .into_iter()
    .map(|arg| arg.into_string().unwrap())
    .collect();

    assert!(
        switches.iter().any(|arg| arg == DISABLE_FIELD_TRIAL_CONFIG),
        "chrome_for_testing_debugged must disable field-trial config: {switches:?}"
    );
    for flag in BACKGROUND_TRAFFIC_FLAGS {
        assert!(
            switches.iter().any(|arg| arg == flag),
            "{flag}: {switches:?}"
        );
    }

    let disable_features: Vec<&str> = switches
        .iter()
        .filter_map(|arg| arg.strip_prefix("--disable-features="))
        .collect();
    assert_eq!(disable_features.len(), 1, "{switches:?}");
    let features: Vec<&str> = disable_features[0].split(',').collect();
    assert!(features.contains(&"CustomFeature"), "{features:?}");
    assert_eq!(features.iter().filter(|f| **f == "MediaRouter").count(), 1);

    let host_rules: Vec<&str> = switches
        .iter()
        .filter_map(|arg| arg.strip_prefix("--host-resolver-rules="))
        .collect();
    assert_eq!(host_rules.len(), 1, "{switches:?}");
    assert_eq!(
        host_rules[0],
        format!("MAP *.test 127.0.0.1, {INVALID_HOST_RESOLVER_RULE}")
    );
}

#[test]
fn windows_dumping_dom_switches_disable_gpu_and_network_service_sandbox_while_keeping_field_trials()
{
    let switches: Vec<String> = dumping_dom_switches(
        "windows",
        ("rungs.localhost", IpAddr::V4(Ipv4Addr::LOCALHOST)),
        &["--disable-features=NetworkServiceSandbox,CustomFeature"],
    )
    .into_iter()
    .map(|arg| arg.into_string().unwrap())
    .collect();

    assert!(
        switches.iter().any(|arg| arg == "--disable-gpu"),
        "{switches:?}"
    );
    assert!(
        !switches.iter().any(|arg| arg == "--test-type"),
        "{switches:?}"
    );
    assert!(
        !switches.iter().any(|arg| arg == DISABLE_FIELD_TRIAL_CONFIG),
        "Windows dumping_dom must keep stock field-trial TLS extension 0x12e0: {switches:?}"
    );

    let disable_features: Vec<&str> = switches
        .iter()
        .filter_map(|arg| arg.strip_prefix("--disable-features="))
        .collect();
    assert_eq!(disable_features.len(), 1, "{switches:?}");
    let features: Vec<&str> = disable_features[0].split(',').collect();
    for expected in [
        "NetworkServiceSandbox",
        "BrokerFileOperationsOnDiskCacheInNetworkService",
        "AutoDeElevate",
        "TcpPortRandomizationWin",
        "CustomFeature",
    ] {
        assert_eq!(
            features.iter().filter(|f| **f == expected).count(),
            1,
            "expected unique disabled feature {expected}: {features:?}"
        );
    }
    for expected in BACKGROUND_TRAFFIC_DISABLED_FEATURES {
        assert_eq!(
            features.iter().filter(|f| **f == *expected).count(),
            1,
            "expected unique background-traffic disabled feature {expected}: {features:?}"
        );
    }
}

#[test]
fn windows_debugged_switches_disable_network_service_sandbox_without_disabling_gpu() {
    let switches: Vec<String> = debugged_switches(
        "windows",
        ["--disable-features=AutoDeElevate,CustomFeature"],
    )
    .into_iter()
    .map(|arg| arg.into_string().unwrap())
    .collect();

    assert!(
        !switches.iter().any(|arg| arg == "--disable-gpu"),
        "{switches:?}"
    );
    assert!(
        !switches.iter().any(|arg| arg == "--test-type"),
        "{switches:?}"
    );
    assert!(
        switches.iter().any(|arg| arg == DISABLE_FIELD_TRIAL_CONFIG),
        "{switches:?}"
    );

    let disable_features: Vec<&str> = switches
        .iter()
        .filter_map(|arg| arg.strip_prefix("--disable-features="))
        .collect();
    assert_eq!(disable_features.len(), 1, "{switches:?}");
    let features: Vec<&str> = disable_features[0].split(',').collect();
    for expected in [
        "NetworkServiceSandbox",
        "AutoDeElevate",
        "TcpPortRandomizationWin",
        "CustomFeature",
    ] {
        assert_eq!(
            features.iter().filter(|f| **f == expected).count(),
            1,
            "expected unique disabled feature {expected}: {features:?}"
        );
    }
    assert!(
        !features.contains(&"BrokerFileOperationsOnDiskCacheInNetworkService"),
        "debugged_switches should only disable disk-cache broker in dumping_dom: {features:?}"
    );
}

#[test]
fn seed_quiet_profile_preferences_creates_default_preferences_for_a_fresh_profile() {
    let env = TestEnv::create("browsers::tests::quiet_prefs_fresh", &Variables::default()).unwrap();
    let fresh = env.folder().join("fresh-profile");

    seed_quiet_profile_preferences(&fresh).unwrap();

    let parsed: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(fresh.join("Default/Preferences")).unwrap())
            .unwrap();
    assert_eq!(
        parsed,
        serde_json::json!({ "alternate_error_pages": { "enabled": false } })
    );
}

#[test]
fn seed_quiet_profile_preferences_preserves_existing_and_sibling_keys() {
    let env = TestEnv::create(
        "browsers::tests::quiet_prefs_existing",
        &Variables::default(),
    )
    .unwrap();
    let existing = env.folder().join("existing-profile");
    fs::create_dir_all(existing.join("Default")).unwrap();
    fs::write(
        existing.join("Default/Preferences"),
        serde_json::json!({
            "profile": { "name": "test" },
            "alternate_error_pages": { "enabled": true, "extra": 7 }
        })
        .to_string(),
    )
    .unwrap();

    seed_quiet_profile_preferences(&existing).unwrap();

    let merged: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(existing.join("Default/Preferences")).unwrap())
            .unwrap();
    assert_eq!(
        merged,
        serde_json::json!({
            "profile": { "name": "test" },
            "alternate_error_pages": { "enabled": false, "extra": 7 }
        })
    );
}

#[rstest]
#[case::corrupt_profile("{")]
#[case::non_object_section(r#"{"alternate_error_pages":3}"#)]
fn seed_quiet_profile_preferences_resets_unreadable_or_non_object_preferences(
    #[case] content: &str,
) {
    let env = TestEnv::create("browsers::tests::quiet_prefs_reset", &Variables::default()).unwrap();
    let dir = env.folder().join("profile");
    fs::create_dir_all(dir.join("Default")).unwrap();
    fs::write(dir.join("Default/Preferences"), content).unwrap();

    seed_quiet_profile_preferences(&dir).unwrap();

    let reset: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("Default/Preferences")).unwrap())
            .unwrap();
    assert_eq!(
        reset,
        serde_json::json!({ "alternate_error_pages": { "enabled": false } })
    );
}
