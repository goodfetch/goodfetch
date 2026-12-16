//! A proxy's limits over stdio (spec #577, ticket #709), through
//! `goodfetch-protocol`'s types, against the Proving ground's forward
//! proxies and the per-user Politeness file the engine shares them in
//! (ADRs 0053, 0088 and 0098): a site's 429 met on a program's Session
//! through a proxy is the site's, writing nothing to Politeness's domain
//! limits and lowering no proxy ceiling, while the proxy's own 429 does; a
//! Proxy provider's proxy that is down lowers none either.

use std::collections::BTreeSet;

use goodfetch_test_support::{ProvingGround, TestEnv, browser_cache};
use rusqlite::Connection;
use serde_json::{Map, Value, json};

use crate::page::opened;

const SEED: u64 = 709;

/// The Politeness file's domain limits, which Foxhound's crawls write: one
/// row a test plants before the engine starts.
const DOMAIN_LIMITS: &str =
    "CREATE TABLE domain_limits (key TEXT NOT NULL PRIMARY KEY, ready_at INTEGER,
         backoff INTEGER, ceiling INTEGER, ceiling_changed_at INTEGER, last_start INTEGER) STRICT;
     INSERT INTO domain_limits VALUES ('scope.test', NULL, NULL, 4, 1767603600000, 1767603600000);";

/// Every row of `table` in the Politeness file at `file`, each as text.
#[expect(
    clippy::disallowed_methods,
    reason = "the test's own SQLite read, on no Shared path (ADR 0138)"
)]
fn rows(file: &std::path::Path, table: &str) -> Vec<String> {
    let connection = Connection::open(file).unwrap();
    let mut statement = connection
        .prepare(&format!("SELECT * FROM {table} ORDER BY 1"))
        .unwrap();
    let columns = statement.column_count();
    statement
        .query_map([], |row| {
            (0..columns)
                .map(|column| {
                    row.get::<_, rusqlite::types::Value>(column)
                        .map(|value| format!("{value:?}"))
                })
                .collect::<rusqlite::Result<Vec<_>>>()
                .map(|values| values.join("|"))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// The ceiling the Politeness file holds for each proxy key, by key.
#[expect(
    clippy::disallowed_methods,
    reason = "the test's own SQLite read, on no Shared path (ADR 0138)"
)]
pub(crate) fn ceilings(file: &std::path::Path) -> BTreeSet<(String, Option<i64>)> {
    let connection = Connection::open(file).unwrap();
    let mut statement = connection
        .prepare("SELECT key, ceiling FROM proxy_limits ORDER BY key")
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// Covers: `story:5-90`, `story:5-91`, `setting:proxy.server`, `setting:proxy.username`
#[test]
fn a_sites_429_through_a_proxy_writes_no_domain_limit_and_no_proxy_ceiling_where_the_proxy_itself_does()
 {
    let env = TestEnv::new();
    let file = env.home().join("politeness.sqlite");
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    Connection::open(&file)
        .unwrap()
        .execute_batch(DOMAIN_LIMITS)
        .unwrap();
    let planted = rows(&file, "domain_limits");
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let proxies = proving_ground.description().fixtures.proxies;
    let (open, limited) = (
        format!("http://{}", proxies["open"]),
        format!("http://{}", proxies["limited"]),
    );
    let mut settings = Map::new();
    settings.insert(
        "proxy".to_owned(),
        json!({ "server": open, "username": "site" }),
    );
    let mut engine =
        crate::page::started_with(&env, &cache, &proving_ground, "program", &settings, |_| {});
    let site = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "program" })));
    let opened_session = engine.ask(3,
        "run.new_session",
        &json!({ "run_id": "program", "settings": { "proxy": { "server": limited, "username": "own" } } }),
    );
    let mut own = Vec::new();
    for id in [4, 5] {
        own.push(opened(&engine.ask(
            id,
            "session.new_page",
            &json!({ "session_id": opened_session["result"]["session_id"] }),
        )));
    }

    let sites = engine.ask(6,
        "page.goto",
        &json!({ "page_id": site.page_id, "url": proving_ground.url("scope.test", "/quiet?mark=site&status=429") }),
    );
    for (id, page) in [(7, &own[0]), (8, &own[1])] {
        engine.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "page.goto",
            "params": { "page_id": page.page_id, "url": proving_ground.url("scope.test", &format!("/quiet?mark=own-{id}")) },
        }));
    }
    let mut answered: Vec<Value> = Vec::new();
    while answered.len() < 2 {
        let message = engine.next().expect("the engine answers both navigations");
        if message.get("method").is_none() && [json!(7), json!(8)].contains(&message["id"]) {
            answered.push(message);
        }
    }
    let _ = engine.ask(9, "run.finish", &json!({ "run_id": "program" }));
    let _ = engine.finish();

    let mut codes = answered
        .iter()
        .map(|answer| answer["error"]["data"]["code"].clone())
        .collect::<Vec<_>>();
    codes.sort_by_key(ToString::to_string);
    assert_eq!(
        (
            sites["error"]["data"]["code"] == json!("proxy_unavailable"),
            codes,
            rows(&file, "domain_limits") == planted,
            ceilings(&file),
        ),
        (
            false,
            vec![json!("proxy_unavailable"), Value::Null],
            true,
            BTreeSet::from([
                (format!("proxy {limited} own"), Some(1)),
                (format!("proxy {open} site"), None),
            ]),
        )
    );
}

/// A Proxy provider's proxy that is down: the Session's relay cannot reach
/// it, so a plain URL meets the relay's own 502 and a tunnelled one a tunnel
/// the relay could not open. Both raise `proxy_unavailable`, and neither is
/// the proxy refusing a request, so its learned ceiling stays unset.
///
/// Covers: `story:5-90`, `setting:proxy.provider`, `setting:proxy.providers`, `error:proxy_unavailable`
#[test]
fn a_provider_proxy_that_is_down_raises_proxy_unavailable_and_lowers_no_ceiling() {
    let env = TestEnv::new();
    let file = env.home().join("politeness.sqlite");
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let down = proving_ground.description().fixtures.proxies["down"].clone();
    env.user_configuration(&format!(
        "[settings.proxy.providers.list]\nservers = [{{ server = \"http://{down}\", kind = \"datacenter\" }}]\n"
    ));
    let mut settings = Map::new();
    settings.insert("proxy".to_owned(), json!({ "provider": "list" }));
    let mut engine =
        crate::page::started_with(&env, &cache, &proving_ground, "down", &settings, |_| {});
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "down" })));

    let plain = engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": "http://scope.test/quiet?mark=plain" }),
    );
    let tunnelled = engine.ask(
        4,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": "https://scope.test/quiet?mark=tunnelled" }),
    );
    let _ = engine.ask(5, "run.finish", &json!({ "run_id": "down" }));
    let _ = engine.finish();

    assert_eq!(
        (
            plain["error"]["data"]["code"].clone(),
            tunnelled["error"]["data"]["code"].clone(),
            ceilings(&file),
        ),
        (
            json!("proxy_unavailable"),
            json!("proxy_unavailable"),
            BTreeSet::from([(format!("proxy http://{down} "), None)]),
        )
    );
}

/// A navigation `proxy.bypass` sends around the proxy reaches the site
/// directly, so it takes none of the proxy's Permits: the proxy's key never
/// starts a request.
///
/// Covers: `story:5-90`, `setting:proxy.bypass`
#[test]
fn a_navigation_proxy_bypass_sends_around_the_proxy_takes_none_of_its_permits() {
    let env = TestEnv::new();
    let file = env.home().join("politeness.sqlite");
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let open = format!(
        "http://{}",
        proving_ground.description().fixtures.proxies["open"]
    );
    let mut settings = Map::new();
    settings.insert(
        "proxy".to_owned(),
        json!({ "server": open, "username": "bypassing", "bypass": "scope.test" }),
    );
    let mut engine = crate::page::started_with(
        &env,
        &cache,
        &proving_ground,
        "bypassing",
        &settings,
        |_| {},
    );
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "bypassing" })));

    let navigated = engine.ask(3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": proving_ground.url("scope.test", "/quiet?mark=bypassed") }),
    );
    let _ = engine.ask(4, "run.finish", &json!({ "run_id": "bypassing" }));
    let _ = engine.finish();

    assert_eq!(
        (
            navigated["result"]["response"]["status"].clone(),
            rows(&file, "proxy_limits")
        ),
        (json!(200), Vec::<String>::new())
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "controlled loopback proxy/origin fixtures run on dedicated OS threads in an integration test (ADR 0059)"
)]
#[expect(
    clippy::disallowed_types,
    reason = "controlled loopback proxy/origin fixtures use std::net and std::sync::Mutex on dedicated test threads (ADR 0060)"
)]
mod controlled_sends {
    use std::io::{Read as _, Write as _};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::Duration;

    fn read_http_head(stream: &mut TcpStream) -> Option<String> {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 1024];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return None,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() > 64 * 1024 {
                        return None;
                    }
                }
            }
        }
        Some(String::from_utf8_lossy(&buf).into_owned())
    }

    type OnRequest = Arc<dyn Fn(&str) + Send + Sync>;

    pub(super) fn create_dir_all(path: &std::path::Path) {
        std::fs::create_dir_all(path).unwrap();
    }

    pub(super) struct CountingOrigin {
        pub(super) addr: SocketAddr,
        paths: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl CountingOrigin {
        pub(super) fn start(on_request: Option<OnRequest>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let paths = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));

            let paths_c = Arc::clone(&paths);
            let stop_c = Arc::clone(&stop);
            let thread = std::thread::spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let paths = Arc::clone(&paths_c);
                            let on_request = on_request.clone();
                            let _ = stream.set_nonblocking(false);
                            std::thread::spawn(move || {
                                let Some(head) = read_http_head(&mut stream) else {
                                    return;
                                };
                                let path = head
                                    .lines()
                                    .next()
                                    .and_then(|line| line.split_whitespace().nth(1))
                                    .unwrap_or("/")
                                    .to_owned();
                                paths.lock().unwrap().push(path.clone());
                                if let Some(hook) = &on_request {
                                    hook(&path);
                                }
                                let response = if path == "/redirect" {
                                    format!(
                                        "HTTP/1.1 302 Found\r\nLocation: http://proxied.test:{}/after\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                        addr.port()
                                    )
                                } else if path == "/redirect-then-break" {
                                    format!(
                                        "HTTP/1.1 302 Found\r\nLocation: http://proxied.test:{}/after-take-fail\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                        addr.port()
                                    )
                                } else {
                                    let body = "<html><head><link rel=\"icon\" href=\"data:,\"></head><body>ok</body></html>";
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                        body.len()
                                    )
                                };
                                let _ = stream.write_all(response.as_bytes());
                                let _ = stream.shutdown(std::net::Shutdown::Both);
                            });
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                addr,
                paths,
                stop,
                thread: Some(thread),
            }
        }

        pub(super) fn paths(&self) -> Vec<String> {
            self.paths.lock().unwrap().clone()
        }
    }

    impl Drop for CountingOrigin {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    pub(super) struct CountingProxy {
        pub(super) addr: SocketAddr,
        hits: Arc<AtomicUsize>,
        targets: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl CountingProxy {
        pub(super) fn start(origin_addr: SocketAddr) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let targets = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));

            let hits_c = Arc::clone(&hits);
            let targets_c = Arc::clone(&targets);
            let stop_c = Arc::clone(&stop);
            let thread = std::thread::spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut client, _)) => {
                            let hits = Arc::clone(&hits_c);
                            let targets = Arc::clone(&targets_c);
                            let _ = client.set_nonblocking(false);
                            std::thread::spawn(move || {
                                let Some(head) = read_http_head(&mut client) else {
                                    return;
                                };
                                hits.fetch_add(1, Ordering::SeqCst);
                                let mut lines = head.lines();
                                let first = lines.next().unwrap_or_default();
                                let mut parts = first.split_whitespace();
                                let method = parts.next().unwrap_or("GET");
                                let raw_target = parts.next().unwrap_or("/");
                                targets.lock().unwrap().push(raw_target.to_owned());
                                let path = url::Url::parse(raw_target).map_or_else(
                                    |_| raw_target.to_owned(),
                                    |u| u.path().to_owned(),
                                );
                                if let Ok(mut upstream) = TcpStream::connect(origin_addr) {
                                    let _ = upstream.set_read_timeout(Some(Duration::from_secs(5)));
                                    let mut forwarded = format!("{method} {path} HTTP/1.1\r\n");
                                    for line in lines {
                                        if line.is_empty() {
                                            break;
                                        }
                                        if !line
                                            .to_ascii_lowercase()
                                            .starts_with("proxy-connection:")
                                        {
                                            forwarded.push_str(line);
                                            forwarded.push_str("\r\n");
                                        }
                                    }
                                    forwarded.push_str("Connection: close\r\n\r\n");
                                    if upstream.write_all(forwarded.as_bytes()).is_ok() {
                                        let mut buf = Vec::new();
                                        let _ = upstream.read_to_end(&mut buf);
                                        let _ = client.write_all(&buf);
                                        let _ = client.shutdown(std::net::Shutdown::Both);
                                    }
                                }
                            });
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                addr,
                hits,
                targets,
                stop,
                thread: Some(thread),
            }
        }

        pub(super) fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }

        pub(super) fn targets(&self) -> Vec<String> {
            self.targets.lock().unwrap().clone()
        }
    }

    impl Drop for CountingProxy {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    pub(super) fn start_collie_run(
        env: &goodfetch_test_support::TestEnv,
        cache: &std::path::Path,
        run_id: &str,
        settings: &serde_json::Map<String, serde_json::Value>,
    ) -> goodfetch_test_client::Attached {
        use goodfetch_protocol::catalog::Product;
        use goodfetch_test_client::{Attached, Hello};
        use goodfetch_test_support::BROWSERS_PATH_VARIABLE;

        let mut engine = Attached::start_with(
            env,
            env!("CARGO_BIN_EXE_goodfetch-collie"),
            crate::page::BROWSER_DEADLINE,
            |command| {
                command.env(BROWSERS_PATH_VARIABLE, cache);
            },
        );
        engine.send(&Hello::needing(Product::Collie).message());
        let _ = engine.next();
        let mut settings = settings.clone();
        if let Some(serde_json::Value::Object(resolve)) = settings
            .get("network")
            .and_then(|network| network.get("resolve"))
        {
            let hosts: Vec<String> = resolve.keys().cloned().collect();
            crate::page::allow_private(&mut settings, &hosts);
        }
        let started = engine.ask(
            1,
            "run.start",
            &serde_json::json!({ "run_id": run_id, "settings": settings }),
        );
        assert!(started.get("result").is_some(), "{started}");
        engine
    }
}

/// Collie end-to-end against a controlled forward proxy and controlled origin:
/// when the Politeness store cannot open, both an initial proxied hop and a
/// redirect hop from a `proxy.bypass` direct route are withheld unsent with
/// `run_state_unavailable` (`retryable: false`), zero sends reach the proxy,
/// and zero withheld hops fall back directly to the origin (#4904, AC 1).
#[test]
fn a_store_open_failure_withholds_proxied_initial_and_redirect_hops_with_zero_sends() {
    let env = TestEnv::new();
    // Make `politeness.sqlite` a directory so SQLite open fails deterministically.
    controlled_sends::create_dir_all(&env.home().join("politeness.sqlite"));
    let cache = browser_cache(&env).unwrap();
    let origin = controlled_sends::CountingOrigin::start(None);
    let proxy = controlled_sends::CountingProxy::start(origin.addr);

    let mut settings = Map::new();
    settings.insert(
        "proxy".to_owned(),
        json!({
            "server": format!("http://{}", proxy.addr),
            "username": "open-fail",
            "bypass": "direct.test",
        }),
    );
    settings.insert(
        "politeness".to_owned(),
        json!({ "proxy": { "concurrency": 1 } }),
    );
    settings.insert(
        "network".to_owned(),
        json!({
            "resolve": {
                "proxied.test": ["127.0.0.1"],
                "direct.test": ["127.0.0.1"],
            }
        }),
    );
    let mut engine = controlled_sends::start_collie_run(&env, &cache, "store-open-fail", &settings);
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "store-open-fail" })));

    // 1. Initial proxied hop -> withheld unsent with zero sends to proxy or origin.
    let initial = engine.ask(
        3,
        "page.goto",
        &json!({
            "page_id": page.page_id,
            "url": format!("http://proxied.test:{}/initial", origin.addr.port()),
        }),
    );
    assert_eq!(
        initial["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "{initial}"
    );
    assert_eq!(
        initial["error"]["data"]["retryable"],
        json!(false),
        "{initial}"
    );
    assert_eq!(
        proxy.hits(),
        0,
        "zero sends may reach the proxy: {:?}",
        proxy.targets()
    );
    assert!(
        origin.paths().is_empty(),
        "zero sends may fall back to origin: {:?}",
        origin.paths()
    );

    // 2. Policy-authorized `proxy.bypass` direct hop reaches origin and returns 302 to
    //    `proxied.test/after` -> redirect hop is withheld unsent with zero sends to proxy
    //    and zero direct fallback to `/after`.
    let redirect = engine.ask(
        4,
        "page.goto",
        &json!({
            "page_id": page.page_id,
            "url": format!("http://direct.test:{}/redirect", origin.addr.port()),
        }),
    );
    assert_eq!(
        redirect["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "{redirect}"
    );
    assert_eq!(
        redirect["error"]["data"]["retryable"],
        json!(false),
        "{redirect}"
    );
    assert_eq!(
        proxy.hits(),
        0,
        "zero sends may reach the proxy: {:?}",
        proxy.targets()
    );
    assert_eq!(
        origin.paths(),
        vec!["/redirect".to_owned()],
        "only the bypassed hop may reach origin; redirect hop must never fall back to direct"
    );

    let _ = engine.ask(5, "run.finish", &json!({ "run_id": "store-open-fail" }));
    let _ = engine.finish();
}

/// Collie end-to-end against a controlled forward proxy and controlled origin:
/// after an ordinary proxied hop succeeds, breaking `proxy_limits` mid-redirect
/// causes permit-take failure to withhold both the redirected proxied hop and a
/// subsequent initial proxied hop unsent with `run_state_unavailable` and zero
/// leaked sends to proxy or origin (#4904, AC 1).
#[expect(
    clippy::disallowed_methods,
    reason = "test injects a real SQLite schema fault into politeness.sqlite to trigger permit-take failure"
)]
#[test]
fn a_permit_take_failure_withholds_proxied_redirect_and_initial_hops_with_zero_sends() {
    let env = TestEnv::new();
    let politeness_file = env.home().join("politeness.sqlite");
    let cache = browser_cache(&env).unwrap();

    let politeness_for_hook = politeness_file.clone();
    let origin =
        controlled_sends::CountingOrigin::start(Some(std::sync::Arc::new(move |path: &str| {
            if path == "/redirect-then-break" {
                let conn = Connection::open(&politeness_for_hook).unwrap();
                conn.busy_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                conn.execute_batch("DROP TABLE proxy_limits;").unwrap();
            }
        })));
    let proxy = controlled_sends::CountingProxy::start(origin.addr);

    let mut settings = Map::new();
    settings.insert(
        "proxy".to_owned(),
        json!({
            "server": format!("http://{}", proxy.addr),
            "username": "take-fail",
        }),
    );
    settings.insert(
        "politeness".to_owned(),
        json!({ "delegation": false, "proxy": { "concurrency": 1 } }),
    );
    settings.insert(
        "network".to_owned(),
        json!({
            "resolve": {
                "proxied.test": ["127.0.0.1"],
            }
        }),
    );
    let mut engine =
        controlled_sends::start_collie_run(&env, &cache, "permit-take-fail", &settings);
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "permit-take-fail" })));

    // 1. Ordinary proxied hop succeeds through the controlled proxy and origin.
    let ok = engine.ask(
        3,
        "page.goto",
        &json!({
            "page_id": page.page_id,
            "url": format!("http://proxied.test:{}/ok", origin.addr.port()),
        }),
    );
    assert_eq!(ok["result"]["response"]["status"], json!(200), "{ok}");
    assert_eq!(
        proxy.hits(),
        1,
        "ordinary hop hits proxy once: {:?}",
        proxy.targets()
    );
    assert_eq!(origin.paths(), vec!["/ok".to_owned()]);

    // 2. Permitted hop reaches origin, drops `proxy_limits`, and redirects 302 ->
    //    redirect hop's permit-take fails and is withheld unsent with zero leaked sends.
    let redirect_fail = engine.ask(
        4,
        "page.goto",
        &json!({
            "page_id": page.page_id,
            "url": format!("http://proxied.test:{}/redirect-then-break", origin.addr.port()),
        }),
    );
    assert_eq!(
        redirect_fail["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "{redirect_fail}"
    );
    assert_eq!(
        redirect_fail["error"]["data"]["retryable"],
        json!(false),
        "{redirect_fail}"
    );
    assert_eq!(
        proxy.hits(),
        2,
        "only /ok and /redirect-then-break may hit proxy: {:?}",
        proxy.targets()
    );
    assert_eq!(
        origin.paths(),
        vec!["/ok".to_owned(), "/redirect-then-break".to_owned()],
        "redirect target must never reach origin via proxy or direct fallback"
    );

    // 3. Subsequent initial proxied hop also fails permit-take and sends zero bytes.
    let initial_fail = engine.ask(
        5,
        "page.goto",
        &json!({
            "page_id": page.page_id,
            "url": format!("http://proxied.test:{}/initial-after-take-fail", origin.addr.port()),
        }),
    );
    assert_eq!(
        initial_fail["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "{initial_fail}"
    );
    assert_eq!(
        proxy.hits(),
        2,
        "initial hop after take failure must not reach proxy: {:?}",
        proxy.targets()
    );
    assert_eq!(
        origin.paths(),
        vec!["/ok".to_owned(), "/redirect-then-break".to_owned()],
        "initial hop after take failure must not fall back to origin"
    );

    let _ = engine.ask(6, "run.finish", &json!({ "run_id": "permit-take-fail" }));
    let _ = engine.finish();
}
