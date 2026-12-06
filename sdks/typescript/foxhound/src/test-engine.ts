// Foxhound's test engine and `runHandler` (ADRs 0069, 0090 and 0105): a real
// Foxhound engine for a test, an Attached engine of Foxhound's executable in a
// temporary Goodfetch home, which closing it removes, plus `runHandler` to
// unit-test one Label's handler on a saved document or Response recording.
// Rust's `goodfetch_foxhound::testing` and Python's
// `goodfetch_foxhound.testing` are its twins.
import { readFile } from "node:fs/promises";
import { extname } from "node:path";
import { ValueInvalidError } from "@goodfetch/collie-client";
import type { RunUsage, SecretHeader } from "@goodfetch/collie-client/generated";
import type {
  ReconciliationAnswer,
  TestEngine as ProductTestEngine,
  TestEngineOptions,
} from "@goodfetch/collie-client/testing";
import {
  makeHome,
  nonJSON,
  partsOf,
  reconcileRunEffect,
  removeHome,
} from "@goodfetch/collie-client/runtime";
import {
  checkPayload,
  datasetUnknown,
  hasPayloadSchema,
  parseStagedRecord,
  runHandlerDeclaration,
  runHookDeclaration,
  type Crawl,
  type Dataset,
  type Label,
} from "./crawl.ts";
import {
  connectTestEngine,
  Foxhound,
  prepareRecordingOn,
  runHandlerOn,
  runHookOn,
} from "./foxhound.ts";
import { FOXHOUND_ENGINE_PATH_VARIABLE } from "./generated/connection.ts";
import { PayloadInvalidError } from "./generated/errors.ts";
import type {
  AttemptEffect,
  AttemptEnd,
  AttemptError,
  CrawlHookStage,
  CrawlRunHandlerParams,
  CrawlRunHookParams,
  FetchTier,
  HookEnd,
  HttpBody,
  HttpMethod,
  PriorEffectAnswer,
  SavedResponse,
  StagedEnqueue,
  StagedKeyValueWrite,
  StagedSeed,
} from "./generated/index.ts";
import { settingsOnWire, type CrawlSettings } from "./generated/settings.ts";

/** Inline saved HTTP response handed to `runHandler`, shaped like `route.fulfill` (ADR 0105). */
export interface InlineSavedResponse {
  /** HTTP status code; 200 when omitted. */
  readonly status?: number | undefined;
  /** Response headers as name-value pairs. */
  readonly headers?: Readonly<Record<string, string>> | undefined;
  /** Convenience `Content-Type` header value when not already in `headers`. */
  readonly contentType?: string | undefined;
  /** Response body text or raw bytes. */
  readonly body?: string | Uint8Array | undefined;
}

/** File-backed saved HTTP response read on the program's machine (ADR 0105). */
export interface FileSavedResponse {
  /** Path to the saved document file on the program's machine. */
  readonly path: string;
  /** HTTP status code; 200 when omitted. */
  readonly status?: number | undefined;
  /** Response headers as name-value pairs. */
  readonly headers?: Readonly<Record<string, string>> | undefined;
  /** Convenience `Content-Type` header value; inferred from file extension when omitted. */
  readonly contentType?: string | undefined;
}

/** A saved document given to `TestEngine.runHandler`: inline or read from a file (ADR 0105). */
export type SavedResponseInput = InlineSavedResponse | FileSavedResponse;

/** Common inputs to `TestEngine.runHandler` across Labels with and without a Payload (ADR 0105). */
export interface HandlerInputBase {
  /** The request URL. */
  readonly url: string;
  /** Inline or file-backed saved document; when omitted, looked up from `recording`. */
  readonly response?: SavedResponseInput | undefined;
  /** Path to a Response recording replayed for further requests, and for the document when `response` is omitted. */
  readonly recording?: string | undefined;
  /** Fetch tier to serve the document on (`http` by default, or the Label's forced `fetch.tier`). */
  readonly tier?: FetchTier | undefined;
  /** 1-based attempt number seen on `ctx.request.attempt` (1 by default). */
  readonly attempt?: number | undefined;
  /** Crawl depth seen on `ctx.request.depth` (0 by default). */
  readonly depth?: number | undefined;
  /** Prior Effect journal answers by Effect key (ADRs 0105 and 0106). */
  readonly effects?: Readonly<Record<string, PriorEffectAnswer>> | undefined;
  /** Run-layer settings layered beneath Label settings. */
  readonly settings?: CrawlSettings | undefined;
}

/** What `TestEngine.runHandler` takes: `payload` is required for a Label with one and omitted for one without (ADR 0105). */
export type HandlerInput<P extends object | undefined = undefined> = [P] extends [undefined]
  ? HandlerInputBase & { readonly payload?: undefined }
  : HandlerInputBase & { readonly payload: P };

/** What `TestEngine.runHandler` returns: how the attempt ended and everything it staged (ADR 0105). */
export interface AttemptResult {
  /** How the attempt ended (`returned`, `skipped`, `retry_requested`, `escalated`, `blocked`, `failed`, or an unknown kind kept as received). */
  readonly ended: AttemptEnd;
  /** The fetch tier the attempt ran on. */
  readonly tier: FetchTier;
  /** Every Record staged into `dataset`, parsed by its schema and kept even when the attempt ended early. */
  records<I extends object, O>(dataset: Dataset<I, O>): readonly O[];
  /** Every enqueue and `enqueueLinks` answer recorded during the attempt. */
  readonly enqueued: readonly StagedEnqueue[];
  /** Every live seed (`addSeed` / `addSeeds`) answer recorded during the attempt. */
  readonly seeds: readonly StagedSeed[];
  /** Every Key-value store write staged during the attempt. */
  readonly keyValueWrites: readonly StagedKeyValueWrite[];
  /** Every Effect declared during the attempt. */
  readonly effects: readonly AttemptEffect[];
  /** Resource and model usage of the attempt's Run. */
  readonly usage: RunUsage;
}

/** What `TestEngine.runHook` builds a Hook's stage context from (ADRs 0104 and 0105). */
export interface HookInput {
  /** The request URL. */
  readonly url: string;
  /** The target Label, one the Hook is scoped to (inferred when unambiguous). */
  readonly label?: Label<object | undefined> | undefined;
  /** The request Payload, required when `label` declares a payload schema. */
  readonly payload?: unknown;
  /** 1-based attempt number seen on `ctx.request.attempt` (1 by default). */
  readonly attempt?: number | undefined;
  /** Crawl depth seen on `ctx.request.depth` (0 by default). */
  readonly depth?: number | undefined;
  /** HTTP method for `beforeRequest` (`"GET"` by default). */
  readonly method?: HttpMethod | undefined;
  /** Request headers for `beforeRequest`. */
  readonly headers?: Readonly<Record<string, string>> | undefined;
  /** Request body for `beforeRequest`: UTF-8 `string` or raw `Uint8Array` bytes (encoded once to base64 on the wire). */
  readonly body?: string | Uint8Array | undefined;
  /** Secret placeholder headers already present before `beforeRequest`. */
  readonly secretHeaders?: Readonly<Record<string, SecretHeader>> | undefined;
  /** Fetch tier (`http` by default, or the Label's forced `fetch.tier`). */
  readonly tier?: FetchTier | undefined;
  /** Error of the previous attempt for `beforeRequest`. */
  readonly previousError?: AttemptError | undefined;
  /** Inline or file-backed saved document for `afterResponse` and page stages. */
  readonly response?: SavedResponseInput | undefined;
  /** Path to a Response recording replayed for further requests and missing documents. */
  readonly recording?: string | undefined;
  /** Target Dataset for `beforeRecordCommit` (inferred when unambiguous). */
  readonly dataset?: Dataset<object, unknown> | undefined;
  /** Staged Record for `beforeRecordCommit`. */
  readonly record?: Readonly<Record<string, unknown>> | undefined;
  /** Run-layer settings layered beneath Label settings. */
  readonly settings?: CrawlSettings | undefined;
}

/** What `TestEngine.runHook` returns: how the Hook ended, its change or ending call, stage, tier and usage (ADRs 0104 and 0105). */
export interface HookResult {
  /** How the Hook ended (`answered`, `skipped`, `retry_requested`, `dropped`, `rejected`, `blocked`, `failed`, or an unknown kind kept as received). */
  readonly ended: HookEnd;
  /** The stage the Hook ran at. */
  readonly stage: CrawlHookStage;
  /** The fetch tier the Hook ran on. */
  readonly tier: FetchTier;
  /** Resource and model usage of the ephemeral Run. */
  readonly usage: RunUsage;
}

/**
 * A real Foxhound engine for a test: an Attached engine in a temporary
 * Goodfetch home, removed when it closes, replaying an empty recording by
 * default so no request reaches a site unless a Run records. Started by
 * `start()`; `await using` closes it.
 */
export class TestEngine implements ProductTestEngine<Foxhound> {
  readonly #connection: Foxhound;
  readonly #home: string;

  private constructor(connection: Foxhound, home: string) {
    this.#connection = connection;
    this.#home = home;
  }

  /**
   * Starts a Foxhound test engine with `options`. It rejects with what
   * `Foxhound.connect()` rejects with, such as `setting_invalid` for a
   * project file that is not there, leaving no temporary home behind.
   */
  static async start(options: TestEngineOptions = {}): Promise<TestEngine> {
    const home = await makeHome();
    try {
      const parts = partsOf(options, home, FOXHOUND_ENGINE_PATH_VARIABLE);
      const connection = await connectTestEngine({
        env: parts.env,
        engine: "attached",
        settings: parts.settings,
        project: parts.project,
      });
      return new TestEngine(connection, home);
    } catch (error) {
      await removeHome(home);
      throw error;
    }
  }

  /** The connection to the engine, on which the code under test runs unchanged. */
  get connection(): Foxhound {
    return this.#connection;
  }

  /**
   * Stands for a person's answer (`"happened"` or `"did_not_happen"`) about an
   * uncertain Effect keyed by `key` in `runId` (ADRs 0029 and 0106). Exists in
   * the testing kit only.
   */
  async reconcile(runId: string, key: string, answer: ReconciliationAnswer): Promise<void> {
    await reconcileRunEffect(this.#home, this.#connection.engine().version, runId, key, answer);
  }

  /**
   * Runs one Label's handler as the crawl wired it on one saved document or
   * Response recording, in a Run of its own with one attempt, no Frontier, no
   * Hooks, no commit and no fetch (ADR 0105). Applies ADR 0093's status rules
   * and Label tier rules, serves `crawl_request.handle` to the calling
   * Connection, and returns how the attempt ended together with every Record,
   * enqueue, seed, Key-value store write, Effect and Usage the attempt staged,
   * kept even when it ended early.
   *
   * @experimental
   */
  async runHandler<P extends object | undefined>(
    crawl: Crawl,
    label: Label<P>,
    input: HandlerInput<NoInfer<P>>,
  ): Promise<AttemptResult> {
    const { labelName, labels, datasets, datasetHandles } = runHandlerDeclaration(crawl, label);
    const rawPayload: unknown = "payload" in input ? input.payload : undefined;
    const payload = await prepareHandlerPayload(label, labelName, rawPayload);
    const response =
      input.response === undefined ? undefined : await prepareSavedResponse(input.response);
    const preparedRecording = await prepareRecordingOn(
      this.#connection,
      input.recording === undefined ? undefined : { mode: "replay", path: input.recording },
    );
    const wireSettings = settingsOnWire(input.settings);

    const params: CrawlRunHandlerParams = {
      labels: { ...labels },
      datasets: { ...datasets },
      label: labelName,
      url: input.url,
      ...(payload === undefined ? {} : { payload }),
      ...(response === undefined ? {} : { response }),
      ...(preparedRecording.recording === undefined
        ? {}
        : { recording: preparedRecording.recording }),
      ...(preparedRecording.recordingBytes === undefined
        ? {}
        : { recordingBytes: preparedRecording.recordingBytes }),
      ...(input.tier === undefined ? {} : { tier: input.tier }),
      ...(input.attempt === undefined ? {} : { attempt: input.attempt }),
      ...(input.depth === undefined ? {} : { depth: input.depth }),
      ...(input.effects === undefined ? {} : { effects: { ...input.effects } }),
      ...(wireSettings === undefined ? {} : { settings: wireSettings }),
    };

    const raw = await runHandlerOn(this.#connection, crawl, params);
    const parsedByDataset = new Map<Dataset<object, unknown>, readonly unknown[]>();
    const rawRecords = raw.records ?? {};
    for (const [name, dataset] of datasetHandles) {
      const list = rawRecords[name] ?? [];
      const parsed: unknown[] = [];
      for (const [index, item] of list.entries()) {
        parsed.push(await parseStagedRecord(dataset, item, index));
      }
      parsedByDataset.set(dataset, parsed);
    }
    const declaredNames = [...datasetHandles.keys()];
    return {
      ended: raw.ended,
      tier: raw.tier,
      records<I extends object, O>(dataset: Dataset<I, O>): readonly O[] {
        const items = parsedByDataset.get(dataset);
        if (items === undefined) throw datasetUnknown(dataset, declaredNames);
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- parsed by `dataset`'s own schema above into `O`.
        return items as readonly O[];
      },
      enqueued: raw.enqueued ?? [],
      seeds: raw.seeds ?? [],
      keyValueWrites: raw.keyValueWrites ?? [],
      effects: raw.effects ?? [],
      usage: raw.usage,
    };
  }

  /**
   * Builds one Hook's stage context from its input (request fields, `tier`,
   * `previous_error`, `response`, `recording`, and `dataset` with `record` for
   * the Record stage), serves one `crawl_hook.handle` call to the calling
   * Connection in an ephemeral Run, and returns how the Hook ended (`answered`
   * with its change, `skipped`, `retry_requested`, `dropped`, `rejected`,
   * `blocked`, or `failed`). An unknown Hook name fails with `hook_unknown`
   * naming the closest (ADRs 0104 and 0105).
   *
   * @experimental
   */
  async runHook(crawl: Crawl, name: string, input: HookInput): Promise<HookResult> {
    const { label, labelName, datasetName, labels, datasets, hooks } = runHookDeclaration(
      crawl,
      name,
      input.label,
      input.dataset,
    );
    const payload = await prepareHandlerPayload(label, labelName, input.payload);
    const response =
      input.response === undefined ? undefined : await prepareSavedResponse(input.response);
    const preparedRecording = await prepareRecordingOn(
      this.#connection,
      input.recording === undefined ? undefined : { mode: "replay", path: input.recording },
    );
    const wireSettings = settingsOnWire(input.settings);
    const body = prepareHookBody(input.body);

    const params: CrawlRunHookParams = {
      labels: { ...labels },
      datasets: { ...datasets },
      hooks: [...hooks],
      hook: name,
      label: labelName,
      url: input.url,
      ...(payload === undefined ? {} : { payload }),
      ...(input.attempt === undefined ? {} : { attempt: input.attempt }),
      ...(input.depth === undefined ? {} : { depth: input.depth }),
      ...(input.method === undefined ? {} : { method: input.method }),
      ...(input.headers === undefined ? {} : { headers: { ...input.headers } }),
      ...(body === undefined ? {} : { body }),
      ...(input.secretHeaders === undefined ? {} : { secretHeaders: { ...input.secretHeaders } }),
      ...(input.tier === undefined ? {} : { tier: input.tier }),
      ...(input.previousError === undefined ? {} : { previousError: input.previousError }),
      ...(response === undefined ? {} : { response }),
      ...(preparedRecording.recording === undefined
        ? {}
        : { recording: preparedRecording.recording }),
      ...(preparedRecording.recordingBytes === undefined
        ? {}
        : { recordingBytes: preparedRecording.recordingBytes }),
      ...(datasetName === undefined ? {} : { dataset: datasetName }),
      ...(input.record === undefined ? {} : { record: { ...input.record } }),
      ...(wireSettings === undefined ? {} : { settings: wireSettings }),
    };

    const raw = await runHookOn(this.#connection, crawl, params);
    return {
      ended: raw.ended,
      stage: raw.stage,
      tier: raw.tier,
      usage: raw.usage,
    };
  }

  /**
   * Closes the connection, then removes the temporary Goodfetch home, even
   * when closing the connection rejects.
   */
  async close(): Promise<void> {
    try {
      await this.#connection.close();
    } finally {
      await removeHome(this.#home);
    }
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }
}

async function prepareHandlerPayload(
  label: Label<object | undefined>,
  labelName: string,
  payload: unknown,
): Promise<Record<string, unknown> | undefined> {
  if (!hasPayloadSchema(label)) {
    if (payload === undefined) return undefined;
    throw new PayloadInvalidError(
      `The Label \`${labelName}\` declares no Payload, so passing a payload is invalid.`,
      {
        fix: "Omit `payload` when calling `runHandler` for a Label without a payload schema.",
        details: { label: labelName, issues: [] },
      },
    );
  }
  const refusal = nonJSON(payload);
  if (refusal !== undefined) {
    throw new PayloadInvalidError(
      `the Payload for the Label ${labelName} was not sent: ${refusal.path || "its root"}: ${refusal.found} is not JSON`,
      {
        fix: "Send a Payload its Label's schema accepts, made of JSON values only.",
        details: {
          label: labelName,
          issues: [{ path: refusal.path, message: `${refusal.found} is not JSON` }],
        },
      },
    );
  }
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `nonJSON` verified JSON value above.
  await checkPayload(label, payload as Readonly<Record<string, unknown>> | undefined);
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `checkPayload` validated Payload object above.
  return payload as Record<string, unknown> | undefined;
}

async function prepareSavedResponse(input: SavedResponseInput): Promise<SavedResponse> {
  const headers = input.headers === undefined ? undefined : { ...input.headers };
  if ("path" in input) {
    let bytes: Buffer;
    try {
      bytes = await readFile(input.path);
    } catch (error) {
      const reason = error instanceof Error ? error.message : String(error);
      throw new ValueInvalidError(`Could not read saved document \`${input.path}\`: ${reason}`, {
        details: { path: input.path, reason },
        cause: error,
      });
    }
    const contentType =
      input.contentType ??
      (hasContentTypeHeader(headers) ? undefined : inferredContentType(input.path));
    return {
      ...(input.status === undefined ? {} : { status: input.status }),
      ...(headers === undefined ? {} : { headers }),
      ...(contentType === undefined ? {} : { contentType }),
      bodyBase64: bytes.toString("base64"),
    };
  }
  const bodyFields =
    input.body instanceof Uint8Array
      ? { bodyBase64: Buffer.from(input.body).toString("base64") }
      : input.body === undefined
        ? {}
        : { body: input.body };
  return {
    ...(input.status === undefined ? {} : { status: input.status }),
    ...(headers === undefined ? {} : { headers }),
    ...(input.contentType === undefined ? {} : { contentType: input.contentType }),
    ...bodyFields,
  };
}

function prepareHookBody(body: string | Uint8Array | undefined): HttpBody | undefined {
  if (body === undefined) return undefined;
  if (typeof body === "string") {
    return Buffer.from(body, "utf8").toString("base64");
  }
  return Buffer.from(body).toString("base64");
}

function hasContentTypeHeader(headers: Readonly<Record<string, string>> | undefined): boolean {
  if (headers === undefined) return false;
  return Object.keys(headers).some((key) => key.toLowerCase() === "content-type");
}

function inferredContentType(filePath: string): string | undefined {
  switch (extname(filePath).toLowerCase()) {
    case ".html":
    case ".htm":
      return "text/html; charset=utf-8";
    case ".json":
      return "application/json; charset=utf-8";
    case ".xml":
      return "application/xml; charset=utf-8";
    case ".txt":
      return "text/plain; charset=utf-8";
    default:
      return undefined;
  }
}
