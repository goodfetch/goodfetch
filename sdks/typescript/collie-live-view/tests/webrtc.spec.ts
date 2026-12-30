// Covers: story:12-39 (ADRs 0031, 0068, 0130, 0149).
// Serves `<goodfetch-live-view webrtc="true">` on a second loopback origin
// against the real `goodfetch-collie` Daemon executable, proving:
// 1. Real Chromium WebRTC negotiation + VP8 video playback on `<video>` (even
//    when pre-offer JPEG frames arrive first) and pointer input coordinate
//    mapping synced from `<video>` dimensions.
// 2. Clean silent fallback to `<canvas>` JPEG frames with zero error events
//    when UDP ICE connectivity is blocked between browser and Daemon.
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { createServer, type Server } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { Collie } from "@goodfetch/collie";
import {
  ProcessRecord,
  expect,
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

interface WebRtcSampleOrigin {
  readonly origin: string;
  readonly close: () => Promise<void>;
}

function buildPageHtml(scriptPath: string): string {
  const sampleHtml = readFileSync(join(PACKAGE_DIR, "sample/index.html"), "utf8").replace(
    '<goodfetch-live-view id="viewer"></goodfetch-live-view>',
    '<goodfetch-live-view id="viewer" webrtc="true"></goodfetch-live-view>',
  );
  return sampleHtml.replace(
    /<script type="module">[\s\S]*?<\/script>/,
    `<script type="module" src="${scriptPath}"></script>`,
  );
}

async function startWebRtcSampleOrigin(distDir: string): Promise<WebRtcSampleOrigin> {
  const playbackHtml = buildPageHtml("/app.js");
  const fallbackHtml = buildPageHtml("/fallback.js");

  const playbackScript = [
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

  // Simulates a UDP-blocking firewall by rewriting ICE candidate ports in both
  // directions to discard port 9 and dropping trickled candidates while keeping
  // the real Collie Daemon and real Chromium `<goodfetch-live-view>` intact.
  const fallbackScript = [
    "const NativeWebSocket = globalThis.WebSocket;",
    "globalThis.liveViewWire = { offersSent: 0, answersReceived: 0, postAnswerFrames: 0 };",
    "const rewriteCandidatesToDiscard = (sdp) =>",
    '  sdp.replace(/(a=candidate:\\S+\\s+\\d+\\s+\\S+\\s+\\d+\\s+\\S+\\s+)\\d+/g, "$19");',
    "class UdpBlockedWebSocket extends NativeWebSocket {",
    "  constructor(url, protocols) {",
    "    super(url, protocols);",
    "  }",
    "  send(data) {",
    '    if (typeof data === "string") {',
    "      try {",
    "        const parsed = JSON.parse(data);",
    '        if (parsed.kind === "signal" && parsed.signal?.step === "candidate") {',
    "          return;",
    "        }",
    '        if (parsed.kind === "signal" && parsed.signal?.step === "offer") {',
    "          globalThis.liveViewWire.offersSent += 1;",
    "          parsed.signal.sdp = rewriteCandidatesToDiscard(parsed.signal.sdp);",
    "          super.send(JSON.stringify(parsed));",
    "          return;",
    "        }",
    "      } catch {",
    "        // Pass through non-JSON payloads untouched.",
    "      }",
    "    }",
    "    super.send(data);",
    "  }",
    "  addEventListener(type, listener, options) {",
    '    if (type !== "message" || typeof listener !== "function") {',
    "      super.addEventListener(type, listener, options);",
    "      return;",
    "    }",
    "    super.addEventListener(type, (event) => {",
    '      if (typeof event.data === "string") {',
    "        try {",
    "          const parsed = JSON.parse(event.data);",
    '          if (parsed.kind === "signal" && parsed.signal?.step === "answer") {',
    "            globalThis.liveViewWire.answersReceived += 1;",
    "            parsed.signal.sdp = rewriteCandidatesToDiscard(parsed.signal.sdp);",
    '            listener(new MessageEvent("message", { data: JSON.stringify(parsed) }));',
    "            return;",
    "          }",
    '          if (parsed.kind === "frame" && globalThis.liveViewWire.answersReceived > 0) {',
    "            globalThis.liveViewWire.postAnswerFrames += 1;",
    "          }",
    "        } catch {",
    "          // Ignore malformed payloads.",
    "        }",
    "      }",
    "      listener(event);",
    "    }, options);",
    "  }",
    "}",
    "globalThis.WebSocket = UdpBlockedWebSocket;",
    'await import("/dist/index.js");',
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

  const server: Server = createServer((req, res) => {
    const urlPath = req.url ?? "/";
    if (urlPath === "/" || urlPath === "/index.html") {
      res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      res.end(playbackHtml);
      return;
    }
    if (urlPath === "/fallback") {
      res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      res.end(fallbackHtml);
      return;
    }
    if (urlPath === "/app.js") {
      res.writeHead(200, { "content-type": "text/javascript; charset=utf-8" });
      res.end(playbackScript);
      return;
    }
    if (urlPath === "/fallback.js") {
      res.writeHead(200, { "content-type": "text/javascript; charset=utf-8" });
      res.end(fallbackScript);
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
    close: () =>
      new Promise<void>((resolve) => {
        server.closeAllConnections();
        server.close(() => resolve());
      }),
  };
}

test(
  "real browser <goodfetch-live-view webrtc='true'> plays VP8 over WebRTC from Collie Daemon and forwards pointer input",
  { annotation: { type: "covers", description: "story:12-39" } },
  async ({ page }, testInfo) => {
    const distDir = mkdtempSync(join(tmpdir(), "goodfetch-live-view-webrtc-dist-"));
    compileLiveViewModule(distDir);
    const sample = await startWebRtcSampleOrigin(distDir);
    const processes = new ProcessRecord();
    const env = await startTestEnv({
      processes,
      testName: testInfo.title,
      toolManifest: process.env["GOODFETCH_TEST_TOOLS"],
      browser: true,
      daemon: "collie",
    });
    const collieEnv = productEnv(env.description, "collie");

    try {
      // oxlint-disable-next-line eslint/no-restricted-properties -- Collie.connect opens the Goodfetch SDK connection, not Playwright's browser.connect.
      const collie = await Collie.connect({ engine: "daemon", env: collieEnv });
      try {
        const run = await collie.start();
        const session = await run.newSession();
        const colliePage = await session.newPage();
        await colliePage.goto(
          "data:text/html,<style>html,body{margin:0;width:100%;height:100%}</style><h1>VP8%20WebRTC</h1>",
        );
        // Animate the remote page so Chromium's screencast produces continuous frames
        // and record clicks so pointer mapping over <video> is verified end-to-end.
        await colliePage.evaluate(`() => {
          window.__clicks = [];
          document.addEventListener("mousedown", (e) => {
            window.__clicks.push({ x: Math.round(e.clientX), y: Math.round(e.clientY) });
          });
          let n = 0;
          const step = () => {
            n += 1;
            document.documentElement.style.background = "hsl(" + ((n * 7) % 360) + " 80% 50%)";
            requestAnimationFrame(step);
          };
          requestAnimationFrame(step);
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

        await expect
          .poll(
            async () =>
              page.evaluate(() => {
                const viewer = document.getElementById("viewer");
                const root = viewer?.shadowRoot;
                const video = root?.querySelector("video");
                const canvas = root?.querySelector("canvas");
                const log = Reflect.get(globalThis, "liveViewEvents");
                const conn: unknown =
                  typeof log === "object" && log !== null ? Reflect.get(log, "connection") : [];
                const hasError =
                  Array.isArray(conn) &&
                  conn.some(
                    (entry: unknown) =>
                      typeof entry === "object" &&
                      entry !== null &&
                      Reflect.get(entry, "status") === "error",
                  );
                const quality =
                  video !== null &&
                  video !== undefined &&
                  typeof video.getVideoPlaybackQuality === "function"
                    ? video.getVideoPlaybackQuality()
                    : null;
                return {
                  hasError,
                  videoVisible: video !== null && video !== undefined && !video.hidden,
                  canvasHidden: canvas !== null && canvas !== undefined && canvas.hidden,
                  hasDimensions:
                    video !== null &&
                    video !== undefined &&
                    video.videoWidth > 0 &&
                    video.videoHeight > 0,
                  playing:
                    video !== null && video !== undefined && video.readyState >= 2 && !video.paused,
                  decodedFrames: quality !== null ? quality.totalVideoFrames > 0 : false,
                };
              }),
            { timeout: 25_000 },
          )
          .toEqual({
            hasError: false,
            videoVisible: true,
            canvasHidden: true,
            hasDimensions: true,
            playing: true,
            decodedFrames: true,
          });

        // Take control and click on <video>, verifying coordinates map through
        // the dimensions synced from `<video>` `loadedmetadata`/`resize`.
        await page.getByRole("button", { name: "Take control" }).click();
        await expect(page.getByRole("button", { name: "Hand back" })).toBeVisible();

        const videoLocator = page.locator("#viewer").locator("video");
        await videoLocator.click();

        await expect
          .poll(async () =>
            colliePage.evaluate(
              `() => Array.isArray(window.__clicks) ? window.__clicks.length : 0`,
            ),
          )
          .toBeGreaterThan(0);

        await session.revokeLiveView(grant.id);
        await run.finish();
      } finally {
        await collie.close();
      }
    } finally {
      await env.close();
      await processes.close();
      await sample.close();
      rmSync(distDir, { recursive: true, force: true });
    }
  },
);

test(
  "real browser <goodfetch-live-view webrtc='true'> falls back silently to canvas JPEG when UDP ICE is blocked",
  { annotation: { type: "covers", description: "story:12-39" } },
  async ({ page }, testInfo) => {
    const distDir = mkdtempSync(join(tmpdir(), "goodfetch-live-view-webrtc-fb-dist-"));
    compileLiveViewModule(distDir);
    const sample = await startWebRtcSampleOrigin(distDir);
    const processes = new ProcessRecord();
    const env = await startTestEnv({
      processes,
      testName: testInfo.title,
      toolManifest: process.env["GOODFETCH_TEST_TOOLS"],
      browser: true,
      daemon: "collie",
    });
    const collieEnv = productEnv(env.description, "collie");

    try {
      // oxlint-disable-next-line eslint/no-restricted-properties -- Collie.connect opens the Goodfetch SDK connection, not Playwright's browser.connect.
      const collie = await Collie.connect({ engine: "daemon", env: collieEnv });
      try {
        const run = await collie.start();
        const session = await run.newSession();
        const colliePage = await session.newPage();
        await colliePage.goto(
          "data:text/html,<style>html,body{margin:0;width:100%;height:100%;background:#1d4ed8}</style><h1>Fallback%20Check</h1>",
        );
        await colliePage.evaluate(`() => {
          let n = 0;
          const step = () => {
            n += 1;
            document.documentElement.style.background = "hsl(" + ((n * 11) % 360) + " 75% 45%)";
            requestAnimationFrame(step);
          };
          requestAnimationFrame(step);
          return true;
        }`);

        const grant = await session.grantLiveView("view", 120_000, {
          origins: [sample.origin],
        });

        await page.goto(`${sample.origin}/fallback`);
        await page.getByLabel("Channel URL").fill(grant.url);
        await page.getByLabel("Session ID").fill(grant.sessionId);
        await page.getByLabel("Grant token").fill(grant.token);
        await page.getByRole("button", { name: "Connect" }).click();

        await expect
          .poll(
            async () =>
              page.evaluate(() => {
                const viewer = document.getElementById("viewer");
                const root = viewer?.shadowRoot;
                const video = root?.querySelector("video");
                const canvas = root?.querySelector("canvas");
                const wire = Reflect.get(globalThis, "liveViewWire");
                const offersSent =
                  typeof wire === "object" && wire !== null
                    ? Number(Reflect.get(wire, "offersSent"))
                    : 0;
                const answersReceived =
                  typeof wire === "object" && wire !== null
                    ? Number(Reflect.get(wire, "answersReceived"))
                    : 0;
                const postAnswerFrames =
                  typeof wire === "object" && wire !== null
                    ? Number(Reflect.get(wire, "postAnswerFrames"))
                    : 0;
                const log = Reflect.get(globalThis, "liveViewEvents");
                const conn: unknown =
                  typeof log === "object" && log !== null ? Reflect.get(log, "connection") : [];
                const hasError =
                  Array.isArray(conn) &&
                  conn.some(
                    (entry: unknown) =>
                      typeof entry === "object" &&
                      entry !== null &&
                      Reflect.get(entry, "status") === "error",
                  );
                return {
                  hasError,
                  negotiatedOfferAnswer: offersSent >= 1 && answersReceived >= 1,
                  receivedFallbackFrames: postAnswerFrames >= 2,
                  canvasVisible: canvas !== null && canvas !== undefined && !canvas.hidden,
                  videoHidden: video !== null && video !== undefined && video.hidden,
                };
              }),
            { timeout: 25_000 },
          )
          .toEqual({
            hasError: false,
            negotiatedOfferAnswer: true,
            receivedFallbackFrames: true,
            canvasVisible: true,
            videoHidden: true,
          });

        await session.revokeLiveView(grant.id);
        await run.finish();
      } finally {
        await collie.close();
      }
    } finally {
      await env.close();
      await processes.close();
      await sample.close();
      rmSync(distDir, { recursive: true, force: true });
    }
  },
);
