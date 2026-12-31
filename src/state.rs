//! The run state machine.
//!
//! [`transition`] is a pure function: it never touches clocks, processes or
//! files. Time arrives inside events (`elapsed` since the harness started)
//! and every side effect leaves as an [`Effect`] value for the runner to
//! execute.

use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;

use crate::config::{Budget, DeliveryMode};
use crate::gate::GateResult;
use crate::protocol::{BudgetStatus, Rejection, Response, RunPhase, Submission};

/// Identifies one client connection waiting for a reply.
pub type ConnId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Sig {
    Int,
    Term,
    Hup,
}

/// Why a run ended. Ordered by fact priority: an accepted submission wins
/// over anything that happens afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StopCause {
    Accepted,
    Skipped,
    ValidationError,
    AttemptsExhausted,
    NoSubmission { harness_exit_code: Option<i32> },
    HardTimeout,
    Signal { signal: Sig },
    ExecError,
}

impl StopCause {
    pub fn exit_code(self) -> i32 {
        match self {
            StopCause::Accepted | StopCause::Skipped => 0,
            StopCause::ExecError => 1,
            StopCause::ValidationError => 2,
            StopCause::AttemptsExhausted => 3,
            StopCause::NoSubmission { .. } => 4,
            StopCause::HardTimeout => 124,
            StopCause::Signal { signal: Sig::Hup } => 129,
            StopCause::Signal { signal: Sig::Int } => 130,
            StopCause::Signal { signal: Sig::Term } => 143,
        }
    }
}

/// Ways the harness phase can fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    AttemptsExhausted,
    NoSubmission { harness_exit_code: Option<i32> },
    HardTimeout,
    Signal(Sig),
}

/// The decision that ends the harness phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Termination {
    Accepted { candidate: PathBuf, attempt: u32 },
    Failed(Failure),
}

impl Termination {
    pub fn stop_cause(&self) -> StopCause {
        match self {
            Termination::Accepted { .. } => StopCause::Accepted,
            Termination::Failed(Failure::AttemptsExhausted) => StopCause::AttemptsExhausted,
            Termination::Failed(Failure::NoSubmission { harness_exit_code }) => {
                StopCause::NoSubmission {
                    harness_exit_code: *harness_exit_code,
                }
            }
            Termination::Failed(Failure::HardTimeout) => StopCause::HardTimeout,
            Termination::Failed(Failure::Signal(signal)) => StopCause::Signal { signal: *signal },
        }
    }
}

/// One gated submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AttemptRecord {
    pub attempt: u32,
    pub elapsed_ms: u64,
    pub accepted: bool,
    pub gates: Vec<GateResult>,
}

/// Result of preparing a candidate and running the gates on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// The submission could not be turned into a candidate; no attempt used.
    Invalid(String),
    /// Gates ran (stopping at the first failure).
    Checked {
        candidate: PathBuf,
        gates: Vec<GateResult>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Submit {
        conn: ConnId,
        submission: Submission,
    },
    Status {
        conn: ConnId,
        elapsed: Duration,
    },
    Checked {
        conn: ConnId,
        outcome: CheckOutcome,
        elapsed: Duration,
    },
    HarnessExited {
        code: Option<i32>,
    },
    AcceptGraceExpired,
    HardTimeout,
    Signal(Sig),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Reply {
        conn: ConnId,
        response: Response,
    },
    /// Prepare candidate number `seq` and run the gates on it.
    Check {
        conn: ConnId,
        seq: u32,
        submission: Submission,
    },
    /// Give the accepted harness the grace period to exit on its own.
    StartAcceptGrace,
    /// End the harness phase.
    Stop(Termination),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HarnessState {
    Running,
    Exited { code: Option<i32> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Working,
    Checking { conn: ConnId },
    Accepted { candidate: PathBuf, attempt: u32 },
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    mode: DeliveryMode,
    budget: Budget,
    phase: Phase,
    harness: HarnessState,
    attempts: Vec<AttemptRecord>,
    submissions: u32,
    /// Whether any reply so far told the agent the soft budget was used up.
    soft_budget_announced: bool,
}

impl State {
    pub fn new(mode: DeliveryMode, budget: Budget) -> Self {
        Self {
            mode,
            budget,
            phase: Phase::Working,
            harness: HarnessState::Running,
            attempts: Vec::new(),
            submissions: 0,
            soft_budget_announced: false,
        }
    }

    pub fn attempts(&self) -> &[AttemptRecord] {
        &self.attempts
    }

    pub fn harness_exit_code(&self) -> Option<i32> {
        match self.harness {
            HarnessState::Running => None,
            HarnessState::Exited { code } => code,
        }
    }

    fn attempts_used(&self) -> u32 {
        u32::try_from(self.attempts.len()).unwrap_or(u32::MAX)
    }

    fn attempts_remaining(&self) -> u32 {
        self.budget
            .max_attempts()
            .get()
            .saturating_sub(self.attempts_used())
    }

    /// Past the soft timeout, or the last attempt was rejected and at most
    /// one attempt is left.
    pub fn soft_budget_reached(&self, elapsed: Duration) -> bool {
        let last_rejected = self.attempts.last().is_some_and(|a| !a.accepted);
        self.budget.soft_timeout().is_some_and(|s| elapsed >= s)
            || (last_rejected && self.attempts_remaining() <= 1)
    }

    /// Whether the soft budget was reached during the run, for the trace. An
    /// accepted run is judged at the moment of acceptance.
    pub fn final_soft_budget_reached(&self, end: Duration) -> bool {
        if self.soft_budget_announced {
            return true;
        }
        match self.attempts.last() {
            Some(attempt) if attempt.accepted => self
                .budget
                .soft_timeout()
                .is_some_and(|s| Duration::from_millis(attempt.elapsed_ms) >= s),
            _ => self.soft_budget_reached(end),
        }
    }

    pub fn budget_status(&self, elapsed: Duration) -> BudgetStatus {
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        let soft = self.budget.soft_timeout();
        BudgetStatus {
            mode: self.mode.name().to_string(),
            phase: match self.phase {
                Phase::Working => RunPhase::Working,
                Phase::Checking { .. } => RunPhase::Checking,
                Phase::Accepted { .. } => RunPhase::Accepted,
                Phase::Stopped => RunPhase::Stopped,
            },
            elapsed_ms: ms(elapsed),
            soft_timeout_ms: soft.map(ms),
            soft_remaining_ms: soft.map(|s| ms(s.saturating_sub(elapsed))),
            hard_timeout_ms: ms(self.budget.hard_timeout()),
            hard_remaining_ms: ms(self.budget.hard_timeout().saturating_sub(elapsed)),
            attempts_used: self.attempts_used(),
            attempts_remaining: self.attempts_remaining(),
            max_attempts: self.budget.max_attempts().get(),
            soft_budget_reached: self.soft_budget_reached(elapsed),
        }
    }
}

fn stop(
    mut state: State,
    mut effects: Vec<Effect>,
    termination: Termination,
) -> (State, Vec<Effect>) {
    state.phase = Phase::Stopped;
    effects.push(Effect::Stop(termination));
    (state, effects)
}

/// Advance the run by one event.
pub fn transition(mut state: State, event: Event) -> (State, Vec<Effect>) {
    let phase = std::mem::replace(&mut state.phase, Phase::Stopped);
    match (phase, event) {
        (Phase::Stopped, Event::Submit { conn, .. } | Event::Status { conn, .. }) => (
            state,
            vec![Effect::Reply {
                conn,
                response: Response::Closed {
                    message: "the run is over".into(),
                },
            }],
        ),
        (Phase::Stopped, _) => (state, Vec::new()),

        (phase, Event::Status { conn, elapsed }) => {
            state.phase = phase;
            let status = state.budget_status(elapsed);
            state.soft_budget_announced |= status.soft_budget_reached;
            let response = Response::Status(status);
            (state, vec![Effect::Reply { conn, response }])
        }

        (Phase::Working, Event::Submit { conn, submission }) => {
            state.submissions = state.submissions.saturating_add(1);
            state.phase = Phase::Checking { conn };
            let seq = state.submissions;
            (
                state,
                vec![Effect::Check {
                    conn,
                    seq,
                    submission,
                }],
            )
        }
        (phase @ Phase::Checking { .. }, Event::Submit { conn, .. }) => {
            state.phase = phase;
            (
                state,
                vec![Effect::Reply {
                    conn,
                    response: Response::Invalid {
                        message: "another submission is still being checked".into(),
                    },
                }],
            )
        }
        (phase @ Phase::Accepted { .. }, Event::Submit { conn, .. }) => {
            state.phase = phase;
            (
                state,
                vec![Effect::Reply {
                    conn,
                    response: Response::Closed {
                        message: "a submission was already accepted".into(),
                    },
                }],
            )
        }

        (
            Phase::Checking { conn: pending },
            Event::Checked {
                conn,
                outcome,
                elapsed,
            },
        ) if pending == conn => match outcome {
            CheckOutcome::Invalid(message) => {
                let effects = vec![Effect::Reply {
                    conn,
                    response: Response::Invalid { message },
                }];
                match state.harness {
                    HarnessState::Exited { code } => stop(
                        state,
                        effects,
                        Termination::Failed(Failure::NoSubmission {
                            harness_exit_code: code,
                        }),
                    ),
                    HarnessState::Running => {
                        state.phase = Phase::Working;
                        (state, effects)
                    }
                }
            }
            CheckOutcome::Checked { candidate, gates } => {
                let attempt = state.attempts_used().saturating_add(1);
                let failed = gates.iter().find(|g| !g.passed()).cloned();
                state.attempts.push(AttemptRecord {
                    attempt,
                    elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                    accepted: failed.is_none(),
                    gates,
                });
                match failed {
                    None => {
                        let effects = vec![Effect::Reply {
                            conn,
                            response: Response::Accepted { attempt },
                        }];
                        match state.harness {
                            HarnessState::Exited { .. } => {
                                stop(state, effects, Termination::Accepted { candidate, attempt })
                            }
                            HarnessState::Running => {
                                state.phase = Phase::Accepted { candidate, attempt };
                                let mut effects = effects;
                                effects.push(Effect::StartAcceptGrace);
                                (state, effects)
                            }
                        }
                    }
                    Some(gate) => {
                        let attempts_remaining = state.attempts_remaining();
                        let soft_budget_reached = state.soft_budget_reached(elapsed);
                        state.soft_budget_announced |= soft_budget_reached;
                        let effects = vec![Effect::Reply {
                            conn,
                            response: Response::Rejected(Rejection {
                                attempt,
                                gate: gate.name,
                                exit_code: gate.exit_code,
                                timed_out: gate.timed_out,
                                output: gate.output,
                                attempts_remaining,
                                soft_budget_reached,
                            }),
                        }];
                        if attempts_remaining == 0 {
                            stop(
                                state,
                                effects,
                                Termination::Failed(Failure::AttemptsExhausted),
                            )
                        } else if let HarnessState::Exited { code } = state.harness {
                            stop(
                                state,
                                effects,
                                Termination::Failed(Failure::NoSubmission {
                                    harness_exit_code: code,
                                }),
                            )
                        } else {
                            state.phase = Phase::Working;
                            (state, effects)
                        }
                    }
                }
            }
        },
        (phase, Event::Checked { .. }) => {
            state.phase = phase;
            (state, Vec::new())
        }

        (Phase::Working, Event::HarnessExited { code }) => {
            state.harness = HarnessState::Exited { code };
            stop(
                state,
                Vec::new(),
                Termination::Failed(Failure::NoSubmission {
                    harness_exit_code: code,
                }),
            )
        }
        (phase @ Phase::Checking { .. }, Event::HarnessExited { code }) => {
            state.harness = HarnessState::Exited { code };
            state.phase = phase;
            (state, Vec::new())
        }
        (Phase::Accepted { candidate, attempt }, Event::HarnessExited { code }) => {
            state.harness = HarnessState::Exited { code };
            stop(
                state,
                Vec::new(),
                Termination::Accepted { candidate, attempt },
            )
        }

        (
            Phase::Accepted { candidate, attempt },
            Event::AcceptGraceExpired | Event::HardTimeout | Event::Signal(_),
        ) => stop(
            state,
            Vec::new(),
            Termination::Accepted { candidate, attempt },
        ),
        (phase, Event::AcceptGraceExpired) => {
            state.phase = phase;
            (state, Vec::new())
        }
        (Phase::Working | Phase::Checking { .. }, Event::HardTimeout) => {
            stop(state, Vec::new(), Termination::Failed(Failure::HardTimeout))
        }
        (Phase::Working | Phase::Checking { .. }, Event::Signal(sig)) => {
            stop(state, Vec::new(), Termination::Failed(Failure::Signal(sig)))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::config::Isolation;
    use std::num::NonZeroU32;

    const PATCH: DeliveryMode = DeliveryMode::Patch {
        isolation: Isolation::Worktree,
    };

    fn budget(max: u32, soft: Option<u64>) -> Budget {
        Budget::new(
            soft.map(Duration::from_secs),
            Duration::from_secs(100),
            NonZeroU32::new(max).unwrap(),
        )
        .unwrap()
    }

    fn gate(name: &str, exit_code: Option<i32>) -> GateResult {
        GateResult {
            name: name.into(),
            exit_code,
            timed_out: false,
            duration_ms: 1,
            output: format!("{name} output"),
        }
    }

    fn submit(conn: ConnId) -> Event {
        Event::Submit {
            conn,
            submission: Submission {
                content: Some("x".into()),
                ..Submission::default()
            },
        }
    }

    fn checked(conn: ConnId, seq: u32, gates: Vec<GateResult>, elapsed: u64) -> Event {
        Event::Checked {
            conn,
            outcome: CheckOutcome::Checked {
                candidate: PathBuf::from(format!("candidate-{seq}")),
                gates,
            },
            elapsed: Duration::from_secs(elapsed),
        }
    }

    fn run(state: State, events: Vec<Event>) -> (State, Vec<Effect>) {
        let mut all = Vec::new();
        let mut state = state;
        for event in events {
            let (next, effects) = transition(state, event);
            state = next;
            all.extend(effects);
        }
        (state, all)
    }

    fn stops(effects: &[Effect]) -> Vec<Termination> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::Stop(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn exit_codes() {
        assert_eq!(StopCause::Accepted.exit_code(), 0);
        assert_eq!(StopCause::Skipped.exit_code(), 0);
        assert_eq!(StopCause::ExecError.exit_code(), 1);
        assert_eq!(StopCause::ValidationError.exit_code(), 2);
        assert_eq!(StopCause::AttemptsExhausted.exit_code(), 3);
        assert_eq!(
            StopCause::NoSubmission {
                harness_exit_code: Some(0)
            }
            .exit_code(),
            4
        );
        assert_eq!(StopCause::HardTimeout.exit_code(), 124);
        assert_eq!(StopCause::Signal { signal: Sig::Int }.exit_code(), 130);
        assert_eq!(StopCause::Signal { signal: Sig::Term }.exit_code(), 143);
        assert_eq!(StopCause::Signal { signal: Sig::Hup }.exit_code(), 129);
    }

    #[test]
    fn submit_starts_check() {
        let (state, effects) = transition(
            State::new(DeliveryMode::Content, budget(3, None)),
            submit(7),
        );
        assert_eq!(
            effects,
            vec![Effect::Check {
                conn: 7,
                seq: 1,
                submission: Submission {
                    content: Some("x".into()),
                    ..Submission::default()
                }
            }]
        );
        assert_eq!(state.phase, Phase::Checking { conn: 7 });
    }

    #[test]
    fn accepted_then_harness_exit_stops_accepted() {
        let (state, effects) = run(
            State::new(DeliveryMode::Content, budget(3, None)),
            vec![submit(1), checked(1, 1, vec![gate("a", Some(0))], 1)],
        );
        assert!(effects.contains(&Effect::Reply {
            conn: 1,
            response: Response::Accepted { attempt: 1 }
        }));
        assert!(effects.contains(&Effect::StartAcceptGrace));
        assert!(stops(&effects).is_empty());
        let (state, effects) = transition(state, Event::HarnessExited { code: Some(1) });
        assert_eq!(
            stops(&effects),
            vec![Termination::Accepted {
                candidate: "candidate-1".into(),
                attempt: 1
            }]
        );
        assert_eq!(state.harness_exit_code(), Some(1));
        assert_eq!(state.attempts().len(), 1);
        assert!(state.attempts()[0].accepted);
    }

    #[test]
    fn accepted_wins_over_timeout_and_signal() {
        for late in [
            Event::HardTimeout,
            Event::Signal(Sig::Term),
            Event::AcceptGraceExpired,
        ] {
            let (_, effects) = run(
                State::new(DeliveryMode::Content, budget(3, None)),
                vec![submit(1), checked(1, 1, vec![], 1), late],
            );
            assert_eq!(
                stops(&effects),
                vec![Termination::Accepted {
                    candidate: "candidate-1".into(),
                    attempt: 1
                }]
            );
        }
    }

    #[test]
    fn rejection_then_retry_then_accept() {
        let (state, effects) = run(
            State::new(DeliveryMode::Content, budget(3, None)),
            vec![
                submit(1),
                checked(1, 1, vec![gate("a", Some(0)), gate("b", Some(2))], 1),
                submit(2),
                checked(2, 2, vec![gate("a", Some(0)), gate("b", Some(0))], 2),
            ],
        );
        let rejection = effects.iter().find_map(|e| match e {
            Effect::Reply {
                response: Response::Rejected(r),
                ..
            } => Some(r.clone()),
            _ => None,
        });
        let rejection = rejection.unwrap();
        assert_eq!(rejection.gate, "b");
        assert_eq!(rejection.exit_code, Some(2));
        assert_eq!(rejection.attempts_remaining, 2);
        assert!(!rejection.soft_budget_reached);
        assert!(effects.contains(&Effect::Check {
            conn: 2,
            seq: 2,
            submission: Submission {
                content: Some("x".into()),
                ..Submission::default()
            }
        }));
        assert_eq!(state.attempts().len(), 2);
        assert!(!state.attempts()[0].accepted);
        assert!(state.attempts()[1].accepted);
    }

    #[test]
    fn attempts_exhausted() {
        let (_, effects) = run(
            State::new(DeliveryMode::Content, budget(2, None)),
            vec![
                submit(1),
                checked(1, 1, vec![gate("a", Some(1))], 1),
                submit(2),
                checked(2, 2, vec![gate("a", Some(1))], 2),
            ],
        );
        assert_eq!(
            stops(&effects),
            vec![Termination::Failed(Failure::AttemptsExhausted)]
        );
        let last = effects.iter().rev().find_map(|e| match e {
            Effect::Reply {
                response: Response::Rejected(r),
                ..
            } => Some(r.clone()),
            _ => None,
        });
        assert_eq!(last.unwrap().attempts_remaining, 0);
    }

    #[test]
    fn harness_exit_without_submission() {
        let (_, effects) = transition(
            State::new(DeliveryMode::Content, budget(3, None)),
            Event::HarnessExited { code: Some(0) },
        );
        assert_eq!(
            stops(&effects),
            vec![Termination::Failed(Failure::NoSubmission {
                harness_exit_code: Some(0)
            })]
        );
    }

    #[test]
    fn harness_exit_during_check_waits_for_result() {
        let (state, effects) = run(
            State::new(DeliveryMode::Content, budget(3, None)),
            vec![submit(1), Event::HarnessExited { code: Some(0) }],
        );
        assert!(stops(&effects).is_empty());
        let (_, effects) = transition(state.clone(), checked(1, 1, vec![], 1));
        assert_eq!(
            stops(&effects),
            vec![Termination::Accepted {
                candidate: "candidate-1".into(),
                attempt: 1
            }]
        );
        let (_, effects) = transition(state, checked(1, 1, vec![gate("a", Some(1))], 1));
        assert_eq!(
            stops(&effects),
            vec![Termination::Failed(Failure::NoSubmission {
                harness_exit_code: Some(0)
            })]
        );
    }

    #[test]
    fn invalid_submission_uses_no_attempt() {
        let (state, effects) = run(
            State::new(DeliveryMode::Content, budget(3, None)),
            vec![
                submit(1),
                Event::Checked {
                    conn: 1,
                    outcome: CheckOutcome::Invalid("empty".into()),
                    elapsed: Duration::from_secs(1),
                },
            ],
        );
        assert!(effects.contains(&Effect::Reply {
            conn: 1,
            response: Response::Invalid {
                message: "empty".into()
            }
        }));
        assert!(state.attempts().is_empty());
        assert_eq!(state.phase, Phase::Working);
    }

    #[test]
    fn concurrent_submit_is_refused() {
        let (state, effects) = run(
            State::new(DeliveryMode::Content, budget(3, None)),
            vec![submit(1), submit(2)],
        );
        assert!(matches!(
            effects.last(),
            Some(Effect::Reply {
                conn: 2,
                response: Response::Invalid { .. }
            })
        ));
        assert_eq!(state.phase, Phase::Checking { conn: 1 });
        // A stale result for another connection changes nothing.
        let (state2, effects) = transition(state.clone(), checked(9, 1, vec![], 1));
        assert!(effects.is_empty());
        assert_eq!(state2, state);
    }

    #[test]
    fn timeout_and_signal_before_acceptance() {
        let (_, effects) = transition(
            State::new(DeliveryMode::Content, budget(3, None)),
            Event::HardTimeout,
        );
        assert_eq!(
            stops(&effects),
            vec![Termination::Failed(Failure::HardTimeout)]
        );
        let (_, effects) = run(
            State::new(DeliveryMode::Content, budget(3, None)),
            vec![submit(1), Event::Signal(Sig::Int)],
        );
        assert_eq!(
            stops(&effects),
            vec![Termination::Failed(Failure::Signal(Sig::Int))]
        );
    }

    #[test]
    fn stopped_state_closes_clients() {
        let (state, _) = transition(
            State::new(DeliveryMode::Content, budget(3, None)),
            Event::HardTimeout,
        );
        let (_, effects) = run(
            state,
            vec![
                submit(4),
                Event::Status {
                    conn: 5,
                    elapsed: Duration::ZERO,
                },
                Event::HardTimeout,
            ],
        );
        assert_eq!(effects.len(), 2);
        assert!(effects.iter().all(|e| matches!(
            e,
            Effect::Reply {
                response: Response::Closed { .. },
                ..
            }
        )));
    }

    #[test]
    fn soft_budget_by_time_and_attempts() {
        let state = State::new(DeliveryMode::Content, budget(5, Some(10)));
        assert!(!state.soft_budget_reached(Duration::from_secs(9)));
        assert!(state.soft_budget_reached(Duration::from_secs(10)));
        let (state, effects) = run(
            state,
            vec![submit(1), checked(1, 1, vec![gate("a", Some(1))], 11)],
        );
        let rejected = effects.iter().any(|e| {
            matches!(e, Effect::Reply { response: Response::Rejected(r), .. } if r.soft_budget_reached)
        });
        assert!(rejected);
        let status = state.budget_status(Duration::from_secs(11));
        assert!(status.soft_budget_reached);
        assert_eq!(status.attempts_used, 1);
        assert_eq!(status.attempts_remaining, 4);
        assert_eq!(status.soft_remaining_ms, Some(0));
        assert_eq!(status.hard_remaining_ms, 89_000);

        let state = State::new(DeliveryMode::Content, budget(2, None));
        assert!(!state.soft_budget_reached(Duration::ZERO));
        assert!(!state.final_soft_budget_reached(Duration::ZERO));
        let (state, _) = run(
            state,
            vec![submit(1), checked(1, 1, vec![gate("a", Some(1))], 1)],
        );
        assert!(state.soft_budget_reached(Duration::ZERO));
    }

    #[test]
    fn acceptance_does_not_mark_soft_budget() {
        // Rejected once, accepted on attempt 2 of 3 long before the soft timeout.
        let (state, effects) = run(
            State::new(DeliveryMode::Content, budget(3, Some(10))),
            vec![
                submit(1),
                checked(1, 1, vec![gate("a", Some(1))], 0),
                submit(2),
                checked(2, 2, vec![gate("a", Some(0))], 0),
            ],
        );
        assert!(effects.iter().all(|e| !matches!(
            e,
            Effect::Reply { response: Response::Rejected(r), .. } if r.soft_budget_reached
        )));
        assert!(!state.soft_budget_reached(Duration::from_secs(1)));
        assert!(!state.final_soft_budget_reached(Duration::from_secs(1)));
        // Judged at acceptance, not at the end of the run.
        assert!(!state.final_soft_budget_reached(Duration::from_secs(60)));
    }

    #[test]
    fn rejection_with_one_attempt_left_marks_soft_budget() {
        let (state, effects) = run(
            State::new(DeliveryMode::Content, budget(3, None)),
            vec![
                submit(1),
                checked(1, 1, vec![gate("a", Some(1))], 0),
                submit(2),
                checked(2, 2, vec![gate("a", Some(1))], 0),
                submit(3),
                checked(3, 3, vec![gate("a", Some(0))], 0),
            ],
        );
        let flags: Vec<bool> = effects
            .iter()
            .filter_map(|e| match e {
                Effect::Reply {
                    response: Response::Rejected(r),
                    ..
                } => Some(r.soft_budget_reached),
                _ => None,
            })
            .collect();
        assert_eq!(flags, [false, true]);
        assert!(state.final_soft_budget_reached(Duration::ZERO));
    }

    #[test]
    fn status_reports_phase() {
        let (state, effects) = run(
            State::new(PATCH, budget(3, None)),
            vec![
                submit(1),
                Event::Status {
                    conn: 2,
                    elapsed: Duration::from_secs(3),
                },
            ],
        );
        match &effects[1] {
            Effect::Reply {
                conn: 2,
                response: Response::Status(status),
            } => {
                assert_eq!(status.phase, RunPhase::Checking);
                assert_eq!(status.mode, "patch");
                assert_eq!(status.elapsed_ms, 3000);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(state.phase, Phase::Checking { conn: 1 });
    }
}
