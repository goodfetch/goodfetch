// Covers: story:12-46, story:12-47, story:12-48 (ADRs 0031, 0068, 0073, 0149).
// Exercises `<goodfetch-live-view>` on a second loopback origin against the
// real `goodfetch-collie` Daemon and Proving ground key-recording page
// (`1.keys.test/type`):
// - AZERTY, QWERTZ, dead-key layouts, and CDP IME composition arrive on the
//   remote page exactly as seen by the page.
// - Enter during a composition submits nothing.
// - Every key except the Ctrl+Alt+Shift escape chord reaches the page; the
//   chord opens the component's menu, returns focus out of the remote page to
//   the embedding page, and reaches nothing on the remote page.
// - Phone emulation (touch + pop-up keyboard field) works on Chromium and WebKit.
// - The component's own controls pass `keyboardWalk` and axe WCAG 2.2 AA.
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
  const harnessScript = [
    'import "/dist/index.js";',
    'const viewer = document.getElementById("viewer");',
    "globalThis.liveViewEvents = { connection: [], control: [], session: [], formSubmits: 0 };",
    'viewer.addEventListener("goodfetch-connection", (e) => globalThis.liveViewEvents.connection.push(e.detail));',
    'viewer.addEventListener("goodfetch-control", (e) => globalThis.liveViewEvents.control.push(e.detail));',
    'viewer.addEventListener("goodfetch-session", (e) => globalThis.liveViewEvents.session.push(e.detail));',
    'document.getElementById("connect-form").addEventListener("submit", (event) => {',
    "  event.preventDefault();",
    "  globalThis.liveViewEvents.formSubmits += 1;",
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
      res.end(harnessScript);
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

function toStringArray(value: unknown): readonly string[] {
  return Array.isArray(value)
    ? value.filter((item): item is string => typeof item === "string")
    : [];
}

function configureDaemon(envMap: Readonly<Record<string, string>>): void {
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
  "AZERTY, QWERTZ, dead keys, CDP composition, Enter-during-composition suppression, and escape chord work against Proving ground keys page",
  {
    annotation: [
      { type: "covers", description: "story:12-46" },
      { type: "covers", description: "story:12-48" },
    ],
  },
  async ({ page, browserName }, testInfo) => {
    const distDir = mkdtempSync(join(tmpdir(), "goodfetch-live-view-input-dist-"));
    compileLiveViewModule(distDir);
    const sample = await startSampleOrigin(distDir);
    const processes = new ProcessRecord();
    const env = await startTestEnv({
      processes,
      testName: testInfo.title,
      toolManifest: process.env["GOODFETCH_TEST_TOOLS"],
      provingGroundSeed: 1,
      browser: true,
    });
    const pg = env.description.proving_ground;
    if (pg === undefined) {
      throw new Error("Expected Proving ground in test environment");
    }
    const pgPort = pg.address.slice(pg.address.lastIndexOf(":") + 1);
    const keysUrl = `http://1.keys.test:${pgPort}/type`;

    const collieEnv = productEnv(env.description, "collie");
    const collieBin = collieEnv["GOODFETCH_COLLIE_ENGINE_PATH"];
    if (collieBin === undefined) {
      throw new Error("Missing GOODFETCH_COLLIE_ENGINE_PATH");
    }
    configureDaemon(collieEnv);
    execFileSync(collieBin, ["daemon", "start"], { env: collieEnv, stdio: "pipe" });

    try {
      // oxlint-disable-next-line eslint/no-restricted-properties -- Collie.connect opens the Goodfetch SDK connection.
      const collie = await Collie.connect({ engine: "daemon", env: collieEnv });
      try {
        const run = await collie.start();
        const session = await run.newSession();
        const colliePage = await session.newPage();
        await colliePage.goto(keysUrl);

        // Focus #field and attach a form-submit spy so Enter-during-composition is verified.
        await colliePage.evaluate(`() => {
          const field = document.getElementById("field");
          const form = document.createElement("form");
          window.__remoteSubmits = 0;
          form.addEventListener("submit", (e) => { e.preventDefault(); window.__remoteSubmits += 1; });
          field.parentNode.insertBefore(form, field);
          form.appendChild(field);
          field.addEventListener("keydown", (e) => {
            if (e.key === "Enter") {
              window.__remoteEnters = (window.__remoteEnters || 0) + 1;
            }
          });
          window.__remoteEnters = 0;
          field.focus();
          return document.activeElement === field;
        }`);

        const grant = await session.grantLiveView("control", 120_000, {
          origins: [sample.origin],
        });

        await page.goto(sample.origin);
        await page.getByLabel("Channel URL").fill(grant.url);
        await page.getByLabel("Session ID").fill(grant.sessionId);
        await page.getByLabel("Grant token").fill(grant.token);
        await page.getByRole("button", { name: "Connect" }).click();

        await expect(page.getByRole("button", { name: "Take control" })).toBeEnabled();
        await page.getByRole("button", { name: "Take control" }).click();
        await expect(page.getByRole("button", { name: "Hand back" })).toBeVisible();

        // Escape chord must be displayed in the control bar while in control mode.
        await expect(page.locator("#viewer").locator(".chord-hint")).toBeVisible();
        await expect(page.locator("#viewer").locator(".chord-hint")).toContainText("Alt+Shift");

        // Focus the remote-page capture surface inside the Live view.
        await page.locator("#viewer").evaluate((el) => {
          const focusFn: unknown = Reflect.get(el, "focusRemotePage");
          if (typeof focusFn === "function") {
            focusFn.call(el);
          }
        });

        if (browserName === "chromium") {
          const cdp = await page.context().newCDPSession(page);
          const dispatchCdpKey = async (
            code: string,
            key: string,
            text?: string,
          ): Promise<void> => {
            await cdp.send("Input.dispatchKeyEvent", {
              type: text !== undefined ? "keyDown" : "rawKeyDown",
              code,
              key,
              ...(text !== undefined ? { text, unmodifiedText: text } : {}),
            });
            await cdp.send("Input.dispatchKeyEvent", {
              type: "keyUp",
              code,
              key,
            });
          };

          // 1. AZERTY (`KeyQ` -> `a`), QWERTZ (`KeyY` -> `z`), dead-key (`BracketLeft` -> `Dead`, `KeyE` -> `ê`).
          await dispatchCdpKey("KeyQ", "a", "a");
          await dispatchCdpKey("KeyY", "z", "z");
          await dispatchCdpKey("BracketLeft", "Dead");
          await dispatchCdpKey("KeyE", "ê", "ê");

          // 2. CDP IME composition on the embedding page, with Enter pressed mid-composition.
          await cdp.send("Input.imeSetComposition", {
            text: "に",
            selectionStart: 1,
            selectionEnd: 1,
          });
          await cdp.send("Input.imeSetComposition", {
            text: "日本",
            selectionStart: 2,
            selectionEnd: 2,
          });
          // Press Enter during composition: must submit nothing and send no Enter key to remote page.
          await cdp.send("Input.dispatchKeyEvent", {
            type: "rawKeyDown",
            code: "Enter",
            key: "Enter",
            windowsVirtualKeyCode: 13,
          });
          await cdp.send("Input.dispatchKeyEvent", {
            type: "keyUp",
            code: "Enter",
            key: "Enter",
            windowsVirtualKeyCode: 13,
          });
          await cdp.send("Input.insertText", { text: "日本語" });

          await expect
            .poll(async () =>
              colliePage.evaluate(`() => ({
                value: document.getElementById("field").value,
                log: Array.from(document.querySelectorAll("#log li"), (li) => li.textContent),
                submits: window.__remoteSubmits,
                enters: window.__remoteEnters,
              })`),
            )
            .toMatchObject({
              value: "azê日本語",
              submits: 0,
              enters: 0,
            });
        } else {
          await page.keyboard.type("ok");
          await expect
            .poll(async () => colliePage.evaluate(`() => document.getElementById("field").value`))
            .toBe("ok");
        }

        const beforeChord = toStringArray(
          await colliePage.evaluate(
            `() => Array.from(document.querySelectorAll("#log li"), (li) => li.textContent)`,
          ),
        );
        if (browserName === "chromium") {
          expect(beforeChord.some((line) => line.startsWith("keydown key=a code=KeyQ "))).toBe(
            true,
          );
          expect(beforeChord.some((line) => line.startsWith("keydown key=z code=KeyY "))).toBe(
            true,
          );
          expect(
            beforeChord.some((line) => line.startsWith("keydown key=Dead code=BracketLeft ")),
          ).toBe(true);
          expect(beforeChord.some((line) => line.startsWith("keydown key=ê code=KeyE "))).toBe(
            true,
          );
          expect(
            beforeChord.some(
              (line) => line.startsWith("compositionupdate ") && line.includes("data=日本 "),
            ),
          ).toBe(true);
          expect(
            beforeChord.some(
              (line) => line.startsWith("compositionend ") && line.includes("data=日本語 "),
            ),
          ).toBe(true);
        }

        // 3. Escape chord (`Ctrl+Alt+Shift` pressed and released alone): opens menu,
        //    moves focus out of remote capture, and reaches nothing on the remote page.
        await page.keyboard.down("Control");
        await page.keyboard.down("Alt");
        await page.keyboard.down("Shift");
        await page.keyboard.up("Shift");
        await page.keyboard.up("Alt");
        await page.keyboard.up("Control");

        const menu = page.locator("#viewer").locator('[role="menu"]');
        await expect(menu).toBeVisible();
        await expect(page.getByRole("menuitem", { name: "Return focus to page" })).toBeFocused();

        // Activating "Return focus to page" moves focus back to the embedding page.
        await page.keyboard.press("Enter");
        await expect(menu).toBeHidden();
        const focusOutsideViewer = await page.evaluate(() => {
          const viewer = document.getElementById("viewer");
          return document.activeElement !== null && document.activeElement !== viewer;
        });
        expect(focusOutsideViewer).toBe(true);

        // Confirm the escape chord reached nothing on the remote page.
        const afterChord = toStringArray(
          await colliePage.evaluate(
            `() => Array.from(document.querySelectorAll("#log li"), (li) => li.textContent)`,
          ),
        );
        expect(afterChord).toEqual(beforeChord);

        // Axe check in control mode (with escape chord visible and pop-up keyboard open).
        await page.getByRole("button", { name: "Keyboard" }).click();
        await expect(page.getByLabel("Type into remote page")).toBeVisible();
        await expectAccessible(page);
        await page.getByRole("button", { name: "Close keyboard" }).click();

        // Hand back and verify keyboardWalk + axe on all component controls.
        await page.getByRole("button", { name: "Hand back" }).click();
        await expect(page.getByRole("button", { name: "Take control" })).toBeVisible();
        await keyboardWalk(page);
        await expectAccessible(page);

        await session.revokeLiveView(grant.id);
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

test.describe("phone emulation", () => {
  test.use({
    viewport: { width: 390, height: 844 },
    hasTouch: true,
  });

  test(
    "touch input and pop-up keyboard field work under phone emulation",
    { annotation: { type: "covers", description: "story:12-47" } },
    async ({ page }, testInfo) => {
      const distDir = mkdtempSync(join(tmpdir(), "goodfetch-live-view-phone-dist-"));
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
      configureDaemon(collieEnv);
      execFileSync(collieBin, ["daemon", "start"], { env: collieEnv, stdio: "pipe" });

      try {
        // oxlint-disable-next-line eslint/no-restricted-properties -- Collie.connect opens the Goodfetch SDK connection.
        const collie = await Collie.connect({ engine: "daemon", env: collieEnv });
        try {
          const run = await collie.start();
          const session = await run.newSession();
          const colliePage = await session.newPage();
          await colliePage.goto(
            "data:text/html,<style>html,body,input{margin:0;width:100%;height:100%;box-sizing:border-box}</style><input id='mobile-field' aria-label='Mobile input' />",
          );
          await colliePage.evaluate(`() => {
            window.__touchEvents = [];
            document.addEventListener("touchstart", (e) => window.__touchEvents.push("start:" + e.touches.length));
            document.addEventListener("touchend", (e) => window.__touchEvents.push("end:" + e.touches.length));
            return true;
          }`);

          const grant = await session.grantLiveView("control", 120_000, {
            origins: [sample.origin],
          });

          await page.goto(sample.origin);
          await page.getByLabel("Channel URL").fill(grant.url);
          await page.getByLabel("Session ID").fill(grant.sessionId);
          await page.getByLabel("Grant token").fill(grant.token);
          await page.getByRole("button", { name: "Connect" }).click();

          await expect(page.getByRole("button", { name: "Take control" })).toBeEnabled();
          await page.getByRole("button", { name: "Take control" }).tap();
          await expect(page.getByRole("button", { name: "Hand back" })).toBeVisible();

          // Tap on the canvas and verify touchstart + touchend arrive on the remote page.
          await page.locator("#viewer").locator("canvas").tap();
          await expect
            .poll(async () =>
              toStringArray(await colliePage.evaluate(`() => window.__touchEvents`)),
            )
            .toEqual(expect.arrayContaining(["start:1", "end:0"]));

          // Open the pop-up keyboard field by tapping Keyboard and type into the remote page.
          await page.getByRole("button", { name: "Keyboard" }).tap();
          const field = page.getByLabel("Type into remote page");
          await expect(field).toBeVisible();
          await expect(field).toBeFocused();
          await field.fill("phone-ok");

          await expect
            .poll(async () =>
              colliePage.evaluate(`() => document.getElementById("mobile-field").value`),
            )
            .toBe("phone-ok");

          await expectAccessible(page);

          await session.revokeLiveView(grant.id);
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
});
