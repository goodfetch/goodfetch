//! The Response cache through its interface, on real SQLite and body files
//! in the test's folder: a fresh entry is served with no request from one
//! lookup and one body file, a miss opens none, a stale one is revalidated
//! and a 304 serves its stored body, partitions and variants are kept
//! apart, and an index of a version this engine cannot read is neither
//! read nor written while the engine runs on without it, the generated
//! refusal cases and the `head/` set included. Its bounds too: past
//! `cache.max_size` the least recently used entries leave with their body
//! files, past `cache.max_age_ceiling` an entry is served in no mode, and
//! at a `low` or `critical` storage level nothing new is stored.
#![expect(
    clippy::disallowed_methods,
    reason = "the tests read the corpus files and the cache's folder, and relabel its index as a newer engine would"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::formats::Compatibility;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::response_cache::CacheMode;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::storage::StorageLevel;
use goodfetch_test_support::TestEnv;
use rusqlite::Connection;

use super::{
    Bounds, CacheRequest, Caching, Hit, Keeper, Lookup, Partition, ResponseCache, ResponseHead,
    ResponseSource,
};
use crate::clock::Clock;
use crate::governor::{Filesystem, Governor, StorageSample};
use crate::sqlite_store::{Access, File};
use crate::tasks::{BlockingPolicy, TaskOwner};

/// ADR 0059's test `Clock` start.
fn start() -> SystemTime {
    goodfetch_protocol::point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap()
}

fn at(seconds: u64) -> SystemTime {
    start() + Duration::from_secs(seconds)
}

fn pairs(headers: &[(&str, &str)]) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn folder(env: &TestEnv) -> PathBuf {
    env.home().join("0.1").join("response-cache")
}

fn cache_with(env: &TestEnv, vfs: Option<String>, work: &CountedWork) -> ResponseCache {
    ResponseCache::of(
        folder(env),
        vfs,
        Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
        work.clone(),
    )
}

fn cache(env: &TestEnv) -> ResponseCache {
    cache_with(env, None, &CountedWork::default())
}

fn ada() -> Partition {
    Partition {
        person: "ada".to_owned(),
        ..Partition::default()
    }
}

fn get(path: &str, headers: &[(&str, &str)]) -> CacheRequest {
    request("GET", path, headers, "")
}

fn request(method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> CacheRequest {
    CacheRequest::new(
        method,
        &format!("https://cache.test{path}").parse().unwrap(),
        &pairs(headers),
        Bytes::from(body.to_owned()),
    )
}

/// A response fresh for a minute, with an `ETag` to revalidate.
fn minute() -> ResponseHead {
    ResponseHead {
        status: 200,
        headers: pairs(&[
            ("content-type", "text/html"),
            ("cache-control", "max-age=60"),
            ("etag", "\"v1\""),
        ]),
    }
}

fn body() -> Bytes {
    Bytes::from_static(b"<p>cached</p>")
}

/// `minute()` stored for `request` at the start, by the Run `first`.
async fn stored(cache: &ResponseCache, request: &CacheRequest) {
    assert!(
        cache
            .store(
                &ada(),
                request,
                &minute(),
                body(),
                Some(&RunId::parse("first").unwrap()),
                start()
            )
            .await
    );
}

fn hit(lookup: Lookup) -> Hit {
    match lookup {
        Lookup::Fresh(hit) => hit,
        other => panic!("not fresh: {other:?}"),
    }
}

fn body_files(env: &TestEnv) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder(env).join(super::BODIES))
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn open_index(env: &TestEnv, access: Access) -> Connection {
    File::new(&folder(env).join(super::INDEX), None)
        .connect(access)
        .unwrap()
}

fn rows(env: &TestEnv) -> Vec<(String, String)> {
    let connection = open_index(env, Access::ReadOnly);
    let mut statement = connection
        .prepare("SELECT url, response_headers FROM entries ORDER BY url")
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// A fresh entry is served with no request: its stored head with an `Age`
/// of its own, its body and the Run that fetched it, from one lookup of
/// the index and one body file opened.
/// Covers: `story:6-37`, `setting:cache.mode`
#[tokio::test]
async fn a_fresh_entry_is_served_from_one_lookup_and_one_body_file() {
    let env = TestEnv::new();
    let work = CountedWork::default();
    let cache = cache_with(&env, None, &work);
    let request = get("/page", &[("accept", "text/html")]);
    stored(&cache, &request).await;

    let served = hit(cache.lookup(&ada(), &request, at(30)).await);

    assert_eq!(
        served,
        Hit {
            head: ResponseHead {
                status: 200,
                headers: pairs(&[
                    ("content-type", "text/html"),
                    ("cache-control", "max-age=60"),
                    ("etag", "\"v1\""),
                    ("age", "30"),
                ]),
            },
            body: body(),
            fetched_at: start(),
            run_id: Some(RunId::parse("first").unwrap()),
        }
    );
    assert_eq!(
        (work.read(Row::CacheLookups), work.read(Row::CacheFileOpens)),
        (1, 1)
    );
}

/// Under `replay`, a form POST's answer is served as stored, no `Age`
/// added, from one lookup and one body file, to the form with its fields
/// in another order and each name's values in theirs; a form whose
/// repeated values come in another order, or another variant of what the
/// answer's `Vary` names, misses with no body file opened.
/// Covers: `story:6-36`, `setting:cache.mode`
#[tokio::test]
async fn a_replayed_form_post_is_served_as_stored_for_its_fields_and_variant() {
    let env = TestEnv::new();
    let work = CountedWork::default();
    let cache = cache_with(&env, None, &work);
    let form = |body: &str, language: &str| {
        request(
            "POST",
            "/api/filter",
            &[
                ("content-type", "application/x-www-form-urlencoded"),
                ("accept-language", language),
            ],
            body,
        )
    };
    let answer = ResponseHead {
        status: 201,
        headers: pairs(&[("content-type", "text/html"), ("vary", "Accept-Language")]),
    };
    assert!(
        cache
            .store_replayed(
                &ada(),
                &form("tag=a&q=shoes&tag=b", "en"),
                &answer,
                body(),
                None,
                start()
            )
            .await
    );

    let reordered = cache
        .replayed(&ada(), &form("q=shoes&tag=a&tag=b", "en"), at(1))
        .await;
    let counted = (work.read(Row::CacheLookups), work.read(Row::CacheFileOpens));
    let values_swapped = cache
        .replayed(&ada(), &form("q=shoes&tag=b&tag=a", "en"), at(1))
        .await;
    let french = cache
        .replayed(&ada(), &form("q=shoes&tag=a&tag=b", "fr"), at(1))
        .await;

    assert_eq!(
        reordered,
        Some(Hit {
            head: answer,
            body: body(),
            fetched_at: start(),
            run_id: None,
        })
    );
    assert_eq!(counted, (1, 1));
    assert_eq!((values_swapped, french), (None, None));
    assert_eq!(
        (work.read(Row::CacheLookups), work.read(Row::CacheFileOpens)),
        (3, 1)
    );
}

/// A miss opens no body file: a URL the cache holds nothing for costs one
/// lookup and nothing more, and a cache never written is not even looked
/// up, nor created.
/// Covers: `story:6-37`
#[tokio::test]
async fn a_miss_opens_no_body_file() {
    let env = TestEnv::new();
    let work = CountedWork::default();
    let cache = cache_with(&env, None, &work);

    let before = cache.lookup(&ada(), &get("/page", &[]), start()).await;
    let created = folder(&env).exists();
    stored(&cache, &get("/other", &[])).await;
    let missed = cache.lookup(&ada(), &get("/page", &[]), at(1)).await;

    assert_eq!((before, created), (Lookup::Miss, false));
    assert_eq!(missed, Lookup::Miss);
    assert_eq!(
        (work.read(Row::CacheLookups), work.read(Row::CacheFileOpens)),
        (1, 0)
    );
}

/// A stale entry is revalidated with its validators; a 304 serves its
/// stored body with the headers the 304 updates, which keep it fresh from
/// then on, and a 304 for another `ETag` serves nothing.
/// Covers: `story:6-37`
#[tokio::test]
async fn a_304_answering_a_stale_entry_serves_its_stored_body() {
    let env = TestEnv::new();
    let cache = cache(&env);
    let request = get("/page", &[]);
    stored(&cache, &request).await;

    let Lookup::Stale(stale) = cache.lookup(&ada(), &request, at(120)).await else {
        panic!("not stale");
    };
    let conditions = stale.conditions.clone();
    let other = cache
        .revalidated(
            stale.clone(),
            &request,
            &ResponseHead {
                status: 304,
                headers: pairs(&[("etag", "\"v2\"")]),
            },
            at(121),
        )
        .await;
    let revalidated = cache
        .revalidated(
            stale,
            &request,
            &ResponseHead {
                status: 304,
                headers: pairs(&[("etag", "\"v1\""), ("cache-control", "max-age=600")]),
            },
            at(121),
        )
        .await
        .unwrap();
    let later = hit(cache.lookup(&ada(), &request, at(300)).await);

    assert_eq!(conditions, pairs(&[("if-none-match", "\"v1\"")]));
    assert_eq!(other, None);
    assert_eq!(revalidated.body, body());
    assert_eq!(
        revalidated.head.headers,
        pairs(&[
            ("content-type", "text/html"),
            ("cache-control", "max-age=600"),
            ("etag", "\"v1\""),
            ("age", "0"),
        ])
    );
    assert_eq!(
        (later.body, later.head.headers.last().cloned()),
        (body(), Some(("age".to_owned(), "179".to_owned())))
    );
}

/// An entry answers its own partition only: another person, exit country,
/// language or device class misses, and so does a request with a cookie,
/// which the public partition never answers.
/// Covers: `story:6-38`
#[tokio::test]
async fn an_entry_answers_its_own_partition_only() {
    let env = TestEnv::new();
    let cache = cache(&env);
    let request = get("/page", &[]);
    stored(&cache, &request).await;
    let others = [
        Partition {
            person: "grace".to_owned(),
            ..ada()
        },
        Partition {
            country: "FR".to_owned(),
            ..ada()
        },
        Partition {
            language: "fr-FR".to_owned(),
            ..ada()
        },
        Partition {
            device: "mobile".to_owned(),
            ..ada()
        },
    ];

    for other in others {
        assert_eq!(
            cache.lookup(&other, &request, at(1)).await,
            Lookup::Miss,
            "{other:?}"
        );
    }
    assert_eq!(
        cache
            .lookup(&ada(), &get("/page", &[("cookie", "session=1")]), at(1))
            .await,
        Lookup::Miss
    );
}

/// A response that varies on `Cookie`, stored for a request with none, is
/// keyed on its absence: a request with a cookie never gets it, and one
/// without does.
/// Covers: `story:6-38`
#[tokio::test]
async fn a_response_varying_on_cookie_is_keyed_on_it() {
    let env = TestEnv::new();
    let cache = cache(&env);
    let request = get("/page", &[]);
    let varying = ResponseHead {
        status: 200,
        headers: pairs(&[("cache-control", "max-age=60"), ("vary", "Cookie")]),
    };
    assert!(
        cache
            .store(&ada(), &request, &varying, body(), None, start())
            .await
    );

    assert_eq!(
        cache
            .lookup(&ada(), &get("/page", &[("cookie", "a=1")]), at(1))
            .await,
        Lookup::Miss
    );
    assert_eq!(
        hit(cache.lookup(&ada(), &request, at(1)).await).body,
        body()
    );
}

/// Ada's partition, kept by `keeper`.
fn kept_by(keeper: Keeper) -> Partition {
    Partition {
        keeper: Some(keeper),
        ..ada()
    }
}

/// Ada's partition in the Session `session` of the Run `run`, which has
/// no Saved identity.
fn in_session(run: &str, session: &str) -> Partition {
    kept_by(Keeper::Session {
        run_id: RunId::parse(run).unwrap(),
        session_id: SessionId(session.to_owned()),
    })
}

/// Ada's partition under the Saved identity `name`.
fn as_identity(name: &str) -> Partition {
    kept_by(Keeper::SavedIdentity(name.to_owned()))
}

/// What a lookup of `request` a second after the start serves to
/// `partition`: the body of a fresh hit, or none.
async fn served_to(
    cache: &ResponseCache,
    partition: &Partition,
    request: &CacheRequest,
) -> Option<Bytes> {
    match cache.lookup(partition, request, at(1)).await {
        Lookup::Fresh(hit) => Some(hit.body),
        _ => None,
    }
}

/// A logged-in page, fetched with a cookie, is kept in its Session's own
/// partition, or its Saved identity's, and served to that keeper alone:
/// never to another Session, another Run's, an anonymous one or another
/// identity. A page that carries nothing of a person's, fetched by the
/// same Session, is public and served to all of them.
/// Covers: `story:6-39`
#[tokio::test]
async fn a_logged_in_page_is_served_to_its_own_keeper_only() {
    let env = TestEnv::new();
    let cache = cache(&env);
    let account = get("/account", &[("cookie", "sid=1")]);
    let public = get("/page", &[]);
    for (partition, request, body) in [
        (in_session("r1", "s1"), &account, "session"),
        (as_identity("work"), &account, "identity"),
        (in_session("r1", "s1"), &public, "public"),
    ] {
        assert!(
            cache
                .store(
                    &partition,
                    request,
                    &minute(),
                    Bytes::from(body),
                    None,
                    start()
                )
                .await
        );
    }
    let askers = [
        in_session("r1", "s1"),
        in_session("r1", "s2"),
        in_session("r2", "s1"),
        ada(),
        as_identity("work"),
        as_identity("home"),
    ];

    let mut answers = Vec::new();
    for asker in &askers {
        answers.push((
            served_to(&cache, asker, &account).await,
            served_to(&cache, asker, &public).await,
        ));
    }

    let page = |body: &'static str| Some(Bytes::from(body));
    assert_eq!(
        answers,
        [
            (page("session"), page("public")),
            (None, page("public")),
            (None, page("public")),
            (None, page("public")),
            (page("identity"), page("public")),
            (None, page("public")),
        ]
    );
    let connection = open_index(&env, Access::ReadOnly);
    let partitions: Vec<String> = connection
        .prepare("SELECT partition FROM entries ORDER BY partition")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(partitions, ["public", "session:r1:s1", "work"]);
}

/// One body shared by two entries is stored once, under its SHA-256; an
/// entry whose body file is gone misses.
#[tokio::test]
async fn a_body_is_stored_once_under_its_sha256() {
    let env = TestEnv::new();
    let work = CountedWork::default();
    let cache = cache_with(&env, None, &work);
    stored(&cache, &get("/a", &[])).await;
    stored(&cache, &get("/b", &[])).await;

    let files = body_files(&env);
    std::fs::remove_file(folder(&env).join(super::BODIES).join(&files[0])).unwrap();
    let sha256 = data_encoding::HEXLOWER.encode(&<sha2::Sha256 as sha2::Digest>::digest(body()));

    assert_eq!(files, [sha256]);
    // The bodies' folder made, and the one body file written.
    assert_eq!(work.read(Row::CacheBodyWrites), 2);
    assert_eq!(
        cache.lookup(&ada(), &get("/a", &[]), at(1)).await,
        Lookup::Miss
    );
}

const MIB: usize = 1024 * 1024;

/// A body of one MiB of `byte`.
fn mebibyte(byte: u8) -> Bytes {
    Bytes::from(vec![byte; MIB])
}

/// `env`'s cache under `max_size` bytes and `max_age_ceiling`.
fn bounded(env: &TestEnv, max_size: u64, max_age_ceiling: Duration) -> ResponseCache {
    cache(env).bounded(Bounds {
        max_size,
        max_age_ceiling,
    })
}

/// `body` stored under `replay` for `path` at `now`.
async fn replay_stored(cache: &ResponseCache, path: &str, body: Bytes, now: SystemTime) -> bool {
    cache
        .store_replayed(&ada(), &get(path, &[]), &minute(), body, None, now)
        .await
}

/// The byte that the body `replay` serves for `path` at `now`, one made by
/// [`mebibyte`], repeats; none when none is served.
async fn replayed_body(cache: &ResponseCache, path: &str, now: SystemTime) -> Option<u8> {
    let body = cache.replayed(&ada(), &get(path, &[]), now).await?.body;
    assert!(body.len() == MIB && body.iter().all(|byte| *byte == body[0]));
    Some(body[0])
}

fn sha256(body: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(&<sha2::Sha256 as sha2::Digest>::digest(body))
}

fn sorted(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names
}

/// Past `cache.max_size`, the least recently used entries leave, a hit
/// counting as a use, and their body files with them: of three MiB under
/// a cap of two and a half, the one stored second and never served again
/// leaves.
/// Covers: `story:6-42`, `setting:cache.max_size`
#[tokio::test]
async fn past_the_size_cap_the_least_recently_used_entry_leaves_with_its_body_file() {
    let env = TestEnv::new();
    let cache = bounded(&env, (5 * MIB / 2) as u64, Duration::from_secs(3600));
    assert!(replay_stored(&cache, "/a", mebibyte(b'a'), start()).await);
    assert!(replay_stored(&cache, "/b", mebibyte(b'b'), at(1)).await);
    assert_eq!(replayed_body(&cache, "/a", at(2)).await, Some(b'a'));

    assert!(replay_stored(&cache, "/c", mebibyte(b'c'), at(3)).await);

    assert_eq!(
        (
            replayed_body(&cache, "/a", at(4)).await,
            replayed_body(&cache, "/b", at(4)).await,
            replayed_body(&cache, "/c", at(4)).await,
        ),
        (Some(b'a'), None, Some(b'c'))
    );
    assert_eq!(
        body_files(&env),
        sorted(vec![sha256(&mebibyte(b'a')), sha256(&mebibyte(b'c'))])
    );
}

/// A body two entries share counts once toward the cap, and its file
/// leaves only with the last entry holding it.
/// Covers: `story:6-42`, `setting:cache.max_size`
#[tokio::test]
async fn a_shared_body_leaves_with_the_last_entry_holding_it() {
    let env = TestEnv::new();
    let cache = bounded(&env, (5 * MIB / 2) as u64, Duration::from_secs(3600));
    assert!(replay_stored(&cache, "/a", mebibyte(b'x'), start()).await);
    assert!(replay_stored(&cache, "/b", mebibyte(b'x'), at(1)).await);
    assert!(replay_stored(&cache, "/c", mebibyte(b'c'), at(2)).await);
    let shared = body_files(&env);

    assert!(replay_stored(&cache, "/d", mebibyte(b'd'), at(3)).await);

    assert_eq!(shared.len(), 2);
    assert_eq!(
        (
            replayed_body(&cache, "/a", at(4)).await,
            replayed_body(&cache, "/b", at(4)).await,
        ),
        (None, None)
    );
    assert_eq!(
        body_files(&env),
        sorted(vec![sha256(&mebibyte(b'c')), sha256(&mebibyte(b'd'))])
    );
}

/// A body larger than the cap is never stored.
/// Covers: `story:6-42`, `setting:cache.max_size`
#[tokio::test]
async fn a_body_larger_than_the_cap_is_not_stored() {
    let env = TestEnv::new();
    let cache = bounded(&env, (MIB / 2) as u64, Duration::from_secs(3600));

    assert!(!replay_stored(&cache, "/a", mebibyte(b'a'), start()).await);
    assert_eq!(body_files(&env), Vec::<String>::new());
}

/// Past `cache.max_age_ceiling`, an entry is served in neither mode,
/// however fresh its headers say it is, and the next store deletes it
/// with its body file.
/// Covers: `story:6-42`, `setting:cache.max_age_ceiling`
#[tokio::test]
async fn past_the_age_ceiling_an_entry_is_served_in_neither_mode_and_leaves() {
    let env = TestEnv::new();
    let hour = Duration::from_secs(3600);
    let cache = bounded(&env, u64::MAX, hour);
    assert!(replay_stored(&cache, "/replayed", mebibyte(b'r'), start()).await);
    stored(&cache, &get("/stale", &[])).await;
    let within = replayed_body(&cache, "/replayed", start() + hour).await;

    let later = start() + hour + Duration::from_secs(1);
    let replayed = replayed_body(&cache, "/replayed", later).await;
    let revalidated = cache.lookup(&ada(), &get("/stale", &[]), later).await;
    assert!(replay_stored(&cache, "/new", body(), later).await);

    assert_eq!(within, Some(b'r'));
    assert_eq!((replayed, revalidated), (None, Lookup::Miss));
    assert_eq!(
        rows(&env)
            .into_iter()
            .map(|(url, _)| url)
            .collect::<Vec<_>>(),
        ["https://cache.test/new"]
    );
    assert_eq!(body_files(&env), [sha256(&body())]);
}

/// The URLs of the entries `env`'s index holds, in their order.
fn urls(env: &TestEnv) -> Vec<String> {
    rows(env).into_iter().map(|(url, _)| url).collect()
}

/// Eviction weighs the bytes held again after each page of 64 entries it
/// takes, those entries' bodies gone, so a store that needs more than a
/// page taken takes no more than it needs: of seventy entries of a
/// quarter MiB under a cap with room for seventy and seven eighths, a body
/// of sixty-six takes the sixty-six least recently used and leaves the
/// last four.
/// Covers: `story:6-42`, `setting:cache.max_size`
#[tokio::test]
async fn an_eviction_past_one_page_takes_only_the_entries_it_needs() {
    const QUARTER: usize = MIB / 4;
    let env = TestEnv::new();
    let cap = 70 * QUARTER + 7 * QUARTER / 8;
    let cache = bounded(&env, cap as u64, Duration::from_secs(3600));
    for number in 0..70_u8 {
        let body = Bytes::from(vec![number; QUARTER]);
        let path = format!("/{number:02}");
        assert!(replay_stored(&cache, &path, body, at(u64::from(number))).await);
    }

    let new = Bytes::from(vec![b'n'; 66 * QUARTER]);
    assert!(replay_stored(&cache, "/new", new.clone(), at(70)).await);

    assert_eq!(
        urls(&env),
        ["66", "67", "68", "69", "new"].map(|path| format!("https://cache.test/{path}"))
    );
    let mut kept: Vec<String> = (66..70_u8)
        .map(|number| sha256(&vec![number; QUARTER]))
        .collect();
    kept.push(sha256(&new));
    assert_eq!(body_files(&env), sorted(kept));
}

/// The entries past the age ceiling that a store deletes free their bytes
/// before it weighs what to evict, so no live entry leaves to make room
/// they held: under a cap of two and a half MiB, the entry stored half an
/// hour in stays beside the new one when the first passes the ceiling.
/// Covers: `story:6-42`, `setting:cache.max_size`, `setting:cache.max_age_ceiling`
#[tokio::test]
async fn the_entries_past_the_age_ceiling_make_room_before_any_eviction() {
    let env = TestEnv::new();
    let hour = Duration::from_secs(3600);
    let cache = bounded(&env, (5 * MIB / 2) as u64, hour);
    assert!(replay_stored(&cache, "/old", mebibyte(b'o'), start()).await);
    assert!(replay_stored(&cache, "/kept", mebibyte(b'k'), at(1800)).await);

    let later = start() + hour + Duration::from_secs(1);
    assert!(replay_stored(&cache, "/new", mebibyte(b'n'), later).await);

    assert_eq!(
        urls(&env),
        ["https://cache.test/kept", "https://cache.test/new"]
    );
    assert_eq!(
        body_files(&env),
        sorted(vec![sha256(&mebibyte(b'k')), sha256(&mebibyte(b'n'))])
    );
}

/// A sample with `folder`'s filesystem at `level`.
fn sample(folder: PathBuf, level: StorageLevel) -> Arc<StorageSample> {
    Arc::new(StorageSample {
        number: 1,
        filesystems: vec![Filesystem {
            folders: vec![folder],
            level,
            free: 0,
            free_inodes: None,
            limit: None,
        }],
    })
}

/// While its filesystem is at `low` or `critical`, the cache stores
/// nothing new and evicts nothing, and still serves what it holds
/// (ADR 0122).
/// Covers: `story:6-43`
#[rstest::rstest]
#[case::low(StorageLevel::Low)]
#[case::critical(StorageLevel::Critical)]
#[tokio::test]
async fn at_a_low_storage_level_nothing_new_is_stored_and_what_is_held_is_served(
    #[case] level: StorageLevel,
) {
    let env = TestEnv::new();
    let (samples, storage) = tokio::sync::watch::channel(Arc::new(StorageSample::default()));
    let cache = bounded(&env, (3 * MIB / 2) as u64, Duration::from_secs(3600))
        .watching(Governor::unsampled().sample(folder(&env)), storage);
    assert!(cache.storing());
    assert!(replay_stored(&cache, "/a", mebibyte(b'a'), start()).await);
    samples.send_replace(sample(folder(&env), level));

    let stored_while_low = replay_stored(&cache, "/b", mebibyte(b'b'), at(1)).await;

    assert!(!cache.storing());
    assert!(!stored_while_low);
    assert_eq!(replayed_body(&cache, "/a", at(2)).await, Some(b'a'));
    assert_eq!(body_files(&env), [sha256(&mebibyte(b'a'))]);
}

/// The index at `env`'s cache, relabelled `version` as a newer engine
/// would have written it.
fn relabel(env: &TestEnv, version: &str) {
    open_index(env, Access::ReadWrite)
        .execute("UPDATE format SET version = ?1", [version])
        .unwrap();
}

/// An index of a version this engine cannot read is neither read nor
/// written: every lookup misses, every store is skipped, no body file is
/// written, and the engine runs on without the cache.
/// Covers: `story:6-49`, `format:response-cache`
#[tokio::test]
async fn an_index_of_a_newer_version_is_neither_read_nor_written() {
    let env = TestEnv::new();
    stored(&cache(&env), &get("/page", &[])).await;
    relabel(&env, "0.2");
    let (rows_before, bodies_before) = (rows(&env), body_files(&env));
    let work = CountedWork::default();
    let newer = cache_with(&env, None, &work);

    let looked = newer.lookup(&ada(), &get("/page", &[]), at(1)).await;
    let other = ResponseHead {
        status: 200,
        headers: pairs(&[("cache-control", "max-age=60")]),
    };
    let wrote = newer
        .store(
            &ada(),
            &get("/new", &[]),
            &other,
            Bytes::from_static(b"new"),
            None,
            at(1),
        )
        .await;

    assert_eq!(
        (looked, wrote, newer.running_without()),
        (Lookup::Miss, false, true)
    );
    assert_eq!((rows(&env), body_files(&env)), (rows_before, bodies_before));
    assert_eq!(
        (
            work.read(Row::CacheFileOpens),
            work.read(Row::CacheBodyWrites)
        ),
        (0, 0)
    );
}

/// Each generated refusal case of the Response cache (ADR 0066): an index
/// relabelled with the fabricated version is served from when the rule's
/// table makes it compatible, and otherwise run without.
/// Covers: `format:response-cache`, `story:6-49`
#[rstest::rstest]
#[tokio::test]
async fn each_generated_refusal_of_the_response_cache_gets_its_verdict(
    #[files("../goodfetch-protocol/generated/refusals/response-cache/*.json")]
    #[mode = str]
    case: &str,
) {
    let case: goodfetch_protocol::refusals::RefusalCase = serde_json::from_str(case).unwrap();
    let env = TestEnv::new();
    let request = get("/page", &[]);
    stored(&cache(&env), &request).await;
    relabel(&env, &case.found.to_string());
    let reader = cache(&env);

    let looked = reader.lookup(&ada(), &request, at(1)).await;

    match case.compatibility {
        Compatibility::Compatible => assert_eq!(hit(looked).body, body(), "{case:#?}"),
        _ => assert_eq!(
            (looked, reader.running_without()),
            (Lookup::Miss, true),
            "{case:#?}"
        ),
    }
}

/// The `head/` set the corpus writer wrote, read by today's engine (ADR
/// 0066): its entries are found in their partitions, stale by now, with
/// their validators, and it takes another.
/// Covers: `format:response-cache`
#[tokio::test]
async fn the_head_sets_index_opens_and_takes_another_entry() {
    let env = TestEnv::new();
    let head = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../compat/response-cache/head");
    std::fs::create_dir_all(folder(&env)).unwrap();
    open_index(&env, Access::Create)
        .execute_batch(&std::fs::read_to_string(head.join("response-cache.sql")).unwrap())
        .unwrap();
    // The set holds the index alone: the replayed entry's body is put back
    // under its SHA-256.
    let body = br#"{"results":[]}"#;
    let bodies = folder(&env).join(super::BODIES);
    std::fs::create_dir_all(&bodies).unwrap();
    std::fs::write(
        bodies.join(data_encoding::HEXLOWER.encode(&<sha2::Sha256 as sha2::Digest>::digest(body))),
        body,
    )
    .unwrap();
    let cache = cache(&env);
    // Stale by now, and within `cache.max_age_ceiling`'s 30 days.
    let much_later = at(24 * 60 * 60);
    let os_user = Partition {
        person: "os_user".to_owned(),
        ..Partition::default()
    };

    let Lookup::Stale(stale) = cache
        .lookup(
            &os_user,
            &get("/revalidate", &[("accept-language", "en")]),
            much_later,
        )
        .await
    else {
        panic!("the head set's entry is not found stale");
    };
    let replayed = cache
        .replayed(
            &os_user,
            &request(
                "POST",
                "/api/search",
                &[("content-type", "application/json")],
                r#"{"page":1,"q":"shoes"}"#,
            ),
            much_later,
        )
        .await;
    stored(&cache, &get("/added", &[])).await;

    assert_eq!(
        stale.conditions,
        pairs(&[
            ("if-none-match", "\"v1\""),
            ("if-modified-since", "Sun, 04 Jan 2026 09:00:00 GMT"),
        ])
    );
    assert_eq!(replayed.map(|hit| hit.body), Some(Bytes::from_static(body)));
    assert_eq!(rows(&env).len(), 4);
}

/// An engine's cache opens its index once for its writes and once for its
/// lookups, however many of each it makes, through the VFS its value
/// names (ADR 0060).
#[tokio::test]
async fn the_index_opens_once_for_its_writes_and_once_for_its_lookups_through_its_vfs() {
    let env = TestEnv::new();
    let vfs = goodfetch_test_support::CountingVfs::register();
    let cache = cache_with(&env, Some(vfs.name().to_owned()), &CountedWork::default());

    stored(&cache, &get("/a", &[])).await;
    stored(&cache, &get("/b", &[])).await;
    for _ in 0..3 {
        hit(cache.lookup(&ada(), &get("/a", &[]), at(1)).await);
    }

    assert_eq!(vfs.opens(), 2);
}

/// Nothing is shared across persons, proxy exit countries, languages or
/// device classes, even for public responses (ADR 0046).
/// Covers: `story:6-39`
#[tokio::test]
async fn different_persons_countries_languages_and_devices_never_share_an_entry() {
    let env = TestEnv::new();
    let cache = cache(&env);
    let page = get("/geo", &[]);
    let base = Partition {
        keeper: None,
        person: "ada".to_owned(),
        country: "US".to_owned(),
        language: "en-US".to_owned(),
        device: "desktop".to_owned(),
    };
    assert!(
        cache
            .store(
                &base,
                &page,
                &minute(),
                Bytes::from_static(b"us-en-desktop"),
                None,
                start()
            )
            .await
    );

    let others = [
        Partition {
            person: "bob".to_owned(),
            ..base.clone()
        },
        Partition {
            country: "DE".to_owned(),
            ..base.clone()
        },
        Partition {
            language: "fr-FR".to_owned(),
            ..base.clone()
        },
        Partition {
            device: "mobile".to_owned(),
            ..base.clone()
        },
    ];
    for other in &others {
        assert_eq!(served_to(&cache, other, &page).await, None, "{other:?}");
    }
    assert_eq!(
        served_to(&cache, &base, &page).await,
        Some(Bytes::from_static(b"us-en-desktop"))
    );
}

/// A response setting a cookie is kept for the life of a Session with no
/// Saved identity, never served to another Session or an anonymous lookup,
/// and gone when the Session ends (ADR 0046).
/// Covers: `story:6-39`
#[tokio::test]
async fn a_set_cookie_response_lives_only_for_its_session() {
    use goodfetch_protocol::response_cache::CacheMode;

    use crate::clock::Clock;
    use crate::response_cache::{Caching, ResponseSource};

    let env = TestEnv::new();
    let cache = cache(&env);
    let run_id = RunId::parse("run-session-cookie").unwrap();
    let source = ResponseSource::of(&cache, CacheMode::Revalidate);
    let root = Caching::of(source, "ada", run_id, Clock::paused(start())).unwrap();
    let session_a = SessionId("s-a".to_owned());
    let session_b = SessionId("s-b".to_owned());
    let a = root.of_session(&session_a);
    let b = root.of_session(&session_b);

    let req = get("/login-landing", &[]);
    let set_cookie_head = ResponseHead {
        status: 200,
        headers: pairs(&[
            ("cache-control", "max-age=60"),
            ("set-cookie", "sid=abc; Path=/"),
        ]),
    };
    assert!(
        a.store(&req, &set_cookie_head, Bytes::from_static(b"welcome-a"))
            .await
    );
    assert!(
        matches!(a.source(&req, None).await, super::Source::Fresh(hit) if hit.body == "welcome-a")
    );
    assert!(matches!(b.source(&req, None).await, super::Source::Network));
    assert!(matches!(
        root.source(&req, None).await,
        super::Source::Network
    ));

    root.forget(&session_a).await;
    assert!(matches!(a.source(&req, None).await, super::Source::Network));
}

/// A request carrying a resolved secret in its URL, headers or body is never
/// stored in `revalidate` or `replay`, and searching the cache's bodies and
/// SQLite index with Secret canaries (ADR 0067, #379) finds none.
/// Covers: `story:6-40`
#[tokio::test]
async fn a_request_carrying_a_resolved_secret_leaves_no_canary_in_cache_bodies_or_index() {
    use goodfetch_protocol::response_cache::CacheMode;
    use goodfetch_test_support::{Canaries, Output, SecretKind};
    use secrecy::SecretString;

    use crate::clock::Clock;
    use crate::mask::{Masks, Reach, Redaction};
    use crate::response_cache::{Caching, ResponseSource};

    let env = TestEnv::new();
    let cache = cache(&env);
    let mut canaries = Canaries::new(env.seed());
    let token = canaries.plant(SecretKind::EndpointToken).value().to_owned();
    let header_val = canaries.plant(SecretKind::HeaderValue).value().to_owned();
    let password = canaries.plant(SecretKind::TypedPassword).value().to_owned();

    let masks = Masks::default();
    let mask = masks.for_run(Redaction::On);
    mask.join(
        "api_token",
        &SecretString::from(token.clone()),
        Reach::Value,
    );
    mask.join(
        "api_header",
        &SecretString::from(header_val.clone()),
        Reach::Value,
    );
    mask.join(
        "user_pass",
        &SecretString::from(password.clone()),
        Reach::Value,
    );

    let run_id = RunId::parse("run-secret-canary").unwrap();
    let source = ResponseSource::of(&cache, CacheMode::Replay);
    let caching = Caching::of(source, "ada", run_id, Clock::paused(start()))
        .unwrap()
        .with_masks(masks.clone());

    let clean = get("/public", &[]);
    assert!(
        caching
            .store(&clean, &minute(), Bytes::from_static(b"clean body"))
            .await
    );

    let url_secret = get(&format!("/secret?token={token}"), &[]);
    let header_secret = get("/secret-header", &[("x-api-key", &header_val)]);
    let body_secret = request(
        "POST",
        "/secret-body",
        &[("content-type", "text/plain")],
        &password,
    );
    for (req, echoed) in [
        (&url_secret, format!("echo {token}")),
        (&header_secret, format!("echo {header_val}")),
        (&body_secret, format!("echo {password}")),
    ] {
        assert!(!caching.may_store(req, None));
        assert!(!caching.stores(req, &minute(), None));
        assert!(!caching.store(req, &minute(), Bytes::from(echoed)).await);
    }

    let cache_dir = folder(&env);
    let mut outputs = vec![cache_dir.join(super::INDEX)];
    let bodies_dir = cache_dir.join(super::BODIES);
    if bodies_dir.exists() {
        for entry in std::fs::read_dir(&bodies_dir).unwrap() {
            outputs.push(entry.unwrap().path());
        }
    }
    let refs: Vec<Output<'_>> = outputs.iter().map(|path| Output::Path(path)).collect();
    let leaks = canaries.leaks(&refs).unwrap();
    assert!(
        leaks.is_empty(),
        "secret canary leaked into Response cache: {leaks:?}"
    );
    drop(mask);
}

/// An entry fetched under a Wall allowance is tagged with its domain and served
/// only to Runs whose `wall.domains` cover it; a refetched entry carries its
/// own tag and is served only when `wall.refetch_domains` also covers it; none
/// is served for a denied domain (even under `*`); and a refetch never reads
/// the cache (ADR 0052, issue 803).
/// Covers: `story:6-47`
#[tokio::test]
async fn wall_allowance_entries_are_scoped_denied_domains_blocked_and_refetch_never_reads_cache() {
    use goodfetch_protocol::response_cache::CacheMode;

    use crate::response_cache::{EntryScope, ResponseSource, Source, WallAllowance};

    let env = TestEnv::new();
    let cache = cache(&env);
    let now = start();
    let run_id = RunId::parse("run-wall-1").unwrap();
    let req = get("/article", &[]);
    let head = minute();

    // Store an entry fetched under Wall allowance for news.test.
    assert!(
        cache
            .store_scoped(
                &ada(),
                &req,
                &head,
                Bytes::from_static(b"wall-served"),
                &EntryScope::wall("news.test"),
                Some(&run_id),
                now,
            )
            .await
    );

    // Run without news.test in wall.domains misses.
    let no_wall = WallAllowance::default();
    assert!(matches!(
        cache
            .lookup_scoped(&ada(), &req, &no_wall, false, now)
            .await,
        Lookup::Miss
    ));

    // Run with news.test in wall.domains gets the hit with fetched_at and run_id.
    let allowed = WallAllowance::from_lists(&["news.test"], &[], &[]);
    let Lookup::Fresh(hit) = cache
        .lookup_scoped(&ada(), &req, &allowed, false, now)
        .await
    else {
        panic!("expected Fresh hit for allowed wall domain");
    };
    assert_eq!(hit.body, Bytes::from_static(b"wall-served"));
    assert_eq!(hit.fetched_at, now);
    assert_eq!(hit.run_id, Some(run_id.clone()));

    // Denied domain is never served, even when wall.domains has `*`.
    let denied = WallAllowance::from_lists(&["*"], &["*"], &["news.test"]);
    assert!(matches!(
        cache.lookup_scoped(&ada(), &req, &denied, false, now).await,
        Lookup::Miss
    ));

    // A refetch never reads the cache, even when the domain is allowed.
    let refetch_allowed = WallAllowance::from_lists(&["news.test"], &["news.test"], &[]);
    assert!(matches!(
        cache
            .lookup_scoped(&ada(), &req, &refetch_allowed, true, now)
            .await,
        Lookup::Miss
    ));
    let source =
        ResponseSource::of(&cache, CacheMode::Revalidate).wall_allowance(refetch_allowed.clone());
    assert!(matches!(
        source
            .source_for_refetch(None, &ada(), &req, None, now)
            .await,
        Source::Network
    ));

    // Store a refetched entry: requires BOTH wall.domains and wall.refetch_domains.
    let refetch_req = get("/metered", &[]);
    assert!(
        cache
            .store_scoped(
                &ada(),
                &refetch_req,
                &head,
                Bytes::from_static(b"refetched-body"),
                &EntryScope::wall_refetch("news.test"),
                Some(&run_id),
                now,
            )
            .await
    );
    assert!(matches!(
        cache
            .lookup_scoped(&ada(), &refetch_req, &allowed, false, now)
            .await,
        Lookup::Miss
    ));
    let Lookup::Fresh(refetch_hit) = cache
        .lookup_scoped(&ada(), &refetch_req, &refetch_allowed, false, now)
        .await
    else {
        panic!("expected Fresh hit for allowed wall_refetch domain");
    };
    assert_eq!(refetch_hit.body, Bytes::from_static(b"refetched-body"));
    assert!(matches!(
        cache
            .lookup_scoped(&ada(), &refetch_req, &denied, false, now)
            .await,
        Lookup::Miss
    ));
}

/// Saving an identity drops from its partition the entries fetched under a
/// consent acceptance outside the saving Run's `consent.domains` (and Wall
/// entries outside its Wall allowance) and keeps the others (ADRs 0048 and
/// 0052, issue 803).
/// Covers: `story:6-48`
#[tokio::test]
async fn saving_identity_drops_unapproved_consent_entries_and_keeps_others() {
    use serde_json::json;

    use crate::response_cache::{DomainList, EntryScope, Keeper, WallAllowance};

    let env = TestEnv::new();
    let cache = cache(&env);
    let now = start();
    let run_id = RunId::parse("run-consent-1").unwrap();
    let identity_partition = Partition {
        keeper: Some(Keeper::SavedIdentity("work".to_owned())),
        ..ada()
    };
    let head = ResponseHead {
        status: 200,
        headers: vec![
            ("cache-control".to_owned(), "private, max-age=60".to_owned()),
            ("set-cookie".to_owned(), "sid=1".to_owned()),
        ],
    };

    let unapproved_req = get("/consent-other", &[("cookie", "sid=1")]);
    let approved_req = get("/consent-allowed", &[("cookie", "sid=1")]);
    let ordinary_req = get("/ordinary", &[("cookie", "sid=1")]);

    assert!(
        cache
            .store_scoped(
                &identity_partition,
                &unapproved_req,
                &head,
                Bytes::from_static(b"other-site"),
                &EntryScope::consent("other.test"),
                Some(&run_id),
                now,
            )
            .await
    );
    assert!(
        cache
            .store_scoped(
                &identity_partition,
                &approved_req,
                &head,
                Bytes::from_static(b"allowed-site"),
                &EntryScope::consent("allowed.test"),
                Some(&run_id),
                now,
            )
            .await
    );
    assert!(
        cache
            .store_scoped(
                &identity_partition,
                &ordinary_req,
                &head,
                Bytes::from_static(b"ordinary-site"),
                &EntryScope::default(),
                Some(&run_id),
                now,
            )
            .await
    );

    let saving_consent = DomainList::of(&json!(["allowed.test"]));
    let dropped = cache
        .drop_unapproved_for_saved_identity(
            &identity_partition.person,
            "work",
            &saving_consent,
            &WallAllowance::default(),
        )
        .await
        .unwrap();
    assert_eq!(dropped, 1);

    // Unapproved consent entry is gone; approved and ordinary entries stay.
    assert!(matches!(
        cache
            .lookup(&identity_partition, &unapproved_req, now)
            .await,
        Lookup::Miss
    ));
    assert!(matches!(
        cache.lookup(&identity_partition, &approved_req, now).await,
        Lookup::Fresh(_)
    ));
    assert!(matches!(
        cache.lookup(&identity_partition, &ordinary_req, now).await,
        Lookup::Fresh(_)
    ));
}

/// Once warmed at Session setup, storing a response and serving fresh hits
/// flushes `used_at` through the existing writer actor with zero tasks or
/// actors started on `C5.spawns` (ADR 0140, #796).
///
/// Covers: `story:6-41`
#[tokio::test]
async fn a_warmed_caches_store_and_hit_flush_start_no_task() {
    let env = TestEnv::new();
    let work = CountedWork::default();
    let cache = cache_with(&env, None, &work);
    cache.warm();

    let request = get("/warm-hit", &[]);
    let spawns = CountedWork::default();
    crate::tasks::counting_starts(spawns.clone(), Row::InterceptedSpawns, async {
        stored(&cache, &request).await;
        assert!(matches!(
            cache.lookup(&ada(), &request, at(10)).await,
            Lookup::Fresh(_)
        ));
        assert!(matches!(
            cache.lookup(&ada(), &request, at(20)).await,
            Lookup::Fresh(_)
        ));
    })
    .await;

    assert_eq!(spawns.read(Row::InterceptedSpawns), 0);
    assert_eq!(flushed_use(&cache, &env, &request).await, at(20));
}

#[test]
fn abandoning_a_completed_lookup_does_not_prevent_later_hits_from_recording_use() {
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let env = TestEnv::new();
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let work = CountedWork::default();
        let cache = ResponseCache::of(folder(&env), None, Arc::clone(&owner), work.clone());
        let request = get("/abandoned-hit", &[]);
        let partition = ada();
        stored(&cache, &request).await;

        // Hold the only blocking thread until the lookup has yielded to its caller.
        let (release, held) = tokio::sync::oneshot::channel();
        let mut blocker = std::pin::pin!(owner.blocking(move || held.blocking_recv()));
        let mut lookup = Box::pin(cache.lookup(&partition, &request, at(10)));
        {
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(blocker.as_mut().poll(&mut cx).is_pending());
            assert!(lookup.as_mut().poll(&mut cx).is_pending());
        }
        release.send(()).unwrap();
        blocker.await.unwrap();
        // Drain the read on that thread without polling the caller for its result.
        owner.blocking(|| ()).await;
        assert_eq!(work.read(Row::CacheLookups), 1);
        drop(lookup);

        hit(cache.lookup(&partition, &request, at(20)).await);
        let last_used = flushed_use(&cache, &env, &request).await;
        owner.stop().await;
        assert_eq!(last_used, at(20));
    });
}

async fn flushed_use(cache: &ResponseCache, env: &TestEnv, request: &CacheRequest) -> SystemTime {
    // A no-op write waits for all queued flushes. A store would itself
    // flush pending uses and hide a missed flush.
    cache.store.write(Some(()), |_, _| Ok(())).await.unwrap();
    let connection = open_index(env, Access::ReadOnly);
    let used_at: String = connection
        .query_row(
            "SELECT used_at FROM entries WHERE url = ?1",
            [request.url.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    goodfetch_protocol::point_in_time::from_rfc3339(&used_at).unwrap()
}

async fn assert_flush_recovers(original: &ResponseCache, env: &TestEnv) {
    // A separate writer restores the index without touching the original's pending uses.
    let request = get("/after-failure", &[]);
    stored(&cache(env), &request).await;
    assert!(matches!(
        original.lookup(&ada(), &request, at(15)).await,
        Lookup::Fresh(_)
    ));
    assert_eq!(flushed_use(original, env, &request).await, at(15));
}

// The index can disappear between a hit and the writer opening it.
// Start at that boundary, without removing an open file on Windows.
fn pending_hit(cache: &ResponseCache) -> Option<super::uses::Flush> {
    cache.store.file().uses.record(super::Use {
        partition: ada(),
        kept_in: super::partition::PUBLIC.to_owned(),
        method: "GET".to_owned(),
        url: "https://cache.test/previous".to_owned(),
        vary_key: String::new(),
        replay_key: super::REVALIDATED.to_owned(),
        at: at(10),
    })
}

#[tokio::test]
async fn a_flush_skips_a_missing_index_then_records_the_next_hit() {
    let env = TestEnv::new();
    let cache = cache(&env);
    pending_hit(&cache).unwrap().submit(&cache);
    cache.store.write(Some(()), |_, _| Ok(())).await.unwrap();
    assert!(!folder(&env).join(super::INDEX).exists());
    assert_flush_recovers(&cache, &env).await;
}

#[tokio::test]
async fn hits_are_flushed_after_the_index_becomes_writable_again() {
    let env = TestEnv::new();
    let index = folder(&env).join(super::INDEX);
    std::fs::create_dir_all(&index).unwrap();
    let cache = cache(&env);
    pending_hit(&cache).unwrap().submit(&cache);
    assert!(matches!(
        cache.store.write(None, |_, _| Ok(())).await,
        Err(super::ResponseCacheError::Sqlite { path, .. }) if path == index
    ));
    std::fs::remove_dir(&index).unwrap();
    assert_flush_recovers(&cache, &env).await;
}

#[tokio::test]
async fn a_stopped_writer_returns_the_next_flush_to_the_reader() {
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let cache = ResponseCache::of(
        folder(&env),
        None,
        Arc::clone(&owner),
        CountedWork::default(),
    );
    let flush = pending_hit(&cache).unwrap();
    owner.stop().await;
    flush.submit(&cache);
    assert!(pending_hit(&cache).is_some());
}

/// Synchronous `Caching::of` with a caching mode does not panic when called
/// outside a Tokio runtime.
#[test]
fn caching_of_outside_a_tokio_runtime_does_not_panic() {
    let env = TestEnv::new();
    let cache = cache(&env);
    for mode in [CacheMode::Revalidate, CacheMode::Replay] {
        let source = ResponseSource::of(&cache, mode);
        let caching = Caching::of(
            source,
            "ada",
            RunId::parse("sync-setup").unwrap(),
            Clock::system(),
        );
        assert!(caching.is_some());
    }
}
