//! An Operator-configured endpoint's own client certificate (ADR 0042,
//! issues 1648 and 3787): an endpoint whose host `tls.client_certificates`
//! lists presents that certificate, its key resolved when the handshake
//! starts, never before, and only through a provider every engine carries;
//! a certificate listed for another host is never presented to it. Proved
//! on the Secret-provider endpoint as a Run's provider receives it, on the
//! OTLP collector as the process's exports reach it, on `browser.mirror`
//! through `BrowserCache::prepare` and on the Clean-up rules' source
//! through `rule_sources::get`, against the Proving ground's host that
//! requires mutual TLS; its request log and the Audit log are the oracle.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use goodfetch_engine::audit::AuditLog;
use goodfetch_engine::browser_cache::{
    BrowserCache, BuildPlatform, CHROME_FOR_TESTING, CacheError, CacheLocation, PinnedArtifact,
};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::egress::Policy as EgressPolicy;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::Home;
use goodfetch_engine::http_client::WholeFailure;
use goodfetch_engine::mask::Redaction;
use goodfetch_engine::otlp::{Collector, ExportFailure};
use goodfetch_engine::pinned_download::{Digest, Fetching};
use goodfetch_engine::rule_sources::{self, SourceFailure};
use goodfetch_engine::secret_endpoint::SecretProviderEndpoint;
use goodfetch_engine::secrets::{
    Carried, ConfigProblem, DriverSlot, Keychain, ProviderFailure, ProviderInputs, Resolving,
    SecretProvider, Secrets,
};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::tls::ClientCertificateFailure;
use goodfetch_protocol::browser_cache::{
    ArtifactId, ArtifactKind, CHROME_FOR_TESTING_STORAGE, DownloadFailure, PinnedBy,
};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::secret_reference::{Provider, SecretReference};
use goodfetch_test_support::{ProvingGround, TestEnv};
use hyper::Request;
use hyper::body::Bytes;
use serde_json::{Value, json};

use crate::operator_endpoints::{at_catalog, authority, machine_settings};

const SEED: u64 = 1648;

/// The Proving ground's host that requires a client certificate its client
/// authority signed.
const MUTUAL: &str = "client-certificate.certificates.test";

/// Its other host that requires one, outside the first's name.
const OTHER_MUTUAL: &str = "other-client-certificate.certificates.test";

/// A provider that holds no value: what a test reads is the endpoint its
/// factory was given.
struct Holding;

impl SecretProvider for Holding {
    fn resolve<'a>(&'a self, _reference: &'a SecretReference) -> Resolving<'a> {
        Box::pin(async { Err(ProviderFailure::Missing) })
    }

    fn check_config(&self) -> Result<(), ConfigProblem> {
        Ok(())
    }
}

/// The engine's Secrets over `environment`, recording each resolution in
/// `audit`, with a Vault provider whose factory keeps the endpoint it is
/// given in `endpoint`.
fn secrets(
    env: &TestEnv,
    environment: BTreeMap<OsString, OsString>,
    audit: &Arc<AuditLog>,
    endpoint: &Arc<OnceLock<SecretProviderEndpoint>>,
) -> Secrets {
    #[expect(
        clippy::disallowed_methods,
        reason = "the test's Secrets draw their retry jitter from a seeded Entropy (ADR 0059)"
    )]
    let entropy = Entropy::seeded(0);
    let kept = Arc::clone(endpoint);
    Secrets::new(
        Carried {
            environment,
            keychain: Keychain::absent(),
            home: Home::new(env.home().to_path_buf()),
            entropy,
        },
        Arc::clone(audit),
        Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
        Clock::system(),
    )
    .with_configured(
        Provider::Vault,
        Arc::new(move |inputs: &ProviderInputs<'_>| {
            let _ = kept.set(SecretProviderEndpoint::of(inputs));
            Arc::new(Holding) as Arc<dyn SecretProvider>
        }),
    )
}

/// The OTLP collector the machine's `settings` configure, made before the
/// engine, as the process's exports are, and the slot the engine fills with
/// its driver.
fn collector(settings: &Resolved) -> (Collector, DriverSlot) {
    let keys = DriverSlot::default();
    let collector = Collector::of(
        settings,
        Clock::system(),
        TaskOwner::root(BlockingPolicy::Inline).blocking_threads(),
    )
    .with_client_certificates(settings, keys.clone());
    (collector, keys)
}

/// A Run's Secret-provider endpoint, as its Vault provider is built with
/// it, and the Audit log its key's resolution is recorded in. The fields
/// drop in order, so the Proving ground stops before the environment checks
/// that nothing it started is left.
struct Fixture {
    proving_ground: ProvingGround,
    audit: Arc<AuditLog>,
    env: TestEnv,
}

impl Fixture {
    fn new() -> Self {
        let env = TestEnv::new();
        let proving_ground = ProvingGround::start(&env, SEED).unwrap();
        let audit = Arc::new(AuditLog::of(
            &Home::new(env.home().to_path_buf()),
            None,
            Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
        ));
        Self {
            proving_ground,
            audit,
            env,
        }
    }

    /// The settings of a Run whose `tls.client_certificates` lists the
    /// Proving ground's client certificate for `listed`, its key at
    /// `key`, trusting the Proving ground's authority for
    /// `certificates.test`.
    fn settings(&self, listed: &str, key: &str) -> Resolved {
        self.settings_with_mirror(listed, key, None)
    }

    /// The user configuration for [`Self::settings`].
    fn configuration(&self, listed: &str, key: &str) -> Value {
        let own = self.proving_ground.client_certificate().unwrap();
        let tls = json!({
            "trusted_cas": {
                "certificates.test": [authority(&self.proving_ground)],
                "catalog.test": [authority(&self.proving_ground)],
            },
            "client_certificates": {
                listed: { "certificate": own.certificate.display().to_string(), "key": key },
            },
        });
        at_catalog(&self.proving_ground, &tls)
    }

    /// As [`Self::settings`], optionally setting `browser.mirror`.
    fn settings_with_mirror(&self, listed: &str, key: &str, mirror: Option<&str>) -> Resolved {
        let mut config = self.configuration(listed, key);
        if let Some(mirror) = mirror {
            config["browser"] = json!({ "mirror": mirror });
        }
        machine_settings(json!({}), config)
    }

    /// A [`Fetching`] built under `settings` with a filled carried driver slot.
    fn fetching(&self, settings: &Resolved) -> Fetching {
        let keys = DriverSlot::default();
        self.build_driver(&keys);
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        goodfetch_test_support::runtime().block_on(Fetching::of(
            settings,
            Clock::system(),
            &owner,
            Some(&keys),
        ))
    }

    /// Attempts to prepare a pinned Chrome for Testing build under `fetching`
    /// (which redirects below `browser.mirror` at [`MUTUAL`]).
    fn prepare_from_mirror(&self, fetching: &Fetching) -> Result<(), CacheError> {
        let location = CacheLocation::new(self.env.home(), None);
        let cache = BrowserCache::new(
            &location,
            TaskOwner::root(BlockingPolicy::Inline).blocking_threads(),
        );
        let pinned = PinnedArtifact {
            id: ArtifactId {
                kind: ArtifactKind::Browser,
                name: CHROME_FOR_TESTING.to_owned(),
                build: "mtls-test".to_owned(),
            },
            platform: Some(BuildPlatform::LinuxX64),
            url: format!("{CHROME_FOR_TESTING_STORAGE}/mtls-test/linux64/chrome-linux64.zip"),
            archive_digest: Some(Digest::of(b"expected-archive")),
            application_settings: BTreeMap::new(),
            digest: Digest::of(b"expected-tree"),
        };
        let pinned_by = PinnedBy {
            product: Product::Collie,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let now = jiff::Timestamp::try_from(self.env.start_time()).unwrap();
        goodfetch_test_support::runtime().block_on(async {
            cache
                .prepare(&pinned, &pinned_by, fetching, now, &mut |_| {})
                .await
                .map(|_| ())
        })
    }

    /// Fetches a Clean-up rules source at [`MUTUAL`] under `fetching`.
    fn fetch_rules(&self, fetching: &Fetching) -> Result<u16, SourceFailure> {
        let url = format!(
            "https://{MUTUAL}:{}/rules.json",
            self.proving_ground.address().port()
        );
        goodfetch_test_support::runtime().block_on(async {
            rule_sources::get(&url, &[], fetching, 1024 * 1024)
                .await
                .map(|fetched| fetched.status)
        })
    }

    /// Fetches a `PageReachable` (`Gate::Session`) `filter_lists.extra` URL at
    /// `host` under `fetching`, allowing loopback so it reaches the Proving
    /// ground.
    fn fetch_page_reachable_extra(
        &self,
        host: &str,
        fetching: &Fetching,
    ) -> Result<u16, SourceFailure> {
        let url = format!(
            "https://{host}:{}/list.txt",
            self.proving_ground.address().port()
        );
        let policy = EgressPolicy::new(&["*"], &[] as &[&str])
            .unwrap()
            .with_private_ranges(&["127.0.0.0/8"])
            .unwrap();
        goodfetch_test_support::runtime().block_on(async {
            rule_sources::get_extra(&url, fetching, Some(&policy), 1024 * 1024)
                .await
                .map(|fetched| fetched.status)
        })
    }

    /// The engine's driver, its environment holding the client
    /// certificate's key at `OWN_KEY`, its Vault provider keeping the
    /// endpoint it is built with in `endpoint`.
    fn driver(&self, endpoint: &Arc<OnceLock<SecretProviderEndpoint>>) -> Secrets {
        let own = self.proving_ground.client_certificate().unwrap();
        let environment = [(OsString::from("OWN_KEY"), OsString::from(&own.key))].into();
        secrets(&self.env, environment, &self.audit, endpoint)
    }

    /// The Secret-provider endpoint a Run under `settings` builds its
    /// providers with.
    fn endpoint(&self, settings: &Resolved) -> SecretProviderEndpoint {
        let endpoint = Arc::new(OnceLock::new());
        drop(self.driver(&endpoint).for_run_under(
            settings,
            Duration::from_secs(30),
            Redaction::On,
        ));
        endpoint
            .get()
            .cloned()
            .expect("the Run built its providers")
    }

    /// Fills `keys` with the engine's driver, as the engine does once it
    /// built it.
    fn build_driver(&self, keys: &DriverSlot) {
        keys.fill(&self.driver(&Arc::new(OnceLock::new())));
    }

    /// Exports to `collector` at [`MUTUAL`]: the status, or why there was
    /// none.
    fn export(&self, collector: &Collector) -> Result<u16, ExportFailure> {
        let url = format!(
            "https://{MUTUAL}:{}/v1/traces",
            self.proving_ground.address().port()
        );
        let request = Request::post(url).body(Bytes::new()).unwrap();
        goodfetch_test_support::runtime().block_on(async {
            collector
                .send(request)
                .await
                .map(|answer| answer.status().as_u16())
        })
    }

    /// Reads a secret from `endpoint` at [`MUTUAL`]: the status, or why
    /// there was none.
    fn read(&self, endpoint: &SecretProviderEndpoint) -> Result<u16, WholeFailure> {
        let url = format!(
            "https://{MUTUAL}:{}/v1/secret/data/shop",
            self.proving_ground.address().port()
        );
        let request = Request::get(url).body(Bytes::new()).unwrap();
        goodfetch_test_support::runtime().block_on(async {
            endpoint
                .send(request)
                .await
                .map(|answer| answer.status().as_u16())
        })
    }

    /// The hosts of the requests the Proving ground received.
    fn requested(&self) -> Vec<String> {
        self.proving_ground
            .received_requests()
            .unwrap()
            .every()
            .map(|request| request.host.as_str().to_owned())
            .collect()
    }

    /// Each use of a Secret reference the Audit log records: its
    /// placeholder, reference and domain.
    fn keys_used(&self) -> Vec<Value> {
        self.audit
            .export()
            .unwrap()
            .into_iter()
            .map(|exported| serde_json::to_value(exported.entry).unwrap())
            .filter(|entry| entry["kind"] == "secret_reference_used")
            .map(|entry| {
                let details = &entry["details"];
                json!([
                    details["placeholder"],
                    details["reference"],
                    details["domain"]
                ])
            })
            .collect()
    }
}

/// Issue 1648: the Secret-provider endpoint at a host that requires mutual
/// TLS presents the client certificate `tls.client_certificates` lists for
/// it, so the request is answered; the key's reference is resolved when
/// the handshake starts, not when the endpoint is built, and the Audit log
/// records that use.
/// Covers: `story:4-34`, `setting:tls.client_certificates`
#[test]
fn a_provider_endpoint_presents_the_client_certificate_listed_for_its_host() {
    let fixture = Fixture::new();
    let endpoint = fixture.endpoint(&fixture.settings(MUTUAL, "env:OWN_KEY"));
    let before_any_handshake = fixture.keys_used();

    let read = fixture.read(&endpoint);

    assert_eq!(
        (
            read.is_ok(),
            fixture.requested(),
            before_any_handshake,
            fixture.keys_used()
        ),
        (
            true,
            vec![MUTUAL.to_owned()],
            Vec::new(),
            vec![json!(["tls.client_certificates", "env:OWN_KEY", MUTUAL])]
        ),
        "{read:?}"
    );
}

/// Covers: `setting:network.max_body_size`, `setting:tls.client_certificates`
#[test]
fn an_oversized_provider_reply_preserves_its_status_after_mutual_tls() {
    let fixture = Fixture::new();
    let mut config = fixture.configuration(MUTUAL, "env:OWN_KEY");
    config["network"]["max_body_size"] = json!(1);
    let endpoint = fixture.endpoint(&machine_settings(json!({}), config));

    let read = fixture.read(&endpoint);

    let Err(WholeFailure::TooLong { status }) = read else {
        panic!("the provider answer was too long: {read:?}");
    };
    assert_eq!(status.as_u16(), 200);
    assert_eq!(fixture.requested(), [MUTUAL]);
}

/// Issue 1648: a client certificate listed for another host is never
/// presented to the endpoint, so the host that requires one refuses the
/// handshake, nothing is requested and no key is resolved (the negative
/// control of the test above).
/// Covers: `story:4-34`, `setting:tls.client_certificates`
#[test]
fn a_provider_endpoint_presents_no_certificate_listed_for_another_host() {
    let fixture = Fixture::new();
    let endpoint = fixture.endpoint(&fixture.settings(OTHER_MUTUAL, "env:OWN_KEY"));

    let read = fixture.read(&endpoint);

    assert_eq!(
        (
            matches!(read, Err(WholeFailure::Network)),
            fixture.requested(),
            fixture.keys_used()
        ),
        (true, Vec::<String>::new(), Vec::<Value>::new()),
        "{read:?}"
    );
}

/// Issue 1648: an endpoint's key is read only through a provider every
/// engine carries, never through one that itself reaches an endpoint, such
/// as Vault's: the certificate cannot be used, and nothing is sent.
/// Covers: `setting:tls.client_certificates`
#[test]
fn an_endpoints_key_is_read_only_through_a_carried_provider() {
    let fixture = Fixture::new();
    let endpoint = fixture.endpoint(&fixture.settings(MUTUAL, "vault:secret/endpoint#key"));

    let read = fixture.read(&endpoint);

    let Err(WholeFailure::ClientCertificate(ClientCertificateFailure::Unusable { domain, .. })) =
        &read
    else {
        panic!("the endpoint's key is refused: {read:?}");
    };
    assert_eq!(
        (domain.as_str(), fixture.requested(), fixture.keys_used()),
        (MUTUAL, Vec::<String>::new(), Vec::<Value>::new())
    );
}

/// Issue 1648: the OTLP collector at a host that requires mutual TLS
/// presents the client certificate `tls.client_certificates` lists for it
/// once the engine built the driver that reads its key, so the export is
/// answered and the Audit log records the key's use; an export sent before
/// then presents none, and the host refuses it.
/// Covers: `story:4-34`, `setting:tls.client_certificates`
#[test]
fn the_collector_presents_the_client_certificate_listed_for_its_host_once_the_engine_runs() {
    let fixture = Fixture::new();
    let (collector, keys) = collector(&fixture.settings(MUTUAL, "env:OWN_KEY"));
    let before_the_engine = fixture.export(&collector);

    fixture.build_driver(&keys);
    let exported = fixture.export(&collector);

    assert_eq!(
        (
            matches!(before_the_engine, Err(ExportFailure(WholeFailure::Network))),
            exported.is_ok(),
            fixture.requested(),
            fixture.keys_used()
        ),
        (
            true,
            true,
            vec![MUTUAL.to_owned()],
            vec![json!(["tls.client_certificates", "env:OWN_KEY", MUTUAL])]
        ),
        "{before_the_engine:?} {exported:?}"
    );
}

/// Issue 1648: a client certificate listed for another host is never
/// presented to the collector, so the host that requires one refuses the
/// export and no key is resolved (the negative control of the test above).
/// Covers: `story:4-34`, `setting:tls.client_certificates`
#[test]
fn the_collector_presents_no_certificate_listed_for_another_host() {
    let fixture = Fixture::new();
    let (collector, keys) = collector(&fixture.settings(OTHER_MUTUAL, "env:OWN_KEY"));
    fixture.build_driver(&keys);

    let exported = fixture.export(&collector);

    assert_eq!(
        (
            matches!(exported, Err(ExportFailure(WholeFailure::Network))),
            fixture.requested(),
            fixture.keys_used()
        ),
        (true, Vec::<String>::new(), Vec::<Value>::new()),
        "{exported:?}"
    );
}

/// Issue 3787: `browser.mirror` at a host that requires mutual TLS presents
/// the client certificate `tls.client_certificates` lists for it, so the
/// mirror answers the GET (failing only on the synthetic pin's digest check);
/// the key's reference is resolved when the handshake starts, not when
/// `Fetching` is built, and the Audit log records that use.
/// Covers: `story:4-34`, `setting:tls.client_certificates`, `setting:browser.mirror`
#[test]
fn a_browser_mirror_presents_the_client_certificate_listed_for_its_host() {
    let fixture = Fixture::new();
    let mirror = format!(
        "https://{MUTUAL}:{}",
        fixture.proving_ground.address().port()
    );
    let fetching =
        fixture.fetching(&fixture.settings_with_mirror(MUTUAL, "env:OWN_KEY", Some(&mirror)));
    let before_any_handshake = fixture.keys_used();

    let prepared = fixture.prepare_from_mirror(&fetching);

    assert_eq!(
        (
            matches!(
                prepared,
                Err(CacheError::DownloadFailed { ref details, .. })
                    if details.failure == DownloadFailure::DigestMismatch
            ),
            fixture.requested(),
            before_any_handshake,
            fixture.keys_used()
        ),
        (
            true,
            vec![MUTUAL.to_owned()],
            Vec::new(),
            vec![json!(["tls.client_certificates", "env:OWN_KEY", MUTUAL])]
        ),
        "{prepared:?}"
    );
}

/// Issue 3787: a client certificate listed for another host is never presented
/// to `browser.mirror`, so the host that requires one refuses the handshake,
/// nothing is requested and no key is resolved (the negative control).
/// Covers: `story:4-34`, `setting:tls.client_certificates`, `setting:browser.mirror`
#[test]
fn a_browser_mirror_presents_no_certificate_listed_for_another_host() {
    let fixture = Fixture::new();
    let mirror = format!(
        "https://{MUTUAL}:{}",
        fixture.proving_ground.address().port()
    );
    let fetching =
        fixture.fetching(&fixture.settings_with_mirror(OTHER_MUTUAL, "env:OWN_KEY", Some(&mirror)));

    let prepared = fixture.prepare_from_mirror(&fetching);

    assert_eq!(
        (
            matches!(
                prepared,
                Err(CacheError::DownloadFailed { ref details, .. })
                    if details.failure == DownloadFailure::Network
            ),
            fixture.requested(),
            fixture.keys_used()
        ),
        (true, Vec::<String>::new(), Vec::<Value>::new()),
        "{prepared:?}"
    );
}

/// Issue 3787: `browser.mirror`'s client certificate key is read only through
/// a carried provider (`env:`, `keychain:`, `secretfile:`), never through a
/// configured provider such as `vault:`: the certificate is refused before the
/// handshake and nothing is sent.
/// Covers: `setting:tls.client_certificates`, `setting:browser.mirror`
#[test]
fn a_browser_mirrors_key_is_read_only_through_a_carried_provider() {
    let fixture = Fixture::new();
    let mirror = format!(
        "https://{MUTUAL}:{}",
        fixture.proving_ground.address().port()
    );
    let fetching = fixture.fetching(&fixture.settings_with_mirror(
        MUTUAL,
        "vault:secret/endpoint#key",
        Some(&mirror),
    ));

    let prepared = fixture.prepare_from_mirror(&fetching);

    let Err(
        ref error @ CacheError::ClientCertificate(ClientCertificateFailure::Unusable {
            ref domain,
            ..
        }),
    ) = prepared
    else {
        panic!("expected ClientCertificate(Unusable) refusing non-carried key, got {prepared:?}");
    };
    let call_error = error.to_call_error();
    assert_eq!(
        (
            error.code(),
            call_error.code(),
            call_error
                .details()
                .and_then(|details| details.get("key"))
                .and_then(Value::as_str),
            domain.as_str(),
            fixture.requested(),
            fixture.keys_used()
        ),
        (
            "setting_invalid",
            "setting_invalid",
            Some("tls.client_certificates"),
            MUTUAL,
            Vec::<String>::new(),
            Vec::<Value>::new()
        ),
        "{prepared:?}"
    );
}

/// Issue 3787: a Clean-up rules source at a host that requires mutual TLS
/// presents the client certificate `tls.client_certificates` lists for it, so
/// the request is answered; the key's reference is resolved when the handshake
/// starts, not when `Fetching` is built, and the Audit log records that use.
/// Covers: `story:4-34`, `setting:tls.client_certificates`
#[test]
fn a_clean_up_rules_source_presents_the_client_certificate_listed_for_its_host() {
    let fixture = Fixture::new();
    let fetching = fixture.fetching(&fixture.settings(MUTUAL, "env:OWN_KEY"));
    let before_any_handshake = fixture.keys_used();

    let fetched = fixture.fetch_rules(&fetching);

    assert_eq!(
        (
            fetched.is_ok(),
            fixture.requested(),
            before_any_handshake,
            fixture.keys_used()
        ),
        (
            true,
            vec![MUTUAL.to_owned()],
            Vec::new(),
            vec![json!(["tls.client_certificates", "env:OWN_KEY", MUTUAL])]
        ),
        "{fetched:?}"
    );
}

/// Issue 3787: a client certificate listed for another host is never presented
/// to a Clean-up rules source, so the host that requires one refuses the
/// handshake, nothing is requested and no key is resolved (the negative
/// control).
/// Covers: `story:4-34`, `setting:tls.client_certificates`
#[test]
fn a_clean_up_rules_source_presents_no_certificate_listed_for_another_host() {
    let fixture = Fixture::new();
    let fetching = fixture.fetching(&fixture.settings(OTHER_MUTUAL, "env:OWN_KEY"));

    let fetched = fixture.fetch_rules(&fetching);

    assert_eq!(
        (
            matches!(fetched, Err(SourceFailure::Network { ref host }) if host == MUTUAL),
            fixture.requested(),
            fixture.keys_used()
        ),
        (true, Vec::<String>::new(), Vec::<Value>::new()),
        "{fetched:?}"
    );
}

/// Issue 3787: a Clean-up rules source's client certificate key is read only
/// through a carried provider (`env:`, `keychain:`, `secretfile:`), never
/// through a configured provider such as `vault:`: the certificate is refused
/// before the handshake and nothing is sent.
/// Covers: `setting:tls.client_certificates`
#[test]
fn a_clean_up_rules_sources_key_is_read_only_through_a_carried_provider() {
    let fixture = Fixture::new();
    let fetching = fixture.fetching(&fixture.settings(MUTUAL, "vault:secret/endpoint#key"));

    let fetched = fixture.fetch_rules(&fetching);

    let Err(SourceFailure::ClientCertificate(ClientCertificateFailure::Unusable {
        domain, ..
    })) = &fetched
    else {
        panic!("the rules source's key is refused: {fetched:?}");
    };
    assert_eq!(
        (domain.as_str(), fixture.requested(), fixture.keys_used()),
        (MUTUAL, Vec::<String>::new(), Vec::<Value>::new())
    );
}

/// A `PageReachable` (`Gate::Session`) `filter_lists.extra` fetch never
/// inherits Operator-endpoint `tls.client_certificates`: a `vault:` key listed
/// for the host is not rejected as an unusable Operator-endpoint key and the
/// request reaches the host without resolving any key.
/// Covers: `setting:tls.client_certificates`, `setting:filter_lists.extra`
#[test]
fn a_page_reachable_extra_filter_list_ignores_a_vault_client_certificate() {
    let fixture = Fixture::new();
    let fetching = fixture.fetching(&fixture.settings("catalog.test", "vault:secret/endpoint#key"));

    let fetched = fixture.fetch_page_reachable_extra("catalog.test", &fetching);

    assert_eq!(
        (fetched.is_ok(), fixture.requested(), fixture.keys_used()),
        (true, vec!["catalog.test".to_owned()], Vec::<Value>::new()),
        "{fetched:?}"
    );
}

/// A `PageReachable` (`Gate::Session`) `filter_lists.extra` fetch never
/// presents an Operator-endpoint client certificate even when `tls.client_certificates`
/// lists a carried key for the host: the mutual-TLS host refuses the handshake
/// and no key is resolved or audited.
/// Covers: `setting:tls.client_certificates`, `setting:filter_lists.extra`
#[test]
fn a_page_reachable_extra_filter_list_presents_no_operator_client_certificate() {
    let fixture = Fixture::new();
    let fetching = fixture.fetching(&fixture.settings(MUTUAL, "env:OWN_KEY"));

    let fetched = fixture.fetch_page_reachable_extra(MUTUAL, &fetching);

    assert_eq!(
        (
            matches!(fetched, Err(SourceFailure::Network { ref host }) if host == MUTUAL),
            fixture.requested(),
            fixture.keys_used()
        ),
        (true, Vec::<String>::new(), Vec::<Value>::new()),
        "{fetched:?}"
    );
}
