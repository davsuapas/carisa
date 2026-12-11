//! Runtime configuration for the Temporal agent loop.
//!
//! The configuration is grouped by the role that consumes each category:
//!
//! - [`WorkerConfig`]: what a platform's worker needs to poll (task queue and
//!   workflow cache).
//! - [`WorkflowConfig`]: how the client starts a workflow (timeouts, iteration
//!   limit, and identifier conflict policy).
//! - [`ActivitiesConfig`]: Temporal scheduling attributes for each activity
//!   and the platform-wide retry defaults.
//!
//! The distinction matters. Temporal records the scheduling attributes in the
//! workflow's Event History because the server needs them to retry the
//! activity, so they travel in the workflow input.
//!
//! Retry settings are **overrides**: every field is optional and a missing one
//! is inherited from the platform default in [`ActivitiesConfig`], then from
//! `ResolvedRetry::default`. Resolution happens in the workflow through
//! `resolve_retry`, once per activity, so published input stays declarative.
//!
//! Each [`AgentPlatform`](super::AgentPlatform) configures one task queue.
//! Its [`super::Worker`] polls that queue, and a [`super::WorkerSet`] requires
//! every worker it runs to use a distinct queue.
//!
//! The whole object is injected into
//! [`AgentPlatformBuilder`](crate::agent::AgentPlatformBuilder) through the
//! `runtime` setter or the `agent_runtime` section of the JSON file.

#![expect(
  clippy::option_option,
  reason = "the three states of `maximum_interval_ms` are inherit (absent), \
            remove the cap (null), and set it (number); a foreign enum would \
            not deserialize from the JSON contract"
)]

use derive_builder::Builder;
use serde::{Deserialize, Deserializer, Serialize};

use super::error::PlatformError;

/// Default task queue used when the configuration omits one.
const DEFAULT_TASK_QUEUE: &str = "carisa-agents";
/// Default workflow cache size.
const DEFAULT_MAX_CACHED_WORKFLOWS: usize = 1_000;
/// Default timeout for a single workflow task.
const DEFAULT_TASK_TIMEOUT_MS: u64 = 10_000;
/// Default run timeout.
const DEFAULT_RUN_TIMEOUT_MS: u64 = 86_400_000;
/// Default maximum number of LLM turns in one workflow.
pub(super) const DEFAULT_MAX_TURNS: u32 = 16;
/// Default timeout for one activity attempt.
const DEFAULT_START_TO_CLOSE_TIMEOUT_MS: u64 = 30_000;
/// Default timeout for one completion attempt.
const DEFAULT_LLM_START_TO_CLOSE_TIMEOUT_MS: u64 = 600_000;
/// Default heartbeat interval for the completion activity.
const DEFAULT_LLM_HEARTBEAT_TIMEOUT_MS: u64 = 60_000;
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
  /// timeout, a zero iteration limit, a zero heartbeat, a heartbeat that is
  /// not below the completion start-to-close timeout, an out-of-range retry
  /// interval, or a retry count below one.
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

    if self.workflow.max_turns == 0 {
      return Err(PlatformError::invalid(
        "agent_runtime.workflow.max_turns",
        "must be greater than zero",
      ));
    }

    let platform_retry = &self.activities.default_retry;
    validate_schedule(
      "agent_runtime.activities.preamble.schedule",
      &self.activities.preamble.schedule,
      platform_retry,
    )?;
    validate_schedule(
      "agent_runtime.activities.llm.schedule",
      &self.activities.llm.schedule,
      platform_retry,
    )?;

    if self.activities.llm.heartbeat_timeout_ms == 0 {
      return Err(PlatformError::invalid(
        "agent_runtime.activities.llm.heartbeat_timeout_ms",
        "must be greater than zero",
      ));
    }
    if self.activities.llm.heartbeat_timeout_ms
      >= self.activities.llm.schedule.start_to_close_timeout_ms
    {
      return Err(PlatformError::invalid(
        "agent_runtime.activities.llm.heartbeat_timeout_ms",
        "must be less than the start-to-close timeout",
      ));
    }

    Ok(())
  }
}

/// Validates one activity schedule and the retry it resolves to.
fn validate_schedule(
  path: &str,
  schedule: &ActivitySchedule,
  platform_retry: &RetryConfig,
) -> Result<(), PlatformError> {
  let start_to_close = schedule.start_to_close_timeout_ms;
  if start_to_close == 0 {
    return Err(PlatformError::invalid(
      format!("{path}.start_to_close_timeout_ms"),
      "must be greater than zero",
    ));
  }
  if let Some(total) = schedule.schedule_to_close_timeout_ms
    && total < start_to_close
  {
    return Err(PlatformError::invalid(
      format!("{path}.schedule_to_close_timeout_ms"),
      "must be at least the start-to-close timeout",
    ));
  }

  let retry_path = format!("{path}.retry");
  validate_retry_overrides(&retry_path, &schedule.retry)?;
  validate_resolved_retry(
    &retry_path,
    &resolve_retry(&schedule.retry, platform_retry),
  )
}

/// Validates the fields an activity states explicitly.
fn validate_retry_overrides(
  path: &str,
  retry: &RetryConfig,
) -> Result<(), PlatformError> {
  if retry.maximum_attempts == Some(0) {
    return Err(PlatformError::invalid(
      format!("{path}.maximum_attempts"),
      "must be at least 1",
    ));
  }
  if retry.initial_interval_ms == Some(0) {
    return Err(PlatformError::invalid(
      format!("{path}.initial_interval_ms"),
      "must be greater than zero",
    ));
  }
  if let Some(coefficient) = retry.backoff_coefficient
    && (!coefficient.is_finite() || coefficient < 1.0)
  {
    return Err(PlatformError::invalid(
      format!("{path}.backoff_coefficient"),
      "must be finite and at least 1.0",
    ));
  }

  Ok(())
}

/// Validates the concrete retry an activity finally uses.
fn validate_resolved_retry(
  path: &str,
  retry: &ResolvedRetry,
) -> Result<(), PlatformError> {
  if retry.maximum_attempts < 1 {
    return Err(PlatformError::invalid(
      format!("{path}.maximum_attempts"),
      "must be at least 1",
    ));
  }
  if retry.initial_interval_ms == 0 {
    return Err(PlatformError::invalid(
      format!("{path}.initial_interval_ms"),
      "must be greater than zero",
    ));
  }
  if !retry.backoff_coefficient.is_finite() || retry.backoff_coefficient < 1.0 {
    return Err(PlatformError::invalid(
      format!("{path}.backoff_coefficient"),
      "must be finite and at least 1.0",
    ));
  }
  if let Some(maximum) = retry.maximum_interval_ms
    && maximum < retry.initial_interval_ms
  {
    return Err(PlatformError::invalid(
      format!("{path}.maximum_interval_ms"),
      "must be at least the initial interval",
    ));
  }

  Ok(())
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
  /// Maximum number of completion calls in one workflow run.
  ///
  /// Reserved for the conversation and signal phase: without tools a workflow
  /// consumes exactly one turn, so this limit is not reached today.
  #[builder(default = "DEFAULT_MAX_TURNS")]
  #[serde(alias = "max_iterations")]
  max_turns: u32,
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
      max_turns: DEFAULT_MAX_TURNS,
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

  /// Returns the maximum number of completion calls per workflow run.
  ///
  /// An agent can override it through [`Agent::max_turns`]. The value is
  /// reserved for the conversation and signal phase: a workflow today consumes
  /// exactly one turn, so it is not reached without tools.
  ///
  /// [`Agent::max_turns`]: crate::agent::Agent::max_turns
  pub const fn max_turns(&self) -> u32 {
    self.max_turns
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
  /// Settings for the completion activity.
  #[builder(default)]
  llm: LlmSettings,
  /// Retry values inherited by every activity that leaves them unset.
  ///
  /// The default has every field unset, so activities fall back to
  /// `ResolvedRetry::default()`.
  #[builder(default)]
  default_retry: RetryConfig,
}

impl ActivitiesConfig {
  /// Returns the preamble activity settings.
  pub const fn preamble(&self) -> &PreambleSettings {
    &self.preamble
  }

  /// Returns the completion activity settings.
  pub const fn llm(&self) -> &LlmSettings {
    &self.llm
  }

  /// Returns the platform-wide retry overrides.
  pub const fn default_retry(&self) -> &RetryConfig {
    &self.default_retry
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

/// Temporal scheduling attributes for the completion activity.
#[derive(Builder, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[builder(pattern = "owned", derive(Clone, Debug))]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct LlmSettings {
  /// Temporal scheduling attributes recorded in the Event History.
  #[builder(default = "ActivitySchedule::llm_default()")]
  schedule: ActivitySchedule,
  /// Interval after which a silent attempt is considered stalled.
  #[builder(default = "DEFAULT_LLM_HEARTBEAT_TIMEOUT_MS")]
  heartbeat_timeout_ms: u64,
}

impl Default for LlmSettings {
  fn default() -> Self {
    Self {
      schedule: ActivitySchedule::llm_default(),
      heartbeat_timeout_ms: DEFAULT_LLM_HEARTBEAT_TIMEOUT_MS,
    }
  }
}

impl LlmSettings {
  /// Returns the scheduling attributes.
  pub const fn schedule(&self) -> &ActivitySchedule {
    &self.schedule
  }

  /// Returns the heartbeat timeout in milliseconds.
  pub const fn heartbeat_timeout_ms(&self) -> u64 {
    self.heartbeat_timeout_ms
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
  /// Retry overrides for this activity; unset fields inherit the platform
  /// default and then the type default.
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
  /// Scheduling attributes for one completion attempt.
  ///
  /// Completion calls take much longer than the preamble, so the LLM default
  /// is 10 minutes instead of 30 seconds.
  pub(crate) fn llm_default() -> Self {
    Self {
      start_to_close_timeout_ms: DEFAULT_LLM_START_TO_CLOSE_TIMEOUT_MS,
      schedule_to_close_timeout_ms: None,
      retry: RetryConfig::default(),
    }
  }

  /// Returns the start-to-close timeout.
  pub const fn start_to_close_timeout_ms(&self) -> u64 {
    self.start_to_close_timeout_ms
  }

  /// Returns the schedule-to-close timeout.
  pub const fn schedule_to_close_timeout_ms(&self) -> Option<u64> {
    self.schedule_to_close_timeout_ms
  }

  /// Returns the retry overrides.
  pub const fn retry(&self) -> &RetryConfig {
    &self.retry
  }
}

/// Retry overrides for an activity.
///
/// Every field is optional and means "inherit" when absent. The effective
/// policy is produced by `resolve_retry`, which merges the activity's
/// overrides over the platform defaults and then over
/// `ResolvedRetry::default()`.
///
/// In JSON, omitting `maximum_interval_ms` inherits it, `null` removes the
/// cap, and a number sets it:
///
/// ```json
/// { "maximum_attempts": 3, "maximum_interval_ms": null }
/// ```
#[derive(Builder, Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[builder(pattern = "owned", derive(Clone, Debug))]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct RetryConfig {
  /// Maximum number of attempts, including the first one.
  #[builder(default, setter(strip_option))]
  #[serde(default, skip_serializing_if = "Option::is_none")]
  maximum_attempts: Option<u32>,
  /// Backoff before the first retry.
  #[builder(default, setter(strip_option))]
  #[serde(default, skip_serializing_if = "Option::is_none")]
  initial_interval_ms: Option<u64>,
  /// Multiplier applied to each retry interval.
  #[builder(default, setter(strip_option))]
  #[serde(default, skip_serializing_if = "Option::is_none")]
  backoff_coefficient: Option<f64>,
  /// Maximum backoff interval: `Some(None)` removes it, `None` inherits.
  #[builder(default, setter(strip_option))]
  #[serde(
    default,
    skip_serializing_if = "Option::is_none",
    deserialize_with = "deserialize_optional_interval"
  )]
  maximum_interval_ms: Option<Option<u64>>,
}

impl RetryConfig {
  /// Returns the maximum number of attempts, when overridden.
  pub const fn maximum_attempts(&self) -> Option<u32> {
    self.maximum_attempts
  }

  /// Returns the first retry interval, when overridden.
  pub const fn initial_interval_ms(&self) -> Option<u64> {
    self.initial_interval_ms
  }

  /// Returns the backoff multiplier, when overridden.
  pub const fn backoff_coefficient(&self) -> Option<f64> {
    self.backoff_coefficient
  }

  /// Returns the maximum retry interval override.
  ///
  /// `None` inherits, `Some(None)` removes the cap, and `Some(Some(value))`
  /// sets it.
  pub const fn maximum_interval_ms(&self) -> Option<Option<u64>> {
    self.maximum_interval_ms
  }
}

/// Reads the three states of `maximum_interval_ms`: absent, `null`, number.
fn deserialize_optional_interval<'de, D>(
  deserializer: D,
) -> Result<Option<Option<u64>>, D::Error>
where
  D: Deserializer<'de>,
{
  Option::<u64>::deserialize(deserializer).map(Some)
}

/// Concrete retry values after every override has been resolved.
///
/// This is what the workflow converts into Temporal's `RetryPolicy` and what
/// it reports as `max_attempts` on an [`AgentFailure`](super::AgentFailure).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct ResolvedRetry {
  /// Maximum number of attempts, including the first one.
  pub(crate) maximum_attempts: u32,
  /// Backoff before the first retry.
  pub(crate) initial_interval_ms: u64,
  /// Multiplier applied to each retry interval.
  pub(crate) backoff_coefficient: f64,
  /// Maximum backoff interval, if any.
  pub(crate) maximum_interval_ms: Option<u64>,
}

impl Default for ResolvedRetry {
  fn default() -> Self {
    Self {
      maximum_attempts: DEFAULT_MAXIMUM_ATTEMPTS,
      initial_interval_ms: DEFAULT_INITIAL_INTERVAL_MS,
      backoff_coefficient: DEFAULT_BACKOFF_COEFFICIENT,
      maximum_interval_ms: Some(DEFAULT_MAXIMUM_INTERVAL_MS),
    }
  }
}

/// Merges an activity's retry overrides over the platform defaults.
///
/// Each field is taken from the activity when it is set, then from the
/// platform default, and finally from [`ResolvedRetry::default`]. The merge
/// is field by field, so an activity that only sets `maximum_attempts` still
/// inherits the platform intervals.
pub(super) fn resolve_retry(
  activity: &RetryConfig,
  platform: &RetryConfig,
) -> ResolvedRetry {
  let fallback = ResolvedRetry::default();

  ResolvedRetry {
    maximum_attempts: activity
      .maximum_attempts
      .or(platform.maximum_attempts)
      .unwrap_or(fallback.maximum_attempts),
    initial_interval_ms: activity
      .initial_interval_ms
      .or(platform.initial_interval_ms)
      .unwrap_or(fallback.initial_interval_ms),
    backoff_coefficient: activity
      .backoff_coefficient
      .or(platform.backoff_coefficient)
      .unwrap_or(fallback.backoff_coefficient),
    maximum_interval_ms: activity
      .maximum_interval_ms
      .or(platform.maximum_interval_ms)
      .unwrap_or(fallback.maximum_interval_ms),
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
  fn json_reads_schedules_limits_and_retry_overrides() {
    let config: AgentRuntimeConfig =
      serde_json::from_value(serde_json::json!({
        "worker": { "task_queue": "custom", "max_cached_workflows": 7 },
        "workflow": {
          "task_timeout_ms": 2000,
          "run_timeout_ms": 30000,
          "execution_timeout_ms": null,
          "max_turns": 3,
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
          },
          "llm": {
            "schedule": { "start_to_close_timeout_ms": 120_000 },
            "heartbeat_timeout_ms": 5000
          },
          "default_retry": {
            "maximum_attempts": 7,
            "initial_interval_ms": 250
          }
        }
      }))
      .expect("the configuration is valid");

    assert_eq!(config.worker().task_queue(), "custom");
    assert_eq!(config.worker().max_cached_workflows(), 7);
    assert_eq!(config.workflow().task_timeout_ms(), Some(2_000));
    assert_eq!(config.workflow().run_timeout_ms(), Some(30_000));
    assert_eq!(config.workflow().execution_timeout_ms(), None);
    assert_eq!(config.workflow().max_turns(), 3);
    assert_eq!(
      config.workflow().id_conflict_policy(),
      IdConflictPolicy::Fail
    );
    let schedule = config.activities().preamble().schedule();
    assert_eq!(schedule.start_to_close_timeout_ms(), 5_000);
    assert_eq!(schedule.schedule_to_close_timeout_ms(), Some(20_000));
    assert_eq!(schedule.retry().maximum_attempts(), Some(3));
    assert_eq!(schedule.retry().initial_interval_ms(), Some(50));
    assert_eq!(schedule.retry().backoff_coefficient(), Some(1.5));
    assert_eq!(schedule.retry().maximum_interval_ms(), Some(Some(500)));
    let llm = config.activities().llm();
    assert_eq!(llm.schedule().start_to_close_timeout_ms(), 120_000);
    assert_eq!(llm.heartbeat_timeout_ms(), 5_000);
    assert_eq!(
      config.activities().default_retry().maximum_attempts(),
      Some(7)
    );
    assert_eq!(
      config.activities().default_retry().initial_interval_ms(),
      Some(250)
    );
  }

  #[rstest]
  #[case("max_turns", 3)]
  #[case("max_iterations", 3)]
  fn workflow_turn_limit_name_is_compatible(
    #[case] field: &str,
    #[case] expected: u32,
  ) {
    let mut workflow = serde_json::Map::new();
    workflow.insert(field.to_owned(), serde_json::json!(expected));
    let config: AgentRuntimeConfig =
      serde_json::from_value(serde_json::json!({ "workflow": workflow }))
        .expect("the workflow limit deserializes");

    assert_eq!(config.workflow().max_turns(), expected);
  }

  #[test]
  fn llm_defaults_are_longer_than_the_preamble() {
    let config = AgentRuntimeConfig::default();
    let llm = config.activities().llm();

    assert_eq!(llm.schedule().start_to_close_timeout_ms(), 600_000);
    assert_eq!(llm.schedule().schedule_to_close_timeout_ms(), None);
    assert_eq!(llm.heartbeat_timeout_ms(), 60_000);
    assert_eq!(config.workflow().max_turns(), 16);
    assert_eq!(
      &ResolvedRetry::default(),
      &ResolvedRetry {
        maximum_attempts: 5,
        initial_interval_ms: 100,
        backoff_coefficient: 2.0,
        maximum_interval_ms: Some(10_000),
      }
    );
  }

  #[test]
  fn retry_merges_field_by_field() {
    let platform: RetryConfig = serde_json::from_value(serde_json::json!({
      "maximum_attempts": 7,
      "initial_interval_ms": 500,
      "backoff_coefficient": 2.0,
      "maximum_interval_ms": 30000
    }))
    .expect("platform retry is valid");
    let activity: RetryConfig = serde_json::from_value(serde_json::json!({
      "maximum_attempts": 2
    }))
    .expect("activity retry is valid");

    let resolved = resolve_retry(&activity, &platform);

    assert_eq!(resolved.maximum_attempts, 2);
    assert_eq!(resolved.initial_interval_ms, 500);
    assert_eq!(resolved.backoff_coefficient, 2.0);
    assert_eq!(resolved.maximum_interval_ms, Some(30_000));
  }

  #[test]
  fn empty_retry_inherits_everything() {
    let platform: RetryConfig = serde_json::from_value(serde_json::json!({
      "maximum_attempts": 7,
      "initial_interval_ms": 500
    }))
    .expect("platform retry is valid");
    let activity: RetryConfig = serde_json::from_value(serde_json::json!({}))
      .expect("an empty retry inherits");

    let resolved = resolve_retry(&activity, &platform);

    assert_eq!(resolved.maximum_attempts, 7);
    assert_eq!(resolved.initial_interval_ms, 500);
    assert_eq!(resolved.backoff_coefficient, 2.0);
    assert_eq!(resolved.maximum_interval_ms, Some(10_000));
  }

  #[test]
  fn null_maximum_interval_round_trips() {
    let retry: RetryConfig = serde_json::from_value(serde_json::json!({
      "maximum_interval_ms": null
    }))
    .expect("null deserializes");
    assert_eq!(retry.maximum_interval_ms(), Some(None));

    let json = serde_json::to_value(&retry).expect("retry serializes");
    assert_eq!(json, serde_json::json!({ "maximum_interval_ms": null }));

    let restored: RetryConfig =
      serde_json::from_value(json).expect("the round trip deserializes");
    assert_eq!(restored.maximum_interval_ms(), Some(None));
  }

  #[test]
  fn null_maximum_interval_removes_the_cap() {
    let platform: RetryConfig = serde_json::from_value(serde_json::json!({
      "maximum_interval_ms": 30000
    }))
    .expect("platform retry is valid");
    let activity: RetryConfig = serde_json::from_value(serde_json::json!({
      "maximum_interval_ms": null
    }))
    .expect("null is a valid override");

    let resolved = resolve_retry(&activity, &platform);

    assert_eq!(activity.maximum_interval_ms(), Some(None));
    assert_eq!(resolved.maximum_interval_ms, None);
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
  #[case::zero_iterations(
    AgentRuntimeConfigBuilder::default()
      .workflow(
        WorkflowConfigBuilder::default()
          .max_turns(0)
          .build()
          .expect("no required fields"),
      )
      .build()
      .expect("no required fields"),
    "agent_runtime.workflow.max_turns"
  )]
  #[case::zero_llm_start_to_close(
    AgentRuntimeConfigBuilder::default()
      .activities(
        ActivitiesConfigBuilder::default()
          .llm(
            LlmSettingsBuilder::default()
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
    "activities.llm.schedule.start_to_close_timeout_ms"
  )]
  #[case::zero_llm_heartbeat(
    AgentRuntimeConfigBuilder::default()
      .activities(
        ActivitiesConfigBuilder::default()
          .llm(
            LlmSettingsBuilder::default()
              .heartbeat_timeout_ms(0)
              .build()
              .expect("no required fields"),
          )
          .build()
          .expect("no required fields"),
      )
      .build()
      .expect("no required fields"),
    "activities.llm.heartbeat_timeout_ms"
  )]
  #[case::heartbeat_not_below_start_to_close(
    AgentRuntimeConfigBuilder::default()
      .activities(
        ActivitiesConfigBuilder::default()
          .llm(
            LlmSettingsBuilder::default()
              .schedule(
                ActivityScheduleBuilder::default()
                  .start_to_close_timeout_ms(5_000)
                  .build()
                  .expect("no required fields"),
              )
              .heartbeat_timeout_ms(5_000)
              .build()
              .expect("no required fields"),
          )
          .build()
          .expect("no required fields"),
      )
      .build()
      .expect("no required fields"),
    "agent_runtime.activities.llm.heartbeat_timeout_ms"
  )]
  #[case::invalid_platform_retry(
    AgentRuntimeConfigBuilder::default()
      .activities(
        ActivitiesConfigBuilder::default()
          .default_retry(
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
    "backoff_coefficient"
  )]
  fn invalid_values_are_rejected(
    #[case] config: AgentRuntimeConfig,
    #[case] expected: &str,
  ) {
    invalid(&config, expected);
  }
}
