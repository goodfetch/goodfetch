//! The release plan's OCI steps: each Product's image tags and Helm chart,
//! and each first-party Plugin's artifact (ADRs 0033, 0049, 0094), read
//! through the OCI Distribution interface of the registry they go to.
//!
//! - **An image** gets ADR 0049's five tags, `<v>`, `<v>-slim`, `<v>-full`,
//!   `<v>-node` and `<v>-python`, then `latest` for a stable version no
//!   higher stable tag of the image passes; a nightly gets all five
//!   versioned tags plus `nightly`, `nightly-slim`, `nightly-full`,
//!   `nightly-node` and `nightly-python` (ADRs 0030 and 0049; issues 143 and 202).
//! - **A moving tag** (`latest`, `nightly`, `nightly-<variant>`) is out once
//!   it points at the manifest its versioned tag points at.
//! - **The Helm chart** (`goodfetch/charts/<product>`) and **each Plugin**
//!   (`goodfetch/goodfetch-plugin-*`, the workspace crates of that name) get
//!   `<v>`, plus moving `nightly` on nightlies (issues 143 and 202).
//! - A repository the registry does not have yet is planned as `publish`:
//!   the registry makes it on the first push, so no first publish by hand.

use std::collections::BTreeSet;
use std::net::{IpAddr, ToSocketAddrs as _};
use std::path::Path;

use anyhow::{Context as _, Result, bail, ensure};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use ureq::http::Response;
use ureq::{Agent, Body};

/// Maximum response body size for OCI manifests and image indices (4 MiB).
pub(in crate::release) const MAX_OCI_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum response body size for OCI bundle layers and Clean-up rules blobs (256 MiB).
pub(in crate::release) const MAX_OCI_LAYER_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum response body size for OCI bearer token exchanges (256 KiB).
const MAX_OCI_TOKEN_BYTES: u64 = 256 * 1024;
/// Maximum redirect hops followed by [`OciPullClient`].
const MAX_REDIRECTS: usize = 5;

use super::super::{ProductVersion, Stage, assets};
use super::{PackageState, Step};
use crate::products::Product;

/// GitHub's container registry, which holds every image, chart and Plugin
/// (ADR 0090).
pub(super) const REGISTRY: &str = "https://ghcr.io";

/// ADR 0049's tags of each image, after its version.
const VARIANTS: [&str; 5] = ["", "-slim", "-full", "-node", "-python"];

/// The manifest kinds a tag's digest is asked for: an image's
/// multi-platform index, a chart's or a Plugin's manifest.
const MANIFEST_TYPES: &str = "application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.docker.distribution.manifest.v2+json";

const USER_AGENT: &str = "goodfetch-xtask (https://github.com/goodfetch/goodfetch)";

/// Each OCI step of `version`, each Product's image and chart in turn, then
/// each first-party Plugin.
pub(super) fn steps(
    root: &Path,
    registry: &Registry<'_>,
    version: &ProductVersion,
) -> Result<Vec<Step>> {
    let semver = version.semver();
    let nightly = matches!(version.stage, Stage::Nightly(_));
    let mut steps = Vec::new();
    for product in Product::ALL {
        let image = repository(product.names().image)?;
        let tags = registry.tags(image)?.unwrap_or_default();
        for variant in VARIANTS {
            steps.push(step(image, &format!("{semver}{variant}"), &tags));
        }
        if nightly {
            for variant in VARIANTS {
                let versioned = format!("{semver}{variant}");
                let moving = format!("nightly{variant}");
                let out = tags.contains(&moving)
                    && tags.contains(&versioned)
                    && registry.digest(image, &moving)? == registry.digest(image, &versioned)?;
                steps.push(Step::Package {
                    registry: "oci",
                    name: image.to_owned(),
                    version: moving,
                    state: if out {
                        PackageState::Published
                    } else {
                        PackageState::Publish
                    },
                });
            }
        } else if let Some(moving) = stable_moving_tag(&tags, version) {
            let out = tags.contains(&moving)
                && tags.contains(&semver)
                && registry.digest(image, &moving)? == registry.digest(image, &semver)?;
            steps.push(Step::Package {
                registry: "oci",
                name: image.to_owned(),
                version: moving,
                state: if out {
                    PackageState::Published
                } else {
                    PackageState::Publish
                },
            });
        }
        let chart = chart(image)?;
        let chart_tags = registry.tags(&chart)?.unwrap_or_default();
        steps.push(step(&chart, &semver, &chart_tags));
        if nightly {
            let out = chart_tags.contains("nightly")
                && chart_tags.contains(&semver)
                && registry.digest(&chart, "nightly")? == registry.digest(&chart, &semver)?;
            steps.push(Step::Package {
                registry: "oci",
                name: chart,
                version: "nightly".to_owned(),
                state: if out {
                    PackageState::Published
                } else {
                    PackageState::Publish
                },
            });
        } else if let Some(moving) = stable_moving_tag(&chart_tags, version) {
            let out = chart_tags.contains(&moving)
                && chart_tags.contains(&semver)
                && registry.digest(&chart, &moving)? == registry.digest(&chart, &semver)?;
            steps.push(Step::Package {
                registry: "oci",
                name: chart,
                version: moving,
                state: if out {
                    PackageState::Published
                } else {
                    PackageState::Publish
                },
            });
        }
    }
    for plugin in assets::first_party_plugins(root)? {
        let repository = format!("goodfetch/{plugin}");
        let tags = registry.tags(&repository)?.unwrap_or_default();
        steps.push(step(&repository, &semver, &tags));
        if nightly {
            let out = tags.contains("nightly")
                && tags.contains(&semver)
                && registry.digest(&repository, "nightly")?
                    == registry.digest(&repository, &semver)?;
            steps.push(Step::Package {
                registry: "oci",
                name: repository,
                version: "nightly".to_owned(),
                state: if out {
                    PackageState::Published
                } else {
                    PackageState::Publish
                },
            });
        }
    }
    Ok(steps)
}

fn step(repository: &str, tag: &str, tags: &BTreeSet<String>) -> Step {
    Step::Package {
        registry: "oci",
        name: repository.to_owned(),
        version: tag.to_owned(),
        state: if tags.contains(tag) {
            PackageState::Published
        } else {
            PackageState::Publish
        },
    }
}

/// An image's repository on its registry: `goodfetch/collie` of
/// `ghcr.io/goodfetch/collie`.
fn repository(image: &str) -> Result<&str> {
    image
        .split_once('/')
        .map(|(_, repository)| repository)
        .with_context(|| format!("the image {image} names no registry"))
}

/// The Helm chart's repository of an image's: `goodfetch/charts/collie`
/// (ADR 0094).
fn chart(image: &str) -> Result<String> {
    let (namespace, name) = image
        .split_once('/')
        .with_context(|| format!("the repository {image} has no namespace"))?;
    Ok(format!("{namespace}/charts/{name}"))
}

/// Whether a stable version above `version` is among an image's tags, so
/// `latest` stays where it is.
fn higher_stable(tags: &BTreeSet<String>, version: &ProductVersion) -> bool {
    let core = |version: &ProductVersion| (version.major, version.minor, version.patch);
    tags.iter()
        .filter_map(|tag| tag.parse::<ProductVersion>().ok())
        .any(|tag| tag.stage == Stage::Stable && core(&tag) > core(version))
}

/// Whether a stable version in the same major line above `version` is among
/// `tags`, so `latest-<major>` stays where it is.
fn higher_stable_in_major(tags: &BTreeSet<String>, version: &ProductVersion) -> bool {
    let minor_patch = |version: &ProductVersion| (version.minor, version.patch);
    tags.iter()
        .filter_map(|tag| tag.parse::<ProductVersion>().ok())
        .any(|tag| {
            tag.stage == Stage::Stable
                && tag.major == version.major
                && minor_patch(&tag) > minor_patch(version)
        })
}

/// The moving tag a stable release updates on an OCI image or Helm chart:
/// `latest` when no higher stable version exists, `latest-<major>` for a
/// previous major's newest patch (ADR 0030, issue 144, spec #583), and `None`
/// for non-stable versions or superseded patches.
fn stable_moving_tag(tags: &BTreeSet<String>, version: &ProductVersion) -> Option<String> {
    if !matches!(version.stage, Stage::Stable) {
        return None;
    }
    if !higher_stable(tags, version) {
        Some("latest".to_owned())
    } else if !higher_stable_in_major(tags, version) {
        Some(format!("latest-{}", version.major))
    } else {
        None
    }
}

/// An OCI registry's read interface: `https://ghcr.io`, or a stand-in's
/// address.
pub(super) struct Registry<'a> {
    url: &'a str,
    /// The GitHub token the pull token is asked with; anonymous without.
    token: Option<&'a str>,
    agent: Agent,
}

#[derive(Deserialize)]
struct TagList {
    /// `null` once a repository's every tag is deleted.
    tags: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct PullToken {
    token: Option<String>,
    access_token: Option<String>,
}

impl<'a> Registry<'a> {
    pub(super) fn new(url: &'a str, token: Option<&'a str>) -> Self {
        Self {
            url: url.trim_end_matches('/'),
            token,
            agent: crate::http::config_builder(crate::http::HttpTimeouts::DEFAULT)
                .http_status_as_error(false)
                .build()
                .into(),
        }
    }

    /// The tags of `repository`, every page of them; `None` when the
    /// registry does not have it.
    fn tags(&self, repository: &str) -> Result<Option<BTreeSet<String>>> {
        let mut url = format!("{}/v2/{repository}/tags/list", self.url);
        let mut tags = BTreeSet::new();
        loop {
            let Some(mut response) = self.read(&url, repository, false)? else {
                return Ok(None);
            };
            let next = response
                .headers()
                .get("link")
                .and_then(|link| link.to_str().ok())
                .and_then(next_page)
                .map(|next| {
                    if next.starts_with("http") {
                        next.to_owned()
                    } else {
                        format!("{}{next}", self.url)
                    }
                });
            let page: TagList = response
                .body_mut()
                .read_json()
                .with_context(|| format!("reading {url}"))?;
            tags.extend(page.tags.unwrap_or_default());
            match next {
                Some(next) => url = next,
                None => return Ok(Some(tags)),
            }
        }
    }

    /// The digest of the manifest `tag` points at; `None` when there is no
    /// such tag.
    fn digest(&self, repository: &str, tag: &str) -> Result<Option<String>> {
        let url = format!("{}/v2/{repository}/manifests/{tag}", self.url);
        let Some(response) = self.read(&url, repository, true)? else {
            return Ok(None);
        };
        response
            .headers()
            .get("docker-content-digest")
            .and_then(|digest| digest.to_str().ok())
            .map(|digest| Some(digest.to_owned()))
            .with_context(|| format!("{url} answered no Docker-Content-Digest"))
    }

    /// GETs, or HEADs, `url`, answering a `401`'s Bearer challenge once
    /// with a pull token of `repository`, as GHCR asks even of anonymous
    /// reads; `None` on a 404.
    fn read(&self, url: &str, repository: &str, head: bool) -> Result<Option<Response<Body>>> {
        let mut response = self.send(url, head, None)?;
        if response.status() == 401 {
            let challenge = response
                .headers()
                .get("www-authenticate")
                .and_then(|value| value.to_str().ok())
                .and_then(bearer_challenge)
                .with_context(|| format!("{url} answered 401 with no Bearer challenge"))?;
            let token = self.pull_token(&challenge, repository)?;
            response = self.send(url, head, Some(&token))?;
        }
        match response.status().as_u16() {
            200 => Ok(Some(response)),
            404 => Ok(None),
            status => bail!("{url} answered {status}"),
        }
    }

    fn send(&self, url: &str, head: bool, bearer: Option<&str>) -> Result<Response<Body>> {
        let request = if head {
            self.agent.head(url)
        } else {
            self.agent.get(url)
        };
        let request = request.header("User-Agent", USER_AGENT).header(
            "Accept",
            if head {
                MANIFEST_TYPES
            } else {
                "application/json"
            },
        );
        let request = match bearer {
            Some(token) => request.header("Authorization", format!("Bearer {token}")),
            None => request,
        };
        request.call().with_context(|| format!("reading {url}"))
    }

    /// A pull token of `repository` from the challenge's realm, asked with
    /// the GitHub token when there is one.
    fn pull_token(&self, challenge: &Challenge, repository: &str) -> Result<String> {
        request_bearer_token(
            &self.agent,
            challenge,
            repository,
            &format!("repository:{repository}:pull"),
            self.token,
            is_loopback_base_url(self.url),
        )
    }
}

/// Validates that `digest` has the strict `sha256:<64-hex>` form and returns
/// the 64-character hex slice.
pub(in crate::release) fn validate_sha256_digest(digest: &str) -> Result<&str> {
    let hex = digest
        .strip_prefix("sha256:")
        .with_context(|| format!("unsupported OCI digest {digest:?} (expected sha256:<64-hex>)"))?;
    ensure!(
        hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid OCI sha256 digest {digest:?}"
    );
    Ok(hex)
}

/// Returns whether `base_url` names a loopback HTTP/HTTPS registry
/// (`127.0.0.1`, `localhost`, or `[::1]`).
pub(in crate::release) fn is_loopback_base_url(base_url: &str) -> bool {
    let Some(rest) = base_url
        .strip_prefix("http://")
        .or_else(|| base_url.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let Ok((host, _)) = split_authority_host_port(authority) else {
        return false;
    };
    is_loopback_host(host)
}

/// Validates an OCI registry, blob redirect, or bearer-token `realm` URL
/// against SSRF and plaintext downgrade attacks.
pub(in crate::release) fn validate_remote_url(raw_url: &str, allow_loopback: bool) -> Result<()> {
    ensure!(
        !raw_url.is_empty()
            && !raw_url
                .bytes()
                .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control()),
        "invalid OCI URL {raw_url:?}"
    );
    let (is_https, rest) = if let Some(rest) = raw_url.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = raw_url.strip_prefix("http://") {
        (false, rest)
    } else {
        bail!("refusing OCI URL with unsupported scheme: {raw_url:?}");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    ensure!(
        !authority.is_empty() && !authority.contains('@'),
        "refusing OCI URL with missing host or embedded credentials: {raw_url:?}"
    );
    let (host, port) = split_authority_host_port(authority)?;
    if is_loopback_host(host) {
        ensure!(
            allow_loopback,
            "refusing loopback OCI URL {raw_url:?} without explicit loopback override"
        );
        return Ok(());
    }
    ensure!(
        is_https,
        "refusing plaintext HTTP OCI URL {raw_url:?} for non-loopback host"
    );
    validate_public_host(host, port.unwrap_or(443), raw_url)
}

fn split_authority_host_port(authority: &str) -> Result<(&str, Option<u16>)> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let (host, rest) = after_open
            .split_once(']')
            .with_context(|| format!("invalid bracketed IPv6 authority {authority:?}"))?;
        let port = if rest.is_empty() {
            None
        } else {
            let raw_port = rest
                .strip_prefix(':')
                .with_context(|| format!("invalid port suffix in authority {authority:?}"))?;
            let parsed: u16 = raw_port
                .parse()
                .with_context(|| format!("invalid port in authority {authority:?}"))?;
            ensure!(parsed != 0, "port 0 is not allowed in {authority:?}");
            Some(parsed)
        };
        ensure!(!host.is_empty(), "empty IPv6 host in {authority:?}");
        return Ok((host, port));
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, raw_port)) => {
            let parsed: u16 = raw_port
                .parse()
                .with_context(|| format!("invalid port in authority {authority:?}"))?;
            ensure!(parsed != 0, "port 0 is not allowed in {authority:?}");
            (host, Some(parsed))
        }
        None => (authority, None),
    };
    ensure!(!host.is_empty(), "empty host in {authority:?}");
    Ok((host, port))
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            let cgnat = a == 100 && (b & 0b1100_0000) == 64;
            let benchmark = a == 198 && (b == 18 || b == 19);
            let reserved = a >= 240;
            let this_net = a == 0;
            !v4.is_loopback()
                && !v4.is_private()
                && !v4.is_link_local()
                && !v4.is_broadcast()
                && !v4.is_documentation()
                && !v4.is_multicast()
                && !v4.is_unspecified()
                && !cgnat
                && !benchmark
                && !reserved
                && !this_net
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let segments = v6.segments();
            let unique_local = (segments[0] & 0xfe00) == 0xfc00;
            let link_local = (segments[0] & 0xffc0) == 0xfe80;
            let documentation = segments[0] == 0x2001 && segments[1] == 0x0db8;
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && !unique_local
                && !link_local
                && !documentation
        }
    }
}

fn validate_public_host(host: &str, port: u16, raw_url: &str) -> Result<()> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        ensure!(
            is_public_ip(ip),
            "refusing non-public IP {ip} in OCI URL {raw_url:?}"
        );
        return Ok(());
    }
    let lowered = host.to_ascii_lowercase();
    let trimmed = lowered.trim_end_matches('.');
    let last_label = trimmed.rsplit('.').next().unwrap_or("");
    ensure!(
        !trimmed.is_empty()
            && trimmed.len() <= 253
            && trimmed.contains('.')
            && !matches!(last_label, "localhost" | "local" | "internal")
            && trimmed
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
            && !trimmed.starts_with(['.', '-'])
            && !trimmed.ends_with(['.', '-']),
        "refusing unsafe or internal host {host:?} in OCI URL {raw_url:?}"
    );
    // Reject octal/hex/decimal IPv4 obfuscations such as `0177.0.0.1` or `2130706433`.
    ensure!(
        !last_label.bytes().all(|byte| byte.is_ascii_digit()) && !last_label.starts_with("0x"),
        "refusing numeric host {host:?} in OCI URL {raw_url:?}"
    );
    if let Ok(addrs) = (trimmed, port).to_socket_addrs() {
        for addr in addrs {
            ensure!(
                is_public_ip(addr.ip()),
                "refusing OCI host {host:?} resolving to non-public IP {}",
                addr.ip()
            );
        }
    }
    Ok(())
}

fn url_origin(raw_url: &str) -> Option<&str> {
    let scheme_end = raw_url.find("://")?;
    let after_scheme = &raw_url[scheme_end + 3..];
    let authority_len = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    Some(&raw_url[..scheme_end + 3 + authority_len])
}

/// Authenticated OCI pull client shared by Clean-up rules pinning and Plugin
/// index validation (ADRs 0033 and 0047).
pub(in crate::release) struct OciPullClient<'a> {
    agent: &'a Agent,
    repository: &'a str,
    github_token: Option<&'a str>,
    bearer: Option<String>,
    allow_loopback: bool,
}

impl<'a> OciPullClient<'a> {
    pub(in crate::release) fn new(
        agent: &'a Agent,
        repository: &'a str,
        github_token: Option<&'a str>,
        allow_loopback: bool,
    ) -> Self {
        Self {
            agent,
            repository,
            github_token,
            bearer: None,
            allow_loopback,
        }
    }

    /// GETs `url`, handling one `401` Bearer token exchange and up to
    /// [`MAX_REDIRECTS`] SSRF-validated redirects (stripping `Authorization`
    /// when a redirect changes origin).
    pub(in crate::release) fn get(
        &mut self,
        url: &str,
        accept: Option<&str>,
    ) -> Result<Response<Body>> {
        validate_remote_url(url, self.allow_loopback)?;
        let initial_origin = url_origin(url).map(str::to_owned);
        let mut current_url = url.to_owned();
        let mut send_auth = true;
        let mut exchanged_once = false;

        for _ in 0..=MAX_REDIRECTS {
            let token = if send_auth {
                self.bearer.as_deref().or(self.github_token)
            } else {
                None
            };
            let mut req = self.agent.get(&current_url);
            if let Some(accept) = accept {
                req = req.header("Accept", accept);
            }
            if let Some(token) = token.filter(|t| !t.is_empty()) {
                req = req.header("Authorization", &format!("Bearer {token}"));
            }
            let resp = req
                .call()
                .with_context(|| format!("requesting {current_url}"))?;

            if resp.status() == 401
                && send_auth
                && !exchanged_once
                && let Some(header) = resp
                    .headers()
                    .get("www-authenticate")
                    .and_then(|value| value.to_str().ok())
            {
                let scope = format!("repository:{}:pull", self.repository);
                let exchanged = exchange_bearer_token(
                    self.agent,
                    header,
                    self.repository,
                    &scope,
                    self.github_token,
                    self.allow_loopback,
                )?;
                self.bearer = Some(exchanged);
                exchanged_once = true;
                continue;
            }

            if matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308)
                && let Some(location) = resp
                    .headers()
                    .get("location")
                    .and_then(|value| value.to_str().ok())
            {
                let next_url =
                    if location.starts_with("http://") || location.starts_with("https://") {
                        location.to_owned()
                    } else if location.starts_with('/') {
                        let origin = url_origin(&current_url).with_context(|| {
                            format!("resolving relative redirect from {current_url}")
                        })?;
                        format!("{origin}{location}")
                    } else {
                        bail!("refusing relative OCI redirect {location:?} from {current_url}");
                    };
                validate_remote_url(&next_url, self.allow_loopback)?;
                if url_origin(&next_url) != initial_origin.as_deref() {
                    send_auth = false;
                }
                current_url = next_url;
                continue;
            }

            return Ok(resp);
        }
        bail!("too many redirects fetching {url}")
    }

    /// GETs `url`, enforces `max_bytes`, and verifies the body matches
    /// `expected_digest` (`sha256:<64-hex>`), validating `expected_digest`
    /// before any network request is made.
    pub(in crate::release) fn get_verified(
        &mut self,
        url: &str,
        accept: Option<&str>,
        expected_digest: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        let expected_hex = validate_sha256_digest(expected_digest)?;
        let mut resp = self.get(url, accept)?;
        ensure!(resp.status() == 200, "{url} answered {}", resp.status());
        let bytes = resp
            .body_mut()
            .with_config()
            .limit(max_bytes)
            .read_to_vec()
            .with_context(|| format!("reading {url} (limit {max_bytes} bytes)"))?;
        let actual_hex = format!("{:x}", Sha256::digest(&bytes));
        ensure!(
            actual_hex.eq_ignore_ascii_case(expected_hex),
            "OCI digest mismatch for {url}: expected {expected_digest}, got sha256:{actual_hex}"
        );
        Ok(bytes)
    }
}

/// Exchanges a `401` response's `WWW-Authenticate: Bearer ...` challenge for
/// an OCI registry bearer token (pull or push), authenticating with `token`
/// (e.g. `GITHUB_TOKEN`) via Basic auth when supplied, and validating
/// `challenge.realm` against SSRF rules.
pub(in crate::release) fn exchange_bearer_token(
    agent: &Agent,
    www_authenticate: &str,
    repository: &str,
    default_scope: &str,
    token: Option<&str>,
    allow_loopback: bool,
) -> Result<String> {
    let challenge = bearer_challenge(www_authenticate)
        .with_context(|| format!("401 with no Bearer challenge ({www_authenticate:?})"))?;
    request_bearer_token(
        agent,
        &challenge,
        repository,
        default_scope,
        token,
        allow_loopback,
    )
}

fn request_bearer_token(
    agent: &Agent,
    challenge: &Challenge,
    repository: &str,
    default_scope: &str,
    token: Option<&str>,
    allow_loopback: bool,
) -> Result<String> {
    validate_remote_url(&challenge.realm, allow_loopback)?;
    let scope = challenge.scope.as_deref().unwrap_or(default_scope);
    let request = agent
        .get(&challenge.realm)
        .query("scope", scope)
        .header("User-Agent", USER_AGENT);
    let request = match &challenge.service {
        Some(service) => request.query("service", service),
        None => request,
    };
    let request = match token {
        Some(token) if !token.is_empty() => request.header(
            "Authorization",
            format!(
                "Basic {}",
                data_encoding::BASE64.encode(format!("x-access-token:{token}").as_bytes())
            ),
        ),
        _ => request,
    };
    let mut response = request
        .call()
        .with_context(|| format!("asking {} for an OCI token", challenge.realm))?;
    let status = response.status();
    if status != 200 {
        bail!(
            "{} answered {status} to a token request for {repository}",
            challenge.realm
        );
    }
    let answer: PullToken = response
        .body_mut()
        .with_config()
        .limit(MAX_OCI_TOKEN_BYTES)
        .read_json()
        .with_context(|| format!("reading {}'s OCI token", challenge.realm))?;
    answer
        .token
        .or(answer.access_token)
        .with_context(|| format!("{} answered no token", challenge.realm))
}

/// A `WWW-Authenticate: Bearer …` challenge's parameters.
#[derive(Debug, PartialEq, Eq)]
struct Challenge {
    realm: String,
    service: Option<String>,
    scope: Option<String>,
}

/// The parameters of a Bearer challenge, `Bearer realm="…",service="…",
/// scope="…"`; a quoted value may hold commas.
fn bearer_challenge(header: &str) -> Option<Challenge> {
    let (scheme, mut rest) = header.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let (mut realm, mut service, mut scope) = (None, None, None);
    loop {
        rest = rest.trim_start_matches([',', ' ']);
        let Some((key, after)) = rest.split_once('=') else {
            break;
        };
        let (value, after) = match after.strip_prefix('"') {
            Some(quoted) => {
                let (value, after) = quoted.split_once('"')?;
                (value, after)
            }
            None => after.split_once(',').unwrap_or((after, "")),
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "realm" => realm = Some(value.to_owned()),
            "service" => service = Some(value.to_owned()),
            "scope" => scope = Some(value.to_owned()),
            _ => {}
        }
        rest = after;
    }
    Some(Challenge {
        realm: realm?,
        service,
        scope,
    })
}

/// The target of a `Link` header's `rel="next"` entry, which a registry
/// sends while more tags are left.
pub(in crate::release) fn next_page(header: &str) -> Option<&str> {
    header.split(',').find_map(|link| {
        let (target, parameters) = link.split_once(';')?;
        parameters
            .split(';')
            .any(|parameter| parameter.trim() == r#"rel="next""#)
            .then(|| target.trim().trim_start_matches('<').trim_end_matches('>'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bearer_challenge_gives_its_realm_service_and_scope() {
        assert_eq!(
            bearer_challenge(
                r#"Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="repository:goodfetch/collie:pull,push""#
            ),
            Some(Challenge {
                realm: "https://ghcr.io/token".to_owned(),
                service: Some("ghcr.io".to_owned()),
                scope: Some("repository:goodfetch/collie:pull,push".to_owned()),
            })
        );
        assert_eq!(bearer_challenge(r#"Basic realm="registry""#), None);
        assert_eq!(bearer_challenge(r#"Bearer service="ghcr.io""#), None);
    }

    #[test]
    fn the_next_page_is_the_link_whose_rel_is_next() {
        assert_eq!(
            next_page(r#"</v2/goodfetch/collie/tags/list?last=1.4.0&n=100>; rel="next""#),
            Some("/v2/goodfetch/collie/tags/list?last=1.4.0&n=100")
        );
        assert_eq!(
            next_page(
                r#"<https://a.example/first>; rel="prev", <https://a.example/next>; rel="next""#
            ),
            Some("https://a.example/next")
        );
        assert_eq!(next_page(r#"</v2/x/tags/list>; rel="prev""#), None);
    }

    #[test]
    fn stable_moving_tag_uses_latest_n_for_previous_major_patch() {
        let tags: BTreeSet<String> = ["1.4.0", "2.0.0"].into_iter().map(str::to_owned).collect();
        let newest: ProductVersion = "2.0.1".parse().expect("valid semver");
        assert_eq!(stable_moving_tag(&tags, &newest).as_deref(), Some("latest"));

        let prev_major_patch: ProductVersion = "1.4.1".parse().expect("valid semver");
        assert_eq!(
            stable_moving_tag(&tags, &prev_major_patch).as_deref(),
            Some("latest-1")
        );

        let superseded_tags: BTreeSet<String> = ["1.4.0", "1.4.2", "2.0.0"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(stable_moving_tag(&superseded_tags, &prev_major_patch), None);

        let rc: ProductVersion = "2.1.0-rc.1".parse().expect("valid semver");
        assert_eq!(stable_moving_tag(&tags, &rc), None);
    }
}
