//! Host environment parsing captured once at engine startup (ADRs 0033, 0056
//! and 0059): the OS user's name, display server presence, lazy IANA host time
//! zone, `LANG`, browser discovery roots, and Plugin confinement deny-list
//! folders.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use goodfetch_confinement::deny_list::Places;
use jiff::tz::TimeZone;

use super::CALLER;
use crate::home::Home;

/// The OS user's name, as the engine's environment map gives it: `USER`
/// or `LOGNAME` on Unix, `USERNAME` on Windows; [`CALLER`] when none is
/// set, as for a Daemon started with an empty environment.
pub(crate) fn os_user(environment: &BTreeMap<OsString, OsString>) -> String {
    ["USER", "LOGNAME", "USERNAME"]
        .into_iter()
        .find_map(|name| {
            environment
                .get(&OsString::from(name))
                .and_then(|value| value.to_str())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or(CALLER)
        .to_owned()
}

/// Whether the engine's environment map names a display server, X11's
/// `DISPLAY` or Wayland's `WAYLAND_DISPLAY`, on which a headful browser
/// shows its window.
pub(crate) fn has_display(environment: &BTreeMap<OsString, OsString>) -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY"].into_iter().any(|name| {
        environment
            .get(OsStr::new(name))
            .is_some_and(|value| !value.is_empty())
    })
}

/// Resolves the host's time zone as an IANA name from a captured `TZ` value
/// (with or without a leading `:`, UTC when empty), the system's when `TZ`
/// is unset; UTC, with a warning, when neither names an IANA zone, such as
/// a POSIX rule.
fn resolve_host_zone(tz: Option<&OsStr>) -> String {
    let zone = match tz.map(OsStr::to_str) {
        None => TimeZone::try_system().ok(),
        Some(Some(value)) => match value.strip_prefix(':').unwrap_or(value) {
            "" => Some(TimeZone::UTC),
            name => TimeZone::get(name).ok(),
        },
        Some(None) => None,
    };
    if let Some(name) = zone.as_ref().and_then(TimeZone::iana_name) {
        return name.to_owned();
    }
    tracing::warn!("the host's time zone has no IANA name; schedules default to UTC");
    "UTC".to_owned()
}

/// The host's time zone as an IANA name, resolved lazily on first read from
/// the `TZ` variable captured at engine startup so engines that never need a
/// time zone skip probing the host's time zone database.
pub(crate) struct HostZone {
    tz: Option<OsString>,
    resolved: OnceLock<String>,
}

impl HostZone {
    /// Captures `TZ` from `environment` without probing the host's time zone
    /// database until [`Self::get`] is first called.
    pub(crate) fn from_environment(environment: &BTreeMap<OsString, OsString>) -> Self {
        Self {
            tz: environment.get(OsStr::new("TZ")).cloned(),
            resolved: OnceLock::new(),
        }
    }

    /// Resolves (once) and returns the host's IANA time zone name.
    pub(crate) fn get(&self) -> &str {
        self.resolved
            .get_or_init(|| resolve_host_zone(self.tz.as_deref()))
    }
}

/// The host's `LANG` environment variable as read once from the engine's
/// environment map (ADR 0059), when set and valid UTF-8.
pub(crate) fn host_lang(environment: &BTreeMap<OsString, OsString>) -> Option<String> {
    environment
        .get(OsStr::new("LANG"))
        .and_then(|value| value.to_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// The user and installation directories for browser discovery and Profile
/// directory checks in every Run of this engine (ADRs 0056 and 0059).
pub struct BrowserRoots {
    home: Option<PathBuf>,
    config_home: Option<PathBuf>,
    local_app_data: Option<PathBuf>,
    program_files: Option<PathBuf>,
    program_files_x86: Option<PathBuf>,
}

impl BrowserRoots {
    /// Captures only the Unicode paths the browser lookups use. Windows
    /// preserves the case of names such as `ProgramFiles(x86)` in its map.
    #[must_use]
    pub fn from_environment(environment: &BTreeMap<OsString, OsString>) -> Self {
        let path = |name: &str| {
            let value = environment.get(OsStr::new(name));
            #[cfg(windows)]
            let value = value.or_else(|| {
                environment
                    .iter()
                    .find_map(|(key, value)| key.eq_ignore_ascii_case(name).then_some(value))
            });
            value?.to_str().map(PathBuf::from)
        };
        Self {
            home: path("HOME"),
            config_home: path("XDG_CONFIG_HOME").filter(|dir| !dir.as_os_str().is_empty()),
            local_app_data: path("LOCALAPPDATA"),
            program_files: path("PROGRAMFILES"),
            program_files_x86: path("PROGRAMFILES(X86)"),
        }
    }

    /// The user's `HOME`, distinct from the Goodfetch home.
    pub fn home(&self) -> Option<&Path> {
        self.home.as_deref()
    }

    /// The nonempty `XDG_CONFIG_HOME` override.
    pub fn config_home(&self) -> Option<&Path> {
        self.config_home.as_deref()
    }

    /// The Windows user's `LOCALAPPDATA` directory.
    pub fn local_app_data(&self) -> Option<&Path> {
        self.local_app_data.as_deref()
    }

    /// Windows browser installation roots, user first.
    pub fn windows_executable_bases(&self) -> impl Iterator<Item = &Path> {
        [
            self.local_app_data(),
            self.program_files.as_deref(),
            self.program_files_x86.as_deref(),
        ]
        .into_iter()
        .flatten()
    }
}

/// The user's folders a Plugin's confinement denies paths under (ADR
/// 0033), from the engine's environment map: the home folder, `HOME` on
/// macOS and Linux, `USERPROFILE` on Windows, with `APPDATA` and
/// `LOCALAPPDATA` when set, and the Goodfetch home `home`. None without a
/// home folder, as for a Daemon started with an empty environment: no
/// Plugin starts then, since its deny list cannot be placed.
pub(crate) fn places(home: &Home, environment: &BTreeMap<OsString, OsString>) -> Option<Places> {
    let folder = |name: &str| {
        environment
            .get(&OsString::from(name))
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let user_home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    Some(Places {
        home: folder(user_home)?,
        goodfetch_home: home.root().to_owned(),
        app_data: folder("APPDATA"),
        local_app_data: folder("LOCALAPPDATA"),
    })
}
