//! The AI-use signals a site declares, judged against the Run's Purpose
//! (ADRs 0016, 0045, 0086 and 0093). A Purpose of `search` is no
//! declaration to judge them against (ADR 0086).
//!
//! Those a crawl request's response carries ([`UseSignals`]): W3C
//! `TDMRep`'s `tdm-reservation` (`0` or `1`), as a header or as its
//! document's `<meta name="tdm-reservation">`, which reserves the text and
//! data mining rights of the page when `1` (refusing every Purpose but
//! `search`) and overrides lower-precedence sources when `0`
//! (`HTTP > <meta> > /.well-known/tdmrep.json`); IETF aipref's
//! `Content-Usage` header (`draft-ietf-aipref-vocab-08`, strict RFC 9651
//! lowercase dictionary keys each `y` or `n`), where a narrower category's
//! preference wins over the broader one it falls under (`train-ai` under
//! `ai-use`) and HTTP overrides `robots.txt` `Content-Usage:`; and the RSL
//! license a `Link` header or `<link>` element of type `application/rsl+xml`
//! and relation `license` names, which [`ParsedRsl::refusing`] judges once it
//! is fetched.
//!
//! Those a host declares before any request is sent: the `Content-Signal`
//! lines of the robots.txt groups that apply ([`content_signals_refusing`],
//! Cloudflare's Content Signals Policy: `ai-input` and `ai-train` each `yes`
//! or `no`, and `use=immediate|reference|full`), and `TDMRep`'s
//! [`TDMREP_FILE`], whose first rule whose location matches the request's
//! path decides ([`ParsedTdmRep::reservation_for`]). [`SignalFiles`] keeps a
//! Run's parsed signal files, one fetch and one parse per URL.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use aho_corasick::AhoCorasick;
use goodfetch_counted_work::ParsedHtml;
use goodfetch_engine::response_limits::{JsonFailure, LimitExceeded, Limits, parse_json};
use goodfetch_engine::robots_txt;
use goodfetch_protocol::site_preferences::PURPOSE_VALUES;
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use tokio::sync::OnceCell;

use crate::sync::AsyncMutex as Mutex;
use url::Url;

use crate::headers::Headers;

/// The path of `TDMRep`'s well-known file on an origin.
pub(crate) const TDMREP_FILE: &str = "/.well-known/tdmrep.json";

/// The media type of an RSL license.
const RSL_TYPE: &str = "application/rsl+xml";

// One Purpose per choice of `site_preferences.purpose`.
const _: () = assert!(PURPOSE_VALUES.len() == Purpose::ALL.len());

/// What a run declares its results are for (`site_preferences.purpose`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// The default, which no signal is judged against.
    Search,
    /// Input to an AI model.
    AiInput,
    /// Training an AI model.
    AiTrain,
    /// Plain collection: text and data mining.
    Collect,
}

impl Purpose {
    /// Every Purpose, in the order the setting's choices list them
    /// ([`PURPOSE_VALUES`]).
    const ALL: [Self; 4] = [Self::Search, Self::AiInput, Self::AiTrain, Self::Collect];

    /// The Purpose `site_preferences.purpose` names, as its choices spell
    /// them.
    pub(crate) fn named(name: &str) -> Option<Self> {
        let at = PURPOSE_VALUES.iter().position(|value| *value == name)?;
        Self::ALL.get(at).copied()
    }

    /// The aipref categories that govern the Purpose, the narrowest first
    /// (`draft-ietf-aipref-vocab-08`). `Purpose::Search` is never refused
    /// (ADR 0086) and `Purpose::Collect` is governed by `TDMRep` and RSL `all`.
    fn categories(self) -> &'static [&'static str] {
        match self {
            Self::AiInput => &["ai-use"],
            Self::AiTrain => &["train-ai", "ai-use"],
            Self::Search | Self::Collect => &[],
        }
    }

    /// The Content Signal that governs the Purpose; `collect` has none.
    fn content_signal(self) -> Option<&'static str> {
        match self {
            Self::AiInput => Some("ai-input"),
            Self::AiTrain => Some("ai-train"),
            Self::Search | Self::Collect => None,
        }
    }

    /// The RSL usage tokens that cover the Purpose (RSL 1.0's `usage`).
    fn rsl_usages(self) -> &'static [&'static str] {
        match self {
            Self::Search => &[],
            Self::AiInput => &["ai-input", "ai-index", "ai-all", "all"],
            Self::AiTrain => &["ai-train", "ai-all", "all"],
            Self::Collect => &["all"],
        }
    }
}

/// The three-state `TDMRep` reservation value declared by an HTTP
/// `tdm-reservation` header, an HTML `<meta name="tdm-reservation">` element,
/// or an origin `/.well-known/tdmrep.json` rule.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TdmReservation {
    /// No valid `0` or `1` reservation was stated.
    #[default]
    Unset,
    /// Explicitly reserved (`1`).
    Reserved,
    /// Explicitly not reserved (`0`), overriding lower-precedence sources.
    NotReserved,
}

/// The AI-use signals of one response: its headers and, read with
/// [`UseSignals::with_markup_read`], its document's markup.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UseSignals {
    /// What `TDMRep`'s HTTP `tdm-reservation` header says of the response.
    header_tdm: TdmReservation,
    /// What `TDMRep`'s HTML `<meta name="tdm-reservation">` says of the
    /// document.
    meta_tdm: TdmReservation,
    /// aipref's `Content-Usage` preferences, by category: `true` for `y`.
    usage: Vec<(String, bool)>,
    /// The RSL license its `Link` header names, as written.
    license_header: Option<String>,
    /// The RSL license its `Link` header, else its document's `<link>`,
    /// names, resolved by [`UseSignals::with_markup_read`].
    license: Option<Url>,
}

impl UseSignals {
    /// The signals `headers` carry; a value it cannot read says nothing.
    pub fn of(headers: &Headers) -> Self {
        Self::of_pairs(headers.as_pairs())
    }

    /// The signals raw `(name, value)` header pairs carry without allocating a
    /// [`Headers`] list (Shared path `C4`; issue 1730).
    pub fn of_pairs(headers: &[(String, String)]) -> Self {
        let mut signals = Self::default();
        for (name, value) in headers {
            if name.eq_ignore_ascii_case("tdm-reservation") {
                match value.trim() {
                    "1" => signals.header_tdm = TdmReservation::Reserved,
                    "0" => signals.header_tdm = TdmReservation::NotReserved,
                    _ => {}
                }
            } else if name.eq_ignore_ascii_case("content-usage") {
                for (category, allowed) in robots_txt::parse_content_usage_dictionary(value) {
                    if let Some(existing) = signals.usage.iter_mut().find(|(k, _)| *k == category) {
                        existing.1 = allowed;
                    } else {
                        signals.usage.push((category, allowed));
                    }
                }
            } else if name.eq_ignore_ascii_case("link") && signals.license_header.is_none() {
                signals.license_header = rsl_link(value).map(str::to_owned);
            }
        }
        signals
    }

    /// [`UntouchedReaders::markup_use_signals`](crate::UntouchedReaders)
    /// of `html`, whose untouched tree `document` its caller parsed once,
    /// read with `readers`.
    #[must_use]
    pub(crate) fn with_tree(
        self,
        html: &str,
        document: &ParsedHtml,
        url: &Url,
        readers: &SignalReaders,
    ) -> Self {
        // Most documents name neither; their tree is not read for them.
        if !names_signals(html) {
            return self.with_header_license(url);
        }
        let tdm_reservation = document
            .select_matcher(&readers.meta)
            .nodes()
            .iter()
            .find_map(|meta| {
                tdm_meta_reservation(
                    meta.attr("name").as_deref(),
                    meta.attr("content").as_deref(),
                )
            })
            .unwrap_or(TdmReservation::Unset);
        let base_href = document
            .select_matcher(&readers.base)
            .attr("href")
            .map(|href| href.to_string());
        let license_href = document
            .select_matcher(&readers.link)
            .nodes()
            .iter()
            .find(|link| names_license(link.attr("rel").as_deref(), link.attr("type").as_deref()))
            .and_then(|link| link.attr("href"))
            .map(|href| href.to_string());
        self.with_markup_read(
            &MarkupRead {
                tdm_reservation,
                base_href,
                license_href,
            },
            url,
        )
    }

    /// These signals with those `read` of the markup of the document
    /// fetched at `url`: its `<meta>` reservation state, and its RSL
    /// `<link>`, resolved against its base URL, unless the `Link` header
    /// named one, which is resolved against `url`.
    #[must_use]
    pub(crate) fn with_markup_read(self, read: &MarkupRead, url: &Url) -> Self {
        let mut signals = self.with_header_license(url);
        if read.tdm_reservation != TdmReservation::Unset {
            signals.meta_tdm = read.tdm_reservation;
        }
        if signals.license.is_some() {
            return signals;
        }
        let base = read
            .base_href
            .as_deref()
            .and_then(|href| url.join(href.trim()).ok())
            .unwrap_or_else(|| url.clone());
        signals.license = read
            .license_href
            .as_deref()
            .and_then(|href| base.join(href.trim()).ok());
        signals
    }

    /// These signals with the `Link` header's license resolved against
    /// `url`: all a document whose markup names no signal
    /// ([`names_signals`]) carries.
    pub(crate) fn with_header_license(mut self, url: &Url) -> Self {
        self.license = self
            .license_header
            .as_deref()
            .and_then(|target| url.join(target.trim()).ok());
        self
    }

    /// The page-level `TDMRep` reservation state (`HTTP > <meta>`).
    pub(crate) fn tdm_reservation_state(&self) -> TdmReservation {
        match self.header_tdm {
            TdmReservation::Unset => self.meta_tdm,
            stated => stated,
        }
    }

    /// The signal that refuses `purpose`, named, if any, judging only the
    /// response's own headers and markup.
    #[cfg(test)]
    pub(crate) fn refusing(&self, purpose: Purpose) -> Option<&'static str> {
        self.refusing_with(purpose, TdmReservation::Unset, &[])
    }

    /// The signal that refuses `purpose`, named, if any, combining the
    /// response's headers and markup with the origin's `tdmrep.json`
    /// reservation (`HTTP > <meta> > tdmrep.json`) and applicable
    /// `robots.txt` `Content-Usage:` preferences (`HTTP > robots.txt`).
    pub(crate) fn refusing_with(
        &self,
        purpose: Purpose,
        origin_tdm: TdmReservation,
        robots_usage: &[(String, bool)],
    ) -> Option<&'static str> {
        if purpose == Purpose::Search {
            return None;
        }
        match self.header_tdm {
            TdmReservation::Reserved => return Some("TDMRep's `tdm-reservation: 1` header"),
            TdmReservation::NotReserved => {}
            TdmReservation::Unset => match self.meta_tdm {
                TdmReservation::Reserved => {
                    return Some("TDMRep's `<meta name=\"tdm-reservation\">`");
                }
                TdmReservation::NotReserved => {}
                TdmReservation::Unset => {
                    if origin_tdm == TdmReservation::Reserved {
                        return Some("TDMRep's `/.well-known/tdmrep.json`");
                    }
                }
            },
        }
        match usage_preference(&self.usage, purpose) {
            Some(false) => return Some("aipref's `Content-Usage` header"),
            Some(true) => return None,
            None => {}
        }
        (usage_preference(robots_usage, purpose) == Some(false))
            .then_some("robots.txt's `Content-Usage` line")
    }

    /// The RSL license the response names: its `Link` header's, else its
    /// document's `<link>` element's, once read with
    /// [`UseSignals::with_markup_read`]; before, its `Link` header's when that
    /// is an absolute URL.
    pub fn license(&self) -> Option<Url> {
        self.license.clone().or_else(|| {
            self.license_header
                .as_deref()
                .and_then(|target| Url::parse(target.trim()).ok())
        })
    }
}

/// The `Content-Usage` preference `usage` states for `purpose`, checking
/// `purpose`'s governing categories narrowest-first.
fn usage_preference(usage: &[(String, bool)], purpose: Purpose) -> Option<bool> {
    purpose.categories().iter().find_map(|category| {
        usage
            .iter()
            .rev()
            .find(|(stated, _)| stated == category)
            .map(|(_, allowed)| *allowed)
    })
}

/// What a document's markup holds of its AI-use signals, read from its
/// tree or by the streaming pass alike.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MarkupRead {
    /// What `<meta name="tdm-reservation">` says of the document's rights.
    pub(crate) tdm_reservation: TdmReservation,
    /// The `href` of its first `<base>` with one, as written.
    pub(crate) base_href: Option<String>,
    /// The `href` of its first RSL `<link>`, as written.
    pub(crate) license_href: Option<String>,
}

/// The three-state `TDMRep` reservation declared by a `<meta>` of `name`
/// and `content`, or `None` when it is not a valid `tdm-reservation` value.
pub(crate) fn tdm_meta_reservation(
    name: Option<&str>,
    content: Option<&str>,
) -> Option<TdmReservation> {
    if !name.is_some_and(|name| name.trim().eq_ignore_ascii_case("tdm-reservation")) {
        return None;
    }
    match content?.trim() {
        "1" => Some(TdmReservation::Reserved),
        "0" => Some(TdmReservation::NotReserved),
        _ => None,
    }
}

/// Whether a `<link>` of the relation `rel` and the type `kind` names an
/// RSL license.
pub(crate) fn names_license(rel: Option<&str>, kind: Option<&str>) -> bool {
    rel.is_some_and(has_license)
        && kind.is_some_and(|kind| kind.trim().eq_ignore_ascii_case(RSL_TYPE))
}

/// Whether the `rel` value `rel`, a list of link types, holds `license`.
fn has_license(rel: &str) -> bool {
    rel.split_ascii_whitespace()
        .any(|kind| kind.eq_ignore_ascii_case("license"))
}

/// The target of the first link of a `Link` field value (RFC 8288) whose
/// relation is `license` and whose type is RSL's.
fn rsl_link(value: &str) -> Option<&str> {
    let mut rest = value;
    while let Some(start) = rest.find('<') {
        let end = rest[start..].find('>')?;
        let target = &rest[start + 1..start + end];
        let after = &rest[start + end + 1..];
        let parameters = after.split_once('<').map_or(after, |(head, _)| head);
        let parameter = |wanted: &str| {
            parameters
                .split([';', ','])
                .filter_map(|parameter| parameter.split_once('='))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case(wanted))
                .map(|(_, value)| value.trim().trim_matches('"'))
        };
        if parameter("rel").is_some_and(has_license)
            && parameter("type").is_some_and(|kind| kind.eq_ignore_ascii_case(RSL_TYPE))
        {
            return Some(target);
        }
        rest = after;
    }
    None
}

/// The Content Signal, of `signals` (the `Content-Signal` lines of the
/// robots.txt groups that apply, in file order), that refuses `purpose`,
/// named, if any: a narrower explicit `ai-train`/`ai-input` signal wins over
/// a broader `use` enum token (`immediate`, `reference`, `full`), and the
/// last line naming a signal decides.
pub(crate) fn content_signals_refusing(
    signals: &[(String, robots_txt::ContentSignalValue)],
    purpose: Purpose,
) -> Option<&'static str> {
    if purpose == Purpose::Search {
        return None;
    }
    if let Some(wanted) = purpose.content_signal() {
        match signals
            .iter()
            .rev()
            .find(|(name, _)| name == wanted)
            .map(|(_, value)| value)
        {
            Some(robots_txt::ContentSignalValue::No) => {
                return Some("robots.txt's `Content-Signal` line");
            }
            Some(robots_txt::ContentSignalValue::Yes) => return None,
            Some(robots_txt::ContentSignalValue::Token(_)) | None => {}
        }
    }
    let use_token = signals
        .iter()
        .rev()
        .find(|(name, _)| name == "use")
        .and_then(|(_, value)| match value {
            robots_txt::ContentSignalValue::Token(token) => Some(token.as_str()),
            _ => None,
        });
    let refused_by_use = matches!(
        (use_token, purpose),
        (Some("immediate"), Purpose::AiTrain | Purpose::Collect)
            | (Some("reference"), Purpose::AiTrain)
    );
    refused_by_use.then_some("robots.txt's `Content-Signal` line")
}

/// One raw rule of a `TDMRep` file.
#[derive(serde::Deserialize)]
struct TdmRepRule {
    location: String,
    #[serde(rename = "tdm-reservation")]
    reservation: serde_json::Value,
}

/// One parsed rule of a `TDMRep` file: its location pattern and three-state
/// reservation.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedTdmRepRule {
    location: String,
    reservation: TdmReservation,
}

/// A parsed `TDMRep` rule table (`/.well-known/tdmrep.json`), kept once per
/// origin per Run in [`SignalFiles`].
#[derive(Clone, Debug)]
pub(crate) struct ParsedTdmRep {
    rules: Arc<[ParsedTdmRepRule]>,
}

impl ParsedTdmRep {
    /// The three-state reservation of the first rule whose location matches
    /// `url`'s path and query.
    pub(crate) fn reservation_for(&self, url: &Url) -> TdmReservation {
        let target = robots_txt::target(url);
        self.rules
            .iter()
            .find(|rule| robots_txt::matches(&rule.location, &target))
            .map_or(TdmReservation::Unset, |rule| rule.reservation)
    }

    /// Whether this parsed file reserves `url` against `purpose`, named.
    #[cfg(test)]
    pub(crate) fn refusing(&self, url: &Url, purpose: Purpose) -> Option<&'static str> {
        if purpose == Purpose::Search {
            return None;
        }
        (self.reservation_for(url) == TdmReservation::Reserved)
            .then_some("TDMRep's `/.well-known/tdmrep.json`")
    }

    /// Whether `self` and `other` share the same parsed rule table allocation.
    #[cfg(test)]
    pub(crate) fn shares_parsed_rules(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.rules, &other.rules)
    }
}

/// What a fetched `TDMRep` file parsed to: a rule table (or `None` when
/// absent/malformed), or a JSON depth limit violation.
pub(crate) type TdmRepOutcome = Result<Option<ParsedTdmRep>, LimitExceeded>;

/// Parses a `TDMRep` well-known JSON `file` read from `location` under
/// `limits`.
///
/// # Errors
///
/// The file nests past `limits`' depth (`network.max_json_depth`).
fn parse_tdmrep_file(file: &[u8], location: &Url, limits: &Limits) -> TdmRepOutcome {
    let json = match parse_json(location.as_str(), file, limits) {
        Ok(json) => json,
        Err(JsonFailure::Limit(limit)) => return Err(limit),
        Err(JsonFailure::Malformed(_)) => return Ok(None),
    };
    let Ok(raw_rules) = serde_json::from_value::<Vec<TdmRepRule>>(json) else {
        return Ok(None);
    };
    let rules: Arc<[ParsedTdmRepRule]> = raw_rules
        .into_iter()
        .map(|rule| {
            let reservation = match rule.reservation.as_u64() {
                Some(1) => TdmReservation::Reserved,
                Some(0) => TdmReservation::NotReserved,
                _ => TdmReservation::Unset,
            };
            ParsedTdmRepRule {
                location: rule.location,
                reservation,
            }
        })
        .collect();
    Ok(Some(ParsedTdmRep { rules }))
}

/// Whether `TDMRep`'s well-known `file` reserves `url`'s rights against
/// `purpose`, named: its first rule whose location matches the URL's path
/// and query decides, a value other than `1` or `0` unset; a file that
/// does not read reserves nothing. A location matches as a robots.txt
/// rule's pattern does ([`robots_txt::matches`]): from the path's start,
/// `*` any characters, a final `$` its end, case-sensitive, in one pass
/// whatever the site wrote.
///
/// # Errors
///
/// The file, read from `location`, nests past `limits`' depth: it says
/// nothing that can be read, and a site's reservation is not taken as unset
/// for it.
#[cfg(test)]
pub(crate) fn tdmrep_file_refusing(
    file: &[u8],
    (location, url): (&Url, &Url),
    purpose: Purpose,
    limits: &Limits,
) -> Result<Option<&'static str>, LimitExceeded> {
    if purpose == Purpose::Search {
        return Ok(None);
    }
    Ok(parse_tdmrep_file(file, location, limits)?.and_then(|parsed| parsed.refusing(url, purpose)))
}

/// A parsed RSL license list, kept once per URL per Run in [`SignalFiles`].
#[derive(Clone, Debug)]
pub(crate) struct ParsedRsl {
    licenses: Arc<[RslLicense]>,
}

impl ParsedRsl {
    /// Whether this parsed RSL file refuses `purpose`, named: it does when it
    /// holds a license and none permits the Purpose's usage. A license refuses
    /// a usage it prohibits, or one its `<permits type="usage">` leaves out; a
    /// prohibition wins.
    pub(crate) fn refusing(&self, purpose: Purpose) -> Option<&'static str> {
        if purpose == Purpose::Search {
            return None;
        }
        let usages = purpose.rsl_usages();
        let covers =
            |tokens: &[String]| tokens.iter().any(|token| usages.contains(&token.as_str()));
        let refuses = |license: &RslLicense| {
            license.prohibits.as_deref().is_some_and(covers)
                || license
                    .permits
                    .as_deref()
                    .is_some_and(|permits| !covers(permits))
        };
        (!self.licenses.is_empty() && self.licenses.iter().all(refuses)).then_some("an RSL license")
    }

    /// Whether `self` and `other` share the same parsed license allocation.
    #[cfg(test)]
    pub(crate) fn shares_parsed_licenses(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.licenses, &other.licenses)
    }
}

/// Parses an RSL XML `file` into its license list; `None` when it is not
/// valid XML.
fn parse_rsl_file(file: &[u8]) -> Option<ParsedRsl> {
    rsl_licenses(file).map(|licenses| ParsedRsl {
        licenses: Arc::from(licenses),
    })
}

/// Whether the RSL `file` refuses `purpose`, named: it does when it holds
/// a license and none permits the Purpose's usage. A license refuses a
/// usage it prohibits, or one its `<permits type="usage">` leaves out; a
/// prohibition wins. A file that does not read refuses nothing.
#[cfg(test)]
pub(crate) fn rsl_refusing(file: &[u8], purpose: Purpose) -> Option<&'static str> {
    if purpose == Purpose::Search {
        return None;
    }
    parse_rsl_file(file).and_then(|parsed| parsed.refusing(purpose))
}

/// What one RSL `<license>` says of usage: its permitted and prohibited
/// tokens, when it states them.
#[derive(Clone, Debug, Default)]
struct RslLicense {
    permits: Option<Vec<String>>,
    prohibits: Option<Vec<String>>,
}

/// The licenses of the RSL `file`; `None` when it is no XML.
fn rsl_licenses(file: &[u8]) -> Option<Vec<RslLicense>> {
    let mut reader = Reader::from_reader(file);
    let mut licenses = Vec::new();
    // The usage element open in the license being read, if one is.
    let mut open: Option<(bool, String)> = None;
    loop {
        match reader.read_event().ok()? {
            Event::Start(element) => match element.local_name().as_ref() {
                b"license" => licenses.push(RslLicense::default()),
                name @ (b"permits" | b"prohibits") if is_usage(&element) => {
                    open = Some((name == b"permits", String::new()));
                }
                _ => {}
            },
            Event::Text(text) => {
                if let Some((_, tokens)) = open.as_mut() {
                    tokens.push_str(&text.decode().ok()?);
                }
            }
            Event::End(element) => {
                if matches!(element.local_name().as_ref(), b"permits" | b"prohibits")
                    && let Some((permits, tokens)) = open.take()
                    && let Some(license) = licenses.last_mut()
                {
                    let tokens = tokens.split_ascii_whitespace().map(str::to_ascii_lowercase);
                    let stated = if permits {
                        &mut license.permits
                    } else {
                        &mut license.prohibits
                    };
                    stated.get_or_insert_with(Vec::new).extend(tokens);
                }
            }
            Event::Eof => return Some(licenses),
            _ => {}
        }
    }
}

/// Whether the `<permits>` or `<prohibits>` element `element` states
/// usage.
fn is_usage(element: &BytesStart<'_>) -> bool {
    element
        .try_get_attribute("type")
        .ok()
        .flatten()
        .is_some_and(|attribute| attribute.value.as_ref() == b"usage")
}

/// A Run's parsed signal files, `TDMRep`'s well-known file and RSL
/// licenses, each fetched and parsed once by URL however many requests read
/// it; a fetch that answered no `2xx` keeps no file. Cheap to clone; every
/// clone shares the parsed caches.
#[derive(Clone, Default)]
pub(crate) struct SignalFiles {
    tdmrep: Arc<Mutex<HashMap<String, Arc<TdmRepCell>>>>,
    rsl: Arc<Mutex<HashMap<String, Arc<RslCell>>>>,
}

/// One parsed `TDMRep` file in [`SignalFiles`].
type TdmRepCell = OnceCell<TdmRepOutcome>;

/// One parsed RSL file in [`SignalFiles`].
type RslCell = OnceCell<Option<ParsedRsl>>;

impl SignalFiles {
    /// The parsed `TDMRep` rule table at `url`: kept, or fetched with `fetch`
    /// and parsed under `limits` by the first reader, every concurrent reader
    /// waiting for that fetch and parse.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future of the reader whose `fetch` runs drops that
    /// fetch and keeps nothing: a concurrent or later reader fetches and
    /// parses the file with its own. Dropping any other reader's future loses
    /// only its answer.
    pub(crate) async fn tdmrep<F>(&self, url: &Url, limits: &Limits, fetch: F) -> TdmRepOutcome
    where
        F: Future<Output = Option<Vec<u8>>>,
    {
        let cell = Arc::clone(
            self.tdmrep
                .lock()
                .await
                .entry(url.as_str().to_owned())
                .or_default(),
        );
        cell.get_or_init(|| async {
            match fetch.await {
                Some(body) => parse_tdmrep_file(&body, url, limits),
                None => Ok(None),
            }
        })
        .await
        .clone()
    }

    /// The parsed RSL license list at `url`: kept, or fetched with `fetch`
    /// and parsed by the first reader, every concurrent reader waiting for
    /// that fetch and parse.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future of the reader whose `fetch` runs drops that
    /// fetch and keeps nothing: a concurrent or later reader fetches and
    /// parses the file with its own. Dropping any other reader's future loses
    /// only its answer.
    pub(crate) async fn rsl<F>(&self, url: &Url, fetch: F) -> Option<ParsedRsl>
    where
        F: Future<Output = Option<Vec<u8>>>,
    {
        let cell = Arc::clone(
            self.rsl
                .lock()
                .await
                .entry(url.as_str().to_owned())
                .or_default(),
        );
        cell.get_or_init(|| async { fetch.await.and_then(|body| parse_rsl_file(&body)) })
            .await
            .clone()
    }
}

/// Whether `html` names either markup signal, in any case.
pub(crate) fn names_signals(html: &str) -> bool {
    let mut names = SignalNames::default();
    names.read(html.as_bytes());
    names.named()
}

/// The names of the markup signals, which a document's text is scanned
/// for in any case.
const SIGNAL_NAMES: [&str; 2] = ["tdm-reservation", RSL_TYPE];

/// The most bytes of a name that one chunk can end on and the next
/// continue: the longest name's but one.
const NAME_SPLIT: usize = {
    let (reservation, rsl) = (SIGNAL_NAMES[0].len(), SIGNAL_NAMES[1].len());
    if reservation > rsl {
        reservation - 1
    } else {
        rsl - 1
    }
};

/// A scan of a document's text read in chunks for either markup signal's
/// name, in any case, which answers as [`names_signals`] does on the whole
/// text (issue 2188): it keeps the last bytes of the text read so far, so
/// that a name split between two chunks is found.
#[derive(Debug, Default)]
pub(crate) struct SignalNames {
    /// The last [`NAME_SPLIT`] bytes read, fewer at the start.
    tail: Vec<u8>,
    named: bool,
}

impl SignalNames {
    /// Scans `chunk`, the text's next bytes.
    pub(crate) fn read(&mut self, chunk: &[u8]) {
        if self.named {
            return;
        }
        // A name split between the chunks lies within the tail and the
        // chunk's head.
        let mut joint = std::mem::take(&mut self.tail);
        joint.extend_from_slice(&chunk[..chunk.len().min(NAME_SPLIT)]);
        self.named = names_in(&joint) || names_in(chunk);
        if chunk.len() >= NAME_SPLIT {
            joint.clear();
            joint.extend_from_slice(&chunk[chunk.len() - NAME_SPLIT..]);
        } else {
            joint.drain(..joint.len().saturating_sub(NAME_SPLIT));
        }
        self.tail = joint;
    }

    /// Whether the text read so far names either markup signal.
    pub(crate) fn named(&self) -> bool {
        self.named
    }
}

/// The search for either markup signal's name, in any case: one pass over
/// a text, where a comparison at every offset made the streaming pass's
/// tests as slow as the Quick suite's kill on a loaded host (#2776).
static SIGNAL_NAME_SEARCH: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build(SIGNAL_NAMES)
        .expect("invariant: two short literal names build a search")
});

/// Whether `text` holds either markup signal's name, in any case.
fn names_in(text: &[u8]) -> bool {
    SIGNAL_NAME_SEARCH.is_match(text)
}

/// The matchers the markup's AI-use signals are read with.
#[derive(Debug)]
pub(crate) struct SignalReaders {
    pub(crate) meta: dom_query::Matcher,
    pub(crate) base: dom_query::Matcher,
    pub(crate) link: dom_query::Matcher,
}

impl SignalReaders {
    /// `TDMRep`'s `<meta>`, among others.
    pub(crate) const META: &str = "meta[name][content]";
    /// The document's `<base>`.
    pub(crate) const BASE: &str = "base[href]";
    /// An RSL `<link>`, among others.
    pub(crate) const LINK: &str = "link[rel][type][href]";
}

#[cfg(test)]
mod tests;
