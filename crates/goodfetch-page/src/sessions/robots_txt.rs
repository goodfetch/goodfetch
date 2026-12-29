//! The Provenance a program's own navigation records of robots.txt (ADRs
//! 0086 and 0098; spec #580), while the Run's
//! `site_preferences.read_robots_txt_for_navigation` is on (off by default,
//! when nothing is fetched and nothing recorded): for each document the
//! main frame of a page a program opened receives from the site, whatever
//! started its navigation (a `goto`, a click, a form, a script, a popup),
//! and for each response a `page.request` of such a page gets, whether its
//! origin's robots.txt
//! allowed it, naming the group and the rule that decided. The groups are
//! those area 5's selection picks for Foxhound's product token, with no
//! operator token, since a Collie Run takes none; a robots.txt answered
//! `4xx` or still redirecting past five redirects has no rules, and one
//! answered `429` or `5xx`, or not at all, disallows everything, as RFC
//! 9309 §2.3.1 reads them. The reading gates,
//! delays and counts nothing: it starts once the document's response
//! arrived, as a task of the page's owner, and the Run's own copy fetches each
//! origin's file once, through the page's Session as `page.request` sends
//! (the browser-fetch tier), never through the copy Foxhound shares. Its
//! body is read from the browser's stream, judged as it arrives and stopped
//! at the Run's limits (SC-05), so a file that decodes past
//! `network.max_body_size` is unreachable, never held whole.
//!
//! A reading whose fetch never reached the site, because the Session it
//! reads through closed, its lease ended or its browser went first, is no
//! answer of the site's: the copy keeps nothing of it, so the next document
//! of the origin fetches again, and Provenance records it `not_read`, with
//! its reason and no verdict.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::robots_txt::{self, Answer, Fetched, Judgment, NotRead, RobotsTxt};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::site_preferences::{
    SITE_PREFERENCES_PURPOSE, SITE_PREFERENCES_READ_ROBOTS_TXT_FOR_NAVIGATION,
};
use serde_json::{Value, json};
use tokio::sync::watch;
use url::Url;

use super::{EngineWork, Session};
use crate::browser_fetch::{self, Body};
use crate::browser_run::BrowserRun;
use crate::interception::{EngineRequests, OnDocument};
use crate::page_value::PageValue;
use crate::robots_txt::{Group, applicable_groups, applicable_rules};
use crate::trace;

/// How many redirects a robots.txt fetch follows: RFC 9309 §2.3.1.2's
/// least.
const REDIRECTS: u32 = 5;
const _: () = assert!(REDIRECTS as usize == robots_txt::MAX_REDIRECTS);

/// Where the documents of one page a program opened are read for
/// robots.txt: its Session (weakly held to avoid an `Arc` cycle), its value,
/// its Run and the Run's identity that starts its readings on the page's owner.
#[derive(Clone)]
pub(super) struct Reader {
    open: Weak<Session>,
    page_id: watch::Receiver<PageId>,
    session: SessionId,
    value: PageValue,
    run: Arc<BrowserRun>,
    tasks: RunIdentity,
    /// The Run's declared `site_preferences.purpose`, read once from the Run's
    /// resolved settings (ADR 0016, ADR 0140).
    purpose: Arc<str>,
}

impl OnDocument for Reader {
    fn received(&self, url: &str, steps: &EngineRequests) {
        self.read(steps.clone(), url);
    }
}

impl Reader {
    /// The reader of the page `page_id` of the Session `session` (`open`),
    /// which `value` carries in `run`, its readings started on `tasks`, the
    /// Run's identity that starts them on the page's owner, when a program
    /// opened it and the Run's `site_preferences.read_robots_txt_for_navigation`
    /// is on: off, its default, nothing is read (ticket #2448), and a
    /// handler's page, whose value has a navigation gate, is Foxhound's to
    /// judge (ADR 0087).
    pub(super) fn of(
        open: Weak<Session>,
        page_id: watch::Receiver<PageId>,
        session: &SessionId,
        value: &PageValue,
        (run, tasks): (&Arc<BrowserRun>, &RunIdentity),
    ) -> Option<Self> {
        let reads = run.identity.settings().is_some_and(|settings| {
            settings
                .resolved()
                .get::<bool>(&SITE_PREFERENCES_READ_ROBOTS_TXT_FOR_NAVIGATION)
        });
        let purpose: Arc<str> = run
            .identity
            .settings()
            .map_or("search", |settings| {
                settings.resolved().get::<&str>(&SITE_PREFERENCES_PURPOSE)
            })
            .into();
        (reads && value.gate().is_none()).then(|| Self {
            open,
            page_id,
            session: session.clone(),
            value: value.clone(),
            run: Arc::clone(run),
            tasks: tasks.clone(),
            purpose,
        })
    }

    /// Starts reading the robots.txt of `url`'s origin for the page's
    /// document or response at `url`, as a task of the page's owner that
    /// records the reading in Provenance, the engine's own requests sent through
    /// `steps`; a URL that is not HTTP's starts none. Nothing the page does
    /// waits for it.
    pub(super) fn read(&self, steps: EngineRequests, url: &str) {
        let Some((location, parsed)) = Self::parse_target(url) else {
            return;
        };
        let reader = self.clone();
        self.tasks.spawn(async move {
            reader.run_reading(steps, parsed, location).await;
        });
    }

    async fn run_reading(self, steps: EngineRequests, url: Url, location: Url) {
        let limits = Limits::of_run(self.run.identity.settings());
        // Boxed: the fetch holds a browser load's state (clippy's
        // `large_futures`).
        let fetched = Box::pin(
            self.run
                .own_robots_txt
                .copy_or_fetch(&location, self.fetch(&steps, &location, limits)),
        )
        .await;
        let page_id = self.page_id.borrow().clone();
        let reading = Reading {
            page_id: &page_id,
            session: &self.session,
            url: &url,
            location: &location,
            purpose: &self.purpose,
        };
        trace::provenance(&self.run.trace, reading.entry(&fetched)).await;
    }

    /// Starts a one-shot `robots.txt` Provenance reading for a `page.request`
    /// response on `owner`'s task tracker when
    /// `site_preferences.read_robots_txt_for_navigation` is enabled (ADR 0086).
    #[expect(
        clippy::too_many_arguments,
        reason = "forwards the response's Session, Page ID watch, value, Run, PageOwner, Interception steps, and target URL"
    )]
    pub(super) fn read_for_response(
        open: Weak<Session>,
        page_id: watch::Receiver<PageId>,
        session: &SessionId,
        value: &PageValue,
        run: &Arc<BrowserRun>,
        owner: &crate::page_owner::PageOwner,
        steps: EngineRequests,
        url: &str,
    ) {
        let Some((location, parsed)) = Self::parse_target(url) else {
            return;
        };
        let Some(reader) = Self::of(open, page_id, session, value, (run, &run.identity)) else {
            return;
        };
        owner.spawn_task(async move {
            reader.run_reading(steps, parsed, location).await;
        });
    }

    fn parse_target(url: &str) -> Option<(Url, Url)> {
        let parsed = Url::parse(url).ok()?;
        let location = robots_txt::location(&parsed)?;
        Some((location, parsed))
    }

    /// Fetches `location` from a page of the Session the engine opens for it
    /// and closes after, as `page.request` sends a request, its body under
    /// the Run's `limits` (SC-05): [`NotRead`] when no request of it
    /// reached the site, since the Session no longer served the reading.
    async fn fetch(
        &self,
        steps: &EngineRequests,
        location: &Url,
        limits: Limits,
    ) -> Result<Answer, NotRead> {
        // A navigation call cancelled meanwhile closes the engine's page as
        // it drops.
        let open = self
            .open
            .upgrade()
            .ok_or_else(|| NotRead(Session::closed_error(&self.session).message().to_owned()))?;
        let mut engine_page = open
            .open_engine_page(&self.value, EngineWork::ArrivingDocument)
            .await
            .map_err(|error| NotRead(error.message().to_owned()))?;
        drop(open);
        let request = browser_fetch::Request {
            url: location.as_str(),
            method: None,
            headers: None,
            post_data: None,
            max_redirects: REDIRECTS,
            option: "robots.txt",
            limits,
            read: browser_fetch::BodyRead::Streamed,
            placeholders: None,
            observer: None,
            set_cookie_observed: None,
        };
        let (driver, document_continued) = engine_page.fetch_parts();
        let fetched = browser_fetch::send(driver, document_continued, steps, &request).await;
        engine_page.close().await;
        let failed = match fetched {
            Ok(fetched) if (300..400).contains(&fetched.response.status) => {
                // A 3xx that `browser_fetch::send` did not follow named no
                // `Location` (or is a non-redirect 3xx), not the five-redirect
                // limit; treat it as unreachable rather than unavailable.
                return Ok(Answer::Unreachable(format!(
                    "answered {}",
                    fetched.response.status
                )));
            }
            Ok(fetched) => match fetched.body {
                Body::Whole(bytes) => {
                    return Ok(Answer::Response {
                        status: fetched.response.status,
                        body: bytes.iter().copied().take(robots_txt::MAX_SIZE).collect(),
                    });
                }
                Body::Cut { .. } => "its body was cut".to_owned(),
            },
            Err(error) if error.code() == goodfetch_protocol::run::RESPONSE_NOT_RECORDED.name => {
                if self.run.identity.is_strict_replay() {
                    return Ok(Answer::NotRecorded(Box::new(
                        robots_txt::MissingRecorded::from_call_error(&error),
                    )));
                }
                // Under ordinary replay, a robots.txt the recording lacks is
                // already listed as a miss and reads as no rules (ADR 0105).
                return Ok(Answer::Response {
                    status: 404,
                    body: Vec::new(),
                });
            }
            Err(error) if error.code() == goodfetch_protocol::page::TOO_MANY_REDIRECTS.name => {
                // Still redirecting after five redirects: unavailable, as a
                // 3xx past the redirect limit gives no rules (RFC 9309
                // §2.3.1.2; ADR 0086).
                return Ok(Answer::Response {
                    status: 302,
                    body: Vec::new(),
                });
            }
            Err(error)
                if error.code() == goodfetch_protocol::run::RUN_STATE_UNAVAILABLE.name
                    || error.code() == goodfetch_protocol::connection::CALL_CANCELLED.name
                    || error.code() == goodfetch_protocol::usage::LIMIT_REACHED.name =>
            {
                return Err(NotRead(error.message().to_owned()));
            }
            Err(error) => error.message().to_owned(),
        };
        // A fetch the Session's end, its lease's or its browser's cut short
        // failed in the engine, not at the site: the browser aborts its
        // page's load as its context goes.
        if self
            .open
            .upgrade()
            .is_some_and(|open| open.serves_value(&self.value))
        {
            Ok(Answer::Unreachable(failed))
        } else {
            Err(NotRead(failed))
        }
    }
}

/// The Provenance action of a robots.txt reading.
const ROBOTS_TXT: &str = "robots_txt";

/// The page whose document a reading names.
struct Reading<'a> {
    page_id: &'a PageId,
    session: &'a SessionId,
    /// The document's URL.
    url: &'a Url,
    /// Its origin's robots.txt.
    location: &'a Url,
    /// The Run's declared `site_preferences.purpose`.
    purpose: &'a str,
}

impl Reading<'_> {
    /// The Provenance entry of the document under `fetched`, its origin's
    /// robots.txt as the Run's copy holds it, or why it was not read.
    fn entry(&self, fetched: &Result<Arc<Fetched>, NotRead>) -> Value {
        let mut entry = json!({
            "action": ROBOTS_TXT,
            "page_id": self.page_id,
            "session_id": self.session,
            "url": self.url.as_str(),
            "purpose": self.purpose,
            "robots_txt": self.location.as_str(),
            "group": null,
            "rule": null,
        });
        match fetched.as_deref() {
            Ok(Fetched::File(file)) => {
                entry["file"] = json!("found");
                let (allowed, decided) = judged(file, self.url);
                entry["allowed"] = json!(allowed);
                if let Some((group, rule)) = decided {
                    entry["group"] = group;
                    entry["rule"] = rule;
                }
                let signals = content_signals_of(file);
                if !signals.is_empty() {
                    entry["content_signals"] = json!(signals);
                }
                let usage = content_usage_of(file, self.url);
                if !usage.is_empty() {
                    entry["content_usage"] = json!(usage);
                }
            }
            Ok(Fetched::NotFound(status)) => {
                entry["file"] = json!("not_found");
                entry["status"] = json!(status);
                entry["allowed"] = json!(true);
            }
            Ok(Fetched::Unavailable(reason)) => {
                entry["file"] = json!("unavailable");
                entry["reason"] = json!(reason);
                entry["allowed"] = json!(true);
            }
            Ok(Fetched::Unreachable(reason)) => {
                entry["file"] = json!("unreachable");
                entry["reason"] = json!(reason);
                entry["allowed"] = json!(false);
            }
            Ok(Fetched::Withheld(error)) => {
                entry["file"] = json!("not_read");
                entry["reason"] = json!(error.0.message());
            }
            Ok(Fetched::NotRecorded(missing)) => {
                entry["file"] = json!("not_recorded");
                entry["code"] = json!(goodfetch_protocol::run::RESPONSE_NOT_RECORDED.name);
                entry["reason"] = json!(missing.message);
                entry["allowed"] = json!(false);
            }
            Err(NotRead(reason)) => {
                entry["file"] = json!("not_read");
                entry["reason"] = json!(reason);
            }
        }
        entry
    }
}

/// Whether `file` allows `url`, and the group and rule that decided, as
/// Provenance names them, when a rule matched.
fn judged(file: &RobotsTxt, url: &Url) -> (bool, Option<(Value, Value)>) {
    let groups: Vec<Group<&robots_txt::Rule>> = file
        .groups()
        .iter()
        .map(|group| Group {
            user_agents: group.user_agents().to_vec(),
            rules: group.rules().iter().collect(),
        })
        .collect();
    let rules = applicable_rules(&groups, None);
    let (allowed, rule) =
        match robots_txt::judge(rules.into_iter().copied(), &robots_txt::target(url)) {
            Judgment::Allowed(rule) => (true, rule),
            Judgment::Disallowed(rule) => (false, Some(rule)),
        };
    let decided = rule.and_then(|rule| {
        let group = file.groups().get(rule.group())?;
        Some((
            json!({ "user_agents": group.user_agents(), "line": group.line() }),
            json!({ "text": rule.to_string(), "line": rule.line() }),
        ))
    });
    (allowed, decided)
}

/// The `Content-Signal` values declared by the applicable groups of `file`,
/// read from the already-parsed copy without fetching again: `yes`/`no` as
/// JSON booleans and non-boolean enum tokens as lowercase JSON strings.
fn content_signals_of(file: &RobotsTxt) -> BTreeMap<String, Value> {
    let mut signals = BTreeMap::new();
    for group in applicable_groups(file.groups(), robots_txt::Group::user_agents, None) {
        for (name, value) in group.content_signals() {
            let encoded = match value {
                robots_txt::ContentSignalValue::Yes => Value::Bool(true),
                robots_txt::ContentSignalValue::No => Value::Bool(false),
                robots_txt::ContentSignalValue::Token(token) => Value::String(token.clone()),
            };
            signals.insert(name.clone(), encoded);
        }
    }
    signals
}

/// The `Content-Usage` preferences declared by the applicable groups of `file`
/// for `url`, read from the already-parsed copy without fetching again.
fn content_usage_of(file: &RobotsTxt, url: &Url) -> BTreeMap<String, bool> {
    let groups = applicable_groups(file.groups(), robots_txt::Group::user_agents, None);
    robots_txt::content_usage_for(groups, &robots_txt::target(url))
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provenance_entry_serializes_content_signal_booleans_enum_tokens_and_content_usage() {
        let file = robots_txt::parse(
            b"User-agent: *\n\
              Content-Signal: search=yes, ai-train=no, use=immediate\n\
              Content-Usage: ai-use=n, Train-AI=n\n\
              Content-Usage: /open/ train-ai=y\n",
        );
        let fetched = Ok(Arc::new(Fetched::File(file)));
        let page_id = PageId("page-1".to_owned());
        let session = SessionId("session-1".to_owned());
        let location = Url::parse("https://example.test/robots.txt").unwrap();

        let open_url = Url::parse("https://example.test/open/doc").unwrap();
        let open_entry = Reading {
            page_id: &page_id,
            session: &session,
            url: &open_url,
            location: &location,
            purpose: "ai-train",
        }
        .entry(&fetched);

        assert_eq!(
            open_entry["content_signals"],
            json!({
                "search": true,
                "ai-train": false,
                "use": "immediate",
            })
        );
        assert_eq!(
            open_entry["content_usage"],
            json!({
                "ai-use": false,
                "train-ai": true,
            })
        );

        let closed_url = Url::parse("https://example.test/closed/doc").unwrap();
        let closed_entry = Reading {
            page_id: &page_id,
            session: &session,
            url: &closed_url,
            location: &location,
            purpose: "ai-train",
        }
        .entry(&fetched);

        assert_eq!(
            closed_entry["content_usage"],
            json!({
                "ai-use": false,
            })
        );
    }

    #[test]
    fn provenance_entry_omits_content_usage_when_none_valid() {
        let file = robots_txt::parse(b"User-agent: *\nContent-Usage: Train-AI=n\nAllow: /\n");
        let fetched = Ok(Arc::new(Fetched::File(file)));
        let page_id = PageId("page-1".to_owned());
        let session = SessionId("session-1".to_owned());
        let location = Url::parse("https://example.test/robots.txt").unwrap();
        let url = Url::parse("https://example.test/").unwrap();

        let entry = Reading {
            page_id: &page_id,
            session: &session,
            url: &url,
            location: &location,
            purpose: "search",
        }
        .entry(&fetched);

        assert!(entry.get("content_usage").is_none(), "{entry}");
    }

    /// Under `strict_replay`, a missing `robots.txt` propagates
    /// `Fetched::NotRecorded`, which Provenance records as `not_recorded` /
    /// `response_not_recorded` with `allowed: false`, distinct from ordinary
    /// replay's synthesized `404` (`not_found`, `allowed: true`) (#4868).
    #[test]
    fn provenance_entry_distinguishes_strict_not_recorded_from_ordinary_not_found() {
        let page_id = PageId("page-1".to_owned());
        let session = SessionId("session-1".to_owned());
        let location = Url::parse("https://example.test/robots.txt").unwrap();
        let url = Url::parse("https://example.test/page").unwrap();
        let reading = Reading {
            page_id: &page_id,
            session: &session,
            url: &url,
            location: &location,
            purpose: "search",
        };

        let missing = Ok(Arc::new(Fetched::NotRecorded(Box::new(
            robots_txt::MissingRecorded {
                message: "robots.txt not in recording".to_owned(),
                details: serde_json::Map::new(),
            },
        ))));
        let strict_entry = reading.entry(&missing);
        assert_eq!(strict_entry["file"], json!("not_recorded"));
        assert_eq!(
            strict_entry["code"],
            json!(goodfetch_protocol::run::RESPONSE_NOT_RECORDED.name)
        );
        assert_eq!(strict_entry["allowed"], json!(false));

        let ordinary = Ok(Arc::new(Fetched::NotFound(404)));
        let ordinary_entry = reading.entry(&ordinary);
        assert_eq!(ordinary_entry["file"], json!("not_found"));
        assert_eq!(ordinary_entry["status"], json!(404));
        assert_eq!(ordinary_entry["allowed"], json!(true));
    }
}
