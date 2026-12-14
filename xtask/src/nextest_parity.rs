//! Nextest internal profile parity check (#4234): verifies that
//! `.config/nextest.toml` keeps `leak-timeout` aligned across all profiles
//! (same period as `[profile.default]` with `result = "fail"`) and defines a
//! valid `[profile.quick]` `slow-timeout` mark and kill cap.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context as _, Result};
use serde::Deserialize;

use crate::check::Finding;

const NEXTEST_CONFIG: &str = ".config/nextest.toml";

#[derive(Deserialize)]
struct NextestConfig {
    #[serde(default)]
    profile: BTreeMap<String, Profile>,
}

#[derive(Deserialize)]
struct Profile {
    #[serde(rename = "slow-timeout")]
    slow_timeout: Option<SlowTimeout>,
    #[serde(rename = "leak-timeout")]
    leak_timeout: Option<LeakTimeout>,
}

#[derive(Deserialize)]
struct SlowTimeout {
    period: String,
    #[serde(rename = "terminate-after")]
    terminate_after: u64,
}

#[derive(Deserialize)]
struct LeakTimeout {
    period: String,
    result: Option<String>,
}

/// Checks `.config/nextest.toml` internal profile parity for `leak-timeout`
/// and `[profile.quick].slow-timeout`.
pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let config_path = root.join(NEXTEST_CONFIG);
    let raw_config = fs::read_to_string(&config_path)
        .with_context(|| format!("reading {}", config_path.display()))?;
    let config: NextestConfig = toml::from_str(&raw_config)
        .with_context(|| format!("parsing {}", config_path.display()))?;

    let mut findings = Vec::new();
    check_leak_timeout(&config, &mut findings)?;
    check_quick_slow_timeout(&config, &mut findings)?;
    Ok(findings)
}

fn check_leak_timeout(config: &NextestConfig, findings: &mut Vec<Finding>) -> Result<()> {
    let Some(default_leak) = config
        .profile
        .get("default")
        .and_then(|profile| profile.leak_timeout.as_ref())
    else {
        findings.push(Finding::new(
            "nextest-parity",
            NEXTEST_CONFIG,
            "missing [profile.default].leak-timeout",
        ));
        return Ok(());
    };
    let expected_ms = parse_duration_ms(&default_leak.period).with_context(|| {
        format!(
            "parsing [profile.default].leak-timeout.period {:?}",
            default_leak.period
        )
    })?;
    for (name, profile) in &config.profile {
        if let Some(leak) = &profile.leak_timeout {
            let period_ms = parse_duration_ms(&leak.period).with_context(|| {
                format!(
                    "parsing [profile.{name}].leak-timeout.period {:?}",
                    leak.period
                )
            })?;
            if period_ms != expected_ms {
                findings.push(Finding::new(
                    "nextest-parity",
                    format!("{NEXTEST_CONFIG}#profile.{name}"),
                    format!(
                        "leak-timeout period {} drifts from [profile.default] ({})",
                        leak.period, default_leak.period
                    ),
                ));
            }
            if leak.result.as_deref() != Some("fail") {
                findings.push(Finding::new(
                    "nextest-parity",
                    format!("{NEXTEST_CONFIG}#profile.{name}"),
                    "leak-timeout.result must be \"fail\"",
                ));
            }
        }
    }
    Ok(())
}

fn check_quick_slow_timeout(config: &NextestConfig, findings: &mut Vec<Finding>) -> Result<()> {
    let Some(quick_slow) = config
        .profile
        .get("quick")
        .and_then(|profile| profile.slow_timeout.as_ref())
    else {
        findings.push(Finding::new(
            "nextest-parity",
            NEXTEST_CONFIG,
            "missing [profile.quick].slow-timeout",
        ));
        return Ok(());
    };
    let period_ms = parse_duration_ms(&quick_slow.period).with_context(|| {
        format!(
            "parsing [profile.quick].slow-timeout.period {:?}",
            quick_slow.period
        )
    })?;
    if period_ms == 0 || quick_slow.terminate_after == 0 {
        findings.push(Finding::new(
            "nextest-parity",
            format!("{NEXTEST_CONFIG}#profile.quick"),
            format!(
                "[profile.quick].slow-timeout must set positive period and terminate-after (got period={}, terminate-after={})",
                quick_slow.period, quick_slow.terminate_after
            ),
        ));
    }
    Ok(())
}

/// Parses a nextest duration string (`"200ms"`, `"1s"`, `"30s"`, `"5m"`) into
/// milliseconds.
fn parse_duration_ms(raw: &str) -> Result<u64> {
    let trimmed = raw.trim();
    if let Some(ms) = trimmed.strip_suffix("ms") {
        return Ok(ms.trim().parse::<u64>()?);
    }
    if let Some(secs) = trimmed.strip_suffix('s') {
        return Ok(secs.trim().parse::<u64>()?.saturating_mul(1_000));
    }
    if let Some(mins) = trimmed.strip_suffix('m') {
        return Ok(mins.trim().parse::<u64>()?.saturating_mul(60_000));
    }
    anyhow::bail!("unsupported nextest duration format: {raw:?}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_fixture(root: &Path, nextest: &str) {
        let path = root.join(NEXTEST_CONFIG);
        fs::create_dir_all(path.parent().expect("parent")).unwrap();
        fs::write(path, nextest).unwrap();
    }

    const VALID_NEXTEST: &str = r#"
[profile.default]
slow-timeout = { period = "30s", terminate-after = 10 }
leak-timeout = { period = "1s", result = "fail" }

[profile.quick]
slow-timeout = { period = "1s", terminate-after = 15 }
leak-timeout = { period = "1s", result = "fail" }
"#;

    #[test]
    fn passes_when_config_and_docs_match() {
        let dir = tempfile::tempdir().unwrap();
        write_fixture(dir.path(), VALID_NEXTEST);
        let findings = check(dir.path()).unwrap();
        assert!(
            findings.is_empty(),
            "expected no findings, got {}",
            findings.len()
        );
    }

    #[test]
    fn fails_when_leak_timeout_result_is_not_fail() {
        let dir = tempfile::tempdir().unwrap();
        let drifted_nextest = VALID_NEXTEST.replace("result = \"fail\"", "result = \"pass\"");
        write_fixture(dir.path(), &drifted_nextest);
        let findings = check(dir.path()).unwrap();
        assert_eq!(findings.len(), 2);
        assert!(findings.iter().all(|f| f.kind == "nextest-parity"));
    }

    #[test]
    fn fails_when_quick_slow_timeout_drifts() {
        let dir = tempfile::tempdir().unwrap();
        let invalid_nextest = VALID_NEXTEST.replace("terminate-after = 15", "terminate-after = 0");
        write_fixture(dir.path(), &invalid_nextest);
        let findings = check(dir.path()).unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, "nextest-parity");
        assert_eq!(findings[0].subject, ".config/nextest.toml#profile.quick");
    }

    #[test]
    fn fails_when_profile_leak_timeouts_diverge() {
        let dir = tempfile::tempdir().unwrap();
        let drifted_nextest = r#"
[profile.default]
leak-timeout = { period = "1s", result = "fail" }

[profile.quick]
slow-timeout = { period = "1s", terminate-after = 15 }
leak-timeout = { period = "200ms", result = "fail" }
"#;
        write_fixture(dir.path(), drifted_nextest);
        let findings = check(dir.path()).unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].subject, ".config/nextest.toml#profile.quick");
    }
}
