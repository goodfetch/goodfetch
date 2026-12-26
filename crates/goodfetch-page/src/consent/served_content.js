// Reads the served top document's main-content word count (excluding the
// matched consent-wall overlay so the prompt's own text never counts as
// article content) and checks JSON-LD `isAccessibleForFree: false` sections
// for ADR 0052's `withholds_content` test before accepting a consent wall
// (#4925). Runs in the top document's isolated guard world.
/* eslint-disable unicorn/consistent-function-scoping -- `Runtime.callFunctionOn` runs one standalone function */
// eslint-disable-next-line no-unused-vars -- `Runtime.callFunctionOn` calls it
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

  const mainEl = document.querySelector("main, article") || document.body;
  let mainWords = 0;
  if (mainEl) {
    if (overlay && overlay === mainEl) {
      mainWords = 0;
    } else if (overlay && mainEl.contains(overlay)) {
      const walker = document.createTreeWalker(mainEl, NodeFilter.SHOW_TEXT, {
        acceptNode(node) {
          if (overlay.contains(node)) return NodeFilter.FILTER_REJECT;
          const parent = node.parentElement;
          if (
            parent &&
            (parent.tagName === "SCRIPT" ||
              parent.tagName === "STYLE" ||
              parent.tagName === "NOSCRIPT")
          ) {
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
    } else {
      mainWords = wordCount(mainEl.innerText || mainEl.textContent || "");
    }
  }

  return {
    paid_section_empty: paidSectionEmpty,
    main_words: mainWords,
  };
}
