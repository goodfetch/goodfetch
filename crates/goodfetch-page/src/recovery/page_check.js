// What a navigation's composed detection read reads of the main frame's
// document (ADRs 0006, 0035, 0048, 0052, 0092, 0119, 0140), called in the
// guard's isolated world, which no page script reaches:
// - `markers`: which of `argument.markers` (each lowercase) the document's
//   serialization holds, read lowercased so the markup never leaves the page;
// - `found`: whether each of `argument.matches` (CSS, XPath, text) finds
//   anything, `null` for one the document refuses;
// - `password`: whether the document shows one visible password field that
//   takes no new password, the built-in detector's sign of a login form;
// - `robots`: the `content` of each robots `meta` element (`noindex`);
// - `wall`: Wall detection result when `argument.wall_rules` is provided;
// - `consent`: where the Consent prompt runner's first pass stands when
//   `argument.check_consent` is true (`"none"` otherwise);
// - `encoding`: `document.characterSet` when `argument.read_encoding` is true.
// A text matches the body's text with runs of white space read as one space.
// eslint-disable-next-line no-unused-vars -- `Runtime.callFunctionOn` calls it
function pageCheck(argument) {
  const wantedMarkers = Array.isArray(argument.markers) ? argument.markers : [];
  const markers =
    wantedMarkers.length === 0
      ? []
      : (() => {
          const root = document.documentElement;
          const markup = root === null ? "" : root.outerHTML.toLowerCase();
          return wantedMarkers.filter((marker) => markup.includes(marker));
        })();
  const matches = Array.isArray(argument.matches) ? argument.matches : [];
  const needsBody = matches.some((match) => match.kind === "text");
  const body =
    !needsBody || document.body === null ? "" : document.body.innerText.replace(/\s+/g, " ");
  const found = (match) => {
    try {
      switch (match.kind) {
        case "css":
          return document.querySelector(match.selector) !== null;
        case "xpath":
          return (
            document.evaluate(
              match.selector,
              document,
              null,
              XPathResult.FIRST_ORDERED_NODE_TYPE,
              null,
            ).singleNodeValue !== null
          );
        case "text":
          return body.includes(match.text.replace(/\s+/g, " ").trim());
        default:
          return null;
      }
    } catch {
      return null;
    }
  };
  let hasPassword = false;
  if (argument.check_password !== false) {
    const passwords = [...document.querySelectorAll("input[type=password]")];
    const password = passwords.length === 1 ? passwords[0] : null;
    const box = password === null ? null : password.getBoundingClientRect();
    hasPassword =
      password !== null &&
      box.width > 0 &&
      box.height > 0 &&
      getComputedStyle(password).visibility === "visible" &&
      password.autocomplete !== "new-password";
  }

  // Composed Wall detection (ADR 0052; ticket #757) inside recovery's one read.
  const wall = (() => {
    const wallRules = argument.wall_rules;
    if (!wallRules) return null;
    let kind = null;
    let overlaySelector = null;
    for (const [candidateKind, selectors] of [
      ["paywall", wallRules.paywall_selectors || []],
      ["ad_blocker_wall", wallRules.ad_blocker_wall_selectors || []],
    ]) {
      for (const sel of selectors) {
        try {
          const el = document.querySelector(sel);
          if (!el) continue;
          const style = getComputedStyle(el);
          if (style.display === "none" || style.visibility === "hidden" || style.opacity === "0") {
            continue;
          }
          const rect = el.getBoundingClientRect();
          if (rect.width > 0 && rect.height > 0) {
            kind = candidateKind;
            overlaySelector = sel;
            break;
          }
        } catch {
          // ignore invalid selector
        }
      }
      if (kind !== null) break;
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
            if (kind === null) {
              kind = "paywall";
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
    if (kind === null) return null;
    const mainEl = document.querySelector("main, article") || document.body;
    const mainText = mainEl ? mainEl.innerText || mainEl.textContent || "" : "";
    const trimmed = mainText.trim();
    const mainWords = trimmed.length === 0 ? 0 : trimmed.split(/\s+/).length;
    return {
      kind,
      overlay_selector: overlaySelector,
      paid_section_empty: paidSectionEmpty,
      main_words: mainWords,
    };
  })();

  const consent = argument.check_consent
    ? (globalThis[Symbol.for("goodfetch.consent")]?.detecting() ?? "none")
    : "none";
  const encoding = argument.read_encoding ? document.characterSet || null : null;
  const pool_state = (() => {
    if (!argument.observe_pool_state) return null;
    try {
      const origin = location.origin && location.origin !== "null" ? location.origin : null;
      const cookie = typeof document.cookie === "string" ? document.cookie : "";
      const items = [];
      if (origin !== null) {
        const len = localStorage.length;
        for (let i = 0; i < len; i += 1) {
          const key = localStorage.key(i);
          if (key !== null) {
            items.push([key, localStorage.getItem(key) ?? ""]);
          }
        }
      }
      if (cookie.length === 0 && items.length === 0 && !argument.has_saved_pool_state) {
        return null;
      }
      return { origin, cookie, items };
    } catch {
      return null;
    }
  })();

  return {
    markers,
    found: matches.map(found),
    password: hasPassword,
    robots: [...document.querySelectorAll("meta[name]")]
      .filter((meta) => meta.name.toLowerCase() === "robots")
      .map((meta) => meta.content),
    wall,
    consent,
    encoding,
    pool_state,
  };
}
