// oxlint-disable-next-line no-underscore-dangle -- Proving ground CDP probe checks this exact property
globalThis.__goodfetch_guard__ = true;
(() => {
  const key = Symbol.for("goodfetch.guard.hook");
  if (globalThis[key]) return;
  const types = [
    "pointerdown",
    "pointerup",
    "pointermove",
    "pointerenter",
    "mousedown",
    "mouseup",
    "mousemove",
    "mouseenter",
    "click",
    "auxclick",
    "dblclick",
    "contextmenu",
    "touchstart",
    "touchend",
    "keydown",
    "keyup",
    "beforeinput",
    "input",
    "compositionstart",
    "compositionupdate",
    "compositionend",
    "blur",
  ];
  const early =
    document.readyState === "loading" && !document.documentElement && document.scripts.length === 0;
  const hook = { early, types, active: null };
  const dispatch = (event) => {
    const active = hook.active;
    if (active) active(event);
  };
  for (const type of types) window.addEventListener(type, dispatch, true);
  globalThis[key] = hook;
})();
