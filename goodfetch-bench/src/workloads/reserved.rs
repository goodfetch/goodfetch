//! Published workloads excluded from both development and PGO training.

/// Layer 3 published host patterns that Layer 1 dev and PGO training workloads must never touch.
pub(crate) const HOSTS: [&str; 15] = [
    "polite-",
    "rendered.localhost",
    "realistic.localhost",
    "article.localhost",
    "page-load.test",
    "scale.test",
    "access.test",
    "access.localhost",
    "challenges.test",
    "ib.adnxs.com",
    "ads.pubmatic.com",
    "fastlane.rubiconproject.com",
    "u.openx.net",
    "js-sec.casalemedia.com",
    "z.moatads.com",
];

/// Layer 3 published URL path prefixes that Layer 1 dev and PGO training workloads must never touch.
pub(crate) const PATHS: [&str; 4] = ["/sites/", "/plain", "/ads", "/assets/"];
