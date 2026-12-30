//! A Session's proxy (spec #577; ADRs 0021, 0053, 0059, 0060 and 0092; ADR
//! 0037 / SA-22): the one proxy every request of a Session goes through,
//! read from the Session's settings when it opens, its password resolved
//! from its Secret reference then and held only as a `SecretString`. The
//! browser takes it as its browser context's `proxyServer`, so a page or a
//! request never has one of its own. An HTTP or HTTPS proxy's credentials
//! answer the browser's `Fetch.authRequired`; a SOCKS5 proxy's, which
//! Chromium cannot give, go through the loopback [`relay`] the Session
//! opens, an HTTP proxy of its own whose per-Session credentials answer it
//! instead. [`party`] tells the proxy's own failures from the site's, and
//! [`limits`] holds each navigation through the proxy to its limits, shared
//! by every run of the user (ADRs 0053 and 0088).
//!
//! A Session whose `proxy.provider` names a Proxy provider gets its one
//! proxy from the provider's driver ([`crate::proxy_provider`]) instead,
//! behind a loopback relay that charges every byte to its Run under the
//! proxy's kind; `proxy.server` and `proxy.provider` together are refused.
//!
//! Size: one concern — opening and holding a Session's single proxy (direct
//! or provider-backed), its relay, its limits and its offered kinds.

mod bypass;
mod limits;
mod party;
mod relay;
mod transport;

pub use relay::accepting;
pub use transport::{ProxyRoute, TransportPermit, TransportProxy};

use std::net::SocketAddr;
use std::sync::Arc;

use data_encoding::BASE64;

use crate::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use goodfetch_engine::client::Client;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::dns::HostMapping;
use goodfetch_engine::egress::{EndpointPolicy, Gate};
use goodfetch_engine::endpoint::Refusals;
use goodfetch_engine::http_client;
use goodfetch_engine::ledger::RunCharging;
use goodfetch_engine::mask::Reach;
use goodfetch_engine::net_error::NetError;
use goodfetch_engine::plugin_kinds::run_plugins::RunPlugins;
use goodfetch_engine::plugin_kinds::{Failure as PluginFailure, call_sdk_handler};
use goodfetch_engine::politeness::RunPoliteness;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::runs::ReportWarnings;
use goodfetch_engine::secrets::{Purpose, RunSecrets, secret_error};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::tls::Trust;
use goodfetch_engine::{CallError, named};
use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::page::proxy::{
    CountryCode, PROXY_AUTH_FAILED, PROXY_BYPASS, PROXY_COUNTRY, PROXY_KIND, PROXY_PASSWORD,
    PROXY_PROVIDER, PROXY_PROVIDER_UNAVAILABLE, PROXY_PROVIDERS, PROXY_RELAY_UNAVAILABLE,
    PROXY_SERVER, PROXY_STICKY_LIFETIME, PROXY_UNAVAILABLE, PROXY_USERNAME, ProxyAuthFailedDetails,
    ProxyKind, ProxyProviderConfiguration, ProxyProviderFailure, ProxyProviderUnavailableDetails,
    ProxyRelayUnavailableDetails, ProxyScheme, ProxyServer, ProxyUnavailableDetails,
};
use goodfetch_protocol::page::{PageResponse, SessionId};
use goodfetch_protocol::plugin::kinds::{
    PROXY_ACQUIRE, PROXY_HANDLER_FAILED, ProxyAcquireParams, ProxyAcquireResult,
    ProxyHandlerFailedDetails,
};
use goodfetch_protocol::politeness::POLITENESS_PROXY_CONCURRENCY;
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::settings::{SETTING_INVALID, SettingInvalidDetails, TIMEOUT_PLUGIN};
use secrecy::{ExposeSecret as _, SecretString};

use self::limits::{
    Account, ProxyLimits, ProxyLimitsOpenError, proxy_permit_unavailable, proxy_wait_stopped,
};
pub(crate) use self::limits::{
    AdaptiveCeiling, ProxyPermit, TABLES, TakenPermit, taken as take_politeness_permit,
    whole_key_state,
};
pub use self::party::{Answer, Party, party};
pub(crate) use self::party::{PROXY_STATUS, refusal};
use self::relay::{Credentials, Mode, Relay, UpstreamTls, basic};
use crate::egress_relay::serve::{Met, Upstream};
use crate::egress_relay::{Chain, Outcomes};
use crate::proxy_provider::{
    Chosen, OpenError, ProxyDriver, ProxyUsage, Refusal, TranslatedFailure, Wanted, priced,
};

/// The rule that sends loopback through the proxy too, as Playwright does,
/// so a Session's every request takes its proxy.
pub(crate) const PROXIED_LOOPBACK: &str = "<-loopback>";

/// The identity and the powers of a Run a Session's proxy takes in place of
/// the handle (ADR 0145).
#[derive(Clone)]
pub(crate) struct RunPowers {
    /// The Run's identity, starting the proxy's tasks on its Session's
    /// owner, whose end stops them (ADR 0146).
    pub(crate) identity: RunIdentity,
    /// The Run's Secrets, which resolve the proxy's password.
    pub(crate) secrets: RunSecrets,
    /// The Politeness the Run shares, which holds the proxy's limits.
    pub(crate) politeness: RunPoliteness,
    /// What a Proxy provider's bytes are charged to.
    pub(crate) charging: RunCharging,
    /// The user's Audit log, where a relay records wrong credentials.
    pub(crate) refusals: Refusals,
    /// The Run's Plugins and SDK handlers, for SDK Proxy providers (ADR 0104).
    pub(crate) plugins: Arc<RunPlugins>,
}

/// A Session's proxy, as it opened.
pub(crate) struct SessionProxy {
    server: ProxyServer,
    bypass: Option<String>,
    /// Pre-compiled `proxy.bypass` rules (C5-6), parsed once on open.
    bypass_rules: bypass::BypassRules,
    username: Option<String>,
    password: Option<SecretString>,
    /// The loopback relay of a SOCKS5 proxy with credentials, and of every
    /// proxy a Proxy provider gave.
    relay: Option<Relay>,
    /// What a Proxy provider gave, if one did.
    provided: Option<Provided>,
    /// Its mandatory limits, shared by every run of the user, or the local
    /// open failure that withholds every proxied hop unsent while still
    /// allowing `proxy.bypass` direct routes.
    limits: ProxyLimitState,
    /// What the Session's egress relay met on its connections to the
    /// proxy, by the authority each asked for: whether it failed to open,
    /// and whether the proxy refused the credentials.
    through_relay: Outcomes,
    /// How the proxy's own addresses are judged: as an Operator-configured
    /// endpoint's, under `egress.no_private_endpoints` (ADR 0017).
    judged: EndpointPolicy,
}

/// A Session proxy's mandatory Politeness limits, or the local store-open
/// failure that withholds every proxied hop unsent while still allowing
/// policy-authorized `proxy.bypass` direct routes.
enum ProxyLimitState {
    Active(Arc<ProxyLimits>),
    OpenFailed {
        error: CallError,
        ending: CancellationToken,
        stopped: Box<dyn Fn() -> CallError + Send + Sync>,
    },
}

async fn open_proxy_limits(
    settings: &Resolved,
    run: &RunPowers,
    account: Account<'_>,
) -> Result<ProxyLimitState, CallError> {
    match ProxyLimits::open(settings, run, account).await {
        Ok(limits) => Ok(ProxyLimitState::Active(limits)),
        Err(ProxyLimitsOpenError::InvalidRule(reason)) => {
            Err(invalid(settings, &POLITENESS_PROXY_CONCURRENCY, reason))
        }
        Err(ProxyLimitsOpenError::Politeness(error)) => {
            tracing::warn!(
                %error,
                "the Politeness store did not open for the Session's proxy; proxied hops will be withheld unsent"
            );
            let run_identity = run.identity.clone();
            Ok(ProxyLimitState::OpenFailed {
                error: proxy_permit_unavailable(&run.identity, "store failed to open", &error),
                ending: run.identity.owner().child_token(),
                stopped: Box::new(move || proxy_wait_stopped(&run_identity)),
            })
        }
    }
}

/// The proxy a Proxy provider gave a Session, for its life.
struct Provided {
    /// Its provider's driver, which holds the provider name and hosted
    /// failure translation.
    driver: ProxyDriver,
    chosen: Chosen,
    /// Configured account username (`proxy.providers.<name>.username`), kept
    /// separately from the formatted sticky wire username so `Debug` and
    /// `proxy_auth_failed` never expose hosted sticky session tokens.
    account_username: Option<String>,
    /// What its bytes are charged to.
    usage: Arc<ProxyUsage>,
    /// When the Session opened, on its Run's clock.
    opened: Instant,
    /// Its Run's clock, which tells how long the Session lived.
    clock: Clock,
    /// Whether the Run was warned that the Session outlived its sticky
    /// lifetime.
    warned: Mutex<bool>,
}

/// Where a Session opens among its Run's, for its proxy.
pub(crate) struct Opening<'a> {
    /// The Session's ID, which a provider's sticky username names.
    pub(crate) session: &'a SessionId,
    /// Its position among the Run's Sessions, from 1, which picks its
    /// provider's server in turn.
    pub(crate) ordinal: u64,
    /// The currencies of the currency Limits on `proxy_bytes` that hold
    /// the Run, which a provider's price must be in.
    pub(crate) currencies: &'a [String],
    /// A proxy kind override from a crawl's Session pool (spec #600),
    /// taking precedence over `proxy.kind` when set.
    pub(crate) proxy_kind: Option<ProxyKind>,
}

/// One proxy kind offered by a Run's configured Proxy provider, with
/// whether the provider has more than one exit for that kind (ADR 0021).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OfferedProxyKind {
    /// The proxy kind.
    pub kind: ProxyKind,
    /// Whether the provider can issue a fresh exit on rotation within this
    /// kind (always true for hosted providers; true for `list` when more
    /// than one server is configured for this kind).
    pub rotatable: bool,
}

/// The distinct proxy kinds the Run's configured `proxy.provider` offers,
/// cheapest first (`datacenter`, `isp`, `residential`, `mobile`); empty
/// when no `proxy.provider` is set (spec #600; ADR 0021).
///
/// # Errors
///
/// `setting_invalid` when `proxy.provider` names no built-in provider or
/// its configuration in `proxy.providers` is invalid.
pub fn offered_proxy_kinds(settings: &Resolved) -> Result<Vec<OfferedProxyKind>, CallError> {
    let Some(name) = settings.get::<Option<&str>>(&PROXY_PROVIDER) else {
        return Ok(Vec::new());
    };
    let (_, driver) = configured_driver(settings, name)?;
    let country = wanted(settings).country;
    Ok(driver
        .offered_kinds(country.as_ref())
        .into_iter()
        .map(|(kind, rotatable)| OfferedProxyKind { kind, rotatable })
        .collect())
}

impl std::fmt::Debug for SessionProxy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionProxy")
            .field("server", &self.server.to_string())
            .field("username", &self.reported_username())
            .finish_non_exhaustive()
    }
}

/// `setting_invalid` for `key`, set at `settings`' layer for it, because of
/// `reason`.
fn invalid(settings: &Resolved, setting: &Setting, reason: String) -> CallError {
    let key = setting.name;
    let layer = settings.effective(setting).map(|effective| effective.layer);
    let named = layer.map_or_else(
        || key.to_owned(),
        |layer| named::setting_in(key, layer).to_string(),
    );
    CallError::new(
        &SETTING_INVALID,
        format!("`{named}` is refused: {reason}"),
        &SettingInvalidDetails {
            key: key.to_owned(),
            layer,
            reason,
            limit: None,
            fix: None,
        },
    )
}

/// `setting_invalid` for what a Proxy provider's driver refused.
fn refused(settings: &Resolved, refusal: &Refusal) -> CallError {
    let names = |items: Vec<String>| {
        if items.is_empty() {
            "none".to_owned()
        } else {
            items.join(", ")
        }
    };
    match refusal {
        Refusal::KindNotOffered {
            provider,
            asked,
            offered,
        } => invalid(
            settings,
            &PROXY_KIND,
            format!(
                "the Proxy provider `{provider}` offers no `{asked}` proxy; it offers {}",
                names(offered.iter().map(ToString::to_string).collect())
            ),
        ),
        Refusal::CountryNotOffered {
            provider,
            asked,
            kind,
            offered,
        } => invalid(
            settings,
            &PROXY_COUNTRY,
            format!(
                "the Proxy provider `{provider}` offers no `{kind}` proxy in `{asked}`; it offers {}",
                names(offered.iter().map(ToString::to_string).collect())
            ),
        ),
        Refusal::Empty { provider } => invalid(
            settings,
            &PROXY_PROVIDERS,
            format!(
                "the Proxy provider `{provider}` offers no proxy: give `proxy.providers.{provider}.servers` in configuration"
            ),
        ),
        Refusal::Unpriced { provider, currency } => invalid(
            settings,
            &PROXY_PROVIDERS,
            format!(
                "a currency Limit on `proxy_bytes` in {currency} holds the Run, and the Proxy provider `{provider}` has no price in {currency}: set `proxy.providers.{provider}.price`, such as `5 {currency}` per GB, in configuration"
            ),
        ),
        Refusal::InvalidStickySession { provider } => invalid(
            settings,
            &PROXY_PROVIDER,
            format!(
                "the sticky session token for Proxy provider `{provider}` must be 1 to 50 ASCII letters or digits"
            ),
        ),
    }
}

/// The setting, `proxy.username` or `proxy.password`, whose value is longer
/// than the 255 bytes a SOCKS5 proxy takes it in (RFC 1929); none when both
/// fit.
fn too_long_for_socks5(
    username: &str,
    password: Option<&SecretString>,
) -> Option<&'static Setting> {
    const MOST: usize = u8::MAX as usize;
    if username.len() > MOST {
        Some(&PROXY_USERNAME)
    } else if password.is_some_and(|password| password.expose_secret().len() > MOST) {
        Some(&PROXY_PASSWORD)
    } else {
        None
    }
}

/// `setting_invalid` for credentials a SOCKS5 proxy cannot take, set as
/// `key` in `settings`, if `username` or `password` is too long.
fn fits_socks5(
    settings: &Resolved,
    key: Option<&Setting>,
    username: &str,
    password: Option<&SecretString>,
) -> Result<(), CallError> {
    match too_long_for_socks5(username, password) {
        Some(long) => Err(invalid(
            settings,
            key.unwrap_or(long),
            format!(
                "a SOCKS5 proxy takes a username and a password of at most 255 bytes each (RFC 1929), and `{}` is longer",
                long.name
            ),
        )),
        None => Ok(()),
    }
}

/// The proxy kind, country and sticky lifetime `settings` ask a Proxy
/// provider for.
fn wanted(settings: &Resolved) -> Wanted {
    Wanted {
        kind: settings
            .get::<Option<&str>>(&PROXY_KIND)
            .and_then(ProxyKind::named),
        country: settings
            .value(&PROXY_COUNTRY)
            .as_str()
            .map(CountryCode::parse)
            .transpose()
            .expect("invariant: `proxy.country`'s value was checked against its kind"),
        sticky_lifetime: settings.get(&PROXY_STICKY_LIFETIME),
        sticky_session: None,
    }
}

/// Reads `proxy.providers.<name>` from `settings` and opens its built-in
/// [`ProxyDriver`].
///
/// # Errors
///
/// `setting_invalid` for a name no built-in provider has, an account its
/// adapter cannot build on, `zones` beside a provider other than
/// `bright_data`, which names no zone, or `sticky_ip_lock` beside a provider
/// other than `oxylabs`, which offers no hard IP-lock.
fn configured_driver(
    settings: &Resolved,
    name: &str,
) -> Result<(ProxyProviderConfiguration, ProxyDriver), CallError> {
    let configuration = settings
        .value(&PROXY_PROVIDERS)
        .get(name)
        .map(ProxyProviderConfiguration::read)
        .transpose()
        .expect("invariant: `proxy.providers`' entries were checked against their kind")
        .unwrap_or_default();
    let driver = ProxyDriver::open(name, &configuration).map_err(|error| match error {
        OpenError::ZonesNotSupported => invalid(
            settings,
            &PROXY_PROVIDERS,
            format!(
                "`proxy.providers.{name}.zones` names zones, which only `bright_data` has: leave it out"
            ),
        ),
        OpenError::StickyIpLockNotSupported => invalid(
            settings,
            &PROXY_PROVIDERS,
            format!(
                "`proxy.providers.{name}.sticky_ip_lock` requests hard IP-lock, which only `oxylabs` offers: leave it out or set it to `false`"
            ),
        ),
        OpenError::Account(reason) => invalid(settings, &PROXY_PROVIDERS, reason),
        OpenError::UnknownProvider => invalid(
            settings,
            &PROXY_PROVIDER,
            format!(
                "no Proxy provider is named `{name}`: the built-in ones are `bright_data`, `oxylabs`, `apify` and `list`"
            ),
        ),
    })?;
    Ok((configuration, driver))
}

/// Parses and validates an SDK Proxy provider's `server` URL (`http://`,
/// `https://`, `socks5://` or `socks5h://`).
fn parse_sdk_proxy_server(
    name: &str,
    raw: &str,
    handler_failed: &impl Fn(&str) -> CallError,
) -> Result<ProxyServer, CallError> {
    ProxyServer::parse(raw).map_err(|error| {
        tracing::warn!(provider = name, %error, "SDK proxy.acquire returned an invalid server URL");
        handler_failed(&format!("invalid proxy server URL: {error}"))
    })
}

/// How the relay reaches the proxy a Proxy provider chose: SOCKS5 or HTTP
/// (inside TLS when `server` is `https://`, verified against the Run's `Trust`
/// built once at Session open per ADR 0042), with its optional credentials.
///
/// # Errors
///
/// `setting_invalid` for credentials too long for a SOCKS5 proxy.
async fn relay_mode(
    settings: &Resolved,
    run: &RunPowers,
    setting: &Setting,
    server: &ProxyServer,
    username: Option<&str>,
    password: Option<&SecretString>,
) -> Result<Mode, CallError> {
    Ok(match (username, server.scheme.is_socks()) {
        (Some(username), true) => {
            fits_socks5(settings, Some(setting), username, password)?;
            Mode::Socks5 {
                credentials: Some(Credentials {
                    username: username.to_owned(),
                    password: password.cloned().unwrap_or_else(|| SecretString::from("")),
                }),
            }
        }
        (None, true) => Mode::Socks5 { credentials: None },
        (username, false) => {
            let tls = if server.scheme == ProxyScheme::Https {
                let trust = Trust::of(settings, run.identity.owner()).await;
                let config = Arc::new(trust.client_config(run.identity.clock(), None));
                Some(UpstreamTls {
                    host: server.host.clone(),
                    config,
                })
            } else {
                None
            };
            Mode::Http {
                authorization: username.map(|username| {
                    let secret = password.map_or("", SecretString::expose_secret);
                    SecretString::from(basic(username, secret))
                }),
                tls,
            }
        }
    })
}

/// `setting_invalid` for `key`, whose value needs `needs`.
fn needs(key: &str, needed: &str) -> CallError {
    CallError::new(
        &SETTING_INVALID,
        format!(
            "`{}` is set without `{}`, which it needs",
            named::setting(key),
            named::setting(needed)
        ),
        &SettingInvalidDetails {
            key: key.to_owned(),
            layer: None,
            reason: format!("`{key}` needs `{needed}`"),
            limit: None,
            fix: None,
        },
    )
}

impl SessionProxy {
    /// The proxy `settings`, a Session's, name for a Session of `run`'s Run,
    /// if they name one: its password resolved now, and a SOCKS5 proxy with
    /// credentials behind a loopback relay opened now, whose tasks start on
    /// `run`'s identity's owner.
    ///
    /// # Errors
    ///
    /// `setting_invalid` for credentials without `proxy.server` or a
    /// password without a username, the Secret provider's codes when the
    /// password does not resolve, and `proxy_unavailable` when the relay
    /// cannot open or a SOCKS5 proxy's host has no address.
    pub(crate) async fn open(
        settings: &Resolved,
        run: &RunPowers,
        opening: &Opening<'_>,
    ) -> Result<Option<Self>, CallError> {
        Self::open_with_sticky(settings, run, opening, None).await
    }

    /// Like [`Self::open`], optionally pinning a hosted Proxy provider's sticky
    /// session token to `sticky_session` when reusing a Saved identity
    /// (ADR 0035).
    pub(crate) async fn open_with_sticky(
        settings: &Resolved,
        run: &RunPowers,
        opening: &Opening<'_>,
        sticky_session: Option<&str>,
    ) -> Result<Option<Self>, CallError> {
        let text = |setting: &Setting| settings.get::<Option<&str>>(setting).map(str::to_owned);
        let username = text(&PROXY_USERNAME);
        let reference = settings.get::<Option<SecretReference>>(&PROXY_PASSWORD);
        if let Some(provider) = text(&PROXY_PROVIDER) {
            let also = [&PROXY_SERVER, &PROXY_USERNAME, &PROXY_PASSWORD]
                .into_iter()
                .find(|setting| !settings.value(setting).is_null())
                .map(|setting| setting.name);
            if let Some(also) = also {
                return Err(invalid(
                    settings,
                    &PROXY_PROVIDER,
                    format!(
                        "the Session resolves both `{also}` and `proxy.provider`: a Session's one proxy is either `proxy.server`, with `proxy.username` and `proxy.password`, or a Proxy provider's, whose credentials are `proxy.providers.{provider}.username` and `.password`"
                    ),
                ));
            }
            return Self::provided(settings, run, opening, &provider, sticky_session)
                .await
                .map(Some);
        }
        let Some(server) = settings.value(&PROXY_SERVER).as_str().map(str::to_owned) else {
            if username.is_some() {
                return Err(needs(PROXY_USERNAME.name, PROXY_SERVER.name));
            }
            if reference.is_some() {
                return Err(needs(PROXY_PASSWORD.name, PROXY_SERVER.name));
            }
            return Ok(None);
        };
        let server = ProxyServer::parse(&server)
            .expect("invariant: `proxy.server`'s value was checked against its kind");
        let judged = EndpointPolicy::of(settings);
        let relayed = username.is_some() && server.scheme.is_socks();
        let addresses =
            proxy_addresses(&server, judged, relayed, || lookup(&server, settings)).await?;
        let password = match (&username, reference) {
            (None, Some(_)) => return Err(needs(PROXY_PASSWORD.name, PROXY_USERNAME.name)),
            (_, None) => None,
            (Some(_), Some(reference)) => {
                let layer = settings
                    .effective(&PROXY_PASSWORD)
                    .map(|effective| effective.layer);
                let purpose = Purpose {
                    placeholder: PROXY_PASSWORD.name,
                    domain: Some(&server.host),
                    domains: &[],
                    layer,
                    run_id: Some(run.identity.id()),
                };
                let resolved = run
                    .secrets
                    .resolve(&reference, &purpose)
                    .await
                    .map_err(|error| secret_error(&error))?;
                if let Some(user) = username.as_deref() {
                    join_proxy_basic_mask(run.secrets.mask(), PROXY_PASSWORD.name, user, &resolved);
                }
                Some(resolved)
            }
        };
        let relay = match (&username, server.scheme.is_socks()) {
            (Some(username), true) => {
                fits_socks5(settings, None, username, password.as_ref())?;
                let password = password.clone().unwrap_or_else(|| SecretString::from(""));
                let mode = Mode::Socks5 {
                    credentials: Some(Credentials {
                        username: username.clone(),
                        password,
                    }),
                };
                let relay = Relay::open(run, addresses, mode, None, false)
                    .await
                    .map_err(|error| relay_unavailable(&server, &error))?;
                Some(relay)
            }
            _ => None,
        };
        let account = Account::Proxy {
            server: &server,
            username: username.as_deref(),
        };
        let limits = open_proxy_limits(settings, run, account).await?;
        let bypass = text(&PROXY_BYPASS);
        let bypass_rules = bypass::BypassRules::parse(bypass.as_deref());
        Ok(Some(Self {
            server,
            bypass,
            bypass_rules,
            username,
            password,
            relay,
            provided: None,
            limits,
            through_relay: Outcomes::default(),
            judged,
        }))
    }

    async fn resolve_provider_password(
        settings: &Resolved,
        run: &RunPowers,
        chosen: &Chosen,
        password: Option<&SecretReference>,
    ) -> Result<Option<SecretString>, CallError> {
        let (Some(user), Some(reference)) = (chosen.username.as_deref(), password) else {
            return Ok(None);
        };
        let purpose = Purpose {
            placeholder: PROXY_PROVIDERS.name,
            domain: Some(&chosen.server.host),
            domains: &[],
            layer: settings
                .effective(&PROXY_PROVIDERS)
                .map(|effective| effective.layer),
            run_id: Some(run.identity.id()),
        };
        let resolved = run
            .secrets
            .resolve(reference, &purpose)
            .await
            .map_err(|error| secret_error(&error))?;
        join_proxy_basic_mask(run.secrets.mask(), PROXY_PROVIDERS.name, user, &resolved);
        Ok(Some(resolved))
    }

    /// The proxy the Proxy provider `name` gives the Session `opening`
    /// names, as `settings` ask: its password resolved now, and the relay
    /// that charges its bytes opened now.
    async fn provided(
        settings: &Resolved,
        run: &RunPowers,
        opening: &Opening<'_>,
        name: &str,
        sticky_session: Option<&str>,
    ) -> Result<Self, CallError> {
        if let Some((client, clock)) = run.plugins.sdk_handler("proxy", name).await {
            return Self::provided_by_sdk(settings, run, opening, name, client, clock).await;
        }
        let (configuration, driver) = configured_driver(settings, name)?;
        let hosted = driver.is_hosted();
        let mut ask = wanted(settings);
        if let Some(kind) = opening.proxy_kind {
            ask.kind = Some(kind);
        }
        ask.sticky_session = sticky_session.map(str::to_owned);
        let chosen = driver
            .choose(&ask, &opening.session.0, opening.ordinal)
            .map_err(|refusal| refused(settings, &refusal))?;
        let currencies: Vec<&str> = opening.currencies.iter().map(String::as_str).collect();
        let price = priced(driver.name(), &currencies, configuration.price.as_ref())
            .map_err(|refusal| refused(settings, &refusal))?;
        let password = Self::resolve_provider_password(
            settings,
            run,
            &chosen,
            configuration.password.as_ref(),
        )
        .await?;
        let judged = EndpointPolicy::of(settings);
        let addresses = proxy_addresses(&chosen.server, judged, true, || {
            lookup(&chosen.server, settings)
        })
        .await?;
        let mode = relay_mode(
            settings,
            run,
            &PROXY_PROVIDERS,
            &chosen.server,
            chosen.username.as_deref(),
            password.as_ref(),
        )
        .await?;
        let usage = Arc::new(ProxyUsage::new(
            run.identity.clone(),
            run.charging.clone(),
            chosen.kind,
            price,
        ));
        let relay = Relay::open(run, addresses, mode, Some(Arc::clone(&usage)), hosted)
            .await
            .map_err(|error| relay_unavailable(&chosen.server, &error))?;
        // A hosted provider's sticky username names the Session, so its
        // limits are its account's: the provider and the configured
        // username, which every Session of the account shares (ADR 0088).
        let account = if hosted {
            Account::Provider {
                name,
                username: configuration.username.as_deref(),
            }
        } else {
            Account::Proxy {
                server: &chosen.server,
                username: chosen.username.as_deref(),
            }
        };
        let limits = open_proxy_limits(settings, run, account).await?;
        let bypass = settings
            .get::<Option<&str>>(&PROXY_BYPASS)
            .map(str::to_owned);
        let bypass_rules = bypass::BypassRules::parse(bypass.as_deref());
        Ok(Self {
            limits,
            server: chosen.server.clone(),
            bypass,
            bypass_rules,
            username: chosen.username.clone(),
            password,
            relay: Some(relay),
            provided: Some(Provided {
                driver,
                chosen,
                account_username: configuration.username,
                usage,
                opened: run.identity.clock().now(),
                clock: run.identity.clock(),
                warned: Mutex::new(false),
            }),
            through_relay: Outcomes::default(),
            judged,
        })
    }

    /// Acquires a Session's proxy from a registered Proxy provider SDK handler
    /// via `proxy.acquire` (ADRs 0021, 0104 and 0129; issue 1354).
    async fn provided_by_sdk(
        settings: &Resolved,
        run: &RunPowers,
        opening: &Opening<'_>,
        name: &str,
        client: Client,
        clock: Clock,
    ) -> Result<Self, CallError> {
        let params = ProxyAcquireParams {
            session_id: opening.session.0.clone(),
            domain: None,
            replacing: None,
            handler: Some(name.to_owned()),
        };
        let deadline = Deadline::of_resolved(Some(settings), &TIMEOUT_PLUGIN);
        let unavailable = || {
            CallError::new(
                &PROXY_PROVIDER_UNAVAILABLE,
                format!("SDK proxy provider handler `{name}` is unavailable"),
                &ProxyProviderUnavailableDetails {
                    provider: name.to_owned(),
                    proxy: String::new(),
                    url: None,
                    failure: ProxyProviderFailure::Unrecognized,
                },
            )
        };
        let handler_failed = |reason: &str| {
            CallError::new(
                &PROXY_HANDLER_FAILED,
                format!("Proxy provider SDK handler `{name}` failed: {reason}"),
                &ProxyHandlerFailedDetails {
                    handler: name.to_owned(),
                    exception_type: None,
                    exception_message: Some(reason.to_owned()),
                    exception_stack: None,
                },
            )
        };
        let received = call_sdk_handler(
            &client,
            &clock,
            PROXY_ACQUIRE,
            &params,
            (Some((&deadline, WaitedFor::PLUGIN_ANSWER)), None),
            unavailable,
            (PROXY_HANDLER_FAILED.name, &[("handler", name)]),
        )
        .await
        .map_err(|failure| {
            PluginFailure::of(failure, || {
                handler_failed("handler returned an unrecognized failure")
            })
            .into_error()
        })?;
        let acquired: ProxyAcquireResult = received.read().map_err(|error| {
            tracing::warn!(provider = name, %error, "SDK proxy.acquire returned an invalid shape");
            handler_failed("invalid `proxy.acquire` answer shape")
        })?;
        let password = acquired.password.map(SecretString::from);
        if let Some(secret) = password.as_ref() {
            run.secrets
                .mask()
                .join(PROXY_PASSWORD.name, secret, Reach::Value);
            if let Some(user) = acquired.username.as_deref() {
                join_proxy_basic_mask(run.secrets.mask(), PROXY_PASSWORD.name, user, secret);
            }
        }
        let server = parse_sdk_proxy_server(name, &acquired.server, &handler_failed)?;
        let judged = EndpointPolicy::of(settings);
        let addresses =
            proxy_addresses(&server, judged, true, || lookup(&server, settings)).await?;
        let mode = relay_mode(
            settings,
            run,
            &PROXY_PROVIDER,
            &server,
            acquired.username.as_deref(),
            password.as_ref(),
        )
        .await?;
        let relay = Relay::open(run, addresses, mode, None, false)
            .await
            .map_err(|error| relay_unavailable(&server, &error))?;
        let account = Account::Proxy {
            server: &server,
            username: acquired.username.as_deref(),
        };
        let limits = open_proxy_limits(settings, run, account).await?;
        let bypass = settings
            .get::<Option<&str>>(&PROXY_BYPASS)
            .map(str::to_owned);
        let bypass_rules = bypass::BypassRules::parse(bypass.as_deref());
        Ok(Self {
            limits,
            server,
            bypass,
            bypass_rules,
            username: acquired.username,
            password,
            relay: Some(relay),
            provided: None,
            through_relay: Outcomes::default(),
            judged,
        })
    }

    /// Whether this proxy keeps a stable exit address across a refetch
    /// (ADR 0052): true for a fixed proxy (`proxy.server`), a `list` provider
    /// server, or a hosted provider within its sticky lifetime; false once a
    /// sticky lifetime has elapsed or when a hosted provider gives no sticky
    /// session.
    pub(crate) fn keeps_exit(&self) -> bool {
        let Some(provided) = &self.provided else {
            return true;
        };
        match provided.chosen.lifetime {
            Some(lifetime) => {
                provided
                    .clock
                    .now()
                    .saturating_duration_since(provided.opened)
                    <= lifetime
            }
            None => provided.driver.name() == "list",
        }
    }

    /// Returns the non-secret proxy binding metadata carried by a Saved
    /// identity (ADR 0035): server URL without credentials, plus provider,
    /// country and kind when chosen through a Proxy provider.
    pub(crate) fn binding(&self) -> goodfetch_protocol::session_export::SavedProxyBinding {
        match &self.provided {
            Some(provided) => goodfetch_protocol::session_export::SavedProxyBinding {
                server: Some(self.server.to_string()),
                provider: Some(provided.driver.name().to_owned()),
                country: provided
                    .chosen
                    .country
                    .as_ref()
                    .map(|code| code.as_str().to_owned()),
                kind: Some(provided.chosen.kind),
                sticky_session: provided.chosen.sticky_session.clone(),
            },
            None => goodfetch_protocol::session_export::SavedProxyBinding {
                server: Some(self.server.to_string()),
                provider: None,
                country: None,
                kind: None,
                sticky_session: None,
            },
        }
    }

    /// Hands its Run's report, through `warnings`, a warning, once, when the
    /// Session `session` outlived its provider's sticky lifetime, so its
    /// exit may have changed (`proxy_exit_may_change`).
    pub(crate) async fn warn_if_outlived(&self, warnings: &ReportWarnings, session: &SessionId) {
        let Some(provided) = &self.provided else {
            return;
        };
        let lived = provided
            .clock
            .now()
            .saturating_duration_since(provided.opened);
        let Some(warning) = provided.chosen.exit_warning(&session.0, lived) else {
            return;
        };
        if std::mem::replace(&mut *provided.warned.lock(), true) {
            return;
        }
        if let Err(error) = warnings.warn(warning).await {
            tracing::warn!(%error, "the warning that a Session's proxy exit may change was not kept");
        }
    }

    /// The exit country the Proxy provider declared for this Session's
    /// proxy, if any (ADR 0046).
    pub(crate) fn country(&self) -> Option<&str> {
        self.provided
            .as_ref()
            .and_then(|provided| provided.chosen.country.as_ref())
            .map(CountryCode::as_str)
    }

    /// A mandatory Permit for one navigation hop through the proxy, once its
    /// limits admit it.
    ///
    /// # Errors
    ///
    /// `run_state_unavailable` ("withheld unsent") when the proxy Politeness
    /// store failed to open or cannot grant a Permit, or `call_cancelled` /
    /// `limit_reached` if the Session or Run ended while waiting. A withheld
    /// hop never leaves over the proxy or falls back to a direct route.
    pub(crate) async fn permit(&self) -> Result<ProxyPermit, CallError> {
        match &self.limits {
            ProxyLimitState::Active(limits) => limits.take().await,
            ProxyLimitState::OpenFailed {
                error,
                ending,
                stopped,
            } => {
                if ending.is_cancelled() {
                    Err(stopped())
                } else {
                    Err(error.clone())
                }
            }
        }
    }

    /// The `proxyServer` the browser context takes: the relay's address, an
    /// HTTP proxy, when the Session has one, and Chromium's `socks5` for
    /// `socks5h`, whose SOCKS5 proxies resolve every name they are given.
    pub(crate) fn browser_server(&self) -> String {
        if let Some(relay) = &self.relay {
            return format!("http://{}", relay.address());
        }
        match self.server.scheme {
            ProxyScheme::Socks5h => ProxyServer {
                scheme: ProxyScheme::Socks5,
                ..self.server.clone()
            }
            .to_string(),
            ProxyScheme::Http | ProxyScheme::Https | ProxyScheme::Socks5 => self.server.to_string(),
        }
    }

    /// The `proxyBypassList` the browser context takes, as Playwright builds
    /// it from `proxy.bypass`: each of [`bypass::rules`], a leading dot made
    /// a wildcard, and loopback sent through the proxy too.
    pub(crate) fn browser_bypass(&self) -> String {
        let mut rules: Vec<String> = self
            .bypass
            .iter()
            .flat_map(|bypass| bypass::rules(bypass))
            .map(|rule| {
                if rule.starts_with('.') {
                    format!("*{rule}")
                } else {
                    rule.to_owned()
                }
            })
            .collect();
        if !rules.iter().any(|rule| rule == PROXIED_LOOPBACK) {
            rules.push(PROXIED_LOOPBACK.to_owned());
        }
        rules.join(";")
    }

    /// Whether the browser asks the engine for this proxy's credentials:
    /// the relay's, or an HTTP or HTTPS proxy's, whose 407 then reaches the
    /// engine.
    pub(crate) fn answers_authentication(&self) -> bool {
        self.relay.is_some() || !self.server.scheme.is_socks()
    }

    /// The credentials the engine answers the proxy's 407 with, if it has
    /// any: the relay's own when the Session has one, which gives the
    /// proxy's itself.
    pub(crate) fn credentials(&self) -> Option<(&str, Option<&SecretString>)> {
        if let Some(relay) = &self.relay {
            let (username, password) = relay.credentials();
            return Some((username, Some(password)));
        }
        self.username
            .as_deref()
            .map(|username| (username, self.password.as_ref()))
    }

    /// `proxy_unavailable` for a request to `url` that met `error`, the
    /// browser's network error or the proxy's own.
    pub(crate) fn unavailable(&self, url: &str, error: &str) -> CallError {
        unavailable(&self.server, Some(url), error)
    }

    /// Username safe to emit in `Debug` output and `proxy_auth_failed` error
    /// messages/details: hosted Proxy providers embed the sticky session token
    /// inside `self.username`, so report only the configured account username
    /// (or `None` when the provider uses no account username, such as `apify`).
    fn reported_username(&self) -> Option<&str> {
        match &self.provided {
            Some(provided) if provided.driver.is_hosted() => provided.account_username.as_deref(),
            _ => self.username.as_deref(),
        }
    }

    /// `proxy_auth_failed` for a request to `url` the proxy answered with
    /// a 407: its fix names the keys the Session's credentials come from, a
    /// Proxy provider's own beside `proxy.provider`, where `proxy.username`
    /// and `proxy.password` are refused (the deep review's 599-6).
    pub(crate) fn auth_failed(&self, url: &str) -> CallError {
        let reported_username = self.reported_username();
        let given = match (&self.username, reported_username) {
            (_, Some(username)) => format!("refused the credentials of `{username}`"),
            (Some(_), None) => "refused the provider account credentials".to_owned(),
            (None, None) => "asked for credentials the Session does not have".to_owned(),
        };
        let fix = match &self.provided {
            Some(provided) if provided.driver.supports_zones() => format!(
                "set `proxy.providers.{0}.username` and `proxy.providers.{0}.password`, and `proxy.providers.{0}.zones` for a zone its customer named otherwise than its proxy kind",
                provided.driver.name()
            ),
            Some(provided) => format!(
                "set `proxy.providers.{0}.username` and `proxy.providers.{0}.password`",
                provided.driver.name()
            ),
            None => "set `proxy.username` and `proxy.password`".to_owned(),
        };
        CallError::new(
            &PROXY_AUTH_FAILED,
            format!("the proxy {} {given}: {fix}", self.server),
            &ProxyAuthFailedDetails {
                proxy: self.server.to_string(),
                url: url.to_owned(),
                username: reported_username.map(str::to_owned),
            },
        )
    }

    /// The Error code a request to `url` that failed with the browser's
    /// network error `error` raises, when it is the proxy's own failure:
    /// `proxy_auth_failed` when the proxy refused the relay's credentials,
    /// `proxy_unavailable` otherwise.
    pub(crate) fn failure(&self, url: &str, error: &NetError) -> Option<CallError> {
        if let Some(refusal) = self
            .provided
            .as_ref()
            .and_then(|provided| provided.usage.refusal())
        {
            return Some(refusal.clone());
        }
        if party(Answer::Failure { error }) != Party::Proxy {
            return None;
        }
        if let Some(failure) = self.provider_failure(url) {
            return Some(match failure {
                TranslatedFailure::Unavailable(error) => error,
                TranslatedFailure::BadCredentials => self.auth_failed(url),
            });
        }
        Some(if self.refused_credentials(url) {
            self.auth_failed(url)
        } else {
            self.unavailable(url, error.name())
        })
    }

    /// The hosted provider's failure in its proxy's answer to the latest
    /// `CONNECT` for `url` it refused, as its adapter reads it (ADR 0127).
    fn provider_failure(&self, url: &str) -> Option<TranslatedFailure> {
        let driver = &self.provided.as_ref()?.driver;
        let answer = self.relay.as_ref()?.latest_refusal(url)?;
        driver.translate_failure(&answer, &self.server, Some(url))
    }

    /// Whether a request to `url` goes around the proxy, as its
    /// `proxy.bypass` says.
    pub(crate) fn bypasses(&self, url: &str) -> bool {
        self.bypass_rules.matches(url)
    }

    /// Whether `header_value` is this Session's internal loopback proxy
    /// relay's own `Proxy-Authorization` credential.
    pub(crate) fn is_own_relay_proxy_authorization(&self, header_value: &str) -> bool {
        self.relay
            .as_ref()
            .is_some_and(|relay| relay.is_own_proxy_authorization(header_value))
    }

    /// Whether a request to `url` is forwarded directly by an HTTP or HTTPS
    /// proxy (an `http:` URL not sent around it by `proxy.bypass` and not
    /// sent through a SOCKS proxy): the only case where the proxy itself
    /// can write a `Proxy-Status` member on a response that reaches callers.
    pub(crate) fn forwarded(&self, url: &str) -> bool {
        !self.server.scheme.is_socks() && self.proxied_http(url)
    }

    fn proxied_http(&self, url: &str) -> bool {
        url::Url::parse(url).is_ok_and(|parsed| {
            parsed.scheme() == "http" && !self.bypass_rules.matches_url(&parsed)
        })
    }

    /// A response to `url` through the proxy, carrying the `Proxy-Status`
    /// field `proxy_status`: one the proxy forwarded itself only for an
    /// `http:` URL sent to an HTTP or HTTPS proxy and not around it, the
    /// one case where the proxy's own member can be in the field; and,
    /// through a SOCKS5 proxy, one the Session's own relay answered for a
    /// proxy it could not use, which the relay recorded for `url`'s
    /// connection, so a site's own `Proxy-Status` naming the relay is still
    /// the site's, whatever another connection met.
    pub(crate) fn response<'a>(&self, url: &str, proxy_status: Option<&'a str>) -> Answer<'a> {
        let socks = self.server.scheme.is_socks();
        let relays = socks
            && proxy_status.is_some_and(party::relays)
            && (self.relay.as_ref().is_some_and(|relay| relay.answered(url))
                || self.through_relay.answered(url));
        Answer::Response {
            proxy_status,
            forwarded: self.proxied_http(url) && (!socks || relays),
        }
    }

    pub(crate) fn page_response<'a>(&self, response: &'a PageResponse) -> Answer<'a> {
        self.response(
            &response.url,
            response.headers.get(PROXY_STATUS).map(String::as_str),
        )
    }

    /// The final URL determines who answered after redirects. A proxy
    /// failure still belongs to the navigation's original URL.
    pub(crate) fn page_error(&self, url: &str, response: &PageResponse) -> Option<CallError> {
        self.answered(url, self.page_response(response))
    }

    fn answered(&self, url: &str, answer: Answer<'_>) -> Option<CallError> {
        let error = answer.response_error()?;
        if self.server.scheme.is_socks() && self.refused_credentials(url) {
            return Some(self.auth_failed(url));
        }
        Some(self.unavailable(url, &error))
    }

    /// Whether `answer` to a request to `url`, with `status` for a
    /// response, is the proxy refusing a request its plan does not admit,
    /// which lowers its learned ceiling: never a failure whose connection
    /// reached no proxy, which is a proxy that is down.
    pub(crate) fn refusal(&self, url: &str, answer: Answer<'_>, status: Option<u16>) -> bool {
        let down = matches!(answer, Answer::Failure { .. })
            && (self
                .relay
                .as_ref()
                .is_some_and(|relay| relay.unreachable(url))
                || self.through_relay.unreachable(url));
        !down && refusal(answer, status)
    }

    /// Whether the proxy refused the Session's credentials on the latest
    /// connection for `url` a relay opened.
    pub(crate) fn refused_credentials(&self, url: &str) -> bool {
        self.relay
            .as_ref()
            .is_some_and(|relay| relay.refused_credentials(url))
            || self.through_relay.refused(url)
    }

    /// How the Session's egress relay chains through the proxy, telling it
    /// what each connection met: inside TLS for an `https://` proxy (issue
    /// 1609), plain for the others and for the loopback relay that
    /// authenticates to the proxy.
    pub(crate) fn chain(self: &Arc<Self>) -> Chain {
        let authorization = || {
            self.credentials().map(|(username, password)| {
                let password = password.map_or("", |password| password.expose_secret());
                format!(
                    "Basic {}",
                    BASE64.encode(format!("{username}:{password}").as_bytes())
                )
            })
        };
        if let Some(relay) = &self.relay {
            let address = relay.address();
            let upstream = Upstream::Http {
                authorization: authorization(),
            };
            return self.chained(upstream, (address.ip().to_string(), address.port()), false);
        }
        let upstream = match self.server.scheme {
            ProxyScheme::Http | ProxyScheme::Https => Upstream::Http {
                authorization: authorization(),
            },
            ProxyScheme::Socks5 | ProxyScheme::Socks5h => Upstream::Socks5,
        };
        self.chained(
            upstream,
            (self.server.host.clone(), self.server.port),
            self.server.scheme == ProxyScheme::Https,
        )
    }

    /// The chain through `address` speaking `upstream`, inside TLS when
    /// `tls`, its bypass and what its connections met this proxy's.
    fn chained(self: &Arc<Self>, upstream: Upstream, address: (String, u16), tls: bool) -> Chain {
        let (bypassing, meeting) = (Arc::clone(self), Arc::clone(self));
        Chain {
            upstream,
            address,
            tls,
            bypasses: Box::new(move |url| bypassing.bypasses(url)),
            met: Box::new(move |authority, met| meeting.met_through_relay(authority, met)),
            // The loopback relay's own address is no proxy's: the
            // Session's open judged the proxy behind it.
            judged: self.relay.is_none().then_some(self.judged),
        }
    }

    /// Learns what the Session's egress relay met on a connection for
    /// `authority` to the proxy.
    pub(crate) fn met_through_relay(&self, authority: &str, met: Met) {
        self.through_relay.record(authority, met);
    }
}

/// The addresses of `server`'s host: an IP address as it is, a name from
/// the Run's `network.resolve` mapping first, then the system's resolver, as
/// the engine's own requests resolve theirs ([`http_client::lookup`], whose
/// lookup runs off the async workers), so no Session's open reads the
/// system's resolver configuration; none when it has none.
async fn lookup(server: &ProxyServer, settings: &Resolved) -> Option<Vec<SocketAddr>> {
    http_client::lookup(&server.host, server.port, &HostMapping::of(settings))
        .await
        .ok()
}

/// Looks `server`'s host up once, with `lookup`, and judges that answer
/// under `judged` before the Session opens (ADR 0017): the addresses judged,
/// which the loopback relay of a `relayed` proxy dials alone, so an answer
/// that changes after the judgment reaches nothing. A browser that reaches
/// the proxy itself meets no other check of the proxy's address. A host
/// with no address is left to the connection, which fails as the proxy's,
/// unless `egress.no_private_endpoints` holds the proxy to addresses it
/// judged or the relay needs one to dial.
///
/// # Errors
///
/// `egress_refused` naming the proxy, its address and
/// `egress.no_private_endpoints`; `proxy_unavailable` when the host has no
/// address and the switch is on or the proxy is `relayed`.
async fn proxy_addresses<L, F>(
    server: &ProxyServer,
    judged: EndpointPolicy,
    relayed: bool,
    lookup: L,
) -> Result<Vec<SocketAddr>, CallError>
where
    L: FnOnce() -> F,
    F: Future<Output = Option<Vec<SocketAddr>>>,
{
    let Some(addresses) = lookup().await.filter(|addresses| !addresses.is_empty()) else {
        if relayed || judged.no_private_endpoints() {
            return Err(unavailable(server, None, "the proxy's host has no address"));
        }
        return Ok(Vec::new());
    };
    let named = server.to_string();
    Gate::Endpoint(judged)
        .judge_host(&server.host, &named)
        .and_then(|judged| judged.addresses(&addresses))
        .map_err(|refused| refused.error())?;
    Ok(addresses)
}

fn relay_unavailable(server: &ProxyServer, error: &std::io::Error) -> CallError {
    CallError::new(
        &PROXY_RELAY_UNAVAILABLE,
        format!("the loopback relay to the proxy {server} could not open: {error}"),
        &ProxyRelayUnavailableDetails {
            proxy: server.to_string(),
            error: error.to_string(),
        },
    )
}

/// Joins the Base64 token and `Basic <token>` header value for a proxy's
/// `Proxy-Authorization` header into `mask` under `setting_key` so headers the
/// engine builds from `proxy.password` read as `%proxy.password%` (issue #1044).
fn join_proxy_basic_mask(
    mask: &goodfetch_engine::mask::Mask,
    setting_key: &str,
    username: &str,
    password: &SecretString,
) {
    let pair = secrecy::zeroize::Zeroizing::new(format!("{username}:{}", password.expose_secret()));
    let encoded = secrecy::zeroize::Zeroizing::new(BASE64.encode(pair.as_bytes()));
    let token = SecretString::from(encoded.as_str().to_owned());
    let header_value = SecretString::from(format!("Basic {}", encoded.as_str()));
    mask.join(setting_key, &token, Reach::Value);
    mask.join(setting_key, &header_value, Reach::Value);
}

fn unavailable(server: &ProxyServer, url: Option<&str>, error: &str) -> CallError {
    CallError::new(
        &PROXY_UNAVAILABLE,
        format!("the proxy {server} is unavailable: {error}"),
        &ProxyUnavailableDetails {
            proxy: server.to_string(),
            url: url.map(str::to_owned),
            error: Some(error.to_owned()),
        },
    )
}

#[cfg(test)]
mod tests;
