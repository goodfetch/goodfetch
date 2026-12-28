//! The prompts of the engine's and Collie's kinds of "Needs you" items, and
//! what an item of any kind offers: the answers its `actions` let a person
//! give here, and what they can do about it elsewhere.

use goodfetch_engine::needs_you::consent;
use goodfetch_protocol::catalog::{Operation, Product, Reach};
use goodfetch_protocol::checkpoint::RUN_RESUME;
use goodfetch_protocol::entries::operations_of;
use goodfetch_protocol::needs_you::{
    CHANGED_CERTIFICATE, CONSENT_WALL, LIMIT_REACHED, NEEDS_YOU_ALLOW_CONSENT_DOMAIN,
    NEEDS_YOU_DENY_WALL_DOMAIN, NEEDS_YOU_DISMISS, NEEDS_YOU_REMOVE_REFETCH_DOMAIN,
    NeedsYouAllowConsentDomainParams, NeedsYouDenyWallDomainParams, NeedsYouDismissParams,
    NeedsYouItem, NeedsYouRemoveRefetchDomainParams, RUN_STOPPED_BY_LIMIT, RUN_STOPPED_BY_STORAGE,
    STORAGE_LEVEL, WALL_REFETCH_STOPPED,
};
use goodfetch_protocol::page::pause::{
    HUMAN_PAUSE_ANSWER, HUMAN_PAUSE_KIND, HumanPauseAnswerChoice, HumanPauseAnswerParams,
};
use goodfetch_protocol::run::ReachedLimit;
use goodfetch_protocol::tls::{CERTS_ACCEPT, CERTS_FORGET, CertsAcceptParams, CertsForgetParams};
use goodfetch_protocol::usage::{USAGE_RAISE, UsageRaiseParams};
use serde_json::json;

use super::super::catalog_commands::command_words;
use super::super::{certs, usage};
use super::{Confirmation, ItemAnswer, ItemPrompt};

/// The shared "Raise the Limit" answer for both a Run stopped by a Limit and a
/// scope-level Limit reached at 100 % in the Usage ledger (ADR 0041).
const RAISE_LIMIT: &[ItemAnswer] = &[ItemAnswer {
    label: "Raise the Limit",
    operation: &USAGE_RAISE,
    applies: |_| true,
    input: |item| {
        Some(match limit(item) {
            Ok((params, _)) => {
                let unit = params
                    .currency
                    .as_ref()
                    .map(|currency| format!(", in millionths of {currency}"))
                    .unwrap_or_default();
                format!(
                    "The {} allows {}. Its new amount{unit}:",
                    usage::limit(&params),
                    usage::amount(params.amount, params.currency.as_deref())
                )
            }
            Err(_) => "Its new amount:".to_owned(),
        })
    },
    confirmation: raise,
}];

/// The prompts of the engine's and Collie's kinds.
const COLLIES: &[ItemPrompt] = &[
    ItemPrompt {
        kind: STORAGE_LEVEL,
        answers: &[],
        outside: |item| Some(format!("free space on {}", folder(item))),
    },
    ItemPrompt {
        kind: RUN_STOPPED_BY_STORAGE,
        answers: &[],
        outside: |item| {
            Some(format!(
                "free space on {}, then start the Run again with its Run ID",
                folder(item)
            ))
        },
    },
    ItemPrompt {
        kind: RUN_STOPPED_BY_LIMIT,
        answers: RAISE_LIMIT,
        outside: |_| None,
    },
    ItemPrompt {
        kind: LIMIT_REACHED,
        answers: RAISE_LIMIT,
        outside: |_| None,
    },
    ItemPrompt {
        kind: CHANGED_CERTIFICATE,
        answers: &[
            ItemAnswer {
                label: "Accept the changed key",
                operation: &CERTS_ACCEPT,
                applies: |_| true,
                input: |_| None,
                confirmation: |item, _| {
                    let host = detail(item, "host")?;
                    let changed = detail(item, "presented_spki_sha256")?;
                    let pinned = detail(item, "pinned_spki_sha256").ok();
                    Ok(Confirmation {
                        question: certs::accept_question(host, pinned, changed),
                        warning: None,
                        params: json!(CertsAcceptParams {
                            host: host.to_owned(),
                            spki_sha256: changed.to_owned(),
                        }),
                        then: None,
                    })
                },
            },
            ItemAnswer {
                label: "Forget the pin",
                operation: &CERTS_FORGET,
                applies: |_| true,
                input: |_| None,
                confirmation: |item, _| {
                    let host = detail(item, "host")?;
                    let pinned = detail(item, "pinned_spki_sha256").ok();
                    Ok(Confirmation {
                        question: certs::forget_question(host, pinned),
                        warning: None,
                        params: json!(CertsForgetParams {
                            host: host.to_owned(),
                        }),
                        then: None,
                    })
                },
            },
        ],
        outside: |_| None,
    },
    ItemPrompt {
        kind: HUMAN_PAUSE_KIND,
        answers: &[
            ItemAnswer {
                label: "Done",
                operation: &HUMAN_PAUSE_ANSWER,
                applies: |item| !is_consent_wall_pause(item) && !is_approval_pause(item),
                input: |_| None,
                confirmation: |item, _| {
                    Ok(Confirmation {
                        question: "Mark this Human pause done and resume the program?".to_owned(),
                        warning: None,
                        params: json!(HumanPauseAnswerParams {
                            pause: item.id.clone(),
                            answer: HumanPauseAnswerChoice::Done,
                            note: None,
                        }),
                        then: None,
                    })
                },
            },
            ItemAnswer {
                label: "Approve",
                operation: &HUMAN_PAUSE_ANSWER,
                applies: is_general_approval_pause,
                input: |_| None,
                confirmation: |item, _| {
                    let what = detail(item, "what_would_happen").unwrap_or(&item.summary);
                    let warning = widens_domains(item).then(|| {
                        "Approving widens the Saved identity's domains for later runs.".to_owned()
                    });
                    Ok(Confirmation {
                        question: format!("{what}?"),
                        warning,
                        params: json!(HumanPauseAnswerParams {
                            pause: item.id.clone(),
                            answer: HumanPauseAnswerChoice::Approve,
                            note: None,
                        }),
                        then: None,
                    })
                },
            },
            ItemAnswer {
                label: "Add domain",
                operation: &HUMAN_PAUSE_ANSWER,
                applies: is_add_domain_pause,
                input: |_| None,
                confirmation: |item, _| {
                    let domain = detail(item, "target_domain")?;
                    Ok(Confirmation {
                        question: format!(
                            "Add `{domain}` to this Session source's allowed domains?"
                        ),
                        warning: Some(format!(
                            "Adding `{domain}` widens this Session source's `domains` so the Session can reach `{domain}`."
                        )),
                        params: json!(HumanPauseAnswerParams {
                            pause: item.id.clone(),
                            answer: HumanPauseAnswerChoice::AddDomain,
                            note: None,
                        }),
                        then: None,
                    })
                },
            },
            ItemAnswer {
                label: "Approve re-import",
                operation: &HUMAN_PAUSE_ANSWER,
                applies: is_reimport_pause,
                input: |_| None,
                confirmation: |item, _| {
                    let what = detail(item, "what_would_happen").unwrap_or(&item.summary);
                    Ok(Confirmation {
                        question: format!("{what}?"),
                        warning: None,
                        params: json!(HumanPauseAnswerParams {
                            pause: item.id.clone(),
                            answer: HumanPauseAnswerChoice::ApproveReimport,
                            note: None,
                        }),
                        then: None,
                    })
                },
            },
            ItemAnswer {
                label: "Accept for this run",
                operation: &HUMAN_PAUSE_ANSWER,
                applies: is_consent_wall_pause,
                input: |_| None,
                confirmation: |item, _| {
                    let domain = detail(item, "consent_domain")?;
                    Ok(Confirmation {
                        question: format!("Accept consent on {domain} for this run only?"),
                        warning: None,
                        params: json!(HumanPauseAnswerParams {
                            pause: item.id.clone(),
                            answer: HumanPauseAnswerChoice::ThisRun,
                            note: None,
                        }),
                        then: None,
                    })
                },
            },
            ItemAnswer {
                label: "Accept always for this domain",
                operation: &HUMAN_PAUSE_ANSWER,
                applies: is_consent_wall_pause,
                input: |_| None,
                confirmation: |item, _| {
                    let domain = detail(item, "consent_domain")?;
                    Ok(Confirmation {
                        question: format!(
                            "Accept consent on {domain} for this run and every later run?"
                        ),
                        warning: Some(consent::warning(domain)),
                        params: json!(HumanPauseAnswerParams {
                            pause: item.id.clone(),
                            answer: HumanPauseAnswerChoice::Always,
                            note: None,
                        }),
                        then: None,
                    })
                },
            },
            ItemAnswer {
                label: "Decline",
                operation: &HUMAN_PAUSE_ANSWER,
                applies: |_| true,
                input: |_| Some("Note for the program (or Enter for none):".to_owned()),
                confirmation: |item, typed| {
                    let note = (!typed.trim().is_empty()).then(|| typed.trim().to_owned());
                    Ok(Confirmation {
                        question: "Decline this Human pause?".to_owned(),
                        warning: None,
                        params: json!(HumanPauseAnswerParams {
                            pause: item.id.clone(),
                            answer: HumanPauseAnswerChoice::Decline,
                            note,
                        }),
                        then: None,
                    })
                },
            },
        ],
        outside: |_| None,
    },
    ItemPrompt {
        kind: CONSENT_WALL,
        answers: &[
            ItemAnswer {
                label: "Accept this domain's consent walls",
                operation: &NEEDS_YOU_ALLOW_CONSENT_DOMAIN,
                applies: |_| true,
                input: |_| None,
                confirmation: |item, _| {
                    let domain = detail(item, "domain")?;
                    Ok(allow_consent(
                        domain,
                        format!("Accept the consent walls of {domain} in every later run?"),
                    ))
                },
            },
            ItemAnswer {
                label: "Accept every domain's consent walls",
                operation: &NEEDS_YOU_ALLOW_CONSENT_DOMAIN,
                applies: |_| true,
                input: |_| None,
                confirmation: |_, _| {
                    Ok(allow_consent(
                        "*",
                        "Accept consent walls on every domain in every later run?".to_owned(),
                    ))
                },
            },
        ],
        outside: |_| None,
    },
    ItemPrompt {
        kind: WALL_REFETCH_STOPPED,
        answers: &[
            ItemAnswer {
                label: "Remove the domain from `wall.refetch_domains`",
                operation: &NEEDS_YOU_REMOVE_REFETCH_DOMAIN,
                applies: |_| true,
                input: |item| {
                    only_star(item).then(|| {
                        "The domains that replace `*`, separated by commas, or Enter for none:"
                            .to_owned()
                    })
                },
                confirmation: remove_refetch,
            },
            ItemAnswer {
                label: "Deny the domain",
                operation: &NEEDS_YOU_DENY_WALL_DOMAIN,
                applies: |_| true,
                input: |_| Some("Why it is denied, such as the site's objection:".to_owned()),
                confirmation: deny_wall,
            },
        ],
        outside: |item| {
            if offers(item, &NEEDS_YOU_REMOVE_REFETCH_DOMAIN) {
                return None;
            }
            let domain = detail(item, "domain").ok()?;
            let file = detail(item, "file").ok()?;
            Some(format!(
                "change `wall.refetch_domains` in the project's `{file}` to stop refetching {domain}"
            ))
        },
    },
];

/// The answer of every item whose source lets a person dismiss it.
const DISMISS: ItemAnswer = ItemAnswer {
    label: "Dismiss it",
    operation: &NEEDS_YOU_DISMISS,
    applies: |_| true,
    input: |_| None,
    confirmation: |item, _| {
        Ok(Confirmation {
            question: "Dismiss this item? It does not come back.".to_owned(),
            warning: None,
            params: json!(NeedsYouDismissParams {
                item: item.id.clone(),
            }),
            then: None,
        })
    },
};

/// The detail `name` of `item`, or that it lacks it, as an item of a newer
/// engine may.
fn detail<'item>(item: &'item NeedsYouItem, name: &str) -> Result<&'item str, String> {
    item.details
        .get(name)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("This item does not say its `{name}`, which this answer needs."))
}

/// The folder of `item`, whose filesystem lacks space.
fn folder(item: &NeedsYouItem) -> &str {
    detail(item, "folder").unwrap_or("its filesystem")
}

/// The raise of the Limit that stopped `item`'s Run, at the amount it
/// allows now, which that gives too.
fn limit(item: &NeedsYouItem) -> Result<(UsageRaiseParams, u64), String> {
    let lacks = |name: &str| {
        format!(
            "This item does not say its `{name}` as this executable reads it: raise the Limit with `usage raise`."
        )
    };
    let reached = item
        .details
        .get("limit")
        .and_then(|limit| serde_json::from_value::<ReachedLimit>(limit.clone()).ok())
        .ok_or_else(|| lacks("limit"))?;
    let amount = item
        .details
        .get("amount")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| lacks("amount"))?;
    let params = UsageRaiseParams {
        scope: reached.scope.kind,
        scope_id: Some(reached.scope.id).filter(|id| !id.is_empty()),
        usage_kind: reached.usage_kind,
        currency: reached.currency,
        period: reached.period,
        amount,
    };
    Ok((params, amount))
}

/// The raise, to the amount the person typed, of the Limit that stopped
/// `item`'s Run. A Recipe's Run is then resumed by its own command.
fn raise(item: &NeedsYouItem, typed: &str) -> Result<Confirmation, String> {
    let (params, _) = limit(item)?;
    let amount = typed
        .parse()
        .map_err(|_| format!("`{typed}` is no amount: type a whole number, such as 1000."))?;
    let params = UsageRaiseParams { amount, ..params };
    let resumed = item
        .run
        .as_ref()
        .filter(|_| offers(item, &RUN_RESUME))
        .map(|run| {
            format!(
                "Resume the Run with `{} {run}`.",
                command_words(RUN_RESUME.name)
            )
        });
    Ok(Confirmation {
        question: usage::question(&params),
        warning: None,
        params: json!(params),
        then: resumed,
    })
}

/// The confirmation that accepts the consent walls of `domain`, or of every
/// domain for `*`, asked by `question` after what the person takes on.
fn allow_consent(domain: &str, question: String) -> Confirmation {
    Confirmation {
        question,
        warning: Some(consent::warning(domain)),
        params: json!(NeedsYouAllowConsentDomainParams {
            domain: domain.to_owned(),
        }),
        then: None,
    }
}

/// Whether only `*` covers `item`'s domain in the layer that lists it.
fn only_star(item: &NeedsYouItem) -> bool {
    item.details.get("only_star") == Some(&json!(true))
}

/// The removal of `item`'s domain from the layer of `wall.refetch_domains`
/// that lists it, the domains the person typed replacing `*` there when only
/// that covers it.
fn remove_refetch(item: &NeedsYouItem, typed: &str) -> Result<Confirmation, String> {
    let domain = detail(item, "domain")?;
    let file = detail(item, "file")?;
    let (question, instead_of_star) = if only_star(item) {
        let instead: Vec<String> = typed
            .split([',', ' '])
            .map(str::trim)
            .filter(|listed| !listed.is_empty())
            .map(str::to_owned)
            .collect();
        let question = if instead.is_empty() {
            format!("Remove `*` from `wall.refetch_domains` in `{file}`?")
        } else {
            format!(
                "Replace `*` in `wall.refetch_domains` of `{file}` with {}?",
                instead.join(", ")
            )
        };
        (question, Some(instead))
    } else {
        (
            format!("Remove {domain} from `wall.refetch_domains` in `{file}`?"),
            None,
        )
    };
    Ok(Confirmation {
        question,
        warning: None,
        params: json!(NeedsYouRemoveRefetchDomainParams {
            domain: domain.to_owned(),
            instead_of_star,
        }),
        then: None,
    })
}

/// The denial of `item`'s domain, for the reason the person typed.
fn deny_wall(item: &NeedsYouItem, typed: &str) -> Result<Confirmation, String> {
    let domain = detail(item, "domain")?;
    if typed.is_empty() {
        return Err("A denial needs its reason: type why the domain is denied.".to_owned());
    }
    Ok(Confirmation {
        question: format!(
            "Deny {domain} in the Operator policy, so that no run reads past its Walls or refetches its pages?"
        ),
        warning: None,
        params: json!(NeedsYouDenyWallDomainParams {
            domain: domain.to_owned(),
            reason: typed.to_owned(),
        }),
        then: None,
    })
}

/// Whether `item` is a consent-wall Human pause (carrying `consent_domain`).
fn is_consent_wall_pause(item: &NeedsYouItem) -> bool {
    item.details
        .get("consent_domain")
        .and_then(serde_json::Value::as_str)
        .is_some()
}

/// Whether `item` is an approval Human pause (carrying `action`).
fn is_approval_pause(item: &NeedsYouItem) -> bool {
    item.details
        .get("action")
        .and_then(serde_json::Value::as_str)
        .is_some()
}

/// Whether `item` is an approval Human pause asking to add an unlisted domain.
fn is_add_domain_pause(item: &NeedsYouItem) -> bool {
    item.details.get("action") == Some(&json!("navigate_unlisted_domain"))
}

/// Whether `item` is an approval Human pause asking to approve a login re-import.
fn is_reimport_pause(item: &NeedsYouItem) -> bool {
    item.details.get("action") == Some(&json!("reimport_login"))
}

/// Whether `item` is a general approval Human pause (import, borrow, save,
/// delete, or export).
fn is_general_approval_pause(item: &NeedsYouItem) -> bool {
    is_approval_pause(item) && !is_add_domain_pause(item) && !is_reimport_pause(item)
}

/// Whether approving `item` widens a source's or Saved identity's `domains`.
fn widens_domains(item: &NeedsYouItem) -> bool {
    item.details.get("widens_domains") == Some(&json!(true))
}

/// Whether `item` lists `operation` among what answers it.
fn offers(item: &NeedsYouItem, operation: &Operation) -> bool {
    item.actions.iter().any(|action| action == operation.name)
}

/// The kinds an executable prompts for: Collie's and its own.
#[derive(Clone, Copy)]
pub(super) struct Kinds {
    /// The executable's Product, whose catalog its commands come from.
    pub(super) product: Product,
    /// The prompts its own kinds get.
    pub(super) own: &'static [ItemPrompt],
}

impl Kinds {
    /// The prompt of `kind`, if it has one.
    fn prompt(self, kind: &str) -> Option<&'static ItemPrompt> {
        COLLIES
            .iter()
            .chain(self.own)
            .find(|prompt| prompt.kind == kind)
    }

    /// The answers a person gives `item` here: its kind's whose operation it
    /// lists and that apply to `item`, then its dismissal, where its source
    /// lets a person dismiss it.
    pub(super) fn answers(self, item: &NeedsYouItem) -> Vec<&'static ItemAnswer> {
        self.prompt(&item.kind)
            .into_iter()
            .flat_map(|prompt| prompt.answers)
            .chain([&DISMISS])
            .filter(|answer| offers(item, answer.operation) && (answer.applies)(item))
            .collect()
    }

    /// What can be done about `item` beside its answers here: outside the
    /// engine, by a command, from an SDK, or in the Kennel, each as a
    /// sentence; that its summary says so, for an item nothing answers.
    pub(super) fn elsewhere(self, item: &NeedsYouItem) -> Vec<String> {
        let answers = self.answers(item);
        let mut said = Vec::new();
        let outside = self
            .prompt(&item.kind)
            .and_then(|prompt| (prompt.outside)(item));
        if let Some(outside) = outside {
            said.push(format!("To do: {outside}."));
        }
        let unprompted = item.actions.iter().filter(|action| {
            answers
                .iter()
                .all(|answer| answer.operation.name != **action)
        });
        for action in unprompted {
            let words = command_words(action);
            let reach = operations_of(self.product)
                .find(|operation| operation.name == action)
                .map(|operation| operation.reach);
            said.push(match reach {
                Some(Reach::AllSurfaces) => format!("By a command: `{words}`."),
                Some(Reach::SdkOnly) => format!("From an SDK: `{action}`."),
                Some(Reach::PersonOnly) => format!("In the Kennel: {words}."),
                None => format!("With the Product that lists it: `{action}`."),
            });
        }
        if answers.is_empty() && said.is_empty() {
            said.push("Nothing here answers it: its summary says what does.".to_owned());
        }
        said
    }
}
