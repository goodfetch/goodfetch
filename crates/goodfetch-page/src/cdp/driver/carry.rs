//! What a Session carries from a browser being recycled to the one that
//! replaces it (ADR 0040: a Session is not its browser): the cookies of its
//! browser context and the `localStorage` of every origin its pages'
//! documents came from. Each origin's storage is read, and written again,
//! in a page of the Session's context that commits an empty document of
//! that origin, answered by the engine itself through `Fetch`, so no request
//! reaches the site; the script runs in the guard's isolated world, never
//! through `Runtime.enable` (ADR 0019), and the page closes once done.
//!
//! Size: one concern — all CDP cookie and Web Storage access on a Session
//! browser context and its pages (carry-over capture/restore plus the
//! SDK-only cookie and `localStorage`/`sessionStorage` operations of ADR
//! 0092).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use crate::sync::{Mutex, MutexGuard};

use data_encoding::BASE64;
use goodfetch_cdp::generated::{browser, fetch, network, page, storage, target, web_authn};
use goodfetch_cdp::{Failure, SessionId as TargetSession};
use goodfetch_cdp::{RawEvent, Subscription};
use goodfetch_engine::CallError;
use goodfetch_protocol::page::storage::{Cookie, CookieSameSite, NewCookie};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::{Browser, Connect, GUARD_WORLD, PageDriver, SessionDriver, typed_world, world};
use crate::cdp::carried::Carried;
use crate::errors::Call;

/// The origins whose documents a Session's pages loaded, which its pages'
/// watchers add to.
#[derive(Clone, Debug, Default)]
pub(crate) struct Origins(Arc<Mutex<Watched>>);

#[derive(Debug, Default)]
struct Watched {
    origins: BTreeSet<String>,
    /// How to ask each watcher still going whether its page's reader read
    /// what the connection handed it: [`Origins::caught_up`].
    watchers: Vec<mpsc::Sender<oneshot::Sender<()>>>,
}

/// What a page's reader adds the origins of its documents with, and answers
/// a capture's ask with once it read every event the connection handed it
/// (`page_reader`): a page's origins watcher.
#[derive(Debug)]
pub(super) struct Watcher {
    origins: Origins,
    asked: mpsc::Receiver<oneshot::Sender<()>>,
}

impl Watcher {
    /// Adds the origin of the document `event` shows a frame of the page
    /// navigated to, when it does.
    pub(super) fn read(&self, event: &RawEvent) {
        let Some(navigated) = event.read::<page::FrameNavigatedEvent>() else {
            return;
        };
        let origin = navigated.frame.security_origin;
        if origin.starts_with("http://") || origin.starts_with("https://") {
            self.origins.watched().origins.insert(origin);
        }
    }

    /// Waits for a capture's ask, and answers it: its reader asks only
    /// once it holds no event unread. Never answers once no capture can ask.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no ask.
    pub(super) async fn asked(&mut self) {
        match self.asked.recv().await {
            Some(answer) => {
                let _ = answer.send(());
            }
            None => std::future::pending().await,
        }
    }

    /// Closes and drains any capture ask whose send already reserved a permit
    /// before the page's reader ended (issue 2594).
    pub(crate) async fn close(&mut self) {
        self.asked.close();
        while let Some(answer) = self.asked.recv().await {
            let _ = answer.send(());
        }
    }
}

/// How many asks a watcher holds unread: its Session captures one at a time.
const WATCHER_ASKS: usize = 1;

impl Origins {
    fn watched(&self) -> MutexGuard<'_, Watched> {
        self.0.lock()
    }

    fn list(&self) -> Vec<String> {
        self.watched().origins.iter().cloned().collect()
    }

    /// Adds `origins` that a Session already carried from run state, so a
    /// later browser recycle still captures them even before a page visits
    /// them again.
    pub(crate) fn seed(&self, origins: impl IntoIterator<Item = String>) {
        let mut watched = self.watched();
        for origin in origins {
            if origin.starts_with("http://") || origin.starts_with("https://") {
                watched.origins.insert(origin);
            }
        }
    }

    /// Waits until each page's reader read every event the connection
    /// handed it so far, so an origin the browser reported before an answer
    /// the caller already holds is listed, however far the reader's task
    /// lagged. A watcher that went has nothing more to add.
    pub(crate) async fn caught_up(&self) {
        let watchers = self.watched().watchers.clone();
        for watcher in watchers {
            let (answer, answered) = oneshot::channel();
            if watcher.send(answer).await.is_ok() {
                let _ = answered.await;
            }
        }
    }

    /// The watcher a page's reader adds the origin of every document of the
    /// page's session with, until it ends: its main frame's and its
    /// frames'. A capture waits for it from now on, whether or not its
    /// reader started reading.
    pub(super) fn watcher(self) -> Watcher {
        let (asks, asked) = mpsc::channel(WATCHER_ASKS);
        {
            let mut watched = self.watched();
            watched.watchers.retain(|watcher| !watcher.is_closed());
            watched.watchers.push(asks);
        }
        Watcher {
            origins: self,
            asked,
        }
    }
}

/// The function that answers an origin's `localStorage` as its entries.
const READ_STORAGE: &str = "() => Object.entries(localStorage)";

/// The function that answers the current document's origin and its
/// `localStorage` entries, or `null` when the document has no web origin or
/// denies storage access.
const READ_PAGE_STORAGE: &str = "() => { try { const o = location.origin; if (!o || o === 'null') return null; return { origin: o, items: Object.entries(localStorage) }; } catch { return null; } }";

/// The function that sets each of its entries in an origin's
/// `localStorage`.
const WRITE_STORAGE: &str = "(items) => { for (const [key, value] of items) localStorage.setItem(key, value); return true; }";

/// The function that restores Playwright 1.64 `indexedDB` databases in an
/// origin's isolated world.
const WRITE_INDEXED_DB: &str = "async (dbs) => { if (!Array.isArray(dbs)) return true; for (const db of dbs) { await new Promise((resolve) => { const req = indexedDB.open(db.name, db.version || 1); req.onupgradeneeded = () => { const conn = req.result; for (const store of db.stores || []) { if (!conn.objectStoreNames.contains(store.name)) { const opts = {}; if (store.keyPath !== undefined && store.keyPath !== null) opts.keyPath = store.keyPath; if (store.autoIncrement) opts.autoIncrement = true; const os = conn.createObjectStore(store.name, opts); for (const idx of store.indexes || []) { os.createIndex(idx.name, idx.keyPath, { unique: !!idx.unique, multiEntry: !!idx.multiEntry }); } } } }; req.onsuccess = () => { const conn = req.result; const names = (db.stores || []).map((s) => s.name).filter((n) => conn.objectStoreNames.contains(n)); if (!names.length) { conn.close(); resolve(true); return; } const tx = conn.transaction(names, 'readwrite'); for (const store of db.stores || []) { if (!conn.objectStoreNames.contains(store.name)) continue; const os = tx.objectStore(store.name); for (const rec of store.records || []) { if (rec.key !== undefined && os.keyPath === null) os.put(rec.value, rec.key); else os.put(rec.value); } } tx.oncomplete = () => { conn.close(); resolve(true); }; tx.onerror = () => { conn.close(); resolve(false); }; }; req.onerror = () => resolve(false); }); } return true; }";

/// The function that restores Playwright 1.64 `opfs` files in an origin's
/// isolated world.
const WRITE_OPFS: &str = "async (files) => { if (!Array.isArray(files) || !navigator.storage?.getDirectory) return true; const root = await navigator.storage.getDirectory(); for (const file of files) { const parts = String(file.path || '').split('/').filter(Boolean); if (!parts.length) continue; let dir = root; for (let i = 0; i < parts.length - 1; i++) dir = await dir.getDirectoryHandle(parts[i], { create: true }); const fh = await dir.getFileHandle(parts[parts.length - 1], { create: true }); const writable = await fh.createWritable(); const bin = atob(file.contentBase64 || ''); const bytes = new Uint8Array(bin.length); for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i); await writable.write(bytes); await writable.close(); } return true; }";

/// The empty document an origin's page commits.
const EMPTY_DOCUMENT: &str = "<!doctype html><title></title>";

/// The command that sets `cookie` again where it was.
fn cookie_param(cookie: network::Cookie) -> network::CookieParam {
    network::CookieParam {
        name: cookie.name,
        value: cookie.value,
        url: None,
        domain: Some(cookie.domain),
        path: Some(cookie.path),
        secure: Some(cookie.secure),
        http_only: Some(cookie.http_only),
        same_site: cookie.same_site,
        expires: (!cookie.session).then_some(cookie.expires),
        priority: Some(cookie.priority),
        source_scheme: Some(cookie.source_scheme),
        source_port: Some(cookie.source_port),
        partition_key: cookie.partition_key,
    }
}

/// Cookie operation executed against a [`SessionDriver`]'s browser context
/// (ADR 0092; ticket #746).
pub(crate) enum CookieOp<'a> {
    /// Read every cookie currently held by the context.
    Get,
    /// Add cookies to the context, creating it first if needed.
    Add(Vec<NewCookie>),
    /// Clear all cookies (`clear_all: true`) or only those matching `should_delete`.
    Clear {
        clear_all: bool,
        should_delete: &'a (dyn Fn(&Cookie) -> bool + Sync),
    },
}

impl<B: Connect> SessionDriver<B> {
    /// The Session's cookies and the `localStorage` of each of `origins`,
    /// as its browser context holds them now; nothing when it has none.
    pub(crate) async fn capture(&self, origins: &Origins) -> Result<Carried, CallError> {
        let Some(context) = self.context.get() else {
            return Ok(Carried::default());
        };
        let browser = self.browser.connect().await?;
        let call = browser.opening();
        let cookies = browser
            .send(
                None,
                &storage::GetCookiesParams {
                    browser_context_id: Some(context.clone()),
                },
                &call,
            )
            .await?
            .cookies
            .into_iter()
            .map(cookie_param)
            .collect();
        // The browser's answer came after every commit it reported before it,
        // on the one connection: its watchers have those events to read.
        origins.caught_up().await;
        let mut stored = Vec::new();
        for origin in origins.list() {
            let read = on_origin(&browser, context, &origin, READ_STORAGE, Value::Null).await?;
            let items: Vec<(String, String)> = serde_json::from_value(read).unwrap_or_default();
            if !items.is_empty() {
                stored.push((origin, items));
            }
        }
        Ok(Carried::from_captured(cookies, stored))
    }

    /// Puts `carried` into the Session's browser context, made first when
    /// it has none.
    pub(crate) async fn restore(&self, carried: &Carried) -> Result<(), CallError> {
        let browser = self.browser.connect().await?;
        let context = self.context_in(&browser).await?;
        let call = browser.opening();
        if !carried.cookies().is_empty() {
            browser
                .send(
                    None,
                    &storage::SetCookiesParams {
                        cookies: carried.cookies().to_vec(),
                        browser_context_id: Some(context.clone()),
                    },
                    &call,
                )
                .await?;
        }
        for (origin, items) in carried.storage() {
            on_origin(&browser, &context, origin, WRITE_STORAGE, json!(items)).await?;
        }
        for (origin, dbs) in carried.indexed_db() {
            on_origin(&browser, &context, origin, WRITE_INDEXED_DB, dbs.clone()).await?;
        }
        for (origin, files) in carried.opfs() {
            on_origin(&browser, &context, origin, WRITE_OPFS, files.clone()).await?;
        }
        if let Some(authenticators) = carried.virtual_authenticators() {
            restore_virtual_authenticators(&browser, &context, authenticators, &call).await?;
        }
        Ok(())
    }

    /// Runs a cookie operation (`get`, `add`, or `clear`) on the Session's
    /// browser context (ADR 0092; ticket #746).
    pub(crate) async fn cookies(&self, op: CookieOp<'_>) -> Result<Vec<Cookie>, CallError> {
        match op {
            CookieOp::Get => Box::pin(self.get_cookies()).await,
            CookieOp::Add(cookies) => {
                Box::pin(self.add_cookies(cookies)).await?;
                Ok(Vec::new())
            }
            CookieOp::Clear {
                clear_all,
                should_delete,
            } => {
                Box::pin(self.clear_cookies(clear_all, should_delete)).await?;
                Ok(Vec::new())
            }
        }
    }

    /// Reads every cookie currently held by the Session's browser context
    /// (ADR 0092; ticket #746), returning an empty list if no context exists
    /// yet.
    async fn get_cookies(&self) -> Result<Vec<Cookie>, CallError> {
        let Some(context) = self.context.get() else {
            return Ok(Vec::new());
        };
        let browser = self.browser.connect().await?;
        let call = browser.opening();
        let cookies = browser
            .send(
                None,
                &storage::GetCookiesParams {
                    browser_context_id: Some(context.clone()),
                },
                &call,
            )
            .await?
            .cookies;
        Ok(cookies.into_iter().map(protocol_cookie).collect())
    }

    /// Adds `cookies` into the Session's browser context, creating the context
    /// first if needed (ADR 0092; ticket #746).
    async fn add_cookies(&self, cookies: Vec<NewCookie>) -> Result<(), CallError> {
        if cookies.is_empty() {
            return Ok(());
        }
        let browser = self.browser.connect().await?;
        let context = self.context_in(&browser).await?;
        let call = browser.opening();
        let params: Vec<network::CookieParam> = cookies.into_iter().map(new_cookie_param).collect();
        browser
            .send(
                None,
                &storage::SetCookiesParams {
                    cookies: params,
                    browser_context_id: Some(context),
                },
                &call,
            )
            .await?;
        Ok(())
    }

    /// Clears cookies from the Session's browser context (ADR 0092; #746).
    ///
    /// When `clear_all` is `true`, calls `Storage.clearCookies` on the whole
    /// context. Otherwise, deletes only the cookies for which `should_delete`
    /// returns `true` using `Network.deleteCookies`, leaving other cookies
    /// untouched (essential for domain-bound borrowed browsers).
    async fn clear_cookies<F>(&self, clear_all: bool, should_delete: F) -> Result<(), CallError>
    where
        F: Fn(&Cookie) -> bool,
    {
        let Some(context) = self.context.get() else {
            return Ok(());
        };
        let browser = self.browser.connect().await?;
        let call = browser.opening();
        if clear_all {
            browser
                .send(
                    None,
                    &storage::ClearCookiesParams {
                        browser_context_id: Some(context.clone()),
                    },
                    &call,
                )
                .await?;
            return Ok(());
        }
        let matching: Vec<network::Cookie> = browser
            .send(
                None,
                &storage::GetCookiesParams {
                    browser_context_id: Some(context.clone()),
                },
                &call,
            )
            .await?
            .cookies
            .into_iter()
            .filter(|raw| should_delete(&protocol_cookie(raw.clone())))
            .collect();
        if matching.is_empty() {
            return Ok(());
        }
        let created = browser
            .send(
                None,
                &target::CreateTargetParams {
                    url: "about:blank".to_owned(),
                    browser_context_id: Some(context.clone()),
                    left: None,
                    top: None,
                    width: None,
                    height: None,
                    window_state: None,
                    enable_begin_frame_control: None,
                    new_window: None,
                    background: Some(true),
                    for_tab: None,
                    hidden: None,
                    focus: None,
                },
                &call,
            )
            .await?;
        let delete_result = async {
            let session = browser.attach_own(&created.target_id, &call).await?;
            for cookie in matching {
                browser
                    .send(
                        Some(&session),
                        &network::DeleteCookiesParams {
                            name: cookie.name,
                            url: None,
                            domain: Some(cookie.domain),
                            path: Some(cookie.path),
                            partition_key: cookie.partition_key,
                        },
                        &call,
                    )
                    .await?;
            }
            Ok::<(), CallError>(())
        }
        .await;
        let _ = browser
            .try_send(
                None,
                &target::CloseTargetParams {
                    target_id: created.target_id,
                },
            )
            .await;
        delete_result
    }
}

/// Converts a CDP `network::Cookie` into the protocol's [`Cookie`] carrying
/// Playwright's fields with an RFC 3339 UTC expiry (`None` for session cookies).
fn protocol_cookie(cookie: network::Cookie) -> Cookie {
    let expires = if cookie.session || cookie.expires <= 0.0 || !cookie.expires.is_finite() {
        None
    } else {
        Duration::try_from_secs_f64(cookie.expires)
            .ok()
            .and_then(|duration| UNIX_EPOCH.checked_add(duration))
    };
    let same_site = match cookie.same_site {
        Some(network::CookieSameSite::Strict) => CookieSameSite::Strict,
        Some(network::CookieSameSite::None) => CookieSameSite::None,
        Some(network::CookieSameSite::Lax | network::CookieSameSite::Unlisted) | None => {
            CookieSameSite::Lax
        }
    };
    Cookie {
        name: cookie.name,
        value: cookie.value,
        domain: cookie.domain,
        path: cookie.path,
        expires,
        http_only: cookie.http_only,
        secure: cookie.secure,
        same_site,
    }
}

/// Converts a protocol [`NewCookie`] into a CDP `network::CookieParam`.
fn new_cookie_param(cookie: NewCookie) -> network::CookieParam {
    let expires = cookie.expires.and_then(|at| {
        at.duration_since(UNIX_EPOCH)
            .ok()
            .map(|duration| duration.as_secs_f64())
    });
    let same_site = cookie.same_site.map(|same_site| match same_site {
        CookieSameSite::Strict => network::CookieSameSite::Strict,
        CookieSameSite::Lax => network::CookieSameSite::Lax,
        CookieSameSite::None => network::CookieSameSite::None,
    });
    network::CookieParam {
        name: cookie.name,
        value: cookie.value,
        url: cookie.url,
        domain: cookie.domain,
        path: cookie.path,
        secure: cookie.secure,
        http_only: cookie.http_only,
        same_site,
        expires,
        priority: None,
        source_scheme: None,
        source_port: None,
        partition_key: None,
    }
}

impl PageDriver {
    /// Captures the Session's cookies from its browser context and refreshes
    /// this page's main-frame origin in `stored`, returning what the Session
    /// would carry on a resume. Runs in the guard's isolated world, never
    /// through `Runtime.enable` (ADR 0019), and opens no extra target.
    pub(crate) async fn capture_page_state(
        &self,
        stored: &mut BTreeMap<String, Vec<(String, String)>>,
    ) -> Result<Carried, CallError> {
        let call = self.browser.opening();
        let cookies = self
            .browser
            .send(
                None,
                &storage::GetCookiesParams {
                    browser_context_id: Some(self.context.clone()),
                },
                &call,
            )
            .await?
            .cookies
            .into_iter()
            .map(cookie_param)
            .collect();
        match self.read_origin_storage(&call).await {
            Ok(Some((origin, items))) => {
                if items.is_empty() {
                    stored.remove(&origin);
                } else {
                    stored.insert(origin, items);
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(%error, "could not read page localStorage for run state");
            }
        }
        Ok(Carried::from_captured(
            cookies,
            stored
                .iter()
                .map(|(origin, items)| (origin.clone(), items.clone()))
                .collect(),
        ))
    }

    /// Reads the current main frame's origin and `localStorage` entries in
    /// the guard's isolated world, answering `None` for non-web origins.
    async fn read_origin_storage(
        &self,
        call: &Call,
    ) -> Result<Option<(String, Vec<(String, String)>)>, CallError> {
        #[derive(Deserialize)]
        struct OriginStorage {
            origin: String,
            items: Vec<(String, String)>,
        }
        let world = self
            .browser
            .send(
                Some(&self.session),
                &isolated_world(self.frame.clone()),
                call,
            )
            .await?;
        let called = match self
            .browser
            .try_send(
                Some(&self.session),
                &typed_world::call_typed::<_, OriginStorage>(
                    READ_PAGE_STORAGE,
                    (),
                    world.execution_context_id,
                ),
            )
            .await
        {
            Ok(called) => called,
            Err(goodfetch_cdp::Failure::Unreadable { .. }) => return Ok(None),
            Err(failure) => return Err(self.browser.failed(call, &failure).await),
        };
        let Some(parsed) = called.result.value else {
            return Ok(None);
        };
        if !(parsed.origin.starts_with("http://") || parsed.origin.starts_with("https://")) {
            return Ok(None);
        }
        Ok(Some((parsed.origin, parsed.items)))
    }
}

/// Calls `function` with `argument` in the guard's world of a page of
/// `context` that holds an empty document of `origin`, and answers its
/// value; the page closes whatever happens.
async fn on_origin(
    browser: &Browser,
    context: &browser::BrowserContextID,
    origin: &str,
    function: &str,
    argument: Value,
) -> Result<Value, CallError> {
    let call = browser.opening();
    let created = browser
        .send(
            None,
            &target::CreateTargetParams {
                url: "about:blank".to_owned(),
                browser_context_id: Some(context.clone()),
                left: None,
                top: None,
                width: None,
                height: None,
                window_state: None,
                enable_begin_frame_control: None,
                new_window: None,
                background: Some(true),
                for_tab: None,
                hidden: None,
                focus: None,
            },
            &call,
        )
        .await?;
    let answered = run_on(
        browser,
        &created.target_id,
        origin,
        (function, argument),
        &call,
    )
    .await;
    if let Err(failure) = browser
        .try_send(
            None,
            &target::CloseTargetParams {
                target_id: created.target_id,
            },
        )
        .await
    {
        tracing::debug!(%failure, "a Session's storage page was gone already");
    }
    answered
}

/// Attaches to the page `page_target`, commits an empty document of
/// `origin` in it and calls the function there.
async fn run_on(
    browser: &Browser,
    page_target: &target::TargetID,
    origin: &str,
    (function, argument): (&str, Value),
    call: &Call,
) -> Result<Value, CallError> {
    let session = browser.attach_own(page_target, call).await?;
    let mut events = browser.connection.subscribe(Some(&session));
    browser
        .send(
            Some(&session),
            &fetch::EnableParams {
                patterns: Some(vec![fetch::RequestPattern {
                    url_pattern: Some("*".to_owned()),
                    resource_type: None,
                    request_stage: Some(fetch::RequestStage::Request),
                }]),
                handle_auth_requests: None,
            },
            call,
        )
        .await?;
    browser
        .send(Some(&session), &page::EnableParams::default(), call)
        .await?;
    let committed = tokio::time::timeout(
        browser.deadlines.navigation.duration(),
        commit(browser, &session, &mut events, origin, call),
    )
    .await;
    // No later command waits on a subscription nobody reads.
    drop(events);
    match committed {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) | Err(_) => {
            tracing::warn!(%origin, "a Session's storage of this origin is not carried over");
            return Ok(Value::Null);
        }
        Ok(Err(error)) => return Err(error),
    }
    let world = browser
        .send(Some(&session), &isolated_world(page_target.clone()), call)
        .await?;
    let called = browser
        .send(
            Some(&session),
            &world::call(function, argument, world.execution_context_id),
            call,
        )
        .await?;
    Ok(called.result.value.unwrap_or(Value::Null))
}

/// Restores Playwright 1.64 `virtualAuthenticators` in `context` using CDP
/// `WebAuthn.enable`, `WebAuthn.addVirtualAuthenticator`, and
/// `WebAuthn.addCredential` (ADR 0056; ticket #735).
async fn restore_virtual_authenticators(
    browser: &Browser,
    context: &browser::BrowserContextID,
    authenticators: &Value,
    call: &Call,
) -> Result<(), CallError> {
    let Some(entries) = authenticators.as_array() else {
        return Ok(());
    };
    if entries.is_empty() {
        return Ok(());
    }
    let created = browser
        .send(
            None,
            &target::CreateTargetParams {
                url: "about:blank".to_owned(),
                browser_context_id: Some(context.clone()),
                left: None,
                top: None,
                width: None,
                height: None,
                window_state: None,
                enable_begin_frame_control: None,
                new_window: None,
                background: Some(true),
                for_tab: None,
                hidden: None,
                focus: None,
            },
            call,
        )
        .await?;
    let outcome = async {
        let session = browser.attach_own(&created.target_id, call).await?;
        browser
            .send(
                Some(&session),
                &web_authn::EnableParams {
                    enable_ui: Some(false),
                },
                call,
            )
            .await?;
        for entry in entries {
            let options_value = entry.get("options").unwrap_or(entry);
            let Ok(options) = serde_json::from_value::<web_authn::VirtualAuthenticatorOptions>(
                options_value.clone(),
            ) else {
                tracing::debug!("skipping virtualAuthenticator with invalid options");
                continue;
            };
            let added = browser
                .send(
                    Some(&session),
                    &web_authn::AddVirtualAuthenticatorParams { options },
                    call,
                )
                .await?;
            if let Some(credentials) = entry.get("credentials").and_then(Value::as_array) {
                for cred_value in credentials {
                    let Ok(credential) =
                        serde_json::from_value::<web_authn::Credential>(cred_value.clone())
                    else {
                        tracing::debug!(
                            "skipping virtualAuthenticator credential with invalid shape"
                        );
                        continue;
                    };
                    browser
                        .send(
                            Some(&session),
                            &web_authn::AddCredentialParams {
                                authenticator_id: added.authenticator_id.clone(),
                                credential,
                            },
                            call,
                        )
                        .await?;
                }
            }
        }
        Ok(())
    }
    .await;
    if let Err(failure) = browser
        .try_send(
            None,
            &target::CloseTargetParams {
                target_id: created.target_id,
            },
        )
        .await
    {
        tracing::debug!(%failure, "a Session's WebAuthn restore page was gone already");
    }
    outcome
}

/// Navigates the page of `session` to `origin`, answering each request it
/// sends with an empty document, until that document commits: `false`
/// when the browser refuses the navigation.
async fn commit(
    browser: &Browser,
    session: &TargetSession,
    events: &mut Subscription,
    origin: &str,
    call: &Call,
) -> Result<bool, CallError> {
    let params = page::NavigateParams {
        url: format!("{origin}/"),
        referrer: None,
        transition_type: None,
        frame_id: None,
        referrer_policy: None,
    };
    let mut navigate = std::pin::pin!(browser.send(Some(session), &params, call));
    let mut navigated = false;
    let mut committed = false;
    let mut reading = true;
    while !(navigated && committed) {
        // Both the answer and the commit are waited for, and a refused
        // navigation ends the wait whatever came before it, so the order
        // the two are polled in cannot change how it ends (#1770).
        tokio::select! {
            answered = &mut navigate, if !navigated => {
                if answered?.error_text.is_some() {
                    return Ok(false);
                }
                navigated = true;
            }
            event = events.next(), if reading => {
                let Some(event) = event else {
                    // A target the browser detached sends nothing more, and
                    // the navigation in flight on it failed with it.
                    if !navigated && super::detached(events) {
                        reading = false;
                        continue;
                    }
                    return Err(browser.failed(call, &Failure::Disconnected).await);
                };
                if let Some(paused) = event.read::<fetch::RequestPausedEvent>() {
                    let fulfilled = browser
                        .try_send(
                            Some(session),
                            &fetch::FulfillRequestParams {
                                request_id: paused.request_id,
                                response_code: 200,
                                response_headers: Some(vec![fetch::HeaderEntry {
                                    name: "content-type".to_owned(),
                                    value: "text/html; charset=utf-8".to_owned(),
                                }]),
                                binary_response_headers: None,
                                body: Some(BASE64.encode(EMPTY_DOCUMENT.as_bytes())),
                                response_phrase: None,
                            },
                        )
                        .await;
                    if let Err(failure) = fulfilled {
                        tracing::debug!(%failure, "a storage page's request went before it was answered");
                    }
                } else if let Some(frame) = event.read::<page::FrameNavigatedEvent>()
                    && frame.frame.parent_id.is_none()
                    && frame.frame.security_origin == origin
                {
                    committed = true;
                }
            }
            else => return Err(browser.failed(call, &Failure::Disconnected).await),
        }
    }
    Ok(true)
}

/// The command that makes, or finds by its name, the guard's isolated
/// world in `frame`'s document.
fn isolated_world(frame: page::FrameId) -> page::CreateIsolatedWorldParams {
    page::CreateIsolatedWorldParams {
        frame_id: frame,
        world_name: Some(GUARD_WORLD.to_owned()),
        grant_univeral_access: None,
        content_security_policy: None,
    }
}

#[cfg(test)]
mod tests;
