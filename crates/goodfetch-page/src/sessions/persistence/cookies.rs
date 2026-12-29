//! Session cookie read and mutation operations (`session.cookies`,
//! `session.add_cookies`, `session.clear_cookies`; ADR 0092; #746, #5212).

use goodfetch_engine::run::strict_http_browser_required;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::page::SessionId;

use crate::sessions::Sessions;
use crate::sessions::recovery_report::PersistContext;

impl Sessions {
    /// Reads the Session's cookies from its browser context (ADR 0092; #746).
    pub(crate) async fn get_cookies(
        &self,
        session_id: &SessionId,
        context: &CallContext,
    ) -> Result<Vec<goodfetch_protocol::page::storage::Cookie>, CallError> {
        let open = self.session(session_id, context).await?;
        if open.run.identity.is_strict_http() {
            return Err(strict_http_browser_required(
                goodfetch_protocol::page::storage::SESSION_COOKIES.name,
            ));
        }
        open.lend.lend_teardown.wait().await;
        open.life.call().await?;
        if let Some(failed) = open.reopen_failed.get() {
            return Err(failed.clone());
        }
        open.check_usable(session_id)?;
        self.ensure_borrowed_browser_claimed(&open).await?;
        open.seat.get_cookies().await
    }

    /// Adds cookies to the Session's browser context (ADR 0092; #746).
    pub(crate) async fn add_cookies(
        &self,
        session_id: &SessionId,
        cookies: Vec<goodfetch_protocol::page::storage::NewCookie>,
        context: &CallContext,
    ) -> Result<(), CallError> {
        let open = self.session(session_id, context).await?;
        if open.run.identity.is_strict_http() {
            return Err(strict_http_browser_required(
                goodfetch_protocol::page::storage::SESSION_ADD_COOKIES.name,
            ));
        }
        open.lend.lend_teardown.wait().await;
        open.life.call().await?;
        if let Some(failed) = open.reopen_failed.get() {
            return Err(failed.clone());
        }
        open.check_usable(session_id)?;
        self.ensure_borrowed_browser_claimed(&open).await?;
        open.seat.add_cookies(cookies).await?;
        let persist = PersistContext::without_input(
            goodfetch_protocol::page::storage::SESSION_ADD_COOKIES.name,
        );
        self.capture_and_persist_session(&open, persist).await
    }

    /// Clears matching cookies from the Session's browser context (ADR 0092; #746).
    pub(crate) async fn clear_cookies<F>(
        &self,
        session_id: &SessionId,
        clear_all: bool,
        should_delete: F,
        context: &CallContext,
    ) -> Result<(), CallError>
    where
        F: Fn(&goodfetch_protocol::page::storage::Cookie) -> bool + Sync,
    {
        let open = self.session(session_id, context).await?;
        if open.run.identity.is_strict_http() {
            return Err(strict_http_browser_required(
                goodfetch_protocol::page::storage::SESSION_CLEAR_COOKIES.name,
            ));
        }
        open.lend.lend_teardown.wait().await;
        open.life.call().await?;
        if let Some(failed) = open.reopen_failed.get() {
            return Err(failed.clone());
        }
        open.check_usable(session_id)?;
        self.ensure_borrowed_browser_claimed(&open).await?;
        open.seat.clear_cookies(clear_all, should_delete).await?;
        let persist = PersistContext::without_input(
            goodfetch_protocol::page::storage::SESSION_CLEAR_COOKIES.name,
        );
        self.capture_and_persist_session(&open, persist).await
    }
}
