// Foxhound's Connection on the Scripted engine (ADR 0069): each test plays a
// script of the shared corpus over the in-memory transport, as an Attached
// engine's stdio would carry it. The script fails the test on a message it
// does not expect, `hello` included, and on a step left unused.
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { createServer, type IncomingMessage } from "node:http";
import type { Duplex } from "node:stream";
import { pathToFileURL } from "node:url";
import { playScript, test } from "@goodfetch/test-support";
import { Collie } from "@goodfetch/collie";
import { connectOver as connectOverCollie } from "@goodfetch/collie/testing";
import * as client from "@goodfetch/collie-client";
import { describe, expect } from "vitest";
import { processHandlers } from "../tests/process-handlers.ts";
import { startAndFinish } from "../tests/programs/tracer.ts";
import { Foxhound } from "./foxhound.ts";
import * as foxhoundPackage from "./index.ts";
import { connectOver } from "./testing.ts";

/** The error `promise` rejects with. */
async function failure(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  throw new Error("the call succeeded");
}

/** The error `Foxhound.connect()` fails with when `env` is its environment map. */
function connectFailure(env: Readonly<Record<string, string>>): Promise<unknown> {
  // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078), not a browser's.
  return failure(Foxhound.connect({ env }));
}

/** The members a class's values and the class itself carry, its constructor left out. */
function members(type: { readonly prototype: object }): string[] {
  return [
    ...Reflect.ownKeys(type.prototype).filter((key) => key !== "constructor"),
    ...Reflect.ownKeys(type).filter(
      (key) => !["length", "name", "prototype"].includes(String(key)),
    ),
  ]
    .map(String)
    .toSorted();
}

describe("a Foxhound Connection", () => {
  test(
    "fails connect() when a Collie engine answers, with the engine's details and fix, before any other call",
    { tags: ["story:11-1005", "error:not_in_product"] },
    async () => {
      const played = playScript("connect/foxhound-refused-by-collie.json");

      const error = await failure(connectOver(played.transport));

      expect(error).toBeInstanceOf(client.NotInProductError);
      expect(error).toMatchObject({
        code: "not_in_product",
        group: "unavailable",
        retryable: false,
        fix: "Connect to a Foxhound engine, or run with Foxhound, which contains everything Collie does (`npm install @goodfetch/foxhound`).",
        details: {
          needs: "foxhound",
          product: "collie",
          product_version: "0.0.0",
          install: "npm install @goodfetch/foxhound",
        },
      });
      expect(played.done()).toEqual({ kind: "closed" });
    },
  );

  test(
    "has finished hello, naming Foxhound, once connect() returns",
    { tags: ["story:11-1002"] },
    async () => {
      const played = playScript("connect/foxhound-accepted.json");

      const foxhound = await connectOver(played.transport);
      const engine = foxhound.engine();
      await foxhound.close();

      expect(engine).toEqual({
        kind: "attached",
        product: "foxhound",
        version: "0.0.0",
        protocolVersion: "0.1",
        projectFile: null,
        home: null,
        enginePath: null,
        url: null,
        fallback: null,
      });
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "runs beside another Connection in the same process, installing no handler in it",
    { tags: ["story:11-1002"] },
    async () => {
      const before = processHandlers();
      const scripts = ["first", "second"].map(() =>
        playScript("run/foxhound-started-and-finished.json"),
      );

      const traced = await Promise.all(
        scripts.map(async (played) => {
          const foxhound = await connectOver(played.transport);
          const whileOpen = processHandlers();
          return { ...(await startAndFinish(foxhound)), whileOpen };
        }),
      );

      expect(traced.map(({ report }) => report.lifecycle)).toEqual(["finished", "finished"]);
      expect(scripts.map((played) => played.done().kind)).toEqual(["finished", "finished"]);
      expect([...traced.map(({ whileOpen }) => whileOpen), processHandlers()]).toEqual([
        before,
        before,
        before,
      ]);
    },
  );

  test(
    "sends its Connection's settings in hello, Foxhound's keys in the wire's spelling",
    { tags: ["story:11-70"] },
    async () => {
      const played = playScript("connect/foxhound-connection-settings.json");

      const foxhound = await connectOver(played.transport, {
        settings: { timeout: { run: 60_000 }, crawl: { maxDepth: 3, handler: { concurrency: 2 } } },
      });
      await foxhound.close();

      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test("connects again after a close", { tags: ["story:11-1002"] }, async () => {
    const first = playScript("connect/foxhound-accepted.json");
    await (await connectOver(first.transport)).close();
    const second = playScript("run/foxhound-started-and-finished.json");

    const traced = await startAndFinish(await connectOver(second.transport));

    expect(traced.report.lifecycle).toBe("finished");
    expect([first.done(), second.done()]).toEqual([{ kind: "finished" }, { kind: "finished" }]);
  });

  test(
    "carries every member of a Collie Connection under the same name",
    { tags: ["story:11-1003"] },
    () => {
      expect(members(Foxhound)).toEqual(expect.arrayContaining(members(Collie)));
    },
  );

  test(
    "raises the class of a code only Foxhound carries, which the client package's group class catches",
    { tags: ["story:11-1004"] },
    async () => {
      const played = playScript("run/foxhound-start-failed-with-a-foxhound-code.json");
      const foxhound = await connectOver(played.transport);

      const error = await failure(foxhound.start());
      await foxhound.close();

      expect(error).toBeInstanceOf(foxhoundPackage.ClientGoneError);
      expect(error).toBeInstanceOf(client.UnavailableError);
      expect(error).toMatchObject({ code: "client_gone", group: "unavailable", retryable: true });
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "hands out the client package's own values and error classes, which its package re-exports",
    { tags: ["story:11-1004"] },
    async () => {
      const played = playScript("run/foxhound-started-and-finished.json");
      const foxhound = await connectOver(played.transport);
      const run = await foxhound.start();
      await run.finish();
      await foxhound.close();

      const closed = await failure(foxhound.start());

      expect({
        run: run instanceof client.Run,
        closed: closed instanceof client.ClosedError,
        reexported: [
          foxhoundPackage.Run === client.Run,
          foxhoundPackage.ClosedError === client.ClosedError,
          foxhoundPackage.NotInProductError === client.NotInProductError,
        ],
      }).toEqual({ run: true, closed: true, reexported: [true, true, true] });
    },
  );
});

/** The members both Products' Connections share, as `tests/connection.test-d.ts` lists `Connection`'s. */
const connectionMembers = [
  "close",
  "engine",
  "start",
  Symbol.asyncDispose,
] as const satisfies readonly (keyof client.Connection)[];

describe("a helper typed for Connection", () => {
  test.for([
    { product: "Foxhound", type: Foxhound },
    { product: "Collie", type: Collie },
  ] as const)(
    "finds each of the members both Products share on $product's Connection",
    { tags: ["story:11-179"] },
    ({ type }) => {
      expect(members(type)).toEqual(expect.arrayContaining(connectionMembers.map(String)));
    },
  );

  test.for([
    {
      product: "Foxhound",
      script: "run/foxhound-started-and-finished.json",
      open: connectOver,
    },
    { product: "Collie", script: "run/started-and-finished.json", open: connectOverCollie },
  ] as const)(
    "takes $product's Connection, and a client package's class catches its error",
    { tags: ["story:11-179", "story:11-1003", "story:11-1004"] },
    async ({ script, open }) => {
      const played = playScript(script);
      const connection: client.Connection = await open(played.transport);

      const traced = await startAndFinish(connection);
      const closed = await failure(connection.start());

      expect(traced).toMatchObject({
        startedAs: "new",
        runId: "01ke6p4ym0j8x3v5wq2rtbn7hc",
        report: { lifecycle: "finished", verdict: "verified", completeness: "complete" },
      });
      expect(closed).toBeInstanceOf(client.ClosedError);
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );
});

describe("Foxhound.connect()", () => {
  test(
    "reads only Foxhound's engine-path variable, never Collie's",
    { tags: ["story:11-1007"] },
    async () => {
      const error = await connectFailure({ GOODFETCH_COLLIE_ENGINE_PATH: process.execPath });

      const platformPackage = `@goodfetch/foxhound-${process.platform}-${process.arch}`;
      expect(error).toMatchObject({
        code: "engine_not_found",
        details: { package: platformPackage },
        fix: `Install @goodfetch/foxhound with its optional dependencies, which hold its engine in ${platformPackage}, or set GOODFETCH_FOXHOUND_ENGINE_PATH to Foxhound's executable.`,
      });
    },
  );

  test(
    "starts the executable its engine-path variable names, and names the variable when it is none",
    { tags: ["story:11-1007", "error:engine_not_found"] },
    async () => {
      const path = "/nonexistent/goodfetch-foxhound";

      const error = await connectFailure({ GOODFETCH_FOXHOUND_ENGINE_PATH: path });

      expect(error).toMatchObject({
        code: "engine_not_found",
        group: "unavailable",
        details: { path },
        fix: `GOODFETCH_FOXHOUND_ENGINE_PATH names ${path}, which is no executable file: point it at Foxhound's executable, goodfetch-foxhound, or leave it unset to use the one @goodfetch/foxhound installed.`,
      });
    },
  );

  test(
    "fails when its engine-path variable is set but empty, naming the variable",
    { tags: ["story:11-1007", "error:setting_invalid"] },
    async () => {
      const error = await connectFailure({ GOODFETCH_FOXHOUND_ENGINE_PATH: "" });

      expect(error).toMatchObject({
        code: "setting_invalid",
        group: "program",
        details: { key: "GOODFETCH_FOXHOUND_ENGINE_PATH" },
      });
    },
  );
});

/** Encodes a single unmasked RFC 6455 text frame from server to client. */
function wsTextFrame(text: string): Buffer {
  const payload = Buffer.from(text, "utf8");
  if (payload.length < 126) {
    return Buffer.concat([Buffer.from([0x81, payload.length]), payload]);
  }
  const header = Buffer.alloc(4);
  header[0] = 0x81;
  header[1] = 126;
  header.writeUInt16BE(payload.length, 2);
  return Buffer.concat([header, payload]);
}

/** Decodes the next client RFC 6455 frame when complete in `buf`, returning it and the remaining bytes. */
function decodeClientFrame(
  buf: Buffer,
): { readonly opcode: number; readonly payload: Buffer; readonly rest: Buffer } | undefined {
  if (buf.length < 2) return undefined;
  const opcode = (buf[0] ?? 0) & 0x0f;
  const masked = (buf[1] ?? 0) & 0x80;
  let len = (buf[1] ?? 0) & 0x7f;
  let offset = 2;
  if (len === 126) {
    if (buf.length < 4) return undefined;
    len = buf.readUInt16BE(2);
    offset = 4;
  } else if (len === 127) {
    if (buf.length < 10) return undefined;
    len = Number(buf.readBigUInt64BE(2));
    offset = 10;
  }
  const maskLen = masked !== 0 ? 4 : 0;
  if (buf.length < offset + maskLen + len) return undefined;
  const payload = Buffer.alloc(len);
  for (let i = 0; i < len; i += 1) {
    const byte = buf[offset + maskLen + i] ?? 0;
    payload[i] = masked !== 0 ? byte ^ (buf[offset + (i % 4)] ?? 0) : byte;
  }
  return { opcode, payload, rest: buf.subarray(offset + maskLen + len) };
}

/** Starts a minimal loopback WebSocket server that answers Foxhound's `hello` handshake and close. */
async function startHelloWebSocket(): Promise<{
  readonly url: string;
  readonly close: () => Promise<void>;
}> {
  const sockets = new Set<Duplex>();
  const server = createServer();
  server.on("upgrade", (req: IncomingMessage, socket: Duplex) => {
    sockets.add(socket);
    socket.on("close", () => sockets.delete(socket));
    const key = req.headers["sec-websocket-key"] ?? "";
    const accept = createHash("sha1")
      .update(`${key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`)
      .digest("base64");
    socket.write(
      [
        "HTTP/1.1 101 Switching Protocols",
        "Upgrade: websocket",
        "Connection: Upgrade",
        `Sec-WebSocket-Accept: ${accept}`,
        "Sec-WebSocket-Protocol: goodfetch.v0",
        "",
        "",
      ].join("\r\n"),
    );
    let buffered: Buffer = Buffer.alloc(0);
    socket.on("data", (chunk: Buffer) => {
      buffered = Buffer.concat([buffered, chunk]);
      for (;;) {
        const frame = decodeClientFrame(buffered);
        if (frame === undefined) return;
        buffered = frame.rest;
        if (frame.opcode === 0x8) {
          socket.end(Buffer.from([0x88, 0x00]));
          return;
        }
        if (frame.opcode !== 0x1) continue;
        const parsed: unknown = JSON.parse(frame.payload.toString("utf8"));
        if (typeof parsed !== "object" || parsed === null || !("id" in parsed)) continue;
        const method = "method" in parsed && typeof parsed.method === "string" ? parsed.method : "";
        const result =
          method === "hello"
            ? {
                protocol_version: "0.1",
                product: "foxhound",
                product_version: "0.0.0",
                engine_instance: "edge-isolation-test",
              }
            : {};
        socket.write(wsTextFrame(JSON.stringify({ jsonrpc: "2.0", id: parsed.id, result })));
      }
    });
  });

  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", () => resolve()));
  const address = server.address();
  const port = typeof address === "object" && address !== null ? address.port : 0;
  return {
    url: `ws://127.0.0.1:${port}`,
    close: async () => {
      for (const s of sockets) s.destroy();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    },
  };
}

describe("Foxhound on edge runtimes", { tags: ["story:13-43"] }, () => {
  for (const envCase of [
    { id: "vercel_functions" as const, env: { VERCEL: "1" } },
    { id: "deno_deploy" as const, env: { DENO_DEPLOYMENT_ID: "dep-1" } },
  ]) {
    test(`on ${envCase.id}: refuses fetchBackends, sinks (even alongside empty fetchBackends), and local/auto engine without GOODFETCH_URL`, async () => {
      const remote = { url: "ws://127.0.0.1:1", token: "unused-token" };

      const fetchErr = await failure(
        // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078), not a browser's.
        Foxhound.connect({
          engine: remote,
          env: envCase.env,
          project: null,
          fetchBackends: {
            own: async () => ({ status: 200, headers: {}, body: new Uint8Array() }),
          },
        }),
      );
      expect(fetchErr).toBeInstanceOf(client.EdgeHandlersUnsupportedError);
      expect(fetchErr).toMatchObject({
        code: "edge_handlers_unsupported",
        operation: "connect",
        message: expect.stringContaining("fetchBackends"),
        details: { handler_kind: "plugin", runtime: envCase.id, operation: "connect" },
      });

      const sinkErr = await failure(
        // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078), not a browser's.
        Foxhound.connect({
          engine: remote,
          env: envCase.env,
          project: null,
          fetchBackends: {},
          sinks: { own: async () => {} },
        }),
      );
      expect(sinkErr).toBeInstanceOf(client.EdgeHandlersUnsupportedError);
      expect(sinkErr).toMatchObject({
        code: "edge_handlers_unsupported",
        operation: "connect",
        message: expect.stringContaining("sinks"),
        details: { handler_kind: "plugin", runtime: envCase.id, operation: "connect" },
      });

      for (const choice of ["attached", "daemon", "auto", undefined] as const) {
        const expectedKind = choice ?? "auto";
        const engineErr = await failure(
          // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078), not a browser's.
          Foxhound.connect({
            ...(choice === undefined ? {} : { engine: choice }),
            env: envCase.env,
            project: null,
          }),
        );
        expect(engineErr).toBeInstanceOf(client.CapabilityUnavailableError);
        expect(engineErr).toMatchObject({
          code: "capability_unavailable",
          operation: "connect",
          details: { key: "engine", layer: "run", kind: expectedKind, runtime: envCase.id },
        });
      }
    });
  }

  test("does not treat VERCEL=0 or VERCEL=false as an edge runtime", async () => {
    for (const vercel of ["0", "false"]) {
      const error = await connectFailure({ VERCEL: vercel });
      expect(error).toBeInstanceOf(client.EngineNotFoundError);
    }
  });

  test("honors held non-edge isolation on Foxhound.connect({ env: {} }) while direct refuseHandlersOnEdge detects process.env.VERCEL=1", async () => {
    const server = await startHelloWebSocket();
    try {
      const foxhoundUrl = pathToFileURL(new URL("./index.ts", import.meta.url).pathname).href;
      const runtimeUrl = pathToFileURL(
        new URL("../../collie-client/src/runtime.ts", import.meta.url).pathname,
      ).href;
      const script = `
        globalThis.Deno = { env: { get: (k) => (k === "DENO_DEPLOYMENT_ID" ? "dep-1" : undefined) } };
        const { Crawl, Foxhound, LabelUnhandledError, EdgeHandlersUnsupportedError, seed } = await import(${JSON.stringify(foxhoundUrl)});
        const { refuseHandlersOnEdge } = await import(${JSON.stringify(runtimeUrl)});

        let directCode = null;
        let directRuntime = null;
        try {
          refuseHandlersOnEdge({
            operation: "crawl.start",
            names: { "crawl.start": "crawl.start" },
            handlerKind: "crawl_handler",
            handlers: "the crawl's handlers",
          });
        } catch (err) {
          if (err instanceof EdgeHandlersUnsupportedError) {
            directCode = err.code;
            directRuntime = err.details.runtime;
          }
        }

        const fh = await Foxhound.connect({
          env: {},
          engine: { url: ${JSON.stringify(server.url)}, token: "tok" },
          project: null,
        });
        const crawl = new Crawl();
        const page = crawl.label("page");
        let startCode = null;
        let startIsLabelUnhandled = false;
        try {
          await fh.startCrawl(crawl, { seeds: [seed("https://example.com/", page)] });
        } catch (err) {
          startCode = err && typeof err === "object" && "code" in err ? err.code : String(err);
          startIsLabelUnhandled = err instanceof LabelUnhandledError;
        } finally {
          await fh.close();
        }
        process.stdout.write(JSON.stringify({ directCode, directRuntime, startCode, startIsLabelUnhandled }));
      `;

      const child = spawn(
        process.execPath,
        ["--no-warnings", "--input-type=module", "-e", script],
        {
          env: { ...process.env, VERCEL: "1" },
        },
      );
      const stdout: Buffer[] = [];
      const stderr: Buffer[] = [];
      child.stdout.on("data", (chunk: Buffer) => stdout.push(chunk));
      child.stderr.on("data", (chunk: Buffer) => stderr.push(chunk));
      const exitCode = await new Promise<number | null>((resolve) =>
        child.on("close", (code) => resolve(code)),
      );

      expect({ exitCode, stderr: Buffer.concat(stderr).toString() }).toEqual({
        exitCode: 0,
        stderr: "",
      });
      expect(JSON.parse(Buffer.concat(stdout).toString())).toEqual({
        directCode: "edge_handlers_unsupported",
        directRuntime: "vercel_functions",
        startCode: "label_unhandled",
        startIsLabelUnhandled: true,
      });
    } finally {
      await server.close();
    }
  });
});
