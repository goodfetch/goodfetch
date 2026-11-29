// Activepieces action: `get-records` (`dataset.page` over an inclusive range
// of Record numbers, at most 1,000 Records per answer with `next`; spec #611,
// issue 1524). Built with `@activepieces/pieces-framework`'s `createAction`.
import {
  createAction,
  Property,
  type Action,
  type NumberProperty,
  type ShortTextProperty,
} from "@activepieces/pieces-framework";
import type { RecordsAnswer } from "@goodfetch/foxhound-integrations-core";
import {
  createFoxhoundClient,
  goodfetchFoxhoundAuth,
  toActivepiecesError,
} from "../common/client.ts";

export interface GetRecordsProps extends Record<string, unknown> {
  readonly runId: string;
  readonly dataset: string;
  readonly from: number;
  readonly to: number;
}

export const getRecordsAction: Action<
  typeof goodfetchFoxhoundAuth,
  {
    runId: ShortTextProperty<true>;
    dataset: ShortTextProperty<true>;
    from: NumberProperty<true>;
    to: NumberProperty<true>;
  }
> = createAction({
  auth: goodfetchFoxhoundAuth,
  name: "get-records",
  displayName: "Get Records",
  description: "Read a range of committed Records of one Dataset of a crawl's Run.",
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
    from: Property.Number({
      displayName: "From",
      description: "Number of the first Record of the range, from 1.",
      required: true,
      defaultValue: 1,
    }),
    to: Property.Number({
      displayName: "To",
      description:
        "Number of the last Record of the range, inclusive; one answer carries at most 1,000 Records and names the next number.",
      required: true,
      defaultValue: 1000,
    }),
  },
  async run(context): Promise<RecordsAnswer> {
    try {
      const client = createFoxhoundClient(context.auth);
      return await client.getRecords({
        runId: context.propsValue.runId.trim(),
        dataset: context.propsValue.dataset.trim(),
        range: { from: context.propsValue.from, to: context.propsValue.to },
      });
    } catch (error) {
      throw toActivepiecesError(error);
    }
  },
});
