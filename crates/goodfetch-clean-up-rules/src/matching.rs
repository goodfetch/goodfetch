//! What the interception does with one request (ADRs 0047 and 0117): the
//! never-block list first, then each Filter list that is on, then
//! `browser.block_resources`. A request a Filter list blocks fails as
//! `BlockedByClient`, or, when its rule names a stand-in the alias table
//! has, is answered with that stand-in.

use crate::list::{LISTS, List, ListSet};
use crate::never_block::NeverBlock;
use crate::rules::FilterLists;

/// The kind of resource a request loads, as the browser names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ResourceKind {
    /// A top-level document.
    Document,
    /// A frame's document.
    Subdocument,
    Stylesheet,
    Script,
    Image,
    Font,
    Media,
    /// An `XMLHttpRequest` or a `fetch()`.
    Xhr,
    WebSocket,
    /// A beacon or a hyperlink's ping.
    Ping,
    /// An `<object>` or `<embed>`.
    Object,
    /// A Content Security Policy report.
    CspReport,
    /// Anything else, such as a manifest or a prefetch.
    Other,
}

impl ResourceKind {
    /// The name `adblock`'s matching takes.
    fn adblock_name(self) -> &'static str {
        match self {
            Self::Document => "document",
            Self::Subdocument => "subdocument",
            Self::Stylesheet => "stylesheet",
            Self::Script => "script",
            Self::Image => "image",
            Self::Font => "font",
            Self::Media => "media",
            Self::Xhr => "xmlhttprequest",
            Self::WebSocket => "websocket",
            Self::Ping => "ping",
            Self::Object => "object",
            Self::CspReport => "csp_report",
            Self::Other => "other",
        }
    }
}

/// One request as the interception holds it.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    /// Its URL, as the last route sent it on.
    pub url: &'a str,
    /// The URL of the document that sent it: the request's own for a
    /// top-level document.
    pub source_url: &'a str,
    /// What it loads.
    pub kind: ResourceKind,
    /// Its method, such as `GET`.
    pub method: &'a str,
}

/// What a Session's settings choose (ADRs 0047 and 0117): which Filter
/// lists are on, whether a site's own scripts pass them, and which
/// resource kinds `browser.block_resources` blocks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is one boolean setting of `filter_lists.*`, set apart"
)]
pub struct Choices {
    /// `filter_lists.ads`.
    pub ads: bool,
    /// `filter_lists.trackers`.
    pub trackers: bool,
    /// `filter_lists.annoyances`.
    pub annoyances: bool,
    /// `filter_lists.extra` is non-empty for this Run.
    pub extra: bool,
    /// `filter_lists.first_party_scripts`: a script of the document's own
    /// site passes every Filter list.
    pub first_party_scripts: bool,
    /// `browser.block_resources`.
    pub block_resources: Vec<ResourceKind>,
}

impl Choices {
    /// Whether any Filter list is on, so that the embedded lists are needed.
    pub fn needs_lists(&self) -> bool {
        self.ads || self.trackers || self.annoyances || self.extra
    }

    /// The Filter lists it turns on.
    pub(crate) fn lists(&self) -> ListSet {
        let built_in = LISTS
            .into_iter()
            .zip([self.ads, self.trackers, self.annoyances])
            .filter(|(_, on)| *on)
            .fold(ListSet::default(), |set, (list, _)| set.with(list));
        if self.extra {
            built_in.with(List::Extra)
        } else {
            built_in
        }
    }

    /// Whether any request may be blocked at all.
    pub fn blocks_anything(&self) -> bool {
        self.needs_lists() || !self.block_resources.is_empty()
    }
}

/// What the interception does with a request.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Verdict {
    /// It goes on: nothing blocks it.
    Allowed,
    /// It goes on by the never-block list, whatever the Filter lists and
    /// `browser.block_resources` say.
    NeverBlocked,
    /// A Filter list blocks it: it fails as `BlockedByClient`.
    Blocked(List),
    /// A Filter list answers it with a stand-in.
    StandIn {
        /// The list whose rule named it.
        list: List,
        /// Its media type.
        mime: String,
        /// Its body, in Base64.
        body: String,
    },
    /// `browser.block_resources` blocks its kind: it fails as
    /// `BlockedByClient`.
    ResourceBlocked,
}

impl Verdict {
    /// Whether the request goes on to the network.
    pub fn sends_on(&self) -> bool {
        matches!(self, Self::Allowed | Self::NeverBlocked)
    }
}

/// What the interception does with `request` under `choices`: the
/// never-block list first, then each Filter list that is on (`lists`, which
/// the caller loaded when [`Choices::needs_lists`]), then
/// `browser.block_resources`. A request `adblock` cannot read, such as a
/// `data:` URL, goes on.
pub fn judge(
    request: &Request<'_>,
    never_block: &NeverBlock,
    lists: Option<&FilterLists>,
    choices: &Choices,
) -> Verdict {
    if !choices.blocks_anything() {
        return Verdict::Allowed;
    }
    let Ok(read) = adblock::request::Request::new(
        request.url,
        request.source_url,
        request.kind.adblock_name(),
        request.method,
    ) else {
        return Verdict::Allowed;
    };
    if never_block.names(&read) {
        return Verdict::NeverBlocked;
    }
    let own_script =
        choices.first_party_scripts && request.kind == ResourceKind::Script && !read.is_third_party;
    if let Some(lists) = lists
        && !own_script
    {
        for (list, engine) in lists.on(choices.lists()) {
            let result = engine.check_network_request(&read);
            if !result.should_block() {
                continue;
            }
            return match result.redirect.as_deref().and_then(data_url) {
                Some((mime, body)) => Verdict::StandIn {
                    list,
                    mime: mime.to_owned(),
                    body: body.to_owned(),
                },
                None => Verdict::Blocked(list),
            };
        }
    }
    if choices.block_resources.contains(&request.kind) {
        return Verdict::ResourceBlocked;
    }
    Verdict::Allowed
}

/// The media type and Base64 body of a `data:<mime>;base64,<body>` URL, as
/// `adblock` gives a stand-in.
fn data_url(url: &str) -> Option<(&str, &str)> {
    let (mime, body) = url.strip_prefix("data:")?.split_once(";base64,")?;
    Some((mime, body))
}

/// Hosts of paywall vendors whose overlay scripts the Clean-up rules know as
/// Wall scripts (ADRs 0047 and 0052): on `wall_domains`, blocking these
/// scripts never turns blocking off for a Label.
const WALL_SCRIPT_HOSTS: &[&str] = &[
    "piano.io",
    "tinypass.com",
    "poool.fr",
    "poool.tech",
    "zephr.com",
    "pelcro.com",
    "steadyhq.com",
];

/// Whether a blocked request of `kind` to `url` is a known Wall vendor's
/// script (ADRs 0047 and 0052).
#[must_use]
pub fn is_wall_script(url: &str, kind: ResourceKind) -> bool {
    if kind != ResourceKind::Script {
        return false;
    }
    let Some(host) = url_host(url) else {
        return false;
    };
    let host = host.trim_end_matches('.');
    WALL_SCRIPT_HOSTS.iter().any(|vendor| {
        host.eq_ignore_ascii_case(vendor)
            || (host.len() > vendor.len()
                && host.as_bytes()[host.len() - vendor.len() - 1] == b'.'
                && host[host.len() - vendor.len()..].eq_ignore_ascii_case(vendor))
    })
}

/// The host part of an `http:` or `https:` URL, without userinfo or port.
fn url_host(url: &str) -> Option<&str> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    if host_port.starts_with('[') {
        return None;
    }
    let host = host_port.split(':').next()?;
    (!host.is_empty()).then_some(host)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::{ResourceKind, is_wall_script};

    #[rstest]
    #[case::tinypass_script(
        "https://cdn.tinypass.com/api/tinypass.min.js",
        ResourceKind::Script,
        true
    )]
    #[case::piano_apex("https://piano.io/api/x.js", ResourceKind::Script, true)]
    #[case::piano_upper("HTTPS://CDN.PIANO.IO:443/api/x.js", ResourceKind::Script, true)]
    #[case::poool_script("https://assets.poool.fr/access.min.js", ResourceKind::Script, true)]
    #[case::zephr_script(
        "https://cdn.zephr.com/zephr-browser/1.0/zephr.js",
        ResourceKind::Script,
        true
    )]
    #[case::pelcro_script("https://js.pelcro.com/sdk/main.min.js", ResourceKind::Script, true)]
    #[case::steady_script(
        "https://steadyhq.com/widget_loader/abc.js",
        ResourceKind::Script,
        true
    )]
    #[case::non_script_on_vendor("https://cdn.piano.io/logo.png", ResourceKind::Image, false)]
    #[case::lookalike_domain("https://evilpiano.io/api/x.js", ResourceKind::Script, false)]
    #[case::ordinary_ad_script(
        "http://clean-up.test/js/ads.bundle.js",
        ResourceKind::Script,
        false
    )]
    fn classifies_wall_scripts(
        #[case] url: &str,
        #[case] kind: ResourceKind,
        #[case] expected: bool,
    ) {
        assert_eq!(is_wall_script(url, kind), expected);
    }
}
