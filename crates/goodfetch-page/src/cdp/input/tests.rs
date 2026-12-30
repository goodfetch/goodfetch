use rstest::rstest;
use serde_json::json;

use super::moves;
use crate::cdp::driver::replay;
use crate::cdp::{CdpPage, keys};
use crate::errors::Call;
use crate::gesture_order::Devices;
use crate::live_run::played_page;

/// A move goes from where the mouse is to its point in evenly spaced
/// steps, the last on the point, as Playwright's `mouse.move` does.
#[rstest]
#[case::one_step(1, vec![(30.0, 50.0)])]
#[case::no_step_as_one(0, vec![(30.0, 50.0)])]
#[case::four_steps(4, vec![(15.0, 20.0), (20.0, 30.0), (25.0, 40.0), (30.0, 50.0)])]
fn a_move_reaches_its_point_in_even_steps(#[case] steps: u32, #[case] expected: Vec<(f64, f64)>) {
    assert_eq!(
        moves((10.0, 10.0), (30.0, 50.0), steps).collect::<Vec<_>>(),
        expected
    );
}

/// Flushing a full 64-event burst in [`CdpPage::press_each`] happens before
/// calling `keys::press` for the next key, so if the preceding burst fails,
/// `devices.keys` is not mutated for keys that were never queued (#1022).
#[test]
fn press_each_does_not_mutate_devices_keys_ahead_of_a_failing_burst() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection) = played_page();
        let cdp = CdpPage::of(&driver);
        let call = Call::Action {
            operation: "locator.press_sequentially",
        };
        let mut devices = Devices::default();
        // Hold `Control` beforehand; pressing `Control` as the 33rd key (event
        // #65, start of burst #2) would release `Control` from `devices.keys`
        // if `keys::press` ran before flushing burst #1.
        devices.keys.push("Control".to_owned());
        let mut sequence = vec![keys::key("a").expect("valid key"); 32];
        sequence.push(keys::key("Control").expect("valid key"));

        let outcome = {
            let fut = cdp.press_each(&sequence, &mut devices, &call);
            tokio::pin!(fut);
            let mut seen = 0usize;
            loop {
                tokio::select! {
                    biased;
                    res = &mut fut => break res,
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        seen += 1;
                        let reply = if seen == 1 {
                            json!({
                                "id": command["id"],
                                "sessionId": replay::SESSION,
                                "error": { "code": -32000, "message": "burst failed" }
                            })
                        } else {
                            replay::answer(&command, json!({}))
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        };

        assert!(outcome.is_err(), "expected burst error, got {outcome:?}");
        assert_eq!(
            devices.keys,
            vec!["Control".to_owned()],
            "failing burst #1 must leave devices.keys untouched for unsent key #33"
        );
        drop((driver, played));
        connection.await;
    });
}
