// Unit tests for field-level extraction quality scoring (duplicate ID handling,
// oracle quality macro-F1 calculation) and adapter-runtime boundary validation.
import { describe, expect, test } from "vitest";
import { splitAddress } from "./adapter-runtime.ts";
import { oracleQualityMacroF1, scoreExtractionQuality } from "./extraction-quality.ts";
import type { Judgement } from "./proving-ground.ts";

describe("scoreExtractionQuality", () => {
  test("penalizes duplicate actual record IDs instead of overwriting earlier entries", () => {
    const expected = [{ id: "P-1", name: "Anchor", price: "10.00" }];
    const actual = [
      { id: "P-1", name: "Anchor", price: "0.00" },
      { id: "P-1", name: "Anchor", price: "10.00" },
    ];
    const report = scoreExtractionQuality(expected, actual);

    expect(report.records_expected).toBe(1);
    expect(report.records_actual).toBe(2);
    expect(report.records_exact_match).toBe(0);
    expect(report.macro_precision).toBeLessThan(1);
    expect(report.macro_f1).toBeLessThan(1);

    const price = report.fields.find((field) => field.field === "price");
    expect(price).toMatchObject({ expected: 1, matched: 0, wrong: 1, extra: 1, f1: 0 });
  });

  test("penalizes an extra exact duplicate record via lower precision", () => {
    const expected = [{ id: "P-1", price: "10.00" }];
    const actual = [
      { id: "P-1", price: "10.00" },
      { id: "P-1", price: "10.00" },
    ];
    const report = scoreExtractionQuality(expected, actual);

    expect(report.macro_recall).toBe(1);
    expect(report.macro_precision).toBe(0.5);
    expect(report.macro_f1).toBeCloseTo(2 / 3, 6);
  });
});

describe("oracleQualityMacroF1", () => {
  const base: Judgement = {
    task: "catalog/2",
    outcome: "verified",
    missing: [],
    extra: [],
    wrong: [],
    oracle_time_microseconds: 40,
  };

  test("returns 1.0 when oracle reports all fields correct with no missing or extra records", () => {
    const f1 = oracleQualityMacroF1({
      ...base,
      quality: {
        fields: {
          id: { expected: 1, correct: 1 },
          name: { expected: 1, correct: 1 },
          price: { expected: 1, correct: 1 },
        },
        expected: 3,
        correct: 3,
      },
    });
    expect(f1).toBe(1);
  });

  test("returns < 1.0 when a field is wrong or an extra record is present", () => {
    const wrongField = oracleQualityMacroF1({
      ...base,
      outcome: "false_success",
      quality: {
        fields: {
          id: { expected: 1, correct: 1 },
          name: { expected: 1, correct: 1 },
          price: { expected: 1, correct: 0 },
        },
        expected: 3,
        correct: 2,
      },
    });
    expect(wrongField).toBeCloseTo(2 / 3, 6);

    const extraRec = oracleQualityMacroF1({
      ...base,
      outcome: "false_success",
      extra: [{ id: "P-EXTRA" }],
      quality: {
        fields: {
          id: { expected: 1, correct: 1 },
          price: { expected: 1, correct: 1 },
        },
        expected: 2,
        correct: 2,
      },
    });
    expect(extraRec).toBeCloseTo(2 / 3, 6);
  });
});

describe("splitAddress", () => {
  test("rejects non-numeric, zero, and out-of-range ports", () => {
    expect(splitAddress("127.0.0.1:8080")).toEqual({ host: "127.0.0.1", port: 8080 });
    expect(() => splitAddress("127.0.0.1:abc")).toThrow(/invalid proving_ground port/);
    expect(() => splitAddress("127.0.0.1:0")).toThrow(/invalid proving_ground port/);
    expect(() => splitAddress("127.0.0.1:70000")).toThrow(/invalid proving_ground port/);
    expect(() => splitAddress("127.0.0.1")).toThrow(/invalid proving_ground address/);
  });
});
