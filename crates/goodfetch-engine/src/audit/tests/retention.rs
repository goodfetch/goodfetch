//! `audit.retention`'s pruning through the Audit log's interface (spec
//! #564's seam; ADRs 0016 and 0067): the entries older than the retention
//! give way, from the log's beginning only, to an anchor that carries the
//! last pruned hash, and a pruning record chained at the tail names it; the
//! rest verifies intact from the anchor, in the store and in its export,
//! and tampering with the anchor or with an entry after it is still
//! reported, as property tests.

use std::time::Duration;

use goodfetch_protocol::audit::{AuditVerified, ExportedAuditEntry, SECRET_REFERENCE_USED};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_test_support::TestEnv;
use jiff::{SignedDuration, Timestamp};
use proptest::prelude::*;
use rusqlite::params;
use serde_json::{Value, json};

use super::export::{joined, jsonl};
use super::{at, broken, log, now, origin, tamper};
use crate::audit::{AuditLog, verify_exported};
use crate::clock::Clock;
use crate::home::Home;
use crate::settings::{Settings, SettingsFiles};
use crate::tasks::{BlockingPolicy, TaskOwner};

/// One day, the retention the tests prune with.
const DAY: Duration = Duration::from_hours(24);

/// Ten days before [`now`], older than a day's retention.
fn long_ago() -> Timestamp {
    now() - SignedDuration::from_hours(240)
}

/// A log of `old` entries recorded ten days ago, then `new` recorded now.
async fn aged(env: &TestEnv, old: u64, new: u64) -> AuditLog {
    let log = log(env);
    for index in 1..=old + new {
        let time = if index <= old { long_ago() } else { now() };
        log.record(
            &origin(),
            &SECRET_REFERENCE_USED,
            json!({ "reference": format!("env:SECRET_{index}"), "domain": "example.com" }),
            time,
        )
        .await
        .unwrap();
    }
    log
}

fn intact(entries: u64) -> AuditVerified {
    AuditVerified {
        intact: true,
        entries,
        first_broken: None,
    }
}

/// How many entries are old and how many new, at least one of each.
fn old_and_new() -> impl Strategy<Value = (u64, u64)> {
    (1..=5_u64, 1..=4_u64)
}

/// The JSON of an exported line, without its hash.
fn without_hash(entry: &ExportedAuditEntry) -> Value {
    let mut value = serde_json::to_value(&entry.entry).unwrap();
    value.as_object_mut().unwrap().remove("hash");
    value
}

/// The hash of an exported line.
fn hash_of(entries: &[ExportedAuditEntry], sequence: u64) -> String {
    entries
        .iter()
        .find(|entry| entry.entry.sequence == sequence)
        .unwrap()
        .hash
        .clone()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    /// The entries after the last old one stay as they were, behind the
    /// anchor, and the pruning record follows them.
    /// Covers: `story:4-72`, `setting:audit.retention`
    #[test]
    fn pruning_leaves_an_anchor_then_the_newer_entries_as_they_were((old, new) in old_and_new()) {
        let env = TestEnv::in_memory();
        let runtime = goodfetch_test_support::runtime();
        let log = runtime.block_on(aged(&env, old, new));
        let before = log.export().unwrap();
        let last_pruned = hash_of(&before, old);

        runtime.block_on(log.prune(DAY, Some(SettingsLayer::UserConfiguration), now())).unwrap();

        let after = log.export().unwrap();
        let kept: Vec<&ExportedAuditEntry> = before.iter().skip(usize::try_from(old).unwrap()).collect();
        prop_assert_eq!(
            (
                without_hash(&after[0]),
                after[0].hash.clone(),
                after[1..after.len() - 1].iter().collect::<Vec<_>>(),
                without_hash(&after[after.len() - 1]),
            ),
            (
                json!({
                    "sequence": old,
                    "time": "2026-01-05T09:00:00Z",
                    "kind": "audit_log_anchor",
                    "actor": { "kind": "engine" },
                    "layer": "user_configuration",
                    "details": { "last_pruned_hash": last_pruned },
                }),
                last_pruned.clone(),
                kept,
                json!({
                    "sequence": old + new + 1,
                    "time": "2026-01-05T09:00:00Z",
                    "kind": "audit_log_pruned",
                    "actor": { "kind": "engine" },
                    "layer": "user_configuration",
                    "details": {
                        "through_sequence": old,
                        "last_pruned_hash": last_pruned,
                        "retention": 86_400_000,
                    },
                }),
            )
        );
    }

    /// The positive control: a pruned log verifies intact from its anchor,
    /// in the store and in its export.
    /// Covers: `story:4-72`, `setting:audit.retention`
    #[test]
    fn a_pruned_log_verifies_intact_from_its_anchor((old, new) in old_and_new()) {
        let env = TestEnv::in_memory();
        let runtime = goodfetch_test_support::runtime();
        let log = runtime.block_on(aged(&env, old, new));

        runtime.block_on(log.prune(DAY, None, now())).unwrap();

        let exported = joined(&jsonl(&log.export().unwrap()));
        prop_assert_eq!(
            (log.verify().unwrap(), verify_exported(&exported)),
            (intact(new + 2), intact(new + 2))
        );
    }

    /// Covers: `story:4-72`
    #[test]
    fn an_edited_entry_after_the_anchor_is_reported_at_its_sequence((old, new) in old_and_new()) {
        let env = TestEnv::in_memory();
        let runtime = goodfetch_test_support::runtime();
        let log = runtime.block_on(aged(&env, old, new));
        runtime.block_on(log.prune(DAY, None, now())).unwrap();
        let edited = old + new;
        tamper(&log)
            .execute(
                "UPDATE entries SET entry = replace(entry, 'example.com', 'example.org') WHERE sequence = ?1",
                [at(edited)],
            )
            .unwrap();

        prop_assert_eq!(log.verify().unwrap(), broken(new + 2, edited));
    }

    /// An anchor whose text was rewritten, as its time, no longer matches
    /// the pruning record that names it.
    /// Covers: `story:4-72`
    #[test]
    fn an_edited_anchor_is_reported_at_its_sequence((old, new) in old_and_new()) {
        let env = TestEnv::in_memory();
        let runtime = goodfetch_test_support::runtime();
        let log = runtime.block_on(aged(&env, old, new));
        runtime.block_on(log.prune(DAY, None, now())).unwrap();
        tamper(&log)
            .execute(
                "UPDATE entries SET entry = replace(entry, '2026-01-05', '2025-01-05') WHERE sequence = ?1",
                [at(old)],
            )
            .unwrap();

        prop_assert_eq!(log.verify().unwrap(), broken(new + 2, old));
    }

    /// An anchor moved past an entry, as one who deletes the oldest kept
    /// entry would leave it, is reported at its new place: the pruning
    /// record names the anchor it left.
    /// Covers: `story:4-72`
    #[test]
    fn an_anchor_moved_past_an_entry_is_reported_at_its_sequence((old, new) in old_and_new()) {
        let env = TestEnv::in_memory();
        let runtime = goodfetch_test_support::runtime();
        let log = runtime.block_on(aged(&env, old, new));
        runtime.block_on(log.prune(DAY, None, now())).unwrap();
        let exported = log.export().unwrap();
        let moved = old + 1;
        let hash = hash_of(&exported, moved);
        let mut anchor = without_hash(&exported[0]);
        anchor["sequence"] = json!(moved);
        anchor["details"]["last_pruned_hash"] = json!(hash);
        let connection = tamper(&log);
        connection
            .execute("DELETE FROM entries WHERE sequence <= ?1", [at(moved)])
            .unwrap();
        connection
            .execute(
                "INSERT INTO entries (sequence, entry, hash) VALUES (?1, ?2, ?3)",
                params![at(moved), serde_json_canonicalizer::to_string(&anchor).unwrap(), hash],
            )
            .unwrap();

        prop_assert_eq!(log.verify().unwrap(), broken(new + 1, moved));
    }

    /// An anchor whose hash was rewritten breaks the chain at the entry
    /// after it.
    /// Covers: `story:4-72`
    #[test]
    fn an_anchor_with_another_hash_is_reported((old, new) in old_and_new()) {
        let env = TestEnv::in_memory();
        let runtime = goodfetch_test_support::runtime();
        let log = runtime.block_on(aged(&env, old, new));
        runtime.block_on(log.prune(DAY, None, now())).unwrap();
        let other = "0".repeat(64);
        tamper(&log)
            .execute(
                "UPDATE entries SET hash = ?2, entry = json_set(entry, '$.details.last_pruned_hash', ?2) WHERE sequence = ?1",
                params![at(old), other],
            )
            .unwrap();

        prop_assert_eq!(log.verify().unwrap(), broken(new + 2, old + 1));
    }
}

/// An edited anchor shows in an export as in the store.
/// Covers: `story:4-72`
#[tokio::test]
async fn an_edited_anchor_in_an_export_is_reported_at_its_sequence() {
    let env = TestEnv::in_memory();
    let log = aged(&env, 2, 2).await;
    log.prune(DAY, None, now()).await.unwrap();
    let mut lines = jsonl(&log.export().unwrap());
    lines[0] = lines[0].replace("2026-01-05", "2025-01-05");

    assert_eq!(verify_exported(&joined(&lines)), broken(4, 2));
}

/// Covers: `story:4-72`, `setting:audit.retention`
#[tokio::test]
async fn a_log_with_nothing_older_than_its_retention_is_not_pruned() {
    let env = TestEnv::in_memory();
    let log = aged(&env, 0, 3).await;
    let before = log.export().unwrap();

    let pruned = log.prune(DAY, None, now()).await.unwrap();

    assert_eq!((pruned, log.export().unwrap()), (None, before));
}

/// A second pruning replaces the first's anchor, and the log still
/// verifies from the new one.
/// Covers: `story:4-72`, `setting:audit.retention`
#[tokio::test]
async fn a_second_pruning_moves_the_anchor_and_the_log_verifies_from_it() {
    let env = TestEnv::in_memory();
    let log = aged(&env, 2, 1).await;
    log.prune(DAY, None, now()).await.unwrap();
    let later = now() + SignedDuration::from_hours(48);
    log.record(&origin(), &SECRET_REFERENCE_USED, json!({}), later)
        .await
        .unwrap();

    log.prune(DAY, None, later).await.unwrap();

    let exported = log.export().unwrap();
    assert_eq!(
        (
            exported
                .iter()
                .map(|entry| (entry.entry.sequence, entry.entry.kind.clone()))
                .collect::<Vec<_>>(),
            log.verify().unwrap()
        ),
        (
            vec![
                (4, "audit_log_anchor".to_owned()),
                (5, "secret_reference_used".to_owned()),
                (6, "audit_log_pruned".to_owned()),
            ],
            intact(3)
        )
    );
}

/// The machine's settings files of `env`, its user configuration setting
/// `audit.retention` to `retention` when there is one.
fn retaining(env: &TestEnv, retention: Option<Duration>) -> SettingsFiles {
    let files = SettingsFiles::of(
        &Home::new(env.home().to_path_buf()),
        &ProductVersion::parse("1.4.0").unwrap(),
    );
    if let Some(retention) = retention {
        configure(
            &files,
            &format!(
                "version = \"0.1\"\n\n[settings]\naudit.retention = {}\n",
                retention.as_millis()
            ),
        );
    }
    files
}

/// Writes `configuration` as the user configuration of `files`.
fn configure(files: &SettingsFiles, configuration: &str) {
    std::fs::create_dir_all(files.user_configuration().parent().unwrap()).unwrap();
    std::fs::write(files.user_configuration(), configuration).unwrap();
}

/// The sequence and kind of each of `log`'s entries, in order.
fn entries(log: &AuditLog) -> Vec<(u64, String)> {
    log.export()
        .unwrap()
        .into_iter()
        .map(|entry| (entry.entry.sequence, entry.entry.kind))
        .collect()
}

/// `(sequence, kind)` pairs, the kinds written short.
fn listed(entries: &[(u64, &str)]) -> Vec<(u64, String)> {
    entries
        .iter()
        .map(|(sequence, kind)| (*sequence, (*kind).to_owned()))
        .collect()
}

/// The log prunes as the engine starts and then once a day on its Clock,
/// never at an append (ADR 0140): an old entry goes at start, one that grew
/// old goes a day later, each time behind an anchor and with a pruning
/// record, the log verifying intact from its anchor; a tail cut off after
/// the day's pass is still reported, at the anchor only the cut-off
/// pruning record named.
/// Covers: `story:4-72`, `setting:audit.retention`
#[test]
fn the_log_prunes_as_the_engine_starts_then_once_a_day_never_at_an_append() {
    let env = TestEnv::in_memory();
    let files = retaining(&env, Some(DAY));

    let (log, [at_start, appended, a_day_later]) =
        goodfetch_test_support::runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let clock = Clock::paused(now().into());
            let log = aged(&env, 2, 0).await;
            let half_a_day_ago = now() - SignedDuration::from_hours(12);
            log.record(&origin(), &SECRET_REFERENCE_USED, json!({}), half_a_day_ago)
                .await
                .unwrap();
            let log = log.retained_under(Settings::new(files, Product::Collie, owner.child()));

            log.start_pruning(clock, &owner);
            tokio::time::sleep(Duration::from_secs(1)).await;
            let at_start = entries(&log);
            // The entry of half a day ago is past the retention now, so an
            // append that pruned would take it.
            tokio::time::sleep(Duration::from_hours(13)).await;
            log.record(
                &origin(),
                &SECRET_REFERENCE_USED,
                json!({}),
                clock.timestamp(),
            )
            .await
            .unwrap();
            let appended = entries(&log);
            tokio::time::sleep(DAY).await;
            let a_day_later = entries(&log);
            owner.stop().await;
            (log, [at_start, appended, a_day_later])
        });
    let verified = log.verify().unwrap();
    tamper(&log)
        .execute("DELETE FROM entries WHERE sequence >= ?1", [at(5)])
        .unwrap();

    assert_eq!(
        (
            at_start,
            appended,
            a_day_later,
            verified,
            log.verify().unwrap()
        ),
        (
            listed(&[
                (2, "audit_log_anchor"),
                (3, "secret_reference_used"),
                (4, "audit_log_pruned"),
            ]),
            listed(&[
                (2, "audit_log_anchor"),
                (3, "secret_reference_used"),
                (4, "audit_log_pruned"),
                (5, "secret_reference_used"),
            ]),
            listed(&[
                (3, "audit_log_anchor"),
                (4, "audit_log_pruned"),
                (5, "secret_reference_used"),
                (6, "audit_log_pruned"),
            ]),
            intact(4),
            broken(2, 3),
        )
    );
}

/// Settings files the machine's layers cannot be read from say nothing of
/// the log: a pass under them prunes nothing, entries older than any
/// retention included, and the next append is recorded.
/// Covers: `story:4-72`, `setting:audit.retention`
#[rstest::rstest]
#[case::a_typo_in_user_configuration(None, "version = \"0.1\"\n\n[settings\n")]
#[case::a_lock_on_a_key_user_configuration_sets(
    Some("version = \"0.1\"\n\n[lock.timeout]\nnavigation = 10000\n"),
    "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 2000\n"
)]
fn a_pass_under_settings_that_cannot_be_read_prunes_nothing(
    #[case] policy: Option<&str>,
    #[case] configuration: &str,
) {
    let env = TestEnv::in_memory();
    let files = retaining(&env, None);
    configure(&files, configuration);
    if let Some(policy) = policy {
        std::fs::write(files.operator_policy(), policy).unwrap();
    }

    let kept = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let clock = Clock::paused(now().into());
        let log = aged(&env, 2, 0).await.retained_under(Settings::new(
            files,
            Product::Collie,
            owner.child(),
        ));
        log.start_pruning(clock, &owner);
        tokio::time::sleep(Duration::from_secs(1)).await;
        log.record(&origin(), &SECRET_REFERENCE_USED, json!({}), now())
            .await
            .unwrap();
        owner.stop().await;
        entries(&log)
    });

    assert_eq!(
        kept,
        listed(&[
            (1, "secret_reference_used"),
            (2, "secret_reference_used"),
            (3, "secret_reference_used"),
        ])
    );
}

/// Each pass prunes by the `audit.retention` of the engine's snapshot of
/// the machine's settings, which reads no file per pass: a hand edit
/// setting it is not seen by the next day's pass, and the engine's own
/// write of it, which refreshes the snapshot, is by the pass after
/// (ADR 0140).
/// Covers: `story:4-72`, `setting:audit.retention`
#[test]
fn a_pass_prunes_by_the_engines_own_write_of_the_retention_not_by_a_hand_edit() {
    let env = TestEnv::in_memory();
    let files = retaining(&env, None);

    let [at_start, edited, written] = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let clock = Clock::paused(now().into());
        let settings = Settings::new(files.clone(), Product::Collie, owner.child());
        let log = aged(&env, 2, 0).await.retained_under(settings.clone());
        log.start_pruning(clock, &owner);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let at_start = kinds(&log);
        configure(
            &files,
            &format!(
                "version = \"0.1\"\n\n[settings]\naudit.retention = {}\n",
                DAY.as_millis()
            ),
        );
        tokio::time::sleep(DAY).await;
        let edited = kinds(&log);
        settings.refresh().await;
        tokio::time::sleep(DAY).await;
        let written = kinds(&log);
        owner.stop().await;
        [at_start, edited, written]
    });

    let pruned = |kinds: &[String]| {
        kinds
            .iter()
            .filter(|kind| *kind == "audit_log_pruned")
            .count()
    };
    assert_eq!(
        (pruned(&at_start), pruned(&edited), pruned(&written)),
        (0, 0, 1),
        "{written:?}"
    );
}

#[test]
fn short_audit_retention_scales_pruning_cadence_down() {
    let env = TestEnv::in_memory();
    let short = Duration::from_secs(60);
    let files = retaining(&env, Some(short));

    let pruned_after = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let clock = Clock::paused(now().into());
        let settings = Settings::new(files, Product::Collie, owner.child());
        let log = log(&env).retained_under(settings);
        log.start_pruning(clock, &owner);
        tokio::time::sleep(Duration::from_secs(1)).await;
        log.record(
            &origin(),
            &SECRET_REFERENCE_USED,
            json!({ "reference": "env:SHORT_RETENTION", "domain": "example.com" }),
            now(),
        )
        .await
        .unwrap();
        // Advance far less than 24 h; the shortened 60 s cadence still prunes it.
        tokio::time::sleep(Duration::from_secs(130)).await;
        let result = kinds(&log);
        owner.stop().await;
        result
    });

    assert!(
        pruned_after.iter().any(|kind| kind == "audit_log_pruned"),
        "expected shortened retention cadence to prune within 130 s, got {pruned_after:?}"
    );
}

/// Seven-day `audit.retention` prunes at startup and at least daily under both
/// 30-day and 60-day `browser_cache.max_unused_age` values: cache age never
/// stretches the Audit retention schedule beyond 24 h (#4945).
/// Covers: `story:4-72`, `setting:audit.retention`, `setting:browser_cache.max_unused_age`
#[rstest::rstest]
#[case::thirty_day_cache(Duration::from_hours(30 * 24))]
#[case::sixty_day_cache(Duration::from_hours(60 * 24))]
fn seven_day_retention_prunes_daily_independently_of_browser_cache_age(
    #[case] cache_max_unused_age: Duration,
) {
    let env = TestEnv::in_memory();
    let seven_days = Duration::from_hours(7 * 24);
    let files = retaining(&env, None);
    configure(
        &files,
        &format!(
            "version = \"0.1\"\n\n[settings.audit]\nretention = {}\n\n[settings.browser_cache]\nmax_unused_age = {}\n",
            seven_days.as_millis(),
            cache_max_unused_age.as_millis()
        ),
    );

    let (at_start, after_one_day) = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let clock = Clock::paused(now().into());
        let log = log(&env);
        // Entry 1: already 8 days old -> pruned at startup.
        log.record(
            &origin(),
            &SECRET_REFERENCE_USED,
            json!({ "reference": "env:EIGHT_DAYS_OLD" }),
            now() - SignedDuration::from_hours(8 * 24),
        )
        .await
        .unwrap();
        // Entry 2: 6.5 days old at startup -> expires 12 hours later, so a
        // daily (24 h) pass prunes it within 25 h; a 48 h pass would miss it.
        log.record(
            &origin(),
            &SECRET_REFERENCE_USED,
            json!({ "reference": "env:SIX_AND_HALF_DAYS_OLD" }),
            now() - SignedDuration::from_hours(6 * 24 + 12),
        )
        .await
        .unwrap();
        let settings = Settings::new(files, Product::Collie, owner.child());
        let log = log.retained_under(settings);

        log.start_pruning(clock, &owner);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let at_start = entries(&log);

        // Advance 25 hours: a daily pass must have fired and pruned entry 2.
        tokio::time::sleep(Duration::from_hours(25)).await;
        let after_one_day = entries(&log);
        owner.stop().await;
        (at_start, after_one_day)
    });

    assert_eq!(
        at_start,
        listed(&[
            (1, "audit_log_anchor"),
            (2, "secret_reference_used"),
            (3, "audit_log_pruned"),
        ])
    );
    assert_eq!(
        after_one_day,
        listed(&[
            (2, "audit_log_anchor"),
            (3, "audit_log_pruned"),
            (4, "audit_log_pruned"),
        ]),
        "expected 7-day retention to prune within 25 h even with cache age {cache_max_unused_age:?}"
    );
}

/// When a prune pass fails (for example, read-only Audit storage), the
/// scheduler warns without crashing and retries at the next eligible pass,
/// pruning cleanly once storage becomes writable again (#4945).
/// Covers: `story:4-72`, `setting:audit.retention`
#[test]
fn prune_failure_warns_and_retries_at_the_next_eligible_pass() {
    let env = TestEnv::new();
    let files = retaining(&env, Some(DAY));

    let (after_failed_startup, after_retry, verified) =
        goodfetch_test_support::runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let clock = Clock::paused(now().into());
            let log = aged(&env, 2, 1).await.retained_under(Settings::new(
                files,
                Product::Collie,
                owner.child(),
            ));
            let db_path = log.path().to_path_buf();

            // Make the Audit SQLite store read-only so the startup prune fails
            // before committing, logs a warning, and schedules the next pass.
            let mut ro = std::fs::metadata(&db_path).unwrap().permissions();
            ro.set_readonly(true);
            std::fs::set_permissions(&db_path, ro).unwrap();

            log.start_pruning(clock, &owner);
            tokio::time::sleep(Duration::from_secs(1)).await;
            // Read directly while the store is still read-only: startup prune
            // must have failed and left all original entries unpruned.
            let ro_conn = rusqlite::Connection::open_with_flags(
                &db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let after_failed_startup: Vec<String> = ro_conn
                .prepare("SELECT json_extract(entry, '$.kind') FROM entries ORDER BY sequence")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .map(|row| row.unwrap())
                .collect();
            drop(ro_conn);

            // Restore write permissions and advance to the next daily eligible pass.
            let mut rw = std::fs::metadata(&db_path).unwrap().permissions();
            #[expect(
                clippy::permissions_set_readonly_false,
                reason = "test restores owner write permission on its isolated temp Audit SQLite file"
            )]
            rw.set_readonly(false);
            std::fs::set_permissions(&db_path, rw).unwrap();

            tokio::time::sleep(DAY + Duration::from_secs(1)).await;
            let after_retry = kinds(&log);
            let verified = log.verify().unwrap();
            owner.stop().await;
            (after_failed_startup, after_retry, verified)
        });

    assert!(
        !after_failed_startup.iter().any(|k| k == "audit_log_pruned"),
        "expected startup prune under read-only storage to fail without pruning: {after_failed_startup:?}"
    );
    assert!(
        after_retry.iter().any(|kind| kind == "audit_log_pruned"),
        "expected next eligible pass to prune after recovery: {after_retry:?}"
    );
    assert!(
        verified.intact,
        "expected intact chain after retry: {verified:?}"
    );
}

/// Pruning a mixed chained and unchained history (as after a failed resume of
/// an unchained Run) preserves the prior chained hash in the anchor, exports
/// per-entry hashes that verify through the final exported line, and shows why
/// export verification without the head file cannot detect a missing suffix
/// (#4945).
/// Covers: `story:4-72`, `story:4-74`, `setting:audit.retention`
#[tokio::test]
async fn mixed_chained_and_unchained_history_after_failed_resume_prunes_and_verifies_through_final_line()
 {
    use goodfetch_protocol::run::RunId;

    let env = TestEnv::in_memory();
    let log = log(&env);
    let failed_run = RunId::parse("failed-resume").unwrap();
    let unchained_origin = crate::audit::Origin {
        run_id: Some(failed_run.clone()),
        ..origin()
    };

    // Sequence 1: old chained entry before the unchained run.
    log.record(
        &origin(),
        &SECRET_REFERENCE_USED,
        json!({ "reference": "env:CHAINED_BEFORE" }),
        long_ago(),
    )
    .await
    .unwrap();
    // Sequences 2..=3: old unchained entries from a run that failed resume.
    log.unchain(failed_run.clone());
    log.record(
        &unchained_origin,
        &SECRET_REFERENCE_USED,
        json!({ "reference": "env:UNCHAINED_1" }),
        long_ago(),
    )
    .await
    .unwrap();
    log.record(
        &unchained_origin,
        &SECRET_REFERENCE_USED,
        json!({ "reference": "env:UNCHAINED_2" }),
        long_ago(),
    )
    .await
    .unwrap();
    // Resume fails -> rechain and record newer chained entries 4..=5.
    log.rechain(&failed_run);
    log.record(
        &origin(),
        &SECRET_REFERENCE_USED,
        json!({ "reference": "env:CHAINED_AFTER_1" }),
        now(),
    )
    .await
    .unwrap();
    log.record(
        &origin(),
        &SECRET_REFERENCE_USED,
        json!({ "reference": "env:CHAINED_AFTER_2" }),
        now(),
    )
    .await
    .unwrap();

    let before = log.export().unwrap();
    let chained_before_hash = hash_of(&before, 1);

    let pruned = log
        .prune(DAY, Some(SettingsLayer::UserConfiguration), now())
        .await
        .unwrap()
        .expect("old mixed prefix pruned");
    assert_eq!(pruned.details["through_sequence"], json!(3));
    assert_eq!(
        pruned.details["last_pruned_hash"],
        json!(chained_before_hash)
    );

    let after = log.export().unwrap();
    assert_eq!(after[0].entry.kind, "audit_log_anchor");
    assert_eq!(after[0].entry.sequence, 3);
    assert_eq!(after[0].hash, chained_before_hash);

    let lines = jsonl(&after);
    assert_eq!(log.verify().unwrap(), intact(4));
    assert_eq!(verify_exported(&joined(&lines)), intact(4));

    // Drop the trailing entry from the JSONL export (a missing suffix after an
    // intact prefix): append one more entry after prune so the anchor/pruned
    // pair stays inside the prefix, then drop the final trailing line.
    log.record(
        &origin(),
        &SECRET_REFERENCE_USED,
        json!({ "reference": "env:TRAILING_SUFFIX" }),
        now(),
    )
    .await
    .unwrap();
    let with_suffix = jsonl(&log.export().unwrap());
    assert_eq!(verify_exported(&joined(&with_suffix)), intact(5));
    let missing_suffix = &with_suffix[..with_suffix.len() - 1];
    // Without the head file, verifying the exported prefix alone still reports
    // intact through its final exported line (4 entries) — it cannot detect
    // that entry 5 was truncated from the tail.
    assert_eq!(verify_exported(&joined(missing_suffix)), intact(4));

    // In contrast, live verification against the head file catches the missing tail.
    tamper(&log)
        .execute("DELETE FROM entries WHERE sequence = 7", [])
        .unwrap();
    assert_eq!(log.verify().unwrap(), broken(4, 7));
}

/// A weakened-control batch commits atomically in a single SQLite transaction,
/// records newly weakened controls once without leaking secrets, and an OTLP
/// sink outage does not invalidate confirmed local Audit evidence (#4945).
/// Covers: `story:4-74`, `setting:audit.otlp`
#[tokio::test]
async fn weakened_control_batch_is_atomic_single_transaction_and_survives_otlp_outage() {
    use std::sync::Arc;

    use goodfetch_counted_work::{CountedWork, Row};
    use goodfetch_protocol::audit::{FEATURE_SWITCHED_OFF, SECURITY_SWITCH_TURNED_OFF};

    use crate::audit::{AuditEvents, NewEntry};
    use crate::sync::{AtomicUsize, Ordering};

    let env = TestEnv::in_memory();
    let work = CountedWork::default();
    let dropped_otlp = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&dropped_otlp);
    let log = log(&env)
        .counting_on(work.clone())
        .sending_to(Some(AuditEvents::new(move |_entry, _line| {
            // Simulate an OTLP collector outage that drops every forwarded event.
            counter.fetch_add(1, Ordering::Relaxed);
        })));

    let recorded = log
        .record_together(
            vec![
                NewEntry {
                    origin: origin(),
                    kind: &SECURITY_SWITCH_TURNED_OFF,
                    details: json!({ "setting": "security.audit_chain", "value": false }),
                    always_chained: true,
                },
                NewEntry {
                    origin: origin(),
                    kind: &FEATURE_SWITCHED_OFF,
                    details: json!({ "setting": "storage.low_free", "value": 0, "default": 5_368_709_120_u64 }),
                    always_chained: false,
                },
            ],
            now(),
        )
        .await
        .unwrap();

    assert_eq!(recorded.len(), 2);
    assert_eq!(work.read(Row::AuditTransactions), 1);
    assert_eq!(dropped_otlp.load(Ordering::Relaxed), 2);
    assert_eq!(log.verify().unwrap(), intact(2));
    assert_eq!(
        kinds(&log),
        vec![
            "security_switch_turned_off".to_owned(),
            "feature_switched_off".to_owned(),
        ]
    );
}

/// Under `BlockingPolicy::Threads`, `AuditLog::start_pruning` runs settings
/// recovery on `owner`'s own `BlockingThreads` (not an unawaited `owner.child()`),
/// so `owner.stop().await` waits for any in-flight blocking recovery thread
/// before returning (#4941).
#[test]
fn start_pruning_recovery_under_threads_blocking_policy_is_awaited_by_owner_stop() {
    use std::sync::{Arc, mpsc};

    use crate::audit::settings_journal::{SETTINGS_JOURNAL_FILE, SETTINGS_LOCK_FILE};
    use crate::sync::{AtomicBool, Ordering};

    let env = TestEnv::new();
    let files = retaining(&env, None);
    let per_major = files.operator_policy().parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&per_major).unwrap();
    std::fs::write(
        per_major.join(SETTINGS_JOURNAL_FILE),
        json!({
            "journal_id": "test-threads-stop",
            "next_id": 1,
            "pending": [{
                "id": 1,
                "idempotency_key": "settings-edit:test-threads-stop:1",
                "layer": "user_configuration",
                "existed_before": false,
                "digest_before": "sha256:0000",
                "digest_after": "sha256:1111",
                "state": "published",
                "person": "operator",
                "surface": "kennel",
                "time": "2026-01-05T09:00:00Z",
                "kind": "user_configuration_written",
                "details": { "diff": [] },
                "diff": []
            }]
        })
        .to_string(),
    )
    .unwrap();

    // Hold `operator-policy.lock` on another thread so the startup recovery
    // blocking task blocks until we release the lock after calling `stop()`.
    let lock_path = per_major.join(SETTINGS_LOCK_FILE);
    let (locked_tx, locked_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let released = Arc::new(AtomicBool::new(false));
    let released_for_thread = Arc::clone(&released);
    let holder = std::thread::spawn(move || {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .unwrap();
        file.lock().unwrap();
        locked_tx.send(()).unwrap();
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
        released_for_thread.store(true, Ordering::SeqCst);
        drop(file);
    });
    locked_rx.recv().unwrap();

    let stopped_early = goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let clock = Clock::paused(now().into());
        let log = AuditLog::of(
            &Home::new(env.home().to_path_buf()),
            None,
            Arc::clone(&owner),
        )
        .retained_under(Settings::new(files, Product::Collie, owner.child()));
        log.start_pruning(clock, &owner);

        // Give the blocking recovery thread a moment to enter `lock_files`.
        tokio::time::sleep(Duration::from_millis(40)).await;

        let stop = owner.stop();
        tokio::pin!(stop);
        let stopped_early = tokio::select! {
            () = &mut stop => true,
            () = tokio::time::sleep(Duration::from_millis(60)) => false,
        };
        release_tx.send(()).unwrap();
        if !stopped_early {
            tokio::time::timeout(Duration::from_secs(5), stop)
                .await
                .expect("owner.stop() finishes once blocking recovery thread unblocks");
        }
        stopped_early
    });

    holder.join().unwrap();
    assert!(
        !stopped_early,
        "owner.stop() must wait for in-flight blocking recovery threads"
    );
    assert!(released.load(Ordering::SeqCst));
}

/// The kinds of `log`'s entries, in order.
fn kinds(log: &AuditLog) -> Vec<String> {
    log.export()
        .unwrap()
        .into_iter()
        .map(|entry| entry.entry.kind)
        .collect()
}
