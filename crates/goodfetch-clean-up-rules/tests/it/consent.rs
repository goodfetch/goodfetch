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
    elementVisible() { return false; }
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
  const domMutations = [];

  class Node {}
  class Element extends Node {
    constructor() {
      super();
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
      const nodes = _root === document.body ? prompts.map((p) => p.dialog) : (_root?.children ?? []);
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
    elementExists(sel) { return sel !== "#missing"; }
    elementVisible(sel, check = "all") {
      const elems = this.elementSelector(sel);
      const visible = elems.map((e) => Boolean(e.isConnected && e.checkVisibility()));
      if (check === "none") return visible.every((v) => !v);
      if (visible.length === 0) return false;
      if (check === "any") return visible.some(Boolean);
      return visible.every(Boolean);
    }
    setStyle(sel, css) {
      domMutations.push(["setStyle", sel, css]);
      return true;
    }
    addStyle(sel, css) {
      domMutations.push(["addStyle", sel, css]);
      return true;
    }
    removeClass(sel, cls) {
      domMutations.push(["removeClass", sel, cls]);
      return true;
    }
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
    getComputedStyle: (el) => ({ position: el?._position ?? "fixed" }),
    document,
    setTimeout: (fn, ms) => (ms === 3000 ? 1 : global.setTimeout(fn, 0)),
    clearTimeout: () => {},
  };
  sandbox.window = sandbox;
  sandbox.top = top ? sandbox : {};
  sandbox.__bind = (raw) => sent.push(JSON.parse(raw));

  let isolatedEvalCount = 0;
  vm.createContext(sandbox);
  vm.runInContext(`${runnerSrc}\nrunner`, sandbox)({
    autoconsent: {
      default: FakeAutoConsent,
      evalSnippets: {
        EVAL_ISO_MUT: () => {
          isolatedEvalCount += 1;
          return true;
        },
      },
    },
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
    worlds: { EVAL_MAIN_1: "main", EVAL_ISO_MUT: "isolated" },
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
  const createHeldStyle = (id = "autoconsent-css-rules") => {
    const el = Object.assign(new HTMLElement(), { id, localName: "style" });
    document.documentElement.appendChild(el);
    return el;
  };
  return {
    api,
    sent,
    initConfigs,
    evalResps,
    listeners,
    firstPrompt,
    domMutations,
    isolatedEvalCount: () => isolatedEvalCount,
    setNow: (v) => { now = v; },
    triggerMutation,
    emit: (msg) => savedCallback(msg),
    domActions: () => lastDomActions,
    createHeldStyle,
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

let finished = false;
process.on("beforeExit", (code) => {
  if (!finished) {
    console.error(`CONTROL_SEQ_HARNESS exited prematurely before completing (code=${code})`);
    process.exit(1);
  }
});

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

    // 11c: after a blocked hide resolves false (marking Pass 1 sheetBlocked), Pass 1 blocks
    //      follow-up hide() (R12 D2), while undoPrehide() when synced === "" && pendingSheets === 0
    //      returns a Promise resolving to true and Pass 2 retries identical CSS after rollback.
    const h3 = makeHarness();
    assertEq(h3.api.start("__bind", true, false, 1), "started", "case11c start");
    h3.domActions().hide("#other", "display");
    const s3 = h3.sent.filter((m) => m.kind === "sheet");
    h3.api.answer(s3[0].id, false);
    await h3.flush();
    h3.domActions().undoPrehide();
    assertEq(
      h3.domActions().hide("#other", "display"),
      false,
      "case11c paused Pass 1 blocks follow-up hide after sheetBlocked",
    );
    assertEq(h3.api.setControl(false, 2), "unchanged", "case11c release starts Pass 2");
    const retryOk = h3.domActions().hide("#other", "display");
    assertEq(retryOk, true, "case11c Pass 2 hide returns true synchronously");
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

    // 14b: GuardActions.clickElement receiving "paused" BEFORE setControl(true) short-circuits
    //      follow-up main-world eval via B1 (isPassPaused), and direct main-world eval receiving
    //      "paused" BEFORE setControl(true) likewise suppresses Outcome(Failed) and waits.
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
    assertEq(
      h2.sent.some((m) => m.kind === "eval"),
      false,
      "case14b paused pass short-circuits follow-up main-world eval without messaging engine",
    );
    assertEq(h2.evalResps[0].result, false, "case14b evalResp must pass boolean false on paused");
    h2.emit({ type: "optOutResult", cmp: "vendor-b", result: false });
    await h2.flush();
    assertEq(
      h2.sent.some((m) => m.kind === "outcome"),
      false,
      "case14b optOutResult(false) after paused click must not emit Outcome(Failed)",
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

    const h2e = makeHarness();
    assertEq(h2e.api.start("__bind", true, false, 1), "started", "case14b-eval start");
    h2e.emit({ type: "popupFound", cmp: "vendor-be" });
    h2e.emit({ type: "eval", id: 78, snippetId: "EVAL_MAIN_1", code: "(() => true)()" });
    await h2e.flush();
    const eval1 = h2e.sent.find((m) => m.kind === "eval");
    if (!eval1) throw new Error(`case14b-eval missing eval1: ${JSON.stringify(h2e.sent)}`);
    h2e.api.answer(eval1.id, "paused");
    await h2e.flush();
    assertEq(h2e.evalResps[0].result, false, "case14b-eval evalResp must pass boolean false on paused");
    h2e.emit({ type: "optOutResult", cmp: "vendor-be", result: false });
    await h2e.flush();
    assertEq(
      h2e.sent.some((m) => m.kind === "outcome"),
      false,
      "case14b-eval optOutResult(false) after paused eval must not emit Outcome(Failed)",
    );
    assertEq(
      h2e.sent.some((m) => m.kind === "settled"),
      false,
      "case14b-eval waits for control transition before settling",
    );
    assertEq(h2e.api.setControl(true, 2), "paused", "case14b-eval setControl(true)");
    assertEq(h2e.sent.some((m) => m.kind === "settled"), true, "case14b-eval settles on setControl(true)");
    assertEq(h2e.api.setControl(false, 3), "resumed", "case14b-eval release retries pass");
    assertEq(h2e.initConfigs.length, 2, "case14b-eval retry pass started");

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

  // 20. R9 invariant B1: setControl(true) wiping rules after hide(true) must suppress
  //     autoconsentDone outcomes, and blocked undoPrehide() must suppress outcome & clear
  //     stranded appliedPrehide on fast-release Pass 2.
  {
    // 20a: prehide(true) -> popupFound -> hide(true) -> setControl(true) wipes rules -> autoconsentDone.
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case20a start");
    h.domActions().prehide("#cmp");
    const s1 = h.sent.filter((m) => m.kind === "sheet");
    assertEq(s1.length, 1, "case20a prehide sheet sent");
    h.api.answer(s1[0].id, true);
    await h.flush();
    h.emit({ type: "popupFound", cmp: "wipe-cmp" });
    h.domActions().hide("#cmp-wall", "display");
    const s2 = h.sent.filter((m) => m.kind === "sheet");
    assertEq(s2.length, 2, "case20a hide sheet sent");
    h.api.answer(s2[1].id, true);
    await h.flush();
    assertEq(h.api.setControl(true, 2), "paused", "case20a setControl(true) wipes rules");
    const s3 = h.sent.filter((m) => m.kind === "sheet");
    assertEq(s3.length, 3, "case20a clearing sheet sent");
    assertEq(s3[2].text, "", "case20a clearing sheet is empty");
    h.emit({ type: "autoconsentDone", cmp: "wipe-cmp", isCosmetic: true });
    h.api.answer(s3[2].id, true);
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome"),
      false,
      "case20a autoconsentDone after rule wipe must emit 0 outcomes",
    );
    assertEq(h.sent.some((m) => m.kind === "settled"), true, "case20a settles under control");
    assertEq(h.api.setControl(false, 3), "resumed", "case20a release starts retry pass");
    assertEq(h.initConfigs.length, 2, "case20a retry pass started");

    // 20b: prehide(true) -> popupFound -> hide(true) -> undoPrehide() blocked false ->
    //      autoconsentDone suppresses outcome, rolls back pass-owned #cmp-wall via Sheet("")
    //      (dropping both stranded prehide opacity and suppressed hide), and fast-release starts Pass 2.
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case20b start");
    h2.domActions().prehide("#cmp");
    const s2a = h2.sent.filter((m) => m.kind === "sheet");
    h2.api.answer(s2a[0].id, true);
    await h2.flush();
    h2.emit({ type: "popupFound", cmp: "unprehide-cmp" });
    h2.domActions().hide("#cmp-wall", "display");
    const s2b = h2.sent.filter((m) => m.kind === "sheet");
    h2.api.answer(s2b[1].id, true);
    await h2.flush();
    h2.domActions().undoPrehide();
    h2.emit({ type: "autoconsentDone", cmp: "unprehide-cmp", isCosmetic: false });
    const s2c = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(s2c.length, 3, "case20b undoPrehide sent Sheet(R)");
    h2.api.answer(s2c[2].id, false);
    await h2.flush();
    const s2d = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(s2d.length, 4, "case20b suppressed autoconsentDone rolls back pass-owned #cmp-wall");
    assertEq(s2d[3].text, "", "case20b rollback sheet clears both stranded prehide and suppressed hide");
    h2.api.answer(s2d[3].id, true);
    await h2.flush();
    assertEq(
      h2.sent.some((m) => m.kind === "outcome"),
      false,
      "case20b blocked undoPrehide must suppress false outcome",
    );
    assertEq(
      h2.sent.some((m) => m.kind === "settled"),
      false,
      "case20b waits for control transition before settling",
    );
    assertEq(h2.api.setControl(false, 2), "unchanged", "case20b fast-release without setControl(true)");
    assertEq(h2.initConfigs.length, 2, "case20b fast-release starts Pass 2");
  }

  // 21. R9 invariant B2 + S1: clickNow() must gate on unprehide() success & hasPrehideState(),
  //     and out-of-order prehide seq=1 must not poison clickNow() once unprehide seq=2 succeeds.
  {
    // 21a (B2): prehide(true) + hide(true) -> clickElement() sends Sheet(R) -> false -> 0 clicks & paused.
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case21a start");
    h.domActions().prehide("#cmp");
    const s1 = h.sent.filter((m) => m.kind === "sheet");
    h.api.answer(s1[0].id, true);
    await h.flush();
    h.domActions().hide("#other", "display");
    const s2 = h.sent.filter((m) => m.kind === "sheet");
    h.api.answer(s2[1].id, true);
    await h.flush();
    h.emit({ type: "popupFound", cmp: "click-prehide" });
    const clickP = h.domActions().clickElement(h.firstPrompt.acceptBtn);
    await h.flush();
    const s3 = h.sent.filter((m) => m.kind === "sheet");
    assertEq(s3.length, 3, "case21a clickNow sends unprehide Sheet(R)");
    assertEq(h.sent.some((m) => m.kind === "click"), false, "case21a no click before unprehide answers");
    h.api.answer(s3[2].id, false);
    assertEq(await clickP, false, "case21a blocked unprehide returns false");
    assertEq(h.sent.filter((m) => m.kind === "click").length, 0, "case21a emits 0 click messages");
    h.emit({ type: "autoconsentDone", cmp: "click-prehide", isCosmetic: false });
    await h.flush();
    assertEq(h.sent.some((m) => m.kind === "outcome"), false, "case21a pass marked paused (0 outcomes)");
    assertEq(h.sent.some((m) => m.kind === "settled"), false, "case21a waits for control transition");

    // 21b (S1): prehide seq=1 in flight + clickElement() -> unprehide Sheet("") seq=2 answers true
    //           BEFORE seq=1 -> must NOT return "paused" or hang; sends click immediately.
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case21b start");
    h2.domActions().prehide("#cmp");
    const s2a = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(s2a.length, 1, "case21b seq=1 prehide in flight");
    const clickP2 = h2.domActions().clickElement(h2.firstPrompt.acceptBtn);
    await h2.flush();
    const s2b = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(s2b.length, 2, "case21b seq=2 unprehide Sheet(\"\") sent");
    assertEq(s2b[1].text, "", "case21b seq=2 is empty clear");
    h2.api.answer(s2b[1].id, true);
    await h2.flush();
    const clicks = h2.sent.filter((m) => m.kind === "click");
    assertEq(clicks.length, 1, "case21b sends click immediately once seq=2 clears prehide");
    h2.api.answer(clicks[0].id, true);
    assertEq(await clickP2, true, "case21b clickElement resolves true without waiting on stale seq=1");
    h2.api.answer(s2a[0].id, true);
    await h2.flush();
  }

  // 22. R9 invariant B3 + S5: token-guarded prehide and hide rollbacks eliminate ABA resurrection/deletion.
  {
    // 22a (B3): prehide("#cmp1")(true) -> undoPrehide()(in flight) -> prehide("#cmp2")(false) ->
    //           undoPrehide(true) -> hide("#other") must NOT resurrect #cmp1 opacity: 0.
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case22a start");
    h.domActions().prehide("#cmp1");
    const s1 = h.sent.filter((m) => m.kind === "sheet");
    h.api.answer(s1[0].id, true);
    await h.flush();
    h.domActions().undoPrehide();
    h.domActions().prehide("#cmp2");
    const s3 = h.sent.filter((m) => m.kind === "sheet");
    assertEq(s3.length, 3, "case22a undoPrehide + prehide #cmp2 in flight");
    h.api.answer(s3[2].id, false);
    await h.flush();
    h.api.answer(s3[1].id, true);
    await h.flush();
    h.domActions().hide("#other", "display");
    const s4 = h.sent.filter((m) => m.kind === "sheet");
    assertEq(s4.length, 4, "case22a subsequent hide sends sheet");
    assertEq(
      s4[3].text.includes("opacity: 0"),
      false,
      "case22a rollback must NOT resurrect cleared #cmp1 prehide",
    );
    assertEq(s4[3].text.includes("#other"), true, "case22a subsequent hide carries #other");

    // 22b (S5 hide ABA): Pass 1 hide("#cmp") seq=1 in flight -> setControl(true)+setControl(false) ->
    //                    Pass 2 hide("#cmp")(true) -> delayed seq=1(false) must NOT delete Pass 2's rule.
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case22b start");
    h2.domActions().hide("#cmp", "display");
    const s2a = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(s2a.length, 1, "case22b Pass 1 hide seq=1 in flight");
    assertEq(h2.api.setControl(true, 2), "paused", "case22b setControl(true)");
    assertEq(h2.api.setControl(false, 3), "resumed", "case22b setControl(false) starts Pass 2");
    assertEq(h2.initConfigs.length, 2, "case22b Pass 2 started");
    h2.domActions().hide("#cmp", "display");
    const s2b = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(s2b.length, 2, "case22b Pass 2 sends fresh hide sheet seq=2");
    h2.api.answer(s2b[1].id, true);
    await h2.flush();
    h2.api.answer(s2a[0].id, false);
    await h2.flush();
    h2.domActions().hide("#other", "display");
    const s2c = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(s2c.length, 3, "case22b Pass 2 follow-up hide sends sheet");
    assertEq(
      s2c[2].text.includes("#cmp"),
      true,
      "case22b delayed seq=1(false) must NOT delete Pass 2's #cmp rule",
    );
  }

  // 23. R9 invariant B4 + S2: fallBack() checks heuristicsRunning before passPaused(), and
  //     heuristicPass propagates abortedForPause into state.pausedByControl.
  {
    // 23a (B4): heuristicLook wall in flight -> eval("paused") sets pausedByControl ->
    //           report(nothingDetected) while heuristicsRunning must NOT settle or start Pass 2.
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case23a start");
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "started" } });
    await h.flush();
    const wall1 = h.sent.find((m) => m.kind === "wall");
    if (!wall1) throw new Error(`case23a missing wall1: ${JSON.stringify(h.sent)}`);
    h.emit({ type: "eval", id: 55, snippetId: "EVAL_MAIN_1", code: "(() => true)()" });
    await h.flush();
    const eval1 = h.sent.find((m) => m.kind === "eval");
    h.api.answer(eval1.id, "paused");
    await h.flush();
    assertEq(h.api.setControl(false, 2), "unchanged", "case23a setControl(false) queues resumePassPending");
    h.emit({ type: "report", state: { findCmpAttempts: 3, lifecycle: "nothingDetected" } });
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "settled"),
      false,
      "case23a report during heuristicsRunning must NOT settle early",
    );
    assertEq(
      h.initConfigs.length,
      1,
      "case23a report during heuristicsRunning must NOT start concurrent Pass 2 before wall answers",
    );
    h.api.answer(wall1.id, "paused");
    await h.flush();
    assertEq(h.initConfigs.length, 2, "case23a Pass 2 starts once wall unwinds");

    // 23b (S2): wall answers "paused" -> pausedPendingControl -> later report(nothingDetected)
    //           must NOT hit heuristicsRan -> settle(generation) prematurely.
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case23b start");
    h2.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "started" } });
    await h2.flush();
    const wall2 = h2.sent.find((m) => m.kind === "wall");
    h2.api.answer(wall2.id, "paused");
    await h2.flush();
    assertEq(h2.sent.some((m) => m.kind === "settled"), false, "case23b pausedPendingControl before report");
    h2.emit({ type: "report", state: { findCmpAttempts: 3, lifecycle: "nothingDetected" } });
    await h2.flush();
    assertEq(
      h2.sent.some((m) => m.kind === "settled"),
      false,
      "case23b subsequent report must NOT settle while pausedPendingControl",
    );
    assertEq(h2.api.setControl(false, 2), "unchanged", "case23b release triggers Pass 2");
    assertEq(h2.initConfigs.length, 2, "case23b Pass 2 started");
  }

  // 24. R9 invariant N1 + S5: isLive gates queued clicks & post-unprehide clicks, plus
  //     GuardActions mutators and held style setter respect !this.live() and controlHeld.
  {
    // 24a-queue: two queued btn.click() calls -> supersede before click 1 resolves -> 0 click 2.
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case24a-q start");
    h.firstPrompt.acceptBtn.click();
    h.firstPrompt.acceptBtn.click();
    await h.flush();
    const clicksBefore = h.sent.filter((m) => m.kind === "click");
    assertEq(clicksBefore.length, 1, "case24a-q click 1 in flight");
    assertEq(h.api.setControl(true, 2), "paused", "case24a-q setControl(true)");
    assertEq(h.api.setControl(false, 3), "resumed", "case24a-q setControl(false) starts Pass 2");
    assertEq(h.initConfigs.length, 2, "case24a-q Pass 2 started");
    h.api.answer(clicksBefore[0].id, true);
    await h.flush();
    assertEq(
      h.sent.filter((m) => m.kind === "click").length,
      1,
      "case24a-q superseded Pass 1 queued click 2 must emit 0 clicks",
    );

    // 24a-unprehide: clickElement() awaiting unprehide() -> supersede before unprehide resolves -> 0 clicks.
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case24a-u start");
    h2.domActions().prehide("#cmp");
    const s1 = h2.sent.filter((m) => m.kind === "sheet");
    h2.api.answer(s1[0].id, true);
    await h2.flush();
    const clickP = h2.domActions().clickElement(h2.firstPrompt.acceptBtn);
    await h2.flush();
    const s2 = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(s2.length, 2, "case24a-u unprehide sheet in flight");
    assertEq(h2.api.setControl(true, 2), "paused", "case24a-u setControl(true)");
    assertEq(h2.api.setControl(false, 3), "resumed", "case24a-u setControl(false) starts Pass 2");
    h2.api.answer(s2[1].id, true);
    assertEq(await clickP, false, "case24a-u superseded clickElement returns false after unprehide");
    assertEq(
      h2.sent.filter((m) => m.kind === "click").length,
      0,
      "case24a-u superseded Pass 1 emits 0 clicks after unprehide resolves",
    );

    // 24b (S5): GuardActions mutators & held setter under controlHeld and after supersede.
    const h3 = makeHarness();
    assertEq(h3.api.start("__bind", true, false, 1), "started", "case24b start");
    const staleDom = h3.domActions();
    const heldStyle = h3.createHeldStyle("autoconsent-css-rules");
    assertEq(h3.api.setControl(true, 2), "paused", "case24b setControl(true)");
    assertEq(staleDom.addStyle("#cmp", "color: red"), false, "case24b addStyle blocked under control");
    assertEq(staleDom.removeClass("#cmp", "open"), false, "case24b removeClass blocked under control");
    heldStyle.textContent = "#held-x { display: none; }";
    assertEq(h3.sent.filter((m) => m.kind === "sheet").length, 0, "case24b held setter blocked under control");
    assertEq(h3.domMutations.length, 0, "case24b zero DOM mutations under control");
    assertEq(h3.api.setControl(false, 3), "resumed", "case24b Pass 2 supersedes staleDom");
    // B4: writing to Pass 1's superseded heldStyle must NOT leak into Pass 2.
    heldStyle.textContent = "#held-stale { display: none; }";
    assertEq(
      h3.sent.filter((m) => m.kind === "sheet").length,
      0,
      "case24b superseded Pass 1 heldStyle emits 0 sheets into Pass 2",
    );
    const heldStyle2 = h3.createHeldStyle("autoconsent-css-rules");
    heldStyle2.textContent = "#held-live { display: none; }";
    const heldSheets = h3.sent.filter((m) => m.kind === "sheet");
    assertEq(heldSheets.length, 1, "case24b live Pass 2 held setter emits sheet once control released");
    assertEq(heldSheets[0].text.includes("#held-live"), true, "case24b held setter forwards CSS");
    const sheetsBefore = h3.sent.filter((m) => m.kind === "sheet").length;
    assertEq(staleDom.prehide("#cmp"), false, "case24b stale prehide returns false");
    assertEq(staleDom.hide("#cmp", "display"), false, "case24b stale hide returns false");
    assertEq(staleDom.stylesheet("#cmp { color: red }", "s1"), false, "case24b stale stylesheet returns false");
    assertEq(staleDom.setStyle("#cmp", "color: red"), false, "case24b stale setStyle returns false");
    assertEq(staleDom.addStyle("#cmp", "color: red"), false, "case24b stale addStyle returns false");
    assertEq(staleDom.removeClass("#cmp", "open"), false, "case24b stale removeClass returns false");
    staleDom.undoPrehide();
    assertEq(
      h3.sent.filter((m) => m.kind === "sheet").length,
      sheetsBefore,
      "case24b stale Pass 1 mutators emit 0 sheet messages",
    );
    assertEq(h3.domMutations.length, 0, "case24b stale Pass 1 mutators make 0 DOM mutations");
  }

  // 25. R9 invariant S3 + S4: heuristicLook wipe/resumePassPending suppresses false Hidden and
  //     runs retry pass; late popupFound+autoconsentDone/optOutSucceeded during heuristicLook
  //     keeps isActing() isolated and never settles Pass 2 prematurely.
  {
    // 25a (S3): prehide(true) -> heuristicLook readable hide(true) racing setControl(true) wipe +
    //           setControl(false) release -> 0 Outcome(Hidden), retry Pass 2 starts.
    const h = makeHarness({ readable: true });
    assertEq(h.api.start("__bind", true, false, 1), "started", "case25a start");
    h.domActions().prehide("#cmp");
    const s1 = h.sent.filter((m) => m.kind === "sheet");
    h.api.answer(s1[0].id, true);
    await h.flush();
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const s2 = h.sent.filter((m) => m.kind === "sheet");
    assertEq(s2.length, 2, "case25a heuristicLook readable hide sent");
    assertEq(h.api.setControl(true, 2), "paused", "case25a setControl(true) wipes rule");
    const s3 = h.sent.filter((m) => m.kind === "sheet");
    assertEq(s3.length, 3, "case25a clearing sheet sent");
    assertEq(h.api.setControl(false, 3), "resumed", "case25a setControl(false) while heuristicActing");
    h.api.answer(s2[1].id, true);
    h.api.answer(s3[2].id, true);
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome" && m.action === "hidden"),
      false,
      "case25a wiped readable hide must NOT emit false Outcome(Hidden)",
    );
    assertEq(h.sent.some((m) => m.kind === "settled"), false, "case25a must not settle before retry pass");
    assertEq(h.initConfigs.length, 2, "case25a retry Pass 2 started");

    // 25b (S4): late popupFound + autoconsentDone during heuristicLook must not clear heuristicActing
    //           or let Pass 2 start / be settled prematurely while wall1 is in flight.
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case25b start");
    h2.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h2.flush();
    const wall1 = h2.sent.find((m) => m.kind === "wall");
    if (!wall1) throw new Error(`case25b missing wall1: ${JSON.stringify(h2.sent)}`);
    h2.emit({ type: "popupFound", cmp: "late-cmp" });
    h2.emit({ type: "autoconsentDone", cmp: "late-cmp", isCosmetic: false });
    await h2.flush();
    h2.api.restart();
    assertEq(
      h2.initConfigs.length,
      1,
      "case25b restart must NOT start Pass 2 while Pass 1 heuristicLook is still in flight",
    );
    assertEq(
      h2.sent.some((m) => m.kind === "settled"),
      false,
      "case25b must NOT settle while heuristicLook wall1 is still in flight",
    );
    assertEq(h2.api.setControl(true, 2), "paused", "case25b setControl(true)");
    assertEq(h2.api.setControl(false, 3), "resumed", "case25b setControl(false) defers Pass 2");
    assertEq(h2.initConfigs.length, 1, "case25b Pass 2 deferred while wall1 is in flight");
    h2.api.answer(wall1.id, "paused");
    await h2.flush();
    assertEq(h2.initConfigs.length, 2, "case25b Pass 2 starts once wall1 unwinds");
    assertEq(h2.sent.some((m) => m.kind === "settled"), false, "case25b Pass 2 not prematurely settled");
    h2.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h2.flush();
    const walls = h2.sent.filter((m) => m.kind === "wall");
    assertEq(walls.length, 2, "case25b Pass 2 asks wall2");
    h2.api.answer(walls[1].id, "block");
    await h2.flush();
    assertEq(
      h2.sent.some((m) => m.kind === "outcome" && m.action === "wall"),
      true,
      "case25b Pass 2 emits Outcome(Wall)",
    );
    assertEq(h2.sent.some((m) => m.kind === "settled"), true, "case25b Pass 2 settles cleanly");
  }

  // 26. R9 invariant S6: popupFound under controlHeld, optOutSucceeded after paused click,
  //     and Sheet("") strictly before Settled on setControl(true).
  {
    // 26a: popupFound after setControl(true) + autoconsentDone emits 0 outcomes.
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case26a start");
    assertEq(h.api.setControl(true, 2), "paused", "case26a setControl(true)");
    h.emit({ type: "popupFound", cmp: "ctrl-cmp" });
    h.emit({ type: "autoconsentDone", cmp: "ctrl-cmp", isCosmetic: false });
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome"),
      false,
      "case26a popupFound under control + autoconsentDone emits 0 outcomes",
    );

    // 26b: optOutSucceeded (intermediate CMP) after paused .click() waits and retries on release.
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case26b start");
    h2.emit({ type: "popupFound", cmp: "inter-cmp" });
    h2.firstPrompt.acceptBtn.click();
    h2.emit({ type: "report", state: { lifecycle: "optOutSucceeded" } });
    await h2.flush();
    const click1 = h2.sent.find((m) => m.kind === "click");
    if (!click1) throw new Error(`case26b missing click1: ${JSON.stringify(h2.sent)}`);
    h2.api.answer(click1.id, "paused");
    await h2.flush();
    assertEq(h2.sent.some((m) => m.kind === "settled"), false, "case26b waits for control transition");
    assertEq(h2.initConfigs.length, 1, "case26b does not restart before control transition");
    assertEq(h2.api.setControl(false, 2), "unchanged", "case26b fast-release retries pass");
    assertEq(h2.initConfigs.length, 2, "case26b retry Pass 2 started");

    // 26c: setControl(true) with pausedPendingControl + hasPrehideState() emits Sheet("") before Settled.
    const h3 = makeHarness();
    assertEq(h3.api.start("__bind", true, false, 1), "started", "case26c start");
    h3.domActions().prehide("#cmp");
    const s1 = h3.sent.filter((m) => m.kind === "sheet");
    h3.api.answer(s1[0].id, true);
    await h3.flush();
    h3.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h3.flush();
    const wall1 = h3.sent.find((m) => m.kind === "wall");
    h3.api.answer(wall1.id, "paused");
    await h3.flush();
    assertEq(h3.sent.some((m) => m.kind === "settled"), false, "case26c pausedPendingControl before setControl");
    assertEq(h3.api.setControl(true, 2), "paused", "case26c setControl(true)");
    const clearIdx = h3.sent.findIndex((m) => m.kind === "sheet" && m.text === "");
    const settledIdx = h3.sent.findIndex((m) => m.kind === "settled");
    if (clearIdx < 0 || settledIdx < 0 || clearIdx >= settledIdx) {
      throw new Error(
        `case26c expected Sheet("") before Settled, clearIdx=${clearIdx} settledIdx=${settledIdx} sent=${JSON.stringify(h3.sent)}`,
      );
    }
  }

  // 27. R10 B1: isolated evaluate(), autoconsentDone, and clickNow post-unprehide
  //     must all honor controlHeld || resumePassPending.
  {
    // 27a: isolated eval blocked under controlHeld and under resumePassPending.
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case27a start");
    h.emit({ type: "popupFound", cmp: "iso-cmp" });
    assertEq(h.api.setControl(true, 2), "paused", "case27a setControl(true)");
    await h.emit({ type: "eval", id: 101, snippetId: "EVAL_ISO_MUT", code: "" });
    assertEq(h.isolatedEvalCount(), 0, "case27a isolated eval skipped under controlHeld");
    assertEq(h.evalResps[0].result, false, "case27a evalResp false under controlHeld");
    assertEq(h.api.setControl(false, 3), "resumed", "case27a release while vendorActing queues resume");
    assertEq(h.initConfigs.length, 1, "case27a Pass 2 deferred while vendorActing");
    await h.emit({ type: "eval", id: 102, snippetId: "EVAL_ISO_MUT", code: "" });
    assertEq(h.isolatedEvalCount(), 0, "case27a isolated eval skipped under resumePassPending");
    assertEq(h.evalResps[1].result, false, "case27a evalResp false under resumePassPending");

    // 27b: autoconsentDone under controlHeld or resumePassPending with ZERO prior paused flags
    //      (borlabs wait + if-without-else pattern) must emit 0 outcomes and not wipe resumePassPending.
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case27b-ctrl start");
    h2.emit({ type: "popupFound", cmp: "borlabs" });
    assertEq(h2.api.setControl(true, 2), "paused", "case27b-ctrl setControl(true)");
    await h2.emit({ type: "autoconsentDone", cmp: "borlabs", isCosmetic: false });
    await h2.flush();
    assertEq(h2.sent.some((m) => m.kind === "outcome"), false, "case27b-ctrl 0 outcomes under controlHeld");
    assertEq(h2.sent.some((m) => m.kind === "settled"), true, "case27b-ctrl settles under controlHeld");

    const h2r = makeHarness();
    assertEq(h2r.api.start("__bind", true, false, 1), "started", "case27b-res start");
    h2r.emit({ type: "popupFound", cmp: "borlabs" });
    assertEq(h2r.api.setControl(true, 2), "paused", "case27b-res setControl(true)");
    assertEq(h2r.api.setControl(false, 3), "resumed", "case27b-res release while acting sets resumePassPending");
    await h2r.emit({ type: "autoconsentDone", cmp: "borlabs", isCosmetic: false });
    await h2r.flush();
    assertEq(h2r.sent.some((m) => m.kind === "outcome"), false, "case27b-res 0 outcomes under resumePassPending");
    assertEq(h2r.sent.some((m) => m.kind === "settled"), false, "case27b-res no premature settled");
    assertEq(h2r.initConfigs.length, 2, "case27b-res preserves resumePassPending and starts Pass 2");

    // 27c: clickNow re-checks controlHeld || resumePassPending after awaiting unprehide().
    const h3 = makeHarness();
    assertEq(h3.api.start("__bind", true, false, 1), "started", "case27c start");
    h3.domActions().prehide("#cmp");
    const s1 = h3.sent.filter((m) => m.kind === "sheet");
    h3.api.answer(s1[0].id, true);
    await h3.flush();
    h3.emit({ type: "popupFound", cmp: "cookieyes" });
    const clickP = h3.domActions().clickElement(h3.firstPrompt.acceptBtn);
    await h3.flush();
    const s2 = h3.sent.filter((m) => m.kind === "sheet");
    assertEq(s2.length, 2, "case27c unprehide sheet sent");
    assertEq(h3.api.setControl(true, 2), "paused", "case27c setControl(true) while unprehide in flight");
    assertEq(h3.api.setControl(false, 3), "resumed", "case27c release sets resumePassPending");
    h3.api.answer(s2[1].id, true);
    assertEq(await clickP, false, "case27c clickElement aborts after unprehide under resumePassPending");
    assertEq(h3.sent.filter((m) => m.kind === "click").length, 0, "case27c emits 0 clicks");
  }

  // 28. R10 B2 (also rev-4114-r10 B1): fast-release setControl(false) while eval in flight
  //     (waiting.size > 0) or activePass already paused before fallBack() must NOT deadlock in
  //     pausedPendingControl, and restart()/recheck() must honor activePass paused state.
  {
    // 28a: eval in flight during detectCmp (isActing() === false), fast-release setControl(false)
    //      arrives BEFORE answer("paused") -> immediately starts Pass 2.
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case28a start");
    h.emit({ type: "eval", id: 201, snippetId: "EVAL_MAIN_1", code: "(() => true)()" });
    await h.flush();
    const eval1 = h.sent.find((m) => m.kind === "eval");
    if (!eval1) throw new Error(`case28a missing eval1: ${JSON.stringify(h.sent)}`);
    assertEq(h.api.setControl(false, 2), "unchanged", "case28a fast-release while waiting.size > 0");
    assertEq(h.initConfigs.length, 2, "case28a starts Pass 2 immediately instead of deadlocking");
    h.api.answer(eval1.id, "paused");
    await h.flush();
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const wall2 = h.sent.find((m) => m.kind === "wall");
    if (!wall2) throw new Error(`case28a Pass 2 did not reach heuristics: ${JSON.stringify(h.sent)}`);
    h.api.answer(wall2.id, "block");
    await h.flush();
    assertEq(h.sent.some((m) => m.kind === "settled"), true, "case28a Pass 2 settles cleanly");

    // 28b: eval answered "paused" BEFORE fallBack() -> restart()/recheck() do not churn pass/prehide,
    //      and fast-release setControl(false) immediately starts Pass 2 without waiting for nothingDetected.
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case28b start");
    h2.emit({ type: "eval", id: 202, snippetId: "EVAL_MAIN_1", code: "(() => true)()" });
    await h2.flush();
    const eval2 = h2.sent.find((m) => m.kind === "eval");
    h2.api.answer(eval2.id, "paused");
    await h2.flush();
    h2.setNow(2000);
    h2.api.restart();
    h2.triggerMutation();
    await h2.flush();
    assertEq(h2.initConfigs.length, 1, "case28b restart/recheck do not churn pass while activePass paused");
    assertEq(h2.api.setControl(false, 2), "unchanged", "case28b fast-release while activePass paused");
    assertEq(h2.initConfigs.length, 2, "case28b starts Pass 2 immediately");
  }

  // 29. R10 B3: heuristicPass finally must NOT settle or start Pass 2 while state.vendorActing is true.
  {
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case29a start");
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "started" } });
    await h.flush();
    const wall1 = h.sent.find((m) => m.kind === "wall");
    if (!wall1) throw new Error(`case29a missing wall1: ${JSON.stringify(h.sent)}`);
    h.emit({ type: "popupFound", cmp: "late-vendor" });
    h.api.answer(wall1.id, "read");
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "settled"),
      false,
      "case29a heuristicPass finishing must NOT settle while vendorActing is true",
    );
    await h.emit({ type: "autoconsentDone", cmp: "late-vendor", isCosmetic: false });
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome" && m.action === "refused" && m.rule === "late-vendor"),
      true,
      "case29a vendor emits Outcome(Refused)",
    );
    assertEq(h.sent.some((m) => m.kind === "settled"), true, "case29a settles once vendor finishes");

    // 29b: resumePassPending queued while both heuristicLook and vendorActing are active ->
    //      heuristicPass finishing must NOT start concurrent Pass 2 before vendor finishes.
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case29b start");
    h2.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "started" } });
    await h2.flush();
    const wall2 = h2.sent.find((m) => m.kind === "wall");
    h2.emit({ type: "popupFound", cmp: "late-vendor-2" });
    assertEq(h2.api.setControl(true, 2), "paused", "case29b setControl(true)");
    assertEq(h2.api.setControl(false, 3), "resumed", "case29b release queues resumePassPending");
    h2.api.answer(wall2.id, "paused");
    await h2.flush();
    assertEq(
      h2.initConfigs.length,
      1,
      "case29b heuristicPass finishing must NOT start concurrent Pass 2 while vendorActing is true",
    );
    await h2.emit({ type: "autoconsentDone", cmp: "late-vendor-2", isCosmetic: false });
    await h2.flush();
    assertEq(h2.initConfigs.length, 2, "case29b Pass 2 starts once vendor finishes");
  }

  // 30. R10 B5: second popupFound from multi-CMP detectPopups must be ignored so
  //     vendorActing is never stuck true permanently.
  {
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case30 start");
    h.emit({ type: "popupFound", cmp: "cmp-one" });
    await h.emit({ type: "autoconsentDone", cmp: "cmp-one", isCosmetic: false });
    await h.flush();
    assertEq(h.sent.some((m) => m.kind === "settled"), true, "case30 settles after cmp-one");
    // Late second CMP resolves in detectPopups after cmp-one already completed.
    h.emit({ type: "popupFound", cmp: "cmp-two" });
    await h.flush();
    h.api.restart();
    assertEq(
      h.initConfigs.length,
      2,
      "case30 second popupFound must not stick vendorActing=true and block restart()",
    );
  }

  // 31. R10 B6: heuristicLook hide() without prehide returning true under controlHeld or
  //     resumePassPending must await unhide(light) before suppressing Outcome(Hidden).
  {
    // 31a: top-frame readable hide without prehide under controlHeld.
    const h = makeHarness({ readable: true });
    assertEq(h.api.start("__bind", true, false, 1), "started", "case31a start");
    h.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h.flush();
    const s1 = h.sent.find((m) => m.kind === "sheet");
    if (!s1) throw new Error(`case31a missing hide sheet: ${JSON.stringify(h.sent)}`);
    assertEq(h.api.setControl(true, 2), "paused", "case31a setControl(true) without prehide");
    assertEq(h.sent.filter((m) => m.kind === "sheet").length, 1, "case31a no clear before hide answers");
    h.api.answer(s1.id, true);
    await h.flush();
    const sheets = h.sent.filter((m) => m.kind === "sheet");
    assertEq(sheets.length, 2, "case31a unhide sends clearing Sheet after silent hide under control");
    assertEq(sheets[1].text, "", "case31a unhide sheet clears display:none");
    h.api.answer(sheets[1].id, true);
    await h.flush();
    assertEq(
      h.sent.some((m) => m.kind === "outcome" && m.action === "hidden"),
      false,
      "case31a suppresses false Outcome(Hidden)",
    );
    assertEq(h.sent.some((m) => m.kind === "settled"), true, "case31a settles after unhide under control");

    // 31b: child-frame !top decision === "hide" without prehide under resumePassPending.
    const h2 = makeHarness({ top: false });
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case31b start");
    h2.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h2.flush();
    const fp1 = h2.sent.find((m) => m.kind === "frame_prompt");
    if (!fp1) throw new Error(`case31b missing frame_prompt: ${JSON.stringify(h2.sent)}`);
    h2.api.answer(fp1.id, "hide");
    await h2.flush();
    const fs1 = h2.sent.find((m) => m.kind === "sheet");
    if (!fs1) throw new Error(`case31b missing child hide sheet: ${JSON.stringify(h2.sent)}`);
    assertEq(h2.api.setControl(true, 2), "paused", "case31b setControl(true)");
    assertEq(h2.api.setControl(false, 3), "resumed", "case31b release sets resumePassPending");
    h2.api.answer(fs1.id, true);
    await h2.flush();
    const fSheets = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(fSheets.length, 2, "case31b child unhide sends clearing Sheet");
    assertEq(fSheets[1].text, "", "case31b child unhide sheet is empty");
    h2.api.answer(fSheets[1].id, true);
    await h2.flush();
    assertEq(h2.sent.some((m) => m.kind === "outcome" && m.action === "hidden"), false, "case31b 0 Hidden");
    assertEq(h2.initConfigs.length, 2, "case31b retry Pass 2 starts after unhide");
  }

  // 32. R10 Edge notes (a)-(e): addStyle/setStyle missing element, sync opacity collision,
  //     shadow host textOf/buttonsOf, child-frame answered.has(body), intermediate optOutSucceeded.
  {
    // 32a (edge a): addStyle/setStyle with hiding CSS when elementExists is false emits 0 sheets.
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case32a start");
    assertEq(h.domActions().addStyle("#missing", "display: none"), false, "case32a addStyle missing false");
    assertEq(h.domActions().setStyle("#missing", "visibility: hidden"), false, "case32a setStyle missing false");
    assertEq(h.sent.filter((m) => m.kind === "sheet").length, 0, "case32a missing element emits 0 sheets");

    // 32b (edge b): prehide("#cmp")(true) -> prehide("#cmp2")(false, rolls prehide back to ""
    //               while synced/syncedPrehide roll back to T) -> hide("#cmp", "opacity") must
    //               NOT short-circuit leaving appliedPrehide stuck.
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case32b start");
    h2.domActions().prehide("#cmp");
    const s1 = h2.sent.filter((m) => m.kind === "sheet");
    h2.api.answer(s1[0].id, true);
    await h2.flush();
    h2.domActions().prehide("#cmp2");
    const s2 = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(s2.length, 2, "case32b second prehide sent");
    h2.api.answer(s2[1].id, false);
    await h2.flush();
    h2.domActions().hide("#cmp", "opacity");
    const s3 = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(s3.length, 3, "case32b hide(opacity) must NOT short-circuit against rolled-back prehide synced");
    h2.api.answer(s3[2].id, true);
    await h2.flush();
    // appliedPrehide is now cleared, so clickElement sends click immediately without extra unprehide sheet.
    const clickP = h2.domActions().clickElement(h2.firstPrompt.acceptBtn);
    await h2.flush();
    assertEq(h2.sent.filter((m) => m.kind === "sheet").length, 3, "case32b appliedPrehide cleared (no redundant sheet)");
    const clickMsg = h2.sent.find((m) => m.kind === "click");
    if (!clickMsg) throw new Error(`case32b click stalled on stuck appliedPrehide: ${JSON.stringify(h2.sent)}`);
    h2.api.answer(clickMsg.id, true);
    assertEq(await clickP, true, "case32b click succeeds cleanly");

    // 32c (edge c): Shadow DOM fixed host with static shadow children found by textOf/buttonsOf.
    const h3 = makeHarness();
    // Turn dialog into a non-<dialog> fixed shadow host whose text & reject button live ONLY inside
    // static shadow children.
    const shadowReject = Object.assign(new (h3.firstPrompt.acceptBtn.constructor)(), {
      localName: "button",
      _isButton: true,
      _position: "static",
      _innerText: "Reject all",
      isConnected: true,
      checkVisibility: () => true,
      getBoundingClientRect: () => ({ left: 0, top: 0, right: 80, bottom: 30, width: 80, height: 30 }),
    });
    const shadowInner = Object.assign(new (h3.firstPrompt.dialog.constructor)(), {
      localName: "div",
      _isDialog: false,
      _position: "static",
      _innerText: "We use cookies in shadow DOM",
      children: [shadowReject],
      querySelectorAll: (sel) => (sel.includes("button") ? [shadowReject] : []),
    });
    h3.firstPrompt.dialog.localName = "cookie-banner";
    h3.firstPrompt.dialog._isDialog = false;
    h3.firstPrompt.dialog._position = "fixed";
    h3.firstPrompt.dialog._innerText = "";
    h3.firstPrompt.dialog.children = [];
    h3.firstPrompt.dialog.shadowRoot = {
      children: [shadowInner],
      querySelectorAll: (sel) => (sel.includes("button") ? [shadowReject] : []),
    };
    assertEq(h3.api.start("__bind", true, false, 1), "started", "case32c start");
    h3.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h3.flush();
    const shadowClick = h3.sent.find((m) => m.kind === "click");
    if (!shadowClick) throw new Error(`case32c shadow host prompt/button missed: ${JSON.stringify(h3.sent)}`);
    h3.firstPrompt.dialog.isConnected = false;
    h3.api.answer(shadowClick.id, true);
    await h3.flush();
    assertEq(
      h3.sent.some((m) => m.kind === "outcome" && m.action === "refused" && m.rule === "heuristic"),
      true,
      "case32c fixed shadow host refused via shadow button",
    );

    // 32d (edge d): child-frame !top findPrompt checks answered.has(body).
    const h4 = makeHarness({ top: false });
    assertEq(h4.api.start("__bind", true, false, 1), "started", "case32d start");
    h4.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h4.flush();
    const cfp1 = h4.sent.find((m) => m.kind === "frame_prompt");
    if (!cfp1) throw new Error(`case32d missing first frame_prompt: ${JSON.stringify(h4.sent)}`);
    h4.api.answer(cfp1.id, "read");
    await h4.flush();
    h4.api.restart();
    h4.emit({ type: "report", state: { findCmpAttempts: 2, lifecycle: "nothingDetected" } });
    await h4.flush();
    assertEq(
      h4.sent.filter((m) => m.kind === "frame_prompt").length,
      1,
      "case32d child-frame body already in answered must not re-ask frame_prompt",
    );

    // 32e (edge e): intermediate CMP optOutSucceeded emits settled when succeeding normally.
    const h5 = makeHarness();
    assertEq(h5.api.start("__bind", true, false, 1), "started", "case32e start");
    h5.emit({ type: "popupFound", cmp: "TrustArc-top" });
    await h5.emit({ type: "report", state: { lifecycle: "optOutSucceeded" } });
    await h5.flush();
    assertEq(
      h5.sent.some((m) => m.kind === "settled"),
      true,
      "case32e intermediate CMP optOutSucceeded emits settled",
    );
  }

  // 33. R12 D3: same-key double-write in hide() must (a) restore owner.ownedRules on !ok when
  //     prevRule was owned by the same pass (both with no prior-pass rule and preserving a
  //     committed prior-pass rule), and (b) sync rollback on ok whenever
  //     hiding.ruleTokens.get(key) !== token && hiding.applied !== desiredSheet().
  {
    // 33a: same-pass double-write on fresh key: Write 1(true) -> Write 2(false) ->
    //      setControl(true) must still roll back Write 1 via Sheet("").
    const h = makeHarness();
    assertEq(h.api.start("__bind", true, false, 1), "started", "case33a start");
    h.emit({ type: "popupFound", cmp: "double-hide" });
    assertEq(h.domActions().hide("#cmp", "opacity"), true, "case33a write 1");
    const s1 = h.sent.filter((m) => m.kind === "sheet");
    assertEq(s1.length, 1, "case33a sheet 1 sent");
    h.api.answer(s1[0].id, true);
    await h.flush();
    assertEq(h.domActions().hide("#cmp", "display"), true, "case33a write 2 same key");
    const s2 = h.sent.filter((m) => m.kind === "sheet");
    assertEq(s2.length, 2, "case33a sheet 2 sent");
    h.api.answer(s2[1].id, false);
    await h.flush();
    // Write 2 failed and restored Write 1; setControl(true) must roll back Write 1 with Sheet("").
    assertEq(h.api.setControl(true, 2), "paused", "case33a setControl(true)");
    const s3 = h.sent.filter((m) => m.kind === "sheet");
    assertEq(s3.length, 3, "case33a setControl(true) rolls back same-pass Write 1");
    assertEq(s3[2].text, "", "case33a rollback sheet clears Write 1");

    // 33b: same-pass double-write on key with committed Pass 1 rule: Pass 2 Write 1(true) ->
    //      Pass 2 Write 2(false) -> suppressed autoconsentDone rolls back to Pass 1's rule.
    const h2 = makeHarness();
    assertEq(h2.api.start("__bind", true, false, 1), "started", "case33b start");
    h2.emit({ type: "popupFound", cmp: "prior-cmp" });
    h2.domActions().hide("#cmp", "opacity");
    const p1s = h2.sent.filter((m) => m.kind === "sheet");
    h2.api.answer(p1s[0].id, true);
    await h2.emit({ type: "autoconsentDone", cmp: "prior-cmp", isCosmetic: true });
    await h2.flush();
    assertEq(h2.sent.some((m) => m.kind === "settled"), true, "case33b Pass 1 committed");

    h2.api.restart();
    h2.emit({ type: "popupFound", cmp: "pass2-cmp" });
    assertEq(h2.domActions().hide("#cmp", "display"), true, "case33b Pass 2 write 1");
    const p2s1 = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(p2s1.length, 2, "case33b Pass 2 sheet 1 sent");
    h2.api.answer(p2s1[1].id, true);
    await h2.flush();
    assertEq(h2.domActions().hide("#cmp", "opacity"), true, "case33b Pass 2 write 2 same key");
    const p2s2 = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(p2s2.length, 3, "case33b Pass 2 sheet 2 sent");
    h2.api.answer(p2s2[2].id, false);
    await h2.flush();
    // Pass 2 is now sheetBlocked; autoconsentDone must roll back Write 1 to Pass 1's opacity rule.
    const doneP = h2.emit({ type: "autoconsentDone", cmp: "pass2-cmp", isCosmetic: true });
    await h2.flush();
    const p2s3 = h2.sent.filter((m) => m.kind === "sheet");
    assertEq(p2s3.length, 4, "case33b rollbackPassRules restores committed Pass 1 rule");
    assertEq(p2s3[3].text.includes("opacity: 0"), true, "case33b restored rule is Pass 1 opacity");
    assertEq(p2s3[3].text.includes("display: none"), false, "case33b Pass 2 display:none removed");
    h2.api.answer(p2s3[3].id, true);
    await doneP;

    // 33c: same-pass double-write BOTH in flight -> setControl(true) reverts Write 2 only ->
    //      Write 2 answers false -> Write 1 answers true -> Write 1's ok handler sees
    //      ruleTokens.get(key) !== token && applied !== desiredSheet() and sends Sheet("").
    const h3 = makeHarness();
    assertEq(h3.api.start("__bind", true, false, 1), "started", "case33c start");
    h3.emit({ type: "popupFound", cmp: "inflight-double" });
    assertEq(h3.domActions().hide("#cmp", "opacity"), true, "case33c write 1 in flight");
    assertEq(h3.domActions().hide("#cmp", "display"), true, "case33c write 2 in flight");
    const s3Before = h3.sent.filter((m) => m.kind === "sheet");
    assertEq(s3Before.length, 2, "case33c two in-flight sheets");
    assertEq(h3.api.setControl(true, 2), "paused", "case33c setControl(true) reverts write 2");
    assertEq(h3.sent.filter((m) => m.kind === "sheet").length, 2, "case33c no clear yet while applied empty");
    h3.api.answer(s3Before[1].id, false);
    h3.api.answer(s3Before[0].id, true);
    await h3.flush();
    const s3After = h3.sent.filter((m) => m.kind === "sheet");
    assertEq(s3After.length, 3, "case33c stale Write 1 answering true triggers rollback clear sheet");
    assertEq(s3After[2].text, "", "case33c rollback clear sheet is empty");
    h3.api.answer(s3After[2].id, true);
    await h3.flush();
  }

  // 34. R12 D2: all acting GuardActions methods and wait/waitForElement/waitForVisible must gate
  //     unconditionally on isPassPaused(state) even when state.inOptOut === false.
  {
    const h = makeHarness({ withReject: true });
    assertEq(h.api.start("__bind", true, false, 1), "started", "case34 start");
    // Trigger pausedByControl via pre-SET_CONTROL(true) eval("paused") while state.inOptOut === false.
    h.emit({ type: "eval", id: 301, snippetId: "EVAL_MAIN_1", code: "(() => true)()" });
    await h.flush();
    const ev = h.sent.find((m) => m.kind === "eval");
    h.api.answer(ev.id, "paused");
    await h.flush();

    const dom = h.domActions();
    assertEq(await dom.clickElement(h.firstPrompt.acceptBtn), false, "case34 clickElement gated on isPassPaused");
    assertEq(await dom.click(".multi", true), false, "case34 click gated on isPassPaused");
    assertEq(dom.hide("#cmp", "display"), false, "case34 hide gated on isPassPaused");
    assertEq(dom.stylesheet("#cmp { display: none; }", "s34"), false, "case34 stylesheet gated on isPassPaused");
    assertEq(dom.prehide("#cmp"), false, "case34 prehide gated on isPassPaused");
    assertEq(dom.setStyle("#cmp", "color: red"), false, "case34 setStyle gated on isPassPaused");
    assertEq(dom.addStyle("#cmp", "color: red"), false, "case34 addStyle gated on isPassPaused");
    assertEq(dom.removeClass("#cmp", "open"), false, "case34 removeClass gated on isPassPaused");
    assertEq(await dom.wait(5000), false, "case34 wait gated on isPassPaused");
    assertEq(await dom.waitForElement(".multi", 5000), false, "case34 waitForElement gated on isPassPaused");
    assertEq(dom.elementVisible(".multi", "any"), true, "case34 .multi visible before waitForVisible");
    assertEq(await dom.waitForVisible(".multi", 5000), false, "case34 waitForVisible gated on isPassPaused");
    assertEq(await dom.waitForThenClick(".multi", 5000), false, "case34 waitForThenClick gated on isPassPaused");
    assertEq(h.sent.filter((m) => m.kind === "click").length, 0, "case34 0 clicks emitted");
    assertEq(h.sent.filter((m) => m.kind === "sheet").length, 0, "case34 0 sheets emitted");
    assertEq(h.domMutations.length, 0, "case34 0 DOM mutations");
  }

  finished = true;
  process.stdout.write("CONTROL_SEQ_HARNESS_OK\n");
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
"##;

/// Regression suite for `runner.js` control, prehide, sheet-sync, pass-isolation,
/// and heuristic state-machine invariants (R5–R10): monotonic `controlSeq`,
/// pause/resume races, out-of-order `Sheet` and ABA rollbacks, isolated/main
/// `evaluate()`, `autoconsentDone` and `clickNow` guards, fast-release deadlock
/// prevention, `heuristicPass`/`vendorActing` coordination, multi-CMP
/// `popupFound` deduplication, silent-hide `unhide` rollback, `addStyle`/
/// `setStyle` existence checks, shadow-host heuristics, child-frame `answered`
/// tracking, and intermediate CMP settlement.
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
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "runner.js control_seq test failed:\nstdout: {stdout}\nstderr: {stderr}",
    );
    assert_eq!(
        stdout.trim(),
        "CONTROL_SEQ_HARNESS_OK",
        "runner.js control_seq test exited without completion sentinel:\nstdout: {stdout}\nstderr: {stderr}",
    );
}

const REAL_BUNDLE_E2E_HARNESS: &str = r##"
const fs = require("node:fs");
const vm = require("node:vm");
const bundleSrc = fs.readFileSync(0, "utf8");

function matchesCompound(node, simple) {
  if (!node) return false;
  let rest = simple.trim();
  if (!rest) return false;
  if (rest === "*") return true;
  // Handle :not(...) pseudo-classes iteratively.
  while (true) {
    const notIdx = rest.indexOf(":not(");
    if (notIdx < 0) break;
    const endIdx = rest.indexOf(")", notIdx + 5);
    if (endIdx < 0) return false;
    const inner = rest.slice(notIdx + 5, endIdx);
    if (matchesCompound(node, inner)) return false;
    rest = rest.slice(0, notIdx) + rest.slice(endIdx + 1);
  }
  // Ignore unsupported :has(...) for simple matching when needed.
  if (rest.includes(":has(")) return false;
  // Optional leading tag name or universal selector
  if (rest[0] === "*") {
    rest = rest.slice(1);
  } else {
    const tagMatch = /^[a-zA-Z][a-zA-Z0-9_-]*/.exec(rest);
    if (tagMatch) {
      if (node.localName !== tagMatch[0].toLowerCase()) return false;
      rest = rest.slice(tagMatch[0].length);
    }
  }
  while (rest.length > 0) {
    if (rest[0] === "#") {
      const m = /^#([a-zA-Z0-9_-]+)/.exec(rest);
      if (!m || node.id !== m[1]) return false;
      rest = rest.slice(m[0].length);
    } else if (rest[0] === ".") {
      const m = /^\.([a-zA-Z0-9_-]+)/.exec(rest);
      if (!m || !node.classList.contains(m[1])) return false;
      rest = rest.slice(m[0].length);
    } else if (rest[0] === "[") {
      const m = /^\[([a-zA-Z0-9_-]+)(?:([*^]?)=([^\]]+))?\]/.exec(rest);
      if (!m) return false;
      const attr = m[1];
      const op = m[2];
      if (m[3] === undefined) {
        if (attr === "open") {
          if (node.open !== true && !node.hasAttribute("open")) return false;
        } else if (!node.hasAttribute(attr)) {
          return false;
        }
      } else {
        const val = m[3].replace(/^['"]|['"]$/g, "");
        const actual = node.getAttribute(attr);
        if (actual === null) return false;
        if (op === "*") {
          if (!actual.includes(val)) return false;
        } else if (op === "^") {
          if (!actual.startsWith(val)) return false;
        } else if (actual !== val) {
          return false;
        }
      }
      rest = rest.slice(m[0].length);
    } else {
      return false;
    }
  }
  return true;
}

function matchesSelectorChain(el, tokens, idx) {
  if (!el || !matchesCompound(el, tokens[idx])) return false;
  if (idx === 0) return true;
  if (tokens[idx - 1] === ">") {
    return matchesSelectorChain(el.parentElement, tokens, idx - 2);
  }
  for (let p = el.parentElement; p; p = p.parentElement) {
    if (matchesSelectorChain(p, tokens, idx - 1)) return true;
  }
  return false;
}

function selectorMatches(el, selector) {
  return selector.split(",").some((raw) => {
    const part = raw.trim();
    if (!part) return false;
    const tokens = part.replace(/\s*>\s*/g, " > ").split(/\s+/);
    return matchesSelectorChain(el, tokens, tokens.length - 1);
  });
}

function makeRealBundleEnv({ mode, onEval, onQuerySelector, url }) {
  const sent = [];
  let now = 0;
  let dialogCloseCount = 0;

  class Node {
    constructor() {
      this.parentElement = null;
      this.children = [];
      this.isConnected = true;
      this._textContent = "";
    }
    appendChild(child) {
      child.parentElement = this;
      this.children.push(child);
      return child;
    }
    insertBefore(child) {
      child.parentElement = this;
      this.children.push(child);
      return child;
    }
    getRootNode() { return document; }
  }
  class Element extends Node {
    constructor(localName = "div") {
      super();
      this.localName = localName;
      this.tagName = localName.toUpperCase();
      this.id = "";
      this.shadowRoot = null;
      this._attrs = new Map();
      this._classes = new Set();
      this.style = { cssText: "" };
      this.classList = {
        add: (...cs) => cs.forEach((c) => this._classes.add(c)),
        remove: (...cs) => cs.forEach((c) => this._classes.delete(c)),
        contains: (c) => this._classes.has(c),
      };
    }
    setAttribute(k, v) {
      if (k === "id") this.id = String(v);
      this._attrs.set(k, String(v));
    }
    getAttribute(k) {
      if (this._attrs.has(k)) return this._attrs.get(k);
      if (k === "id" && this.id !== "") return this.id;
      return null;
    }
    hasAttribute(k) { return this._attrs.has(k) || (k === "id" && this.id !== ""); }
    removeAttribute(k) { this._attrs.delete(k); }
    append(...ns) { for (const n of ns) this.appendChild(n); }
    prepend(...ns) { for (const n of ns) this.appendChild(n); }
    remove() { this.isConnected = false; }
    matches(sel) { return selectorMatches(this, sel); }
    closest(sel) {
      for (let n = this; n; n = n.parentElement) if (n.matches(sel)) return n;
      return null;
    }
    contains(other) {
      for (let n = other; n; n = n.parentElement) if (n === this) return true;
      return false;
    }
    querySelector(sel) { return this.querySelectorAll(sel)[0] ?? null; }
    querySelectorAll(sel) {
      const out = [];
      const walk = (n) => {
        for (const c of n.children) {
          if (c.matches(sel)) out.push(c);
          walk(c);
        }
      };
      walk(this);
      return out;
    }
    checkVisibility() { return this.isConnected; }
    getBoundingClientRect() {
      return this._rect ?? { left: 0, top: 0, right: 200, bottom: 100, width: 200, height: 100 };
    }
  }
  class HTMLElement extends Element {
    constructor(localName = "div") {
      super(localName);
      this._innerText = "";
      this.offsetParent = {};
    }
    click() {}
  }
  class HTMLInputElement extends HTMLElement {
    constructor() { super("input"); }
  }
  class HTMLStyleElement extends HTMLElement {
    constructor() { super("style"); }
  }
  class ShadowRoot {}

  Object.defineProperty(HTMLElement.prototype, "innerText", {
    configurable: true,
    get() { return this._innerText ?? ""; },
    set(v) { this._innerText = String(v); },
  });
  Object.defineProperty(Node.prototype, "textContent", {
    configurable: true,
    get() { return this._textContent ?? ""; },
    set(v) { this._textContent = String(v); },
  });

  const html = new HTMLElement("html");
  const head = new HTMLElement("head");
  const body = new HTMLElement("body");
  html.appendChild(head);
  html.appendChild(body);

  let rejectBtn = null;
  let banner = null;
  let extraBanner = null;
  if (mode === "cookieyes-hide" || mode === "cookieyes-click") {
    banner = new HTMLElement("div");
    banner.id = "cky-banner";
    banner.classList.add("cky-consent-container");
    banner.innerText = "We value your privacy";
    body.appendChild(banner);
    if (mode === "cookieyes-click") {
      rejectBtn = new HTMLElement("button");
      rejectBtn.setAttribute("data-cky-tag", "reject-button");
      rejectBtn.innerText = "Reject All";
      banner.appendChild(rejectBtn);
    }
  } else if (mode === "heuristic-readable") {
    banner = new HTMLElement("dialog");
    banner.id = "readable-cookie-banner";
    banner.open = true;
    banner._rect = { left: 0, top: 620, right: 200, bottom: 720, width: 200, height: 100 };
    banner.innerText = "We use cookies to improve your browsing experience. Manage cookie settings.";
    const acceptBtn = new HTMLElement("button");
    acceptBtn.innerText = "Accept all";
    banner.appendChild(acceptBtn);
    body.appendChild(banner);
  } else if (mode === "wbd-ltp") {
    body.classList.add("is-NoScroll");
    banner = new HTMLElement("dialog");
    banner.id = "ltp-dialog";
    banner.open = true;
    banner.setAttribute("open", "");
    banner.close = () => {
      dialogCloseCount += 1;
      banner.open = false;
      banner.removeAttribute("open");
    };
    body.appendChild(banner);
  } else if (mode === "borlabs") {
    banner = new HTMLElement("div");
    banner.id = "BorlabsCookieBox";
    banner.classList.add("_brlbs-block-content", "_brlbs-bar-wrap");
    banner.innerText = "Borlabs Cookie";
    body.appendChild(banner);
  } else if (mode === "uniconsent") {
    banner = new HTMLElement("div");
    banner.classList.add("unic");
    const box = new HTMLElement("div");
    box.classList.add("unic-box");
    const manageBtn = new HTMLElement("button");
    manageBtn.textContent = "Manage Options";
    manageBtn.innerText = "Manage Options";
    box.appendChild(manageBtn);
    banner.appendChild(box);
    body.appendChild(banner);
  } else if (mode === "evidon") {
    banner = new HTMLElement("div");
    banner.id = "_evidon_banner";
    rejectBtn = new HTMLElement("button");
    rejectBtn.id = "_evidon-decline-button";
    rejectBtn.innerText = "Decline";
    banner.appendChild(rejectBtn);
    body.appendChild(banner);
  } else if (mode === "multi-cmp") {
    banner = new HTMLElement("div");
    banner.id = "cky-banner";
    banner.classList.add("cky-consent-container");
    rejectBtn = new HTMLElement("button");
    rejectBtn.setAttribute("data-cky-tag", "reject-button");
    rejectBtn.innerText = "Reject All";
    banner.appendChild(rejectBtn);
    body.appendChild(banner);
    extraBanner = new HTMLElement("div");
    extraBanner.id = "moove_gdpr_cookie_info_bar";
    // Starts hidden so CMP #1 (cookieyes) wins first, then Moove popup appears after.
    extraBanner.classList.add("moove-gdpr-info-bar-hidden");
    body.appendChild(extraBanner);
  } else if (mode === "uniconsent-full") {
    banner = new HTMLElement("div");
    banner.classList.add("unic");
    const box = new HTMLElement("div");
    box.classList.add("unic-box");
    const manageBtn1 = new HTMLElement("button");
    manageBtn1.textContent = "Manage Options";
    manageBtn1.innerText = "Manage Options";
    const manageBtn2 = new HTMLElement("button");
    manageBtn2.textContent = "Manage Options";
    manageBtn2.innerText = "Manage Options";
    const checkbox = new HTMLInputElement();
    checkbox.setAttribute("type", "checkbox");
    checkbox.checked = true;
    const confirmBtn = new HTMLElement("button");
    confirmBtn.textContent = "Confirm Choices";
    confirmBtn.innerText = "Confirm Choices";
    box.appendChild(manageBtn1);
    box.appendChild(manageBtn2);
    box.appendChild(checkbox);
    box.appendChild(confirmBtn);
    banner.appendChild(box);
    body.appendChild(banner);
  } else if (mode === "klaro") {
    banner = new HTMLElement("div");
    banner.classList.add("klaro");
    const notice = new HTMLElement("div");
    notice.classList.add("cookie-notice");
    rejectBtn = new HTMLElement("button");
    rejectBtn.classList.add("cn-decline");
    rejectBtn.innerText = "Decline";
    notice.appendChild(rejectBtn);
    banner.appendChild(notice);
    body.appendChild(banner);
  } else if (mode === "heuristic-two-prompts") {
    banner = new HTMLElement("dialog");
    banner.id = "prompt-one";
    banner.open = true;
    banner._rect = { left: 0, top: 620, right: 200, bottom: 720, width: 200, height: 100 };
    banner.innerText = "We use cookies to improve your browsing experience. Manage cookie settings.";
    const acceptBtn1 = new HTMLElement("button");
    acceptBtn1.innerText = "Accept all";
    banner.appendChild(acceptBtn1);
    body.appendChild(banner);
    extraBanner = new HTMLElement("dialog");
    extraBanner.id = "prompt-two";
    extraBanner.open = true;
    extraBanner._rect = { left: 220, top: 620, right: 420, bottom: 720, width: 200, height: 100 };
    extraBanner.innerText = "We use cookies to personalize content. Manage cookie preferences.";
    const acceptBtn2 = new HTMLElement("button");
    acceptBtn2.innerText = "Accept all";
    extraBanner.appendChild(acceptBtn2);
  } else if (mode === "wix") {
    banner = new HTMLElement("div");
    banner.setAttribute("data-hook", "ccsu-banner-wrapper");
    banner.innerText = "Wix Cookie Banner";
    body.appendChild(banner);
  } else if (mode === "trustarc-top") {
    banner = new HTMLElement("div");
    banner.id = "truste-consent-track";
    rejectBtn = new HTMLElement("button");
    rejectBtn.id = "truste-show-consent";
    rejectBtn.innerText = "Cookie Settings";
    banner.appendChild(rejectBtn);
    body.appendChild(banner);
  } else if (mode === "amazon") {
    banner = new HTMLElement("div");
    banner.id = "sp-cc-wrapper";
    rejectBtn = new HTMLElement("a");
    rejectBtn.id = "sp-cc-rejectall-link";
    rejectBtn.innerText = "Reject all";
    banner.appendChild(rejectBtn);
    body.appendChild(banner);
  } else if (mode === "sourcepoint") {
    banner = new HTMLElement("div");
    banner.id = "sp_message_container_123";
    rejectBtn = new HTMLElement("button");
    rejectBtn.classList.add("sp_choice_type_12");
    rejectBtn.innerText = "Manage Options";
    banner.appendChild(rejectBtn);
    body.appendChild(banner);
  } else if (mode === "sourcepoint-top") {
    html.classList.add("sp-message-open");
    banner = new HTMLElement("div");
    banner.id = "sp_message_container_999";
    banner.innerText = "Sourcepoint top banner";
    body.appendChild(banner);
  } else if (mode === "sourcepoint-manager") {
    banner = new HTMLElement("div");
    banner.id = "sp_message_container_789";
    const modal = new HTMLElement("div");
    modal.classList.add("type-modal");
    rejectBtn = new HTMLElement("button");
    rejectBtn.classList.add("sp_choice_type_REJECT_ALL");
    rejectBtn.innerText = "Reject All";
    const saveBtn = new HTMLElement("button");
    saveBtn.classList.add("sp_choice_type_SAVE_AND_EXIT");
    saveBtn.innerText = "Save & Exit";
    modal.appendChild(rejectBtn);
    modal.appendChild(saveBtn);
    banner.appendChild(modal);
    body.appendChild(banner);
    // Detached .ccpa-stack switch toggled by SourcePoint's unawaited waitForThenClick.
    extraBanner = new HTMLElement("div");
    extraBanner.classList.add("ccpa-stack");
    const pmSwitch = new HTMLElement("div");
    pmSwitch.classList.add("pm-switch");
    pmSwitch.setAttribute("aria-checked", "true");
    const slider = new HTMLElement("span");
    slider.classList.add("slider");
    pmSwitch.appendChild(slider);
    extraBanner.appendChild(pmSwitch);
  } else if (mode === "trustarc-top-shortcut") {
    banner = new HTMLElement("div");
    banner.id = "truste-consent-track";
    rejectBtn = new HTMLElement("button");
    rejectBtn.id = "truste-consent-required";
    rejectBtn.innerText = "Reject All";
    banner.appendChild(rejectBtn);
    body.appendChild(banner);
  }

  const document = {
    documentElement: html,
    head,
    body,
    cookie: "",
    readyState: "complete",
    addEventListener() {},
    removeEventListener() {},
    createElement: (tag) => (tag === "style" ? new HTMLStyleElement() : new HTMLElement(tag)),
    getElementsByTagName: (tag) => (tag === "head" ? [head] : []),
    querySelector: (sel) => document.querySelectorAll(sel)[0] ?? null,
    querySelectorAll: (sel) => {
      onQuerySelector?.(sel);
      return (html.matches(sel) ? [html] : []).concat(html.querySelectorAll(sel));
    },
    evaluate: () => ({ iterateNext: () => null }),
    elementFromPoint: () => null,
    createTreeWalker: (root, _what, filter) => {
      const list = [];
      const walk = (n) => {
        for (const c of n.children) {
          list.push(c);
          walk(c);
        }
      };
      walk(root);
      let idx = 0;
      return {
        nextNode() {
          while (idx < list.length) {
            const n = list[idx++];
            const res = filter.acceptNode(n);
            if (res === 1 || res === 2) return n;
          }
          return null;
        },
      };
    },
  };

  const parsedUrl = new URL(url ?? "https://e2e.example/page");
  const sandbox = {
    console,
    crypto: globalThis.crypto,
    structuredClone: globalThis.structuredClone,
    URL: globalThis.URL,
    Element,
    HTMLElement,
    HTMLInputElement,
    HTMLStyleElement,
    Node,
    ShadowRoot,
    XPathResult: { ANY_TYPE: 0 },
    NodeFilter: { SHOW_ELEMENT: 1, FILTER_ACCEPT: 1, FILTER_REJECT: 2, FILTER_SKIP: 3 },
    MutationObserver: class { observe() {} disconnect() {} },
    CSS: { escape: (s) => s },
    performance: { now: () => now },
    location: {
      href: parsedUrl.href,
      hostname: parsedUrl.hostname,
      pathname: parsedUrl.pathname,
      search: parsedUrl.search,
    },
    innerWidth: 1280,
    innerHeight: 720,
    getComputedStyle: (el) => ({
      position:
        el?._position ??
        (el?.localName === "button" || el?.localName === "a" || el?.localName === "input"
          ? "static"
          : "fixed"),
      display: "block",
    }),
    document,
    setTimeout: (fn, ms) => {
      const delay = ms >= 2000 ? ms : Math.min(ms || 0, 10);
      const t = global.setTimeout(fn, delay);
      t.unref?.();
      return t;
    },
    clearTimeout: (id) => global.clearTimeout(id),
  };
  sandbox.window = sandbox;
  sandbox.top = sandbox;
  let api = null;
  sandbox.__bind = (raw) => {
    const msg = JSON.parse(raw);
    sent.push(msg);
    if (msg.kind === "eval") {
      if (onEval) {
        onEval(msg, api);
      } else {
        queueMicrotask(() => api?.answer(msg.id, false));
      }
    }
  };

  vm.createContext(sandbox);
  vm.runInContext(bundleSrc, sandbox);
  api = vm.runInContext('globalThis[Symbol.for("goodfetch.consent")]', sandbox);

  const waitUntil = async (pred, label, timeoutMs = 2000) => {
    const start = Date.now();
    while (!pred()) {
      if (Date.now() - start > timeoutMs) {
        throw new Error(`timeout waiting for ${label}; sent=${JSON.stringify(sent)}`);
      }
      await new Promise((r) => global.setTimeout(r, 5));
    }
  };
  return {
    api,
    sent,
    waitUntil,
    banner,
    extraBanner,
    rejectBtn,
    html,
    body,
    dialogCloseCount: () => dialogCloseCount,
    removeBanner: () => {
      if (banner) {
        banner.isConnected = false;
        body.children = body.children.filter((c) => c !== banner);
      }
    },
    attachExtraBanner: () => {
      if (extraBanner && !body.children.includes(extraBanner)) {
        extraBanner.isConnected = true;
        body.appendChild(extraBanner);
      }
    },
    removeExtraBanner: () => {
      if (extraBanner) {
        extraBanner.isConnected = false;
        body.children = body.children.filter((c) => c !== extraBanner);
      }
    },
  };
}

const unhandledRejections = [];
process.on("unhandledRejection", (reason) => {
  unhandledRejections.push(String(reason));
});

function assertEq(actual, expected, label) {
  if (actual !== expected) {
    throw new Error(`${label}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
  }
}

let finished = false;
process.on("beforeExit", (code) => {
  if (!finished) {
    console.error(`REAL_BUNDLE_E2E_HARNESS exited prematurely before completing (code=${code})`);
    process.exit(1);
  }
});

(async () => {
  // E2E 1: real compact-rules.json `cookieyes` (non-cosmetic hide branch) — prehide(true) ->
  // hide(true) -> undoPrehide(false) -> autoconsentDone suppresses false Refused & waits ->
  // fast-release Pass 2 clears stranded appliedPrehide and emits truthful Outcome(Refused).
  {
    const e = makeRealBundleEnv({ mode: "cookieyes-hide" });
    assertEq(e.api.start("__bind", true, false, 1), "started", "e2e1 start");
    await e.waitUntil(() => e.sent.filter((m) => m.kind === "sheet").length >= 1, "e2e1 prehide");
    const s1 = e.sent.filter((m) => m.kind === "sheet")[0];
    assertEq(s1.text.includes("opacity: 0"), true, "e2e1 real cookieyes prehide opacity");
    e.api.answer(s1.id, true);

    await e.waitUntil(() => e.sent.filter((m) => m.kind === "sheet").length >= 3, "e2e1 hide + undoPrehide");
    const sheets = e.sent.filter((m) => m.kind === "sheet");
    assertEq(sheets[1].text.includes("display: none"), true, "e2e1 real cookieyes hide rule");
    assertEq(sheets[2].text.includes("opacity: 0"), false, "e2e1 undoPrehide drops opacity");
    e.api.answer(sheets[1].id, true);
    e.api.answer(sheets[2].id, false);
    await new Promise((r) => global.setTimeout(r, 80));

    assertEq(e.sent.some((m) => m.kind === "outcome"), false, "e2e1 blocked undoPrehide suppresses false Refused");
    assertEq(e.sent.some((m) => m.kind === "settled"), false, "e2e1 waits for control transition");

    assertEq(e.api.setControl(false, 2), "unchanged", "e2e1 fast-release starts Pass 2");
    await e.waitUntil(() => e.sent.filter((m) => m.kind === "sheet").length >= 4, "e2e1 Pass 2 clear sheet");
    const s4 = e.sent.filter((m) => m.kind === "sheet")[3];
    assertEq(s4.text.includes("opacity: 0"), false, "e2e1 Pass 2 clears stranded prehide");
    // Answer all subsequent sheets in Pass 2 with true so Pass 2 finishes cleanly.
    const answeredIds = new Set([s1.id, sheets[1].id, sheets[2].id]);
    const pump = setInterval(() => {
      for (const m of e.sent) {
        if (m.kind === "sheet" && !answeredIds.has(m.id)) {
          answeredIds.add(m.id);
          e.api.answer(m.id, true);
        }
      }
    }, 5);
    try {
      await e.waitUntil(
        () => e.sent.some((m) => m.kind === "outcome" && m.action === "refused" && m.rule === "cookieyes")
          && e.sent.some((m) => m.kind === "settled"),
        "e2e1 Pass 2 truthful Outcome(Refused) + settled",
      );
    } finally {
      clearInterval(pump);
    }
  }

  // E2E 2: real compact-rules.json `cookieyes` (click branch) — prehide(true) -> real AutoConsent
  // clicks reject button -> clickNow unprehide Sheet("") answers false -> 0 clicks emitted ->
  // setControl(true) emits Sheet("") strictly before Settled -> release clicks & refuses.
  {
    const e = makeRealBundleEnv({ mode: "cookieyes-click" });
    assertEq(e.api.start("__bind", true, false, 1), "started", "e2e2 start");
    await e.waitUntil(() => e.sent.filter((m) => m.kind === "sheet").length >= 1, "e2e2 prehide");
    const s1 = e.sent.filter((m) => m.kind === "sheet")[0];
    e.api.answer(s1.id, true);

    await e.waitUntil(() => e.sent.filter((m) => m.kind === "sheet").length >= 2, "e2e2 clickNow unprehide");
    const s2 = e.sent.filter((m) => m.kind === "sheet")[1];
    assertEq(s2.text, "", "e2e2 clickNow sends empty unprehide sheet");
    assertEq(e.sent.some((m) => m.kind === "click"), false, "e2e2 no click before unprehide resolves");
    e.api.answer(s2.id, false);
    // Real AutoConsent calls undoPrehide() after failed optOut; answer that sheet false too so
    // optOutResult's settlePending() finishes and enters pausedPendingControl with stranded prehide.
    await e.waitUntil(() => e.sent.filter((m) => m.kind === "sheet").length >= 3, "e2e2 post-optOut undoPrehide");
    const s3 = e.sent.filter((m) => m.kind === "sheet")[2];
    e.api.answer(s3.id, false);
    await new Promise((r) => global.setTimeout(r, 40));

    assertEq(e.sent.filter((m) => m.kind === "click").length, 0, "e2e2 blocked unprehide emits 0 clicks");
    assertEq(e.sent.some((m) => m.kind === "outcome"), false, "e2e2 no false outcome on blocked unprehide");
    assertEq(e.sent.some((m) => m.kind === "settled"), false, "e2e2 waits for control transition");

    assertEq(e.api.setControl(true, 2), "paused", "e2e2 setControl(true)");
    const postIdx = e.sent.findIndex((m) => m.id === s3.id) + 1;
    const clearIdx = e.sent.findIndex((m, i) => i >= postIdx && m.kind === "sheet" && m.text === "");
    const settledIdx = e.sent.findIndex((m) => m.kind === "settled");
    if (clearIdx < 0 || settledIdx < 0 || clearIdx >= settledIdx) {
      throw new Error(`e2e2 expected Sheet("") before Settled: clearIdx=${clearIdx} settledIdx=${settledIdx} sent=${JSON.stringify(e.sent)}`);
    }
    e.api.answer(e.sent[clearIdx].id, true);
    assertEq(e.api.setControl(false, 3), "resumed", "e2e2 setControl(false) starts Pass 2");
    const answeredIds = new Set([s1.id, s2.id, s3.id, e.sent[clearIdx].id]);
    const pump = setInterval(() => {
      for (const m of e.sent) {
        if ((m.kind === "sheet" || m.kind === "click") && !answeredIds.has(m.id)) {
          answeredIds.add(m.id);
          e.api.answer(m.id, true);
        }
      }
    }, 5);
    try {
      await e.waitUntil(
        () => e.sent.some((m) => m.kind === "click")
          && e.sent.some((m) => m.kind === "outcome" && m.action === "refused" && m.rule === "cookieyes"),
        "e2e2 Pass 2 clicks reject & emits Outcome(Refused)",
      );
    } finally {
      clearInterval(pump);
    }
  }

  // E2E 3: real heuristics.cjs.js readable prompt — blocked hide + setControl(true)+setControl(false)
  // suppresses false Outcome(Hidden), rolls back synced, re-sends identical CSS in Pass 2, and
  // emits Outcome(Hidden) + settled only once Pass 2's sheet is applied.
  {
    const e = makeRealBundleEnv({ mode: "heuristic-readable" });
    assertEq(e.api.start("__bind", true, false, 1), "started", "e2e3 start");
    await e.waitUntil(() => e.sent.filter((m) => m.kind === "sheet").length >= 1, "e2e3 heuristic readable hide");
    const s1 = e.sent.filter((m) => m.kind === "sheet")[0];
    assertEq(s1.text.includes("#readable-cookie-banner"), true, "e2e3 real heuristic selector");
    assertEq(e.api.setControl(true, 2), "paused", "e2e3 setControl(true)");
    assertEq(e.api.setControl(false, 3), "resumed", "e2e3 setControl(false) queues retry");
    e.api.answer(s1.id, false);
    await e.waitUntil(() => e.sent.filter((m) => m.kind === "sheet").length >= 2, "e2e3 Pass 2 re-sends hide sheet");
    const sheets = e.sent.filter((m) => m.kind === "sheet");
    assertEq(sheets[1].text, s1.text, "e2e3 Pass 2 re-sends identical readable hide CSS");
    assertEq(
      e.sent.some((m) => m.kind === "outcome" && m.action === "hidden"),
      false,
      "e2e3 must not emit Outcome(Hidden) before Pass 2 sheet succeeds",
    );
    assertEq(e.sent.some((m) => m.kind === "settled"), false, "e2e3 must not settle before Pass 2 succeeds");
    e.api.answer(sheets[1].id, true);
    await e.waitUntil(
      () => e.sent.some((m) => m.kind === "outcome" && m.action === "hidden" && m.rule === "heuristic")
        && e.sent.some((m) => m.kind === "settled"),
      "e2e3 Pass 2 emits truthful Outcome(Hidden) + settled",
    );
  }

  // E2E 4 (B1 real-bundle): (a) wbd-legal-terms EVAL_WBD_LTP_CLOSE blocked under controlHeld,
  // (b) borlabs waitFor + if-without-else blocked under resumePassPending, and
  // (c) cookieyes clickNow re-checks resumePassPending after awaiting unprehide().
  {
    // 4a: wbd-legal-terms isolated eval must not close dialog under controlHeld, then closes in Pass 2.
    const e = makeRealBundleEnv({ mode: "wbd-ltp" });
    assertEq(e.api.start("__bind", true, false, 1), "started", "e2e4a start");
    assertEq(e.api.setControl(true, 2), "paused", "e2e4a setControl(true)");
    await new Promise((r) => global.setTimeout(r, 120));
    assertEq(e.dialogCloseCount(), 0, "e2e4a EVAL_WBD_LTP_CLOSE must not run under controlHeld");
    assertEq(e.body.classList.contains("is-NoScroll"), true, "e2e4a removeClass must not run under controlHeld");
    assertEq(e.sent.some((m) => m.kind === "outcome"), false, "e2e4a 0 outcomes under controlHeld");
    assertEq(e.api.setControl(false, 3), "resumed", "e2e4a release starts Pass 2");
    await e.waitUntil(
      () => e.dialogCloseCount() === 1
        && e.sent.some((m) => m.kind === "outcome" && m.action === "hidden" && m.rule === "wbd-legal-terms"),
      "e2e4a Pass 2 runs EVAL_WBD_LTP_CLOSE and emits Outcome(Hidden)",
    );

    // 4b: borlabs waitFor + if-without-else while resumePassPending must NOT emit false Refused
    //     or wipe resumePassPending; wait until borlabs actually enters optOut() step 1
    //     (waitForElement on .brlbs-btn-accept-only-essential, so vendorActing && inOptOut are
    //     both true with 0 paused flags) before taking & releasing control, and remove the
    //     banner before Pass 2 so Pass 1 would fail if it leaked Outcome(Refused).
    let borlabsEnteredOptOut = false;
    const e2 = makeRealBundleEnv({
      mode: "borlabs",
      onQuerySelector: (sel) => {
        if (typeof sel === "string" && sel.includes(".brlbs-btn-accept-only-essential")) {
          borlabsEnteredOptOut = true;
        }
      },
    });
    assertEq(e2.api.start("__bind", true, false, 1), "started", "e2e4b start");
    await e2.waitUntil(() => e2.sent.some((m) => m.kind === "sheet"), "e2e4b borlabs prehide sheet");
    const pre = e2.sent.find((m) => m.kind === "sheet");
    e2.api.answer(pre.id, true);
    await e2.waitUntil(() => borlabsEnteredOptOut, "e2e4b borlabs entered optOut waitFor");
    // borlabs is now inside its optional waitFor step (vendorActing === true, inOptOut === true,
    // 0 paused flags yet).
    assertEq(e2.api.setControl(true, 2), "paused", "e2e4b setControl(true) during borlabs waitFor");
    assertEq(e2.api.setControl(false, 3), "resumed", "e2e4b fast release sets resumePassPending");
    e2.removeBanner();
    const answeredIds = new Set([pre.id]);
    const pump = setInterval(() => {
      for (const m of e2.sent) {
        if (m.kind === "sheet" && !answeredIds.has(m.id)) {
          answeredIds.add(m.id);
          e2.api.answer(m.id, true);
        }
      }
    }, 5);
    try {
      await e2.waitUntil(
        () => e2.sent.some((m) => m.kind === "settled"),
        "e2e4b Pass 2 completes and settles",
      );
      await new Promise((r) => global.setTimeout(r, 80));
      const refused = e2.sent.filter((m) => m.kind === "outcome" && m.action === "refused");
      assertEq(refused.length, 0, "e2e4b Pass 1 suppressed and Pass 2 saw removed banner (0 Refused)");
    } finally {
      clearInterval(pump);
    }

    // 4c: cookieyes clickNow re-checks resumePassPending right after unprehide() resolves true.
    const e3 = makeRealBundleEnv({ mode: "cookieyes-click" });
    assertEq(e3.api.start("__bind", true, false, 1), "started", "e2e4c start");
    await e3.waitUntil(() => e3.sent.filter((m) => m.kind === "sheet").length >= 1, "e2e4c prehide");
    const s1 = e3.sent.filter((m) => m.kind === "sheet")[0];
    e3.api.answer(s1.id, true);
    await e3.waitUntil(() => e3.sent.filter((m) => m.kind === "sheet").length >= 2, "e2e4c clickNow unprehide");
    const s2 = e3.sent.filter((m) => m.kind === "sheet")[1];
    assertEq(e3.api.setControl(true, 2), "paused", "e2e4c setControl(true) while unprehide in flight");
    assertEq(e3.api.setControl(false, 3), "resumed", "e2e4c release sets resumePassPending");
    e3.removeBanner();
    e3.api.answer(s2.id, true);
    const answeredIds3 = new Set([s1.id, s2.id]);
    const pump3 = setInterval(() => {
      for (const m of e3.sent) {
        if (m.kind === "sheet" && !answeredIds3.has(m.id)) {
          answeredIds3.add(m.id);
          e3.api.answer(m.id, true);
        }
      }
    }, 5);
    try {
      await e3.waitUntil(() => e3.sent.some((m) => m.kind === "settled"), "e2e4c Pass 2 settles");
      assertEq(
        e3.sent.filter((m) => m.kind === "click").length,
        0,
        "e2e4c Pass 1 must emit 0 clicks after unprehide under resumePassPending",
      );
    } finally {
      clearInterval(pump3);
    }
  }

  // E2E 5 (B2 real-bundle): fast-release setControl(false) while ConsentManager detectCmp
  // main-world eval is in flight must NOT deadlock in pausedPendingControl.
  {
    let firstCmEval = null;
    let evalCount = 0;
    const e = makeRealBundleEnv({
      mode: "empty",
      onEval: (msg, api) => {
        if (msg.snippet === "EVAL_CONSENTMANAGER_1") {
          evalCount += 1;
          if (evalCount === 1) {
            firstCmEval = msg;
            return; // hold Pass 1's eval in flight!
          }
        }
        queueMicrotask(() => api?.answer(msg.id, false));
      },
    });
    assertEq(e.api.start("__bind", true, false, 1), "started", "e2e5 start");
    await e.waitUntil(() => firstCmEval !== null, "e2e5 Pass 1 EVAL_CONSENTMANAGER_1 in flight");
    assertEq(e.api.setControl(false, 2), "unchanged", "e2e5 fast-release while eval in flight");
    e.api.answer(firstCmEval.id, "paused");
    await e.waitUntil(() => e.sent.some((m) => m.kind === "settled"), "e2e5 Pass 2 completes and settles");
    assertEq(evalCount >= 2, true, "e2e5 Pass 2 re-ran detectCmp without deadlocking");
  }

  // E2E 6 (B4 real-bundle): superseded AutoConsent #1 must NOT leak into Pass 2 across
  // (a) ConsentManager EVAL_CONSENTMANAGER_3 (evalState.sendContentMessage),
  // (b) Uniconsent raw button.click() (HTMLElement.prototype.click), and
  // (c) Evidon raw hideElements(getStyleElement(), ...) (held stylesheet setter).
  {
    // 6a: ConsentManager popupFound under controlHeld -> release starts Pass 2 -> 0 EVAL_CONSENTMANAGER_3.
    let cm2Seen = false;
    let pass2Started = false;
    const e1 = makeRealBundleEnv({
      mode: "empty",
      onEval: (msg, api) => {
        if (msg.snippet === "EVAL_CONSENTMANAGER_1") {
          queueMicrotask(() => api?.answer(msg.id, !pass2Started));
        } else if (msg.snippet === "EVAL_CONSENTMANAGER_2") {
          cm2Seen = true;
          // Hold control before EVAL_CONSENTMANAGER_2 resolves true so popupFound fires under controlHeld!
          api.setControl(true, 2);
          queueMicrotask(() => api?.answer(msg.id, true));
        } else {
          queueMicrotask(() => api?.answer(msg.id, false));
        }
      },
    });
    assertEq(e1.api.start("__bind", true, false, 1), "started", "e2e6a start");
    await e1.waitUntil(() => cm2Seen && e1.sent.some((m) => m.kind === "settled"), "e2e6a popupFound under control");
    pass2Started = true;
    assertEq(e1.api.setControl(false, 3), "resumed", "e2e6a release starts Pass 2");
    await new Promise((r) => global.setTimeout(r, 150));
    const leakedCm3 = e1.sent.filter((m) => m.kind === "eval" && m.snippet === "EVAL_CONSENTMANAGER_3");
    assertEq(leakedCm3.length, 0, "e2e6a superseded ConsentManager must emit 0 EVAL_CONSENTMANAGER_3");

    // 6a-mid: ConsentManager already inside optOut() await wait(500) -> control take+release ->
    //         0 EVAL_CONSENTMANAGER_3 before Pass 2 runs.
    let cm2Answered = false;
    let pass2Active = false;
    const e1m = makeRealBundleEnv({
      mode: "empty",
      onEval: (msg, api) => {
        if (msg.snippet === "EVAL_CONSENTMANAGER_1") {
          queueMicrotask(() => api?.answer(msg.id, !pass2Active));
        } else if (msg.snippet === "EVAL_CONSENTMANAGER_2") {
          cm2Answered = true;
          queueMicrotask(() => api?.answer(msg.id, true));
        } else {
          queueMicrotask(() => api?.answer(msg.id, false));
        }
      },
    });
    assertEq(e1m.api.start("__bind", true, false, 1), "started", "e2e6a-mid start");
    await e1m.waitUntil(() => cm2Answered && e1m.sent.some((m) => m.kind === "detected"), "e2e6a-mid popupFound");
    pass2Active = true;
    assertEq(e1m.api.setControl(true, 2), "paused", "e2e6a-mid setControl(true) during optOut wait(500)");
    assertEq(e1m.api.setControl(false, 3), "resumed", "e2e6a-mid release queues Pass 2");
    await e1m.waitUntil(() => e1m.sent.some((m) => m.kind === "settled"), "e2e6a-mid Pass 2 settles");
    assertEq(
      e1m.sent.filter((m) => m.kind === "eval" && m.snippet === "EVAL_CONSENTMANAGER_3").length,
      0,
      "e2e6a-mid interrupted ConsentManager emits 0 EVAL_CONSENTMANAGER_3",
    );

    // 6b: Uniconsent popupFound under controlHeld -> release starts Pass 2 -> 0 leaked raw .click().
    const e2 = makeRealBundleEnv({ mode: "uniconsent" });
    assertEq(e2.api.start("__bind", true, false, 1), "started", "e2e6b start");
    assertEq(e2.api.setControl(true, 2), "paused", "e2e6b setControl(true) before popupFound");
    await e2.waitUntil(() => e2.sent.some((m) => m.kind === "settled"), "e2e6b settled under control");
    e2.removeBanner();
    assertEq(e2.api.setControl(false, 3), "resumed", "e2e6b release starts Pass 2 without banner");
    await new Promise((r) => global.setTimeout(r, 150));
    assertEq(
      e2.sent.filter((m) => m.kind === "click").length,
      0,
      "e2e6b superseded Uniconsent must emit 0 leaked clicks into Pass 2",
    );

    // 6c: Evidon click in flight -> setControl(true) -> answer click false -> Pass 2 starts ->
    //     0 leaked evidon-prefdiag-overlay hideElements sheets.
    const e3 = makeRealBundleEnv({ mode: "evidon" });
    assertEq(e3.api.start("__bind", true, false, 1), "started", "e2e6c start");
    await e3.waitUntil(() => e3.sent.some((m) => m.kind === "click"), "e2e6c Evidon decline click in flight");
    const evClick = e3.sent.find((m) => m.kind === "click");
    assertEq(e3.api.setControl(true, 2), "paused", "e2e6c setControl(true)");
    e3.removeBanner();
    e3.api.answer(evClick.id, false);
    await e3.waitUntil(() => e3.sent.some((m) => m.kind === "settled"), "e2e6c Pass 1 settled under control");
    assertEq(e3.api.setControl(false, 3), "resumed", "e2e6c Pass 2 starts");
    await new Promise((r) => global.setTimeout(r, 150));
    const evidonSheets = e3.sent.filter(
      (m) => m.kind === "sheet" && m.text.includes("evidon-prefdiag-overlay"),
    );
    assertEq(evidonSheets.length, 0, "e2e6c Evidon must emit 0 leaked hideElements sheets");
  }

  // E2E 7 (B5 real-bundle): multi-CMP detectPopups (cookieyes + Moove) where Moove popup appears
  // after cookieyes completes must NOT stick vendorActing=true permanently.
  {
    const e = makeRealBundleEnv({ mode: "multi-cmp" });
    assertEq(e.api.start("__bind", true, false, 1), "started", "e2e7 start");
    const answeredIds = new Set();
    const pump = setInterval(() => {
      for (const m of e.sent) {
        if ((m.kind === "sheet" || m.kind === "click") && !answeredIds.has(m.id)) {
          answeredIds.add(m.id);
          e.api.answer(m.id, true);
        }
      }
    }, 5);
    try {
      await e.waitUntil(
        () => e.sent.some((m) => m.kind === "outcome" && m.action === "refused" && m.rule === "cookieyes")
          && e.sent.some((m) => m.kind === "settled"),
        "e2e7 CMP #1 cookieyes completes",
      );
      // Now make CMP #2 (Moove) popup visible while detectPopups Promise.allSettled is still running!
      e.extraBanner.classList.remove("moove-gdpr-info-bar-hidden");
      await new Promise((r) => global.setTimeout(r, 120));
      // Remove cookieyes banner and verify restart() starts Pass 2 (proving vendorActing is NOT stuck).
      e.removeBanner();
      const outcomesBefore = e.sent.filter((m) => m.kind === "outcome").length;
      assertEq(e.api.restart(), "restarted", "e2e7 restart() after late second CMP popupFound");
      await e.waitUntil(
        () => e.sent.filter((m) => m.kind === "outcome").length > outcomesBefore,
        "e2e7 Pass 2 handles Moove (vendorActing was NOT stuck true by second popupFound)",
      );
    } finally {
      clearInterval(pump);
    }
  }

  // E2E 8 (B6 real-bundle): real heuristics readable hide() without prehide answering true while
  // controlHeld must send clearing Sheet("") before suppressing Outcome(Hidden), then Pass 2 hides cleanly.
  {
    const e = makeRealBundleEnv({ mode: "heuristic-readable" });
    assertEq(e.api.start("__bind", true, false, 1), "started", "e2e8 start");
    await e.waitUntil(() => e.sent.filter((m) => m.kind === "sheet").length >= 1, "e2e8 readable hide sheet");
    const s1 = e.sent.filter((m) => m.kind === "sheet")[0];
    assertEq(s1.text.includes("#readable-cookie-banner"), true, "e2e8 hide targets banner");
    assertEq(e.api.setControl(true, 2), "paused", "e2e8 setControl(true) without prehide");
    // Engine already applied s1 before control takeover and replies true.
    e.api.answer(s1.id, true);
    await e.waitUntil(() => e.sent.filter((m) => m.kind === "sheet").length >= 2, "e2e8 unhide clear sheet");
    const s2 = e.sent.filter((m) => m.kind === "sheet")[1];
    assertEq(s2.text, "", "e2e8 unhide sends empty clear sheet");
    e.api.answer(s2.id, true);
    await e.waitUntil(() => e.sent.some((m) => m.kind === "settled"), "e2e8 settles under control");
    assertEq(
      e.sent.some((m) => m.kind === "outcome" && m.action === "hidden"),
      false,
      "e2e8 suppresses false Outcome(Hidden) after unhide",
    );
    assertEq(e.api.setControl(false, 3), "resumed", "e2e8 release starts Pass 2");
    await e.waitUntil(() => e.sent.filter((m) => m.kind === "sheet").length >= 3, "e2e8 Pass 2 re-sends hide");
    const s3 = e.sent.filter((m) => m.kind === "sheet")[2];
    assertEq(s3.text, s1.text, "e2e8 Pass 2 re-sends identical hide CSS");
    e.api.answer(s3.id, true);
    await e.waitUntil(
      () => e.sent.some((m) => m.kind === "outcome" && m.action === "hidden" && m.rule === "heuristic"),
      "e2e8 Pass 2 emits truthful Outcome(Hidden)",
    );
  }

  // E2E 9 (R11 B1 real-bundle): pre-SET_CONTROL(true) `"paused"` replies must stop acting sites
  // across (a) wbd-legal-terms (popupFound/handlePopup/doOptOut/isolated eval), (b) Uniconsent
  // (popupFound/handlePopup/doOptOut/HTMLElement.prototype.click), and (c) Klaro
  // (proto.mainWorldEval/evaluate).
  {
    // 9a: wbd-legal-terms — earlier main-world eval returns "paused" before SET_CONTROL(true).
    let pass1Paused = true;
    const e1 = makeRealBundleEnv({
      mode: "wbd-ltp",
      onEval: (msg, api) => {
        if (pass1Paused && msg.snippet === "EVAL_CONSENTMANAGER_1") {
          queueMicrotask(() => api?.answer(msg.id, "paused"));
          return;
        }
        queueMicrotask(() => api?.answer(msg.id, false));
      },
    });
    assertEq(e1.api.start("__bind", true, false, 1), "started", "e2e9a start");
    await new Promise((r) => global.setTimeout(r, 120));
    assertEq(e1.dialogCloseCount(), 0, "e2e9a wbd-legal-terms must not close dialog after pre-SET_CONTROL paused eval");
    assertEq(e1.body.classList.contains("is-NoScroll"), true, "e2e9a removeClass must not run after pre-SET_CONTROL paused eval");
    assertEq(e1.sent.some((m) => m.kind === "outcome"), false, "e2e9a 0 outcomes while paused");
    assertEq(e1.sent.some((m) => m.kind === "settled"), false, "e2e9a waits for control transition");
    pass1Paused = false;
    assertEq(e1.api.setControl(false, 2), "unchanged", "e2e9a fast-release starts Pass 2");
    await e1.waitUntil(
      () => e1.dialogCloseCount() === 1
        && e1.sent.some((m) => m.kind === "outcome" && m.action === "hidden" && m.rule === "wbd-legal-terms"),
      "e2e9a Pass 2 closes dialog and emits Outcome(Hidden)",
    );

    // 9b: Uniconsent — (i) pre-popupFound "paused" eval blocks all raw clicks, and (ii) in-optOut
    //     pausedByControl (held main-world eval replying "paused" while click #1 is in flight,
    //     with clickPaused === false) stops subsequent queued HTMLElement.prototype.click calls.
    let uniPaused = true;
    const e2 = makeRealBundleEnv({
      mode: "uniconsent-full",
      onEval: (msg, api) => {
        if (uniPaused && msg.snippet === "EVAL_CONSENTMANAGER_1") {
          queueMicrotask(() => api?.answer(msg.id, "paused"));
          return;
        }
        queueMicrotask(() => api?.answer(msg.id, false));
      },
    });
    assertEq(e2.api.start("__bind", true, false, 1), "started", "e2e9b start");
    await new Promise((r) => global.setTimeout(r, 120));
    assertEq(e2.sent.filter((m) => m.kind === "click").length, 0, "e2e9b Uniconsent emits 0 clicks after pre-SET_CONTROL paused eval");
    assertEq(e2.sent.some((m) => m.kind === "outcome"), false, "e2e9b 0 outcomes while paused");
    assertEq(e2.sent.some((m) => m.kind === "settled"), false, "e2e9b waits for control transition");

    // 9b-ii: Uniconsent queued raw HTMLElement.prototype.click stopped when pausedByControl is set
    //        by a held main-world eval replying "paused" while click #1 is in flight (clickPaused === false).
    let heldCmEval = null;
    const e2q = makeRealBundleEnv({
      mode: "uniconsent-full",
      onEval: (msg, api) => {
        if (heldCmEval === null && msg.snippet === "EVAL_CONSENTMANAGER_1") {
          heldCmEval = msg;
          return;
        }
        queueMicrotask(() => api?.answer(msg.id, false));
      },
    });
    const ans9bq = new Set();
    const pump9bq = setInterval(() => {
      for (const m of e2q.sent) {
        if (m.kind === "sheet" && !ans9bq.has(m.id)) {
          ans9bq.add(m.id);
          e2q.api.answer(m.id, true);
        }
      }
    }, 5);
    try {
      assertEq(e2q.api.start("__bind", true, false, 1), "started", "e2e9b-ii start");
      await e2q.waitUntil(
        () => heldCmEval !== null && e2q.sent.some((m) => m.kind === "click"),
        "e2e9b-ii Uniconsent click #1 in flight alongside held eval",
      );
      const c1 = e2q.sent.find((m) => m.kind === "click");
      // Mark pass paused via eval("paused") before click #1 resolves true (no SET_CONTROL(true)!).
      e2q.api.answer(heldCmEval.id, "paused");
      await new Promise((r) => global.setTimeout(r, 20));
      e2q.api.answer(c1.id, true);
      await new Promise((r) => global.setTimeout(r, 120));
      assertEq(
        e2q.sent.filter((m) => m.kind === "click").length,
        1,
        "e2e9b-ii queued Uniconsent raw clicks must not fire after pausedByControl",
      );
      assertEq(e2q.sent.some((m) => m.kind === "outcome"), false, "e2e9b-ii 0 false outcomes");
    } finally {
      clearInterval(pump9bq);
    }

    // 9c: Klaro — EVAL_KLARO_TRY_API_OPT_OUT returns "paused" before SET_CONTROL(true) ->
    //     0 clicks, 0 follow-up EVAL_KLARO_OPEN_POPUP, 0 outcomes; release completes in Pass 2.
    let klaroTryCount = 0;
    const e3 = makeRealBundleEnv({
      mode: "klaro",
      onEval: (msg, api) => {
        if (msg.snippet === "EVAL_KLARO_TRY_API_OPT_OUT") {
          klaroTryCount += 1;
          queueMicrotask(() => api?.answer(msg.id, klaroTryCount === 1 ? "paused" : true));
          return;
        }
        queueMicrotask(() => api?.answer(msg.id, false));
      },
    });
    assertEq(e3.api.start("__bind", true, false, 1), "started", "e2e9c start");
    const answered9c = new Set();
    const pump9c = setInterval(() => {
      for (const m of e3.sent) {
        if (m.kind === "sheet" && !answered9c.has(m.id)) {
          answered9c.add(m.id);
          e3.api.answer(m.id, true);
        }
      }
    }, 5);
    try {
      await e3.waitUntil(() => klaroTryCount >= 1, "e2e9c Klaro EVAL_KLARO_TRY_API_OPT_OUT sent");
      await new Promise((r) => global.setTimeout(r, 120));
      assertEq(
        e3.sent.filter((m) => m.kind === "eval" && m.snippet === "EVAL_KLARO_OPEN_POPUP").length,
        0,
        "e2e9c Klaro must NOT emit EVAL_KLARO_OPEN_POPUP after pre-SET_CONTROL paused eval",
      );
      assertEq(e3.sent.filter((m) => m.kind === "click").length, 0, "e2e9c Klaro emits 0 clicks after paused eval");
      assertEq(e3.sent.some((m) => m.kind === "outcome"), false, "e2e9c 0 outcomes while paused");
      assertEq(e3.sent.some((m) => m.kind === "settled"), false, "e2e9c waits for control transition");
      assertEq(e3.api.setControl(false, 2), "unchanged", "e2e9c fast-release starts Pass 2");
      await e3.waitUntil(
        () => e3.sent.some((m) => m.kind === "outcome" && m.action === "refused" && m.rule === "Klaro")
          && e3.sent.some((m) => m.kind === "settled"),
        "e2e9c Pass 2 completes Klaro refusal and settles",
      );
    } finally {
      clearInterval(pump9c);
    }
  }

  // E2E 10 (R11 B2 real-bundle): Pass 1 hides #prompt-one -> SPA restart() -> Pass 2
  // hidePrompt(#prompt-two) interrupted by setControl(true) while real engine (consent.rs:1389)
  // rejects non-empty sheets under control -> #prompt-two is NOT left display:none under control
  // or after release, and #prompt-one is restored on release.
  {
    const e = makeRealBundleEnv({ mode: "heuristic-two-prompts" });
    let engineControlHeld = false;
    let activeSheet = "";
    const answered10 = new Set();
    const applyEngineSheet = (m) => {
      answered10.add(m.id);
      const isClear = m.text.trim() === "";
      const allowed = isClear || !engineControlHeld;
      if (allowed) activeSheet = m.text;
      e.api.answer(m.id, allowed);
    };
    assertEq(e.api.start("__bind", true, false, 1), "started", "e2e10 start");
    await e.waitUntil(() => e.sent.filter((m) => m.kind === "sheet").length >= 1, "e2e10 Pass 1 hide #prompt-one");
    const s1 = e.sent.filter((m) => m.kind === "sheet")[0];
    assertEq(s1.text.includes("#prompt-one"), true, "e2e10 s1 hides #prompt-one");
    applyEngineSheet(s1);
    await e.waitUntil(
      () => e.sent.some((m) => m.kind === "outcome" && m.action === "hidden")
        && e.sent.some((m) => m.kind === "settled"),
      "e2e10 Pass 1 commits #prompt-one",
    );
    assertEq(activeSheet.includes("#prompt-one"), true, "e2e10 activeSheet has #prompt-one");

    // SPA route change adds #prompt-two and calls restart().
    e.attachExtraBanner();
    assertEq(e.api.restart(), "restarted", "e2e10 SPA restart");
    await e.waitUntil(() => e.sent.filter((m) => m.kind === "sheet").length >= 2, "e2e10 Pass 2 hide #prompt-two");
    const s2 = e.sent.filter((m) => m.kind === "sheet")[1];
    assertEq(s2.text.includes("#prompt-one") && s2.text.includes("#prompt-two"), true, "e2e10 s2 carries both prompts");

    // Engine applied s2 just before control takeover, then person takes control before s2 reply reaches JS.
    activeSheet = s2.text;
    engineControlHeld = true;
    assertEq(e.api.setControl(true, 2), "paused", "e2e10 setControl(true) while s2 reply in flight");
    answered10.add(s2.id);
    e.api.answer(s2.id, true);

    const pump10 = setInterval(() => {
      for (const m of e.sent) {
        if (m.kind === "sheet" && !answered10.has(m.id)) {
          applyEngineSheet(m);
        }
      }
    }, 5);
    try {
      await e.waitUntil(
        () => !activeSheet.includes("#prompt-two"),
        "e2e10 under control: unhide sends Sheet(\"\") clearing #prompt-two",
      );
      assertEq(activeSheet, "", "e2e10 activeSheet cleared to empty under control");
      assertEq(
        e.sent.filter((m) => m.kind === "outcome" && m.action === "hidden").length,
        1,
        "e2e10 no false Outcome(Hidden) for #prompt-two under control",
      );

      // User dismissed #prompt-two during control; release restores #prompt-one without #prompt-two.
      e.removeExtraBanner();
      engineControlHeld = false;
      assertEq(e.api.setControl(false, 3), "resumed", "e2e10 release starts Pass 3");
      await e.waitUntil(
        () => activeSheet.includes("#prompt-one"),
        "e2e10 Pass 3 reconciles and restores #prompt-one on release",
      );
      assertEq(activeSheet.includes("#prompt-two"), false, "e2e10 #prompt-two stays absent after release");
      assertEq(activeSheet.includes("#prompt-one"), true, "e2e10 #prompt-one restored on release");
    } finally {
      clearInterval(pump10);
    }
  }

  // E2E 11 (R11 B3 real-bundle): vendor hiding rules (wix hide + TrustArc-top hideElements)
  // interrupted by setControl(true) AND fast-release resumePassPending when hasPrehideState() === false
  // must roll back pass-owned hiding CSS rather than leaving banners silently display:none.
  {
    // 11a: wix (no prehide) interrupted by setControl(true) after s1 applied on engine.
    const e1 = makeRealBundleEnv({ mode: "wix" });
    let ctrl11a = false;
    let sheet11a = "";
    const ans11a = new Set();
    const apply11a = (m) => {
      ans11a.add(m.id);
      const ok = m.text.trim() === "" || !ctrl11a;
      if (ok) sheet11a = m.text;
      e1.api.answer(m.id, ok);
    };
    assertEq(e1.api.start("__bind", true, false, 1), "started", "e2e11a start");
    await e1.waitUntil(() => e1.sent.some((m) => m.kind === "sheet"), "e2e11a wix hide sheet");
    const w1 = e1.sent.find((m) => m.kind === "sheet");
    assertEq(w1.text.includes("ccsu-banner-wrapper"), true, "e2e11a wix targets banner");
    sheet11a = w1.text;
    ctrl11a = true;
    assertEq(e1.api.setControl(true, 2), "paused", "e2e11a setControl(true)");
    ans11a.add(w1.id);
    e1.api.answer(w1.id, true);
    const pump11a = setInterval(() => {
      for (const m of e1.sent) {
        if (m.kind === "sheet" && !ans11a.has(m.id)) apply11a(m);
      }
    }, 5);
    try {
      await e1.waitUntil(() => e1.sent.some((m) => m.kind === "settled"), "e2e11a settles under control");
      assertEq(sheet11a, "", "e2e11a wix banner must NOT stay display:none under control");
      assertEq(e1.sent.some((m) => m.kind === "outcome"), false, "e2e11a 0 false Outcome under control");
      ctrl11a = false;
      assertEq(e1.api.setControl(false, 3), "resumed", "e2e11a release starts Pass 2");
      await e1.waitUntil(
        () => e1.sent.some((m) => m.kind === "outcome" && m.rule === "wix")
          && sheet11a.includes("ccsu-banner-wrapper"),
        "e2e11a Pass 2 hides wix and emits truthful Outcome",
      );
    } finally {
      clearInterval(pump11a);
    }

    // 11b: wix interrupted by fast-release resumePassPending (no setControl(true)).
    const e2 = makeRealBundleEnv({ mode: "wix" });
    let sheet11b = "";
    const ans11b = new Set();
    assertEq(e2.api.start("__bind", true, false, 1), "started", "e2e11b start");
    await e2.waitUntil(() => e2.sent.some((m) => m.kind === "sheet"), "e2e11b wix hide sheet");
    const w2 = e2.sent.find((m) => m.kind === "sheet");
    assertEq(e2.api.setControl(false, 2), "unchanged", "e2e11b fast-release sets resumePassPending");
    e2.removeBanner();
    sheet11b = w2.text;
    ans11b.add(w2.id);
    e2.api.answer(w2.id, true);
    const pump11b = setInterval(() => {
      for (const m of e2.sent) {
        if (m.kind === "sheet" && !ans11b.has(m.id)) {
          ans11b.add(m.id);
          sheet11b = m.text;
          e2.api.answer(m.id, true);
        }
      }
    }, 5);
    try {
      await e2.waitUntil(() => e2.sent.some((m) => m.kind === "settled"), "e2e11b Pass 2 settles");
      assertEq(sheet11b, "", "e2e11b wix banner rolled back on resumePassPending");
      assertEq(e2.sent.some((m) => m.kind === "outcome"), false, "e2e11b 0 false Outcome");
    } finally {
      clearInterval(pump11b);
    }

    // 11c: TrustArc-top hideElements (held <style>) + unprehide cleared -> setControl(true) during click.
    const e3 = makeRealBundleEnv({ mode: "trustarc-top" });
    let ctrl11c = false;
    let sheet11c = "";
    const ans11c = new Set();
    const apply11c = (m) => {
      ans11c.add(m.id);
      const ok = m.text.trim() === "" || !ctrl11c;
      if (ok) sheet11c = m.text;
      e3.api.answer(m.id, ok);
    };
    assertEq(e3.api.start("__bind", true, false, 1), "started", "e2e11c start");
    const pump11c = setInterval(() => {
      for (const m of e3.sent) {
        if (m.kind === "sheet" && !ans11c.has(m.id)) apply11c(m);
      }
    }, 5);
    try {
      await e3.waitUntil(() => e3.sent.some((m) => m.kind === "click"), "e2e11c TrustArc-top click in flight");
      // At this point clickNow has already cleared prehide (hasPrehideState() === false), while
      // hideElements's display:none rule for #truste-consent-track IS applied in sheet11c.
      assertEq(sheet11c.includes("truste-consent-track"), true, "e2e11c hideElements applied before click");
      assertEq(sheet11c.includes("opacity: 0"), false, "e2e11c prehide already cleared before click");
      ctrl11c = true;
      assertEq(e3.api.setControl(true, 2), "paused", "e2e11c setControl(true) while click in flight");
      await e3.waitUntil(() => sheet11c === "", "e2e11c TrustArc-top hideElements cleared immediately under control");
      const taClick = e3.sent.find((m) => m.kind === "click");
      e3.api.answer(taClick.id, "paused");
      await e3.waitUntil(() => e3.sent.some((m) => m.kind === "settled"), "e2e11c settles cleanly");
      assertEq(sheet11c, "", "e2e11c sheet stays clear under control");
    } finally {
      clearInterval(pump11c);
    }

    // 11d: TrustArc-top hideElements + fast-release resumePassPending (no setControl(true)) during click.
    const e4 = makeRealBundleEnv({ mode: "trustarc-top" });
    let sheet11d = "";
    const ans11d = new Set();
    const pump11d = setInterval(() => {
      for (const m of e4.sent) {
        if (m.kind === "sheet" && !ans11d.has(m.id)) {
          ans11d.add(m.id);
          sheet11d = m.text;
          e4.api.answer(m.id, true);
        }
      }
    }, 5);
    try {
      assertEq(e4.api.start("__bind", true, false, 1), "started", "e2e11d start");
      await e4.waitUntil(() => e4.sent.some((m) => m.kind === "click"), "e2e11d TrustArc-top click in flight");
      assertEq(sheet11d.includes("truste-consent-track"), true, "e2e11d hideElements applied before click");
      assertEq(e4.api.setControl(false, 2), "unchanged", "e2e11d fast-release sets resumePassPending");
      e4.removeBanner();
      const taClick4 = e4.sent.find((m) => m.kind === "click");
      e4.api.answer(taClick4.id, true);
      await e4.waitUntil(() => e4.sent.some((m) => m.kind === "settled"), "e2e11d Pass 2 settles");
      assertEq(sheet11d, "", "e2e11d TrustArc-top hideElements rolled back on resumePassPending");
    } finally {
      clearInterval(pump11d);
    }
  }

  // E2E 12 (R11 B4 real-bundle): amazon.com (wait: 5000) and SourcePoint (raw waitFor 200x100ms)
  // under setControl(true) settle promptly (<500ms, zero 5-20s stall, zero unhandled rejections).
  {
    // 12a: amazon.com inside wait(5000) settles in <500ms on setControl(true).
    const e1 = makeRealBundleEnv({ mode: "amazon" });
    const ans12a = new Set();
    const pump12a = setInterval(() => {
      for (const m of e1.sent) {
        if (m.kind === "sheet" && !ans12a.has(m.id)) {
          ans12a.add(m.id);
          e1.api.answer(m.id, true);
        }
      }
    }, 5);
    try {
      assertEq(e1.api.start("__bind", true, false, 1), "started", "e2e12a start");
      await e1.waitUntil(() => e1.sent.some((m) => m.kind === "detected"), "e2e12a amazon detected");
      await new Promise((r) => global.setTimeout(r, 40));
      const t0 = Date.now();
      assertEq(e1.api.setControl(true, 2), "paused", "e2e12a setControl(true) during wait(5000)");
      await e1.waitUntil(() => e1.sent.some((m) => m.kind === "settled"), "e2e12a amazon settles promptly", 500);
      const elapsed = Date.now() - t0;
      if (elapsed >= 500) {
        throw new Error(`e2e12a amazon stalled for ${elapsed}ms under setControl(true)`);
      }
      assertEq(e1.sent.filter((m) => m.kind === "click").length, 0, "e2e12a 0 clicks under control");
      assertEq(e1.sent.some((m) => m.kind === "outcome"), false, "e2e12a 0 outcomes under control");
    } finally {
      clearInterval(pump12a);
    }

    // 12b: SourcePoint inside raw waitFor(() => this.isManagerOpen(), 200, 100) settles in <500ms
    //      on setControl(true) with zero unhandled rejections.
    const e2 = makeRealBundleEnv({
      mode: "sourcepoint",
      url: "https://cdn.privacy-mgmt.com/index.html?message_id=123",
    });
    const ans12b = new Set();
    const pump12b = setInterval(() => {
      for (const m of e2.sent) {
        if (m.kind === "sheet" && !ans12b.has(m.id)) {
          ans12b.add(m.id);
          e2.api.answer(m.id, true);
        }
      }
    }, 5);
    try {
      assertEq(e2.api.start("__bind", true, false, 1), "started", "e2e12b start");
      await e2.waitUntil(() => e2.sent.some((m) => m.kind === "click"), "e2e12b SourcePoint manage click");
      const spClick = e2.sent.find((m) => m.kind === "click");
      e2.api.answer(spClick.id, true);
      await new Promise((r) => global.setTimeout(r, 30));
      const t0 = Date.now();
      assertEq(e2.api.setControl(true, 2), "paused", "e2e12b setControl(true) during isManagerOpen waitFor");
      await e2.waitUntil(() => e2.sent.some((m) => m.kind === "settled"), "e2e12b SourcePoint settles promptly", 500);
      const elapsed = Date.now() - t0;
      if (elapsed >= 500) {
        throw new Error(`e2e12b SourcePoint stalled for ${elapsed}ms under setControl(true)`);
      }
      assertEq(e2.sent.some((m) => m.kind === "outcome"), false, "e2e12b 0 outcomes under control");
    } finally {
      clearInterval(pump12b);
    }

    // 12b-ii: SourcePoint manage click answered "paused" + fast-release resumePassPending exits
    //         isManagerOpen waitFor on poll 0 and settles Pass 2 in <500ms with 0 unhandled rejections.
    const e2r = makeRealBundleEnv({
      mode: "sourcepoint",
      url: "https://cdn.privacy-mgmt.com/index.html?message_id=456",
    });
    const ans12br = new Set();
    const pump12br = setInterval(() => {
      for (const m of e2r.sent) {
        if (m.kind === "sheet" && !ans12br.has(m.id)) {
          ans12br.add(m.id);
          e2r.api.answer(m.id, true);
        }
      }
    }, 5);
    try {
      assertEq(e2r.api.start("__bind", true, false, 1), "started", "e2e12b-ii start");
      await e2r.waitUntil(() => e2r.sent.some((m) => m.kind === "click"), "e2e12b-ii SourcePoint click");
      const spClick2 = e2r.sent.find((m) => m.kind === "click");
      const t0 = Date.now();
      assertEq(e2r.api.setControl(true, 2), "paused", "e2e12b-ii setControl(true)");
      assertEq(e2r.api.setControl(false, 3), "resumed", "e2e12b-ii fast-release resumePassPending");
      // Make Pass 2 take SourcePoint's direct reject (.sp_choice_type_13) path so Pass 2 completes promptly.
      const rejectBtn = new e2r.body.constructor("button");
      rejectBtn.classList.add("sp_choice_type_13");
      rejectBtn.innerText = "Reject All";
      e2r.banner.appendChild(rejectBtn);
      e2r.api.answer(spClick2.id, "paused");
      await e2r.waitUntil(
        () => e2r.sent.filter((m) => m.kind === "click").length >= 2,
        "e2e12b-ii Pass 1 exited on poll 0 and Pass 2 clicked reject promptly",
        500,
      );
      const elapsed = Date.now() - t0;
      if (elapsed >= 500) {
        throw new Error(`e2e12b-ii SourcePoint stalled for ${elapsed}ms under resumePassPending`);
      }
      const spClickPass2 = e2r.sent.filter((m) => m.kind === "click")[1];
      e2r.api.answer(spClickPass2.id, true);
      await e2r.waitUntil(
        () => e2r.sent.some((m) => m.kind === "outcome" && m.action === "refused" && m.rule === "Sourcepoint-frame")
          && e2r.sent.some((m) => m.kind === "settled"),
        "e2e12b-ii Pass 2 emits truthful Outcome(Refused) and settles",
      );
    } finally {
      clearInterval(pump12br);
    }

    assertEq(unhandledRejections.length, 0, `e2e12 zero unhandled rejections: ${JSON.stringify(unhandledRejections)}`);
  }

  // E2E 13 (R12 D1 real-bundle): out-of-order Sheet answers under setControl(true) across
  // cookieyes, TrustArc-top, and sourcepoint-top must NOT deadlock in circular
  // Promise.all([syncing, done]) when hide()'s rollback hits syncText()'s dedup branch.
  {
    // 13a: cookieyes-hide — prehide(true) -> hide(s2) + undoPrehide(s3) in flight ->
    //      setControl(true) sends clear Sheet("")(s4) -> s2 answers true BEFORE s4 -> settles cleanly.
    const e1 = makeRealBundleEnv({ mode: "cookieyes-hide" });
    assertEq(e1.api.start("__bind", true, false, 1), "started", "e2e13a start");
    await e1.waitUntil(() => e1.sent.filter((m) => m.kind === "sheet").length >= 1, "e2e13a prehide");
    const s1a = e1.sent.filter((m) => m.kind === "sheet")[0];
    e1.api.answer(s1a.id, true);
    await e1.waitUntil(() => e1.sent.filter((m) => m.kind === "sheet").length >= 3, "e2e13a hide + undoPrehide in flight");
    const sheets13a = e1.sent.filter((m) => m.kind === "sheet");
    assertEq(e1.api.setControl(true, 2), "paused", "e2e13a setControl(true)");
    await e1.waitUntil(() => e1.sent.filter((m) => m.kind === "sheet").length >= 4, "e2e13a clear sheet sent");
    const clear13a = e1.sent.filter((m) => m.kind === "sheet")[3];
    assertEq(clear13a.text, "", "e2e13a clear sheet is empty");
    // Answer s2 (hide) true BEFORE s4 ("") answers so hide()'s rollback hits syncText() dedup!
    e1.api.answer(sheets13a[1].id, true);
    await new Promise((r) => global.setTimeout(r, 20));
    e1.api.answer(sheets13a[2].id, false);
    e1.api.answer(clear13a.id, true);
    await e1.waitUntil(() => e1.sent.some((m) => m.kind === "settled"), "e2e13a settles without deadlock", 500);
    assertEq(e1.sent.some((m) => m.kind === "outcome"), false, "e2e13a 0 false outcomes under control");

    // 13b: TrustArc-top — prehide(true) -> hideElements(s2) + clickNow unprehide(s3) in flight ->
    //      setControl(true) sends clear Sheet("")(s4) -> s2 answers true BEFORE s4 -> settles cleanly.
    const e2 = makeRealBundleEnv({ mode: "trustarc-top" });
    assertEq(e2.api.start("__bind", true, false, 1), "started", "e2e13b start");
    await e2.waitUntil(() => e2.sent.filter((m) => m.kind === "sheet").length >= 1, "e2e13b prehide");
    const s1b = e2.sent.filter((m) => m.kind === "sheet")[0];
    e2.api.answer(s1b.id, true);
    await e2.waitUntil(() => e2.sent.filter((m) => m.kind === "sheet").length >= 3, "e2e13b hideElements + clickNow unprehide");
    const sheets13b = e2.sent.filter((m) => m.kind === "sheet");
    assertEq(sheets13b[1].text.includes("truste-consent-track"), true, "e2e13b s2 carries hideElements");
    assertEq(e2.api.setControl(true, 2), "paused", "e2e13b setControl(true)");
    await e2.waitUntil(() => e2.sent.filter((m) => m.kind === "sheet").length >= 4, "e2e13b clear sheet sent");
    const clear13b = e2.sent.filter((m) => m.kind === "sheet")[3];
    assertEq(clear13b.text, "", "e2e13b clear sheet is empty");
    e2.api.answer(sheets13b[1].id, true);
    await new Promise((r) => global.setTimeout(r, 20));
    e2.api.answer(sheets13b[2].id, false);
    e2.api.answer(clear13b.id, true);
    await e2.waitUntil(() => e2.sent.some((m) => m.kind === "settled"), "e2e13b settles without deadlock", 500);
    assertEq(e2.sent.filter((m) => m.kind === "click").length, 0, "e2e13b 0 clicks under control");
    assertEq(e2.sent.some((m) => m.kind === "outcome"), false, "e2e13b 0 false outcomes under control");

    // 13c: sourcepoint-top — prehide(true) -> two stylesheets(s2, s3) + undoPrehide(s4) in flight ->
    //      setControl(true) sends clear Sheet("")(s5) -> s2 answers true BEFORE s5 -> settles cleanly,
    //      and release completes Pass 2 cleanly.
    const e3 = makeRealBundleEnv({ mode: "sourcepoint-top" });
    assertEq(e3.api.start("__bind", true, false, 1), "started", "e2e13c start");
    await e3.waitUntil(() => e3.sent.filter((m) => m.kind === "sheet").length >= 1, "e2e13c prehide");
    const s1c = e3.sent.filter((m) => m.kind === "sheet")[0];
    e3.api.answer(s1c.id, true);
    await e3.waitUntil(() => e3.sent.filter((m) => m.kind === "sheet").length >= 4, "e2e13c two stylesheets + undoPrehide");
    const sheets13c = e3.sent.filter((m) => m.kind === "sheet");
    assertEq(sheets13c[1].text.includes("visibility: hidden"), true, "e2e13c s2 carries sourcepoint-top-hide");
    assertEq(e3.api.setControl(true, 2), "paused", "e2e13c setControl(true)");
    await e3.waitUntil(() => e3.sent.filter((m) => m.kind === "sheet").length >= 5, "e2e13c clear sheet sent");
    const clear13c = e3.sent.filter((m) => m.kind === "sheet")[4];
    assertEq(clear13c.text, "", "e2e13c clear sheet is empty");
    e3.api.answer(sheets13c[1].id, true);
    await new Promise((r) => global.setTimeout(r, 20));
    e3.api.answer(sheets13c[2].id, false);
    e3.api.answer(sheets13c[3].id, false);
    e3.api.answer(clear13c.id, true);
    await e3.waitUntil(() => e3.sent.some((m) => m.kind === "settled"), "e2e13c settles without deadlock", 500);
    assertEq(e3.sent.some((m) => m.kind === "outcome"), false, "e2e13c 0 false outcomes under control");
    assertEq(e3.api.setControl(false, 3), "resumed", "e2e13c release starts Pass 2");
    const ans13c = new Set(e3.sent.filter((m) => m.kind === "sheet").map((m) => m.id));
    const pump13c = setInterval(() => {
      for (const m of e3.sent) {
        if (m.kind === "sheet" && !ans13c.has(m.id)) {
          ans13c.add(m.id);
          e3.api.answer(m.id, true);
        }
      }
    }, 5);
    try {
      // sourcepoint-top is an intermediate rule (optOutSucceeded, no Outcome): Pass 2 re-applies
      // both hiding/scroll-unlock stylesheets without prehide and removes html.sp-message-open.
      await e3.waitUntil(
        () => !e3.html.classList.contains("sp-message-open")
          && e3.sent.some(
            (m) => m.kind === "sheet"
              && ans13c.has(m.id)
              && m.id > clear13c.id
              && m.text.includes("visibility: hidden")
              && m.text.includes("html.sp-message-open")
              && !m.text.includes("opacity: 0"),
          ),
        "e2e13c Pass 2 completes sourcepoint-top after release",
      );
    } finally {
      clearInterval(pump13c);
    }
  }

  // E2E 14 (R12 D2 real-bundle): GuardActions acting methods, isLive, and wait/waitForElement/
  // waitForVisible must gate unconditionally on isPassPaused(state) (NOT state.inOptOut), so
  // unawaited calls surviving after doOptOut() sets state.inOptOut = false emit 0 clicks:
  // (a) SourcePoint unawaited waitForThenClick (both polling and queued-behind-click paths), and
  // (b) TrustArcTop unawaited click(shortcutOptOut) awaiting unprehide after doOptOut() returns.
  {
    // 14a-i: SourcePoint unawaited waitForThenClick still polling when click #1 returns "paused"
    //        and doOptOut() sets state.inOptOut = false before .ccpa-stack .slider appears.
    const e1 = makeRealBundleEnv({
      mode: "sourcepoint-manager",
      url: "https://cdn.privacy-mgmt.com/privacy-manager/index.html?message_id=789",
    });
    const ans14a = new Set();
    const pump14a = setInterval(() => {
      for (const m of e1.sent) {
        if (m.kind === "sheet" && !ans14a.has(m.id)) {
          ans14a.add(m.id);
          e1.api.answer(m.id, true);
        }
      }
    }, 5);
    try {
      assertEq(e1.api.start("__bind", true, false, 1), "started", "e2e14a-i start");
      await e1.waitUntil(() => e1.sent.some((m) => m.kind === "click"), "e2e14a-i SourcePoint REJECT_ALL click");
      const spClick1 = e1.sent.find((m) => m.kind === "click");
      // Pre-SET_CONTROL(true) "paused" reply exits optOut() (state.inOptOut = false) while
      // unawaited waitForThenClick is still polling for .ccpa-stack .pm-switch .slider.
      e1.api.answer(spClick1.id, "paused");
      e1.attachExtraBanner();
      await new Promise((r) => global.setTimeout(r, 80));
      assertEq(
        e1.sent.filter((m) => m.kind === "click").length,
        1,
        "e2e14a-i SourcePoint unawaited waitForThenClick must emit 0 clicks after paused optOut",
      );
      assertEq(e1.sent.some((m) => m.kind === "outcome"), false, "e2e14a-i 0 false outcomes");
      assertEq(e1.sent.some((m) => m.kind === "settled"), false, "e2e14a-i waits for control transition");
    } finally {
      clearInterval(pump14a);
    }

    // 14a-ii: SourcePoint unawaited waitForThenClick already found .slider and queued its click
    //         behind click #1 before click #1 returns "paused" and state.inOptOut drops to false.
    const e1q = makeRealBundleEnv({
      mode: "sourcepoint-manager",
      url: "https://cdn.privacy-mgmt.com/privacy-manager/index.html?message_id=790",
    });
    const ans14aq = new Set();
    const pump14aq = setInterval(() => {
      for (const m of e1q.sent) {
        if (m.kind === "sheet" && !ans14aq.has(m.id)) {
          ans14aq.add(m.id);
          e1q.api.answer(m.id, true);
        }
      }
    }, 5);
    try {
      assertEq(e1q.api.start("__bind", true, false, 1), "started", "e2e14a-ii start");
      await e1q.waitUntil(() => e1q.sent.some((m) => m.kind === "click"), "e2e14a-ii SourcePoint REJECT_ALL click");
      const spClickQ = e1q.sent.find((m) => m.kind === "click");
      // Attach .slider while click #1 is held in flight so waitForThenClick queues click #2 behind it.
      e1q.attachExtraBanner();
      await new Promise((r) => global.setTimeout(r, 30));
      e1q.api.answer(spClickQ.id, "paused");
      await new Promise((r) => global.setTimeout(r, 80));
      assertEq(
        e1q.sent.filter((m) => m.kind === "click").length,
        1,
        "e2e14a-ii queued SourcePoint waitForThenClick click must not fire once isPassPaused",
      );
      assertEq(e1q.sent.some((m) => m.kind === "outcome"), false, "e2e14a-ii 0 false outcomes");
      assertEq(e1q.sent.some((m) => m.kind === "settled"), false, "e2e14a-ii waits for control transition");
    } finally {
      clearInterval(pump14aq);
    }

    // 14b: TrustArcTop unawaited this.click("#truste-consent-required") awaits unprehide() after
    //      doOptOut() already returned (state.inOptOut = false); held eval replying "paused"
    //      before unprehide resolves must stop clickNow() via isLive (!isPassPaused) with 0 clicks.
    let heldCmEval14b = null;
    const e2 = makeRealBundleEnv({
      mode: "trustarc-top-shortcut",
      onEval: (msg, api) => {
        if (heldCmEval14b === null && msg.snippet === "EVAL_CONSENTMANAGER_1") {
          heldCmEval14b = msg;
          return;
        }
        queueMicrotask(() => api?.answer(msg.id, false));
      },
    });
    assertEq(e2.api.start("__bind", true, false, 1), "started", "e2e14b start");
    await e2.waitUntil(() => e2.sent.filter((m) => m.kind === "sheet").length >= 1, "e2e14b prehide");
    const pre14b = e2.sent.filter((m) => m.kind === "sheet")[0];
    e2.api.answer(pre14b.id, true);
    await e2.waitUntil(
      () => heldCmEval14b !== null && e2.sent.filter((m) => m.kind === "sheet").length >= 2,
      "e2e14b TrustArcTop unprehide in flight alongside held eval",
    );
    const unpre14b = e2.sent.filter((m) => m.kind === "sheet")[1];
    assertEq(unpre14b.text, "", "e2e14b unprehide sheet is empty");
    assertEq(e2.sent.filter((m) => m.kind === "click").length, 0, "e2e14b 0 clicks before unprehide resolves");
    // Let doOptOut() return (state.inOptOut = false), then mark pass paused via eval("paused")
    // before unprehide answers true (no SET_CONTROL(true)!).
    await new Promise((r) => global.setTimeout(r, 10));
    e2.api.answer(heldCmEval14b.id, "paused");
    await new Promise((r) => global.setTimeout(r, 10));
    e2.api.answer(unpre14b.id, true);
    await new Promise((r) => global.setTimeout(r, 60));
    assertEq(
      e2.sent.filter((m) => m.kind === "click").length,
      0,
      "e2e14b TrustArcTop unawaited shortcut click must emit 0 clicks after pausedByControl",
    );
    assertEq(e2.sent.some((m) => m.kind === "outcome"), false, "e2e14b 0 false outcomes");
    assertEq(e2.sent.some((m) => m.kind === "settled"), false, "e2e14b waits for control transition");
    // Release control -> Pass 2 clicks shortcut and emits truthful Outcome(Refused).
    assertEq(e2.api.setControl(false, 2), "unchanged", "e2e14b fast-release starts Pass 2");
    const ans14b = new Set([pre14b.id, unpre14b.id]);
    const pump14b = setInterval(() => {
      for (const m of e2.sent) {
        if ((m.kind === "sheet" || m.kind === "click") && !ans14b.has(m.id)) {
          ans14b.add(m.id);
          e2.api.answer(m.id, true);
        }
      }
    }, 5);
    try {
      await e2.waitUntil(
        () => e2.sent.some((m) => m.kind === "click")
          && e2.sent.some((m) => m.kind === "outcome" && m.action === "refused" && m.rule === "TrustArc-top")
          && e2.sent.some((m) => m.kind === "settled"),
        "e2e14b Pass 2 clicks shortcut and emits Outcome(Refused)",
      );
    } finally {
      clearInterval(pump14b);
    }
  }

  assertEq(
    unhandledRejections.length,
    0,
    `real-bundle E2E zero unhandled rejections: ${JSON.stringify(unhandledRejections)}`,
  );
  finished = true;
  process.stdout.write("REAL_BUNDLE_E2E_HARNESS_OK\n");
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
"##;

/// Real-bundle Node E2E exercising the compiled `Runner::embedded()` bundle
/// (unmodified `autoconsent.cjs.js`, `heuristics.cjs.js`, `compact-rules.json`,
/// `snippets.toml`, and `runner.js`) across real vendor hide/click rules and
/// real heuristics under Live view control races.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test executes the embedded runner bundle directly under Node"
)]
fn runner_embedded_bundle_enforces_control_and_prehide_invariants() {
    let runner = Runner::embedded().expect("the embedded runner decompresses");
    let mut child = std::process::Command::new("node")
        .args(["-e", REAL_BUNDLE_E2E_HARNESS])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("node spawns for real-bundle E2E test");
    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(runner.source().as_bytes())
        .expect("write embedded bundle to node stdin");
    let output = child.wait_with_output().expect("node finishes");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "real-bundle E2E test failed:\nstdout: {stdout}\nstderr: {stderr}",
    );
    assert_eq!(
        stdout.trim(),
        "REAL_BUNDLE_E2E_HARNESS_OK",
        "real-bundle E2E test exited without completion sentinel:\nstdout: {stdout}\nstderr: {stderr}",
    );
}
