// Run with the selected competitors' frozen installs and CHROME_BIN available.
// The fixtures are loopback-only. The CI regression cases require a working
// Chromium sandbox. The other cases check an explicitly disabled launch.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const competitors = fileURLToPath(new URL("../../competitors/", import.meta.url));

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

async function runWarm(driver, args, origin, cwd, python, strict) {
  const project = path.join(competitors, driver);
  const command = python ? "uv" : process.execPath;
  const argv = python
    ? [
        "run",
        "--project",
        project,
        "--offline",
        "--no-sync",
        "python",
        path.join(project, "adapter.py"),
      ]
    : [path.join(project, "adapter.mjs"), ...args];
  const child = spawn(command, [...argv, "--warm"], {
    cwd,
    env: { ...process.env, ANONYMIZED_TELEMETRY: "false", ...(strict ? { CI: "true" } : {}) },
    timeout: 60000,
  });
  let stdout = "";
  let stderr = "";
  child.stdout.on("data", (chunk) => {
    stdout += chunk;
  });
  child.stderr.on("data", (chunk) => {
    stderr += chunk;
  });
  const done = new Promise((resolve, reject) => {
    child.once("error", reject);
    child.once("close", resolve);
  });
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
    child.stdin.write(JSON.stringify({ type: "run", id: route, spec }) + "\n");
  }
  child.stdin.end(JSON.stringify({ type: "quit" }) + "\n");
  assert.equal(await done, 0, stderr);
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
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "gf-browser-"));
    t.after(() => fs.rmSync(tmp, { recursive: true, force: true }));
    const server = http.createServer(servePage);
    await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
    t.after(() => new Promise((resolve) => server.close(resolve)));
    const origin = `http://127.0.0.1:${server.address().port}`;
    const [ready, browser, rendered, missing] = await runWarm(
      driver,
      args,
      origin,
      tmp,
      python,
      strict,
    );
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
