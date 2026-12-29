// Snapshots or re-checks the live main document's structural identity in the
// guard's isolated world so page scripts cannot observe or forge the check
// (ADR 0033; story:8-86).
// oxlint-disable-next-line no-unused-vars -- `Runtime.callFunctionOn` calls it
function challengeIdentity(argument) {
  const key = Symbol.for("goodfetch.challenge_identity");
  const isVisible = (el) => {
    if (!el || !el.isConnected) return false;
    const style = getComputedStyle(el);
    return style.display !== "none" && style.visibility !== "hidden" && style.opacity !== "0";
  };
  const collapse = (text) => (text || "").replace(/\s+/g, " ").trim();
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

  // Collect elements across the document and any open shadow roots so an
  // attacker cannot hide a phishing form or overlay inside a shadow root.
  const allElements = [];
  const walkTree = (container) => {
    for (const el of container.querySelectorAll("*")) {
      allElements.push(el);
      if (el.shadowRoot) {
        walkTree(el.shadowRoot);
      }
    }
  };
  if (root) {
    walkTree(document);
  }

  let passwordInputs = 0;
  const editableInputs = [];
  const forms = [];
  const headings = [];
  const iframes = [];
  const links = [];

  for (const el of allElements) {
    const tag = el.tagName.toLowerCase();
    if (tag === "input") {
      const domType = (el.type || "").toLowerCase();
      const attrType = (el.getAttribute("type") || "").toLowerCase();
      if (domType === "password" || attrType === "password") {
        passwordInputs += 1;
      }
      if (domType === "hidden" && attrType !== "password") {
        continue;
      }
      editableInputs.push(`${tag}|${domType}|${el.getAttribute("name") || ""}|${el.id || ""}`);
    } else if (tag === "textarea" || tag === "select") {
      if (isVisible(el)) {
        editableInputs.push(`${tag}||${el.getAttribute("name") || ""}|${el.id || ""}`);
      }
    } else if (tag === "form") {
      const method = (el.getAttribute("method") || "get").toLowerCase();
      const action = el.getAttribute("action") || "";
      forms.push(`${method}|${action}`);
    } else if (tag === "h1" || tag === "h2" || tag === "h3") {
      headings.push(collapse(el.innerText || el.textContent || ""));
    } else if (tag === "iframe") {
      const src = el.getAttribute("src") || "";
      const srcdoc = el.getAttribute("srcdoc");
      const docTag = srcdoc === null ? "" : `srcdoc:${srcdoc.length}:${srcdoc.slice(0, 128)}`;
      iframes.push(`${src}|${docTag}`);
    } else if (tag === "a" && el.hasAttribute("href")) {
      links.push(el.getAttribute("href") || "");
    }
    if (
      tag !== "input" &&
      tag !== "textarea" &&
      tag !== "select" &&
      el.hasAttribute("contenteditable") &&
      el.isContentEditable &&
      isVisible(el)
    ) {
      editableInputs.push(`${tag}|contenteditable||${el.id || ""}`);
    }
  }

  const bodyLandmarks = children.map((el) => {
    const tag = el.tagName.toLowerCase();
    const id = el.id ? `#${el.id}` : "";
    const src = el.getAttribute("src");
    if (!src) return `${tag}${id}`;
    const baseSrc = src.split(/[?#]/)[0];
    return `${tag}${id}[src=${baseSrc}]`;
  });

  const rawBodyText = body ? collapse(body.innerText || "") : "";
  const bodyText =
    rawBodyText.length > 4096 ? `${rawBodyText.length}:${rawBodyText.slice(0, 4096)}` : rawBodyText;

  return {
    title: collapse(document.title || ""),
    password_inputs: passwordInputs,
    forms,
    editable_inputs: editableInputs,
    headings,
    iframes,
    links,
    body_landmarks: bodyLandmarks,
    body_text: bodyText,
    root_preserved: rootPreserved,
  };
}
