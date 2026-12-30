// The guard's check and arm (ADR 0019), called in the guard's isolated world
// with `Runtime.callFunctionOn`: one round trip that observes the target once
// a frame until it is unique, actionable, and stable in geometry and semantic
// identity across independent observations (even without animation metadata),
// or until `slice` milliseconds pass, and answers what it saw last. A ready
// pointer target gets the interception listener armed on the window, which
// rechecks verified identity at input and cancels events that would land on
// another element or a materially changed substitute; a ready text target gets
// the focus, and for `fill`/`clear` its text selected; for `scroll`, the last
// of the matches, which need not be unique, is scrolled to the top of the view
// once it is visible (a scroll collection's step). Wrong-kind targets fail at
// once with `unsupported` after following `<label>` to its control (ADR 0085).
// `force` skips actionability checks and interception arming while keeping
// uniqueness and target-kind validation (ADRs 0023 and 0085). A locator wait
// (ADR 0080) passes a state for `action` instead, `attached`, `detached`,
// `visible`, `hidden`, `all_hidden`, `enabled`, or `count` with its `min` and
// `max`, and the check only observes the matches until they are in it.
// Non-waiting questions (`is_visible`, `is_hidden`, `any_visible`, `count_now`)
// answer immediately without waiting. CDP sends this one function, so its
// helpers live inside it.
// eslint-disable-next-line no-unused-vars -- `Runtime.callFunctionOn` calls it
async function check(
  {
    selector,
    by,
    steps,
    test_id_attribute,
    handle,
    action,
    events,
    slice,
    min,
    max,
    human_scroll,
    click_offsets,
    force,
    options,
    file_count,
    expected_identity,
    fast_miss,
    locator_handlers,
  },
  resolveLocator,
  bail,
) {
  const world = globalThis;
  // The arm's key, in the guard's world's own registry, which no page sees.
  const ARM = Symbol.for("goodfetch.guard.arm");
  // The locator waits' states and non-waiting questions, whose checks arm
  // nothing and leave a gesture's arm in place.
  const WAITS = [
    "attached",
    "detached",
    "visible",
    "hidden",
    "all_hidden",
    "enabled",
    "count",
    "capture",
  ];
  const QUESTIONS = [
    "is_visible",
    "is_hidden",
    "any_visible",
    "count_now",
    "describe_matches",
    "collect_eval",
  ];
  // An arm a cancelled call left behind never outlives the next check.
  if (!WAITS.includes(action) && !QUESTIONS.includes(action)) world[ARM]?.disarm();
  const end = performance.now() + slice;
  const VOID = "area base br col embed hr img input link meta source track wbr".split(" ");
  const FILLABLE = ["", ..."email number password search tel text url".split(" ")];
  // The inputs whose value a person picks rather than types: `fill` sets it.
  const PICKED = "color date datetime-local month range time week".split(" ");
  const LABELABLE = "button input meter output progress select textarea".split(" ");
  const ARIA_CHECKABLE = "checkbox radio switch menuitemcheckbox menuitemradio".split(" ");
  const clip = (s, n) => (s.length > n ? `${s.slice(0, n - 1)}…` : s);
  const describe = (el) => {
    if (!el) return "nothing";
    const attrs = [...el.attributes]
      .filter((a) => a.name !== "style")
      .map((a) => (a.value ? ` ${a.name}="${clip(a.value, 50)}"` : ` ${a.name}`))
      .join("");
    const open = `<${el.localName}${attrs}>`;
    if (VOID.includes(el.localName)) return open;
    // Cut before it is normalized: a large element's text is read once.
    const text = clip((el.textContent ?? "").slice(0, 200).replace(/\s+/g, " ").trim(), 50);
    return `${open}${text}</${el.localName}>`;
  };
  // Follow a `<label>`, or a non-interactive descendant inside one, to its
  // associated control (Playwright 1.64.1 / ADR 0085).
  const retargetLabel = (el) => {
    if (el.localName === "label") return el.control ?? el;
    const label = el.closest("label");
    if (!label?.control) return el;
    if (
      LABELABLE.includes(el.localName) ||
      el.isContentEditable ||
      el.localName === "a" ||
      el.hasAttribute("role")
    ) {
      return el;
    }
    let cur = el.parentElement;
    while (cur && cur !== label) {
      if (LABELABLE.includes(cur.localName) || cur.isContentEditable || cur.localName === "a") {
        return el;
      }
      cur = cur.parentElement;
    }
    return label.control;
  };
  // CSS and composed locator steps, inside open shadow roots too (ADR 0085).
  const shown = (el) => {
    const b = el.getBoundingClientRect();
    return b.width > 0 && b.height > 0 && getComputedStyle(el).visibility === "visible";
  };
  const query = () => {
    if (handle !== undefined) {
      const el = world[Symbol.for("goodfetch.guard.targets")]?.get(handle);
      return el?.isConnected ? [el] : [];
    }
    return resolveLocator(document, selector, steps, shown, by, test_id_attribute);
  };
  const disabled = (el) => el.matches(":disabled") || el.closest('[aria-disabled="true"]') !== null;
  const fillableKind = (el) =>
    el.isContentEditable ||
    el.localName === "textarea" ||
    (el.localName === "input" && (FILLABLE.includes(el.type) || PICKED.includes(el.type)));
  const editable = (el) =>
    el.isContentEditable ||
    (el.localName === "textarea" && !el.readOnly) ||
    (el.localName === "input" &&
      (FILLABLE.includes(el.type) || PICKED.includes(el.type)) &&
      !el.readOnly);
  const checkableKind = (el) => {
    if (el.localName === "input" && el.type === "checkbox") return "native_checkbox";
    if (el.localName === "input" && el.type === "radio") return "native_radio";
    const raw = el.getAttribute("role");
    if (!raw) return null;
    for (const tok of raw.trim().toLowerCase().split(/\s+/)) {
      if (ARIA_CHECKABLE.includes(tok)) {
        return tok === "radio" || tok === "menuitemradio" ? "aria_radio" : "aria_checkbox";
      }
    }
    return null;
  };
  const isChecked = (el, kind) =>
    kind === "native_checkbox" || kind === "native_radio"
      ? Boolean(el.checked)
      : el.getAttribute("aria-checked") === "true";
  const STABLE_FRAMES = 2;
  const STABLE_MS = 32;
  const semanticIdentity = (el, ctrl) =>
    resolveLocator(el, null, null, shown, { kind: "identity", control: ctrl }, test_id_attribute);
  const sameIdentity = (a, b) =>
    a !== null &&
    b !== null &&
    a.tag === b.tag &&
    a.role === b.role &&
    a.type === b.type &&
    a.name === b.name;
  const describeIdentity = (id) =>
    `${id.role ?? id.tag}${id.type ? `[${id.type}]` : ""}${id.name ? ` "${clip(id.name, 40)}"` : ""}`;
  const boxKey = (box) =>
    `${Math.round(box.left * 100)},${Math.round(box.top * 100)},${Math.round(box.width * 100)},${Math.round(box.height * 100)}`;
  const firstBox = (element) => {
    for (const rect of element.getClientRects()) {
      if (rect.width > 0 && rect.height > 0) return rect;
    }
    return element.getBoundingClientRect();
  };
  const centreOf = (rect) => ({
    x: rect.left + rect.width / 2,
    y: rect.top + rect.height / 2,
  });
  let stable = null;
  let scrolledFor = null;
  // The last match a scroll waits on, and the frames it has stayed last.
  let settle = null;
  let frames = 0;
  const waiting = (step, observed) => {
    if (step !== "stable") stable = null;
    return { state: "waiting", step, observed };
  };
  const notUnique = (list) => ({
    ...waiting("unique", `${list.length} elements match`),
    matches: list,
  });
  const notVis = (el) => waiting("visible", `${describe(el)} is not visible`);
  const isDis = (el) => waiting("enabled", `${describe(el)} is disabled`);
  const observeStability = (element, box, identity) => {
    const at = boxKey(box);
    const now = performance.now();
    if (
      stable === null ||
      stable.element !== element ||
      stable.at !== at ||
      !sameIdentity(stable.identity, identity)
    ) {
      stable = { element, at, identity, since: now, frames: 0 };
      return waiting("stable", `${describe(element)} is moving`);
    }
    stable.frames += 1;
    if (stable.frames < STABLE_FRAMES || now - stable.since < STABLE_MS) {
      return waiting("stable", `${describe(element)} is moving`);
    }
    return null;
  };
  const scrollAlign = (el, block, inline = block) =>
    el.scrollIntoView({ block, inline, behavior: "instant" });
  const selectContents = (el) => {
    const range = document.createRange();
    range.selectNodeContents(el);
    const selection = getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
  };
  const emitChange = (el) => {
    el.dispatchEvent(new Event("input", { bubbles: true, composed: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
  };
  const unsupported = (accepts, foundElement) => ({
    state: "unsupported",
    accepts,
    found: describe(foundElement),
  });
  const storeEval = (v) => {
    const k = Symbol.for("goodfetch.guard.evalTargets");
    const s = Symbol.for("goodfetch.guard.evalSeq");
    const id = (world[s] ?? 0) + 1;
    world[s] = id;
    const m = (world[k] ??= new Map());
    // Cap live eval handles and expire stale entries so cancelled or timed-out
    // captures never retain detached DOM trees until navigation (STYLE.md).
    while (m.size >= 64) {
      const oldest = m.entries().next().value;
      if (!oldest) break;
      clearTimeout(oldest[1].t);
      m.delete(oldest[0]);
    }
    m.set(id, { v, t: setTimeout(() => m.delete(id), 3e4) });
    return id;
  };
  // A locator wait's state, which acts on nothing.
  const reached = (found) => {
    const count = found.length;
    if (action === "count") {
      return (min === undefined || count >= min) && (max === undefined || count <= max)
        ? { state: "ready", count }
        : waiting("count", `${count} elements match`);
    }
    if (action === "detached") {
      return count === 0 ? { state: "ready" } : waiting("detached", `${count} elements match`);
    }
    if (action === "capture") {
      if (count > 1) return notUnique(found);
      if (count === 0) return waiting("attached", "no element matches");
      return { state: "captured", eval_handle: storeEval(found[0]) };
    }
    if (action === "all_hidden") {
      const visible = found.find(shown);
      return visible === undefined
        ? { state: "ready" }
        : waiting("hidden", `${describe(visible)} is visible`);
    }
    if (count > 1) return notUnique(found);
    const element = found[0];
    if (action === "hidden") {
      return element === undefined || !shown(element)
        ? { state: "ready" }
        : waiting("hidden", `${describe(element)} is visible`);
    }
    if (element === undefined) return waiting("attached", "no element matches");
    if (action === "visible" && !shown(element)) return notVis(element);
    if (action === "enabled") {
      const control = retargetLabel(element);
      if (disabled(control)) return isDis(control);
    }
    return { state: "ready" };
  };
  const observe = () => {
    let found;
    try {
      // A visible overlay of a locator handler interrupts an action first.
      if (!WAITS.includes(action) && !QUESTIONS.includes(action))
        for (const [index, h] of (locator_handlers ?? []).entries())
          if (
            resolveLocator(document, h.selector, h.steps, shown, h.by, test_id_attribute).some(
              shown,
            )
          )
            return { state: "handler", index };
      found = query();
    } catch (error) {
      return {
        state: "invalid",
        selector: error?.goodfetchSelector,
        message: String(error?.message ?? error),
      };
    }
    if (bail && bail()) {
      return waiting("stable", "DOM mutated");
    }
    if (WAITS.includes(action)) return reached(found);
    if (action === "count_now") {
      return { state: "count", count: found.length };
    }
    if (action === "collect_eval") {
      if (found.length === 0) return { state: "captured_all", eval_handle: 0, count: 0 };
      return { state: "captured_all", eval_handle: storeEval(found), count: found.length };
    }
    if (action === "describe_matches") return notUnique(found);
    if (action === "any_visible") {
      return { state: "answer", value: found.some(shown) };
    }
    if (QUESTIONS.includes(action)) {
      if (found.length > 1) return notUnique(found);
      const visible = found.length === 1 && shown(found[0]);
      return { state: "answer", value: action === "is_visible" ? visible : !visible };
    }
    if (found.length === 0) return waiting("attached", "no element matches");
    if (action === "scroll") {
      const last = found.at(-1);
      if (!shown(last)) {
        settle = null;
        return notVis(last);
      }
      // Scroll only once the same element has stayed the last match for two
      // frames, so IntersectionObserver sees newly appended items push any
      // sentinel offscreen first; a new last match starts over.
      if (settle !== last) {
        settle = last;
        frames = 0;
      }
      if (frames++ < 2) return waiting("stable", `${describe(last)} is settling`);
      scrollAlign(last, "start", "nearest");
      return { state: "scrolled" };
    }
    if (found.length > 1) return notUnique(found);
    const element = found[0];
    const control = retargetLabel(element);

    // Immediate target-kind checks (ADR 0085): fail at once before any wait,
    // after following `<label>` to its control, even under `force`.
    if ((action === "fill" || action === "clear") && !fillableKind(control)) {
      return unsupported("an <input>, <textarea>, or [contenteditable] element", control);
    }
    if (action === "select_option" && control.localName !== "select") {
      return unsupported("a <select> element", control);
    }
    if (action === "set_input_files") {
      if (control.localName !== "input" || control.type !== "file") {
        return unsupported('an <input type="file"> element', control);
      }
      if ((file_count ?? 0) > 1 && !control.multiple) {
        return unsupported('an <input type="file" multiple> element for multiple files', control);
      }
    }
    let checkKind = null;
    if (action === "check" || action === "uncheck") {
      checkKind = checkableKind(control);
      if (checkKind === null) {
        return unsupported("a checkbox, radio button, or ARIA checkable control", control);
      }
      if (action === "uncheck" && (checkKind === "native_radio" || checkKind === "aria_radio")) {
        return unsupported("a checkbox or switch (radio buttons cannot be unchecked)", control);
      }
    }

    // Immediate non-pointer actions.
    if (action === "focus") {
      element.focus();
      return { state: "done" };
    }
    if (action === "blur") {
      element.blur();
      return { state: "done" };
    }
    if (action === "scroll_into_view_if_needed") {
      const box = firstBox(element);
      const identity = semanticIdentity(element, control);
      if (!force) {
        const unstable = observeStability(element, box, identity);
        if (unstable !== null) return unstable;
      }
      const inView =
        box.top >= 0 && box.left >= 0 && box.bottom <= innerHeight && box.right <= innerWidth;
      if (!inView) {
        if (human_scroll && !force) {
          const { x, y } = centreOf(box);
          return {
            state: "scroll",
            dx: x - innerWidth / 2,
            dy: y - innerHeight / 2,
            width: innerWidth,
            height: innerHeight,
          };
        }
        scrollAlign(element, "center");
      }
      return { state: "done" };
    }
    if (action === "select_text") {
      if (!force && !shown(control)) return notVis(control);
      if (control.localName === "input" || control.localName === "textarea") {
        control.focus();
        control.select();
      } else {
        selectContents(control);
      }
      return { state: "done" };
    }
    if (action === "set_input_files") {
      if (!force && disabled(control)) return isDis(control);
      world[Symbol.for("goodfetch.guard.fileInput")] = control;
      return { state: "file_input_ready" };
    }
    if (action === "select_option") {
      if (!force && !shown(control)) return notVis(control);
      if (!force && disabled(control)) return isDis(control);
      const opts = [...control.options];
      const matched = [];
      for (const wanted of options ?? []) {
        const option = opts.find((opt, index) => {
          if (wanted.index !== undefined && index !== wanted.index) return false;
          if (wanted.value !== undefined && opt.value !== wanted.value) return false;
          if (
            wanted.label !== undefined &&
            opt.label !== wanted.label &&
            opt.label.trim() !== wanted.label.trim() &&
            (opt.textContent ?? "").trim() !== wanted.label.trim()
          ) {
            return false;
          }
          return true;
        });
        if (!option) {
          return waiting(
            "attached",
            `no option matching ${JSON.stringify(wanted)} in ${describe(control)}`,
          );
        }
        matched.push(option);
      }
      if (control.multiple) {
        const chosen = new Set(matched);
        for (const opt of opts) opt.selected = chosen.has(opt);
      } else if (matched.length === 0) {
        control.selectedIndex = -1;
      } else {
        for (const opt of opts) opt.selected = opt === matched[0];
      }
      emitChange(control);
      return {
        state: "selected",
        values: [...control.selectedOptions].map((opt) => opt.value),
      };
    }

    // Text / keyboard actions.
    if (
      action === "fill" ||
      action === "clear" ||
      action === "text" ||
      action === "press_sequentially"
    ) {
      const target = action === "fill" || action === "clear" ? control : element;
      if (!force) {
        if (!shown(target)) return notVis(target);
        if (disabled(control)) return isDis(control);
        if ((action === "fill" || action === "clear") && !editable(target)) {
          return waiting("editable", `${describe(target)} is not editable`);
        }
      }
      target.focus();
      const frame_url = location.href;
      const password = target.localName === "input" && target.type === "password";
      if (
        (action === "fill" || action === "clear") &&
        target.localName === "input" &&
        PICKED.includes(target.type)
      ) {
        world[Symbol.for("goodfetch.guard.fill")] = target;
        return { state: "focused", set_value: true, frame_url };
      }
      if (action === "fill" || action === "clear") {
        if (target.isContentEditable) {
          selectContents(target);
        } else {
          target.select();
        }
        return { state: "focused", password, frame_url };
      }
      return { state: "focused", password, frame_url };
    }

    // Pointer actions: `pointer`, `tap`, `hover`, `check`, `uncheck`,
    // `drag_source`, `drag_target`.
    if (!force) {
      if (!shown(element)) return notVis(element);
      if (
        (action === "pointer" || action === "tap" || action === "check" || action === "uncheck") &&
        disabled(control)
      ) {
        return isDis(control);
      }
    }
    if (
      (action === "check" || action === "uncheck") &&
      isChecked(control, checkKind) === (action === "check")
    ) {
      return { state: "done" };
    }
    let box = firstBox(element);
    let { x, y } = centreOf(box);
    let centered = false;
    if (x < 0 || y < 0 || x >= innerWidth || y >= innerHeight) {
      if (human_scroll && !force) {
        return {
          state: "scroll",
          dx: x - innerWidth / 2,
          dy: y - innerHeight / 2,
          width: innerWidth,
          height: innerHeight,
        };
      }
      scrollAlign(element, "center");
      centered = true;
      box = firstBox(element);
      ({ x, y } = centreOf(box));
      if (!force) {
        stable = null;
        return waiting("stable", `${describe(element)} was scrolled into view`);
      }
    }
    if (force) {
      return { state: "armed", x, y, width: innerWidth, height: innerHeight, forced: true };
    }
    const identity = semanticIdentity(element, control);
    if (expected_identity && !sameIdentity(identity, expected_identity)) {
      return waiting(
        "receives_events",
        `${describe(control)} changed materially from ${describeIdentity(expected_identity)} to ${describeIdentity(identity)}`,
      );
    }
    const root = element.getRootNode();
    const hitAt = (px, py) =>
      (typeof root.elementFromPoint === "function" ? root : document).elementFromPoint(px, py);
    const hitsTarget = (hit) => hit !== null && (hit === element || element.contains(hit));
    let hit = hitAt(x, y);
    if (!hitsTarget(hit) && scrolledFor !== element) {
      scrolledFor = element;
      const alignments = centered ? ["start", "end"] : ["start", "end", "center"];
      let aligned = false;
      for (const align of alignments) {
        scrollAlign(element, align);
        box = firstBox(element);
        ({ x, y } = centreOf(box));
        hit = hitAt(x, y);
        if (hitsTarget(hit)) {
          aligned = true;
          break;
        }
      }
      if (aligned) {
        stable = null;
        return waiting("stable", `${describe(element)} was scrolled into view`);
      }
    }
    if (!hitsTarget(hit)) {
      return waiting("receives_events", `${describe(hit)} would receive the event`);
    }
    // Require independent stable observations of geometry and semantic identity,
    // even when motion is driven by script with no CSS animation metadata.
    const unstable = observeStability(element, box, identity);
    if (unstable !== null) return unstable;
    if (
      Array.isArray(click_offsets) &&
      click_offsets.length > 0 &&
      box.width >= 2 &&
      box.height >= 2
    ) {
      for (const pair of click_offsets) {
        if (!Array.isArray(pair) || pair.length !== 2) continue;
        const ox = Math.max(-0.325, Math.min(0.325, pair[0]));
        const oy = Math.max(-0.325, Math.min(0.325, pair[1]));
        const px = x + ox * box.width;
        const py = y + oy * box.height;
        if (px < 0 || py < 0 || px >= innerWidth || py >= innerHeight) continue;
        if (hitsTarget(hitAt(px, py))) {
          x = px;
          y = py;
          break;
        }
      }
    }
    if (action === "drag_target") {
      return { state: "armed", x, y, width: innerWidth, height: innerHeight, forced: true };
    }
    // Walk every ancestor shadow root to find the outermost closed shadow host
    // and every closed shadow root on the path toward `element`: on `window`,
    // `composedPath()` hides nodes inside closed shadow roots, stopping at the
    // shadow host.
    let closedHost = null;
    const closedChain = [];
    let curRoot = root;
    let nextHost = null;
    while (curRoot instanceof ShadowRoot) {
      if (curRoot.mode === "closed") {
        closedHost = curRoot.host;
        closedChain.push({ shadowRoot: curRoot, nextHost });
      }
      nextHost = curRoot.host;
      curRoot = curRoot.host.getRootNode();
    }
    const hook = world[Symbol.for("goodfetch.guard.hook")];
    const useHook = Boolean(hook?.early && events.every((t) => hook.types.includes(t)));
    const state = {
      intercepted: null,
      uncertain: null,
      reached: false,
      passed: false,
      suppressed: 0,
      early: useHook,
    };
    const verifiedIdentity = identity;
    const missed = (ev) => `${describe(ev.target)} would have received the ${ev.type}`;
    const block = (ev, reason, atWin) => {
      ev.preventDefault();
      ev.stopImmediatePropagation();
      const msg = reason ?? missed(ev);
      state.intercepted ??= msg;
      if (atWin && state.early && !state.reached && !state.passed && state.uncertain === null) {
        state.suppressed += 1;
      } else {
        state.uncertain ??= msg;
      }
    };
    const idErr = () => {
      if (!element.isConnected || !control.isConnected) {
        return `${describe(control)} detached before the gesture completed`;
      }
      const cur = semanticIdentity(element, control);
      return sameIdentity(cur, verifiedIdentity)
        ? null
        : `${describe(control)} changed materially from ${describeIdentity(verifiedIdentity)} to ${describeIdentity(cur)}`;
    };
    const judge = (ev, host, atWin) => {
      if (!ev.isTrusted) return;
      if (state.intercepted !== null) return block(ev, state.intercepted, atWin);
      const path = ev.composedPath();
      if (path.includes(element) || (control !== element && path.includes(control))) {
        const err = idErr();
        if (err !== null) return block(ev, err, atWin);
        state.reached = true;
        return;
      }
      if (host && path.includes(host)) {
        const err = idErr();
        if (err !== null) return block(ev, err, atWin);
        if (typeof ev.clientX === "number" && !hitsTarget(hitAt(ev.clientX, ev.clientY))) {
          return block(ev, missed(ev), atWin);
        }
        state.passed = true;
        return;
      }
      block(ev, missed(ev), atWin);
    };
    const listener = (ev) => {
      if (events.includes(ev.type)) judge(ev, closedHost, true);
    };
    const shadows = closedChain.map(({ shadowRoot, nextHost: inner }) => [
      shadowRoot,
      (ev) => judge(ev, inner, false),
    ]);
    if (useHook) hook.active = listener;
    else for (const t of events) window.addEventListener(t, listener, true);
    for (const t of events) for (const [sr, fn] of shadows) sr.addEventListener(t, fn, true);
    const arm = {
      state,
      disarm() {
        clearTimeout(expiry);
        if (useHook) {
          if (hook.active === listener) hook.active = null;
        } else {
          for (const t of events) window.removeEventListener(t, listener, true);
        }
        for (const t of events) for (const [sr, fn] of shadows) sr.removeEventListener(t, fn, true);
        if (world[ARM] === arm) delete world[ARM];
      },
    };
    // The gesture follows at once; an arm whose call was dropped expires.
    const expiry = setTimeout(() => arm.disarm(), 10000);
    world[ARM] = arm;
    return {
      state: "armed",
      x,
      y,
      width: innerWidth,
      height: innerHeight,
      forced: false,
      identity: verifiedIdentity,
    };
  };
  for (;;) {
    const seen = observe();
    if (
      seen.state !== "waiting" ||
      (fast_miss && seen.step === "attached") ||
      (bail && bail()) ||
      performance.now() >= end
    ) {
      // The matches are described once, for the answer, never each frame.
      if (seen.matches) seen.matches = seen.matches.map(describe);
      return seen;
    }
    // A frame or 20 ms (100 ms between a scroll's settle frames), whichever
    // comes first: a page in the background gets no frames.
    await new Promise((resolve) => {
      let done = false;
      const finish = () => {
        if (done) return;
        done = true;
        cancelAnimationFrame(raf);
        clearTimeout(timer);
        resolve();
      };
      const raf = requestAnimationFrame(finish);
      const timer = setTimeout(finish, action === "scroll" && seen.step === "stable" ? 100 : 20);
    });
  }
}
