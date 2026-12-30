//! Temporal workflow that runs one agent loop.
//!
//! The workflow is deterministic: it only forwards the values it received in
//! [`AgentLoopInput`] and executes activities. The loop itself is a state
//! machine ([`AgentLoopMachine`]) whose pure transition is applied to the
//! result of each activity. Message IDs and workflow emission positions share
//! one monotonic ULID cursor fed by Temporal's workflow time and random
//! generator; they never use wall-clock time or process randomness.
//! `agent_id`, `session_id`, the schedules, retry defaults, turn limit, stream
//! configuration, and publish settings were computed once by
//! [`AgentPlatform::run`] and are recorded in Event History.
//!
//! # Behavior
//!
//! ## Workflow emissions and system events
//!
//! A workflow-decided complete message is built here as an immutable
//! [`Envelope`](crate::stream::Envelope) with its replay-safe time, logical
//! position, and deterministic `event_id`. The workflow does not perform I/O,
//! does not hold a sink, and does not construct a sink-backed
//! [`Emitter`](crate::stream::Emitter): it decides the whole message and uses
//! the same monotonic ULID cursor as message identifiers for the emission
//! position. The publishing activity receives that decided envelope plus the
//! validated retry policy snapshot and resolved per-kind window; it only
//! applies the effective window, retries, and heartbeat against the worker
//! sink, and never serializes the body or calculates identity. A replay
//! reuses the recorded activity result and does not execute a completed
//! emission again. An `EmitError` becomes a non-retryable activity failure so
//! Temporal does not extend the window. System-event failures are logged with
//! correlation metadata and classification only, without the body, and the
//! loop continues; no concrete system events are defined.
//! See the emitter guide on [`Emitter`](crate::stream::Emitter) for
//! configuration, the effective window, heartbeat behavior, deterministic
//! identifiers, and errors; the workflow example there is compile-checked by
//! the workflow tests.
//!
//!
//! ## History contract
//!
//! The preamble activity stores the system message in its own partition. The
//! completion activity reads the active conversation partition and projects
//! tool results after their assistant message, so every request carries the
//! preamble once followed by the stored turns. A turn returns only the
//! identifier of its stored assistant message, usage, and call summaries; text
//! and reasoning stay in storage, which keeps the Event History small. The
//! workflow returns [`AgentLoopResult`], likewise carrying only the stored
//! identifier.
//!
//!
//! ## Tool batches and barriers
//!
//! Each completion turn with calls is one batch. The calls of a batch have
//! fixed arguments: no call consumes another call's result; all results are
//! visible only to the next completion turn, which the model cannot identify
//! as a batch.
//!
//! ## Preparing the batch
//!
//! ```text
//! call_llm result (message_id + call ids, names, validity)
//!   -> PendingBatch
//!   -> snapshot prechecks + one classify_tools activity for dynamic calls
//!   -> BatchPlan: parallel safe blocks and sequential barriers
//!   -> ExecuteBatch
//! ```
//!
//! Before executing anything the workflow resolves snapshot prechecks
//! (existence, enablement, validity), schedules one worker classification
//! activity only for valid enabled dynamic activity calls, and builds a pure
//! batch plan. Contiguous concurrency-safe activity calls share one parallel
//! block; unsafe activity tools and workflow tools are sequential barriers.
//! Unknown, disabled, invalid, or unclassifiable calls become immediate
//! precheck errors without splitting a surrounding parallel block.
//!
//! ## Concurrent execution and result recovery
//!
//! ```text
//! PreparedBlock (identities + tool version + ActivityOptions)
//!   |- Parallel block: temporalio_sdk::workflows::join_all(futures)
//!   |    each future: execute_tool | workflow tool | finalize_tool
//!   |- Barrier block: sequential await of one call
//!                 |
//!                 v
//!       statuses keyed by call_id, recomposed in original order
//!                 |
//!                 v
//!       BatchPlan::complete_block + effective failure policy
//!                 |
//!                 v
//!       CallLlm projects stored results from LogStorage in call order
//! ```
//!
//! Every future receives the frozen `ActivityOptions` of its tool from the run
//! snapshot and shares no mutable workflow state while awaiting. Parallel
//! members all complete even when one fails, and completion order never
//! changes the original call order. Barriers start only after the previous
//! block finishes. Only terminal statuses return to the workflow; arguments
//! and complete results stay in session storage. `execute_tool` checks the
//! deterministic result record before running, writes the idempotent start
//! marker, and appends the complete result; an exhausted or definitive failure
//! becomes a terminal result through finalization before the batch continues.
//! The next `call_llm` activity reads the complete results from storage and
//! projects them after the assistant message in call order, applying only the
//! model-facing truncation.
//!
//! Workflow tools run their pure deterministic decision inside the workflow
//! through the compiled dispatch and call only bounded projection and
//! materialization activities; arguments and complete results never enter
//! Event History. Inputs computed from an old snapshot are empty: those
//! histories keep the single-turn path and ignore any call summaries.
//!
//! ## Failure policy
//!
//! The user configures `ToolFailurePolicy` on the platform or on an agent.
//! An agent policy completely replaces the platform policy; without either,
//! the default is `continue`. The catalog resolves it once per agent and
//! freezes it in the run snapshot. The workflow never reads platform or agent
//! configuration during execution: the pure planner applies the frozen value
//! in `BatchPlan::complete_block`. Only a non-successful barrier activates
//! it; with `stop`, later calls are finalized as `omitted` without executing,
//! while a failed parallel member never activates the policy.
//!
//! ## Workflow state and replay
//!
//! Workflow fields are transient in-memory state reconstructed on replay; they
//! are not a separate durable record in Event History or storage. The loop
//! keeps `pending_calls` only between `LlmDone` and `BatchPlanned`, and
//! `batch_plan` while executing blocks, because each action returns to the
//! workflow loop and waits on activities. Both contain only small metadata and
//! states derived deterministically from the workflow input snapshot, the
//! recorded LLM turn, and the recorded classification result. A replay
//! re-executes the same code with the same recorded activity results and
//! rebuilds identical values; it never reloads arguments or results into
//! workflow state. See [`crate::agent::machine`] for the exact fields and
//! lifetimes.
//!
//!
//! ## Result resolution
//!
//! [`StartedAgentLoop::result`] waits for the internal workflow result outside
//! Temporal and outside any activity. When the loop stopped, it reads the
//! stored assistant message from the platform's shared session journal storage
//! and builds
//! the public [`AgentResult`] with the projected [`FinalMessage`] and without
//! the internal identifier. A missing or unreadable message is reported as
//! [`WorkflowError::FinalMessage`], never as an `AgentResult::Failed` and
//! never as an empty answer. This layer adds no commands or events to the
//! Event History.
//!
//! [`FinalMessage`]: crate::agent::FinalMessage
//!
//! ## Starting workflows
//!
//! The client can start one workflow per configured agent or select agent IDs
//! explicitly. Every workflow receives a newly generated session ID, but the
//! workflow identifier registered with Temporal is the agent ID. The session
//! ID is recorded only in the workflow input.
//! The client and worker may run in the same process or in separate
//! applications, but a [`crate::agent::Worker`] built from the same platform
//! must poll its task queue. Starting a workflow does not execute it in the
//! client.
//! The activity schedule is part of workflow input because Temporal records
//! scheduled commands in Event History. Activity business configuration,
//! agent runtimes, and log storage are reconstructed on the worker instead.
//! A start failure leaves any workflows already started running under
//! Temporal's lifecycle management.
//!
//! # Limits
//!
//! ## System-event publishing
//!
//! No concrete system events are defined yet. The internal system-event hook
//! that builds and publishes a workflow-decided envelope is only exercised by
//! tests, so the configured publishing schedule and heartbeat are validated
//! and carried in workflow input but no production transition uses them.

#![expect(
  unreachable_pub,
  clippy::future_not_send,
  clippy::needless_pass_by_ref_mut,
  clippy::result_large_err,
  reason = "the Temporal workflow macro and SDK require public interface types \
            and mutable workflow context signatures, and state accessors \
            propagate Temporal ApplicationFailure within the crate-private \
            workflow module"
)]

use std::{
  collections::BTreeMap,
  fmt,
  sync::Arc,
  time::{Duration, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use temporalio_client::{
  Client, RetryPolicy, WorkflowGetResultOptions, WorkflowHandle,
  WorkflowIdConflictPolicy, WorkflowStartOptions,
};
use temporalio_sdk::{
  ActivityCloseTimeouts, ActivityOptions, ApplicationFailure, WorkflowContext,
  WorkflowResult,
  workflows::{workflow, workflow_methods},
};
use temporalio_workflow::common::HasWorkflowDefinition;
use tracing::Instrument as _;
use ulid::Ulid;

use crate::{
  agent::{
    Agent, AgentFailure, AgentResult, AgentStatus, FailureStage,
    activities::{
      llm::LlmActivities,
      preamble::{LogPreambleInput, PreambleActivities},
      tools::TemporalWorkflowControl,
    },
    error::WorkflowError,
    llm::{LlmToolCall, project_final_message},
    machine::{
      AgentEvent, AgentLoopMachine, AgentLoopResult, LoopAction, trace_failure,
      trace_stop, trace_transition,
    },
    platform::AgentPlatform,
    runtime_config::{
      ActivitySchedule, DEFAULT_MAX_TURNS, IdConflictPolicy, LlmSettings,
      PublishSettings, ResolvedPublishSettings, ResolvedRetry, RetryConfig,
      WorkflowConfig, resolve_llm_retry, resolve_publish, resolve_retry,
    },
  },
  identity::{AgentId, SessionId, generate_id, next_ulid},
  memory::session::{Etiqueta, LogStorage},
  stream::{
    EmitOptions, PublishEnvelopeInput, RetryPolicySnapshot, StreamConfig,
    activity::EmitActivities, build_complete_envelope, identity::Position,
    retry::ResolvedStreamConfig,
  },
  tools::{
    Concurrency, ConcurrencySpec, ToolKind,
    activities::{
      classification::{
        ClassifiedConcurrency, ToolClassificationInput,
        ToolClassificationOutput, ToolClassificationRequest,
      },
      control_activity_options,
    },
    batch::{BatchCall, BatchPlan},
    catalog::ToolSnapshot,
    workflow_runtime::{
      PreparedBlock, ToolActivityCallError, ToolExecutionTransport,
      WorkflowToolDispatch, execute_prepared_block,
    },
  },
};

/// Input of the agent-loop workflow.
///
/// Every field is deterministic and was computed by the client. Temporal
/// records them in the `WorkflowExecutionStarted` event, so a replay does not
/// recompute anything. Fields added after the first release carry
/// `#[serde(default)]` so an old history still deserializes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AgentLoopInput {
  agent_id: AgentId,
  session_id: SessionId,
  preamble_schedule: ActivitySchedule,
  #[serde(default)]
  llm: LlmSettings,
  #[serde(default = "default_max_turns", alias = "max_iterations")]
  max_turns: u32,
  #[serde(default)]
  default_retry: RetryConfig,
  /// Immutable tool snapshot for the run; empty for old histories.
  ///
  /// It carries only small metadata and enablement rules, never schemas,
  /// descriptions, arguments, or results, so the Event History stays small.
  #[serde(default)]
  tools: ToolSnapshot,
  /// Configured stream snapshot recorded at workflow start.
  #[serde(default)]
  stream: StreamConfig,
  /// Platform publish activity settings snapshot.
  #[serde(default)]
  publish: PublishSettings,
}

/// Turn limit an old workflow input falls back to.
const fn default_max_turns() -> u32 {
  DEFAULT_MAX_TURNS
}

impl AgentLoopInput {
  /// Builds the workflow input from values computed once by the client.
  pub(crate) fn new(
    agent_id: AgentId,
    session_id: SessionId,
    preamble_schedule: ActivitySchedule,
    llm: LlmSettings,
    max_turns: u32,
    default_retry: RetryConfig,
  ) -> Self {
    Self {
      agent_id,
      session_id,
      preamble_schedule,
      llm,
      max_turns,
      default_retry,
      tools: ToolSnapshot::default(),
      stream: StreamConfig::default(),
      publish: PublishSettings::default(),
    }
  }

  /// Attaches the immutable tool snapshot.
  pub(crate) fn with_tools(mut self, tools: ToolSnapshot) -> Self {
    self.tools = tools;
    self
  }

  /// Attaches the stream configuration snapshot.
  pub(crate) fn with_stream(mut self, stream: StreamConfig) -> Self {
    self.stream = stream;
    self
  }

  /// Attaches the publish activity settings snapshot.
  pub(crate) const fn with_publish(mut self, publish: PublishSettings) -> Self {
    self.publish = publish;
    self
  }
}

/// Workflow that runs one agent loop.
#[workflow]
#[derive(Debug, Default)]
pub struct AgentLoop {
  runtime: Option<AgentLoopRuntime>,
  dispatch: WorkflowToolDispatch,
}

/// Mutable workflow-owned loop data initialized at the start of one run.
#[derive(Debug)]
struct AgentLoopRuntime {
  machine: AgentLoopMachine,
  preamble_schedule: ActivitySchedule,
  llm: LlmSettings,
  default_retry: RetryConfig,
  ids: WorkflowIdGenerator,
  tools: ToolSnapshot,
  #[cfg_attr(
    not(test),
    expect(
      dead_code,
      reason = "system-event publishing is only exercised by tests until \
                concrete system events exist"
    )
  )]
  resolved_stream: ResolvedStreamConfig,
  #[cfg_attr(
    not(test),
    expect(
      dead_code,
      reason = "publish activity settings are consumed by the system-event \
                hook, exercised by tests in this delivery"
    )
  )]
  publish: ResolvedPublishSettings,
}

impl AgentLoopRuntime {
  fn new(
    input: AgentLoopInput,
    run_id: String,
  ) -> Result<Self, ApplicationFailure> {
    let AgentLoopInput {
      agent_id,
      session_id,
      preamble_schedule,
      llm,
      max_turns,
      default_retry,
      tools,
      stream,
      publish,
    } = input;
    let resolved_stream =
      ResolvedStreamConfig::from_config(&stream).map_err(|error| {
        ApplicationFailure::new(format!(
          "invalid stream.{}: {}",
          error.field, error.message
        ))
      })?;
    let publish =
      resolve_publish(&publish, resolved_stream.max_window(), &default_retry)
        .map_err(|error| ApplicationFailure::new(error.to_string()))?;
    let machine =
      AgentLoopMachine::new(agent_id, session_id, run_id, 0, max_turns);
    Ok(Self {
      machine,
      preamble_schedule,
      llm,
      default_retry,
      ids: WorkflowIdGenerator::default(),
      tools,
      resolved_stream,
      publish,
    })
  }
}

impl AgentLoop {
  /// Builds the workflow with the pure compiled workflow tool dispatch.
  pub(crate) const fn with_dispatch(dispatch: WorkflowToolDispatch) -> Self {
    Self {
      runtime: None,
      dispatch,
    }
  }

  fn runtime(&self) -> Result<&AgentLoopRuntime, ApplicationFailure> {
    self.runtime.as_ref().ok_or_else(|| {
      ApplicationFailure::new("workflow runtime is not initialized")
    })
  }

  fn runtime_mut(
    &mut self,
  ) -> Result<&mut AgentLoopRuntime, ApplicationFailure> {
    self.runtime.as_mut().ok_or_else(|| {
      ApplicationFailure::new("workflow runtime is not initialized")
    })
  }
}

/// Monotonic ULID state shared by every message and emission of this workflow.
///
/// Message IDs and workflow emission positions consume the same replay-safe
/// sequence, so replay derives identical identifiers without a second
/// generator.
#[derive(Debug, Default)]
struct WorkflowIdGenerator {
  last: Option<Ulid>,
}

impl WorkflowIdGenerator {
  /// Generates and remembers the next workflow identifier.
  fn next(&mut self, now_ms: u64, entropy: u128) -> Option<String> {
    let id = next_ulid(self.last, now_ms, entropy)?;
    self.last = Some(id);
    Some(id.to_string())
  }
}

#[workflow_methods]
impl AgentLoop {
  /// Stores the preamble, runs completion turns and tool batches, and returns
  /// the internal result.
  ///
  /// Activity failures are applied as `Failed` events instead of propagating
  /// with `?`, so the machine always produces an [`AgentLoopResult`]. Old
  /// histories without a tool snapshot keep the single-turn path: calls are
  /// ignored and the first completion turn stops the loop.
  #[run]
  pub async fn run(
    ctx: &mut WorkflowContext<Self>,
    input: AgentLoopInput,
  ) -> WorkflowResult<AgentLoopResult> {
    let run_id = ctx.run_id().to_owned();
    ctx.state_mut(move |state| -> Result<(), ApplicationFailure> {
      let runtime = AgentLoopRuntime::new(input, run_id)?;
      state.runtime = Some(runtime);
      Ok(())
    })?;
    loop {
      let action = ctx.state_mut(|state| {
        let runtime = state.runtime_mut()?;
        Ok::<_, ApplicationFailure>(runtime.machine.next_action())
      })?;
      match action {
        LoopAction::Transition(event) => {
          apply_traced(ctx, event)?;
        }
        LoopAction::StorePreamble => store_preamble(ctx).await?,
        LoopAction::CallLlm => call_llm(ctx).await?,
        LoopAction::PrepareBatch => prepare_batch(ctx).await?,
        LoopAction::ExecuteBlock { block_index } => {
          execute_block(ctx, block_index).await?;
        }
        LoopAction::Finish(result) => {
          if !ctx.is_replaying() {
            ctx.state(|state| {
              if let Ok(runtime) = state.runtime() {
                let trace = runtime.machine.trace_context();
                if result.status == AgentStatus::Stopped {
                  trace_stop(&trace, &result);
                }
                if let Some(failure) = &result.failure {
                  trace_failure(&trace, failure);
                }
              }
            });
          }
          return Ok(result);
        }
      }
    }
  }
}

/// Stores the system preamble through its activity.
async fn store_preamble(
  ctx: &mut WorkflowContext<AgentLoop>,
) -> WorkflowResult<()> {
  let message_id = next_workflow_message_id(ctx)?;
  let (input, schedule, default_retry) = ctx.state(|state| {
    let runtime = state.runtime()?;
    let machine = &runtime.machine;
    Ok::<_, ApplicationFailure>((
      LogPreambleInput::new(
        machine.agent_id().to_owned(),
        machine.session_id().to_owned(),
        machine.run_id().to_owned(),
        message_id,
      ),
      runtime.preamble_schedule.clone(),
      runtime.default_retry.clone(),
    ))
  })?;
  let max_attempts =
    resolve_retry(schedule.retry(), &default_retry).maximum_attempts;
  let result = ctx
    .execute_activity(
      PreambleActivities::log_preamble,
      input,
      activity_options(&schedule, &default_retry, None),
    )
    .await;
  let event = match result {
    Ok(()) => AgentEvent::PreambleStored,
    Err(error) => AgentEvent::Failed(AgentFailure {
      stage: FailureStage::Preamble,
      cause: error.to_string(),
      max_attempts: Some(max_attempts),
    }),
  };
  apply_traced(ctx, event)?;
  Ok(())
}

/// Runs one completion turn and applies its result.
async fn call_llm(ctx: &mut WorkflowContext<AgentLoop>) -> WorkflowResult<()> {
  let message_id = next_workflow_message_id(ctx)?;
  let (input, schedule, default_retry, heartbeat) = ctx.state(|state| {
    let runtime = state.runtime()?;
    let input = runtime
      .machine
      .turn_input(message_id)
      .with_tools(runtime.tools.clone());
    Ok::<_, ApplicationFailure>((
      input,
      runtime.llm.schedule().clone(),
      runtime.default_retry.clone(),
      Duration::from_millis(runtime.llm.heartbeat_timeout_ms()),
    ))
  })?;
  let resolved_retry = resolve_llm_retry(schedule.retry(), &default_retry);
  let max_attempts = resolved_retry.maximum_attempts;
  let result = ctx
    .execute_activity(
      LlmActivities::call_llm,
      input,
      activity_options_for_retry(&schedule, &resolved_retry, Some(heartbeat)),
    )
    .await;
  let event = match result {
    Ok(mut output) => {
      let tools_empty = ctx.state(|state| {
        let runtime = state.runtime()?;
        Ok::<_, ApplicationFailure>(runtime.tools.tools().is_empty())
      })?;
      normalize_turn_output(&mut output, tools_empty);
      AgentEvent::LlmDone(output)
    }
    Err(error) => AgentEvent::Failed(AgentFailure {
      stage: FailureStage::Llm,
      cause: error.to_string(),
      max_attempts: Some(max_attempts),
    }),
  };
  apply_traced(ctx, event)?;
  Ok(())
}

/// Classifies dynamic calls and publishes the immutable batch plan.
async fn prepare_batch(
  ctx: &mut WorkflowContext<AgentLoop>,
) -> WorkflowResult<()> {
  let (agent_id, session_id, message_id, requests) = ctx.state(|state| {
    let runtime = state.runtime()?;
    let machine = &runtime.machine;
    let message_id = machine
      .batch_message_id()
      .ok_or_else(|| {
        ApplicationFailure::new("pending tool batch has no message identity")
      })?
      .to_owned();
    let requests =
      classification_requests(&runtime.tools, machine.pending_calls());
    Ok::<_, ApplicationFailure>((
      machine.agent_id().to_owned(),
      machine.session_id().to_owned(),
      message_id,
      requests,
    ))
  })?;
  let classification = if requests.is_empty() {
    None
  } else {
    let input =
      ToolClassificationInput::new(agent_id, session_id, message_id, requests);
    let transport = TemporalWorkflowControl::new(&*ctx);
    transport
      .classify(input, control_activity_options())
      .await
      .ok()
  };
  let plan = ctx.state(|state| {
    let runtime = state.runtime()?;
    Ok::<_, ApplicationFailure>(plan_tool_batch(
      &runtime.tools,
      runtime.machine.pending_calls(),
      classification.as_ref(),
    ))
  })?;
  apply_traced(ctx, AgentEvent::BatchPlanned(plan))?;
  Ok(())
}

/// Executes one planned block and records its policy effects.
async fn execute_block(
  ctx: &mut WorkflowContext<AgentLoop>,
  block_index: usize,
) -> WorkflowResult<()> {
  let prepared = ctx.state(|state| {
    let runtime = state.runtime()?;
    let machine = &runtime.machine;
    let plan = machine
      .batch_plan()
      .ok_or_else(|| ApplicationFailure::new("tool batch plan is missing"))?;
    let message_id = machine.batch_message_id().ok_or_else(|| {
      ApplicationFailure::new("tool batch message identity is missing")
    })?;
    PreparedBlock::prepare(
      block_index,
      plan,
      &runtime.tools,
      machine.agent_id(),
      machine.session_id(),
      message_id,
    )
    .ok_or_else(|| ApplicationFailure::new("planned tool block is missing"))
  })?;
  let dispatch = ctx.state(|state| state.dispatch.clone());
  let outcome = {
    let transport = TemporalWorkflowControl::new(&*ctx);
    execute_prepared_block(&transport, &dispatch, prepared).await
  };
  match outcome {
    Ok(results) => {
      let has_more_blocks = ctx.state(|state| {
        let runtime = state.runtime()?;
        let plan = runtime.machine.batch_plan().ok_or_else(|| {
          ApplicationFailure::new("tool batch plan is missing")
        })?;
        Ok::<_, ApplicationFailure>(
          block_index.saturating_add(1) < plan.blocks().len(),
        )
      })?;
      apply_traced(
        ctx,
        AgentEvent::BlockCompleted {
          block_index,
          results,
          has_more_blocks,
        },
      )?;
    }
    Err(error) => {
      let cause = match error {
        ToolActivityCallError::Definite => "tool call failed",
        ToolActivityCallError::Exhausted => "tool retries exhausted",
      };
      apply_traced(
        ctx,
        AgentEvent::Failed(AgentFailure {
          stage: FailureStage::Tool,
          cause: cause.to_owned(),
          max_attempts: None,
        }),
      )?;
    }
  }
  Ok(())
}

/// Returns the replay-safe workflow time as Unix epoch milliseconds.
fn workflow_time_ms(
  ctx: &WorkflowContext<AgentLoop>,
) -> Result<u64, ApplicationFailure> {
  let workflow_time = ctx.workflow_time().ok_or_else(|| {
    ApplicationFailure::new("Temporal workflow time is unavailable")
  })?;
  let now_ms = workflow_time
    .duration_since(UNIX_EPOCH)
    .map_err(|_| ApplicationFailure::new("workflow time predates Unix epoch"))?
    .as_millis();
  u64::try_from(now_ms)
    .map_err(|_| ApplicationFailure::new("workflow time exceeds ULID range"))
}

/// Generates one identifier from the shared replay-safe ULID sequence.
fn next_workflow_id(
  ctx: &mut WorkflowContext<AgentLoop>,
) -> WorkflowResult<String> {
  let now_ms = workflow_time_ms(ctx)?;
  let entropy = ctx.random::<u128>();
  let id = ctx.state_mut(|state| {
    let runtime = state.runtime_mut()?;
    runtime.ids.next(now_ms, entropy).ok_or_else(|| {
      ApplicationFailure::new("workflow ID ULID space exhausted")
    })
  })?;
  Ok(id)
}

/// Generates a storage message ID from Temporal's replay-safe sources.
fn next_workflow_message_id(
  ctx: &mut WorkflowContext<AgentLoop>,
) -> WorkflowResult<String> {
  next_workflow_id(ctx)
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "system-event publishing is only exercised by tests until \
              concrete system events exist"
  )
)]
/// Builds the publishing input for one workflow-decided complete message.
fn build_publish_input(
  source: crate::stream::Source,
  emission_id: String,
  kind: &str,
  body: serde_json::Value,
  occurred_at: u64,
  options: EmitOptions,
  resolved_stream: &ResolvedStreamConfig,
) -> PublishEnvelopeInput {
  let position = Position::Workflow { emission_id };
  let window = options
    .window()
    .unwrap_or_else(|| resolved_stream.window_for(kind));
  let envelope = build_complete_envelope(
    source,
    &position,
    kind,
    body,
    occurred_at,
    options,
  );
  let policy = RetryPolicySnapshot::from_policy(resolved_stream.policy());
  PublishEnvelopeInput::new(envelope, policy, window)
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "system-event publishing is only exercised by tests until \
              concrete system events exist"
  )
)]
/// Builds Temporal options for the publishing activity.
fn publish_activity_options(
  publish: &ResolvedPublishSettings,
) -> ActivityOptions {
  let start_to_close = Duration::from_millis(publish.start_to_close_timeout_ms);
  let close_timeouts = publish.schedule_to_close_timeout_ms.map_or(
    ActivityCloseTimeouts::StartToClose(start_to_close),
    |total| ActivityCloseTimeouts::ScheduleAndStartToClose {
      schedule_to_close: Duration::from_millis(total),
      start_to_close,
    },
  );

  ActivityOptions::with_close_timeouts(close_timeouts)
    .retry_policy(retry_policy(&publish.retry))
    .maybe_heartbeat_timeout(Some(Duration::from_millis(
      publish.heartbeat_timeout_ms,
    )))
    .build()
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "system-event publishing is only exercised by tests until \
              concrete system events exist"
  )
)]
/// Records a failed system-event emission without its body and continues.
fn handle_system_event_outcome(
  agent_id: &str,
  session_id: &str,
  event_id: &str,
  kind: &str,
  failed: bool,
) {
  if failed {
    log_system_event_failure(agent_id, session_id, event_id, kind);
  }
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "system-event publishing is only exercised by tests until \
              concrete system events exist"
  )
)]
/// Logs a system-event failure with correlation metadata only.
fn log_system_event_failure(
  agent_id: &str,
  session_id: &str,
  event_id: &str,
  kind: &str,
) {
  tracing::error!(
    agent_id,
    session_id,
    event_id,
    kind,
    classification = "publish_failed",
    "system event emission failed"
  );
}

/// Emits one system event through the publishing activity.
///
/// Builds the deterministic envelope from the shared workflow identifier
/// cursor and replay-safe time, delegates delivery to the publishing activity
/// with the resolved retry policy and window, and logs any failure without
/// the body while the loop continues. There are no concrete system events in
/// this delivery; this internal hook lets the loop and tests emit a decided
/// message. See the emitter guide on [`Emitter`](crate::stream::Emitter).
#[expect(
  dead_code,
  reason = "system-event publishing is an internal hook until concrete \
            system events exist; tests exercise its pure helpers"
)]
async fn emit_system_event(
  ctx: &mut WorkflowContext<AgentLoop>,
  kind: &str,
  body: serde_json::Value,
  options: EmitOptions,
) -> WorkflowResult<()> {
  let emission_id = next_workflow_id(ctx)?;
  let occurred_at = workflow_time_ms(ctx)?;
  let (agent_id, session_id, input, publish_options) = ctx.state(|state| {
    let runtime = state.runtime()?;
    let agent_id = runtime.machine.agent_id().to_owned();
    let session_id = runtime.machine.session_id().to_owned();
    let source =
      crate::stream::Source::new(agent_id.clone(), session_id.clone());
    let input = build_publish_input(
      source,
      emission_id,
      kind,
      body,
      occurred_at,
      options,
      &runtime.resolved_stream,
    );
    let publish_options = publish_activity_options(&runtime.publish);
    Ok::<_, ApplicationFailure>((agent_id, session_id, input, publish_options))
  })?;
  let event_id = input.envelope().event_id().to_string();
  let result = ctx
    .execute_activity(EmitActivities::publish, input, publish_options)
    .await;
  handle_system_event_outcome(
    &agent_id,
    &session_id,
    &event_id,
    kind,
    result.is_err(),
  );
  Ok(())
}

/// Applies `event` and traces the resulting transition unless replaying.
fn apply_traced(
  ctx: &mut WorkflowContext<AgentLoop>,
  event: AgentEvent,
) -> WorkflowResult<()> {
  let transition = ctx.state_mut(|state| {
    let runtime = state.runtime_mut()?;
    Ok::<_, ApplicationFailure>(runtime.machine.apply(event))
  })?;
  if !ctx.is_replaying() {
    ctx.state(|state| {
      if let Ok(runtime) = state.runtime() {
        let trace = runtime.machine.trace_context();
        trace_transition(&trace, &transition);
      }
    });
  }
  Ok(())
}

/// Keeps the single-turn path for histories without a tool snapshot.
fn normalize_turn_output(
  output: &mut crate::agent::llm::LlmTurnOutput,
  tools_empty: bool,
) {
  if tools_empty {
    output.calls.clear();
  }
}

/// Builds classification requests only for dynamic activity calls.
fn classification_requests(
  snapshot: &ToolSnapshot,
  calls: &[LlmToolCall],
) -> Vec<ToolClassificationRequest> {
  calls
    .iter()
    .filter_map(|call| {
      let tool = snapshot.tool(&call.name)?;
      if !call.valid
        || !tool.is_enabled()
        || tool.kind() != ToolKind::Activity
        || tool.concurrency() != ConcurrencySpec::Classified
      {
        return None;
      }
      Some(ToolClassificationRequest::new(
        call.id.clone(),
        call.name.clone(),
        tool.version(),
      ))
    })
    .collect()
}

/// Resolves snapshot prechecks and classification results into a batch plan.
fn plan_tool_batch(
  snapshot: &ToolSnapshot,
  calls: &[LlmToolCall],
  classification: Option<&ToolClassificationOutput>,
) -> BatchPlan {
  let classes: BTreeMap<&str, ClassifiedConcurrency> = classification
    .map(|output| {
      output
        .calls()
        .iter()
        .map(|call| (call.call_id(), call.class()))
        .collect()
    })
    .unwrap_or_default();
  let batch_calls = calls
    .iter()
    .map(|call| {
      let Some(tool) = snapshot.tool(&call.name) else {
        return BatchCall::new(
          call.id.clone(),
          call.name.clone(),
          call.valid,
          false,
          false,
          None,
          None,
        );
      };
      let kind = tool.kind();
      let concurrency = match kind {
        ToolKind::Workflow => Some(Concurrency::Unsafe),
        ToolKind::Activity => match tool.concurrency() {
          ConcurrencySpec::Static(class) => Some(class),
          ConcurrencySpec::Classified => match classes.get(call.id.as_str()) {
            Some(ClassifiedConcurrency::Safe) => Some(Concurrency::Safe),
            Some(ClassifiedConcurrency::Unsafe) => Some(Concurrency::Unsafe),
            _ => None,
          },
        },
      };
      BatchCall::new(
        call.id.clone(),
        call.name.clone(),
        call.valid,
        true,
        tool.is_enabled(),
        Some(kind),
        concurrency,
      )
    })
    .collect();
  BatchPlan::new(batch_calls, snapshot.failure_policy())
}

/// Handle to a started agent loop.
///
/// The handle keeps the platform's shared log storage so the client-side
/// result layer can resolve the stored final message without opening a new
/// connection or exposing storage in the public API.
pub struct StartedAgentLoop {
  agent_id: AgentId,
  session_id: SessionId,
  storage: Arc<dyn LogStorage>,
  handle: WorkflowHandle<Client, <AgentLoop as HasWorkflowDefinition>::Run>,
}

impl StartedAgentLoop {
  /// Wraps a started workflow handle.
  fn new(
    agent_id: AgentId,
    session_id: SessionId,
    storage: Arc<dyn LogStorage>,
    handle: WorkflowHandle<Client, <AgentLoop as HasWorkflowDefinition>::Run>,
  ) -> Self {
    Self {
      agent_id,
      session_id,
      storage,
      handle,
    }
  }

  /// Returns the agent identifier.
  pub fn agent_id(&self) -> &str {
    &self.agent_id
  }

  /// Waits for the workflow to finish and resolves the public result.
  ///
  /// For a stopped loop, the stored assistant message is read from the
  /// platform's shared storage and projected into
  /// [`AgentResult::final_message`] outside the workflow. The internal
  /// message identifier never appears in the returned value or its errors.
  ///
  /// # Errors
  ///
  /// [`WorkflowError::Result`] when the execution fails, is cancelled, or is
  /// terminated, and [`WorkflowError::FinalMessage`] when the loop stopped but
  /// its stored final message is missing or unreadable.
  pub async fn result(&self) -> Result<AgentResult, WorkflowError> {
    let result = self
      .handle
      .get_result(WorkflowGetResultOptions::default())
      .await
      .map_err(|source| WorkflowError::Result {
        agent_id: self.agent_id.clone(),
        source,
      })?;

    resolve_result(
      self.storage.as_ref(),
      &self.agent_id,
      &self.session_id,
      result,
    )
    .await
  }
}

/// Converts the internal workflow result into the public result.
///
/// The public result is built outside Temporal: a stopped loop reads its
/// stored assistant message and projects text and reasoning locally. Failures
/// of that read are reported separately from loop failures and keep the
/// identifier in internal traces only.
async fn resolve_result(
  storage: &dyn LogStorage,
  agent_id: &str,
  session_id: &str,
  result: AgentLoopResult,
) -> Result<AgentResult, WorkflowError> {
  if result.status == AgentStatus::Failed {
    return Ok(AgentResult {
      status: result.status,
      usage: result.usage,
      iterations: result.iterations,
      final_message: None,
      failure: result.failure,
    });
  }

  let Some(message_id) = result.message_id.as_deref() else {
    tracing::error!(
      agent_id,
      session_id,
      "stopped agent loop has no stored final message identifier"
    );
    return Err(final_message_error(
      agent_id,
      "the loop stopped without a stored final message",
    ));
  };

  let stored = match storage
    .find_active_record(agent_id, session_id, message_id)
    .await
  {
    Ok(Some(stored)) => stored,
    Ok(None) => {
      tracing::error!(
        agent_id,
        session_id,
        message_id,
        "stopped agent loop final message is missing from storage"
      );
      return Err(final_message_error(
        agent_id,
        "the stored final message does not exist",
      ));
    }
    Err(_) => {
      tracing::error!(
        agent_id,
        session_id,
        message_id,
        state = "final_message_storage_read_failed",
        "failed to read the stored final message"
      );
      return Err(final_message_error(
        agent_id,
        "session storage could not be read",
      ));
    }
  };

  let final_message = stored.as_message().and_then(|message| {
    if message.id == message_id && message.etiqueta == Etiqueta::None {
      project_final_message(message.message.as_ref())
    } else {
      None
    }
  });

  let Some(final_message) = final_message else {
    tracing::error!(
      agent_id,
      session_id,
      message_id,
      "stored final message is not a usable assistant message"
    );
    return Err(final_message_error(
      agent_id,
      "the stored final message is not a usable assistant message",
    ));
  };

  Ok(AgentResult {
    status: result.status,
    usage: result.usage,
    iterations: result.iterations,
    final_message: Some(final_message),
    failure: None,
  })
}

/// Builds the result-layer error without exposing the internal message id.
fn final_message_error(agent_id: &str, reason: &str) -> WorkflowError {
  WorkflowError::FinalMessage {
    agent_id: agent_id.to_owned(),
    reason: reason.to_owned(),
  }
}

impl fmt::Debug for StartedAgentLoop {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("StartedAgentLoop")
      .field("agent_id", &self.agent_id)
      .finish_non_exhaustive()
  }
}

impl AgentPlatform {
  /// Starts one workflow loop for every configured agent.
  ///
  /// A [`crate::agent::Worker`] built from this platform must be polling its
  /// configured task queue. Starting the workflow does not execute it in the
  /// client; a worker picks it up.
  ///
  /// If one start fails, the loops started before it remain running; Temporal
  /// owns their lifecycle.
  ///
  /// # Errors
  ///
  /// [`WorkflowError::Invalid`] for an invalid runtime configuration or when
  /// no agents are configured, and [`WorkflowError::Start`] when Temporal
  /// rejects a start.
  pub async fn run_all(
    &self,
    client: &Client,
  ) -> Result<Vec<StartedAgentLoop>, WorkflowError> {
    self
      .start_agents(client, self.agents().iter().collect())
      .await
  }

  /// Starts one workflow loop for each named agent, in the supplied order.
  ///
  /// Each loop receives a newly generated session ID. If an ID appears more
  /// than once, that agent is started once for each occurrence.
  ///
  /// A [`crate::agent::Worker`] built from this platform must be polling its
  /// configured task queue. Starting the workflow does not execute it in the
  /// client; a worker picks it up.
  ///
  /// If one start fails, the loops started before it remain running; Temporal
  /// owns their lifecycle.
  ///
  /// # Errors
  ///
  /// [`WorkflowError::Invalid`] for an empty selection or invalid runtime
  /// configuration, [`WorkflowError::UnknownAgent`] when an ID is not
  /// configured, and [`WorkflowError::Start`] when Temporal rejects a start.
  pub async fn run(
    &self,
    client: &Client,
    agent_ids: Vec<AgentId>,
  ) -> Result<Vec<StartedAgentLoop>, WorkflowError> {
    let agents = select_agents(self.agents(), &agent_ids)?;
    self.start_agents(client, agents).await
  }

  async fn start_agents(
    &self,
    client: &Client,
    agents: Vec<&Agent>,
  ) -> Result<Vec<StartedAgentLoop>, WorkflowError> {
    let config = self.runtime_config();
    config.validate(self.max_stream_window())?;

    if agents.is_empty() {
      return Err(WorkflowError::invalid(
        "agents",
        "no agents are configured on the platform",
      ));
    }

    let workflow = config.workflow();
    let activities = config.activities();
    let schedule = activities.preamble().schedule();
    let mut prepared = Vec::with_capacity(agents.len());

    for agent in agents {
      let agent_id = agent.id().to_owned();
      let session_id = generate_id();
      let max_turns = agent.max_turns().unwrap_or_else(|| workflow.max_turns());
      let tools = self.tool_snapshot_for(agent)?;
      let input = AgentLoopInput::new(
        agent_id.clone(),
        session_id.clone(),
        schedule.clone(),
        activities.llm().clone(),
        max_turns,
        activities.default_retry().clone(),
      )
      .with_tools(tools)
      .with_stream(self.stream_config_snapshot())
      .with_publish(activities.publish().clone());
      prepared.push((agent_id, session_id, input));
    }

    let mut started = Vec::with_capacity(prepared.len());
    for (agent_id, session_id, input) in prepared {
      let span = tracing::info_span!(
        "start_agent_loop",
        agent_id = %agent_id,
        session_id = %session_id,
      );
      let options =
        start_options(config.worker().task_queue(), &agent_id, workflow);

      let handle = async {
        match client.start_workflow(AgentLoop::run, input, options).await {
          Ok(handle) => Ok(handle),
          Err(source) => {
            tracing::error!(
              agent_id,
              session_id,
              state = "workflow_start_failed",
              "failed to start the agent loop"
            );
            Err(WorkflowError::Start {
              agent_id: agent_id.clone(),
              source,
            })
          }
        }
      }
      .instrument(span)
      .await?;

      started.push(StartedAgentLoop::new(
        agent_id,
        session_id,
        Arc::clone(self.log_storage()),
        handle,
      ));
    }

    Ok(started)
  }
}

/// Resolves selected agent IDs while preserving their order.
fn select_agents<'a>(
  agents: &'a [Agent],
  agent_ids: &[AgentId],
) -> Result<Vec<&'a Agent>, WorkflowError> {
  if agent_ids.is_empty() {
    return Err(WorkflowError::invalid(
      "agents",
      "must name at least one agent",
    ));
  }

  agent_ids
    .iter()
    .map(|id| {
      agents.iter().find(|agent| agent.id() == id).ok_or_else(|| {
        WorkflowError::UnknownAgent {
          agent_id: id.clone(),
        }
      })
    })
    .collect()
}

/// Builds the activity options for one activity.
///
/// The retry policy is resolved field by field from the activity overrides,
/// the platform defaults, and the type default. `heartbeat` is set only for
/// activities that heartbeat.
fn activity_options(
  schedule: &ActivitySchedule,
  default_retry: &RetryConfig,
  heartbeat: Option<Duration>,
) -> ActivityOptions {
  let retry = resolve_retry(schedule.retry(), default_retry);
  activity_options_for_retry(schedule, &retry, heartbeat)
}

/// Builds activity options from an already resolved retry policy.
fn activity_options_for_retry(
  schedule: &ActivitySchedule,
  retry: &ResolvedRetry,
  heartbeat: Option<Duration>,
) -> ActivityOptions {
  let start_to_close =
    Duration::from_millis(schedule.start_to_close_timeout_ms());
  let close_timeouts = schedule.schedule_to_close_timeout_ms().map_or_else(
    || ActivityCloseTimeouts::StartToClose(start_to_close),
    |total| ActivityCloseTimeouts::ScheduleAndStartToClose {
      schedule_to_close: Duration::from_millis(total),
      start_to_close,
    },
  );

  ActivityOptions::with_close_timeouts(close_timeouts)
    .retry_policy(retry_policy(retry))
    .maybe_heartbeat_timeout(heartbeat)
    .build()
}

/// Converts the resolved retry configuration into a Temporal policy.
fn retry_policy(config: &ResolvedRetry) -> RetryPolicy {
  RetryPolicy::builder()
    .maximum_attempts(config.maximum_attempts)
    .initial_interval(Duration::from_millis(config.initial_interval_ms))
    .backoff_coefficient(config.backoff_coefficient)
    .maybe_maximum_interval(
      config.maximum_interval_ms.map(Duration::from_millis),
    )
    .build()
}

/// Builds the options that start one workflow execution.
fn start_options(
  task_queue: &str,
  workflow_id: &str,
  config: &WorkflowConfig,
) -> WorkflowStartOptions {
  WorkflowStartOptions::new(task_queue.to_owned(), workflow_id.to_owned())
    .id_conflict_policy(conflict_policy(config.id_conflict_policy()))
    .maybe_task_timeout(config.task_timeout_ms().map(Duration::from_millis))
    .maybe_run_timeout(config.run_timeout_ms().map(Duration::from_millis))
    .maybe_execution_timeout(
      config.execution_timeout_ms().map(Duration::from_millis),
    )
    .build()
}

/// Maps the configuration policy to the Temporal client policy.
const fn conflict_policy(policy: IdConflictPolicy) -> WorkflowIdConflictPolicy {
  match policy {
    IdConflictPolicy::Fail => WorkflowIdConflictPolicy::Fail,
    IdConflictPolicy::UseExisting => WorkflowIdConflictPolicy::UseExisting,
    IdConflictPolicy::TerminateExisting => {
      WorkflowIdConflictPolicy::TerminateExisting
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};

  use async_trait::async_trait;
  use rig_core::completion::{
    Message,
    message::{AssistantContent, AssistantMessage},
  };
  use rstest::rstest;

  use super::*;
  use crate::ToolFailurePolicy;
  use crate::agent::AgentBuilder;
  use crate::agent::llm::LlmTurnOutput;
  use crate::agent::runtime_config::{
    ActivityScheduleBuilder, LlmSettingsBuilder, PublishScheduleBuilder,
    PublishSettingsBuilder, RetryConfigBuilder,
  };
  use crate::memory::session::{
    AppendOutcome, LogError, LogMessage, LogRecord, StoredLogMessage,
    inmemory::InMemoryLogStorage,
  };

  fn test_agent(id: &str) -> Agent {
    AgentBuilder::default()
      .id(id.to_owned())
      .instructions("test instructions".to_owned())
      .build()
      .expect("agent fields are valid")
  }

  #[test]
  fn input_round_trips() {
    let input = AgentLoopInput::new(
      "agent-a".to_owned(),
      "session-1".to_owned(),
      ActivitySchedule::default(),
      LlmSettings::default(),
      3,
      RetryConfig::default(),
    );
    let serialized = serde_json::to_value(&input).expect("input serializes");
    let restored: AgentLoopInput =
      serde_json::from_value(serialized).expect("input deserializes");

    assert_eq!(restored, input);
  }

  #[test]
  fn old_input_without_new_fields_uses_defaults() {
    let input = serde_json::from_value::<AgentLoopInput>(serde_json::json!({
      "agent_id": "agent-a",
      "session_id": "session-1",
      "preamble_schedule": {}
    }))
    .expect("old histories still deserialize");

    assert_eq!(input.max_turns, 16);
    assert_eq!(input.llm, LlmSettings::default());
    assert_eq!(input.default_retry, RetryConfig::default());
    assert_eq!(input.tools.tools(), &[]);
  }

  #[test]
  fn input_round_trips_tool_snapshot() {
    let input = AgentLoopInput::new(
      "agent-a".to_owned(),
      "session-1".to_owned(),
      ActivitySchedule::default(),
      LlmSettings::default(),
      3,
      RetryConfig::default(),
    )
    .with_tools(ToolSnapshot::default());
    let serialized = serde_json::to_value(&input).expect("input serializes");
    let restored: AgentLoopInput =
      serde_json::from_value(serialized).expect("input deserializes");

    assert_eq!(restored.tools, input.tools);
  }

  fn assert_no_payload_fields(value: &serde_json::Value, path: &str) {
    const FORBIDDEN: &[&str] = &[
      "arguments",
      "args",
      "result",
      "results",
      "content",
      "text",
      "reasoning",
      "raw",
      "choice",
      "origin",
      "message",
      "messages",
      "payload",
      "final_message",
      "output",
    ];
    match value {
      serde_json::Value::Object(map) => {
        for (key, child) in map {
          assert!(
            !FORBIDDEN.contains(&key.as_str()),
            "workflow contract {path}.{key} exposes a payload field"
          );
          assert_no_payload_fields(child, &format!("{path}.{key}"));
        }
      }
      serde_json::Value::Array(items) => {
        for (index, child) in items.iter().enumerate() {
          assert_no_payload_fields(child, &format!("{path}[{index}]"));
        }
      }
      _ => {}
    }
  }

  #[test]
  fn loop_contracts_carry_only_identity_and_small_state() {
    use crate::agent::llm::{LlmToolCall, LlmTurnInput, LlmTurnOutput};

    let snapshot = workflow_snapshot();
    let loop_input = AgentLoopInput::new(
      "agent".to_owned(),
      "session".to_owned(),
      ActivitySchedule::default(),
      LlmSettings::default(),
      3,
      RetryConfig::default(),
    )
    .with_tools(snapshot.clone());
    let turn_input = LlmTurnInput::new(
      "agent".to_owned(),
      "session".to_owned(),
      "run".to_owned(),
      0,
      0,
      "01JGFJJZ00AAAAAAAAAAAAAAAA".to_owned(),
    )
    .with_tools(snapshot);
    let preamble_input = LogPreambleInput::new(
      "agent".to_owned(),
      "session".to_owned(),
      "run".to_owned(),
      "01JGFJJZ00AAAAAAAAAAAAAAAA".to_owned(),
    );
    let turn_output = LlmTurnOutput {
      message_id: Some("01JGFJJZ00AAAAAAAAAAAAAAAA".to_owned()),
      usage: crate::agent::UsageSummary {
        input_tokens: Some(4),
        ..crate::agent::UsageSummary::default()
      },
      calls: vec![LlmToolCall {
        id: "call-1".to_owned(),
        name: "static_safe".to_owned(),
        valid: true,
      }],
    };
    let loop_result = AgentLoopResult {
      status: AgentStatus::Stopped,
      usage: crate::agent::UsageSummary {
        input_tokens: Some(4),
        ..crate::agent::UsageSummary::default()
      },
      iterations: 1,
      message_id: Some("01JGFJJZ00AAAAAAAAAAAAAAAA".to_owned()),
      failure: None,
    };

    let contracts: Vec<(&str, serde_json::Value)> = vec![
      (
        "AgentLoopInput",
        serde_json::to_value(&loop_input).expect("serializes"),
      ),
      (
        "LlmTurnInput",
        serde_json::to_value(&turn_input).expect("serializes"),
      ),
      (
        "LlmTurnOutput",
        serde_json::to_value(&turn_output).expect("serializes"),
      ),
      (
        "LogPreambleInput",
        serde_json::to_value(&preamble_input).expect("serializes"),
      ),
      (
        "AgentLoopResult",
        serde_json::to_value(&loop_result).expect("serializes"),
      ),
    ];

    for (name, value) in contracts {
      assert_no_payload_fields(&value, name);
    }
  }

  #[test]
  fn tool_contracts_carry_only_identity_and_small_state() {
    use crate::tools::{
      Version,
      activities::{
        ToolCallReference, ToolExecutionInput, ToolFinalizationInput,
        ToolFinalizationReason, ToolMaterializeInput, ToolProjectionInput,
        ToolProjectionOutput, ToolStatusOutput,
        classification::{
          ClassifiedCall, ClassifiedConcurrency, ToolClassificationInput,
          ToolClassificationOutput, ToolClassificationRequest,
        },
      },
      store::ToolResultStatus,
    };

    let call = ToolCallReference::new(
      "agent",
      "session",
      "01JGFJJZ00AAAAAAAAAAAAAAAA",
      "call-1",
    );
    let version = Version::parse("1.0.0").expect("test version is valid");
    let classification_input = ToolClassificationInput::new(
      "agent",
      "session",
      "01JGFJJZ00AAAAAAAAAAAAAAAA",
      vec![ToolClassificationRequest::new("call-1", "dynamic", version)],
    );
    let classification_output =
      ToolClassificationOutput::new(vec![ClassifiedCall::new(
        "call-1",
        ClassifiedConcurrency::Safe,
      )]);
    let projection_input =
      ToolProjectionInput::new(call.clone(), "workflow_tool", version);
    let projection_output = ToolProjectionOutput::projection(
      serde_json::json!({"invoice_id": "INV-1"}),
    );
    let materialize_input = ToolMaterializeInput::new(
      call.clone(),
      "workflow_tool",
      version,
      serde_json::json!({"approved": true}),
    );
    let execution_input =
      ToolExecutionInput::new(call.clone(), "static_safe", version);
    let finalization_input =
      ToolFinalizationInput::new(call, ToolFinalizationReason::Omitted);
    let status_output = ToolStatusOutput::new(ToolResultStatus::Success);

    let contracts: Vec<(&str, serde_json::Value)> = vec![
      (
        "ToolClassificationInput",
        serde_json::to_value(&classification_input).expect("serializes"),
      ),
      (
        "ToolClassificationOutput",
        serde_json::to_value(&classification_output).expect("serializes"),
      ),
      (
        "ToolProjectionInput",
        serde_json::to_value(&projection_input).expect("serializes"),
      ),
      (
        "ToolProjectionOutput",
        serde_json::to_value(&projection_output).expect("serializes"),
      ),
      (
        "ToolMaterializeInput",
        serde_json::to_value(&materialize_input).expect("serializes"),
      ),
      (
        "ToolExecutionInput",
        serde_json::to_value(&execution_input).expect("serializes"),
      ),
      (
        "ToolFinalizationInput",
        serde_json::to_value(&finalization_input).expect("serializes"),
      ),
      (
        "ToolStatusOutput",
        serde_json::to_value(status_output).expect("serializes"),
      ),
    ];

    for (name, value) in contracts {
      assert_no_payload_fields(&value, name);
    }
  }

  #[test]
  fn selected_agents_follow_the_requested_order() {
    let agents = [test_agent("agent-a"), test_agent("agent-b")];
    let selected =
      select_agents(&agents, &["agent-b".to_owned(), "agent-a".to_owned()])
        .expect("configured agents should be selected");

    assert_eq!(
      selected.iter().map(|agent| agent.id()).collect::<Vec<_>>(),
      vec!["agent-b", "agent-a"]
    );
  }

  #[test]
  fn selection_rejects_empty_and_unknown_agent_ids() {
    let agents = [test_agent("agent-a")];

    assert!(matches!(
      select_agents(&agents, &[]),
      Err(WorkflowError::Invalid { .. })
    ));
    assert!(matches!(
      select_agents(&agents, &["missing".to_owned()]),
      Err(WorkflowError::UnknownAgent { agent_id }) if agent_id == "missing"
    ));
  }

  #[test]
  fn schedule_options_expose_timeouts_and_retry() {
    let options = activity_options(
      &ActivitySchedule::default(),
      &RetryConfig::default(),
      None,
    );

    assert_eq!(
      options.close_timeouts.start_to_close(),
      Some(Duration::from_secs(30))
    );
    assert_eq!(options.heartbeat_timeout, None);
    let policy = options
      .retry_policy
      .expect("the resolved retry sets a policy");
    assert_eq!(policy.maximum_attempts(), 5);
    assert_eq!(policy.initial_interval(), Duration::from_millis(100));
    assert_eq!(policy.backoff_coefficient(), 2.0);
    assert_eq!(
      policy.maximum_interval(),
      Some(Duration::from_millis(10_000))
    );
  }

  #[test]
  fn llm_options_merge_retry_field_by_field() {
    let default_retry = RetryConfigBuilder::default()
      .initial_interval_ms(500)
      .maximum_interval_ms(Some(30_000))
      .build()
      .expect("no required fields");
    let llm = LlmSettingsBuilder::default()
      .schedule(
        ActivityScheduleBuilder::default()
          .start_to_close_timeout_ms(120_000)
          .retry(
            RetryConfigBuilder::default()
              .maximum_attempts(2)
              .build()
              .expect("no required fields"),
          )
          .build()
          .expect("no required fields"),
      )
      .heartbeat_timeout_ms(5_000)
      .build()
      .expect("no required fields");

    let options = activity_options(
      llm.schedule(),
      &default_retry,
      Some(Duration::from_millis(llm.heartbeat_timeout_ms())),
    );

    assert_eq!(
      options.close_timeouts.start_to_close(),
      Some(Duration::from_secs(120))
    );
    assert_eq!(options.heartbeat_timeout, Some(Duration::from_secs(5)));
    let policy = options
      .retry_policy
      .expect("the resolved retry sets a policy");
    assert_eq!(policy.maximum_attempts(), 2);
    assert_eq!(policy.initial_interval(), Duration::from_millis(500));
    assert_eq!(policy.backoff_coefficient(), 2.0);
    assert_eq!(policy.maximum_interval(), Some(Duration::from_secs(30)));
  }

  #[rstest]
  #[case(Some(4), 4)]
  #[case(None, 16)]
  fn agent_iteration_limit_overrides_the_platform_default(
    #[case] agent_limit: Option<u32>,
    #[case] expected: u32,
  ) {
    let mut builder = AgentBuilder::default();
    builder.id("agent".to_owned());
    builder.instructions("instructions".to_owned());
    if let Some(limit) = agent_limit {
      builder.max_turns(limit);
    }
    let agent = builder.build().expect("agent fields are valid");
    let workflow = WorkflowConfig::default();

    assert_eq!(
      agent.max_turns().unwrap_or_else(|| workflow.max_turns()),
      expected
    );
  }

  const MESSAGE_ID: &str = "01JGFJJZ00AAAAAAAAAAAAAAAA";

  fn assistant_message(text: &str, reasoning: Option<&str>) -> Message {
    let mut content = Vec::new();
    if let Some(reasoning) = reasoning {
      content.push(AssistantContent::reasoning(reasoning));
    }
    content.push(AssistantContent::text(text));
    Message::Assistant(AssistantMessage::new(content))
  }

  async fn append_assistant(
    storage: &InMemoryLogStorage,
    id: &str,
    text: &str,
    reasoning: Option<&str>,
  ) {
    storage
      .append(
        "agent",
        "session",
        vec![
          LogMessage::new_with_id(
            "agent",
            "session",
            assistant_message(text, reasoning),
            id,
          )
          .into(),
        ],
      )
      .await
      .expect("the assistant message is stored");
  }

  fn stopped_result(message_id: Option<&str>) -> AgentLoopResult {
    AgentLoopResult {
      status: AgentStatus::Stopped,
      usage: crate::agent::UsageSummary {
        input_tokens: Some(4),
        ..crate::agent::UsageSummary::default()
      },
      iterations: 1,
      message_id: message_id.map(str::to_owned),
      failure: None,
    }
  }

  fn failed_result() -> AgentLoopResult {
    AgentLoopResult {
      status: AgentStatus::Failed,
      usage: crate::agent::UsageSummary::default(),
      iterations: 0,
      message_id: None,
      failure: Some(AgentFailure {
        stage: FailureStage::Llm,
        cause: "boom".to_owned(),
        max_attempts: Some(2),
      }),
    }
  }

  struct ReadFailingStorage {
    inner: InMemoryLogStorage,
    lookups: AtomicUsize,
  }

  #[async_trait]
  impl LogStorage for ReadFailingStorage {
    async fn append(
      &self,
      agent_id: &str,
      session_id: &str,
      records: Vec<LogRecord>,
    ) -> Result<Vec<AppendOutcome>, LogError> {
      self.inner.append(agent_id, session_id, records).await
    }

    async fn find_active_record(
      &self,
      _agent_id: &str,
      _session_id: &str,
      _record_id: &str,
    ) -> Result<Option<LogRecord>, LogError> {
      self.lookups.fetch_add(1, Ordering::Relaxed);
      Err(LogError::Internal {
        message: "backend unavailable".to_owned(),
      })
    }

    async fn active_records(
      &self,
      agent_id: &str,
      session_id: &str,
    ) -> Result<Vec<LogRecord>, LogError> {
      self.inner.active_records(agent_id, session_id).await
    }

    async fn drain_next_batch(
      &self,
      agent_id: &str,
      session_id: &str,
      batch_index: usize,
    ) -> Result<Option<(usize, Vec<StoredLogMessage>)>, LogError> {
      self
        .inner
        .drain_next_batch(agent_id, session_id, batch_index)
        .await
    }

    async fn delete_session(
      &self,
      agent_id: &str,
      session_id: &str,
    ) -> Result<(), LogError> {
      self.inner.delete_session(agent_id, session_id).await
    }
  }

  #[tokio::test]
  async fn stopped_result_reads_and_projects_the_stored_message() {
    let storage = InMemoryLogStorage::new();
    append_assistant(&storage, MESSAGE_ID, "the answer", Some("thinking"))
      .await;

    let result = resolve_result(
      &storage,
      "agent",
      "session",
      stopped_result(Some(MESSAGE_ID)),
    )
    .await
    .expect("the stored message resolves");

    assert_eq!(result.status, AgentStatus::Stopped);
    assert_eq!(result.usage.input_tokens, Some(4));
    assert_eq!(result.iterations, 1);
    let message = result
      .final_message
      .as_ref()
      .expect("the projection is attached");
    assert_eq!(message.text, "the answer");
    assert_eq!(message.reasoning.as_deref(), Some("thinking"));
    assert!(result.failure.is_none());

    let json = serde_json::to_value(&result).expect("result serializes");
    assert!(json.get("message_id").is_none());
    assert!(json.get("final_message_id").is_none());
    assert!(!format!("{result:?}").contains(MESSAGE_ID));
  }

  #[tokio::test]
  async fn failed_result_ignores_storage() {
    let storage = ReadFailingStorage {
      inner: InMemoryLogStorage::new(),
      lookups: AtomicUsize::new(0),
    };

    let result = resolve_result(&storage, "agent", "session", failed_result())
      .await
      .expect("a loop failure never needs storage");

    assert_eq!(result.status, AgentStatus::Failed);
    assert!(result.final_message.is_none());
    let failure = result.failure.expect("the failure is preserved");
    assert_eq!(failure.stage, FailureStage::Llm);
    assert_eq!(failure.cause, "boom");
    assert_eq!(failure.max_attempts, Some(2));
    assert_eq!(storage.lookups.load(Ordering::Relaxed), 0);
  }

  #[rstest]
  #[case::missing_identifier(None)]
  #[case::missing_record(Some("missing-record"))]
  fn stopped_result_without_a_message_is_a_result_layer_error(
    #[case] message_id: Option<&str>,
  ) {
    futures::executor::block_on(async {
      let storage = InMemoryLogStorage::new();

      let error = resolve_result(
        &storage,
        "agent",
        "session",
        stopped_result(message_id),
      )
      .await
      .expect_err("stopped loops require a readable message");

      assert!(matches!(error, WorkflowError::FinalMessage { .. }));
      let rendered = format!("{error:?} {error}");
      assert!(!rendered.contains(MESSAGE_ID));
      assert!(!rendered.contains("missing-record"));
    });
  }

  #[tokio::test]
  async fn storage_failure_is_a_result_layer_error_not_a_loop_failure() {
    let storage = ReadFailingStorage {
      inner: InMemoryLogStorage::new(),
      lookups: AtomicUsize::new(0),
    };

    let error = resolve_result(
      &storage,
      "agent",
      "session",
      stopped_result(Some(MESSAGE_ID)),
    )
    .await
    .expect_err("a storage failure cannot produce an answer");

    assert!(matches!(error, WorkflowError::FinalMessage { .. }));
    let rendered = format!("{error:?} {error}");
    assert!(!rendered.contains(MESSAGE_ID));
    assert_eq!(storage.lookups.load(Ordering::Relaxed), 1);
  }

  #[tokio::test]
  async fn non_assistant_record_is_a_result_layer_error() {
    let storage = InMemoryLogStorage::new();
    storage
      .append(
        "agent",
        "session",
        vec![
          LogMessage::new_with_id(
            "agent",
            "session",
            Message::user("not an answer"),
            MESSAGE_ID,
          )
          .into(),
        ],
      )
      .await
      .expect("the user message is stored");

    let error = resolve_result(
      &storage,
      "agent",
      "session",
      stopped_result(Some(MESSAGE_ID)),
    )
    .await
    .expect_err("only assistant messages project");

    assert!(matches!(error, WorkflowError::FinalMessage { .. }));
  }

  #[tokio::test]
  async fn old_history_result_resolves_from_the_stored_message() {
    let old = serde_json::json!({
      "status": "stopped",
      "usage": {
        "input_tokens": 4
      },
      "iterations": 1,
      "final_message_id": MESSAGE_ID,
      "final_message": {
        "text": "stale history answer",
        "reasoning": "stale history thinking"
      },
      "failure": null
    });
    let internal: AgentLoopResult =
      serde_json::from_value(old).expect("old histories deserialize");
    let storage = InMemoryLogStorage::new();
    append_assistant(&storage, MESSAGE_ID, "persisted answer", None).await;

    let result = resolve_result(&storage, "agent", "session", internal)
      .await
      .expect("an old history resolves through storage");

    let message = result.final_message.expect("the projection is attached");
    assert_eq!(message.text, "persisted answer");
    assert!(message.reasoning.is_none());
  }

  fn workflow_snapshot() -> ToolSnapshot {
    ToolSnapshot::from_tools_with_policy_for_test(
      vec![
        snapshot_tool_loop(
          "static_safe",
          ToolKind::Activity,
          ConcurrencySpec::Static(Concurrency::Safe),
          true,
        ),
        snapshot_tool_loop(
          "static_unsafe",
          ToolKind::Activity,
          ConcurrencySpec::Static(Concurrency::Unsafe),
          true,
        ),
        snapshot_tool_loop(
          "dynamic",
          ToolKind::Activity,
          ConcurrencySpec::Classified,
          true,
        ),
        snapshot_tool_loop(
          "dynamic_disabled",
          ToolKind::Activity,
          ConcurrencySpec::Classified,
          false,
        ),
        snapshot_tool_loop(
          "workflow_tool",
          ToolKind::Workflow,
          ConcurrencySpec::Static(Concurrency::Unsafe),
          true,
        ),
      ],
      ToolFailurePolicy::Stop,
    )
  }

  fn snapshot_tool_loop(
    name: &str,
    kind: ToolKind,
    concurrency: ConcurrencySpec,
    enabled: bool,
  ) -> crate::tools::catalog::SnapshotTool {
    crate::tools::catalog::snapshot_tool_for_loop_test(
      name,
      kind,
      concurrency,
      Some(crate::tools::Idempotency::Natural),
      enabled,
    )
  }

  fn tool_call(id: &str, name: &str, valid: bool) -> LlmToolCall {
    LlmToolCall {
      id: id.to_owned(),
      name: name.to_owned(),
      valid,
    }
  }

  #[test]
  fn classification_requests_only_include_dynamic_valid_enabled_calls() {
    let snapshot = workflow_snapshot();
    let calls = vec![
      tool_call("call-static-safe", "static_safe", true),
      tool_call("call-static-unsafe", "static_unsafe", true),
      tool_call("call-dynamic", "dynamic", true),
      tool_call("call-dynamic-invalid", "dynamic", false),
      tool_call("call-dynamic-disabled", "dynamic_disabled", true),
      tool_call("call-workflow", "workflow_tool", true),
      tool_call("call-unknown", "missing", true),
    ];

    let requests = classification_requests(&snapshot, &calls);

    assert_eq!(
      requests.len(),
      1,
      "only the valid enabled dynamic call is classified"
    );
    let request = requests.first().expect("one classification request");
    assert_eq!(request.call_id(), "call-dynamic");
    assert_eq!(request.tool_name(), "dynamic");
    let rendered = serde_json::to_string(&requests).expect("requests encode");
    assert!(!rendered.contains("args"));
    assert!(!rendered.contains("static_safe"));
  }

  #[test]
  fn plan_tool_batch_maps_prechecks_classes_and_barrier_blocks() {
    use crate::tools::{
      activities::classification::{
        ClassifiedCall, ClassifiedConcurrency, ToolClassificationOutput,
      },
      batch::{BatchBlockKind, CallClass, CallPlanState},
    };
    let snapshot = workflow_snapshot();
    let calls = vec![
      tool_call("call-safe", "dynamic", true),
      tool_call("call-unsafe", "dynamic", true),
      tool_call("call-failed", "dynamic", true),
      tool_call("call-missing-class", "dynamic", true),
      tool_call("call-static-safe", "static_safe", true),
      tool_call("call-static-unsafe", "static_unsafe", true),
      tool_call("call-workflow", "workflow_tool", true),
      tool_call("call-disabled", "dynamic_disabled", true),
      tool_call("call-invalid", "static_safe", false),
      tool_call("call-unknown", "missing", true),
    ];
    let classification = ToolClassificationOutput::new(vec![
      ClassifiedCall::new("call-safe", ClassifiedConcurrency::Safe),
      ClassifiedCall::new("call-unsafe", ClassifiedConcurrency::Unsafe),
      ClassifiedCall::new(
        "call-failed",
        ClassifiedConcurrency::ClassificationFailed,
      ),
    ]);

    let plan = plan_tool_batch(&snapshot, &calls, Some(&classification));

    assert_eq!(plan.policy(), ToolFailurePolicy::Stop);
    assert_eq!(
      plan.states(),
      [
        CallPlanState::Ready(CallClass::ParallelActivity),
        CallPlanState::Ready(CallClass::BarrierActivity),
        CallPlanState::PrecheckFailed(
          crate::tools::batch::BatchPrecheck::ClassificationFailed
        ),
        CallPlanState::PrecheckFailed(
          crate::tools::batch::BatchPrecheck::ClassificationFailed
        ),
        CallPlanState::Ready(CallClass::ParallelActivity),
        CallPlanState::Ready(CallClass::BarrierActivity),
        CallPlanState::Ready(CallClass::BarrierWorkflow),
        CallPlanState::PrecheckFailed(
          crate::tools::batch::BatchPrecheck::Disabled
        ),
        CallPlanState::PrecheckFailed(
          crate::tools::batch::BatchPrecheck::InvalidArguments
        ),
        CallPlanState::PrecheckFailed(
          crate::tools::batch::BatchPrecheck::UnknownTool
        ),
      ]
    );
    let blocks: Vec<(BatchBlockKind, Vec<usize>)> = plan
      .blocks()
      .iter()
      .map(|block| (block.kind(), block.calls().to_vec()))
      .collect();
    assert_eq!(
      blocks,
      vec![
        (BatchBlockKind::Parallel, vec![0]),
        (BatchBlockKind::Barrier, vec![1]),
        (BatchBlockKind::Parallel, vec![2, 3, 4]),
        (BatchBlockKind::Barrier, vec![5]),
        (BatchBlockKind::Barrier, vec![6]),
        (BatchBlockKind::Parallel, vec![7, 8, 9]),
      ]
    );
    assert_eq!(
      snapshot
        .tool("dynamic")
        .map(crate::tools::catalog::SnapshotTool::concurrency),
      Some(ConcurrencySpec::Classified)
    );
    assert_eq!(
      snapshot
        .tool("workflow_tool")
        .map(crate::tools::catalog::SnapshotTool::kind),
      Some(ToolKind::Workflow)
    );
    assert_eq!(
      snapshot
        .tool("static_safe")
        .map(crate::tools::catalog::SnapshotTool::concurrency),
      Some(ConcurrencySpec::Static(Concurrency::Safe))
    );
  }

  #[test]
  fn old_turn_without_tool_snapshot_clears_calls_and_stops() {
    let mut output = LlmTurnOutput {
      message_id: Some("01JGFJJZ00AAAAAAAAAAAAAAAA".to_owned()),
      calls: vec![tool_call("call-1", "search", true)],
      ..LlmTurnOutput::default()
    };

    normalize_turn_output(&mut output, true);

    assert_eq!(output.calls, Vec::<LlmToolCall>::new());
    let mut kept = LlmTurnOutput {
      calls: vec![tool_call("call-1", "search", true)],
      ..LlmTurnOutput::default()
    };
    normalize_turn_output(&mut kept, false);
    assert_eq!(kept.calls.len(), 1);
  }
  #[test]
  fn workflow_emitter_guide_example_compiles() {
    let resolved_stream =
      ResolvedStreamConfig::from_config(&StreamConfig::default())
        .expect("stream defaults are valid");
    let resolved_publish = resolve_publish(
      &PublishSettings::default(),
      resolved_stream.max_window(),
      &RetryConfig::default(),
    )
    .expect("publish defaults are valid");
    let now_ms = 1_700_000_000_000;
    let agent_id = "agent-1";
    let session_id = "session-1";
    let mut ids = WorkflowIdGenerator::default();
    let emission_id = ids
      .next(now_ms, 7)
      .expect("emission identifier fits in the ULID space");
    let input = build_publish_input(
      crate::stream::Source::new(agent_id, session_id),
      emission_id,
      "system.ready",
      serde_json::json!({ "ready": true }),
      now_ms,
      EmitOptions::new(),
      &resolved_stream,
    );
    let publish_options = publish_activity_options(&resolved_publish);

    assert_eq!(input.envelope().kind(), "system.ready");
    assert_eq!(input.envelope().source().agent_id(), agent_id);
    assert_eq!(input.envelope().source().session_id(), session_id);
    assert_eq!(input.envelope().occurred_at(), now_ms);
    assert_eq!(
      publish_options.close_timeouts.start_to_close(),
      Some(Duration::from_secs(35))
    );
  }

  #[test]
  fn workflow_emission_identity_is_deterministic_across_replays() {
    let stream = StreamConfig::default();
    let resolved =
      ResolvedStreamConfig::from_config(&stream).expect("defaults are valid");
    let options = EmitOptions::new();
    let body = serde_json::json!({"status": "ready"});

    let source = crate::stream::Source::new("agent", "session");
    let first = build_publish_input(
      source.clone(),
      "01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
      "system.ready",
      body.clone(),
      1_700_000_000_000,
      options.clone(),
      &resolved,
    );
    let second = build_publish_input(
      source,
      "01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
      "system.ready",
      body,
      1_700_000_000_000,
      options,
      &resolved,
    );

    assert_eq!(first.envelope().event_id(), second.envelope().event_id());
    assert_eq!(first.policy(), second.policy());
    assert_eq!(first.window(), second.window());
    assert_eq!(first.envelope().kind(), "system.ready");
    assert_eq!(first.envelope().source().agent_id(), "agent");
    assert_eq!(first.envelope().source().session_id(), "session");
    assert_eq!(first.envelope().occurred_at(), 1_700_000_000_000);
    assert!(first.envelope().chunk().is_none());
    assert_eq!(first.window().millis(), 30_000);
    let policy = first
      .policy()
      .to_policy()
      .expect("snapshot policy is valid");
    assert_eq!(policy.window().millis(), 30_000);
    assert_eq!(policy.initial_wait(), Duration::from_millis(100));
    let serialized =
      serde_json::to_value(&first).expect("publish input serializes");
    assert_eq!(
      serialized
        .get("envelope")
        .and_then(|value| value.get("event_id"))
        .and_then(serde_json::Value::as_str),
      Some(first.envelope().event_id().as_str())
    );
  }

  #[test]
  fn workflow_id_sequence_is_shared_and_replay_safe() {
    fn sequence() -> (String, String) {
      let mut generator = WorkflowIdGenerator::default();
      let message = generator
        .next(10, 20)
        .expect("message identifier fits in the ULID space");
      let emission = generator
        .next(10, 20)
        .expect("emission identifier fits in the ULID space");
      (message, emission)
    }

    let first = sequence();
    let second = sequence();

    assert_eq!(first, second);
    assert_ne!(first.0, first.1);
    assert!(first.1 > first.0);
  }

  #[test]
  fn publish_activity_defaults_and_overrides_resolve_with_options() {
    let window =
      crate::stream::RetryWindow::from_millis(30_000).expect("positive window");
    let default = resolve_publish(
      &PublishSettings::default(),
      window,
      &RetryConfig::default(),
    )
    .expect("default publish settings are valid");
    let options = publish_activity_options(&default);

    assert_eq!(
      options.close_timeouts.start_to_close(),
      Some(Duration::from_secs(35))
    );
    assert_eq!(
      options.heartbeat_timeout,
      Some(Duration::from_millis(17_500))
    );
    assert_eq!(
      options
        .retry_policy
        .expect("retry policy is set")
        .maximum_attempts(),
      5
    );

    let override_settings = PublishSettingsBuilder::default()
      .schedule(
        PublishScheduleBuilder::default()
          .start_to_close_timeout_ms(50_000)
          .schedule_to_close_timeout_ms(80_000)
          .retry(
            RetryConfigBuilder::default()
              .maximum_attempts(2)
              .build()
              .expect("retry builds"),
          )
          .build()
          .expect("schedule builds"),
      )
      .heartbeat_timeout_ms(10_000)
      .build()
      .expect("publish settings build");
    let resolved_override =
      resolve_publish(&override_settings, window, &RetryConfig::default())
        .expect("override publish settings are valid");
    let override_options = publish_activity_options(&resolved_override);

    assert_eq!(
      override_options.close_timeouts.start_to_close(),
      Some(Duration::from_secs(50))
    );
    assert_eq!(
      override_options.close_timeouts.schedule_to_close(),
      Some(Duration::from_secs(80))
    );
    assert_eq!(
      override_options.heartbeat_timeout,
      Some(Duration::from_secs(10))
    );
    assert_eq!(
      override_options
        .retry_policy
        .expect("retry policy is set")
        .maximum_attempts(),
      2
    );

    let invalid = PublishSettingsBuilder::default()
      .heartbeat_timeout_ms(35_000)
      .build()
      .expect("publish settings build");
    let error = resolve_publish(&invalid, window, &RetryConfig::default())
      .expect_err("heartbeat must be below start-to-close");
    assert!(
      error.to_string().contains("heartbeat_timeout_ms"),
      "{error}"
    );
  }

  #[test]
  fn system_event_failure_is_logged_without_body_and_continues() {
    let (_guard, collector) = crate::agent::test_support::capture();

    handle_system_event_outcome(
      "agent-1",
      "session-1",
      "event-1",
      "system.ready",
      true,
    );
    handle_system_event_outcome(
      "agent-1",
      "session-1",
      "event-2",
      "system.ready",
      false,
    );

    let failure = collector
      .events()
      .into_iter()
      .find(|event| event.message == "system event emission failed")
      .expect("the failure is logged");
    assert_eq!(failure.field("agent_id"), Some("agent-1"));
    assert_eq!(failure.field("session_id"), Some("session-1"));
    assert_eq!(failure.field("event_id"), Some("event-1"));
    assert_eq!(failure.field("kind"), Some("system.ready"));
    assert_eq!(failure.field("classification"), Some("publish_failed"));
    assert!(failure.field("body").is_none());
  }

  #[test]
  fn old_input_without_stream_and_publish_uses_defaults() {
    let input = serde_json::from_value::<AgentLoopInput>(serde_json::json!({
      "agent_id": "agent-a",
      "session_id": "session-1",
      "preamble_schedule": {}
    }))
    .expect("old histories still deserialize");

    assert_eq!(input.stream, StreamConfig::default());
    assert_eq!(input.publish, PublishSettings::default());
  }

  #[test]
  fn runtime_snapshot_resolves_stream_and_publish_from_input() {
    let input = AgentLoopInput::new(
      "agent".to_owned(),
      "session".to_owned(),
      ActivitySchedule::default(),
      LlmSettings::default(),
      2,
      RetryConfig::default(),
    )
    .with_stream(StreamConfig::default())
    .with_publish(PublishSettings::default());
    let runtime =
      AgentLoopRuntime::new(input, "run".to_owned()).expect("snapshot valid");

    assert_eq!(runtime.resolved_stream.window().millis(), 30_000);
    assert_eq!(runtime.publish.start_to_close_timeout_ms, 35_000);
    assert_eq!(runtime.publish.heartbeat_timeout_ms, 17_500);
  }
}
