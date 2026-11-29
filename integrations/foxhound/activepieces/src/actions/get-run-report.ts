// Activepieces action: `get-run-report` (`run.report`; spec #611, issue 1524).
// Built with `@activepieces/pieces-framework`'s `createAction`.
import {
  createAction,
  Property,
  type Action,
  type ShortTextProperty,
} from "@activepieces/pieces-framework";
import {
  createFoxhoundClient,
  goodfetchFoxhoundAuth,
  toActivepiecesError,
} from "../common/client.ts";

export interface GetRunReportProps extends Record<string, unknown> {
  readonly runId: string;
}

export const getRunReportAction: Action<
  typeof goodfetchFoxhoundAuth,
  { runId: ShortTextProperty<true> }
> = createAction({
  auth: goodfetchFoxhoundAuth,
  name: "get-run-report",
  displayName: "Get Run Report",
  description: "Read the Run report for a Foxhound Run.",
  props: {
    runId: Property.ShortText({
      displayName: "Run ID",
      description: "Identifier of the Foxhound Run to inspect.",
      required: true,
    }),
  },
  async run(context) {
    try {
      const client = createFoxhoundClient(context.auth);
      return await client.getRunReport(context.propsValue.runId.trim());
    } catch (error) {
      throw toActivepiecesError(error);
    }
  },
});
