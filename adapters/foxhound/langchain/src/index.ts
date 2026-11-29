// `@goodfetch/foxhound-langchain` (ADRs 0011, 0070, 0095 and 0099; spec #611):
// projects Foxhound's MCP tool profiles (default `"crawl"`, including Collie's
// tools) onto LangChain.js `DynamicStructuredTool` instances usable with both
// LangChain and LangGraph. Loads no AI provider or Playwright on import.
import { isGoodfetchError } from "@goodfetch/foxhound";
import {
  foxhoundMcpTools,
  type FoxhoundMcpProfile,
  type McpOperationClass,
  type McpToolSpec,
} from "@goodfetch/foxhound/mcp-tools";
import {
  toRawParams,
  toToolError,
  type CollieToolError as FoxhoundToolError,
  type CollieToolOutput as FoxhoundToolOutput,
} from "../../../collie/shared/index.ts";
import { callFoxhoundOperation, type FoxhoundToolConnection } from "../../shared/index.ts";
import { tool, type DynamicStructuredTool } from "@langchain/core/tools";

export type {
  FoxhoundMcpProfile,
  FoxhoundToolConnection,
  FoxhoundToolError,
  FoxhoundToolOutput,
  McpOperationClass,
};
export {
  FoxhoundDatasetLoader,
  type FoxhoundDatasetLoaderOptions,
  type FoxhoundLoaderClient,
} from "./loader.ts";

/** Options for `foxhoundTools`. */
export interface FoxhoundToolsOptions {
  /** Which Foxhound MCP tool profile to project; defaults to `"crawl"`. */
  readonly profile?: FoxhoundMcpProfile | undefined;
}

function createFoxhoundTool(
  connection: FoxhoundToolConnection,
  spec: McpToolSpec,
): DynamicStructuredTool {
  return tool(
    async (input: unknown, config): Promise<string> => {
      try {
        const result = await callFoxhoundOperation(connection, spec.operation, toRawParams(input), {
          signal: config.signal,
          form: "tool",
        });
        const payload: FoxhoundToolOutput = { ok: true, result };
        return JSON.stringify(payload);
      } catch (error) {
        if (isGoodfetchError(error)) {
          const payload: FoxhoundToolOutput = {
            ok: false,
            error: toToolError(error, spec.operation),
          };
          return JSON.stringify(payload);
        }
        throw error;
      }
    },
    {
      name: spec.name,
      description: spec.description,
      schema: spec.inputSchema,
      metadata: {
        readOnly: spec.readOnly,
        operationClass: spec.class,
        destructive: spec.destructive,
        idempotent: spec.idempotent,
        openWorld: spec.openWorld,
      },
    },
  );
}

/**
 * Returns LangChain.js tools for Foxhound's chosen MCP profile (`"crawl"` by
 * default), including Collie's tools and usable with both LangChain and
 * LangGraph.
 */
export function foxhoundTools(
  connection: FoxhoundToolConnection,
  options?: FoxhoundToolsOptions,
): DynamicStructuredTool[] {
  const profile: FoxhoundMcpProfile = options?.profile ?? "crawl";
  return foxhoundMcpTools(profile).map((spec) => createFoxhoundTool(connection, spec));
}
