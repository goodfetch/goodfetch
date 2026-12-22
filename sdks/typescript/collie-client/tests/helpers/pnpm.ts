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
  readonly platform?: NodeJS.Platform;
}

const NODE_SCRIPT_EXTENSIONS: ReadonlySet<string> = new Set([".js", ".cjs", ".mjs"]);
const WIN32_DIRECT_EXTENSIONS: ReadonlySet<string> = new Set([".exe", ".com"]);
const WIN32_SHELL_EXTENSIONS: ReadonlySet<string> = new Set([".cmd", ".bat"]);
const WIN32_NEEDS_QUOTING_RE = /[\s"&|<>^()=,;%!]/;
const WIN32_SPECIAL_TOKEN_RE = /(\\*)"|([%!])/g;

function lookupEnvCaseInsensitive(
  env: Readonly<Record<string, string | undefined>>,
  name: string,
): string | undefined {
  const direct = env[name];
  if (direct !== undefined) {
    return direct;
  }
  const target = name.toLowerCase();
  for (const [key, value] of Object.entries(env)) {
    if (value !== undefined && key.toLowerCase() === target) {
      return value;
    }
  }
  return undefined;
}

/**
 * Resolves how to execute `pnpm` with `args` across POSIX and Windows:
 * - Prefers `npm_execpath` when it names a `pnpm` binary or Node script (set by
 *   `pnpm exec` / `pnpm run`), running `.js`/`.cjs`/`.mjs` directly through
 *   `process.execPath` with no shell.
 * - On `win32`, restricts `shell: false` direct execution to `.exe`/`.com`,
 *   uses `shell: true` for `.cmd`/`.bat`, and falls back to `pnpm` with
 *   `shell: true` for extensionless or `.ps1` shims (or when `npm_execpath` is
 *   unset) so `PATHEXT` resolves `pnpm.exe` or `pnpm.cmd`.
 */
export function resolvePnpmInvocation(
  args: readonly string[],
  options: ResolvePnpmOptions = {},
): PnpmInvocation {
  const platform = options.platform ?? process.platform;
  const env = options.env ?? process.env;
  const execPath = options.execPath ?? process.execPath;
  const pathImpl = platform === "win32" ? win32 : posix;
  const npmExecPath =
    platform === "win32" ? lookupEnvCaseInsensitive(env, "npm_execpath") : env["npm_execpath"];

  if (
    npmExecPath !== undefined &&
    npmExecPath.length > 0 &&
    pathImpl.basename(npmExecPath).toLowerCase().startsWith("pnpm")
  ) {
    const ext = pathImpl.extname(npmExecPath).toLowerCase();
    if (NODE_SCRIPT_EXTENSIONS.has(ext)) {
      return { command: execPath, args: [npmExecPath, ...args], shell: false };
    }
    if (platform !== "win32") {
      return { command: npmExecPath, args: [...args], shell: false };
    }
    if (WIN32_DIRECT_EXTENSIONS.has(ext)) {
      return { command: npmExecPath, args: [...args], shell: false };
    }
    if (WIN32_SHELL_EXTENSIONS.has(ext)) {
      return { command: npmExecPath, args: [...args], shell: true };
    }
  }

  return {
    command: "pnpm",
    args: [...args],
    shell: platform === "win32",
  };
}

function quoteWindowsSegment(segment: string): string {
  const escapedTrailing = segment.replace(/\\+$/, (slashes) => `${slashes}${slashes}`);
  return `"${escapedTrailing}"`;
}

/**
 * Quotes and escapes an argument for Windows `cmd.exe` + `CommandLineToArgvW`
 * when `shell: true` is required. Rejects CR, LF, and NUL characters.
 */
export function quoteWindowsShellArg(arg: string): string {
  if (/[\r\n\0]/.test(arg)) {
    throw new RangeError("Windows shell argument cannot contain CR, LF, or NUL characters");
  }
  if (arg.length === 0) {
    return '""';
  }
  if (!WIN32_NEEDS_QUOTING_RE.test(arg)) {
    return arg;
  }

  let out = "";
  let cursor = 0;
  for (const match of arg.matchAll(WIN32_SPECIAL_TOKEN_RE)) {
    const index = match.index;
    if (index > cursor) {
      out += quoteWindowsSegment(arg.slice(cursor, index));
    }
    const slashesBeforeQuote = match[1];
    const expansionChar = match[2];
    if (expansionChar !== undefined) {
      out += `^${expansionChar}`;
    } else {
      const slashes = slashesBeforeQuote ?? "";
      out += `${slashes}${slashes}\\^"`;
    }
    cursor = index + match[0].length;
  }
  if (cursor < arg.length) {
    out += quoteWindowsSegment(arg.slice(cursor));
  }
  return out;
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
