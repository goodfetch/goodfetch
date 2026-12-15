//! What every HTTP-backed provider does the same way with its server, an
//! Operator-configured endpoint reached through the engine's own HTTP
//! client: which addresses a setting may name, and what a request that
//! reached no answer, or an answer that is no JSON, means.

use std::net::IpAddr;

use goodfetch_engine::http_client::WholeFailure;
use goodfetch_engine::secret_endpoint::ANSWER_LIMIT;
use goodfetch_engine::secrets::{PartyText, ProviderFailure};
use url::{Host, Url};

/// `address` as a server's URL: `https:`, or `http:` for a loopback host
/// only, as a development server's or a local stand-in's; otherwise why
/// not, as a clause.
pub(crate) fn server_url(address: &str) -> Result<Url, &'static str> {
    url_of(address, &[])
}

/// The link-local addresses where the clouds serve an instance's or a
/// task's identity over plain HTTP: AWS's instance metadata service, IPv4
/// and IPv6, which GCP's and Azure's share at 169.254.169.254, and the
/// container credentials endpoint of ECS and of EKS Pod Identity; and the
/// name GCP's metadata server answers at.
const IDENTITY_HOSTS: [&str; 6] = [
    "169.254.169.254",
    "[fd00:ec2::254]",
    "169.254.170.2",
    "169.254.170.23",
    "[fd00:ec2::23]",
    "metadata.google.internal",
];

/// `address` as an identity endpoint's URL: as [`server_url`] takes it, or
/// plain `http:` at one of the link-local addresses a cloud serves an
/// instance's identity at, which never leaves the host's link.
pub(crate) fn metadata_url(address: &str) -> Result<Url, &'static str> {
    url_of(address, &IDENTITY_HOSTS)
}

/// `address` as a server's URL, plain `http:` taken for loopback and for
/// the hosts `plain` lists.
fn url_of(address: &str, plain: &[&str]) -> Result<Url, &'static str> {
    let url = Url::parse(address).map_err(|_| "which is no URL")?;
    if url.query().is_some() || url.fragment().is_some() || !url.username().is_empty() {
        return Err(
            "a URL with a query, a fragment or a user name, which a server's address never holds",
        );
    }
    let loopback = match url.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(address)) => IpAddr::V4(address).is_loopback(),
        Some(Host::Ipv6(address)) => IpAddr::V6(address).is_loopback(),
        None => return Err("a URL with no host"),
    };
    match url.scheme() {
        "https" => Ok(url),
        "http" if loopback || url.host_str().is_some_and(|host| plain.contains(&host)) => Ok(url),
        "http" => Err(
            "a plain `http:` URL off loopback, which would send the credentials unencrypted; use `https:`",
        ),
        _ => Err("a URL of neither `https:` nor `http:`"),
    }
}

/// What a request to `service`'s server at `server`, which `setting`
/// names, that reached no answer means.
pub(crate) fn unreached(
    failure: WholeFailure,
    service: &str,
    server: &Url,
    setting: &str,
) -> ProviderFailure {
    let refused = |fix: String| ProviderFailure::Refused { fix };
    match failure {
        WholeFailure::Refused(refused_by) => refused(format!(
            "{service} at `{server}` is refused by the egress policy: {refused_by}"
        )),
        WholeFailure::CertificateInvalid(invalid) => refused(format!(
            "{service} at `{server}` presented a certificate that failed verification ({invalid}); list the authority that signed it under `tls.trusted_cas` for its host. `tls.accept_invalid_certs` makes no exception for a Secret provider."
        )),
        WholeFailure::ClientCertificate(failure) => refused(format!(
            "{service} at `{server}` was not reached because its client certificate cannot be presented ({failure}); fix its entry under `tls.client_certificates`."
        )),
        WholeFailure::Network => refused(format!(
            "{service} at `{server}` did not answer; check `{setting}` and the network, then try again."
        )),
        WholeFailure::TooLong { .. } => {
            tracing::warn!(service, "the Secret provider's endpoint failed");
            oversized_reply()
        }
    }
}

/// Keep only the limit in the diagnostic, never the partial reply.
pub(crate) fn oversized_reply() -> ProviderFailure {
    ProviderFailure::Unrecognized(PartyText::new(format!(
        "the Secret provider's endpoint answered more than {ANSWER_LIMIT} bytes"
    )))
}

/// `body` as JSON, or an unrecognized failure of `service`'s.
pub(crate) fn json_of(body: &[u8], service: &str) -> Result<serde_json::Value, ProviderFailure> {
    serde_json::from_slice(body).map_err(|_| {
        tracing::warn!(service, "the Secret provider answered no JSON");
        ProviderFailure::Unrecognized(PartyText::new(String::from_utf8_lossy(body).into_owned()))
    })
}

/// A JSON value as a secret's text: a text value as it is, any other as its
/// JSON text; none for an absent or null value.
pub(crate) fn text_of(value: Option<&serde_json::Value>) -> Option<String> {
    match value {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(text)) => Some(text.clone()),
        Some(other) => Some(other.to_string()),
    }
}

/// The variable `name` of `environment`, when set to text that is not
/// empty.
pub(crate) fn variable(
    environment: &std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>,
    name: &str,
) -> Option<String> {
    environment
        .get(&std::ffi::OsString::from(name))
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}
