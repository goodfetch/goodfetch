// Snapshots or re-checks runtime DOM node preservation, rendered text, CSSOM
// stylesheets (including `disabled`, `media.mediaText`, and recursive `@import`
// rules), Web Animations (`Animation`, `CSSAnimation`, and `CSSTransition`),
// and computed visual properties in the guard's isolated world so page scripts
// cannot observe or forge the check (ADR 0033; story:8-86). Runs in the main
// frame and every non-main descendant frame (in-process frames, including
// opaque-origin `data:` iframes, and attached cross-origin OOPIF targets).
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
  let snapshotState = null;
  let saved = null;
  let hasMatchingSnapshot = false;
  if (argument.mode === "snapshot") {
    snapshotState = {
      token: argument.token,
      root,
      body,
      children: children.map((node) => ({
        node,
        wasVisible: isVisible(node),
      })),
      cssAnims: new Map(),
      scriptAnims: new Map(),
      liveAnimatedProps: new WeakMap(),
    };
    globalThis[key] = snapshotState;
  } else {
    saved = globalThis[key];
    hasMatchingSnapshot = Boolean(saved && saved.token === argument.token);
    if (
      !hasMatchingSnapshot ||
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
    const disabled = sheet.disabled ? "1" : "0";
    const media = sheet.media?.mediaText ? String(sheet.media.mediaText) : "";
    const header = `${href || "inline"}[d=${disabled},m=${media}]`;
    if (seenSheets.has(sheet)) return `cycle:${header}`;
    seenSheets.add(sheet);
    try {
      const rules = sheet.cssRules;
      if (!rules) return `${header}:`;
      const parts = [];
      for (let i = 0; i < rules.length; i += 1) {
        const rule = rules[i];
        parts.push(rule.cssText);
        if (rule.styleSheet) {
          parts.push(`@import(${readSheet(rule.styleSheet, seenSheets)})`);
        }
      }
      return `${header}:${parts.join("\n")}`;
    } catch {
      return `opaque:${header}`;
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

  const isScriptAnimation = (anim) => anim?.constructor?.name === "Animation";
  const isCssAnimation = (anim) => anim?.constructor?.name === "CSSAnimation";
  const isCssTransition = (anim) => anim?.constructor?.name === "CSSTransition";
  const animationParts = [];
  const readAnimation = (anim, includePlayState) => {
    const effect = anim.effect;
    const target = effect && "target" in effect ? effect.target : null;
    const tag = target && target.tagName ? target.tagName.toLowerCase() : "";
    const id = target && target.id ? target.id : "";
    const pseudo =
      effect && "pseudoElement" in effect && effect.pseudoElement ? effect.pseudoElement : "";
    const composite =
      effect && "composite" in effect && effect.composite ? String(effect.composite) : "";
    let fill = "";
    let iterations = 1;
    let duration = "";
    let delay = "";
    let endDelay = "";
    let iterationStart = "";
    let direction = "";
    let easing = "";
    if (effect && typeof effect.getTiming === "function") {
      const timing = effect.getTiming();
      if (timing) {
        fill = timing.fill ? String(timing.fill) : "";
        if (typeof timing.iterations === "number") {
          iterations = timing.iterations;
        }
        duration = timing.duration !== undefined ? String(timing.duration) : "";
        delay = timing.delay !== undefined ? String(timing.delay) : "";
        endDelay = timing.endDelay !== undefined ? String(timing.endDelay) : "";
        iterationStart = timing.iterationStart !== undefined ? String(timing.iterationStart) : "";
        direction = timing.direction ? String(timing.direction) : "";
        easing = timing.easing ? String(timing.easing) : "";
      }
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
    let name = "";
    if ("animationName" in anim && anim.animationName) {
      name = String(anim.animationName);
    } else if ("transitionProperty" in anim && anim.transitionProperty) {
      name = String(anim.transitionProperty);
    }
    const playbackRate = typeof anim.playbackRate === "number" ? String(anim.playbackRate) : "";
    const statePart = includePlayState
      ? anim.playState || ""
      : anim.playState === "paused"
        ? "1"
        : "0";
    const timingPart = `${duration},${delay},${endDelay},${String(iterations)},${iterationStart},${direction},${easing}`;
    return {
      target,
      fp: `${tag}#${id}${pseudo}|${name}|${statePart}|${playbackRate}|${composite}|${fill}|${timingPart}|${keyframes}`,
      persists:
        fill === "forwards" ||
        fill === "both" ||
        iterations === Infinity ||
        anim.playbackRate === 0 ||
        anim.playState === "paused",
    };
  };
  const collectAnimations = (owner, prefix) => {
    if (!owner || typeof owner.getAnimations !== "function") return;
    const allAnims = owner.getAnimations();
    const scriptEntries = allAnims
      .filter(isScriptAnimation)
      .map((anim) => ({ anim, ...readAnimation(anim, true) }));
    animationParts.push(`${prefix}n=${scriptEntries.length}`);
    for (let i = 0; i < scriptEntries.length; i += 1) {
      animationParts.push(`${prefix}a${i}=${scriptEntries[i].fp}`);
    }
    if (snapshotState) {
      snapshotState.scriptAnims.set(
        prefix,
        scriptEntries.map((entry) => ({
          anim: entry.anim,
          target: entry.target,
          fp: entry.fp,
        })),
      );
    } else if (hasMatchingSnapshot && saved.scriptAnims) {
      const baseline = saved.scriptAnims.get(prefix) || [];
      for (let i = 0; i < scriptEntries.length; i += 1) {
        const live = scriptEntries[i];
        const matched = baseline.some(
          (base) => base.anim === live.anim && base.target === live.target && base.fp === live.fp,
        );
        if (!matched) {
          animationParts.push(`${prefix}amut${i}=${live.fp}`);
        }
      }
    }
    // Fingerprint `CSSAnimation` and `CSSTransition` target node identity,
    // name, paused state, playbackRate, composite, fill, timing fields, and
    // keyframes so `setKeyframes`, `updateTiming`, `pause()`, `playbackRate`,
    // and `effect.target` tampering are caught while benign non-persisting CSS
    // `@keyframes` animations may finish naturally during Step 4.
    const cssEntries = allAnims
      .filter((anim) => isCssAnimation(anim) || isCssTransition(anim))
      .map((anim) => ({ anim, ...readAnimation(anim, false) }));
    const persistentFps = cssEntries
      .filter((entry) => entry.persists)
      .map((entry) => entry.fp)
      .toSorted();
    animationParts.push(`${prefix}cn=${persistentFps.length}`);
    for (let i = 0; i < persistentFps.length; i += 1) {
      animationParts.push(`${prefix}c${i}=${persistentFps[i]}`);
    }
    if (snapshotState) {
      snapshotState.cssAnims.set(
        prefix,
        cssEntries.map((entry) => ({
          anim: entry.anim,
          target: entry.target,
          fp: entry.fp,
        })),
      );
    } else if (hasMatchingSnapshot && saved.cssAnims) {
      const baseline = saved.cssAnims.get(prefix) || [];
      for (let i = 0; i < cssEntries.length; i += 1) {
        const live = cssEntries[i];
        const matched = baseline.some(
          (base) => base.anim === live.anim && base.target === live.target && base.fp === live.fp,
        );
        if (!matched) {
          animationParts.push(`${prefix}cmut${i}=${live.fp}`);
        }
      }
    }
  };

  const KEYFRAME_META_KEYS = new Set(["offset", "computedOffset", "easing", "composite"]);
  const toKebabProp = (prop) => prop.replace(/[A-Z]/g, (m) => `-${m.toLowerCase()}`);
  const addExpandedTransitionProp = (prop, out) => {
    const lower = prop.toLowerCase();
    if (lower === "background") {
      out.add("background-color");
      out.add("background-image");
    } else if (lower === "font") {
      out.add("font-size");
    } else if (lower !== "all" && lower !== "none") {
      out.add(lower);
    }
  };
  const getSavedLiveProps = (store, el, pseudo) => store?.get(el)?.get(pseudo) || null;
  const setSavedLiveProps = (store, el, pseudo, props) => {
    let byPseudo = store.get(el);
    if (!byPseudo) {
      byPseudo = new Map();
      store.set(el, byPseudo);
    }
    byPseudo.set(pseudo, props);
  };
  const animatedPropsForElement = (el, pseudo) => {
    const exempt = new Set();
    const liveProps = new Set();
    if (typeof el.getAnimations === "function") {
      const elAnims = el.getAnimations({ subtree: pseudo !== "" });
      for (let i = 0; i < elAnims.length; i += 1) {
        const anim = elAnims[i];
        if (
          anim.playState !== "running" ||
          !Number.isFinite(anim.playbackRate) ||
          anim.playbackRate === 0
        ) {
          continue;
        }
        const effect = anim.effect;
        if (!effect || effect.target !== el) continue;
        const targetPseudo = effect.pseudoElement ? String(effect.pseudoElement) : "";
        if (targetPseudo !== pseudo) continue;
        const computed =
          typeof effect.getComputedTiming === "function" ? effect.getComputedTiming() : null;
        const activeDuration =
          computed && typeof computed.activeDuration === "number" ? computed.activeDuration : 0;
        if (
          !(
            activeDuration > 0 &&
            computed &&
            computed.progress !== null &&
            typeof computed.localTime === "number" &&
            typeof computed.delay === "number" &&
            computed.localTime >= computed.delay &&
            computed.localTime < computed.delay + activeDuration
          )
        ) {
          continue;
        }
        if (isCssAnimation(anim)) {
          if (typeof effect.getKeyframes === "function") {
            for (const kf of effect.getKeyframes()) {
              for (const propKey of Object.keys(kf)) {
                if (!KEYFRAME_META_KEYS.has(propKey)) {
                  liveProps.add(toKebabProp(propKey));
                }
              }
            }
          }
        } else if (isCssTransition(anim) && anim.transitionProperty) {
          addExpandedTransitionProp(String(anim.transitionProperty), liveProps);
        }
      }
    }
    if (snapshotState) {
      if (liveProps.size > 0) {
        setSavedLiveProps(snapshotState.liveAnimatedProps, el, pseudo, liveProps);
      }
      for (const prop of liveProps) {
        exempt.add(prop);
      }
    } else if (hasMatchingSnapshot && saved.liveAnimatedProps) {
      const savedLive = getSavedLiveProps(saved.liveAnimatedProps, el, pseudo);
      if (savedLive) {
        for (const prop of savedLive) {
          exempt.add(prop);
        }
      }
    } else {
      for (const prop of liveProps) {
        exempt.add(prop);
      }
    }
    return exempt;
  };

  const MAX_VISUAL_ELEMENTS = 128;
  const VISUAL_PROPS = [
    ["pos", "position", "position"],
    ["tr", "transform", "transform"],
    ["tl", "translate", "translate"],
    ["sc", "scale", "scale"],
    ["rt", "rotate", "rotate"],
    ["cp", "clip-path", "clipPath"],
    ["fl", "filter", "filter"],
    ["bg", "background-image", "backgroundImage"],
    ["bc", "background-color", "backgroundColor"],
    ["c", "color", "color"],
    ["fs", "font-size", "fontSize"],
    ["d", "display", "display"],
    ["v", "visibility", "visibility"],
    ["o", "opacity", "opacity"],
    ["z", "z-index", "zIndex"],
    ["w", "width", "width"],
    ["h", "height", "height"],
    ["mt", "margin-top", "marginTop"],
    ["mr", "margin-right", "marginRight"],
    ["mb", "margin-bottom", "marginBottom"],
    ["ml", "margin-left", "marginLeft"],
    ["ox", "overflow-x", "overflowX"],
    ["oy", "overflow-y", "overflowY"],
    ["bs", "box-shadow", "boxShadow"],
  ];
  const INSET_PROPS = [
    ["t", "top", "top"],
    ["l", "left", "left"],
    ["r", "right", "right"],
    ["b", "bottom", "bottom"],
  ];
  const visualParts = [];
  const readStyleProps = (el, style, pseudo) => {
    const exempt = animatedPropsForElement(el, pseudo);
    const parts = [];
    if (pseudo) {
      parts.push(`cnt=${style.content}`);
    }
    for (let i = 0; i < VISUAL_PROPS.length; i += 1) {
      const [shortKey, cssProp, domProp] = VISUAL_PROPS[i];
      parts.push(`${shortKey}=${exempt.has(cssProp) ? "~" : style[domProp]}`);
    }
    if (style.position !== "static") {
      for (let i = 0; i < INSET_PROPS.length; i += 1) {
        const [shortKey, cssProp, domProp] = INSET_PROPS[i];
        parts.push(`${shortKey}=${exempt.has(cssProp) ? "~" : style[domProp]}`);
      }
    }
    if (exempt.size > 0) {
      parts.push(`an=${style.animationName}`);
      parts.push(`tp=${style.transitionProperty}`);
    }
    return parts.join("|");
  };
  const readVisualProps = (el) => {
    if (!el || !el.isConnected) return "disconnected";
    const view = (el.ownerDocument && el.ownerDocument.defaultView) || globalThis;
    if (!view || typeof view.getComputedStyle !== "function") return "no-view";
    const style = view.getComputedStyle(el);
    const tag = el.tagName ? el.tagName.toLowerCase() : "";
    const id = el.id ? `#${el.id}` : "";
    const parts = [`${tag}${id}`, readStyleProps(el, style, "")];
    for (const pseudo of ["::before", "::after"]) {
      const pseudoStyle = view.getComputedStyle(el, pseudo);
      if (pseudoStyle && pseudoStyle.content !== "none" && pseudoStyle.content !== "normal") {
        parts.push(`${pseudo}[${readStyleProps(el, pseudoStyle, pseudo)}]`);
      }
    }
    return parts.join("|");
  };
  const collectSubtreeVisuals = (container, prefix) => {
    const queue = [...container.children];
    visualParts.push(`${prefix}children=${queue.length}`);
    let head = 0;
    let visited = 0;
    while (head < queue.length && visited < MAX_VISUAL_ELEMENTS) {
      const el = queue[head];
      head += 1;
      visualParts.push(`${prefix}e${visited}=${readVisualProps(el)}`);
      visited += 1;
      if (el.children && el.children.length > 0 && queue.length < MAX_VISUAL_ELEMENTS) {
        for (let i = 0; i < el.children.length && queue.length < MAX_VISUAL_ELEMENTS; i += 1) {
          queue.push(el.children[i]);
        }
      }
    }
  };
  const collectDocVisuals = (doc, prefix) => {
    if (!doc) return;
    if (doc.documentElement) {
      visualParts.push(`${prefix}root=${readVisualProps(doc.documentElement)}`);
    }
    if (doc.body) {
      visualParts.push(`${prefix}body=${readVisualProps(doc.body)}`);
      collectSubtreeVisuals(doc.body, prefix);
    }
  };
  const collectShadowVisuals = (shadowRoot, prefix) => {
    if (!shadowRoot) return;
    collectSubtreeVisuals(shadowRoot, prefix);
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
