use std::ffi::OsStr;
use std::fs;
use std::path::Path;

use crate::env::TestEnv;
use crate::facts::CHROME_FOR_TESTING_BUILD;
use crate::variables::Variables;

use super::{
    BROWSERS_PATH_VARIABLE, BrowserCacheError, INSTALLED_BROWSER_LINK, ServedBrowserSetup,
    build_copy, chrome_for_testing, chrome_for_testing_at_with, chrome_headless,
    debugged_platform_switches, distribution_chromium_executable_in, dumping_dom_platform_switches,
    empty_browser_cache, lightpanda_asset_for, linux_host_is_glibc_from_ldd,
    linux_x64_platform_folder, prepare_served_browser_download_with, resolve_headless_executable,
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
fn platform_switches_disable_gpu_only_for_macos_dom_dumps_and_pass_test_type_on_macos() {
    assert_eq!(
        dumping_dom_platform_switches("macos"),
        &["--test-type", "--disable-gpu"]
    );
    assert_eq!(dumping_dom_platform_switches("linux"), [] as [&str; 0]);
    assert_eq!(dumping_dom_platform_switches("windows"), [] as [&str; 0]);

    assert_eq!(debugged_platform_switches("macos"), &["--test-type"]);
    assert_eq!(debugged_platform_switches("linux"), [] as [&str; 0]);
    assert_eq!(debugged_platform_switches("windows"), [] as [&str; 0]);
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
