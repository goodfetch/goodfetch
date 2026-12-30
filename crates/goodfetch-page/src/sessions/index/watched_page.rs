//! Wraps an open page's [`PageDriver`] as an [`OrderedScreencastPage`] so Live
//! view holder input waits for any stopping Automation calls to drain and
//! takes the page's [`GestureOrder`](crate::gesture_order::GestureOrder)
//! (ADR 0151, #1960).

use std::sync::Arc;

use super::super::turn::SessionTurn;
use crate::cdp::driver::PageDriver;
use crate::cdp::live_view::{HolderTurnAcquirer, OrderedScreencastPage, ScreencastPage};
use crate::page_owner::PageOwner;

pub(super) fn watched_page(
    driver: &PageDriver,
    owner: &PageOwner,
    turn: Option<&SessionTurn>,
) -> Arc<dyn ScreencastPage> {
    let owner = owner.clone();
    let turn = turn.cloned();
    let order = HolderTurnAcquirer::new(move || {
        let owner = owner.clone();
        let turn = turn.clone();
        async move {
            if let Some(turn) = turn {
                turn.wait_stopping_drained().await;
            }
            owner.holder_turn().await.ok()
        }
    });
    Arc::new(OrderedScreencastPage::new(driver.clone(), order))
}
