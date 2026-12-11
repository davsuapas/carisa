//! Temporal workflow that runs one agent loop.
//!
//! The workflow is deterministic: it only forwards the values it received in
//! [`AgentLoopInput`] and executes activities. The loop itself is a state
//! machine ([`AgentLoopMachine`]) whose pure transition is applied to the
//! result of each activity. Message IDs use Temporal's workflow time and
//! random generator, with a workflow-state monotonic ULID cursor; they never
//! use wall-clock time or process randomness. `agent_id`, `session_id`, the
//! schedules, retry defaults, and turn limit were computed once by
//! [`AgentPlatform::run`] and are recorded in Event History.
//!
//! # History contract
//!
//! The preamble activity stores the system message in its own partition. The
//! completion activity reads the active conversation partition, so every
//! request carries the preamble once followed by the stored turns. A turn
//! returns only the projection of its final message; the raw rig message stays
//! in storage and is referenced by identifier, which keeps the Event History
//! small. A turn is always final: a response that requests tools fails the
//! activity instead of scheduling another round.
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

#![expect(
  unreachable_pub,
  clippy::future_not_send,
  clippy::needless_pass_by_ref_mut,
  reason = "the Temporal workflow macro and SDK require public interface types \
            and mutable workflow context signatures within the crate-private \
            workflow module"
)]

use std::{
  fmt,
  time::{Duration, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use temporalio_client::{
  Client, RetryPolicy, WorkflowGetResultOptions, WorkflowHandle,
  WorkflowIdConflictPolicy, WorkflowStartOptions,
};
use temporalio_sdk::{
  ActivityCloseTimeouts, ActivityOptions, ApplicationFailure, WorkflowContext,
  WorkflowContextView, WorkflowResult,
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
    },
    error::WorkflowError,
    machine::{
      AgentEvent, AgentLoopMachine, LoopAction, trace_failure, trace_stop,
      trace_transition,
    },
    platform::AgentPlatform,
    runtime_config::{
      ActivitySchedule, DEFAULT_MAX_TURNS, IdConflictPolicy, LlmSettings,
      ResolvedRetry, RetryConfig, WorkflowConfig, resolve_retry,
    },
  },
  identity::{AgentId, SessionId, generate_id, next_ulid},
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
}

/// Turn limit an old workflow input falls back to.
const fn default_max_turns() -> u32 {
  DEFAULT_MAX_TURNS
}

impl AgentLoopInput {
  /// Builds the workflow input from values computed once by the client.
  pub(crate) const fn new(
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
    }
  }
}

/// Workflow that runs one agent loop.
#[workflow]
#[derive(Debug)]
pub struct AgentLoop {
  machine: AgentLoopMachine,
  preamble_schedule: ActivitySchedule,
  llm: LlmSettings,
  default_retry: RetryConfig,
  message_ids: WorkflowMessageIdGenerator,
}

/// Monotonic ULID state shared by every message stored by this workflow.
#[derive(Debug, Default)]
struct WorkflowMessageIdGenerator {
  last: Option<Ulid>,
}

impl WorkflowMessageIdGenerator {
  /// Generates and remembers the next message ID.
  fn next(&mut self, now_ms: u64, entropy: u128) -> Option<String> {
    let id = next_ulid(self.last, now_ms, entropy)?;
    self.last = Some(id);
    Some(id.to_string())
  }
}

#[workflow_methods]
impl AgentLoop {
  /// Reconstructs the workflow state from its recorded input.
  #[init]
  pub fn new(ctx: &WorkflowContextView, input: AgentLoopInput) -> Self {
    let machine = AgentLoopMachine::new(
      input.agent_id,
      input.session_id,
      ctx.run_id().to_owned(),
      0,
      input.max_turns,
    );

    Self {
      machine,
      preamble_schedule: input.preamble_schedule,
      llm: input.llm,
      default_retry: input.default_retry,
      message_ids: WorkflowMessageIdGenerator::default(),
    }
  }

  /// Stores the preamble, runs completion turns, and returns the result.
  ///
  /// Activity failures are applied as `Failed` events instead of propagating
  /// with `?`, so the machine always produces an [`AgentResult`].
  #[run]
  pub async fn run(
    ctx: &mut WorkflowContext<Self>,
  ) -> WorkflowResult<AgentResult> {
    loop {
      let action = ctx.state_mut(|state| state.machine.next_action());
      match action {
        LoopAction::Transition(event) => {
          let transition = ctx.state_mut(|state| state.machine.apply(event));
          if !ctx.is_replaying() {
            ctx.state(|state| {
              trace_transition(&state.machine.trace_context(), &transition);
            });
          }
        }
        LoopAction::StorePreamble => {
          let message_id = next_workflow_message_id(ctx)?;
          let (input, schedule, default_retry) = ctx.state(|state| {
            let machine = &state.machine;
            (
              LogPreambleInput::new(
                machine.agent_id().to_owned(),
                machine.session_id().to_owned(),
                machine.run_id().to_owned(),
                message_id,
              ),
              state.preamble_schedule.clone(),
              state.default_retry.clone(),
            )
          });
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
          apply_traced(ctx, event);
        }
        LoopAction::CallLlm => {
          let message_id = next_workflow_message_id(ctx)?;
          let input = ctx.state(|state| state.machine.turn_input(message_id));
          let (schedule, default_retry, heartbeat) = ctx.state(|state| {
            (
              state.llm.schedule().clone(),
              state.default_retry.clone(),
              Duration::from_millis(state.llm.heartbeat_timeout_ms()),
            )
          });
          let max_attempts =
            resolve_retry(schedule.retry(), &default_retry).maximum_attempts;
          let result = ctx
            .execute_activity(
              LlmActivities::call_llm,
              input,
              activity_options(&schedule, &default_retry, Some(heartbeat)),
            )
            .await;
          let event = match result {
            Ok(output) => AgentEvent::LlmDone(output),
            Err(error) => AgentEvent::Failed(AgentFailure {
              stage: FailureStage::Llm,
              cause: error.to_string(),
              max_attempts: Some(max_attempts),
            }),
          };
          apply_traced(ctx, event);
        }
        LoopAction::Finish(result) => {
          if !ctx.is_replaying() {
            ctx.state(|state| {
              let trace = state.machine.trace_context();
              if result.status == AgentStatus::Stopped {
                trace_stop(&trace, &result);
              }
              if let Some(failure) = &result.failure {
                trace_failure(&trace, failure);
              }
            });
          }
          return Ok(result);
        }
      }
    }
  }
}

/// Generates a storage message ID from Temporal's replay-safe sources.
fn next_workflow_message_id(
  ctx: &mut WorkflowContext<AgentLoop>,
) -> WorkflowResult<String> {
  let workflow_time = ctx.workflow_time().ok_or_else(|| {
    ApplicationFailure::new("Temporal workflow time is unavailable")
  })?;
  let now_ms = workflow_time
    .duration_since(UNIX_EPOCH)
    .map_err(|_| ApplicationFailure::new("workflow time predates Unix epoch"))?
    .as_millis();
  let now_ms = u64::try_from(now_ms)
    .map_err(|_| ApplicationFailure::new("workflow time exceeds ULID range"))?;
  let entropy = ctx.random::<u128>();

  Ok(
    ctx
      .state_mut(|state| state.message_ids.next(now_ms, entropy))
      .ok_or_else(|| {
        ApplicationFailure::new("message ID ULID space exhausted")
      })?,
  )
}

/// Applies `event` and traces the resulting transition unless replaying.
fn apply_traced(ctx: &mut WorkflowContext<AgentLoop>, event: AgentEvent) {
  let transition = ctx.state_mut(|state| state.machine.apply(event));
  if !ctx.is_replaying() {
    ctx.state(|state| {
      trace_transition(&state.machine.trace_context(), &transition);
    });
  }
}

/// Handle to a started agent loop.
pub struct StartedAgentLoop {
  agent_id: AgentId,
  handle: WorkflowHandle<Client, <AgentLoop as HasWorkflowDefinition>::Run>,
}

impl StartedAgentLoop {
  /// Wraps a started workflow handle.
  const fn new(
    agent_id: AgentId,
    handle: WorkflowHandle<Client, <AgentLoop as HasWorkflowDefinition>::Run>,
  ) -> Self {
    Self { agent_id, handle }
  }

  /// Returns the agent identifier.
  pub fn agent_id(&self) -> &str {
    &self.agent_id
  }

  /// Waits for the workflow to finish.
  ///
  /// # Errors
  ///
  /// [`WorkflowError::Result`] when the execution fails, is cancelled, or is
  /// terminated.
  pub async fn result(&self) -> Result<AgentResult, WorkflowError> {
    self
      .handle
      .get_result(WorkflowGetResultOptions::default())
      .await
      .map_err(|source| WorkflowError::Result {
        agent_id: self.agent_id.clone(),
        source,
      })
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
    config.validate()?;

    if agents.is_empty() {
      return Err(WorkflowError::invalid(
        "agents",
        "no agents are configured on the platform",
      ));
    }

    let workflow = config.workflow();
    let activities = config.activities();
    let schedule = activities.preamble().schedule();
    let mut started = Vec::with_capacity(agents.len());

    for agent in agents {
      let agent_id = agent.id().to_owned();
      let session_id = generate_id();
      let max_turns = agent.max_turns().unwrap_or_else(|| workflow.max_turns());
      let input = AgentLoopInput::new(
        agent_id.clone(),
        session_id.clone(),
        schedule.clone(),
        activities.llm().clone(),
        max_turns,
        activities.default_retry().clone(),
      );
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
              error = %source,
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

      started.push(StartedAgentLoop::new(agent_id, handle));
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
  let start_to_close =
    Duration::from_millis(schedule.start_to_close_timeout_ms());
  let close_timeouts = schedule.schedule_to_close_timeout_ms().map_or_else(
    || ActivityCloseTimeouts::StartToClose(start_to_close),
    |total| ActivityCloseTimeouts::ScheduleAndStartToClose {
      schedule_to_close: Duration::from_millis(total),
      start_to_close,
    },
  );
  let retry = resolve_retry(schedule.retry(), default_retry);

  ActivityOptions::with_close_timeouts(close_timeouts)
    .retry_policy(retry_policy(&retry))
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
  use rstest::rstest;

  use super::*;
  use crate::agent::AgentBuilder;
  use crate::agent::runtime_config::{
    ActivityScheduleBuilder, LlmSettingsBuilder, RetryConfigBuilder,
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
}
