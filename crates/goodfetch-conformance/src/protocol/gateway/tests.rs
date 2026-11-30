use rstest::rstest;
use serde_json::json;

use super::collies_refusal_behind_the_gateway;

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
