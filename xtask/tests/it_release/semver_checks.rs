//! The API breakage check of the Rust crates (ADRs 0030, 0069, 0094 and
//! 0095): cargo-semver-checks on `goodfetch-collie-client`,
//! `goodfetch-collie` and `goodfetch-foxhound`, their testing kits
//! (`test-util`) included, against the commit `compat/api.toml` names as the
//! previous release. A break fails unless `compat/api.toml` announces it for
//! the next major as `rust <crate> <lint>`; an addition and a deprecation
//! pass. The tests run the pinned cargo-semver-checks on a workspace of
//! three small crates under the Products' crates' names, and the protocol
//! crate that two of them depend on by path.
//! Covers: story:1-30, story:11-25, story:11-26, story:11-175

use crate::common::workspace::{Workspace, finding};

const API: &str = "compat/api.toml";
const RELEASES: &str = "compat/releases.toml";

const ONE_RELEASE: &str = r#"
[[release]]
version = "0.1.0"
formats = {}

[release.collie.helm_chart]
name = "ghcr.io/goodfetch/charts/goodfetch-collie"
url = "https://ghcr.io/v2/goodfetch/charts/goodfetch-collie/manifests/0.1.0"
sha256 = "0000000000000000000000000000000000000000000000000000000000000001"
attestation = { url = "https://ghcr.io/v2/goodfetch/charts/goodfetch-collie/manifests/sha256-1.att", sha256 = "0000000000000000000000000000000000000000000000000000000000000002" }

[release.collie.image]
name = "ghcr.io/goodfetch/goodfetch-collie"
url = "https://ghcr.io/v2/goodfetch/goodfetch-collie/manifests/0.1.0"
sha256 = "0000000000000000000000000000000000000000000000000000000000000003"
attestation = { url = "https://ghcr.io/v2/goodfetch/goodfetch-collie/manifests/sha256-3.att", sha256 = "0000000000000000000000000000000000000000000000000000000000000004" }

[release.foxhound.helm_chart]
name = "ghcr.io/goodfetch/charts/goodfetch-foxhound"
url = "https://ghcr.io/v2/goodfetch/charts/goodfetch-foxhound/manifests/0.1.0"
sha256 = "0000000000000000000000000000000000000000000000000000000000000005"
attestation = { url = "https://ghcr.io/v2/goodfetch/charts/goodfetch-foxhound/manifests/sha256-5.att", sha256 = "0000000000000000000000000000000000000000000000000000000000000006" }

[release.foxhound.image]
name = "ghcr.io/goodfetch/goodfetch-foxhound"
url = "https://ghcr.io/v2/goodfetch/goodfetch-foxhound/manifests/0.1.0"
sha256 = "0000000000000000000000000000000000000000000000000000000000000007"
attestation = { url = "https://ghcr.io/v2/goodfetch/goodfetch-foxhound/manifests/sha256-7.att", sha256 = "0000000000000000000000000000000000000000000000000000000000000008" }

[release.collie_client.npm]
name = "@goodfetch/collie-client"
url = "https://registry.npmjs.org/@goodfetch/collie-client/-/collie-client-0.1.0.tgz"
sha256 = "0000000000000000000000000000000000000000000000000000000000000009"
attestation = { url = "https://registry.npmjs.org/-/npm/v1/attestations/@goodfetch/collie-client@0.1.0", sha256 = "000000000000000000000000000000000000000000000000000000000000000a" }

[release.collie_client.pypi]
name = "goodfetch_collie_client-0.1.0-py3-none-any.whl"
url = "https://files.pythonhosted.org/packages/goodfetch_collie_client-0.1.0-py3-none-any.whl"
sha256 = "000000000000000000000000000000000000000000000000000000000000000b"
attestation = { url = "https://pypi.org/integrity/goodfetch-collie-client/0.1.0/goodfetch_collie_client-0.1.0-py3-none-any.whl/provenance", sha256 = "000000000000000000000000000000000000000000000000000000000000000c" }

[release.collie_client.crates_io]
name = "goodfetch-collie-client"
url = "https://static.crates.io/crates/goodfetch-collie-client/goodfetch-collie-client-0.1.0.crate"
sha256 = "000000000000000000000000000000000000000000000000000000000000000d"
attestation = { url = "https://github.com/goodfetch/goodfetch/releases/download/v0.1.0/goodfetch-collie-client-0.1.0.crate.sigstore.json", sha256 = "000000000000000000000000000000000000000000000000000000000000000e" }
"#;

const CLIENT: &str = "crates/goodfetch-collie-client/src/lib.rs";
const COLLIE: &str = "crates/goodfetch-collie/src/lib.rs";
const FOXHOUND: &str = "crates/foxhound/goodfetch-foxhound/src/lib.rs";
const PROTOCOL: &str = "crates/goodfetch-protocol/src/lib.rs";

/// Collie's crate: a stable function, a handle with an Experimental method
/// and an Experimental function, each marked by the paragraph ADR 0099
/// gives rustdoc, and the testing kit.
const COLLIE_SOURCE: &str = "//! Collie.

/// Opens a page.
pub fn open() {}

/// Collie's handle.
pub struct Collie;

impl Collie {
    /// Starts a Recipe's run.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn start_recipe(&self, recipe: &str) -> usize {
        recipe.len()
    }
}

/// Replays a Plan.
///
/// Experimental: outside semver until it is promoted (ADR 0030).
pub fn replay() {}

/// The testing kit.
#[cfg(feature = \"test-util\")]
pub mod testing {
    /// A test engine.
    pub fn engine() {}
}
";

/// A crate's manifest, with the features and the dependencies it declares.
fn manifest(name: &str, features: &str, dependencies: &str) -> String {
    format!(
        "[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[features]\n{features}\n[dependencies]\n{dependencies}"
    )
}

/// The protocol crate's dependency, by path from a crate under `crates/`.
const ON_PROTOCOL: &str = "goodfetch-protocol = { path = \"../goodfetch-protocol\" }\n";

/// The three crates, Collie's with its testing kit behind `test-util`, and
/// the protocol crate the client and Collie's take by path, committed as the
/// previous release `compat/api.toml` names, with `announced` as its
/// announced breaks.
fn released(announced: &str) -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        "Cargo.toml",
        b"[workspace]\nresolver = \"3\"\nmembers = [\n  \"crates/goodfetch-protocol\",\n  \"crates/goodfetch-collie-client\",\n  \"crates/goodfetch-collie\",\n  \"crates/foxhound/goodfetch-foxhound\",\n]\n",
    );
    for (folder, name, features, dependencies) in [
        ("crates/goodfetch-protocol", "goodfetch-protocol", "", ""),
        (
            "crates/goodfetch-collie-client",
            "goodfetch-collie-client",
            "",
            ON_PROTOCOL,
        ),
        (
            "crates/goodfetch-collie",
            "goodfetch-collie",
            "test-util = []\n",
            ON_PROTOCOL,
        ),
        (
            "crates/foxhound/goodfetch-foxhound",
            "goodfetch-foxhound",
            "",
            "",
        ),
    ] {
        workspace.write(
            &format!("{folder}/Cargo.toml"),
            manifest(name, features, dependencies).as_bytes(),
        );
    }
    workspace.write(
        PROTOCOL,
        b"//! The protocol.\n\n/// The protocol's version.\npub const VERSION: u32 = 1;\n",
    );
    workspace.write(
        CLIENT,
        b"//! The client.\n\n/// Connects.\npub fn connect() {}\n\n/// Closes.\npub fn close() {}\n",
    );
    workspace.write(COLLIE, COLLIE_SOURCE.as_bytes());
    workspace.write(
        FOXHOUND,
        b"//! Foxhound.\n\n/// Starts a crawl.\npub fn crawl() {}\n",
    );
    let lock = workspace.cargo(&["generate-lockfile", "--offline"]);
    assert_eq!(lock.code, 0, "{}", lock.stderr);
    let previous = workspace.commit_all();
    workspace.write(
        API,
        format!("previous = \"{previous}\"\n{announced}").as_bytes(),
    );
    workspace
}

#[test]
fn an_item_removed_from_a_testing_kit_is_an_unannounced_break_of_its_crate() {
    let workspace = released("");
    workspace.edit(
        COLLIE,
        "    /// A test engine.\n    pub fn engine() {}\n",
        "",
    );
    // Committed: the comparison reads the previous release, not the head.
    workspace.commit_all();

    let outcome = workspace.xtask(&["semver-checks"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "unannounced-break",
            "rust goodfetch-collie function_missing function goodfetch_collie::testing::engine"
        )],
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn an_added_item_and_a_deprecation_pass() {
    let workspace = released("");
    workspace.append(FOXHOUND, "\n/// Stops a crawl.\npub fn stop() {}\n");
    workspace.edit(
        CLIENT,
        "/// Closes.\n",
        "/// Closes.\n#[deprecated = \"dropping the connection closes it\"]\n",
    );

    let outcome = workspace.xtask(&["semver-checks"]);

    assert_eq!(
        outcome.findings(),
        vec![],
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
    assert_eq!(outcome.code, 0);
}

#[test]
fn a_crate_compiles_against_what_its_path_dependency_gained_since_the_previous_release() {
    // The protocol crate gains a module in a file of its own, which Collie's
    // imports: rustdoc resolves imports, not function bodies. The client,
    // checked first, builds the protocol crate of both sides, the previous
    // release's last.
    let workspace = released("");
    workspace.append(PROTOCOL, "\npub mod store;\n");
    workspace.write(
        "crates/goodfetch-protocol/src/store.rs",
        b"//! The store.\n\n/// Keeps a record.\npub fn keep() {}\n",
    );
    workspace.edit(
        COLLIE,
        "//! Collie.\n",
        "//! Collie.\n\nuse goodfetch_protocol::store::keep;\n",
    );
    workspace.edit(
        COLLIE,
        "pub fn open() {}\n",
        "pub fn open() {\n    keep();\n}\n",
    );

    let outcome = workspace.xtask(&["semver-checks"]);

    assert_eq!(
        outcome.findings(),
        vec![],
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

#[test]
fn an_experimental_item_changes_and_goes_freely() {
    let workspace = released("");
    workspace.edit(
        COLLIE,
        "pub fn start_recipe(&self, recipe: &str) -> usize {\n        recipe.len()\n",
        "pub fn start_recipe(&self, recipe: &str, detached: bool) -> bool {\n        detached || recipe.is_empty()\n",
    );
    workspace.edit(
        COLLIE,
        "/// Replays a Plan.\n///\n/// Experimental: outside semver until it is promoted (ADR 0030).\npub fn replay() {}\n",
        "",
    );

    let outcome = workspace.xtask(&["semver-checks"]);

    assert_eq!(
        outcome.findings(),
        vec![],
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
    assert_eq!(outcome.code, 0);
}

#[test]
fn a_stable_item_made_experimental_is_a_break() {
    let workspace = released("");
    workspace.edit(
        COLLIE,
        "/// Opens a page.\n",
        "/// Opens a page.\n///\n/// Experimental: outside semver until it is promoted (ADR 0030).\n",
    );

    let outcome = workspace.xtask(&["semver-checks"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "unannounced-break",
            "rust goodfetch-collie function_now_doc_hidden function open (goodfetch_collie::open)"
        )],
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_copy_of_a_crate_elsewhere_in_the_repository_is_not_compared() {
    // The repository holds such copies in test fixtures and proofs.
    let workspace = released("");
    workspace.write(
        "fixtures/goodfetch-collie/Cargo.toml",
        manifest("goodfetch-collie", "", "").as_bytes(),
    );
    workspace.write("fixtures/goodfetch-collie/src/lib.rs", b"");
    workspace.commit_all();

    let outcome = workspace.xtask(&["semver-checks"]);

    assert_eq!(
        outcome.findings(),
        vec![],
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
    assert_eq!(outcome.code, 0);
}

#[test]
fn an_announced_break_passes_as_a_note() {
    let workspace = released(
        "\n[[announced]]\nentry = \"rust goodfetch-collie-client function_missing function goodfetch_collie_client::close\"\nreason = \"`close` goes: dropping the connection closes it.\"\n",
    );
    workspace.edit(CLIENT, "/// Closes.\npub fn close() {}\n", "");

    let outcome = workspace.xtask(&["semver-checks"]);

    assert_eq!(
        outcome.findings(),
        vec![],
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
    assert!(
        outcome.notes().contains(&finding(
            "announced-break",
            "rust goodfetch-collie-client function_missing function goodfetch_collie_client::close"
        )),
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 0);
}

#[test]
fn an_announcement_of_a_crates_break_that_no_longer_breaks_fails() {
    let workspace = released(
        "\n[[announced]]\nentry = \"rust goodfetch-foxhound function_missing\"\nreason = \"`crawl` goes.\"\n",
    );

    let outcome = workspace.xtask(&["semver-checks"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "announced-without-break",
            "rust goodfetch-foxhound function_missing"
        )],
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

/// Removing a public `tracing` target constant (ADR 0078, issue 2904) fails
/// `cargo-semver-checks` as a breaking change to the SDK's public names.
/// Covers: story:11-25, story:11-26
#[test]
fn removing_a_tracing_target_constant_fails_semver_checks() {
    let workspace = released("");
    workspace.edit(
        CLIENT,
        "pub fn close() {}\n",
        "pub fn close() {}\n\n/// Logging targets.\npub mod logging {\n    /// The engine target.\n    pub const ENGINE: &str = \"goodfetch::engine\";\n}\n",
    );
    let previous = workspace.commit_all();
    workspace.write(API, format!("previous = \"{previous}\"\n").as_bytes());
    workspace.edit(
        CLIENT,
        "    /// The engine target.\n    pub const ENGINE: &str = \"goodfetch::engine\";\n",
        "",
    );

    let outcome = workspace.xtask(&["semver-checks"]);

    assert_eq!(outcome.code, 1, "{}\n{}", outcome.stdout, outcome.stderr);
    assert!(
        outcome
            .findings()
            .iter()
            .any(|item| item.subject.starts_with("rust goodfetch-collie-client ")),
        "{:?}\n{}\n{}",
        outcome.findings(),
        outcome.stdout,
        outcome.stderr
    );
}

#[test]
fn a_planted_change_to_a_generated_experimental_rust_item_passes_while_a_stable_one_fails() {
    let workspace = released("");
    workspace.edit(
        CLIENT,
        "pub fn close() {}\n",
        r"pub fn close() {}

/// A call builder.
pub struct Call<T, P>(std::marker::PhantomData<(T, P)>);

/// Experimental params.
///
/// Experimental: outside semver until it is promoted (ADR 0030).
pub struct RunAbortParams;

/// Stable params.
pub struct DaemonParams;

impl<T> Call<T, RunAbortParams> {
    /// Whether the abort was forwarded.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn forwarded(self, _forwarded: bool) -> Self {
        self
    }
}

impl<T> Call<T, DaemonParams> {
    /// Whether to include verbose diagnostics.
    pub fn verbose(self, _verbose: bool) -> Self {
        self
    }
}

/// Generated event markers.
pub mod events {
    /// A console message.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub struct Console;

    /// Browser download progress.
    pub struct DownloadProgress;
}

/// Generated plugin handler calls.
pub mod plugins {
    /// One incoming `sample_store` SDK handler call.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub struct SampleStoreCall;

    impl SampleStoreCall {
        /// The decoded request payload.
        ///
        /// Experimental: outside semver until it is promoted (ADR 0030).
        pub fn request(&self) -> u32 {
            0
        }
    }
}
",
    );
    let previous = workspace.commit_all();
    workspace.write(API, format!("previous = \"{previous}\"\n").as_bytes());

    // 1. Plant breaking changes on Experimental generated Rust items:
    //    must pass without announcement.
    workspace.edit(
        CLIENT,
        "    pub fn forwarded(self, _forwarded: bool) -> Self {\n        self\n    }\n",
        "    pub fn relayed(self, _relayed: u64) -> Self {\n        self\n    }\n",
    );
    workspace.edit(
        CLIENT,
        "    /// A console message.\n    ///\n    /// Experimental: outside semver until it is promoted (ADR 0030).\n    pub struct Console;\n\n",
        "",
    );
    workspace.edit(
        CLIENT,
        "        pub fn request(&self) -> u32 {\n            0\n        }\n",
        "        pub fn request(&self) -> String {\n            String::new()\n        }\n",
    );

    let exp_outcome = workspace.xtask(&["semver-checks"]);
    assert_eq!(
        exp_outcome.findings(),
        vec![],
        "Experimental generated Rust item changes must pass:\n{}\n{}",
        exp_outcome.stdout,
        exp_outcome.stderr
    );
    assert_eq!(exp_outcome.code, 0);

    // 2. Plant breaking changes on Stable generated Rust items:
    //    must fail as unannounced breaks.
    workspace.edit(
        CLIENT,
        "    /// Whether to include verbose diagnostics.\n    pub fn verbose(self, _verbose: bool) -> Self {\n        self\n    }\n",
        "",
    );
    workspace.edit(
        CLIENT,
        "    /// Browser download progress.\n    pub struct DownloadProgress;\n",
        "",
    );

    let stable_outcome = workspace.xtask(&["semver-checks"]);
    assert_eq!(
        stable_outcome.code, 1,
        "Stable generated Rust item changes must fail:\n{}\n{}",
        stable_outcome.stdout, stable_outcome.stderr
    );
    assert!(
        stable_outcome.findings().contains(&finding(
            "unannounced-break",
            "rust goodfetch-collie-client inherent_method_missing Call::verbose (goodfetch_collie_client::Call)"
        )),
        "{:?}",
        stable_outcome.findings()
    );
    assert!(
        stable_outcome.findings().contains(&finding(
            "unannounced-break",
            "rust goodfetch-collie-client struct_missing struct goodfetch_collie_client::events::DownloadProgress"
        )),
        "{:?}",
        stable_outcome.findings()
    );
}

#[test]
fn a_second_unannounced_break_on_another_item_in_the_same_crate_fails() {
    let workspace = released(
        "\n[[announced]]\nentry = \"rust goodfetch-collie-client function_missing function goodfetch_collie_client::close\"\nreason = \"`close` goes: dropping the connection closes it.\"\n",
    );
    // Remove both `close` (announced) and `connect` (unannounced) under the same lint.
    workspace.edit(CLIENT, "/// Closes.\npub fn close() {}\n", "");
    workspace.edit(CLIENT, "/// Connects.\npub fn connect() {}\n\n", "");

    let outcome = workspace.xtask(&["semver-checks"]);

    assert_eq!(outcome.code, 1, "{}\n{}", outcome.stdout, outcome.stderr);
    assert!(
        outcome.notes().contains(&finding(
            "announced-break",
            "rust goodfetch-collie-client function_missing function goodfetch_collie_client::close"
        )),
        "{}",
        outcome.stdout
    );
    assert_eq!(
        outcome.findings(),
        vec![finding(
            "unannounced-break",
            "rust goodfetch-collie-client function_missing function goodfetch_collie_client::connect"
        )],
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
}

#[test]
fn a_second_signature_change_on_the_same_item_fails() {
    let workspace = released("");
    workspace.edit(
        CLIENT,
        "pub fn close() {}\n",
        "pub fn close(_code: u16) {}\n",
    );
    let previous = workspace.commit_all();
    // First change `close` from 1 param to 2 params and observe the exact subject key.
    workspace.write(API, format!("previous = \"{previous}\"\n").as_bytes());
    workspace.edit(
        CLIENT,
        "pub fn close(_code: u16) {}\n",
        "pub fn close(_code: u16, _reason: &str) {}\n",
    );
    let first = workspace.xtask(&["semver-checks"]);
    assert_eq!(first.code, 1, "{}\n{}", first.stdout, first.stderr);
    let announced_subject = first
        .findings()
        .into_iter()
        .find(|f| f.kind == "unannounced-break")
        .expect("expected parameter-count break")
        .subject;

    // Announce the 1 -> 2 parameter change; it passes.
    workspace.write(
        API,
        format!(
            "previous = \"{previous}\"\n\n[[announced]]\nentry = \"{announced_subject}\"\nreason = \"close takes a reason.\"\n"
        )
        .as_bytes(),
    );
    let announced_ok = workspace.xtask(&["semver-checks"]);
    assert_eq!(
        announced_ok.code, 0,
        "{}\n{}",
        announced_ok.stdout, announced_ok.stderr
    );

    // Now break the same item's signature further (1 -> 3 params): the old announcement
    // must NOT mask the new signature change.
    workspace.edit(
        CLIENT,
        "pub fn close(_code: u16, _reason: &str) {}\n",
        "pub fn close(_code: u16, _reason: &str, _force: bool) {}\n",
    );
    let second = workspace.xtask(&["semver-checks"]);
    assert_eq!(second.code, 1, "{}\n{}", second.stdout, second.stderr);
    assert!(
        second
            .findings()
            .iter()
            .any(|f| f.kind == "unannounced-break" && f.subject != announced_subject),
        "{:?}\n{}",
        second.findings(),
        second.stdout
    );
    assert!(
        second
            .findings()
            .contains(&finding("announced-without-break", &announced_subject)),
        "{:?}\n{}",
        second.findings(),
        second.stdout
    );
}

#[test]
fn empty_releases_manifest_skips_semver_checks_as_pre_release_note() {
    let workspace = released("");
    workspace.write(RELEASES, b"# Nothing is released yet.\n");
    workspace.edit(CLIENT, "/// Closes.\npub fn close() {}\n", "");

    let outcome = workspace.xtask(&["semver-checks"]);

    assert_eq!(outcome.code, 0, "{}\n{}", outcome.stdout, outcome.stderr);
    assert_eq!(outcome.findings(), vec![], "{}", outcome.stdout);
    assert_eq!(
        outcome.notes(),
        vec![finding("pre-release-skip", RELEASES)],
        "{}",
        outcome.stdout
    );
}

#[test]
fn populated_releases_manifest_enforces_semver_checks() {
    let workspace = released("");
    workspace.write(RELEASES, ONE_RELEASE.as_bytes());
    workspace.edit(CLIENT, "/// Closes.\npub fn close() {}\n", "");

    let outcome = workspace.xtask(&["semver-checks"]);

    assert_eq!(outcome.code, 1, "{}\n{}", outcome.stdout, outcome.stderr);
    assert_eq!(
        outcome.findings(),
        vec![finding(
            "unannounced-break",
            "rust goodfetch-collie-client function_missing function goodfetch_collie_client::close"
        )],
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
}

#[test]
fn unqualified_inherent_methods_in_different_modules_have_distinct_keys() {
    let workspace = released("");
    workspace.edit(
        CLIENT,
        "pub fn close() {}\n",
        r"pub fn close() {}

/// Module A.
pub mod a {
    /// Call handle in module A.
    pub struct Call;
    impl Call {
        /// Verbose flag on module A's Call.
        pub fn verbose(&self) {}
    }
}

/// Module B.
pub mod b {
    /// Call handle in module B.
    pub struct Call;
    impl Call {
        /// Verbose flag on module B's Call.
        pub fn verbose(&self) {}
    }
}
",
    );
    let previous = workspace.commit_all();
    // Announce ONLY `a::Call::verbose`; removing both `a::Call::verbose` and `b::Call::verbose`
    // must still fail on `b::Call::verbose`.
    workspace.write(
        API,
        format!(
            "previous = \"{previous}\"\n\n[[announced]]\nentry = \"rust goodfetch-collie-client inherent_method_missing Call::verbose (goodfetch_collie_client::a::Call)\"\nreason = \"Module A verbose method retired.\"\n"
        )
        .as_bytes(),
    );
    workspace.edit(
        CLIENT,
        "        /// Verbose flag on module A's Call.\n        pub fn verbose(&self) {}\n",
        "",
    );
    workspace.edit(
        CLIENT,
        "        /// Verbose flag on module B's Call.\n        pub fn verbose(&self) {}\n",
        "",
    );

    let outcome = workspace.xtask(&["semver-checks"]);

    assert_eq!(outcome.code, 1, "{}\n{}", outcome.stdout, outcome.stderr);
    assert!(
        outcome.notes().contains(&finding(
            "announced-break",
            "rust goodfetch-collie-client inherent_method_missing Call::verbose (goodfetch_collie_client::a::Call)"
        )),
        "{}",
        outcome.stdout
    );
    assert_eq!(
        outcome.findings(),
        vec![finding(
            "unannounced-break",
            "rust goodfetch-collie-client inherent_method_missing Call::verbose (goodfetch_collie_client::b::Call)"
        )],
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
}

#[test]
fn method_parameter_count_changed_strips_both_spans_and_survives_line_shifts() {
    let workspace = released("");
    workspace.edit(
        CLIENT,
        "pub fn close() {}\n",
        r"pub fn close() {}

/// A run handle.
pub struct Run;
impl Run {
    /// Opens a page.
    pub fn page_of(&self, _id: &str) {}
}
",
    );
    let previous = workspace.commit_all();
    workspace.write(API, format!("previous = \"{previous}\"\n").as_bytes());
    workspace.edit(
        CLIENT,
        "    pub fn page_of(&self, _id: &str) {}\n",
        "    pub fn page_of(&self, _id: &str, _session: &str) {}\n",
    );

    let first = workspace.xtask(&["semver-checks"]);
    assert_eq!(first.code, 1, "{}\n{}", first.stdout, first.stderr);
    let subject = first
        .findings()
        .into_iter()
        .find(|f| f.kind == "unannounced-break")
        .expect("expected method_parameter_count_changed finding")
        .subject;
    assert!(
        subject.starts_with("rust goodfetch-collie-client method_parameter_count_changed "),
        "unexpected subject: {subject}"
    );
    assert!(
        !subject.contains(".rs:"),
        "subject must not leak volatile file:line spans: {subject}"
    );

    // Announce the normalized subject, then shift the method's line number by adding comments:
    // the announcement must still match cleanly.
    workspace.write(
        API,
        format!(
            "previous = \"{previous}\"\n\n[[announced]]\nentry = \"{subject}\"\nreason = \"page_of takes session ID.\"\n"
        )
        .as_bytes(),
    );
    workspace.edit(
        CLIENT,
        "    /// Opens a page.\n",
        "    // shifted line 1\n    // shifted line 2\n    // shifted line 3\n    /// Opens a page.\n",
    );
    let shifted_ok = workspace.xtask(&["semver-checks"]);
    assert_eq!(
        shifted_ok.code, 0,
        "line shift must not break normalized announcement:\n{}\n{}",
        shifted_ok.stdout, shifted_ok.stderr
    );
}

#[test]
fn report_only_semver_checks_still_rejects_duplicate_and_reasonless_rust_announcements() {
    let workspace = released(
        r#"
[[announced]]
entry = "rust goodfetch-collie-client function_missing function goodfetch_collie_client::close"
reason = "First reason."

[[announced]]
entry = "rust goodfetch-collie-client function_missing function goodfetch_collie_client::close"
reason = "   "
"#,
    );
    workspace.write(RELEASES, b"# Nothing is released yet.\n");

    let outcome = workspace.xtask(&["semver-checks"]);

    assert_eq!(outcome.code, 1, "{}\n{}", outcome.stdout, outcome.stderr);
    assert!(
        outcome.findings().contains(&finding(
            "duplicate-announcement",
            "rust goodfetch-collie-client function_missing function goodfetch_collie_client::close"
        )),
        "{:?}\n{}",
        outcome.findings(),
        outcome.stdout
    );
    assert!(
        outcome.findings().contains(&finding(
            "announcement-without-reason",
            "rust goodfetch-collie-client function_missing function goodfetch_collie_client::close"
        )),
        "{:?}\n{}",
        outcome.findings(),
        outcome.stdout
    );
}

#[test]
fn git_release_tag_enforces_semver_checks_even_with_empty_releases_manifest() {
    let workspace = released("");
    workspace.write(RELEASES, b"# Nothing is released yet.\n");
    workspace.edit(CLIENT, "/// Closes.\npub fn close() {}\n", "");

    // Empty compat/releases.toml with no v* tag -> ReportOnly skip.
    let skipped = workspace.xtask(&["semver-checks"]);
    assert_eq!(skipped.code, 0, "{}\n{}", skipped.stdout, skipped.stderr);

    // Adding a v* git tag enforces semver-checks immediately.
    workspace.git(&["tag", "v0.1.0"]);

    let enforced = workspace.xtask(&["semver-checks"]);
    assert_eq!(enforced.code, 1, "{}\n{}", enforced.stdout, enforced.stderr);
    assert_eq!(
        enforced.findings(),
        vec![finding(
            "unannounced-break",
            "rust goodfetch-collie-client function_missing function goodfetch_collie_client::close"
        )],
        "{}\n{}",
        enforced.stdout,
        enforced.stderr
    );
}

#[test]
fn multiple_spans_from_multi_impl_strips_spaced_brackets_and_disambiguates_with_span_scopes() {
    let workspace = released("");
    workspace.edit(
        CLIENT,
        "pub fn close() {}\n",
        r"pub fn close() {}

/// A multi-impl type.
pub struct Multi<T>(std::marker::PhantomData<T>);

impl Multi<u8> {
    /// Fast path for u8.
    pub const fn fast(&self) {}
    /// Step for u8.
    pub fn step(&self, _x: u8) {}
}

impl Multi<u16> {
    /// Fast path for u16.
    pub const fn fast(&self) {}
    /// Step for u16.
    pub fn step(&self, _x: u16) {}
}
",
    );
    let previous = workspace.commit_all();
    workspace.write(API, format!("previous = \"{previous}\"\n").as_bytes());
    // Break both impls' `fast` (const removed) and `step` (parameter count changed),
    // triggering cargo-semver-checks@0.51.0 `multiple_spans` (`[ <file>:<line> , <file>:<line> ]`).
    workspace.edit(
        CLIENT,
        "    pub const fn fast(&self) {}\n    /// Step for u8.\n    pub fn step(&self, _x: u8) {}\n",
        "    pub fn fast(&self) {}\n    /// Step for u8.\n    pub fn step(&self, _x: u8, _y: u8) {}\n",
    );
    workspace.edit(
        CLIENT,
        "    pub const fn fast(&self) {}\n    /// Step for u16.\n    pub fn step(&self, _x: u16) {}\n",
        "    pub fn fast(&self) {}\n    /// Step for u16.\n    pub fn step(&self, _x: u16, _y: u16) {}\n",
    );

    let first = workspace.xtask(&["semver-checks"]);
    assert_eq!(first.code, 1, "{}\n{}", first.stdout, first.stderr);
    let findings = first.findings();
    let const_subject = findings
        .iter()
        .find(|f| {
            f.kind == "unannounced-break"
                && f.subject
                    .starts_with("rust goodfetch-collie-client inherent_method_const_removed ")
        })
        .expect("expected inherent_method_const_removed finding")
        .subject
        .clone();
    let param_subject = findings
        .iter()
        .find(|f| {
            f.kind == "unannounced-break"
                && f.subject
                    .starts_with("rust goodfetch-collie-client method_parameter_count_changed ")
        })
        .expect("expected method_parameter_count_changed finding")
        .subject
        .clone();
    assert_eq!(
        const_subject,
        "rust goodfetch-collie-client inherent_method_const_removed Multi::fast (goodfetch_collie_client::Multi)"
    );
    assert_eq!(
        param_subject,
        "rust goodfetch-collie-client method_parameter_count_changed goodfetch_collie_client::Multi::step takes 1 parameters, but now takes [2, 2] parameters"
    );

    // Announce both normalized subjects, then shift line numbers: announcements must still match.
    workspace.write(
        API,
        format!(
            "previous = \"{previous}\"\n\n[[announced]]\nentry = \"{const_subject}\"\nreason = \"fast is no longer const.\"\n\n[[announced]]\nentry = \"{param_subject}\"\nreason = \"step takes two inputs.\"\n"
        )
        .as_bytes(),
    );
    workspace.edit(
        CLIENT,
        "impl Multi<u8> {\n",
        "// shifted line 1\n// shifted line 2\nimpl Multi<u8> {\n",
    );
    let shifted_ok = workspace.xtask(&["semver-checks"]);
    assert_eq!(
        shifted_ok.code, 0,
        "line shift must not break normalized multiple_spans announcements:\n{}\n{}",
        shifted_ok.stdout, shifted_ok.stderr
    );
}
