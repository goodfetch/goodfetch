// What sends a call and answers its result (ADR 0038): the interface every
// Product's generated operations take, which the client package's runtime
// implements. Hand-written, since no catalog entry shapes it.

/** The options of a call that can be cancelled (ADR 0038). */
export interface CallOptions {
  /** Cancels the call in flight when it aborts; a call the Client still queues is never sent. */
  readonly signal?: AbortSignal | undefined;
  /** The call's own timeout, which also bounds its wait in the Client's queue. */
  readonly deadline?: CallDeadline | undefined;
  /** When `false`, suppresses automatic transport resend across reconnects (ADR 0081). */
  readonly resend?: boolean | undefined;
  /** Invoked once the request has been written to the wire (never called if rejected or expired in queue). */
  readonly onDispatch?: (() => void) | undefined;
}

/**
 * A call's own timeout, which also bounds its wait in the Client's queue
 * under the engine's cap on calls in flight (ADR 0038).
 */
export interface CallDeadline {
  /**
   * What its `timeout` overrides: the operation's setting, such as
   * `timeout.navigation`, or `timeout`, its parameter, for a raw call,
   * whose setting the SDK does not know.
   */
  readonly key: string;
  /**
   * Its `timeout` in milliseconds, already checked by `timeoutOf`: `null`
   * for none, and left out to bound queued waits by the setting's value
   * resolved in `hello.timeouts` (unbounded when that resolved setting is
   * `null` or absent).
   */
  readonly value: number | null | undefined;
  /**
   * When `false`, bounds client-side queue and reply wait without rewriting
   * `params.timeout` (used by `dispatchTimeout` on start calls so `timeout.run`
   * stays untouched). Defaults to `true`.
   */
  readonly rewriteTimeoutParam?: boolean | undefined;
}

/** The params and result of one operation. */
export interface OperationTypes {
  readonly params: unknown;
  readonly result: unknown;
}

/**
 * What sends a call and answers its result: the client package's runtime.
 * Results are not validated beyond the protocol version check (STYLE.md).
 */
export interface Caller<Types extends Record<keyof Types, OperationTypes>> {
  call<Name extends keyof Types & string>(
    operation: Name,
    params: Types[Name]["params"],
    options: CallOptions,
  ): Promise<Types[Name]["result"]>;
}
