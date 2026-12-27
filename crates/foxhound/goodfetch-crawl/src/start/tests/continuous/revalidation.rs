//! Revalidation of standing feeds and pages in a Continuous crawl (ADR 0139).
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_protocol::point_in_time::from_rfc3339;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use super::super::{Client, Reply, crawl_on, dependencies};
use super::{
    HUB, ScriptedSite, Subscriptions, advance, engine_with_site, listener_dependencies,
    progress_matching, site_with_hub, subscription,
};

const FEED: &str = "https://revalidate.test/feed.xml";
const RUN: &str = "conditional-feed";
const MEMORY_HUB: &str = "https://name@hub.example/push";

#[rstest::rstest]
#[case::same_body_without_validators(200, None, None, None)]
#[case::same_body_with_new_tag(200, Some("\"second\""), Some("\"second\""), None)]
#[case::not_modified(304, None, Some("\"first\""), Some(MODIFIED))]
#[case::not_modified_with_new_tag(304, Some("\"second\""), Some("\"second\""), Some(MODIFIED))]
fn the_next_request_uses_validators_from_the_latest_representation(
    #[case] status: u16,
    #[case] tag: Option<&'static str>,
    #[case] next_tag: Option<&str>,
    #[case] next_date: Option<&str>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let env = TestEnv::new();
    let sent = AtomicUsize::new(0);
    let site = Arc::new(ScriptedSite {
        recorded: std::sync::Mutex::new(Vec::new()),
        respond: Box::new(move |_| {
            let mut headers = vec![("cache-control".into(), "no-store".into())];
            let response = match sent.fetch_add(1, Ordering::Relaxed) {
                0 => {
                    headers.push(("etag".into(), "\"first\"".into()));
                    headers.push(("last-modified".into(), MODIFIED.into()));
                    200
                }
                1 => {
                    if let Some(tag) = tag {
                        headers.push(("etag".into(), tag.into()));
                    }
                    status
                }
                _ => 200,
            };
            if response == 304 {
                (response, headers, String::new())
            } else {
                headers.push(("content-type".into(), "text/html".into()));
                (
                    response,
                    headers,
                    "<html><body><p>The same article</p></body></html>".into(),
                )
            }
        }),
    });
    let engine = engine_with_site(Arc::clone(&site));
    let calls = std::cell::Cell::new(0);
    let mut handler = |_: &Value| {
        calls.set(calls.get() + 1);
        Reply::Records(Vec::new())
    };
    crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": RUN,
                        "seeds": [super::seed("https://revalidate.test/article")],
                        "settings": {
                            "crawl": { "continuous": { "enabled": true } },
                            "fetch": { "tier": "http" },
                            "revisit": {
                                "policy": { "kind": "every", "interval": 10_000 },
                                "change_check": "conditional+signature",
                                "on_unchanged": "skip"
                            }
                        },
                        "labels": { "page": {} }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["result"].is_object(), "{started}");
            for count in 1..=3 {
                if count > 1 {
                    advance(Duration::from_secs(10)).await;
                }
                let progress = progress_matching(
                    client,
                    RUN,
                    |p| p["idle"] == true && site.recorded.lock().unwrap().len() >= count,
                    &mut handler,
                )
                .await;
                if count > 1 {
                    assert_eq!(progress["requests"]["unchanged"], 1, "{progress}");
                }
            }
            finish(client).await;
        },
    );
    assert_eq!(calls.get(), 1);
    let requests = site.recorded.lock().unwrap();
    let header = |index: usize, name: &str| {
        requests[index]
            .1
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(requests.len(), 3);
    assert_eq!(header(1, "if-none-match"), Some("\"first\""));
    assert_eq!(header(1, "if-modified-since"), Some(MODIFIED));
    assert_eq!(header(2, "if-none-match"), next_tag);
    assert_eq!(header(2, "if-modified-since"), next_date);
}

const MODIFIED: &str = "Mon, 05 Jan 2026 08:00:00 GMT";

struct FeedSite {
    engine: goodfetch_engine::Engine,
    requests: Arc<ScriptedSite>,
}

impl FeedSite {
    fn new(channel: String, hub_on: Option<u16>) -> (Self, Subscriptions) {
        let (requests, subscriptions) = site_with_hub(move |hop| {
            if hop.url.as_str() != FEED {
                return (
                    200,
                    vec![("content-type".into(), "text/html".into())],
                    "page".into(),
                );
            }
            let mut headers = vec![("etag".to_owned(), "\"feed-1\"".to_owned())];
            let (status, body) = if hop.headers.get("if-none-match") == Some("\"feed-1\"") {
                (304, String::new())
            } else {
                headers.push(("content-type".into(), "application/rss+xml".into()));
                (
                    200,
                    format!(
                        r#"<rss version="2.0" xmlns:sy="http://purl.org/rss/1.0/modules/syndication/"><channel><title>Feed</title>{channel}</channel></rss>"#
                    ),
                )
            };
            if hub_on == Some(status) {
                headers.push(("link".into(), format!(r#"<{HUB}>; rel="hub""#)));
            }
            (status, headers, body)
        });
        (
            Self {
                engine: engine_with_site(Arc::clone(&requests)),
                requests,
            },
            subscriptions,
        )
    }

    fn reads(&self) -> usize {
        self.requests
            .recorded
            .lock()
            .unwrap()
            .iter()
            .filter(|(url, _)| url == FEED)
            .count()
    }

    fn assert_revalidated(&self, reads: usize) {
        let recorded = self.requests.recorded.lock().unwrap();
        let validators: Vec<_> = recorded
            .iter()
            .filter(|(url, _)| url == FEED)
            .map(|(_, headers)| {
                headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("if-none-match"))
                    .map(|(_, tag)| tag.as_str())
            })
            .collect();
        assert_eq!(validators.len(), reads);
        assert_eq!(validators[0], None);
        for tag in &validators[1..] {
            assert_eq!(*tag, Some("\"feed-1\""));
        }
    }

    async fn due_after(&self, client: &mut Client, reads: usize) -> SystemTime {
        let idle = progress_matching(
            client,
            RUN,
            |p| p["idle"] == true && self.reads() >= reads,
            &mut no_records,
        )
        .await;
        from_rfc3339(idle["next_due_at"].as_str().expect("next feed poll")).unwrap()
    }
}

fn no_records(_: &Value) -> Reply {
    Reply::Records(Vec::new())
}

async fn start(client: &mut Client, settings: Value) {
    let answer = client.call("crawl.start", json!({
        "run_id": RUN,
        "seeds": [{ "syndication": FEED, "rules": [{ "pattern": "**", "label": "page" }] }],
        "labels": { "page": { "settings": { "revisit": { "policy": { "kind": "never" } } } } },
        "settings": settings,
    }), &mut no_records).await;
    assert!(answer["result"].is_object(), "{answer}");
}

async fn finish(client: &mut Client) {
    let answer = client
        .call("run.finish", json!({"run_id": RUN}), &mut no_records)
        .await;
    assert!(answer["error"].is_null(), "{answer}");
}

#[rstest::rstest]
#[case::ttl("<ttl>120</ttl>", 7200)]
#[case::sy_frequency(
    "<sy:updatePeriod>hourly</sy:updatePeriod><sy:updateFrequency>2</sy:updateFrequency>",
    1800
)]
fn a_304_renews_the_feed_floor(#[case] hint: &str, #[case] seconds: u64) {
    let env = TestEnv::new();
    let (site, _) = FeedSite::new(hint.to_owned(), None);
    let floor = Duration::from_secs(seconds);
    let ((first, next), _) = crawl_on(
        &site.engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            start(
                client,
                json!({
                    "crawl": {
                        "continuous": { "enabled": true },
                        "syndication": { "revisit": { "kind": "every", "interval": 10_000 } }
                    }
                }),
            )
            .await;
            let first = site.due_after(client, 1).await;
            advance(floor).await;
            let next = site.due_after(client, 2).await;
            finish(client).await;
            (first, next)
        },
    );
    site.assert_revalidated(2);
    assert_eq!(next.duration_since(first).unwrap().as_secs(), seconds);
}

fn websub_settings() -> Value {
    json!({
        "run_state": { "memory": { "budget": 0 } },
        "crawl": {
            "continuous": { "enabled": true },
            "syndication": { "websub": { "mode": "on", "poll_factor": 3 } }
        }
    })
}

#[rstest::rstest]
#[case::response_link(String::new(), Some(304), HUB)]
#[case::unverified_document_hub(document_hub(HUB), None, HUB)]
#[case::in_memory_hub(document_hub(MEMORY_HUB), None, MEMORY_HUB)]
fn a_revalidated_feed_subscribes_to_the_current_hub(
    #[case] channel: String,
    #[case] announce_on: Option<u16>,
    #[case] hub: &str,
) {
    let env = TestEnv::new();
    let (site, mut subscriptions) = FeedSite::new(channel, announce_on);
    let (post, _) = crawl_on(
        &site.engine,
        || listener_dependencies(&env),
        async |client| {
            start(client, websub_settings()).await;
            site.due_after(client, 1).await;
            if announce_on.is_none() {
                let _unverified = subscription(&mut subscriptions, hub).await;
            }
            advance(Duration::from_hours(24)).await;
            site.due_after(client, 2).await;
            let post = subscription(&mut subscriptions, hub).await;
            finish(client).await;
            post
        },
    );
    site.assert_revalidated(2);
    assert_eq!(post["hub.topic"], FEED);
    assert_eq!(post["hub.mode"], "subscribe");
}

#[test]
fn consecutive_304s_apply_the_websub_factor_once_per_poll() {
    let env = TestEnv::new();
    // Fourteen entries in the last week correspond to a 12-hour poll interval.
    let mut channel = String::new();
    for id in 0..14 {
        write!(
            channel,
            "<item><link>https://revalidate.test/{id}</link><pubDate>Mon, 05 Jan 2026 08:00:00 GMT</pubDate></item>"
        ).unwrap();
    }
    let (site, mut subscriptions) = FeedSite::new(channel, Some(200));
    let ((second, third), _) = crawl_on(
        &site.engine,
        || listener_dependencies(&env),
        async |client| {
            start(client, websub_settings()).await;
            site.due_after(client, 1).await;
            let form = subscription(&mut subscriptions, HUB).await;
            assert_eq!(challenge(&site, &form["hub.callback"]), 200);
            advance(Duration::from_hours(12)).await;
            let second = site.due_after(client, 2).await;
            advance(Duration::from_hours(36)).await;
            let third = site.due_after(client, 3).await;
            finish(client).await;
            (second, third)
        },
    );
    site.assert_revalidated(3);
    assert_eq!(third.duration_since(second).unwrap().as_secs(), 129_600);
}

fn document_hub(hub: &str) -> String {
    format!(r#"<atom:link xmlns:atom="http://www.w3.org/2005/Atom" rel="hub" href="{hub}"/>"#)
}

fn challenge(site: &FeedSite, callback: &str) -> u16 {
    let id = callback
        .strip_prefix("https://crawler.example/v1/websub/")
        .unwrap();
    let query = format!(
        "hub.mode=subscribe&hub.topic={}&hub.challenge=verified&hub.lease_seconds=604800",
        goodfetch_engine::websub::encode_query_value(FEED)
    );
    goodfetch_engine::websub::handle_get_challenge(site.engine.websub(), id, &query).0
}

async fn pause(client: &mut Client) {
    let paused = client
        .call("run.pause", json!({"run_id": RUN}), &mut no_records)
        .await;
    assert_eq!(paused["result"]["stop_reason"]["kind"], "pause");
}

async fn resume(client: &mut Client, mode: &str) -> Value {
    client
        .call(
            "run.resume",
            json!({
                "run_id": RUN,
                "settings": {
                    "run_state": { "memory": { "budget": 0 } },
                    "crawl": { "syndication": { "websub": { "mode": mode } } }
                }
            }),
            &mut no_records,
        )
        .await
}

#[test]
fn retrying_a_failed_continuous_crawl_checks_the_listener_before_readmission() {
    let env = TestEnv::new();
    super::crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let id = json!({"run_id": RUN});
            let began = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": RUN,
                        "seeds": super::seeds(1),
                        "labels": { "page": {} },
                        "settings": { "crawl": { "continuous": { "enabled": true } } }
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert_eq!(began["result"]["started_as"], "new", "{began}");
            let ended = client
                .call("run.finish", id.clone(), &mut |_| {
                    Reply::Fails("handler_failed", false)
                })
                .await;
            assert_eq!(ended["result"]["requests"]["failed"], 1, "{ended}");
            let refused = client
                .call(
                    "run.retry_failed",
                    json!({
                        "run_id": RUN,
                        "settings": { "crawl": { "syndication": { "websub": { "mode": "on" } } } }
                    }),
                    &mut no_records,
                )
                .await;
            assert_eq!(
                refused["error"]["data"]["code"], "websub_listener_required",
                "{refused}"
            );
            let retried = client.call("run.retry_failed", id, &mut no_records).await;
            assert_eq!(retried["result"]["readmitted"], 1, "{retried}");
            finish(client).await;
        },
    );
}

#[test]
fn resuming_with_websub_on_requires_a_listener_before_reopening() {
    let env = TestEnv::new();
    let (site, _) = FeedSite::new(String::new(), None);
    crawl_on(
        &site.engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            start(client, json!({"crawl": {"continuous": {"enabled": true}}})).await;
            site.due_after(client, 1).await;
            pause(client).await;
            let refused = resume(client, "on").await;
            assert_eq!(
                refused["error"]["data"]["code"], "websub_listener_required",
                "{refused}"
            );
            assert_eq!(refused["error"]["data"]["retryable"], false);
            let resumed = resume(client, "off").await;
            assert!(resumed["result"].is_object(), "{resumed}");
            finish(client).await;
        },
    );
}

#[rstest::rstest]
#[case::document(document_hub(HUB), None)]
#[case::response_link(String::new(), Some(200))]
fn enabling_websub_on_resume_uses_the_previously_discovered_hub(
    #[case] channel: String,
    #[case] announce_on: Option<u16>,
) {
    let env = TestEnv::new();
    let (site, mut posts) = FeedSite::new(channel, announce_on);
    crawl_on(
        &site.engine,
        || listener_dependencies(&env),
        async |client| {
            start(client, json!({"crawl": {"continuous": {"enabled": true}}})).await;
            site.due_after(client, 1).await;
            pause(client).await;
            assert!(posts.is_empty());
            let resumed = resume(client, "on").await;
            assert!(resumed["result"].is_object(), "{resumed}");
            advance(Duration::from_hours(24)).await;
            let current = subscription(&mut posts, HUB).await;
            assert_eq!(current["hub.topic"], FEED);
            finish(client).await;
        },
    );
    site.assert_revalidated(2);
}

#[test]
fn polling_with_websub_off_preserves_a_revalidated_hub_for_the_next_listener() {
    let env = TestEnv::new();
    let (site, mut posts) = FeedSite::new(document_hub(HUB), None);
    crawl_on(
        &site.engine,
        || listener_dependencies(&env),
        async |client| {
            start(client, websub_settings()).await;
            let old = subscription(&mut posts, HUB).await;
            site.due_after(client, 1).await;
            pause(client).await;
            let off = resume(client, "off").await;
            assert!(off["result"].is_object(), "{off}");
            advance(Duration::from_hours(24)).await;
            site.due_after(client, 2).await;
            pause(client).await;
            assert!(posts.is_empty());
            let on = resume(client, "on").await;
            assert!(on["result"].is_object(), "{on}");
            advance(Duration::from_hours(24)).await;
            let current = subscription(&mut posts, HUB).await;
            assert_eq!(current["hub.topic"], FEED);
            assert_ne!(current["hub.callback"], old["hub.callback"]);
            finish(client).await;
        },
    );
    site.assert_revalidated(3);
}

#[rstest::rstest]
#[case::document(document_hub(HUB), None)]
#[case::response_link(String::new(), Some(200))]
fn a_resumed_feed_recovers_its_hub_on_a_headerless_304(
    #[case] channel: String,
    #[case] announce_on: Option<u16>,
) {
    let env = TestEnv::new();
    let (site, mut posts) = FeedSite::new(channel, announce_on);
    crawl_on(
        &site.engine,
        || listener_dependencies(&env),
        async |client| {
            start(client, websub_settings()).await;
            site.due_after(client, 1).await;
            let old = subscription(&mut posts, HUB).await;
            assert_eq!(challenge(&site, &old["hub.callback"]), 200);
            pause(client).await;
            let resumed = resume(client, "on").await;
            assert!(resumed["result"].is_object(), "{resumed}");
            advance(Duration::from_hours(24)).await;
            let current = subscription(&mut posts, HUB).await;
            assert_eq!(current["hub.topic"], FEED);
            assert_ne!(current["hub.callback"], old["hub.callback"]);
            assert_ne!(current["hub.secret"], old["hub.secret"]);
            assert_eq!(challenge(&site, &old["hub.callback"]), 404);
            assert_eq!(challenge(&site, &current["hub.callback"]), 200);
            finish(client).await;
        },
    );
    site.assert_revalidated(2);
}

#[rstest::rstest]
#[case::unverified(false)]
#[case::verified(true)]
fn a_304_can_replace_a_hub_even_before_the_old_one_is_due_for_retry(#[case] verified: bool) {
    const ORIGINAL: &str = "https://first-hub.example/push";
    let env = TestEnv::new();
    let (site, mut posts) = FeedSite::new(document_hub(ORIGINAL), Some(304));
    let mut settings = websub_settings();
    settings["crawl"]["syndication"]["revisit"] = json!({"kind": "every", "interval": 10_000});
    crawl_on(
        &site.engine,
        || listener_dependencies(&env),
        async |client| {
            start(client, settings).await;
            let first = site.due_after(client, 1).await;
            let old = subscription(&mut posts, ORIGINAL).await;
            if verified {
                assert_eq!(challenge(&site, &old["hub.callback"]), 200);
            }
            advance(Duration::from_secs(10)).await;
            let second = site.due_after(client, 2).await;
            let new = subscription(&mut posts, HUB).await;
            assert_eq!(challenge(&site, &old["hub.callback"]), 404);
            assert_ne!(new["hub.callback"], old["hub.callback"]);
            assert_eq!(challenge(&site, &new["hub.callback"]), 200);
            assert_eq!(second.duration_since(first).unwrap().as_secs(), 10);
            finish(client).await;
        },
    );
}

#[rstest::rstest]
#[case::persisted(HUB)]
#[case::in_memory_only(MEMORY_HUB)]
fn a_replacement_feed_can_withdraw_a_hub(#[case] hub: &'static str) {
    let env = TestEnv::new();
    let (requests, mut posts) = site_with_hub(move |hop| {
        let channel = if hop.headers.get("if-none-match").is_none() {
            document_hub(hub)
        } else {
            String::new()
        };
        (
            200,
            vec![
                ("etag".into(), "\"feed\"".into()),
                ("content-type".into(), "application/rss+xml".into()),
            ],
            format!("<rss version=\"2.0\"><channel><title>Feed</title>{channel}</channel></rss>"),
        )
    });
    let site = FeedSite {
        engine: engine_with_site(Arc::clone(&requests)),
        requests,
    };
    crawl_on(
        &site.engine,
        || listener_dependencies(&env),
        async |client| {
            start(client, websub_settings()).await;
            site.due_after(client, 1).await;
            let initial = subscription(&mut posts, hub).await;
            advance(Duration::from_hours(24)).await;
            site.due_after(client, 2).await;
            assert_eq!(challenge(&site, &initial["hub.callback"]), 404);
            finish(client).await;
        },
    );
}
