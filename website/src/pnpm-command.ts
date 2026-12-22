// Cross-platform `pnpm` launcher resolution for website build setup and
// scripts, avoiding Windows `spawnSync pnpm ENOENT`, `.cmd` `EINVAL`,
// `cmd.exe` quoting hazards, and Node 24/26 `[DEP0190]` warnings.
import { basename, extname } from "node:path";

export type PnpmCommand =
  | {
      readonly shell: false;
      readonly command: string;
      readonly args: readonly string[];
    }
  | {
      readonly shell: true;
      readonly command: string;
      readonly args: readonly [];
    };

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
  if (SAFE_BARE_CMD_NAME.test(command)) {
    return command;
  }
  return `"${escapeCmdPercent(command)}"`;
}

/**
 * Quotes an argument for a `.cmd`/`.bat` shim invoked via `cmd.exe /d /s /c`:
 * wraps unsafe tokens in double quotes (keeping spaces and `&|^<>(),;=`
 * literal across both `cmd.exe` parses), doubles embedded `"` and preceding
 * backslashes (UCRT + BatBadBut / CVE-2024-24576), and neutralizes `%VAR%`.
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

/**
 * Resolves `pnpm` for `execFileSync` / `spawnSync`, preferring the outer
 * `npm_execpath` when running under `pnpm` (launching `.js`/`.cjs`/`.mjs`
 * entrypoints directly via Node, as `test-support/typescript/src/install.ts`
 * does) and falling back to a `cmd.exe`-quoted `pnpm.cmd` command line with
 * `shell: true` and `args: []` on `win32` (zero Node 24/26 `[DEP0190]`).
 */
export function resolvePnpmCommand(
  pnpmArgs: readonly string[],
  options: ResolvePnpmCommandOptions = {},
): PnpmCommand {
  const env = options.env ?? process.env;
  const execPath = options.execPath ?? process.execPath;
  const platform = options.platform ?? process.platform;
  const npmExecPath = env["npm_execpath"];

  if (npmExecPath !== undefined && npmExecPath.length > 0) {
    const base = basename(npmExecPath.replaceAll("\\", "/")).toLowerCase();
    if (base.startsWith("pnpm")) {
      const ext = extname(base);
      if (NODE_SCRIPT_EXTENSIONS.has(ext)) {
        return { command: execPath, args: [npmExecPath, ...pnpmArgs], shell: false };
      }
      if (platform === "win32") {
        if (WINDOWS_EXE_EXTENSIONS.has(ext)) {
          return { command: npmExecPath, args: [...pnpmArgs], shell: false };
        }
        if (WINDOWS_SHELL_EXTENSIONS.has(ext)) {
          return {
            command: formatWindowsCmdLine(npmExecPath, pnpmArgs),
            args: [],
            shell: true,
          };
        }
        // Extensionless / POSIX shims (e.g. MSYS2/Git Bash `pnpm`) cannot be
        // executed directly by CreateProcessW or cmd.exe; fall through to
        // `pnpm.cmd` on PATH.
      } else {
        return { command: npmExecPath, args: [...pnpmArgs], shell: false };
      }
    }
  }

  if (platform === "win32") {
    return {
      command: formatWindowsCmdLine("pnpm.cmd", pnpmArgs),
      args: [],
      shell: true,
    };
  }
  return { command: "pnpm", args: [...pnpmArgs], shell: false };
}
