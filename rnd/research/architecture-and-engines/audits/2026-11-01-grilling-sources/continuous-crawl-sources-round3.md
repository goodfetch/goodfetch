# Continuous crawl: sources, round 3

Researched 2026-10-31. Web primary sources only: WebSearch, WebFetch, and `gh` reads of public repositories. No Exa, nothing paid.

Confidence levels:
- **High**: read directly in the source, either code fetched with `gh api` or a quote the page returned.
- **Medium**: the primary page was read through a summariser, or the claim is a dated primary statement that may have changed since.
- **Low**: secondary source only.

**UNVERIFIED** marks a claim that no primary source confirmed.

Quotes are short excerpts. Where a summariser returned a paraphrase rather than a quote, the entry says so.

---

## 1. WebSub (W3C, formerly PubSubHubbub)

### 1.1 Spec status

| Fact | Source | Quote | Conf. |
|---|---|---|---|
| WebSub became a W3C Recommendation on 23 January 2018. | https://www.w3.org/TR/2018/REC-websub-20180123/ | "W3C Recommendation 23 January 2018" | High |
| The current /TR/ version is dated 02 June 2026. It adds XSS mitigations to Security Considerations. | https://www.w3.org/TR/websub/ | "mitigations related to cross-site scripting (XSS) risk have been added to the Security Considerations section." | Medium. The summariser reported the date; I did not open the dated URL. |

### 1.2 Subscriber flow (all from https://www.w3.org/TR/websub/)

| Step | Quote | Conf. |
|---|---|---|
| Discovery: the publisher sends `Link` headers. | Publisher "SHOULD include at least one Link Header" with rel=hub and "exactly one Link Header" with rel=self. | High |
| Discovery: HTML uses link elements. | "SHOULD use embedded link elements" | High |
| Discovery order. | subscribers "MUST check for HTTP Link headers first." Then the document body: Atom/RSS `<link rel="hub">`/`rel="self"`, or HTML `<link>`. | High |
| `hub.callback` | "The subscriber's callback URL where content distribution notifications should be delivered." | High |
| `hub.mode` | "The literal string "subscribe" or "unsubscribe"" | High |
| `hub.topic` | "The topic URL that the subscriber wishes to subscribe to or unsubscribe from." | High |
| `hub.lease_seconds` | "given as a positive decimal integer". Hubs "MAY choose to respect this value or not." | High |
| `hub.secret` | "A subscriber-provided cryptographically random unique secret string." It "MUST be less than 200 bytes in length." | High |
| Verification of intent | `hub.challenge` is "A hub-generated, random string that MUST be echoed by the subscriber". The subscriber "MUST respond with an HTTP success (2xx) code with a response body equal to the hub.challenge parameter". To refuse it "MUST respond with a 404". | High |
| Lease renewal | "the subscriber MUST re-request the subscription on the hub before hub.lease_seconds seconds has elapsed". "Hubs ... MUST NOT issue perpetual lease durations." | High |
| Content distribution | The hub POSTs the topic's content to the callback. "The X-Hub-Signature header's value MUST be in the form method=signature". Methods: "sha1", "sha256", "sha384", "sha512". The note "most hubs sign with SHA-1, despite its known cryptographic weakness." | High |
| Callback response | "MUST return an HTTP 2xx response code to indicate a success". It "MAY return an HTTP 410" to end the subscription. | High |

### 1.3 Hubs and publishers, 2025-2026

| Fact | Source | Quote | Conf. |
|---|---|---|---|
| Google still runs its hub. The page shows no deprecation notice and declares PubSubHubbub 0.4 (0.3 without permanent subscriptions). | https://pubsubhubbub.appspot.com/ | "this hub is run by Google as a service". Subscribers must refresh "just before `hub.lease_seconds` elapse". | High (page read 2026-10-31) |
| YouTube push notifications use PubSubHubbub through Google's hub. Topic: `https://www.youtube.com/xml/feeds/videos.xml?channel_id=CHANNEL_ID`. Notifications fire when a channel "uploads a video", "updates a video's title" or "updates a video's description". | https://developers.google.com/youtube/v3/guides/push_notifications | "supports push notifications via PubSubHubbub". Page "Last updated 2026-10-15 UTC." | High |
| YouTube quirk: the real feeds advertise no hub. The pushed body is a stub, not the full feed. | https://kevincox.ca/2021/12/16/youtube-websub/ (2021). Corroborated 2025-11-09 in https://github.com/miniflux/v2/issues/639 | Kevin Cox: "YouTube does neither". Miniflux issue: feeds "don't have `<link rel="hub">` nor the `Link` HTTP header, so you need to hard-code the URI of ... Google's PubSubHubbub Hub". | High (two independent sources) |
| Blogger feeds advertise Google's hub. Checked on blog.chromium.org, generator `Blogger` 7.00. | https://blog.chromium.org/feeds/posts/default?max-results=1 | `<link rel='hub' href='http://pubsubhubbub.appspot.com/'/>` | High |
| Medium feeds advertise a Superfeedr hub. | https://medium.com/feed/medium-writers-guide | `<atom:link href="http://medium.superfeedr.com" rel="hub"/>` (no `<ttl>` element) | High |
| Superfeedr is still online: its homepage footer reads "© 2009–2026" and signup is open. Medium bought it in 2016. It was described as mostly dormant and unreliable from January 2020. | https://superfeedr.com/ ; https://www.ctrl.blog/entry/feedburner-2021/ (2021-04-19) | "acquired by Medium in 2016" and "has remained mostly dormant since". "began being unreliable in January 2020" | Medium (the reliability claim is from 2021, secondary) |
| FeedBurner pings hubs but "is stuck on an early draft of the old PuSH standard". | https://www.ctrl.blog/entry/feedburner-2021/ | quote as given | Low/Medium (secondary, 2021) |
| WordPress plugin "WebSub (FKA. PubSubHubbub)" v4.0.1 has 100,000+ active installs. By default it pings pubsubhubbub.appspot.com, pubsubhubbub.superfeedr.com and websubhub.com. It "Adds `<link rel="hub">` and `<link rel="self">` declarations to feeds and HTML". | https://wordpress.org/plugins/pubsubhubbub/ | "100,000+". Page "Last modified: August 21, 2026" | High |
| WordPress.com uses Automattic's PushPress. A FreshRSS changelog entry fixes "`WordPress.com` HTTP duplicates with WebSub [Automattic/pushpress#16]". | FreshRSS CHANGELOG.md (gh) | quote as given | Medium |
| A Miniflux user (2026-06-23) reports a consistent ~5 minute delay for WordPress feeds compared with WebSub, and says Jetpack ships WebSub. | https://github.com/miniflux/v2/issues/639 | "a consistent ~5 minute delay for feeds that previously updated instantly via WebSub" | Low (anecdote) |
| Google recommends WebSub for feeds: "The best way to achieve this is by using WebSub." | https://developers.google.com/search/blog/2014/10/best-practices-for-xml-sitemaps-rssatom (2014-10-16) | quote as given | High (old but primary) |

### 1.4 Do readers subscribe through WebSub?

| Reader | Subscribes? | Evidence | Quote | Conf. |
|---|---|---|---|---|
| **FreshRSS** | Yes. Native, via `p/api/pshb.php`. It verifies `X-Hub-Signature` when a secret is set and stores `lease_end` when `hub_lease_seconds` > 60. | https://freshrss.github.io/FreshRSS/en/users/WebSub.html ; `p/api/pshb.php` (gh) | "FreshRSS supports WebSub natively." It "requires that your FreshRSS instance is routable" with "a public address (read from the `base_url` configuration)". Code comment: "The X-Hub-Signature header has the form `method=hexSignature`" | High |
| FreshRSS default | Default-on only when the instance looks public. The flag is `pubsubhubbub_enabled` in `data/config.php`. | same docs page | "During the initial Web-based setup, support for WebSub is enabled if the server hosting FreshRSS appears to have a public address." | High |
| FreshRSS refresh docs | WebSub is the stated route to sub-15-minute latency. | https://freshrss.github.io/FreshRSS/en/users/09_refreshing_feeds.html | FreshRSS "does not, by design, supports pull refreshes at frequencies higher than once every 15 minutes", and "supports instant push (WebSub)" | High |
| **Miniflux** | No. Issue #176 (2018) was closed and #639 (2020) is still open. In 2018 the maintainer had found few sites using it. | https://github.com/miniflux/v2/issues/176 ; /639 | fguillot, 2018: "I didn't find many websites that implements WebSub." | High |
| **NewsBlur** | Yes. `apps/push` is a "PubSubHubbub subscriber for real-time feed updates". The scheduler multiplies the poll interval by 12 for verified push feeds. | `apps/push/*`, `apps/rss_feeds/models.py` (gh) | `total = total * 12`, logged as "Push feed penalty: ... (x12)" | High |
| **Tiny Tiny RSS** | No longer. Its subscriber UI strings survive only as obsolete `#~` entries. Its *generated* feeds still template a `rel="hub"` link (publisher side). | tt-rss/tt-rss locale `.po` files; `templates/generated_feed.txt` (gh) | `#~ msgid "Resets PubSubHubbub subscription status for push-enabled feeds."` and `<link href="${HUB_URL}" rel="hub"/>` | Medium (deduced from obsolete strings plus a code search with no subscriber hits) |
| **Inoreader** | Yes. When a hub is present it subscribes and falls back to polling every few hours. | https://www.inoreader.com/feed-fetcher | "Inoreader fully supports" WebSub. Paraphrase: subscribes, then polls only every few hours as a fallback. | High |
| **Feedbin** (open source) | Yes. `app/jobs/web_sub/hub.rb` posts `hub.mode`, `hub.verify=async`, `hub.topic` (the feed's self URL), `hub.secret` and `hub.callback`. It refuses hubs on private addresses (SSRF guard). | feedbin/feedbin (gh) | Comment: "the socket refuses any host that is not routable on the public internet." | High |

Design note from FreshRSS and Feedbin: a subscriber needs a publicly reachable callback. A self-hosted crawler behind NAT cannot receive pushes. FreshRSS therefore enables WebSub only when the host looks public, and Feedbin blocks private-network hubs.

---

## 2. Feed polling in feed readers

### 2.1 Miniflux (docs: https://miniflux.app/docs/configuration.html ; code: `gh` miniflux/v2 main)

| Setting / behaviour | Default | Quote | Conf. |
|---|---|---|---|
| `POLLING_FREQUENCY` | 60 min | "Interval for the background job scheduler." "Default is 60 minutes." | High |
| `POLLING_SCHEDULER` | `round_robin` | "`entry_frequency`: The polling interval for each feed is based on the average update frequency over the past week." | High |
| `SCHEDULER_ENTRY_FREQUENCY_MIN_INTERVAL` / `_MAX_INTERVAL` | 5 min / 1440 min | "Default is 5 minutes." / "Default is 1440 minutes (24 hours)." | High |
| `SCHEDULER_ENTRY_FREQUENCY_FACTOR` | 1 | "Factor to increase refresh frequency" | High |
| `SCHEDULER_ROUND_ROBIN_MIN_INTERVAL` / `_MAX_INTERVAL` | 60 / 1440 min | The max "is used when the values of the `Cache-Control` max-age and `Expires` headers are excessively high." | High |
| `BATCH_SIZE`, `POLLING_LIMIT_PER_HOST`, `POLLING_PARSING_ERROR_LIMIT` | 100 / 0 (off) / 3 | as documented | High |
| Algorithm (`internal/model/feed.go`, `ScheduleNextCheck`) | | `interval = (7 * 24 * time.Hour) / time.Duration(weeklyCount*config.Opts.SchedulerEntryFrequencyFactor())`, clamped to min/max. If `weeklyCount <= 0` it uses the max. Then `interval = max(interval, refreshDelay)` with the comment "Use the RSS TTL field, Retry-After, Cache-Control or Expires HTTP headers if defined." The result is capped at the scheduler's max. | High |
| Hints (`internal/reader/handler/handler.go`) | | `refreshDelay := max(feedTTLValue, cacheControlMaxAgeValue, expiresValue)`. So RSS `<ttl>`, `Cache-Control: max-age` and `Expires` act only as floors. | High |
| Retry-After (`fetcher/response_handler.go`) | | Only on 429: `StatusCode == http.StatusTooManyRequests`. Parses delta-seconds or RFC1123. Returns 0 when absent. | High |
| Conditional GET | | `WithETag(originalFeed.EtagHeader).WithLastModified(originalFeed.LastModifiedHeader)`. A 304 means not modified, then the ETag is compared. Comment: "Last-Modified may be updated even if ETag is not ... per RFC9111 sections 3.2 and 4.3.4". | High |

### 2.2 FreshRSS

| Fact | Source | Quote | Conf. |
|---|---|---|---|
| Per-user default TTL is 3600 s. | `config-user.default.php` (gh/raw) | `'ttl_default' => 3600,` | High |
| The global "do not refresh more often than" floor is 20 min; per feed it can go down to 15 min. | https://freshrss.github.io/FreshRSS/en/users/09_refreshing_feeds.html | "The lowest global/default purposely cannot be set faster than every 20 minutes". "you can go down to 15min". | High |
| Recommended cron: `13,43` or `*/20`. Running it more often is pointless. | https://freshrss.github.io/FreshRSS/en/admins/08_FeedUpdates.html | "doesn't make sense to trigger it much more frequently than that" | High |
| Honours `Cache-Control: max-age` and `Expires` (since 1.25.0, 2024-12-23). | CHANGELOG.md (gh) | "Better HTTP compliance with support for HTTP response headers `Cache-Control: max-age` and `Expires` [#6812]" | High |
| Obeys `Retry-After` on 429 and 503 (since 1.27.0, 2025-08-18). Domain-wide state lives in `data/Retry-After/`; fixed again in 1.30.1 (2026-10-05). | CHANGELOG.md ; `data/Retry-After/README.md` (gh) | "Implement support for HTTP `429 Too Many Requests` and `503 Service Unavailable`, obey `Retry-After` [#7760]". "The `Retry-After` value is added to current time and stored in the `*.txt` file modification time." | High |
| Sends conditional requests. A regression was fixed in 1.26.1. | CHANGELOG.md | "Fix regression with cURL HTTP headers breaking conditional HTTP requests [#7403]" | High |
| Per-feed TTL is exported in OPML. | CHANGELOG.md | "OPML: include each feed’s refresh interval (TTL) in export/import [#8982]" | High |
| Whether FreshRSS honours the RSS `<ttl>` element. | none found | | **UNVERIFIED** |

### 2.3 NewsBlur (`apps/rss_feeds/models.py`, `get_next_scheduled_update`, gh master)

| Fact | Quote | Conf. |
|---|---|---|
| The interval depends on stories per day (`spd = stories_last_month / 30.0`) and weighted subscribers. Premium subscribers count 1; others count 1/10. | "Weighted subscriber calculation: premium users count fully, regular users count as 1/10" | High |
| Tiers: spd ≥ 1 gives 6 min (≥10 subs), 15 min (>1) or 45 min. 0 < spd < 1 gives `60 - spd*60` or `360 - spd*360`. spd = 0 gives 6 h, 12 h or 24 h, multiplied by the months since the last story. | the `decay_reason` strings, e.g. "High activity: >=1 story/day, >=10 weighted subs" | High |
| Caps: 4 h with ≥1 weighted subscriber, 48 h otherwise. Push feeds get ×12. Feeds with notifications get at most 30 min. | "Premium cap ... (4 hour max ...)". "Free cap ... (48 hour max)". | High |
| Conditional GET. 429 handling defers to Retry-After. | `utils/feed_fetcher.py`: `headers["If-None-Match"] = etag`, `headers["If-Modified-Since"] = modified_header`, "Handle 429 rate limiting specially - don't retry immediately" | High |

### 2.4 Inoreader and Unread (hosted readers)

| Fact | Source | Quote | Conf. |
|---|---|---|---|
| Inoreader polls an active feed every 30 min to a few hours. A feed with few subscribers is polled "at most once an hour". Boosted feeds get 10 min. Inactive feeds slow to daily, then weekly. Conditional requests are supported. | https://www.inoreader.com/feed-fetcher | "An active feed is usually checked every 30 minutes to a few hours." "Yes, Inoreader Fetcher supports conditional HTTP requests." | High |
| Unread Cloud polls every 5–60 min. After a 429 it slows to once every 4 h. It sends both validators. | https://www.goldenhillsoftware.com/2024/08/feed-polling-for-unread-cloud/ (2024-08-10) | "Unread Cloud polling intervals range from every 5 minutes to every 60 minutes". It "uses “If-Modified-Since” and “If-None-Match” headers". | High |

---

## 3. Change-rate estimation for revisits

### 3.1 Cho & Garcia-Molina, "Estimating frequency of change", ACM TOIT 3(3):256–290, 2003

I could not retrieve the primary text: ACM returns 403 and oak.cs.ucla.edu refused the connection. The estimator below is quoted from two Google papers that reproduce it.

| Fact | Source | Quote | Conf. |
|---|---|---|---|
| Regular access, only "changed / not changed" observed, n accesses at interval C. Estimator: **r̂ = C/Δ = −log((Σ(1−z) + 0.5)/(n + 0.5))**, where Σ(1−z) is the count of accesses with no change detected (n − X). Rate: λ̂ = r̂/C. | Grimes & Ford, "Estimation of Web Page Change Rates" (Google, JSM 2008 draft), https://storage.googleapis.com/gweb-research2023-media/pubtools/pdf/34428.pdf | "ˆri = ∆i/C = −log((∑j(1−zij) + 0.5)/(n + 0.5))" (pypdf extraction, layout normalised) "where n is the number of intervals of length C observed" | High (secondary reproduction by Google authors) |
| The same estimator in Δ form. It has much lower bias than the naive X/T, especially when C/Δ ≈ 0.5–2. | Grimes & O'Brien, "Microscale Evolution of Web Pages", WWW 2008 (Google), https://storage.googleapis.com/gweb-research2023-media/pubtools/pdf/34427.pdf | "reduce the asymptotic bias of the simple estimator by subtracting off the expected bias and making a small modification to remove singularities". "significantly better bias, even for small (N <50) observations" | High |
| Irregular access MLE: solve Σ_l t_c(l)/(e^{λ t_c(l)} − 1) = Σ_k t_u(k), where t_c are intervals with a change and t_u intervals without. Edge cases: if a page never changed, use the sum of all intervals; if it always changed, use the minimum interval. | Grimes & Ford (34428) | "if the page has never changed, use the sum of all time intervals sampled so far, and if the page has always changed, use the minimum interval sampled so far." | High |
| Google practice for new URLs: a prior from the corpus-wide empirical change-rate distribution, implemented as two fake intervals (one changed, one unchanged) per URL. | Grimes & Ford (34428), §4.4 | "two intervals are added to the data for every url: one ”changed” interval and one ”un-changed” interval." | High |
| Change detection in Grimes & O'Brien: simhash, with ≥6 differing bits counting as a change. Changes cluster in local daytime and on weekdays. Nearly 20% of fast pages fit an hourly regular pattern better than Poisson. | 34427 | "versions of a page with 6 or more bits different in their simhashes to be changed". "(nearly 20%) of pages that are more consistent with a 1-hour regular change pattern than with a Poisson process" | High |
| Naive estimator ˆλ = Σz / Σt is biased under censoring (only one change seen per interval). | 34428 §3.2 | "the estimates are persistently biased with respect to the true value" | High |

### 3.2 Cho & Garcia-Molina, "Synchronizing a database to improve freshness", SIGMOD 2000: 117–128

Read from the 1999 tech-report version hosted at KTH: https://www.kth.se/social/files/554f1d5bf27654514fd00393/synchronizing-a-database-to-improve-freshness.pdf

| Fact | Quote | Conf. |
|---|---|---|
| Uniform allocation (same revisit rate for every page) always beats proportional allocation (rate proportional to change rate), proved for any distribution (Appendix D). | "The uniform policy is always better than the proportional policy!" "we prove that the uniform policy is always better than the proportional policy under any distribution." | High |
| The optimal policy penalises pages that change too often. At low budgets it gives up on them entirely. At higher budgets the optimum lies between uniform and proportional. | "To improve freshness, we should penalize the elements that change too often." "it is better to give up on the element that changes too often" | High |
| The fixed-order (same order every cycle) synchronization-order policy is best. | "the ﬁxed-order policy is the best synchronization-order policy" | High |
| On real data, the optimal policy raises freshness from 0.12 to 0.62 over proportional. The proportional policy's age is 100× the optimum. | "the freshness increases from 0.12 to 0.62 (500% increase!)". "The age of the proportional policy is 100 times worse than that of the optimal policy!" | High |
| For average freshness, the optimal policy ignores pages that change too often. For average age, revisit frequency rises monotonically and sub-linearly with change rate. | https://en.wikipedia.org/wiki/Web_crawler (cites Cho & Garcia-Molina TODS 2003) | "To improve freshness, the crawler should penalize the elements that change too often." | Medium (Wikipedia) |
| Later work: Avrachenkov, Patil & Thoppe give online change-rate estimators that need only changed/not-changed bits, with proven convergence (VALUETOOLS 2020; extended in Performance Evaluation). | https://arxiv.org/abs/2004.02167 ; https://arxiv.org/abs/2009.08142 | "two novel schemes for online estimation of page change rates" | High |

### 3.3 Open-source crawlers and revisit scheduling

| Crawler | Mechanism | Source | Quote | Conf. |
|---|---|---|---|---|
| **Apache Nutch** `AdaptiveFetchSchedule` | Multiplicative: `inc_rate` 0.4, `dec_rate` 0.2, min 60 s, max 31,536,000 s, `sync_delta` true with rate 0.3. Default interval 2,592,000 s (30 days). | `conf/nutch-default.xml` (gh) | `<name>db.fetch.schedule.adaptive.inc_rate</name><value>0.4</value>` | High |
| **Nutch** `MimeAdaptiveFetchSchedule` | The same algorithm with INC/DEC rates per MIME type, from `adaptive-mimetypes.txt`. Not a statistical change-rate estimator. | `src/java/org/apache/nutch/crawl/MimeAdaptiveFetchSchedule.java` (gh) | "allows for more flexible configuration of DEC and INC factors for various MIME-types." "It's not very common for MIME-types other than text/html to change frequently." | High |
| **Heritrix 1.x** `AdaptiveRevisitFrontier` + `WaitEvaluator` (by Kristinn Sigurdsson) | Multiplicative: changed content divides the wait by 1.5, unchanged multiplies it by 1.5. Initial 1 day, min 1 h, max 4 weeks. `ChangeEvaluator` compares content digests. | https://archive-crawler.sourceforge.net/xref/org/archive/crawler/postprocessor/WaitEvaluator.html | "A processor that determines when a URI should be revisited next." | High |
| **Heritrix 3** | The default frontier gained no adaptive revisit. Continuous-recrawl design notes plan only a "fixed-revisit interval as test" (page last edited 2018-07-04). | https://github.com/internetarchive/heritrix3/wiki/Continuous-Recrawling-Phase-B-Design-Notes | "expand core capabilities of default Frontier so that it can do revisits" | Medium (design notes, not code) |
| **Frontera** revisiting backend | Fixed interval, `SQLALCHEMYBACKEND_REVISIT_INTERVAL` (default 1 day), no prioritisation. | https://frontera.readthedocs.io/en/master/topics/frontier-backends.html | "every new document will be scheduled for recrawling after fixed interval". "has no prioritization" | High |
| **BUbiNG** | No revisits. | https://ar5iv.labs.arxiv.org/html/1601.06919 | "Being an archival crawler, it does not perform any refresh of the visited pages." | High |
| **Miniflux** entry_frequency | Rate-based, not Poisson: interval = week / (entries per week × factor). Section 2.1 has the details. | (section 2.1) | | High |

No open-source crawler I checked implements the Cho–Garcia-Molina estimator or the Grimes–Ford prior. StormCrawler's `AdaptiveScheduler` was covered in earlier rounds and was not re-checked here. A wider search for such an implementation would be needed to state that none exists: **UNVERIFIED**.

---

## 4. Sitemap hints

| Fact | Source | Quote | Conf. |
|---|---|---|---|
| Google ignores `<priority>` and `<changefreq>`. | https://developers.google.com/search/docs/crawling-indexing/sitemaps/build-sitemap (last updated 2026-07-08) | "Google ignores `<priority>` and `<changefreq>` values." | High |
| Google uses `<lastmod>` only when it is consistently and verifiably accurate, and it should mean a significant change. | same | "Google uses the `<lastmod>` value if it's consistently and verifiably" accurate (the sentence is cut at the quote limit) | High |
| `lastmod` is a crawl-scheduling signal for already-known URLs. Google ended sitemap ping. | https://developers.google.com/search/blog/2023/06/sitemaps-lastmod-ping (Gary Illyes, 2023-06-26) | "we're using it as a signal for scheduling crawls to URLs that we previously discovered". "it needs to consistently match reality". "Google still doesn't use the `changefreq` or `priority` elements at all." | High |
| Google downloads feeds more often than sitemaps. Feeds should carry all updates since Google's last fetch. | https://developers.google.com/search/blog/2014/10/best-practices-for-xml-sitemaps-rssatom (2014-10-16) | "XML sitemaps are downloaded less frequently than RSS/Atom feeds." | High (old) |
| News sitemaps: list only articles from the last two days, up to 1,000 `news:news` tags. Use the original publication date. | https://developers.google.com/search/docs/crawling-indexing/sitemaps/news-sitemap (last updated 2025-12-10) | "Only include recent URLs for articles that were created in the last two days." "a sitemap may have up to 1,000 `news:news` tags." | High |
| Bing rebuilt its crawl scheduling around `lastmod`. Most sitemaps wrongly use the generation date. Bing "largely disregards" changefreq and priority. | https://blogs.bing.com/webmaster/february-2023/The-Importance-of-Setting-the-lastmod-Tag-in-Your-Sitemap (Fabrice Canel, 2023-02-01) | "revamping our crawl scheduling stack to better utilize the information provided by the "lastmod" tag". "the date on most XML sitemaps was set to the date of generation of the sitemap". "Bing largely disregards these fields" | High |

---

## 5. Presets and profiles in crawlers

| Tool | What exists | Form | Source | Quote | Conf. |
|---|---|---|---|---|---|
| **Heritrix 3** | *Profiles*: non-launchable job templates (`profile-*` files) copied into a new job. *Sheets*: per-domain/SURT-prefix override bundles, applied by `SheetOverlaysManager` + `SurtPrefixesSheetAssociation`. | Template (copy) **and** overlay (per-scope overrides) | https://heritrix.readthedocs.io/en/latest/configuring-jobs.html | A profile is "a non-launchable job template". Sheets "provide the ability to replace default settings on a per domain basis." | High |
| **StormCrawler** | Maven archetypes: the base `stormcrawler-archetype`, plus `external/opensearch/archetype` and `external/solr/archetype`. Each generates a POM, `crawler-conf.yaml`, `crawler.flux` and a topology class. Module config files such as `opensearch-conf.yaml` sit beside `crawler-conf.yaml`. | Project template | https://github.com/apache/stormcrawler ; repo tree (gh) | generates "the default resource files, a default CrawlTopology class and a configuration file" | High (archetype list from repo tree) |
| **Crawlee** | `npx crawlee create` with templates: getting-started-{js,ts}, cheerio-{js,ts}, playwright-{js,ts}, puppeteer-{js,ts}, camoufox-ts, empty-{js,ts}. | Project template (scaffold) | https://crawlee.dev/js/docs/quick-start ; `apify/crawlee` `packages/templates/templates` (gh) | "The CLI will install all the necessary dependencies and add boilerplate code" | High |
| **Scrapy** | `startproject` (project template, overridable via `TEMPLATES_DIR`). `genspider -t` with `basic`, `crawl`, `csvfeed`, `xmlfeed`. | Code template | https://docs.scrapy.org/en/latest/topics/commands.html | "Your templates replace the built-in ones" | High |
| **Browsertrix Crawler** | *Profiles* are saved browser state, not config presets: "only (temporary) session cookies", stored as `profile.tar.gz`. *Behaviors* are named toggles: autoscroll, autoplay, autofetch, autoclick and siteSpecific; "All behaviors except Autoclick are enabled by default". *Scope* is a named enum: page, page-spa, prefix (default), host, domain, any, custom. | Named enums/toggles plus a state artifact | https://crawler.docs.browsertrix.com/user-guide/browser-profiles/ ; /behaviors/ ; /crawl-scope/ | as given | High |
| **Firecrawl** | No presets. It has named modes per parameter: `sitemap: include/skip/only` (default include); `prompt` ("Natural language prompt to generate crawl options", explicit params override); `changeTracking` (statuses new/same/changed/removed, modes git-diff/json, `tag` for separate histories); scheduled "monitoring" down to 5 min. | Per-parameter enums; an LLM-derived option set | https://docs.firecrawl.dev/features/crawl ; /features/change-tracking | "Change tracking compares the current content of a page against the last time you scraped it." | High |

Summary: no crawler I checked ships named use-case presets such as "news" or "archive". There are two patterns:
- **Templates.** Scrapy, Crawlee, StormCrawler archetypes and Heritrix profiles copy a starting configuration or code once.
- **Overlays.** Heritrix sheets and StormCrawler's layered YAML apply overrides on top of defaults.

Heritrix sheets are the only per-scope overlay found.

---

## 6. Conditional GET for feeds in practice

| Fact | Source | Quote | Conf. |
|---|---|---|---|
| Charles Miller (2002-10-21): store both validators, echo them back exactly, and do both. | https://fishbowl.pastiche.org/2002/10/21/http_conditional_get_for_rss_hackers | "you really have to do both to make sure you're satisfying everybody". Send back "exactly the same date the server sent you". It "would reduce 90% of those significant 24,000 byte queries into really trivial 200 byte queries." | High |
| Rachel Kroll ("feed reader best practices", rachelbythebay.com/fs/help.html, 2024): at most once an hour with conditional requests; at most once per 24 h if the reader cannot do conditional requests. Use conditional GET, not HEAD. | Quoted via https://www.earth.org.uk/bibliography/kroll2024practices.html. rachelbythebay.com refused automated fetches. | "is no more than once per hour for conditional requests". "should poll at most once per 24 hour period". "There's no reason to do a HEAD when you can do a conditional GET" | Medium (primary text via a bibliography quote) |
| Further rules from the same help page, not confirmed: send `If-Modified-Since` only with the server's own `Last-Modified`, never the Atom `<updated>` value or your own poll time; make the first request unconditional; keep validators across upgrades; no parallel requests to one host; polls that are too fast get 429. | search-result summary of https://rachelbythebay.com/fs/help.html and /w/feed/ | n/a | **UNVERIFIED** (primary not fetched) |
| NetNewsWire bug (2024-08-03) found by Rachel's test server: changed validators were not saved when content was unchanged. | https://inessential.com/2024/08/03/netnewswire_and_conditional_get_issues.html | "NetNewsWire is not picking up and saving the changed Last-Modified and Etag headers." "many servers unfortunately don't support conditional GET." | High |
| Measurement: about half of tested feeds sent ETags (2012, popular and commercial sources; sample size not stated). | https://softwareas.com/more-rss-client-optimizations-preventing-re-fetch/ (Michael Mahemoff, 2012-03-07) | "about half of the feeds I've tested — mostly from fairly popular sources, many of them commercial — include ETags." | Medium (small, old) |
| Measurement: Podnews tested roughly the top 100 podcast hosts (2024-11-11). A bibliographer's estimate: about 14% support none of gzip, br, Last-Modified or ETag, and about 9% support all. | https://podnews.net/article/rss-tests ; estimate in https://www.earth.org.uk/bibliography/podnews2024testing.html | "the most popular 100 hosts or so". "about 14%?" | Low/Medium (the percentages are a third party's tally) |
| Server-side view (Earth Notes, updated 2026-10-22): in one 24 h sample (to 2024-05-08), 104 of 1,015 feed requests were 304s. Many podcast clients poll unconditionally. Spotify polls about every 7 min. Advice: treat `Cache-Control: max-age` and `Retry-After` as "do not poll again before" times. | https://www.earth.org.uk/RSS-efficiency.html (Damon Hart-Davis) | "do NOT retry immediately/faster/repeatedly!". "When asked to slow down with 429, polling *faster* is bad." | Medium (one site's logs) |
| No large-scale measurement of the share of feeds that support ETag or Last-Modified was found. | n/a | | **UNVERIFIED** (absence) |

---

## Gaps and follow-ups

1. Cho & Garcia-Molina 2003: the primary PDF was unreachable. The estimator comes from Google's reproductions.
2. Whether FreshRSS honours RSS `<ttl>`.
3. Rachel Kroll's primary pages.
4. A large-scale survey of feed validator support.
5. The current reliability of Superfeedr and of Google's hub; both are only known to be online.
