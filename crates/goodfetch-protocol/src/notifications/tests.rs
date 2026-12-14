use rstest::rstest;
use serde_json::{Value, json};

use super::{
    CHANNEL_SHAPE, ChannelSettings, ChannelTarget, NOTIFICATIONS_CHANNELS, NotificationEvent,
    WebhookPayload,
};
use crate::run::{Completeness, Lifecycle, RunAxes, RunId, Verdict};

/// Covers: `story:11-262`, `story:11-263`, `setting:notifications.channels`
#[test]
fn a_webhook_channel_reads_its_url_and_signing_secret_as_secret_references() {
    let entry = json!({
        "type": "webhook",
        "url": "env:HOOK_URL",
        "events": ["run_failed"],
        "runs": "tagged:nightly",
        "webhook": { "secret": "env:HOOK_SECRET", "payload": "thin" },
    });

    (CHANNEL_SHAPE.check)(&entry).unwrap();
    let read = ChannelSettings::read(&entry).unwrap();

    let webhook = read.webhook.unwrap();
    assert_eq!(
        (
            read.channel_type.as_deref(),
            read.url.as_deref(),
            read.runs.as_deref(),
            webhook.secret.as_deref(),
            webhook.payload,
        ),
        (
            Some("webhook"),
            Some("env:HOOK_URL"),
            Some("tagged:nightly"),
            Some("env:HOOK_SECRET"),
            Some(WebhookPayload::Thin),
        )
    );
}

/// A URL and every credential is a Secret reference, never the value
/// itself, and the refusal never repeats what it was given (ADR 0015).
///
/// Covers: `story:11-263`, `setting:notifications.channels`
#[rstest]
#[case::url(json!({ "type": "slack", "url": "https://hooks.slack.example/hunter2" }), "url")]
#[case::webhook_secret(
    json!({ "type": "webhook", "url": "env:HOOK_URL", "webhook": { "secret": "whsec_hunter2" } }),
    "webhook.secret"
)]
#[case::email_api_key(
    json!({ "type": "email", "email": { "provider": "resend", "api_key": "re_hunter2" } }),
    "email.api_key"
)]
#[case::smtp_username(
    json!({ "type": "email", "email": { "smtp": { "username": "hunter2@example.com" } } }),
    "email.smtp.username"
)]
#[case::smtp_password(
    json!({ "type": "email", "email": { "smtp": { "password": "hunter2" } } }),
    "email.smtp.password"
)]
#[case::telegram_bot_token(
    json!({ "type": "telegram", "telegram": { "chat_id": "1", "bot_token": "123:hunter2" } }),
    "telegram.bot_token"
)]
#[case::ses_access_key_id(
    json!({ "type": "email", "email": { "provider": "ses", "to": ["ops@example.com"], "from": "goodfetch@example.com", "ses": { "region": "eu-west-1", "access_key_id": "AKIAhunter2", "secret_access_key": "env:SES_SECRET" } } }),
    "email.ses.access_key_id"
)]
#[case::ses_secret_access_key(
    json!({ "type": "email", "email": { "provider": "ses", "to": ["ops@example.com"], "from": "goodfetch@example.com", "ses": { "region": "eu-west-1", "access_key_id": "env:SES_KEY", "secret_access_key": "hunter2-secret" } } }),
    "email.ses.secret_access_key"
)]
#[case::ses_session_token(
    json!({ "type": "email", "email": { "provider": "ses", "to": ["ops@example.com"], "from": "goodfetch@example.com", "ses": { "region": "eu-west-1", "access_key_id": "env:SES_KEY", "secret_access_key": "env:SES_SECRET", "session_token": "hunter2-token" } } }),
    "email.ses.session_token"
)]
#[case::sns_access_key_id(
    json!({ "type": "sns", "sns": { "topic_arn": "arn:aws:sns:eu-west-1:123456789012:alerts", "region": "eu-west-1", "access_key_id": "AKIAhunter2", "secret_access_key": "env:SNS_SECRET" } }),
    "sns.access_key_id"
)]
#[case::sns_secret_access_key(
    json!({ "type": "sns", "sns": { "topic_arn": "arn:aws:sns:eu-west-1:123456789012:alerts", "region": "eu-west-1", "access_key_id": "env:SNS_KEY", "secret_access_key": "hunter2-secret" } }),
    "sns.secret_access_key"
)]
#[case::sns_session_token(
    json!({ "type": "sns", "sns": { "topic_arn": "arn:aws:sns:eu-west-1:123456789012:alerts", "region": "eu-west-1", "access_key_id": "env:SNS_KEY", "secret_access_key": "env:SNS_SECRET", "session_token": "hunter2-token" } }),
    "sns.session_token"
)]
fn a_value_in_a_secret_references_place_is_refused_without_repeating_it(
    #[case] entry: Value,
    #[case] key: &str,
) {
    let refused = (CHANNEL_SHAPE.check)(&entry).unwrap_err();

    assert!(refused.contains(&format!("`{key}`")), "{refused}");
    assert!(!refused.contains("hunter2"), "{refused}");
}

/// Covers: `story:11-262`, `story:11-263`, `setting:notifications.channels`
#[rstest]
#[case::webhook_without_url(json!({ "type": "webhook", "webhook": { "secret": "env:S" } }))]
#[case::webhook_without_secret(json!({ "type": "webhook", "url": "env:U" }))]
#[case::empty_type(json!({ "type": "" }))]
#[case::runs_neither_all_nor_tagged(json!({ "type": "slack", "url": "env:U", "runs": "some" }))]
#[case::runs_tagged_without_tag(json!({ "type": "slack", "url": "env:U", "runs": "tagged:" }))]
#[case::unknown_key(json!({ "type": "slack", "url": "env:U", "channel": "#ops" }))]
#[case::unknown_payload(
    json!({ "type": "webhook", "url": "env:U", "webhook": { "secret": "env:S", "payload": "batch" } })
)]
#[case::unknown_email_provider(json!({ "type": "email", "email": { "provider": "sendmail" } }))]
#[case::unknown_mailgun_region(
    json!({ "type": "email", "email": { "mailgun": { "domain": "mg.example.com", "region": "ap" } } })
)]
fn an_entry_outside_the_shape_is_refused(#[case] entry: Value) {
    assert!((CHANNEL_SHAPE.check)(&entry).is_err(), "{entry}");
}

/// The `email` channel entry whose `email` table is `keys`.
fn email(keys: Value) -> Value {
    let mut entry = json!({ "type": "email" });
    entry["email"] = keys;
    entry
}

/// An `email` channel names its provider, its addresses and what its
/// provider needs to send: `smtp.host` for SMTP, `ses.region` for SES, an
/// `api_key` for the HTTP API providers and `mailgun.domain` for Mailgun.
///
/// Covers: `setting:notifications.channels`
#[rstest]
#[case::smtp(email(json!({
    "provider": "smtp",
    "to": ["ops@example.com"],
    "from": "goodfetch@example.com",
    "smtp": { "host": "smtp.example.com" },
})))]
#[case::ses(email(json!({
    "provider": "ses",
    "to": ["ops@example.com"],
    "from": "goodfetch@example.com",
    "ses": {
        "region": "eu-west-1",
        "access_key_id": "env:SES_ACCESS_KEY_ID",
        "secret_access_key": "env:SES_SECRET_ACCESS_KEY",
        "session_token": "env:SES_SESSION_TOKEN",
        "endpoint": "https://vpce-ses.eu-west-1.vpce.amazonaws.com",
    },
})))]
#[case::resend(email(json!({
    "provider": "resend",
    "to": ["ops@example.com"],
    "from": "goodfetch@example.com",
    "api_key": "env:EMAIL_API_KEY",
})))]
#[case::postmark(email(json!({
    "provider": "postmark",
    "to": ["ops@example.com"],
    "from": "goodfetch@example.com",
    "api_key": "env:EMAIL_API_KEY",
})))]
#[case::sendgrid(email(json!({
    "provider": "sendgrid",
    "to": ["ops@example.com"],
    "from": "goodfetch@example.com",
    "api_key": "env:EMAIL_API_KEY",
})))]
#[case::mailgun(email(json!({
    "provider": "mailgun",
    "to": ["ops@example.com"],
    "from": "goodfetch@example.com",
    "api_key": "env:EMAIL_API_KEY",
    "mailgun": { "domain": "mg.example.com", "region": "eu" },
})))]
fn an_email_channel_with_what_its_provider_needs_is_read(#[case] entry: Value) {
    (CHANNEL_SHAPE.check)(&entry).unwrap();
}

/// Covers: `setting:notifications.channels`
#[rstest]
#[case::no_email_keys(json!({ "type": "email" }), "email.provider")]
#[case::no_provider(
    email(json!({ "to": ["ops@example.com"], "from": "goodfetch@example.com" })),
    "email.provider"
)]
#[case::no_recipient(
    email(json!({ "provider": "ses", "from": "goodfetch@example.com", "ses": { "region": "eu-west-1", "access_key_id": "env:K", "secret_access_key": "env:S" } })),
    "email.to"
)]
#[case::empty_recipients(
    email(json!({ "provider": "ses", "to": [], "from": "goodfetch@example.com", "ses": { "region": "eu-west-1", "access_key_id": "env:K", "secret_access_key": "env:S" } })),
    "email.to"
)]
#[case::no_sender(
    email(json!({ "provider": "ses", "to": ["ops@example.com"], "ses": { "region": "eu-west-1", "access_key_id": "env:K", "secret_access_key": "env:S" } })),
    "email.from"
)]
#[case::smtp_without_host(
    email(json!({ "provider": "smtp", "to": ["ops@example.com"], "from": "goodfetch@example.com", "smtp": { "port": 587 } })),
    "email.smtp.host"
)]
#[case::ses_without_region(
    email(json!({ "provider": "ses", "to": ["ops@example.com"], "from": "goodfetch@example.com" })),
    "email.ses.region"
)]
#[case::ses_without_access_key_id(
    email(json!({ "provider": "ses", "to": ["ops@example.com"], "from": "goodfetch@example.com", "ses": { "region": "eu-west-1", "secret_access_key": "env:S" } })),
    "email.ses.access_key_id"
)]
#[case::ses_without_secret_access_key(
    email(json!({ "provider": "ses", "to": ["ops@example.com"], "from": "goodfetch@example.com", "ses": { "region": "eu-west-1", "access_key_id": "env:K" } })),
    "email.ses.secret_access_key"
)]
#[case::resend_without_api_key(
    email(json!({ "provider": "resend", "to": ["ops@example.com"], "from": "goodfetch@example.com" })),
    "email.api_key"
)]
#[case::mailgun_without_domain(
    email(json!({ "provider": "mailgun", "to": ["ops@example.com"], "from": "goodfetch@example.com", "api_key": "env:K" })),
    "email.mailgun.domain"
)]
fn an_email_channel_missing_what_its_provider_needs_is_refused(
    #[case] entry: Value,
    #[case] key: &str,
) {
    let refused = (CHANNEL_SHAPE.check)(&entry).unwrap_err();

    assert!(refused.contains(&format!("`{key}`")), "{refused}");
}

/// Covers: `setting:notifications.channels`
#[test]
fn each_example_is_a_channel_entry() {
    for example in (CHANNEL_SHAPE.examples)() {
        (CHANNEL_SHAPE.check)(&example).unwrap();
    }
}

fn axes(lifecycle: Lifecycle, verdict: Verdict, completeness: Completeness) -> RunAxes {
    RunAxes {
        run_id: RunId::parse("run-1").unwrap(),
        lifecycle,
        verdict: Some(verdict),
        completeness: Some(completeness),
    }
}

/// A channel with no `events` receives the attention set of a Run's end,
/// and nothing of a green Run: `run_finished` is not sent by default (ADRs
/// 0027 and 0029).
///
/// Covers: `story:11-264`, `setting:notifications.channels`
#[rstest]
#[case::failed(
    axes(Lifecycle::Failed, Verdict::NeedsReview, Completeness::Unverified),
    &["run_failed", "verdict_needs_review"]
)]
#[case::stopped(
    axes(Lifecycle::Stopped, Verdict::Verified, Completeness::Incomplete),
    &["run_stopped", "run_incomplete"]
)]
#[case::rejected(
    axes(Lifecycle::Finished, Verdict::Rejected, Completeness::Complete),
    &["verdict_rejected"]
)]
#[case::incomplete(
    axes(Lifecycle::Finished, Verdict::Verified, Completeness::Incomplete),
    &["run_incomplete"]
)]
#[case::green(axes(Lifecycle::Finished, Verdict::Verified, Completeness::Complete), &[])]
fn a_channel_with_no_events_receives_the_attention_set_of_a_runs_end(
    #[case] ended: RunAxes,
    #[case] received: &[&str],
) {
    let channel = ChannelSettings::default();

    let sent: Vec<NotificationEvent> = NotificationEvent::of_run_end(&ended)
        .into_iter()
        .filter(|event| channel.receives(*event))
        .collect();

    assert_eq!(
        sent.iter()
            .map(NotificationEvent::as_str)
            .collect::<Vec<_>>(),
        received
    );
}

/// A channel that names its events receives those alone, `run_finished`
/// and a name a newer engine sends included, which it keeps as a string
/// (ADR 0079).
///
/// Covers: `story:11-265`, `setting:notifications.channels`
#[test]
fn a_channel_that_names_its_events_receives_those_alone() {
    let channel =
        ChannelSettings::read(&json!({ "events": ["run_finished", "run_paused"] })).unwrap();

    let received: Vec<bool> = [
        NotificationEvent::RUN_FINISHED,
        NotificationEvent::RUN_FAILED,
        NotificationEvent::new("run_paused").unwrap(),
    ]
    .into_iter()
    .map(|event| channel.receives(event))
    .collect();

    assert_eq!(received, [true, false, true]);
}

/// Collie's `NotificationEvent::ATTENTION` stays Collie-only (13 events, ADR
/// 0095).
#[test]
fn collie_attention_set_is_collie_only() {
    assert_eq!(NotificationEvent::ATTENTION.len(), 13);
    for foxhound_name in [
        "records_changed",
        "sink_behind",
        "sink_failed",
        "sink_paused",
        "sink_recovered",
        "dataset_schema_changed",
        "sink_auth_expired",
    ] {
        let event = NotificationEvent::new(foxhound_name).unwrap();
        assert!(
            !NotificationEvent::ATTENTION.contains(&event),
            "Foxhound event `{foxhound_name}` must not be in Collie's ATTENTION set"
        );
    }
}

/// An `sns` channel reads its topic, region, AWS credentials (as Secret
/// references) and optional endpoint override, and resolves to
/// [`ChannelTarget::Sns`].
///
/// Covers: `story:11-264`, `setting:notifications.channels`
#[test]
fn an_sns_channel_reads_its_topic_credentials_and_endpoint() {
    let entry = json!({
        "type": "sns",
        "sns": {
            "topic_arn": "arn:aws:sns:eu-west-1:123456789012:alerts",
            "region": "eu-west-1",
            "access_key_id": "env:SNS_ACCESS_KEY_ID",
            "secret_access_key": "env:SNS_SECRET_ACCESS_KEY",
            "session_token": "env:SNS_SESSION_TOKEN",
            "endpoint": "http://127.0.0.1:9000",
        },
    });
    (CHANNEL_SHAPE.check)(&entry).unwrap();
    let read = ChannelSettings::read(&entry).unwrap();
    let Some(ChannelTarget::Sns(sns)) = read.target() else {
        panic!("expected ChannelTarget::Sns, got {:?}", read.target());
    };
    assert_eq!(
        (
            sns.topic_arn.as_deref(),
            sns.region.as_deref(),
            sns.access_key_id.as_deref(),
            sns.secret_access_key.as_deref(),
            sns.session_token.as_deref(),
            sns.endpoint.as_deref(),
        ),
        (
            Some("arn:aws:sns:eu-west-1:123456789012:alerts"),
            Some("eu-west-1"),
            Some("env:SNS_ACCESS_KEY_ID"),
            Some("env:SNS_SECRET_ACCESS_KEY"),
            Some("env:SNS_SESSION_TOKEN"),
            Some("http://127.0.0.1:9000"),
        )
    );
}

/// Covers: `setting:notifications.channels`
#[rstest]
#[case::no_sns_keys(json!({ "type": "sns" }), "sns.topic_arn")]
#[case::missing_region(
    json!({ "type": "sns", "sns": { "topic_arn": "arn:aws:sns:eu-west-1:123456789012:alerts", "access_key_id": "env:K", "secret_access_key": "env:S" } }),
    "sns.region"
)]
#[case::missing_access_key_id(
    json!({ "type": "sns", "sns": { "topic_arn": "arn:aws:sns:eu-west-1:123456789012:alerts", "region": "eu-west-1", "secret_access_key": "env:S" } }),
    "sns.access_key_id"
)]
#[case::missing_secret_access_key(
    json!({ "type": "sns", "sns": { "topic_arn": "arn:aws:sns:eu-west-1:123456789012:alerts", "region": "eu-west-1", "access_key_id": "env:K" } }),
    "sns.secret_access_key"
)]
fn an_sns_channel_missing_required_keys_is_refused(#[case] entry: Value, #[case] key: &str) {
    let refused = (CHANNEL_SHAPE.check)(&entry).unwrap_err();
    assert!(refused.contains(&format!("`{key}`")), "{refused}");
}

/// `notifications.channels` is no longer listed as unbuilt (#3955).
///
/// Covers: `story:11-264`, `setting:notifications.channels`
#[test]
fn notifications_channels_is_built() {
    assert_eq!(NOTIFICATIONS_CHANNELS.unbuilt, None);
}

#[expect(
    clippy::disallowed_methods,
    reason = "a test's own validator, on no Shared path (ADR 0140)"
)]
fn schema_validator(schema: &Value) -> jsonschema::Validator {
    jsonschema::validator_for(schema).expect("CHANNEL_SHAPE schema is a valid JSON Schema")
}

/// Valid `email.ses.endpoint` and `sns.endpoint` overrides: `https:` for any
/// host and plain `http:` on loopback (`localhost`, `127.0.0.0/8`, `[::1]`).
///
/// Covers: `story:11-264`, `setting:notifications.channels`
#[rstest]
#[case::https_public("https://email.eu-west-1.amazonaws.com")]
#[case::https_vpce_with_port_and_path("https://vpce-ses.eu-west-1.vpce.amazonaws.com:443/custom")]
#[case::http_ipv4_loopback("http://127.0.0.1:4566")]
#[case::http_ipv4_loopback_slash("http://127.0.0.2:4566/")]
#[case::http_localhost("http://localhost:4566")]
#[case::http_localhost_upper("http://LOCALHOST:4566")]
#[case::http_ipv6_loopback("http://[::1]:4566")]
#[case::https_ipv6_loopback("https://[::1]:4566/prefix")]
fn valid_aws_channel_endpoints_are_accepted(#[case] endpoint: &str) {
    let ses = email(json!({
        "provider": "ses",
        "to": ["ops@example.com"],
        "from": "goodfetch@example.com",
        "ses": {
            "region": "eu-west-1",
            "access_key_id": "env:SES_KEY",
            "secret_access_key": "env:SES_SECRET",
            "endpoint": endpoint,
        },
    }));
    let sns = json!({
        "type": "sns",
        "sns": {
            "topic_arn": "arn:aws:sns:eu-west-1:123456789012:alerts",
            "region": "eu-west-1",
            "access_key_id": "env:SNS_KEY",
            "secret_access_key": "env:SNS_SECRET",
            "endpoint": endpoint,
        },
    });
    let schema = (CHANNEL_SHAPE.schema)();
    let validator = schema_validator(&schema);

    for entry in [&ses, &sns] {
        (CHANNEL_SHAPE.check)(entry).unwrap();
        assert!(validator.is_valid(entry), "schema rejected {endpoint}");
    }
}

/// Invalid `email.ses.endpoint` and `sns.endpoint` overrides (non-HTTP(S)
/// schemes, plain `http:` off loopback, embedded credentials, query/fragment,
/// whitespace, empty host, invalid port, or overlong URIs) are refused without
/// echoing the rejected text.
///
/// Covers: `story:11-263`, `story:11-264`, `setting:notifications.channels`
#[rstest]
#[case::file_scheme("file:///tmp/hunter2")]
#[case::wss_scheme("wss://wss-ses.example.com:443/hunter2")]
#[case::ftp_scheme("ftp://127.0.0.1:9/hunter2")]
#[case::plain_http_remote("http://remote-ses.example.com:8080/hunter2")]
#[case::plain_http_metadata("http://169.254.169.254/hunter2")]
#[case::plain_http_localhost_subdomain("http://localhost.evil.com/hunter2")]
#[case::plain_http_127_domain("http://127.0.0.1.evil.com/hunter2")]
#[case::embedded_credentials("https://user:hunter2@email.eu-west-1.amazonaws.com")]
#[case::query_injection("https://email.eu-west-1.amazonaws.com/?Action=DeleteTopic&s=hunter2")]
#[case::fragment("https://email.eu-west-1.amazonaws.com/#hunter2")]
#[case::whitespace("https://email.eu-west-1.amazonaws.com/ hunter2")]
#[case::empty_host("https:///hunter2")]
#[case::bad_port("https://email.eu-west-1.amazonaws.com:hunter2")]
#[case::brackets_in_path("https://email.eu-west-1.amazonaws.com/[hunter2]")]
#[case::control_char("https://email.eu-west-1.amazonaws.com/hunter2\r\n")]
fn invalid_aws_channel_endpoints_are_refused_without_echoing(#[case] endpoint: &str) {
    let ses = email(json!({
        "provider": "ses",
        "to": ["ops@example.com"],
        "from": "goodfetch@example.com",
        "ses": {
            "region": "eu-west-1",
            "access_key_id": "env:SES_KEY",
            "secret_access_key": "env:SES_SECRET",
            "endpoint": endpoint,
        },
    }));
    let sns = json!({
        "type": "sns",
        "sns": {
            "topic_arn": "arn:aws:sns:eu-west-1:123456789012:alerts",
            "region": "eu-west-1",
            "access_key_id": "env:SNS_KEY",
            "secret_access_key": "env:SNS_SECRET",
            "endpoint": endpoint,
        },
    });

    for (entry, key) in [(&ses, "email.ses.endpoint"), (&sns, "sns.endpoint")] {
        let refused = (CHANNEL_SHAPE.check)(entry).unwrap_err();
        assert!(refused.contains(&format!("`{key}`")), "{refused}");
        assert!(
            !refused.contains("hunter2"),
            "refusal must not echo endpoint text: {refused}"
        );
    }
}

/// Overlong `email.ses.endpoint` and `sns.endpoint` values (such as >65535
/// bytes that would overflow `http::Uri`) are refused by both Rust validation
/// and the generated JSON Schema without echoing the value.
///
/// Covers: `story:11-264`, `setting:notifications.channels`
#[test]
fn overlong_aws_channel_endpoints_are_refused_by_check_and_schema() {
    let overlong = format!("https://127.0.0.1:9/{}", "a".repeat(66_000));
    let schema = (CHANNEL_SHAPE.schema)();
    let validator = schema_validator(&schema);

    for (entry, key) in [
        (
            email(json!({
                "provider": "ses",
                "to": ["ops@example.com"],
                "from": "goodfetch@example.com",
                "ses": {
                    "region": "eu-west-1",
                    "access_key_id": "env:SES_KEY",
                    "secret_access_key": "env:SES_SECRET",
                    "endpoint": overlong,
                },
            })),
            "email.ses.endpoint",
        ),
        (
            json!({
                "type": "sns",
                "sns": {
                    "topic_arn": "arn:aws:sns:eu-west-1:123456789012:alerts",
                    "region": "eu-west-1",
                    "access_key_id": "env:SNS_KEY",
                    "secret_access_key": "env:SNS_SECRET",
                    "endpoint": overlong,
                },
            }),
            "sns.endpoint",
        ),
    ] {
        let refused = (CHANNEL_SHAPE.check)(&entry).unwrap_err();
        assert!(refused.contains(&format!("`{key}`")), "{refused}");
        assert!(refused.len() < 512, "refusal must not echo overlong value");
        assert!(
            !validator.is_valid(&entry),
            "JSON Schema must reject overlong `{key}`"
        );
    }
}
