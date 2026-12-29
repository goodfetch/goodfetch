// The Consent prompt runner (ADR 0048; spec #577's `consent`), Goodfetch's own
// code under the framework's licence. The engine evaluates it in the guard's
// isolated world of every frame at every new document, handed autoconsent's
// library and heuristics (MPL-2.0, unmodified), autoconsent's rules and
// Goodfetch's snippet table, and starts it once it added the world's binding:
//
// 1. autoconsent's vendor rules, driven through `GuardActions`, which sends
//    every click to the guard's trusted input and every `hide`, `prehide` and
//    `stylesheet` step to the engine's invisible style sheet;
// 2. else autoconsent's `reject` heuristics, called here in every frame, the
//    top one included: a prompt they find with a refusal button is refused;
// 3. a prompt without one goes to the Decision provider (none yet);
// 4. else the wall test: a prompt that leaves the content readable and asks
//    for no payment is hidden; any other in the top frame is a consent wall,
//    which the engine has accepted where a person approved its domain
//    (`consent.domains`) and otherwise reports as `consent_required`.
//
// With the engine only detecting (`consent.handling: detect`) the runner only
// looks: autoconsent detects without acting, nothing is clicked or hidden, and
// each prompt is reported left, but the wall test still runs.
//
// Its overrides live in this world alone, so no page sees them: the
// `HTMLElement.prototype.click` override sends the clicks coded vendors make
// to the guard, and the `autoconsent-*` elements autoconsent's code writes are
// held back from the page, their text forwarded to the style sheet. Detection
// starts again whenever a DOM mutation matches a rule's detection or pre-hide
// selectors, or text the heuristics recognise, and on every route change the
// engine reports; nothing polls.
/* eslint-disable unicorn/consistent-function-scoping -- the bundle holds the runner as one function, its helpers inside */
// eslint-disable-next-line no-unused-vars -- the engine's bundle calls it
function runner({ autoconsent, heuristics, rules, worlds }) {
  const world = globalThis;
  const KEY = Symbol.for("goodfetch.consent");
  if (world[KEY]) return;
  // The elements the engine's guard clicks, by handle: the world's registry
  // of guard targets, which no page sees.
  const elements = new Map();
  world[Symbol.for("goodfetch.guard.targets")] = elements;
  const AutoConsent = autoconsent.default;
  const top = window.top === window;
  // A rule that names a snippet the table drops, or none it classes, never
  // runs: dropped by the snippets it names, here as when the bundle is built.
  const named = (steps) =>
    (steps ?? []).flatMap((step) => [
      ...(step.eval === undefined ? [] : [step.eval]),
      ...named(step.if === undefined ? [] : [step.if]),
      ...named(step.then),
      ...named(step.else),
      ...named(step.any),
    ]);
  const runs = (rule) =>
    [6, 7, 8, 9].every((steps) =>
      named(rule[steps]).every((snippet) => ["isolated", "main"].includes(worlds[snippet])),
    );
  const kept = { v: rules.v, s: rules.s, r: rules.r.filter(runs) };
  // Whether the engine answers prompts, which `start` sets.
  let answering = true;
  // Whether a person currently holds Live view control of this Session
  // (ADR 0048): while true, the runner's clicks stop and the person's own
  // click on a consent prompt is reported as theirs.
  let controlHeld = false;
  // Monotonic sequence of the latest accepted Live view control transition
  // (`START` / `SET_CONTROL`); older commands are ignored and person clicks
  // report the active sequence (ADR 0048).
  let controlSeq = 0;
  const acceptControlSeq = (seq) => {
    if (typeof seq !== "number" || !Number.isFinite(seq) || seq <= 0) return true;
    if (seq < controlSeq) return false;
    controlSeq = seq;
    return true;
  };
  const config = () => ({
    enabled: true,
    autoAction: answering && !controlHeld ? "optOut" : null,
    disabledCmps: [],
    enablePrehide: answering && !controlHeld,
    enableCosmeticRules: answering && !controlHeld,
    enableGeneratedRules: true,
    detectRetries: 20,
    isMainWorld: false,
    prehideTimeout: 2000,
    // Its heuristic runs in the top frame only, and clicks an only "accept"
    // in `tier2`: the runner calls the `reject` classification itself.
    enableHeuristicDetection: false,
    heuristicMode: "off",
    enablePopupMutationObserver: true,
    visualTest: false,
    logs: {
      lifecycle: false,
      rulesteps: false,
      detectionsteps: false,
      evals: false,
      errors: false,
      messages: false,
      waits: false,
    },
  });

  // Reporting through the binding the engine added to this world, by name.
  let binding = null;
  const queued = [];
  const waiting = new Map();
  let requests = 0;
  const send = (message) => {
    const text = JSON.stringify(message);
    if (binding === null) queued.push(text);
    else binding(text);
  };
  const request = (message) =>
    new Promise((resolve) => {
      requests += 1;
      waiting.set(requests, resolve);
      send({ ...message, id: requests });
    });
  const report = (outcome) => {
    pendingFailed = outcome.action === "failed";
    send({ kind: "outcome", url: location.href, ...outcome });
  };

  // The document's first detection pass and wall test, which the engine
  // waits on (ADR 0048): `detected` once the pass found a vendor's prompt, a
  // pre-hide rule's or a prompt the heuristics know, and `settled` once the
  // pass ended, so a navigation's call waits for the verdict and live hiding
  // starts only after it. A later pass (`recheck()` / `restart()`) emits
  // `settled` again only when it left an unresolved `failed` outcome with no
  // fallback so the engine flushes `ConsentExtra` without adding traffic on
  // ordinary passes.
  let firstDetected = false;
  let firstSettled = false;
  let pendingFailed = false;
  const detected = () => {
    if (firstDetected || firstSettled) return;
    firstDetected = true;
    send({ kind: "detected" });
  };
  const settle = (generation) => {
    if (generation !== undefined && generation !== passes) return;
    if (!firstSettled) {
      firstSettled = true;
      pendingFailed = false;
      send({ kind: "settled" });
    } else if (pendingFailed) {
      pendingFailed = false;
      send({ kind: "settled" });
    }
  };

  // The invisible style sheet the engine keeps for this document: pre-hiding
  // while a prompt is being looked for, and every rule that hides one.
  const hiding = {
    prehide: "",
    appliedPrehide: "",
    pending: "",
    rules: new Map(),
    ruleTokens: new Map(),
    synced: "",
    syncedPrehide: "",
    applied: "",
    clearedUnderControl: false,
    syncSeq: 0,
    appliedSeq: 0,
    pendingSheets: 0,
    pendingPrehides: new Set(),
    prehideToken: 0,
    ruleToken: 0,
    lastSent: Promise.resolve(true),
  };
  const desiredSheet = () => [hiding.prehide, ...hiding.rules.values()].filter(Boolean).join("\n");
  const hasPendingPrehide = () =>
    [...hiding.pendingPrehides].some((seq) => seq > hiding.appliedSeq);
  const hasPrehideState = () =>
    hiding.prehide !== "" ||
    hiding.appliedPrehide !== "" ||
    hiding.pending !== "" ||
    hasPendingPrehide();
  let syncing = Promise.resolve(true);
  const syncText = (text, prehideText, clearedForControl = false) => {
    if (
      text === hiding.synced &&
      prehideText === hiding.syncedPrehide &&
      hiding.pendingSheets === 0
    ) {
      if (clearedForControl) hiding.clearedUnderControl = true;
      else if (text === desiredSheet()) hiding.clearedUnderControl = false;
      return Promise.resolve(true);
    }
    if (text === hiding.synced && prehideText === hiding.syncedPrehide) {
      if (clearedForControl) hiding.clearedUnderControl = true;
      return hiding.lastSent;
    }
    hiding.syncSeq += 1;
    const seq = hiding.syncSeq;
    hiding.synced = text;
    hiding.syncedPrehide = prehideText;
    hiding.pendingSheets += 1;
    if (clearedForControl) hiding.clearedUnderControl = true;
    if (prehideText !== "") hiding.pendingPrehides.add(seq);
    const sent = request({ kind: "sheet", text }).then(
      (applied) => {
        hiding.pendingSheets -= 1;
        if (prehideText !== "") hiding.pendingPrehides.delete(seq);
        const ok = applied !== false;
        if (ok && seq > hiding.appliedSeq) {
          hiding.appliedSeq = seq;
          hiding.applied = text;
          hiding.appliedPrehide = prehideText;
          if (!clearedForControl && text === desiredSheet()) {
            hiding.clearedUnderControl = false;
          }
        } else if (!ok && seq === hiding.syncSeq) {
          hiding.synced = null;
          hiding.syncedPrehide = null;
        }
        if (hiding.pendingSheets === 0 && hiding.synced === null) {
          hiding.synced = hiding.applied;
          hiding.syncedPrehide = hiding.appliedPrehide;
        }
        return ok;
      },
      () => {
        hiding.pendingSheets -= 1;
        if (prehideText !== "") hiding.pendingPrehides.delete(seq);
        if (seq === hiding.syncSeq) {
          hiding.synced = null;
          hiding.syncedPrehide = null;
        }
        if (hiding.pendingSheets === 0 && hiding.synced === null) {
          hiding.synced = hiding.applied;
          hiding.syncedPrehide = hiding.appliedPrehide;
        }
        return false;
      },
    );
    hiding.lastSent = sent;
    syncing = Promise.all([syncing, sent]).then(
      ([, ok]) => ok,
      () => false,
    );
    return sent;
  };
  const sync = () => syncText(desiredSheet(), hiding.prehide, false);
  const clearSheetForControl = () => syncText("", "", true);
  const syncAfterRollback = () => {
    const text = desiredSheet();
    if (text === "") return sync();
    if (controlHeld) return clearSheetForControl();
    const done = sync().then((ok) => (ok ? true : clearSheetForControl()));
    syncing = Promise.all([syncing, done]).then(
      ([, ok]) => ok,
      () => false,
    );
    return done;
  };
  const hide = (key, rule, onBlocked, owner) => {
    const hadPrev = hiding.rules.has(key);
    const prevRule = hadPrev ? hiding.rules.get(key) : undefined;
    const prevToken = hadPrev ? hiding.ruleTokens.get(key) : undefined;
    const priorOwned = owner ? owner.ownedRules.get(key) : undefined;
    hiding.ruleToken += 1;
    const token = hiding.ruleToken;
    hiding.rules.set(key, rule);
    hiding.ruleTokens.set(key, token);
    const ownedEntry = owner
      ? {
          token,
          rolledBack: false,
          prevRule: priorOwned ? priorOwned.prevRule : prevRule,
          prevToken: priorOwned ? priorOwned.prevToken : prevToken,
        }
      : null;
    if (owner) owner.ownedRules.set(key, ownedEntry);
    const done = sync().then((ok) => {
      if (!ok) {
        if (hiding.ruleTokens.get(key) === token) {
          if (prevRule !== undefined) {
            hiding.rules.set(key, prevRule);
            hiding.ruleTokens.set(key, prevToken);
          } else {
            hiding.rules.delete(key);
            hiding.ruleTokens.delete(key);
          }
          if (owner && owner.ownedRules.get(key)?.token === token) {
            if (priorOwned && priorOwned.token === prevToken) {
              owner.ownedRules.set(key, {
                token: prevToken,
                rolledBack: ownedEntry.rolledBack,
                prevRule: ownedEntry.prevRule,
                prevToken: ownedEntry.prevToken,
              });
            } else {
              owner.ownedRules.delete(key);
            }
          }
        }
        onBlocked?.();
        return false;
      }
      if (hiding.ruleTokens.get(key) !== token && hiding.applied !== desiredSheet()) {
        return syncAfterRollback();
      }
      return true;
    });
    syncing = Promise.all([syncing, done]).then(
      ([, ok]) => ok,
      () => false,
    );
    return done;
  };
  const revertOwnedRules = (state) => {
    if (!state || state.ownedRules.size === 0) return false;
    let reverted = false;
    for (const [key, entry] of state.ownedRules) {
      entry.rolledBack = true;
      if (hiding.ruleTokens.get(key) === entry.token) {
        if (entry.prevRule !== undefined) {
          hiding.rules.set(key, entry.prevRule);
          hiding.ruleTokens.set(key, entry.prevToken);
        } else {
          hiding.rules.delete(key);
          hiding.ruleTokens.delete(key);
        }
        reverted = true;
      }
    }
    state.ownedRules.clear();
    return reverted;
  };
  const rollbackPassRules = (state) => {
    const reverted = revertOwnedRules(state);
    if (!reverted) return Promise.resolve(true);
    if (hiding.applied !== desiredSheet() || hiding.pendingSheets > 0) {
      return syncAfterRollback();
    }
    return Promise.resolve(true);
  };
  const unhide = (key, owner) => {
    const owned = owner?.ownedRules.get(key);
    owner?.ownedRules.delete(key);
    let changed = false;
    if (owned && owned.prevRule !== undefined && hiding.ruleTokens.get(key) === owned.token) {
      hiding.rules.set(key, owned.prevRule);
      hiding.ruleTokens.set(key, owned.prevToken);
      changed = true;
    } else {
      changed = hiding.rules.delete(key);
      hiding.ruleTokens.delete(key);
    }
    return changed ? syncAfterRollback() : Promise.resolve(true);
  };
  const hidingStyle = (method) =>
    `${method === "opacity" ? "opacity: 0" : "display: none"} !important; z-index: -1 !important; pointer-events: none !important;`;
  const matches = (selector) => {
    try {
      return selector !== "" && document.querySelector(selector) !== null;
    } catch {
      return false;
    }
  };
  // Pre-hiding reaches the sheet only once a selector matches, so a page with
  // no prompt is never waited on.
  const prehide = (selector) => {
    hiding.pending = selector;
    if (matches(selector)) {
      detected();
      hiding.pending = "";
      hiding.prehideToken += 1;
      const token = hiding.prehideToken;
      const rule = `${selector} { ${hidingStyle("opacity")} }`;
      hiding.prehide = rule;
      const done = sync().then((ok) => {
        if (!ok && hiding.prehideToken === token) hiding.prehide = "";
        return ok;
      });
      syncing = Promise.all([syncing, done]).then(
        ([, ok]) => ok,
        () => false,
      );
    }
  };
  const unprehide = (onBlocked) => {
    hiding.prehideToken += 1;
    hiding.pending = "";
    hiding.prehide = "";
    const sent = controlHeld && desiredSheet() !== "" ? clearSheetForControl() : sync();
    const done = sent.then((ok) => {
      if (!ok) onBlocked?.();
      return ok;
    });
    syncing = Promise.all([syncing, done]).then(
      ([, ok]) => ok,
      () => false,
    );
    return done;
  };

  // Trusted clicks, one at a time, through the engine's guard. The pre-hide
  // is lifted first, since a transparent prompt that lets clicks through
  // cannot be clicked; a checkbox a styled toggle hides or covers is clicked
  // through its label.
  let clicking = Promise.resolve(true);
  let handles = 0;
  let activePass = null;
  let currentOwner = null;
  const labelOf = (element) =>
    element instanceof HTMLInputElement ? (element.labels?.[0] ?? element.closest("label")) : null;
  const clickNow = async (element, isLive) => {
    if (isLive && !isLive()) return false;
    if (controlHeld || resumePassPending) return "paused";
    if (!(element instanceof Element) || !element.isConnected) return false;
    if (hasPrehideState()) {
      const ok = await unprehide();
      if (isLive && !isLive()) return false;
      if (controlHeld || resumePassPending) return "paused";
      if (!ok || hasPrehideState()) return "paused";
    }
    let target = element;
    for (let attempt = 0; attempt < 2 && target !== null; attempt += 1) {
      if (isLive && !isLive()) return false;
      if (controlHeld || resumePassPending) return "paused";
      if (!target.isConnected) return false;
      handles += 1;
      const handle = handles;
      elements.set(handle, target);
      const clicked = await request({ kind: "click", handle });
      elements.delete(handle);
      if (isLive && !isLive()) return false;
      if (clicked === true) return true;
      if (clicked === "paused" || controlHeld || resumePassPending) return "paused";
      const label = labelOf(target);
      target = label === target ? null : label;
    }
    return false;
  };
  const trusted = (element, onPaused, isLive) => {
    const clicked = clicking.then(async () => {
      if (isLive && !isLive()) return false;
      const result = await clickNow(element, isLive);
      if (result === "paused" && (!isLive || isLive())) onPaused?.();
      return result;
    });
    clicking = clicked.catch(() => false);
    return clicked;
  };
  HTMLElement.prototype.click = function click() {
    const owner = currentOwner ?? activePass;
    if (!owner || owner !== activePass) return;
    if (owner.managed && currentOwner !== owner && !owner.inOptOut) return;
    if (controlHeld || resumePassPending || isPassPaused(owner)) {
      owner.clickPaused = true;
      return;
    }
    const isLive = () => owner === activePass && !isPassPaused(owner);
    void trusted(
      this,
      () => {
        if (owner === activePass) owner.clickPaused = true;
      },
      isLive,
    );
  };
  // Drains any fire-and-forget trusted clicks or hiding-sheet syncs begun
  // during a rule step so binding messages and engine witnesses settle before
  // reporting an outcome.
  const settlePending = async () => {
    for (;;) {
      const clickDone = clicking;
      const syncDone = syncing;
      await Promise.all([clickDone.catch(() => false), syncDone.catch(() => undefined)]);
      if (clickDone === clicking && syncDone === syncing) return;
    }
  };

  // The `autoconsent-*` elements autoconsent's code writes are never put in
  // the page; the text written into one goes to the style sheet instead.
  // Each held node is bound to the specific pass `state` that created it so a
  // superseded pass can never leak hiding CSS into a later pass.
  const held = new Map();
  const ours = (node) => node instanceof Element && node.id.startsWith("autoconsent-");
  const holdNode = (node) => {
    const owner = currentOwner ?? activePass;
    const live =
      owner && owner === activePass && (!owner.managed || currentOwner === owner || owner.inOptOut);
    held.set(node, live ? owner : null);
  };
  const replace = (prototype, name, wrap) => {
    prototype[name] = wrap(prototype[name]);
  };
  replace(
    Node.prototype,
    "appendChild",
    (original) =>
      function appendChild(node) {
        if (!ours(node)) return original.call(this, node);
        holdNode(node);
        return node;
      },
  );
  replace(
    Node.prototype,
    "insertBefore",
    (original) =>
      function insertBefore(node, child) {
        if (!ours(node)) return original.call(this, node, child);
        holdNode(node);
        return node;
      },
  );
  for (const name of ["append", "prepend"]) {
    replace(
      Element.prototype,
      name,
      (original) =>
        function inserting(...nodes) {
          for (const node of nodes.filter(ours)) holdNode(node);
          return original.apply(
            this,
            nodes.filter((node) => !ours(node)),
          );
        },
    );
  }
  replace(
    Element.prototype,
    "remove",
    (original) =>
      function remove() {
        if (!held.has(this)) return original.call(this);
        const owner = held.get(this);
        held.delete(this);
        if (owner && owner === activePass) void unhide(this, owner);
        return undefined;
      },
  );
  for (const [prototype, name] of [
    [HTMLElement.prototype, "innerText"],
    [Node.prototype, "textContent"],
  ]) {
    const property = Object.getOwnPropertyDescriptor(prototype, name);
    Object.defineProperty(prototype, name, {
      ...property,
      set(value) {
        property.set.call(this, value);
        if (held.has(this)) {
          const owner = held.get(this);
          if (!owner || owner !== activePass) return;
          if (
            (controlHeld || resumePassPending || isPassPaused(owner)) &&
            String(value).trim() !== ""
          ) {
            owner.sheetBlocked = true;
            return;
          }
          void hide(
            this,
            String(value),
            () => {
              if (owner === activePass) owner.sheetBlocked = true;
            },
            owner,
          );
        }
      },
    });
  }

  // A pass: one autoconsent instance with its rules, then the heuristics. A
  // later pass makes an earlier one's actions stale.
  let passes = 0;
  let started = 0;
  const isActing = () =>
    Boolean(activePass && (activePass.vendorActing || activePass.heuristicActing));
  const isPassPaused = (state = activePass) =>
    Boolean(state && (state.pausedByControl || state.clickPaused || state.sheetBlocked));
  const wakeOptOutWaits = (state) => {
    if (!state || (!state.inOptOut && !isPassPaused(state))) return;
    for (const cancel of state.waitCancels) cancel();
    state.waitCancels.clear();
  };
  let resumePassPending = false;
  let pausedPendingControl = false;
  let selectors = null;
  const answered = new WeakSet();
  const ABORTED = Symbol("goodfetch.aborted");
  const instanceStates = new WeakMap();
  const wrappedCmpProtos = new WeakSet();
  const installCmpGuards = (instance) => {
    const sample = instance.rules?.[0];
    if (!sample) return;
    let proto = Object.getPrototypeOf(sample);
    while (
      proto &&
      proto !== Object.prototype &&
      !Object.prototype.hasOwnProperty.call(proto, "mainWorldEval")
    ) {
      proto = Object.getPrototypeOf(proto);
    }
    if (proto && proto !== Object.prototype && !wrappedCmpProtos.has(proto)) {
      wrappedCmpProtos.add(proto);
      const origMainWorldEval = proto.mainWorldEval;
      proto.mainWorldEval = async function mainWorldEval(snippetId) {
        const owner = instanceStates.get(this.autoconsent);
        if (owner && owner !== activePass) {
          if (owner.inOptOut) throw ABORTED;
          return false;
        }
        if (controlHeld || resumePassPending || isPassPaused(owner)) {
          if (owner) owner.pausedByControl = true;
          return false;
        }
        const res = await origMainWorldEval.call(this, snippetId);
        if (owner && owner !== activePass) {
          if (owner.inOptOut) throw ABORTED;
          return false;
        }
        return res;
      };
      for (const method of [
        "click",
        "clickElement",
        "wait",
        "waitForElement",
        "waitForVisible",
        "waitForThenClick",
      ]) {
        const orig = proto[method];
        if (typeof orig !== "function") continue;
        const abortOnSupersede = method !== "waitForThenClick";
        proto[method] = async function guardedStep(...args) {
          const owner = instanceStates.get(this.autoconsent);
          if (owner && owner !== activePass) {
            if (abortOnSupersede && owner.inOptOut) throw ABORTED;
            return false;
          }
          const res = await orig.apply(this, args);
          if (owner && owner !== activePass) {
            if (abortOnSupersede && owner.inOptOut) throw ABORTED;
            return false;
          }
          return res;
        };
      }
    }
    for (const rule of instance.rules ?? []) {
      const ruleProto = Object.getPrototypeOf(rule);
      if (
        ruleProto &&
        ruleProto !== Object.prototype &&
        Object.prototype.hasOwnProperty.call(ruleProto, "isManagerOpen") &&
        typeof ruleProto.isManagerOpen === "function" &&
        !wrappedCmpProtos.has(ruleProto)
      ) {
        wrappedCmpProtos.add(ruleProto);
        const origIsManagerOpen = ruleProto.isManagerOpen;
        ruleProto.isManagerOpen = function isManagerOpen() {
          const owner = instanceStates.get(this.autoconsent);
          if (
            owner &&
            (owner !== activePass || controlHeld || resumePassPending || isPassPaused(owner))
          ) {
            return true;
          }
          return origIsManagerOpen.call(this);
        };
      }
    }
  };
  const guarded = (Base, state) =>
    class GuardActions extends Base {
      live() {
        return state === activePass;
      }
      optOutPaused() {
        return state.inOptOut && (controlHeld || resumePassPending || isPassPaused(state));
      }
      actingPaused() {
        return controlHeld || resumePassPending || isPassPaused(state);
      }
      waitPaused() {
        return isPassPaused(state) || this.optOutPaused();
      }
      async clickElement(element) {
        if (!(element instanceof HTMLElement) || !this.live()) return false;
        if (this.actingPaused()) {
          state.pausedByControl = true;
          state.clickPaused = true;
          return false;
        }
        const result = await trusted(
          element,
          () => {
            if (this.live()) {
              state.pausedByControl = true;
              state.clickPaused = true;
            }
          },
          () => this.live() && !isPassPaused(state),
        );
        return this.live() && result === true;
      }
      async click(selector, all = false) {
        const found = this.elementSelector(selector);
        if (found.length === 0 || !this.live()) return false;
        if (this.actingPaused()) {
          state.pausedByControl = true;
          state.clickPaused = true;
          return false;
        }
        let landed = false;
        for (const element of all ? found : found.slice(0, 1)) {
          if (!this.live()) return false;
          if (this.actingPaused()) {
            state.pausedByControl = true;
            state.clickPaused = true;
            return false;
          }
          const result = await trusted(
            element,
            () => {
              if (this.live()) {
                state.pausedByControl = true;
                state.clickPaused = true;
              }
            },
            () => this.live() && !isPassPaused(state),
          );
          if (!this.live() || result === "paused") return false;
          landed = result || landed;
        }
        return landed;
      }
      hide(selector, method) {
        if (!this.live()) return false;
        if (this.actingPaused()) {
          state.sheetBlocked = true;
          return false;
        }
        if (selector !== "") {
          void hide(
            `hide ${selector}`,
            `${selector} { ${hidingStyle(method)} }`,
            () => {
              if (this.live()) state.sheetBlocked = true;
            },
            state,
          );
        }
        return selector.length > 0;
      }
      stylesheet(rule, id) {
        if (!this.live()) return false;
        if (this.actingPaused()) {
          state.sheetBlocked = true;
          return false;
        }
        if (rule !== "") {
          void hide(
            `sheet ${id ?? rule}`,
            rule,
            () => {
              if (this.live()) state.sheetBlocked = true;
            },
            state,
          );
        }
        return rule.length > 0;
      }
      prehide(selector) {
        if (!this.live() || this.actingPaused()) return false;
        prehide(selector);
        return true;
      }
      undoPrehide() {
        if (!this.live()) return;
        void unprehide(() => {
          if (this.live()) state.sheetBlocked = true;
        });
      }
      applyStyle(kind, selector, css, fallback) {
        if (!this.live()) return false;
        if (this.actingPaused()) {
          state.sheetBlocked = true;
          return false;
        }
        // A style that hides the prompt itself is hiding, not finishing a
        // refusal.
        if (
          typeof selector === "string" &&
          /display\s*:\s*none|visibility\s*:\s*hidden/i.test(css)
        ) {
          if (!this.elementExists(selector)) return false;
          void hide(
            `${kind} ${selector}`,
            `${selector} { ${css} }`,
            () => {
              if (this.live()) state.sheetBlocked = true;
            },
            state,
          );
          return true;
        }
        return fallback();
      }
      setStyle(selector, css) {
        return this.applyStyle("style", selector, css, () => super.setStyle(selector, css));
      }
      addStyle(selector, css) {
        return this.applyStyle("addStyle", selector, css, () => super.addStyle(selector, css));
      }
      removeClass(selector, className) {
        if (!this.live()) return false;
        if (this.actingPaused()) {
          state.sheetBlocked = true;
          return false;
        }
        return super.removeClass(selector, className);
      }
      wait(ms) {
        if (!this.live() || this.waitPaused()) return Promise.resolve(false);
        return new Promise((resolve) => {
          let done = false;
          const finish = (ok) => {
            if (done) return;
            done = true;
            clearTimeout(timer);
            state.cancels.delete(onCancel);
            state.waitCancels.delete(onCancel);
            resolve(ok);
          };
          const onCancel = () => finish(false);
          const timer = setTimeout(() => finish(this.live() && !this.waitPaused()), ms);
          state.cancels.add(onCancel);
          state.waitCancels.add(onCancel);
        });
      }
      async waitForElement(selector, timeout = 1e4) {
        const interval = 200;
        const times = Math.ceil(timeout / interval);
        for (let attempt = 0; attempt <= times; attempt += 1) {
          if (!this.live() || this.waitPaused()) return false;
          if (this.elementSelector(selector).length > 0) return true;
          if (attempt === times) return false;
          await this.wait(interval);
        }
        return false;
      }
      async waitForVisible(selector, timeout = 1e4, check = "any") {
        const interval = 200;
        const times = Math.ceil(timeout / interval);
        for (let attempt = 0; attempt <= times; attempt += 1) {
          if (!this.live() || this.waitPaused()) return false;
          if (this.elementVisible(selector, check)) return true;
          if (attempt === times) return false;
          await this.wait(interval);
        }
        return false;
      }
      async waitForThenClick(
        selector,
        timeout = 1e4,
        all = false,
        retries = 0,
        retryInterval = 300,
      ) {
        if (!this.live() || this.actingPaused()) return false;
        await this.waitForElement(selector, timeout);
        if (!this.live() || this.actingPaused()) return false;
        let clicked = await this.click(selector, all);
        for (let attempt = 0; clicked && attempt < retries; attempt += 1) {
          if (!this.live() || this.actingPaused()) return false;
          const pollInterval = 50;
          const pollTimes = Math.ceil(retryInterval / pollInterval);
          let isGone = false;
          for (let poll = 0; poll <= pollTimes; poll += 1) {
            if (!this.live() || this.actingPaused()) return false;
            if (!this.elementVisible(selector, "any")) {
              isGone = true;
              break;
            }
            if (poll < pollTimes) await this.wait(pollInterval);
          }
          if (isGone) break;
          if (!this.live() || this.actingPaused()) return false;
          clicked = await this.click(selector, all);
        }
        return this.live() && clicked;
      }
      waitForMutation(selector, timeout = 6e4) {
        if (!this.live()) return Promise.reject(new Error("superseded"));
        const node = this.elementSelector(selector);
        if (node.length === 0) {
          return Promise.reject(new Error(`${selector} did not match any elements`));
        }
        return new Promise((resolve, reject) => {
          let done = false;
          const cleanup = () => {
            if (done) return false;
            done = true;
            clearTimeout(timer);
            observer.disconnect();
            state.cancels.delete(onCancel);
            return true;
          };
          const onCancel = () => {
            if (cleanup()) reject(new Error("superseded"));
          };
          const timer = setTimeout(() => {
            if (cleanup()) reject(new Error("Timed out waiting for mutation"));
          }, timeout);
          const observer = new MutationObserver(() => {
            if (cleanup()) resolve(true);
          });
          state.cancels.add(onCancel);
          observer.observe(node[0], {
            subtree: true,
            childList: true,
            attributes: true,
          });
        });
      }
    };

  const evaluate = async (message, state) => {
    const snippet = message.snippetId;
    const where = worlds[snippet];
    if (where === "isolated") {
      if (controlHeld || resumePassPending || isPassPaused(state)) return "paused";
      const prevOwner = currentOwner;
      currentOwner = state;
      try {
        return Boolean(autoconsent.evalSnippets[snippet].call(world));
      } catch {
        return false;
      } finally {
        currentOwner = prevOwner;
      }
    }
    // The main world is reached only to answer a prompt: a runner that only
    // looks never goes there, and neither does one paused under person control.
    if (where === "main" && answering) {
      if (controlHeld || resumePassPending || isPassPaused(state)) return "paused";
      const reply = await request({ kind: "eval", snippet, code: message.code });
      if (reply === "paused" || (reply !== true && (controlHeld || resumePassPending)))
        return "paused";
      return reply === true;
    }
    return false;
  };

  const pass = () => {
    passes += 1;
    started = performance.now();
    pausedPendingControl = false;
    resumePassPending = false;
    const generation = passes;
    const previous = activePass;
    const state = {
      generation,
      pausedByControl: false,
      sheetBlocked: false,
      clickPaused: false,
      vendorActing: false,
      heuristicActing: false,
      inOptOut: false,
      managed: false,
      cancels: new Set(),
      waitCancels: new Set(),
      ownedRules: new Map(),
    };
    activePass = state;
    if (previous) {
      for (const cancel of previous.cancels) cancel();
      previous.cancels.clear();
      previous.waitCancels.clear();
      revertOwnedRules(previous);
    }
    const desired = desiredSheet();
    const needsReconcile =
      !controlHeld &&
      (hiding.clearedUnderControl || (hiding.pendingSheets === 0 && desired !== hiding.applied));
    if (hiding.pendingSheets > 0) {
      hiding.synced = null;
      hiding.syncedPrehide = null;
    }
    hiding.pending = "";
    if (hasPrehideState()) {
      void unprehide(() => {
        if (state === activePass) state.sheetBlocked = true;
      });
    } else if (needsReconcile) {
      void sync();
    }
    let found = false;
    let heuristicsRan = false;
    let heuristicsRunning = false;
    const finishPaused = () => {
      if (state !== activePass || heuristicsRunning || state.vendorActing) return;
      if (running && !controlHeld) {
        if (resumePassPending) {
          resumePassPending = false;
          pass();
        } else {
          pausedPendingControl = true;
        }
      } else {
        settle(generation);
      }
    };
    const passPaused = () => isPassPaused(state);
    const fallBack = () => {
      if (state !== activePass || heuristicsRunning) return;
      if (passPaused()) {
        finishPaused();
        return;
      }
      if (heuristicsRan) {
        if (!state.vendorActing) settle(generation);
        return;
      }
      heuristicsRan = true;
      heuristicsRunning = true;
      void heuristicPass(generation, state, (aborted) => {
        heuristicsRunning = false;
        if (aborted) state.pausedByControl = true;
      });
    };
    const fromAutoconsent = async (message) => {
      if (state !== activePass) return;
      switch (message.type) {
        case "eval": {
          const onCancel = () => {
            void instance.receiveMessageCallback({
              type: "evalResp",
              id: message.id,
              result: false,
            });
          };
          state.cancels.add(onCancel);
          const result = await evaluate(message, state);
          state.cancels.delete(onCancel);
          if (state !== activePass) return;
          if (result === "paused") state.pausedByControl = true;
          void instance.receiveMessageCallback({
            type: "evalResp",
            id: message.id,
            result: result === true,
          });
          break;
        }
        case "popupFound":
          if (found) break;
          found = true;
          detected();
          if (controlHeld || resumePassPending || passPaused()) {
            state.pausedByControl = true;
            finishPaused();
          } else if (answering) state.vendorActing = true;
          else {
            report({ action: "left", rule: message.cmp });
            if (!heuristicsRunning) settle(generation);
          }
          break;
        case "optOutResult":
          if (!message.result) {
            await settlePending();
            if (state !== activePass) return;
            if (controlHeld || resumePassPending || passPaused()) {
              state.pausedByControl = true;
              if (state.ownedRules.size > 0) {
                await rollbackPassRules(state);
                if (state !== activePass) return;
              }
              state.vendorActing = false;
              finishPaused();
              return;
            }
            state.vendorActing = false;
            report({ action: "failed", rule: message.cmp });
            fallBack();
          }
          break;
        case "autoconsentDone":
          await settlePending();
          if (state !== activePass) return;
          if (passPaused() || controlHeld || resumePassPending) {
            state.pausedByControl = true;
            if (state.ownedRules.size > 0) {
              await rollbackPassRules(state);
              if (state !== activePass) return;
            }
            state.vendorActing = false;
            finishPaused();
            return;
          }
          state.vendorActing = false;
          state.ownedRules.clear();
          report({ action: message.isCosmetic ? "hidden" : "refused", rule: message.cmp });
          if (!heuristicsRunning) settle(generation);
          break;
        case "report":
          if (message.state.lifecycle === "optOutSucceeded") {
            await settlePending();
            if (state !== activePass) return;
            if (controlHeld || passPaused() || resumePassPending) {
              state.pausedByControl = true;
              if (state.ownedRules.size > 0) {
                await rollbackPassRules(state);
                if (state !== activePass) return;
              }
              state.vendorActing = false;
              finishPaused();
              return;
            }
            state.vendorActing = false;
            state.ownedRules.clear();
            if (!heuristicsRunning) settle(generation);
            return;
          }
          if (
            !found &&
            (message.state.findCmpAttempts >= 2 || message.state.lifecycle === "nothingDetected")
          ) {
            fallBack();
          }
          break;
        default:
          break;
      }
    };
    const instance = new AutoConsent(fromAutoconsent, null, null);
    instanceStates.set(instance, state);
    if (typeof instance.handlePopup === "function") {
      state.managed = true;
      const origHandlePopup = instance.handlePopup.bind(instance);
      instance.handlePopup = async (cmp) => {
        if (state !== activePass) return false;
        if (controlHeld || resumePassPending || passPaused()) {
          state.pausedByControl = true;
          state.vendorActing = false;
          finishPaused();
          return false;
        }
        try {
          return await origHandlePopup(cmp);
        } catch (error) {
          if (error === ABORTED) return false;
          throw error;
        }
      };
    }
    for (const action of ["doOptOut", "doOptIn"]) {
      if (typeof instance[action] === "function") {
        const origAction = instance[action].bind(instance);
        instance[action] = async () => {
          if (state !== activePass) return false;
          if (controlHeld || resumePassPending || passPaused()) {
            state.pausedByControl = true;
            state.vendorActing = false;
            finishPaused();
            return false;
          }
          state.inOptOut = true;
          try {
            return await origAction();
          } catch (error) {
            if (error === ABORTED) return false;
            throw error;
          } finally {
            state.inOptOut = false;
          }
        };
      }
    }
    if (typeof instance.doSelfTest === "function") {
      const origDoSelfTest = instance.doSelfTest.bind(instance);
      instance.doSelfTest = async () => {
        if (state !== activePass) return false;
        return origDoSelfTest();
      };
    }
    if (typeof instance.findCmp === "function") {
      const origFindCmp = instance.findCmp.bind(instance);
      instance.findCmp = async (retries) => {
        if (state !== activePass) return [];
        return origFindCmp(retries);
      };
    }
    if (typeof instance.waitForPopup === "function") {
      const origWaitForPopup = instance.waitForPopup.bind(instance);
      instance.waitForPopup = async (cmp, retries, interval) => {
        if (state !== activePass) return false;
        const open = await origWaitForPopup(cmp, retries, interval);
        return state === activePass && open;
      };
    }
    if (typeof instance.prehideElements === "function") {
      const origPrehideElements = instance.prehideElements.bind(instance);
      instance.prehideElements = () => {
        if (state !== activePass || controlHeld || resumePassPending || passPaused()) return false;
        return origPrehideElements();
      };
    }
    if (typeof instance.start === "function") {
      const origStart = instance.start.bind(instance);
      instance.start = () => {
        if (state !== activePass) return;
        origStart();
      };
    }
    installCmpGuards(instance);
    instance.domActions = new (guarded(instance.domActions.constructor, state))(instance);
    void instance.receiveMessageCallback({
      type: "initResp",
      config: config(),
      rules: { autoconsent: [], compact: kept },
    });
    installCmpGuards(instance);
    // A vendor detected without its prompt showing falls back too.
    const cancelFallback = () => clearTimeout(fallbackTimer);
    const fallbackTimer = setTimeout(() => {
      state.cancels.delete(cancelFallback);
      if (state === activePass && !found) fallBack();
    }, 3000);
    state.cancels.add(cancelFallback);
    selectors ??= detectionSelectors(instance);
  };

  // Every selector by which a rule detects or pre-hides its prompt, in
  // unions of 100, those the browser does not parse left out.
  const detectionSelectors = (instance) => {
    const steps = (list) =>
      (list ?? []).flatMap((step) =>
        [step.exists, step.visible].filter((s) => typeof s === "string"),
      );
    const all = new Set(
      instance.rules.flatMap((rule) => [
        ...(rule.prehideSelectors ?? []),
        ...steps(rule.rule?.detectCmp),
      ]),
    );
    const scratch = document.createElement("div");
    const valid = [...all].filter((selector) => {
      try {
        scratch.matches(selector);
        scratch.querySelector(selector);
        return true;
      } catch {
        return false;
      }
    });
    const unions = [];
    for (let start = 0; start < valid.length; start += 100)
      unions.push(valid.slice(start, start + 100).join(","));
    return unions;
  };

  // Text, buttons and light-DOM roots, through open shadow roots too.
  const textOf = (element) => {
    let text = element.innerText ?? "";
    if (element.shadowRoot) {
      for (const child of element.shadowRoot.children) text += `\n${textOf(child)}`;
    }
    for (const host of element.querySelectorAll("*")) {
      if (host.shadowRoot)
        for (const child of host.shadowRoot.children) text += `\n${textOf(child)}`;
    }
    return text;
  };
  const BUTTONS = 'button, input[type="button"], input[type="submit"], a, [role="button"]';
  const buttonsOf = (root) => {
    const found = [...root.querySelectorAll(BUTTONS)];
    if (root.shadowRoot) found.push(...buttonsOf(root.shadowRoot));
    for (const host of root.querySelectorAll("*"))
      if (host.shadowRoot) found.push(...buttonsOf(host.shadowRoot));
    return found;
  };
  const visible = (element) =>
    element.checkVisibility({ visibilityProperty: true }) &&
    element.getBoundingClientRect().width > 0 &&
    element.getBoundingClientRect().height > 0;
  const promptLike = (element) => {
    if (element.matches('dialog[open], [role="dialog"], [role="alertdialog"], [aria-modal="true"]'))
      return visible(element);
    const position = getComputedStyle(element).position;
    return (position === "fixed" || position === "sticky") && visible(element);
  };
  // The outermost prompt-like element of the document; a frame's whole body.
  const findPrompt = () => {
    if (!top) {
      const body = document.body;
      return body && !answered.has(body) && visible(body) ? body : null;
    }
    const deadline = performance.now() + 100;
    const candidates = [];
    const visit = (root) => {
      const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT, {
        acceptNode(node) {
          if (node.shadowRoot) visit(node.shadowRoot);
          if (answered.has(node) || !promptLike(node)) return NodeFilter.FILTER_SKIP;
          candidates.push(node);
          return NodeFilter.FILTER_REJECT;
        },
      });
      while (walker.nextNode() !== null && performance.now() < deadline);
    };
    if (document.body) visit(document.body);
    return (
      candidates.find((candidate) => {
        const text = textOf(candidate);
        return (
          text.trim() !== "" &&
          !heuristics.isExcludedPopup(text) &&
          heuristics.checkHeuristicPatterns(text).patterns.length > 0
        );
      }) ?? null
    );
  };
  // The light-DOM element that holds `element`, its shadow hosts climbed.
  const lightOf = (element) => {
    let node = element;
    while (node.getRootNode() instanceof ShadowRoot) node = node.getRootNode().host;
    return node;
  };
  const selectorOf = (element) => {
    const path = [];
    for (let node = element; node instanceof Element; node = node.parentElement) {
      if (node.id !== "" && document.querySelectorAll(`#${CSS.escape(node.id)}`).length === 1) {
        path.unshift(`#${CSS.escape(node.id)}`);
        break;
      }
      if (node.parentElement === null) {
        path.unshift(node.localName);
        break;
      }
      const index = [...node.parentElement.children]
        .filter((sibling) => sibling.localName === node.localName)
        .indexOf(node);
      if (index < 0) {
        path.unshift(node.localName);
        break;
      }
      path.unshift(`${node.localName}:nth-of-type(${index + 1})`);
    }
    return path.join(" > ");
  };
  // A prompt leaves the content readable when it covers less than half the
  // viewport and neither it nor a full-viewport backdrop lies at its centre.
  const readable = (element) => {
    const area = (box) =>
      Math.max(0, Math.min(box.right, innerWidth) - Math.max(box.left, 0)) *
      Math.max(0, Math.min(box.bottom, innerHeight) - Math.max(box.top, 0));
    const viewport = innerWidth * innerHeight;
    if (area(element.getBoundingClientRect()) >= viewport / 2) return false;
    const centre = document.elementFromPoint(innerWidth / 2, innerHeight / 2);
    if (centre === null) return true;
    if (element.contains(centre)) return false;
    return !(
      getComputedStyle(centre).position === "fixed" &&
      area(centre.getBoundingClientRect()) >= 0.9 * viewport
    );
  };
  // A prompt offers payment instead of a refusal when one of its buttons asks
  // for a subscription or a payment.
  const PAYING =
    /subscri|abonn|\bpay\b|\bpaid\b|bezahl|payer|pagar|pagare|zahlen|\bpur\b|[€$£]\s?\d|\d\s?[€$£]/i;
  const paying = (buttons) =>
    buttons.some((button) => button.regexClassification !== "accept" && PAYING.test(button.text));
  const gone = async (element) => {
    for (let waited = 0; waited < 2000; waited += 100) {
      if (!element.isConnected || !visible(element)) return true;
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
    return false;
  };

  const heuristicPass = async (generation, state, onDone) => {
    let abortedForPause = false;
    try {
      abortedForPause = (await heuristicLook(generation, state)) === "paused";
    } finally {
      onDone(abortedForPause);
      if (state === activePass && !state.vendorActing) {
        if (running && !controlHeld) {
          if (resumePassPending) {
            resumePassPending = false;
            pass();
          } else if (abortedForPause || isPassPaused(state)) {
            pausedPendingControl = true;
          } else {
            settle(generation);
          }
        } else {
          settle(generation);
        }
      }
    }
  };
  const hidePrompt = async (prompt, light, selector, generation, state) => {
    const css = `${selector} { display: none !important; }`;
    const hidePromise = hide(light, css, undefined, state);
    const token = hiding.ruleToken;
    const hidden = await hidePromise;
    const survived = hidden && hiding.ruleTokens.get(light) === token;
    if (generation !== passes) {
      if (survived) void unhide(light, state);
      return undefined;
    }
    if (controlHeld || resumePassPending || isPassPaused(state) || !survived) {
      if (survived) {
        await unhide(light, state);
        if (generation !== passes) return undefined;
      }
      answered.delete(prompt);
      return "paused";
    }
    state.ownedRules.delete(light);
    report({ action: "hidden", rule: "heuristic" });
    return undefined;
  };
  const heuristicLook = async (generation, state) => {
    if (controlHeld) return undefined;
    const prompt = findPrompt();
    if (prompt === null || generation !== passes) return undefined;
    detected();
    answered.add(prompt);
    const isLive = () => generation === passes;
    state.heuristicActing = true;
    try {
      const text = textOf(prompt);
      if (
        heuristics.isExcludedPopup(text) ||
        heuristics.checkHeuristicPatterns(text).patterns.length === 0
      )
        return undefined;
      const buttons = buttonsOf(prompt)
        .filter(visible)
        .map((element) => ({ element, text: element.innerText || element.value || "" }));
      heuristics.classifyButtons(buttons);
      const refusal = buttons.find((button) => button.regexClassification === "reject");
      if (!answering && refusal !== undefined) {
        report({ action: "left", rule: "heuristic" });
        return undefined;
      }
      if (refusal !== undefined) {
        const landed = await trusted(refusal.element, undefined, isLive);
        if (generation !== passes) return undefined;
        if (landed === true) {
          const verified = await gone(prompt);
          if (generation !== passes) return undefined;
          report({ action: "refused", rule: "heuristic", verified });
          return undefined;
        }
        if (landed === "paused" || controlHeld || resumePassPending) {
          answered.delete(prompt);
          return "paused";
        }
        report({ action: "failed", rule: "heuristic" });
      }
      // No refusal, or one that did not go through: the Decision provider is
      // asked when the Run has one; then the wall test. For a framed prompt
      // with no refusal, the engine judges obstruction and payment against the
      // top document rather than trusting the child frame's own dimensions.
      const light = lightOf(prompt);
      const selector = selectorOf(light);
      if (!top) {
        if (refusal !== undefined) {
          report({ action: "left", rule: "heuristic" });
          return undefined;
        }
        const pays = paying(buttons);
        const reason = pays ? "pays" : "covers";
        const decision = await request({ kind: "frame_prompt", pays, selector });
        if (generation !== passes) return undefined;
        if (controlHeld || resumePassPending || decision === "paused") {
          answered.delete(prompt);
          return "paused";
        }
        if (decision === "read") return undefined;
        if (decision === "hide")
          return await hidePrompt(prompt, light, selector, generation, state);
        if (decision === "accept") {
          const acceptance = buttons.find((button) => button.regexClassification === "accept");
          const landed =
            acceptance !== undefined ? await trusted(acceptance.element, undefined, isLive) : false;
          if (generation !== passes) return undefined;
          if (landed === true) {
            const verified = await gone(prompt);
            if (generation !== passes) return undefined;
            report({ action: "accepted", rule: "heuristic", reason, verified });
            return undefined;
          }
          if (landed === "paused" || controlHeld || resumePassPending) {
            answered.delete(prompt);
            return "paused";
          }
          report({ action: "wall", rule: "heuristic", reason });
          return undefined;
        }
        if (decision === "block") {
          report({ action: "wall", rule: "heuristic", reason });
          return undefined;
        }
        report({ action: "left", rule: "heuristic" });
        return undefined;
      }
      const pays = refusal === undefined && paying(buttons);
      if (!pays && readable(light)) {
        if (controlHeld || resumePassPending) {
          answered.delete(prompt);
          return "paused";
        }
        if (answering) return await hidePrompt(prompt, light, selector, generation, state);
        report({ action: "left", rule: "heuristic" });
        return undefined;
      }
      // A prompt whose refusal did not go through offers one: no wall.
      if (refusal !== undefined) {
        report({ action: "left", rule: "heuristic" });
        return undefined;
      }
      // A consent wall: read past first when `wall.domains` covers the domain
      // and content is served; accept only where answering is enabled, content
      // stays withheld, and `consent.domains` approves; else `consent_required`.
      const reason = pays ? "pays" : "covers";
      const decision = await request({ kind: "wall", reason, selector });
      if (generation !== passes) return undefined;
      if (controlHeld || resumePassPending || decision === "paused") {
        answered.delete(prompt);
        return "paused";
      }
      if (decision === "read") return undefined;
      if (decision === "accept") {
        const acceptance = buttons.find((button) => button.regexClassification === "accept");
        const landed =
          acceptance !== undefined ? await trusted(acceptance.element, undefined, isLive) : false;
        if (generation !== passes) return undefined;
        if (landed === true) {
          const verified = await gone(prompt);
          if (generation !== passes) return undefined;
          report({ action: "accepted", rule: "heuristic", reason, verified });
          return undefined;
        }
        if (landed === "paused" || controlHeld || resumePassPending) {
          answered.delete(prompt);
          return "paused";
        }
      }
      report({ action: "wall", rule: "heuristic", reason });
      return undefined;
    } finally {
      state.heuristicActing = false;
    }
  };

  // Detection starts again when the DOM gains what a rule or the heuristics
  // would detect, once no pass is acting.
  let added = new Set();
  let scheduled = 0;
  const recheck = () => {
    const nodes = [...added].filter((node) => node instanceof Element && node.isConnected);
    added = new Set();
    if (
      hiding.pending !== "" &&
      !controlHeld &&
      !pausedPendingControl &&
      !resumePassPending &&
      !isPassPaused()
    )
      prehide(hiding.pending);
    if (
      isActing() ||
      pausedPendingControl ||
      resumePassPending ||
      isPassPaused() ||
      nodes.length === 0 ||
      performance.now() - started < 1000
    )
      return;
    const ruleDetects = (node, union) => {
      try {
        return node.matches(union) || node.querySelector(union) !== null;
      } catch {
        return false;
      }
    };
    const found = nodes.some(
      (node) =>
        (selectors ?? []).some((union) => ruleDetects(node, union)) ||
        heuristics.checkHeuristicPatterns(textOf(node).slice(0, 10000)).patterns.length > 0,
    );
    if (found) pass();
  };
  const watch = () => {
    new MutationObserver((records) => {
      for (const record of records) for (const node of record.addedNodes) added.add(node);
      for (const record of records) if (record.type === "attributes") added.add(record.target);
      clearTimeout(scheduled);
      scheduled = setTimeout(recheck, 300);
    }).observe(document.documentElement, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ["class", "style", "hidden", "open"],
    });
  };

  // While a person holds Live view control, listen in capture phase for their
  // trusted click on a consent prompt button and report it after the page's
  // own click handlers run so the engine can diff cookies/storage (ADR 0048).
  const onPersonClick = (event) => {
    if (!controlHeld || !event.isTrusted) return;
    const raw = event.composedPath?.()?.[0] ?? event.target;
    if (!(raw instanceof Element)) return;
    const button = raw.closest(BUTTONS) ?? raw;
    const prompt = findPrompt();
    const inPrompt = prompt !== null && (prompt.contains(button) || prompt.contains(raw));
    const vendorAncestor = (selectors ?? []).some((union) => {
      try {
        return raw.closest(union) !== null;
      } catch {
        return false;
      }
    });
    if (!inPrompt && !vendorAncestor) return;
    const text = (
      button.innerText ||
      button.value ||
      button.getAttribute("aria-label") ||
      ""
    ).trim();
    if (text === "") return;
    const classified = [{ element: button, text }];
    heuristics.classifyButtons(classified);
    let answer = null;
    if (classified[0].regexClassification === "accept") answer = "accepted";
    else if (classified[0].regexClassification === "reject") answer = "refused";
    else if (/\b(?:accept|agree|allow|consent|ok|got it|continue)\b/i.test(text))
      answer = "accepted";
    else if (/\b(?:reject|decline|refuse|deny|necessary only|essential only)\b/i.test(text))
      answer = "refused";
    if (answer === null) return;
    if (prompt !== null) answered.add(prompt);
    const url = location.href;
    const rule = vendorAncestor ? "vendor" : "heuristic";
    const seq = controlSeq;
    setTimeout(() => {
      send(
        seq > 0
          ? { kind: "person_answer", url, answer, rule, control_seq: seq }
          : { kind: "person_answer", url, answer, rule },
      );
    }, 0);
  };
  const setControlState = (next) => {
    if (next === controlHeld) return;
    controlHeld = next;
    if (next) {
      document.addEventListener("click", onPersonClick, true);
      hiding.pending = "";
      wakeOptOutWaits(activePass);
      if (hasPrehideState()) {
        if (revertOwnedRules(activePass) && activePass && activePass.generation === passes) {
          activePass.sheetBlocked = true;
        }
        void unprehide();
      } else if (activePass && activePass.vendorActing && activePass.ownedRules.size > 0) {
        if (revertOwnedRules(activePass)) {
          activePass.sheetBlocked = true;
          if (hiding.applied !== desiredSheet()) void syncAfterRollback();
        }
      }
    } else {
      document.removeEventListener("click", onPersonClick, true);
    }
  };

  const begin = () => {
    pass();
    if (document.documentElement !== null) watch();
    else document.addEventListener("DOMContentLoaded", watch, { once: true });
  };
  let running = false;
  world[KEY] = {
    // Starts the runner, reporting through the binding `name`, answering
    // prompts unless `answers` is false, and pausing clicks while `paused` is
    // true (ordered by monotonic `seq`).
    start(name, answers, paused, seq) {
      if (running) return "started";
      running = true;
      answering = answers !== false;
      if (paused !== undefined && acceptControlSeq(seq)) setControlState(Boolean(paused));
      binding = world[name];
      for (const text of queued.splice(0)) binding(text);
      begin();
      return "started";
    },
    // Pauses or resumes the runner's clicks when a person takes or hands back
    // Live view control (ADR 0048), ordered by monotonic `seq`.
    setControl(paused, seq) {
      if (!acceptControlSeq(seq)) return "stale";
      const next = Boolean(paused);
      const changed = next !== controlHeld;
      if (changed) setControlState(next);
      if (next) {
        resumePassPending = false;
        wakeOptOutWaits(activePass);
        if (pausedPendingControl) {
          pausedPendingControl = false;
          settle(passes);
        }
      }
      if (!changed) {
        if (!next && running) {
          const activePassPaused = isPassPaused();
          if (isActing()) {
            resumePassPending = true;
            wakeOptOutWaits(activePass);
          } else if (pausedPendingControl || activePassPaused || waiting.size > 0) {
            pausedPendingControl = false;
            resumePassPending = false;
            pass();
          } else if (hiding.prehide === "" && hiding.pending === "" && hasPrehideState()) {
            if (hiding.pendingSheets > 0) {
              hiding.synced = null;
              hiding.syncedPrehide = null;
            }
            void unprehide();
          }
        }
        return "unchanged";
      }
      if (!next && running) {
        pausedPendingControl = false;
        if (isActing()) {
          resumePassPending = true;
          wakeOptOutWaits(activePass);
        } else {
          resumePassPending = false;
          pass();
        }
      }
      return next ? "paused" : "resumed";
    },
    // A route change of a single-page app: detection starts again.
    restart() {
      if (running && !isActing() && !pausedPendingControl && !resumePassPending && !isPassPaused())
        pass();
      return "restarted";
    },
    // Where the document's first pass stands, which a navigation's call asks
    // once its document loaded: `settled` once it ended; `detecting` while it
    // acts on a prompt, or when the page shows one a rule or the heuristics
    // would detect; `none` otherwise, and before the runner started.
    detecting() {
      if (!running) return "none";
      if (firstSettled) return "settled";
      if (firstDetected || isActing()) return "detecting";
      const vendor = (selectors ?? []).some((union) => matches(union));
      return vendor || (top && findPrompt() !== null) ? "detecting" : "none";
    },
    // The engine's answer to request `id`.
    answer(id, value) {
      const resolve = waiting.get(id);
      waiting.delete(id);
      resolve?.(value);
      return true;
    },
  };
}
