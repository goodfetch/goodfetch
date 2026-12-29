// `@goodfetch/collie-langchain` (ADRs 0011, 0070, 0095 and 0099; spec #608):
// projects Collie's MCP tool profiles onto LangChain.js `DynamicStructuredTool`
// instances usable with both LangChain and LangGraph. Loads no AI provider or
// Playwright on import (ADR 0071).
import { isGoodfetchError, type Connection } from "@goodfetch/collie";
import { invokeAsModel } from "@goodfetch/collie-client/runtime";
import {
  executeToolCall,
  invokeModelToolConnection,
  toRawParams,
  toolMetadataOf,
  type ToolError as CollieToolError,
  type ToolOutput as CollieToolOutput,
} from "../../../shared/index.ts";
import {
  collieMcpTools,
  type McpProfile,
  type McpToolSpec,
} from "@goodfetch/collie-client/mcp-tools";
import { tool, type DynamicStructuredTool } from "@langchain/core/tools";

export type { McpOperationClass, McpProfile } from "@goodfetch/collie-client/mcp-tools";
export type { CollieToolError, CollieToolOutput };

/** Options for `collieTools`. */
export interface CollieToolsOptions {
  /** Which Collie MCP tool profile to project; defaults to `"browser"`. */
  readonly profile?: McpProfile | undefined;
}

function createCollieTool(
  connection: Pick<Connection, "call">,
  spec: McpToolSpec,
): DynamicStructuredTool {
  return tool(
    async (input: unknown, config): Promise<string> => {
      const payload = await executeToolCall(
        (operation, params, callOptions) =>
          invokeModelToolConnection(connection, invokeAsModel, operation, params, callOptions),
        spec.operation,
        toRawParams(input),
        isGoodfetchError,
        { signal: config.signal },
      );
      return JSON.stringify(payload);
    },
    {
      name: spec.name,
      description: spec.description,
      schema: spec.inputSchema,
      metadata: toolMetadataOf(spec),
    },
  );
}

/**
 * Returns LangChain.js tools for Collie's chosen MCP profile (`"browser"` by
 * default), usable directly with both LangChain and LangGraph.
 *
 * Every tool delegates to `connection.call(operation, params, { form: "tool" })`,
 * preserving Collie's one-catalog contract, Error codes, `fix` hints in tool
 * form, and non-retrying semantics (ADRs 0011, 0070, 0095 and 0099).
 */
export function collieTools(
  connection: Pick<Connection, "call">,
  options?: CollieToolsOptions,
): DynamicStructuredTool[] {
  const profile: McpProfile = options?.profile ?? "browser";
  return collieMcpTools(profile).map((spec) => createCollieTool(connection, spec));
}
