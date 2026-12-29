// Snapshots or re-checks runtime DOM node preservation, rendered text, and
// CSSOM stylesheets in the guard's isolated world so page scripts cannot
// observe or forge the check (ADR 0033; story:8-86).
// oxlint-disable-next-line no-unused-vars -- `Runtime.callFunctionOn` calls it
function challengeIdentity(argument) {
  const key = Symbol.for("goodfetch.challenge_identity");
  const isVisible = (el) => {
    if (!el || !el.isConnected) return false;
    const style = getComputedStyle(el);
    return style.display !== "none" && style.visibility !== "hidden" && style.opacity !== "0";
  };
  const collapse = (text) => (text || "").replace(/\s+/g, " ").trim();
  const baseHref = (href) => (href || "").split(/[?#]/)[0];
  const root = document.documentElement;
  const body = document.body;
  const children = body ? [...body.children] : [];

  let rootPreserved = true;
  if (argument.mode === "snapshot") {
    globalThis[key] = {
      token: argument.token,
      root,
      body,
      children: children.map((node) => ({
        node,
        wasVisible: isVisible(node),
      })),
    };
  } else {
    const saved = globalThis[key];
    if (
      !saved ||
      saved.token !== argument.token ||
      saved.root !== root ||
      saved.body !== body ||
      !saved.children.every(
        (entry) => entry.node.isConnected && (!entry.wasVisible || isVisible(entry.node)),
      )
    ) {
      rootPreserved = false;
    }
  }

  const readSheet = (sheet) => {
    const href = baseHref(sheet.href);
    try {
      const rules = sheet.cssRules;
      if (!rules) return `${href || "inline"}:`;
      const parts = [];
      for (let i = 0; i < rules.length; i += 1) {
        parts.push(rules[i].cssText);
      }
      return `${href || "inline"}:${parts.join("\n")}`;
    } catch {
      return `opaque:${href}`;
    }
  };

  const sheetParts = [];
  const collectSheets = (owner, prefix) => {
    if (!owner) return;
    if (owner.adoptedStyleSheets) {
      for (let i = 0; i < owner.adoptedStyleSheets.length; i += 1) {
        sheetParts.push(`${prefix}a${i}=${readSheet(owner.adoptedStyleSheets[i])}`);
      }
    }
    if (owner.styleSheets) {
      for (let i = 0; i < owner.styleSheets.length; i += 1) {
        sheetParts.push(`${prefix}s${i}=${readSheet(owner.styleSheets[i])}`);
      }
    }
  };

  let passwordInputs = 0;
  const seenDocs = new Set();
  const walkTree = (container, prefix) => {
    if (!container) return;
    let frameIndex = 0;
    let shadowIndex = 0;
    for (const el of container.querySelectorAll("*")) {
      const tag = el.tagName.toLowerCase();
      if (tag === "input") {
        const domType = (el.type || "").toLowerCase();
        const attrType = (el.getAttribute("type") || "").toLowerCase();
        if (domType === "password" || attrType === "password") {
          passwordInputs += 1;
        }
      }
      if (el.shadowRoot) {
        const subPrefix = `${prefix}sh${shadowIndex}:`;
        shadowIndex += 1;
        collectSheets(el.shadowRoot, subPrefix);
        walkTree(el.shadowRoot, subPrefix);
      }
      if (tag === "iframe" || tag === "frame" || tag === "object" || tag === "embed") {
        try {
          const subDoc = el.contentDocument;
          if (subDoc && !seenDocs.has(subDoc)) {
            seenDocs.add(subDoc);
            const subPrefix = `${prefix}f${frameIndex}:`;
            frameIndex += 1;
            collectSheets(subDoc, subPrefix);
            walkTree(subDoc, subPrefix);
          }
        } catch {
          // Cross-origin frame stylesheets are opaque to JS; CDP tracks the frame tree.
        }
      }
    }
  };

  seenDocs.add(document);
  collectSheets(document, "");
  if (root) {
    walkTree(document, "");
  }

  const rawBodyText = body ? collapse(body.innerText || "") : "";
  const bodyText =
    rawBodyText.length > 4096 ? `${rawBodyText.length}:${rawBodyText.slice(0, 4096)}` : rawBodyText;
  const rawSheets = sheetParts.join("\u001f");
  const digestSheets = (text) => {
    let h1 = 0x811c9dc5;
    let h2 = 0x9e3779b9;
    for (let i = 0; i < text.length; i += 1) {
      const c = text.charCodeAt(i);
      h1 = Math.imul(h1 ^ c, 0x01000193) >>> 0;
      h2 = Math.imul(h2 ^ (c + i), 0x85ebca6b) >>> 0;
    }
    return `${text.length}:${h1.toString(16)}:${h2.toString(16)}`;
  };
  const stylesheetSignature =
    rawSheets.length > 16384 ? `${digestSheets(rawSheets)}:${rawSheets.slice(0, 4096)}` : rawSheets;

  return {
    title: collapse(document.title || ""),
    password_inputs: passwordInputs,
    body_text: bodyText,
    root_preserved: rootPreserved,
    stylesheet_signature: stylesheetSignature,
  };
}
