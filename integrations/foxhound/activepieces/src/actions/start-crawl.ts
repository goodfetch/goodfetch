// Activepieces action: `start-crawl` (`recipe.start` of a Recipe whose
// manifest names Foxhound, detached; spec #611, issue 1524). Built with
// `@activepieces/pieces-framework`'s `createAction`.
import {
  createAction,
  Property,
  type Action,
  type JsonProperty,
  type ShortTextProperty,
} from "@activepieces/pieces-framework";
import {
  createFoxhoundClient,
  goodfetchFoxhoundAuth,
  parseOptionalObject,
  parseOptionalStringArray,
  toActivepiecesError,
} from "../common/client.ts";

export interface StartCrawlProps extends Record<string, unknown> {
  readonly recipe: string;
  readonly tags?: readonly string[] | string | undefined;
  readonly settings?: Record<string, unknown> | string | undefined;
}

export const startCrawlAction: Action<
  typeof goodfetchFoxhoundAuth,
  {
    recipe: ShortTextProperty<true>;
    tags: JsonProperty<false>;
    settings: JsonProperty<false>;
  }
> = createAction({
  auth: goodfetchFoxhoundAuth,
  name: "start-crawl",
  displayName: "Start Crawl",
  description: "Start a detached crawl from a Recipe whose manifest names Foxhound.",
  props: {
    recipe: Property.ShortText({
      displayName: "Recipe",
      description: "Identifier or path of a Recipe whose manifest names Foxhound.",
      required: true,
    }),
    tags: Property.Json({
      displayName: "Tags",
      description: "Optional JSON array of string tags attached to the Run.",
      required: false,
    }),
    settings: Property.Json({
      displayName: "Settings",
      description: "Optional JSON object of non-locked run settings, such as a `sinks` entry.",
      required: false,
    }),
  },
  async run(context) {
    try {
      const client = createFoxhoundClient(context.auth);
      const tags = parseOptionalStringArray(context.propsValue.tags, "tags");
      const settings = parseOptionalObject(context.propsValue.settings, "settings");
      return await client.startCrawl({
        recipe: context.propsValue.recipe.trim(),
        ...(tags === undefined ? {} : { tags }),
        ...(settings === undefined ? {} : { settings }),
      });
    } catch (error) {
      throw toActivepiecesError(error);
    }
  },
});
