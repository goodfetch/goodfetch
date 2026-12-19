//! Object-storage Checkpoints on Collie's executable (issue 3472, ADR 0094):
//! `s3://` (`RustFS`), `gs://` (fake-gcs-server), and `az://` (Azurite), plus
//! secret-reference canary masking (ADR 0067), unresolved credential refusal
//! before any request is sent, and failed/cut-off upload leaving no object.
//!
//! Linux-only, driven through Docker or Podman using the digest-pinned images
//! of `ci/object-storage/images.toml`. A missing container engine or unpulled
//! image fails the test, never skips it.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests manage containers and probe TCP ports on the real clock outside async workers (ADR 0062)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests reserve free loopback ports and probe emulator listeners outside async workers (ADR 0062)"
)]

use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use goodfetch_engine::aws_signing::{Credentials as AwsCredentials, Scope, signed_request};
use goodfetch_protocol::catalog::Product;
use goodfetch_test_client::{Attached, HomeLayout, hello};
use goodfetch_test_support::{
    ContainerState, MESSAGE_DEADLINE, TestEnv, container_engine, container_logs, container_state,
    detached_run_args, force_remove_container, published_port,
};
use http::Method;
use secrecy::SecretString;
use serde_json::{Value, json};
use url::Url;

use crate::COLLIE;

const IMAGES_TOML: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../ci/object-storage/images.toml"
));

const START_DEADLINE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(50);

/// Azurite's well-known default account and Base64 key.
const AZURITE_ACCOUNT: &str = "devstoreaccount1";
const AZURITE_KEY: &str =
    "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";

/// Parses `[section]` `repository@digest` from `ci/object-storage/images.toml`.
fn pinned_image(section: &str) -> String {
    let header = format!("[{section}]");
    let mut in_section = false;
    let mut repo = None;
    let mut digest = None;
    for raw in IMAGES_TOML.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_section = line == header;
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some(val) = line.strip_prefix("repository = ") {
            repo = Some(val.trim_matches('"').to_owned());
        } else if let Some(val) = line.strip_prefix("digest = ") {
            digest = Some(val.trim_matches('"').to_owned());
        }
    }
    let repo = repo.unwrap_or_else(|| panic!("missing repository in [{section}]"));
    let digest = digest.unwrap_or_else(|| panic!("missing digest in [{section}]"));
    format!("{repo}@{digest}")
}

struct Container {
    engine: &'static str,
    id: String,
    port: u16,
}

impl Container {
    fn start(
        section: &str,
        container_port: u16,
        extra_run_args: &[&str],
        cmd_args: &[&str],
    ) -> Self {
        let engine = container_engine();
        let image = pinned_image(section);
        let inspected: Output = Command::new(engine)
            .args(["image", "inspect", &image])
            .output()
            .unwrap();
        assert!(
            inspected.status.success(),
            "image {image} is not pulled; run `ci/object-storage/fetch.sh` or `just fetch`"
        );
        let publish = format!("127.0.0.1::{container_port}");
        let mut command = Command::new(engine);
        command
            .args(detached_run_args(false))
            .args(["-p", &publish])
            .args(extra_run_args)
            .arg(&image)
            .args(cmd_args);
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{engine} failed to start {image}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let mut container = Self {
            engine,
            id,
            port: 0,
        };
        container.port = published_port(engine, &container.id, &format!("{container_port}/tcp"));
        container.wait_tcp();
        container
    }

    fn wait_tcp(&self) {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        let deadline = Instant::now() + START_DEADLINE;
        while Instant::now() < deadline {
            if TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
                return;
            }
            if let ContainerState::Exited { exit_code } = container_state(self.engine, &self.id) {
                panic!(
                    "container {} exited early (code {exit_code:?}) before listening on {addr}:\n{}",
                    self.id,
                    container_logs(self.engine, &self.id)
                );
            }
            std::thread::sleep(POLL);
        }
        panic!(
            "container {} did not listen on {addr}:\n{}",
            self.id,
            container_logs(self.engine, &self.id)
        );
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        force_remove_container(self.engine, &self.id);
    }
}

/// Sends a raw HTTP/1.1 request to `127.0.0.1:port` and returns `(status_code, response_text)`.
fn raw_http(port: u16, raw_request: &str) -> (u16, String) {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(raw_request.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    let status = response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    (status, response)
}

fn send_http_request(port: u16, req: &http::Request<Bytes>) -> (u16, String) {
    let uri = req.uri();
    let path_and_query = uri
        .path_and_query()
        .map_or("/", http::uri::PathAndQuery::as_str);
    let mut raw = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: {}\r\n",
        req.method(),
        path_and_query,
        req.body().len()
    );
    for (name, value) in req.headers() {
        raw.push_str(name.as_str());
        raw.push_str(": ");
        raw.push_str(value.to_str().unwrap());
        raw.push_str("\r\n");
    }
    raw.push_str("\r\n");
    raw.push_str(&String::from_utf8_lossy(req.body()));
    raw_http(port, &raw)
}

fn create_s3_bucket(port: u16, bucket: &str, access_key: &str, secret_key: &str) {
    let url = Url::parse(&format!("http://127.0.0.1:{port}/{bucket}")).unwrap();
    let creds = AwsCredentials {
        access_key_id: access_key.to_owned(),
        secret_access_key: SecretString::from(secret_key.to_owned()),
        session_token: None,
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let req = signed_request(
            Method::PUT,
            &url,
            &[],
            Bytes::new(),
            Scope {
                region: "us-east-1",
                service: "s3",
            },
            &creds,
            SystemTime::now(),
        )
        .unwrap();
        let (status, resp) = send_http_request(port, &req);
        if (200..300).contains(&status) || status == 409 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "failed to create S3 bucket `{bucket}` (status {status}): {resp}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn create_gcs_bucket(port: u16, bucket: &str) {
    let body = format!(r#"{{"name":"{bucket}"}}"#);
    let raw = format!(
        "POST /storage/v1/b HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (status, resp) = raw_http(port, &raw);
        if (200..300).contains(&status) || status == 409 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "failed to create GCS bucket `{bucket}` (status {status}): {resp}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn create_azure_container(port: u16, container: &str) {
    let script = format!(
        concat!(
            "import base64, email.utils, hashlib, hmac, urllib.request, urllib.error\n",
            "date = email.utils.formatdate(usegmt=True)\n",
            "ver = '2020-10-02'\n",
            "sts = f'PUT\\n\\n\\n\\n\\n\\n\\n\\n\\n\\n\\n\\nx-ms-date:{{date}}\\nx-ms-version:{{ver}}\\n/{AZURITE_ACCOUNT}/{AZURITE_ACCOUNT}/{container}\\nrestype:container'\n",
            "sig = base64.b64encode(hmac.new(base64.b64decode('{AZURITE_KEY}'), sts.encode(), hashlib.sha256).digest()).decode()\n",
            "req = urllib.request.Request('http://127.0.0.1:{port}/{AZURITE_ACCOUNT}/{container}?restype=container', method='PUT', headers={{'x-ms-date': date, 'x-ms-version': ver, 'Authorization': f'SharedKey {AZURITE_ACCOUNT}:{{sig}}', 'Content-Length': '0'}})\n",
            "try:\n",
            "  urllib.request.urlopen(req, timeout=5)\n",
            "except urllib.error.HTTPError as e:\n",
            "  if e.code != 409: raise\n",
        ),
        AZURITE_ACCOUNT = AZURITE_ACCOUNT,
        AZURITE_KEY = AZURITE_KEY,
        container = container,
        port = port,
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let out = Command::new("python3")
            .args(["-c", &script])
            .output()
            .unwrap();
        if out.status.success() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "failed to create Azure container `{container}`: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Appends `[settings.checkpoint.object_storage.*]` to the home's
/// `configuration.toml` so Operator-configured loopback emulator endpoints use
/// `OperatorConfigured` egress (ADR 0017, issue 3472).
fn write_user_config(env: &TestEnv, settings_toml: &str) {
    let layout = HomeLayout::of(env.home());
    let path = layout.user_configuration();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let existing =
        std::fs::read_to_string(&path).unwrap_or_else(|_| "version = \"0.1\"\n".to_owned());
    let content = format!("{existing}\n{settings_toml}\n");
    std::fs::write(path, content).unwrap();
}

/// Recursively checks that no file under `dir` contains any secret canary.
fn assert_no_canary_in_tree(dir: &std::path::Path, canaries: &[&str]) {
    if !dir.exists() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            assert_no_canary_in_tree(&path, canaries);
        } else if let Ok(bytes) = std::fs::read(&path) {
            let content = String::from_utf8_lossy(&bytes);
            for canary in canaries {
                assert!(
                    !content.contains(canary),
                    "secret canary leaked in {}",
                    path.display()
                );
            }
        }
    }
}

fn staged_uploads(env: &TestEnv, run_id: &str) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(HomeLayout::of(env.home()).run_folder(run_id))
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".upload-checkpoint-")
        })
        .map(|entry| entry.path())
        .collect()
}

fn assert_no_staged_uploads(env: &TestEnv, run_id: &str) {
    assert_eq!(
        staged_uploads(env, run_id),
        Vec::<std::path::PathBuf>::new()
    );
}

/// Hold the GCS acknowledgement while the caller cancels an admitted Checkpoint.
/// The catalog promises it finishes even if the caller stops waiting.
#[test]
fn a_checkpoint_upload_finishes_and_is_cleaned_up_despite_cancellation() {
    use sha2::{Digest as _, Sha256};
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    let runtime = goodfetch_test_support::real_time_runtime();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
        .unwrap();
    let address = listener.local_addr().unwrap();
    let env = TestEnv::new();
    write_user_config(
        &env,
        &format!("[settings.checkpoint.object_storage.gs]\nendpoint = \"http://{address}\"\n"),
    );
    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    engine.next().unwrap();
    let started = engine.ask(1, "run.start", &json!({}));
    let run_id = started["result"]["run_id"].as_str().unwrap();
    let location = "gs://checkpoints//held.sqlite";
    engine.send(&json!({
        "jsonrpc": "2.0", "id": 2, "method": "run.checkpoint",
        "params": { "run_id": run_id, "location": location },
    }));

    let cancel = json!({ "jsonrpc": "2.0", "method": "$/cancel", "params": { "id": 2 } });
    engine.send(&cancel);
    let (mut stream, bytes) = runtime.block_on(async {
        tokio::time::timeout(MESSAGE_DEADLINE, async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut length = None;
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut body = vec![0; length.expect("GCS media upload has a known size")];
            reader.read_exact(&mut body).await.unwrap();
            (reader.into_inner(), body)
        })
        .await
        .expect("the Checkpoint upload arrived")
    });
    engine.send(&cancel);
    // A reply to a later request proves the engine processed the cancellation.
    let barrier = engine.ask(3, "engine.info", &json!({}));
    assert_eq!(barrier["id"], 3, "{barrier}");
    let staged = staged_uploads(&env, run_id);
    assert_eq!(staged.len(), 1);
    let digest = Sha256::digest(&bytes);
    assert_eq!(Sha256::digest(std::fs::read(&staged[0]).unwrap()), digest);
    runtime
        .block_on(
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
        )
        .unwrap();

    let reply = engine.next().unwrap();
    assert_eq!(reply["id"], 2, "{reply}");
    assert_eq!(reply["result"]["location"], location, "{reply}");
    assert_eq!(reply["result"]["size"], bytes.len());
    assert_eq!(reply["result"]["digest"], format!("{digest:x}"));
    assert_no_staged_uploads(&env, run_id);
    engine.send(&cancel);
    let finished = engine.ask(4, "run.finish", &json!({ "run_id": run_id }));
    assert_eq!(
        finished["result"]["checkpoint"]["location"], location,
        "{finished}"
    );
    let _ = engine.finish();
}

/// Runs a full Checkpoint-to-object-storage + delete local run folder +
/// `run.resume` round trip on Collie's executable, returning the checkpoint
/// report and checking that `canaries` appear nowhere in report, logs, or Run trace.
fn round_trip_object_checkpoint(
    env: &TestEnv,
    extra_env: &[(&str, &str)],
    settings: &Value,
    location: &str,
    canaries: &[&str],
) -> Value {
    let mut engine = Attached::start_with(env, COLLIE, MESSAGE_DEADLINE, |command| {
        for (k, v) in extra_env {
            command.env(k, v);
        }
    });
    engine.send(&hello(Product::Collie));
    let _ = engine.next();

    let started = engine.ask(1, "run.start", &json!({ "settings": settings }));
    let run_id = started["result"]["run_id"]
        .as_str()
        .unwrap_or_else(|| panic!("run.start failed: {started}"))
        .to_owned();

    let cp_resp = engine.ask(
        2,
        "run.checkpoint",
        &json!({ "run_id": run_id, "location": location }),
    );
    assert!(
        cp_resp.get("result").is_some(),
        "run.checkpoint to {location} failed: {cp_resp}"
    );
    assert_no_staged_uploads(env, &run_id);
    let cp = cp_resp["result"].clone();
    assert_eq!(cp["location"], location);
    assert!(cp["size"].as_u64().unwrap_or(0) > 0, "{cp}");
    assert_eq!(cp["digest"].as_str().map(str::len), Some(64), "{cp}");
    assert_eq!(cp["run_epoch"].as_u64(), Some(1), "{cp}");
    assert!(cp["journal_position"].as_u64().unwrap_or(0) > 0, "{cp}");

    let stopped = engine.ask(3, "run.stop", &json!({ "run_id": run_id }));
    assert!(
        stopped.get("result").is_some(),
        "run.stop failed: {stopped}"
    );

    // Remove the local run folder so `run.resume` must restore strictly from object storage.
    let run_folder = HomeLayout::of(env.home()).run_folder(&run_id);
    if run_folder.exists() {
        std::fs::remove_dir_all(&run_folder).unwrap();
    }

    let resumed = engine.ask(
        4,
        "run.resume",
        &json!({
            "run_id": run_id,
            "checkpoint": location,
            "settings": settings,
        }),
    );
    assert!(
        resumed.get("result").is_some(),
        "run.resume from {location} failed: {resumed}"
    );
    assert_eq!(resumed["result"]["started_as"], "resumed", "{resumed}");

    let finished = engine.ask(5, "run.finish", &json!({ "run_id": run_id }));
    assert!(
        finished.get("result").is_some(),
        "run.finish failed: {finished}"
    );
    let _ = engine.finish();

    // Verify no secret canary appears in the Checkpoint report or engine logs.
    let cp_text = cp.to_string();
    for canary in canaries {
        assert!(
            !cp_text.contains(canary),
            "secret canary leaked in Checkpoint report: {cp_text}"
        );
    }
    let logs_dir = env.home().join("logs");
    assert_no_canary_in_tree(&logs_dir, canaries);
    let trace_dir = run_folder.join("trace");
    assert_no_canary_in_tree(&trace_dir, canaries);
    cp
}

/// Covers: `story:3-31`, `setting:checkpoint.object_storage.s3.endpoint`, `setting:checkpoint.object_storage.s3.region`, `setting:checkpoint.object_storage.s3.access_key_id`, `setting:checkpoint.object_storage.s3.secret_access_key`, `setting:checkpoint.object_storage.s3.session_token`
#[test]
fn checkpoint_and_resume_through_rustfs_s3() {
    let canary_id = "canary-rustfs-key-id-9f2a1b";
    let canary_secret = "canary-rustfs-secret-7e4c8d1a";
    let rustfs = Container::start(
        "rustfs",
        9000,
        &[
            "-e",
            &format!("RUSTFS_ACCESS_KEY={canary_id}"),
            "-e",
            &format!("RUSTFS_SECRET_KEY={canary_secret}"),
            "-e",
            "RUSTFS_CHECK_UPDATE=false",
        ],
        &["/data"],
    );
    create_s3_bucket(rustfs.port, "checkpoints", canary_id, canary_secret);

    let env = TestEnv::new();
    write_user_config(
        &env,
        &format!(
            "[settings.checkpoint.object_storage.s3]\nendpoint = \"http://127.0.0.1:{}\"\n",
            rustfs.port
        ),
    );
    let settings = json!({
        "checkpoint": {
            "object_storage": {
                "s3": {
                    "region": "us-east-1",
                    "access_key_id": "env:TEST_CP_S3_KEY_ID",
                    "secret_access_key": "env:TEST_CP_S3_SECRET",
                }
            }
        }
    });
    let _cp = round_trip_object_checkpoint(
        &env,
        &[
            ("TEST_CP_S3_KEY_ID", canary_id),
            ("TEST_CP_S3_SECRET", canary_secret),
        ],
        &settings,
        "s3://checkpoints/runs/r1/checkpoint.sqlite",
        &[canary_id, canary_secret],
    );
}

/// Covers: `story:3-31`, `setting:checkpoint.object_storage.gs.endpoint`, `setting:checkpoint.object_storage.gs.access_token`
#[test]
fn checkpoint_and_resume_through_fake_gcs() {
    let canary_token = "canary-gcs-oauth-token-3c9e7f12";
    let gcs = Container::start("fake_gcs", 4443, &[], &["-scheme", "http", "-port", "4443"]);
    create_gcs_bucket(gcs.port, "checkpoints");

    let env = TestEnv::new();
    write_user_config(
        &env,
        &format!(
            "[settings.checkpoint.object_storage.gs]\nendpoint = \"http://127.0.0.1:{}\"\n",
            gcs.port
        ),
    );
    let settings = json!({
        "checkpoint": {
            "object_storage": {
                "gs": {
                    "access_token": "env:TEST_CP_GCS_TOKEN",
                }
            }
        }
    });
    let _cp = round_trip_object_checkpoint(
        &env,
        &[("TEST_CP_GCS_TOKEN", canary_token)],
        &settings,
        "gs://checkpoints/runs/r1/checkpoint.sqlite",
        &[canary_token],
    );
}

/// Covers: `story:3-31`, `setting:checkpoint.object_storage.az.endpoint`, `setting:checkpoint.object_storage.az.account`, `setting:checkpoint.object_storage.az.account_key`, `setting:checkpoint.object_storage.az.sas_token`
#[test]
fn checkpoint_and_resume_through_azurite_blob() {
    let azurite = Container::start(
        "azurite",
        10000,
        &[],
        &[
            "azurite-blob",
            "--blobHost",
            "0.0.0.0",
            "--blobPort",
            "10000",
            "--loose",
            "--disableTelemetry",
        ],
    );
    create_azure_container(azurite.port, "checkpoints");

    let env = TestEnv::new();
    write_user_config(
        &env,
        &format!(
            "[settings.checkpoint.object_storage.az]\nendpoint = \"http://127.0.0.1:{}/{AZURITE_ACCOUNT}\"\n",
            azurite.port
        ),
    );
    let settings = json!({
        "checkpoint": {
            "object_storage": {
                "az": {
                    "account": AZURITE_ACCOUNT,
                    "account_key": "env:TEST_CP_AZ_KEY",
                }
            }
        }
    });
    let _cp = round_trip_object_checkpoint(
        &env,
        &[("TEST_CP_AZ_KEY", AZURITE_KEY)],
        &settings,
        "az://checkpoints/runs/r1/checkpoint.sqlite",
        &[AZURITE_KEY],
    );
}

/// A Run-layer object-storage endpoint targeting loopback is judged under
/// `PageReachable` egress and refused before connecting (ADRs 0017 and 0043).
///
/// Covers: `story:3-31`, `setting:checkpoint.object_storage.gs.endpoint`
#[test]
fn run_layer_loopback_object_storage_endpoint_is_refused_by_page_reachable_egress() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    let stop = Arc::new(AtomicUsize::new(0));
    let stop_bg = Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        while stop_bg.load(Ordering::Relaxed) == 0 {
            if let Ok((stream, _)) = listener.accept() {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });

    let env = TestEnv::new();
    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let started = engine.ask(
        1,
        "run.start",
        &json!({
            "settings": {
                "checkpoint": {
                    "object_storage": {
                        "gs": {
                            "endpoint": format!("http://127.0.0.1:{port}"),
                        }
                    }
                }
            }
        }),
    );
    let run_id = started["result"]["run_id"].as_str().unwrap().to_owned();
    let failed = engine.ask(
        2,
        "run.checkpoint",
        &json!({
            "run_id": run_id,
            "location": "gs://checkpoints/ssrf.sqlite",
        }),
    );
    assert_eq!(
        failed["error"]["data"]["code"], "file_write_failed",
        "{failed}"
    );
    assert_eq!(
        failed["error"]["data"]["reason"], "permission_denied",
        "{failed}"
    );
    assert_no_staged_uploads(&env, &run_id);
    let _ = engine.ask(3, "run.finish", &json!({ "run_id": run_id }));
    let _ = engine.finish();

    stop.store(1, Ordering::Relaxed);
    let _ = server.join();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "Run-layer loopback object-storage endpoint must be refused before any TCP connection"
    );
}

/// Covers: `story:3-31`
#[test]
fn unresolved_credential_fails_before_sending_any_request() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    let stop = Arc::new(AtomicUsize::new(0));
    let stop_bg = Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        while stop_bg.load(Ordering::Relaxed) == 0 {
            if let Ok((stream, _)) = listener.accept() {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });

    let env = TestEnv::new();
    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let started = engine.ask(
        1,
        "run.start",
        &json!({
            "settings": {
                "checkpoint": {
                    "object_storage": {
                        "gs": {
                            "endpoint": format!("http://127.0.0.1:{port}"),
                            "access_token": "env:MISSING_CHECKPOINT_SECRET_FOR_TEST",
                        }
                    }
                }
            }
        }),
    );
    let run_id = started["result"]["run_id"].as_str().unwrap().to_owned();
    let failed = engine.ask(
        2,
        "run.checkpoint",
        &json!({
            "run_id": run_id,
            "location": "gs://checkpoints/never-sent.sqlite",
        }),
    );
    assert_eq!(
        failed["error"]["data"]["code"], "file_write_failed",
        "{failed}"
    );
    assert_no_staged_uploads(&env, &run_id);
    let _ = engine.ask(3, "run.finish", &json!({ "run_id": run_id }));
    let _ = engine.finish();

    stop.store(1, Ordering::Relaxed);
    let _ = server.join();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "no HTTP request may be sent when credential resolution fails"
    );
}

/// Covers: `story:3-31`
#[test]
fn failed_upload_returns_file_write_failed_and_leaves_no_object() {
    let gcs = Container::start("fake_gcs", 4443, &[], &["-scheme", "http", "-port", "4443"]);
    // Intentionally do NOT create bucket `missing-bucket` so upload fails.
    let env = TestEnv::new();
    write_user_config(
        &env,
        &format!(
            "[settings.checkpoint.object_storage.gs]\nendpoint = \"http://127.0.0.1:{}\"\n",
            gcs.port
        ),
    );
    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let started = engine.ask(1, "run.start", &json!({}));
    let run_id = started["result"]["run_id"].as_str().unwrap().to_owned();
    let failed = engine.ask(
        2,
        "run.checkpoint",
        &json!({
            "run_id": run_id,
            "location": "gs://missing-bucket/runs/r1/checkpoint.sqlite",
        }),
    );
    assert_eq!(
        failed["error"]["data"]["code"], "file_write_failed",
        "{failed}"
    );
    let (status, _) = raw_http(
        gcs.port,
        &format!(
            "GET /storage/v1/b/missing-bucket/o/runs%2Fr1%2Fcheckpoint.sqlite?alt=media HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            gcs.port
        ),
    );
    assert_eq!(status, 404, "no object may exist after a failed upload");
    assert_no_staged_uploads(&env, &run_id);
    let _ = engine.ask(3, "run.finish", &json!({ "run_id": run_id }));
    let _ = engine.finish();
}

/// `run.migrate` writes a Checkpoint directly to object storage and stops the
/// Run, and `run.checkpoint` to object storage also works on an already-stopped
/// Run (falling back to machine settings and engine Secrets, issue 3472).
///
/// Covers: `story:3-31`, `operation:run.migrate`, `operation:run.checkpoint`
#[test]
fn migrate_and_stopped_run_checkpoint_round_trip_through_fake_gcs() {
    let gcs = Container::start("fake_gcs", 4443, &[], &["-scheme", "http", "-port", "4443"]);
    create_gcs_bucket(gcs.port, "checkpoints");

    let env = TestEnv::new();
    let canary_token = "canary-migrate-gcs-token-5b8d1f2e";
    write_user_config(
        &env,
        &format!(
            "[settings.checkpoint.object_storage.gs]\nendpoint = \"http://127.0.0.1:{}\"\naccess_token = \"env:TEST_CP_MIGRATE_GCS_TOKEN\"\n",
            gcs.port
        ),
    );

    let mut engine = Attached::start_with(&env, COLLIE, MESSAGE_DEADLINE, |command| {
        command.env("TEST_CP_MIGRATE_GCS_TOKEN", canary_token);
    });
    engine.send(&hello(Product::Collie));
    let _ = engine.next();

    // 1. `run.migrate` writes Checkpoint directly to object storage and stops the Run.
    let started = engine.ask(1, "run.start", &json!({}));
    let run_id = started["result"]["run_id"]
        .as_str()
        .unwrap_or_else(|| panic!("run.start failed: {started}"))
        .to_owned();
    let migrate_loc = "gs://checkpoints/runs/migrated/checkpoint.sqlite";
    let migrated = engine.ask(
        2,
        "run.migrate",
        &json!({ "run_id": run_id, "location": migrate_loc }),
    );
    assert!(
        migrated.get("result").is_some(),
        "run.migrate to {migrate_loc} failed: {migrated}"
    );
    assert_no_staged_uploads(&env, &run_id);
    assert_eq!(migrated["result"]["lifecycle"], "stopped", "{migrated}");
    assert_eq!(
        migrated["result"]["stop_reason"]["kind"], "migrate",
        "{migrated}"
    );
    assert_eq!(
        migrated["result"]["checkpoint"]["location"], migrate_loc,
        "{migrated}"
    );
    let (status, _) = raw_http(
        gcs.port,
        &format!(
            "GET /storage/v1/b/checkpoints/o/runs%2Fmigrated%2Fcheckpoint.sqlite HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            gcs.port
        ),
    );
    assert_eq!(
        status, 200,
        "run.migrate must upload Checkpoint object to GCS"
    );

    // 2. `run.checkpoint` on the already-stopped Run also writes to object storage.
    let stopped_loc = "gs://checkpoints/runs/stopped/checkpoint.sqlite";
    let stopped_cp = engine.ask(
        3,
        "run.checkpoint",
        &json!({ "run_id": run_id, "location": stopped_loc }),
    );
    assert!(
        stopped_cp.get("result").is_some(),
        "run.checkpoint on stopped Run failed: {stopped_cp}"
    );
    assert_eq!(
        stopped_cp["result"]["location"], stopped_loc,
        "{stopped_cp}"
    );

    assert_no_staged_uploads(&env, &run_id);

    // Remove the local run folder and verify `run.resume` restores from the
    // stopped-Run object-storage Checkpoint.
    let run_folder = HomeLayout::of(env.home()).run_folder(&run_id);
    if run_folder.exists() {
        std::fs::remove_dir_all(&run_folder).unwrap();
    }
    let resumed = engine.ask(
        4,
        "run.resume",
        &json!({ "run_id": run_id, "checkpoint": stopped_loc }),
    );
    assert_eq!(resumed["result"]["started_as"], "resumed", "{resumed}");
    let finished = engine.ask(5, "run.finish", &json!({ "run_id": run_id }));
    assert!(finished.get("result").is_some(), "{finished}");
    let _ = engine.finish();
}
