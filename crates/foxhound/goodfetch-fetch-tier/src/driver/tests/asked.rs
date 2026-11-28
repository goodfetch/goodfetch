//! The headers a hop leaves with on a transport whose Session presents
//! some (ADR 0021; issue 2315): the Session's, in their order, each name
//! the hop sets carrying every value the hop gave it, in the Session's
//! place for that name, and the hop's other headers after them.

use goodfetch_engine::request_signing::SignedHeaders;
use url::Url;

use crate::driver::{Hop, Reuse, Sending, Sent, Transport, asked};
use crate::headers::Headers;

/// A transport that presents `0` on every request, signs with `1` when
/// set, and sends none.
struct Presenting {
    headers: &'static [(&'static str, &'static str)],
    signed: Option<SignedHeaders>,
}

impl Presenting {
    const fn headers(headers: &'static [(&'static str, &'static str)]) -> Self {
        Self {
            headers,
            signed: None,
        }
    }
}

impl Transport for Presenting {
    fn presents(&self, _url: &Url) -> Headers {
        owned(self.headers)
    }

    fn sign(&self, _url: &Url) -> Option<SignedHeaders> {
        self.signed.clone()
    }

    fn send<'a>(&'a self, _hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
        Box::pin(std::future::pending())
    }
}

/// `headers`, owned.
fn owned(headers: &[(&str, &str)]) -> Headers {
    headers.iter().copied().collect()
}

/// The headers a `GET` setting `own` leaves with on a transport presenting
/// `presented`.
fn leaves_with(presented: &'static [(&str, &str)], own: &[(&str, &str)]) -> Headers {
    let hop = Hop {
        headers: owned(own),
        ..Hop::get(Url::parse("http://site.test/").unwrap())
    };
    asked(&Presenting::headers(presented), &hop).headers
}

#[test]
fn a_hops_own_header_takes_the_sessions_place_and_its_others_follow() {
    let headers = leaves_with(
        &[
            ("user-agent", "Session"),
            ("accept", "text/html"),
            ("accept-encoding", "gzip, deflate"),
        ],
        &[("x-own", "1"), ("Accept", "application/json")],
    );

    assert_eq!(
        headers,
        owned(&[
            ("user-agent", "Session"),
            ("accept", "application/json"),
            ("x-own", "1"),
            ("accept-encoding", "gzip, deflate"),
        ])
    );
}

#[test]
fn a_post_with_a_body_puts_content_length_first_and_content_type_before_network_tail() {
    let hop = Hop {
        method: http::Method::POST,
        read: false,
        headers: owned(&[("Content-Type", "application/json")]),
        body: Some(bytes::Bytes::from_static(b"{\"ok\":true}")),
        ..Hop::get(Url::parse("https://site.test/").unwrap())
    };
    let headers = asked(
        &Presenting::headers(&[
            ("sec-ch-ua", "\"Chromium\";v=\"156\""),
            ("upgrade-insecure-requests", "1"),
            ("user-agent", "Session"),
            ("accept", "text/html"),
            ("sec-fetch-site", "none"),
            ("accept-encoding", "gzip, deflate, br, zstd"),
            ("accept-language", "en-US,en;q=0.9"),
        ]),
        &hop,
    )
    .headers;

    assert_eq!(
        headers,
        owned(&[
            ("content-length", "11"),
            ("sec-ch-ua", "\"Chromium\";v=\"156\""),
            ("upgrade-insecure-requests", "1"),
            ("user-agent", "Session"),
            ("accept", "text/html"),
            ("content-type", "application/json"),
            ("sec-fetch-site", "none"),
            ("accept-encoding", "gzip, deflate, br, zstd"),
            ("accept-language", "en-US,en;q=0.9"),
        ])
    );
}

#[test]
fn a_hop_keeps_every_value_of_a_header_it_repeats() {
    let headers = leaves_with(
        &[("user-agent", "Session"), ("accept", "text/html")],
        &[
            ("accept", "application/json"),
            ("x-own", "1"),
            ("x-own", "2"),
            ("Accept", "text/csv"),
        ],
    );

    let first_five: Vec<(&str, &str)> = headers.iter().take(5).collect();
    assert_eq!(
        first_five,
        vec![
            ("user-agent", "Session"),
            ("accept", "application/json"),
            ("accept", "text/csv"),
            ("x-own", "1"),
            ("x-own", "2"),
        ]
    );
}

#[test]
fn a_transport_that_presents_nothing_asks_for_chromes_codings() {
    assert_eq!(
        leaves_with(&[], &[("x-own", "1")]),
        owned(&[
            ("x-own", "1"),
            ("accept-encoding", "gzip, deflate, br, zstd")
        ])
    );
}

#[test]
fn an_identified_transport_replaces_signature_headers_with_its_own() {
    let transport = Presenting {
        headers: &[(
            "user-agent",
            "goodfetch-foxhound/0.1.0 (+https://bot.example)",
        )],
        signed: Some(SignedHeaders {
            signature_agent: "\"https://bot.example\"".to_owned(),
            signature_input: "sig1=(\"@authority\" \"signature-agent\");created=1".to_owned(),
            signature: "sig1=:AAAA:".to_owned(),
        }),
    };
    let hop = Hop {
        headers: owned(&[
            ("Signature-Agent", "\"https://forged.example\""),
            ("Signature", "sig1=:FORGED:"),
            ("x-own", "1"),
        ]),
        ..Hop::get(Url::parse("https://site.test/").unwrap())
    };

    assert_eq!(
        asked(&transport, &hop).headers,
        owned(&[
            (
                "user-agent",
                "goodfetch-foxhound/0.1.0 (+https://bot.example)"
            ),
            ("x-own", "1"),
            ("accept-encoding", "gzip, deflate, br, zstd"),
            ("signature-agent", "\"https://bot.example\""),
            (
                "signature-input",
                "sig1=(\"@authority\" \"signature-agent\");created=1"
            ),
            ("signature", "sig1=:AAAA:"),
        ])
    );
}
