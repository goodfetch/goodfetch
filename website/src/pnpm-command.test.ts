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
      windowsVerbatimArguments: false,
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
      windowsVerbatimArguments: false,
    });
  });

  test("looks up npm_execpath case-insensitively on win32 without empty-key shadowing while staying case-sensitive on POSIX", () => {
    expect(
      resolvePnpmCommand(args, {
        env: { NPM_EXECPATH: "C:\\Users\\runner\\pnpm\\dist\\pnpm.cjs" },
        execPath: "C:\\Program Files\\nodejs\\node.exe",
        platform: "win32",
      }),
    ).toEqual({
      command: "C:\\Program Files\\nodejs\\node.exe",
      args: ["C:\\Users\\runner\\pnpm\\dist\\pnpm.cjs", ...args],
      shell: false,
      windowsVerbatimArguments: false,
    });

    expect(
      resolvePnpmCommand(args, {
        env: {
          npm_execpath: "",
          NPM_EXECPATH: "C:\\Users\\runner\\pnpm\\dist\\pnpm.mjs",
        },
        execPath: "C:\\Program Files\\nodejs\\node.exe",
        platform: "win32",
      }),
    ).toEqual({
      command: "C:\\Program Files\\nodejs\\node.exe",
      args: ["C:\\Users\\runner\\pnpm\\dist\\pnpm.mjs", ...args],
      shell: false,
      windowsVerbatimArguments: false,
    });

    expect(
      resolvePnpmCommand(args, {
        env: {
          NPM_EXECPATH: "C:\\fallback\\pnpm.cjs",
          npm_execpath: "C:\\exact\\pnpm.cjs",
        },
        execPath: "C:\\Program Files\\nodejs\\node.exe",
        platform: "win32",
      }),
    ).toEqual({
      command: "C:\\Program Files\\nodejs\\node.exe",
      args: ["C:\\exact\\pnpm.cjs", ...args],
      shell: false,
      windowsVerbatimArguments: false,
    });

    expect(
      resolvePnpmCommand(args, {
        env: { NPM_EXECPATH: "/opt/pnpm/dist/pnpm.cjs" },
        execPath: "/usr/bin/node",
        platform: "linux",
      }),
    ).toEqual({
      command: "pnpm",
      args: [...args],
      shell: false,
      windowsVerbatimArguments: false,
    });
  });

  test("uses standalone pnpm binaries directly and launches Windows .cmd/.bat shims via direct cmd.exe with windowsVerbatimArguments", () => {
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
      windowsVerbatimArguments: false,
    });

    expect(
      resolvePnpmCommand(args, {
        env: { npm_execpath: "C:\\Program Files\\nodejs\\pnpm.cmd" },
        execPath: "C:\\Program Files\\nodejs\\node.exe",
        platform: "win32",
      }),
    ).toEqual({
      command: "cmd.exe",
      args: [
        "/d",
        "/e:on",
        "/v:off",
        "/s",
        "/c",
        '""C:\\Program Files\\nodejs\\pnpm.cmd" --filter @goodfetch/website run build"',
      ],
      shell: false,
      windowsVerbatimArguments: true,
    });

    expect(
      resolvePnpmCommand(args, {
        env: { npm_execpath: "C:/Program Files/pnpm/pnpm.cmd" },
        platform: "win32",
      }),
    ).toEqual({
      command: "cmd.exe",
      args: [
        "/d",
        "/e:on",
        "/v:off",
        "/s",
        "/c",
        '""C:\\Program Files\\pnpm\\pnpm.cmd" --filter @goodfetch/website run build"',
      ],
      shell: false,
      windowsVerbatimArguments: true,
    });

    expect(
      resolvePnpmCommand(args, {
        env: {
          ComSpec: "",
          COMSPEC: "D:/Custom Shell/cmd.exe",
          npm_execpath: "C:/tools/pnpm.bat",
        },
        platform: "win32",
      }),
    ).toEqual({
      command: "D:\\Custom Shell\\cmd.exe",
      args: [
        "/d",
        "/e:on",
        "/v:off",
        "/s",
        "/c",
        '""C:\\tools\\pnpm.bat" --filter @goodfetch/website run build"',
      ],
      shell: false,
      windowsVerbatimArguments: true,
    });

    expect(
      resolvePnpmCommand(args, {
        env: {
          COMSPEC: "D:\\fallback\\cmd.exe",
          ComSpec: "C:\\Windows\\System32\\cmd.exe",
          npm_execpath: "C:\\tools\\pnpm.cmd",
        },
        platform: "win32",
      }),
    ).toEqual({
      command: "C:\\Windows\\System32\\cmd.exe",
      args: [
        "/d",
        "/e:on",
        "/v:off",
        "/s",
        "/c",
        '""C:\\tools\\pnpm.cmd" --filter @goodfetch/website run build"',
      ],
      shell: false,
      windowsVerbatimArguments: true,
    });
  });

  test("quotes spaces and cmd.exe metacharacters in direct cmd.exe arguments and rejects CR, LF, NUL, or embedded quotes in command paths", () => {
    const resolved = resolvePnpmCommand(
      [
        "run",
        "script with spaces",
        "a&b|c^d<e>f(g)",
        "100%PATH%",
        "bang!PATH!",
        'say "hi"',
        '"',
        "k=v",
        "a,b",
        "a;b",
        "trail\\",
        "double\\\\",
        'esc\\"q',
        "",
      ],
      {
        env: { npm_execpath: "C:/Program Files (x86)/pnpm 100%!bang!/pnpm.cmd" },
        platform: "win32",
      },
    );
    const expectedCmdLine = [
      '"C:\\Program Files (x86)\\pnpm 100%%cd:~,%!bang!\\pnpm.cmd"',
      "run",
      '"script with spaces"',
      '"a&b|c^d<e>f(g)"',
      '"100%%cd:~,%PATH%%cd:~,%"',
      '"bang!PATH!"',
      '"say ""hi"""',
      '""""',
      '"k=v"',
      '"a,b"',
      '"a;b"',
      '"trail\\\\"',
      '"double\\\\\\\\"',
      '"esc\\\\""q"',
      '""',
    ].join(" ");
    expect(resolved).toEqual({
      command: "cmd.exe",
      args: ["/d", "/e:on", "/v:off", "/s", "/c", `"${expectedCmdLine}"`],
      shell: false,
      windowsVerbatimArguments: true,
    });

    for (const badChar of ["\r", "\n", "\0"]) {
      expect(() =>
        resolvePnpmCommand(["run", `bad${badChar}arg`], {
          env: { npm_execpath: "C:\\tools\\pnpm.cmd" },
          platform: "win32",
        }),
      ).toThrow(RangeError);

      expect(() =>
        resolvePnpmCommand(["run", "build"], {
          env: { npm_execpath: `C:\\bad${badChar}dir\\pnpm.cmd` },
          platform: "win32",
        }),
      ).toThrow(RangeError);

      expect(() =>
        resolvePnpmCommand(["run", "build"], {
          env: { ComSpec: `C:\\bad${badChar}\\cmd.exe` },
          platform: "win32",
        }),
      ).toThrow(RangeError);
    }

    expect(() =>
      resolvePnpmCommand(["run", "build"], {
        env: { npm_execpath: 'C:\\bad"dir\\pnpm.cmd' },
        platform: "win32",
      }),
    ).toThrow(RangeError);
  });

  test("handles extensionless or directory-like npm_execpath on win32 via pnpm.cmd fallback while keeping POSIX direct execution", () => {
    for (const npmExecPath of [
      "/c/Users/runner/AppData/Roaming/npm/pnpm",
      "C:\\Program Files\\nodejs\\pnpm",
      "pnpm",
      "C:\\tools\\pnpm.cmd\\",
      "C:/tools/pnpm.cmd/",
    ]) {
      expect(
        resolvePnpmCommand(args, {
          env: { npm_execpath: npmExecPath },
          platform: "win32",
        }),
      ).toEqual({
        command: "cmd.exe",
        args: [
          "/d",
          "/e:on",
          "/v:off",
          "/s",
          "/c",
          '"pnpm.cmd --filter @goodfetch/website run build"',
        ],
        shell: false,
        windowsVerbatimArguments: true,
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
      windowsVerbatimArguments: false,
    });
  });

  test("falls back to direct cmd.exe with pnpm.cmd on Windows and pnpm on POSIX when npm_execpath is absent or not pnpm", () => {
    for (const env of [{}, { npm_execpath: "C:\\Program Files\\nodejs\\npm-cli.js" }]) {
      expect(resolvePnpmCommand(args, { env, platform: "win32" })).toEqual({
        command: "cmd.exe",
        args: [
          "/d",
          "/e:on",
          "/v:off",
          "/s",
          "/c",
          '"pnpm.cmd --filter @goodfetch/website run build"',
        ],
        shell: false,
        windowsVerbatimArguments: true,
      });
      expect(resolvePnpmCommand(args, { env, platform: "linux" })).toEqual({
        command: "pnpm",
        args: [...args],
        shell: false,
        windowsVerbatimArguments: false,
      });
    }

    expect(
      resolvePnpmCommand(args, {
        env: { COMSPEC: "D:/Custom/cmd.exe" },
        platform: "win32",
      }),
    ).toEqual({
      command: "D:\\Custom\\cmd.exe",
      args: [
        "/d",
        "/e:on",
        "/v:off",
        "/s",
        "/c",
        '"pnpm.cmd --filter @goodfetch/website run build"',
      ],
      shell: false,
      windowsVerbatimArguments: true,
    });
  });

  test("spawning a direct cmd.exe PnpmCommand shape emits zero Node 24+ DEP0190 warnings", () => {
    const resolved = resolvePnpmCommand(args, {
      env: { npm_execpath: "C:\\Program Files\\nodejs\\pnpm.cmd" },
      platform: "win32",
    });
    expect(resolved.command).toBe("cmd.exe");
    expect(resolved.shell).toBe(false);
    expect(resolved.windowsVerbatimArguments).toBe(true);
    expect(resolved.args.slice(0, 5)).toEqual(["/d", "/e:on", "/v:off", "/s", "/c"]);

    const probeConfig = JSON.stringify({
      command: resolved.command,
      winArgs: [...resolved.args.slice(0, 5), '"exit /b 0"'],
      shell: resolved.shell,
      windowsVerbatimArguments: resolved.windowsVerbatimArguments,
    });
    const probe = spawnSync(
      process.execPath,
      [
        "--throw-deprecation",
        "-e",
        [
          'const cp = require("node:child_process");',
          "const { command, winArgs, shell, windowsVerbatimArguments } = JSON.parse(process.env.GOODFETCH_PNPM_PROBE);",
          'const isWin = process.platform === "win32";',
          "const target = isWin ? command : process.execPath;",
          'const targetArgs = isWin ? winArgs : ["-e", "process.exit(0)"];',
          'const r = cp.spawnSync(target, targetArgs, { shell, windowsVerbatimArguments, stdio: "ignore" });',
          "if (r.error) throw r.error;",
          "if (r.status !== 0) process.exit(r.status ?? 1);",
        ].join(" "),
      ],
      {
        encoding: "utf8",
        env: { ...process.env, GOODFETCH_PNPM_PROBE: probeConfig },
        shell: false,
      },
    );
    expect(probe.error).toBeUndefined();
    expect(probe.stderr).not.toContain("DEP0190");
    expect(probe.status).toBe(0);
  });
});
