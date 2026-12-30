//! Configuration parsing and Secret resolution for [`super::Driver`]: turns
//! Sink destination URLs (`s3://`, `gs://`, `az://`) and Checkpoint settings
//! into typed provider configs before any request is sent.

use std::collections::BTreeMap;

use ::url::Url;
use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::checkpoint::{
    CHECKPOINT_OBJECT_STORAGE_AZ_ACCOUNT, CHECKPOINT_OBJECT_STORAGE_AZ_ACCOUNT_KEY,
    CHECKPOINT_OBJECT_STORAGE_AZ_ENDPOINT, CHECKPOINT_OBJECT_STORAGE_AZ_SAS_TOKEN,
    CHECKPOINT_OBJECT_STORAGE_GS_ACCESS_TOKEN, CHECKPOINT_OBJECT_STORAGE_GS_ENDPOINT,
    CHECKPOINT_OBJECT_STORAGE_S3_ACCESS_KEY_ID, CHECKPOINT_OBJECT_STORAGE_S3_ENDPOINT,
    CHECKPOINT_OBJECT_STORAGE_S3_REGION, CHECKPOINT_OBJECT_STORAGE_S3_SECRET_ACCESS_KEY,
    CHECKPOINT_OBJECT_STORAGE_S3_SESSION_TOKEN,
};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::secret_reference::SecretReference;
use secrecy::{ExposeSecret as _, SecretString};

use super::url::{self, Scheme};
use super::{StoreError, azure, gcs, s3};
use crate::aws_signing::Credentials as AwsCredentials;
use crate::secrets::{Purpose, RunSecrets};
use crate::settings::Resolved;

/// Default S3 signing region when unset.
const DEFAULT_S3_REGION: &str = "us-east-1";

/// Resolved store configuration, with all credentials parsed up front.
#[derive(Clone, Debug)]
pub(super) enum StoreConfig {
    S3(s3::S3Config),
    Gcs(gcs::GcsConfig),
    Azure(azure::AzureConfig),
}

impl StoreConfig {
    pub(super) const fn scheme(&self) -> Scheme {
        match self {
            Self::S3(_) => Scheme::S3,
            Self::Gcs(_) => Scheme::Gs,
            Self::Azure(_) => Scheme::Az,
        }
    }

    pub(super) fn endpoint_urls(&self) -> Result<Vec<Url>, StoreError> {
        match self {
            Self::S3(cfg) => Ok(vec![cfg.endpoint_url()?]),
            Self::Gcs(cfg) => cfg.endpoint_urls(),
            Self::Azure(cfg) => Ok(vec![cfg.endpoint_url()?]),
        }
    }
}

/// Parsed bucket, combined key prefix, and resolved store configuration for a
/// Sink object-storage URL (`s3://`, `gs://`, `az://`).
#[derive(Clone, Debug)]
pub(super) struct ParsedSinkUrl {
    pub(super) bucket: String,
    pub(super) prefix: String,
    pub(super) config: StoreConfig,
}

pub(super) fn parse_sink_url(
    scheme: Scheme,
    destination: &str,
    target_prefix: Option<&str>,
) -> Result<ParsedSinkUrl, StoreError> {
    let url = Url::parse(destination.trim())
        .map_err(|err| StoreError::InvalidConfig(format!("invalid object-storage URL: {err}")))?;
    if Scheme::from_scheme_str(url.scheme()) != Some(scheme) {
        return Err(StoreError::InvalidConfig(format!(
            "expected `{}://` URL, got `{}://`",
            scheme.as_str(),
            url.scheme()
        )));
    }
    let bucket = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| StoreError::InvalidConfig("missing bucket/container".to_owned()))?
        .to_owned();
    let url_prefix = url::percent_decode(url.path().trim_matches('/'));
    let prefix = match (
        url_prefix.is_empty(),
        target_prefix.map(|p| p.trim_matches('/')),
    ) {
        (true, Some(t)) if !t.is_empty() => t.to_owned(),
        (false, Some(t)) if !t.is_empty() => format!("{url_prefix}/{t}"),
        (false, _) => url_prefix,
        (true, _) => String::new(),
    };
    let params: BTreeMap<String, String> = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    let config = match scheme {
        Scheme::S3 => StoreConfig::S3(parse_s3_sink_config(&url, &params)?),
        Scheme::Gs => StoreConfig::Gcs(parse_gcs_sink_config(&params)?),
        Scheme::Az => StoreConfig::Azure(parse_azure_sink_config(&url, &params)?),
    };
    Ok(ParsedSinkUrl {
        bucket,
        prefix,
        config,
    })
}

fn parse_s3_sink_config(
    url: &Url,
    params: &BTreeMap<String, String>,
) -> Result<s3::S3Config, StoreError> {
    let endpoint = params.get("endpoint").filter(|s| !s.is_empty()).cloned();
    let region = params
        .get("region")
        .filter(|s| !s.is_empty())
        .map_or_else(|| DEFAULT_S3_REGION.to_owned(), Clone::clone);
    let skip_signature = params
        .get("skip_signature")
        .is_some_and(|v| v == "true" || v == "1");
    let credentials = if skip_signature {
        None
    } else {
        let access_key = params
            .get("access_key_id")
            .cloned()
            .or_else(|| (!url.username().is_empty()).then(|| url::percent_decode(url.username())));
        let secret_key = params
            .get("secret_access_key")
            .cloned()
            .or_else(|| url.password().map(url::percent_decode));
        let session_token = params
            .get("session_token")
            .filter(|s| !s.is_empty())
            .cloned()
            .map(SecretString::from);
        match (access_key, secret_key) {
            (Some(id), Some(secret)) => Some(AwsCredentials {
                access_key_id: id,
                secret_access_key: SecretString::from(secret),
                session_token,
            }),
            (None, None) => {
                if session_token.is_some() {
                    return Err(StoreError::InvalidConfig(
                        "S3 `session_token` requires `access_key_id` and `secret_access_key`"
                            .to_owned(),
                    ));
                }
                None
            }
            _ => {
                return Err(StoreError::InvalidConfig(
                    "S3 `access_key_id` and `secret_access_key` must both be set".to_owned(),
                ));
            }
        }
    };
    Ok(s3::S3Config {
        endpoint,
        region,
        credentials,
    })
}

fn parse_gcs_sink_config(params: &BTreeMap<String, String>) -> Result<gcs::GcsConfig, StoreError> {
    let endpoint = params.get("endpoint").filter(|s| !s.is_empty()).cloned();
    let auth = if let Some(key_json) = params.get("service_account_key").filter(|s| !s.is_empty()) {
        gcs::GcsAuth::ServiceAccount(gcs::ServiceAccountAuth::parse(key_json)?)
    } else if let Some(token) = params.get("access_token").filter(|s| !s.is_empty()) {
        gcs::GcsAuth::Bearer(SecretString::from(token.clone()))
    } else {
        gcs::GcsAuth::None
    };
    Ok(gcs::GcsConfig { endpoint, auth })
}

fn parse_azure_sink_config(
    url: &Url,
    params: &BTreeMap<String, String>,
) -> Result<azure::AzureConfig, StoreError> {
    let use_emulator = params
        .get("use_emulator")
        .is_some_and(|v| v == "true" || v == "1");
    let endpoint = params
        .get("endpoint")
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| use_emulator.then(|| azure::AZURITE_DEFAULT_ENDPOINT.to_owned()));
    let account = params
        .get("account")
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| (!url.username().is_empty()).then(|| url::percent_decode(url.username())))
        .or_else(|| use_emulator.then(|| azure::AZURITE_DEFAULT_ACCOUNT.to_owned()));
    let access_key = params
        .get("access_key")
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| url.password().map(url::percent_decode))
        .or_else(|| {
            (use_emulator && !params.contains_key("sas_token"))
                .then(|| azure::AZURITE_DEFAULT_KEY.to_owned())
        });
    let sas_token = params
        .get("sas_token")
        .filter(|s| !s.is_empty())
        .cloned()
        .map(SecretString::from);
    let auth = match (access_key, sas_token) {
        (Some(key), _) => {
            let acct = account.clone().ok_or_else(|| {
                StoreError::InvalidConfig(
                    "Azure `access_key` requires `account` to be set".to_owned(),
                )
            })?;
            Some(azure::AzureAuth::SharedKey {
                account: acct,
                key: SecretString::from(key),
            })
        }
        (None, Some(sas)) => Some(azure::AzureAuth::SasToken(sas)),
        (None, None) => None,
    };
    Ok(azure::AzureConfig {
        endpoint,
        account,
        auth,
    })
}

async fn resolve_secret_setting(
    setting: &'static Setting,
    settings: &Resolved,
    secrets: &RunSecrets,
    run_id: Option<&RunId>,
) -> Result<Option<SecretString>, StoreError> {
    let Some(reference) = settings.get::<Option<SecretReference>>(setting) else {
        return Ok(None);
    };
    let layer = settings.effective(setting).map(|e| e.layer);
    let purpose = Purpose {
        placeholder: setting.name,
        domain: None,
        domains: &[],
        layer,
        run_id,
    };
    let value = secrets
        .resolve(&reference, &purpose)
        .await
        .map_err(|error| StoreError::CredentialUnavailable {
            setting: setting.name,
            reason: error.to_string(),
        })?;
    Ok(Some(value))
}

pub(super) async fn resolve_checkpoint_config(
    scheme: Scheme,
    settings: &Resolved,
    secrets: &RunSecrets,
    run_id: Option<&RunId>,
) -> Result<StoreConfig, StoreError> {
    match scheme {
        Scheme::S3 => resolve_s3_config(settings, secrets, run_id)
            .await
            .map(StoreConfig::S3),
        Scheme::Gs => resolve_gcs_config(settings, secrets, run_id)
            .await
            .map(StoreConfig::Gcs),
        Scheme::Az => resolve_azure_config(settings, secrets, run_id)
            .await
            .map(StoreConfig::Azure),
    }
}

async fn resolve_s3_config(
    settings: &Resolved,
    secrets: &RunSecrets,
    run_id: Option<&RunId>,
) -> Result<s3::S3Config, StoreError> {
    let endpoint = settings
        .get::<Option<&str>>(&CHECKPOINT_OBJECT_STORAGE_S3_ENDPOINT)
        .map(str::to_owned);
    let region = settings
        .get::<Option<&str>>(&CHECKPOINT_OBJECT_STORAGE_S3_REGION)
        .unwrap_or(DEFAULT_S3_REGION)
        .to_owned();
    let access_key = resolve_secret_setting(
        &CHECKPOINT_OBJECT_STORAGE_S3_ACCESS_KEY_ID,
        settings,
        secrets,
        run_id,
    )
    .await?;
    let secret_key = resolve_secret_setting(
        &CHECKPOINT_OBJECT_STORAGE_S3_SECRET_ACCESS_KEY,
        settings,
        secrets,
        run_id,
    )
    .await?;
    let session_token = resolve_secret_setting(
        &CHECKPOINT_OBJECT_STORAGE_S3_SESSION_TOKEN,
        settings,
        secrets,
        run_id,
    )
    .await?;
    let credentials = match (access_key, secret_key) {
        (Some(id), Some(secret)) => Some(AwsCredentials {
            access_key_id: id.expose_secret().to_owned(),
            secret_access_key: secret,
            session_token,
        }),
        (None, None) => {
            if session_token.is_some() {
                return Err(StoreError::InvalidConfig(
                    "`checkpoint.object_storage.s3.session_token` requires `access_key_id` and `secret_access_key`".to_owned(),
                ));
            }
            None
        }
        _ => {
            return Err(StoreError::InvalidConfig(
                "`checkpoint.object_storage.s3.access_key_id` and `secret_access_key` must both be set".to_owned(),
            ));
        }
    };
    Ok(s3::S3Config {
        endpoint,
        region,
        credentials,
    })
}

async fn resolve_gcs_config(
    settings: &Resolved,
    secrets: &RunSecrets,
    run_id: Option<&RunId>,
) -> Result<gcs::GcsConfig, StoreError> {
    let endpoint = settings
        .get::<Option<&str>>(&CHECKPOINT_OBJECT_STORAGE_GS_ENDPOINT)
        .map(str::to_owned);
    let access_token = resolve_secret_setting(
        &CHECKPOINT_OBJECT_STORAGE_GS_ACCESS_TOKEN,
        settings,
        secrets,
        run_id,
    )
    .await?;
    let auth = match access_token {
        Some(token) => gcs::GcsAuth::Bearer(token),
        None => gcs::GcsAuth::None,
    };
    Ok(gcs::GcsConfig { endpoint, auth })
}

async fn resolve_azure_config(
    settings: &Resolved,
    secrets: &RunSecrets,
    run_id: Option<&RunId>,
) -> Result<azure::AzureConfig, StoreError> {
    let endpoint = settings
        .get::<Option<&str>>(&CHECKPOINT_OBJECT_STORAGE_AZ_ENDPOINT)
        .map(str::to_owned);
    let account = settings
        .get::<Option<&str>>(&CHECKPOINT_OBJECT_STORAGE_AZ_ACCOUNT)
        .map(str::to_owned);
    let account_key = resolve_secret_setting(
        &CHECKPOINT_OBJECT_STORAGE_AZ_ACCOUNT_KEY,
        settings,
        secrets,
        run_id,
    )
    .await?;
    let sas_token = resolve_secret_setting(
        &CHECKPOINT_OBJECT_STORAGE_AZ_SAS_TOKEN,
        settings,
        secrets,
        run_id,
    )
    .await?;
    let auth = match (account_key, sas_token) {
        (Some(key), _) => {
            let acct = account.clone().ok_or_else(|| {
                StoreError::InvalidConfig(
                    "`checkpoint.object_storage.az.account_key` requires `checkpoint.object_storage.az.account`".to_owned(),
                )
            })?;
            Some(azure::AzureAuth::SharedKey { account: acct, key })
        }
        (None, Some(sas)) => Some(azure::AzureAuth::SasToken(sas)),
        (None, None) => None,
    };
    Ok(azure::AzureConfig {
        endpoint,
        account,
        auth,
    })
}
