import { hash } from "node:crypto";

import { ProcessRecord } from "../../test-support/typescript/src/process-record.ts";
import { startTestEnv } from "../../test-support/typescript/src/test-env.ts";

// Bind the shared Rust test environment to node:test's per-test teardown.
export async function adapterTestEnv(t) {
  const processes = new ProcessRecord();
  let started;
  t.after(async () => {
    try {
      await started?.close();
    } finally {
      await processes.close();
    }
  });
  const { GOODFETCH_TEST_SEED, SystemRoot, ComSpec, WINDIR, TEMP, TMP } = process.env;
  started = await startTestEnv({
    processes,
    // Chromium and agent-browser append Unix socket paths to the test
    // folder. Keep its prefix short and seed it from the full test name.
    testName: hash("sha256", t.fullName).slice(0, 10),
    toolManifest: process.env.GOODFETCH_TEST_TOOLS,
    env: { GOODFETCH_TEST_SEED, SystemRoot, ComSpec, WINDIR, TEMP, TMP },
  });
  const { folder, env } = started.description;
  return {
    cwd: folder,
    env: { ...env, TEMP: folder, TMP: folder, TMPDIR: folder },
    description: started.description,
  };
}
