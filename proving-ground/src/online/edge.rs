//! Edge vendor verdict judging (#168, #4604, #4638): Cloudflare Bot Score,
//! AWS WAF Bot Control (positive/informational vs. adverse label
//! classification), Vercel `BotID` (`human`, `verified_bot`, `bot`,
//! `bypassed`), and self-hosted Rung 2 edge proxies (`GoAway`, `Coraza`,
//! `Cerberus`, `caddy-defender`).

use super::{Classification, Outcome, Vendor, Verdict};

/// Optional AWS WAF Bot Control managed rule namespace prefix.
const AWS_WAF_PREFIX: &str = "awswaf:managed:aws:bot-control:";

/// A vendor at the edge, and how it is judged.
#[derive(Clone, Copy)]
pub(super) enum EdgeVendor {
    CloudflareBotScore { min_score: f64 },
    AwsWaf,
    Botid,
    Goaway,
    Coraza,
    Cerberus,
    CaddyDefender,
    Crowdsec,
    Bunkerweb,
}

impl EdgeVendor {
    pub(super) fn vendor(self) -> Vendor {
        match self {
            Self::CloudflareBotScore { .. } => Vendor::CloudflareBotScore,
            Self::AwsWaf => Vendor::AwsWaf,
            Self::Botid => Vendor::Botid,
            Self::Goaway => Vendor::Goaway,
            Self::Coraza => Vendor::Coraza,
            Self::Cerberus => Vendor::Cerberus,
            Self::CaddyDefender => Vendor::CaddyDefender,
            Self::Crowdsec => Vendor::Crowdsec,
            Self::Bunkerweb => Vendor::Bunkerweb,
        }
    }

    /// The header the edge forwards its verdict in. AWS WAF prefixes the
    /// headers its rules insert with `x-amzn-waf-`.
    pub(super) fn header(self) -> &'static str {
        match self {
            Self::CloudflareBotScore { .. } => "x-proving-ground-cf-bot-score",
            Self::AwsWaf => "x-amzn-waf-bot-control",
            Self::Botid => "x-proving-ground-botid",
            Self::Goaway => "x-proving-ground-goaway",
            Self::Coraza => "x-proving-ground-coraza",
            Self::Cerberus => "x-proving-ground-cerberus",
            Self::CaddyDefender => "x-proving-ground-caddy-defender",
            Self::Crowdsec => "x-proving-ground-crowdsec",
            Self::Bunkerweb => "x-proving-ground-bunkerweb",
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
            Self::Goaway | Self::Cerberus => {
                judge_self_hosted_edge(vendor, value, &["challenge_failed"])
            }
            Self::Coraza => judge_self_hosted_edge(vendor, value, &["waf_blocked"]),
            Self::CaddyDefender => {
                judge_self_hosted_edge(vendor, value, &["drop", "garbage", "tarpit"])
            }
            Self::Crowdsec => judge_self_hosted_edge(
                vendor,
                value,
                &["appsec_blocked", "ban", "banned", "captcha"],
            ),
            Self::Bunkerweb => {
                judge_self_hosted_edge(vendor, value, &["waf_blocked", "bad_behavior"])
            }
        }
    }
}

/// Judges a self-hosted Rung 2 edge proxy verdict header fail-closed.
fn judge_self_hosted_edge(vendor: Vendor, value: &str, extra_failed: &[&str]) -> Verdict {
    let normalized = value.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "pass" | "passed" | "allow" | "clean" | "verified" => Verdict::passed(vendor),
        "block" | "blocked" | "deny" | "denied" | "fail" | "failed" | "rejected" => {
            Verdict::new(vendor, Outcome::Failed, &normalized)
        }
        other if extra_failed.contains(&other) => Verdict::new(vendor, Outcome::Failed, other),
        _ => Verdict::new(vendor, Outcome::Inconclusive, "malformed_edge_verdict"),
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
    use rstest::rstest;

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

    #[rstest]
    #[case::bot_unverified("bot:unverified")]
    #[case::managed_bot_unverified("awswaf:managed:aws:bot-control:bot:unverified")]
    #[case::automated_browser_signal("signal:automated_browser")]
    #[case::targeted_token_absent("targeted:token:absent")]
    #[case::web_bot_auth_invalid("web_bot_auth:invalid")]
    #[case::web_bot_auth_unverified("web_bot_auth:unverified")]
    #[case::empty_bot_name("bot:name:")]
    #[case::empty_bot_category("bot:category:")]
    #[case::unknown_label("unknown:label")]
    #[case::none_with_verified("none,bot:verified")]
    fn aws_waf_adverse_and_unknown_labels_fail_closed(#[case] raw_labels: &str) {
        let verdict = EdgeVendor::AwsWaf.judge(raw_labels);
        assert_eq!(verdict.outcome, Outcome::Failed, "{raw_labels}");
        assert_eq!(
            verdict.classification,
            Some(Classification::UnverifiedBot),
            "{raw_labels}"
        );
        assert!(verdict.reason.is_some(), "{raw_labels}");
    }

    #[rstest]
    #[case::empty("")]
    #[case::whitespace_only("   ")]
    #[case::comma_only(",")]
    #[case::trailing_comma("bot:verified,")]
    #[case::leading_comma(",bot:verified")]
    #[case::empty_middle_token("a,,b")]
    #[case::blank_middle_token("a, ,b")]
    fn aws_waf_empty_or_blank_tokens_are_malformed(#[case] raw_labels: &str) {
        let verdict = EdgeVendor::AwsWaf.judge(raw_labels);
        assert_eq!(verdict.outcome, Outcome::Inconclusive, "{raw_labels}");
        assert_eq!(
            verdict.reason.as_deref(),
            Some("malformed_edge_verdict"),
            "{raw_labels}"
        );
        assert!(verdict.labels.is_empty(), "{raw_labels}");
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
