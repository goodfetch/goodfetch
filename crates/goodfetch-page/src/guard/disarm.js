// The guard's disarm (ADR 0019, #4783), called in the guard's isolated world
// once a gesture's input was sent: removes the interception listener and
// distinguishes landed, proved-suppressed (retryable), uncertain (non-retryable),
// and missing witness (resolved against navigation/crash signals by the driver).
// eslint-disable-next-line no-unused-vars -- `Runtime.callFunctionOn` calls it
function disarm() {
  const arm = globalThis[Symbol.for("goodfetch.guard.arm")];
  if (arm === undefined) return { state: "missing" };
  arm.disarm();
  const { state } = arm;
  if (state.uncertain !== null) return { state: "uncertain", observed: state.uncertain };
  if (state.intercepted !== null) {
    if (state.early && !state.reached && !state.passed && state.suppressed > 0) {
      return { state: "suppressed", observed: state.intercepted };
    }
    return { state: "uncertain", observed: state.intercepted };
  }
  if (state.reached) {
    return typeof _sd === "function" && _sd()
      ? { state: "landed", state_changed: true }
      : { state: "landed" };
  }
  return { state: "uncertain", observed: "the gesture reached no element" };
}
