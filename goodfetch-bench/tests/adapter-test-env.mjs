import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { hash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { promisify } from "node:util";

import { ProcessRecord } from "../../test-support/typescript/src/process-record.ts";
import { startTestEnv } from "../../test-support/typescript/src/test-env.ts";

const execFileAsync = promisify(execFile);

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

export function observeAdapter(args, options) {
  const preload = new URL("./browser-launches.mjs", import.meta.url).href;
  const run = execFileAsync(process.execPath, ["--import", preload, ...args], options);
  const file = join(options.cwd, `launches-${run.child.pid}.json`);
  return { run, launches: () => JSON.parse(readFileSync(file, "utf8")) };
}

export async function assertWarmVersionGuard(t, args, chromeBin) {
  const { cwd, env } = await adapterTestEnv(t);
  const options = { cwd, env, timeout: 5000, killSignal: "SIGKILL" };
  // Windows Chrome exposes the pinned version through PE metadata only.
  const version =
    process.platform === "win32"
      ? "159.0.8154.6"
      : (await execFileAsync(chromeBin, ["--version"], options)).stdout.trim();
  assert.match(version, /\d+\.\d+\.\d+\.\d+/);
  const start = (expected) =>
    observeAdapter([...args, "--warm"], {
      ...options,
      env: { ...env, CHROME_BIN: chromeBin, GOODFETCH_EXPECTED_CHROME_VERSION: expected },
    });

  const control = start(version);
  control.run.child.stdin.end('{"type":"quit"}\n');
  const { stdout } = await control.run;
  assert.deepEqual(JSON.parse(stdout), { type: "ready", protocol: 1, pid: control.run.child.pid });
  assert.deepEqual(control.launches(), []);

  const mismatch = start("Google Chrome for Testing 999.0.0.0");
  await assert.rejects(mismatch.run, { killed: false, code: 1, signal: null, stdout: "" });
  assert.deepEqual(mismatch.launches(), []);
}
