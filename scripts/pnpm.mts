// Keep this module free of workspace dependencies. The Live scanner imports it
// through the SDK helper, and the website uses it from its build scripts.
import { extname } from "node:path";

export interface PnpmInvocation {
  readonly command: string;
  readonly args: readonly string[];
  readonly shell: false;
  readonly windowsVerbatimArguments: boolean;
}

export interface ResolvePnpmOptions {
  readonly env?: Readonly<Record<string, string | undefined>> | undefined;
  readonly execPath?: string | undefined;
  readonly platform?: NodeJS.Platform | undefined;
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

interface PnpmLookup {
  readonly windowsFallback: "pnpm" | "pnpm.cmd";
  readonly executableName: (path: string, platform: NodeJS.Platform) => string;
}

function direct(command: string, args: readonly string[]): PnpmInvocation {
  return { command, args, shell: false, windowsVerbatimArguments: false };
}

export function pnpmInvocation(
  args: readonly string[],
  options: ResolvePnpmOptions,
  lookup: PnpmLookup,
): PnpmInvocation {
  const platform = options.platform ?? process.platform;
  const env = options.env ?? process.env;
  const path = lookupEnv(env, "npm_execpath", platform);
  if (path !== undefined && !path.endsWith("/")) {
    const name = lookup.executableName(path, platform).toLowerCase();
    if (name.startsWith("pnpm")) {
      const ext = extname(name);
      if (NODE_SCRIPT_EXTENSIONS.has(ext)) {
        return direct(options.execPath ?? process.execPath, [path, ...args]);
      }
      if (platform !== "win32" || WIN32_DIRECT_EXTENSIONS.has(ext)) {
        return direct(path, [...args]);
      }
      if (WIN32_SHELL_EXTENSIONS.has(ext)) {
        return buildWindowsCmdInvocation(path.replaceAll("/", "\\"), args, env);
      }
    }
  }

  return platform === "win32"
    ? buildWindowsCmdInvocation(lookup.windowsFallback, args, env)
    : direct("pnpm", [...args]);
}
