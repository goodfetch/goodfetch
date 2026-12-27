//! A standing feed can revalidate without sending its document again (ADR 0139).
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_protocol::point_in_time::from_rfc3339;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::super::{Client, Reply, crawl_on, dependencies};
use super::{ScriptedSite, advance, engine_with_site, progress_matching};

const FEED: &str = "https://revalidate.test/feed.xml";
const HUB: &str = "https://hub.example/push";
const RUN: &str = "conditional-feed";

struct FeedSite {
    engine: goodfetch_engine::Engine,
    requests: Arc<ScriptedSite>,
}

impl FeedSite {
    fn new(channel: String, hub_on: Option<u16>) -> (Self, mpsc::UnboundedReceiver<Vec<u8>>) {
        let (posts, subscriptions) = mpsc::unbounded_channel();
        let requests = Arc::new(ScriptedSite {
            recorded: std::sync::Mutex::new(Vec::new()),
            respond: Box::new(move |hop| {
                if hop.url.as_str() == HUB {
                    posts.send(hop.body.as_deref().unwrap().to_vec()).unwrap();
                    return (202, vec![], String::new());
                }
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
            }),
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
    assert_eq!(site.reads(), 2);
    assert_eq!(next.duration_since(first).unwrap().as_secs(), seconds);
}

fn listener(env: &TestEnv) -> goodfetch_engine::Dependencies {
    let deps = dependencies(env, RunStateOptions::default());
    let files = goodfetch_engine::settings::SettingsFiles::of(
        &deps.home,
        &goodfetch_protocol::connection::ProductVersion::parse("1.4.0").unwrap(),
    );
    let mut config = std::fs::read_to_string(files.user_configuration()).unwrap();
    config.push_str("\n[settings.http_listener]\npublic_url = \"https://crawler.example\"\n");
    std::fs::write(files.user_configuration(), config).unwrap();
    deps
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

async fn subscription(
    posts: &mut mpsc::UnboundedReceiver<Vec<u8>>,
) -> std::collections::HashMap<String, String> {
    let post = tokio::time::timeout(Duration::from_secs(30), posts.recv())
        .await
        .expect("hub announcement before the next feed poll")
        .unwrap();
    goodfetch_engine::websub::parse_form_urlencoded(&post)
}

#[rstest::rstest]
#[case::response_link(String::new(), Some(304))]
#[case::unverified_document_hub(format!(r#"<atom:link xmlns:atom="http://www.w3.org/2005/Atom" rel="hub" href="{HUB}"/>"#), None)]
fn a_revalidated_feed_subscribes_to_the_current_hub(
    #[case] channel: String,
    #[case] announce_on: Option<u16>,
) {
    let env = TestEnv::new();
    let (site, mut subscriptions) = FeedSite::new(channel, announce_on);
    let (post, _) = crawl_on(
        &site.engine,
        || listener(&env),
        async |client| {
            start(client, websub_settings()).await;
            site.due_after(client, 1).await;
            if announce_on.is_none() {
                let _unverified = subscription(&mut subscriptions).await;
            }
            advance(Duration::from_hours(24)).await;
            site.due_after(client, 2).await;
            let post = subscription(&mut subscriptions).await;
            finish(client).await;
            post
        },
    );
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
        || listener(&env),
        async |client| {
            start(client, websub_settings()).await;
            site.due_after(client, 1).await;
            let form = subscription(&mut subscriptions).await;
            let id = form["hub.callback"]
                .strip_prefix("https://crawler.example/v1/websub/")
                .unwrap();
            let query = format!(
                "hub.mode=subscribe&hub.topic={}&hub.challenge=verified&hub.lease_seconds=604800",
                goodfetch_engine::websub::encode_query_value(FEED)
            );
            let (status, _) =
                goodfetch_engine::websub::handle_get_challenge(site.engine.websub(), id, &query);
            assert_eq!(status, 200);
            advance(Duration::from_hours(12)).await;
            let second = site.due_after(client, 2).await;
            advance(Duration::from_hours(36)).await;
            let third = site.due_after(client, 3).await;
            finish(client).await;
            (second, third)
        },
    );
    assert_eq!(site.reads(), 3);
    assert_eq!(third.duration_since(second).unwrap().as_secs(), 129_600);
}
