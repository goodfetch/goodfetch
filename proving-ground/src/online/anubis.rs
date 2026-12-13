//! Anubis v1.29.0 JWT cookie verification (HS512 and Ed25519 / `EdDSA`) with
//! strict algorithm-to-key-type matching and challenge-mode claim verification
//! for `/anubis`, `/anubis_metarefresh`, and `/anubis_preact` (#168, #4637).

use anyhow::{Result, bail};
use data_encoding::{BASE64, BASE64URL_NOPAD, HEXLOWER_PERMISSIVE};
use ed25519_dalek::{Signature, VerifyingKey};
use hmac::{Hmac, Mac as _};
use hyper::header::{COOKIE, HeaderMap};
use serde::Deserialize;
use sha2::Sha512;

use super::config::AnubisAlgorithm;
use super::{Outcome, Vendor, Verdict};
use crate::clock;
use crate::exchange;

/// The cookie Anubis sets once a client passed its challenge.
const ANUBIS_COOKIE: &str = "techaro.lol-anubis-auth";

/// DER `SubjectPublicKeyInfo` prefix for an Ed25519 public key (RFC 8410).
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// Expected Anubis challenge mode for a route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AnubisMode {
    /// Default proof-of-work route (`/anubis`).
    Pow,
    /// Meta-refresh route (`/anubis_metarefresh`).
    Metarefresh,
    /// Preact JS challenge route (`/anubis_preact`).
    Preact,
}

impl AnubisMode {
    pub(super) fn vendor(self) -> Vendor {
        match self {
            Self::Pow => Vendor::Anubis,
            Self::Metarefresh => Vendor::AnubisMetarefresh,
            Self::Preact => Vendor::AnubisPreact,
        }
    }

    fn matches_claims(self, claims: &AnubisClaims) -> bool {
        let method = claims.method.as_deref().map(str::to_ascii_lowercase);
        let rule = claims.policy_rule.as_deref().map(str::to_ascii_lowercase);
        match self {
            Self::Pow => {
                !matches!(method.as_deref(), Some("metarefresh" | "preact"))
                    && !rule
                        .as_deref()
                        .is_some_and(|name| name.contains("metarefresh") || name.contains("preact"))
            }
            Self::Metarefresh => {
                method.as_deref() == Some("metarefresh")
                    || rule
                        .as_deref()
                        .is_some_and(|name| name.contains("metarefresh"))
            }
            Self::Preact => {
                method.as_deref() == Some("preact")
                    || rule.as_deref().is_some_and(|name| name.contains("preact"))
            }
        }
    }
}

/// Cryptographic key material bound strictly to its configured JWT algorithm.
enum AnubisKey {
    Hs512(Vec<u8>),
    Ed25519(VerifyingKey),
}

/// Configured Anubis JWT verifier for one route/challenge mode.
pub(super) struct Anubis {
    mode: AnubisMode,
    key: AnubisKey,
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: String,
}

#[derive(Deserialize)]
struct AnubisClaims {
    exp: i64,
    nbf: Option<i64>,
    method: Option<String>,
    #[serde(rename = "policyRule")]
    policy_rule: Option<String>,
}

impl Anubis {
    pub(super) fn new(mode: AnubisMode, algorithm: AnubisAlgorithm, raw_key: &str) -> Result<Self> {
        let key = match algorithm {
            AnubisAlgorithm::Hs512 => AnubisKey::Hs512(raw_key.as_bytes().to_vec()),
            AnubisAlgorithm::Ed25519 => AnubisKey::Ed25519(parse_ed25519_public_key(raw_key)?),
        };
        Ok(Self { mode, key })
    }

    pub(super) fn vendor(&self) -> Vendor {
        self.mode.vendor()
    }

    /// Verifies Anubis's cookie fail-closed with strict algorithm/key matching,
    /// expiry validation, and challenge-mode claim enforcement.
    pub(super) fn verify(&self, headers: &HeaderMap) -> Verdict {
        let vendor = self.vendor();
        let failed = |reason| Verdict::new(vendor, Outcome::Failed, reason);
        let token = headers
            .get_all(COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find_map(|cookies| exchange::cookie(cookies, ANUBIS_COOKIE));
        let Some(token) = token else {
            return Verdict::new(vendor, Outcome::Inconclusive, "not_through_anubis");
        };
        let Some(claims) = verify_claims(&self.key, token) else {
            return failed("invalid_cookie");
        };
        let now = i64::try_from(clock::unix_seconds()).unwrap_or(i64::MAX);
        if claims.exp <= now || claims.nbf.is_some_and(|nbf| nbf > now) {
            return failed("expired_cookie");
        }
        if !self.mode.matches_claims(&claims) {
            return failed("wrong_challenge_mode");
        }
        Verdict::passed(vendor)
    }
}

fn verify_claims(key: &AnubisKey, token: &str) -> Option<AnubisClaims> {
    let mut parts = token.split('.');
    let (header, payload, signature) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let decode = |part: &str| BASE64URL_NOPAD.decode(part.as_bytes()).ok();
    let alg = serde_json::from_slice::<JwtHeader>(&decode(header)?)
        .ok()?
        .alg;
    let sig_bytes = decode(signature)?;
    let signing_input = format!("{header}.{payload}");
    match key {
        AnubisKey::Hs512(secret) => {
            if alg != "HS512" {
                return None;
            }
            let mut mac = Hmac::<Sha512>::new_from_slice(secret)
                .expect("invariant: HMAC takes a key of any length");
            mac.update(signing_input.as_bytes());
            mac.verify_slice(&sig_bytes).ok()?;
        }
        AnubisKey::Ed25519(verifying_key) => {
            if alg != "EdDSA" {
                return None;
            }
            let raw: [u8; 64] = sig_bytes.try_into().ok()?;
            let signature = Signature::from_bytes(&raw);
            verifying_key
                .verify_strict(signing_input.as_bytes(), &signature)
                .ok()?;
        }
    }
    serde_json::from_slice(&decode(payload)?).ok()
}

/// Parses a 32-byte Ed25519 public key from 64-char hex, standard/URL base64,
/// or a PEM-encoded `SubjectPublicKeyInfo` (`PUBLIC KEY`) block.
fn parse_ed25519_public_key(raw: &str) -> Result<VerifyingKey> {
    let trimmed = raw.trim();
    let bytes = if trimmed.starts_with("-----BEGIN PUBLIC KEY-----") {
        let body: String = trimmed
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .map(str::trim)
            .collect();
        let der = BASE64
            .decode(body.as_bytes())
            .map_err(|error| anyhow::anyhow!("invalid Ed25519 PEM base64: {error}"))?;
        if der.len() != 44 || der[..12] != ED25519_SPKI_PREFIX {
            bail!("invalid Ed25519 SPKI PEM public key");
        }
        der[12..].to_vec()
    } else if trimmed.len() == 64
        && let Ok(decoded) = HEXLOWER_PERMISSIVE.decode(trimmed.as_bytes())
    {
        decoded
    } else if let Ok(decoded) = BASE64URL_NOPAD.decode(trimmed.as_bytes())
        && decoded.len() == 32
    {
        decoded
    } else if let Ok(decoded) = BASE64.decode(trimmed.as_bytes())
        && decoded.len() == 32
    {
        decoded
    } else {
        bail!(
            "Anubis Ed25519 public key must be 32 raw bytes encoded as 64-char hex, base64, base64url, or SPKI PEM"
        );
    };
    let key_bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("Anubis Ed25519 public key must decode to 32 bytes"))?;
    VerifyingKey::from_bytes(&key_bytes)
        .map_err(|error| anyhow::anyhow!("invalid Anubis Ed25519 public key: {error}"))
}
