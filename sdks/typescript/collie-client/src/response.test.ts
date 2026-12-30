// Unit tests for `Response` (ADRs 0085, 0118, and 0119): single `response.body`
// RPC and file read, decoding directly from `BodyHandle.encoding`, synchronous
// `encoding()`, and UTF-8 `json()` ignoring a leading BOM.
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import type { CallOptions } from "./caller.ts";
import { BodyUnavailableError, ResponseNotJSONError } from "./generated/errors.ts";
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
): HandleHost<types.PageId, CollieOperationTypes> {
  const connection: RunCopyConnection = {
    engine: () => ({ kind: "attached" }),
    stream: () => {
      throw new Error("unexpected stream");
    },
  };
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
    follow: () => {
      throw new Error("unexpected follow");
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
});
