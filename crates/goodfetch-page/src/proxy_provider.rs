//! The Proxy-provider driver (spec #599; ADRs 0021, 0041, 0101 and 0129):
//! what every Proxy provider shares, written once. [`ProxyDriver`] owns the
//! validation of `proxy.kind` and `proxy.country` against what the provider
//! offers, the sticky lifetime (the provider's longest unless
//! `proxy.sticky_lifetime` asks for less), one proxy per Session for its
//! life, the `proxy_exit_may_change` warning, and the bytes per proxy kind
//! and their price that a Session's proxy charges ahead ([`ProxyUsage`],
//! [`Ahead`], [`priced`]).
//! A provider fills only the two primitives of [`ProxyProvider`],
//! `username` and `format_lifetime`, beside the [`Offer`] it describes
//! itself with. [`list`] is the provider of the user's own servers;
//! [`bright_data`], [`oxylabs`] and [`apify`] are the built-in adapters of
//! those providers, each with its translation point (ADR 0127) reading the
//! provider's failures into a [`failure::ProviderFailure`].

mod apify;
mod bright_data;
mod failure;
mod list;
mod oxylabs;

pub(crate) use failure::ProviderAnswer;

use failure::ProviderFailure;

use std::time::Duration;

use std::sync::{Arc, OnceLock};

use data_encoding::HEXLOWER;
use goodfetch_protocol::page::proxy::ProxyProviderConfiguration;
use sha2::{Digest as _, Sha256};

use goodfetch_engine::CallError;
use goodfetch_engine::ledger::RunCharging;
use goodfetch_engine::ledger::{Allowance, ChargeError, Refusal as LedgerRefusal};
use goodfetch_engine::run::{limit_not_understood, limit_reached};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_protocol::catalog::PriceValue;
use goodfetch_protocol::page::proxy::{CountryCode, ProxyKind, ProxyServer};
use goodfetch_protocol::run::RunWarning;
use goodfetch_protocol::run::warning::PROXY_EXIT_MAY_CHANGE;
use goodfetch_protocol::usage::PROXY_BYTES;
use tokio::sync::oneshot;

use crate::sync::Mutex;

/// A GB, the unit a metered proxy is priced in.
const GB: u128 = 1_000_000_000;

/// One proxy a provider offers: the kinds and countries it serves.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Endpoint {
    /// The proxy.
    server: ProxyServer,
    /// The proxy kinds it serves, the first its default.
    kinds: Vec<ProxyKind>,
    /// The countries its exits are in; none when it serves any.
    countries: Option<Vec<CountryCode>>,
    /// The longest a Session's exit through it stays the same; none when
    /// it never changes, as a `list` server's.
    longest_lifetime: Option<Duration>,
}

impl Endpoint {
    /// Whether this endpoint serves `country` (always true when no country
    /// was requested, or when the endpoint serves any country).
    fn matches_country(&self, country: Option<&CountryCode>) -> bool {
        match country {
            None => true,
            Some(country) => self
                .countries
                .as_ref()
                .is_none_or(|countries| countries.contains(country)),
        }
    }
}

/// What a provider offers.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Offer {
    /// Its proxies, the first's first kind the provider's default.
    endpoints: Vec<Endpoint>,
}

/// Maximum byte length of a hosted provider's sticky session token.
const MAX_STICKY_SESSION_LEN: usize = 50;

/// Whether `token` satisfies every hosted Proxy provider's sticky session
/// syntax (non-empty ASCII alphanumeric, at most 50 bytes) so interpolating
/// it into Bright Data (`-`), Oxylabs (`-`), Apify (`,`), or HTTP Basic Auth
/// (`:`) usernames can never inject provider directives or split credentials.
pub(crate) fn is_valid_sticky_session(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_STICKY_SESSION_LEN
        && token.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The name a provider's sticky session takes for the Session `session`:
/// the first 16 hex digits of its SHA-256, which every provider's session
/// syntax takes (letters and digits, no `-`, at most 50 characters) and
/// which names no Run to the provider.
fn sticky_session(session: &str) -> String {
    let digest = Sha256::digest(session.as_bytes());
    HEXLOWER.encode(&digest[..8])
}

/// The endpoints of a hosted provider: its one proxy, `configuration`'s
/// `endpoint` or else `public`, serving each of `kinds` with its longest
/// sticky lifetime, in any country.
fn hosted(
    configuration: &ProxyProviderConfiguration,
    public: &str,
    kinds: &[(ProxyKind, Duration)],
) -> Offer {
    let server = configuration.endpoint.clone().unwrap_or_else(|| {
        ProxyServer::parse(public).expect("invariant: a provider's public proxy is a proxy URL")
    });
    Offer {
        endpoints: kinds
            .iter()
            .map(|(kind, longest)| Endpoint {
                server: server.clone(),
                kinds: vec![*kind],
                countries: None,
                longest_lifetime: Some(*longest),
            })
            .collect(),
    }
}

/// The account `configuration` names, which `name`'s sticky username
/// builds on.
///
/// # Errors
///
/// What is missing, for `setting_invalid`.
fn account(
    configuration: &ProxyProviderConfiguration,
    name: &str,
    what: &str,
) -> Result<String, String> {
    configuration.username.clone().ok_or_else(|| {
        format!(
            "the Proxy provider `{name}` builds its sticky username on the account: set `proxy.providers.{name}.username` to {what}, and `.password` to the Secret reference of its password"
        )
    })
}

/// What a provider's sticky username names for one Session.
#[derive(Clone, Debug)]
struct Sticky<'a> {
    /// The Session's ID, which names its sticky session.
    session: &'a str,
    /// An explicit sticky session token reused from a Saved identity, or `None`
    /// to derive one from `session`.
    reused_token: Option<&'a str>,
    /// Its proxy kind.
    kind: ProxyKind,
    /// Its exit's country, if one was asked for.
    country: Option<&'a CountryCode>,
    /// Its sticky lifetime in the provider's spelling, if the exit can
    /// change.
    lifetime: Option<String>,
}

impl Sticky<'_> {
    /// The sticky session token for hosted provider usernames: the validated
    /// reused token when set, else [`sticky_session`] derived from
    /// `self.session`.
    fn token(&self) -> String {
        self.reused_token
            .filter(|token| is_valid_sticky_session(token))
            .map_or_else(|| sticky_session(self.session), str::to_owned)
    }
}

/// A Proxy provider's two primitives (ADR 0129), beside its offer.
trait ProxyProvider: Send + Sync {
    /// What it offers.
    fn offer(&self) -> &Offer;

    /// The username a Session gives the proxy for `sticky`; none for none.
    fn username(&self, sticky: &Sticky<'_>) -> Option<String>;

    /// `lifetime` in the provider's spelling.
    fn format_lifetime(&self, lifetime: Duration) -> String;
}

/// What a Session asks of its provider, from its settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Wanted {
    /// `proxy.kind`.
    pub(crate) kind: Option<ProxyKind>,
    /// `proxy.country`.
    pub(crate) country: Option<CountryCode>,
    /// `proxy.sticky_lifetime`.
    pub(crate) sticky_lifetime: Option<Duration>,
    /// An explicit sticky session token reused from a Saved identity.
    pub(crate) sticky_session: Option<String>,
}

/// The one proxy a Session got, for its life.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Chosen {
    /// The proxy.
    pub(crate) server: ProxyServer,
    /// Its proxy kind.
    pub(crate) kind: ProxyKind,
    /// The country asked for.
    pub(crate) country: Option<CountryCode>,
    /// The username the Session gives it.
    pub(crate) username: Option<String>,
    /// How long its exit stays the same; none when it never changes.
    pub(crate) lifetime: Option<Duration>,
    /// The sticky session token used for hosted providers; none for `list`.
    pub(crate) sticky_session: Option<String>,
}

/// Why a Session gets no proxy from its provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// `proxy.kind` names a kind the provider does not offer.
    KindNotOffered {
        provider: String,
        asked: ProxyKind,
        offered: Vec<ProxyKind>,
    },
    /// `proxy.country` names a country the provider does not offer for
    /// the kind.
    CountryNotOffered {
        provider: String,
        asked: CountryCode,
        kind: ProxyKind,
        offered: Vec<CountryCode>,
    },
    /// The provider offers no proxy at all.
    Empty { provider: String },
    /// A currency Limit on `proxy_bytes` holds the Run, and the provider
    /// has no price in its currency.
    Unpriced { provider: String, currency: String },
    /// A reused sticky session token violates the hosted provider syntax
    /// (non-empty ASCII alphanumeric, at most 50 bytes).
    InvalidStickySession { provider: String },
}

/// A hosted provider adapter's translation point (ADR 0127): its reading of
/// its provider's own failed answer.
type Translation = fn(&ProviderAnswer) -> ProviderFailure;

/// Why a built-in Proxy provider's driver could not open from its
/// configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OpenError {
    /// `proxy.provider` names no built-in provider.
    UnknownProvider,
    /// `proxy.providers.<name>.zones` was set on a provider other than
    /// `bright_data`.
    ZonesNotSupported,
    /// `proxy.providers.<name>.sticky_ip_lock` was enabled on a provider other
    /// than `oxylabs`.
    StickyIpLockNotSupported,
    /// A hosted adapter's account configuration is missing or invalid.
    Account(String),
}

/// What a hosted provider's translation of a failed answer produces for a
/// Session: either `proxy_provider_unavailable` or `proxy_auth_failed`.
pub(crate) enum TranslatedFailure {
    /// `proxy_provider_unavailable` with provider details.
    Unavailable(CallError),
    /// The provider refused the account's credentials (`proxy_auth_failed`).
    BadCredentials,
}

/// The driver of one Proxy provider, whichever source fills its
/// primitives: the trait object and hostedness stay inside it (STYLE.md;
/// the deep review's 599-11).
pub(crate) struct ProxyDriver {
    name: String,
    provider: Box<dyn ProxyProvider>,
    translation: Option<Translation>,
}

impl ProxyDriver {
    /// The driver of `provider`, named `name`, with its failure translation
    /// when hosted.
    fn new(
        name: &str,
        provider: impl ProxyProvider + 'static,
        translation: Option<Translation>,
    ) -> Self {
        Self {
            name: name.to_owned(),
            provider: Box::new(provider),
            translation,
        }
    }

    /// Opens the built-in Proxy provider named `name` with `configuration`.
    ///
    /// # Errors
    ///
    /// [`OpenError`] when `name` names no built-in provider, `zones` is set
    /// beside a provider other than `bright_data`, `sticky_ip_lock` is enabled
    /// beside a provider other than `oxylabs`, or a hosted adapter's account
    /// configuration is missing.
    pub(crate) fn open(
        name: &str,
        configuration: &ProxyProviderConfiguration,
    ) -> Result<Self, OpenError> {
        if name != bright_data::NAME && !configuration.zones.is_empty() {
            return Err(OpenError::ZonesNotSupported);
        }
        if name != oxylabs::NAME && configuration.sticky_ip_lock {
            return Err(OpenError::StickyIpLockNotSupported);
        }
        Ok(match name {
            list::NAME => Self::new(name, list::List::new(configuration), None),
            bright_data::NAME => Self::new(
                name,
                bright_data::BrightData::new(configuration).map_err(OpenError::Account)?,
                Some(bright_data::failure),
            ),
            oxylabs::NAME => Self::new(
                name,
                oxylabs::Oxylabs::new(configuration).map_err(OpenError::Account)?,
                Some(oxylabs::failure),
            ),
            apify::NAME => Self::new(name, apify::Apify::new(configuration), Some(apify::failure)),
            _ => return Err(OpenError::UnknownProvider),
        })
    }

    /// Whether this driver backs a hosted provider (as opposed to `list`).
    pub(crate) fn is_hosted(&self) -> bool {
        self.translation.is_some()
    }

    /// Whether this provider takes per-kind `zones` in its configuration.
    pub(crate) fn supports_zones(&self) -> bool {
        self.name == bright_data::NAME
    }

    /// Translates `answer`, a hosted provider's own refusal of a request
    /// through `proxy` to `url`, into its Session error; `None` for `list`.
    pub(crate) fn translate_failure(
        &self,
        answer: &ProviderAnswer,
        proxy: &ProxyServer,
        url: Option<&str>,
    ) -> Option<TranslatedFailure> {
        let translation = self.translation?;
        let failure = translation(answer);
        Some(match failure.unavailable(&self.name, proxy, url) {
            Some(error) => TranslatedFailure::Unavailable(error),
            None => TranslatedFailure::BadCredentials,
        })
    }

    /// The distinct proxy kinds this provider offers matching `country` (when
    /// set), cheapest first, with whether each kind has more than one matching
    /// exit (and can therefore rotate within the provider when no costlier
    /// kind is left; ADR 0021).
    pub(crate) fn offered_kinds(&self, country: Option<&CountryCode>) -> Vec<(ProxyKind, bool)> {
        let hosted = self.is_hosted();
        let endpoints = &self.provider.offer().endpoints;
        ProxyKind::ALL
            .into_iter()
            .filter_map(|kind| {
                let count = endpoints
                    .iter()
                    .filter(|endpoint| {
                        endpoint.kinds.contains(&kind) && endpoint.matches_country(country)
                    })
                    .count();
                (count > 0).then_some((kind, hosted || count > 1))
            })
            .collect()
    }

    /// The proxy of the Session `session`, the `ordinal`-th of its Run, as
    /// `wanted` asks.
    ///
    /// # Errors
    ///
    /// A [`Refusal`] when the provider does not offer what is asked.
    pub(crate) fn choose(
        &self,
        wanted: &Wanted,
        session: &str,
        ordinal: u64,
    ) -> Result<Chosen, Refusal> {
        let offer = self.provider.offer();
        let provider = || self.name.clone();
        if let Some(token) = wanted.sticky_session.as_deref()
            && !is_valid_sticky_session(token)
        {
            return Err(Refusal::InvalidStickySession {
                provider: provider(),
            });
        }
        let Some(default) = offer
            .endpoints
            .first()
            .and_then(|endpoint| endpoint.kinds.first())
        else {
            return Err(Refusal::Empty {
                provider: provider(),
            });
        };
        let kind = wanted.kind.unwrap_or(*default);
        let of_kind: Vec<&Endpoint> = offer
            .endpoints
            .iter()
            .filter(|endpoint| endpoint.kinds.contains(&kind))
            .collect();
        if of_kind.is_empty() {
            let mut offered: Vec<ProxyKind> = offer
                .endpoints
                .iter()
                .flat_map(|endpoint| endpoint.kinds.iter().copied())
                .collect();
            offered.sort_unstable();
            offered.dedup();
            return Err(Refusal::KindNotOffered {
                provider: provider(),
                asked: kind,
                offered,
            });
        }
        let serving: Vec<&Endpoint> = of_kind
            .iter()
            .copied()
            .filter(|endpoint| endpoint.matches_country(wanted.country.as_ref()))
            .collect();
        let Some(count) = u64::try_from(serving.len()).ok().filter(|count| *count > 0) else {
            let mut offered: Vec<CountryCode> = of_kind
                .iter()
                .flat_map(|endpoint| endpoint.countries.iter().flatten().cloned())
                .collect();
            offered.sort_unstable();
            offered.dedup();
            return Err(Refusal::CountryNotOffered {
                provider: provider(),
                asked: wanted
                    .country
                    .clone()
                    .expect("invariant: only a country leaves no proxy of the kind"),
                kind,
                offered,
            });
        };
        let turn = usize::try_from(ordinal.saturating_sub(1) % count)
            .expect("invariant: a turn is below the endpoints' count");
        let endpoint = serving[turn];
        let lifetime = endpoint.longest_lifetime.map(|longest| {
            wanted
                .sticky_lifetime
                .map_or(longest, |asked| asked.min(longest))
        });
        let resolved_sticky = self.is_hosted().then(|| {
            wanted
                .sticky_session
                .clone()
                .unwrap_or_else(|| sticky_session(session))
        });
        let username = self.provider.username(&Sticky {
            session,
            reused_token: resolved_sticky.as_deref(),
            kind,
            country: wanted.country.as_ref(),
            lifetime: lifetime.map(|lifetime| self.provider.format_lifetime(lifetime)),
        });
        let country = wanted
            .country
            .clone()
            .or_else(|| match endpoint.countries.as_deref() {
                Some([only]) => Some(only.clone()),
                _ => None,
            });
        Ok(Chosen {
            server: endpoint.server.clone(),
            kind,
            country,
            username,
            lifetime,
            sticky_session: resolved_sticky,
        })
    }

    /// The provider's name.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
}

impl Chosen {
    /// The `proxy_exit_may_change` warning of the Session `session`, which
    /// has lived `lived`, if it outlived its sticky lifetime.
    pub(crate) fn exit_warning(&self, session: &str, lived: Duration) -> Option<RunWarning> {
        let lifetime = self.lifetime.filter(|lifetime| lived > *lifetime)?;
        Some(RunWarning {
            code: PROXY_EXIT_MAY_CHANGE.to_owned(),
            message: format!(
                "The Session outlived its proxy's sticky lifetime of {} s: its exit, the address a site sees, may have changed under the same cookies; open a new Session, or set a longer `proxy.sticky_lifetime` if the provider allows one.",
                lifetime.as_secs()
            ),
            sessions: vec![session.to_owned()],
            folder: None,
            path: None,
            details: None,
        })
    }
}

/// The price a Session of `provider`, priced at `price`, charges, when the
/// Run is held by currency Limits on `proxy_bytes` in `currencies`.
///
/// # Errors
///
/// [`Refusal::Unpriced`] when one of them is in a currency the price is
/// not in.
pub(crate) fn priced(
    provider: &str,
    currencies: &[&str],
    price: Option<&PriceValue>,
) -> Result<Option<PriceValue>, Refusal> {
    match currencies
        .iter()
        .find(|currency| price.is_none_or(|price| price.currency != **currency))
    {
        Some(currency) => Err(Refusal::Unpriced {
            provider: provider.to_owned(),
            currency: (*currency).to_owned(),
        }),
        None => Ok(price.cloned()),
    }
}

/// The first allowance one direction of a connection reserves: no more than
/// one relayed chunk asked, so a connection that carries little holds back
/// little of a Limit.
const FIRST_ALLOWANCE: u64 = 16 * 1024;

/// The largest allowance one direction of a connection reserves, which
/// each allowance doubles towards, so a transfer pays one ledger and run
/// state write per MiB at most (the deep review's 599-12).
const LARGEST_ALLOWANCE: u64 = 1024 * 1024;

/// The most `bytes` can cost at `millionths` a GB, rounded up: an
/// allowance's worst case.
fn worst(bytes: u64, millionths: u64) -> u64 {
    let worst = (u128::from(bytes) * u128::from(millionths)).div_ceil(GB);
    u64::try_from(worst).unwrap_or(u64::MAX)
}

/// What a Session's proxy carried, and the price charged for it: so the
/// price charged in all is that of every byte so far, rounded up once per
/// Session, never once per allowance.
#[derive(Debug, Default)]
struct Tally {
    bytes: u128,
    charged: u64,
}

impl Tally {
    /// Adds `bytes` the proxy carried, priced at `millionths` a GB: what
    /// they owe, in millionths of the price's currency.
    fn add(&mut self, bytes: u64, millionths: u64) -> u64 {
        self.bytes += u128::from(bytes);
        let due = (self.bytes * u128::from(millionths)).div_ceil(GB);
        let due = u64::try_from(due).unwrap_or(u64::MAX);
        let owed = due.saturating_sub(self.charged);
        self.charged = due;
        owed
    }
}

/// What a Session's provider proxy charges its Run (ADRs 0021, 0041 and
/// 0101): every byte on its connections, as `proxy_bytes` under its proxy
/// kind, and their price, reserved as paid, in its currency. Each
/// direction of each connection reserves an allowance before its bytes
/// pass ([`Ahead`]), settled at what passed.
pub(crate) struct ProxyUsage {
    /// Its Run's identity, starting its reserves and settles on its
    /// Session's owner, whose stop waits for them (ADR 0146).
    run: RunIdentity,
    /// What its bytes are charged to.
    charging: RunCharging,
    kind: ProxyKind,
    price: Option<PriceValue>,
    tally: Mutex<Tally>,
    /// The Limit's refusal that stopped the proxy, which the Session's
    /// failed calls raise in place of the browser's network error.
    refusal: OnceLock<CallError>,
}

impl ProxyUsage {
    /// The usage of a Session of `run`'s Run, charged to `charging`, whose
    /// proxy is of `kind`, priced at `price` per GB.
    pub(crate) fn new(
        run: RunIdentity,
        charging: RunCharging,
        kind: ProxyKind,
        price: Option<PriceValue>,
    ) -> Self {
        Self {
            run,
            charging,
            kind,
            price,
            tally: Mutex::new(Tally::default()),
            refusal: OnceLock::new(),
        }
    }

    /// The Limit's refusal that stopped the proxy, once one did.
    pub(crate) fn refusal(&self) -> Option<&CallError> {
        self.refusal.get()
    }

    /// What one direction of one connection reserves ahead of its bytes.
    pub(crate) fn ahead(self: &Arc<Self>) -> Ahead {
        Ahead {
            usage: Arc::clone(self),
            held: None,
            left: 0,
            used: 0,
            next: FIRST_ALLOWANCE,
        }
    }

    /// Keeps `error`'s refusal, a Limit's, for the Session's failed calls.
    fn refused(&self, error: &ChargeError) {
        let refusal = match error {
            ChargeError::Refused(LedgerRefusal::Reached(reached)) => limit_reached(reached),
            ChargeError::Refused(LedgerRefusal::NotUnderstood(limit)) => {
                limit_not_understood(limit.as_ref().clone())
            }
            _ => return,
        };
        let _ = self.refusal.set(refusal);
    }

    /// Reserves `wanted` bytes ahead, or else as many down to `least` as
    /// the Limits allow, on a task of its Session's owner, which runs to
    /// its end even when the caller stops waiting, as a relayed connection
    /// does when its Session's proxy closes, its Session ends or its Run
    /// does: an allowance no one took is given back in full ([`Granted`]),
    /// whether the caller stopped before the task granted it or after,
    /// while it waited in the answer. None when a Limit refused it, or once
    /// the Run ended: no byte may pass then.
    async fn reserve(self: &Arc<Self>, wanted: u64, least: u64) -> Option<Allowance> {
        let (answer, answered) = oneshot::channel();
        let usage = Arc::clone(self);
        self.run.spawn(async move {
            let granted = usage
                .reserved(wanted, least)
                .await
                .map(|allowance| Granted {
                    usage: Arc::clone(&usage),
                    allowance: Some(allowance),
                });
            // A grant whose caller is gone is dropped here, and one the
            // caller drops unread with its answer is dropped there: either
            // way it is given back.
            let _ = answer.send(granted);
        });
        answered.await.ok().flatten().map(Granted::take)
    }

    /// Reserves `wanted` bytes ahead, or else as many down to `least` as
    /// the Limits allow, with their price at its worst. Dropping the future
    /// may leave the allowance charged in full
    /// ([`RunCharging::reserve_part`]'s cancel safety), so only
    /// [`ProxyUsage::reserve`]'s task awaits it.
    async fn reserved(&self, wanted: u64, least: u64) -> Option<Allowance> {
        let currency = self.price.as_ref().map(|price| price.currency.as_str());
        let millionths = self.price.as_ref().map_or(0, |price| price.millionths);
        match self
            .charging
            .reserve_part(
                PROXY_BYTES,
                self.kind.as_str(),
                currency,
                move |bytes| worst(bytes, millionths),
                wanted,
                least,
            )
            .await
        {
            Ok(allowance) => allowance,
            Err(error) => {
                tracing::debug!(%error, "a Session's proxy bytes were refused");
                self.refused(&error);
                None
            }
        }
    }

    /// Settles `allowance` at `used` bytes on a task of its Session's owner,
    /// to its end even when the connection is gone: the provider bills
    /// every byte it carried, and the Run's end stops each Session's owner,
    /// which waits for its tasks, before it writes its report.
    fn settle_to_the_end(self: &Arc<Self>, allowance: Allowance, used: u64) {
        let usage = Arc::clone(self);
        self.run
            .spawn(async move { usage.settled(allowance, used).await });
    }

    /// Settles `allowance` at `used` bytes and what they owe of the
    /// Session's price.
    async fn settled(&self, allowance: Allowance, used: u64) {
        let cost = match &self.price {
            Some(price) => self.tally.lock().add(used, price.millionths),
            None => 0,
        };
        if let Err(error) = self.charging.settle_part(allowance, used, cost).await {
            tracing::warn!(%error, "what a Session's proxy carried of an allowance was not settled: the allowance stays charged in full");
        }
    }
}

/// An allowance a reserve's task granted, on its way to the direction that
/// asked for it: given back in full, settled at nothing, when dropped before
/// the direction took it, as when the Run's end drops a relayed connection
/// between the grant and the direction's next poll, and the answer holding
/// the grant goes with it (#1787). Such an allowance carried no byte: left
/// charged in full, it would count a whole allowance the proxy never
/// carried.
struct Granted {
    usage: Arc<ProxyUsage>,
    /// The allowance, until the direction takes it.
    allowance: Option<Allowance>,
}

impl Granted {
    /// The allowance, the direction's to settle from now on.
    fn take(mut self) -> Allowance {
        self.allowance
            .take()
            .expect("invariant: a grant holds its allowance until it is taken")
    }
}

impl Drop for Granted {
    /// Gives back the allowance no direction took.
    fn drop(&mut self) {
        if let Some(allowance) = self.allowance.take() {
            self.usage.settle_to_the_end(allowance, 0);
        }
    }
}

/// What one direction of one relayed connection reserved ahead of its Run,
/// so every byte is charged before it passes, the browser's to the proxy
/// and the proxy's to the browser alike (the deep review's 599-7 and
/// 599-12): an allowance taken when its room runs out, each twice the last
/// up to [`LARGEST_ALLOWANCE`], and settled at what passed when the next is
/// taken or the direction ends.
pub(crate) struct Ahead {
    usage: Arc<ProxyUsage>,
    held: Option<Allowance>,
    /// What the allowance held still lets pass.
    left: u64,
    /// What passed of it.
    used: u64,
    /// The size of the next allowance.
    next: u64,
}

impl Ahead {
    /// Makes room for `bytes` to pass now, reserving another allowance when
    /// the one held has less left: whether they may, false once a Limit
    /// refused them, when the connection must carry no more.
    pub(crate) async fn cover(&mut self, bytes: u64) -> bool {
        bytes <= self.left || self.reserve(bytes, bytes).await
    }

    /// The room for at most `wanted` bytes to pass now, an allowance
    /// reserved when none is left, as much of it as the Limits allow; none
    /// once a Limit refused even one byte.
    pub(crate) async fn room(&mut self, wanted: u64) -> Option<u64> {
        if self.left == 0 && !self.reserve(wanted, 1).await {
            return None;
        }
        Some(self.left.min(wanted))
    }

    /// Settles the allowance held and reserves the next, of at least
    /// `bytes` and the size it has grown to, or as many down to `least` as
    /// the Limits allow: whether one was.
    async fn reserve(&mut self, bytes: u64, least: u64) -> bool {
        self.settle();
        let Some(allowance) = self.usage.reserve(bytes.max(self.next), least).await else {
            return false;
        };
        let granted = allowance.granted();
        self.next = granted
            .saturating_mul(2)
            .clamp(FIRST_ALLOWANCE, LARGEST_ALLOWANCE)
            .max(self.next);
        self.left = granted;
        self.held = Some(allowance);
        true
    }

    /// What the allowance held still lets pass.
    pub(crate) fn left(&self) -> u64 {
        self.left
    }

    /// Counts `bytes` that passed, within the room made for them.
    pub(crate) fn carried(&mut self, bytes: u64) {
        self.left = self.left.saturating_sub(bytes);
        self.used = self.used.saturating_add(bytes);
    }

    /// Settles the allowance held at what passed of it.
    fn settle(&mut self) {
        if let Some(held) = self.held.take() {
            self.usage.settle_to_the_end(held, self.used);
        }
        self.left = 0;
        self.used = 0;
    }
}

impl Drop for Ahead {
    /// Settles what the direction carried of its last allowance: an end
    /// its Run's end or a failure cut short included.
    fn drop(&mut self) {
        self.settle();
    }
}

#[cfg(test)]
mod tests;
