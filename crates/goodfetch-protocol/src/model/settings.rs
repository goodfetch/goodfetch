//! Model selection and declared provider settings (ADR 0101): `ai.model`,
//! `ai.providers.<name>` (`format`, `base_url`, `api_key`, `headers`), the
//! validated [`ModelReference`] value type, and [`MODEL_NOT_CONFIGURED`].

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use crate::catalog::{
    Authority, ErrorCodeDefinition, ErrorGroup, Setting, SettingJson, ValueKind, ValueShape,
    shape_json,
};
use crate::secret_reference::SecretReference;

use super::ARRIVED_IN;

/// Maximum allowed length for a declared provider's `base_url`, matching
/// `http::Uri`'s practical safety limit without accepting pathological input.
const MAX_BASE_URL_LEN: usize = 2048;

/// Maximum byte length of a [`ModelReference`] (`<provider>/<model id>`).
const MAX_MODEL_REFERENCE_LEN: usize = 256;

/// Maximum byte length of a provider name in `ai.providers.<name>` and the
/// provider segment of a [`ModelReference`].
const MAX_PROVIDER_NAME_LEN: usize = 64;

/// Why text is not a valid [`ModelReference`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ModelReferenceError {
    /// The reference exceeds [`MAX_MODEL_REFERENCE_LEN`] bytes.
    #[error("model reference must be at most {max} bytes")]
    TooLong {
        /// Maximum permitted byte length.
        max: usize,
    },
    /// No `/` separates provider and model identifier.
    #[error("expected `<provider>/<model id>` such as `lab/qwen3`, missing `/`")]
    MissingSlash,
    /// The provider segment is empty or uses disallowed characters.
    #[error(
        "provider name `{0}` must start with an ASCII lowercase letter or digit and contain only `a-z`, `0-9`, `-` or `_`"
    )]
    InvalidProvider(String),
    /// The model identifier after `/` is empty, has surrounding whitespace, or
    /// contains control characters.
    #[error(
        "model identifier after `/` must be non-empty without control characters or surrounding whitespace"
    )]
    InvalidModelId,
}

/// A validated Model reference (`<provider>/<model id>`, ADR 0101): a provider
/// name, a slash, and that provider's own model identifier verbatim (which may
/// itself contain slashes, colons or dots, e.g. `vercel/anthropic/claude-sonnet-4.5`
/// or `ollama/qwen3:8b`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelReference {
    raw: String,
    slash: usize,
}

impl ModelReference {
    /// Parses `text` as `<provider>/<model id>`.
    ///
    /// # Errors
    ///
    /// Returns [`ModelReferenceError`] when the slash is missing, the provider
    /// name is invalid, or the model ID is empty or malformed.
    pub fn parse(text: &str) -> Result<Self, ModelReferenceError> {
        if text.len() > MAX_MODEL_REFERENCE_LEN {
            return Err(ModelReferenceError::TooLong {
                max: MAX_MODEL_REFERENCE_LEN,
            });
        }
        let Some((provider, model_id)) = text.split_once('/') else {
            return Err(ModelReferenceError::MissingSlash);
        };
        if !is_valid_provider_name(provider) {
            return Err(ModelReferenceError::InvalidProvider(provider.to_owned()));
        }
        if model_id.is_empty()
            || model_id != model_id.trim()
            || model_id.chars().any(char::is_control)
        {
            return Err(ModelReferenceError::InvalidModelId);
        }
        Ok(Self {
            raw: text.to_owned(),
            slash: provider.len(),
        })
    }

    /// The full `<provider>/<model id>` string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// The provider name before the first `/`.
    #[must_use]
    pub fn provider(&self) -> &str {
        &self.raw[..self.slash]
    }

    /// The provider's own model identifier verbatim, after the first `/`.
    #[must_use]
    pub fn model_id(&self) -> &str {
        &self.raw[self.slash + 1..]
    }

    /// Consumes the reference into its owned `<provider>/<model id>` string.
    #[must_use]
    pub fn into_string(self) -> String {
        self.raw
    }
}

impl fmt::Display for ModelReference {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.raw)
    }
}

impl FromStr for ModelReference {
    type Err = ModelReferenceError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl Serialize for ModelReference {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.raw)
    }
}

impl<'de> Deserialize<'de> for ModelReference {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

impl SettingJson for ModelReference {
    fn into_setting_json(self) -> Value {
        Value::String(self.raw)
    }
}

/// Whether `name` is a valid provider name in `ai.providers.<name>` and the
/// provider segment of a [`ModelReference`].
#[must_use]
pub fn is_valid_provider_name(name: &str) -> bool {
    if name.len() > MAX_PROVIDER_NAME_LEN {
        return false;
    }
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes.all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
    })
}

/// `ai.model`'s values: a validated [`ModelReference`].
pub const MODEL_REFERENCE_SHAPE: ValueShape = ValueShape {
    name: "ModelReference",
    check: |value| match value.as_str() {
        Some(text) => ModelReference::parse(text)
            .map(drop)
            .map_err(|error| error.to_string()),
        None => Err(format!(
            "expected a Model reference `<provider>/<model id>` such as `lab/qwen3`, found `{value}`"
        )),
    },
    schema: || {
        json!({
            "type": "string",
            "pattern": "^[a-z0-9][a-z0-9_-]*/[^\\s\\x00-\\x1f].*$",
            "description": "A Model reference `<provider>/<model id>`, such as `lab/qwen3`, `anthropic/claude-sonnet-4-5` or `vercel/anthropic/claude-sonnet-4.5` (ADR 0101).",
        })
    },
    examples: || {
        vec![
            json!("lab/qwen3"),
            json!("anthropic/claude-sonnet-4-5"),
            json!("vercel/anthropic/claude-sonnet-4.5"),
        ]
    },
};

fn none() -> Value {
    Value::Null
}

/// `ai.model` (ADR 0101).
pub const AI_MODEL: Setting = Setting {
    name: "ai.model",
    description: "The Model reference (`<provider>/<model id>`, such as `lab/qwen3` or `anthropic/claude-sonnet-4-5`) used by AI operations in this scope when a call passes no `model`. None by default: no model is called unless one is configured, and a call needing a model fails with `model_not_configured`. Settable at any scope (connection, Run, Label, Session or page); a call's `model` argument overrides it for that call (ADR 0101).",
    kind: ValueKind::Shape(&MODEL_REFERENCE_SHAPE),
    default: none,
    clearable: true,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// The wire format a declared Model provider speaks (ADRs 0012 and 0101).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelProviderFormat {
    /// OpenAI-compatible Chat Completions API.
    Openai,
    /// Anthropic Messages API.
    Anthropic,
    /// Google Gemini `GenerateContent` API.
    Gemini,
}

impl ModelProviderFormat {
    /// Its canonical `snake_case` wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        crate::wire_name::of(&self)
    }
}

/// One declared Model provider entry under `ai.providers.<name>` (ADR 0101).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeclaredModelProvider {
    /// The API format the provider speaks (`openai`, `anthropic` or `gemini`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub format: ModelProviderFormat,
    /// The provider's HTTP or HTTPS base URL, without credentials, query or
    /// fragment, such as `http://127.0.0.1:8080/v1` or `https://api.example.test/v1`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub base_url: String,
    /// Optional API key as a Secret reference (`env:NAME`, etc.); never a raw
    /// key value. Sent only to `base_url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub api_key: Option<String>,
    /// Optional additional HTTP headers sent only to `base_url`; every header
    /// value is a Secret reference, never a literal secret.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub headers: BTreeMap<String, String>,
}

impl DeclaredModelProvider {
    /// Validates every field of a declared provider entry at the settings
    /// boundary.
    ///
    /// # Errors
    ///
    /// Describes the invalid `base_url`, `api_key`, or `headers` entry without
    /// echoing any rejected secret value.
    pub fn validate(&self) -> Result<(), String> {
        validate_provider_base_url(&self.base_url)?;
        if let Some(api_key) = &self.api_key {
            SecretReference::parse(api_key).map_err(|error| {
                format!(
                    "`api_key` must be a Secret reference such as `env:LAB_API_KEY`: {error}; a raw key value is never accepted"
                )
            })?;
        }
        for (header_name, secret_ref) in &self.headers {
            if !is_valid_header_name(header_name) {
                return Err(format!(
                    "`headers` contains an invalid HTTP header name `{header_name}`"
                ));
            }
            if is_forbidden_provider_header(header_name) {
                return Err(format!(
                    "`headers` may not set reserved HTTP header `{header_name}`; pass API keys through `api_key`"
                ));
            }
            SecretReference::parse(secret_ref).map_err(|error| {
                format!(
                    "`headers.{header_name}` must be a Secret reference such as `env:LAB_HEADER`: {error}; a raw secret value is never accepted"
                )
            })?;
        }
        Ok(())
    }
}

impl SettingJson for DeclaredModelProvider {
    fn into_setting_json(self) -> Value {
        shape_json(self)
    }
}

/// Validates a declared provider's `base_url` with `url::Url`: `http://` or
/// `https://`, valid host (rejecting invalid IPv6 literals and IPv6 zone IDs),
/// no backslashes, no embedded credentials (`@`), no query (`?`), no fragment
/// (`#`), no port `0`, no control characters or whitespace, and bounded length.
fn validate_provider_base_url(url: &str) -> Result<(), String> {
    if url.is_empty() || url.len() > MAX_BASE_URL_LEN {
        return Err(format!(
            "`base_url` must be a non-empty `http://` or `https://` URL up to {MAX_BASE_URL_LEN} bytes"
        ));
    }
    if url.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err("`base_url` must not contain whitespace or control characters".to_owned());
    }
    if url.contains('\\') {
        return Err("`base_url` must not contain backslashes".to_owned());
    }
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| "`base_url` must start with `http://` or `https://`".to_owned())?;
    let raw_authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if raw_authority.is_empty() {
        return Err("`base_url` must include a host".to_owned());
    }
    if raw_authority.contains('@') {
        return Err(
            "`base_url` must not contain embedded credentials; pass credentials through `api_key` or `headers` as Secret references"
                .to_owned(),
        );
    }
    if rest.contains('?') || rest.contains('#') {
        return Err("`base_url` must not include a query string or fragment".to_owned());
    }
    let parsed =
        Url::parse(url).map_err(|error| format!("`base_url` is not a valid URL: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("`base_url` must start with `http://` or `https://`".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(
            "`base_url` must not contain embedded credentials; pass credentials through `api_key` or `headers` as Secret references"
                .to_owned(),
        );
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("`base_url` must not include a query string or fragment".to_owned());
    }
    if parsed.host().is_none() || parsed.host_str().is_none_or(str::is_empty) {
        return Err("`base_url` must include a host".to_owned());
    }
    if parsed.port() == Some(0) {
        return Err("`base_url` port must be between 1 and 65535".to_owned());
    }
    Ok(())
}

/// Headers that `ai.providers.<name>.headers` may never override (security
/// boundary: credentials come from `api_key`, framing/routing headers come
/// from the HTTP client).
#[must_use]
pub fn is_forbidden_provider_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("host")
        || name.eq_ignore_ascii_case("content-length")
}

/// Validates an HTTP header token name (RFC 9110 `tchar`).
fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// `ai.providers.<name>`'s values: a [`DeclaredModelProvider`].
pub const DECLARED_MODEL_PROVIDER_SHAPE: ValueShape = ValueShape {
    name: "DeclaredModelProvider",
    check: |value| {
        let provider = serde_json::from_value::<DeclaredModelProvider>(value.clone())
            .map_err(|error| format!("expected a declared Model provider entry: {error}"))?;
        provider.validate()
    },
    schema: || {
        let schema = SchemaSettings::draft2020_12()
            .with(|settings| settings.inline_subschemas = true)
            .into_generator()
            .into_root_schema_for::<DeclaredModelProvider>();
        let mut schema = serde_json::to_value(schema).expect("invariant: a JSON Schema is JSON");
        if let Some(object) = schema.as_object_mut() {
            object.remove("$schema");
            object.remove("title");
        }
        schema
    },
    examples: || {
        vec![json!({
            "format": "openai",
            "base_url": "http://127.0.0.1:8080/v1",
            "api_key": "env:LAB_API_KEY",
            "headers": { "x-tenant": "env:LAB_TENANT" },
        })]
    },
};

fn no_providers() -> Value {
    json!({})
}

/// `ai.providers` (ADR 0101).
pub const AI_PROVIDERS: Setting = Setting {
    name: "ai.providers",
    description: "Declared Model providers, as `ai.providers.<name>`: `format` (`openai`, `anthropic` or `gemini`), `base_url`, optional `api_key` (a Secret reference, never a literal key) and optional `headers` (each value a Secret reference). `api_key` and `headers` go only to the declared `base_url`. Empty by default. Set at the connection, a Run or a Session by the program's own code, configuration or an Operator policy: a Recipe may not set it, and a Client acting for a model is refused with `setting_locked` (ADR 0101).",
    kind: ValueKind::Map(&ValueKind::Shape(&DECLARED_MODEL_PROVIDER_SHAPE)),
    default: no_providers,
    clearable: false,
    authority: Authority::NotByRecipeOrModel,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// An AI call needed a model and none is configured (ADRs 0091 and 0101).
pub const MODEL_NOT_CONFIGURED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "model_not_configured",
    description: "The AI operation needed a model and none is configured for this call or scope. Pass `model` on the call or set `ai.model` (ADR 0091, ADR 0101).",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// What `model_not_configured` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelNotConfiguredDetails {
    /// How to configure a model (`ai.model` or per-call `model`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: String,
}
