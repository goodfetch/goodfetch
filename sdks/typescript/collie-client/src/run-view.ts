// A view of a Run another program started (ADR 0102), such as a detached
// one, opened by `openRun()` on a Connection with no round trip. It takes no
// writer role, reads `progress()`, `report()`, `trace()` and the Key-value
// store's reads (`get`, `getBytes`, `keys`), and closing it frees only the
// view: the Run goes on.
import { basename } from "node:path";
import { saveFile } from "./file-saving.ts";
import { FOLLOWED_VALUE, followed } from "./followed.ts";
import {
  ClosedError,
  collieOperations,
  type RecordingSaved,
  type RunProgress,
  type RunReport,
  type RunTimelineParams,
  type RunTimelineResult,
} from "./generated/index.ts";
import { runtimeMessage, spelledOperation } from "./goodfetch-error.ts";
import { KeyValueStore, KeyValueStoreView, keyValueStoreHost } from "./key-value-store.ts";
import { warnEntry } from "./markers.ts";
import { holdInRealm } from "./realm.ts";
import { RunTrace } from "./run-copies.ts";
import type { RunHost } from "./run.ts";
import { Sequence } from "./sequence.ts";

let ensureOpen: (view: RunView, operation: string) => void;

export interface RunViewStopOptions {
  /** How long the engine waits for the Run to stop at its next safe point, in milliseconds. */
  readonly timeout?: number | null | undefined;
  /**
   * Continuity token (`runInstance`) of the selected Run instance. When set,
   * the applying owner verifies continuity atomically with the stop so
   * discard-and-reuse leaves any replacement Run untouched (ADR 0081).
   */
  readonly expectedInstance?: string | undefined;
  /** Cancels the stop request on the client side. */
  readonly signal?: AbortSignal | undefined;
  /** When `false`, suppresses automatic transport resend across reconnects. */
  readonly resend?: boolean | undefined;
}

/** What `RunView.timeline()` takes. */
export interface RunViewTimelineOptions {
  /** Start after this step position. */
  readonly after?: RunTimelineParams["after"] | undefined;
  /** Optional step kind filter. */
  readonly kinds?: RunTimelineParams["kinds"] | undefined;
  /** Maximum steps to return. */
  readonly limit?: RunTimelineParams["limit"] | undefined;
  /** Cancels `run.timeline` on the client side. */
  readonly signal?: AbortSignal | undefined;
}

/** A Run named by its Run ID, opened as a view: its close never stops it. */
export class RunView implements AsyncDisposable {
  static {
    ensureOpen = (view, operation) => {
      view.#ensureOpen(operation);
    };
  }

  readonly #host: RunHost;
  readonly #id: string;
  #closed = false;
  /**
   * Read-only view of the Run's Key-value store (ADRs 0102 and 0103): `get`,
   * `getBytes` and `keys`, taking no writer lock.
   */
  readonly keyValueStore: KeyValueStoreView;

  /** @internal A Connection's `openRun()` opens a view; a program never constructs one. */
  constructor(host: RunHost, id: string) {
    this.#host = host;
    this.#id = id;
    this.keyValueStore = new KeyValueStoreView(
      new KeyValueStore(
        keyValueStoreHost(host.calls, (method, params, opened) =>
          host.stream(method, params, opened),
        ),
        id,
        (operation) => {
          this.#ensureOpen(operation);
        },
      ),
    );
    holdInRealm(this);
  }

  #ensureOpen(operation: string): void {
    if (this.#closed) {
      const fix = "Open a new RunView with `openRun()` and make the call on it.";
      throw new ClosedError(
        runtimeMessage("The RunView is closed.", {
          operation: spelledOperation(this.#host.operationNames, operation),
          fix,
        }),
        { operation, fix },
      );
    }
  }

  /** The Run's ID, which names it for good. Read without a round trip. */
  id(): string {
    return this.#id;
  }

  /**
   * Reads a Run's progress: what it does and why it waits. Without `after`,
   * it answers at once; given `after`, the position of the value the reader
   * last read, it waits for a change and answers the latest value, so values
   * in between are coalesced. The value whose `last` is true ends the
   * sequence: the Run ended, and its `lifecycle` and `stop_reason` say how,
   * or no engine works it (`writer: none`) until a start with its Run ID
   * resumes it. A Run another engine works is read through that engine, the
   * owner the Run index names, and one no engine works from its committed
   * state; a read never takes the Run's writer lock. A Run ID the Run index
   * does not list fails with `run_not_found`.
   *
   * @experimental
   */
  progress(options: { readonly signal?: AbortSignal | undefined } = {}): Sequence<RunProgress> {
    warnEntry(collieOperations, "run.progress");
    this.#ensureOpen("run.progress");
    const calls = this.#host.calls;
    const id = this.#id;
    let take: (() => RunProgress | undefined) | undefined;
    return new Sequence({
      open: (opened) => {
        const reading = followed<RunProgress>(
          {
            read: async (after, signal) => {
              this.#ensureOpen("run.progress");
              const params = { runId: id, ...(after === undefined ? {} : { after }) };
              return calls.call("run.progress", params, { signal });
            },
            position: (value) => value.position,
            last: (value) => value.last,
          },
          opened,
        );
        take = reading.take;
        return reading.stream;
      },
      itemOf: (method) => (method === FOLLOWED_VALUE ? take?.() : undefined),
      credits: 1,
      regrant: 1,
      signal: options.signal,
    });
  }

  /**
   * Reads a Run's report: at once for a Run that ended, and at its end for a
   * live one, which the read never ends. A Run another engine works is read
   * through that engine, and one no engine works from its committed state,
   * never taking its writer lock. A Run that has no live writer and has not
   * ended fails with `run_interrupted`, whose `fix` names a start with its
   * Run ID, and a Run ID the Run index does not list with `run_not_found`.
   *
   * @experimental
   */
  async report(options: { readonly signal?: AbortSignal | undefined } = {}): Promise<RunReport> {
    warnEntry(collieOperations, "run.report");
    this.#ensureOpen("run.report");
    return this.#host.calls.call("run.report", { runId: this.#id }, { signal: options.signal });
  }

  /**
   * Stops a Run at its next safe point with a Checkpoint, `stopped` and
   * `incomplete` as an abort by its program, resumable by its Run ID, and
   * answers its Run report; an ended Run's report is answered as it is. By
   * default, waiting for the safe point is bounded by `timeout.close` and the
   * safe point then waits up to `timeout.close` for any running Effect bodies
   * to settle; an explicit `timeout` bounds the whole wait (or `null` for no
   * bound). Past the bound, the call fails with `deadline_exceeded` and the
   * Run still stops. A Run that ended `failed` fails the call as `run.finish`
   * does.
   *
   * Does not take the Run's writer lock (`run.stop`, ADR 0081 / ADR 0102).
   * When `expectedInstance` is provided, the applying owner checks continuity
   * atomically with the stop.
   *
   * @experimental
   */
  async stop(options: RunViewStopOptions = {}): Promise<RunReport> {
    warnEntry(collieOperations, "run.stop");
    this.#ensureOpen("run.stop");
    return this.#host.calls.call(
      "run.stop",
      {
        runId: this.#id,
        ...(options.timeout === undefined ? {} : { timeout: options.timeout }),
        ...(options.expectedInstance === undefined
          ? {}
          : { expectedInstance: options.expectedInstance }),
      },
      {
        signal: options.signal,
        resend: options.resend,
        ...(options.timeout === undefined
          ? {}
          : { deadline: { key: "timeout.close", value: options.timeout } }),
      },
    );
  }

  /**
   * Reads paged Run trace Timeline steps.
   *
   * @experimental
   */
  async timeline(options: RunViewTimelineOptions = {}): Promise<RunTimelineResult> {
    warnEntry(collieOperations, "run.timeline");
    this.#ensureOpen("run.timeline");
    return this.#host.calls.call(
      "run.timeline",
      {
        runId: this.#id,
        ...(options.after === undefined ? {} : { after: options.after }),
        ...(options.kinds === undefined ? {} : { kinds: options.kinds }),
        ...(options.limit === undefined ? {} : { limit: options.limit }),
      },
      { signal: options.signal },
    );
  }

  /**
   * Reads a Run's trace copy as recorded so far, or null when the Run keeps
   * no trace (ADRs 0102 and 0116). Returns only once the copy is whole, with
   * its size and SHA-256 digest; a write the engine cannot make fails with
   * `file_write_failed`, side `engine`, and leaves no unfinished file. Takes
   * no writer lock, so a view reads a Run no program holds without resuming
   * it. A Run ID the Run index does not list fails with `run_not_found`.
   *
   * @experimental
   */
  async trace(
    options: { readonly signal?: AbortSignal | undefined } = {},
  ): Promise<RunTrace | null> {
    warnEntry(collieOperations, "run.trace");
    this.#ensureOpen("run.trace");
    const result = await this.#host.calls.call(
      "run.trace",
      { runId: this.#id },
      { signal: options.signal },
    );
    const descriptor = result.trace ?? null;
    return descriptor === null ? null : new RunTrace(this.#host.connection, descriptor);
  }

  /**
   * Saves a Run's recorded Response recording as a WARC 1.1 file, whole or not
   * at all (ADRs 0105 and 0116). An Attached engine given the program's path
   * writes it through a hidden temporary file beside it, synced and renamed
   * over it, creating missing folders and replacing a file there; any other
   * engine writes nothing on its own machine and sends the file in `$/chunk`
   * notifications of at most 64 KiB, one per credit granted with `$/credit`,
   * for the SDK to write. A Run that recorded no responses raises
   * `recording_invalid`. Before replacement, a path that cannot be written
   * raises `path_not_writable` and full or failing storage `file_write_failed`,
   * leaving the path as it was; if folder synchronization fails after
   * replacement, raises `file_write_failed` with `replaced: true` and
   * `durability: "uncertain"`.
   *
   * @experimental
   */
  async saveRecording(
    path: string,
    options: { readonly signal?: AbortSignal | undefined } = {},
  ): Promise<RecordingSaved> {
    warnEntry(collieOperations, "recording.save_as");
    this.#ensureOpen("recording.save_as");
    return saveFile<RecordingSaved>(
      this.#host.connection,
      "recording.save_as",
      { run_id: this.#id, filename: basename(path) },
      path,
      { call: "saveRecording", signal: options.signal },
    );
  }

  /** Closes the view; idempotent. Frees only the view: the Run goes on. */
  close(): Promise<void> {
    this.#closed = true;
    return Promise.resolve();
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }
}

/** @internal Fails with `closed` if `view` is closed; for Product subclasses such as `CrawlRunView`. */
export function ensureRunViewOpen(view: RunView, operation: string): void {
  ensureOpen(view, operation);
}
