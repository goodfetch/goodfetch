//! Tests for derived wait durations and the structural guard against waited
//! `Duration` constants in `goodfetch-engine` outside the catalog's defaults
//! (ADR 0059).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{
    WaitInputs, Waits, audit_prune_every, browser_cache_clean_up_cadence,
    saved_identity_sweep_every, wal_switch_pause,
};

/// Non-waited domain, cache-TTL, cryptography, arithmetic-ceiling, and
/// fixed-unit accounting-window `Duration` constants allowed in production
/// `goodfetch-engine` modules. None is an arbitrary wait timeout;
/// `endpoint.rs::REFUSALS_MINUTE` is the fixed 1-minute accounting unit of
/// `audit.refusals_per_minute` (passed to `sleep_until` only to roll that
/// per-minute window), and `retry_after.rs::MAX_WAIT` is the ~200-year
/// overflow-clamp ceiling for `Retry-After` clock arithmetic.
const ALLOWED_NON_WAITED_CONSTS: &[(&str, &str)] = &[
    ("daemon/setup.rs", "SETUP_EXPIRY"),
    ("endpoint.rs", "REFUSALS_MINUTE"),
    ("group/authority.rs", "AUTHORITY_LIFETIME"),
    ("group/authority.rs", "CERTIFICATE_LIFETIME"),
    ("group/authority.rs", "BACKDATE"),
    ("group/join_tokens.rs", "JOIN_TOKEN_LIFETIME"),
    ("group/peering/limits.rs", "TOKEN_CHECK_CACHE_MAX_TTL"),
    ("group/peering/routing.rs", "LIVE_VIEW_TOKEN_TTL"),
    ("ops.rs", "WRITABILITY_CACHE_TTL"),
    ("plugin_host/lifecycle.rs", "QUARANTINE_WINDOW"),
    ("politeness/store_backend.rs", "STATE_TTL"),
    ("request_signing.rs", "VALID_FOR"),
    ("retry_after.rs", "MAX_WAIT"),
];

#[test]
fn catalog_defaults_preserve_every_existing_wait_duration() {
    let waits = Waits::catalog_defaults();
    assert_eq!(waits.store_busy_short, Duration::from_secs(5));
    assert_eq!(waits.store_busy, Duration::from_secs(10));
    assert_eq!(waits.run_state_switch, Duration::from_secs(5));
    assert_eq!(waits.wal_restart_wait, Duration::from_millis(10));
    assert_eq!(
        wal_switch_pause(waits.store_busy_short),
        Duration::from_millis(5)
    );
    assert_eq!(waits.daemon_stop_grace, Duration::from_secs(5));
    assert_eq!(waits.daemon_first_accept_wait, Duration::from_millis(10));
    assert_eq!(waits.daemon_longest_accept_wait, Duration::from_secs(1));
    assert_eq!(waits.forward_hello_deadline, Duration::from_secs(5));
    assert_eq!(waits.listener_header_read_timeout, Duration::from_secs(5));
    assert_eq!(waits.listener_accept_pause, Duration::from_secs(1));
    assert_eq!(waits.http_shutdown_grace, Duration::from_secs(2));
    assert_eq!(waits.connection_linger, Duration::from_secs(2));
    assert_eq!(waits.live_view_start_within, Duration::from_secs(10));
    assert_eq!(waits.audit_prune_every, Duration::from_hours(24));
    assert_eq!(waits.saved_identity_sweep_every, Duration::from_hours(24));
    assert_eq!(
        browser_cache_clean_up_cadence(Duration::from_hours(30 * 24)),
        Duration::from_hours(24)
    );
    assert_eq!(waits.task_stop_told_after, Duration::from_secs(10));
    assert_eq!(waits.cpu_pool_keep_alive, Duration::from_secs(10));
    assert_eq!(waits.run_poll, Duration::from_secs(1));
    assert_eq!(waits.run_lock_retry_total, Duration::from_secs(1));
    assert_eq!(waits.effect_hold_check, Duration::from_secs(1));
    assert_eq!(waits.secret_first_wait, Duration::from_millis(200));
    assert_eq!(waits.secret_longest_wait, Duration::from_secs(5));
    assert_eq!(
        waits.plugin_proxy_handshake_timeout,
        Duration::from_secs(10)
    );
    assert_eq!(waits.plugin_resource_poll, Duration::from_millis(50));
    assert_eq!(
        waits.plugin_ping_interval,
        goodfetch_protocol::plugin::PING_INTERVAL
    );
    assert_eq!(waits.plugin_backoff_initial, Duration::from_secs(1));
    assert_eq!(waits.plugin_backoff_max, Duration::from_secs(30));
    assert_eq!(waits.checkpoint_base_backoff, Duration::from_millis(100));
    assert_eq!(waits.checkpoint_max_backoff, Duration::from_secs(5));
    assert_eq!(waits.checkpoint_request_timeout, Duration::from_secs(60));
    assert_eq!(waits.cookie_expiry_retry_backoff, Duration::from_secs(60));
    assert_eq!(waits.group_lead_recheck, Duration::from_secs(30));
    assert_eq!(waits.cross_process_rescan, Duration::from_hours(1));
    assert_eq!(waits.politeness_recovery, Duration::from_secs(10));
    assert_eq!(waits.politeness_reclaim_check, Duration::from_secs(30));
    assert_eq!(waits.politeness_wake_grace, Duration::from_secs(2));
    assert_eq!(waits.politeness_delegation_ttl, Duration::from_secs(15));
    assert_eq!(waits.politeness_permit_lease, Duration::from_secs(30));
    assert_eq!(waits.politeness_heartbeat_ttl, Duration::from_secs(15));
    assert_eq!(waits.politeness_degraded_max, Duration::from_secs(600));
    assert_eq!(waits.politeness_request_timeout, Duration::from_secs(30));
    assert_eq!(
        waits.politeness_reconnect_initial,
        Duration::from_millis(100)
    );
    assert_eq!(waits.politeness_reconnect_max, Duration::from_secs(5));
    assert_eq!(waits.politeness_command_timeout, Duration::from_secs(5));
    assert_eq!(waits.politeness_store_tick_min, Duration::from_millis(15));
    assert_eq!(waits.politeness_store_tick_max, Duration::from_millis(50));
    assert_eq!(waits.peer_redirect_timeout, Duration::from_secs(5));
    assert_eq!(waits.peer_redirect_heartbeat_ttl, Duration::from_secs(5));
    assert_eq!(
        waits.peer_redirect_heartbeat_min,
        Duration::from_millis(250)
    );
    assert_eq!(waits.peer_opening_timeout, Duration::from_secs(10));
    assert_eq!(waits.peer_feed_retry, Duration::from_millis(250));
    assert_eq!(waits.peer_control_retry, Duration::from_millis(200));
    assert_eq!(waits.peer_renewal_retry_min, Duration::from_secs(1));
}

#[test]
fn shortened_settings_scale_derived_waits() {
    let waits = Waits::from_inputs(WaitInputs {
        timeout_hello: Duration::from_millis(200),
        timeout_close: Duration::from_millis(600),
        timeout_launch: Duration::from_millis(900),
        timeout_secret: Duration::from_millis(600),
        timeout_plugin: Duration::from_millis(900),
        timeout_first_byte: Duration::from_millis(600),
        max_unused_age: Some(Duration::from_secs(30)),
        saved_identity_max_unused_age: Some(Duration::from_millis(500)),
        audit_retention: Some(Duration::from_millis(500)),
        governor_sample_interval: Duration::from_millis(100),
        politeness_degraded_max: Duration::from_secs(6),
        run_state_commit_interval: Duration::from_millis(500),
    });

    assert_eq!(waits.store_busy_short, Duration::from_millis(200));
    assert_eq!(waits.store_busy, Duration::from_millis(400));
    assert_eq!(waits.daemon_stop_grace, Duration::from_millis(100));
    assert_eq!(waits.forward_hello_deadline, Duration::from_millis(200));
    assert_eq!(
        waits.listener_header_read_timeout,
        Duration::from_millis(200)
    );
    assert_eq!(waits.audit_prune_every, Duration::from_millis(500));
    assert_eq!(waits.saved_identity_sweep_every, Duration::from_millis(500));
    assert_eq!(
        saved_identity_sweep_every(Some(Duration::from_hours(48))),
        Duration::from_hours(24)
    );
    assert_eq!(
        saved_identity_sweep_every(Some(Duration::from_hours(6))),
        Duration::from_hours(6)
    );
    assert_eq!(saved_identity_sweep_every(None), Duration::from_hours(24));
    assert_eq!(
        browser_cache_clean_up_cadence(Duration::from_secs(30)),
        Duration::from_secs(1)
    );
    assert_eq!(
        audit_prune_every(Some(Duration::from_hours(48))),
        Duration::from_hours(24)
    );
    assert_eq!(
        audit_prune_every(Some(Duration::from_hours(6))),
        Duration::from_hours(6)
    );
    assert_eq!(audit_prune_every(None), Duration::from_hours(24));
    assert_eq!(waits.politeness_recovery, Duration::from_millis(100));
    assert_eq!(waits.politeness_reclaim_check, Duration::from_millis(300));
    assert_eq!(waits.peer_feed_retry, Duration::from_millis(25));
    assert_eq!(waits.plugin_ping_interval, Duration::from_millis(150));
}

#[test]
fn audit_prune_every_is_independent_of_browser_cache_max_unused_age() {
    let base = WaitInputs::catalog_defaults();
    let seven_days = Some(Duration::from_hours(7 * 24));
    let with_30d_cache = Waits::from_inputs(WaitInputs {
        audit_retention: seven_days,
        max_unused_age: Some(Duration::from_hours(30 * 24)),
        ..base
    });
    let with_60d_cache = Waits::from_inputs(WaitInputs {
        audit_retention: seven_days,
        max_unused_age: Some(Duration::from_hours(60 * 24)),
        ..base
    });
    let with_short_retention = Waits::from_inputs(WaitInputs {
        audit_retention: Some(Duration::from_hours(6)),
        max_unused_age: Some(Duration::from_hours(60 * 24)),
        ..base
    });
    assert_eq!(with_30d_cache.audit_prune_every, Duration::from_hours(24));
    assert_eq!(with_60d_cache.audit_prune_every, Duration::from_hours(24));
    assert_eq!(
        with_short_retention.audit_prune_every,
        Duration::from_hours(6)
    );
}

#[test]
fn zero_duration_inputs_clamp_to_at_least_one_ms_and_preserve_initial_le_max() {
    let waits = Waits::from_inputs(WaitInputs {
        timeout_hello: Duration::ZERO,
        timeout_close: Duration::ZERO,
        timeout_launch: Duration::ZERO,
        timeout_secret: Duration::ZERO,
        timeout_plugin: Duration::ZERO,
        timeout_first_byte: Duration::ZERO,
        max_unused_age: Some(Duration::ZERO),
        saved_identity_max_unused_age: Some(Duration::ZERO),
        audit_retention: Some(Duration::ZERO),
        governor_sample_interval: Duration::ZERO,
        politeness_degraded_max: Duration::ZERO,
        run_state_commit_interval: Duration::ZERO,
    });
    let one_ms = Duration::from_millis(1);
    for d in [
        waits.store_busy_short,
        waits.store_busy,
        waits.run_state_switch,
        waits.wal_restart_wait,
        waits.daemon_stop_grace,
        waits.daemon_first_accept_wait,
        waits.daemon_longest_accept_wait,
        waits.forward_hello_deadline,
        waits.listener_header_read_timeout,
        waits.listener_accept_pause,
        waits.http_shutdown_grace,
        waits.connection_linger,
        waits.live_view_start_within,
        waits.audit_prune_every,
        waits.saved_identity_sweep_every,
        waits.task_stop_told_after,
        waits.cpu_pool_keep_alive,
        waits.run_poll,
        waits.run_lock_retry_total,
        waits.effect_hold_check,
        waits.secret_first_wait,
        waits.secret_longest_wait,
        waits.plugin_proxy_handshake_timeout,
        waits.plugin_resource_poll,
        waits.plugin_ping_interval,
        waits.plugin_backoff_initial,
        waits.plugin_backoff_max,
        waits.checkpoint_base_backoff,
        waits.checkpoint_max_backoff,
        waits.checkpoint_request_timeout,
        waits.cookie_expiry_retry_backoff,
        waits.group_lead_recheck,
        waits.cross_process_rescan,
        waits.politeness_recovery,
        waits.politeness_reclaim_check,
        waits.politeness_wake_grace,
        waits.politeness_delegation_ttl,
        waits.politeness_permit_lease,
        waits.politeness_heartbeat_ttl,
        waits.politeness_degraded_max,
        waits.politeness_request_timeout,
        waits.politeness_reconnect_initial,
        waits.politeness_reconnect_max,
        waits.politeness_command_timeout,
        waits.politeness_store_tick_min,
        waits.politeness_store_tick_max,
        waits.peer_redirect_timeout,
        waits.peer_redirect_heartbeat_ttl,
        waits.peer_redirect_heartbeat_min,
        waits.peer_opening_timeout,
        waits.peer_feed_retry,
        waits.peer_control_retry,
        waits.peer_renewal_retry_min,
    ] {
        assert!(d >= one_ms, "expected >= 1ms, got {d:?}");
    }
    assert!(waits.daemon_first_accept_wait <= waits.daemon_longest_accept_wait);
    assert!(waits.secret_first_wait <= waits.secret_longest_wait);
    assert!(waits.plugin_backoff_initial <= waits.plugin_backoff_max);
    assert!(waits.checkpoint_base_backoff <= waits.checkpoint_max_backoff);
    assert!(waits.politeness_reconnect_initial <= waits.politeness_reconnect_max);
    assert!(waits.politeness_store_tick_min <= waits.politeness_store_tick_max);
}

#[test]
fn extreme_large_duration_inputs_do_not_panic() {
    let huge = Duration::from_millis(u64::MAX);
    let waits = Waits::from_inputs(WaitInputs {
        timeout_hello: huge,
        timeout_close: huge,
        timeout_launch: huge,
        timeout_secret: huge,
        timeout_plugin: huge,
        timeout_first_byte: huge,
        max_unused_age: Some(huge),
        saved_identity_max_unused_age: Some(huge),
        audit_retention: Some(huge),
        governor_sample_interval: huge,
        politeness_degraded_max: huge,
        run_state_commit_interval: huge,
    });
    assert!(waits.daemon_first_accept_wait <= waits.daemon_longest_accept_wait);
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test for saturating_deadline in the leaf waits module which does not import clock"
    )]
    let now = tokio::time::Instant::now();
    let deadline = super::saturating_deadline(now, huge);
    assert!(deadline >= now);
}

/// Every waited `Duration` in `goodfetch-engine`'s production source derives
/// from a catalog setting rather than a hardcoded constant (ADR 0059).
#[test]
fn no_waited_duration_constants_exist_outside_catalog_defaults() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_production_rust_files(&src_root, &mut files);
    files.sort();

    let allowed: BTreeSet<(&str, &str)> = ALLOWED_NON_WAITED_CONSTS.iter().copied().collect();
    let mut seen_allowed: BTreeSet<(String, String)> = BTreeSet::new();
    let mut violations = Vec::new();

    for path in files {
        let rel = path
            .strip_prefix(&src_root)
            .expect("path is under src")
            .to_string_lossy()
            .replace('\\', "/");
        #[expect(
            clippy::disallowed_methods,
            reason = "synchronous structural test reading crate source files outside any async worker"
        )]
        let content = std::fs::read_to_string(&path).expect("read source file");
        let lines = production_lines(&content);
        for (idx, (line_no, line)) in lines.iter().enumerate() {
            if let Some(name) = parse_duration_const_name(line) {
                if allowed.contains(&(rel.as_str(), name.as_str())) {
                    seen_allowed.insert((rel.clone(), name));
                } else {
                    violations.push(format!(
                        "{rel}:{line_no}: unexpected `const {name}: Duration` (`{}`)",
                        line.trim()
                    ));
                }
            }
            if has_inline_waited_duration_literal(&lines[idx..]) {
                violations.push(format!(
                    "{rel}:{line_no}: inline literal waited Duration (`{}`)",
                    line.trim()
                ));
            }
        }
    }

    let stale: Vec<String> = allowed
        .iter()
        .filter(|&&(file, name)| !seen_allowed.contains(&(file.to_owned(), name.to_owned())))
        .map(|(file, name)| format!("{file}: {name}"))
        .collect();

    assert!(
        violations.is_empty(),
        "Found waited `Duration` constants or inline wait literals in goodfetch-engine/src:\n{}",
        violations.join("\n")
    );
    assert!(
        stale.is_empty(),
        "Remove stale entries from ALLOWED_NON_WAITED_CONSTS:\n{}",
        stale.join("\n")
    );
}

fn collect_production_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous structural test walking crate source directories outside any async worker"
    )]
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("read src dir")
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_dir() {
            if name == "tests" {
                continue;
            }
            collect_production_rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs")
            && name != "tests.rs"
            && name != "loom_tests.rs"
        {
            out.push(path);
        }
    }
}

/// Yields `(1-based line number, line)` skipping `#[cfg(test)]` and
/// `#[cfg(loom)]` items (including one-line `#[cfg(test)] mod tests;`
/// declarations and brace-delimited modules/functions).
fn production_lines(content: &str) -> Vec<(usize, String)> {
    let lines: Vec<&str> = content.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim_start();
        if trimmed.starts_with("#[cfg(test)]")
            || trimmed.starts_with("#[cfg(all(test,")
            || trimmed.starts_with("#[cfg(loom)]")
        {
            let mut j = i + 1;
            while j < lines.len() {
                let t = lines[j].trim();
                if t.is_empty() || t.starts_with("#[") || t.starts_with("//") {
                    j += 1;
                } else {
                    break;
                }
            }
            let mut k = j;
            let mut depth: usize = 0;
            let mut saw_brace = false;
            while k < lines.len() {
                let s = lines[k];
                for ch in s.chars() {
                    if ch == '{' {
                        depth += 1;
                        saw_brace = true;
                    } else if ch == '}' {
                        depth = depth.saturating_sub(1);
                    }
                }
                if !saw_brace && s.contains(';') {
                    k += 1;
                    break;
                }
                if saw_brace && depth == 0 {
                    k += 1;
                    break;
                }
                k += 1;
            }
            i = k;
            continue;
        }
        out.push((i + 1, lines[i].to_owned()));
        i += 1;
    }
    out
}

/// Parses `const NAME: [std::time::]Duration` from a single source line.
fn parse_duration_const_name(line: &str) -> Option<String> {
    let code = line.split("//").next().unwrap_or("");
    let idx = code.find("const ")?;
    // Ensure `const` is a word boundary.
    if idx > 0 {
        let prev = code[..idx].chars().next_back()?;
        if prev.is_ascii_alphanumeric() || prev == '_' {
            return None;
        }
    }
    let rest = code[idx + "const ".len()..].trim_start();
    let (name, after_colon) = rest.split_once(':')?;
    let name = name.trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    {
        return None;
    }
    let ty = after_colon.split('=').next()?.trim();
    if ty == "Duration" || ty == "std::time::Duration" {
        Some(name.to_owned())
    } else {
        None
    }
}

/// Detects literal `Duration::from_*` passed directly into a wait call such as
/// `busy_timeout(Duration::from_secs(5))`, `sleep(Duration::from_...)`,
/// `timeout(Duration::from_...)`, or `interval(Duration::from_...)`, including
/// calls wrapped across multiple lines.
fn has_inline_waited_duration_literal(window: &[(usize, String)]) -> bool {
    let Some((_, first_line)) = window.first() else {
        return false;
    };
    let first_code = first_line.split("//").next().unwrap_or("");
    for call in ["busy_timeout(", "sleep(", "timeout(", "interval("] {
        let Some(pos) = first_code.find(call) else {
            continue;
        };
        if pos > 0 {
            let prev = first_code[..pos].chars().next_back().unwrap_or(' ');
            if prev.is_ascii_alphanumeric() || prev == '_' {
                continue;
            }
        }
        let mut snippet = String::new();
        let mut depth: usize = 1;
        let start = &first_code[pos + call.len()..];
        let mut closed = false;
        for ch in start.chars() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        closed = true;
                        break;
                    }
                }
                _ => {}
            }
            snippet.push(ch);
        }
        if !closed {
            for (_, next_line) in window.iter().skip(1).take(6) {
                let code = next_line.split("//").next().unwrap_or("");
                for ch in code.chars() {
                    match ch {
                        '(' => depth += 1,
                        ')' => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                closed = true;
                                break;
                            }
                        }
                        _ => {}
                    }
                    snippet.push(ch);
                }
                if closed {
                    break;
                }
            }
        }
        if snippet.contains("Duration::from_") {
            return true;
        }
    }
    false
}
