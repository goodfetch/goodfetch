//! Sealing for Runs and Saved identities (ADRs 0015 and 0035, spec #564).
//! Both use XChaCha20-Poly1305 with a random 192-bit nonce and length-prefixed
//! names as associated data. A field names its Run, table, column and row.
//! A Saved identity names itself and `payload` or `binding`. Each wrapped key names its
//! owner. HKDF-SHA256 derives the wrapping key from the key-encryption key's
//! text. A [`RunKey`](super::RunKey) releases its bytes only here.

use chacha20poly1305::aead::{Aead as _, KeyInit as _, Payload};
use chacha20poly1305::{Key, XNonce};
use hkdf::Hkdf;
use secrecy::zeroize::Zeroizing;
use secrecy::{ExposeSecret as _, SecretString};
use sha2::Sha256;

use super::KeyError;

/// The length of a data key, in bytes.
pub(crate) const KEY_LENGTH: usize = 32;

/// The length of a nonce, in bytes.
const NONCE_LENGTH: usize = 24;

/// The first byte of every sealed value and wrapped key: the version of
/// this layout, `version ‖ nonce ‖ ciphertext and tag`.
pub(crate) const LAYOUT: u8 = 1;

/// What a field's associated data starts with.
const FIELD: &[u8] = b"goodfetch run_key field";

/// A persisted format always pairs the same wrapping domain and HKDF info.
pub(crate) struct Wrapping {
    domain: &'static [u8],
    info: &'static [u8],
}

const RUN: Wrapping = Wrapping {
    domain: b"goodfetch run_key wrap",
    info: b"goodfetch run_state key-encryption key",
};

/// Only a Saved identity uses this wrapping domain.
pub(crate) const SAVED_IDENTITY: Wrapping = Wrapping {
    domain: b"goodfetch saved_identity wrap",
    info: b"goodfetch saved_identity key-encryption key",
};

/// Only a Group backup CA private key uses this wrapping domain (ADR 0055).
pub(crate) const GROUP_BACKUP: Wrapping = Wrapping {
    domain: b"goodfetch group_backup ca_key wrap",
    info: b"goodfetch group_backup key-encryption key",
};

fn payload_place(name: &str) -> Vec<u8> {
    associated(b"goodfetch saved_identity field", &[name, "payload"])
}

fn binding_place(name: &str) -> Vec<u8> {
    associated(b"goodfetch saved_identity field", &[name, "binding"])
}

pub(crate) fn seal_identity_payload(
    key: &[u8; KEY_LENGTH],
    name: &str,
    plaintext: &[u8],
) -> Result<Vec<u8>, KeyError> {
    seal(key, &payload_place(name), plaintext)
}

pub(crate) fn open_identity_payload(
    key: &[u8; KEY_LENGTH],
    name: &str,
    sealed: &[u8],
) -> Result<Zeroizing<Vec<u8>>, KeyError> {
    open(key, &payload_place(name), sealed)
}

pub(crate) fn seal_identity_binding(
    key: &[u8; KEY_LENGTH],
    name: &str,
    plaintext: &[u8],
) -> Result<Vec<u8>, KeyError> {
    seal(key, &binding_place(name), plaintext)
}

pub(crate) fn open_identity_binding(
    key: &[u8; KEY_LENGTH],
    name: &str,
    sealed: &[u8],
) -> Result<Zeroizing<Vec<u8>>, KeyError> {
    open(key, &binding_place(name), sealed)
}

/// `plaintext` sealed under `key` for the field of `table` and `column` in
/// the row `row` of the Run `run_id`.
pub(super) fn seal_field(
    key: &[u8; KEY_LENGTH],
    run_id: &str,
    [table, column, row]: [&str; 3],
    plaintext: &[u8],
) -> Result<Vec<u8>, KeyError> {
    seal(
        key,
        &associated(FIELD, &[run_id, table, column, row]),
        plaintext,
    )
}

/// The plaintext of `sealed` under `key`, the field of `table` and
/// `column` in the row `row` of the Run `run_id`.
pub(super) fn open_field(
    key: &[u8; KEY_LENGTH],
    run_id: &str,
    [table, column, row]: [&str; 3],
    sealed: &[u8],
) -> Result<Zeroizing<Vec<u8>>, KeyError> {
    open(
        key,
        &associated(FIELD, &[run_id, table, column, row]),
        sealed,
    )
}

/// The data key `key` of the Run `run_id` wrapped by `kek`.
pub(super) fn wrap(
    key: &[u8; KEY_LENGTH],
    run_id: &str,
    kek: &SecretString,
) -> Result<Vec<u8>, KeyError> {
    RUN.wrap(key, run_id, kek)
}

/// The data key of the Run `run_id` that `wrapped` holds, unwrapped by
/// `kek`.
///
/// # Errors
///
/// `DoesNotOpen` when `kek` is not the key that wrapped it, it was wrapped
/// for another Run, or it changed since.
pub(crate) fn unwrap(
    run_id: &str,
    wrapped: &[u8],
    kek: &SecretString,
) -> Result<Zeroizing<[u8; KEY_LENGTH]>, KeyError> {
    RUN.unwrap(run_id, wrapped, kek)
}

impl Wrapping {
    pub(crate) fn wrap(
        &self,
        key: &[u8; KEY_LENGTH],
        owner: &str,
        kek: &SecretString,
    ) -> Result<Vec<u8>, KeyError> {
        self.wrap_bytes(owner, key, kek)
    }

    pub(crate) fn unwrap(
        &self,
        owner: &str,
        wrapped: &[u8],
        kek: &SecretString,
    ) -> Result<Zeroizing<[u8; KEY_LENGTH]>, KeyError> {
        let opened = self.unwrap_bytes(owner, wrapped, kek)?;
        let mut key = Zeroizing::new([0; KEY_LENGTH]);
        if opened.len() != KEY_LENGTH {
            return Err(KeyError::DoesNotOpen);
        }
        key.copy_from_slice(&opened);
        Ok(key)
    }

    /// Wraps arbitrary secret `plaintext` bytes bound to `owner` under this
    /// format's wrapping domain and HKDF info.
    ///
    /// # Errors
    ///
    /// [`KeyError::NoRandomness`] if the OS generator cannot supply a nonce.
    pub(crate) fn wrap_bytes(
        &self,
        owner: &str,
        plaintext: &[u8],
        kek: &SecretString,
    ) -> Result<Vec<u8>, KeyError> {
        seal(
            &self.wrapping_key(kek),
            &associated(self.domain, &[owner]),
            plaintext,
        )
    }

    /// Unwraps secret bytes wrapped by [`Self::wrap_bytes`] under the same
    /// format, `owner`, and `kek`.
    ///
    /// # Errors
    ///
    /// [`KeyError::DoesNotOpen`] when `kek` is wrong, `owner` differs, or
    /// the ciphertext was modified.
    pub(crate) fn unwrap_bytes(
        &self,
        owner: &str,
        wrapped: &[u8],
        kek: &SecretString,
    ) -> Result<Zeroizing<Vec<u8>>, KeyError> {
        open(
            &self.wrapping_key(kek),
            &associated(self.domain, &[owner]),
            wrapped,
        )
    }

    /// The key that wraps a data key: HKDF-SHA256 of the key-encryption key's
    /// text.
    fn wrapping_key(&self, kek: &SecretString) -> Zeroizing<[u8; KEY_LENGTH]> {
        let mut key = Zeroizing::new([0; KEY_LENGTH]);
        Hkdf::<Sha256>::new(None, kek.expose_secret().as_bytes())
            .expand(self.info, key.as_mut_slice())
            .expect("invariant: 32 bytes is a valid HKDF-SHA256 output length");
        key
    }
}

/// The associated data of `fields` under `domain`: each field's length, as
/// four big-endian bytes, then the field, so no two lists of fields share
/// it.
fn associated(domain: &[u8], fields: &[&str]) -> Vec<u8> {
    let mut data = Vec::with_capacity(
        1 + domain.len() + fields.iter().map(|field| 4 + field.len()).sum::<usize>(),
    );
    data.push(LAYOUT);
    data.extend_from_slice(domain);
    for field in fields {
        let length = u32::try_from(field.len()).expect("invariant: a name is under 4 GiB");
        data.extend_from_slice(&length.to_be_bytes());
        data.extend_from_slice(field.as_bytes());
    }
    data
}
/// `plaintext` sealed under `key` with `associated` as its associated data,
/// a fresh random nonce before it.
#[expect(
    clippy::disallowed_types,
    reason = "sealing is the sole module allowed to construct XChaCha20Poly1305 (ADRs 0015 and 0035)"
)]
fn seal(key: &[u8; KEY_LENGTH], associated: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, KeyError> {
    let mut nonce = [0; NONCE_LENGTH];
    getrandom::fill(&mut nonce).map_err(KeyError::NoRandomness)?;
    let ciphertext = chacha20poly1305::XChaCha20Poly1305::new(Key::from_slice(key))
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad: associated,
            },
        )
        .expect("invariant: XChaCha20-Poly1305 seals any value under 256 GiB");
    let mut sealed = Vec::with_capacity(1 + NONCE_LENGTH + ciphertext.len());
    sealed.push(LAYOUT);
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(&ciphertext);
    Ok(sealed)
}

/// The plaintext of `sealed` under `key` with `associated` as its
/// associated data.
#[expect(
    clippy::disallowed_types,
    reason = "sealing is the sole module allowed to construct XChaCha20Poly1305 (ADRs 0015 and 0035)"
)]
fn open(
    key: &[u8; KEY_LENGTH],
    associated: &[u8],
    sealed: &[u8],
) -> Result<Zeroizing<Vec<u8>>, KeyError> {
    let Some((&LAYOUT, rest)) = sealed.split_first() else {
        return Err(KeyError::DoesNotOpen);
    };
    let Some((nonce, ciphertext)) = rest.split_at_checked(NONCE_LENGTH) else {
        return Err(KeyError::DoesNotOpen);
    };
    chacha20poly1305::XChaCha20Poly1305::new(Key::from_slice(key))
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad: associated,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| KeyError::DoesNotOpen)
}
