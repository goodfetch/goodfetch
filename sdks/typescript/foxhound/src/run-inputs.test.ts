// Unified Run-input preparation across `Foxhound.read`, `Foxhound.startBatch`,
// and `Foxhound.startCrawl` (Spec #5117 / #5126): verifies identical wire
// framing, `project` and `recording` / `recordPath` handling, fail-fast abort
// and timeout refusal ahead of recording I/O, and consistent once-per-process
// deprecated-Settings warnings fired during preparation before recording I/O
// or `startRun` submission.
import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer, type IncomingMessage } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { Duplex } from "node:stream";
import { setImmediate } from "node:timers/promises";
import { SettingInvalidError, type Recording } from "@goodfetch/collie-client";
import type { Transport } from "@goodfetch/collie-client/runtime";
import { describe, expect, test, vi } from "vitest";
import { Foxhound } from "./foxhound.ts";
import type { CrawlSettings } from "./generated/settings.ts";
import { Crawl, seed } from "./index.ts";
import { connectOver } from "./testing.ts";

interface RecordedRpc {
  readonly method: string;
  readonly params: unknown;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function createFoxhoundTransport(
  onCall?: (method: string, params: unknown) => { result: unknown } | { error: unknown },
): { readonly transport: Transport; readonly calls: RecordedRpc[] } {
  const enc = new TextEncoder();
  const dec = new TextDecoder();
  const calls: RecordedRpc[] = [];
  let ctrl: ReadableStreamDefaultController<Uint8Array> | undefined;
  let pending = "";
  const push = (frame: unknown): void => {
    ctrl?.enqueue(enc.encode(`${JSON.stringify(frame)}\n`));
  };

  const readable = new ReadableStream<Uint8Array>({
    start(controller) {
      ctrl = controller;
    },
  });
  const writable = new WritableStream<Uint8Array>({
    write(chunk) {
      pending += dec.decode(chunk, { stream: true });
      const lines = pending.split("\n");
      pending = lines.pop() ?? "";
      for (const raw of lines) {
        if (raw.trim().length === 0) continue;
        const msg: unknown = JSON.parse(raw);
        if (!isRecord(msg)) continue;
        const id = msg["id"];
        const method = typeof msg["method"] === "string" ? msg["method"] : "";
        const params = msg["params"];
        if (method === "hello") {
          push({
            jsonrpc: "2.0",
            id,
            result: {
              protocol_version: "0.1",
              product: "foxhound",
              product_version: "0.0.0",
              engine_instance: "01J0000000000000000000002",
              resolved_settings: [],
            },
          });
        } else if (method === "bye") {
          push({ jsonrpc: "2.0", id, result: {} });
          ctrl?.close();
        } else {
          calls.push({ method, params });
          const reply = onCall ? onCall(method, params) : defaultReply(method);
          push({ jsonrpc: "2.0", id, ...reply });
        }
      }
    },
    close() {
      ctrl?.close();
    },
    abort() {
      ctrl?.close();
    },
  });

  return { transport: { readable, writable }, calls };
}

function defaultReply(method: string): { result: unknown } {
  if (method === "crawl.read") {
    return {
      result: {
        run_id: "run-read",
        source_url: "https://example.test/a",
        final_url: "https://example.test/a",
        base_url: "https://example.test/a",
        status: 200,
        fetched_at: "2026-12-28T00:00:00Z",
        main_content: "found",
        markdown: "ok\n",
        seed: { kind: "added", id: "req-1", url: "https://example.test/a" },
      },
    };
  }
  if (method === "batch.start") {
    return {
      result: {
        run_id: "run-batch",
        run_epoch: 1,
        accepted_positions: 1,
        initial_upper_bound: 0,
        positions: [
          {
            position: 0,
            input_url: "https://example.test/a",
            correlation: { kind: "admitted", crawl_request_id: "req-1" },
          },
        ],
      },
    };
  }
  if (method === "crawl.start") {
    return {
      result: {
        run_id: "run-crawl",
        started_as: "new",
        lifecycle: "running",
        needs: "foxhound",
      },
    };
  }
  if (method === "run.finish" || method === "run.abort") {
    return {
      result: {
        run_id: "run-ended",
        lifecycle: "finished",
        verdict: "complete",
      },
    };
  }
  return { result: {} };
}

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

async function startFoxhoundWebSocket(
  onCall: (
    method: string,
    params: unknown,
    id: unknown,
    sendNotification: (method: string, params: unknown) => void,
  ) => { result: unknown } | { error: unknown },
): Promise<{
  readonly url: string;
  readonly calls: RecordedRpc[];
  readonly close: () => Promise<void>;
}> {
  const sockets = new Set<Duplex>();
  const calls: RecordedRpc[] = [];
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
    const sendNotification = (method: string, params: unknown): void => {
      socket.write(wsTextFrame(JSON.stringify({ jsonrpc: "2.0", method, params })));
    };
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
        if (!isRecord(parsed) || !("id" in parsed)) continue;
        const id = parsed["id"];
        const method = typeof parsed["method"] === "string" ? parsed["method"] : "";
        const params = parsed["params"];
        if (method === "hello") {
          socket.write(
            wsTextFrame(
              JSON.stringify({
                jsonrpc: "2.0",
                id,
                result: {
                  protocol_version: "0.1",
                  product: "foxhound",
                  product_version: "0.0.0",
                  engine_instance: "run-inputs-ws-test",
                  resolved_settings: [],
                },
              }),
            ),
          );
        } else if (method === "bye") {
          socket.write(wsTextFrame(JSON.stringify({ jsonrpc: "2.0", id, result: {} })));
        } else {
          calls.push({ method, params });
          const reply = onCall(method, params, id, sendNotification);
          socket.write(wsTextFrame(JSON.stringify({ jsonrpc: "2.0", id, ...reply })));
        }
      }
    });
  });

  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", () => resolve()));
  const address = server.address();
  const port = typeof address === "object" && address !== null ? address.port : 0;
  return {
    url: `ws://127.0.0.1:${port}`,
    calls,
    close: async () => {
      for (const s of sockets) s.destroy();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    },
  };
}

async function deprecationsDuring(act: () => Promise<void>): Promise<string[][]> {
  const warnings: Error[] = [];
  const listen = (warning: Error): void => {
    warnings.push(warning);
  };
  process.on("warning", listen);
  try {
    await act();
    await setImmediate();
  } finally {
    process.off("warning", listen);
  }
  return warnings
    .filter((warning) => "code" in warning && warning.code === "GOODFETCH_DEPRECATED")
    .map((warning) => [warning.name, warning.message]);
}

function makeSimpleCrawl(): { readonly crawl: Crawl; readonly page: ReturnType<Crawl["label"]> } {
  const crawl = new Crawl();
  const page = crawl.label("page");
  crawl.handle(page, async () => undefined);
  return { crawl, page };
}

describe("Foxhound shared Run-input preparation", () => {
  test("read, startBatch, and startCrawl frame identical Run-level inputs including timeouts, limits, tags, settings, and recordings", async () => {
    const dir = mkdtempSync(join(tmpdir(), "goodfetch-run-inputs-ts-"));
    try {
      const replayFile = join(dir, "fixture.gfrec");
      writeFileSync(replayFile, "recorded-payload");
      const recording: Recording = { mode: "replay", path: replayFile };
      const tags = ["alpha", "beta"];
      const common = {
        runId: "run-shared-1",
        tags,
        limits: {
          requests: 12,
          paidFetches: 3,
          price: { paidFetches: { amount: "1.25", currency: "USD" } },
        },
        timeout: 4500,
        settings: {
          fetch: { tier: "http" as const },
          crawl: { maxDepth: 2 },
        },
        recording,
      };

      const fake = createFoxhoundTransport();
      const foxhound = await connectOver(fake.transport);
      try {
        await foxhound.read("https://example.test/a", common);

        const batch = await foxhound.startBatch([{ url: "https://example.test/a" }], {
          ...common,
          checkpoint: "/checkpoints/batch.sqlite",
          detached: true,
        });
        await batch.close();

        const crawlRun = await foxhound.startCrawl(
          { extraction: { formats: { markdown: true } } },
          {
            ...common,
            seeds: [{ url: "https://example.test/a", label: "page" }],
            checkpoint: "/checkpoints/crawl.sqlite",
            detached: true,
          },
        );
        await crawlRun.close();

        // Also check omitted vs null timeout and empty limits omission across all three.
        await foxhound.read("https://example.test/a", { limits: {}, timeout: null });
        const batchNoTimeout = await foxhound.startBatch([{ url: "https://example.test/a" }], {
          limits: {},
          timeout: null,
        });
        await batchNoTimeout.close();
        const simpleNoTimeout = makeSimpleCrawl();
        const crawlNoTimeout = await foxhound.startCrawl(simpleNoTimeout.crawl, {
          seeds: [seed("https://example.test/a", simpleNoTimeout.page)],
          limits: {},
          timeout: null,
        });
        await crawlNoTimeout.close();

        await foxhound.read("https://example.test/a", {});
        const batchOmitted = await foxhound.startBatch([{ url: "https://example.test/a" }], {});
        await batchOmitted.close();
        const simpleOmitted = makeSimpleCrawl();
        const crawlOmitted = await foxhound.startCrawl(simpleOmitted.crawl, {
          seeds: [seed("https://example.test/a", simpleOmitted.page)],
        });
        await crawlOmitted.close();
      } finally {
        await foxhound.close();
      }

      const startCalls = fake.calls.filter(
        (c) =>
          c.method === "crawl.read" || c.method === "batch.start" || c.method === "crawl.start",
      );
      expect(startCalls).toHaveLength(9);

      const expectedCommon = {
        run_id: "run-shared-1",
        tags: ["alpha", "beta"],
        limits: [
          { usage_kind: "requests", amount: 12 },
          { usage_kind: "paid_fetch", amount: 3 },
          { usage_kind: "paid_fetch", currency: "USD", amount: 1_250_000 },
        ],
        timeout: 4500,
        settings: {
          fetch: { tier: "http" },
          crawl: { max_depth: 2 },
        },
        recording: { mode: "replay", path: replayFile },
        recording_bytes: Buffer.from("recorded-payload").toString("base64"),
      };

      expect(startCalls[0]?.params).toMatchObject(expectedCommon);
      expect(startCalls[0]?.params).not.toHaveProperty("checkpoint");
      expect(startCalls[0]?.params).not.toHaveProperty("detached");

      expect(startCalls[1]?.params).toMatchObject({
        ...expectedCommon,
        checkpoint: "/checkpoints/batch.sqlite",
        detached: true,
      });
      expect(startCalls[2]?.params).toMatchObject({
        ...expectedCommon,
        checkpoint: "/checkpoints/crawl.sqlite",
        detached: true,
      });

      // Null timeout preserved and empty limits omitted on all three.
      for (const index of [3, 4, 5]) {
        const params = startCalls[index]?.params;
        expect(params).toMatchObject({ timeout: null });
        expect(params).not.toHaveProperty("limits");
      }

      // Omitted timeout omitted on all three.
      for (const index of [6, 7, 8]) {
        const params = startCalls[index]?.params;
        expect(params).not.toHaveProperty("timeout");
        expect(params).not.toHaveProperty("detached");
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("propagates project configuration and derives recordPath for recording.save_as on BatchRun and CrawlRun", async () => {
    const dir = mkdtempSync(join(tmpdir(), "goodfetch-run-inputs-proj-"));
    const projectFile = join(dir, "goodfetch.toml");
    writeFileSync(projectFile, 'version = "0.1"\n\n[settings.fetch]\ntier = "http"\n');
    const batchRecord = join(dir, "batch.gfrec");
    const crawlRecord = join(dir, "crawl.gfrec");

    const ws = await startFoxhoundWebSocket((method, params, id, sendNotification) => {
      if (method === "recording.save_as") {
        const runId = isRecord(params) ? params["run_id"] : "unknown";
        const content = `saved:${String(runId)}`;
        sendNotification("$/chunk", {
          id,
          data: Buffer.from(content).toString("base64"),
        });
        return {
          result: {
            written: false,
            size: Buffer.from(content).length,
            sha256: createHash("sha256").update(content).digest("hex"),
          },
        };
      }
      return defaultReply(method);
    });

    try {
      const foxhound = await Foxhound.connect({
        env: {},
        engine: { url: ws.url, token: "test-token" },
        project: projectFile,
      });
      try {
        await foxhound.read("https://example.test/a");

        const batch = await foxhound.startBatch([{ url: "https://example.test/a" }], {
          recording: { mode: "record", path: batchRecord },
        });
        await batch.finish();

        const crawlRun = await foxhound.startCrawl(
          { extraction: { formats: { markdown: true } } },
          {
            seeds: [{ url: "https://example.test/a", label: "page" }],
            recording: { mode: "record", path: crawlRecord },
          },
        );
        await crawlRun.finish();
      } finally {
        await foxhound.close();
      }

      const startCalls = ws.calls.filter(
        (c) =>
          c.method === "crawl.read" || c.method === "batch.start" || c.method === "crawl.start",
      );
      expect(startCalls).toHaveLength(3);
      for (const call of startCalls) {
        expect(call.params).toMatchObject({
          project: { path: projectFile, settings: { fetch: { tier: "http" } } },
        });
      }

      const saveCalls = ws.calls.filter((c) => c.method === "recording.save_as");
      expect(saveCalls).toHaveLength(2);
      expect(readFileSync(batchRecord, "utf8")).toBe("saved:run-batch");
      expect(readFileSync(crawlRecord, "utf8")).toBe("saved:run-crawl");
    } finally {
      await ws.close();
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("aborted signal and invalid zero/negative timeouts fail before prepareRecording or JSON-RPC send on all three entry points", async () => {
    const missingRecording: Recording = {
      mode: "replay",
      path: "/nonexistent/goodfetch-missing-recording.gfrec",
    };
    const fake = createFoxhoundTransport();
    const foxhound = await connectOver(fake.transport);
    try {
      const aborted = new AbortController();
      aborted.abort(new Error("already aborted"));

      await expect(
        foxhound.read("https://example.test/a", {
          signal: aborted.signal,
          recording: missingRecording,
        }),
      ).rejects.toThrow("already aborted");
      await expect(
        foxhound.startBatch([{ url: "https://example.test/a" }], {
          signal: aborted.signal,
          recording: missingRecording,
        }),
      ).rejects.toThrow("already aborted");
      const simpleAbort = makeSimpleCrawl();
      await expect(
        foxhound.startCrawl(simpleAbort.crawl, {
          seeds: [seed("https://example.test/a", simpleAbort.page)],
          signal: aborted.signal,
          recording: missingRecording,
        }),
      ).rejects.toThrow("already aborted");

      for (const badTimeout of [0, -1, 1.5]) {
        await expect(
          foxhound.read("https://example.test/a", {
            timeout: badTimeout,
            recording: missingRecording,
          }),
        ).rejects.toBeInstanceOf(SettingInvalidError);
        await expect(
          foxhound.startBatch([{ url: "https://example.test/a" }], {
            timeout: badTimeout,
            recording: missingRecording,
          }),
        ).rejects.toBeInstanceOf(SettingInvalidError);
        const simpleBad = makeSimpleCrawl();
        await expect(
          foxhound.startCrawl(simpleBad.crawl, {
            seeds: [seed("https://example.test/a", simpleBad.page)],
            timeout: badTimeout,
            recording: missingRecording,
          }),
        ).rejects.toBeInstanceOf(SettingInvalidError);
      }

      expect(fake.calls).toHaveLength(0);
    } finally {
      await foxhound.close();
    }
  });

  for (const entry of ["read", "startBatch", "startCrawl"] as const) {
    test(`${entry} emits deprecated-Settings warning during preparation ahead of prepareRecording and transport send (fresh module state)`, async () => {
      vi.resetModules();
      const freshTesting = await import("./testing.ts");
      const freshIndex = await import("./index.ts");
      const missingRecording: Recording = {
        mode: "replay",
        path: "/nonexistent/goodfetch-missing-recording.gfrec",
      };
      // Raw snake_case deprecated setting exercises `warnDeprecatedSettings`
      // directly during preparation (beyond `settingsOnWire`'s camelCase pass).
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- deliberately passes raw wire spelling to verify `warnDeprecatedSettings` runs before `prepareRecording`.
      const rawDeprecated = { sample: { echo_repeats: 3 } } as unknown as CrawlSettings;

      const fake = createFoxhoundTransport();
      const foxhound = await freshTesting.connectOver(fake.transport);
      try {
        let caught: unknown;
        const shown = await deprecationsDuring(async () => {
          try {
            if (entry === "read") {
              await foxhound.read("https://example.test/a", {
                settings: rawDeprecated,
                recording: missingRecording,
              });
            } else if (entry === "startBatch") {
              await foxhound.startBatch([{ url: "https://example.test/a" }], {
                settings: rawDeprecated,
                recording: missingRecording,
              });
            } else {
              const crawl = new freshIndex.Crawl();
              const page = crawl.label("page");
              crawl.handle(page, async () => undefined);
              await foxhound.startCrawl(crawl, {
                seeds: [freshIndex.seed("https://example.test/a", page)],
                settings: rawDeprecated,
                recording: missingRecording,
              });
            }
          } catch (error) {
            caught = error;
          }
        });

        expect(caught).toBeInstanceOf(freshIndex.RecordingInvalidError);
        expect(fake.calls).toHaveLength(0);
        expect(shown).toEqual([
          [
            "DeprecationWarning",
            "The setting `sample.echo_repeats` is deprecated. Since 0.1, removed no earlier than 1.0: A sample setting, which the real catalog replaces.",
          ],
        ]);
      } finally {
        await foxhound.close();
      }
    });
  }

  test("camelCase deprecated setting warns once per process across read, startBatch, and startCrawl in fresh module state", async () => {
    vi.resetModules();
    const freshTesting = await import("./testing.ts");
    const fake = createFoxhoundTransport();
    const foxhound = await freshTesting.connectOver(fake.transport);
    // oxlint-disable-next-line typescript/no-deprecated -- verifies once-per-process deprecation warning across all three Foxhound Run-opening entry points.
    const deprecatedSettings: CrawlSettings = { sample: { echoRepeats: 3 } };
    try {
      const shown = await deprecationsDuring(async () => {
        await foxhound.read("https://example.test/a", { settings: deprecatedSettings });
        const batch = await foxhound.startBatch([{ url: "https://example.test/a" }], {
          settings: deprecatedSettings,
        });
        await batch.close();
        const crawlRun = await foxhound.startCrawl(
          { extraction: { formats: { markdown: true } } },
          {
            seeds: [{ url: "https://example.test/a", label: "page" }],
            settings: deprecatedSettings,
          },
        );
        await crawlRun.close();
      });

      expect(shown).toEqual([
        [
          "DeprecationWarning",
          "The setting `sample.echo_repeats` is deprecated. Since 0.1, removed no earlier than 1.0: A sample setting, which the real catalog replaces.",
        ],
      ]);
    } finally {
      await foxhound.close();
    }
  });
});
