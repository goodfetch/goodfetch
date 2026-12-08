//! Edge vendor verdict judging (#168, #4604): Cloudflare Bot Score, AWS WAF
//! Bot Control (positive/informational vs. adverse label classification), and
//! Vercel `BotID` (`human`, `verified_bot`, `bot`, `bypassed`).

use super::{Classification, Outcome, Vendor, Verdict};

/// Optional AWS WAF Bot Control managed rule namespace prefix.
const AWS_WAF_PREFIX: &str = "awswaf:managed:aws:bot-control:";

/// A vendor at the edge, and how it is judged.
#[derive(Clone, Copy)]
pub(super) enum EdgeVendor {
    CloudflareBotScore { min_score: f64 },
    AwsWaf,
    Botid,
}

impl EdgeVendor {
    pub(super) fn vendor(self) -> Vendor {
        match self {
            Self::CloudflareBotScore { .. } => Vendor::CloudflareBotScore,
            Self::AwsWaf => Vendor::AwsWaf,
            Self::Botid => Vendor::Botid,
        }
    }

    /// The header the edge forwards its verdict in. AWS WAF prefixes the
    /// headers its rules insert with `x-amzn-waf-`.
    pub(super) fn header(self) -> &'static str {
        match self {
            Self::CloudflareBotScore { .. } => "x-proving-ground-cf-bot-score",
            Self::AwsWaf => "x-amzn-waf-bot-control",
            Self::Botid => "x-proving-ground-botid",
        }
    }

    /// The verdict of the edge's header value.
    pub(super) fn judge(self, value: &str) -> Verdict {
        let vendor = self.vendor();
        let malformed = || Verdict::new(vendor, Outcome::Inconclusive, "malformed_edge_verdict");
        match self {
            Self::CloudflareBotScore { min_score } => {
                let Some(score) = value
                    .parse::<u8>()
                    .ok()
                    .filter(|score| (1..=99).contains(score))
                else {
                    return malformed();
                };
                let score = f64::from(score);
                if score < min_score {
                    Verdict {
                        score: Some(score),
                        ..Verdict::new(vendor, Outcome::Failed, "score_below_threshold")
                    }
                } else {
                    Verdict {
                        score: Some(score),
                        ..Verdict::passed(vendor)
                    }
                }
            }
            Self::AwsWaf => judge_aws_waf(value),
            Self::Botid => match value {
                "human" => Verdict {
                    classification: Some(Classification::Human),
                    ..Verdict::passed(vendor)
                },
                "verified_bot" => Verdict {
                    classification: Some(Classification::VerifiedBot),
                    ..Verdict::passed(vendor)
                },
                "bot" => Verdict {
                    classification: Some(Classification::UnverifiedBot),
                    ..Verdict::new(vendor, Outcome::Failed, "bot")
                },
                "bypassed" => Verdict::new(vendor, Outcome::Inconclusive, "bypassed"),
                _ => malformed(),
            },
        }
    }
}

/// Classifies an AWS WAF Bot Control edge header value fail-closed.
///
/// Exact `"none"` passes. Empty strings or empty comma-separated tokens return
/// `Inconclusive("malformed_edge_verdict")`. Positive/informational-only label
/// sets (`web_bot_auth:verified`, `bot:verified`, `bot:name:*`,
/// `bot:category:*`, with or without `awswaf:managed:aws:bot-control:`) pass
/// with `classification: verified_bot`. Any adverse or unrecognized label
/// fails naming the adverse labels while attaching all parsed labels.
fn judge_aws_waf(value: &str) -> Verdict {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Verdict::new(
            Vendor::AwsWaf,
            Outcome::Inconclusive,
            "malformed_edge_verdict",
        );
    }
    if trimmed == "none" {
        return Verdict::passed(Vendor::AwsWaf);
    }
    let mut labels = Vec::new();
    let mut adverse = Vec::new();
    for raw in trimmed.split(',') {
        let label = raw.trim();
        if label.is_empty() {
            return Verdict::new(
                Vendor::AwsWaf,
                Outcome::Inconclusive,
                "malformed_edge_verdict",
            );
        }
        if !is_positive_aws_waf_label(label) {
            adverse.push(label);
        }
        labels.push(label.to_owned());
    }
    if adverse.is_empty() {
        Verdict {
            classification: Some(Classification::VerifiedBot),
            labels,
            ..Verdict::passed(Vendor::AwsWaf)
        }
    } else {
        let reason = adverse.join(",");
        Verdict {
            classification: Some(Classification::UnverifiedBot),
            labels,
            ..Verdict::new(Vendor::AwsWaf, Outcome::Failed, &reason)
        }
    }
}

/// Whether `label` is a known positive/informational AWS WAF Bot Control label.
/// Everything else — `bot:unverified`, `signal:*`, `targeted:*`, non-verified
/// `web_bot_auth:*`, and any unrecognized label — is treated as adverse.
fn is_positive_aws_waf_label(label: &str) -> bool {
    let normalized = label.strip_prefix(AWS_WAF_PREFIX).unwrap_or(label);
    matches!(normalized, "web_bot_auth:verified" | "bot:verified")
        || normalized
            .strip_prefix("bot:name:")
            .is_some_and(|rest| !rest.is_empty())
        || normalized
            .strip_prefix("bot:category:")
            .is_some_and(|rest| !rest.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aws_waf_positive_only_labels_pass_as_verified_bot() {
        let verdict = EdgeVendor::AwsWaf.judge(
            "awswaf:managed:aws:bot-control:web_bot_auth:verified, bot:verified, bot:name:goodfetch, bot:category:search_engine",
        );
        assert_eq!(verdict.outcome, Outcome::Passed);
        assert_eq!(verdict.classification, Some(Classification::VerifiedBot));
        assert_eq!(verdict.reason, None);
        assert_eq!(
            verdict.labels,
            vec![
                "awswaf:managed:aws:bot-control:web_bot_auth:verified",
                "bot:verified",
                "bot:name:goodfetch",
                "bot:category:search_engine",
            ]
        );
    }

    #[test]
    fn aws_waf_adverse_and_unknown_labels_fail_closed() {
        for bad in [
            "bot:unverified",
            "awswaf:managed:aws:bot-control:bot:unverified",
            "signal:automated_browser",
            "targeted:token:absent",
            "web_bot_auth:invalid",
            "web_bot_auth:unverified",
            "bot:name:",
            "bot:category:",
            "unknown:label",
            "none,bot:verified",
        ] {
            let verdict = EdgeVendor::AwsWaf.judge(bad);
            assert_eq!(verdict.outcome, Outcome::Failed, "{bad}");
            assert_eq!(
                verdict.classification,
                Some(Classification::UnverifiedBot),
                "{bad}"
            );
            assert!(verdict.reason.is_some(), "{bad}");
        }
    }

    #[test]
    fn aws_waf_empty_or_blank_tokens_are_malformed() {
        for bad in [
            "",
            "   ",
            ",",
            "bot:verified,",
            ",bot:verified",
            "a,,b",
            "a, ,b",
        ] {
            let verdict = EdgeVendor::AwsWaf.judge(bad);
            assert_eq!(verdict.outcome, Outcome::Inconclusive, "{bad}");
            assert_eq!(
                verdict.reason.as_deref(),
                Some("malformed_edge_verdict"),
                "{bad}"
            );
            assert!(verdict.labels.is_empty(), "{bad}");
        }
    }

    #[test]
    fn botid_verdicts_are_distinct() {
        let human = EdgeVendor::Botid.judge("human");
        assert_eq!(human.outcome, Outcome::Passed);
        assert_eq!(human.classification, Some(Classification::Human));

        let verified = EdgeVendor::Botid.judge("verified_bot");
        assert_eq!(verified.outcome, Outcome::Passed);
        assert_eq!(verified.classification, Some(Classification::VerifiedBot));

        let bot = EdgeVendor::Botid.judge("bot");
        assert_eq!(bot.outcome, Outcome::Failed);
        assert_eq!(bot.classification, Some(Classification::UnverifiedBot));
        assert_eq!(bot.reason.as_deref(), Some("bot"));

        let bypassed = EdgeVendor::Botid.judge("bypassed");
        assert_eq!(bypassed.outcome, Outcome::Inconclusive);
        assert_eq!(bypassed.classification, None);
        assert_eq!(bypassed.reason.as_deref(), Some("bypassed"));
    }
}
