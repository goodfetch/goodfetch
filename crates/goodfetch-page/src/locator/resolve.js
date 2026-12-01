// Canonical composed locator resolver (ADR 0085), shared by the guard's
// check, live hiding, discovery clicks, link reads, and locator page
// functions. Resolves a root CSS selector (piercing open shadow roots in
// document order) and an ordered chain of steps (`filter`, `and`, `or`,
// `first`, `last`, `nth`, nested `locator`) in one synchronous DOM pass.
// oxlint-disable-next-line no-unused-vars -- composed into engine page scripts by Rust
function resolveLocator(scope, selector, steps, shown) {
  const closedRoots = globalThis[Symbol.for("goodfetch.guard.closedRoots")];
  const shadowOf = (node) => node.shadowRoot ?? closedRoots?.get(node) ?? null;

  // oxlint-disable-next-line unicorn/consistent-function-scoping -- composed as one function expression by Rust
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

  // oxlint-disable-next-line unicorn/consistent-function-scoping -- composed as one function expression by Rust
  const normalizeText = (text) =>
    text
      .replace(/\u200b/g, "")
      .replace(/\s+/g, " ")
      .trim();

  const collectText = (node, parts) => {
    if (node.nodeType === Node.TEXT_NODE) {
      parts.push(node.nodeValue ?? "");
      return;
    }
    if (!(node instanceof Element || node instanceof ShadowRoot)) return;
    if (node instanceof Element) {
      const tag = node.localName;
      if (tag === "script" || tag === "style" || tag === "noscript") return;
      if (
        tag === "input" &&
        (node.type === "button" || node.type === "submit" || node.type === "reset")
      ) {
        parts.push(node.value ?? "");
        return;
      }
      if (tag === "slot" && node.getRootNode() instanceof ShadowRoot) {
        for (const assigned of node.assignedNodes({ flatten: true })) {
          collectText(assigned, parts);
        }
        return;
      }
      const sr = shadowOf(node);
      if (sr) {
        collectText(sr, parts);
        return;
      }
    }
    for (let child = node.firstChild; child; child = child.nextSibling) {
      collectText(child, parts);
    }
  };

  const textOf = (element) => {
    const parts = [];
    collectText(element, parts);
    return normalizeText(parts.join(""));
  };

  const compileMatcher = (spec) => {
    if (typeof spec === "string") {
      const needle = normalizeText(spec).toLowerCase();
      return (text) => text.toLowerCase().includes(needle);
    }
    const regex = new RegExp(spec.pattern, spec.flags ?? "");
    return (text) => regex.test(text);
  };

  const isVisible =
    shown ??
    ((element) => {
      const box = element.getBoundingClientRect();
      return box.width > 0 && box.height > 0 && getComputedStyle(element).visibility === "visible";
    });

  // Pre-validate every CSS selector and regex across the composed chain so
  // malformed nested filters fail immediately even when `current` is empty
  // or an earlier predicate short-circuits.
  const prevalidate = (css, stepList) => {
    const probe = document.createElement("div");
    const checkCss = (candidate) => {
      try {
        probe.querySelectorAll(candidate);
      } catch (error) {
        const thrown = new Error(String(error?.message ?? error));
        thrown.goodfetchSelector = candidate;
        throw thrown;
      }
    };
    const walk = (candidate, list) => {
      checkCss(candidate);
      if (!Array.isArray(list)) return;
      for (const step of list) {
        switch (step.kind) {
          case "filter": {
            if (step.has_text !== undefined) compileMatcher(step.has_text);
            if (step.has_not_text !== undefined) compileMatcher(step.has_not_text);
            if (step.has !== undefined) walk(step.has.selector, step.has.steps);
            if (step.has_not !== undefined) walk(step.has_not.selector, step.has_not.steps);
            break;
          }
          case "and":
          case "or":
          case "locator": {
            walk(step.locator.selector, step.locator.steps);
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
    walk(css, stepList);
  };

  const evalQuery = (root, css, stepList) => {
    let current = queryCss(root, css);
    if (!Array.isArray(stepList) || stepList.length === 0) return current;
    for (const step of stepList) {
      switch (step.kind) {
        case "filter": {
          const hasText = step.has_text !== undefined ? compileMatcher(step.has_text) : null;
          const hasNotText =
            step.has_not_text !== undefined ? compileMatcher(step.has_not_text) : null;
          const has = step.has;
          const hasNot = step.has_not;
          const visible = step.visible;
          current = current.filter((element) => {
            if (visible !== undefined && isVisible(element) !== visible) return false;
            if (hasText !== null || hasNotText !== null) {
              const text = textOf(element);
              if (hasText !== null && !hasText(text)) return false;
              if (hasNotText !== null && hasNotText(text)) return false;
            }
            if (has !== undefined && evalQuery(element, has.selector, has.steps).length === 0) {
              return false;
            }
            if (
              hasNot !== undefined &&
              evalQuery(element, hasNot.selector, hasNot.steps).length > 0
            ) {
              return false;
            }
            return true;
          });
          break;
        }
        case "and": {
          const other = new Set(evalQuery(root, step.locator.selector, step.locator.steps));
          current = current.filter((element) => other.has(element));
          break;
        }
        case "or": {
          const other = evalQuery(root, step.locator.selector, step.locator.steps);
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
          current = current.length > 0 ? [current[current.length - 1]] : [];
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
            for (const match of evalQuery(element, step.locator.selector, step.locator.steps)) {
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
    prevalidate(selector, steps);
  }
  return evalQuery(scope, selector, steps);
}
