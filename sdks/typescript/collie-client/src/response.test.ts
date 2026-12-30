// Unit tests for `Response` (ADRs 0024, 0055, 0085, 0118, and 0119): local
// `handle.path` reads vs remote `page.body` streaming under `$/credit` and
// `timeout.wait`, single-hop `run_moved` redirects, incremental chunk checks
// and SHA-256 verification, decoding from `BodyHandle.encoding`, synchronous
// `encoding()`, and UTF-8 `json()` ignoring a leading BOM.
import { createHash } from "node:crypto";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, onTestFinished, test } from "vitest";
import { playedEngine } from "../tests/helpers/played-engine.ts";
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
    waitEvent: () => {
      throw new Error("unexpected waitEvent");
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

/** The error `promise` rejects with. */
async function failure(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  throw new Error("expected promise to reject");
}

/** Opens a remote `ClientConnection` backed by an in-memory `playedEngine`. */
async function openRemote(
  options: {
    readonly timeouts?: readonly Readonly<Record<string, unknown>>[] | undefined;
    readonly timeout?: number | undefined;
  } = {},
): Promise<{
  readonly engine: ReturnType<typeof playedEngine>;
  readonly connection: ClientConnection;
}> {
  const engine = playedEngine();
  const opening = ClientConnection.open({
    transport: engine.transport,
    needs: "collie",
    errorClasses: collieErrorClasses,
    operationNames: collieOperationNames,
    timeout: options.timeout,
    reached: { kind: "remote", home: null, url: "ws://127.0.0.1:7900" },
  });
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
  onTestFinished(async () => {
    engine.end();
    await connection.close().catch(() => undefined);
  });
  return { engine, connection };
}

/** Reads the next message from `engine` skipping `$/credit` notifications. */
async function nextNonCredit(
  engine: ReturnType<typeof playedEngine>,
): Promise<Record<string, unknown>> {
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
      const engine = playedEngine();
      const opening = ClientConnection.open({
        transport: engine.transport,
        needs: "collie",
        errorClasses: collieErrorClasses,
        operationNames: collieOperationNames,
        reached: { kind: "remote", home: null, url: "ws://127.0.0.1:7900" },
      });
      const hello = await engine.next();
      engine.send({
        id: hello["id"],
        result: {
          protocol_version: "0.1",
          product: "collie",
          product_version: "0.0.0",
          engine_instance: "eng-remote-1",
          timeouts: [{ key: "timeout.wait", value: 5_000, layer: "default" }],
        },
      });
      const connection = await opening;
      onTestFinished(async () => {
        engine.end();
        await connection.close().catch(() => undefined);
      });

      // Plant a real local file at handle.path with decoy bytes to prove remote never touches disk.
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
      const bodyReq = await engine.next();
      expect(bodyReq["method"]).toBe("page.body");
      expect(bodyReq["params"]).toEqual({ run_id: "run-remote-1", body: digest });

      const initialCredit = await engine.next();
      expect(initialCredit["method"]).toBe("$/credit");
      const initialCreditParams = isRecord(initialCredit["params"]) ? initialCredit["params"] : {};
      expect(initialCreditParams["id"]).toBe(bodyReq["id"]);
      expect(Number(initialCreditParams["credits"])).toBeGreaterThanOrEqual(2);

      // Stream body in two chunks and check per-chunk credit replenishment.
      const part1 = SHIFT_JIS_BYTES.subarray(0, 2);
      const part2 = SHIFT_JIS_BYTES.subarray(2);
      engine.send({
        method: "$/chunk",
        params: {
          id: bodyReq["id"],
          offset: 0,
          data: Buffer.from(part1).toString("base64"),
        },
      });
      const credit1 = await engine.next();
      expect(credit1).toMatchObject({
        method: "$/credit",
        params: { id: bodyReq["id"], credits: 1 },
      });

      engine.send({
        method: "$/chunk",
        params: {
          id: bodyReq["id"],
          offset: part1.byteLength,
          data: Buffer.from(part2).toString("base64"),
        },
      });
      const credit2 = await engine.next();
      expect(credit2).toMatchObject({
        method: "$/credit",
        params: { id: bodyReq["id"], credits: 1 },
      });

      engine.send({
        id: bodyReq["id"],
        result: { size: SHIFT_JIS_BYTES.byteLength },
      });

      expect(await reading).toBe("日本語");
    },
  );

  test(
    "remote json() streams page.body and ignores a leading UTF-8 BOM regardless of BodyHandle.encoding",
    { tags: ["story:11-85"] },
    async () => {
      const engine = playedEngine();
      const opening = ClientConnection.open({
        transport: engine.transport,
        needs: "collie",
        errorClasses: collieErrorClasses,
        operationNames: collieOperationNames,
        reached: { kind: "remote", home: null, url: "ws://127.0.0.1:7900" },
      });
      const hello = await engine.next();
      engine.send({
        id: hello["id"],
        result: {
          protocol_version: "0.1",
          product: "collie",
          product_version: "0.0.0",
          engine_instance: "eng-remote-json",
        },
      });
      const connection = await opening;
      onTestFinished(async () => {
        engine.end();
        await connection.close().catch(() => undefined);
      });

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
      const bodyReq = await engine.next();
      expect(bodyReq["method"]).toBe("page.body");
      await engine.next(); // initial $/credit
      engine.send({
        method: "$/chunk",
        params: {
          id: bodyReq["id"],
          offset: 0,
          data: Buffer.from(payload).toString("base64"),
        },
      });
      await engine.next(); // regrant $/credit
      engine.send({ id: bodyReq["id"], result: { size: payload.byteLength } });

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
      const bodyReq = await engine.next();
      expect(bodyReq["method"]).toBe("page.body");
      await engine.next(); // initial $/credit
      engine.send({ id: bodyReq["id"], result: { size: 0 } });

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
      const bodyReq = await engine.next();
      expect(bodyReq["method"]).toBe("page.body");
      await engine.next(); // initial $/credit

      // Send violating chunk and do NOT send a final reply: client must cancel immediately.
      engine.send({ method: "$/chunk", params: chunk(bodyReq["id"]) });

      const cancel = await nextNonCredit(engine);
      expect(cancel).toMatchObject({
        method: "$/cancel",
        params: { id: bodyReq["id"] },
      });

      const error = await reading;
      expect(error).toBeInstanceOf(BodyUnavailableError);
      expect(error).toMatchObject({ code: "body_unavailable" });
    },
  );

  test(
    "remote body() rejects with body_unavailable on truncated stream, PageBodyRead.size mismatch, or SHA-256 mismatch",
    { tags: ["story:11-85"] },
    async () => {
      const { engine, connection } = await openRemote();
      const payload = new TextEncoder().encode("hello world");
      const digest = createHash("sha256").update(payload).digest("hex");

      // 1. Truncated stream (received < handle.size)
      {
        const handle: types.BodyHandle = {
          runId: "run-trunc",
          body: digest,
          path: join(folder, "trunc.bin"),
          size: payload.byteLength,
          encoding: "UTF-8",
        };
        const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
        const reading = failure(response.body());
        const req = await engine.next();
        await engine.next(); // initial $/credit
        engine.send({
          method: "$/chunk",
          params: { id: req["id"], offset: 0, data: Buffer.from("hello").toString("base64") },
        });
        await engine.next(); // regrant
        engine.send({ id: req["id"], result: { size: payload.byteLength } });

        const err = await reading;
        expect(err).toBeInstanceOf(BodyUnavailableError);
        expect(err).toMatchObject({ code: "body_unavailable" });
      }

      // 2. PageBodyRead.size disagrees with handle.size
      {
        const handle: types.BodyHandle = {
          runId: "run-size",
          body: digest,
          path: join(folder, "size.bin"),
          size: payload.byteLength,
          encoding: "UTF-8",
        };
        const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
        const reading = failure(response.body());
        const req = await engine.next();
        await engine.next(); // initial $/credit
        engine.send({
          method: "$/chunk",
          params: { id: req["id"], offset: 0, data: Buffer.from(payload).toString("base64") },
        });
        await engine.next(); // regrant
        engine.send({ id: req["id"], result: { size: payload.byteLength + 1 } });

        const err = await reading;
        expect(err).toBeInstanceOf(BodyUnavailableError);
        expect(err).toMatchObject({ code: "body_unavailable" });
      }

      // 3. SHA-256 digest mismatch
      {
        const handle: types.BodyHandle = {
          runId: "run-hash",
          body: "f".repeat(64),
          path: join(folder, "hash.bin"),
          size: payload.byteLength,
          encoding: "UTF-8",
        };
        const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
        const reading = failure(response.body());
        const req = await engine.next();
        await engine.next(); // initial $/credit
        engine.send({
          method: "$/chunk",
          params: { id: req["id"], offset: 0, data: Buffer.from(payload).toString("base64") },
        });
        await engine.next(); // regrant
        engine.send({ id: req["id"], result: { size: payload.byteLength } });

        const err = await reading;
        expect(err).toBeInstanceOf(BodyUnavailableError);
        expect(err).toMatchObject({ code: "body_unavailable" });
      }
    },
  );

  test(
    "remote body(), text(), and json() normalize page.body body_not_found to body_unavailable (keeping message and cause), while raw connection.call preserves body_not_found",
    { tags: ["story:11-85"] },
    async () => {
      const { engine, connection } = await openRemote();
      const bodyId = "a".repeat(64);
      const handle: types.BodyHandle = {
        runId: "run-missing",
        body: bodyId,
        path: join(folder, "missing.bin"),
        size: 10,
        encoding: "UTF-8",
      };
      const sendBodyNotFound = async (): Promise<void> => {
        const req = await engine.next();
        expect(req["method"]).toBe("page.body");
        await engine.next(); // initial $/credit
        engine.send({
          id: req["id"],
          error: {
            code: -32004,
            message: "body was evicted from run folder",
            data: { code: "body_not_found", retryable: false, body: bodyId },
          },
        });
      };

      for (const readVia of [
        (r: Response) => r.body(),
        (r: Response) => r.text(),
        (r: Response) => r.json(),
      ]) {
        const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
        const failing = failure(readVia(response));
        await sendBodyNotFound();

        const error = await failing;
        expect(error).toBeInstanceOf(BodyUnavailableError);
        expect(error).toMatchObject({
          code: "body_unavailable",
          message: "body was evicted from run folder",
        });
        if (!(error instanceof BodyUnavailableError)) {
          throw new Error("expected BodyUnavailableError");
        }
        expect(error.cause).toBeInstanceOf(BodyNotFoundError);
        expect(error.cause).toMatchObject({ code: "body_not_found" });
      }

      // Raw connection.call("page.body", ...) preserves body_not_found unchanged.
      const rawFailing = failure(
        connection.call("page.body", { run_id: "run-missing", body: bodyId }),
      );
      const rawReq = await nextNonCredit(engine);
      expect(rawReq["method"]).toBe("page.body");
      engine.send({
        id: rawReq["id"],
        error: {
          code: -32004,
          message: "body was evicted from run folder",
          data: { code: "body_not_found", retryable: false, body: bodyId },
        },
      });
      const rawErr = await rawFailing;
      expect(rawErr).toBeInstanceOf(BodyNotFoundError);
      expect(rawErr).toMatchObject({ code: "body_not_found" });
    },
  );

  test(
    "remote body() cancels immediately on second-chunk offset mismatch or incremental overflow past handle.size",
    { tags: ["story:11-85"] },
    async () => {
      const { engine, connection } = await openRemote();

      for (const badSecondChunk of [
        { offset: 4, data: Buffer.from("xy").toString("base64") },
        { offset: 3, data: Buffer.from("abcd").toString("base64") },
      ]) {
        const handle: types.BodyHandle = {
          runId: "run-chunk2",
          body: "0".repeat(64),
          path: join(folder, "chunk2.bin"),
          size: 6,
          encoding: "UTF-8",
        };
        const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
        const reading = failure(response.body());
        const req = await engine.next();
        await engine.next(); // initial $/credit

        engine.send({
          method: "$/chunk",
          params: { id: req["id"], offset: 0, data: Buffer.from("abc").toString("base64") },
        });
        await engine.next(); // regrant $/credit

        engine.send({
          method: "$/chunk",
          params: { id: req["id"], ...badSecondChunk },
        });
        const cancel = await nextNonCredit(engine);
        expect(cancel).toMatchObject({ method: "$/cancel", params: { id: req["id"] } });

        const err = await reading;
        expect(err).toBeInstanceOf(BodyUnavailableError);
        expect(err).toMatchObject({ code: "body_unavailable" });
      }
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
      const req = await engine.next();
      expect(req["method"]).toBe("page.body");
      await engine.next(); // initial $/credit

      const cancel = await nextNonCredit(engine);
      expect(cancel).toMatchObject({ method: "$/cancel", params: { id: req["id"] } });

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
      onTestFinished(async () => {
        await target.close();
      });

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

      // 1. Single-hop run_moved before first $/chunk succeeds and closes temp WS.
      {
        const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
        const reading = response.body();
        const req = await engine.next();
        expect(req["method"]).toBe("page.body");
        await engine.next(); // initial $/credit
        sendRunMoved(req["id"]);

        const bytes = await reading;
        expect(Uint8Array.from(bytes)).toEqual(payload);
        expect(targetBodyCalls).toBe(1);
        expect(target.received.some((m) => m["method"] === "$/credit")).toBe(true);
      }

      // 2. Second run_moved from redirected target fails closed with RunMovedError.
      {
        targetMode = "second-redirect";
        const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
        const reading = failure(response.body());
        const req = await engine.next();
        await engine.next(); // initial $/credit
        sendRunMoved(req["id"]);

        const err = await reading;
        expect(err).toBeInstanceOf(RunMovedError);
        expect(targetBodyCalls).toBe(2);
      }

      // 3. run_moved AFTER first $/chunk does NOT redirect and fails with RunMovedError.
      {
        targetMode = "stream";
        const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
        const reading = failure(response.body());
        const req = await engine.next();
        await engine.next(); // initial $/credit
        engine.send({
          method: "$/chunk",
          params: {
            id: req["id"],
            offset: 0,
            data: Buffer.from(payload.subarray(0, 4)).toString("base64"),
          },
        });
        await engine.next(); // regrant $/credit
        sendRunMoved(req["id"]);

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
      let targetBodyCalls = 0;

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
          return;
        }
        if (msg["method"] === "page.body") {
          targetBodyCalls += 1;
          // Intentionally stall so remaining timeout.wait expires on redirected channel.
        }
      });
      onTestFinished(async () => {
        await target.close();
      });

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

      // 1. Primary holds 100ms then redirects -> target stalls page.body -> remaining ~140ms expires.
      {
        const t0 = Date.now();
        const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
        const reading = failure(response.body());
        const req = await engine.next();
        await engine.next(); // initial $/credit
        await new Promise((resolve) => setTimeout(resolve, 100));
        engine.send({
          id: req["id"],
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
        });
        expect(Date.now() - t0).toBeLessThan(600);
        expect(targetBodyCalls).toBe(1);
      }

      // 2. Remaining budget exhausted during redirected hello -> fails closed without sending page.body.
      {
        targetMode = "slow-hello";
        const response = new Response(fakeHost("page-1", [], handle, connection), pageResponse());
        const reading = failure(response.body());
        const req = await engine.next();
        await engine.next(); // initial $/credit
        await new Promise((resolve) => setTimeout(resolve, 100));
        engine.send({
          id: req["id"],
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
        });
        expect(targetBodyCalls).toBe(1);
      }
    },
  );
});
