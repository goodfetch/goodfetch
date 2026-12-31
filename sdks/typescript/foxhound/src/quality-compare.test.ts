// Bounded crawl quality comparison (`run.compare_quality`, spec #4752, #4849)
// over an in-memory transport: verifies wire framing, camelCase result decoding,
// client-side AbortSignal refusal before sending, and engine refusal error mapping.
import { RunNotFoundError } from "@goodfetch/collie-client";
import { describe, expect, test } from "vitest";
import { createMethodFakeEngine } from "../tests/helpers/fake-engine.ts";
import { connectOver } from "./testing.ts";

describe("Foxhound.compareQuality", () => {
  test("frames run.compare_quality params on the wire and decodes RunCompareQualityResult", async () => {
    const fake = createMethodFakeEngine("run.compare_quality", () => ({
      result: {
        run_id: "cur-1",
        dataset: "pages",
        status: "warned",
        population: "sample",
        window: 5,
        sample_size: 2,
        reads_performed: 2,
        incomplete_coverage: true,
        suppressed_reasons: [],
        current: {
          run_id: "cur-1",
          accessible: true,
          comparable: true,
          lifecycle: "finished",
          verdict: "verified",
          completeness: "complete",
          eligibility: "committed",
          records_total: 4,
          records_inspected: 2,
          errors: {
            succeeded: 4,
            blocked: 0,
            response_unavailable: 0,
            failed: 0,
            skipped: 0,
            denominator: 4,
            blocked_bps: 0,
            unavailable_bps: 0,
            failed_bps: 0,
          },
          prior_endings: [],
        },
        history: [
          {
            run_id: "hist-1",
            accessible: true,
            comparable: true,
            lifecycle: "finished",
            verdict: "verified",
            completeness: "complete",
            eligibility: "committed",
            records_total: 4,
            records_inspected: 2,
            prior_endings: [],
          },
        ],
        field_coverage: [
          {
            field: "price",
            numerator: 1,
            denominator: 2,
            coverage_bps: 5000,
            baseline_numerator: 2,
            baseline_denominator: 2,
            baseline_coverage_bps: 10000,
            delta_bps: -5000,
          },
        ],
        findings: [
          {
            code: "field_coverage_drop",
            severity: "warn",
            field: "price",
            observed_bps: 5000,
            threshold_bps: 4000,
            baseline_bps: 10000,
            message: "Field `price` coverage dropped by 5000 bps.",
          },
        ],
      },
    }));

    const foxhound = await connectOver(fake.transport);
    const result = await foxhound.compareQuality({
      runId: "cur-1",
      historyRunIds: ["hist-1"],
      dataset: "pages",
      fields: ["price"],
      window: 5,
      sampleSize: 2,
      thresholds: { maxFieldDropBps: 4000 },
    });
    await foxhound.close();

    expect(fake.calls).toEqual([
      {
        method: "run.compare_quality",
        params: {
          run_id: "cur-1",
          history_run_ids: ["hist-1"],
          dataset: "pages",
          fields: ["price"],
          window: 5,
          sample_size: 2,
          thresholds: { max_field_drop_bps: 4000 },
        },
      },
    ]);
    expect(result.status).toBe("warned");
    expect(result.population).toBe("sample");
    expect(result.readsPerformed).toBe(2);
    expect(result.incompleteCoverage).toBe(true);
    expect(result.fieldCoverage?.[0]?.coverageBps).toBe(5000);
    expect(result.fieldCoverage?.[0]?.deltaBps).toBe(-5000);
    expect(result.findings?.[0]?.severity).toBe("warn");
  });

  test("refuses an aborted signal locally without sending run.compare_quality", async () => {
    const fake = createMethodFakeEngine("run.compare_quality", () => ({ result: {} }));
    const foxhound = await connectOver(fake.transport);
    const controller = new AbortController();
    controller.abort(new Error("cancelled-compare"));

    await expect(
      foxhound.compareQuality({ runId: "cur-1" }, { signal: controller.signal }),
    ).rejects.toThrow("cancelled-compare");

    await foxhound.close();
    expect(fake.calls).toHaveLength(0);
  });

  test("maps engine run_not_found refusal to RunNotFoundError", async () => {
    const fake = createMethodFakeEngine("run.compare_quality", () => ({
      error: {
        code: -32001,
        message: "Run `missing` not found",
        data: {
          code: "run_not_found",
          retryable: false,
          run_id: "missing",
        },
      },
    }));

    const foxhound = await connectOver(fake.transport);
    await expect(foxhound.compareQuality({ runId: "missing" })).rejects.toBeInstanceOf(
      RunNotFoundError,
    );
    await foxhound.close();
  });
});
