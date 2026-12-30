//! In-process unit tests for [`Pool`], [`Seat`], and [`InBrowser`] hold and
//! profile-directory lifecycle transitions (ADR 0040, SA-09).
#![expect(
    clippy::disallowed_methods,
    reason = "unit tests drive in-process fake CDP endpoints and test clocks (ADR 0059)"
)]

use std::sync::Arc;

use goodfetch_engine::browser_cache::Pins;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::governor::PageHold;
use goodfetch_engine::home::Home;
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_protocol::browser_cache::PinnedBy;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::settings::session_source::BrowserName;
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_NAVIGATION};
use goodfetch_test_support::{CertifiedFakeCdp, CertifiedFakeCdpWs, TestEnv};
use rstest::rstest;
use serde_json::{Map, Value, json};

use super::{BrowserPlacement, OpenBudget, Pool, Seat, SeatPlacement};
use crate::cdp::driver::{SessionEgress, Visibility};
use crate::cdp::launch::{LaunchMode, Launcher, Window};
use crate::emulation::SessionEmulation;
use crate::live_run::LiveRun;
use crate::profile_directory::ProfileDirectory;

fn pool_settings(browser: &Value) -> Map<String, Value> {
    let mut settings = Map::new();
    settings.insert("governor".to_owned(), json!({ "browser": browser }));
    settings
}

fn budget_of(run: &LiveRun) -> OpenBudget {
    let deadline = Deadline::given(&TIMEOUT_NAVIGATION, 10_000, SettingsLayer::Default);
    OpenBudget::new(deadline, run.run.identity.clock())
}

fn empty_pins() -> Pins {
    Pins {
        pinned_by: PinnedBy {
            product: Product::Collie,
            product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
        },
        artifacts: Vec::new(),
    }
}

/// A browser that crosses `governor.browser.recycle_pages` while one of its
/// pages holds `PageHold::Person` (Live view control) or `PageHold::Held`
/// (raw CDP attach / Human pause) stays `Serving` while held, and transitions
/// immediately to `Retiring` once the hold drops so closing its pages closes
/// the browser and the next page opens in its replacement.
#[rstest]
#[case::live_view_person(PageHold::Person)]
#[case::raw_cdp_attach_or_pause(PageHold::Held)]
fn releasing_a_hold_on_a_browser_past_its_recycle_limit_retires_it_immediately(
    #[case] hold_kind: PageHold,
) {
    let env = TestEnv::new();
    let fake = CertifiedFakeCdpWs::start_factory(|_| (CertifiedFakeCdp::new(), None))
        .expect("fake CDP starts");
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime builds");
    rt.block_on(async {
        let (live, served) =
            LiveRun::start_with_settings(&env, pool_settings(&json!({ "recycle_pages": 2 }))).await;
        let test = async {
            let (pool, _losses) = Pool::new(
                Arc::clone(&live.run),
                Launcher::cdp_endpoint(fake.url(), None),
                Home::new(env.home().to_path_buf()),
                empty_pins(),
            );
            let seat = Seat::new(
                &pool,
                SeatPlacement {
                    placement: BrowserPlacement::Shared,
                    window: Window::Headful,
                    mode: LaunchMode::Standard,
                },
                SessionEgress::default(),
                SessionEmulation::default(),
                TaskStarter::clone(live.run.identity.owner()),
            );
            let mut budget = budget_of(&live);

            let (page1, in_browser1, _) = seat
                .new_page(Visibility::Visible, &mut budget, None)
                .await
                .expect("first page opens");
            assert_eq!(in_browser1.browser(), 1);
            assert!(!in_browser1.is_recycled());

            let hold = in_browser1.hold(hold_kind);

            // Second page reaches `recycle_pages = 2`, but the hold keeps browser 1 Serving.
            let (page2, in_browser2, _) = seat
                .new_page(Visibility::Visible, &mut budget, None)
                .await
                .expect("second page opens while held");
            assert_eq!(in_browser2.browser(), 1);
            assert!(
                !in_browser1.is_recycled(),
                "held browser must not retire while hold is active"
            );

            // Dropping the hold must retire browser 1 immediately.
            drop(hold);
            assert!(
                in_browser1.is_recycled(),
                "browser past recycle_pages must retire immediately when hold drops"
            );

            // Dropping all open pages closes browser 1, and the next page opens in browser 2.
            drop((page1, in_browser1, page2, in_browser2));
            let (_page3, in_browser3, _) = seat
                .new_page(Visibility::Visible, &mut budget, None)
                .await
                .expect("third page opens in replacement browser");
            assert_eq!(in_browser3.browser(), 2);

            drop(in_browser3);
            seat.close().await;
            pool.stop().await;
            drop(live);
        };
        tokio::join!(served, test);
    });
    fake.shutdown();
}

/// A Session on an in-place [`ProfileDirectory`] cannot run two Chromium
/// processes on the same directory simultaneously: while its retiring browser
/// still holds an open page it stays seated there, and once its pages close
/// the retiring browser finishes closing before the replacement launches on
/// the same directory.
#[test]
fn profile_directory_session_stays_seated_while_pages_open_and_closes_before_relaunch() {
    let env = TestEnv::new();
    // Single-connection fake CDP mirrors Chromium's `SingletonLock`: browser 2
    // cannot even accept a connection until browser 1 closes cleanly.
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new()).expect("fake CDP starts");
    let profile_dir = env.folder().join("unit-profile-dir");
    std::fs::create_dir_all(&profile_dir).expect("profile dir created");

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime builds");
    rt.block_on(async {
        let (live, served) =
            LiveRun::start_with_settings(&env, pool_settings(&json!({ "recycle_pages": 1 }))).await;
        let test = async {
            let (pool, _losses) = Pool::new(
                Arc::clone(&live.run),
                Launcher::cdp_endpoint(fake.url(), None),
                Home::new(env.home().to_path_buf()),
                empty_pins(),
            );
            let seat = Seat::new(
                &pool,
                SeatPlacement {
                    placement: BrowserPlacement::OwnProcess {
                        gpc: false,
                        profile: Some(ProfileDirectory {
                            path: profile_dir.clone(),
                            chromium_profile: None,
                            browser: BrowserName::Chromium,
                            locale: None,
                        }),
                        user_agent: None,
                    },
                    window: Window::Headful,
                    mode: LaunchMode::Standard,
                },
                SessionEgress::default(),
                SessionEmulation::default(),
                TaskStarter::clone(live.run.identity.owner()),
            );
            let mut budget = budget_of(&live);

            // First page hits `recycle_pages = 1` so browser 1 enters Retiring.
            let (page1, in_browser1, _) = seat
                .new_page(Visibility::Visible, &mut budget, None)
                .await
                .expect("first page opens");
            assert_eq!(in_browser1.browser(), 1);
            assert!(in_browser1.is_recycled());

            // While page1 is still open on the in-place Profile directory, opening
            // page2 must NOT launch a second concurrent browser on the same directory.
            let (page2, in_browser2, _) = seat
                .new_page(Visibility::Visible, &mut budget, None)
                .await
                .expect("second page stays on browser 1 while page1 is open");
            assert_eq!(
                in_browser2.browser(),
                1,
                "in-place profile directory must not spawn a second concurrent browser while pages remain open"
            );
            assert_eq!(fake.connections(), 1);

            // Once all pages close, browser 1 closes completely and the next page
            // relaunches browser 2 on the same directory (with browser 1 already gone).
            let browser1 = seat.browser(1).expect("browser 1 tracked");
            drop((page1, in_browser1, page2, in_browser2));
            let (_page3, in_browser3, _) = seat
                .new_page(Visibility::Visible, &mut budget, None)
                .await
                .expect("third page relaunches on browser 2");
            assert_eq!(in_browser3.browser(), 2);
            assert_eq!(fake.connections(), 2);
            assert!(
                browser1.is_lost() && seat.browser(1).is_none(),
                "browser 1 must have finished closing before browser 2 launched"
            );

            drop(in_browser3);
            seat.close().await;
            pool.stop().await;
            drop(live);
        };
        tokio::join!(served, test);
    });
    fake.shutdown();
}
