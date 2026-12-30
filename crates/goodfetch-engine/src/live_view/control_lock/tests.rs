//! Exhaustive rstest matrix covering every `(state, event)` pair of the Live
//! view control lock table (`#592`, ADR 0128).

use goodfetch_protocol::live_view::LiveViewReleaseReason;
use rstest::rstest;

use super::{
    ControlAudit, ControlDecision, ControlEffect, ControlLockEvent, ControlLockState,
    ControlRefusal, Holder, TakeOutcome, Transition, transition,
};

fn alice() -> Holder {
    Holder::new(1, "alice")
}

fn bob() -> Holder {
    Holder::new(2, "bob")
}

fn carol() -> Holder {
    Holder::new(3, "carol")
}

fn op() -> Holder {
    Holder::new(9, "operator")
}

/// Every `(state, event)` pair of `#592`'s control lock table (plus
/// `ViewerLeft` disconnect handling), each with its exact next state, effects,
/// and refusal.
/// Covers: story:12-50, story:12-52, story:12-53
#[rstest]
// --- Free ---
#[case::free_take(
    ControlLockState::Free,
    ControlLockEvent::Take(alice()),
    Transition {
        state: ControlLockState::Held(alice()),
        effects: vec![
            ControlEffect::TakeReply { to: alice(), outcome: TakeOutcome::Granted },
            ControlEffect::Audit(ControlAudit::Taken { holder: alice(), forced: false }),
        ],
        refusal: None,
    }
)]
#[case::free_force(
    ControlLockState::Free,
    ControlLockEvent::Force(op()),
    Transition {
        state: ControlLockState::Held(op()),
        effects: vec![ControlEffect::Audit(ControlAudit::Taken { holder: op(), forced: true })],
        refusal: None,
    }
)]
#[case::free_input(
    ControlLockState::Free,
    ControlLockEvent::Input(alice()),
    Transition {
        state: ControlLockState::Free,
        effects: vec![ControlEffect::DropInput],
        refusal: None,
    }
)]
#[case::free_session_ended(
    ControlLockState::Free,
    ControlLockEvent::SessionEnded,
    Transition { state: ControlLockState::Ended, effects: vec![], refusal: None }
)]
#[case::free_answer_grant_noop(
    ControlLockState::Free,
    ControlLockEvent::Answer { by: alice(), decision: ControlDecision::Grant },
    Transition { state: ControlLockState::Free, effects: vec![], refusal: None }
)]
#[case::free_answer_deny_noop(
    ControlLockState::Free,
    ControlLockEvent::Answer { by: alice(), decision: ControlDecision::Deny },
    Transition { state: ControlLockState::Free, effects: vec![], refusal: None }
)]
#[case::free_request_timeout_noop(
    ControlLockState::Free,
    ControlLockEvent::RequestTimeout,
    Transition { state: ControlLockState::Free, effects: vec![], refusal: None }
)]
#[case::free_idle_warning_noop(
    ControlLockState::Free,
    ControlLockEvent::IdleWarning,
    Transition { state: ControlLockState::Free, effects: vec![], refusal: None }
)]
#[case::free_idle_release_noop(
    ControlLockState::Free,
    ControlLockEvent::IdleRelease,
    Transition { state: ControlLockState::Free, effects: vec![], refusal: None }
)]
#[case::free_hand_back_noop(
    ControlLockState::Free,
    ControlLockEvent::HandBack(alice()),
    Transition { state: ControlLockState::Free, effects: vec![], refusal: None }
)]
#[case::free_pause_resolved_noop(
    ControlLockState::Free,
    ControlLockEvent::PauseResolved,
    Transition { state: ControlLockState::Free, effects: vec![], refusal: None }
)]
#[case::free_viewer_left_noop(
    ControlLockState::Free,
    ControlLockEvent::ViewerLeft(alice()),
    Transition { state: ControlLockState::Free, effects: vec![], refusal: None }
)]
// --- Held(alice) ---
#[case::held_take_by_holder(
    ControlLockState::Held(alice()),
    ControlLockEvent::Take(alice()),
    Transition {
        state: ControlLockState::Held(alice()),
        effects: vec![ControlEffect::TakeReply { to: alice(), outcome: TakeOutcome::Granted }],
        refusal: None,
    }
)]
#[case::held_take_by_other(
    ControlLockState::Held(alice()),
    ControlLockEvent::Take(bob()),
    Transition {
        state: ControlLockState::Contested { holder: alice(), requester: bob() },
        effects: vec![
            ControlEffect::TakeReply {
                to: bob(),
                outcome: TakeOutcome::Queued { holder: alice(), pending_requester: None },
            },
            ControlEffect::ShowRequest { to: alice(), requester: bob() },
        ],
        refusal: None,
    }
)]
#[case::held_answer_grant_noop(
    ControlLockState::Held(alice()),
    ControlLockEvent::Answer { by: alice(), decision: ControlDecision::Grant },
    Transition { state: ControlLockState::Held(alice()), effects: vec![], refusal: None }
)]
#[case::held_answer_deny_noop(
    ControlLockState::Held(alice()),
    ControlLockEvent::Answer { by: alice(), decision: ControlDecision::Deny },
    Transition { state: ControlLockState::Held(alice()), effects: vec![], refusal: None }
)]
#[case::held_request_timeout_noop(
    ControlLockState::Held(alice()),
    ControlLockEvent::RequestTimeout,
    Transition { state: ControlLockState::Held(alice()), effects: vec![], refusal: None }
)]
#[case::held_force(
    ControlLockState::Held(alice()),
    ControlLockEvent::Force(op()),
    Transition {
        state: ControlLockState::Held(op()),
        effects: vec![
            ControlEffect::Released { to: alice(), reason: LiveViewReleaseReason::Forced },
            ControlEffect::Audit(ControlAudit::Taken { holder: op(), forced: true }),
        ],
        refusal: None,
    }
)]
#[case::held_force_by_holder_noop(
    ControlLockState::Held(op()),
    ControlLockEvent::Force(op()),
    Transition {
        state: ControlLockState::Held(op()),
        effects: vec![],
        refusal: None,
    }
)]
#[case::held_input_by_holder(
    ControlLockState::Held(alice()),
    ControlLockEvent::Input(alice()),
    Transition {
        state: ControlLockState::Held(alice()),
        effects: vec![
            ControlEffect::DispatchInput { by: alice() },
            ControlEffect::RestartIdleTimers,
        ],
        refusal: None,
    }
)]
#[case::held_input_by_other(
    ControlLockState::Held(alice()),
    ControlLockEvent::Input(bob()),
    Transition {
        state: ControlLockState::Held(alice()),
        effects: vec![ControlEffect::DropInput],
        refusal: None,
    }
)]
#[case::held_idle_warning(
    ControlLockState::Held(alice()),
    ControlLockEvent::IdleWarning,
    Transition {
        state: ControlLockState::Held(alice()),
        effects: vec![ControlEffect::IdleWarning { to: alice() }],
        refusal: None,
    }
)]
#[case::held_idle_release(
    ControlLockState::Held(alice()),
    ControlLockEvent::IdleRelease,
    Transition {
        state: ControlLockState::Free,
        effects: vec![
            ControlEffect::Released { to: alice(), reason: LiveViewReleaseReason::Idle },
            ControlEffect::ReturnToWaiting,
        ],
        refusal: None,
    }
)]
#[case::held_hand_back_by_holder(
    ControlLockState::Held(alice()),
    ControlLockEvent::HandBack(alice()),
    Transition {
        state: ControlLockState::Free,
        effects: vec![
            ControlEffect::RunPageCheckAndEndPause,
            ControlEffect::Audit(ControlAudit::HandedBack { holder: alice() }),
        ],
        refusal: None,
    }
)]
#[case::held_hand_back_by_other_refused(
    ControlLockState::Held(alice()),
    ControlLockEvent::HandBack(bob()),
    Transition {
        state: ControlLockState::Held(alice()),
        effects: vec![],
        refusal: Some(ControlRefusal::PermissionDenied),
    }
)]
#[case::held_pause_resolved(
    ControlLockState::Held(alice()),
    ControlLockEvent::PauseResolved,
    Transition {
        state: ControlLockState::Free,
        effects: vec![
            ControlEffect::Released { to: alice(), reason: LiveViewReleaseReason::PauseResolved },
            ControlEffect::ResumeAutomation,
        ],
        refusal: None,
    }
)]
#[case::held_session_ended(
    ControlLockState::Held(alice()),
    ControlLockEvent::SessionEnded,
    Transition { state: ControlLockState::Ended, effects: vec![], refusal: None }
)]
#[case::held_viewer_left_holder(
    ControlLockState::Held(alice()),
    ControlLockEvent::ViewerLeft(alice()),
    Transition {
        state: ControlLockState::Free,
        effects: vec![ControlEffect::ReturnToWaiting],
        refusal: None,
    }
)]
#[case::held_viewer_left_other_noop(
    ControlLockState::Held(alice()),
    ControlLockEvent::ViewerLeft(bob()),
    Transition { state: ControlLockState::Held(alice()), effects: vec![], refusal: None }
)]
// --- Contested(alice, bob) ---
#[case::contested_take_by_holder(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::Take(alice()),
    Transition {
        state: ControlLockState::Contested { holder: alice(), requester: bob() },
        effects: vec![ControlEffect::TakeReply { to: alice(), outcome: TakeOutcome::Granted }],
        refusal: None,
    }
)]
#[case::contested_take_by_other(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::Take(carol()),
    Transition {
        state: ControlLockState::Contested { holder: alice(), requester: bob() },
        effects: vec![ControlEffect::TakeReply {
            to: carol(),
            outcome: TakeOutcome::Queued {
                holder: alice(),
                pending_requester: Some(bob()),
            },
        }],
        refusal: None,
    }
)]
#[case::contested_answer_grant_by_holder(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::Answer { by: alice(), decision: ControlDecision::Grant },
    Transition {
        state: ControlLockState::Held(bob()),
        effects: vec![
            ControlEffect::Released { to: alice(), reason: LiveViewReleaseReason::Granted },
            ControlEffect::Granted { to: bob() },
            ControlEffect::Audit(ControlAudit::Taken { holder: bob(), forced: false }),
        ],
        refusal: None,
    }
)]
#[case::contested_answer_deny_by_holder(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::Answer { by: alice(), decision: ControlDecision::Deny },
    Transition {
        state: ControlLockState::Held(alice()),
        effects: vec![ControlEffect::RequestDenied { to: bob() }],
        refusal: None,
    }
)]
#[case::contested_answer_by_non_holder_noop(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::Answer { by: bob(), decision: ControlDecision::Grant },
    Transition {
        state: ControlLockState::Contested { holder: alice(), requester: bob() },
        effects: vec![],
        refusal: None,
    }
)]
#[case::contested_request_timeout(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::RequestTimeout,
    Transition {
        state: ControlLockState::Held(bob()),
        effects: vec![
            ControlEffect::Released { to: alice(), reason: LiveViewReleaseReason::Granted },
            ControlEffect::Granted { to: bob() },
            ControlEffect::Audit(ControlAudit::Taken { holder: bob(), forced: false }),
        ],
        refusal: None,
    }
)]
#[case::contested_force(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::Force(op()),
    Transition {
        state: ControlLockState::Held(op()),
        effects: vec![
            ControlEffect::Released { to: alice(), reason: LiveViewReleaseReason::Forced },
            ControlEffect::RequestDropped { to: bob() },
            ControlEffect::Audit(ControlAudit::Taken { holder: op(), forced: true }),
        ],
        refusal: None,
    }
)]
#[case::contested_force_by_holder_drops_request(
    ControlLockState::Contested { holder: op(), requester: bob() },
    ControlLockEvent::Force(op()),
    Transition {
        state: ControlLockState::Held(op()),
        effects: vec![ControlEffect::RequestDropped { to: bob() }],
        refusal: None,
    }
)]
#[case::contested_input_by_holder(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::Input(alice()),
    Transition {
        state: ControlLockState::Contested { holder: alice(), requester: bob() },
        effects: vec![
            ControlEffect::DispatchInput { by: alice() },
            ControlEffect::RestartIdleTimers,
        ],
        refusal: None,
    }
)]
#[case::contested_input_by_other(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::Input(bob()),
    Transition {
        state: ControlLockState::Contested { holder: alice(), requester: bob() },
        effects: vec![ControlEffect::DropInput],
        refusal: None,
    }
)]
#[case::contested_idle_warning(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::IdleWarning,
    Transition {
        state: ControlLockState::Contested { holder: alice(), requester: bob() },
        effects: vec![ControlEffect::IdleWarning { to: alice() }],
        refusal: None,
    }
)]
#[case::contested_idle_release(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::IdleRelease,
    Transition {
        state: ControlLockState::Held(bob()),
        effects: vec![
            ControlEffect::Released { to: alice(), reason: LiveViewReleaseReason::Idle },
            ControlEffect::Granted { to: bob() },
            ControlEffect::Audit(ControlAudit::Taken { holder: bob(), forced: false }),
        ],
        refusal: None,
    }
)]
#[case::contested_hand_back_by_holder(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::HandBack(alice()),
    Transition {
        state: ControlLockState::Free,
        effects: vec![
            ControlEffect::RequestDropped { to: bob() },
            ControlEffect::RunPageCheckAndEndPause,
            ControlEffect::Audit(ControlAudit::HandedBack { holder: alice() }),
        ],
        refusal: None,
    }
)]
#[case::contested_hand_back_by_other_refused(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::HandBack(bob()),
    Transition {
        state: ControlLockState::Contested { holder: alice(), requester: bob() },
        effects: vec![],
        refusal: Some(ControlRefusal::PermissionDenied),
    }
)]
#[case::contested_pause_resolved(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::PauseResolved,
    Transition {
        state: ControlLockState::Free,
        effects: vec![
            ControlEffect::RequestDropped { to: bob() },
            ControlEffect::Released { to: alice(), reason: LiveViewReleaseReason::PauseResolved },
            ControlEffect::ResumeAutomation,
        ],
        refusal: None,
    }
)]
#[case::contested_session_ended(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::SessionEnded,
    Transition { state: ControlLockState::Ended, effects: vec![], refusal: None }
)]
#[case::contested_viewer_left_holder(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::ViewerLeft(alice()),
    Transition {
        state: ControlLockState::Held(bob()),
        effects: vec![
            ControlEffect::Granted { to: bob() },
            ControlEffect::Audit(ControlAudit::Taken { holder: bob(), forced: false }),
        ],
        refusal: None,
    }
)]
#[case::contested_viewer_left_requester(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::ViewerLeft(bob()),
    Transition { state: ControlLockState::Held(alice()), effects: vec![], refusal: None }
)]
#[case::contested_viewer_left_other_noop(
    ControlLockState::Contested { holder: alice(), requester: bob() },
    ControlLockEvent::ViewerLeft(carol()),
    Transition {
        state: ControlLockState::Contested { holder: alice(), requester: bob() },
        effects: vec![],
        refusal: None,
    }
)]
// --- Ended ---
#[case::ended_take_noop(
    ControlLockState::Ended,
    ControlLockEvent::Take(alice()),
    Transition { state: ControlLockState::Ended, effects: vec![], refusal: None }
)]
#[case::ended_answer_grant_noop(
    ControlLockState::Ended,
    ControlLockEvent::Answer { by: alice(), decision: ControlDecision::Grant },
    Transition { state: ControlLockState::Ended, effects: vec![], refusal: None }
)]
#[case::ended_answer_deny_noop(
    ControlLockState::Ended,
    ControlLockEvent::Answer { by: alice(), decision: ControlDecision::Deny },
    Transition { state: ControlLockState::Ended, effects: vec![], refusal: None }
)]
#[case::ended_request_timeout_noop(
    ControlLockState::Ended,
    ControlLockEvent::RequestTimeout,
    Transition { state: ControlLockState::Ended, effects: vec![], refusal: None }
)]
#[case::ended_force_noop(
    ControlLockState::Ended,
    ControlLockEvent::Force(op()),
    Transition { state: ControlLockState::Ended, effects: vec![], refusal: None }
)]
#[case::ended_input_noop(
    ControlLockState::Ended,
    ControlLockEvent::Input(alice()),
    Transition { state: ControlLockState::Ended, effects: vec![], refusal: None }
)]
#[case::ended_idle_warning_noop(
    ControlLockState::Ended,
    ControlLockEvent::IdleWarning,
    Transition { state: ControlLockState::Ended, effects: vec![], refusal: None }
)]
#[case::ended_idle_release_noop(
    ControlLockState::Ended,
    ControlLockEvent::IdleRelease,
    Transition { state: ControlLockState::Ended, effects: vec![], refusal: None }
)]
#[case::ended_hand_back_noop(
    ControlLockState::Ended,
    ControlLockEvent::HandBack(alice()),
    Transition { state: ControlLockState::Ended, effects: vec![], refusal: None }
)]
#[case::ended_pause_resolved_noop(
    ControlLockState::Ended,
    ControlLockEvent::PauseResolved,
    Transition { state: ControlLockState::Ended, effects: vec![], refusal: None }
)]
#[case::ended_session_ended_noop(
    ControlLockState::Ended,
    ControlLockEvent::SessionEnded,
    Transition { state: ControlLockState::Ended, effects: vec![], refusal: None }
)]
#[case::ended_viewer_left_noop(
    ControlLockState::Ended,
    ControlLockEvent::ViewerLeft(alice()),
    Transition { state: ControlLockState::Ended, effects: vec![], refusal: None }
)]
fn control_lock_transition_matches_table(
    #[case] state: ControlLockState,
    #[case] event: ControlLockEvent,
    #[case] expected: Transition,
) {
    let actual = transition(state, event);
    assert_eq!(actual, expected);
}

#[test]
fn two_connections_of_the_same_principal_are_distinct_holders() {
    let first = Holder::new(1, "same-user");
    let second = Holder::new(2, "same-user");
    let contested = transition(
        ControlLockState::Held(first.clone()),
        ControlLockEvent::Take(second.clone()),
    );
    assert_eq!(
        contested.state,
        ControlLockState::Contested {
            holder: first.clone(),
            requester: second.clone(),
        }
    );
    assert_eq!(contested.state.holder(), Some(&first));
    let refused = transition(contested.state, ControlLockEvent::HandBack(second));
    assert_eq!(refused.refusal, Some(ControlRefusal::PermissionDenied));
}

#[test]
fn rpc_contested_request_timeout_idle_release_and_viewer_left_never_hijack_or_silently_grant() {
    use goodfetch_protocol::audit::Actor;

    let rpc1 = Holder::rpc(
        1,
        "alice",
        Actor::Person {
            name: "alice".to_owned(),
        },
    );
    let rpc2 = Holder::rpc(
        2,
        "bob",
        Actor::Person {
            name: "bob".to_owned(),
        },
    );

    // 1) RequestTimeout with RPC holder keeps RPC holder and drops request (never silently hijacks C1).
    let timeout_rpc_rpc = transition(
        ControlLockState::Contested {
            holder: rpc1.clone(),
            requester: rpc2.clone(),
        },
        ControlLockEvent::RequestTimeout,
    );
    assert_eq!(
        timeout_rpc_rpc,
        Transition {
            state: ControlLockState::Held(rpc1.clone()),
            effects: vec![ControlEffect::RequestDropped { to: rpc2.clone() }],
            refusal: None,
        }
    );

    let timeout_rpc_lv = transition(
        ControlLockState::Contested {
            holder: rpc1.clone(),
            requester: alice(),
        },
        ControlLockEvent::RequestTimeout,
    );
    assert_eq!(
        timeout_rpc_lv,
        Transition {
            state: ControlLockState::Held(rpc1.clone()),
            effects: vec![ControlEffect::RequestDropped { to: alice() }],
            refusal: None,
        }
    );

    // 2) IdleRelease while Contested with RPC holder or requester returns to Free/waiting.
    let idle_rpc = transition(
        ControlLockState::Contested {
            holder: rpc1.clone(),
            requester: rpc2.clone(),
        },
        ControlLockEvent::IdleRelease,
    );
    assert_eq!(
        idle_rpc,
        Transition {
            state: ControlLockState::Free,
            effects: vec![
                ControlEffect::RequestDropped { to: rpc2.clone() },
                ControlEffect::Released {
                    to: rpc1.clone(),
                    reason: LiveViewReleaseReason::Idle,
                },
                ControlEffect::ReturnToWaiting,
            ],
            refusal: None,
        }
    );

    // 3) ViewerLeft(holder) while Contested with RPC holder or requester returns to Free/waiting.
    let left_rpc = transition(
        ControlLockState::Contested {
            holder: rpc1.clone(),
            requester: rpc2.clone(),
        },
        ControlLockEvent::ViewerLeft(rpc1.clone()),
    );
    assert_eq!(
        left_rpc,
        Transition {
            state: ControlLockState::Free,
            effects: vec![
                ControlEffect::RequestDropped { to: rpc2.clone() },
                ControlEffect::ReturnToWaiting,
            ],
            refusal: None,
        }
    );

    let left_lv_with_rpc_req = transition(
        ControlLockState::Contested {
            holder: alice(),
            requester: rpc2.clone(),
        },
        ControlLockEvent::ViewerLeft(alice()),
    );
    assert_eq!(
        left_lv_with_rpc_req,
        Transition {
            state: ControlLockState::Free,
            effects: vec![
                ControlEffect::RequestDropped { to: rpc2 },
                ControlEffect::ReturnToWaiting,
            ],
            refusal: None,
        }
    );
}
