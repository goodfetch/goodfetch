//! The scopes a program's code sets each Setting at (ADR 0083): one
//! `settings` option on `connect()`, starting a Run, declaring a crawl's
//! Label, opening a Session and opening a page, each taking the settings
//! that apply within it. The catalog records each setting's scopes from
//! this rule, the SDKs type each scope's option from the catalog, and the
//! engine refuses a scope's own setting outside its scopes with
//! `setting_not_applicable`, as the scope opens.

use crate::browser_cache::BROWSER_EXECUTABLE_PATH;
use crate::catalog::SettingScope::{Connection, Label, Page, Run, Session};
use crate::catalog::{Authority, Setting, SettingScope};
use crate::daemon::{ADVERTISE_URL, TLS_CERT_FILE, TLS_KEY_FILE, TLS_UPSTREAM};
use crate::egress::{
    EGRESS_LOCAL_ADDRESSES, EGRESS_ROTATION_BLOCK_IPV4, EGRESS_ROTATION_BLOCK_IPV6,
};
use crate::foxhound::continuous::{
    REVISIT_CHANGE_CHECK, REVISIT_GONE_AFTER, REVISIT_ON_ERROR, REVISIT_ON_UNCHANGED,
    REVISIT_POLICY, REVISIT_SITE_HINTS_CACHE_CONTROL, REVISIT_SITE_HINTS_CHANGEFREQ,
    REVISIT_SITE_HINTS_EXPIRES, REVISIT_SITE_HINTS_LASTMOD, REVISIT_SITE_HINTS_PRIORITY,
    REVISIT_SITE_HINTS_RETRY_AFTER,
};
use crate::foxhound::crawl::{
    CRAWL_CONTENT_TYPES, CRAWL_FEED_DATASET, CRAWL_FEED_NODE_SELECTOR, CRAWL_HANDLE_STATUSES,
    CRAWL_RETRY_HANDLER_FAILED,
};
use crate::foxhound::fetch::{
    FETCH_ENCODING, FETCH_HTTP_FROM, FETCH_KEPT_RESPONSES_MAX_SIZE, FETCH_KEPT_RESPONSES_URLS,
    FETCH_TIER,
};
use crate::foxhound::frontier::{CRAWL_KEEP_URL_FRAGMENT, CRAWL_TRAP_LINKS_AVOID};
use crate::foxhound::session_pool::SESSION_POOL_SOURCES;
use crate::live_view::{CONTROL_IDLE_RELEASE, CONTROL_IDLE_WARNING, CONTROL_REQUEST_TIMEOUT};
use crate::page::access_mode::{BROWSER_ACCESS_MODE, IDENTIFIED_ITEMS, STEALTH_ITEMS};
use crate::page::attended::{SESSION_ATTENDED, SESSION_ATTENDED_UNWATCHED_STOP};
use crate::page::emulation::EMULATION_SETTINGS;
use crate::page::{
    ACTION_FORCE, BROWSER_BLOCK_RESOURCES, BROWSER_HEADLESS, BROWSER_SERVICE_WORKERS,
    CONTENT_EXTRACTOR, LIVE_VIEW_HIDING, LOCATOR_TEST_ID_ATTRIBUTE,
};
use crate::secrets::code_sources::CODE_SOURCES;
use crate::secrets::placeholders::SECRETS_PLACEHOLDERS;
use crate::settings::{
    CONSENT_GPC, FILTER_LISTS_ADS, FILTER_LISTS_ANNOYANCES, FILTER_LISTS_FIRST_PARTY_SCRIPTS,
    FILTER_LISTS_TRACKERS, SESSION_HTTP_CREDENTIALS, SESSION_PAGE_CHECK, SESSION_RECOVERY_AGENT,
    SESSION_RECOVERY_HUMAN_PAUSE, SESSION_RECOVERY_REFRESH, SESSION_SOURCE, TIMEOUT_CHALLENGE,
    TIMEOUT_CHALLENGE_WAIT, TIMEOUT_HOOK, TIMEOUT_RUN,
};
use crate::tls::{TLS_CLIENT_CERTIFICATES, TLS_TRUSTED_CAS};

/// What starts the `proxy.*` keys, which a Session chooses as it opens.
const PROXY_PREFIX: &str = "proxy.";

/// The settings a Session's own `settings` set beside its Run's, besides
/// what it keeps for its life ([`fixed_for_the_session`]): the Clean-up
/// rules' choices, Global Privacy Control (`consent.gpc`, ADR 0048),
/// whether its sites' service workers run, whether its Live
/// view hides, its page check (ADR 0121) and its Secret placeholders'
/// bindings, so that each Session logs in to its own account (ADR 0092).
const SESSION_SETTINGS: [&Setting; 21] = [
    &FILTER_LISTS_ADS,
    &FILTER_LISTS_TRACKERS,
    &FILTER_LISTS_ANNOYANCES,
    &FILTER_LISTS_FIRST_PARTY_SCRIPTS,
    &CONSENT_GPC,
    &BROWSER_BLOCK_RESOURCES,
    &BROWSER_SERVICE_WORKERS,
    &LIVE_VIEW_HIDING,
    &CONTROL_IDLE_WARNING,
    &CONTROL_IDLE_RELEASE,
    &CONTROL_REQUEST_TIMEOUT,
    &SESSION_ATTENDED_UNWATCHED_STOP,
    &SESSION_PAGE_CHECK,
    &SESSION_HTTP_CREDENTIALS,
    &SESSION_RECOVERY_HUMAN_PAUSE,
    &SESSION_RECOVERY_REFRESH,
    &SESSION_RECOVERY_AGENT,
    &TIMEOUT_CHALLENGE_WAIT,
    &TIMEOUT_CHALLENGE,
    &SECRETS_PLACEHOLDERS,
    &CODE_SOURCES,
];

/// The settings a crawl's Label sets over its Run's for its requests (ADR
/// 0093): its fetch tier, where its HTTP leaves from, its encoding, the
/// responses it keeps for its handler, the content types it takes, whether
/// it keeps its URLs' fragments (ADR 0120), whether a failed handler is
/// tried again, its main-content step, its Hooks' time, its page check,
/// its HTTP credentials, its Secret placeholders' bindings (ADR 0092) and
/// its Session source, each of the last three giving it a Session pool of
/// its own. A Label is refused every other key: the Run's proxy, Politeness
/// and bounds always, and the rest of ADR 0093's Label settings until this
/// engine applies them (issue 1472).
pub const LABEL_SETTINGS: [&Setting; 30] = [
    &FETCH_TIER,
    &FETCH_HTTP_FROM,
    &FETCH_ENCODING,
    &FETCH_KEPT_RESPONSES_URLS,
    &FETCH_KEPT_RESPONSES_MAX_SIZE,
    &CRAWL_CONTENT_TYPES,
    &CRAWL_FEED_DATASET,
    &CRAWL_FEED_NODE_SELECTOR,
    &CRAWL_HANDLE_STATUSES,
    &CRAWL_KEEP_URL_FRAGMENT,
    &CRAWL_TRAP_LINKS_AVOID,
    &CRAWL_RETRY_HANDLER_FAILED,
    &REVISIT_POLICY,
    &REVISIT_CHANGE_CHECK,
    &REVISIT_ON_UNCHANGED,
    &REVISIT_ON_ERROR,
    &REVISIT_GONE_AFTER,
    &REVISIT_SITE_HINTS_CACHE_CONTROL,
    &REVISIT_SITE_HINTS_EXPIRES,
    &REVISIT_SITE_HINTS_RETRY_AFTER,
    &REVISIT_SITE_HINTS_CHANGEFREQ,
    &REVISIT_SITE_HINTS_PRIORITY,
    &REVISIT_SITE_HINTS_LASTMOD,
    &CONTENT_EXTRACTOR,
    &TIMEOUT_HOOK,
    &SESSION_PAGE_CHECK,
    &SESSION_HTTP_CREDENTIALS,
    &SESSION_SOURCE,
    &SESSION_POOL_SOURCES,
    &SECRETS_PLACEHOLDERS,
];

/// The scopes whose own `settings` may set `setting`, outermost first:
/// none for a setting only configuration or an Operator policy sets, the
/// connection alone for `timeout.run`, which starting a Run takes as its
/// `timeout` (ADR 0080), the connection and a Run for `session.source`,
/// which opening a Session takes as its `source` (ADR 0092), down to the
/// Session for what a Session sets for itself, and down to the page for
/// the content extractor, `locator.test_id_attribute` and `action.force`;
/// the connection and a Run for the rest. A crawl's Label also sets
/// [`LABEL_SETTINGS`].
pub fn of(setting: &Setting) -> &'static [SettingScope] {
    let name = setting.name;
    let label = label_sets(name);
    if !set_by_code(setting.authority) {
        &[]
    } else if name == TIMEOUT_RUN.name || matches!(setting.authority, Authority::ConnectionAlone) {
        &[Connection]
    } else if name == CONTENT_EXTRACTOR.name {
        &[Connection, Run, Label, Session, Page]
    } else if name == LOCATOR_TEST_ID_ATTRIBUTE.name || name == ACTION_FORCE.name {
        &[Connection, Run, Session, Page]
    } else if SESSION_SETTINGS.iter().any(|setting| setting.name == name)
        || fixed_for_the_session(name)
    {
        if label {
            &[Connection, Run, Label, Session]
        } else {
            &[Connection, Run, Session]
        }
    } else if label {
        &[Connection, Run, Label]
    } else {
        &[Connection, Run]
    }
}

/// The machine-specific settings a Group member's scope may set (ADRs 0028,
/// 0055 and 0056; #1617): local addresses and their rotation blocks, TLS
/// files, and browser executable and profile paths. Any other key set at
/// `[group_member.<name>]` is refused with `setting_not_applicable`.
pub const GROUP_MEMBER_SETTINGS: [&Setting; 12] = [
    &EGRESS_LOCAL_ADDRESSES,
    &EGRESS_ROTATION_BLOCK_IPV4,
    &EGRESS_ROTATION_BLOCK_IPV6,
    &TLS_CERT_FILE,
    &TLS_KEY_FILE,
    &TLS_UPSTREAM,
    &TLS_TRUSTED_CAS,
    &TLS_CLIENT_CERTIFICATES,
    &BROWSER_EXECUTABLE_PATH,
    &SESSION_SOURCE,
    &SESSION_POOL_SOURCES,
    &ADVERTISE_URL,
];

/// Whether the group-member scope may set the setting `key` names (ADRs
/// 0028 and 0055; #1617).
pub fn group_member_sets(key: &str) -> bool {
    GROUP_MEMBER_SETTINGS
        .iter()
        .any(|setting| setting.name == key)
}

/// Whether a crawl's Label sets the setting `key` names (ADR 0093).
pub fn label_sets(key: &str) -> bool {
    LABEL_SETTINGS.iter().any(|setting| setting.name == key)
}

/// Whether the key `name` is one of what a Session keeps for its life,
/// which only its opening sets (ADRs 0021, 0044 and 0083; pitfall S05): its
/// Access mode, an item of its Identity profile, its signing key and key
/// directory, its device emulation and network throttling, its proxy, or its
/// local addresses (`egress.local_addresses`).
pub fn fixed_for_the_session(name: &str) -> bool {
    name == BROWSER_ACCESS_MODE.name
        || name == BROWSER_HEADLESS.name
        || name == SESSION_ATTENDED.name
        || name == EGRESS_LOCAL_ADDRESSES.name
        || STEALTH_ITEMS.iter().any(|item| item.name == name)
        || IDENTIFIED_ITEMS.iter().any(|item| item.name == name)
        || EMULATION_SETTINGS.iter().any(|item| item.name == name)
        || name.starts_with(PROXY_PREFIX)
}

/// Whether a program's own code may set a setting of `authority` at all,
/// rather than only configuration, an Operator policy or nothing.
fn set_by_code(authority: Authority) -> bool {
    match authority {
        Authority::Configuration
        | Authority::ConfigurationProjectLimited(_)
        | Authority::OperatorPolicy
        | Authority::OperatorPolicyAlone
        | Authority::Machine
        | Authority::ProjectFileAlone
        | Authority::Fixed => false,
        Authority::Every
        | Authority::Narrowed
        | Authority::ConnectionAlone
        | Authority::ConfigurationExcept(_)
        | Authority::NotByRecipe
        | Authority::NotByRecipeOrModel
        | Authority::NotByModel
        | Authority::NotByModelRecipeAllowedBy(_)
        | Authority::HostsNarrowedByRecipeOrModel(_)
        | Authority::NotWeakenedByRecipeOrModel
        | Authority::NotWeakenedByModel(_) => true,
    }
}

#[cfg(test)]
mod tests;
