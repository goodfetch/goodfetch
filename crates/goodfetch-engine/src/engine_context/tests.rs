//! What the engine reads of its environment map: the OS user's name, the
//! person a single-user install acts for (ADR 0102), whom the Audit log
//! names; the host's time zone, which a Schedule stores when it names
//! none; and the person's folders a Plugin's confinement denies (ADR 0033).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use rstest::rstest;
use tracing_subscriber::layer::SubscriberExt as _;

use super::{HostZone, has_display, os_user, places};
use crate::home::Home;
use crate::sync::AtomicUsize;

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

    let lazy = HostZone::from_environment(&environment);
    let first = lazy.get();
    assert_eq!(first, expected);
    assert!(std::ptr::eq(first, lazy.get()));
}

#[test]
fn unset_tz_falls_back_to_system_zone_or_utc() {
    let environment = BTreeMap::new();
    let lazy = HostZone::from_environment(&environment);

    let expected = jiff::tz::TimeZone::try_system()
        .ok()
        .and_then(|z| z.iana_name().map(str::to_owned))
        .unwrap_or_else(|| "UTC".to_owned());

    let resolved = lazy.get();
    assert_eq!(resolved, expected);
    assert!(jiff::tz::TimeZone::get(resolved).is_ok());
    assert!(std::ptr::eq(resolved, lazy.get()));
}

#[derive(Clone, Default)]
struct WarnCount(Arc<AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for WarnCount {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if *event.metadata().level() == tracing::Level::WARN {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[test]
fn host_zone_defers_resolution_and_warns_only_once_on_first_get() {
    let environment = environment(&[("TZ", "Europe/Atlantis")]);
    let warnings = WarnCount::default();
    let subscriber = tracing_subscriber::registry().with(warnings.clone());
    // Keep a second dispatch registered so `tracing-core` disables its
    // single-dispatcher shortcut while sibling tests run without a subscriber
    // on other threads in the same test binary.
    let _multi_dispatch = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

    tracing::subscriber::with_default(subscriber, || {
        let lazy = HostZone::from_environment(&environment);
        assert_eq!(warnings.0.load(Ordering::Relaxed), 0);

        let first = lazy.get();
        assert_eq!(first, "UTC");
        assert_eq!(warnings.0.load(Ordering::Relaxed), 1);

        let second = lazy.get();
        assert_eq!(second, "UTC");
        assert!(std::ptr::eq(first, second));
        assert_eq!(warnings.0.load(Ordering::Relaxed), 1);
    });
}
