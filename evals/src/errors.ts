// Typed errors for Goodfetch's standalone AI and Skill Evaluations package (`evals/`).

/** Every code an evaluation error carries. */
export type EvalErrorCode =
  /** Live evaluation execution was invoked without a wired task runner or Proving ground. */
  | "adapter_not_wired"
  /** The Proving ground refused a submission or reset, or could not be reached. */
  | "oracle_refused"
  /** A CLI flag or JSON input document does not match its expected contract. */
  | "invalid_document"
  /** A release Evaluation gate received fewer tasks than the required sample floor. */
  | "insufficient_sample_floor"
  /** Working-tree evaluation harness differs from the immutable git archive snapshot. */
  | "harness_tampered"
  /** A holdout answer leaked into a prompt, trajectory, or repository artifact. */
  | "holdout_leak"
  /** A salted holdout ledger failed schema or SHA-256 integrity verification. */
  | "ledger_integrity_failed";

/** Structured error thrown by the standalone `evals/` package. */
export class EvalError extends Error {
  readonly code: EvalErrorCode;

  constructor(code: EvalErrorCode, message: string, options?: ErrorOptions) {
    super(message, options);
    this.code = code;
    this.name = "EvalError";
  }
}
