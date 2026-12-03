//! The Response cache's upkeep through its interface, on real SQLite and
//! body files in the test's folder: stats count one person's entries by
//! partition, a clear deletes what its filters keep, by Run, domain,
//! partition or all of a person's, with the body files no entry holds any
//! more, and leaves every other entry served; a verify lists the entries
//! whose body file is missing or changed. None creates a cache never
//! written, each refuses an index of a newer version, and a planted canary
//! is found nowhere in the cache's files once its entry is cleared.
#![expect(
    clippy::disallowed_methods,
    reason = "the tests read and tamper with the cache's folder, and relabel its index as a newer engine would"
)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use goodfetch_counted_work::CountedWork;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::response_cache::{
    CacheBodyProblem, CacheCleared, CacheDamage, CachePartitionStats, CacheStats, CacheVerified,
};
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::{Canaries, Output, SecretKind, TestEnv};
use rusqlite::Connection;

use super::Clearing;
use crate::response_cache::{
    CacheRequest, Keeper, Lookup, Partition, ResponseCache, ResponseCacheError, ResponseHead,
};
use crate::tasks::{BlockingPolicy, TaskOwner};

fn start() -> SystemTime {
    goodfetch_protocol::point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap()
}

fn folder(env: &TestEnv) -> PathBuf {
    env.home().join("0.1").join("response-cache")
}

fn cache(env: &TestEnv) -> ResponseCache {
    ResponseCache::of(
        folder(env),
        None,
        Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
        CountedWork::default(),
    )
}

fn person(name: &str) -> Partition {
    Partition {
        person: name.to_owned(),
        ..Partition::default()
    }
}

fn ada() -> Partition {
    person("ada")
}

fn get(url: &str) -> CacheRequest {
    CacheRequest::new("GET", &url.parse().unwrap(), &[], Bytes::new())
}

/// A response fresh for an hour.
fn hour() -> ResponseHead {
    ResponseHead {
        status: 200,
        headers: vec![("cache-control".to_owned(), "max-age=3600".to_owned())],
    }
}

fn run(name: &str) -> RunId {
    RunId::parse(name).unwrap()
}

/// `body` stored for `url` in `partition` at the start, by the Run `run_id`.
async fn kept(cache: &ResponseCache, partition: &Partition, url: &str, body: &str, run_id: &str) {
    assert!(
        cache
            .store(
                partition,
                &get(url),
                &hour(),
                Bytes::from(body.to_owned()),
                Some(&run(run_id)),
                start(),
            )
            .await
    );
}

/// Whether `url` is served fresh to `partition` a minute after the start.
async fn served(cache: &ResponseCache, partition: &Partition, url: &str) -> bool {
    matches!(
        cache
            .lookup(partition, &get(url), start() + Duration::from_secs(60))
            .await,
        Lookup::Fresh(_)
    )
}

fn sha256(body: &str) -> String {
    data_encoding::HEXLOWER.encode(&<sha2::Sha256 as sha2::Digest>::digest(body.as_bytes()))
}

fn body_files(env: &TestEnv) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder(env).join("bodies"))
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn cleared(entries: u64, bodies: u64, bytes: u64) -> CacheCleared {
    CacheCleared {
        entries,
        bodies,
        bytes,
    }
}

/// Stats count one person's entries, by partition the largest first, the
/// bodies they hold once each, and no other person's; a cache never
/// written counts nothing and is not created.
#[tokio::test]
async fn stats_count_one_persons_entries_by_partition() {
    let env = TestEnv::new();
    let cache = cache(&env);
    assert_eq!(cache.stats("ada").await.unwrap(), CacheStats::default());
    assert!(!folder(&env).exists());
    let in_france = Partition {
        country: "FR".to_owned(),
        ..ada()
    };
    kept(&cache, &ada(), "https://cache.test/a", "shared", "first").await;
    kept(&cache, &ada(), "https://cache.test/b", "shared", "first").await;
    kept(
        &cache,
        &in_france,
        "https://cache.test/c",
        "french",
        "first",
    )
    .await;
    kept(
        &cache,
        &person("grace"),
        "https://cache.test/d",
        "hers",
        "first",
    )
    .await;

    let stats = cache.stats("ada").await.unwrap();

    let partition = |country: &str, entries| CachePartitionStats {
        partition: "public".to_owned(),
        country: country.to_owned(),
        language: String::new(),
        device: String::new(),
        entries,
    };
    assert_eq!(
        (
            stats.entries,
            stats.bodies,
            stats.body_bytes,
            stats.partitions
        ),
        (3, 2, 12, vec![partition("", 2), partition("FR", 1)])
    );
    assert!(stats.held_bytes >= 16, "{}", stats.held_bytes);
}

/// A Run's clear deletes the entries it fetched for every person and the
/// body files only they held; another Run's entries stay served, with the
/// body they share.
#[tokio::test]
async fn a_runs_clear_deletes_its_entries_and_no_other_runs() {
    let env = TestEnv::new();
    let cache = cache(&env);
    kept(
        &cache,
        &ada(),
        "https://cache.test/a",
        "first only",
        "first",
    )
    .await;
    kept(
        &cache,
        &person("grace"),
        "https://cache.test/b",
        "shared",
        "first",
    )
    .await;
    kept(&cache, &ada(), "https://cache.test/c", "shared", "second").await;

    let answer = cache.clear(Clearing::of_run(&run("first"))).await.unwrap();

    assert_eq!(answer, cleared(2, 1, 10));
    assert_eq!(body_files(&env), [sha256("shared")]);
    assert!(!served(&cache, &ada(), "https://cache.test/a").await);
    assert!(!served(&cache, &person("grace"), "https://cache.test/b").await);
    assert!(served(&cache, &ada(), "https://cache.test/c").await);
}

/// A domain's clear deletes the entries of the host and its subdomains,
/// and none of another host, even one ending in the same letters.
#[tokio::test]
async fn a_domains_clear_deletes_its_host_and_subdomains_only() {
    let env = TestEnv::new();
    let cache = cache(&env);
    let urls = [
        "https://cache.test/a",
        "https://www.cache.test/b",
        "https://notcache.test/c",
        "https://other.test/d",
    ];
    for url in urls {
        kept(&cache, &ada(), url, url, "first").await;
    }

    let answer = cache
        .clear(Clearing {
            person: Some("ada".to_owned()),
            domain: Some("cache.test".to_owned()),
            ..Clearing::default()
        })
        .await
        .unwrap();

    assert_eq!((answer.entries, answer.bodies), (2, 2));
    let mut left = Vec::new();
    for url in urls {
        left.push(served(&cache, &ada(), url).await);
    }
    assert_eq!(left, [false, false, true, true]);
}

/// A partition's clear deletes the entries of that partition only: the
/// same person's other partitions and another person's same partition
/// stay served.
#[tokio::test]
async fn a_partitions_clear_leaves_the_other_partitions_served() {
    let env = TestEnv::new();
    let cache = cache(&env);
    let in_france = Partition {
        country: "FR".to_owned(),
        ..ada()
    };
    let grace_in_france = Partition {
        person: "grace".to_owned(),
        ..in_france.clone()
    };
    for partition in [&ada(), &in_france, &grace_in_france] {
        kept(
            &cache,
            partition,
            "https://cache.test/page",
            "page",
            "first",
        )
        .await;
    }

    let answer = cache
        .clear(Clearing {
            person: Some("ada".to_owned()),
            partition: Some("public".to_owned()),
            country: Some("FR".to_owned()),
            ..Clearing::default()
        })
        .await
        .unwrap();

    assert_eq!(answer, cleared(1, 0, 0));
    let mut left = Vec::new();
    for partition in [&ada(), &in_france, &grace_in_france] {
        left.push(served(&cache, partition, "https://cache.test/page").await);
    }
    assert_eq!(left, [true, false, true]);
}

/// A response that sets a cookie, fetched by a Session with no Saved
/// identity, is kept for the life of that Session: served to it until it
/// ends, gone once it has, while another Session's and the public
/// partition's entries stay served.
/// Covers: story:6-39
#[tokio::test]
async fn a_sessions_end_forgets_what_it_kept_and_nothing_else() {
    let env = TestEnv::new();
    let cache = cache(&env);
    let in_session = |session: &str| Partition {
        keeper: Some(Keeper::Session {
            run_id: run("first"),
            session_id: SessionId(session.to_owned()),
        }),
        ..ada()
    };
    let logged_in = ResponseHead {
        status: 200,
        headers: vec![
            ("cache-control".to_owned(), "max-age=3600".to_owned()),
            ("set-cookie".to_owned(), "sid=1".to_owned()),
        ],
    };
    for session in ["s1", "s2"] {
        assert!(
            cache
                .store(
                    &in_session(session),
                    &get("https://cache.test/login"),
                    &logged_in,
                    Bytes::from(session),
                    Some(&run("first")),
                    start(),
                )
                .await
        );
    }
    kept(
        &cache,
        &in_session("s1"),
        "https://cache.test/page",
        "public",
        "first",
    )
    .await;
    let before = served(&cache, &in_session("s1"), "https://cache.test/login").await;

    cache
        .forget_session(&run("first"), &SessionId("s1".to_owned()))
        .await
        .unwrap();

    let after = [
        served(&cache, &in_session("s1"), "https://cache.test/login").await,
        served(&cache, &in_session("s2"), "https://cache.test/login").await,
        served(&cache, &in_session("s1"), "https://cache.test/page").await,
    ];
    assert!(before);
    assert_eq!(after, [false, true, true]);
    assert_eq!(body_files(&env), sorted([sha256("public"), sha256("s2")]));
}

fn sorted<const N: usize>(mut names: [String; N]) -> [String; N] {
    names.sort();
    names
}

/// A clear with no filter but the person deletes everything of that
/// person's, and no other person's; one of a cache never written is not
/// created.
#[tokio::test]
async fn clearing_everything_deletes_one_persons_entries() {
    let env = TestEnv::new();
    let cache = cache(&env);
    let everything = || Clearing {
        person: Some("ada".to_owned()),
        ..Clearing::default()
    };
    assert_eq!(cache.clear(everything()).await.unwrap(), cleared(0, 0, 0));
    assert!(!folder(&env).exists());
    kept(&cache, &ada(), "https://cache.test/a", "one", "first").await;
    kept(&cache, &ada(), "https://other.test/b", "two", "second").await;
    kept(
        &cache,
        &person("grace"),
        "https://cache.test/a",
        "hers",
        "third",
    )
    .await;

    let answer = cache.clear(everything()).await.unwrap();

    assert_eq!(answer, cleared(2, 2, 6));
    assert_eq!(body_files(&env), [sha256("hers")]);
    assert_eq!(cache.stats("ada").await.unwrap().entries, 0);
    assert!(served(&cache, &person("grace"), "https://cache.test/a").await);
}

/// A verify lists the entries whose body file was changed or is missing,
/// and no intact one; it changes nothing, and one of a cache never written
/// does not create it.
#[tokio::test]
async fn a_verify_reports_a_tampered_body_and_a_missing_one() {
    let env = TestEnv::new();
    let cache = cache(&env);
    assert_eq!(
        cache.verify("ada").await.unwrap(),
        CacheVerified {
            entries: 0,
            bodies: 0,
            damaged: Vec::new(),
        }
    );
    assert!(!folder(&env).exists());
    kept(
        &cache,
        &ada(),
        "https://cache.test/intact",
        "intact",
        "first",
    )
    .await;
    kept(
        &cache,
        &ada(),
        "https://cache.test/tampered",
        "tampered",
        "first",
    )
    .await;
    kept(
        &cache,
        &ada(),
        "https://cache.test/missing",
        "missing",
        "first",
    )
    .await;
    let bodies = folder(&env).join("bodies");
    std::fs::write(bodies.join(sha256("tampered")), "tamperex").unwrap();
    std::fs::remove_file(bodies.join(sha256("missing"))).unwrap();

    let verified = cache.verify("ada").await.unwrap();

    let damage = |path: &str, problem| CacheDamage {
        partition: "public".to_owned(),
        method: "GET".to_owned(),
        url: format!("https://cache.test/{path}"),
        run_id: Some(run("first")),
        body_sha256: sha256(path),
        problem,
    };
    assert_eq!(
        verified,
        CacheVerified {
            entries: 3,
            bodies: 2,
            damaged: vec![
                damage("missing", CacheBodyProblem::Missing),
                damage("tampered", CacheBodyProblem::Changed),
            ],
        }
    );
    assert_eq!(
        std::fs::read_to_string(bodies.join(sha256("tampered"))).unwrap(),
        "tamperex"
    );
}

/// Stats, a clear and a verify each refuse an index of a newer version,
/// and the clear deletes nothing.
/// Covers: story:6-49, format:response-cache
#[tokio::test]
async fn each_refuses_an_index_of_a_newer_version() {
    let env = TestEnv::new();
    kept(&cache(&env), &ada(), "https://cache.test/a", "one", "first").await;
    Connection::open(folder(&env).join("index.sqlite"))
        .unwrap()
        .execute("UPDATE format SET version = ?1", ["0.2"])
        .unwrap();
    let newer = cache(&env);
    let refused = |error| matches!(error, ResponseCacheError::Format { .. });

    assert!(refused(newer.stats("ada").await.unwrap_err()));
    assert!(refused(
        newer
            .clear(Clearing::of_run(&run("first")))
            .await
            .unwrap_err()
    ));
    assert!(refused(newer.verify("ada").await.unwrap_err()));
    assert_eq!(body_files(&env), [sha256("one")]);
}

/// The canaries an entry's URL and body carried are found nowhere in the
/// cache's files once its Run's entries are cleared (spec #379): neither
/// the index, its write-ahead log nor a body file keeps them, while
/// another Run's entry keeps its own.
#[tokio::test]
async fn a_cleared_runs_canaries_stay_nowhere_in_the_cache() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let in_url = canaries.plant(SecretKind::EndpointToken).value().to_owned();
    let in_body = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let kept_body = canaries.plant(SecretKind::SessionCookie).value().to_owned();
    let query: String = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("token", &in_url)
        .finish();
    let cache = cache(&env);
    let discarded = format!("https://cache.test/page?{query}");
    kept(
        &cache,
        &ada(),
        &discarded,
        &format!("<p>{in_body}</p>"),
        "first",
    )
    .await;
    kept(
        &cache,
        &ada(),
        "https://cache.test/kept",
        &kept_body,
        "second",
    )
    .await;
    assert!(served(&cache, &ada(), &discarded).await);

    cache.clear(Clearing::of_run(&run("first"))).await.unwrap();

    let found: Vec<&str> = canaries
        .search(&[Output::Path(&folder(&env))])
        .unwrap()
        .into_iter()
        .map(|hit| hit.kind.name())
        .collect();
    assert!(
        found
            .iter()
            .all(|kind| *kind == SecretKind::SessionCookie.name())
            && !found.is_empty(),
        "{found:?}"
    );
}

/// `erase_matching` streams body files in chunks outside the writer lock and
/// detects needles spanning a 64 KiB chunk boundary, deleting matching entries
/// and their unheld bodies while keeping unrelated entries intact.
#[tokio::test]
async fn erase_matching_streams_bodies_across_chunk_boundaries() {
    let env = TestEnv::new();
    let cache = cache(&env);
    let needle = "boundary-canary-4120@example.test";
    // Place the needle so it straddles the 64 KiB chunk boundary.
    let mut big_body = "x".repeat(super::CHUNK - 10);
    big_body.push_str(needle);
    big_body.push_str(&"y".repeat(1024));

    kept(
        &cache,
        &ada(),
        "https://cache.test/big",
        &big_body,
        "erase-stream",
    )
    .await;
    kept(
        &cache,
        &ada(),
        "https://cache.test/other",
        "unrelated body content",
        "erase-stream",
    )
    .await;

    let removed = cache
        .erase_matching(&run("erase-stream"), &[needle.to_owned()])
        .await
        .unwrap();

    assert_eq!(removed, 1);
    assert!(!served(&cache, &ada(), "https://cache.test/big").await);
    assert!(served(&cache, &ada(), "https://cache.test/other").await);
    assert_eq!(body_files(&env), [sha256("unrelated body content")]);
}

/// `erase_matching` guards URL-host matching with label-safe domain boundaries
/// so a domain needle like `scope.test` erases `scope.test`, `sub.scope.test`,
/// and cross-host body/query mentions without matching `not-scope.test`;
/// dotted personal values (`jane.doe`) and bare numeric IDs (`2130706433`)
/// erase their matching entries without touching `127.0.0.1`.
#[tokio::test]
async fn erase_matching_guards_url_host_boundaries_and_erases_dotted_values_and_mentions() {
    let env = TestEnv::new();
    let cache = cache(&env);

    for (url, body) in [
        ("https://scope.test/a", "domain body"),
        ("https://sub.scope.test/b", "subdomain body"),
        ("https://not-scope.test/page", "unrelated sister host"),
        ("https://other.test/body-ref", "mentions scope.test in body"),
        ("https://other.test/q?ref=scope.test", "query ref body"),
        ("https://other.test/users/jane.doe", "dotted path body"),
        ("https://other.test/profile", "hello jane.doe"),
        ("https://127.0.0.1/local", "loopback body"),
        ("https://other.test/id/2130706433", "numeric id body"),
    ] {
        kept(&cache, &ada(), url, body, "erase-guard").await;
    }

    let removed_domain = cache
        .erase_matching(&run("erase-guard"), &["scope.test".to_owned()])
        .await
        .unwrap();
    assert_eq!(removed_domain, 4);
    assert!(!served(&cache, &ada(), "https://scope.test/a").await);
    assert!(!served(&cache, &ada(), "https://sub.scope.test/b").await);
    assert!(!served(&cache, &ada(), "https://other.test/body-ref").await);
    assert!(!served(&cache, &ada(), "https://other.test/q?ref=scope.test").await);
    assert!(served(&cache, &ada(), "https://not-scope.test/page").await);

    let removed_dotted = cache
        .erase_matching(&run("erase-guard"), &["jane.doe".to_owned()])
        .await
        .unwrap();
    assert_eq!(removed_dotted, 2);
    assert!(!served(&cache, &ada(), "https://other.test/users/jane.doe").await);
    assert!(!served(&cache, &ada(), "https://other.test/profile").await);

    let removed_numeric = cache
        .erase_matching(&run("erase-guard"), &["2130706433".to_owned()])
        .await
        .unwrap();
    assert_eq!(removed_numeric, 1);
    assert!(!served(&cache, &ada(), "https://other.test/id/2130706433").await);
    assert!(served(&cache, &ada(), "https://127.0.0.1/local").await);
    assert!(served(&cache, &ada(), "https://not-scope.test/page").await);
}

/// Persisted `"host"` request headers (which `freshness::variant` always
/// stores alongside `Vary`-named headers) use label-safe host matching during
/// `erase_matching`, so erasing `"scope.test"` never erases same-Run entries
/// whose stored `host` header is `"not-scope.test"` or `"not-scope.test:8443"`,
/// while non-`host` headers mentioning `"scope.test"` are still erased.
#[tokio::test]
async fn erase_matching_respects_label_boundaries_in_persisted_host_request_headers() {
    let env = TestEnv::new();
    let cache = cache(&env);

    let store_with_headers = |url: &str, req_headers: Vec<(String, String)>, vary: Option<&str>| {
        let request = CacheRequest::new("GET", &url.parse().unwrap(), &req_headers, Bytes::new());
        let mut resp_headers = vec![("cache-control".to_owned(), "max-age=3600".to_owned())];
        if let Some(vary_header) = vary {
            resp_headers.push(("vary".to_owned(), vary_header.to_owned()));
        }
        let head = ResponseHead {
            status: 200,
            headers: resp_headers,
        };
        (request, head)
    };

    let (req_domain, head_domain) = store_with_headers(
        "https://scope.test/a",
        vec![("host".to_owned(), "scope.test".to_owned())],
        None,
    );
    let (req_sub_port, head_sub_port) = store_with_headers(
        "https://sub.scope.test:8443/b",
        vec![("host".to_owned(), "sub.scope.test:8443".to_owned())],
        None,
    );
    let (req_not_scope, head_not_scope) = store_with_headers(
        "https://not-scope.test/page",
        vec![("host".to_owned(), "not-scope.test".to_owned())],
        None,
    );
    let (req_not_scope_port, head_not_scope_port) = store_with_headers(
        "https://not-scope.test:8443/page",
        vec![("host".to_owned(), "not-scope.test:8443".to_owned())],
        None,
    );
    let (req_vary_mention, head_vary_mention) = store_with_headers(
        "https://other.test/ref",
        vec![
            ("host".to_owned(), "other.test".to_owned()),
            ("x-origin-hint".to_owned(), "from scope.test".to_owned()),
        ],
        Some("x-origin-hint"),
    );

    for (request, head, body) in [
        (&req_domain, &head_domain, "domain body"),
        (&req_sub_port, &head_sub_port, "subdomain port body"),
        (&req_not_scope, &head_not_scope, "suffix host body"),
        (
            &req_not_scope_port,
            &head_not_scope_port,
            "suffix host port body",
        ),
        (&req_vary_mention, &head_vary_mention, "vary mention body"),
    ] {
        assert!(
            cache
                .store(
                    &ada(),
                    request,
                    head,
                    Bytes::from(body),
                    Some(&run("erase-host-hdr")),
                    start(),
                )
                .await
        );
    }

    let removed = cache
        .erase_matching(&run("erase-host-hdr"), &["scope.test".to_owned()])
        .await
        .unwrap();
    assert_eq!(removed, 3);

    let after = start() + Duration::from_secs(60);
    assert!(matches!(
        cache.lookup(&ada(), &req_domain, after).await,
        Lookup::Miss
    ));
    assert!(matches!(
        cache.lookup(&ada(), &req_sub_port, after).await,
        Lookup::Miss
    ));
    assert!(matches!(
        cache.lookup(&ada(), &req_vary_mention, after).await,
        Lookup::Miss
    ));
    assert!(matches!(
        cache.lookup(&ada(), &req_not_scope, after).await,
        Lookup::Fresh(_)
    ));
    assert!(matches!(
        cache.lookup(&ada(), &req_not_scope_port, after).await,
        Lookup::Fresh(_)
    ));
}

/// Non-host needles (full URLs, `host/path`, `path?query`, `host:port`, and
/// 2-/3-part dotted numeric shorthands like `127.1`, `1.2`, `10.1.2`) match
/// URLs via substring without failing cross-component matches or coercing to
/// WHATWG IPv4 addresses.
#[tokio::test]
async fn erase_matching_supports_full_urls_cross_component_needles_and_rejects_numeric_ipv4_shorthands()
 {
    let env = TestEnv::new();
    let cache = cache(&env);

    for (url, body) in [
        ("https://shop.test/users/ada", "full url body"),
        ("https://shop.test/orders/42", "host path body"),
        ("https://shop.test/search?token=1", "path query body"),
        ("https://shop.test:8443/admin", "host port body"),
        ("https://127.0.0.1/local", "loopback body"),
        ("https://1.0.0.2/ip", "two-part ipv4 target"),
        ("https://10.1.0.2/ip", "three-part ipv4 target"),
        ("https://other.test/v/127.1", "version 127.1 body"),
    ] {
        kept(&cache, &ada(), url, body, "erase-nonhost").await;
    }

    let removed = cache
        .erase_matching(
            &run("erase-nonhost"),
            &[
                "https://shop.test/users/ada".to_owned(),
                "shop.test/orders/42".to_owned(),
                "/search?token=1".to_owned(),
                "shop.test:8443".to_owned(),
                "127.1".to_owned(),
                "1.2".to_owned(),
                "10.1.2".to_owned(),
            ],
        )
        .await
        .unwrap();
    assert_eq!(removed, 5);
    assert!(!served(&cache, &ada(), "https://shop.test/users/ada").await);
    assert!(!served(&cache, &ada(), "https://shop.test/orders/42").await);
    assert!(!served(&cache, &ada(), "https://shop.test/search?token=1").await);
    assert!(!served(&cache, &ada(), "https://shop.test:8443/admin").await);
    assert!(!served(&cache, &ada(), "https://other.test/v/127.1").await);
    assert!(served(&cache, &ada(), "https://127.0.0.1/local").await);
    assert!(served(&cache, &ada(), "https://1.0.0.2/ip").await);
    assert!(served(&cache, &ada(), "https://10.1.0.2/ip").await);
}

/// Normal cache eviction during `store` runs with `secure_delete = OFF`,
/// leaving unzeroed freelist/overflow page bytes of the deleted row in
/// `index.sqlite`. Even when a subsequent `forget_run` or `erase_matching`
/// deletes zero live rows, it still runs `VACUUM` under `secure_delete = ON`
/// and truncates the WAL so no residual canary bytes survive on disk.
#[tokio::test]
async fn zero_row_forget_run_and_erase_matching_vacuum_prior_evicted_canaries() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let forget_canary = canaries.plant(SecretKind::EndpointToken).value().to_owned();
    let erase_canary = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let cache = cache(&env);
    let ceiling_step = Duration::from_hours(31 * 24);
    let past_ceiling = start() + ceiling_step;
    let later = past_ceiling + ceiling_step;
    // Pad the header past one SQLite page (4 KiB) so the evicted row puts an
    // overflow page onto the SQLite freelist with unzeroed canary bytes.
    let padding = "p".repeat(5 * 1024);
    let header_with = |canary: &str| ResponseHead {
        status: 200,
        headers: vec![
            ("cache-control".to_owned(), "max-age=3600".to_owned()),
            ("x-canary".to_owned(), format!("{padding}{canary}")),
        ],
    };

    // 1) Evict `run-evicted`'s entry via `max_age_ceiling` so 0 live rows
    //    remain for it, then verify `forget_run` still vacuums residual bytes.
    assert!(
        cache
            .store(
                &ada(),
                &get("https://cache.test/evicted-forget"),
                &header_with(&forget_canary),
                Bytes::from("evicted-1"),
                Some(&run("run-evicted")),
                start(),
            )
            .await
    );
    assert!(
        cache
            .store(
                &ada(),
                &get("https://cache.test/keeper-1"),
                &hour(),
                Bytes::from("keeper-1"),
                Some(&run("run-keeper")),
                past_ceiling,
            )
            .await
    );
    assert!(
        canaries
            .search(&[Output::Path(&folder(&env))])
            .unwrap()
            .iter()
            .any(|hit| hit.kind == SecretKind::EndpointToken)
    );

    cache.forget_run(&run("run-evicted")).await.unwrap();

    assert!(
        canaries
            .search(&[Output::Path(&folder(&env))])
            .unwrap()
            .iter()
            .all(|hit| hit.kind != SecretKind::EndpointToken)
    );

    // 2) Repeat for `erase_matching`: evict an entry carrying `erase_canary`
    //    so 0 live rows match the needle, then verify `erase_matching` vacuums.
    assert!(
        cache
            .store(
                &ada(),
                &get("https://cache.test/evicted-erase"),
                &header_with(&erase_canary),
                Bytes::from("evicted-2"),
                Some(&run("run-erase")),
                past_ceiling,
            )
            .await
    );
    assert!(
        cache
            .store(
                &ada(),
                &get("https://cache.test/keeper-2"),
                &hour(),
                Bytes::from("keeper-2"),
                Some(&run("run-keeper")),
                later,
            )
            .await
    );
    assert!(
        canaries
            .search(&[Output::Path(&folder(&env))])
            .unwrap()
            .iter()
            .any(|hit| hit.kind == SecretKind::TypedPassword)
    );

    let removed = cache
        .erase_matching(&run("run-erase"), &[erase_canary])
        .await
        .unwrap();
    assert_eq!(removed, 0);
    assert!(
        canaries
            .search(&[Output::Path(&folder(&env))])
            .unwrap()
            .iter()
            .all(|hit| hit.kind != SecretKind::TypedPassword)
    );
}
