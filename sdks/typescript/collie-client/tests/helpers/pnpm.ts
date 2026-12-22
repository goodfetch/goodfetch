// Cross-platform `pnpm` invocation for workspace tests and CI scripts.
// On Windows, `execFileSync("pnpm", ...)` fails with `ENOENT` because `pnpm` is
// often a `.cjs` script or `.cmd` shim rather than a `.exe`. Mirrors
// `test-support/typescript/src/install.ts` (`managerProgram("pnpm")`) with a
// safe shell fallback when `npm_execpath` is unset (e.g. direct `node` runs).
import {
  execFileSync,
  type ExecFileSyncOptions,
  type ExecFileSyncOptionsWithBufferEncoding,
  type ExecFileSyncOptionsWithStringEncoding,
} from "node:child_process";
import { posix, win32 } from "node:path";

/** Resolved command, arguments, and shell flag for running `pnpm`. */
export interface PnpmInvocation {
  readonly command: string;
  readonly args: readonly string[];
  readonly shell: boolean;
}

/** Optional overrides for {@link resolvePnpmInvocation}, used by unit tests. */
export interface ResolvePnpmOptions {
  readonly env?: Readonly<Record<string, string | undefined>> | undefined;
  readonly execPath?: string | undefined;
  readonly platform?: string | undefined;
}

const NODE_SCRIPT_EXTENSIONS: ReadonlySet<string> = new Set([".js", ".cjs", ".mjs"]);
const WIN32_SHELL_EXTENSIONS: ReadonlySet<string> = new Set([".cmd", ".bat"]);

/**
 * Resolves how to execute `pnpm` with `args` across POSIX and Windows:
 * - Prefers `npm_execpath` when it names a `pnpm` binary or Node script (set by
 *   `pnpm exec` / `pnpm run`), running `.js`/`.cjs`/`.mjs` directly through
 *   `process.execPath` with no shell.
 * - Falls back to `pnpm` (`shell: true` on `win32` so `PATHEXT` resolves both
 *   `pnpm.exe` and `pnpm.cmd`) when invoked outside `pnpm`.
 */
export function resolvePnpmInvocation(
  args: readonly string[],
  options: ResolvePnpmOptions = {},
): PnpmInvocation {
  const platform = options.platform ?? process.platform;
  const env = options.env ?? process.env;
  const execPath = options.execPath ?? process.execPath;
  const pathImpl = platform === "win32" ? win32 : posix;
  const npmExecPath = env["npm_execpath"];

  if (
    npmExecPath !== undefined &&
    npmExecPath.length > 0 &&
    pathImpl.basename(npmExecPath).toLowerCase().startsWith("pnpm")
  ) {
    const ext = pathImpl.extname(npmExecPath).toLowerCase();
    if (NODE_SCRIPT_EXTENSIONS.has(ext)) {
      return { command: execPath, args: [npmExecPath, ...args], shell: false };
    }
    if (platform === "win32" && WIN32_SHELL_EXTENSIONS.has(ext)) {
      return { command: npmExecPath, args: [...args], shell: true };
    }
    return { command: npmExecPath, args: [...args], shell: false };
  }

  return {
    command: "pnpm",
    args: [...args],
    shell: platform === "win32",
  };
}

/** Quotes an argument for Windows `cmd.exe` when `shell: true` is required. */
export function quoteWindowsShellArg(arg: string): string {
  if (arg.length > 0 && !/[\s"&|<>^()]/.test(arg)) {
    return arg;
  }
  return `"${arg.replaceAll('"', '\\"')}"`;
}

/** Runs `pnpm` synchronously with `args`, returning UTF-8 output when `encoding` is a string encoding. */
export function execPnpmSync(
  args: readonly string[],
  options: ExecFileSyncOptionsWithStringEncoding,
): string;
/** Runs `pnpm` synchronously with `args`, returning raw bytes. */
export function execPnpmSync(
  args: readonly string[],
  options?: ExecFileSyncOptionsWithBufferEncoding,
): Uint8Array;
/** Runs `pnpm` synchronously with `args`. */
export function execPnpmSync(
  args: readonly string[],
  options?: ExecFileSyncOptions,
): string | Uint8Array;
export function execPnpmSync(
  args: readonly string[],
  options?: ExecFileSyncOptions,
): string | Uint8Array {
  const invocation = resolvePnpmInvocation(args, { env: options?.env });
  if (invocation.shell) {
    // Pass a single quoted command line with an empty argv array so Node 24/26
    // neither emits DEP0190 nor splits Windows paths containing spaces.
    const commandLine = [invocation.command, ...invocation.args]
      .map(quoteWindowsShellArg)
      .join(" ");
    return execFileSync(commandLine, [], { ...options, shell: true });
  }
  return execFileSync(invocation.command, invocation.args, options);
}
