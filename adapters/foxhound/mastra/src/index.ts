// `@goodfetch/foxhound-mastra` (ADRs 0011, 0070, 0095 and 0099; spec #611):
// projects Foxhound's MCP tool profiles (default `"crawl"`, including Collie's
// tools) onto Mastra `createTool()` definitions. Loads no AI provider or
// Playwright on import (ADR 0071).
import { isGoodfetchError, type RawParams } from "@goodfetch/foxhound";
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

function standardJsonSchema(schema: Readonly<Record<string, unknown>>) {
  const copy = (): Record<string, unknown> => ({ ...schema });
  return {
    "~standard": {
      version: 1 as const,
      vendor: "goodfetch",
      validate: (value: unknown) => ({ value: toRawParams(value) }),
      jsonSchema: {
        input: copy,
        output: copy,
      },
    },
  };
}

function createFoxhoundTool(
  connection: FoxhoundToolConnection,
  spec: McpToolSpec,
): Tool<RawParams> {
  return createTool({
    id: spec.name,
    description: spec.description,
    inputSchema: standardJsonSchema(spec.inputSchema),
    mcp: {
      annotations: {
        readOnlyHint: spec.readOnly,
        destructiveHint: spec.destructive,
        idempotentHint: spec.idempotent,
        openWorldHint: spec.openWorld,
      },
    },
    execute: async (input, context): Promise<FoxhoundToolOutput> => {
      try {
        const result = await callFoxhoundOperation(connection, spec.operation, toRawParams(input), {
          signal: context.abortSignal,
          form: "tool",
        });
        return { ok: true, result };
      } catch (error) {
        if (isGoodfetchError(error)) {
          return { ok: false, error: toToolError(error, spec.operation) };
        }
        throw error;
      }
    },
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
