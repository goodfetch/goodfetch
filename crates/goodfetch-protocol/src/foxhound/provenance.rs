//! A Record's Provenance (ADRs 0045, 0047, 0052, 0103, 0119 and 0123):
//! what each committed Record carries of how it was obtained, so each value
//! can be traced to its page. It names the crawl request that produced it
//! (there is no push outside one, ADR 0103), the tier that fetched its
//! document and how that tier was chosen (ADR 0093), the encoding the
//! document was read in and where it came from (ADR 0119), a Response cache
//! or Response recording that answered in place of the network, the
//! Clean-up rules the Run holds to (ADR 0047), a Wall read past (ADR 0052),
//! a payment (ADR 0045), the invalid-certificate exception its document's
//! host was reached through (ADR 0042, pitfall H03), a robots.txt its fetch
//! ignored (ADR 0086), and each Value transform with its text, locale and
//! zone (ADR 0123). The Run trace keeps the rest of each page's Provenance,
//! which the request's ID reaches.

use crate::point_in_time::PointInTime;
use std::time::SystemTime;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::foxhound::fetch::FetchTier;
use crate::page::read::{TransformProvenance, UnreadField};
use crate::run::RunId;
use crate::site_preferences::{Purpose, ResponseSitePreferences};
use crate::wall::WallMarker;

/// How one committed Record was obtained.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecordProvenance {
    /// The ID of the crawl request whose attempt produced it.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub request_id: String,
    /// The tier that fetched that request's document, and how it was
    /// chosen; none where no document was fetched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tier: Option<TierProvenance>,
    /// The encoding the document was read in, and where it came from;
    /// none for a request with no document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub encoding: Option<EncodingProvenance>,
    /// The Response cache or Response recording that answered in place of
    /// the network; none when the network did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub origin: Option<ResponseOrigin>,
    /// The digest, `sha256:<hex>`, of the Clean-up rules the Run holds to,
    /// whose Run trace names their date and the release that applied them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub clean_up_rules: Option<String>,
    /// The Wall its page was read past; none where no Wall was met.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub wall: Option<WallMarker>,
    /// The payment of a Paid fetch of its page; none where nothing was
    /// paid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub payment: Option<PaymentMark>,
    /// The exception of `tls.accept_invalid_certs` its document's host was
    /// reached through; none where its certificate verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub certificate_exception: Option<CertificateExceptionMark>,
    /// `ignored` when its page was fetched while
    /// `site_preferences.respect_robots_txt` was off and
    /// `site_preferences.mark_robots_txt_ignored` on, from a URL its
    /// origin's robots.txt disallows, so a result taken against a site's
    /// stated preferences can be found and removed; none otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub robots_txt: Option<RobotsTxtMark>,
    /// The Run's declared `site_preferences.purpose` (ADR 0016).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub purpose: Option<Purpose>,
    /// The HTTP response-header Site preferences (`Content-Usage` and
    /// `tdm-reservation`) observed on its page's response; none where neither
    /// header declared a valid preference (ADRs 0016 and 0086).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub site_preferences: Option<ResponseSitePreferences>,
    /// Each Value transform attempted for the fields of this Record's
    /// extract, in the order read; empty where the program parsed its own
    /// values.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub value_transforms: Vec<TransformProvenance>,
    /// Each field of this Record's extract that the page did not give, null
    /// in the Record, with why; absent where every field was read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub unread_fields: Vec<UnreadField>,
}

/// The tier that fetched a Record's document and how it was chosen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TierProvenance {
    /// The tier that sent the document's request, whoever chose it:
    /// `browser_fetch` when it left from inside the Session's browser, as
    /// under `auto`, and `http` when the Session's own HTTP transport sent
    /// it.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tier: FetchTier,
    /// How it was chosen.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub chosen: TierChosen,
    /// What forced it, when `chosen` is `forced`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub forced_by: Option<ForcedBy>,
    /// The call a cheaper tier could not serve, which moved the request
    /// here, for an escalation or a sample's browser run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub call: Option<String>,
    /// For `discovered_api`, where its replayed calls left from: `http`
    /// when the Session's own HTTP transport sent them, `browser_fetch`
    /// when they left from inside its browser.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub calls_sent_on: Option<FetchTier>,
}

/// How the tier of a Record's document was chosen (ADRs 0023 and 0093).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TierChosen {
    /// `fetch.tier` forced it.
    Forced,
    /// Under `auto`, the crawl's sample comparison chose it.
    Compared,
    /// It was the browser run of a sample of that comparison.
    Sample,
    /// A cheaper tier could not serve a call, and the request moved here.
    Escalation,
    /// It won a race of tiers (`fetch.tier_race`, ADR 0040).
    Race,
}

/// Which scope's `fetch.tier` forced a tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ForcedBy {
    /// The Run's setting.
    Run,
    /// The setting of the request's Label.
    Label,
}

/// The encoding a Record's document was read in, and where it came from
/// (ADR 0119).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EncodingProvenance {
    /// Its WHATWG name, such as `Shift_JIS`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub encoding: String,
    /// Where it came from; none where the browser read the document by a
    /// rule the engine did not see.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub source: Option<EncodingSource>,
}

/// Where a document's encoding came from, in the order the tiers look
/// (ADR 0119).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EncodingSource {
    /// Its byte order mark.
    Bom,
    /// `fetch.encoding`.
    Setting,
    /// The `Content-Type` charset.
    Header,
    /// A declaration in its own bytes: a `<meta>` or an XML declaration.
    Meta,
    /// Nothing declared, and the body is valid UTF-8.
    Utf8,
    /// The browser's guess, after the request escalated to it.
    Detected,
}

/// What answered a Record's request in place of the network.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResponseOrigin {
    /// The Response cache (ADR 0046).
    ResponseCache {
        /// When the cached response was fetched.
        #[serde(with = "crate::point_in_time")]
        #[schemars(with = "PointInTime", extend("arrived_in" = "0.1"))]
        fetched_at: SystemTime,
        /// The Run that fetched the cached response, when fetched in a Run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        run_id: Option<RunId>,
    },
    /// A Response recording (ADR 0105).
    ResponseRecording {
        /// When the recorded response was received.
        #[serde(with = "crate::point_in_time")]
        #[schemars(with = "PointInTime", extend("arrived_in" = "0.1"))]
        recorded_at: SystemTime,
    },
}

/// What a Record's Provenance says of the robots.txt of its page's origin
/// (ADR 0086).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RobotsTxtMark {
    /// It disallowed the page's URL, and the fetch ignored it, since
    /// `site_preferences.respect_robots_txt` was off; marked only while
    /// `site_preferences.mark_robots_txt_ignored` is on.
    Ignored,
}

/// The payment of a Paid fetch, as a Record's Provenance marks it (ADR
/// 0045).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PaymentMark {
    /// The payment scheme the site asked through.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub scheme: String,
    /// The amount charged, an exact decimal.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub amount: String,
    /// Its currency, an ISO 4217 code.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub currency: String,
    /// The domain paid.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub payee_domain: String,
}

/// The invalid-certificate exception a Record's document was fetched
/// under (ADR 0042, pitfall H03).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CertificateExceptionMark {
    /// The kind of exception.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: CertificateExceptionKind,
    /// The SHA-256 of the public key of the certificate it accepted, as
    /// `sha256/<base64>`, the known-certificates store's spelling.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub spki_sha256: String,
}

/// The kind of an invalid-certificate exception (ADR 0042).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CertificateExceptionKind {
    /// Its domain was listed without a pin: the key pinned on first use.
    TrustOnFirstUse,
    /// Its domain was listed with `any`, and the host has no pin.
    Any,
}

/// Evidence that a change-tracking comparison between two Records crossed a
/// Clean-up rules version change — either across a Baseline (ADR 0036) or
/// across a Safe-point switch in a Continuous crawl under
/// `clean_up.follow_latest` (ADR 0139) — so a difference the rules caused is
/// explained rather than mistaken for a change on the site.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CleanUpRulesCrossing {
    /// The Clean-up rules version digest of the earlier Record (Baseline or
    /// prior visit), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub from_version: Option<String>,
    /// The Clean-up rules version digest of the later Record, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub to_version: Option<String>,
}

/// Whether the RFC 6901 JSON Pointer `pointer` addresses one of the top-level
/// field names in `declared` (either `/name` or `/name/...`, with `~` and `/`
/// escaped as `~0` and `~1`).
#[must_use]
pub fn pointer_matches_any_field(pointer: &str, declared: &[String]) -> bool {
    let Some(rest) = pointer.strip_prefix('/') else {
        return false;
    };
    let top = rest.split('/').next().unwrap_or("");
    declared.iter().any(|name| {
        if !name.contains('~') && !name.contains('/') {
            top == name
        } else {
            let escaped = name.replace('~', "~0").replace('/', "~1");
            top == escaped
        }
    })
}

impl RecordProvenance {
    /// Retains only field-level evidence (`value_transforms` and
    /// `unread_fields`) whose JSON Pointer belongs to one of the top-level
    /// field names in `declared`, leaving shared request facts intact
    /// (ADR 0123, #4879).
    pub fn scope_fields(&mut self, declared: &[String]) {
        self.value_transforms
            .retain(|entry| pointer_matches_any_field(&entry.field, declared));
        self.unread_fields
            .retain(|entry| pointer_matches_any_field(&entry.field, declared));
    }

    /// Returns [`Some`] when comparing an earlier Record (`self`) with a
    /// later Record (`later`) crosses a Clean-up rules version change (ADRs
    /// 0036, 0047 and 0139), or [`None`] when both Records used the same
    /// Clean-up rules version.
    #[must_use]
    pub fn clean_up_rules_crossing(&self, later: &Self) -> Option<CleanUpRulesCrossing> {
        if self.clean_up_rules == later.clean_up_rules {
            return None;
        }
        Some(CleanUpRulesCrossing {
            from_version: self.clean_up_rules.clone(),
            to_version: later.clean_up_rules.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{CleanUpRulesCrossing, RecordProvenance};

    fn provenance(clean_up_rules: Option<&str>) -> RecordProvenance {
        RecordProvenance {
            request_id: "1".to_owned(),
            tier: None,
            encoding: None,
            origin: None,
            clean_up_rules: clean_up_rules.map(str::to_owned),
            wall: None,
            payment: None,
            certificate_exception: None,
            robots_txt: None,
            purpose: None,
            site_preferences: None,
            value_transforms: Vec::new(),
            unread_fields: Vec::new(),
        }
    }

    #[test]
    fn clean_up_rules_crossing_reports_switch_between_different_versions() {
        let before = provenance(Some("sha256:1111"));
        let after = provenance(Some("sha256:2222"));

        assert_eq!(
            before.clean_up_rules_crossing(&after),
            Some(CleanUpRulesCrossing {
                from_version: Some("sha256:1111".to_owned()),
                to_version: Some("sha256:2222".to_owned()),
            })
        );
        assert_eq!(before.clean_up_rules_crossing(&before), None);
    }

    #[test]
    fn scope_fields_matches_exact_and_indexed_pointers_without_prefix_leak() {
        use crate::page::read::{
            TransformOutcome, TransformProvenance, UnreadField, UnreadReason, ValueTransform,
        };

        let mut prov = provenance(Some("sha256:1111"));
        prov.value_transforms = vec![
            TransformProvenance {
                field: "/price".to_owned(),
                text: "10".to_owned(),
                transform: ValueTransform::Number,
                outcome: TransformOutcome::Succeeded,
                reason: None,
                locale: Some("en-US".to_owned()),
                time_zone: None,
                pattern: None,
                anchor: None,
            },
            TransformProvenance {
                field: "/price_usd".to_owned(),
                text: "12".to_owned(),
                transform: ValueTransform::Number,
                outcome: TransformOutcome::Failed,
                reason: Some(UnreadReason::NotParsed),
                locale: Some("en-US".to_owned()),
                time_zone: None,
                pattern: None,
                anchor: None,
            },
            TransformProvenance {
                field: "/offers/0/price".to_owned(),
                text: "9".to_owned(),
                transform: ValueTransform::Number,
                outcome: TransformOutcome::Succeeded,
                reason: None,
                locale: Some("en-US".to_owned()),
                time_zone: None,
                pattern: None,
                anchor: None,
            },
            TransformProvenance {
                field: "/a~1b~0c".to_owned(),
                text: "escaped".to_owned(),
                transform: ValueTransform::Text,
                outcome: TransformOutcome::Succeeded,
                reason: None,
                locale: None,
                time_zone: None,
                pattern: None,
                anchor: None,
            },
        ];
        prov.unread_fields = vec![
            UnreadField {
                field: "/contact".to_owned(),
                reason: UnreadReason::NoElement,
                text: None,
            },
            UnreadField {
                field: "/offers/1/price".to_owned(),
                reason: UnreadReason::NotParsed,
                text: Some("bad".to_owned()),
            },
        ];

        prov.scope_fields(&["price".to_owned(), "offers".to_owned(), "a/b~c".to_owned()]);

        let transform_fields: Vec<&str> = prov
            .value_transforms
            .iter()
            .map(|entry| entry.field.as_str())
            .collect();
        let unread_fields: Vec<&str> = prov
            .unread_fields
            .iter()
            .map(|entry| entry.field.as_str())
            .collect();
        assert_eq!(
            transform_fields,
            vec!["/price", "/offers/0/price", "/a~1b~0c"]
        );
        assert_eq!(unread_fields, vec!["/offers/1/price"]);
    }

    #[test]
    fn record_provenance_round_trips_purpose_and_site_preferences_and_omits_when_absent() {
        use std::collections::BTreeMap;

        use crate::site_preferences::{Purpose, ResponseSitePreferences, TdmReservation};

        let minimal = provenance(None);
        let minimal_json = serde_json::to_value(&minimal).unwrap();
        assert!(minimal_json.get("purpose").is_none(), "{minimal_json}");
        assert!(
            minimal_json.get("site_preferences").is_none(),
            "{minimal_json}"
        );

        let mut with_prefs = provenance(None);
        with_prefs.purpose = Some(Purpose::AiTrain);
        with_prefs.site_preferences = Some(ResponseSitePreferences {
            content_usage: BTreeMap::from([("ai-use".to_owned(), false)]),
            tdm_reservation: Some(TdmReservation::Reserved),
        });
        let wire = serde_json::to_value(&with_prefs).unwrap();
        assert_eq!(wire["purpose"], serde_json::json!("ai-train"));
        assert_eq!(
            wire["site_preferences"],
            serde_json::json!({
                "content_usage": { "ai-use": false },
                "tdm_reservation": "reserved",
            })
        );
        assert_eq!(
            serde_json::from_value::<RecordProvenance>(wire).unwrap(),
            with_prefs
        );
    }
}
