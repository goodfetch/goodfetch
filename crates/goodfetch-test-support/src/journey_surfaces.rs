//! Surface helpers for Rust Journey variants (`mcp-stdio`, `mcp-http`,
//! `skills`, ADRs 0063, 0069 and 0070; ticket #1549).
//!
//! `xtask journeys select` routes `mcp-stdio`, `mcp-http`, and `skills` to
//! `Runner::Nextest` (ADR 0070). These helpers start the Journey's Product
//! executable in its isolated home (`run.env()`), enforce [`StrictStdout`] on
//! stdio, and drive JSON-RPC over stdio or Streamable HTTP without depending
//! on any Goodfetch crate outside `goodfetch-runtime` (ADR 0062).

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::journey_run::JourneyRun;
use crate::process::Process;
use crate::strict_stdout::StrictStdout;

/// One MCP tool descriptor returned by `tools/list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpJourneyTool {
    /// Tool name.
    pub name: String,
    /// Optional human-readable description.
    pub description: Option<String>,
}

/// One MCP skill discovered and read via `skills/list`, `skills/get`, and `resources/read`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpJourneySkill {
    /// Skill manifest URI.
    pub uri: String,
    /// Frontmatter `name`.
    pub name: String,
    /// Frontmatter `description`.
    pub description: String,
    /// Rendered `SKILL.md` contents.
    pub contents: String,
}

/// Options for starting an MCP Journey client on a [`JourneyRun`].
#[derive(Clone, Debug)]
pub struct McpJourneyOptions {
    /// Optional MCP profile (`--profile <name>`).
    pub profile: Option<String>,
    /// MCP protocol version proposed in `initialize` (default: `"2025-11-25"`).
    pub protocol_version: String,
    /// Optional override executable (e.g. a conformance fixture server).
    pub executable: Option<PathBuf>,
    /// Explicit arguments overriding the default `mcp --attached ...` flags.
    pub args: Option<Vec<String>>,
}

impl Default for McpJourneyOptions {
    fn default() -> Self {
        Self {
            profile: None,
            protocol_version: "2025-11-25".to_owned(),
            executable: None,
            args: None,
        }
    }
}

/// Failure starting or driving a Rust Journey surface helper.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum JourneySurfaceError {
    /// Writing configuration or spawning the child process failed.
    #[error("Journey surface setup failed: {0}")]
    Setup(String),
    /// Stdout carried a non-JSON-RPC line or timed out (`StrictStdout`).
    #[error("MCP strict stdout violation: {0}")]
    StrictStdout(String),
    /// A JSON-RPC or HTTP exchange returned an error or unexpected payload.
    #[error("MCP protocol error: {0}")]
    Protocol(String),
}

/// Writes `0.0/configuration.toml` inside `run.env().home()` so an MCP server
/// can reach the Journey's Proving ground (`egress.private_ranges` and
/// `network.resolve`) without loosening model-level tool settings (ADR 0014).
///
/// # Errors
///
/// Returns [`JourneySurfaceError::Setup`] if creating or writing the config file fails.
pub fn configure_journey_proving_ground_access<C>(
    run: &JourneyRun<C>,
) -> Result<(), JourneySurfaceError> {
    run.write_proving_ground_configuration();
    Ok(())
}

/// Lightweight stdio MCP client for `mcp-stdio` and `skills` Journey variants,
/// enforcing [`StrictStdout`] on every line written by the child process.
pub struct McpStdioJourneyClient {
    process: Process,
    stdout: StrictStdout,
    protocol_version: String,
    server_name: String,
    next_id: u64,
}

impl McpStdioJourneyClient {
    /// Starts the Journey's Product MCP server over stdio, completes
    /// `initialize` + `notifications/initialized`, and enforces [`StrictStdout`].
    ///
    /// # Errors
    ///
    /// Returns [`JourneySurfaceError`] if spawning, framing, or `initialize` fails.
    pub fn start<C>(
        run: &JourneyRun<C>,
        options: &McpJourneyOptions,
    ) -> Result<Self, JourneySurfaceError> {
        configure_journey_proving_ground_access(run)?;
        let args: Vec<String> = if let Some(custom) = &options.args {
            custom.clone()
        } else if options.executable.is_some() {
            Vec::new()
        } else {
            let mut out = vec!["mcp".to_owned(), "--attached".to_owned()];
            if let Some(profile) = &options.profile {
                out.push("--profile".to_owned());
                out.push(profile.clone());
            }
            out
        };

        let process = run
            .spawn_clean(
                options.executable.as_deref(),
                &args,
                Stdio::piped(),
                Stdio::piped(),
                Stdio::piped(),
            )
            .map_err(|err| JourneySurfaceError::Setup(format!("spawn MCP stdio: {err}")))?;
        let stdout = match StrictStdout::of(&process) {
            Ok(stdout) => stdout.within(Duration::from_secs(30)),
            Err(err) => {
                stop_and_reap(&process);
                return Err(JourneySurfaceError::StrictStdout(err.to_string()));
            }
        };

        let mut client = Self {
            process,
            stdout,
            protocol_version: options.protocol_version.clone(),
            server_name: String::new(),
            next_id: 1,
        };
        let init = client.request(
            "initialize",
            &json!({
                "protocolVersion": options.protocol_version,
                "capabilities": { "extensions": { "io.modelcontextprotocol/skills": {} } },
                "clientInfo": { "name": "goodfetch-journey-mcp-stdio-rust", "version": "1.0.0" }
            }),
        )?;
        client.notify("notifications/initialized", None)?;
        if let Some(ver) = init.get("protocolVersion").and_then(Value::as_str) {
            ver.clone_into(&mut client.protocol_version);
        }
        if let Some(name) = init
            .get("serverInfo")
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str)
        {
            name.clone_into(&mut client.server_name);
        }
        Ok(client)
    }

    /// Negotiated MCP protocol version.
    #[must_use]
    pub fn protocol_version(&self) -> &str {
        &self.protocol_version
    }

    /// Server's `serverInfo.name` from `initialize`.
    #[must_use]
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Lists tools exposed by `tools/list`.
    ///
    /// # Errors
    ///
    /// Returns [`JourneySurfaceError`] on transport or protocol failure.
    pub fn list_tools(&mut self) -> Result<Vec<McpJourneyTool>, JourneySurfaceError> {
        let result = self.request("tools/list", &json!({}))?;
        Ok(parse_tools(&result))
    }

    /// Invokes a tool via `tools/call`.
    ///
    /// # Errors
    ///
    /// Returns [`JourneySurfaceError`] on transport or protocol failure.
    pub fn call_tool(
        &mut self,
        name: &str,
        arguments: &Value,
    ) -> Result<Map<String, Value>, JourneySurfaceError> {
        self.request(
            "tools/call",
            &json!({ "name": name, "arguments": arguments }),
        )
    }

    /// Lists resource URIs exposed by `resources/list`.
    ///
    /// # Errors
    ///
    /// Returns [`JourneySurfaceError`] on transport or protocol failure.
    pub fn list_resources(&mut self) -> Result<Vec<String>, JourneySurfaceError> {
        let result = self.request("resources/list", &json!({}))?;
        Ok(parse_resource_uris(&result))
    }

    /// Reads one text resource by URI via `resources/read`.
    ///
    /// # Errors
    ///
    /// Returns [`JourneySurfaceError`] on transport, protocol, or missing-text failure.
    pub fn read_resource(&mut self, uri: &str) -> Result<String, JourneySurfaceError> {
        let result = self.request("resources/read", &json!({ "uri": uri }))?;
        extract_resource_text(&result, uri)
    }

    /// Lists skills advertised by `skills/list`.
    ///
    /// # Errors
    ///
    /// Returns [`JourneySurfaceError`] on transport or protocol failure.
    pub fn list_skills(&mut self) -> Result<Vec<(String, String, String)>, JourneySurfaceError> {
        let result = self.request("skills/list", &json!({}))?;
        Ok(parse_skills(&result))
    }

    /// Fetches one skill descriptor via `skills/get`.
    ///
    /// # Errors
    ///
    /// Returns [`JourneySurfaceError`] on transport or protocol failure.
    pub fn get_skill(&mut self, uri: &str) -> Result<Map<String, Value>, JourneySurfaceError> {
        self.request("skills/get", &json!({ "uri": uri }))
    }

    /// Closes stdin, drains remaining stdout through [`StrictStdout`], and waits
    /// for the child to exit cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`JourneySurfaceError::StrictStdout`] if any trailing non-JSON-RPC
    /// bytes were emitted during shutdown.
    pub fn close(mut self) -> Result<(), JourneySurfaceError> {
        let _ = self.process.child().stdin.take();
        while self
            .stdout
            .try_next()
            .map_err(|err| JourneySurfaceError::StrictStdout(err.to_string()))?
            .is_some()
        {}
        let _ = self.process.close_stdin_and_wait();
        Ok(())
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "a test helper's wall-clock limit on draining a child's stdout, outside any async worker (ADR 0062)"
    )]
    fn write_line(&mut self, payload: &Value) -> Result<(), JourneySurfaceError> {
        let mut line = serde_json::to_string(payload)
            .map_err(|err| JourneySurfaceError::Protocol(format!("serialize JSON-RPC: {err}")))?;
        line.push('\n');
        let write_result = {
            let mut child = self.process.child();
            let stdin = child.stdin.as_mut().ok_or_else(|| {
                JourneySurfaceError::Protocol("MCP stdio stdin closed".to_owned())
            })?;
            stdin
                .write_all(line.as_bytes())
                .and_then(|()| stdin.flush())
        };
        if let Err(err) = write_result {
            // If the child wrote stray stdout and exited before reading stdin,
            // drain stdout first so the StrictStdout violation surfaces instead
            // of a racing EPIPE write error, bounded so a chatty child that
            // closes stdin without exiting cannot hang forever.
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero()
                    || self
                        .stdout
                        .is_quiet_for(remaining.min(Duration::from_secs(1)))
                {
                    break;
                }
                if self
                    .stdout
                    .try_next()
                    .map_err(|strict| JourneySurfaceError::StrictStdout(strict.to_string()))?
                    .is_none()
                {
                    break;
                }
            }
            return Err(JourneySurfaceError::Protocol(format!(
                "write MCP stdio: {err}"
            )));
        }
        Ok(())
    }

    fn notify(&mut self, method: &str, params: Option<Value>) -> Result<(), JourneySurfaceError> {
        let payload = match params {
            Some(p) => json!({ "jsonrpc": "2.0", "method": method, "params": p }),
            None => json!({ "jsonrpc": "2.0", "method": method }),
        };
        self.write_line(&payload)
    }

    fn request(
        &mut self,
        method: &str,
        params: &Value,
    ) -> Result<Map<String, Value>, JourneySurfaceError> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_line(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        loop {
            let msg = self
                .stdout
                .try_next()
                .map_err(|err| JourneySurfaceError::StrictStdout(err.to_string()))?
                .ok_or_else(|| {
                    JourneySurfaceError::Protocol(format!(
                        "MCP stdio closed before reply to `{method}`"
                    ))
                })?;
            if msg.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = msg.get("error") {
                return Err(JourneySurfaceError::Protocol(format!(
                    "MCP JSON-RPC error for `{method}`: {error}"
                )));
            }
            return msg
                .get("result")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| {
                    JourneySurfaceError::Protocol(format!(
                        "MCP reply to `{method}` missing result object: {msg}"
                    ))
                });
        }
    }
}

impl Drop for McpStdioJourneyClient {
    fn drop(&mut self) {
        stop_and_reap(&self.process);
    }
}

/// Ensures a spawned MCP stdio child process has exited and been reaped before
/// `TestEnv::drop` inspects live processes (ADR 0069).
fn stop_and_reap(process: &Process) {
    let _ = process.child().stdin.take();
    if matches!(process.wait_within(Duration::from_secs(2)), Ok(Some(_))) {
        return;
    }
    let mut child = process.child();
    let _ = child.kill();
    let _ = child.wait();
}

/// Lightweight Streamable HTTP MCP client for `mcp-http` Journey variants.
pub struct McpHttpJourneyClient {
    process: Process,
    agent: ureq::Agent,
    address: String,
    token: String,
    session_id: Option<String>,
    protocol_version: String,
    server_name: String,
    next_id: u64,
}

impl McpHttpJourneyClient {
    /// Starts the Journey's Product MCP server over Streamable HTTP, reads its
    /// `{ address, token }` startup line, and completes `initialize`.
    ///
    /// # Errors
    ///
    /// Returns [`JourneySurfaceError`] if spawning, startup JSON, or `initialize` fails.
    pub fn start<C>(
        run: &JourneyRun<C>,
        options: &McpJourneyOptions,
    ) -> Result<Self, JourneySurfaceError> {
        configure_journey_proving_ground_access(run)?;
        let args: Vec<String> = if let Some(custom) = &options.args {
            custom.clone()
        } else if options.executable.is_some() {
            vec!["--http".to_owned(), "127.0.0.1:0".to_owned()]
        } else {
            let mut out = vec![
                "mcp".to_owned(),
                "--attached".to_owned(),
                "--http".to_owned(),
                "127.0.0.1:0".to_owned(),
            ];
            if let Some(profile) = &options.profile {
                out.push("--profile".to_owned());
                out.push(profile.clone());
            }
            out
        };

        let process = run
            .spawn_clean(
                options.executable.as_deref(),
                &args,
                Stdio::null(),
                Stdio::piped(),
                Stdio::null(),
            )
            .map_err(|err| JourneySurfaceError::Setup(format!("spawn MCP HTTP: {err}")))?;
        let (address, token) = match read_http_startup_record(&process) {
            Ok(record) => record,
            Err(err) => {
                let _ = process.interrupt_and_wait(Duration::from_secs(2));
                return Err(err);
            }
        };

        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .into();
        let mut client = Self {
            process,
            agent,
            address,
            token,
            session_id: None,
            protocol_version: options.protocol_version.clone(),
            server_name: String::new(),
            next_id: 1,
        };
        let init = client.request(
            "initialize",
            &json!({
                "protocolVersion": options.protocol_version,
                "capabilities": { "extensions": { "io.modelcontextprotocol/skills": {} } },
                "clientInfo": { "name": "goodfetch-journey-mcp-http-rust", "version": "1.0.0" }
            }),
        )?;
        let _ = client.post(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))?;
        if let Some(ver) = init.get("protocolVersion").and_then(Value::as_str) {
            ver.clone_into(&mut client.protocol_version);
        }
        if let Some(name) = init
            .get("serverInfo")
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str)
        {
            name.clone_into(&mut client.server_name);
        }
        Ok(client)
    }

    /// Negotiated MCP protocol version.
    #[must_use]
    pub fn protocol_version(&self) -> &str {
        &self.protocol_version
    }

    /// Server's `serverInfo.name` from `initialize`.
    #[must_use]
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Lists tools exposed by `tools/list`.
    ///
    /// # Errors
    ///
    /// Returns [`JourneySurfaceError`] on transport or protocol failure.
    pub fn list_tools(&mut self) -> Result<Vec<McpJourneyTool>, JourneySurfaceError> {
        let result = self.request("tools/list", &json!({}))?;
        Ok(parse_tools(&result))
    }

    /// Invokes a tool via `tools/call`.
    ///
    /// # Errors
    ///
    /// Returns [`JourneySurfaceError`] on transport or protocol failure.
    pub fn call_tool(
        &mut self,
        name: &str,
        arguments: &Value,
    ) -> Result<Map<String, Value>, JourneySurfaceError> {
        self.request(
            "tools/call",
            &json!({ "name": name, "arguments": arguments }),
        )
    }

    /// Lists resource URIs exposed by `resources/list`.
    ///
    /// # Errors
    ///
    /// Returns [`JourneySurfaceError`] on transport or protocol failure.
    pub fn list_resources(&mut self) -> Result<Vec<String>, JourneySurfaceError> {
        let result = self.request("resources/list", &json!({}))?;
        Ok(parse_resource_uris(&result))
    }

    /// Reads one text resource by URI via `resources/read`.
    ///
    /// # Errors
    ///
    /// Returns [`JourneySurfaceError`] on transport, protocol, or missing-text failure.
    pub fn read_resource(&mut self, uri: &str) -> Result<String, JourneySurfaceError> {
        let result = self.request("resources/read", &json!({ "uri": uri }))?;
        extract_resource_text(&result, uri)
    }

    /// Stops and reaps the HTTP MCP child process.
    pub fn close(self) {
        let _ = self.process.interrupt_and_wait(Duration::from_secs(3));
    }

    fn post(&mut self, payload: &Value) -> Result<Option<Value>, JourneySurfaceError> {
        let mut req = self
            .agent
            .post(&self.address)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("authorization", &format!("Bearer {}", self.token));
        if let Some(session_id) = &self.session_id {
            req = req.header("mcp-session-id", session_id);
        }
        let mut response = req
            .send_json(payload)
            .map_err(|err| JourneySurfaceError::Protocol(format!("MCP HTTP POST failed: {err}")))?;
        if let Some(sid) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            self.session_id = Some(sid.to_owned());
        }
        let status = response.status().as_u16();
        let text = response
            .body_mut()
            .read_to_string()
            .map_err(|err| JourneySurfaceError::Protocol(format!("read MCP HTTP body: {err}")))?;
        if status >= 400 {
            return Err(JourneySurfaceError::Protocol(format!(
                "MCP HTTP POST failed ({status}): {text}"
            )));
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        if trimmed.starts_with('{') {
            return serde_json::from_str(trimmed).map(Some).map_err(|err| {
                JourneySurfaceError::Protocol(format!("invalid JSON reply: {err}"))
            });
        }
        let data = trimmed
            .lines()
            .map(str::trim)
            .filter_map(|line| line.strip_prefix("data:").map(str::trim))
            .find(|payload| payload.starts_with('{'));
        match data {
            Some(raw) => serde_json::from_str(raw)
                .map(Some)
                .map_err(|err| JourneySurfaceError::Protocol(format!("invalid SSE JSON: {err}"))),
            None => Ok(None),
        }
    }

    fn request(
        &mut self,
        method: &str,
        params: &Value,
    ) -> Result<Map<String, Value>, JourneySurfaceError> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = self
            .post(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            }))?
            .ok_or_else(|| {
                JourneySurfaceError::Protocol(format!("MCP HTTP reply to `{method}` was empty"))
            })?;
        if let Some(error) = msg.get("error") {
            return Err(JourneySurfaceError::Protocol(format!(
                "MCP HTTP error for `{method}`: {error}"
            )));
        }
        msg.get("result")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| {
                JourneySurfaceError::Protocol(format!(
                    "MCP HTTP reply to `{method}` missing result object: {msg}"
                ))
            })
    }
}

impl Drop for McpHttpJourneyClient {
    fn drop(&mut self) {
        let _ = self.process.interrupt_and_wait(Duration::from_secs(2));
    }
}

fn read_http_startup_record(process: &Process) -> Result<(String, String), JourneySurfaceError> {
    let stdout = process
        .child()
        .stdout
        .take()
        .ok_or_else(|| JourneySurfaceError::Setup("MCP HTTP stdout not piped".to_owned()))?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|err| JourneySurfaceError::Setup(format!("read MCP HTTP startup JSON: {err}")))?;
    let record: Value = serde_json::from_str(line.trim()).map_err(|err| {
        JourneySurfaceError::Setup(format!("invalid MCP HTTP startup JSON {line:?}: {err}"))
    })?;
    let address = record["address"]
        .as_str()
        .ok_or_else(|| JourneySurfaceError::Setup("startup JSON missing address".to_owned()))?
        .to_owned();
    let token = record["token"]
        .as_str()
        .ok_or_else(|| JourneySurfaceError::Setup("startup JSON missing token".to_owned()))?
        .to_owned();
    Ok((address, token))
}

/// Discovers and reads all skills a host would install from the Journey's
/// Product executable over MCP (`skills` surface, ADR 0070, #1549).
///
/// # Errors
///
/// Returns [`JourneySurfaceError`] if MCP startup, `skills/list`, `skills/get`,
/// or `resources/read` fails.
pub fn read_installed_skills_over_mcp<C>(
    run: &JourneyRun<C>,
) -> Result<Vec<McpJourneySkill>, JourneySurfaceError> {
    let mut client = McpStdioJourneyClient::start(run, &McpJourneyOptions::default())?;
    let listed = client.list_skills()?;
    let mut skills = Vec::with_capacity(listed.len());
    for (uri, name, description) in listed {
        let _ = client.get_skill(&uri)?;
        let contents = client.read_resource(&uri)?;
        skills.push(McpJourneySkill {
            uri,
            name,
            description,
            contents,
        });
    }
    client.close()?;
    Ok(skills)
}

fn parse_skills(result: &Map<String, Value>) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    if let Some(items) = result.get("skills").and_then(Value::as_array) {
        for item in items {
            let Some(uri) = item.get("uri").and_then(Value::as_str) else {
                continue;
            };
            let fm = item.get("frontmatter");
            let name = fm
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let desc = fm
                .and_then(|f| f.get("description"))
                .and_then(Value::as_str)
                .unwrap_or("");
            out.push((uri.to_owned(), name.to_owned(), desc.to_owned()));
        }
    }
    out
}

fn parse_tools(result: &Map<String, Value>) -> Vec<McpJourneyTool> {
    let mut out = Vec::new();
    if let Some(items) = result.get("tools").and_then(Value::as_array) {
        for item in items {
            if let Some(name) = item.get("name").and_then(Value::as_str) {
                out.push(McpJourneyTool {
                    name: name.to_owned(),
                    description: item
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                });
            }
        }
    }
    out
}

fn parse_resource_uris(result: &Map<String, Value>) -> Vec<String> {
    result
        .get("resources")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("uri").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

fn extract_resource_text(
    result: &Map<String, Value>,
    uri: &str,
) -> Result<String, JourneySurfaceError> {
    if let Some(items) = result.get("contents").and_then(Value::as_array) {
        for item in items {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                return Ok(text.to_owned());
            }
        }
    }
    Err(JourneySurfaceError::Protocol(format!(
        "resource `{uri}` returned no text content"
    )))
}
