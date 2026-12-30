//! Temporal activity options derived from the immutable run snapshot.
//!
//! # Behavior
//!
//! ## Tool execution
//!
//! Tool execution options come from the effective values frozen for each
//! agent, never from live configuration. Per-attempt timeout maps to Temporal
//! `start_to_close`; the total timeout maps to `schedule_to_close` so it
//! covers every retry. When the tool declares no total timeout, the bound is
//! the per-attempt timeout multiplied by the finite retry budget. A
//! non-idempotent tool always receives a single Temporal attempt.
//!
//! ## Control activities
//!
//! Finalization and workflow control activities have their own fixed options
//! independent of the tool policy. Finalization retries until its idempotent
//! append confirms the terminal result, so the workflow cannot advance without
//! a stored outcome for every call.

use std::time::Duration;

use temporalio_client::RetryPolicy;
use temporalio_sdk::{ActivityCloseTimeouts, ActivityOptions};

use crate::tools::{
  catalog::SnapshotTool,
  metadata::Idempotency,
  policy::{DEFAULT_TOOL_RETRIES, DEFAULT_TOOL_TIMEOUT},
};

/// Per-attempt timeout used by finalization and control activities.
pub(crate) const CONTROL_START_TO_CLOSE: Duration = Duration::from_secs(30);

/// Finite retry budget for read and materialization control activities.
const CONTROL_MAX_ATTEMPTS: u32 = 5;

/// Builds the execution options of one frozen activity tool.
///
/// Temporal serves unlimited retries when `maximum_attempts` is zero, so the
/// resolved budget always clamps to at least one attempt. Non-idempotent tools
/// force one attempt even if a snapshot carried a larger stale value.
pub(crate) fn tool_activity_options(tool: &SnapshotTool) -> ActivityOptions {
  let start_to_close = tool.timeout().unwrap_or(DEFAULT_TOOL_TIMEOUT);
  let configured_attempts = tool.retries().unwrap_or(DEFAULT_TOOL_RETRIES);
  let attempts = if tool.idempotency() == Some(Idempotency::None) {
    1
  } else {
    configured_attempts.max(1)
  };
  let schedule_to_close = tool.total_timeout().unwrap_or_else(|| {
    start_to_close
      .checked_mul(attempts)
      .unwrap_or(Duration::MAX)
  });
  let close_timeouts = ActivityCloseTimeouts::ScheduleAndStartToClose {
    schedule_to_close,
    start_to_close,
  };
  let retry_policy = RetryPolicy::builder().maximum_attempts(attempts).build();

  ActivityOptions::with_close_timeouts(close_timeouts)
    .retry_policy(retry_policy)
    .maybe_heartbeat_timeout(tool.heartbeat())
    .build()
}

/// Builds finalization options: no tool-derived limits and unlimited retries
/// until the terminal result write is confirmed.
pub(crate) fn finalization_activity_options() -> ActivityOptions {
  ActivityOptions::with_start_to_close_timeout(CONTROL_START_TO_CLOSE)
    .retry_policy(RetryPolicy::builder().maximum_attempts(0).build())
    .build()
}

/// Builds options for workflow projection and materialization activities.
pub(crate) fn control_activity_options() -> ActivityOptions {
  ActivityOptions::with_start_to_close_timeout(CONTROL_START_TO_CLOSE)
    .retry_policy(
      RetryPolicy::builder()
        .maximum_attempts(CONTROL_MAX_ATTEMPTS)
        .build(),
    )
    .build()
}

/// Builds options for workflow tool materialization, which may emit.
///
/// The materialization activity configures the derived tool heartbeat
/// `min(30 s, 80 % of start_to_close)` so the runtime and emitter record
/// coalesced heartbeats while the tool runs and while a send waits or
/// retries.
pub(crate) fn materialize_activity_options() -> ActivityOptions {
  let start_to_close = DEFAULT_TOOL_TIMEOUT;
  let heartbeat = Duration::from_secs(4);
  let schedule_to_close = start_to_close
    .checked_mul(DEFAULT_TOOL_RETRIES)
    .unwrap_or(Duration::MAX);
  let close_timeouts = ActivityCloseTimeouts::ScheduleAndStartToClose {
    schedule_to_close,
    start_to_close,
  };
  ActivityOptions::with_close_timeouts(close_timeouts)
    .retry_policy(
      RetryPolicy::builder()
        .maximum_attempts(DEFAULT_TOOL_RETRIES)
        .build(),
    )
    .maybe_heartbeat_timeout(Some(heartbeat))
    .build()
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use rstest::rstest;
  use schemars::JsonSchema;
  use serde::{Deserialize, Serialize};

  use super::*;
  use crate::{
    AgentBuilder,
    tools::{
      ActivityTool, ToolConfig, ToolContext, ToolFailure, ToolFailurePolicy,
      activity_tool, catalog::ToolCatalog, registry::activity_pending,
    },
  };

  #[derive(Debug, Deserialize, JsonSchema)]
  struct Args {
    #[expect(
      dead_code,
      reason = "the schema is built from field names, not values"
    )]
    text: String,
  }

  #[derive(Debug, Serialize)]
  struct Output;

  #[derive(Debug, Serialize)]
  struct Error;

  struct ConfiguredTool;

  #[activity_tool(
    name = "configured",
    version = "1.0.0",
    description = "Configured tool.",
    timeout = "2s",
    total_timeout = "20s",
    heartbeat = "500ms",
    retries = 4,
    idempotency = "natural",
    concurrency = safe
  )]
  impl ActivityTool for ConfiguredTool {
    type Args = Args;
    type Output = Output;
    type Error = Error;

    fn call(
      &self,
      _ctx: &ToolContext,
      _args: Args,
    ) -> impl Future<Output = Result<Output, ToolFailure<Error>>> + Send {
      std::future::ready(Ok(Output))
    }
  }

  struct DefaultTool;

  #[activity_tool(
    name = "defaulted",
    version = "1.0.0",
    description = "Defaulted tool.",
    idempotency = "natural",
    concurrency = safe
  )]
  impl ActivityTool for DefaultTool {
    type Args = Args;
    type Output = Output;
    type Error = Error;

    fn call(
      &self,
      _ctx: &ToolContext,
      _args: Args,
    ) -> impl Future<Output = Result<Output, ToolFailure<Error>>> + Send {
      std::future::ready(Ok(Output))
    }
  }

  struct SingleAttemptTool;

  #[activity_tool(
    name = "single",
    version = "1.0.0",
    description = "Single attempt tool.",
    idempotency = "none",
    concurrency = unsafe
  )]
  impl ActivityTool for SingleAttemptTool {
    type Args = Args;
    type Output = Output;
    type Error = Error;

    fn call(
      &self,
      _ctx: &ToolContext,
      _args: Args,
    ) -> impl Future<Output = Result<Output, ToolFailure<Error>>> + Send {
      std::future::ready(Ok(Output))
    }
  }

  fn snapshot_tool(name: &str) -> SnapshotTool {
    let mut registry = crate::tools::registry::ToolRegistry::new();
    registry.push_pending(activity_pending(ConfiguredTool));
    registry.push_pending(activity_pending(DefaultTool));
    registry.push_pending(activity_pending(SingleAttemptTool));
    registry.finalize().expect("registry builds");
    let agent = AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Use tools.".to_owned())
      .tools([name])
      .tool_config(
        ToolConfig::default()
          .timeout("4s")
          .retries(5)
          .build()
          .expect("config valid"),
      )
      .tool_failure_policy(ToolFailurePolicy::Continue)
      .build()
      .expect("agent builds");
    let snapshot = ToolCatalog::resolve(&registry, &[], None, None, &agent)
      .expect("catalog resolves")
      .into_snapshot();
    snapshot
      .tool(name)
      .cloned()
      .expect("snapshot has the requested tool")
  }

  #[test]
  fn tool_options_follow_declared_metadata() {
    let tool = snapshot_tool("configured");
    let options = tool_activity_options(&tool);

    assert_eq!(
      options.close_timeouts.start_to_close(),
      Some(Duration::from_secs(2))
    );
    assert_eq!(
      options.close_timeouts.schedule_to_close(),
      Some(Duration::from_secs(20))
    );
    assert_eq!(options.heartbeat_timeout, Some(Duration::from_millis(500)));
    let policy = options.retry_policy.expect("retry policy is set");
    assert_eq!(policy.maximum_attempts(), 4);
  }

  #[test]
  fn tool_options_use_cascade_and_cover_all_attempts() {
    let tool = snapshot_tool("defaulted");
    let options = tool_activity_options(&tool);

    assert_eq!(
      options.close_timeouts.start_to_close(),
      Some(Duration::from_secs(4))
    );
    assert_eq!(
      options.close_timeouts.schedule_to_close(),
      Some(Duration::from_secs(20))
    );
    assert_eq!(
      options.heartbeat_timeout,
      Some(Duration::from_millis(3_200))
    );
    let policy = options.retry_policy.expect("retry policy is set");
    assert_eq!(policy.maximum_attempts(), 5);
  }

  #[test]
  fn omitted_metadata_uses_built_in_defaults() {
    let mut registry = crate::tools::registry::ToolRegistry::new();
    registry.push_pending(activity_pending(DefaultTool));
    registry.finalize().expect("registry builds");
    let agent = AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Use tools.".to_owned())
      .tools(["defaulted"])
      .build()
      .expect("agent builds");
    let snapshot = crate::tools::catalog::ToolCatalog::resolve(
      &registry,
      &[],
      None,
      None,
      &agent,
    )
    .expect("catalog resolves")
    .into_snapshot();
    let tool = snapshot.tool("defaulted").expect("tool present");

    let options = tool_activity_options(tool);

    assert_eq!(
      options.close_timeouts.start_to_close(),
      Some(DEFAULT_TOOL_TIMEOUT)
    );
    assert_eq!(
      options.close_timeouts.schedule_to_close(),
      Some(DEFAULT_TOOL_TIMEOUT * DEFAULT_TOOL_RETRIES)
    );
    assert_eq!(
      options
        .retry_policy
        .expect("retry policy is set")
        .maximum_attempts(),
      DEFAULT_TOOL_RETRIES
    );
  }

  #[test]
  fn same_tool_options_vary_by_agent_and_platform_without_a_live_registry() {
    let mut registry = crate::tools::registry::ToolRegistry::new();
    registry.push_pending(activity_pending(DefaultTool));
    registry.finalize().expect("registry builds");
    let platform_config = ToolConfig::default()
      .timeout("7s")
      .max_output("16KiB")
      .retries(6)
      .build()
      .expect("config valid");
    let agent_override = AgentBuilder::default()
      .id("override".to_owned())
      .instructions("Use tools.".to_owned())
      .tools(["defaulted"])
      .tool_config(
        ToolConfig::default()
          .timeout("2s")
          .retries(2)
          .build()
          .expect("config valid"),
      )
      .build()
      .expect("agent builds");
    let agent_inherit = AgentBuilder::default()
      .id("inherit".to_owned())
      .instructions("Use tools.".to_owned())
      .tools(["defaulted"])
      .build()
      .expect("agent builds");

    let resolve = |agent: &crate::Agent| {
      crate::tools::catalog::ToolCatalog::resolve(
        &registry,
        &[],
        Some(&platform_config),
        None,
        agent,
      )
      .expect("catalog resolves")
      .into_snapshot()
    };
    let override_snapshot = resolve(&agent_override);
    let inherit_snapshot = resolve(&agent_inherit);
    let override_tool =
      override_snapshot.tool("defaulted").expect("tool present");
    let inherit_tool =
      inherit_snapshot.tool("defaulted").expect("tool present");

    let override_options = tool_activity_options(override_tool);
    let inherit_options = tool_activity_options(inherit_tool);

    assert_eq!(
      override_options.close_timeouts.start_to_close(),
      Some(Duration::from_secs(2))
    );
    assert_eq!(
      override_options.close_timeouts.schedule_to_close(),
      Some(Duration::from_secs(4))
    );
    assert_eq!(
      override_options
        .retry_policy
        .expect("retry policy is set")
        .maximum_attempts(),
      2
    );
    assert_eq!(override_tool.max_output(), 16 * 1024);

    assert_eq!(
      inherit_options.close_timeouts.start_to_close(),
      Some(Duration::from_secs(7))
    );
    assert_eq!(
      inherit_options.close_timeouts.schedule_to_close(),
      Some(Duration::from_secs(42))
    );
    assert_eq!(
      inherit_options
        .retry_policy
        .expect("retry policy is set")
        .maximum_attempts(),
      6
    );
    assert_eq!(inherit_tool.max_output(), 16 * 1024);
  }

  #[test]
  fn non_idempotent_tool_always_has_a_single_temporal_attempt() {
    let tool = snapshot_tool("single");
    let options = tool_activity_options(&tool);

    let policy = options.retry_policy.expect("retry policy is set");
    assert_eq!(policy.maximum_attempts(), 1);
    assert_eq!(
      options.close_timeouts.schedule_to_close(),
      Some(Duration::from_secs(4))
    );
  }

  #[rstest]
  #[case::finalization(
    finalization_activity_options(),
    0,
    Duration::from_secs(30)
  )]
  #[case::control(control_activity_options(), 5, Duration::from_secs(30))]
  fn control_activity_options_are_fixed_and_finite_when_needed(
    #[case] options: ActivityOptions,
    #[case] maximum_attempts: u32,
    #[case] start_to_close: Duration,
  ) {
    assert_eq!(
      options.close_timeouts.start_to_close(),
      Some(start_to_close)
    );
    let policy = options.retry_policy.expect("retry policy is set");
    assert_eq!(policy.maximum_attempts(), maximum_attempts);
  }
  #[test]
  fn materialize_options_configure_derived_heartbeat() {
    let options = materialize_activity_options();

    assert_eq!(
      options.close_timeouts.start_to_close(),
      Some(Duration::from_secs(5))
    );
    assert_eq!(options.heartbeat_timeout, Some(Duration::from_secs(4)));
    assert_eq!(
      options.close_timeouts.schedule_to_close(),
      Some(Duration::from_secs(15))
    );
    assert_eq!(
      options
        .retry_policy
        .expect("retry policy is set")
        .maximum_attempts(),
      DEFAULT_TOOL_RETRIES
    );
  }
}
