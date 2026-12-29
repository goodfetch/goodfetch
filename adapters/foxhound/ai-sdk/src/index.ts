// `@goodfetch/foxhound-ai-sdk` (ADRs 0011, 0070, 0095 and 0099; spec #611):
// projects Foxhound's MCP tool profiles (default `"crawl"`, including Collie's
// tools) onto Vercel AI SDK `tool()` objects. Loads no AI provider or
// Playwright on import (ADR 0071).
import { isGoodfetchError, type RawParams } from "@goodfetch/foxhound";
import { invokeAsModel, openModelCrawlRun } from "@goodfetch/collie-client/runtime";
import {
  foxhoundMcpTools,
  type FoxhoundMcpProfile,
  type McpOperationClass,
  type McpToolSpec,
} from "@goodfetch/foxhound/mcp-tools";
import {
  errorToJsonObject,
  executeToolCall,
  toJsonValue,
  toolMetadataOf,
  type ToolError as FoxhoundToolError,
  type ToolOutput as FoxhoundToolOutput,
} from "../../../shared/index.ts";
import { callFoxhoundOperation, type FoxhoundToolConnection } from "../../shared/index.ts";
import { jsonSchema, tool, type Tool } from "ai";

export type {
  FoxhoundMcpProfile,
  FoxhoundToolConnection,
  FoxhoundToolError,
  FoxhoundToolOutput,
  McpOperationClass,
};

/** Options for `foxhoundTools`. */
export interface FoxhoundToolsOptions {
  /** Which Foxhound MCP tool profile to project; defaults to `"crawl"`. */
  readonly profile?: FoxhoundMcpProfile | undefined;
}

/** Map of MCP tool names to executable Vercel AI SDK tools. */
export type FoxhoundToolSet = Record<string, Tool<RawParams, FoxhoundToolOutput>>;

function createFoxhoundTool(
  connection: FoxhoundToolConnection,
  spec: McpToolSpec,
): Tool<RawParams, FoxhoundToolOutput> {
  return tool({
    description: spec.description,
    inputSchema: jsonSchema<RawParams>(spec.inputSchema),
    metadata: toolMetadataOf(spec),
    execute: (input, options): Promise<FoxhoundToolOutput> =>
      executeToolCall(
        (operation, params, callOptions) =>
          callFoxhoundOperation(connection, operation, params, callOptions, {
            invokeAsModel,
            openModelCrawlRun,
          }),
        spec.operation,
        input,
        isGoodfetchError,
        { signal: options.abortSignal },
      ),
    toModelOutput: ({ output }) => {
      if (!output.ok) {
        return { type: "error-json", value: errorToJsonObject(output.error) };
      }
      return { type: "json", value: toJsonValue(output.result) };
    },
  });
}

/**
 * Returns Foxhound's operations for `profile` (default `"crawl"`) as Vercel AI
 * SDK tool objects backed by `connection`, including Collie's tools and
 * excluding every operation kept off MCP profiles.
 */
export function foxhoundTools(
  connection: FoxhoundToolConnection,
  options: FoxhoundToolsOptions = {},
): FoxhoundToolSet {
  const profile: FoxhoundMcpProfile = options.profile ?? "crawl";
  const tools: FoxhoundToolSet = {};
  for (const spec of foxhoundMcpTools(profile)) {
    tools[spec.name] = createFoxhoundTool(connection, spec);
  }
  return tools;
}
