// Activepieces action: `export-dataset` (`run.export`, the Export of one
// Dataset whole; spec #611, issue 1524). Built with
// `@activepieces/pieces-framework`'s `createAction`.
import {
  createAction,
  Property,
  type Action,
  type ShortTextProperty,
  type StaticDropdownProperty,
} from "@activepieces/pieces-framework";
import type { ExportFormat } from "@goodfetch/foxhound-integrations-core";
import {
  createFoxhoundClient,
  goodfetchFoxhoundAuth,
  toActivepiecesError,
} from "../common/client.ts";

export interface ExportDatasetProps extends Record<string, unknown> {
  readonly runId: string;
  readonly dataset: string;
  readonly format: ExportFormat;
}

const FORMATS: readonly { readonly label: string; readonly value: ExportFormat }[] = [
  { label: "JSON Lines", value: "jsonl" },
  { label: "JSON", value: "json" },
  { label: "CSV", value: "csv" },
  { label: "XLSX", value: "xlsx" },
  { label: "Parquet", value: "parquet" },
  { label: "Markdown", value: "markdown" },
];

export const exportDatasetAction: Action<
  typeof goodfetchFoxhoundAuth,
  {
    runId: ShortTextProperty<true>;
    dataset: ShortTextProperty<true>;
    format: StaticDropdownProperty<ExportFormat, true>;
  }
> = createAction({
  auth: goodfetchFoxhoundAuth,
  name: "export-dataset",
  displayName: "Export Dataset",
  description: "Export one Dataset of a crawl's Run whole, in a format.",
  props: {
    runId: Property.ShortText({
      displayName: "Run ID",
      description: "Identifier of the crawl's Run.",
      required: true,
    }),
    dataset: Property.ShortText({
      displayName: "Dataset",
      description: "Name of the crawl's Dataset.",
      required: true,
    }),
    format: Property.StaticDropdown({
      displayName: "Format",
      description: "Format of the Export.",
      required: true,
      defaultValue: "jsonl",
      options: { options: [...FORMATS] },
    }),
  },
  async run(context) {
    try {
      const client = createFoxhoundClient(context.auth);
      return await client.exportDataset({
        runId: context.propsValue.runId.trim(),
        dataset: context.propsValue.dataset.trim(),
        format: context.propsValue.format,
      });
    } catch (error) {
      throw toActivepiecesError(error);
    }
  },
});
