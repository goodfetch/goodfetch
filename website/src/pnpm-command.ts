import { basename } from "node:path";
import {
  pnpmInvocation,
  type PnpmInvocation,
  type ResolvePnpmOptions,
} from "../../scripts/pnpm.mts";

export type {
  PnpmInvocation as PnpmCommand,
  ResolvePnpmOptions as ResolvePnpmCommandOptions,
} from "../../scripts/pnpm.mts";

export function resolvePnpmCommand(
  args: readonly string[],
  options: ResolvePnpmOptions = {},
): PnpmInvocation {
  return pnpmInvocation(args, options, {
    // A POSIX shim in Git Bash cannot be launched by CreateProcessW.
    windowsFallback: "pnpm.cmd",
    executableName: (path) => (path.endsWith("\\") ? "" : basename(path.replaceAll("\\", "/"))),
  });
}
