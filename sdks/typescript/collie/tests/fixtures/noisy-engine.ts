// An engine stand-in loaded via `NODE_OPTIONS="--import=..."`: flushes 80,000
// bytes of two-byte characters on its stderr, with no line end, and exits with
// code 3 before Node opens its main entrypoint or answers anything.
import { exit, stderr } from "node:process";

stderr.write("é".repeat(40_000), () => {
  exit(3);
});
await new Promise<never>(() => {});
