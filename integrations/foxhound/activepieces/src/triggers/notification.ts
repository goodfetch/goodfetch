// Activepieces trigger: `notification` (`notification.subscribe` /
// `notification.unsubscribe` + fail-closed Standard Webhooks verification and
// single-fire deduplication by `event_id`; spec #611, issue 1524).
import {
  createTrigger,
  Property,
  TriggerStrategy,
  type ShortTextProperty,
  type StaticMultiSelectDropdownProperty,
  type Trigger,
} from "@activepieces/pieces-framework";
import { notificationSubscription } from "@goodfetch/foxhound-integrations-core";
import {
  ActivepiecesFoxhoundError,
  createFoxhoundClient,
  goodfetchFoxhoundAuth,
  toActivepiecesError,
} from "../common/client.ts";

export interface NotificationTriggerProps extends Record<string, unknown> {
  readonly channel: string;
  readonly events?: readonly string[] | undefined;
}

export const notificationTrigger: Trigger<
  typeof goodfetchFoxhoundAuth,
  {
    channel: ShortTextProperty<true>;
    events: StaticMultiSelectDropdownProperty<string, false>;
  },
  TriggerStrategy
> = createTrigger({
  auth: goodfetchFoxhoundAuth,
  name: "notification",
  displayName: "Foxhound Notification",
  description: "Fire when a Foxhound Run emits a selected Notification event.",
  type: TriggerStrategy.WEBHOOK,
  props: {
    channel: Property.ShortText({
      displayName: "Channel Name",
      description: "Stable Notification subscription channel identifier on the Foxhound Daemon.",
      required: true,
      defaultValue: "activepieces-foxhound-trigger",
    }),
    events: Property.StaticMultiSelectDropdown({
      displayName: "Events",
      description: "Notification events that fire this trigger.",
      required: false,
      defaultValue: ["run_finished", "run_failed"],
      options: {
        options: [
          { label: "Run Started", value: "run_started" },
          { label: "Run Finished", value: "run_finished" },
          { label: "Run Failed", value: "run_failed" },
          { label: "Run Stopped by Limit", value: "run_stopped_by_limit" },
          { label: "Approval Requested", value: "approval_requested" },
          { label: "Human Pause Waiting", value: "human_pause_waiting" },
          { label: "Records Changed", value: "records_changed" },
          { label: "Sink Behind", value: "sink_behind" },
          { label: "Sink Failed", value: "sink_failed" },
          { label: "Sink Paused", value: "sink_paused" },
          { label: "Sink Recovered", value: "sink_recovered" },
          { label: "Sink Auth Expired", value: "sink_auth_expired" },
          { label: "Dataset Schema Changed", value: "dataset_schema_changed" },
        ],
      },
    }),
  },
  sampleData: {
    type: "notification.run_finished",
    format: "0.1",
    data: {
      event_id: "evt_01JACTIVEPIECESSAMPLE0001",
      event: "run_finished",
      run_id: "r_01JACTIVEPIECESSAMPLE00001",
      schedule_id: null,
      product: "foxhound",
      link: null,
    },
  },
  async onEnable(context) {
    try {
      const hasSecret = await notificationSubscription.subscribe(
        createFoxhoundClient(context.auth),
        context.store,
        {
          channel: context.propsValue.channel,
          events: context.propsValue.events,
          url: context.webhookUrl,
        },
      );
      if (!hasSecret) {
        throw new ActivepiecesFoxhoundError({
          code: "webhook_secret_missing",
          group: "program",
          fix: "Unsubscribe and re-create the Notification channel so the Foxhound Daemon issues a fresh signing secret.",
          message:
            "Foxhound Daemon reported an existing subscription without a signing secret, and no secret is stored locally.",
        });
      }
    } catch (error) {
      throw toActivepiecesError(error);
    }
  },
  async onDisable(context) {
    try {
      await notificationSubscription.unsubscribe(
        createFoxhoundClient(context.auth),
        context.store,
        context.propsValue.channel,
      );
    } catch (error) {
      throw toActivepiecesError(error);
    }
  },
  async run(context) {
    const body = await notificationSubscription.receive(
      context.store,
      context.payload,
      context.propsValue.events,
    );
    return body === undefined ? [] : [body];
  },
});
