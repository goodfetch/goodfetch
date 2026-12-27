// Pure browser-safe Twoslash hover data types and parser shared between the
// build-time `twoslash-check` remark plugin and the theme's `MDXComponents`
// renderer (ADR 0068).

export interface TwoslashHover {
  text: string;
  docs?: string | undefined;
  line: number;
  character: number;
  length: number;
  target: string;
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * Parses serialized `data-twoslash-hovers` JSON into deduplicated hover entries
 * for rendering in `MDXComponents`.
 */
export function parseTwoslashHovers(raw: unknown): TwoslashHover[] {
  if (typeof raw !== "string" || raw.trim() === "") {
    return [];
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return [];
  }
  if (!Array.isArray(parsed)) {
    return [];
  }
  const seen = new Set<string>();
  const unique: TwoslashHover[] = [];
  for (const item of parsed) {
    if (!isRecord(item)) {
      continue;
    }
    const text = item["text"];
    const target = item["target"];
    const line = item["line"];
    const character = item["character"];
    const length = item["length"];
    const docs = item["docs"];
    if (
      typeof text !== "string" ||
      typeof target !== "string" ||
      typeof line !== "number" ||
      typeof character !== "number" ||
      typeof length !== "number" ||
      target.trim() === "" ||
      text.trim() === ""
    ) {
      continue;
    }
    const key = `${target}\u0000${text}`;
    if (seen.has(key)) {
      continue;
    }
    seen.add(key);
    unique.push({
      text,
      target,
      line,
      character,
      length,
      ...(typeof docs === "string" && docs.trim() !== "" ? { docs } : {}),
    });
  }
  return unique;
}
