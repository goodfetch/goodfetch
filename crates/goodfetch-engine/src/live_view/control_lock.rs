//! The Live view control lock (ADRs 0031, 0079 and 0128; spec #592/#1937):
//! one holder at a time per watched Session, changed only by the pure
//! [`transition`] function with no wildcard enum match arms.
//!
//! States: `Free`, `Held(holder)`, `Contested { holder, requester }`, and
//! `Ended`. Every `(state, event)` pair not listed in `#592`'s table as a
//! state change is an allowed row that changes nothing because it can only
//! arrive late (a timer or hand-back that raced another event, input after a
//! release, or anything after the Session ended).
#![deny(clippy::wildcard_enum_match_arm)]

#[cfg(test)]
mod tests;

use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::live_view::LiveViewReleaseReason;

/// Which connection holds or requests the Control lock: a Live view channel
/// viewer or a JSON-RPC Connection. Keeping the two namespaces disjoint ensures
/// two Connections of the same OS user (or an RPC Connection and a Live view
/// channel) never alias (ADR 0151).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum HolderConnection {
    /// A Live view WebSocket viewer connection number within the driver.
    LiveView(u64),
    /// A JSON-RPC Connection ID within the engine.
    Rpc(u64),
}

/// A viewer or RPC connection together with its principal and Audit [`Actor`]:
/// two distinct connections of the same OS user are distinct holders, while
/// `principal` names who holds control in `queued` replies and requests and
/// `actor` records the authenticated Audit actor variant (ADR 0149).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Holder {
    /// The connection holding or requesting control.
    pub(crate) connection: HolderConnection,
    /// The principal acting on that connection (OS user, Named token name, or
    /// non-person client surface label).
    pub(crate) principal: String,
    /// The true Audit actor for this holder (`Person`, `NamedToken`, or
    /// `ClientSurface`).
    pub(crate) actor: Actor,
}

impl Holder {
    pub(crate) fn new(connection: u64, principal: impl Into<String>) -> Self {
        let principal = principal.into();
        let actor = Actor::Person {
            name: principal.clone(),
        };
        Self {
            connection: HolderConnection::LiveView(connection),
            principal,
            actor,
        }
    }

    pub(crate) fn rpc(connection: u64, principal: impl Into<String>, actor: Actor) -> Self {
        Self {
            connection: HolderConnection::Rpc(connection),
            principal: principal.into(),
            actor,
        }
    }
}

/// The state of a Session's Live view control lock (ADR 0128).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ControlLockState {
    /// No viewer holds control (automation runs, or a Human pause waits).
    Free,
    /// One viewer holds control.
    Held(Holder),
    /// One viewer holds control while another has a pending request.
    Contested {
        /// The current holder.
        holder: Holder,
        /// The viewer requesting control.
        requester: Holder,
    },
    /// The Session ended; every subsequent event is a no-op.
    Ended,
}

impl ControlLockState {
    /// The current holder, if any.
    pub(crate) fn holder(&self) -> Option<&Holder> {
        match self {
            Self::Free | Self::Ended => None,
            Self::Held(holder) | Self::Contested { holder, .. } => Some(holder),
        }
    }

    /// The pending requester, if contested.
    pub(crate) fn requester(&self) -> Option<&Holder> {
        match self {
            Self::Free | Self::Held(_) | Self::Ended => None,
            Self::Contested { requester, .. } => Some(requester),
        }
    }
}

/// The holder's answer to a pending control request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ControlDecision {
    /// Hands control to the requester.
    Grant,
    /// Refuses the request and keeps control.
    Deny,
}

/// Every event that can arrive at a Session's control lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ControlLockEvent {
    /// A viewer asks to take control.
    Take(Holder),
    /// A viewer answers a pending control request (only the holder's answer
    /// takes effect).
    Answer {
        /// Who sent the answer.
        by: Holder,
        /// Grant or deny.
        decision: ControlDecision,
    },
    /// `live_view.control.request_timeout` elapsed without the holder answering.
    RequestTimeout,
    /// An operator forces control.
    Force(Holder),
    /// A viewer sent input for the shown page.
    Input(Holder),
    /// `live_view.control.idle_warning` elapsed without holder input.
    IdleWarning,
    /// `live_view.control.idle_release` elapsed without holder input.
    IdleRelease,
    /// A viewer asked to hand control back.
    HandBack(Holder),
    /// The Session's Human pause was resolved (`until`, confirmation, decline,
    /// timeout, or program cancellation).
    PauseResolved,
    /// The Session ended.
    SessionEnded,
    /// A viewer disconnected from the Live view channel.
    ViewerLeft(Holder),
}

/// The value returned by `Take` (ADR 0079: never an error).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TakeOutcome {
    /// The caller now holds control.
    Granted,
    /// Another viewer holds control.
    Queued {
        /// The current holder.
        holder: Holder,
        /// An already-pending requester, when contested.
        pending_requester: Option<Holder>,
    },
}

/// Audit log entry produced by a control-lock transition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ControlAudit {
    /// Control was taken or forced by `holder`.
    Taken {
        /// The new holder.
        holder: Holder,
        /// Whether an operator forced control.
        forced: bool,
    },
    /// Control was handed back by `holder`.
    HandedBack {
        /// The holder who handed control back.
        holder: Holder,
    },
}

/// Side effects requested by [`transition`] for the Live view actor to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ControlEffect {
    /// Replies to a viewer's `take` with a value (`granted` or `queued`).
    TakeReply {
        /// The viewer that sent `take`.
        to: Holder,
        /// The returned value.
        outcome: TakeOutcome,
    },
    /// Shows a pending control request to the current holder.
    ShowRequest {
        /// The current holder.
        to: Holder,
        /// The viewer requesting control.
        requester: Holder,
    },
    /// Tells the pending requester their request was denied.
    RequestDenied {
        /// The requester.
        to: Holder,
    },
    /// Tells the pending requester their request was dropped.
    RequestDropped {
        /// The requester.
        to: Holder,
    },
    /// Tells the former holder they lost control.
    Released {
        /// The former holder.
        to: Holder,
        /// Why control was released.
        reason: LiveViewReleaseReason,
    },
    /// Tells a queued requester that control passed to them.
    Granted {
        /// The new holder.
        to: Holder,
    },
    /// Sends an idle warning to the current holder.
    IdleWarning {
        /// The current holder.
        to: Holder,
    },
    /// Dispatches the holder's input to the browser.
    DispatchInput {
        /// The holder who sent the input.
        by: Holder,
    },
    /// Drops input from a viewer who does not hold control.
    DropInput,
    /// Restarts the idle-warning and idle-release timers.
    RestartIdleTimers,
    /// Runs the Page check and ends a program's pause as "Done" (ADR 0092).
    RunPageCheckAndEndPause,
    /// Leaves the Session in *waiting*, never returning control to automation.
    ReturnToWaiting,
    /// Resumes automation after a Human pause resolved.
    ResumeAutomation,
    /// Records a takeover or hand-back in the Audit log.
    Audit(ControlAudit),
}

/// Refusal returned by [`transition`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ControlRefusal {
    /// A viewer other than the current holder tried to hand control back.
    PermissionDenied,
}

/// Outcome of one control-lock transition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Transition {
    /// The next state of the lock.
    pub(crate) state: ControlLockState,
    /// Ordered side effects for the actor to execute.
    pub(crate) effects: Vec<ControlEffect>,
    /// Refusal, if the event was refused without changing state.
    pub(crate) refusal: Option<ControlRefusal>,
}

impl Transition {
    fn ok(state: ControlLockState, effects: Vec<ControlEffect>) -> Self {
        Self {
            state,
            effects,
            refusal: None,
        }
    }

    fn noop(state: ControlLockState) -> Self {
        Self::ok(state, Vec::new())
    }

    fn refused(state: ControlLockState, refusal: ControlRefusal) -> Self {
        Self {
            state,
            effects: Vec::new(),
            refusal: Some(refusal),
        }
    }
}

/// The single pure transition function for a Session's Live view control lock
/// (ADR 0128; `#592`'s control lock table).
#[expect(
    clippy::too_many_lines,
    reason = "ADR 0128 requires one exhaustive transition function covering every (state, event) pair without wildcard arms"
)]
pub(crate) fn transition(state: ControlLockState, event: ControlLockEvent) -> Transition {
    match state {
        ControlLockState::Free => match event {
            ControlLockEvent::Take(p) => Transition::ok(
                ControlLockState::Held(p.clone()),
                vec![
                    ControlEffect::TakeReply {
                        to: p.clone(),
                        outcome: TakeOutcome::Granted,
                    },
                    ControlEffect::Audit(ControlAudit::Taken {
                        holder: p,
                        forced: false,
                    }),
                ],
            ),
            ControlLockEvent::Force(o) => Transition::ok(
                ControlLockState::Held(o.clone()),
                vec![ControlEffect::Audit(ControlAudit::Taken {
                    holder: o,
                    forced: true,
                })],
            ),
            ControlLockEvent::Input(_) => {
                Transition::ok(ControlLockState::Free, vec![ControlEffect::DropInput])
            }
            ControlLockEvent::SessionEnded => Transition::noop(ControlLockState::Ended),
            ControlLockEvent::Answer { .. }
            | ControlLockEvent::RequestTimeout
            | ControlLockEvent::IdleWarning
            | ControlLockEvent::IdleRelease
            | ControlLockEvent::HandBack(_)
            | ControlLockEvent::PauseResolved
            | ControlLockEvent::ViewerLeft(_) => Transition::noop(ControlLockState::Free),
        },

        ControlLockState::Held(h) => match event {
            ControlLockEvent::Take(p) => {
                if p == h {
                    Transition::ok(
                        ControlLockState::Held(h),
                        vec![ControlEffect::TakeReply {
                            to: p,
                            outcome: TakeOutcome::Granted,
                        }],
                    )
                } else {
                    Transition::ok(
                        ControlLockState::Contested {
                            holder: h.clone(),
                            requester: p.clone(),
                        },
                        vec![
                            ControlEffect::TakeReply {
                                to: p.clone(),
                                outcome: TakeOutcome::Queued {
                                    holder: h.clone(),
                                    pending_requester: None,
                                },
                            },
                            ControlEffect::ShowRequest {
                                to: h,
                                requester: p,
                            },
                        ],
                    )
                }
            }
            ControlLockEvent::Force(o) => {
                if o == h {
                    Transition::noop(ControlLockState::Held(h))
                } else {
                    Transition::ok(
                        ControlLockState::Held(o.clone()),
                        vec![
                            ControlEffect::Released {
                                to: h,
                                reason: LiveViewReleaseReason::Forced,
                            },
                            ControlEffect::Audit(ControlAudit::Taken {
                                holder: o,
                                forced: true,
                            }),
                        ],
                    )
                }
            }
            ControlLockEvent::Input(p) => {
                if p == h {
                    Transition::ok(
                        ControlLockState::Held(h),
                        vec![
                            ControlEffect::DispatchInput { by: p },
                            ControlEffect::RestartIdleTimers,
                        ],
                    )
                } else {
                    Transition::ok(ControlLockState::Held(h), vec![ControlEffect::DropInput])
                }
            }
            ControlLockEvent::IdleWarning => {
                let to = h.clone();
                Transition::ok(
                    ControlLockState::Held(h),
                    vec![ControlEffect::IdleWarning { to }],
                )
            }
            ControlLockEvent::IdleRelease => Transition::ok(
                ControlLockState::Free,
                vec![
                    ControlEffect::Released {
                        to: h,
                        reason: LiveViewReleaseReason::Idle,
                    },
                    ControlEffect::ReturnToWaiting,
                ],
            ),
            ControlLockEvent::HandBack(p) => {
                if p == h {
                    Transition::ok(
                        ControlLockState::Free,
                        vec![
                            ControlEffect::RunPageCheckAndEndPause,
                            ControlEffect::Audit(ControlAudit::HandedBack { holder: h }),
                        ],
                    )
                } else {
                    Transition::refused(ControlLockState::Held(h), ControlRefusal::PermissionDenied)
                }
            }
            ControlLockEvent::PauseResolved => Transition::ok(
                ControlLockState::Free,
                vec![
                    ControlEffect::Released {
                        to: h,
                        reason: LiveViewReleaseReason::PauseResolved,
                    },
                    ControlEffect::ResumeAutomation,
                ],
            ),
            ControlLockEvent::ViewerLeft(p) => {
                if p == h {
                    Transition::ok(ControlLockState::Free, vec![ControlEffect::ReturnToWaiting])
                } else {
                    Transition::noop(ControlLockState::Held(h))
                }
            }
            ControlLockEvent::SessionEnded => Transition::noop(ControlLockState::Ended),
            ControlLockEvent::Answer { .. } | ControlLockEvent::RequestTimeout => {
                Transition::noop(ControlLockState::Held(h))
            }
        },

        ControlLockState::Contested { holder, requester } => match event {
            ControlLockEvent::Take(p) => {
                if p == holder {
                    Transition::ok(
                        ControlLockState::Contested { holder, requester },
                        vec![ControlEffect::TakeReply {
                            to: p,
                            outcome: TakeOutcome::Granted,
                        }],
                    )
                } else {
                    let outcome = TakeOutcome::Queued {
                        holder: holder.clone(),
                        pending_requester: Some(requester.clone()),
                    };
                    Transition::ok(
                        ControlLockState::Contested { holder, requester },
                        vec![ControlEffect::TakeReply { to: p, outcome }],
                    )
                }
            }
            ControlLockEvent::Answer { by, decision } => {
                if by == holder {
                    match decision {
                        ControlDecision::Grant => Transition::ok(
                            ControlLockState::Held(requester.clone()),
                            vec![
                                ControlEffect::Released {
                                    to: holder,
                                    reason: LiveViewReleaseReason::Granted,
                                },
                                ControlEffect::Granted {
                                    to: requester.clone(),
                                },
                                ControlEffect::Audit(ControlAudit::Taken {
                                    holder: requester,
                                    forced: false,
                                }),
                            ],
                        ),
                        ControlDecision::Deny => Transition::ok(
                            ControlLockState::Held(holder),
                            vec![ControlEffect::RequestDenied { to: requester }],
                        ),
                    }
                } else {
                    Transition::noop(ControlLockState::Contested { holder, requester })
                }
            }
            ControlLockEvent::RequestTimeout => {
                // An RPC holder cannot receive `ShowRequest` or call
                // `answer_control_request` (deferred to #1962), so a request
                // timeout must never silently revoke the RPC holder and grant
                // control to the requester (ADR 0151).
                if matches!(holder.connection, HolderConnection::Rpc(_)) {
                    Transition::ok(
                        ControlLockState::Held(holder),
                        vec![ControlEffect::RequestDropped { to: requester }],
                    )
                } else {
                    Transition::ok(
                        ControlLockState::Held(requester.clone()),
                        vec![
                            ControlEffect::Released {
                                to: holder,
                                reason: LiveViewReleaseReason::Granted,
                            },
                            ControlEffect::Granted {
                                to: requester.clone(),
                            },
                            ControlEffect::Audit(ControlAudit::Taken {
                                holder: requester,
                                forced: false,
                            }),
                        ],
                    )
                }
            }
            ControlLockEvent::Force(o) => {
                if o == holder {
                    Transition::ok(
                        ControlLockState::Held(holder),
                        vec![ControlEffect::RequestDropped { to: requester }],
                    )
                } else {
                    Transition::ok(
                        ControlLockState::Held(o.clone()),
                        vec![
                            ControlEffect::Released {
                                to: holder,
                                reason: LiveViewReleaseReason::Forced,
                            },
                            ControlEffect::RequestDropped { to: requester },
                            ControlEffect::Audit(ControlAudit::Taken {
                                holder: o,
                                forced: true,
                            }),
                        ],
                    )
                }
            }
            ControlLockEvent::Input(p) => {
                if p == holder {
                    Transition::ok(
                        ControlLockState::Contested { holder, requester },
                        vec![
                            ControlEffect::DispatchInput { by: p },
                            ControlEffect::RestartIdleTimers,
                        ],
                    )
                } else {
                    Transition::ok(
                        ControlLockState::Contested { holder, requester },
                        vec![ControlEffect::DropInput],
                    )
                }
            }
            ControlLockEvent::IdleWarning => {
                let to = holder.clone();
                Transition::ok(
                    ControlLockState::Contested { holder, requester },
                    vec![ControlEffect::IdleWarning { to }],
                )
            }
            ControlLockEvent::IdleRelease => {
                if matches!(holder.connection, HolderConnection::Rpc(_))
                    || matches!(requester.connection, HolderConnection::Rpc(_))
                {
                    Transition::ok(
                        ControlLockState::Free,
                        vec![
                            ControlEffect::RequestDropped { to: requester },
                            ControlEffect::Released {
                                to: holder,
                                reason: LiveViewReleaseReason::Idle,
                            },
                            ControlEffect::ReturnToWaiting,
                        ],
                    )
                } else {
                    Transition::ok(
                        ControlLockState::Held(requester.clone()),
                        vec![
                            ControlEffect::Released {
                                to: holder,
                                reason: LiveViewReleaseReason::Idle,
                            },
                            ControlEffect::Granted {
                                to: requester.clone(),
                            },
                            ControlEffect::Audit(ControlAudit::Taken {
                                holder: requester,
                                forced: false,
                            }),
                        ],
                    )
                }
            }
            ControlLockEvent::HandBack(p) => {
                if p == holder {
                    Transition::ok(
                        ControlLockState::Free,
                        vec![
                            ControlEffect::RequestDropped { to: requester },
                            ControlEffect::RunPageCheckAndEndPause,
                            ControlEffect::Audit(ControlAudit::HandedBack { holder }),
                        ],
                    )
                } else {
                    Transition::refused(
                        ControlLockState::Contested { holder, requester },
                        ControlRefusal::PermissionDenied,
                    )
                }
            }
            ControlLockEvent::PauseResolved => Transition::ok(
                ControlLockState::Free,
                vec![
                    ControlEffect::RequestDropped { to: requester },
                    ControlEffect::Released {
                        to: holder,
                        reason: LiveViewReleaseReason::PauseResolved,
                    },
                    ControlEffect::ResumeAutomation,
                ],
            ),
            ControlLockEvent::ViewerLeft(p) => {
                if p == holder {
                    if matches!(holder.connection, HolderConnection::Rpc(_))
                        || matches!(requester.connection, HolderConnection::Rpc(_))
                    {
                        Transition::ok(
                            ControlLockState::Free,
                            vec![
                                ControlEffect::RequestDropped { to: requester },
                                ControlEffect::ReturnToWaiting,
                            ],
                        )
                    } else {
                        Transition::ok(
                            ControlLockState::Held(requester.clone()),
                            vec![
                                ControlEffect::Granted {
                                    to: requester.clone(),
                                },
                                ControlEffect::Audit(ControlAudit::Taken {
                                    holder: requester,
                                    forced: false,
                                }),
                            ],
                        )
                    }
                } else if p == requester {
                    Transition::noop(ControlLockState::Held(holder))
                } else {
                    Transition::noop(ControlLockState::Contested { holder, requester })
                }
            }
            ControlLockEvent::SessionEnded => Transition::noop(ControlLockState::Ended),
        },

        ControlLockState::Ended => match event {
            ControlLockEvent::Take(_)
            | ControlLockEvent::Answer { .. }
            | ControlLockEvent::RequestTimeout
            | ControlLockEvent::Force(_)
            | ControlLockEvent::Input(_)
            | ControlLockEvent::IdleWarning
            | ControlLockEvent::IdleRelease
            | ControlLockEvent::HandBack(_)
            | ControlLockEvent::PauseResolved
            | ControlLockEvent::SessionEnded
            | ControlLockEvent::ViewerLeft(_) => Transition::noop(ControlLockState::Ended),
        },
    }
}
