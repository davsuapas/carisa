//! Deterministic state machine of one agent loop.
//!
//! The workflow does not branch on activity results directly. It applies
//! events to this machine and executes the action the machine asks for. The
//! transition is a pure function `next(state, event) -> state`, so the table
//! is testable without Temporal and a replay always rebuilds the same state.
//!
//! # Behavior
//!
//! ## States
//!
//! ```text
//! Start -> StorePreamble -> CallLlm -> Stop
//!                              |          ^
//!                              v          |
//!                       PendingBatch -> ExecuteBatch
//! ```
//!
//! A completion turn without tool calls stops the loop and returns its
//! message identifier. A turn with calls enters `PendingBatch`, where the
//! workflow resolves prechecks, classifies dynamic calls, and plans the batch.
//! `ExecuteBatch` runs the plan block by block and returns to `CallLlm` after
//! the last block; `Stop` is terminal until a later signal phase adds input
//! waiting without rebuilding the machine.
//!
//! ## State in memory and replay
//!
//! The machine holds two transient, derived fields while a tool turn is in
//! progress:
//!
//! - `pending_calls`: only `call_id`, name, and validity from the recorded
//!   `LlmDone` result. It is needed while the workflow resolves prechecks and
//!   awaits classification (`PrepareBatch`) and is cleared when `BatchPlanned`
//!   applies.
//! - `batch_plan`: the pure [`BatchPlan`] built from the frozen snapshot, the
//!   pending calls, and the recorded classification output. While
//!   `ExecuteBatch` runs, the plan's per-call states are updated after each
//!   block (`Completed` or `Omitted`), and the frozen failure policy is
//!   applied. The plan drives which block runs next and whether more blocks
//!   remain.
//!
//! Storing them is not persistence: they are part of the workflow instance's
//! in-memory state, not a separate field in Event History or storage. They are
//! needed because the workflow processes one action per loop iteration and
//! awaits activities between actions; local branch variables do not survive
//! that return. On replay Temporal re-executes the workflow from the start,
//! the recorded LLM and classification activity results arrive again, and the
//! same deterministic code rebuilds the same `pending_calls` and `batch_plan`.
//! They carry only references, names, validity, classes, states, and the
//! frozen policy; never arguments, results, text, or reasoning.
//!
//! The machine also keeps `iteration` across tool batches (the turn limit is
//! never reset by tools), the accumulated usage, and the last message
//! identifier returned when the loop stops.
//!
//! ## Results are provider-neutral
//!
//! The workflow returns the internal [`AgentLoopResult`], which carries only
//! status, usage, iterations, failure, and the identifier of the stored final
//! message. The public [`AgentResult`] replaces that identifier with the
//! projected message read from storage by the client result layer. Neither
//! value carries raw rig messages or tool calls.
//!
//! ## Failure
//!
//! Any activity failure or an invalid transition ends in
//! `Failed(AgentFailure)`. `CallLlm` runs a single
//! [`AgentLoopMachine::checkpoint`] hook before every attempt. The hook is a
//! no-op today and is the reserved place for applying workflow updates and
//! stop requests.
//!
//! # Limits
//!
//! ## Turn limit
//!
//! [`AgentLoopMachine::max_turns`] counts completion turns, not tool batches:
//! the counter is not reset when tools run, and reaching the limit before a
//! new completion call fails with `FailureStage::IterationLimit`.

use std::mem;

use serde::{Deserialize, Serialize};

use crate::{
  agent::llm::{FinalMessage, LlmTurnInput, LlmTurnOutput, UsageSummary},
  identity::{AgentId, SessionId},
  session::MessageId,
  tools::batch::{BatchCallResult, BatchPlan},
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
  /// Scheduling or finalizing tool calls.
  Tool,
  /// Exhausting the configured iteration limit.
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

/// Public result of one agent loop.
///
/// The raw assistant message stays in session storage. The client result layer
/// reads it by the internal identifier carried by the workflow result and
/// attaches only the provider-neutral [`FinalMessage`] projection. This type
/// never exposes that identifier.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AgentResult {
  /// Terminal status.
  pub status: AgentStatus,
  /// Accumulated usage over every completion turn.
  pub usage: UsageSummary,
  /// Number of completion turns applied so far.
  pub iterations: u32,
  /// Projection of the final message; only set when the loop stopped.
  pub final_message: Option<FinalMessage>,
  /// Failure details; only set when the loop failed.
  pub failure: Option<AgentFailure>,
}

/// Internal result returned by the workflow to its client-side result layer.
///
/// It carries the identifier of the stored final message instead of content,
/// so the Event History never grows with the response. The client layer reads
/// that message from session storage before building [`AgentResult`]. Old
/// histories used `final_message_id`; the alias keeps them readable, and the
/// removed `final_message` field is ignored during deserialization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[expect(
  unreachable_pub,
  reason = "the Temporal workflow macro requires a public return \
            interface type; machine is a private module and the type is not \
            re-exported"
)]
pub struct AgentLoopResult {
  /// Terminal status.
  pub(crate) status: AgentStatus,
  /// Accumulated usage over every completion turn.
  pub(crate) usage: UsageSummary,
  /// Number of completion turns applied so far.
  pub(crate) iterations: u32,
  /// Identifier of the stored final message, present when the loop stopped.
  #[serde(
    default,
    alias = "final_message_id",
    skip_serializing_if = "Option::is_none"
  )]
  pub(crate) message_id: Option<MessageId>,
  /// Failure details; only set when the loop failed.
  pub(crate) failure: Option<AgentFailure>,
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
  /// A completion turn requested tool calls that must be planned.
  PendingBatch,
  /// The planned tool batch is executing block by block.
  ExecuteBatch,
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
      Self::PendingBatch => "pending_batch",
      Self::ExecuteBatch => "execute_batch",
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
  /// The workflow planned the pending call batch.
  BatchPlanned(BatchPlan),
  /// The workflow completed one planned block of calls.
  BlockCompleted {
    /// Index of the completed block in the plan.
    block_index: usize,
    /// Terminal results of the calls in the block, in original call order.
    results: Vec<BatchCallResult>,
    /// Whether more blocks remain to execute.
    has_more_blocks: bool,
  },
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
      Self::BatchPlanned(_) => "batch_planned",
      Self::BlockCompleted { .. } => "block_completed",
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
pub(super) fn next(state: AgentState, event: &AgentEvent) -> AgentState {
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
    (AgentState::CallLlm, AgentEvent::LlmDone(output)) => {
      if output.calls.is_empty() {
        AgentState::Stop
      } else {
        AgentState::PendingBatch
      }
    }
    (
      AgentState::CallLlm | AgentState::PendingBatch | AgentState::ExecuteBatch,
      AgentEvent::Failed(failure),
    ) => AgentState::Failed(failure.clone()),
    (AgentState::PendingBatch, AgentEvent::BatchPlanned(_)) => {
      AgentState::ExecuteBatch
    }
    (
      AgentState::ExecuteBatch,
      AgentEvent::BlockCompleted {
        has_more_blocks: true,
        ..
      },
    ) => AgentState::ExecuteBatch,
    (
      AgentState::ExecuteBatch,
      AgentEvent::BlockCompleted {
        has_more_blocks: false,
        ..
      },
    ) => AgentState::CallLlm,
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
  /// Resolve snapshot prechecks, classify calls, and plan the pending batch.
  PrepareBatch,
  /// Execute one planned batch block in the workflow.
  ExecuteBlock {
    /// Index of the block in the current batch plan.
    block_index: usize,
  },
  /// Trace and return the terminal internal result.
  Finish(AgentLoopResult),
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
  max_turns: u32,
  pending_calls: Vec<crate::agent::llm::LlmToolCall>,
  batch_plan: Option<BatchPlan>,
  next_block: usize,
  #[cfg(test)]
  checkpoint_calls: u32,
}

impl AgentLoopMachine {
  /// Builds the machine for one workflow run.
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
      max_turns,
      pending_calls: Vec::new(),
      batch_plan: None,
      next_block: 0,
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

  /// Returns the calls of the completion turn waiting to be planned.
  pub(super) fn pending_calls(&self) -> &[crate::agent::llm::LlmToolCall] {
    &self.pending_calls
  }

  /// Returns the assistant message that requested the pending batch.
  pub(super) fn batch_message_id(&self) -> Option<&str> {
    self.last_message_id.as_deref()
  }

  /// Returns the planned batch currently being executed.
  pub(super) const fn batch_plan(&self) -> Option<&BatchPlan> {
    self.batch_plan.as_ref()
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
      AgentState::PendingBatch => LoopAction::PrepareBatch,
      AgentState::ExecuteBatch => LoopAction::ExecuteBlock {
        block_index: self.next_block,
      },
      AgentState::Stop | AgentState::Failed(_) => {
        LoopAction::Finish(self.take_result())
      }
    }
  }

  /// Applies `event` and reports the transition it produced.
  pub(super) fn apply(&mut self, event: AgentEvent) -> Transition {
    let from = mem::replace(&mut self.state, AgentState::Start);
    let from_name = from.name();
    let state = next(from, &event);

    match event {
      AgentEvent::LlmDone(mut output) => {
        self.usage.add(&output.usage);
        if let Some(message_id) = output.message_id.take() {
          self.last_message_id = Some(message_id);
        }
        self.iteration = self.iteration.saturating_add(1);
        self.pending_calls = output.calls;
        self.batch_plan = None;
        self.next_block = 0;
      }
      AgentEvent::BatchPlanned(plan) => {
        self.batch_plan = Some(plan);
        self.pending_calls.clear();
        self.next_block = 0;
      }
      AgentEvent::BlockCompleted {
        block_index,
        results,
        ..
      } => {
        if let Some(plan) = &mut self.batch_plan {
          plan.complete_block(block_index, &results);
        }
        self.next_block = block_index.saturating_add(1);
      }
      AgentEvent::Started
      | AgentEvent::PreambleStored
      | AgentEvent::Failed(_)
      | AgentEvent::IterationLimit { .. } => {}
    }

    self.state = state;

    Transition {
      from: from_name,
      to: self.state.name(),
      iteration: self.iteration,
    }
  }

  /// Takes the terminal internal result out of the machine.
  ///
  /// The state and identifier are moved, not cloned, because the workflow
  /// calls this once per execution. The message identifier is returned only
  /// when the state is `Stop`; on failure it is dropped even if a previous
  /// turn produced one.
  pub(super) fn take_result(&mut self) -> AgentLoopResult {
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

    AgentLoopResult {
      status,
      usage: self.usage,
      iterations: self.iteration,
      message_id: if status == AgentStatus::Stopped {
        self.last_message_id.take()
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
pub(super) fn trace_stop(ctx: &TraceContext<'_>, result: &AgentLoopResult) {
  tracing::info!(
    agent_id = ctx.agent_id,
    session_id = ctx.session_id,
    run_id = ctx.run_id,
    turn = ctx.turn,
    iterations = result.iterations,
    message_id = ?result.message_id,
    "agent loop stopped"
  );
}

/// Traces the failed end of the loop without its free-form cause.
///
/// The stage, attempt budget, and correlation identifiers are enough to
/// locate a failure; the human-readable cause may contain provider or tool
/// diagnostics and stays out of traces.
pub(super) fn trace_failure(ctx: &TraceContext<'_>, failure: &AgentFailure) {
  tracing::error!(
    agent_id = ctx.agent_id,
    session_id = ctx.session_id,
    run_id = ctx.run_id,
    turn = ctx.turn,
    stage = ?failure.stage,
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
    output()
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
    let next = next(state, &event);

    assert_eq!(next.name(), expected);
  }

  #[test]
  fn invalid_transition_fails_with_the_machine_stage() {
    let next = next(AgentState::Start, &AgentEvent::PreambleStored);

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
      next(AgentState::Stop, &AgentEvent::Started),
      AgentState::Stop
    );
    let failure = failure(FailureStage::Llm);
    assert_eq!(
      next(AgentState::Failed(failure.clone()), &AgentEvent::Started),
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
  fn happy_path_reaches_stop_with_the_message_id() {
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
      result.message_id.as_deref(),
      Some("01JGFJJZ00AAAAAAAAAAAAAAAA")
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
  fn failed_result_has_no_message_id() {
    let mut machine = machine();
    machine.apply(AgentEvent::Started);
    machine.apply(AgentEvent::PreambleStored);
    machine.apply(AgentEvent::Failed(failure(FailureStage::Llm)));

    let result = machine.take_result();

    assert_eq!(result.status, AgentStatus::Failed);
    assert!(result.message_id.is_none());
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
  fn internal_result_serializes_without_content() {
    let mut machine = machine();
    machine.apply(AgentEvent::Started);
    machine.apply(AgentEvent::PreambleStored);
    machine.apply(AgentEvent::LlmDone(stop_output()));

    let result = machine.take_result();
    let json = serde_json::to_value(&result).expect("the result serializes");

    assert_eq!(json.get("status"), Some(&serde_json::json!("stopped")));
    assert_eq!(
      json.get("message_id"),
      Some(&serde_json::json!("01JGFJJZ00AAAAAAAAAAAAAAAA"))
    );
    assert!(json.get("final_message").is_none());
    assert!(json.get("text").is_none());
    assert!(json.get("reasoning").is_none());
    assert!(json.get("choice").is_none());
    assert!(json.get("origin").is_none());
    assert!(json.get("raw").is_none());
    assert!(json.get("stop").is_none());
  }

  #[test]
  fn old_internal_result_reads_the_old_identifier_and_ignores_content() {
    let old = serde_json::json!({
      "status": "stopped",
      "usage": {
        "input_tokens": 7
      },
      "iterations": 1,
      "final_message_id": "01JGFJJZ00AAAAAAAAAAAAAAAA",
      "final_message": {
        "text": "old answer",
        "reasoning": "old thinking"
      },
      "failure": null
    });

    let restored: AgentLoopResult =
      serde_json::from_value(old).expect("old histories still deserialize");

    assert_eq!(restored.status, AgentStatus::Stopped);
    assert_eq!(restored.usage.input_tokens, Some(7));
    assert_eq!(
      restored.message_id.as_deref(),
      Some("01JGFJJZ00AAAAAAAAAAAAAAAA")
    );
    let json = serde_json::to_value(&restored).expect("result serializes");
    assert!(json.get("final_message_id").is_none());
    assert!(json.get("final_message").is_none());
  }

  #[test]
  fn public_result_does_not_expose_the_internal_message_id() {
    let result = AgentResult {
      status: AgentStatus::Stopped,
      usage: UsageSummary::default(),
      iterations: 1,
      final_message: Some(FinalMessage {
        text: "answer".to_owned(),
        reasoning: None,
      }),
      failure: None,
    };

    let json = serde_json::to_value(&result).expect("result serializes");
    assert!(json.get("final_message_id").is_none());
    assert!(json.get("message_id").is_none());
    assert!(json.get("final_message").is_some());
    assert!(!format!("{result:?}").contains("message_id"));
  }

  #[test]
  fn old_public_result_ignores_the_removed_identifier() {
    let old = serde_json::json!({
      "status": "stopped",
      "usage": {
        "input_tokens": 3
      },
      "iterations": 1,
      "final_message_id": "01JGFJJZ00AAAAAAAAAAAAAAAA",
      "final_message": {
        "text": "the answer",
        "reasoning": "thinking"
      },
      "failure": null
    });

    let restored: AgentResult =
      serde_json::from_value(old).expect("old public results deserialize");

    assert_eq!(restored.status, AgentStatus::Stopped);
    let message = restored
      .final_message
      .as_ref()
      .expect("the projection is kept");
    assert_eq!(message.text, "the answer");
    assert_eq!(message.reasoning.as_deref(), Some("thinking"));
    let json = serde_json::to_value(&restored).expect("result serializes");
    assert!(json.get("final_message_id").is_none());
    assert!(json.get("message_id").is_none());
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
    let restored: AgentLoopResult =
      serde_json::from_value(old).expect("old results deserialize");
    let failure = restored.failure.expect("the old result failed");
    assert_eq!(failure.max_attempts, None);
    assert!(restored.message_id.is_none());
  }

  #[test]
  fn traces_carry_correlation_and_never_content() {
    // Arrange
    let (_guard, collector) = crate::agent::test_support::capture();
    let mut machine = machine();
    let started = machine.apply(AgentEvent::Started);
    machine.apply(AgentEvent::PreambleStored);
    machine.apply(AgentEvent::LlmDone(stop_output()));

    // Act
    let result = machine.take_result();
    let ctx = machine.trace_context();
    trace_transition(&ctx, &started);
    trace_stop(&ctx, &result);
    let mut failure = failure(FailureStage::Llm);
    failure.cause = "SENSITIVE-CAUSE".to_owned();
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
      stop.field("message_id"),
      Some("Some(\"01JGFJJZ00AAAAAAAAAAAAAAAA\")")
    );
    assert!(stop.field("final_message_len").is_none());

    let failed = events
      .iter()
      .find(|event| event.message == "agent loop failed")
      .expect("the failure is traced");
    assert_eq!(failed.field("stage"), Some("Llm"));
    assert!(failed.field("cause").is_none());
    assert_eq!(failed.field("max_attempts"), Some("Some(2)"));

    assert!(!collector.contains_text("SENSITIVE-ANSWER"));
    assert!(!collector.contains_text("SENSITIVE-CAUSE"));
  }

  fn tool_call_output(id: &str) -> LlmTurnOutput {
    LlmTurnOutput {
      message_id: Some("01JGFJJZ00AAAAAAAAAAAAAAAA".to_owned()),
      calls: vec![crate::agent::llm::LlmToolCall {
        id: id.to_owned(),
        name: "search".to_owned(),
        valid: true,
      }],
      ..LlmTurnOutput::default()
    }
  }

  fn plan_with_two_blocks() -> BatchPlan {
    use crate::{
      ToolFailurePolicy,
      tools::{Concurrency, ToolKind, batch::BatchCall},
    };

    BatchPlan::new(
      vec![
        BatchCall::new(
          "call-a",
          "search",
          true,
          true,
          true,
          Some(ToolKind::Activity),
          Some(Concurrency::Safe),
        ),
        BatchCall::new(
          "call-b",
          "write",
          true,
          true,
          true,
          Some(ToolKind::Activity),
          Some(Concurrency::Unsafe),
        ),
      ],
      ToolFailurePolicy::Stop,
    )
  }

  #[test]
  fn tool_calls_pass_through_pending_batch_and_execute_blocks() {
    let mut machine = machine();
    machine.apply(AgentEvent::Started);
    machine.apply(AgentEvent::PreambleStored);

    assert!(matches!(machine.next_action(), LoopAction::CallLlm));
    machine.apply(AgentEvent::LlmDone(tool_call_output("call-a")));
    assert_eq!(machine.next_action(), LoopAction::PrepareBatch);
    assert_eq!(machine.pending_calls().len(), 1);
    assert_eq!(
      machine.pending_calls().first().map(|call| call.id.as_str()),
      Some("call-a")
    );

    let plan = plan_with_two_blocks();
    machine.apply(AgentEvent::BatchPlanned(plan));
    assert_eq!(
      machine.next_action(),
      LoopAction::ExecuteBlock { block_index: 0 }
    );

    machine.apply(AgentEvent::BlockCompleted {
      block_index: 0,
      results: vec![BatchCallResult::new(
        0,
        crate::tools::store::ToolResultStatus::Success,
      )],
      has_more_blocks: true,
    });
    assert_eq!(
      machine.next_action(),
      LoopAction::ExecuteBlock { block_index: 1 }
    );

    machine.apply(AgentEvent::BlockCompleted {
      block_index: 1,
      results: vec![BatchCallResult::new(
        1,
        crate::tools::store::ToolResultStatus::Error,
      )],
      has_more_blocks: false,
    });
    assert!(matches!(machine.next_action(), LoopAction::CallLlm));
    assert_eq!(machine.iteration, 1);
  }

  #[test]
  fn iteration_limit_counts_completion_turns_across_tool_batches() {
    let mut machine = AgentLoopMachine::new(
      "agent".to_owned(),
      "session".to_owned(),
      "run".to_owned(),
      0,
      2,
    );
    machine.apply(AgentEvent::Started);
    machine.apply(AgentEvent::PreambleStored);

    for _ in 0..2 {
      machine.apply(AgentEvent::LlmDone(tool_call_output("call-a")));
      machine.apply(AgentEvent::BatchPlanned(plan_with_two_blocks()));
      machine.apply(AgentEvent::BlockCompleted {
        block_index: 0,
        results: vec![BatchCallResult::new(
          0,
          crate::tools::store::ToolResultStatus::Success,
        )],
        has_more_blocks: true,
      });
      machine.apply(AgentEvent::BlockCompleted {
        block_index: 1,
        results: vec![BatchCallResult::new(
          1,
          crate::tools::store::ToolResultStatus::Success,
        )],
        has_more_blocks: false,
      });
    }

    assert_eq!(
      machine.next_action(),
      LoopAction::Transition(AgentEvent::IterationLimit { limit: 2 })
    );
    machine.apply(AgentEvent::IterationLimit { limit: 2 });
    let LoopAction::Finish(result) = machine.next_action() else {
      panic!("the iteration limit must finish the loop");
    };
    assert_eq!(result.status, AgentStatus::Failed);
    let failure = result.failure.expect("the loop failed");
    assert_eq!(failure.stage, FailureStage::IterationLimit);
    assert_eq!(machine.iteration, 2);
  }

  #[test]
  fn empty_tool_turn_stops_and_returns_the_message_id() {
    let mut machine = machine();
    machine.apply(AgentEvent::Started);
    machine.apply(AgentEvent::PreambleStored);
    machine.apply(AgentEvent::LlmDone(output()));

    let LoopAction::Finish(result) = machine.next_action() else {
      panic!("an empty tool turn must finish");
    };
    assert_eq!(result.status, AgentStatus::Stopped);
    assert_eq!(
      result.message_id.as_deref(),
      Some("01JGFJJZ00AAAAAAAAAAAAAAAA")
    );
  }

  #[test]
  fn failed_tool_batch_transitions_to_failed() {
    let mut machine = machine();
    machine.apply(AgentEvent::Started);
    machine.apply(AgentEvent::PreambleStored);
    machine.apply(AgentEvent::LlmDone(tool_call_output("call-a")));
    machine.apply(AgentEvent::Failed(failure(FailureStage::Machine)));

    assert_eq!(
      machine.next_action(),
      LoopAction::Finish(machine_result_failed())
    );
  }

  fn machine_result_failed() -> AgentLoopResult {
    AgentLoopResult {
      status: AgentStatus::Failed,
      usage: UsageSummary::default(),
      iterations: 1,
      message_id: None,
      failure: Some(failure(FailureStage::Machine)),
    }
  }

  #[rstest]
  #[case(AgentState::CallLlm, true, "pending_batch")]
  #[case(AgentState::CallLlm, false, "stop")]
  #[case(AgentState::PendingBatch, true, "execute_batch")]
  fn batch_transitions_are_explicit(
    #[case] state: AgentState,
    #[case] has_calls: bool,
    #[case] expected: &str,
  ) {
    let event = match (state.name(), has_calls) {
      ("pending_batch", _) => AgentEvent::BatchPlanned(plan_with_two_blocks()),
      ("call_llm", true) => AgentEvent::LlmDone(tool_call_output("call-a")),
      ("call_llm", false) => AgentEvent::LlmDone(output()),
      _ => unreachable!("test matrix covers only supported inputs"),
    };

    assert_eq!(next(state, &event).name(), expected);
  }
}
