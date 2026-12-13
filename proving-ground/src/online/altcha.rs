//! ALTCHA v3.8.0 proof-of-work (v1 SHA-256, Protocol v2 PBKDF2-SHA256 and
//! Argon2id) and HIS v2 (Human Interaction Signature) server-side challenge
//! issuance and fail-closed verification (#168, #4637).

use std::collections::HashSet;

use anyhow::{Result, bail};
use argon2::{
    Algorithm as Argon2Algorithm, Argon2, Params as Argon2Params, Version as Argon2Version,
};
use data_encoding::{BASE64, HEXLOWER};
use hyper::StatusCode;
use pbkdf2::pbkdf2_hmac;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::config::{AltchaAlgorithm, AltchaHisSection, AltchaSection};
use super::{Outcome, Vendor, Verdict, hmac_sha256, same_secret};
use crate::clock;
use crate::exchange::Reply;
use crate::sync::Mutex;

/// ALTCHA's v1 difficulty when the configuration sets none: its own default.
const ALTCHA_MAX_NUMBER: u64 = 1_000_000;

/// How long an issued ALTCHA or HIS v2 challenge may be solved.
const ALTCHA_LIFETIME_SECONDS: u64 = 600;

/// The most ALTCHA challenges open at once; past it, none is issued.
const ALTCHA_OPEN_LIMIT: usize = 10_000;

/// Default PBKDF2-SHA256 iteration cost for ALTCHA Protocol v2.
const DEFAULT_PBKDF2_COST: u32 = 5_000;

/// Default Argon2id time cost for ALTCHA Protocol v2.
const DEFAULT_ARGON2_COST: u32 = 2;

/// Default Argon2id memory cost in KiB for ALTCHA Protocol v2.
const DEFAULT_ARGON2_MEMORY_KIB: u32 = 16_384;

/// Default Argon2id parallelism (lanes) for ALTCHA Protocol v2.
const DEFAULT_ARGON2_PARALLELISM: u32 = 1;

/// Derived key length in bytes for ALTCHA Protocol v2.
const V2_KEY_LENGTH: usize = 32;

/// Default lowercase hex prefix for ALTCHA Protocol v2 derived keys.
const DEFAULT_V2_KEY_PREFIX: &str = "00";

/// Default minimum behavioral sample count for HIS v2.
const DEFAULT_HIS_MIN_SAMPLES: usize = 5;

/// Default minimum behavioral interaction span (ms) for HIS v2.
const DEFAULT_HIS_MIN_DURATION_MS: u64 = 150;

/// Default maximum automation risk score (`0.0..=1.0`) for HIS v2.
const DEFAULT_HIS_MAX_SCORE: f64 = 0.5;

/// Recognized human-interaction DOM event types in HIS v2 samples.
const HIS_HUMAN_EVENT_TYPES: [&str; 9] = [
    "pointermove",
    "pointerdown",
    "pointerup",
    "touchstart",
    "touchmove",
    "touchend",
    "scroll",
    "keydown",
    "focus",
];

/// ALTCHA's key, algorithm parameters, and open challenges not yet accepted.
pub(super) struct Altcha {
    key: Vec<u8>,
    algorithm: AltchaAlgorithm,
    max_number: u64,
    cost: u32,
    memory_cost: u32,
    parallelism: u32,
    key_prefix: String,
    issued: Mutex<Issued>,
}

struct Issued {
    /// How many challenges were issued: each one's salt/nonce derives from it.
    count: u64,
    /// Open single-use challenge identifiers (v1 salt or v2/HIS nonce).
    open: HashSet<String>,
}

/// ALTCHA v1 solution posted by the widget.
#[derive(Deserialize)]
struct AltchaV1Solution {
    algorithm: String,
    challenge: String,
    number: u64,
    salt: String,
    signature: String,
}

/// ALTCHA Protocol v2 challenge parameter block signed with RFC 8785 canonical JSON.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AltchaV2Parameters {
    algorithm: String,
    cost: u32,
    key_length: usize,
    key_prefix: String,
    nonce: String,
    salt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_cost: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallelism: Option<u32>,
    expires_at: u64,
}

/// Signed ALTCHA Protocol v2 challenge envelope.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct AltchaV2Challenge {
    parameters: AltchaV2Parameters,
    signature: String,
}

/// Client-computed ALTCHA Protocol v2 solution block.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AltchaV2Solution {
    counter: u64,
    derived_key: String,
}

/// Base64-decoded ALTCHA Protocol v2 verification payload.
#[derive(Deserialize)]
struct AltchaV2Payload {
    challenge: AltchaV2Challenge,
    solution: AltchaV2Solution,
}

impl Altcha {
    pub(super) fn new(section: &AltchaSection, key: Vec<u8>) -> Result<Self> {
        let algorithm = section.algorithm.unwrap_or(AltchaAlgorithm::Sha256);
        let cost = match algorithm {
            AltchaAlgorithm::Sha256 => 0,
            AltchaAlgorithm::Pbkdf2Sha256 => section.cost.unwrap_or(DEFAULT_PBKDF2_COST),
            AltchaAlgorithm::Argon2id => section.cost.unwrap_or(DEFAULT_ARGON2_COST),
        };
        let memory_cost = section.memory_cost.unwrap_or(DEFAULT_ARGON2_MEMORY_KIB);
        let parallelism = section.parallelism.unwrap_or(DEFAULT_ARGON2_PARALLELISM);
        let key_prefix = section
            .key_prefix
            .as_deref()
            .unwrap_or(DEFAULT_V2_KEY_PREFIX)
            .to_ascii_lowercase();
        if algorithm == AltchaAlgorithm::Argon2id {
            Argon2Params::new(memory_cost, cost, parallelism, Some(V2_KEY_LENGTH))
                .map_err(|error| anyhow::anyhow!("invalid altcha Argon2id parameters: {error}"))?;
        }
        if algorithm != AltchaAlgorithm::Sha256 && cost == 0 {
            bail!("the altcha section requires a positive cost for Protocol v2 algorithms");
        }
        Ok(Self {
            key,
            algorithm,
            max_number: section.max_number.unwrap_or(ALTCHA_MAX_NUMBER),
            cost,
            memory_cost,
            parallelism,
            key_prefix,
            issued: Mutex::new(Issued {
                count: 0,
                open: HashSet::new(),
            }),
        })
    }

    pub(super) fn reset(&self) {
        let mut issued = self.issued.lock();
        issued.count = 0;
        issued.open.clear();
    }

    /// Issues a new challenge according to the configured algorithm (v1 SHA-256
    /// or Protocol v2 PBKDF2-SHA256 / Argon2id).
    pub(super) fn challenge(&self) -> Reply {
        let mut issued = self.issued.lock();
        if issued.open.len() >= ALTCHA_OPEN_LIMIT {
            return Reply::error(StatusCode::SERVICE_UNAVAILABLE, "too_many_open_challenges");
        }
        let place = issued.count;
        issued.count += 1;
        let derived = hmac_sha256(&self.key, format!("challenge {place}").as_bytes());
        let expires = clock::unix_seconds() + ALTCHA_LIFETIME_SECONDS;
        match self.algorithm {
            AltchaAlgorithm::Sha256 => {
                let (salt_bytes, number_bytes) = derived.split_at(12);
                let salt = format!("{}?expires={expires}", HEXLOWER.encode(salt_bytes));
                let mut number = [0; 8];
                number.copy_from_slice(&number_bytes[..8]);
                let number = u64::from_be_bytes(number) % (self.max_number.saturating_add(1));
                let challenge =
                    HEXLOWER.encode(&Sha256::digest(format!("{salt}{number}").as_bytes()));
                let signature = HEXLOWER.encode(&hmac_sha256(&self.key, challenge.as_bytes()));
                issued.open.insert(salt.clone());
                Reply::json(
                    StatusCode::OK,
                    &serde_json::json!({
                        "algorithm": "SHA-256",
                        "challenge": challenge,
                        "maxnumber": self.max_number,
                        "salt": salt,
                        "signature": signature,
                    }),
                )
            }
            AltchaAlgorithm::Pbkdf2Sha256 | AltchaAlgorithm::Argon2id => {
                let (nonce_bytes, salt_bytes) = derived.split_at(16);
                let nonce = HEXLOWER.encode(nonce_bytes);
                let salt = HEXLOWER.encode(salt_bytes);
                let parameters = AltchaV2Parameters {
                    algorithm: self.algorithm.wire_name().to_owned(),
                    cost: self.cost,
                    key_length: V2_KEY_LENGTH,
                    key_prefix: self.key_prefix.clone(),
                    nonce: nonce.clone(),
                    salt,
                    memory_cost: (self.algorithm == AltchaAlgorithm::Argon2id)
                        .then_some(self.memory_cost),
                    parallelism: (self.algorithm == AltchaAlgorithm::Argon2id)
                        .then_some(self.parallelism),
                    expires_at: expires,
                };
                let canonical = serde_json_canonicalizer::to_string(&parameters)
                    .expect("invariant: ALTCHA v2 parameters serialize to canonical JSON");
                let signature = HEXLOWER.encode(&hmac_sha256(&self.key, canonical.as_bytes()));
                issued.open.insert(nonce);
                Reply::json(
                    StatusCode::OK,
                    &AltchaV2Challenge {
                        parameters,
                        signature,
                    },
                )
            }
        }
    }

    /// Verifies the widget's posted `payload` fail-closed against the configured
    /// algorithm, HMAC signature, cryptographic solution, expiry, and single-use
    /// open challenge set.
    pub(super) fn verify(&self, payload: Option<String>) -> Verdict {
        let failed = |reason| Verdict::new(Vendor::Altcha, Outcome::Failed, reason);
        let Some(payload) = payload.filter(|payload| !payload.is_empty()) else {
            return failed("missing_token");
        };
        let Ok(json) = BASE64.decode(payload.as_bytes()) else {
            return failed("malformed_solution");
        };
        match self.algorithm {
            AltchaAlgorithm::Sha256 => self.verify_v1(&json),
            AltchaAlgorithm::Pbkdf2Sha256 | AltchaAlgorithm::Argon2id => self.verify_v2(&json),
        }
    }

    fn verify_v1(&self, json: &[u8]) -> Verdict {
        let failed = |reason| Verdict::new(Vendor::Altcha, Outcome::Failed, reason);
        let Ok(solution) = serde_json::from_slice::<AltchaV1Solution>(json) else {
            if serde_json::from_slice::<AltchaV2Payload>(json).is_ok() {
                return failed("algorithm_mismatch");
            }
            return failed("malformed_solution");
        };
        if solution.algorithm != "SHA-256" {
            return failed("malformed_solution");
        }
        let signature = HEXLOWER.encode(&hmac_sha256(&self.key, solution.challenge.as_bytes()));
        if !same_secret(signature.as_bytes(), solution.signature.as_bytes()) {
            return failed("bad_signature");
        }
        let hash = Sha256::digest(format!("{}{}", solution.salt, solution.number).as_bytes());
        if HEXLOWER.encode(&hash) != solution.challenge {
            return failed("wrong_solution");
        }
        let expires = solution
            .salt
            .split_once("?expires=")
            .and_then(|(_, expires)| expires.parse::<u64>().ok());
        if expires.is_none_or(|expires| expires <= clock::unix_seconds()) {
            return failed("expired");
        }
        if !self.issued.lock().open.remove(&solution.salt) {
            return failed("unknown_challenge");
        }
        Verdict::passed(Vendor::Altcha)
    }

    fn verify_v2(&self, json: &[u8]) -> Verdict {
        let failed = |reason| Verdict::new(Vendor::Altcha, Outcome::Failed, reason);
        let Ok(payload) = serde_json::from_slice::<AltchaV2Payload>(json) else {
            if serde_json::from_slice::<AltchaV1Solution>(json).is_ok() {
                return failed("algorithm_mismatch");
            }
            return failed("malformed_solution");
        };
        let params = &payload.challenge.parameters;
        if params.algorithm != self.algorithm.wire_name() {
            return failed("algorithm_mismatch");
        }
        let Ok(canonical) = serde_json_canonicalizer::to_string(params) else {
            return failed("malformed_solution");
        };
        let expected_sig = HEXLOWER.encode(&hmac_sha256(&self.key, canonical.as_bytes()));
        if !same_secret(
            expected_sig.as_bytes(),
            payload.challenge.signature.as_bytes(),
        ) {
            return failed("bad_signature");
        }
        if params.key_length == 0 || params.key_length > 64 {
            return failed("malformed_solution");
        }
        let Ok(derived) = derive_v2_key(self.algorithm, params, payload.solution.counter) else {
            return failed("malformed_solution");
        };
        let derived_hex = HEXLOWER.encode(&derived);
        if !derived_hex.starts_with(&params.key_prefix)
            || !same_secret(
                derived_hex.as_bytes(),
                payload.solution.derived_key.to_ascii_lowercase().as_bytes(),
            )
        {
            return failed("wrong_solution");
        }
        if params.expires_at <= clock::unix_seconds() {
            return failed("expired");
        }
        if !self.issued.lock().open.remove(&params.nonce) {
            return failed("unknown_challenge");
        }
        Verdict::passed(Vendor::Altcha)
    }
}

fn derive_v2_key(
    algorithm: AltchaAlgorithm,
    params: &AltchaV2Parameters,
    counter: u64,
) -> Result<Vec<u8>> {
    let password = format!("{}{counter}", params.nonce);
    let mut output = vec![0_u8; params.key_length];
    match algorithm {
        AltchaAlgorithm::Pbkdf2Sha256 => {
            if params.cost == 0 {
                bail!("zero PBKDF2 cost");
            }
            pbkdf2_hmac::<Sha256>(
                password.as_bytes(),
                params.salt.as_bytes(),
                params.cost,
                &mut output,
            );
            Ok(output)
        }
        AltchaAlgorithm::Argon2id => {
            let memory_cost = params
                .memory_cost
                .ok_or_else(|| anyhow::anyhow!("missing memoryCost"))?;
            let parallelism = params
                .parallelism
                .ok_or_else(|| anyhow::anyhow!("missing parallelism"))?;
            let argon_params = Argon2Params::new(
                memory_cost,
                params.cost,
                parallelism,
                Some(params.key_length),
            )
            .map_err(|error| anyhow::anyhow!("invalid Argon2id params: {error}"))?;
            let argon2 = Argon2::new(
                Argon2Algorithm::Argon2id,
                Argon2Version::V0x13,
                argon_params,
            );
            argon2
                .hash_password_into(password.as_bytes(), params.salt.as_bytes(), &mut output)
                .map_err(|error| anyhow::anyhow!("Argon2id derivation failed: {error}"))?;
            Ok(output)
        }
        AltchaAlgorithm::Sha256 => bail!("SHA-256 is Protocol v1, not v2"),
    }
}

/// Signed ALTCHA HIS v2 behavioral challenge parameters.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HisChallengeParameters {
    version: u8,
    nonce: String,
    expires_at: u64,
    min_samples: usize,
    min_duration_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct HisChallenge {
    parameters: HisChallengeParameters,
    signature: String,
}

#[derive(Deserialize)]
struct HisSample {
    #[serde(rename = "type")]
    event_type: String,
    time: u64,
}

#[derive(Deserialize)]
struct HisPayload {
    v: u8,
    #[expect(dead_code, reason = "validates presence of HIS v2 session timestamp")]
    t: u64,
    challenge: HisChallenge,
    s: Vec<HisSample>,
    score: Option<f64>,
}

/// ALTCHA HIS v2 (Human Interaction Signature) behavioral verifier (`challenges/17`).
pub(super) struct AltchaHis {
    key: Vec<u8>,
    min_samples: usize,
    min_duration_ms: u64,
    max_score: f64,
    issued: Mutex<Issued>,
}

impl AltchaHis {
    pub(super) fn new(section: &AltchaHisSection, key: Vec<u8>) -> Self {
        Self {
            key,
            min_samples: section.min_samples.unwrap_or(DEFAULT_HIS_MIN_SAMPLES),
            min_duration_ms: section
                .min_duration_ms
                .unwrap_or(DEFAULT_HIS_MIN_DURATION_MS),
            max_score: section.max_score.unwrap_or(DEFAULT_HIS_MAX_SCORE),
            issued: Mutex::new(Issued {
                count: 0,
                open: HashSet::new(),
            }),
        }
    }

    pub(super) fn reset(&self) {
        let mut issued = self.issued.lock();
        issued.count = 0;
        issued.open.clear();
    }

    pub(super) fn challenge(&self) -> Reply {
        let mut issued = self.issued.lock();
        if issued.open.len() >= ALTCHA_OPEN_LIMIT {
            return Reply::error(StatusCode::SERVICE_UNAVAILABLE, "too_many_open_challenges");
        }
        let place = issued.count;
        issued.count += 1;
        let derived = hmac_sha256(&self.key, format!("his-v2 {place}").as_bytes());
        let nonce = HEXLOWER.encode(&derived[..16]);
        let parameters = HisChallengeParameters {
            version: 2,
            nonce: nonce.clone(),
            expires_at: clock::unix_seconds() + ALTCHA_LIFETIME_SECONDS,
            min_samples: self.min_samples,
            min_duration_ms: self.min_duration_ms,
        };
        let canonical = serde_json_canonicalizer::to_string(&parameters)
            .expect("invariant: HIS v2 challenge parameters serialize to canonical JSON");
        let signature = HEXLOWER.encode(&hmac_sha256(&self.key, canonical.as_bytes()));
        issued.open.insert(nonce);
        Reply::json(
            StatusCode::OK,
            &HisChallenge {
                parameters,
                signature,
            },
        )
    }

    pub(super) fn verify(&self, payload: Option<String>) -> Verdict {
        let failed = |reason| Verdict::new(Vendor::AltchaHis, Outcome::Failed, reason);
        if self.key.is_empty() {
            return Verdict::new(
                Vendor::AltchaHis,
                Outcome::Inconclusive,
                "server_misconfigured",
            );
        }
        let Some(payload) = payload.filter(|payload| !payload.is_empty()) else {
            return failed("missing_token");
        };
        let Some(parsed) = BASE64
            .decode(payload.as_bytes())
            .ok()
            .and_then(|json| serde_json::from_slice::<HisPayload>(&json).ok())
        else {
            return failed("malformed_solution");
        };
        if parsed.v != 2 || parsed.challenge.parameters.version != 2 {
            return failed("unsupported_his_version");
        }
        let Ok(canonical) = serde_json_canonicalizer::to_string(&parsed.challenge.parameters)
        else {
            return failed("malformed_solution");
        };
        let expected_sig = HEXLOWER.encode(&hmac_sha256(&self.key, canonical.as_bytes()));
        if !same_secret(
            expected_sig.as_bytes(),
            parsed.challenge.signature.as_bytes(),
        ) {
            return failed("bad_signature");
        }
        if parsed.challenge.parameters.expires_at <= clock::unix_seconds() {
            return failed("expired");
        }
        if parsed.s.len() < self.min_samples {
            return failed("insufficient_interaction");
        }
        let mut prev_time: Option<u64> = None;
        let mut has_human_event = false;
        for sample in &parsed.s {
            if let Some(prev) = prev_time
                && sample.time < prev
            {
                return failed("non_monotonic_interaction");
            }
            prev_time = Some(sample.time);
            let event = sample.event_type.to_ascii_lowercase();
            if HIS_HUMAN_EVENT_TYPES.contains(&event.as_str()) {
                has_human_event = true;
            }
        }
        if !has_human_event {
            return failed("missing_human_events");
        }
        let first_time = parsed.s.first().map_or(0, |sample| sample.time);
        let last_time = parsed.s.last().map_or(0, |sample| sample.time);
        if last_time.saturating_sub(first_time) < self.min_duration_ms {
            return failed("interaction_too_fast");
        }
        if let Some(score) = parsed.score {
            if !score.is_finite() || !(0.0..=1.0).contains(&score) {
                return failed("malformed_solution");
            }
            if score > self.max_score {
                return Verdict {
                    score: Some(score),
                    ..failed("high_bot_score")
                };
            }
        }
        if !self
            .issued
            .lock()
            .open
            .remove(&parsed.challenge.parameters.nonce)
        {
            return failed("unknown_challenge");
        }
        Verdict {
            score: parsed.score,
            ..Verdict::passed(Vendor::AltchaHis)
        }
    }
}

/// ALTCHA v3.8.0 widget markup for proof-of-work (`/altcha`) or HIS v2 (`/altcha_his`).
pub(super) fn widget(route: &str, trial_suffix: &str, his: bool) -> String {
    let his_attr = if his {
        r#" data-his="true" human-interaction-signature"#
    } else {
        ""
    };
    format!(
        r#"<script async defer src="https://cdn.jsdelivr.net/npm/altcha@3.8.0/dist/altcha.min.js" type="module"></script><altcha-widget challengeurl="/{route}/challenge{trial_suffix}"{his_attr}></altcha-widget>"#
    )
}
