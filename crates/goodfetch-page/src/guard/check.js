// The guard's check and arm (ADR 0019), called in the guard's isolated world
// with `Runtime.callFunctionOn`: one round trip that observes the target once
// a frame until it is unique and actionable for the action, or until `slice`
// milliseconds pass, and answers what it saw last. A ready pointer target gets
// the interception listener armed on the window, which cancels every event of
// the gesture that reaches another element; a ready text target gets the
// focus, and for `fill` its text selected; for `scroll`, the last of the
// matches, which need not be unique, is scrolled to the top of the view once
// it is visible (a scroll collection's step). A locator wait (ADR 0080) passes a
// state for `action` instead, `attached`, `detached`, `visible` or `hidden`,
// or `count` with its `min` and `max`, and the check only observes the
// matches until they are in it, answering their count for `count`. The target is a CSS selector's one
// match, or the element another engine script handed the guard by `handle` in
// the world's registry (the Consent prompt runner's clicks). CDP sends this one
// function, so its helpers live inside it.
/* eslint-disable unicorn/consistent-function-scoping -- CDP sends the function alone */
// eslint-disable-next-line no-unused-vars -- `Runtime.callFunctionOn` calls it
async function check(
  { selector, steps, handle, action, events, slice, min, max, human_scroll },
  resolveLocator,
) {
  const world = globalThis;
  // The arm's key, in the guard's world's own registry, which no page sees.
  const ARM = Symbol.for("goodfetch.guard.arm");
  // The locator waits' states, whose checks arm nothing and leave a
  // gesture's arm in place.
  const WAITS = ["attached", "detached", "visible", "hidden", "count"];
  // An arm a cancelled call left behind never outlives the next check.
  if (!WAITS.includes(action)) world[ARM]?.disarm();
  const end = performance.now() + slice;
  const VOID = [
    "area",
    "base",
    "br",
    "col",
    "embed",
    "hr",
    "img",
    "input",
    "link",
    "meta",
    "source",
    "track",
    "wbr",
  ];
  const FILLABLE = ["", "email", "number", "password", "search", "tel", "text", "url"];
  // The inputs whose value a person picks rather than types: `fill` sets it.
  const PICKED = ["color", "date", "datetime-local", "month", "range", "time", "week"];
  const clip = (text, length) => (text.length > length ? `${text.slice(0, length - 1)}…` : text);
  const describe = (element) => {
    if (!element) return "nothing";
    const attributes = [...element.attributes]
      .filter((attribute) => attribute.name !== "style")
      .map((attribute) =>
        attribute.value
          ? ` ${attribute.name}="${clip(attribute.value, 50)}"`
          : ` ${attribute.name}`,
      )
      .join("");
    const opening = `<${element.localName}${attributes}>`;
    if (VOID.includes(element.localName)) return opening;
    // Cut before it is normalized: a large element's text is read once.
    const text = clip((element.textContent ?? "").slice(0, 200).replace(/\s+/g, " ").trim(), 50);
    return `${opening}${text}</${element.localName}>`;
  };
  // CSS and composed locator steps, inside open shadow roots too (ADR 0085).
  const shown = (element) => {
    const box = element.getBoundingClientRect();
    return box.width > 0 && box.height > 0 && getComputedStyle(element).visibility === "visible";
  };
  const query = () => {
    if (handle !== undefined) {
      const element = world[Symbol.for("goodfetch.guard.targets")]?.get(handle);
      return element?.isConnected ? [element] : [];
    }
    return resolveLocator(document, selector, steps, shown);
  };
  const disabled = (element) =>
    element.matches(":disabled") || element.closest('[aria-disabled="true"]') !== null;
  const editable = (element) => {
    if (element.isContentEditable) return true;
    if (element.localName === "textarea") return !element.readOnly;
    if (element.localName === "input")
      return (
        (FILLABLE.includes(element.type) || PICKED.includes(element.type)) && !element.readOnly
      );
    return false;
  };
  const moving = (element) =>
    document.getAnimations().some((animation) => {
      const target = animation.effect?.target;
      return (
        animation.playState === "running" &&
        target instanceof Element &&
        (target === element || target.contains(element))
      );
    });
  let previous = null;
  let scrolledFor = null;
  const waiting = (step, observed) => {
    if (step !== "stable") previous = null;
    return { state: "waiting", step, observed };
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
    if (count > 1) return { ...waiting("unique", `${count} elements match`), matches: found };
    const element = found[0];
    if (action === "hidden") {
      return element === undefined || !shown(element)
        ? { state: "ready" }
        : waiting("hidden", `${describe(element)} is visible`);
    }
    if (element === undefined) return waiting("attached", "no element matches");
    if (action === "visible" && !shown(element))
      return waiting("visible", `${describe(element)} is not visible`);
    return { state: "ready" };
  };
  const observe = () => {
    let found;
    try {
      found = query();
    } catch (error) {
      return {
        state: "invalid",
        selector: error?.goodfetchSelector,
        message: String(error?.message ?? error),
      };
    }
    if (WAITS.includes(action)) return reached(found);
    if (found.length === 0) return waiting("attached", "no element matches");
    if (action === "scroll") {
      const last = found.at(-1);
      if (!shown(last)) return waiting("visible", `${describe(last)} is not visible`);
      last.scrollIntoView({ block: "start", inline: "nearest", behavior: "instant" });
      return { state: "scrolled" };
    }
    if (found.length > 1)
      return {
        ...waiting("unique", `${found.length} elements match`),
        matches: found,
      };
    const element = found[0];
    if (!shown(element)) return waiting("visible", `${describe(element)} is not visible`);
    if (disabled(element)) return waiting("enabled", `${describe(element)} is disabled`);
    if ((action === "fill" || action === "press_sequentially") && !editable(element))
      return waiting("editable", `${describe(element)} is not editable`);
    if (action !== "pointer") {
      element.focus();
      const frame_url = location.href;
      if (
        (action === "fill" || action === "press_sequentially") &&
        element.localName === "input" &&
        PICKED.includes(element.type)
      ) {
        world[Symbol.for("goodfetch.guard.fill")] = element;
        return { state: "focused", set_value: true, frame_url };
      }
      if (action === "fill") {
        const password = element.localName === "input" && element.type === "password";
        world[Symbol.for("goodfetch.guard.fill")] = element;
        if (element.isContentEditable) {
          const range = document.createRange();
          range.selectNodeContents(element);
          const selection = getSelection();
          selection.removeAllRanges();
          selection.addRange(range);
        } else {
          element.select();
        }
        return { state: "focused", password, frame_url };
      }
      if (action === "press_sequentially") {
        const password = element.localName === "input" && element.type === "password";
        world[Symbol.for("goodfetch.guard.fill")] = element;
        let before = "";
        if (element.isContentEditable) {
          before = element.textContent ?? "";
          const range = document.createRange();
          range.selectNodeContents(element);
          range.collapse(false);
          const selection = getSelection();
          selection.removeAllRanges();
          selection.addRange(range);
        } else {
          before = "value" in element ? String(element.value) : "";
          const selectableRange =
            element.localName === "textarea" ||
            (element.localName === "input" &&
              ["", "password", "search", "tel", "text", "url"].includes(element.type));
          if (selectableRange && typeof element.setSelectionRange === "function") {
            const endOffset = before.length;
            element.setSelectionRange(endOffset, endOffset);
          }
        }
        return { state: "focused", password, frame_url, before };
      }
      return { state: "focused", frame_url };
    }
    const firstBox = () => {
      for (const rect of element.getClientRects()) {
        if (rect.width > 0 && rect.height > 0) return rect;
      }
      return element.getBoundingClientRect();
    };
    const centreOf = (rect) => ({
      x: rect.left + rect.width / 2,
      y: rect.top + rect.height / 2,
    });
    let box = firstBox();
    let { x, y } = centreOf(box);
    let centered = false;
    if (x < 0 || y < 0 || x >= innerWidth || y >= innerHeight) {
      if (human_scroll) {
        return {
          state: "scroll",
          dx: x - innerWidth / 2,
          dy: y - innerHeight / 2,
          width: innerWidth,
          height: innerHeight,
        };
      }
      element.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
      centered = true;
      box = firstBox();
      ({ x, y } = centreOf(box));
    }
    // Stability is waited for only while an animation or a transition runs.
    const at = [box.left, box.top, box.width, box.height].join();
    if (moving(element) && at !== previous) {
      previous = at;
      return waiting("stable", `${describe(element)} is moving`);
    }
    previous = at;
    const root = element.getRootNode();
    const hitAt = (px, py) =>
      (typeof root.elementFromPoint === "function" ? root : document).elementFromPoint(px, py);
    const hitsTarget = (hit) => hit !== null && (hit === element || element.contains(hit));
    let hit = hitAt(x, y);
    if (!hitsTarget(hit) && scrolledFor !== element) {
      scrolledFor = element;
      const alignments = centered ? ["start", "end"] : ["start", "end", "center"];
      for (const align of alignments) {
        element.scrollIntoView({ block: align, inline: align, behavior: "instant" });
        box = firstBox();
        ({ x, y } = centreOf(box));
        hit = hitAt(x, y);
        if (hitsTarget(hit)) break;
      }
    }
    if (!hitsTarget(hit)) {
      return waiting("receives_events", `${describe(hit)} would receive the event`);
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
    const state = { intercepted: null, reached: false };
    const listener = (event) => {
      // The page's own synthetic events are not the gesture's: they go on
      // as the page sent them, as Playwright's listener lets them.
      if (!event.isTrusted) return;
      const path = event.composedPath();
      if (path.includes(element)) {
        state.reached = true;
        return;
      }
      if (closedHost && path.includes(closedHost)) {
        if (typeof event.clientX === "number" && !hitsTarget(hitAt(event.clientX, event.clientY))) {
          event.preventDefault();
          event.stopImmediatePropagation();
          state.intercepted ??= `${describe(event.target)} would have received the ${event.type}`;
        }
        // Let the event proceed into the closed shadow root chain where the
        // shadow root capture listeners verify it lands on `element`.
        return;
      }
      event.preventDefault();
      event.stopImmediatePropagation();
      state.intercepted ??= `${describe(event.target)} would have received the ${event.type}`;
    };
    const shadowListeners = closedChain.map(({ shadowRoot, nextHost: innerHost }) => {
      const shadowListener = (event) => {
        if (!event.isTrusted) return;
        const path = event.composedPath();
        if (path.includes(element)) {
          state.reached = true;
          return;
        }
        if (
          innerHost &&
          path.includes(innerHost) &&
          (typeof event.clientX !== "number" || hitsTarget(hitAt(event.clientX, event.clientY)))
        ) {
          return;
        }
        event.preventDefault();
        event.stopImmediatePropagation();
        state.intercepted ??= `${describe(event.target)} would have received the ${event.type}`;
      };
      return { shadowRoot, shadowListener };
    });
    for (const type of events) {
      window.addEventListener(type, listener, true);
      for (const { shadowRoot, shadowListener } of shadowListeners) {
        shadowRoot.addEventListener(type, shadowListener, true);
      }
    }
    const arm = {
      state,
      disarm() {
        clearTimeout(expiry);
        for (const type of events) {
          window.removeEventListener(type, listener, true);
          for (const { shadowRoot, shadowListener } of shadowListeners) {
            shadowRoot.removeEventListener(type, shadowListener, true);
          }
        }
        if (world[ARM] === arm) delete world[ARM];
      },
    };
    // The gesture follows at once; an arm whose call was dropped expires.
    const expiry = setTimeout(() => arm.disarm(), 10000);
    world[ARM] = arm;
    return { state: "armed", x, y, width: innerWidth, height: innerHeight };
  };
  for (;;) {
    const seen = observe();
    if (seen.state !== "waiting" || performance.now() >= end) {
      // The matches are described once, for the answer, never each frame.
      if (seen.matches) seen.matches = seen.matches.map(describe);
      return seen;
    }
    // A frame or 20 ms, whichever comes first: a page in the background
    // gets no frames.
    await new Promise((resolve) => {
      requestAnimationFrame(resolve);
      setTimeout(resolve, 20);
    });
  }
}
