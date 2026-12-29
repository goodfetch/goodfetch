// Shared Run-input preparation for Foxhound's Run-opening entry points
// (`crawl.read`, `batch.start`, and `crawl.start`; Spec #5117 / #5126):
// normalizes Run-level inputs, runs synchronous validation and once-per-process
// deprecated-Settings warnings ahead of Response recording preparation, worker
// spawning, or transport submission, and derives `recordPath` when recording
// mode is `"record"`.
import type { Recording } from "@goodfetch/collie-client";
import type { ProjectSettings, RunLimit } from "@goodfetch/collie-client/generated";
import {
  limitList,
  timeoutOf,
  type ClientConnection,
  type SettingsOnWire,
} from "@goodfetch/collie-client/runtime";
import type { FoxhoundLimits } from "./foxhound.ts";
import {
  settingsOnWire,
  warnDeprecatedSettings,
  type CrawlSettings,
} from "./generated/settings.ts";

/** Common Run-level inputs shared by `crawl.read`, `batch.start`, and `crawl.start`. */
export interface RunInputOptions {
  readonly runId?: string | undefined;
  readonly checkpoint?: string | undefined;
  readonly tags?: readonly string[] | undefined;
  readonly limits?: FoxhoundLimits | undefined;
  readonly timeout?: number | null | undefined;
  readonly settings?: CrawlSettings | undefined;
  readonly recording?: Recording | undefined;
  readonly detached?: boolean | undefined;
}

/** Prepared Run-level fields shared by `CrawlReadParams`, `BatchStartParams`, and `CrawlStartParams`. */
export interface PreparedRunInputFields {
  readonly runId?: string;
  readonly checkpoint?: string;
  readonly tags?: string[];
  readonly limits?: RunLimit[];
  readonly timeout?: number | null;
  readonly settings?: SettingsOnWire;
  readonly recording?: Recording;
  readonly recordingBytes?: string;
  readonly project?: ProjectSettings;
  readonly detached?: boolean;
}

/** Prepared Run-level inputs returned by `prepareRunInputs`. */
export interface PreparedRunInputs {
  readonly params: PreparedRunInputFields;
  readonly detached: boolean;
  readonly recordPath: string | undefined;
}

/**
 * Normalizes and validates Foxhound's common Run-level inputs synchronously
 * (timeout, Limits, wire Settings, and deprecated-Settings warnings) before
 * awaiting Response recording preparation on `connection`.
 */
export async function prepareRunInputs(
  connection: ClientConnection,
  options: RunInputOptions,
): Promise<PreparedRunInputs> {
  const timeout = timeoutOf(options.timeout, "timeout.run");
  const limits = limitList(options.limits);
  const settings = settingsOnWire(options.settings);
  warnDeprecatedSettings(settings);
  const detached = options.detached === true;
  const prepared = await connection.prepareRecording(options.recording);
  const recordPath = prepared.recording?.mode === "record" ? prepared.recording.path : undefined;
  const project = connection.project();
  const params: PreparedRunInputFields = {
    ...(options.runId === undefined ? {} : { runId: options.runId }),
    ...(options.checkpoint === undefined ? {} : { checkpoint: options.checkpoint }),
    ...(options.tags === undefined ? {} : { tags: [...options.tags] }),
    ...(limits.length === 0 ? {} : { limits }),
    ...(timeout === undefined ? {} : { timeout }),
    ...(settings === undefined ? {} : { settings }),
    ...(prepared.recording === undefined ? {} : { recording: prepared.recording }),
    ...(prepared.recordingBytes === undefined ? {} : { recordingBytes: prepared.recordingBytes }),
    ...(project === undefined ? {} : { project }),
    ...(detached ? { detached } : {}),
  };
  return { params, detached, recordPath };
}
