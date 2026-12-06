// The matches of a locator's page function (ADR 0085), evaluated in the world
// the page function runs in: the engine sends
// `(targets)(selector, steps, one, resolveLocator)`, whose result the walker
// calls before the page function. Its CSS matches inside
// open shadow roots too, as the guard's does. It answers the array of every
// match, or for `one` the one match, as `target`; for `one`, `missing` with
// the number of matches when they are not one; and `unparsed` for a selector
// the page does not parse. Its answers have no prototype, so a page's
// `Object.prototype` cannot answer for them.
// eslint-disable-next-line no-unused-vars -- the engine's expression calls it
function targets(selector, steps, one, resolveLocator, by, testIdAttribute) {
  return () => {
    let found;
    try {
      found = resolveLocator(document, selector, steps, undefined, by, testIdAttribute);
    } catch (error) {
      return {
        __proto__: null,
        unparsed: {
          selector: error?.goodfetchSelector ?? null,
          message: String(error?.message ?? error),
        },
      };
    }
    if (!one) {
      return { __proto__: null, target: found };
    }
    return found.length === 1
      ? { __proto__: null, target: found[0] }
      : { __proto__: null, missing: found.length };
  };
}
