// Reads the served top document's main-content word count (excluding the
// matched consent-wall overlay so the prompt's own text never counts as
// article content) and checks JSON-LD `isAccessibleForFree: false` sections
// for ADR 0052's `withholds_content` test before accepting a consent wall
// (#4925). Runs in the top document's isolated guard world.
// oxlint-disable-next-line no-unused-vars -- `Runtime.callFunctionOn` calls it
function servedContent(selector) {
  let overlay = null;
  if (typeof selector === "string" && selector.length > 0) {
    try {
      overlay = document.querySelector(selector);
    } catch {
      overlay = null;
    }
  }

  let paidSectionEmpty = false;
  const paidSelectors = [];
  for (const script of document.querySelectorAll('script[type="application/ld+json"]')) {
    try {
      const data = JSON.parse(script.textContent || "");
      const stack = Array.isArray(data) ? [...data] : [data];
      while (stack.length > 0) {
        const node = stack.pop();
        if (!node || typeof node !== "object") continue;
        if (node.isAccessibleForFree === false || node.isAccessibleForFree === "False") {
          if (typeof node.cssSelector === "string" && node.cssSelector.length > 0) {
            paidSelectors.push(node.cssSelector);
          }
        }
        if (Array.isArray(node.hasPart)) {
          for (const part of node.hasPart) stack.push(part);
        } else if (node.hasPart && typeof node.hasPart === "object") {
          stack.push(node.hasPart);
        }
        if (Array.isArray(node["@graph"])) {
          for (const item of node["@graph"]) stack.push(item);
        }
      }
    } catch {
      // ignore malformed JSON-LD
    }
  }
  for (const sel of paidSelectors) {
    try {
      const el = document.querySelector(sel);
      if (!el || (el.textContent || "").trim().length === 0) {
        paidSectionEmpty = true;
        break;
      }
    } catch {
      // ignore invalid selector
    }
  }

  const wordCount = (text) => {
    const trimmed = (text || "").trim();
    return trimmed.length === 0 ? 0 : trimmed.split(/\s+/).length;
  };

  const NON_RENDERED_TAGS = new Set(["SCRIPT", "STYLE", "NOSCRIPT", "TEMPLATE"]);
  const win = document.defaultView;
  const styleCache = new Map();
  const getStyle = (el) => {
    if (styleCache.has(el)) return styleCache.get(el);
    const style =
      win && typeof win.getComputedStyle === "function" ? win.getComputedStyle(el) : null;
    styleCache.set(el, style);
    return style;
  };
  const isHiddenFrom = (startEl) => {
    let explicitVisible = false;
    for (let el = startEl; el; el = el.parentElement) {
      if (typeof el.tagName === "string" && NON_RENDERED_TAGS.has(el.tagName.toUpperCase())) {
        return true;
      }
      if (
        el.hidden === true ||
        (typeof el.hasAttribute === "function" && el.hasAttribute("hidden"))
      ) {
        return true;
      }
      if (el.style && el.style.visibility === "visible") {
        explicitVisible = true;
      }
      const style = getStyle(el);
      if (style) {
        if (style.display === "none") return true;
        if (
          !explicitVisible &&
          (style.visibility === "hidden" || style.visibility === "collapse")
        ) {
          return true;
        }
      }
    }
    return false;
  };

  let mainEl = null;
  for (const candidate of document.querySelectorAll("main, article")) {
    if (overlay && overlay.contains(candidate)) continue;
    mainEl = candidate;
    break;
  }
  if (!mainEl) {
    mainEl = document.body;
  }
  let mainWords = 0;
  if (mainEl) {
    if (overlay && overlay.contains(mainEl)) {
      mainWords = 0;
    } else if (overlay && mainEl.contains(overlay)) {
      const walker = document.createTreeWalker(mainEl, NodeFilter.SHOW_TEXT, {
        acceptNode(node) {
          if (
            overlay.contains(node) ||
            (node.parentElement && overlay.contains(node.parentElement))
          ) {
            return NodeFilter.FILTER_REJECT;
          }
          if (isHiddenFrom(node.parentElement)) {
            return NodeFilter.FILTER_REJECT;
          }
          return NodeFilter.FILTER_ACCEPT;
        },
      });
      let text = "";
      while (walker.nextNode() !== null) {
        text += ` ${walker.currentNode.nodeValue || ""}`;
      }
      mainWords = wordCount(text);
    } else if (!isHiddenFrom(mainEl)) {
      mainWords = wordCount(
        typeof mainEl.innerText === "string" ? mainEl.innerText : mainEl.textContent || "",
      );
    }
  }

  return {
    paid_section_empty: paidSectionEmpty,
    main_words: mainWords,
  };
}
