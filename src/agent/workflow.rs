//! Temporal workflow that runs one agent loop.
//!
//! The workflow is deterministic: it only forwards the values it received in
//! [`AgentLoopInput`] and schedules the preamble activity. It never reads the
//! clock, performs I/O, or derives identifiers; `agent_id`, `session_id`,
//! `message_id`, and the activity schedule were computed once by
//! [`AgentPlatform::run`] and are recorded in the workflow's Event History.
//!
//! The workflow type name and the activity name are history contracts. Renaming
//! them, reordering commands, or changing the input shape requires Temporal's
//! patching support for executions that are still open.
//!
//! The loop ends after the preamble for now. Conversation turns will be added
//! later through signals and updates, which do not change how `run` starts the
//! workflow.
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
//! Temporal's lifecycle management. The loop currently ends after writing
//! the preamble; future conversation input will arrive through Temporal
//! signals and updates.
//!
//! The client starts workflows using the platform's task queue; the matching
//! [`crate::agent::Worker`] polls that queue and owns the activity
//! registrations and dependencies.

#![expect(
  unreachable_pub,
  clippy::future_not_send,
  clippy::needless_pass_by_ref_mut,
  reason = "the Temporal workflow macro and SDK require public interface types \
            and mutable workflow context signatures within the crate-private \
            workflow module"
)]

use std::{fmt, time::Duration};

use serde::{Deserialize, Serialize};
use temporalio_client::{
  Client, RetryPolicy, WorkflowGetResultOptions, WorkflowHandle,
  WorkflowIdConflictPolicy, WorkflowStartOptions,
};
use temporalio_sdk::{
  ActivityCloseTimeouts, ActivityOptions, WorkflowContext, WorkflowContextView,
  WorkflowResult,
  workflows::{workflow, workflow_methods},
};
use temporalio_workflow::common::HasWorkflowDefinition;
use tracing::Instrument as _;

use crate::{
  agent::{
    Agent,
    activities::preamble::{LogPreambleInput, PreambleActivities},
    error::WorkflowError,
    platform::AgentPlatform,
    runtime_config::{
      ActivitySchedule, IdConflictPolicy, RetryConfig, WorkflowConfig,
    },
  },
  identity::{AgentId, SessionId, generate_id},
};

/// Input of the agent-loop workflow.
///
/// Every field is deterministic and was computed by the client. Temporal
/// records them in the `WorkflowExecutionStarted` event, so a replay does not
/// recompute anything.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AgentLoopInput {
  agent_id: AgentId,
  session_id: SessionId,
  preamble_schedule: ActivitySchedule,
}

impl AgentLoopInput {
  /// Builds the workflow input from values computed once by the client.
  pub(crate) const fn new(
    agent_id: AgentId,
    session_id: SessionId,
    preamble_schedule: ActivitySchedule,
  ) -> Self {
    Self {
      agent_id,
      session_id,
      preamble_schedule,
    }
  }
}

/// Workflow that runs one agent loop.
#[workflow]
#[derive(Debug)]
pub struct AgentLoop {
  agent_id: AgentId,
  session_id: SessionId,
  preamble_schedule: ActivitySchedule,
}

#[workflow_methods]
impl AgentLoop {
  /// Reconstructs the workflow state from its recorded input.
  #[init]
  pub fn new(_ctx: &WorkflowContextView, input: AgentLoopInput) -> Self {
    Self {
      agent_id: input.agent_id,
      session_id: input.session_id,
      preamble_schedule: input.preamble_schedule,
    }
  }

  /// Stores the agent preamble and ends the current phase.
  ///
  /// The strings and the schedule are cloned out of the state because the
  /// borrow cannot cross the activity await; the schedule is a small owned
  /// value.
  ///
  /// # Errors
  ///
  /// Returns the activity error when the preamble cannot be stored after the
  /// configured retries.
  #[run]
  pub async fn run(ctx: &mut WorkflowContext<Self>) -> WorkflowResult<()> {
    let (agent_id, session_id, schedule) = ctx.state(|state| {
      (
        state.agent_id.clone(),
        state.session_id.clone(),
        state.preamble_schedule.clone(),
      )
    });

    ctx
      .execute_activity(
        PreambleActivities::log_preamble,
        LogPreambleInput::new(agent_id, session_id),
        activity_options(&schedule),
      )
      .await?;

    Ok(())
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
  pub async fn result(&self) -> Result<(), WorkflowError> {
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
    let schedule = config.activities().preamble().schedule();
    let mut started = Vec::with_capacity(agents.len());

    for agent in agents {
      let agent_id = agent.id().to_owned();
      let session_id = generate_id();
      let input = AgentLoopInput::new(
        agent_id.clone(),
        session_id.clone(),
        schedule.clone(),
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

/// Builds the activity options from the recorded schedule.
fn activity_options(schedule: &ActivitySchedule) -> ActivityOptions {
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
    .retry_policy(retry_policy(schedule.retry()))
    .build()
}

/// Converts the recorded retry configuration into a Temporal policy.
fn retry_policy(config: &RetryConfig) -> RetryPolicy {
  RetryPolicy::builder()
    .maximum_attempts(config.maximum_attempts())
    .initial_interval(Duration::from_millis(config.initial_interval_ms()))
    .backoff_coefficient(config.backoff_coefficient())
    .maybe_maximum_interval(
      config.maximum_interval_ms().map(Duration::from_millis),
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
  use super::*;
  use crate::agent::AgentBuilder;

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
    );
    let serialized = serde_json::to_value(&input).expect("input serializes");
    let restored: AgentLoopInput =
      serde_json::from_value(serialized).expect("input deserializes");

    assert_eq!(restored, input);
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
    let options = activity_options(&ActivitySchedule::default());

    assert_eq!(
      options.close_timeouts.start_to_close(),
      Some(Duration::from_secs(30))
    );
    let policy = options
      .retry_policy
      .expect("the default schedule sets a retry policy");
    assert_eq!(policy.maximum_attempts(), 5);
    assert_eq!(policy.initial_interval(), Duration::from_millis(100));
    assert_eq!(policy.backoff_coefficient(), 2.0);
    assert_eq!(
      policy.maximum_interval(),
      Some(Duration::from_millis(10_000))
    );
  }
}
