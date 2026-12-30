//! Which pool each Label's requests draw from (ADR 0093): a Label that sets
//! `session.source`, `session.http_credentials`, any `secrets.*` key or a
//! `login` step gets a pool of its own, so a logged-in section and a public
//! section of one site never share cookies; every other Label shares the
//! Run's pool, a Label's `session.page_check` and
//! `locator.test_id_attribute` among what needs none. A Label's own pool
//! opens its Sessions from its `session.source`, `null` opening each fresh
//! whatever the Run's; the Run's pool opens them from the Run's.
//!
//! A Label's own pool holds a login when its Sessions open from a
//! `session.source` or it declares a `login` of its own, which logs in
//! through the browser: its HTTP never leaves from a Session's own
//! transport, so the login is never shown under a second client (#2418).
//! HTTP credentials and secrets alone hold none: a credential rides on
//! each request whichever client sends it, and a secret is an input, so
//! neither is a state the browser holds that a transport would lack.

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_engine::CallError;
use goodfetch_engine::settings::{SettingsError, check_session_source_for_key};
use goodfetch_engine::settings_error::below_registrable;
use goodfetch_protocol::foxhound::crawl::LabelDeclaration;
use goodfetch_protocol::foxhound::session_pool::SESSION_POOL_SOURCES;
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{
    RunOrigin, SESSION_SOURCE, SETTING_INVALID, SettingInvalidDetails, SettingLimit, SettingsLayer,
};
use serde_json::{Map, Value};

/// Which of a crawl's Session pools a Session belongs to: the Run's, or
/// the own pool of the Label so named.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PoolKey {
    /// The Run's pool.
    Run,
    /// The pool of the Label so named.
    Label(String),
}

/// The keys under which a Label's setting gives it a pool of its own, each
/// as its path in the Label's nested settings: a whole group (`secrets`,
/// `login`) when any key under it does.
const OWN_POOL_KEYS: [&[&str]; 5] = [
    &["session", "source"],
    &["session", "pool", "sources"],
    &["session", "http_credentials"],
    &["secrets"],
    &["login"],
];

/// The key of a Label's own login step, which gives its pool a login.
const LOGIN: &str = "login";

/// The Labels of a crawl that have a pool of their own, plus any Run-level
/// `session.pool.sources` rotation list (ADRs 0006, 0056 and 0093).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LabelPools {
    labels: BTreeMap<String, OwnPool>,
    run_sources: Vec<SessionSource>,
}

/// Per-Label `session.source` and `session.pool.sources` declarations owned by
/// one Label's Session pool (ADRs 0056 and 0093).
#[derive(Clone, Copy, Debug)]
pub struct OwnSourceEntry<'a> {
    /// The declared Label name.
    pub label: &'a str,
    /// Whether the Label explicitly set `session.source` (including `null` to
    /// clear the Run's source).
    pub source_set: bool,
    /// The Label's parsed `session.source`, if non-null.
    pub source: Option<&'a SessionSource>,
    /// Whether the Label explicitly set `session.pool.sources` (including
    /// `null` or `[]` to clear the Run's rotation list).
    pub sources_set: bool,
    /// The Label's parsed `session.pool.sources` rotation list.
    pub sources: &'a [SessionSource],
}

/// A Label's own pool: the Session source its Sessions open from, `None`
/// for a fresh Session, any `session.pool.sources` rotation list, and the
/// setting that gives them a login, if one does.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OwnPool {
    source: Option<SessionSource>,
    source_set: bool,
    sources: Vec<SessionSource>,
    sources_set: bool,
    login: Option<SettingLimit>,
}

impl LabelPools {
    /// The pools `labels` declares.
    ///
    /// # Errors
    ///
    /// `setting_invalid` for a Label's `session.source` or
    /// `session.pool.sources` that is neither `null` nor valid Session
    /// source(s), or lists a domain below its registrable domain in `domains`.
    pub fn of(labels: &BTreeMap<String, LabelDeclaration>) -> Result<Self, CallError> {
        let mut pools = BTreeMap::new();
        for (name, declaration) in labels {
            if !OWN_POOL_KEYS
                .iter()
                .any(|path| at(&declaration.settings, path).is_some())
            {
                continue;
            }
            let set = at(&declaration.settings, &["session", "source"]);
            let source_set = set.is_some();
            let source = parse_label_source(name, set)?;
            let set_sources = at(&declaration.settings, &["session", "pool", "sources"]);
            let sources_set = set_sources.is_some();
            let sources = parse_label_pool_sources(name, set_sources)?;
            let login = match (set_sources, set, at(&declaration.settings, &[LOGIN])) {
                (Some(value), _, _) if !sources.is_empty() => {
                    Some((SESSION_POOL_SOURCES.name, value))
                }
                (_, Some(value), _) if source.is_some() => Some((SESSION_SOURCE.name, value)),
                (_, _, Some(value)) => Some((LOGIN, value)),
                _ => None,
            }
            .map(|(key, value)| SettingLimit {
                key: key.to_owned(),
                value: value.clone(),
                layer: SettingsLayer::Run,
                origin: Some(RunOrigin::Settings),
            });
            pools.insert(
                name.clone(),
                OwnPool {
                    source,
                    source_set,
                    sources,
                    sources_set,
                    login,
                },
            );
        }
        Ok(Self {
            labels: pools,
            run_sources: Vec::new(),
        })
    }

    /// Attaches the Run's resolved `session.pool.sources` rotation list to the
    /// Run's pool (ADRs 0006 and 0056; issue 1081).
    #[must_use]
    pub fn with_run_sources(mut self, sources: Vec<SessionSource>) -> Self {
        self.run_sources = sources;
        self
    }

    /// The pool the requests of `label` draw from.
    pub fn pool(&self, label: &str) -> PoolKey {
        if self.labels.contains_key(label) {
            PoolKey::Label(label.to_owned())
        } else {
            PoolKey::Run
        }
    }

    /// The Session source the Sessions of `pool` open from: the Label's
    /// own, `Some(None)` opening each fresh, or `None` for the Run's.
    pub fn source(&self, pool: &PoolKey) -> Option<Option<SessionSource>> {
        self.source_at(pool, None)
    }

    /// The Session source the browser Session at `source_ordinal` (0-based
    /// among browser Sessions opened in `pool`) opens from: rotates round-robin
    /// across `session.pool.sources` when configured for that pool, else falls
    /// back to that pool's `session.source` (or `None` to inherit the Run's
    /// default `session.source`). A Label that gets its own pool solely for
    /// `secrets.*`, `session.http_credentials`, or `login` without setting
    /// `session.source` or `session.pool.sources` inherits the Run's sources.
    pub fn source_at(
        &self,
        pool: &PoolKey,
        source_ordinal: Option<u64>,
    ) -> Option<Option<SessionSource>> {
        match pool {
            PoolKey::Run => self.run_source_at(source_ordinal).map(Some),
            PoolKey::Label(label) => {
                let own = self.labels.get(label)?;
                if !own.source_set && !own.sources_set {
                    self.run_source_at(source_ordinal).map(Some)
                } else if own.sources.is_empty() {
                    Some(own.source.clone())
                } else {
                    Some(Some(pick_source(&own.sources, source_ordinal)))
                }
            }
        }
    }

    fn run_source_at(&self, source_ordinal: Option<u64>) -> Option<SessionSource> {
        (!self.run_sources.is_empty()).then(|| pick_source(&self.run_sources, source_ordinal))
    }

    /// Whether `pool` inherits the Run's `session.source` /
    /// `session.pool.sources` (true for `PoolKey::Run`, or for a Label's own
    /// pool that declared neither `session.source` nor `session.pool.sources`).
    #[must_use]
    pub fn inherits_run_source(&self, pool: &PoolKey) -> bool {
        match pool {
            PoolKey::Run => true,
            PoolKey::Label(label) => self
                .labels
                .get(label)
                .is_none_or(|own| !own.source_set && !own.sources_set),
        }
    }

    /// Whether `pool` draws its Sessions from the Run's configured
    /// `session.pool.sources` rotation list.
    #[must_use]
    pub fn uses_run_pool_sources(&self, pool: &PoolKey) -> bool {
        !self.run_sources.is_empty() && self.inherits_run_source(pool)
    }

    /// Every declared Label that explicitly sets `session.source` or
    /// `session.pool.sources`, in Label-name order.
    pub fn own_source_entries(&self) -> impl Iterator<Item = OwnSourceEntry<'_>> {
        self.labels.iter().filter_map(|(name, own)| {
            if !own.source_set && !own.sources_set {
                return None;
            }
            Some(OwnSourceEntry {
                label: name.as_str(),
                source_set: own.source_set,
                source: own.source.as_ref(),
                sources_set: own.sources_set,
                sources: &own.sources,
            })
        })
    }

    /// The setting that gives the Sessions of `pool` a login, a Label's
    /// own `session.pool.sources`, `session.source`, or `login`, which the
    /// Label's layer, the Run, set through the Label's `settings`, its origin
    /// (ADRs 0083 and 0093): `None` for a pool that holds none, and for the
    /// Run's, which the Run's settings say (#2418).
    pub fn login(&self, pool: &PoolKey) -> Option<&SettingLimit> {
        match pool {
            PoolKey::Run => None,
            PoolKey::Label(label) => self.labels.get(label)?.login.as_ref(),
        }
    }

    /// The pools whose Sessions are exempt from rotation, retirement, and
    /// proxy-tier escalation (ADR 0056): those opening from a Profile
    /// directory used in place or a Borrowed browser, given the Run's own
    /// `session.source` (`run_source`).
    #[must_use]
    pub fn exempt_pools(&self, run_source: Option<&SessionSource>) -> BTreeSet<PoolKey> {
        self.matching_pools(run_source, SessionSource::is_exempt_from_pool_rotation)
    }

    /// The pools whose browser Sessions open from a Saved identity (directly
    /// or inherited from the Run's `session.source` / `session.pool.sources`),
    /// so their proxy tier stays pinned to the Run's configured proxy binding
    /// rather than climbing crawl-wide proxy-tier escalation (ADR 0035).
    #[must_use]
    pub fn saved_identity_pools(&self, run_source: Option<&SessionSource>) -> BTreeSet<PoolKey> {
        self.matching_pools(run_source, |source| {
            matches!(source, SessionSource::SavedIdentity { .. })
        })
    }

    fn matching_pools(
        &self,
        run_source: Option<&SessionSource>,
        predicate: fn(&SessionSource) -> bool,
    ) -> BTreeSet<PoolKey> {
        let mut matched = BTreeSet::new();
        let run_matches = if self.run_sources.is_empty() {
            run_source.is_some_and(predicate)
        } else {
            self.run_sources.iter().any(predicate)
        };
        if run_matches {
            matched.insert(PoolKey::Run);
        }
        for (label, own) in &self.labels {
            let label_matches = if !own.source_set && !own.sources_set {
                run_matches
            } else if own.sources.is_empty() {
                own.source.as_ref().is_some_and(predicate)
            } else {
                own.sources.iter().any(predicate)
            };
            if label_matches {
                matched.insert(PoolKey::Label(label.clone()));
            }
        }
        matched
    }
}

fn pick_source(sources: &[SessionSource], source_ordinal: Option<u64>) -> SessionSource {
    let ordinal = usize::try_from(source_ordinal.unwrap_or(0)).unwrap_or(0);
    sources[ordinal % sources.len()].clone()
}

fn parse_label_source(name: &str, set: Option<&Value>) -> Result<Option<SessionSource>, CallError> {
    let Some(value) = set.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let source = serde_json::from_value::<SessionSource>(value.clone()).map_err(|error| {
        invalid_source(
            SESSION_SOURCE.name,
            format!(
                "The Label `{name}` sets `session.source` to {value}, which is no Session source: {error}."
            ),
            error.to_string(),
        )
    })?;
    check_label_source_domains(name, SESSION_SOURCE.name, &source)?;
    Ok(Some(source))
}

fn parse_label_pool_sources(
    name: &str,
    set: Option<&Value>,
) -> Result<Vec<SessionSource>, CallError> {
    let Some(value) = set.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let sources =
        serde_json::from_value::<Vec<SessionSource>>(value.clone()).map_err(|error| {
            invalid_source(
                SESSION_POOL_SOURCES.name,
                format!(
                    "The Label `{name}` sets `session.pool.sources` to {value}, which is no list of Session sources: {error}."
                ),
                error.to_string(),
            )
        })?;
    for source in &sources {
        check_label_source_domains(name, SESSION_POOL_SOURCES.name, source)?;
    }
    if sources.len() > 1
        && let Some(exempt) = sources
            .iter()
            .find(|source| source.is_exempt_from_pool_rotation())
    {
        let reason = format!(
            "`{}` sources (`profile_directory`, `running_browser`, `cdp_url`) are never rotated and cannot be combined with other entries in `{}`",
            exempt.kind(),
            SESSION_POOL_SOURCES.name,
        );
        return Err(invalid_source(
            SESSION_POOL_SOURCES.name,
            format!("The Label `{name}`: {reason}."),
            reason,
        ));
    }
    Ok(sources)
}

fn check_label_source_domains(
    label: &str,
    key_name: &str,
    source: &SessionSource,
) -> Result<(), CallError> {
    check_session_source_for_key(key_name, source, Some(SettingsLayer::Run)).map_err(|error| {
        let message = format!("The Label `{label}`: {error}");
        match error {
            SettingsError::NotRegistrable {
                key,
                layer,
                domain,
                registrable,
            } => below_registrable(message, (&key, layer), &domain, &registrable),
            other => invalid_source(key_name, message, other.to_string()),
        }
    })
}

fn invalid_source(key: &str, message: String, reason: String) -> CallError {
    CallError::new(
        &SETTING_INVALID,
        message,
        &SettingInvalidDetails {
            key: key.to_owned(),
            layer: Some(SettingsLayer::Run),
            reason,
            limit: None,
            fix: None,
        },
    )
}

/// The value at `path` in the nested settings `settings`, if set, accepting
/// both nested tables (`{ "secrets": { "placeholders": … } }`) and dotted keys
/// (`{ "secrets.placeholders": … }`).
fn at<'a>(settings: &'a Map<String, Value>, path: &[&str]) -> Option<&'a Value> {
    if let Some(found) = at_nested(settings, path) {
        return Some(found);
    }
    let dotted = path.join(".");
    if let Some(exact) = settings.get(&dotted) {
        return Some(exact);
    }
    let prefix = format!("{dotted}.");
    settings
        .iter()
        .find(|(key, _)| key.starts_with(&prefix))
        .map(|(_, value)| value)
}

fn at_nested<'a>(settings: &'a Map<String, Value>, path: &[&str]) -> Option<&'a Value> {
    let (last, parents) = path.split_last()?;
    let mut nested = settings;
    for parent in parents {
        nested = nested.get(*parent)?.as_object()?;
    }
    nested.get(*last)
}

#[cfg(test)]
mod tests;
