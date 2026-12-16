//! Field encryption through the module's interface (spec #564's `run_key`
//! seam): a sealed value opens back to itself only under its Run's key, at
//! its own table, column and row; moved anywhere else, under another Run,
//! or with any bit changed, it does not open. A data key wrapped by a
//! key-encryption key comes back only with that key, for its own Run, and
//! the wrapped bytes hold neither key.

use proptest::prelude::*;
use secrecy::SecretString;

use super::{KeyError, RunKey, Wrapped, sealing};
use goodfetch_protocol::run::RunId;

fn run(name: &str) -> RunId {
    RunId::parse(name).unwrap()
}

/// Layout 1. The fixture data key is bytes 0..32, the nonces 32..56 and
/// 56..80. The row contains a non-ASCII character to exercise byte lengths.
///
/// Covers: `story:4-64`
#[test]
fn stored_run_key_and_field_open_at_the_original_place() {
    let wrapped = Wrapped::from_bytes(vec![
        0x01, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x2b, 0x2c, 0x2d,
        0x2e, 0x2f, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0xa0, 0x39, 0xae, 0xed, 0x55,
        0x95, 0xc1, 0x73, 0xa5, 0xcd, 0x33, 0xcd, 0xa2, 0x2f, 0xec, 0x0d, 0x36, 0x9b, 0x07, 0x5f,
        0xc4, 0x07, 0x6c, 0xf1, 0x0c, 0xc5, 0x76, 0x46, 0xac, 0xe1, 0xf2, 0xb0, 0x8f, 0x9e, 0xe9,
        0xca, 0x9d, 0xa2, 0xe0, 0x37, 0x37, 0x2b, 0x63, 0xb8, 0xd4, 0x2a, 0x5c, 0xd2,
    ]);
    let field = [
        0x01, 0x38, 0x39, 0x3a, 0x3b, 0x3c, 0x3d, 0x3e, 0x3f, 0x40, 0x41, 0x42, 0x43, 0x44, 0x45,
        0x46, 0x47, 0x48, 0x49, 0x4a, 0x4b, 0x4c, 0x4d, 0x4e, 0x4f, 0x68, 0xcf, 0x9c, 0xd1, 0x48,
        0x0e, 0x64, 0x2a, 0x50, 0xc7, 0x96, 0xfa, 0xdb, 0xed, 0x70, 0x89, 0x6d, 0xe6, 0x2e, 0xbf,
        0xb9, 0x94, 0x8c, 0xe3, 0x99, 0x5b, 0x81, 0x58,
    ];
    let key = RunKey::unwrap(run("portal"), &wrapped, &SecretString::from("vector-kek")).unwrap();
    let opened = key
        .open("sessions", "storage_state", "profile-π", &field)
        .unwrap();

    assert_eq!(opened.as_slice(), b"fixture\0data");
}

/// Whether `haystack` holds `needle` anywhere.
fn holds(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// A place a value is sealed at: its table, column and row.
fn place() -> impl Strategy<Value = (String, String, String)> {
    ("[a-z_]{1,8}", "[a-z_]{1,8}", "[0-9a-z]{0,6}")
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Covers: story:4-64
    #[test]
    fn a_sealed_value_opens_back_at_its_place_and_holds_no_plaintext(
        plaintext in proptest::collection::vec(any::<u8>(), 0..256),
        (table, column, row) in place(),
    ) {
        let key = RunKey::generate(run("sealed")).unwrap();

        let sealed = key.seal(&table, &column, &row, &plaintext).unwrap();
        let opened = key.open(&table, &column, &row, &sealed).unwrap();

        prop_assert_eq!(opened.as_slice(), plaintext.as_slice());
        prop_assert!(plaintext.len() < 8 || !holds(&sealed, &plaintext));
    }

    /// Covers: story:4-64
    #[test]
    fn a_sealed_value_moved_to_another_place_does_not_open(
        plaintext in proptest::collection::vec(any::<u8>(), 0..64),
        sealed_at in place(),
        moved_to in place(),
    ) {
        prop_assume!(sealed_at != moved_to);
        let key = RunKey::generate(run("sealed")).unwrap();
        let (table, column, row) = &sealed_at;
        let sealed = key.seal(table, column, row, &plaintext).unwrap();

        let (table, column, row) = &moved_to;
        let opened = key.open(table, column, row, &sealed);

        prop_assert!(matches!(opened, Err(KeyError::DoesNotOpen)));
    }

    /// Covers: story:4-64
    #[test]
    fn a_sealed_value_with_any_bit_changed_does_not_open(
        plaintext in proptest::collection::vec(any::<u8>(), 0..64),
        bit in any::<prop::sample::Index>(),
    ) {
        let key = RunKey::generate(run("sealed")).unwrap();
        let mut sealed = key.seal("t", "c", "1", &plaintext).unwrap();
        let bit = bit.index(sealed.len() * 8);
        sealed[bit / 8] ^= 1 << (bit % 8);

        prop_assert!(matches!(key.open("t", "c", "1", &sealed), Err(KeyError::DoesNotOpen)));
    }

    /// Covers: story:4-64
    #[test]
    fn a_wrapped_data_key_comes_back_only_with_its_key_encryption_key_for_its_run(
        kek in "[ -~]{1,64}",
        other in "[ -~]{1,64}",
        bit in any::<prop::sample::Index>(),
    ) {
        prop_assume!(kek != other);
        let key = RunKey::generate(run("wrapped")).unwrap();
        let kek = SecretString::from(kek);
        let wrapped = key.wrap(&kek).unwrap();
        let sealed = key.seal("t", "c", "1", b"cookie").unwrap();

        let back = RunKey::unwrap(run("wrapped"), &wrapped, &kek).unwrap();
        let with_another = RunKey::unwrap(run("wrapped"), &wrapped, &SecretString::from(other));
        let for_another_run = RunKey::unwrap(run("another"), &wrapped, &kek);
        let mut tampered = wrapped.as_bytes().to_vec();
        let bit = bit.index(tampered.len() * 8);
        tampered[bit / 8] ^= 1 << (bit % 8);
        let tampered = RunKey::unwrap(run("wrapped"), &Wrapped::from_bytes(tampered), &kek);

        let opened = back.open("t", "c", "1", &sealed).unwrap();
        prop_assert_eq!(opened.as_slice(), b"cookie");
        prop_assert!(matches!(with_another, Err(KeyError::DoesNotOpen)));
        prop_assert!(matches!(for_another_run, Err(KeyError::DoesNotOpen)));
        prop_assert!(matches!(tampered, Err(KeyError::DoesNotOpen)));
        let bytes = sealing::unwrap("wrapped", wrapped.as_bytes(), &kek).unwrap();
        prop_assert!(!holds(wrapped.as_bytes(), bytes.as_slice()));
    }
}

/// The same key's bytes at another Run's place open none of the first
/// Run's values: the Run ID is part of each value's associated data.
/// Covers: story:4-64
#[test]
fn a_sealed_value_moved_to_another_run_does_not_open() {
    let kek = SecretString::from("kek");
    let key = RunKey::generate(run("first")).unwrap();
    let sealed = key.seal("t", "c", "1", b"token").unwrap();
    let bytes = sealing::unwrap("first", key.wrap(&kek).unwrap().as_bytes(), &kek).unwrap();

    assert!(matches!(
        (
            sealing::open_field(&bytes, "first", ["t", "c", "1"], &sealed).map(|opened| opened.to_vec()),
            sealing::open_field(&bytes, "second", ["t", "c", "1"], &sealed),
        ),
        (Ok(opened), Err(KeyError::DoesNotOpen)) if opened == b"token"
    ));
}

/// Each name is length-prefixed in the associated data, so moving a
/// character from the table's name to the column's is another place.
/// Covers: story:4-64
#[test]
fn moving_a_character_between_the_names_of_a_place_is_another_place() {
    let key = RunKey::generate(run("first")).unwrap();
    let sealed = key.seal("ab", "c", "1", b"token").unwrap();

    assert!(matches!(
        key.open("a", "bc", "1", &sealed),
        Err(KeyError::DoesNotOpen)
    ));
}

/// Two seals of one value at one place differ: each draws its own nonce.
/// Covers: story:4-64
#[test]
fn two_seals_of_one_value_differ() {
    let key = RunKey::generate(run("first")).unwrap();

    assert_ne!(
        key.seal("t", "c", "1", b"token").unwrap(),
        key.seal("t", "c", "1", b"token").unwrap()
    );
}

/// A Run key's `Debug` shows its Run, never its bytes.
#[test]
fn a_run_keys_debug_shows_no_key() {
    let key = RunKey::generate(run("first")).unwrap();

    assert_eq!(format!("{key:?}"), "RunKey { run_id: \"first\", .. }");
}
