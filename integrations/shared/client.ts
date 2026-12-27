import { isRecord, type Integration } from "./errors.ts";

export const INTEGRATION_FORM = "catalog" as const;
export const RPC_PATH = "/v1/rpc" as const;

export interface IntegrationClientOptions {
  readonly baseUrl: string;
  readonly token: string;
  readonly protocolVersion?: string | undefined;
  readonly fetchImpl?: typeof fetch | undefined;
}

export interface SubscribeNotificationResult {
  readonly channel: string;
  readonly created: boolean;
  readonly secret?: string | undefined;
}

export interface UnsubscribeNotificationResult {
  readonly channel: string;
  readonly removed: boolean;
}

interface RunOptions {
  readonly runId?: string | undefined;
  readonly tags?: readonly string[] | undefined;
  readonly settings?: Readonly<Record<string, unknown>> | undefined;
  readonly timeout?: number | null | undefined;
}

function detached(params: RunOptions): Record<string, unknown> {
  const payload: Record<string, unknown> = { detached: true };
  if (params.runId !== undefined) {
    payload["run_id"] = params.runId;
  }
  if (params.tags !== undefined) {
    payload["tags"] = params.tags;
  }
  if (params.settings !== undefined) {
    payload["settings"] = params.settings;
  }
  if (params.timeout !== undefined) {
    payload["timeout"] = params.timeout;
  }

  return payload;
}

export class CatalogClient {
  private readonly integration: Integration;
  private readonly rpcUrl: string;
  private readonly token: string;
  private readonly protocolVersion: string;
  private readonly fetchImpl: typeof fetch;
  private nextId = 1;

  constructor(options: IntegrationClientOptions, integration: Integration) {
    this.integration = integration;
    const trimmed = options.baseUrl.replace(/\/+$/, "");
    this.rpcUrl = trimmed.endsWith(RPC_PATH) ? trimmed : `${trimmed}${RPC_PATH}`;
    this.token = options.token;
    this.protocolVersion = options.protocolVersion ?? integration.protocolVersion;
    this.fetchImpl = options.fetchImpl ?? globalThis.fetch;
  }

  async call(
    method: string,
    params: Record<string, unknown> = {},
  ): Promise<Record<string, unknown>> {
    const id = this.nextId;
    this.nextId += 1;

    const { IntegrationToolError, fixForErrorCode, parseRpcError } = this.integration;
    let response: Response;
    try {
      response = await this.fetchImpl(this.rpcUrl, {
        method: "POST",
        headers: {
          Authorization: `Bearer ${this.token}`,
          "Content-Type": "application/json",
          "Goodfetch-Protocol": this.protocolVersion,
          "Goodfetch-Product": this.integration.product,
          "Goodfetch-Form": INTEGRATION_FORM,
        },
        body: JSON.stringify({
          jsonrpc: "2.0",
          id,
          method,
          params,
        }),
      });
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      throw new IntegrationToolError({
        code: "daemon_unreachable",
        group: "unavailable",
        fix: fixForErrorCode("daemon_unreachable", "unavailable", message),
        message,
      });
    }

    const text = await response.text();
    let body: unknown;
    try {
      body = JSON.parse(text);
    } catch {
      body = null;
    }

    if (!response.ok || (isRecord(body) && body["error"] !== undefined)) {
      throw parseRpcError(body, response.status);
    }

    if (!isRecord(body) || !isRecord(body["result"])) {
      throw new IntegrationToolError({
        code: "engine_output_invalid",
        group: "internal",
        fix: fixForErrorCode("engine_output_invalid", "internal"),
        message: "Daemon HTTP listener returned a non-object JSON-RPC result",
        httpStatus: response.status,
      });
    }

    return body["result"];
  }

  async startRecipe(
    params: RunOptions & { readonly recipe: string },
  ): Promise<Record<string, unknown>> {
    return this.call("recipe.start", { recipe: params.recipe, ...detached(params) });
  }

  async startCatalogRun(
    params: RunOptions & { readonly target: Readonly<Record<string, unknown>> },
  ): Promise<Record<string, unknown>> {
    return this.call("catalog_run.start", { target: params.target, ...detached(params) });
  }

  async getRunReport(runId: string): Promise<Record<string, unknown>> {
    return this.call("run.report", { run_id: runId });
  }

  async getRunProgress(runId: string): Promise<Record<string, unknown>> {
    return this.call("run.progress", { run_id: runId });
  }

  async subscribeNotification(params: {
    readonly channel: string;
    readonly url: string;
    readonly events?: readonly string[] | undefined;
  }): Promise<SubscribeNotificationResult> {
    const payload: Record<string, unknown> = {
      channel: params.channel,
      url: params.url,
    };
    if (params.events !== undefined) {
      payload["events"] = [...params.events];
    }
    const result = await this.call("notification.subscribe", payload);
    const channel = typeof result["channel"] === "string" ? result["channel"] : params.channel;
    const created = result["created"] === true;
    const secret = typeof result["secret"] === "string" ? result["secret"] : undefined;
    return secret === undefined ? { channel, created } : { channel, created, secret };
  }

  async unsubscribeNotification(channel: string): Promise<UnsubscribeNotificationResult> {
    const result = await this.call("notification.unsubscribe", { channel });
    return {
      channel: typeof result["channel"] === "string" ? result["channel"] : channel,
      removed: result["removed"] === true,
    };
  }
}
