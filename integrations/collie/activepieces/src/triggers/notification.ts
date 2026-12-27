// Activepieces trigger: `notification` (`notification.subscribe` /
// `notification.unsubscribe` + fail-closed Standard Webhooks verification and
// single-fire deduplication by `event_id`; spec #608, issue 1409).
import {
  createTrigger,
  Property,
  TriggerStrategy,
  type ShortTextProperty,
  type StaticMultiSelectDropdownProperty,
  type Trigger,
} from "@activepieces/pieces-framework";
import { notificationSubscription } from "@goodfetch/collie-integrations-core";
import {
  ActivepiecesCollieError,
  createCollieClient,
  goodfetchCollieAuth,
  toActivepiecesError,
} from "../common/client.ts";

export interface NotificationTriggerProps extends Record<string, unknown> {
  readonly channel: string;
  readonly events?: readonly string[] | undefined;
}

export const notificationTrigger: Trigger<
  typeof goodfetchCollieAuth,
  {
    channel: ShortTextProperty<true>;
    events: StaticMultiSelectDropdownProperty<string, false>;
  },
  TriggerStrategy
> = createTrigger({
  auth: goodfetchCollieAuth,
  name: "notification",
  displayName: "Collie Notification",
  description: "Fire when a Collie Run emits a selected Notification event.",
  type: TriggerStrategy.WEBHOOK,
  props: {
    channel: Property.ShortText({
      displayName: "Channel Name",
      description: "Stable Notification subscription channel identifier on the Collie Daemon.",
      required: true,
      defaultValue: "activepieces-collie-trigger",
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
      product: "collie",
      link: null,
    },
  },
  async onEnable(context) {
    try {
      const hasSecret = await notificationSubscription.subscribe(
        createCollieClient(context.auth),
        context.store,
        {
          channel: context.propsValue.channel,
          events: context.propsValue.events,
          url: context.webhookUrl,
        },
      );
      if (!hasSecret) {
        throw new ActivepiecesCollieError({
          code: "webhook_secret_missing",
          group: "program",
          fix: "Unsubscribe and re-create the Notification channel so the Collie Daemon issues a fresh signing secret.",
          message:
            "Collie Daemon reported an existing subscription without a signing secret, and no secret is stored locally.",
        });
      }
    } catch (error) {
      throw toActivepiecesError(error);
    }
  },
  async onDisable(context) {
    try {
      await notificationSubscription.unsubscribe(
        createCollieClient(context.auth),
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
