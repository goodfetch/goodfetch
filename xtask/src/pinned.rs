//! Pinned downloads: files fetched before the outbound-traffic deny, each
//! named by its source, a URL or a GitHub release's asset, with its SHA-256
//! in a committed pins file, and used only while the kept copy has that
//! SHA-256 (ADR 0060's TLA+ tools and LazyFS sources).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::check::Finding;
use crate::github::Api;
use crate::http;

/// Pause before the single retry on a transient transport or timeout error.
const RETRY_BACKOFF: Duration = Duration::from_secs(1);

/// One pinned download.
#[derive(Deserialize)]
#[serde(try_from = "PinEntry")]
pub(crate) struct Pin {
    /// The kept file's name.
    pub(crate) name: String,
    pub(crate) source: Source,
    /// Lowercase hexadecimal.
    pub(crate) sha256: String,
}

/// Where a pinned file is downloaded from.
pub(crate) enum Source {
    /// A URL anyone may read.
    Url(String),
    /// An asset of a GitHub release, read through GitHub's API with the
    /// job's token, so a private repository's release serves it too.
    Release(ReleaseAsset),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseAsset {
    /// The repository, as `owner/name`.
    pub(crate) repository: String,
    pub(crate) tag: String,
    /// The asset's name in the release.
    pub(crate) asset: String,
}

/// A pin as its file writes it: exactly one of `url` and `release`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PinEntry {
    name: String,
    url: Option<String>,
    release: Option<ReleaseAsset>,
    sha256: String,
}

impl TryFrom<PinEntry> for Pin {
    type Error = String;

    fn try_from(entry: PinEntry) -> Result<Self, Self::Error> {
        let source = match (entry.url, entry.release) {
            (Some(url), None) => Source::Url(url),
            (None, Some(release)) => Source::Release(release),
            _ => {
                return Err(format!(
                    "{} needs exactly one of `url` and `release`",
                    entry.name
                ));
            }
        };
        Ok(Self {
            name: entry.name,
            source,
            sha256: entry.sha256,
        })
    }
}

/// Reads the pins file at `relative` (from the repository root), whose
/// pins are the array `T` holds.
pub(crate) fn read<T: serde::de::DeserializeOwned>(
    root: &Path,
    relative: &str,
    pins: impl FnOnce(T) -> Vec<Pin>,
) -> Result<Vec<Pin>> {
    let path = root.join(relative);
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let file: T = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let pins = pins(file);
    for pin in &pins {
        let plain_name =
            !pin.name.is_empty() && !pin.name.starts_with('.') && !pin.name.contains(['/', '\\']);
        if !plain_name {
            bail!("{relative}: `{}` is not a plain file name", pin.name);
        }
        let digest = pin.sha256.len() == 64
            && pin
                .sha256
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
        if !digest {
            bail!(
                "{relative}: {}'s sha256 is not 64 lowercase hexadecimal digits",
                pin.name
            );
        }
    }
    Ok(pins)
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// Whether the file at `path` exists with the SHA-256 `pin`.
fn kept_as_pinned(path: &Path, pin: &str) -> Result<bool> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(sha256(&bytes) == pin),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn is_transient_transport_error(error: &ureq::Error) -> bool {
    match error {
        ureq::Error::Timeout(_) | ureq::Error::Io(_) | ureq::Error::ConnectionFailed => true,
        ureq::Error::Json(err) => err.is_io(),
        _ => false,
    }
}

fn has_transient_transport_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<ureq::Error>()
            .is_some_and(is_transient_transport_error)
    })
}

fn retry_transient_get<T>(
    retry_backoff: Duration,
    mut operation: impl FnMut() -> Result<T>,
) -> Result<T> {
    match operation() {
        Ok(value) => Ok(value),
        Err(error) if has_transient_transport_error(&error) => {
            std::thread::sleep(retry_backoff);
            operation()
        }
        Err(error) => Err(error),
    }
}

fn download(agent: &ureq::Agent, url: &str, maximum: u64) -> Result<Vec<u8>> {
    agent
        .get(url)
        .call()
        .with_context(|| format!("downloading {url}"))?
        .body_mut()
        .with_config()
        .limit(maximum)
        .read_to_vec()
        .with_context(|| format!("reading {url}"))
}

/// A release as GitHub's API lists it, with only what a download needs.
#[derive(Deserialize)]
struct Release {
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    id: u64,
    name: String,
}

/// What a pin's source served.
enum Downloaded<'a> {
    Bytes(Vec<u8>),
    /// The release does not exist, or the token cannot see it.
    NoRelease(&'a ReleaseAsset),
    /// The release exists without the pinned asset.
    NoAsset,
}

fn download_source<'a>(
    source: &'a Source,
    api: Api<'_>,
    agent: &ureq::Agent,
    maximum: u64,
    retry_backoff: Duration,
) -> Result<Downloaded<'a>> {
    retry_transient_get(retry_backoff, || match source {
        Source::Url(url) => download(agent, url, maximum).map(Downloaded::Bytes),
        Source::Release(release) => {
            let Some(listing) = api.find::<Release>(&format!(
                "/repos/{}/releases/tags/{}",
                release.repository, release.tag
            ))?
            else {
                return Ok(Downloaded::NoRelease(release));
            };
            let Some(asset) = listing
                .assets
                .into_iter()
                .find(|asset| asset.name == release.asset)
            else {
                return Ok(Downloaded::NoAsset);
            };
            api.download(
                &format!("/repos/{}/releases/assets/{}", release.repository, asset.id),
                maximum,
            )
            .map(Downloaded::Bytes)
        }
    })
}

impl Source {
    /// Where the pin comes from, for a finding.
    fn describe(&self) -> String {
        match self {
            Self::Url(url) => url.clone(),
            Self::Release(release) => format!(
                "{} of {}'s release {}",
                release.asset, release.repository, release.tag
            ),
        }
    }
}

/// Downloads into `folder` each pin whose kept file lacks its SHA-256, each
/// at most `maximum` bytes, a release's asset through `api`. A download with
/// another SHA-256, a missing release and a release without the pinned asset
/// are each a finding, and leave no kept file of that pin; `pins_file` names
/// where to correct it.
pub(crate) fn fetch(
    folder: &Path,
    pins: &[Pin],
    pins_file: &str,
    maximum: u64,
    api: Api<'_>,
) -> Result<Vec<Finding>> {
    fetch_with(
        folder,
        pins,
        pins_file,
        maximum,
        api,
        http::shared_agent(),
        RETRY_BACKOFF,
    )
}

fn fetch_with(
    folder: &Path,
    pins: &[Pin],
    pins_file: &str,
    maximum: u64,
    api: Api<'_>,
    agent: &ureq::Agent,
    retry_backoff: Duration,
) -> Result<Vec<Finding>> {
    std::fs::create_dir_all(folder).with_context(|| format!("creating {}", folder.display()))?;
    let mut findings = Vec::new();
    for pin in pins {
        let path = folder.join(&pin.name);
        if kept_as_pinned(&path, &pin.sha256)? {
            continue;
        }
        let finding = match download_source(&pin.source, api, agent, maximum, retry_backoff)? {
            Downloaded::Bytes(bytes) if sha256(&bytes) == pin.sha256 => {
                keep(folder, &pin.name, &bytes)?;
                continue;
            }
            Downloaded::Bytes(bytes) => Finding::new(
                "digest-mismatch",
                pin.name.clone(),
                format!(
                    "{} served SHA-256 {}, not the pinned {}; move the pin in {pins_file} only after checking the new release",
                    pin.source.describe(),
                    sha256(&bytes),
                    pin.sha256
                ),
            ),
            Downloaded::NoRelease(release) => Finding::new(
                "missing-release",
                pin.name.clone(),
                format!(
                    "{}'s release {} does not exist, or GITHUB_TOKEN cannot read it: create it with the asset {} that {pins_file} pins, or set the token",
                    release.repository, release.tag, release.asset
                ),
            ),
            Downloaded::NoAsset => Finding::new(
                "missing-asset",
                pin.name.clone(),
                format!(
                    "{} has no asset of that name: attach it, or correct the pin in {pins_file}",
                    pin.source.describe()
                ),
            ),
        };
        if path.exists() {
            std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        }
        findings.push(finding);
    }
    Ok(findings)
}

/// Writes `bytes` as the kept file `name` in `folder`, beside its final name
/// first and then renamed, so an interrupted download never leaves a file
/// under the kept name.
fn keep(folder: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let path = folder.join(name);
    let partial = folder.join(format!("{name}.partial"));
    std::fs::write(&partial, bytes).with_context(|| format!("writing {}", partial.display()))?;
    std::fs::rename(&partial, &path)
        .with_context(|| format!("renaming {} to {}", partial.display(), path.display()))
}

/// The kept files of `pins` in `folder`, in their pinned order: each one
/// missing or with another SHA-256 is a finding naming `fetch_command`.
pub(crate) fn kept(
    folder: &Path,
    pins: &[Pin],
    fetch_command: &str,
) -> Result<Result<Vec<PathBuf>, Vec<Finding>>> {
    let mut paths = Vec::new();
    let mut findings = Vec::new();
    for pin in pins {
        let path = folder.join(&pin.name);
        if kept_as_pinned(&path, &pin.sha256)? {
            paths.push(path);
        } else {
            findings.push(Finding::new(
                "not-pinned",
                pin.name.clone(),
                format!(
                    "{} is missing or is not the pinned {}: run `{fetch_command}` before the deny",
                    path.display(),
                    pin.name
                ),
            ));
        }
    }
    Ok(if findings.is_empty() {
        Ok(paths)
    } else {
        Err(findings)
    })
}

#[cfg(test)]
#[expect(
    clippy::disallowed_types,
    reason = "unit test binds a local loopback TcpListener and tracks connections with atomics in synchronous xtask"
)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;
    use std::time::Duration;

    use crate::github;
    use crate::http::HttpTimeouts;

    use super::*;

    fn test_agent() -> ureq::Agent {
        let two_secs = Duration::from_secs(2);
        http::agent_with_timeouts(HttpTimeouts {
            resolve: two_secs,
            connect: two_secs,
            send_request: two_secs,
            send_body: two_secs,
            recv_response: two_secs,
            recv_body: two_secs,
        })
    }

    #[test]
    fn fetch_retries_once_on_transient_transport_error_and_succeeds() {
        let payload = b"pinned-archive-bytes";
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local tcp listener");
        let addr = listener.local_addr().expect("read local addr");
        let attempts = Arc::new(AtomicUsize::new(0));
        let server_attempts = Arc::clone(&attempts);

        let server = thread::spawn(move || {
            // Attempt 1: accept and drop immediately without writing a response
            // (triggers a transient EOF/transport error).
            if let Ok((stream, _)) = listener.accept() {
                server_attempts.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
            // Attempt 2: read request headers and return 200 OK with the payload.
            if let Ok((mut stream, _)) = listener.accept() {
                server_attempts.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(payload);
            }
        });

        let dir = tempfile::tempdir().expect("create tempdir");
        let pin = Pin {
            name: "sample.bin".to_owned(),
            source: Source::Url(format!("http://{addr}/sample.bin")),
            sha256: sha256(payload),
        };
        let agent = test_agent();
        let api = Api {
            url: github::API_URL,
            token: None,
        };

        let findings = fetch_with(
            dir.path(),
            &[pin],
            "test-pins.toml",
            1024,
            api,
            &agent,
            Duration::from_millis(10),
        )
        .expect("second attempt should succeed");

        server.join().expect("server thread finishes cleanly");

        assert!(
            findings.is_empty(),
            "expected no findings, got {}",
            findings.len()
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(
            std::fs::read(dir.path().join("sample.bin")).expect("read fetched file"),
            payload
        );
    }

    #[test]
    fn fetch_caps_retries_at_one_on_consecutive_transient_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local tcp listener");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let addr = listener.local_addr().expect("read local addr");
        let attempts = Arc::new(AtomicUsize::new(0));
        let server_attempts = Arc::clone(&attempts);
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);

        let server = thread::spawn(move || {
            while !server_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        server_attempts.fetch_add(1, Ordering::SeqCst);
                        drop(stream);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = tempfile::tempdir().expect("create tempdir");
        let pin = Pin {
            name: "sample.bin".to_owned(),
            source: Source::Url(format!("http://{addr}/sample.bin")),
            sha256: sha256(b"anything"),
        };
        let agent = test_agent();
        let api = Api {
            url: github::API_URL,
            token: None,
        };

        let result = fetch_with(
            dir.path(),
            &[pin],
            "test-pins.toml",
            1024,
            api,
            &agent,
            Duration::from_millis(10),
        );

        stop.store(true, Ordering::SeqCst);
        server.join().expect("server thread finishes cleanly");

        assert!(
            result.is_err(),
            "two consecutive transient errors must fail"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "transient transport error must be retried at most once"
        );
    }

    #[test]
    fn fetch_does_not_retry_http_status_errors() {
        let payload = b"anything";
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local tcp listener");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let addr = listener.local_addr().expect("read local addr");
        let attempts = Arc::new(AtomicUsize::new(0));
        let server_attempts = Arc::clone(&attempts);
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);

        let server = thread::spawn(move || {
            while !server_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let attempt = server_attempts.fetch_add(1, Ordering::SeqCst) + 1;
                        let _ = stream.set_nonblocking(false);
                        let mut buf = [0u8; 1024];
                        let _ = stream.read(&mut buf);
                        if attempt == 1 {
                            let _ = stream.write_all(
                                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        } else {
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len()
                            );
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.write_all(payload);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = tempfile::tempdir().expect("create tempdir");
        let pin = Pin {
            name: "sample.bin".to_owned(),
            source: Source::Url(format!("http://{addr}/sample.bin")),
            sha256: sha256(payload),
        };
        let agent = test_agent();
        let api = Api {
            url: github::API_URL,
            token: None,
        };

        let result = fetch_with(
            dir.path(),
            &[pin],
            "test-pins.toml",
            1024,
            api,
            &agent,
            Duration::from_millis(10),
        );

        stop.store(true, Ordering::SeqCst);
        server.join().expect("server thread finishes cleanly");

        let Err(error) = result else {
            panic!("HTTP 500 should fail");
        };
        assert!(
            error.chain().any(|cause| matches!(
                cause.downcast_ref::<ureq::Error>(),
                Some(ureq::Error::StatusCode(500))
            )),
            "expected ureq::Error::StatusCode(500) in error chain, got: {error:#}"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "HTTP status error must not be retried"
        );
    }

    #[test]
    fn transient_error_classifier_matches_json_io_errors_only() {
        struct FailingReader;
        impl std::io::Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "chunked body reset mid-stream",
                ))
            }
        }

        let io_json_err = serde_json::from_reader::<_, serde_json::Value>(FailingReader)
            .expect_err("failing reader produces json io error");
        assert!(is_transient_transport_error(&ureq::Error::Json(
            io_json_err
        )));

        let syntax_json_err = serde_json::from_str::<serde_json::Value>("{not json")
            .expect_err("invalid json produces syntax error");
        assert!(!is_transient_transport_error(&ureq::Error::Json(
            syntax_json_err
        )));
    }
}
