// A JSON-RPC reply can be any JSON value, so a string cannot mark a timeout.
export const TIMED_OUT: unique symbol = Symbol("timed out");

export async function within<T>(
  promise: Promise<T>,
  timeout: number,
): Promise<T | typeof TIMED_OUT> {
  const { promise: late, resolve } = Promise.withResolvers<typeof TIMED_OUT>();
  const timer = setTimeout(() => resolve(TIMED_OUT), timeout);
  try {
    return await Promise.race([promise, late]);
  } finally {
    clearTimeout(timer);
    // Clearing the timer alone leaves its promise pending when the operation wins.
    resolve(TIMED_OUT);
  }
}
