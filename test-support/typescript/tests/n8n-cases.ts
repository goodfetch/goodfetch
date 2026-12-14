// Shared inputs for the two Products' Integration and standalone n8n parsers.
// Keep the reference tables and verification vectors out of the nodes (ADR 0027).
import type { ErrorGroup } from "@goodfetch/collie-client";
import type { VerifyStandardWebhookSignatureOptions } from "@goodfetch/collie-client/runtime";
import { webhookSignatures, type VerificationCase } from "@goodfetch/test-support";

interface RpcCase {
  name: string;
  body: unknown;
  status: number;
  expected: { code: string; group: ErrorGroup; fix?: string | undefined };
}

// ADRs 0038 and 0079. Keep this expectation independent of the generator
// that supplies both the SDK and the four Integration parsers.
const groups: Readonly<Record<number, ErrorGroup>> = {
  [-32001]: "program",
  [-32002]: "refused",
  [-32003]: "page",
  [-32004]: "model",
  [-32005]: "deadline_exceeded",
  [-32006]: "unavailable",
  [-32007]: "internal",
  [-32700]: "internal",
  [-32600]: "internal",
  [-32601]: "program",
  [-32602]: "program",
  [-32603]: "internal",
  [-32999]: "internal",
};

const conflicts = [
  { wire: -32700, code: "invalid_params", group: "internal" },
  { wire: -32006, code: "invalid_params", group: "unavailable" },
  { wire: -32099, code: "method_not_found", group: "internal" },
] as const;

const httpFallbacks = [
  { status: 401, code: "unauthorized", group: "refused" },
  { status: 403, code: "unauthorized", group: "refused" },
  { status: 503, code: "unavailable", group: "unavailable" },
] as const;

export const rpcErrorCases: RpcCase[] = [
  ...Object.entries(groups).map(([wire, group]) => {
    const data = { code: "future_failure", fix: "retry later" };
    return {
      name: `maps JSON-RPC ${wire} to ${group} even for a new Error code`,
      body: {
        error: { code: Number(wire), message: "failed", data: { ...data, retryable: false } },
      },
      status: 400,
      expected: { ...data, group },
    };
  }),
  ...conflicts.map(({ wire, code, group }) => ({
    name: `uses ${wire} over conflicting ${code} and data.group`,
    body: {
      error: { code: wire, message: "failed", data: { code, retryable: false, group: "program" } },
    },
    status: 400,
    expected: { code, group },
  })),
  {
    name: "keeps a group supplied without a numeric code",
    body: { error: { message: "failed", data: { code: "future_failure", group: "page" } } },
    status: 400,
    expected: { code: "future_failure", group: "page" },
  },
  ...[401, 403].map((status): RpcCase => ({
    name: `reports the Daemon's HTTP ${status} invalid_request as refused`,
    status,
    body: {
      jsonrpc: "2.0",
      id: null,
      error: {
        code: -32600,
        message: "request refused",
        data: { code: "invalid_request", retryable: false },
      },
    },
    expected: { code: "invalid_request", group: "refused" },
  })),
  {
    name: "keeps the engine failure when masking an HTTP refusal failed",
    status: 403,
    body: {
      error: {
        code: -32007,
        message: "The engine stopped on a bug in Goodfetch",
        data: { code: "engine_panicked", retryable: false, ended: "engine" },
      },
    },
    expected: { code: "engine_panicked", group: "internal" },
  },
  ...httpFallbacks.map(({ status, code, group }) => ({
    name: `keeps the HTTP ${status} fallback without an RPC body`,
    status,
    body: null,
    expected: { code, group },
  })),
];

type Delivery = Pick<
  VerifyStandardWebhookSignatureOptions,
  "endpoint" | "nowSeconds" | "toleranceSeconds"
> & {
  rawBody: string;
  headers: Record<string, string | undefined>;
  secret: string;
};

function delivery(vector: VerificationCase, secret: string): Delivery {
  return {
    rawBody: vector.body,
    headers: {
      "webhook-id": vector.id ?? undefined,
      "webhook-timestamp": vector.timestamp ?? undefined,
      "webhook-signature": vector.signature ?? undefined,
    },
    endpoint: vector.endpoint ?? undefined,
    nowSeconds: vector.now,
    secret,
  };
}

const { verifications } = webhookSignatures();
const published = verifications.find(({ name }) => name === "v1_published");
if (published?.trusted[0] === undefined) throw new Error("Missing published v1 fixture");
const signed = delivery(published, published.trusted[0]);

export const webhookCases: { name: string; attempts: Delivery[]; valid: boolean }[] = [
  ...verifications.map((vector) => ({
    name: vector.name,
    attempts: vector.trusted.map((secret) => delivery(vector, secret)),
    valid: vector.outcome === "verified",
  })),
  { name: "empty v1 endpoint", attempts: [{ ...signed, endpoint: "" }], valid: false },
  { name: "dotted v1 endpoint", attempts: [{ ...signed, endpoint: "ep.invalid" }], valid: false },
  { name: "valid v1 endpoint", attempts: [{ ...signed, endpoint: "ep_valid" }], valid: true },
  ...[
    { name: "invalid clock", offset: Number.NaN, tolerance: 300, valid: false },
    { name: "infinite clock", offset: Number.POSITIVE_INFINITY, tolerance: 300, valid: false },
    { name: "invalid tolerance", offset: 0, tolerance: Number.NaN, valid: false },
    { name: "infinite tolerance", offset: 301, tolerance: Number.POSITIVE_INFINITY, valid: false },
    { name: "negative tolerance", offset: 0, tolerance: -1, valid: false },
    { name: "exact time", offset: 0, tolerance: 0, valid: true },
    { name: "zero tolerance mismatch", offset: 1, tolerance: 0, valid: false },
  ].map(({ name, offset, tolerance, valid }) => ({
    name,
    attempts: [{ ...signed, nowSeconds: published.now + offset, toleranceSeconds: tolerance }],
    valid,
  })),
];
