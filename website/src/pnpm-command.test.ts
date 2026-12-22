// Unit tests for cross-platform pnpm child-process command resolution.
import { describe, expect, test } from "vitest";
import { resolvePnpmCommand } from "./pnpm-command.ts";

describe("resolvePnpmCommand", () => {
  const args = ["--filter", "@goodfetch/website", "run", "build"] as const;

  test("runs npm_execpath JS/CJS/MJS pnpm scripts directly via Node on POSIX and Windows", () => {
    expect(
      resolvePnpmCommand(args, {
        env: { npm_execpath: "/opt/pnpm/dist/pnpm.cjs" },
        execPath: "/usr/bin/node",
        platform: "linux",
      }),
    ).toEqual({
      command: "/usr/bin/node",
      args: ["/opt/pnpm/dist/pnpm.cjs", ...args],
      shell: false,
    });

    expect(
      resolvePnpmCommand(args, {
        env: { npm_execpath: "C:\\Users\\runner\\pnpm\\dist\\pnpm.mjs" },
        execPath: "C:\\Program Files\\nodejs\\node.exe",
        platform: "win32",
      }),
    ).toEqual({
      command: "C:\\Program Files\\nodejs\\node.exe",
      args: ["C:\\Users\\runner\\pnpm\\dist\\pnpm.mjs", ...args],
      shell: false,
    });
  });

  test("uses standalone pnpm binaries directly and sets shell for Windows .cmd shims", () => {
    expect(
      resolvePnpmCommand(args, {
        env: { npm_execpath: "C:\\tools\\pnpm.exe" },
        execPath: "C:\\Program Files\\nodejs\\node.exe",
        platform: "win32",
      }),
    ).toEqual({
      command: "C:\\tools\\pnpm.exe",
      args: [...args],
      shell: false,
    });

    expect(
      resolvePnpmCommand(args, {
        env: { npm_execpath: "C:\\tools\\pnpm.cmd" },
        execPath: "C:\\Program Files\\nodejs\\node.exe",
        platform: "win32",
      }),
    ).toEqual({
      command: "C:\\tools\\pnpm.cmd",
      args: [...args],
      shell: true,
    });
  });

  test("falls back to pnpm.cmd with shell on Windows and pnpm on POSIX when npm_execpath is absent or not pnpm", () => {
    for (const env of [{}, { npm_execpath: "C:\\Program Files\\nodejs\\npm-cli.js" }]) {
      expect(resolvePnpmCommand(args, { env, platform: "win32" })).toEqual({
        command: "pnpm.cmd",
        args: [...args],
        shell: true,
      });
      expect(resolvePnpmCommand(args, { env, platform: "linux" })).toEqual({
        command: "pnpm",
        args: [...args],
        shell: false,
      });
    }
  });
});
