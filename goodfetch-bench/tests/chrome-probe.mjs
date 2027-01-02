// The executable inherits this process's environment. Keep each case in
// its own TestEnv child and all lookups for one case in the same process.
import assert from "node:assert/strict";

import { resolveCanonicalChrome } from "../scaffolds/node/runtime.mjs";

const [executablePath, rejectedPin] = process.argv.slice(2);
const env = { CHROME_BIN: executablePath };
const byVersion = (pin) =>
  resolveCanonicalChrome({}, { env: { ...env, GOODFETCH_EXPECTED_CHROME_VERSION: pin } });

const full = byVersion("Google Chrome for Testing 159.0.8154.6");
assert.equal(full.executablePath, executablePath);
assert.equal(full.numericVersion, "159.0.8154.6");
if (rejectedPin) {
  assert.throws(() => byVersion(rejectedPin), {
    constructor: Error,
    code: "ERR_CHROME_VERSION_MISMATCH",
  });
} else {
  const numeric = resolveCanonicalChrome(
    { extra: { expected_chrome_version: "159.0.8154.6" } },
    { env },
  );
  const fallback = resolveCanonicalChrome(
    {},
    { env: {}, fallbackExecutable: () => executablePath },
  );
  assert.equal(fallback.executablePath, executablePath);
  if (process.platform === "win32") {
    assert.equal(numeric.versionString, "159.0.8154.6");
  } else {
    assert.equal(numeric.versionString, "Google Chrome for Testing 159.0.8154.6");
  }
}
