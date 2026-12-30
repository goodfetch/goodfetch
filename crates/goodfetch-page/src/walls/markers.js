// What block detection reads of the main frame's document (ADR 0035),
// called in the guard's isolated world, which no page script reaches: which
// of `markers`, each lowercase, the document's serialization holds, read
// lowercased, so the markup itself never leaves the page, together with the
// document URL and completeness signal so Wall refetch classification never
// trusts a non-HTTP replacement (`about:blank`/`blob:`/`data:`) or a
// head-truncated DOM (`window.stop()`; ADR 0052; #1071).
// eslint-disable-next-line no-unused-vars -- `Runtime.callFunctionOn` calls it
function blockMarkers(argument) {
  const root = document.documentElement;
  const markup = root === null ? "" : root.outerHTML.toLowerCase();
  return {
    markers: argument.markers.filter((marker) => markup.includes(marker)),
    url: document.URL,
    incomplete: document.body === null || document.readyState !== "complete",
  };
}
