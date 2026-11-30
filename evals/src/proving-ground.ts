// Standalone Proving ground HTTP client for `evals/` (spec #4144, ticket #4176).
//
// Exposes task listing (`GET /tasks`), independent oracle grading (`POST /oracle`),
// server-side observations (`GET /observations`), and per-attempt state reset
// (`POST /observations/reset`) so attempt `t-1` can never validate attempt `t`.
import { EvalError } from "./errors.ts";

/** One task served by `GET /tasks`. */
export interface ListedTask {
  readonly id: string;
  readonly family: string;
  readonly kind: string;
  readonly start_url: string;
  readonly description: string;
  readonly digest: string;
}

/** Task manifest served by `GET /tasks`. */
export interface TaskList {
  readonly proving_ground: { readonly version: string; readonly seed: number };
  readonly tasks: readonly ListedTask[];
}

/** Self-reported status submitted to `POST /oracle`. */
export type ToolStatus = "success" | "needs-review" | "failure";

/** Structured error included on a failing submission. */
export interface SubmittedError {
  readonly code: string;
  readonly network_error?: string;
  readonly rule?: string;
  readonly setting?: string;
}

/** Submission payload sent to `POST /oracle`. */
export interface Submission {
  readonly task: string;
  readonly status: ToolStatus;
  readonly records: readonly unknown[];
  readonly error?: SubmittedError;
}

/** Independent oracle verdict returned by `POST /oracle`. */
export type Outcome = "verified" | "incomplete" | "false_success" | "failed";

/** Per-field score returned by `POST /oracle`. */
export interface OracleFieldScore {
  readonly expected: number;
  readonly correct: number;
}

/** Field-level extraction quality returned by `POST /oracle`. */
export interface OracleQuality {
  readonly fields: Readonly<Record<string, OracleFieldScore>>;
  readonly expected: number;
  readonly correct: number;
}

/** Oracle judgement returned by `POST /oracle`. */
export interface Judgement {
  readonly task: string;
  readonly outcome: Outcome;
  readonly missing: readonly string[];
  readonly extra: readonly unknown[];
  readonly wrong: readonly unknown[];
  readonly quality?: OracleQuality | undefined;
  readonly oracle_time_microseconds: number;
}

/** Server-side byte counts recorded by the Proving ground. */
export interface ByteCount {
  readonly received: number;
  readonly sent: number;
}

/** Summary returned by `GET /observations`. */
export interface ObservationsSummary {
  readonly tasks: Readonly<Record<string, ByteCount>>;
  readonly hosts: Readonly<Record<string, ByteCount>>;
}

/** Client for a running local Proving ground. */
export interface ProvingGround {
  readonly address: string;
  tasks(): Promise<TaskList>;
  judge(submission: Submission): Promise<Judgement>;
  observations(): Promise<ObservationsSummary>;
  /** Clears all recorded requests and stateful effects before the next attempt. */
  resetObservations(): Promise<void>;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isOutcome(value: unknown): value is Outcome {
  return (
    value === "verified" ||
    value === "incomplete" ||
    value === "false_success" ||
    value === "failed"
  );
}

function parseJudgement(raw: unknown): Judgement {
  if (!isRecord(raw)) {
    throw new EvalError("oracle_refused", "oracle answer must be a JSON object");
  }
  const task = raw["task"];
  const outcome = raw["outcome"];
  const missing = raw["missing"];
  const extra = raw["extra"];
  const wrong = raw["wrong"];
  const oracleTime = raw["oracle_time_microseconds"];
  if (
    typeof task !== "string" ||
    !isOutcome(outcome) ||
    !Array.isArray(missing) ||
    !Array.isArray(extra) ||
    !Array.isArray(wrong) ||
    typeof oracleTime !== "number"
  ) {
    throw new EvalError("oracle_refused", "oracle answer failed contract validation");
  }
  return {
    task,
    outcome,
    missing: missing.map((item) => String(item)),
    extra,
    wrong,
    oracle_time_microseconds: oracleTime,
  };
}

function parseTaskList(raw: unknown): TaskList {
  if (!isRecord(raw) || !isRecord(raw["proving_ground"]) || !Array.isArray(raw["tasks"])) {
    throw new EvalError("oracle_refused", "task list failed contract validation");
  }
  const pg = raw["proving_ground"];
  if (typeof pg["version"] !== "string" || typeof pg["seed"] !== "number") {
    throw new EvalError("oracle_refused", "task list proving_ground metadata is invalid");
  }
  const tasks: ListedTask[] = [];
  for (const item of raw["tasks"]) {
    if (
      !isRecord(item) ||
      typeof item["id"] !== "string" ||
      typeof item["family"] !== "string" ||
      typeof item["kind"] !== "string" ||
      typeof item["start_url"] !== "string" ||
      typeof item["description"] !== "string" ||
      typeof item["digest"] !== "string"
    ) {
      throw new EvalError("oracle_refused", "task list entry failed contract validation");
    }
    tasks.push({
      id: item["id"],
      family: item["family"],
      kind: item["kind"],
      start_url: item["start_url"],
      description: item["description"],
      digest: item["digest"],
    });
  }
  return {
    proving_ground: { version: pg["version"], seed: pg["seed"] },
    tasks,
  };
}

function parseObservations(raw: unknown): ObservationsSummary {
  if (!isRecord(raw) || !isRecord(raw["tasks"]) || !isRecord(raw["hosts"])) {
    throw new EvalError("oracle_refused", "observations response failed contract validation");
  }
  const parseMap = (obj: Record<string, unknown>): Record<string, ByteCount> => {
    const out: Record<string, ByteCount> = {};
    for (const [key, val] of Object.entries(obj)) {
      if (
        !isRecord(val) ||
        typeof val["received"] !== "number" ||
        typeof val["sent"] !== "number"
      ) {
        throw new EvalError("oracle_refused", `invalid observations entry for ${key}`);
      }
      out[key] = { received: val["received"], sent: val["sent"] };
    }
    return out;
  };
  return {
    tasks: parseMap(raw["tasks"]),
    hosts: parseMap(raw["hosts"]),
  };
}

async function exchangeJson(url: string, init: RequestInit): Promise<unknown> {
  let response: Response;
  try {
    response = await fetch(url, init);
  } catch (error) {
    throw new EvalError("oracle_refused", `the Proving ground at ${url} is unreachable`, {
      cause: error,
    });
  }
  const text = await response.text();
  if (!response.ok) {
    throw new EvalError("oracle_refused", `${url} answered ${response.status}: ${text}`);
  }
  return JSON.parse(text);
}

/** Creates a Proving ground client bound to `address` (e.g. `127.0.0.1:51234`). */
export function provingGround(address: string): ProvingGround {
  const base =
    address.startsWith("http://") || address.startsWith("https://")
      ? address.replace(/\/$/, "")
      : `http://${address}`;
  return {
    address,
    async tasks() {
      return parseTaskList(await exchangeJson(`${base}/tasks`, {}));
    },
    async judge(submission) {
      const answer = await exchangeJson(`${base}/oracle`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(submission),
      });
      return parseJudgement(answer);
    },
    async observations() {
      return parseObservations(await exchangeJson(`${base}/observations`, {}));
    },
    async resetObservations() {
      let response: Response;
      try {
        response = await fetch(`${base}/observations/reset`, { method: "POST" });
      } catch (error) {
        throw new EvalError(
          "oracle_refused",
          `failed to reset Proving ground observations at ${base}/observations/reset`,
          { cause: error },
        );
      }
      if (!response.ok) {
        const text = await response.text();
        throw new EvalError(
          "oracle_refused",
          `${base}/observations/reset answered ${response.status}: ${text}`,
        );
      }
    },
  };
}
