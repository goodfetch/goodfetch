//! Input with no target (ADR 0085): `page.keyboard`, `page.mouse` and
//! `page.touchscreen`, for a canvas, a map or a key for whatever has focus.
//! Each call is a Gesture of its page, sent in its turn of the page's
//! Gesture order, with what the page's keyboard and mouse hold from the
//! calls before. No guard checks it, since it names no element: its
//! caller marks it unguarded in Provenance. It marks the page's send
//! window before its first input (ADR 0106) and waits for no navigation
//! it starts, as Playwright's do.

use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_protocol::page::input::MouseButton;

use crate::cdp::driver::PageDriver;
use crate::cdp::keys::{self, Key};
use crate::cdp::{CdpPage, Devices, MouseButtonAction, MouseClick, MouseMove, Press};
use crate::errors::{Call, stopped_by_person};
use crate::gesture_order::GestureStop;
use crate::guard::SentMark;
use crate::page_owner::PageOwner;

/// One call's input, its keys named and its counts checked.
pub(crate) enum Input {
    /// `page.keyboard.down` and `page.keyboard.up`: one key pressed down,
    /// or released.
    Key(Press, Key),
    /// `page.keyboard.press`: keys pressed down in order and released in
    /// the reverse order, `delay` apart.
    Press { keys: Vec<Key>, delay: Duration },
    /// `page.keyboard.type`: a text typed a character at a time, each key
    /// held `delay`.
    Type { text: String, delay: Duration },
    /// `page.keyboard.insert_text`: a text inserted whole.
    InsertText(String),
    /// `page.mouse.move`: the mouse moved to a point in some steps.
    Move { to: (f64, f64), steps: u32 },
    /// `page.mouse.down` and `page.mouse.up`: a button pressed down or
    /// released where the mouse is, the nth of a run of clicks.
    Button {
        press: Press,
        button: MouseButton,
        click_count: u32,
    },
    /// `page.mouse.click` and `page.mouse.dblclick`: clicks at a point,
    /// each button held `delay`, and `delay` between two.
    Click {
        at: (f64, f64),
        button: MouseButton,
        click_count: u32,
        delay: Duration,
    },
    /// `page.mouse.wheel`: the wheel turned where the mouse is.
    Wheel((f64, f64)),
    /// `page.touchscreen.tap`: a tap at a point.
    Tap((f64, f64)),
}

/// Arguments for dispatching an unguarded page input gesture via [`send`].
pub(crate) struct SendInputArgs<'a> {
    pub(crate) page: &'a PageDriver,
    pub(crate) owner: &'a PageOwner,
    pub(crate) sent: SentMark<'a>,
    pub(crate) operation: &'static str,
    pub(crate) input: Input,
    pub(crate) clock: &'a Clock,
    pub(crate) stop: GestureStop,
}

fn check_stop(stop: &GestureStop) -> Option<CallError> {
    stop.stopped_person()
        .map(|stopped| stopped_by_person(stopped.0))
}

async fn sleep_or_stop(clock: &Clock, duration: Duration, stop: &GestureStop) -> Option<CallError> {
    if let Some(err) = check_stop(stop) {
        return Some(err);
    }
    if duration.is_zero() {
        return None;
    }
    if !stop.is_active() {
        clock.sleep(duration).await;
        return None;
    }
    tokio::select! {
        biased;
        person = stop.stopped() => Some(stopped_by_person(person)),
        () = clock.sleep(duration) => None,
    }
}

async fn stop_with_release(
    cdp: &CdpPage,
    devices: &mut Devices,
    call: &Call,
    error: CallError,
) -> CallError {
    if devices.buttons != 0 || !devices.keys.is_empty() {
        let _ = cdp.release_held_devices(devices, call).await;
    }
    error
}

/// Sends `args.input` to `args.page` on its turn in `args.owner`, marking its
/// send window first.
///
/// # Errors
///
/// The page's owner's failure while it waits its turn, a failed mark,
/// `call_cancelled` if a person takes control of an Attended Session before
/// the gesture finishes, or the browser's failure as the call's code.
///
/// # Cancel safety
///
/// Dropping the future between two of a delayed input's sends leaves what
/// went out so: a key or a button pressed down stays down, as the page's
/// keyboard and mouse record.
#[expect(
    clippy::too_many_lines,
    reason = "dispatches every unguarded keyboard, mouse, and touch variant with matched press/release safe-point stops"
)]
pub(crate) async fn send(args: SendInputArgs<'_>) -> Result<(), CallError> {
    let SendInputArgs {
        page,
        owner,
        sent,
        operation,
        input,
        clock,
        stop,
    } = args;
    if let Some(err) = check_stop(&stop) {
        return Err(err);
    }
    let mut turn = if stop.is_active() {
        tokio::select! {
            biased;
            person = stop.stopped() => return Err(stopped_by_person(person)),
            turn = owner.turn() => turn?,
        }
    } else {
        owner.turn().await?
    };
    let cdp = CdpPage::of(page);
    let call = Call::Action { operation };
    let devices = turn.devices();
    // ADR 0151: check the turn stop immediately after acquiring GestureOrder.
    if let Some(err) = check_stop(&stop) {
        return Err(stop_with_release(&cdp, devices, &call, err).await);
    }
    sent.mark(operation).await?;
    match input {
        Input::Key(press, key) => {
            cdp.keys_going((press, &[key]), devices, &call).await?;
            if press == Press::Down
                && let Some(err) = check_stop(&stop)
            {
                return Err(stop_with_release(&cdp, devices, &call, err).await);
            }
            Ok(())
        }
        Input::Press { keys, delay } if delay.is_zero() => {
            cdp.press_held(&keys, devices, &call).await
        }
        Input::Press { mut keys, delay } => {
            cdp.keys_going((Press::Down, &keys), devices, &call).await?;
            let stopped = sleep_or_stop(clock, delay, &stop).await;
            keys.reverse();
            cdp.keys_going((Press::Up, &keys), devices, &call).await?;
            if let Some(err) = stopped.or_else(|| check_stop(&stop)) {
                return Err(stop_with_release(&cdp, devices, &call, err).await);
            }
            Ok(())
        }
        Input::Type { text, delay } => {
            send_typed(&cdp, &text, delay, devices, clock, &stop, &call).await
        }
        Input::InsertText(text) => cdp.insert_text(&text, &call).await,
        Input::Move { to, steps } if steps > 1 && stop.is_active() => {
            for point in crate::cdp::pointer_moves(devices.mouse, to, steps) {
                if let Some(err) = check_stop(&stop) {
                    return Err(stop_with_release(&cdp, devices, &call, err).await);
                }
                cdp.mouse_move(
                    MouseMove {
                        to: point,
                        steps: 1,
                    },
                    devices,
                    &call,
                )
                .await?;
            }
            Ok(())
        }
        Input::Move { to, steps } => {
            cdp.mouse_move(MouseMove { to, steps }, devices, &call)
                .await
        }
        Input::Button {
            press,
            button,
            click_count,
        } => {
            cdp.mouse_button(
                MouseButtonAction {
                    press,
                    button,
                    click_count,
                },
                devices,
                &call,
            )
            .await?;
            if press == Press::Down
                && let Some(err) = check_stop(&stop)
            {
                return Err(stop_with_release(&cdp, devices, &call, err).await);
            }
            Ok(())
        }
        Input::Click {
            at,
            button,
            click_count,
            delay,
        } if delay.is_zero() && (click_count <= 1 || !stop.is_active()) => {
            cdp.mouse_click(
                MouseClick {
                    to: at,
                    button,
                    click_count,
                },
                devices,
                &call,
            )
            .await
        }
        Input::Click {
            at,
            button,
            click_count,
            delay,
        } => {
            send_click_steps(
                &cdp,
                DelayedClick {
                    at,
                    button,
                    click_count,
                    delay,
                },
                devices,
                clock,
                &stop,
                &call,
            )
            .await
        }
        Input::Wheel(delta) => cdp.mouse_wheel(delta, devices, &call).await,
        Input::Tap(at) => cdp.touch_tap(at, devices, &call).await,
    }
}

/// Parameters for a multi-click sequence with optional inter-event delay.
struct DelayedClick {
    at: (f64, f64),
    button: MouseButton,
    click_count: u32,
    delay: Duration,
}

async fn send_typed(
    cdp: &CdpPage,
    text: &str,
    delay: Duration,
    devices: &mut Devices,
    clock: &Clock,
    stop: &GestureStop,
    call: &Call,
) -> Result<(), CallError> {
    if delay.is_zero() && !stop.is_active() {
        // The keys of each run of characters a key types go out as
        // one burst; any other character is inserted between two.
        let mut run = Vec::new();
        for character in text.chars() {
            if let Some(key) = keys::typed(character) {
                run.push(key);
                continue;
            }
            if !run.is_empty() {
                cdp.press_each(&run, devices, call).await?;
                run.clear();
            }
            cdp.insert_text(character.encode_utf8(&mut [0; 4]), call)
                .await?;
        }
        if run.is_empty() {
            Ok(())
        } else {
            cdp.press_each(&run, devices, call).await
        }
    } else if delay.is_zero() {
        for character in text.chars() {
            if let Some(err) = check_stop(stop) {
                return Err(stop_with_release(cdp, devices, call, err).await);
            }
            if let Some(key) = keys::typed(character) {
                cdp.press_held(std::slice::from_ref(&key), devices, call)
                    .await?;
            } else {
                cdp.insert_text(character.encode_utf8(&mut [0; 4]), call)
                    .await?;
            }
        }
        Ok(())
    } else {
        for character in text.chars() {
            if let Some(err) = check_stop(stop) {
                return Err(stop_with_release(cdp, devices, call, err).await);
            }
            if let Some(key) = keys::typed(character) {
                let key = std::slice::from_ref(&key);
                cdp.keys_going((Press::Down, key), devices, call).await?;
                let stopped = sleep_or_stop(clock, delay, stop).await;
                cdp.keys_going((Press::Up, key), devices, call).await?;
                if let Some(err) = stopped.or_else(|| check_stop(stop)) {
                    return Err(stop_with_release(cdp, devices, call, err).await);
                }
            } else {
                if let Some(err) = sleep_or_stop(clock, delay, stop).await {
                    return Err(stop_with_release(cdp, devices, call, err).await);
                }
                cdp.insert_text(character.encode_utf8(&mut [0; 4]), call)
                    .await?;
            }
        }
        Ok(())
    }
}

async fn send_click_steps(
    cdp: &CdpPage,
    action: DelayedClick,
    devices: &mut Devices,
    clock: &Clock,
    stop: &GestureStop,
    call: &Call,
) -> Result<(), CallError> {
    cdp.mouse_move(
        MouseMove {
            to: action.at,
            steps: 1,
        },
        devices,
        call,
    )
    .await?;
    for count in 1..=action.click_count {
        if count > 1 && !action.delay.is_zero() {
            if let Some(err) = sleep_or_stop(clock, action.delay, stop).await {
                return Err(stop_with_release(cdp, devices, call, err).await);
            }
        } else if let Some(err) = check_stop(stop) {
            return Err(stop_with_release(cdp, devices, call, err).await);
        }
        cdp.mouse_button(
            MouseButtonAction {
                press: Press::Down,
                button: action.button,
                click_count: count,
            },
            devices,
            call,
        )
        .await?;
        let stopped = if action.delay.is_zero() {
            None
        } else {
            sleep_or_stop(clock, action.delay, stop).await
        };
        // Always finish press and release as a matched pair (ADR 0151, #1960).
        cdp.mouse_button(
            MouseButtonAction {
                press: Press::Up,
                button: action.button,
                click_count: count,
            },
            devices,
            call,
        )
        .await?;
        if let Some(err) = stopped.or_else(|| check_stop(stop)) {
            return Err(stop_with_release(cdp, devices, call, err).await);
        }
    }
    Ok(())
}
