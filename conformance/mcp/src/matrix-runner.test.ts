// Unit tests for `validateJsonRpcLine` in `matrix-runner.ts`.
import { describe, expect, test } from "vitest";
import { StrictStdoutError, validateJsonRpcLine } from "./matrix-runner.ts";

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
