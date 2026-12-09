//! The Performance budget's numbers as constants (ADR 0071, as amended by
//! ADRs 0087 and 0134). They change only by changing the ADR that sets them;
//! only the owner moves a ceiling.

use super::figure::Figure;

/// Whether the budget's findings fail a change: a figure past its threshold
/// that the pull request does not accept, a figure over its ceiling, and a
/// figure over `drift.reference`'s limit (ADR 0140, note of 2026-12-09).
/// A broken measurement (a benchmark that fails its admission, a ceiling
/// whose figure the head lost, or a pinned reference build that measured none
/// of the head's figures) fails either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gating {
    /// Each is a note in the gate's log, and fails nothing.
    Informational,
    /// Each fails the change.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "M1's optimization pass sets `GATING` to it (ADR 0134, as amended on 2026-10-22)"
        )
    )]
    Enforced,
}

impl Gating {
    /// What a finding of the budget says after its figure: `enforced`, the
    /// remedy, while the budget gates.
    pub(crate) fn remedy(self, enforced: &'static str) -> &'static str {
        match self {
            Self::Informational => {
                "noted only: until M1's optimization pass, no figure past its threshold or over its ceiling fails a change (ADR 0134, as amended on 2026-10-22)"
            }
            Self::Enforced => enforced,
        }
    }
}

/// ADR 0134, as amended on 2026-10-22 (owner decision): informational until
/// M1's optimization pass (#1577). The pull request of that pass, which sets
/// the tuned ceilings, sets this to `Gating::Enforced`, and the per-change
/// budget and the ceilings gate again.
pub(crate) const GATING: Gating = Gating::Informational;

/// ADR 0071: a benchmark's figure trips at +5% over the base's.
pub(crate) const INCREASE_PERCENT: u64 = 5;

/// ADR 0071: a size-limit entry trips at +5 kB brotli over the base's (the
/// ADRs' kB is 1,000 bytes).
pub(crate) const BUNDLE_INCREASE_BYTES: u64 = 5_000;

/// ADR 0134: at most 8 heap bytes per URL in the Frontier.
const FRONTIER_BYTES_PER_URL: u64 = 8;

/// ADR 0134: the Frontier's bytes per URL are measured at 100,000 URLs.
const FRONTIER_URLS: u64 = 100_000;

/// ADR 0134: a crawled page allocates at most twice its body's bytes.
const PAGE_BYTES_PER_BODY_BYTE: u64 = 2;

/// ADR 0142: at a 1 MiB budget, the Frontier's heap grows by at most 8 bytes
/// per URL from 100,000 to 1,000,000 URLs.
const FRONTIER_GROWTH_BYTES_PER_URL: u64 = 8;

/// ADR 0142: the URLs the Frontier's growth is measured over, from 100,000 to
/// 1,000,000.
const FRONTIER_GROWTH_URLS: u64 = 900_000;

/// ADR 0142: before any spill, at 100,000 URLs and the default budget, the
/// Frontier holds at most 95 heap bytes per URL (Scrapy's seen set).
const FRONTIER_BYTES_PER_URL_BEFORE_SPILL: u64 = 95;

/// ADR 0142: at the default budget and 1,000,000 URLs, the Run state's heap
/// is at most its budget plus 10 %.
const RUN_STATE_PERCENT_OF_BUDGET: u64 = 110;

/// One absolute ceiling, keyed by the benchmarks or entries whose figures it
/// reads. A "Performance change" section never passes one (ADR 0134).
pub(crate) enum Ceiling {
    /// One figure of one benchmark or size-limit entry, at most `max`.
    #[expect(
        dead_code,
        reason = "ADR 0134's tuned ceilings are of this kind, and none is approved yet"
    )]
    Figure {
        subject: &'static str,
        figure: Figure,
        max: u64,
    },
    /// Heap bytes per URL: the bytes at the global maximum of `subject`,
    /// less those of `empty`, the same scenario with `urls` URLs fewer, over
    /// `urls`, at most `max_bytes`.
    PerUrl {
        subject: &'static str,
        empty: &'static str,
        urls: u64,
        max_bytes: u64,
    },
    /// Bytes allocated per page as a multiple of body bytes: the total bytes
    /// of `subject` over the total body bytes its fixture records as
    /// `body-bytes` in the TOML file `fixture`, relative to the workspace,
    /// at most `max_multiple`.
    PerBodyByte {
        subject: &'static str,
        fixture: &'static str,
        max_multiple: u64,
    },
    /// Heap bytes as a percentage of a memory budget: the bytes at the
    /// global maximum of `subject`, which runs at a budget of `budget_bytes`,
    /// less those of `empty`, the same scenario with no URL, at most
    /// `max_percent` of `budget_bytes`.
    OfBudget {
        subject: &'static str,
        empty: &'static str,
        budget_bytes: u64,
        max_percent: u64,
    },
}

impl Ceiling {
    /// The benchmarks or entries whose figures it reads.
    pub(crate) fn subjects(&self) -> Vec<&'static str> {
        match self {
            Self::Figure { subject, .. } | Self::PerBodyByte { subject, .. } => vec![subject],
            Self::PerUrl { subject, empty, .. } | Self::OfBudget { subject, empty, .. } => {
                vec![subject, empty]
            }
        }
    }

    /// The benchmark or entry it is named after, and its number.
    pub(crate) fn limit(&self) -> (&'static str, u64) {
        match self {
            Self::Figure { subject, max, .. } => (subject, *max),
            Self::PerUrl {
                subject, max_bytes, ..
            } => (subject, *max_bytes),
            Self::PerBodyByte {
                subject,
                max_multiple,
                ..
            } => (subject, *max_multiple),
            Self::OfBudget {
                subject,
                max_percent,
                ..
            } => (subject, *max_percent),
        }
    }
}

/// The fixed ceilings of ADRs 0134 and 0142. Each starts when its benchmark
/// first runs.
pub(crate) const FIXED_CEILINGS: [Ceiling; 5] = [
    Ceiling::PerUrl {
        subject: "goodfetch-frontier/heap::frontier::enqueue/hundred_thousand_urls",
        empty: "goodfetch-frontier/heap::frontier::enqueue/no_urls",
        urls: FRONTIER_URLS,
        max_bytes: FRONTIER_BYTES_PER_URL,
    },
    Ceiling::PerUrl {
        subject: "goodfetch-frontier/heap::frontier::grow/million_urls",
        empty: "goodfetch-frontier/heap::frontier::grow/hundred_thousand_urls",
        urls: FRONTIER_GROWTH_URLS,
        max_bytes: FRONTIER_GROWTH_BYTES_PER_URL,
    },
    Ceiling::PerUrl {
        subject: "goodfetch-frontier/heap::frontier::hold/hundred_thousand_urls",
        empty: "goodfetch-frontier/heap::frontier::hold/no_urls",
        urls: FRONTIER_URLS,
        max_bytes: FRONTIER_BYTES_PER_URL_BEFORE_SPILL,
    },
    Ceiling::OfBudget {
        subject: "goodfetch-frontier/heap::frontier::spill/million_urls",
        empty: "goodfetch-frontier/heap::frontier::spill/no_urls",
        budget_bytes: goodfetch_protocol::run::durability::MEMORY_BUDGET,
        max_percent: RUN_STATE_PERCENT_OF_BUDGET,
    },
    Ceiling::PerBodyByte {
        subject: "goodfetch-foxhound/heap::crawl::in_memory_pages",
        fixture: concat!(
            crate::products::foxhound_folder!(),
            "/benches/pages.source.toml"
        ),
        max_multiple: PAGE_BYTES_PER_BODY_BYTE,
    },
];

/// ADR 0134's tuned ceilings: instructions, allocations and bytes allocated
/// per dispatched JSON-RPC message, each 1.10 times its figure after M1's
/// optimization pass, rounded up, once the owner approves them.
pub(crate) const TUNED_CEILINGS: [Ceiling; 0] = [];

/// Every absolute ceiling.
pub(crate) fn ceilings() -> impl Iterator<Item = &'static Ceiling> {
    FIXED_CEILINGS.iter().chain(TUNED_CEILINGS.iter())
}

/// The ceiling on one figure of one benchmark or entry, when it has one.
pub(crate) fn figure_ceiling(of: &str, of_figure: Figure) -> Option<u64> {
    ceilings().find_map(|ceiling| match ceiling {
        Ceiling::Figure {
            subject,
            figure,
            max,
        } if *subject == of && *figure == of_figure => Some(*max),
        _ => None,
    })
}

/// ADR 0071: a new or changed benchmark runs this many times on one build
/// for its admission.
pub(crate) const ADMISSION_RUNS: usize = 20;

/// ADR 0071: across the admission runs, every gated figure spreads less
/// than 0.5%, a tenth of the threshold, in hundredths of a percent.
pub(crate) const ADMISSION_SPREAD_BASIS_POINTS: u64 = 50;

/// ADR 0071: the drift check flags a figure up more than 10% since the last
/// release. ADR 0140: no figure passes 1.10 times its pinned reference build.
pub(crate) const DRIFT_PERCENT: u64 = 10;

/// Whether `value` is past `INCREASE_PERCENT` (+5 %) over `earlier`.
pub(crate) fn exceeds_increase_percent(earlier: u64, value: u64) -> bool {
    u128::from(value) * 100 > u128::from(earlier) * u128::from(100 + INCREASE_PERCENT)
}

/// Whether `value` is past `DRIFT_PERCENT` over `earlier`.
pub(crate) fn drifted(earlier: u64, value: u64) -> bool {
    u128::from(value) * 100 > u128::from(earlier) * u128::from(100 + DRIFT_PERCENT)
}

/// `limit` with the 0.5 % a figure read under Valgrind may vary by (the
/// Quality register's ratchet), rounded down: `xtask counts`' rows read
/// under Valgrind are held to it.
pub(crate) const fn with_valgrind_tolerance(limit: u128) -> u128 {
    limit * 1_005 / 1_000
}

/// ADR 0071: the drift check flags a resident-memory peak within 10% of its
/// ceiling.
pub(crate) const CEILING_MARGIN_PERCENT: u64 = 10;
