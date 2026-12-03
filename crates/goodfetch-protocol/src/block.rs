//! Block causes (ADRs 0035, 0045 and 0048): the closed list of reasons a
//! site refused a page, a type both Products share (ADR 0095). Collie's
//! type is here, with Collie's values only, so a Collie program keeps
//! `decoy`, which only Foxhound's Frontier produces, as an unknown value;
//! Foxhound's own module has Foxhound's type, which adds it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::{Entries, ProtocolVersion, SharedType, SharedTypeValue};
use crate::open_value::UnknownValue;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// What an unknown cause means, in each Product's Block cause type.
pub(crate) const UNKNOWN_CAUSE: &str =
    "A cause a newer engine gives that this reader does not know.";

/// Why a site refused a page (ADR 0035), on the wire as written: Collie's
/// causes, which Foxhound's `foxhound::block::BlockCause` adds `decoy` to.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("open" = true), transform = crate::open_value::known_members)]
#[non_exhaustive]
pub enum BlockCause {
    /// A page that checks the browser before it lets it through.
    Challenge,
    /// A page that asks a person to prove they are human.
    Captcha,
    /// The site refused because too many requests came too fast.
    RateLimit,
    /// The site refused the address the request came from.
    IpBlock,
    /// The site asked to be paid for the page (ADR 0045).
    PaymentRequired,
    /// A wall that asks for consent before it shows the page (ADR 0048).
    ConsentRequired,
    /// A cause a newer engine gives that this reader does not know, kept as
    /// received (ADR 0079).
    #[serde(untagged)]
    #[schemars(skip)]
    Unknown(UnknownValue),
}

impl BlockCause {
    /// Its name on the wire.
    pub const fn as_str(&self) -> &str {
        match self {
            Self::Challenge => "challenge",
            Self::Captcha => "captcha",
            Self::RateLimit => "rate_limit",
            Self::IpBlock => "ip_block",
            Self::PaymentRequired => "payment_required",
            Self::ConsentRequired => "consent_required",
            Self::Unknown(cause) => cause.as_str(),
        }
    }

    /// What it means, the catalog's description of the value.
    pub const fn description(&self) -> &'static str {
        match self {
            Self::Challenge => "A page that checks the browser before it lets it through.",
            Self::Captcha => "A page that asks a person to prove they are human.",
            Self::RateLimit => "The site refused because too many requests came too fast.",
            Self::IpBlock => "The site refused the address the request came from.",
            Self::PaymentRequired => "The site asked to be paid for the page (ADR 0045).",
            Self::ConsentRequired => {
                "A wall that asks for consent before it shows the page (ADR 0048)."
            }
            Self::Unknown(_) => UNKNOWN_CAUSE,
        }
    }

    /// Its value of the shared type `block_cause`, for a module's entries.
    pub const fn shared_type_value(&'static self) -> SharedTypeValue {
        SharedTypeValue {
            shared_type: SharedType::BlockCause,
            name: self.as_str(),
            description: self.description(),
            arrived_in: ARRIVED_IN,
        }
    }

    /// Whether this Block cause retires a non-exempt Session pool Session
    /// (`challenge`, `captcha`, `rate_limit`, or `ip_block`; ADRs 0021, 0035,
    /// 0045, 0048, and 0056). `payment_required`, `consent_required`, and
    /// unknown causes never retire a Session.
    pub const fn retires_session(&self) -> bool {
        matches!(
            self,
            Self::Challenge | Self::Captcha | Self::RateLimit | Self::IpBlock
        )
    }
}

/// Collie's Block causes: every one but `decoy`.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[],
    events: &[],
    handler_requests: &[],
    error_codes: &[],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[],
    hook_stages: &[],
    shared_type_values: &[
        BlockCause::Challenge.shared_type_value(),
        BlockCause::Captcha.shared_type_value(),
        BlockCause::RateLimit.shared_type_value(),
        BlockCause::IpBlock.shared_type_value(),
        BlockCause::PaymentRequired.shared_type_value(),
        BlockCause::ConsentRequired.shared_type_value(),
    ],
};

#[cfg(test)]
mod tests;
