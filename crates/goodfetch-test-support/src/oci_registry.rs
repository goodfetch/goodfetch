//! A local HTTPS OCI registry stand-in and shared Plugin Journey helper
//! (ADRs 0033, 0062, 0063 and 0094): serves OCI image indices, manifests and
//! tar+gzip bundle blobs on loopback under a self-signed authority.
#![expect(
    clippy::disallowed_types,
    reason = "test-only loopback stand-in listener runs on its own OS thread, outside any engine or loom model"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "test-only helper runs synchronously on the test thread, never an async worker"
)]

use std::collections::BTreeMap;
use std::io::{BufReader, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};

use flate2::Compression;
use flate2::write::GzEncoder;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::browsers::{BROWSERS_PATH_VARIABLE, browser_cache};
use crate::cli::cli;
use crate::journey_run::JourneyRun;
use crate::pty::pty;
use crate::tools::{Tool, tools};

const INDEX_MEDIA_TYPE: &str = "application/vnd.oci.image.index.v1+json";
const MANIFEST_MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
const TAR_GZIP_MEDIA_TYPE: &str = "application/vnd.oci.image.layer.v1.tar+gzip";

/// Local HTTPS OCI registry stand-in running on loopback.
pub struct OciRegistryStandIn {
    port: u16,
    authority: String,
    files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
}

impl OciRegistryStandIn {
    /// Starts the stand-in with a certificate signed for `hosts`.
    ///
    /// # Panics
    ///
    /// Panics if the local TLS certificate cannot be generated or loopback
    /// cannot be bound.
    #[must_use]
    pub fn start(hosts: &[&str]) -> Self {
        let authority_key =
            rcgen::KeyPair::generate().expect("invariant: test CA keypair generates");
        let mut authority_params = rcgen::CertificateParams::new(Vec::<String>::new())
            .expect("invariant: empty SAN list is valid");
        authority_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let authority = authority_params
            .self_signed(&authority_key)
            .expect("invariant: test CA self-signs");
        let issuer = rcgen::Issuer::new(authority_params, authority_key);
        let leaf_key = rcgen::KeyPair::generate().expect("invariant: test leaf keypair generates");
        let leaf = rcgen::CertificateParams::new(
            hosts
                .iter()
                .map(|host| (*host).to_owned())
                .collect::<Vec<_>>(),
        )
        .expect("invariant: host SANs are valid")
        .signed_by(&leaf_key, &issuer)
        .expect("invariant: test leaf certificate signs");
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .expect("invariant: default TLS protocol versions are valid")
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
            )
            .expect("invariant: generated certificate and key match"),
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("invariant: loopback port 0 binds");
        let port = listener
            .local_addr()
            .expect("invariant: bound listener has a local address")
            .port();
        let files = Arc::new(Mutex::new(BTreeMap::new()));
        let serving = Arc::clone(&files);
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let (config, serving) = (Arc::clone(&config), Arc::clone(&serving));
                std::thread::spawn(move || answer(stream, &config, &serving));
            }
        });
        Self {
            port,
            authority: authority.pem(),
            files,
        }
    }

    /// `host` with the stand-in's port (`host:port`).
    #[must_use]
    pub fn origin(&self, host: &str) -> String {
        format!("{host}:{}", self.port)
    }

    /// Writes the stand-in's CA certificate PEM to `file`.
    ///
    /// # Panics
    ///
    /// Panics if writing the file fails.
    pub fn write_authority(&self, file: &Path) {
        std::fs::write(file, &self.authority).expect("invariant: test CA file writes");
    }

    /// Serves `body` at `path`.
    ///
    /// # Panics
    ///
    /// Panics if the internal lock is poisoned.
    pub fn serve(&self, path: &str, body: Vec<u8>) {
        self.files
            .lock()
            .expect("invariant: stand-in map lock is not poisoned")
            .insert(path.to_owned(), body);
    }

    /// Packs `entries` (`(path, bytes, unix_mode)`) as a tar+gzip OCI bundle
    /// for the current host platform, publishes it under `repository` and
    /// returns the multi-platform image index digest (`sha256:<hex>`).
    ///
    /// # Panics
    ///
    /// Panics if archiving or JSON serialization fails.
    #[must_use]
    pub fn publish_plugin_bundle(
        &self,
        repository: &str,
        entries: &[(&str, &[u8], u32)],
    ) -> String {
        let layer = tar_gz(entries);
        let layer_digest = sha256_hex(&layer);
        let oci_manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_MEDIA_TYPE,
            "config": {
                "mediaType": "application/vnd.oci.empty.v1+json",
                "digest": sha256_hex(b"{}"),
                "size": 2,
            },
            "layers": [{
                "mediaType": TAR_GZIP_MEDIA_TYPE,
                "digest": layer_digest,
                "size": layer.len(),
            }],
        }))
        .expect("invariant: OCI manifest serializes");
        let manifest_digest = sha256_hex(&oci_manifest);
        let (os, arch) = host_platform();
        let index = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": INDEX_MEDIA_TYPE,
            "manifests": [{
                "mediaType": MANIFEST_MEDIA_TYPE,
                "digest": manifest_digest,
                "size": oci_manifest.len(),
                "platform": { "os": os, "architecture": arch },
            }],
        }))
        .expect("invariant: OCI index serializes");
        let index_digest = sha256_hex(&index);
        self.serve(&format!("/v2/{repository}/manifests/{index_digest}"), index);
        self.serve(
            &format!("/v2/{repository}/manifests/{manifest_digest}"),
            oci_manifest,
        );
        self.serve(&format!("/v2/{repository}/blobs/{layer_digest}"), layer);
        index_digest
    }
}

/// Runs J-052's install, approve and run steps on `run`, shared between
/// `J-052@cli` (Collie) and `J-052@foxhound-cli` (Foxhound) (ADR 0094).
///
/// # Panics
///
/// Panics if any assertion or test setup fails.
#[expect(
    clippy::too_many_lines,
    reason = "a Journey variant helper runs its steps and checks in catalog order (TESTING.md, Journeys)"
)]
pub fn run_plugin_journey_add_and_run<C>(
    run: &mut JourneyRun<C>,
    policy_path: &Path,
    trace_path: &Path,
) {
    let host = "registry.test";
    let stand_in = OciRegistryStandIn::start(&[host]);
    let ca_file = run.env().folder().join("registry-ca.pem");
    stand_in.write_authority(&ca_file);

    let scripted_bin = std::fs::read(
        tools()
            .expect("invariant: test tools manifest loads")
            .path(Tool::ScriptedPlugin)
            .expect("goodfetch-scripted-plugin is built"),
    )
    .expect("invariant: scripted plugin binary reads");
    let script = json!({
        "hello": {
            "protocol_version": "0.1",
            "name": "kettle",
            "version": "1.0.0",
            "kinds": [{ "kind": "extract", "capabilities": [] }],
            "network_level": "none",
        },
        "answers": {
            "extract.content": {
                "result": {
                    "title": "Kettle",
                    "text": "Kettle extracted text",
                    "markdown": "# Kettle extracted",
                    "metadata": {},
                }
            }
        }
    })
    .to_string();
    let manifest_v1 = json!({
        "manifest_version": "0.1",
        "name": "kettle",
        "version": "1.0.0",
        "kinds": ["extract"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "kettle",
        "network_level": "none",
        "permissions": {
            "domains": ["api.shop.test"],
            "grants": ["effects"],
        },
    })
    .to_string();

    let v1_digest = stand_in.publish_plugin_bundle(
        "goodfetch-plugin-kettle",
        &[
            ("goodfetch-plugin.json", manifest_v1.as_bytes(), 0o644),
            ("kettle", &scripted_bin, 0o755),
            ("script.json", script.as_bytes(), 0o644),
        ],
    );

    let proving_ground = run
        .proving_ground()
        .expect("J-052 has a Proving ground")
        .description()
        .clone();
    write_policy(policy_path, host, &ca_file, &proving_ground, &v1_digest);
    std::fs::write(
        run.env().folder().join("goodfetch.toml"),
        "version = \"0.1\"\n",
    )
    .expect("invariant: project configuration writes");

    let v1_ref = format!(
        "{}/goodfetch-plugin-kettle@{v1_digest}",
        stand_in.origin(host)
    );
    let mut add_shown = String::new();
    let mut formats = Value::Null;

    run.step(
        "Install the toy Extractor Plugin from the local OCI registry and approve its permissions in the Operator policy",
        |run| {
            let mut proc = pty(run.env(), run.engine())
                .args(["plugin", "add", &v1_ref])
                .spawn()
                .expect("invariant: plugin add spawns on PTY");
            proc.expect("[y/N]").expect("install prompt shown");
            proc.send_line("y").expect("send install confirmation");
            if let Err(err) = proc.expect("in the Operator policy? [y/N]") {
                let out = proc.finish().map(|o| (o.exit, o.stripped()));
                panic!("approval prompt not shown: {err:?}; output: {out:?}");
            }
            proc.send_line("y").expect("send approval confirmation");
            let output = proc.finish().expect("invariant: plugin add finishes");
            add_shown = output.stripped();
            assert_eq!(output.exit, Some(0), "{add_shown}");
        },
    );

    run.step(
        "Start a run, open a page with the installed Extractor Plugin, read its formats and finish the run",
        |run| {
            let cache = browser_cache(run.env()).expect("Chrome for Testing is installed");
            let cache_str = cache.to_string_lossy().into_owned();
            let product_url = run
                .proving_ground()
                .expect("J-052 has a Proving ground")
                .url("extraction.test", "/markdown/mixed/product");

            let start_daemon = cli(run.env(), run.engine())
                .env(BROWSERS_PATH_VARIABLE, &cache_str)
                .args(["daemon", "start", "--json"])
                .run()
                .expect("invariant: daemon start runs");
            assert_eq!(start_daemon.exit, Some(0), "{start_daemon:?}");

            let started = run_cli_json(
                run,
                &["run", "start", "--run-id", "plugin-journey", "--daemon", "--json"],
            );
            assert!(started["run_id"].is_string(), "{started}");

            let page = run_cli_json(
                run,
                &[
                    "run",
                    "new-page",
                    "plugin-journey",
                    "--set",
                    "content.extractor=kettle",
                    "--daemon",
                    "--json",
                ],
            );
            let page_id = page["page_id"].as_str().expect("page_id string").to_owned();

            let _ = run_cli_json(
                run,
                &[
                    "page",
                    "goto",
                    &page_id,
                    "--url",
                    &product_url,
                    "--daemon",
                    "--json",
                ],
            );
            formats = run_cli_json(
                run,
                &[
                    "page",
                    "formats",
                    &page_id,
                    "--formats",
                    r#"{"markdown":true,"text":true}"#,
                    "--daemon",
                    "--json",
                ],
            );
            let _ = run_cli_json(
                run,
                &["run", "finish", "plugin-journey", "--daemon", "--json"],
            );
            let stop_daemon = cli(run.env(), run.engine())
                .args(["daemon", "stop", "--json"])
                .run()
                .expect("invariant: daemon stop runs");
            assert_eq!(stop_daemon.exit, Some(0), "{stop_daemon:?}");
        },
    );

    run.check(
        "The Plugin is unpacked in the store, pinned in the lockfile and approved in the Operator policy",
        |run| {
            let bundle = run.env().home().join("plugins").join("kettle").join("1.0.0");
            let lockfile = std::fs::read_to_string(run.env().folder().join("goodfetch-plugins.lock"))
                .expect("invariant: lockfile reads");
            let policy =
                std::fs::read_to_string(policy_path).expect("invariant: operator policy reads");
            assert!(bundle.join("goodfetch-plugin.json").exists(), "{add_shown}");
            assert!(bundle.join("kettle").exists(), "{add_shown}");
            assert!(lockfile.contains(&v1_digest), "{lockfile}");
            assert!(policy.contains("allow = true"), "{policy}");
            assert!(policy.contains("effects"), "{policy}");
            assert!(policy.contains(&v1_digest), "{policy}");
            assert!(add_shown.contains("Approved the Plugin kettle"), "{add_shown}");
        },
    );

    run.check(
        "The page's formats come from the installed Extractor Plugin and the Run trace records its `extract.content` call",
        |_| {
            assert_eq!(formats["markdown"], json!("# Kettle extracted"), "{formats}");
            assert_eq!(formats["text"], json!("Kettle extracted text"), "{formats}");
            let trace_text = std::fs::read_to_string(trace_path)
                .unwrap_or_else(|err| panic!("{}: {err}", trace_path.display()));
            let lines: Vec<Value> = trace_text
                .lines()
                .map(|line| serde_json::from_str(line).expect("invariant: trace line is JSON"))
                .collect();
            assert!(
                lines.iter().any(|entry| {
                    entry["plugin"] == json!("kettle")
                        && entry["kind"] == json!("extract")
                        && entry["method"] == json!("extract.content")
                        && entry["class"] == json!("read")
                        && entry["failed"].is_null()
                }),
                "{trace_text}"
            );
        },
    );
}

fn run_cli_json<C>(run: &JourneyRun<C>, args: &[&str]) -> Value {
    let output = cli(run.env(), run.engine())
        .args(args)
        .run()
        .expect("invariant: CLI command runs");
    assert_eq!(
        output.exit,
        Some(0),
        "args={args:?}\nstdout={}\nstderr={}",
        output.stdout,
        output.stderr
    );
    serde_json::from_str(&output.stdout).expect("invariant: CLI JSON output parses")
}

fn write_policy(
    policy_path: &Path,
    registry_host: &str,
    registry_ca: &Path,
    pg: &crate::proving_ground::ProvingGroundDescription,
    allowed_digest: &str,
) {
    use std::fmt::Write as _;
    std::fs::create_dir_all(
        policy_path
            .parent()
            .expect("invariant: policy path has a parent"),
    )
    .expect("invariant: policy directory creates");
    let mut toml = String::from("version = \"0.1\"\n\n[settings.network.resolve]\n");
    let _ = writeln!(toml, "\"{registry_host}\" = [\"127.0.0.1\"]");
    for (host, addr) in &pg.resolve {
        let _ = writeln!(toml, "\"{host}\" = [\"{addr}\"]");
    }
    toml.push_str("\n[settings.tls.trusted_cas]\n");
    let _ = writeln!(toml, "\"{registry_host}\" = ['{}']", registry_ca.display());
    for host in pg.resolve.keys() {
        let _ = writeln!(toml, "\"{host}\" = ['{}']", pg.ca.display());
    }
    toml.push_str("\n[settings.egress]\nprivate_ranges = [");
    let hosts: Vec<String> = pg.resolve.keys().map(|h| format!("\"{h}\"")).collect();
    toml.push_str(&hosts.join(", "));
    toml.push_str("]\n\n[settings.plugins.kettle]\nallow = true\ndigest = \"");
    toml.push_str(allowed_digest);
    toml.push_str("\"\n");
    std::fs::write(policy_path, toml).expect("invariant: policy file writes");
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn host_platform() -> (&'static str, &'static str) {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        other => other,
    };
    (os, arch)
}

fn tar_gz(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let encoder = GzEncoder::new(Vec::new(), Compression::fast());
    let mut builder = tar::Builder::new(encoder);
    for &(name, data, mode) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(mode);
        header.set_cksum();
        builder
            .append_data(&mut header, name, data)
            .expect("invariant: tar entry appends");
    }
    builder
        .into_inner()
        .expect("invariant: tar builder finishes")
        .finish()
        .expect("invariant: gzip stream finishes")
}

fn answer(
    stream: TcpStream,
    config: &Arc<rustls::ServerConfig>,
    files: &Mutex<BTreeMap<String, Vec<u8>>>,
) {
    let Ok(connection) = rustls::ServerConnection::new(Arc::clone(config)) else {
        return;
    };
    let mut tls = rustls::StreamOwned::new(connection, stream);
    let Some(path) = requested_path(&mut BufReader::new(&mut tls)) else {
        return;
    };
    let body = files
        .lock()
        .expect("invariant: stand-in map lock is not poisoned")
        .get(&path)
        .cloned();
    let (status, body) = match body {
        Some(body) => ("200 OK", body),
        None => ("404 Not Found", Vec::new()),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = tls.write_all(head.as_bytes());
    let _ = tls.write_all(&body);
    let _ = tls.flush();
    tls.conn.send_close_notify();
    let _ = tls.flush();
}

fn requested_path(reader: &mut impl std::io::BufRead) -> Option<String> {
    let mut request_line = String::new();
    reader.read_line(&mut request_line).ok()?;
    loop {
        let mut header = String::new();
        match reader.read_line(&mut header) {
            Ok(0) | Err(_) => return None,
            Ok(_) if header.trim().is_empty() => break,
            Ok(_) => {}
        }
    }
    request_line.split_whitespace().nth(1).map(str::to_owned)
}
