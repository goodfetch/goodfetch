// Snapshots or re-checks runtime DOM node preservation, rendered text, CSSOM
// stylesheets (including recursive `@import` rules), script-created Web
// Animations (`getAnimations`), and computed visual properties in the guard's
// isolated world so page scripts cannot observe or forge the check (ADR 0033;
// story:8-86). Runs in the main frame and every non-main descendant frame
// (in-process frames, including opaque-origin `data:` iframes, and attached
// cross-origin OOPIF targets).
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

  const readSheet = (sheet, seenSheets) => {
    if (!sheet) return "";
    const href = baseHref(sheet.href);
    if (seenSheets.has(sheet)) return `cycle:${href || "inline"}`;
    seenSheets.add(sheet);
    try {
      const rules = sheet.cssRules;
      if (!rules) return `${href || "inline"}:`;
      const parts = [];
      for (let i = 0; i < rules.length; i += 1) {
        const rule = rules[i];
        parts.push(rule.cssText);
        if (rule.styleSheet) {
          parts.push(`@import(${readSheet(rule.styleSheet, seenSheets)})`);
        }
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
        sheetParts.push(`${prefix}a${i}=${readSheet(owner.adoptedStyleSheets[i], new Set())}`);
      }
    }
    if (owner.styleSheets) {
      for (let i = 0; i < owner.styleSheets.length; i += 1) {
        sheetParts.push(`${prefix}s${i}=${readSheet(owner.styleSheets[i], new Set())}`);
      }
    }
  };

  // Only script-created WAAPI animations (`Animation`) can alter presentation
  // without changing DOM attributes or CSSOM; CSS `@keyframes` (`CSSAnimation`)
  // and transitions (`CSSTransition`) are already bound by CSSOM/DOM and may
  // legitimately finish while an honest solver runs.
  const isScriptAnimation = (anim) => anim?.constructor?.name === "Animation";
  const animationParts = [];
  const readAnimation = (anim) => {
    const effect = anim.effect;
    const target = effect && "target" in effect ? effect.target : null;
    const tag = target && target.tagName ? target.tagName.toLowerCase() : "";
    const id = target && target.id ? target.id : "";
    const pseudo =
      effect && "pseudoElement" in effect && effect.pseudoElement ? effect.pseudoElement : "";
    const composite =
      effect && "composite" in effect && effect.composite ? String(effect.composite) : "";
    let fill = "";
    if (effect && typeof effect.getTiming === "function") {
      const timing = effect.getTiming();
      fill = timing && timing.fill ? String(timing.fill) : "";
    }
    let keyframes = "";
    if (effect && typeof effect.getKeyframes === "function") {
      keyframes = effect
        .getKeyframes()
        .map((kf) =>
          Object.keys(kf)
            .toSorted()
            .map((prop) => `${prop}=${String(kf[prop])}`)
            .join(","),
        )
        .join(";");
    }
    return `${tag}#${id}${pseudo}|${anim.playState || ""}|${composite}|${fill}|${keyframes}`;
  };
  const collectAnimations = (owner, prefix) => {
    if (!owner || typeof owner.getAnimations !== "function") return;
    const anims = owner.getAnimations().filter(isScriptAnimation);
    animationParts.push(`${prefix}n=${anims.length}`);
    for (let i = 0; i < anims.length; i += 1) {
      animationParts.push(`${prefix}a${i}=${readAnimation(anims[i])}`);
    }
  };

  const hasCssMotion = (style) =>
    (Boolean(style.animationName) && style.animationName !== "none") ||
    (Boolean(style.transitionProperty) &&
      style.transitionProperty !== "none" &&
      Boolean(style.transitionDuration) &&
      style.transitionDuration !== "0s");

  const visualParts = [];
  const readVisualProps = (el) => {
    if (!el || !el.isConnected) return "disconnected";
    const view = (el.ownerDocument && el.ownerDocument.defaultView) || globalThis;
    if (!view || typeof view.getComputedStyle !== "function") return "no-view";
    const style = view.getComputedStyle(el);
    const tag = el.tagName ? el.tagName.toLowerCase() : "";
    const id = el.id ? `#${el.id}` : "";
    if (hasCssMotion(style)) {
      return [
        `${tag}${id}`,
        `pos=${style.position}`,
        `bg=${style.backgroundImage}`,
        `d=${style.display}`,
        `an=${style.animationName}`,
      ].join("|");
    }
    return [
      `${tag}${id}`,
      `pos=${style.position}`,
      `tr=${style.transform}`,
      `cp=${style.clipPath}`,
      `fl=${style.filter}`,
      `bg=${style.backgroundImage}`,
      `bc=${style.backgroundColor}`,
      `c=${style.color}`,
      `fs=${style.fontSize}`,
      `d=${style.display}`,
      `v=${style.visibility}`,
      `o=${style.opacity}`,
      `z=${style.zIndex}`,
    ].join("|");
  };
  const collectDocVisuals = (doc, prefix) => {
    if (!doc) return;
    if (doc.documentElement) {
      visualParts.push(`${prefix}root=${readVisualProps(doc.documentElement)}`);
    }
    if (doc.body) {
      visualParts.push(`${prefix}body=${readVisualProps(doc.body)}`);
      const kids = [...doc.body.children];
      visualParts.push(`${prefix}children=${kids.length}`);
      for (let i = 0; i < kids.length; i += 1) {
        visualParts.push(`${prefix}c${i}=${readVisualProps(kids[i])}`);
      }
    }
  };
  const collectShadowVisuals = (shadowRoot, prefix) => {
    if (!shadowRoot) return;
    const kids = [...shadowRoot.children];
    visualParts.push(`${prefix}children=${kids.length}`);
    for (let i = 0; i < kids.length; i += 1) {
      visualParts.push(`${prefix}c${i}=${readVisualProps(kids[i])}`);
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
        collectAnimations(el.shadowRoot, subPrefix);
        collectShadowVisuals(el.shadowRoot, subPrefix);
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
            collectAnimations(subDoc, subPrefix);
            collectDocVisuals(subDoc, subPrefix);
            walkTree(subDoc, subPrefix);
          }
        } catch {
          // Opaque-origin and cross-origin child documents are verified independently in their own guard world and via CDP DOM.getDocument.
        }
      }
    }
  };

  seenDocs.add(document);
  collectSheets(document, "");
  collectAnimations(document, "");
  collectDocVisuals(document, "");
  if (root) {
    walkTree(document, "");
  }

  const rawBodyText = body ? collapse(body.innerText || "") : "";
  const bodyText =
    rawBodyText.length > 4096 ? `${rawBodyText.length}:${rawBodyText.slice(0, 4096)}` : rawBodyText;
  const digestText = (text) => {
    let h1 = 0x811c9dc5;
    let h2 = 0x9e3779b9;
    for (let i = 0; i < text.length; i += 1) {
      const c = text.charCodeAt(i);
      h1 = Math.imul(h1 ^ c, 0x01000193) >>> 0;
      h2 = Math.imul(h2 ^ (c + i), 0x85ebca6b) >>> 0;
    }
    return `${text.length}:${h1.toString(16)}:${h2.toString(16)}`;
  };
  const boundSignature = (raw) =>
    raw.length > 16384 ? `${digestText(raw)}:${raw.slice(0, 4096)}` : raw;

  return {
    title: collapse(document.title || ""),
    password_inputs: passwordInputs,
    body_text: bodyText,
    root_preserved: rootPreserved,
    stylesheet_signature: boundSignature(sheetParts.join("\u001f")),
    animation_signature: boundSignature(animationParts.join("\u001f")),
    visual_signature: boundSignature(visualParts.join("\u001f")),
  };
}
