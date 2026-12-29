// Streams and submits seeds to a running crawl (`run.add_seed` and
// `run.add_seeds`, ADRs 0024 and 0102; issue 1494) under the engine's
// `$/credit` grants, yielding each seed's `Enqueued` answer in order without
// holding unbounded seeds in memory.
import type { CallOptions } from "@goodfetch/collie-client";
import type { Caller } from "@goodfetch/collie-client/generated";
import {
  FOLLOWED_VALUE,
  Sequence,
  fromWire,
  toWire,
  warnEntry,
  type ClientConnection,
} from "@goodfetch/collie-client/runtime";
import {
  checkCrawlStartable,
  checkPayload,
  checkSeedPayloads,
  crawlHasPayloadSchemas,
  declaredLabel,
  payloadAndOptions,
  payloadOf,
  requestOptions,
  type Crawl,
  type Label,
  type PayloadThen,
  type RequestOptions,
} from "./crawl.ts";
import {
  foxhoundOperations,
  type Enqueued,
  type FoxhoundOperationTypes,
  type RunAddSeedsParams,
  type Seed,
  type SeedAttempt,
} from "./generated/index.ts";
import { foxhoundWire } from "./generated/wire.ts";

/** Maximum seeds sent in a single `$/seeds` batch, staying under `SEED_CREDITS` (256). */
const SEED_BATCH_MAX = 64;
/** Maximum unread `Enqueued` answers buffered before pausing further `$/seeds` batches. */
const MAX_QUEUED_ANSWERS = 256;

/** Combines two optional abort signals without allocating when at most one is set. */
export function mergeSignals(
  first: AbortSignal | undefined,
  second: AbortSignal | undefined,
): AbortSignal | undefined {
  if (first === undefined) return second;
  if (second === undefined) return first;
  return AbortSignal.any([first, second]);
}

/** Inputs to `addCrawlSeed`, shared by `CrawlRun.addSeed` and `AttemptRun.addSeed`. */
interface AddCrawlSeedInput {
  readonly calls: Caller<FoxhoundOperationTypes>;
  readonly runId: string;
  readonly crawl: Crawl | undefined;
  readonly ensureOpen: (operation: string) => void;
  readonly seedOrUrl: Seed | string;
  readonly labelOrOptions: Label<object | undefined> | CallOptions | undefined;
  readonly rest: readonly unknown[];
  readonly attempt: SeedAttempt | undefined;
  readonly attemptSignal?: AbortSignal | undefined;
}

/** Inputs to `addCrawlSeeds`, shared by `CrawlRun.addSeeds` and `AttemptRun.addSeeds`. */
interface AddCrawlSeedsInput {
  readonly connection: ClientConnection;
  readonly runId: string;
  readonly crawl: Crawl | undefined;
  readonly ensureOpen: (operation: string) => void;
  readonly source: Iterable<Seed> | AsyncIterable<Seed>;
  readonly options: CallOptions;
  readonly attempt: SeedAttempt | undefined;
}

/** Validates and submits one `run.add_seed` call, optionally staged under `attempt`. */
export async function addCrawlSeed(input: AddCrawlSeedInput): Promise<Enqueued> {
  warnEntry(foxhoundOperations, "run.add_seed");
  input.attemptSignal?.throwIfAborted();
  input.ensureOpen("run.add_seed");
  let wireSeed: Seed;
  let callOptions: CallOptions | undefined;
  if (typeof input.seedOrUrl === "string") {
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- overload `(url, label, ...rest)` binds the second argument to a `Label`.
    const label = input.labelOrOptions as Label<object | undefined>;
    const name = input.crawl === undefined ? label.name : declaredLabel(input.crawl, label);
    const given = payloadAndOptions<object | undefined, RequestOptions & CallOptions>(
      label,
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `PayloadThen` types what follows `label` as its Payload and options.
      input.rest as PayloadThen<object | undefined, RequestOptions & CallOptions>,
    );
    const payload = payloadOf(label, given.payload);
    await checkPayload(label, payload.payload);
    wireSeed = {
      url: input.seedOrUrl,
      label: name,
      ...payload,
      ...requestOptions(given.options ?? {}),
    };
    callOptions = given.options;
  } else {
    wireSeed = input.seedOrUrl;
    if (input.crawl !== undefined) {
      checkCrawlStartable(input.crawl, [wireSeed]);
      await checkSeedPayloads(input.crawl, [wireSeed]);
    }
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- overload `(seed, options?)` binds the second argument to `CallOptions`.
    callOptions = input.labelOrOptions as CallOptions | undefined;
  }
  const signal = mergeSignals(input.attemptSignal, callOptions?.signal);
  const mergedOptions: CallOptions = signal === undefined ? {} : { signal };
  return input.calls.call(
    "run.add_seed",
    {
      runId: input.runId,
      seed: wireSeed,
      ...(input.attempt === undefined ? {} : { attempt: input.attempt }),
    },
    mergedOptions,
  );
}

/** Opens a `run.add_seeds` stream, optionally staged under `attempt`. */
export function addCrawlSeeds(input: AddCrawlSeedsInput): Sequence<Enqueued> {
  warnEntry(foxhoundOperations, "run.add_seeds");
  input.ensureOpen("run.add_seeds");
  return openSeedStream({
    connection: input.connection,
    runId: input.runId,
    crawl: input.crawl,
    attempt: input.attempt,
    source: input.source,
    signal: input.options.signal,
  });
}

/** What opens a seed stream on a crawl's Run (optionally staged with an attempt). */
interface SeedStreamInput {
  readonly connection: ClientConnection;
  readonly runId: string;
  readonly crawl: Crawl | undefined;
  readonly attempt: SeedAttempt | undefined;
  readonly source: Iterable<Seed> | AsyncIterable<Seed>;
  readonly signal: AbortSignal | undefined;
}

/** Whether `value` is a Promise-like thenable that requires awaiting. */
function isPromiseLike<T>(value: T | PromiseLike<T>): value is PromiseLike<T> {
  return (
    typeof value === "object" &&
    value !== null &&
    "then" in value &&
    typeof value.then === "function"
  );
}

/** Pulls from either a sync `Iterable` or an `AsyncIterable` of seeds. */
function seedIterator(
  source: Iterable<Seed> | AsyncIterable<Seed>,
): Iterator<Seed> | AsyncIterator<Seed> {
  if (Symbol.asyncIterator in source) {
    return source[Symbol.asyncIterator]();
  }
  return source[Symbol.iterator]();
}

/** Closes a sync or async iterator on early cancellation or error. */
async function closeIterator(iterator: Iterator<Seed> | AsyncIterator<Seed>): Promise<void> {
  if (typeof iterator.return === "function") {
    try {
      await iterator.return();
    } catch {
      // Ignore cleanup errors when cancelling.
    }
  }
}

/** Handoff payload from synchronous `pump()` into asynchronous `finishAsyncPump()`. */
type AsyncPumpHandoff =
  | {
      readonly kind: "collecting";
      readonly batch: Seed[];
      readonly pending: PromiseLike<IteratorResult<Seed>>;
      readonly limit: number;
    }
  | {
      readonly kind: "validating";
      readonly batch: readonly Seed[];
    };

/** Opens `run.add_seeds` as a `Sequence<Enqueued>` driven by engine `$/credit` grants. */
function openSeedStream(input: SeedStreamInput): Sequence<Enqueued> {
  return new Sequence<Enqueued>({
    open: (opened) => {
      const params: RunAddSeedsParams = {
        runId: input.runId,
        ...(input.attempt === undefined ? {} : { attempt: input.attempt }),
      };
      const wireParams = toWire(params, { type: "RunAddSeedsParams" }, foxhoundWire.types);

      let engineCredits = 0;
      let consumerRoom = 0;
      let pumping = false;
      let ended = false;
      let stopped = false;
      let failStream: ((error: unknown) => void) | undefined;
      const localAbort = new AbortController();
      const streamSignal =
        opened.signal === undefined
          ? localAbort.signal
          : AbortSignal.any([opened.signal, localAbort.signal]);
      const iterator = seedIterator(input.source);

      const isStopped = (): boolean => stopped;
      const canPump = (): boolean =>
        engineCredits > 0 && consumerRoom > 0 && !ended && !isStopped();

      const finishOnAbort = (): void => {
        if (stopped) return;
        stopped = true;
        void closeIterator(iterator);
      };
      opened.signal?.addEventListener("abort", finishOnAbort, { once: true });

      const sendBatch = (batch: readonly Seed[]): void => {
        engineCredits -= batch.length;
        consumerRoom -= batch.length;
        const wireSeeds = batch.map((item) => toWire(item, { type: "Seed" }, foxhoundWire.types));
        realStream.notify?.("$/seeds", {
          id: realStream.id,
          seeds: wireSeeds,
          ...(ended ? { end: true } : {}),
        });
      };

      const abortPump = async (error: unknown): Promise<void> => {
        stopped = true;
        localAbort.abort(error);
        await closeIterator(iterator);
        failStream?.(error);
      };

      const collectAsyncBatch = async (batch: Seed[], limit: number): Promise<void> => {
        while (!ended && batch.length < limit && !isStopped()) {
          const next = iterator.next();
          const step = isPromiseLike(next) ? await next : next;
          if (step.done === true) {
            ended = true;
            break;
          }
          batch.push(step.value);
        }
      };

      const validateAndSendAsync = async (
        batch: readonly Seed[],
        options: { readonly checkedStartable: boolean },
      ): Promise<void> => {
        if (isStopped() || (batch.length === 0 && !ended)) return;
        if (input.crawl !== undefined && batch.length > 0) {
          if (!options.checkedStartable) {
            checkCrawlStartable(input.crawl, batch);
          }
          if (crawlHasPayloadSchemas(input.crawl)) {
            await checkSeedPayloads(input.crawl, batch);
          }
        }
        if (!isStopped()) {
          sendBatch(batch);
        }
      };

      const finishAsyncPump = async (handoff: AsyncPumpHandoff): Promise<void> => {
        try {
          switch (handoff.kind) {
            case "collecting": {
              const first = await handoff.pending;
              if (isStopped()) return;
              if (first.done === true) {
                ended = true;
              } else {
                handoff.batch.push(first.value);
              }
              await collectAsyncBatch(handoff.batch, handoff.limit);
              await validateAndSendAsync(handoff.batch, { checkedStartable: false });
              break;
            }
            case "validating": {
              await validateAndSendAsync(handoff.batch, { checkedStartable: true });
              break;
            }
            default: {
              const exhaustive: never = handoff;
              return exhaustive;
            }
          }
          while (canPump()) {
            const limit = Math.min(engineCredits, consumerRoom, SEED_BATCH_MAX);
            const batch: Seed[] = [];
            await collectAsyncBatch(batch, limit);
            if (isStopped() || (batch.length === 0 && !ended)) break;
            await validateAndSendAsync(batch, { checkedStartable: false });
          }
        } catch (error) {
          await abortPump(error);
        } finally {
          pumping = false;
        }
      };

      const pump = (): void => {
        if (pumping || ended || isStopped()) return;
        pumping = true;
        let handedOff = false;
        try {
          while (canPump()) {
            const limit = Math.min(engineCredits, consumerRoom, SEED_BATCH_MAX);
            const batch: Seed[] = [];
            while (batch.length < limit && !isStopped()) {
              const next = iterator.next();
              if (isPromiseLike(next)) {
                handedOff = true;
                void finishAsyncPump({ kind: "collecting", batch, pending: next, limit });
                return;
              }
              if (next.done === true) {
                ended = true;
                break;
              }
              batch.push(next.value);
            }
            if (isStopped()) break;
            if (batch.length === 0 && !ended) break;
            if (input.crawl !== undefined && batch.length > 0) {
              checkCrawlStartable(input.crawl, batch);
              if (crawlHasPayloadSchemas(input.crawl)) {
                handedOff = true;
                void finishAsyncPump({ kind: "validating", batch });
                return;
              }
            }
            sendBatch(batch);
          }
        } catch (error) {
          void abortPump(error);
        } finally {
          if (!handedOff) {
            pumping = false;
          }
        }
      };
      const resume = (): void => {
        if (canPump()) {
          pump();
        }
      };

      const realStream = input.connection.stream("run.add_seeds", wireParams, {
        signal: streamSignal,
        notified: (method, raw) => {
          if (stopped) return;
          if (
            method === "$/credit" &&
            typeof raw === "object" &&
            raw !== null &&
            "credits" in raw
          ) {
            const granted = Reflect.get(raw, "credits");
            if (typeof granted === "number" && granted > 0) {
              engineCredits += granted;
              resume();
            }
            return;
          }
          if (
            method === "$/enqueued" &&
            typeof raw === "object" &&
            raw !== null &&
            "answers" in raw
          ) {
            const rawAnswers = Reflect.get(raw, "answers");
            if (Array.isArray(rawAnswers)) {
              for (const item of rawAnswers) {
                // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- engine `$/enqueued` carries `Enqueued` answers per catalog.
                const decoded = fromWire(
                  item,
                  { type: "Enqueued" },
                  foxhoundWire.types,
                ) as Enqueued;
                opened.notified?.(FOLLOWED_VALUE, decoded);
              }
            }
          }
        },
      });

      const localFailure = new Promise<never>((_resolve, reject) => {
        failStream = reject;
      });
      // Prevent unhandled rejection if `realStream.result` wins the race first.
      localFailure.catch(() => undefined);

      const result = Promise.race([realStream.result, localFailure]).finally(() => {
        stopped = true;
        opened.signal?.removeEventListener("abort", finishOnAbort);
        // Settle the losing sentinel promise so async-leak tracking does not report it as unsettled.
        failStream?.(undefined);
        void closeIterator(iterator);
      });

      return {
        result,
        // Sequence grants consumer room as answers are read; engine credits flow via `$/credit`.
        grant: (n) => {
          consumerRoom += n;
          resume();
        },
      };
    },
    itemOf: (method, params) => {
      if (method !== FOLLOWED_VALUE) return undefined;
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `FOLLOWED_VALUE` carries the decoded `Enqueued` from above.
      return params as Enqueued;
    },
    credits: MAX_QUEUED_ANSWERS,
    regrant: SEED_BATCH_MAX,
    signal: input.signal,
  });
}
