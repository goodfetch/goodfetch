// Canonical composed locator resolver (ADR 0085), shared by the guard's
// check, live hiding, discovery clicks, link reads, and locator page
// functions. Resolves a root CSS selector (piercing open shadow roots in
// document order), an XPath expression (`//`, `..`, or `xpath=`, light DOM
// only), or a Playwright semantic constructor (`getByRole`, `getByText`,
// `getByLabel`, `getByPlaceholder`, `getByAltText`, `getByTitle`,
// `getByTestId`, piercing open shadow roots) and an ordered chain of steps
// (`filter`, `and`, `or`, `first`, `last`, `nth`, nested `locator`) in one
// synchronous DOM pass.
/* oxlint-disable unicorn/consistent-function-scoping -- composed as one function expression by Rust */
// oxlint-disable-next-line no-unused-vars -- composed into engine page scripts by Rust
function resolveLocator(scope, selector, steps, shown, by, testIdAttribute) {
  const testIdAttr = testIdAttribute || "data-testid";
  const closedRoots = globalThis[Symbol.for("goodfetch.guard.closedRoots")];
  const shadowOf = (node) => node.shadowRoot ?? closedRoots?.get(node) ?? null;
  const ancestors = (node) => {
    const chain = [];
    let current = node;
    while (current) {
      chain.push(current);
      const root = current.getRootNode();
      current = root instanceof ShadowRoot ? root.host : null;
    }
    return chain.toReversed();
  };

  const compareOrder = (left, right) => {
    if (left === right) return 0;
    const leftChain = ancestors(left);
    const rightChain = ancestors(right);
    let index = 0;
    while (
      index < leftChain.length &&
      index < rightChain.length &&
      leftChain[index] === rightChain[index]
    ) {
      index += 1;
    }
    if (index === leftChain.length) return -1;
    if (index === rightChain.length) return 1;
    const position = leftChain[index].compareDocumentPosition(rightChain[index]);
    if (position & Node.DOCUMENT_POSITION_FOLLOWING) return -1;
    if (position & Node.DOCUMENT_POSITION_PRECEDING) return 1;
    return 0;
  };

  const isXPath = (value) => {
    if (typeof value !== "string") return false;
    const trimmed = value.trim();
    return trimmed.startsWith("//") || trimmed.startsWith("..") || trimmed.startsWith("xpath=");
  };

  const xpathBody = (value) => {
    const trimmed = value.trim();
    return trimmed.startsWith("xpath=") ? trimmed.slice(6) : trimmed;
  };

  const queryXPath = (root, raw) => {
    const expr = xpathBody(raw);
    const doc = root.nodeType === Node.DOCUMENT_NODE ? root : root.ownerDocument || document;
    let snapshot;
    try {
      snapshot = doc.evaluate(expr, root, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null);
    } catch (error) {
      const thrown = new Error(String(error?.message ?? error));
      thrown.goodfetchSelector = raw;
      throw thrown;
    }
    const found = [];
    const seen = new Set();
    for (let index = 0; index < snapshot.snapshotLength; index += 1) {
      const node = snapshot.snapshotItem(index);
      if (node instanceof Element && !seen.has(node)) {
        seen.add(node);
        found.push(node);
      }
    }
    return found;
  };

  const queryCss = (root, css) => {
    const found = [];
    const seen = new Set();
    let pierced = false;
    const push = (element) => {
      if (!seen.has(element)) {
        seen.add(element);
        found.push(element);
      }
    };
    const visit = (node) => {
      let matches;
      try {
        matches = node.querySelectorAll(css);
      } catch (error) {
        const thrown = new Error(String(error?.message ?? error));
        thrown.goodfetchSelector = css;
        throw thrown;
      }
      for (let index = 0; index < matches.length; index += 1) {
        push(matches[index]);
      }
      const all = node.querySelectorAll("*");
      for (let index = 0; index < all.length; index += 1) {
        const sr = shadowOf(all[index]);
        if (sr) {
          pierced = true;
          visit(sr);
        }
      }
    };
    visit(root);
    if (root instanceof Element) {
      const sr = shadowOf(root);
      if (sr) {
        pierced = true;
        visit(sr);
      }
    }
    return pierced && found.length > 1 ? found.toSorted(compareOrder) : found;
  };

  // Walks all descendant elements under `root` in document order, piercing open
  // shadow roots (ADR 0085).
  const collectElements = (root) => {
    const elements = [];
    const visitChildren = (parent) => {
      for (let child = parent.firstElementChild; child; child = child.nextElementSibling) {
        elements.push(child);
        const sr = shadowOf(child);
        if (sr) visitChildren(sr);
        visitChildren(child);
      }
    };
    if (root instanceof Element) {
      const sr = shadowOf(root);
      if (sr) visitChildren(sr);
    }
    visitChildren(root);
    return elements;
  };

  const normalizeText = (text) =>
    text
      .replace(/\u200b/g, "")
      .replace(/\s+/g, " ")
      .trim();

  const collectText = (node, parts, skipElement) => {
    if (node === skipElement) return;
    if (node.nodeType === Node.TEXT_NODE) {
      parts.push(node.nodeValue ?? "");
      return;
    }
    if (!(node instanceof Element || node instanceof ShadowRoot)) return;
    if (node instanceof Element) {
      const tag = node.localName;
      if (tag === "script" || tag === "style" || tag === "noscript" || tag === "template") return;
      if (
        tag === "input" &&
        (node.type === "button" || node.type === "submit" || node.type === "reset")
      ) {
        parts.push(node.value ?? "");
        return;
      }
      if (tag === "slot" && node.getRootNode() instanceof ShadowRoot) {
        for (const assigned of node.assignedNodes({ flatten: true })) {
          collectText(assigned, parts, skipElement);
        }
        return;
      }
      const sr = shadowOf(node);
      if (sr) {
        collectText(sr, parts, skipElement);
        return;
      }
    }
    for (let child = node.firstChild; child; child = child.nextSibling) {
      collectText(child, parts, skipElement);
    }
  };

  const textOf = (element, skipElement) => {
    const parts = [];
    collectText(element, parts, skipElement);
    return normalizeText(parts.join(""));
  };

  const compileMatcher = (spec, exact) => {
    if (typeof spec === "string") {
      if (exact === true) {
        const needle = normalizeText(spec);
        return (text) => normalizeText(text) === needle;
      }
      const needle = normalizeText(spec).toLowerCase();
      return (text) => normalizeText(text).toLowerCase().includes(needle);
    }
    const regex = new RegExp(spec.pattern, spec.flags ?? "");
    return (text) => regex.test(normalizeText(text));
  };

  const compileTestIdMatcher = (spec) => {
    if (typeof spec === "string") {
      return (value) => value === spec;
    }
    const regex = new RegExp(spec.pattern, spec.flags ?? "");
    return (value) => regex.test(value);
  };

  const isVisible =
    shown ??
    ((element) => {
      const box = element.getBoundingClientRect();
      return box.width > 0 && box.height > 0 && getComputedStyle(element).visibility === "visible";
    });

  // Explicit WAI-ARIA 1.2 non-abstract roles supported by Playwright 1.64.1.
  const VALID_ROLES = new Set([
    "alert",
    "alertdialog",
    "application",
    "article",
    "banner",
    "blockquote",
    "button",
    "caption",
    "cell",
    "checkbox",
    "code",
    "columnheader",
    "combobox",
    "complementary",
    "contentinfo",
    "definition",
    "deletion",
    "dialog",
    "directory",
    "document",
    "emphasis",
    "feed",
    "figure",
    "form",
    "generic",
    "grid",
    "gridcell",
    "group",
    "heading",
    "img",
    "insertion",
    "link",
    "list",
    "listbox",
    "listitem",
    "log",
    "main",
    "marquee",
    "math",
    "meter",
    "menu",
    "menubar",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "navigation",
    "none",
    "note",
    "option",
    "paragraph",
    "presentation",
    "progressbar",
    "radio",
    "radiogroup",
    "region",
    "row",
    "rowgroup",
    "rowheader",
    "scrollbar",
    "search",
    "searchbox",
    "separator",
    "slider",
    "spinbutton",
    "status",
    "strong",
    "subscript",
    "superscript",
    "switch",
    "tab",
    "table",
    "tablist",
    "tabpanel",
    "term",
    "textbox",
    "time",
    "timer",
    "toolbar",
    "tooltip",
    "tree",
    "treegrid",
    "treeitem",
  ]);

  const NAME_FROM_CONTENT_ROLES = new Set([
    "button",
    "caption",
    "cell",
    "checkbox",
    "columnheader",
    "definition",
    "gridcell",
    "heading",
    "link",
    "listitem",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "option",
    "radio",
    "row",
    "rowheader",
    "switch",
    "tab",
    "term",
    "tooltip",
    "treeitem",
  ]);

  const SECTIONING_ANCESTORS = new Set(["article", "aside", "main", "nav", "section"]);

  const isCssHidden = (element) => {
    const style = getComputedStyle(element);
    return (
      style.display === "none" || style.visibility === "hidden" || style.visibility === "collapse"
    );
  };

  const isAccessibilityHidden = (element) => {
    let current = element;
    while (current) {
      const tag = current.localName;
      if (
        tag === "script" ||
        tag === "style" ||
        tag === "noscript" ||
        tag === "template" ||
        (tag === "input" && current.type === "hidden")
      ) {
        return true;
      }
      if (
        current.getAttribute("aria-hidden") === "true" ||
        current.hasAttribute("inert") ||
        current.hidden
      ) {
        return true;
      }
      if (isCssHidden(current)) return true;
      if (current.parentElement) {
        current = current.parentElement;
      } else {
        const root = current.getRootNode();
        current = root instanceof ShadowRoot ? root.host : null;
      }
    }
    return false;
  };

  const hasAncestorTag = (element, tags) => {
    let current = element.parentElement;
    while (current) {
      if (tags.has(current.localName)) return true;
      current = current.parentElement;
    }
    return false;
  };

  const labelsOf = (element) => {
    const root = element.getRootNode();
    const result = [];
    if (element.labels && element.labels.length > 0) {
      for (let index = 0; index < element.labels.length; index += 1) {
        result.push(element.labels[index]);
      }
      return result;
    }
    if (!(root instanceof Document || root instanceof ShadowRoot)) return result;
    const allLabels = root.querySelectorAll("label");
    for (let index = 0; index < allLabels.length; index += 1) {
      if (allLabels[index].control === element) {
        result.push(allLabels[index]);
      }
    }
    return result;
  };

  const collectAccessibleSubtreeText = (node, parts, includeHidden, skipElement) => {
    if (node === skipElement) return;
    if (node.nodeType === Node.TEXT_NODE) {
      parts.push(node.nodeValue ?? "");
      return;
    }
    if (!(node instanceof Element || node instanceof ShadowRoot)) return;
    if (node instanceof Element) {
      const tag = node.localName;
      if (tag === "script" || tag === "style" || tag === "noscript" || tag === "template") return;
      if (!includeHidden && (node.getAttribute("aria-hidden") === "true" || isCssHidden(node))) {
        return;
      }
      const ariaLabel = node.getAttribute("aria-label");
      if (ariaLabel && ariaLabel.trim()) {
        parts.push(" ", ariaLabel, " ");
        return;
      }
      if (tag === "img" || tag === "area") {
        const alt = node.getAttribute("alt");
        if (alt) parts.push(" ", alt, " ");
        return;
      }
      if (
        tag === "input" &&
        (node.type === "button" || node.type === "submit" || node.type === "reset")
      ) {
        parts.push(" ", node.value ?? "", " ");
        return;
      }
      if (tag === "slot" && node.getRootNode() instanceof ShadowRoot) {
        for (const assigned of node.assignedNodes({ flatten: true })) {
          collectAccessibleSubtreeText(assigned, parts, includeHidden, skipElement);
        }
        return;
      }
      const sr = shadowOf(node);
      if (sr) {
        collectAccessibleSubtreeText(sr, parts, includeHidden, skipElement);
        return;
      }
    }
    for (let child = node.firstChild; child; child = child.nextSibling) {
      collectAccessibleSubtreeText(child, parts, includeHidden, skipElement);
    }
  };

  const labelledByText = (element) => {
    const attr = element.getAttribute("aria-labelledby");
    if (!attr) return null;
    const root = element.getRootNode();
    const lookup = root instanceof Document || root instanceof ShadowRoot ? root : document;
    const parts = [];
    for (const id of attr.trim().split(/\s+/)) {
      if (!id) continue;
      const target = lookup.getElementById(id);
      if (!target) continue;
      const ariaLabel = target.getAttribute("aria-label");
      if (ariaLabel && ariaLabel.trim()) {
        parts.push(ariaLabel.trim());
      } else {
        const sub = [];
        collectAccessibleSubtreeText(target, sub, true, null);
        const joined = normalizeText(sub.join(""));
        if (joined) parts.push(joined);
      }
    }
    return parts.length > 0 ? normalizeText(parts.join(" ")) : null;
  };

  const explicitRoleOf = (element) => {
    const raw = element.getAttribute("role");
    if (!raw) return null;
    for (const token of raw.trim().toLowerCase().split(/\s+/)) {
      if (VALID_ROLES.has(token)) return token;
    }
    return null;
  };

  const hasGlobalAriaOrFocusable = (element) =>
    element.hasAttribute("aria-label") ||
    element.hasAttribute("aria-labelledby") ||
    element.hasAttribute("aria-describedby") ||
    element.tabIndex >= 0;

  const implicitRoleOf = (element) => {
    const tag = element.localName;
    switch (tag) {
      case "a":
      case "area":
        return element.hasAttribute("href") ? "link" : null;
      case "article":
        return "article";
      case "aside":
        return "complementary";
      case "blockquote":
        return "blockquote";
      case "button":
      case "summary":
        return "button";
      case "caption":
        return "caption";
      case "code":
        return "code";
      case "dd":
        return "definition";
      case "del":
        return "deletion";
      case "details":
      case "fieldset":
      case "optgroup":
      case "address":
        return "group";
      case "dfn":
      case "dt":
        return "term";
      case "dialog":
        return "dialog";
      case "em":
        return "emphasis";
      case "figure":
        return "figure";
      case "footer":
        return hasAncestorTag(element, SECTIONING_ANCESTORS) ? null : "contentinfo";
      case "form":
        return accessibleNameRaw(element, false) ? "form" : null;
      case "h1":
      case "h2":
      case "h3":
      case "h4":
      case "h5":
      case "h6":
        return "heading";
      case "header":
        return hasAncestorTag(element, SECTIONING_ANCESTORS) ? null : "banner";
      case "hr":
        return "separator";
      case "img": {
        const alt = element.getAttribute("alt");
        if (
          alt === "" &&
          !element.hasAttribute("aria-label") &&
          !element.hasAttribute("aria-labelledby") &&
          !element.hasAttribute("title")
        ) {
          return "presentation";
        }
        return "img";
      }
      case "input": {
        const type = (element.getAttribute("type") ?? "text").toLowerCase();
        if (type === "button" || type === "submit" || type === "reset" || type === "image") {
          return "button";
        }
        if (type === "checkbox") return "checkbox";
        if (type === "radio") return "radio";
        if (type === "range") return "slider";
        if (type === "number") return "spinbutton";
        if (type === "search") return element.hasAttribute("list") ? "combobox" : "searchbox";
        if (
          type === "" ||
          type === "text" ||
          type === "email" ||
          type === "tel" ||
          type === "url"
        ) {
          return element.hasAttribute("list") ? "combobox" : "textbox";
        }
        return null;
      }
      case "ins":
        return "insertion";
      case "li": {
        const parentTag = element.parentElement?.localName;
        return parentTag === "ul" || parentTag === "ol" || parentTag === "menu" ? "listitem" : null;
      }
      case "main":
        return "main";
      case "math":
        return "math";
      case "menu":
      case "ol":
      case "ul":
        return "list";
      case "meter":
        return "meter";
      case "nav":
        return "navigation";
      case "option":
        return "option";
      case "output":
        return "status";
      case "p":
        return "paragraph";
      case "progress":
        return "progressbar";
      case "search":
        return "search";
      case "section":
        return accessibleNameRaw(element, false) ? "region" : null;
      case "select":
        return element.multiple || element.size > 1 ? "listbox" : "combobox";
      case "strong":
        return "strong";
      case "sub":
        return "subscript";
      case "sup":
        return "superscript";
      case "table":
        return "table";
      case "tbody":
      case "tfoot":
      case "thead":
        return "rowgroup";
      case "td":
        return element.closest('[role="grid"],[role="treegrid"]') ? "gridcell" : "cell";
      case "textarea":
        return "textbox";
      case "th": {
        const scopeAttr = element.getAttribute("scope");
        if (scopeAttr === "row" || scopeAttr === "rowgroup") return "rowheader";
        return "columnheader";
      }
      case "time":
        return "time";
      case "tr":
        return "row";
      default:
        return null;
    }
  };

  const roleOf = (element) => {
    const explicit = explicitRoleOf(element);
    if (explicit !== null) {
      if (
        (explicit === "presentation" || explicit === "none") &&
        hasGlobalAriaOrFocusable(element)
      ) {
        return implicitRoleOf(element);
      }
      return explicit;
    }
    return implicitRoleOf(element);
  };

  const accessibleNameRaw = (element, allowContent, includeHidden) => {
    const byId = labelledByText(element);
    if (byId !== null) return byId;

    const ariaLabel = element.getAttribute("aria-label");
    if (ariaLabel !== null && ariaLabel.trim() !== "") {
      return normalizeText(ariaLabel);
    }

    const labels = labelsOf(element);
    if (labels.length > 0) {
      const parts = [];
      for (const label of labels) {
        const sub = [];
        collectAccessibleSubtreeText(label, sub, Boolean(includeHidden), element);
        const joined = normalizeText(sub.join(""));
        if (joined) parts.push(joined);
      }
      if (parts.length > 0) return normalizeText(parts.join(" "));
    }

    const tag = element.localName;
    if (tag === "img" || tag === "area") {
      const alt = element.getAttribute("alt");
      if (alt !== null) return normalizeText(alt);
    }
    if (tag === "input") {
      const type = (element.getAttribute("type") ?? "text").toLowerCase();
      if (type === "image") {
        const alt = element.getAttribute("alt");
        if (alt !== null && alt !== "") return normalizeText(alt);
      }
      if (type === "button" || type === "submit" || type === "reset") {
        const val = element.getAttribute("value");
        if (val !== null) return normalizeText(val);
        if (type === "submit") return "Submit";
        if (type === "reset") return "Reset";
      }
    }
    if (tag === "fieldset") {
      for (let child = element.firstElementChild; child; child = child.nextElementSibling) {
        if (child.localName === "legend") return textOf(child, null);
      }
    }
    if (tag === "table") {
      for (let child = element.firstElementChild; child; child = child.nextElementSibling) {
        if (child.localName === "caption") return textOf(child, null);
      }
    }
    if (tag === "figure") {
      for (let child = element.firstElementChild; child; child = child.nextElementSibling) {
        if (child.localName === "figcaption") return textOf(child, null);
      }
    }

    if (allowContent) {
      const sub = [];
      collectAccessibleSubtreeText(element, sub, Boolean(includeHidden), null);
      const content = normalizeText(sub.join(""));
      if (content !== "") return content;
    }

    if (tag === "input" || tag === "textarea") {
      const placeholder = element.getAttribute("placeholder");
      if (placeholder !== null && placeholder.trim() !== "") {
        return normalizeText(placeholder);
      }
    }

    const title = element.getAttribute("title");
    if (title !== null && title.trim() !== "") {
      return normalizeText(title);
    }

    return "";
  };

  const accessibleName = (element, role, includeHidden) =>
    accessibleNameRaw(element, NAME_FROM_CONTENT_ROLES.has(role), includeHidden);

  const headingLevel = (element) => {
    const aria = element.getAttribute("aria-level");
    if (aria !== null) {
      const parsed = Number.parseInt(aria, 10);
      if (Number.isFinite(parsed) && parsed > 0) return parsed;
    }
    const tag = element.localName;
    if (tag.length === 2 && tag[0] === "h" && tag[1] >= "1" && tag[1] <= "6") {
      return Number.parseInt(tag[1], 10);
    }
    return null;
  };

  const checkedState = (element) => {
    const aria = element.getAttribute("aria-checked");
    if (aria === "true") return true;
    if (aria === "false") return false;
    if (
      element.localName === "input" &&
      (element.type === "checkbox" || element.type === "radio")
    ) {
      return Boolean(element.checked);
    }
    return null;
  };

  const expandedState = (element) => {
    const aria = element.getAttribute("aria-expanded");
    if (aria === "true") return true;
    if (aria === "false") return false;
    if (element.localName === "summary" && element.parentElement?.localName === "details") {
      return Boolean(element.parentElement.open);
    }
    return null;
  };

  const pressedState = (element) => {
    const aria = element.getAttribute("aria-pressed");
    if (aria === "true") return true;
    if (aria === "false") return false;
    return null;
  };

  const selectedState = (element) => {
    const aria = element.getAttribute("aria-selected");
    if (aria === "true") return true;
    if (aria === "false") return false;
    if (element.localName === "option") return Boolean(element.selected);
    return null;
  };

  const disabledState = (element) =>
    element.matches(":disabled") || element.closest('[aria-disabled="true"]') !== null;

  const queryByText = (root, spec, exact) => {
    const matcher = compileMatcher(spec, exact);
    const found = [];
    const seen = new Set();

    const walk = (node) => {
      if (!(node instanceof Element)) return false;
      const tag = node.localName;
      if (tag === "script" || tag === "style" || tag === "noscript" || tag === "template") {
        return false;
      }
      let childMatched = false;
      const sr = shadowOf(node);
      if (sr) {
        for (let child = sr.firstElementChild; child; child = child.nextElementSibling) {
          if (walk(child)) childMatched = true;
        }
      }
      for (let child = node.firstElementChild; child; child = child.nextElementSibling) {
        if (walk(child)) childMatched = true;
      }
      if (childMatched) return true;
      const text = textOf(node, null);
      if (text !== "" && matcher(text)) {
        if (!seen.has(node)) {
          seen.add(node);
          found.push(node);
        }
        return true;
      }
      return false;
    };

    if (root instanceof Element) {
      const sr = shadowOf(root);
      if (sr) {
        for (let child = sr.firstElementChild; child; child = child.nextElementSibling) {
          walk(child);
        }
      }
    }
    for (let child = root.firstElementChild; child; child = child.nextElementSibling) {
      walk(child);
    }
    return found;
  };

  const queryByLabel = (root, spec, exact) => {
    const matcher = compileMatcher(spec, exact);
    const elements = collectElements(root);
    const found = [];
    const seen = new Set();
    const push = (element) => {
      if (!seen.has(element)) {
        seen.add(element);
        found.push(element);
      }
    };

    for (const element of elements) {
      // 1. Associated `<label>` elements
      const labels = labelsOf(element);
      let matched = false;
      for (const label of labels) {
        const sub = [];
        collectAccessibleSubtreeText(label, sub, false, element);
        const text = normalizeText(sub.join(""));
        if (matcher(text)) {
          matched = true;
          break;
        }
      }
      if (matched) {
        push(element);
        continue;
      }
      // 2. `aria-labelledby`
      const byId = labelledByText(element);
      if (byId !== null && matcher(byId)) {
        push(element);
        continue;
      }
      // 3. `aria-label`
      const ariaLabel = element.getAttribute("aria-label");
      if (ariaLabel !== null && matcher(ariaLabel)) {
        push(element);
      }
    }
    return found;
  };

  const queryByRole = (root, spec) => {
    const nameMatcher = spec.name !== undefined ? compileMatcher(spec.name, spec.exact) : null;
    const includeHidden = spec.include_hidden === true;
    const elements = collectElements(root);
    const found = [];
    for (const element of elements) {
      if (!includeHidden && isAccessibilityHidden(element)) continue;
      const role = roleOf(element);
      if (role !== spec.role) continue;
      if (spec.level !== undefined && headingLevel(element) !== spec.level) continue;
      if (spec.checked !== undefined && checkedState(element) !== spec.checked) continue;
      if (spec.disabled !== undefined && disabledState(element) !== spec.disabled) continue;
      if (spec.expanded !== undefined && expandedState(element) !== spec.expanded) continue;
      if (spec.pressed !== undefined && pressedState(element) !== spec.pressed) continue;
      if (spec.selected !== undefined && selectedState(element) !== spec.selected) continue;
      if (nameMatcher !== null && !nameMatcher(accessibleName(element, role, includeHidden)))
        continue;
      found.push(element);
    }
    return found;
  };

  const queryByAttribute = (root, attribute, spec, exact) => {
    const matcher = compileMatcher(spec, exact);
    const elements = collectElements(root);
    const found = [];
    for (const element of elements) {
      const value = element.getAttribute(attribute);
      if (value !== null && matcher(value)) {
        found.push(element);
      }
    }
    return found;
  };

  const queryBy = (root, spec) => {
    switch (spec.kind) {
      case "role":
        return queryByRole(root, spec);
      case "text":
        return queryByText(root, spec.text, spec.exact);
      case "label":
        return queryByLabel(root, spec.text, spec.exact);
      case "placeholder":
        return queryByAttribute(root, "placeholder", spec.text, spec.exact);
      case "alt_text":
        return queryByAttribute(root, "alt", spec.text, spec.exact);
      case "title":
        return queryByAttribute(root, "title", spec.text, spec.exact);
      case "test_id": {
        const matcher = compileTestIdMatcher(spec.test_id);
        const elements = collectElements(root);
        const found = [];
        for (const element of elements) {
          const value = element.getAttribute(testIdAttr);
          if (value !== null && matcher(value)) {
            found.push(element);
          }
        }
        return found;
      }
      default:
        throw new Error(`unknown locator constructor kind: ${String(spec.kind)}`);
    }
  };

  const queryRoot = (root, rawSelector, bySpec) => {
    if (bySpec !== undefined && bySpec !== null) {
      return queryBy(root, bySpec);
    }
    if (isXPath(rawSelector)) {
      return queryXPath(root, rawSelector);
    }
    return queryCss(root, rawSelector);
  };

  // Pre-validate every CSS/XPath selector and regex across the composed chain
  // so malformed nested filters fail immediately even when `current` is empty
  // or an earlier predicate short-circuits.
  const prevalidate = (rawSelector, bySpec, stepList) => {
    const probe = document.createElement("div");
    const checkSelector = (candidate, candidateBy) => {
      if (candidateBy !== undefined && candidateBy !== null) {
        switch (candidateBy.kind) {
          case "role":
            if (candidateBy.name !== undefined) compileMatcher(candidateBy.name, candidateBy.exact);
            break;
          case "text":
          case "label":
          case "placeholder":
          case "alt_text":
          case "title":
            compileMatcher(candidateBy.text, candidateBy.exact);
            break;
          case "test_id":
            compileTestIdMatcher(candidateBy.test_id);
            break;
          default:
            throw new Error(`unknown locator constructor kind: ${String(candidateBy.kind)}`);
        }
        return;
      }
      if (isXPath(candidate)) {
        try {
          document.evaluate(xpathBody(candidate), document, null, XPathResult.ANY_TYPE, null);
        } catch (error) {
          const thrown = new Error(String(error?.message ?? error));
          thrown.goodfetchSelector = candidate;
          throw thrown;
        }
        return;
      }
      try {
        probe.querySelectorAll(candidate);
      } catch (error) {
        const thrown = new Error(String(error?.message ?? error));
        thrown.goodfetchSelector = candidate;
        throw thrown;
      }
    };
    const walk = (candidate, candidateBy, list) => {
      checkSelector(candidate, candidateBy);
      if (!Array.isArray(list)) return;
      for (const step of list) {
        switch (step.kind) {
          case "filter": {
            if (step.has_text !== undefined) compileMatcher(step.has_text, false);
            if (step.has_not_text !== undefined) compileMatcher(step.has_not_text, false);
            if (step.has !== undefined) walk(step.has.selector, step.has.by, step.has.steps);
            if (step.has_not !== undefined) {
              walk(step.has_not.selector, step.has_not.by, step.has_not.steps);
            }
            break;
          }
          case "and":
          case "or":
          case "locator": {
            walk(step.locator.selector, step.locator.by, step.locator.steps);
            break;
          }
          case "first":
          case "last":
          case "nth": {
            break;
          }
          default: {
            throw new Error(`unknown locator step kind: ${String(step.kind)}`);
          }
        }
      }
    };
    walk(rawSelector, bySpec, stepList);
  };

  const evalQuery = (root, rawSelector, bySpec, stepList) => {
    let current = queryRoot(root, rawSelector, bySpec);
    if (!Array.isArray(stepList) || stepList.length === 0) return current;
    for (const step of stepList) {
      switch (step.kind) {
        case "filter": {
          const hasText = step.has_text !== undefined ? compileMatcher(step.has_text, false) : null;
          const hasNotText =
            step.has_not_text !== undefined ? compileMatcher(step.has_not_text, false) : null;
          const has = step.has;
          const hasNot = step.has_not;
          const visible = step.visible;
          current = current.filter((element) => {
            if (visible !== undefined && isVisible(element) !== visible) return false;
            if (hasText !== null || hasNotText !== null) {
              const text = textOf(element, null);
              if (hasText !== null && !hasText(text)) return false;
              if (hasNotText !== null && hasNotText(text)) return false;
            }
            if (
              has !== undefined &&
              evalQuery(element, has.selector, has.by, has.steps).length === 0
            ) {
              return false;
            }
            if (
              hasNot !== undefined &&
              evalQuery(element, hasNot.selector, hasNot.by, hasNot.steps).length > 0
            ) {
              return false;
            }
            return true;
          });
          break;
        }
        case "and": {
          const other = new Set(
            evalQuery(root, step.locator.selector, step.locator.by, step.locator.steps),
          );
          current = current.filter((element) => other.has(element));
          break;
        }
        case "or": {
          const other = evalQuery(root, step.locator.selector, step.locator.by, step.locator.steps);
          const combined = new Set(current);
          for (const element of other) combined.add(element);
          current = [...combined].toSorted(compareOrder);
          break;
        }
        case "first": {
          current = current.length > 0 ? [current[0]] : [];
          break;
        }
        case "last": {
          current = current.length > 0 ? [current.at(-1)] : [];
          break;
        }
        case "nth": {
          const index = step.index < 0 ? current.length + step.index : step.index;
          current = index >= 0 && index < current.length ? [current[index]] : [];
          break;
        }
        case "locator": {
          const nested = new Set();
          for (const element of current) {
            for (const match of evalQuery(
              element,
              step.locator.selector,
              step.locator.by,
              step.locator.steps,
            )) {
              nested.add(match);
            }
          }
          current = [...nested].toSorted(compareOrder);
          break;
        }
        default: {
          throw new Error(`unknown locator step kind: ${String(step.kind)}`);
        }
      }
    }
    return current;
  };

  if (Array.isArray(steps) && steps.length > 0) {
    prevalidate(selector, by, steps);
  }
  return evalQuery(scope, selector, by, steps);
}
