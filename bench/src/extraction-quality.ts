// Field-level extraction quality scoring against seeded Proving ground truth
// (spec #152, issue 185; read beside #2191's extraction speed reading).
import type { Judgement } from "./proving-ground.ts";

/** One extracted record as key/value fields. */
export type ExtractionRecord = Readonly<Record<string, unknown>>;

/** Per-field quality counts and scores against seeded ground truth. */
export interface FieldQuality {
  readonly field: string;
  readonly expected: number;
  readonly matched: number;
  readonly missing: number;
  readonly wrong: number;
  readonly extra: number;
  readonly precision: number;
  readonly recall: number;
  readonly f1: number;
}

/** Aggregate field-level quality report for one extraction task or cell. */
export interface ExtractionQualityReport {
  readonly records_expected: number;
  readonly records_actual: number;
  readonly records_exact_match: number;
  readonly fields: readonly FieldQuality[];
  readonly macro_precision: number;
  readonly macro_recall: number;
  readonly macro_f1: number;
}

function recordKey(record: ExtractionRecord, index: number): string {
  const id = record["id"];
  return typeof id === "string" && id.length > 0 ? id : `#${index}`;
}

function allocateUniqueKey(
  counts: Map<string, number>,
  record: ExtractionRecord,
  index: number,
): string {
  const base = recordKey(record, index);
  const seen = counts.get(base) ?? 0;
  counts.set(base, seen + 1);
  return seen === 0 ? base : `${base}#dup${seen}`;
}

function ratio(numerator: number, denominator: number): number {
  return denominator === 0 ? 1 : numerator / denominator;
}

function f1Score(precision: number, recall: number): number {
  return precision + recall === 0 ? 0 : (2 * precision * recall) / (precision + recall);
}

function valuesEqual(left: unknown, right: unknown): boolean {
  return JSON.stringify(left) === JSON.stringify(right);
}

/**
 * Computes field-level macro F1 from the Proving ground oracle's `quality`
 * payload (seeded ground truth per-field expected/correct counts plus missing
 * and extra records). Returns `null` when the task reports no field quality.
 */
export function oracleQualityMacroF1(judgement: Judgement): number | null {
  const quality = judgement.quality;
  if (quality === undefined || quality.expected === 0) {
    return null;
  }
  const entries = Object.entries(quality.fields);
  if (entries.length === 0) {
    return null;
  }
  const missingRecords = judgement.missing.length;
  const extraRecords = judgement.extra.length;
  let sumF1 = 0;
  for (const [, score] of entries) {
    const recall = ratio(score.correct, score.expected);
    const presentExpected = Math.max(score.correct, score.expected - missingRecords);
    const predictedCount = presentExpected + extraRecords;
    const precision =
      predictedCount === 0 ? (score.expected === 0 ? 1 : 0) : score.correct / predictedCount;
    sumF1 += f1Score(precision, recall);
  }
  return sumF1 / entries.length;
}

/**
 * Scores `actual` records against seeded `expected` ground truth at the field
 * level, keyed by each record's `id` (falling back to positional index).
 * Duplicate IDs are keyed distinctly (`<id>#dup<n>`) so extra duplicates reduce
 * precision instead of overwriting earlier records.
 */
export function scoreExtractionQuality(
  expected: readonly ExtractionRecord[],
  actual: readonly ExtractionRecord[],
): ExtractionQualityReport {
  const expectedByKey = new Map<string, ExtractionRecord>();
  const actualByKey = new Map<string, ExtractionRecord>();
  const expectedCounts = new Map<string, number>();
  const actualCounts = new Map<string, number>();
  const fieldNames = new Set<string>();

  for (const [index, record] of expected.entries()) {
    expectedByKey.set(allocateUniqueKey(expectedCounts, record, index), record);
    for (const key of Object.keys(record)) {
      fieldNames.add(key);
    }
  }
  for (const [index, record] of actual.entries()) {
    actualByKey.set(allocateUniqueKey(actualCounts, record, index), record);
    for (const key of Object.keys(record)) {
      fieldNames.add(key);
    }
  }

  let exactMatches = 0;
  for (const [key, exp] of expectedByKey) {
    const act = actualByKey.get(key);
    if (act === undefined) {
      continue;
    }
    const keys = new Set([...Object.keys(exp), ...Object.keys(act)]);
    let allEqual = true;
    for (const field of keys) {
      if (!valuesEqual(exp[field], act[field])) {
        allEqual = false;
        break;
      }
    }
    if (allEqual) {
      exactMatches += 1;
    }
  }

  const allKeys = new Set([...expectedByKey.keys(), ...actualByKey.keys()]);
  const fields: FieldQuality[] = [...fieldNames].toSorted().map((field) => {
    let expectedCount = 0;
    let matched = 0;
    let missing = 0;
    let wrong = 0;
    let extra = 0;

    for (const key of allKeys) {
      const exp = expectedByKey.get(key);
      const act = actualByKey.get(key);
      const hasExp = exp !== undefined && field in exp;
      const hasAct = act !== undefined && field in act;

      if (hasExp) {
        expectedCount += 1;
        if (!hasAct) {
          missing += 1;
        } else if (valuesEqual(exp[field], act[field])) {
          matched += 1;
        } else {
          wrong += 1;
        }
      } else if (hasAct) {
        extra += 1;
      }
    }

    const precision = ratio(matched, matched + wrong + extra);
    const recall = ratio(matched, expectedCount);
    return {
      field,
      expected: expectedCount,
      matched,
      missing,
      wrong,
      extra,
      precision,
      recall,
      f1: f1Score(precision, recall),
    };
  });

  const macroPrecision =
    fields.length === 0 ? 1 : fields.reduce((sum, item) => sum + item.precision, 0) / fields.length;
  const macroRecall =
    fields.length === 0 ? 1 : fields.reduce((sum, item) => sum + item.recall, 0) / fields.length;
  const macroF1 =
    fields.length === 0 ? 1 : fields.reduce((sum, item) => sum + item.f1, 0) / fields.length;

  return {
    records_expected: expected.length,
    records_actual: actual.length,
    records_exact_match: exactMatches,
    fields,
    macro_precision: macroPrecision,
    macro_recall: macroRecall,
    macro_f1: macroF1,
  };
}
