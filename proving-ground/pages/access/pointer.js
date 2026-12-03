// The pointer and input recorder probe page (ADR 0035; spec #599, #1018, #1022):
// records every mouse move, click, wheel event, per-field keydown and input
// count with coordinates, timing and `isTrusted`, so tests can tell human-like
// curved paths, wheel scrolls and key-by-key typing with corrected slips from
// direct synthetic input, and confirm Secret fills reach a field exactly once.
const recorded = { moves: [], clicks: [], wheels: [], keys: [], fieldKeys: {}, inputs: {} };
window.pointerRecorder = recorded;
const summary = document.querySelector("#summary");
const publish = () => {
  if (summary) summary.textContent = JSON.stringify(recorded);
};
window.addEventListener("mousemove", (event) => {
  recorded.moves.push({
    x: event.clientX,
    y: event.clientY,
    t: Math.round(event.timeStamp),
    trusted: event.isTrusted,
  });
  publish();
});
window.addEventListener(
  "wheel",
  (event) => {
    recorded.wheels.push({
      dx: event.deltaX,
      dy: event.deltaY,
      trusted: event.isTrusted,
    });
    publish();
  },
  { passive: true },
);
for (const id of ["target", "far"]) {
  document.querySelector(`#${id}`)?.addEventListener("click", (event) => {
    recorded.clicks.push({
      id,
      x: event.clientX,
      y: event.clientY,
      trusted: event.isTrusted,
    });
    publish();
  });
}
for (const id of [
  "field",
  "num",
  "email",
  "password",
  "search",
  "tel",
  "url",
  "textarea",
  "editable",
  "date",
]) {
  const element = document.querySelector(`#${id}`);
  if (!element) continue;
  recorded.fieldKeys[id] = [];
  recorded.inputs[id] = 0;
  element.addEventListener("keydown", (event) => {
    const entry = {
      key: event.key,
      trusted: event.isTrusted,
    };
    if (id === "field") recorded.keys.push(entry);
    recorded.fieldKeys[id].push(entry);
    publish();
  });
  element.addEventListener("input", () => {
    recorded.inputs[id] += 1;
    publish();
  });
}
publish();
