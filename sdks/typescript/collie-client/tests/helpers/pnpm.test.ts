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

  test("runs standalone pnpm.exe/.com directly without a shell on win32 (case-insensitive)", () => {
    const resolvedExe = resolvePnpmInvocation(["pack", "--pack-destination", "C:\\tmp\\out"], {
      platform: "win32",
      execPath: "C:\\nodejs\\node.exe",
      env: { npm_execpath: "C:\\Users\\runneradmin\\setup-pnpm\\PNPM.EXE" },
    });
    expect(resolvedExe).toEqual({
      command: "C:\\Users\\runneradmin\\setup-pnpm\\PNPM.EXE",
      args: ["pack", "--pack-destination", "C:\\tmp\\out"],
      shell: false,
    });

    const resolvedCom = resolvePnpmInvocation(["run", "lint"], {
      platform: "win32",
      execPath: "C:\\nodejs\\node.exe",
      env: { npm_execpath: "C:\\Users\\runneradmin\\setup-pnpm\\pnpm.com" },
    });
    expect(resolvedCom).toEqual({
      command: "C:\\Users\\runneradmin\\setup-pnpm\\pnpm.com",
      args: ["run", "lint"],
      shell: false,
    });
  });

  test("looks up npm_execpath case-insensitively on plain win32 env objects", () => {
    const resolved = resolvePnpmInvocation(["--dir", "D:\\repo\\pkg", "run", "lint"], {
      platform: "win32",
      execPath: "C:\\nodejs\\node.exe",
      env: {
        NPM_EXECPATH:
          "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\node_modules\\pnpm\\bin\\pnpm.cjs",
      },
    });
    expect(resolved).toEqual({
      command: "C:\\nodejs\\node.exe",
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

  test("enables shell for .cmd/.bat npm_execpath and falls back to shell pnpm for extensionless/.ps1 shims on win32", () => {
    expect(
      resolvePnpmInvocation(["exec", "tsc", "--noEmit"], {
        platform: "win32",
        execPath: "C:\\nodejs\\node.exe",
        env: { npm_execpath: "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\pnpm.cmd" },
      }),
    ).toEqual({
      command: "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\pnpm.cmd",
      args: ["exec", "tsc", "--noEmit"],
      shell: true,
    });

    expect(
      resolvePnpmInvocation(["exec", "tsc", "--noEmit"], {
        platform: "win32",
        execPath: "C:\\nodejs\\node.exe",
        env: { npm_execpath: "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\pnpm.bat" },
      }),
    ).toEqual({
      command: "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\pnpm.bat",
      args: ["exec", "tsc", "--noEmit"],
      shell: true,
    });

    expect(
      resolvePnpmInvocation(["run", "lint"], {
        platform: "win32",
        execPath: "C:\\nodejs\\node.exe",
        env: { npm_execpath: "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\pnpm" },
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
        env: { npm_execpath: "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\pnpm.ps1" },
      }),
    ).toEqual({
      command: "pnpm",
      args: ["run", "lint"],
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

  test("quotes and escapes Windows shell arguments for cmd.exe and CommandLineToArgvW", () => {
    expect(quoteWindowsShellArg("run")).toBe("run");
    expect(quoteWindowsShellArg("D:\\repo\\pkg")).toBe("D:\\repo\\pkg");
    expect(quoteWindowsShellArg("C:\\Program Files\\pnpm\\pnpm.cmd")).toBe(
      '"C:\\Program Files\\pnpm\\pnpm.cmd"',
    );
    expect(quoteWindowsShellArg("")).toBe('""');
    expect(quoteWindowsShellArg("a&b")).toBe('"a&b"');

    // Trailing backslashes inside quoted arguments must be doubled before the closing quote.
    expect(quoteWindowsShellArg("C:\\Program Files\\out\\")).toBe('"C:\\Program Files\\out\\\\"');
    expect(quoteWindowsShellArg("C:\\Program Files\\out\\\\")).toBe(
      '"C:\\Program Files\\out\\\\\\\\"',
    );

    // Embedded quotes and preceding backslashes must preserve cmd.exe quote balance and argv decoding.
    expect(quoteWindowsShellArg('a"b')).toBe('"a"\\^""b"');
    expect(quoteWindowsShellArg('a\\"b')).toBe('"a"\\\\\\^""b"');
    expect(quoteWindowsShellArg('a"&calc&"b')).toBe('"a"\\^""&calc&"\\^""b"');

    // Batch argument delimiters (=, ,, ;) must be quoted so cmd.exe cannot split arguments.
    expect(quoteWindowsShellArg("--filter=@goodfetch/collie=1")).toBe(
      '"--filter=@goodfetch/collie=1"',
    );
    expect(quoteWindowsShellArg("a,b")).toBe('"a,b"');
    expect(quoteWindowsShellArg("a;b")).toBe('"a;b"');

    // Expansion characters (% and !) must be escaped outside quotes to prevent variable expansion.
    expect(quoteWindowsShellArg("%TEMP%")).toBe('^%"TEMP"^%');
    expect(quoteWindowsShellArg("foo\\%PATH%\\")).toBe('"foo\\\\"^%"PATH"^%"\\\\"');
    expect(quoteWindowsShellArg("!TEMP!")).toBe('^!"TEMP"^!');

    // CR, LF, and NUL cannot be safely represented on a cmd.exe command line.
    expect(() => quoteWindowsShellArg("a\nb")).toThrow(/CR, LF, or NUL/);
    expect(() => quoteWindowsShellArg("a\rb")).toThrow(/CR, LF, or NUL/);
    expect(() => quoteWindowsShellArg("a\0b")).toThrow(/CR, LF, or NUL/);
  });
});
