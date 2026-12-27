// Each Product supplies its generated wire identities and its own Error class.
// Changes to the generated groups must also have guidance here.
function groupFixes(name: string) {
  return {
    program: "Check the Integration's action inputs, settings, or parameters and try again.",
    refused: "Check the Daemon policy, limits, token, or approval rules before retrying.",
    page: "Inspect the Run trace and adjust the Recipe, selector, wait, or access mode.",
    model: "Check the Model provider configuration or switch to another model.",
    deadline_exceeded: "Increase the timeout or wait budget and try again.",
    unavailable: `Check that the ${name} Daemon and network dependencies are reachable and retry.`,
    internal: `Inspect the ${name} Daemon logs and report the internal error if it persists.`,
  };
}

type ErrorGroup = keyof ReturnType<typeof groupFixes>;

export interface IntegrationErrorEntry {
  readonly code: string;
  readonly group: ErrorGroup;
  readonly fix: string;
}

export class ToolError extends Error {
  readonly code: string;
  readonly group: ErrorGroup;
  readonly fix: string;
  readonly details: Readonly<Record<string, unknown>> | undefined;
  readonly httpStatus: number | undefined;

  constructor(
    init: IntegrationErrorEntry & {
      readonly message: string;
      readonly details?: Readonly<Record<string, unknown>> | undefined;
      readonly httpStatus?: number | undefined;
    },
  ) {
    super(`[${init.code}] (${init.group}) ${init.message} Fix: ${init.fix}`);
    this.name = "IntegrationToolError";
    this.code = init.code;
    this.group = init.group;
    this.fix = init.fix;
    this.details = init.details;
    this.httpStatus = init.httpStatus;
  }
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

interface GeneratedErrors {
  readonly normalizeGroup: (raw: unknown) => ErrorGroup;
  readonly rpcErrorIdentity: (
    wire: unknown,
    data: Record<string, unknown> | undefined,
    status: number,
  ) => { code: string; group: ErrorGroup };
}

export interface Integration {
  readonly product: "collie" | "foxhound";
  readonly protocolVersion: string;
  readonly IntegrationToolError: typeof ToolError;
  readonly fixForErrorCode: (code: string, group: ErrorGroup, message?: string) => string;
  readonly mapCatalogError: (entry: {
    readonly code: string;
    readonly group: string;
    readonly description?: string | undefined;
  }) => IntegrationErrorEntry;
  readonly parseRpcError: (body: unknown, httpStatus: number) => ToolError;
}

export function integrationFor(
  product: Integration["product"],
  protocolVersion: string,
  IntegrationToolError: typeof ToolError,
  { normalizeGroup, rpcErrorIdentity }: GeneratedErrors,
): Integration {
  const name = product === "collie" ? "Collie" : "Foxhound";
  const guidance = groupFixes(name);

  function fixForErrorCode(code: string, group: ErrorGroup, message?: string): string {
    if (code === "unauthorized" || code === "token_invalid") {
      return "Verify the Daemon HTTP listener Bearer token in the Integration credentials.";
    }
    if (code === "protocol_version_unsupported") {
      return `Upgrade the ${name} Integration or Daemon so their protocol versions match.`;
    }
    if (code === "cdp_url_not_allowed") {
      return "Remove the loopback cdp_url; Integrations act for a model and cannot attach to local browsers.";
    }
    if (code === "setting_locked") {
      return "Remove locked settings (model keys, Secret bindings, prices) from Integration run parameters.";
    }
    if (code === "egress_refused") {
      return "Use a publicly reachable webhook or target URL allowed by the Daemon's egress policy.";
    }
    const detail = message?.trim();
    return detail ? `${guidance[group]} (${code}: ${detail})` : guidance[group];
  }

  const mapCatalogError: Integration["mapCatalogError"] = (entry) => {
    const group = normalizeGroup(entry.group);
    return {
      code: entry.code,
      group,
      fix: fixForErrorCode(entry.code, group, entry.description),
    };
  };

  function parseRpcError(body: unknown, httpStatus: number): ToolError {
    if (isRecord(body) && isRecord(body["error"])) {
      const rpcErr = body["error"];
      const data = isRecord(rpcErr["data"]) ? rpcErr["data"] : undefined;
      const { code: rawCode, group } = rpcErrorIdentity(rpcErr["code"], data, httpStatus);
      const message =
        typeof rpcErr["message"] === "string" ? rpcErr["message"] : `HTTP ${httpStatus} RPC error`;
      const explicitFix =
        typeof data?.["fix"] === "string" && data["fix"].trim().length > 0
          ? data["fix"]
          : fixForErrorCode(rawCode, group, message);
      const details = isRecord(data?.["details"]) ? data["details"] : data;
      return new IntegrationToolError({
        code: rawCode,
        group,
        fix: explicitFix,
        message,
        details,
        httpStatus,
      });
    }

    const refused = httpStatus === 401 || httpStatus === 403;
    const code = refused ? "unauthorized" : "unavailable";
    const group = refused ? "refused" : "unavailable";
    const message = `Daemon HTTP listener returned status ${httpStatus}`;
    return new IntegrationToolError({
      code,
      group,
      fix: fixForErrorCode(code, group, message),
      message,
      httpStatus,
    });
  }

  return {
    product,
    protocolVersion,
    IntegrationToolError,
    fixForErrorCode,
    mapCatalogError,
    parseRpcError,
  };
}
