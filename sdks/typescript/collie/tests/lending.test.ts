// Page lending (`page.lend()`, `CDPEndpoint`) conformance tests (ADRs 0067,
// 0078 and 0089; issue #1323):
// - `page-lend-endpoint`: played against the Scripted engine as an Attached
//   engine, as a local Daemon (`socket`), and as an Exposed Daemon
//   (`websocket`), proving identical behavior across transports, idempotent
//   `close()`, `await using`, `session_reserved`, `capability_unavailable` on
//   Firefox/WebKit, and every `attach_ended` reason (`closed`, `lease`,
//   `page_closed`, `run_ended`, plus an unknown open reason).
// - `page-lend-raw-websocket-on-proving-ground`: a raw WebSocket client built
//   directly on Node's built-in `WebSocket` (no third-party CDP library)
//   attaches with the header token (never in the URL), sees only the lent
//   page's Session, drives a Proving ground page, verifies `session_reserved`,
//   and observes `closed`, `page_closed`, and `run_ended` close reasons.
import { readFileSync } from "node:fs";
import { join, resolve as resolvePath } from "node:path";
import { fileURLToPath } from "node:url";
import { inspect } from "node:util";
import {
  AttachEndedError,
  CDPEndpoint,
  CapabilityUnavailableError,
  Collie,
  RefusedError,
  SessionReservedError,
  UnavailableError,
  lendToPlaywright,
  lendToPuppeteer,
} from "@goodfetch/collie";
import {
  type ClientCaseRecord,
  failure,
  recordingLogger,
  scriptedEngineEnv,
  startScriptedDaemon,
  taskStartUrl,
  test,
} from "@goodfetch/test-support";
import { describe, expect } from "vitest";

const CANARY_TOKEN = "lend-token-canary-9c3a7e1f2b4d";
const DAEMON_TOKEN = "scripted-daemon-token";

/** Minimal raw CDP WebSocket client on Node's built-in WebSocket (no third-party library). */
class RawCdpClient {
  readonly #ws: WebSocket;
  #nextId = 1;
  readonly #pending = new Map<
    number,
    { readonly resolve: (value: unknown) => void; readonly reject: (error: Error) => void }
  >();
  #closed: { readonly code: number; readonly reason: string } | undefined;
  readonly #closePromise: Promise<{ readonly code: number; readonly reason: string }>;

  private constructor(ws: WebSocket) {
    this.#ws = ws;
    let resolveClose!: (info: { readonly code: number; readonly reason: string }) => void;
    this.#closePromise = new Promise((resolve) => {
      resolveClose = resolve;
    });
    ws.addEventListener("message", (event) => {
      if (typeof event.data !== "string") return;
      const parsed: unknown = JSON.parse(event.data);
      if (typeof parsed !== "object" || parsed === null) return;
      const id = Reflect.get(parsed, "id");
      if (typeof id !== "number") return;
      const waiter = this.#pending.get(id);
      if (waiter === undefined) return;
      this.#pending.delete(id);
      const err = Reflect.get(parsed, "error");
      if (err !== undefined) {
        waiter.reject(new Error(JSON.stringify(err)));
      } else {
        waiter.resolve(Reflect.get(parsed, "result") ?? {});
      }
    });
    ws.addEventListener("close", (event) => {
      this.#closed = { code: event.code, reason: event.reason };
      const reason = event.reason || "closed";
      for (const waiter of this.#pending.values()) {
        waiter.reject(new Error(`attach_ended: ${reason}`));
      }
      this.#pending.clear();
      resolveClose(this.#closed);
    });
  }

  static async connect(
    url: string,
    headers?: Readonly<Record<string, string>>,
  ): Promise<RawCdpClient> {
    const ws: WebSocket =
      headers === undefined ? new WebSocket(url) : Reflect.construct(WebSocket, [url, { headers }]);
    await new Promise<void>((resolve, reject) => {
      const onOpen = (): void => {
        ws.removeEventListener("error", onError);
        ws.removeEventListener("close", onClose);
        resolve();
      };
      const onError = (): void => {
        ws.removeEventListener("open", onOpen);
        ws.removeEventListener("close", onClose);
        reject(new Error("WebSocket handshake failed"));
      };
      const onClose = (event: CloseEvent): void => {
        ws.removeEventListener("open", onOpen);
        ws.removeEventListener("error", onError);
        reject(new Error(`WebSocket closed during handshake (${event.code}: ${event.reason})`));
      };
      ws.addEventListener("open", onOpen, { once: true });
      ws.addEventListener("error", onError, { once: true });
      ws.addEventListener("close", onClose, { once: true });
    });
    return new RawCdpClient(ws);
  }

  async send(
    method: string,
    params: Record<string, unknown> = {},
    sessionId?: string,
  ): Promise<Record<string, unknown>> {
    if (this.#closed !== undefined) {
      throw new Error(`attach_ended: ${this.#closed.reason || "closed"}`);
    }
    const id = this.#nextId++;
    const frame: Record<string, unknown> = { id, method, params };
    if (sessionId !== undefined) {
      frame["sessionId"] = sessionId;
    }
    return await new Promise<Record<string, unknown>>((resolve, reject) => {
      this.#pending.set(id, {
        resolve: (value) => {
          resolve(typeof value === "object" && value !== null ? Object(value) : {});
        },
        reject,
      });
      this.#ws.send(JSON.stringify(frame));
    });
  }

  waitClose(): Promise<{ readonly code: number; readonly reason: string }> {
    return this.#closePromise;
  }
}

async function playPageLend(
  open: (logger: ReturnType<typeof recordingLogger>["logger"]) => Promise<Collie>,
  clientCase: ClientCaseRecord,
): Promise<void> {
  const { logger, warned } = recordingLogger();
  const collie = await open(logger);
  const run = await collie.start();
  const page = await run.newPage();

  const endpoint = await page.lend();
  const reserved = await failure(page.lend());
  // Idempotent close: second close() must send nothing.
  await endpoint.close();
  await endpoint.close();

  const ffSession = await run.newSession({
    source: { kind: "installed_browser", browser: "firefox", domains: [] },
  });
  const ffPage = await ffSession.newPage();
  const firefox = await failure(ffPage.lend());

  const wkSession = await run.newSession({
    source: { kind: "installed_browser", browser: "safari", domains: [] },
  });
  const wkPage = await wkSession.newPage();
  const webkit = await failure(wkPage.lend());

  const endedReasons = [
    await failure(page.lend()),
    await failure(page.lend()),
    await failure(page.lend()),
    await failure(page.lend()),
    await failure(page.lend()),
  ];

  await run.finish();
  await collie.close();

  await clientCase.check(
    "page.lend() returns a CDPEndpoint whose token lives only in headers(), never in url() or string/inspect output",
    () => {
      expect(endpoint).toBeInstanceOf(CDPEndpoint);
      expect(endpoint.url()).toBe("ws://127.0.0.1:49152/devtools/browser/page-1.lend-1");
      expect(endpoint.url()).not.toContain(CANARY_TOKEN);
      expect(endpoint.headers()).toEqual({ Authorization: `Bearer ${CANARY_TOKEN}` });
      expect(endpoint.toString()).not.toContain(CANARY_TOKEN);
      expect(inspect(endpoint)).not.toContain(CANARY_TOKEN);
    },
  );
  await clientCase.check("a second lend() raises SessionReservedError naming the Session", () => {
    expect(reserved).toBeInstanceOf(SessionReservedError);
    expect(reserved).toBeInstanceOf(RefusedError);
    expect(reserved).toMatchObject({
      code: "session_reserved",
      group: "refused",
      retryable: false,
      typedDetails: { sessionId: "session-1" },
    });
  });
  await clientCase.check("Firefox and WebKit raise CapabilityUnavailableError", () => {
    for (const [error, kind] of [
      [firefox, "firefox"],
      [webkit, "webkit"],
    ] as const) {
      expect(error).toBeInstanceOf(CapabilityUnavailableError);
      expect(error).toBeInstanceOf(UnavailableError);
      expect(error).toMatchObject({
        code: "capability_unavailable",
        group: "unavailable",
        retryable: false,
        typedDetails: { key: "page.lend", layer: "run", kind },
      });
    }
  });
  await clientCase.check(
    "each ending reason (closed, lease, page_closed, run_ended) and an unknown open reason surface as AttachEndedError",
    () => {
      const expected = [
        { reason: "closed" },
        { reason: "lease", workItemId: "wi-1" },
        { reason: "page_closed" },
        { reason: "run_ended" },
        { reason: "future_reason" },
      ];
      for (const [index, item] of expected.entries()) {
        const error = endedReasons[index];
        expect(error).toBeInstanceOf(AttachEndedError);
        expect(error).toBeInstanceOf(RefusedError);
        expect(error).toMatchObject({
          code: "attach_ended",
          group: "refused",
          retryable: false,
          typedDetails: item,
        });
      }
    },
  );
  await clientCase.check(
    "every call (including single idempotent cdp_endpoint.close) matched the script",
    () => expect(warned).toEqual([]),
  );
}

describe("Page lending (`page.lend()`) conformance", { tags: ["hermetic"] }, () => {
  test(
    "returns CDPEndpoint, closes idempotently, and surfaces session_reserved, capability_unavailable, and attach_ended (attached)",
    {
      tags: [
        "client_case/page-lend-endpoint",
        "attached",
        "story:11-138",
        "story:11-142",
        "story:11-143",
        "story:11-146",
        "operation:page.lend",
        "operation:cdp_endpoint.close",
        "error:session_reserved",
        "error:attach_ended",
        "error:capability_unavailable",
      ],
    },
    async ({ testEnv, clientCase }) => {
      const env = scriptedEngineEnv(testEnv, "collie", "run/page-lend.json");
      await playPageLend((logger) => Collie.connect({ env, logger }), clientCase);
    },
  );

  test(
    "behaves identically through a local Daemon and an Exposed Daemon (daemon)",
    {
      tags: [
        "client_case/page-lend-endpoint",
        "daemon",
        "story:11-138",
        "story:11-142",
        "story:11-143",
        "story:11-146",
        "operation:page.lend",
        "operation:cdp_endpoint.close",
        "error:session_reserved",
        "error:attach_ended",
        "error:capability_unavailable",
      ],
    },
    async ({ testEnv, processes, clientCase }) => {
      const socketDaemon = await startScriptedDaemon(
        testEnv,
        processes,
        "run/page-lend-from-a-daemon.json",
        "socket",
      );
      await playPageLend(
        (logger) => Collie.connect({ engine: "daemon", env: testEnv.env, logger }),
        clientCase,
      );
      expect(await socketDaemon.exit).toMatchObject({ code: 0 });

      const exposedDaemon = await startScriptedDaemon(
        testEnv,
        processes,
        "run/page-lend-from-a-daemon.json",
        "websocket",
      );
      await playPageLend(
        (logger) =>
          Collie.connect({
            engine: { url: `ws://${exposedDaemon.address}`, token: DAEMON_TOKEN },
            env: testEnv.env,
            logger,
          }),
        clientCase,
      );
      const exposedExit = await exposedDaemon.exit;
      await clientCase.check("the Exposed Daemon played the identical script through", () =>
        expect(exposedExit).toMatchObject({ code: 0 }),
      );
    },
  );

  test(
    "neither SDK package depends on Playwright or Puppeteer, conformance lists both helpers, and the release-notes template states their ranges",
    { tags: ["story:11-139"] },
    () => {
      const repoRoot = resolvePath(fileURLToPath(new URL("../../../..", import.meta.url)));
      const sdkManifests = [
        "sdks/typescript/collie-client/package.json",
        "sdks/typescript/collie/package.json",
        "sdks/typescript/foxhound/package.json",
      ];
      const forbiddenDeps = [
        "playwright",
        "playwright-core",
        "@playwright/test",
        "puppeteer",
        "puppeteer-core",
      ];
      const depSections = [
        "dependencies",
        "peerDependencies",
        "optionalDependencies",
        "devDependencies",
      ];

      expect(typeof lendToPlaywright).toBe("function");
      expect(typeof lendToPuppeteer).toBe("function");

      for (const relativePath of sdkManifests) {
        const parsed: unknown = JSON.parse(readFileSync(join(repoRoot, relativePath), "utf8"));
        expect(typeof parsed === "object" && parsed !== null).toBe(true);
        for (const section of depSections) {
          const table: unknown =
            typeof parsed === "object" && parsed !== null
              ? Reflect.get(parsed, section)
              : undefined;
          if (typeof table !== "object" || table === null) continue;
          const keys = Object.keys(table);
          for (const dep of forbiddenDeps) {
            expect(keys, `${relativePath} ${section} must not depend on ${dep}`).not.toContain(dep);
          }
        }
      }

      const casesToml = readFileSync(
        join(repoRoot, "conformance", "clients", "cases.toml"),
        "utf8",
      );
      expect(casesToml).toContain('name = "lending"');
      expect(casesToml).toContain('id = "lend-to-playwright"');
      expect(casesToml).toContain('id = "lend-to-puppeteer"');

      const releaseNotesTemplate = readFileSync(
        join(repoRoot, "docs", "release-notes-template.md"),
        "utf8",
      );
      expect(releaseNotesTemplate).toContain("lendToPlaywright");
      expect(releaseNotesTemplate).toContain("lendToPuppeteer");
      expect(releaseNotesTemplate).toContain("1.60.0");
      expect(releaseNotesTemplate).toContain("noDefaults: true");
      expect(releaseNotesTemplate).toContain("defaultViewport: null");
    },
  );
});

describe("Raw WebSocket client on a Lent Proving ground page", { tags: ["browser"] }, () => {
  test.override("provingGroundSeed", 1323);
  test.override("withBrowser", true);

  test(
    "attaches with header token, sees only the lent page's Session, drives the page, and observes closed/page_closed/run_ended",
    {
      tags: [
        "client_case/page-lend-raw-websocket-on-proving-ground",
        "attached",
        "story:11-138",
        "story:11-142",
        "story:11-143",
        "story:11-146",
        "operation:page.lend",
        "operation:cdp_endpoint.close",
        "error:session_reserved",
      ],
    },
    async ({ env, provingGround, clientCase }) => {
      const formUrl = await taskStartUrl(provingGround, "actionability/20");
      const statusUrl = await taskStartUrl(provingGround, "statuses/1");
      await using collie = await Collie.connect({ env });
      const run = await collie.start();

      const lentPage = await run.newPage();
      const siblingPage = await run.newPage();
      const otherSession = await run.newSession();
      const otherPage = await otherSession.newPage();

      await lentPage.goto(formUrl);
      await otherPage.goto(statusUrl);

      const endpoint = await lentPage.lend();
      const auth = endpoint.headers()["Authorization"] ?? "";
      const token = auth.replace(/^Bearer /, "");

      await clientCase.check("the attach token lives in headers() and never in url()", () => {
        expect(auth.startsWith("Bearer ")).toBe(true);
        expect(token.length).toBeGreaterThan(8);
        expect(endpoint.url()).not.toContain(token);
        expect(endpoint.toString()).not.toContain(token);
      });

      const unauthenticated = await failure(RawCdpClient.connect(endpoint.url()));
      const reserved = await failure(siblingPage.lend());

      const ws = await RawCdpClient.connect(endpoint.url(), endpoint.headers());
      const contexts = await ws.send("Target.getBrowserContexts");
      const targets = await ws.send("Target.getTargets");
      const targetInfos = Array.isArray(targets["targetInfos"]) ? targets["targetInfos"] : [];
      const targetId = String(Reflect.get(Object(targetInfos[0]), "targetId"));
      const attached = await ws.send("Target.attachToTarget", { targetId, flatten: true });
      const cdpSessionId = String(attached["sessionId"]);

      const evalResult = await ws.send(
        "Runtime.evaluate",
        {
          expression:
            "(() => { const el = document.querySelector('#name'); el.value = 'TsRawWs'; return [location.href, el.value]; })()",
          returnByValue: true,
        },
        cdpSessionId,
      );

      // 1. Explicit idempotent close() -> CloseCode 1008 ("closed") + next call fails + token revoked.
      const closedUrl = endpoint.url();
      const closedHeaders = endpoint.headers();
      await endpoint.close();
      await endpoint.close();
      const closeInfo1 = await ws.waitClose();
      const nextCallErr = await failure(ws.send("Target.getTargets"));
      const reconnectErr = await failure(RawCdpClient.connect(closedUrl, closedHeaders));
      const readBack = await lentPage.evaluate("document.querySelector('#name').value");

      // 1b. Library `Browser.close` answers `{}` and ends the attach so a new lend succeeds.
      const epBrowserClose = await lentPage.lend();
      const wsBrowserClose = await RawCdpClient.connect(
        epBrowserClose.url(),
        epBrowserClose.headers(),
      );
      const browserCloseRes = await wsBrowserClose.send("Browser.close");
      await wsBrowserClose.waitClose();
      await epBrowserClose.close();

      // 2. Scoped `await using` + page.close() -> CloseCode 1008 ("page_closed").
      let closeInfo2: { readonly code: number; readonly reason: string };
      {
        await using ep2 = await lentPage.lend();
        const ws2 = await RawCdpClient.connect(ep2.url(), ep2.headers());
        await lentPage.close();
        closeInfo2 = await ws2.waitClose();
      }

      // 3. run.finish() -> CloseCode 1008 ("run_ended").
      const ep3 = await siblingPage.lend();
      const ws3 = await RawCdpClient.connect(ep3.url(), ep3.headers());
      await run.finish();
      const closeInfo3 = await ws3.waitClose();
      await ep3.close();

      await clientCase.check(
        "missing token is refused and second lend() fails with session_reserved",
        () => {
          expect(unauthenticated).toBeInstanceOf(Error);
          expect(reserved).toBeInstanceOf(SessionReservedError);
        },
      );
      await clientCase.check(
        "raw WebSocket client sees only the lent page's Session and drives the Proving ground page",
        () => {
          expect(contexts["browserContextIds"]).toHaveLength(1);
          expect(targetInfos).toHaveLength(1);
          expect(Reflect.get(Object(evalResult["result"]), "value")).toEqual([formUrl, "TsRawWs"]);
          expect(readBack).toBe("TsRawWs");
        },
      );
      await clientCase.check(
        "closed, page_closed, and run_ended each cut the WebSocket with Policy (1008) and revoke the token",
        () => {
          expect(closeInfo1).toEqual({ code: 1008, reason: "closed" });
          expect(browserCloseRes).toEqual({});
          expect(String(nextCallErr)).toContain("attach_ended: closed");
          expect(reconnectErr).toBeInstanceOf(Error);
          expect(closeInfo2).toEqual({ code: 1008, reason: "page_closed" });
          expect(closeInfo3).toEqual({ code: 1008, reason: "run_ended" });
        },
      );
    },
  );
});
