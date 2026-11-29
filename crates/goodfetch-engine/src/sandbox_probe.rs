//! Chromium's sandbox, probed at startup (ADRs 0017, 0033 and 0049; spec
//! #564's `sandbox_probe`): whether this host lets a process create the
//! user namespace Chromium's Linux sandbox starts in, which ADR 0033's
//! Plugin confinement reads too. What the host allows is read once per
//! process, in a child of its own; each engine judges it against its own
//! environment map, and its answer decides each of its browser launches:
//!
//! - the namespace starts, or the OS is not Linux, whose sandboxes need
//!   none: the browser launches sandboxed;
//! - a default seccomp profile refuses it, Docker's or containerd's, or
//!   Kubernetes' `RuntimeDefault` in a pod: browser runs are refused with
//!   `browser_sandbox_unavailable`, naming the environment and its fix;
//! - Ubuntu's AppArmor restriction on unprivileged user namespaces holds
//!   it: a profile that grants `userns` to the browser's executable lifts
//!   it for that executable alone, so each launch reads the label its
//!   browser runs under and refuses one the restriction holds;
//! - a platform that allows no sandbox and offers no fix (AWS Lambda,
//!   Fargate under ECS or EKS, Azure Container Apps), even in a pod under
//!   Kubernetes' `RuntimeDefault`: `security.browser_sandbox` is off by
//!   default on this host, which every Run then reports as a switched-off
//!   control (one Audit log entry, `weakened`, one warning); if Operator
//!   policy or configuration keeps `security.browser_sandbox` on, browser
//!   runs are refused with `browser_sandbox_unavailable`;
//! - WSL1, which offers neither seccomp nor user namespaces: browser runs
//!   are refused, environment `wsl1`;
//! - any other refusal: browser runs are refused with
//!   `browser_sandbox_unavailable`, environment `unknown`, whose message
//!   names what the probe met.
//!
//! The same reading decides a process Plugin's confinement (ADR 0033):
//! where `goodfetch-confinement` finds the host confines none, neither by
//! Landlock ABI 6 nor by a user namespace, or on WSL1, every Plugin's start
//! is refused with `confinement_unavailable`, naming the environment the
//! browser's refusal names and its fix for a Plugin
//! ([`SandboxProbe::plugin_refusal`]).

#[cfg(target_os = "linux")]
mod linux;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use goodfetch_confinement::host::SIGNAL_SCOPE_ABI;
pub use goodfetch_confinement::host::{HostFacts, UserNamespace};
use goodfetch_protocol::plugin::{
    CONFINEMENT_UNAVAILABLE, ConfinementUnavailableDetails, NetworkLevel,
};
use goodfetch_protocol::security::{
    BROWSER_SANDBOX_UNAVAILABLE, BrowserSandboxUnavailableDetails, SECURITY_BROWSER_SANDBOX,
    SandboxEnvironment,
};
use serde_json::Value;

use goodfetch_protocol::settings::EKS_FARGATE_PROFILE_VARIABLE;

use crate::call_error::CallError;
use crate::settings::HostDefaults;

/// A platform that allows no sandbox and offers no fix (ADR 0049).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoSandboxPlatform {
    /// AWS Lambda.
    AwsLambda,
    /// AWS Fargate under ECS.
    Fargate,
    /// AWS Fargate under EKS, which a pod reads from its own Fargate
    /// profile label.
    EksFargate,
    /// Azure Container Apps.
    AzureContainerApps,
}

impl NoSandboxPlatform {
    /// Its name in logs and messages.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AwsLambda => "AWS Lambda",
            Self::Fargate => "AWS Fargate",
            Self::EksFargate => "EKS on Fargate",
            Self::AzureContainerApps => "Azure Container Apps",
        }
    }
}

/// What the probe read of the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Facts {
    /// What this process's host allows, alike for every engine in it.
    pub host: HostFacts,
    /// Whether this process runs in a Kubernetes pod
    /// (`KUBERNETES_SERVICE_HOST`).
    pub kubernetes: bool,
    /// The platform that allows no sandbox, when this is one.
    pub platform: Option<NoSandboxPlatform>,
}

/// What the probe decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probed {
    /// The sandbox starts.
    Starts,
    /// AppArmor's restriction holds: each browser executable's profile
    /// decides.
    Restricted,
    /// Refused where a fix exists: browser runs are refused.
    Refused {
        /// What refuses it.
        environment: SandboxEnvironment,
        /// What the probe met.
        failure: String,
    },
    /// The platform allows no sandbox: it is switched off by default.
    NoSandbox(NoSandboxPlatform),
    /// Refused for a reason the probe does not know.
    Unknown {
        /// What the probe met.
        failure: String,
    },
}

/// What `facts` decide.
pub fn judge(facts: &Facts) -> Probed {
    let host = &facts.host;
    if host.wsl1 {
        return Probed::Refused {
            environment: SandboxEnvironment::Wsl1,
            failure: "this is WSL1, which offers neither seccomp nor user namespaces".to_owned(),
        };
    }
    let failure = match host.user_namespace {
        UserNamespace::Created => return Probed::Starts,
        UserNamespace::Refused(errno) => format!(
            "creating a user namespace was refused ({})",
            std::io::Error::from_raw_os_error(errno)
        ),
        UserNamespace::Unmapped(errno) => format!(
            "mapping this user into a new user namespace was refused ({})",
            std::io::Error::from_raw_os_error(errno)
        ),
    };
    if let Some(platform) = facts.platform {
        return Probed::NoSandbox(platform);
    }
    let refused = matches!(host.user_namespace, UserNamespace::Refused(_));
    if refused && host.seccomp_filtered {
        let environment = if facts.kubernetes {
            SandboxEnvironment::KubernetesRuntimeDefault
        } else {
            SandboxEnvironment::DockerDefaultSeccomp
        };
        return Probed::Refused {
            environment,
            failure,
        };
    }
    if host.apparmor_restricts {
        return Probed::Restricted;
    }
    Probed::Unknown { failure }
}

impl Facts {
    /// The refusal of every process Plugin's start, where this host cannot
    /// confine one: it names the environment that refuses the browser's
    /// sandbox too, whatever platform this is, and the fix for a Plugin
    /// there.
    pub fn plugin_refusal(&self) -> Option<CallError> {
        if self.host.confines() {
            return None;
        }
        if self.host.seatbelt_refused {
            return Some(CallError::new(
                &CONFINEMENT_UNAVAILABLE,
                "this host cannot confine a process Plugin (unknown): macOS Seatbelt (`sandbox_init`) refused confinement",
                &ConfinementUnavailableDetails {
                    environment: SandboxEnvironment::Unknown,
                    fix: "Run Goodfetch outside any outer sandbox or policy that forbids macOS Seatbelt (`sandbox_init`); Plugins are never started unconfined.".to_owned(),
                },
            ));
        }
        if self.host.windows_appcontainer_refused {
            return Some(CallError::new(
                &CONFINEMENT_UNAVAILABLE,
                "this host cannot confine a process Plugin (unknown): Windows AppContainer confinement is unavailable",
                &ConfinementUnavailableDetails {
                    environment: SandboxEnvironment::Unknown,
                    fix: "Run Goodfetch in a Windows user session that allows AppContainer profiles; Plugins are never started unconfined.".to_owned(),
                },
            ));
        }
        let (environment, failure) = match judge(&Self {
            platform: None,
            ..*self
        }) {
            Probed::Refused {
                environment,
                failure,
            } => (environment, failure),
            Probed::Restricted => (
                SandboxEnvironment::ApparmorUserns,
                "AppArmor restricts unprivileged user namespaces".to_owned(),
            ),
            Probed::Unknown { failure } => (SandboxEnvironment::Unknown, failure),
            // A namespace made confines a Plugin, and only WSL1 refuses one
            // then, which `judge` names.
            Probed::Starts | Probed::NoSandbox(_) => (
                SandboxEnvironment::Unknown,
                "the probe met no refusal it names".to_owned(),
            ),
        };
        let failure = match environment {
            SandboxEnvironment::Wsl1 => failure,
            _ => format!(
                "{failure}, and the kernel gives Landlock ABI {}, below the {SIGNAL_SCOPE_ABI} that confines without one",
                self.host.landlock_abi
            ),
        };
        Some(CallError::new(
            &CONFINEMENT_UNAVAILABLE,
            format!(
                "this host cannot confine a process Plugin ({}): {failure}",
                serde_name(environment)
            ),
            &ConfinementUnavailableDetails {
                environment,
                fix: plugin_fix(environment, self.platform),
            },
        ))
    }

    /// Checks whether this host can fully confine a process Plugin at
    /// `network_level` (ADR 0033). Returns `Ok(())` when every layer is
    /// available; otherwise returns the missing confinement part names and the
    /// typed `confinement_unavailable` refusal.
    pub fn plugin_confinement(
        &self,
        network_level: NetworkLevel,
    ) -> Result<(), (Vec<String>, CallError)> {
        let missing = self.host.missing_confinement(network_level);
        if missing.is_empty() {
            return Ok(());
        }
        let missing: Vec<String> = missing.into_iter().map(str::to_owned).collect();
        if let Some(refusal) = self.plugin_refusal() {
            return Err((missing, refusal));
        }
        if missing.iter().any(|part| part == "filter_broker") {
            let refusal = CallError::new(
                &CONFINEMENT_UNAVAILABLE,
                format!(
                    "this host cannot confine a process Plugin at `{}` on Windows without the filter broker",
                    network_level.as_str(),
                ),
                &ConfinementUnavailableDetails {
                    environment: SandboxEnvironment::Unknown,
                    fix: "Install the Windows filter broker with `goodfetch plugins setup` (elevated) before running a Plugin at `proxy_tcp` or `direct`.".to_owned(),
                },
            );
            return Err((missing, refusal));
        }
        let (environment, failure) = match judge(&Self {
            platform: None,
            ..*self
        }) {
            Probed::Refused {
                environment,
                failure,
            } => (environment, failure),
            Probed::Restricted => (
                SandboxEnvironment::ApparmorUserns,
                "AppArmor restricts unprivileged user namespaces".to_owned(),
            ),
            Probed::Unknown { failure } => (SandboxEnvironment::Unknown, failure),
            Probed::Starts | Probed::NoSandbox(_) => (
                SandboxEnvironment::Unknown,
                "a user namespace is required for network isolation".to_owned(),
            ),
        };
        let refusal = CallError::new(
            &CONFINEMENT_UNAVAILABLE,
            format!(
                "this host cannot confine a process Plugin at `{}` ({}): {failure}",
                network_level.as_str(),
                serde_name(environment)
            ),
            &ConfinementUnavailableDetails {
                environment,
                fix: plugin_fix(environment, self.platform),
            },
        );
        Err((missing, refusal))
    }
}

/// One engine's probe, which its settings' host defaults and its browser
/// launches read: its answer is found once, from what the host allows and
/// the engine's `environment` map, which `main` read (ADR 0083). Clones
/// share it.
#[derive(Clone)]
pub struct SandboxProbe(Arc<Probing>);

struct Probing {
    environment: BTreeMap<OsString, OsString>,
    host: fn() -> HostFacts,
    sandbox_helper_path: PathBuf,
    answer: OnceLock<(Facts, Probed)>,
}

/// Default Linux path of the installed `goodfetch-sandbox` helper (ADRs 0033
/// and 0039, issue 884).
fn default_sandbox_helper_path() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        PathBuf::from(goodfetch_confinement::linux::host::DEFAULT_SANDBOX_HELPER_PATH)
    }
    #[cfg(not(target_os = "linux"))]
    {
        PathBuf::from("/usr/local/libexec/goodfetch/goodfetch-sandbox")
    }
}

impl SandboxProbe {
    /// The probe of an engine started with `environment` on this host.
    #[must_use]
    pub fn for_this_host(environment: BTreeMap<OsString, OsString>) -> Self {
        Self::of(this_host, environment)
    }

    /// The probe of an engine started with `environment`, on the host
    /// `host` reads: [`this_host`], for a real engine.
    pub(crate) fn of(host: fn() -> HostFacts, environment: BTreeMap<OsString, OsString>) -> Self {
        Self::of_with_helper(host, environment, default_sandbox_helper_path())
    }

    /// The probe of an engine using a custom `goodfetch-sandbox` helper path
    /// (for tests injecting a test-built helper, ADR 0059).
    pub(crate) fn of_with_helper(
        host: fn() -> HostFacts,
        environment: BTreeMap<OsString, OsString>,
        sandbox_helper_path: PathBuf,
    ) -> Self {
        Self(Arc::new(Probing {
            environment,
            host,
            sandbox_helper_path,
            answer: OnceLock::new(),
        }))
    }

    /// Path to the `goodfetch-sandbox` helper executable configured for this
    /// host.
    #[must_use]
    pub fn sandbox_helper_path(&self) -> &Path {
        &self.0.sandbox_helper_path
    }

    /// Whether starting a process Plugin at `network_level` on this host
    /// should launch through [`Self::sandbox_helper_path`] instead of the
    /// Product executable's `plugin-shim` (ADR 0033, issue 884).
    #[must_use]
    pub fn needs_sandbox_helper(&self, network_level: NetworkLevel) -> bool {
        self.answer().0.host.needs_sandbox_helper(network_level)
    }

    /// The engine's answer for the browser's sandbox. The process's first
    /// call blocks while a child tries the user namespace, so it runs on
    /// the blocking policy.
    pub fn probed(&self) -> &Probed {
        &self.answer().1
    }

    /// The refusal of every process Plugin's start where this host cannot
    /// confine one ([`Facts::plugin_refusal`]), from the same reading as
    /// [`Self::probed`]; it blocks as that does.
    pub fn plugin_refusal(&self) -> Option<CallError> {
        self.answer().0.plugin_refusal()
    }

    /// Checks whether this host can fully confine a process Plugin at
    /// `network_level` ([`Facts::plugin_confinement`]), from the same reading
    /// as [`Self::probed`]; it blocks as that does.
    pub fn plugin_confinement(
        &self,
        network_level: NetworkLevel,
    ) -> Result<(), (Vec<String>, CallError)> {
        self.answer().0.plugin_confinement(network_level)
    }

    fn answer(&self) -> &(Facts, Probed) {
        self.0.answer.get_or_init(|| {
            let facts = facts((self.0.host)(), &self.0.environment);
            let probed = judge(&facts);
            log(&probed);
            (facts, probed)
        })
    }
}

/// What this process's host allows, read once: no engine's environment
/// changes it, and the child's fork costs each read.
pub(crate) fn this_host() -> HostFacts {
    static HOST: OnceLock<HostFacts> = OnceLock::new();
    *HOST.get_or_init(read_host)
}

#[cfg(target_os = "linux")]
fn read_host() -> HostFacts {
    goodfetch_confinement::linux::host::read()
}

#[cfg(target_os = "macos")]
fn read_host() -> HostFacts {
    goodfetch_confinement::macos::host::read()
}

#[cfg(windows)]
fn read_host() -> HostFacts {
    goodfetch_confinement::windows::host::read()
}

/// Outside Linux, macOS and Windows, Chromium's sandboxes and a Plugin's
/// confinement need no user namespace, Seatbelt or `AppContainer` probe.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn read_host() -> HostFacts {
    HostFacts::NO_NAMESPACE_NEEDED
}

/// What the probe judges: what `host` allows, and where `environment`, an
/// engine's map, says it runs.
fn facts(host: HostFacts, environment: &BTreeMap<OsString, OsString>) -> Facts {
    let variable = |name: &str| {
        environment
            .get(OsStr::new(name))
            .and_then(|value| value.to_str())
            .map(str::to_owned)
    };
    Facts {
        host,
        kubernetes: variable("KUBERNETES_SERVICE_HOST").is_some(),
        platform: platform(variable),
    }
}

/// The platform that allows no sandbox, from the variables `variable`
/// reads, as each platform sets them.
fn platform(variable: impl Fn(&str) -> Option<String>) -> Option<NoSandboxPlatform> {
    if variable("AWS_LAMBDA_FUNCTION_NAME").is_some() {
        return Some(NoSandboxPlatform::AwsLambda);
    }
    if variable("AWS_EXECUTION_ENV").is_some_and(|value| value == "AWS_ECS_FARGATE") {
        return Some(NoSandboxPlatform::Fargate);
    }
    // EKS sets no variable: the pod passes its Fargate profile label, empty
    // on any other node.
    if variable(EKS_FARGATE_PROFILE_VARIABLE).is_some_and(|profile| !profile.is_empty()) {
        return Some(NoSandboxPlatform::EksFargate);
    }
    if variable("CONTAINER_APP_NAME").is_some() {
        return Some(NoSandboxPlatform::AzureContainerApps);
    }
    None
}

fn log(probed: &Probed) {
    match probed {
        Probed::Starts => tracing::debug!("Chromium's sandbox can start on this host"),
        Probed::Restricted => tracing::debug!(
            "AppArmor restricts unprivileged user namespaces on this host: each browser's own AppArmor profile decides whether its sandbox starts"
        ),
        Probed::Refused {
            environment,
            failure,
        } => tracing::warn!(
            environment = serde_name(*environment),
            "Chromium's sandbox cannot start on this host, so browser runs are refused: {failure}"
        ),
        // Each Run reports the switch with the one warning of a switched-off
        // control.
        Probed::NoSandbox(platform) => tracing::info!(
            platform = platform.as_str(),
            "{} allows no browser sandbox, so `security.browser_sandbox` is off by default on this host",
            platform.as_str()
        ),
        Probed::Unknown { failure } => tracing::warn!(
            environment = serde_name(SandboxEnvironment::Unknown),
            "Chromium's sandbox cannot start on this host, for a reason the probe does not recognise, so browser runs are refused: {failure}"
        ),
    }
}

/// `defaults`, with `security.browser_sandbox` off where `probed` found a
/// platform that allows none.
#[must_use]
pub fn host_defaults(defaults: HostDefaults, probed: &Probed) -> HostDefaults {
    match probed {
        Probed::NoSandbox(_) => defaults.with(&SECURITY_BROWSER_SANDBOX, Value::Bool(false)),
        _ => defaults,
    }
}

impl Probed {
    /// The refusal of a browser launch with the sandbox on, where the probe
    /// found the sandbox cannot start, whether or not a fix exists or the
    /// probe recognised why.
    pub fn refusal(&self) -> Option<CallError> {
        match self {
            Self::Refused {
                environment,
                failure,
            } => Some(refused(*environment, failure, None)),
            Self::NoSandbox(platform) => Some(no_sandbox_refusal(*platform)),
            Self::Unknown { failure } => Some(refused(SandboxEnvironment::Unknown, failure, None)),
            Self::Starts | Self::Restricted => None,
        }
    }
}

/// The refusal of a browser launch on `platform`, which allows no user-namespace
/// sandbox, when `security.browser_sandbox` resolved to `true` (for example,
/// locked on in Operator policy).
fn no_sandbox_refusal(platform: NoSandboxPlatform) -> CallError {
    let name = platform.as_str();
    CallError::new(
        &BROWSER_SANDBOX_UNAVAILABLE,
        format!(
            "Chromium's sandbox cannot start on {name}: {name} allows no browser sandbox, while `security.browser_sandbox` is on"
        ),
        &BrowserSandboxUnavailableDetails {
            environment: SandboxEnvironment::Unknown,
            fix: format!(
                "{name} allows no user-namespace sandbox for Chromium: run browser workloads on a host that allows user namespaces, or allow `security.browser_sandbox` to stay off in Operator policy (which every run then reports)."
            ),
        },
    )
}

/// Whether a browser running under the AppArmor `label`, as
/// `/proc/<pid>/attr/current` reads, is held by the restriction on
/// unprivileged user namespaces: unconfined, or stacked with the
/// `unprivileged_userns` profile the restriction moves it to.
pub fn label_holds_user_namespaces(label: &str) -> bool {
    let label = label.trim().trim_end_matches(char::from(0)).trim();
    let profiles = label
        .split_once(" (")
        .map_or(label, |(profiles, _)| profiles);
    profiles == "unconfined"
        || profiles
            .split("//&")
            .any(|profile| profile == "unprivileged_userns")
}

/// The AppArmor label the process `pid` runs under, where AppArmor is on.
pub fn label_of(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        linux::label_of(pid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// The refusal of the browser at `executable`, which AppArmor's restriction
/// holds.
pub fn apparmor_refusal(executable: &std::path::Path, label: &str) -> CallError {
    refused(
        SandboxEnvironment::ApparmorUserns,
        &format!(
            "AppArmor restricts unprivileged user namespaces, and the browser runs under `{}`",
            label.trim().trim_end_matches(char::from(0))
        ),
        Some(executable),
    )
}

fn serde_name(environment: SandboxEnvironment) -> &'static str {
    match environment {
        SandboxEnvironment::Wsl1 => "wsl1",
        SandboxEnvironment::DockerDefaultSeccomp => "docker_default_seccomp",
        SandboxEnvironment::KubernetesRuntimeDefault => "kubernetes_runtime_default",
        SandboxEnvironment::ApparmorUserns => "apparmor_userns",
        SandboxEnvironment::Unknown => "unknown",
    }
}

/// The remedies the browser's fix and a Plugin's share, for the
/// environment each names.
const TO_WSL2: &str = "convert the distribution to WSL 2 (`wsl --set-version <distribution> 2`)";
const DOCKER_PROFILE: &str = "run the container with a seccomp profile that allows `clone` and `unshare` with `CLONE_NEWUSER` (`docker run --security-opt seccomp=<profile.json>`)";
const KUBERNETES_PROFILE: &str = "give the pod a `Localhost` seccomp profile that allows `clone` and `unshare` with `CLONE_NEWUSER` (`securityContext.seccompProfile: {type: Localhost, localhostProfile: <profile.json>}`)";
const APPARMOR_RESTRICTS: &str = "Ubuntu's AppArmor restricts unprivileged user namespaces (`kernel.apparmor_restrict_unprivileged_userns=1`)";
const UNSHARE_CHECK: &str = "check that `unshare --user --map-root-user true` works for this user (`user.max_user_namespaces` above 0, no seccomp or LSM rule refusing `CLONE_NEWUSER`)";

/// The fix for `environment`, naming `executable` where one is known.
fn fix(environment: SandboxEnvironment, executable: Option<&std::path::Path>) -> String {
    let off =
        "or switch `security.browser_sandbox` off in Operator policy, which every run then reports";
    match environment {
        SandboxEnvironment::Wsl1 => format!(
            "WSL1 offers neither the seccomp filters nor the user namespace Chromium's sandbox needs: {TO_WSL2}, {off}."
        ),
        SandboxEnvironment::DockerDefaultSeccomp => format!(
            "Docker's and containerd's default seccomp profiles refuse the user namespace Chromium's sandbox starts in: {DOCKER_PROFILE}, {off}."
        ),
        SandboxEnvironment::KubernetesRuntimeDefault => format!(
            "Kubernetes' `RuntimeDefault` seccomp profile refuses the user namespace Chromium's sandbox starts in: {KUBERNETES_PROFILE}, {off}."
        ),
        SandboxEnvironment::ApparmorUserns => format!(
            "{APPARMOR_RESTRICTS}, and no AppArmor profile gives one to {}: load a profile that grants it `userns`, as Chromium's docs/security/apparmor-userns-restrictions.md shows, {off}.",
            executable.map_or_else(
                || "the browser".to_owned(),
                |executable| format!("`{}`", executable.display())
            )
        ),
        SandboxEnvironment::Unknown => format!(
            "This host refuses the user namespace Chromium's sandbox starts in, for a reason the probe does not recognise: {UNSHARE_CHECK}, {off}."
        ),
    }
}

/// The fix for `environment` when it keeps a process Plugin from being
/// confined on `platform`, if one is known: from Linux 6.12, Landlock ABI 6
/// confines one without a user namespace. A platform with no sandbox lets
/// no one change its seccomp profile, so its fix is another host.
fn plugin_fix(environment: SandboxEnvironment, platform: Option<NoSandboxPlatform>) -> String {
    let kernel = "or run on a host with Linux 6.12 or later, whose Landlock ABI 6 confines a Plugin without a user namespace";
    if let Some(platform) = platform {
        return format!(
            "{} gives no process the user namespace a Plugin is confined in, and its seccomp profile cannot be changed: run Plugins on a host that allows unprivileged user namespaces, {kernel}.",
            platform.as_str()
        );
    }
    match environment {
        SandboxEnvironment::Wsl1 => format!(
            "WSL1 offers neither seccomp nor user namespaces, so no Plugin can be confined there: {TO_WSL2}."
        ),
        SandboxEnvironment::DockerDefaultSeccomp => format!(
            "Docker's and containerd's default seccomp profiles refuse the user namespace a Plugin is confined in on this kernel: {DOCKER_PROFILE}, {kernel}."
        ),
        SandboxEnvironment::KubernetesRuntimeDefault => format!(
            "Kubernetes' `RuntimeDefault` seccomp profile refuses the user namespace a Plugin is confined in on this kernel: {KUBERNETES_PROFILE}, {kernel}."
        ),
        SandboxEnvironment::ApparmorUserns => format!(
            "{APPARMOR_RESTRICTS}: run `plugin setup` (as root / with sudo) to install the `goodfetch-sandbox` helper and its AppArmor profile that grants it `userns`, {kernel}."
        ),
        SandboxEnvironment::Unknown => format!(
            "This host refuses the user namespace a Plugin is confined in, for a reason the probe does not recognise: {UNSHARE_CHECK}, {kernel}."
        ),
    }
}

fn refused(
    environment: SandboxEnvironment,
    failure: &str,
    executable: Option<&std::path::Path>,
) -> CallError {
    CallError::new(
        &BROWSER_SANDBOX_UNAVAILABLE,
        format!(
            "Chromium's sandbox cannot start on this host ({}): {failure}",
            serde_name(environment)
        ),
        &BrowserSandboxUnavailableDetails {
            environment,
            fix: fix(environment, executable),
        },
    )
}

#[cfg(test)]
mod tests;
