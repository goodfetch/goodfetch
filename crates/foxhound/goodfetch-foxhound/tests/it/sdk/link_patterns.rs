//! Regular expressions in crawl link patterns in Rust (ADRs 0093, 0117 and
//! 0120; issue #3707), on the linked Foxhound engine against the Proving
//! ground: `LinkPattern::regex` in `crawl.scope.include`, `crawl.scope.exclude`,
//! `crawl.path_budgets`, `Seed::sitemap`, and `ctx.enqueue_links`' `include`
//! and `exclude` admits and refuses the exact same URLs as equivalent globs;
//! look-around and back-references fail start (crawl-wide) or the
//! `enqueue_links` call with `pattern_unsupported` naming the construct.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "handlers record observed URLs and answers on the test side"
)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use goodfetch_foxhound::settings::{Settings, crawl, politeness, tls};
use goodfetch_foxhound::{
    Crawl, CrawlContext, Enqueued, EnqueuedLink, Error, ErrorCode, Foxhound, LinkPattern,
    NotAddedReason, PathBudget, Seed,
};
use goodfetch_protocol::page::{PatternConstruct, PatternUnsupportedDetails};
use goodfetch_protocol::run::{Completeness, Lifecycle};
use goodfetch_test_support::{ProvingGround, TestEnv, real_time_runtime};

use super::crawl::site_settings;

const SCOPE_SEED: u64 = 840;
const FACETS_SEED: u64 = 847;
const LINKS_SEED: u64 = 863;
const SITEMAP_SEED: u64 = 903;

fn fast_options(env: &TestEnv, site: &ProvingGround) -> goodfetch_foxhound::ConnectOptions {
    super::options(env).settings(
        site_settings(site)
            .set(politeness::domain::CONCURRENCY, 8)
            .set(politeness::domain::DELAY, Duration::ZERO)
            .set(
                tls::ACCEPT_INVALID_CERTS,
                std::collections::BTreeMap::from([("scope.test".to_owned(), None)]),
            ),
    )
}

fn assert_pattern_unsupported(error: &Error, expected: PatternConstruct) {
    assert_eq!(error.code(), ErrorCode::PATTERN_UNSUPPORTED, "{error}");
    let details: PatternUnsupportedDetails = error
        .details()
        .expect("invariant: pattern_unsupported carries PatternUnsupportedDetails");
    assert_eq!(details.construct, expected, "{details:?}");
}

fn enqueue_kind(answer: &Enqueued) -> &'static str {
    match answer {
        Enqueued::Added { .. } => "added",
        Enqueued::NotAdded { reason, .. } => match reason {
            NotAddedReason::OutOfScope => "out_of_scope",
            NotAddedReason::PathBudget => "path_budget",
            NotAddedReason::Duplicate => "duplicate",
            _ => "other",
        },
    }
}

/// A regular expression in `crawl.scope.include` and `crawl.scope.exclude`
/// admits and refuses the same URLs on `scope.test` as globs of the same
/// reach.
///
/// Covers: setting:crawl.scope.include, setting:crawl.scope.exclude
#[test]
fn regex_scope_include_and_exclude_match_glob_reach_in_rust_sdk() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SCOPE_SEED).unwrap();
    let base = |host: &str, path: &str| site.url(host, path);

    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(fast_options(&env, &site)).await.unwrap();

        let probe_urls = vec![
            base("scope.test", "/about"),
            base("www.scope.test", "/news"),
            base("shop.scope.test", "/cart"),
            base("elsewhere.test", "/offsite"),
        ];

        let run_case = |settings: Settings| {
            let foxhound = foxhound.clone();
            let probe_urls = probe_urls.clone();
            let seed_url = base("scope.test", "/");
            async move {
                let answers: Arc<Mutex<Vec<&'static str>>> = Arc::default();
                let answers_h = Arc::clone(&answers);
                let mut crawl = Crawl::new();
                let root = crawl.label::<()>("root").unwrap();
                let page = crawl.label::<()>("page").unwrap();
                let page_h = page.clone();
                crawl
                    .handle(&root, move |ctx: CrawlContext<()>| {
                        let answers = Arc::clone(&answers_h);
                        let page = page_h.clone();
                        let urls = probe_urls.clone();
                        async move {
                            for url in urls {
                                let ans = ctx.enqueue(&url, &page, ()).await?;
                                answers.lock().unwrap().push(enqueue_kind(&ans));
                            }
                            Ok(())
                        }
                    })
                    .unwrap();
                crawl
                    .handle(&page, |_ctx: CrawlContext<()>| async { Ok(()) })
                    .unwrap();
                let run = foxhound
                    .start_crawl(&crawl, [Seed::new(seed_url, &root, ())])
                    .settings(settings)
                    .await
                    .unwrap();
                let report = crawl.serve(&run).await.unwrap();
                assert_eq!(report.report.lifecycle, Lifecycle::Finished);
                answers.lock().unwrap().clone()
            }
        };

        let glob_include = run_case(Settings::new().set(
            crawl::scope::INCLUDE,
            vec![
                LinkPattern::glob("**/about"),
                LinkPattern::glob("**/offsite"),
            ],
        ))
        .await;
        let regex_include = run_case(Settings::new().set(
            crawl::scope::INCLUDE,
            vec![
                LinkPattern::regex("/about$"),
                LinkPattern::regex("/offsite$"),
            ],
        ))
        .await;
        assert_eq!(
            regex_include,
            vec!["added", "out_of_scope", "out_of_scope", "out_of_scope"]
        );
        assert_eq!(regex_include, glob_include);

        let glob_exclude = run_case(
            Settings::new().set(crawl::scope::EXCLUDE, vec![LinkPattern::glob("**/about")]),
        )
        .await;
        let regex_exclude = run_case(
            Settings::new().set(crawl::scope::EXCLUDE, vec![LinkPattern::regex("/about$")]),
        )
        .await;
        assert_eq!(
            regex_exclude,
            vec!["out_of_scope", "added", "out_of_scope", "out_of_scope"]
        );
        assert_eq!(regex_exclude, glob_exclude);

        foxhound.close().await.unwrap();
    });
}

/// A regular expression in `crawl.path_budgets` admits and refuses the same
/// listings and products on `facets.test` as the equivalent globs.
///
/// Covers: setting:crawl.path_budgets
#[test]
fn regex_path_budgets_match_glob_reach_in_rust_sdk() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, FACETS_SEED).unwrap();
    let shop_url = site.url("facets.test", "/shop");

    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(fast_options(&env, &site)).await.unwrap();

        let run_shop = |budgets: Vec<PathBudget>| {
            let foxhound = foxhound.clone();
            let shop_url = shop_url.clone();
            async move {
                let listings: Arc<Mutex<usize>> = Arc::default();
                let products: Arc<Mutex<usize>> = Arc::default();
                let listings_h = Arc::clone(&listings);
                let products_h = Arc::clone(&products);
                let mut crawl = Crawl::new();
                let page = crawl.label::<()>("page").unwrap();
                let page_h = page.clone();
                crawl
                    .handle(&page, move |ctx: CrawlContext<()>| {
                        let listings = Arc::clone(&listings_h);
                        let products = Arc::clone(&products_h);
                        let page = page_h.clone();
                        async move {
                            if ctx.url().contains("/shop?") {
                                *listings.lock().unwrap() += 1;
                            } else if ctx.url().contains("/products/") {
                                *products.lock().unwrap() += 1;
                            }
                            let links = ctx.page()?.locator("a[href]");
                            let _ = ctx.enqueue_links(&links, &page, ()).await?;
                            Ok(())
                        }
                    })
                    .unwrap();
                let run = foxhound
                    .start_crawl(&crawl, [Seed::new(shop_url, &page, ())])
                    .settings(Settings::new().set(crawl::PATH_BUDGETS, budgets))
                    .await
                    .unwrap();
                let report = crawl.serve(&run).await.unwrap();
                assert_eq!(report.report.lifecycle, Lifecycle::Finished);
                (
                    *listings.lock().unwrap(),
                    *products.lock().unwrap(),
                    report.report.completeness,
                    report
                        .report
                        .completeness_reasons
                        .iter()
                        .map(|r| r.code.clone())
                        .collect::<Vec<_>>(),
                )
            }
        };

        let glob_result = run_shop(vec![
            PathBudget {
                pattern: LinkPattern::glob("/shop?*"),
                max_requests: 5,
            },
            PathBudget {
                pattern: LinkPattern::glob("/shop**"),
                max_requests: 1,
            },
        ])
        .await;
        let regex_result = run_shop(vec![
            PathBudget {
                pattern: LinkPattern::regex(r"^/shop\?"),
                max_requests: 5,
            },
            PathBudget {
                pattern: LinkPattern::regex(r"^/shop"),
                max_requests: 1,
            },
        ])
        .await;

        assert_eq!(
            regex_result,
            (
                5,
                24,
                Completeness::Incomplete,
                vec!["crawl.path_budgets".to_owned()]
            )
        );
        assert_eq!(regex_result, glob_result);

        foxhound.close().await.unwrap();
    });
}

/// A regular expression in `Seed::sitemap` rules and in `ctx.enqueue_links`'
/// `include` / `exclude` admits and refuses the same URLs as globs of the
/// same reach on the Proving ground.
///
/// Covers: operation:crawl.start, operation:crawl_request.enqueue_links
#[test]
fn regex_sitemap_rules_and_enqueue_links_match_glob_reach_in_rust_sdk() {
    let env = TestEnv::new();
    let sitemap_site = ProvingGround::start(&env, SITEMAP_SEED).unwrap();
    let links_site = ProvingGround::start(&env, LINKS_SEED).unwrap();

    real_time_runtime().block_on(async {
        // Sitemap rules: glob vs regex.
        let foxhound = Foxhound::connect(fast_options(&env, &sitemap_site))
            .await
            .unwrap();
        let index_url = sitemap_site.url("sitemap-seed.test", "/sitemap-index.xml");
        let run_sitemap = |use_regex: bool| {
            let foxhound = foxhound.clone();
            let index_url = index_url.clone();
            async move {
                let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
                let mut crawl = Crawl::new();
                let book = crawl.label::<()>("book").unwrap();
                let shelf = crawl.label::<()>("shelf").unwrap();
                let author = crawl.label::<()>("author").unwrap();
                for label in [&book, &shelf, &author] {
                    let seen_h = Arc::clone(&seen);
                    crawl
                        .handle(label, move |ctx: CrawlContext<()>| {
                            let seen = Arc::clone(&seen_h);
                            async move {
                                seen.lock()
                                    .unwrap()
                                    .push((ctx.label().to_owned(), ctx.url().to_owned()));
                                Ok(())
                            }
                        })
                        .unwrap();
                }
                let sitemap_seed = if use_regex {
                    Seed::sitemap(
                        index_url,
                        [
                            (LinkPattern::regex(r"/books/[^/]+$"), &book),
                            (LinkPattern::regex(r"/books/"), &shelf),
                            (LinkPattern::regex(r"/authors/[^/]+$"), &author),
                        ],
                    )
                } else {
                    Seed::sitemap(
                        index_url,
                        [
                            (LinkPattern::glob("**/books/*"), &book),
                            (LinkPattern::glob("**/books/**"), &shelf),
                            (LinkPattern::glob("**/authors/*"), &author),
                        ],
                    )
                };
                let run = foxhound.start_crawl(&crawl, [sitemap_seed]).await.unwrap();
                let report = crawl.serve(&run).await.unwrap();
                assert_eq!(report.report.lifecycle, Lifecycle::Finished);
                let mut out = seen.lock().unwrap().clone();
                out.sort();
                out
            }
        };
        let glob_sitemap = run_sitemap(false).await;
        let regex_sitemap = run_sitemap(true).await;
        assert_eq!(regex_sitemap.len(), 5);
        assert_eq!(regex_sitemap, glob_sitemap);
        foxhound.close().await.unwrap();

        // enqueue_links include/exclude: glob vs regex.
        let foxhound = Foxhound::connect(fast_options(&env, &links_site))
            .await
            .unwrap();
        let answers_url = links_site.url("links.test", "/answers/");
        let run_links = |include: LinkPattern, exclude: LinkPattern| {
            let foxhound = foxhound.clone();
            let answers_url = answers_url.clone();
            async move {
                let added_urls: Arc<Mutex<Vec<String>>> = Arc::default();
                let added_h = Arc::clone(&added_urls);
                let mut crawl = Crawl::new();
                let index = crawl.label::<()>("index").unwrap();
                let page = crawl.label::<()>("page").unwrap();
                let page_h = page.clone();
                crawl
                    .handle(&index, move |ctx: CrawlContext<()>| {
                        let added = Arc::clone(&added_h);
                        let page = page_h.clone();
                        let include = include.clone();
                        let exclude = exclude.clone();
                        async move {
                            let links = ctx.page()?.locator("ul.links a");
                            let res = ctx
                                .enqueue_links(&links, &page, ())
                                .include([include])
                                .exclude([exclude])
                                .await?;
                            for entry in res.links {
                                if let EnqueuedLink::Added { url, .. } = entry {
                                    added.lock().unwrap().push(url);
                                }
                            }
                            Ok(())
                        }
                    })
                    .unwrap();
                crawl
                    .handle(&page, |_ctx: CrawlContext<()>| async { Ok(()) })
                    .unwrap();
                let run = foxhound
                    .start_crawl(&crawl, [Seed::new(answers_url, &index, ())])
                    .await
                    .unwrap();
                let report = crawl.serve(&run).await.unwrap();
                assert_eq!(report.report.lifecycle, Lifecycle::Finished);
                added_urls.lock().unwrap().clone()
            }
        };
        let glob_links = run_links(
            LinkPattern::glob("**/answers/*"),
            LinkPattern::glob("**/answers/2"),
        )
        .await;
        let regex_links = run_links(
            LinkPattern::regex(r"/answers/\d+"),
            LinkPattern::regex(r"/answers/2$"),
        )
        .await;
        assert_eq!(
            regex_links,
            vec![
                links_site.url("links.test", "/answers/1"),
                links_site.url("links.test", "/answers/3"),
            ]
        );
        assert_eq!(regex_links, glob_links);
        foxhound.close().await.unwrap();
    });
}

/// Look-around and back-references fail `start_crawl` on crawl-wide patterns
/// (`crawl.scope.include`, `crawl.scope.exclude`, `crawl.path_budgets`,
/// `Seed::sitemap`) and fail `ctx.enqueue_links` with `pattern_unsupported`
/// naming the construct.
///
/// Covers: setting:crawl.scope.include, setting:crawl.scope.exclude, setting:crawl.path_budgets, error:pattern_unsupported
#[test]
fn lookaround_and_backreference_fail_start_and_enqueue_links_in_rust_sdk() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, LINKS_SEED).unwrap();

    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(fast_options(&env, &site)).await.unwrap();
        let mut crawl = Crawl::new();
        let index = crawl.label::<()>("index").unwrap();
        let page = crawl.label::<()>("page").unwrap();
        let page_h = page.clone();
        let enqueue_errors: Arc<Mutex<Vec<Error>>> = Arc::default();
        let errors_h = Arc::clone(&enqueue_errors);
        crawl
            .handle(&index, move |ctx: CrawlContext<()>| {
                let page = page_h.clone();
                let errors = Arc::clone(&errors_h);
                async move {
                    let links = ctx.page()?.locator("ul.links a");
                    let err_la = ctx
                        .enqueue_links(&links, &page, ())
                        .include([LinkPattern::regex(r"/answers/(?=\d+)")])
                        .await
                        .unwrap_err();
                    let err_br = ctx
                        .enqueue_links(&links, &page, ())
                        .exclude([LinkPattern::regex(r"/answers/(\d)\1")])
                        .await
                        .unwrap_err();
                    let mut guard = errors.lock().unwrap();
                    guard.push(err_la);
                    guard.push(err_br);
                    Ok(())
                }
            })
            .unwrap();
        crawl
            .handle(&page, |_ctx: CrawlContext<()>| async { Ok(()) })
            .unwrap();

        let seed_url = site.url("links.test", "/answers/");

        // Crawl-wide patterns fail `start_crawl`.
        let err = foxhound
            .start_crawl(&crawl, [Seed::new(&seed_url, &index, ())])
            .settings(Settings::new().set(
                crawl::scope::INCLUDE,
                vec![LinkPattern::regex(r"/answers/(?=\d+)")],
            ))
            .await
            .unwrap_err();
        assert_pattern_unsupported(&err, PatternConstruct::LookAround);

        let err = foxhound
            .start_crawl(&crawl, [Seed::new(&seed_url, &index, ())])
            .settings(Settings::new().set(
                crawl::scope::EXCLUDE,
                vec![LinkPattern::regex(r"/answers/(\d)\1")],
            ))
            .await
            .unwrap_err();
        assert_pattern_unsupported(&err, PatternConstruct::Backreference);

        let err = foxhound
            .start_crawl(&crawl, [Seed::new(&seed_url, &index, ())])
            .settings(Settings::new().set(
                crawl::PATH_BUDGETS,
                vec![PathBudget {
                    pattern: LinkPattern::regex(r"^/shop(?=\?)"),
                    max_requests: 5,
                }],
            ))
            .await
            .unwrap_err();
        assert_pattern_unsupported(&err, PatternConstruct::LookAround);

        let err = foxhound
            .start_crawl(
                &crawl,
                [Seed::sitemap(
                    site.url("links.test", "/sitemap.xml"),
                    [(LinkPattern::regex(r"/answers/(\d)\1"), &page)],
                )],
            )
            .await
            .unwrap_err();
        assert_pattern_unsupported(&err, PatternConstruct::Backreference);

        // Inside a handler, `enqueue_links` fails the call with `pattern_unsupported`.
        let run = foxhound
            .start_crawl(&crawl, [Seed::new(&seed_url, &index, ())])
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        {
            let caught = enqueue_errors.lock().unwrap();
            assert_eq!(caught.len(), 2);
            assert_pattern_unsupported(&caught[0], PatternConstruct::LookAround);
            assert_pattern_unsupported(&caught[1], PatternConstruct::Backreference);
        }

        foxhound.close().await.unwrap();
    });
}
