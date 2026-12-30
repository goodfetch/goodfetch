//! The crawl's tier choice (spec #579's `comparison` and spec #582's
//! `goodfetch-crawl`; ADRs 0020, 0023, 0048, 0093 and 0103; CO-15): under
//! `fetch.tier: auto`, the tier each crawl request takes is learned per
//! Label on a domain key by sample comparison, and kept in the run file so
//! a resumed crawl takes the same tiers.
//!
//! [`TierChoices::serve_attempt`] plans an attempt: the first
//! `fetch.sample.count` requests of a Label on a domain (3 by default,
//! [`Sampling`]) are samples, each run on `http` and then on `browser`,
//! the browser's run the one that commits; [`TierChoices::classify`] then
//! takes how the [`weighing`] judged the two runs. A Label whose samples
//! all matched is learned onto `http`. One whose samples disagree by the
//! first segment of their URL paths, some segment having matched
//! throughout, is split by that segment: each segment keeps a tier of its
//! own, `http` once its own samples all matched, `browser` at its first
//! sample that did not, so a segment whose own samples disagree stays on
//! `browser`. At most [`MAX_SEGMENTS`] segments are kept per Label and
//! domain; the rest share the Label's choice, `browser`. Any other Label
//! is learned onto `browser`. A Label whose browser sample showed a
//! consent wall stays on `browser` for the Run, never sampled again
//! (ADR 0048).
//!
//! Where the Run allows the `light_browser` tier (`fetch.light_browser`,
//! ADR 0020), each sample also runs on it, before the browser, and a
//! sample whose `http` run differed but whose light run matched counts as
//! matched there: a Label (or segment) whose samples all matched goes on
//! `http` when every one matched over `http`, and on `light_browser` when
//! some matched only there.
//!
//! A choice keeps the client its samples' HTTP was sent from
//! (`fetch.http_from`, spec #2413): the browser, or the Session's own
//! transport. A Label whose setting no longer sends from it is sampled
//! again, from the client it now sends from; a choice kept before choices
//! kept their client reads back as sent from the browser.
//!
//! Under `fetch.http_from: learned` (#2417), a sample whose `http` run,
//! sent from the transport, differed runs once more after the browser's,
//! from the hop page of its browser Session, and counts as matched on
//! `browser_fetch` where that run matched: the cheapest tier that served
//! every sample is then, in order, `http`, `discovered_api`,
//! `browser_fetch`, `light_browser` and `browser`. A choice holding
//! `browser_fetch` is sampled again once its Label sends its HTTP from the
//! transport alone (`transport`).
//!
//! A sample's `discovered_api` run follows the same ladder under
//! `learned` (#2420): its calls are replayed from the transport first,
//! and from the browser Session's hop page where that replay differed. A
//! Label learned onto `discovered_api` keeps the client every sample's
//! replay matched from ([`Replay`]): the transport only where each one
//! matched there, the browser once one matched only from it.
//!
//! A choice is sampled again once it served `fetch.sample.refresh_after`'s
//! requests, or once its time passed, whichever comes first (500 requests
//! or 24 hours by default), and at once when [`TierChoices::invalidate`]
//! is told its transport was refused (#2419) or a declared total stopped
//! matching (ADR 0020). A sample run is neither a retry nor a failure.
//!
//! The hand-over of a Collie page on the planned tier, and the attempt's
//! runs, are the delivery's (`attempt`).
//!
//! Size: one state machine, the per-Label-on-domain tier choice (`Unit`,
//! `AttemptPlan`, `TierChoices`, and its SQLite persistence), kept whole so
//! every `auto` sample and forced-tier probe transition shares one owner.

use std::collections::BTreeMap;

use goodfetch_engine::run_state::RunStateTables;
use goodfetch_fetch_tier::{HttpFrom, ReplayPlan, SourceKind, TierChoice};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_session_pool::SendsFrom;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::tier_race::Raced;

/// How many path segments a split Label keeps a tier for on one domain.
pub(crate) const MAX_SEGMENTS: usize = 16;

/// The table that keeps what each Label on each domain learned.
pub(crate) const TABLES: RunStateTables = RunStateTables {
    name: "goodfetch-crawl-tier-choices",
    statements: &["CREATE TABLE IF NOT EXISTS tier_choices (
            label TEXT NOT NULL,
            domain_key TEXT NOT NULL,
            unit TEXT NOT NULL,
            PRIMARY KEY (label, domain_key)
        ) STRICT"],
};

/// How a Run samples: `fetch.sample.count` and
/// `fetch.sample.refresh_after`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sampling {
    /// How many samples a Label on a domain, or one of its segments, takes
    /// before it moves to `http`.
    pub(crate) count: usize,
    /// How many requests a choice serves before it is sampled again.
    pub(crate) requests: u64,
    /// How long, in milliseconds, a choice stands before it is sampled
    /// again.
    pub(crate) after_ms: u64,
}

impl Default for Sampling {
    fn default() -> Self {
        Self {
            count: 3,
            requests: 500,
            after_ms: 24 * 60 * 60 * 1000,
        }
    }
}

/// How one attempt of a crawl request runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AttemptPlan {
    /// A source runs no handler and uses the Run's HTTP tier (ADRs 0093 and 0139).
    Source(SourceKind),
    /// On this tier, forced or learned.
    On(TierChoice),
    /// On a forced non-browser tier when no browser is available for the
    /// consent wall probe: records `no_wall_test: true` in Run trace
    /// Provenance (ADR 0048; issue 1638).
    OnNoWallTest(TierChoice),
    /// On `discovered_api`, its calls replayed as the Label's plan says,
    /// from the client the plan names.
    Replayed(Replay),
    /// On a forced `discovered_api` tier after its browser sample: replays
    /// the captured plan (when one was inferred) without escalating.
    ForcedReplayed(TierChoice, Option<Replay>),
    /// First request of a Label on a domain under a forced `http`,
    /// `browser_fetch` or `light_browser` tier when `consent.handling` is
    /// `answer` or `detect` and a browser is installed: runs one
    /// blocking-off browser wall probe before serving on the forced tier.
    ForcedProbe(ForcedSample),
    /// First request of a Label on a domain under a forced `discovered_api`
    /// tier: runs one blocking-off browser sample capturing JSON calls for
    /// its replay plan (and checking for a consent wall when handling is
    /// not `off`).
    ForcedSample(ForcedSample),
    /// Subsequent request of a Label on a domain whose forced-tier browser
    /// sample met a consent wall outside `consent.domains` and
    /// `wall_domains`: answers `blocked` with `consent_required` on every
    /// tier.
    ForcedWalled(TierChoice),
    /// A sample: on `http`, then on `browser`, whose run commits.
    Sample(Sampled),
    /// A race of a request on the document tier against a navigation
    /// (`fetch.tier_race`; the `tier_race` module), whose winner's run
    /// commits.
    Race(Raced),
}

impl AttemptPlan {
    /// How many bodies this plan holds at the same time (spec #2194; #3247,
    /// #3249):
    /// - `Race`: 2 (document-tier fetch and browser navigation run in parallel;
    ///   `delivery/attempt/race.rs:48-154`);
    /// - `ForcedWalled`: 0 (returns blocked without fetching);
    /// - `Sample`, `ForcedProbe`, `ForcedSample`, and all single-document
    ///   plans: 1 (`Sample` runs `on_http`, `light_sampled`, `browser_sample`,
    ///   and optional `replays`/`aside` sequentially, closing each page before
    ///   the next; `delivery/attempt.rs:1722-1975`).
    #[must_use]
    pub(crate) fn bodies_held_together(&self) -> u64 {
        match self {
            Self::ForcedWalled(_) => 0,
            Self::Race(_) => 2,
            Self::Source(_)
            | Self::On(_)
            | Self::OnNoWallTest(_)
            | Self::Replayed(_)
            | Self::ForcedReplayed(_, _)
            | Self::ForcedProbe(_)
            | Self::ForcedSample(_)
            | Self::Sample(_) => 1,
        }
    }

    /// Whether this plan fetches multiple documents sequentially in one attempt
    /// (so under `all_bodies` its single-body reservation stays held across
    /// phases until the attempt ends).
    #[must_use]
    pub(crate) fn holds_reservation_across_phases(&self) -> bool {
        matches!(
            self,
            Self::Sample(_) | Self::ForcedProbe(_) | Self::ForcedSample(_)
        )
    }

    /// The client the attempt's Session sends from, which its draw asks
    /// the pool for, its Label's HTTP sent `from` that client under
    /// `auto` (`fetch.http_from`): a source is read by an HTTP
    /// client, never a browser; a forced tier as [`sends_from`] says
    /// (routing login / Saved-identity pools via the browser unless
    /// `fetch.strict_http` prohibits browsers); a
    /// learned `http` or `discovered_api` from `from`; a replay from the
    /// client its samples matched from (or the browser when `holds_login`); any
    /// other learned tier, a sample or a race from the browser, where the
    /// Session may move. A sample's `http` run sent from the transport
    /// takes a Session of its own beside it.
    pub(crate) fn sends_from(&self, from: SendsFrom, holds_login: bool) -> SendsFrom {
        match self {
            Self::Source(_) => SendsFrom::Transport,
            Self::On(
                choice @ TierChoice {
                    forced: Some(_), ..
                },
            )
            | Self::OnNoWallTest(choice)
            | Self::ForcedWalled(choice) => sends_from(choice, holds_login),
            Self::On(TierChoice {
                tier: FetchTier::Http | FetchTier::DiscoveredApi,
                forced: None,
            }) => from,
            Self::Replayed(replay) => {
                if holds_login {
                    SendsFrom::Browser
                } else {
                    replay.from
                }
            }
            Self::ForcedReplayed(choice, replay) => replay.as_ref().map_or_else(
                || sends_from(choice, holds_login),
                |r| {
                    if holds_login && !choice.forced.as_ref().is_some_and(|f| f.strict_http) {
                        SendsFrom::Browser
                    } else {
                        r.from
                    }
                },
            ),
            Self::On(TierChoice { forced: None, .. })
            | Self::ForcedProbe(_)
            | Self::ForcedSample(_)
            | Self::Sample(_)
            | Self::Race(_) => SendsFrom::Browser,
        }
    }
}

/// How a forced non-browser tier runs its one-shot consent wall probe
/// (ADR 0048; issue 1638).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForcedWallTest {
    /// `consent.handling: off`: skip the wall probe for `http`,
    /// `browser_fetch` and `light_browser` (forced `discovered_api` still
    /// takes its browser sample for its replay plan).
    Off,
    /// `consent.handling` is `answer` or `detect` and a browser is already
    /// installed: run one blocking-off browser probe per `(label, domain_key)`.
    Probe,
    /// `consent.handling` is `answer` or `detect` and no browser is
    /// installed: skip launching or downloading a browser and record
    /// `no_wall_test` in Run trace Provenance.
    NoBrowser,
}

/// A Label on a domain taking its one-shot blocking-off browser sample under
/// a forced non-browser tier (ADRs 0020 and 0048; issue 1638).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ForcedSample {
    pub(crate) label: String,
    pub(crate) domain_key: String,
    pub(crate) choice: TierChoice,
}

/// What a forced tier's one-shot browser sample found for a Label on a
/// domain (ADRs 0020 and 0048; issue 1638).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ForcedOutcome {
    /// The sample showed no unapproved consent wall; subsequent requests
    /// run directly on the forced tier, replaying `replay` on
    /// `discovered_api` when a plan was inferred.
    Clear {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<Replay>,
    },
    /// The sample met a consent wall outside `consent.domains` and
    /// `wall_domains`: this and every later request of the Label on this
    /// domain answers `blocked` with `consent_required` on every tier.
    Walled,
}

/// The client a Session sends `choice`'s requests from. Under `auto`, a
/// Session that may move to the browser sends its HTTP from inside its
/// browser, so its fingerprint and cookies stay the Session's on both
/// tiers (ADR 0020; pitfall H20), and so does one forced onto
/// `browser_fetch` or `browser`, or a non-`strict_http` forced tier on a
/// pool holding a login / Saved identity (`holds_login`, ADRs 0035 and 0056;
/// #2418; forced `light_browser` on a login pool is refused at crawl start);
/// any other forced tier sends from its own transport, keeping its cookies in
/// a jar of its own there (ADR 0021).
pub(crate) fn sends_from(choice: &TierChoice, holds_login: bool) -> SendsFrom {
    match (&choice.forced, &choice.tier) {
        (None, _) | (Some(_), FetchTier::BrowserFetch | FetchTier::Browser) => SendsFrom::Browser,
        (Some(forced), _) if holds_login && !forced.strict_http => SendsFrom::Browser,
        (Some(_), _) => SendsFrom::Transport,
    }
}

/// The unit a sample counts for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sampled {
    pub(crate) label: String,
    pub(crate) domain_key: String,
    /// The first segment of its URL's path.
    pub(crate) segment: String,
    /// The client its `http` run is sent from.
    pub(crate) from: SendsFrom,
    /// Whether, its `http` run having differed, it runs once more on
    /// `browser_fetch` (`fetch.http_from: learned`).
    pub(crate) browser_fetch: bool,
}

/// How the weighing judged a sample's runs against the browser's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Weighed {
    /// Its `http` run staged the same results.
    Matched,
    /// Its `http` run did not, or escalated or failed; the tiers between
    /// `http` and `browser` whose runs did stage the same results.
    Differed(Between),
    /// The browser's run met a consent wall: its Label stays on `browser`
    /// (ADR 0048).
    Walled,
}

/// The calls a `discovered_api` run replays and the client they leave
/// from (#2420): the Session's own transport, or its browser's hop page.
/// Kept in the run file, so a resumed crawl replays from the same client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Replay {
    pub(crate) plan: ReplayPlan,
    #[serde(
        default = "browser",
        skip_serializing_if = "is_browser",
        with = "client"
    )]
    pub(crate) from: SendsFrom,
}

impl Replay {
    /// The replay a Label keeps once a sample's replay, `newer`, matched
    /// too: `newer`'s plan, from the browser where either matched only
    /// from there, since every request must then replay from it.
    fn and(self, newer: Self) -> Self {
        let from = if self.from == SendsFrom::Browser {
            SendsFrom::Browser
        } else {
            newer.from
        };
        Self {
            plan: newer.plan,
            from,
        }
    }
}

/// The tiers between `http` and `browser` whose runs of a sample staged
/// what the browser's did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Between {
    /// The plan its `discovered_api` run replayed, and from which client,
    /// when that run matched.
    pub(crate) api: Option<Replay>,
    /// Whether its `browser_fetch` run matched.
    pub(crate) fetch: bool,
    /// Whether its `light_browser` run matched.
    pub(crate) light: bool,
}

/// What every Label on every domain of a Run learned so far.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TierChoices {
    units: BTreeMap<(String, String), Unit>,
    sampling: Sampling,
}

/// What one Label on one domain learned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Unit {
    /// Its first samples, in the order they were classified, each sent
    /// `from` that client, and the replay its samples that matched on
    /// `discovered_api` agree on ([`Replay::and`]).
    Sampling {
        samples: Vec<Sample>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<Replay>,
        #[serde(
            default = "browser",
            skip_serializing_if = "is_browser",
            with = "client"
        )]
        from: SendsFrom,
        #[serde(default, skip_serializing_if = "is_false")]
        blocking_off: bool,
    },
    /// One tier for every request, chosen at `since` (milliseconds since
    /// the Unix epoch) from samples sent `from` that client, having
    /// `served` requests since, with the replay `discovered_api` runs.
    Learned {
        tier: FetchTier,
        since: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        served: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<Replay>,
        #[serde(
            default = "browser",
            skip_serializing_if = "is_browser",
            with = "client"
        )]
        from: SendsFrom,
        #[serde(default, skip_serializing_if = "is_false")]
        blocking_off: bool,
    },
    /// A tier per path segment, in the order the segments came, chosen at
    /// `since` from samples sent `from` that client, having `served`
    /// requests since, with the replay `discovered_api` runs; any other
    /// segment takes `browser`.
    Split {
        segments: Vec<Segment>,
        since: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        served: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<Replay>,
        #[serde(
            default = "browser",
            skip_serializing_if = "is_browser",
            with = "client"
        )]
        from: SendsFrom,
        #[serde(default, skip_serializing_if = "is_false")]
        blocking_off: bool,
    },
    /// `browser` for every request, never sampled again: a browser sample
    /// showed a consent wall (ADR 0048).
    Walled {
        #[serde(default, skip_serializing_if = "is_false")]
        blocking_off: bool,
    },
    /// Outcome of a forced non-browser tier's one-shot blocking-off browser
    /// sample (ADRs 0020 and 0048; issue 1638).
    Forced { outcome: ForcedOutcome },
}

/// Whether `blocking_off` is false, left out of the run file so existing
/// choices keep their exact JSON representation.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` passes the field by reference"
)]
fn is_false(flag: &bool) -> bool {
    !*flag
}

/// Whether a choice served no request yet, its count then left out of
/// the run file.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` passes the field by reference"
)]
fn is_zero(served: &u64) -> bool {
    *served == 0
}

/// The client a choice kept before choices kept theirs was sent from.
const fn browser() -> SendsFrom {
    SendsFrom::Browser
}

/// Whether a choice was sent from the browser, its client then left out
/// of the run file, which keeps such a choice as it was kept before.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` passes the field by reference"
)]
fn is_browser(from: &SendsFrom) -> bool {
    *from == SendsFrom::Browser
}

/// A choice's client as the run file names it: `browser` or `transport`.
mod client {
    use goodfetch_session_pool::SendsFrom;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's `with` passes the field by reference"
    )]
    pub(super) fn serialize<S: Serializer>(
        from: &SendsFrom,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match from {
            SendsFrom::Browser => "browser",
            SendsFrom::Transport => "transport",
        })
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<SendsFrom, D::Error> {
        match String::deserialize(deserializer)?.as_str() {
            "browser" => Ok(SendsFrom::Browser),
            "transport" => Ok(SendsFrom::Transport),
            other => Err(D::Error::unknown_variant(other, &["browser", "transport"])),
        }
    }
}

/// One classified sample.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Sample {
    segment: String,
    /// The tiers that served it: none when no run matched the browser's.
    serves: Serves,
}

impl Sample {
    fn matched(&self) -> bool {
        self.serves != Serves::NONE
    }
}

/// The tiers cheaper than the browser that served every sample of a unit
/// so far: a sample that matched over `http` is served by each, as each
/// serves the document `http` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "a set of the four tiers cheaper than the browser, one flag each, as the run file stores it"
)]
pub(crate) struct Serves {
    http: bool,
    api: bool,
    fetch: bool,
    light: bool,
}

impl Serves {
    const ALL: Self = Self {
        http: true,
        api: true,
        fetch: true,
        light: true,
    };

    const NONE: Self = Self {
        http: false,
        api: false,
        fetch: false,
        light: false,
    };

    fn all() -> Self {
        Self::ALL
    }

    fn and(self, other: Self) -> Self {
        Self {
            http: self.http && other.http,
            api: self.api && other.api,
            fetch: self.fetch && other.fetch,
            light: self.light && other.light,
        }
    }

    /// The cheapest of them (ADR 0020): `http`, then `discovered_api`,
    /// then `browser_fetch`, then `light_browser`; `browser` when none.
    fn tier(self) -> FetchTier {
        if self.http {
            FetchTier::Http
        } else if self.api {
            FetchTier::DiscoveredApi
        } else if self.fetch {
            FetchTier::BrowserFetch
        } else if self.light {
            FetchTier::LightBrowser
        } else {
            FetchTier::Browser
        }
    }
}

/// One segment of a split Label.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Segment {
    name: String,
    /// Its samples that matched so far.
    matched: usize,
    /// The tiers that served every one of them.
    #[serde(default = "Serves::all")]
    serves: Serves,
    /// Its tier, once chosen.
    tier: Option<FetchTier>,
}

/// Per-request inputs for [`TierChoices::serve_attempt`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct ServeAttempt {
    pub(crate) http_from: HttpFrom,
    pub(crate) holds_login: bool,
    pub(crate) now: u64,
}

impl TierChoices {
    /// The same choices, sampled as `sampling` says.
    #[must_use]
    pub(crate) fn sampled_as(mut self, sampling: Sampling) -> Self {
        self.sampling = sampling;
        self
    }

    /// How an attempt of a request of `label` at `url` on `domain_key`,
    /// its HTTP sent as `attempt.http_from` says, runs under `auto` at
    /// `attempt.now` (milliseconds since the Unix epoch): a choice that served
    /// its requests, outlived its time, was learned from another client, holds
    /// `browser_fetch` where no sample runs on it, or holds `light_browser`
    /// while its pool holds a login (`attempt.holds_login`) is sampled again,
    /// and each request a choice serves counts toward its refresh. Answers
    /// the plan, and the unit whose count it moved, for the run file, so a
    /// resumed crawl goes on counting.
    pub(crate) fn serve_attempt(
        &mut self,
        label: &str,
        domain_key: &str,
        url: &str,
        attempt: ServeAttempt,
    ) -> (AttemptPlan, Option<&Unit>) {
        let ServeAttempt {
            http_from,
            holds_login,
            now,
        } = attempt;
        let segment = segment(url);
        let id = (label.to_owned(), domain_key.to_owned());
        let from = if http_from.from_transport() {
            SendsFrom::Transport
        } else {
            SendsFrom::Browser
        };
        let browser_fetch = http_from == HttpFrom::Learned;
        if self.units.get(&id).is_some_and(|unit| {
            unit.stale(now, self.sampling)
                || unit.from().is_some_and(|kept| kept != from)
                || (!browser_fetch && unit.holds(&FetchTier::BrowserFetch))
                || (holds_login && unit.holds(&FetchTier::LightBrowser))
        }) {
            self.units.remove(&id);
        }
        let plan = match self
            .units
            .get(&id)
            .map_or(Some(Plan::Sample), |unit| unit.plan(&segment))
        {
            Some(Plan::Sample) | None => {
                return (
                    AttemptPlan::Sample(Sampled {
                        label: label.to_owned(),
                        domain_key: domain_key.to_owned(),
                        segment,
                        from,
                        browser_fetch,
                    }),
                    None,
                );
            }
            Some(Plan::On(FetchTier::DiscoveredApi)) => {
                let replay = self.units.get(&id).and_then(Unit::replay).cloned();
                // A unit holds a replay once one of its samples matched on
                // `discovered_api`; one without stays on the browser.
                replay.map_or(
                    AttemptPlan::On(TierChoice {
                        tier: FetchTier::Browser,
                        forced: None,
                    }),
                    AttemptPlan::Replayed,
                )
            }
            Some(Plan::On(tier)) => AttemptPlan::On(TierChoice { tier, forced: None }),
        };
        let unit = self.units.get_mut(&id).map(|unit| {
            unit.count_served();
            &*unit
        });
        (plan, unit)
    }

    /// How an attempt of a request of `label` on `domain_key` runs under a
    /// forced tier `choice` (ADRs 0020 and 0048; issue 1638).
    pub(crate) fn serve_forced(
        &self,
        label: &str,
        domain_key: &str,
        choice: TierChoice,
        wall_test: ForcedWallTest,
    ) -> AttemptPlan {
        if choice.tier == FetchTier::Browser {
            return AttemptPlan::On(choice);
        }
        let existing = self.units.get(&(label.to_owned(), domain_key.to_owned()));
        let walled = matches!(
            existing,
            Some(
                Unit::Forced {
                    outcome: ForcedOutcome::Walled,
                } | Unit::Walled { .. }
            )
        );
        if choice.tier == FetchTier::DiscoveredApi {
            if walled && wall_test != ForcedWallTest::Off {
                return AttemptPlan::ForcedWalled(choice);
            }
            if let Some(Unit::Forced {
                outcome: ForcedOutcome::Clear { replay },
            }) = existing
            {
                return AttemptPlan::ForcedReplayed(choice, replay.clone());
            }
            return AttemptPlan::ForcedSample(ForcedSample {
                label: label.to_owned(),
                domain_key: domain_key.to_owned(),
                choice,
            });
        }
        match wall_test {
            ForcedWallTest::Off => AttemptPlan::On(choice),
            ForcedWallTest::NoBrowser => {
                if walled {
                    AttemptPlan::ForcedWalled(choice)
                } else {
                    AttemptPlan::OnNoWallTest(choice)
                }
            }
            ForcedWallTest::Probe => {
                if walled {
                    AttemptPlan::ForcedWalled(choice)
                } else if matches!(
                    existing,
                    Some(Unit::Forced {
                        outcome: ForcedOutcome::Clear { .. },
                    })
                ) {
                    AttemptPlan::On(choice)
                } else {
                    AttemptPlan::ForcedProbe(ForcedSample {
                        label: label.to_owned(),
                        domain_key: domain_key.to_owned(),
                        choice,
                    })
                }
            }
        }
    }

    /// Records the `outcome` of a forced tier's one-shot browser sample for
    /// `label` on `domain_key`, answering the unit for the run file. A
    /// `Walled` outcome is sticky so a racing clear probe never clears it.
    pub(crate) fn record_forced(
        &mut self,
        label: &str,
        domain_key: &str,
        outcome: ForcedOutcome,
    ) -> &Unit {
        let entry = self
            .units
            .entry((label.to_owned(), domain_key.to_owned()))
            .or_insert_with(|| Unit::Forced {
                outcome: outcome.clone(),
            });
        if !matches!(
            entry,
            Unit::Forced {
                outcome: ForcedOutcome::Walled,
            }
        ) {
            *entry = Unit::Forced { outcome };
        }
        entry
    }

    /// Whether `label` on `domain_key` learned to keep Filter-list blocking
    /// off (ADR 0047; issue 1637).
    pub(crate) fn blocking_off(&self, label: &str, domain_key: &str) -> bool {
        self.units
            .get(&(label.to_owned(), domain_key.to_owned()))
            .is_some_and(Unit::blocking_off)
    }

    /// Takes the sample `sampled`, as the weighing judged its runs at
    /// `now` and whether it needed Filter-list blocking off (`blocking_off`);
    /// answers its unit as it now stands, for the run file. A unit learned
    /// from another client than the sample's starts sampling again from the
    /// sample's.
    pub(crate) fn classify(
        &mut self,
        sampled: &Sampled,
        weighed: Weighed,
        blocking_off: bool,
        now: u64,
    ) -> &Unit {
        let count = self.sampling.count;
        let fresh = || Unit::Sampling {
            samples: Vec::new(),
            replay: None,
            from: sampled.from,
            blocking_off: false,
        };
        let unit = self
            .units
            .entry((sampled.label.clone(), sampled.domain_key.clone()))
            .or_insert_with(fresh);
        if unit.from().is_some_and(|kept| kept != sampled.from)
            || matches!(
                unit,
                Unit::Forced {
                    outcome: ForcedOutcome::Clear { .. }
                }
            )
        {
            *unit = fresh();
        }
        let keep_off = unit.blocking_off() || blocking_off;
        match weighed {
            Weighed::Walled => {
                *unit = Unit::Walled {
                    blocking_off: keep_off,
                }
            }
            Weighed::Matched | Weighed::Differed(_) => {
                unit.classify(&sampled.segment, weighed, keep_off, (count, now));
            }
        }
        unit
    }

    /// Samples `label` on `domain_key` again at once, as a refusal of its
    /// transport (#2419) or a declared total that stopped matching (ADR
    /// 0020) says: a choice is dropped for a unit sampling afresh from the
    /// same client, which it answers for the run file. A Label still
    /// sampling keeps the samples it took, and a walled Label stays on
    /// `browser`; for those it answers none.
    pub(crate) fn invalidate(&mut self, label: &str, domain_key: &str) -> Option<&Unit> {
        let unit = self
            .units
            .get_mut(&(label.to_owned(), domain_key.to_owned()))?;
        match unit {
            Unit::Learned { from, .. } | Unit::Split { from, .. } => {
                *unit = Unit::Sampling {
                    samples: Vec::new(),
                    replay: None,
                    from: *from,
                    blocking_off: false,
                };
                Some(unit)
            }
            Unit::Sampling { .. } | Unit::Walled { .. } | Unit::Forced { .. } => None,
        }
    }
}

/// What a unit plans for one request.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Plan {
    Sample,
    On(FetchTier),
}

impl Unit {
    /// Whether this Label on this domain keeps Filter-list blocking off
    /// (ADR 0047; issue 1637).
    pub(crate) fn blocking_off(&self) -> bool {
        match self {
            Self::Sampling { blocking_off, .. }
            | Self::Learned { blocking_off, .. }
            | Self::Split { blocking_off, .. }
            | Self::Walled { blocking_off } => *blocking_off,
            Self::Forced { .. } => false,
        }
    }

    /// The client its samples were sent from; none for a walled Label,
    /// which stays on `browser` from either, or a forced-tier outcome.
    fn from(&self) -> Option<SendsFrom> {
        match self {
            Self::Sampling { from, .. } | Self::Learned { from, .. } | Self::Split { from, .. } => {
                Some(*from)
            }
            Self::Walled { .. } | Self::Forced { .. } => None,
        }
    }

    /// Whether it serves some request on `tier`, as learned.
    fn holds(&self, tier: &FetchTier) -> bool {
        match self {
            Self::Learned { tier: learned, .. } => learned == tier,
            Self::Split { segments, .. } => segments.iter().any(|segment| segment.holds(tier)),
            Self::Sampling { .. } | Self::Walled { .. } | Self::Forced { .. } => false,
        }
    }

    /// What `discovered_api` replays for it, and from which client, once
    /// a sample matched there.
    fn replay(&self) -> Option<&Replay> {
        match self {
            Self::Sampling { replay, .. }
            | Self::Learned { replay, .. }
            | Self::Split { replay, .. }
            | Self::Forced {
                outcome: ForcedOutcome::Clear { replay },
            } => replay.as_ref(),
            Self::Walled { .. }
            | Self::Forced {
                outcome: ForcedOutcome::Walled,
            } => None,
        }
    }

    /// Whether the choice it holds is to be sampled again at `now`, having
    /// served its requests or outlived its time.
    fn stale(&self, now: u64, sampling: Sampling) -> bool {
        match self {
            Self::Learned { since, served, .. } | Self::Split { since, served, .. } => {
                *served >= sampling.requests || now.saturating_sub(*since) >= sampling.after_ms
            }
            Self::Sampling { .. } | Self::Walled { .. } | Self::Forced { .. } => false,
        }
    }

    /// Counts one more request its choice served; a unit still sampling, or
    /// walled, counts none.
    fn count_served(&mut self) {
        match self {
            Self::Learned { served, .. } | Self::Split { served, .. } => *served += 1,
            Self::Sampling { .. } | Self::Walled { .. } | Self::Forced { .. } => {}
        }
    }

    /// The plan for a request in `segment`; `None` for a sample that opens
    /// a segment of a split Label.
    fn plan(&self, segment: &str) -> Option<Plan> {
        match self {
            Self::Sampling { .. }
            | Self::Forced {
                outcome: ForcedOutcome::Clear { .. },
            } => Some(Plan::Sample),
            Self::Learned { tier, .. } => Some(Plan::On(tier.clone())),
            Self::Walled { .. }
            | Self::Forced {
                outcome: ForcedOutcome::Walled,
            } => Some(Plan::On(FetchTier::Browser)),
            Self::Split { segments, .. } => {
                match segments.iter().find(|kept| kept.name == segment) {
                    Some(kept) => Some(kept.plan()),
                    None if segments.len() < MAX_SEGMENTS => None,
                    // The rest share the Label's choice.
                    None => Some(Plan::On(FetchTier::Browser)),
                }
            }
        }
    }

    /// Takes a sample in `segment` weighed as `weighed`, of `count`
    /// samples a choice takes, at `now`, keeping `keep_off` when any sample
    /// needed blocking off. A choice once made stands until it is sampled
    /// again.
    fn classify(
        &mut self,
        segment: &str,
        weighed: Weighed,
        keep_off: bool,
        (count, now): (usize, u64),
    ) {
        let (sample, replayed) = match weighed {
            Weighed::Differed(Between { api, fetch, light }) => (
                Sample {
                    segment: segment.to_owned(),
                    serves: Serves {
                        http: false,
                        api: api.is_some(),
                        fetch,
                        light,
                    },
                },
                api,
            ),
            Weighed::Matched => (
                Sample {
                    segment: segment.to_owned(),
                    serves: Serves::ALL,
                },
                None,
            ),
            Weighed::Walled => (
                Sample {
                    segment: segment.to_owned(),
                    serves: Serves::NONE,
                },
                None,
            ),
        };
        match self {
            Self::Learned { .. } | Self::Walled { .. } | Self::Forced { .. } => {}
            Self::Sampling {
                samples,
                replay,
                from,
                blocking_off,
            } => {
                *blocking_off = keep_off;
                kept_with(replay, replayed);
                samples.push(sample);
                if samples.len() >= count {
                    let replay = replay.take();
                    *self = Self::chosen(samples, count, (now, *from), replay, keep_off);
                }
            }
            Self::Split {
                segments,
                replay,
                blocking_off,
                ..
            } => {
                *blocking_off = keep_off;
                kept_with(replay, replayed);
                Segment::take(segments, &sample, count);
            }
        }
    }

    /// What a Label on a domain learned at `now` from its first `samples`,
    /// sent `from` that client, `replay` the one its samples replayed on
    /// `discovered_api`: the cheapest tier that served every one
    /// ([`Serves`]) when every one matched; split by first segment when
    /// some segment matched throughout and another did not; `browser`
    /// otherwise.
    fn chosen(
        samples: &[Sample],
        count: usize,
        (now, from): (u64, SendsFrom),
        replay: Option<Replay>,
        blocking_off: bool,
    ) -> Self {
        if samples.iter().all(Sample::matched) {
            let tier = samples
                .iter()
                .fold(Serves::ALL, |serves, sample| serves.and(sample.serves))
                .tier();
            return Self::Learned {
                tier,
                since: now,
                served: 0,
                replay,
                from,
                blocking_off,
            };
        }
        let mut segments: Vec<Segment> = Vec::new();
        for sample in samples {
            Segment::take(&mut segments, sample, count);
        }
        let some_matched = segments.iter().any(Segment::is_cheaper_than_browser);
        if segments.len() > 1 && some_matched {
            Self::Split {
                segments,
                since: now,
                served: 0,
                replay,
                from,
                blocking_off,
            }
        } else {
            Self::Learned {
                tier: FetchTier::Browser,
                since: now,
                served: 0,
                replay: None,
                from,
                blocking_off,
            }
        }
    }
}

/// Keeps a sample's matching replay, `replayed`, in `kept`
/// ([`Replay::and`]).
fn kept_with(kept: &mut Option<Replay>, replayed: Option<Replay>) {
    if let Some(newer) = replayed {
        *kept = Some(match kept.take() {
            Some(older) => older.and(newer),
            None => newer,
        });
    }
}

impl Segment {
    /// Whether this segment's chosen tier is `tier`.
    fn holds(&self, tier: &FetchTier) -> bool {
        self.tier.as_ref() == Some(tier)
    }

    /// Whether this segment matched a tier cheaper than `browser` (or is still
    /// sampling toward one).
    fn is_cheaper_than_browser(&self) -> bool {
        self.tier != Some(FetchTier::Browser)
    }

    /// What this segment plans for a request: its chosen tier, or another
    /// sample while its choice is still being made.
    fn plan(&self) -> Plan {
        match &self.tier {
            Some(tier) => Plan::On(tier.clone()),
            None => Plan::Sample,
        }
    }

    /// Takes `sample` among `segments`, opening its segment while fewer
    /// than [`MAX_SEGMENTS`] are kept.
    fn take(segments: &mut Vec<Self>, sample: &Sample, count: usize) {
        match segments.iter().position(|kept| kept.name == sample.segment) {
            Some(found) => segments[found].classify(sample, count),
            None if segments.len() < MAX_SEGMENTS => {
                let mut kept = Self {
                    name: sample.segment.clone(),
                    matched: 0,
                    serves: Serves::ALL,
                    tier: None,
                };
                kept.classify(sample, count);
                segments.push(kept);
            }
            None => {}
        }
    }

    /// Takes one of its samples: its first that did not match keeps it on
    /// `browser`; its `count`th that matched, all before it matching,
    /// moves it to the cheapest tier that served them all ([`Serves`]).
    fn classify(&mut self, sample: &Sample, count: usize) {
        if self.tier.is_some() {
            return;
        }
        if !sample.matched() {
            self.tier = Some(FetchTier::Browser);
            return;
        }
        self.matched += 1;
        self.serves = self.serves.and(sample.serves);
        if self.matched >= count {
            self.tier = Some(self.serves.tier());
        }
    }
}

/// The first segment of `url`'s path, empty for its root or a URL that
/// does not parse.
pub(crate) fn segment(url: &str) -> String {
    goodfetch_frontier::Url::parse(url)
        .ok()
        .and_then(|url| {
            url.path()
                .split('/')
                .find(|segment| !segment.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

/// Records what `label` learned on `domain_key`.
///
/// # Errors
///
/// The run file's, when the row cannot be written.
pub(crate) fn record(
    connection: &Connection,
    label: &str,
    domain_key: &str,
    unit: &Unit,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached(RECORD)
        .and_then(|mut cached| cached.execute(params![label, domain_key, encoded(unit)]))?;
    Ok(())
}

/// The statement that keeps a Label's choice on a domain key: its Label,
/// its domain key and its unit, [`encoded`].
pub(crate) const RECORD: &str =
    "INSERT OR REPLACE INTO tier_choices (label, domain_key, unit) VALUES (?1, ?2, ?3)";

/// `unit` as the run file keeps it.
pub(crate) fn encoded(unit: &Unit) -> String {
    serde_json::to_string(unit).expect("invariant: a tier choice encodes as JSON")
}

/// What the Run's Labels learned, as [`record`] kept it, each choice with
/// the requests it served so far; a row that no longer reads is left out,
/// its Label sampled again.
///
/// # Errors
///
/// The run file's, when the rows cannot be read.
pub(crate) fn read(connection: &Connection) -> rusqlite::Result<TierChoices> {
    let mut select = connection
        .prepare_cached("SELECT label, domain_key, unit FROM tier_choices ORDER BY label")?;
    let rows = select.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut units = BTreeMap::new();
    for row in rows {
        let (label, domain_key, unit) = row?;
        match serde_json::from_str(&unit) {
            Ok(unit) => {
                units.insert((label, domain_key), unit);
            }
            Err(error) => {
                tracing::warn!(%error, %label, %domain_key, "a Label's tier choice in the run file no longer reads");
            }
        }
    }
    Ok(TierChoices {
        units,
        ..TierChoices::default()
    })
}

pub(crate) mod weighing;

#[cfg(test)]
mod tests;
