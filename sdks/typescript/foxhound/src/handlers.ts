// The program's own Plugins of Foxhound's kinds, registered by name on
// `connect()` without a process Plugin (ADRs 0033 and 0104): a Fetch backend
// a setting such as `fetch.backend` chooses, and a Sink that serves the
// `sinks.<name>` entry of its name.
import { GoodfetchError, type CallOptions } from "@goodfetch/collie-client";
import { thrownException, type Served } from "@goodfetch/collie-client/runtime";
import {
  FetchBackendUnavailableError,
  FetchHandlerFailedError,
  SinkHandlerFailedError,
  SinkUnavailableError,
  type SinkPluginRecord,
  type WriteMode,
} from "./generated/index.ts";

/** A request the engine hands the program's Fetch backend, with no credential in it (ADRs 0092, 0104). */
export interface BackendRequest {
  /** The URL to fetch. */
  readonly url: string;
  /** Its method, such as `GET`. */
  readonly method: string;
  /** Its headers, by name. */
  readonly headers: Readonly<Record<string, string>>;
  /** Its body, or `null` for none. */
  readonly body: Uint8Array | null;
  /** The proxy to send it through, with no password, or `null` for none. */
  readonly proxy: string | null;
}

/** What the program's Fetch backend answers a request with. */
export interface BackendResponse {
  /** Its HTTP status. */
  readonly status: number;
  /** Its headers, by name. */
  readonly headers: Readonly<Record<string, string>>;
  /** Its body. */
  readonly body: Uint8Array;
}

/**
 * A Fetch backend of the program's own, registered under the name settings
 * choose it by (ADR 0104). It runs with the program's full rights, never
 * confined.
 */
export type FetchBackendHandler = (
  request: BackendRequest,
  options: CallOptions,
) => Promise<BackendResponse>;

/**
 * A delivery of committed Records to the program's own Sink: its delivery
 * ID and Run epoch make it safe to retry (ADR 0008).
 */
export interface SinkDelivery {
  /** Its ID, the same on each retry of it. */
  readonly deliveryId: string;
  /** The Run's epoch it was made in. */
  readonly runEpoch: number;
  /** The Dataset's name. */
  readonly dataset: string;
  /** The Sink's write mode (`append`, `upsert`, `insert_only`, `replace` or `history`). */
  readonly writeMode: WriteMode;
  /** The Sink's key field names under a keyed write mode, when configured. */
  readonly key?: readonly string[] | undefined;
  /** The Records it delivers, in commit order. */
  readonly records: readonly SinkPluginRecord[];
}

/**
 * A Sink of the program's own, registered under the name of the
 * `sinks.<name>` entry it serves (ADR 0104). It runs with the program's
 * full rights, never confined.
 */
export type SinkHandler = (delivery: SinkDelivery, options: CallOptions) => Promise<void>;

/** Internal wiring passed from `Foxhound.connect()` / `connectOver()` into `@goodfetch/collie-client`. */
export interface FoxhoundExtraHandlers {
  readonly extraHandlers?: Readonly<Record<string, readonly string[]>> | undefined;
  readonly extraServed?: Readonly<Record<string, Served>> | undefined;
  readonly extraOptionNames?: Readonly<Record<string, string>> | undefined;
}

/**
 * Builds the `hello.handlers` map and incoming JSON-RPC method servers for a
 * Foxhound Connection's registered `fetchBackends` and `sinks` (ADR 0104).
 */
export function foxhoundExtraHandlers(options: {
  readonly fetchBackends?: Readonly<Record<string, FetchBackendHandler>> | undefined;
  readonly sinks?: Readonly<Record<string, SinkHandler>> | undefined;
}): FoxhoundExtraHandlers {
  const extraHandlers: Record<string, string[]> = {};
  const extraServed: Record<string, Served> = {};
  const extraOptionNames: Record<string, string> = {};

  if (options.fetchBackends !== undefined) {
    const names = Object.keys(options.fetchBackends);
    if (names.length > 0) {
      extraHandlers["fetch"] = names;
      extraServed["fetch.request"] = serveFetchBackends(options.fetchBackends);
      extraOptionNames["fetch"] = "fetchBackends";
    }
  }

  if (options.sinks !== undefined) {
    const names = Object.keys(options.sinks);
    if (names.length > 0) {
      extraHandlers["sink"] = names;
      extraServed["sink.probe"] = serveSinkProbe(options.sinks);
      extraServed["sink.deliver"] = serveSinkDeliver(options.sinks);
      extraServed["sink.finish"] = serveSinkFinish(options.sinks);
      extraOptionNames["sink"] = "sinks";
    }
  }

  return {
    extraHandlers: Object.keys(extraHandlers).length > 0 ? extraHandlers : undefined,
    extraServed: Object.keys(extraServed).length > 0 ? extraServed : undefined,
    extraOptionNames: Object.keys(extraOptionNames).length > 0 ? extraOptionNames : undefined,
  };
}

function asRecord(value: unknown): Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- guarded above by object + non-null + non-array checks
      (value as Record<string, unknown>)
    : {};
}

function decodeBase64(text: string): Uint8Array {
  return new Uint8Array(Buffer.from(text, "base64"));
}

function encodeBase64(bytes: Uint8Array): string {
  return Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength).toString("base64");
}

function serveFetchBackends(backends: Readonly<Record<string, FetchBackendHandler>>): Served {
  return async (rawParams: unknown, signal: AbortSignal): Promise<unknown> => {
    const fields = asRecord(rawParams);
    const handlerName = typeof fields["handler"] === "string" ? fields["handler"] : "";
    const url = typeof fields["url"] === "string" ? fields["url"] : "";
    const method = typeof fields["method"] === "string" ? fields["method"] : "GET";
    const proxy = typeof fields["proxy"] === "string" ? fields["proxy"] : null;

    const handler = Object.hasOwn(backends, handlerName) ? backends[handlerName] : undefined;
    if (handler === undefined) {
      throw new FetchBackendUnavailableError(
        `no Fetch backend SDK handler named \`${handlerName}\` is registered on this Connection`,
        { details: { backend: handlerName } },
      );
    }

    const headers: Record<string, string> = {};
    if (Array.isArray(fields["headers"])) {
      for (const item of fields["headers"]) {
        const entry = asRecord(item);
        if (typeof entry["name"] === "string" && typeof entry["value"] === "string") {
          headers[entry["name"]] = entry["value"];
        }
      }
    }

    const rawBody = fields["body"];
    const body = typeof rawBody === "string" ? decodeBase64(rawBody) : null;

    let response: BackendResponse;
    try {
      response = await handler({ url, method, headers, body, proxy }, { signal });
    } catch (error) {
      if (error instanceof GoodfetchError) {
        throw error;
      }
      const thrown = thrownException(error);
      const stack = error instanceof Error ? (error.stack ?? "") : "";
      throw new FetchHandlerFailedError(
        `Fetch backend SDK handler \`${handlerName}\` failed with ${thrown.type}: ${thrown.message}`,
        {
          details: {
            backend: handlerName,
            handler: handlerName,
            url,
            exception_type: thrown.type,
            exception_message: thrown.message,
            exception_stack: stack,
          },
          cause: error,
        },
      );
    }

    return {
      status: response.status,
      headers: Object.entries(response.headers).map(([name, value]) => ({ name, value })),
      body: encodeBase64(response.body),
    };
  };
}

function serveSinkProbe(sinks: Readonly<Record<string, SinkHandler>>): Served {
  return async (rawParams: unknown): Promise<unknown> => {
    const fields = asRecord(rawParams);
    const handlerName = typeof fields["handler"] === "string" ? fields["handler"] : "";
    if (!Object.hasOwn(sinks, handlerName)) {
      throw new SinkUnavailableError(
        `no Sink SDK handler named \`${handlerName}\` is registered on this Connection`,
        { details: { sink: handlerName } },
      );
    }
    const writeMode = typeof fields["write_mode"] === "string" ? fields["write_mode"] : "append";
    const guaranteeClass = writeMode === "append" ? "at_least_once" : "keyed";
    return {
      guarantee_class: guaranteeClass,
      delivered: {},
    };
  };
}

function parseWriteMode(value: unknown): WriteMode {
  switch (value) {
    case "append":
    case "upsert":
    case "insert_only":
    case "replace":
    case "history":
      return value;
    default:
      return "append";
  }
}

function serveSinkDeliver(sinks: Readonly<Record<string, SinkHandler>>): Served {
  return async (rawParams: unknown, signal: AbortSignal): Promise<unknown> => {
    const fields = asRecord(rawParams);
    const handlerName = typeof fields["handler"] === "string" ? fields["handler"] : "";
    const deliveryId = typeof fields["delivery_id"] === "string" ? fields["delivery_id"] : "";
    const runEpoch = typeof fields["run_epoch"] === "number" ? fields["run_epoch"] : 0;
    const dataset = typeof fields["dataset"] === "string" ? fields["dataset"] : "";
    const writeMode = parseWriteMode(fields["write_mode"]);
    const rawKey = fields["key"];
    const key = Array.isArray(rawKey)
      ? rawKey.filter((item): item is string => typeof item === "string")
      : undefined;

    const handler = Object.hasOwn(sinks, handlerName) ? sinks[handlerName] : undefined;
    if (handler === undefined) {
      throw new SinkUnavailableError(
        `no Sink SDK handler named \`${handlerName}\` is registered on this Connection`,
        { details: { sink: handlerName } },
      );
    }

    const records: SinkPluginRecord[] = [];
    if (Array.isArray(fields["records"])) {
      for (const item of fields["records"]) {
        const entry = asRecord(item);
        const recordKey = entry["key"];
        const record: SinkPluginRecord = {
          deliveryId: typeof entry["delivery_id"] === "string" ? entry["delivery_id"] : "",
          number: typeof entry["number"] === "number" ? entry["number"] : 0,
          committedAt: typeof entry["committed_at"] === "string" ? entry["committed_at"] : "",
          value: asRecord(entry["value"]),
          ...(Array.isArray(recordKey) ? { key: recordKey } : {}),
        };
        records.push(record);
      }
    }

    try {
      await handler(
        {
          deliveryId,
          runEpoch,
          dataset,
          writeMode,
          ...(key !== undefined ? { key } : {}),
          records,
        },
        { signal },
      );
    } catch (error) {
      if (error instanceof GoodfetchError) {
        throw error;
      }
      const thrown = thrownException(error);
      const stack = error instanceof Error ? (error.stack ?? "") : "";
      throw new SinkHandlerFailedError(
        `Sink SDK handler \`${handlerName}\` failed with ${thrown.type}: ${thrown.message}`,
        {
          details: {
            sink: handlerName,
            delivery_id: deliveryId,
            handler: handlerName,
            exception_type: thrown.type,
            exception_message: thrown.message,
            exception_stack: stack,
          },
          cause: error,
        },
      );
    }

    return {
      delivered: true,
      rejected: [],
    };
  };
}

function serveSinkFinish(sinks: Readonly<Record<string, SinkHandler>>): Served {
  return async (rawParams: unknown): Promise<unknown> => {
    const fields = asRecord(rawParams);
    const handlerName = typeof fields["handler"] === "string" ? fields["handler"] : "";
    if (!Object.hasOwn(sinks, handlerName)) {
      throw new SinkUnavailableError(
        `no Sink SDK handler named \`${handlerName}\` is registered on this Connection`,
        { details: { sink: handlerName } },
      );
    }
    return { delivered: true };
  };
}
