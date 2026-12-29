// `@goodfetch/collie-mastra` (ADRs 0011, 0070, 0095 and 0099; spec #608):
// projects Collie's MCP tool profiles onto Mastra `createTool()` definitions.
// Loads no AI provider or Playwright on import (ADR 0071).
import { isGoodfetchError, type Connection, type RawParams } from "@goodfetch/collie";
import { invokeAsModel } from "@goodfetch/collie-client/runtime";
import {
  executeToolCall,
  invokeModelToolConnection,
  mcpAnnotationsOf,
  standardJsonSchema,
  toRawParams,
  type ToolError as CollieToolError,
  type ToolOutput as CollieToolOutput,
} from "../../../shared/index.ts";
import {
  collieMcpTools,
  type McpProfile,
  type McpToolSpec,
} from "@goodfetch/collie-client/mcp-tools";
import { createTool, type Tool } from "@mastra/core/tools";

export type { McpOperationClass, McpProfile } from "@goodfetch/collie-client/mcp-tools";
export type { CollieToolError, CollieToolOutput };

/** Options for `collieTools`. */
export interface CollieToolsOptions {
  /** Which Collie MCP tool profile to project; defaults to `"browser"`. */
  readonly profile?: McpProfile | undefined;
}

/** Map of MCP tool names to executable Mastra tools. */
export type CollieToolSet = Record<string, Tool<RawParams>>;

function createCollieTool(
  connection: Pick<Connection, "call">,
  spec: McpToolSpec,
): Tool<RawParams> {
  return createTool({
    id: spec.name,
    description: spec.description,
    inputSchema: standardJsonSchema(spec.inputSchema),
    mcp: {
      annotations: mcpAnnotationsOf(spec),
    },
    execute: (input, context): Promise<CollieToolOutput> =>
      executeToolCall(
        (operation, params, callOptions) =>
          invokeModelToolConnection(connection, invokeAsModel, operation, params, callOptions),
        spec.operation,
        toRawParams(input),
        isGoodfetchError,
        { signal: context.abortSignal },
      ),
  });
}

/**
 * Returns a Mastra tool map for Collie's chosen MCP profile (`"browser"` by
 * default).
 *
 * Every tool delegates to `connection.call(operation, params, { form: "tool" })`,
 * preserving Collie's one-catalog contract, Error codes, `fix` hints in tool
 * form, and non-retrying semantics (ADRs 0011, 0070, 0095 and 0099).
 */
export function collieTools(
  connection: Pick<Connection, "call">,
  options?: CollieToolsOptions,
): CollieToolSet {
  const profile: McpProfile = options?.profile ?? "browser";
  const tools: CollieToolSet = {};
  for (const spec of collieMcpTools(profile)) {
    tools[spec.name] = createCollieTool(connection, spec);
  }
  return tools;
}
