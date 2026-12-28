#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "unit tests write temporary cache fixtures and bind loopback TLS servers directly (ADR 0059)"
)]

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use goodfetch_engine::browser_cache::{
    BrowserCache, CacheLocation, PinnedArtifact, content_digest, single_file_tree_digest,
};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::dns::HostMapping;
use goodfetch_engine::home::Home;
use goodfetch_engine::pinned_download::{Digest, Fetching};
use goodfetch_engine::tls::Trust;
use goodfetch_protocol::browser_cache::{ArtifactKind, PinnedBy};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::run::warning::HUMAN_INPUT_FALLBACK;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::TestEnv;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::live_run::LiveRun;

use super::bogazici_tests::{bogazici_sample_gzip, cursory_vertical_gzip, gzip_bytes};
use super::recordings::{
    BOGAZICI_FILE, BOGAZICI_VERSION, CURSORY_FILE, MAX_RECORDINGS_BYTES, RecordingSource,
    bogazici_pin_with_digest, bogazici_replacement_path, load_with_pins, replacement_path,
};
use super::{BOGAZICI_NAME, Plan, bogazici_pin, cursory_pin};

const TEST_HOST: &str = "recordings.goodfetch.test";

fn test_pinned_by() -> PinnedBy {
    PinnedBy {
        product: Product::Collie,
        product_version: ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap(),
    }
}

/// Minimal loopback HTTPS server for testing pinned Browser cache downloads
/// without live network access (ADRs 0043 and 0059).
struct LoopbackHttps {
    port: u16,
    authority: CertificateDer<'static>,
    hits: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl LoopbackHttps {
    async fn start(files: BTreeMap<String, Vec<u8>>) -> Self {
        let authority_key = rcgen::KeyPair::generate().expect("ca key");
        let mut authority_params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("ca");
        authority_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let authority = authority_params
            .self_signed(&authority_key)
            .expect("self-signed ca");
        let issuer = rcgen::Issuer::new(authority_params, authority_key);
        let leaf_key = rcgen::KeyPair::generate().expect("leaf key");
        let leaf = rcgen::CertificateParams::new(vec![TEST_HOST.to_owned()])
            .expect("leaf params")
            .signed_by(&leaf_key, &issuer)
            .expect("signed leaf");
        #[expect(
            deprecated,
            reason = "rustls 0.23.48 deprecated ring::default_provider for lacking post-quantum algorithms; workspace uses ring rather than aws-lc-rs"
        )]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
            )
            .expect("server config");
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener =
            tokio::net::TcpListener::bind(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0))
                .await
                .expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        let hits = Arc::new(AtomicUsize::new(0));
        let files = Arc::new(files);
        let task_hits = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                while connections.try_join_next().is_some() {}
                let acceptor = acceptor.clone();
                let files = Arc::clone(&files);
                let hits = Arc::clone(&task_hits);
                connections.spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buf = Vec::new();
                    let mut chunk = [0_u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 8192 {
                        match tls.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let req = String::from_utf8_lossy(&buf);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    hits.fetch_add(1, Ordering::SeqCst);
                    let (status, body) = match files.get(path) {
                        Some(bytes) => ("200 OK", bytes.as_slice()),
                        None => ("404 Not Found", &[][..]),
                    };
                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = tls.write_all(header.as_bytes()).await;
                    let _ = tls.write_all(body).await;
                    let _ = tls.shutdown().await;
                });
            }
        });
        Self {
            port,
            authority: authority.der().clone(),
            hits,
            task,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("https://{TEST_HOST}:{}{path}", self.port)
    }

    fn fetching(&self, clock: Clock) -> Fetching {
        Fetching {
            offline: None,
            resolve: HostMapping::default().with(TEST_HOST, vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
            trust: Trust::default_roots()
                .with_trusted_cas(TEST_HOST, vec![self.authority.clone()])
                .expect("trusted loopback CA"),
            ..Fetching::new(clock)
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for LoopbackHttps {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Lays out a self-consistent prepared Browser cache entry for `pin` holding
/// `file_name` with `bytes`.
fn lay_out_prepared_entry(
    cache_root: &Path,
    pin: &PinnedArtifact,
    file_name: &str,
    bytes: &[u8],
    timestamp: jiff::Timestamp,
) -> std::path::PathBuf {
    let folder = cache_root
        .join(pin.id.kind.as_str())
        .join(&pin.id.name)
        .join(&pin.id.build);
    let files_dir = folder.join("files");
    std::fs::create_dir_all(&files_dir).expect("create prepared files dir");
    std::fs::write(files_dir.join(file_name), bytes).expect("write prepared artifact file");
    let digest = content_digest(&files_dir).expect("compute prepared tree digest");
    std::fs::write(folder.join("lock"), "").expect("write lock file");
    let entry = json!({
        "format_version": "0.1",
        "artifact": {
            "kind": pin.id.kind.as_str(),
            "name": pin.id.name,
            "build": pin.id.build,
        },
        "digest": digest.to_string(),
        "installed_at": timestamp.to_string(),
        "used_at": timestamp.to_string(),
    });
    std::fs::write(folder.join("entry.json"), entry.to_string()).expect("write entry.json");
    folder
}

/// A user-supplied Boğaziçi replacement in the Browser cache loads in place of
/// LGPL Cursory without initiating any Cursory network download, and an
/// oversized replacement file (> `MAX_RECORDINGS_BYTES`) is refused cleanly.
#[tokio::test]
async fn load_uses_bogazici_replacement_without_fetching_cursory_and_rejects_oversized() {
    let env = TestEnv::new();
    let (live, served) = LiveRun::start(&env).await;
    let home = Home::new(env.home().to_path_buf());
    let cache_root = CacheLocation::new(home.root(), None).root().to_path_buf();
    let replacement = bogazici_replacement_path(&cache_root);
    std::fs::create_dir_all(replacement.parent().unwrap()).unwrap();
    std::fs::write(&replacement, bogazici_sample_gzip()).unwrap();

    // Stand-in server pretending to host Cursory; must receive ZERO hits when
    // Boğaziçi replacement is present.
    let cursory_bytes = cursory_vertical_gzip();
    let stand_in = LoopbackHttps::start(BTreeMap::from([(
        format!("/{CURSORY_FILE}"),
        cursory_bytes.clone(),
    )]))
    .await;
    let mut cursory_test_pin = cursory_pin();
    cursory_test_pin.url = stand_in.url(&format!("/{CURSORY_FILE}"));
    cursory_test_pin.archive_digest = Some(Digest::of(&cursory_bytes));
    cursory_test_pin.digest = single_file_tree_digest(CURSORY_FILE, Digest::of(&cursory_bytes));

    let pinned_by = test_pinned_by();
    let default_bogazici = bogazici_pin();
    let default_cursory = cursory_pin();
    let loaded = tokio::select! {
        loaded = load_with_pins(
            &home,
            &live.run.identity,
            &pinned_by,
            &default_bogazici,
            &cursory_test_pin,
            stand_in.fetching(live.run.identity.clock()),
        ) => loaded,
        () = served => panic!("engine exited early"),
    }
    .expect("Boğaziçi replacement must load");

    assert_eq!(loaded.recordings.source(), RecordingSource::Bogazici);
    assert!(
        loaded.held.is_empty(),
        "replacement file needs no cache hold"
    );
    assert_eq!(
        stand_in.hits(),
        0,
        "when Boğaziçi loads, Cursory must be checked offline-only with zero downloads"
    );

    // Oversized sparse replacement file (> MAX_RECORDINGS_BYTES) is rejected
    // cleanly without reading past the compressed limit.
    let env2 = TestEnv::new();
    let (live2, served2) = LiveRun::start_strict_replay(&env2).await;
    let home2 = Home::new(env2.home().to_path_buf());
    let cache_root2 = CacheLocation::new(home2.root(), None).root().to_path_buf();
    let replacement2 = bogazici_replacement_path(&cache_root2);
    std::fs::create_dir_all(replacement2.parent().unwrap()).unwrap();
    let sparse = std::fs::File::create(&replacement2).unwrap();
    sparse.set_len(MAX_RECORDINGS_BYTES + 1).unwrap();
    drop(sparse);

    let rejected = tokio::select! {
        loaded = load_with_pins(
            &home2,
            &live2.run.identity,
            &pinned_by,
            &default_bogazici,
            &default_cursory,
            Fetching::new(live2.run.identity.clock()).force_offline(),
        ) => loaded,
        () = served2 => panic!("engine exited early"),
    };
    assert!(
        rejected.is_none(),
        "oversized Boğaziçi replacement must be refused and fall back to None"
    );
}

/// With a pinned `archive_digest`, `load_with_pins` downloads Boğaziçi over
/// loopback TLS into `BrowserCache`, verifies archive + tree digests, reuses
/// the cached copy with zero additional requests, and rejects both tampered
/// server bytes and tampered on-disk cache files.
#[tokio::test]
async fn load_downloads_pinned_bogazici_over_loopback_tls_verifies_digest_and_rejects_tamper() {
    let valid_bytes = bogazici_sample_gzip();
    let valid_digest = Digest::of(&valid_bytes);
    let tampered_bytes = gzip_bytes(
        b"Action Type,Timestamp,X,Y,Button,State,Window Name\nMove,1.0,0,0,None,Move,W\nMove,1.1,50,50,None,Move,W\n",
    );
    let stand_in = LoopbackHttps::start(BTreeMap::from([
        (format!("/valid/{BOGAZICI_FILE}"), valid_bytes.clone()),
        (format!("/tampered/{BOGAZICI_FILE}"), tampered_bytes),
    ]))
    .await;

    let pinned_by = test_pinned_by();
    let default_cursory = cursory_pin();
    let env = TestEnv::new();
    let (live, served) = LiveRun::start(&env).await;
    let home = Home::new(env.home().to_path_buf());
    let mut pinned = bogazici_pin_with_digest(Some(valid_digest));
    pinned.url = stand_in.url(&format!("/valid/{BOGAZICI_FILE}"));

    // 1. First load downloads over loopback TLS and caches it; 2. Second load
    // reuses the cached copy with zero extra HTTP hits.
    let (first, second) = tokio::select! {
        pair = async {
            let first = load_with_pins(
                &home,
                &live.run.identity,
                &pinned_by,
                &pinned,
                &default_cursory,
                stand_in.fetching(live.run.identity.clock()),
            )
            .await
            .expect("pinned Boğaziçi must download and load");
            let first_summary = (first.recordings.source(), first.held.len(), stand_in.hits());
            drop(first);

            let second = load_with_pins(
                &home,
                &live.run.identity,
                &pinned_by,
                &pinned,
                &default_cursory,
                stand_in.fetching(live.run.identity.clock()),
            )
            .await
            .expect("cached Boğaziçi must reload without re-downloading");
            let second_summary = (second.recordings.source(), second.held.len(), stand_in.hits());
            (first_summary, second_summary)
        } => pair,
        () = served => panic!("engine exited early"),
    };
    drop(live);
    assert_eq!(first, (RecordingSource::Bogazici, 1, 1));
    assert_eq!(second, (RecordingSource::Bogazici, 1, 1));

    // 3. Tampered server payload (digest mismatch) is rejected.
    let env_bad = TestEnv::new();
    let (live_bad, served_bad) = LiveRun::start(&env_bad).await;
    let home_bad = Home::new(env_bad.home().to_path_buf());
    let mut bad_url_pin = bogazici_pin_with_digest(Some(valid_digest));
    bad_url_pin.url = stand_in.url(&format!("/tampered/{BOGAZICI_FILE}"));
    let mut unpinned_cursory = cursory_pin();
    unpinned_cursory.archive_digest = None;

    let rejected_download = tokio::select! {
        loaded = load_with_pins(
            &home_bad,
            &live_bad.run.identity,
            &pinned_by,
            &bad_url_pin,
            &unpinned_cursory,
            stand_in.fetching(live_bad.run.identity.clock()),
        ) => loaded,
        () = served_bad => panic!("engine exited early"),
    };
    assert!(
        rejected_download.is_none(),
        "tampered download must fail digest verification and fall back to None"
    );

    // 4. Tampered cached file on disk is refused and removed offline.
    let cache_root = CacheLocation::new(home.root(), None).root().to_path_buf();
    let cached_file = cache_root
        .join(ArtifactKind::MouseMovements.as_str())
        .join(BOGAZICI_NAME)
        .join(BOGAZICI_VERSION)
        .join("files")
        .join(BOGAZICI_FILE);
    assert!(cached_file.is_file());
    std::fs::write(&cached_file, b"tampered-on-disk").unwrap();

    let env_tamper = TestEnv::new();
    let (live_tamper, served_tamper) = LiveRun::start_strict_replay(&env_tamper).await;
    let rejected_tamper = tokio::select! {
        loaded = load_with_pins(
            &home,
            &live_tamper.run.identity,
            &pinned_by,
            &pinned,
            &default_cursory,
            Fetching::new(live_tamper.run.identity.clock()).force_offline(),
        ) => loaded,
        () = served_tamper => panic!("engine exited early"),
    };
    assert!(
        rejected_tamper.is_none(),
        "tampered on-disk cache entry must be rejected"
    );
    assert!(
        !cached_file.exists(),
        "BrowserCache::prepare must remove a tampered entry on a writable cache"
    );
}

/// With an unpinned Boğaziçi descriptor (`archive_digest: None` and empty
/// sentinel tree digest), `load_with_pins` reads a self-consistent prepared
/// Browser cache entry via `find_prepared`, merges it with locally
/// cached/replaced Cursory into `bogazici+cursory`, and rejects a tampered
/// prepared entry.
#[tokio::test]
async fn load_reads_prepared_unpinned_bogazici_via_find_prepared_and_merges_with_cursory() {
    let env = TestEnv::new();
    let (live, served) = LiveRun::start_strict_replay(&env).await;
    let home = Home::new(env.home().to_path_buf());
    let cache_root = CacheLocation::new(home.root(), None).root().to_path_buf();
    let pin = bogazici_pin_with_digest(None);
    assert_eq!(pin.archive_digest, None);
    assert_eq!(pin.digest, Digest::of(&[]));

    let folder = lay_out_prepared_entry(
        &cache_root,
        &pin,
        BOGAZICI_FILE,
        &bogazici_sample_gzip(),
        live.run.identity.clock().timestamp(),
    );

    let results = tokio::select! {
        res = async {
            let offline = Fetching::new(live.run.identity.clock()).force_offline();
            let pinned_by = test_pinned_by();
            let default_cursory = cursory_pin();

            // 1. Prepared Boğaziçi alone -> Bogazici with 1 held cache artifact.
            let only_b = load_with_pins(
                &home,
                &live.run.identity,
                &pinned_by,
                &pin,
                &default_cursory,
                offline.clone(),
            )
            .await
            .expect("prepared Boğaziçi must load via find_prepared");
            let b_summary = (
                only_b.recordings.source(),
                only_b.held.len(),
                only_b.recordings.len(),
            );
            drop(only_b);

            // 2. Add Cursory replacement -> Combined (`bogazici+cursory`).
            let cursory_path = replacement_path(&cache_root);
            std::fs::create_dir_all(cursory_path.parent().unwrap()).unwrap();
            std::fs::write(&cursory_path, cursory_vertical_gzip()).unwrap();
            let combined = load_with_pins(
                &home,
                &live.run.identity,
                &pinned_by,
                &pin,
                &default_cursory,
                offline.clone(),
            )
            .await
            .expect("Boğaziçi + Cursory must merge");
            let combined_summary = (
                combined.recordings.source(),
                combined.held.len(),
                combined.recordings.len(),
            );
            drop(combined);

            // 3. Tamper prepared Boğaziçi file and remove Cursory -> rejected.
            std::fs::remove_file(&cursory_path).unwrap();
            std::fs::write(folder.join("files").join(BOGAZICI_FILE), b"tampered").unwrap();
            let tampered = load_with_pins(
                &home,
                &live.run.identity,
                &pinned_by,
                &pin,
                &default_cursory,
                offline,
            )
            .await;
            (b_summary, combined_summary, tampered.is_none())
        } => res,
        () = served => panic!("engine exited early"),
    };

    assert_eq!(results.0, (RecordingSource::Bogazici, 1, 3));
    assert_eq!(results.1, (RecordingSource::Combined, 1, 4));
    assert!(
        results.2,
        "tampered prepared entry must be rejected by find_prepared"
    );

    let cache = BrowserCache::new(
        &CacheLocation::new(home.root(), None),
        live.run.identity.owner().blocking_threads(),
    );
    assert!(
        cache
            .find_prepared(&pin.id, live.run.identity.clock().timestamp())
            .await
            .unwrap()
            .is_none()
    );
}

/// Opens `Plan::open` + `Plan::chosen` under `strict_replay`, returning
/// `(source_name, is_fallback, warning_codes, provenance_entry)`.
async fn open_and_record_strict_replay(
    env: &TestEnv,
    session: &SessionId,
) -> (&'static str, bool, Vec<String>, Value) {
    let (live, mut served) = LiveRun::start_strict_replay(env).await;
    let home = Home::new(env.home().to_path_buf());
    let run_id = live.run.identity.id().to_string();
    let pinned_by = test_pinned_by();
    let (source, fallback, warnings) = tokio::select! {
        res = async {
            let plan = Plan::open(&home, &live.run.identity, &pinned_by).await;
            plan.chosen(&live.run, session).await;
            let warnings: Vec<String> = live
                .run
                .state
                .read(|conn| {
                    let mut stmt = conn.prepare("SELECT code FROM warnings ORDER BY position")?;
                    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
                    rows.collect::<Result<Vec<_>, _>>()
                })
                .await
                .expect("read warnings");
            (plan.shapes.source_name(), plan.shapes.is_fallback(), warnings)
        } => res,
        () = &mut served => panic!("engine exited early"),
    };
    drop(live);
    served.await;
    let prov = std::fs::read_to_string(
        HomeLayout::of(env.home()).run_trace(&run_id, RUN_TRACE_PROVENANCE),
    )
    .expect("read provenance");
    let entry: Value = prov
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|entry| entry["action"] == json!("human_input"))
        .expect("human_input provenance entry");
    (source, fallback, warnings, entry)
}

/// `Plan::open` + `Plan::chosen` records the active recording source in
/// Provenance (`"ghost_cursor"`, `"bogazici"`, `"bogazici+cursory"`) and emits
/// `human_input_fallback` only when falling back offline.
#[tokio::test]
async fn plan_open_and_chosen_records_provenance_and_fallback_warning_offline() {
    let session = SessionId("sess-bogazici".to_owned());

    // 1. Offline empty cache -> ghost_cursor + human_input_fallback warning.
    let fallback_env = TestEnv::new();
    let (fallback_source, is_fallback, fallback_warnings, fallback_entry) =
        open_and_record_strict_replay(&fallback_env, &session).await;
    assert_eq!(fallback_source, "ghost_cursor");
    assert!(is_fallback);
    assert!(
        fallback_warnings
            .iter()
            .any(|code| code == HUMAN_INPUT_FALLBACK),
        "expected {HUMAN_INPUT_FALLBACK} warning, got {fallback_warnings:?}"
    );
    assert_eq!(fallback_entry["source"], json!("ghost_cursor"));
    assert_eq!(fallback_entry["fell_back"], json!(true));
    assert_eq!(fallback_entry["scope"], json!("engine_actions_only"));

    // 2. Boğaziçi replacement present -> source="bogazici", zero fallback warning.
    let dataset_env = TestEnv::new();
    let dataset_cache = CacheLocation::new(dataset_env.home(), None)
        .root()
        .to_path_buf();
    let bogazici_path = bogazici_replacement_path(&dataset_cache);
    std::fs::create_dir_all(bogazici_path.parent().unwrap()).unwrap();
    std::fs::write(&bogazici_path, bogazici_sample_gzip()).unwrap();

    let (bogazici_source, bogazici_fallback, bogazici_warnings, bogazici_entry) =
        open_and_record_strict_replay(&dataset_env, &session).await;
    assert_eq!(bogazici_source, "bogazici");
    assert!(!bogazici_fallback);
    assert_eq!(
        bogazici_warnings,
        Vec::<String>::new(),
        "Boğaziçi recordings must not emit fallback warnings"
    );
    assert_eq!(bogazici_entry["source"], json!("bogazici"));
    assert_eq!(bogazici_entry["fell_back"], json!(false));

    // 3. Boğaziçi + Cursory replacements present -> source="bogazici+cursory".
    let combined_env = TestEnv::new();
    let combined_cache = CacheLocation::new(combined_env.home(), None)
        .root()
        .to_path_buf();
    let combined_bogazici_path = bogazici_replacement_path(&combined_cache);
    std::fs::create_dir_all(combined_bogazici_path.parent().unwrap()).unwrap();
    std::fs::write(&combined_bogazici_path, bogazici_sample_gzip()).unwrap();
    let cursory_path = replacement_path(&combined_cache);
    std::fs::create_dir_all(cursory_path.parent().unwrap()).unwrap();
    std::fs::write(&cursory_path, cursory_vertical_gzip()).unwrap();
    let (combined_source, combined_fallback, combined_warnings, combined_entry) =
        open_and_record_strict_replay(&combined_env, &session).await;
    assert_eq!(combined_source, "bogazici+cursory");
    assert!(!combined_fallback);
    assert_eq!(combined_warnings, Vec::<String>::new());
    assert_eq!(combined_entry["source"], json!("bogazici+cursory"));
    assert_eq!(combined_entry["fell_back"], json!(false));
}

/// Regression (B3): when a pin carries `archive_digest: None` together with a
/// non-empty pinned tree `digest` (`!= Digest::of(&[])`), `load_with_pins` must
/// still enforce `pin.digest` via `BrowserCache::prepare` (evicting a
/// self-consistent mismatched cache entry on a writable cache and refusing
/// network downloads with `NoArchiveDigest`), while accepting a matching
/// prepared entry without touching the network.
#[tokio::test]
async fn load_enforces_pinned_tree_digest_when_archive_digest_is_none() {
    let actual_bytes = bogazici_sample_gzip();
    let expected_different_bytes = gzip_bytes(
        b"Action Type,Timestamp,X,Y,Button,State,Window Name\nMove,1.0,0,0,None,Move,W\nMove,1.1,90,45,None,Move,W\n",
    );
    let stand_in = LoopbackHttps::start(BTreeMap::from([(
        format!("/{BOGAZICI_FILE}"),
        expected_different_bytes.clone(),
    )]))
    .await;

    let env = TestEnv::new();
    let (live, served) = LiveRun::start(&env).await;
    let home = Home::new(env.home().to_path_buf());
    let cache_root = CacheLocation::new(home.root(), None).root().to_path_buf();

    let mut mismatched_pin = bogazici_pin_with_digest(None);
    mismatched_pin.url = stand_in.url(&format!("/{BOGAZICI_FILE}"));
    mismatched_pin.digest =
        single_file_tree_digest(BOGAZICI_FILE, Digest::of(&expected_different_bytes));

    let folder = lay_out_prepared_entry(
        &cache_root,
        &mismatched_pin,
        BOGAZICI_FILE,
        &actual_bytes,
        live.run.identity.clock().timestamp(),
    );
    let mut offline_cursory = cursory_pin();
    offline_cursory.archive_digest = None;
    let pinned_by = test_pinned_by();

    let (rejected_is_none, hits_after_reject, evicted_after_reject, matched_summary, final_hits) = tokio::select! {
        res = async {
            let fetching = stand_in.fetching(live.run.identity.clock());
            let rejected = load_with_pins(
                &home,
                &live.run.identity,
                &pinned_by,
                &mismatched_pin,
                &offline_cursory,
                fetching.clone(),
            )
            .await;
            let hits_after_reject = stand_in.hits();
            let evicted_after_reject = !folder.join("files").join(BOGAZICI_FILE).exists();

            // Re-populate with matching tree digest and archive_digest: None -> accepted offline.
            let mut matching_pin = bogazici_pin_with_digest(None);
            matching_pin.url = stand_in.url(&format!("/{BOGAZICI_FILE}"));
            matching_pin.digest =
                single_file_tree_digest(BOGAZICI_FILE, Digest::of(&actual_bytes));
            lay_out_prepared_entry(
                &cache_root,
                &matching_pin,
                BOGAZICI_FILE,
                &actual_bytes,
                live.run.identity.clock().timestamp(),
            );
            let matched = load_with_pins(
                &home,
                &live.run.identity,
                &pinned_by,
                &matching_pin,
                &offline_cursory,
                fetching,
            )
            .await
            .expect("matching cache-only pinned tree digest must load");
            let summary = (matched.recordings.source(), matched.held.len());
            drop(matched);
            (
                rejected.is_none(),
                hits_after_reject,
                evicted_after_reject,
                summary,
                stand_in.hits(),
            )
        } => res,
        () = served => panic!("engine exited early"),
    };

    assert!(
        rejected_is_none,
        "self-consistent cache entry with wrong digest must be rejected"
    );
    assert_eq!(
        hits_after_reject, 0,
        "archive_digest: None must refuse network downloads"
    );
    assert!(
        evicted_after_reject,
        "mismatched entry must be evicted on a writable cache"
    );
    assert_eq!(matched_summary, (RecordingSource::Bogazici, 1));
    assert_eq!(final_hits, 0);
}
