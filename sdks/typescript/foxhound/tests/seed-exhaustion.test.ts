// Full 1,000,000-URL `run.addSeeds()` exhaustion proof in the hermetic
// integration tier (`tests/`, ADR 0024 and ADR 0102): runs the 1M-item
// generator to clean completion over the in-memory scripted seed engine in a
// child Node process so `GOODFETCH_DETECT_ASYNC_LEAKS=1` checks the parent
// test handles without incurring ~40 us/Promise `async_hooks` stack-trace
// amplification across 2M `for await` Promises.
import { join } from "node:path";
import { test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";

const TOTAL = 1_000_000;

interface ExhaustionResult {
  readonly closed: boolean;
  readonly yielded: number;
  readonly count: number;
  readonly firstAnswer: unknown;
  readonly lastAnswer: unknown;
  readonly maxInFlight: number;
}

describe("addSeeds full 1,000,000-URL exhaustion", { tags: ["hermetic"] }, () => {
  test(
    "exhausts a full 1,000,000 small-item generator to completion with bounded in-flight credits",
    { tags: ["operation:run.add_seeds"] },
    async ({ processes }) => {
      const program = processes.spawn(
        process.execPath,
        ["--no-warnings", join(import.meta.dirname, "fixtures", "seed-exhaustion.ts")],
        { env: process.env, cwd: import.meta.dirname },
      );
      const stdout: Buffer[] = [];
      const stderr: Buffer[] = [];
      program.child.stdout.on("data", (bytes: Buffer) => stdout.push(bytes));
      program.child.stderr.on("data", (bytes: Buffer) => stderr.push(bytes));
      program.child.stdin.end();
      const exit = await program.exit;

      expect({ exit, stderr: Buffer.concat(stderr).toString() }).toEqual({
        exit: { code: 0, signal: null },
        stderr: "",
      });

      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- fixture writes this exact JSON payload immediately before exiting 0.
      const result = JSON.parse(Buffer.concat(stdout).toString("utf8")) as ExhaustionResult;
      expect(result).toMatchObject({
        closed: true,
        yielded: TOTAL,
        count: TOTAL,
        firstAnswer: { kind: "added", url: "https://shop.test/1" },
        lastAnswer: { kind: "added", url: "https://shop.test/1000000" },
      });
      expect(result.maxInFlight).toBeGreaterThanOrEqual(64);
      expect(result.maxInFlight).toBeLessThanOrEqual(256);
    },
  );
});
