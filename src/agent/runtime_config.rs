//! Runtime configuration for the Temporal agent loop.
//!
//! The configuration is grouped by the role that consumes each category:
//!
//! - [`WorkerConfig`]: what a platform's worker needs to poll (task queue and
//!   workflow cache).
//! - [`WorkflowConfig`]: how the client starts a workflow (timeouts and
//!   identifier conflict policy).
//! - [`ActivitiesConfig`]: Temporal scheduling attributes for each activity.
//!
//! The distinction matters. Temporal records the scheduling attributes in the
//! workflow's Event History because the server needs them to retry the
//! activity, so they travel in the workflow input.
//!
//! Each [`AgentPlatform`](super::AgentPlatform) configures one task queue.
//! Its [`super::Worker`] polls that queue, and a [`super::WorkerSet`] requires
//! every worker it runs to use a distinct queue.
//!
//! The whole object is injected into
//! [`AgentPlatformBuilder`](crate::agent::AgentPlatformBuilder) through the
//! `runtime` setter or the `agent_runtime` section of the JSON file.

use derive_builder::Builder;
use serde::{Deserialize, Serialize};

use super::error::PlatformError;

/// Default task queue used when the configuration omits one.
const DEFAULT_TASK_QUEUE: &str = "carisa-agents";
/// Default workflow cache size.
const DEFAULT_MAX_CACHED_WORKFLOWS: usize = 1_000;
/// Default timeout for a single workflow task.
const DEFAULT_TASK_TIMEOUT_MS: u64 = 10_000;
/// Default run timeout.
const DEFAULT_RUN_TIMEOUT_MS: u64 = 86_400_000;
/// Default timeout for one preamble activity attempt.
const DEFAULT_START_TO_CLOSE_TIMEOUT_MS: u64 = 30_000;
/// Default number of activity attempts.
const DEFAULT_MAXIMUM_ATTEMPTS: u32 = 5;
/// Default first retry interval.
const DEFAULT_INITIAL_INTERVAL_MS: u64 = 100;
/// Default retry backoff multiplier.
const DEFAULT_BACKOFF_COEFFICIENT: f64 = 2.0;
/// Default maximum retry interval.
const DEFAULT_MAXIMUM_INTERVAL_MS: u64 = 10_000;

/// Complete runtime configuration for the agent loop.
#[derive(Builder, Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[builder(pattern = "owned", derive(Clone, Debug))]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct AgentRuntimeConfig {
  /// Worker settings.
  #[builder(default)]
  worker: WorkerConfig,
  /// Workflow start settings.
  #[builder(default)]
  workflow: WorkflowConfig,
  /// One entry per activity.
  #[builder(default)]
  activities: ActivitiesConfig,
}

impl AgentRuntimeConfig {
  /// Returns the worker settings.
  pub const fn worker(&self) -> &WorkerConfig {
    &self.worker
  }

  /// Returns the workflow start settings.
  pub const fn workflow(&self) -> &WorkflowConfig {
    &self.workflow
  }

  /// Returns the per-activity configuration.
  pub const fn activities(&self) -> &ActivitiesConfig {
    &self.activities
  }

  /// Validates every category, reporting the offending configuration path.
  ///
  /// # Errors
  ///
  /// [`PlatformError::Invalid`] for an empty task queue, a non-positive
  /// timeout, an out-of-range retry interval, or a retry count below one.
  pub(crate) fn validate(&self) -> Result<(), PlatformError> {
    if self.worker.task_queue.trim().is_empty() {
      return Err(PlatformError::invalid(
        "agent_runtime.worker.task_queue",
        "must not be empty",
      ));
    }

    validate_timeout(
      "agent_runtime.workflow.task_timeout_ms",
      self.workflow.task_timeout_ms,
    )?;
    validate_timeout(
      "agent_runtime.workflow.run_timeout_ms",
      self.workflow.run_timeout_ms,
    )?;
    validate_timeout(
      "agent_runtime.workflow.execution_timeout_ms",
      self.workflow.execution_timeout_ms,
    )?;

    let schedule = &self.activities.preamble.schedule;
    let path = "agent_runtime.activities.preamble.schedule";
    if schedule.start_to_close_timeout_ms == 0 {
      return Err(PlatformError::invalid(
        format!("{path}.start_to_close_timeout_ms"),
        "must be greater than zero",
      ));
    }
    if let Some(total) = schedule.schedule_to_close_timeout_ms
      && total < schedule.start_to_close_timeout_ms
    {
      return Err(PlatformError::invalid(
        format!("{path}.schedule_to_close_timeout_ms"),
        "must be at least the start-to-close timeout",
      ));
    }

    let retry = &schedule.retry;
    let retry_path = format!("{path}.retry");
    if retry.maximum_attempts == 0 {
      return Err(PlatformError::invalid(
        format!("{retry_path}.maximum_attempts"),
        "must be at least 1",
      ));
    }
    if retry.initial_interval_ms == 0 {
      return Err(PlatformError::invalid(
        format!("{retry_path}.initial_interval_ms"),
        "must be greater than zero",
      ));
    }
    if !retry.backoff_coefficient.is_finite() || retry.backoff_coefficient < 1.0
    {
      return Err(PlatformError::invalid(
        format!("{retry_path}.backoff_coefficient"),
        "must be finite and at least 1.0",
      ));
    }
    if let Some(maximum) = retry.maximum_interval_ms
      && maximum < retry.initial_interval_ms
    {
      return Err(PlatformError::invalid(
        format!("{retry_path}.maximum_interval_ms"),
        "must be at least the initial interval",
      ));
    }

    Ok(())
  }
}

/// Settings the worker needs to poll the task queue.
#[derive(Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[builder(pattern = "owned", derive(Clone, Debug))]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct WorkerConfig {
  /// Task queue shared by the workflow and its activities.
  #[builder(default = "DEFAULT_TASK_QUEUE.to_owned()")]
  task_queue: String,
  /// Maximum number of workflows kept in the Temporal worker cache.
  ///
  /// [`Worker`](super::Worker) applies this value to the SDK worker options.
  #[builder(default = "DEFAULT_MAX_CACHED_WORKFLOWS")]
  max_cached_workflows: usize,
}

impl Default for WorkerConfig {
  fn default() -> Self {
    Self {
      task_queue: DEFAULT_TASK_QUEUE.to_owned(),
      max_cached_workflows: DEFAULT_MAX_CACHED_WORKFLOWS,
    }
  }
}

impl WorkerConfig {
  /// Returns the task queue.
  pub fn task_queue(&self) -> &str {
    &self.task_queue
  }

  /// Returns the maximum number of cached workflows.
  pub const fn max_cached_workflows(&self) -> usize {
    self.max_cached_workflows
  }
}

/// Settings used by the client when it starts a workflow.
#[derive(Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[builder(pattern = "owned", derive(Clone, Debug))]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct WorkflowConfig {
  /// Timeout for a single workflow task.
  #[builder(default = "Some(DEFAULT_TASK_TIMEOUT_MS)")]
  task_timeout_ms: Option<u64>,
  /// Timeout for a whole workflow run.
  #[builder(default = "Some(DEFAULT_RUN_TIMEOUT_MS)")]
  run_timeout_ms: Option<u64>,
  /// Timeout for the whole execution, if any.
  #[builder(default)]
  execution_timeout_ms: Option<u64>,
  /// How to resolve an identifier that a running workflow already uses.
  #[builder(default)]
  id_conflict_policy: IdConflictPolicy,
}

impl Default for WorkflowConfig {
  fn default() -> Self {
    Self {
      task_timeout_ms: Some(DEFAULT_TASK_TIMEOUT_MS),
      run_timeout_ms: Some(DEFAULT_RUN_TIMEOUT_MS),
      execution_timeout_ms: None,
      id_conflict_policy: IdConflictPolicy::default(),
    }
  }
}

impl WorkflowConfig {
  /// Returns the workflow-task timeout.
  pub const fn task_timeout_ms(&self) -> Option<u64> {
    self.task_timeout_ms
  }

  /// Returns the run timeout.
  pub const fn run_timeout_ms(&self) -> Option<u64> {
    self.run_timeout_ms
  }

  /// Returns the execution timeout.
  pub const fn execution_timeout_ms(&self) -> Option<u64> {
    self.execution_timeout_ms
  }

  /// Returns the identifier conflict policy.
  pub const fn id_conflict_policy(&self) -> IdConflictPolicy {
    self.id_conflict_policy
  }
}

/// Policy used when a workflow identifier already belongs to a running
/// execution.
#[non_exhaustive]
#[derive(
  Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum IdConflictPolicy {
  /// Reject the start and return an error.
  Fail,
  /// Reuse the running execution and return its handle.
  #[default]
  UseExisting,
  /// Terminate the running execution and start a new one.
  TerminateExisting,
}

/// One entry per activity the worker registers.
#[derive(Builder, Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[builder(pattern = "owned", derive(Clone, Debug))]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct ActivitiesConfig {
  /// Settings for the preamble activity.
  #[builder(default)]
  preamble: PreambleSettings,
}

impl ActivitiesConfig {
  /// Returns the preamble activity settings.
  pub const fn preamble(&self) -> &PreambleSettings {
    &self.preamble
  }
}

/// Temporal scheduling attributes for the preamble activity.
#[derive(Builder, Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[builder(pattern = "owned", derive(Clone, Debug))]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct PreambleSettings {
  /// Temporal scheduling attributes recorded in the Event History.
  #[builder(default)]
  schedule: ActivitySchedule,
}

impl PreambleSettings {
  /// Returns the scheduling attributes.
  pub const fn schedule(&self) -> &ActivitySchedule {
    &self.schedule
  }
}

/// Temporal scheduling attributes for one activity.
#[derive(Builder, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[builder(pattern = "owned", derive(Clone, Debug))]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct ActivitySchedule {
  /// Maximum duration of one attempt.
  #[builder(default = "DEFAULT_START_TO_CLOSE_TIMEOUT_MS")]
  start_to_close_timeout_ms: u64,
  /// Maximum duration including retries, if any.
  #[builder(default)]
  schedule_to_close_timeout_ms: Option<u64>,
  /// Retry policy.
  #[builder(default)]
  retry: RetryConfig,
}

impl Default for ActivitySchedule {
  fn default() -> Self {
    Self {
      start_to_close_timeout_ms: DEFAULT_START_TO_CLOSE_TIMEOUT_MS,
      schedule_to_close_timeout_ms: None,
      retry: RetryConfig::default(),
    }
  }
}

impl ActivitySchedule {
  /// Returns the start-to-close timeout.
  pub const fn start_to_close_timeout_ms(&self) -> u64 {
    self.start_to_close_timeout_ms
  }

  /// Returns the schedule-to-close timeout.
  pub const fn schedule_to_close_timeout_ms(&self) -> Option<u64> {
    self.schedule_to_close_timeout_ms
  }

  /// Returns the retry policy.
  pub const fn retry(&self) -> &RetryConfig {
    &self.retry
  }
}

/// Retry policy for an activity.
#[derive(Builder, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[builder(pattern = "owned", derive(Clone, Debug))]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct RetryConfig {
  /// Maximum number of attempts, including the first one.
  #[builder(default = "DEFAULT_MAXIMUM_ATTEMPTS")]
  maximum_attempts: u32,
  /// Backoff before the first retry.
  #[builder(default = "DEFAULT_INITIAL_INTERVAL_MS")]
  initial_interval_ms: u64,
  /// Multiplier applied to each retry interval.
  #[builder(default = "DEFAULT_BACKOFF_COEFFICIENT")]
  backoff_coefficient: f64,
  /// Maximum backoff interval, if any.
  #[builder(default = "Some(DEFAULT_MAXIMUM_INTERVAL_MS)")]
  maximum_interval_ms: Option<u64>,
}

impl Default for RetryConfig {
  fn default() -> Self {
    Self {
      maximum_attempts: DEFAULT_MAXIMUM_ATTEMPTS,
      initial_interval_ms: DEFAULT_INITIAL_INTERVAL_MS,
      backoff_coefficient: DEFAULT_BACKOFF_COEFFICIENT,
      maximum_interval_ms: Some(DEFAULT_MAXIMUM_INTERVAL_MS),
    }
  }
}

impl RetryConfig {
  /// Returns the maximum number of attempts.
  pub const fn maximum_attempts(&self) -> u32 {
    self.maximum_attempts
  }

  /// Returns the first retry interval.
  pub const fn initial_interval_ms(&self) -> u64 {
    self.initial_interval_ms
  }

  /// Returns the backoff multiplier.
  pub const fn backoff_coefficient(&self) -> f64 {
    self.backoff_coefficient
  }

  /// Returns the maximum retry interval.
  pub const fn maximum_interval_ms(&self) -> Option<u64> {
    self.maximum_interval_ms
  }
}

/// Validates a timeout that must be positive when set.
fn validate_timeout(
  path: &str,
  value: Option<u64>,
) -> Result<(), PlatformError> {
  match value {
    Some(0) => Err(PlatformError::invalid(path, "must be greater than zero")),
    _ => Ok(()),
  }
}

#[cfg(test)]
mod tests {
  use rstest::rstest;

  use super::*;

  fn invalid(config: &AgentRuntimeConfig, expected: &str) {
    let error = config.validate().expect_err("the configuration is invalid");

    assert!(
      error.to_string().contains(expected),
      "unexpected error: {error}"
    );
  }

  #[test]
  fn defaults_are_valid() {
    AgentRuntimeConfig::default()
      .validate()
      .expect("defaults are valid");
  }

  #[test]
  fn json_defaults_are_applied() {
    let config: AgentRuntimeConfig =
      serde_json::from_value(serde_json::json!({}))
        .expect("an empty object uses the defaults");

    assert_eq!(config, AgentRuntimeConfig::default());
  }

  #[test]
  fn json_reads_preamble_schedule() {
    let config: AgentRuntimeConfig =
      serde_json::from_value(serde_json::json!({
        "worker": { "task_queue": "custom", "max_cached_workflows": 7 },
        "workflow": {
          "task_timeout_ms": 2000,
          "run_timeout_ms": 30000,
          "execution_timeout_ms": null,
          "id_conflict_policy": "fail"
        },
        "activities": {
          "preamble": {
            "schedule": {
              "start_to_close_timeout_ms": 5000,
              "schedule_to_close_timeout_ms": 20000,
              "retry": {
                "maximum_attempts": 3,
                "initial_interval_ms": 50,
                "backoff_coefficient": 1.5,
                "maximum_interval_ms": 500
              }
            }
          }
        }
      }))
      .expect("the configuration is valid");

    assert_eq!(config.worker().task_queue(), "custom");
    assert_eq!(config.worker().max_cached_workflows(), 7);
    assert_eq!(config.workflow().task_timeout_ms(), Some(2_000));
    assert_eq!(config.workflow().run_timeout_ms(), Some(30_000));
    assert_eq!(config.workflow().execution_timeout_ms(), None);
    assert_eq!(
      config.workflow().id_conflict_policy(),
      IdConflictPolicy::Fail
    );
    let schedule = config.activities().preamble().schedule();
    assert_eq!(schedule.start_to_close_timeout_ms(), 5_000);
    assert_eq!(schedule.schedule_to_close_timeout_ms(), Some(20_000));
    assert_eq!(schedule.retry().maximum_attempts(), 3);
    assert_eq!(schedule.retry().initial_interval_ms(), 50);
    assert_eq!(schedule.retry().backoff_coefficient(), 1.5);
    assert_eq!(schedule.retry().maximum_interval_ms(), Some(500));
  }

  #[test]
  fn unknown_fields_are_rejected() {
    let error =
      serde_json::from_value::<AgentRuntimeConfig>(serde_json::json!({
        "worker": { "task_queuee": "typo" }
      }))
      .expect_err("unknown fields must not be ignored");

    assert!(error.to_string().contains("task_queuee"));
  }

  #[rstest]
  #[case::empty_task_queue(
    AgentRuntimeConfigBuilder::default()
      .worker(
        WorkerConfigBuilder::default()
          .task_queue(String::new())
          .build()
          .expect("no required fields"),
      )
      .build()
      .expect("no required fields"),
    "agent_runtime.worker.task_queue"
  )]
  #[case::zero_start_to_close(
    AgentRuntimeConfigBuilder::default()
      .activities(
        ActivitiesConfigBuilder::default()
          .preamble(
            PreambleSettingsBuilder::default()
              .schedule(
                ActivityScheduleBuilder::default()
                  .start_to_close_timeout_ms(0)
                  .build()
                  .expect("no required fields"),
              )
              .build()
              .expect("no required fields"),
          )
          .build()
          .expect("no required fields"),
      )
      .build()
      .expect("no required fields"),
    "start_to_close_timeout_ms"
  )]
  #[case::zero_attempts(
    AgentRuntimeConfigBuilder::default()
      .activities(
        ActivitiesConfigBuilder::default()
          .preamble(
            PreambleSettingsBuilder::default()
              .schedule(
                ActivityScheduleBuilder::default()
                  .retry(
                    RetryConfigBuilder::default()
                      .maximum_attempts(0)
                      .build()
                      .expect("no required fields"),
                  )
                  .build()
                  .expect("no required fields"),
              )
              .build()
              .expect("no required fields"),
          )
          .build()
          .expect("no required fields"),
      )
      .build()
      .expect("no required fields"),
    "maximum_attempts"
  )]
  #[case::slow_backoff(
    AgentRuntimeConfigBuilder::default()
      .activities(
        ActivitiesConfigBuilder::default()
          .preamble(
            PreambleSettingsBuilder::default()
              .schedule(
                ActivityScheduleBuilder::default()
                  .retry(
                    RetryConfigBuilder::default()
                      .backoff_coefficient(0.5)
                      .build()
                      .expect("no required fields"),
                  )
                  .build()
                  .expect("no required fields"),
              )
              .build()
              .expect("no required fields"),
          )
          .build()
          .expect("no required fields"),
      )
      .build()
      .expect("no required fields"),
    "backoff_coefficient"
  )]
  #[case::maximum_below_initial(
    AgentRuntimeConfigBuilder::default()
      .activities(
        ActivitiesConfigBuilder::default()
          .preamble(
            PreambleSettingsBuilder::default()
              .schedule(
                ActivityScheduleBuilder::default()
                  .retry(
                    RetryConfigBuilder::default()
                      .initial_interval_ms(1000)
                      .maximum_interval_ms(Some(100))
                      .build()
                      .expect("no required fields"),
                  )
                  .build()
                  .expect("no required fields"),
              )
              .build()
              .expect("no required fields"),
          )
          .build()
          .expect("no required fields"),
      )
      .build()
      .expect("no required fields"),
    "maximum_interval_ms"
  )]
  #[case::schedule_below_start(
    AgentRuntimeConfigBuilder::default()
      .activities(
        ActivitiesConfigBuilder::default()
          .preamble(
            PreambleSettingsBuilder::default()
              .schedule(
                ActivityScheduleBuilder::default()
                  .start_to_close_timeout_ms(5000)
                  .schedule_to_close_timeout_ms(Some(1000))
                  .build()
                  .expect("no required fields"),
              )
              .build()
              .expect("no required fields"),
          )
          .build()
          .expect("no required fields"),
      )
      .build()
      .expect("no required fields"),
    "schedule_to_close_timeout_ms"
  )]
  #[case::zero_workflow_timeout(
    AgentRuntimeConfigBuilder::default()
      .workflow(
        WorkflowConfigBuilder::default()
          .task_timeout_ms(Some(0))
          .build()
          .expect("no required fields"),
      )
      .build()
      .expect("no required fields"),
    "agent_runtime.workflow.task_timeout_ms"
  )]
  fn invalid_values_are_rejected(
    #[case] config: AgentRuntimeConfig,
    #[case] expected: &str,
  ) {
    invalid(&config, expected);
  }
}
