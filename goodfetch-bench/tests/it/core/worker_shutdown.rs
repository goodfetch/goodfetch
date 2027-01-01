//! Exercise the public first-party drivers after a worker finishes its last RPC.
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;

use goodfetch_bench::adapter::{AdapterTrialSpec, WarmMessageOut};
use goodfetch_bench::chrome::EXPECTED_CHROME_VERSION_SPEC_KEY;
use goodfetch_engine::browser_cache::{BuildPlatform, INSTALLED_BROWSER_LINK, Platform};
use goodfetch_protocol::settings::BROWSERS_PATH_VARIABLE;
use goodfetch_test_support::{CHROME_FOR_TESTING_BUILD, TestEnv, lay_out_browser_entry};
use serde_json::json;

use crate::common::engine_script::{ARTICLE, crawl_for, hello, scripted_driver, warm};

const COLLIE: &str = "__competitor-collie";

fn extraction(env: &TestEnv, replace: bool) -> (Command, AdapterTrialSpec) {
    let mut greeting = hello();
    greeting.1["result"]["product"] = json!("collie");
    let [_, finish, _] = crawl_for("collie-extraction");
    let script = [
        greeting,
        (
            "run.start",
            json!({"result":{
                "run_id":"collie-extraction", "started_as":"new", "lifecycle":"running","needs":"collie"
            }}),
        ),
        ("run.new_page", json!({"result":{"page_id":"page-1"}})),
        (
            "page.goto",
            json!({"result":{"response":{"url":ARTICLE,"status":200}}}),
        ),
        (
            "page.read",
            json!({"result":{"url":ARTICLE,"values":{"title":"Article","paragraphs":["A","B","C"]}}}),
        ),
        finish,
    ];
    let (mut driver, mut spec) = scripted_driver(env, "extraction", ARTICLE, &script, 0);
    spec.extract_main_content = true;
    let cache = env.folder().join("browsers");
    let entry = lay_out_browser_entry(&cache, CHROME_FOR_TESTING_BUILD, "2026-01-05T09:00:00Z");
    let chrome = match Platform::current()
        .build_platform()
        .and_then(BuildPlatform::chrome_for_testing_executable)
    {
        Some(rel) => entry.join("files").join(rel),
        None => cache.join(INSTALLED_BROWSER_LINK),
    };
    fs::create_dir_all(chrome.parent().unwrap()).unwrap();
    let version = format!("Google Chrome for Testing {CHROME_FOR_TESTING_BUILD}");
    driver
        .env("PROBE_VERSION", &version)
        .env("PROBE_LOG", env.folder().join("probes"));
    fs::write(&chrome, include_bytes!("../../fixtures/chrome_probe.py")).unwrap();
    fs::set_permissions(&chrome, fs::Permissions::from_mode(0o700)).unwrap();
    if replace {
        fs::copy(&chrome, chrome.with_extension("next")).unwrap();
    }
    driver.env(BROWSERS_PATH_VARIABLE, cache);
    spec.extra
        .insert(EXPECTED_CHROME_VERSION_SPEC_KEY.into(), json!(version));
    (driver, spec)
}

#[test]
fn a_replaced_executable_is_rejected_then_probed_again_in_the_same_driver() {
    let env = TestEnv::new();
    let (driver, spec) = extraction(&env, true);
    let (replies, status) = warm(driver, &spec, COLLIE, &["changed", "stable"]);
    assert!(status.success());
    let [
        WarmMessageOut::Ready { .. },
        WarmMessageOut::Done {
            result: changed, ..
        },
        WarmMessageOut::Done { result: stable, .. },
    ] = replies.as_slice()
    else {
        panic!("expected two complete dispositions: {replies:?}");
    };
    assert_eq!(
        fs::read_to_string(env.folder().join("probes")).unwrap(),
        "--version\n--version\n"
    );
    assert!(!changed.ok);
    assert!(
        changed
            .error
            .as_deref()
            .is_some_and(|error| error.contains("changed during version probe")),
        "{changed:?}"
    );
    assert_eq!(changed.pages_fetched, 0);
    assert!(!changed.browser_launched);
    assert!(stable.ok, "{stable:?}");
    assert_eq!(stable.pages_fetched, 1);
    assert_eq!(stable.items[0].url, ARTICLE);
    assert!(stable.browser_launched);
}
