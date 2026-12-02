//! Real-Chromium target of the dual-target CDP conformance suite (spec `#4190`,
//! `#4222`, `D5`): runs the exact same [`crate::cdp_conformance::run_cdp_conformance_suite`]
//! against pinned real Chrome for Testing (`browser` tier).

use std::time::Duration;

use goodfetch_test_support::{TestEnv, browser_cache, chrome_for_testing_debugged};

#[test]
fn pinned_chrome_for_testing_passes_the_cdp_conformance_suite() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("pinned Chrome for Testing browser cache");
    let profile = env.folder().join("cdp-conformance-profile");
    std::fs::create_dir_all(&profile).expect("create profile folder");
    let browser = chrome_for_testing_debugged(&env, &cache, &profile, std::iter::empty::<&str>())
        .expect("launch pinned Chrome for Testing");

    crate::cdp_conformance::run_cdp_conformance_suite(&browser.url);
    if browser
        .process
        .wait_within(Duration::from_secs(10))
        .expect("wait for Chrome exit after Browser.close")
        .is_none()
    {
        let _ = browser.process.stop();
    }
}
