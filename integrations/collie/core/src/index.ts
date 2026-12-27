import {
  verifyWebhook,
  type NotificationPayload,
  type VerifyWebhookOptions,
  type WebhookHeaders,
} from "@goodfetch/collie-client";
import { PROTOCOL_VERSION } from "@goodfetch/collie-client/generated";
import { CatalogClient, type IntegrationClientOptions } from "../../../shared/client.ts";
import { integrationFor, ToolError, type Integration } from "../../../shared/errors.ts";
import { NotificationSubscription } from "../../../shared/notification.ts";
import * as errors from "./generated/error-groups.ts";

export { KEPT_OFF_OPERATIONS as KEPT_OFF_INTEGRATION_OPERATIONS } from "@goodfetch/collie-client/mcp-tools";
export { PROTOCOL_VERSION as INTEGRATION_PROTOCOL_VERSION };
export {
  INTEGRATION_FORM,
  RPC_PATH,
  type IntegrationClientOptions,
  type SubscribeNotificationResult,
  type UnsubscribeNotificationResult,
} from "../../../shared/client.ts";
export type { IntegrationErrorEntry } from "../../../shared/errors.ts";

export const INTEGRATION_PRODUCT = "collie" as const;

export interface IntegrationActionSpec {
  readonly id: "start-recipe" | "start-catalog-run" | "get-run-report" | "get-run-progress";
  readonly operation: "recipe.start" | "catalog_run.start" | "run.report" | "run.progress";
  readonly detached: boolean;
  readonly description: string;
}

export interface IntegrationTriggerSpec {
  readonly id: "notification";
  readonly subscribeOperation: "notification.subscribe";
  readonly unsubscribeOperation: "notification.unsubscribe";
  readonly description: string;
}

export const INTEGRATION_ACTIONS: readonly IntegrationActionSpec[] = [
  {
    id: "start-recipe",
    operation: "recipe.start",
    detached: true,
    description: "Start a detached Recipe run on the Collie Daemon.",
  },
  {
    id: "start-catalog-run",
    operation: "catalog_run.start",
    detached: true,
    description: "Start a detached code-free catalog run on the Collie Daemon.",
  },
  {
    id: "get-run-report",
    operation: "run.report",
    detached: false,
    description: "Read the Run report for a Collie Run.",
  },
  {
    id: "get-run-progress",
    operation: "run.progress",
    detached: false,
    description: "Read the current progress for a Collie Run.",
  },
] as const;

export const INTEGRATION_TRIGGERS: readonly IntegrationTriggerSpec[] = [
  {
    id: "notification",
    subscribeOperation: "notification.subscribe",
    unsubscribeOperation: "notification.unsubscribe",
    description: "Fire when a Collie Run emits a selected Notification event.",
  },
] as const;

export class IntegrationToolError extends ToolError {}

const integration = integrationFor(
  INTEGRATION_PRODUCT,
  PROTOCOL_VERSION,
  IntegrationToolError,
  errors,
);
export const fixForErrorCode: Integration["fixForErrorCode"] = integration.fixForErrorCode;
export const mapCatalogError: Integration["mapCatalogError"] = integration.mapCatalogError;
export const parseRpcError: Integration["parseRpcError"] = integration.parseRpcError;

export class IntegrationHttpClient extends CatalogClient {
  constructor(options: IntegrationClientOptions) {
    super(options, integration);
  }
}

export async function verifyNotificationDelivery(
  body: string | Uint8Array,
  headers: WebhookHeaders,
  secret: string | readonly string[],
  options?: VerifyWebhookOptions,
): Promise<NotificationPayload> {
  return verifyWebhook(body, headers, secret, options);
}

export const notificationSubscription: NotificationSubscription = new NotificationSubscription(
  INTEGRATION_PRODUCT,
  verifyNotificationDelivery,
);
