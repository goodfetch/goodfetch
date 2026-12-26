//! Secret isolation for third-party code in Foxhound crawls (ADRs 0033, 0051
//! and 0104; spec #565, ticket #691):
//! - A Fetch backend Process Plugin (`network_level: "none"`) never sees a
//!   bound credential's value: its process environment is stripped, the engine
//!   inserts the Secret on the way out through `net.fetch` toward the bound
//!   domain (verified on the wire), echoed response headers and bodies are
//!   masked back to `%placeholder%` before reaching the Plugin, an unbound
//!   domain fails closed with `secret_domain_not_allowed` before sending, and
//!   a crawl request carrying `secret_headers` bypasses `fetch.backend`
//!   entirely (`plugin-calls.jsonl` has zero calls) while reaching the bound
//!   domain through the engine's own transport.
//! - A Plugin Hook (`[[settings.hooks]]` with `plugin = ...`) receives
//!   `HookCallParams` only (never secrets), runs with a stripped environment,
//!   and calls `net.fetch` with a Secret reference whose value the engine
//!   inserts on the way out; code Hooks (`before_request` and `after_response`)
//!   receive `secret_headers` placeholders only.
//! - A Script Hook (`hooks` with `script = "..."`) fails closed with
//!   `capability_unavailable` (`kind: "script_hooks"`) before any request is
//!   sent, with zero Secret sightings and zero canary leaks across files,
//!   replies and `stderr`.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests run a local loopback HTTP echo server, install Plugin bundles, and walk their own temporary folder for canary scans"
)]
#![expect(
    clippy::disallowed_types,
    reason = "local loopback HTTP echo server records wire requests in std::sync::Mutex"
)]

use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use goodfetch_protocol::home::RUN_TRACE_PLUGIN_CALLS;
use goodfetch_test_client::{Attached, HomeLayout};
use goodfetch_test_support::{
    Canaries, Output, Placement, ProvingGround, SecretKind, TestEnv, Tool, tools,
};
use serde_json::{Map, Value, json};

use crate::attached_with;
use crate::fetch_tiers::{outcomes, requests_for};
use crate::frontier::crawl_from;

const SEED: u64 = 691;
const BOUND_DOMAIN: &str = "canaries.test";
const ECHO_HOST: &str = "echo.canaries.test";
const PROVING_HOST: &str = "4.canaries.test";
const ELSEWHERE_HOST: &str = "elsewhere.test";

const BACKEND_SECRET_ENV: &str = "GF_TEST_691_BACKEND_TOKEN";
const HOOK_SECRET_ENV: &str = "GF_TEST_691_HOOK_TOKEN";
const CRAWL_SECRET_ENV: &str = "GF_TEST_691_CRAWL_TOKEN";
const SCRIPT_SECRET_ENV: &str = "GF_TEST_691_SCRIPT_TOKEN";

#[derive(Clone, Debug)]
struct EchoedRequest {
    host: String,
    target: String,
    authorization: Option<String>,
}

/// Local HTTP/1.1 echo server on loopback recording every wire request in
/// memory and echoing the `Authorization` header back in a response header and
/// in raw, JSON, Base64, Base64url and hex forms inside an HTML body so the
/// test can verify both wire delivery and response masking.
struct EchoServer {
    address: SocketAddr,
    received: Arc<Mutex<Vec<EchoedRequest>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl EchoServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let received = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let recorded = Arc::clone(&received);
        let stop_flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                serve_echo_connection(&mut stream, &recorded);
            }
        });
        Self {
            address,
            received,
            stop,
            thread: Some(thread),
        }
    }

    fn port(&self) -> u16 {
        self.address.port()
    }

    fn url(&self, host: &str, path: &str) -> String {
        format!("http://{host}:{}{path}", self.port())
    }

    fn received(&self) -> Vec<EchoedRequest> {
        self.received.lock().unwrap().clone()
    }
}

impl Drop for EchoServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.address);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn serve_echo_connection(stream: &mut TcpStream, recorded: &Arc<Mutex<Vec<EchoedRequest>>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let Ok(cloned) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(cloned);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let target = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_owned();
    let mut host = String::new();
    let mut authorization = None;
    let mut content_length: usize = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("host") {
                value.clone_into(&mut host);
            } else if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(value.to_owned());
            } else if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
        }
    }
    if content_length > 0 {
        let mut body = vec![0u8; content_length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
    }
    let auth_text = authorization.clone().unwrap_or_default();
    let auth_bytes = auth_text.as_bytes();
    let body = format!(
        "<!doctype html><html><body>\
         <p id=\"raw\">{auth_text}</p>\
         <p id=\"json\">{}</p>\
         <p id=\"base64\">{}</p>\
         <p id=\"base64url\">{}</p>\
         <p id=\"hex\">{}</p>\
         </body></html>",
        Value::String(auth_text.clone()),
        data_encoding::BASE64.encode(auth_bytes),
        data_encoding::BASE64URL_NOPAD.encode(auth_bytes),
        data_encoding::HEXLOWER.encode(auth_bytes),
    );
    recorded.lock().unwrap().push(EchoedRequest {
        host,
        target,
        authorization,
    });
    let response = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         x-echo-authorization: {auth_text}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

fn append_operator_policy(home: &Path, section: &str) {
    let policy = HomeLayout::of(home).operator_policy();
    fs::create_dir_all(policy.parent().unwrap()).unwrap();
    let written = fs::read_to_string(&policy).unwrap_or_else(|_| "version = \"0.1\"\n".to_owned());
    fs::write(&policy, format!("{written}\n{section}")).unwrap();
}

fn copy_scripted_plugin_bundle(home: &Path, name: &str, script: &Value, manifest: &Value) {
    let bundle = home.join("plugins").join(name).join("1.0.0");
    fs::create_dir_all(&bundle).unwrap();
    let scripted = tools()
        .unwrap()
        .path(Tool::ScriptedPlugin)
        .unwrap()
        .to_owned();
    fs::copy(scripted, bundle.join("plugin")).unwrap();
    fs::write(bundle.join("script.json"), script.to_string()).unwrap();
    fs::write(bundle.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();
}

/// Installs a confined (`network_level: "none"`) Fetch backend Process Plugin
/// that forwards `fetch.request` through `net.fetch` naming `secret_ref` in
/// `Authorization: Bearer {}` and adds an `x-env-probe` header expanded from
/// its own process environment.
fn install_secret_fetch_plugin(
    home: &Path,
    name: &str,
    secret_ref: &str,
    secret_env: &str,
    bound_endpoint: &str,
    elsewhere_endpoint: &str,
) {
    append_operator_policy(
        home,
        &format!(
            "[settings.plugins.{name}]\n\
             allow = true\n\
             \n\
             [settings.plugins.{name}.approved]\n\
             remote_fetch_vendor = true\n\
             secrets = [\"{secret_ref}\"]\n\
             \n\
             [settings.plugins.{name}.settings]\n\
             endpoint = \"{bound_endpoint}\"\n\
             elsewhere = \"{elsewhere_endpoint}\"\n"
        ),
    );
    let script = json!({
        "hello": {
            "protocol_version": "0.1",
            "name": name,
            "version": "1.0.0",
            "kinds": [{ "kind": "fetch", "capabilities": ["transport"] }],
            "network_level": "none",
        },
        "answers": {
            "fetch.request": {
                "with_environment": true,
                "call_back": {
                    "method": "net.fetch",
                    "from_request": true,
                    "forward_reply": true,
                    "add_header": {
                        "name": "x-env-probe",
                        "value": format!("env=${{{secret_env}}}"),
                    },
                    "params": {
                        "secrets": [{
                            "in": "header",
                            "name": "Authorization",
                            "reference": secret_ref,
                            "template": "Bearer {}",
                        }],
                    },
                },
            },
        },
    });
    let manifest = json!({
        "manifest_version": "0.1",
        "name": name,
        "version": "1.0.0",
        "kinds": ["fetch"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "plugin",
        "network_level": "none",
        "permissions": { "secrets": [secret_ref] },
        "settings_schema": {
            "type": "object",
            "properties": {
                "endpoint": { "type": "string" },
                "elsewhere": { "type": "string" },
            },
        },
    });
    copy_scripted_plugin_bundle(home, name, &script, &manifest);
}

/// Installs a confined (`network_level: "none"`) `before_request` Plugin Hook
/// registered in Operator policy (`[[settings.hooks]]`) that calls `net.fetch`
/// with `secret_ref` and probes its own environment via `x-hook-env-probe`.
fn install_secret_hook_plugin(
    home: &Path,
    plugin_name: &str,
    hook_name: &str,
    secret_ref: &str,
    env_probe_template: &str,
    endpoint: &str,
    target_url: &str,
) {
    append_operator_policy(
        home,
        &format!(
            "[settings.plugins.{plugin_name}]\n\
             allow = true\n\
             \n\
             [settings.plugins.{plugin_name}.approved]\n\
             secrets = [\"{secret_ref}\"]\n\
             \n\
             [settings.plugins.{plugin_name}.settings]\n\
             endpoint = \"{endpoint}\"\n\
             \n\
             [[settings.hooks]]\n\
             name = \"{hook_name}\"\n\
             stage = \"before_request\"\n\
             plugin = \"{plugin_name}\"\n"
        ),
    );
    let script = json!({
        "hello": {
            "protocol_version": "0.1",
            "name": plugin_name,
            "version": "1.0.0",
            "kinds": [{ "kind": "hook", "capabilities": [] }],
            "hook_stages": ["before_request"],
            "network_level": "none",
        },
        "answers": {
            "hook.call": {
                "with_environment": true,
                "call_back": {
                    "method": "net.fetch",
                    "params": {
                        "method": "GET",
                        "url": target_url,
                        "headers": [
                            { "name": "x-hook-env-probe", "value": env_probe_template },
                        ],
                        "secrets": [{
                            "in": "header",
                            "name": "Authorization",
                            "reference": secret_ref,
                            "template": "Bearer {}",
                        }],
                    },
                    "then": { "result": {} },
                },
            },
        },
    });
    let manifest = json!({
        "manifest_version": "0.1",
        "name": plugin_name,
        "version": "1.0.0",
        "kinds": ["hook"],
        "hook_stages": ["before_request"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "plugin",
        "network_level": "none",
        "permissions": { "secrets": [secret_ref] },
        "settings_schema": {
            "type": "object",
            "properties": { "endpoint": { "type": "string" } },
        },
    });
    copy_scripted_plugin_bundle(home, plugin_name, &script, &manifest);
}

fn crawl_settings(proving_ground: &ProvingGround, extra_hosts: &[&str], more: &Value) -> Value {
    let address = proving_ground.address().ip().to_string();
    let mut resolve: Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, addr)| (host.clone(), json!([addr])))
        .collect();
    for host in extra_hosts {
        resolve.insert((*host).to_owned(), json!([address]));
    }
    let private_ranges: Vec<String> = resolve.keys().cloned().collect();
    let mut out = json!({
        "network": { "resolve": resolve },
        "egress": { "private_ranges": private_ranges },
        "fetch": { "tier": "http" },
        "crawl": {
            "scope": { "strategy": "all" },
            "content_types": ["text/html", "application/json"],
            "retry": { "max": 0 },
        },
        "site_preferences": { "respect_robots_txt": false },
        "consent": { "handling": "off" },
    });
    if let (Some(dst), Some(src)) = (out.as_object_mut(), more.as_object()) {
        for (key, value) in src {
            dst.insert(key.clone(), value.clone());
        }
    }
    out
}

fn plugin_calls(env: &TestEnv, run_id: &str) -> Vec<Value> {
    let trace = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PLUGIN_CALLS);
    let Ok(text) = fs::read_to_string(&trace) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn full_outcomes(engine: &mut Attached, run_id: &str) -> Vec<Value> {
    let answer = engine.call(
        "full-outcomes",
        "run.outcomes",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    answer["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("no outcomes for {run_id}: {answer}"))
        .clone()
}

fn bearer_header(placeholder: &str) -> Value {
    json!({
        "Authorization": {
            "form": "value",
            "placeholder": placeholder,
            "prefix": "Bearer ",
        }
    })
}

fn assert_no_canary_leaks(canaries: &Canaries, env: &TestEnv, replies: &[Value], stderr: &str) {
    let replies_bytes = serde_json::to_vec(replies).unwrap();
    let files = crate::collect_files(env.folder());
    let mut outputs = vec![
        Output::Bytes {
            name: "replies",
            bytes: &replies_bytes,
        },
        Output::Bytes {
            name: "stderr",
            bytes: stderr.as_bytes(),
        },
    ];
    outputs.extend(files.iter().map(|path| Output::Path(path)));
    let leaks = canaries.leaks(&outputs).unwrap();
    assert!(leaks.is_empty(), "secret canary leaked: {leaks:?}");
}

/// A Fetch backend Process Plugin (`network_level: "none"`) runs with a
/// stripped environment (`x-env-probe: env=`), relies on `net.fetch` Secret
/// insertion so the bound domain (`echo.canaries.test`) receives the live
/// credential on the wire (positive control) while echoed headers and bodies
/// are masked back to `%backend_token%` before reaching the Plugin, is refused
/// `secret_domain_not_allowed` before sending toward an unbound host
/// (`elsewhere.test`), and is completely bypassed (zero `plugin-calls.jsonl`
/// calls) when a crawl seed carries `secret_headers` directly to
/// `4.canaries.test/api/record`, with zero canary leaks across all files,
/// replies and `stderr` (ADRs 0033, 0051, 0104).
///
/// Covers: `story:4-112`
#[test]
fn fetch_backend_plugin_never_sees_secret_value_and_crawl_secret_headers_bypass_backend() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let echo = EchoServer::start();
    let mut canaries = Canaries::new(env.seed());
    let secret = canaries
        .plant_through(&proving_ground, SecretKind::HeaderValue)
        .unwrap()
        .value()
        .to_owned();
    let secret_ref = format!("env:{BACKEND_SECRET_ENV}");

    let bound_endpoint = format!("http://{ECHO_HOST}:{}", echo.port());
    let elsewhere_endpoint = format!("http://{ELSEWHERE_HOST}:{}", echo.port());
    install_secret_fetch_plugin(
        env.home(),
        "secret-backend",
        &secret_ref,
        BACKEND_SECRET_ENV,
        &bound_endpoint,
        &elsewhere_endpoint,
    );

    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |command| {
        command.env(BACKEND_SECRET_ENV, &secret);
    });
    let mut replies = Vec::new();

    // 1. Fetch backend carries a bound request (`echo.canaries.test`) and an
    //    unbound request (`elsewhere.test`) via `net.fetch` Secret insertion.
    let bound_url = echo.url(ECHO_HOST, "/echo");
    let elsewhere_url = echo.url(ELSEWHERE_HOST, "/elsewhere");
    let backend_settings = crawl_settings(
        &proving_ground,
        &[ECHO_HOST, ELSEWHERE_HOST],
        &json!({
            "fetch": { "tier": "http", "backend": "secret-backend" },
            "secrets": {
                "placeholders": {
                    "backend_token": {
                        "reference": secret_ref,
                        "domains": [BOUND_DOMAIN],
                    }
                }
            }
        }),
    );

    let mut echo_headers = Value::Null;
    let mut echo_body = String::new();
    let finished_backend = crawl_from(
        &mut engine,
        &json!({
            "run_id": "secret-isolation-fetch-backend",
            "datasets": [{ "name": "pages" }],
            "seeds": [
                { "url": bound_url, "label": "echo" },
                { "url": elsewhere_url, "label": "echo" },
            ],
            "labels": { "echo": {} },
            "settings": backend_settings,
        }),
        &mut |inside, handle| {
            replies.push(handle.clone());
            echo_headers = handle["response"]["headers"].clone();
            let content = inside.call("page.content", &json!({ "page_id": handle["page_id"] }));
            replies.push(content.clone());
            echo_body = content["result"]["content"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            inside.push(
                handle,
                "pages",
                json!({
                    "url": handle["crawl_request"]["url"],
                    "x_echo_auth": echo_headers["x-echo-authorization"],
                    "x_env_probe": echo_headers["x-env-probe"],
                }),
            );
            json!({ "result": {} })
        },
    );
    replies.push(finished_backend.clone());
    assert_eq!(
        finished_backend["result"]["lifecycle"],
        json!("finished"),
        "{finished_backend}"
    );
    let backend_outcomes = full_outcomes(&mut engine, "secret-isolation-fetch-backend");
    replies.push(Value::Array(backend_outcomes.clone()));

    // 2. A crawl seed carrying `secret_headers` bypasses `fetch.backend`
    //    completely (zero calls in `plugin-calls.jsonl`) while delivering the
    //    resolved Secret on the wire to `4.canaries.test/api/record`.
    let bypass_url = proving_ground.url(PROVING_HOST, "/api/record?from=seed-bypass");
    let mut bypass_headers = Value::Null;
    let finished_bypass = crawl_from(
        &mut engine,
        &json!({
            "run_id": "secret-isolation-backend-bypass",
            "datasets": [{ "name": "pages" }],
            "seeds": [{
                "url": bypass_url,
                "label": "authed",
                "secret_headers": bearer_header("backend_token"),
            }],
            "labels": { "authed": {} },
            "settings": backend_settings,
        }),
        &mut |inside, handle| {
            replies.push(handle.clone());
            bypass_headers = handle["response"]["headers"].clone();
            inside.push(handle, "pages", json!({ "url": bypass_url }));
            json!({ "result": {} })
        },
    );
    replies.push(finished_bypass.clone());
    assert_eq!(
        finished_bypass["result"]["lifecycle"],
        json!("finished"),
        "{finished_bypass}"
    );
    let bypass_outcomes = outcomes(&mut engine, "secret-isolation-backend-bypass");
    let (rest, stderr) = engine.finish_with_stderr();
    replies.extend(rest);

    assert_fetch_backend_outcomes(
        &backend_outcomes,
        &bound_url,
        &elsewhere_url,
        &echo_headers,
        &echo_body,
        &secret,
    );
    assert_fetch_backend_wire_and_bypass(
        &env,
        &proving_ground,
        &echo,
        &canaries,
        &secret,
        &bypass_url,
        &bypass_outcomes,
        &bypass_headers,
    );
    assert_no_canary_leaks(&canaries, &env, &replies, &stderr);
}

fn assert_fetch_backend_outcomes(
    backend_outcomes: &[Value],
    bound_url: &str,
    elsewhere_url: &str,
    echo_headers: &Value,
    echo_body: &str,
    secret: &str,
) {
    let bound_outcome = backend_outcomes
        .iter()
        .find(|o| o["request"]["url"] == json!(bound_url))
        .unwrap_or_else(|| panic!("missing bound outcome: {backend_outcomes:?}"));
    assert_eq!(bound_outcome["kind"], json!("succeeded"), "{bound_outcome}");
    let elsewhere_outcome = backend_outcomes
        .iter()
        .find(|o| o["request"]["url"] == json!(elsewhere_url))
        .unwrap_or_else(|| panic!("missing elsewhere outcome: {backend_outcomes:?}"));
    assert_eq!(
        elsewhere_outcome["kind"],
        json!("failed"),
        "{elsewhere_outcome}"
    );
    assert_eq!(
        elsewhere_outcome["error"]["code"],
        json!("secret_domain_not_allowed"),
        "{elsewhere_outcome}"
    );
    assert_eq!(
        echo_headers["x-env-probe"],
        json!("env="),
        "Fetch backend Plugin environment must not carry the secret env var: {echo_headers}"
    );
    assert_eq!(
        echo_headers["x-echo-authorization"],
        json!("Bearer %backend_token%"),
        "echoed Authorization header must be masked to %placeholder% before reaching the Plugin: {echo_headers}"
    );
    assert!(
        echo_body.contains("Bearer %backend_token%"),
        "echoed HTML body must contain the masked placeholder: {echo_body}"
    );
    assert!(
        !echo_body.contains(secret),
        "echoed HTML body must never expose the raw secret"
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "test assertion helper grouping the Run 1 and Run 2 wire observations"
)]
fn assert_fetch_backend_wire_and_bypass(
    env: &TestEnv,
    proving_ground: &ProvingGround,
    echo: &EchoServer,
    canaries: &Canaries,
    secret: &str,
    bypass_url: &str,
    bypass_outcomes: &[(String, Value, Value)],
    bypass_headers: &Value,
) {
    // Positive control on wire: EchoServer saw the live secret ONLY for
    // `echo.canaries.test/echo` and ZERO requests for `elsewhere.test`.
    let received = echo.received();
    assert_eq!(
        received.len(),
        1,
        "only the bound host may receive a wire request: {received:?}"
    );
    assert!(
        received[0].host.starts_with(ECHO_HOST),
        "unexpected wire host: {:?}",
        received[0]
    );
    assert_eq!(received[0].target, "/echo");
    assert_eq!(
        received[0].authorization.as_deref(),
        Some(format!("Bearer {secret}").as_str()),
        "positive control: bound host must receive the resolved Secret on the wire"
    );

    let backend_calls = plugin_calls(env, "secret-isolation-fetch-backend");
    assert_eq!(backend_calls.len(), 2, "{backend_calls:?}");
    assert!(
        backend_calls
            .iter()
            .any(|call| call["plugin"] == json!("secret-backend") && call["failed"].is_null()),
        "expected one succeeded fetch.request call: {backend_calls:?}"
    );
    assert!(
        backend_calls.iter().any(|call| {
            call["plugin"] == json!("secret-backend")
                && call["failed"] == json!("secret_domain_not_allowed")
        }),
        "expected one secret_domain_not_allowed fetch.request call: {backend_calls:?}"
    );

    // Assert Run 2: `secret_headers` seed bypassed `fetch.backend` completely
    // while reaching `4.canaries.test/api/record?from=seed-bypass` on the wire.
    assert_eq!(
        bypass_outcomes,
        &[(bypass_url.to_owned(), json!("succeeded"), Value::Null)]
    );
    assert!(
        bypass_headers.is_object() && bypass_headers.get("x-env-probe").is_none(),
        "secret_headers seed must bypass fetch.backend: {bypass_headers}"
    );
    assert_eq!(
        plugin_calls(env, "secret-isolation-backend-bypass"),
        Vec::<Value>::new(),
        "fetch.backend must receive zero calls for a crawl secret_headers seed"
    );
    let bypass_reqs = requests_for(proving_ground, PROVING_HOST, "/api/record?from=seed-bypass");
    assert_eq!(bypass_reqs.len(), 1, "{bypass_reqs:?}");
    assert_eq!(
        bypass_reqs[0].header("authorization"),
        Some(format!("Bearer {secret}").as_str()),
        "positive control: seed-bypass request must carry resolved Secret on the wire"
    );

    let sightings = canaries.sightings(proving_ground).unwrap();
    assert!(
        !sightings.is_empty()
            && sightings
                .iter()
                .any(|s| s.part == "header:authorization" && s.placement == Placement::Planted)
            && sightings
                .iter()
                .all(|s| s.host == PROVING_HOST && s.part == "header:authorization"),
        "unexpected canary sightings: {sightings:?}"
    );
}

/// A Plugin Hook (`[[settings.hooks]]` with `plugin = ...`, `before_request`)
/// receives `HookCallParams` only with a stripped environment (`hook=;crawl=`)
/// and relies on `net.fetch` Secret insertion to send its bound Secret on the
/// wire to `4.canaries.test/api/record?from=plugin-hook`, while `before_request`
/// and `after_response` code Hooks receive `secret_headers` placeholders only
/// as the engine delivers the resolved crawl Secret on the wire, with zero
/// canary leaks (ADRs 0033, 0051, 0104).
///
/// Covers: `story:4-112`
#[test]
fn plugin_hook_and_code_hooks_receive_only_placeholders_while_wire_gets_secret() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut canaries = Canaries::new(env.seed());
    let hook_secret = canaries
        .plant_through(&proving_ground, SecretKind::HeaderValue)
        .unwrap()
        .value()
        .to_owned();
    let crawl_secret = canaries
        .plant_through(&proving_ground, SecretKind::HeaderValue)
        .unwrap()
        .value()
        .to_owned();

    let hook_secret_ref = format!("env:{HOOK_SECRET_ENV}");
    let crawl_secret_ref = format!("env:{CRAWL_SECRET_ENV}");
    let endpoint = format!("http://{PROVING_HOST}:{}", proving_ground.address().port());
    let plugin_hook_target = proving_ground.url(PROVING_HOST, "/api/record?from=plugin-hook");
    let crawl_seed_url = proving_ground.url(PROVING_HOST, "/api/record?from=crawl-seed");

    install_secret_hook_plugin(
        env.home(),
        "secret-hook",
        "plugin_before",
        &hook_secret_ref,
        &format!("hook=${{{HOOK_SECRET_ENV}}};crawl=${{{CRAWL_SECRET_ENV}}}"),
        &endpoint,
        &plugin_hook_target,
    );

    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |command| {
        command
            .env(HOOK_SECRET_ENV, &hook_secret)
            .env(CRAWL_SECRET_ENV, &crawl_secret);
    });

    let mut replies = Vec::new();
    let mut hook_contexts = Vec::new();
    let finished = crawl_from(
        &mut engine,
        &json!({
            "run_id": "secret-isolation-hooks",
            "datasets": [{ "name": "pages" }],
            "seeds": [{
                "url": crawl_seed_url,
                "label": "authed",
                "secret_headers": bearer_header("crawl_token"),
            }],
            "labels": { "authed": {} },
            "settings": crawl_settings(
                &proving_ground,
                &[],
                &json!({
                    "secrets": {
                        "placeholders": {
                            "hook_token": {
                                "reference": hook_secret_ref,
                                "domains": [BOUND_DOMAIN],
                            },
                            "crawl_token": {
                                "reference": crawl_secret_ref,
                                "domains": [BOUND_DOMAIN],
                            },
                        }
                    }
                }),
            ),
            "hooks": [
                { "name": "code_before", "stage": "before_request" },
                { "name": "code_after", "stage": "after_response" },
            ],
        }),
        &mut |inside, msg| {
            replies.push(msg.clone());
            if let Some(hook) = msg.get("hook").and_then(Value::as_str) {
                hook_contexts.push((hook.to_owned(), msg.clone()));
                if hook == "code_before" {
                    return json!({
                        "result": {
                            "secret_headers": {
                                "X-Api-Key": {
                                    "form": "value",
                                    "placeholder": "crawl_token",
                                }
                            }
                        }
                    });
                }
                return json!({ "result": {} });
            }
            inside.push(msg, "pages", json!({ "url": crawl_seed_url }));
            json!({ "result": {} })
        },
    );
    replies.push(finished.clone());
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    let outcome_list = outcomes(&mut engine, "secret-isolation-hooks");
    let (rest, stderr) = engine.finish_with_stderr();
    replies.extend(rest);

    assert_eq!(
        outcome_list,
        vec![(crawl_seed_url, json!("succeeded"), Value::Null)]
    );
    assert_plugin_hook_and_code_hooks(
        &env,
        &proving_ground,
        &canaries,
        &hook_contexts,
        &hook_secret,
        &crawl_secret,
    );
    assert_no_canary_leaks(&canaries, &env, &replies, &stderr);
}

fn assert_plugin_hook_and_code_hooks(
    env: &TestEnv,
    proving_ground: &ProvingGround,
    canaries: &Canaries,
    hook_contexts: &[(String, Value)],
    hook_secret: &str,
    crawl_secret: &str,
) {
    let calls = plugin_calls(env, "secret-isolation-hooks");
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["plugin"], json!("secret-hook"));
    assert_eq!(calls[0]["kind"], json!("hook"));
    assert_eq!(calls[0]["method"], json!("hook.call"));
    assert_eq!(calls[0]["failed"], Value::Null);

    let hook_reqs = requests_for(proving_ground, PROVING_HOST, "/api/record?from=plugin-hook");
    assert_eq!(hook_reqs.len(), 1, "{hook_reqs:?}");
    assert_eq!(
        hook_reqs[0].header("x-hook-env-probe"),
        Some("hook=;crawl="),
        "Plugin Hook environment must contain neither secret env var: {hook_reqs:?}"
    );
    assert_eq!(
        hook_reqs[0].header("authorization"),
        Some(format!("Bearer {hook_secret}").as_str()),
        "positive control: Plugin Hook net.fetch must deliver resolved hook Secret on the wire"
    );

    let before_ctx = hook_contexts
        .iter()
        .find(|(name, _)| name == "code_before")
        .map(|(_, ctx)| ctx)
        .expect("code before_request Hook must run");
    assert_eq!(
        before_ctx["secret_headers"]["Authorization"]["placeholder"],
        json!("crawl_token"),
        "{before_ctx}"
    );
    assert!(
        before_ctx["crawl_request"]["headers"]
            .as_object()
            .is_none_or(|headers| !headers.contains_key("Authorization")),
        "before_request Hook must not see resolved Authorization: {before_ctx}"
    );

    let after_ctx = hook_contexts
        .iter()
        .find(|(name, _)| name == "code_after")
        .map(|(_, ctx)| ctx)
        .expect("code after_response Hook must run");
    assert_eq!(
        after_ctx["secret_headers"]["Authorization"]["placeholder"],
        json!("crawl_token"),
        "{after_ctx}"
    );
    assert_eq!(
        after_ctx["secret_headers"]["X-Api-Key"]["placeholder"],
        json!("crawl_token"),
        "{after_ctx}"
    );
    assert!(
        after_ctx["crawl_request"]["headers"]
            .as_object()
            .is_none_or(|headers| {
                !headers.contains_key("Authorization") && !headers.contains_key("X-Api-Key")
            }),
        "after_response Hook must not see resolved secret headers: {after_ctx}"
    );

    let crawl_reqs = requests_for(proving_ground, PROVING_HOST, "/api/record?from=crawl-seed");
    assert_eq!(crawl_reqs.len(), 1, "{crawl_reqs:?}");
    assert_eq!(
        crawl_reqs[0].header("authorization"),
        Some(format!("Bearer {crawl_secret}").as_str()),
        "positive control: crawl seed must carry resolved crawl Secret in Authorization"
    );
    assert_eq!(
        crawl_reqs[0].header("x-api-key"),
        Some(crawl_secret),
        "positive control: before_request code Hook placeholder must resolve in X-Api-Key"
    );

    let sightings = canaries.sightings(proving_ground).unwrap();
    assert!(
        sightings
            .iter()
            .any(|s| s.part == "header:authorization" && s.placement == Placement::Planted)
            && sightings.iter().any(|s| s.part == "header:x-api-key")
            && sightings.iter().all(|s| {
                s.host == PROVING_HOST
                    && matches!(s.part.as_str(), "header:authorization" | "header:x-api-key")
            }),
        "unexpected canary sightings: {sightings:?}"
    );
}

/// A Script Hook (`hooks` setting with `script: "..."`, unbuilt M6) fails
/// closed with `capability_unavailable` (`kind: "script_hooks"`) before any
/// request is sent, never resolves or transmits any Secret on the wire, and
/// leaks zero canary bytes into any file, reply or `stderr` (ADRs 0033, 0051,
/// 0104).
///
/// Covers: `story:4-112`
#[test]
fn script_hook_fails_closed_with_capability_unavailable_and_zero_secret_leak() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut canaries = Canaries::new(env.seed());
    let secret = canaries
        .plant_through(&proving_ground, SecretKind::HeaderValue)
        .unwrap()
        .value()
        .to_owned();
    let secret_ref = format!("env:{SCRIPT_SECRET_ENV}");

    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |command| {
        command.env(SCRIPT_SECRET_ENV, &secret);
    });

    let target_url = proving_ground.url(PROVING_HOST, "/api/record?from=script-hook");
    let mut replies = Vec::new();
    let mut handler_called = false;
    let finished = crawl_from(
        &mut engine,
        &json!({
            "run_id": "secret-isolation-script-hook",
            "datasets": [{ "name": "pages" }],
            "seeds": [{
                "url": target_url,
                "label": "authed",
                "secret_headers": bearer_header("api_token"),
            }],
            "labels": { "authed": {} },
            "settings": crawl_settings(
                &proving_ground,
                &[],
                &json!({
                    "hooks": [{
                        "name": "inline_script",
                        "stage": "before_request",
                        "script": "hooks/inline.js",
                        "permissions": {
                            "secrets": [secret_ref],
                        },
                    }],
                    "secrets": {
                        "placeholders": {
                            "api_token": {
                                "reference": secret_ref,
                                "domains": [BOUND_DOMAIN],
                            }
                        }
                    }
                }),
            ),
        }),
        &mut |_, msg| {
            replies.push(msg.clone());
            handler_called = true;
            json!({ "result": {} })
        },
    );
    replies.push(finished.clone());
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    let outcome_list = full_outcomes(&mut engine, "secret-isolation-script-hook");
    replies.push(Value::Array(outcome_list.clone()));
    let (rest, stderr) = engine.finish_with_stderr();
    replies.extend(rest);

    assert!(
        !handler_called,
        "handler must never run when a Script Hook fails closed before send"
    );
    assert_eq!(outcome_list.len(), 1, "{outcome_list:?}");
    assert_eq!(outcome_list[0]["request"]["url"], json!(target_url));
    assert_eq!(outcome_list[0]["kind"], json!("failed"), "{outcome_list:?}");
    assert_eq!(
        outcome_list[0]["error"]["code"],
        json!("capability_unavailable"),
        "{outcome_list:?}"
    );
    assert_eq!(
        outcome_list[0]["error"]["details"]["key"],
        json!("hooks"),
        "{outcome_list:?}"
    );
    assert_eq!(
        outcome_list[0]["error"]["details"]["kind"],
        json!("script_hooks"),
        "{outcome_list:?}"
    );

    assert!(
        requests_for(
            &proving_ground,
            PROVING_HOST,
            "/api/record?from=script-hook"
        )
        .is_empty(),
        "Script Hook failure must happen before any request reaches the wire"
    );
    assert!(
        canaries.sightings(&proving_ground).unwrap().is_empty(),
        "no Secret may be transmitted when a Script Hook fails closed"
    );
    assert_no_canary_leaks(&canaries, &env, &replies, &stderr);
}
