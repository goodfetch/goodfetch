//! Domain operations on [`PageOwner`] (ADR 0146): intent-revealing methods
//! covering task spawning, synchronous call-arrival arming, waits,
//! Interception coordination, lost-login recovery, Challenge ladder gating,
//! Consent prompt walls, live hiding, and Page event publication without
//! exposing raw sub-state handles.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_engine::CallError;
use goodfetch_engine::client::Client;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::egress::Navigator;
use goodfetch_engine::events::{Events, ModelScopeHold};
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::url_pattern::UrlPattern;
use goodfetch_protocol::catalog::Event;
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::page::events::{PageEventName, PageExchange, PageRequest};
use goodfetch_protocol::page::files::FileChooserId;
use goodfetch_protocol::page::locator_handler::PageAddLocatorHandlerParams;
use goodfetch_protocol::page::route::UrlMatcher;
use goodfetch_protocol::page::waits::{LoadState, Reached};
use goodfetch_protocol::page::{BodyHandle, PageId, PageResponse, SessionId};
use serde::Serialize;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{InChallengeGuard, InFlightGestureGuard, InRecoveryGuard, PageOwner};
use crate::cdp::FrameId;
use crate::consent_walls::{VerdictWait, Wall};
use crate::dialogs::Armed as ArmedDialog;
use crate::hiding::Hidden;
use crate::init_scripts::{Pending as PendingInitScript, Registered as RegisteredInitScript};
use crate::interception::{
    AppliedScriptlets, Armed as ArmedRoute, Cosmetic, DiscoveryArmed, DiscoveryCapture,
    EngineRequests, FilesAllowed, Interception, Lists, ListsOff, OwnFetchSent, Scope,
    WallRefetchGuard,
};
use crate::locator_handlers::{ActiveLocatorHandlerGuard, ArmedLocatorHandler, LocatorHandler};
use crate::page_events::{
    HumanPauseEventHold, Listening, PendingFileChooser, Requested, WaitDeadline,
};
use crate::page_value::{BrowserSampleFacts, Observer, OwnFetch, RemovedFields};
use crate::placeholders::HeaderPlaceholders;

impl PageOwner {
    // ── Tasks & request identity ────────────────────────────────────────────

    /// Spawns a child task under this Page owner's task tracker.
    pub(crate) fn spawn_task(&self, future: impl Future<Output = ()> + Send + 'static) {
        self.parts.tasks.spawn(future);
    }

    /// Returns a child cancellation token cancelled when this Page owner stops.
    pub(crate) fn child_token(&self) -> CancellationToken {
        self.parts.tasks.owner().child_token()
    }

    /// Waits until this Page owner's task tracker is cancelled.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting with no side effects.
    pub(crate) async fn cancelled(&self) {
        self.parts.tasks.owner().cancelled().await;
    }

    /// Subscribes to the Page ID of the request this Page currently serves.
    pub(crate) fn subscribe_page_id(&self) -> watch::Receiver<PageId> {
        self.parts.request.page_id.subscribe()
    }

    /// Returns the Page ID of the request this Page currently serves.
    pub(crate) fn current_page_id(&self) -> PageId {
        self.parts.request.page_id.borrow().clone()
    }

    // ── Synchronous call-arrival arming & settling/arming waits ─────────────

    /// Arms a `page.on` event listener synchronously on call arrival.
    pub(crate) fn listen_event(&self, event: PageEventName, for_model: bool) -> Listening {
        self.parts.request.events.listen(event, for_model)
    }

    /// Arms a page-scoped `page.route` handler synchronously on call arrival.
    pub(crate) fn arm_route(
        &self,
        matcher: &UrlMatcher,
        client: &Client,
        call: &RequestId,
    ) -> Result<ArmedRoute, CallError> {
        Interception::arm(
            Scope::Page(&self.parts.request.interception),
            matcher,
            client,
            call,
        )
    }

    /// Arms a `page.on_dialog` handler synchronously on call arrival.
    pub(crate) fn arm_dialog(
        &self,
        client: &Client,
        call: &RequestId,
    ) -> Result<ArmedDialog, CallError> {
        self.parts.request.dialogs.arm(client, call)
    }

    /// Arms a `page.add_locator_handler` handler synchronously on call arrival.
    pub(crate) fn arm_locator_handler(
        &self,
        params: PageAddLocatorHandlerParams,
        client: &Client,
        call: &RequestId,
    ) -> Result<ArmedLocatorHandler, CallError> {
        self.parts
            .request
            .locator_handlers
            .arm(params, client, call)
    }

    /// Lock-free check whether any locator handler is registered on this Page.
    pub(crate) fn has_locator_handlers(&self) -> bool {
        self.parts.request.locator_handlers.has_handlers()
    }

    /// Lock-free read of the page's monotonic locator-handler epoch
    /// (even = idle, odd = active handler).
    pub(crate) fn locator_handler_epoch(&self) -> u64 {
        self.parts.request.locator_handlers.epoch()
    }

    /// Whether a locator handler turn is currently executing on this Page.
    pub(crate) fn is_locator_handler_running(&self) -> bool {
        self.parts.request.locator_handlers.is_running()
    }

    /// Subscribes to this Page's monotonic locator-handler epoch (for Guard
    /// turn yield fast path).
    pub(crate) fn locator_handler_epoch_watch(&self) -> watch::Receiver<u64> {
        self.parts.request.locator_handlers.epoch_watch()
    }

    /// Returns a snapshot of armed locator handlers in registration order,
    /// without locking when none are registered or one is already running.
    pub(crate) fn locator_handlers_snapshot(&self) -> Vec<Arc<LocatorHandler>> {
        self.parts.request.locator_handlers.snapshot()
    }

    /// Enters the single-handler-at-a-time execution guard for this Page.
    pub(crate) fn enter_locator_handler(&self) -> Option<ActiveLocatorHandlerGuard> {
        self.parts.request.locator_handlers.enter_running()
    }

    /// Records one successful run of `handler`, auto-removing it if its
    /// `times` budget reached zero.
    pub(crate) fn record_locator_handler_success(&self, handler: &Arc<LocatorHandler>) {
        self.parts.request.locator_handlers.record_success(handler);
    }

    /// Removes `handler` from this Page and ends its subscription cleanly.
    pub(crate) fn remove_locator_handler(&self, handler: &Arc<LocatorHandler>) {
        self.parts.request.locator_handlers.remove(handler);
    }

    /// Marks one `page.add_init_script` registration in flight synchronously on
    /// call arrival so subsequent calls wait via [`Self::init_scripts_settling`].
    pub(crate) fn begin_init_script(&self) -> PendingInitScript {
        self.parts.request.init_scripts.begin()
    }

    /// Registers `source` as an init script for `page_id`, releasing `pending`
    /// once registered.
    pub(crate) fn register_init_script(
        &self,
        source: String,
        pending: PendingInitScript,
        page_id: &PageId,
    ) -> impl Future<Output = Result<RegisteredInitScript, CallError>> + Send + use<> {
        self.parts
            .request
            .init_scripts
            .register(source, pending, page_id)
    }

    /// Returns a wait until no init script is in flight, or `None` when settled.
    pub(crate) fn init_scripts_settling(&self) -> Option<impl Future<Output = ()> + Send + use<>> {
        self.parts.request.init_scripts.settling()
    }

    /// Returns a wait until no `page.on` listener is still enabling `Runtime`,
    /// or `None` when settled.
    pub(crate) fn events_arming(&self) -> Option<impl Future<Output = ()> + Send + use<>> {
        self.parts.request.events.arming()
    }

    /// Removes init scripts asynchronously during Spare release cleanup.
    pub(crate) async fn remove_init_scripts_for_release(&self) -> bool {
        self.parts.request.init_scripts.remove_for_release().await
    }

    // ── Page events, waits, documents & bodies ──────────────────────────────

    /// Resolves a wait call's `timeout` parameter against the Page's wait deadline.
    #[expect(
        clippy::option_option,
        reason = "the param's three states as the protocol carries them (ADR 0080)"
    )]
    pub(crate) fn wait_deadline(
        &self,
        timeout: Option<Option<u64>>,
    ) -> Result<WaitDeadline, CallError> {
        self.parts.request.events.wait_deadline(timeout)
    }

    /// Arms a `page.wait_for_request` waiter synchronously on call arrival.
    pub(crate) fn wait_for_request(
        &self,
        pattern: Option<UrlPattern>,
        deadline: WaitDeadline,
        for_model: bool,
    ) -> impl Future<Output = Result<PageRequest, CallError>> + use<> {
        self.parts
            .request
            .events
            .wait_for_request(pattern, deadline, for_model)
    }

    /// Arms a `page.wait_for_response` waiter synchronously on call arrival.
    pub(crate) fn wait_for_response(
        &self,
        pattern: Option<UrlPattern>,
        deadline: WaitDeadline,
        for_model: bool,
    ) -> impl Future<Output = Result<PageExchange, CallError>> + use<> {
        self.parts
            .request
            .events
            .wait_for_response(pattern, deadline, for_model)
    }

    /// Arms a `page.wait_for_request_finished` waiter synchronously on call arrival.
    pub(crate) fn wait_for_request_finished(
        &self,
        pattern: Option<UrlPattern>,
        form: Form,
        deadline: WaitDeadline,
        for_model: bool,
    ) -> impl Future<Output = Result<PageExchange, CallError>> + use<> {
        self.parts
            .request
            .events
            .wait_for_request_finished(pattern, form, deadline, for_model)
    }

    /// Arms a `page.wait_for_url` waiter (not withheld during a Human pause).
    pub(crate) fn wait_for_url(
        &self,
        pattern: UrlPattern,
        wait_until: LoadState,
        deadline: WaitDeadline,
    ) -> impl Future<Output = Result<Reached, CallError>> + use<> {
        self.parts
            .request
            .events
            .wait_for_url(pattern, wait_until, deadline)
    }

    /// Arms a `page.wait_for_url` waiter synchronously on call arrival.
    pub(crate) fn wait_for_url_for(
        &self,
        pattern: UrlPattern,
        wait_until: LoadState,
        deadline: WaitDeadline,
        for_model: bool,
    ) -> impl Future<Output = Result<Reached, CallError>> + use<> {
        self.parts
            .request
            .events
            .wait_for_url_for(pattern, wait_until, deadline, for_model)
    }

    /// Arms a `page.wait_for_load_state` waiter synchronously on call arrival.
    pub(crate) fn wait_for_load_state(
        &self,
        state: LoadState,
        deadline: WaitDeadline,
        for_model: bool,
    ) -> impl Future<Output = Result<Reached, CallError>> + use<> {
        self.parts
            .request
            .events
            .wait_for_load_state_for(state, deadline, for_model)
    }

    /// Waits for a newly committed main-frame document after `after_loader` to
    /// reach `state`.
    pub(crate) async fn wait_for_new_document(
        &self,
        after_loader: &str,
        state: LoadState,
    ) -> Option<(String, PageResponse, SystemTime)> {
        self.parts
            .request
            .events
            .wait_for_new_document(after_loader, state)
            .await
    }

    /// Records a navigation document's `document.characterSet` on `request_id`
    /// and reconciles any already-kept [`BodyHandle`] in place (ADR 0119).
    pub(crate) fn record_document_encoding(&self, request_id: &str, encoding: &str) {
        self.parts
            .request
            .events
            .record_document_encoding(request_id, encoding);
    }

    /// Returns any already-kept body handle for `request_id`.
    pub(crate) fn kept_response_body(
        &self,
        request_id: &str,
    ) -> Option<Result<BodyHandle, CallError>> {
        self.parts.request.events.kept(request_id)
    }

    /// Reads the response body for `request_id` within `deadline`.
    pub(crate) async fn read_response_body(
        &self,
        request_id: &str,
        form: Form,
        deadline: WaitDeadline,
    ) -> Result<BodyHandle, CallError> {
        self.parts
            .request
            .events
            .body(request_id, form, deadline)
            .await
    }

    /// Reads a response body as lossy UTF-8 text from staged wire bytes or CDP.
    pub(crate) async fn response_body_text(&self, request_id: &str) -> Option<String> {
        self.parts
            .request
            .events
            .response_body_text(request_id)
            .await
    }

    /// Stores a `page.request` response body for subsequent `response.body` calls.
    pub(crate) fn keep_requested_body(&self, request_id: String, body: Requested) {
        self.parts.request.events.keep_requested(request_id, body);
    }

    /// Returns the active response observer for the current request, if any.
    pub(crate) fn response_observer(&self) -> Option<Observer> {
        self.parts.request.events.observer()
    }

    /// Flushes and detaches the active response observer before release or close.
    pub(crate) async fn flush_observer(&self) {
        self.parts.request.events.flush_observer().await;
    }

    /// Returns the current committed main-frame document `(loader, response, received)`.
    pub(crate) fn current_document(&self) -> Option<(String, PageResponse, SystemTime)> {
        self.parts.request.events.document()
    }

    /// Returns the loader ID of the current committed main-frame document, even
    /// for non-HTTP documents (`about:blank`, `blob:`, `data:`) that have no
    /// `Network.responseReceived` entry (zero locks or CDP calls).
    pub(crate) fn current_document_loader(&self) -> Option<String> {
        self.parts.request.events.document_loader()
    }

    /// Last known URL of the page's main frame, read purely from in-memory
    /// state with zero CDP commands.
    pub(crate) fn current_url(&self) -> Option<String> {
        self.parts.request.events.current_url()
    }

    /// Looks up a previously opened file chooser by its [`FileChooserId`]
    /// without consuming it.
    pub(crate) fn file_chooser(&self, id: &FileChooserId) -> Option<PendingFileChooser> {
        self.parts.request.events.file_chooser(id)
    }

    /// Consumes a pending file chooser by its [`FileChooserId`] so each handle
    /// can be answered at most once.
    pub(crate) fn take_file_chooser(&self, id: &FileChooserId) -> Option<PendingFileChooser> {
        self.parts.request.events.take_file_chooser(id)
    }

    /// Returns the current main-frame document generation counter.
    pub(crate) fn document_generation(&self) -> u64 {
        self.parts.request.events.document_generation()
    }

    /// Waits until the main frame commits a document past `baseline`.
    pub(crate) async fn wait_for_document_change_since(&self, baseline: u64) {
        self.parts
            .request
            .events
            .wait_for_document_change_since(baseline)
            .await;
    }

    /// Subscribes [`crate::turns::TurnWatch`] to this Page's single-reader
    /// cross-document main-frame navigation and event-loss streams
    /// (ADR 0114, ADR 0140, ADR 0146).
    pub(crate) fn turn_watch_streams(
        &self,
    ) -> (
        PageId,
        crate::page_events::NavigationStream,
        watch::Receiver<bool>,
    ) {
        self.parts.request.events.turn_watch_streams()
    }

    /// Disables `Runtime` on release into `Spare` if a listener enabled it.
    pub(crate) async fn disable_runtime_for_release(&self) -> bool {
        self.parts
            .request
            .events
            .disable_runtime_for_release()
            .await
    }

    /// Marks the main-frame document for `request_id` as judged.
    pub(crate) fn mark_document_judged(&self, request_id: &str) {
        self.parts.request.events.judged(request_id);
    }

    /// Returns the arrival timestamp recorded for `request_id`, if any.
    pub(crate) fn response_answered_at(&self, request_id: &str) -> Option<SystemTime> {
        self.parts.request.events.answered_at(request_id)
    }

    /// Takes the latest unjudged main-frame document, if any.
    pub(crate) fn take_unjudged_document(&self) -> Option<(PageResponse, SystemTime, String)> {
        self.parts.request.events.take_unjudged()
    }

    /// Whether a download began during the current request (ADR 0143).
    pub(crate) fn started_download(&self) -> bool {
        self.parts.request.events.started_download()
    }

    /// Publishes a terminal page event (`close` or `crash`).
    pub(crate) fn publish_end_event(&self, name: PageEventName, event: &'static Event) {
        self.parts.request.events.publish_end(name, event);
    }

    /// Publishes a page event carrying `build()`'s payload.
    pub(crate) fn publish_event<T: Serialize>(
        &self,
        name: PageEventName,
        event: &'static Event,
        build: impl FnOnce() -> T,
    ) {
        self.parts.request.events.publish(name, event, build);
    }

    /// Clones the engine event stream associated with this Page (for popups).
    pub(crate) fn event_stream(&self) -> Events {
        self.parts.request.events.stream().clone()
    }

    /// Withholds page and stream events from model Clients during a Human pause.
    pub(crate) fn hold_for_human_pause(
        &self,
        page_id: &PageId,
    ) -> (HumanPauseEventHold, ModelScopeHold) {
        let events = &self.parts.request.events;
        (
            events.hold_for_human_pause(),
            events.stream().hold_scope_from_models(&page_id.0),
        )
    }

    // ── Dialogs & left failures ─────────────────────────────────────────────

    /// Takes any failure left by a dialog handler for the next page call.
    pub(crate) fn take_dialog_failure(&self) -> Option<CallError> {
        self.parts.request.dialogs.take_failure()
    }

    /// Whether this Page currently has an open JavaScript dialog (ADR 0143).
    pub(crate) fn has_open_dialog(&self) -> bool {
        self.parts.request.dialogs.has_open_dialog()
    }

    /// Takes any failure left by an Interception route handler or dialog handler.
    pub(crate) fn take_left_failure(&self) -> Option<CallError> {
        self.parts
            .request
            .interception
            .take_failure()
            .or_else(|| self.parts.request.dialogs.take_failure())
    }

    // ── Interception & routed watch ─────────────────────────────────────────

    /// Subscribes to the lock-free count of requests currently waiting on a
    /// Route handler on this Page (`#5107` Guard turn yield fast path).
    pub(crate) fn routed_requests(&self) -> watch::Receiver<usize> {
        self.parts.request.interception.routed()
    }

    /// Enables deferred CDP `Fetch` on this Page when required.
    pub(crate) async fn ensure_fetch(&self) -> Result<(), CallError> {
        self.parts.request.interception.ensure_fetch().await
    }

    /// Fast-path check enabling deferred CDP `Fetch` only if a rule was armed.
    pub(crate) async fn ensure_fetch_if_wanted(&self) -> Result<(), CallError> {
        self.parts
            .request
            .interception
            .ensure_fetch_if_wanted()
            .await
    }

    /// Registers a Hook-blocked URL glob pattern on this Page.
    pub(crate) fn block_url(&self, glob: &str) -> Result<(), CallError> {
        self.parts.request.interception.block_url(glob)
    }

    /// Returns Filter-list blocking status for `url`.
    pub(crate) fn filter_lists_for(&self, url: &str) -> Lists {
        self.parts.request.interception.lists_for(url)
    }

    /// Disables Filter-list blocking for this Page's lifetime.
    pub(crate) fn disable_filter_lists(&self) {
        self.parts.request.interception.disable_lists();
    }

    /// Temporarily suspends Filter-list blocking during a blocking-off retry.
    pub(crate) fn suspend_filter_lists(&self) -> ListsOff {
        self.parts.request.interception.lists_off()
    }

    /// Learns Filter-list blocking off for `url`'s domain across the Run.
    pub(crate) fn learn_filter_lists_off(&self, url: &str) -> Option<String> {
        self.parts.request.interception.learn_off(url)
    }

    /// Returns how many requests Filter lists have blocked on this Page so far.
    pub(crate) fn filter_lists_blocked(&self) -> u64 {
        self.parts.request.interception.lists_blocked()
    }

    /// Returns the `lists_blocked` count captured when the previous
    /// main-frame document settled on this Page (#5213).
    pub(crate) fn filter_lists_blocked_watermark(&self) -> u64 {
        self.parts.request.interception.lists_blocked_watermark()
    }

    /// Advances the settled `lists_blocked` watermark to the current total
    /// after a main-frame document settles (#5213).
    pub(crate) fn advance_lists_blocked_watermark(&self) {
        self.parts
            .request
            .interception
            .advance_lists_blocked_watermark();
    }

    /// Returns Filter-list-blocked requests recorded in memory for the current
    /// document (optionally restricted to blocks strictly after `since_seq`;
    /// ADR 0047, ADR 0140 C5; ticket #1065).
    pub(crate) fn document_list_blocks(
        &self,
        since_seq: Option<u64>,
    ) -> Vec<crate::interception::ListBlockedRequest> {
        self.parts
            .request
            .interception
            .document_list_blocks(since_seq)
    }

    /// Returns the Clean-up rules version digest active on this Page, if any.
    pub(crate) fn filter_lists_version(&self) -> Option<String> {
        self.parts.request.interception.blocking_version()
    }

    /// Sends a crawl request's own document fetch with its method, body, and
    /// optional Secret headers until the returned guard drops.
    pub(crate) fn send_own_document(
        &self,
        own: OwnFetch<'_>,
        secret_headers: Option<HeaderPlaceholders>,
    ) -> OwnFetchSent {
        self.parts
            .request
            .interception
            .send_own(own, secret_headers)
    }

    /// Allows main-frame `file:` URLs for `navigator` until the guard drops.
    pub(crate) fn allow_file_navigation(&self, navigator: Navigator) -> FilesAllowed {
        self.parts.request.interception.allow_files(navigator)
    }

    /// Judges whether a `javascript:` URL may run in `document_url`'s origin.
    pub(crate) fn judge_javascript_navigation(
        &self,
        url: &str,
        document_url: &str,
    ) -> Result<(), CallError> {
        self.parts
            .request
            .interception
            .judge_javascript(url, document_url)
    }

    /// Returns Filter-list blocking and extraction removal facts recorded so far.
    pub(crate) fn sample_facts(&self) -> BrowserSampleFacts {
        self.parts.request.interception.sample_facts()
    }

    /// Returns the Session's cosmetic rules, if Filter lists are active.
    pub(crate) fn cosmetic_rules(&self) -> Option<Cosmetic> {
        self.parts.request.interception.cosmetic()
    }

    /// Records extraction-side removed fields on this Page.
    pub(crate) fn record_removed_fields(&self, fields: RemovedFields) {
        self.parts
            .request
            .interception
            .record_removed_fields(fields);
    }

    /// Clears the main-frame navigation cache-hit flag before a navigation.
    pub(crate) fn clear_navigation_cache_hit(&self) {
        self.parts.request.interception.clear_navigation_cache_hit();
    }

    /// Returns and clears whether the last main-frame navigation hit cache.
    pub(crate) fn take_navigation_cache_hit(&self) -> bool {
        self.parts.request.interception.take_navigation_cache_hit()
    }

    /// Commits any held main-frame navigation response to the Response cache.
    pub(crate) async fn commit_cached_navigation(&self) {
        self.parts
            .request
            .interception
            .commit_cached_navigation()
            .await;
    }

    /// Discards any held main-frame navigation response from cache staging.
    pub(crate) fn discard_cached_navigation(&self) {
        self.parts.request.interception.discard_cached_navigation();
    }

    /// Tags the pending main-frame cache entry as fetched under `wall.domains`.
    pub(crate) fn tag_pending_cache_wall(&self, domain: &str) {
        self.parts
            .request
            .interception
            .tag_pending_cache_wall(domain);
    }

    /// Bypasses Response cache reads for a Wall refetch until the guard drops.
    pub(crate) fn begin_wall_refetch(&self, domain: &str) -> WallRefetchGuard {
        self.parts.request.interception.wall_refetch(domain)
    }

    /// Installs matching Filter-list scriptlets for `url` using owner-held CDP.
    pub(crate) async fn prepare_page_scriptlets(&self, url: &str) -> Option<AppliedScriptlets> {
        self.parts
            .request
            .interception
            .prepare_page_scriptlets(&self.parts.browser.cdp, url)
            .await
    }

    /// Takes the most recently applied page scriptlets, if any.
    pub(crate) fn take_pending_scriptlets(&self) -> Option<(String, AppliedScriptlets)> {
        self.parts.request.interception.take_pending_scriptlets()
    }

    /// Returns the Interception steps used by engine-originated requests.
    pub(crate) fn engine_requests(&self) -> Result<EngineRequests, CallError> {
        self.parts.request.interception.engine_requests()
    }

    /// Arms discovery-click interception on this Page until the guard drops.
    pub(crate) fn arm_discovery(&self, capture: Arc<DiscoveryCapture>) -> DiscoveryArmed {
        self.parts.request.interception.arm_discovery(capture)
    }

    /// Returns any active discovery-click capture on this Page.
    pub(crate) fn active_discovery(&self) -> Option<Arc<DiscoveryCapture>> {
        self.parts.request.interception.discovery()
    }

    /// Attaches a popup Page to its opener's active discovery-click capture.
    pub(crate) fn set_popup_discovery(&self, capture: Arc<DiscoveryCapture>) {
        self.parts.request.interception.set_popup_discovery(capture);
    }

    // ── Lost-login recovery & Challenge ladder gates ────────────────────────

    /// Enters the lost-login recovery ladder if not already active on this Page.
    pub(crate) fn enter_recovery(&self) -> Option<InRecoveryGuard> {
        self.parts.request.recovery.enter()
    }

    /// Records a lost-login recovery attempt up to `max`, returning the count.
    pub(crate) fn record_recovery_attempt(&self, max: u32) -> Option<u32> {
        self.parts.request.recovery.record_attempt(max)
    }

    /// Returns the number of lost-login recovery attempts recorded on this Page.
    pub(crate) fn recovery_attempts(&self) -> u32 {
        self.parts.request.recovery.count()
    }

    /// Whether a Challenge ladder is currently running on this Page.
    pub(crate) fn is_challenge_active(&self) -> bool {
        self.parts.request.challenge.is_active()
    }

    /// Enters the Challenge ladder if not already active on this Page.
    pub(crate) fn enter_challenge(&self) -> Option<InChallengeGuard> {
        self.parts.request.challenge.enter()
    }

    /// Waits until no Challenge ladder is running on this Page.
    pub(crate) async fn wait_until_challenge_idle(&self) {
        self.parts.request.challenge.wait_until_idle().await;
    }

    // ── Consent prompt walls ────────────────────────────────────────────────

    /// Permanently closes Consent prompt wall tracking (e.g. on crash).
    pub(crate) fn close_consent_walls(&self) {
        self.parts.browser.walls.close();
    }

    /// Notes that the composed detection read observed a Consent prompt on
    /// `loader` (or the current document when `None`).
    pub(crate) fn note_consent_detected(&self, loader: Option<&str>) {
        match loader {
            Some(loader) => self.parts.browser.walls.detected_for(loader),
            None => self.parts.browser.walls.detected(),
        }
    }

    /// Notes that the composed detection read observed a Consent prompt on
    /// `loader` and informs live hiding for `frame` so the 5 s cosmetic
    /// fallback keeps the prompt visible until its Wall test settles
    /// (ADR 0048, 2026-12-12; #4924).
    pub(crate) fn note_consent_detected_in_frame(&self, frame: &FrameId, loader: Option<&str>) {
        if self.parts.browser.walls.mark_detected(loader) {
            self.parts.browser.hiding.consent_detected(frame, loader);
        }
    }

    /// Whether a live main-session Consent prompt runner listener is active on
    /// this Page.
    pub(crate) fn has_consent_runner(&self) -> bool {
        self.parts.browser.walls.has_runner()
    }

    /// Takes any pending Consent wall left for `loader` (clearing any `ask`
    /// pause state for that wall as well), without affecting other loaders.
    pub(crate) fn take_consent_wall_for_loader(&self, loader: &str) -> Option<Wall> {
        self.parts.browser.walls.take_for_loader(loader)
    }

    /// Whether the Consent prompt runner's first pass has a pending verdict.
    pub(crate) fn has_pending_consent(&self) -> bool {
        self.parts.browser.walls.pending()
    }

    /// Waits up to `limit` on `clock` for `consent::begin` to finish `START`
    /// for `loader`.
    pub(crate) async fn wait_consent_started(
        &self,
        loader: &str,
        limit: Duration,
        clock: Clock,
    ) -> bool {
        self.parts
            .browser
            .walls
            .wait_started(loader, limit, clock)
            .await
    }

    /// Waits until `end` on `clock` for the Consent prompt runner's verdict on
    /// `expected_loader` (or the current main document when `None`),
    /// distinguishing settlement, document retirement, and deadline expiry
    /// (ADR 0048, 2026-12-12; #4924).
    pub(crate) async fn await_consent_verdict_until(
        &self,
        expected_loader: Option<&str>,
        end: tokio::time::Instant,
        clock: Clock,
    ) -> VerdictWait {
        self.parts
            .browser
            .walls
            .verdict_until(expected_loader, end, clock)
            .await
    }

    /// Waits during a Wall refetch for main-frame and child-frame/OOPIF
    /// Consent prompt runner verdicts on `expected_loader` (waking immediately
    /// on any recorded wall for `expected_loader`; ADR 0048 & ADR 0052; #1071).
    pub(crate) async fn await_refetch_consent_verdict_until(
        &self,
        expected_loader: &str,
        main_end: tokio::time::Instant,
        child_end: tokio::time::Instant,
        clock: Clock,
    ) -> VerdictWait {
        self.parts
            .browser
            .walls
            .await_refetch_consent_verdict_until(expected_loader, main_end, child_end, clock)
            .await
    }

    /// Takes any pending `consent.on_wall: ask` Human pause request.
    pub(crate) fn take_consent_ask(&self) -> Option<(String, Option<Wall>)> {
        self.parts.browser.walls.take_ask()
    }

    /// Restores a Consent wall when an `ask` Human pause is declined or times out.
    pub(crate) fn put_consent_wall(&self, wall: Wall) {
        self.parts.browser.walls.put(wall);
    }

    /// Takes any Consent wall matching the current main-frame document loader,
    /// paired with that document's response and arrival time.
    pub(crate) fn take_current_consent_wall(&self) -> Option<(Wall, PageResponse, SystemTime)> {
        let wall = self.parts.browser.walls.take()?;
        let (loader, response, received) = self.parts.request.events.document()?;
        (loader == wall.loader).then_some((wall, response, received))
    }

    // ── Live hiding ─────────────────────────────────────────────────────────

    /// Returns a live-hiding lift handle bound to `trace` and `(page_id, session_id)`.
    pub(crate) fn hidden<'a>(
        &'a self,
        trace: &'a RunTrace,
        target: (&'a PageId, &'a SessionId),
    ) -> Hidden<'a> {
        self.parts.browser.hiding.hidden(trace, target)
    }

    /// Returns the main frame's currently applied unlifted cosmetic selectors.
    pub(crate) async fn applied_cosmetic_selectors(&self) -> Arc<[String]> {
        self.parts.browser.hiding.applied().await
    }

    /// Returns the Consent prompt runner's hidden selectors for extraction.
    pub(crate) fn runner_hidden(&self) -> Vec<String> {
        self.parts.browser.hiding.runner_hidden()
    }

    // ── Post-lend Page-local quarantine ──────────────────────────────────────

    /// Returns the Page-local post-lend quarantine reason, if this Page is
    /// quarantined after incomplete Page-local restoration (#4786, #5212).
    pub(crate) fn lend_quarantine_reason(&self) -> Option<String> {
        self.parts.request.page_quarantine.reason()
    }

    /// Quarantines this Page after failed or cancelled Page-local post-lend
    /// restoration (#4786, #5212).
    pub(crate) fn quarantine_after_lend(&self, reason: String) {
        self.parts.request.page_quarantine.set(reason);
    }

    /// Quarantines this Page from a `Drop` guard using `lock_on_drop` so
    /// unwinding never aborts (ADR 0148; #4786, #5212).
    pub(crate) fn quarantine_after_lend_on_drop(&self, reason: String) {
        self.parts.request.page_quarantine.set_on_drop(reason);
    }

    /// Clears this Page's post-lend quarantine once Page-local restoration
    /// succeeds (#4786, #5212).
    pub(crate) fn clear_lend_quarantine(&self) {
        self.parts.request.page_quarantine.clear();
    }

    // ── In-flight locator gestures ──────────────────────────────────────────

    /// Marks a locator gesture as in flight on this Page until the returned
    /// guard drops (lock-free, zero `PageOwner` actor round trips; ADR 0146,
    /// #5214).
    pub(crate) fn enter_in_flight_gesture(&self) -> InFlightGestureGuard {
        self.parts.request.in_flight_gestures.enter()
    }

    /// Whether any locator gesture is currently in flight on this Page
    /// (lock-free, zero `PageOwner` actor round trips; ADR 0146, #5214).
    pub(crate) fn has_in_flight_gestures(&self) -> bool {
        self.parts.request.in_flight_gestures.is_active()
    }
}
