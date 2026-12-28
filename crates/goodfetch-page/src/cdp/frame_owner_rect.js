// Computes the clipped visible rectangle of a frame's owner `<iframe>` element
// inside its owning document's viewport, intersecting with clipping ancestors
// (across shadow roots) according to CSS containing-block rules and checking
// top-viewport center obstruction on the outermost hop (ADR 0048; #4925).
// Called via `Runtime.callFunctionOn` on the resolved `<iframe>` element in the
// owning document's isolated guard world.
// oxlint-disable-next-line no-unused-vars -- `Runtime.callFunctionOn` calls it
function frameOwnerRect(innerRect, checkTop) {
  const isTop = checkTop !== false;
  const empty = (vw, vh) => ({
    visible: false,
    left: 0,
    top: 0,
    right: 0,
    bottom: 0,
    viewport_w: vw,
    viewport_h: vh,
    center_hit: false,
    selector: null,
  });

  const isElement = (node) => Boolean(node && node.nodeType === 1);

  const shadowHostOf = (root) => {
    if (!root || root.nodeType === 9) return null;
    return isElement(root.host) ? root.host : null;
  };

  const composedParent = (node) => {
    if (isElement(node.assignedSlot)) return node.assignedSlot;
    if (isElement(node.parentElement)) return node.parentElement;
    const parentHost = shadowHostOf(node.parentNode);
    if (parentHost) return parentHost;
    const root = typeof node.getRootNode === "function" ? node.getRootNode() : null;
    if (root && root !== node) return shadowHostOf(root);
    return null;
  };

  const lightOf = (element) => {
    let node = element;
    for (let depth = 0; depth < 64 && isElement(node); depth += 1) {
      const root = typeof node.getRootNode === "function" ? node.getRootNode() : null;
      const host = root && root !== node ? shadowHostOf(root) : null;
      if (!host) break;
      node = host;
    }
    return node;
  };

  const isShadowHostOf = (candidate, target) => {
    let cur = target;
    for (let depth = 0; depth < 64 && isElement(cur); depth += 1) {
      const root = typeof cur.getRootNode === "function" ? cur.getRootNode() : null;
      const host = root && root !== cur ? shadowHostOf(root) : null;
      if (!host) return false;
      if (host === candidate) return true;
      cur = host;
    }
    return false;
  };

  const createsFixedContainingBlock = (style) =>
    (style.transform && style.transform !== "none") ||
    (style.filter && style.filter !== "none") ||
    (style.perspective && style.perspective !== "none") ||
    (style.backdropFilter && style.backdropFilter !== "none") ||
    (style.contain && /\b(paint|layout|strict|content)\b/.test(style.contain));

  const selectorOf = (element) => {
    const target = lightOf(element);
    if (!isElement(target)) return null;
    const doc = target.ownerDocument;
    if (!doc) return null;
    const path = [];
    for (let node = target; isElement(node); node = node.parentElement) {
      if (
        typeof node.id === "string" &&
        node.id !== "" &&
        doc.querySelectorAll(`#${CSS.escape(node.id)}`).length === 1
      ) {
        path.unshift(`#${CSS.escape(node.id)}`);
        break;
      }
      if (!isElement(node.parentElement)) {
        path.unshift(node.localName);
        break;
      }
      const index = [...node.parentElement.children]
        .filter((sibling) => sibling.localName === node.localName)
        .indexOf(node);
      if (index < 0) {
        path.unshift(node.localName);
        break;
      }
      path.unshift(`${node.localName}:nth-of-type(${index + 1})`);
    }
    return path.length === 0 ? null : path.join(" > ");
  };

  if (!isElement(this) || !this.isConnected) {
    return empty(0, 0);
  }
  const element = this;
  const doc = element.ownerDocument;
  const win = doc && doc.defaultView;
  if (!win) return empty(0, 0);
  const vw = win.innerWidth;
  const vh = win.innerHeight;
  const box = element.getBoundingClientRect();
  const style = win.getComputedStyle(element);
  if (
    style.display === "none" ||
    style.visibility === "hidden" ||
    style.visibility === "collapse" ||
    Number.parseFloat(style.opacity) === 0 ||
    box.width <= 0 ||
    box.height <= 0
  ) {
    return empty(vw, vh);
  }
  const num = (value) => Number.parseFloat(value) || 0;
  const originX = box.left + num(style.borderLeftWidth) + num(style.paddingLeft);
  const originY = box.top + num(style.borderTopWidth) + num(style.paddingTop);
  let left = originX;
  let top = originY;
  let right = box.right - num(style.borderRightWidth) - num(style.paddingRight);
  let bottom = box.bottom - num(style.borderBottomWidth) - num(style.paddingBottom);
  const subRect = innerRect ?? null;
  if (subRect) {
    left = Math.max(left, originX + subRect.left);
    top = Math.max(top, originY + subRect.top);
    right = Math.min(right, originX + subRect.right);
    bottom = Math.min(bottom, originY + subRect.bottom);
  }

  let mode =
    style.position === "fixed" ? "fixed" : style.position === "absolute" ? "absolute" : "flow";
  for (let ancestor = composedParent(element); ancestor; ancestor = composedParent(ancestor)) {
    const ancestorStyle = win.getComputedStyle(ancestor);
    if (ancestorStyle.display === "none" || Number.parseFloat(ancestorStyle.opacity) === 0) {
      return empty(vw, vh);
    }
    const fixedCB = createsFixedContainingBlock(ancestorStyle);
    if (mode === "fixed" && fixedCB) {
      mode = "flow";
    } else if (mode === "absolute" && (ancestorStyle.position !== "static" || fixedCB)) {
      mode = "flow";
    }
    if (mode === "flow" && ancestor !== doc.documentElement && ancestor !== doc.body) {
      const ox = ancestorStyle.overflowX;
      const oy = ancestorStyle.overflowY;
      const clipsX = ox === "hidden" || ox === "clip" || ox === "scroll" || ox === "auto";
      const clipsY = oy === "hidden" || oy === "clip" || oy === "scroll" || oy === "auto";
      if (clipsX || clipsY) {
        const ar = ancestor.getBoundingClientRect();
        if (clipsX) {
          left = Math.max(left, ar.left);
          right = Math.min(right, ar.right);
        }
        if (clipsY) {
          top = Math.max(top, ar.top);
          bottom = Math.min(bottom, ar.bottom);
        }
      }
    }
    if (ancestorStyle.position === "fixed") {
      mode = "fixed";
    } else if (ancestorStyle.position === "absolute" && mode === "flow") {
      mode = "absolute";
    }
  }

  left = Math.max(left, 0);
  top = Math.max(top, 0);
  right = Math.min(right, vw);
  bottom = Math.min(bottom, vh);
  const visible = right > left && bottom > top;
  let centerHit = false;
  if (isTop && visible && vw > 0 && vh > 0) {
    const cx = vw / 2;
    const cy = vh / 2;
    if (cx >= left && cx <= right && cy >= top && cy <= bottom) {
      let hit = doc.elementFromPoint(cx, cy);
      let unpiercedHost = false;
      for (let depth = 0; depth < 32 && isElement(hit); depth += 1) {
        if (hit === element || (typeof element.contains === "function" && element.contains(hit))) {
          break;
        }
        const sr = hit.shadowRoot;
        if (sr && typeof sr.elementFromPoint === "function") {
          const innerHit = sr.elementFromPoint(cx, cy);
          if (!innerHit || innerHit === hit) break;
          hit = innerHit;
        } else {
          if (isShadowHostOf(hit, element)) {
            unpiercedHost = true;
          }
          break;
        }
      }
      if (
        hit === null ||
        hit === element ||
        (typeof element.contains === "function" && element.contains(hit)) ||
        unpiercedHost
      ) {
        centerHit = true;
      } else {
        const hitStyle = win.getComputedStyle(hit);
        const hitBox = hit.getBoundingClientRect();
        const hitArea =
          Math.max(0, Math.min(hitBox.right, vw) - Math.max(hitBox.left, 0)) *
          Math.max(0, Math.min(hitBox.bottom, vh) - Math.max(hitBox.top, 0));
        if (hitStyle.position === "fixed" && hitArea >= 0.9 * vw * vh) {
          centerHit = true;
        }
      }
    }
  }
  return {
    visible,
    left,
    top,
    right,
    bottom,
    viewport_w: vw,
    viewport_h: vh,
    center_hit: centerHit,
    selector: isTop && visible ? selectorOf(element) : null,
  };
}
