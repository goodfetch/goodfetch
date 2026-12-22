// Unit tests for cross-platform `pnpm` invocation resolution (POSIX + Windows).
import { describe, expect, test } from "vitest";
import { quoteWindowsShellArg, resolvePnpmInvocation } from "./pnpm.ts";

describe("resolvePnpmInvocation", { tags: ["hermetic"] }, () => {
  test("runs .cjs/.js/.mjs npm_execpath via process.execPath without a shell on win32", () => {
    const resolved = resolvePnpmInvocation(["--dir", "D:\\repo\\pkg", "run", "lint"], {
      platform: "win32",
      execPath: "C:\\Program Files\\nodejs\\node.exe",
      env: {
        npm_execpath:
          "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\node_modules\\pnpm\\bin\\pnpm.cjs",
      },
    });
    expect(resolved).toEqual({
      command: "C:\\Program Files\\nodejs\\node.exe",
      args: [
        "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\node_modules\\pnpm\\bin\\pnpm.cjs",
        "--dir",
        "D:\\repo\\pkg",
        "run",
        "lint",
      ],
      shell: false,
    });
  });

  test("runs standalone pnpm.exe directly without a shell on win32 (case-insensitive)", () => {
    const resolved = resolvePnpmInvocation(["pack", "--pack-destination", "C:\\tmp\\out"], {
      platform: "win32",
      execPath: "C:\\nodejs\\node.exe",
      env: { npm_execpath: "C:\\Users\\runneradmin\\setup-pnpm\\PNPM.EXE" },
    });
    expect(resolved).toEqual({
      command: "C:\\Users\\runneradmin\\setup-pnpm\\PNPM.EXE",
      args: ["pack", "--pack-destination", "C:\\tmp\\out"],
      shell: false,
    });
  });

  test("enables shell for .cmd/.bat npm_execpath on win32 to avoid Node EINVAL", () => {
    const resolved = resolvePnpmInvocation(["exec", "tsc", "--noEmit"], {
      platform: "win32",
      execPath: "C:\\nodejs\\node.exe",
      env: { npm_execpath: "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\pnpm.cmd" },
    });
    expect(resolved).toEqual({
      command: "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\pnpm.cmd",
      args: ["exec", "tsc", "--noEmit"],
      shell: true,
    });
  });

  test("falls back to shell pnpm on win32 when npm_execpath is unset or points to npm", () => {
    expect(
      resolvePnpmInvocation(["run", "lint"], {
        platform: "win32",
        execPath: "C:\\nodejs\\node.exe",
        env: {},
      }),
    ).toEqual({
      command: "pnpm",
      args: ["run", "lint"],
      shell: true,
    });

    expect(
      resolvePnpmInvocation(["run", "lint"], {
        platform: "win32",
        execPath: "C:\\nodejs\\node.exe",
        env: { npm_execpath: "C:\\nodejs\\node_modules\\npm\\bin\\npm-cli.js" },
      }),
    ).toEqual({
      command: "pnpm",
      args: ["run", "lint"],
      shell: true,
    });
  });

  test("runs pnpm binary or script directly without a shell on POSIX", () => {
    expect(
      resolvePnpmInvocation(["exec", "publint"], {
        platform: "linux",
        execPath: "/usr/local/bin/node",
        env: { npm_execpath: "/usr/local/lib/node_modules/pnpm/pnpm" },
      }),
    ).toEqual({
      command: "/usr/local/lib/node_modules/pnpm/pnpm",
      args: ["exec", "publint"],
      shell: false,
    });

    expect(
      resolvePnpmInvocation(["exec", "publint"], {
        platform: "darwin",
        execPath: "/opt/node/bin/node",
        env: { npm_execpath: "/opt/pnpm/pnpm.mjs" },
      }),
    ).toEqual({
      command: "/opt/node/bin/node",
      args: ["/opt/pnpm/pnpm.mjs", "exec", "publint"],
      shell: false,
    });

    expect(
      resolvePnpmInvocation(["exec", "publint"], {
        platform: "linux",
        execPath: "/usr/local/bin/node",
        env: {},
      }),
    ).toEqual({
      command: "pnpm",
      args: ["exec", "publint"],
      shell: false,
    });
  });

  test("quotes Windows shell arguments containing spaces or cmd metacharacters", () => {
    expect(quoteWindowsShellArg("run")).toBe("run");
    expect(quoteWindowsShellArg("D:\\repo\\pkg")).toBe("D:\\repo\\pkg");
    expect(quoteWindowsShellArg("C:\\Program Files\\pnpm\\pnpm.cmd")).toBe(
      '"C:\\Program Files\\pnpm\\pnpm.cmd"',
    );
    expect(quoteWindowsShellArg("")).toBe('""');
    expect(quoteWindowsShellArg("a&b")).toBe('"a&b"');
  });
});
