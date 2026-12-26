// Computes the clipped visible rectangle of a frame's owner `<iframe>` element
// inside its owning document's viewport, intersecting with clipping ancestors
// according to CSS containing-block rules and checking top-viewport center
// obstruction (ADR 0048; #4925). Called via `Runtime.callFunctionOn` on the
// resolved `<iframe>` element in the owning document's isolated guard world.
/* eslint-disable unicorn/consistent-function-scoping -- `Runtime.callFunctionOn` runs one standalone function */
// eslint-disable-next-line no-unused-vars -- `Runtime.callFunctionOn` calls it
function frameOwnerRect(innerRect) {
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

  const createsFixedContainingBlock = (style) =>
    (style.transform && style.transform !== "none") ||
    (style.filter && style.filter !== "none") ||
    (style.perspective && style.perspective !== "none") ||
    (style.backdropFilter && style.backdropFilter !== "none") ||
    (style.contain && /\b(paint|layout|strict|content)\b/.test(style.contain));

  const selectorOf = (element) => {
    const doc = element.ownerDocument;
    if (!doc) return null;
    const path = [];
    for (let node = element; node instanceof Element; node = node.parentElement) {
      if (node.id !== "" && doc.querySelectorAll(`#${CSS.escape(node.id)}`).length === 1) {
        path.unshift(`#${CSS.escape(node.id)}`);
        break;
      }
      const index = [...(node.parentElement?.children ?? [])]
        .filter((sibling) => sibling.localName === node.localName)
        .indexOf(node);
      path.unshift(`${node.localName}:nth-of-type(${index + 1})`);
    }
    return path.length === 0 ? null : path.join(" > ");
  };

  const clipInDocument = (element, subRect) => {
    const doc = element.ownerDocument;
    const win = doc && doc.defaultView;
    if (!win) return { ...empty(0, 0), rootEl: element };
    const vw = win.innerWidth;
    const vh = win.innerHeight;
    const box = element.getBoundingClientRect();
    const style = win.getComputedStyle(element);
    if (
      style.display === "none" ||
      style.visibility === "hidden" ||
      Number.parseFloat(style.opacity) === 0 ||
      box.width <= 0 ||
      box.height <= 0
    ) {
      return { ...empty(vw, vh), rootEl: element };
    }
    const num = (value) => Number.parseFloat(value) || 0;
    const originX = box.left + num(style.borderLeftWidth) + num(style.paddingLeft);
    const originY = box.top + num(style.borderTopWidth) + num(style.paddingTop);
    let left = originX;
    let top = originY;
    let right = box.right - num(style.borderRightWidth) - num(style.paddingRight);
    let bottom = box.bottom - num(style.borderBottomWidth) - num(style.paddingBottom);
    if (subRect) {
      left = Math.max(left, originX + subRect.left);
      top = Math.max(top, originY + subRect.top);
      right = Math.min(right, originX + subRect.right);
      bottom = Math.min(bottom, originY + subRect.bottom);
    }

    let mode =
      style.position === "fixed" ? "fixed" : style.position === "absolute" ? "absolute" : "flow";
    for (let anc = element.parentElement; anc; anc = anc.parentElement) {
      const ancStyle = win.getComputedStyle(anc);
      if (
        ancStyle.display === "none" ||
        ancStyle.visibility === "hidden" ||
        Number.parseFloat(ancStyle.opacity) === 0
      ) {
        return { ...empty(vw, vh), rootEl: element };
      }
      const fixedCB = createsFixedContainingBlock(ancStyle);
      if (mode === "fixed" && fixedCB) {
        mode = "flow";
      } else if (mode === "absolute" && (ancStyle.position !== "static" || fixedCB)) {
        mode = "flow";
      }
      if (mode === "flow" && anc !== doc.documentElement && anc !== doc.body) {
        const ox = ancStyle.overflowX;
        const oy = ancStyle.overflowY;
        const clipsX = ox === "hidden" || ox === "clip" || ox === "scroll" || ox === "auto";
        const clipsY = oy === "hidden" || oy === "clip" || oy === "scroll" || oy === "auto";
        if (clipsX || clipsY) {
          const ar = anc.getBoundingClientRect();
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
      if (ancStyle.position === "fixed") {
        mode = "fixed";
      } else if (ancStyle.position === "absolute" && mode === "flow") {
        mode = "absolute";
      }
    }

    left = Math.max(left, 0);
    top = Math.max(top, 0);
    right = Math.min(right, vw);
    bottom = Math.min(bottom, vh);
    const visible = right > left && bottom > top;
    let centerHit = false;
    if (visible && vw > 0 && vh > 0) {
      const cx = vw / 2;
      const cy = vh / 2;
      if (cx >= left && cx <= right && cy >= top && cy <= bottom) {
        const hit = doc.elementFromPoint(cx, cy);
        if (hit === null || hit === element || element.contains(hit)) {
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
      rootEl: element,
    };
  };

  if (!(this instanceof Element) || !this.isConnected) {
    return empty(0, 0);
  }
  let res = clipInDocument(this, innerRect ?? null);
  let cur = this;
  while (res.visible) {
    let parentFrame = null;
    try {
      parentFrame = cur.ownerDocument?.defaultView?.frameElement ?? null;
    } catch {
      parentFrame = null;
    }
    if (!parentFrame) break;
    cur = parentFrame;
    res = clipInDocument(cur, {
      left: res.left,
      top: res.top,
      right: res.right,
      bottom: res.bottom,
    });
  }
  return {
    visible: res.visible,
    left: res.left,
    top: res.top,
    right: res.right,
    bottom: res.bottom,
    viewport_w: res.viewport_w,
    viewport_h: res.viewport_h,
    center_hit: res.center_hit,
    selector: res.rootEl instanceof Element ? selectorOf(res.rootEl) : null,
  };
}
