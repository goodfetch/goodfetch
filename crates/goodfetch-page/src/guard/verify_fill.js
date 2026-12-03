// Re-checks the focused editable field after human-like typing (ADR 0035;
// spec #599, #1022): returns `true` if its value already equals `expected`,
// else focuses and selects all contents and returns `false` so the guard
// restores the exact requested value.
// eslint-disable-next-line no-unused-vars -- `Runtime.callFunctionOn` calls it
function verifyFill(expected) {
  const key = Symbol.for("goodfetch.guard.fill");
  let element = globalThis[key];
  delete globalThis[key];
  if (!element?.isConnected) {
    const closedRoots = globalThis[Symbol.for("goodfetch.guard.closedRoots")];
    element = document.activeElement;
    while (element) {
      const sr = element.shadowRoot ?? closedRoots?.get(element);
      if (!sr || !sr.activeElement) break;
      element = sr.activeElement;
    }
  }
  if (!element?.isConnected) return true;
  if (element.isContentEditable) {
    if (element.textContent === expected) return true;
    element.focus();
    const range = document.createRange();
    range.selectNodeContents(element);
    const selection = getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
    return false;
  }
  if (!("value" in element)) return true;
  if (element.value === expected) return true;
  element.focus();
  if (typeof element.select === "function") element.select();
  return false;
}
