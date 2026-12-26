// J-005, "Resume a Crawl after the Daemon is killed, with no Record delivered
// twice", on the `sdk-typescript` surface (ADRs 0063, 0069, 0075 and 0094;
// spec #610 ticket #1511 and spec #582 ticket #1063): starts the Daemon, runs
// a code-free catalog crawl through `@goodfetch/foxhound` against it, reads
// Records as they arrive, kills the Daemon with SIGKILL, starts a new Daemon,
// resumes by Run ID with no Record delivered twice, checks story 1088's resume
// refusals, checks that a third start reports `nothingDone: already_ended`,
// checks `retryFailed()` on a catalog crawl, and checks `stop()` within
// `timeout.close`.
//
// Covers: story:3-23, story:6-306, story:11-1088, row:RT-10, row:RT-11, row:durability-resume
import { appendFileSync } from "node:fs";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import {
  Crawl,
  Foxhound,
  LabelUnknownError,
  RunConflictError,
  SettingNotApplicableError,
  seed,
  type CrawlExtraction,
  type CrawlRequestOutcome,
  type CrawlRun,
  type CrawlSettings,
  type PageRead,
} from "@goodfetch/foxhound";
import {
  failure,
  journey,
  taskStartUrl,
  test,
  type ProvingGroundDescription,
  type RecordedProcess,
} from "@goodfetch/test-support";
import { expect } from "vitest";

const RUN_ID = "catalog";
const BEFORE_THE_KILL = 3;

interface RawRecord {
  readonly number: number;
  readonly value: Readonly<Record<string, unknown>>;
}

function crawlSettings(provingGround: ProvingGroundDescription): CrawlSettings {
  const resolve: Record<string, readonly string[]> = {};
  for (const [host, address] of Object.entries(provingGround.resolve)) {
    resolve[host] = [address];
  }
  return {
    fetch: { tier: "http" },
    politeness: { domain: { concurrency: 1, delay: 200 } },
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

async function daemonStartPid(
  command: (args: readonly string[]) => RecordedProcess,
): Promise<number> {
  const out = await readCommandOutput(command(["daemon", "start", "--json"]));
  if (out.code !== 0) {
    throw new Error(`daemon start failed (${String(out.code)}): ${out.stderr}`);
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

function isPidAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    if (typeof error === "object" && error !== null && "code" in error && error.code === "ESRCH") {
      return false;
    }
    return true;
  }
}

async function waitUntilDaemonStopped(
  command: (args: readonly string[]) => RecordedProcess,
  pid: number,
): Promise<void> {
  const deadline = Date.now() + 15_000;
  while (Date.now() < deadline && isPidAlive(pid)) {
    await delay(25);
  }
  while (Date.now() < deadline) {
    const out = await readCommandOutput(command(["daemon", "status", "--json"]));
    if (out.code !== 0) {
      return;
    }
    const parsed: unknown = JSON.parse(out.stdout);
    if (
      typeof parsed === "object" &&
      parsed !== null &&
      (Reflect.get(parsed, "pid") === null || Reflect.get(parsed, "state") === "stopped")
    ) {
      return;
    }
    await delay(50);
  }
  throw new Error("Daemon did not stop within deadline after SIGKILL");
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

function readStringField(values: PageRead["values"], field: string): string {
  const value = values[field];
  if (typeof value !== "string") {
    throw new TypeError(`expected string field ${field}, got ${String(value)}`);
  }
  return value;
}

test(
  "J-005@sdk-typescript",
  {
    tags: [
      "hermetic",
      "J-005",
      "sdk-typescript",
      "story:3-23",
      "story:6-306",
      "story:11-1088",
      "row:RT-10",
      "row:RT-11",
      "row:durability-resume",
    ],
  },
  journey(async (run) => {
    const provingGround = run.provingGround;
    if (provingGround === undefined) {
      throw new Error("J-005 requires a Proving ground");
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
    let secondClient: Foxhound | undefined;
    let resumedRun: CrawlRun | undefined;
    let startedAs = "";
    let before: RawRecord[] = [];
    let after: RawRecord[] = [];
    let committed: RawRecord[] = [];

    try {
      await run.step("Start the Daemon", async () => {
        pid1 = await daemonStartPid((args) => run.command(args));
      });

      await run.step(
        "Start a Crawl of the catalog on the Daemon, reading its Records as they arrive",
        async () => {
          const start = await taskStartUrl(provingGround, "catalog/1");
          firstClient = await Foxhound.connect({ engine: "daemon", env: run.env });
          const started = await firstClient.startCrawl(
            { extraction: catalogExtraction() },
            {
              runId: RUN_ID,
              seeds: [{ url: start, label: "page" }],
              settings: crawlSettings(provingGround),
            },
          );
          const collected: RawRecord[] = [];
          const stream = started.records(pages);
          for await (const record of stream) {
            collected.push({ number: record.number, value: record.value });
            if (collected.length >= BEFORE_THE_KILL) {
              break;
            }
          }
          expect(collected).toHaveLength(BEFORE_THE_KILL);
          before = collected;
        },
      );

      await run.step(
        "Kill the Daemon (`kill -9`) once the Crawl has committed some Records",
        async () => {
          process.kill(pid1, "SIGKILL");
          await waitUntilDaemonStopped((args) => run.command(args), pid1);
          if (firstClient !== undefined) {
            await firstClient.close().catch((err: unknown) => {
              void err;
            });
            firstClient = undefined;
          }
        },
      );

      await run.step("Start the Daemon again and resume the Crawl by its Run ID", async () => {
        const start = await taskStartUrl(provingGround, "catalog/1");
        pid2 = await daemonStartPid((args) => run.command(args));
        secondClient = await Foxhound.connect({ engine: "daemon", env: run.env });
        resumedRun = await secondClient.startCrawl(
          { extraction: catalogExtraction() },
          {
            runId: RUN_ID,
            seeds: [{ url: start, label: "page" }],
            settings: crawlSettings(provingGround),
          },
        );
        startedAs = resumedRun.startedAs();
      });

      await run.step("Read the Crawl's Records until it finishes", async () => {
        if (resumedRun === undefined) throw new Error("resumed crawl not started");
        const lastBefore = before.at(-1)?.number;
        if (lastBefore === undefined) throw new Error("expected records before kill");
        const active = resumedRun;
        const followed: RawRecord[] = [];
        const followTask = (async () => {
          for await (const record of active.records(pages, { after: lastBefore })) {
            followed.push({ number: record.number, value: record.value });
          }
        })();
        await Promise.all([followTask, active.finish()]);
        const all: RawRecord[] = [];
        for await (const record of active.records(pages)) {
          all.push({ number: record.number, value: record.value });
        }
        after = followed;
        committed = all;
      });

      await run.check(
        "The kill lost none of the Records the Crawl committed before it: the Crawl resumed from its own state",
        () => {
          expect(committed.slice(0, before.length)).toEqual(before);
          expect(pid2).not.toBe(pid1);
          expect(pid2).toBeGreaterThan(0);
          expect(startedAs).toBe("resumed");
        },
      );

      await run.check("No Record was delivered twice, across the kill and the resume", () => {
        const delivered = [...before, ...after];
        const expectedNumbers = Array.from({ length: committed.length }, (_, i) => i + 1);
        const prods = extractProducts(committed);
        const ids = new Set(prods.map((product) => product.id));
        expect(delivered.map((r) => r.number)).toEqual(expectedNumbers);
        expect(delivered).toEqual(committed);
        expect(ids.size).toBe(prods.length);
      });

      await run.expectTask("The oracle verifies the resumed Crawl's Records", {
        records: extractProducts(committed),
      });

      await run.check(
        "Resuming with an undeclared Label fails with `label_unknown`, changed seeds or a changed Plan file fail with `run_conflict`, and a changed fixed key (`crawl.keep_url_fragment` or scope) fails with `setting_not_applicable`",
        async () => {
          if (secondClient === undefined) throw new Error("second client not connected");
          const firstUrl = await taskStartUrl(provingGround, "catalog/1");
          const secondUrl = `${firstUrl}?page=2`;
          const origin = new URL(firstUrl).origin;
          const resolve: Record<string, readonly string[]> = {};
          for (const [host, address] of Object.entries(provingGround.resolve)) {
            resolve[host] = [address];
          }
          const scoped: CrawlSettings = {
            fetch: { tier: "http" },
            network: { resolve },
            egress: { privateRanges: Object.keys(resolve) },
            politeness: { domain: { concurrency: 16, delay: 0 } },
            runState: { durability: "full" },
            crawl: {
              handler: { concurrency: 1 },
              scope: { include: [`${origin}/**`] },
            },
          };

          const { promise: firstReady, resolve: markFirstReady } = Promise.withResolvers<void>();
          const { promise: releaseFirst, resolve: letFirstFinish } = Promise.withResolvers<void>();

          const crawl = new Crawl();
          const first = crawl.label("first");
          const second = crawl.label("second");
          crawl.handle(first, async () => {
            markFirstReady();
            await releaseFirst;
          });
          crawl.handle(second, () => undefined);

          const refRunId = "j005-story-1088";
          const live = await secondClient.startCrawl(crawl, {
            runId: refRunId,
            seeds: [seed(firstUrl, first)],
            settings: scoped,
          });
          await firstReady;
          // Queue `secondUrl` behind `handler_concurrency: 1`, wait until progress shows
          // `handler_concurrency`, then wait for `live.stop()` to clear it (`HandlerRoom::Held`)
          // before releasing `first`, guaranteeing `refRunId` stops with `second` pending.
          const queuedSecond = await live.addSeed(secondUrl, second);
          expect(queuedSecond.kind).toBe("added");
          const stopProgress = live.progress();
          let stopping: ReturnType<typeof live.stop> | undefined;
          try {
            for await (const step of stopProgress) {
              const waitingOnHandler =
                step.waiting?.some((group) => group.reason === "handler_concurrency") ?? false;
              if (stopping === undefined) {
                if (waitingOnHandler) {
                  stopping = live.stop();
                }
              } else if (!waitingOnHandler) {
                break;
              }
            }
          } finally {
            stopProgress.close();
            letFirstFinish();
          }
          const stoppedRef = await (stopping ?? live.stop());
          expect(stoppedRef.lifecycle).toBe("stopped");

          // 1. Undeclared Label -> label_unknown
          const missingLabel = new Crawl();
          const mlFirst = missingLabel.label("first");
          missingLabel.handle(mlFirst, () => undefined);
          const labelErr = await failure(
            secondClient.startCrawl(missingLabel, {
              runId: refRunId,
              seeds: [seed(firstUrl, mlFirst)],
              settings: scoped,
            }),
          );
          expect(labelErr).toBeInstanceOf(LabelUnknownError);

          // 2. Changed seeds -> run_conflict
          const seedErr = await failure(
            secondClient.startCrawl(crawl, {
              runId: refRunId,
              seeds: [seed(secondUrl, first)],
              settings: scoped,
            }),
          );
          expect(seedErr).toBeInstanceOf(RunConflictError);
          if (!(seedErr instanceof RunConflictError)) {
            throw new Error("expected RunConflictError");
          }
          expect(seedErr.typedDetails?.differences).toContain("seeds");

          // 3. Changed Plan file -> run_conflict
          const planRun = await secondClient.start({
            runId: "j005-plan-conflict",
            plan: "a.plan.json",
          });
          await planRun.stop();
          const planErr = await failure(
            secondClient.start({
              runId: "j005-plan-conflict",
              plan: "b.plan.json",
            }),
          );
          expect(planErr).toBeInstanceOf(RunConflictError);
          if (!(planErr instanceof RunConflictError)) {
            throw new Error("expected RunConflictError");
          }
          expect(planErr.typedDetails?.differences).toContain("plan");

          // 4. Changed fixed keys (crawl.keep_url_fragment and scope) -> setting_not_applicable
          const fragmentErr = await failure(
            secondClient.startCrawl(crawl, {
              runId: refRunId,
              seeds: [seed(firstUrl, first)],
              settings: {
                ...scoped,
                fetch: { tier: "auto" },
                crawl: {
                  handler: { concurrency: 1 },
                  scope: { include: [`${origin}/**`] },
                  keepURLFragment: true,
                },
              },
            }),
          );
          expect(fragmentErr).toBeInstanceOf(SettingNotApplicableError);
          if (!(fragmentErr instanceof SettingNotApplicableError)) {
            throw new Error("expected SettingNotApplicableError");
          }
          expect(fragmentErr.typedDetails?.key).toBe("crawl.keep_url_fragment");
          expect(fragmentErr.fix).toBe("a new Run");

          const scopeErr = await failure(
            secondClient.startCrawl(crawl, {
              runId: refRunId,
              seeds: [seed(firstUrl, first)],
              settings: {
                ...scoped,
                crawl: {
                  handler: { concurrency: 1 },
                  scope: { include: ["https://other.test/**"] },
                },
              },
            }),
          );
          expect(scopeErr).toBeInstanceOf(SettingNotApplicableError);
          if (!(scopeErr instanceof SettingNotApplicableError)) {
            throw new Error("expected SettingNotApplicableError");
          }
          expect(scopeErr.typedDetails?.key).toBe("crawl.scope.include");
          expect(scopeErr.fix).toBe("a new Run");
        },
      );

      await run.check(
        "Starting the finished Crawl a third time under its Run ID reports `nothingDone: already_ended`",
        async () => {
          if (secondClient === undefined) throw new Error("second client not connected");
          const start = await taskStartUrl(provingGround, "catalog/1");
          const third = await secondClient.startCrawl(
            { extraction: catalogExtraction() },
            {
              runId: RUN_ID,
              seeds: [{ url: start, label: "page" }],
              settings: crawlSettings(provingGround),
            },
          );
          try {
            expect(third.startedAs()).toBe("ended");
            const thirdReport = await third.finish();
            expect(thirdReport.lifecycle).toBe("finished");
            expect(thirdReport.nothingDone).toEqual({
              reason: "already_ended",
              endedAt: thirdReport.endedAt,
            });
          } finally {
            await third.close();
          }
        },
      );

      await run.check(
        "`retryFailed()` re-admits only failed requests of a catalog crawl in the same Run and Dataset, answers how many, and commits no Record twice",
        async () => {
          if (secondClient === undefined) throw new Error("second client not connected");
          interface CatalogProduct {
            readonly id: string;
            readonly name: string;
            readonly price: string;
          }

          const start = await taskStartUrl(provingGround, "catalog/1");
          const origin = new URL(start).origin;
          const firstUrl = `${origin}/products/P-0001`;
          const secondUrl = `${origin}/products/P-0002`;
          const buildSettings = (retryMax: number): CrawlSettings => ({
            ...crawlSettings(provingGround),
            politeness: { domain: { delay: 0 } },
            crawl: {
              handler: { concurrency: 1 },
              retry: { max: retryMax },
            },
          });

          let p1Calls = 0;
          let p2Calls = 0;
          let failSecondOnce = true;

          const retryCrawl = new Crawl();
          const product = retryCrawl.label("product");
          const productsDataset = retryCrawl.dataset<CatalogProduct>("products");
          retryCrawl.handle(product, async (ctx) => {
            const { values } = await ctx.page.read({
              id: { locator: { kind: "css", selector: "article.product .id" } },
              name: { locator: { kind: "css", selector: "article.product .name" } },
              price: {
                locator: { kind: "css", selector: "article.product .price" },
                attribute: "data-price",
              },
            });
            const id = readStringField(values, "id");
            const name = readStringField(values, "name");
            const price = readStringField(values, "price");
            if (id === "P-0001") {
              p1Calls += 1;
            } else if (id === "P-0002") {
              p2Calls += 1;
              if (failSecondOnce) {
                failSecondOnce = false;
                throw new Error("transient failure on P-0002");
              }
            }
            await ctx.push(productsDataset, { id, name, price });
          });

          const retryRun = await secondClient.startCrawl(retryCrawl, {
            runId: "j005-retry-failed",
            seeds: [seed(firstUrl, product), seed(secondUrl, product)],
            settings: buildSettings(0),
          });
          try {
            const initialReport = await retryRun.finish();
            expect(initialReport.lifecycle).toBe("finished");

            const initialOutcomes: CrawlRequestOutcome[] = [];
            for await (const outcome of retryRun.outcomes()) {
              initialOutcomes.push(outcome);
            }
            const initialSucceededIds = new Set(
              initialOutcomes.filter((o) => o.kind === "succeeded").map((o) => o.request.id),
            );
            const lastBeforePosition = initialOutcomes.at(-1)?.position ?? 0;
            expect(initialSucceededIds.size).toBe(1);

            const failedBefore = await retryRun.failedRequests();
            expect(failedBefore).toHaveLength(1);
            expect(failedBefore[0]?.request.url.endsWith("/products/P-0002")).toBe(true);
            const failedIds = new Set(failedBefore.map((o) => o.request.id));

            const readmitted = await retryRun.retryFailed({ settings: buildSettings(1) });
            expect(readmitted).toBe(failedBefore.length);

            const afterReport = await retryRun.finish();
            expect(afterReport.lifecycle).toBe("finished");

            const afterOutcomes: CrawlRequestOutcome[] = [];
            for await (const outcome of retryRun.outcomes({ after: lastBeforePosition })) {
              afterOutcomes.push(outcome);
            }
            const afterIds = new Set(afterOutcomes.map((o) => o.request.id));
            const retriedSucceeded = new Set(
              afterOutcomes.filter((o) => o.kind === "succeeded").map((o) => o.request.id),
            );
            for (const id of initialSucceededIds) {
              expect(afterIds.has(id)).toBe(false);
            }
            expect(retriedSucceeded).toEqual(failedIds);
            expect(p1Calls).toBe(1);
            expect(p2Calls).toBe(2);

            const records: CatalogProduct[] = [];
            for await (const record of retryRun.records(productsDataset)) {
              records.push(record.value);
            }
            expect(records).toHaveLength(2);
            expect(new Set(records.map((p) => p.id))).toEqual(new Set(["P-0001", "P-0002"]));
            expect(await retryRun.failedRequests()).toEqual([]);
            expect(await retryRun.retryFailed({ settings: buildSettings(1) })).toBe(0);
          } finally {
            await retryRun.close();
          }
        },
      );

      await run.check(
        "`stop()` on an active catalog crawl returns a stopped Run report within `timeout.close`",
        async () => {
          if (secondClient === undefined) throw new Error("second client not connected");
          const closeTimeoutMs = 5_000;
          const start = await taskStartUrl(provingGround, "catalog/1");
          const live = await secondClient.startCrawl(
            { extraction: catalogExtraction() },
            {
              runId: "j005-stop-within-close",
              seeds: [{ url: start, label: "page" }],
              settings: {
                ...crawlSettings(provingGround),
                timeout: { close: closeTimeoutMs },
              },
            },
          );
          try {
            let sawRecord = false;
            for await (const record of live.records(pages)) {
              void record;
              sawRecord = true;
              break;
            }
            expect(sawRecord).toBe(true);

            const stopped = await live.stop();

            expect(stopped.lifecycle).toBe("stopped");
            expect(stopped.checkpoint).toBeDefined();
            expect(stopped.checkpoint).not.toBeNull();
          } finally {
            await live.close();
          }
        },
      );
    } finally {
      if (resumedRun !== undefined) {
        await resumedRun.close();
      }
      if (secondClient !== undefined) {
        await secondClient.close();
      }
      if (firstClient !== undefined) {
        await firstClient.close().catch((err: unknown) => {
          void err;
        });
      }
      await readCommandOutput(run.command(["daemon", "stop"]));
    }
  }),
);
