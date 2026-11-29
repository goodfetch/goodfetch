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
import type { ExportCompression, ExportFormat } from "@goodfetch/foxhound-integrations-core";
import {
  createFoxhoundClient,
  goodfetchFoxhoundAuth,
  toActivepiecesError,
} from "../common/client.ts";

export interface ExportDatasetProps extends Record<string, unknown> {
  readonly runId: string;
  readonly dataset: string;
  readonly format: ExportFormat;
  readonly compression?: ExportCompression | undefined;
}

const FORMATS: readonly { readonly label: string; readonly value: ExportFormat }[] = [
  { label: "JSON Lines", value: "jsonl" },
  { label: "JSON", value: "json" },
  { label: "CSV", value: "csv" },
  { label: "XLSX", value: "xlsx" },
  { label: "HTML Table", value: "html_table" },
  { label: "Markdown", value: "markdown" },
  { label: "XML", value: "xml" },
  { label: "Parquet", value: "parquet" },
  { label: "Avro", value: "avro" },
  { label: "Arrow IPC", value: "arrow_ipc" },
  { label: "RSS", value: "rss" },
  { label: "Atom", value: "atom" },
];

const COMPRESSIONS: readonly { readonly label: string; readonly value: ExportCompression }[] = [
  { label: "None", value: "none" },
  { label: "Gzip", value: "gzip" },
  { label: "Zstd", value: "zstd" },
];

export const exportDatasetAction: Action<
  typeof goodfetchFoxhoundAuth,
  {
    runId: ShortTextProperty<true>;
    dataset: ShortTextProperty<true>;
    format: StaticDropdownProperty<ExportFormat, true>;
    compression: StaticDropdownProperty<ExportCompression, false>;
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
    compression: Property.StaticDropdown({
      displayName: "Compression",
      description: "Optional whole-file compression applied to the Export.",
      required: false,
      options: { options: [...COMPRESSIONS] },
    }),
  },
  async run(context) {
    try {
      const client = createFoxhoundClient(context.auth);
      return await client.exportDataset({
        runId: context.propsValue.runId.trim(),
        dataset: context.propsValue.dataset.trim(),
        format: context.propsValue.format,
        compression: context.propsValue.compression,
      });
    } catch (error) {
      throw toActivepiecesError(error);
    }
  },
});
