//! Pre-launch validation for a `profile_directory` Session source used in
//! place (ADR 0056; SA-11; ticket #737):
//! - refuses Chrome/Chromium/Edge/Brave's default OS user data directory,
//!   pointing to `running_browser`;
//! - checks browser family markers (`Local State`, `Last Version`,
//!   `compatibility.ini`, `prefs.js`) and refuses mismatches with
//!   `profile_directory_browser_mismatch`;
//! - checks browser lock files (`SingletonLock`, `lockfile`, `parent.lock`,
//!   `.parentlock`) and refuses active locks with `profile_directory_in_use`;
//! - checks the profile's recorded major version against the browser's and
//!   refuses downgrades with `profile_directory_newer_than_browser`;
//! - checks whether the profile fixes `browser.locale` and refuses a
//!   conflicting explicit `browser.locale` with `setting_locked`.

use std::path::{Component, Path, PathBuf};

use goodfetch_engine::CallError;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::session::{
    PROFILE_DIRECTORY_BROWSER_MISMATCH, PROFILE_DIRECTORY_IN_USE,
    PROFILE_DIRECTORY_NEWER_THAN_BROWSER, ProfileDirectoryBrowserMismatchDetails,
    ProfileDirectoryInUseDetails, ProfileDirectoryNewerThanBrowserDetails,
};
use goodfetch_protocol::settings::session_source::BrowserName;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SESSION_SOURCE, SettingsLayer,
};

/// A validated Chromium-family Profile directory ready to launch in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProfileDirectory {
    pub(crate) path: PathBuf,
    pub(crate) chromium_profile: Option<String>,
    pub(crate) browser: BrowserName,
    /// Locale read from the profile's `Preferences` or `Local State`, if any.
    pub(crate) locale: Option<String>,
}

/// Validates `path` for launching `browser` in place (runs inside
/// `owner.blocking(...)`).
pub(crate) fn inspect(
    path: &Path,
    browser: BrowserName,
    chromium_profile: Option<&str>,
    browser_major: Option<u32>,
    layer: SettingsLayer,
) -> Result<ProfileDirectory, CallError> {
    BrowserRoots::current().inspect(path, browser, chromium_profile, browser_major, layer)
}

fn validate_chromium_profile_name(name: &str) -> Result<(), CallError> {
    let mut components = Path::new(name).components();
    let valid = matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    ) && !name.contains('\\');
    if !valid {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "`chromium_profile` `{name}` must be a single directory name without path separators or `..`"
            ),
        ));
    }
    Ok(())
}

fn check_browser_family(
    path: &Path,
    display: &str,
    browser: BrowserName,
    chromium_profile: Option<&str>,
    layer: SettingsLayer,
) -> Result<(), CallError> {
    let is_chromium = matches!(
        browser,
        BrowserName::Chrome | BrowserName::Chromium | BrowserName::Edge | BrowserName::Brave
    );
    let has_firefox = path.join("compatibility.ini").exists()
        || path.join("prefs.js").exists()
        || path.join("places.sqlite").exists();
    let has_chromium = path.join("Local State").exists()
        || path.join("Last Version").exists()
        || path.join("Default").join("Preferences").exists()
        || path.join("Preferences").exists();

    if is_chromium && has_firefox && !has_chromium {
        return Err(CallError::new(
            &PROFILE_DIRECTORY_BROWSER_MISMATCH,
            format!(
                "Profile directory `{display}` is a Firefox profile, not `{}`.",
                browser.as_str()
            ),
            &ProfileDirectoryBrowserMismatchDetails {
                path: display.to_owned(),
                expected: browser.as_str().to_owned(),
                found: "firefox".to_owned(),
            },
        ));
    }
    if !is_chromium && has_chromium && !has_firefox {
        return Err(CallError::new(
            &PROFILE_DIRECTORY_BROWSER_MISMATCH,
            format!(
                "Profile directory `{display}` is a Chromium-family profile, not `{}`.",
                browser.as_str()
            ),
            &ProfileDirectoryBrowserMismatchDetails {
                path: display.to_owned(),
                expected: browser.as_str().to_owned(),
                found: "chromium".to_owned(),
            },
        ));
    }
    if !is_chromium {
        return Err(CallError::new(
            &CAPABILITY_UNAVAILABLE,
            format!(
                "This engine launches `profile_directory` in place only for Chromium-family browsers so far, not `{}`.",
                browser.as_str()
            ),
            &CapabilityUnavailableDetails {
                key: SESSION_SOURCE.name.to_owned(),
                layer,
                kind: "profile_directory".to_owned(),
                fix: "`state_file`".to_owned(),
            },
        ));
    }
    if has_chromium
        && let Some(detected_brand) = detect_chromium_brand(path, chromium_profile)
        && detected_brand != browser
    {
        return Err(CallError::new(
            &PROFILE_DIRECTORY_BROWSER_MISMATCH,
            format!(
                "Profile directory `{display}` is a `{}` profile, not `{}`.",
                detected_brand.as_str(),
                browser.as_str()
            ),
            &ProfileDirectoryBrowserMismatchDetails {
                path: display.to_owned(),
                expected: browser.as_str().to_owned(),
                found: detected_brand.as_str().to_owned(),
            },
        ));
    }
    Ok(())
}

/// Detects a brand-specific Chromium fork (Brave or Edge) from markers in
/// `Local State` or `<profile>/Preferences`. Returns `None` for generic
/// Chrome/Chromium profiles that carry no fork-specific markers.
#[expect(
    clippy::disallowed_methods,
    reason = "called inside blocking inspect()"
)]
fn detect_chromium_brand(path: &Path, chromium_profile: Option<&str>) -> Option<BrowserName> {
    let subdir = validated_subdir(chromium_profile)?;
    let files = [
        path.join("Local State"),
        path.join(subdir).join("Preferences"),
    ];
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(obj) = json.as_object() else {
            continue;
        };
        if obj.contains_key("brave")
            || obj.contains_key("brave_rewards")
            || obj.contains_key("brave_shields")
            || obj.contains_key("brave_sync_v2")
        {
            return Some(BrowserName::Brave);
        }
        if obj.contains_key("edge")
            || obj.contains_key("msedge")
            || obj.contains_key("edge_shopping")
            || obj.contains_key("edge_sidebar")
            || obj.contains_key("edge_collections")
        {
            return Some(BrowserName::Edge);
        }
    }
    None
}

fn check_lock_files(path: &Path, display: &str) -> Result<(), CallError> {
    // `SingletonLock` may be a dangling symlink on Linux, so check `symlink_metadata`.
    for lock_name in ["SingletonLock", "lockfile", "parent.lock", ".parentlock"] {
        if std::fs::symlink_metadata(path.join(lock_name)).is_ok() {
            return Err(CallError::new(
                &PROFILE_DIRECTORY_IN_USE,
                format!(
                    "Profile directory `{display}` is locked (`{lock_name}` exists); close the running browser or use `running_browser`."
                ),
                &ProfileDirectoryInUseDetails {
                    path: display.to_owned(),
                    reason: format!("lock file `{lock_name}` is present"),
                    fix: "close the browser using this profile or use `running_browser`".to_owned(),
                },
            ));
        }
    }
    Ok(())
}

fn check_version(path: &Path, display: &str, browser_major: Option<u32>) -> Result<(), CallError> {
    if let Some((profile_version, profile_major)) = read_chromium_version(path)
        && let Some(browser_major) = browser_major
        && profile_major > browser_major
    {
        return Err(CallError::new(
            &PROFILE_DIRECTORY_NEWER_THAN_BROWSER,
            format!(
                "Profile directory `{display}` was written by Chromium {profile_version}, newer than browser major {browser_major}."
            ),
            &ProfileDirectoryNewerThanBrowserDetails {
                path: display.to_owned(),
                profile_version,
                browser_version: browser_major.to_string(),
            },
        ));
    }
    Ok(())
}

/// Per-OS default user data directory subpaths for a Chromium-family browser.
#[derive(Clone, Copy)]
struct DefaultDataSubpaths {
    macos: &'static str,
    windows: &'static str,
    linux: &'static str,
}

/// Every [`BrowserName`] variant for default-profile safety inspection.
const KNOWN_BROWSERS: [BrowserName; 6] = [
    BrowserName::Chrome,
    BrowserName::Chromium,
    BrowserName::Edge,
    BrowserName::Brave,
    BrowserName::Firefox,
    BrowserName::Safari,
];

/// Additional Chrome release-channel directories under the Linux config root.
const LINUX_EXTRA_CHROME_DIRS: &[&str] = &["google-chrome-beta", "google-chrome-unstable"];

/// Single exhaustive map of OS default user data directory subpaths per
/// [`BrowserName`]. Adding a new `BrowserName` variant fails compilation here
/// until its default directories are classified.
const fn default_data_subpaths(browser: BrowserName) -> Option<DefaultDataSubpaths> {
    match browser {
        BrowserName::Chrome => Some(DefaultDataSubpaths {
            macos: "Library/Application Support/Google/Chrome",
            windows: "Google/Chrome/User Data",
            linux: "google-chrome",
        }),
        BrowserName::Chromium => Some(DefaultDataSubpaths {
            macos: "Library/Application Support/Chromium",
            windows: "Chromium/User Data",
            linux: "chromium",
        }),
        BrowserName::Edge => Some(DefaultDataSubpaths {
            macos: "Library/Application Support/Microsoft Edge",
            windows: "Microsoft/Edge/User Data",
            linux: "microsoft-edge",
        }),
        BrowserName::Brave => Some(DefaultDataSubpaths {
            macos: "Library/Application Support/BraveSoftware/Brave-Browser",
            windows: "BraveSoftware/Brave-Browser/User Data",
            linux: "BraveSoftware/Brave-Browser",
        }),
        BrowserName::Firefox | BrowserName::Safari => None,
    }
}

/// A single snapshot for profile validation, default directories and
/// executable discovery in the same blocking operation.
pub(crate) struct BrowserRoots {
    home: Option<PathBuf>,
    xdg: Option<PathBuf>,
    local: Option<PathBuf>,
    program_files: Option<PathBuf>,
    program_files_x86: Option<PathBuf>,
}

impl BrowserRoots {
    #[expect(
        clippy::disallowed_methods,
        reason = "capture user and installation directories once per blocking browser lookup (ADR 0056)"
    )]
    pub(crate) fn current() -> Self {
        Self::from_environment(|name| std::env::var(name).ok().map(PathBuf::from))
    }

    fn from_environment(read: impl Fn(&str) -> Option<PathBuf>) -> Self {
        Self {
            home: read("HOME"),
            xdg: read("XDG_CONFIG_HOME").filter(|path| !path.as_os_str().is_empty()),
            local: read("LOCALAPPDATA"),
            program_files: read("PROGRAMFILES"),
            program_files_x86: read("PROGRAMFILES(X86)"),
        }
    }

    pub(crate) fn windows_executable_bases(&self) -> impl Iterator<Item = &Path> {
        [
            self.local.as_deref(),
            self.program_files.as_deref(),
            self.program_files_x86.as_deref(),
        ]
        .into_iter()
        .flatten()
    }

    /// The OS default user data directory for `browser`, when known.
    pub(crate) fn default_user_data_dir(&self, browser: BrowserName) -> Option<PathBuf> {
        let subpaths = default_data_subpaths(browser)?;
        if cfg!(target_os = "macos") {
            Some(self.home.as_ref()?.join(subpaths.macos))
        } else if cfg!(windows) {
            Some(self.local.as_ref()?.join(subpaths.windows))
        } else {
            let config = self
                .xdg
                .clone()
                .or_else(|| self.home.as_ref().map(|home| home.join(".config")))?;
            Some(config.join(subpaths.linux))
        }
    }

    pub(crate) fn inspect(
        &self,
        path: &Path,
        browser: BrowserName,
        chromium_profile: Option<&str>,
        browser_major: Option<u32>,
        layer: SettingsLayer,
    ) -> Result<ProfileDirectory, CallError> {
        let display = path.display().to_string();

        if let Some(profile_name) = chromium_profile {
            validate_chromium_profile_name(profile_name)?;
        }

        if self.is_default_browser_data_dir(path) {
            return Err(CallError::new(
                &PROFILE_DIRECTORY_IN_USE,
                format!(
                    "Profile directory `{display}` is a browser's default user data directory; use `running_browser` instead of launching on it in place."
                ),
                &ProfileDirectoryInUseDetails {
                    path: display,
                    reason: "default_user_data_directory".to_owned(),
                    fix: "running_browser".to_owned(),
                },
            ));
        }

        if !path.is_dir() {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("profile_directory `{display}` does not exist or is not a directory"),
            ));
        }

        check_browser_family(path, &display, browser, chromium_profile, layer)?;
        check_lock_files(path, &display)?;
        check_version(path, &display, browser_major)?;
        let locale = read_profile_locale(path, chromium_profile);

        Ok(ProfileDirectory {
            path: path.to_path_buf(),
            chromium_profile: chromium_profile.map(str::to_owned),
            browser,
            locale,
        })
    }

    /// Protect every known default directory, even when it belongs to a
    /// different OS or the active Linux config root overrides `~/.config`.
    fn is_default_browser_data_dir(&self, path: &Path) -> bool {
        let normalized = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mut defaults: Vec<PathBuf> = Vec::new();
        let linux_subpaths = || {
            KNOWN_BROWSERS
                .into_iter()
                .filter_map(default_data_subpaths)
                .map(|subpaths| subpaths.linux)
                .chain(LINUX_EXTRA_CHROME_DIRS.iter().copied())
        };
        if let Some(xdg) = &self.xdg {
            defaults.extend(linux_subpaths().map(|sub| xdg.join(sub)));
        }
        if let Some(home) = &self.home {
            // Linux defaults
            let config = home.join(".config");
            defaults.extend(linux_subpaths().map(|sub| config.join(sub)));
            // macOS defaults
            defaults.extend(
                KNOWN_BROWSERS
                    .into_iter()
                    .filter_map(default_data_subpaths)
                    .map(|subpaths| home.join(subpaths.macos)),
            );
        }
        if let Some(local) = &self.local {
            defaults.extend(
                KNOWN_BROWSERS
                    .into_iter()
                    .filter_map(default_data_subpaths)
                    .map(|subpaths| local.join(subpaths.windows)),
            );
        }
        defaults.into_iter().any(|candidate| {
            let cand = std::fs::canonicalize(&candidate).unwrap_or(candidate);
            normalized == cand || normalized.starts_with(&cand)
        })
    }
}

fn validated_subdir(chromium_profile: Option<&str>) -> Option<&str> {
    let subdir = chromium_profile.unwrap_or("Default");
    let mut components = Path::new(subdir).components();
    let valid = matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    ) && !subdir.contains('\\');
    valid.then_some(subdir)
}

#[expect(
    clippy::disallowed_methods,
    reason = "called inside blocking inspect()"
)]
fn read_chromium_version(path: &Path) -> Option<(String, u32)> {
    if let Ok(text) = std::fs::read_to_string(path.join("Last Version")) {
        let version = text.trim();
        if let Some(major) = parse_major(version) {
            return Some((version.to_owned(), major));
        }
    }
    if let Ok(text) = std::fs::read_to_string(path.join("Local State"))
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(version) = json
            .pointer("/user_experience_metrics/stability/stats_version")
            .and_then(serde_json::Value::as_str)
        && let Some(major) = parse_major(version)
    {
        return Some((version.to_owned(), major));
    }
    None
}

fn parse_major(version: &str) -> Option<u32> {
    version.split('.').next()?.parse::<u32>().ok()
}

#[expect(
    clippy::disallowed_methods,
    reason = "called inside blocking inspect()"
)]
fn read_profile_locale(path: &Path, chromium_profile: Option<&str>) -> Option<String> {
    let subdir = validated_subdir(chromium_profile)?;
    if let Ok(text) = std::fs::read_to_string(path.join(subdir).join("Preferences"))
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(lang) = json
            .pointer("/intl/accept_languages")
            .and_then(serde_json::Value::as_str)
        && let Some(first) = lang
            .split(',')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return Some(first.to_owned());
    }
    if let Ok(text) = std::fs::read_to_string(path.join("Local State"))
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(locale) = json
            .pointer("/intl/app_locale")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return Some(locale.to_owned());
    }
    None
}

#[cfg(test)]
mod tests;
