//! The Pinned artifacts Collie's version pins (ADRs 0024 and 0098): the
//! builds its launches take from the Browser cache, which `browser install`
//! fetches and whose entries the clean-up keeps. Foxhound's version pins the
//! same, since it launches what Collie launches.
//!
//! Chrome for Testing's build is the one Playwright's pinned release runs,
//! with its `chrome-headless-shell` build of the same release beside it
//! (`browser.headless_shell`, #3224). Their digests are `pins.json`, which
//! `examples/pin-chrome-for-testing.rs` writes: a platform with no archive
//! digest yet is never downloaded, only launched from a cache that holds
//! it, and a platform the file does not list, or lists with no
//! `headless_shell`, has no pinned build of that name. The file also holds the ALPS payload the build
//! sends, which the same tool captures when it pins the build (ADR 0042):
//! the egress relay sends a site the same, and a build without one is no
//! pin this reads, rather than one whose relay sends another.

use goodfetch_engine::browser_cache::{
    BuildPlatform, CHROME_FOR_TESTING, CHROME_HEADLESS_SHELL, PROVING_GROUND, PROVING_GROUND_SEED,
    PinnedArtifact, single_file_tree_digest,
};
use goodfetch_engine::pinned_download::Digest;
use goodfetch_engine::plugin_shim::host_platform;
use goodfetch_protocol::browser_cache::{
    ArtifactId, ArtifactKind, CHROME_FOR_TESTING_STORAGE, PROVING_GROUND_STORAGE,
};
use goodfetch_protocol::connection::ProductVersion;
use std::collections::BTreeMap;

use serde_json::Value;

/// The Proving ground binary and seed artifacts pinned by this Product version
/// (ADRs 0025, 0033 and 0043; issue 212).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProvingGroundPins {
    /// The Proving ground executable (`goodfetch-proving-ground[.exe]`).
    pub(crate) binary: PinnedArtifact,
    /// The Proving ground seed file (`seed.txt`) whose decimal integer seeds
    /// `goodfetch-proving-ground serve --seed <seed>`.
    pub(crate) seed: PinnedArtifact,
}

/// The default Proving ground binary and seed pins for `version` on the current
/// host platform. Release builds compile with `GOODFETCH_PROVING_GROUND_DIGESTS`
/// set (#141), pinning the signed Proving ground binary's SHA-256 into
/// `GOODFETCH_PROVING_GROUND_BINARY_DIGEST`. Outside a release build,
/// `archive_digest` is `None` so an unpinned build is never downloaded without
/// verification, while `GOODFETCH_BROWSERS_PATH` can supply a prepared copy and
/// `egress.offline` still refuses a missing copy with
/// `artifact_unavailable_offline`.
#[must_use]
pub(crate) fn proving_ground_pins(version: &ProductVersion) -> ProvingGroundPins {
    proving_ground_pins_with_digest(
        version,
        option_env!("GOODFETCH_PROVING_GROUND_BINARY_DIGEST"),
    )
}

/// Builds the Proving ground pins for `version`, pinning `binary_digest`
/// (`sha256:<64-hex>`) when supplied by the release build.
#[must_use]
fn proving_ground_pins_with_digest(
    version: &ProductVersion,
    binary_digest: Option<&str>,
) -> ProvingGroundPins {
    let platform = host_platform();
    let suffix = if cfg!(windows) { ".exe" } else { "" };
    let binary_name = format!("goodfetch-proving-ground{suffix}");
    let parsed_binary_digest = binary_digest.filter(|text| !text.is_empty()).map(|text| {
        text.parse::<Digest>()
            .expect("invariant: build.rs validated GOODFETCH_PROVING_GROUND_BINARY_DIGEST")
    });
    let tree_digest = parsed_binary_digest.map_or_else(
        || Digest::of(&[]),
        |file_digest| single_file_tree_digest(&binary_name, file_digest),
    );
    let binary = PinnedArtifact {
        id: ArtifactId {
            kind: ArtifactKind::ProvingGround,
            name: PROVING_GROUND.to_owned(),
            build: format!("{version}-{platform}"),
        },
        platform: None,
        url: format!("{PROVING_GROUND_STORAGE}/v{version}/{platform}/{binary_name}"),
        archive_digest: parsed_binary_digest,
        digest: tree_digest,
        application_settings: BTreeMap::new(),
    };
    let seed = PinnedArtifact {
        id: ArtifactId {
            kind: ArtifactKind::ProvingGround,
            name: PROVING_GROUND_SEED.to_owned(),
            build: version.to_string(),
        },
        platform: None,
        url: format!("{PROVING_GROUND_STORAGE}/v{version}/seed.txt"),
        archive_digest: None,
        digest: Digest::of(&[]),
        application_settings: BTreeMap::new(),
    };
    ProvingGroundPins { binary, seed }
}

/// The digests of the pinned builds.
const PINS: &str = include_str!("pins.json");

/// Every artifact this version pins.
///
/// # Panics
///
/// When `pins.json` is not what its writer writes, which a test catches,
/// a build without its captured ALPS payload among them.
///
/// # Examples
///
/// ```
/// let pins = goodfetch_collie::pinned_artifacts();
/// assert!(pins.iter().all(|pin| pin.url.starts_with("https://")));
/// ```
pub fn pinned_artifacts() -> Vec<PinnedArtifact> {
    let pins: Value = serde_json::from_str(PINS).expect("invariant: pins.json is JSON");
    let chrome = &pins["chrome_for_testing"];
    let build = chrome["build"]
        .as_str()
        .expect("invariant: pins.json names its Chrome for Testing build");
    let application_settings: BTreeMap<String, Vec<u8>> = chrome["application_settings"]
        .as_object()
        .filter(|captured| captured.contains_key("h2"))
        .expect("invariant: pins.json holds the ALPS payload captured from its build (`pin-chrome-for-testing alps`)")
        .iter()
        .map(|(protocol, payload)| {
            let payload = payload
                .as_str()
                .and_then(hex)
                .expect("invariant: pins.json's ALPS payloads are hex");
            (protocol.clone(), payload)
        })
        .collect();
    let mut artifacts: Vec<PinnedArtifact> = chrome["platforms"]
        .as_object()
        .into_iter()
        .flatten()
        .flat_map(|(platform, digests)| {
            let shell = digests
                .get("headless_shell")
                .map(|shell| (CHROME_HEADLESS_SHELL, "chrome-headless-shell", shell));
            [(CHROME_FOR_TESTING, "chrome", digests)]
                .into_iter()
                .chain(shell)
                .map(|(name, archive, digests)| {
                    let digest = |key: &str| {
                        digests[key]
                            .as_str()
                            .map(|text| text.parse().expect("invariant: pins.json's digests read"))
                    };
                    PinnedArtifact {
                        id: ArtifactId {
                            kind: ArtifactKind::Browser,
                            name: name.to_owned(),
                            build: build.to_owned(),
                        },
                        platform: Some(build_platform(platform)),
                        url: format!(
                            "{CHROME_FOR_TESTING_STORAGE}/{build}/{platform}/{archive}-{platform}.zip"
                        ),
                        archive_digest: digest("archive_digest"),
                        digest: digest("digest")
                            .expect("invariant: each pinned platform has its digest"),
                        application_settings: application_settings.clone(),
                    }
                })
                .collect::<Vec<_>>()
        })
        .collect();
    artifacts.push(goodfetch_page::cursory_pin());
    artifacts.push(goodfetch_page::bogazici_pin());
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION"))
        .expect("invariant: CARGO_PKG_VERSION is a ProductVersion");
    let pg = proving_ground_pins(&version);
    artifacts.push(pg.binary);
    artifacts.push(pg.seed);
    artifacts
}

/// The ids of every artifact this version pins, which an executable or
/// linked program records in the list of installed executables so the
/// clean-up keeps their entries (ADR 0098).
pub(crate) fn pinned_artifact_ids() -> Vec<ArtifactId> {
    pinned_artifacts()
        .into_iter()
        .map(|artifact| artifact.id)
        .collect()
}

/// The bytes `text` spells in hex, two digits each.
fn hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

/// A Chrome for Testing platform's name as the Browser cache's.
fn build_platform(platform: &str) -> BuildPlatform {
    BuildPlatform::of_chrome_for_testing_name(platform)
        .unwrap_or_else(|| panic!("invariant: pins.json names no platform `{platform}`"))
}

#[cfg(test)]
mod tests;
