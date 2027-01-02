// Foxhound's real TypeScript handled crawl (`#2857`, `#4777`) using
// `@goodfetch/foxhound` directly under Node.js.
//
// Runs the declared TypeScript handler once per expected page on
// `article.localhost`, reads all twenty fields in one `page.read` (`#2857`;
// `#2859` preserves a separate field-by-field getter reading), pushes one
// Record per page into the named Dataset, enqueues the page's links, drains
// every committed Record through `#4775`'s fixed-snapshot `dataset.page`
// (`through` pinned on page 1, `after` cursor advancing past 1,000 items),
// closes the Attached engine cleanly before recording `close_completed_ms`,
// and serializes the delivery result inside Node so Node,
// serialization, the Attached engine, and any Chrome descendants are all
// charged in the trial's process tree. The Rust adapter adds the HTTP
// controls only for jobs the engine confirmed receiving.
import { performance } from "node:perf_hooks";
import process from "node:process";
import { createInterface } from "node:readline";
import { parseArgs } from "node:util";

import { isEngineReplyError } from "../../../sdks/typescript/collie-client/src/goodfetch-error.ts";
import {
  Crawl,
  EngineExitedError,
  EngineOutputInvalidError,
  Foxhound,
  seed,
  type CrawlRunReport,
  type FoxhoundConnectOptions,
  type FoxhoundSettings,
  type PageField,
} from "../../../sdks/typescript/foxhound/src/index.ts";

const DATASET_PAGE_MAX_LIMIT = 1_000;
const HANDLED_MODE_READ = "read";
const HANDLED_MODE_GETTERS = "getters";

interface HandledJobArgs {
  readonly url: string;
  readonly settings: FoxhoundSettings;
  readonly runId: string;
  readonly datasetName: string;
  readonly mode: typeof HANDLED_MODE_READ;
}

type CliMode = (
  | { readonly kind: "cold"; readonly args: HandledJobArgs }
  | { readonly kind: "warm" }
) & {
  readonly connection: FoxhoundConnectOptions;
};

type HandledConnectionLike = Pick<Foxhound, "startCrawl" | "call">;

interface SnapshotPageRecord {
  readonly number: number;
  readonly url: string;
  readonly value: Readonly<Record<string, unknown>>;
}

interface SnapshotPageReply {
  readonly records: readonly SnapshotPageRecord[];
  readonly through: number;
  readonly next: number | null;
}

interface AdapterItem {
  readonly url: string;
  readonly status: number;
  readonly title?: string | undefined;
  readonly format: "fields";
  readonly fields: Readonly<Record<string, unknown>>;
  readonly bytes: number;
}

interface DeliveryTiming {
  readonly first_result_ms: number | null;
  readonly last_consumed_ms: number | null;
  readonly close_completed_ms: number;
  readonly steady_rate_per_sec: number | null;
}

interface HandledTrialOutput {
  readonly ok: boolean;
  readonly crawl_dispatched: boolean;
  readonly error: string | null;
  /** A failed cold close stops further dispatch even after a complete negative reply. */
  readonly teardown_error?: string | undefined;
  readonly pages_fetched: number;
  readonly items: readonly AdapterItem[];
  readonly browser_launched: boolean;
  readonly elapsed_ms: number;
  readonly delivery_timing: DeliveryTiming;
  readonly handler_calls: number;
  readonly handled_mode: string;
}

function isRecord(value: unknown): value is Readonly<Record<string, unknown>> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** The element `selector` matches, read as its text, or its `attribute`. */
function css(selector: string, attribute?: string): PageField {
  return {
    locator: { kind: "css", selector },
    ...(attribute === undefined ? {} : { attribute }),
  };
}

const ITEM = "article.item";
const childSelector = (index: number): string => `ul.pages > li:nth-child(${index}) > a`;

/** All twenty independently verified fields of an `article.localhost` page (`#2317`, `#4777`). */
export const HANDLED_FIELDS: Readonly<Record<string, PageField>> = {
  title: css("title"),
  name: css(`${ITEM} > h1.name`),
  id: css(ITEM, "data-id"),
  home: css("nav > a", "href"),
  home_label: css("nav > a"),
  header: css("header > p"),
  nav: css("nav > p"),
  footer: css("footer > p"),
  first_child: css(childSelector(1), "href"),
  first_child_name: css(childSelector(1)),
  second_child: css(childSelector(2), "href"),
  second_child_name: css(childSelector(2)),
  paragraph_1: css(`${ITEM} > p:nth-of-type(1)`),
  paragraph_2: css(`${ITEM} > p:nth-of-type(2)`),
  paragraph_3: css(`${ITEM} > p:nth-of-type(3)`),
  paragraph_4: css(`${ITEM} > p:nth-of-type(4)`),
  paragraph_5: css(`${ITEM} > p:nth-of-type(5)`),
  paragraph_6: css(`${ITEM} > p:nth-of-type(6)`),
  paragraph_7: css(`${ITEM} > p:nth-of-type(7)`),
  paragraph_8: css(`${ITEM} > p:nth-of-type(8)`),
};

function parseDatasetPageReply(raw: unknown): SnapshotPageReply {
  if (!isRecord(raw)) {
    throw new Error("dataset.page reply was not an object");
  }
  const through = raw["through"];
  if (typeof through !== "number" || !Number.isInteger(through) || through < 0) {
    throw new Error("dataset.page reply missing integer `through`");
  }
  const rawNext = raw["next"];
  let next: number | null;
  if (rawNext === undefined || rawNext === null) {
    next = null;
  } else if (typeof rawNext === "number" && Number.isInteger(rawNext) && rawNext >= 0) {
    next = rawNext;
  } else {
    throw new Error("dataset.page reply had invalid `next` cursor");
  }
  const rawRecords = raw["records"];
  if (!Array.isArray(rawRecords)) {
    throw new Error("dataset.page reply missing `records` array");
  }
  const records: SnapshotPageRecord[] = [];
  for (const entry of rawRecords) {
    if (!isRecord(entry)) {
      throw new Error("dataset.page record entry was not an object");
    }
    const number = entry["number"];
    if (typeof number !== "number" || !Number.isInteger(number) || number < 1) {
      throw new Error("dataset.page record missing positive integer `number`");
    }
    const value = entry["value"];
    if (!isRecord(value)) {
      throw new Error(`dataset.page record #${number} missing object \`value\``);
    }
    const urlValue =
      typeof entry["url"] === "string" && entry["url"].length > 0
        ? entry["url"]
        : typeof value["url"] === "string" && value["url"].length > 0
          ? value["url"]
          : "";
    if (urlValue.length === 0) {
      throw new Error(`dataset.page record #${number} missing \`url\``);
    }
    records.push({ number, url: urlValue, value });
  }
  return { records, through, next };
}

export interface DrainedHandledSnapshot {
  readonly items: readonly AdapterItem[];
  readonly fixedThrough: number;
  readonly pagesRead: number;
  readonly firstResultMs: number | null;
  readonly lastConsumedMs: number | null;
}

/**
 * Drains every committed Record from one pinned `dataset.page` snapshot
 * (`#4775` + `#4777`), pinning `through` on page 1 and rejecting drifted
 * bounds, non-monotonic numbers, and missing/repeated/non-advancing cursors.
 */
export async function drainHandledSnapshot(
  fetchPage: (params: {
    readonly after?: number | undefined;
    readonly through?: number | undefined;
    readonly limit: number;
  }) => Promise<unknown>,
  startedMs: number,
  pageLimit: number = DATASET_PAGE_MAX_LIMIT,
  statusByUrl?: ReadonlyMap<string, number>,
): Promise<DrainedHandledSnapshot> {
  const limit = Math.max(1, Math.min(DATASET_PAGE_MAX_LIMIT, pageLimit));
  let after: number | undefined;
  let fixedThrough: number | undefined;
  let lastSeenNumber: number | undefined;
  let pagesRead = 0;
  let firstResultMs: number | null = null;
  let lastConsumedMs: number | null = null;
  const seenCursors = new Set<number>();
  const items: AdapterItem[] = [];

  for (;;) {
    if (fixedThrough !== undefined) {
      const maxPages = Math.floor(fixedThrough / limit) + 2;
      if (pagesRead >= maxPages) {
        throw new Error(
          `dataset.page exceeded maximum page bound (${pagesRead} pages for through=${fixedThrough})`,
        );
      }
    }
    const rawReply = await fetchPage({
      ...(after === undefined ? {} : { after }),
      ...(fixedThrough === undefined ? {} : { through: fixedThrough }),
      limit,
    });
    pagesRead += 1;
    const page = parseDatasetPageReply(rawReply);

    if (fixedThrough === undefined) {
      fixedThrough = page.through;
    } else if (page.through !== fixedThrough) {
      throw new Error(
        `dataset.page snapshot upper bound drifted from ${fixedThrough} to ${page.through}`,
      );
    }

    let pageLastNumber: number | undefined;
    for (const rec of page.records) {
      if (rec.number > fixedThrough) {
        throw new Error(
          `dataset.page returned record #${rec.number} past pinned snapshot through=${fixedThrough}`,
        );
      }
      if (lastSeenNumber !== undefined && rec.number <= lastSeenNumber) {
        throw new Error(
          `dataset.page record number ${rec.number} did not advance past ${lastSeenNumber}`,
        );
      }
      lastSeenNumber = rec.number;
      pageLastNumber = rec.number;
      const title = typeof rec.value["title"] === "string" ? rec.value["title"] : undefined;
      items.push({
        url: rec.url,
        status: statusByUrl?.get(rec.url) ?? 0,
        ...(title === undefined ? {} : { title }),
        format: "fields",
        fields: rec.value,
        // Reading the HTTP body solely for metrology would add an extra SDK call.
        bytes: 0,
      });
      firstResultMs ??= performance.now() - startedMs;
    }

    if (pageLastNumber !== undefined) {
      lastConsumedMs = items.length === 1 ? firstResultMs : performance.now() - startedMs;
    }

    if (page.next !== null) {
      if (pageLastNumber === undefined) {
        throw new Error(
          `dataset.page returned an empty page with continuation cursor ${page.next}`,
        );
      }
      if (seenCursors.has(page.next)) {
        throw new Error(`dataset.page repeated continuation cursor ${page.next}`);
      }
      seenCursors.add(page.next);
      if (after !== undefined && page.next <= after) {
        throw new Error(
          `dataset.page continuation cursor ${page.next} did not advance past ${after}`,
        );
      }
      if (page.next > fixedThrough) {
        throw new Error(
          `dataset.page continuation cursor ${page.next} exceeded pinned snapshot through=${fixedThrough}`,
        );
      }
      if (page.next !== pageLastNumber) {
        throw new Error(
          `dataset.page continuation cursor ${page.next} did not match page tail record #${pageLastNumber}`,
        );
      }
      after = page.next;
    } else {
      const seen = lastSeenNumber ?? 0;
      if (fixedThrough > 0 && seen < fixedThrough) {
        throw new Error(
          `dataset.page omitted continuation cursor at record #${seen} before pinned snapshot through=${fixedThrough}`,
        );
      }
      return {
        items,
        fixedThrough,
        pagesRead,
        firstResultMs,
        lastConsumedMs,
      };
    }
  }
}

function computeSteadyRatePerSec(
  deliveredCount: number,
  firstResultMs: number | null,
  lastConsumedMs: number | null,
): number | null {
  if (
    deliveredCount < 2 ||
    firstResultMs === null ||
    lastConsumedMs === null ||
    !Number.isFinite(firstResultMs) ||
    !Number.isFinite(lastConsumedMs) ||
    firstResultMs < 0 ||
    lastConsumedMs <= firstResultMs
  ) {
    return null;
  }
  return (deliveredCount - 1) / ((lastConsumedMs - firstResultMs) / 1000);
}

function validateHandledMode(mode: string): typeof HANDLED_MODE_READ {
  if (mode === HANDLED_MODE_GETTERS) {
    throw new Error(
      "handled `--mode getters` belongs to the separate getter reading tracked in #2859 (blocked on TypeScript getters #724/#1296)",
    );
  }
  if (mode !== HANDLED_MODE_READ) {
    throw new Error(`unsupported handled mode \`${mode}\` (expected \`${HANDLED_MODE_READ}\`)`);
  }
  return HANDLED_MODE_READ;
}

function parseCliArgs(argv: readonly string[]): CliMode {
  const { values } = parseArgs({
    args: [...argv],
    options: {
      warm: { type: "boolean", default: false },
      "connect-timeout-ms": { type: "string" },
      url: { type: "string" },
      settings: { type: "string" },
      run: { type: "string" },
      dataset: { type: "string" },
      mode: { type: "string", default: HANDLED_MODE_READ },
    },
    strict: true,
  });
  // Bind the SDK's hello to the job that opens the engine. A working
  // directory project must never supply another settings layer.
  const limit = values["connect-timeout-ms"];
  const connection = { project: null, timeout: limit === undefined ? undefined : Number(limit) };
  if (values.warm) {
    return { kind: "warm", connection };
  }
  const { url, settings, run: runId, dataset: datasetName, mode } = values;
  if (
    url === undefined ||
    settings === undefined ||
    runId === undefined ||
    datasetName === undefined
  ) {
    throw new Error(
      "usage: node handled.ts [--connect-timeout-ms <ms>] (--warm | --url <url> --settings <json> --run <run id> --dataset <name> [--mode read])",
    );
  }
  const validatedMode = validateHandledMode(mode);
  const parsed: unknown = JSON.parse(settings);
  if (!isRecord(parsed)) {
    throw new Error("--settings takes a JSON object of the Run's settings");
  }
  return {
    kind: "cold",
    connection,
    args: {
      url,
      settings: parsed,
      runId,
      datasetName,
      mode: validatedMode,
    },
  };
}

function parseWarmJobLine(line: string): HandledJobArgs | "quit" {
  const raw: unknown = JSON.parse(line);
  if (!isRecord(raw)) {
    throw new Error("warm handled job line must be a JSON object");
  }
  if (raw["type"] === "quit" || raw["cmd"] === "quit") {
    return "quit";
  }
  const url = raw["url"];
  const settings = raw["settings"];
  const runId = raw["runId"];
  const datasetName = raw["datasetName"];
  const modeRaw = typeof raw["mode"] === "string" ? raw["mode"] : HANDLED_MODE_READ;
  if (typeof url !== "string" || url.length === 0) {
    throw new Error("warm handled job missing non-empty `url`");
  }
  if (!isRecord(settings)) {
    throw new Error("warm handled job missing object `settings`");
  }
  if (typeof runId !== "string" || runId.length === 0) {
    throw new Error("warm handled job missing non-empty `runId`");
  }
  if (typeof datasetName !== "string" || datasetName.length === 0) {
    throw new Error("warm handled job missing non-empty `datasetName`");
  }
  return {
    url,
    settings,
    runId,
    datasetName,
    mode: validateHandledMode(modeRaw),
  };
}

type HandledOutcome = { readonly report: CrawlRunReport } | { readonly error: string };

function handledFailure(error: unknown, lifecycle: CliMode["kind"]): string {
  if (
    lifecycle === "warm" &&
    (error instanceof EngineExitedError || error instanceof EngineOutputInvalidError)
  ) {
    throw error;
  }
  return error instanceof Error ? error.message : String(error);
}

export async function runHandledCrawlOnConnection(
  foxhound: HandledConnectionLike,
  args: HandledJobArgs,
  startedMs: number = performance.now(),
  lifecycle: CliMode["kind"] = "cold",
): Promise<HandledTrialOutput> {
  const crawl = new Crawl();
  const page = crawl.label("page");
  const pages = crawl.dataset<Readonly<Record<string, unknown>>>(args.datasetName);

  let handlerCalls = 0;
  let observedBrowser = false;
  const statusByUrl = new Map<string, number>();
  crawl.handle(page, async (context) => {
    handlerCalls += 1;
    // An automatic escalation can run the handler on both HTTP and a browser
    // even when the final usage report records zero browser time.
    const tier = context.tier();
    observedBrowser ||= tier === "browser" || tier === "light_browser" || tier === "browser_fetch";
    statusByUrl.set(context.response.url(), context.response.status());
    const { values: read } = await context.page.read(HANDLED_FIELDS);
    await context.push(pages, read);
    await context.enqueueLinks(context.page.locator("ul.pages a, nav > a"), page);
  });

  let outcome: HandledOutcome;
  let crawlDispatched = false;
  try {
    const run = await foxhound.startCrawl(crawl, {
      seeds: [seed(args.url, page)],
      runId: args.runId,
      settings: args.settings,
    });
    crawlDispatched = true;
    outcome = { report: await run.finish() };
  } catch (err: unknown) {
    // The SDK's onDispatch runs before the transport write. Only a reply
    // confirms receipt, including an engine refusal of crawl.start.
    crawlDispatched ||= isEngineReplyError(err);
    outcome = { error: handledFailure(err, lifecycle) };
  }
  return finishHandledTrial({
    outcome,
    crawlDispatched,
    lifecycle,
    startedMs,
    handlerCalls,
    observedBrowser,
    statusByUrl,
    mode: args.mode,
    fetchPage: ({ after, through, limit }) =>
      foxhound.call("dataset.page", {
        run_id: args.runId,
        dataset: args.datasetName,
        limit,
        ...(after === undefined ? {} : { after }),
        ...(through === undefined ? {} : { through }),
      }),
  });
}

/** Preserve usage on failed trials and drain only complete crawls with request counts. */
async function finishHandledTrial({
  outcome,
  crawlDispatched,
  lifecycle,
  startedMs,
  handlerCalls,
  observedBrowser,
  statusByUrl,
  mode,
  fetchPage,
}: {
  readonly outcome: HandledOutcome;
  readonly crawlDispatched: boolean;
  readonly lifecycle: CliMode["kind"];
  readonly startedMs: number;
  readonly handlerCalls: number;
  readonly observedBrowser: boolean;
  readonly statusByUrl: ReadonlyMap<string, number>;
  readonly mode: HandledJobArgs["mode"];
  readonly fetchPage: Parameters<typeof drainHandledSnapshot>[0];
}): Promise<HandledTrialOutput> {
  let drained: DrainedHandledSnapshot | undefined;
  let pagesSucceeded = 0;
  let browserLaunched = observedBrowser;
  let failureMessage: string | null = null;
  if ("error" in outcome) {
    failureMessage = outcome.error;
  } else {
    const { report } = outcome;
    try {
      browserLaunched ||= report.usage.browserTime > 0;
      pagesSucceeded = report.requests?.succeeded ?? 0;
      if (report.lifecycle !== "finished" || report.completeness !== "complete") {
        failureMessage = `Foxhound handled crawl did not finish complete: lifecycle=${report.lifecycle}, completeness=${report.completeness}`;
      } else if (report.requests === undefined || report.requests === null) {
        failureMessage = "Foxhound handled crawl finished without request counts";
      } else {
        drained = await drainHandledSnapshot(
          fetchPage,
          startedMs,
          DATASET_PAGE_MAX_LIMIT,
          statusByUrl,
        );
      }
    } catch (err: unknown) {
      failureMessage = handledFailure(err, lifecycle);
    }
  }

  const items = drained?.items ?? [];
  const firstResultMs = drained?.firstResultMs ?? null;
  const lastConsumedMs = drained?.lastConsumedMs ?? null;
  const steadyRatePerSec = computeSteadyRatePerSec(items.length, firstResultMs, lastConsumedMs);
  if (failureMessage === null) {
    const failed = items.find((item) => item.status !== 200);
    if (failed !== undefined) {
      failureMessage = `Foxhound handled response for ${failed.url} has status ${failed.status}`;
    } else if (
      items.length === 0 ||
      handlerCalls !== items.length ||
      pagesSucceeded !== items.length ||
      statusByUrl.size !== items.length
    ) {
      failureMessage = `Foxhound handled delivered ${items.length} records for ${pagesSucceeded} pages, ${handlerCalls} callbacks and ${statusByUrl.size} distinct responses`;
    }
  }

  const closeCompletedMs = performance.now() - startedMs;
  return {
    ok: failureMessage === null,
    crawl_dispatched: crawlDispatched,
    error: failureMessage,
    pages_fetched: pagesSucceeded,
    items,
    browser_launched: browserLaunched,
    elapsed_ms: closeCompletedMs,
    delivery_timing: {
      first_result_ms: firstResultMs,
      last_consumed_ms: lastConsumedMs,
      close_completed_ms: closeCompletedMs,
      steady_rate_per_sec: steadyRatePerSec,
    },
    handler_calls: handlerCalls,
    handled_mode: mode,
  };
}

async function runHandledCrawl(
  args: HandledJobArgs,
  connection: FoxhoundConnectOptions,
): Promise<HandledTrialOutput> {
  const startedMs = performance.now();
  const foxhound = await Foxhound.connect(connection);
  let output: HandledTrialOutput;
  let closeError: string | undefined;
  try {
    output = await runHandledCrawlOnConnection(foxhound, args, startedMs);
  } finally {
    try {
      await foxhound.close();
    } catch (err: unknown) {
      // A failed cleanup after run.finish must not discard the job's evidence.
      closeError = handledFailure(err, "cold");
    }
  }
  const closeCompletedMs = performance.now() - startedMs;
  if (closeError !== undefined) {
    const detail = `Foxhound close failed (${closeError})`;
    output = {
      ...output,
      ok: false,
      error: output.error === null ? detail : `${output.error}; ${detail}`,
      teardown_error: detail,
    };
  }
  return {
    ...output,
    elapsed_ms: closeCompletedMs,
    delivery_timing: {
      ...output.delivery_timing,
      close_completed_ms: closeCompletedMs,
    },
  };
}

export async function runWarmHandledLoop(
  foxhound: HandledConnectionLike,
  lines: AsyncIterable<string>,
  writeLine: (line: string) => void,
): Promise<void> {
  for await (const rawLine of lines) {
    const startedMs = performance.now();
    const trimmed = rawLine.trim();
    if (trimmed.length === 0) {
      continue;
    }
    const parsed = parseWarmJobLine(trimmed);
    if (parsed === "quit") {
      break;
    }
    const result = await runHandledCrawlOnConnection(foxhound, parsed, startedMs, "warm");
    writeLine(JSON.stringify(result));
  }
}

async function runWarmHandledMain(connection: FoxhoundConnectOptions): Promise<void> {
  const foxhound = await Foxhound.connect(connection);
  const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
  try {
    await runWarmHandledLoop(foxhound, rl, (line) => {
      process.stdout.write(`${line}\n`);
    });
  } finally {
    rl.close();
    await foxhound.close();
  }
}

const isEntrypoint =
  process.argv[1] !== undefined &&
  (process.argv[1].endsWith("/handled.ts") || process.argv[1].endsWith("\\handled.ts"));

if (isEntrypoint) {
  const cli = parseCliArgs(process.argv.slice(2));
  if (cli.kind === "warm") {
    await runWarmHandledMain(cli.connection);
  } else {
    const result = await runHandledCrawl(cli.args, cli.connection);
    process.stdout.write(`${JSON.stringify(result)}\n`);
  }
}
