// Arms a self-disarming capture-phase slip guard via `GUARD_MARKER`'s early
// `window` capture hook (`goodfetch.guard.hook`, falling back to `window`
// capture listeners if absent) once `check.js` has focused a
// `press_sequentially` target with one or more planned slips
// (`arg.slip_indices`), suppressing a slip's `Backspace` whenever the slipped
// key did not mutate the target (preventing blind `Backspace` from deleting
// valid prior text on `maxlength`, filtered/masked inputs, and
// `<input type="number">` scientific notation, while keeping an activity-driven
// sliding 10 s inactivity timer across `keydown`, `keyup`, `beforeinput`,
// `input`, and `composition*` events, isolating events to `target` across light
// DOM, `contenteditable`, and open/closed Shadow DOM, and detecting mutations
// on selection-unsupported `number`/`email` inputs and overwrite masks;
// ADR 0035, #1022).
// Note: Blink skips `beforeinput` for `Input.insertText` on `<input readonly>`,
// so >10 s of pure non-ASCII `Input.insertText` on a `readonly` input fires no
// DOM activity events (preserving zero extra CDP commands; `Backspace` cannot
// mutate a `readonly` value).
// oxlint-disable-next-line no-unused-vars -- invoked by the check wrapper
function armSlipGuard(arg, seen) {
  if (seen?.state !== "focused" || !Array.isArray(arg?.slip_indices) || !arg.slip_indices.length) {
    return seen;
  }
  const world = globalThis;
  const ARM = Symbol.for("goodfetch.guard.arm");
  const closedRoots = world[Symbol.for("goodfetch.guard.closedRoots")];
  const TEXT_INPUT_TYPES = new Set([
    "",
    "email",
    "number",
    "password",
    "search",
    "tel",
    "text",
    "url",
  ]);
  const EVENT_TYPES = [
    "keydown",
    "keyup",
    "beforeinput",
    "input",
    "compositionstart",
    "compositionupdate",
    "compositionend",
    "blur",
  ];
  const activeDeep = () => {
    let el = document.activeElement;
    while (el) {
      const sr = el.shadowRoot ?? closedRoots?.get(el);
      if (!sr || !sr.activeElement) break;
      el = sr.activeElement;
    }
    return el;
  };
  const target = activeDeep();
  if (!target) return seen;
  const isTextControl = (el) =>
    Boolean(
      el &&
      (el.isContentEditable ||
        el.localName === "textarea" ||
        (el.localName === "input" && TEXT_INPUT_TYPES.has(el.type))),
    );
  const isTargetFocused = () => {
    const active = activeDeep();
    return (
      active === target ||
      Boolean(target.isContentEditable && active?.isContentEditable && target.contains(active))
    );
  };
  let closedHost = null;
  let curRoot = target.getRootNode();
  while (curRoot instanceof ShadowRoot) {
    if (curRoot.mode === "closed") closedHost = curRoot.host;
    curRoot = curRoot.host.getRootNode();
  }
  const isTargetEvent = (ev) => {
    const path = ev.composedPath();
    if (path.includes(target)) return true;
    return closedHost !== null && path.includes(closedHost) && isTargetFocused();
  };
  const readValue = (el) =>
    el.isContentEditable ? (el.textContent ?? "") : String(el.value ?? "");
  const readBadInput = (el) => !el.isContentEditable && Boolean(el.validity?.badInput);
  const snapTarget = (el) => {
    if (!el?.isConnected || !isTextControl(el)) return null;
    if (el.isContentEditable) {
      const root = el.getRootNode();
      const sel =
        (typeof root.getSelection === "function" && root.getSelection()) || getSelection();
      const hasSel = Boolean(
        sel &&
        sel.rangeCount > 0 &&
        !sel.isCollapsed &&
        ((sel.anchorNode && el.contains(sel.anchorNode)) ||
          (sel.focusNode && el.contains(sel.focusNode))),
      );
      return {
        value: el.textContent ?? "",
        badInput: false,
        hasSel,
        selStart: null,
        selEnd: null,
        noSel: false,
      };
    }
    let selStart = null;
    let selEnd = null;
    try {
      if (typeof el.selectionStart === "number") selStart = el.selectionStart;
      if (typeof el.selectionEnd === "number") selEnd = el.selectionEnd;
    } catch {
      selStart = null;
      selEnd = null;
    }
    const noSel = selStart === null || selEnd === null;
    return {
      value: String(el.value ?? ""),
      badInput: Boolean(el.validity?.badInput),
      hasSel: !noSel && selStart !== selEnd,
      selStart,
      selEnd,
      noSel,
    };
  };
  const slips = new Set(arg.slip_indices);
  const lastBs = arg.slip_indices[arg.slip_indices.length - 1] + 1;
  const INACTIVITY_MS = 10000;
  let idx = 0;
  let before = undefined;
  let slipKey = "";
  let slipBeforeInput = false;
  let slipInput = false;
  let slipInputValue = "";
  let slipInputBadInput = false;
  let slipComposed = false;
  let composing = false;
  let swallowUp = false;
  let disarmAfterUp = false;
  let pendingBlur = false;
  let disarmed = false;
  let expiry = null;
  const clearSlip = () => {
    before = undefined;
    slipKey = "";
    slipBeforeInput = false;
    slipInput = false;
    slipInputValue = "";
    slipInputBadInput = false;
    slipComposed = false;
  };
  const resetExpiry = () => {
    if (disarmed) return;
    clearTimeout(expiry);
    expiry = setTimeout(() => arm.disarm(), INACTIVITY_MS);
  };
  const mutated = (a, b, key, sawBeforeInput, sawInput, inputVal, inputBadInput, sawComposed) => {
    if (a.value !== b.value || a.badInput !== b.badInput) return true;
    if (sawComposed) return true;
    if (a.noSel) {
      return sawInput && inputVal === b.value && inputBadInput === b.badInput;
    }
    if (a.hasSel && !b.hasSel) {
      if (sawInput) return inputVal === b.value && inputBadInput === b.badInput;
      return sawBeforeInput;
    }
    if (
      !a.noSel &&
      !b.noSel &&
      a.selStart !== null &&
      b.selStart !== null &&
      (sawInput || sawBeforeInput) &&
      b.selStart > a.selStart &&
      key.length === 1
    ) {
      const crossed = b.value.slice(a.selStart, b.selStart).replace(/[^0-9A-Za-z]/g, "");
      return crossed.length === 1 && crossed.toLowerCase() === key.toLowerCase();
    }
    return false;
  };
  const onKeyDown = (ev) => {
    if (!ev.isTrusted || ev.repeat || disarmAfterUp) return;
    resetExpiry();
    if (!target.isConnected || pendingBlur) {
      if (before !== undefined && ev.key === "Backspace") {
        const prev = before;
        clearSlip();
        if (prev !== null) {
          ev.preventDefault();
          ev.stopImmediatePropagation();
          swallowUp = true;
          disarmAfterUp = true;
          return;
        }
      }
      if (swallowUp) disarmAfterUp = true;
      else arm.disarm();
      return;
    }
    const cur = idx++;
    if (slips.has(cur)) {
      clearSlip();
      before = snapTarget(target);
      slipKey = ev.key;
      return;
    }
    if (before !== undefined && ev.key === "Backspace") {
      const prev = before;
      const key = slipKey;
      const sawBeforeInput = slipBeforeInput;
      const sawInput = slipInput;
      const inputVal = slipInputValue;
      const inputBadInput = slipInputBadInput;
      const sawComposed = slipComposed;
      clearSlip();
      let keep = true;
      if (prev !== null && !ev.isComposing && !composing) {
        const after = isTargetFocused() ? snapTarget(target) : null;
        keep =
          after !== null &&
          mutated(prev, after, key, sawBeforeInput, sawInput, inputVal, inputBadInput, sawComposed);
      }
      if (!keep) {
        ev.preventDefault();
        ev.stopImmediatePropagation();
        swallowUp = true;
      }
      if (cur >= lastBs) {
        if (swallowUp) disarmAfterUp = true;
        else arm.disarm();
      }
      return;
    }
    clearSlip();
    if (cur > lastBs && !swallowUp) arm.disarm();
  };
  const onKeyUp = (ev) => {
    if (!ev.isTrusted) return;
    if (!disarmAfterUp) resetExpiry();
    if (!swallowUp || ev.key !== "Backspace") return;
    swallowUp = false;
    ev.preventDefault();
    ev.stopImmediatePropagation();
    if (disarmAfterUp || idx > lastBs) arm.disarm();
  };
  const onBeforeInput = (ev) => {
    if (!ev.isTrusted || disarmAfterUp || !isTargetEvent(ev)) return;
    resetExpiry();
    if (before !== undefined) slipBeforeInput = true;
  };
  const onInput = (ev) => {
    if (!ev.isTrusted || disarmAfterUp || !isTargetEvent(ev)) return;
    resetExpiry();
    if (before !== undefined && !slipInput) {
      slipInput = true;
      slipInputValue = readValue(target);
      slipInputBadInput = readBadInput(target);
    }
  };
  const onComposition = (ev) => {
    if (!ev.isTrusted || disarmAfterUp || !isTargetEvent(ev)) return;
    resetExpiry();
    if (ev.type === "compositionstart") composing = true;
    else if (ev.type === "compositionend") composing = false;
    if (before !== undefined) slipComposed = true;
  };
  const onBlur = (ev) => {
    if (!ev.isTrusted) return;
    if (ev.target === target || (ev.target !== window && !isTargetFocused())) {
      if (before !== undefined) {
        pendingBlur = true;
        return;
      }
      if (swallowUp) disarmAfterUp = true;
      else arm.disarm();
    }
  };
  const onEvent = (ev) => {
    switch (ev.type) {
      case "keydown":
        onKeyDown(ev);
        break;
      case "keyup":
        onKeyUp(ev);
        break;
      case "beforeinput":
        onBeforeInput(ev);
        break;
      case "input":
        onInput(ev);
        break;
      case "compositionstart":
      case "compositionupdate":
      case "compositionend":
        onComposition(ev);
        break;
      case "blur":
        onBlur(ev);
        break;
    }
  };
  const hook = world[Symbol.for("goodfetch.guard.hook")];
  const useHook = Array.isArray(hook?.types) && EVENT_TYPES.every((t) => hook.types.includes(t));
  world[ARM]?.disarm();
  const arm = {
    disarm() {
      if (disarmed) return;
      disarmed = true;
      clearTimeout(expiry);
      expiry = null;
      if (useHook) {
        if (hook.active === onEvent) hook.active = null;
      } else {
        for (const t of EVENT_TYPES) window.removeEventListener(t, onEvent, true);
      }
      if (world[ARM] === arm) delete world[ARM];
    },
  };
  if (useHook) {
    hook.active = onEvent;
  } else {
    for (const t of EVENT_TYPES) window.addEventListener(t, onEvent, true);
  }
  resetExpiry();
  world[ARM] = arm;
  return seen;
}
