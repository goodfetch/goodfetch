// J-014, "Pause a Crawl, restart the Daemon and resume it", on the
// `sdk-typescript` surface (ADRs 0063, 0075 and 0094): starts a code-free
// catalog crawl through `@goodfetch/foxhound` on the Daemon, pauses it once
// some Records are committed, restarts the Daemon, verifies the crawl is still
// paused, resumes it by its Run ID, and verifies all catalog Records once.
//
// Covers: story:3-35, row:RT-11
import { appendFileSync } from "node:fs";
import { join } from "node:path";
import {
  Crawl,
  Foxhound,
  type CrawlExtraction,
  type CrawlRun,
  type CrawlRunProgress,
  type CrawlRunReport,
  type CrawlSettings,
  type RunReport,
} from "@goodfetch/foxhound";
import {
  journey,
  taskStartUrl,
  test,
  type ProvingGroundDescription,
  type RecordedProcess,
} from "@goodfetch/test-support";
import { expect } from "vitest";

const RUN_ID = "catalog";
const BEFORE_THE_PAUSE = 3;

interface RawRecord {
  readonly number: number;
  readonly value: Readonly<Record<string, unknown>>;
}

function crawlSettings(provingGround: ProvingGroundDescription, delayMs: number): CrawlSettings {
  const resolve: Record<string, readonly string[]> = {};
  for (const [host, address] of Object.entries(provingGround.resolve)) {
    resolve[host] = [address];
  }
  return {
    fetch: { tier: "http" },
    politeness: { domain: { concurrency: 1, delay: delayMs } },
    network: { resolve },
    egress: { privateRanges: Object.keys(resolve) },
  };
}

function catalogExtraction(): CrawlExtraction {
  return {
    formats: { markdown: true },
    follow: "scope",
    fields: {
      id: { locator: { kind: "css", selector: "article.product .id" } },
      name: { locator: { kind: "css", selector: "article.product .name" } },
      price: {
        locator: { kind: "css", selector: "article.product .price" },
        attribute: "data-price",
      },
    },
  };
}

async function readCommandOutput(proc: RecordedProcess): Promise<{
  readonly code: number | null;
  readonly stdout: string;
  readonly stderr: string;
}> {
  let stdout = "";
  let stderr = "";
  proc.child.stdout.setEncoding("utf8");
  proc.child.stderr.setEncoding("utf8");
  proc.child.stdout.on("data", (chunk: string) => {
    stdout += chunk;
  });
  proc.child.stderr.on("data", (chunk: string) => {
    stderr += chunk;
  });
  proc.child.stdin.end();
  const exit = await proc.exit;
  return { code: exit.code, stdout, stderr };
}

async function daemonCommandPid(
  command: (args: readonly string[]) => RecordedProcess,
  subcommand: "start" | "restart",
): Promise<number> {
  const out = await readCommandOutput(command(["daemon", subcommand, "--json"]));
  if (out.code !== 0) {
    throw new Error(`daemon ${subcommand} failed (${String(out.code)}): ${out.stderr}`);
  }
  const parsed: unknown = JSON.parse(out.stdout);
  if (typeof parsed !== "object" || parsed === null) {
    throw new TypeError(`expected daemon status object, got ${out.stdout}`);
  }
  const pid = Reflect.get(parsed, "pid");
  if (typeof pid !== "number") {
    throw new TypeError(`expected numeric pid in ${out.stdout}`);
  }
  return pid;
}

function extractProducts(records: readonly RawRecord[]): ReadonlyArray<{
  readonly id: string;
  readonly name: string;
  readonly price: string;
}> {
  const out: Array<{ readonly id: string; readonly name: string; readonly price: string }> = [];
  for (const record of records) {
    const id = record.value["id"];
    const name = record.value["name"];
    const price = record.value["price"];
    if (typeof id === "string" && typeof name === "string" && typeof price === "string") {
      out.push({ id, name, price });
    }
  }
  return out;
}

test(
  "J-014@sdk-typescript",
  {
    tags: ["hermetic", "J-014", "sdk-typescript", "story:3-35", "row:RT-11"],
  },
  journey(async (run) => {
    const provingGround = run.provingGround;
    if (provingGround === undefined) {
      throw new Error("J-014 requires a Proving ground");
    }
    const home = run.env.GOODFETCH_HOME;
    if (home === undefined) {
      throw new Error("GOODFETCH_HOME must be set");
    }
    appendFileSync(join(home, "0.0", "configuration.toml"), "\ndaemon.idle_timeout = 60000\n");

    const schemaCrawl = new Crawl();
    const pages = schemaCrawl.dataset<Record<string, unknown>>("pages");

    let pid1 = 0;
    let pid2 = 0;
    let firstClient: Foxhound | undefined;
    let firstRun: CrawlRun | undefined;
    let secondClient: Foxhound | undefined;
    let resumedRun: CrawlRun | undefined;
    let before: RawRecord[] = [];
    let pausedReport: RunReport | undefined;
    let afterRestart: CrawlRunProgress | undefined;
    let startedAs = "";
    let finishedReport: CrawlRunReport | undefined;
    let committed: RawRecord[] = [];

    try {
      await run.step("Start a Crawl of the catalog on the Daemon", async () => {
        pid1 = await daemonCommandPid((args) => run.command(args), "start");
        const start = await taskStartUrl(provingGround, "catalog/1");
        firstClient = await Foxhound.connect({ engine: "daemon", env: run.env });
        firstRun = await firstClient.startCrawl(
          { extraction: catalogExtraction() },
          {
            runId: RUN_ID,
            seeds: [{ url: start, label: "page" }],
            settings: crawlSettings(provingGround, 200),
          },
        );
      });

      await run.step("Pause the Crawl once it has committed some Records", async () => {
        if (firstRun === undefined) {
          throw new Error("initial crawl not started");
        }
        const collected: RawRecord[] = [];
        for await (const record of firstRun.records(pages)) {
          collected.push({ number: record.number, value: record.value });
          if (collected.length >= BEFORE_THE_PAUSE) {
            break;
          }
        }
        expect(collected).toHaveLength(BEFORE_THE_PAUSE);
        before = collected;

        pausedReport = await firstRun.pause();
        await firstRun.close();
        firstRun = undefined;
        await firstClient?.close();
        firstClient = undefined;
      });

      await run.step("Restart the Daemon", async () => {
        pid2 = await daemonCommandPid((args) => run.command(args), "restart");
      });

      await run.step("Resume the Crawl by its Run ID and let it finish", async () => {
        const start = await taskStartUrl(provingGround, "catalog/1");
        secondClient = await Foxhound.connect({ engine: "daemon", env: run.env });

        const view = await secondClient.openCrawlRun(RUN_ID);
        try {
          for await (const snapshot of view.progress()) {
            afterRestart = snapshot;
            break;
          }
        } finally {
          await view.close();
        }

        resumedRun = await secondClient.startCrawl(
          { extraction: catalogExtraction() },
          {
            runId: RUN_ID,
            seeds: [{ url: start, label: "page" }],
            settings: crawlSettings(provingGround, 0),
          },
        );
        startedAs = resumedRun.startedAs();
        finishedReport = await resumedRun.finish();

        const all: RawRecord[] = [];
        for await (const record of resumedRun.records(pages)) {
          all.push({ number: record.number, value: record.value });
        }
        committed = all;
      });

      await run.check(
        "The pause stopped the Crawl as resumable, with its Checkpoint, and returned its Run report",
        () => {
          expect(pausedReport?.runId).toBe(RUN_ID);
          expect(pausedReport?.lifecycle).toBe("stopped");
          expect(pausedReport?.stopReason).toEqual({ kind: "pause" });
          expect(pausedReport?.checkpoint?.runId).toBe(RUN_ID);
        },
      );

      await run.check(
        "After the restart the Crawl was still paused, and resuming it reached the same run rather than a new one",
        () => {
          expect(pid1).toBeGreaterThan(0);
          expect(pid2).toBeGreaterThan(0);
          expect(pid2).not.toBe(pid1);
          expect(afterRestart?.lifecycle).toBe("stopped");
          expect(afterRestart?.stopReason).toEqual({ kind: "pause" });
          expect(startedAs).toBe("resumed");
          expect(finishedReport?.runId).toBe(RUN_ID);
          expect(finishedReport?.lifecycle).toBe("finished");
        },
      );

      await run.check(
        "No Record is in the Crawl's Dataset twice, across the pause and the resume",
        () => {
          const products = extractProducts(committed);
          const ids = new Set(products.map((product) => product.id));
          const expectedNumbers = Array.from({ length: committed.length }, (_, i) => i + 1);
          expect(before.length).toBeGreaterThan(0);
          expect(before.length).toBeLessThan(committed.length);
          expect(committed.slice(0, before.length)).toEqual(before);
          expect(committed.map((record) => record.number)).toEqual(expectedNumbers);
          expect(ids.size).toBe(products.length);
        },
      );

      await run.expectTask("The oracle verifies the resumed Crawl's Records", {
        records: extractProducts(committed),
      });
    } finally {
      await resumedRun?.close().catch((err: unknown) => {
        void err;
      });
      await secondClient?.close().catch((err: unknown) => {
        void err;
      });
      await firstRun?.close().catch((err: unknown) => {
        void err;
      });
      await firstClient?.close().catch((err: unknown) => {
        void err;
      });
      await readCommandOutput(run.command(["daemon", "stop"]));
    }
  }),
);
