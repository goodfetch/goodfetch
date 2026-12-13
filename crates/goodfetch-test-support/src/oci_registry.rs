//! A local HTTPS OCI registry stand-in for Plugin install and update tests
//! (ADRs 0033, 0062 and 0063): serves OCI image indices, manifests and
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
use serde_json::json;
use sha2::{Digest as _, Sha256};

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
        #[expect(
            deprecated,
            reason = "rustls 0.23.48 deprecated ring::default_provider for lacking post-quantum algorithms; workspace uses ring rather than aws-lc-rs"
        )]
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
