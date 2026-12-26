#![expect(
    clippy::disallowed_methods,
    reason = "unit tests write temporary cache fixtures and seed Entropy directly (ADR 0059)"
)]

use std::path::Path;

use goodfetch_engine::browser_cache::content_digest;
use goodfetch_engine::pinned_download::Digest;
use goodfetch_protocol::browser_cache::ArtifactKind;

use super::recordings::BOGAZICI_FILE;
use super::{
    BOGAZICI_NAME, BOGAZICI_VERSION, bogazici_pin, bogazici_pin_with_digest,
    bogazici_replacement_path,
};

/// Boğaziçi's pinned artifact is a runtime Browser cache download of kind
/// `mouse_movements` targeting `v2`, carrying `None` archive digest until a
/// curated subset release digest is fixed, computing the matching Browser cache
/// tree digest when a digest is pinned, and resolving its replacement path
/// inside the cache.
#[test]
fn bogazici_pin_targets_mouse_movements_cache_entry_and_computes_tree_digest() {
    let default_pin = bogazici_pin();
    assert_eq!(default_pin.id.kind, ArtifactKind::MouseMovements);
    assert_eq!(default_pin.id.name, BOGAZICI_NAME);
    assert_eq!(default_pin.id.build, BOGAZICI_VERSION);
    assert_eq!(default_pin.platform, None);
    assert!(default_pin.url.starts_with("https://"));
    assert!(!default_pin.url.contains('?'));
    assert!(default_pin.url.ends_with(BOGAZICI_FILE));
    assert_eq!(default_pin.archive_digest, None);
    assert_eq!(default_pin.digest, Digest::of(&[]));
    assert!(default_pin.application_settings.is_empty());

    let sample_bytes = b"bogazici-curated-gzip-sample";
    let raw_digest = Digest::of(sample_bytes);
    let pinned = bogazici_pin_with_digest(Some(raw_digest));
    assert_eq!(pinned.id, default_pin.id);
    assert_eq!(pinned.url, default_pin.url);
    assert_eq!(pinned.archive_digest, Some(raw_digest));

    let placed_dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(placed_dir.path().join(BOGAZICI_FILE), sample_bytes)
        .expect("write placed fixture");
    let expected_tree_digest = content_digest(placed_dir.path()).expect("compute tree digest");
    assert_eq!(pinned.digest, expected_tree_digest);
    assert_ne!(pinned.digest, raw_digest);

    assert!(
        bogazici_replacement_path(Path::new("/cache"))
            .ends_with("mouse_movements/bogazici/trajectories.csv.gz")
    );
}
