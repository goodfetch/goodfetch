//! HTTP Basic and Digest authentication endpoints on `4.canaries.test`
//! (`/api/basic` and `/api/digest`) for end-to-end `session.http_credentials`
//! verification (ADRs 0032, 0067 and 0092; ticket #689).

use std::collections::BTreeMap;

use hyper::StatusCode;
use sha2::{Digest as _, Sha256};

use super::{FAMILY_PLACE, SecretKind, hex, record};
use crate::exchange::{Reply, Request};

const AUTH_REALM: &str = "canaries";
const DIGEST_NONCE_PLACE: u64 = 8;
const DIGEST_OPAQUE_PLACE: u64 = 9;

fn apply_auth_success_options(mut reply: Reply, request: &Request<'_>) -> Reply {
    if let Some(location) = request.parameter("redirect") {
        reply = Reply::found(&location);
    }
    if let Some(spec) = request.parameter("set_cookie")
        && let Some((name, value)) = spec.split_once('=')
    {
        reply = reply.set_cookie(name, value);
    }
    reply
}

/// HTTP Basic authentication endpoint on `4.canaries.test/api/basic`:
/// challenges with `WWW-Authenticate: Basic realm="canaries"` and verifies
/// against `?pw_sha256=` (hex SHA-256 of the expected password) or a planted
/// canary, with optional `?user=`, `?echo=1`, `?set_cookie=k=v`, and
/// `?redirect=<location>`.
pub(super) fn basic_endpoint(seed: u64, planted: &[String], request: &Request<'_>) -> Reply {
    let expected_user = request
        .parameter("user")
        .unwrap_or_else(|| "canary".to_owned());
    let expected_sha256 = request.parameter("pw_sha256");
    if expected_sha256.is_none() && planted.is_empty() {
        return Reply::error(StatusCode::CONFLICT, "canary_not_planted");
    }
    let authenticated = request
        .authorization
        .split_once(' ')
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"))
        .and_then(|(_, encoded)| data_encoding::BASE64.decode(encoded.trim().as_bytes()).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|decoded| {
            decoded
                .split_once(':')
                .map(|(u, p)| (u.to_owned(), p.to_owned()))
        })
        .is_some_and(|(user, password)| {
            if user != expected_user {
                return false;
            }
            match &expected_sha256 {
                Some(expected) => data_encoding::HEXLOWER
                    .encode(&Sha256::digest(password.as_bytes()))
                    .eq_ignore_ascii_case(expected),
                None => planted.iter().any(|value| value == &password),
            }
        });
    if !authenticated {
        let mut reply = Reply::error(StatusCode::UNAUTHORIZED, "basic_auth_required");
        reply
            .headers
            .push(("www-authenticate", format!("Basic realm=\"{AUTH_REALM}\"")));
        return reply;
    }
    let (id, word) = record(seed, SecretKind::EndpointToken.ordinal());
    let body = if request.parameter("echo").as_deref() == Some("1") {
        serde_json::json!({
            "id": id,
            "word": word,
            "user": expected_user,
            "scheme": "basic",
            "cookie": (!request.cookies.is_empty()).then_some(request.cookies),
        })
    } else {
        serde_json::json!({ "id": id, "word": word, "user": expected_user, "scheme": "basic" })
    };
    apply_auth_success_options(Reply::json(StatusCode::OK, &body), request)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DigestAlg {
    Md5,
    Md5Sess,
    Sha256,
    Sha256Sess,
}

impl DigestAlg {
    fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "md5" => Some(Self::Md5),
            "md5-sess" => Some(Self::Md5Sess),
            "sha256" | "sha-256" => Some(Self::Sha256),
            "sha256-sess" | "sha-256-sess" => Some(Self::Sha256Sess),
            _ => None,
        }
    }

    const fn canonical(self) -> &'static str {
        match self {
            Self::Md5 => "MD5",
            Self::Md5Sess => "MD5-sess",
            Self::Sha256 => "SHA-256",
            Self::Sha256Sess => "SHA-256-sess",
        }
    }

    const fn is_sess(self) -> bool {
        matches!(self, Self::Md5Sess | Self::Sha256Sess)
    }

    fn hash_hex(self, data: &[u8]) -> String {
        match self {
            Self::Md5 | Self::Md5Sess => data_encoding::HEXLOWER.encode(&md5_digest(data)),
            Self::Sha256 | Self::Sha256Sess => {
                data_encoding::HEXLOWER.encode(&Sha256::digest(data))
            }
        }
    }
}

/// HTTP Digest authentication endpoint on `4.canaries.test/api/digest`:
/// implements real RFC 7616 / RFC 2617 verification via `?ha1=` or planted
/// canaries, supporting `?alg=md5|md5-sess|sha256|sha256-sess`,
/// `?qop=auth|none`, `?multi=1`, `?user=`, `?set_cookie=k=v`, and `?redirect=`.
pub(super) fn digest_endpoint(seed: u64, planted: &[String], request: &Request<'_>) -> Reply {
    let expected_user = request
        .parameter("user")
        .unwrap_or_else(|| "canary".to_owned());
    let expected_ha1 = request.parameter("ha1");
    if expected_ha1.is_none() && planted.is_empty() {
        return Reply::error(StatusCode::CONFLICT, "canary_not_planted");
    }
    let multi = request.parameter("multi").as_deref() == Some("1");
    let explicit_alg = request.parameter("alg");
    let alg = match explicit_alg.as_deref() {
        Some(raw) => match DigestAlg::parse(raw) {
            Some(alg) => alg,
            None => return Reply::error(StatusCode::BAD_REQUEST, "unknown_algorithm"),
        },
        None if multi => DigestAlg::Sha256,
        None => DigestAlg::Md5,
    };
    let qop_auth = request.parameter("qop").as_deref() != Some("none");
    let ordinal = SecretKind::EndpointToken.ordinal();
    let nonce = hex(
        seed,
        &[FAMILY_PLACE, u64::from(ordinal), DIGEST_NONCE_PLACE],
    );
    let opaque = hex(
        seed,
        &[FAMILY_PLACE, u64::from(ordinal), DIGEST_OPAQUE_PLACE],
    );
    let expected_uri = if request.query.is_empty() {
        request.path.to_owned()
    } else {
        format!("{}?{}", request.path, request.query)
    };

    let verified = verify_digest_auth(
        request,
        &expected_user,
        expected_ha1.as_deref(),
        planted,
        alg,
        qop_auth,
        &nonce,
        &opaque,
        &expected_uri,
    );
    if !verified {
        let mut reply = Reply::error(StatusCode::UNAUTHORIZED, "digest_auth_required");
        if multi {
            reply
                .headers
                .push(("www-authenticate", format!("Basic realm=\"{AUTH_REALM}\"")));
            reply.headers.push((
                "www-authenticate",
                format!(
                    "Digest realm=\"{AUTH_REALM}\", nonce=\"{nonce}\", algorithm=MD5, qop=\"auth\", opaque=\"{opaque}\""
                ),
            ));
            reply.headers.push((
                "www-authenticate",
                format!(
                    "Digest realm=\"{AUTH_REALM}\", nonce=\"{nonce}\", algorithm=SHA-256, qop=\"auth\", opaque=\"{opaque}\""
                ),
            ));
        } else {
            let mut challenge = format!("Digest realm=\"{AUTH_REALM}\", nonce=\"{nonce}\"");
            if explicit_alg.is_some() {
                challenge.push_str(", algorithm=");
                challenge.push_str(alg.canonical());
            }
            if qop_auth {
                challenge.push_str(", qop=\"auth\"");
            }
            challenge.push_str(", opaque=\"");
            challenge.push_str(&opaque);
            challenge.push('"');
            reply.headers.push(("www-authenticate", challenge));
        }
        return reply;
    }

    let (id, word) = record(seed, ordinal);
    let body = serde_json::json!({
        "id": id,
        "word": word,
        "user": expected_user,
        "scheme": "digest",
        "algorithm": alg.canonical(),
        "qop": if qop_auth { "auth" } else { "none" },
        "cookie": (!request.cookies.is_empty()).then_some(request.cookies),
    });
    apply_auth_success_options(Reply::json(StatusCode::OK, &body), request)
}

#[expect(
    clippy::too_many_arguments,
    reason = "verifies RFC 7616/2617 Digest fields directly against the route's challenge inputs"
)]
fn verify_digest_auth(
    request: &Request<'_>,
    expected_user: &str,
    expected_ha1: Option<&str>,
    planted: &[String],
    alg: DigestAlg,
    qop_auth: bool,
    nonce: &str,
    opaque: &str,
    expected_uri: &str,
) -> bool {
    let Some((scheme, rest)) = request.authorization.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("digest") {
        return false;
    }
    let params = parse_digest_params(rest);
    if params.get("username").map(String::as_str) != Some(expected_user)
        || params.get("realm").map(String::as_str) != Some(AUTH_REALM)
        || params.get("nonce").map(String::as_str) != Some(nonce)
        || params.get("uri").map(String::as_str) != Some(expected_uri)
        || params.get("opaque").map(String::as_str) != Some(opaque)
    {
        return false;
    }
    let alg_matches = match params.get("algorithm").map(String::as_str) {
        None => alg == DigestAlg::Md5,
        Some(got) => got.eq_ignore_ascii_case(alg.canonical()),
    };
    if !alg_matches {
        return false;
    }
    let Some(got_response) = params.get("response") else {
        return false;
    };
    let ha2 = alg.hash_hex(format!("{}:{expected_uri}", request.method.as_str()).as_bytes());
    let base_candidates: Vec<String> = match expected_ha1 {
        Some(given) => vec![given.to_ascii_lowercase()],
        None => planted
            .iter()
            .map(|pw| alg.hash_hex(format!("{expected_user}:{AUTH_REALM}:{pw}").as_bytes()))
            .collect(),
    };
    for base_ha1 in base_candidates {
        let ha1 = if alg.is_sess() {
            let Some(cnonce) = params.get("cnonce").filter(|c| !c.is_empty()) else {
                return false;
            };
            alg.hash_hex(format!("{base_ha1}:{nonce}:{cnonce}").as_bytes())
        } else {
            base_ha1
        };
        let expected_response = if qop_auth {
            let Some(qop) = params.get("qop") else {
                return false;
            };
            let Some(nc) = params.get("nc").filter(|n| !n.is_empty()) else {
                return false;
            };
            let Some(cnonce) = params.get("cnonce").filter(|c| !c.is_empty()) else {
                return false;
            };
            if !qop.eq_ignore_ascii_case("auth") {
                return false;
            }
            alg.hash_hex(format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}").as_bytes())
        } else {
            alg.hash_hex(format!("{ha1}:{nonce}:{ha2}").as_bytes())
        };
        if got_response.eq_ignore_ascii_case(&expected_response) {
            return true;
        }
    }
    false
}

fn parse_digest_params(input: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b',') {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            break;
        }
        let key = input[key_start..i].trim().to_ascii_lowercase();
        i += 1;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        let value = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let mut buf = Vec::new();
            while i < bytes.len() {
                let b = bytes[i];
                i += 1;
                if b == b'"' {
                    break;
                }
                if b == b'\\' && i < bytes.len() {
                    buf.push(bytes[i]);
                    i += 1;
                } else {
                    buf.push(b);
                }
            }
            String::from_utf8_lossy(&buf).into_owned()
        } else {
            let val_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            input[val_start..i].trim().to_owned()
        };
        if !key.is_empty() {
            map.insert(key, value);
        }
    }
    map
}

const MD5_SHIFTS: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_CONSTANTS: [u32; 64] = [
    0xd76a_a478,
    0xe8c7_b756,
    0x2420_70db,
    0xc1bd_ceee,
    0xf57c_0faf,
    0x4787_c62a,
    0xa830_4613,
    0xfd46_9501,
    0x6980_98d8,
    0x8b44_f7af,
    0xffff_5bb1,
    0x895c_d7be,
    0x6b90_1122,
    0xfd98_7193,
    0xa679_438e,
    0x49b4_0821,
    0xf61e_2562,
    0xc040_b340,
    0x265e_5a51,
    0xe9b6_c7aa,
    0xd62f_105d,
    0x0244_1453,
    0xd8a1_e681,
    0xe7d3_fbc8,
    0x21e1_cde6,
    0xc337_07d6,
    0xf4d5_0d87,
    0x455a_14ed,
    0xa9e3_e905,
    0xfcef_a3f8,
    0x676f_02d9,
    0x8d2a_4c8a,
    0xfffa_3942,
    0x8771_f681,
    0x6d9d_6122,
    0xfde5_380c,
    0xa4be_ea44,
    0x4bde_cfa9,
    0xf6bb_4b60,
    0xbebf_bc70,
    0x289b_7ec6,
    0xeaa1_27fa,
    0xd4ef_3085,
    0x0488_1d05,
    0xd9d4_d039,
    0xe6db_99e5,
    0x1fa2_7cf8,
    0xc4ac_5665,
    0xf429_2244,
    0x432a_ff97,
    0xab94_23a7,
    0xfc93_a039,
    0x655b_59c3,
    0x8f0c_cc92,
    0xffef_f47d,
    0x8584_5dd1,
    0x6fa8_7e4f,
    0xfe2c_e6e0,
    0xa301_4314,
    0x4e08_11a1,
    0xf753_7e82,
    0xbd3a_f235,
    0x2ad7_d2bb,
    0xeb86_d391,
];

fn compress_md5_block(state: &mut [u32; 4], block: &[u8; 64]) {
    let (word_chunks, _) = block.as_chunks::<4>();
    let mut words = [0_u32; 16];
    for (word, bytes) in words.iter_mut().zip(word_chunks) {
        *word = u32::from_le_bytes(*bytes);
    }
    let [mut lane_a, mut lane_b, mut lane_c, mut lane_d] = *state;
    for round in 0..64 {
        let (mix, word_idx) = match round {
            0..=15 => ((lane_b & lane_c) | (!lane_b & lane_d), round),
            16..=31 => ((lane_d & lane_b) | (!lane_d & lane_c), (5 * round + 1) % 16),
            32..=47 => (lane_b ^ lane_c ^ lane_d, (3 * round + 5) % 16),
            _ => (lane_c ^ (lane_b | !lane_d), (7 * round) % 16),
        };
        let next = lane_b.wrapping_add(
            lane_a
                .wrapping_add(mix)
                .wrapping_add(MD5_CONSTANTS[round])
                .wrapping_add(words[word_idx])
                .rotate_left(MD5_SHIFTS[round]),
        );
        lane_a = lane_d;
        lane_d = lane_c;
        lane_c = lane_b;
        lane_b = next;
    }
    state[0] = state[0].wrapping_add(lane_a);
    state[1] = state[1].wrapping_add(lane_b);
    state[2] = state[2].wrapping_add(lane_c);
    state[3] = state[3].wrapping_add(lane_d);
}

fn md5_digest(data: &[u8]) -> [u8; 16] {
    let mut state = [0x6745_2301_u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    let (blocks, rem) = data.as_chunks::<64>();
    for block in blocks {
        compress_md5_block(&mut state, block);
    }
    let mut tail = [0_u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let tail_block_count = if rem.len() < 56 { 1 } else { 2 };
    let bit_len = u64::try_from(data.len())
        .unwrap_or(u64::MAX)
        .wrapping_mul(8);
    let len_offset = tail_block_count * 64 - 8;
    tail[len_offset..len_offset + 8].copy_from_slice(&bit_len.to_le_bytes());
    let (tail_blocks, _) = tail.as_chunks::<64>();
    for block in &tail_blocks[..tail_block_count] {
        compress_md5_block(&mut state, block);
    }
    let mut digest = [0_u8; 16];
    let (digest_words, _) = digest.as_chunks_mut::<4>();
    for (slot, word) in digest_words.iter_mut().zip(state) {
        *slot = word.to_le_bytes();
    }
    digest
}
