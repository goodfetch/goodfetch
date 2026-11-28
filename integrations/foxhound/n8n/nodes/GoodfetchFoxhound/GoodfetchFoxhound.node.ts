// Goodfetch Foxhound n8n action node (`@goodfetch/n8n-nodes-foxhound`; ADRs 0027,
// 0070, 0090, 0095; spec #611, issue 1524).
//
// Exposes Collie's four Integration actions, `startCatalogRun` widened to a
// code-free crawl, and Foxhound's three:
// - `startRecipe` (`recipe.start`, detached)
// - `startCatalogRun` (`catalog_run.start`, detached; `kind: crawl` included)
// - `getRunReport` (`run.report`)
// - `getRunProgress` (`run.progress`)
// - `startCrawl` (`recipe.start` of a Recipe whose manifest names Foxhound)
// - `getRecords` (`dataset.page` over an inclusive range, at most 1,000)
// - `exportDataset` (`run.export`)
import {
  NodeConnectionTypes,
  NodeOperationError,
  type IDataObject,
  type IExecuteFunctions,
  type INodeExecutionData,
  type INodeType,
  type INodeTypeDescription,
} from "n8n-workflow";
import {
  callFoxhoundRpc,
  createFoxhoundNodeError,
  isRecord,
  parseCredentials,
  parseJsonObjectParam,
  parseJsonStringArrayParam,
  readFoxhoundErrorMetadata,
  rangePageParams,
  readStringParam,
  recordsAnswer,
} from "./rpc.ts";

export class GoodfetchFoxhound implements INodeType {
  readonly description: INodeTypeDescription = {
    displayName: "Goodfetch Foxhound",
    name: "goodfetchFoxhound",
    icon: {
      light: "file:goodfetchFoxhound.svg",
      dark: "file:goodfetchFoxhound.dark.svg",
    },
    group: ["transform"],
    version: 1,
    subtitle: '={{$parameter["operation"] + ": " + $parameter["resource"]}}',
    description: "Start Foxhound crawls and runs, read their Records, and export Datasets",
    defaults: {
      name: "Goodfetch Foxhound",
    },
    inputs: [NodeConnectionTypes.Main],
    outputs: [NodeConnectionTypes.Main],
    usableAsTool: true,
    credentials: [
      {
        name: "goodfetchFoxhoundApi",
        required: true,
      },
    ],
    properties: [
      {
        displayName: "Resource",
        name: "resource",
        type: "options",
        noDataExpression: true,
        default: "run",
        options: [
          {
            name: "Dataset",
            value: "dataset",
          },
          {
            name: "Run",
            value: "run",
          },
        ],
      },
      {
        displayName: "Operation",
        name: "operation",
        type: "options",
        noDataExpression: true,
        displayOptions: {
          show: {
            resource: ["run"],
          },
        },
        default: "startRecipe",
        options: [
          {
            name: "Get Run Progress",
            value: "getRunProgress",
            description: "Read the current progress for a Foxhound Run",
            action: "Get a run progress",
          },
          {
            name: "Get Run Report",
            value: "getRunReport",
            description: "Read the Run report for a Foxhound Run",
            action: "Get a run report",
          },
          {
            name: "Start Catalog Run",
            value: "startCatalogRun",
            description: "Start a detached code-free run, a crawl included, on the Foxhound Daemon",
            action: "Start a catalog run",
          },
          {
            name: "Start Crawl",
            value: "startCrawl",
            description: "Start a detached crawl from a Recipe whose manifest names Foxhound",
            action: "Start a crawl",
          },
          {
            name: "Start Recipe Run",
            value: "startRecipe",
            description: "Start a detached Recipe run on the Foxhound Daemon",
            action: "Start a detached recipe run",
          },
        ],
      },
      {
        displayName: "Operation",
        name: "operation",
        type: "options",
        noDataExpression: true,
        displayOptions: {
          show: {
            resource: ["dataset"],
          },
        },
        default: "getRecords",
        options: [
          {
            name: "Export Dataset",
            value: "exportDataset",
            description: "Export one Dataset of a crawl's Run whole, in a format",
            action: "Export a dataset",
          },
          {
            name: "Get Records",
            value: "getRecords",
            description: "Read a range of committed Records of one Dataset of a crawl's Run",
            action: "Get records",
          },
        ],
      },
      {
        displayName: "Recipe",
        name: "recipe",
        type: "string",
        default: "",
        required: true,
        displayOptions: {
          show: {
            resource: ["run"],
            operation: ["startRecipe", "startCrawl"],
          },
        },
        description: "Recipe identifier or path to execute on the Foxhound Daemon",
      },
      {
        displayName: "Catalog Target",
        name: "catalogTarget",
        type: "json",
        default: "{}",
        required: true,
        displayOptions: {
          show: {
            resource: ["run"],
            operation: ["startCatalogRun"],
          },
        },
        description:
          'JSON object describing the code-free run target; a crawl takes "kind": "crawl"',
      },
      {
        displayName: "Run ID",
        name: "runId",
        type: "string",
        default: "",
        required: true,
        displayOptions: {
          show: {
            resource: ["run", "dataset"],
            operation: ["getRunReport", "getRunProgress", "getRecords", "exportDataset"],
          },
        },
        description: "Identifier of the Foxhound Run to inspect",
      },
      {
        displayName: "Dataset",
        name: "dataset",
        type: "string",
        default: "",
        required: true,
        displayOptions: {
          show: {
            resource: ["dataset"],
            operation: ["getRecords", "exportDataset"],
          },
        },
        description: "Name of the crawl's Dataset",
      },
      {
        displayName: "From",
        name: "from",
        type: "number",
        default: 1,
        required: true,
        typeOptions: { minValue: 1 },
        displayOptions: {
          show: {
            resource: ["dataset"],
            operation: ["getRecords"],
          },
        },
        description: "Number of the first Record of the range, from 1",
      },
      {
        displayName: "To",
        name: "to",
        type: "number",
        default: 1000,
        required: true,
        typeOptions: { minValue: 1 },
        displayOptions: {
          show: {
            resource: ["dataset"],
            operation: ["getRecords"],
          },
        },
        description:
          "Number of the last Record of the range, inclusive; one answer carries at most 1,000 Records and names the next number",
      },
      {
        displayName: "Format",
        name: "format",
        type: "options",
        default: "jsonl",
        displayOptions: {
          show: {
            resource: ["dataset"],
            operation: ["exportDataset"],
          },
        },
        options: [
          { name: "Arrow IPC", value: "arrow_ipc" },
          { name: "Atom", value: "atom" },
          { name: "Avro", value: "avro" },
          { name: "CSV", value: "csv" },
          { name: "HTML Table", value: "html_table" },
          { name: "JSON", value: "json" },
          { name: "JSON Lines", value: "jsonl" },
          { name: "Markdown", value: "markdown" },
          { name: "Parquet", value: "parquet" },
          { name: "RSS", value: "rss" },
          { name: "XLSX", value: "xlsx" },
          { name: "XML", value: "xml" },
        ],
        description: "Format of the Export",
      },
      {
        displayName: "Compression",
        name: "compression",
        type: "options",
        default: "none",
        displayOptions: {
          show: {
            resource: ["dataset"],
            operation: ["exportDataset"],
          },
        },
        options: [
          { name: "Gzip", value: "gzip" },
          { name: "None", value: "none" },
          { name: "Zstd", value: "zstd" },
        ],
        description: "Optional whole-file compression applied to the Export",
      },
      {
        displayName: "Additional Fields",
        name: "additionalFields",
        type: "collection",
        placeholder: "Add Field",
        default: {},
        displayOptions: {
          show: {
            resource: ["run"],
            operation: ["startRecipe", "startCatalogRun", "startCrawl"],
          },
        },
        options: [
          {
            displayName: "Run ID",
            name: "runId",
            type: "string",
            default: "",
            description: "Optional explicit Run ID for idempotent detached starts",
          },
          {
            displayName: "Settings",
            name: "settings",
            type: "json",
            default: "",
            description: "Optional JSON object of non-locked run settings",
          },
          {
            displayName: "Tags",
            name: "tags",
            type: "json",
            default: "",
            description: "Optional JSON array of string tags attached to the Run",
          },
        ],
      },
    ],
  };

  async execute(this: IExecuteFunctions): Promise<INodeExecutionData[][]> {
    const items = this.getInputData();
    const node = this.getNode();
    const rawCredentials = await this.getCredentials("goodfetchFoxhoundApi");
    const credentials = parseCredentials(rawCredentials, node);
    const returnItems: INodeExecutionData[] = [];

    for (let itemIndex = 0; itemIndex < items.length; itemIndex += 1) {
      try {
        const operation = readStringParam(this.getNodeParameter("operation", itemIndex));
        let result: IDataObject;

        if (operation === "startRecipe" || operation === "startCrawl") {
          const recipe = readStringParam(this.getNodeParameter("recipe", itemIndex)).trim();
          const additionalRaw = this.getNodeParameter("additionalFields", itemIndex, {});
          const additional = isRecord(additionalRaw) ? additionalRaw : {};
          const customRunId =
            typeof additional["runId"] === "string" && additional["runId"].trim().length > 0
              ? additional["runId"].trim()
              : undefined;
          const tags = parseJsonStringArrayParam(
            additional["tags"] ?? this.getNodeParameter("tags", itemIndex, ""),
            "tags",
            node,
          );
          const settings = parseJsonObjectParam(
            additional["settings"] ?? this.getNodeParameter("settings", itemIndex, ""),
            "settings",
            node,
          );
          const payload: IDataObject = { recipe, detached: true };
          if (customRunId !== undefined) {
            payload["run_id"] = customRunId;
          }
          if (tags !== undefined) {
            payload["tags"] = tags;
          }
          if (settings !== undefined) {
            payload["settings"] = settings;
          }
          result = await callFoxhoundRpc({
            helpers: this.helpers,
            credentials,
            method: "recipe.start",
            params: payload,
            node,
          });
        } else if (operation === "startCatalogRun") {
          const target = parseJsonObjectParam(
            this.getNodeParameter("catalogTarget", itemIndex, "{}"),
            "catalogTarget",
            node,
          );
          const additionalRaw = this.getNodeParameter("additionalFields", itemIndex, {});
          const additional = isRecord(additionalRaw) ? additionalRaw : {};
          const customRunId =
            typeof additional["runId"] === "string" && additional["runId"].trim().length > 0
              ? additional["runId"].trim()
              : undefined;
          const tags = parseJsonStringArrayParam(
            additional["tags"] ?? this.getNodeParameter("tags", itemIndex, ""),
            "tags",
            node,
          );
          const settings = parseJsonObjectParam(
            additional["settings"] ?? this.getNodeParameter("settings", itemIndex, ""),
            "settings",
            node,
          );
          const payload: IDataObject = { target: target ?? {}, detached: true };
          if (customRunId !== undefined) {
            payload["run_id"] = customRunId;
          }
          if (tags !== undefined) {
            payload["tags"] = tags;
          }
          if (settings !== undefined) {
            payload["settings"] = settings;
          }
          result = await callFoxhoundRpc({
            helpers: this.helpers,
            credentials,
            method: "catalog_run.start",
            params: payload,
            node,
          });
        } else if (operation === "getRunReport") {
          const runId = readStringParam(this.getNodeParameter("runId", itemIndex)).trim();
          result = await callFoxhoundRpc({
            helpers: this.helpers,
            credentials,
            method: "run.report",
            params: { run_id: runId },
            node,
          });
        } else if (operation === "getRecords") {
          const runId = readStringParam(this.getNodeParameter("runId", itemIndex)).trim();
          const dataset = readStringParam(this.getNodeParameter("dataset", itemIndex)).trim();
          const range = {
            from: Number(this.getNodeParameter("from", itemIndex, 1)),
            to: Number(this.getNodeParameter("to", itemIndex, 1)),
          };
          const page = await callFoxhoundRpc({
            helpers: this.helpers,
            credentials,
            method: "dataset.page",
            params: rangePageParams(runId, dataset, range, node),
            node,
          });
          result = recordsAnswer(dataset, range, page);
        } else if (operation === "exportDataset") {
          const runId = readStringParam(this.getNodeParameter("runId", itemIndex)).trim();
          const dataset = readStringParam(this.getNodeParameter("dataset", itemIndex)).trim();
          const format = readStringParam(
            this.getNodeParameter("format", itemIndex, "jsonl"),
            "jsonl",
          );
          const compression = readStringParam(
            this.getNodeParameter("compression", itemIndex, ""),
            "",
          ).trim();
          const payload: IDataObject = { run_id: runId, dataset, format };
          if (compression.length > 0 && compression !== "none") {
            payload["compression"] = compression;
          }
          result = await callFoxhoundRpc({
            helpers: this.helpers,
            credentials,
            method: "run.export",
            params: payload,
            node,
          });
        } else if (operation === "getRunProgress") {
          const runId = readStringParam(this.getNodeParameter("runId", itemIndex)).trim();
          result = await callFoxhoundRpc({
            helpers: this.helpers,
            credentials,
            method: "run.progress",
            params: { run_id: runId },
            node,
          });
        } else {
          throw createFoxhoundNodeError(
            {
              code: "unsupported_operation",
              group: "program",
              fix: "Select one of startRecipe, startCatalogRun, getRunReport, getRunProgress, startCrawl, getRecords, or exportDataset.",
              message: `Unsupported Goodfetch Foxhound operation: ${operation}`,
            },
            node,
          );
        }

        returnItems.push({
          json: result,
          pairedItem: { item: itemIndex },
        });
      } catch (error) {
        const meta = readFoxhoundErrorMetadata(error);
        if (this.continueOnFail()) {
          if (error instanceof NodeOperationError && meta !== undefined) {
            returnItems.push({
              json: {
                error: error.message,
                code: meta.code,
                group: meta.group,
                fix: meta.fix,
              },
              pairedItem: { item: itemIndex },
            });
            continue;
          }
          const message = error instanceof Error ? error.message : String(error);
          returnItems.push({
            json: { error: message },
            pairedItem: { item: itemIndex },
          });
          continue;
        }
        if (error instanceof NodeOperationError && meta !== undefined) {
          throw createFoxhoundNodeError(
            {
              code: meta.code,
              group: meta.group,
              fix: meta.fix,
              message: error.message,
              ...(meta.httpCode === undefined ? {} : { httpStatus: Number(meta.httpCode) }),
              details: meta.details,
            },
            node,
          );
        }
        throw new NodeOperationError(
          node,
          error instanceof Error ? error : new Error(String(error)),
        );
      }
    }

    return [returnItems];
  }
}
