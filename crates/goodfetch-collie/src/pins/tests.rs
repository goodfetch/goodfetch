use goodfetch_engine::browser_cache::{
    BuildPlatform, CHROME_FOR_TESTING, CHROME_HEADLESS_SHELL, content_digest,
};
use goodfetch_engine::pinned_download::Digest;
use goodfetch_protocol::browser_cache::ArtifactKind;
use goodfetch_protocol::connection::ProductVersion;

use super::{pinned_artifact_ids, pinned_artifacts, proving_ground_pins_with_digest};

/// Each platform Chrome for Testing builds for pins both its builds of the
/// one release, the full browser and `chrome-headless-shell`, each with
/// its own archive and digests (#3224), and the product also pins both
/// Cursory's (#1018) and Boğaziçi's (#5008) mouse-movement recordings.
///
/// Covers: `setting:browser.headless_shell`
#[test]
fn each_platform_pins_the_full_build_and_the_headless_shell_of_one_release() {
    let pins = pinned_artifacts();
    let ids = pinned_artifact_ids();

    let linux = |name: &str| {
        pins.iter()
            .find(|pin| pin.id.name == name && pin.platform == Some(BuildPlatform::LinuxX64))
            .map(|pin| pin.url.clone())
    };
    let shells = pins
        .iter()
        .filter(|pin| pin.id.name == CHROME_HEADLESS_SHELL)
        .count();
    let builds: Vec<&str> = pins
        .iter()
        .filter(|pin| pin.id.kind == ArtifactKind::Browser)
        .map(|pin| pin.id.build.as_str())
        .collect();
    let build = builds[0];
    let mouse_pins_count = pins
        .iter()
        .filter(|pin| pin.id.kind == ArtifactKind::MouseMovements)
        .count();
    let cursory = pins.iter().find(|pin| {
        pin.id.kind == ArtifactKind::MouseMovements && pin.id.name == goodfetch_page::CURSORY_NAME
    });
    let bogazici = pins.iter().find(|pin| {
        pin.id.kind == ArtifactKind::MouseMovements && pin.id.name == goodfetch_page::BOGAZICI_NAME
    });
    let expected_bogazici_pinned =
        option_env!("GOODFETCH_BOGAZICI_ARCHIVE_DIGEST").is_some_and(|text| !text.is_empty());
    assert_eq!(
        (
            linux(CHROME_FOR_TESTING),
            linux(CHROME_HEADLESS_SHELL),
            shells,
            builds.windows(2).all(|pair| pair[0] == pair[1]),
            pins.iter()
                .filter(|pin| pin.id.name == CHROME_HEADLESS_SHELL)
                .all(|pin| pin.archive_digest.is_some()),
            mouse_pins_count,
            cursory.map(|pin| (
                pin.id.name.as_str(),
                pin.platform,
                pin.archive_digest.is_some()
            )),
            bogazici.map(|pin| (
                pin.id.name.as_str(),
                pin.platform,
                pin.url.ends_with("trajectories.csv.gz"),
                pin.archive_digest.is_some()
            )),
            ids.iter().any(|id| {
                id.kind == ArtifactKind::MouseMovements && id.name == goodfetch_page::CURSORY_NAME
            }),
            ids.iter().any(|id| {
                id.kind == ArtifactKind::MouseMovements && id.name == goodfetch_page::BOGAZICI_NAME
            }),
        ),
        (
            Some(format!(
                "https://storage.googleapis.com/chrome-for-testing-public/{build}/linux64/chrome-linux64.zip"
            )),
            Some(format!(
                "https://storage.googleapis.com/chrome-for-testing-public/{build}/linux64/chrome-headless-shell-linux64.zip"
            )),
            BuildPlatform::CHROME_FOR_TESTING.len(),
            true,
            true,
            2,
            Some((goodfetch_page::CURSORY_NAME, None, true)),
            Some((
                goodfetch_page::BOGAZICI_NAME,
                None,
                true,
                expected_bogazici_pinned
            )),
            true,
            true,
        )
    );
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous unit test writes a temporary fixture file to verify content_digest"
)]
fn proving_ground_pins_uses_release_digest_when_pinned_and_stays_unpinned_otherwise() {
    let version = ProductVersion::parse("1.2.3").expect("valid version");
    let unpinned = proving_ground_pins_with_digest(&version, None);
    assert_eq!(unpinned.binary.archive_digest, None);
    assert_eq!(unpinned.binary.digest, Digest::of(&[]));

    let sample_bytes = b"proving-ground-release-binary";
    let raw_digest = Digest::of(sample_bytes);
    let digest_text = raw_digest.to_string();
    let pinned = proving_ground_pins_with_digest(&version, Some(&digest_text));
    let placed_dir = tempfile::tempdir().expect("tempdir");
    let file_name = if cfg!(windows) {
        "goodfetch-proving-ground.exe"
    } else {
        "goodfetch-proving-ground"
    };
    std::fs::write(placed_dir.path().join(file_name), sample_bytes).expect("write placed binary");
    let expected_tree_digest = content_digest(placed_dir.path()).expect("compute tree digest");

    assert_eq!(pinned.binary.archive_digest, Some(raw_digest));
    assert_eq!(pinned.binary.digest, expected_tree_digest);
    assert_ne!(pinned.binary.digest, raw_digest);
}
