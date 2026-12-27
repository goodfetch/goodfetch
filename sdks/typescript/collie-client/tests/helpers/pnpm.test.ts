// Unit tests for cross-platform `pnpm` invocation resolution (POSIX + Windows).
import { spawnSync } from "node:child_process";
import { describe, expect, test } from "vitest";
import { resolvePnpmInvocation } from "./pnpm.ts";

describe("resolvePnpmInvocation", { tags: ["hermetic"] }, () => {
  test("uses the current Node executable when forwarded launch options are undefined", () => {
    const invocation = resolvePnpmInvocation(["--version"], {
      platform: undefined,
      execPath: undefined,
      env: { npm_execpath: "pnpm.cjs" },
    });

    expect(invocation).toEqual({
      command: process.execPath,
      args: ["pnpm.cjs", "--version"],
      shell: false,
      windowsVerbatimArguments: false,
    });
  });

  test("runs .cjs/.js/.mjs npm_execpath via process.execPath without a shell on win32 and POSIX", () => {
    expect(
      resolvePnpmInvocation(["--dir", "D:\\repo\\pkg", "run", "lint"], {
        platform: "win32",
        execPath: "C:\\Program Files\\nodejs\\node.exe",
        env: {
          npm_execpath:
            "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\node_modules\\pnpm\\bin\\pnpm.cjs",
        },
      }),
    ).toEqual({
      command: "C:\\Program Files\\nodejs\\node.exe",
      args: [
        "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\node_modules\\pnpm\\bin\\pnpm.cjs",
        "--dir",
        "D:\\repo\\pkg",
        "run",
        "lint",
      ],
      shell: false,
      windowsVerbatimArguments: false,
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
      windowsVerbatimArguments: false,
    });
  });

  test("runs standalone pnpm.exe/.com directly without a shell on win32 (case-insensitive)", () => {
    expect(
      resolvePnpmInvocation(["pack", "--pack-destination", "C:\\tmp\\out"], {
        platform: "win32",
        execPath: "C:\\nodejs\\node.exe",
        env: { npm_execpath: "C:\\Users\\runneradmin\\setup-pnpm\\PNPM.EXE" },
      }),
    ).toEqual({
      command: "C:\\Users\\runneradmin\\setup-pnpm\\PNPM.EXE",
      args: ["pack", "--pack-destination", "C:\\tmp\\out"],
      shell: false,
      windowsVerbatimArguments: false,
    });

    expect(
      resolvePnpmInvocation(["run", "lint"], {
        platform: "win32",
        execPath: "C:\\nodejs\\node.exe",
        env: { npm_execpath: "C:\\Users\\runneradmin\\setup-pnpm\\pnpm.com" },
      }),
    ).toEqual({
      command: "C:\\Users\\runneradmin\\setup-pnpm\\pnpm.com",
      args: ["run", "lint"],
      shell: false,
      windowsVerbatimArguments: false,
    });
  });

  test("looks up npm_execpath case-insensitively on win32 without empty-key shadowing while staying case-sensitive on POSIX", () => {
    expect(
      resolvePnpmInvocation(["--dir", "D:\\repo\\pkg", "run", "lint"], {
        platform: "win32",
        execPath: "C:\\nodejs\\node.exe",
        env: {
          NPM_EXECPATH:
            "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\node_modules\\pnpm\\bin\\pnpm.cjs",
        },
      }),
    ).toEqual({
      command: "C:\\nodejs\\node.exe",
      args: [
        "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\node_modules\\pnpm\\bin\\pnpm.cjs",
        "--dir",
        "D:\\repo\\pkg",
        "run",
        "lint",
      ],
      shell: false,
      windowsVerbatimArguments: false,
    });

    expect(
      resolvePnpmInvocation(["run", "lint"], {
        platform: "win32",
        execPath: "C:\\nodejs\\node.exe",
        env: {
          npm_execpath: "",
          NPM_EXECPATH: "C:\\Users\\runneradmin\\pnpm\\bin\\pnpm.mjs",
        },
      }),
    ).toEqual({
      command: "C:\\nodejs\\node.exe",
      args: ["C:\\Users\\runneradmin\\pnpm\\bin\\pnpm.mjs", "run", "lint"],
      shell: false,
      windowsVerbatimArguments: false,
    });

    expect(
      resolvePnpmInvocation(["run", "lint"], {
        platform: "win32",
        execPath: "C:\\nodejs\\node.exe",
        env: {
          NPM_EXECPATH: "C:\\fallback\\pnpm.cjs",
          npm_execpath: "C:\\exact\\pnpm.cjs",
        },
      }),
    ).toEqual({
      command: "C:\\nodejs\\node.exe",
      args: ["C:\\exact\\pnpm.cjs", "run", "lint"],
      shell: false,
      windowsVerbatimArguments: false,
    });

    expect(
      resolvePnpmInvocation(["exec", "publint"], {
        platform: "linux",
        execPath: "/usr/local/bin/node",
        env: { NPM_EXECPATH: "/opt/pnpm/pnpm.cjs" },
      }),
    ).toEqual({
      command: "pnpm",
      args: ["exec", "publint"],
      shell: false,
      windowsVerbatimArguments: false,
    });
  });

  test("invokes .cmd/.bat shims via direct cmd.exe with windowsVerbatimArguments, slash normalization, and ComSpec lookup", () => {
    expect(
      resolvePnpmInvocation(["exec", "tsc", "--noEmit"], {
        platform: "win32",
        execPath: "C:\\nodejs\\node.exe",
        env: { npm_execpath: "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\pnpm.cmd" },
      }),
    ).toEqual({
      command: "cmd.exe",
      args: [
        "/d",
        "/e:on",
        "/v:off",
        "/s",
        "/c",
        '""C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\pnpm.cmd" exec tsc --noEmit"',
      ],
      shell: false,
      windowsVerbatimArguments: true,
    });

    expect(
      resolvePnpmInvocation(["exec", "tsc", "--noEmit"], {
        platform: "win32",
        execPath: "C:\\nodejs\\node.exe",
        env: { npm_execpath: "C:/Program Files/pnpm/pnpm.cmd" },
      }),
    ).toEqual({
      command: "cmd.exe",
      args: [
        "/d",
        "/e:on",
        "/v:off",
        "/s",
        "/c",
        '""C:\\Program Files\\pnpm\\pnpm.cmd" exec tsc --noEmit"',
      ],
      shell: false,
      windowsVerbatimArguments: true,
    });

    expect(
      resolvePnpmInvocation(["exec", "tsc", "--noEmit"], {
        platform: "win32",
        execPath: "C:\\nodejs\\node.exe",
        env: {
          ComSpec: "",
          COMSPEC: "D:/Custom Shell/cmd.exe",
          npm_execpath: "C:/Users/runneradmin/AppData/Roaming/npm/pnpm.bat",
        },
      }),
    ).toEqual({
      command: "D:\\Custom Shell\\cmd.exe",
      args: [
        "/d",
        "/e:on",
        "/v:off",
        "/s",
        "/c",
        '""C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\pnpm.bat" exec tsc --noEmit"',
      ],
      shell: false,
      windowsVerbatimArguments: true,
    });

    expect(
      resolvePnpmInvocation(["run", "lint"], {
        platform: "win32",
        execPath: "C:\\nodejs\\node.exe",
        env: {
          COMSPEC: "D:\\fallback\\cmd.exe",
          ComSpec: "C:\\Windows\\System32\\cmd.exe",
          npm_execpath: "C:\\tools\\pnpm.cmd",
        },
      }),
    ).toEqual({
      command: "C:\\Windows\\System32\\cmd.exe",
      args: ["/d", "/e:on", "/v:off", "/s", "/c", '""C:\\tools\\pnpm.cmd" run lint"'],
      shell: false,
      windowsVerbatimArguments: true,
    });
  });

  test("falls back to direct cmd.exe with bare pnpm on win32 for extensionless, .ps1, directory, unset, or non-pnpm npm_execpath", () => {
    for (const env of [
      {},
      { npm_execpath: "C:\\nodejs\\node_modules\\npm\\bin\\npm-cli.js" },
      { npm_execpath: "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\pnpm" },
      { npm_execpath: "/c/Users/runneradmin/AppData/Roaming/npm/pnpm" },
      { npm_execpath: "pnpm" },
      { npm_execpath: "C:\\Users\\runneradmin\\AppData\\Roaming\\npm\\pnpm.ps1" },
      { npm_execpath: "C:\\tools\\pnpm.cmd\\" },
      { npm_execpath: "C:/tools/pnpm.cmd/" },
      { npm_execpath: "C:\\tools\\pnpm.exe\\" },
      { npm_execpath: "C:/tools/pnpm.cjs/" },
    ]) {
      expect(
        resolvePnpmInvocation(["run", "lint"], {
          platform: "win32",
          execPath: "C:\\nodejs\\node.exe",
          env,
        }),
      ).toEqual({
        command: "cmd.exe",
        args: ["/d", "/e:on", "/v:off", "/s", "/c", '"pnpm run lint"'],
        shell: false,
        windowsVerbatimArguments: true,
      });
    }

    expect(
      resolvePnpmInvocation(["run", "lint"], {
        platform: "win32",
        execPath: "C:\\nodejs\\node.exe",
        env: { COMSPEC: "D:/Custom/cmd.exe" },
      }),
    ).toEqual({
      command: "D:\\Custom\\cmd.exe",
      args: ["/d", "/e:on", "/v:off", "/s", "/c", '"pnpm run lint"'],
      shell: false,
      windowsVerbatimArguments: true,
    });
  });

  test("runs pnpm binary directly without a shell on POSIX and rejects directory npm_execpath", () => {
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
      windowsVerbatimArguments: false,
    });

    for (const env of [{}, { npm_execpath: "/usr/local/bin/pnpm/" }]) {
      expect(
        resolvePnpmInvocation(["exec", "publint"], {
          platform: "linux",
          execPath: "/usr/local/bin/node",
          env,
        }),
      ).toEqual({
        command: "pnpm",
        args: ["exec", "publint"],
        shell: false,
        windowsVerbatimArguments: false,
      });
    }
  });

  test("quotes direct cmd.exe executables and arguments safely against BatBadBut, delayed expansion, and metacharacters", () => {
    const resolved = resolvePnpmInvocation(
      [
        "run",
        "D:\\repo\\pkg",
        "script with spaces",
        'a"&calc&"b',
        'a"b',
        'a\\"b',
        '"',
        "C:\\Program Files\\out\\",
        "C:\\Program Files\\out\\\\",
        "%TEMP%",
        "foo\\%PATH%\\",
        "!TEMP!",
        "--filter=@goodfetch/collie=1",
        "a,b",
        "a;b",
        "a&b|c^d<e>f(g)",
        "",
      ],
      {
        platform: "win32",
        env: { npm_execpath: "C:/Program Files (x86)/pnpm 100%!bang!/pnpm.cmd" },
      },
    );

    const expectedCmdLine = [
      '"C:\\Program Files (x86)\\pnpm 100%%cd:~,%!bang!\\pnpm.cmd"',
      "run",
      '"D:\\repo\\pkg"',
      '"script with spaces"',
      '"a""&calc&""b"',
      '"a""b"',
      '"a\\\\""b"',
      '""""',
      '"C:\\Program Files\\out\\\\"',
      '"C:\\Program Files\\out\\\\\\\\"',
      '"%%cd:~,%TEMP%%cd:~,%"',
      '"foo\\%%cd:~,%PATH%%cd:~,%\\\\"',
      '"!TEMP!"',
      '"--filter=@goodfetch/collie=1"',
      '"a,b"',
      '"a;b"',
      '"a&b|c^d<e>f(g)"',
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
        resolvePnpmInvocation(["run", `bad${badChar}arg`], {
          platform: "win32",
          env: { npm_execpath: "C:\\tools\\pnpm.cmd" },
        }),
      ).toThrow(RangeError);

      expect(() =>
        resolvePnpmInvocation(["run", "lint"], {
          platform: "win32",
          env: { npm_execpath: `C:\\bad${badChar}dir\\pnpm.cmd` },
        }),
      ).toThrow(RangeError);

      expect(() =>
        resolvePnpmInvocation(["run", "lint"], {
          platform: "win32",
          env: { ComSpec: `C:\\bad${badChar}dir\\cmd.exe` },
        }),
      ).toThrow(RangeError);
    }

    expect(() =>
      resolvePnpmInvocation(["run", "lint"], {
        platform: "win32",
        env: { npm_execpath: 'C:\\bad"dir\\pnpm.cmd' },
      }),
    ).toThrow(RangeError);
  });

  test("spawning a direct cmd.exe invocation shape emits zero Node 24+ DEP0190 warnings", () => {
    const resolved = resolvePnpmInvocation(["run", "lint"], {
      platform: "win32",
      env: { npm_execpath: "C:\\Program Files\\nodejs\\pnpm.cmd" },
    });
    expect(resolved.shell).toBe(false);
    expect(resolved.windowsVerbatimArguments).toBe(true);
    expect(resolved.args.slice(0, 5)).toEqual(["/d", "/e:on", "/v:off", "/s", "/c"]);

    const probe = spawnSync(
      process.execPath,
      [
        "--throw-deprecation",
        "-e",
        [
          'const cp = require("node:child_process");',
          `const shell = ${JSON.stringify(resolved.shell)};`,
          `const windowsVerbatimArguments = ${JSON.stringify(resolved.windowsVerbatimArguments)};`,
          `const winCommand = ${JSON.stringify(resolved.command)};`,
          `const winFlags = ${JSON.stringify(resolved.args.slice(0, 5))};`,
          'const r = process.platform === "win32"',
          '  ? cp.spawnSync(winCommand, [...winFlags, \'"exit /b 0"\'], { shell, windowsVerbatimArguments, stdio: "ignore" })',
          '  : cp.spawnSync(process.execPath, ["-e", "process.exit(0)"], { shell, windowsVerbatimArguments, stdio: "ignore" });',
          "if (r.error) throw r.error;",
          "if (r.status !== 0) process.exit(r.status ?? 1);",
        ].join(" "),
      ],
      { encoding: "utf8", shell: false },
    );
    expect(probe.error).toBeUndefined();
    expect(probe.stderr).not.toContain("DEP0190");
    expect(probe.status).toBe(0);
  });
});
