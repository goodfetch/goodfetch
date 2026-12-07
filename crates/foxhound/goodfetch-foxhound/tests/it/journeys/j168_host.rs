//! Child host test for J-168 Step 4, kept outside `journeys::j168` so
//! `xtask journeys` does not treat it as a Journey variant (ADR 0063).

#[test]
#[ignore = "run as a child by journeys::j168::sdk_rust"]
fn plain_script_crawl_host() {
    super::j168::run_plain_script_crawl_host();
}
