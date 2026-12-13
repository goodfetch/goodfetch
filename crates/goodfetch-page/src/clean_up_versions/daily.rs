//! The daily channel (ADR 0047): an OCI artifact in the registry Goodfetch
//! publishes to, or a mirror `clean_up.channel` names, each version tagged
//! by its digest, `sha256-<hex>`, so a resumed Run or a `clean_up.version`
//! fetches the one it names. Each layer is one file of the version, named
//! by its `org.opencontainers.image.title` annotation, and checked against
//! its digest; the version's files are then checked against the digest
//! that named it. It is pulled anonymously: a registry that answers `401`
//! names the realm of its token.
//!
//! Only a version pinned by its digest is pulled: `clean_up.update = daily`,
//! which would take the channel's newest version, is refused until its
//! Sigstore signature is checked, which waits for the Plugin store's
//! verifier (ADR 0033).

use goodfetch_engine::browser_cache::HeldArtifact;
use goodfetch_engine::pinned_download::Digest;
use goodfetch_engine::response_limits::JsonFailure;
use goodfetch_engine::rule_sources::Fetched;
use goodfetch_protocol::clean_up_rules::RulesSource;

use super::failures::Unobtained;
use super::{FILE_LIMIT, Sources, Version};

/// The media type of an OCI image manifest.
const MANIFEST_MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";

/// The annotation that names a layer's file.
const TITLE: &str = "org.opencontainers.image.title";

/// The most bytes a manifest or a token answer may hold.
const SMALL_LIMIT: usize = 1024 * 1024;

/// The channel's version of `digest`, pulled by its digest's tag, kept and
/// held.
pub(super) async fn by_digest(
    sources: &Sources,
    digest: &str,
    now: jiff::Timestamp,
) -> Result<(Version, HeldArtifact), Unobtained> {
    let reference = digest.replacen(':', "-", 1);
    let files = pull(sources, &reference).await?;
    let (version, held) = sources.keep(RulesSource::Daily, files, now).await?;
    if version.digest != digest {
        return Err(Unobtained::OtherDigest {
            host: sources.daily_registry().to_owned(),
            found: version.digest,
        });
    }
    Ok((version, held))
}

/// Pulls the channel's `reference`, a tag: its manifest, then the blob of
/// each layer, checked against its digest.
async fn pull(sources: &Sources, reference: &str) -> Result<Vec<(String, Vec<u8>)>, Unobtained> {
    let mut token = None;
    let (registry, repository) = sources.daily_channel_parts()?;
    let url = format!("https://{registry}/v2/{repository}/manifests/{reference}");
    let fetched = get(
        sources,
        &url,
        Some(MANIFEST_MEDIA_TYPE),
        &mut token,
        SMALL_LIMIT,
    )
    .await?;
    if fetched.status != 200 {
        return Err(Unobtained::Refused {
            host: registry.to_owned(),
            status: fetched.status,
        });
    }
    let manifest = sources
        .parse_json(&url, &fetched.body)
        .map_err(|failure| match failure {
            JsonFailure::Limit(limit) => Unobtained::PastALimit(limit),
            JsonFailure::Malformed(error) => Unobtained::Unreadable(format!(
                "the daily channel's manifest does not read: {error}"
            )),
        })?;
    let mut files = Vec::new();
    for layer in manifest["layers"].as_array().into_iter().flatten() {
        let (Some(digest), Some(name)) = (
            layer["digest"].as_str(),
            layer["annotations"][TITLE].as_str(),
        ) else {
            return Err(Unobtained::Unreadable(
                "the daily channel's manifest has a layer without its digest or file name"
                    .to_owned(),
            ));
        };
        let url = format!("https://{registry}/v2/{repository}/blobs/{digest}");
        let blob = get(sources, &url, None, &mut token, FILE_LIMIT).await?;
        if blob.status != 200 {
            return Err(Unobtained::Refused {
                host: registry.to_owned(),
                status: blob.status,
            });
        }
        if Digest::of(&blob.body).to_string() != digest {
            return Err(Unobtained::Tampered {
                host: registry.to_owned(),
                file: name.to_owned(),
            });
        }
        files.push((name.to_owned(), blob.body));
    }
    Ok(files)
}

/// GETs `url` from the registry, with its anonymous token once a `401`
/// named the token's realm.
async fn get(
    sources: &Sources,
    url: &str,
    accept: Option<&str>,
    token: &mut Option<String>,
    limit: usize,
) -> Result<Fetched, Unobtained> {
    let send = |token: Option<&String>| {
        let mut headers = Vec::new();
        if let Some(accept) = accept {
            headers.push(("accept", accept.to_owned()));
        }
        if let Some(token) = token {
            headers.push(("authorization", format!("Bearer {token}")));
        }
        async move { sources.get_source(url, &headers, limit).await }
    };
    let fetched = send(token.as_ref()).await?;
    if fetched.status != 401 || token.is_some() {
        return Ok(fetched);
    }
    let refused = || Unobtained::Refused {
        host: sources.daily_registry().to_owned(),
        status: 401,
    };
    let challenge = fetched.authenticate.as_deref().ok_or_else(refused)?;
    *token = Some(
        anonymous_token(sources, challenge)
            .await?
            .ok_or_else(refused)?,
    );
    send(token.as_ref()).await
}

/// The anonymous token the registry's `challenge`, a `WWW-Authenticate`
/// header's `Bearer realm=…,service=…,scope=…`, names; none when it names
/// no realm or gives no token.
///
/// # Errors
///
/// The token realm's client certificate cannot be presented, or the answer
/// nests past `network.max_json_depth`.
async fn anonymous_token(sources: &Sources, challenge: &str) -> Result<Option<String>, Unobtained> {
    let Some(parameters) = challenge.strip_prefix("Bearer ") else {
        return Ok(None);
    };
    let mut realm = None;
    let mut query = Vec::new();
    for parameter in parameters.split(',') {
        let Some((name, value)) = parameter.trim().split_once('=') else {
            continue;
        };
        let value = value.trim_matches('"');
        match name {
            "realm" => realm = Some(value),
            "service" | "scope" => query.push((name, value)),
            _ => {}
        }
    }
    let Some(url) = realm.and_then(|realm| url::Url::parse_with_params(realm, &query).ok()) else {
        return Ok(None);
    };
    let answer = match sources.get_source(url.as_str(), &[], SMALL_LIMIT).await {
        Ok(answer) => answer,
        Err(failure @ Unobtained::ClientCertificate(_)) => return Err(failure),
        Err(_) => return Ok(None),
    };
    let token = match sources.parse_json(url.as_str(), &answer.body) {
        Ok(token) => token,
        Err(JsonFailure::Limit(limit)) => return Err(Unobtained::PastALimit(limit)),
        Err(JsonFailure::Malformed(_)) => return Ok(None),
    };
    Ok(token["token"]
        .as_str()
        .or_else(|| token["access_token"].as_str())
        .map(str::to_owned))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::net::TcpListener;
    use std::sync::Arc;

    use goodfetch_engine::audit::AuditLog;
    use goodfetch_engine::browser_cache::VerifyMode;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::Home;
    use goodfetch_engine::pinned_download::Fetching;
    use goodfetch_engine::response_limits::Limits;
    use goodfetch_engine::secrets::{Carried, DriverSlot, Keychain, Secrets};
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::settings::SettingsLayer;
    use goodfetch_test_support::TestEnv;
    use serde_json::{Value, json};

    use super::anonymous_token;
    use crate::clean_up_versions::{Kept, Sources};

    #[tokio::test]
    async fn anonymous_token_surfaces_client_certificate_refusal_instead_of_returning_none() {
        let env = TestEnv::new();
        #[expect(
            clippy::disallowed_types,
            reason = "the test binds a loopback listener so the TCP handshake opens before TLS client-certificate resolution"
        )]
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let home = Home::new(env.home().to_path_buf());
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let audit = Arc::new(AuditLog::of(&home, None, Arc::new(owner.child())));
        #[expect(
            clippy::disallowed_methods,
            reason = "the test's Secrets draw their retry jitter from a seeded Entropy (ADR 0059)"
        )]
        let entropy = Entropy::seeded(0);
        let driver = Secrets::new(
            Carried {
                environment: BTreeMap::new(),
                keychain: Keychain::absent(),
                home: home.clone(),
                entropy,
            },
            audit,
            Arc::new(owner.child()),
            Clock::system(),
        );
        let keys = DriverSlot::default();
        keys.fill(&driver);
        let Value::Object(user) = json!({
            "network": { "resolve": { "auth.test": ["127.0.0.1"] } },
            "tls": {
                "client_certificates": {
                    "auth.test": {
                        "certificate": env.folder().join("unused.pem").display().to_string(),
                        "key": "vault:secret/endpoint#key",
                    }
                }
            }
        }) else {
            unreachable!("a JSON object");
        };
        let layers = Layers {
            user_configuration: Values::read(
                SettingsLayer::UserConfiguration,
                &user,
                Product::Collie,
            )
            .unwrap(),
            ..Layers::default()
        };
        let resolved = resolve(&layers, Product::Collie, Product::Collie).unwrap();
        let fetching = Fetching::of(&resolved, Clock::system(), &owner, Some(&keys)).await;
        let sources = Sources {
            fetching,
            kept: Kept::in_home(&home, owner, VerifyMode::Changed),
            state: env.folder().join("clean-up-rules.json"),
            channel: String::new(),
            lists: BTreeMap::new(),
            limits: Limits::default(),
        };
        let challenge = format!(
            "Bearer realm=\"https://auth.test:{port}/token\",service=\"registry.test\",scope=\"repository:rules:pull\""
        );

        let token = anonymous_token(&sources, &challenge).await;

        let Err(crate::clean_up_versions::failures::Unobtained::ClientCertificate(error)) = token
        else {
            panic!("client-certificate refusal must be propagated loudly, got {token:?}");
        };
        assert_eq!(
            (
                error.code(),
                error
                    .details()
                    .and_then(|details| details.get("key"))
                    .and_then(Value::as_str),
            ),
            ("setting_invalid", Some("tls.client_certificates")),
            "{error:?}"
        );
        drop(listener);
    }
}
