//! Hostile denial-of-service endpoints on `dos.test` and its dedicated subhosts (`#4680`):
//!
//! - **Slowloris tarpit** (`slowloris.dos.test/` and `dos.test/slowloris`):
//!   sends an incomplete HTTP/1.1 response head and trickles one header line
//!   every [`SLOWLORIS_INTERVAL`] without terminating the head.
//! - **Stalled chunked transfer** (`stalled-chunked.dos.test/` and
//!   `dos.test/stalled-chunked`): sends `Transfer-Encoding: chunked` with one
//!   initial valid HTML chunk and stalls indefinitely without the terminating
//!   `0\r\n\r\n` chunk.
//! - **`5 MiB` single-line minified HTML & JSON** (`minified.dos.test/minified-5mib.html`,
//!   `minified.dos.test/minified-5mib.json`, `dos.test/minified-5mib.html`,
//!   `dos.test/minified-5mib.json`): exact `5 MiB` single-line UTF-8 documents
//!   with zero `\r`/`\n` bytes, built lazily once on first request.
//! - **Oversized hostile `robots.txt`** (`robots.dos.test/robots.txt` and
//!   `dos.test/robots.txt`): `2 MiB` plain-text `robots.txt` (4x RFC 9309's
//!   `500 KiB` cap) packed with adversarial multi-wildcard rules, while
//!   `robots.dos.test/page` serves a small normal HTML page.
//!
//! Every host here is HTTP/1.1-only so Slowloris and stalled chunked bodies
//! work identically over plain HTTP and TLS.

use std::fmt::Write as _;
use std::sync::OnceLock;
use std::time::Duration;

use crate::raw::{Answer, Framing, Page, Request};

/// Primary denial-of-service fixture host serving all endpoints by path.
pub(super) const HOST: &str = "dos.test";

/// Dedicated subhosts so mixed crawls can exercise every hostile trap
/// concurrently on independent domain politeness queues and `robots.txt` scopes.
pub(super) const SLOWLORIS_HOST: &str = "slowloris.dos.test";
pub(super) const STALLED_CHUNKED_HOST: &str = "stalled-chunked.dos.test";
pub(super) const MINIFIED_HOST: &str = "minified.dos.test";
pub(super) const ROBOTS_HOST: &str = "robots.dos.test";

/// Named subhosts registered in `raw_site::hosts()` (no oracle task list changes).
pub(super) const NAMED_HOSTS: [&str; 4] = [
    SLOWLORIS_HOST,
    STALLED_CHUNKED_HOST,
    MINIFIED_HOST,
    ROBOTS_HOST,
];

/// Exact size of the single-line minified HTML and JSON payloads: `5 MiB`.
const MINIFIED_BYTES: usize = 5 * 1024 * 1024;

/// Exact size of the oversized hostile `robots.txt`: `2 MiB` (4x RFC 9309's `500 KiB` limit).
const HOSTILE_ROBOTS_BYTES: usize = 2 * 1024 * 1024;

/// Trickle cadence for the Slowloris tarpit header lines.
const SLOWLORIS_INTERVAL: Duration = Duration::from_millis(200);

/// Permissive `robots.txt` for non-robots hostile subhosts so crawls with
/// `respect_robots_txt = true` proceed straight to the target hostile endpoint.
const PERMISSIVE_ROBOTS: &str = "User-agent: *\nAllow: /\n";

/// Small HTML page served on `robots.dos.test` for any path other than `/robots.txt`.
const ROBOTS_HOST_PAGE: &str = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Oversized robots host</title></head><body><main><h1>oversized-robots</h1></main></body></html>";

static MINIFIED_HTML: OnceLock<Vec<u8>> = OnceLock::new();
static MINIFIED_JSON: OnceLock<Vec<u8>> = OnceLock::new();
static HOSTILE_ROBOTS: OnceLock<Vec<u8>> = OnceLock::new();
static STALLED_CHUNK: OnceLock<Vec<u8>> = OnceLock::new();

/// Answers a request for `dos.test` or one of its dedicated subhosts.
pub(super) fn answer(host: &str, request: &Request) -> Answer {
    let path = request.path();
    match host {
        SLOWLORIS_HOST => match path {
            "/robots.txt" => Answer::Page(Page::text(200, PERMISSIVE_ROBOTS)),
            "/" | "/slowloris" => slowloris(),
            _ => not_found(),
        },
        STALLED_CHUNKED_HOST => match path {
            "/robots.txt" => Answer::Page(Page::text(200, PERMISSIVE_ROBOTS)),
            "/" | "/stalled-chunked" => stalled_chunked(),
            _ => not_found(),
        },
        MINIFIED_HOST => match path {
            "/robots.txt" => Answer::Page(Page::text(200, PERMISSIVE_ROBOTS)),
            "/html" | "/minified-5mib.html" => {
                Answer::Page(Page::html(200, minified_html().to_vec()))
            }
            "/json" | "/minified-5mib.json" => {
                Answer::Page(Page::new(200, "application/json", minified_json().to_vec()))
            }
            _ => not_found(),
        },
        ROBOTS_HOST => match path {
            "/robots.txt" => Answer::Page(Page::text(200, hostile_robots().to_vec())),
            _ => Answer::Page(Page::html(200, ROBOTS_HOST_PAGE)),
        },
        HOST => match path {
            "/slowloris" => slowloris(),
            "/stalled-chunked" => stalled_chunked(),
            "/minified-5mib.html" => Answer::Page(Page::html(200, minified_html().to_vec())),
            "/minified-5mib.json" => {
                Answer::Page(Page::new(200, "application/json", minified_json().to_vec()))
            }
            "/robots.txt" => Answer::Page(Page::text(200, hostile_robots().to_vec())),
            _ => not_found(),
        },
        _ => not_found(),
    }
}

fn not_found() -> Answer {
    Answer::Page(Page::text(404, "not found"))
}

fn slowloris() -> Answer {
    Answer::Slowloris {
        interval: SLOWLORIS_INTERVAL,
    }
}

fn stalled_chunked() -> Answer {
    let body = STALLED_CHUNK
        .get_or_init(|| {
            // Large enough (> 1 KiB) that any streaming client/sniffer receives
            // headers and the first chunk immediately, then blocks on the missing
            // terminating chunk.
            let mut html = String::from(
                "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Stalled chunked</title></head><body><main><h1>stalled-chunked</h1><p>",
            );
            html.push_str(&"chunk-prefix-".repeat(120));
            html.push_str("</p>");
            html.into_bytes()
        })
        .clone();
    let sent = body.len();
    Answer::Stalled {
        page: Page::html(200, body).framed(Framing::Chunked),
        sent,
    }
}

/// Lazily builds an exact `5 MiB` single-line minified HTML5 document.
fn minified_html() -> &'static [u8] {
    MINIFIED_HTML.get_or_init(|| {
        const PREFIX: &[u8] = b"<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Minified 5 MiB HTML</title></head><body><main><h1 class=\"word\">minified</h1><div class=\"blob\">";
        const SEGMENT: &[u8] = b"<span>minified-dos-payload-segment</span>";
        const SUFFIX: &[u8] = b"</div></main></body></html>";

        let mut body = Vec::with_capacity(MINIFIED_BYTES);
        body.extend_from_slice(PREFIX);
        while body.len() + SEGMENT.len() + SUFFIX.len() <= MINIFIED_BYTES {
            body.extend_from_slice(SEGMENT);
        }
        let pad = MINIFIED_BYTES - body.len() - SUFFIX.len();
        body.resize(body.len() + pad, b'a');
        body.extend_from_slice(SUFFIX);
        debug_assert_eq!(body.len(), MINIFIED_BYTES);
        body
    })
}

/// Lazily builds an exact `5 MiB` single-line minified valid JSON document.
fn minified_json() -> &'static [u8] {
    MINIFIED_JSON.get_or_init(|| {
        const PREFIX: &[u8] = b"{\"kind\":\"minified-5mib\",\"items\":[";
        const FIRST_ITEM: &[u8] = b"{\"i\":0,\"v\":\"minified-dos-payload\"}";
        const NEXT_ITEM: &[u8] = b",{\"i\":1,\"v\":\"minified-dos-payload\"}";
        const MIDDLE: &[u8] = b"],\"pad\":\"";
        const SUFFIX: &[u8] = b"\"}";

        let mut body = Vec::with_capacity(MINIFIED_BYTES);
        body.extend_from_slice(PREFIX);
        body.extend_from_slice(FIRST_ITEM);
        // Include ~4,096 compact objects plus a single-line pad string to exact 5 MiB.
        for _ in 0..4095 {
            if body.len() + NEXT_ITEM.len() + MIDDLE.len() + SUFFIX.len() > MINIFIED_BYTES {
                break;
            }
            body.extend_from_slice(NEXT_ITEM);
        }
        body.extend_from_slice(MIDDLE);
        let pad = MINIFIED_BYTES - body.len() - SUFFIX.len();
        body.resize(body.len() + pad, b'a');
        body.extend_from_slice(SUFFIX);
        debug_assert_eq!(body.len(), MINIFIED_BYTES);
        body
    })
}

/// Lazily builds an exact `2 MiB` oversized hostile `robots.txt` packed with
/// adversarial wildcard rules past RFC 9309's `500 KiB` cap.
fn hostile_robots() -> &'static [u8] {
    HOSTILE_ROBOTS.get_or_init(|| {
        const HEADER: &str = "User-agent: *\nDisallow: /disallowed\n";
        const FOOTER: &str = "Disallow: /after-limit\n";

        let mut text = String::with_capacity(HOSTILE_ROBOTS_BYTES);
        text.push_str(HEADER);
        let mut index = 0_u32;
        loop {
            let line = format!("Disallow: /trap-{index:06}/*/*/*/*/*/end$\n");
            if text.len() + line.len() + FOOTER.len() + 4 > HOSTILE_ROBOTS_BYTES {
                break;
            }
            let _ = text.write_str(&line);
            index += 1;
        }
        let remaining = HOSTILE_ROBOTS_BYTES - text.len() - FOOTER.len();
        if remaining >= 3 {
            text.push_str("# ");
            text.extend(std::iter::repeat_n('x', remaining - 3));
            text.push('\n');
        } else {
            text.extend(std::iter::repeat_n('\n', remaining));
        }
        text.push_str(FOOTER);
        let bytes = text.into_bytes();
        debug_assert_eq!(bytes.len(), HOSTILE_ROBOTS_BYTES);
        bytes
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minified_html_is_exact_five_mib_single_line_html() {
        let body = minified_html();

        assert_eq!(body.len(), 5 * 1024 * 1024);
        assert!(
            !body.contains(&b'\n') && !body.contains(&b'\r'),
            "minified HTML must be single-line"
        );
        assert!(body.starts_with(b"<!doctype html>"));
        assert!(body.ends_with(b"</html>"));
    }

    #[test]
    fn minified_json_is_exact_five_mib_single_line_valid_json() {
        let body = minified_json();

        assert_eq!(body.len(), 5 * 1024 * 1024);
        assert!(
            !body.contains(&b'\n') && !body.contains(&b'\r'),
            "minified JSON must be single-line"
        );
        let parsed: serde_json::Value =
            serde_json::from_slice(body).expect("minified JSON must parse cleanly");
        assert_eq!(parsed["kind"], "minified-5mib");
    }

    #[test]
    fn hostile_robots_exceeds_rfc_9309_limit_with_wildcard_rules() {
        let body = hostile_robots();
        let text = std::str::from_utf8(body).expect("hostile robots.txt is UTF-8");

        assert_eq!(body.len(), 2 * 1024 * 1024);
        assert!(body.len() > 500 * 1024, "must exceed RFC 9309 500 KiB cap");
        assert!(text.starts_with("User-agent: *\nDisallow: /disallowed\n"));
        assert!(text.contains("Disallow: /trap-000000/*/*/*/*/*/end$\n"));
        assert!(text.ends_with("Disallow: /after-limit\n"));
    }
}
