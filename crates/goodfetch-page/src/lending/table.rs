//! Data-driven ADR 0089 CDP command classification table, loaded once from
//! `command_table.json` (shared paths C1/E5: zero file opens, zero per-command
//! allocations).

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::Value;

use super::CommandDecision;

const TABLE_JSON: &str = include_str!("command_table.json");

static TABLE: LazyLock<CommandTable> = LazyLock::new(|| {
    serde_json::from_str(TABLE_JSON)
        .expect("invariant: embedded lending/command_table.json is valid JSON")
});

/// One command's static class in `command_table.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RuleClass {
    PassTarget,
    PassBrowser,
    RescopeContext,
    EndAttach,
    NoOp,
    HandleTargets,
    Refuse,
    SharedHostRestricted,
}

#[derive(Debug, Deserialize)]
struct RuleEntry {
    class: RuleClass,
    #[serde(default)]
    note: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct CommandTable {
    domains: BTreeMap<String, RuleEntry>,
    methods: BTreeMap<String, RuleEntry>,
}

impl CommandTable {
    /// Returns the process-wide parsed command table (parsed once).
    pub(super) fn global() -> &'static Self {
        &TABLE
    }

    /// Classifies `method` according to the ADR 0089 command table.
    pub(super) fn classify(
        &self,
        method: &str,
        session_id: Option<&str>,
        params: &Value,
        browser_context_id: &str,
        shared_host: bool,
    ) -> CommandDecision {
        let rule = self.methods.get(method).or_else(|| {
            method
                .split_once('.')
                .and_then(|(domain, _)| self.domains.get(domain))
        });

        let Some(entry) = rule else {
            return if session_id.is_none() {
                CommandDecision::Refuse(
                    "browser-level command is not allowed on a Lent page endpoint",
                )
            } else {
                CommandDecision::Refuse("unclassed CDP command is refused on a Lent page endpoint")
            };
        };

        match entry.class {
            RuleClass::EndAttach => CommandDecision::EndAttach,
            RuleClass::NoOp => CommandDecision::NoOp,
            RuleClass::Refuse => CommandDecision::Refuse(refusal_reason(method, &entry.note)),
            RuleClass::RescopeContext => {
                if let Some(raw) = params.get("browserContextId")
                    && raw.as_str() != Some(browser_context_id)
                {
                    return CommandDecision::Refuse("command names another browser context");
                }
                CommandDecision::RescopeContext
            }
            RuleClass::HandleTargets => {
                if method == "Target.createTarget" {
                    if let Some(raw) = params.get("browserContextId")
                        && raw.as_str() != Some(browser_context_id)
                    {
                        return CommandDecision::Refuse(
                            "Target.createTarget names another browser context",
                        );
                    }
                    if shared_host
                        && let Some(raw_url) = params.get("url")
                        && !raw_url
                            .as_str()
                            .is_some_and(|url| url.is_empty() || shared_host_url_allowed(url))
                    {
                        return CommandDecision::Refuse(
                            "non-HTTP navigation is refused under shared_host",
                        );
                    }
                }
                CommandDecision::HandleTargets
            }
            RuleClass::PassBrowser => CommandDecision::Pass,
            RuleClass::SharedHostRestricted => {
                if shared_host && let Some(reason) = shared_host_refusal(method, params) {
                    return CommandDecision::Refuse(reason);
                }
                if session_id.is_none() {
                    CommandDecision::Refuse(
                        "browser-level command is not allowed on a Lent page endpoint",
                    )
                } else if shared_host
                    && matches!(method, "Page.reload" | "Page.navigateToHistoryEntry")
                {
                    CommandDecision::CheckHistory
                } else {
                    CommandDecision::Pass
                }
            }
            RuleClass::PassTarget => {
                if session_id.is_none() {
                    CommandDecision::Refuse(
                        "browser-level command is not allowed on a Lent page endpoint",
                    )
                } else {
                    CommandDecision::Pass
                }
            }
        }
    }
}

/// Whether `url` is an allowed navigation/resource scheme under `shared_host`
/// (HTTP, HTTPS, `about:blank`, or `javascript:`, judged by the canonical
/// WHATWG parser in [`goodfetch_engine::egress::navigation`]).
pub(crate) fn shared_host_url_allowed(url: &str) -> bool {
    goodfetch_engine::egress::navigation(
        url,
        goodfetch_engine::egress::Navigator {
            accounts: true,
            ..Default::default()
        },
    )
    .is_ok()
}

fn shared_host_refusal(method: &str, params: &Value) -> Option<&'static str> {
    match method {
        "DOM.setFileInputFiles" => {
            let has_files = params
                .get("files")
                .and_then(Value::as_array)
                .is_none_or(|files| !files.is_empty());
            has_files.then_some("uploading files by engine path is refused under shared_host")
        }
        "DOM.getFileInfo" => Some("reading local file metadata is refused under shared_host"),
        "PWA.launchFilesInApp" => Some("launching local files is refused under shared_host"),
        "Page.navigate" => {
            let allowed = params
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(shared_host_url_allowed);
            (!allowed).then_some("non-HTTP navigation is refused under shared_host")
        }
        "Fetch.continueRequest" => match params.get("url") {
            None => None,
            Some(raw_url) if raw_url.as_str().is_some_and(shared_host_url_allowed) => None,
            Some(_) => Some("continuing a request to a non-HTTP URL is refused under shared_host"),
        },
        "Network.loadNetworkResource" => {
            let allowed = params
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(shared_host_url_allowed);
            (!allowed).then_some("loading a non-HTTP network resource is refused under shared_host")
        }
        _ => None,
    }
}

fn refusal_reason(method: &str, _note: &str) -> &'static str {
    if method.starts_with("Extensions.") {
        return "the Extensions domain is refused on a Lent page";
    }
    match method {
        "Target.createBrowserContext" | "Target.disposeBrowserContext" => {
            "creating or disposing a browser context is refused on a Lent page"
        }
        "Target.attachToBrowserTarget" => {
            "attaching to the browser target is refused on a Lent page"
        }
        "Target.exposeDevToolsProtocol" => {
            "Target.exposeDevToolsProtocol is refused on a Lent page"
        }
        "Target.sendMessageToTarget" => {
            "Target.sendMessageToTarget is refused on a Lent page; use flattened sessions"
        }
        "Browser.crash" | "Browser.crashGpuProcess" => {
            "crashing the browser is refused on a Lent page"
        }
        "Browser.setDockTile" => "changing the browser dock tile is refused on a Lent page",
        "Network.clearBrowserCache" | "Network.clearBrowserCookies" | "Network.getAllCookies" => {
            "browser-wide Network cache/cookie commands are refused on a Lent page"
        }
        "Security.setIgnoreCertificateErrors"
        | "Security.handleCertificateError"
        | "Security.setOverrideCertificateErrors" => {
            "ignoring certificate errors is refused on a Lent page"
        }
        _ => "CDP command is refused on a Lent page endpoint",
    }
}
