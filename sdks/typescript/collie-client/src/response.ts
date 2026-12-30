// The response a page's request got, such as a navigation's document (ADR
// 0085): what `page.goto`, `reload`, `goBack`, `goForward` and `request`
// answer. Its head is in hand; its body is read on demand, through
// `response.body`, from the file the engine keeps it in, which a Client on
// the same machine reads (ADR 0118). It keeps Playwright's methods; Rust's
// `Response` and Python's are its twins.

import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";
import { decode, jsonOf } from "./decoding.ts";
import { isRecord } from "./framing.ts";
import { BodyUnavailableError, ResponseNotJSONError } from "./generated/errors.ts";
import type { CollieOperationTypes } from "./generated/operations.ts";
import type * as types from "./generated/types.ts";
import { isGoodfetchError } from "./goodfetch-error.ts";
import type { HandleHost, HandleStream, RunCopyConnection } from "./handle.ts";
import type { JSONValue } from "./json.ts";
import { warnExperimental } from "./markers.ts";

const BODY = "response.body";
const PAGE_BODY = "page.body";
/** How many `$/chunk` notifications remote `page.body` lets the engine send ahead. */
const BODY_CHUNK_CREDITS = 16;

/**
 * Strict canonical RFC 4648 Base64 pattern (4-char groups, valid padding, zero
 * trailing unused bits). Node's `Buffer.from(..., "base64")` silently ignores
 * invalid characters and non-zero trailing bits, so chunks are checked first.
 */
const STRICT_BASE64 =
  /^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/][AQgw]==|[A-Za-z0-9+/]{2}[AEIMQUYcgkosw048]=)?$/;

/** Decoded byte length of a string already validated by `STRICT_BASE64`. */
function base64DecodedLength(data: string): number {
  if (data.length === 0) {
    return 0;
  }
  const pad = data.endsWith("==") ? 2 : data.endsWith("=") ? 1 : 0;
  return (data.length / 4) * 3 - pad;
}

/** The bytes of the body `handle` names, from the file the engine keeps it in. */
async function readLocal(handle: types.BodyHandle): Promise<Uint8Array> {
  let body: Uint8Array;
  try {
    body = await readFile(handle.path);
  } catch (error) {
    throw unreadable(handle, String(error), error);
  }
  if (body.length !== handle.size) {
    throw unreadable(
      handle,
      `the file holds ${body.length} bytes where the body has ${handle.size}`,
    );
  }
  return body;
}

function remoteUnreadable(
  handle: types.BodyHandle,
  why: string,
  cause?: unknown,
): BodyUnavailableError {
  return new BodyUnavailableError(
    `could not stream the response's body \`${handle.body}\` for Run \`${handle.runId}\`: ${why}`,
    cause === undefined ? {} : { cause },
  );
}

/**
 * Streams the bytes of `handle` from an Exposed Daemon through `page.body` under
 * `$/credit` and `timeout.wait`, validating every chunk incrementally before
 * buffering and verifying final length, `PageBodyRead.size`, and SHA-256
 * digest (ADR 0024).
 */
async function readRemote(
  connection: RunCopyConnection,
  handle: types.BodyHandle,
): Promise<Uint8Array> {
  if (!Number.isSafeInteger(handle.size) || handle.size < 0) {
    throw remoteUnreadable(
      handle,
      `the handle declared an invalid byte size (${String(handle.size)})`,
    );
  }

  const chunks: Uint8Array[] = [];
  const hash = createHash("sha256");
  const stop = new AbortController();
  let receivedBytes = 0;
  let violation: BodyUnavailableError | undefined;
  let stream: HandleStream | undefined;
  let pendingGrants = 0;

  const failChunk = (why: string): void => {
    if (violation !== undefined) {
      return;
    }
    violation = remoteUnreadable(handle, why);
    stop.abort(violation);
  };

  stream = connection.stream(
    PAGE_BODY,
    { run_id: handle.runId, body: handle.body },
    {
      signal: stop.signal,
      deadline: { key: "timeout.wait", value: undefined, rewriteTimeoutParam: false },
      notified: (notification, params) => {
        if (notification !== "$/chunk" || violation !== undefined) {
          return;
        }
        if (!isRecord(params)) {
          failChunk("received a malformed $/chunk notification");
          return;
        }
        const offset = params["offset"];
        const data = params["data"];
        if (typeof offset !== "number" || !Number.isSafeInteger(offset) || offset < 0) {
          failChunk("received a $/chunk without a valid non-negative integer offset");
          return;
        }
        if (typeof data !== "string") {
          failChunk("received a $/chunk without string Base64 data");
          return;
        }
        if (offset !== receivedBytes) {
          failChunk(`expected chunk at offset ${receivedBytes}, got ${offset}`);
          return;
        }
        if (data.length % 4 !== 0 || !STRICT_BASE64.test(data)) {
          failChunk("received a $/chunk with invalid Base64 data");
          return;
        }
        const chunkLength = base64DecodedLength(data);
        if (receivedBytes + chunkLength > handle.size) {
          failChunk(
            `stream exceeded declared body size ${handle.size} (${receivedBytes + chunkLength} bytes)`,
          );
          return;
        }
        if (chunkLength > 0) {
          const bytes = Buffer.from(data, "base64");
          chunks.push(bytes);
          hash.update(bytes);
          receivedBytes += bytes.byteLength;
        }
        if (stream === undefined) {
          pendingGrants += 1;
        } else {
          stream.grant(1);
        }
      },
    },
  );
  if (violation === undefined) {
    stream.grant(BODY_CHUNK_CREDITS + pendingGrants);
  }

  let result: unknown;
  try {
    result = await stream.result;
  } catch (error) {
    if (violation !== undefined) {
      throw violation;
    }
    if (isGoodfetchError(error) && error.code === "body_not_found") {
      throw new BodyUnavailableError(error.message, {
        operation: error.operation,
        callId: error.callId,
        runId: error.runId,
        fix: error.fix,
        cause: error,
      });
    }
    throw error;
  }

  if (violation !== undefined) {
    throw violation;
  }
  const reportedSize =
    isRecord(result) && typeof result["size"] === "number" ? result["size"] : undefined;
  if (reportedSize !== handle.size) {
    throw remoteUnreadable(
      handle,
      `page.body reported ${String(reportedSize)} bytes where the body has ${handle.size}`,
    );
  }
  if (receivedBytes !== handle.size) {
    throw remoteUnreadable(
      handle,
      `the stream ended after ${receivedBytes} bytes where the body has ${handle.size}`,
    );
  }
  const actualDigest = hash.digest("hex");
  if (actualDigest !== handle.body) {
    throw remoteUnreadable(
      handle,
      `SHA-256 digest mismatch (expected ${handle.body}, got ${actualDigest})`,
    );
  }

  if (chunks.length === 0) {
    return new Uint8Array(0);
  }
  if (chunks.length === 1) {
    return chunks[0] ?? new Uint8Array(0);
  }
  return Buffer.concat(chunks, receivedBytes);
}

function unreadable(handle: types.BodyHandle, why: string, cause?: unknown): BodyUnavailableError {
  return new BodyUnavailableError(
    `could not read the response's body from \`${handle.path}\`: ${why}`,
    cause === undefined ? {} : { cause },
  );
}

/** The response a page's request got: a navigation's document, or what `page.request` answered. A 404 or a 500 is a response, a value. */
export class Response {
  readonly #host: HandleHost<types.PageId, CollieOperationTypes>;
  readonly #response: types.PageResponse;

  /** @internal The page's handle makes one; a program never constructs one. */
  constructor(host: HandleHost<types.PageId, CollieOperationTypes>, response: types.PageResponse) {
    this.#host = host;
    this.#response = response;
  }

  /** Its final URL. */
  url(): string {
    return this.#response.url;
  }

  /** Its HTTP status. */
  status(): number {
    return this.#response.status;
  }

  /** Its status text. */
  statusText(): string {
    return this.#response.statusText;
  }

  /** Whether its status is a success, from 200 to 299. It says nothing of the page: a login page answered with a 200 is `ok`. */
  ok(): boolean {
    return this.#response.status >= 200 && this.#response.status <= 299;
  }

  /** Its headers, their names lower-cased, as the browser received them. */
  headers(): Readonly<Record<string, string>> {
    return this.#response.headers;
  }

  /**
   * For a navigation's document, the encoding the browser decoded it with,
   * as `document.characterSet` names it, such as `Shift_JIS` (ADR 0119);
   * `null` for another response, and for a navigation that answered at
   * `commit`, before its document was decoded.
   */
  encoding(): string | null {
    return this.#response.encoding ?? null;
  }

  /** The engine's ID for its request's hop. */
  requestId(): string {
    return this.#response.requestId;
  }

  /** Whether a site's service worker supplied it, from its own cache or through its own fetch (ADR 0121). */
  fromServiceWorker(): boolean {
    return this.#response.fromServiceWorker;
  }

  /** Redirect hops followed to reach this response, in order, each refresh hop marked (`refresh: true`; ADR 0118). */
  redirectChain(): readonly types.ResponseRedirect[] {
    return this.#response.redirectChain ?? [];
  }

  async #readBody(): Promise<{ readonly bytes: Uint8Array; readonly encoding: string }> {
    warnExperimental(BODY);
    const handle = await this.#host.call(
      BODY,
      { pageId: this.#host.id, requestId: this.#response.requestId },
      { deadline: { key: "timeout.wait", value: undefined } },
    );
    const bytes =
      this.#host.connection.engine().kind === "remote"
        ? await readRemote(this.#host.connection, handle)
        : await readLocal(handle);
    return { bytes, encoding: handle.encoding };
  }

  /**
   * Reads the body of the response a page's request got, once the request finished, as a page body's handle: kept already for a response `page.wait_for_request_finished` answered, and otherwise read from the browser, on the session of the frame that loaded it. A body the browser no longer holds, or a redirect's, which has none, raises `body_unavailable`, whose fix names `page.wait_for_request_finished`; one that broke off raises `response_truncated`, never returned as whole. Past its `timeout`, `timeout.wait` when the call gives none, a request that has not ended fails it with `deadline_exceeded`; a page that ends under it raises what ended it, as a call on the page does.
   *
   * Reads a page body by its handle, for a Client that cannot read the
   * handle's file: sends the body in `$/chunk` notifications of at most 64
   * KiB, one per credit granted with `$/credit`, then answers its size.
   *
   * It answers its body's bytes, as the server sent them once their
   * content coding is undone, read through that handle. A file the engine
   * keeps it in that cannot be read also throws `BodyUnavailableError`.
   *
   * @experimental
   */
  async body(): Promise<Uint8Array> {
    return (await this.#readBody()).bytes;
  }

  /**
   * Its body as text, decoded with the response's own encoding (ADR 0119):
   * a navigation's document with the one the browser decoded it with,
   * `encoding()`; any other response with its BOM, then its `Content-Type`
   * charset, then for HTML a `<meta>` as Chrome's prescan reads it (its
   * first 1,024 bytes always, then on while only tags allowed in the head
   * appear) or an XML declaration at its very start, for an XML type that
   * declaration, and UTF-8 last. A legacy charset such as `Shift_JIS` is
   * honoured; a BOM is left out, and a byte that does not decode becomes
   * U+FFFD. Unlike Playwright's `text()`, which decodes every body as
   * UTF-8, it honours the response's encoding, so a page that declares
   * another one reads as `page.content()` does, not as mojibake.
   *
   * It throws what `body()` throws: `ResponseTruncatedError`, the code
   * `response_truncated`, for a body that broke off, never decoded as
   * whole, and `BodyUnavailableError` for one the browser no longer holds.
   */
  async text(): Promise<string> {
    const { bytes, encoding } = await this.#readBody();
    return decode(bytes, encoding);
  }

  /**
   * Its body parsed as JSON, decoded as UTF-8 whatever its charset, as
   * JSON is, a leading BOM ignored.
   *
   * It throws what `body()` throws, `ResponseTruncatedError`, the code
   * `response_truncated`, for a body that broke off included, and
   * `ResponseNotJSONError` for a body that is not JSON.
   */
  async json(): Promise<JSONValue> {
    const body = await this.body();
    try {
      return jsonOf(body);
    } catch (error) {
      const url = this.#response.url;
      throw new ResponseNotJSONError(
        `the body of ${url} is not the JSON asked for: ${String(error)}`,
        {
          url,
          cause: error,
        },
      );
    }
  }
}

/**
 * A request a page sent and the response it got, which `page.waitForResponse`
 * and `page.waitForRequestFinished` answer (ADRs 0080 and 0085): its `response`
 * reads its body as any `Response` does, and one that `waitForRequestFinished`
 * answered reads it whole once the page has moved on.
 */
export class Exchange {
  /** The request, as the browser sent it. */
  readonly request: types.PageRequest;
  /** The response it got. */
  readonly response: Response;

  /** @internal The page's handle makes one; a program never constructs one. */
  constructor(host: HandleHost<types.PageId, CollieOperationTypes>, exchange: types.PageExchange) {
    this.request = exchange.request;
    this.response = new Response(host, exchange.response);
  }
}
