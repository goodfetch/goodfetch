// Covers: story:12-60 (ADRs 0031, 0068, 0073, 0097, 0149).
// Serves `<goodfetch-live-view>` on a second loopback origin against the real
// `goodfetch-collie` Daemon with a real `session.grant_live_view` grant,
// verifies live frame rendering and connection/control/Session events, and
// runs `keyboardWalk` and axe WCAG 2.2 AA checks (story 130's embedded part).
import { execFileSync } from "node:child_process";
import { appendFileSync, existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { createServer, type Server } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { Collie } from "@goodfetch/collie";
import {
  ProcessRecord,
  expect,
  expectAccessible,
  keyboardWalk,
  productEnv,
  startTestEnv,
  test,
} from "@goodfetch/test-support/playwright";

const REPO_ROOT = fileURLToPath(new URL("../../../..", import.meta.url));
const PACKAGE_DIR = fileURLToPath(new URL("..", import.meta.url));

function compileLiveViewModule(outDir: string): void {
  execFileSync(
    "pnpm",
    [
      "exec",
      "tsc",
      "-p",
      join(PACKAGE_DIR, "tsconfig.json"),
      "--noEmit",
      "false",
      "--emitDeclarationOnly",
      "false",
      "--rewriteRelativeImportExtensions",
      "true",
      "--rootDir",
      join(PACKAGE_DIR, "src"),
      "--outDir",
      outDir,
    ],
    { cwd: REPO_ROOT, stdio: "pipe" },
  );
}

interface SampleOrigin {
  readonly origin: string;
  readonly close: () => Promise<void>;
}

async function startSampleOrigin(distDir: string): Promise<SampleOrigin> {
  const sampleHtml = readFileSync(join(PACKAGE_DIR, "sample/index.html"), "utf8").replace(
    'import "@goodfetch/collie-live-view";',
    'import "/dist/index.js";',
  );
  const embeddedHarnessScript = [
    'import "/dist/index.js";',
    'const viewer = document.getElementById("viewer");',
    "globalThis.liveViewEvents = { connection: [], control: [], session: [] };",
    'viewer.addEventListener("goodfetch-connection", (e) => globalThis.liveViewEvents.connection.push(e.detail));',
    'viewer.addEventListener("goodfetch-control", (e) => globalThis.liveViewEvents.control.push(e.detail));',
    'viewer.addEventListener("goodfetch-session", (e) => globalThis.liveViewEvents.session.push(e.detail));',
    'document.getElementById("connect-form").addEventListener("submit", (event) => {',
    "  event.preventDefault();",
    '  viewer.url = document.getElementById("url").value;',
    '  viewer.session = document.getElementById("session").value;',
    '  viewer.token = document.getElementById("token").value;',
    "});",
    "",
  ].join("\n");

  const pageHtml = sampleHtml.replace(
    /<script type="module">[\s\S]*?<\/script>/,
    '<script type="module" src="/app.js"></script>',
  );

  const server: Server = createServer((req, res) => {
    const urlPath = req.url ?? "/";
    if (urlPath === "/" || urlPath === "/index.html") {
      res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      res.end(pageHtml);
      return;
    }
    if (urlPath === "/app.js") {
      res.writeHead(200, { "content-type": "text/javascript; charset=utf-8" });
      res.end(embeddedHarnessScript);
      return;
    }
    if (urlPath.startsWith("/dist/") && urlPath.endsWith(".js") && !urlPath.includes("..")) {
      const file = join(distDir, urlPath.slice("/dist/".length));
      try {
        const body = readFileSync(file, "utf8");
        res.writeHead(200, { "content-type": "text/javascript; charset=utf-8" });
        res.end(body);
        return;
      } catch {
        res.writeHead(404);
        res.end("Not found");
        return;
      }
    }
    res.writeHead(404);
    res.end("Not found");
  });

  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  if (address === null || typeof address === "string") {
    throw new Error("Expected TCP address for sample HTTP server");
  }
  return {
    origin: `http://127.0.0.1:${address.port}`,
    close: () => new Promise<void>((resolve) => server.close(() => resolve())),
  };
}

function configureEphemeralDaemonAddress(envMap: Readonly<Record<string, string>>): void {
  const home = envMap["GOODFETCH_HOME"];
  if (home === undefined) {
    return;
  }
  const configPath = join(home, "0.0", "configuration.toml");
  const entry = '\n[settings.daemon]\naddress = "127.0.0.1:0"\n';
  if (existsSync(configPath)) {
    appendFileSync(configPath, entry);
  }
}

test(
  "embedded <goodfetch-live-view> renders real Collie frames on a second loopback origin and passes keyboard walk and axe",
  { annotation: { type: "covers", description: "story:12-60" } },
  async ({ page }, testInfo) => {
    const distDir = mkdtempSync(join(tmpdir(), "goodfetch-live-view-dist-"));
    compileLiveViewModule(distDir);
    const sample = await startSampleOrigin(distDir);
    const processes = new ProcessRecord();
    const env = await startTestEnv({
      processes,
      testName: testInfo.title,
      toolManifest: process.env["GOODFETCH_TEST_TOOLS"],
      browser: true,
    });
    const collieEnv = productEnv(env.description, "collie");
    const collieBin = collieEnv["GOODFETCH_COLLIE_ENGINE_PATH"];
    if (collieBin === undefined) {
      throw new Error("Missing GOODFETCH_COLLIE_ENGINE_PATH");
    }
    configureEphemeralDaemonAddress(collieEnv);
    execFileSync(collieBin, ["daemon", "start"], { env: collieEnv, stdio: "pipe" });

    try {
      // oxlint-disable-next-line eslint/no-restricted-properties -- Collie.connect opens the Goodfetch SDK connection, not Playwright's browser.connect.
      const collie = await Collie.connect({
        engine: "daemon",
        env: collieEnv,
      });
      try {
        const run = await collie.start();
        const session = await run.newSession();
        const colliePage = await session.newPage();
        await colliePage.goto("data:text/html,<h1>Collie%20Live%20View</h1>");

        // F-11: Grant exposes `sessionId` directly (distinct from `grant.id`),
        // matching both `@goodfetch/collie-live-view` and
        // `@goodfetch/collie-live-view-react` README examples.
        const grant = await session.grantLiveView("control", 120_000, {
          origins: [sample.origin],
        });
        expect(grant.sessionId).not.toBe(grant.id);

        await page.goto(sample.origin);
        await page.getByLabel("Channel URL").fill(grant.url);
        await page.getByLabel("Session ID").fill(grant.sessionId);
        await page.getByLabel("Grant token").fill(grant.token);
        await page.getByRole("button", { name: "Connect" }).click();

        await expect
          .poll(async () =>
            page.evaluate(() => {
              const log = Reflect.get(globalThis, "liveViewEvents");
              if (typeof log !== "object" || log === null) {
                return { connected: false, hasFrame: false };
              }
              const conn: unknown = Reflect.get(log, "connection");
              const sess: unknown = Reflect.get(log, "session");
              const connected =
                Array.isArray(conn) &&
                conn.some(
                  (entry: unknown) =>
                    typeof entry === "object" &&
                    entry !== null &&
                    Reflect.get(entry, "status") === "connected",
                );
              const hasFrame =
                Array.isArray(sess) &&
                sess.some(
                  (entry: unknown) =>
                    typeof entry === "object" &&
                    entry !== null &&
                    Reflect.get(entry, "kind") === "frame",
                );
              return { connected, hasFrame };
            }),
          )
          .toEqual({ connected: true, hasFrame: true });

        await page.getByRole("button", { name: "Take control" }).click();
        await expect(page.getByRole("button", { name: "Hand back" })).toBeVisible();

        await page.getByRole("button", { name: "Hand back" }).click();
        await expect(page.getByRole("button", { name: "Take control" })).toBeVisible();

        const tookControl = await page.evaluate(() => {
          const log = Reflect.get(globalThis, "liveViewEvents");
          if (typeof log !== "object" || log === null) {
            return false;
          }
          const ctrl: unknown = Reflect.get(log, "control");
          return (
            Array.isArray(ctrl) &&
            ctrl.some(
              (entry: unknown) =>
                typeof entry === "object" &&
                entry !== null &&
                Reflect.get(entry, "holder") === "you",
            )
          );
        });
        expect(tookControl).toBe(true);

        await keyboardWalk(page);
        await expectAccessible(page);

        // F-14: Switching grants while holding control resets toolbar UI.
        await page.getByRole("button", { name: "Take control" }).click();
        await expect(page.getByRole("button", { name: "Hand back" })).toBeVisible();

        const secondGrant = await session.grantLiveView("control", 120_000, {
          origins: [sample.origin],
        });
        await page.getByLabel("Channel URL").fill(secondGrant.url);
        await page.getByLabel("Session ID").fill(secondGrant.sessionId);
        await page.getByLabel("Grant token").fill(secondGrant.token);
        await page.getByRole("button", { name: "Connect" }).click();
        await expect(page.getByRole("button", { name: "Take control" })).toBeVisible();

        // F-01: Connecting with a revoked grant surfaces `live_view_grant_invalid`
        // from the real Collie Daemon wire ErrorObject (`error.data.code`).
        const revokedGrant = await session.grantLiveView("view", 120_000, {
          origins: [sample.origin],
        });
        await session.revokeLiveView(revokedGrant.id);
        await page.getByLabel("Channel URL").fill(revokedGrant.url);
        await page.getByLabel("Session ID").fill(revokedGrant.sessionId);
        await page.getByLabel("Grant token").fill(revokedGrant.token);
        await page.getByRole("button", { name: "Connect" }).click();

        await expect
          .poll(async () =>
            page.evaluate(() => {
              const log = Reflect.get(globalThis, "liveViewEvents");
              if (typeof log !== "object" || log === null) {
                return false;
              }
              const conn: unknown = Reflect.get(log, "connection");
              return (
                Array.isArray(conn) &&
                conn.some((entry: unknown) => {
                  if (typeof entry !== "object" || entry === null) {
                    return false;
                  }
                  const err: unknown = Reflect.get(entry, "error");
                  return (
                    Reflect.get(entry, "status") === "error" &&
                    typeof err === "object" &&
                    err !== null &&
                    Reflect.get(err, "code") === "live_view_grant_invalid"
                  );
                })
              );
            }),
          )
          .toBe(true);

        await session.revokeLiveView(grant.id);
        await session.revokeLiveView(secondGrant.id);
        await run.finish();
      } finally {
        await collie.close();
      }
    } finally {
      try {
        execFileSync(collieBin, ["daemon", "stop"], { env: collieEnv, stdio: "pipe" });
      } catch {
        // Ignore if already stopped.
      }
      await env.close();
      await sample.close();
      rmSync(distDir, { recursive: true, force: true });
    }
  },
);
