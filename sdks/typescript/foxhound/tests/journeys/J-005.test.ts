// J-005, "Resume a Crawl after the Daemon is killed, with no Record delivered
// twice", on the `sdk-typescript` surface (ADRs 0063, 0069, 0075 and 0094;
// spec #610, ticket #1511): starts the Daemon, runs a code-free catalog crawl
// through `@goodfetch/foxhound` against it, reads Records as they arrive,
// kills the Daemon with SIGKILL, starts a new Daemon, resumes by Run ID with
// no Record delivered twice, and checks story 1088's resume refusals.
//
// Covers: story:3-23, story:11-1088, row:RT-10, row:RT-11, row:durability-resume
import { appendFileSync } from "node:fs";
import { join } from "node:path";
import {
  Crawl,
  Foxhound,
  LabelUnknownError,
  RunConflictError,
  SettingNotApplicableError,
  seed,
  type CrawlExtraction,
  type CrawlRun,
  type CrawlSettings,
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

async function waitUntilDaemonStopped(
  command: (args: readonly string[]) => RecordedProcess,
): Promise<void> {
  const deadline = Date.now() + 10_000;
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
    await new Promise((resolve) => {
      setTimeout(resolve, 50);
    });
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

test(
  "J-005@sdk-typescript",
  {
    tags: [
      "J-005",
      "sdk-typescript",
      "story:3-23",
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
          // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK entry point.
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
          await waitUntilDaemonStopped((args) => run.command(args));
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
        // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK entry point.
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
          crawl.handle(first, async (ctx) => {
            await ctx.enqueue(secondUrl, second);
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
          const stopping = live.stop();
          await live.keyValueStore.get("__stop_barrier");
          letFirstFinish();
          await stopping;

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
