export const DEFAULT_PROTOCOL_VERSION = "0.1" as const;
export const RPC_PATH = "/v1/rpc" as const;

export type N8nErrorGroup =
  | "program"
  | "refused"
  | "page"
  | "model"
  | "deadline_exceeded"
  | "unavailable"
  | "internal";

export type N8nGenericValue = string | object | number | boolean | undefined | null;

export interface N8nDataObject {
  [key: string]: N8nGenericValue | N8nDataObject | N8nGenericValue[] | N8nDataObject[];
}

export interface N8nCredentials {
  readonly baseUrl: string;
  readonly token: string;
  readonly protocolVersion: string;
}

export interface N8nErrorInfo {
  readonly code: string;
  readonly group: N8nErrorGroup;
  readonly fix: string;
  readonly message: string;
  readonly httpStatus?: number | undefined;
  readonly details?: N8nDataObject | undefined;
}

export interface N8nErrorMetadata {
  readonly code: string;
  readonly group: N8nErrorGroup;
  readonly fix: string;
  readonly httpCode: string | undefined;
  readonly details: N8nDataObject | undefined;
}

export interface N8nHttpRequestOptions {
  readonly method: "POST";
  readonly url: string;
  readonly headers: Record<string, string>;
  readonly body: {
    readonly jsonrpc: "2.0";
    readonly id: 1;
    readonly method: string;
    readonly params: N8nDataObject;
  };
  readonly json: true;
  readonly returnFullResponse: true;
  readonly ignoreHttpStatusErrors: true;
}

export interface N8nHttpHelper {
  httpRequest(options: N8nHttpRequestOptions): Promise<unknown>;
}

export type N8nNodeErrorConstructor<TNode, TError extends Error> = new (
  node: TNode,
  message: string,
  options?: { readonly description: string },
) => TError;

export interface N8nRpcConfig<TNode, TError extends Error> {
  readonly product: string;
  readonly form: string;
  readonly productName: string;
  readonly packageName: string;
  readonly fallbackNode: TNode;
  readonly NodeOperationError: N8nNodeErrorConstructor<TNode, TError>;
  readonly normalizeGroup: (raw: unknown) => N8nErrorGroup;
  readonly rpcErrorIdentity: (
    wire: unknown,
    data: Record<string, unknown> | undefined,
    status: number,
  ) => { code: string; group: N8nErrorGroup };
}

export interface N8nRpcCallOptions<TNode> {
  readonly helpers: N8nHttpHelper;
  readonly credentials: N8nCredentials;
  readonly method: string;
  readonly params: N8nDataObject;
  readonly node?: TNode | undefined;
}

export interface N8nRpcClient<TNode, TError extends Error> {
  readErrorMetadata(error: unknown): N8nErrorMetadata | undefined;
  createNodeError(info: N8nErrorInfo, node?: TNode): TError;
  fixForError(code: string, group: N8nErrorGroup, message?: string): string;
  mapCatalogErrorToN8n(
    entry: {
      readonly code: string;
      readonly group: string;
      readonly description?: string | undefined;
    },
    node?: TNode,
  ): TError;
  parseCredentials(raw: N8nDataObject, node?: TNode): N8nCredentials;
  parseJsonObjectParam(raw: unknown, fieldName: string, node?: TNode): N8nDataObject | undefined;
  parseJsonStringArrayParam(raw: unknown, fieldName: string, node?: TNode): string[] | undefined;
  parseRpcErrorResponse(body: unknown, httpStatus: number, node?: TNode): TError;
  callRpc(options: N8nRpcCallOptions<TNode>): Promise<N8nDataObject>;
}

export function isRecord(value: unknown): value is N8nDataObject {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function readStringParam(raw: unknown, fallback = ""): string {
  return typeof raw === "string" ? raw : fallback;
}

function groupFixGuidance(productName: string): Readonly<Record<N8nErrorGroup, string>> {
  return {
    program: "Check the n8n node parameters, JSON inputs, or settings and try again.",
    refused: `Check the ${productName} Daemon policy, limits, token, or approval rules before retrying.`,
    page: "Inspect the Run trace and adjust the Recipe, selector, wait, or access mode.",
    model: "Check the Model provider configuration or switch to another model.",
    deadline_exceeded: "Increase the timeout or wait budget and try again.",
    unavailable: `Check that the ${productName} Daemon and network dependencies are reachable and retry.`,
    internal: `Inspect the ${productName} Daemon logs and report the internal error if it persists.`,
  };
}

export function createN8nRpc<TNode, TError extends Error>(
  config: N8nRpcConfig<TNode, TError>,
): N8nRpcClient<TNode, TError> {
  const {
    product,
    form,
    productName,
    packageName,
    fallbackNode,
    NodeOperationError,
    normalizeGroup,
    rpcErrorIdentity,
  } = config;
  const guidance = groupFixGuidance(productName);
  const errorMetadata = new WeakMap<Error, N8nErrorMetadata>();

  function readErrorMetadata(error: unknown): N8nErrorMetadata | undefined {
    return error instanceof Error ? errorMetadata.get(error) : undefined;
  }

  function createNodeError(info: N8nErrorInfo, node?: TNode): TError {
    const err = new NodeOperationError(
      node ?? fallbackNode,
      `[${info.code}] (${info.group}) ${info.message} Fix: ${info.fix}`,
      {
        description: `code=${info.code} group=${info.group} fix=${info.fix}`,
      },
    );
    errorMetadata.set(err, {
      code: info.code,
      group: info.group,
      fix: info.fix,
      httpCode: info.httpStatus === undefined ? undefined : String(info.httpStatus),
      details: info.details,
    });
    return err;
  }

  function fixForError(code: string, group: N8nErrorGroup, message?: string): string {
    if (code === "unauthorized" || code === "token_invalid") {
      return `Verify the ${productName} Daemon HTTP listener Bearer token in your n8n credentials.`;
    }
    if (code === "protocol_version_unsupported") {
      return `Upgrade \`${packageName}\` or the ${productName} Daemon so their protocol versions match.`;
    }
    if (code === "cdp_url_not_allowed") {
      return "Remove the loopback cdp_url; n8n nodes act for a model and cannot attach to local browsers.";
    }
    if (code === "setting_locked") {
      return "Remove locked settings (model keys, Secret bindings, prices) from the n8n node parameters.";
    }
    if (code === "egress_refused") {
      return "Use a publicly reachable webhook or target URL allowed by the Daemon's egress policy.";
    }
    if (message !== undefined && message.trim().length > 0) {
      return `${guidance[group]} (${code}: ${message.trim()})`;
    }
    return guidance[group];
  }

  function mapCatalogErrorToN8n(
    entry: {
      readonly code: string;
      readonly group: string;
      readonly description?: string | undefined;
    },
    node?: TNode,
  ): TError {
    const group = normalizeGroup(entry.group);
    const message =
      entry.description !== undefined && entry.description.trim().length > 0
        ? entry.description.trim()
        : entry.code;
    return createNodeError(
      {
        code: entry.code,
        group,
        fix: fixForError(entry.code, group, entry.description),
        message,
      },
      node,
    );
  }

  function parseCredentials(raw: N8nDataObject, node?: TNode): N8nCredentials {
    const rawBaseUrl = typeof raw["baseUrl"] === "string" ? raw["baseUrl"].trim() : "";
    const rawToken = typeof raw["token"] === "string" ? raw["token"] : "";
    const rawProtocol =
      typeof raw["protocolVersion"] === "string" && raw["protocolVersion"].trim().length > 0
        ? raw["protocolVersion"].trim()
        : DEFAULT_PROTOCOL_VERSION;

    if (rawBaseUrl.length === 0) {
      throw createNodeError(
        {
          code: "invalid_credentials",
          group: "program",
          fix: `Set Base URL in your Goodfetch ${productName} API credentials (for example http://127.0.0.1:7801).`,
          message: `Goodfetch ${productName} API credentials require a non-empty Base URL.`,
        },
        node,
      );
    }
    return {
      baseUrl: rawBaseUrl.replace(/\/+$/, ""),
      token: rawToken,
      protocolVersion: rawProtocol,
    };
  }

  function parseJsonObjectParam(
    raw: unknown,
    fieldName: string,
    node?: TNode,
  ): N8nDataObject | undefined {
    if (raw === undefined || raw === null || raw === "") {
      return undefined;
    }
    let parsed: unknown = raw;
    if (typeof raw === "string") {
      const trimmed = raw.trim();
      if (trimmed.length === 0) {
        return undefined;
      }
      try {
        parsed = JSON.parse(trimmed);
      } catch (error) {
        const detail = error instanceof Error ? error.message : String(error);
        throw createNodeError(
          {
            code: "invalid_json_parameter",
            group: "program",
            fix: `Provide a valid JSON object for ${fieldName}.`,
            message: `Invalid JSON in ${fieldName}: ${detail}`,
          },
          node,
        );
      }
    }
    if (!isRecord(parsed)) {
      throw createNodeError(
        {
          code: "invalid_json_parameter",
          group: "program",
          fix: `Provide a JSON object (not an array or primitive) for ${fieldName}.`,
          message: `${fieldName} must be a JSON object.`,
        },
        node,
      );
    }
    return parsed;
  }

  function parseJsonStringArrayParam(
    raw: unknown,
    fieldName: string,
    node?: TNode,
  ): string[] | undefined {
    if (raw === undefined || raw === null) {
      return undefined;
    }
    let parsed: unknown = raw;
    if (typeof raw === "string") {
      const trimmed = raw.trim();
      if (trimmed.length === 0) {
        return undefined;
      }
      try {
        parsed = JSON.parse(trimmed);
      } catch (error) {
        const detail = error instanceof Error ? error.message : String(error);
        throw createNodeError(
          {
            code: "invalid_json_parameter",
            group: "program",
            fix: `Provide a valid JSON array of strings for ${fieldName}.`,
            message: `Invalid JSON in ${fieldName}: ${detail}`,
          },
          node,
        );
      }
    }
    if (
      !Array.isArray(parsed) ||
      !parsed.every((item): item is string => typeof item === "string")
    ) {
      throw createNodeError(
        {
          code: "invalid_json_parameter",
          group: "program",
          fix: `Provide a JSON array of strings for ${fieldName}.`,
          message: `${fieldName} must be a JSON array of strings.`,
        },
        node,
      );
    }
    return [...parsed];
  }

  function parseRpcErrorResponse(body: unknown, httpStatus: number, node?: TNode): TError {
    let parsedBody: unknown = body;
    if (typeof body === "string" && body.trim().length > 0) {
      try {
        parsedBody = JSON.parse(body);
      } catch {
        parsedBody = null;
      }
    }

    if (isRecord(parsedBody) && isRecord(parsedBody["error"])) {
      const rpcErr = parsedBody["error"];
      const data = isRecord(rpcErr["data"]) ? rpcErr["data"] : undefined;
      const { code: rawCode, group } = rpcErrorIdentity(rpcErr["code"], data, httpStatus);
      const message =
        typeof rpcErr["message"] === "string" ? rpcErr["message"] : `HTTP ${httpStatus} RPC error`;
      const explicitFix =
        typeof data?.["fix"] === "string" && data["fix"].trim().length > 0
          ? data["fix"]
          : fixForError(rawCode, group, message);
      const details = isRecord(data?.["details"]) ? data["details"] : data;
      return createNodeError(
        {
          code: rawCode,
          group,
          fix: explicitFix,
          message,
          httpStatus,
          details,
        },
        node,
      );
    }

    const code = httpStatus === 401 || httpStatus === 403 ? "unauthorized" : "unavailable";
    const group: N8nErrorGroup =
      httpStatus === 401 || httpStatus === 403 ? "refused" : "unavailable";
    const message = `${productName} Daemon HTTP listener returned status ${httpStatus}`;
    return createNodeError(
      {
        code,
        group,
        fix: fixForError(code, group, message),
        message,
        httpStatus,
      },
      node,
    );
  }

  async function callRpc(options: N8nRpcCallOptions<TNode>): Promise<N8nDataObject> {
    const rpcUrl = options.credentials.baseUrl.endsWith(RPC_PATH)
      ? options.credentials.baseUrl
      : `${options.credentials.baseUrl}${RPC_PATH}`;

    let rawResponse: unknown;
    try {
      rawResponse = await options.helpers.httpRequest({
        method: "POST",
        url: rpcUrl,
        headers: {
          Authorization: `Bearer ${options.credentials.token}`,
          "Content-Type": "application/json",
          "Goodfetch-Protocol": options.credentials.protocolVersion,
          "Goodfetch-Product": product,
          "Goodfetch-Form": form,
        },
        body: {
          jsonrpc: "2.0",
          id: 1,
          method: options.method,
          params: options.params,
        },
        json: true,
        returnFullResponse: true,
        ignoreHttpStatusErrors: true,
      });
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      throw createNodeError(
        {
          code: "daemon_unreachable",
          group: "unavailable",
          fix: fixForError("daemon_unreachable", "unavailable", message),
          message,
        },
        options.node,
      );
    }

    let statusCode = 200;
    let body: unknown = rawResponse;
    if (isRecord(rawResponse) && typeof rawResponse["statusCode"] === "number") {
      statusCode = rawResponse["statusCode"];
      body = rawResponse["body"];
    }
    if (typeof body === "string" && body.trim().length > 0) {
      try {
        body = JSON.parse(body);
      } catch {
        // Leave raw string so parseRpcErrorResponse reports status/error.
      }
    }

    if (statusCode < 200 || statusCode >= 300 || (isRecord(body) && body["error"] !== undefined)) {
      throw parseRpcErrorResponse(body, statusCode, options.node);
    }

    if (!isRecord(body) || !isRecord(body["result"])) {
      throw createNodeError(
        {
          code: "engine_output_invalid",
          group: "internal",
          fix: fixForError("engine_output_invalid", "internal"),
          message: `${productName} Daemon HTTP listener returned a non-object JSON-RPC result`,
          httpStatus: statusCode,
        },
        options.node,
      );
    }

    return body["result"];
  }

  return {
    readErrorMetadata,
    createNodeError,
    fixForError,
    mapCatalogErrorToN8n,
    parseCredentials,
    parseJsonObjectParam,
    parseJsonStringArrayParam,
    parseRpcErrorResponse,
    callRpc,
  };
}
