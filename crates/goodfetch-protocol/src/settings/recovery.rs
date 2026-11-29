//! `session.recovery.refresh` (ADRs 0006 and 0092; ticket #747): a declared
//! refresh request `{ url, method }` (`GET` or `POST`) sent through
//! `page.request` on the Session as the first step of the lost-login recovery
//! ladder.

use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::catalog::ValueShape;

/// The HTTP method a declared `session.recovery.refresh` request sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "UPPERCASE")]
pub enum RefreshMethod {
    /// HTTP `GET`.
    Get,
    /// HTTP `POST`.
    Post,
}

impl RefreshMethod {
    /// Its uppercase HTTP method name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
        }
    }
}

/// The `session.recovery.refresh` setting value: `{ url, method }`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionRecoveryRefresh {
    /// The HTTP(S) URL to request on the Session to refresh its login.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// The HTTP method to send (`GET` or `POST`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub method: RefreshMethod,
}

/// Validates a `session.recovery.refresh` setting value (`{ url, method }`).
fn check_refresh(value: &Value) -> Result<(), String> {
    let parsed: SessionRecoveryRefresh =
        serde_json::from_value(value.clone()).map_err(|error| error.to_string())?;
    let trimmed = parsed.url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(format!(
            "`session.recovery.refresh.url` must be an HTTP(S) URL, got `{}`",
            parsed.url
        ));
    }
    Ok(())
}

/// The [`ValueShape`] of `session.recovery.refresh`.
pub const SESSION_RECOVERY_REFRESH_SHAPE: ValueShape = ValueShape {
    name: "SessionRecoveryRefresh",
    check: check_refresh,
    schema: || {
        let schema = SchemaSettings::draft2020_12()
            .with(|settings| settings.inline_subschemas = true)
            .into_generator()
            .into_root_schema_for::<SessionRecoveryRefresh>();
        let mut schema = serde_json::to_value(schema).expect("invariant: a JSON Schema is JSON");
        if let Some(object) = schema.as_object_mut() {
            object.remove("$schema");
            object.remove("title");
        }
        schema
    },
    examples: || {
        vec![
            json!({ "url": "https://app.example/auth/refresh", "method": "POST" }),
            json!({ "url": "https://app.example/session/renew", "method": "GET" }),
        ]
    },
};
