use rstest::rstest;
use serde_json::json;

use super::{collies_recipe_refusal_behind_the_gateway, collies_refusal_behind_the_gateway};

/// Collie's engine names the install command in `install` wherever it is
/// not behind the gateway, whatever its channel; the OCI channel's,
/// `docker pull`, has no "install" in it.
#[rstest]
#[case::behind_the_gateway(None, true)]
#[case::on_the_crates_io_channel(
    Some("cargo install goodfetch-foxhound --locked --features executable"),
    false
)]
#[case::on_the_oci_channel(Some("docker pull ghcr.io/goodfetch/foxhound"), false)]
fn only_a_refusal_naming_no_install_comes_from_collies_engine_behind_the_gateway(
    #[case] install: Option<&str>,
    #[case] behind: bool,
) {
    let mut data = json!({
        "code": "not_in_product",
        "product": "collie",
        "product_version": "0.0.0",
        "needs": "foxhound",
        "requested": "crawl.start",
        "retryable": false,
    });
    if let Some(install) = install {
        data["install"] = json!(install);
    }
    let answer = json!({"error": {"code": -32006, "message": "", "data": data}});

    assert_eq!(
        collies_refusal_behind_the_gateway(&answer, "crawl.start"),
        behind
    );
}

#[rstest]
#[case::valid_recipe_refusal(
    Some("prices"),
    "Name Foxhound in `prices`'s manifest (`product = \"foxhound\"`).",
    None,
    true
)]
#[case::missing_recipe(
    None,
    "Name Foxhound in `prices`'s manifest (`product = \"foxhound\"`).",
    None,
    false
)]
#[case::wrong_recipe(
    Some("other"),
    "Name Foxhound in `other`'s manifest (`product = \"foxhound\"`).",
    None,
    false
)]
#[case::fix_missing_manifest_product(Some("prices"), "Run this with Foxhound.", None, false)]
#[case::with_install_command(
    Some("prices"),
    "Name Foxhound in `prices`'s manifest (`product = \"foxhound\"`).",
    Some("cargo install goodfetch-foxhound"),
    false
)]
fn recipe_refusal_check_requires_recipe_name_manifest_fix_and_no_install(
    #[case] recipe: Option<&str>,
    #[case] fix: &str,
    #[case] install: Option<&str>,
    #[case] expected: bool,
) {
    let mut data = json!({
        "code": "not_in_product",
        "product": "collie",
        "product_version": "0.0.0",
        "needs": "foxhound",
        "requested": "crawl.start",
        "fix": fix,
        "retryable": false,
    });
    if let Some(recipe) = recipe {
        data["recipe"] = json!(recipe);
    }
    if let Some(install) = install {
        data["install"] = json!(install);
    }
    let answer = json!({"error": {"code": -32006, "message": "", "data": data}});

    assert_eq!(
        collies_recipe_refusal_behind_the_gateway(&answer, "crawl.start", "prices"),
        expected
    );
}
