// One-round-trip locator getter/question/all* function invoked on the kept
// guard bundle handle via `Runtime.callFunctionOn`, reusing `this.resolve`
// without growing `GUARD_BUNDLE` or touching any armed gesture listener
// (ADRs 0085, 0121 and 0140; #3281).
void async function read({ selector, by, steps, test_id_attribute, kind, name, slice }) {
  const VOID_SET = new Set([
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
  ]);
  const EDITABLE_TYPES = new Set([
    "",
    "email",
    "number",
    "password",
    "search",
    "tel",
    "text",
    "url",
    "color",
    "date",
    "datetime-local",
    "month",
    "range",
    "time",
    "week",
  ]);
  const FORM_TAGS = new Set(["input", "textarea", "select"]);
  const LABEL_CTLS = new Set([
    "button",
    "input",
    "meter",
    "output",
    "progress",
    "select",
    "textarea",
  ]);
  const ARIA_CHK = new Set(["checkbox", "radio", "switch", "menuitemcheckbox", "menuitemradio"]);

  const shorten = (s, n) => (s.length > n ? `${s.slice(0, n - 1)}…` : s);
  const tagOf = (el) => {
    if (!el) return "nothing";
    const attrs = [...el.attributes]
      .filter((a) => a.name !== "style")
      .map((a) => (a.value ? ` ${a.name}="${shorten(a.value, 50)}"` : ` ${a.name}`))
      .join("");
    const open = `<${el.localName}${attrs}>`;
    if (VOID_SET.has(el.localName)) return open;
    return `${open}${shorten((el.textContent ?? "").slice(0, 200).replace(/\s+/g, " ").trim(), 50)}</${el.localName}>`;
  };
  const visible = (el) => {
    const b = el.getBoundingClientRect();
    return b.width > 0 && b.height > 0 && getComputedStyle(el).visibility === "visible";
  };
  const labelTarget = (el) => {
    if (el.localName === "label") return el.control ?? el;
    const lbl = el.closest("label");
    if (!lbl?.control) return el;
    if (
      LABEL_CTLS.has(el.localName) ||
      el.isContentEditable ||
      el.localName === "a" ||
      el.hasAttribute("role")
    )
      return el;
    for (let p = el.parentElement; p && p !== lbl; p = p.parentElement) {
      if (LABEL_CTLS.has(p.localName) || p.isContentEditable || p.localName === "a") return el;
    }
    return lbl.control;
  };
  const textRendered = (el) =>
    typeof el.innerText === "string" ? el.innerText : (el.textContent ?? "");
  const composedParent = (el) => {
    if (el.assignedSlot) return el.assignedSlot;
    if (el.parentElement) return el.parentElement;
    const p = el.parentNode;
    return p && p.nodeType === 11 && p.host ? p.host : null;
  };
  const ariaBool = (el, attr) => {
    const val = el.getAttribute(attr);
    if (val === null) return null;
    const norm = val.trim().toLowerCase();
    if (norm === "true") return true;
    if (norm === "false") return false;
    return null;
  };
  const isAriaDisabled = (el) => {
    for (let cur = el; cur; cur = composedParent(cur)) {
      const state = ariaBool(cur, "aria-disabled");
      if (state !== null) return state;
    }
    return false;
  };
  const isAriaReadOnly = (el) => {
    const own = ariaBool(el, "aria-readonly");
    if (own !== null) return own;
    if (el.isContentEditable) {
      for (let cur = composedParent(el); cur && cur.isContentEditable; cur = composedParent(cur)) {
        const state = ariaBool(cur, "aria-readonly");
        if (state !== null) return state;
      }
    }
    return false;
  };
  const isDis = (el) => el.matches(":disabled") || isAriaDisabled(el);
  const checkVal = (el) => {
    if (el.localName === "input" && (el.type === "checkbox" || el.type === "radio"))
      return Boolean(el.checked);
    const role = el.getAttribute("role");
    if (!role) return null;
    for (const tok of role.trim().toLowerCase().split(/\s+/)) {
      if (ARIA_CHK.has(tok)) return el.getAttribute("aria-checked") === "true";
    }
    return null;
  };
  const readSingle = (el) => {
    if (kind === "text_content") return { state: "optional_string", value: el.textContent ?? null };
    if (kind === "inner_text") return { state: "string", value: textRendered(el) };
    if (kind === "inner_html") return { state: "string", value: el.innerHTML };
    if (kind === "get_attribute") return { state: "optional_string", value: el.getAttribute(name) };
    if (kind === "bounding_box") {
      if (!el.getClientRects().length) return { state: "box", value: null };
      const r = el.getBoundingClientRect();
      return {
        state: "box",
        value: r.width || r.height ? { x: r.x, y: r.y, width: r.width, height: r.height } : null,
      };
    }
    const ctrl = labelTarget(el);
    if (kind === "input_value") {
      return FORM_TAGS.has(ctrl.localName)
        ? { state: "string", value: String(ctrl.value ?? "") }
        : {
            state: "unsupported",
            accepts: "an <input>, <textarea>, or <select> element",
            found: tagOf(ctrl),
          };
    }
    if (kind === "is_enabled") return { state: "bool", value: !isDis(ctrl) };
    if (kind === "is_disabled") return { state: "bool", value: isDis(ctrl) };
    if (kind === "is_checked") {
      const checked = checkVal(ctrl);
      return checked === null
        ? {
            state: "unsupported",
            accepts: "a checkbox, radio input, or element with an ARIA checkable role",
            found: tagOf(ctrl),
          }
        : { state: "bool", value: checked };
    }
    if (kind === "is_editable") {
      const ok =
        !isDis(ctrl) &&
        !isAriaReadOnly(ctrl) &&
        (ctrl.isContentEditable ||
          (ctrl.localName === "textarea" && !ctrl.readOnly) ||
          (ctrl.localName === "input" && !ctrl.readOnly && EDITABLE_TYPES.has(ctrl.type)));
      return { state: "bool", value: ok };
    }
    return { state: "invalid", message: `unknown read kind: ${kind}` };
  };

  const end = performance.now() + (slice || 0);
  for (;;) {
    let found;
    try {
      found = this.resolve(document, selector, steps, visible, by, test_id_attribute);
    } catch (err) {
      return {
        state: "invalid",
        selector: err?.goodfetchSelector,
        message: String(err?.message ?? err),
      };
    }
    if (kind === "all_text_contents")
      return { state: "strings", values: found.map((e) => e.textContent ?? "") };
    if (kind === "all_inner_texts") return { state: "strings", values: found.map(textRendered) };
    if (found.length === 1) return readSingle(found[0]);
    const wait =
      found.length === 0
        ? { state: "waiting", step: "attached", observed: "no element matches" }
        : {
            state: "waiting",
            step: "unique",
            observed: `${found.length} elements match`,
            matches: found,
          };
    if (!slice || performance.now() >= end) {
      if (wait.matches) wait.matches = wait.matches.map(tagOf);
      return wait;
    }
    await new Promise((res) => {
      let done = false;
      const fin = () => {
        if (done) return;
        done = true;
        cancelAnimationFrame(raf);
        clearTimeout(t);
        res();
      };
      const raf = requestAnimationFrame(fin);
      const t = setTimeout(fin, 20);
    });
  }
};
