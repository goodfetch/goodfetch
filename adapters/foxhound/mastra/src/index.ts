// `@goodfetch/foxhound-mastra` (ADRs 0011, 0070, 0095 and 0099; spec #611):
// projects Foxhound's MCP tool profiles (default `"crawl"`, including Collie's
// tools) onto Mastra `createTool()` definitions. Loads no AI provider or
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
  executeToolCall,
  mcpAnnotationsOf,
  standardJsonSchema,
  toRawParams,
  type ToolError as FoxhoundToolError,
  type ToolOutput as FoxhoundToolOutput,
} from "../../../shared/index.ts";
import { callFoxhoundOperation, type FoxhoundToolConnection } from "../../shared/index.ts";
import { createTool, type Tool } from "@mastra/core/tools";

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

/** Map of MCP tool names to executable Mastra tools. */
export type FoxhoundToolSet = Record<string, Tool<RawParams>>;

function createFoxhoundTool(
  connection: FoxhoundToolConnection,
  spec: McpToolSpec,
): Tool<RawParams> {
  return createTool({
    id: spec.name,
    description: spec.description,
    inputSchema: standardJsonSchema(spec.inputSchema),
    mcp: {
      annotations: mcpAnnotationsOf(spec),
    },
    execute: (input, context): Promise<FoxhoundToolOutput> =>
      executeToolCall(
        (operation, params, callOptions) =>
          callFoxhoundOperation(connection, operation, params, callOptions, {
            invokeAsModel,
            openModelCrawlRun,
          }),
        spec.operation,
        toRawParams(input),
        isGoodfetchError,
        { signal: context.abortSignal },
      ),
  });
}

/**
 * Returns a Mastra tool map for Foxhound's chosen MCP profile (`"crawl"` by
 * default), including Collie's tools and excluding every kept-off operation.
 */
export function foxhoundTools(
  connection: FoxhoundToolConnection,
  options?: FoxhoundToolsOptions,
): FoxhoundToolSet {
  const profile: FoxhoundMcpProfile = options?.profile ?? "crawl";
  const tools: FoxhoundToolSet = {};
  for (const spec of foxhoundMcpTools(profile)) {
    tools[spec.name] = createFoxhoundTool(connection, spec);
  }
  return tools;
}
