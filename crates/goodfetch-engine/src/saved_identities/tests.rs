//! Unit tests for the encrypted per-major Saved identity store (ADRs 0015,
//! 0035, 0056, 0089 and 0098; ticket #736).

#![expect(
    clippy::disallowed_methods,
    reason = "unit tests inspect on-disk files and permissions directly"
)]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::formats::Compatibility;
use goodfetch_protocol::page::proxy::ProxyKind;
use goodfetch_protocol::session_export::SavedProxyBinding;
use secrecy::SecretString;
use secrecy::zeroize::Zeroizing;

use super::{NewSavedIdentity, SAVED_IDENTITY_STORE, SavedIdentityStore, StoreError};
use crate::home::Home;
use crate::lowest_minor::{self, Marker};
use crate::run_key::KeyError;
use crate::run_state::RunStateError;
use crate::tasks::{BlockingPolicy, TaskOwner};

fn product(major: u16, minor: u16) -> ProductVersion {
    ProductVersion::parse(&format!("{major}.{minor}.0")).unwrap()
}

fn kek(value: &str) -> SecretString {
    SecretString::from(value.to_owned())
}

fn sample_identity(name: &str, cookie: &str) -> NewSavedIdentity {
    NewSavedIdentity {
        name: name.to_owned(),
        access_mode: "standard".to_owned(),
        identity_seed: 42,
        browser_family: "chromium".to_owned(),
        user_agent: Some("Mozilla/5.0 Test".to_owned()),
        locale: Some("fr-FR".to_owned()),
        timezone_id: Some("Europe/Paris".to_owned()),
        proxy_binding: None,
        identity_narrowing: None,
        machine_binding: None,
        preserve_existing_machine_binding: true,
        was_lent: false,
        source_kind: None,
        domains: BTreeSet::from(["portal.test".to_owned()]),
        domain_expiries: Vec::new(),
        cookie_count: 1,
        origin_count: 1,
        payload_plaintext: Zeroizing::new(
            format!(r#"{{"cookies":[{{"name":"sid","value":"{cookie}"}}]}}"#).into_bytes(),
        ),
    }
}

#[tokio::test]
async fn saved_identity_is_encrypted_on_disk_and_mode_0600() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let store = SavedIdentityStore::of(
        home.saved_identities(&version),
        home.saved_identities_lock(&version),
        &version,
        None,
        owner,
    );
    let canary = "c4n4ry-s3ss10n-t0k3n-9911";
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let age = Some(Duration::from_hours(720));

    let info = store
        .save(
            sample_identity("portal", canary),
            "secretfile:run-state-key".to_owned(),
            kek("test-kek-material"),
            now,
            age,
        )
        .await
        .unwrap();
    assert_eq!(info.name, "portal");
    assert_eq!(info.domains, vec!["portal.test"]);

    // No file anywhere under Goodfetch home holds the canary in clear.
    for entry in walk(dir.path()) {
        let bytes = std::fs::read(&entry).unwrap();
        assert!(
            !bytes
                .windows(canary.len())
                .any(|window| window == canary.as_bytes()),
            "canary leaked in clear into {}",
            entry.display()
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(home.saved_identities(&version))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o077,
            0,
            "store file must not be readable by group/other (mode {mode:o})"
        );
    }

    // Wrong KEK cannot open it; right KEK decrypts exact payload.
    let (sealed, expired) = store
        .load_sealed("portal".to_owned(), now, age, false)
        .await
        .unwrap();
    assert_eq!(expired, Vec::<String>::new());
    let sealed = sealed.unwrap();
    assert!(matches!(
        sealed.clone().open(&kek("wrong-kek")),
        Err(KeyError::DoesNotOpen)
    ));
    let loaded = sealed.open(&kek("test-kek-material")).unwrap();
    assert!(
        std::str::from_utf8(&loaded.payload_plaintext)
            .unwrap()
            .contains(canary)
    );
}

#[tokio::test]
async fn replace_keeps_machine_binding_and_concurrent_saves_serialize() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let store = SavedIdentityStore::of(
        home.saved_identities(&version),
        home.saved_identities_lock(&version),
        &version,
        None,
        owner,
    );
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let mut initial = sample_identity("acct", "token-v1");
    initial.machine_binding = Some("machine-abc".to_owned());
    let first = store
        .save(initial, "env:KEK".to_owned(), kek("same-kek"), now, None)
        .await
        .unwrap();
    assert!(first.machine_bound);

    // Concurrent saves replacing the same name serialize under the lock and
    // preserve the existing machine binding.
    let mut handles = Vec::new();
    for i in 0_u64..8 {
        let store = store.clone();
        handles.push(tokio::spawn(async move {
            let mut next = sample_identity("acct", &format!("token-v{i}"));
            next.was_lent = i % 2 == 1;
            store
                .save(
                    next,
                    "env:KEK".to_owned(),
                    kek("same-kek"),
                    now + Duration::from_secs(i + 1),
                    None,
                )
                .await
        }));
    }
    for handle in handles {
        let info = handle.await.unwrap().unwrap();
        assert!(info.machine_bound, "machine binding must be preserved");
    }

    let (list, _) = store
        .list(now + Duration::from_secs(10), None)
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert!(list[0].machine_bound);
    let (sealed, _) = store
        .load_sealed(
            "acct".to_owned(),
            now + Duration::from_secs(10),
            None,
            false,
        )
        .await
        .unwrap();
    let loaded = sealed.unwrap().open(&kek("same-kek")).unwrap();
    assert_eq!(loaded.machine_binding.as_deref(), Some("machine-abc"));
}

#[tokio::test]
async fn expiry_after_30_days_unused_and_major_isolation_and_lowest_minor() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let v1 = product(1, 0);
    let v2 = product(2, 0);
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let store_v1 = SavedIdentityStore::of(
        home.saved_identities(&v1),
        home.saved_identities_lock(&v1),
        &v1,
        None,
        Arc::clone(&owner),
    );
    let store_v2 = SavedIdentityStore::of(
        home.saved_identities(&v2),
        home.saved_identities_lock(&v2),
        &v2,
        None,
        Arc::clone(&owner),
    );
    let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let thirty_days = Some(Duration::from_hours(720));

    let mut id = sample_identity("stale", "cookie-1");
    id.proxy_binding = Some(SavedProxyBinding {
        server: Some("http://proxy.test:8080".to_owned()),
        provider: None,
        country: Some("FR".to_owned()),
        kind: Some(ProxyKind::Residential),
        sticky_session: None,
    });
    store_v1
        .save(id, "env:KEK".to_owned(), kek("k"), start, thirty_days)
        .await
        .unwrap();

    // Another Product major never reads v1's store.
    let (v2_list, _) = store_v2.list(start, thirty_days).await.unwrap();
    assert_eq!(v2_list.len(), 0);

    // After 29 days, still present; after 30 days, expires and is deleted.
    let day_29 = start + Duration::from_hours(696);
    let (still_there, expired) = store_v1.list(day_29, thirty_days).await.unwrap();
    assert_eq!(still_there.len(), 1);
    assert_eq!(expired, Vec::<String>::new());

    let day_30 = start + Duration::from_hours(720);
    let (after_expiry, expired) = store_v1.list(day_30, thirty_days).await.unwrap();
    assert_eq!(after_expiry.len(), 0);
    assert_eq!(expired, vec!["stale"]);

    // Raising lowest_minor past engine 1.0 refuses the older engine.
    let conn = rusqlite::Connection::open(home.saved_identities(&v1)).unwrap();
    lowest_minor::write_sqlite(
        &conn,
        SAVED_IDENTITY_STORE.name,
        Marker {
            version: SAVED_IDENTITY_STORE.version,
            lowest_minor: 2,
        },
    )
    .unwrap();
    drop(conn);

    let err = store_v1.list(day_30, thirty_days).await.unwrap_err();
    assert!(matches!(
        err,
        StoreError::State(RunStateError::Format {
            compatibility: Compatibility::NewerMinor,
            ..
        })
    ));
}

#[tokio::test]
async fn cookie_expiry_notifications_deduplicate_until_identity_refreshes_or_deletes() {
    use goodfetch_protocol::page::identity::DomainCookieExpiry;

    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let store = SavedIdentityStore::of(
        home.saved_identities(&version),
        home.saved_identities_lock(&version),
        &version,
        None,
        owner,
    );
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let age = Some(Duration::from_hours(720));

    // Missing store returns empty without creating any file.
    assert_eq!(
        store.pending_cookie_expiries(now, age).await.unwrap(),
        Vec::new()
    );
    assert!(!home.saved_identities(&version).exists());

    let expiry_early = now + Duration::from_hours(48);
    let expiry_later = now + Duration::from_hours(120);
    let mut id = sample_identity("portal", "tok-1");
    id.domain_expiries = vec![
        DomainCookieExpiry {
            domain: "cdn.portal.test".to_owned(),
            earliest_expiry: expiry_later,
        },
        DomainCookieExpiry {
            domain: "auth.portal.test".to_owned(),
            earliest_expiry: expiry_early,
        },
    ];
    store
        .save(id, "secretfile:k".to_owned(), kek("k"), now, age)
        .await
        .unwrap();

    let pending = store.pending_cookie_expiries(now, age).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].name, "portal");
    assert_eq!(pending[0].domain, "auth.portal.test");
    assert_eq!(pending[0].earliest_expiry, expiry_early);

    // Mark notified once; second mark returns false and pending is now empty.
    assert!(
        store
            .mark_cookie_expiry_notified("portal".to_owned(), expiry_early, now)
            .await
            .unwrap()
    );
    assert!(
        !store
            .mark_cookie_expiry_notified("portal".to_owned(), expiry_early, now)
            .await
            .unwrap()
    );
    assert_eq!(
        store.pending_cookie_expiries(now, age).await.unwrap(),
        Vec::new()
    );

    // Re-saving with a fresh expiry clears the old notification record.
    let mut refreshed = sample_identity("portal", "tok-2");
    refreshed.domain_expiries = vec![DomainCookieExpiry {
        domain: "auth.portal.test".to_owned(),
        earliest_expiry: expiry_later,
    }];
    store
        .save(refreshed, "secretfile:k".to_owned(), kek("k"), now, age)
        .await
        .unwrap();
    let pending_after_refresh = store.pending_cookie_expiries(now, age).await.unwrap();
    assert_eq!(pending_after_refresh.len(), 1);
    assert_eq!(pending_after_refresh[0].earliest_expiry, expiry_later);

    // Deleting removes the identity and its pending entry.
    assert!(store.delete("portal".to_owned()).await.unwrap());
    assert_eq!(
        store.pending_cookie_expiries(now, age).await.unwrap(),
        Vec::new()
    );
}

#[tokio::test]
async fn deleting_a_saved_identity_clears_its_response_cache_partition_and_leaves_others_and_no_canary()
 {
    use bytes::Bytes;
    use goodfetch_counted_work::CountedWork;
    use goodfetch_test_support::{Canaries, Output, SecretKind};

    use crate::engine_context::CALLER;
    use crate::response_cache::{
        CacheRequest, Keeper, Lookup, Partition, ResponseCache, ResponseHead,
    };

    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let cache_dir = home.response_cache(&version);
    let cache = ResponseCache::of(
        cache_dir.clone(),
        None,
        Arc::clone(&owner),
        CountedWork::default(),
    );
    let store = SavedIdentityStore::of(
        home.saved_identities(&version),
        home.saved_identities_lock(&version),
        &version,
        None,
        owner,
    )
    .with_response_cache(cache.clone(), CALLER);

    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let age = Some(Duration::from_hours(720));
    for name in ["shop-account", "other-account"] {
        let id = sample_identity(name, "tok");
        store
            .save(id, "secretfile:k".to_owned(), kek("k"), now, age)
            .await
            .unwrap();
    }

    let mut canaries = Canaries::new(0x3887);
    let secret_body = canaries.plant(SecretKind::SessionCookie).value().to_owned();
    let req = |url: &str, cookie: bool| {
        let headers = if cookie {
            vec![("cookie".to_owned(), "sid=1".to_owned())]
        } else {
            Vec::new()
        };
        CacheRequest::new("GET", &url.parse().unwrap(), &headers, Bytes::new())
    };
    let (request, public_request) = (
        req("https://shop.test/account", true),
        req("https://shop.test/public", false),
    );
    let head = ResponseHead {
        status: 200,
        headers: vec![("cache-control".to_owned(), "max-age=3600".to_owned())],
    };
    let part = |keeper| Partition {
        person: CALLER.to_owned(),
        keeper,
        ..Partition::default()
    };
    let (shop_part, other_part, public_part) = (
        part(Some(Keeper::SavedIdentity("shop-account".to_owned()))),
        part(Some(Keeper::SavedIdentity("other-account".to_owned()))),
        part(None),
    );
    for (p, r, body) in [
        (&shop_part, &request, format!("<html>{secret_body}</html>")),
        (
            &other_part,
            &request,
            "<html>other-account-kept</html>".to_owned(),
        ),
        (
            &public_part,
            &public_request,
            "<html>public-kept</html>".to_owned(),
        ),
    ] {
        assert!(cache.store(p, r, &head, Bytes::from(body), None, now).await);
    }
    assert!(
        !canaries
            .search(&[Output::Path(&cache_dir)])
            .unwrap()
            .is_empty(),
        "expected canary in cache before delete"
    );

    assert!(store.delete("shop-account".to_owned()).await.unwrap());
    assert!(matches!(
        cache.lookup(&shop_part, &request, now).await,
        Lookup::Miss
    ));
    assert!(matches!(
        cache.lookup(&other_part, &request, now).await,
        Lookup::Fresh(_)
    ));
    assert!(matches!(
        cache.lookup(&public_part, &public_request, now).await,
        Lookup::Fresh(_)
    ));
    let after_hits = canaries.search(&[Output::Path(&cache_dir)]).unwrap();
    assert!(after_hits.is_empty(), "canary remained: {after_hits:?}");
}

#[tokio::test]
async fn deleting_reserved_saved_identity_names_never_wipes_public_or_session_partitions() {
    use bytes::Bytes;
    use goodfetch_counted_work::CountedWork;
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::run::RunId;

    use crate::engine_context::CALLER;
    use crate::response_cache::{
        CacheRequest, Keeper, Lookup, Partition, ResponseCache, ResponseHead,
    };

    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let cache = ResponseCache::of(
        home.response_cache(&version),
        None,
        Arc::clone(&owner),
        CountedWork::default(),
    );
    let store = SavedIdentityStore::of(
        home.saved_identities(&version),
        home.saved_identities_lock(&version),
        &version,
        None,
        owner,
    )
    .with_response_cache(cache.clone(), CALLER);

    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let age = Some(Duration::from_hours(720));
    let run_id = RunId::parse("live-run").unwrap();
    let session_id = SessionId("sess-1".to_owned());
    let session_name = format!("session:{run_id}:{}", session_id.0);

    for name in ["public", session_name.as_str()] {
        let id = sample_identity(name, "tok");
        store
            .save(id, "secretfile:k".to_owned(), kek("k"), now, age)
            .await
            .unwrap();
    }

    let head = ResponseHead {
        status: 200,
        headers: vec![("cache-control".to_owned(), "max-age=3600".to_owned())],
    };
    let public_request = CacheRequest::new(
        "GET",
        &"https://shop.test/public".parse().unwrap(),
        &[],
        Bytes::new(),
    );
    let session_request = CacheRequest::new(
        "GET",
        &"https://shop.test/session".parse().unwrap(),
        &[("cookie".to_owned(), "sid=live".to_owned())],
        Bytes::new(),
    );
    let public_part = Partition {
        person: CALLER.to_owned(),
        keeper: None,
        ..Partition::default()
    };
    let session_part = Partition {
        person: CALLER.to_owned(),
        keeper: Some(Keeper::Session { run_id, session_id }),
        ..Partition::default()
    };
    assert!(
        cache
            .store(
                &public_part,
                &public_request,
                &head,
                Bytes::from_static(b"<html>public-kept</html>"),
                None,
                now,
            )
            .await
    );
    assert!(
        cache
            .store(
                &session_part,
                &session_request,
                &head,
                Bytes::from_static(b"<html>session-kept</html>"),
                None,
                now,
            )
            .await
    );

    assert!(store.delete("public".to_owned()).await.unwrap());
    assert!(store.delete(session_name).await.unwrap());

    assert!(matches!(
        cache.lookup(&public_part, &public_request, now).await,
        Lookup::Fresh(_)
    ));
    assert!(matches!(
        cache.lookup(&session_part, &session_request, now).await,
        Lookup::Fresh(_)
    ));
}

#[tokio::test]
async fn pruning_expired_saved_identities_clears_their_response_cache_partitions() {
    use bytes::Bytes;
    use goodfetch_counted_work::CountedWork;
    use goodfetch_test_support::{Canaries, Output, SecretKind};

    use crate::engine_context::CALLER;
    use crate::response_cache::{
        CacheRequest, Keeper, Lookup, Partition, ResponseCache, ResponseHead,
    };

    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let cache_dir = home.response_cache(&version);
    let cache = ResponseCache::of(
        cache_dir.clone(),
        None,
        Arc::clone(&owner),
        CountedWork::default(),
    );
    let store = SavedIdentityStore::of(
        home.saved_identities(&version),
        home.saved_identities_lock(&version),
        &version,
        None,
        owner,
    )
    .with_response_cache(cache.clone(), CALLER);

    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let t1 = t0 + Duration::from_hours(20);
    let max_age = Some(Duration::from_hours(24));
    for (name, at) in [("stale-account", t0), ("fresh-account", t1)] {
        store
            .save(
                sample_identity(name, "tok"),
                "secretfile:k".to_owned(),
                kek("k"),
                at,
                max_age,
            )
            .await
            .unwrap();
    }

    let mut canaries = Canaries::new(0x3888);
    let stale_secret = canaries.plant(SecretKind::SessionCookie).value().to_owned();
    let request = CacheRequest::new(
        "GET",
        &"https://shop.test/account".parse().unwrap(),
        &[("cookie".to_owned(), "sid=1".to_owned())],
        Bytes::new(),
    );
    let head = ResponseHead {
        status: 200,
        headers: vec![("cache-control".to_owned(), "max-age=864000".to_owned())],
    };
    let part = |name: &str| Partition {
        person: CALLER.to_owned(),
        keeper: Some(Keeper::SavedIdentity(name.to_owned())),
        ..Partition::default()
    };
    let (stale_part, fresh_part) = (part("stale-account"), part("fresh-account"));
    for (p, body) in [
        (&stale_part, format!("<html>{stale_secret}</html>")),
        (&fresh_part, "<html>fresh-kept</html>".to_owned()),
    ] {
        assert!(
            cache
                .store(p, &request, &head, Bytes::from(body), None, t1)
                .await
        );
    }

    let t2 = t0 + Duration::from_hours(25);
    assert_eq!(
        store.prune_expired(t2, max_age).await.unwrap(),
        vec!["stale-account".to_owned()]
    );
    assert!(matches!(
        cache.lookup(&stale_part, &request, t2).await,
        Lookup::Miss
    ));
    assert!(matches!(
        cache.lookup(&fresh_part, &request, t2).await,
        Lookup::Fresh(_)
    ));
    let after_hits = canaries.search(&[Output::Path(&cache_dir)]).unwrap();
    assert!(after_hits.is_empty(), "canary remained: {after_hits:?}");
}

#[tokio::test]
async fn deleting_saved_identity_stays_retryable_when_response_cache_clear_fails() {
    use bytes::Bytes;
    use goodfetch_counted_work::CountedWork;

    use crate::engine_context::CALLER;
    use crate::response_cache::{
        CacheRequest, Keeper, Lookup, Partition, ResponseCache, ResponseHead,
    };

    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let cache_dir = home.response_cache(&version);
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::write(cache_dir.join("index.sqlite"), b"not a sqlite database").unwrap();

    let cache = ResponseCache::of(
        cache_dir.clone(),
        None,
        Arc::clone(&owner),
        CountedWork::default(),
    );
    let store = SavedIdentityStore::of(
        home.saved_identities(&version),
        home.saved_identities_lock(&version),
        &version,
        None,
        owner,
    )
    .with_response_cache(cache.clone(), CALLER);

    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    store
        .save(
            sample_identity("retry-account", "tok"),
            "secretfile:k".to_owned(),
            kek("k"),
            now,
            Some(Duration::from_hours(720)),
        )
        .await
        .unwrap();

    // First delete fails on the broken cache index, leaves the Saved identity
    // row in place so `identity.delete` stays retryable, and includes a
    // recovery command in the error message.
    let err = store.delete("retry-account".to_owned()).await.unwrap_err();
    assert!(
        matches!(err, StoreError::ResponseCache { ref name, .. } if name == "retry-account"),
        "expected StoreError::ResponseCache, got {err:?}"
    );
    let message = err.to_string();
    assert!(
        message.contains("cache clear --partition retry-account"),
        "missing recovery command in error: {message}"
    );
    assert!(store.exists("retry-account").await.unwrap());

    // Once the cache is healthy again, retrying `delete` clears the identity's
    // cache partition and removes the identity row.
    std::fs::remove_file(cache_dir.join("index.sqlite")).unwrap();
    let request = CacheRequest::new(
        "GET",
        &"https://shop.test/account".parse().unwrap(),
        &[("cookie".to_owned(), "sid=1".to_owned())],
        Bytes::new(),
    );
    let head = ResponseHead {
        status: 200,
        headers: vec![("cache-control".to_owned(), "max-age=3600".to_owned())],
    };
    let part = Partition {
        person: CALLER.to_owned(),
        keeper: Some(Keeper::SavedIdentity("retry-account".to_owned())),
        ..Partition::default()
    };
    assert!(
        cache
            .store(
                &part,
                &request,
                &head,
                Bytes::from_static(b"<html>retry-secret</html>"),
                None,
                now,
            )
            .await
    );

    assert!(store.delete("retry-account".to_owned()).await.unwrap());
    assert!(!store.exists("retry-account").await.unwrap());
    assert!(matches!(
        cache.lookup(&part, &request, now).await,
        Lookup::Miss
    ));
}

#[tokio::test]
async fn seed_and_proxy_binding_are_encrypted_on_disk_and_redacted_in_debug() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let store = SavedIdentityStore::of(
        home.saved_identities(&version),
        home.saved_identities_lock(&version),
        &version,
        None,
        owner,
    );
    let seed: u64 = 0x5eed_cafe_1234_5678;
    let sticky_canary = "a1b2c3d4e5f60718";
    let proxy_host_canary = "secret-sticky-proxy.internal:8888";
    let ua_canary = "Mozilla/5.0 SecretCanaryUA/145.0.0.0";
    let mut identity = sample_identity("stealth-acct", "cookie-canary-secret");
    identity.access_mode = "stealth".to_owned();
    identity.identity_seed = seed;
    identity.user_agent = Some(ua_canary.to_owned());
    identity.proxy_binding = Some(SavedProxyBinding {
        server: Some(format!("http://{proxy_host_canary}")),
        provider: Some("oxylabs".to_owned()),
        country: Some("FR".to_owned()),
        kind: Some(ProxyKind::Residential),
        sticky_session: Some(sticky_canary.to_owned()),
    });

    // Debug formatting must never leak the seed or proxy binding.
    let debug_text = format!("{identity:?}");
    assert!(
        !debug_text.contains(&seed.to_string()),
        "seed leaked in Debug: {debug_text}"
    );
    assert!(
        !debug_text.contains(sticky_canary),
        "sticky token leaked in Debug: {debug_text}"
    );
    assert!(
        !debug_text.contains(proxy_host_canary),
        "proxy server leaked in Debug: {debug_text}"
    );

    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let info = store
        .save(
            identity,
            "secretfile:run-state-key".to_owned(),
            kek("binding-kek"),
            now,
            None,
        )
        .await
        .unwrap();
    assert!(info.proxy_bound);

    // Neither seed (LE/BE bytes, decimal, hex) nor proxy binding nor UA may
    // appear in plaintext anywhere under Goodfetch home.
    let seed_dec = seed.to_string();
    let seed_hex = format!("{seed:x}");
    let little_endian_seed = seed.to_le_bytes();
    let big_endian_seed = seed.to_be_bytes();
    for entry in walk(dir.path()) {
        let bytes = std::fs::read(&entry).unwrap();
        for (label, needle) in [
            ("seed_le", little_endian_seed.as_slice()),
            ("seed_be", big_endian_seed.as_slice()),
            ("seed_dec", seed_dec.as_bytes()),
            ("seed_hex", seed_hex.as_bytes()),
            ("sticky_session", sticky_canary.as_bytes()),
            ("proxy_host", proxy_host_canary.as_bytes()),
            ("user_agent", ua_canary.as_bytes()),
        ] {
            assert!(
                !bytes.windows(needle.len()).any(|window| window == needle),
                "{label} leaked in plaintext into {}",
                entry.display()
            );
        }
    }

    // Decryption recovers exact seed, proxy binding, sticky session, and UA.
    let (sealed, _) = store
        .load_sealed("stealth-acct".to_owned(), now, None, false)
        .await
        .unwrap();
    let sealed = sealed.unwrap();
    assert!(matches!(
        sealed.clone().open(&kek("wrong-kek")),
        Err(KeyError::DoesNotOpen)
    ));
    let loaded = sealed.open(&kek("binding-kek")).unwrap();
    assert_eq!(loaded.identity_seed, seed);
    assert_eq!(loaded.user_agent.as_deref(), Some(ua_canary));
    assert_eq!(
        loaded.proxy_binding,
        Some(SavedProxyBinding {
            server: Some(format!("http://{proxy_host_canary}")),
            provider: Some("oxylabs".to_owned()),
            country: Some("FR".to_owned()),
            kind: Some(ProxyKind::Residential),
            sticky_session: Some(sticky_canary.to_owned()),
        })
    );
}

fn walk(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out
}
