//! Dedicated internal Layer 1 dev workload generator strictly disjoint from
//! Layer 3's published scenarios (spec #4142).
//!
//! All Layer 1 workloads draw from a reserved seed namespace (`DEV_SEED_BASE`),
//! RFC 2606 `.l1-dev.invalid` host names, `/l1-micro/...` URL paths, and
//! `data-gf-workload="l1-micro-dev"` page structures so daily micro-iteration
//! cannot overfit Layer 3's published comparison sites (`polite-*.localhost`,
//! `rendered.localhost`, `realistic.localhost`, `article.localhost`,
//! `page-load.test`, `scale.test`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::LazyLock;

use chacha20::ChaCha20Rng;
use chacha20::rand_core::{Rng, SeedableRng};

use crate::schema::WorkloadDescriptor;

/// Reserved namespace string stamped on every Layer 1 internal dev workload.
pub const DEV_WORKLOAD_NAMESPACE: &str = "l1-micro-dev";

/// High-bit seed prefix (`"L1DE\0\0\0\0"`) reserved strictly for Layer 1 dev
/// workloads so seeds never collide with Layer 3's published seeds.
pub const DEV_SEED_BASE: u64 = 0x4C31_4445_0000_0000;

/// Reserved RFC 2606 `.invalid` suffix for every Layer 1 synthetic host name.
pub const DEV_HOST_SUFFIX: &str = ".l1-dev.invalid";

/// Reserved URL path prefix for every Layer 1 synthetic URL.
pub const DEV_PATH_PREFIX: &str = "/l1-micro/";

/// Dedicated HTML attribute marker stamped on every Layer 1 synthetic specimen.
pub const DEV_PAGE_MARKER: &str = "data-gf-workload=\"l1-micro-dev\"";

/// Published workload locations excluded from development and PGO training.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layer3Exclusions<'a> {
    /// Host patterns used by published scenarios.
    #[serde(borrow)]
    pub hosts: Vec<&'a str>,
    /// URL path prefixes used by published scenarios.
    #[serde(borrow)]
    pub paths: Vec<&'a str>,
}

/// The published scenarios shared with `xtask pgo`.
///
/// # Errors
///
/// Refuses a malformed manifest or an empty list of hosts or paths.
pub fn layer3_exclusions() -> Result<&'static Layer3Exclusions<'static>, Vec<String>> {
    static EXCLUSIONS: LazyLock<Result<Layer3Exclusions<'static>, String>> = LazyLock::new(|| {
        let exclusions: Layer3Exclusions<'_> =
            serde_json::from_str(include_str!("../../bench/layer3-reserved.json"))
                .map_err(|error| format!("invalid Layer 3 exclusions: {error}"))?;
        if exclusions.hosts.is_empty()
            || exclusions.paths.is_empty()
            || exclusions.hosts.iter().any(|host| host.trim().is_empty())
            || exclusions.paths.iter().any(|path| !path.starts_with('/'))
        {
            return Err("Layer 3 exclusions require hosts and absolute URL paths".to_owned());
        }
        Ok(exclusions)
    });
    EXCLUSIONS.as_ref().map_err(|error| vec![error.clone()])
}

/// Layer 3 published page structural markers that Layer 1 dev workloads must never emit.
pub const LAYER3_RESERVED_PAGE_MARKERS: [&str; 4] = [
    "<main id=\"content\">",
    "class=\"ad-slot\"",
    "class=\"pages\"",
    "A page of many parts",
];

/// Derives a deterministic Layer 1 seed inside [`DEV_SEED_BASE`] from a family
/// and case name using FNV-1a over the canonical identifier.
#[must_use]
pub fn dev_seed(family: &str, case: &str) -> u64 {
    let mut hash: u32 = 0x811C_9DC5;
    for byte in family
        .as_bytes()
        .iter()
        .chain(std::iter::once(&b'/'))
        .chain(case.as_bytes())
    {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    DEV_SEED_BASE | u64::from(hash)
}

/// Builds a deterministic `ChaCha20` RNG seeded from a Layer 1 dev seed.
#[must_use]
pub fn dev_rng(seed: u64) -> ChaCha20Rng {
    let mut bytes = [0u8; 32];
    bytes[..8].copy_from_slice(&seed.to_le_bytes());
    bytes[8..16].copy_from_slice(&DEV_SEED_BASE.to_le_bytes());
    ChaCha20Rng::from_seed(bytes)
}

/// Builds a Layer 1 synthetic host strictly under [`DEV_HOST_SUFFIX`].
#[must_use]
pub fn dev_host(family: &str, shard: u64) -> String {
    format!("bench-{family}-{shard}{DEV_HOST_SUFFIX}")
}

/// Builds a Layer 1 synthetic URL strictly under [`DEV_HOST_SUFFIX`] and
/// [`DEV_PATH_PREFIX`].
#[must_use]
pub fn dev_url(family: &str, shard: u64, item: u64) -> String {
    let host = dev_host(family, shard);
    format!("https://{host}{DEV_PATH_PREFIX}{family}/item-{item}")
}

/// Builds a canonical [`WorkloadDescriptor`] for a Layer 1 microbenchmark.
#[must_use]
pub fn dev_descriptor(
    family: &str,
    case: &str,
    scale_units: u64,
    parameters: BTreeMap<String, String>,
) -> WorkloadDescriptor {
    WorkloadDescriptor {
        seed: dev_seed(family, case),
        namespace: DEV_WORKLOAD_NAMESPACE.to_owned(),
        url_template: format!(
            "https://bench-{family}-{{shard}}{DEV_HOST_SUFFIX}{DEV_PATH_PREFIX}{family}/item-{{id}}"
        ),
        page_template: format!("l1-specimen:{family}:{case}"),
        scale_units,
        parameters,
    }
}

/// Generates a deterministic Layer 1 HTML specimen strictly disjoint from Layer
/// 3's published pages, with configurable paragraph count and optional noisy
/// ad/tracker blocks for adblock/extraction benchmarks.
#[must_use]
pub fn generate_dev_html_specimen(
    family: &str,
    case: &str,
    paragraphs: usize,
    include_noise_widgets: bool,
) -> String {
    let seed = dev_seed(family, case);
    let mut rng = dev_rng(seed);
    let vocabulary = [
        "telemetry",
        "scheduler",
        "pipeline",
        "buffer",
        "allocator",
        "frontier",
        "snapshot",
        "journal",
        "codec",
        "transport",
        "horizon",
        "lattice",
    ];

    let mut html = String::with_capacity(paragraphs.saturating_mul(180) + 512);
    let _ = writeln!(
        html,
        "<!doctype html>\n<html lang=\"en\" {DEV_PAGE_MARKER}>\n<head>\n<meta charset=\"utf-8\">\n<title>L1 Specimen {family}/{case} ({seed:#x})</title>\n</head>\n<body>"
    );
    let _ = writeln!(
        html,
        "<header class=\"l1-banner\"><a href=\"{DEV_PATH_PREFIX}{family}/index\">Specimen Index</a></header>"
    );
    html.push_str("<section class=\"l1-specimen\" data-specimen-role=\"primary\">\n");
    let _ = writeln!(
        html,
        "<h1>Internal Microbenchmark Specimen {family}/{case}</h1>"
    );

    for index in 0..paragraphs {
        let word_a = vocabulary[usize::try_from(rng.next_u64()).unwrap_or(0) % vocabulary.len()];
        let word_b = vocabulary[usize::try_from(rng.next_u64()).unwrap_or(0) % vocabulary.len()];
        let word_c = vocabulary[usize::try_from(rng.next_u64()).unwrap_or(0) % vocabulary.len()];
        let link = dev_url(
            family,
            u64::try_from(index % 16).unwrap_or(0),
            u64::try_from(index).unwrap_or(0),
        );
        let _ = writeln!(
            html,
            "<p data-seq=\"{index}\">Specimen segment {index} exercises {word_a}, {word_b}, and {word_c} across <a href=\"{link}\">link {index}</a> with repeatable synthetic prose.</p>"
        );
        if include_noise_widgets && index % 4 == 0 {
            let _ = writeln!(
                html,
                "<aside class=\"l1-promo-box\" data-promo-id=\"{index}\"><script src=\"https://metrics-collector-{}.l1-dev.invalid{DEV_PATH_PREFIX}beacon-{index}.js\"></script><span>Synthetic promotion {index}</span></aside>",
                index % 8
            );
        }
    }

    html.push_str("</section>\n<footer class=\"l1-colophon\">Generated internal dev specimen.</footer>\n</body>\n</html>\n");
    html
}

/// Verifies that a Layer 1 workload descriptor and sample HTML/URL outputs have
/// zero overlap with Layer 3's reserved seeds, hosts, URL paths, and page
/// structures.
///
/// # Errors
///
/// Returns a list of specific overlap violations when any disjointness check fails.
pub fn verify_layer3_disjointness(
    descriptor: &WorkloadDescriptor,
    sample_urls: &[String],
    sample_html: &str,
) -> Result<(), Vec<String>> {
    let exclusions = layer3_exclusions()?;
    let mut violations = Vec::new();

    if descriptor.namespace != DEV_WORKLOAD_NAMESPACE {
        violations.push(format!(
            "namespace `{}` is not `{DEV_WORKLOAD_NAMESPACE}`",
            descriptor.namespace
        ));
    }
    if (descriptor.seed & 0xFFFF_FFFF_0000_0000) != DEV_SEED_BASE {
        violations.push(format!(
            "seed `{:#x}` falls outside Layer 1 DEV_SEED_BASE `{DEV_SEED_BASE:#x}`",
            descriptor.seed
        ));
    }
    if !descriptor.url_template.contains(DEV_HOST_SUFFIX)
        || !descriptor.url_template.contains(DEV_PATH_PREFIX)
    {
        violations.push(format!(
            "url_template `{}` must use `{DEV_HOST_SUFFIX}` and `{DEV_PATH_PREFIX}`",
            descriptor.url_template
        ));
    }

    for url in sample_urls {
        if !url.contains(DEV_HOST_SUFFIX) || !url.contains(DEV_PATH_PREFIX) {
            violations.push(format!(
                "sample URL `{url}` must stay inside `{DEV_HOST_SUFFIX}` and `{DEV_PATH_PREFIX}`"
            ));
        }
        for &reserved_host in &exclusions.hosts {
            if url.contains(reserved_host) {
                violations.push(format!(
                    "sample URL `{url}` overlaps Layer 3 host `{reserved_host}`"
                ));
            }
        }
        for &reserved_path in &exclusions.paths {
            if url.contains(reserved_path) {
                violations.push(format!(
                    "sample URL `{url}` overlaps Layer 3 path `{reserved_path}`"
                ));
            }
        }
    }

    if !sample_html.contains(DEV_PAGE_MARKER) {
        violations.push(format!(
            "sample HTML is missing Layer 1 marker `{DEV_PAGE_MARKER}`"
        ));
    }
    for reserved_marker in LAYER3_RESERVED_PAGE_MARKERS {
        if sample_html.contains(reserved_marker) {
            violations.push(format!(
                "sample HTML overlaps Layer 3 page marker `{reserved_marker}`"
            ));
        }
    }
    for &reserved_host in &exclusions.hosts {
        if sample_html.contains(reserved_host) {
            violations.push(format!(
                "sample HTML references Layer 3 host `{reserved_host}`"
            ));
        }
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_dev_workloads_are_deterministic_and_disjoint() {
        let desc = dev_descriptor("parse-extract", "dom-query-tree", 16, BTreeMap::new());
        let urls: Vec<String> = (0..16)
            .map(|idx| dev_url("parse-extract", idx % 4, idx))
            .collect();
        let html_a = generate_dev_html_specimen("parse-extract", "dom-query-tree", 12, true);
        let html_b = generate_dev_html_specimen("parse-extract", "dom-query-tree", 12, true);
        assert_eq!(html_a, html_b);
        assert_eq!(verify_layer3_disjointness(&desc, &urls, &html_a), Ok(()));
    }

    #[test]
    fn disjointness_rejects_layer3_hosts_and_markers() {
        let desc = dev_descriptor("http-fetch", "h1-reuse", 8, BTreeMap::new());
        let bad_urls = vec!["http://article.localhost/sites/100/1".to_owned()];
        let bad_html = "<main id=\"content\"><h1>A page of many parts</h1></main>";
        let err = verify_layer3_disjointness(&desc, &bad_urls, bad_html)
            .expect_err("must reject Layer 3 overlap");
        assert!(err.len() >= 3, "expected multiple violations, got {err:?}");
    }
}
