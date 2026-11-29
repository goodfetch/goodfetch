// Unit tests for field-level extraction quality scoring (spec #152, issue 185).
import { describe, expect, it } from "vitest";
import { scoreExtractionQuality } from "./extraction-quality.ts";

describe("scoreExtractionQuality", () => {
  it("reports 1.0 precision, recall, and F1 on exact seeded matches", () => {
    const truth = [
      { id: "P-0001", name: "Amber Anchor", price: "12.50" },
      { id: "P-0002", name: "Brisk Basket", price: "49.99" },
    ];
    const report = scoreExtractionQuality(truth, truth);
    expect(report.records_exact_match).toBe(2);
    expect(report.macro_precision).toBe(1);
    expect(report.macro_recall).toBe(1);
    expect(report.macro_f1).toBe(1);
    expect(report.fields.map((f) => [f.field, f.matched, f.missing, f.wrong, f.extra])).toEqual([
      ["id", 2, 0, 0, 0],
      ["name", 2, 0, 0, 0],
      ["price", 2, 0, 0, 0],
    ]);
  });

  it("pinpoints wrong, missing, and extra fields per field name", () => {
    const truth = [
      { id: "P-0001", name: "Amber Anchor", price: "12.50" },
      { id: "P-0002", name: "Brisk Basket", price: "49.99" },
    ];
    const actual = [
      { id: "P-0001", name: "Amber Anchor", price: "0.01" },
      { id: "P-0002", name: "Brisk Basket" },
    ];
    const report = scoreExtractionQuality(truth, actual);
    expect(report.records_exact_match).toBe(0);
    const price = report.fields.find((f) => f.field === "price");
    expect(price).toEqual({
      field: "price",
      expected: 2,
      matched: 0,
      missing: 1,
      wrong: 1,
      extra: 0,
      precision: 0,
      recall: 0,
      f1: 0,
    });
    const name = report.fields.find((f) => f.field === "name");
    expect(name?.f1).toBe(1);
  });
});
