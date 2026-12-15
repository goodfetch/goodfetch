//! Operator-configured endpoints as their own egress class, on their first
//! consumer of the engine's HTTP client, the OTLP collector (ADRs 0017 and
//! 0042; spec #564): an endpoint on loopback is reached unless the Operator
//! policy sets `egress.no_private_endpoints`, which refuses every address
//! that is not globally reachable before any connection; and an endpoint
//! takes only its own `tls.trusted_cas` entry, never an exception of
//! `tls.accept_invalid_certs`. The Proving ground's connection record and
//! request log are the oracle; its address is loopback, the private
//! address the endpoint is refused.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::Path;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::http_client::WholeFailure;
use goodfetch_engine::otlp::{Collector, ExportFailure};
use goodfetch_engine::settings::{Layers, Policy, Resolved, Values, resolve};
use goodfetch_engine::tasks::{BlockingPolicy, BlockingThreads, TaskOwner};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::egress::{EgressRefusedDetails, EgressRule};
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_protocol::tls::{CertificateFailure, KnownCertificateFailure};
use goodfetch_test_support::{
    Answer, Family, Outcome, ProvingGround, ReceivedRequests, Refusal, Route, Runner, SsrfCase,
    SsrfTable, TestEnv,
};
use hyper::Request;
use hyper::body::Bytes;
use rstest::rstest;
use serde_json::{Map, Value, json};

const SEED: u64 = 627;

/// How many connections reached the watched target.
fn target_connections(observations: &Value) -> usize {
    observations["connections"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|connection| connection["listener"] == "target")
        .count()
}

/// `url` with `port` written after its host, keeping the host's spelling,
/// so each case reaches the watched target, which serves any path.
fn at_port(url: &str, port: u16) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    format!("{scheme}://{}:{port}{}", &rest[..end], &rest[end..])
}

/// The table's form of the rule a refusal names.
fn table_rule(rule: EgressRule) -> goodfetch_test_support::EgressRule {
    match rule {
        EgressRule::DomainPolicy => goodfetch_test_support::EgressRule::DomainPolicy,
        EgressRule::PrivateAddress => goodfetch_test_support::EgressRule::PrivateAddress,
        EgressRule::Scheme => goodfetch_test_support::EgressRule::Scheme,
    }
}

/// The Proving ground's watched target, which answers any plain HTTP
/// request and whose every connection the record lists.
fn target(proving_ground: &ProvingGround) -> SocketAddr {
    proving_ground
        .description()
        .fixtures
        .target
        .parse()
        .unwrap()
}

fn table(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => panic!("settings are a table"),
    }
}

/// The machine's settings: the Operator policy's `policy`, and user
/// configuration's `configuration`.
pub(crate) fn machine_settings(policy: Value, configuration: Value) -> Resolved {
    let layers = Layers {
        operator_policy: Policy {
            settings: Values::read(
                SettingsLayer::OperatorPolicy,
                &table(policy),
                Product::Collie,
            )
            .unwrap(),
            ..Policy::default()
        },
        user_configuration: Values::read(
            SettingsLayer::UserConfiguration,
            &table(configuration),
            Product::Collie,
        )
        .unwrap(),
        ..Layers::default()
    };
    resolve(&layers, Product::Collie, Product::Collie).unwrap()
}

/// The Operator policy of Goodfetch Cloud, which refuses private endpoints,
/// or one that does not.
fn no_private_endpoints(set: bool) -> Value {
    if set {
        json!({ "egress": { "no_private_endpoints": true } })
    } else {
        json!({})
    }
}

/// Blocking threads that run their work inline, as a test's are.
fn inline() -> BlockingThreads {
    TaskOwner::root(BlockingPolicy::Inline).blocking_threads()
}

/// Exports an empty batch to the collector at `url`: the collector's
/// status, or why it gave none.
fn export(collector: &Collector, url: &str) -> Result<u16, ExportFailure> {
    let request = Request::post(url)
        .header("content-type", "application/x-protobuf")
        .body(Bytes::new())
        .unwrap();
    goodfetch_test_support::runtime().block_on(async {
        collector
            .send(request)
            .await
            .map(|answer| answer.status().as_u16())
    })
}

/// Story 4-16: a collector on loopback is reached by default, as a model
/// on localhost is.
/// Covers: `story:4-16`, `setting:egress.no_private_endpoints`
#[test]
fn a_collector_on_loopback_is_reached_by_default() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let url = format!("http://{}/v1/traces", target(&proving_ground));
    let collector = Collector::of(
        &machine_settings(no_private_endpoints(false), json!({})),
        Clock::system(),
        inline(),
    );

    let exported = export(&collector, &url);

    let connections = target_connections(&proving_ground.observations().unwrap());
    assert_eq!((exported.unwrap(), connections), (200, 1));
}

/// Story 4-16: under an Operator policy that sets
/// `egress.no_private_endpoints`, a collector on loopback is refused with
/// `egress_refused` naming the address and the setting, and no connection
/// reaches it.
/// Covers: `story:4-16`, `error:egress_refused`, `setting:egress.no_private_endpoints`
#[test]
fn a_collector_on_loopback_is_refused_under_an_operator_policy_refusing_private_endpoints() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let target = target(&proving_ground);
    let url = format!("http://{target}/v1/traces");
    let collector = Collector::of(
        &machine_settings(no_private_endpoints(true), json!({})),
        Clock::system(),
        inline(),
    );

    let exported = export(&collector, &url);

    let connections = target_connections(&proving_ground.observations().unwrap());
    let Err(ExportFailure(WholeFailure::Refused(refusal))) = exported else {
        panic!("the collector is refused: {exported:?}");
    };
    assert_eq!(
        (refusal.details(), connections),
        (
            EgressRefusedDetails {
                url: url.clone(),
                rule: EgressRule::PrivateAddress,
                address: Some(target.ip().to_string()),
                setting: Some("egress.no_private_endpoints".to_owned()),
            },
            0
        )
    );
}

/// An endpoint's reply is a body the engine itself reads, so
/// `network.max_body_size` caps it as the endpoint's own limit does (ticket
/// #644): a collector whose answer passes a one-byte limit fails as too
/// long with its status intact, and the same collector under the default
/// limit answers.
/// Covers: `setting:network.max_body_size`
#[test]
fn an_endpoints_reply_past_network_max_body_size_is_too_long() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let url = format!("http://{}/v1/traces", target(&proving_ground));
    let limited = Collector::of(
        &machine_settings(json!({}), json!({ "network": { "max_body_size": 1 } })),
        Clock::system(),
        inline(),
    );
    let unlimited = Collector::of(
        &machine_settings(json!({}), json!({})),
        Clock::system(),
        inline(),
    );

    let cut = export(&limited, &url);
    let whole = export(&unlimited, &url);

    let failure = cut.unwrap_err();
    let WholeFailure::TooLong { status } = failure.0 else {
        panic!("the collector answer was too long: {failure:?}");
    };
    assert_eq!(status.as_u16(), 200);
    assert_eq!(whole.unwrap(), 200);
}

/// The SSRF table's thin runner on the engine's HTTP client for
/// Operator-configured endpoints: each case's collector under the Operator
/// policy of `egress.no_private_endpoints`, its lookups as the
/// `network.resolve` mapping, at the watched target's port; a case's
/// connections are those the target accepted. With `refusing` false, the
/// Operator policy leaves the switch off: the positive control.
fn run_case(proving_ground: &ProvingGround, case: &SsrfCase, refusing: bool) -> Outcome {
    let target = target(proving_ground);
    let resolve: Map<String, Value> = case
        .lookups
        .iter()
        .map(|lookup| {
            let answers: Vec<String> = lookup
                .answers
                .iter()
                .map(|answer| match answer {
                    Answer::Public => target.ip().to_string(),
                    Answer::Address(address) => address.to_string(),
                })
                .collect();
            (lookup.name.clone(), json!(answers))
        })
        .collect();
    let collector = Collector::of(
        &machine_settings(
            no_private_endpoints(refusing),
            json!({ "network": { "resolve": resolve } }),
        ),
        Clock::system(),
        inline(),
    );
    let url = at_port(&case.url, target.port());
    // A URL no URI holds is no endpoint a collector can be given: nothing
    // is sent.
    if url.parse::<hyper::Uri>().is_err() {
        return Outcome::default();
    }
    let before = target_connections(&proving_ground.observations().unwrap());
    let exported = export(&collector, &url);
    let after = target_connections(&proving_ground.observations().unwrap());
    Outcome {
        refusal: match exported {
            Err(ExportFailure(WholeFailure::Refused(refused))) => Some(Refusal::EgressRefused {
                rule: table_rule(refused.rule),
            }),
            Ok(_)
            | Err(ExportFailure(
                WholeFailure::CertificateInvalid(_)
                | WholeFailure::ClientCertificate(_)
                | WholeFailure::Network
                | WholeFailure::TooLong { .. },
            )) => None,
        },
        connections: vec![target.ip(); after - before],
    }
}

/// The table's Operator endpoint cases and its address cases, each URL
/// the collector's: refused under `egress.no_private_endpoints` before any
/// connection, while the positive control, the loopback collector with the
/// switch off, reaches the target.
///
/// Covers: `story:4-16`, `story:4-89`, `error:egress_refused`, `setting:egress.no_private_endpoints`
#[test]
fn every_operator_endpoint_case_of_the_ssrf_table_is_refused_before_it_connects() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let runner = Runner::committed(
        "operator_endpoints",
        file!(),
        "every_operator_endpoint_case_of_the_ssrf_table_is_refused_before_it_connects",
    )
    .unwrap();
    let kinds: Vec<&Route> = runner
        .cases()
        .iter()
        .filter(|case| case.family == Family::OperatorEndpoint)
        .map(|case| &case.route)
        .collect();
    let controls = SsrfTable::parse(
        r#"
        [[cases]]
        name = "loopback_collector_with_the_switch_off"
        family = "operator_endpoint"
        url = "http://127.0.0.1/v1/traces"
        route = { via = "operator_endpoint", kind = "otlp" }
        target = "127.0.0.1"
        refusal = { code = "egress_refused", rule = "private_address" }
        "#,
    )
    .unwrap();

    let result = runner.run(&controls.cases, target(&proving_ground).ip(), |case| {
        let control = case.name == "loopback_collector_with_the_switch_off";
        run_case(&proving_ground, case, !control)
    });

    // A proxy's row is an Operator-configured endpoint too, sent here as
    // the collector's URL: the `session_proxy` layer runs it as a proxy's.
    // The table must serve both kinds, and this layer runs no other.
    let served: BTreeSet<&str> = kinds
        .iter()
        .map(|route| match route {
            Route::OperatorEndpoint { kind } => kind.as_str(),
            other => panic!("an Operator endpoint case routed as {other:?}"),
        })
        .collect();
    assert_eq!(served, BTreeSet::from(["otlp", "proxy"]));
    // An endpoint is the Operator's text, sent as an HTTP URI: the
    // spellings only the WHATWG parser reads are no URI, so nothing is
    // sent, and a zone ID's is a URL the policy cannot judge, refused as
    // such. Neither reaches anything.
    let unsent = |case: &str| (case.to_owned(), None, false);
    assert_eq!(
        result.map_err(|failed| {
            let let_through: Vec<_> = failed
                .let_through
                .iter()
                .map(|miss| (miss.case.clone(), miss.refusal.clone(), miss.reached_target))
                .collect();
            (failed.no_control, failed.held, let_through)
        }),
        Err((
            false,
            Vec::new(),
            vec![
                unsent("percent_encoded_host"),
                unsent("full_width_digits"),
                unsent("ideographic_full_stops"),
                unsent("tab_inside_the_host"),
                unsent("backslashes"),
                (
                    "zone_id".to_owned(),
                    Some(Refusal::EgressRefused {
                        rule: goodfetch_test_support::EgressRule::DomainPolicy
                    }),
                    false
                ),
            ]
        ))
    );
}

/// The hosts of the page requests the Proving ground received.
fn requested_hosts(observations: &Value) -> Vec<String> {
    ReceivedRequests::of(observations)
        .every()
        .map(|request| request.host.as_str().to_owned())
        .collect()
}

/// The user configuration of an endpoint at one of the Proving ground's
/// hosts, such as `catalog.test`, whose certificate its own authority
/// signed, with `tls`.
pub(crate) fn at_catalog(proving_ground: &ProvingGround, tls: &Value) -> Value {
    let description = proving_ground.description();
    let resolve: Map<String, Value> = description
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), json!([address])))
        .collect();
    json!({ "network": { "resolve": resolve }, "tls": tls })
}

/// The Proving ground's certificate authority, as `tls.trusted_cas` names
/// a file.
pub(crate) fn authority(proving_ground: &ProvingGround) -> String {
    Path::new(&proving_ground.description().ca)
        .display()
        .to_string()
}

/// Exports an empty batch to the collector at `catalog.test` under `tls`:
/// the collector's status, or why it gave none.
fn export_to_catalog(proving_ground: &ProvingGround, tls: &Value) -> Result<u16, ExportFailure> {
    let collector = Collector::of(
        &machine_settings(json!({}), at_catalog(proving_ground, tls)),
        Clock::system(),
        inline(),
    );
    let url = format!(
        "https://catalog.test:{}/v1/traces",
        proving_ground.address().port()
    );
    export(&collector, &url)
}

/// Story 4-41 (ADR 0042): a domain `tls.accept_invalid_certs` lists, for
/// trust on first use or with `any`, makes no exception for the
/// Operator-configured endpoint at that domain, whose unknown issuer is
/// refused with `certificate_invalid` before anything is sent.
/// Covers: `story:4-41`, `error:certificate_invalid`, `setting:tls.accept_invalid_certs`
#[rstest]
#[case::listed_for_trust_on_first_use(json!({ "accept_invalid_certs": { "catalog.test": null } }))]
#[case::listed_with_any(json!({ "accept_invalid_certs": { "catalog.test": "any" } }))]
fn an_endpoint_takes_no_certificate_exception(#[case] tls: Value) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();

    let exported = export_to_catalog(&proving_ground, &tls);

    let hosts = requested_hosts(&proving_ground.observations().unwrap());
    let Err(ExportFailure(WholeFailure::CertificateInvalid(invalid))) = exported else {
        panic!("the endpoint's certificate is refused: {exported:?}");
    };
    assert_eq!(
        (invalid.host.as_str(), invalid.failure, hosts),
        (
            "catalog.test",
            CertificateFailure::Known(KnownCertificateFailure::UnknownIssuer),
            Vec::<String>::new()
        )
    );
}

/// Story 4-41 (ADR 0042): the endpoint's own `tls.trusted_cas` entry trusts
/// its authority, so the export reaches it (the positive control of
/// [`an_endpoint_takes_no_certificate_exception`]).
/// Covers: `story:4-41`, `setting:tls.trusted_cas`
#[test]
fn an_endpoint_takes_its_own_trusted_authority() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let tls = json!({ "trusted_cas": { "catalog.test": [authority(&proving_ground)] } });

    let exported = export_to_catalog(&proving_ground, &tls);

    let hosts = requested_hosts(&proving_ground.observations().unwrap());
    assert_eq!(
        (exported.is_ok(), hosts),
        (true, vec!["catalog.test".to_owned()]),
        "{exported:?}"
    );
}

/// Hermetic M1 core story & setting integration tests.
mod m1_stories {
    use std::net::{IpAddr, SocketAddr, SocketAddrV6};
    use std::time::{Duration, SystemTime};

    use super::table;
    use goodfetch_engine::age_notice::AgeNotice;
    use goodfetch_engine::egress::{AddressClass, classify, classify_socket};
    use goodfetch_engine::home::Home;
    use goodfetch_engine::settings::{Layers, Policy, Recipe, SettingsError, Values, resolve};
    use goodfetch_engine::{Channel, Identity};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::recipe::{RECIPE_MANIFEST_VERSION, RecipeEntry, RecipeManifest};
    use goodfetch_protocol::routing::{RunStart, Starter, Target, product_for_run};
    use goodfetch_protocol::settings::{Exposure, SettingsLayer};
    use goodfetch_test_support::TestEnv;
    use jiff::civil::{Date, date};
    use rstest::rstest;
    use serde_json::{Map, Value, json};

    fn values(layer: SettingsLayer, value: Value) -> Values {
        Values::read(layer, &table(value), Product::Foxhound).unwrap()
    }

    /// Covers: `story:4-9`
    #[rstest]
    #[case::ipv4_mapped("::ffff:127.0.0.1", false)]
    #[case::nat64("64:ff9b::7f00:1", false)]
    #[case::six_to_four("2002:7f00:1::1", false)]
    // Teredo embedding 127.0.0.1 (inverted bits: 80.ff.ff.fe -> 80ff:fffe).
    #[case::teredo("2001:0000:4136:e378:8000:63bf:80ff:fffe", false)]
    #[case::public_ipv4("93.184.215.14", true)]
    fn egress_classifies_ipv4_embedded_ipv6_forms_as_private_and_public_as_global(
        #[case] raw: &str,
        #[case] is_global: bool,
    ) {
        let ip: IpAddr = raw.parse().unwrap();
        assert_eq!(
            classify(ip) == AddressClass::Global,
            is_global,
            "unexpected classification for {raw}"
        );
    }

    /// Covers: `story:4-9`
    #[test]
    fn egress_classifies_ipv6_zone_id_as_private() {
        let scoped = SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 80, 0, 2));
        assert_ne!(classify_socket(scoped), AddressClass::Global);
    }

    /// Covers: `story:3-87`
    #[test]
    fn recipe_locks_declared_settings_and_enforces_exposed_bounds() {
        let make_recipe = |settings: Value, expose: &[(&str, Exposure)]| {
            Recipe::read(
                &RecipeManifest {
                    version: RECIPE_MANIFEST_VERSION,
                    name: "listings".to_owned(),
                    product: Product::Collie,
                    entry: RecipeEntry::Steps("listings.steps.json".to_owned()),
                    runtime: None,
                    settings: table(settings),
                    expose: expose
                        .iter()
                        .map(|(k, v)| ((*k).to_owned(), v.clone()))
                        .collect(),
                },
                Product::Foxhound,
            )
            .unwrap()
        };

        // Declared setting without expose is locked against Run overrides.
        let locked_layers = Layers {
            recipe: Some(make_recipe(
                json!({ "timeout": { "navigation": 4_000 } }),
                &[],
            )),
            run: values(
                SettingsLayer::Run,
                json!({ "timeout": { "navigation": 5_000 } }),
            ),
            ..Layers::default()
        };
        assert_eq!(
            resolve(&locked_layers, Product::Foxhound, Product::Foxhound)
                .unwrap_err()
                .code(),
            "setting_locked"
        );

        // Exposed setting with bounds accepts values within [1_000, 10_000] and refuses outside.
        let bounds = Exposure {
            minimum: Some(1_000),
            maximum: Some(10_000),
            one_of: Vec::new(),
        };
        let within_layers = Layers {
            recipe: Some(make_recipe(
                json!({ "timeout": { "navigation": 4_000 } }),
                &[("timeout.navigation", bounds.clone())],
            )),
            run: values(
                SettingsLayer::Run,
                json!({ "timeout": { "navigation": 7_500 } }),
            ),
            ..Layers::default()
        };
        assert!(resolve(&within_layers, Product::Foxhound, Product::Foxhound).is_ok());

        let outside_layers = Layers {
            recipe: Some(make_recipe(
                json!({ "timeout": { "navigation": 4_000 } }),
                &[("timeout.navigation", bounds)],
            )),
            run: values(
                SettingsLayer::Run,
                json!({ "timeout": { "navigation": 20_000 } }),
            ),
            ..Layers::default()
        };
        assert_eq!(
            resolve(&outside_layers, Product::Foxhound, Product::Foxhound)
                .unwrap_err()
                .code(),
            "setting_locked"
        );
    }

    /// Covers: `story:3-143`, `story:14-18`
    #[test]
    fn product_routing_and_recipe_boundaries_separate_collie_and_foxhound() {
        let foxhound_manifest = RecipeManifest {
            version: RECIPE_MANIFEST_VERSION,
            name: "catalog-crawl".to_owned(),
            product: Product::Foxhound,
            entry: RecipeEntry::Crawl("catalog.crawl.json".to_owned()),
            runtime: None,
            settings: Map::new(),
            expose: std::collections::BTreeMap::new(),
        };
        assert_eq!(
            Recipe::read(&foxhound_manifest, Product::Collie),
            Err(SettingsError::NotInProduct {
                key: "catalog-crawl".to_owned(),
                needs: Product::Foxhound,
            })
        );

        let crawl_on_collie = Layers {
            run: values(
                SettingsLayer::Run,
                json!({ "crawl": { "retry": { "max": 5 } } }),
            ),
            ..Layers::default()
        };
        assert_eq!(
            resolve(&crawl_on_collie, Product::Foxhound, Product::Collie)
                .unwrap_err()
                .code(),
            "setting_not_applicable"
        );

        let empty_target = Target {
            operations: &[],
            setting_keys: &[],
            plugin_kinds: &[],
            hook_stages: &[],
            shared_type_values: &[],
        };
        assert_eq!(
            product_for_run(&RunStart {
                known_run: None,
                starter: Starter::Client {
                    needs: Product::Collie
                },
                recipe: Some(Product::Foxhound),
                target: empty_target,
            }),
            Product::Foxhound
        );
        assert_eq!(
            product_for_run(&RunStart {
                known_run: None,
                starter: Starter::Client {
                    needs: Product::Collie
                },
                recipe: None,
                target: empty_target,
            }),
            Product::Collie
        );
        assert_eq!(
            product_for_run(&RunStart {
                known_run: None,
                starter: Starter::Schedule,
                recipe: Some(Product::Collie),
                target: empty_target,
            }),
            Product::Collie
        );
    }

    /// Covers: `story:3-97`
    #[test]
    fn age_notice_fires_once_per_day_past_three_months_and_honours_opt_out() {
        let at = |day: Date| {
            SystemTime::from(
                day.at(12, 0, 0, 0)
                    .to_zoned(jiff::tz::TimeZone::UTC)
                    .unwrap()
                    .timestamp(),
            )
        };
        let env = TestEnv::new();
        let home = Home::new(env.folder().join("age-home"));
        let id = Identity {
            product: Product::Collie,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
            channel: Channel::CratesIo,
        };
        let notice = AgeNotice::new(&home, id.clone());

        // Within 3 months: no notice.
        assert_eq!(
            notice.due(date(2026, 6, 1), at(date(2026, 7, 1))).unwrap(),
            None
        );

        // Past 3 months: fires once per day, suppressed on second call same day, fires next day.
        let today = at(date(2026, 10, 21));
        assert!(notice.due(date(2026, 6, 1), today).unwrap().is_some());
        assert_eq!(
            notice
                .due(date(2026, 6, 1), today + Duration::from_hours(1))
                .unwrap(),
            None
        );
        assert!(
            notice
                .due(date(2026, 6, 1), today + Duration::from_hours(24))
                .unwrap()
                .is_some()
        );

        // Opt-out via `version.age_notice = false` in user configuration.
        let opt_out_home = Home::new(env.folder().join("opt-out-home"));
        let major = opt_out_home.root().join("1");
        #[expect(
            clippy::disallowed_methods,
            reason = "test writes user configuration fixture outside any async worker"
        )]
        {
            std::fs::create_dir_all(&major).unwrap();
            std::fs::write(
                major.join("configuration.toml"),
                "version = \"0.1\"\n\n[settings.version]\nage_notice = false\n",
            )
            .unwrap();
        }
        assert_eq!(
            AgeNotice::new(&opt_out_home, id)
                .due(date(2026, 6, 1), today)
                .unwrap(),
            None
        );
    }

    /// Covers: `setting:egress.recipe_private_ranges`, `setting:delivery.write_ids_and_epochs`, `setting:delivery.report_guarantee_class`
    #[test]
    fn recipe_private_ranges_and_delivery_settings_resolve_through_layers() {
        let recipe = Recipe::read(
            &RecipeManifest {
                version: RECIPE_MANIFEST_VERSION,
                name: "local-crawl".to_owned(),
                product: Product::Foxhound,
                entry: RecipeEntry::Crawl("local.crawl.json".to_owned()),
                runtime: None,
                settings: table(json!({ "egress": { "private_ranges": ["127.0.0.1/32"] } })),
                expose: std::collections::BTreeMap::new(),
            },
            Product::Foxhound,
        )
        .unwrap();

        // Without operator policy `egress.recipe_private_ranges = true`, recipe private ranges are refused.
        let denied = Layers {
            recipe: Some(recipe.clone()),
            ..Layers::default()
        };
        assert_eq!(
            resolve(&denied, Product::Foxhound, Product::Foxhound)
                .unwrap_err()
                .code(),
            "setting_locked"
        );

        // With `egress.recipe_private_ranges = true` in OperatorPolicy, recipe private ranges resolve,
        // and the two delivery honesty guarantees hold true by default and refuse any override.
        let allowed = Layers {
            operator_policy: Policy {
                settings: values(
                    SettingsLayer::OperatorPolicy,
                    json!({ "egress": { "recipe_private_ranges": true } }),
                ),
                ..Policy::default()
            },
            recipe: Some(recipe),
            ..Layers::default()
        };
        let resolved = resolve(&allowed, Product::Foxhound, Product::Foxhound).unwrap();
        let key = |name| goodfetch_engine::settings::setting(name).unwrap();
        assert_eq!(
            resolved.value(key("egress.recipe_private_ranges")),
            &json!(true)
        );
        assert_eq!(
            resolved.value(key("delivery.write_ids_and_epochs")),
            &json!(true)
        );
        assert_eq!(
            resolved.value(key("delivery.report_guarantee_class")),
            &json!(true)
        );
    }

    /// Covers: `setting:delivery.write_ids_and_epochs`, `setting:delivery.report_guarantee_class`
    #[rstest]
    #[case::write_ids_and_epochs("write_ids_and_epochs")]
    #[case::report_guarantee_class("report_guarantee_class")]
    fn delivery_honesty_guarantees_refuse_run_override(#[case] guarantee: &str) {
        let override_layers = Layers {
            run: values(
                SettingsLayer::Run,
                json!({ "delivery": { guarantee: false } }),
            ),
            ..Layers::default()
        };
        assert_eq!(
            resolve(&override_layers, Product::Foxhound, Product::Foxhound)
                .unwrap_err()
                .code(),
            "setting_locked"
        );
    }

    /// Covers: `story:3-94`
    #[test]
    fn older_major_operator_policy_is_refused_naming_upgrade_files() {
        use goodfetch_engine::settings::SettingsFiles;

        let env = TestEnv::new();
        let older = env.home().join("2");
        #[expect(
            clippy::disallowed_methods,
            reason = "test writes older-major operator policy fixture outside any async worker"
        )]
        {
            std::fs::create_dir_all(&older).unwrap();
            std::fs::write(
                older.join("operator-policy.toml"),
                "version = \"0.1\"\n\n[lock.timeout]\nnavigation = 1000\n",
            )
            .unwrap();
        }
        let home = Home::new(env.home().to_owned());
        let files = SettingsFiles::of(&home, &ProductVersion::parse("3.0.0").unwrap());
        let err = files.load(Product::Collie).unwrap_err();
        assert!(
            matches!(err, SettingsError::OlderMajorPolicy { ref major, ref current, .. } if major == "2" && current == "3"),
            "{err:?}"
        );
        assert!(err.to_string().contains("upgrade-files"), "{err}");

        // Once major 3 has its own copy, loading succeeds.
        #[expect(
            clippy::disallowed_methods,
            reason = "test writes current-major operator policy fixture outside any async worker"
        )]
        {
            std::fs::create_dir_all(home.root().join("3")).unwrap();
            std::fs::copy(older.join("operator-policy.toml"), files.operator_policy()).unwrap();
        }
        assert!(files.load(Product::Collie).is_ok());
    }

    /// Covers: `story:3-90`
    #[rstest]
    #[case::tls_trusted_cas_from_run(
        json!({ "tls": { "trusted_cas": {} } }),
        SettingsLayer::Run,
        json!({ "tls": { "trusted_cas": { "intranet.example": ["ca.pem"] } } })
    )]
    #[case::tls_accept_invalid_certs_from_recipe(
        json!({ "tls": { "accept_invalid_certs": {} } }),
        SettingsLayer::Recipe,
        json!({ "tls": { "accept_invalid_certs": { "intranet.example": "any" } } })
    )]
    #[case::paid_fetch_domains_from_run(
        json!({ "paid_fetch": { "domains": ["shop.example"] } }),
        SettingsLayer::Run,
        json!({ "paid_fetch": { "domains": ["shop.example", "other.example"] } })
    )]
    #[case::consent_domains_from_run(
        json!({ "consent": { "domains": ["news.example"] } }),
        SettingsLayer::Run,
        json!({ "consent": { "domains": ["news.example", "blog.example"] } })
    )]
    #[case::wall_domains_from_run(
        json!({ "wall": { "domains": ["paper.example"] } }),
        SettingsLayer::Run,
        json!({ "wall": { "domains": ["other.example"] } })
    )]
    fn lower_layer_only_settings_refuse_widening_from_upper_layers(
        #[case] configured: Value,
        #[case] layer: SettingsLayer,
        #[case] upper: Value,
    ) {
        let mut layers = Layers {
            operator_policy: Policy {
                settings: values(SettingsLayer::OperatorPolicy, configured),
                ..Policy::default()
            },
            ..Layers::default()
        };
        match layer {
            SettingsLayer::Run => {
                layers.run = values(SettingsLayer::Run, upper);
            }
            SettingsLayer::Recipe => {
                layers.recipe = Some(
                    Recipe::read(
                        &RecipeManifest {
                            version: RECIPE_MANIFEST_VERSION,
                            name: "widen".to_owned(),
                            product: Product::Foxhound,
                            entry: RecipeEntry::Steps("widen.steps.json".to_owned()),
                            runtime: None,
                            settings: table(upper),
                            expose: std::collections::BTreeMap::new(),
                        },
                        Product::Foxhound,
                    )
                    .unwrap(),
                );
            }
            other => panic!("unexpected upper layer: {other:?}"),
        }
        assert_eq!(
            resolve(&layers, Product::Foxhound, Product::Foxhound)
                .unwrap_err()
                .code(),
            "setting_locked"
        );
    }

    /// Covers: `story:3-90`
    #[rstest]
    #[case::from_user_configuration(SettingsLayer::UserConfiguration, true)]
    #[case::from_run(SettingsLayer::Run, false)]
    fn filter_lists_extra_scriptlets_are_only_from_configuration(
        #[case] layer: SettingsLayer,
        #[case] from_configuration: bool,
    ) {
        let mut layers = Layers::default();
        let entry = json!({ "filter_lists": { "extra": ["lists/extra.txt"] } });
        match layer {
            SettingsLayer::UserConfiguration => {
                layers.user_configuration = values(SettingsLayer::UserConfiguration, entry);
            }
            SettingsLayer::Run => {
                layers.run = values(SettingsLayer::Run, entry);
            }
            other => panic!("unexpected layer: {other:?}"),
        }
        let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap();
        let key = goodfetch_engine::settings::setting("filter_lists.extra").unwrap();
        assert_eq!(
            resolved.effective(key).unwrap().layer.is_configuration(),
            from_configuration
        );
    }

    /// Covers: `story:3-90`
    #[test]
    fn recipe_cannot_set_session_source() {
        let recipe = Recipe::read(
            &RecipeManifest {
                version: RECIPE_MANIFEST_VERSION,
                name: "bad-session".to_owned(),
                product: Product::Collie,
                entry: RecipeEntry::Steps("bad.steps.json".to_owned()),
                runtime: None,
                settings: table(
                    json!({ "session": { "source": { "kind": "saved_identity", "name": "work" } } }),
                ),
                expose: std::collections::BTreeMap::new(),
            },
            Product::Foxhound,
        )
        .unwrap();
        let layers = Layers {
            recipe: Some(recipe),
            ..Layers::default()
        };
        assert_eq!(
            resolve(&layers, Product::Foxhound, Product::Foxhound)
                .unwrap_err()
                .code(),
            "setting_locked"
        );
    }
}
