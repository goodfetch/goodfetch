//! Shared stdio MCP `browser`-profile session driver for integration tests
//! (`protocol_counts`, `no_telemetry`).
#![expect(
    clippy::disallowed_methods,
    reason = "integration test helper spawns the Collie MCP server over stdio"
)]

use std::io::Write as _;
use std::process::Stdio;
use std::time::Duration;

use goodfetch_test_support::{Process, StrictStdout, TestEnv};
use serde_json::{Value, json};

use crate::COLLIE;

/// Optional wire-line observer invoked with `("sent" | "received", json_line)`.
pub(crate) type FrameObserver<'a> = &'a mut dyn FnMut(&'static str, &str);

/// A running `goodfetch-collie mcp --profile browser --attached` stdio session.
pub(crate) struct McpStdioSession<'a> {
    process: Process,
    stdin: Option<std::process::ChildStdin>,
    stdout: StrictStdout,
    observer: Option<FrameObserver<'a>>,
}

impl<'a> McpStdioSession<'a> {
    /// Spawns the Collie MCP server over stdio and completes `initialize` +
    /// `notifications/initialized`.
    pub(crate) fn start(
        env: &TestEnv,
        client_name: &str,
        observer: Option<FrameObserver<'a>>,
    ) -> Self {
        let mut command = std::process::Command::new(COLLIE);
        command
            .env_clear()
            .envs(env.env_os())
            .args(["mcp", "--profile", "browser", "--attached"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let process = env.spawn(&mut command).unwrap();
        let stdout = StrictStdout::of(&process)
            .unwrap()
            .within(Duration::from_secs(30));
        let stdin = process.child().stdin.take().unwrap();
        let mut session = Self {
            process,
            stdin: Some(stdin),
            stdout,
            observer,
        };
        session.send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": client_name, "version": "1.0.0" }
            }
        }));
        assert_eq!(session.recv()["id"], 1);
        session.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        session
    }

    pub(crate) fn send(&mut self, value: &Value) {
        let line = serde_json::to_string(value).unwrap();
        if let Some(observer) = self.observer.as_deref_mut() {
            observer("sent", &line);
        }
        let stdin = self.stdin.as_mut().expect("MCP stdin open");
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    pub(crate) fn recv(&mut self) -> Value {
        let reply = self
            .stdout
            .try_next()
            .expect("strict JSON-RPC line on stdout")
            .expect("MCP reply");
        if let Some(observer) = self.observer.as_deref_mut() {
            let line = serde_json::to_string(&reply).unwrap();
            observer("received", &line);
        }
        reply
    }

    pub(crate) fn call_tool(&mut self, id: i64, name: &str, arguments: &Value) -> Value {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }));
        let reply = self.recv();
        assert_eq!(reply["id"], id, "{name}: {reply}");
        assert_ne!(reply["result"]["isError"], json!(true), "{name}: {reply}");
        reply["result"]["structuredContent"].clone()
    }

    /// Drives the standard page lifecycle (`run_start`, `run_new_session`,
    /// `session_new_page`, `page_goto`, `page_formats` text, `run_finish`).
    pub(crate) fn drive_browser_page(&mut self, url: &str) {
        let run = self.call_tool(2, "run_start", &json!({}));
        let run_id = run["run_id"].as_str().unwrap().to_owned();
        let opened = self.call_tool(3, "run_new_session", &json!({ "run_id": run_id }));
        let session_id = opened["session_id"].as_str().unwrap().to_owned();
        let page = self.call_tool(4, "session_new_page", &json!({ "session_id": session_id }));
        let page_id = page["page_id"].as_str().unwrap().to_owned();
        let _goto = self.call_tool(5, "page_goto", &json!({ "page_id": page_id, "url": url }));
        let formats = self.call_tool(
            6,
            "page_formats",
            &json!({ "page_id": page_id, "formats": { "text": true } }),
        );
        assert!(
            formats["text"].as_str().is_some_and(|t| !t.is_empty()),
            "expected page text: {formats}"
        );
        let finished = self.call_tool(7, "run_finish", &json!({ "run_id": run_id }));
        assert_eq!(finished["lifecycle"], "finished");
    }

    /// Closes stdin and waits for the MCP server to exit cleanly.
    pub(crate) fn finish(mut self) {
        drop(self.stdin.take());
        drop(self.stdout);
        let status = self.process.child().wait().unwrap();
        assert!(status.success(), "mcp exited with {status:?}");
    }
}
