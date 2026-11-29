// The `goodfetch-<product>` bin of a Product's npm package (ADR 0090), so
// `npx @goodfetch/<product>` runs its executable: it finds the executable as
// `connect()` does and runs it with the process's arguments, stdio and
// environment, ending with its exit code. It writes nothing itself except
// Goodfetch's error when it cannot run the executable, which it writes as the
// executable writes a failed command (ADR 0069): one `{ "error": … }` on
// stdout under `--json`, else the message, then `code`, `retryable` and `fix`
// on lines of their own on stderr; and it exits with the code's row of the
// exit-code table, else its group's.
import { spawn } from "node:child_process";
import { EngineNotFoundError, errorCodeExitCodes, errorGroupExitCodes } from "./generated/index.ts";
import { GoodfetchError } from "./goodfetch-error.ts";
import { locateEngine, type EngineLocation, type ProductPackage } from "./product-connection.ts";

/** Whether the command line asks for `--json` output: a flag before any `--`. */
function wantsJson(args: readonly string[]): boolean {
  const end = args.indexOf("--");
  return (end === -1 ? args : args.slice(0, end)).includes("--json");
}

/** Writes `error` as the executable writes a failed command, then exits with its exit code. */
function fail(error: GoodfetchError, args: readonly string[]): void {
  const exit = errorCodeExitCodes[error.code] ?? errorGroupExitCodes[error.group];
  const fix = error.fix === undefined ? {} : { fix: error.fix };
  const [stream, text] = wantsJson(args)
    ? [
        process.stdout,
        JSON.stringify({
          error: {
            code: error.code,
            group: error.group,
            retryable: error.retryable,
            message: error.message,
            ...fix,
            ...error.details,
          },
        }),
      ]
    : [
        process.stderr,
        [
          error.message,
          `code: ${error.code}`,
          `retryable: ${String(error.retryable)}`,
          ...(error.fix === undefined ? [] : [`fix: ${error.fix}`]),
        ].join("\n"),
      ];
  // Exiting once the write is flushed keeps all of it on a pipe.
  stream.write(`${text}\n`, () => process.exit(exit));
}

/** Runs `product`'s executable with the process's arguments, stdio and environment. */
export function runProductBin<S>(product: ProductPackage<S>): void {
  const args = process.argv.slice(2);
  const env = Object.fromEntries(
    Object.entries(process.env).filter(
      (entry): entry is [string, string] => entry[1] !== undefined,
    ),
  );
  let location: EngineLocation;
  try {
    location = locateEngine(env, product);
  } catch (error) {
    if (!(error instanceof GoodfetchError)) {
      throw error;
    }
    fail(error, args);
    return;
  }
  const child = spawn(location.path, args, { stdio: "inherit", env });
  let spawned = true;
  child.once("error", (cause) => {
    spawned = false;
    fail(new EngineNotFoundError(cause.message, { fix: location.notFoundFix, cause }), args);
  });
  child.once("exit", (code, signal) => {
    if (!spawned) {
      return;
    }
    if (signal !== null) {
      process.kill(process.pid, signal);
      return;
    }
    process.exit(code ?? 1);
  });
}
