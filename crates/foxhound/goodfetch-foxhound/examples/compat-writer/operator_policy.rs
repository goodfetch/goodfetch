//! The Operator policy's writer for the Compatibility corpus (ADR 0066):
//! writes `operator-policy.toml`, a managed policy that sets and locks
//! every key of either Product, caps every count and duration and names an
//! install Limit, through the engine's rewrite, checks that the engine
//! reads it, and puts it in the folder given as the only argument. `xtask
//! compat write` runs it.
#![expect(
    clippy::disallowed_methods,
    reason = "a synchronous corpus writer that writes files (ADR 0066)"
)]

use crate::support::settings_corpus;

use goodfetch_engine::settings::operator_policy;
use goodfetch_protocol::catalog::{Product, Setting, ValueKind};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::home::OPERATOR_POLICY_FILE;

fn any_key(_: &Setting) -> bool {
    true
}

fn bounded_key(setting: &Setting) -> bool {
    matches!(
        setting.kind,
        ValueKind::Count | ValueKind::CountUpTo(_) | ValueKind::Duration
    )
}

fn group_member_key(setting: &Setting) -> bool {
    goodfetch_protocol::setting_scopes::group_member_sets(setting.name)
}

pub(crate) fn run(output_dir: std::path::PathBuf) {
    let output = output_dir;
    let mut text = settings_corpus::add_keys(
        settings_corpus::every_key(&[
            ("settings", any_key),
            ("lock", any_key),
            ("cap", bounded_key),
        ]),
        "group_member",
        Some("member-a"),
        group_member_key,
    );
    // A managed policy names an install Limit (ADR 0041).
    text.push_str("\n[managed]\ninstall_limits = [{ usage_kind = \"paid_solves\", currency = \"USD\", period = { every = \"month\", time_zone = \"UTC\" }, amount = 20000000 }]\n");
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION"))
        .expect("invariant: the crate's version is a Product version");
    let files = std::iter::once((OPERATOR_POLICY_FILE.to_owned(), text))
        .chain(std::iter::once((
            "clear.toml".to_owned(),
            "version = \"0.1\"\nlowest_minor = 0\nclear = [\"saved_identity.max_unused_age\"]\n"
                .to_owned(),
        )))
        .chain(
            ["settings", "lock"]
                .into_iter()
                .flat_map(|table| settings_corpus::shaped_examples(table, any_key))
                .map(|(name, text)| (format!("{name}.toml"), text)),
        )
        .chain(
            settings_corpus::shaped_examples_under(
                "group_member",
                Some("member-a"),
                group_member_key,
            )
            .into_iter()
            .map(|(name, text)| (format!("{name}.toml"), text)),
        );
    for (name, text) in files {
        operator_policy(&text, Product::Foxhound, &version)
            .expect("invariant: the engine reads what it wrote");
        std::fs::write(output.join(name), text).expect("invariant: the output folder is writable");
    }
}
