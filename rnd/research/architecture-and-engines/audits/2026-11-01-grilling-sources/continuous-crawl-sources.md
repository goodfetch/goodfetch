# How other crawlers do continuous and recurring crawling: verified facts

Researched 2026-10-31 from primary sources only: source code, official docs and specs. Exa was not used.
Source code was read at these commits:

| Repo | Ref | Commit (date) |
|---|---|---|
| apache/stormcrawler | main | 9ea234899c (2026-10-30) |
| crawler-commons/url-frontier | master | 2e6e94efda (2026-10-16) |
| commoncrawl/news-crawl | main | 8c08c28f67 (2026-09-30) |
| apache/nutch | master | e29a1d46a7 (2026-10-30) |
| internetarchive/heritrix3 | master | 65529301b5 (2026-10-19) |
| scrapy/scrapy | master | 51c10b14fc (2026-10-30); latest release 2.19.0 |
| apify/crawlee | master | 65254412a9 (2026-10-31); latest release v3.18.2 |

Confidence scale: **High** means quoted from code or official docs read today. **Medium** means a doc or secondary page that was read but is old or paraphrased by the fetch tool. **UNVERIFIED** means I could not confirm it.

Corrections to the brief:
- StormCrawler has graduated from the Incubator. The repo is now `github.com/apache/stormcrawler`, the package is `org.apache.stormcrawler`, and the docs are at stormcrawler.apache.org. `apache/incubator-stormcrawler` redirects.
- The Common Crawl repo is `commoncrawl/news-crawl`. `news-crawler` returns 404.
- Heritrix 3 has no `pauseAtFinish`. The property is `runWhileEmpty`.
- `AdaptiveRevisitFrontier` is Heritrix 1.x only.
- Frontera's RevisitingBackend is documented in v0.7.1 and missing from the code in v0.8.x.

---

## 1. Apache StormCrawler

### 1.1 Status values
- **Fact:** The `Status` enum has exactly DISCOVERED, FETCHED, FETCH_ERROR, REDIRECTION and ERROR. HTTP 200 and 304 both map to FETCHED, 3xx maps to REDIRECTION, and every other code maps to FETCH_ERROR.
- **URL:** https://github.com/apache/stormcrawler/blob/main/core/src/main/java/org/apache/stormcrawler/persistence/Status.java
- **Quote:** `public enum Status { DISCOVERED, FETCHED, FETCH_ERROR, REDIRECTION, ERROR;` … `if (code == 200) { return Status.FETCHED; } else if (code == 304) { return Status.FETCHED; }`
- **Confidence:** High

- **Fact:** ERROR is reached after N successive fetch errors. The default is 3.
- **URL:** https://github.com/apache/stormcrawler/blob/main/core/src/main/resources/crawler-default.yaml
- **Quote:** "# max number of successive fetch errors before changing status to ERROR" / `max.fetch.errors: 3`
- **Confidence:** High

### 1.2 `nextFetchDate` and the status index
- **Fact:** The status store keeps each URL's status and a `nextFetchDate` that a Scheduler computes.
- **URL:** https://github.com/apache/stormcrawler/blob/main/docs/src/main/asciidoc/configuration.adoc (section "Status Persistence")
- **Quote:** "This refers to persisting the status of a URL (e.g. ERROR, DISCOVERED etc.) along with something like a `nextFetchDate` that is being calculated by a … Scheduler."
- **Confidence:** High

- **Fact:** The OpenSearch StatusUpdaterBolt writes `nextFetchDate` only when the scheduler returns a date. When the interval is -1 there is no date, so the field is omitted and the spout's range query never selects the URL again.
- **URL:** https://github.com/apache/stormcrawler/blob/main/external/opensearch/src/main/java/org/apache/stormcrawler/opensearch/persistence/StatusUpdaterBolt.java
- **Quote:** `if (nextFetch.isPresent()) { doc.put("nextFetchDate", nextFetch.get().toInstant().toString()); }`
- **Confidence:** High for the code. The "never selected" consequence is inferred from the spout's `nextFetchDate lte` filter (see 1.5).

### 1.3 DefaultScheduler
- **Fact:** The defaults are in minutes. `fetchInterval.default` is 1440 (daily), `fetchInterval.fetch.error` is 120 (2 h) and `fetchInterval.error` is -1 (never). `scheduler.class` defaults to DefaultScheduler.
- **URL:** https://github.com/apache/stormcrawler/blob/main/core/src/main/resources/crawler-default.yaml
- **Quote:** "# revisit a page daily (value in minutes) / # set it to -1 to never refetch a page / fetchInterval.default: 1440" … "fetchInterval.fetch.error: 120" … "# never revisit a page with an error (or set a value in minutes) / fetchInterval.error: -1"
- **Confidence:** High
- **Discrepancy:** The Java fallback in `DefaultScheduler.init` for `fetchInterval.error` is **44640** (31 days), while the YAML default is **-1**: `ConfUtils.getInt(stormConf, Constants.errorFetchIntervalParamName, 44640)`. The YAML always loads, so -1 is the effective default.

- **Fact:** -1 means never refetch. The scheduler returns an empty Optional.
- **URL:** https://github.com/apache/stormcrawler/blob/main/core/src/main/java/org/apache/stormcrawler/persistence/DefaultScheduler.java
- **Quote:** `// a value of -1 means never fetch` / `// we return null` / `if (minutesIncrement == -1) { return Optional.empty(); }`
- **Confidence:** High

- **Fact:** The status-to-interval mapping:

  | Status | Interval used |
  |---|---|
  | FETCHED | default |
  | REDIRECTION | default |
  | FETCH_ERROR | fetch.error |
  | ERROR | error |
  | DISCOVERED | none: it is due now |

- **Quote:** `case REDIRECTION: minutesIncrement = defaultfetchInterval;` … `default: // leave it to now e.g. DISCOVERED`
- **Confidence:** High

- **Fact:** You can set custom intervals per metadata key=value, optionally per status, with `fetchInterval(.STATUS)?.key=value: minutes`. The first matching rule wins.
- **Quote:** `// must be of form fetchInterval(.STATUS)?.keyname=value` / `// e.g. fetchInterval.isFeed=true` / `// e.g. fetchInterval.FETCH_ERROR.isFeed=true`. The default YAML has the example commented out: `# fetchInterval.isFeed=true: 10`.
- **Confidence:** High

- **Fact:** A per-URL delay can also come from metadata. Sitemaps use this to stagger sub-sitemaps.
- **Quote:** `public static final String DELAY_METADATA = "scheduler.delay.mins";` with the comment "Used by the sitemaps to stagger the scheduling of URLs." The related setting is `sitemap.schedule.delay: -1`.
- **Confidence:** High

### 1.4 AdaptiveScheduler
- **Fact:** AdaptiveScheduler extends DefaultScheduler. It decides whether a page changed by comparing signatures (MD5SignatureParseFilter). If the page changed it shrinks the interval toward a minimum, otherwise it grows the interval toward a maximum.
- **URL:** https://github.com/apache/stormcrawler/blob/main/core/src/main/java/org/apache/stormcrawler/persistence/AdaptiveScheduler.java
- **Quote:** "Adaptive fetch scheduler, checks by signature comparison whether a re-fetched page has changed. if yes, shrink the fetch interval up to a minimum fetch interval; if not, increase the fetch interval up to a maximum"
- **Confidence:** High

- **Fact:** The config keys and their code defaults:

  | Key | Default | Meaning |
  |---|---|---|
  | `scheduler.adaptive.fetchInterval.min` | 60 | 1 h |
  | `scheduler.adaptive.fetchInterval.max` | 20160 | 14 days |
  | `scheduler.adaptive.fetchInterval.rate.incr` | 0.5 | |
  | `scheduler.adaptive.fetchInterval.rate.decr` | 0.5 | |
  | `scheduler.adaptive.setLastModified` | false | |

- **Quote:** `protected int minFetchInterval = 60; protected int maxFetchInterval = 60 * 24 * 14; protected float fetchIntervalDecRate = .5f; protected float fetchIntervalIncRate = .5f; protected boolean setLastModified = false;`. The Javadoc example says "# min. interval in minutes (default: 1h)" … "# max. interval in minutes (default: 2 weeks)".
- **Confidence:** High

- **Fact:** The update formulas. Changed: `interval = (1 - decr)*interval + decr*min`, which slows down near the minimum. Unchanged, or HTTP 304: `interval = interval*(1+incr)`, capped at max. The starting interval is a matching custom interval, otherwise `fetchInterval.default`.
- **Quote:** `interval = (int) ((1.0f - fetchIntervalDecRate) * interval + fetchIntervalDecRate * minFetchInterval);` … `interval = (int) (interval * (1.0f + fetchIntervalIncRate)); if (interval > maxFetchInterval) { interval = maxFetchInterval; }`
- **Confidence:** High

- **Fact:** HTTP 304 counts as unchanged without comparing signatures.
- **Quote:** `if (metadata.getFirstValue("fetch.statusCode").equals("304")) { // HTTP 304 Not Modified // - no new signature calculated because no content fetched`
- **Confidence:** High

- **Fact:** Any status other than FETCHED clears the adaptive metadata and falls back to DefaultScheduler. ERROR also removes `last-modified`, so no If-Modified-Since header is sent next time.
- **Quote:** `if (status != Status.FETCHED) { // reset all metadata` … `// fall-back to DefaultScheduler return super.schedule(status, metadata);`
- **Confidence:** High

- **Fact:** `setLastModified` writes the detected change time into `last-modified`, which feeds the If-Modified-Since request header. The metadata keys `signature`, `fetch.statusCode`, `fetchInterval` and `last-modified` must be persisted.
- **Quote:** "last-modified time used to send If-Modified-Since HTTP requests, only written if scheduler.adaptive.setLastModified is true"
- **Confidence:** High

### 1.5 Spouts and buckets (OpenSearch AggregationSpout)
- **Fact:** AggregationSpout queries the status index for `nextFetchDate <= queryDate` and groups the results into buckets by a field, for a good mix of hosts or domains.
- **URL:** https://github.com/apache/stormcrawler/blob/main/external/opensearch/src/main/java/org/apache/stormcrawler/opensearch/persistence/AggregationSpout.java
- **Quote:** "Spout which pulls URL from an OpenSearch index … Guarantees a good mix of URLs by aggregating them by an arbitrary field e.g. key." The log line reads `"Populating buffer with nextFetchDate <= {}"`.
- **Confidence:** High

- **Fact:** The bucket defaults:

  | Key | Default |
  |---|---|
  | `opensearch.status.max.buckets` | 50 |
  | `opensearch.status.max.urls.per.bucket` | 2 |
  | `opensearch.status.bucket.field` | key |
  | `opensearch.status.sample` | false |
  | `urlfrontier.max.buckets` | 10 |
  | `urlfrontier.max.urls.per.bucket` | 10 |
  | `solr.status.bucket.maxsize` | 5 |
  | `sql.max.urls.per.bucket` | 5 |

- **URL:** https://github.com/apache/stormcrawler/blob/main/docs/src/main/asciidoc/configuration.adoc
- **Quote:** "| opensearch.status.max.buckets | 50 | Number of buckets for AggregationSpout." / "| opensearch.status.max.urls.per.bucket | 2 | URLs returned per bucket."
- **Confidence:** High. The key prefix is `opensearch.` (formerly `es.` with Elasticsearch).

### 1.6 The topology never ends
- **Fact:** StormCrawler topologies are Storm topologies, and a Storm topology runs until it is killed. StormCrawler describes itself as built for continuous streams of URLs and for low-latency recursive crawls.
- **URLs:** https://storm.apache.org/releases/2.8.0/Tutorial.html ; https://github.com/apache/stormcrawler/blob/main/docs/src/main/asciidoc/overview.adoc
- **Quotes:**
  - Storm: "A topology runs forever, or until you kill it." and "a MapReduce job eventually finishes, whereas a topology processes messages forever (or until you kill it)."
  - StormCrawler: "StormCrawler is well-suited for scenarios where URLs to fetch and parse arrive as continuous streams, but it also performs exceptionally in large-scale, recursive crawls where low latency is essential."
- **Confidence:** High

### 1.7 FeedParserBolt (RSS/Atom, using ROME)
- **Fact:** FeedParserBolt acts on a URL whose metadata has `isFeed=true`. With `feed.sniffContent` (default false) it also detects feeds by a Content-Type containing `rss+xml` or by `<rss ` in the first 100 bytes. Once a feed is detected, the bolt sets `isFeed=true` "for custom scheduling". It emits entry links as DISCOVERED, carrying `feed.title`, `feed.publishedDate` and `feed.description`. `feed.filter.hours.since.published` (default -1) drops old entries.
- **URL:** https://github.com/apache/stormcrawler/blob/main/core/src/main/java/org/apache/stormcrawler/bolt/FeedParserBolt.java
- **Quote:** `public static final String isFeedKey = "isFeed";` … `// can be used later on for custom scheduling metadata.setValue(isFeedKey, "true");` … `ConfUtils.getBoolean(stormConf, "feed.sniffContent", false)` … `ConfUtils.getInt(stormConf, "feed.filter.hours.since.published", -1)`
- **Confidence:** High
- **Note:** Atom detection by sniffing only checks for `<rss `. To parse an Atom feed you set `isFeed=true` explicitly, as ROME parses both formats. This is inferred from the code.

### 1.8 SiteMapParserBolt (sitemaps, using crawler-commons)
- **Fact:** SiteMapParserBolt parses a sitemap when `isSitemap=true`, or by content sniffing when `sitemap.sniffContent` is on (default false). Extracted URLs go to the status stream as DISCOVERED.
- **URL:** https://github.com/apache/stormcrawler/blob/main/core/src/main/java/org/apache/stormcrawler/bolt/SiteMapParserBolt.java
- **Quote:** "Extracts URLs from a sitemap file. The parsing is triggered by sniffing the content and can also be forced by 'isSitemap=true' in the metadata … any URLs extracted from the sitemaps are sent to the 'status' field with a 'DISCOVERED' status."
- **Confidence:** High

- **Fact:** `sitemap.discovery` (default false) adds the sitemaps listed in robots.txt as outlinks with `isSitemap=true`. A per-URL metadata value of the same name overrides the setting. The FetcherBolt does this when the robots rules did not come from cache, and only for sitemaps the rules allow.
- **URLs:** crawler-default.yaml ; https://github.com/apache/stormcrawler/blob/main/core/src/main/java/org/apache/stormcrawler/bolt/FetcherBolt.java
- **Quote:** "# whether to add any sitemaps found in the robots.txt to the status stream / # used by fetcher bolts / sitemap.discovery: false". The FetcherBolt Javadoc says "Sends the sitemaps of robots.txt which its rules allow as outlinks, when sitemap discovery is on for the URL (its metadata overrides the configuration)".
- **Confidence:** High

- **Fact:** News sitemaps are supported as an opt-in extension. `sitemap.extensions` accepts IMAGE, LINKS, MOBILE, NEWS and VIDEO, and nothing is enabled by default. `sitemap.filter.hours.since.modified` defaults to -1.
- **Quote:** "# there are 5 supported types "IMAGE", "LINKS", "MOBILE", "NEWS", and "VIDEO""
- **Confidence:** High

---

## 1b. URLFrontier (crawler-commons/url-frontier)

- **Fact:** URLFrontier is a crawler- and language-neutral gRPC API for frontier operations.
- **URL:** https://github.com/crawler-commons/url-frontier/blob/master/README.md
- **Quote:** "a crawler/language-neutral API for the operations that web crawlers do when communicating with a web frontier e.g. get the next URLs to crawl, update the information about URLs already processed, change the crawl rate for a particular hostname…"
- **Confidence:** High

- **Fact:** These are the RPCs in `urlfrontier.proto`:

  | Group | RPCs |
  |---|---|
  | Fetching and writing URLs | `GetURLs` ("Stream URLs due for fetching from M queues with up to N items per queue"), `PutURLs` (bidirectional stream of URLItem and AckMessage), `PutDiscovered` (batched) |
  | Crawl management | `ListCrawls`, `DeleteCrawl` |
  | Queue management | `ListQueues`, `DeleteQueue`, `BlockQueueUntil`, `SetDelay`, `SetCrawlLimit` |
  | Frontier state | `SetActive`, `GetActive`, `GetStats` |
  | URL inspection and cleanup | `GetURLStatus`, `ListURLs`, `CountURLs`, `PurgeURLs` |
  | Cluster and logging | `ListNodes`, `SetLogLevel` |

- **URL:** https://github.com/crawler-commons/url-frontier/blob/master/API/src/main/protobuf/urlfrontier.proto
- **Quote:** `rpc GetURLs(GetParams) returns (stream URLInfo) {}` / `rpc PutURLs(stream URLItem) returns (stream AckMessage) {}`
- **Confidence:** High

- **Fact:** `KnownURLItem.refetchable_from_date` is in epoch seconds. A value of 0 means never refetch. A DiscoveredURLItem is created only if the URL is not already known.
- **Quote:** "If the date is not set, the URL will be considered done and won't be resubmitted for fetching, otherwise it will be eligible for fetching after the delay has elapsed." / "Optional, the default value of 0 indicates that a URL should not be refetched." For PutURLs: "they get created (if they don't already exist) in case of DiscoveredURLItems or updated if KnownURLItems"
- **Confidence:** High

- **Fact:** Queues are per `key`, chosen by the client. Hostname is the default. Every message carries a `crawlID`, with an empty string meaning the default crawl.
- **Quote:** "The key is used to put the URLs into queues, the value can be anything set by the client but would typically be the hostname, domain name or IP or the URL. If not set, the service will use a sensible default like hostname." / "// crawl ID - empty string for default"
- **Confidence:** High

- **Fact:** These are the `GetParams` fields:

  | Field | Meaning |
  |---|---|
  | `max_urls_per_queue` | 0 means no limit |
  | `max_queues` | 0 means no limit |
  | `key` | restricts the call to one queue |
  | `delay_requestable` | lock time in seconds before an unacknowledged URL can be handed out again; 0 means the service picks, 30 s in the reference implementation |
  | `crawlID` | which crawl to read from |

- **Quote:** "delay in seconds before a URL can be unlocked and sent again for fetching; unlike the fields above, the default value of 0 does not mean 'no limit' but lets the service pick a value - 30 seconds in the reference implementation"
- **Confidence:** High

- **Fact:** URLFrontier is one of StormCrawler's frontier backends, in the `external/urlfrontier` module. Its spout calls GetURLs with `max_urls_per_queue`, `max_queues`, `delay_requestable` and `crawlID`. Its StatusUpdaterBolt converts `nextFetchDate` to `refetchable_from_date`, using 0 when the scheduler returned no date (-1, never).
- **URL:** https://github.com/apache/stormcrawler/blob/main/external/urlfrontier/src/main/java/org/apache/stormcrawler/urlfrontier/StatusUpdaterBolt.java
- **Quote:** `long date = 0; if (nextFetch.isPresent()) { date = nextFetch.get().toInstant().getEpochSecond(); } itemBuilder.setKnown(KnownURLItem.newBuilder().setInfo(info).setRefetchableFromDate(date).build());`
- **Confidence:** High

---

## 2. Common Crawl CC-NEWS (commoncrawl/news-crawl)

- **Fact:** news-crawl is a StormCrawler topology. It writes URL states to an OpenSearch status index (not URLFrontier) and writes content to WARC files. Feeds and sitemaps are re-fetched on a schedule, and the article links they yield are queued.
- **URL:** https://github.com/commoncrawl/news-crawl/blob/main/README.md
- **Quote:** "OpenSearch holds the URL status index: every known URL and its state (DISCOVERED, FETCHED, REDIRECTION, ERROR)." / "Feeds and sitemaps are re-fetched on a schedule to discover new articles; the article URLs they yield are queued in the status index and fetched in turn."
- **Confidence:** High

- **Fact:** The seeds are RSS/Atom feeds and Google News sitemaps. Sites without either are not supported (issue #41).
- **Quote:** "The crawler relies on RSS/Atom feeds and news sitemaps to find links to news articles on news sites." … "Adding support for news sites which do not provide a news feed or sitemap is an open issue, see #41."
- **Confidence:** High

- **Fact:** In production the crawl runs continuously with no time limit. A separate bootstrap topology classifies candidate URLs as feeds or news sitemaps.
- **Quote:** "In production, you should use `storm jar ...` to run the topology in distributed mode and continuously (no time limit)"
- **Confidence:** High

- **Fact:** WARC rotation in the Flux topology is hardcoded at 1024 MB or 1440 minutes, whichever comes first. Common Crawl publishes CC-NEWS WARCs daily under `s3://commoncrawl/crawl-data/CC-NEWS/`.
- **URLs:** README ; https://commoncrawl.org/blog/news-dataset-available (2016-10-04)
- **Quotes:**
  - README: "rotation is `1024 MB` / `1440 minutes` in `WARCFileRotationPolicy`"
  - Blog: "WARC files are released on a daily basis, identifiable by file name prefix which includes year and month." / "While the main dataset is produced using Apache Nutch, the news crawler is based on StormCrawler" / goals: "continuously release freshly crawled data", "incorporate new seeds quickly and efficiently"
- **Confidence:** High for the README. Medium for the blog, which is from 2016.

- **Fact:** The scheduler is `NewsSitemapScheduler`, which extends AdaptiveScheduler and retires dead ephemeral sitemaps. Its settings:

  | Key | Value | Meaning |
  |---|---|---|
  | `scheduler.adaptive.fetchInterval.min` | 90 | 90 min |
  | `scheduler.adaptive.fetchInterval.max` | 129600 | 90 days |
  | `rate.incr` | 0.5 | |
  | `rate.decr` | 0.2 | |
  | `setLastModified` | true | |
  | `scheduler.sitemap.ephemeral.staleInterval` | 259200 | 180 days |

- **URL:** https://github.com/commoncrawl/news-crawl/blob/main/conf/crawler-conf.yaml (lines ~134–149)
- **Quote:** "# frequently changing feeds or news sitemaps are refetched after 90 min. / scheduler.adaptive.fetchInterval.min: 90 / # if there are no changes the interval may grow to 90 days / scheduler.adaptive.fetchInterval.max: 129600 / scheduler.adaptive.fetchInterval.rate.incr: .5 / scheduler.adaptive.fetchInterval.rate.decr: .2"
- **Confidence:** High

- **Fact:** Articles are never refetched (`fetchInterval.default: -1`). Pages with fetch errors are retried after 48 h, and ERROR pages are never retried.
- **Quote:** "# - never revisit a news article / #   (seeds / RSS feeds are revisited)" / `fetchInterval.default: -1` / `fetchInterval.fetch.error: 2880` / `fetchInterval.error: -1`
- **Confidence:** High

- **Fact:** Feeds and sitemaps get custom intervals by metadata flag, in minutes. The flags are `isFeed`, `isSitemapNews`, `isSitemapIndex`, `isSitemapVerified` and `isSitemap`.

  | Item | Interval |
  |---|---|
  | Feed, FETCHED | 720 (twice a day); the adaptive scheduler then tunes it |
  | News sitemap, FETCHED | 1440 (daily) |
  | Sitemap index, FETCHED | 10080 (weekly) |
  | Plain sitemap | 259200 (6 months), any status |
  | Feed or sitemap, FETCH_ERROR | 4320 (3 days) |
  | Feed or sitemap, ERROR | 86400 (2 months) |
  | Feed or sitemap, REDIRECTION | 20160 (2 weeks) |
  | Newly DISCOVERED feed or sitemap | 0 (fetch immediately) |
  | Auto-detected sitemap | 300 (wait 5 min) |

- **Quote:** "# re-fetch feeds 2 times per day by default (adaptive scheduler will set a lower frequency if needed) / fetchInterval.FETCHED.isFeed=true: 720 / # news sitemaps may contain up to 1000 URLs, re-fetch daily / fetchInterval.FETCHED.isSitemapNews=true: 1440" … "# must specify a zero interval for newly discovered or injected / # feeds and sitemaps, otherwise the default interval is added. / fetchInterval.DISCOVERED.isFeed=true: 0"
- **Confidence:** High

- **Fact:** Feed entries and news sitemap entries older than 30 days are dropped.
- **Quote:** "# do not add feeds older than 30 days" / `feed.filter.hours.since.published: 720` / "# same for news sitemaps" / `sitemap.filter.hours.since.modified: 720`
- **Confidence:** High

- **Fact:** The OpenSearch spout settings in the production config:

  | Key | Value |
  |---|---|
  | `opensearch.status.max.buckets` | 200 |
  | `opensearch.status.max.urls.per.bucket` | 5 (a bucket is a domain) |
  | `spout.reset.fetchdate.after` | 240 s |

  The reset exists so that a bucket holding thousands of URLs from a big news sitemap cannot block the query date from advancing.
- **URL:** https://github.com/commoncrawl/news-crawl/blob/main/conf/opensearch-conf.yaml
- **Quote:** "# - should reset to avoid that a bucket with many URLs blocks incrementing the date to look / #   for next fetches for a specific bucket. May happen if a news sitemap adds 1000s of URLs. / spout.reset.fetchdate.after: 240"
- **Confidence:** High

- **Fact:** Politeness: `fetcher.server.delay: 9.0` s and `fetcher.max.crawl.delay: 120`.
- **URL:** conf/crawler-conf.yaml (lines ~115–123)
- **Confidence:** High

---

## 3. Apache Nutch

- **Fact:** The defaults in `nutch-default.xml` (values in seconds):

  | Key | Default |
  |---|---|
  | `db.fetch.interval.default` | 2592000 (30 days) |
  | `db.fetch.interval.max` | 7776000 (90 days) |
  | `db.fetch.schedule.class` | `org.apache.nutch.crawl.DefaultFetchSchedule` |
  | `db.fetch.schedule.adaptive.inc_rate` | 0.4 |
  | `db.fetch.schedule.adaptive.dec_rate` | 0.2 |
  | `db.fetch.schedule.adaptive.min_interval` | 60.0 s |
  | `db.fetch.schedule.adaptive.max_interval` | 31536000.0 (365 days) |
  | `db.fetch.schedule.adaptive.sync_delta` | true |
  | `db.fetch.schedule.adaptive.sync_delta_rate` | 0.3 |
  | `db.fetch.schedule.mime.file` | adaptive-mimetypes.txt |
  | `db.fetch.retry.max` | 3 |
  | `db.signature.class` | `org.apache.nutch.crawl.MD5Signature` |

- **URL:** https://github.com/apache/nutch/blob/master/conf/nutch-default.xml
- **Quotes:**
  - `db.fetch.interval.default`: "The default number of seconds between re-fetches of a page (30 days)."
  - `db.fetch.interval.max`: "The maximum number of seconds between re-fetches of a page (90 days). After this period every page in the db will be re-tried, no matter what is its status."
  - `db.fetch.schedule.class`: "DefaultFetchSchedule simply adds the original fetchInterval to the last fetch time, regardless of page changes, whereas AdaptiveFetchSchedule … tries to adapt to the rate at which a given page is changed."
  - `inc_rate`: "If a page is unmodified, its fetchInterval will be increased by this rate. This value should not exceed 0.5, otherwise the algorithm becomes unstable."
  - `max_interval`: "NOTE: this is limited by db.fetch.interval.max. Pages with fetchInterval larger than db.fetch.interval.max will be fetched anyway."
  - `sync_delta`: "If true, try to synchronize with the time of page change. by shifting the next fetchTime by a fraction (sync_rate) of the difference between the last modification time, and the last fetch time."
- **Confidence:** High
- **Discrepancy:** The `AdaptiveFetchSchedule` Javadoc and code fallback both use 0.2 for inc_rate (`conf.getFloat("db.fetch.schedule.adaptive.inc_rate", 0.2f)`), while `nutch-default.xml` ships 0.4. The XML is the effective default.

- **Fact:** The AdaptiveFetchSchedule algorithm. Changed: `interval *= (1 - DEC_RATE)`. Unchanged: `interval *= (1 + INC_RATE)`. With sync_delta, `next = fetchTime + interval - delta*SYNC_DELTA_RATE`, where `delta = fetchTime - modifiedTime`. Custom min and max per host can be set in `adaptive-host-specific-intervals.txt`.
- **URL:** https://github.com/apache/nutch/blob/master/src/java/org/apache/nutch/crawl/AdaptiveFetchSchedule.java
- **Quote:** "try to synchronize with the time of change, by shifting the next fetchTime by a fraction of the difference between the last modification time and the last fetch time. I.e. the next fetch time will be set to `fetchTime + fetchInterval - delta * SYNC_DELTA_RATE`" / "The class also allows specifying custom min. and max. re-fetch intervals per hostname, in adaptive-host-specific-intervals.txt."
- **Confidence:** High

- **Fact:** Whether a page was modified is decided in CrawlDbReducer. An HTTP 304 counts as not modified. A successful fetch (not a redirect) is compared by signature against the old signature.
- **URL:** https://github.com/apache/nutch/blob/master/src/java/org/apache/nutch/crawl/CrawlDbReducer.java
- **Quote:** `if (fetch.getStatus() == CrawlDatum.STATUS_FETCH_NOTMODIFIED) { modified = FetchSchedule.STATUS_NOTMODIFIED; } else if (fetch.getStatus() == CrawlDatum.STATUS_FETCH_SUCCESS) { // only successful fetches (but not redirects, NUTCH-1422) // are detected as "not modified" by signature comparison` … `if (SignatureComparator._compare(old.getSignature(), signature) != 0) { modified = FetchSchedule.STATUS_MODIFIED; } else { modified = FetchSchedule.STATUS_NOTMODIFIED; }`
- **Confidence:** High

- **Fact:** MimeAdaptiveFetchSchedule sets the INC and DEC factors per MIME type. It needs Content-Type in the CrawlDB.
- **URL:** https://github.com/apache/nutch/blob/master/src/java/org/apache/nutch/crawl/MimeAdaptiveFetchSchedule.java
- **Quote:** "Extension of AdaptiveFetchSchedule that allows for more flexible configuration of DEC and INC factors for various MIME-types. … It's not very common for MIME-types other than text/html to change frequently."
- **Confidence:** High

- **Fact:** Nutch runs in batches. Each round generates a fetch list as a segment, then fetches, parses and runs updatedb. The `bin/crawl` script takes a number of rounds, and each segment is named by its creation time.
- **URL:** https://cwiki.apache.org/confluence/display/NUTCH/NutchTutorial
- **Quote:** "Usage: crawl [options] <crawl_dir> <num_rounds>" / "The number of rounds to run this crawl for" / "To fetch, we first generate a fetch list from the database" / "The segment directory is named by the time it's created."
- **Confidence:** High for the quotes. That Nutch has no never-ending mode follows from the round-based design; I found no Nutch statement saying so in these words.

---

## 4. Heritrix 3

- **Fact:** By default a crawl ends when its frontier is empty: the controller sets exit status FINISHED and stops the crawl. The opt-out is `runWhileEmpty` (default false); there is no `pauseAtFinish`. A related flag, `pauseAtStart`, defaults to true.
- **URL:** https://github.com/internetarchive/heritrix3/blob/master/engine/src/main/java/org/archive/crawler/framework/CrawlController.java
- **Quote:** `/** whether to keep running (without pause or finish) when frontier is empty */ protected boolean runWhileEmpty = false;` … `if (frontier.isEmpty() && !getRunWhileEmpty()) { this.sExit = CrawlStatus.FINISHED; return false; }` … `case EMPTY: LOGGER.info("Crawl empty."); if(!getRunWhileEmpty()) { this.sExit = CrawlStatus.FINISHED; beginCrawlStop(); }`
- **Confidence:** High. The default profile shows `<!-- <property name="runWhileEmpty" value="false" /> -->` (profile-crawler-beans.cxml).

- **Fact:** The controller states are NASCENT, RUNNING, EMPTY, PAUSED, PAUSING, STOPPING, FINISHED and PREPARING. EMPTY counts as active.
- **Quote:** `NASCENT, RUNNING, EMPTY, PAUSED, PAUSING, STOPPING, FINISHED, PREPARING` / `return state == State.RUNNING || state == State.EMPTY;`
- **Confidence:** High

- **Fact:** Heritrix 3 can force a revisit with `ReschedulingProcessor.rescheduleDelaySeconds`, which defaults to -1 (don't reschedule). A rescheduled URI waits in `futureUris`, and the frontier counts as non-empty while any future URIs remain.
- **URLs:** https://github.com/internetarchive/heritrix3/blob/master/engine/src/main/java/org/archive/crawler/postprocessor/ReschedulingProcessor.java ; .../frontier/WorkQueueFrontier.java
- **Quote:** "The most simple forced-rescheduling step possible: use a local setting … to set an exact future reschedule time, as a delay from now. Unless the reschedulDelaySeconds value is changed from its default, URIs are not rescheduled." / `if(curi.getRescheduleTime()>0) { // marked up for forced-revisit at a set time … futureUris.put(curi.getRescheduleTime(),curi);` / `isEmpty() { return queuedUriCount.get() == 0 && (uriUniqFilter == null || uriUniqFilter.pending() == 0) && futureUriCount.get() == 0; }`
- **Confidence:** High

- **Fact:** AdaptiveRevisitFrontier was an experimental Heritrix 1.x frontier that revisited every URI, with wait times set by WaitEvaluator processors. In heritrix3 master only its description file `AdaptiveRevisitFrontier_en.utf8` remains; there is no Java class.
- **URLs:** https://archive-crawler.sourceforge.net/apidocs/org/archive/crawler/frontier/AdaptiveRevisitFrontier.html ; heritrix3 tree `engine/src/main/resources/org/archive/crawler/extras/adaptive/AdaptiveRevisitFrontier_en.utf8`
- **Quotes:**
  - 1.x Javadoc: "A Frontier that will repeatedly visit all encountered URIs." / "Wait time between visits is configurable and varies based on observed changes of documents."
  - H3 resource file: "EXPERIMENTAL Frontier that will repeatedly visit all encountered URIs. Wait time between visits is configurable and is determined by separate Processor(s). See WaitEvaluators."
- **Confidence:** High
- **Not checked:** `WagCostAssignmentPolicy` exists in H3. The brief named "WagSchedule"; I found no class by that name.

- **Fact:** Duplication reduction across crawls. PersistLoadProcessor loads the previous fetch history, and FetchHistoryProcessor keeps a history in the CrawlURI. When the digest is unchanged, the WARC writer writes a revisit record with no body. FetchHTTP can send conditional GETs from that history.
- **URLs:** https://github.com/internetarchive/heritrix3/wiki/Duplication%20Reduction%20Processors ; PersistLoadProcessor.java ; FetchHistoryProcessor.java
- **Quotes:**
  - PersistLoadProcessor: "Loads CrawlURI attributes from previous fetch from persistent storage for consultation by a later recrawl."
  - FetchHistoryProcessor: "Maintain a history of fetch information inside the CrawlURI's attributes."
  - Wiki: "URI history information of interest to later crawls is retained by the crawl's default BDB environment" / "This history can be used in subsequent crawls." / `writeRevisitForIdenticalDigests` (default true) "will write a reduced-size (no content-body) WARC 'revisit' record in lieu of a 'response' record." / `sendIfNoneMatch` and `sendIfModifiedSince` "control whether the HTTP If-None-Match or If-Modified-Since headers are sent on a request."
  - H3 also has the revisit profiles `IdenticalPayloadDigestRevisit` and `ServerNotModifiedRevisit` (modules/revisit).
- **Confidence:** High for the code. Medium for the wiki, as page text relayed by the fetch tool.

- **Fact (practice):** The UK Web Archive runs Heritrix 3 continuously as one long-running job fed from Kafka. Re-crawl intervals are set per target with sheets, and a URL is re-enqueued only when its last capture in OutbackCDX is older than the interval.
- **URL:** https://anjackson.net/2018/11/13/continuous-incremental-heritrix/
- **Quote:** "a single, long-running crawl job that we've coupled to a message queue" (Apache Kafka) / "if the URL has already been captured within the re-crawl interval" it is discarded / "if a re-crawl is due, it gets enqueued into the Heritrix frontier"
- **Confidence:** Medium. This is a practitioner blog by the UKWA tech lead, not official Heritrix docs.

---

## 5. Crawlee (JS and Python)

- **Fact:** `keepAlive` keeps the crawler running when the request queue is empty, until `crawler.stop()` or `crawler.teardown()`. Python's equivalent is `keep_alive`. Both default to off.
- **URLs:** https://crawlee.dev/js/api/basic-crawler/interface/BasicCrawlerOptions ; https://crawlee.dev/python/api/class/BasicCrawlerOptions
- **Quotes:**
  - JS: "Allows to keep the crawler alive even if the RequestQueue gets empty." / "With `keepAlive: true` it will keep running, waiting for more requests to come." / "Use `crawler.stop()` to exit the crawler gracefully, or `crawler.teardown()` to stop it immediately."
  - Python: "Flag that can keep crawler running even when there are no requests in queue."
- **Confidence:** High for the behaviour. The "defaults to off" part is inferred from the wording; I did not read the default value.

- **Fact:** The RequestQueue deduplicates by `uniqueKey`, which is derived from the URL: lowercased, query parameters sorted, fragment removed. To enqueue the same URL again you must give it a different `uniqueKey`, for example through `transformRequestFunction`. Crawlee has no built-in recrawl or revisit schedule; I found none in the docs.
- **URL:** https://github.com/apify/crawlee/blob/master/docs/introduction/03-adding-urls.mdx
- **Quote:** "This is automatically handled by the `RequestQueue` which deduplicates requests using their `uniqueKey`. This `uniqueKey` is automatically generated from the request's URL by lowercasing the URL, lexically ordering query parameters, removing fragments and a few other tweaks" / "`transformRequestFunction` … can be used to … modify their contents such as … most importantly, `uniqueKey`."
- **Confidence:** High for dedup. Medium for "no recrawl mode", which comes from a docs search, not an exhaustive check.

- **Fact:** With keepAlive, handled requests accumulate in the queue indefinitely.
- **URL:** https://github.com/apify/crawlee/blob/master/docs/guides/running-in-web-server/running-in-web-server.mdx
- **Quote:** "Nothing empties a request queue on its own. Every incoming HTTP request gets its own `uniqueKey`, so none of them deduplicate either. The queue therefore holds one handled request for every request the server has served."
- **Confidence:** High. This is on master, which may be v4-era docs.

- **Fact:** Sitemap support:
  - `Sitemap.load()` follows sitemap indexes, and `discoverValidSitemaps` finds sitemaps through robots.txt, `/sitemap.xml` and `/sitemap.txt`.
  - JS v3 has `SitemapRequestList`, described as "A list of URLs to crawl parsed from a sitemap". Master has `SitemapRequestLoader`, which loads the sitemap in the background.
  - The parser reads only `loc`, `lastmod`, `changefreq` and `priority`.
  - There is no news-sitemap or RSS/Atom support.
- **URLs:** https://github.com/apify/crawlee/blob/master/packages/utils/src/internals/sitemap.ts ; https://crawlee.dev/js/api/core/class/SitemapRequestList
- **Quote:** "Loads one or more sitemaps from given URLs, following references in sitemap index files, and exposes the contained URLs." / "discover related sitemap files for these domains by checking the `robots.txt` file, the default `sitemap.xml` & `sitemap.txt` files" / `#currentTag?: 'loc' | 'lastmod' | 'changefreq' | 'priority'`
- **Confidence:** High for the parsed tags. The lack of RSS support is inferred: I found no feed parser in the repo tree.

---

## 6. Scrapy (latest release 2.19.0; master read)

- **Fact:** `DUPEFILTER_CLASS` defaults to `scrapy.dupefilters.RFPDupeFilter`. It filters on the canonicalized URL, the method and the body. With `JOBDIR` the seen fingerprints persist in `requests.seen`.
- **URLs:** https://github.com/scrapy/scrapy/blob/master/docs/topics/settings.rst ; https://github.com/scrapy/scrapy/blob/master/scrapy/dupefilters.py
- **Quote:** "Default: ``'scrapy.dupefilters.RFPDupeFilter'`` The class used to detect and filter duplicate requests." / "filters out requests with the canonical (w3lib.url.canonicalize_url) Request.url, Request.method and Request.body." / "When using JOBDIR, seen fingerprints are tracked in a binary file named requests.seen"
- **Confidence:** High
- **Note:** Master also has `DiskDupeFilter`, which stores fingerprints in SQLite (`requests.seen.db`). It is **not in the 2.19.0 release**; I checked the tag.

- **Fact:** `Request.dont_filter=True` skips the dupe filter. It is on by default for `start_urls`.
- **URL:** https://github.com/scrapy/scrapy/blob/master/scrapy/http/request/__init__.py
- **Quote:** "When set to ``True``, the request is not checked against the duplicate filter, allowing requests that would otherwise be considered duplicates to be scheduled multiple times." / "When defining the start URLs of a spider through start_urls, this attribute is enabled by default."
- **Confidence:** High

- **Fact:** A spider closes once it goes idle. Raising `DontCloseSpider` in a `spider_idle` handler keeps it open.
- **URL:** https://github.com/scrapy/scrapy/blob/master/docs/topics/signals.rst
- **Quote:** "Sent when a spider has gone idle, which means the spider has no further: requests waiting to be downloaded, requests scheduled, items being processed in the item pipeline. If the idle state persists after all handlers of this signal have finished, the engine starts closing the spider." / "You may raise a DontCloseSpider exception to prevent the spider from being closed."
- **Confidence:** High

- **Fact:** These CloseSpider settings exist: `CLOSESPIDER_TIMEOUT` (default 0.0, off), `CLOSESPIDER_TIMEOUT_NO_ITEM` (default 0), `CLOSESPIDER_ITEMCOUNT`, `CLOSESPIDER_PAGECOUNT`, `CLOSESPIDER_PAGECOUNT_NO_ITEM` and `CLOSESPIDER_ERRORCOUNT`.
- **URL:** https://github.com/scrapy/scrapy/blob/master/docs/topics/extensions.rst
- **Quote:** "If the spider remains open for more than this number of seconds, it will be automatically closed with the reason closespider_timeout. If zero (or not set), spiders won't be closed by timeout."
- **Confidence:** High

- **Fact:** SitemapSpider supports nested sitemaps and discovers sitemaps from robots.txt.
  - `sitemap_follow` defaults to `[""]`, so all sitemaps are followed.
  - `sitemap_alternate_links` defaults to False.
  - `sitemap_rules` maps a regex to a callback.
  - Overriding `sitemap_filter` lets you filter entries, for example by `lastmod`.
- **URL:** https://github.com/scrapy/scrapy/blob/master/scrapy/spiders/sitemap.py
- **Quote:** "Spider that crawls a site by discovering its URLs using sitemaps. It supports nested sitemaps and discovering sitemap URLs from robots.txt." / `sitemap_follow` "By default, all sitemaps are followed." / `sitemap_alternate_links: bool = False`
- **Confidence:** High

- **Fact:** Scrapy has no dedicated news-sitemap support. `Sitemap._process_sitemap_element` records only the text of the direct children of `<url>`. So `<news:news>` comes out as an empty string, and nested fields such as `news:publication_date` are not captured.
- **URL:** https://github.com/scrapy/scrapy/blob/master/scrapy/utils/_sitemap.py
- **Quote:** `for el in elem: … else: d[tag_name] = el.text.strip() if el.text else ""`
- **Confidence:** Medium. This is my reading of the code; I did not run it.

- **Fact:** XMLFeedSpider iterates over a node name. The iterator is `iternodes` (the default), `xml` or `html`, and `itertag` defaults to "item", which suits RSS. The spider has no polling or scheduling.
- **URL:** https://github.com/scrapy/scrapy/blob/master/scrapy/spiders/feed.py
- **Quote:** "Spider for parsing XML feeds by iterating through them by a certain node name. The iterator can be chosen from: ``iternodes``, ``xml``, and ``html``." / `itertag: str = "item"`
- **Confidence:** High

- **Fact:** Zyte Scrapy Cloud's recurring mechanism is periodic jobs: spider or script runs scheduled by a 5-field cron expression. The same job is never queued twice while a run is still active, so every-minute schedules skip runs. A 2022 support article says periodic jobs are for paid plans only.
- **URLs:** https://docs.zyte.com/scrapy-cloud/usage/reference/http/periodicjobs.html ; https://support.zyte.com/support/solutions/articles/22000261680-can-i-configure-my-periodic-job-to-run-a-spider-every-minute-
- **Quote:** "The periodic jobs API lets you list, create, update, and delete scheduled spider or script runs for a project." / "Cron expression that controls the run schedule." / "the same job cannot be scheduled more than once"
- **Confidence:** High for the API. The paid-plan claim is UNVERIFIED as current.

- **Fact:** Frontera v0.7.1 documented a revisiting backend, `frontera.contrib.backends.sqlalchemy.revisiting.Backend`. It reschedules each document after a fixed `SQLALCHEMYBACKEND_REVISIT_INTERVAL` (default `timedelta(days=1)`) and has no prioritization. In v0.8.1 (last release, 2019-04-05) and in master, the `revisiting.py` module is absent: only the setting and `tests/test_revisiting_backend.py` remain. The `scrapy-plugins/scrapy-frontera` repo returns 404.
- **URLs:** https://frontera.readthedocs.io/en/v0.7.1/topics/frontier-backends.html ; https://github.com/scrapinghub/frontera/blob/master/docs/source/topics/frontera-settings.rst
- **Quote:** "every new document will be scheduled for immediate crawling" (after the seeds), with recrawl after the `SQLALCHEMYBACKEND_REVISIT_INTERVAL` interval, and the current implementation "has no prioritization". Settings doc: "Default: timedelta(days=1). Time between document visits, expressed in datetime.timedelta objects. Changing of this setting will only affect documents scheduled after the change."
- **Confidence:** High for the settings doc and the file absence. Medium for the v0.7.1 page wording, as relayed by the fetch tool.

---

## 7. Standards and competitor expectations

### 7.1 Google News sitemaps
- **Fact:** A news sitemap should list only articles from the last two days, and a sitemap may hold at most 1,000 `news:news` tags; split it beyond that.
  - Required tags: `news:news`, `news:publication`, `news:name`, `news:language`, `news:publication_date` and `news:title`.
  - `publication_date` is in W3C format and is the original publication time.
  - Publishers should update the existing sitemap rather than create a new one.
- **URL:** https://developers.google.com/search/docs/crawling-indexing/sitemaps/news-sitemap
- **Quote:** "Only include recent URLs for articles that were created in the last two days." / "a sitemap may have up to 1,000 news:news tags." / "Specify the original date and time when the article was first published on your site." / "Update your news sitemap with fresh articles as they're published." / "Don't create a new sitemap with each update."
- **Confidence:** High

### 7.2 Feed polling hints
- **Fact:** RSS 2.0 `<ttl>` gives, in minutes, how long a channel can be cached before refreshing. `skipHours` (GMT hours 0–23) and `skipDays` tell aggregators when they can skip polling. `<cloud>` names an rssCloud push service.
- **URL:** https://www.rssboard.org/rss-specification
- **Quote:** "It's a number of minutes that indicates how long a channel can be cached before refreshing from the source." / "A hint for aggregators telling them which hours they can skip."
- **Confidence:** High

- **Fact:** The RSS 1.0 Syndication module defines three elements:
  - `sy:updatePeriod`: hourly, daily, weekly, monthly or yearly; daily if omitted.
  - `sy:updateFrequency`: a positive integer per period; 1 if omitted.
  - `sy:updateBase`: the base date for the schedule.
- **URL:** https://web.resource.org/rss/1.0/modules/syndication/
- **Quote:** "Acceptable values are: hourly, daily, weekly, monthly, yearly. If omitted, daily is assumed." / "If omitted a value of 1 is assumed."
- **Confidence:** High

### 7.3 WebSub (push)
- **Fact:** WebSub is a W3C Recommendation; the current dated version is 2026-06-02 (REC-websub-20260602), and its predecessors are PubSubHubbub 0.3 and 0.4. Publishers advertise the hub with `Link: <…>; rel="hub"` and `rel="self"`, and subscribers must check Link headers first. The hub POSTs the content payload to the subscriber's callback. `lease_seconds` is a subscriber request that hubs may ignore.
- **URL:** https://www.w3.org/TR/websub/
- **Quote:** "Subscribers MUST check for HTTP Link headers first." / "The HTTP body of the POST request MUST include the payload of the content distribution notification." / "Hubs MAY choose to respect this value or not"
- **Confidence:** High

### 7.4 Conditional GET (RFC 9110)
- **Fact:** `If-None-Match` (ETag) and `If-Modified-Since` make a GET conditional, and a 304 means the content is unchanged. If-None-Match takes precedence: a server must ignore If-Modified-Since when both are present.
- **URL:** https://www.rfc-editor.org/rfc/rfc9110 (§13.1.2, §13.1.3, §15.4.5)
- **Quote:** "The "If-Modified-Since" header field makes a GET or HEAD request method conditional on the selected representation's modification date being more recent than the date provided in the field value. Transfer of the selected representation's data is avoided if that data has not changed." / "A recipient MUST ignore If-Modified-Since if the request contains an If-None-Match header field"
- **Confidence:** High

### 7.5 Competitor products
- **Firecrawl change tracking:** a per-scrape diff primitive. `changeStatus` is one of new, same, changed or removed, and `previousScrapeAt` gives the earlier scrape's time. The diff modes are `git-diff` and `json` (the json mode costs 5 credits per page). A `tag` keeps separate histories, for example hourly and daily. It does not schedule checks itself; the user calls `/scrape` on their own timer. https://docs.firecrawl.dev/features/change-tracking. **High.**
- **Firecrawl monitoring (`/monitor`, announced 2026-05-26):** "Firecrawl monitoring runs recurring checks and notifies you or your agent when something changes or appears." The minimum interval is 5 minutes. The statuses are same, new, changed, removed and error. The webhooks are `monitor.page` and `monitor.check.completed`. https://docs.firecrawl.dev/features/monitoring.md. **High.**
- **Apify schedules:** "Schedules allow you to run your Actors and tasks at specific times." They use cron with an optional seconds field and support time zones and DST. "The minimum interval between runs is 10 seconds"; a run due sooner than that is skipped. https://docs.apify.com/platform/schedules. **High.**
- **Zyte change tracking or monitoring product:** not researched (UNVERIFIED). Zyte's recurring mechanism found here is Scrapy Cloud periodic jobs (§6).

---

## Cross-cutting observations (inference, not quoted)
- **Never-ending loop:** only StormCrawler (a Storm topology), Heritrix with `runWhileEmpty=true`, Crawlee with `keepAlive`, and Scrapy with a `DontCloseSpider` handler keep running when the work runs out. Nutch is round-based. Scrapy Cloud, Apify and Firecrawl get recurrence from an external cron that relaunches jobs.
- **Per-URL next-fetch time:** StormCrawler (`nextFetchDate`), URLFrontier (`refetchable_from_date`, 0 = never) and Nutch (CrawlDatum fetchTime) store a next-fetch time per URL. Heritrix 3 can only do a forced fixed delay (`rescheduleDelaySeconds`) or rely on external re-enqueueing (UKWA). Crawlee and Scrapy have no per-URL revisit; you re-add the URL with a new uniqueKey or `dont_filter`.
- **Adaptive intervals:** StormCrawler and Nutch both decide "changed" by signature, and both treat an HTTP 304 as unchanged.
  - StormCrawler defaults to minutes (min 60, max 20160) with incr = decr = 0.5.
  - Nutch defaults to seconds (min 60, max 365 days, capped by 90 days) with inc 0.4 and dec 0.2, plus sync_delta.
- **CC-NEWS pattern:** a feed or news sitemap is a recurring item with an adaptive interval between 90 minutes and 90 days, starting at 12 h for feeds and 24 h for news sitemaps. An article is fetched once and never refetched. Entries older than 30 days are dropped. Feed and sitemap errors get long but finite retries.
