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
use rstest::rstest;
use secrecy::SecretString;
use secrecy::zeroize::Zeroizing;

use super::{
    NewSavedIdentity, SAVED_IDENTITY_STORE, SavedIdentityNarrowing, SavedIdentityStore, StoreError,
};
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
        narrowing: None,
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

/// Same fixture key and owner name as the Run fixture, under the Saved
/// identity domains. The layout-1 nonces are bytes 80..104, 104..128, and
/// 128..152.
#[tokio::test]
async fn stored_identity_key_and_payload_open_only_as_a_saved_identity() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let path = home.saved_identities(&version);
    let store = SavedIdentityStore::of(
        path.clone(),
        home.saved_identities_lock(&version),
        &version,
        None,
        Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
    );
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    store
        .save(
            sample_identity("portal", "initial"),
            "env:KEK".to_owned(),
            kek("vector-kek"),
            now,
            None,
        )
        .await
        .unwrap();

    let wrapped = vec![
        0x01, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x5b, 0x5c, 0x5d,
        0x5e, 0x5f, 0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x94, 0xa8, 0x38, 0x14, 0xa5,
        0xe9, 0x6e, 0x56, 0xb1, 0x11, 0xd3, 0x2a, 0xc6, 0xbf, 0xc1, 0xb2, 0xff, 0xff, 0x86, 0xec,
        0x10, 0x87, 0xfc, 0xfa, 0xac, 0xa3, 0x57, 0x28, 0x85, 0x9e, 0x3f, 0x3f, 0x00, 0xdf, 0x9d,
        0x33, 0x91, 0xe0, 0x35, 0x8b, 0xbb, 0x84, 0xf7, 0x4c, 0x22, 0xc9, 0x19, 0x15,
    ];
    let payload = [
        0x01, 0x68, 0x69, 0x6a, 0x6b, 0x6c, 0x6d, 0x6e, 0x6f, 0x70, 0x71, 0x72, 0x73, 0x74, 0x75,
        0x76, 0x77, 0x78, 0x79, 0x7a, 0x7b, 0x7c, 0x7d, 0x7e, 0x7f, 0xb8, 0x11, 0xf9, 0xbc, 0xd2,
        0x61, 0x92, 0x92, 0x23, 0xdc, 0x1d, 0x97, 0x1a, 0x6c, 0x43, 0xc0, 0x26, 0x19, 0x73, 0x9f,
        0xc4, 0x8f, 0x0c, 0x8a, 0x3f, 0xd4, 0xfc, 0xe2, 0xf9, 0xfa, 0xca, 0x3b, 0xc9, 0x9f, 0xb7,
        0x72, 0x02, 0x19, 0xf9, 0x82, 0xd3, 0x1a, 0xe5, 0xe6, 0xcc, 0x2f, 0x58, 0xcc, 0x0a, 0xb0,
        0x65, 0x88, 0x31, 0x5c, 0x35, 0xa7, 0x5c, 0xf8, 0xa2, 0xf9, 0xfb, 0x94,
    ];
    let binding = [
        0x01, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8d,
        0x8e, 0x8f, 0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x39, 0xcc, 0x30, 0x3d, 0x82,
        0xfa, 0x37, 0x03, 0x68, 0x61, 0x7c, 0x88, 0x2a, 0xd8, 0x7c, 0xf3, 0x43, 0xa5, 0x6e, 0xfd,
        0xa1, 0x9a, 0xd9, 0x9a, 0x85, 0x19, 0x19, 0x85, 0xda, 0xbd, 0x78, 0x14, 0x4f, 0x76, 0x41,
        0x62, 0x0c, 0xdb, 0xee, 0xce, 0xd2, 0xf7, 0x9f, 0x98, 0x25, 0xcb, 0x54, 0x40, 0x44, 0xf1,
        0xc3, 0x78, 0x63, 0x3c, 0x44, 0xd1, 0x8b, 0xb8, 0x37, 0x18, 0x18, 0x48, 0xab, 0x69, 0x65,
        0x22, 0xb2, 0xa8, 0x54, 0x96, 0xe7, 0x16, 0x11, 0xe5, 0xab, 0x87, 0xd2, 0xa9, 0xcd, 0xd5,
        0x2e, 0x3a, 0x56, 0xa0, 0x22, 0x2b, 0x8a, 0x4f, 0x34, 0x0c, 0x88, 0x33, 0xe5, 0xe7, 0x88,
        0x1d, 0x31, 0x96, 0xc5, 0x90, 0xd6, 0xed, 0xa5, 0x9a, 0x5d, 0xe9, 0x35, 0xce, 0xb7, 0x0f,
        0x2d, 0x24, 0x0a, 0x69, 0x76, 0x6a, 0xfb, 0xaa, 0x8b, 0x7a, 0x27, 0x6b, 0x6d, 0xc2, 0xb3,
        0x2c, 0x6f, 0x73, 0x8a, 0xed, 0x27, 0x96, 0x8a, 0xe7, 0xec, 0xe3, 0x6c, 0xaa, 0x7b, 0x66,
        0xfc, 0x09, 0x2e, 0x16, 0x2a, 0xb3, 0xec, 0xcf, 0x0c, 0x3d, 0x2a, 0x18, 0x18, 0xb2, 0x7f,
        0xea, 0x6d, 0x56, 0xec, 0x35, 0x74, 0xdb, 0x1c, 0x78, 0xac, 0x4a, 0xd0, 0x64, 0x52, 0xe7,
        0x90, 0x52, 0xb9, 0x8c, 0x09, 0x63, 0x7c, 0xbd, 0xf2, 0xa9, 0xe5, 0x13, 0x57, 0x83,
    ];
    let conn = rusqlite::Connection::open(path).unwrap();
    let updated = conn
        .prepare_cached(
            "UPDATE saved_identities SET wrapped_key = ?1, sealed_payload = ?2, sealed_binding = ?3 WHERE name = 'portal'",
        )
        .unwrap()
        .execute((&wrapped, &payload, &binding))
        .unwrap();
    assert_eq!(updated, 1);
    drop(conn);

    let (sealed, _) = store
        .load_sealed("portal".to_owned(), now, None, false)
        .await
        .unwrap();
    let loaded = sealed.unwrap().open(&kek("vector-kek")).unwrap();
    assert_eq!(
        loaded.payload_plaintext.as_slice(),
        br#"{"cookies":[{"name":"sid","value":"fixture"}]}"#
    );
    assert_eq!(loaded.identity_seed, 42);
    assert_eq!(loaded.proxy_binding, None);
    assert_eq!(loaded.narrowing, None);
    let run_id = goodfetch_protocol::run::RunId::parse("portal").unwrap();
    let wrapped = crate::run_key::Wrapped::from_bytes(wrapped);
    assert!(matches!(
        crate::run_key::RunKey::unwrap(run_id, &wrapped, &kek("vector-kek")),
        Err(KeyError::DoesNotOpen)
    ));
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

    let locked_out = store_v1.locked_out();
    assert!(!*locked_out.borrow());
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
    assert!(locked_out.has_changed().unwrap());
    assert!(*locked_out.borrow());
    assert!(*store_v1.locked_out().borrow());
    assert!(!*store_v2.locked_out().borrow());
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

#[rstest]
#[case::empty(b"", 0, true)]
#[case::zero_limit(b"x", 0, false)]
#[case::exact_limit(b"abc", 3, true)]
#[case::one_byte_over(b"abcd", 3, false)]
#[case::largest_limit(b"abc", u64::MAX, true)]
#[tokio::test]
async fn import_reads_the_whole_file_or_refuses_it_at_the_byte_limit(
    #[case] bytes: &[u8],
    #[case] limit: u64,
    #[case] fits: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("import");
    std::fs::write(&path, bytes).unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let store = SavedIdentityStore::of(
        home.saved_identities(&version),
        home.saved_identities_lock(&version),
        &version,
        None,
        Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
    );
    let read = store
        .read_file_capped(path.display().to_string(), limit)
        .await;
    if fits {
        assert_eq!(read.unwrap(), bytes);
    } else {
        assert!(read.is_err());
    }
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

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn assert_no_plaintext_binding_leaks(
    root: &std::path::Path,
    seed: u64,
    cookie_canary: &str,
    sticky_canary: &str,
) {
    let seed_dec = seed.to_string();
    let seed_hex_lower = format!("{seed:016x}");
    let seed_hex_upper = format!("{seed:016X}");
    let little_endian = seed.to_le_bytes();
    let big_endian = seed.to_be_bytes();
    for entry in walk(root) {
        let bytes = std::fs::read(&entry).unwrap();
        for (label, needle) in [
            ("cookie canary", cookie_canary.as_bytes()),
            ("sticky_session canary", sticky_canary.as_bytes()),
            ("proxy provider", b"bright_data".as_slice()),
            ("proxy server", b"brd.superproxy.io".as_slice()),
            ("seed decimal", seed_dec.as_bytes()),
            ("seed hex lower", seed_hex_lower.as_bytes()),
            ("seed hex upper", seed_hex_upper.as_bytes()),
            ("seed LE bytes", little_endian.as_slice()),
            ("seed BE bytes", big_endian.as_slice()),
        ] {
            assert!(
                !contains_bytes(&bytes, needle),
                "{label} leaked in plaintext into {}",
                entry.display()
            );
        }
    }
}

#[tokio::test]
async fn identity_seed_proxy_binding_and_narrowing_are_encrypted_on_disk_and_redacted_in_debug() {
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
    let seed: u64 = 0x5eed_cafe_1234_9876;
    let cookie_canary = "c4n4ry-binding-cookie-7711";
    let sticky_canary = "stickycanary9f8e7d6c";
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let mut id = sample_identity("stealth-bound", cookie_canary);
    id.access_mode = "stealth".to_owned();
    id.identity_seed = seed;
    id.was_lent = true;
    id.proxy_binding = Some(SavedProxyBinding {
        server: Some("http://brd.superproxy.io:33335".to_owned()),
        provider: Some("bright_data".to_owned()),
        country: Some("DE".to_owned()),
        kind: Some(ProxyKind::Residential),
        sticky_session: Some(sticky_canary.to_owned()),
    });
    id.narrowing = Some(SavedIdentityNarrowing {
        os: vec!["linux".to_owned()],
        device: vec!["desktop".to_owned()],
        brand: vec!["chrome".to_owned()],
    });

    let seed_dec = seed.to_string();
    let seed_hex_lower = format!("{seed:016x}");
    let new_debug = format!("{id:?}");
    assert!(!new_debug.contains(&seed_dec), "{new_debug}");
    assert!(!new_debug.contains(&seed_hex_lower), "{new_debug}");
    assert!(!new_debug.contains(cookie_canary), "{new_debug}");
    assert!(!new_debug.contains(sticky_canary), "{new_debug}");

    let info = store
        .save(
            id,
            "secretfile:run-state-key".to_owned(),
            kek("binding-test-kek"),
            now,
            None,
        )
        .await
        .unwrap();
    assert!(info.proxy_bound);
    assert!(info.was_lent);

    assert_no_plaintext_binding_leaks(dir.path(), seed, cookie_canary, sticky_canary);

    // Schema must not carry plaintext `identity_seed` or `proxy_binding` columns.
    let conn = rusqlite::Connection::open(home.saved_identities(&version)).unwrap();
    let columns: Vec<String> = conn
        .prepare("PRAGMA table_info(saved_identities)")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(!columns.iter().any(|c| c == "identity_seed"), "{columns:?}");
    assert!(!columns.iter().any(|c| c == "proxy_binding"), "{columns:?}");
    assert!(columns.iter().any(|c| c == "proxy_bound"), "{columns:?}");
    assert!(columns.iter().any(|c| c == "sealed_binding"), "{columns:?}");
    drop(conn);

    let (sealed, _) = store
        .load_sealed("stealth-bound".to_owned(), now, None, false)
        .await
        .unwrap();
    let sealed = sealed.unwrap();
    let sealed_debug = format!("{sealed:?}");
    assert!(!sealed_debug.contains(&seed_dec), "{sealed_debug}");
    assert!(!sealed_debug.contains(cookie_canary), "{sealed_debug}");
    assert!(!sealed_debug.contains(sticky_canary), "{sealed_debug}");

    let loaded = sealed.open(&kek("binding-test-kek")).unwrap();
    let loaded_debug = format!("{loaded:?}");
    assert!(!loaded_debug.contains(&seed_dec), "{loaded_debug}");
    assert!(!loaded_debug.contains(&seed_hex_lower), "{loaded_debug}");
    assert!(!loaded_debug.contains(cookie_canary), "{loaded_debug}");
    assert!(!loaded_debug.contains(sticky_canary), "{loaded_debug}");

    assert_eq!(loaded.identity_seed, seed);
    assert_eq!(
        loaded
            .proxy_binding
            .as_ref()
            .and_then(|b| b.sticky_session.as_deref()),
        Some(sticky_canary)
    );
    assert_eq!(
        loaded.narrowing,
        Some(SavedIdentityNarrowing {
            os: vec!["linux".to_owned()],
            device: vec!["desktop".to_owned()],
            brand: vec!["chrome".to_owned()],
        })
    );
}

#[rstest]
#[case::access_mode_tampered(
    "UPDATE saved_identities SET access_mode = 'standard' WHERE name = 'bound'"
)]
#[case::was_lent_tampered("UPDATE saved_identities SET was_lent = 0 WHERE name = 'bound'")]
#[case::proxy_bound_tampered("UPDATE saved_identities SET proxy_bound = 0 WHERE name = 'bound'")]
#[case::machine_binding_cleared(
    "UPDATE saved_identities SET machine_binding = NULL WHERE name = 'bound'"
)]
#[case::machine_binding_modified(
    "UPDATE saved_identities SET machine_binding = 'machine-other' WHERE name = 'bound'"
)]
#[case::browser_family_tampered(
    "UPDATE saved_identities SET browser_family = 'firefox' WHERE name = 'bound'"
)]
#[case::user_agent_tampered(
    "UPDATE saved_identities SET user_agent = 'Spoofed/1.0' WHERE name = 'bound'"
)]
#[case::locale_tampered("UPDATE saved_identities SET locale = 'en-US' WHERE name = 'bound'")]
#[case::timezone_id_tampered(
    "UPDATE saved_identities SET timezone_id = 'UTC' WHERE name = 'bound'"
)]
#[case::swapped_payload_into_binding(
    "UPDATE saved_identities SET sealed_binding = sealed_payload WHERE name = 'bound'"
)]
#[tokio::test]
async fn tampering_binding_or_bound_plaintext_columns_refuses_to_open(#[case] sql: &str) {
    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let path = home.saved_identities(&version);
    let store = SavedIdentityStore::of(
        path.clone(),
        home.saved_identities_lock(&version),
        &version,
        None,
        Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
    );
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let mut id = sample_identity("bound", "tok");
    id.access_mode = "stealth".to_owned();
    id.was_lent = true;
    id.machine_binding = Some("machine-bound-1".to_owned());
    id.proxy_binding = Some(SavedProxyBinding {
        server: Some("http://proxy.test:8080".to_owned()),
        provider: None,
        country: None,
        kind: None,
        sticky_session: None,
    });
    store
        .save(id, "env:KEK".to_owned(), kek("tamper-kek"), now, None)
        .await
        .unwrap();

    let conn = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(conn.execute(sql, []).unwrap(), 1);
    drop(conn);

    let (sealed, _) = store
        .load_sealed("bound".to_owned(), now, None, false)
        .await
        .unwrap();
    assert!(matches!(
        sealed.unwrap().open(&kek("tamper-kek")),
        Err(KeyError::DoesNotOpen)
    ));
}

#[tokio::test]
async fn preserved_machine_binding_is_authenticated_and_last_used_at_stays_mutable_without_kek() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let path = home.saved_identities(&version);
    let store = SavedIdentityStore::of(
        path.clone(),
        home.saved_identities_lock(&version),
        &version,
        None,
        Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
    );
    let t1 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let t2 = t1 + Duration::from_secs(3600);
    let t3 = t2 + Duration::from_secs(3600);

    let mut initial = sample_identity("preserved", "tok1");
    initial.machine_binding = Some("machine-alpha".to_owned());
    store
        .save(initial, "env:KEK".to_owned(), kek("preserve-kek"), t1, None)
        .await
        .unwrap();

    // Re-saving with `machine_binding: None` and `preserve_existing_machine_binding: true`
    // must seal the preserved machine binding inside `sealed_binding`.
    let mut resaved = sample_identity("preserved", "tok2");
    resaved.machine_binding = None;
    resaved.preserve_existing_machine_binding = true;
    let info = store
        .save(resaved, "env:KEK".to_owned(), kek("preserve-kek"), t2, None)
        .await
        .unwrap();
    assert!(info.machine_bound);

    // Touching `last_used_at` without the KEK must still open cleanly.
    let (sealed, _) = store
        .load_sealed("preserved".to_owned(), t3, None, true)
        .await
        .unwrap();
    let loaded = sealed.unwrap().open(&kek("preserve-kek")).unwrap();
    assert_eq!(loaded.machine_binding.as_deref(), Some("machine-alpha"));
    assert_eq!(loaded.info.last_used_at, t3);

    // Clearing the preserved `machine_binding` in SQLite must fail closed.
    let conn = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        conn.execute(
            "UPDATE saved_identities SET machine_binding = NULL WHERE name = 'preserved'",
            []
        )
        .unwrap(),
        1
    );
    drop(conn);
    let (tampered, _) = store
        .load_sealed("preserved".to_owned(), t3, None, false)
        .await
        .unwrap();
    assert!(matches!(
        tampered.unwrap().open(&kek("preserve-kek")),
        Err(KeyError::DoesNotOpen)
    ));
}

#[tokio::test]
async fn flipping_a_bit_in_sealed_binding_refuses_to_open() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let path = home.saved_identities(&version);
    let store = SavedIdentityStore::of(
        path.clone(),
        home.saved_identities_lock(&version),
        &version,
        None,
        Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
    );
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    store
        .save(
            sample_identity("flip", "tok"),
            "env:KEK".to_owned(),
            kek("flip-kek"),
            now,
            None,
        )
        .await
        .unwrap();

    let conn = rusqlite::Connection::open(&path).unwrap();
    let mut sealed_binding: Vec<u8> = conn
        .query_row(
            "SELECT sealed_binding FROM saved_identities WHERE name = 'flip'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let last = sealed_binding.len() - 1;
    sealed_binding[last] ^= 0x01;
    conn.execute(
        "UPDATE saved_identities SET sealed_binding = ?1 WHERE name = 'flip'",
        [&sealed_binding],
    )
    .unwrap();
    drop(conn);

    let (sealed, _) = store
        .load_sealed("flip".to_owned(), now, None, false)
        .await
        .unwrap();
    assert!(matches!(
        sealed.unwrap().open(&kek("flip-kek")),
        Err(KeyError::DoesNotOpen)
    ));
}

#[test]
fn expiry_sweep_deletes_stale_identities_with_audit_record_on_clock_advance() {
    use crate::audit::AuditLog;
    use crate::clock::Clock;
    use crate::settings::{Settings, SettingsFiles};
    use goodfetch_protocol::audit::Actor;
    use goodfetch_protocol::catalog::Product;

    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let clock = Clock::paused(start);
        let settings = Settings::new(
            SettingsFiles::of(&home, &version),
            Product::Collie,
            owner.child(),
        );
        let audit = Arc::new(AuditLog::of(&home, None, Arc::new(owner.child())));
        let store = SavedIdentityStore::of(
            home.saved_identities(&version),
            home.saved_identities_lock(&version),
            &version,
            None,
            Arc::clone(&owner),
        )
        .with_settings(settings.clone());

        store.start_expiry_sweep(Arc::clone(&audit), settings, clock, &owner);
        clock.sleep(Duration::from_secs(1)).await;

        store
            .save(
                sample_identity("stale", "tok-stale"),
                "env:KEK".to_owned(),
                kek("sweep-kek"),
                clock.wall(),
                Some(Duration::from_hours(30 * 24)),
            )
            .await
            .unwrap();
        // Advance 20 days and save a fresher identity so only the first expires at day 31.
        clock.sleep(Duration::from_hours(20 * 24)).await;
        store
            .save(
                sample_identity("fresh", "tok-fresh"),
                "env:KEK".to_owned(),
                kek("sweep-kek"),
                clock.wall(),
                Some(Duration::from_hours(30 * 24)),
            )
            .await
            .unwrap();

        // Advance 11 more days (31 days after `stale`, 11 days after `fresh`):
        // the background sweep deletes `stale` on its own without `list()` being called.
        clock.sleep(Duration::from_hours(11 * 24)).await;

        assert!(!store.exists("stale").await.unwrap());
        assert!(store.exists("fresh").await.unwrap());

        let entries = audit.export().unwrap();
        let expired: Vec<_> = entries
            .iter()
            .filter(|item| item.entry.kind == "saved_identity_deleted")
            .collect();
        assert_eq!(expired.len(), 1, "{entries:?}");
        assert_eq!(expired[0].entry.actor, Actor::Engine);
        assert_eq!(expired[0].entry.details["name"], "stale");
        assert_eq!(expired[0].entry.details["reason"], "expired");

        owner.stop().await;
    });
}

#[rstest::rstest]
#[case::null("version = \"0.1\"\nclear = [\"saved_identity.max_unused_age\"]\n")]
#[case::broken("this is not valid toml [[[")]
fn expiry_sweep_keeps_identities_when_max_unused_age_is_null_or_config_broken(
    #[case] config_toml: &str,
) {
    use crate::audit::AuditLog;
    use crate::clock::Clock;
    use crate::settings::{Settings, SettingsFiles};
    use goodfetch_protocol::catalog::Product;

    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let files = SettingsFiles::of(&home, &version);
    std::fs::create_dir_all(files.user_configuration().parent().unwrap()).unwrap();
    std::fs::write(files.user_configuration(), config_toml).unwrap();
    let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let clock = Clock::paused(start);
        let settings = Settings::new(files, Product::Collie, owner.child());
        let audit = Arc::new(AuditLog::of(&home, None, Arc::new(owner.child())));
        let store = SavedIdentityStore::of(
            home.saved_identities(&version),
            home.saved_identities_lock(&version),
            &version,
            None,
            Arc::clone(&owner),
        )
        .with_settings(settings.clone());

        store
            .save(
                sample_identity("kept", "tok-kept"),
                "env:KEK".to_owned(),
                kek("sweep-kek"),
                clock.wall(),
                None,
            )
            .await
            .unwrap();

        store.start_expiry_sweep(Arc::clone(&audit), settings, clock, &owner);
        clock.sleep(Duration::from_hours(60 * 24)).await;

        assert!(
            store.exists("kept").await.unwrap(),
            "config must keep identity intact"
        );
        let entries = audit.export().unwrap();
        assert!(
            entries
                .iter()
                .all(|item| item.entry.kind != "saved_identity_deleted"),
            "config must write no saved_identity_deleted audit entry: {entries:?}"
        );

        owner.stop().await;
    });
}

#[test]
fn expiry_sweep_creates_no_store_file_when_unused_and_scales_short_cadence() {
    use crate::audit::AuditLog;
    use crate::clock::Clock;
    use crate::settings::{Settings, SettingsFiles};
    use goodfetch_protocol::catalog::Product;

    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let files = SettingsFiles::of(&home, &version);
    std::fs::create_dir_all(files.user_configuration().parent().unwrap()).unwrap();
    std::fs::write(
        files.user_configuration(),
        "version = \"0.1\"\n\n[settings]\nsaved_identity.max_unused_age = 60000\n",
    )
    .unwrap();
    let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let clock = Clock::paused(start);
        let settings = Settings::new(files, Product::Collie, owner.child());
        let audit = Arc::new(AuditLog::of(&home, None, Arc::new(owner.child())));
        let store_path = home.saved_identities(&version);
        let store = SavedIdentityStore::of(
            store_path.clone(),
            home.saved_identities_lock(&version),
            &version,
            None,
            Arc::clone(&owner),
        )
        .with_settings(settings.clone());

        store.start_expiry_sweep(Arc::clone(&audit), settings, clock, &owner);
        clock.sleep(Duration::from_secs(10)).await;
        assert!(
            !store_path.exists(),
            "sweep must not create saved-identities.sqlite when no identity was saved"
        );

        store
            .save(
                sample_identity("short-lived", "tok"),
                "env:KEK".to_owned(),
                kek("sweep-kek"),
                clock.wall(),
                Some(Duration::from_secs(60)),
            )
            .await
            .unwrap();

        // Advance 130 s (< 24 h): shortened 60 s cadence still sweeps it.
        clock.sleep(Duration::from_secs(130)).await;
        assert!(!store.exists("short-lived").await.unwrap());
        let entries = audit.export().unwrap();
        assert!(
            entries
                .iter()
                .any(|item| item.entry.kind == "saved_identity_deleted"
                    && item.entry.details["name"] == "short-lived"
                    && item.entry.details["reason"] == "expired"),
            "{entries:?}"
        );

        owner.stop().await;
    });
}

/// Unified fail-safe and Operator-authority enforcement (B4 / B7):
/// - Broken `configuration.toml` with no Operator policy lock/cap yields `None`
///   from `MachineSettings::saved_identity_max_unused_age()`, so neither the
///   background sweep nor on-demand `list()` expires identities.
/// - Operator policy `[lock]` or `[cap]` on `saved_identity.max_unused_age` is
///   still enforced by BOTH `MachineSettings::saved_identity_max_unused_age()`
///   and the background expiry sweep even when user `configuration.toml` adds
///   `clear = ["saved_identity.max_unused_age"]` or contains invalid TOML.
#[rstest]
#[case::operator_lock_vs_user_clear(
    "version = \"0.1\"\n\n[lock.saved_identity]\nmax_unused_age = 60000\n",
    "version = \"0.1\"\nclear = [\"saved_identity.max_unused_age\"]\n",
    Some(Duration::from_secs(60))
)]
#[case::operator_lock_vs_broken_user_toml(
    "version = \"0.1\"\n\n[lock.saved_identity]\nmax_unused_age = 60000\n",
    "this is broken toml [[[",
    Some(Duration::from_secs(60))
)]
#[case::operator_cap_vs_user_clear(
    "version = \"0.1\"\n\n[cap.saved_identity]\nmax_unused_age = 60000\n",
    "version = \"0.1\"\nclear = [\"saved_identity.max_unused_age\"]\n",
    Some(Duration::from_secs(60))
)]
#[case::no_policy_broken_user_toml_fails_safe("", "this is broken toml [[[", None)]
fn machine_settings_and_sweep_enforce_operator_bounds_and_fail_safe_on_broken_config(
    #[case] policy_toml: &str,
    #[case] user_toml: &str,
    #[case] expected_age: Option<Duration>,
) {
    use crate::audit::AuditLog;
    use crate::clock::Clock;
    use crate::settings::{Settings, SettingsFiles};
    use goodfetch_protocol::catalog::Product;

    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let files = SettingsFiles::of(&home, &version);
    std::fs::create_dir_all(files.user_configuration().parent().unwrap()).unwrap();
    if !policy_toml.is_empty() {
        std::fs::write(files.operator_policy(), policy_toml).unwrap();
    }
    std::fs::write(files.user_configuration(), user_toml).unwrap();
    let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let clock = Clock::paused(start);
        let settings = Settings::new(files, Product::Collie, owner.child());
        let audit = Arc::new(AuditLog::of(&home, None, Arc::new(owner.child())));
        let store = SavedIdentityStore::of(
            home.saved_identities(&version),
            home.saved_identities_lock(&version),
            &version,
            None,
            Arc::clone(&owner),
        )
        .with_settings(settings.clone());

        let snapshot = settings.snapshot().await;
        assert_eq!(snapshot.saved_identity_max_unused_age(), expected_age);

        store
            .save(
                sample_identity("acct", "tok"),
                "env:KEK".to_owned(),
                kek("policy-kek"),
                clock.wall(),
                expected_age,
            )
            .await
            .unwrap();

        store.start_expiry_sweep(Arc::clone(&audit), settings, clock, &owner);
        clock.sleep(Duration::from_secs(130)).await;

        if expected_age.is_some() {
            assert!(
                !store.exists("acct").await.unwrap(),
                "Operator lock/cap must still sweep expired identity despite user config error"
            );
            let entries = audit.export().unwrap();
            assert!(
                entries
                    .iter()
                    .any(|item| item.entry.kind == "saved_identity_deleted"
                        && item.entry.details["name"] == "acct"
                        && item.entry.details["reason"] == "expired"),
                "{entries:?}"
            );
        } else {
            // Even past 60 days, neither background sweep nor on-demand `list` deletes.
            clock.sleep(Duration::from_hours(60 * 24)).await;
            let (rows, expired) = store.list(clock.wall(), expected_age).await.unwrap();
            assert!(expired.is_empty(), "{expired:?}");
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].name, "acct");
        }

        owner.stop().await;
    });
}

/// Active-use pins prevent background sweep and on-demand reads from expiring
/// a Saved identity currently held by a live Session, and refreshing
/// `last_used_at` on release restarts its inactivity window (disp B5).
#[test]
fn active_saved_identity_pin_prevents_expiry_and_refreshes_last_used_on_release() {
    use crate::audit::AuditLog;
    use crate::clock::Clock;
    use crate::settings::{Settings, SettingsFiles};
    use goodfetch_protocol::catalog::Product;

    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let files = SettingsFiles::of(&home, &version);
    std::fs::create_dir_all(files.user_configuration().parent().unwrap()).unwrap();
    std::fs::write(
        files.user_configuration(),
        "version = \"0.1\"\n\n[settings]\nsaved_identity.max_unused_age = 60000\n",
    )
    .unwrap();
    let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let clock = Clock::paused(start);
        let settings = Settings::new(files, Product::Collie, owner.child());
        let audit = Arc::new(AuditLog::of(&home, None, Arc::new(owner.child())));
        let store = SavedIdentityStore::of(
            home.saved_identities(&version),
            home.saved_identities_lock(&version),
            &version,
            None,
            Arc::clone(&owner),
        )
        .with_settings(settings.clone());

        let max_age = Some(Duration::from_secs(60));
        store
            .save(
                sample_identity("active", "tok-active"),
                "env:KEK".to_owned(),
                kek("pin-kek"),
                clock.wall(),
                max_age,
            )
            .await
            .unwrap();
        store
            .save(
                sample_identity("idle", "tok-idle"),
                "env:KEK".to_owned(),
                kek("pin-kek"),
                clock.wall(),
                max_age,
            )
            .await
            .unwrap();

        // Simulate a live Session opening with `active` (atomic pin).
        let (loaded, expired) = store
            .load_sealed_for_session("active".to_owned(), clock.wall(), max_age)
            .await
            .unwrap();
        assert_eq!(expired, Vec::<String>::new());
        let (_sealed, pin) = loaded.expect("active identity loads");

        store.start_expiry_sweep(Arc::clone(&audit), settings, clock, &owner);

        // Advance well past 60s while `active` is pinned: `idle` expires, `active` stays.
        clock.sleep(Duration::from_secs(180)).await;
        assert!(!store.exists("idle").await.unwrap());
        assert!(store.exists("active").await.unwrap());
        let (listed, list_expired) = store.list(clock.wall(), max_age).await.unwrap();
        assert_eq!(list_expired, Vec::<String>::new());
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "active");

        // Release Session: refresh `last_used_at` BEFORE dropping the pin.
        store
            .touch_last_used("active".to_owned(), clock.wall())
            .await
            .unwrap();
        drop(pin);

        // 30s after release (< 60s), `active` is STILL alive (window restarted at release).
        clock.sleep(Duration::from_secs(30)).await;
        assert!(store.exists("active").await.unwrap());

        // 90s more (120s total after release >= 60s): now `active` expires cleanly.
        clock.sleep(Duration::from_secs(90)).await;
        assert!(!store.exists("active").await.unwrap());
        let entries = audit.export().unwrap();
        let deleted: Vec<&str> = entries
            .iter()
            .filter(|item| item.entry.kind == "saved_identity_deleted")
            .filter_map(|item| item.entry.details["name"].as_str())
            .collect();
        assert_eq!(deleted, vec!["idle", "active"], "{entries:?}");

        owner.stop().await;
    });
}

/// Group-member replicated `write_cached_file` wakes `sweep_periodically`
/// immediately without waiting for the previous 24 h cadence (NB5.1), and
/// shutting down the engine never drops Audit records for deleted identities
/// (disp B6).
#[test]
fn expiry_sweep_wakes_on_replicated_write_and_drains_audit_on_shutdown() {
    use crate::audit::AuditLog;
    use crate::clock::Clock;
    use crate::settings::{Settings, SettingsFiles};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::settings::SettingsLayer;

    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let files = SettingsFiles::of(&home, &version);
    let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let clock = Clock::paused(start);
        let settings = Settings::new(files, Product::Collie, owner.child());
        let audit = Arc::new(AuditLog::of(&home, None, Arc::new(owner.child())));
        let store = SavedIdentityStore::of(
            home.saved_identities(&version),
            home.saved_identities_lock(&version),
            &version,
            None,
            Arc::clone(&owner),
        )
        .with_settings(settings.clone());

        // Start sweep under default 30-day age (24h cadence).
        store.start_expiry_sweep(Arc::clone(&audit), settings.clone(), clock, &owner);
        clock.sleep(Duration::from_secs(1)).await;

        store
            .save(
                sample_identity("replicated", "tok-rep"),
                "env:KEK".to_owned(),
                kek("rep-kek"),
                clock.wall(),
                Some(Duration::from_hours(30 * 24)),
            )
            .await
            .unwrap();

        // Advance 2 minutes (still well under 24h cadence), then replicate a 60s age
        // via `write_cached_file` and immediately stop `owner` right after waking.
        clock.sleep(Duration::from_secs(120)).await;
        settings
            .write_cached_file(
                SettingsLayer::UserConfiguration,
                Some("version = \"0.1\"\n\n[settings]\nsaved_identity.max_unused_age = 60000\n".to_owned()),
            )
            .await
            .unwrap();
        // Let the woken sweep pass begin and immediately trigger shutdown:
        // `sweep_expired` must finish recording its Audit entry before exiting.
        tokio::task::yield_now().await;
        owner.stop().await;

        let still_exists = store.exists("replicated").await.unwrap();
        let entries = audit.export().unwrap();
        let expired_audits: Vec<_> = entries
            .iter()
            .filter(|item| {
                item.entry.kind == "saved_identity_deleted"
                    && item.entry.details["name"] == "replicated"
                    && item.entry.details["reason"] == "expired"
            })
            .collect();
        assert!(!still_exists, "replicated short age must wake sweep promptly");
        assert_eq!(
            expired_audits.len(),
            1,
            "deleted identity must always have its Audit record even on immediate shutdown: {entries:?}"
        );
    });
}

/// `touch_last_used` must not recreate `saved-identities.sqlite` if the store
/// file disappears between the existence check and the write transaction (`S3`).
#[test]
fn touch_last_used_does_not_recreate_removed_store_file() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let store_path = home.saved_identities(&version);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    goodfetch_test_support::runtime().block_on(async {
        let setup_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let setup_store = SavedIdentityStore::of(
            store_path.clone(),
            home.saved_identities_lock(&version),
            &version,
            None,
            Arc::clone(&setup_owner),
        );
        setup_store
            .save(
                sample_identity("vanished", "tok"),
                "env:KEK".to_owned(),
                kek("touch-kek"),
                now,
                None,
            )
            .await
            .unwrap();
        setup_owner.stop().await;

        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let store = SavedIdentityStore::of(
            store_path.clone(),
            home.saved_identities_lock(&version),
            &version,
            None,
            Arc::clone(&owner),
        );
        // Open and cache the reader connection before the file is unlinked,
        // leaving the writer unstarted so `touch_last_used` reaches `store.write`.
        assert!(store.exists("vanished").await.unwrap());
        std::fs::remove_file(&store_path).unwrap();
        assert!(!store_path.exists());

        store
            .touch_last_used("vanished".to_owned(), now + Duration::from_secs(10))
            .await
            .unwrap();
        assert!(
            !store_path.exists(),
            "touch_last_used must not create saved-identities.sqlite when absent on disk"
        );
        owner.stop().await;
    });
}

/// Real `Engine::run_attached` shutdown waits for an in-flight expiry sweep to
/// finish SQLite deletion, Response cache clearing, and Audit recording under
/// `BlockingPolicy::Threads` even when `ResponseCache` and `AuditLog` actors
/// start lazily during shutdown drain (`R2-2b`, `S2`).
#[test]
fn engine_attached_shutdown_drains_in_flight_expiry_sweep_cache_and_audit() {
    use bytes::Bytes;
    use goodfetch_counted_work::CountedWork;
    use goodfetch_protocol::audit::Actor;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_test_support::HeldVfs;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use crate::audit::AuditLog;
    use crate::clock::Clock;
    use crate::composition::Composition;
    use crate::engine::{Dependencies, Engine};
    use crate::engine_context::CALLER;
    use crate::entropy::Entropy;
    use crate::home::RunStateLocation;
    use crate::product::{Channel, Identity};
    use crate::response_cache::{
        CacheRequest, Keeper, Lookup, Partition, ResponseCache, ResponseHead,
    };
    use crate::run_state::RunStateOptions;
    use crate::settings::SettingsFiles;
    use crate::transport::{self, Network};

    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = ProductVersion::parse("1.0.0").unwrap();
    let identity = Identity {
        product: Product::Collie,
        product_version: version.clone(),
        channel: Channel::CratesIo,
    };
    let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let saved_at = start - Duration::from_secs(180);

    let files = SettingsFiles::of(&home, &version);
    std::fs::create_dir_all(files.user_configuration().parent().unwrap()).unwrap();
    std::fs::write(
        files.user_configuration(),
        "version = \"0.1\"\n\n[settings]\nsaved_identity.max_unused_age = 60000\n",
    )
    .unwrap();

    let request = CacheRequest::new(
        "GET",
        &"https://shop.test/account".parse().unwrap(),
        &[("cookie".to_owned(), "sid=1".to_owned())],
        Bytes::new(),
    );
    let part = Partition {
        person: CALLER.to_owned(),
        keeper: Some(Keeper::SavedIdentity("engine-drain".to_owned())),
        ..Partition::default()
    };

    // Populate SQLite + Response cache using a short-lived setup owner so the
    // engine under test starts with completely lazy ResponseCache and AuditLog actors.
    goodfetch_test_support::runtime().block_on(async {
        let setup_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let cache = ResponseCache::of(
            home.response_cache(&version),
            None,
            Arc::clone(&setup_owner),
            CountedWork::default(),
        );
        let store = SavedIdentityStore::of(
            home.saved_identities(&version),
            home.saved_identities_lock(&version),
            &version,
            None,
            Arc::clone(&setup_owner),
        )
        .with_response_cache(cache.clone(), CALLER);
        store
            .save(
                sample_identity("engine-drain", "tok-drain"),
                "env:KEK".to_owned(),
                kek("drain-kek"),
                saved_at,
                None,
            )
            .await
            .unwrap();
        let head = ResponseHead {
            status: 200,
            headers: vec![("cache-control".to_owned(), "max-age=3600".to_owned())],
        };
        assert!(
            cache
                .store(
                    &part,
                    &request,
                    &head,
                    Bytes::from_static(b"<html>secret</html>"),
                    None,
                    saved_at,
                )
                .await
        );
        setup_owner.stop().await;
    });

    // Hold `saved-identities.sqlite` through `HeldVfs` so startup's
    // `sweep_expired` pauses deterministically inside `prune_expired`.
    let vfs = HeldVfs::register();
    let held = vfs.hold_next(&home.saved_identities(&version));

    goodfetch_test_support::real_time_runtime().block_on(async {
        let engine = Engine::new(identity, &Composition::default()).unwrap();
        let clock = Clock::paused(start);
        let deps = Dependencies {
            environment: std::collections::BTreeMap::new(),
            keychain: crate::secrets::Keychain::absent(),
            home: home.clone(),
            clock,
            entropy: Entropy::seeded(0x1047),
            blocking: BlockingPolicy::Threads,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions {
                vfs: Some(vfs.name().to_owned()),
                ..RunStateOptions::default()
            },
            politeness: crate::politeness::PolitenessOptions::default(),
        };
        let (network, dialer) = transport::in_memory();
        let serve = engine.run_attached(Network::InMemory(network), deps);
        tokio::pin!(serve);

        let connect_and_eof = async {
            let (mut reader, mut writer) = dialer.connect().await.unwrap().split();
            assert!(
                held.reached().await,
                "startup expiry sweep must reach saved-identities.sqlite"
            );
            writer.shutdown().await.unwrap();
            drop(writer);
            // Wait for `rpc::serve` to observe EOF and drop its side of the
            // transport before `Engine::attached` enters `owner.stop()`.
            let mut buf = [0u8; 1];
            assert_eq!(
                reader.read(&mut buf).await.unwrap(),
                0,
                "engine must close attached transport on EOF before shutdown drain"
            );
        };
        tokio::select! {
            outcome = &mut serve => panic!(
                "Engine::run_attached must wait for in-flight expiry sweep before exiting: {outcome:?}"
            ),
            () = connect_and_eof => {}
        }
        // Pump the runtime while the VFS hold is active so `serve` enters
        // `owner.stop()` and prove it stays parked until `held.let_go()`.
        for _ in 0..8 {
            tokio::select! {
                biased;
                outcome = &mut serve => panic!(
                    "Engine::run_attached exited while HeldVfs still held expiry sweep: {outcome:?}"
                ),
                () = tokio::task::yield_now() => {}
            }
        }
        assert!(
            held.holding(),
            "HeldVfs must still hold saved-identities.sqlite during shutdown drain"
        );
        held.let_go();
        tokio::time::timeout(Duration::from_secs(10), serve)
            .await
            .expect("Engine::run_attached finishes once VFS hold releases")
            .unwrap();
    });

    // Verify all three side effects committed cleanly during shutdown drain.
    goodfetch_test_support::runtime().block_on(async {
        let verify_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let store = SavedIdentityStore::of(
            home.saved_identities(&version),
            home.saved_identities_lock(&version),
            &version,
            None,
            Arc::clone(&verify_owner),
        );
        assert!(
            !store.exists("engine-drain").await.unwrap(),
            "expired identity must be deleted from SQLite"
        );
        let cache = ResponseCache::of(
            home.response_cache(&version),
            None,
            Arc::clone(&verify_owner),
            CountedWork::default(),
        );
        assert!(
            matches!(cache.lookup(&part, &request, start).await, Lookup::Miss),
            "expired identity Response cache partition must be cleared during shutdown drain"
        );
        let audit = AuditLog::of(&home, None, Arc::clone(&verify_owner));
        let entries = audit.export().unwrap();
        let expired: Vec<_> = entries
            .iter()
            .filter(|item| {
                item.entry.kind == "saved_identity_deleted"
                    && item.entry.actor == Actor::Engine
                    && item.entry.details["name"] == "engine-drain"
                    && item.entry.details["reason"] == "expired"
            })
            .collect();
        assert_eq!(
            expired.len(),
            1,
            "expired identity Audit entry must be recorded during shutdown drain: {entries:?}"
        );
        verify_owner.stop().await;
    });
}

/// Ordered shutdown drain (`stop_parts_in_order`) lets an in-flight expiry
/// sweep finish SQLite deletion, Response cache clearing, and Audit recording
/// under `BlockingPolicy::Threads` for BOTH lazy (`prewarmed = false`) and
/// pre-warmed (`prewarmed = true`) `ResponseCache` / `AuditLog` actors, and
/// closes both actors once `owner.stop()` returns (`R2-2b`, `S2`).
#[rstest]
#[case::lazy(false)]
#[case::prewarmed(true)]
fn expiry_sweep_shutdown_drains_cache_and_audit_for_lazy_and_prewarmed_actors(
    #[case] prewarmed: bool,
) {
    use bytes::Bytes;
    use goodfetch_counted_work::CountedWork;
    use goodfetch_protocol::audit::Actor;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::page::identity::SAVED_IDENTITY_DELETED;
    use goodfetch_test_support::HeldVfs;
    use serde_json::json;

    use crate::audit::{AuditLog, Origin};
    use crate::clock::Clock;
    use crate::engine::stop_parts_in_order;
    use crate::engine_context::CALLER;
    use crate::response_cache::{
        CacheRequest, Keeper, Lookup, Partition, ResponseCache, ResponseHead,
    };
    use crate::settings::{Settings, SettingsFiles};

    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let version = product(1, 0);
    let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let saved_at = start - Duration::from_secs(180);

    let files = SettingsFiles::of(&home, &version);
    std::fs::create_dir_all(files.user_configuration().parent().unwrap()).unwrap();
    std::fs::write(
        files.user_configuration(),
        "version = \"0.1\"\n\n[settings]\nsaved_identity.max_unused_age = 60000\n",
    )
    .unwrap();

    let request = CacheRequest::new(
        "GET",
        &"https://shop.test/account".parse().unwrap(),
        &[("cookie".to_owned(), "sid=1".to_owned())],
        Bytes::new(),
    );
    let part = Partition {
        person: CALLER.to_owned(),
        keeper: Some(Keeper::SavedIdentity("drain-target".to_owned())),
        ..Partition::default()
    };
    let head = ResponseHead {
        status: 200,
        headers: vec![("cache-control".to_owned(), "max-age=3600".to_owned())],
    };

    // Populate on-disk SQLite and ResponseCache with a setup owner that stops
    // before the test's own actors are constructed.
    goodfetch_test_support::runtime().block_on(async {
        let setup_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let cache = ResponseCache::of(
            home.response_cache(&version),
            None,
            Arc::clone(&setup_owner),
            CountedWork::default(),
        );
        let store = SavedIdentityStore::of(
            home.saved_identities(&version),
            home.saved_identities_lock(&version),
            &version,
            None,
            Arc::clone(&setup_owner),
        )
        .with_response_cache(cache.clone(), CALLER);
        store
            .save(
                sample_identity("drain-target", "tok-drain"),
                "env:KEK".to_owned(),
                kek("drain-kek"),
                saved_at,
                None,
            )
            .await
            .unwrap();
        assert!(
            cache
                .store(
                    &part,
                    &request,
                    &head,
                    Bytes::from_static(b"<html>secret</html>"),
                    None,
                    saved_at,
                )
                .await
        );
        setup_owner.stop().await;
    });

    // Hold `saved-identities.sqlite` through `HeldVfs` so `sweep_expired`
    // pauses deterministically mid-pass while `owner.stop()` begins.
    let vfs = HeldVfs::register();
    let held = vfs.hold_next(&home.saved_identities(&version));

    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let clock = Clock::paused(start);
        let settings = Settings::new(files, Product::Collie, owner.part("settings"));
        let connections = Arc::new(owner.part("engine's store connections"));
        let audit_owner = Arc::new(owner.part("Audit log"));
        let maintenance = Arc::new(owner.part("store maintenance"));
        let refusals_owner = Arc::new(owner.part("listener refusals"));

        let cache = ResponseCache::of(
            home.response_cache(&version),
            None,
            Arc::clone(&connections),
            CountedWork::default(),
        )
        .with_settings(settings.clone());
        let store = SavedIdentityStore::of(
            home.saved_identities(&version),
            home.saved_identities_lock(&version),
            &version,
            Some(vfs.name().to_owned()),
            Arc::clone(&connections),
        )
        .with_settings(settings.clone())
        .with_response_cache(cache.clone(), CALLER);
        let audit = Arc::new(AuditLog::of(&home, None, Arc::clone(&audit_owner)));

        let origin = Origin {
            actor: Actor::Engine,
            surface: None,
            layer: None,
            run_id: None,
        };
        if prewarmed {
            // Start both ResponseCache and AuditLog writer actors before sweep/shutdown.
            let warmup_part = Partition {
                person: CALLER.to_owned(),
                keeper: None,
                ..Partition::default()
            };
            let warmup_req = CacheRequest::new(
                "GET",
                &"https://shop.test/public".parse().unwrap(),
                &[],
                Bytes::new(),
            );
            assert!(
                cache
                    .store(
                        &warmup_part,
                        &warmup_req,
                        &head,
                        Bytes::from_static(b"ok"),
                        None,
                        saved_at,
                    )
                    .await
            );
            audit
                .record(
                    &origin,
                    &SAVED_IDENTITY_DELETED,
                    json!({ "name": "prewarm-probe", "reason": "manual" }),
                    clock.timestamp(),
                )
                .await
                .unwrap();
        }

        // Preload settings snapshot so startup sweep immediately enters `prune_expired`.
        let _ = settings.snapshot().await;
        stop_parts_in_order(
            &owner,
            [
                Arc::clone(&maintenance),
                refusals_owner,
                Arc::clone(&connections),
                Arc::clone(&audit_owner),
            ],
        );
        store.start_expiry_sweep(Arc::clone(&audit), settings, clock, &maintenance);

        assert!(
            held.reached().await,
            "expiry sweep must reach saved-identities.sqlite"
        );

        let stop = owner.stop();
        tokio::pin!(stop);
        let maintenance_cancelling = maintenance.token().cancelled();
        let stopped_early = tokio::select! {
            () = &mut stop => true,
            () = maintenance_cancelling => false,
        };
        assert!(
            !stopped_early,
            "owner.stop() must wait for in-flight sweep_expired before closing actors"
        );
        assert!(
            held.holding(),
            "HeldVfs must still hold saved-identities.sqlite while owner.stop() waits"
        );
        assert!(
            !connections.is_closing(),
            "store connections must stay open while maintenance drains"
        );
        assert!(
            !audit_owner.is_closing(),
            "AuditLog must stay open while maintenance drains"
        );
        held.let_go();
        tokio::time::timeout(Duration::from_secs(10), stop)
            .await
            .expect("owner.stop() completes once VFS hold releases");

        // After `owner.stop()` returns, both AuditLog and ResponseCache actors must be closed.
        assert!(
            audit
                .record(
                    &origin,
                    &SAVED_IDENTITY_DELETED,
                    json!({ "name": "after-stop", "reason": "expired" }),
                    clock.timestamp(),
                )
                .await
                .is_err(),
            "AuditLog actor must be closed after owner.stop()"
        );
        assert!(
            cache
                .forget_saved_identity("after-stop", Some(CALLER))
                .await
                .is_err(),
            "ResponseCache actor must be closed after owner.stop()"
        );
    });

    // Verify SQLite deletion, ResponseCache clearing, and Audit recording all committed.
    goodfetch_test_support::runtime().block_on(async {
        let verify_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let store = SavedIdentityStore::of(
            home.saved_identities(&version),
            home.saved_identities_lock(&version),
            &version,
            None,
            Arc::clone(&verify_owner),
        );
        assert!(
            !store.exists("drain-target").await.unwrap(),
            "expired identity must be deleted from SQLite (prewarmed={prewarmed})"
        );
        let cache = ResponseCache::of(
            home.response_cache(&version),
            None,
            Arc::clone(&verify_owner),
            CountedWork::default(),
        );
        assert!(
            matches!(cache.lookup(&part, &request, start).await, Lookup::Miss),
            "Response cache partition must be cleared (prewarmed={prewarmed})"
        );
        let audit = AuditLog::of(&home, None, Arc::clone(&verify_owner));
        let entries = audit.export().unwrap();
        let expired: Vec<_> = entries
            .iter()
            .filter(|item| {
                item.entry.kind == "saved_identity_deleted"
                    && item.entry.actor == Actor::Engine
                    && item.entry.details["name"] == "drain-target"
                    && item.entry.details["reason"] == "expired"
            })
            .collect();
        assert_eq!(
            expired.len(),
            1,
            "Audit entry must be recorded (prewarmed={prewarmed}): {entries:?}"
        );
        verify_owner.stop().await;
    });
}
