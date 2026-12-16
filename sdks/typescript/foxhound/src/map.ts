// Discovery map (`crawl.map`, spec #4753, #4822): maps allowed sitemaps and
// seed HTTP HTML without visiting candidates, returning classified candidates,
// source statuses, and bounded omissions.
import type { Caller } from "@goodfetch/collie-client/generated";
import { timeoutOf, warnEntry, type ClientConnection } from "@goodfetch/collie-client/runtime";
import {
  foxhoundOperations,
  type CrawlMapParams,
  type CrawlMapResult,
  type FoxhoundOperationTypes,
  type MapLimits,
  type MapPriority,
  type MapSources,
} from "./generated/index.ts";
import {
  settingsOnWire,
  warnDeprecatedSettings,
  type CrawlSettings,
} from "./generated/settings.ts";

/** What `Foxhound.map` takes: discovery sources, independent bounds, optional priority, pagination, and settings. */
export interface MapOptions {
  /** Which discovery sources to read (`sitemaps_and_seed` or `sitemaps_only`). */
  readonly sources?: MapSources | undefined;
  /** Independent sitemap depth, request, byte, and candidate limits. */
  readonly mapLimits?: MapLimits | undefined;
  /** Optional deterministic presentation-priority rules (zero cost when omitted). */
  readonly priority?: MapPriority | undefined;
  /** Pagination cursor from an earlier page's `next` field. */
  readonly after?: string | undefined;
  /** Maximum candidates returned on this page. */
  readonly limit?: number | undefined;
  /** Maximum serialized candidate bytes returned on this page. */
  readonly maxBytes?: number | undefined;
  /**
   * How long discovery may last, in milliseconds, overriding `timeout.run`;
   * `null` for no timeout (ADR 0080).
   */
  readonly timeout?: number | null | undefined;
  /** Run-scoped settings, Collie's and Foxhound's, nested by camelCase segment. */
  readonly settings?: CrawlSettings | undefined;
  /** Cancels the wait for `crawl.map` to answer. */
  readonly signal?: AbortSignal | undefined;
}

/** Sends `crawl.map` on `connection` and returns its structured result. */
export async function mapSite(
  connection: ClientConnection,
  calls: Caller<FoxhoundOperationTypes>,
  url: string,
  options: MapOptions,
): Promise<CrawlMapResult> {
  warnEntry(foxhoundOperations, "crawl.map");
  options.signal?.throwIfAborted();
  const settings = settingsOnWire(options.settings);
  const timeout = timeoutOf(options.timeout, "timeout.run");
  const project = connection.project();
  const params: CrawlMapParams = {
    url,
    ...(options.sources === undefined ? {} : { sources: options.sources }),
    ...(options.mapLimits === undefined ? {} : { mapLimits: options.mapLimits }),
    ...(options.priority === undefined ? {} : { priority: options.priority }),
    ...(options.after === undefined ? {} : { after: options.after }),
    ...(options.limit === undefined ? {} : { limit: options.limit }),
    ...(options.maxBytes === undefined ? {} : { maxBytes: options.maxBytes }),
    ...(timeout === undefined ? {} : { timeout }),
    ...(settings === undefined ? {} : { settings }),
    ...(project === undefined ? {} : { project }),
  };
  warnDeprecatedSettings(params.settings);
  return calls.call(
    "crawl.map",
    params,
    options.signal === undefined ? {} : { signal: options.signal },
  );
}
