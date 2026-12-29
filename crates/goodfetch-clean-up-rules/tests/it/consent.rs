//! The Consent prompt runner's bundle (ADR 0048): autoconsent's library,
//! heuristics and rules with Goodfetch's runner and snippet table, as the
//! engine evaluates it in the guard's isolated world of every frame.

use std::io::Write as _;

use goodfetch_clean_up_rules::consent::{self, Runner, World};
use rstest::rstest;

/// Each snippet runs in the world the snippet table classes it in: those
/// that read or call a vendor's own JavaScript in the main world, those
/// that reach only the DOM, cookies or storage in the isolated world, and
/// one that clicks through a synthetic event nowhere.
/// Covers: story:5-100
#[rstest]
#[case::cookiebots_withdraw("EVAL_COOKIEBOT_3", World::Main)]
#[case::onetrusts_active_groups("EVAL_ONETRUST_1", World::Main)]
#[case::usercentrics_api("EVAL_USERCENTRICS_API_2", World::Main)]
#[case::moove_checkboxes("EVAL_MOOVE_0", World::Isolated)]
#[case::a_cookie_read("EVAL_BORLABS_0", World::Isolated)]
#[case::a_synthetic_click("EVAL_COOKIE_POPUP_CLOSE", World::Dropped)]
fn each_snippet_runs_in_the_world_the_table_classes_it_in(
    #[case] snippet: &str,
    #[case] world: World,
) {
    assert_eq!(consent::world(snippet), Some(world));
}

/// A snippet the pinned library does not have is in no world.
/// Covers: story:5-100
#[test]
fn a_snippet_the_library_does_not_have_is_in_no_world() {
    assert_eq!(consent::world("EVAL_NOT_A_SNIPPET"), None);
}

/// A rule that names a dropped snippet is left out of the bundle, by the
/// snippet it names, and every other rule of autoconsent's is in it.
/// Covers: story:5-100
#[test]
fn a_rule_that_names_a_dropped_snippet_is_left_out_of_the_bundle() {
    let rules: serde_json::Value =
        serde_json::from_str(include_str!("../../consent/autoconsent/compact-rules.json"))
            .expect("autoconsent's rules are JSON");
    let names: Vec<&str> = rules["r"]
        .as_array()
        .expect("the rules are a list")
        .iter()
        .map(|rule| rule[1].as_str().expect("a compact rule's name is a string"))
        .collect();

    let runner = Runner::embedded().expect("the embedded runner decompresses");

    let left_out: Vec<&str> = names
        .into_iter()
        .filter(|name| {
            let quoted = serde_json::to_string(name).expect("a name serializes");
            !runner.source().contains(&quoted)
        })
        .collect();
    assert_eq!(left_out, ["cookie-popup-close-cookies"]);
}

/// autoconsent's library and heuristics reach the bundle as their authors
/// published them (ADR 0018), followed by Goodfetch's runner.
/// Covers: story:5-100
#[test]
fn the_bundle_carries_autoconsents_files_unmodified_and_the_runner() {
    let runner = Runner::embedded().expect("the embedded runner decompresses");
    let source = runner.source();
    assert!(source.contains(include_str!("../../consent/autoconsent/autoconsent.cjs.js")));
    assert!(source.contains(include_str!("../../consent/autoconsent/heuristics.cjs.js")));
    assert!(source.contains(include_str!("../../consent/runner.js")));
}

const LATE_CMP_HARNESS: &str = r#"
const vm = require("node:vm");
const fs = require("node:fs");
const runnerSrc = fs.readFileSync(0, "utf8");

function makeEnv({ asyncHeuristic = false } = {}) {
  const sent = [];
  let savedCallback = null;
  let resolveHeuristicClick = null;

  class Element {}
  class HTMLElement extends Element {
    click() {}
  }
  class HTMLInputElement extends HTMLElement {}
  class Node {}
  class ShadowRoot {}
  Node.prototype.appendChild = function appendChild(n) { return n; };
  Node.prototype.insertBefore = function insertBefore(n) { return n; };
  Element.prototype.append = function append() {};
  Element.prototype.prepend = function prepend() {};
  Element.prototype.remove = function remove() {};
  Object.defineProperty(HTMLElement.prototype, "innerText", {
    configurable: true,
    get() { return this._innerText ?? ""; },
    set(v) { this._innerText = v; },
  });
  Object.defineProperty(Node.prototype, "textContent", {
    configurable: true,
    get() { return this._textContent ?? ""; },
    set(v) { this._textContent = v; },
  });

  const rejectBtn = Object.assign(new HTMLElement(), {
    isConnected: true,
    _innerText: "Reject all",
    checkVisibility: () => true,
    getBoundingClientRect: () => ({ width: 80, height: 30, left: 0, top: 0, right: 80, bottom: 30 }),
  });
  const dialogEl = Object.assign(new HTMLElement(), {
    isConnected: true,
    _innerText: "We use cookies",
    matches: (sel) => sel.includes("dialog"),
    checkVisibility: () => true,
    getBoundingClientRect: () => ({ width: 200, height: 100, left: 0, top: 0, right: 200, bottom: 100 }),
    querySelectorAll: (sel) => (sel.includes("button") ? [rejectBtn] : []),
  });

  let promptVisible = asyncHeuristic;
  const document = {
    documentElement: null,
    body: {},
    addEventListener() {},
    createElement: () => ({ matches: () => true, querySelector: () => null }),
    querySelector: () => null,
    createTreeWalker: (_root, _what, filter) => {
      let idx = 0;
      const nodes = promptVisible ? [dialogEl] : [];
      return {
        nextNode() {
          while (idx < nodes.length) {
            const n = nodes[idx++];
            filter.acceptNode(n);
            return n;
          }
          return null;
        },
      };
    },
  };

  class BaseDomActions {
    elementSelector() { return []; }
    elementExists() { return false; }
    setStyle() { return true; }
  }
  class FakeAutoConsent {
    constructor(cb) {
      savedCallback = cb;
      this.rules = [];
      this.domActions = new BaseDomActions();
    }
    receiveMessageCallback() {}
  }

  const sandbox = {
    Element,
    HTMLElement,
    HTMLInputElement,
    Node,
    ShadowRoot,
    NodeFilter: { SHOW_ELEMENT: 1, FILTER_SKIP: 3, FILTER_REJECT: 2 },
    MutationObserver: class { observe() {} },
    CSS: { escape: (s) => s },
    performance: { now: () => 0 },
    location: { href: "https://consent.test/late-cmp" },
    innerWidth: 1280,
    innerHeight: 720,
    getComputedStyle: () => ({ position: "static" }),
    document,
    setTimeout: (fn, ms) => {
      if (ms === 3000) return 1;
      return global.setTimeout(fn, 0);
    },
    clearTimeout: () => {},
  };
  sandbox.window = sandbox;
  sandbox.top = sandbox;
  let api = null;
  sandbox.__bind = (raw) => {
    const msg = JSON.parse(raw);
    sent.push(msg);
    if (msg.kind === "click" && asyncHeuristic) {
      resolveHeuristicClick = () => api.answer(msg.id, true);
    }
  };

  vm.createContext(sandbox);
  vm.runInContext(`${runnerSrc}\nrunner`, sandbox)({
    autoconsent: { default: FakeAutoConsent, evalSnippets: {} },
    heuristics: {
      isExcludedPopup: () => false,
      checkHeuristicPatterns: (t) => ({ patterns: t.includes("cookies") ? ["cookies"] : [] }),
      classifyButtons: (btns) => {
        for (const b of btns) b.regexClassification = "reject";
      },
    },
    rules: { v: 1, s: [], r: [] },
    worlds: {},
  });

  api = vm.runInContext('globalThis[Symbol.for("goodfetch.consent")]', sandbox);
  api.start("__bind", true);
  return {
    sent,
    emit: (msg) => savedCallback(msg),
    finishHeuristicClick: () => {
      promptVisible = false;
      dialogEl.isConnected = false;
      resolveHeuristicClick();
    },
  };
}

(async () => {
  // Case 1: heuristics already ran & settled pass 1; late CMP fails on same instance.
  const c1 = makeEnv();
  await c1.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "started" } });
  await new Promise((r) => setImmediate(r));
  const settledAfterPass1 = c1.sent.filter((m) => m.kind === "settled").length;
  if (settledAfterPass1 !== 1) throw new Error(`expected 1 settled after pass 1, got ${settledAfterPass1}`);

  // Extra report retry with no pendingFailed must NOT emit a 2nd settled.
  await c1.emit({ type: "report", state: { findCmpAttempts: 3, lifecycle: "started" } });
  await new Promise((r) => setImmediate(r));
  if (c1.sent.filter((m) => m.kind === "settled").length !== 1) {
    throw new Error(`spurious settled on retry without pendingFailed: ${JSON.stringify(c1.sent)}`);
  }

  // Late CMP renders, popupFound -> optOutResult(false).
  await c1.emit({ type: "popupFound", cmp: "Onetrust" });
  await c1.emit({ type: "optOutResult", cmp: "Onetrust", result: false });
  await new Promise((r) => setImmediate(r));

  const failedIdx = c1.sent.findIndex((m) => m.kind === "outcome" && m.action === "failed");
  const settledAfterFailed = c1.sent.slice(failedIdx + 1).filter((m) => m.kind === "settled").length;
  if (failedIdx < 0 || settledAfterFailed !== 1) {
    throw new Error(`expected settled after late failed outcome, sent=${JSON.stringify(c1.sent)}`);
  }

  // Case 2: while heuristicLook is still in flight, another report retry must NOT settle early.
  const c2 = makeEnv({ asyncHeuristic: true });
  await c2.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "started" } });
  await new Promise((r) => setImmediate(r));
  await c2.emit({ type: "report", state: { findCmpAttempts: 3, lifecycle: "started" } });
  await new Promise((r) => setImmediate(r));
  if (c2.sent.some((m) => m.kind === "settled")) {
    throw new Error(`settled prematurely while heuristicLook was in flight: ${JSON.stringify(c2.sent)}`);
  }
  c2.finishHeuristicClick();
  await new Promise((r) => setImmediate(r));
  await new Promise((r) => setImmediate(r));
  if (c2.sent.filter((m) => m.kind === "settled").length !== 1) {
    throw new Error(`expected 1 settled after heuristicLook finished: ${JSON.stringify(c2.sent)}`);
  }
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
"#;

/// Regression for R4 Bug 1: when pass 1 already ran heuristics (`heuristicsRan`
/// is `true`) and emitted the first `settled`, and that same `AutoConsent`
/// instance later fires `popupFound` -> `optOutResult { result: false }`,
/// `fallBack()` must still call `settle(generation)` so `pendingFailed` emits a
/// flushing `settled` instead of stranding `pending_failed_extra` on the live
/// document. Extra `report` retries with no `pendingFailed` must not emit
/// spurious `settled` messages, and an in-flight `heuristicLook` must not
/// settle prematurely.
/// Covers: story:5-100
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test executes runner.js directly under Node"
)]
fn late_cmp_failed_after_heuristics_already_ran_still_emits_settled() {
    let runner_src = include_str!("../../consent/runner.js");
    let mut child = std::process::Command::new("node")
        .args(["-e", LATE_CMP_HARNESS])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("node spawns for runner.js integration test");
    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(runner_src.as_bytes())
        .expect("write runner.js to node stdin");
    let output = child.wait_with_output().expect("node finishes");
    assert!(
        output.status.success(),
        "runner.js test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

const SELECTOR_OF_HARNESS: &str = r#"
const fs = require("node:fs");
const vm = require("node:vm");
const runnerSrc = fs.readFileSync(0, "utf8");

class FakeNode {
  constructor(localName) {
    this.localName = localName;
    this.tagName = localName.toUpperCase();
    this.id = "";
    this.parentElement = null;
    this.children = [];
    this.isConnected = true;
    this._innerText = "";
    this._textContent = "";
    this.shadowRoot = null;
  }
  appendChild(child) {
    child.parentElement = this;
    this.children.push(child);
    return child;
  }
  insertBefore(child) { return child; }
  getRootNode() { return document; }
  matches() { return false; }
  querySelector() { return null; }
  querySelectorAll() { return []; }
  checkVisibility() { return true; }
  getBoundingClientRect() { return { left: 0, top: 0, right: 300, bottom: 200, width: 300, height: 200 }; }
}
class FakeElement extends FakeNode {
  append() {}
  prepend() {}
  remove() {}
}
class FakeHTMLElement extends FakeElement { click() {} }
class FakeHTMLInputElement extends FakeHTMLElement {}
class FakeShadowRoot {}
Object.defineProperty(FakeHTMLElement.prototype, "innerText", {
  configurable: true,
  get() { return this._innerText ?? ""; },
  set(v) { this._innerText = v; },
});
Object.defineProperty(FakeNode.prototype, "textContent", {
  configurable: true,
  get() { return this._textContent ?? ""; },
  set(v) { this._textContent = v; },
});

const html = new FakeHTMLElement("html");
const body = new FakeHTMLElement("body");
body.innerText = "Cookie consent notice";
html.appendChild(body);

const document = {
  documentElement: html,
  body,
  querySelector: () => null,
  querySelectorAll: () => [],
  createElement: (tag) => new FakeHTMLElement(tag),
  createTreeWalker: () => ({ nextNode: () => null }),
  elementFromPoint: () => body,
  addEventListener: () => {},
};

const sent = [];
const sandbox = {
  console,
  setTimeout: (fn, ms) => (ms === 3000 ? 1 : setTimeout(fn, ms)),
  clearTimeout,
  performance: { now: () => 1000 },
  location: { href: "https://cmp.test/iframe" },
  innerWidth: 300,
  innerHeight: 200,
  CSS: { escape: (s) => s },
  Node: FakeNode,
  Element: FakeElement,
  HTMLElement: FakeHTMLElement,
  HTMLInputElement: FakeHTMLInputElement,
  ShadowRoot: FakeShadowRoot,
  MutationObserver: class { observe() {} },
  NodeFilter: { SHOW_ELEMENT: 1, FILTER_SKIP: 3, FILTER_REJECT: 2 },
  getComputedStyle: () => ({ position: "fixed" }),
  document,
  window: null,
};
sandbox.window = sandbox;
sandbox.top = {}; // !top child frame
let api = null;
sandbox.__bind = (raw) => {
  const msg = JSON.parse(raw);
  sent.push(msg);
  if (msg.kind === "frame_prompt") {
    queueMicrotask(() => api.answer(msg.id, "hide"));
  } else if (msg.kind === "sheet") {
    queueMicrotask(() => api.answer(msg.id, true));
  }
};

class FakeAutoConsent {
  constructor(cb) {
    this.cb = cb;
    this.rules = [];
    this.domActions = new (class {
      elementSelector() { return []; }
      elementExists() { return false; }
      setStyle() { return false; }
    })();
  }
  receiveMessageCallback() {
    queueMicrotask(() => this.cb({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } }));
  }
}

vm.createContext(sandbox);
vm.runInContext(`${runnerSrc}\nrunner`, sandbox)({
  autoconsent: { default: FakeAutoConsent, evalSnippets: {} },
  heuristics: {
    isExcludedPopup: () => false,
    checkHeuristicPatterns: () => ({ patterns: ["cookie"] }),
    classifyButtons: () => {},
  },
  rules: { v: 1, s: [], r: [] },
  worlds: {},
});
api = vm.runInContext('globalThis[Symbol.for("goodfetch.consent")]', sandbox);
api.start("__bind", true);

setTimeout(() => {
  const framePrompt = sent.find((m) => m.kind === "frame_prompt");
  if (!framePrompt) {
    console.error("missing frame_prompt:", sent);
    process.exit(1);
  }
  if (framePrompt.selector !== "html > body:nth-of-type(1)") {
    console.error("unexpected selector:", framePrompt.selector);
    process.exit(1);
  }
  if (framePrompt.selector.includes(":nth-of-type(0)")) {
    console.error("emitted unmatchable :nth-of-type(0):", framePrompt.selector);
    process.exit(1);
  }
  const sheet = sent.find((m) => m.kind === "sheet" && m.text.includes("display: none"));
  if (!sheet || !sheet.text.startsWith("html > body:nth-of-type(1) {")) {
    console.error("unexpected sheet text:", sheet);
    process.exit(1);
  }
}, 50);
"#;

/// Regression for B2 (#4925): `runner.js`'s `selectorOf` must emit `html`
/// (never unmatchable `html:nth-of-type(0)`) when climbing to `<html>` with no
/// uniquely-`id`'d ancestor, so child-frame notice hiding and top-document wall
/// selectors match in CSS.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test executes runner.js directly under Node"
)]
fn runner_selector_of_never_emits_nth_of_type_zero_without_ancestor_id() {
    let runner_src = include_str!("../../consent/runner.js");
    let mut child = std::process::Command::new("node")
        .args(["-e", SELECTOR_OF_HARNESS])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("node spawns for runner.js selectorOf test");
    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(runner_src.as_bytes())
        .expect("write runner.js to node stdin");
    let output = child.wait_with_output().expect("node finishes");
    assert!(
        output.status.success(),
        "runner.js selectorOf test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

const CONTROL_SEQ_HARNESS: &str = r##"
const fs = require("node:fs");
const vm = require("node:vm");
const runnerSrc = fs.readFileSync(0, "utf8");

function makeHarness({ readable = false, top = true, withReject = false, inputRejectInLabel = false } = {}) {
  const sent = [];
  const initConfigs = [];
  const evalResps = [];
  const listeners = new Map();
  let now = 0;
  let mutationCb = null;
  let savedCallback = null;
  let lastDomActions = null;

  class Element {
    constructor() {
      this.id = "";
      this.localName = "div";
      this.isConnected = true;
      this.shadowRoot = null;
      this.parentElement = null;
      this.children = [];
    }
    contains(node) {
      return node === this || this.children.includes(node);
    }
    closest(sel) {
      if (sel === "label" && this._label) return this._label;
      return sel.includes("button") && this._isButton ? this : null;
    }
    getAttribute() { return null; }
    matches(sel) { return Boolean(this._isDialog && sel.includes("dialog")); }
    querySelector() { return null; }
    querySelectorAll(sel) { return sel.includes("button") ? this.children : []; }
    checkVisibility() { return true; }
    getBoundingClientRect() {
      return this._rect ?? { left: 0, top: 0, right: 200, bottom: 100, width: 200, height: 100 };
    }
    getRootNode() { return document; }
  }
  class HTMLElement extends Element {
    click() {}
  }
  class HTMLInputElement extends HTMLElement {}
  class Node {}
  class ShadowRoot {}
  Node.prototype.appendChild = function appendChild(n) { return n; };
  Node.prototype.insertBefore = function insertBefore(n) { return n; };
  Element.prototype.append = function append() {};
  Element.prototype.prepend = function prepend() {};
  Element.prototype.remove = function remove() {};
  Object.defineProperty(HTMLElement.prototype, "innerText", {
    configurable: true,
    get() { return this._innerText ?? ""; },
    set(v) { this._innerText = v; },
  });
  Object.defineProperty(Node.prototype, "textContent", {
    configurable: true,
    get() { return this._textContent ?? ""; },
    set(v) { this._textContent = v; },
  });

  const makePrompt = (id) => {
    const btn = Object.assign(new HTMLElement(), {
      localName: "button",
      _isButton: true,
      _innerText: "Accept all",
    });
    const children = [btn];
    let rejectBtn = null;
    if (withReject) {
      if (inputRejectInLabel) {
        const label = Object.assign(new HTMLElement(), {
          localName: "label",
          _innerText: "Reject all",
        });
        rejectBtn = Object.assign(new HTMLInputElement(), {
          localName: "input",
          _isButton: true,
          value: "Reject all",
          labels: [label],
          _label: label,
        });
      } else {
        rejectBtn = Object.assign(new HTMLElement(), {
          localName: "button",
          _isButton: true,
          _innerText: "Reject all",
        });
      }
      children.push(rejectBtn);
    }
    const dlg = Object.assign(new HTMLElement(), {
      id,
      localName: "dialog",
      _isDialog: true,
      _innerText: "We use cookies",
      children,
      _rect: readable
        ? { left: 0, top: 620, right: 200, bottom: 720, width: 200, height: 100 }
        : { left: 0, top: 0, right: 1280, bottom: 720, width: 1280, height: 720 },
    });
    btn.parentElement = dlg;
    if (rejectBtn) rejectBtn.parentElement = dlg;
    return { dialog: dlg, acceptBtn: btn, rejectBtn };
  };
  const firstPrompt = makePrompt("cmp-wall");
  const prompts = [firstPrompt];
  const dialog = firstPrompt.dialog;
  const acceptBtn = firstPrompt.acceptBtn;

  const document = {
    documentElement: new Element(),
    body: dialog,
    addEventListener(type, fn, capture) {
      if (type === "click" && capture) listeners.set(fn, true);
    },
    removeEventListener(type, fn, capture) {
      if (type === "click" && capture) listeners.delete(fn);
    },
    createElement: () => ({ matches: () => true, querySelector: () => null }),
    querySelector: (sel) =>
      sel === "#cmp" || sel === "#cmp1" || sel === "#cmp2" ? dialog : null,
    querySelectorAll: (sel) =>
      prompts.filter((p) => p.dialog.id !== "" && sel === `#${p.dialog.id}`).map((p) => p.dialog),
    elementFromPoint: () => (readable ? null : dialog),
    createTreeWalker: (_root, _what, filter) => {
      let idx = 0;
      const nodes = prompts.map((p) => p.dialog);
      return {
        nextNode() {
          while (idx < nodes.length) {
            const n = nodes[idx++];
            filter.acceptNode(n);
            return n;
          }
          return null;
        },
      };
    },
  };

  class BaseDomActions {
    elementSelector(sel) {
      if (sel === ".multi") return [acceptBtn, firstPrompt.rejectBtn].filter(Boolean);
      return [];
    }
    elementExists() { return true; }
    setStyle() { return true; }
  }
  class FakeAutoConsent {
    constructor(cb) {
      savedCallback = cb;
      this.rules = [];
      this.domActions = new BaseDomActions();
    }
    receiveMessageCallback(msg) {
      if (msg.type === "initResp") {
        initConfigs.push(msg.config);
        lastDomActions = this.domActions;
      } else if (msg.type === "evalResp") {
        evalResps.push(msg);
      }
    }
  }

  const sandbox = {
    Element,
    HTMLElement,
    HTMLInputElement,
    Node,
    ShadowRoot,
    NodeFilter: { SHOW_ELEMENT: 1, FILTER_SKIP: 3, FILTER_REJECT: 2 },
    MutationObserver: class {
      constructor(cb) { mutationCb = cb; }
      observe() {}
    },
    CSS: { escape: (s) => s },
    performance: { now: () => now },
    location: { href: "https://consent.test/seq" },
    innerWidth: 1280,
    innerHeight: 720,
    getComputedStyle: () => ({ position: "fixed" }),
    document,
    setTimeout: (fn, ms) => (ms === 3000 ? 1 : global.setTimeout(fn, 0)),
    clearTimeout: () => {},
  };
  sandbox.window = sandbox;
  sandbox.top = top ? sandbox : {};
  sandbox.__bind = (raw) => sent.push(JSON.parse(raw));

  vm.createContext(sandbox);
  vm.runInContext(`${runnerSrc}\nrunner`, sandbox)({
    autoconsent: { default: FakeAutoConsent, evalSnippets: {} },
    heuristics: {
      isExcludedPopup: () => false,
      checkHeuristicPatterns: (t) => ({ patterns: t.includes("cookies") ? ["cookies"] : [] }),
      classifyButtons: (btns) => {
        for (const b of btns) {
          const lower = b.text.toLowerCase();
          if (lower.includes("reject")) b.regexClassification = "reject";
          else if (lower.includes("accept")) b.regexClassification = "accept";
          else b.regexClassification = "unknown";
        }
      },
    },
    rules: { v: 1, s: [], r: [] },
    worlds: { EVAL_MAIN_1: "main" },
  });

  const api = vm.runInContext('globalThis[Symbol.for("goodfetch.consent")]', sandbox);
  const fireTrustedAcceptClick = async (targetPrompt = firstPrompt) => {
    for (const fn of [...listeners.keys()]) {
      fn({
        isTrusted: true,
        target: targetPrompt.acceptBtn,
        composedPath: () => [targetPrompt.acceptBtn, targetPrompt.dialog],
      });
    }
    await new Promise((r) => global.setTimeout(r, 10));
  };
  const addPrompt = (id) => {
    const extra = makePrompt(id);
    prompts.push(extra);
    return extra;
  };
  const triggerMutation = (node = dialog) => {
    mutationCb?.([{ type: "childList", addedNodes: [node] }]);
  };
  const flush = () => new Promise((r) => global.setTimeout(r, 10));
  return {
    api,
    sent,
    initConfigs,
    evalResps,
    listeners,
    firstPrompt,
    setNow: (v) => { now = v; },
    triggerMutation,
    emit: (msg) => savedCallback(msg),
    domActions: () => lastDomActions,
    fireTrustedAcceptClick,
    addPrompt,
    flush,
  };
}

function assertEq(actual, expected, label) {
  if (actual !== expected) {
    throw new Error(`${label}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
  }
}

(async () => {
  // 1. setControl(true, 2) then stale start("__bind", true, false, 1):
  //    keeps controlHeld === true, keeps onPersonClick attached, emits control_seq: 2.
  {
    const h = makeHarness();
    assertEq(h.api.setControl(true, 2), "paused", "case1 setControl(true, 2)");
    assertEq(h.api.start("__bind", true, false, 1), "started", "case1 stale start");
    assertEq(h.initConfigs[0].autoAction, null, "case1 autoAction stays paused");
    assertEq(h.initConfigs[0].enablePrehide, false, "case1 enablePrehide stays false");
    assertEq(h.listeners.size, 1, "case1 onPersonClick stays attached");
    assertEq(h.domActions().hide("#cmp", "display"), false, "case1 hide blocked under control");
    assertEq(h.domActions().prehide("#cmp"), false, "case1 prehide blocked under control");
    await h.fireTrustedAcceptClick();
    const ans = h.sent.find((m) => m.kind === "person_answer");
    if (!ans) throw new Error(`case1 missing person_answer: ${JSON.stringify(h.sent)}`);
    assertEq(ans.control_seq, 2, "case1 person_answer control_seq");
  }

  // 2. setControl(false, 2) (returns "unchanged" from initial false, still sets controlSeq = 2)
  //    then stale start("__bind", true, true, 1): keeps controlHeld === false, autoAction "optOut",
  //    enablePrehide true.
  {
    const h = makeHarness();
    assertEq(h.api.setControl(false, 2), "unchanged", "case2 setControl(false, 2)");
    assertEq(h.api.start("__bind", true, true, 1), "started", "case2 stale start(true, 1)");
    assertEq(h.initConfigs[0].autoAction, "optOut", "case2 autoAction stays optOut");
    assertEq(h.initConfigs[0].enablePrehide, true, "case2 enablePrehide stays true");
    assertEq(h.listeners.size, 0, "case2 onPersonClick not attached");
  }

  // 3. start("__bind", true, true, 1) -> setControl(true, 2) ("unchanged" still advances controlSeq)
  //    -> trusted click emits control_seq: 2; delayed setControl(false, 1) returns "stale" and
  //    keeps controlHeld === true.
  {
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, true, 1), "started", "case3 start(true, 1)");
    assertEq(h.api.setControl(true, 2), "unchanged", "case3 force-takeover setControl(true, 2)");
    await h.fireTrustedAcceptClick();
    const first = h.sent.filter((m) => m.kind === "person_answer");
    assertEq(first.length, 1, "case3 first person_answer count");
    assertEq(first[0].control_seq, 2, "case3 force-takeover updated control_seq to 2");

    assertEq(h.api.setControl(false, 1), "stale", "case3 delayed setControl(false, 1)");
    assertEq(h.listeners.size, 1, "case3 onPersonClick still attached after stale release");
    const secondPrompt = h.addPrompt("cmp-wall-2");
    await h.fireTrustedAcceptClick(secondPrompt);
    const answers = h.sent.filter((m) => m.kind === "person_answer");
    assertEq(answers.length, 2, "case3 second person_answer count");
    assertEq(answers[1].control_seq, 2, "case3 still emits control_seq: 2");
  }

  // 4. Legacy unsequenced setControl(true) + start("__bind", true) omits control_seq.
  {
    const h = makeHarness();
    assertEq(h.api.setControl(true), "paused", "case4 legacy setControl(true)");
    assertEq(h.api.start("__bind", true), "started", "case4 legacy start");
    assertEq(h.listeners.size, 1, "case4 legacy onPersonClick stays attached");
    await h.fireTrustedAcceptClick();
    const ans = h.sent.find((m) => m.kind === "person_answer");
    if (!ans) throw new Error(`case4 missing person_answer: ${JSON.stringify(h.sent)}`);
    assertEq("control_seq" in ans, false, "case4 legacy omits control_seq");
  }

  // 5. setControl(true) while prehide + hiding rules are active clears rules so unprehide sends "".
  {
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case5 start(false, 1)");
    h.domActions().hide("#other", "display");
    h.domActions().prehide("#cmp");
    assertEq(h.api.setControl(true, 2), "paused", "case5 setControl(true, 2)");
    const sheets = h.sent.filter((m) => m.kind === "sheet");
    assertEq(sheets[sheets.length - 1].text, "", "case5 unprehide clears rules and sends empty sheet");
  }

  // 6. R7 B4 Case A1: unsent SET_CONTROL(true) — setControl(false) ("unchanged") arrives
  //    while heuristicLook is awaiting Wall, then ANSWER("paused") arrives. Must NOT settle
  //    prematurely; must start a retry pass that emits a second Wall -> Outcome(Wall) -> settled.
  {
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case6 start");
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const wall1 = h.sent.find((m) => m.kind === "wall");
    if (!wall1) throw new Error(`case6 missing first wall: ${JSON.stringify(h.sent)}`);
    assertEq(h.api.setControl(false, 2), "unchanged", "case6 setControl(false) while acting");
    h.api.answer(wall1.id, "paused");
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "settled"),
      false,
      "case6 must not settle before retry pass finishes",
    );
    // Retry pass created a new AutoConsent instance; drive its fallback to heuristics.
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const walls = h.sent.filter((m) => m.kind === "wall");
    assertEq(walls.length, 2, "case6 retry pass re-asks wall");
    h.api.answer(walls[1].id, "block");
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome" && m.action === "wall"),
      true,
      "case6 retry pass emits Outcome(Wall)",
    );
    assertEq(
      h.sent.some((m) => m.kind === "settled"),
      true,
      "case6 settles after Outcome(Wall)",
    );
  }

  // 7. R7 B4 Case A2: unsent SET_CONTROL(true) — ANSWER("paused") arrives BEFORE
  //    setControl(false) ("unchanged"). Must NOT settle prematurely or spin; when
  //    setControl(false) arrives, must trigger retry pass -> Outcome(Wall) -> settled.
  {
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case7 start");
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const wall1 = h.sent.find((m) => m.kind === "wall");
    if (!wall1) throw new Error(`case7 missing first wall: ${JSON.stringify(h.sent)}`);
    h.api.answer(wall1.id, "paused");
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "settled"),
      false,
      "case7 must not settle while awaiting control transition after paused",
    );
    assertEq(h.initConfigs.length, 1, "case7 must not spin-restart pass before control transition");
    assertEq(h.api.setControl(false, 2), "unchanged", "case7 delayed setControl(false)");
    assertEq(h.initConfigs.length, 2, "case7 setControl(false) triggers retry pass");
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const walls = h.sent.filter((m) => m.kind === "wall");
    assertEq(walls.length, 2, "case7 retry pass re-asks wall");
    h.api.answer(walls[1].id, "block");
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome" && m.action === "wall"),
      true,
      "case7 retry pass emits Outcome(Wall)",
    );
    assertEq(h.sent.some((m) => m.kind === "settled"), true, "case7 settles after Outcome(Wall)");
  }

  // 8. R7 B4 Case A3: ANSWER("paused") arrives BEFORE setControl(true) — must settle once
  //    setControl(true) arrives (so navigation does not stall while person holds control),
  //    then re-run pass when setControl(false) releases.
  {
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case8 start");
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const wall1 = h.sent.find((m) => m.kind === "wall");
    h.api.answer(wall1.id, "paused");
    await h.flush();
    assertEq(h.sent.some((m) => m.kind === "settled"), false, "case8 pending before setControl(true)");
    assertEq(h.api.setControl(true, 2), "paused", "case8 setControl(true)");
    assertEq(h.sent.some((m) => m.kind === "settled"), true, "case8 settles upon setControl(true)");
    assertEq(h.api.setControl(false, 3), "resumed", "case8 setControl(false)");
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const walls = h.sent.filter((m) => m.kind === "wall");
    assertEq(walls.length, 2, "case8 re-asks wall after release");
    h.api.answer(walls[1].id, "block");
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome" && m.action === "wall"),
      true,
      "case8 emits Outcome(Wall) after release",
    );
  }

  // 9. R7 B4 Case B: setControl(true) then setControl(false) while acting === true BEFORE
  //    ANSWER("paused") arrives -> must queue pending pass and emit Outcome(Wall) instead of
  //    settling silently.
  {
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case9 start");
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const wall1 = h.sent.find((m) => m.kind === "wall");
    assertEq(h.api.setControl(true, 2), "paused", "case9 setControl(true)");
    assertEq(h.api.setControl(false, 3), "resumed", "case9 setControl(false) while acting");
    assertEq(h.initConfigs.length, 1, "case9 defers pass until acting clears");
    h.api.answer(wall1.id, "paused");
    await h.flush();
    assertEq(h.sent.some((m) => m.kind === "settled"), false, "case9 no premature settled");
    assertEq(h.initConfigs.length, 2, "case9 starts deferred pass once paused answer unwinds");
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const walls = h.sent.filter((m) => m.kind === "wall");
    assertEq(walls.length, 2, "case9 retry pass re-asks wall");
    h.api.answer(walls[1].id, "block");
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome" && m.action === "wall"),
      true,
      "case9 emits Outcome(Wall)",
    );
    assertEq(h.sent.some((m) => m.kind === "settled"), true, "case9 settles after Outcome(Wall)");
  }

  // 10. R7 N1: blocked non-empty Sheet returning ANSWER(false) must NOT report false
  //     Outcome(Hidden), must clear answered and revert hiding.synced so releasing control
  //     re-sends the exact same hiding CSS and reports Outcome(Hidden) only once applied.
  {
    const h = makeHarness({ readable: true });
    assertEq(h.api.start("__bind", true, false, 1), "started", "case10 start");
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const sheet1 = h.sent.find((m) => m.kind === "sheet");
    if (!sheet1) throw new Error(`case10 missing first sheet: ${JSON.stringify(h.sent)}`);
    assertEq(sheet1.text, "#cmp-wall { display: none !important; }", "case10 first sheet text");
    assertEq(h.api.setControl(true, 2), "paused", "case10 setControl(true)");
    h.api.answer(sheet1.id, false);
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome" && m.action === "hidden"),
      false,
      "case10 blocked Sheet must never emit false Outcome(Hidden)",
    );
    assertEq(h.api.setControl(false, 3), "resumed", "case10 setControl(false)");
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const sheets = h.sent.filter((m) => m.kind === "sheet");
    assertEq(sheets.length, 2, "case10 retry pass re-sends identical CSS after blocked Sheet");
    assertEq(sheets[1].text, sheet1.text, "case10 retry sheet carries identical CSS");
    h.api.answer(sheets[1].id, true);
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome" && m.action === "hidden"),
      true,
      "case10 emits Outcome(Hidden) once Sheet is actually applied",
    );
  }

  // 11. R8 B1: out-of-order Sheet answers (req2 false before req1 true, and setControl(true)
  //     while req1 is still in flight) must NEVER skip unprehide's clearing Sheet(""), and
  //     an older req1(true) resolving after a newer req3("") must never clobber hiding.applied.
  {
    // 11a: req2(false) resolves first, req1(true) resolves second, then setControl(true) arrives.
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case11a start");
    h.domActions().prehide("#cmp");
    h.domActions().hide("#other", "display");
    const sheetsBefore = h.sent.filter((m) => m.kind === "sheet");
    assertEq(sheetsBefore.length, 2, "case11a two in-flight sheets");
    h.api.answer(sheetsBefore[1].id, false);
    h.api.answer(sheetsBefore[0].id, true);
    await h.flush();
    assertEq(h.api.setControl(true, 2), "paused", "case11a setControl(true)");
    const sheetsAfter = h.sent.filter((m) => m.kind === "sheet");
    assertEq(sheetsAfter.length, 3, "case11a unprehide must send clearing Sheet");
    assertEq(sheetsAfter[2].text, "", "case11a clearing Sheet text must be empty");

    // 11b: req2(false) resolves first, setControl(true) arrives WHILE req1 is still in flight,
    //      req3("") resolves true BEFORE req1(true) resolves -> applied must NOT revert to prehide.
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case11b start");
    h2.domActions().prehide("#cmp");
    h2.domActions().hide("#other", "display");
    const s2 = h2.sent.filter((m) => m.kind === "sheet");
    h2.api.answer(s2[1].id, false);
    await h2.flush();
    assertEq(h2.api.setControl(true, 2), "paused", "case11b setControl(true) mid-flight");
    const s2After = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(s2After.length, 3, "case11b must send clearing Sheet while req1 still in flight");
    assertEq(s2After[2].text, "", "case11b clearing Sheet text");
    h2.api.answer(s2After[2].id, true);
    h2.api.answer(s2[0].id, true);
    await h2.flush();
    assertEq(h2.api.setControl(false, 3), "resumed", "case11b release");
    h2.domActions().prehide("#cmp");
    const s2Final = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(s2Final.length, 4, "case11b must re-send prehide (applied not clobbered by stale req1)");

    // 11c: after a blocked hide resolves false, unprehide when synced === "" && pendingSheets === 0
    //      returns a Promise resolving to true (not stale Promise<false> from rolled-back sync).
    const h3 = makeHarness();
    assertEq(h3.api.start("__bind", true, false, 1), "started", "case11c start");
    h3.domActions().hide("#other", "display");
    const s3 = h3.sent.filter((m) => m.kind === "sheet");
    h3.api.answer(s3[0].id, false);
    await h3.flush();
    // Clicking a connected button after a failed hide calls unprehide/sync only if prehide set;
    // directly exercise undoPrehide() and ensure hiding recovers cleanly on retry.
    h3.domActions().undoPrehide();
    const retryOk = h3.domActions().hide("#other", "display");
    assertEq(retryOk, true, "case11c hide returns true synchronously");
    const s3After = h3.sent.filter((m) => m.kind === "sheet");
    assertEq(s3After.length, 2, "case11c retries identical hide after rollback");
  }

  // 12. R8 B2: approved consent.domains wall — Message::Click replies "paused" BEFORE
  //     SET_CONTROL(true) arrives. Must NOT emit false Outcome(Wall) or premature settled,
  //     and must remove prompt from answered so release retries and accepts.
  {
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case12 start");
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const wall1 = h.sent.find((m) => m.kind === "wall");
    h.api.answer(wall1.id, "accept");
    await h.flush();
    const click1 = h.sent.find((m) => m.kind === "click");
    if (!click1) throw new Error(`case12 missing click1: ${JSON.stringify(h.sent)}`);
    h.api.answer(click1.id, "paused");
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome"),
      false,
      "case12 paused click must not emit false Outcome(Wall)",
    );
    assertEq(
      h.sent.some((m) => m.kind === "settled"),
      false,
      "case12 paused click before setControl(true) must not settle prematurely",
    );
    assertEq(h.api.setControl(true, 2), "paused", "case12 setControl(true)");
    assertEq(
      h.sent.some((m) => m.kind === "settled"),
      true,
      "case12 settles once setControl(true) arrives",
    );
    assertEq(h.api.setControl(false, 3), "resumed", "case12 setControl(false)");
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const walls = h.sent.filter((m) => m.kind === "wall");
    assertEq(walls.length, 2, "case12 retries wall after release (not stranded in answered)");
    h.api.answer(walls[1].id, "accept");
    await h.flush();
    const clicks = h.sent.filter((m) => m.kind === "click");
    assertEq(clicks.length, 2, "case12 retries accept click");
    h.firstPrompt.dialog.isConnected = false;
    h.api.answer(clicks[1].id, true);
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome" && m.action === "accepted"),
      true,
      "case12 emits Outcome(Accepted) after release",
    );
  }

  // 13. R8 B2: heuristic reject click on <input> inside <label> replies "paused" BEFORE
  //     SET_CONTROL(true) arrives -> must NOT retry <label>, must NOT emit Outcome(Failed)/Left
  //     or premature settled, and fast-release setControl(false) ("unchanged") retries and refuses.
  {
    const h = makeHarness({ withReject: true, inputRejectInLabel: true });
    assertEq(h.api.start("__bind", true, false, 1), "started", "case13 start");
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const click1 = h.sent.find((m) => m.kind === "click");
    if (!click1) throw new Error(`case13 missing click1: ${JSON.stringify(h.sent)}`);
    h.api.answer(click1.id, "paused");
    await h.flush();
    assertEq(
      h.sent.filter((m) => m.kind === "click").length,
      1,
      "case13 paused click must not retry <label>",
    );
    assertEq(
      h.sent.some((m) => m.kind === "outcome"),
      false,
      "case13 paused reject must not emit Outcome(Failed) or Outcome(Left)",
    );
    assertEq(
      h.sent.some((m) => m.kind === "settled"),
      false,
      "case13 must not settle before control transition",
    );
    assertEq(h.api.setControl(false, 2), "unchanged", "case13 fast-release setControl(false)");
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const clicks = h.sent.filter((m) => m.kind === "click");
    assertEq(clicks.length, 2, "case13 retries reject click after release");
    h.firstPrompt.dialog.isConnected = false;
    h.api.answer(clicks[1].id, true);
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome" && m.action === "refused"),
      true,
      "case13 emits Outcome(Refused) after release",
    );
  }

  // 14. R8 B2: vendor optOutResult(false) while controlHeld === true, or after clickElement/eval
  //     received "paused" before SET_CONTROL(true), must NEVER emit Outcome(Failed) or fallBack.
  {
    // 14a: controlHeld === true when optOutResult(false) arrives.
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case14a start");
    h.emit({ type: "popupFound", cmp: "vendor-a" });
    assertEq(h.api.setControl(true, 2), "paused", "case14a setControl(true)");
    h.emit({ type: "optOutResult", cmp: "vendor-a", result: false });
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome"),
      false,
      "case14a optOutResult(false) during control must not emit Outcome(Failed)",
    );
    assertEq(h.sent.some((m) => m.kind === "settled"), true, "case14a settles under control");
    assertEq(h.sent.some((m) => m.kind === "wall"), false, "case14a does not fallBack to heuristics");
    assertEq(h.api.setControl(false, 3), "resumed", "case14a release starts retry pass");
    assertEq(h.initConfigs.length, 2, "case14a retry pass started");

    // 14b: GuardActions.clickElement + main-world eval receive "paused" BEFORE setControl(true).
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case14b start");
    h2.emit({ type: "popupFound", cmp: "vendor-b" });
    const clickPromise = h2.domActions().clickElement(h2.firstPrompt.acceptBtn);
    await h2.flush();
    const click1 = h2.sent.find((m) => m.kind === "click");
    h2.api.answer(click1.id, "paused");
    const clickReturn = await clickPromise;
    assertEq(clickReturn, false, "case14b clickElement must return boolean false on paused");
    h2.emit({ type: "eval", id: 77, snippetId: "EVAL_MAIN_1", code: "(() => true)()" });
    await h2.flush();
    const eval1 = h2.sent.find((m) => m.kind === "eval");
    h2.api.answer(eval1.id, "paused");
    await h2.flush();
    assertEq(h2.evalResps[0].result, false, "case14b evalResp must pass boolean false on paused");
    h2.emit({ type: "optOutResult", cmp: "vendor-b", result: false });
    await h2.flush();
    assertEq(
      h2.sent.some((m) => m.kind === "outcome"),
      false,
      "case14b optOutResult(false) after paused click/eval must not emit Outcome(Failed)",
    );
    assertEq(
      h2.sent.some((m) => m.kind === "settled"),
      false,
      "case14b waits for control transition before settling",
    );
    assertEq(h2.api.setControl(true, 2), "paused", "case14b setControl(true)");
    assertEq(h2.sent.some((m) => m.kind === "settled"), true, "case14b settles on setControl(true)");
    assertEq(h2.api.setControl(false, 3), "resumed", "case14b release retries pass");
    assertEq(h2.initConfigs.length, 2, "case14b retry pass started");

    // 14c: main-world eval returns "paused" during detectCmp before popupFound -> nothingDetected
    //      must wait for control transition rather than running heuristics or settling prematurely.
    const h3 = makeHarness();
    assertEq(h3.api.start("__bind", true, false, 1), "started", "case14c start");
    h3.emit({ type: "eval", id: 88, snippetId: "EVAL_MAIN_1", code: "(() => true)()" });
    await h3.flush();
    const evalDetect = h3.sent.find((m) => m.kind === "eval");
    h3.api.answer(evalDetect.id, "paused");
    await h3.flush();
    h3.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h3.flush();
    assertEq(h3.sent.some((m) => m.kind === "wall"), false, "case14c skips heuristic fallback");
    assertEq(h3.sent.some((m) => m.kind === "settled"), false, "case14c waits for control transition");
    assertEq(h3.api.setControl(false, 2), "unchanged", "case14c fast-release triggers retry pass");
    assertEq(h3.initConfigs.length, 2, "case14c retry pass started");
  }

  // 15. R8 B3: vendor autoconsentDone after blocked Sheet (isCosmetic: true) or paused
  //     HTMLElement.prototype.click (isCosmetic: false) must NOT emit false Outcome(Hidden)/Refused
  //     and must preserve resumePassPending / pausedPendingControl.
  {
    // 15a: cosmetic hide blocked + release while acting -> retry pass starts, zero Outcome(Hidden).
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case15a start");
    h.emit({ type: "popupFound", cmp: "cosmetic-cmp" });
    h.domActions().hide("#cmp-wall", "display");
    h.emit({ type: "autoconsentDone", cmp: "cosmetic-cmp", isCosmetic: true });
    const sheet1 = h.sent.find((m) => m.kind === "sheet");
    assertEq(h.api.setControl(true, 2), "paused", "case15a setControl(true)");
    assertEq(h.api.setControl(false, 3), "resumed", "case15a setControl(false) while acting");
    h.api.answer(sheet1.id, false);
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome" && m.action === "hidden"),
      false,
      "case15a blocked cosmetic Sheet must never emit false Outcome(Hidden)",
    );
    assertEq(
      h.sent.some((m) => m.kind === "settled"),
      false,
      "case15a must not settle prematurely when retry pass is queued",
    );
    assertEq(h.initConfigs.length, 2, "case15a starts queued retry pass");

    // 15b: non-cosmetic fire-and-forget HTMLElement.prototype.click paused before setControl.
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case15b start");
    h2.emit({ type: "popupFound", cmp: "coded-cmp" });
    h2.firstPrompt.acceptBtn.click();
    h2.emit({ type: "autoconsentDone", cmp: "coded-cmp", isCosmetic: false });
    await h2.flush();
    const click1 = h2.sent.find((m) => m.kind === "click");
    h2.api.answer(click1.id, "paused");
    await h2.flush();
    assertEq(
      h2.sent.some((m) => m.kind === "outcome" && m.action === "refused"),
      false,
      "case15b paused coded click must never emit false Outcome(Refused)",
    );
    assertEq(
      h2.sent.some((m) => m.kind === "settled"),
      false,
      "case15b waits for control transition before settling",
    );
    assertEq(h2.api.setControl(false, 2), "unchanged", "case15b fast-release triggers retry pass");
    assertEq(h2.initConfigs.length, 2, "case15b retry pass started");
  }

  // 16. R8 N2: blocked prehide rolls back hiding.prehide so a later hide() does not leak
  //     stale opacity CSS, and restart()/recheck() do not churn pass() while pausedPendingControl.
  {
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case16a start");
    h.domActions().prehide("#cmp");
    const sheet1 = h.sent.find((m) => m.kind === "sheet");
    h.api.answer(sheet1.id, false);
    await h.flush();
    assertEq(h.api.setControl(false, 2), "unchanged", "case16a fast release without setControl(true)");
    h.domActions().hide("#other", "display");
    const sheets = h.sent.filter((m) => m.kind === "sheet");
    assertEq(sheets.length, 2, "case16a later hide sends sheet");
    assertEq(
      sheets[1].text.includes("opacity: 0"),
      false,
      "case16a blocked prehide must not leak into subsequent hide sheet",
    );

    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case16b start");
    h2.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h2.flush();
    const wall1 = h2.sent.find((m) => m.kind === "wall");
    h2.api.answer(wall1.id, "paused");
    await h2.flush();
    h2.setNow(2000);
    h2.api.restart();
    h2.triggerMutation();
    await h2.flush();
    assertEq(
      h2.initConfigs.length,
      1,
      "case16b restart/recheck must not churn pass while pausedPendingControl",
    );
    assertEq(h2.api.setControl(false, 2), "unchanged", "case16b release resumes pass");
    assertEq(h2.initConfigs.length, 2, "case16b pass starts once control resolves");
  }

  // 17. R9 B1: unprehide() must never eagerly wipe hiding.appliedPrehide before sync() succeeds,
  //     and sync() must track appliedPrehide / pendingPrehide so standard prehide -> hide ->
  //     undoPrehide (b-cookie / cookieyes) and concurrent/in-flight prehides always clear
  //     opacity: 0; pointer-events: none on setControl(true) and before clickNow().
  {
    // 17a: In-order doOptOut() flow (prehide true -> hide -> undoPrehide -> both blocked -> setControl(true)).
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case17a start");
    h.domActions().prehide("#cmp");
    const s1 = h.sent.filter((m) => m.kind === "sheet");
    assertEq(s1.length, 1, "case17a prehide sheet sent");
    h.api.answer(s1[0].id, true);
    await h.flush();
    h.domActions().hide("#cmp", "display");
    h.domActions().undoPrehide();
    const sBefore = h.sent.filter((m) => m.kind === "sheet");
    assertEq(sBefore.length, 3, "case17a hide + undoPrehide sheets sent");
    h.api.answer(sBefore[1].id, false);
    h.api.answer(sBefore[2].id, false);
    await h.flush();
    assertEq(h.api.setControl(true, 2), "paused", "case17a setControl(true)");
    const sAfter = h.sent.filter((m) => m.kind === "sheet");
    assertEq(sAfter.length, 4, "case17a setControl(true) must send clearing Sheet");
    assertEq(sAfter[3].text, "", "case17a clearing Sheet must be empty");

    // 17b: setControl(true) arrives BEFORE blocked hide/undoPrehide sheets answer.
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case17b start");
    h2.domActions().prehide("#cmp");
    const s2Init = h2.sent.filter((m) => m.kind === "sheet");
    h2.api.answer(s2Init[0].id, true);
    await h2.flush();
    h2.domActions().hide("#cmp", "display");
    h2.domActions().undoPrehide();
    const s2Before = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(s2Before.length, 3, "case17b three sheets before setControl");
    assertEq(h2.api.setControl(true, 2), "paused", "case17b setControl(true) mid-flight");
    const s2After = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(s2After.length, 4, "case17b sends clearing Sheet immediately mid-flight");
    assertEq(s2After[3].text, "", "case17b clearing Sheet text is empty");
    h2.api.answer(s2After[3].id, true);
    h2.api.answer(s2Before[1].id, false);
    h2.api.answer(s2Before[2].id, false);
    await h2.flush();
    // Stale prehide already cleared: releasing & re-taking control must not resend extra sheet.
    assertEq(h2.api.setControl(false, 3), "resumed", "case17b release");
    assertEq(h2.api.setControl(true, 4), "paused", "case17b re-takeover");
    assertEq(h2.sent.filter((m) => m.kind === "sheet").length, 4, "case17b no redundant clear");

    // 17c: Concurrent prehide race (req2 false before req1 true) clears on setControl(true)
    //      and clears before clickNow() on fast-release without setControl(true).
    const h3 = makeHarness();
    assertEq(h3.api.start("__bind", true, false, 1), "started", "case17c start");
    h3.domActions().prehide("#cmp1");
    h3.domActions().prehide("#cmp2");
    const s3 = h3.sent.filter((m) => m.kind === "sheet");
    assertEq(s3.length, 2, "case17c two concurrent prehide sheets");
    h3.api.answer(s3[1].id, false);
    h3.api.answer(s3[0].id, true);
    await h3.flush();
    assertEq(h3.api.setControl(true, 2), "paused", "case17c setControl(true)");
    const s3After = h3.sent.filter((m) => m.kind === "sheet");
    assertEq(s3After.length, 3, "case17c setControl(true) clears applied prehide #1");
    assertEq(s3After[2].text, "", "case17c clearing Sheet is empty");

    const h3Click = makeHarness();
    assertEq(h3Click.api.start("__bind", true, false, 1), "started", "case17c-click start");
    h3Click.domActions().prehide("#cmp1");
    h3Click.domActions().prehide("#cmp2");
    const s3c = h3Click.sent.filter((m) => m.kind === "sheet");
    h3Click.api.answer(s3c[1].id, false);
    h3Click.api.answer(s3c[0].id, true);
    await h3Click.flush();
    const clickPromise = h3Click.domActions().clickElement(h3Click.firstPrompt.acceptBtn);
    await h3Click.flush();
    const s3cAfter = h3Click.sent.filter((m) => m.kind === "sheet");
    assertEq(s3cAfter.length, 3, "case17c-click clickNow clears applied prehide before clicking");
    assertEq(s3cAfter[2].text, "", "case17c-click clearing Sheet is empty");
    assertEq(
      h3Click.sent.some((m) => m.kind === "click"),
      false,
      "case17c-click waits for unprehide clear before sending click",
    );
    h3Click.api.answer(s3cAfter[2].id, true);
    await h3Click.flush();
    const clickSent = h3Click.sent.find((m) => m.kind === "click");
    if (!clickSent) throw new Error("case17c-click missing click after unprehide");
    h3Click.api.answer(clickSent.id, true);
    assertEq(await clickPromise, true, "case17c-click completes click after clear");

    // 17d: In-flight prehide + hide + undoPrehide where req2/req3 fail while req1 is still in flight.
    const h4 = makeHarness();
    assertEq(h4.api.start("__bind", true, false, 1), "started", "case17d start");
    h4.domActions().prehide("#cmp1");
    h4.domActions().hide("#cmp", "display");
    h4.domActions().undoPrehide();
    const s4 = h4.sent.filter((m) => m.kind === "sheet");
    assertEq(s4.length, 3, "case17d three sheets sent");
    h4.api.answer(s4[1].id, false);
    h4.api.answer(s4[2].id, false);
    await h4.flush();
    assertEq(h4.api.setControl(true, 2), "paused", "case17d setControl(true) while req1 in flight");
    const s4After = h4.sent.filter((m) => m.kind === "sheet");
    assertEq(s4After.length, 4, "case17d pendingPrehide triggers clearing Sheet");
    assertEq(s4After[3].text, "", "case17d clearing Sheet text is empty");
  }

  // 18. R9 B2: autoconsentDone must suppress false Outcome(Refused)/Hidden and preserve
  //     resumePassPending/pausedPendingControl on ANY control pause flag (sheetBlocked,
  //     clickPaused, pausedByControl) regardless of message.isCosmetic.
  {
    // 18a: Non-cosmetic rule (cookieyes pattern: isCosmetic: false) taking hide + undoPrehide
    //      branch when control blocks sheets before setControl(true).
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case18a start");
    h.domActions().prehide("#cmp");
    const s0 = h.sent.filter((m) => m.kind === "sheet");
    h.api.answer(s0[0].id, true);
    await h.flush();
    h.emit({ type: "popupFound", cmp: "cookieyes" });
    h.domActions().hide("#cmp-wall", "display");
    h.domActions().undoPrehide();
    h.emit({ type: "autoconsentDone", cmp: "cookieyes", isCosmetic: false });
    const sheets = h.sent.filter((m) => m.kind === "sheet");
    assertEq(sheets.length, 3, "case18a prehide + hide + undoPrehide sheets");
    h.api.answer(sheets[1].id, false);
    h.api.answer(sheets[2].id, false);
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome"),
      false,
      "case18a non-cosmetic blocked hide must never emit false Outcome(Refused)",
    );
    assertEq(
      h.sent.some((m) => m.kind === "settled"),
      false,
      "case18a must wait for control transition before settling",
    );
    assertEq(h.api.setControl(true, 2), "paused", "case18a setControl(true)");
    const sheetsAfter = h.sent.filter((m) => m.kind === "sheet");
    assertEq(sheetsAfter.length, 4, "case18a setControl(true) clears stranded prehide");
    assertEq(sheetsAfter[3].text, "", "case18a clearing Sheet is empty");
    assertEq(h.sent.some((m) => m.kind === "settled"), true, "case18a settles on setControl(true)");
    assertEq(h.api.setControl(false, 3), "resumed", "case18a release starts retry pass");
    assertEq(h.initConfigs.length, 2, "case18a retry pass started");

    // 18a-resume: Non-cosmetic blocked hide where control is taken & released while acting.
    const hRes = makeHarness();
    assertEq(hRes.api.start("__bind", true, false, 1), "started", "case18a-res start");
    hRes.emit({ type: "popupFound", cmp: "cookieyes" });
    hRes.domActions().hide("#cmp-wall", "display");
    hRes.emit({ type: "autoconsentDone", cmp: "cookieyes", isCosmetic: false });
    const sRes = hRes.sent.find((m) => m.kind === "sheet");
    assertEq(hRes.api.setControl(true, 2), "paused", "case18a-res setControl(true)");
    assertEq(hRes.api.setControl(false, 3), "resumed", "case18a-res release while acting");
    hRes.api.answer(sRes.id, false);
    await hRes.flush();
    assertEq(hRes.sent.some((m) => m.kind === "outcome"), false, "case18a-res no false Refused");
    assertEq(hRes.sent.some((m) => m.kind === "settled"), false, "case18a-res no premature settled");
    assertEq(hRes.initConfigs.length, 2, "case18a-res preserves resumePassPending and retries");

    // 18b: Paused main-world eval followed by autoconsentDone (isCosmetic: false).
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case18b start");
    h2.emit({ type: "popupFound", cmp: "eval-cmp" });
    h2.emit({ type: "eval", id: 91, snippetId: "EVAL_MAIN_1", code: "(() => true)()" });
    await h2.flush();
    const evalMsg = h2.sent.find((m) => m.kind === "eval");
    h2.api.answer(evalMsg.id, "paused");
    await h2.flush();
    h2.emit({ type: "autoconsentDone", cmp: "eval-cmp", isCosmetic: false });
    await h2.flush();
    assertEq(
      h2.sent.some((m) => m.kind === "outcome"),
      false,
      "case18b paused eval + autoconsentDone must never emit false Outcome(Refused)",
    );
    assertEq(
      h2.sent.some((m) => m.kind === "settled"),
      false,
      "case18b waits for control transition",
    );
    assertEq(h2.api.setControl(false, 2), "unchanged", "case18b fast-release retries pass");
    assertEq(h2.initConfigs.length, 2, "case18b retry pass started");

    // 18c: Cosmetic rule (isCosmetic: true) with paused click followed by autoconsentDone.
    const h3 = makeHarness();
    assertEq(h3.api.start("__bind", true, false, 1), "started", "case18c start");
    h3.emit({ type: "popupFound", cmp: "cosmetic-click" });
    const clickP = h3.domActions().clickElement(h3.firstPrompt.acceptBtn);
    await h3.flush();
    const clickMsg = h3.sent.find((m) => m.kind === "click");
    h3.api.answer(clickMsg.id, "paused");
    await clickP;
    h3.emit({ type: "autoconsentDone", cmp: "cosmetic-click", isCosmetic: true });
    await h3.flush();
    assertEq(
      h3.sent.some((m) => m.kind === "outcome"),
      false,
      "case18c cosmetic paused click + autoconsentDone must never emit false Outcome(Hidden)",
    );
    assertEq(
      h3.sent.some((m) => m.kind === "settled"),
      false,
      "case18c waits for control transition",
    );
    assertEq(h3.api.setControl(false, 2), "unchanged", "case18c fast-release retries pass");
    assertEq(h3.initConfigs.length, 2, "case18c retry pass started");
  }

  // 19. R9 N1: GuardActions.click(selector, true) must re-check this.live() across iterations
  //     so a superseded pass never clicks subsequent elements after its first click resolves.
  {
    const h = makeHarness({ withReject: true });
    assertEq(h.api.start("__bind", true, false, 1), "started", "case19 start");
    const staleDom = h.domActions();
    const clickAll = staleDom.click(".multi", true);
    await h.flush();
    const clicksBefore = h.sent.filter((m) => m.kind === "click");
    assertEq(clicksBefore.length, 1, "case19 first element click in flight");
    // Supersede pass 1 by restarting via a control release cycle while click 1 is in flight.
    assertEq(h.api.setControl(true, 2), "paused", "case19 setControl(true)");
    assertEq(h.api.setControl(false, 3), "resumed", "case19 setControl(false) starts pass 2");
    assertEq(h.initConfigs.length, 2, "case19 pass 2 superseded pass 1");
    h.api.answer(clicksBefore[0].id, true);
    const result = await clickAll;
    await h.flush();
    assertEq(result, false, "case19 stale multi-click stops once superseded");
    assertEq(
      h.sent.filter((m) => m.kind === "click").length,
      1,
      "case19 second element must never be clicked by superseded pass",
    );
  }
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
"##;

/// Regression for R5 B1 + force-takeover: `runner.js` must reject stale
/// `start`/`setControl` commands by monotonic `controlSeq`, advance
/// `controlSeq` BEFORE the `next === controlHeld` `"unchanged"` short-circuit,
/// omit `control_seq` for legacy unsequenced calls, and clear hiding rules on
/// `setControl(true)` unprehide so the clear sheet text is always `""`.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test executes runner.js directly under Node"
)]
fn runner_control_seq_blocks_stale_start_and_advances_seq_before_unchanged_short_circuit() {
    let runner_src = include_str!("../../consent/runner.js");
    let mut child = std::process::Command::new("node")
        .args(["-e", CONTROL_SEQ_HARNESS])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("node spawns for runner.js control_seq test");
    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(runner_src.as_bytes())
        .expect("write runner.js to node stdin");
    let output = child.wait_with_output().expect("node finishes");
    assert!(
        output.status.success(),
        "runner.js control_seq test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
