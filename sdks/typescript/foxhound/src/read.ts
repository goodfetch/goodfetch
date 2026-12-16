// Direct read (`crawl.read`, spec #4753, #4816): reads one URL as a
// single-seed code-free crawl without following links, returning its
// separate metadata, requested formats, extracted fields and outcome in one
// round trip.
import type { FormatsRequest, PageField, Recording } from "@goodfetch/collie-client";
import type { Caller } from "@goodfetch/collie-client/generated";
import {
  limitList,
  timeoutOf,
  warnEntry,
  type ClientConnection,
} from "@goodfetch/collie-client/runtime";
import type { FoxhoundLimits } from "./foxhound.ts";
import {
  foxhoundOperations,
  type CrawlReadParams,
  type CrawlReadResult,
  type FoxhoundOperationTypes,
} from "./generated/index.ts";
import {
  settingsOnWire,
  warnDeprecatedSettings,
  type CrawlSettings,
} from "./generated/settings.ts";

/** What `Foxhound.read` takes: optional formats, named fields, and Run-level settings and Limits. */
export interface ReadOptions {
  /**
   * The formats to read from the page, as `page.formats` takes them. When
   * omitted and `fields` is empty, defaults to Markdown (`markdown: true`).
   */
  readonly formats?: FormatsRequest | undefined;
  /**
   * Named fields read from the page beside its formats, each a CSS selector or
   * XPath expression with its Value transform. Top-level names starting with
   * `#` are reserved for the engine and refused before any visit.
   */
  readonly fields?: Readonly<Record<string, PageField>> | undefined;
  /** Names the Run for good (ADR 0102). */
  readonly runId?: string | undefined;
  /** Its tags: at most 16, each at most 64 characters (ADR 0036). */
  readonly tags?: readonly string[] | undefined;
  /** Its own Limits (ADR 0080), Foxhound's Paid fetches included. */
  readonly limits?: FoxhoundLimits | undefined;
  /**
   * How long the Run may last, in milliseconds, overriding `timeout.run` for
   * this Run; `null` for no timeout (ADR 0080). A zero, negative or
   * non-integer value fails with `setting_invalid` before anything is sent.
   */
  readonly timeout?: number | null | undefined;
  /**
   * Its settings, Collie's and Foxhound's, nested by camelCase segment
   * (ADRs 0083 and 0093).
   */
  readonly settings?: CrawlSettings | undefined;
  /** The Response recording the read replays or records (ADR 0105). */
  readonly recording?: Recording | undefined;
  /** Cancels the wait for `crawl.read` to answer. */
  readonly signal?: AbortSignal | undefined;
}

/** Sends `crawl.read` on `connection` and returns its structured result. */
export async function readUrl(
  connection: ClientConnection,
  calls: Caller<FoxhoundOperationTypes>,
  url: string,
  options: ReadOptions,
): Promise<CrawlReadResult> {
  warnEntry(foxhoundOperations, "crawl.read");
  options.signal?.throwIfAborted();
  const settings = settingsOnWire(options.settings);
  const limits = limitList(options.limits);
  const timeout = timeoutOf(options.timeout, "timeout.run");
  const prepared = await connection.prepareRecording(options.recording);
  const project = connection.project();
  const params: CrawlReadParams = {
    url,
    ...(options.formats === undefined ? {} : { formats: options.formats }),
    ...(options.fields === undefined ? {} : { fields: { ...options.fields } }),
    ...(options.runId === undefined ? {} : { runId: options.runId }),
    ...(options.tags === undefined ? {} : { tags: [...options.tags] }),
    ...(limits.length === 0 ? {} : { limits }),
    ...(timeout === undefined ? {} : { timeout }),
    ...(settings === undefined ? {} : { settings }),
    ...(prepared.recording === undefined ? {} : { recording: prepared.recording }),
    ...(prepared.recordingBytes === undefined ? {} : { recordingBytes: prepared.recordingBytes }),
    ...(project === undefined ? {} : { project }),
  };
  warnDeprecatedSettings(params.settings);
  return calls.call(
    "crawl.read",
    params,
    options.signal === undefined ? {} : { signal: options.signal },
  );
}
