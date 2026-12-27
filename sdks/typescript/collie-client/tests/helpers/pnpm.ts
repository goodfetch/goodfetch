import {
  spawnSync,
  type ExecFileSyncOptions,
  type ExecFileSyncOptionsWithBufferEncoding,
  type ExecFileSyncOptionsWithStringEncoding,
  type SpawnSyncOptions,
} from "node:child_process";
import { posix, win32 } from "node:path";
import {
  pnpmInvocation,
  type PnpmInvocation,
  type ResolvePnpmOptions as PnpmOptions,
} from "../../../../../scripts/pnpm.mts";

export type { PnpmInvocation } from "../../../../../scripts/pnpm.mts";

export interface ResolvePnpmOptions extends PnpmOptions {
  readonly platform?: NodeJS.Platform;
}

export function resolvePnpmInvocation(
  args: readonly string[],
  options: ResolvePnpmOptions = {},
): PnpmInvocation {
  return pnpmInvocation(args, options, {
    // Let PATHEXT find either pnpm.exe or pnpm.cmd.
    windowsFallback: "pnpm",
    executableName: (path, platform) => {
      if (platform === "win32") {
        return path.endsWith("\\") ? "" : win32.basename(path);
      }
      return posix.basename(path);
    },
  });
}

export function execPnpmSync(
  args: readonly string[],
  options: ExecFileSyncOptionsWithStringEncoding,
): string;
export function execPnpmSync(
  args: readonly string[],
  options?: ExecFileSyncOptionsWithBufferEncoding,
): Uint8Array;
export function execPnpmSync(
  args: readonly string[],
  options?: ExecFileSyncOptions,
): string | Uint8Array;
export function execPnpmSync(
  args: readonly string[],
  options?: ExecFileSyncOptions,
): string | Uint8Array {
  const invocation = resolvePnpmInvocation(args, { env: options?.env });
  const spawnOptions: SpawnSyncOptions = {
    ...options,
    shell: false,
    windowsVerbatimArguments: invocation.windowsVerbatimArguments,
  };
  const result = spawnSync(invocation.command, invocation.args, spawnOptions);
  if (options?.stdio === undefined && result.stderr && result.stderr.length > 0) {
    process.stderr.write(result.stderr);
  }
  if (result.error !== undefined || result.status !== 0 || result.signal !== null) {
    const commandLabel = [invocation.command, ...invocation.args].join(" ");
    const reason =
      result.signal !== null
        ? `terminated by signal ${result.signal}`
        : `exited with status ${String(result.status)}`;
    throw Object.assign(result.error ?? new Error(`Command failed: ${commandLabel} (${reason})`), {
      status: result.status,
      signal: result.signal,
      output: result.output,
      pid: result.pid,
      stdout: result.stdout,
      stderr: result.stderr,
    });
  }
  if (typeof result.stdout === "string" || result.stdout instanceof Uint8Array) {
    return result.stdout;
  }
  return typeof options?.encoding === "string" && options.encoding !== "buffer"
    ? ""
    : new Uint8Array();
}
