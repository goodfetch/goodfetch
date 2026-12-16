//! Pure RFC 3986 URL key and value-identity derivation (ADRs 0005 and 0120):
//! no database access and no Run state.

use std::borrow::Cow;
use std::ops::Range;

use data_encoding::HEXLOWER;
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use sha2::{Digest as _, Sha256};
use url::{Position, Url};

/// How a declared key's identity begins.
pub(super) const DECLARED: &str = "key:";

/// The query parameters a key drops by name: `Crawl4AI`'s click IDs.
const TRACKING: [&str; 2] = ["gclid", "fbclid"];

/// The query parameters a key drops by their name's prefix: Crawlee's.
const TRACKING_PREFIX: &str = "utm_";

/// The Servlet session path parameter's name (Jakarta Servlet 6.0 §7.1.3),
/// matched in any case.
const SESSION_PARAMETER: &str = "jsessionid";

/// How a crawl request is sent beside its URL, and the key a program may
/// declare in place of its identity.
#[derive(Clone, Copy, Debug)]
pub struct Declared<'a> {
    /// The method it is sent with.
    pub method: &'a HttpMethod,
    /// The body it is sent with, if any.
    pub body: Option<&'a [u8]>,
    /// The identity the program declared, if any, which replaces its
    /// method, its URL's key and its body's hash.
    pub key: Option<&'a str>,
    /// Whether its URL's key keeps the fragment, as its Label's
    /// `crawl.keep_url_fragment` says (ADR 0120).
    pub keeps_fragment: bool,
}

/// A request's identities: the one its fixed rules make, and the one it
/// has once the parameters learned to have no effect on its host are taken
/// from its URL, with the rules that took them, when any did.
#[derive(Clone, Debug)]
pub(crate) struct Identities<'a> {
    pub(super) plain: Cow<'a, str>,
    pub(super) learned: Option<(String, Vec<i64>)>,
    /// Whether the Run learns (`frontier.learning`): when it does not, no
    /// learned rule is read for it and no learned identity is looked up
    /// (#2169).
    pub(super) learning: bool,
}

impl<'a> Identities<'a> {
    /// The identities an attempt's staged admission visited: `plain`, and
    /// `learned` with the rule that took its last parameter away, in a Run
    /// that learns when `learning`.
    pub(crate) fn staged(plain: &'a str, learned: Option<(&str, i64)>, learning: bool) -> Self {
        Self {
            plain: Cow::Borrowed(plain),
            learned: learned.map(|(learned, rule)| (learned.to_owned(), vec![rule])),
            learning,
        }
    }

    /// The identity its fixed rules make.
    pub(super) fn plain(&self) -> &str {
        &self.plain
    }

    /// Consumes `self`, returning its fixed identity string.
    pub(crate) fn into_plain(self) -> String {
        self.plain.into_owned()
    }

    /// Consumes `self`, returning its learned identity when present or its
    /// fixed identity otherwise.
    pub(crate) fn into_learned_or_plain(self) -> String {
        match self.learned {
            Some((learned, _)) => learned,
            None => self.plain.into_owned(),
        }
    }

    /// Its learned identity, with the rule that took the last parameter
    /// away, when the learned rules changed it.
    pub(super) fn learned(&self) -> Option<(&str, i64)> {
        self.learned
            .as_ref()
            .and_then(|(learned, rules)| Some((learned.as_str(), *rules.last()?)))
    }
}

/// The identity a request's fixed rules make, together with its keyed URL and
/// what its learned identity is made from (#2244): made once, from the request
/// alone, on its page's task, so the part of admission that holds the learned
/// rules only puts the key they leave in place of its own.
#[derive(Clone, Debug)]
pub(crate) struct Fixed {
    pub(super) plain: String,
    /// The URL's key, parsed as a URL, which the learned rules read.
    pub(super) url: Url,
    /// Where its URL's key sits in `plain`, which the learned rules
    /// replace; none for a declared key, which has no learned identity,
    /// since a program's own canonicalization always wins.
    pub(super) key: Option<Range<usize>>,
    pub(super) keeps_fragment: bool,
}

impl Fixed {
    /// The fixed identity of a request at `url`, declared so.
    pub(crate) fn of(url: &Url, declared: Declared<'_>) -> Self {
        let text = key_text_cow(url, declared.keeps_fragment);
        let keyed_url = match &text {
            Cow::Borrowed(_) => url.clone(),
            Cow::Owned(text) => Url::parse(text).expect("invariant: a URL's key is a URL"),
        };
        let (plain, at) = identity_of_key(&text, declared);
        Self {
            plain,
            url: keyed_url,
            key: at,
            keeps_fragment: declared.keeps_fragment,
        }
    }

    /// The identity its fixed rules make, which the visited set keys.
    pub(crate) fn plain(&self) -> &str {
        &self.plain
    }

    /// The identity with the key of `merged`, its URL's key as the learned
    /// rules leave it, in place of its own; none for a declared key.
    pub(super) fn learned(&self, merged: &Url) -> Option<String> {
        let at = self.key.as_ref()?;
        let key = key_text_cow(merged, self.keeps_fragment);
        let mut learned = String::with_capacity(self.plain.len() - at.len() + key.len());
        learned.push_str(&self.plain[..at.start]);
        learned.push_str(&key);
        learned.push_str(&self.plain[at.end..]);
        Some(learned)
    }
}

/// Whether the Frontier saw a request's identities before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Seen {
    /// Never.
    New,
    /// Its own identity, for the crawl request named.
    Visited(String),
    /// Its identity under learned rules, for the crawl request named: the
    /// rules merged it.
    Merged {
        /// The rules that merged it.
        rules: Vec<i64>,
        /// The crawl request it merged into.
        crawl_request: String,
    },
}

/// The canonical visited-set identity for `url` and `declared` (ADR 0005 and
/// ADR 0120): uses the same fixed rules as [`Fixed::of`] so Partition handoff
/// and `runs adopt` match the Frontier's own deduplication key (fragments,
/// POST body SHA-256, and declared `key:` included).
#[must_use]
pub fn canonical_identity(url: &Url, declared: Declared<'_>) -> String {
    if let Some(declared_key) = declared.key {
        return format!("{DECLARED}{declared_key}");
    }
    let text = key_text_cow(url, declared.keeps_fragment);
    identity_of_key(&text, declared).0
}

/// Extracts the user-declared Frontier `key` from a stored `visited.identity`,
/// if that identity came from a declared key rather than URL canonicalization.
#[must_use]
pub fn declared_key_of(identity: &str) -> Option<&str> {
    identity.strip_prefix(DECLARED)
}

/// `url`'s key, as a URL, without its fragment.
pub(crate) fn keyed(url: &Url) -> Url {
    keyed_ref(url).into_owned()
}

/// `url`'s key without its fragment, borrowing `url` when it is already
/// canonical (#3488).
pub(crate) fn keyed_ref(url: &Url) -> Cow<'_, Url> {
    match key_text_cow(url, false) {
        Cow::Borrowed(_) => Cow::Borrowed(url),
        Cow::Owned(text) => Cow::Owned(Url::parse(&text).expect("invariant: a URL's key is a URL")),
    }
}

/// `url`'s key as [`url_key`] makes it, followed by its fragment when
/// `keeps_fragment` is on and it has one (ADR 0120): a Label keeping
/// fragments makes one request per fragment. Returns `Cow::Borrowed(url.as_str())`
/// only when `url` is already byte-for-byte identical to its key.
fn key_text_cow(url: &Url, keeps_fragment: bool) -> Cow<'_, str> {
    let raw_path = &url[Position::BeforePath..Position::AfterPath];
    if url.query().is_none()
        && (keeps_fragment || url.fragment().is_none())
        && !raw_path.as_bytes().contains(&b'%')
        && !raw_path.as_bytes().contains(&b';')
    {
        return Cow::Borrowed(url.as_str());
    }
    let fragment = keeps_fragment.then(|| url.fragment()).flatten();
    let mut key = build_url_key(url, fragment.map_or(0, |fragment| 1 + fragment.len()));
    if let Some(fragment) = fragment {
        key.push('#');
        key.push_str(fragment);
    }
    Cow::Owned(key)
}

/// The identity of a request whose URL's key is `key`, declared so: the
/// declared key, kept apart from every identity the Frontier makes (no
/// method has a `:`), or its method, its URL's key and, for a body that is
/// not empty, its SHA-256 in hexadecimal, separated by spaces, which
/// neither a method nor a serialized URL holds; and where `key` sits in
/// it, nowhere for a declared key.
fn identity_of_key(key: &str, declared: Declared<'_>) -> (String, Option<Range<usize>>) {
    if let Some(declared_key) = declared.key {
        return (format!("{DECLARED}{declared_key}"), None);
    }
    let method = declared.method.as_str();
    let body = declared.body.filter(|body| !body.is_empty());
    let extra = body.map_or(0, |_| 1 + 64);
    let mut identity = String::with_capacity(method.len() + 1 + key.len() + extra);
    identity.push_str(method);
    identity.push(' ');
    let start = identity.len();
    identity.push_str(key);
    let at = start..identity.len();
    if let Some(body) = body {
        identity.push(' ');
        identity.push_str(&HEXLOWER.encode(&Sha256::digest(body)));
    }
    (identity, Some(at))
}

/// The key of `url`, as parsed: the URL's part of a crawl request's
/// identity, by ADR 0120's fixed rules, in order. Hexadecimal digits of
/// the path's and the query's percent-encodings are uppercased and
/// percent-encoded unreserved characters decoded (RFC 3986 §6.2.2),
/// unless decoding would make a new percent-encoding with a `%` written
/// as is; the
/// fragment is dropped; a `;jsessionid=` path parameter is dropped, unless
/// that leaves a dot segment; and
/// the query's `utm_*`, `gclid` and `fbclid` parameters and empty pairs
/// are dropped and the rest sorted by name, keeping the order of one
/// name's values, an empty query dropped. Nothing else changes: the
/// path's case, `%2F` against `/` and `+` against `%20` stay apart.
pub fn url_key(url: &Url) -> String {
    build_url_key(url, 0)
}

fn build_url_key(url: &Url, extra_capacity: usize) -> String {
    let before_path = &url[..Position::BeforePath];
    let raw_path = &url[Position::BeforePath..Position::AfterPath];
    let raw_query = url.query();
    let capacity = before_path.len()
        + raw_path.len()
        + raw_query.map_or(0, |query| 1 + query.len())
        + extra_capacity;
    let mut key = String::with_capacity(capacity);
    key.push_str(before_path);
    let path = normalize_encoding(raw_path);
    if path.as_bytes().contains(&b';') {
        let mut segments = path.split('/').map(without_session);
        if let Some(first) = segments.next() {
            key.push_str(&first);
        }
        for segment in segments {
            key.push('/');
            key.push_str(&segment);
        }
    } else {
        key.push_str(&path);
    }
    if let Some(query) = raw_query {
        let query = normalize_encoding(query);
        let mut pairs: Vec<&str> = query
            .split('&')
            .filter(|pair| !pair.is_empty() && !is_tracking(name(pair)))
            .collect();
        pairs.sort_by_key(|pair| name(pair));
        if let Some((first, rest)) = pairs.split_first() {
            key.push('?');
            key.push_str(first);
            for pair in rest {
                key.push('&');
                key.push_str(pair);
            }
        }
    }
    key
}

/// The fuzz target's body for the URL key (ADR 0067): reads `data` as an
/// `href` on a page, resolved as the Frontier resolves an enqueue; the key
/// of a URL that parses must be a URL whose key is itself. It panics only
/// on a bug.
pub fn fuzz_url_key(data: &[u8]) {
    let href = String::from_utf8_lossy(data);
    let base = Url::parse("http://shop.test/shelf/page;v=1?b=2&a=1#top")
        .expect("invariant: the base URL parses");
    let Ok(url) = crate::url::parse(&href, Some(&base)) else {
        return;
    };
    let key = url_key(&url);
    let reparsed = Url::parse(&key).expect("invariant: a URL's key is a URL");
    assert_eq!(url_key(&reparsed), key, "a key's key is the key itself");
}

/// The name of a query pair: what precedes its first `=`.
fn name(pair: &str) -> &str {
    pair.split_once('=').map_or(pair, |(name, _)| name)
}

fn is_tracking(name: &str) -> bool {
    name.starts_with(TRACKING_PREFIX) || TRACKING.contains(&name)
}

/// A path segment without its `;jsessionid=` parameters, unless dropping
/// them would leave a dot segment, which the parser would then resolve:
/// such a segment stays as written, so the key of a key is itself and
/// `a/.;jsessionid=1/b` keeps apart from `a/b`.
fn without_session(segment: &str) -> Cow<'_, str> {
    if !segment.as_bytes().contains(&b';') {
        return Cow::Borrowed(segment);
    }
    let has_session = segment.split(';').skip(1).any(|parameter| {
        parameter
            .split_once('=')
            .is_some_and(|(name, _)| name.eq_ignore_ascii_case(SESSION_PARAMETER))
    });
    if !has_session {
        return Cow::Borrowed(segment);
    }
    let mut parameters = segment.split(';');
    let mut kept = String::with_capacity(segment.len());
    if let Some(first) = parameters.next() {
        kept.push_str(first);
    }
    for parameter in parameters {
        let is_session = parameter
            .split_once('=')
            .is_some_and(|(name, _)| name.eq_ignore_ascii_case(SESSION_PARAMETER));
        if !is_session {
            kept.push(';');
            kept.push_str(parameter);
        }
    }
    if matches!(kept.as_str(), "." | "..") {
        return Cow::Borrowed(segment);
    }
    Cow::Owned(kept)
}

/// `text` with each percent-encoded unreserved character decoded and every
/// other percent-encoding's hexadecimal digits uppercased (RFC 3986
/// §6.2.2.1 and §6.2.2.2); a `%` not followed by two hexadecimal digits
/// stays as written. Decoding never makes a percent-encoding the text did
/// not hold: an encoded hexadecimal digit right after such a `%`, or after
/// it and one digit, stays encoded, so `%3%30` keeps apart from `%30` as
/// the WHATWG URL Standard's percent-decoding keeps them, and the key of a
/// key is itself.
fn normalize_encoding(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    if !bytes.contains(&b'%') {
        return Cow::Borrowed(text);
    }
    let mut normalized = String::with_capacity(text.len());
    let mut at = 0;
    while at < bytes.len() {
        let encoded = (bytes[at] == b'%')
            .then(|| Some((hex(*bytes.get(at + 1)?)?, hex(*bytes.get(at + 2)?)?)))
            .flatten();
        if let Some((high, low)) = encoded {
            let byte = high * 16 + low;
            let is_unreserved =
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
            if is_unreserved && !(byte.is_ascii_hexdigit() && ends_in_stray_percent(&normalized)) {
                normalized.push(char::from(byte));
            } else {
                normalized.push('%');
                normalized.push(char::from(bytes[at + 1].to_ascii_uppercase()));
                normalized.push(char::from(bytes[at + 2].to_ascii_uppercase()));
            }
            at += 3;
        } else {
            let next = text[at..]
                .char_indices()
                .nth(1)
                .map_or(text.len(), |(offset, _)| at + offset);
            normalized.push_str(&text[at..next]);
            at = next;
        }
    }
    Cow::Owned(normalized)
}

/// Whether `normalized` ends in a `%` not followed by two hexadecimal
/// digits, alone or with one digit, so a hexadecimal digit written next
/// would start or complete a percent-encoding. Every percent-encoding
/// `normalize_encoding` writes is whole, so such a `%` is one the text
/// held as written.
fn ends_in_stray_percent(normalized: &str) -> bool {
    match normalized.as_bytes() {
        [.., b'%'] => true,
        [.., b'%', digit] => digit.is_ascii_hexdigit(),
        _ => false,
    }
}

/// The value of a hexadecimal digit.
fn hex(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|value| u8::try_from(value).ok())
}
