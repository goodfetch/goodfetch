// A crawl as its program declares it (ADR 0093, as ADRs 0099, 0102, 0103 and
// 0147 amend it): a `Crawl` value holds its Labels, the handler of each and
// its Datasets, and no connection, so it is declared at module scope and two
// Runs started from it share nothing. `Foxhound.startCrawl` starts it from
// its seeds; the engine then leases each work item to the handler of its
// Label, which reads its page and enqueues requests and pushes Records
// through its `CrawlContext`.
import {
  HookDuplicateError,
  ValueInvalidError,
  type CallOptions,
  type JSONObject,
  type JSONSchema,
  type KeyValueStore,
  type Locator,
  type Page,
  type Response,
  type SchemaInput,
  type SchemaOutput,
  type Sequence,
  type TypedSchema,
} from "@goodfetch/collie-client";
import type { SecretHeader, UrlMatcher } from "@goodfetch/collie-client/generated";
import {
  assertJsonObject,
  checkJsonObject,
  editDistance,
  linkPatternOnWire,
  markLocalValidation,
  parse,
  wireSchema,
  type SchemaIssue,
} from "@goodfetch/collie-client/runtime";
import type { RecordsOptions, RejectedRecordsOptions } from "./crawl-reads.ts";
import type {
  AttemptError,
  BlockCause,
  CrawlHookDeclaration,
  CrawlHookStage,
  CrawlRequest as WireCrawlRequest,
  CrawlRequestEnqueueLinksParams,
  CrawlStartParams,
  DatasetDeclaration,
  DatasetRecord as WireDatasetRecord,
  Enqueued,
  EnqueuedLinks,
  EnqueuedLinksByClickingElements,
  FetchTier,
  HttpBody,
  InvalidRecord,
  LabelDeclaration,
  MatchedLink,
  RejectedRecord,
  RequestSeed,
  Seed,
  SitemapSeed,
  SyndicationSeed,
} from "./generated/index.ts";
import {
  DatasetDuplicateError,
  DatasetKeyInvalidError,
  DatasetUnknownError,
  HookIneffectiveError,
  HookUnknownError,
  LabelDuplicateError,
  LabelUnhandledError,
  LabelUnknownError,
  PayloadInvalidError,
  RecordInvalidError,
} from "./generated/errors.ts";
import { settingsOnWire, type LabelSettings } from "./generated/settings.ts";

/** A JSON object the wire carries, such as a Payload or a Record. */
type WireObject = Readonly<Record<string, unknown>>;

/**
 * A Label's Payload schema (ADR 0082): a typed one whose input is an
 * object, Standard Schema with Standard JSON Schema such as Zod's, or a
 * JSON Schema written by hand.
 */
export type PayloadSchema = TypedSchema<object, unknown> | JSONSchema;

/** What a program sends as a Payload under `S`: its input type, or a JSON object for a hand-written one. */
export type PayloadInput<S extends PayloadSchema> = S extends TypedSchema
  ? SchemaInput<S>
  : JSONObject;

/** What `crawl.label` takes. */
export interface LabelOptions<S extends PayloadSchema | undefined = PayloadSchema | undefined> {
  /**
   * The schema of the Payload its requests carry (ADR 0082), which the
   * engine receives as JSON Schema; a Label without one carries none.
   */
  readonly payload?: S;
  /**
   * The Label's own settings over its Run's, nested by camelCase segment,
   * such as `{ fetch: { tier: "http" } }` (ADR 0093): a key a Label does not
   * take, a Run-wide one such as `politeness`, fails to compile.
   */
  readonly settings?: LabelSettings | undefined;
}

/** Each Label's Payload schema, set once when it is declared; a Label without one has none. */
const payloadSchemas = new WeakMap<Label<object | undefined>, PayloadSchema>();

/**
 * A kind of page a crawl handles (ADR 0093): each request names one, and
 * the handler attached to it handles its pages. `P` is the type of the
 * Payload its requests carry, `undefined` for a Label without one.
 */
export class Label<P extends object | undefined = undefined> {
  /** Tells a `Label<A>` from a `Label<B>` to the type checker; never set. */
  declare private readonly payload: P;
  /** Its name, unique in its Crawl. */
  readonly name: string;

  /** @internal `crawl.label` declares a Label; a program never constructs one. */
  constructor(name: string, schema: PayloadSchema | undefined) {
    this.name = name;
    if (schema !== undefined) payloadSchemas.set(this, schema);
  }
}

/**
 * What follows the Label in `enqueue`, `enqueueLinks` and `seed`: the
 * Payload, then the options, for a Label with a Payload, and the options
 * alone for one without (ADR 0082, G3).
 */
export type PayloadThen<P extends object | undefined, O> = [P] extends [undefined]
  ? [options?: O]
  : [payload: P, options?: O];

/**
 * A Dataset's Record schema (ADR 0103): a typed one whose input is an
 * object, Standard Schema with Standard JSON Schema such as Zod's, or a
 * JSON Schema written by hand.
 */
export type RecordSchema = TypedSchema<object, unknown> | JSONSchema;

/** What a handler pushes into a Dataset of schema `S`: its input type, or a JSON object for a hand-written one. */
export type RecordInput<S extends RecordSchema> = S extends TypedSchema
  ? SchemaInput<S>
  : JSONObject;

/** What a reader reads from a Dataset of schema `S`: its output type, or a JSON object for a hand-written one. */
export type RecordOutput<S extends RecordSchema> = S extends TypedSchema
  ? SchemaOutput<S>
  : JSONObject;

/** What `crawl.dataset` takes for a Dataset whose Records are of type `I`. */
export interface DatasetOptions<I extends object> {
  /**
   * The fields whose values name a Record: a Record pushed again under the
   * same key replaces it (ADR 0103). Under a schema, each is a top-level
   * field the schema requires.
   */
  readonly key?: readonly (keyof I & string)[] | undefined;
}

/** What `crawl.dataset` takes for a Dataset of the Record schema `S`. */
export interface DatasetSchemaOptions<S extends RecordSchema> extends DatasetOptions<
  RecordInput<S>
> {
  /**
   * The schema of its Records (ADR 0103): a handler's `push` parses each
   * Record with it first, and the engine checks it again as JSON Schema.
   */
  readonly schema: S;
}

/** Each Dataset's Record schema, set once when it is declared; a Dataset without one has none. */
const recordSchemas = new WeakMap<Dataset<object, unknown>, RecordSchema>();

/**
 * A named collection of Records a crawl's handlers push (ADR 0103). `I` is
 * the type of each Record a handler pushes, and `O` the type a reader
 * reads it back as, its schema's output.
 */
export class Dataset<I extends object, O = I> {
  /** Tells a `Dataset<A>` from a `Dataset<B>` to the type checker; never set. */
  declare private readonly record: I;
  /** Tells a Dataset's output type to the type checker; never set. */
  declare private readonly output: O;
  /** Its name, unique in its Crawl. */
  readonly name: string;

  /** @internal `crawl.dataset` declares a Dataset; a program never constructs one. */
  constructor(name: string, schema: RecordSchema | undefined) {
    this.name = name;
    if (schema !== undefined) recordSchemas.set(this, schema);
  }
}

/** The Records of one push as a handler's `push` checked them in the program (ADR 0103). */
export interface CheckedRecords {
  /** Those that hold, in order, each with its position in the push. */
  readonly held: readonly { readonly position: number; readonly record: WireObject }[];
  /** Those that do not, in order, each with its position in the push and its issues. */
  readonly refused: readonly InvalidRecord[];
}

/**
 * Checks each of `records`, pushed together into `dataset`, before any is
 * sent: a Record that is not JSON, or that the Dataset's typed schema's own
 * parse refuses, is refused with each issue's path (ADR 0103). A
 * hand-written JSON Schema has no parse in the program: the engine checks
 * it alone, so no Record is checked twice against one JSON Schema.
 */
export async function checkRecords(
  dataset: Dataset<object, unknown>,
  records: readonly unknown[],
): Promise<CheckedRecords> {
  const schema = recordSchemas.get(dataset);
  const held: { position: number; record: WireObject }[] = [];
  const refused: InvalidRecord[] = [];
  for (const [position, record] of records.entries()) {
    const checked = checkJsonObject(record);
    if (!checked.ok) {
      refused.push({
        position,
        issues: [{ path: checked.refusal.path, message: `${checked.refusal.found} is not JSON` }],
      });
      continue;
    }
    if (schema !== undefined) {
      const parsed = await parse(schema, checked.value, { localValidation: true });
      if ("issues" in parsed) {
        refused.push({
          position,
          issues: parsed.issues.map(({ path, message }) => ({ path, message })),
        });
        continue;
      }
    }
    held.push({ position, record: wireObject(checked.value) });
  }
  return { held, refused };
}

/**
 * The `record_invalid` of `refused`, the Records of one push into the
 * Dataset `dataset` that do not hold, in position order, whether the
 * program or the engine refused them.
 */
export function recordsRefused(
  dataset: string,
  refused: readonly InvalidRecord[],
): RecordInvalidError {
  const named = refused.map(
    ({ position, issues }) =>
      `the Record at ${String(position)}: ${issues.map(({ path, message }) => `${path || "its root"}: ${message}`).join(", ")}`,
  );
  return markLocalValidation(
    new RecordInvalidError(`the Dataset ${dataset} did not stage ${named.join("; ")}`, {
      fix: "Push Records its Dataset's schema accepts, made of JSON values only, each holding every field of its Dataset's key.",
      details: { dataset, records: refused },
    }),
  );
}

/**
 * A committed Record of a Dataset read back (ADR 0103): its number, when and
 * by which crawl request it was committed, and its value, of the Dataset's
 * output type `O`.
 */
export interface DatasetRecord<O = WireDatasetRecord["value"]> extends Omit<
  WireDatasetRecord,
  "value"
> {
  /**
   * The Record, parsed by its Dataset's typed schema with each top-level
   * field the schema does not declare kept (G3); as JSON without one.
   */
  readonly value: O;
}

/**
 * `record`, a committed Record of `dataset` as the engine sent it, read as
 * the Dataset's own type: its typed schema's own parse gives its value, and
 * a Record it refuses fails with `record_invalid` naming its number, since
 * reading on would hide a drift of the schema (ADRs 0082, 0103). Without a
 * typed schema the value stays the JSON it is.
 */
export function readRecord<I extends object, O>(
  dataset: Dataset<I, O>,
  record: WireDatasetRecord,
): DatasetRecord<O> | Promise<DatasetRecord<O>> {
  const schema = recordSchemas.get(dataset);
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- a Dataset with no schema reads its Records back as the JSON its handlers pushed, which `O` names.
  if (schema === undefined) return record as DatasetRecord<O>;
  return parsedRecord(dataset, schema, record);
}

async function decodeDatasetRecord(
  dataset: Dataset<object, unknown>,
  schema: RecordSchema,
  raw: unknown,
  onIssues: (issues: readonly SchemaIssue[]) => unknown,
): Promise<unknown> {
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- committed and staged Records are JSON objects.
  const parsed = await parse(schema, raw as JSONObject);
  if ("issues" in parsed) return onIssues(parsed.issues);
  // A top-level field the schema does not declare, which its parse may
  // strip, is kept (G3); one it declares is left as its parse gave it, even
  // dropped or renamed. A deeper field is its parse's: the schema's nested
  // objects say how they treat theirs.
  return isPlainObject(parsed.value) && isPlainObject(raw)
    ? { ...undeclaredFields(dataset, schema, raw), ...parsed.value }
    : parsed.value;
}

async function parsedRecord<O>(
  dataset: Dataset<object, unknown>,
  schema: RecordSchema,
  record: WireDatasetRecord,
): Promise<DatasetRecord<O>> {
  const value = await decodeDatasetRecord(dataset, schema, record.value, (issues) => {
    throw recordUnreadable(dataset.name, record.number, issues);
  });
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- the Dataset's schema's own parse gave `value`, of its output type `O`.
  return { ...record, value: value as O };
}

/**
 * Each typed Dataset's top-level fields its schema declares by name, read
 * once from its JSON Schema's `properties`; null when it declares none so.
 */
const declaredFields = new WeakMap<Dataset<object, unknown>, ReadonlySet<string> | null>();

/** The top-level fields of `value`, a Record of `dataset`, that its schema does not declare. */
function undeclaredFields(
  dataset: Dataset<object, unknown>,
  schema: RecordSchema,
  value: Readonly<Record<string, unknown>>,
): Readonly<Record<string, unknown>> {
  let declared = declaredFields.get(dataset);
  if (declared === undefined) {
    const { properties } = wireSchema(schema);
    declared = isPlainObject(properties) ? new Set(Object.keys(properties)) : null;
    declaredFields.set(dataset, declared);
  }
  if (declared === null) return value;
  const known = declared;
  return Object.fromEntries(Object.entries(value).filter(([field]) => !known.has(field)));
}

/** Whether `value` is an object literal's kind of object, whose fields a spread copies whole. */
function isPlainObject(value: unknown): value is Readonly<Record<string, unknown>> {
  if (typeof value !== "object" || value === null) return false;
  const prototype: unknown = Object.getPrototypeOf(value);
  return prototype === Object.prototype || prototype === null;
}

/** The `record_invalid` of the committed Record `number` of `dataset`, which its schema refuses. */
function recordUnreadable(
  dataset: string,
  number: number,
  issues: readonly SchemaIssue[],
): RecordInvalidError {
  const named = issues.map(({ path, message }) => `${path || "its root"}: ${message}`).join(", ");
  return new RecordInvalidError(
    `the Dataset ${dataset}'s Record ${String(number)} does not parse: ${named}`,
    {
      fix: "Read the Dataset with the schema its Records were pushed under, or resume past this Record with `after` set to its number.",
      details: {
        dataset,
        records: [{ position: 0, issues: issues.map(({ path, message }) => ({ path, message })) }],
        number,
      },
    },
  );
}

/** What `context.enqueue` and `seed` take besides the URL, the Label and the Payload. */
export interface RequestOptions {
  /** Its HTTP method; `GET` when left out. */
  readonly method?: string | undefined;
  /** Extra request headers sent with the request (ADR 0093); forbidden headers fail with `header_forbidden` (ADR 0033). */
  readonly headers?: Readonly<Record<string, string>> | undefined;
  /** Its body, sent with its method. */
  readonly body?: HttpBody | null | undefined;
  /** Its place in the Frontier: a higher priority is fetched first. */
  readonly priority?: number | undefined;
  /** Whether it goes ahead of the requests of its priority. */
  readonly forefront?: boolean | undefined;
  /** What names it in place of its method, URL and body, so another of the same key is a duplicate. */
  readonly key?: string | null | undefined;
}

/**
 * A Payload function of `context.enqueueLinks` (ADR 0093): called with each
 * element its locator matched, in document order, it answers that link's
 * Payload, or `null` to leave the link out, which `enqueueLinks` reports as
 * `skipped_by_payload`.
 */
export type LinkPayload<P extends object> = (link: MatchedLink) => P | null | PromiseLike<P | null>;

/**
 * What `context.enqueueLinks` takes after a Label with a Payload: one
 * Payload for every link, or a `LinkPayload` function of each; nothing
 * after a Label without one.
 */
export type LinksPayload<P extends object | undefined> = [P] extends [undefined]
  ? undefined
  : Exclude<P, undefined> | LinkPayload<Exclude<P, undefined>>;

/** Whether `payload`, given to `enqueueLinks`, is a `LinkPayload` function, which no JSON Payload is. */
export function isLinkPayload(payload: unknown): payload is LinkPayload<object> {
  return typeof payload === "function";
}

/**
 * A crawl's URL pattern (ADRs 0081, 0117 and 0120): a glob string (such as
 * `"/shop?*"`), a JavaScript `RegExp` translated into the engine's
 * `regex` crate syntax, or an explicit tagged `UrlMatcher`.
 */
export type LinkPattern = string | RegExp | UrlMatcher;

/** What `context.enqueueLinks` takes besides the locator, the Label and the Payload. */
export interface EnqueueLinksOptions {
  /** URL patterns (`LinkPattern`), globs or regular expressions as `crawl.scope.include`'s, of which a link must match one when there are any; they only narrow the crawl's scope. */
  readonly include?: readonly LinkPattern[] | undefined;
  /** URL patterns (`LinkPattern`) a link must match none of. */
  readonly exclude?: readonly LinkPattern[] | undefined;
  /** At most this many links are added; each later one is not added, with `link_limit`. */
  readonly limit?: number | undefined;
  /** Their place in the Frontier, as `enqueue`'s: a higher priority is fetched first. */
  readonly priority?: number | undefined;
}

/**
 * A crawl's Run bound to one attempt of a handler, its context's `run`
 * (ADRs 0093 and 0103): what is written through it is staged with the
 * attempt, so it commits with the attempt's Records and enqueues when the
 * handler returns, and is discarded with them when the attempt ends any
 * other way.
 *
 * The trap: the program's own Run value, the one `startCrawl` answered,
 * captured by a handler from the code around it, is not bound. What a
 * handler writes through it commits at once, outside the attempt's lease,
 * and again on every attempt that runs the handler, discarded ones
 * included. Write through it only state that must outlive a failed attempt.
 */
export interface AttemptRun {
  /** The Run's ID. Read without a round trip. */
  id(): string;
  /**
   * The Run's Key-value store, its writes staged with the attempt. A read
   * sees the attempt's own writes first; other attempts and the program's
   * own Run value see them once they commit. Once the attempt ends, each
   * call fails.
   */
  readonly keyValueStore: KeyValueStore;
  /**
   * Reads `dataset`'s Records as the Run's own `records` does, through the
   * last one committed when the read is sent (clamping any supplied `through`
   * option to that committed position), then ends (ADR 0103): it never
   * follows the Run, which cannot end while this attempt holds its request.
   * It reads only what has committed, never the attempt's own staged Records.
   *
   * @experimental
   */
  records<I extends object, O>(
    dataset: Dataset<I, O>,
    options?: RecordsOptions,
  ): Sequence<DatasetRecord<O>>;
  /**
   * Reads `dataset`'s rejected Records as the Run's own `rejectedRecords`
   * does, through the last entry rejected when the read is sent, then ends
   * (ADR 0103), never waiting for the Run.
   *
   * @experimental
   */
  rejectedRecords<I extends object, O>(
    dataset: Dataset<I, O>,
    options?: RejectedRecordsOptions,
  ): Sequence<RejectedRecord>;
  /**
   * Adds one seed to a running crawl, `run.addSeed`, admitted and answered as
   * soon as the Run state accepts it (written with the next Run-state batch at
   * the default durability, or committed before answering at `full`), and
   * answers as an enqueue does: added, with its crawl request's ID and its URL
   * as parsed, or not added, with its reason (`duplicate`,
   * `unsupported_scheme`, `invalid_url` or a cap's name). A relative seed is
   * `invalid_url`. An idle `crawl.keep_alive` crawl takes it and goes on.
   * Through a handler's context, naming its `attempt`, it is staged with that
   * attempt: once the attempt ended it fails with `attempt_ended`. A Run this
   * engine does not run as a live crawl, or a crawl already ending its Run,
   * fails with `run_not_found`.
   *
   * @experimental
   */
  addSeed(seed: Seed, options?: CallOptions): Promise<Enqueued>;
  addSeed<P extends object | undefined>(
    url: string,
    label: Label<P>,
    ...rest: PayloadThen<NoInfer<P>, RequestOptions & CallOptions>
  ): Promise<Enqueued>;
  /**
   * Takes a stream of seeds for a running crawl, `run.addSeeds`, and answers
   * each as `run.add_seed` does, in order, so a million seeds never sit in
   * memory. The engine grants the call 256 credits with `$/credit`, one seed
   * each; the Client sends seeds in `$/seeds {id, seeds, end?}` batches, never
   * more than its credits, and the engine admits each batch (staged with
   * `attempt` when named, or written with the next Run-state batch at default
   * durability), sends its answers in one `$/enqueued {id, answers}` and
   * grants as many credits again. Once it answered the batch marked `end`, the
   * call answers how many seeds were added and how many were not. Cancelling
   * it keeps the seeds already answered. A batch beyond the credits granted,
   * or a seed that is no seed, fails the call with `invalid_params`; a Run
   * this engine does not run as a live crawl, or a crawl already ending its
   * Run, fails with `run_not_found`.
   *
   * @experimental
   */
  addSeeds(source: Iterable<Seed> | AsyncIterable<Seed>, options?: CallOptions): Sequence<Enqueued>;
}

/**
 * The crawl request a handler's attempt or a Hook handles: one work item
 * (ADRs 0093 and 0104). `payload` is typed by its Label (`undefined` for a
 * Label without one, a union for a Hook scoped to several Labels, or
 * `unknown` for an unscoped Hook).
 */
export interface CrawlRequest<P = undefined> extends Omit<WireCrawlRequest, "payload" | "depth"> {
  /** The request's Payload, typed by its Label or Hook scope. */
  readonly payload: P;
  /** Its depth in the crawl: `0` for a seed, `parent + 1` for an enqueued child request (ADR 0093). */
  readonly depth: number;
  /** Which attempt this is, from `1` (ADR 0093). */
  readonly attempt: number;
}

/**
 * What a handler's attempt at one work item holds (ADR 0093): the request,
 * its page, its main document response, its fetch tier, and what it adds to
 * the crawl, staged with the attempt. Once the attempt ends, or its Run is
 * closed, each call fails.
 */
export interface CrawlContext<P = undefined> {
  /** The crawl request this attempt handles, including its URL, label, typed payload, depth, attempt, method, body and headers. */
  readonly request: CrawlRequest<P>;
  /**
   * The crawl's Run bound to this attempt (ADR 0093), not the program's own
   * Run value: its Key-value store's writes are staged with the attempt.
   */
  readonly run: AttemptRun;
  /**
   * Already navigated. The handler runs once the request's navigation has
   * happened, so a route set on this page applies from its next navigation.
   * To keep a resource kind from loading on every request, set
   * `browser.block_resources`, which acts before each navigation (ADR 0117).
   *
   * The work item's page: a Collie `Page`, on every fetch tier (ADR 0093).
   *
   * When the Label's `crawl.content_types` accepts a non-document type (such
   * as `application/pdf`), `page` holds no document: document calls (locators,
   * `content()`, `evaluate`, screenshots, AI verbs) fail at once with
   * `response_not_document` naming the type and pointing at `ctx.response`,
   * never escalating, while `ctx.response.body()` holds the bytes and no
   * download starts (ADR 0119). A handler's own `goto` or `reload` is not
   * checked by `crawl.content_types`: navigating to a non-document response
   * returns its `Response` with its body, starts no download, and leaves
   * `page` holding no document until another navigation loads HTML or XHTML.
   */
  readonly page: Page;
  /**
   * The main document's final `Response`, after redirects, with its status,
   * headers as received, redirect chain and body (ADRs 0093, 0118 and 0119).
   */
  readonly response: Response;
  /**
   * The fetch tier serving this attempt, as an open string (ADR 0093).
   */
  tier(): FetchTier;
  /**
   * Adds one request to a crawl from inside a handler's attempt, a handler
   * context's `enqueue`, and answers what the Frontier did with it: added,
   * with its crawl request's ID and its URL as parsed, or not added, with
   * its reason (`duplicate`, `out_of_scope`, `unsupported_scheme`,
   * `invalid_url`, `max_depth`, `max_requests`, `path_budget` or a URL
   * cap's name). A relative URL resolves against the document's base URL:
   * its `<base href>`, resolved against the URL the document was reached at
   * after its redirects, or that URL itself. A request is `duplicate` when
   * one of its identity was already admitted: its method, its URL's key
   * (the fragment, `utm_*`, `gclid`, `fbclid`, empty pairs and
   * `;jsessionid=` dropped, the parameters sorted) and its body's hash, or
   * the `key` the program declares in their place; it is still fetched at
   * its own URL. The request sits one level deeper than the one whose
   * attempt added it. An attempt whose lease no longer holds fails with
   * `attempt_ended`.
   *
   * The request goes under `label`, and its Payload comes after the Label
   * only when the Label has one (ADR 0082). A Label the crawl does not
   * declare, such as another crawl's, fails with `label_unknown`; a
   * Payload that is not JSON or that its Label's schema refuses fails with
   * `payload_invalid`, naming each issue's path, and nothing is sent. The
   * engine checks it again, and refuses one whose JSON is longer than
   * `crawl.payload.max_size` with `payload_invalid`.
   *
   * @experimental
   */
  enqueue<Q extends object | undefined>(
    url: string,
    label: Label<Q>,
    ...rest: PayloadThen<NoInfer<Q>, RequestOptions>
  ): Promise<Enqueued>;
  /**
   * Adds every link a locator matches on the page a handler's attempt was
   * given, a handler context's `enqueueLinks`, each a `GET` of its `href`
   * resolved against the document's base URL (its `<base href>`, resolved
   * against the URL the document was reached at after its redirects, or
   * that URL itself), its query percent-encoded in the document's encoding
   * as a browser encodes it, and answers each matched element in document
   * order: added, with its crawl request's ID and URL; not added, with its
   * reason, as `crawl_request.enqueue` answers; `no_link` for an element
   * without an `href`; or `skipped_by_payload` for one whose entry in
   * `payloads` is `null`. Every link takes `payload`, or its own entry of
   * `payloads`, the program's Payload function's answers for the elements
   * `crawl_request.links` read; a Payload that does not fit its Label fails
   * the call with `payload_invalid` and adds none. `limit` adds at most
   * that many links: once they are added, each later element whose link
   * the Frontier would judge is not added, with `link_limit`. `include` and
   * `exclude` only narrow the crawl's scope; a pattern the engine cannot
   * match fails with `pattern_unsupported`. A page no fetch tier serves
   * fails with `closed`, and an attempt whose lease no longer holds with
   * `attempt_ended`.
   *
   * The links go under `label`, each with the Payload that follows it when
   * the Label has one (ADR 0093): one Payload for every link, or a
   * `LinkPayload` function, which reads each matched element first
   * (`crawl_request.links`) and answers its link's Payload, or `null` to
   * leave it out. A Label the crawl does not declare fails with
   * `label_unknown`, and a Payload as `enqueue`'s refuses it with
   * `payload_invalid`, and no link is added.
   *
   * @experimental
   */
  enqueueLinks<Q extends object | undefined>(
    locator: Locator,
    label: Label<Q>,
    ...rest: PayloadThen<LinksPayload<NoInfer<Q>>, EnqueueLinksOptions>
  ): Promise<EnqueuedLinks>;
  /**
   * Finds links that exist only in scripts by clicking each element a locator
   * matches on the attempt's browser page in document order through the guard
   * (a handler context's `enqueueLinksByClickingElements`). Main-frame
   * navigations and popup first requests started by each click are recorded
   * and aborted before leaving the browser, History API URL changes
   * (`pushState`/`replaceState`) are recorded, and any request with a method
   * other than `GET`, `HEAD` or `OPTIONS` is aborted unsent and reported as
   * `unsafe_request_aborted` with its method and URL. Each recorded URL is
   * admitted as an enqueue under `label`, `payload`, `include`, `exclude`,
   * `limit` and `priority`; a guard refusal stops that click and is reported
   * in `refused`. On a non-browser tier it escalates under `fetch.tier: auto`
   * and fails with `browser_required` under a forced tier. Because clicks
   * change the page's state, call it last in a handler.
   *
   * @experimental
   */
  enqueueLinksByClickingElements<Q extends object | undefined>(
    locator: Locator,
    label: Label<Q>,
    ...rest: PayloadThen<NoInfer<Q>, EnqueueLinksOptions>
  ): Promise<EnqueuedLinksByClickingElements>;
  /**
   * Pushes one Record or several, in one message, into a Dataset the crawl
   * declares from inside a handler's attempt, a handler context's `push`,
   * and answers once they are staged: they commit once with the attempt's
   * other outputs when the handler returns, and are discarded with them
   * when the attempt ends any other way. Each Record is checked first. A
   * push of no Record fails with `invalid_params`. A Dataset the crawl does
   * not declare fails with `dataset_unknown`, and none of the Records is
   * staged. A Record that is no JSON object, has a top-level field whose
   * name starts with `#` (reserved for the engine), fails its Dataset's
   * JSON Schema or lacks one of its key's fields is not staged: its
   * rejection is staged instead, entering the Dataset's rejection table
   * (`run.rejected_records`) if the attempt commits, while the Records that
   * hold are staged and the attempt keeps what it staged before; the call
   * then fails with `record_invalid`, naming each such Record by its
   * position in the list and each of its issues by its path. An attempt
   * that already ended fails with `attempt_ended`.
   *
   * Each Record is typed from `dataset` alone (ADRs 0103 and 0147). Each
   * is checked in the program first: one that is not JSON, or that the
   * Dataset's typed schema's own parse refuses, is never sent, and the
   * call fails with `record_invalid` once the others are staged, naming
   * each refused Record by its position, the engine's refusals included.
   * A handler that catches `record_invalid` keeps what it staged, this
   * push's other Records included; one that lets it escape fails its
   * request, which is not retried. An empty list is never sent: it pushes
   * nothing and sends no message, so it does not fail.
   *
   * @experimental
   */
  push<I extends object, O>(
    dataset: Dataset<I, O>,
    records: NoInfer<I> | readonly NoInfer<I>[],
  ): Promise<void>;
  /**
   * Returns the first kept response of the crawl request's own page whose URL
   * matches `url`, in arrival order, waiting under `timeout.wait` for one to
   * arrive from the start of the request's navigation (redirects and service
   * workers included) until its attempt ends (ADRs 0110 and 0121). The
   * response's body is read with `response.body`, raising `body_unavailable`
   * naming `fetch.kept_responses.max_size` when it passed the cap. On a Label
   * that sets no `fetch.kept_responses.urls`, fails at once with
   * `responses_not_kept`. On `http` or `browser_fetch`, escalates under
   * `fetch.tier: auto` and fails with `browser_required` under a forced tier.
   * Past `timeout`, raises `deadline_exceeded` naming `timeout.wait` and the
   * matcher, with a fix naming `fetch.kept_responses.urls`. Fails with
   * `attempt_ended` once the attempt ends.
   *
   * @experimental
   */
  keptResponse(
    url: UrlMatcher,
    options?: {
      readonly timeout?: number | null | undefined;
      readonly signal?: AbortSignal | undefined;
    },
  ): Promise<Response>;
  /**
   * Lists the kept responses of the crawl request's own page kept so far,
   * optionally filtered by `url`, in arrival order and without waiting (ADRs
   * 0110 and 0121). Each response's body is read with `response.body`, raising
   * `body_unavailable` naming `fetch.kept_responses.max_size` when it passed
   * the cap. On a Label that sets no `fetch.kept_responses.urls`, fails at once
   * with `responses_not_kept`. On `http` or `browser_fetch`, escalates under
   * `fetch.tier: auto` and fails with `browser_required` under a forced tier.
   * Fails with `attempt_ended` once the attempt ends.
   *
   * @experimental
   */
  keptResponses(url?: UrlMatcher, options?: CallOptions): Promise<readonly Response[]>;
  /**
   * Skips the request: it ends `skipped`, with the reason `handler` and
   * `message`, and what the attempt pushed or enqueued is discarded (ADR 0093).
   * Unwinds the handler by throwing `AttemptEndedError`; catching it changes
   * nothing, and every later call on the context fails with `attempt_ended`.
   */
  skip(message: string): never;
  /**
   * Ends the attempt with `retry_requested`, retryable under `crawl.retry.max`,
   * discarding what the attempt staged (ADR 0093). Unwinds the handler by
   * throwing `RetryRequestedError`; catching it changes nothing, and every
   * later call on the context fails with `attempt_ended`.
   */
  retry(message: string): never;
}

/**
 * What handles one Label's pages: it runs on the event loop, and the
 * attempt ends once what it returns settles. A thrown error fails the
 * attempt; one that is not a Goodfetch error fails it with
 * `handler_failed`.
 */
export type Handler<P extends object | undefined = undefined> = (
  context: CrawlContext<P>,
) => unknown;

/** The Payload type a Label handle carries. */
export type LabelPayload<L> = L extends Label<infer P> ? P : never;

/** The Record input type a Dataset handle carries. */
export type DatasetRecordType<D> = D extends Dataset<infer I, unknown> ? I : never;

/** What a request or page Hook's options take (ADR 0104). */
export interface HookOptions<
  L extends readonly Label<object | undefined>[] = readonly Label<object | undefined>[],
> {
  /**
   * The Labels whose requests this Hook runs for; omitted for every Label.
   * An empty list fails at once with `hook_ineffective`.
   */
  readonly labels?: L | undefined;
  /**
   * The Hook's name, for `hook_failed`, the Run trace and `runHook`.
   * Naming Hooks explicitly is recommended; without it, a named function
   * uses its own name and an anonymous arrow gets `stage#position`. A
   * duplicate name fails at once with `hook_duplicate`.
   */
  readonly name?: string | undefined;
}

/** What a `beforeRecordCommit` Hook's options take (ADR 0104). */
export interface RecordHookOptions<
  D extends readonly Dataset<object, unknown>[] = readonly Dataset<object, unknown>[],
  L extends readonly Label<object | undefined>[] = readonly Label<object | undefined>[],
> {
  /**
   * The Datasets whose Records this Hook runs for; omitted for every Dataset.
   * An empty list fails at once with `hook_ineffective`.
   */
  readonly datasets?: D | undefined;
  /**
   * The Labels whose requests' Records this Hook runs for; omitted for every
   * Label. An empty list fails at once with `hook_ineffective`.
   */
  readonly labels?: L | undefined;
  /**
   * The Hook's name, for `hook_failed`, the Run trace and `runHook`.
   * Naming Hooks explicitly is recommended; without it, a named function
   * uses its own name and an anonymous arrow gets `stage#position`. A
   * duplicate name fails at once with `hook_duplicate`.
   */
  readonly name?: string | undefined;
}

/**
 * What a `beforeRequest` Hook returns to change the request (ADRs 0092 and
 * 0104): optional rewritten `url`, `headers` (`null` removes a header; a
 * `SecretHeader` carries a Secret placeholder), and `secretHeaders`.
 */
export interface RequestChange {
  /** Rewritten URL, checked against the crawl's scope and the Run's domain policy. */
  readonly url?: string | undefined;
  /**
   * Plain headers to add, replace, or remove (`null`), or Secret placeholder
   * headers (`SecretHeader`). Forbidden headers (`Host`, `Cookie`,
   * `Authorization`, `Proxy-*`, method overrides) fail the Hook with
   * `header_forbidden` inside `hook_failed`.
   */
  readonly headers?: Readonly<Record<string, string | SecretHeader | null>> | undefined;
  /** Secret placeholder headers bound by `secrets.placeholders.*` (ADR 0092). */
  readonly secretHeaders?: Readonly<Record<string, SecretHeader>> | undefined;
  /** Disallows returning an `afterResponse` body change from `beforeRequest`. */
  readonly body?: never;
}

/**
 * What an `afterResponse` Hook returns to replace the response body
 * (ADR 0104).
 */
export interface ResponseChange {
  /** Replacement response body (UTF-8 string or raw bytes). */
  readonly body?: string | Uint8Array | undefined;
  /** Disallows returning a `beforeRequest` URL change from `afterResponse`. */
  readonly url?: never;
  /** Disallows returning `beforeRequest` headers from `afterResponse`. */
  readonly headers?: never;
  /** Disallows returning `beforeRequest` secret headers from `afterResponse`. */
  readonly secretHeaders?: never;
}

/**
 * What a `beforeRequest` Hook receives for one fetch attempt (ADR 0104):
 * the request (with its method, body, headers and typed Payload), the
 * attempt-bound Run, the tier about to fetch, and any previous attempt's
 * error (`null` on the first attempt).
 */
export interface BeforeRequestContext<P = unknown> {
  /** The crawl request about to be fetched, carrying its URL, Label, method, body, headers, typed Payload, depth and attempt. */
  readonly request: CrawlRequest<P>;
  /** The crawl's Run bound to this attempt, whose Key-value store writes are staged with the attempt. */
  readonly run: AttemptRun;
  /** The fetch tier about to fetch this attempt, when known. */
  tier(): FetchTier | undefined;
  /** The error of the previous attempt, or `null` on the first attempt. */
  readonly previousError: AttemptError | null;
  /** Ends the request `skipped` with reason `hook` and `message` (never returns). */
  skip(message: string): never;
}

/**
 * What an `afterResponse` Hook receives once the final response arrived
 * (ADR 0104): the request, the attempt-bound Run, the fetch tier, and the
 * final `Response` after redirects.
 */
export interface AfterResponseContext<P = unknown> {
  /** The crawl request for this attempt, with its typed Payload. */
  readonly request: CrawlRequest<P>;
  /** The crawl's Run bound to this attempt. */
  readonly run: AttemptRun;
  /** The fetch tier running this attempt, when known. */
  tier(): FetchTier | undefined;
  /** The final response after redirects. */
  readonly response: Response;
  /** Ends the attempt `blocked` with `cause` and optional `message` (never returns). */
  block(cause: BlockCause, message?: string): never;
  /** Ends the attempt with `retry_requested` and `message` (never returns). */
  retry(message: string): never;
}

/**
 * What a `beforeNavigation`, `afterNavigation` or `pageReady` Hook receives
 * (ADR 0104): the request, the attempt-bound Run, the fetch tier, the stage
 * running, and Collie's `Page`.
 */
export interface PageHookContext<P = unknown> {
  /** The crawl request for this attempt, with its typed Payload. */
  readonly request: CrawlRequest<P>;
  /** The crawl's Run bound to this attempt. */
  readonly run: AttemptRun;
  /** The fetch tier running this attempt, when known. */
  tier(): FetchTier | undefined;
  /** The page Hook stage currently running. */
  readonly stage: CrawlHookStage;
  /** Collie's page for this attempt. */
  readonly page: Page;
}

/**
 * What a `beforeRecordCommit` Hook receives before a staged Record commits
 * (ADR 0104): the request, the attempt-bound Run, the target Dataset name,
 * and the typed Record.
 */
export interface BeforeRecordCommitContext<R = unknown, P = unknown> {
  /** The crawl request whose attempt staged this Record. */
  readonly request: CrawlRequest<P>;
  /** The crawl's Run bound to this attempt. */
  readonly run: AttemptRun;
  /** The name of the Dataset the Record is about to commit into. */
  readonly dataset: string;
  /** The Record about to commit, typed by the Hook's Dataset scope. */
  readonly record: R;
  /** Drops this Record under `reason`: counted by reason in the report, never stored (never returns). */
  drop(reason: string): never;
  /** Rejects this Record under `reason` into the Dataset's rejection table (never returns). */
  reject(reason: string): never;
}

/** A `beforeRequest` Hook callback (ADR 0104). */
export type BeforeRequestHook<P = unknown> = (
  context: BeforeRequestContext<P>,
) => RequestChange | void | Promise<RequestChange | void>;

/** An `afterResponse` Hook callback (ADR 0104). */
export type AfterResponseHook<P = unknown> = (
  context: AfterResponseContext<P>,
) => ResponseChange | void | Promise<ResponseChange | void>;

/** A `beforeNavigation`, `afterNavigation` or `pageReady` Hook callback (ADR 0104). */
export type PageHook<P = unknown> = (context: PageHookContext<P>) => void | Promise<void>;

/** A `beforeRecordCommit` Hook callback (ADR 0104). */
export type BeforeRecordCommitHook<R = unknown, P = unknown> = (
  context: BeforeRecordCommitContext<R, P>,
) => R | void | Promise<R | void>;

/** What the engine leases a work item of one Label to. */
interface Declared {
  readonly label: Label<object | undefined>;
  readonly settings: LabelSettings | undefined;
  handler: ((context: CrawlContext<object | undefined>) => unknown) | undefined;
}

/** One declared Dataset, kept with its handle so foreign Datasets fail at once. */
interface DeclaredDataset {
  readonly dataset: Dataset<object, unknown>;
  readonly declaration: DatasetDeclaration;
}

/** One declared Hook in code: its wire declaration and its runtime callable. */
export interface DeclaredHook {
  readonly wire: CrawlHookDeclaration;
  readonly fn: (context: unknown) => unknown;
}

let declarationOf: (crawl: Crawl) => Pick<CrawlStartParams, "labels" | "datasets" | "hooks">;
let handlerIn: (
  crawl: Crawl,
  label: string,
) => ((context: CrawlContext<object | undefined>) => unknown) | undefined;
let hookIn: (crawl: Crawl, name: string) => DeclaredHook | undefined;
let datasetNamed: (crawl: Crawl, name: string) => Dataset<object, unknown> | undefined;
let declaredIn: (crawl: Crawl, label: Label<object | undefined>) => string;
let checkStartable: (crawl: Crawl, seeds: readonly Seed[]) => void;
let labelNamed: (crawl: Crawl, name: string) => Label<object | undefined> | undefined;
let datasetsIn: (crawl: Crawl) => ReadonlyMap<string, Dataset<object, unknown>>;
let hasPayloadSchemasIn: (crawl: Crawl) => boolean;

/**
 * A crawl's declaration (ADR 0093): its Labels, the handler of each, its
 * Datasets and its Hooks in code (ADR 0104). It holds no connection and does
 * no I/O.
 */
export class Crawl {
  static {
    declarationOf = (crawl) => crawl.#declaration();
    handlerIn = (crawl, label) => crawl.#labels.get(label)?.handler;
    hookIn = (crawl, name) => crawl.#hooks.find((hook) => hook.wire.name === name);
    datasetNamed = (crawl, name) => crawl.#datasets.get(name)?.dataset;
    declaredIn = (crawl, label) => crawl.#declared(label).label.name;
    checkStartable = (crawl, seeds) => crawl.#checkStartable(seeds);
    labelNamed = (crawl, name) => crawl.#labels.get(name)?.label;
    datasetsIn = (crawl) => crawl.#datasetHandles;
    hasPayloadSchemasIn = (crawl) => crawl.#hasPayloadSchemas;
  }

  readonly #labels = new Map<string, Declared>();
  readonly #datasets = new Map<string, DeclaredDataset>();
  readonly #datasetHandles = new Map<string, Dataset<object, unknown>>();
  readonly #hooks: DeclaredHook[] = [];
  #hasPayloadSchemas = false;

  /**
   * Declares the Label `name`, whose requests carry Payloads of the
   * `payload` schema's input type, or none when it has no schema (ADR
   * 0082). A second Label of one name fails with `label_duplicate`.
   */
  label<S extends PayloadSchema>(
    name: string,
    options: LabelOptions<S> & { readonly payload: S },
  ): Label<PayloadInput<S>>;
  label(name: string, options?: LabelOptions<undefined>): Label;
  label(name: string, options: LabelOptions = {}): Label<object | undefined> {
    if (this.#labels.has(name)) {
      throw markLocalValidation(
        new LabelDuplicateError(`the Crawl already declares the Label ${name}`, {
          fix: "Declare each Label once, and use the Label the first `crawl.label` returned.",
          details: { label: name },
        }),
      );
    }
    const label = new Label<object | undefined>(name, options.payload);
    if (options.payload !== undefined) this.#hasPayloadSchemas = true;
    this.#labels.set(name, { label, settings: options.settings, handler: undefined });
    return label;
  }

  /**
   * Attaches `handler` to `label`: the engine leases each of its work items
   * to it. A Label this crawl does not declare, such as another crawl's,
   * fails with `label_unknown`, and a second handler for one Label with
   * `label_duplicate`.
   */
  handle<P extends object | undefined>(label: Label<P>, handler: Handler<P>): void {
    const declared = this.#declared(label);
    if (declared.handler !== undefined) {
      throw markLocalValidation(
        new LabelDuplicateError(`the Label ${label.name} already has a handler`, {
          fix: "Attach one handler to each Label.",
          details: { label: label.name },
        }),
      );
    }
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `handle` binds `handler` to `label`'s own `P`, and the runtime decodes each incoming request's Payload against that Label's schema.
    declared.handler = handler as (context: CrawlContext<object | undefined>) => unknown;
  }

  /**
   * Declares the Dataset `name` (ADR 0103), whose Records are of `schema`'s
   * input type, read back as its output type, or of type `I` without a
   * schema, which takes any JSON object. It does no I/O. A second Dataset
   * of one name fails with `dataset_duplicate`, and a key on a field that
   * is no top-level field the schema requires with `dataset_key_invalid`.
   */
  dataset<S extends RecordSchema>(
    name: string,
    options: DatasetSchemaOptions<S>,
  ): Dataset<RecordInput<S>, RecordOutput<S>>;
  dataset<I extends object = JSONObject>(name: string, options?: DatasetOptions<I>): Dataset<I>;
  dataset(
    name: string,
    options: DatasetOptions<JSONObject> & { readonly schema?: RecordSchema } = {},
  ): Dataset<object, unknown> {
    if (this.#datasets.has(name)) {
      throw markLocalValidation(
        new DatasetDuplicateError(`the Crawl already declares the Dataset ${name}`, {
          fix: "Declare each Dataset once, and use the Dataset the first `crawl.dataset` returned.",
          details: { dataset: name },
        }),
      );
    }
    const schema = options.schema === undefined ? undefined : wireSchema(options.schema);
    if (schema !== undefined) checkKey(name, schema, options.key ?? []);
    const dataset = new Dataset<object, unknown>(name, options.schema);
    this.#datasets.set(name, {
      dataset,
      declaration: {
        name,
        ...(schema === undefined ? {} : { schema }),
        ...(options.key === undefined ? {} : { key: [...options.key] }),
      },
    });
    this.#datasetHandles.set(name, dataset);
    return dataset;
  }

  /**
   * Declares a `before_request` Hook in code (ADR 0104). Runs per stage in
   * declaration order after settings-named Hooks, on every fetch attempt
   * including retries. Naming Hooks explicitly via `options.name` is
   * recommended for `runHook` and the Run trace.
   *
   * Every Hook in code is a round trip per Crawl request counted in
   * `crawl.handler.concurrency` (16 by default), bounded by `timeout.hook`
   * (10 s, settable per Label), and makes the Run non-detachable; a Script
   * Hook in settings is the way down (ADR 0080). There is no `request_ended`
   * Hook or failed-request handler in code: read endings from committed state
   * with `run.outcomes({ kinds, labels, after: "now" })` and `failedRequests()`
   * (ADRs 0102, 0104).
   */
  beforeRequest<const L extends readonly Label<object | undefined>[]>(
    hook: BeforeRequestHook<NoInfer<LabelPayload<L[number]>>>,
    options: { readonly labels: L; readonly name?: string | undefined },
  ): void;
  beforeRequest(
    hook: BeforeRequestHook,
    options?: { readonly labels?: undefined; readonly name?: string | undefined },
  ): void;
  beforeRequest(
    hook: (context: BeforeRequestContext<never>) => unknown,
    options?: HookOptions,
  ): void {
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `beforeRequest` binds `hook` to its Label scope's Payload type, decoded at dispatch.
    this.#addHook("before_request", hook as (context: unknown) => unknown, options);
  }

  /**
   * Declares an `after_response` Hook in code (ADR 0104). Runs on every final
   * response after redirects, in declaration order after settings-named Hooks.
   */
  afterResponse<const L extends readonly Label<object | undefined>[]>(
    hook: AfterResponseHook<NoInfer<LabelPayload<L[number]>>>,
    options: { readonly labels: L; readonly name?: string | undefined },
  ): void;
  afterResponse(
    hook: AfterResponseHook,
    options?: { readonly labels?: undefined; readonly name?: string | undefined },
  ): void;
  afterResponse(
    hook: (context: AfterResponseContext<never>) => unknown,
    options?: HookOptions,
  ): void {
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `afterResponse` binds `hook` to its Label scope's Payload type, decoded at dispatch.
    this.#addHook("after_response", hook as (context: unknown) => unknown, options);
  }

  /**
   * Declares a `before_navigation` Hook in code (ADR 0104). Runs before a
   * navigation on tiers that navigate (`browser`, `light_browser`), in
   * declaration order after settings-named Hooks.
   */
  beforeNavigation<const L extends readonly Label<object | undefined>[]>(
    hook: PageHook<NoInfer<LabelPayload<L[number]>>>,
    options: { readonly labels: L; readonly name?: string | undefined },
  ): void;
  beforeNavigation(
    hook: PageHook,
    options?: { readonly labels?: undefined; readonly name?: string | undefined },
  ): void;
  beforeNavigation(
    hook: (context: PageHookContext<never>) => unknown,
    options?: HookOptions,
  ): void {
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `beforeNavigation` binds `hook` to its Label scope's Payload type, decoded at dispatch.
    this.#addHook("before_navigation", hook as (context: unknown) => unknown, options);
  }

  /**
   * Declares an `after_navigation` Hook in code (ADR 0104). Runs after a
   * navigation on tiers that navigate (`browser`, `light_browser`), in
   * declaration order after settings-named Hooks.
   */
  afterNavigation<const L extends readonly Label<object | undefined>[]>(
    hook: PageHook<NoInfer<LabelPayload<L[number]>>>,
    options: { readonly labels: L; readonly name?: string | undefined },
  ): void;
  afterNavigation(
    hook: PageHook,
    options?: { readonly labels?: undefined; readonly name?: string | undefined },
  ): void;
  afterNavigation(hook: (context: PageHookContext<never>) => unknown, options?: HookOptions): void {
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `afterNavigation` binds `hook` to its Label scope's Payload type, decoded at dispatch.
    this.#addHook("after_navigation", hook as (context: unknown) => unknown, options);
  }

  /**
   * Declares a `page_ready` Hook in code (ADR 0104). Runs just before the
   * handler on every fetch tier, in declaration order after settings-named
   * Hooks.
   */
  pageReady<const L extends readonly Label<object | undefined>[]>(
    hook: PageHook<NoInfer<LabelPayload<L[number]>>>,
    options: { readonly labels: L; readonly name?: string | undefined },
  ): void;
  pageReady(
    hook: PageHook,
    options?: { readonly labels?: undefined; readonly name?: string | undefined },
  ): void;
  pageReady(hook: (context: PageHookContext<never>) => unknown, options?: HookOptions): void {
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `pageReady` binds `hook` to its Label scope's Payload type, decoded at dispatch.
    this.#addHook("page_ready", hook as (context: unknown) => unknown, options);
  }

  /**
   * Declares a `before_record_commit` Hook in code (ADR 0104). Runs before
   * each staged Record commits, scoped by `datasets` and/or `labels`, in
   * declaration order after settings-named Hooks.
   */
  beforeRecordCommit<
    const D extends readonly Dataset<object, unknown>[],
    const L extends readonly Label<object | undefined>[],
  >(
    hook: BeforeRecordCommitHook<
      NoInfer<DatasetRecordType<D[number]>>,
      NoInfer<LabelPayload<L[number]>>
    >,
    options: { readonly datasets: D; readonly labels: L; readonly name?: string | undefined },
  ): void;
  beforeRecordCommit<const D extends readonly Dataset<object, unknown>[]>(
    hook: BeforeRecordCommitHook<NoInfer<DatasetRecordType<D[number]>>>,
    options: {
      readonly datasets: D;
      readonly labels?: undefined;
      readonly name?: string | undefined;
    },
  ): void;
  beforeRecordCommit<const L extends readonly Label<object | undefined>[]>(
    hook: BeforeRecordCommitHook<unknown, NoInfer<LabelPayload<L[number]>>>,
    options: {
      readonly datasets?: undefined;
      readonly labels: L;
      readonly name?: string | undefined;
    },
  ): void;
  beforeRecordCommit(
    hook: BeforeRecordCommitHook,
    options?: {
      readonly datasets?: undefined;
      readonly labels?: undefined;
      readonly name?: string | undefined;
    },
  ): void;
  beforeRecordCommit(
    hook: (context: BeforeRecordCommitContext<never, never>) => unknown,
    options?: RecordHookOptions,
  ): void {
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `beforeRecordCommit` binds `hook` to its Dataset and Label scopes, decoded at dispatch.
    this.#addHook("before_record_commit", hook as (context: unknown) => unknown, options);
  }

  #addHook(
    stage: CrawlHookStage,
    fn: (context: unknown) => unknown,
    options?: RecordHookOptions,
  ): void {
    const position = this.#hooks.filter((existing) => existing.wire.stage === stage).length + 1;
    const explicit = options?.name;
    const fnName = fn.name !== "" && fn.name !== "anonymous" ? fn.name : undefined;
    const name =
      explicit !== undefined && explicit !== ""
        ? explicit
        : (fnName ?? `${stage}#${String(position)}`);
    if (this.#hooks.some((existing) => existing.wire.name === name)) {
      throw markLocalValidation(
        new HookDuplicateError(
          `the Crawl already declares a Hook named \`${name}\` (refused at stage \`${stage}\`)`,
          {
            fix: "Give each Hook its own `name` in its options.",
            details: { hook: name, stage },
          },
        ),
      );
    }
    let labels: string[] | undefined;
    if (options?.labels !== undefined) {
      if (options.labels.length === 0) {
        throw markLocalValidation(
          new HookIneffectiveError(
            `the Hook \`${name}\` at stage \`${stage}\` has an empty \`labels\` list and can never run`,
            {
              fix: "Scope the Hook to at least one Label it can see, or omit `labels` to run for every Label.",
              details: { hook: name, stage },
            },
          ),
        );
      }
      labels = options.labels.map((label) => this.#declared(label).label.name);
    }
    let datasets: string[] | undefined;
    if (options?.datasets !== undefined) {
      if (options.datasets.length === 0) {
        throw markLocalValidation(
          new HookIneffectiveError(
            `the Hook \`${name}\` at stage \`${stage}\` has an empty \`datasets\` list and can never run`,
            {
              fix: "Scope the Hook to at least one Dataset it can see, or omit `datasets` to run for every Dataset.",
              details: { hook: name, stage },
            },
          ),
        );
      }
      datasets = options.datasets.map((dataset) => this.#declaredDataset(dataset).declaration.name);
    }
    this.#hooks.push({
      wire: {
        name,
        stage,
        ...(labels === undefined ? {} : { labels }),
        ...(datasets === undefined ? {} : { datasets }),
      },
      fn,
    });
  }

  /** The declaration of `dataset`, which must be the very Dataset this crawl's `crawl.dataset` returned. */
  #declaredDataset(dataset: Dataset<object, unknown>): DeclaredDataset {
    const declared = this.#datasets.get(dataset.name);
    if (declared?.dataset !== dataset) {
      throw markLocalValidation(
        new DatasetUnknownError(`the Crawl does not declare the Dataset ${dataset.name}`, {
          fix: "Use a Dataset this crawl's `crawl.dataset` returned, or declare it on this crawl.",
          details: { dataset: dataset.name, declared: [...this.#datasets.keys()] },
        }),
      );
    }
    return declared;
  }

  /** The declaration of `label`, which must be the very Label this crawl's `crawl.label` returned. */
  #declared(label: Label<object | undefined>): Declared {
    const declared = this.#labels.get(label.name);
    if (declared?.label !== label) throw this.#unknown(label.name);
    return declared;
  }

  /**
   * Fails when a Label has no handler, or a seed or a sitemap seed's rule
   * names a Label this crawl does not declare: by name, since a seed
   * carries its Label's name only.
   */
  #checkStartable(seeds: readonly Seed[]): void {
    for (const [name, { handler }] of this.#labels) {
      if (handler === undefined) {
        throw markLocalValidation(
          new LabelUnhandledError(`the Crawl attaches no handler to the Label ${name}`, {
            fix: "Attach one with `crawl.handle(label, handler)`, or stop declaring the Label.",
            details: { label: name },
          }),
        );
      }
    }
    const unknown = seeds.flatMap(labelsOf).find((label) => !this.#labels.has(label));
    if (unknown !== undefined) throw this.#unknown(unknown);
  }

  #unknown(name: string): LabelUnknownError {
    return markLocalValidation(
      new LabelUnknownError(`the Crawl does not declare the Label ${name}`, {
        fix: "Use a Label this crawl's `crawl.label` returned, or declare it on this crawl.",
        details: { label: name, declared: [...this.#labels.keys()] },
      }),
    );
  }

  #declaration(): Pick<CrawlStartParams, "labels" | "datasets" | "hooks"> {
    const labels: Record<string, LabelDeclaration> = {};
    for (const [name, { label, settings }] of this.#labels) {
      const wire = settingsOnWire(settings);
      const schema = payloadSchemas.get(label);
      labels[name] = {
        ...(schema === undefined ? {} : { payload: wireSchema(schema) }),
        ...(wire === undefined ? {} : { settings: wire }),
      };
    }
    const datasets = [...this.#datasets.values()].map(({ declaration }) => declaration);
    const hooks = this.#hooks.map(({ wire }) => wire);
    return {
      labels,
      ...(datasets.length === 0 ? {} : { datasets }),
      ...(hooks.length === 0 ? {} : { hooks }),
    };
  }
}

/**
 * Fails with `dataset_key_invalid` when `key`, the key of the Dataset
 * `dataset`, names a field that is no top-level field its JSON Schema
 * `schema` requires, so a Record could lack it, as the engine refuses it.
 */
function checkKey(dataset: string, schema: WireObject, key: readonly string[]): void {
  const { required } = schema;
  const requires = Array.isArray(required) ? required : [];
  const field = key.find((name) => !requires.includes(name));
  if (field === undefined) return;
  throw markLocalValidation(
    new DatasetKeyInvalidError(
      `the Dataset ${dataset}'s key names ${field}, which is no top-level field its schema requires`,
      {
        fix: "Key a Dataset only by fields its schema requires, or require the field in its schema.",
        details: { dataset, reason: "not_required", field },
      },
    ),
  );
}

/** The Labels, Datasets and Hooks `crawl.start` declares for `crawl`. */
export function crawlDeclaration(
  crawl: Crawl,
): Pick<CrawlStartParams, "labels" | "datasets" | "hooks"> {
  return declarationOf(crawl);
}

/**
 * Fails, before anything is sent, when `crawl` declares a Label without a
 * handler (`label_unhandled`) or a seed names a Label it does not declare by name
 * (`label_unknown`).
 */
export function checkCrawlStartable(crawl: Crawl, seeds: readonly Seed[]): void {
  checkStartable(crawl, seeds);
}

/** Whether any Label declared on `crawl` carries a Payload schema. */
export function crawlHasPayloadSchemas(crawl: Crawl): boolean {
  return hasPayloadSchemasIn(crawl);
}

/**
 * Fails with `payload_invalid`, before anything is sent, when a seed's
 * Payload is refused by its Label's schema's own parse; `seeds` name only
 * Labels `crawl` declares, as `checkCrawlStartable` checked. A sitemap
 * seed carries no Payload.
 */
export async function checkSeedPayloads(crawl: Crawl, seeds: readonly Seed[]): Promise<void> {
  if (!hasPayloadSchemasIn(crawl)) return;
  for (const sent of seeds) {
    if (isSourceSeed(sent)) continue;
    const declared = labelNamed(crawl, sent.label);
    if (declared !== undefined && payloadSchemas.has(declared)) {
      await checkPayload(declared, sent.payload);
    }
  }
}

/** Whether `sent` is a sitemap or syndication source seed rather than a request. */
function isSourceSeed(sent: Seed): sent is SitemapSeed | SyndicationSeed {
  return "sitemap" in sent || "syndication" in sent;
}

/** The names of the Labels `sent` gives its requests: a request's own, or each of a source seed's rules'. */
function labelsOf(sent: Seed): string[] {
  return isSourceSeed(sent) ? sent.rules.map(({ label }) => label) : [sent.label];
}

/** The name of `label`, which `crawl` must declare; another crawl's Label fails with `label_unknown`. */
export function declaredLabel(crawl: Crawl, label: Label<object | undefined>): string {
  return declaredIn(crawl, label);
}

/** The handler attached to the Label named `label` in `crawl`, if any. */
export function handlerOf(
  crawl: Crawl,
  label: string,
): ((context: CrawlContext<object | undefined>) => unknown) | undefined {
  return handlerIn(crawl, label);
}

/** The declared Hook named `name` on `crawl`, if any. */
export function hookOf(crawl: Crawl, name: string): DeclaredHook | undefined {
  return hookIn(crawl, name);
}

/**
 * Decodes a staged Record for a `before_record_commit` Hook using its
 * Dataset's typed schema when declared, preserving undeclared top-level fields.
 */
export async function readHookRecord(
  crawl: Crawl,
  datasetName: string,
  value: unknown,
): Promise<unknown> {
  const dataset = datasetNamed(crawl, datasetName);
  if (dataset === undefined) return value;
  const schema = recordSchemas.get(dataset);
  if (schema === undefined || !isPlainObject(value)) return value;
  return decodeDatasetRecord(dataset, schema, value, () => value);
}

/**
 * Validates that `label` belongs to `crawl` and has an attached handler, and
 * returns the wire Label/Dataset maps and declared Dataset handles for
 * `crawl.run_handler` (ADR 0105).
 */
export function runHandlerDeclaration(
  crawl: Crawl,
  label: Label<object | undefined>,
): {
  readonly labelName: string;
  readonly labels: Readonly<Record<string, LabelDeclaration>>;
  readonly datasets: Readonly<Record<string, DatasetDeclaration>>;
  readonly datasetHandles: ReadonlyMap<string, Dataset<object, unknown>>;
} {
  const labelName = declaredIn(crawl, label);
  if (handlerIn(crawl, labelName) === undefined) {
    throw markLocalValidation(
      new LabelUnhandledError(`the Crawl attaches no handler to the Label ${labelName}`, {
        fix: "Attach one with `crawl.handle(label, handler)`, or stop declaring the Label.",
        details: { label: labelName },
      }),
    );
  }
  const declared = declarationOf(crawl);
  const datasets: Record<string, DatasetDeclaration> = {};
  for (const dataset of declared.datasets ?? []) {
    datasets[dataset.name] = dataset;
  }
  return {
    labelName,
    labels: declared.labels ?? {},
    datasets,
    datasetHandles: datasetsIn(crawl),
  };
}

/**
 * Validates that `hookName` belongs to `crawl`, resolves its target Label and
 * optional Dataset, and returns wire declarations for `crawl.run_hook`
 * (ADRs 0104 and 0105).
 */
export function runHookDeclaration(
  crawl: Crawl,
  hookName: string,
  label: Label<object | undefined> | undefined,
  dataset: Dataset<object, unknown> | undefined,
): {
  readonly label: Label<object | undefined>;
  readonly labelName: string;
  readonly datasetName: string | undefined;
  readonly labels: Readonly<Record<string, LabelDeclaration>>;
  readonly datasets: Readonly<Record<string, DatasetDeclaration>>;
  readonly hooks: readonly CrawlHookDeclaration[];
  readonly datasetHandles: ReadonlyMap<string, Dataset<object, unknown>>;
} {
  const declared = declarationOf(crawl);
  const hooks = declared.hooks ?? [];
  const target = hookIn(crawl, hookName);
  if (target === undefined) {
    const closest = closestHookName(
      hookName,
      hooks.map((item) => item.name),
    );
    const message =
      closest === undefined
        ? `the Crawl holds no Hook named \`${hookName}\` (the Crawl declares no Hooks)`
        : `the Crawl holds no Hook named \`${hookName}\`; did you mean \`${closest}\`?`;
    const fix =
      closest === undefined
        ? "Declare a Hook on the Crawl before calling `runHook`."
        : `Pass \`${closest}\` or name the Hook explicitly with \`{ name: ... }\`.`;
    throw markLocalValidation(
      new HookUnknownError(message, {
        fix,
        details: { hook: hookName, closest: closest ?? null },
      }),
    );
  }

  const labelNames = Object.keys(declared.labels ?? {});
  const scopedLabels = target.wire.labels ?? undefined;
  let labelName: string;
  let resolvedLabel: Label<object | undefined>;
  if (label !== undefined) {
    labelName = declaredIn(crawl, label);
    if (scopedLabels !== undefined && !scopedLabels.includes(labelName)) {
      throw markLocalValidation(
        new ValueInvalidError(
          `Hook \`${hookName}\` is scoped to Labels ${JSON.stringify(scopedLabels)}, not \`${labelName}\`.`,
          {
            fix: "Pass a Label that this Hook is scoped to.",
            details: { field: "label", hook: hookName, label: labelName },
          },
        ),
      );
    }
    resolvedLabel = label;
  } else if (scopedLabels !== undefined && scopedLabels.length === 1) {
    const only = scopedLabels[0];
    const handle = only === undefined ? undefined : labelNamed(crawl, only);
    if (only === undefined || handle === undefined) {
      throw markLocalValidation(
        new ValueInvalidError(`\`runHook\` for \`${hookName}\` requires a \`label\`.`, {
          fix: "Pass `label` in `HookInput` naming one of the Labels this Hook is scoped to.",
          details: { field: "label", hook: hookName },
        }),
      );
    }
    labelName = only;
    resolvedLabel = handle;
  } else if (labelNames.length === 1) {
    const only = labelNames[0];
    const handle = only === undefined ? undefined : labelNamed(crawl, only);
    if (only === undefined || handle === undefined) {
      throw markLocalValidation(
        new ValueInvalidError(`\`runHook\` for \`${hookName}\` requires a \`label\`.`, {
          fix: "Pass `label` in `HookInput` naming one of the Labels this Hook is scoped to.",
          details: { field: "label", hook: hookName },
        }),
      );
    }
    labelName = only;
    resolvedLabel = handle;
  } else {
    throw markLocalValidation(
      new ValueInvalidError(
        `\`runHook\` for \`${hookName}\` requires \`label\` when multiple or no Labels match.`,
        {
          fix: "Pass `label` in `HookInput` naming one of the Labels this Hook is scoped to.",
          details: { field: "label", hook: hookName },
        },
      ),
    );
  }

  const datasetHandles = datasetsIn(crawl);
  const declaredDatasetNames = [...datasetHandles.keys()];
  const scopedDatasets = target.wire.datasets ?? undefined;
  let datasetName: string | undefined;
  if (dataset !== undefined) {
    if (datasetHandles.get(dataset.name) !== dataset) {
      throw datasetUnknown(dataset, declaredDatasetNames);
    }
    if (scopedDatasets !== undefined && !scopedDatasets.includes(dataset.name)) {
      throw markLocalValidation(
        new ValueInvalidError(
          `Hook \`${hookName}\` is scoped to Datasets ${JSON.stringify(scopedDatasets)}, not \`${dataset.name}\`.`,
          {
            fix: "Pass a Dataset that this Hook is scoped to.",
            details: { field: "dataset", hook: hookName, dataset: dataset.name },
          },
        ),
      );
    }
    datasetName = dataset.name;
  } else if (target.wire.stage === "before_record_commit") {
    if (scopedDatasets !== undefined && scopedDatasets.length === 1) {
      datasetName = scopedDatasets[0];
    } else if (declaredDatasetNames.length === 1) {
      datasetName = declaredDatasetNames[0];
    }
  }

  const datasets: Record<string, DatasetDeclaration> = {};
  for (const ds of declared.datasets ?? []) {
    datasets[ds.name] = ds;
  }
  return {
    label: resolvedLabel,
    labelName,
    datasetName,
    labels: declared.labels ?? {},
    datasets,
    hooks,
    datasetHandles,
  };
}

function closestHookName(asked: string, candidates: readonly string[]): string | undefined {
  let best: { readonly edits: number; readonly name: string } | undefined;
  for (const candidate of candidates) {
    const edits = editDistance(asked, candidate);
    if (
      best === undefined ||
      edits < best.edits ||
      (edits === best.edits && candidate < best.name)
    ) {
      best = { edits, name: candidate };
    }
  }
  return best?.name;
}

/** Whether `label` declares a Payload schema. */
export function hasPayloadSchema(label: Label<object | undefined>): boolean {
  return payloadSchemas.has(label);
}

/**
 * Parses a staged Record returned by `crawl.run_handler` through `dataset`'s
 * typed schema, keeping undeclared top-level fields (ADR 0103 and 0105).
 */
export async function parseStagedRecord<I extends object, O>(
  dataset: Dataset<I, O>,
  raw: unknown,
  index: number,
): Promise<O> {
  const schema = recordSchemas.get(dataset);
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- a Dataset with no schema returns Records as pushed JSON.
  if (schema === undefined) return raw as O;
  const value = await decodeDatasetRecord(dataset, schema, raw, (issues) => {
    throw recordUnreadable(dataset.name, index + 1, issues);
  });
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- parsed by the Dataset's own schema into `O`.
  return value as O;
}

/** Builds a `dataset_unknown` error when a Dataset does not belong to `crawl`. */
export function datasetUnknown(
  dataset: Dataset<object, unknown>,
  declared: readonly string[],
): DatasetUnknownError {
  return markLocalValidation(
    new DatasetUnknownError(`the Crawl does not declare the Dataset ${dataset.name}`, {
      fix: "Use a Dataset declared on the same Crawl passed to `runHandler`.",
      details: { dataset: dataset.name, declared: [...declared] },
    }),
  );
}

/**
 * Decodes an incoming crawl request's Payload for `label` in `crawl`, using its
 * Label's typed schema when declared; returns `undefined` for a Label without one.
 */
export async function readPayload(
  crawl: Crawl,
  label: string,
  payload: WireObject | undefined,
): Promise<object | undefined> {
  if (payload === undefined) return undefined;
  const declared = labelNamed(crawl, label);
  if (declared === undefined) return undefined;
  const schema = payloadSchemas.get(declared);
  if (schema === undefined) return undefined;
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- wire payload is a JSON object.
  const parsed = await parse(schema, payload as JSONObject);
  if ("issues" in parsed) throw payloadRefused(label, parsed.issues);
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- a Label's Payload schema parses to an object.
  return parsed.value as object;
}

/**
 * A seed request of a crawl: `url`, handled under `label`, carrying the
 * Payload that follows it when the Label has one (ADR 0082). A Payload
 * that is not JSON fails with `payload_invalid` here, and one its Label's
 * schema refuses fails `startCrawl` with it, before anything is sent.
 */
export function seed<P extends object | undefined>(
  url: string,
  label: Label<P>,
  ...rest: PayloadThen<NoInfer<P>, RequestOptions>
): RequestSeed {
  const { payload, options = {} } = payloadAndOptions(label, rest);
  return { url, label: label.name, ...payloadOf(label, payload), ...requestOptions(options) };
}

/**
 * A sitemap seed of a crawl: the entries of `url`'s sitemaps (ADR 0093).
 * `url` names a sitemap, or a site's robots.txt, whose `Sitemap:` lines
 * are read, and nested sitemap indexes are followed. Each `[pattern,
 * label]` of `rules`, in order, is a glob as `crawl.scope.include` takes
 * one and the Label it gives the entries it matches: the first that
 * matches an entry picks its Label, and an entry no rule matches is not
 * added, with `no_rule`. A sitemap entry carries no Payload, so a rule's
 * Label takes none. The engine reads the sitemap once the Run is running.
 */
export function sitemap(
  url: string,
  rules: Iterable<readonly [pattern: LinkPattern, label: Label]>,
): SitemapSeed {
  return {
    sitemap: url,
    rules: Array.from(rules, ([pattern, label]) => ({
      pattern: linkPatternOnWire(pattern),
      label: label.name,
    })),
  };
}

/**
 * A syndication seed of a crawl: the entries of the RSS 2.0, RSS 1.0 or
 * Atom 1.0 feed at `url` (ADRs 0093, 0119 and 0139). Each `[pattern, label]`
 * of `rules`, in order, is a `LinkPattern` (a glob or regular expression) as
 * `crawl.scope.include` takes one and the Label it gives the entries it
 * matches: the first that matches an entry picks its Label, and an entry no
 * rule matches is not added, with `no_rule`. A feed entry carries no Payload,
 * so a rule's Label takes none. The engine reads the feed once the Run is
 * running.
 */
export function syndication(
  url: string,
  rules: Iterable<readonly [pattern: LinkPattern, label: Label]>,
): SyndicationSeed {
  return {
    syndication: url,
    rules: Array.from(rules, ([pattern, label]) => ({
      pattern: linkPatternOnWire(pattern),
      label: label.name,
    })),
  };
}

/**
 * What follows `label` in a call that takes `PayloadThen`: its Payload
 * and options for a Label with a Payload, its options alone for one
 * without, or for `enqueueLinks` a `LinkPayload` function in the
 * Payload's place.
 */
export function payloadAndOptions<P extends object | undefined, O>(
  label: Label<object | undefined>,
  rest: PayloadThen<P, O>,
): { readonly payload: unknown; readonly options: O | undefined } {
  const given: readonly unknown[] = rest;
  const [first, second] = given;
  const hasPayload = payloadSchemas.has(label);
  const options = hasPayload ? second : first;
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `PayloadThen` types what follows the Label as its options, after the Payload when the Label has one.
  return { payload: hasPayload ? first : undefined, options: options as O | undefined };
}

/**
 * The wire's `payload` field for `payload`, sent under `label`: none when
 * the Label has none. A value that is not JSON fails with
 * `payload_invalid`, naming its path.
 */
export function payloadOf(
  label: Label<object | undefined>,
  payload: unknown,
): { readonly payload?: WireObject } {
  if (!payloadSchemas.has(label)) return {};
  assertJsonObject(payload, (refusal) => {
    throw payloadRefused(label.name, [
      { path: refusal.path, message: `${refusal.found} is not JSON` },
    ]);
  });
  return { payload };
}

/**
 * Fails with `payload_invalid` when `payload`, sent under `label`, is
 * refused by the Label's schema's own parse (ADR 0082), naming each issue.
 */
export async function checkPayload(
  label: Label<object | undefined>,
  payload: WireObject | undefined,
): Promise<void> {
  const schema = payloadSchemas.get(label);
  if (schema === undefined) return;
  // A declared schema reads a missing Payload as `null`, as the engine does.
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `payloadOf` checked that a Payload is JSON.
  const parsed = await parse(schema, (payload ?? null) as JSONObject | null, {
    localValidation: true,
  });
  if ("issues" in parsed) throw payloadRefused(label.name, parsed.issues);
}

/** The `payload_invalid` of a Payload for the Label `label` refused for `issues`. */
function payloadRefused(label: string, issues: readonly SchemaIssue[]): PayloadInvalidError {
  const named = issues.map(({ path, message }) => `${path || "its root"}: ${message}`);
  return markLocalValidation(
    new PayloadInvalidError(
      `the Payload for the Label ${label} was not sent: ${named.join("; ")}`,
      {
        fix: "Send a Payload its Label's schema accepts, made of JSON values only: a string, a finite number, a boolean, null, an array or a plain object.",
        details: { label, issues: issues.map(({ path, message }) => ({ path, message })) },
      },
    ),
  );
}

/** `value`'s own enumerable fields as the JSON object the wire carries. */
export function wireObject(value: object): WireObject {
  return Object.fromEntries(Object.entries(value));
}

/** The fields of `context.enqueueLinks`'s `options` the wire carries, those left out omitted. */
export function enqueueLinksOptions({
  include,
  exclude,
  limit,
  priority,
}: EnqueueLinksOptions): Pick<
  CrawlRequestEnqueueLinksParams,
  "include" | "exclude" | "limit" | "priority"
> {
  return {
    ...(include === undefined ? {} : { include: include.map(linkPatternOnWire) }),
    ...(exclude === undefined ? {} : { exclude: exclude.map(linkPatternOnWire) }),
    ...(limit === undefined ? {} : { limit }),
    ...(priority === undefined ? {} : { priority }),
  };
}

/** The fields of `options` the wire carries, those left out omitted. */
export function requestOptions({
  method,
  headers,
  body,
  priority,
  forefront,
  key,
}: RequestOptions): Pick<
  RequestSeed,
  "method" | "headers" | "body" | "priority" | "forefront" | "key"
> {
  return {
    ...(method === undefined ? {} : { method }),
    ...(headers === undefined ? {} : { headers: { ...headers } }),
    ...(body === undefined ? {} : { body }),
    ...(priority === undefined ? {} : { priority }),
    ...(forefront === undefined ? {} : { forefront }),
    ...(key === undefined ? {} : { key }),
  };
}
