// Public entry point for Activepieces piece `goodfetch-foxhound` (ADRs 0027,
// 0070, 0090, 0095; spec #611, issue 1524). Built with the official
// `@activepieces/pieces-framework` `createPiece` factory.
import { createPiece, Piece } from "@activepieces/pieces-framework";
import { exportDatasetAction } from "./actions/export-dataset.ts";
import { getRecordsAction } from "./actions/get-records.ts";
import { getRunProgressAction } from "./actions/get-run-progress.ts";
import { getRunReportAction } from "./actions/get-run-report.ts";
import { startCatalogRunAction } from "./actions/start-catalog-run.ts";
import { startCrawlAction } from "./actions/start-crawl.ts";
import { startRecipeAction } from "./actions/start-recipe.ts";
import { goodfetchFoxhoundAuth } from "./common/client.ts";
import { newRecordsTrigger } from "./triggers/new-records.ts";
import { notificationTrigger } from "./triggers/notification.ts";

export const PIECE_NAME = "goodfetch-foxhound" as const;

export const goodfetchFoxhoundPiece: Piece<typeof goodfetchFoxhoundAuth> = createPiece({
  displayName: "Goodfetch Foxhound",
  description:
    "Start Foxhound crawls and runs, read reports, progress and Records, export Datasets, and receive Notifications.",
  logoUrl: "https://docs.goodfetch.dev/img/foxhound-logo.svg",
  authors: ["Goodfetch"],
  auth: goodfetchFoxhoundAuth,
  actions: [
    startRecipeAction,
    startCatalogRunAction,
    getRunReportAction,
    getRunProgressAction,
    startCrawlAction,
    getRecordsAction,
    exportDatasetAction,
  ],
  triggers: [notificationTrigger, newRecordsTrigger],
});

export {
  exportDatasetAction,
  getRecordsAction,
  getRunProgressAction,
  getRunReportAction,
  startCatalogRunAction,
  startCrawlAction,
  startRecipeAction,
  newRecordsTrigger,
  notificationTrigger,
  goodfetchFoxhoundAuth,
};
export {
  ActivepiecesFoxhoundError,
  createFoxhoundClient,
  extractFoxhoundAuth,
  mapCatalogErrorToActivepieces,
  toActivepiecesError,
  type ActivepiecesFoxhoundAuth,
} from "./common/client.ts";
export type { ExportDatasetProps } from "./actions/export-dataset.ts";
export type { GetRecordsProps } from "./actions/get-records.ts";
export type { GetRunProgressProps } from "./actions/get-run-progress.ts";
export type { GetRunReportProps } from "./actions/get-run-report.ts";
export type { StartCatalogRunProps } from "./actions/start-catalog-run.ts";
export type { StartCrawlProps } from "./actions/start-crawl.ts";
export type { StartRecipeProps } from "./actions/start-recipe.ts";
export type { NewRecordsTriggerProps } from "./triggers/new-records.ts";
export type { NotificationTriggerProps } from "./triggers/notification.ts";
