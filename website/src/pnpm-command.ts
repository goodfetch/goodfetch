// Cross-platform `pnpm` launcher resolution for website build setup and
// scripts, avoiding Windows `spawnSync pnpm ENOENT` and `.cmd` `EINVAL`.
import { basename, extname } from "node:path";

export interface PnpmCommand {
  readonly command: string;
  readonly args: readonly string[];
  readonly shell: boolean;
}

export interface ResolvePnpmCommandOptions {
  readonly env?: Readonly<Record<string, string | undefined>> | undefined;
  readonly execPath?: string | undefined;
  readonly platform?: NodeJS.Platform | undefined;
}

const NODE_SCRIPT_EXTENSIONS = new Set([".js", ".cjs", ".mjs"]);
const WINDOWS_SHELL_EXTENSIONS = new Set([".cmd", ".bat"]);

/**
 * Resolves `pnpm` for `execFileSync` / `spawnSync`, preferring the outer
 * `npm_execpath` when running under `pnpm` (launching `.js`/`.cjs`/`.mjs`
 * entrypoints directly via Node, as `test-support/typescript/src/install.ts`
 * does) and falling back to `pnpm.cmd` with `shell: true` on `win32`.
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
      if (platform === "win32" && WINDOWS_SHELL_EXTENSIONS.has(ext)) {
        return { command: npmExecPath, args: [...pnpmArgs], shell: true };
      }
      return { command: npmExecPath, args: [...pnpmArgs], shell: false };
    }
  }

  if (platform === "win32") {
    return { command: "pnpm.cmd", args: [...pnpmArgs], shell: true };
  }
  return { command: "pnpm", args: [...pnpmArgs], shell: false };
}
