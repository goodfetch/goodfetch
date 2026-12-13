//! Chrome and Firefox Stable majors with the date each became Stable, aligned
//! with the engine's shipped browser release schedule (`browser-releases.toml`),
//! and the version check's grades against them (ADR 0035): a build 1 major
//! behind Stable is `info`, 2 or 3 behind a `notice`, 4 or more behind a
//! `warning`. WebKit is ungraded per ADR 0035. The tables and the date they
//! are read at move together, by hand, so a grade never depends on the wall
//! clock.

use serde::Serialize;

use crate::oracle::BrowserEngine;

/// The date the version check is graded at.
pub(crate) const AS_OF: &str = "2026-12-08";

/// Each Chrome major and the date it became Stable, from Chromium's release
/// schedule (`chromiumdash.appspot.com`, aligned with `browser-releases.toml`).
const CHROME_STABLE: [(u32, &str); 35] = [
    (136, "2025-04-29"),
    (137, "2025-05-27"),
    (138, "2025-06-24"),
    (139, "2025-08-05"),
    (140, "2025-09-02"),
    (141, "2025-09-30"),
    (142, "2025-10-28"),
    (143, "2025-12-02"),
    (144, "2026-01-13"),
    (145, "2026-02-10"),
    (146, "2026-03-10"),
    (147, "2026-04-07"),
    (148, "2026-05-05"),
    (149, "2026-06-02"),
    (150, "2026-06-30"),
    (151, "2026-07-28"),
    (152, "2026-08-25"),
    (153, "2026-09-08"),
    (154, "2026-09-22"),
    (155, "2026-10-06"),
    (156, "2026-10-20"),
    (157, "2026-11-03"),
    (158, "2026-11-17"),
    (159, "2026-12-08"),
    (160, "2027-01-05"),
    (161, "2027-01-19"),
    (162, "2027-02-02"),
    (163, "2027-02-16"),
    (164, "2027-03-02"),
    (165, "2027-03-16"),
    (166, "2027-03-30"),
    (167, "2027-04-13"),
    (168, "2027-04-27"),
    (169, "2027-05-11"),
    (170, "2027-05-25"),
];

/// Each Firefox major and the date it became Stable, from Mozilla's release
/// calendar (bi-weekly cadence from Firefox 155 onward, aligned with
/// `browser-releases.toml`).
const FIREFOX_STABLE: [(u32, &str); 35] = [
    (138, "2025-04-29"),
    (139, "2025-05-27"),
    (140, "2025-06-24"),
    (141, "2025-07-22"),
    (142, "2025-08-19"),
    (143, "2025-09-16"),
    (144, "2025-10-14"),
    (145, "2025-11-11"),
    (146, "2025-12-09"),
    (147, "2026-01-13"),
    (148, "2026-02-24"),
    (149, "2026-03-24"),
    (150, "2026-04-21"),
    (151, "2026-05-19"),
    (152, "2026-06-16"),
    (153, "2026-07-21"),
    (154, "2026-08-18"),
    (155, "2026-09-01"),
    (156, "2026-09-15"),
    (157, "2026-09-29"),
    (158, "2026-10-13"),
    (159, "2026-10-27"),
    (160, "2026-11-10"),
    (161, "2026-11-24"),
    (162, "2026-12-08"),
    (163, "2027-01-12"),
    (164, "2027-01-26"),
    (165, "2027-02-09"),
    (166, "2027-02-23"),
    (167, "2027-03-09"),
    (168, "2027-03-23"),
    (169, "2027-04-06"),
    (170, "2027-04-20"),
    (171, "2027-05-04"),
    (172, "2027-05-18"),
];

/// A version check's grade.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Level {
    /// Stable's major, or a newer one.
    Current,
    Info,
    Notice,
    /// Outdated.
    Warning,
}

impl Level {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Info => "info",
            Self::Notice => "notice",
            Self::Warning => "warning",
        }
    }
}

/// How far a build is behind its engine's Stable release on [`AS_OF`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct BuildAge {
    pub(crate) stable_major: u32,
    pub(crate) versions_behind: u32,
    pub(crate) level: Level,
}

/// The age of a build of `engine` and `major` on [`AS_OF`]; `None` for
/// `Webkit`, which ADR 0035 leaves ungraded.
pub(crate) fn age(engine: BrowserEngine, major: u32) -> Option<BuildAge> {
    age_on(engine, AS_OF, major)
}

/// The age of a build of `engine` and `major` on `as_of`; `None` for `Webkit`.
fn age_on(engine: BrowserEngine, as_of: &str, major: u32) -> Option<BuildAge> {
    let table: &[(u32, &str)] = match engine {
        BrowserEngine::Chromium => &CHROME_STABLE,
        BrowserEngine::Firefox => &FIREFOX_STABLE,
        BrowserEngine::Webkit => return None,
    };
    let stable_major = table
        .iter()
        .filter(|(_, date)| *date <= as_of)
        .map(|(major, _)| *major)
        .max()
        .expect("invariant: the table holds a major Stable on its own date");
    let versions_behind = stable_major.saturating_sub(major);
    let level = match versions_behind {
        0 => Level::Current,
        1 => Level::Info,
        2 | 3 => Level::Notice,
        _ => Level::Warning,
    };
    Some(BuildAge {
        stable_major,
        versions_behind,
        level,
    })
}

/// Parses the integer major immediately following `marker` in `user_agent`.
fn major_after(user_agent: &str, marker: &str) -> Option<u32> {
    let (_, rest) = user_agent.split_once(marker)?;
    rest.split(|character: char| !character.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// The browser engine and major a user agent claims: `Chromium` for
/// `Chrome/<major>` (including `HeadlessChrome/<major>`), or `Firefox` for
/// `Firefox/<major>` when not claiming Chrome.
pub(crate) fn claimed_browser(user_agent: &str) -> Option<(BrowserEngine, u32)> {
    if user_agent.contains("Chrome/") {
        return major_after(user_agent, "Chrome/").map(|major| (BrowserEngine::Chromium, major));
    }
    major_after(user_agent, "Firefox/").map(|major| (BrowserEngine::Firefox, major))
}

/// The Chrome major a user agent claims (`Chrome/159.0.0.0`, headless
/// Chrome's `HeadlessChrome/159.0.0.0` included), if it claims one.
pub(crate) fn claimed_chrome_major(user_agent: &str) -> Option<u32> {
    match claimed_browser(user_agent) {
        Some((BrowserEngine::Chromium, major)) => Some(major),
        _ => None,
    }
}

/// The Chrome major the `Sec-CH-UA` client hint claims through its
/// `Chromium`, `Google Chrome` or `HeadlessChrome` brand, if any.
pub(crate) fn hinted_major(brands: &str) -> Option<u32> {
    brands.split(',').find_map(|brand| {
        let (name, version) = brand.trim().split_once(";v=")?;
        matches!(
            name.trim_matches('"'),
            "Chromium" | "Google Chrome" | "HeadlessChrome"
        )
        .then(|| version.trim_matches('"').parse().ok())
        .flatten()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_user_agent_names_its_chrome_major() {
        assert_eq!(
            claimed_browser(
                "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.7390.54 Safari/537.36"
            ),
            Some((BrowserEngine::Chromium, 159))
        );
        assert_eq!(
            claimed_browser("Mozilla/5.0 HeadlessChrome/131.0.0.0"),
            Some((BrowserEngine::Chromium, 131))
        );
        assert_eq!(
            claimed_browser(
                "Mozilla/5.0 (X11; Linux x86_64; rv:162.0) Gecko/20100101 Firefox/162.0"
            ),
            Some((BrowserEngine::Firefox, 162))
        );
        // A user agent claiming Chrome is never parsed as Firefox.
        assert_eq!(
            claimed_browser("Mozilla/5.0 Chrome/159.0.0.0 Firefox/162.0"),
            Some((BrowserEngine::Chromium, 159))
        );
        assert_eq!(
            claimed_browser("Mozilla/5.0 Chrome/bad Firefox/162.0"),
            None
        );
        assert_eq!(claimed_browser("curl/8.7.1"), None);
        assert_eq!(
            claimed_chrome_major(
                "Mozilla/5.0 (X11; Linux x86_64; rv:162.0) Gecko/20100101 Firefox/162.0"
            ),
            None
        );
    }

    #[test]
    fn client_hints_name_their_chrome_major() {
        assert_eq!(
            hinted_major(r#""Not.A/Brand";v="99", "Chromium";v="159", "Google Chrome";v="159""#),
            Some(159)
        );
        assert_eq!(hinted_major(r#""Not.A/Brand";v="99""#), None);
    }

    #[test]
    fn chrome_grades_against_2026_12_08_and_biweekly_boundaries() {
        assert_eq!(AS_OF, "2026-12-08");
        assert_eq!(
            age(BrowserEngine::Chromium, 159),
            Some(BuildAge {
                stable_major: 159,
                versions_behind: 0,
                level: Level::Current,
            })
        );
        assert_eq!(
            age(BrowserEngine::Chromium, 158),
            Some(BuildAge {
                stable_major: 159,
                versions_behind: 1,
                level: Level::Info,
            })
        );
        assert_eq!(
            age(BrowserEngine::Chromium, 157),
            Some(BuildAge {
                stable_major: 159,
                versions_behind: 2,
                level: Level::Notice,
            })
        );
        assert_eq!(
            age(BrowserEngine::Chromium, 156),
            Some(BuildAge {
                stable_major: 159,
                versions_behind: 3,
                level: Level::Notice,
            })
        );
        assert_eq!(
            age(BrowserEngine::Chromium, 155),
            Some(BuildAge {
                stable_major: 159,
                versions_behind: 4,
                level: Level::Warning,
            })
        );
        assert_eq!(
            age(BrowserEngine::Chromium, 120),
            Some(BuildAge {
                stable_major: 159,
                versions_behind: 39,
                level: Level::Warning,
            })
        );
        // Bi-weekly Chrome transitions before and after AS_OF.
        assert_eq!(
            age_on(BrowserEngine::Chromium, "2026-12-07", 158),
            Some(BuildAge {
                stable_major: 158,
                versions_behind: 0,
                level: Level::Current,
            })
        );
        assert_eq!(
            age_on(BrowserEngine::Chromium, "2027-01-19", 160),
            Some(BuildAge {
                stable_major: 161,
                versions_behind: 1,
                level: Level::Info,
            })
        );
    }

    #[test]
    fn firefox_grades_against_2026_12_08_and_biweekly_boundaries() {
        assert_eq!(
            age(BrowserEngine::Firefox, 162),
            Some(BuildAge {
                stable_major: 162,
                versions_behind: 0,
                level: Level::Current,
            })
        );
        assert_eq!(
            age(BrowserEngine::Firefox, 161),
            Some(BuildAge {
                stable_major: 162,
                versions_behind: 1,
                level: Level::Info,
            })
        );
        assert_eq!(
            age(BrowserEngine::Firefox, 160),
            Some(BuildAge {
                stable_major: 162,
                versions_behind: 2,
                level: Level::Notice,
            })
        );
        assert_eq!(
            age(BrowserEngine::Firefox, 159),
            Some(BuildAge {
                stable_major: 162,
                versions_behind: 3,
                level: Level::Notice,
            })
        );
        assert_eq!(
            age(BrowserEngine::Firefox, 158),
            Some(BuildAge {
                stable_major: 162,
                versions_behind: 4,
                level: Level::Warning,
            })
        );
        // Bi-weekly Firefox boundary from 155 onward (154 -> 155 on 2026-09-01, 161 -> 162 on 2026-12-08, 162 -> 163 on 2027-01-12).
        assert_eq!(
            age_on(BrowserEngine::Firefox, "2026-08-31", 154)
                .unwrap()
                .stable_major,
            154
        );
        assert_eq!(
            age_on(BrowserEngine::Firefox, "2026-09-01", 155)
                .unwrap()
                .stable_major,
            155
        );
        assert_eq!(
            age_on(BrowserEngine::Firefox, "2026-09-15", 156)
                .unwrap()
                .stable_major,
            156
        );
        assert_eq!(
            age_on(BrowserEngine::Firefox, "2026-12-07", 161)
                .unwrap()
                .stable_major,
            161
        );
        assert_eq!(
            age_on(BrowserEngine::Firefox, "2027-01-12", 163)
                .unwrap()
                .stable_major,
            163
        );
    }

    #[test]
    fn a_major_older_than_the_table_is_outdated() {
        assert_eq!(
            age(BrowserEngine::Chromium, 120),
            Some(BuildAge {
                stable_major: 159,
                versions_behind: 39,
                level: Level::Warning,
            })
        );
    }

    #[test]
    fn webkit_is_ungraded() {
        assert_eq!(age(BrowserEngine::Webkit, 18), None);
    }
}
