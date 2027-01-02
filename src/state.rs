//! The run state machine.
//!
//! [`transition`] is a pure function: it never touches clocks, processes or
//! files. Time arrives inside events and every side effect leaves as an
//! [`Effect`] value for the runner to execute.
//!
//! A run is a loop of turns. The agent works until its turn ends, awrap
//! checks the candidate against the gates, and on failure sends the gate
//! output back into the same session for another turn.

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;

use crate::gate::GateResult;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Sig {
    Int,
    Term,
    Hup,
}

impl Sig {
    pub fn name(self) -> &'static str {
        match self {
            Sig::Int => "SIGINT",
            Sig::Term => "SIGTERM",
            Sig::Hup => "SIGHUP",
        }
    }
}

/// Why a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StopCause {
    Accepted,
    Skipped,
    ValidationError,
    AttemptsExhausted,
    NoOutput { harness_exit_code: Option<i32> },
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
            StopCause::NoOutput { .. } => 4,
            StopCause::HardTimeout => 124,
            StopCause::Signal { signal: Sig::Hup } => 129,
            StopCause::Signal { signal: Sig::Int } => 130,
            StopCause::Signal { signal: Sig::Term } => 143,
        }
    }

    pub fn describe(self) -> String {
        match self {
            StopCause::Accepted => "accepted".into(),
            StopCause::Skipped => "skipped".into(),
            StopCause::ValidationError => "validation error".into(),
            StopCause::AttemptsExhausted => "attempts exhausted".into(),
            StopCause::NoOutput {
                harness_exit_code: Some(code),
            } => format!("no accepted output (harness exited with code {code})"),
            StopCause::NoOutput {
                harness_exit_code: None,
            } => "no accepted output".into(),
            StopCause::HardTimeout => "hard timeout".into(),
            StopCause::Signal { signal } => format!("interrupted by {}", signal.name()),
            StopCause::ExecError => "execution error".into(),
        }
    }
}

/// What the harness can do besides running one turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// A new prompt can be sent into the same session after a turn ends.
    pub continuable: bool,
    /// A message can be injected into a running turn.
    pub steerable: bool,
}

/// Ways the harness phase can fail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    AttemptsExhausted,
    NoOutput { harness_exit_code: Option<i32> },
    HardTimeout,
    Signal(Sig),
    Exec(String),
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
            Termination::Failed(Failure::NoOutput { harness_exit_code }) => StopCause::NoOutput {
                harness_exit_code: *harness_exit_code,
            },
            Termination::Failed(Failure::HardTimeout) => StopCause::HardTimeout,
            Termination::Failed(Failure::Signal(signal)) => StopCause::Signal { signal: *signal },
            Termination::Failed(Failure::Exec(_)) => StopCause::ExecError,
        }
    }
}

/// Result of checking one turn's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// The turn left nothing to check (no output file, no changes). The
    /// message tells the agent what is missing.
    NoCandidate(String),
    /// Gates ran on a candidate, stopping at the first failure.
    Checked {
        candidate: PathBuf,
        gates: Vec<GateResult>,
    },
    /// awrap itself could not check the turn.
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptResult {
    Accepted,
    Rejected,
    NoCandidate,
}

/// One checked turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AttemptRecord {
    pub attempt: u32,
    pub elapsed_ms: u64,
    pub result: AttemptResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub gates: Vec<GateResult>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The agent finished a turn. `error` carries a harness-reported failure.
    TurnEnded {
        error: Option<String>,
    },
    /// The check of the current attempt finished.
    Checked {
        outcome: CheckOutcome,
        elapsed: Duration,
    },
    SoftTimeout,
    HarnessExited {
        code: Option<i32>,
    },
    HardTimeout,
    Signal(Sig),
    /// The harness broke its protocol or could not be driven.
    ProtocolFailed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Check the output of the turn that just ended as attempt `attempt`.
    Check { attempt: u32 },
    /// Start a new turn in the same session with this message.
    SendPrompt(String),
    /// Inject this message into the running turn.
    Steer(String),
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
    /// A turn is running.
    Working,
    /// The output of attempt `attempt` is being checked.
    Checking {
        attempt: u32,
        turn_error: Option<String>,
    },
    Stopped,
}

/// Soft budget progression. Makes "steered without reaching budget" unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoftBudgetState {
    Untriggered,
    Reached,
    Steered,
}

impl SoftBudgetState {
    pub fn reached(self) -> bool {
        !matches!(self, SoftBudgetState::Untriggered)
    }

    pub fn steered(self) -> bool {
        matches!(self, SoftBudgetState::Steered)
    }
}

pub const SOFT_BUDGET_STEER: &str = "[SOFT BUDGET] awrap's soft time budget is used up. Stop exploring, finish your best candidate now, and end your turn.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    caps: Caps,
    max_attempts: NonZeroU32,
    /// Tells the agent where its output goes; part of every repair message.
    retry_hint: String,
    phase: Phase,
    harness: HarnessState,
    attempts: Vec<AttemptRecord>,
    produced_candidate: bool,
    soft_budget: SoftBudgetState,
}

impl State {
    pub fn new(caps: Caps, max_attempts: NonZeroU32, retry_hint: impl Into<String>) -> Self {
        Self {
            caps,
            max_attempts,
            retry_hint: retry_hint.into(),
            phase: Phase::Working,
            harness: HarnessState::Running,
            attempts: Vec::new(),
            produced_candidate: false,
            soft_budget: SoftBudgetState::Untriggered,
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

    pub fn soft_budget(&self) -> SoftBudgetState {
        self.soft_budget
    }

    pub fn soft_budget_reached(&self) -> bool {
        self.soft_budget.reached()
    }

    pub fn soft_steer_sent(&self) -> bool {
        self.soft_budget.steered()
    }

    fn used(&self) -> u32 {
        u32::try_from(self.attempts.len()).unwrap_or(u32::MAX)
    }

    fn remaining(&self) -> u32 {
        self.max_attempts.get().saturating_sub(self.used())
    }

    fn stop(mut self, termination: Termination) -> (State, Vec<Effect>) {
        self.phase = Phase::Stopped;
        (self, vec![Effect::Stop(termination)])
    }

    fn begin_check(mut self, turn_error: Option<String>) -> (State, Vec<Effect>) {
        let attempt = self.used().saturating_add(1);
        self.phase = Phase::Checking {
            attempt,
            turn_error,
        };
        (self, vec![Effect::Check { attempt }])
    }

    fn failed_out(self) -> (State, Vec<Effect>) {
        let failure = if self.produced_candidate {
            Failure::AttemptsExhausted
        } else {
            Failure::NoOutput {
                harness_exit_code: self.harness_exit_code(),
            }
        };
        self.stop(Termination::Failed(failure))
    }

    fn record(
        &mut self,
        attempt: u32,
        turn_error: Option<String>,
        elapsed: Duration,
        outcome: &CheckOutcome,
    ) {
        let (result, message, gates) = match outcome {
            CheckOutcome::NoCandidate(message) => {
                (AttemptResult::NoCandidate, Some(message.clone()), vec![])
            }
            CheckOutcome::Checked { gates, .. } => {
                let result = if gates.iter().all(GateResult::passed) {
                    AttemptResult::Accepted
                } else {
                    AttemptResult::Rejected
                };
                (result, None, gates.clone())
            }
            CheckOutcome::Error(message) => {
                (AttemptResult::Rejected, Some(message.clone()), vec![])
            }
        };
        self.attempts.push(AttemptRecord {
            attempt,
            elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            result,
            turn_error,
            message,
            gates,
        });
    }

    fn evaluate(
        mut self,
        attempt: u32,
        turn_error: Option<String>,
        outcome: CheckOutcome,
        elapsed: Duration,
    ) -> (State, Vec<Effect>) {
        self.record(attempt, turn_error.clone(), elapsed, &outcome);
        let problem = match outcome {
            CheckOutcome::Error(message) => {
                return self.stop(Termination::Failed(Failure::Exec(message)));
            }
            CheckOutcome::Checked { candidate, gates } => {
                self.produced_candidate = true;
                match gates.into_iter().find(|g| !g.passed()) {
                    None => return self.stop(Termination::Accepted { candidate, attempt }),
                    Some(gate) => describe_gate_failure(&gate),
                }
            }
            CheckOutcome::NoCandidate(message) => {
                if let Some(err) = turn_error {
                    return self.stop(Termination::Failed(Failure::Exec(err)));
                }
                message
            }
        };
        let remaining = self.remaining();
        if remaining <= 1 && self.soft_budget == SoftBudgetState::Untriggered {
            self.soft_budget = SoftBudgetState::Reached;
        }
        let can_continue = self.caps.continuable && matches!(self.harness, HarnessState::Running);
        if remaining == 0 || !can_continue {
            return self.failed_out();
        }
        let feedback = repair_message(
            attempt,
            &problem,
            remaining,
            self.max_attempts.get(),
            &self.retry_hint,
            self.soft_budget.reached(),
        );
        self.phase = Phase::Working;
        (self, vec![Effect::SendPrompt(feedback)])
    }
}

fn describe_gate_failure(gate: &GateResult) -> String {
    let status = if gate.timed_out {
        "timed out".to_string()
    } else {
        match gate.exit_code {
            Some(code) => format!("failed with exit code {code}"),
            None => "failed to run".to_string(),
        }
    };
    let output = gate.output.trim_end();
    if output.is_empty() {
        format!("Gate `{}` {status} and printed nothing.", gate.name)
    } else {
        format!("Gate `{}` {status}. Output:\n{output}", gate.name)
    }
}

/// The message sent back to the agent after a failed attempt.
pub fn repair_message(
    attempt: u32,
    problem: &str,
    remaining: u32,
    max_attempts: u32,
    retry_hint: &str,
    soft_budget: bool,
) -> String {
    let mut message = format!(
        "awrap: attempt {attempt} was rejected.\n{problem}\n\nAttempts remaining: {remaining} of {max_attempts}. {retry_hint}"
    );
    if soft_budget {
        message.push_str(
            "\n[SOFT BUDGET] Time or attempts are nearly used up. Make the smallest fix that passes the gates and end your turn.",
        );
    }
    message
}

/// Advance the state machine by one event.
pub fn transition(state: State, event: Event) -> (State, Vec<Effect>) {
    if state.phase == Phase::Stopped {
        return (state, vec![]);
    }
    match event {
        Event::Signal(sig) => state.stop(Termination::Failed(Failure::Signal(sig))),
        Event::HardTimeout => state.stop(Termination::Failed(Failure::HardTimeout)),
        Event::ProtocolFailed(message) => state.stop(Termination::Failed(Failure::Exec(message))),
        Event::SoftTimeout => {
            let mut state = state;
            if state.soft_budget == SoftBudgetState::Untriggered {
                state.soft_budget = SoftBudgetState::Reached;
            }
            let steer = state.phase == Phase::Working
                && state.caps.steerable
                && state.harness == HarnessState::Running
                && state.soft_budget != SoftBudgetState::Steered;
            if steer {
                state.soft_budget = SoftBudgetState::Steered;
                (state, vec![Effect::Steer(SOFT_BUDGET_STEER.to_string())])
            } else {
                (state, vec![])
            }
        }
        Event::TurnEnded { error } => match state.phase {
            Phase::Working => state.begin_check(error),
            _ => (state, vec![]),
        },
        Event::HarnessExited { code } => {
            let mut state = state;
            state.harness = HarnessState::Exited { code };
            match state.phase {
                // A one-shot harness ends its only turn by exiting.
                Phase::Working if !state.caps.continuable => state.begin_check(None),
                Phase::Working => state.stop(Termination::Failed(Failure::NoOutput {
                    harness_exit_code: code,
                })),
                _ => (state, vec![]),
            }
        }
        Event::Checked { outcome, elapsed } => match state.phase {
            Phase::Checking {
                attempt,
                ref turn_error,
            } => {
                let turn_error = turn_error.clone();
                state.evaluate(attempt, turn_error, outcome, elapsed)
            }
            _ => (state, vec![]),
        },
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const RPC: Caps = Caps {
        continuable: true,
        steerable: true,
    };
    const ONE_SHOT: Caps = Caps {
        continuable: false,
        steerable: false,
    };

    fn state(caps: Caps, max: u32) -> State {
        State::new(caps, NonZeroU32::new(max).unwrap(), "Fix $AWRAP_OUT.")
    }

    fn gate(name: &str, code: i32) -> GateResult {
        GateResult {
            name: name.into(),
            exit_code: Some(code),
            timed_out: false,
            duration_ms: 1,
            output: format!("{name} output"),
        }
    }

    fn checked(code: i32) -> Event {
        Event::Checked {
            outcome: CheckOutcome::Checked {
                candidate: PathBuf::from("/c"),
                gates: vec![gate("ok", 0), gate("lint", code)],
            },
            elapsed: Duration::from_secs(1),
        }
    }

    fn turn() -> Event {
        Event::TurnEnded { error: None }
    }

    fn missing() -> Event {
        Event::Checked {
            outcome: CheckOutcome::NoCandidate("output file /o does not exist".into()),
            elapsed: Duration::from_secs(1),
        }
    }

    #[test]
    fn first_pass_accepts_without_soft_budget() {
        let s = state(RPC, 3);
        let (s, effects) = transition(s, turn());
        assert_eq!(effects, vec![Effect::Check { attempt: 1 }]);
        let (s, effects) = transition(s, checked(0));
        assert_eq!(
            effects,
            vec![Effect::Stop(Termination::Accepted {
                candidate: "/c".into(),
                attempt: 1
            })]
        );
        assert!(!s.soft_budget_reached());
        assert_eq!(s.attempts().len(), 1);
        assert_eq!(s.attempts()[0].result, AttemptResult::Accepted);
    }

    #[test]
    fn turn_error_without_candidate_stops_as_exec_error() {
        let s = state(RPC, 3);
        let (s, effects) = transition(
            s,
            Event::TurnEnded {
                error: Some("no model available".into()),
            },
        );
        assert_eq!(effects, vec![Effect::Check { attempt: 1 }]);
        let (s, effects) = transition(s, missing());
        assert_eq!(
            effects,
            vec![Effect::Stop(Termination::Failed(Failure::Exec(
                "no model available".into()
            )))]
        );
        assert_eq!(s.attempts().len(), 1);
        assert_eq!(
            s.attempts()[0].turn_error.as_deref(),
            Some("no model available")
        );
        assert_eq!(s.attempts()[0].result, AttemptResult::NoCandidate);
    }

    #[test]
    fn turn_error_with_candidate_still_runs_gates() {
        let s = state(RPC, 3);
        let (s, _) = transition(
            s,
            Event::TurnEnded {
                error: Some("529 overloaded".into()),
            },
        );
        let (s, effects) = transition(s, checked(0));
        assert!(matches!(
            effects.as_slice(),
            [Effect::Stop(Termination::Accepted { attempt: 1, .. })]
        ));
        assert_eq!(
            s.attempts()[0].turn_error.as_deref(),
            Some("529 overloaded")
        );
    }

    #[test]
    fn soft_budget_does_not_downgrade_steered() {
        let s = state(RPC, 1);
        let (s, effects) = transition(s, Event::SoftTimeout);
        assert_eq!(effects, vec![Effect::Steer(SOFT_BUDGET_STEER.into())]);
        assert_eq!(s.soft_budget(), SoftBudgetState::Steered);
        let (s, _) = transition(s, turn());
        let (s, _) = transition(s, checked(1));
        assert_eq!(s.soft_budget(), SoftBudgetState::Steered);
        assert!(s.soft_steer_sent());
    }

    #[test]
    fn rejection_sends_repair_prompt_then_accepts() {
        let s = state(RPC, 3);
        let (s, _) = transition(s, turn());
        let (s, effects) = transition(s, checked(2));
        let [Effect::SendPrompt(text)] = effects.as_slice() else {
            panic!("{effects:?}");
        };
        assert!(text.contains("attempt 1 was rejected"));
        assert!(text.contains("Gate `lint` failed with exit code 2"));
        assert!(text.contains("lint output"));
        assert!(text.contains("Attempts remaining: 2 of 3"));
        assert!(!text.contains("[SOFT BUDGET]"));
        let (s, effects) = transition(s, turn());
        assert_eq!(effects, vec![Effect::Check { attempt: 2 }]);
        let (s, effects) = transition(s, checked(0));
        assert!(matches!(
            effects.as_slice(),
            [Effect::Stop(Termination::Accepted { attempt: 2, .. })]
        ));
        assert!(!s.soft_budget_reached());
    }

    #[test]
    fn last_attempt_feedback_carries_soft_budget() {
        let s = state(RPC, 2);
        let (s, _) = transition(s, turn());
        let (s, effects) = transition(s, checked(1));
        let [Effect::SendPrompt(text)] = effects.as_slice() else {
            panic!("{effects:?}");
        };
        assert!(text.contains("[SOFT BUDGET]"));
        assert!(s.soft_budget_reached());
    }

    #[test]
    fn exhaustion_after_candidate_is_attempts_exhausted() {
        let s = state(RPC, 2);
        let (s, _) = transition(s, turn());
        let (s, _) = transition(s, checked(1));
        let (s, _) = transition(s, turn());
        let (s, effects) = transition(s, missing());
        assert_eq!(
            effects,
            vec![Effect::Stop(Termination::Failed(
                Failure::AttemptsExhausted
            ))]
        );
        assert_eq!(s.attempts()[1].result, AttemptResult::NoCandidate);
    }

    #[test]
    fn exhaustion_without_candidate_is_no_output() {
        let s = state(RPC, 2);
        let (s, _) = transition(s, turn());
        let (s, effects) = transition(s, missing());
        let [Effect::SendPrompt(text)] = effects.as_slice() else {
            panic!("{effects:?}");
        };
        assert!(text.contains("does not exist"));
        let (s, _) = transition(s, turn());
        let (_, effects) = transition(s, missing());
        assert_eq!(
            effects,
            vec![Effect::Stop(Termination::Failed(Failure::NoOutput {
                harness_exit_code: None
            }))]
        );
    }

    #[test]
    fn soft_timeout_steers_running_turn_once() {
        let s = state(RPC, 3);
        let (s, effects) = transition(s, Event::SoftTimeout);
        assert_eq!(effects, vec![Effect::Steer(SOFT_BUDGET_STEER.into())]);
        assert!(s.soft_budget_reached());
        assert!(s.soft_steer_sent());
        let (s, _) = transition(s, turn());
        let (s, effects) = transition(s, checked(1));
        let [Effect::SendPrompt(text)] = effects.as_slice() else {
            panic!("{effects:?}");
        };
        assert!(text.contains("[SOFT BUDGET]"));
        assert!(s.soft_budget_reached());
    }

    #[test]
    fn soft_timeout_while_checking_does_not_steer() {
        let s = state(RPC, 3);
        let (s, _) = transition(s, turn());
        let (s, effects) = transition(s, Event::SoftTimeout);
        assert!(effects.is_empty());
        assert!(s.soft_budget_reached());
        assert!(!s.soft_steer_sent());
    }

    #[test]
    fn soft_timeout_on_non_steerable_harness_only_flags() {
        let caps = Caps {
            continuable: true,
            steerable: false,
        };
        let (s, effects) = transition(state(caps, 3), Event::SoftTimeout);
        assert!(effects.is_empty());
        assert!(s.soft_budget_reached());
        assert!(!s.soft_steer_sent());
    }

    #[test]
    fn one_shot_exit_is_the_turn_end_and_cannot_retry() {
        let s = state(ONE_SHOT, 3);
        let (s, effects) = transition(s, Event::HarnessExited { code: Some(0) });
        assert_eq!(effects, vec![Effect::Check { attempt: 1 }]);
        let (_, effects) = transition(s, checked(1));
        assert_eq!(
            effects,
            vec![Effect::Stop(Termination::Failed(
                Failure::AttemptsExhausted
            ))]
        );

        let s = state(ONE_SHOT, 3);
        let (s, _) = transition(s, Event::HarnessExited { code: Some(5) });
        let (_, effects) = transition(s, missing());
        assert_eq!(
            effects,
            vec![Effect::Stop(Termination::Failed(Failure::NoOutput {
                harness_exit_code: Some(5)
            }))]
        );
    }

    #[test]
    fn rpc_harness_dying_mid_turn_is_no_output() {
        let (_, effects) = transition(state(RPC, 3), Event::HarnessExited { code: Some(1) });
        assert_eq!(
            effects,
            vec![Effect::Stop(Termination::Failed(Failure::NoOutput {
                harness_exit_code: Some(1)
            }))]
        );
    }

    #[test]
    fn rpc_harness_dying_during_check_still_accepts() {
        let s = state(RPC, 3);
        let (s, _) = transition(s, turn());
        let (s, effects) = transition(s, Event::HarnessExited { code: Some(0) });
        assert!(effects.is_empty());
        let (_, effects) = transition(s, checked(0));
        assert!(matches!(
            effects.as_slice(),
            [Effect::Stop(Termination::Accepted { .. })]
        ));
    }

    #[test]
    fn signals_and_timeouts_stop_from_any_phase() {
        let s = state(RPC, 3);
        let (s, _) = transition(s, turn());
        let (s, effects) = transition(s, Event::Signal(Sig::Term));
        assert_eq!(
            effects,
            vec![Effect::Stop(Termination::Failed(Failure::Signal(
                Sig::Term
            )))]
        );
        // Once stopped, nothing else happens.
        let (_, effects) = transition(s, checked(0));
        assert!(effects.is_empty());

        let (_, effects) = transition(state(RPC, 3), Event::HardTimeout);
        assert_eq!(
            effects,
            vec![Effect::Stop(Termination::Failed(Failure::HardTimeout))]
        );
    }

    #[test]
    fn stray_turn_end_while_checking_is_ignored() {
        let s = state(RPC, 3);
        let (s, _) = transition(s, turn());
        let (_, effects) = transition(s, turn());
        assert!(effects.is_empty());
    }

    #[test]
    fn exit_codes() {
        assert_eq!(StopCause::Accepted.exit_code(), 0);
        assert_eq!(StopCause::Skipped.exit_code(), 0);
        assert_eq!(StopCause::ExecError.exit_code(), 1);
        assert_eq!(StopCause::ValidationError.exit_code(), 2);
        assert_eq!(StopCause::AttemptsExhausted.exit_code(), 3);
        assert_eq!(
            StopCause::NoOutput {
                harness_exit_code: None
            }
            .exit_code(),
            4
        );
        assert_eq!(StopCause::HardTimeout.exit_code(), 124);
        assert_eq!(StopCause::Signal { signal: Sig::Hup }.exit_code(), 129);
        assert_eq!(StopCause::Signal { signal: Sig::Int }.exit_code(), 130);
        assert_eq!(StopCause::Signal { signal: Sig::Term }.exit_code(), 143);
    }
}
