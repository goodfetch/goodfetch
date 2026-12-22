// Unit tests for `cleanCollieEnv` and `validateJsonRpcLine` in `matrix-runner.ts`.
import { describe, expect, test } from "vitest";
import { cleanCollieEnv, StrictStdoutError, validateJsonRpcLine } from "./matrix-runner.ts";

describe("cleanCollieEnv", () => {
  test("preserves non-empty GOODFETCH_BROWSERS_PATH while stripping other GOODFETCH_* vars", () => {
    const env = cleanCollieEnv("/tmp/isolated-home", {
      PATH: "/usr/bin",
      GOODFETCH_BROWSERS_PATH: "/tmp/goodfetch-browsers-cache",
      GOODFETCH_LAZYFS: "/tmp/lazyfs",
      GOODFETCH_HOME: "/tmp/inherited-home",
      GOODFETCH_TEST_SUITE: "release",
      UNSET_VAR: undefined,
    });

    expect(env).toEqual({
      PATH: "/usr/bin",
      GOODFETCH_BROWSERS_PATH: "/tmp/goodfetch-browsers-cache",
      GOODFETCH_HOME: "/tmp/isolated-home",
    });
  });

  test("strips empty or undefined GOODFETCH_BROWSERS_PATH", () => {
    const emptyEnv = cleanCollieEnv("/tmp/isolated-home", {
      PATH: "/usr/bin",
      GOODFETCH_BROWSERS_PATH: "",
      GOODFETCH_LAZYFS: "/tmp/lazyfs",
    });
    expect(emptyEnv).toEqual({
      PATH: "/usr/bin",
      GOODFETCH_HOME: "/tmp/isolated-home",
    });

    const undefinedEnv = cleanCollieEnv("/tmp/isolated-home", {
      PATH: "/usr/bin",
      GOODFETCH_BROWSERS_PATH: undefined,
    });
    expect(undefinedEnv).toEqual({
      PATH: "/usr/bin",
      GOODFETCH_HOME: "/tmp/isolated-home",
    });
  });
});

describe("validateJsonRpcLine", () => {
  test("parses valid JSON-RPC 2.0 request, notification, result, and error messages", () => {
    const request = validateJsonRpcLine(
      JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/list", params: {} }),
    );
    expect(request).toEqual({ jsonrpc: "2.0", id: 1, method: "tools/list", params: {} });

    const notification = validateJsonRpcLine(
      JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }),
    );
    expect(notification).toEqual({ jsonrpc: "2.0", method: "notifications/initialized" });

    const result = validateJsonRpcLine(
      JSON.stringify({
        jsonrpc: "2.0",
        id: "req-1",
        result: { protocolVersion: "2025-11-25", capabilities: {} },
      }),
    );
    expect("result" in result && result.result["protocolVersion"]).toBe("2025-11-25");

    const error = validateJsonRpcLine(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 2,
        error: { code: -32601, message: "method not found" },
      }),
    );
    expect("error" in error && error.error.code).toBe(-32601);
  });

  test.for<[string, string]>([
    ["empty line", ""],
    ["whitespace-padded line", ' {"jsonrpc":"2.0","method":"ping"}'],
    ["invalid JSON", "stray log line"],
    ["non-object JSON", "42"],
    ["missing jsonrpc 2.0", JSON.stringify({ jsonrpc: "1.0", id: 1, result: {} })],
    ["object with only jsonrpc 2.0", JSON.stringify({ jsonrpc: "2.0" })],
  ])("rejects %s with StrictStdoutError", ([, line]) => {
    expect(() => validateJsonRpcLine(line)).toThrow(StrictStdoutError);
  });
});
