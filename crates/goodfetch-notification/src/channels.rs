//! Canonical Notification channel construction from `notifications.channels`
//! settings (ADRs 0027, 0033 and 0129; spec #608, issue 3955).
//!
//! Resolves every channel's Secret references through the Run's (or engine's)
//! [`RunSecrets`] and constructs the real built-in (`webhook`, `email` for all
//! six providers, `slack`, `teams`, `discord`, `telegram`, `sns`) or Plugin /
//! SDK-handler channel (`notification.send`) so engine-level dispatchers, Sink
//! notifications and Run-end observers share one canonical builder.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use goodfetch_engine::CallError;
use goodfetch_engine::aws_signing::Credentials;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_engine::plugin_kinds::notification::{
    ProcessNotificationChannel, SdkNotificationChannel,
};
use goodfetch_engine::plugin_kinds::run_plugins::RunPlugins;
use goodfetch_engine::plugin_kinds::{Accounts, PluginCall, SdkHandlers, deadline_for};
use goodfetch_engine::run_state::RunStateError;
use goodfetch_engine::sandbox_probe::SandboxProbe;
use goodfetch_engine::secrets::{Purpose, RunSecrets};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::webhook_signing::{EndpointId, Scheme, Signer, SigningKey};
use goodfetch_protocol::notifications::{
    ChannelEmail, ChannelSes, ChannelSettings, ChannelSns, ChannelTarget, EmailProvider,
    MailgunRegion, NOTIFICATIONS_CHANNELS, SmtpSecurity, WebhookPayload,
};
use goodfetch_protocol::plugin::PluginKindName;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::secret_reference::SecretReference;
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

use crate::api;
use crate::chat::Chat;
use crate::driver::{Channel, Driver};
use crate::email::{
    Address, Email, Login, Mailgun, Postmark, Provider, Resend, Sendgrid, Ses, Smtp,
};
use crate::ledger::Entry;
use crate::message::Message;
use crate::plugin_channel::{PluginChannel, PluginNotificationCall};
use crate::rate_limit::RateLimit;
use crate::sns::Sns;
use crate::webhook::Webhook;

/// Optional base URL overrides for hosted Notification providers whose API URLs
/// are fixed in production (`resend`, `postmark`, `sendgrid`, `mailgun`,
/// `telegram`). Production callers leave every field `None`; tests inject local
/// stand-in servers here.
#[derive(Clone, Debug, Default)]
pub struct ProviderEndpoints {
    /// Override for Resend's base URL (`https://api.resend.com`).
    pub resend: Option<Url>,
    /// Override for Postmark's base URL (`https://api.postmarkapp.com`).
    pub postmark: Option<Url>,
    /// Override for SendGrid's base URL (`https://api.sendgrid.com`).
    pub sendgrid: Option<Url>,
    /// Override for Mailgun's base URL (`https://api.mailgun.net` / `api.eu.mailgun.net`).
    pub mailgun: Option<Url>,
    /// Override for Telegram's Bot API base URL (`https://api.telegram.org`).
    pub telegram: Option<Url>,
}

/// Optional Plugin / SDK-handler runtime context for building non-built-in
/// Notification channels (`notification.send`, issue 1023).
pub struct PluginChannelContext<'a> {
    /// Resolved settings used for Plugin startup and `timeout.plugin`.
    pub resolved: &'a Resolved,
    /// Installed process-Plugin launcher for this Run's post-end delivery.
    pub plugins: Option<&'a RunPlugins>,
    /// Sandbox probe for confining process Plugins.
    pub sandbox_probe: &'a SandboxProbe,
    /// SDK handlers declared by the Run's owning Connection, if any.
    pub sdk_handlers: Option<&'a SdkHandlers>,
    /// Run trace for recording failed Notification handler invocations on the
    /// Timeline when available.
    pub trace: Option<&'a goodfetch_engine::run_trace::RunTrace>,
}

/// Shared inputs for building a channel from a [`ChannelSettings`] entry.
pub struct BuildInputs<'a> {
    /// The Run ID for Secret resolution auditing, if scoped to a Run.
    pub run_id: Option<&'a RunId>,
    /// Secrets resolver for URLs, signing secrets, API keys and AWS keys.
    pub secrets: &'a RunSecrets,
    /// Engine Notification endpoint enforcing egress and TLS trust.
    pub endpoint: &'a NotificationEndpoint,
    /// Engine clock for signatures, retries and timeouts.
    pub clock: Clock,
    /// Optional base URL overrides for fixed-endpoint hosted providers.
    pub overrides: &'a ProviderEndpoints,
    /// Optional Plugin / SDK-handler wiring for custom channels.
    pub plugin: Option<PluginChannelContext<'a>>,
}

/// One constructed Notification channel ready to send or deliver through
/// [`Driver`].
pub enum BuiltChannel {
    /// A Standard Webhooks channel.
    Webhook(Webhook),
    /// An email channel (SMTP, SES, Resend, Postmark, SendGrid or Mailgun).
    Email(Box<Email>),
    /// A chat channel (Slack, Teams, Discord or Telegram).
    Chat(Chat),
    /// An Amazon SNS channel.
    Sns(Sns),
    /// A process Notification channel Plugin.
    Plugin(PluginChannel<PluginNotificationCall<ProcessNotificationChannel>>),
    /// A Connection-registered Notification SDK handler.
    Sdk(PluginChannel<PluginNotificationCall<SdkNotificationChannel>>),
}

/// Outcome of attempting to build a [`ChannelSettings`] entry.
pub enum BuildOutcome {
    /// Channel constructed and ready to send.
    Built(Box<BuiltChannel>),
    /// Entry intentionally skipped (for example, an SDK handler channel with
    /// no Connection handler registered on a scope-level engine notification).
    Skipped,
    /// Entry could not be built (missing/invalid fields, secret resolution
    /// failure, or egress refusal).
    Failed,
}

impl BuiltChannel {
    /// Delivers `message` through `driver` using [`Driver::deliver_now`] so
    /// the delivery ledger records the attempt and prevents duplicate sends
    /// across resumes without stalling on multi-hour backoff schedules.
    ///
    /// # Errors
    ///
    /// Returns a run-state error if the delivery ledger cannot be read or
    /// written.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe: dropping the future mid-delivery may leave the
    /// delivery ledger row in `sending` (or `delivered` if already settled)
    /// and an in-flight HTTP, SMTP, or Plugin request partially executed; a
    /// later call for the same `(event_id, channel)` reads the recorded ledger
    /// state rather than resending blindly.
    pub async fn deliver_now(
        &self,
        driver: &Driver,
        message: &Message,
    ) -> Result<Entry, RunStateError> {
        match self {
            Self::Webhook(channel) => driver.deliver_now(channel, message).await,
            Self::Email(channel) => driver.deliver_now(channel.as_ref(), message).await,
            Self::Chat(channel) => driver.deliver_now(channel, message).await,
            Self::Sns(channel) => driver.deliver_now(channel, message).await,
            Self::Plugin(channel) => driver.deliver_now(channel, message).await,
            Self::Sdk(channel) => driver.deliver_now(channel, message).await,
        }
    }

    /// Sends `message` once with rate limiting (for engine-level notifications
    /// outside any Run file). Returns `true` on delivery, `false` on failure.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future while waiting on `rate_limit` cancels cleanly; once
    /// the underlying channel's `send` has started, dropping it closes or
    /// abandons the in-flight request, so the destination may or may not have
    /// received the Notification.
    pub async fn send_once(&self, message: &Message, rate_limit: &RateLimit) -> bool {
        match self {
            Self::Webhook(channel) => send_one(channel, message, rate_limit).await,
            Self::Email(channel) => send_one(channel.as_ref(), message, rate_limit).await,
            Self::Chat(channel) => send_one(channel, message, rate_limit).await,
            Self::Sns(channel) => send_one(channel, message, rate_limit).await,
            Self::Plugin(channel) => send_one(channel, message, rate_limit).await,
            Self::Sdk(channel) => send_one(channel, message, rate_limit).await,
        }
    }
}

async fn send_one<C: Channel>(channel: &C, message: &Message, rate_limit: &RateLimit) -> bool {
    rate_limit.wait_turn(channel.destination()).await;
    match channel.send(message).await {
        Ok(()) => true,
        Err(failure) => {
            let mapped = channel.map_failure(failure);
            tracing::warn!(
                channel = channel.name(),
                event = message.event_id.as_str(),
                failure = mapped.name(),
                "a Notification was not delivered"
            );
            false
        }
    }
}

/// Whether a channel's `runs` filter (`all` or `tagged:<tag>`) matches
/// `run_tags`.
#[must_use]
pub fn matches_runs(runs: Option<&str>, run_tags: &[String]) -> bool {
    match runs {
        None | Some("all") => true,
        Some(filter) => filter
            .strip_prefix("tagged:")
            .is_some_and(|tag| run_tags.iter().any(|candidate| candidate == tag)),
    }
}

/// Builds a [`BuiltChannel`] from the `notifications.channels.<name>` entry
/// `settings`, resolving every Secret reference through `inputs.secrets`.
///
/// # Cancel safety
///
/// Cancel-safe for built-in and SDK channels: resolving Secret references and
/// validating endpoints produces no external delivery side effects. For a
/// process Notification channel Plugin, dropping the future mid-launch cancels
/// the caller's wait while the Run's [`RunPlugins`] owner manages any spawned
/// process.
pub async fn build_channel(
    name: &str,
    settings: &ChannelSettings,
    inputs: &BuildInputs<'_>,
) -> BuildOutcome {
    match settings.target() {
        Some(ChannelTarget::Webhook {
            url,
            secret,
            payload,
        }) => build_webhook(name, url, secret, payload, inputs).await,
        Some(ChannelTarget::Telegram { chat_id, bot_token }) => {
            build_telegram(name, chat_id, bot_token, inputs).await
        }
        Some(ChannelTarget::Slack { url }) => build_webhook_chat("slack", name, url, inputs).await,
        Some(ChannelTarget::Teams { url }) => build_webhook_chat("teams", name, url, inputs).await,
        Some(ChannelTarget::Discord { url }) => {
            build_webhook_chat("discord", name, url, inputs).await
        }
        Some(ChannelTarget::Email(email)) => build_email(name, email, inputs).await,
        Some(ChannelTarget::Sns(sns)) => build_sns(name, sns, inputs).await,
        Some(ChannelTarget::Incomplete) => {
            tracing::warn!(channel = name, "skipping incomplete Notification channel");
            BuildOutcome::Failed
        }
        Some(ChannelTarget::Other(plugin_name)) => {
            build_process_plugin(name, plugin_name, inputs).await
        }
        None => build_sdk_handler(name, inputs),
    }
}

async fn resolve_secret(
    inputs: &BuildInputs<'_>,
    key: &str,
    raw_ref: &str,
) -> Option<SecretString> {
    let reference = match SecretReference::parse(raw_ref) {
        Ok(reference) => reference,
        Err(error) => {
            tracing::warn!(
                key,
                %error,
                "invalid Secret reference for Notification channel"
            );
            return None;
        }
    };
    let purpose = Purpose {
        placeholder: key,
        domain: None,
        domains: &[],
        layer: None,
        run_id: inputs.run_id,
    };
    match inputs.secrets.resolve(&reference, &purpose).await {
        Ok(secret) => Some(secret),
        Err(error) => {
            tracing::warn!(
                key,
                %error,
                "could not resolve Secret reference for Notification channel"
            );
            None
        }
    }
}

async fn resolve_aws_credentials(
    name: &str,
    prefix: &str,
    access_key_id_ref: Option<&str>,
    secret_access_key_ref: Option<&str>,
    session_token_ref: Option<&str>,
    inputs: &BuildInputs<'_>,
) -> Option<Credentials> {
    let key_id_ref = access_key_id_ref?;
    let secret_ref = secret_access_key_ref?;
    let key_id = resolve_secret(
        inputs,
        &format!(
            "{}.{name}.{prefix}.access_key_id",
            NOTIFICATIONS_CHANNELS.name
        ),
        key_id_ref,
    )
    .await?;
    let secret_access_key = resolve_secret(
        inputs,
        &format!(
            "{}.{name}.{prefix}.secret_access_key",
            NOTIFICATIONS_CHANNELS.name
        ),
        secret_ref,
    )
    .await?;
    let session_token = match session_token_ref {
        Some(token_ref) => Some(
            resolve_secret(
                inputs,
                &format!(
                    "{}.{name}.{prefix}.session_token",
                    NOTIFICATIONS_CHANNELS.name
                ),
                token_ref,
            )
            .await?,
        ),
        None => None,
    };
    Some(Credentials {
        access_key_id: key_id.expose_secret().to_owned(),
        secret_access_key,
        session_token,
    })
}

fn parse_optional_endpoint(name: &str, key: &str, raw: Option<&str>) -> Result<Option<Url>, ()> {
    let Some(text) = raw else {
        return Ok(None);
    };
    if text.len() > goodfetch_protocol::notifications::MAX_AWS_ENDPOINT_LEN
        || text.bytes().any(|byte| !byte.is_ascii_graphic())
    {
        tracing::warn!(
            channel = name,
            key,
            "Notification channel endpoint URL is invalid"
        );
        return Err(());
    }
    let Ok(url) = Url::parse(text) else {
        tracing::warn!(
            channel = name,
            key,
            "Notification channel endpoint URL is invalid"
        );
        return Err(());
    };
    if let Err(error) = api::check_aws_endpoint_url(&url) {
        tracing::warn!(
            channel = name,
            key,
            %error,
            "Notification channel endpoint URL is invalid"
        );
        return Err(());
    }
    Ok(Some(url))
}

async fn build_webhook(
    name: &str,
    url_ref: &str,
    secret_ref: &str,
    payload: WebhookPayload,
    inputs: &BuildInputs<'_>,
) -> BuildOutcome {
    let Some(url_secret) = resolve_secret(
        inputs,
        &format!("{}.{name}.url", NOTIFICATIONS_CHANNELS.name),
        url_ref,
    )
    .await
    else {
        return BuildOutcome::Failed;
    };
    let Ok(url) = Url::parse(url_secret.expose_secret()) else {
        tracing::warn!(channel = name, "webhook channel URL is invalid");
        return BuildOutcome::Failed;
    };
    let Some(signing_secret) = resolve_secret(
        inputs,
        &format!("{}.{name}.webhook.secret", NOTIFICATIONS_CHANNELS.name),
        secret_ref,
    )
    .await
    else {
        return BuildOutcome::Failed;
    };
    let Ok(key) = SigningKey::from_secret(&signing_secret) else {
        tracing::warn!(channel = name, "webhook signing key is invalid");
        return BuildOutcome::Failed;
    };
    let endpoint_id = if key.scheme() == Scheme::V2a {
        match EndpointId::new(name) {
            Ok(id) => Some(id),
            Err(error) => {
                tracing::warn!(
                    channel = name,
                    %error,
                    "webhook channel name cannot be used as a Standard Webhooks v2a endpoint ID"
                );
                return BuildOutcome::Failed;
            }
        }
    } else {
        EndpointId::new(name).ok()
    };
    let Ok(signer) = Signer::new(vec![key], endpoint_id) else {
        tracing::warn!(channel = name, "webhook signer could not be built");
        return BuildOutcome::Failed;
    };
    match Webhook::new(
        name,
        url,
        signer,
        payload,
        inputs.endpoint.clone(),
        inputs.clock,
    ) {
        Ok(channel) => BuildOutcome::Built(Box::new(BuiltChannel::Webhook(channel))),
        Err(error) => {
            tracing::warn!(channel = name, %error, "webhook channel could not be constructed");
            BuildOutcome::Failed
        }
    }
}

async fn build_telegram(
    name: &str,
    chat_id: &str,
    token_ref: &str,
    inputs: &BuildInputs<'_>,
) -> BuildOutcome {
    let Some(token) = resolve_secret(
        inputs,
        &format!("{}.{name}.telegram.bot_token", NOTIFICATIONS_CHANNELS.name),
        token_ref,
    )
    .await
    else {
        return BuildOutcome::Failed;
    };
    match Chat::telegram(
        name,
        chat_id,
        &token,
        inputs.overrides.telegram.clone(),
        inputs.endpoint.clone(),
        inputs.clock,
    ) {
        Ok(channel) => BuildOutcome::Built(Box::new(BuiltChannel::Chat(channel))),
        Err(error) => {
            tracing::warn!(channel = name, %error, "telegram channel could not be constructed");
            BuildOutcome::Failed
        }
    }
}

async fn build_webhook_chat(
    kind: &str,
    name: &str,
    url_ref: &str,
    inputs: &BuildInputs<'_>,
) -> BuildOutcome {
    let Some(url_secret) = resolve_secret(
        inputs,
        &format!("{}.{name}.url", NOTIFICATIONS_CHANNELS.name),
        url_ref,
    )
    .await
    else {
        return BuildOutcome::Failed;
    };
    let Ok(url) = Url::parse(url_secret.expose_secret()) else {
        tracing::warn!(channel = name, kind, "chat channel URL is invalid");
        return BuildOutcome::Failed;
    };
    let built = match kind {
        "slack" => Chat::slack(name, &url, inputs.endpoint.clone(), inputs.clock),
        "teams" => Chat::teams(name, &url, inputs.endpoint.clone(), inputs.clock),
        "discord" => Chat::discord(name, &url, inputs.endpoint.clone(), inputs.clock),
        _ => return BuildOutcome::Failed,
    };
    match built {
        Ok(channel) => BuildOutcome::Built(Box::new(BuiltChannel::Chat(channel))),
        Err(error) => {
            tracing::warn!(channel = name, kind, %error, "chat channel could not be constructed");
            BuildOutcome::Failed
        }
    }
}

async fn build_email(name: &str, email: &ChannelEmail, inputs: &BuildInputs<'_>) -> BuildOutcome {
    let (Some(provider_kind), Some(from_raw), Some(to_raw)) =
        (email.provider, email.from.as_deref(), email.to.as_ref())
    else {
        return BuildOutcome::Failed;
    };
    let Ok(from) = Address::parse(from_raw) else {
        tracing::warn!(channel = name, "email channel `from` address is invalid");
        return BuildOutcome::Failed;
    };
    let Ok(to): Result<Vec<Address>, _> = to_raw.iter().map(|addr| Address::parse(addr)).collect()
    else {
        tracing::warn!(channel = name, "email channel `to` address is invalid");
        return BuildOutcome::Failed;
    };
    let Some(provider) = build_email_provider(name, provider_kind, email, inputs).await else {
        return BuildOutcome::Failed;
    };
    match Email::new(name, from, to, provider, inputs.clock) {
        Ok(channel) => BuildOutcome::Built(Box::new(BuiltChannel::Email(Box::new(channel)))),
        Err(error) => {
            tracing::warn!(channel = name, %error, "email channel could not be constructed");
            BuildOutcome::Failed
        }
    }
}

async fn build_email_provider(
    name: &str,
    provider_kind: EmailProvider,
    email: &ChannelEmail,
    inputs: &BuildInputs<'_>,
) -> Option<Provider> {
    match provider_kind {
        EmailProvider::Smtp => build_smtp(name, email, inputs).await,
        EmailProvider::Ses => build_ses(name, email.ses.as_ref()?, inputs).await,
        EmailProvider::Resend => {
            let key = resolve_email_api_key(name, email.api_key.as_deref(), inputs).await?;
            match Resend::new(
                &key,
                inputs.overrides.resend.clone(),
                inputs.endpoint.clone(),
            ) {
                Ok(provider) => Some(Provider::Resend(provider)),
                Err(error) => {
                    tracing::warn!(
                        channel = name,
                        provider = "resend",
                        %error,
                        "email provider could not be constructed"
                    );
                    None
                }
            }
        }
        EmailProvider::Postmark => {
            let key = resolve_email_api_key(name, email.api_key.as_deref(), inputs).await?;
            match Postmark::new(
                &key,
                inputs.overrides.postmark.clone(),
                inputs.endpoint.clone(),
            ) {
                Ok(provider) => Some(Provider::Postmark(provider)),
                Err(error) => {
                    tracing::warn!(
                        channel = name,
                        provider = "postmark",
                        %error,
                        "email provider could not be constructed"
                    );
                    None
                }
            }
        }
        EmailProvider::Sendgrid => {
            let key = resolve_email_api_key(name, email.api_key.as_deref(), inputs).await?;
            match Sendgrid::new(
                &key,
                inputs.overrides.sendgrid.clone(),
                inputs.endpoint.clone(),
            ) {
                Ok(provider) => Some(Provider::Sendgrid(provider)),
                Err(error) => {
                    tracing::warn!(
                        channel = name,
                        provider = "sendgrid",
                        %error,
                        "email provider could not be constructed"
                    );
                    None
                }
            }
        }
        EmailProvider::Mailgun => {
            let mailgun = email.mailgun.as_ref()?;
            let domain = mailgun.domain.as_deref()?;
            let region = mailgun.region.unwrap_or(MailgunRegion::Us);
            let key = resolve_email_api_key(name, email.api_key.as_deref(), inputs).await?;
            match Mailgun::new(
                &key,
                domain,
                region,
                inputs.overrides.mailgun.clone(),
                inputs.endpoint.clone(),
            ) {
                Ok(provider) => Some(Provider::Mailgun(provider)),
                Err(error) => {
                    tracing::warn!(
                        channel = name,
                        provider = "mailgun",
                        %error,
                        "email provider could not be constructed"
                    );
                    None
                }
            }
        }
    }
}

async fn build_smtp(
    name: &str,
    email: &ChannelEmail,
    inputs: &BuildInputs<'_>,
) -> Option<Provider> {
    let smtp = email.smtp.as_ref()?;
    let host = smtp.host.as_deref()?;
    let security = smtp.security.unwrap_or(SmtpSecurity::Starttls);
    let login = match (smtp.username.as_deref(), smtp.password.as_deref()) {
        (Some(user_ref), Some(pass_ref)) => {
            let username = resolve_secret(
                inputs,
                &format!("{}.{name}.email.smtp.username", NOTIFICATIONS_CHANNELS.name),
                user_ref,
            )
            .await?;
            let password = resolve_secret(
                inputs,
                &format!("{}.{name}.email.smtp.password", NOTIFICATIONS_CHANNELS.name),
                pass_ref,
            )
            .await?;
            Some(Login { username, password })
        }
        (None, None) => None,
        _ => {
            tracing::warn!(
                channel = name,
                "SMTP channel must configure both `email.smtp.username` and `email.smtp.password` together"
            );
            return None;
        }
    };
    Some(Provider::Smtp(Smtp::new(
        host,
        smtp.port,
        security,
        login,
        inputs.endpoint.clone(),
    )))
}

async fn build_ses(name: &str, ses: &ChannelSes, inputs: &BuildInputs<'_>) -> Option<Provider> {
    let region = ses.region.as_deref()?;
    let endpoint_url =
        parse_optional_endpoint(name, "email.ses.endpoint", ses.endpoint.as_deref()).ok()?;
    let credentials = resolve_aws_credentials(
        name,
        "email.ses",
        ses.access_key_id.as_deref(),
        ses.secret_access_key.as_deref(),
        ses.session_token.as_deref(),
        inputs,
    )
    .await?;
    match Ses::new(region, endpoint_url, credentials, inputs.endpoint.clone()) {
        Ok(provider) => Some(Provider::Ses(provider)),
        Err(error) => {
            tracing::warn!(channel = name, %error, "SES email provider could not be constructed");
            None
        }
    }
}

async fn resolve_email_api_key(
    name: &str,
    api_key: Option<&str>,
    inputs: &BuildInputs<'_>,
) -> Option<SecretString> {
    resolve_secret(
        inputs,
        &format!("{}.{name}.email.api_key", NOTIFICATIONS_CHANNELS.name),
        api_key?,
    )
    .await
}

async fn build_sns(name: &str, sns: &ChannelSns, inputs: &BuildInputs<'_>) -> BuildOutcome {
    let (Some(topic_arn), Some(region)) = (sns.topic_arn.as_deref(), sns.region.as_deref()) else {
        return BuildOutcome::Failed;
    };
    let Ok(endpoint_url) = parse_optional_endpoint(name, "sns.endpoint", sns.endpoint.as_deref())
    else {
        return BuildOutcome::Failed;
    };
    let Some(credentials) = resolve_aws_credentials(
        name,
        "sns",
        sns.access_key_id.as_deref(),
        sns.secret_access_key.as_deref(),
        sns.session_token.as_deref(),
        inputs,
    )
    .await
    else {
        return BuildOutcome::Failed;
    };
    match Sns::new(
        name,
        topic_arn,
        region,
        endpoint_url,
        credentials,
        inputs.endpoint.clone(),
        inputs.clock,
    ) {
        Ok(channel) => BuildOutcome::Built(Box::new(BuiltChannel::Sns(channel))),
        Err(error) => {
            tracing::warn!(channel = name, %error, "SNS channel could not be constructed");
            BuildOutcome::Failed
        }
    }
}

async fn build_process_plugin(
    name: &str,
    plugin_name: &str,
    inputs: &BuildInputs<'_>,
) -> BuildOutcome {
    let Some(plugin_ctx) = &inputs.plugin else {
        tracing::warn!(
            channel = name,
            plugin = plugin_name,
            "Notification channel Plugin requires Run plugin context"
        );
        return BuildOutcome::Skipped;
    };
    let Some(plugins) = plugin_ctx.plugins else {
        return BuildOutcome::Skipped;
    };
    let process = match plugins
        .notification_channel(
            plugin_name,
            name,
            Some(plugin_ctx.resolved),
            inputs.secrets,
            plugin_ctx.sandbox_probe,
        )
        .await
    {
        Ok(channel) => channel,
        Err(error) => {
            tracing::warn!(
                channel = name,
                plugin = plugin_name,
                ?error,
                "could not start Notification channel Plugin"
            );
            return BuildOutcome::Failed;
        }
    };
    let deadline = deadline_for(&PluginKindName::NOTIFICATION, Some(plugin_ctx.resolved));
    let call = PluginNotificationCall::new(
        name,
        process,
        Arc::new(PostRunAccounts {
            trace: plugin_ctx.trace.cloned(),
        }),
        inputs.clock,
        deadline,
    );
    BuildOutcome::Built(Box::new(BuiltChannel::Plugin(PluginChannel::new(
        name,
        format!("plugin:{plugin_name}"),
        call,
    ))))
}

fn build_sdk_handler(name: &str, inputs: &BuildInputs<'_>) -> BuildOutcome {
    let Some(plugin_ctx) = &inputs.plugin else {
        return BuildOutcome::Skipped;
    };
    let Some(sdk_handlers) = plugin_ctx.sdk_handlers else {
        return BuildOutcome::Skipped;
    };
    if !sdk_handlers.has(PluginKindName::NOTIFICATION.as_str(), name) {
        return BuildOutcome::Skipped;
    }
    let handler = SdkNotificationChannel::new(
        name.to_owned(),
        name.to_owned(),
        sdk_handlers.client().clone(),
        inputs.clock,
    );
    let deadline = deadline_for(&PluginKindName::NOTIFICATION, Some(plugin_ctx.resolved));
    let call = PluginNotificationCall::new(
        name,
        handler,
        Arc::new(PostRunAccounts {
            trace: plugin_ctx.trace.cloned(),
        }),
        inputs.clock,
        deadline,
    );
    BuildOutcome::Built(Box::new(BuiltChannel::Sdk(PluginChannel::new(
        name,
        format!("sdk:{name}"),
        call,
    ))))
}

/// Post-Run `Accounts` implementation used after the Run's charging has
/// already returned its Slices in `Closing::build_end_facts`.
struct PostRunAccounts {
    trace: Option<goodfetch_engine::run_trace::RunTrace>,
}

impl Accounts for PostRunAccounts {
    fn call_starts<'call>(
        &'call self,
        _call: &'call PluginCall<'call>,
    ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send + 'call>> {
        Box::pin(async { Ok(()) })
    }

    fn call_ended<'call>(
        &'call self,
        _call: &'call PluginCall<'call>,
    ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send + 'call>> {
        Box::pin(async { Ok(()) })
    }

    fn record_handler_failure<'call>(
        &'call self,
        entry: goodfetch_engine::run_trace::HandlerFailureEntry,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'call>> {
        Box::pin(async move {
            if let Some(trace) = &self.trace {
                let _ = trace.record_handler_failure(entry).await;
            }
        })
    }
}
