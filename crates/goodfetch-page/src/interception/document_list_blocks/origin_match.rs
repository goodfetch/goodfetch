//! Pure URL, `Origin`, and `Referer` matching helpers and bounded departing
//! document URL history for [`super::DocumentListBlocks`].

use std::collections::VecDeque;
use std::sync::Arc;

/// Bounded history of departing top-level document URLs retained across rapid
/// multi-hop navigations (STYLE.md: every buffer is bounded).
const MAX_DEPARTING_URLS: usize = 16;

/// Bounded history of departing top-level document URLs used to reject late
/// `pagehide`/`visibilitychange` requests from earlier documents.
#[derive(Default)]
pub(super) struct DepartingUrls {
    urls: VecDeque<Arc<str>>,
}

impl DepartingUrls {
    pub(super) fn push(&mut self, url: Arc<str>) {
        if url.is_empty() || url.as_ref() == "about:blank" {
            return;
        }
        if let Some(pos) = self
            .urls
            .iter()
            .position(|existing| urls_equal_ignoring_fragment(existing, &url))
        {
            self.urls.remove(pos);
        } else if self.urls.len() >= MAX_DEPARTING_URLS {
            self.urls.pop_front();
        }
        self.urls.push_back(url);
    }

    pub(super) fn origin_matches_cross_origin(
        &self,
        origin_hdr: &str,
        committed_url: &str,
    ) -> bool {
        let Some(header_origin) = url_origin(origin_hdr) else {
            return false;
        };
        url_origin(committed_url).as_ref() != Some(&header_origin)
            && self
                .urls
                .iter()
                .any(|dep| url_origin(dep).as_ref() == Some(&header_origin))
    }

    pub(super) fn referer_matches_any(
        &self,
        referer: &str,
        committed_url: &str,
        target_url: &str,
    ) -> bool {
        self.urls.iter().any(|departing| {
            referer_matches_departing(referer, departing, committed_url, target_url)
        })
    }

    pub(super) fn referer_unambiguously_matches_document(
        &self,
        referer: &str,
        doc_url: &str,
        target_url: &str,
    ) -> bool {
        if urls_equal_ignoring_fragment(referer, doc_url) {
            return !self
                .urls
                .iter()
                .any(|dep| urls_equal_ignoring_fragment(dep, doc_url));
        }
        if is_origin_only_referer(referer)
            && let (Some(r), Some(d)) = (url_origin(referer), url_origin(doc_url))
            && r == d
            && url_origin(target_url).as_ref() != Some(&d)
        {
            return !self
                .urls
                .iter()
                .any(|dep| url_origin(dep).as_ref() == Some(&d));
        }
        false
    }

    pub(super) fn has_same_origin_as(
        &self,
        pending_url: &str,
        committed_url: Option<&str>,
    ) -> bool {
        let Some(pending_origin) = url_origin(pending_url) else {
            return false;
        };
        if committed_url
            .and_then(url_origin)
            .is_some_and(|origin| origin == pending_origin)
        {
            return true;
        }
        self.urls
            .iter()
            .any(|dep| url_origin(dep).is_some_and(|origin| origin == pending_origin))
    }
}

fn strip_fragment(url: &str) -> &str {
    url.split_once('#').map_or(url, |(base, _)| base)
}

pub(super) fn urls_equal_ignoring_fragment(a: &str, b: &str) -> bool {
    let a_base = strip_fragment(a);
    let b_base = strip_fragment(b);
    if a_base == b_base {
        return true;
    }
    let (Ok(mut parsed_a), Ok(mut parsed_b)) = (url::Url::parse(a_base), url::Url::parse(b_base))
    else {
        return false;
    };
    parsed_a.set_fragment(None);
    parsed_b.set_fragment(None);
    parsed_a.as_str() == parsed_b.as_str()
}

fn url_origin(url: &str) -> Option<url::Origin> {
    let parsed = url::Url::parse(url).ok()?;
    let origin = parsed.origin();
    origin.is_tuple().then_some(origin)
}

pub(super) fn is_origin_only_referer(ref_url: &str) -> bool {
    url::Url::parse(ref_url).is_ok_and(|parsed| {
        parsed.path() == "/" && parsed.query().is_none() && parsed.fragment().is_none()
    })
}

/// Whether `referer` identifies `departing` rather than `current_url`:
/// - on cross-origin navigations (including opaque `current_url` such as
///   `about:blank`, `data:`, or `chrome-error://`), any referer with the
///   departing origin;
/// - on same-origin navigations to a different path/query, an exact match with
///   `departing`, excluding the ambiguous origin-root `/` referer sent on
///   cross-origin subresources of `current_url` under
///   `strict-origin-when-cross-origin`.
fn referer_matches_departing(
    referer: &str,
    departing: &str,
    current_url: &str,
    target_url: &str,
) -> bool {
    if urls_equal_ignoring_fragment(departing, current_url) {
        return false;
    }
    let referer_origin = url_origin(referer);
    let departing_origin = url_origin(departing);
    let current_origin = url_origin(current_url);
    if let (Some(r), Some(d)) = (&referer_origin, &departing_origin)
        && current_origin.as_ref() != Some(d)
        && r == d
    {
        return true;
    }
    if urls_equal_ignoring_fragment(referer, departing) {
        let ambiguous_cross_origin_root = is_origin_only_referer(referer)
            && current_origin.is_some()
            && url_origin(target_url) != current_origin;
        return !ambiguous_cross_origin_root;
    }
    false
}

/// Whether `referer` positively matches `current_url` (exact URL ignoring
/// fragment, or origin-only referer for a cross-origin subresource).
pub(super) fn referer_matches_document(referer: &str, current_url: &str, target_url: &str) -> bool {
    if urls_equal_ignoring_fragment(referer, current_url) {
        return true;
    }
    if is_origin_only_referer(referer)
        && let (Some(r), Some(c)) = (url_origin(referer), url_origin(current_url))
        && r == c
        && url_origin(target_url).as_ref() != Some(&c)
    {
        return true;
    }
    false
}
