// A play's protocol counts, for an SDK test's snapshot of what a program
// cost on the wire: what the Client sent and what the engine sent, by kind,
// and their UTF-8 byte lengths after the shared snapshot redactions (ADR 0071).
import type { PlayedMessage } from "./play-script.ts";
import { redact, type SnapshotValues } from "./snapshot.ts";

/** What each side of a play sent, by kind. */
export interface ProtocolCounts {
  /** The method of each request and notification the Client sent, in order. */
  readonly requests: string[];
  /** How many answers the engine sent. */
  readonly answers: number;
  /** How many notifications the engine sent, such as events and streamed Records. */
  readonly events: number;
  /** The method of each request the engine sent to a handler of the Client's, in order. */
  readonly served: string[];
  /** How many answers the Client sent to the engine's requests. */
  readonly replies: number;
}

/** A play's protocol counts with UTF-8 byte totals after the shared redactions. */
export interface ProtocolByteCounts extends ProtocolCounts {
  /** UTF-8 bytes after the shared snapshot redactions, by direction. */
  readonly bytes: {
    readonly sent: number;
    readonly received: number;
  };
}

/** The play's protocol counts. */
export function protocolCounts(messages: readonly PlayedMessage[]): ProtocolCounts {
  const counts = {
    requests: [] as string[],
    answers: 0,
    events: 0,
    served: [] as string[],
    replies: 0,
  };
  for (const played of messages) {
    if (!("message" in played) || !isObject(played.message)) continue;
    const { message } = played;
    const method = typeof message["method"] === "string" ? message["method"] : undefined;
    if (played.from === "client") {
      if (method === undefined) counts.replies += 1;
      else counts.requests.push(method);
    } else if (method === undefined) {
      counts.answers += 1;
    } else if ("id" in message) {
      counts.served.push(method);
    } else {
      counts.events += 1;
    }
  }
  return counts;
}

/**
 * The play's protocol counts together with the UTF-8 byte lengths of all
 * client-sent and engine-received messages after applying the shared snapshot
 * redactions (`snapshot-filters.json`, ADR 0062 / ADR 0071).
 */
export function protocolCountsWithBytes(
  messages: readonly PlayedMessage[],
  values: SnapshotValues = {},
): ProtocolByteCounts {
  const base = protocolCounts(messages);
  let sent = 0;
  let received = 0;
  for (const played of messages) {
    const serialized = "message" in played ? JSON.stringify(played.message) : played.raw;
    const redacted = redact(serialized, values);
    const length = Buffer.byteLength(redacted, "utf8");
    if (played.from === "client") {
      sent += length;
    } else {
      received += length;
    }
  }
  return {
    ...base,
    bytes: { sent, received },
  };
}

function isObject(value: unknown): value is Readonly<Record<string, unknown>> {
  return typeof value === "object" && value !== null;
}
