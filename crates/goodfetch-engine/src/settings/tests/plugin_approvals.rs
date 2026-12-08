//! Who decides whether a Plugin loads and what it may do: only an Operator
//! policy sets `plugins.<name>.allow`, `.digest` and `.approved` (ADRs 0033
//! and 0035, issue 900), and a nearer layer's entry for the Plugin keeps
//! them.

use goodfetch_protocol::settings::SettingsLayer;
use rstest::rstest;
use serde_json::json;

use super::{catalog_key, only, policy, refusal, resolved, values};
use crate::settings::{Layers, SettingsError};

/// An Operator policy's decision on a Plugin holds under a nearer layer's
/// entry for it, which sets only the Plugin's `settings`.
///
/// Covers: story:7-16, story:7-17
#[test]
fn the_decision_of_the_operator_policy_holds_under_a_nearer_entry() {
    let decided = json!({
        "allow": true,
        "digest": "sha256:11",
        "approved": { "effects": ["shop.test"] },
    });
    let layers = Layers {
        operator_policy: policy(
            json!({ "plugins": { "kettle": decided.clone() } }),
            json!({}),
            json!({}),
        ),
        project_configuration: values(
            SettingsLayer::ProjectConfiguration,
            json!({ "plugins": { "kettle": { "settings": { "language": "fr" } } } }),
        ),
        ..Layers::default()
    };

    let resolved = resolved(&layers);

    let mut expected = decided;
    expected["settings"] = json!({ "language": "fr" });
    assert_eq!(
        resolved.value(catalog_key("plugins")),
        &json!({ "kettle": expected })
    );
}

/// `allow`, `digest` and `approved` set anywhere but an Operator policy
/// are refused with `setting_not_applicable`, naming the Operator policy.
///
/// Covers: story:7-16
#[rstest]
fn only_an_operator_policy_decides_on_a_plugin(
    #[values(
        SettingsLayer::UserConfiguration,
        SettingsLayer::ProjectConfiguration,
        SettingsLayer::Recipe,
        SettingsLayer::Run
    )]
    layer: SettingsLayer,
    #[values(
        json!({ "allow": true }),
        json!({ "digest": "sha256:11" }),
        json!({ "approved": { "direct": true } })
    )]
    entry: serde_json::Value,
) {
    let refused = refusal(&only(layer, "plugins", &json!({ "kettle": entry })));

    let SettingsError::NotApplicable { fix, .. } = &refused else {
        panic!("{refused:?}");
    };
    assert_eq!(refused.code(), "setting_not_applicable");
    assert!(fix.contains("Operator policy"), "{fix}");
}

/// An Operator policy sets them.
#[test]
fn an_operator_policy_decides_on_a_plugin() {
    let layers = only(
        SettingsLayer::OperatorPolicy,
        "plugins",
        &json!({ "kettle": { "allow": false } }),
    );

    assert_eq!(
        resolved(&layers).value(catalog_key("plugins")),
        &json!({ "kettle": { "allow": false } })
    );
}

/// Only an Operator policy sets `plugin.delegated_cgroup`: every nearer layer
/// is refused with `setting_not_applicable` naming Operator policy (ADR 0033,
/// issue 3960).
///
/// Covers: story:7-21, setting:plugin.delegated_cgroup
#[rstest]
fn only_an_operator_policy_sets_plugin_delegated_cgroup(
    #[values(
        SettingsLayer::UserConfiguration,
        SettingsLayer::ProjectConfiguration,
        SettingsLayer::Recipe,
        SettingsLayer::Run
    )]
    layer: SettingsLayer,
) {
    let refused = refusal(&only(
        layer,
        "plugin",
        &json!({ "delegated_cgroup": "/sys/fs/cgroup/user.slice/goodfetch.scope" }),
    ));

    let SettingsError::NotApplicable { fix, .. } = &refused else {
        panic!("{refused:?}");
    };
    assert_eq!(refused.code(), "setting_not_applicable");
    assert!(fix.contains("Operator policy"), "{fix}");
}

/// An Operator policy sets `plugin.delegated_cgroup`.
///
/// Covers: story:7-21, setting:plugin.delegated_cgroup
#[test]
fn an_operator_policy_sets_plugin_delegated_cgroup() {
    let layers = only(
        SettingsLayer::OperatorPolicy,
        "plugin",
        &json!({ "delegated_cgroup": "/sys/fs/cgroup/user.slice/goodfetch.scope" }),
    );

    assert_eq!(
        resolved(&layers).value(catalog_key("plugin.delegated_cgroup")),
        &json!("/sys/fs/cgroup/user.slice/goodfetch.scope")
    );
}

/// Eager startup `startup_delegated_cgroup` honors `[lock.plugin]` and gives
/// it precedence over `[settings.plugin]`, matching `resolve_key` (issue 3960).
///
/// Covers: story:7-21, setting:plugin.delegated_cgroup
#[cfg(target_os = "linux")]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "sync unit test writes a temporary Operator policy file"
)]
fn startup_delegated_cgroup_reads_lock_over_settings() {
    use std::path::PathBuf;

    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;

    use crate::home::Home;
    use crate::settings::SettingsFiles;

    let temp = tempfile::tempdir().expect("tempdir");
    let home = Home::new(temp.path().to_path_buf());
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).expect("version");
    let files = SettingsFiles::of(&home, &version);
    std::fs::create_dir_all(files.operator_policy().parent().expect("parent")).expect("mkdir");

    std::fs::write(
        files.operator_policy(),
        "version = \"0.1\"\n[lock.plugin]\ndelegated_cgroup = \"/sys/fs/cgroup/locked.scope\"\n",
    )
    .expect("write lock-only policy");
    assert_eq!(
        files.startup_delegated_cgroup(Product::Collie),
        Some(PathBuf::from("/sys/fs/cgroup/locked.scope"))
    );

    std::fs::write(
        files.operator_policy(),
        "version = \"0.1\"\n[settings.plugin]\ndelegated_cgroup = \"/sys/fs/cgroup/settings.scope\"\n[lock.plugin]\ndelegated_cgroup = \"/sys/fs/cgroup/locked.scope\"\n",
    )
    .expect("write lock+settings policy");
    assert_eq!(
        files.startup_delegated_cgroup(Product::Collie),
        Some(PathBuf::from("/sys/fs/cgroup/locked.scope"))
    );
}
