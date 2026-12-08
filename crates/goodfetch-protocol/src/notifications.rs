//! Notification channels as settings (ADRs 0027, 0028 and 0129; spec
//! #608): `notifications.channels.<name>.*` is one family per channel, each
//! entry a [`ChannelSettings`], set only in user configuration or an
//! Operator policy, the machine's own layers. A Recipe, a program's code, a
//! Run and a flag are refused with `setting_not_applicable` naming those
//! files, since a channel names a destination and the secrets that reach it.
//! A destination's URL and every credential are Secret references, never
//! the value itself.
//!
//! Size: one catalog module holding the Notification channel settings shapes,
//! validation, open event vocabulary, and subscription operations together so
//! `ENTRIES` and `CHANNEL_SHAPE` stay in one place.

use std::borrow::Cow;

use schemars::generate::SchemaSettings;
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::catalog::{
    Authority, Entries, Operation, OperationClass, OperationKind, ProtocolVersion, Reach, Setting,
    SharedType, SharedTypeValue, Stability, ValueKind, ValueShape, schema_of,
};
use crate::inline_value::{open_schema, open_value_type};
use crate::run::{Completeness, Lifecycle, RunAxes, Verdict};
use crate::secret_reference::{REFERENCE_PATTERN, SecretReference};

mod payload;

pub use payload::{
    FullNotification, NOTIFICATION_PAYLOAD_VERSION, NotificationData, NotificationPayload,
    ThinNotification, WEBHOOK_INVALID, WebhookInvalidDetails, WebhookInvalidReason,
};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// The channel types Goodfetch ships (spec #608): any other `type` is a
/// Notification channel Plugin's short name.
pub const BUILT_IN_TYPES: [&str; 7] = [
    "slack", "teams", "discord", "telegram", "email", "sns", "webhook",
];

/// The `type` of the `webhook` channel, which posts a Standard Webhooks
/// delivery.
pub const WEBHOOK: &str = "webhook";

/// The `type` of the `email` channel.
const EMAIL: &str = "email";

/// The `type` of the `sns` channel.
const SNS: &str = "sns";

/// What a `webhook` channel's delivery carries in its `data`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WebhookPayload {
    /// The whole message: its IDs, event, Product, title, text and link.
    #[default]
    Full,
    /// Its IDs and link only, which Integrations use (spec #608).
    Thin,
}

/// A `webhook` channel's keys.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelWebhook {
    /// The Secret reference of the Standard Webhooks signing secret, a
    /// `whsec_` key for `v1` or a `whsk_` key for `v2a`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(REFERENCE_PATTERN), extend("arrived_in" = "0.1"))]
    pub secret: Option<String>,
    /// What a delivery's `data` carries: `full` when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub payload: Option<WebhookPayload>,
}

/// The provider an `email` channel sends through.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EmailProvider {
    /// An SMTP server.
    Smtp,
    /// Amazon SES.
    Ses,
    /// Resend.
    Resend,
    /// Postmark.
    Postmark,
    /// SendGrid.
    Sendgrid,
    /// Mailgun.
    Mailgun,
}

/// How an SMTP connection is secured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SmtpSecurity {
    /// TLS from the first byte.
    Tls,
    /// A plain connection upgraded with `STARTTLS`.
    Starttls,
}

/// An `email` channel's SMTP server.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelSmtp {
    /// Its host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub host: Option<String>,
    /// Its port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub port: Option<u16>,
    /// How the connection is secured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub security: Option<SmtpSecurity>,
    /// The Secret reference of the user name it logs in with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(REFERENCE_PATTERN), extend("arrived_in" = "0.1"))]
    pub username: Option<String>,
    /// The Secret reference of its password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(REFERENCE_PATTERN), extend("arrived_in" = "0.1"))]
    pub password: Option<String>,
}

/// An `email` channel's Amazon SES settings: its AWS region, credentials
/// (Secret references) and optional endpoint URL override (such as a VPC
/// endpoint or local stand-in).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelSes {
    /// The AWS region, such as `eu-west-1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub region: Option<String>,
    /// The Secret reference of the AWS access key ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(REFERENCE_PATTERN), extend("arrived_in" = "0.1"))]
    pub access_key_id: Option<String>,
    /// The Secret reference of the AWS secret access key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(REFERENCE_PATTERN), extend("arrived_in" = "0.1"))]
    pub secret_access_key: Option<String>,
    /// Optional Secret reference of the AWS session token for temporary
    /// credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(REFERENCE_PATTERN), extend("arrived_in" = "0.1"))]
    pub session_token: Option<String>,
    /// Optional SES endpoint URL override (such as a VPC endpoint or local
    /// stand-in; plain `http:` is allowed only on loopback); defaults to
    /// `https://email.<region>.amazonaws.com`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(
        length(max = 2048),
        pattern(AWS_ENDPOINT_PATTERN),
        extend("arrived_in" = "0.1")
    )]
    pub endpoint: Option<String>,
}

/// An `email` channel's Mailgun domain and region.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelMailgun {
    /// The sending domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub domain: Option<String>,
    /// The region its domain lives in: `us` when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub region: Option<MailgunRegion>,
}

/// The Mailgun region a sending domain lives in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MailgunRegion {
    /// The United States, at `api.mailgun.net`.
    Us,
    /// The European Union, at `api.eu.mailgun.net`.
    Eu,
}

/// An `email` channel's keys.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelEmail {
    /// The provider it sends through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub provider: Option<EmailProvider>,
    /// The addresses it sends to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub to: Option<Vec<String>>,
    /// The address it sends from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub from: Option<String>,
    /// The SMTP server, for the `smtp` provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub smtp: Option<ChannelSmtp>,
    /// The SES region, for the `ses` provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub ses: Option<ChannelSes>,
    /// The Secret reference of the provider's API key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(REFERENCE_PATTERN), extend("arrived_in" = "0.1"))]
    pub api_key: Option<String>,
    /// The Mailgun domain and region, for the `mailgun` provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub mailgun: Option<ChannelMailgun>,
}

/// A `telegram` channel's keys.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelTelegram {
    /// The chat it posts to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub chat_id: Option<String>,
    /// The Secret reference of the bot's token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(REFERENCE_PATTERN), extend("arrived_in" = "0.1"))]
    pub bot_token: Option<String>,
}

/// An `sns` channel's topic, AWS credentials (Secret references) and optional
/// endpoint URL override (#3680, #3955).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelSns {
    /// The topic's ARN.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub topic_arn: Option<String>,
    /// The topic's AWS region.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub region: Option<String>,
    // Issue #3955 names AWS credentials and endpoint identically on
    // `ChannelSes` and `ChannelSns`; `#[serde(deny_unknown_fields)]`
    // prevents `#[serde(flatten)]`, so these flat fields stay inline.
    // jscpd:ignore-start
    /// The Secret reference of the AWS access key ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(REFERENCE_PATTERN), extend("arrived_in" = "0.1"))]
    pub access_key_id: Option<String>,
    /// The Secret reference of the AWS secret access key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(REFERENCE_PATTERN), extend("arrived_in" = "0.1"))]
    pub secret_access_key: Option<String>,
    /// Optional Secret reference of the AWS session token for temporary
    /// credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(REFERENCE_PATTERN), extend("arrived_in" = "0.1"))]
    pub session_token: Option<String>,
    /// Optional SNS endpoint URL override (such as a VPC endpoint or local
    /// stand-in; plain `http:` is allowed only on loopback); defaults to
    /// `https://sns.<region>.amazonaws.com/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(
        length(max = 2048),
        pattern(AWS_ENDPOINT_PATTERN),
        extend("arrived_in" = "0.1")
    )]
    pub endpoint: Option<String>,
    // jscpd:ignore-end
}

/// One Notification channel, the entry of its name in
/// `notifications.channels` (spec #608).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelSettings {
    /// One of [`BUILT_IN_TYPES`] or a Notification channel Plugin's short
    /// name; left out for a program's own SDK handler of the entry's name.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub channel_type: Option<String>,
    /// The Secret reference of its destination's URL: a Slack, Teams or
    /// Discord webhook's, or a `webhook` channel's receiver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(REFERENCE_PATTERN), extend("arrived_in" = "0.1"))]
    pub url: Option<String>,
    /// The events it receives: the attention set when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub events: Option<Vec<String>>,
    /// The Runs it hears of: `all`, the default, or `tagged:<tag>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(RUNS_PATTERN), extend("arrived_in" = "0.1"))]
    pub runs: Option<String>,
    /// An `email` channel's keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub email: Option<ChannelEmail>,
    /// A `telegram` channel's keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub telegram: Option<ChannelTelegram>,
    /// An `sns` channel's keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sns: Option<ChannelSns>,
    /// A `webhook` channel's keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub webhook: Option<ChannelWebhook>,
}

/// What `runs` holds.
const RUNS_PATTERN: &str = "^(all|tagged:.+)$";

/// Maximum byte length of an AWS Notification channel endpoint override URL
/// (`email.ses.endpoint` or `sns.endpoint`), keeping constructed request URIs
/// well below `http::uri::MAX_LEN` (65,535 bytes).
pub const MAX_AWS_ENDPOINT_LEN: usize = 2048;

/// What `email.ses.endpoint` and `sns.endpoint` hold in JSON Schema: an
/// `http://` or `https://` URL with a non-empty authority, no embedded
/// credentials, no query or fragment, and no whitespace. Rust validation
/// further restricts plain `http://` to loopback hosts.
const AWS_ENDPOINT_PATTERN: &str = "^https?://[^/?#@\\s]+(/[^?#\\s]*)?$";

impl ChannelSettings {
    /// Reads `value` as a channel's entry.
    ///
    /// # Errors
    ///
    /// What is wrong with it, never repeating a Secret reference's place's
    /// text, since a value given there may be the secret itself.
    pub fn read(value: &Value) -> Result<Self, String> {
        let settings: Self = serde_json::from_value(value.clone())
            .map_err(|error| format!("expected a Notification channel's entry: {error}"))?;
        if settings.channel_type.as_deref() == Some("") {
            return Err("a Notification channel's `type` is not empty".to_owned());
        }
        if let Some(runs) = settings.runs.as_deref()
            && runs != "all"
            && runs.strip_prefix("tagged:").is_none_or(str::is_empty)
        {
            return Err(format!(
                "a Notification channel's `runs` is `all` or `tagged:<tag>`, found `{runs}`"
            ));
        }
        let email = settings.email.as_ref();
        let smtp = email.and_then(|email| email.smtp.as_ref());
        let ses = email.and_then(|email| email.ses.as_ref());
        let sns = settings.sns.as_ref();
        let references = [
            ("url", settings.url.as_deref()),
            (
                "webhook.secret",
                settings
                    .webhook
                    .as_ref()
                    .and_then(|webhook| webhook.secret.as_deref()),
            ),
            (
                "email.api_key",
                email.and_then(|email| email.api_key.as_deref()),
            ),
            (
                "email.smtp.username",
                smtp.and_then(|smtp| smtp.username.as_deref()),
            ),
            (
                "email.smtp.password",
                smtp.and_then(|smtp| smtp.password.as_deref()),
            ),
            (
                "email.ses.access_key_id",
                ses.and_then(|ses| ses.access_key_id.as_deref()),
            ),
            (
                "email.ses.secret_access_key",
                ses.and_then(|ses| ses.secret_access_key.as_deref()),
            ),
            (
                "email.ses.session_token",
                ses.and_then(|ses| ses.session_token.as_deref()),
            ),
            (
                "telegram.bot_token",
                settings
                    .telegram
                    .as_ref()
                    .and_then(|telegram| telegram.bot_token.as_deref()),
            ),
            (
                "sns.access_key_id",
                sns.and_then(|sns| sns.access_key_id.as_deref()),
            ),
            (
                "sns.secret_access_key",
                sns.and_then(|sns| sns.secret_access_key.as_deref()),
            ),
            (
                "sns.session_token",
                sns.and_then(|sns| sns.session_token.as_deref()),
            ),
        ];
        for (key, text) in references {
            reference(key, text)?;
        }
        aws_endpoint(
            "email.ses.endpoint",
            ses.and_then(|ses| ses.endpoint.as_deref()),
        )?;
        aws_endpoint("sns.endpoint", sns.and_then(|sns| sns.endpoint.as_deref()))?;
        if settings.channel_type.as_deref() == Some(WEBHOOK) {
            webhook_needs(&settings)?;
        }
        if settings.channel_type.as_deref() == Some(EMAIL) {
            email_needs(settings.email.as_ref())?;
        }
        if settings.channel_type.as_deref() == Some(SNS) {
            sns_needs(settings.sns.as_ref())?;
        }
        Ok(settings)
    }

    /// For a configured `webhook` channel, returns its destination URL Secret
    /// reference, signing-secret reference, and payload form (`Full` by default).
    #[must_use]
    pub fn webhook_delivery(&self) -> Option<(&str, &str, WebhookPayload)> {
        if self.channel_type.as_deref() != Some(WEBHOOK) {
            return None;
        }
        let url = self.url.as_deref()?;
        let webhook = self.webhook.as_ref()?;
        let secret = webhook.secret.as_deref()?;
        Some((url, secret, webhook.payload.unwrap_or_default()))
    }
}

/// Whether a `webhook` channel's keys name its URL and signing-secret
/// references, or the first key it misses.
fn webhook_needs(settings: &ChannelSettings) -> Result<(), String> {
    if settings.url.is_none() {
        return Err(
            "a `webhook` channel names its `url`, a Secret reference such as `env:HOOK_URL`"
                .to_owned(),
        );
    }
    if settings
        .webhook
        .as_ref()
        .is_none_or(|webhook| webhook.secret.is_none())
    {
        return Err(
            "a `webhook` channel names its `webhook.secret`, a Secret reference such as `env:HOOK_SECRET`"
                .to_owned(),
        );
    }
    Ok(())
}

/// Whether an `email` channel's keys name its provider, its addresses and
/// what its provider sends with, or the first key it misses.
fn email_needs(email: Option<&ChannelEmail>) -> Result<(), String> {
    let missing = |key: &str, example: &str| {
        Err(format!(
            "an `email` channel names its `{key}`, such as {example}"
        ))
    };
    let Some((email, provider)) = email.and_then(|email| Some((email, email.provider?))) else {
        return missing("email.provider", "`smtp`, `ses` or `resend`");
    };
    if email.to.as_ref().is_none_or(Vec::is_empty) {
        return missing("email.to", "`[\"ops@example.com\"]`");
    }
    if email.from.is_none() {
        return missing("email.from", "`goodfetch@example.com`");
    }
    match provider {
        EmailProvider::Smtp if email.smtp.as_ref().is_none_or(|smtp| smtp.host.is_none()) => {
            missing("email.smtp.host", "`smtp.example.com`")
        }
        EmailProvider::Ses if email.ses.as_ref().is_none_or(|ses| ses.region.is_none()) => {
            missing("email.ses.region", "`eu-west-1`")
        }
        EmailProvider::Ses
            if email
                .ses
                .as_ref()
                .is_none_or(|ses| ses.access_key_id.is_none()) =>
        {
            missing("email.ses.access_key_id", "`env:SES_ACCESS_KEY_ID`")
        }
        EmailProvider::Ses
            if email
                .ses
                .as_ref()
                .is_none_or(|ses| ses.secret_access_key.is_none()) =>
        {
            missing("email.ses.secret_access_key", "`env:SES_SECRET_ACCESS_KEY`")
        }
        EmailProvider::Resend
        | EmailProvider::Postmark
        | EmailProvider::Sendgrid
        | EmailProvider::Mailgun
            if email.api_key.is_none() =>
        {
            missing("email.api_key", "`env:EMAIL_API_KEY`")
        }
        EmailProvider::Mailgun
            if email
                .mailgun
                .as_ref()
                .is_none_or(|mailgun| mailgun.domain.is_none()) =>
        {
            missing("email.mailgun.domain", "`mg.example.com`")
        }
        EmailProvider::Smtp
        | EmailProvider::Ses
        | EmailProvider::Resend
        | EmailProvider::Postmark
        | EmailProvider::Sendgrid
        | EmailProvider::Mailgun => Ok(()),
    }
}

/// Whether an `sns` channel's keys name its topic ARN, region and AWS
/// credential Secret references, or the first key it misses.
fn sns_needs(sns: Option<&ChannelSns>) -> Result<(), String> {
    let missing = |key: &str, example: &str| {
        Err(format!(
            "an `sns` channel names its `{key}`, such as {example}"
        ))
    };
    let Some(sns) = sns else {
        return missing(
            "sns.topic_arn",
            "`arn:aws:sns:eu-west-1:123456789012:goodfetch`",
        );
    };
    if sns.topic_arn.is_none() {
        return missing(
            "sns.topic_arn",
            "`arn:aws:sns:eu-west-1:123456789012:goodfetch`",
        );
    }
    if sns.region.is_none() {
        return missing("sns.region", "`eu-west-1`");
    }
    if sns.access_key_id.is_none() {
        return missing("sns.access_key_id", "`env:SNS_ACCESS_KEY_ID`");
    }
    if sns.secret_access_key.is_none() {
        return missing("sns.secret_access_key", "`env:SNS_SECRET_ACCESS_KEY`");
    }
    Ok(())
}

/// Whether `text`, the value of the key `key` names, is a Secret reference
/// when given, or why not, never repeating it.
fn reference(key: &str, text: Option<&str>) -> Result<(), String> {
    match text.map(SecretReference::parse) {
        Some(Err(error)) => Err(format!(
            "a Notification channel's `{key}` is a Secret reference such as `env:NAME`: {error}; a value is never taken in its place"
        )),
        None | Some(Ok(_)) => Ok(()),
    }
}

/// Whether `text`, the value of an AWS endpoint override (`email.ses.endpoint`
/// or `sns.endpoint`), is an `https:` URL (or plain `http:` on loopback) with
/// a non-empty host, valid optional port, no embedded credentials, no query or
/// fragment, no whitespace/control/disallowed URI characters, and at most
/// [`MAX_AWS_ENDPOINT_LEN`] bytes. Never repeats `text` on error.
fn aws_endpoint(key: &str, text: Option<&str>) -> Result<(), String> {
    let Some(raw) = text else {
        return Ok(());
    };
    let refused = |detail: &str| {
        Err(format!(
            "a Notification channel's `{key}` must be an `https:` URL (or plain `http:` on loopback) with a host, no credentials, no query or fragment, and at most {MAX_AWS_ENDPOINT_LEN} bytes: {detail}"
        ))
    };
    if raw.len() > MAX_AWS_ENDPOINT_LEN {
        return refused("endpoint exceeds maximum length");
    }
    if raw.bytes().any(|byte| {
        !byte.is_ascii_graphic()
            || matches!(
                byte,
                b'?' | b'#' | b'\\' | b'<' | b'>' | b'"' | b'{' | b'}' | b'|' | b'^' | b'`'
            )
    }) {
        return refused("endpoint contains disallowed characters, query, fragment, or whitespace");
    }
    let (is_https, rest) = if let Some(rest) = raw.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = raw.strip_prefix("http://") {
        (false, rest)
    } else {
        return refused("scheme must be `https://` (or `http://` on loopback)");
    };
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, Some(path)),
        None => (rest, None),
    };
    if authority.is_empty() || authority.contains('@') {
        return refused("authority must name a host without embedded credentials");
    }
    if path.is_some_and(|path| path.contains('[') || path.contains(']')) {
        return refused("path contains unencoded brackets");
    }
    let Some(is_loopback) = parse_endpoint_authority(authority) else {
        return refused("host or port is invalid");
    };
    if !is_https && !is_loopback {
        return refused(
            "plain `http:` is allowed only for a loopback address (`localhost`, `127.0.0.0/8`, or `[::1]`)",
        );
    }
    Ok(())
}

/// Validates an endpoint URL authority (`host[:port]` or `[ipv6][:port]`) and
/// returns whether its host is loopback (`localhost`, `127.0.0.0/8`, or `[::1]`).
fn parse_endpoint_authority(authority: &str) -> Option<bool> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let (addr, after_close) = after_open.split_once(']')?;
        let ip: std::net::Ipv6Addr = addr.parse().ok()?;
        validate_optional_port(after_close)?;
        return Some(ip.is_loopback());
    }
    if authority.contains('[') || authority.contains(']') {
        return None;
    }
    let (host, after_host) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if let Some(port) = after_host {
        validate_port(port)?;
    }
    if host.is_empty()
        || host.starts_with('.')
        || host.contains("..")
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
    {
        return None;
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Some(true);
    }
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        return Some(ip.is_loopback());
    }
    Some(false)
}

fn validate_optional_port(after_close: &str) -> Option<()> {
    if after_close.is_empty() {
        return Some(());
    }
    let port = after_close.strip_prefix(':')?;
    validate_port(port)
}

fn validate_port(port: &str) -> Option<()> {
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let _: u16 = port.parse().ok()?;
    Some(())
}

impl crate::catalog::SettingJson for ChannelSettings {
    fn into_setting_json(self) -> Value {
        crate::catalog::shape_json(self)
    }
}

/// A value of `notifications.channels`: one channel's entry.
pub const CHANNEL_SHAPE: ValueShape = ValueShape {
    name: "NotificationChannelSettings",
    check: |value| ChannelSettings::read(value).map(drop),
    schema: || {
        let schema = SchemaSettings::draft2020_12()
            .with(|settings| settings.inline_subschemas = true)
            .into_generator()
            .into_root_schema_for::<ChannelSettings>();
        let mut schema = serde_json::to_value(schema).expect("invariant: a JSON Schema is JSON");
        if let Some(object) = schema.as_object_mut() {
            object.remove("$schema");
            object.remove("title");
        }
        schema
    },
    // The first gives every key a value: the settings corpus of a
    // format's compatibility set takes a map's entry from it alone.
    examples: || {
        vec![
            json!({
                "type": "email",
                "url": "env:CHANNEL_URL",
                "events": ["run_failed", "human_pause_waiting"],
                "runs": "tagged:nightly",
                "email": {
                    "provider": "smtp",
                    "to": ["ops@example.com"],
                    "from": "goodfetch@example.com",
                    "smtp": {
                        "host": "smtp.example.com",
                        "port": 465,
                        "security": "tls",
                        "username": "env:SMTP_USER",
                        "password": "env:SMTP_PASSWORD",
                    },
                    "ses": {
                        "region": "eu-west-1",
                        "access_key_id": "env:SES_ACCESS_KEY_ID",
                        "secret_access_key": "env:SES_SECRET_ACCESS_KEY",
                        "session_token": "env:SES_SESSION_TOKEN",
                        "endpoint": "https://email.eu-west-1.amazonaws.com",
                    },
                    "api_key": "env:EMAIL_API_KEY",
                    "mailgun": { "domain": "mg.example.com", "region": "eu" },
                },
                "telegram": { "chat_id": "-1001234567890", "bot_token": "env:TELEGRAM_TOKEN" },
                "sns": {
                    "topic_arn": "arn:aws:sns:eu-west-1:123456789012:goodfetch",
                    "region": "eu-west-1",
                    "access_key_id": "env:SNS_ACCESS_KEY_ID",
                    "secret_access_key": "env:SNS_SECRET_ACCESS_KEY",
                    "session_token": "env:SNS_SESSION_TOKEN",
                    "endpoint": "https://sns.eu-west-1.amazonaws.com",
                },
                "webhook": { "secret": "env:HOOK_SECRET", "payload": "thin" },
            }),
            json!({
                "type": "webhook",
                "url": "env:HOOK_URL",
                "webhook": { "secret": "env:HOOK_SECRET" },
            }),
            json!({
                "type": "slack",
                "url": "env:SLACK_WEBHOOK_URL",
                "runs": "all",
            }),
            json!({ "type": "pagerduty" }),
            json!({}),
        ]
    },
};

fn no_channels() -> Value {
    json!({})
}

/// `notifications.channels` (ADRs 0027 and 0129; spec #608).
pub const NOTIFICATIONS_CHANNELS: Setting = Setting {
    name: "notifications.channels",
    description: "The Notification channels the engine sends a Run's and a Schedule's Notifications to, each by its name, as `notifications.channels.<name>.*`: `type`, `slack`, `teams` (Workflows webhooks only), `discord`, `telegram`, `email`, `sns` or `webhook`, or a Notification channel Plugin's short name, left out for a program's own SDK handler of that name; `url`, the Secret reference of a Slack, Teams, Discord or webhook destination; `events`, the events it receives, the attention set when left out; `runs`, `all` (the default) or `tagged:<tag>`; and `email`, `telegram`, `sns` and `webhook`, which only their types take. A URL and every credential, `webhook.secret` included, is a Secret reference: a value given in its place is refused with `setting_invalid`. Each destination is an Operator-configured endpoint, so `egress.no_private_endpoints` refuses a private one. None by default. Set only in user configuration or an Operator policy: a project file, a Recipe, a program's code, a Run and a flag are refused with `setting_not_applicable`.",
    kind: ValueKind::Map(&ValueKind::Shape(&CHANNEL_SHAPE)),
    default: no_channels,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

open_value_type!(
    /// A Notification event's `snake_case` name (ADRs 0027 and 0029), such
    /// as `run_failed`: one of Collie's, or Foxhound's or a newer engine's,
    /// which a reader keeps as received (ADRs 0079 and 0095).
    NotificationEvent,
    "a Notification event's name"
);

/// Defines each Collie event as an associated constant of
/// [`NotificationEvent`] and as a value of the catalog's open value list.
macro_rules! collie_events {
    ($($constant:ident = $name:literal: $description:literal;)*) => {
        impl NotificationEvent {
            $(
                #[doc = $description]
                pub const $constant: Self = Self::from_static($name);
            )*

            /// Collie's events.
            pub const COLLIE: &[Self] = &[$(Self::$constant),*];
        }

        /// Collie's events in the catalog's open value list.
        const EVENT_VALUES: &[SharedTypeValue] = &[$(
            SharedTypeValue {
                shared_type: SharedType::NotificationEvent,
                name: $name,
                description: $description,
                arrived_in: ARRIVED_IN,
            },
        )*];
    };
}

collie_events! {
    RUN_STARTED = "run_started": "A Run started.";
    RUN_FINISHED = "run_finished": "A Run finished.";
    RUN_FAILED = "run_failed": "A Run ended on an error.";
    RUN_STOPPED = "run_stopped": "A Run was stopped, by a Limit, a person or a program.";
    VERDICT_REJECTED = "verdict_rejected": "A Run's success check rejected its result.";
    VERDICT_NEEDS_REVIEW = "verdict_needs_review": "A Run's result waits for a person's review.";
    RUN_INCOMPLETE = "run_incomplete": "A Run ended with its Completeness `incomplete`.";
    EFFECT_UNCERTAIN = "effect_uncertain": "A Run reported an Effect whose outcome is uncertain.";
    RECONCILIATION_REQUESTED = "reconciliation_requested": "A person is asked to reconcile an uncertain Effect.";
    EFFECT_RECONCILED = "effect_reconciled": "An uncertain Effect was reconciled.";
    APPROVAL_REQUESTED = "approval_requested": "A Run waits for a person's approval.";
    HUMAN_PAUSE_WAITING = "human_pause_waiting": "A Human pause waits for a person, with a link to the Live view.";
    LIMIT_THRESHOLD = "limit_threshold": "A Limit reached its warning threshold.";
    SCHEDULE_AUTO_PAUSED = "schedule_auto_paused": "A Schedule paused itself.";
    SCHEDULE_OCCURRENCES_SKIPPED = "schedule_occurrences_skipped": "A Limit skipped a Schedule's occurrences, notified once per period.";
    SCHEDULE_OCCURRENCES_MISSED = "schedule_occurrences_missed": "A Schedule's occurrences were missed, notified once per wake.";
    IDENTITY_COOKIE_EXPIRY = "identity_cookie_expiry": "A Saved identity's earliest cookie expiry entered its warning window.";
    QUARANTINED = "quarantined": "Code mode or a Plugin was quarantined.";
}

impl JsonSchema for NotificationEvent {
    fn schema_name() -> Cow<'static, str> {
        "NotificationEvent".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        let values: Vec<(String, &str)> = EVENT_VALUES
            .iter()
            .map(|value| (value.name.to_owned(), value.description))
            .collect();
        open_schema(
            "A Notification event's `snake_case` name: one of Collie's, or another Product's or a newer engine's, which a reader keeps as received.",
            &values,
        )
    }
}

impl NotificationEvent {
    /// The attention set: the Collie events a channel with no `events` receives
    /// (ADRs 0027, 0029 and 0095), what needs a person rather than what went
    /// well. Foxhound's own attention-set additions live in
    /// `goodfetch_protocol::foxhound::notifications::ATTENTION`.
    pub const ATTENTION: [Self; 13] = [
        Self::RUN_FAILED,
        Self::RUN_STOPPED,
        Self::VERDICT_REJECTED,
        Self::VERDICT_NEEDS_REVIEW,
        Self::RUN_INCOMPLETE,
        Self::EFFECT_UNCERTAIN,
        Self::RECONCILIATION_REQUESTED,
        Self::APPROVAL_REQUESTED,
        Self::HUMAN_PAUSE_WAITING,
        Self::LIMIT_THRESHOLD,
        Self::SCHEDULE_AUTO_PAUSED,
        Self::IDENTITY_COOKIE_EXPIRY,
        Self::QUARANTINED,
    ];

    /// The events a Run's end raises, from its axes as it ended (ADR
    /// 0029): its Lifecycle's, then a `rejected` or `needs_review`
    /// Verdict's and an `incomplete` Completeness's; none while it runs.
    #[must_use]
    pub fn of_run_end(axes: &RunAxes) -> Vec<Self> {
        let lifecycle = match axes.lifecycle {
            Lifecycle::Running => return Vec::new(),
            Lifecycle::Finished => Self::RUN_FINISHED,
            Lifecycle::Stopped => Self::RUN_STOPPED,
            Lifecycle::Failed => Self::RUN_FAILED,
        };
        let verdict = match axes.verdict {
            Some(Verdict::Rejected) => Some(Self::VERDICT_REJECTED),
            Some(Verdict::NeedsReview) => Some(Self::VERDICT_NEEDS_REVIEW),
            _ => None,
        };
        let completeness =
            (axes.completeness == Some(Completeness::Incomplete)).then_some(Self::RUN_INCOMPLETE);
        [Some(lifecycle), verdict, completeness]
            .into_iter()
            .flatten()
            .collect()
    }
}

/// The resolved delivery target of a [`ChannelSettings`] entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelTarget<'a> {
    /// A `webhook` channel with its URL and signing secret references.
    Webhook {
        /// The Secret reference of the destination URL.
        url: &'a str,
        /// The Secret reference of the signing secret.
        secret: &'a str,
        /// The payload shape (`full` by default).
        payload: WebhookPayload,
    },
    /// A `telegram` channel with its chat ID and bot token reference.
    Telegram {
        /// The chat ID to post to.
        chat_id: &'a str,
        /// The Secret reference of the bot token.
        bot_token: &'a str,
    },
    /// A `slack` channel with its webhook URL reference.
    Slack {
        /// The Secret reference of the webhook URL.
        url: &'a str,
    },
    /// A `teams` channel with its webhook URL reference.
    Teams {
        /// The Secret reference of the webhook URL.
        url: &'a str,
    },
    /// A `discord` channel with its webhook URL reference.
    Discord {
        /// The Secret reference of the webhook URL.
        url: &'a str,
    },
    /// An `email` channel with its provider configuration.
    Email(&'a ChannelEmail),
    /// An `sns` channel with its topic, region and AWS credentials.
    Sns(&'a ChannelSns),
    /// A built-in channel type whose required fields are missing.
    Incomplete,
    /// Any other channel type (a Plugin short name).
    Other(&'a str),
}

/// Event names Foxhound adds to the default attention set (kept in sync with
/// `crate::foxhound::notifications::ATTENTION` by a unit test there, so this
/// module stays free of a `notifications -> foxhound` import).
const FOXHOUND_ATTENTION_NAMES: [&str; 3] = ["sink_failed", "sink_behind", "sink_auth_expired"];

/// Whether `event` belongs to the default attention set for `product`:
/// Collie's 13 attention events for both Products, plus Foxhound's Sink
/// attention events when `product` is [`Product::Foxhound`] (ADRs 0027, 0029
/// and 0095).
#[must_use]
pub fn is_attention_for(event: NotificationEvent, product: crate::catalog::Product) -> bool {
    NotificationEvent::ATTENTION.contains(&event)
        || (product == crate::catalog::Product::Foxhound
            && FOXHOUND_ATTENTION_NAMES.contains(&event.as_str()))
}

/// Whether `event` belongs to any Product's default attention set (ADRs 0027,
/// 0029 and 0095). Kept as a free function rather than on
/// [`NotificationEvent`] so Collie's SDK surface stays Collie-only.
#[must_use]
pub fn is_default_attention(event: NotificationEvent) -> bool {
    NotificationEvent::ATTENTION.contains(&event)
        || FOXHOUND_ATTENTION_NAMES.contains(&event.as_str())
}

impl ChannelSettings {
    /// Whether the channel receives `event`: one its `events` names, or
    /// one of the attention set when it names none.
    #[must_use]
    pub fn receives(&self, event: NotificationEvent) -> bool {
        match &self.events {
            Some(events) => events.iter().any(|name| name == event.as_str()),
            None => NotificationEvent::ATTENTION.contains(&event),
        }
    }

    /// Resolves this channel's configured delivery target, or `None` when no
    /// channel `type` is set (an SDK-only handler).
    #[must_use]
    pub fn target(&self) -> Option<ChannelTarget<'_>> {
        match self.channel_type.as_deref()? {
            "webhook" => {
                let (Some(url), Some(webhook)) = (self.url.as_deref(), self.webhook.as_ref())
                else {
                    return Some(ChannelTarget::Incomplete);
                };
                let Some(secret) = webhook.secret.as_deref() else {
                    return Some(ChannelTarget::Incomplete);
                };
                Some(ChannelTarget::Webhook {
                    url,
                    secret,
                    payload: webhook.payload.unwrap_or(WebhookPayload::Full),
                })
            }
            "telegram" => {
                let Some(telegram) = self.telegram.as_ref() else {
                    return Some(ChannelTarget::Incomplete);
                };
                let (Some(chat_id), Some(bot_token)) =
                    (telegram.chat_id.as_deref(), telegram.bot_token.as_deref())
                else {
                    return Some(ChannelTarget::Incomplete);
                };
                Some(ChannelTarget::Telegram { chat_id, bot_token })
            }
            "slack" => Some(
                self.url
                    .as_deref()
                    .map_or(ChannelTarget::Incomplete, |url| ChannelTarget::Slack {
                        url,
                    }),
            ),
            "teams" => Some(
                self.url
                    .as_deref()
                    .map_or(ChannelTarget::Incomplete, |url| ChannelTarget::Teams {
                        url,
                    }),
            ),
            "discord" => Some(
                self.url
                    .as_deref()
                    .map_or(ChannelTarget::Incomplete, |url| ChannelTarget::Discord {
                        url,
                    }),
            ),
            "email" => Some(
                self.email
                    .as_ref()
                    .map_or(ChannelTarget::Incomplete, ChannelTarget::Email),
            ),
            "sns" => Some(
                self.sns
                    .as_ref()
                    .map_or(ChannelTarget::Incomplete, ChannelTarget::Sns),
            ),
            other => Some(ChannelTarget::Other(other)),
        }
    }

    /// Whether the channel receives `event` on `product`: one its `events`
    /// names, or `product`'s default attention set when it names none.
    #[must_use]
    pub fn receives_for(&self, event: NotificationEvent, product: crate::catalog::Product) -> bool {
        match &self.events {
            Some(events) => events.iter().any(|name| name == event.as_str()),
            None => is_attention_for(event, product),
        }
    }
}

/// What `notification.subscribe` takes (ADR 0027; spec #608, issue 1403):
/// registers a `webhook` channel named for an Integration's trigger with a
/// thin payload and a signing secret returned once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NotificationSubscribeParams {
    /// The webhook channel name (named for the Integration's trigger).
    pub channel: String,
    /// The webhook destination URL; checked against ADR 0017's endpoint rule.
    pub url: String,
    /// The Notification events this subscription receives; attention set when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub events: Option<Vec<NotificationEvent>>,
}

/// What `notification.subscribe` answers (ADR 0027; spec #608, issue 1403).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NotificationSubscribeResult {
    /// The subscribed channel name.
    pub channel: String,
    /// Whether this call created a new subscription (`false` on idempotent repeat).
    pub created: bool,
    /// The Standard Webhooks `whsec_` signing secret, returned once when `created` is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub secret: Option<String>,
}

/// What `notification.unsubscribe` takes (ADR 0027; spec #608, issue 1403).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NotificationUnsubscribeParams {
    /// The webhook channel name to remove.
    pub channel: String,
}

/// What `notification.unsubscribe` answers (ADR 0027; spec #608, issue 1403).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NotificationUnsubscribeResult {
    /// The channel name.
    pub channel: String,
    /// Whether a subscription was removed (`false` when already absent).
    pub removed: bool,
}

/// `notification.subscribe` (ADR 0027; spec #608, issue 1403).
pub const NOTIFICATION_SUBSCRIBE: Operation = Operation {
    name: "notification.subscribe",
    description: "Registers a `webhook` Notification channel named for an Integration's trigger with a thin payload and a Standard Webhooks signing secret returned once on creation. Idempotent when called again for the same channel; the destination URL passes ADR 0017's endpoint rule, so `egress.no_private_endpoints` refuses a private address. Offered on the HTTP listener and the CLI, and kept off every agent surface.",
    class: OperationClass::IdempotentWrite,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<NotificationSubscribeParams>,
    result: schema_of::<NotificationSubscribeResult>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Stable,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `notification.unsubscribe` (ADR 0027; spec #608, issue 1403).
pub const NOTIFICATION_UNSUBSCRIBE: Operation = Operation {
    name: "notification.unsubscribe",
    description: "Removes a `webhook` Notification channel registered by `notification.subscribe`. Idempotent when the channel is already absent. Offered on the HTTP listener and the CLI, and kept off every agent surface.",
    class: OperationClass::IdempotentWrite,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<NotificationUnsubscribeParams>,
    result: schema_of::<NotificationUnsubscribeResult>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Stable,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Notifications' entries: their settings, operations, Collie's events and the error
/// a verification helper raises.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[NOTIFICATION_SUBSCRIBE, NOTIFICATION_UNSUBSCRIBE],
    events: &[],
    handler_requests: &[],
    error_codes: &[WEBHOOK_INVALID],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[NOTIFICATIONS_CHANNELS],
    hook_stages: &[],
    shared_type_values: EVENT_VALUES,
};

#[cfg(test)]
mod tests;
