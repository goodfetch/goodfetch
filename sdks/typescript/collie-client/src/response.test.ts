// Remote bodies stream under credit limits. Local bodies read from the handle's path.
// See ADRs 0024, 0055, 0085, 0118 and 0119.
import { createHash } from "node:crypto";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { type InMemoryTransport, playScript } from "@goodfetch/test-support";
import { afterEach, assert, beforeEach, describe, expect, onTestFinished, test } from "vitest";
import { type PlayedEngine, playedEngine } from "../tests/helpers/played-engine.ts";
import { startWsPeer } from "../tests/helpers/ws-peer.ts";
import type { CallOptions } from "./caller.ts";
import { ClientConnection } from "./client-connection.ts";
import { isRecord } from "./framing.ts";
import {
  BodyNotFoundError,
  BodyUnavailableError,
  DeadlineExceededError,
  ResponseNotJSONError,
  RunMovedError,
  collieErrorClasses,
  collieOperationNames,
} from "./generated/index.ts";
import type { CollieOperationTypes } from "./generated/operations.ts";
import type * as types from "./generated/types.ts";
import type { HandleHost, RunCopyConnection } from "./handle.ts";
import { Response } from "./response.ts";

interface RecordedCall {
  readonly operation: string;
  readonly params: unknown;
  readonly options: CallOptions;
}

let folder: string;

beforeEach(async () => {
  folder = await mkdtemp(join(tmpdir(), "response-"));
});

afterEach(async () => {
  await rm(folder, { recursive: true, force: true });
});

function fakeHost(
  pageId: types.PageId,
  calls: RecordedCall[],
  handle: types.BodyHandle,
  connection: RunCopyConnection = {
    engine: () => ({ kind: "attached" }),
    stream: () => {
      throw new Error("unexpected stream");
    },
  },
): HandleHost<types.PageId, CollieOperationTypes> {
  const answers: Partial<{
    [Name in keyof CollieOperationTypes]: CollieOperationTypes[Name]["result"];
  }> = {
    "response.body": handle,
  };
  return {
    id: pageId,
    connection,
    child: () => {
      throw new Error("unexpected child");
    },
    call: async (operation, params, options) => {
      calls.push({ operation, params, options });
      const answer = answers[operation];
      if (answer === undefined) {
        throw new Error(`unexpected operation: ${operation}`);
      }
      return answer;
    },
    raw: async () => {
      throw new Error("unexpected raw");
    },
    close: async () => {},
    listen: () => {
      throw new Error("unexpected listen");
    },
    listenPublished: () => {
      throw new Error("unexpected listenPublished");
    },
  };
}

function pageResponse(overrides: Partial<types.PageResponse> = {}): types.PageResponse {
  return {
    url: "https://example.test/doc",
    status: 200,
    statusText: "OK",
    headers: { "content-type": "text/html; charset=utf-8" },
    requestId: "req-1",
    fromServiceWorker: false,
    ...overrides,
  };
}

async function bodyHandle(bytes: Uint8Array, encoding: string): Promise<types.BodyHandle> {
  const path = join(folder, "body.bin");
  await writeFile(path, bytes);
  return {
    runId: "run-1",
    body: "0".repeat(64),
    path,
    size: bytes.byteLength,
    encoding,
  };
}

async function failure(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  throw new Error("expected promise to reject");
}

function connectRemote(transport: InMemoryTransport, timeout?: number): Promise<ClientConnection> {
  return ClientConnection.open({
    transport,
    needs: "collie",
    errorClasses: collieErrorClasses,
    operationNames: collieOperationNames,
    timeout,
    reached: { kind: "remote", home: null, url: "ws://127.0.0.1:7900" },
  });
}

async function scriptedRemote(script: string): Promise<ClientConnection> {
  const played = playScript(script);
  const connection = await connectRemote(played.transport);
  onTestFinished(async () => {
    await connection.close();
    expect(played.done()).toEqual({ kind: "finished" });
  });
  return connection;
}

async function openRemote(
  options: {
    readonly timeouts?: readonly Readonly<Record<string, unknown>>[] | undefined;
    readonly timeout?: number | undefined;
  } = {},
): Promise<{
  readonly engine: PlayedEngine;
  readonly connection: ClientConnection;
}> {
  const engine = playedEngine();
  const opening = connectRemote(engine.transport, options.timeout);
  const hello = await engine.next();
  engine.send({
    id: hello["id"],
    result: {
      protocol_version: "0.1",
      product: "collie",
      product_version: "0.0.0",
      engine_instance: "eng-remote-test",
      ...(options.timeouts === undefined ? {} : { timeouts: options.timeouts }),
    },
  });
  const connection = await opening;
  onTestFinished(() => connection.close());
  return { engine, connection };
}

function creditFor(message: Record<string, unknown>, id: number): number {
  expect(message["method"]).toBe("$/credit");
  const params = message["params"];
  assert(isRecord(params));
  expect(params["id"]).toBe(id);
  const credits = params["credits"];
  assert(typeof credits === "number");
  expect(Number.isSafeInteger(credits)).toBe(true);
  expect(credits).toBeGreaterThan(0);
  return credits;
}

async function readBodyRequest(engine: PlayedEngine): Promise<{
  readonly id: number;
  readonly params: unknown;
  readonly credits: number;
}> {
  const request = await engine.next();
  expect(request["method"]).toBe("page.body");
  const id = request["id"];
  assert(typeof id === "number");
  const credits = creditFor(await engine.next(), id);
  return { id, params: request["params"], credits };
}

async function expectRegrant(engine: PlayedEngine, id: number): Promise<void> {
  expect(creditFor(await engine.next(), id)).toBe(1);
}

async function nextNonCredit(engine: PlayedEngine): Promise<Record<string, unknown>> {
  for (;;) {
    const message = await engine.next();
    if (message["method"] !== "$/credit") {
      return message;
    }
  }
}

/** 日本語 in `Shift_JIS`. */
const SHIFT_JIS_BYTES = Uint8Array.from([0x93, 0xfa, 0x96, 0x7b, 0x8c, 0xea]);

describe("Response", () => {
  test(
    "text() decodes from BodyHandle.encoding in a single response.body call",
    { tags: ["story:11-85"] },
    async () => {
      const calls: RecordedCall[] = [];
      const handle = await bodyHandle(SHIFT_JIS_BYTES, "Shift_JIS");
      const response = new Response(
        fakeHost("page-1", calls, handle),
        pageResponse({
          encoding: "UTF-8",
          headers: { "content-type": "text/html; charset=utf-8" },
        }),
      );

      const decoded = await response.text();

      expect(decoded).toBe("日本語");
      expect(calls).toEqual([
        {
          operation: "response.body",
          params: { pageId: "page-1", requestId: "req-1" },
          options: { deadline: { key: "timeout.wait", value: undefined } },
        },
      ]);
    },
  );

  test(
    "text() falls back to UTF-8 when BodyHandle.encoding is unrecognized",
    { tags: ["story:11-85"] },
    async () => {
      const calls: RecordedCall[] = [];
      const payload = Uint8Array.from([0xef, 0xbb, 0xbf, ...new TextEncoder().encode("café")]);
      const handle = await bodyHandle(payload, "no-such-encoding");
      const response = new Response(
        fakeHost("page-1", calls, handle),
        pageResponse({
          encoding: "Shift_JIS",
          headers: { "content-type": "text/plain; charset=windows-1252" },
        }),
      );

      const decoded = await response.text();

      expect(decoded).toBe("café");
      expect(calls).toHaveLength(1);
    },
  );

  test(
    "body() reads raw bytes in a single response.body call",
    { tags: ["story:11-85"] },
    async () => {
      const calls: RecordedCall[] = [];
      const handle = await bodyHandle(SHIFT_JIS_BYTES, "Shift_JIS");
      const response = new Response(fakeHost("page-1", calls, handle), pageResponse());

      const bytes = await response.body();

      expect(Uint8Array.from(bytes)).toEqual(SHIFT_JIS_BYTES);
      expect(calls).toEqual([
        {
          operation: "response.body",
          params: { pageId: "page-1", requestId: "req-1" },
          options: { deadline: { key: "timeout.wait", value: undefined } },
        },
      ]);
    },
  );

  test(
    "body() rejects with body_unavailable when file size disagrees with BodyHandle.size",
    { tags: ["story:11-85"] },
    async () => {
      const calls: RecordedCall[] = [];
      const handle = await bodyHandle(SHIFT_JIS_BYTES, "Shift_JIS");
      const response = new Response(
        fakeHost("page-1", calls, { ...handle, size: handle.size + 1 }),
        pageResponse(),
      );

      const error = await failure(response.body());

      expect(error).toBeInstanceOf(BodyUnavailableError);
      expect(error).toMatchObject({ code: "body_unavailable" });
    },
  );

  test(
    "text() rejects with body_unavailable when the body file cannot be read",
    { tags: ["story:11-85"] },
    async () => {
      const calls: RecordedCall[] = [];
      const handle = await bodyHandle(SHIFT_JIS_BYTES, "Shift_JIS");
      const response = new Response(
        fakeHost("page-1", calls, { ...handle, path: join(folder, "missing.bin") }),
        pageResponse(),
      );

      const error = await failure(response.text());

      expect(error).toBeInstanceOf(BodyUnavailableError);
      expect(error).toMatchObject({ code: "body_unavailable" });
    },
  );

  test(
    "encoding() reads PageResponse.encoding synchronously without issuing an RPC",
    { tags: ["story:11-85"] },
    async () => {
      const calls: RecordedCall[] = [];
      const handle = await bodyHandle(SHIFT_JIS_BYTES, "Shift_JIS");
      const withEncoding = new Response(
        fakeHost("page-1", calls, handle),
        pageResponse({ encoding: "Shift_JIS" }),
      );
      const withoutEncoding = new Response(fakeHost("page-1", calls, handle), pageResponse());

      expect(withEncoding.encoding()).toBe("Shift_JIS");
      expect(withoutEncoding.encoding()).toBeNull();
      expect(calls).toHaveLength(0);
    },
  );

  test(
    "json() decodes UTF-8 ignoring a leading BOM regardless of BodyHandle.encoding",
    { tags: ["story:11-85"] },
    async () => {
      const calls: RecordedCall[] = [];
      const jsonBytes = Uint8Array.from([
        0xef,
        0xbb,
        0xbf,
        ...new TextEncoder().encode('{"name":"café"}'),
      ]);
      const handle = await bodyHandle(jsonBytes, "Shift_JIS");
      const response = new Response(
        fakeHost("page-1", calls, handle),
        pageResponse({ headers: { "content-type": "text/plain; charset=windows-1252" } }),
      );

      const parsed = await response.json();

      expect(parsed).toEqual({ name: "café" });
      expect(calls).toHaveLength(1);
    },
  );

  test(
    "json() rejects with response_not_json naming the response URL for invalid JSON",
    { tags: ["story:11-85"] },
    async () => {
      const calls: RecordedCall[] = [];
      const handle = await bodyHandle(new TextEncoder().encode("<html></html>"), "UTF-8");
      const response = new Response(
        fakeHost("page-1", calls, handle),
        pageResponse({ url: "https://example.test/not-json" }),
      );

      const error = await failure(response.json());

      expect(error).toBeInstanceOf(ResponseNotJSONError);
      expect(error).toMatchObject({
        code: "response_not_json",
        url: "https://example.test/not-json",
      });
    },
  );

  test(
    "local daemon connection keeps direct handle.path read with zero page.body RPCs",
    { tags: ["story:11-85"] },
    async () => {
      const calls: RecordedCall[] = [];
      const handle = await bodyHandle(SHIFT_JIS_BYTES, "Shift_JIS");
      let streamCalls = 0;
      const localDaemon: RunCopyConnection = {
        engine: () => ({ kind: "daemon" }),
        stream: () => {
          streamCalls += 1;
          throw new Error("unexpected remote stream on local daemon");
        },
      };
      const response = new Response(fakeHost("page-1", calls, handle, localDaemon), pageResponse());

      const bytes = await response.body();

      expect(Uint8Array.from(bytes)).toEqual(SHIFT_JIS_BYTES);
      expect(streamCalls).toBe(0);
      expect(calls).toHaveLength(1);
    },
  );

  test(
    "remote connection streams page.body across multiple $/credit-paced chunks and never reads an existing local file at handle.path",
    { tags: ["story:11-85"] },
    async () => {
      const { engine, connection } = await openRemote({
        timeouts: [{ key: "timeout.wait", value: 5_000, layer: "default" }],
      });

      const decoyPath = join(folder, "local-decoy.bin");
      await writeFile(decoyPath, new TextEncoder().encode("DECOY-LOCAL-BYTES"));

      const digest = createHash("sha256").update(SHIFT_JIS_BYTES).digest("hex");
      const remoteHandle: types.BodyHandle = {
        runId: "run-remote-1",
        body: digest,
        path: decoyPath,
        size: SHIFT_JIS_BYTES.byteLength,
        encoding: "Shift_JIS",
      };
      const calls: RecordedCall[] = [];
      const response = new Response(
        fakeHost("page-1", calls, remoteHandle, connection),
        pageResponse(),
      );

      const reading = response.text();
      const bodyReq = await readBodyRequest(engine);
      expect(bodyReq.params).toEqual({ run_id: "run-remote-1", body: digest });
      expect(bodyReq.credits).toBeGreaterThanOrEqual(2);

      const part1 = SHIFT_JIS_BYTES.subarray(0, 2);
      const part2 = SHIFT_JIS_BYTES.subarray(2);
      engine.send({
        method: "$/chunk",
        params: {
          id: bodyReq.id,
          offset: 0,
          data: Buffer.from(part1).toString("base64"),
        },
      });
      await expectRegrant(engine, bodyReq.id);

      engine.send({
        method: "$/chunk",
        params: {
          id: bodyReq.id,
          offset: part1.byteLength,
          data: Buffer.from(part2).toString("base64"),
        },
      });
      await expectRegrant(engine, bodyReq.id);

      engine.send({
        id: bodyReq.id,
        result: { size: SHIFT_JIS_BYTES.byteLength },
      });

      expect(await reading).toBe("日本語");
    },
  );

  test(
    "remote json() streams page.body and ignores a leading UTF-8 BOM regardless of BodyHandle.encoding",
    { tags: ["story:11-85"] },
    async () => {
      const { engine, connection } = await openRemote();

      const payload = Uint8Array.from([
        0xef,
        0xbb,
        0xbf,
        ...new TextEncoder().encode('{"ok":true,"name":"café"}'),
      ]);
      const digest = createHash("sha256").update(payload).digest("hex");
      const remoteHandle: types.BodyHandle = {
        runId: "run-remote-json",
        body: digest,
        path: join(folder, "nonexistent-on-client.bin"),
        size: payload.byteLength,
        encoding: "Shift_JIS",
      };
      const calls: RecordedCall[] = [];
      const response = new Response(
        fakeHost("page-1", calls, remoteHandle, connection),
        pageResponse(),
      );

      const reading = response.json();
      const bodyReq = await readBodyRequest(engine);
      engine.send({
        method: "$/chunk",
        params: {
          id: bodyReq.id,
          offset: 0,
          data: Buffer.from(payload).toString("base64"),
        },
      });
      await expectRegrant(engine, bodyReq.id);
      engine.send({ id: bodyReq.id, result: { size: payload.byteLength } });

      expect(await reading).toEqual({ ok: true, name: "café" });
    },
  );

  test(
    "remote body() handles an empty 0-byte body and verifies empty SHA-256",
    { tags: ["story:11-85"] },
    async () => {
      const { engine, connection } = await openRemote();
      const emptyDigest = createHash("sha256").update(new Uint8Array(0)).digest("hex");
      const remoteHandle: types.BodyHandle = {
        runId: "run-empty",
        body: emptyDigest,
        path: join(folder, "empty.bin"),
        size: 0,
        encoding: "UTF-8",
      };
      const response = new Response(
        fakeHost("page-1", [], remoteHandle, connection),
        pageResponse(),
      );

      const reading = response.body();
      const bodyReq = await readBodyRequest(engine);
      engine.send({ id: bodyReq.id, result: { size: 0 } });

      expect(Uint8Array.from(await reading)).toEqual(new Uint8Array(0));
    },
  );

  test.for([
    {
      name: "offset gap on first chunk",
      chunk: (id: unknown) => ({ id, offset: 2, data: Buffer.from("ab").toString("base64") }),
      size: 6,
    },
    {
      name: "overflow past handle.size",
      chunk: (id: unknown) => ({ id, offset: 0, data: Buffer.from("1234567").toString("base64") }),
      size: 6,
    },
    {
      name: "invalid Base64 characters that Buffer.from silently ignores",
      chunk: (id: unknown) => ({ id, offset: 0, data: "YWJj!!!" }),
      size: 6,
    },
    {
      name: "non-canonical Base64 trailing non-zero padding bits",
      chunk: (id: unknown) => ({ id, offset: 0, data: "AB==" }),
      size: 1,
    },
    {
      name: "malformed chunk missing numeric offset",
      chunk: (id: unknown) => ({ id, offset: "0", data: Buffer.from("ab").toString("base64") }),
      size: 6,
    },
  ])(
    "remote body() immediately sends $/cancel and fails with body_unavailable on $name",
    { tags: ["story:11-85"] },
    async ({ chunk, size }) => {
      const { engine, connection } = await openRemote();
      const remoteHandle: types.BodyHandle = {
        runId: "run-bad-chunk",
        body: "0".repeat(64),
        path: join(folder, "bad.bin"),
        size,
        encoding: "UTF-8",
      };
      const response = new Response(
        fakeHost("page-1", [], remoteHandle, connection),
        pageResponse(),
      );

      const reading = failure(response.body());
      const bodyReq = await readBodyRequest(engine);

      // Send violating chunk and do NOT send a final reply: client must cancel immediately.
      engine.send({ method: "$/chunk", params: chunk(bodyReq.id) });

      const cancel = await nextNonCredit(engine);
      expect(cancel).toMatchObject({
        method: "$/cancel",
        params: { id: bodyReq.id },
      });

      const error = await reading;
      expect(error).toBeInstanceOf(BodyUnavailableError);
      expect(error).toMatchObject({ code: "body_unavailable" });
    },
  );

  const fullBody = Buffer.from("hello world");
  const validDigest = createHash("sha256").update(fullBody).digest("hex");
  test.for([
    {
      name: "truncated stream",
      sent: Buffer.from("hello"),
      size: fullBody.length,
      digest: validDigest,
    },
    {
      name: "PageBodyRead.size mismatch",
      sent: fullBody,
      size: fullBody.length + 1,
      digest: validDigest,
    },
    { name: "SHA-256 mismatch", sent: fullBody, size: fullBody.length, digest: "f".repeat(64) },
  ])(
    "remote body() rejects with body_unavailable on $name",
    { tags: ["story:11-85"] },
    async ({ sent, size, digest }) => {
      const { engine, connection } = await openRemote();
      const handle: types.BodyHandle = {
        runId: "run-corrupt",
        body: digest,
        path: join(folder, "corrupt.bin"),
        size: fullBody.length,
        encoding: "UTF-8",
      };
      const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
      const reading = failure(response.body());
      const { id } = await readBodyRequest(engine);
      engine.send({
        method: "$/chunk",
        params: { id, offset: 0, data: sent.toString("base64") },
      });
      await expectRegrant(engine, id);
      engine.send({ id, result: { size } });

      const err = await reading;
      expect(err).toBeInstanceOf(BodyUnavailableError);
      expect(err).toMatchObject({ code: "body_unavailable" });
    },
  );

  const missingBodyId = "a".repeat(64);

  const missingBody = {
    code: "body_not_found",
    runId: "run-missing",
    typedDetails: { body: missingBodyId },
  };

  test.for(["body", "text", "json"] as const)(
    "remote %s() normalizes body_not_found to body_unavailable, keeping message and cause",
    { tags: ["story:11-85"] },
    async (method) => {
      const connection = await scriptedRemote("page/body-not-found.json");
      const handle: types.BodyHandle = {
        runId: "run-missing",
        body: missingBodyId,
        path: join(folder, "missing.bin"),
        size: 10,
        encoding: "UTF-8",
      };
      const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
      const error = await failure(response[method]());
      assert.instanceOf(error, BodyUnavailableError);
      expect(error).toMatchObject({
        code: "body_unavailable",
        message: "body was evicted from run folder",
      });
      expect(error.cause).toBeInstanceOf(BodyNotFoundError);
      expect(error.cause).toMatchObject(missingBody);
    },
  );

  test("raw page.body calls preserve body_not_found", { tags: ["story:11-85"] }, async () => {
    const connection = await scriptedRemote("page/raw-body-not-found.json");
    const error = await failure(
      connection.call("page.body", { run_id: "run-missing", body: missingBodyId }),
    );
    expect(error).toBeInstanceOf(BodyNotFoundError);
    expect(error).toMatchObject(missingBody);
  });

  test.for([
    { name: "offset mismatch", offset: 4, data: "xy" },
    { name: "overflow past handle.size", offset: 3, data: "abcd" },
  ])(
    "remote body() cancels immediately on second-chunk $name",
    { tags: ["story:11-85"] },
    async ({ offset, data }) => {
      const { engine, connection } = await openRemote();
      const handle: types.BodyHandle = {
        runId: "run-chunk2",
        body: "0".repeat(64),
        path: join(folder, "chunk2.bin"),
        size: 6,
        encoding: "UTF-8",
      };
      const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
      const reading = failure(response.body());
      const req = await readBodyRequest(engine);

      engine.send({
        method: "$/chunk",
        params: { id: req.id, offset: 0, data: Buffer.from("abc").toString("base64") },
      });
      await expectRegrant(engine, req.id);

      engine.send({
        method: "$/chunk",
        params: { id: req.id, offset, data: Buffer.from(data).toString("base64") },
      });
      const cancel = await nextNonCredit(engine);
      expect(cancel).toMatchObject({ method: "$/cancel", params: { id: req.id } });

      const err = await reading;
      expect(err).toBeInstanceOf(BodyUnavailableError);
      expect(err).toMatchObject({ code: "body_unavailable" });
    },
  );

  test(
    "remote body() bounds in-flight page.body stalls by hello.timeouts timeout.wait and sends $/cancel",
    { tags: ["story:11-85"] },
    async () => {
      const { engine, connection } = await openRemote({
        timeouts: [{ key: "timeout.wait", value: 120, layer: "user_configuration" }],
      });
      const handle: types.BodyHandle = {
        runId: "run-stall",
        body: "0".repeat(64),
        path: join(folder, "stall.bin"),
        size: 10,
        encoding: "UTF-8",
      };
      const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());

      const reading = failure(response.body());
      const req = await readBodyRequest(engine);

      const cancel = await nextNonCredit(engine);
      expect(cancel).toMatchObject({ method: "$/cancel", params: { id: req.id } });

      const err = await reading;
      expect(err).toBeInstanceOf(DeadlineExceededError);
      expect(err).toMatchObject({
        code: "deadline_exceeded",
        operation: "page.body",
        limit: { key: "timeout.wait", value: 120, layer: "user_configuration" },
      });
    },
  );

  test(
    "remote body() follows single-hop run_moved before first $/chunk, fails on second run_moved, and refuses redirect after first $/chunk",
    { tags: ["story:11-85"] },
    async () => {
      const payload = new TextEncoder().encode("redirected-body-bytes");
      const digest = createHash("sha256").update(payload).digest("hex");
      let targetMode: "stream" | "second-redirect" = "stream";
      let targetBodyCalls = 0;

      const target = await startWsPeer((msg, send) => {
        if (msg["method"] === "hello") {
          send({
            id: msg["id"],
            result: {
              protocol_version: "0.1",
              product: "collie",
              product_version: "0.0.0",
              engine_instance: "eng-target-body",
            },
          });
          return;
        }
        if (msg["method"] === "page.body") {
          targetBodyCalls += 1;
          if (targetMode === "second-redirect") {
            send({
              id: msg["id"],
              error: {
                code: -32000,
                message: "run moved again",
                data: {
                  code: "run_moved",
                  retryable: true,
                  advertise_url: "ws://127.0.0.1:19999",
                },
              },
            });
            return;
          }
          const half = Math.floor(payload.byteLength / 2);
          send({
            method: "$/chunk",
            params: {
              id: msg["id"],
              offset: 0,
              data: Buffer.from(payload.subarray(0, half)).toString("base64"),
            },
          });
          send({
            method: "$/chunk",
            params: {
              id: msg["id"],
              offset: half,
              data: Buffer.from(payload.subarray(half)).toString("base64"),
            },
          });
          send({ id: msg["id"], result: { size: payload.byteLength } });
        }
      });
      onTestFinished(() => target.close());

      const { engine, connection } = await openRemote({
        timeout: 5_000,
        timeouts: [{ key: "timeout.wait", value: 5_000, layer: "default" }],
      });
      const handle: types.BodyHandle = {
        runId: "run-moved-body",
        body: digest,
        path: join(folder, "moved.bin"),
        size: payload.byteLength,
        encoding: "UTF-8",
      };

      const sendRunMoved = (id: unknown): void => {
        engine.send({
          id,
          error: {
            code: -32000,
            message: "run moved to member-b",
            data: {
              code: "run_moved",
              retryable: true,
              run_id: "run-moved-body",
              owner: "member-b",
              advertise_url: target.url,
            },
          },
        });
      };

      {
        const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
        const reading = response.body();
        const req = await readBodyRequest(engine);
        sendRunMoved(req.id);

        const bytes = await reading;
        expect(Uint8Array.from(bytes)).toEqual(payload);
        expect(targetBodyCalls).toBe(1);
        await target.waitForDisconnect();
        const redirected = target.received.find((m) => m["method"] === "page.body");
        const grant = target.received.find((m) => m["method"] === "$/credit");
        const id = redirected?.["id"];
        assert(typeof id === "number");
        assert.isDefined(grant);
        expect(creditFor(grant, id)).toBeGreaterThanOrEqual(2);
      }

      {
        targetMode = "second-redirect";
        const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
        const reading = failure(response.body());
        const req = await readBodyRequest(engine);
        sendRunMoved(req.id);

        const err = await reading;
        expect(err).toBeInstanceOf(RunMovedError);
        expect(targetBodyCalls).toBe(2);
        await target.waitForDisconnect();
      }

      // After a chunk, switching peers would mix bytes from different streams.
      {
        targetMode = "stream";
        const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
        const reading = failure(response.body());
        const req = await readBodyRequest(engine);
        engine.send({
          method: "$/chunk",
          params: {
            id: req.id,
            offset: 0,
            data: Buffer.from(payload.subarray(0, 4)).toString("base64"),
          },
        });
        await expectRegrant(engine, req.id);
        sendRunMoved(req.id);

        const err = await reading;
        expect(err).toBeInstanceOf(RunMovedError);
        expect(targetBodyCalls).toBe(2);
      }
    },
  );

  test(
    "remote body() preserves remaining timeout.wait budget across run_moved redirect and fails closed when handshake exhausts it",
    { tags: ["story:11-85"] },
    async () => {
      let targetMode: "stall-body" | "slow-hello" = "stall-body";

      const target = await startWsPeer(async (msg, send) => {
        if (msg["method"] === "hello") {
          if (targetMode === "slow-hello") {
            await new Promise((resolve) => setTimeout(resolve, 180));
          }
          send({
            id: msg["id"],
            result: {
              protocol_version: "0.1",
              product: "collie",
              product_version: "0.0.0",
              engine_instance: "eng-target-timeout",
              // Target advertises a huge timeout.wait to prove client carries remaining budget.
              timeouts: [{ key: "timeout.wait", value: 60_000, layer: "default" }],
            },
          });
        }
        // Leave page.body pending until the Client's budget expires.
      });
      const bodyCalls = () =>
        target.received.filter((message) => message["method"] === "page.body");
      onTestFinished(() => target.close());

      const { engine, connection } = await openRemote({
        timeout: 5_000,
        timeouts: [{ key: "timeout.wait", value: 240, layer: "default" }],
      });
      const handle: types.BodyHandle = {
        runId: "run-moved-timeout",
        body: "0".repeat(64),
        path: join(folder, "moved-timeout.bin"),
        size: 10,
        encoding: "UTF-8",
      };

      {
        const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
        const reading = failure(response.body());
        const req = await readBodyRequest(engine);
        await new Promise((resolve) => setTimeout(resolve, 100));
        engine.send({
          id: req.id,
          error: {
            code: -32000,
            message: "run moved",
            data: { code: "run_moved", retryable: true, advertise_url: target.url },
          },
        });

        const err = await reading;
        assert.instanceOf(err, DeadlineExceededError);
        expect(err).toMatchObject({
          code: "deadline_exceeded",
          limit: { key: "timeout.wait" },
        });
        expect(err.limit?.value).toBeGreaterThan(0);
        expect(err.limit?.value).toBeLessThan(190);
        await target.waitForDisconnect();
        expect(bodyCalls()).toHaveLength(1);
      }

      // If hello consumes the remaining budget, the target cannot receive page.body.
      {
        targetMode = "slow-hello";
        const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
        const reading = failure(response.body());
        const req = await readBodyRequest(engine);
        await new Promise((resolve) => setTimeout(resolve, 100));
        engine.send({
          id: req.id,
          error: {
            code: -32000,
            message: "run moved",
            data: { code: "run_moved", retryable: true, advertise_url: target.url },
          },
        });

        const err = await reading;
        expect(err).toBeInstanceOf(DeadlineExceededError);
        expect(err).toMatchObject({
          code: "deadline_exceeded",
          limit: { key: "timeout.wait" },
          details: { waited_for: "hello" },
        });
        await target.waitForDisconnect();
        expect(target.received.filter((msg) => msg["method"] === "hello")).toHaveLength(2);
        expect(bodyCalls()).toHaveLength(1);
      }
    },
  );
});
