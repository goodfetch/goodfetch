//! Handlers for all 18 Playwright locator actions and non-waiting questions
//! (ADRs 0019, 0023, 0085 and 0092): registers `locator.click`, `fill`,
//! `press`, `dblclick`, `tap`, `hover`, `check`, `uncheck`, `set_checked`,
//! `drag_to`, `clear`, `press_sequentially`, `select_option`, `select_text`,
//! `set_input_files`, `focus`, `blur`, `scroll_into_view_if_needed`, plus
//! `is_visible` and `is_hidden`.

use std::time::Duration;

use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::actions::{
    DblclickParams, DragToParams, ForceLocatorParams, LOCATOR_BLUR, LOCATOR_CHECK, LOCATOR_CLEAR,
    LOCATOR_DBLCLICK, LOCATOR_DRAG_TO, LOCATOR_FOCUS, LOCATOR_HOVER, LOCATOR_PRESS_SEQUENTIALLY,
    LOCATOR_SCROLL_INTO_VIEW_IF_NEEDED, LOCATOR_SELECT_OPTION, LOCATOR_SELECT_TEXT,
    LOCATOR_SET_CHECKED, LOCATOR_SET_INPUT_FILES, LOCATOR_TAP, LOCATOR_UNCHECK,
    LocatorActionParams, PressSequentiallyParams, SelectOptionParams, SelectedOptions,
    SetCheckedParams, SetInputFilesParams,
};
use goodfetch_protocol::page::{
    Acted, ClickParams, FillParams, LOCATOR_CLICK, LOCATOR_COUNT, LOCATOR_FILL, LOCATOR_IS_HIDDEN,
    LOCATOR_IS_VISIBLE, LOCATOR_PRESS, LocatorQueryParams, PressParams,
};

use super::{Pages, in_call};
use crate::guard::{self, Action, ClickOptions};

/// Maximum click count accepted by `locator.click`, matching `page.mouse.click`.
const MAX_CLICKS: u32 = 10;

/// Registers all locator action and non-waiting question handlers.
#[expect(
    clippy::too_many_lines,
    reason = "registers all 20 locator action and question handlers in one place"
)]
pub(super) fn with_locator_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_CLICK,
            move |params: ClickParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call((LOCATOR_CLICK.name, context.form()), async move {
                    let click_count = params.click_count.unwrap_or(1);
                    if !(1..=MAX_CLICKS).contains(&click_count) {
                        return Err(invalid(format!(
                            "`click_count` is {click_count}: give from 1 to {MAX_CLICKS} clicks"
                        )));
                    }
                    let opts = ClickOptions {
                        button: params.button.unwrap_or_default(),
                        click_count,
                        delay: millis(params.delay),
                    };
                    pages
                        .act(
                            LOCATOR_CLICK.name,
                            params.locator,
                            Ok(Action::Click(opts)),
                            params.force,
                            arrival_epoch,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_DBLCLICK,
            move |params: DblclickParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call((LOCATOR_DBLCLICK.name, context.form()), async move {
                    let opts = ClickOptions {
                        button: params.button.unwrap_or_default(),
                        click_count: 2,
                        delay: millis(params.delay),
                    };
                    pages
                        .act(
                            LOCATOR_DBLCLICK.name,
                            params.locator,
                            Ok(Action::Click(opts)),
                            params.force,
                            arrival_epoch,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_TAP,
            move |params: ForceLocatorParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call((LOCATOR_TAP.name, context.form()), async move {
                    pages
                        .act(
                            LOCATOR_TAP.name,
                            params.locator,
                            Ok(Action::Tap),
                            params.force,
                            arrival_epoch,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_HOVER,
            move |params: ForceLocatorParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call((LOCATOR_HOVER.name, context.form()), async move {
                    pages
                        .act(
                            LOCATOR_HOVER.name,
                            params.locator,
                            Ok(Action::Hover),
                            params.force,
                            arrival_epoch,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_CHECK,
            move |params: ForceLocatorParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call((LOCATOR_CHECK.name, context.form()), async move {
                    pages
                        .act(
                            LOCATOR_CHECK.name,
                            params.locator,
                            Ok(Action::Check(true)),
                            params.force,
                            arrival_epoch,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_UNCHECK,
            move |params: ForceLocatorParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call((LOCATOR_UNCHECK.name, context.form()), async move {
                    pages
                        .act(
                            LOCATOR_UNCHECK.name,
                            params.locator,
                            Ok(Action::Check(false)),
                            params.force,
                            arrival_epoch,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_SET_CHECKED,
            move |params: SetCheckedParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call((LOCATOR_SET_CHECKED.name, context.form()), async move {
                    pages
                        .act(
                            LOCATOR_SET_CHECKED.name,
                            params.locator,
                            Ok(Action::Check(params.checked)),
                            params.force,
                            arrival_epoch,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_DRAG_TO,
            move |params: DragToParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call((LOCATOR_DRAG_TO.name, context.form()), async move {
                    if params.locator.page_id != params.target.page_id {
                        return Err(invalid(
                            "drag source and target locators must belong to the same page"
                                .to_owned(),
                        ));
                    }
                    pages
                        .act(
                            LOCATOR_DRAG_TO.name,
                            params.locator,
                            Ok(Action::DragTo(params.target)),
                            params.force,
                            arrival_epoch,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_FILL,
            move |params: FillParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call((LOCATOR_FILL.name, context.form()), async move {
                    pages.fill(params, arrival_epoch, &context).await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_CLEAR,
            move |params: ForceLocatorParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call((LOCATOR_CLEAR.name, context.form()), async move {
                    pages
                        .act(
                            LOCATOR_CLEAR.name,
                            params.locator,
                            Ok(Action::Clear),
                            params.force,
                            arrival_epoch,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_PRESS,
            move |params: PressParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call((LOCATOR_PRESS.name, context.form()), async move {
                    let action = Action::press(&params.key, millis(params.delay));
                    pages
                        .act(
                            LOCATOR_PRESS.name,
                            params.locator,
                            action,
                            params.force,
                            arrival_epoch,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_PRESS_SEQUENTIALLY,
            move |params: PressSequentiallyParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call(
                    (LOCATOR_PRESS_SEQUENTIALLY.name, context.form()),
                    async move {
                        pages
                            .press_sequentially(params, arrival_epoch, &context)
                            .await
                    },
                )
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_SELECT_OPTION,
            move |params: SelectOptionParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call((LOCATOR_SELECT_OPTION.name, context.form()), async move {
                    for option in &params.values {
                        if option.value.is_none()
                            && option.label.is_none()
                            && option.index.is_none()
                        {
                            return Err(invalid(
                                "each option in `locator.select_option` must specify `value`, `label`, or `index`".to_owned(),
                            ));
                        }
                    }
                    let outcome = pages
                        .act_outcome(
                            LOCATOR_SELECT_OPTION.name,
                            params.locator,
                            Ok(Action::SelectOption(params.values)),
                            params.force,
                            arrival_epoch,
                            &context,
                        )
                        .await?;
                    Ok(SelectedOptions {
                        values: outcome.selected_values,
                    })
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_SELECT_TEXT,
            move |params: ForceLocatorParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call((LOCATOR_SELECT_TEXT.name, context.form()), async move {
                    pages
                        .act(
                            LOCATOR_SELECT_TEXT.name,
                            params.locator,
                            Ok(Action::SelectText),
                            params.force,
                            arrival_epoch,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_SET_INPUT_FILES,
            move |params: SetInputFilesParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call((LOCATOR_SET_INPUT_FILES.name, context.form()), async move {
                    pages.set_input_files(params, arrival_epoch, &context).await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_FOCUS,
            move |params: LocatorActionParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call((LOCATOR_FOCUS.name, context.form()), async move {
                    pages
                        .act(
                            LOCATOR_FOCUS.name,
                            params.locator,
                            Ok(Action::Focus),
                            None,
                            arrival_epoch,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_BLUR,
            move |params: LocatorActionParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call((LOCATOR_BLUR.name, context.form()), async move {
                    pages
                        .act(
                            LOCATOR_BLUR.name,
                            params.locator,
                            Ok(Action::Blur),
                            None,
                            arrival_epoch,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_SCROLL_INTO_VIEW_IF_NEEDED,
            move |params: LocatorActionParams, context: CallContext| {
                let arrival_epoch = pages.locator_handler_epoch(&params.locator.page_id);
                let pages = pages.clone();
                in_call(
                    (LOCATOR_SCROLL_INTO_VIEW_IF_NEEDED.name, context.form()),
                    async move {
                        pages
                            .act(
                                LOCATOR_SCROLL_INTO_VIEW_IF_NEEDED.name,
                                params.locator,
                                Ok(Action::ScrollIntoViewIfNeeded),
                                None,
                                arrival_epoch,
                                &context,
                            )
                            .await
                    },
                )
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_IS_VISIBLE,
            move |params: LocatorQueryParams, context: CallContext| {
                let pages = pages.clone();
                in_call((LOCATOR_IS_VISIBLE.name, context.form()), async move {
                    pages
                        .ask(
                            LOCATOR_IS_VISIBLE.name,
                            params.locator,
                            guard::Question::IsVisible,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let contribution = {
        let pages = pages.clone();
        contribution.with_handler(Handler::new(
            &LOCATOR_IS_HIDDEN,
            move |params: LocatorQueryParams, context: CallContext| {
                let pages = pages.clone();
                in_call((LOCATOR_IS_HIDDEN.name, context.form()), async move {
                    pages
                        .ask(
                            LOCATOR_IS_HIDDEN.name,
                            params.locator,
                            guard::Question::IsHidden,
                            &context,
                        )
                        .await
                })
            },
        ))
    };
    let pages = pages.clone();
    contribution.with_handler(Handler::new(
        &LOCATOR_COUNT,
        move |params: LocatorQueryParams, context: CallContext| {
            let pages = pages.clone();
            in_call((LOCATOR_COUNT.name, context.form()), async move {
                pages
                    .count(LOCATOR_COUNT.name, params.locator, &context)
                    .await
            })
        },
    ))
}

impl Pages {
    /// Types text or a bound Secret placeholder sequentially into
    /// `params.locator` (ADRs 0085 and 0092).
    pub(super) async fn press_sequentially(
        &self,
        params: PressSequentiallyParams,
        arrival_epoch: u64,
        context: &CallContext,
    ) -> Result<Acted, CallError> {
        let delay = millis(params.delay);
        let placeholder = if let Some(secret) = params.secret {
            if !params.text.is_empty() {
                return Err(invalid(
                    "pass either `text` or `secret` to `locator.press_sequentially`, not both"
                        .to_owned(),
                ));
            }
            Some(secret)
        } else {
            None
        };
        let action = if let Some(placeholder) = placeholder {
            let (page, _) = self
                .open(
                    &params.locator.page_id,
                    |page| Ok(Some(page.driver.action_deadline().clone())),
                    Some(context),
                )
                .await?;
            self.bound_secret(&page, &placeholder)
                .map(|secret| Action::PressSequentiallySecret {
                    bound: Box::new(secret),
                    delay,
                })
        } else {
            Ok(Action::PressSequentially {
                text: params.text,
                delay,
            })
        };
        self.act(
            LOCATOR_PRESS_SEQUENTIALLY.name,
            params.locator,
            action,
            params.force,
            arrival_epoch,
            context,
        )
        .await
    }
}

fn millis(millis: Option<u64>) -> Duration {
    Duration::from_millis(millis.unwrap_or(0))
}

fn invalid(why: String) -> CallError {
    CallError::protocol(ProtocolFailure::InvalidParams, why)
}
