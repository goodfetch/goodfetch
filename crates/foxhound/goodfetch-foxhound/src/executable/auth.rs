//! `auth <provider>` (ADR 0026; spec #611, ticket #1515): a hand-written
//! loopback OAuth 2.0 + PKCE (S256) flow for a Sink's destination.
//!
//! It exists only on a terminal: under `--json`, in a pipe, from a script or
//! in CI it is refused with `person_required` (exit `4`) before binding a
//! socket or opening a browser. On a terminal, it binds an ephemeral loopback
//! listener (`127.0.0.1:0`), opens the system browser to the provider's
//! authorization URL, exchanges the returned authorization code at the token
//! endpoint, stores the tokens in a writable Secret provider (`keychain:` or
//! encrypted `secretfile:`), and prints ONLY the Secret reference on stdout —
//! never any literal token.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Args as _, Command, ValueEnum};
use data_encoding::BASE64URL_NOPAD;
use goodfetch_collie::executable::Machine;
use goodfetch_collie::executable::catalog_commands::{StandaloneCall, StandaloneCommand};
use goodfetch_collie::executable::exit_codes;
use goodfetch_collie::executable::output::{self, ColourFlag, Human};
use goodfetch_collie::executable::prompts;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::secrets::{Keychain, write_secret_file};
use goodfetch_engine::tasks::TaskOwner;
use goodfetch_engine::tls::{CertificateExceptions, SharedTrust, Trust};
use goodfetch_engine::{Dependencies, Engine};
use goodfetch_protocol::cli;
use goodfetch_protocol::secret_reference::SecretReference;
use secrecy::SecretString;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use url::Url;

/// `auth <provider>`, a Foxhound-only top-level hand-written command.
pub(super) const COMMAND: StandaloneCommand = StandaloneCommand {
    name: NAME,
    command,
    read,
};

const NAME: &str = "auth";
const ARG_PROVIDER: &str = "provider";
const ARG_CLIENT_ID: &str = "client-id";
const ARG_CLIENT_SECRET: &str = "client-secret";
const ARG_AUTHORIZE_URL: &str = "authorize-url";
const ARG_TOKEN_URL: &str = "token-url";
const ARG_SCOPE: &str = "scope";
const ARG_SECRET_PROVIDER: &str = "secret-provider";
const ARG_SECRET_NAME: &str = "secret-name";
const ARG_JSON: &str = "json";

/// Maximum time to wait for the browser loopback callback.
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);

/// Maximum HTTP request head size read on the loopback callback listener.
const MAX_CALLBACK_BYTES: usize = 16 * 1024;

/// Which writable Secret provider stores the obtained OAuth token.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
enum SecretStoreChoice {
    /// OS keychain when available, falling back to `secretfile:` in Goodfetch home.
    #[default]
    Auto,
    /// OS keychain (`keychain:goodfetch/<name>`).
    Keychain,
    /// Encrypted local file (`secretfile:<name>`).
    Secretfile,
}

/// Built-in OAuth endpoints for well-known Sink destinations (ADR 0026).
struct ProviderDefaults {
    authorize_url: &'static str,
    token_url: &'static str,
    default_scope: &'static str,
    offline_prompt: bool,
}

fn built_in_provider(name: &str) -> Option<ProviderDefaults> {
    match name {
        "google" | "google_drive" | "google_sheets" => Some(ProviderDefaults {
            authorize_url: "https://accounts.google.com/o/oauth2/v2/auth",
            token_url: "https://oauth2.googleapis.com/token",
            default_scope: "https://www.googleapis.com/auth/drive.file",
            offline_prompt: true,
        }),
        "dropbox" => Some(ProviderDefaults {
            authorize_url: "https://www.dropbox.com/oauth2/authorize",
            token_url: "https://api.dropboxapi.com/oauth2/token",
            default_scope: "files.content.write",
            offline_prompt: false,
        }),
        "onedrive" => Some(ProviderDefaults {
            authorize_url: "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
            token_url: "https://login.microsoftonline.com/common/oauth2/v2.0/token",
            default_scope: "Files.ReadWrite offline_access",
            offline_prompt: false,
        }),
        "box" => Some(ProviderDefaults {
            authorize_url: "https://account.box.com/api/oauth2/authorize",
            token_url: "https://api.box.com/oauth2/token",
            default_scope: "root_readwrite",
            offline_prompt: false,
        }),
        "airtable" => Some(ProviderDefaults {
            authorize_url: "https://airtable.com/oauth2/v1/authorize",
            token_url: "https://airtable.com/oauth2/v1/token",
            default_scope: "data.records:write schema.bases:read",
            offline_prompt: false,
        }),
        "notion" => Some(ProviderDefaults {
            authorize_url: "https://api.notion.com/v1/oauth/authorize",
            token_url: "https://api.notion.com/v1/oauth/token",
            default_scope: "",
            offline_prompt: false,
        }),
        _ => None,
    }
}

fn command() -> Command {
    let command = Command::new(NAME)
        .about("Obtains OAuth tokens for a Sink destination through a loopback browser flow, stores them as a Secret reference, and prints the reference")
        .arg(
            Arg::new(ARG_PROVIDER)
                .value_name("PROVIDER")
                .required(true)
                .help("OAuth provider / Sink destination name (e.g. `google`, `dropbox`, `onedrive`, `box`, `airtable`, `notion`, or a custom name)"),
        )
        .arg(
            Arg::new(ARG_CLIENT_ID)
                .long(ARG_CLIENT_ID)
                .value_name("ID")
                .help("OAuth client ID (bring-your-own OAuth client)"),
        )
        .arg(
            Arg::new(ARG_CLIENT_SECRET)
                .long(ARG_CLIENT_SECRET)
                .value_name("SECRET_REF")
                .help("Optional Secret reference holding the OAuth client secret (`env:NAME`, `secretfile:...`)"),
        )
        .arg(
            Arg::new(ARG_AUTHORIZE_URL)
                .long(ARG_AUTHORIZE_URL)
                .value_name("URL")
                .help("Authorization endpoint URL (overrides the provider's default)"),
        )
        .arg(
            Arg::new(ARG_TOKEN_URL)
                .long(ARG_TOKEN_URL)
                .value_name("URL")
                .help("Token endpoint URL (overrides the provider's default)"),
        )
        .arg(
            Arg::new(ARG_SCOPE)
                .long(ARG_SCOPE)
                .value_name("SCOPE")
                .help("Space-separated OAuth scopes (overrides the provider's default)"),
        )
        .arg(
            Arg::new(ARG_SECRET_PROVIDER)
                .long(ARG_SECRET_PROVIDER)
                .value_name("STORE")
                .value_parser(clap::value_parser!(SecretStoreChoice))
                .default_value("auto")
                .help("Writable Secret provider to store the token in (`auto`, `keychain`, `secretfile`)"),
        )
        .arg(
            Arg::new(ARG_SECRET_NAME)
                .long(ARG_SECRET_NAME)
                .value_name("NAME")
                .help("Secret name suffix (defaults to `oauth-<provider>`)"),
        )
        .arg(
            Arg::new(ARG_JSON)
                .long(ARG_JSON)
                .action(ArgAction::SetTrue)
                .help("Refused with `person_required`: `auth` runs only interactively on a terminal"),
        );
    ColourFlag::augment_args(command)
}

fn read(matches: &ArgMatches) -> Box<dyn StandaloneCall> {
    Box::new(AuthCall {
        provider: matches
            .get_one::<String>(ARG_PROVIDER)
            .cloned()
            .unwrap_or_default(),
        client_id: matches.get_one::<String>(ARG_CLIENT_ID).cloned(),
        client_secret: matches.get_one::<String>(ARG_CLIENT_SECRET).cloned(),
        authorize_url: matches.get_one::<String>(ARG_AUTHORIZE_URL).cloned(),
        token_url: matches.get_one::<String>(ARG_TOKEN_URL).cloned(),
        scope: matches.get_one::<String>(ARG_SCOPE).cloned(),
        secret_provider: matches
            .get_one::<SecretStoreChoice>(ARG_SECRET_PROVIDER)
            .copied()
            .unwrap_or_default(),
        secret_name: matches.get_one::<String>(ARG_SECRET_NAME).cloned(),
        json: matches.get_flag(ARG_JSON),
    })
}

struct AuthCall {
    provider: String,
    client_id: Option<String>,
    client_secret: Option<String>,
    authorize_url: Option<String>,
    token_url: Option<String>,
    scope: Option<String>,
    secret_provider: SecretStoreChoice,
    secret_name: Option<String>,
    json: bool,
}

impl StandaloneCall for AuthCall {
    fn run(
        self: Box<Self>,
        _engine: &Engine,
        dependencies: Dependencies,
        _machine: &Machine<'_>,
        human: &Human,
    ) -> ExitCode {
        if let Err(exit) = prompts::require_person("auth", None, self.json, human) {
            return exit;
        }
        let runtime = match goodfetch_runtime::current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                human.failure(&format!("could not start async runtime: {error}"), &[]);
                return ExitCode::FAILURE;
            }
        };
        runtime.block_on(self.execute(dependencies, human))
    }
}

/// Persisted OAuth token record stored inside the encrypted Secret provider.
#[derive(Serialize)]
struct StoredOAuthToken {
    provider: String,
    token_type: String,
    access_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_in: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
}

struct ResolvedAuthConfig {
    provider: String,
    secret_name: String,
    client_id: String,
    authorize_url: Url,
    token_url: Url,
    scope: String,
    offline_prompt: bool,
    client_secret: Option<String>,
    secret_provider: SecretStoreChoice,
}

impl AuthCall {
    fn resolve_config(self) -> Result<ResolvedAuthConfig, String> {
        let provider = self.provider.trim().to_ascii_lowercase();
        if !valid_identifier(&provider) {
            return Err(format!(
                "`{}` is not a valid provider name: use 1..=64 lowercase ASCII letters, digits, `-` or `_`",
                self.provider
            ));
        }
        let secret_name = self
            .secret_name
            .unwrap_or_else(|| format!("oauth-{provider}"));
        if !valid_identifier(&secret_name) {
            return Err(format!(
                "`{secret_name}` is not a valid secret name: use 1..=64 ASCII letters, digits, `-` or `_`"
            ));
        }
        let defaults = built_in_provider(&provider);
        let authorize_raw = self
            .authorize_url
            .or_else(|| defaults.as_ref().map(|d| d.authorize_url.to_owned()))
            .ok_or_else(|| {
                format!(
                    "unknown OAuth provider `{provider}`: pass `--authorize-url` and `--token-url`"
                )
            })?;
        let token_raw = self
            .token_url
            .or_else(|| defaults.as_ref().map(|d| d.token_url.to_owned()))
            .ok_or_else(|| {
                format!(
                    "unknown OAuth provider `{provider}`: pass `--authorize-url` and `--token-url`"
                )
            })?;
        let client_id = self
            .client_id
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                "missing `--client-id`: pass the OAuth client ID for this provider".to_owned()
            })?;
        let authorize_url = parse_http_url(&authorize_raw, "--authorize-url")?;
        let token_url = parse_http_url(&token_raw, "--token-url")?;
        let scope = self
            .scope
            .or_else(|| defaults.as_ref().map(|d| d.default_scope.to_owned()))
            .unwrap_or_default();
        Ok(ResolvedAuthConfig {
            provider,
            secret_name,
            client_id,
            authorize_url,
            token_url,
            scope,
            offline_prompt: defaults.as_ref().is_some_and(|d| d.offline_prompt),
            client_secret: self.client_secret,
            secret_provider: self.secret_provider,
        })
    }

    #[expect(
        clippy::disallowed_types,
        reason = "CLI `auth <provider>` binds an ephemeral loopback callback socket outside any engine Run (ADRs 0026 and 0060)"
    )]
    async fn execute(self, mut dependencies: Dependencies, human: &Human) -> ExitCode {
        let mut config = match self.resolve_config() {
            Ok(config) => config,
            Err(message) => {
                human.failure(&message, &[]);
                return ExitCode::from(cli::USAGE.code);
            }
        };

        let client_secret = match config.client_secret.as_deref() {
            Some(raw_ref) => match resolve_client_secret(raw_ref, &dependencies).await {
                Ok(secret) => Some(secret),
                Err(message) => {
                    human.failure(&message, &[]);
                    return ExitCode::FAILURE;
                }
            },
            None => None,
        };

        let listener = match tokio::net::TcpListener::bind(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            0,
        ))
        .await
        {
            Ok(listener) => listener,
            Err(error) => {
                human.failure(
                    &format!("could not bind loopback OAuth callback listener: {error}"),
                    &[],
                );
                return ExitCode::FAILURE;
            }
        };
        let port = match listener.local_addr() {
            Ok(addr) => addr.port(),
            Err(error) => {
                human.failure(
                    &format!("could not read loopback callback address: {error}"),
                    &[],
                );
                return ExitCode::FAILURE;
            }
        };
        let redirect_uri = format!("http://127.0.0.1:{port}/callback");
        let state = random_token(&mut dependencies.entropy);
        let code_verifier = random_token(&mut dependencies.entropy);
        let code_challenge = BASE64URL_NOPAD.encode(&Sha256::digest(code_verifier.as_bytes()));
        append_authorize_params(&mut config, &redirect_uri, &state, &code_challenge);

        open_browser(&config.authorize_url, &dependencies.environment);
        output::note(&format!(
            "Waiting for OAuth callback on {redirect_uri}. Open this URL if your browser did not open: {}",
            config.authorize_url
        ));

        let code = match receive_callback(&listener, &state).await {
            Ok(code) => code,
            Err(message) => {
                human.failure(&message, &[]);
                return ExitCode::FAILURE;
            }
        };

        let token_payload = match exchange_code(
            &config.token_url,
            &config.provider,
            &config.client_id,
            client_secret.as_ref(),
            &code,
            &redirect_uri,
            &code_verifier,
            dependencies.clock,
        )
        .await
        {
            Ok(secret) => secret,
            Err(message) => {
                human.failure(&message, &[]);
                return ExitCode::FAILURE;
            }
        };

        match store_secret(
            config.secret_provider,
            &config.secret_name,
            &token_payload,
            &dependencies,
        )
        .await
        {
            Ok(reference) => {
                output::line(reference.as_str());
                ExitCode::from(exit_codes::SUCCESS)
            }
            Err(message) => {
                human.failure(&message, &[]);
                ExitCode::FAILURE
            }
        }
    }
}

fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn parse_http_url(raw: &str, flag: &str) -> Result<Url, String> {
    match Url::parse(raw) {
        Ok(url) if url.scheme() == "https" => Ok(url),
        Ok(url) if url.scheme() == "http" && is_loopback_host(&url) => Ok(url),
        Ok(url) if url.scheme() == "http" => Err(format!(
            "`{flag}` must use https for non-loopback hosts, got `{url}`"
        )),
        Ok(url) => Err(format!(
            "`{flag}` must use https (or loopback http), got `{}`",
            url.scheme()
        )),
        Err(error) => Err(format!("invalid `{flag}`: {error}")),
    }
}

fn append_authorize_params(
    config: &mut ResolvedAuthConfig,
    redirect_uri: &str,
    state: &str,
    code_challenge: &str,
) {
    let mut pairs = config.authorize_url.query_pairs_mut();
    pairs
        .append_pair("response_type", "code")
        .append_pair("client_id", &config.client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("state", state)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256");
    if !config.scope.is_empty() {
        pairs.append_pair("scope", &config.scope);
    }
    if config.offline_prompt {
        pairs
            .append_pair("access_type", "offline")
            .append_pair("prompt", "consent");
    }
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn random_token(entropy: &mut goodfetch_engine::entropy::Entropy) -> String {
    let mut bytes = [0u8; 32];
    for chunk in bytes.as_chunks_mut::<8>().0 {
        chunk.copy_from_slice(&entropy.next_u64().to_le_bytes());
    }
    BASE64URL_NOPAD.encode(&bytes)
}

/// Opens `url` in the system browser (or `$BROWSER` when set in `environment`).
///
/// Uses direct process spawning without invoking `cmd.exe` on Windows so query
/// parameters containing `&` are passed verbatim and cannot be interpreted as
/// shell metacharacters.
#[expect(
    clippy::disallowed_methods,
    reason = "CLI `auth <provider>` spawns the system browser once in its interactive command (ADR 0026)"
)]
fn open_browser(url: &Url, environment: &BTreeMap<OsString, OsString>) {
    let url_str = url.as_str();
    if let Some(browser) = environment
        .get(OsStr::new("BROWSER"))
        .filter(|value| !value.is_empty())
    {
        let _ = std::process::Command::new(browser)
            .arg(url_str)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        return;
    }
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(url_str);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", url_str]);
        c
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url_str);
        c
    };
    let _ = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

#[expect(
    clippy::disallowed_types,
    reason = "CLI `auth <provider>` reads a loopback OAuth callback request outside any engine Run (ADRs 0026 and 0060)"
)]
async fn read_callback_target(stream: &mut tokio::net::TcpStream) -> Option<Result<Url, ()>> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        match tokio::time::timeout(Duration::from_secs(10), stream.read(&mut chunk)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(read)) => {
                buffer.extend_from_slice(&chunk[..read]);
                if buffer.windows(4).any(|w| w == b"\r\n\r\n") || buffer.len() >= MAX_CALLBACK_BYTES
                {
                    break;
                }
            }
            Ok(Err(_)) | Err(_) => return None,
        }
    }
    if buffer.is_empty() {
        return None;
    }
    let Ok(request) = std::str::from_utf8(&buffer) else {
        return Some(Err(()));
    };
    let target = request
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .nth(1)
        .unwrap_or_default();
    Some(Url::parse(&format!("http://127.0.0.1{target}")).map_err(|_| ()))
}

/// Waits for an HTTP GET `/callback` on `listener` under `CALLBACK_TIMEOUT`,
/// replying `404 Not Found` to unrelated paths (such as `/favicon.ico`) and
/// skipping empty speculative browser preconnects, then verifies `state`,
/// responds with a plain HTML page, and returns the authorization `code`.
#[expect(
    clippy::disallowed_types,
    reason = "CLI `auth <provider>` accepts loopback OAuth callbacks outside any engine Run (ADRs 0026 and 0060)"
)]
async fn receive_callback(
    listener: &tokio::net::TcpListener,
    expected_state: &str,
) -> Result<String, String> {
    tokio::time::timeout(CALLBACK_TIMEOUT, async {
        loop {
            let (mut stream, _) = listener
                .accept()
                .await
                .map_err(|error| format!("OAuth callback accept failed: {error}"))?;

            let parsed = match read_callback_target(&mut stream).await {
                None => {
                    let _ = stream.shutdown().await;
                    continue;
                }
                Some(Err(())) => {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = stream.shutdown().await;
                    continue;
                }
                Some(Ok(url)) => url,
            };

            if parsed.path() != "/callback" {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                let _ = stream.shutdown().await;
                continue;
            }

            let mut code: Option<String> = None;
            let mut state: Option<String> = None;
            let mut oauth_error: Option<String> = None;
            let mut oauth_error_desc: Option<String> = None;
            for (key, value) in parsed.query_pairs() {
                match key.as_ref() {
                    "code" => code = Some(value.into_owned()),
                    "state" => state = Some(value.into_owned()),
                    "error" => oauth_error = Some(value.into_owned()),
                    "error_description" => oauth_error_desc = Some(value.into_owned()),
                    _ => {}
                }
            }

            let result = if let Some(err) = oauth_error {
                let detail = oauth_error_desc
                    .map(|desc| format!(": {desc}"))
                    .unwrap_or_default();
                Err(format!(
                    "OAuth provider refused authorization ({err}{detail})"
                ))
            } else if state.as_deref() != Some(expected_state) {
                Err("OAuth callback state mismatch".to_owned())
            } else if let Some(code) = code.filter(|c| !c.is_empty()) {
                Ok(code)
            } else {
                Err("OAuth callback did not include an authorization code".to_owned())
            };

            let (status, body) = match &result {
                Ok(_) => (
                    "200 OK",
                    "<!doctype html><html><body><p>Authentication complete. You may close this tab.</p></body></html>",
                ),
                Err(_) => (
                    "400 Bad Request",
                    "<!doctype html><html><body><p>Authentication failed. Return to your terminal for details.</p></body></html>",
                ),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
            return result;
        }
    })
    .await
    .map_err(|_| "timed out waiting for OAuth browser callback".to_owned())?
}

/// Exchanges the authorization `code` for tokens at `token_url` and returns
/// the serialized JSON payload wrapped in a [`SecretString`].
#[expect(
    clippy::disallowed_methods,
    reason = "CLI `auth <provider>` exchanges an OAuth code at the provider's token endpoint outside any engine Run (ADR 0026)"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "OAuth 2.0 PKCE token exchange takes the RFC 6749/7636 fields plus the injected Clock"
)]
async fn exchange_code(
    token_url: &Url,
    provider: &str,
    client_id: &str,
    client_secret: Option<&SecretString>,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
    clock: Clock,
) -> Result<SecretString, String> {
    use secrecy::ExposeSecret as _;

    let mut form = url::form_urlencoded::Serializer::new(String::new());
    form.append_pair("grant_type", "authorization_code")
        .append_pair("code", code)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("client_id", client_id)
        .append_pair("code_verifier", code_verifier);
    if let Some(secret) = client_secret {
        form.append_pair("client_secret", secret.expose_secret());
    }
    let body = form.finish();

    let tls = SharedTrust::new(Trust::default(), CertificateExceptions::default(), clock)
        .client_config(None);
    let client = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| format!("could not build HTTP client for token exchange: {error}"))?;

    let response = client
        .post(token_url.clone())
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .header(reqwest::header::ACCEPT, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|error| format!("OAuth token request failed: {error}"))?;

    let status = response.status();
    let payload: Value = response
        .json()
        .await
        .map_err(|error| format!("OAuth token response was not valid JSON: {error}"))?;

    if !status.is_success() {
        let code = payload
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("token_exchange_failed");
        return Err(format!(
            "OAuth token endpoint returned HTTP {} ({code})",
            status.as_u16()
        ));
    }

    let Some(access_token) = payload
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    else {
        return Err("OAuth token response did not contain a non-empty `access_token`".to_owned());
    };

    let stored = StoredOAuthToken {
        provider: provider.to_owned(),
        token_type: payload
            .get("token_type")
            .and_then(Value::as_str)
            .unwrap_or("Bearer")
            .to_owned(),
        access_token: access_token.to_owned(),
        refresh_token: payload
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::to_owned),
        expires_in: payload.get("expires_in").and_then(Value::as_u64),
        scope: payload
            .get("scope")
            .and_then(Value::as_str)
            .map(str::to_owned),
    };
    let serialized = serde_json::to_string(&stored)
        .map_err(|error| format!("could not encode OAuth token record: {error}"))?;
    Ok(SecretString::from(serialized))
}

/// Resolves an optional `--client-secret` Secret reference from `env:` or
/// `secretfile:`.
async fn resolve_client_secret(
    raw_ref: &str,
    dependencies: &Dependencies,
) -> Result<SecretString, String> {
    let reference = SecretReference::parse(raw_ref)
        .map_err(|error| format!("invalid `--client-secret` reference: {error}"))?;
    match reference.provider() {
        goodfetch_protocol::secret_reference::Provider::Environment => dependencies
            .environment
            .get(OsStr::new(reference.rest()))
            .and_then(|value| value.to_str())
            .map(|value| SecretString::from(value.to_owned()))
            .ok_or_else(|| format!("environment variable `{}` is not set", reference.rest())),
        goodfetch_protocol::secret_reference::Provider::SecretFile => {
            let folder = dependencies.home.secret_files();
            let name = reference.rest().to_owned();
            let owner = TaskOwner::root(dependencies.blocking);
            owner
                .blocking(move || goodfetch_engine::secrets::read_secret_file(&folder, &name))
                .await
                .map_err(|error| format!("could not read `{reference}`: {error:?}"))
        }
        other => Err(format!(
            "`--client-secret` supports `env:` and `secretfile:` references, got `{}`",
            other.as_str()
        )),
    }
}

/// Stores `token_payload` in the chosen writable Secret provider and returns
/// its canonical [`SecretReference`].
async fn store_secret(
    choice: SecretStoreChoice,
    secret_name: &str,
    token_payload: &SecretString,
    dependencies: &Dependencies,
) -> Result<SecretReference, String> {
    let use_keychain = match choice {
        SecretStoreChoice::Keychain => true,
        SecretStoreChoice::Secretfile => false,
        SecretStoreChoice::Auto => dependencies.keychain.available().await,
    };

    let owner = Arc::new(TaskOwner::root(dependencies.blocking));
    if use_keychain {
        store_in_keychain(&dependencies.keychain, secret_name, token_payload, &owner).await?;
        SecretReference::parse(&format!("keychain:goodfetch/{secret_name}"))
            .map_err(|error| format!("invalid keychain reference: {error}"))
    } else {
        let folder = dependencies.home.secret_files();
        let name = secret_name.to_owned();
        let payload = token_payload.clone();
        owner
            .blocking(move || write_secret_file(&folder, &name, &payload))
            .await
            .map_err(|error| {
                format!("could not store token in encrypted secret file: {error:?}")
            })?;
        SecretReference::parse(&format!("secretfile:{secret_name}"))
            .map_err(|error| format!("invalid secretfile reference: {error}"))
    }
}

async fn store_in_keychain(
    keychain: &Keychain,
    secret_name: &str,
    token_payload: &SecretString,
    owner: &TaskOwner,
) -> Result<(), String> {
    keychain
        .store("goodfetch", secret_name, token_payload, owner)
        .await
        .map_err(|error| format!("could not store token in OS keychain: {error:?}"))
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::{parse_http_url, receive_callback};

    #[test]
    fn parse_http_url_requires_https_except_for_loopback_hosts() {
        assert!(parse_http_url("https://accounts.example.com/auth", "--authorize-url").is_ok());
        assert!(parse_http_url("http://127.0.0.1:8080/auth", "--authorize-url").is_ok());
        assert!(parse_http_url("http://localhost:8080/auth", "--authorize-url").is_ok());
        assert!(parse_http_url("http://[::1]:8080/auth", "--authorize-url").is_ok());

        let remote_http = parse_http_url("http://accounts.example.com/auth", "--authorize-url");
        assert!(
            remote_http.is_err(),
            "remote cleartext http:// URL must be rejected"
        );
        assert!(parse_http_url("ftp://127.0.0.1/auth", "--authorize-url").is_err());
    }

    #[test]
    #[expect(
        clippy::disallowed_types,
        reason = "unit test exercises the loopback callback listener"
    )]
    fn receive_callback_ignores_favicon_and_empty_preconnect_before_callback() {
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let listener =
                tokio::net::TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();

            let client = async {
                // 1. Speculative empty preconnect that closes without sending bytes.
                let preconnect = tokio::net::TcpStream::connect(addr).await.unwrap();
                drop(preconnect);

                // 2. Unrelated `/favicon.ico` request must get 404 and keep listener open.
                let mut favicon = tokio::net::TcpStream::connect(addr).await.unwrap();
                favicon
                    .write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                    .await
                    .unwrap();
                let mut fav_resp = String::new();
                favicon.read_to_string(&mut fav_resp).await.unwrap();
                assert!(fav_resp.starts_with("HTTP/1.1 404"), "{fav_resp}");

                // 3. Real `/callback` request succeeds.
                let mut cb = tokio::net::TcpStream::connect(addr).await.unwrap();
                cb.write_all(
                    b"GET /callback?code=real-code&state=expected-state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                )
                .await
                .unwrap();
                let mut cb_resp = String::new();
                cb.read_to_string(&mut cb_resp).await.unwrap();
                assert!(cb_resp.starts_with("HTTP/1.1 200"), "{cb_resp}");
            };

            let (code, ()) = tokio::join!(receive_callback(&listener, "expected-state"), client);
            assert_eq!(code.unwrap(), "real-code");
        });
    }
}
