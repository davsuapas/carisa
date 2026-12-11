//! Deterministic state machine of one agent loop.
//!
//! The workflow does not branch on activity results directly. It applies
//! events to this machine and executes the action the machine asks for. The
//! transition is a pure function `next(state, event) -> state`, so the table
//! is testable without Temporal and a replay always rebuilds the same state.
//!
//! # States
//!
//! ```text
//! Start -> StorePreamble -> CallLlm -> Stop
//! ```
//!
//! `Stop` is terminal for this phase: the workflow is single-shot. A later
//! phase will turn it into `Stop -> WaitingForInput` (a signal) without
//! rebuilding the machine.
//!
//! A completion turn is always final: the request does not advertise tools,
//! so a response that requests them fails the turn instead of adding a state.
//!
//! # Failure and limits
//!
//! Any activity failure or an invalid transition ends in
//! `Failed(AgentFailure)`. `CallLlm` runs a single
//! [`AgentLoopMachine::checkpoint`] hook before every attempt. The hook is a
//! no-op today and is the reserved place for workflow updates and stop
//! requests.
//!
//! [`AgentLoopMachine::max_turns`] is **reserved** for the conversation
//! and signal phase: without tools the loop always goes from `CallLlm` to
//! `Stop`, so a workflow consumes exactly one turn and the limit is
//! unreachable today. `FailureStage::IterationLimit` stays for that phase too.
//!
//! # Results are provider-neutral
//!
//! [`AgentResult`] contains only values defined by this crate, never tool
//! calls. The raw rig message remains in session storage and is referenced
//! through [`AgentResult::final_message_id`].

use std::mem;

use serde::{Deserialize, Serialize};

use crate::{
  agent::llm::{FinalMessage, LlmTurnInput, LlmTurnOutput, UsageSummary},
  identity::{AgentId, SessionId},
  session::MessageId,
};

/// Terminal status of one agent loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AgentStatus {
  /// The model answered and the loop finished normally.
  Stopped,
  /// The loop could not finish.
  Failed,
}

/// Stage that produced an agent failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FailureStage {
  /// Storing the agent preamble.
  Preamble,
  /// Calling the completion model.
  Llm,
  /// Exhausting the configured iteration limit.
  ///
  /// Reserved: the current loop consumes one turn and never reaches it.
  IterationLimit,
  /// An invalid transition inside the state machine.
  Machine,
}

/// Failure that ended an agent loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AgentFailure {
  /// Stage that failed.
  pub stage: FailureStage,
  /// Human-readable cause, without prompt or response content.
  pub cause: String,
  /// Activity attempts the resolved retry policy allowed.
  ///
  /// `None` for failures of the machine itself, which have no retry policy to
  /// exhaust. Old results without the field deserialize as `None`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub max_attempts: Option<u32>,
}

/// Result of one agent loop.
///
/// The raw assistant message stays in session storage; only its identifier and
/// a provider-neutral projection are returned. A result never carries tool
/// calls: the request does not advertise tools, so one in a response fails the
/// turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AgentResult {
  /// Terminal status.
  pub status: AgentStatus,
  /// Accumulated usage over every completion turn.
  pub usage: UsageSummary,
  /// Number of completion turns applied: 1 on success, 0 on failure.
  pub iterations: u32,
  /// Identifier of the last stored assistant message.
  pub final_message_id: Option<MessageId>,
  /// Projection of the final message; only set when the loop stopped.
  pub final_message: Option<FinalMessage>,
  /// Failure details; only set when the loop failed.
  pub failure: Option<AgentFailure>,
}

/// State of one agent loop.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum AgentState {
  /// Initial state, before the loop starts.
  Start,
  /// The preamble must be stored.
  StorePreamble,
  /// A completion turn must run.
  CallLlm,
  /// Terminal success.
  Stop,
  /// Terminal failure.
  Failed(AgentFailure),
}

impl AgentState {
  /// Short stable label used in transitions and traces.
  const fn name(&self) -> &'static str {
    match self {
      Self::Start => "start",
      Self::StorePreamble => "store_preamble",
      Self::CallLlm => "call_llm",
      Self::Stop => "stop",
      Self::Failed(_) => "failed",
    }
  }
}

/// Input of the pure transition function.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum AgentEvent {
  /// The loop started.
  Started,
  /// The preamble activity succeeded.
  PreambleStored,
  /// A completion turn returned.
  LlmDone(LlmTurnOutput),
  /// An activity or the machine failed.
  Failed(AgentFailure),
  /// The iteration limit was reached before a completion turn.
  IterationLimit {
    /// Configured limit.
    limit: u32,
  },
}

impl AgentEvent {
  /// Short stable label used in traces.
  const fn name(&self) -> &'static str {
    match self {
      Self::Started => "started",
      Self::PreambleStored => "preamble_stored",
      Self::LlmDone(_) => "llm_done",
      Self::Failed(_) => "failed",
      Self::IterationLimit { .. } => "iteration_limit",
    }
  }
}

/// One recorded state change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Transition {
  /// State before the event.
  pub(crate) from: &'static str,
  /// State after the event.
  pub(crate) to: &'static str,
  /// Completion turns applied so far.
  pub(crate) iteration: u32,
}

/// Computes the next state from `state` and `event`.
///
/// Terminal states ignore every event. An event the current state cannot
/// handle produces `Failed` with [`FailureStage::Machine`]; it never panics.
pub(super) fn next(state: AgentState, event: AgentEvent) -> AgentState {
  match state {
    AgentState::Stop => return AgentState::Stop,
    AgentState::Failed(failure) => return AgentState::Failed(failure),
    _ => {}
  }

  match (state, event) {
    (AgentState::Start, AgentEvent::Started) => AgentState::StorePreamble,
    (AgentState::StorePreamble, AgentEvent::PreambleStored) => {
      AgentState::CallLlm
    }
    (AgentState::CallLlm, AgentEvent::LlmDone(_)) => AgentState::Stop,
    (AgentState::CallLlm, AgentEvent::Failed(failure)) => {
      AgentState::Failed(failure)
    }
    (AgentState::CallLlm, AgentEvent::IterationLimit { limit }) => {
      AgentState::Failed(AgentFailure {
        stage: FailureStage::IterationLimit,
        cause: format!("iteration limit of {limit} reached"),
        max_attempts: None,
      })
    }
    (state, event) => AgentState::Failed(AgentFailure {
      stage: FailureStage::Machine,
      cause: format!(
        "invalid transition from `{}` on `{}`",
        state.name(),
        event.name()
      ),
      max_attempts: None,
    }),
  }
}

/// Action the workflow must execute for the current state.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum LoopAction {
  /// Apply `event` without running an activity.
  Transition(AgentEvent),
  /// Run the preamble activity.
  StorePreamble,
  /// Run one completion turn.
  CallLlm,
  /// Trace and return the terminal result.
  Finish(AgentResult),
}

/// Mutable machine state owned by the workflow.
#[derive(Debug)]
pub(super) struct AgentLoopMachine {
  state: AgentState,
  agent_id: AgentId,
  session_id: SessionId,
  run_id: String,
  turn: u32,
  iteration: u32,
  usage: UsageSummary,
  last_message_id: Option<MessageId>,
  last_final_message: Option<FinalMessage>,
  max_turns: u32,
  #[cfg(test)]
  checkpoint_calls: u32,
}

impl AgentLoopMachine {
  /// Builds the machine for one turn.
  pub(super) fn new(
    agent_id: AgentId,
    session_id: SessionId,
    run_id: String,
    turn: u32,
    max_turns: u32,
  ) -> Self {
    Self {
      state: AgentState::Start,
      agent_id,
      session_id,
      run_id,
      turn,
      iteration: 0,
      usage: UsageSummary::default(),
      last_message_id: None,
      last_final_message: None,
      max_turns,
      #[cfg(test)]
      checkpoint_calls: 0,
    }
  }

  /// Returns the agent identifier.
  pub(super) fn agent_id(&self) -> &str {
    &self.agent_id
  }

  /// Returns the session identifier.
  pub(super) fn session_id(&self) -> &str {
    &self.session_id
  }

  /// Returns the workflow run identifier.
  pub(super) fn run_id(&self) -> &str {
    &self.run_id
  }

  /// Returns the next action to execute.
  pub(super) fn next_action(&mut self) -> LoopAction {
    match &self.state {
      AgentState::Start => LoopAction::Transition(AgentEvent::Started),
      AgentState::StorePreamble => LoopAction::StorePreamble,
      AgentState::CallLlm => {
        if let Some(event) = self.checkpoint() {
          return LoopAction::Transition(event);
        }
        if self.iteration >= self.max_turns {
          return LoopAction::Transition(AgentEvent::IterationLimit {
            limit: self.max_turns,
          });
        }
        LoopAction::CallLlm
      }
      AgentState::Stop | AgentState::Failed(_) => {
        LoopAction::Finish(self.take_result())
      }
    }
  }

  /// Applies `event` and reports the transition it produced.
  pub(super) fn apply(&mut self, mut event: AgentEvent) -> Transition {
    if let AgentEvent::LlmDone(output) = &mut event {
      self.usage.add(&output.usage);
      if let Some(message_id) = output.message_id.take() {
        self.last_message_id = Some(message_id);
      }
      if let Some(final_message) = output.final_message.take() {
        self.last_final_message = Some(final_message);
      }
      self.iteration = self.iteration.saturating_add(1);
    }

    let from = mem::replace(&mut self.state, AgentState::Start);
    let from_name = from.name();
    self.state = next(from, event);

    Transition {
      from: from_name,
      to: self.state.name(),
      iteration: self.iteration,
    }
  }

  /// Takes the terminal result out of the machine.
  ///
  /// The state and the stored projections are moved, not cloned, because the
  /// workflow calls this once per execution. The final message is returned
  /// only when the state is `Stop`; on failure the projection is dropped even
  /// if a previous turn produced one.
  pub(super) fn take_result(&mut self) -> AgentResult {
    let state = mem::replace(&mut self.state, AgentState::Start);
    let (status, failure) = match state {
      AgentState::Stop => (AgentStatus::Stopped, None),
      AgentState::Failed(failure) => (AgentStatus::Failed, Some(failure)),
      other => (
        AgentStatus::Failed,
        Some(AgentFailure {
          stage: FailureStage::Machine,
          cause: format!("result requested in `{}` state", other.name()),
          max_attempts: None,
        }),
      ),
    };

    AgentResult {
      status,
      usage: self.usage,
      iterations: self.iteration,
      final_message_id: self.last_message_id.take(),
      final_message: if status == AgentStatus::Stopped {
        self.last_final_message.take()
      } else {
        None
      },
      failure,
    }
  }

  /// Single checkpoint between turns.
  ///
  /// It runs before every completion attempt. Today it is a no-op and
  /// deterministic; it is the reserved point for applying signal updates and
  /// stop requests.
  #[cfg_attr(
    not(test),
    expect(
      clippy::unused_self,
      clippy::needless_pass_by_ref_mut,
      reason = "the hook keeps its signature until signal updates and stop \
                requests are handled; the test-only counter disappears there"
    )
  )]
  const fn checkpoint(&mut self) -> Option<AgentEvent> {
    #[cfg(test)]
    {
      self.checkpoint_calls = self.checkpoint_calls.saturating_add(1);
    }
    None
  }

  /// Builds the deterministic input of the current completion turn.
  pub(super) fn turn_input(&self, message_id: MessageId) -> LlmTurnInput {
    LlmTurnInput::new(
      self.agent_id.clone(),
      self.session_id.clone(),
      self.run_id.clone(),
      self.turn,
      self.iteration,
      message_id,
    )
  }

  /// Correlation fields for traces from the workflow.
  pub(super) fn trace_context(&self) -> TraceContext<'_> {
    TraceContext {
      agent_id: &self.agent_id,
      session_id: &self.session_id,
      run_id: &self.run_id,
      turn: self.turn,
    }
  }
}

/// Correlation identifiers shared by workflow traces.
#[derive(Debug, Clone, Copy)]
pub(super) struct TraceContext<'a> {
  /// Agent identifier.
  pub(crate) agent_id: &'a str,
  /// Session identifier.
  pub(crate) session_id: &'a str,
  /// Workflow run identifier.
  pub(crate) run_id: &'a str,
  /// Turn number.
  pub(crate) turn: u32,
}

/// Traces one state transition.
pub(super) fn trace_transition(
  ctx: &TraceContext<'_>,
  transition: &Transition,
) {
  tracing::debug!(
    agent_id = ctx.agent_id,
    session_id = ctx.session_id,
    run_id = ctx.run_id,
    turn = ctx.turn,
    from = transition.from,
    to = transition.to,
    iteration = transition.iteration,
    "agent transition"
  );
}

/// Traces the successful end of the loop.
pub(super) fn trace_stop(ctx: &TraceContext<'_>, result: &AgentResult) {
  let final_message_len = result
    .final_message
    .as_ref()
    .map(|message| message.text.len());

  tracing::info!(
    agent_id = ctx.agent_id,
    session_id = ctx.session_id,
    run_id = ctx.run_id,
    turn = ctx.turn,
    iterations = result.iterations,
    final_message_id = ?result.final_message_id,
    final_message_len = ?final_message_len,
    "agent loop stopped"
  );
}

/// Traces the failed end of the loop.
pub(super) fn trace_failure(ctx: &TraceContext<'_>, failure: &AgentFailure) {
  tracing::error!(
    agent_id = ctx.agent_id,
    session_id = ctx.session_id,
    run_id = ctx.run_id,
    turn = ctx.turn,
    stage = ?failure.stage,
    cause = %failure.cause,
    max_attempts = ?failure.max_attempts,
    "agent loop failed"
  );
}

#[cfg(test)]
mod tests {
  use rstest::rstest;

  use super::*;

  fn failure(stage: FailureStage) -> AgentFailure {
    AgentFailure {
      stage,
      cause: "boom".to_owned(),
      max_attempts: Some(2),
    }
  }

  fn output() -> LlmTurnOutput {
    LlmTurnOutput {
      message_id: Some("01JGFJJZ00AAAAAAAAAAAAAAAA".to_owned()),
      ..LlmTurnOutput::default()
    }
  }

  fn stop_output() -> LlmTurnOutput {
    LlmTurnOutput {
      final_message: Some(FinalMessage {
        text: "answer".to_owned(),
        ..FinalMessage::default()
      }),
      ..output()
    }
  }

  #[rstest]
  #[case(AgentState::Start, AgentEvent::Started, "store_preamble")]
  #[case(AgentState::StorePreamble, AgentEvent::PreambleStored, "call_llm")]
  #[case(AgentState::CallLlm, AgentEvent::LlmDone(stop_output()), "stop")]
  #[case(
    AgentState::CallLlm,
    AgentEvent::Failed(failure(FailureStage::Llm)),
    "failed"
  )]
  #[case(
    AgentState::CallLlm,
    AgentEvent::IterationLimit { limit: 2 },
    "failed"
  )]
  fn next_covers_every_transition(
    #[case] state: AgentState,
    #[case] event: AgentEvent,
    #[case] expected: &str,
  ) {
    let next = next(state, event);

    assert_eq!(next.name(), expected);
  }

  #[test]
  fn invalid_transition_fails_with_the_machine_stage() {
    let next = next(AgentState::Start, AgentEvent::PreambleStored);

    match next {
      AgentState::Failed(failure) => {
        assert_eq!(failure.stage, FailureStage::Machine);
        assert!(failure.cause.contains("invalid transition"));
        assert_eq!(failure.max_attempts, None);
      }
      other => panic!("unexpected state: {other:?}"),
    }
  }

  #[test]
  fn terminal_states_ignore_events() {
    assert_eq!(
      next(AgentState::Stop, AgentEvent::Started),
      AgentState::Stop
    );
    let failure = failure(FailureStage::Llm);
    assert_eq!(
      next(AgentState::Failed(failure.clone()), AgentEvent::Started),
      AgentState::Failed(failure)
    );
  }

  fn machine() -> AgentLoopMachine {
    AgentLoopMachine::new(
      "agent".to_owned(),
      "session".to_owned(),
      "run".to_owned(),
      0,
      16,
    )
  }

  #[test]
  fn happy_path_reaches_stop_with_the_final_message() {
    let mut machine = machine();

    assert_eq!(
      machine.next_action(),
      LoopAction::Transition(AgentEvent::Started)
    );
    let transition = machine.apply(AgentEvent::Started);
    assert_eq!(transition.from, "start");
    assert_eq!(transition.to, "store_preamble");

    assert_eq!(machine.next_action(), LoopAction::StorePreamble);
    machine.apply(AgentEvent::PreambleStored);

    assert!(matches!(machine.next_action(), LoopAction::CallLlm));
    machine.apply(AgentEvent::LlmDone(stop_output()));

    let LoopAction::Finish(result) = machine.next_action() else {
      panic!("the machine must finish");
    };
    assert_eq!(result.status, AgentStatus::Stopped);
    assert_eq!(result.iterations, 1);
    assert_eq!(
      result.final_message_id.as_deref(),
      Some("01JGFJJZ00AAAAAAAAAAAAAAAA")
    );
    assert_eq!(
      result.final_message.map(|message| message.text),
      Some("answer".to_owned())
    );
    assert!(result.failure.is_none());
  }

  #[test]
  fn iteration_limit_fails_the_loop() {
    let mut machine = AgentLoopMachine::new(
      "agent".to_owned(),
      "session".to_owned(),
      "run".to_owned(),
      0,
      0,
    );
    machine.apply(AgentEvent::Started);
    machine.apply(AgentEvent::PreambleStored);

    assert_eq!(
      machine.next_action(),
      LoopAction::Transition(AgentEvent::IterationLimit { limit: 0 })
    );
    machine.apply(AgentEvent::IterationLimit { limit: 0 });
    let LoopAction::Finish(result) = machine.next_action() else {
      panic!("the machine must finish");
    };
    assert_eq!(result.status, AgentStatus::Failed);
    let failure = result.failure.expect("the loop failed");
    assert_eq!(failure.stage, FailureStage::IterationLimit);
    assert_eq!(failure.max_attempts, None);
  }

  #[test]
  fn checkpoint_runs_before_the_completion_call() {
    let mut machine = machine();
    machine.apply(AgentEvent::Started);
    machine.apply(AgentEvent::PreambleStored);
    assert!(matches!(machine.next_action(), LoopAction::CallLlm));
    assert_eq!(machine.checkpoint_calls, 1);

    machine.apply(AgentEvent::LlmDone(stop_output()));
    machine.next_action();
    assert_eq!(
      machine.checkpoint_calls, 1,
      "the terminal state runs no completion call"
    );
  }

  #[test]
  fn turn_input_uses_the_workflow_generated_message_id() {
    let input = machine().turn_input("01JGFJJZ00AAAAAAAAAAAAAAAA".to_owned());

    assert_eq!(input.message_id(), "01JGFJJZ00AAAAAAAAAAAAAAAA");
  }

  #[test]
  fn failed_result_has_no_final_message() {
    let mut machine = machine();
    machine.apply(AgentEvent::Started);
    machine.apply(AgentEvent::PreambleStored);
    machine.apply(AgentEvent::Failed(failure(FailureStage::Llm)));

    let result = machine.take_result();

    assert_eq!(result.status, AgentStatus::Failed);
    assert!(result.final_message.is_none());
    let failure = result.failure.expect("the loop failed");
    assert_eq!(failure.stage, FailureStage::Llm);
    assert_eq!(failure.max_attempts, Some(2));
  }

  #[test]
  fn usage_is_captured_from_the_turn() {
    let mut machine = machine();
    machine.apply(AgentEvent::Started);
    machine.apply(AgentEvent::PreambleStored);
    machine.apply(AgentEvent::LlmDone(LlmTurnOutput {
      usage: UsageSummary {
        input_tokens: Some(10),
        output_tokens: Some(2),
        ..UsageSummary::default()
      },
      ..stop_output()
    }));
    let result = machine.take_result();

    assert_eq!(result.usage.input_tokens, Some(10));
    assert_eq!(result.usage.output_tokens, Some(2));
    assert_eq!(result.iterations, 1);
  }

  #[test]
  fn agent_result_serializes_without_rig_types() {
    let mut machine = machine();
    machine.apply(AgentEvent::Started);
    machine.apply(AgentEvent::PreambleStored);
    machine.apply(AgentEvent::LlmDone(stop_output()));

    let result = machine.take_result();
    let json = serde_json::to_value(&result).expect("the result serializes");

    assert_eq!(json.get("status"), Some(&serde_json::json!("stopped")));
    assert_eq!(
      json
        .get("final_message")
        .and_then(|message| message.get("text")),
      Some(&serde_json::json!("answer"))
    );
    assert!(json.get("choice").is_none());
    assert!(json.get("origin").is_none());
    assert!(json.get("raw").is_none());
    assert!(json.get("stop").is_none());
    assert!(
      json
        .get("final_message")
        .and_then(|message| message.get("tool_calls"))
        .is_none()
    );
  }

  #[test]
  fn failure_serializes_max_attempts_and_old_results_default_to_none() {
    let mut machine = machine();
    machine.apply(AgentEvent::Started);
    machine.apply(AgentEvent::PreambleStored);
    machine.apply(AgentEvent::Failed(failure(FailureStage::Llm)));

    let result = machine.take_result();
    let json = serde_json::to_value(&result).expect("the result serializes");
    assert_eq!(
      json
        .get("failure")
        .and_then(|failure| failure.get("max_attempts")),
      Some(&serde_json::json!(2))
    );

    let old = serde_json::json!({
      "status": "failed",
      "usage": {},
      "iterations": 0,
      "final_message_id": null,
      "final_message": null,
      "failure": {
        "stage": "llm",
        "cause": "boom"
      }
    });
    let restored: AgentResult =
      serde_json::from_value(old).expect("old results deserialize");
    let failure = restored.failure.expect("the old result failed");
    assert_eq!(failure.max_attempts, None);
  }

  #[test]
  fn traces_carry_correlation_and_never_content() {
    // Arrange
    let (_guard, collector) = crate::agent::test_support::capture();
    let mut machine = machine();
    let started = machine.apply(AgentEvent::Started);
    machine.apply(AgentEvent::PreambleStored);
    machine.apply(AgentEvent::LlmDone(LlmTurnOutput {
      final_message: Some(FinalMessage {
        text: "SENSITIVE-ANSWER".to_owned(),
        ..FinalMessage::default()
      }),
      ..stop_output()
    }));

    // Act
    let result = machine.take_result();
    let ctx = machine.trace_context();
    trace_transition(&ctx, &started);
    trace_stop(&ctx, &result);
    let failure = failure(FailureStage::Llm);
    trace_failure(&ctx, &failure);

    // Assert
    let events = collector.events();
    let transition = events
      .iter()
      .find(|event| event.message == "agent transition")
      .expect("the transition is traced");
    assert_eq!(transition.field("from"), Some("start"));
    assert_eq!(transition.field("to"), Some("store_preamble"));
    assert_eq!(transition.field("iteration"), Some("0"));
    assert_eq!(transition.field("agent_id"), Some("agent"));
    assert_eq!(transition.field("session_id"), Some("session"));
    assert_eq!(transition.field("run_id"), Some("run"));
    assert_eq!(transition.field("turn"), Some("0"));

    let stop = events
      .iter()
      .find(|event| event.message == "agent loop stopped")
      .expect("the stop is traced");
    assert_eq!(
      stop.field("final_message_id"),
      Some("Some(\"01JGFJJZ00AAAAAAAAAAAAAAAA\")")
    );
    assert!(stop.field("final_message_len").is_some());

    let failed = events
      .iter()
      .find(|event| event.message == "agent loop failed")
      .expect("the failure is traced");
    assert_eq!(failed.field("stage"), Some("Llm"));
    assert_eq!(failed.field("cause"), Some("boom"));
    assert_eq!(failed.field("max_attempts"), Some("Some(2)"));

    assert!(!collector.contains_text("SENSITIVE-ANSWER"));
  }
}
