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
    if (effect && typeof effect.getTiming === "function") {
      const timing = effect.getTiming();
      fill = timing && timing.fill ? String(timing.fill) : "";
      if (timing && typeof timing.iterations === "number") {
        iterations = timing.iterations;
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
    const statePart = includePlayState ? anim.playState || "" : "";
    return {
      fp: `${tag}#${id}${pseudo}|${name}|${statePart}|${composite}|${fill}|${keyframes}`,
      persists: fill === "forwards" || fill === "both" || iterations === Infinity,
    };
  };
  const collectAnimations = (owner, prefix) => {
    if (!owner || typeof owner.getAnimations !== "function") return;
    const allAnims = owner.getAnimations();
    const scriptAnims = allAnims.filter(isScriptAnimation);
    animationParts.push(`${prefix}n=${scriptAnims.length}`);
    for (let i = 0; i < scriptAnims.length; i += 1) {
      animationParts.push(`${prefix}a${i}=${readAnimation(scriptAnims[i], true).fp}`);
    }
    // Fingerprint `CSSAnimation` and `CSSTransition` target/name/composite/fill/
    // keyframes (excluding volatile `playState`) so `effect.setKeyframes` and
    // `updateTiming` tampering are caught while benign non-persisting CSS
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
        cssEntries.map((entry) => ({ anim: entry.anim, fp: entry.fp })),
      );
    } else if (hasMatchingSnapshot && saved.cssAnims) {
      const baseline = saved.cssAnims.get(prefix) || [];
      for (let i = 0; i < cssEntries.length; i += 1) {
        const live = cssEntries[i];
        const matched = baseline.some((base) => base.anim === live.anim && base.fp === live.fp);
        if (!matched) {
          animationParts.push(`${prefix}cmut${i}=${live.fp}`);
        }
      }
    }
  };

  const KEYFRAME_META_KEYS = new Set(["offset", "computedOffset", "easing", "composite"]);
  const toKebabProp = (prop) => prop.replace(/[A-Z]/g, (m) => `-${m.toLowerCase()}`);
  const parseTimeMs = (raw) => {
    const s = (raw || "").trim().toLowerCase();
    if (!s) return 0;
    if (s.endsWith("ms")) {
      const n = Number.parseFloat(s.slice(0, -2));
      return Number.isFinite(n) ? n : 0;
    }
    if (s.endsWith("s")) {
      const n = Number.parseFloat(s.slice(0, -1));
      return Number.isFinite(n) ? n * 1000 : 0;
    }
    const n = Number.parseFloat(s);
    return Number.isFinite(n) ? n : 0;
  };
  const splitCssList = (raw) =>
    (raw || "")
      .split(",")
      .map((part) => part.trim())
      .filter((part) => part.length > 0);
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
  const mediaMatches = (media) => {
    const text = media?.mediaText ? String(media.mediaText).trim() : "";
    if (!text) return true;
    if (typeof globalThis.matchMedia !== "function") return true;
    try {
      return globalThis.matchMedia(text).matches;
    } catch {
      return true;
    }
  };
  const collectKeyframesFromRuleList = (rules, map, seenSheets) => {
    for (let i = 0; i < rules.length; i += 1) {
      const rule = rules[i];
      if (rule.type === 7 && rule.name && rule.cssRules) {
        let props = map.get(rule.name);
        if (!props) {
          props = new Set();
          map.set(rule.name, props);
        }
        for (let j = 0; j < rule.cssRules.length; j += 1) {
          const kfStyle = rule.cssRules[j].style;
          if (!kfStyle) continue;
          for (let k = 0; k < kfStyle.length; k += 1) {
            props.add(kfStyle[k].toLowerCase());
          }
        }
      } else if (rule.styleSheet) {
        if (!mediaMatches(rule.media)) continue;
        collectKeyframesFromSheet(rule.styleSheet, map, seenSheets);
      } else if (rule.cssRules) {
        if (!mediaMatches(rule.media)) continue;
        collectKeyframesFromRuleList(rule.cssRules, map, seenSheets);
      }
    }
  };
  const collectKeyframesFromSheet = (sheet, map, seenSheets) => {
    if (!sheet || sheet.disabled || !mediaMatches(sheet.media) || seenSheets.has(sheet)) return;
    seenSheets.add(sheet);
    try {
      const rules = sheet.cssRules;
      if (!rules) return;
      collectKeyframesFromRuleList(rules, map, seenSheets);
    } catch {
      // Opaque cross-origin stylesheet: live animations are still inspected via getAnimations().
    }
  };
  const buildKeyframesMap = (owner) => {
    const map = new Map();
    if (!owner) return map;
    const seen = new Set();
    if (owner.adoptedStyleSheets) {
      for (let i = 0; i < owner.adoptedStyleSheets.length; i += 1) {
        collectKeyframesFromSheet(owner.adoptedStyleSheets[i], map, seen);
      }
    }
    if (owner.styleSheets) {
      for (let i = 0; i < owner.styleSheets.length; i += 1) {
        collectKeyframesFromSheet(owner.styleSheets[i], map, seen);
      }
    }
    return map;
  };
  const animatedPropsForElement = (el, style, keyframesMap) => {
    const exempt = new Set();
    const animNames = splitCssList(style.animationName);
    const animDurs = splitCssList(style.animationDuration).map(parseTimeMs);
    const animDelays = splitCssList(style.animationDelay).map(parseTimeMs);
    for (let i = 0; i < animNames.length; i += 1) {
      const name = animNames[i];
      if (name.toLowerCase() === "none") continue;
      const dur = animDurs.length > 0 ? animDurs[i % animDurs.length] : 0;
      const delay = animDelays.length > 0 ? animDelays[i % animDelays.length] : 0;
      if (dur <= 0 && delay <= 0) continue;
      const kfProps = keyframesMap.get(name);
      if (kfProps) {
        for (const prop of kfProps) {
          exempt.add(prop);
        }
      }
    }
    const transProps = splitCssList(style.transitionProperty);
    const transDurs = splitCssList(style.transitionDuration).map(parseTimeMs);
    const transDelays = splitCssList(style.transitionDelay).map(parseTimeMs);
    for (let i = 0; i < transProps.length; i += 1) {
      const prop = transProps[i];
      if (prop.toLowerCase() === "none") continue;
      const dur = transDurs.length > 0 ? transDurs[i % transDurs.length] : 0;
      const delay = transDelays.length > 0 ? transDelays[i % transDelays.length] : 0;
      if (dur <= 0 && delay <= 0) continue;
      addExpandedTransitionProp(prop, exempt);
    }
    const liveProps = new Set();
    if (typeof el.getAnimations === "function") {
      const elAnims = el.getAnimations({ subtree: false });
      for (let i = 0; i < elAnims.length; i += 1) {
        const anim = elAnims[i];
        if (isCssAnimation(anim) && anim.effect && !anim.effect.pseudoElement) {
          if (typeof anim.effect.getKeyframes === "function") {
            for (const kf of anim.effect.getKeyframes()) {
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
        snapshotState.liveAnimatedProps.set(el, liveProps);
      }
      for (const prop of liveProps) {
        exempt.add(prop);
      }
    } else if (hasMatchingSnapshot && saved.liveAnimatedProps) {
      const savedLive = saved.liveAnimatedProps.get(el);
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

  const VISUAL_PROPS = [
    ["pos", "position", "position"],
    ["tr", "transform", "transform"],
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
  ];
  const visualParts = [];
  const readVisualProps = (el, keyframesMap) => {
    if (!el || !el.isConnected) return "disconnected";
    const view = (el.ownerDocument && el.ownerDocument.defaultView) || globalThis;
    if (!view || typeof view.getComputedStyle !== "function") return "no-view";
    const style = view.getComputedStyle(el);
    const tag = el.tagName ? el.tagName.toLowerCase() : "";
    const id = el.id ? `#${el.id}` : "";
    const exempt = animatedPropsForElement(el, style, keyframesMap);
    const parts = [`${tag}${id}`];
    for (let i = 0; i < VISUAL_PROPS.length; i += 1) {
      const [shortKey, cssProp, domProp] = VISUAL_PROPS[i];
      parts.push(`${shortKey}=${exempt.has(cssProp) ? "~" : style[domProp]}`);
    }
    if (exempt.size > 0) {
      parts.push(`an=${style.animationName}`);
      parts.push(`tp=${style.transitionProperty}`);
    }
    return parts.join("|");
  };
  const collectDocVisuals = (doc, prefix) => {
    if (!doc) return;
    const keyframesMap = buildKeyframesMap(doc);
    if (doc.documentElement) {
      visualParts.push(`${prefix}root=${readVisualProps(doc.documentElement, keyframesMap)}`);
    }
    if (doc.body) {
      visualParts.push(`${prefix}body=${readVisualProps(doc.body, keyframesMap)}`);
      const kids = [...doc.body.children];
      visualParts.push(`${prefix}children=${kids.length}`);
      for (let i = 0; i < kids.length; i += 1) {
        visualParts.push(`${prefix}c${i}=${readVisualProps(kids[i], keyframesMap)}`);
      }
    }
  };
  const collectShadowVisuals = (shadowRoot, prefix) => {
    if (!shadowRoot) return;
    const keyframesMap = buildKeyframesMap(shadowRoot);
    const kids = [...shadowRoot.children];
    visualParts.push(`${prefix}children=${kids.length}`);
    for (let i = 0; i < kids.length; i += 1) {
      visualParts.push(`${prefix}c${i}=${readVisualProps(kids[i], keyframesMap)}`);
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
