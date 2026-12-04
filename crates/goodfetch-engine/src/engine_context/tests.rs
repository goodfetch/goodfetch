//! What the engine reads of its environment map: the OS user's name, the
//! person a single-user install acts for (ADR 0102), whom the Audit log
//! names; the host's time zone, which a Schedule stores when it names
//! none; and the person's folders a Plugin's confinement denies (ADR 0033).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;

use rstest::rstest;

use super::{HostZone, has_display, host_zone, os_user, places};
use crate::home::Home;

/// The environment map of `variables`.
fn environment(variables: &[(&str, &str)]) -> BTreeMap<OsString, OsString> {
    variables
        .iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect()
}

#[rstest]
#[case::unix(&[("USER", "ada"), ("LOGNAME", "lovelace")], "ada")]
#[case::login_name(&[("LOGNAME", "lovelace")], "lovelace")]
#[case::windows(&[("USERNAME", "ada")], "ada")]
#[case::none(&[], "os_user")]
fn the_os_users_name_comes_from_the_environment(
    #[case] variables: &[(&str, &str)],
    #[case] expected: &str,
) {
    assert_eq!(os_user(&environment(variables)), expected);
}

/// A headful browser shows its window on the display server the engine's
/// environment names, X11's or Wayland's; with none, a headful launch on
/// Linux starts a virtual display of its own (ADR 0035).
#[rstest]
#[case::x11(&[("DISPLAY", ":0")], true)]
#[case::wayland(&[("WAYLAND_DISPLAY", "wayland-0")], true)]
#[case::empty(&[("DISPLAY", "")], false)]
#[case::none(&[], false)]
fn a_display_server_comes_from_the_environment(
    #[case] variables: &[(&str, &str)],
    #[case] expected: bool,
) {
    assert_eq!(has_display(&environment(variables)), expected);
}

/// The person's folders come from the environment, the Goodfetch home from
/// the engine's; without a home folder there are none, and no Plugin
/// starts.
#[rstest]
#[case::home_only(&[("HOME", "/home/ada"), ("USERPROFILE", "C:\\Users\\ada")], true, None)]
#[case::app_data(&[("HOME", "/home/ada"), ("USERPROFILE", "C:\\Users\\ada"), ("APPDATA", "/roaming"), ("LOCALAPPDATA", "")], true, Some("/roaming"))]
#[case::no_home(&[("HOME", ""), ("USERPROFILE", ""), ("APPDATA", "/roaming")], false, None)]
fn the_persons_folders_come_from_the_environment(
    #[case] variables: &[(&str, &str)],
    #[case] placed: bool,
    #[case] app_data: Option<&str>,
) {
    let home = Home::new(PathBuf::from("/goodfetch"));

    let found = places(&home, &environment(variables));

    let user_home = if cfg!(windows) {
        "C:\\Users\\ada"
    } else {
        "/home/ada"
    };
    assert_eq!(
        found.map(|places| (
            places.home,
            places.goodfetch_home,
            places.app_data,
            places.local_app_data
        )),
        placed.then(|| {
            (
                PathBuf::from(user_home),
                PathBuf::from("/goodfetch"),
                app_data.map(PathBuf::from),
                None,
            )
        })
    );
}

/// Covers: story:10-8
#[rstest]
#[case::an_iana_name("Asia/Kathmandu", "Asia/Kathmandu")]
#[case::with_the_c_library_colon(":Europe/Paris", "Europe/Paris")]
#[case::empty_as_utc("", "UTC")]
#[case::a_posix_rule_as_utc("CET-1CEST", "UTC")]
#[case::an_unknown_name_as_utc("Europe/Atlantis", "UTC")]
fn the_hosts_zone_comes_from_tz_as_an_iana_name(#[case] tz: &str, #[case] expected: &str) {
    let environment = [(OsString::from("TZ"), OsString::from(tz))].into();

    assert_eq!(host_zone(&environment), expected);
    let lazy = HostZone::from_environment(&environment);
    assert!(
        lazy.resolved.get().is_none(),
        "HostZone must not resolve eagerly on construction"
    );
    let first = lazy.get();
    assert_eq!(first, expected);
    assert!(lazy.resolved.get().is_some());
    assert!(std::ptr::eq(first, lazy.get()));
}

#[test]
fn lazy_host_zone_matches_eager_helper_when_tz_is_unset() {
    let environment = BTreeMap::new();
    let lazy = HostZone::from_environment(&environment);
    assert!(lazy.resolved.get().is_none());

    let resolved = lazy.get();
    assert_eq!(resolved, host_zone(&environment));
    assert!(std::ptr::eq(resolved, lazy.get()));
}
