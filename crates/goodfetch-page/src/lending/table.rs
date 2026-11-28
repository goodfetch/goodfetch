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
                if let Some(named) = params.get("browserContextId").and_then(Value::as_str)
                    && named != browser_context_id
                {
                    return CommandDecision::Refuse("command names another browser context");
                }
                CommandDecision::RescopeContext
            }
            RuleClass::HandleTargets => {
                if method == "Target.createTarget"
                    && let Some(named) = params.get("browserContextId").and_then(Value::as_str)
                    && named != browser_context_id
                {
                    return CommandDecision::Refuse(
                        "Target.createTarget names another browser context",
                    );
                }
                CommandDecision::HandleTargets
            }
            RuleClass::PassBrowser => CommandDecision::Pass,
            RuleClass::SharedHostRestricted => {
                if shared_host {
                    if method == "DOM.setFileInputFiles" {
                        let has_files = params
                            .get("files")
                            .and_then(Value::as_array)
                            .is_none_or(|files| !files.is_empty());
                        if has_files {
                            return CommandDecision::Refuse(
                                "uploading files by engine path is refused under shared_host",
                            );
                        }
                    } else if method == "Page.navigate"
                        && params
                            .get("url")
                            .and_then(Value::as_str)
                            .is_some_and(|url| {
                                url.trim_start().to_ascii_lowercase().starts_with("file:")
                            })
                    {
                        return CommandDecision::Refuse(
                            "file: navigation is refused under shared_host",
                        );
                    }
                }
                if session_id.is_none() {
                    CommandDecision::Refuse(
                        "browser-level command is not allowed on a Lent page endpoint",
                    )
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
        "Browser.crash" | "Browser.crashGpuProcess" => {
            "crashing the browser is refused on a Lent page"
        }
        "Security.setIgnoreCertificateErrors"
        | "Security.handleCertificateError"
        | "Security.setOverrideCertificateErrors" => {
            "ignoring certificate errors is refused on a Lent page"
        }
        _ => "CDP command is refused on a Lent page endpoint",
    }
}
