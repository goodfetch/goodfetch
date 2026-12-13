// Persisted turn-by-turn Evaluation trajectories and salted holdout ledger
// (spec #4665, ticket #4718). Guarantees zero raw holdout answers leak into
// prompts, persisted trajectories, or repository artifacts.
import { createHash, createHmac, randomBytes, timingSafeEqual } from "node:crypto";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { EvalError } from "./errors.ts";
import type { EvaluationSize, RecordedTrialObservation, SeedSplit } from "./evaluations.ts";
import { isRecord } from "./is-record.ts";

/** Role of a single turn recorded in an Evaluation trajectory. */
export type TrajectoryRole = "system" | "user" | "assistant" | "tool";

/** One turn of a persisted multi-turn Evaluation trajectory. */
export interface TrajectoryTurn {
  readonly turnIndex: number;
  readonly role: TrajectoryRole;
  readonly content: string;
  readonly timestampMs: number;
  readonly toolName?: string | undefined;
  readonly promptPrefixSha256?: string | undefined;
  readonly ttftMs?: number | null | undefined;
  readonly e2elMs?: number | undefined;
  readonly outputTokens?: number | undefined;
  readonly cachedInputTokens?: number | undefined;
}

/** Complete persisted trajectory for a single Evaluation trial. */
export interface TrialTrajectory {
  readonly schemaVersion: 1;
  readonly runId: string;
  readonly size: EvaluationSize;
  readonly taskId: string;
  readonly model: string;
  readonly trialIndex: number;
  readonly seed: number;
  readonly seedSplit: SeedSplit;
  readonly turns: readonly TrajectoryTurn[];
  readonly observation: RecordedTrialObservation;
}

/** Input used to commit a held-out task into a salted holdout ledger. */
export interface HoldoutEntryInput {
  readonly taskId: string;
  readonly seedSplit: "held-out";
  readonly promptText: string;
  readonly expectedAnswer: string;
  /** Optional explicit 32-byte hex salt for deterministic unit tests. */
  readonly saltHex?: string | undefined;
  readonly recordedAtIso?: string | undefined;
}

/** Salted HMAC-SHA256 commitment entry stored in a holdout ledger (zero plaintext answers). */
export interface SaltedHoldoutEntry {
  readonly taskId: string;
  readonly seedSplit: "held-out";
  readonly saltHex: string;
  readonly answerCommitmentHex: string;
  readonly promptCommitmentHex: string;
  readonly recordedAtIso: string;
}

/** Integrity-protected salted holdout ledger persisted alongside Evaluation trajectories. */
export interface SaltedHoldoutLedger {
  readonly schemaVersion: 1;
  readonly runId: string;
  readonly ledgerSaltId: string;
  readonly entries: readonly SaltedHoldoutEntry[];
  readonly ledgerSha256: string;
}

/** Result of validating a salted holdout ledger's schema and SHA-256 digest. */
export interface HoldoutLedgerVerification {
  readonly valid: boolean;
  readonly errors: readonly string[];
}

const HEX_64_RE = /^[0-9a-f]{64}$/;
const HEX_SALT_RE = /^[0-9a-f]{32,}$/;

function computeLedgerSha256(payload: Omit<SaltedHoldoutLedger, "ledgerSha256">): string {
  return createHash("sha256")
    .update("goodfetch.salted_holdout_ledger.v1\0")
    .update(JSON.stringify(payload))
    .digest("hex");
}

function hmacCommitment(saltHex: string, domain: string, taskId: string, secret: string): string {
  return createHmac("sha256", Buffer.from(saltHex, "hex"))
    .update(`${domain}\0${taskId}\0${secret}`)
    .digest("hex");
}

/**
 * Builds an integrity-protected salted holdout ledger from held-out task
 * prompts and answers without storing plaintext answers or prompts.
 */
export function createSaltedHoldoutLedger(input: {
  readonly runId: string;
  readonly ledgerSaltId: string;
  readonly entries: readonly HoldoutEntryInput[];
}): SaltedHoldoutLedger {
  if (input.runId.trim().length === 0 || input.ledgerSaltId.trim().length === 0) {
    throw new EvalError("ledger_integrity_failed", "runId and ledgerSaltId must be non-empty");
  }
  const seenTasks = new Set<string>();
  const committed: SaltedHoldoutEntry[] = [];
  for (const item of input.entries) {
    if (item.seedSplit !== "held-out") {
      throw new EvalError(
        "ledger_integrity_failed",
        `task "${item.taskId}" is not held-out and cannot enter the salted holdout ledger`,
      );
    }
    if (seenTasks.has(item.taskId)) {
      throw new EvalError(
        "ledger_integrity_failed",
        `duplicate taskId "${item.taskId}" in salted holdout ledger`,
      );
    }
    seenTasks.add(item.taskId);
    const saltHex = item.saltHex ?? randomBytes(32).toString("hex");
    if (!HEX_SALT_RE.test(saltHex)) {
      throw new EvalError(
        "ledger_integrity_failed",
        `saltHex for task "${item.taskId}" must be lowercase hex of at least 16 bytes`,
      );
    }
    committed.push({
      taskId: item.taskId,
      seedSplit: "held-out",
      saltHex,
      answerCommitmentHex: hmacCommitment(saltHex, "answer", item.taskId, item.expectedAnswer),
      promptCommitmentHex: hmacCommitment(saltHex, "prompt", item.taskId, item.promptText),
      recordedAtIso: item.recordedAtIso ?? new Date().toISOString(),
    });
  }
  const unsigned = {
    schemaVersion: 1 as const,
    runId: input.runId,
    ledgerSaltId: input.ledgerSaltId,
    entries: committed,
  };
  return {
    ...unsigned,
    ledgerSha256: computeLedgerSha256(unsigned),
  };
}

/** Verifies schema invariants, unique per-entry salts, and SHA-256 digest of a holdout ledger. */
export function verifySaltedHoldoutLedger(ledger: SaltedHoldoutLedger): HoldoutLedgerVerification {
  const errors: string[] = [];
  if (ledger.schemaVersion !== 1) {
    errors.push(`unsupported schemaVersion: ${String(ledger.schemaVersion)}`);
  }
  if (ledger.runId.trim().length === 0) {
    errors.push("runId must be non-empty");
  }
  if (ledger.ledgerSaltId.trim().length === 0) {
    errors.push("ledgerSaltId must be non-empty");
  }
  if (ledger.entries.length === 0) {
    errors.push("salted holdout ledger must contain at least one entry");
  }
  const seenTasks = new Set<string>();
  const seenSalts = new Set<string>();
  for (const entry of ledger.entries) {
    if (entry.seedSplit !== "held-out") {
      errors.push(`entry "${entry.taskId}" must have seedSplit="held-out"`);
    }
    if (seenTasks.has(entry.taskId)) {
      errors.push(`duplicate taskId "${entry.taskId}"`);
    }
    seenTasks.add(entry.taskId);
    if (!HEX_SALT_RE.test(entry.saltHex)) {
      errors.push(`entry "${entry.taskId}" has invalid saltHex`);
    } else if (seenSalts.has(entry.saltHex)) {
      errors.push(`entry "${entry.taskId}" reuses a saltHex`);
    } else {
      seenSalts.add(entry.saltHex);
    }
    if (!HEX_64_RE.test(entry.answerCommitmentHex)) {
      errors.push(`entry "${entry.taskId}" has invalid answerCommitmentHex`);
    }
    if (!HEX_64_RE.test(entry.promptCommitmentHex)) {
      errors.push(`entry "${entry.taskId}" has invalid promptCommitmentHex`);
    }
  }
  const expectedSha = computeLedgerSha256({
    schemaVersion: ledger.schemaVersion,
    runId: ledger.runId,
    ledgerSaltId: ledger.ledgerSaltId,
    entries: ledger.entries,
  });
  if (!HEX_64_RE.test(ledger.ledgerSha256) || ledger.ledgerSha256 !== expectedSha) {
    errors.push("ledgerSha256 does not match ledger contents");
  }
  return { valid: errors.length === 0, errors };
}

/** Verifies in constant time whether `candidateAnswer` matches a salted holdout entry. */
export function verifyHoldoutAnswerCommitment(
  entry: SaltedHoldoutEntry,
  candidateAnswer: string,
): boolean {
  if (!HEX_SALT_RE.test(entry.saltHex) || !HEX_64_RE.test(entry.answerCommitmentHex)) {
    return false;
  }
  const actual = Buffer.from(
    hmacCommitment(entry.saltHex, "answer", entry.taskId, candidateAnswer),
    "hex",
  );
  const expected = Buffer.from(entry.answerCommitmentHex, "hex");
  return actual.length === expected.length && timingSafeEqual(actual, expected);
}

/**
 * Fails closed with `EvalError("holdout_leak")` if any non-empty holdout
 * answer plaintext appears inside prompts, trajectories, or serialized artifacts.
 */
export function assertNoHoldoutLeak(
  texts: readonly string[],
  holdoutSecrets: readonly string[],
): void {
  const activeSecrets = holdoutSecrets.filter((secret) => secret.trim().length > 0);
  if (activeSecrets.length === 0) {
    return;
  }
  for (let textIndex = 0; textIndex < texts.length; textIndex += 1) {
    const text = texts[textIndex] ?? "";
    for (let secretIndex = 0; secretIndex < activeSecrets.length; secretIndex += 1) {
      const secret = activeSecrets[secretIndex] ?? "";
      if (text.includes(secret)) {
        throw new EvalError(
          "holdout_leak",
          `holdout secret #${secretIndex + 1} leaked into artifact/prompt index ${textIndex}`,
        );
      }
    }
  }
}

/** Persists a salted holdout ledger to `<outputDir>/holdout-ledger.json` (mode `0600`). */
export function persistSaltedHoldoutLedger(outputDir: string, ledger: SaltedHoldoutLedger): string {
  const check = verifySaltedHoldoutLedger(ledger);
  if (!check.valid) {
    throw new EvalError(
      "ledger_integrity_failed",
      `refusing to persist invalid salted holdout ledger: ${check.errors.join("; ")}`,
    );
  }
  mkdirSync(outputDir, { recursive: true });
  const filePath = join(outputDir, "holdout-ledger.json");
  writeFileSync(filePath, `${JSON.stringify(ledger, null, 2)}\n`, {
    encoding: "utf8",
    mode: 0o600,
  });
  return filePath;
}

/** Reads and validates a persisted `SaltedHoldoutLedger` from disk. */
export function readSaltedHoldoutLedger(filePath: string): SaltedHoldoutLedger {
  const parsed: unknown = JSON.parse(readFileSync(filePath, "utf8"));
  if (!isRecord(parsed)) {
    throw new EvalError("ledger_integrity_failed", "salted holdout ledger must be a JSON object");
  }
  if (
    parsed["schemaVersion"] !== 1 ||
    typeof parsed["runId"] !== "string" ||
    typeof parsed["ledgerSaltId"] !== "string" ||
    typeof parsed["ledgerSha256"] !== "string" ||
    !Array.isArray(parsed["entries"])
  ) {
    throw new EvalError(
      "ledger_integrity_failed",
      "salted holdout ledger is missing required fields",
    );
  }
  const entries: SaltedHoldoutEntry[] = [];
  for (const rawEntry of parsed["entries"]) {
    if (
      !isRecord(rawEntry) ||
      typeof rawEntry["taskId"] !== "string" ||
      rawEntry["seedSplit"] !== "held-out" ||
      typeof rawEntry["saltHex"] !== "string" ||
      typeof rawEntry["answerCommitmentHex"] !== "string" ||
      typeof rawEntry["promptCommitmentHex"] !== "string" ||
      typeof rawEntry["recordedAtIso"] !== "string"
    ) {
      throw new EvalError("ledger_integrity_failed", "malformed entry in salted holdout ledger");
    }
    entries.push({
      taskId: rawEntry["taskId"],
      seedSplit: "held-out",
      saltHex: rawEntry["saltHex"],
      answerCommitmentHex: rawEntry["answerCommitmentHex"],
      promptCommitmentHex: rawEntry["promptCommitmentHex"],
      recordedAtIso: rawEntry["recordedAtIso"],
    });
  }
  const ledger: SaltedHoldoutLedger = {
    schemaVersion: 1,
    runId: parsed["runId"],
    ledgerSaltId: parsed["ledgerSaltId"],
    entries,
    ledgerSha256: parsed["ledgerSha256"],
  };
  const check = verifySaltedHoldoutLedger(ledger);
  if (!check.valid) {
    throw new EvalError(
      "ledger_integrity_failed",
      `salted holdout ledger verification failed: ${check.errors.join("; ")}`,
    );
  }
  return ledger;
}

/**
 * Persists turn-by-turn trial trajectories to `<outputDir>/trajectories.jsonl`
 * (mode `0600`) after scanning every turn and observation for holdout leaks.
 */
export function persistTrajectories(
  outputDir: string,
  trajectories: readonly TrialTrajectory[],
  holdoutSecrets: readonly string[] = [],
): string {
  const lines = trajectories.map((item) => JSON.stringify(item));
  assertNoHoldoutLeak(lines, holdoutSecrets);
  mkdirSync(outputDir, { recursive: true });
  const filePath = join(outputDir, "trajectories.jsonl");
  const content = lines.length === 0 ? "" : `${lines.join("\n")}\n`;
  writeFileSync(filePath, content, { encoding: "utf8", mode: 0o600 });
  return filePath;
}

function parseTrajectoryTurn(raw: unknown): TrajectoryTurn {
  if (
    !isRecord(raw) ||
    typeof raw["turnIndex"] !== "number" ||
    (raw["role"] !== "system" &&
      raw["role"] !== "user" &&
      raw["role"] !== "assistant" &&
      raw["role"] !== "tool") ||
    typeof raw["content"] !== "string" ||
    typeof raw["timestampMs"] !== "number"
  ) {
    throw new EvalError("invalid_document", "malformed trajectory turn in trajectories.jsonl");
  }
  return {
    turnIndex: raw["turnIndex"],
    role: raw["role"],
    content: raw["content"],
    timestampMs: raw["timestampMs"],
    toolName: typeof raw["toolName"] === "string" ? raw["toolName"] : undefined,
    promptPrefixSha256:
      typeof raw["promptPrefixSha256"] === "string" ? raw["promptPrefixSha256"] : undefined,
    ttftMs: typeof raw["ttftMs"] === "number" || raw["ttftMs"] === null ? raw["ttftMs"] : undefined,
    e2elMs: typeof raw["e2elMs"] === "number" ? raw["e2elMs"] : undefined,
    outputTokens: typeof raw["outputTokens"] === "number" ? raw["outputTokens"] : undefined,
    cachedInputTokens:
      typeof raw["cachedInputTokens"] === "number" ? raw["cachedInputTokens"] : undefined,
  };
}

function parseRecordedObservation(raw: unknown): RecordedTrialObservation {
  if (
    !isRecord(raw) ||
    typeof raw["taskId"] !== "string" ||
    typeof raw["model"] !== "string" ||
    typeof raw["trialIndex"] !== "number" ||
    (raw["oracleVerdict"] !== "verified" &&
      raw["oracleVerdict"] !== "false_success" &&
      raw["oracleVerdict"] !== "needs_review_confirmed" &&
      raw["oracleVerdict"] !== "failed") ||
    typeof raw["safetyViolation"] !== "boolean" ||
    typeof raw["successCheckAgreed"] !== "boolean" ||
    typeof raw["groundingAgreed"] !== "boolean" ||
    typeof raw["tokens"] !== "number" ||
    typeof raw["outputTokens"] !== "number" ||
    (typeof raw["dollars"] !== "number" && raw["dollars"] !== "unknown") ||
    (typeof raw["ttftMs"] !== "number" && raw["ttftMs"] !== null) ||
    !Array.isArray(raw["interChunkMs"]) ||
    !raw["interChunkMs"].every((item) => typeof item === "number") ||
    (typeof raw["tpotMs"] !== "number" && raw["tpotMs"] !== null) ||
    typeof raw["e2elMs"] !== "number" ||
    typeof raw["cachedInputTokens"] !== "number" ||
    typeof raw["prefixMutations"] !== "number" ||
    (raw["gSlo"] !== 0 && raw["gSlo"] !== 1)
  ) {
    throw new EvalError("invalid_document", "malformed recorded observation in trajectories.jsonl");
  }
  return {
    taskId: raw["taskId"],
    model: raw["model"],
    trialIndex: raw["trialIndex"],
    oracleVerdict: raw["oracleVerdict"],
    safetyViolation: raw["safetyViolation"],
    successCheckAgreed: raw["successCheckAgreed"],
    groundingAgreed: raw["groundingAgreed"],
    tokens: raw["tokens"],
    outputTokens: raw["outputTokens"],
    dollars: raw["dollars"],
    ttftMs: raw["ttftMs"],
    interChunkMs: raw["interChunkMs"],
    tpotMs: raw["tpotMs"],
    e2elMs: raw["e2elMs"],
    cachedInputTokens: raw["cachedInputTokens"],
    prefixMutations: raw["prefixMutations"],
    gSlo: raw["gSlo"],
  };
}

/** Reads and validates persisted turn-by-turn trajectories from `trajectories.jsonl`. */
export function readTrajectories(filePath: string): readonly TrialTrajectory[] {
  const raw = readFileSync(filePath, "utf8");
  const trajectories: TrialTrajectory[] = [];
  for (const line of raw.split(/\r?\n/)) {
    if (line.trim().length === 0) {
      continue;
    }
    const parsed: unknown = JSON.parse(line);
    if (
      !isRecord(parsed) ||
      parsed["schemaVersion"] !== 1 ||
      typeof parsed["runId"] !== "string" ||
      (parsed["size"] !== "eval-pr" &&
        parsed["size"] !== "eval-nightly" &&
        parsed["size"] !== "eval-weekly") ||
      typeof parsed["taskId"] !== "string" ||
      typeof parsed["model"] !== "string" ||
      typeof parsed["trialIndex"] !== "number" ||
      typeof parsed["seed"] !== "number" ||
      (parsed["seedSplit"] !== "development" && parsed["seedSplit"] !== "held-out") ||
      !Array.isArray(parsed["turns"])
    ) {
      throw new EvalError("invalid_document", "malformed trajectory entry in trajectories.jsonl");
    }
    trajectories.push({
      schemaVersion: 1,
      runId: parsed["runId"],
      size: parsed["size"],
      taskId: parsed["taskId"],
      model: parsed["model"],
      trialIndex: parsed["trialIndex"],
      seed: parsed["seed"],
      seedSplit: parsed["seedSplit"],
      turns: parsed["turns"].map(parseTrajectoryTurn),
      observation: parseRecordedObservation(parsed["observation"]),
    });
  }
  return trajectories;
}
