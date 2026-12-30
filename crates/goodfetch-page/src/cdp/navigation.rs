//! The primitives a Page's navigation sends and follows (ADR 0146): the
//! history entry it goes to, the command that starts it and the page's
//! events it follows until it ends or reaches the state it waits for, and a
//! renderer that crashed under it told apart.

use goodfetch_cdp::generated::page;
use goodfetch_cdp::{Failure, Subscription};
use goodfetch_engine::CallError;
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::page::WaitUntil;

use super::CdpPage;
use super::driver::detached;
use super::driver::navigation::{
    Arrived, ArrivedDocument, Ended, Expected, Followed, Navigation, abandoned, navigated,
};

use crate::errors::Call;

/// Where a navigation goes: its URL, and the command that goes there.
pub(crate) struct Going {
    url: String,
    step: Step,
}

/// The command that starts a navigation.
enum Step {
    /// `Page.navigate`.
    Navigate,
    /// `Page.reload`.
    Reload,
    /// `Page.navigateToHistoryEntry` to this entry.
    Entry(i64),
}

impl Going {
    /// A navigation to `url`.
    pub(crate) fn to(url: &str) -> Self {
        Self {
            url: url.to_owned(),
            step: Step::Navigate,
        }
    }

    /// The URL it goes to.
    pub(crate) fn url(&self) -> &str {
        &self.url
    }
}

/// The page's events a navigation follows, read from before it starts.
pub(crate) struct NavigationEvents(Subscription);

impl CdpPage {
    /// Where a navigation `offset` entries away in the page's history goes:
    /// the current entry again for 0, by a reload; none for an entry the
    /// page does not have.
    ///
    /// # Errors
    ///
    /// The browser's failure as reading the history's code.
    pub(crate) async fn history_entry(&self, offset: i64) -> Result<Option<Going>, CallError> {
        let history = self
            .page
            .command_for(&page::GetNavigationHistoryParams {}, &Call::History)
            .await?;
        let Some(entry) = usize::try_from(history.current_index + offset)
            .ok()
            .and_then(|index| history.entries.get(index))
        else {
            return Ok(None);
        };
        let step = if offset == 0 {
            Step::Reload
        } else {
            Step::Entry(entry.id)
        };
        Ok(Some(Going {
            url: entry.url.clone(),
            step,
        }))
    }

    /// The page's events from now, which a navigation opens before it
    /// starts, so it misses none of its own.
    pub(crate) fn navigation_events(&self) -> NavigationEvents {
        NavigationEvents(self.page.events())
    }

    /// Starts the navigation `going` names, as the call `call`, and follows
    /// it through `events`, read while its command runs too, until it ends
    /// or reaches the state `wait_until` names. `superseded` says the
    /// engine started another navigation of the page after it.
    ///
    /// # Errors
    ///
    /// The code of `call` when the browser refused its command or its
    /// connection ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future leaves the navigation to go on in the browser.
    pub(crate) async fn navigate(
        &self,
        going: &Going,
        events: &mut NavigationEvents,
        (call, wait_until): (&Call, WaitUntil),
        superseded: &(impl Fn() -> bool + Sync),
    ) -> Result<Result<Arrived, Ended>, CallError> {
        let command = async {
            Ok(match going.step {
                Step::Navigate => {
                    let answer = self
                        .page
                        .command_for(
                            &page::NavigateParams {
                                url: going.url.clone(),
                                referrer: None,
                                transition_type: None,
                                frame_id: None,
                                referrer_policy: None,
                            },
                            call,
                        )
                        .await?;
                    let outcome = navigated(&going.url, answer, superseded());
                    if matches!(outcome, Ok(Some(_))) {
                        self.page.cross_document_navigation_started();
                    }
                    outcome
                }
                Step::Reload => {
                    self.page
                        .command_for(&page::ReloadParams::default(), call)
                        .await?;
                    self.page.cross_document_navigation_started();
                    Ok(Some(Expected::FirstStarted))
                }
                Step::Entry(entry_id) => {
                    self.page
                        .command_for(&page::NavigateToHistoryEntryParams { entry_id }, call)
                        .await?;
                    self.page.cross_document_navigation_started();
                    Ok(Some(Expected::FirstStarted))
                }
            })
        };
        self.follow(command, &mut events.0, call, wait_until, superseded)
            .await
    }

    /// Clears stored site data for `origin` and performs a tracked uncached
    /// reload (when `use_reload` is `true`, `Page.reload { ignore_cache: true }`)
    /// or navigation (when `use_reload` is `false`, `Page.navigate(url)` after
    /// cache clearance, e.g. when the first-served page mutated its URL with
    /// `history.replaceState`), invoking `before_navigation` right before the
    /// navigation command so `SuppressingReloads` stays active throughout
    /// `Storage.clearDataForOrigin` and transitions to `Refetching` only when
    /// the single refetch navigation starts. Bounded by `action_deadline` so
    /// hung subresources or `window.stop()+reload` never hang indefinitely
    /// (ADR 0052; #1071).
    pub(crate) async fn clear_site_data_and_reload_uncached(
        &self,
        origin: &str,
        url: &str,
        use_reload: bool,
        before_navigation: impl FnOnce(),
    ) -> Result<Option<ArrivedDocument>, CallError> {
        let call = Call::Navigation {
            url: url.to_owned(),
        };
        if !origin.is_empty() {
            self.page
                .within(
                    Some(self.page.action_deadline()),
                    WaitedFor::LOAD,
                    self.page.command_for(
                        &goodfetch_cdp::generated::storage::ClearDataForOriginParams {
                            origin: origin.to_owned(),
                            storage_types: "all".to_owned(),
                        },
                        &call,
                    ),
                )
                .await??;
        }
        self.navigate_or_reload_uncached(url, use_reload, "reload", before_navigation)
            .await
    }

    /// Restores a refused Wall refetch back to `url` through a full
    /// cross-document navigation (`Page.reload` when the frame still sits on
    /// the same base URL, else `Page.navigate`) so the browser destroys the
    /// refused page's `LocalDOMWindow` and any scheduled reload timers while
    /// Interception fulfills `url` locally with the first-served document
    /// (ADR 0052; #1071).
    pub(crate) async fn restore_document_via_navigation(
        &self,
        same_base_url: bool,
        url: &str,
    ) -> Result<Option<ArrivedDocument>, CallError> {
        self.navigate_or_reload_uncached(url, same_base_url, "restore", || {})
            .await
    }

    /// Starts an uncached `Page.reload` (when `use_reload` is `true`) or
    /// `Page.navigate(url)` and follows it until `WaitUntil::Load` or
    /// `Page.frameStoppedLoading`, bounded by `action_deadline` (ADR 0052; #1071).
    async fn navigate_or_reload_uncached(
        &self,
        url: &str,
        use_reload: bool,
        kind: &str,
        before_navigation: impl FnOnce(),
    ) -> Result<Option<ArrivedDocument>, CallError> {
        let call = Call::Navigation {
            url: url.to_owned(),
        };
        let mut events = self.navigation_events();
        before_navigation();
        let command = async {
            if use_reload {
                self.page
                    .command_for(
                        &page::ReloadParams {
                            ignore_cache: Some(true),
                            script_to_evaluate_on_load: None,
                            loader_id: None,
                        },
                        &call,
                    )
                    .await?;
                self.page.cross_document_navigation_started();
                Ok(Ok(Some(Expected::FirstStarted)))
            } else {
                let answer = self
                    .page
                    .command_for(
                        &page::NavigateParams {
                            url: url.to_owned(),
                            referrer: None,
                            transition_type: None,
                            frame_id: None,
                            referrer_policy: None,
                        },
                        &call,
                    )
                    .await?;
                let outcome = navigated(url, answer, false);
                if matches!(outcome, Ok(Some(_))) {
                    self.page.cross_document_navigation_started();
                }
                Ok(outcome)
            }
        };
        match Box::pin(self.page.within(
            Some(self.page.action_deadline()),
            WaitedFor::LOAD,
            self.follow_with(
                Navigation::of(self.page.main_frame().clone()).finish_on_stopped(),
                command,
                &mut events.0,
                &call,
                WaitUntil::Load,
                &|| false,
            ),
        ))
        .await??
        {
            Ok(Arrived::Document(doc)) => Ok(doc.map(|doc| *doc)),
            Ok(Arrived::Download { .. }) => Ok(None),
            Err(ended) => Err(CallError::new(
                &goodfetch_protocol::page::NAVIGATION_FAILED,
                format!("wall refetch {kind} of `{url}` did not finish ({ended:?})"),
                &goodfetch_protocol::page::NavigationFailedDetails {
                    url: Some(url.to_owned()),
                    error: Some(format!("{ended:?}")),
                },
            )),
        }
    }

    /// Replaces the main frame's document HTML directly via
    /// `Page.setDocumentContent`, used as a fallback if navigation-backed
    /// restore of a refused Wall refetch cannot run (ADR 0052; #1071).
    pub(crate) async fn set_document_content(&self, html: &str) -> Result<(), CallError> {
        let call = Call::Navigation {
            url: "about:blank".to_owned(),
        };
        self.page
            .command_for(
                &page::SetDocumentContentParams {
                    frame_id: self.page.main_frame().clone(),
                    html: html.to_owned(),
                },
                &call,
            )
            .await
            .map(drop)
    }

    /// Follows the navigation `command` starts through the page's `events`,
    /// read while the command runs too, until it ends or reaches the state
    /// `wait_until` names.
    async fn follow(
        &self,
        command: impl Future<Output = Result<Result<Option<Expected>, Ended>, CallError>>,
        events: &mut Subscription,
        call: &Call,
        wait_until: WaitUntil,
        superseded: impl Fn() -> bool,
    ) -> Result<Result<Arrived, Ended>, CallError> {
        self.follow_with(
            Navigation::of(self.page.main_frame().clone()),
            command,
            events,
            call,
            wait_until,
            superseded,
        )
        .await
    }

    async fn follow_with(
        &self,
        mut navigation: Navigation,
        command: impl Future<Output = Result<Result<Option<Expected>, Ended>, CallError>>,
        events: &mut Subscription,
        call: &Call,
        wait_until: WaitUntil,
        superseded: impl Fn() -> bool,
    ) -> Result<Result<Arrived, Ended>, CallError> {
        let command = self.page.after_events(command);
        let (outcome, expected) = match navigation
            .follow(command, events, wait_until, &superseded)
            .await?
        {
            Followed::Ended { outcome, expected } => (outcome, expected),
            Followed::Disconnected => {
                return Err(self.page.raised(call, &Failure::Disconnected).await);
            }
        };
        match outcome {
            Err(Ended::Failed(error)) if abandoned(&error) => {
                if self.renderer_crashed(events, &mut navigation, call).await? {
                    return Ok(Err(Ended::Crashed));
                }
                // Every event the browser sent before the renderer answered
                // is read now: a navigation the page started that cancelled
                // this one has started by then.
                Ok(Err(expected
                    .and_then(|expected| navigation.outcome(&expected, wait_until, superseded()))
                    .and_then(Result::err)
                    .unwrap_or(Ended::Failed(error))))
            }
            outcome => Ok(outcome),
        }
    }

    /// Whether the renderer of a navigation the browser abandoned crashed;
    /// else it is the browser's own failure of it, such as for an answer
    /// with no document, or a navigation the page started superseded it.
    /// The pinned Chromium abandons the navigation of a renderer that
    /// crashes before it reports the crash, once the crash's dump is
    /// written (~200 ms idle, longer under load), so the page's renderer is
    /// asked for its frame tree, the main frame's events read meanwhile: a
    /// live one answers, and a crashed one never does before its crash is
    /// reported. A target the browser detached meanwhile, as when the
    /// engine closes its browser, did not crash: the frame tree's answer,
    /// failed with it, ends the check, so the navigation raises its own
    /// failure, such as a Limit's that stopped the Run.
    async fn renderer_crashed(
        &self,
        events: &mut Subscription,
        navigation: &mut Navigation,
        call: &Call,
    ) -> Result<bool, CallError> {
        let alive = self.page.command(&page::GetFrameTreeParams {});
        let mut alive = std::pin::pin!(alive);
        let mut reading = true;
        loop {
            if navigation.crashed() {
                return Ok(true);
            }
            tokio::select! {
                biased;
                event = events.next(), if reading => match event {
                    Some(event) => navigation.feed(&event),
                    None if detached(events) => reading = false,
                    None => return Err(self.page.raised(call, &Failure::Disconnected).await),
                },
                answered = &mut alive => return match answered {
                    Err(Failure::Disconnected) => {
                        Err(self.page.raised(call, &Failure::Disconnected).await)
                    }
                    Ok(_) | Err(_) => Ok(false),
                },
            }
        }
    }
}
