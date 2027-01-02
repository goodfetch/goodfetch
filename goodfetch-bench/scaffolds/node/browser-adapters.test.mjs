// Run with the selected competitors' frozen installs and CHROME_BIN available.
// The fixtures are loopback-only. The CI regression cases require a working
// Chromium sandbox. The other cases check an explicitly disabled launch.
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import { adapterTestEnv } from "../../tests/adapter-test-env.mjs";

const execFileAsync = promisify(execFile);
const competitors = fileURLToPath(new URL("../../competitors/", import.meta.url));

for (const { driver, launcher, expected } of [
  {
    driver: "playwright",
    launcher: 'require("playwright").chromium',
    expected: [{ timeout: 375 }, { timeout: 300_000 }, { timeout: 875 }, {}],
  },
  {
    driver: "puppeteer-stagehand",
    launcher: 'require("puppeteer-core").ChromeLauncher.prototype',
    expected: [
      { timeout: 375, protocolTimeout: 375 },
      { timeout: 300_000, protocolTimeout: 300_000 },
      { timeout: 875, protocolTimeout: 875 },
      {},
    ],
  },
]) {
  void test(`${driver} assigns launch timeouts per Matched job and keeps Default native`, async (t) => {
    const { cwd, env } = await adapterTestEnv(t);
    const server = http.createServer((_req, res) => res.end('{"tasks":[]}'));
    await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
    t.after(() => new Promise((resolve) => server.close(resolve)));
    const address = `127.0.0.1:${server.address().port}`;
    // Stop at the installed SDK boundary. No real launch races the subsecond limit.
    const preload = `
      import { appendFileSync } from "node:fs";
      import { createRequire } from "node:module";
      const require = createRequire(process.argv[1]);
      ${launcher}.launch = async ({ timeout, protocolTimeout }) => {
        appendFileSync("launches.jsonl", JSON.stringify({ timeout, protocolTimeout }) + "\\n");
        throw new Error("launch interrupted");
      };
    `;
    const jobs = [
      { scenario: "browser", guarantee_axis: "matched", timeout_ms: 375 },
      { scenario: "rendered", guarantee_axis: "matched", timeout_ms: 300_000 },
      { scenario: "collie", guarantee_axis: "matched", timeout_ms: 875 },
      { scenario: "browser", guarantee_axis: "default", timeout_ms: 375 },
    ].map((spec, id) => ({
      type: "run",
      id,
      spec: {
        ...spec,
        seed_url: `http://${address}/plain`,
        proving_ground_addr: address,
        extra: { action_timeout_ms: 125 },
      },
    }));
    const adapter = path.join(competitors, driver, "adapter.mjs");
    const run = execFileAsync(
      process.execPath,
      ["--import", `data:text/javascript,${encodeURIComponent(preload)}`, adapter, "--warm"],
      { cwd, env: { ...env, CHROME_BIN: process.env.CHROME_BIN }, timeout: 20000 },
    );
    run.child.stdin.end(
      [...jobs, { type: "quit" }].map((job) => JSON.stringify(job)).join("\n") + "\n",
    );
    const { stdout } = await run;
    const replies = stdout.trim().split("\n");
    assert.deepEqual(
      replies.map((line) => JSON.parse(line).type),
      ["ready", "error", "error", "error", "error"],
    );
    const launches = fs.readFileSync(path.join(cwd, "launches.jsonl"), "utf8");
    const attempts = launches.trim().split("\n");
    assert.deepEqual(
      attempts.map((line) => JSON.parse(line)),
      expected,
    );
  });
}

function servePage(req, res) {
  if (req.url === "/delay.js") {
    setTimeout(() => {
      res.writeHead(200, { "content-type": "application/javascript" });
      res.end("");
    }, 40);
    return;
  }
  if (req.url === "/rendered" || req.url === "/leaf") {
    res.writeHead(200, { "content-type": "text/html" });
    res.end(`<!doctype html><ul class="pages"></ul>
      <script>
        const list = document.querySelector("ul");
        list.dataset.renderedMarker = "leaf";
        const previous = localStorage.getItem("benchmark");
        if (location.pathname === "/rendered") {
          list.dataset.renderedContext = previous || "fresh";
          localStorage.setItem("benchmark", "shared");
          list.innerHTML = '<a href="/leaf">leaf</a>';
        } else {
          list.dataset.renderedContext = previous || "isolated";
        }
      </script>`);
    return;
  }
  res.writeHead(req.url === "/plain" ? 200 : 404, { "content-type": "text/html; charset=utf-8" });
  res.end(`<!doctype html><main id="content">Café <span hidden>hidden</span></main>
    <script src="/delay.js"></script>
    <script>
      const main = document.querySelector("main");
      main.append(window.innerWidth + "x" + window.innerHeight);
      window.addEventListener("load", () => {
        main.insertAdjacentHTML("beforeend", '<p id="load-proof">page-load-ready-plain</p>');
      });
    </script>`);
}

function uvExecutable() {
  const name = process.platform === "win32" ? "uv.exe" : "uv";
  const executable = (process.env.PATH ?? "")
    .split(path.delimiter)
    .filter((entry) => path.isAbsolute(entry))
    .map((entry) => path.join(entry, name))
    .find((file) => fs.existsSync(file));
  assert.ok(executable, "The browser adapter requires uv on PATH");
  return executable;
}

// Camoufox would download a browser in an empty home. Expose only its
// installed builds and let the pinned library select one offline.
async function prepareCamoufox(uv, runtime, launch) {
  const source =
    process.platform === "win32"
      ? path.join(os.homedir(), "AppData", "Local", "camoufox", "camoufox", "Cache")
      : path.join(
          process.env.XDG_CACHE_HOME ||
            path.join(os.homedir(), process.platform === "darwin" ? "Library/Caches" : ".cache"),
          "camoufox",
        );
  const prepare = `
import sys
from pathlib import Path
from camoufox.multiversion import BROWSERS_DIR, COMPAT_FLAG
from camoufox.pkgman import INSTALL_DIR, camoufox_path

if not INSTALL_DIR.resolve().is_relative_to(Path.cwd()):
    raise RuntimeError("Camoufox cache is outside the test directory")
INSTALL_DIR.mkdir(parents=True, exist_ok=True)
COMPAT_FLAG.touch()
BROWSERS_DIR.symlink_to(Path(sys.argv[1]) / BROWSERS_DIR.name, target_is_directory=True)
camoufox_path(download_if_missing=False)
`;
  await execFileAsync(uv, [...runtime, "-c", prepare, source], launch);
}

async function runWarm(driver, args, origin, { cwd, env }, python, strict) {
  const project = path.join(competitors, driver);
  const command = python ? uvExecutable() : process.execPath;
  const runtime = python ? ["run", "--project", project, "--offline", "--no-sync", "python"] : [];
  const chromeBin = process.env.CHROME_BIN;
  const launch = {
    cwd,
    env: {
      ...env,
      PATH: path.dirname(command),
      ...(driver !== "camoufox" && chromeBin ? { CHROME_BIN: path.resolve(chromeBin) } : {}),
      ...(python ? { ANONYMIZED_TELEMETRY: "false", PYTHONDONTWRITEBYTECODE: "1" } : {}),
      ...(strict ? { CI: "true" } : {}),
    },
    timeout: 60000,
  };
  if (driver === "camoufox") await prepareCamoufox(command, runtime, launch);
  const adapter = path.join(project, python ? "adapter.py" : "adapter.mjs");
  const commands = [];
  for (const route of ["plain", "rendered", "missing"]) {
    const spec = {
      scenario: route === "rendered" ? "rendered" : "browser",
      seed_url: `${origin}/${route}`,
      proving_ground_addr: new URL(origin).host,
      expected_pages: route === "rendered" ? 2 : 1,
      concurrency: 1,
      timeout_ms: 10000,
      extra: { require_sandbox: strict, viewport: { width: 817, height: 578 } },
    };
    commands.push({ type: "run", id: route, spec });
  }
  commands.push({ type: "quit" });
  const run = execFileAsync(command, [...runtime, adapter, ...args, "--warm"], launch);
  run.child.stdin.end(commands.map((msg) => JSON.stringify(msg)).join("\n") + "\n");
  const { stdout } = await run;
  assert.equal(run.child.exitCode, 0);
  return stdout
    .trim()
    .split("\n")
    .map((line) => JSON.parse(line));
}

for (const {
  label,
  driver = label,
  args = [],
  external = false,
  freshEngine = external,
  python = false,
  strict = false,
} of [
  { label: "playwright" },
  { label: "puppeteer", driver: "puppeteer-stagehand", args: ["--arm", "puppeteer"] },
  {
    label: "stagehand",
    driver: "puppeteer-stagehand",
    args: ["--arm", "stagehand"],
    freshEngine: true,
  },
  { label: "playwright-cli", driver: "playwright-mcp", args: ["--mode", "cli"], external: true },
  { label: "playwright-mcp", args: ["--mode", "mcp"], external: true },
  { label: "chrome-devtools-mcp", external: true },
  { label: "agent-browser", external: true },
  { label: "agent-browser under CI", driver: "agent-browser", external: true, strict: true },
  {
    label: "stagehand under CI",
    driver: "puppeteer-stagehand",
    args: ["--arm", "stagehand"],
    freshEngine: true,
    strict: true,
  },
  { label: "patchright", python: true, external: true },
  { label: "browser-use", python: true, external: true },
  { label: "camoufox", python: true, external: true },
]) {
  void test(`${label} warm trials read the loaded document and replace the browser`, async (t) => {
    const launch = await adapterTestEnv(t);
    const server = http.createServer(servePage);
    await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
    const origin = `http://127.0.0.1:${server.address().port}`;
    const [ready, browser, rendered, missing] = await runWarm(
      driver,
      args,
      origin,
      launch,
      python,
      strict,
    ).finally(() => new Promise((resolve) => server.close(resolve)));
    assert.equal(ready.type, "ready");
    for (const reply of [browser, rendered]) {
      assert.equal(reply.type, "done", reply.message);
      assert.equal(reply.result.ok, true, reply.result.error);
      assert.equal(reply.result.browser_launched, true);
      const [item] = reply.result.items;
      assert.equal(item.status, 200);
      assert.equal(item.url, `${origin}/${reply.id}`);
      assert.deepEqual(item.rendered_page.viewport, { width: 817, height: 578 });
      const lifetime = reply.result.rendered_lifetime;
      assert.equal(lifetime.browser_lifetime, "fresh_per_job");
      assert.equal(lifetime.driver_process.pid, ready.pid);
      assert.ok(lifetime.engine_instance_id?.trim());
      if (!external) assert.deepEqual(lifetime.engine_process, lifetime.driver_process);
      if (process.platform === "linux") {
        const sandbox = strict ? "full" : label === "camoufox" ? "unknown" : "disabled";
        assert.equal(lifetime.sandbox.state, sandbox);
        assert.equal(item.rendered_page.sandbox.state, sandbox);
        assert.ok(lifetime.browser_processes[0].start_time_ticks > 0);
      }
    }
    const [item] = browser.result.items;
    assert.equal(item.main_text, "Café 817x578\n\npage-load-ready-plain");
    assert.equal(item.script_marker, "page-load-ready-plain");
    assert.equal(item.format, "text");
    assert.equal(rendered.result.items[0].script_marker, "leaf");
    assert.deepEqual(
      rendered.result.items.map((page) => page.rendered_page.public_context_marker),
      ["fresh", "shared"],
    );
    const first = browser.result.rendered_lifetime;
    const second = rendered.result.rendered_lifetime;
    assert.equal(first.engine_instance_id !== second.engine_instance_id, freshEngine);
    assert.deepEqual(first.browser_instance_ids, []);
    if (process.platform === "linux") {
      assert.notDeepEqual(first.browser_processes, second.browser_processes);
      assert.equal(first.engine_process.pid !== second.engine_process.pid, external);
    }
    assert.equal(missing.type, "error");
    assert.match(missing.message, /404/);
  });
}
