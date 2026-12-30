//! What a Session carries from a browser being recycled to the one that
//! replaces it (ADR 0040: a Session is not its browser): the cookies of its
//! browser context and the `localStorage` and `IndexedDB` databases of every
//! origin its pages' documents came from (`sessionStorage` and caches stay
//! behind). Each origin's storage is read, and written again, in a page of
//! the Session's context that commits an empty document of that origin,
//! answered by the engine itself through `Fetch`, so no request reaches the
//! site; the script runs in the guard's isolated world, never through
//! `Runtime.enable` (ADR 0019), and the page closes once done.
//!
//! Size: one concern — all CDP cookie, Web Storage, and `IndexedDB` access on
//! a Session browser context and its pages (carry-over capture/restore plus
//! the SDK-only cookie and `localStorage`/`sessionStorage` operations of ADR
//! 0092).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use crate::sync::{Mutex, MutexGuard};

use data_encoding::BASE64;
use goodfetch_cdp::generated::{browser, fetch, network, page, storage, target, web_authn};
use goodfetch_cdp::{Failure, Refusal, SessionId as TargetSession};
use goodfetch_cdp::{RawEvent, Subscription};
use goodfetch_engine::CallError;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::storage::{Cookie, CookieSameSite, NewCookie};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::{Browser, Connect, GUARD_WORLD, PageDriver, SessionDriver, world};
use crate::cdp::carried::{Carried, IndexedDbOrigin};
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
    pub(super) async fn close(&mut self) {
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
    pub(super) async fn caught_up(&self) {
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

/// The function that answers an origin's `localStorage` entries and
/// `IndexedDB` databases (schema, indexes, and records with structured-clone
/// types preserved) in one isolated-world call.
const READ_ORIGIN_STORAGE: &str = r#"async () => {
  const localStorageItems = Object.entries(localStorage);
  if (typeof indexedDB === "undefined" || typeof indexedDB.databases !== "function") {
    throw new Error("indexedDB.databases is unavailable");
  }
  const TAG = "$gfIdbType";
  const setProp = (obj, k, val) => {
    Object.defineProperty(obj, k, {
      value: val,
      enumerable: true,
      writable: true,
      configurable: true,
    });
  };
  const toBase64 = (bytes) => {
    let out = "";
    for (let i = 0; i < bytes.length; i += 0x8000) {
      out += String.fromCharCode.apply(null, bytes.subarray(i, i + 0x8000));
    }
    return btoa(out);
  };
  const collectShared = (root) => {
    const visited = new Set();
    const shared = new Map();
    const stack = [root];
    while (stack.length > 0) {
      const cur = stack.pop();
      if (cur === null || typeof cur !== "object") continue;
      if (visited.has(cur)) {
        if (!shared.has(cur)) shared.set(cur, shared.size);
        continue;
      }
      visited.add(cur);
      if (cur instanceof Map) {
        for (const [k, val] of cur.entries()) {
          stack.push(val);
          stack.push(k);
        }
      } else if (cur instanceof Set) {
        for (const item of cur.values()) stack.push(item);
      } else if (Array.isArray(cur)) {
        for (let i = cur.length - 1; i >= 0; i--) stack.push(cur[i]);
      } else if (
        !(cur instanceof Date) &&
        !(cur instanceof RegExp) &&
        !(cur instanceof ArrayBuffer) &&
        !ArrayBuffer.isView(cur) &&
        !(typeof File !== "undefined" && cur instanceof File) &&
        !(typeof Blob !== "undefined" && cur instanceof Blob)
      ) {
        const keys = Object.keys(cur);
        for (let i = keys.length - 1; i >= 0; i--) stack.push(cur[keys[i]]);
      }
    }
    return shared;
  };
  const encodeRecord = (root) => {
    const shared = collectShared(root);
    const emitted = new Set();
    const withId = (id, node) => {
      if (id !== undefined) node.id = id;
      return node;
    };
    const encodeValue = async (v) => {
      if (v === undefined) return { [TAG]: "undefined" };
      if (v === null || typeof v === "boolean" || typeof v === "string") return v;
      if (typeof v === "number") {
        if (Number.isNaN(v)) return { [TAG]: "number", v: "NaN" };
        if (v === Infinity) return { [TAG]: "number", v: "Infinity" };
        if (v === -Infinity) return { [TAG]: "number", v: "-Infinity" };
        if (Object.is(v, -0)) return { [TAG]: "number", v: "-0" };
        return v;
      }
      if (typeof v === "bigint") return { [TAG]: "bigint", v: v.toString() };
      if (typeof v !== "object") return v;
      const id = shared.get(v);
      if (id !== undefined) {
        if (emitted.has(id)) return { [TAG]: "ref", id };
        emitted.add(id);
      }
      if (v instanceof Date) {
        const t = v.getTime();
        return withId(id, { [TAG]: "date", v: Number.isNaN(t) ? "NaN" : t });
      }
      if (v instanceof RegExp) return withId(id, { [TAG]: "regexp", source: v.source, flags: v.flags });
      if (v instanceof ArrayBuffer) return withId(id, { [TAG]: "arraybuffer", v: toBase64(new Uint8Array(v)) });
      if (ArrayBuffer.isView(v)) {
        return withId(id, {
          [TAG]: "view",
          ctor: v.constructor.name,
          v: toBase64(new Uint8Array(v.buffer, v.byteOffset, v.byteLength)),
        });
      }
      if (typeof File !== "undefined" && v instanceof File) {
        const buf = await v.arrayBuffer();
        return withId(id, {
          [TAG]: "file",
          name: v.name,
          type: v.type,
          lastModified: v.lastModified,
          v: toBase64(new Uint8Array(buf)),
        });
      }
      if (typeof Blob !== "undefined" && v instanceof Blob) {
        const buf = await v.arrayBuffer();
        return withId(id, { [TAG]: "blob", type: v.type, v: toBase64(new Uint8Array(buf)) });
      }
      if (v instanceof Map) {
        const entries = [];
        for (const [k, val] of v.entries()) entries.push([await encodeValue(k), await encodeValue(val)]);
        return withId(id, { [TAG]: "map", v: entries });
      }
      if (v instanceof Set) {
        const items = [];
        for (const item of v.values()) items.push(await encodeValue(item));
        return withId(id, { [TAG]: "set", v: items });
      }
      if (Array.isArray(v)) {
        const arr = [];
        for (let i = 0; i < v.length; i++) arr.push(await encodeValue(v[i]));
        if (id !== undefined) return { [TAG]: "array", id, v: arr };
        return arr;
      }
      const keys = Object.keys(v);
      if (
        id !== undefined ||
        Object.prototype.hasOwnProperty.call(v, TAG) ||
        Object.prototype.hasOwnProperty.call(v, "__proto__")
      ) {
        const entries = [];
        for (const k of keys) entries.push([k, await encodeValue(v[k])]);
        return withId(id, { [TAG]: "object", v: entries });
      }
      const obj = {};
      for (const k of keys) setProp(obj, k, await encodeValue(v[k]));
      return obj;
    };
    return encodeValue(root);
  };

  const infos = await indexedDB.databases();
  const databases = [];
  for (const info of infos) {
    if (!info || typeof info.name !== "string") continue;
    let concurrentlyDeleted = false;
    const db = await new Promise((resolve, reject) => {
      const req = indexedDB.open(info.name);
      req.onupgradeneeded = (ev) => {
        if (ev.oldVersion === 0) {
          concurrentlyDeleted = true;
          if (req.transaction) req.transaction.abort();
        }
      };
      req.onsuccess = () => {
        if (concurrentlyDeleted) {
          req.result.close();
          resolve(null);
          return;
        }
        resolve(req.result);
      };
      req.onerror = () => {
        if (concurrentlyDeleted) {
          resolve(null);
          return;
        }
        reject(req.error || new Error("failed to open IndexedDB database " + info.name));
      };
      req.onblocked = () => reject(new Error("blocked opening IndexedDB database " + info.name));
    });
    if (!db) continue;
    const rawStores = [];
    const dbName = db.name;
    const dbVersion = db.version;
    try {
      const storeNames = Array.from(db.objectStoreNames);
      if (storeNames.length > 0) {
        await new Promise((resolve, reject) => {
          try {
            const tx = db.transaction(storeNames, "readonly");
            tx.oncomplete = () => resolve();
            tx.onerror = () => reject(tx.error || new Error("IndexedDB read transaction failed"));
            tx.onabort = () => reject(tx.error || new Error("IndexedDB read transaction aborted"));
            for (const storeName of storeNames) {
              const os = tx.objectStore(storeName);
              const indexes = [];
              for (const idxName of Array.from(os.indexNames)) {
                const idx = os.index(idxName);
                indexes.push({
                  name: idx.name,
                  keyPath: idx.keyPath,
                  unique: !!idx.unique,
                  multiEntry: !!idx.multiEntry,
                });
              }
              const records = [];
              rawStores.push({
                name: os.name,
                keyPath: os.keyPath,
                autoIncrement: !!os.autoIncrement,
                indexes,
                records,
              });
              const cursorReq = os.openCursor();
              cursorReq.onsuccess = () => {
                try {
                  const cursor = cursorReq.result;
                  if (!cursor) return;
                  records.push({ hasKey: os.keyPath === null, key: cursor.key, value: cursor.value });
                  cursor.continue();
                } catch (err) {
                  reject(err);
                }
              };
              cursorReq.onerror = () => reject(cursorReq.error || new Error("IndexedDB cursor failed"));
            }
          } catch (err) {
            reject(err);
          }
        });
      }
    } finally {
      db.close();
    }
    const stores = [];
    for (const s of rawStores) {
      const encodedRecords = [];
      for (const rec of s.records) {
        const out = { value: await encodeRecord(rec.value) };
        if (rec.hasKey) out.key = await encodeRecord(rec.key);
        encodedRecords.push(out);
      }
      stores.push({
        name: s.name,
        autoIncrement: s.autoIncrement,
        keyPath: s.keyPath,
        indexes: s.indexes,
        records: encodedRecords,
      });
    }
    databases.push({ name: dbName, version: dbVersion, stores });
  }
  return { localStorage: localStorageItems, indexedDB: databases };
}"#;

/// The function that answers the current document's origin and its
/// `localStorage` entries, or `null` when the document has no web origin or
/// denies storage access.
const READ_PAGE_STORAGE: &str = "() => { try { const o = location.origin; if (!o || o === 'null') return null; return { origin: o, items: Object.entries(localStorage) }; } catch { return null; } }";

/// The function that sets each of its entries in an origin's
/// `localStorage`.
const WRITE_STORAGE: &str = "(items) => { for (const [key, value] of items) localStorage.setItem(key, value); return true; }";

/// The function that restores `IndexedDB` databases in an origin's isolated
/// world. Takes `{ encoded, dbs }`: when `encoded` is `true` (live-browser
/// captured carry-over), record values and keys are decoded from `$gfIdbType`
/// structured-clone envelopes; when `false` (Playwright 1.64 `storageState`),
/// records are written verbatim without decoding.
const WRITE_INDEXED_DB: &str = r#"async (payload) => {
  const encoded = Boolean(payload && payload.encoded);
  const dbs = payload && Array.isArray(payload.dbs) ? payload.dbs : null;
  if (!dbs) return true;
  const TAG = "$gfIdbType";
  const VIEWS = Object.assign(Object.create(null), {
    Int8Array, Uint8Array, Uint8ClampedArray,
    Int16Array, Uint16Array, Int32Array, Uint32Array,
    Float32Array, Float64Array, BigInt64Array, BigUint64Array,
    DataView,
  });
  if (typeof Float16Array !== "undefined") VIEWS.Float16Array = Float16Array;
  const setProp = (obj, k, val) => {
    Object.defineProperty(obj, k, {
      value: val,
      enumerable: true,
      writable: true,
      configurable: true,
    });
  };
  const fromBase64 = (b64) => {
    const bin = atob(b64);
    const bytes = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    return bytes;
  };
  const decodeRecord = (root) => {
    const refs = new Map();
    const decodeValue = (v) => {
      if (v === null || typeof v !== "object") return v;
      if (Array.isArray(v)) return v.map(decodeValue);
      if (Object.prototype.hasOwnProperty.call(v, TAG)) {
        const reg = (out) => {
          if (v.id !== undefined) refs.set(v.id, out);
          return out;
        };
        switch (v[TAG]) {
          case "ref": {
            if (!refs.has(v.id)) throw new Error("unresolved IndexedDB reference: " + v.id);
            return refs.get(v.id);
          }
          case "undefined": return undefined;
          case "number":
            if (v.v === "NaN") return NaN;
            if (v.v === "Infinity") return Infinity;
            if (v.v === "-Infinity") return -Infinity;
            return -0;
          case "bigint": return BigInt(v.v);
          case "date": return reg(new Date(v.v === "NaN" ? NaN : v.v));
          case "regexp": return reg(new RegExp(v.source, v.flags));
          case "arraybuffer": return reg(fromBase64(v.v).buffer);
          case "view": {
            const bytes = fromBase64(v.v);
            if (v.ctor === "Uint8Array") return reg(bytes);
            const Ctor = VIEWS[v.ctor];
            if (!Ctor) throw new Error("unsupported IndexedDB view type: " + v.ctor);
            return reg(new Ctor(bytes.buffer));
          }
          case "file": return reg(new File([fromBase64(v.v)], v.name, { type: v.type, lastModified: v.lastModified }));
          case "blob": return reg(new Blob([fromBase64(v.v)], { type: v.type }));
          case "map": {
            const out = reg(new Map());
            for (const [k, val] of v.v) out.set(decodeValue(k), decodeValue(val));
            return out;
          }
          case "set": {
            const out = reg(new Set());
            for (const item of v.v) out.add(decodeValue(item));
            return out;
          }
          case "array": {
            const out = reg([]);
            for (const item of v.v) out.push(decodeValue(item));
            return out;
          }
          case "object": {
            const out = reg({});
            for (const [k, val] of v.v) setProp(out, k, decodeValue(val));
            return out;
          }
        }
      }
      const obj = {};
      for (const k of Object.keys(v)) setProp(obj, k, decodeValue(v[k]));
      return obj;
    };
    return decodeValue(root);
  };
  const restoreVal = (v) => (encoded ? decodeRecord(v) : v);
  for (const db of dbs) {
    await new Promise((resolve, reject) => {
      const req = indexedDB.open(db.name, db.version || 1);
      req.onupgradeneeded = () => {
        const conn = req.result;
        for (const store of db.stores || []) {
          if (!conn.objectStoreNames.contains(store.name)) {
            const opts = {};
            if (store.keyPath !== undefined && store.keyPath !== null) opts.keyPath = store.keyPath;
            if (store.autoIncrement) opts.autoIncrement = true;
            const os = conn.createObjectStore(store.name, opts);
            for (const idx of store.indexes || []) {
              os.createIndex(idx.name, idx.keyPath, { unique: !!idx.unique, multiEntry: !!idx.multiEntry });
            }
          }
        }
      };
      req.onblocked = () => reject(new Error("blocked opening IndexedDB database " + db.name));
      req.onerror = () => reject(req.error || new Error("failed to open IndexedDB database " + db.name));
      req.onsuccess = () => {
        const conn = req.result;
        try {
          const names = (db.stores || []).map((s) => s.name).filter((n) => conn.objectStoreNames.contains(n));
          if (!names.length) { conn.close(); resolve(true); return; }
          const tx = conn.transaction(names, "readwrite");
          for (const store of db.stores || []) {
            if (!conn.objectStoreNames.contains(store.name)) continue;
            const os = tx.objectStore(store.name);
            for (const rec of store.records || []) {
              const val = restoreVal(rec.value);
              if (os.keyPath === null && Object.prototype.hasOwnProperty.call(rec, "key") && rec.key !== undefined) {
                os.put(val, restoreVal(rec.key));
              } else {
                os.put(val);
              }
            }
          }
          tx.oncomplete = () => { conn.close(); resolve(true); };
          tx.onerror = () => { const err = tx.error; conn.close(); reject(err || new Error("IndexedDB write transaction failed")); };
          tx.onabort = () => { const err = tx.error; conn.close(); reject(err || new Error("IndexedDB write transaction aborted")); };
        } catch (err) {
          conn.close();
          reject(err);
        }
      };
    });
  }
  return true;
}"#;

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

/// What [`READ_ORIGIN_STORAGE`] answers for one origin.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CapturedOriginStorage {
    #[serde(default)]
    local_storage: Vec<(String, String)>,
    #[serde(default, rename = "indexedDB")]
    indexed_db: Vec<Value>,
}

impl<B: Connect> SessionDriver<B> {
    /// The `browserContextId` parameter passed to CDP commands that omit it
    /// for the browser's default context (Borrowed browsers and in-place
    /// `profile_directory` launches, ADR 0056).
    fn cdp_context_id(
        &self,
        context: &browser::BrowserContextID,
    ) -> Option<browser::BrowserContextID> {
        (!self.browser.uses_default_context() || self.explicit_non_default_context)
            .then(|| context.clone())
    }

    /// The Session's cookies and the `localStorage` and `IndexedDB` databases
    /// of each of `origins`, as its browser context holds them now; nothing
    /// when it has none.
    pub(crate) async fn capture(&self, origins: &Origins) -> Result<Carried, CallError> {
        Ok(self.capture_if_seated(origins).await?.unwrap_or_default())
    }

    /// Captures only non-persistent session cookies from this Session's
    /// browser context (used when relaunching an in-place `profile_directory`
    /// browser, where Chromium itself persists `localStorage`, `IndexedDB`,
    /// and persistent cookies on disk; ADRs 0040 and 0056).
    pub(crate) async fn capture_session_cookies(&self) -> Result<Carried, CallError> {
        let Some(context) = self.context.get() else {
            return Ok(Carried::default());
        };
        let browser = self.browser.connect().await?;
        let call = browser.opening();
        let cookies = browser
            .send(
                None,
                &storage::GetCookiesParams {
                    browser_context_id: self.cdp_context_id(context),
                },
                &call,
            )
            .await?
            .cookies
            .into_iter()
            .filter(|cookie| cookie.session)
            .map(cookie_param)
            .collect();
        Ok(Carried::from_captured(cookies, Vec::new(), Vec::new()))
    }

    /// Captures the Session's live cookies and origin storage when its browser
    /// context has been created, returning `Ok(None)` when no browser context
    /// exists yet and `Ok(Some(carried))` (including an empty [`Carried`] after
    /// deleting the last cookie) once seated (ADR 0092; #4784).
    pub(crate) async fn capture_if_seated(
        &self,
        origins: &Origins,
    ) -> Result<Option<Carried>, CallError> {
        let Some(context) = self.context.get() else {
            return Ok(None);
        };
        let browser = self.browser.connect().await?;
        let call = browser.opening();
        let context_id = self.cdp_context_id(context);
        let cookies = browser
            .send(
                None,
                &storage::GetCookiesParams {
                    browser_context_id: context_id.clone(),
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
        let mut indexed_db = Vec::new();
        for origin in origins.list() {
            let captured = read_origin_storage_for(&browser, context_id.as_ref(), &origin).await?;
            if !captured.local_storage.is_empty() {
                stored.push((origin.clone(), captured.local_storage));
            }
            if !captured.indexed_db.is_empty() {
                indexed_db.push((origin, Value::Array(captured.indexed_db)));
            }
        }
        Ok(Some(Carried::from_captured(cookies, stored, indexed_db)))
    }

    /// Reads the live `localStorage` entries for a single departed `origin` in
    /// the Session's browser context without hitting the network (#4784, #4785).
    /// Returns `Ok(None)` only when the browser context is not yet seated;
    /// fails closed with `Err` if the synthetic empty document fails to commit
    /// or returns an unreadable payload so stale departed-origin `localStorage`
    /// is never masked.
    pub(crate) async fn capture_origin_local_storage(
        &self,
        origin: &str,
    ) -> Result<Option<Vec<(String, String)>>, CallError> {
        let Some(context) = self.context.get() else {
            return Ok(None);
        };
        let browser = self.browser.connect().await?;
        let context_id = self.cdp_context_id(context);
        let captured = read_origin_storage_for(&browser, context_id.as_ref(), origin).await?;
        Ok(Some(captured.local_storage))
    }

    /// Puts `carried` into the Session's browser context, made first when
    /// it has none.
    pub(crate) async fn restore(&self, carried: &Carried) -> Result<(), CallError> {
        let browser = self.browser.connect().await?;
        let context = self.context_in(&browser).await?;
        let context_id = self.cdp_context_id(&context);
        let call = browser.opening();
        if !carried.cookies().is_empty() {
            browser
                .send(
                    None,
                    &storage::SetCookiesParams {
                        cookies: carried.cookies().to_vec(),
                        browser_context_id: context_id.clone(),
                    },
                    &call,
                )
                .await?;
        }
        // Group all writes for one origin onto a single committed empty
        // document so restoring localStorage + IndexedDB opens one target per
        // origin rather than one per storage layer.
        let mut by_origin: BTreeMap<&str, Vec<(&str, Value)>> = BTreeMap::new();
        for (origin, items) in carried.storage() {
            by_origin
                .entry(origin.as_str())
                .or_default()
                .push((WRITE_STORAGE, json!(items)));
        }
        for (origin, idb) in carried.indexed_db() {
            let payload = match idb {
                IndexedDbOrigin::Captured(dbs) => json!({ "encoded": true, "dbs": dbs }),
                IndexedDbOrigin::Playwright(dbs) => json!({ "encoded": false, "dbs": dbs }),
            };
            by_origin
                .entry(origin.as_str())
                .or_default()
                .push((WRITE_INDEXED_DB, payload));
        }
        for (origin, files) in carried.opfs() {
            by_origin
                .entry(origin.as_str())
                .or_default()
                .push((WRITE_OPFS, files.clone()));
        }
        for (origin, calls) in by_origin {
            on_origin(&browser, context_id.as_ref(), origin, &calls).await?;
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
                    browser_context_id: self.cdp_context_id(context),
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
                    browser_context_id: self.cdp_context_id(&context),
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
        let context_id = self.cdp_context_id(context);
        if clear_all {
            browser
                .send(
                    None,
                    &storage::ClearCookiesParams {
                        browser_context_id: context_id,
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
                    browser_context_id: context_id.clone(),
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
                    browser_context_id: context_id,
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
    /// this page's main-frame origin in `stored`, returning the observed
    /// [`Carried`] state together with the page's current web origin (if any).
    /// Runs in the guard's isolated world, never through `Runtime.enable`
    /// (ADR 0019), and opens no extra target.
    pub(crate) async fn capture_page_state_with_origin(
        &self,
        stored: &mut BTreeMap<String, Vec<(String, String)>>,
    ) -> Result<(Carried, Option<String>), CallError> {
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
        let mut current_origin = None;
        if let Some((origin, items)) = self.read_origin_storage(&call).await? {
            current_origin = Some(origin.clone());
            if items.is_empty() {
                stored.remove(&origin);
            } else {
                stored.insert(origin, items);
            }
        }
        let carried = Carried::from_captured(
            cookies,
            stored
                .iter()
                .map(|(origin, items)| (origin.clone(), items.clone()))
                .collect(),
            Vec::new(),
        );
        Ok((carried, current_origin))
    }

    /// Captures the Session's cookies from its browser context and refreshes
    /// this page's main-frame origin in `stored`, returning what the Session
    /// would carry on a resume. Runs in the guard's isolated world, never
    /// through `Runtime.enable` (ADR 0019), and opens no extra target.
    pub(crate) async fn capture_page_state(
        &self,
        stored: &mut BTreeMap<String, Vec<(String, String)>>,
    ) -> Result<Carried, CallError> {
        self.capture_page_state_with_origin(stored)
            .await
            .map(|(carried, _)| carried)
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
        let mut last_gone = None;
        for _ in 0..2 {
            let (context, _) = self
                .worlds()
                .get_or_create_main_guard(&self.frame, || async {
                    self.browser
                        .send(
                            Some(&self.session),
                            &isolated_world(self.frame.clone()),
                            call,
                        )
                        .await
                        .map(|world| world.execution_context_id)
                })
                .await?;
            match self
                .browser
                .try_send_within(
                    Some(&self.session),
                    &world::call_typed::<_, OriginStorage>(READ_PAGE_STORAGE, (), context),
                    self.browser.deadlines.command_limit(call),
                )
                .await
            {
                Ok(called) => {
                    let Some(parsed) = called.result.value else {
                        return Ok(None);
                    };
                    if !(parsed.origin.starts_with("http://")
                        || parsed.origin.starts_with("https://"))
                    {
                        return Ok(None);
                    }
                    return Ok(Some((parsed.origin, parsed.items)));
                }
                Err(Failure::Unreadable { .. }) => return Ok(None),
                Err(
                    failure @ Failure::Refused {
                        refusal: Refusal::ContextGone,
                        ..
                    },
                ) => {
                    self.worlds().forget_main_guard(&self.frame, context);
                    last_gone = Some(failure);
                }
                Err(failure) => return Err(self.browser.failed(call, &failure).await),
            }
        }
        let failure = last_gone.expect("invariant: loop exits only after recording ContextGone");
        Err(self.browser.failed(call, &failure).await)
    }
}

/// Reads `localStorage` and `IndexedDB` for `origin` on a temporary empty
/// document in `context`, failing closed if the document fails to commit or
/// returns an empty/malformed payload (#4784, #4785).
async fn read_origin_storage_for(
    browser: &Browser,
    context: Option<&browser::BrowserContextID>,
    origin: &str,
) -> Result<CapturedOriginStorage, CallError> {
    let Some(mut values) = on_origin(
        browser,
        context,
        origin,
        &[(READ_ORIGIN_STORAGE, Value::Null)],
    )
    .await?
    else {
        return Err(CallError::protocol(
            ProtocolFailure::InternalError,
            format!("a Session's origin {origin} could not commit to capture storage"),
        ));
    };
    let read = values.pop().unwrap_or(Value::Null);
    if read.is_null() {
        return Err(CallError::protocol(
            ProtocolFailure::InternalError,
            format!("a Session's storage of {origin} returned an empty payload"),
        ));
    }
    serde_json::from_value(read).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("a Session's storage of {origin} had an unexpected shape: {error}"),
        )
    })
}

/// Calls each `(function, argument)` pair in order in the guard's world of a
/// single page of `context` that holds an empty document of `origin`, and
/// answers their return values (`None` when the browser refused or timed out
/// committing the empty document); the page closes whatever happens.
async fn on_origin(
    browser: &Browser,
    context: Option<&browser::BrowserContextID>,
    origin: &str,
    calls: &[(&str, Value)],
) -> Result<Option<Vec<Value>>, CallError> {
    let call = browser.opening();
    let created = browser
        .send(
            None,
            &target::CreateTargetParams {
                url: "about:blank".to_owned(),
                browser_context_id: context.cloned(),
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
    let answered = run_on(browser, &created.target_id, origin, calls, &call).await;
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

/// Attaches to the page `page_target`, commits an empty document of `origin`
/// in it, and runs each `(function, argument)` call in the guard's isolated
/// world.
async fn run_on(
    browser: &Browser,
    page_target: &target::TargetID,
    origin: &str,
    calls: &[(&str, Value)],
    call: &Call,
) -> Result<Option<Vec<Value>>, CallError> {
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
            return Ok(None);
        }
        Ok(Err(error)) => return Err(error),
    }
    let world = browser
        .send(Some(&session), &isolated_world(page_target.clone()), call)
        .await?;
    let mut results = Vec::with_capacity(calls.len());
    for (function, argument) in calls {
        let called = browser
            .send(
                Some(&session),
                &world::call(function, argument.clone(), world.execution_context_id),
                call,
            )
            .await?;
        if let Some(thrown) = called.exception_details {
            let reason = thrown
                .exception
                .as_ref()
                .and_then(|exception| exception.description.as_deref())
                .unwrap_or(&thrown.text);
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!("a Session's storage of {origin} could not be carried: {reason}"),
            ));
        }
        results.push(called.result.value.unwrap_or(Value::Null));
    }
    Ok(Some(results))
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
