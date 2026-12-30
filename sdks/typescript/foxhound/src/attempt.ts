// Unified TypeScript Foxhound attempt and Hook execution module (Spec #5188 / #5191;
// ADRs 0093, 0103, 0104 and 0105): owns active-attempt abort tracking
// (`ActiveAttempts`), one shared attempt-execution envelope unifying abort
// registration, `AttemptEndedError` construction, combined `AbortSignal`,
// Payload decoding, single-point ending/error resolution, and `finally` cleanup
// across both handler attempts and all Hook stages, plus context builders,
// Hook result encoding, and canonical Record comparison.
import {
  GoodfetchError,
  HookFailedError,
  ProgramError,
  type CallOptions,
  type Run,
} from "@goodfetch/collie-client";
import type { SecretHeader } from "@goodfetch/collie-client/generated";
import {
  attemptStoreOf,
  ensureRunOpen,
  idOfLocator,
  pageOf,
  responseOf,
  thrownException,
  thrownStack,
  timeoutOf,
  warnEntry,
} from "@goodfetch/collie-client/runtime";
import {
  checkPayload,
  checkRecords,
  declaredLabel,
  enqueueLinksOptions,
  handlerOf,
  hookOf,
  isLinkPayload,
  payloadAndOptions,
  payloadOf,
  readHookRecord,
  readPayload,
  recordsRefused,
  requestOptions,
  type AfterResponseContext,
  type AttemptRun,
  type BeforeRecordCommitContext,
  type BeforeRequestContext,
  type Crawl,
  type CrawlContext,
  type CrawlRequest,
  type Label,
  type PageHookContext,
} from "./crawl.ts";
import { readCrawlRecords, readCrawlRejectedRecords, type CrawlReadHost } from "./crawl-reads.ts";
import {
  AttemptEndedError,
  HandlerFailedError,
  RecordInvalidError,
  RetryRequestedError,
} from "./generated/errors.ts";
import {
  foxhoundOperations,
  type BlockCause,
  type CrawlHookEnding,
  type CrawlHookHandleParams,
  type CrawlHookHandled,
  type CrawlRequestEnqueueLinksParams,
  type CrawlRequestHandleParams,
  type CrawlRequestHandled,
  type FetchTier,
  type HookPageRef,
  type Seed,
  type SeedAttempt,
} from "./generated/index.ts";
import { addCrawlSeed, addCrawlSeeds, mergeSignals } from "./seed-stream.ts";

/** Tracks live attempt `AbortController` instances for one Run so closing the Run aborts all of them. */
export class ActiveAttempts {
  readonly #active = new Set<AbortController>();

  /** Registers `controller` while its attempt is running. */
  add(controller: AbortController): void {
    this.#active.add(controller);
  }

  /** Removes `controller` once its attempt has settled. */
  delete(controller: AbortController): void {
    this.#active.delete(controller);
  }

  /** Aborts every currently running attempt with `error` and clears the registry. */
  abortAll(error: unknown): void {
    for (const attempt of this.#active) {
      attempt.abort(error);
    }
    this.#active.clear();
  }

  /** Number of currently running attempts tracked by this registry. */
  get size(): number {
    return this.#active.size;
  }
}

/** Configuration for constructing an `AttemptRunner` over a live `Run`. */
interface AttemptRunnerConfig {
  readonly runId: string;
  readonly crawl: Crawl | undefined;
  readonly crawlHost: CrawlReadHost;
  readonly run: Run;
  readonly attempts?: ActiveAttempts | undefined;
}

type HandlerEnding =
  | { readonly kind: "skipped"; readonly message: string }
  | { readonly kind: "retry"; readonly message: string };

interface AttemptEnvelopeContext<Ending> {
  readonly signal: AbortSignal;
  readonly payload: object | undefined;
  readonly attemptEnded: (reason: string) => AttemptEndedError;
  readonly isClosed: () => boolean;
  readonly hasEnded: () => boolean;
  readonly finalReason: () => string;
  readonly recordEnding: (
    ending: Ending,
    reason: string,
  ) => {
    readonly first: boolean;
    readonly endedError: AttemptEndedError;
  };
}

type AttemptOutcome<Ending, Value> =
  | { readonly kind: "ended"; readonly ending: Ending }
  | { readonly kind: "returned"; readonly value: Value }
  | { readonly kind: "threw"; readonly error: unknown };

/**
 * Shared attempt-execution envelope for both handler attempts and Hook attempts:
 * registers and cleans up the attempt `AbortController` on `registry`, wires
 * the combined attempt + served `AbortSignal`, decodes the request Payload,
 * enforces post-close `attempt_ended` cleanup in `finally`, and resolves the
 * final outcome at a single point.
 */
async function runAttemptEnvelope<Ending, Value, Result>(input: {
  readonly registry: ActiveAttempts;
  readonly crawl: Crawl;
  readonly label: string;
  readonly crawlRequestId: string;
  readonly attemptNumber: number;
  readonly wirePayload: CrawlRequestHandleParams["crawlRequest"]["payload"];
  readonly served: AbortSignal;
  readonly fix: string;
  readonly failureReason: (error: unknown) => string;
  readonly run: (env: AttemptEnvelopeContext<Ending>) => Promise<Value>;
  readonly resolve: (outcome: AttemptOutcome<Ending, Value>) => Result;
}): Promise<Result> {
  const attempt = new AbortController();
  input.registry.add(attempt);
  const attemptEnded = (reason: string): AttemptEndedError =>
    new AttemptEndedError(
      `the attempt ${String(input.attemptNumber)} of the crawl request \`${input.crawlRequestId}\` already ended (${reason})`,
      {
        fix: input.fix,
        details: { crawl_request_id: input.crawlRequestId, reason },
      },
    );

  let closed = false;
  let ending: Ending | undefined;
  let endReason: string | undefined;
  let finishReason = "returned";

  const recordEnding = (next: Ending, reason: string) => {
    const first = ending === undefined;
    if (first) {
      ending = next;
      endReason = reason;
      finishReason = reason;
    }
    const endedError = attemptEnded(endReason ?? finishReason);
    if (!attempt.signal.aborted) {
      attempt.abort(endedError);
    }
    return { first, endedError };
  };

  let outcome:
    | { readonly kind: "returned"; readonly value: Value }
    | { readonly kind: "threw"; readonly error: unknown };
  try {
    const signal = AbortSignal.any([attempt.signal, input.served]);
    const payload = await readPayload(input.crawl, input.label, input.wirePayload);
    const value = await input.run({
      signal,
      payload,
      attemptEnded,
      isClosed: () => closed,
      hasEnded: () => ending !== undefined,
      finalReason: () => endReason ?? finishReason,
      recordEnding,
    });
    outcome = { kind: "returned", value };
  } catch (error) {
    finishReason = input.failureReason(error);
    outcome = { kind: "threw", error };
  } finally {
    closed = true;
    endReason ??= finishReason;
    if (!attempt.signal.aborted) {
      attempt.abort(attemptEnded(endReason));
    }
    input.registry.delete(attempt);
  }

  return input.resolve(ending !== undefined ? { kind: "ended", ending } : outcome);
}

/** Runs crawl handler and Hook attempts for one Run. */
export class AttemptRunner {
  readonly #runId: string;
  readonly #crawl: Crawl | undefined;
  readonly #crawlHost: CrawlReadHost;
  readonly #run: Run;
  readonly #attempts: ActiveAttempts;

  constructor(config: AttemptRunnerConfig) {
    this.#runId = config.runId;
    this.#crawl = config.crawl;
    this.#crawlHost = config.crawlHost;
    this.#run = config.run;
    this.#attempts = config.attempts ?? new ActiveAttempts();
  }

  /** Answers one `crawl_request.handle` request from the engine. */
  async handleRequest(
    request: CrawlRequestHandleParams,
    served: AbortSignal,
  ): Promise<CrawlRequestHandled> {
    const { label } = request.crawlRequest;
    const crawl = this.#crawl;
    const handler = crawl === undefined ? undefined : handlerOf(crawl, label);
    if (crawl === undefined || handler === undefined) {
      throw new HandlerFailedError(`the Crawl attaches no handler to the Label ${label}`, {
        fix: "Attach one with `crawl.handle(label, handler)` before starting the crawl.",
        details: { label },
      });
    }
    return runAttemptEnvelope<HandlerEnding, void, CrawlRequestHandled>({
      registry: this.#attempts,
      crawl,
      label,
      crawlRequestId: request.crawlRequest.id,
      attemptNumber: request.attempt,
      wirePayload: request.crawlRequest.payload,
      served,
      fix: "Make the call before the handler skips, retries or returns.",
      failureReason: (error) =>
        error instanceof AttemptEndedError && typeof error.details?.reason === "string"
          ? error.details.reason
          : "handler_failed",
      run: async (env) => {
        const end = (next: HandlerEnding): never => {
          if (env.isClosed()) {
            throw env.attemptEnded(env.finalReason());
          }
          const { first, endedError } = env.recordEnding(
            next,
            next.kind === "skipped" ? "skipped" : "retry_requested",
          );
          if (first && next.kind === "retry") throw retryRequested(next.message);
          throw endedError;
        };
        await handler(this.#contextOf(crawl, request, env.payload, env.signal, end));
      },
      resolve: (outcome) => {
        switch (outcome.kind) {
          case "ended":
            if (outcome.ending.kind === "skipped") {
              return { skipped: { message: outcome.ending.message } };
            }
            throw retryRequested(outcome.ending.message);
          case "returned":
            return {};
          case "threw":
            if (outcome.error instanceof GoodfetchError) throw outcome.error;
            throw handlerFailed(label, outcome.error);
          default: {
            const exhaustive: never = outcome;
            return exhaustive;
          }
        }
      },
    });
  }

  /** Answers one `crawl_hook.handle` request from the engine. */
  async handleHook(request: CrawlHookHandleParams, served: AbortSignal): Promise<CrawlHookHandled> {
    const { label } = request.crawlRequest;
    const crawl = this.#crawl;
    const declared = crawl === undefined ? undefined : hookOf(crawl, request.hook);
    if (crawl === undefined || declared === undefined) {
      throw new HookFailedError(
        `the Crawl declares no Hook named \`${request.hook}\` at stage \`${request.stage}\``,
        {
          fix: "Declare the Hook on the Crawl before starting the crawl.",
          details: {
            stage: request.stage,
            hook: request.hook,
            label,
            exception_type: "Error",
            exception_message: `the Crawl declares no Hook named \`${request.hook}\``,
            exception_stack: "",
            wrapped_code: null,
          },
        },
      );
    }
    return runAttemptEnvelope<CrawlHookEnding, CrawlHookHandled, CrawlHookHandled>({
      registry: this.#attempts,
      crawl,
      label,
      crawlRequestId: request.crawlRequest.id,
      attemptNumber: request.attempt,
      wirePayload: request.crawlRequest.payload,
      served,
      fix: "Make the call before the Hook returns.",
      failureReason: () => "hook_failed",
      run: async (env) => {
        const endHook = (ending: CrawlHookEnding, reason: string): never => {
          if (env.isClosed()) {
            throw env.attemptEnded(env.finalReason());
          }
          env.recordEnding(ending, reason);
          throw new HookEndingSignal();
        };
        const { context, record } = await this.#hookContextOf(
          crawl,
          request,
          env.payload,
          env.signal,
          endHook,
        );
        const initialRecordJson =
          request.stage === "before_record_commit" ? canonicalJson(record) : undefined;
        const returned = await declared.fn(context);
        if (env.hasEnded()) {
          return {};
        }
        return encodeHookResult(request.stage, returned, initialRecordJson);
      },
      resolve: (outcome) => {
        switch (outcome.kind) {
          case "ended":
            return { ending: outcome.ending };
          case "returned":
            return outcome.value;
          case "threw":
            if (
              outcome.error instanceof GoodfetchError &&
              (outcome.error.code === "call_cancelled" || outcome.error.code === "closed")
            ) {
              throw outcome.error;
            }
            throw hookFailed(request.stage, request.hook, label, outcome.error);
          default: {
            const exhaustive: never = outcome;
            return exhaustive;
          }
        }
      },
    });
  }

  async #hookContextOf(
    crawl: Crawl,
    request: CrawlHookHandleParams,
    requestPayload: object | undefined,
    signal: AbortSignal,
    endHook: (ending: CrawlHookEnding, reason: string) => never,
  ): Promise<{
    readonly context:
      | BeforeRequestContext
      | AfterResponseContext
      | PageHookContext
      | BeforeRecordCommitContext;
    readonly record?: unknown;
  }> {
    const lease = { crawlRequestId: request.crawlRequest.id, leaseEpoch: request.leaseEpoch };
    const run = this.#attemptRunOf(lease, signal);
    const crawlRequest: CrawlRequest<unknown> = {
      ...request.crawlRequest,
      payload: requestPayload,
      depth: request.crawlRequest.depth ?? 0,
      attempt: request.attempt,
    };
    const tier = (): FetchTier | undefined => request.tier ?? undefined;
    switch (request.stage) {
      case "before_request": {
        const ctx: BeforeRequestContext = {
          request: crawlRequest,
          run,
          tier,
          previousError: request.previousError ?? null,
          skip: (message: string): never => endHook({ kind: "skip", message }, "skipped"),
        };
        return { context: ctx };
      }
      case "after_response": {
        const pageRef = requireHookPage(request);
        const response = responseOf(
          this.#run,
          pageRef.pageId,
          pageRef.sessionId,
          signal,
          request.response ?? {
            url: request.crawlRequest.url,
            status: 0,
            statusText: "",
            headers: {},
            requestId: "",
            fromServiceWorker: false,
          },
        );
        const ctx: AfterResponseContext = {
          request: crawlRequest,
          run,
          tier,
          response,
          block: (cause: BlockCause, message?: string): never =>
            endHook(
              message === undefined ? { kind: "block", cause } : { kind: "block", cause, message },
              "blocked",
            ),
          retry: (message: string): never => endHook({ kind: "retry", message }, "retry_requested"),
        };
        return { context: ctx };
      }
      case "before_navigation":
      case "after_navigation":
      case "page_ready": {
        const pageRef = requireHookPage(request);
        const page = pageOf(this.#run, pageRef.pageId, pageRef.sessionId, signal, lease);
        const ctx: PageHookContext = {
          request: crawlRequest,
          run,
          tier,
          stage: request.stage,
          page,
        };
        return { context: ctx };
      }
      case "before_record_commit": {
        const dataset = request.record?.dataset ?? "";
        const record =
          request.record === undefined || request.record === null
            ? undefined
            : await readHookRecord(crawl, dataset, request.record.data);
        const ctx: BeforeRecordCommitContext = {
          request: crawlRequest,
          run,
          dataset,
          record,
          drop: (reason: string): never => endHook({ kind: "drop", reason }, "dropped"),
          reject: (reason: string): never => endHook({ kind: "reject", reason }, "rejected"),
        };
        return { context: ctx, record };
      }
      default: {
        const stage = String(request.stage);
        throw new ProgramError(`Unsupported Hook stage \`${stage}\`.`, {
          code: "hook_failed",
          group: "program",
          retryable: false,
          details: {
            stage,
            hook: request.hook,
            label: request.crawlRequest.label,
            exception_type: "HookFailedError",
            exception_message: `Unsupported Hook stage \`${stage}\`.`,
            exception_stack: "",
            wrapped_code: "invalid_params",
          },
        });
      }
    }
  }

  #ensureOpen(operation: string): void {
    ensureRunOpen(this.#run, operation);
  }

  #attemptRunOf(lease: SeedAttempt, signal: AbortSignal): AttemptRun {
    const runId = this.#runId;
    const ensureOpen = (operation: string): void => {
      this.#ensureOpen(operation);
    };
    return {
      id: () => runId,
      keyValueStore: attemptStoreOf(this.#run, lease, signal),
      records: (dataset, reading = {}) =>
        readCrawlRecords(this.#crawlHost, runId, ensureOpen, dataset, reading, "committed"),
      rejectedRecords: (dataset, reading = {}) =>
        readCrawlRejectedRecords(this.#crawlHost, runId, ensureOpen, dataset, reading, "committed"),
      addSeed: (
        seedOrUrl: Seed | string,
        labelOrOptions?: Label<object | undefined> | CallOptions,
        ...rest: unknown[]
      ) =>
        addCrawlSeed({
          calls: this.#crawlHost.calls,
          runId,
          crawl: this.#crawl,
          ensureOpen,
          seedOrUrl,
          labelOrOptions,
          rest,
          attempt: lease,
          attemptSignal: signal,
        }),
      addSeeds: (source, seedOptions = {}) =>
        addCrawlSeeds({
          connection: this.#crawlHost.connection,
          runId,
          crawl: this.#crawl,
          ensureOpen,
          source,
          options: {
            ...seedOptions,
            signal: mergeSignals(signal, seedOptions.signal),
          },
          attempt: lease,
        }),
    };
  }

  #contextOf(
    crawl: Crawl,
    request: CrawlRequestHandleParams,
    requestPayload: object | undefined,
    signal: AbortSignal,
    end: (next: HandlerEnding) => never,
  ): CrawlContext<object | undefined> {
    const lease = { crawlRequestId: request.crawlRequest.id, leaseEpoch: request.leaseEpoch };
    const attempt = { runId: this.#runId, ...lease };
    const calls = this.#crawlHost.calls;
    const run = this.#run;
    const options: CallOptions = { signal };
    const pageId = request.pageId;
    const page = pageOf(run, pageId, request.session.id, signal, lease);
    const mainResponse = responseOf(
      run,
      pageId,
      request.session.id,
      signal,
      request.response ?? {
        url: request.crawlRequest.url,
        status: 0,
        statusText: "",
        headers: {},
        requestId: "",
        fromServiceWorker: false,
      },
    );
    const crawlRequest: CrawlRequest<object | undefined> = {
      ...request.crawlRequest,
      payload: requestPayload,
      depth: request.crawlRequest.depth ?? 0,
      attempt: request.attempt,
    };
    return {
      request: crawlRequest,
      run: this.#attemptRunOf(lease, signal),
      page,
      response: mainResponse,
      tier: () => request.tier,
      skip: (message) => end({ kind: "skipped", message }),
      retry: (message) => end({ kind: "retry", message }),
      async enqueue(url, label, ...rest) {
        warnEntry(foxhoundOperations, "crawl_request.enqueue");
        signal.throwIfAborted();
        const name = declaredLabel(crawl, label);
        const given = payloadAndOptions(label, rest);
        const payload = payloadOf(label, given.payload);
        await checkPayload(label, payload.payload);
        // A relative URL resolves against the base URL of the page's document.
        return calls.call(
          "crawl_request.enqueue",
          {
            ...attempt,
            pageId,
            url,
            label: name,
            ...payload,
            ...requestOptions(given.options ?? {}),
          },
          options,
        );
      },
      async enqueueLinks(locator, label, ...rest) {
        warnEntry(foxhoundOperations, "crawl_request.enqueue_links");
        signal.throwIfAborted();
        const name = declaredLabel(crawl, label);
        const given = payloadAndOptions(label, rest);
        const linkOptions = enqueueLinksOptions(given.options ?? {});
        const on = { ...attempt, locator: idOfLocator(locator) };
        let payloads: Pick<CrawlRequestEnqueueLinksParams, "payload" | "payloads">;
        if (isLinkPayload(given.payload)) {
          // The function reads each matched element before any link is sent.
          const payloadOfLink = given.payload;
          const { links } = await calls.call("crawl_request.links", on, options);
          const answers: unknown[] = [];
          for (const link of links) {
            const answer = await payloadOfLink(link);
            if (answer === null) {
              answers.push(null);
              continue;
            }
            const { payload } = payloadOf(label, answer);
            await checkPayload(label, payload);
            answers.push(payload ?? null);
          }
          payloads = { payloads: answers };
        } else {
          payloads = payloadOf(label, given.payload);
          await checkPayload(label, payloads.payload);
        }
        return calls.call(
          "crawl_request.enqueue_links",
          { ...on, label: name, ...payloads, ...linkOptions },
          options,
        );
      },
      async enqueueLinksByClickingElements(locator, label, ...rest) {
        warnEntry(foxhoundOperations, "crawl_request.enqueue_links_by_clicking_elements");
        signal.throwIfAborted();
        const name = declaredLabel(crawl, label);
        const given = payloadAndOptions(label, rest);
        const payload = payloadOf(label, given.payload);
        await checkPayload(label, payload.payload);
        const linkOptions = enqueueLinksOptions(given.options ?? {});
        return calls.call(
          "crawl_request.enqueue_links_by_clicking_elements",
          {
            ...attempt,
            locator: idOfLocator(locator),
            label: name,
            ...payload,
            ...linkOptions,
          },
          options,
        );
      },
      async push(dataset, records) {
        warnEntry(foxhoundOperations, "crawl_request.push");
        signal.throwIfAborted();
        // A Record is a JSON object, never a list, so a list is the Records of one push.
        const pushed: readonly unknown[] = Array.isArray(records) ? records : [records];
        const { held, refused } = await checkRecords(dataset, pushed);
        const [first, ...rest] = held;
        // A push left with no Record to send, an empty list's, sends nothing.
        if (first === undefined) {
          if (refused.length > 0) throw recordsRefused(dataset.name, refused);
          return;
        }
        try {
          await calls.call(
            "crawl_request.push",
            {
              ...attempt,
              dataset: dataset.name,
              records: [first.record, ...rest.map(({ record }) => record)],
            },
            options,
          );
        } catch (error) {
          // The engine names a Record by its position among those sent.
          if (refused.length === 0 || !(error instanceof RecordInvalidError)) throw error;
          const sent = error.typedDetails?.records ?? [];
          const all = [
            ...refused,
            ...sent.map(({ position, issues }) => ({
              position: held[position]?.position ?? position,
              issues,
            })),
          ];
          throw recordsRefused(
            dataset.name,
            all.toSorted((a, b) => a.position - b.position),
          );
        }
        if (refused.length > 0) throw recordsRefused(dataset.name, refused);
      },
      keptResponse: async (url, callOptions = {}) => {
        warnEntry(foxhoundOperations, "crawl_request.kept_response");
        signal.throwIfAborted();
        const timeout = timeoutOf(callOptions.timeout, "timeout.wait");
        const merged = mergeSignals(signal, callOptions.signal);
        const callOpts: CallOptions = {
          ...(merged === undefined ? {} : { signal: merged }),
          deadline: { key: "timeout.wait", value: callOptions.timeout },
        };
        const response = await calls.call(
          "crawl_request.kept_response",
          {
            ...attempt,
            url,
            ...(timeout === undefined ? {} : { timeout }),
          },
          callOpts,
        );
        return responseOf(run, pageId, request.session.id, signal, response);
      },
      keptResponses: async (url, callOptions = {}) => {
        warnEntry(foxhoundOperations, "crawl_request.kept_responses");
        signal.throwIfAborted();
        const merged = mergeSignals(signal, callOptions.signal);
        const callOpts: CallOptions = merged === undefined ? {} : { signal: merged };
        const listed = await calls.call(
          "crawl_request.kept_responses",
          {
            ...attempt,
            ...(url === undefined ? {} : { url }),
          },
          callOpts,
        );
        return listed.responses.map((response) =>
          responseOf(run, pageId, request.session.id, signal, response),
        );
      },
    };
  }
}

/** Builds the `retry_requested` error of a handler's `ctx.retry(message)` (ADR 0093). */
function retryRequested(message: string): RetryRequestedError {
  return new RetryRequestedError(`the handler asked to retry its attempt: ${message}`, {
    fix: "The request is retried under `crawl.retry.max`: raise it for more attempts.",
    details: { message },
  });
}

/** Internal sentinel thrown by a Hook's non-returning ending call (`skip`, `block`, `retry`, `drop`, `reject`). */
class HookEndingSignal extends Error {
  constructor() {
    super("Hook ended the work");
  }
}

/** Whether `value` is a wire `SecretHeader` object (`{ form: "value" | "basic", ... }`). */
function isSecretHeader(value: unknown): value is SecretHeader {
  if (typeof value !== "object" || value === null || !("form" in value)) return false;
  return (value.form === "value" || value.form === "basic") && "placeholder" in value;
}

/** Whether `value` is a non-null, non-array object suitable as a wire Record. */
function isPlainRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Encodes a Hook's returned value for `stage` into a wire `CrawlHookHandled`. */
function encodeHookResult(
  stage: CrawlHookHandleParams["stage"],
  returned: unknown,
  initialRecordJson: string | undefined,
): CrawlHookHandled {
  if (returned === undefined) return {};
  if (stage === "before_request") {
    if (typeof returned !== "object" || returned === null) return {};
    const handled: {
      url?: string;
      headers?: Record<string, string | null>;
      secretHeaders?: Record<string, SecretHeader>;
    } = {};
    if ("url" in returned && typeof returned.url === "string") {
      handled.url = returned.url;
    }
    const headers: Record<string, string | null> = {};
    const secretHeaders: Record<string, SecretHeader> = {};
    if (
      "headers" in returned &&
      typeof returned.headers === "object" &&
      returned.headers !== null
    ) {
      for (const [name, value] of Object.entries(returned.headers)) {
        if (value === null) {
          headers[name] = null;
        } else if (typeof value === "string") {
          headers[name] = value;
        } else if (isSecretHeader(value)) {
          secretHeaders[name] = value;
        }
      }
    }
    if (
      "secretHeaders" in returned &&
      typeof returned.secretHeaders === "object" &&
      returned.secretHeaders !== null
    ) {
      for (const [name, value] of Object.entries(returned.secretHeaders)) {
        if (isSecretHeader(value)) {
          secretHeaders[name] = value;
        }
      }
    }
    if (Object.keys(headers).length > 0) handled.headers = headers;
    if (Object.keys(secretHeaders).length > 0) handled.secretHeaders = secretHeaders;
    return handled;
  }
  if (stage === "after_response") {
    if (typeof returned !== "object" || returned === null || !("body" in returned)) return {};
    const { body } = returned;
    if (typeof body === "string") {
      return { body: Buffer.from(body, "utf8").toString("base64") };
    }
    if (body instanceof Uint8Array) {
      return {
        body: Buffer.from(body.buffer, body.byteOffset, body.byteLength).toString("base64"),
      };
    }
    return {};
  }
  if (stage === "before_record_commit") {
    if (!isPlainRecord(returned)) {
      throw new TypeError("beforeRecordCommit Hook must return a record object.");
    }
    if (initialRecordJson !== undefined && canonicalJson(returned) === initialRecordJson) {
      return {};
    }
    return { record: returned };
  }
  return {};
}

/** Deterministic JSON string with sorted object keys for comparing Record payloads. */
function canonicalJson(value: unknown): string | undefined {
  if (value === undefined) return undefined;
  return JSON.stringify(canonicalValue(value));
}

function canonicalValue(value: unknown): unknown {
  if (Array.isArray(value)) {
    return value.map(canonicalValue);
  }
  if (isPlainRecord(value)) {
    const sorted: Record<string, unknown> = {};
    for (const key of Object.keys(value).toSorted()) {
      sorted[key] = canonicalValue(value[key]);
    }
    return sorted;
  }
  return value;
}

/** Refuses a Hook stage that requires a `page` reference when none arrived on the wire. */
function requireHookPage(request: CrawlHookHandleParams): HookPageRef {
  const page = request.page;
  if (page === undefined || page === null) {
    const stage = String(request.stage);
    const message = `a \`${stage}\` Hook call carried no \`page\``;
    throw new ProgramError(message, {
      code: "hook_failed",
      group: "program",
      retryable: false,
      details: {
        stage,
        hook: request.hook,
        label: request.crawlRequest.label,
        exception_type: "HookFailedError",
        exception_message: message,
        exception_stack: "",
        wrapped_code: "invalid_params",
      },
    });
  }
  return page;
}

/**
 * The `hook_failed` of a Hook that threw `thrown` (ADRs 0079 and 0104):
 * carries `stage`, `hook`, `label`, exception type/message/stack, and
 * `wrapped_code` (`null` for the program's own exception).
 */
function hookFailed(stage: string, hook: string, label: string, thrown: unknown): ProgramError {
  const isNestedHookFailed = thrown instanceof GoodfetchError && thrown.code === "hook_failed";
  const innerWrapped =
    isNestedHookFailed && typeof thrown.details?.wrapped_code === "string"
      ? thrown.details.wrapped_code
      : thrown instanceof HookFailedError && typeof thrown.typedDetails?.wrappedCode === "string"
        ? thrown.typedDetails.wrappedCode
        : null;
  const wrappedCode = isNestedHookFailed
    ? innerWrapped
    : thrown instanceof GoodfetchError
      ? thrown.code
      : null;
  const { type, message } = thrownException(thrown);
  const frames = thrownStack(thrown, { stripHeader: true });
  const formatted = `the \`${stage}\` Hook \`${hook}\` failed with ${type}: ${message}`;
  const details = {
    stage,
    hook,
    label,
    exception_type: type,
    exception_message: message,
    exception_stack: frames,
    wrapped_code: wrappedCode,
  };
  if (thrown instanceof GoodfetchError) {
    return new ProgramError(formatted, {
      code: "hook_failed",
      group: "program",
      retryable: thrown.retryable,
      cause: thrown,
      details,
    });
  }
  return new HookFailedError(formatted, { cause: thrown, details });
}

/**
 * The `handler_failed` of a handler that threw `thrown`, its own exception
 * (ADRs 0079 and 0109): the message always names the exception's type and
 * message, and the details carry them with the frames of its stack, the
 * stack's text past the line that repeats them.
 */
function handlerFailed(label: string, thrown: unknown): HandlerFailedError {
  const { type, message } = thrownException(thrown);
  const frames = thrownStack(thrown, { stripHeader: true });
  return new HandlerFailedError(
    `the handler of the Label ${label} failed with ${type}: ${message}`,
    {
      cause: thrown,
      details: {
        exception_type: type,
        exception_message: message,
        exception_stack: frames,
      },
    },
  );
}
