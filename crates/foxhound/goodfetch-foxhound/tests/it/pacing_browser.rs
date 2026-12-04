//! Browser-tier adaptive-delay pacing integration test on Foxhound's executable
//! against the Proving ground (`[profile.browser]`, split from `pacing.rs` so
//! this multi-step browser-tier crawl stays out of T2 `hermetic`).
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_test_support::ProvingGround;
use serde_json::json;

use crate::pacing::{HOST, SEED, SLOW, articles, crawl_with, home, settings_for};
use crate::robots_txt::arrivals;

/// A browser-tier crawl of `pacing.test` with `politeness.domain.adaptive_delay`
/// on lengthens its gaps as the host slows, bounded between
/// `politeness.domain.delay` and `politeness.backoff.max`, judged on the
/// Proving ground's article arrivals (#1621).
///
/// Covers: story:6-247, setting:politeness.domain.adaptive_delay, setting:politeness.backoff.max, setting:fetch.tier
#[test]
fn a_browser_tier_crawl_lengthens_its_gaps_under_the_adaptive_delay() {
    let env = home();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut handled = 0;

    crawl_with(
        &env,
        &[(
            "browser-adaptive",
            articles(&proving_ground, 1..=11),
            settings_for(
                &proving_ground,
                HOST,
                "browser",
                "shared",
                &json!({ "delay": 1_500, "adaptive_delay": true }),
                &json!({ "max": 2_500 }),
            ),
        )],
        crate::fetch_tiers::engine,
        &mut || {
            handled += 1;
            if handled == 3 {
                proving_ground.set_time_step(SLOW).unwrap();
            }
        },
    );

    let article_arrivals: Vec<u64> = arrivals(&proving_ground, HOST)
        .into_iter()
        .filter(|(target, _)| target.starts_with("/articles/"))
        .map(|(_, at)| at)
        .collect();
    let gaps: Vec<u64> = article_arrivals
        .windows(2)
        .map(|pair| pair[1].saturating_sub(pair[0]))
        .collect();

    let never_below = gaps.iter().all(|gap| *gap >= 1_200_000);
    let lengthened = gaps.iter().rev().take(3).all(|gap| *gap >= 2_250_000);
    let never_past = gaps.iter().rev().take(3).all(|gap| *gap < 4_500_000);
    assert!(
        gaps.len() == 10 && never_below && lengthened && never_past,
        "{gaps:?}"
    );
}
