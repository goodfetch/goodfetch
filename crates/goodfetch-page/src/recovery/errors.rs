//! Login-page error builders and built-in login URL path helpers (ADR 0006).

use goodfetch_engine::CallError;
use goodfetch_protocol::page::{JudgedBy, LOGGED_OUT, LoggedOutDetails, PageResponse};
use goodfetch_protocol::settings::page_check::PageMatch;
use goodfetch_protocol::settings::{
    SESSION_PAGE_CHECK, SETTING_INVALID, SettingInvalidDetails, SettingsLayer,
};

/// The last path segments the built-in detector reads as a login page's,
/// any extension aside.
const LOGIN_SEGMENTS: [&str; 8] = [
    "login",
    "log-in",
    "log_in",
    "logon",
    "signin",
    "sign-in",
    "sign_in",
    "authenticate",
];

/// One compiled matcher of a Page check: URL patterns compiled once when its

/// `logged_out` for the login page `response` answered, judged by `by`.
pub(super) fn logged_out(response: &PageResponse, by: JudgedBy) -> CallError {
    logged_out_with_ladder(&response.url, response.status, by, Vec::new(), None, 0)
}

/// `logged_out` after the recovery ladder finished without restoring the
/// login (ADRs 0006 and 0092; ticket #747).
pub(crate) fn logged_out_with_ladder(
    url: &str,
    status: u16,
    by: JudgedBy,
    steps: Vec<goodfetch_protocol::page::recovery::RecoveryStepRecord>,
    login_error: Option<String>,
    recoveries: u32,
) -> CallError {
    let judged = match by {
        JudgedBy::PageCheck => format!("its Session's Page check, `{}`", SESSION_PAGE_CHECK.name),
        JudgedBy::BuiltIn => {
            "the built-in detector, since the Session declares no Page check".to_owned()
        }
    };
    let summary = if steps.is_empty() {
        String::new()
    } else {
        let listed: Vec<String> = steps
            .iter()
            .map(|step| format!("{}: {}", step.step.as_str(), step.reason))
            .collect();
        format!(" Recovery steps: {}.", listed.join("; "))
    };
    CallError::new(
        &LOGGED_OUT,
        format!(
            "The page `{url}`, answered with {status}, is a login page, judged by {judged}: the Session's login is lost.{summary} Log in again on this page, or open the Session from a source that holds the login."
        ),
        &LoggedOutDetails {
            url: url.to_owned(),
            status,
            judged_by: by,
            steps,
            login_error,
            recoveries,
        },
    )
}

/// `setting_invalid` for `matcher`, a selector or an expression the
/// document refused, set in `layer`.
pub(super) fn refused(matcher: &PageMatch, layer: SettingsLayer) -> CallError {
    let reason = format!(
        "the page match {} is no selector or expression a document takes",
        serde_json::to_string(matcher).unwrap_or_default()
    );
    CallError::new(
        &SETTING_INVALID,
        format!(
            "`{}` is invalid in {}: {reason}.",
            SESSION_PAGE_CHECK.name,
            layer.as_str()
        ),
        &SettingInvalidDetails {
            key: SESSION_PAGE_CHECK.name.to_owned(),
            layer: Some(layer),
            reason,
            limit: None,
            fix: None,
        },
    )
}

/// Whether a navigation requested for `requested` and arriving at `reached`
/// redirected onto a login path, per ADR 0006's built-in login detector.
#[must_use]
pub fn is_login_redirect(requested: &str, reached: &str) -> bool {
    login_path(reached) && !same_document(requested, reached)
}

/// Whether `url`'s last path segment, any extension aside, is a login page's
/// (ADR 0006).
pub fn is_login_path(url: &str) -> bool {
    login_path(url)
}

/// Whether `url`'s last path segment, any extension aside, is a login
/// page's.
pub(super) fn login_path(url: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    let last = url
        .path()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let stem = last.split('.').next().unwrap_or_default();
    LOGIN_SEGMENTS
        .iter()
        .any(|segment| stem.eq_ignore_ascii_case(segment))
}

/// Whether `requested` and `reached` name one document, their fragments
/// aside.
pub(super) fn same_document(requested: &str, reached: &str) -> bool {
    match (url::Url::parse(requested), url::Url::parse(reached)) {
        (Ok(mut requested), Ok(mut reached)) => {
            requested.set_fragment(None);
            reached.set_fragment(None);
            requested == reached
        }
        _ => requested == reached,
    }
}
