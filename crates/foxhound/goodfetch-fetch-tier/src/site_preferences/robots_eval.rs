//! Pure `robots.txt` rule evaluation helpers shared by [`super::SitePreferences`].

use std::sync::LazyLock;
use std::time::Duration;

use goodfetch_engine::robots_txt::{self, ContentSignalValue, Fetched, Judgment, Rule, Withheld};
use goodfetch_page::robots_txt::{ProductToken, applicable_groups, groups_for_token};
use url::Url;

/// Why robots.txt disallows a URL.
#[derive(Debug)]
pub(super) enum Disallowed {
    /// This rule of its file.
    Rule(String),
    /// It could not be read, for this reason.
    Unreachable(String),
    /// Its fetch was withheld unsent by a local failure.
    Withheld(Withheld),
    /// Under `strict_replay`, `robots.txt` was missing from the recording.
    NotRecorded(Box<robots_txt::MissingRecorded>),
}

/// What applies of a host's robots.txt to a URL.
pub(super) struct Applying {
    /// Whether it disallows the URL, and why.
    pub(super) disallowed: Option<Disallowed>,
    /// The largest Crawl-delay of the groups that apply.
    pub(super) crawl_delay: Option<Duration>,
    /// The `Content-Signal` lines of the groups that apply, in file order.
    pub(super) content_signals: Vec<(String, ContentSignalValue)>,
}

impl Applying {
    /// Nothing: no rule disallows the URL, no Crawl-delay is asked and no
    /// Content Signal declared.
    pub(super) fn nothing() -> Self {
        Self {
            disallowed: None,
            crawl_delay: None,
            content_signals: Vec::new(),
        }
    }
}

/// What applies of `fetched` to `url` for a crawl whose operator token is
/// `operator` (ADRs 0086 and 0090).
pub(super) fn applying(fetched: &Fetched, operator: Option<&ProductToken>, url: &Url) -> Applying {
    match fetched {
        Fetched::NotFound(_) | Fetched::Unavailable(_) => Applying::nothing(),
        Fetched::Unreachable(reason) => Applying {
            disallowed: Some(Disallowed::Unreachable(reason.clone())),
            ..Applying::nothing()
        },
        Fetched::Withheld(error) => Applying {
            disallowed: Some(Disallowed::Withheld(error.clone())),
            ..Applying::nothing()
        },
        Fetched::NotRecorded(missing) => Applying {
            disallowed: Some(Disallowed::NotRecorded(missing.clone())),
            ..Applying::nothing()
        },
        Fetched::File(file) => {
            let applying = applying_groups(file, operator);
            let rules: Vec<&Rule> = applying.iter().flat_map(|group| group.rules()).collect();
            let crawl_delay = applying
                .iter()
                .filter_map(|group| group.crawl_delay())
                .max();
            let disallowed = match robots_txt::judge(rules, &robots_txt::target(url)) {
                Judgment::Disallowed(rule) => Some(Disallowed::Rule(rule.to_string())),
                Judgment::Allowed(_) => None,
            };
            Applying {
                disallowed,
                crawl_delay,
                content_signals: signals_of(applying),
            }
        }
    }
}

/// The `Content-Signal` lines of `groups`, in file order.
fn signals_of(mut groups: Vec<&robots_txt::Group>) -> Vec<(String, ContentSignalValue)> {
    groups.sort_by_key(|group| group.line());
    groups
        .into_iter()
        .flat_map(|group| group.content_signals().iter().cloned())
        .collect()
}

/// The RFC 9309 product token Bing and publishers use to scope AI-training
/// opt-out rules (`User-agent: __usage_ai-training`, ahead of 2027-02-01).
static USAGE_AI_TRAINING_TOKEN: LazyLock<ProductToken> = LazyLock::new(|| {
    ProductToken::new("__usage_ai-training")
        .expect("invariant: `__usage_ai-training` is a valid RFC 9309 product token")
});

/// The disallowing rule from any `User-agent: __usage_ai-training` group in
/// `fetched` that disallows `url`, read from the already-parsed copy without
/// falling back to `*`.
pub(super) fn ai_training_group_disallowed(fetched: &Fetched, url: &Url) -> Option<String> {
    let Fetched::File(file) = fetched else {
        return None;
    };
    let groups = groups_for_token(
        file.groups(),
        robots_txt::Group::user_agents,
        &USAGE_AI_TRAINING_TOKEN,
    );
    if groups.is_empty() {
        return None;
    }
    let rules = groups.into_iter().flat_map(robots_txt::Group::rules);
    match robots_txt::judge(rules, &robots_txt::target(url)) {
        Judgment::Disallowed(rule) => Some(rule.to_string()),
        Judgment::Allowed(_) => None,
    }
}

/// The groups of `file` that apply to a crawl whose operator token is
/// `operator` (ADRs 0086 and 0090).
pub(super) fn applying_groups<'a>(
    file: &'a robots_txt::RobotsTxt,
    operator: Option<&ProductToken>,
) -> Vec<&'a robots_txt::Group> {
    applicable_groups(file.groups(), robots_txt::Group::user_agents, operator)
}
