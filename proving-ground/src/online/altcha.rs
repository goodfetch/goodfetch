//! ALTCHA v3.8.0 proof-of-work (v1 SHA-256, Protocol v2 PBKDF2-SHA256 and
//! Argon2id) and HIS v2 (Human Interaction Signature) server-side challenge
//! issuance and fail-closed verification (#168, #4637).

use std::collections::{HashMap, HashSet};

use anyhow::{Result, bail};
use argon2::{
    Algorithm as Argon2Algorithm, Argon2, Params as Argon2Params, Version as Argon2Version,
};
use data_encoding::{BASE64, HEXLOWER, HEXLOWER_PERMISSIVE};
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
    /// Open single-use challenge identifiers (v1 salt or v2 nonce).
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
    #[serde(skip_serializing_if = "Option::is_none")]
    counter_mode: Option<String>,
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
                let challenge = issue_v2_challenge(
                    &self.key,
                    self.algorithm,
                    self.cost,
                    self.memory_cost,
                    self.parallelism,
                    &self.key_prefix,
                    &derived,
                    expires,
                );
                issued.open.insert(challenge.parameters.nonce.clone());
                Reply::json(StatusCode::OK, &challenge)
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
        match verify_v2_payload(&self.key, self.algorithm, json) {
            Ok(nonce) => {
                if !self.issued.lock().open.remove(&nonce) {
                    return Verdict::new(Vendor::Altcha, Outcome::Failed, "unknown_challenge");
                }
                Verdict::passed(Vendor::Altcha)
            }
            Err(reason) => Verdict::new(Vendor::Altcha, Outcome::Failed, reason),
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared ALTCHA Protocol v2 challenge builder for both PoW and HIS-gated routes"
)]
fn issue_v2_challenge(
    key: &[u8],
    algorithm: AltchaAlgorithm,
    cost: u32,
    memory_cost: u32,
    parallelism: u32,
    key_prefix: &str,
    derived: &[u8],
    expires_at: u64,
) -> AltchaV2Challenge {
    let (nonce_bytes, salt_bytes) = derived.split_at(16);
    let parameters = AltchaV2Parameters {
        algorithm: algorithm.wire_name().to_owned(),
        cost,
        counter_mode: None,
        key_length: V2_KEY_LENGTH,
        key_prefix: key_prefix.to_owned(),
        nonce: HEXLOWER.encode(nonce_bytes),
        salt: HEXLOWER.encode(salt_bytes),
        memory_cost: (algorithm == AltchaAlgorithm::Argon2id).then_some(memory_cost),
        parallelism: (algorithm == AltchaAlgorithm::Argon2id).then_some(parallelism),
        expires_at,
    };
    let canonical = serde_json_canonicalizer::to_string(&parameters)
        .expect("invariant: ALTCHA v2 parameters serialize to canonical JSON");
    let signature = HEXLOWER.encode(&hmac_sha256(key, canonical.as_bytes()));
    AltchaV2Challenge {
        parameters,
        signature,
    }
}

fn verify_v2_payload(
    key: &[u8],
    expected_algorithm: AltchaAlgorithm,
    json: &[u8],
) -> std::result::Result<String, &'static str> {
    let Ok(payload) = serde_json::from_slice::<AltchaV2Payload>(json) else {
        if serde_json::from_slice::<AltchaV1Solution>(json).is_ok() {
            return Err("algorithm_mismatch");
        }
        return Err("malformed_solution");
    };
    let params = &payload.challenge.parameters;
    if params.algorithm != expected_algorithm.wire_name() {
        return Err("algorithm_mismatch");
    }
    let Ok(canonical) = serde_json_canonicalizer::to_string(params) else {
        return Err("malformed_solution");
    };
    let expected_sig = HEXLOWER.encode(&hmac_sha256(key, canonical.as_bytes()));
    if !same_secret(
        expected_sig.as_bytes(),
        payload.challenge.signature.as_bytes(),
    ) {
        return Err("bad_signature");
    }
    if params.key_length == 0 || params.key_length > 64 {
        return Err("malformed_solution");
    }
    let Ok(derived) = derive_v2_key(expected_algorithm, params, payload.solution.counter) else {
        return Err("malformed_solution");
    };
    let derived_hex = HEXLOWER.encode(&derived);
    if !derived_hex.starts_with(&params.key_prefix)
        || !same_secret(
            derived_hex.as_bytes(),
            payload.solution.derived_key.to_ascii_lowercase().as_bytes(),
        )
    {
        return Err("wrong_solution");
    }
    if params.expires_at <= clock::unix_seconds() {
        return Err("expired");
    }
    Ok(params.nonce.clone())
}

/// Derives an ALTCHA Protocol v2 key matching `altcha-org/altcha-lib` `src/v2/pow.ts`:
/// hex-decodes `nonce` and `salt` into raw bytes and appends `counter` as a 4-byte
/// big-endian `uint32` (default `counterMode = "uint32"`) or UTF-8 decimal digits
/// when `counterMode = "string"`.
fn derive_v2_key(
    algorithm: AltchaAlgorithm,
    params: &AltchaV2Parameters,
    counter: u64,
) -> Result<Vec<u8>> {
    let nonce_bytes = HEXLOWER_PERMISSIVE
        .decode(params.nonce.as_bytes())
        .map_err(|error| anyhow::anyhow!("invalid hex nonce: {error}"))?;
    let salt_bytes = HEXLOWER_PERMISSIVE
        .decode(params.salt.as_bytes())
        .map_err(|error| anyhow::anyhow!("invalid hex salt: {error}"))?;
    let mut password = Vec::with_capacity(nonce_bytes.len() + 16);
    password.extend_from_slice(&nonce_bytes);
    match params.counter_mode.as_deref().unwrap_or("uint32") {
        "uint32" => {
            let counter_u32 = u32::try_from(counter)
                .map_err(|_| anyhow::anyhow!("counter exceeds uint32 range"))?;
            password.extend_from_slice(&counter_u32.to_be_bytes());
        }
        "string" => {
            password.extend_from_slice(counter.to_string().as_bytes());
        }
        other => bail!("unsupported counterMode `{other}`"),
    }
    let mut output = vec![0_u8; params.key_length];
    match algorithm {
        AltchaAlgorithm::Pbkdf2Sha256 => {
            if params.cost == 0 {
                bail!("zero PBKDF2 cost");
            }
            pbkdf2_hmac::<Sha256>(&password, &salt_bytes, params.cost, &mut output);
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
                .hash_password_into(&password, &salt_bytes, &mut output)
                .map_err(|error| anyhow::anyhow!("Argon2id derivation failed: {error}"))?;
            Ok(output)
        }
        AltchaAlgorithm::Sha256 => bail!("SHA-256 is Protocol v1, not v2"),
    }
}

/// Request body posted by `altcha@3.9.0`'s `<altcha-widget>` `Collector.export()`
/// after receiving `{ "his": { "url": "..." } }` from `GET /altcha_his/challenge`.
#[derive(Deserialize)]
struct HisRequest {
    his: HisCollectorExport,
}

/// Wire schema emitted by `altcha@3.9.0` `Collector.export()`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HisCollectorExport {
    v: u8,
    time: u64,
    #[serde(default)]
    webdriver: bool,
    #[serde(default)]
    untrusted: u32,
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "wire field emitted by altcha@3.9.0 Collector.export()"
    )]
    max_touch_points: u32,
    /// `[clientX, clientY, timestamp, duration, offsetX, offsetY, pointerType, moves]`
    #[serde(default)]
    click: Vec<Vec<i64>>,
    /// `[relTime, tabIndex, tagCode, focusInteraction]`
    #[serde(default)]
    focus: Vec<Vec<i64>>,
    /// `[timestamp, duration]`
    #[serde(default)]
    key: Vec<Vec<i64>>,
    /// `[clientX, clientY, timestamp]`
    #[serde(default)]
    pointer: Vec<Vec<i64>>,
    /// `[scrollY, timestamp]`
    #[serde(default)]
    scroll: Vec<Vec<i64>>,
    /// `[clientX, clientY, timestamp, ...]`
    #[serde(default)]
    touch: Vec<Vec<i64>>,
}

#[derive(Clone, Copy)]
struct HisEvaluation {
    score: f64,
    failure_reason: Option<&'static str>,
}

struct HisIssued {
    count: u64,
    open: HashMap<String, HisEvaluation>,
}

/// ALTCHA v3.8.0 HIS v2 (Human Interaction Signature) behavioral verifier (`challenges/17`).
///
/// Implements the real `altcha@3.9.0` two-step HIS handshake:
/// 1. `GET /altcha_his/challenge` returns `{ "his": { "url": "/altcha_his/challenge..." } }`.
/// 2. The widget posts `{ "his": <Collector.export()> }` to that URL.
/// 3. The server scores the behavioral telemetry, binds the evaluation to a single-use
///    signed ALTCHA Protocol v2 challenge, and enforces both `PoW` and HIS on `POST /altcha_his/verify`.
pub(super) struct AltchaHis {
    key: Vec<u8>,
    min_samples: usize,
    min_duration_ms: u64,
    max_score: f64,
    cost: u32,
    key_prefix: String,
    issued: Mutex<HisIssued>,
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
            cost: section.cost.unwrap_or(DEFAULT_PBKDF2_COST),
            key_prefix: section
                .key_prefix
                .as_deref()
                .unwrap_or(DEFAULT_V2_KEY_PREFIX)
                .to_ascii_lowercase(),
            issued: Mutex::new(HisIssued {
                count: 0,
                open: HashMap::new(),
            }),
        }
    }

    pub(super) fn reset(&self) {
        let mut issued = self.issued.lock();
        issued.count = 0;
        issued.open.clear();
    }

    /// Step 1 (`GET /altcha_his/challenge`): tells `altcha@3.9.0` to POST its
    /// `Collector.export()` HIS v2 snapshot before receiving a Protocol v2 challenge.
    pub(super) fn challenge_request(trial: Option<&str>) -> Reply {
        let suffix = trial.map(|id| format!("?trial={id}")).unwrap_or_default();
        Reply::json(
            StatusCode::OK,
            &serde_json::json!({
                "his": {
                    "url": format!("/altcha_his/challenge{suffix}"),
                }
            }),
        )
    }

    /// Step 2 (`POST /altcha_his/challenge`): evaluates `altcha@3.9.0`'s posted
    /// `Collector.export()` behavioral telemetry and issues a real signed ALTCHA
    /// Protocol v2 challenge bound to the server-side HIS evaluation.
    pub(super) fn challenge_from_his(&self, body: &[u8]) -> Reply {
        let Ok(request) = serde_json::from_slice::<HisRequest>(body) else {
            return Reply::error(StatusCode::BAD_REQUEST, "malformed_his");
        };
        if request.his.v != 2 || request.his.time == 0 {
            return Reply::error(StatusCode::BAD_REQUEST, "unsupported_his_version");
        }
        let evaluation = self.evaluate_his(&request.his);

        let mut issued = self.issued.lock();
        if issued.open.len() >= ALTCHA_OPEN_LIMIT {
            return Reply::error(StatusCode::SERVICE_UNAVAILABLE, "too_many_open_challenges");
        }
        let place = issued.count;
        issued.count += 1;
        let derived = hmac_sha256(&self.key, format!("his-v2 {place}").as_bytes());
        let expires = clock::unix_seconds() + ALTCHA_LIFETIME_SECONDS;
        let challenge = issue_v2_challenge(
            &self.key,
            AltchaAlgorithm::Pbkdf2Sha256,
            self.cost,
            0,
            0,
            &self.key_prefix,
            &derived,
            expires,
        );
        issued
            .open
            .insert(challenge.parameters.nonce.clone(), evaluation);
        Reply::json(
            StatusCode::OK,
            &serde_json::json!({
                "parameters": challenge.parameters,
                "signature": challenge.signature,
                "hisResult": {
                    "score": evaluation.score,
                    "passed": evaluation.failure_reason.is_none(),
                }
            }),
        )
    }

    fn evaluate_his(&self, his: &HisCollectorExport) -> HisEvaluation {
        if his.webdriver {
            return HisEvaluation {
                score: 1.0,
                failure_reason: Some("webdriver_detected"),
            };
        }
        if his.untrusted > 0 {
            return HisEvaluation {
                score: 0.95,
                failure_reason: Some("untrusted_interaction"),
            };
        }
        let Some(metrics) = collect_his_metrics(his) else {
            return HisEvaluation {
                score: 0.9,
                failure_reason: Some("non_monotonic_interaction"),
            };
        };
        if metrics.total_samples < self.min_samples {
            return HisEvaluation {
                score: 0.85,
                failure_reason: Some("insufficient_interaction"),
            };
        }
        if metrics.duration_ms < self.min_duration_ms {
            return HisEvaluation {
                score: 0.8,
                failure_reason: Some("interaction_too_fast"),
            };
        }

        let samples_f = f64::from(u32::try_from(metrics.total_samples).unwrap_or(u32::MAX));
        let min_samples_f = f64::from(u32::try_from(self.min_samples.max(1)).unwrap_or(u32::MAX));
        let channels_f = f64::from(metrics.active_channels);
        let sample_factor = (samples_f / (min_samples_f * 2.0)).min(1.0);
        let channel_factor = (channels_f / 3.0).min(1.0);
        let richness = 0.5 * sample_factor + 0.5 * channel_factor;
        let score = ((0.5 * (1.0 - richness)) * 1000.0).round() / 1000.0;
        let failure_reason = (score > self.max_score).then_some("high_bot_score");
        HisEvaluation {
            score,
            failure_reason,
        }
    }

    /// Step 3 (`POST /altcha_his/verify`): verifies the Protocol v2 `PoW` solution
    /// and enforces the single-use server-side HIS evaluation bound to its nonce.
    pub(super) fn verify(&self, payload: Option<String>) -> Verdict {
        let failed = |reason| Verdict::new(Vendor::AltchaHis, Outcome::Failed, reason);
        let Some(payload) = payload.filter(|payload| !payload.is_empty()) else {
            return failed("missing_token");
        };
        let Ok(json) = BASE64.decode(payload.as_bytes()) else {
            return failed("malformed_solution");
        };
        let nonce = match verify_v2_payload(&self.key, AltchaAlgorithm::Pbkdf2Sha256, &json) {
            Ok(nonce) => nonce,
            Err(reason) => return failed(reason),
        };
        let Some(evaluation) = self.issued.lock().open.remove(&nonce) else {
            return failed("unknown_challenge");
        };
        if let Some(reason) = evaluation.failure_reason {
            return Verdict {
                score: Some(evaluation.score),
                ..failed(reason)
            };
        }
        Verdict {
            score: Some(evaluation.score),
            ..Verdict::passed(Vendor::AltchaHis)
        }
    }
}

struct HisMetrics {
    total_samples: usize,
    duration_ms: u64,
    active_channels: u32,
}

fn collect_his_metrics(his: &HisCollectorExport) -> Option<HisMetrics> {
    let pointer_ts = extract_timestamps(&his.pointer, 2)?;
    let click_ts = extract_timestamps(&his.click, 2)?;
    let touch_ts = extract_timestamps(&his.touch, 2)?;
    let scroll_ts = extract_timestamps(&his.scroll, 1)?;
    let key_ts = extract_timestamps(&his.key, 0)?;
    let focus_ts = extract_timestamps(&his.focus, 0)?;

    let total_samples = pointer_ts.len()
        + click_ts.len()
        + touch_ts.len()
        + scroll_ts.len()
        + key_ts.len()
        + focus_ts.len();

    let mut min_ts: Option<u64> = None;
    let mut max_ts: Option<u64> = None;
    for ts in pointer_ts
        .iter()
        .chain(&click_ts)
        .chain(&touch_ts)
        .chain(&scroll_ts)
        .chain(&key_ts)
    {
        min_ts = Some(min_ts.map_or(*ts, |current| current.min(*ts)));
        max_ts = Some(max_ts.map_or(*ts, |current| current.max(*ts)));
    }
    let duration_ms = match (min_ts, max_ts) {
        (Some(lo), Some(hi)) => hi.saturating_sub(lo),
        _ => match (focus_ts.first(), focus_ts.last()) {
            (Some(lo), Some(hi)) => hi.saturating_sub(*lo),
            _ => 0,
        },
    };
    let active_channels = [
        !pointer_ts.is_empty(),
        !click_ts.is_empty(),
        !touch_ts.is_empty(),
        !scroll_ts.is_empty(),
        !key_ts.is_empty(),
        !focus_ts.is_empty(),
    ]
    .into_iter()
    .filter(|active| *active)
    .count();

    Some(HisMetrics {
        total_samples,
        duration_ms,
        active_channels: u32::try_from(active_channels).unwrap_or(u32::MAX),
    })
}

/// Extracts monotonically non-decreasing non-negative timestamps at `index` from
/// a HIS v2 sample channel; returns `None` if any sample is malformed or moves
/// backwards in time.
fn extract_timestamps(samples: &[Vec<i64>], index: usize) -> Option<Vec<u64>> {
    let mut out = Vec::with_capacity(samples.len());
    let mut prev: Option<u64> = None;
    for sample in samples {
        let raw = *sample.get(index)?;
        let ts = u64::try_from(raw).ok()?;
        if let Some(last) = prev
            && ts < last
        {
            return None;
        }
        prev = Some(ts);
        out.push(ts);
    }
    Some(out)
}

/// ALTCHA v3.9.0 widget markup for proof-of-work (`/altcha`) or HIS v2 (`/altcha_his`).
pub(super) fn widget(route: &str, trial_suffix: &str) -> String {
    format!(
        r#"<script async defer src="https://cdn.jsdelivr.net/npm/altcha@3.9.0/dist/main/altcha.js" type="module"></script><altcha-widget challenge="/{route}/challenge{trial_suffix}"></altcha-widget>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Independent `altcha-org/altcha-lib` v2 `PasswordBuffer` + `hexToBuffer`
    /// test vectors (`nonce = 0102..10`, `salt = 1112..20`, `cost = 100`, `counter = 42`).
    #[test]
    fn derive_v2_key_matches_upstream_altcha_lib_v2_vectors() {
        let mut params = AltchaV2Parameters {
            algorithm: "PBKDF2/SHA-256".to_owned(),
            cost: 100,
            counter_mode: None,
            key_length: 32,
            key_prefix: "a5".to_owned(),
            nonce: "0102030405060708090a0b0c0d0e0f10".to_owned(),
            salt: "1112131415161718191a1b1c1d1e1f20".to_owned(),
            memory_cost: None,
            parallelism: None,
            expires_at: 4_000_000_000,
        };
        let derived_uint32 = derive_v2_key(AltchaAlgorithm::Pbkdf2Sha256, &params, 42)
            .expect("uint32 PBKDF2 derivation");
        assert_eq!(
            HEXLOWER.encode(&derived_uint32),
            "a559af866ba168687534d1dfc87a505e3fa8d3c99bb798b8e84e2f6f3b28bbaa"
        );

        params.counter_mode = Some("string".to_owned());
        let derived_string = derive_v2_key(AltchaAlgorithm::Pbkdf2Sha256, &params, 42)
            .expect("string PBKDF2 derivation");
        assert_eq!(
            HEXLOWER.encode(&derived_string),
            "85ec57cc55d582c51e75aa53285e656a1e075aa3de9f0bda48b4ab8b2c1bba10"
        );
    }
}
