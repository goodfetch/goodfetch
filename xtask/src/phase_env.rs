//! Recorded T3 phase execution environment (`phase-env.json`) shared by the
//! T3 scheduler (`gate::t3_sched`), flake checker (`flake_check`), and triage
//! bisect (`bisect`).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and blocking-process bans target async crates (STYLE.md)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "xtask is synchronous; sync-module and loom rules target async library crates (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::output;

/// Recorded cgroup enforcement outcome for a T3 phase (`X-16`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum CgroupEnforcement {
    /// Limits applied in place via `systemctl --user set-property --runtime`.
    SystemctlSetProperty,
    /// Limits applied by launching the phase in a `systemd-run --user --scope`.
    SystemdRunScope,
    /// Cgroup enforcement failed or was unavailable; phase ran unconstrained.
    Unenforced,
}

/// Recorded execution environment for a T3 phase (`phase-env.json`), used to
/// replay failures under matching cgroup CPU/memory/quota limits, order seed,
/// and async-leak detection (`F-11`, `X-16`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PhaseEnv {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) allowed_cpus: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) memory_high: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cpu_quota: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cgroup_enforcement: Option<CgroupEnforcement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) order_seed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) detect_async_leaks: Option<bool>,
}

impl PhaseEnv {
    /// Loads and validates a `phase-env.json` file if it exists, returning
    /// `Ok(None)` when absent.
    pub(crate) fn load(path: &Path) -> Result<Option<Self>> {
        if !path.is_file() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading phase env `{}`", path.display()))?;
        let mut env: Self = serde_json::from_str(&raw)
            .with_context(|| format!("parsing phase env `{}`", path.display()))?;
        env.normalize();
        env.validate()
            .with_context(|| format!("validating phase env `{}`", path.display()))?;
        Ok(Some(env))
    }

    pub(crate) fn normalize(&mut self) {
        self.allowed_cpus = normalize_opt(self.allowed_cpus.take());
        self.memory_high = normalize_opt(self.memory_high.take());
        self.cpu_quota = normalize_opt(self.cpu_quota.take());
    }

    /// Validates `allowed_cpus`, `memory_high`, and `cpu_quota` against strict
    /// Linux cpuset / systemd property token grammars before passing them to
    /// `systemd-run -p ...`, and rejects `unenforced` records that claim
    /// enforced cgroup limits (`X-16`).
    pub(crate) fn validate(&self) -> Result<()> {
        if self.cgroup_enforcement == Some(CgroupEnforcement::Unenforced)
            && (self.allowed_cpus.is_some()
                || self.memory_high.is_some()
                || self.cpu_quota.is_some())
        {
            bail!(
                "phase env marked `unenforced` must not record allowed_cpus, memory_high, or cpu_quota"
            );
        }
        if let Some(cpus) = self.allowed_cpus.as_deref() {
            validate_allowed_cpus(cpus)?;
        }
        if let Some(mem_high) = self.memory_high.as_deref() {
            validate_memory_high(mem_high)?;
        }
        if let Some(quota) = self.cpu_quota.as_deref() {
            validate_cpu_quota(quota)?;
        }
        Ok(())
    }

    pub(crate) fn has_cgroup_limits(&self) -> bool {
        if self.cgroup_enforcement == Some(CgroupEnforcement::Unenforced) {
            return false;
        }
        self.allowed_cpus
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
            || self
                .memory_high
                .as_deref()
                .is_some_and(|v| !v.trim().is_empty())
            || self
                .cpu_quota
                .as_deref()
                .is_some_and(|v| !v.trim().is_empty())
    }

    /// Applies non-cgroup phase environment flags recorded in `phase-env.json`
    /// (`GOODFETCH_DETECT_ASYNC_LEAKS=1` when `Some(true)`, `=0` when
    /// `Some(false)` so explicit `false` overrides an ambient `=1`).
    pub(crate) fn apply_env_vars(&self, command: &mut Command) {
        match self.detect_async_leaks {
            Some(true) => {
                command.env("GOODFETCH_DETECT_ASYNC_LEAKS", "1");
            }
            Some(false) => {
                command.env("GOODFETCH_DETECT_ASYNC_LEAKS", "0");
            }
            None => {}
        }
    }

    /// Builds the `-p <Prop=Value>` argument pairs for `systemd-run --user --scope`.
    pub(crate) fn systemd_property_args(&self) -> Vec<String> {
        let mut props = vec!["CollectMode=inactive-or-failed".to_owned()];
        if let Some(cpus) = self
            .allowed_cpus
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            props.push(format!("AllowedCPUs={cpus}"));
        }
        if let Some(quota) = self
            .cpu_quota
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            props.push(format!("CPUQuota={quota}"));
        }
        if let Some(mem_high) = self
            .memory_high
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            props.push("MemoryAccounting=yes".to_owned());
            props.push(format!("MemoryHigh={mem_high}"));
        }
        props
    }

    fn probe_cache_key(&self) -> (Option<String>, Option<String>, Option<String>) {
        (
            self.allowed_cpus
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned),
            self.memory_high
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned),
            self.cpu_quota
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned),
        )
    }
}

fn normalize_opt(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

/// Validates Linux cpuset list syntax (`0`, `0-7`, `0-3,8-11`).
pub(crate) fn validate_allowed_cpus(raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("allowed_cpus must not be empty");
    }
    for part in trimmed.split(',') {
        if part.is_empty() {
            bail!("invalid allowed_cpus `{raw}`: empty range item");
        }
        if let Some((start_s, end_s)) = part.split_once('-') {
            if start_s.is_empty()
                || end_s.is_empty()
                || !start_s.bytes().all(|b| b.is_ascii_digit())
                || !end_s.bytes().all(|b| b.is_ascii_digit())
            {
                bail!("invalid allowed_cpus `{raw}`: malformed range `{part}`");
            }
            let start: u32 = start_s.parse().with_context(|| {
                format!("invalid allowed_cpus `{raw}`: range start `{start_s}`")
            })?;
            let end: u32 = end_s
                .parse()
                .with_context(|| format!("invalid allowed_cpus `{raw}`: range end `{end_s}`"))?;
            if start > end {
                bail!("invalid allowed_cpus `{raw}`: descending range `{part}`");
            }
        } else {
            if !part.bytes().all(|b| b.is_ascii_digit()) {
                bail!("invalid allowed_cpus `{raw}`: non-numeric CPU `{part}`");
            }
            let _: u32 = part
                .parse()
                .with_context(|| format!("invalid allowed_cpus `{raw}`: CPU `{part}`"))?;
        }
    }
    Ok(())
}

/// Validates systemd `MemoryHigh=` syntax (`infinity`, or `<u64>` with optional
/// suffix `B`, `K`, `M`, `G`, `T`, or `%`).
pub(crate) fn validate_memory_high(raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed == "infinity" {
        return Ok(());
    }
    if trimmed.is_empty() {
        bail!("memory_high must not be empty");
    }
    let (digits, suffix) = match trimmed.as_bytes().last() {
        Some(b'B' | b'K' | b'M' | b'G' | b'T' | b'%') => {
            (&trimmed[..trimmed.len() - 1], &trimmed[trimmed.len() - 1..])
        }
        _ => (trimmed, ""),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        bail!("invalid memory_high `{raw}`: expected `infinity` or `<number>[B|K|M|G|T|%]`");
    }
    let value: u64 = digits
        .parse()
        .with_context(|| format!("invalid memory_high `{raw}`: overflow"))?;
    if suffix == "%" && (value == 0 || value > 100) {
        bail!("invalid memory_high `{raw}`: percentage must be in 1..=100");
    }
    Ok(())
}

/// Validates systemd `CPUQuota=` syntax (`infinity`, or `<number>[.<digits>]%`
/// with value > 0).
pub(crate) fn validate_cpu_quota(raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed == "infinity" {
        return Ok(());
    }
    let Some(num) = trimmed.strip_suffix('%') else {
        bail!("invalid cpu_quota `{raw}`: expected `infinity` or `<number>%`");
    };
    if num.is_empty() {
        bail!("invalid cpu_quota `{raw}`: missing percentage value");
    }
    let (whole, frac) = match num.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (num, None),
    };
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || frac.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()))
    {
        bail!("invalid cpu_quota `{raw}`: malformed percentage `{num}`");
    }
    let parsed: f64 = num
        .parse()
        .with_context(|| format!("invalid cpu_quota `{raw}`"))?;
    if !parsed.is_finite() || parsed <= 0.0 {
        bail!("invalid cpu_quota `{raw}`: percentage must be > 0");
    }
    Ok(())
}

type ProbeCacheKey = (Option<String>, Option<String>, Option<String>);

/// Probes whether Linux rootless `systemd-run --user --scope` accepts the
/// exact `-p` property flags for `phase_env` (`-- true`).
///
/// If the probe fails (for example, `AllowedCPUs` names CPUs outside the
/// host's delegated cpuset), emits a stderr warning and returns `false` so
/// triage replays run unwrapped rather than misclassifying a `systemd-run`
/// exit `1` as a deterministic test regression.
pub(crate) fn probe_systemd_scope_for_phase_env(phase_env: Option<&PhaseEnv>) -> bool {
    static CACHE: OnceLock<Mutex<BTreeMap<ProbeCacheKey, bool>>> = OnceLock::new();

    if !cfg!(target_os = "linux") {
        return false;
    }
    if std::env::var("GOODFETCH_GATE_CGROUP")
        .ok()
        .as_deref()
        .is_some_and(|v| v == "off")
    {
        return false;
    }
    let Some(env) = phase_env else {
        return false;
    };
    if !env.has_cgroup_limits() {
        return false;
    }
    if let Err(err) = env.validate() {
        output::error(&format!(
            "warning: ignoring invalid phase-env cgroup limits ({err}); running replay unwrapped"
        ));
        return false;
    }
    let key = env.probe_cache_key();
    let cache = CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(&ok) = guard.get(&key)
    {
        return ok;
    }
    let props = env.systemd_property_args();
    let mut probe = Command::new("systemd-run");
    probe.args(["--user", "--scope", "--quiet", "--same-dir"]);
    for prop in &props {
        probe.args(["-p", prop.as_str()]);
    }
    probe
        .args(["--", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let ok = probe.status().is_ok_and(|status| status.success());
    if !ok {
        output::error(&format!(
            "warning: `systemd-run --user --scope` probe failed for phase-env properties ({}); running replay unwrapped",
            props.join(", ")
        ));
    }
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, ok);
    }
    ok
}

/// Wraps `command` in a transient `systemd-run --user --scope` matching
/// `phase_env`'s `allowed_cpus`, `cpu_quota`, and `memory_high` when
/// `use_systemd` is true and `phase_env` passes validation.
pub(crate) fn wrap_command_for_phase_env(
    mut command: Command,
    phase_env: Option<&PhaseEnv>,
    use_systemd: bool,
) -> Command {
    let Some(env) = phase_env else {
        return command;
    };
    env.apply_env_vars(&mut command);
    if !use_systemd || !env.has_cgroup_limits() || env.validate().is_err() {
        return command;
    }
    let mut wrapped = Command::new("systemd-run");
    wrapped.args(["--user", "--scope", "--quiet", "--same-dir"]);
    for prop in env.systemd_property_args() {
        wrapped.args(["-p", &prop]);
    }
    wrapped.arg("--");
    wrapped.arg(command.get_program());
    for arg in command.get_args() {
        wrapped.arg(arg);
    }
    if let Some(dir) = command.get_current_dir() {
        wrapped.current_dir(dir);
    }
    for (key, val) in command.get_envs() {
        match val {
            Some(v) => {
                wrapped.env(key, v);
            }
            None => {
                wrapped.env_remove(key);
            }
        }
    }
    wrapped
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use rstest::rstest;

    use super::{
        CgroupEnforcement, PhaseEnv, validate_allowed_cpus, validate_cpu_quota,
        validate_memory_high, wrap_command_for_phase_env,
    };

    #[test]
    fn phase_env_validation_accepts_valid_tokens_and_rejects_malformed_specs() {
        for valid in ["0", "0-7", "0-3,8-11", "4,6-9,12"] {
            assert!(validate_allowed_cpus(valid).is_ok(), "{valid}");
        }
        for invalid in ["", "7-0", "0-7;rm", "0,,2", "-1", "cpu0", "0-7 --unit=x"] {
            assert!(validate_allowed_cpus(invalid).is_err(), "{invalid}");
        }

        for valid in [
            "infinity", "32G", "512M", "1024K", "4096B", "50%", "1048576",
        ] {
            assert!(validate_memory_high(valid).is_ok(), "{valid}");
        }
        for invalid in ["", "0%", "101%", "32GB", "-1G", "32G --slice=x", "G"] {
            assert!(validate_memory_high(invalid).is_err(), "{invalid}");
        }

        for valid in ["infinity", "100%", "800%", "50.5%"] {
            assert!(validate_cpu_quota(valid).is_ok(), "{valid}");
        }
        for invalid in ["", "0%", "0.0%", "800", "%", "-50%", "800% --unit=x"] {
            assert!(validate_cpu_quota(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn phase_env_load_rejects_malformed_cgroup_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phase-env.json");
        std::fs::write(&path, r#"{"allowed_cpus": "0-7;id", "order_seed": 7}"#).unwrap();
        assert!(PhaseEnv::load(&path).is_err());

        std::fs::write(
            &path,
            r#"{"allowed_cpus": "0-7", "memory_high": "32G", "cpu_quota": "800%", "order_seed": 42, "detect_async_leaks": true}"#,
        )
        .unwrap();
        let loaded = PhaseEnv::load(&path).unwrap().unwrap();
        assert_eq!(loaded.allowed_cpus.as_deref(), Some("0-7"));
        assert_eq!(loaded.memory_high.as_deref(), Some("32G"));
        assert_eq!(loaded.cpu_quota.as_deref(), Some("800%"));
        assert_eq!(loaded.order_seed, Some(42));
        assert_eq!(loaded.detect_async_leaks, Some(true));
    }

    #[test]
    fn wrap_command_for_phase_env_includes_cpu_quota_and_skips_invalid_specs() {
        let mut inner = Command::new("cargo");
        inner.args(["nextest", "run"]);
        let env = PhaseEnv {
            allowed_cpus: Some("0-7".to_owned()),
            memory_high: Some("32G".to_owned()),
            cpu_quota: Some("800%".to_owned()),
            cgroup_enforcement: Some(CgroupEnforcement::SystemdRunScope),
            order_seed: Some(9),
            detect_async_leaks: Some(true),
        };
        let wrapped = wrap_command_for_phase_env(inner, Some(&env), true);
        assert_eq!(wrapped.get_program(), "systemd-run");
        assert!(
            wrapped
                .get_envs()
                .any(|(k, v)| k == "GOODFETCH_DETECT_ASYNC_LEAKS" && v == Some("1".as_ref()))
        );
        let args: Vec<&str> = wrapped
            .get_args()
            .map(|a| a.to_str().expect("utf-8 arg"))
            .collect();
        assert_eq!(
            args,
            vec![
                "--user",
                "--scope",
                "--quiet",
                "--same-dir",
                "-p",
                "CollectMode=inactive-or-failed",
                "-p",
                "AllowedCPUs=0-7",
                "-p",
                "CPUQuota=800%",
                "-p",
                "MemoryAccounting=yes",
                "-p",
                "MemoryHigh=32G",
                "--",
                "cargo",
                "nextest",
                "run",
            ]
        );

        let mut inner_bad = Command::new("cargo");
        inner_bad.arg("test");
        let bad = PhaseEnv {
            allowed_cpus: Some("7-0".to_owned()),
            memory_high: None,
            cpu_quota: None,
            cgroup_enforcement: None,
            order_seed: None,
            detect_async_leaks: Some(true),
        };
        let unwrapped = wrap_command_for_phase_env(inner_bad, Some(&bad), true);
        assert_eq!(unwrapped.get_program(), "cargo");
        assert!(
            unwrapped
                .get_envs()
                .any(|(k, v)| k == "GOODFETCH_DETECT_ASYNC_LEAKS" && v == Some("1".as_ref()))
        );
    }

    #[test]
    fn apply_env_vars_explicitly_sets_detect_async_leaks_zero_when_false() {
        let mut cmd_false = Command::new("cargo");
        let env_false = PhaseEnv {
            detect_async_leaks: Some(false),
            ..PhaseEnv::default()
        };
        env_false.apply_env_vars(&mut cmd_false);
        assert!(
            cmd_false
                .get_envs()
                .any(|(k, v)| k == "GOODFETCH_DETECT_ASYNC_LEAKS" && v == Some("0".as_ref())),
            "detect_async_leaks=Some(false) must explicitly set GOODFETCH_DETECT_ASYNC_LEAKS=0"
        );

        let mut cmd_none = Command::new("cargo");
        PhaseEnv::default().apply_env_vars(&mut cmd_none);
        assert!(
            !cmd_none
                .get_envs()
                .any(|(k, _)| k == "GOODFETCH_DETECT_ASYNC_LEAKS"),
            "detect_async_leaks=None must leave GOODFETCH_DETECT_ASYNC_LEAKS untouched"
        );
    }

    #[test]
    fn phase_env_enforces_cgroup_enforcement_status_invariants() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phase-env.json");

        std::fs::write(
            &path,
            r#"{"cgroup_enforcement": "unenforced", "order_seed": 42, "detect_async_leaks": true}"#,
        )
        .unwrap();
        let unenforced = PhaseEnv::load(&path).unwrap().unwrap();
        assert_eq!(
            unenforced.cgroup_enforcement,
            Some(CgroupEnforcement::Unenforced)
        );
        assert!(!unenforced.has_cgroup_limits());

        // Contradictory record claiming `unenforced` alongside limits must fail validation.
        std::fs::write(
            &path,
            r#"{"cgroup_enforcement": "unenforced", "cpu_quota": "800%", "memory_high": "32G"}"#,
        )
        .unwrap();
        assert!(PhaseEnv::load(&path).is_err());

        // Even an in-memory Unenforced PhaseEnv never wraps a replay command in systemd-run.
        let mut inner = Command::new("echo");
        inner.arg("test");
        let contradictory = PhaseEnv {
            allowed_cpus: Some("0-7".to_owned()),
            memory_high: Some("32G".to_owned()),
            cpu_quota: Some("800%".to_owned()),
            cgroup_enforcement: Some(CgroupEnforcement::Unenforced),
            order_seed: Some(7),
            detect_async_leaks: Some(true),
        };
        assert!(!contradictory.has_cgroup_limits());
        let unwrapped = wrap_command_for_phase_env(inner, Some(&contradictory), true);
        assert_eq!(unwrapped.get_program(), "echo");
    }

    #[rstest]
    #[case::systemctl_set_property(
        "systemctl-set-property",
        CgroupEnforcement::SystemctlSetProperty
    )]
    #[case::systemd_run_scope("systemd-run-scope", CgroupEnforcement::SystemdRunScope)]
    fn phase_env_accepts_enforced_cgroup_variants(
        #[case] raw: &str,
        #[case] expected: CgroupEnforcement,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phase-env.json");
        std::fs::write(
            &path,
            format!(
                r#"{{"allowed_cpus": "0-7", "memory_high": "32G", "cpu_quota": "800%", "cgroup_enforcement": "{raw}"}}"#
            ),
        )
        .unwrap();
        let loaded = PhaseEnv::load(&path).unwrap().unwrap();
        assert_eq!(loaded.cgroup_enforcement, Some(expected));
        assert!(loaded.has_cgroup_limits());
    }
}
