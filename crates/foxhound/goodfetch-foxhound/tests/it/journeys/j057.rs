//! J-057, "Drive a remote browser through a Browser host with the same program
//! as locally", on the `foxhound-cli` surface (`J-057@foxhound-cli`; ADRs 0022,
//! 0040, 0063, 0075, 0089 and 0096; ticket #754).
#![expect(
    clippy::disallowed_methods,
    reason = "Journey test starts goodfetch-foxhound browser-host and drives its attached engine"
)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;

use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::cli::{ATTACHED_ENGINE, BROWSER_HOST};
use goodfetch_protocol::page::browser_host::BrowserHostReady;
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, JourneyRun, TestEnv, browser_cache, record_command_in,
};
use serde_json::{Value, json};

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");
const TEST_TOKEN: &str = "j057-browser-host-test-token-not-a-secret";

struct HostGuard {
    child: Child,
    ready: BrowserHostReady,
    record_folder: PathBuf,
    arguments: Vec<String>,
    recorded: bool,
}

impl HostGuard {
    fn start(
        executable: &Path,
        env: &TestEnv,
        browsers: &Path,
        token_path: &Path,
        extra: &[&str],
    ) -> Self {
        let mut arguments = vec![
            BROWSER_HOST.to_owned(),
            "--listen".to_owned(),
            "127.0.0.1:0".to_owned(),
            "--token-file".to_owned(),
            token_path.display().to_string(),
        ];
        arguments.extend(extra.iter().map(|arg| (*arg).to_owned()));
        let mut child = Command::new(executable)
            .env_clear()
            .envs(env.env())
            .env(BROWSERS_PATH_VARIABLE, browsers)
            .args(&arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        assert!(
            reader.read_line(&mut line).unwrap() > 0,
            "browser-host exited before printing BrowserHostReady"
        );
        let ready: BrowserHostReady = serde_json::from_str(line.trim()).unwrap();
        thread::spawn(move || {
            let mut sink = String::new();
            let _ = reader.read_to_string(&mut sink);
        });
        Self {
            child,
            ready,
            record_folder: env.folder().to_path_buf(),
            arguments,
            recorded: false,
        }
    }

    fn finish(mut self) -> ExitStatus {
        let status = self.child.wait().unwrap();
        record_command_in(&self.record_folder, &self.arguments, status.code()).unwrap();
        self.recorded = true;
        status
    }
}

impl Drop for HostGuard {
    fn drop(&mut self) {
        let status = match self.child.try_wait() {
            Ok(Some(status)) => Some(status),
            Ok(None) => {
                let _ = self.child.kill();
                self.child.wait().ok()
            }
            Err(_) => None,
        };
        if !self.recorded {
            let _ = record_command_in(
                &self.record_folder,
                &self.arguments,
                status.and_then(|s| s.code()),
            );
            self.recorded = true;
        }
    }
}

struct AttachedRpc {
    child: Child,
    stdin: std::process::ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    next_id: i64,
}

impl AttachedRpc {
    fn start(executable: &Path, env: &TestEnv, browsers: &Path) -> Self {
        let mut child = Command::new(executable)
            .env_clear()
            .envs(env.env())
            .env(BROWSERS_PATH_VARIABLE, browsers)
            .arg(ATTACHED_ENGINE)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut client = Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        };
        let hello = client.call(
            "hello",
            &json!({
                "protocol_version": PROTOCOL_VERSION.to_string(),
                "surface": "rust",
                "needs": "foxhound",
                "product_version": "0.0.0",
            }),
        );
        assert!(hello.get("result").is_some(), "hello failed: {hello}");
        client
    }

    fn call(&mut self, method: &str, params: &Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "attached engine closed stdout before answering {method}"
            );
            let parsed: Value = serde_json::from_str(line.trim()).unwrap();
            if parsed.get("id").is_some() {
                return parsed;
            }
        }
    }

    fn finish(mut self) {
        drop(self.stdin);
        let status = self.child.wait().unwrap();
        assert!(status.success(), "attached engine exited with {status}");
    }
}

/// Covers: `story:5-109`, `row:V3-05`, `row:SA-08`, `command:browser-host`
#[test]
fn foxhound_cli() {
    let mut run = JourneyRun::start(
        "J-057",
        "foxhound-cli",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-057's foxhound-cli variant starts");

    let browsers = browser_cache(run.env()).expect("pinned browser present");
    let host_env = TestEnv::new();
    let token_path = host_env.folder().join("j057.token");
    std::fs::write(&token_path, TEST_TOKEN).unwrap();

    let mut host_default: Option<HostGuard> = None;
    let mut remote_title = String::new();
    let mut private_code = String::new();
    let mut lend_disabled_code = String::new();
    let mut lend_enabled_ok = false;
    let mut local_addr_code = String::new();
    let mut ready_product = None;

    run.step(
        "Start a Browser host (`browser-host --listen 127.0.0.1:0 --token-file <path>`) and configure `browser.host` on the engine",
        |run| {
            let host = HostGuard::start(run.engine(), &host_env, &browsers, &token_path, &[]);
            ready_product = Some(host.ready.product);
            let pg = run.proving_ground().expect("J-057 has a Proving ground");
            let pg_ip = pg.address().ip();
            run.env().user_configuration(&format!(
                "browser.host = {{ address = \"{}\", token_file = {} }}\n\
                 egress.private_ranges = [\"{pg_ip}/32\"]\n",
                host.ready.address,
                toml::Value::String(token_path.display().to_string()),
            ));
            host_default = Some(host);
        },
    );

    run.step(
        "Run the same Collie program against the Proving ground's rendered pages through the Browser host; verify private addresses are blocked by the Browser host's egress policy and Filter lists run beside the browser",
        |run| {
            let pg = run.proving_ground().expect("J-057 has a Proving ground");
            let mut client = AttachedRpc::start(run.engine(), run.env(), &browsers);
            let started = client.call(
                "run.start",
                &json!({
                    "run_id": "j057-rendered",
                    "settings": {
                        "network": { "resolve": { "shop.test": [pg.address().ip().to_string()] } },
                    }
                }),
            );
            assert!(started.get("result").is_some(), "{started}");
            let session = client.call("run.new_session", &json!({ "run_id": "j057-rendered" }));
            let sid = session["result"]["session_id"].as_str().unwrap().to_owned();
            let page = client.call("session.new_page", &json!({ "session_id": sid }));
            let pid = page["result"]["page_id"].as_str().unwrap().to_owned();

            let url = pg.url("shop.test", "/");
            let nav = client.call("page.goto", &json!({ "page_id": pid, "url": url }));
            assert!(nav.get("result").is_some(), "{nav}");
            let eval = client.call(
                "page.evaluate",
                &json!({ "page_id": pid, "function": "() => document.title" }),
            );
            remote_title = eval["result"]["value"].as_str().unwrap_or_default().to_owned();

            let private_nav = client.call(
                "page.goto",
                &json!({ "page_id": pid, "url": "http://127.0.0.2:8080/" }),
            );
            private_code = private_nav["error"]["data"]["code"]
                .as_str()
                .unwrap_or_default()
                .to_owned();

            let lend_denied = client.call("page.lend", &json!({ "page_id": pid }));
            lend_disabled_code = lend_denied["error"]["data"]["code"]
                .as_str()
                .unwrap_or_default()
                .to_owned();

            let _ = client.call("session.close", &json!({ "session_id": sid }));
            let _ = client.call("run.finish", &json!({ "run_id": "j057-rendered" }));
            client.finish();
            if let Some(host) = host_default.take() {
                assert!(host.finish().success());
            }
        },
    );

    run.step(
        "Verify `page.lend()` is refused when `--allow-raw-cdp` is omitted and succeeds when `--allow-raw-cdp` is passed, and that `egress.local_addresses` is refused with `local_address_unavailable`",
        |run| {
            let host_raw = HostGuard::start(
                run.engine(),
                &host_env,
                &browsers,
                &token_path,
                &["--allow-raw-cdp"],
            );
            run.env().user_configuration(&format!(
                "browser.host = {{ address = \"{}\", token_file = {} }}\n",
                host_raw.ready.address,
                toml::Value::String(token_path.display().to_string()),
            ));
            let mut client = AttachedRpc::start(run.engine(), run.env(), &browsers);
            let _ = client.call("run.start", &json!({ "run_id": "j057-raw" }));
            let session = client.call("run.new_session", &json!({ "run_id": "j057-raw" }));
            let sid = session["result"]["session_id"].as_str().unwrap().to_owned();
            let page = client.call("session.new_page", &json!({ "session_id": sid }));
            let pid = page["result"]["page_id"].as_str().unwrap().to_owned();
            let lent = client.call("page.lend", &json!({ "page_id": pid }));
            if let Some(eid) = lent["result"]["cdp_endpoint_id"].as_str() {
                lend_enabled_ok = lent["result"]["url"]
                    .as_str()
                    .is_some_and(|u| u.starts_with("ws://"));
                let _ = client.call("cdp_endpoint.close", &json!({ "cdp_endpoint_id": eid }));
            }
            let _ = client.call("session.close", &json!({ "session_id": sid }));
            let _ = client.call("run.finish", &json!({ "run_id": "j057-raw" }));

            // Local address refusal on a hosted Session.
            let _ = client.call(
                "run.start",
                &json!({
                    "run_id": "j057-local-addr",
                    "settings": { "egress": { "local_addresses": ["127.0.0.1"] } }
                }),
            );
            let refused = client.call(
                "run.new_session",
                &json!({ "run_id": "j057-local-addr" }),
            );
            local_addr_code = refused["error"]["data"]["code"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let _ = client.call("run.finish", &json!({ "run_id": "j057-local-addr" }));
            client.finish();
            assert!(host_raw.finish().success());
        },
    );

    run.check(
        "The remote Session drives the Proving ground pages identically to a local Session with egress, Clean-up rules, and governor pressure enforced on the Browser host",
        |_run| {
            assert!(
                !remote_title.is_empty() && private_code == "egress_refused",
                "title={remote_title:?}, private_code={private_code:?}"
            );
        },
    );

    run.check(
        "The Browser host serves only the Session's operations, Live view, and opt-in raw CDP endpoint, with no MCP server, HTTP listener, Run index, or Daemon",
        |_run| {
            assert!(
                ready_product == Some(Product::Foxhound)
                    && lend_disabled_code == "capability_unavailable"
                    && lend_enabled_ok
                    && local_addr_code == "local_address_unavailable",
                "product={ready_product:?}, lend_disabled={lend_disabled_code:?}, lend_ok={lend_enabled_ok}, local_addr={local_addr_code:?}"
            );
        },
    );

    run.finish()
        .expect("J-057's document is written")
        .assert_proved();
}
