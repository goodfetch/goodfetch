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
            "rust goodfetch-collie function_missing"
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
            "rust goodfetch-collie function_now_doc_hidden"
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
        "\n[[announced]]\nentry = \"rust goodfetch-collie-client function_missing\"\nreason = \"`close` goes: dropping the connection closes it.\"\n",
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
            "rust goodfetch-collie-client function_missing"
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
        r#"pub fn close() {}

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
"#,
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
            "rust goodfetch-collie-client inherent_method_missing"
        )),
        "{:?}",
        stable_outcome.findings()
    );
    assert!(
        stable_outcome.findings().contains(&finding(
            "unannounced-break",
            "rust goodfetch-collie-client struct_missing"
        )),
        "{:?}",
        stable_outcome.findings()
    );
}
