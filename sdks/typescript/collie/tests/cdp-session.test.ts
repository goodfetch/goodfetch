// Raw CDP sessions (`page.newCDPSession()`, ADRs 0085 and 0099; issue 1304):
// - Scripted engine (`cdp-session-protocol-and-refusals`, attached and daemon):
//   opens `CDPSession`, sends raw commands with and without `params`, delivers
//   CDP events as JSON values through `on`, refuses `Target.closeTarget` with
//   `cdp_command_refused`, stops delivering events and rejects later calls with
//   `closed` after `close()`, and raises `capability_unavailable` on Firefox
//   and WebKit.
// - Proving ground (`cdp-session-on-a-page`, attached with real Chromium):
//   round-trips raw CDP commands (`Emulation.setCPUThrottlingRate`,
//   `Runtime.evaluate`, `Page.getLayoutMetrics`) and a real CDP event
//   (`Page.frameNavigated`) as JSON, refuses `Target.closeTarget` with
//   `cdp_command_refused`, and ends events on `close()`.
// - Public-items check: `CDPSession` and `CDPCommandRefusedError` are exported
//   and zero generated CDP types from `crates/goodfetch-cdp/protocol.json`
//   appear in `@goodfetch/collie`'s runtime or type exports.
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import * as collieExports from "@goodfetch/collie";
import {
  CapabilityUnavailableError,
  CDPCommandRefusedError,
  CDPSession,
  ClosedError,
  Collie,
  type JSONValue,
} from "@goodfetch/collie";
import {
  failure,
  recordingLogger,
  scriptedEngineEnv,
  startScriptedDaemon,
  taskStartUrl,
  test,
} from "@goodfetch/test-support";
import { describe, expect } from "vitest";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "../../../..");

interface ProtocolDomain {
  readonly domain: string;
  readonly types?: readonly { readonly id: string }[] | undefined;
  readonly commands?: readonly { readonly name: string }[] | undefined;
  readonly events?: readonly { readonly name: string }[] | undefined;
}

function loadGeneratedCdpIdentifiers(): ReadonlySet<string> {
  const raw = readFileSync(resolve(REPO_ROOT, "crates/goodfetch-cdp/protocol.json"), "utf8");
  const parsed: unknown = JSON.parse(raw);
  if (typeof parsed !== "object" || parsed === null || !("domains" in parsed)) {
    throw new Error("protocol.json missing domains");
  }
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- test fixture schema read from crates/goodfetch-cdp/protocol.json.
  const domains = parsed.domains as readonly ProtocolDomain[];
  const names = new Set<string>();
  for (const domain of domains) {
    for (const type of domain.types ?? []) {
      names.add(`${domain.domain}${type.id}`);
    }
    for (const command of domain.commands ?? []) {
      const cap = command.name.slice(0, 1).toUpperCase() + command.name.slice(1);
      names.add(`${domain.domain}${cap}`);
    }
    for (const event of domain.events ?? []) {
      const cap = event.name.slice(0, 1).toUpperCase() + event.name.slice(1);
      names.add(`${domain.domain}${cap}`);
    }
  }
  return names;
}

function exportedIndexIdentifiers(): readonly string[] {
  const indexSource = readFileSync(
    resolve(REPO_ROOT, "sdks/typescript/collie-client/src/index.ts"),
    "utf8",
  );
  const found = new Set<string>(Object.keys(collieExports));
  for (const match of indexSource.matchAll(/\b([A-Z][A-Za-z0-9_]+)\b/g)) {
    const name = match[1];
    if (name !== undefined) {
      found.add(name);
    }
  }
  return [...found];
}

function expectNoGeneratedCdpTypes(): void {
  const cdpNames = loadGeneratedCdpIdentifiers();
  expect(cdpNames.size).toBeGreaterThan(1000);
  expect("CDPSession" in collieExports).toBe(true);
  expect("CDPCommandRefusedError" in collieExports).toBe(true);
  const leaked = exportedIndexIdentifiers().filter((name) => cdpNames.has(name));
  expect(leaked).toEqual([]);
}

function isReadonlyArray(value: unknown): value is readonly unknown[] {
  return Array.isArray(value);
}

function asObject(value: JSONValue): Readonly<Record<string, JSONValue>> {
  if (typeof value !== "object" || value === null || isReadonlyArray(value)) {
    throw new Error(`expected JSON object, got ${JSON.stringify(value)}`);
  }
  return value;
}

const COVERS_PROTOCOL = [
  "story:11-88",
  "operation:page.new_cdp_session",
  "operation:cdp_session.send",
  "operation:cdp_session.on",
  "operation:cdp_session.close",
  "event:cdp_session.event",
  "error:cdp_command_refused",
  "error:capability_unavailable",
] as const;

const COVERS_LIVE = [
  "story:11-88",
  "operation:page.new_cdp_session",
  "operation:cdp_session.send",
  "operation:cdp_session.on",
  "operation:cdp_session.close",
  "event:cdp_session.event",
  "error:cdp_command_refused",
] as const;

async function exerciseScriptedCdpSession(collie: Collie): Promise<{
  readonly cdp: CDPSession;
  readonly throttle: JSONValue;
  readonly metrics: JSONValue;
  readonly events: readonly JSONValue[];
  readonly refused: unknown;
  readonly sendAfterClose: unknown;
  readonly onAfterClose: unknown;
  readonly firefoxRefused: unknown;
  readonly webkitRefused: unknown;
}> {
  const run = await collie.start();
  const page = await run.newPage();
  const cdp = await page.newCDPSession();

  const throttle = await cdp.send("Emulation.setCPUThrottlingRate", { rate: 4 });
  const metrics = await cdp.send("Page.getLayoutMetrics");

  const events: JSONValue[] = [];
  const { promise: gotEvent, resolve: onGotEvent } = Promise.withResolvers<void>();
  cdp.on("Page.frameNavigated", (params) => {
    events.push(params);
    if (events.length === 1) {
      onGotEvent();
    }
  });
  await gotEvent;

  const refused = await failure(cdp.send("Target.closeTarget", { targetId: "TARGET-2" }));

  await cdp.close();
  // Second close is idempotent and sends nothing on the wire.
  await cdp.close();
  const sendAfterClose = await failure(cdp.send("Emulation.setCPUThrottlingRate", { rate: 1 }));
  let onAfterClose: unknown;
  try {
    cdp.on("Page.frameNavigated", () => undefined);
  } catch (error) {
    onAfterClose = error;
  }

  const firefoxSession = await run.newSession();
  const firefoxPage = await firefoxSession.newPage();
  const firefoxRefused = await failure(firefoxPage.newCDPSession());

  const webkitSession = await run.newSession();
  const webkitPage = await webkitSession.newPage();
  const webkitRefused = await failure(webkitPage.newCDPSession());

  await run.finish();
  await collie.close();

  return {
    cdp,
    throttle,
    metrics,
    events,
    refused,
    sendAfterClose,
    onAfterClose,
    firefoxRefused,
    webkitRefused,
  };
}

describe("CDPSession protocol and refusals (Scripted engine)", { tags: ["hermetic"] }, () => {
  test(
    "round-trips send/on/close and raises cdp_command_refused and capability_unavailable (attached)",
    { tags: ["client_case/cdp-session-protocol-and-refusals", "attached", ...COVERS_PROTOCOL] },
    async ({ testEnv, clientCase }) => {
      const env = scriptedEngineEnv(
        testEnv,
        "collie",
        "page/cdp-session-protocol-and-refusals.json",
      );
      const { logger, warned } = recordingLogger();
      const collie = await Collie.connect({ env, logger });
      const outcome = await exerciseScriptedCdpSession(collie);

      await clientCase.check("script played through cleanly", () => expect(warned).toEqual([]));
      await clientCase.check("page.newCDPSession returns a CDPSession", () =>
        expect(outcome.cdp).toBeInstanceOf(CDPSession),
      );
      await clientCase.check("raw CDP commands return JSON values with and without params", () => {
        expect(outcome.throttle).toEqual({});
        expect(outcome.metrics).toEqual({
          cssLayoutViewport: { clientWidth: 1280, clientHeight: 720 },
        });
      });
      await clientCase.check("on delivers CDP event params as JSON and close ends delivery", () =>
        expect(outcome.events).toEqual([{ frame: { id: "F1", url: "https://example.test/one" } }]),
      );
      await clientCase.check("Target.closeTarget raises cdp_command_refused", () => {
        expect(outcome.refused).toBeInstanceOf(CDPCommandRefusedError);
        expect(outcome.refused).toMatchObject({
          code: "cdp_command_refused",
          group: "refused",
          retryable: false,
          details: { method: "Target.closeTarget" },
        });
      });
      await clientCase.check("send and on after close raise closed", () => {
        expect(outcome.sendAfterClose).toBeInstanceOf(ClosedError);
        expect(outcome.onAfterClose).toBeInstanceOf(ClosedError);
      });
      await clientCase.check("Firefox and WebKit raise capability_unavailable", () => {
        expect(outcome.firefoxRefused).toBeInstanceOf(CapabilityUnavailableError);
        expect(outcome.firefoxRefused).toMatchObject({
          code: "capability_unavailable",
          details: { kind: "firefox" },
        });
        expect(outcome.webkitRefused).toBeInstanceOf(CapabilityUnavailableError);
        expect(outcome.webkitRefused).toMatchObject({
          code: "capability_unavailable",
          details: { kind: "webkit" },
        });
      });
      await clientCase.check("no generated CDP types appear in public items", () =>
        expectNoGeneratedCdpTypes(),
      );
    },
  );

  test(
    "round-trips send/on/close and raises cdp_command_refused and capability_unavailable (daemon)",
    { tags: ["client_case/cdp-session-protocol-and-refusals", "daemon", ...COVERS_PROTOCOL] },
    async ({ testEnv, processes, clientCase }) => {
      const daemon = await startScriptedDaemon(
        testEnv,
        processes,
        "page/cdp-session-protocol-and-refusals-from-a-daemon.json",
        "socket",
      );
      const collie = await Collie.connect({ env: testEnv.env, engine: "daemon" });
      const outcome = await exerciseScriptedCdpSession(collie);
      const exit = await daemon.exit;

      await clientCase.check("the Daemon played its script through", () =>
        expect(exit).toMatchObject({ code: 0 }),
      );
      await clientCase.check("on delivers CDP event params as JSON and close ends delivery", () =>
        expect(outcome.events).toEqual([{ frame: { id: "F1", url: "https://example.test/one" } }]),
      );
      await clientCase.check("Target.closeTarget raises cdp_command_refused", () =>
        expect(outcome.refused).toBeInstanceOf(CDPCommandRefusedError),
      );
      await clientCase.check("Firefox and WebKit raise capability_unavailable", () => {
        expect(outcome.firefoxRefused).toBeInstanceOf(CapabilityUnavailableError);
        expect(outcome.webkitRefused).toBeInstanceOf(CapabilityUnavailableError);
      });
      await clientCase.check("no generated CDP types appear in public items", () =>
        expectNoGeneratedCdpTypes(),
      );
    },
  );
});

describe("CDPSession on a real Chromium Proving ground page", { tags: ["browser"] }, () => {
  test.override("provingGroundSeed", 1304);
  test.override("withBrowser", true);

  test(
    "round-trips raw CDP command and event, refuses Target.closeTarget, and ends events on close",
    { tags: ["client_case/cdp-session-on-a-page", "attached", ...COVERS_LIVE] },
    async ({ env, provingGround, clientCase }) => {
      const firstUrl = await taskStartUrl(provingGround, "catalog/1");
      const secondUrl = await taskStartUrl(provingGround, "catalog/2");

      await using collie = await Collie.connect({ env });
      const run = await collie.start();
      const page = await run.newPage();
      const cdp = await page.newCDPSession();

      await cdp.send("Emulation.setCPUThrottlingRate", { rate: 4 });
      const evalResult = await cdp.send("Runtime.evaluate", { expression: "20 + 22" });
      const metrics = await cdp.send("Page.getLayoutMetrics");

      const frameUrls: string[] = [];
      const { promise: navigated, resolve: onNavigated } = Promise.withResolvers<void>();
      cdp.on("Page.frameNavigated", (params) => {
        const frame = asObject(asObject(params)["frame"] ?? null);
        const url = frame["url"];
        if (typeof url === "string") {
          frameUrls.push(url);
          if (url === firstUrl) {
            onNavigated();
          }
        }
      });

      await cdp.send("Page.navigate", { url: firstUrl });
      await navigated;

      const refused = await failure(cdp.send("Target.closeTarget", { targetId: "TARGET-OTHER" }));

      await cdp.close();
      const countAtClose = frameUrls.length;
      const sendAfterClose = await failure(cdp.send("Emulation.setCPUThrottlingRate", { rate: 1 }));

      // Navigate again after closing the CDP session: no new events may be delivered.
      await page.goto(secondUrl);
      await run.finish();

      const evalInner = asObject(asObject(evalResult)["result"] ?? null);
      await clientCase.check("raw CDP commands round-trip as JSON values", () => {
        expect(evalInner["value"]).toBe(42);
        expect(asObject(metrics)["cssLayoutViewport"]).toBeDefined();
      });
      await clientCase.check("raw CDP event round-trips as JSON", () =>
        expect(frameUrls).toContain(firstUrl),
      );
      await clientCase.check("Target.closeTarget raises cdp_command_refused", () => {
        expect(refused).toBeInstanceOf(CDPCommandRefusedError);
        expect(refused).toMatchObject({
          code: "cdp_command_refused",
          group: "refused",
          details: { method: "Target.closeTarget" },
        });
      });
      await clientCase.check(
        "closing the CDP session ends its events and closes later calls",
        () => {
          expect(frameUrls.length).toBe(countAtClose);
          expect(frameUrls).not.toContain(secondUrl);
          expect(sendAfterClose).toBeInstanceOf(ClosedError);
        },
      );
      await clientCase.check("no generated CDP types appear in public items", () =>
        expectNoGeneratedCdpTypes(),
      );
    },
  );
});
