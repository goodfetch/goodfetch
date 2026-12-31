//! Attempt settlement, retirement, and per-domain proxy-tier escalation
//! transitions for [`SessionPool`] (ADRs 0006, 0021, 0035, 0056 and 0128).

use std::time::SystemTime;

use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::session_pool::{ProxyTier, ServingSession};

use super::{Effect, SessionKey, SessionPool, id, key};
use crate::escalation::{
    DomainEscalation, DrawDecision, Ladder, SettleCause, SettleOutcome, State, decide_draw,
    decide_settle,
};
use crate::labels::PoolKey;
use crate::settings::{Growth, PoolSettings};
use crate::store::StoredTier;

/// Why a Session was retired, as run state keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Retirement {
    /// An attach withdrew this Session from automatic assignment (ADR 0017).
    Lent,
    /// Its error score reached `max_error_score`.
    ErrorScore,
    /// It served `max_uses` requests.
    MaxUses,
    /// It reached `max_age`.
    MaxAge,
    /// A block moved its domain up a proxy tier.
    Escalated,
    /// A block that moves its domain to the browser tier, such as a
    /// Challenge, or a refusal of its transport its Label's comparison
    /// answers.
    Blocked,
    /// It made room for a Session at another proxy tier, or of the other
    /// client.
    PoolFull,
    /// Its login was lost and not recovered (`logged_out`, ADR 0006).
    LoggedOut,
}

impl Retirement {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Lent => "lent",
            Self::ErrorScore => "error_score",
            Self::MaxUses => "max_uses",
            Self::MaxAge => "max_age",
            Self::Escalated => "escalated",
            Self::Blocked => "blocked",
            Self::PoolFull => "pool_full",
            Self::LoggedOut => "logged_out",
        }
    }
}

impl SessionPool {
    /// The pools, climbing `ladder` on a 401, 403 or 429 without a
    /// challenge page (ADR 0021; spec #600).
    #[must_use]
    pub fn with_ladder(self, ladder: Ladder) -> Self {
        Self { ladder, ..self }
    }

    /// The escalation lifecycle state of `domain_key`.
    #[must_use]
    pub fn escalation_state(&self, domain_key: &str) -> State {
        self.tiers
            .get(domain_key)
            .map_or(State::Base, |stored| stored.state)
    }

    /// Learns that a Challenge met on a tier short of the browser moved a
    /// request of `domain_key` to the browser tier ([`crate::escalation`]):
    /// the domain's later requests start there
    /// under `fetch.tier: auto`, and a resumed crawl keeps it.
    pub fn moved_to_browser(&mut self, domain_key: &str) {
        self.move_to_browser(domain_key);
    }

    /// Whether a Challenge moved `domain_key` to the browser tier, where
    /// its requests are served under `fetch.tier: auto` (ADR 0021).
    pub fn browser(&self, domain_key: &str) -> bool {
        self.tiers
            .get(domain_key)
            .is_some_and(|stored| stored.browser)
    }

    /// Scores `session` on how its attempt on `domain_key` ended at `now`,
    /// retiring it as the ending says; a block that escalates moves the
    /// domain up one kind in its configured [`Ladder`] when the Session was
    /// still open, or ignores a late block on an already-retired Session
    /// (ADR 0128). If this attempt was an active periodic trial on the
    /// cheaper kind, `Success` steps the domain down (`TrialPassed`) and a
    /// block keeps it escalated and schedules the next trial
    /// (`TrialBlocked`). The attempt no longer holds the Session.
    pub fn settle(
        &mut self,
        session: &ServingSession,
        domain_key: &str,
        effect: Effect,
        settings: &PoolSettings,
        now: SystemTime,
    ) -> SettleOutcome {
        let session_key = key(&session.id);
        let (pool, position) = (&session_key.0, session_key.1);
        let exempt = self
            .pools
            .get(pool)
            .and_then(|sessions| sessions.open.get(&position))
            .is_some_and(|open| self.is_exempt_session(pool, open.stored.sends_from));
        if exempt {
            self.released(&session_key);
            return SettleOutcome::Unchanged;
        }
        let was_trial = self
            .trial_sessions
            .get(domain_key)
            .is_some_and(|trial_key| trial_key == &session_key);
        if was_trial {
            self.trial_sessions.remove(domain_key);
        }
        let already_retired_by_block = self
            .retiring
            .get(&session_key)
            .is_some_and(|row| row.retired_because == Some(Retirement::Escalated.as_str()));
        let settle_cause = settle_cause_of(&effect, session.proxy_tier, already_retired_by_block);
        let decision = decide_settle(
            self.domain_escalation(domain_key),
            settle_cause,
            was_trial,
            &self.ladder,
            settings.trial_interval,
            now,
        );
        self.apply_domain_escalation(domain_key, decision.next);
        let outcome = decision.outcome;
        let retirement = match effect {
            Effect::Neutral | Effect::WallRefetchRefused => None,
            Effect::Success => {
                if let Some(open) = self.open_mut(pool, position) {
                    open.stored.error_score = (open.stored.error_score - 0.5).max(0.0);
                    let stored = open.stored.clone();
                    self.changed_sessions.insert(session_key.clone(), stored);
                }
                None
            }
            Effect::PageCheckFailed => self
                .scored_down(pool, position, settings)
                .then_some(Retirement::ErrorScore),
            Effect::LoggedOut => Some(Retirement::LoggedOut),
            Effect::TransportRefused => {
                self.scored_down(pool, position, settings);
                Some(Retirement::Blocked)
            }
            Effect::Blocked(cause) => match cause {
                BlockCause::RateLimit | BlockCause::IpBlock => {
                    if already_retired_by_block && !was_trial {
                        // A late block from a Session already retired by a
                        // block for this domain (spec #600's
                        // `block_on_retired_session`): state does not
                        // change again, though its local-address block is
                        // still recorded.
                        self.blocked_on(pool, position, domain_key);
                        None
                    } else {
                        self.scored_down(pool, position, settings);
                        decision.retire_session.then_some(Retirement::Escalated)
                    }
                }
                BlockCause::Challenge | BlockCause::Captcha => {
                    self.scored_down(pool, position, settings);
                    self.move_to_browser(domain_key);
                    Some(Retirement::Blocked)
                }
                BlockCause::PaymentRequired | BlockCause::ConsentRequired | BlockCause::Decoy => {
                    None
                }
                // A cause this engine does not know says nothing of the
                // Session: its classification never gives one.
                _ => None,
            },
        };
        if let Some(retirement) = retirement {
            if matches!(retirement, Retirement::Escalated | Retirement::Blocked) {
                self.blocked_on(pool, position, domain_key);
                // Escalation by new Session (ADR 0021): the domain's next
                // draw opens one whatever the growth rule says.
                if settings.growth == Growth::OnDemand {
                    self.owed.insert(domain_key.to_owned());
                }
            }
            self.retire(pool, position, retirement);
        }
        self.released(&session_key);
        outcome
    }

    pub(super) fn domain_escalation(&self, domain_key: &str) -> DomainEscalation {
        DomainEscalation {
            tier: self.tier_of(domain_key),
            state: self.escalation_state(domain_key),
            next_trial_at: self.next_trial_at.get(domain_key).copied(),
        }
    }

    pub(super) fn draw_decision(
        &self,
        domain_key: &str,
        settings: &PoolSettings,
        now: SystemTime,
    ) -> DrawDecision {
        decide_draw(
            self.domain_escalation(domain_key),
            &self.ladder,
            settings.trial_interval,
            now,
        )
    }

    pub(super) fn commit_draw_decision(
        &mut self,
        domain_key: &str,
        decision: DrawDecision,
        session_key: SessionKey,
    ) {
        self.apply_domain_escalation(domain_key, decision.next);
        if decision.started_trial {
            self.trial_sessions
                .insert(domain_key.to_owned(), session_key);
        }
    }

    fn apply_domain_escalation(&mut self, domain_key: &str, next: DomainEscalation) {
        match next.next_trial_at {
            Some(due) => {
                self.next_trial_at.insert(domain_key.to_owned(), due);
            }
            None => {
                self.next_trial_at.remove(domain_key);
            }
        }
        if let Some(stored) = self.tiers.get_mut(domain_key) {
            if stored.proxy_tier != next.tier || stored.state != next.state {
                stored.proxy_tier = next.tier;
                stored.state = next.state;
                self.changed_tiers.insert(domain_key.to_owned(), *stored);
            }
        } else if next.tier != self.ladder.base_tier() || next.state != State::Base {
            let stored = StoredTier {
                proxy_tier: next.tier,
                browser: false,
                state: next.state,
            };
            self.tiers.insert(domain_key.to_owned(), stored);
            self.changed_tiers.insert(domain_key.to_owned(), stored);
        }
    }

    /// One attempt fewer holds `session_key`; a retired one no attempt holds
    /// becomes closable.
    fn released(&mut self, session_key: &SessionKey) {
        let left = match self.serving.get_mut(session_key) {
            Some(count) => {
                *count = count.saturating_sub(1);
                *count
            }
            None => 0,
        };
        if left == 0 {
            self.serving.remove(session_key);
            if self.retiring.remove(session_key).is_some() {
                self.closable.push(id(&session_key.0, session_key.1));
            }
        }
    }

    /// Adds 1 to the error score of the Session at `position` of `pool`,
    /// if open, and answers whether it reached `max_error_score`.
    fn scored_down(&mut self, pool: &PoolKey, position: u64, settings: &PoolSettings) -> bool {
        let Some(open) = self.open_mut(pool, position) else {
            return false;
        };
        open.stored.error_score += 1.0;
        let stored = open.stored.clone();
        #[expect(
            clippy::cast_precision_loss,
            reason = "a maximum error score is a small whole number"
        )]
        let maximum = settings.max_error_score as f64;
        let reached = stored.error_score >= maximum;
        self.changed_sessions
            .insert((pool.clone(), position), stored);
        reached
    }

    /// Moves `domain_key` to the browser tier.
    fn move_to_browser(&mut self, domain_key: &str) {
        let base = self.ladder.base_tier();
        let stored = self
            .tiers
            .entry(domain_key.to_owned())
            .or_insert_with(|| StoredTier {
                proxy_tier: base,
                browser: false,
                state: State::Base,
            });
        if !stored.browser {
            stored.browser = true;
            self.changed_tiers.insert(domain_key.to_owned(), *stored);
        }
    }

    pub(super) fn tier_of(&self, domain_key: &str) -> ProxyTier {
        match self.tiers.get(domain_key) {
            Some(stored) => self.ladder.clamp(stored.proxy_tier),
            None => self.ladder.base_tier(),
        }
    }

    /// Retires each open Session of `pool` past its uses or its age at
    /// `now`.
    pub(super) fn retire_spent(
        &mut self,
        pool: &PoolKey,
        settings: &PoolSettings,
        now: SystemTime,
    ) {
        let Some(sessions) = self.pools.get(pool) else {
            return;
        };
        let spent: Vec<(u64, Retirement)> = sessions
            .open
            .iter()
            .filter(|(_, open)| !self.is_exempt_session(pool, open.stored.sends_from))
            .filter_map(|(position, open)| {
                let age = now
                    .duration_since(open.stored.opened_at)
                    .unwrap_or_default();
                if open.stored.uses >= settings.max_uses {
                    Some((*position, Retirement::MaxUses))
                } else if age >= settings.max_age {
                    Some((*position, Retirement::MaxAge))
                } else {
                    None
                }
            })
            .collect();
        for (position, retirement) in spent {
            self.retire(pool, position, retirement);
        }
    }

    /// Retires the open Session at `position` of `pool` for `retirement`;
    /// one already retired stays as it was. It is closable at once unless
    /// an attempt holds it.
    pub(super) fn retire(&mut self, pool: &PoolKey, position: u64, retirement: Retirement) {
        let is_exempt = self
            .pools
            .get(pool)
            .and_then(|sessions| sessions.open.get(&position))
            .is_some_and(|open| self.is_exempt_session(pool, open.stored.sends_from));
        if is_exempt {
            return;
        }
        let Some(mut open) = self
            .pools
            .get_mut(pool)
            .and_then(|sessions| sessions.open.remove(&position))
        else {
            return;
        };
        open.stored.retired_because = Some(retirement.as_str());
        let session_key = (pool.clone(), position);
        if self.serving.contains_key(&session_key) {
            self.retiring
                .insert(session_key.clone(), open.stored.clone());
        } else {
            self.closable.push(id(pool, position));
        }
        self.changed_sessions.insert(session_key, open.stored);
    }
}

/// Maps a Session's attempt [`Effect`] to the domain escalation [`SettleCause`].
fn settle_cause_of(
    effect: &Effect,
    session_tier: ProxyTier,
    retired_by_block: bool,
) -> SettleCause {
    match effect {
        Effect::Success => SettleCause::Success,
        Effect::Blocked(BlockCause::RateLimit | BlockCause::IpBlock) => {
            SettleCause::BlockWithoutChallenge {
                session_tier,
                retired_by_block,
            }
        }
        Effect::Blocked(
            BlockCause::PaymentRequired | BlockCause::ConsentRequired | BlockCause::Decoy,
        )
        | Effect::WallRefetchRefused => SettleCause::StoppingCause,
        Effect::Blocked(BlockCause::Challenge | BlockCause::Captcha) => SettleCause::Challenge,
        Effect::Neutral
        | Effect::PageCheckFailed
        | Effect::LoggedOut
        | Effect::TransportRefused
        | Effect::Blocked(_) => SettleCause::Other,
    }
}
