// Default-mode accessibility tree walk and Playwright-compatible YAML renderer
// (ADRs 0091 and 0121, #2464). Runs synchronously in the guard's isolated world
// in one DOM pass, never scrolls, never reads `document.cookie`, pierces open
// and registered closed author shadow roots, and emits no `[ref=` annotations.
/* oxlint-disable unicorn/consistent-function-scoping -- composed as one function expression by Rust */
// oxlint-disable-next-line no-unused-vars -- composed into engine page scripts by Rust
function ariaSnapshot(arg, resolveLocator) {
  const closedRoots = globalThis[Symbol.for("goodfetch.guard.closedRoots")];
  const shadowOf = (node) => node.shadowRoot ?? closedRoots?.get(node) ?? null;

  const normalizeWhiteSpace = (text) =>
    text
      .replace(/\u200b/g, "")
      .replace(/\s+/g, " ")
      .trim();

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

  const CHECKED_ROLES = new Set([
    "checkbox",
    "menuitemcheckbox",
    "option",
    "radio",
    "switch",
    "menuitemradio",
    "treeitem",
  ]);

  const DISABLED_ROLES = new Set([
    "application",
    "button",
    "composite",
    "gridcell",
    "group",
    "input",
    "link",
    "menuitem",
    "scrollbar",
    "separator",
    "tab",
    "checkbox",
    "columnheader",
    "combobox",
    "grid",
    "listbox",
    "menu",
    "menubar",
    "menuitemcheckbox",
    "menuitemradio",
    "option",
    "radio",
    "radiogroup",
    "row",
    "rowheader",
    "searchbox",
    "select",
    "slider",
    "spinbutton",
    "switch",
    "tablist",
    "textbox",
    "toolbar",
    "tree",
    "treegrid",
    "treeitem",
  ]);

  const EXPANDED_ROLES = new Set([
    "application",
    "button",
    "checkbox",
    "combobox",
    "gridcell",
    "link",
    "listbox",
    "menuitem",
    "row",
    "rowheader",
    "tab",
    "treeitem",
    "columnheader",
    "menuitemcheckbox",
    "menuitemradio",
    "switch",
  ]);

  const INVALID_ROLES = new Set([
    "application",
    "checkbox",
    "combobox",
    "gridcell",
    "listbox",
    "radiogroup",
    "slider",
    "spinbutton",
    "textbox",
    "tree",
    "columnheader",
    "rowheader",
    "searchbox",
    "switch",
    "treegrid",
  ]);

  const LEVEL_ROLES = new Set(["heading", "listitem", "row", "treeitem"]);
  const PRESSED_ROLES = new Set(["button"]);
  const SELECTED_ROLES = new Set([
    "gridcell",
    "option",
    "row",
    "tab",
    "columnheader",
    "rowheader",
    "treeitem",
  ]);

  const SECTIONING_ANCESTORS = new Set(["article", "aside", "main", "nav", "section"]);

  const styleCache = new Map();
  const computedStyleOf = (element) => {
    let style = styleCache.get(element);
    if (style === undefined) {
      style = getComputedStyle(element);
      styleCache.set(element, style);
    }
    return style;
  };

  const isSubtreeHidden = (element) => {
    const tag = element.localName;
    if (
      tag === "script" ||
      tag === "style" ||
      tag === "noscript" ||
      tag === "template" ||
      (tag === "input" && element.type === "hidden")
    ) {
      return true;
    }
    if (
      element.getAttribute("aria-hidden") === "true" ||
      element.hasAttribute("inert") ||
      element.hidden
    ) {
      return true;
    }
    return computedStyleOf(element).display === "none";
  };

  const isVisibilityHidden = (element) => {
    const visibility = computedStyleOf(element).visibility;
    return visibility === "hidden" || visibility === "collapse";
  };

  const isElementHiddenForAria = (element) => {
    if (isSubtreeHidden(element) || isVisibilityHidden(element)) return true;
    let current = element.parentElement;
    while (current) {
      if (isSubtreeHidden(current)) return true;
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
    const result = [];
    if (element.labels && element.labels.length > 0) {
      for (let index = 0; index < element.labels.length; index += 1) {
        result.push(element.labels[index]);
      }
      return result;
    }
    const root = element.getRootNode();
    if (!(root instanceof Document || root instanceof ShadowRoot)) return result;
    const allLabels = root.querySelectorAll("label");
    for (let index = 0; index < allLabels.length; index += 1) {
      if (allLabels[index].control === element) {
        result.push(allLabels[index]);
      }
    }
    return result;
  };

  const collectAccessibleText = (node, parts, includeHidden, skipElement) => {
    if (node === skipElement) return;
    if (node.nodeType === Node.TEXT_NODE) {
      parts.push(node.nodeValue ?? "");
      return;
    }
    if (!(node instanceof Element || node instanceof ShadowRoot)) return;
    if (node instanceof Element) {
      const tag = node.localName;
      if (tag === "script" || tag === "style" || tag === "noscript" || tag === "template") return;
      if (!includeHidden && (isSubtreeHidden(node) || isVisibilityHidden(node))) return;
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
          collectAccessibleText(assigned, parts, includeHidden, skipElement);
        }
        return;
      }
      const sr = shadowOf(node);
      if (sr) {
        collectAccessibleText(sr, parts, includeHidden, skipElement);
        return;
      }
    }
    for (let child = node.firstChild; child; child = child.nextSibling) {
      collectAccessibleText(child, parts, includeHidden, skipElement);
    }
  };

  const textOfElement = (element) => {
    const parts = [];
    collectAccessibleText(element, parts, false, null);
    return normalizeWhiteSpace(parts.join(""));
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
        collectAccessibleText(target, sub, true, null);
        const joined = normalizeWhiteSpace(sub.join(""));
        if (joined) parts.push(joined);
      }
    }
    return parts.length > 0 ? normalizeWhiteSpace(parts.join(" ")) : null;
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

  const accessibleNameRaw = (element, allowContent) => {
    const byId = labelledByText(element);
    if (byId !== null) return byId;

    const ariaLabel = element.getAttribute("aria-label");
    if (ariaLabel !== null && ariaLabel.trim() !== "") {
      return normalizeWhiteSpace(ariaLabel);
    }

    const labels = labelsOf(element);
    if (labels.length > 0) {
      const parts = [];
      for (const label of labels) {
        const sub = [];
        collectAccessibleText(label, sub, false, element);
        const joined = normalizeWhiteSpace(sub.join(""));
        if (joined) parts.push(joined);
      }
      if (parts.length > 0) return normalizeWhiteSpace(parts.join(" "));
    }

    const tag = element.localName;
    if (tag === "img" || tag === "area") {
      const alt = element.getAttribute("alt");
      if (alt !== null) return normalizeWhiteSpace(alt);
    }
    if (tag === "input") {
      const type = (element.getAttribute("type") ?? "text").toLowerCase();
      if (type === "image") {
        const alt = element.getAttribute("alt");
        if (alt !== null && alt !== "") return normalizeWhiteSpace(alt);
      }
      if (type === "button" || type === "submit" || type === "reset") {
        const val = element.getAttribute("value");
        if (val !== null) return normalizeWhiteSpace(val);
        if (type === "submit") return "Submit";
        if (type === "reset") return "Reset";
      }
    }
    if (tag === "fieldset") {
      for (let child = element.firstElementChild; child; child = child.nextElementSibling) {
        if (child.localName === "legend") return textOfElement(child);
      }
    }
    if (tag === "table") {
      for (let child = element.firstElementChild; child; child = child.nextElementSibling) {
        if (child.localName === "caption") return textOfElement(child);
      }
    }
    if (tag === "figure") {
      for (let child = element.firstElementChild; child; child = child.nextElementSibling) {
        if (child.localName === "figcaption") return textOfElement(child);
      }
    }

    if (allowContent) {
      const sub = [];
      collectAccessibleText(element, sub, false, null);
      const content = normalizeWhiteSpace(sub.join(""));
      if (content !== "") return content;
    }

    if (tag === "input" || tag === "textarea") {
      const placeholder = element.getAttribute("placeholder");
      if (placeholder !== null && placeholder.trim() !== "") {
        return normalizeWhiteSpace(placeholder);
      }
    }

    const title = element.getAttribute("title");
    if (title !== null && title.trim() !== "") {
      return normalizeWhiteSpace(title);
    }

    return "";
  };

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
    return 0;
  };

  const checkedState = (element) => {
    if (element.localName === "input" && element.indeterminate) return "mixed";
    if (
      element.localName === "input" &&
      (element.type === "checkbox" || element.type === "radio")
    ) {
      return Boolean(element.checked);
    }
    const aria = element.getAttribute("aria-checked");
    if (aria === "true") return true;
    if (aria === "mixed") return "mixed";
    return false;
  };

  const disabledState = (element) =>
    element.matches(":disabled") || element.closest('[aria-disabled="true"]') !== null;

  const expandedState = (element) => {
    const aria = element.getAttribute("aria-expanded");
    if (aria === "true") return true;
    if (aria === "false") return false;
    if (element.localName === "summary" && element.parentElement?.localName === "details") {
      return Boolean(element.parentElement.open);
    }
    return undefined;
  };

  const invalidState = (element) => {
    const aria = element.getAttribute("aria-invalid");
    if (aria === "grammar" || aria === "spelling") return aria;
    if (aria === "true") return true;
    if (aria === "false") return false;
    if (typeof element.checkValidity === "function" && !element.checkValidity()) return true;
    return false;
  };

  const pressedState = (element) => {
    const aria = element.getAttribute("aria-pressed");
    if (aria === "true") return true;
    if (aria === "mixed") return "mixed";
    return false;
  };

  const selectedState = (element) => {
    const aria = element.getAttribute("aria-selected");
    if (aria === "true") return true;
    if (aria === "false") return false;
    if (element.localName === "option") return Boolean(element.selected);
    return false;
  };

  const cssPseudoContent = (element, pseudo) => {
    const raw = getComputedStyle(element, pseudo).content;
    if (!raw || raw === "none" || raw === "normal" || raw === '""' || raw === "''") return "";
    if ((raw.startsWith('"') && raw.endsWith('"')) || (raw.startsWith("'") && raw.endsWith("'"))) {
      return raw.slice(1, -1);
    }
    return "";
  };

  const truncateDataUrl = (url) => {
    if (typeof url === "string" && url.startsWith("data:") && url.length > 256) {
      return `${url.slice(0, 256)}...`;
    }
    return url;
  };

  const computeBox = (element) => {
    const rect = element.getBoundingClientRect();
    return {
      x: Math.round(rect.x),
      y: Math.round(rect.y),
      width: Math.round(rect.width),
      height: Math.round(rect.height),
    };
  };

  const renderBoxes = Boolean(arg?.boxes);
  const maxDepth = typeof arg?.depth === "number" ? arg.depth : null;

  const toAriaNode = (element) => {
    const tag = element.localName;
    if (tag === "iframe" || tag === "frame") {
      return {
        role: "iframe",
        name: "",
        children: [],
        props: {},
        box: renderBoxes ? computeBox(element) : null,
      };
    }
    const role = roleOf(element);
    if (!role || role === "presentation" || role === "none") return null;
    const name = accessibleNameRaw(element, NAME_FROM_CONTENT_ROLES.has(role));
    const node = {
      role,
      name,
      children: [],
      props: {},
      box: renderBoxes ? computeBox(element) : null,
    };
    if (CHECKED_ROLES.has(role)) node.checked = checkedState(element);
    if (DISABLED_ROLES.has(role)) node.disabled = disabledState(element);
    if (EXPANDED_ROLES.has(role)) node.expanded = expandedState(element);
    if (INVALID_ROLES.has(role)) node.invalid = invalidState(element);
    if (LEVEL_ROLES.has(role)) node.level = headingLevel(element);
    if (PRESSED_ROLES.has(role)) node.pressed = pressedState(element);
    if (SELECTED_ROLES.has(role)) node.selected = selectedState(element);
    if (element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement) {
      const type = element instanceof HTMLInputElement ? element.type : "textarea";
      if (
        type !== "checkbox" &&
        type !== "radio" &&
        type !== "file" &&
        type !== "button" &&
        type !== "submit" &&
        type !== "reset" &&
        type !== "image" &&
        type !== "hidden"
      ) {
        node.children = [element.value];
      }
    }
    return node;
  };

  const buildTree = (rootElement) => {
    const visited = new Set();
    const fragment = { role: "fragment", name: "", children: [], props: {}, box: null };

    const processElement = (ariaNode, element, ariaChildren, parentElementVisible) => {
      const display = computedStyleOf(element).display || "inline";
      const treatAsBlock = display !== "inline" || element.localName === "br" ? " " : "";
      if (treatAsBlock) ariaNode.children.push(treatAsBlock);
      const beforeText = cssPseudoContent(element, "::before");
      if (beforeText) ariaNode.children.push(beforeText);

      const assignedNodes =
        element.localName === "slot" && element.getRootNode() instanceof ShadowRoot
          ? element.assignedNodes()
          : [];
      if (assignedNodes.length > 0) {
        for (const child of assignedNodes) {
          visit(ariaNode, child, parentElementVisible);
        }
      } else {
        for (let child = element.firstChild; child; child = child.nextSibling) {
          if (!child.assignedSlot) {
            visit(ariaNode, child, parentElementVisible);
          }
        }
        const sr = shadowOf(element);
        if (sr) {
          for (let child = sr.firstChild; child; child = child.nextSibling) {
            visit(ariaNode, child, parentElementVisible);
          }
        }
      }
      for (const owned of ariaChildren) {
        visit(ariaNode, owned, parentElementVisible);
      }

      const afterText = cssPseudoContent(element, "::after");
      if (afterText) ariaNode.children.push(afterText);
      if (treatAsBlock) ariaNode.children.push(treatAsBlock);

      if (ariaNode.role === "link" && element.hasAttribute("href")) {
        ariaNode.props.url = truncateDataUrl(element.getAttribute("href") ?? "");
      }
      if (
        ariaNode.role === "textbox" &&
        element.hasAttribute("placeholder") &&
        element.getAttribute("placeholder") !== ariaNode.name
      ) {
        ariaNode.props.placeholder = element.getAttribute("placeholder") ?? "";
      }
    };

    const visit = (ariaNode, node, parentElementVisible) => {
      if (visited.has(node)) return;
      visited.add(node);
      if (node.nodeType === Node.TEXT_NODE) {
        if (!parentElementVisible) return;
        const text = node.nodeValue;
        if (ariaNode.role !== "textbox" && text) {
          ariaNode.children.push(text);
        }
        return;
      }
      if (node.nodeType !== Node.ELEMENT_NODE) return;
      const element = node;
      if (isSubtreeHidden(element)) return;
      const visible = !isVisibilityHidden(element);

      const ariaChildren = [];
      if (visible && element.hasAttribute("aria-owns")) {
        const root = element.getRootNode();
        const lookup = root instanceof Document || root instanceof ShadowRoot ? root : document;
        for (const id of (element.getAttribute("aria-owns") ?? "").trim().split(/\s+/)) {
          if (!id) continue;
          const owned = lookup.getElementById(id);
          if (owned) ariaChildren.push(owned);
        }
      }

      const childAriaNode = visible ? toAriaNode(element) : null;
      if (childAriaNode) {
        ariaNode.children.push(childAriaNode);
      }
      processElement(childAriaNode || ariaNode, element, ariaChildren, visible);
    };

    if (!isElementHiddenForAria(rootElement)) {
      visit(fragment, rootElement, true);
    }

    const mergeStrings = (node) => {
      const merged = [];
      const buffer = [];
      const flush = () => {
        if (buffer.length === 0) return;
        const text = normalizeWhiteSpace(buffer.join(""));
        if (text) merged.push(text);
        buffer.length = 0;
      };
      for (const child of node.children) {
        if (typeof child === "string") {
          buffer.push(child);
        } else {
          flush();
          mergeStrings(child);
          merged.push(child);
        }
      }
      flush();
      node.children = merged;
      if (node.children.length === 1 && node.children[0] === node.name) {
        node.children = [];
      }
    };

    mergeStrings(fragment);
    return fragment;
  };

  const YAML_KEYWORDS = new Set(["y", "n", "yes", "no", "true", "false", "on", "off", "null"]);

  const yamlStringNeedsQuotes = (str) => {
    if (str.length === 0) return true;
    if (/^\s|\s$/.test(str)) return true;
    // oxlint-disable-next-line no-control-regex -- YAML control-character escaping per Playwright
    if (/[\u0000-\u0008\u000B\u000C\u000E-\u001F\u007F-\u009F]/.test(str)) return true;
    if (str.startsWith("-")) return true;
    if (/[\n:](\s|$)/.test(str)) return true;
    if (/\s#/.test(str)) return true;
    if (/[\n\r]/.test(str)) return true;
    if (/^[&*\],?!>|@"'#%]/.test(str)) return true;
    if (/[{}`]/.test(str)) return true;
    if (str.startsWith("[")) return true;
    if (!Number.isNaN(Number(str)) || YAML_KEYWORDS.has(str.toLowerCase())) return true;
    return false;
  };

  const yamlEscapeKeyIfNeeded = (str) => {
    if (!yamlStringNeedsQuotes(str)) return str;
    return `'${str.replace(/'/g, "''")}'`;
  };

  const yamlEscapeValueIfNeeded = (str) => {
    if (!yamlStringNeedsQuotes(str)) return str;
    const escaped = str.replace(
      // oxlint-disable-next-line no-control-regex -- YAML control-character escaping per Playwright
      /[\\"\u0000-\u001F\u007F-\u009F]/g,
      (ch) => {
        switch (ch) {
          case "\\":
            return "\\\\";
          case '"':
            return '\\"';
          case "\b":
            return "\\b";
          case "\f":
            return "\\f";
          case "\n":
            return "\\n";
          case "\r":
            return "\\r";
          case "\t":
            return "\\t";
          default:
            return `\\x${ch.charCodeAt(0).toString(16).padStart(2, "0")}`;
        }
      },
    );
    return `"${escaped}"`;
  };

  const createKey = (node) => {
    let key = node.role;
    if (node.name && node.name.length <= 900) {
      key += ` ${JSON.stringify(node.name)}`;
    }
    if (node.checked === "mixed") key += " [checked=mixed]";
    if (node.checked === true) key += " [checked]";
    if (node.disabled) key += " [disabled]";
    if (node.expanded) key += " [expanded]";
    if (node.invalid === "grammar" || node.invalid === "spelling") {
      key += ` [invalid=${node.invalid}]`;
    }
    if (node.invalid === true) key += " [invalid]";
    if (node.level) key += ` [level=${node.level}]`;
    if (node.pressed === "mixed") key += " [pressed=mixed]";
    if (node.pressed === true) key += " [pressed]";
    if (node.selected === true) key += " [selected]";
    if (node.box) {
      key += ` [box=${node.box.x},${node.box.y},${node.box.width},${node.box.height}]`;
    }
    return key;
  };

  const renderYaml = (fragment) => {
    const lines = [];
    const indent = (depth) => "  ".repeat(depth);
    const visitText = (text, depth) => {
      const escaped = yamlEscapeValueIfNeeded(text);
      if (escaped) lines.push(`${indent(depth)}- text: ${escaped}`);
    };
    const visitNode = (node, depth) => {
      const escapedKey = `${indent(depth)}- ${yamlEscapeKeyIfNeeded(createKey(node))}`;
      const props = [];
      if (node.props.url !== undefined) props.push(["url", node.props.url]);
      if (node.props.placeholder !== undefined) props.push(["placeholder", node.props.placeholder]);
      const singleTextChild =
        node.children.length === 1 && typeof node.children[0] === "string"
          ? node.children[0]
          : undefined;
      const atDepthLimit = maxDepth !== null && depth >= maxDepth;

      if (
        singleTextChild === undefined &&
        props.length === 0 &&
        (atDepthLimit || node.children.length === 0)
      ) {
        lines.push(escapedKey);
      } else if (singleTextChild !== undefined && props.length === 0) {
        lines.push(`${escapedKey}: ${yamlEscapeValueIfNeeded(singleTextChild)}`);
      } else {
        lines.push(`${escapedKey}:`);
        for (const [propName, propVal] of props) {
          lines.push(`${indent(depth + 1)}- /${propName}: ${yamlEscapeValueIfNeeded(propVal)}`);
        }
        if (singleTextChild !== undefined) {
          visitText(singleTextChild, depth + 1);
        } else if (!atDepthLimit) {
          for (const child of node.children) {
            if (typeof child === "string") {
              visitText(child, depth + 1);
            } else {
              visitNode(child, depth + 1);
            }
          }
        }
      }
    };

    for (const child of fragment.children) {
      if (typeof child === "string") {
        visitText(child, 0);
      } else {
        visitNode(child, 0);
      }
    }
    return lines.join("\n");
  };

  const describeElement = (element) => {
    let label = `<${element.localName}`;
    if (element.id) label += ` id="${element.id}"`;
    const cls = typeof element.className === "string" ? element.className.trim() : "";
    if (cls) label += ` class="${cls.split(/\s+/).slice(0, 3).join(" ")}"`;
    label += ">";
    const text = normalizeWhiteSpace(element.textContent ?? "").slice(0, 40);
    return text ? `${label}${text}` : label;
  };

  if (arg?.locator && typeof resolveLocator === "function") {
    let matches;
    try {
      matches = resolveLocator(
        document,
        arg.locator.selector,
        arg.locator.steps,
        undefined,
        arg.locator.by,
        arg.test_id_attribute,
      );
    } catch (error) {
      return {
        status: "invalid",
        selector: error?.goodfetchSelector ?? arg.locator.selector ?? null,
        message: String(error?.message ?? error),
      };
    }
    if (matches.length === 0) {
      return { status: "missing" };
    }
    if (matches.length > 1) {
      return { status: "ambiguous", matches: matches.map(describeElement) };
    }
    const fragment = buildTree(matches[0]);
    return { status: "ok", snapshot: renderYaml(fragment) };
  }

  const rootElement = document.body || document.documentElement;
  if (!rootElement) {
    return { status: "ok", snapshot: "" };
  }
  const fragment = buildTree(rootElement);
  return { status: "ok", snapshot: renderYaml(fragment) };
}
