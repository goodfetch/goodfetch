// Unit tests for cross-platform pnpm child-process command resolution.
import { spawnSync } from "node:child_process";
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

  test("uses standalone pnpm binaries directly and builds cmd.exe-quoted command lines with empty args for Windows .cmd/.bat shims", () => {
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
        env: { npm_execpath: "C:\\Program Files\\nodejs\\pnpm.cmd" },
        execPath: "C:\\Program Files\\nodejs\\node.exe",
        platform: "win32",
      }),
    ).toEqual({
      command: '"C:\\Program Files\\nodejs\\pnpm.cmd" --filter @goodfetch/website run build',
      args: [],
      shell: true,
    });
  });

  test("escapes spaces and cmd.exe metacharacters in Windows shell command lines and rejects line breaks or embedded quotes in command paths", () => {
    const resolved = resolvePnpmCommand(
      [
        "run",
        "script with spaces",
        "a&b|c^d<e>f(g)",
        "100%PATH%",
        'say "hi"',
        "k=v",
        "trail\\",
        'esc\\"q',
        "",
      ],
      {
        env: { npm_execpath: "C:\\Program Files (x86)\\pnpm 100%\\pnpm.cmd" },
        platform: "win32",
      },
    );
    expect(resolved).toEqual({
      shell: true,
      command: [
        '"C:\\Program Files (x86)\\pnpm 100%%cd:~,%\\pnpm.cmd"',
        "run",
        '"script with spaces"',
        '"a&b|c^d<e>f(g)"',
        '"100%%cd:~,%PATH%%cd:~,%"',
        '"say ""hi"""',
        '"k=v"',
        '"trail\\\\"',
        '"esc\\\\""q"',
        '""',
      ].join(" "),
      args: [],
    });

    expect(() =>
      resolvePnpmCommand(["run", "bad\nline"], {
        env: { npm_execpath: "C:\\tools\\pnpm.cmd" },
        platform: "win32",
      }),
    ).toThrow(RangeError);

    expect(() =>
      resolvePnpmCommand(["run", "build"], {
        env: { npm_execpath: 'C:\\bad"dir\\pnpm.cmd' },
        platform: "win32",
      }),
    ).toThrow(RangeError);
  });

  test("handles extensionless npm_execpath on win32 via pnpm.cmd shell fallback while keeping POSIX direct execution", () => {
    for (const npmExecPath of [
      "/c/Users/runner/AppData/Roaming/npm/pnpm",
      "C:\\Program Files\\nodejs\\pnpm",
      "pnpm",
    ]) {
      expect(
        resolvePnpmCommand(args, {
          env: { npm_execpath: npmExecPath },
          platform: "win32",
        }),
      ).toEqual({
        command: "pnpm.cmd --filter @goodfetch/website run build",
        args: [],
        shell: true,
      });
    }

    expect(
      resolvePnpmCommand(args, {
        env: { npm_execpath: "/usr/local/bin/pnpm" },
        platform: "linux",
      }),
    ).toEqual({
      command: "/usr/local/bin/pnpm",
      args: [...args],
      shell: false,
    });
  });

  test("falls back to pnpm.cmd with shell and empty args on Windows and pnpm on POSIX when npm_execpath is absent or not pnpm", () => {
    for (const env of [{}, { npm_execpath: "C:\\Program Files\\nodejs\\npm-cli.js" }]) {
      expect(resolvePnpmCommand(args, { env, platform: "win32" })).toEqual({
        command: "pnpm.cmd --filter @goodfetch/website run build",
        args: [],
        shell: true,
      });
      expect(resolvePnpmCommand(args, { env, platform: "linux" })).toEqual({
        command: "pnpm",
        args: [...args],
        shell: false,
      });
    }
  });

  test("spawning a shell: true PnpmCommand emits zero Node 24+ DEP0190 warnings", () => {
    const resolved = resolvePnpmCommand(args, {
      env: { npm_execpath: "C:\\Program Files\\nodejs\\pnpm.cmd" },
      platform: "win32",
    });
    expect(resolved.shell).toBe(true);
    expect(resolved.args).toEqual([]);

    const probe = spawnSync(
      process.execPath,
      [
        "--throw-deprecation",
        "-e",
        [
          'const cp = require("node:child_process");',
          `const args = ${JSON.stringify(resolved.args)};`,
          `const shell = ${JSON.stringify(resolved.shell)};`,
          'const r = cp.spawnSync("exit 0", args, { shell, stdio: "ignore" });',
          "if (r.error) throw r.error;",
          "if (r.status !== 0) process.exit(r.status ?? 1);",
          'cp.execFileSync("exit 0", args, { shell, stdio: "ignore" });',
        ].join(" "),
      ],
      { encoding: "utf8", shell: false },
    );
    expect(probe.error).toBeUndefined();
    expect(probe.stderr).not.toContain("DEP0190");
    expect(probe.status).toBe(0);
  });
});
