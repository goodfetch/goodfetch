// Cross-platform `pnpm` invocation for workspace tests and CI scripts.
// On Windows, `spawnSync("pnpm", ...)` fails with `ENOENT` because `pnpm` is
// often a `.cjs` script or `.cmd` shim rather than a `.exe`, and `shell: true`
// triggers Node 24/26 `[DEP0190]` warnings and `cmd.exe` quoting hazards.
// Mirrors `test-support/typescript/src/install.ts` (`managerProgram("pnpm")`)
// and launches Windows `.cmd`/`.bat` shims or fallback `pnpm` directly via
// `cmd.exe /d /e:on /v:off /s /c` with `shell: false` and
// `windowsVerbatimArguments: true`.
import {
  spawnSync,
  type ExecFileSyncOptions,
  type ExecFileSyncOptionsWithBufferEncoding,
  type ExecFileSyncOptionsWithStringEncoding,
  type SpawnSyncOptions,
} from "node:child_process";
import { posix, win32 } from "node:path";

/** Resolved command, arguments, and spawn flags for running `pnpm`. */
export interface PnpmInvocation {
  readonly command: string;
  readonly args: readonly string[];
  readonly shell: false;
  readonly windowsVerbatimArguments: boolean;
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
const CMD_LINE_BREAK_OR_NUL = /[\0\r\n]/;
const SAFE_BARE_CMD_NAME = /^[A-Za-z0-9_.-]+$/;
const SAFE_CMD_ARG = /^[A-Za-z0-9_./:@+-]+$/;

function lookupEnv(
  env: Readonly<Record<string, string | undefined>>,
  name: string,
  platform: NodeJS.Platform,
): string | undefined {
  const exact = env[name];
  if (exact !== undefined && exact.length > 0) {
    return exact;
  }
  if (platform !== "win32") {
    return undefined;
  }
  const target = name.toLowerCase();
  for (const [key, value] of Object.entries(env)) {
    if (key.toLowerCase() === target && value !== undefined && value.length > 0) {
      return value;
    }
  }
  return undefined;
}

function assertCmdSafeText(value: string, label: string): void {
  if (CMD_LINE_BREAK_OR_NUL.test(value)) {
    throw new RangeError(
      `${label} cannot contain CR, LF, or NUL characters when executed via cmd.exe`,
    );
  }
}

/** Neutralizes `%VAR%` expansion in `cmd.exe /c` while expanding back to a literal `%`. */
function escapeCmdPercent(value: string): string {
  return value.replaceAll("%", "%%cd:~,%");
}

function quoteCmdExecutable(command: string): string {
  assertCmdSafeText(command, "pnpm command");
  if (command.includes('"')) {
    throw new RangeError('pnpm command path cannot contain `"` when executed via cmd.exe');
  }
  if (command.endsWith("\\")) {
    throw new RangeError("pnpm command path cannot end with `\\` when executed via cmd.exe");
  }
  if (SAFE_BARE_CMD_NAME.test(command)) {
    return command;
  }
  return `"${escapeCmdPercent(command)}"`;
}

/**
 * Quotes an argument for a `.cmd`/`.bat` shim or `PATHEXT` command invoked via
 * `cmd.exe /d /e:on /v:off /s /c`: wraps unsafe tokens in double quotes
 * (keeping spaces, `!`, and `&|^<>(),;=` literal across both `cmd.exe`
 * parses), doubles embedded `"` and preceding backslashes (UCRT + BatBadBut /
 * CVE-2024-24576), and neutralizes `%VAR%`.
 */
function quoteCmdArg(arg: string): string {
  assertCmdSafeText(arg, "pnpm argument");
  if (SAFE_CMD_ARG.test(arg)) {
    return arg;
  }
  let quoted = '"';
  let backslashes = 0;
  for (const ch of arg) {
    if (ch === "\\") {
      backslashes += 1;
      continue;
    }
    if (ch === '"') {
      quoted += `${"\\".repeat(backslashes * 2)}""`;
    } else {
      quoted += `${"\\".repeat(backslashes)}${ch}`;
    }
    backslashes = 0;
  }
  quoted += `${"\\".repeat(backslashes * 2)}"`;
  return escapeCmdPercent(quoted);
}

function resolveWindowsComSpec(env: Readonly<Record<string, string | undefined>>): string {
  const comSpec = lookupEnv(env, "ComSpec", "win32");
  if (comSpec === undefined) {
    return "cmd.exe";
  }
  assertCmdSafeText(comSpec, "ComSpec");
  return comSpec.replaceAll("/", "\\");
}

/**
 * Builds a direct `cmd.exe` spawn (`shell: false`, `windowsVerbatimArguments: true`)
 * matching `cross-spawn@7.1.2` and Rust `std/src/sys/args/windows.rs`: `/e:on`
 * ensures `%cd:~,%` works even if registry disables command extensions, `/v:off`
 * prevents `!VAR!` expansion even if registry enables delayed expansion, and
 * `shell: false` eliminates Node 24/26 `[DEP0190]`.
 */
function buildWindowsCmdInvocation(
  batchCommand: string,
  args: readonly string[],
  env: Readonly<Record<string, string | undefined>>,
): PnpmInvocation {
  const cmdLine = [quoteCmdExecutable(batchCommand), ...args.map(quoteCmdArg)].join(" ");
  return {
    command: resolveWindowsComSpec(env),
    args: ["/d", "/e:on", "/v:off", "/s", "/c", `"${cmdLine}"`],
    shell: false,
    windowsVerbatimArguments: true,
  };
}

/**
 * Resolves how to execute `pnpm` with `args` across POSIX and Windows:
 * - Prefers non-empty `npm_execpath` (case-insensitive on `win32`) when it
 *   names a `pnpm` binary or Node script (set by `pnpm exec` / `pnpm run`),
 *   running `.js`/`.cjs`/`.mjs` directly through `process.execPath` with no
 *   shell.
 * - On `win32`, runs `.exe`/`.com` directly, invokes `.cmd`/`.bat` shims
 *   (normalized `/` -> `\`) directly via `ComSpec` (`/d /e:on /v:off /s /c`,
 *   `shell: false`, `windowsVerbatimArguments: true`), and falls back to bare
 *   `pnpm` via `ComSpec` for extensionless, `.ps1`, directory-like, or unset
 *   `npm_execpath` so `PATHEXT` resolves both `pnpm.exe` and `pnpm.cmd`.
 */
export function resolvePnpmInvocation(
  args: readonly string[],
  options: ResolvePnpmOptions = {},
): PnpmInvocation {
  const platform = options.platform ?? process.platform;
  const env = options.env ?? process.env;
  const execPath = options.execPath ?? process.execPath;
  const pathImpl = platform === "win32" ? win32 : posix;
  const npmExecPath = lookupEnv(env, "npm_execpath", platform);

  if (
    npmExecPath !== undefined &&
    !npmExecPath.endsWith("/") &&
    (platform !== "win32" || !npmExecPath.endsWith("\\"))
  ) {
    const base = pathImpl.basename(npmExecPath).toLowerCase();
    if (base.startsWith("pnpm")) {
      const ext = pathImpl.extname(base);
      if (NODE_SCRIPT_EXTENSIONS.has(ext)) {
        return {
          command: execPath,
          args: [npmExecPath, ...args],
          shell: false,
          windowsVerbatimArguments: false,
        };
      }
      if (platform !== "win32") {
        return {
          command: npmExecPath,
          args: [...args],
          shell: false,
          windowsVerbatimArguments: false,
        };
      }
      if (WIN32_DIRECT_EXTENSIONS.has(ext)) {
        return {
          command: npmExecPath,
          args: [...args],
          shell: false,
          windowsVerbatimArguments: false,
        };
      }
      if (WIN32_SHELL_EXTENSIONS.has(ext)) {
        return buildWindowsCmdInvocation(npmExecPath.replaceAll("/", "\\"), args, env);
      }
    }
  }

  if (platform === "win32") {
    return buildWindowsCmdInvocation("pnpm", args, env);
  }

  return {
    command: "pnpm",
    args: [...args],
    shell: false,
    windowsVerbatimArguments: false,
  };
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
  const spawnOptions: SpawnSyncOptions = {
    ...options,
    shell: false,
    windowsVerbatimArguments: invocation.windowsVerbatimArguments,
  };
  const result = spawnSync(invocation.command, invocation.args, spawnOptions);
  if (options?.stdio === undefined && result.stderr && result.stderr.length > 0) {
    process.stderr.write(result.stderr);
  }
  if (result.error !== undefined) {
    throw Object.assign(result.error, {
      status: result.status,
      signal: result.signal,
      output: result.output,
      pid: result.pid,
      stdout: result.stdout,
      stderr: result.stderr,
    });
  }
  if (result.status !== 0 || result.signal !== null) {
    const commandLabel = [invocation.command, ...invocation.args].join(" ");
    const reason =
      result.signal !== null
        ? `terminated by signal ${result.signal}`
        : `exited with status ${String(result.status)}`;
    throw Object.assign(new Error(`Command failed: ${commandLabel} (${reason})`), {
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
