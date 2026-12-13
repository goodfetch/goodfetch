//! Web Bot Auth signature verification (draft
//! `meunier-web-bot-auth-architecture`, on HTTP Message Signatures, RFC
//! 9421), as a request arrives, with Cloudflare's `web-bot-auth`: the
//! signature must be tagged `web-bot-auth`, cover `@authority` (or
//! `@target-uri`) and `Signature-Agent` (plus any extra headers a caller
//! requires, such as `crawler-exact-price` or `payment-signature`), be
//! unexpired, and verify against a key of the directory its `Signature-Agent`
//! names. That directory is read as the lab's identity site read it: fetched
//! at arrival from its `http://` URL
//! (`/.well-known/http-message-signatures-directory` added to an origin),
//! served as `application/http-message-signatures-directory+json`, every key
//! named by its RFC 7638 thumbprint and proven by the directory response's
//! own signature (tag `http-message-signatures-directory`). A `data:`
//! directory is read inline. A directory the Proving ground cannot fetch
//! refuses the signature; nothing else is reached.
#![expect(
    clippy::disallowed_types,
    reason = "the Proving ground fetches an agent's key directory itself, outside the engine's transport (ADR 0060)"
)]

use std::time::Duration;

use data_encoding::BASE64;
use serde::Deserialize;
use sfv::FieldType as _;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use web_bot_auth::components::{
    CoveredComponent, DerivedComponent, HTTPField, HTTPFieldParameters,
};
use web_bot_auth::keyring::{Algorithm, JSONWebKeySet, KeyRing, Thumbprintable};
use web_bot_auth::message_signatures::{MessageVerifier, SignedMessage};

use crate::observation::Verification;

const DIRECTORY_PATH: &str = "/.well-known/http-message-signatures-directory";
const DIRECTORY_TYPE: &str = "application/http-message-signatures-directory+json";

/// How long fetching a directory may take.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// The largest directory read.
const DIRECTORY_LIMIT: usize = 256 * 1024;

/// A verified Web Bot Auth signature's metadata, including its replay-tracking
/// token (the signature's nonce, or keyid + created when absent).
pub(crate) struct VerifiedSignature {
    pub(crate) key_id: String,
    pub(crate) replay_token: String,
    pub(crate) covered_headers: Vec<String>,
}

/// Checks `headers` for a Web Bot Auth signature on `(authority, method, target)`.
/// Returns `None` when no signature header is present.
pub(crate) async fn verify_headers(
    authority: &str,
    method: &str,
    target: &str,
    headers: &[(String, String)],
) -> Option<Verification> {
    let signed = ["signature", "signature-input", "signature-agent"]
        .iter()
        .any(|name| {
            headers
                .iter()
                .any(|(field, _)| field.eq_ignore_ascii_case(name))
        });
    if !signed {
        return None;
    }
    Some(match check(authority, method, target, headers).await {
        Ok(verified) => Verification {
            verified: true,
            key_id: Some(verified.key_id),
            error: None,
        },
        Err(error) => Verification {
            verified: false,
            key_id: None,
            error: Some(error),
        },
    })
}

/// Verifies a request's Web Bot Auth signature and returns its key ID, replay
/// token, and the lowercase names of all HTTP headers covered by the signature.
pub(crate) async fn check(
    authority: &str,
    method: &str,
    target: &str,
    headers: &[(String, String)],
) -> Result<VerifiedSignature, String> {
    let message = Incoming {
        authority,
        method,
        target,
        headers,
    };
    let agent_headers: Vec<&str> = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("signature-agent"))
        .map(|(_, value)| value.as_str())
        .collect();
    let verifier = parse_request_verifier(&message, !agent_headers.is_empty())?;
    let parsed = &verifier.parsed;
    let details = &parsed.base.parameters.details;
    if parsed.base.parameters.raw.get("alg").is_some()
        && details.algorithm == Some(Algorithm::HmacSha256)
    {
        return Err("shared HMAC signatures are not allowed for Web Bot Auth".to_owned());
    }
    let advisory = details.possibly_insecure(|_| false);
    if advisory.is_created_in_future != Some(false) {
        return Err("the signature is created in the future or has no created time".to_owned());
    }
    if advisory.is_expired != Some(false) {
        return Err("the signature has expired or has no expiry".to_owned());
    }
    let key_id = details
        .keyid
        .clone()
        .ok_or_else(|| "the signature names no key".to_owned())?;
    let covered_headers = parsed
        .base
        .components
        .iter()
        .filter_map(|(component, _)| match component {
            CoveredComponent::HTTP(field) => Some(field.name.to_ascii_lowercase()),
            CoveredComponent::Derived(_) => None,
        })
        .collect();
    let covered_agent_key = covered_signature_agent_key(&parsed.base);
    let replay_token = details.nonce.clone().unwrap_or_else(|| {
        headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("signature"))
            .map_or_else(|| format!("{key_id}:{target}"), |(_, value)| value.clone())
    });
    let agent_uri = parse_signature_agent(&agent_headers, covered_agent_key)?;
    let keys = resolve_agent_keys(&agent_uri).await?;
    let mut keyring = KeyRing::default();
    keyring.import_jwks(keys);
    verifier
        .verify(&keyring, None)
        .map_err(|error| error.to_string())?;
    Ok(VerifiedSignature {
        key_id,
        replay_token,
        covered_headers,
    })
}

fn parse_request_verifier(
    message: &Incoming<'_>,
    has_signature_agent: bool,
) -> Result<MessageVerifier, String> {
    MessageVerifier::parse(message, |(_, innerlist)| {
        innerlist.params.contains_key("keyid")
            && innerlist.params.contains_key("tag")
            && innerlist.params.contains_key("expires")
            && innerlist.params.contains_key("created")
            && innerlist
                .params
                .get("tag")
                .and_then(|tag| tag.as_string())
                .is_some_and(|tag| tag.as_str() == "web-bot-auth")
            && innerlist.items.iter().any(|item| {
                item.params.is_empty()
                    && item
                        .bare_item
                        .as_string()
                        .is_some_and(|name| matches!(name.as_str(), "@authority" | "@target-uri"))
            })
            && (!has_signature_agent
                || innerlist.items.iter().any(|item| {
                    item.bare_item
                        .as_string()
                        .is_some_and(|name| name.as_str() == "signature-agent")
                        && item.params.iter().all(|(key, value)| {
                            key.as_str() == "key" && value.as_string().is_some()
                        })
                }))
    })
    .map_err(|error| error.to_string())
}

fn covered_signature_agent_key(
    base: &web_bot_auth::message_signatures::SignatureBase,
) -> Option<&str> {
    for component in base.components.keys() {
        if let CoveredComponent::HTTP(HTTPField { name, parameters }) = component
            && name == "signature-agent"
            && parameters
                .0
                .iter()
                .all(|parameter| matches!(parameter, HTTPFieldParameters::Key(_)))
        {
            return parameters
                .0
                .iter()
                .rev()
                .find_map(|parameter| match parameter {
                    HTTPFieldParameters::Key(key) => Some(key.as_str()),
                    _ => None,
                });
        }
    }
    None
}

async fn resolve_agent_keys(agent_uri: &str) -> Result<JSONWebKeySet, String> {
    if let Some(encoded) = agent_uri
        .strip_prefix("data:application/http-message-signatures-directory;base64,")
        .or_else(|| {
            agent_uri
                .strip_prefix("data:application/http-message-signatures-directory+json;base64,")
        })
    {
        let decoded = BASE64
            .decode(encoded.as_bytes())
            .map_err(|_| "the inline key directory is not valid base64".to_owned())?;
        serde_json::from_slice::<JSONWebKeySet>(&decoded)
            .map_err(|_| "the inline key directory is not a key set".to_owned())
    } else {
        tokio::time::timeout(FETCH_TIMEOUT, directory(agent_uri))
            .await
            .map_err(|_| "the key directory did not answer in time".to_owned())?
    }
}

/// Parses `Signature-Agent` headers in either RFC 9651 `sf-string` (`cloudflare`)
/// or `sf-dictionary` (`ietf_01`) form using `sfv`, enforcing that the covered
/// component's `;key` parameter matches the wire representation and rejecting
/// unknown or malformed parameters.
fn parse_signature_agent(headers: &[&str], covered_key: Option<&str>) -> Result<String, String> {
    if headers.is_empty() {
        return Err("no Signature-Agent names a key directory".to_owned());
    }
    let all_sf_strings = headers
        .iter()
        .all(|header| header.trim_start().starts_with('"'));
    if all_sf_strings {
        if covered_key.is_some() {
            return Err(
                "sf-string Signature-Agent must not be covered with a ;key parameter".to_owned(),
            );
        }
        let mut first_uri = None;
        for header in headers {
            let item = sfv::Parser::new(header)
                .parse_item::<sfv::Item>()
                .map_err(|_| "Signature-Agent sf-string is malformed".to_owned())?;
            let uri = item
                .bare_item
                .as_string()
                .ok_or_else(|| "Signature-Agent sf-string is malformed".to_owned())?
                .as_str()
                .to_owned();
            if !item.params.is_empty() {
                return Err("Signature-Agent sf-string must not carry parameters".to_owned());
            }
            if first_uri.is_none() {
                first_uri = Some(uri);
            }
        }
        return first_uri.ok_or_else(|| "no Signature-Agent names a key directory".to_owned());
    }
    let Some(expected_key) = covered_key else {
        return Err(
            "sf-dictionary Signature-Agent must be covered with a ;key parameter".to_owned(),
        );
    };
    let mut dictionary = sfv::Dictionary::new();
    for header in headers {
        dictionary = sfv::Parser::new(header)
            .parse_dictionary_with_visitor(dictionary)
            .map_err(|_| "Signature-Agent sf-dictionary is malformed".to_owned())?;
    }
    if dictionary.is_empty() {
        return Err("Signature-Agent sf-dictionary must not be empty".to_owned());
    }
    let Some(entry) = dictionary.get(expected_key) else {
        return Err(format!(
            "Signature-Agent sf-dictionary has no member for key `{expected_key}`"
        ));
    };
    let sfv::ListEntry::Item(item) = entry else {
        return Err("Signature-Agent dictionary value must be an sf-string".to_owned());
    };
    let uri = item
        .bare_item
        .as_string()
        .ok_or_else(|| "Signature-Agent dictionary value must be an sf-string".to_owned())?
        .as_str()
        .to_owned();
    if !item.params.is_empty() {
        return Err("Signature-Agent dictionary member carries unsupported parameters".to_owned());
    }
    Ok(uri)
}

/// The keys of the directory at `url`, each proven by the directory's own
/// signature.
async fn directory(url: &str) -> Result<JSONWebKeySet, String> {
    let url = if url.ends_with(DIRECTORY_PATH) {
        url.to_owned()
    } else {
        format!("{}{DIRECTORY_PATH}", url.trim_end_matches('/'))
    };
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("the key directory {url} is not an http:// URL"))?;
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let address = if authority.contains(':') {
        authority.to_owned()
    } else {
        format!("{authority}:80")
    };
    let response = get(&address, authority, path)
        .await
        .map_err(|error| format!("fetching the key directory {url}: {error}"))?;
    if response.status != 200 {
        return Err(format!("the key directory answered {}", response.status));
    }
    if !response
        .header("content-type")
        .is_some_and(|kind| kind.starts_with(DIRECTORY_TYPE))
    {
        return Err("the key directory is not served as a directory".to_owned());
    }
    verify_content_digest(&response)?;
    let named: Named = serde_json::from_slice(&response.body)
        .map_err(|_| "the key directory is not a key set".to_owned())?;
    let keys: JSONWebKeySet = serde_json::from_slice(&response.body)
        .map_err(|_| "the key directory is not a key set".to_owned())?;
    let mut keyring = KeyRing::default();
    for (key, kid) in keys.keys.iter().zip(&named.keys) {
        if kid.kid.as_deref() != Some(key.b64_thumbprint().as_str()) {
            return Err("a directory key's ID is not its thumbprint".to_owned());
        }
        keyring
            .try_import_jwk(key)
            .map_err(|_| "a directory key cannot be read".to_owned())?;
    }
    let proven = prove(&response, authority, &keyring);
    if let Some(key) = keys
        .keys
        .iter()
        .map(Thumbprintable::b64_thumbprint)
        .find(|kid| !proven.contains(kid))
    {
        return Err(format!(
            "no proof of possession for the directory key {key}"
        ));
    }
    Ok(keys)
}

/// Checks that `response`'s combined RFC 9530 `Content-Digest` headers carry a
/// final (RFC 9651 §4.2.2 last-key-wins) `sha-256` member matching `response.body`.
fn verify_content_digest(response: &Response) -> Result<(), String> {
    let headers = response.headers_named("content-digest");
    if headers.is_empty() {
        return Err("the key directory is missing Content-Digest".to_owned());
    }
    let mut dictionary = sfv::Dictionary::new();
    for header in headers {
        dictionary = sfv::Parser::new(header)
            .parse_dictionary_with_visitor(dictionary)
            .map_err(|_| "the key directory Content-Digest is malformed".to_owned())?;
    }
    let expected = Sha256::digest(&response.body);
    let matched = dictionary
        .get("sha-256")
        .and_then(|entry| match entry {
            sfv::ListEntry::Item(item) => item.bare_item.as_byte_sequence(),
            sfv::ListEntry::InnerList(_) => None,
        })
        .is_some_and(|digest| digest == expected.as_slice());
    if !matched {
        return Err("the key directory Content-Digest does not match the body".to_owned());
    }
    Ok(())
}

/// The IDs of the keys whose signature of the directory response verifies.
fn prove(response: &Response, authority: &str, keyring: &KeyRing) -> Vec<String> {
    let message = Directory {
        response,
        authority,
    };
    let mut signature_inputs = sfv::Dictionary::new();
    for header in response.headers_named("signature-input") {
        let Ok(parsed) = sfv::Parser::new(header).parse_dictionary_with_visitor(signature_inputs)
        else {
            return Vec::new();
        };
        signature_inputs = parsed;
    }
    let labels: Vec<String> = signature_inputs
        .into_iter()
        .filter_map(|(label, entry)| match entry {
            sfv::ListEntry::InnerList(_) => Some(label.as_str().to_owned()),
            sfv::ListEntry::Item(_) => None,
        })
        .collect();
    labels
        .iter()
        .filter_map(|label| {
            let verifier = MessageVerifier::parse(&message, |(key, inner)| {
                key.as_str() == label
                    && inner
                        .params
                        .get("tag")
                        .and_then(|tag| tag.as_string())
                        .is_some_and(|tag| tag.as_str() == "http-message-signatures-directory")
            })
            .ok()?;
            let base = &verifier.parsed.base;
            let details = &base.parameters.details;
            if base.parameters.raw.get("alg").is_some()
                && details.algorithm == Some(Algorithm::HmacSha256)
            {
                return None;
            }
            let advisory = details.possibly_insecure(|_| false);
            if advisory.is_created_in_future != Some(false) || advisory.is_expired != Some(false) {
                return None;
            }
            let components = &base.components;
            let covers_authority_req = components.keys().any(|component| {
                matches!(
                    component,
                    CoveredComponent::Derived(DerivedComponent::Authority { req: true })
                )
            });
            let covers_content_digest = components.keys().any(|component| {
                matches!(
                    component,
                    CoveredComponent::HTTP(HTTPField { name, parameters })
                        if name == "content-digest" && parameters.0.is_empty()
                )
            });
            if !covers_authority_req || !covers_content_digest {
                return None;
            }
            let key = details.keyid.clone()?;
            verifier.verify(keyring, None).ok().map(|_| key)
        })
        .collect()
}

/// The `kid` of each key, which the library's key set leaves out.
#[derive(Deserialize)]
struct Named {
    keys: Vec<Kid>,
}

#[derive(Deserialize)]
struct Kid {
    kid: Option<String>,
}

/// A response's status, header fields (names in lowercase) and body.
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value.as_str())
    }

    fn headers_named(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(field, _)| field == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }
}

/// One plain HTTP/1.1 `GET`, read to the connection's close.
async fn get(address: &str, authority: &str, path: &str) -> std::io::Result<Response> {
    let mut stream = TcpStream::connect(address).await?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nAccept: {DIRECTORY_TYPE}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut bytes = Vec::new();
    (&mut stream)
        .take(DIRECTORY_LIMIT as u64)
        .read_to_end(&mut bytes)
        .await?;
    let invalid = || std::io::Error::other("an unreadable response");
    let at = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(invalid)?;
    let head = std::str::from_utf8(&bytes[..at]).map_err(|_| invalid())?;
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(invalid)?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let mut body = bytes[at + 4..].to_vec();
    if headers
        .iter()
        .any(|(name, value)| name == "transfer-encoding" && value.eq_ignore_ascii_case("chunked"))
    {
        body = dechunk(&body).ok_or_else(invalid)?;
    }
    Ok(Response {
        status,
        headers,
        body,
    })
}

/// A chunked body's data.
fn dechunk(mut bytes: &[u8]) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let at = bytes.windows(2).position(|window| window == b"\r\n")?;
        let size = usize::from_str_radix(
            std::str::from_utf8(&bytes[..at])
                .ok()?
                .split(';')
                .next()?
                .trim(),
            16,
        )
        .ok()?;
        bytes = &bytes[at + 2..];
        if size == 0 {
            return Some(body);
        }
        body.extend_from_slice(bytes.get(..size)?);
        bytes = bytes.get(size + 2..)?;
    }
}

/// The values of header `field` among `headers`, or of its dictionary
/// member when the component names one (`;key=`).
fn field_values(headers: &[(String, String)], field: &HTTPField) -> Vec<String> {
    let values = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case(&field.name))
        .map(|(_, value)| value.clone());
    let key = field
        .parameters
        .0
        .iter()
        .find_map(|parameter| match parameter {
            HTTPFieldParameters::Key(key) => Some(key.clone()),
            _ => None,
        });
    match key {
        None => values.collect(),
        Some(key) => {
            let mut dictionary = sfv::Dictionary::new();
            for value in values {
                let Ok(parsed) = sfv::Parser::new(&value).parse_dictionary_with_visitor(dictionary)
                else {
                    return Vec::new();
                };
                dictionary = parsed;
            }
            match dictionary.get(key.as_str()) {
                Some(sfv::ListEntry::Item(item)) => vec![item.serialize()],
                Some(entry @ sfv::ListEntry::InnerList(_)) => {
                    vec![entry.clone()].serialize().into_iter().collect()
                }
                None => Vec::new(),
            }
        }
    }
}

/// A request as the signature's components read it, over TLS.
struct Incoming<'a> {
    authority: &'a str,
    method: &'a str,
    target: &'a str,
    headers: &'a [(String, String)],
}

impl SignedMessage for Incoming<'_> {
    fn lookup_component(&self, name: &CoveredComponent) -> Vec<String> {
        let path = self
            .target
            .split_once('?')
            .map_or(self.target, |(path, _)| path);
        let one = |value: String| vec![value];
        match name {
            CoveredComponent::HTTP(field) => field_values(self.headers, field),
            CoveredComponent::Derived(derived) => match derived {
                DerivedComponent::Authority { .. } => one(self.authority.to_ascii_lowercase()),
                DerivedComponent::TargetUri { .. } => one(format!(
                    "https://{}{}",
                    self.authority.to_ascii_lowercase(),
                    self.target
                )),
                DerivedComponent::RequestTarget { .. } => one(self.target.to_owned()),
                DerivedComponent::Method { .. } => one(self.method.to_owned()),
                DerivedComponent::Path { .. } => one(path.to_owned()),
                DerivedComponent::Scheme { .. } => one("https".to_owned()),
                DerivedComponent::Query { .. } => one(format!(
                    "?{}",
                    self.target.split_once('?').map_or("", |(_, query)| query)
                )),
                DerivedComponent::QueryParams { .. } | DerivedComponent::Status { .. } => {
                    Vec::new()
                }
            },
        }
    }
}

/// A directory response as its proof's components read it.
struct Directory<'a> {
    response: &'a Response,
    authority: &'a str,
}

impl SignedMessage for Directory<'_> {
    fn lookup_component(&self, name: &CoveredComponent) -> Vec<String> {
        match name {
            CoveredComponent::HTTP(field) => field_values(&self.response.headers, field),
            CoveredComponent::Derived(DerivedComponent::Authority { req: true }) => {
                vec![self.authority.to_ascii_lowercase()]
            }
            CoveredComponent::Derived(DerivedComponent::Status { .. }) => {
                vec![self.response.status.to_string()]
            }
            CoveredComponent::Derived(_) => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests;
