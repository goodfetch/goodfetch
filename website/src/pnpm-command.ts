// Cross-platform `pnpm` launcher resolution for website build setup and
// scripts, avoiding Windows `spawnSync pnpm ENOENT`, `.cmd` `EINVAL`,
// `cmd.exe` quoting/registry hazards, and Node 24/26 `[DEP0190]` warnings.
import { basename, extname } from "node:path";

export interface PnpmCommand {
  readonly command: string;
  readonly args: readonly string[];
  readonly shell: false;
  readonly windowsVerbatimArguments: boolean;
}

export interface ResolvePnpmCommandOptions {
  readonly env?: Readonly<Record<string, string | undefined>> | undefined;
  readonly execPath?: string | undefined;
  readonly platform?: NodeJS.Platform | undefined;
}

const NODE_SCRIPT_EXTENSIONS = new Set([".js", ".cjs", ".mjs"]);
const WINDOWS_EXE_EXTENSIONS = new Set([".exe", ".com"]);
const WINDOWS_SHELL_EXTENSIONS = new Set([".cmd", ".bat"]);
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
    throw new RangeError(`${label} cannot contain NUL or line breaks when executed via cmd.exe`);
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
 * Quotes an argument for a `.cmd`/`.bat` shim invoked via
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

function formatWindowsCmdLine(command: string, args: readonly string[]): string {
  return [quoteCmdExecutable(command), ...args.map(quoteCmdArg)].join(" ");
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
function buildWindowsCmdCommand(
  batchCommand: string,
  pnpmArgs: readonly string[],
  env: Readonly<Record<string, string | undefined>>,
): PnpmCommand {
  const cmdLine = formatWindowsCmdLine(batchCommand, pnpmArgs);
  return {
    command: resolveWindowsComSpec(env),
    args: ["/d", "/e:on", "/v:off", "/s", "/c", `"${cmdLine}"`],
    shell: false,
    windowsVerbatimArguments: true,
  };
}

/**
 * Resolves `pnpm` for `spawnSync` / `spawn`, preferring the outer
 * `npm_execpath` when running under `pnpm` (launching `.js`/`.cjs`/`.mjs`
 * entrypoints directly via Node, as `test-support/typescript/src/install.ts`
 * does) and invoking `.cmd`/`.bat` shims or fallback `pnpm.cmd` directly via
 * `cmd.exe /d /e:on /v:off /s /c` with `shell: false` and
 * `windowsVerbatimArguments: true` on `win32`.
 */
export function resolvePnpmCommand(
  pnpmArgs: readonly string[],
  options: ResolvePnpmCommandOptions = {},
): PnpmCommand {
  const env = options.env ?? process.env;
  const execPath = options.execPath ?? process.execPath;
  const platform = options.platform ?? process.platform;
  const npmExecPath = lookupEnv(env, "npm_execpath", platform);

  if (npmExecPath !== undefined && !npmExecPath.endsWith("/") && !npmExecPath.endsWith("\\")) {
    const base = basename(npmExecPath.replaceAll("\\", "/")).toLowerCase();
    if (base.startsWith("pnpm")) {
      const ext = extname(base);
      if (NODE_SCRIPT_EXTENSIONS.has(ext)) {
        return {
          command: execPath,
          args: [npmExecPath, ...pnpmArgs],
          shell: false,
          windowsVerbatimArguments: false,
        };
      }
      if (platform === "win32") {
        if (WINDOWS_EXE_EXTENSIONS.has(ext)) {
          return {
            command: npmExecPath,
            args: [...pnpmArgs],
            shell: false,
            windowsVerbatimArguments: false,
          };
        }
        if (WINDOWS_SHELL_EXTENSIONS.has(ext)) {
          return buildWindowsCmdCommand(npmExecPath.replaceAll("/", "\\"), pnpmArgs, env);
        }
        // Extensionless / POSIX shims (e.g. MSYS2/Git Bash `pnpm`) cannot be
        // executed directly by CreateProcessW or cmd.exe; fall through to
        // `pnpm.cmd` on PATH.
      } else {
        return {
          command: npmExecPath,
          args: [...pnpmArgs],
          shell: false,
          windowsVerbatimArguments: false,
        };
      }
    }
  }

  if (platform === "win32") {
    return buildWindowsCmdCommand("pnpm.cmd", pnpmArgs, env);
  }
  return {
    command: "pnpm",
    args: [...pnpmArgs],
    shell: false,
    windowsVerbatimArguments: false,
  };
}
