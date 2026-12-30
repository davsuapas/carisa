//! Temporal adapters for tool execution and workflow control activities.
//!
//! Every activity here is a thin adapter: inputs carry only call identities,
//! tool name/version, small state categories, or bounded workflow decisions.
//! All storage access, idempotency, projection, and materialization logic
//! lives in `crate::tools::activities`. Errors cross the Temporal boundary as
//! short stable application failure codes without diagnostics or content;
//! detailed errors stay in local traces.
//!
//! # Behavior
//!
//! ## Failure classification
//!
//! Temporal activity failures are classified into brief categories
//! (`ToolActivityCallError`) before the workflow chooses finalization; raw
//! diagnostics never cross into the workflow.
//!
//! # How it works
//!
//! The adapters are registered on the worker and scheduled by the workflow
//! through the transport traits in `crate::tools::workflow_runtime`. They
//! exist because storage (`LogStorage`, Redis or in-memory), provider calls,
//! and tool clients are effects that cannot run in the deterministic
//! workflow. Their inputs and outputs keep arguments and complete results in
//! storage; only identities, classes, statuses, or bounded workflow
//! views/decisions cross the Event History. Traces keep correlation
//! identifiers, tool names, attempts, and stable codes; raw diagnostics and
//! causes are never traced.
//!
//! ```text
//! workflow -> TemporalWorkflowControl
//!          -> ToolsActivities          (thin Temporal adapter)
//!          -> tools::activities logic  (storage + registry + recovery)
//! ```

#![expect(
  dead_code,
  reason = "generated Temporal activity interface helpers are exposed only \
            through registration and are not called directly"
)]
#![expect(
  unreachable_pub,
  reason = "the Temporal activity macro generates public interface types; the \
            activities module is crate-private, and the input/output contract \
            stays crate-internal"
)]

use std::{
  fmt,
  pin::Pin,
  sync::{Arc, Mutex},
  time::Duration,
};

use async_trait::async_trait;
use temporalio_sdk::{
  ApplicationFailure, WorkflowContext,
  activities::{ActivityContext, ActivityError, activities},
};

use crate::memory::session::LogStorage;
use crate::stream::StreamRuntime;
use crate::tools::{
  ToolInfrastructureError,
  activities::{
    ToolActivityContext, ToolActivityError, ToolCallReference, ToolControl,
    ToolExecutionInput, ToolFinalizationInput, ToolHeartbeat,
    ToolMaterializeInput, ToolProjectionInput, ToolProjectionOutput,
    ToolStatusOutput,
    classification::{
      ToolClassificationInput, ToolClassificationOutput, ToolClassifier,
    },
    control_activity_options,
    executor::ToolExecutor,
    finalization_activity_options, materialize_activity_options,
  },
  registry::ToolRegistry,
  workflow_runtime::{
    ToolActivityCallError, ToolExecutionTransport, WorkflowControlError,
    WorkflowControlTransport,
  },
};

/// Activities that execute tools and workflow tool control operations.
pub struct ToolsActivities {
  storage: Arc<dyn LogStorage>,
  registry: Arc<ToolRegistry>,
  runtime: StreamRuntime,
}

impl fmt::Debug for ToolsActivities {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("ToolsActivities")
      .finish_non_exhaustive()
  }
}

impl ToolsActivities {
  /// Builds the activity set from the worker's storage and compiled registry.
  pub(in crate::agent) fn new(
    storage: Arc<dyn LogStorage>,
    registry: Arc<ToolRegistry>,
    runtime: StreamRuntime,
  ) -> Self {
    Self {
      storage,
      registry,
      runtime,
    }
  }
}

#[activities]
impl ToolsActivities {
  /// Executes one activity tool call idempotently.
  ///
  /// # Errors
  ///
  /// Returns a retryable stable failure for storage, heartbeat, or tool
  /// infrastructure failures, and a non-retryable one for registry or call
  /// contract violations.
  #[activity]
  pub async fn execute_tool(
    self: Arc<Self>,
    ctx: ActivityContext,
    input: ToolExecutionInput,
  ) -> Result<ToolStatusOutput, ActivityError> {
    let attempt = ctx.info().attempt;
    let heartbeat: Arc<dyn ToolHeartbeat> =
      Arc::new(ActivityHeartbeat::new(ctx.clone()));
    let activity =
      ToolActivityContext::new(heartbeat, attempt, ctx.info().deadline);
    let executor = ToolExecutor::new(
      self.storage.as_ref(),
      self.registry.as_ref(),
      self.runtime.clone(),
    );
    match executor.execute(&input, &activity).await {
      Ok(output) => Ok(output),
      Err(error) => {
        log_failure(
          "execute_tool",
          input.call(),
          Some(input.tool_name()),
          attempt,
          &error,
        );
        Err(into_activity_error(&error))
      }
    }
  }

  /// Classifies dynamic activity calls from their stored arguments.
  ///
  /// Returns only call identifiers and concurrency classes or failure
  /// categories. Only storage read failures fail the activity so Temporal can
  /// retry it; per-call classifier problems stay in the output.
  ///
  /// # Errors
  ///
  /// Returns a retryable stable failure when storage cannot be read, and a
  /// non-retryable one for malformed stored records.
  #[activity]
  pub async fn classify_tools(
    self: Arc<Self>,
    ctx: ActivityContext,
    input: ToolClassificationInput,
  ) -> Result<ToolClassificationOutput, ActivityError> {
    let attempt = ctx.info().attempt;
    let classifier =
      ToolClassifier::new(self.storage.as_ref(), self.registry.as_ref());
    match classifier.classify(&input).await {
      Ok(output) => Ok(output),
      Err(error) => {
        tracing::error!(
          agent_id = input.agent_id(),
          session_id = input.session_id(),
          message_id = input.message_id(),
          call_count = input.calls().len(),
          attempt,
          operation = "classify_tools",
          code = error.stable_code(),
          retryable = error.is_retryable(),
          "tool classification failed"
        );
        Err(into_activity_error(&error))
      }
    }
  }

  /// Finalizes a definite or exhausted failure into a brief terminal result.
  ///
  /// # Errors
  ///
  /// Returns a retryable stable failure when the terminal result cannot be
  /// confirmed in storage.
  #[activity]
  pub async fn finalize_tool(
    self: Arc<Self>,
    ctx: ActivityContext,
    input: ToolFinalizationInput,
  ) -> Result<ToolStatusOutput, ActivityError> {
    let attempt = ctx.info().attempt;
    let executor = ToolExecutor::new(
      self.storage.as_ref(),
      self.registry.as_ref(),
      self.runtime.clone(),
    );
    match executor.finalize(&input).await {
      Ok(output) => Ok(output),
      Err(error) => {
        log_failure("finalize_tool", input.call(), None, attempt, &error);
        Err(into_activity_error(&error))
      }
    }
  }

  /// Reads the bounded declared projection of a workflow tool call.
  ///
  /// # Errors
  ///
  /// Returns a retryable stable failure when storage cannot be read, and a
  /// non-retryable one for registry or record contract violations.
  #[activity]
  pub async fn read_tool_projection(
    self: Arc<Self>,
    ctx: ActivityContext,
    input: ToolProjectionInput,
  ) -> Result<ToolProjectionOutput, ActivityError> {
    let attempt = ctx.info().attempt;
    let control = ToolControl::new(
      self.storage.as_ref(),
      self.registry.as_ref(),
      self.runtime.clone(),
    );
    match control.read_projection(&input).await {
      Ok(output) => Ok(output),
      Err(error) => {
        log_failure(
          "read_tool_projection",
          input.call(),
          Some(input.tool_name()),
          attempt,
          &error,
        );
        Err(into_activity_error(&error))
      }
    }
  }

  /// Materializes and stores a workflow tool result.
  ///
  /// # Errors
  ///
  /// Returns a retryable stable failure for storage or tool infrastructure
  /// failures, and a non-retryable one for registry or record violations.
  #[activity]
  pub async fn materialize_tool(
    self: Arc<Self>,
    ctx: ActivityContext,
    input: ToolMaterializeInput,
  ) -> Result<ToolStatusOutput, ActivityError> {
    let attempt = ctx.info().attempt;
    let heartbeat: Arc<dyn ToolHeartbeat> =
      Arc::new(ActivityHeartbeat::new(ctx.clone()));
    let activity =
      ToolActivityContext::new(heartbeat, attempt, ctx.info().deadline);
    let control = ToolControl::new(
      self.storage.as_ref(),
      self.registry.as_ref(),
      self.runtime.clone(),
    );
    match control.materialize(&input, &activity).await {
      Ok(output) => Ok(output),
      Err(error) => {
        log_failure(
          "materialize_tool",
          input.call(),
          Some(input.tool_name()),
          attempt,
          &error,
        );
        Err(into_activity_error(&error))
      }
    }
  }
}

/// Heartbeat adapter connecting the authoring context to Temporal.
///
/// The adapter coalesces empty heartbeats at the derived
/// `heartbeat_timeout / 2` interval across the runtime execution loop and the
/// emitter retry loop, so duplicate loops running in the same future do not
/// record more than one heartbeat per interval.
struct ActivityHeartbeat {
  ctx: ActivityContext,
  last_beat: Mutex<Option<tokio::time::Instant>>,
}

impl ActivityHeartbeat {
  const fn new(ctx: ActivityContext) -> Self {
    Self {
      ctx,
      last_beat: Mutex::new(None),
    }
  }
}

#[async_trait]
impl ToolHeartbeat for ActivityHeartbeat {
  async fn beat(&self) -> Result<(), ToolInfrastructureError> {
    if let Some(timeout) = self.heartbeat_timeout() {
      let interval = timeout.checked_div(2).unwrap_or(Duration::ZERO);
      if !interval.is_zero() {
        let mut last = self
          .last_beat
          .lock()
          .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(last) = *last
          && last.elapsed() < interval
        {
          return Ok(());
        }
        *last = Some(tokio::time::Instant::now());
      }
    }
    self
      .ctx
      .record_heartbeat(())
      .await
      .map_err(|error| ToolInfrastructureError::new(error.to_string()))
  }

  fn heartbeat_timeout(&self) -> Option<Duration> {
    self.ctx.info().heartbeat_timeout
  }
}

/// Converts an internal tool failure into a stable Temporal application error.
fn into_activity_error(error: &ToolActivityError) -> ActivityError {
  let retryable = error.is_retryable();
  let code = error.stable_code();
  let failure = ApplicationFailure::builder(code)
    .type_name(code.to_owned())
    .non_retryable(!retryable)
    .build();

  ActivityError::application(failure)
}

/// Traces a tool activity failure with correlation identifiers only.
fn log_failure(
  operation: &'static str,
  call: &ToolCallReference,
  tool_name: Option<&str>,
  attempt: u32,
  error: &ToolActivityError,
) {
  tracing::error!(
    agent_id = call.agent_id(),
    session_id = call.session_id(),
    message_id = call.message_id(),
    call_id = call.call_id(),
    tool_name,
    attempt,
    operation,
    code = error.stable_code(),
    retryable = error.is_retryable(),
    "tool activity failed"
  );
}

/// Temporal transport used by the workflow-side workflow tool bridge.
pub struct TemporalWorkflowControl<'a, W> {
  ctx: &'a WorkflowContext<W>,
}

impl<'a, W> TemporalWorkflowControl<'a, W> {
  /// Wraps the workflow context that schedules control activities.
  pub const fn new(ctx: &'a WorkflowContext<W>) -> Self {
    Self { ctx }
  }
}

impl<W> WorkflowControlTransport for TemporalWorkflowControl<'_, W> {
  fn read_projection<'a>(
    &'a self,
    input: ToolProjectionInput,
  ) -> Pin<
    Box<
      dyn Future<Output = Result<ToolProjectionOutput, WorkflowControlError>>
        + 'a,
    >,
  > {
    let ctx = self.ctx;
    Box::pin(async move {
      ctx
        .execute_activity(
          ToolsActivities::read_tool_projection,
          input,
          control_activity_options(),
        )
        .await
        .map_err(Into::into)
    })
  }

  fn materialize<'a>(
    &'a self,
    input: ToolMaterializeInput,
  ) -> Pin<
    Box<
      dyn Future<Output = Result<ToolStatusOutput, WorkflowControlError>> + 'a,
    >,
  > {
    let ctx = self.ctx;
    Box::pin(async move {
      ctx
        .execute_activity(
          ToolsActivities::materialize_tool,
          input,
          materialize_activity_options(),
        )
        .await
        .map_err(Into::into)
    })
  }

  fn finalize<'a>(
    &'a self,
    input: ToolFinalizationInput,
  ) -> Pin<
    Box<
      dyn Future<Output = Result<ToolStatusOutput, WorkflowControlError>> + 'a,
    >,
  > {
    let ctx = self.ctx;
    Box::pin(async move {
      ctx
        .execute_activity(
          ToolsActivities::finalize_tool,
          input,
          finalization_activity_options(),
        )
        .await
        .map_err(Into::into)
    })
  }
}

impl<W> ToolExecutionTransport for TemporalWorkflowControl<'_, W> {
  fn classify<'a>(
    &'a self,
    input: ToolClassificationInput,
    options: temporalio_sdk::ActivityOptions,
  ) -> Pin<
    Box<
      dyn Future<Output = Result<ToolClassificationOutput, ToolActivityCallError>>
        + 'a,
    >,
  > {
    let ctx = self.ctx;
    Box::pin(async move {
      ctx
        .execute_activity(ToolsActivities::classify_tools, input, options)
        .await
        .map_err(ToolActivityCallError::from)
    })
  }

  fn execute_tool<'a>(
    &'a self,
    input: ToolExecutionInput,
    options: temporalio_sdk::ActivityOptions,
  ) -> Pin<
    Box<
      dyn Future<Output = Result<ToolStatusOutput, ToolActivityCallError>> + 'a,
    >,
  > {
    let ctx = self.ctx;
    Box::pin(async move {
      ctx
        .execute_activity(ToolsActivities::execute_tool, input, options)
        .await
        .map_err(ToolActivityCallError::from)
    })
  }

  fn finalize_tool<'a>(
    &'a self,
    input: ToolFinalizationInput,
    options: temporalio_sdk::ActivityOptions,
  ) -> Pin<
    Box<
      dyn Future<Output = Result<ToolStatusOutput, ToolActivityCallError>> + 'a,
    >,
  > {
    let ctx = self.ctx;
    Box::pin(async move {
      ctx
        .execute_activity(ToolsActivities::finalize_tool, input, options)
        .await
        .map_err(ToolActivityCallError::from)
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn activity_failure_crosses_as_a_stable_code_without_diagnostics() {
    let error = ToolActivityError::retryable(
      "storage_unavailable",
      "SENSITIVE-STORAGE-DETAIL",
    );

    let converted = into_activity_error(&error);

    let rendered = format!("{converted:?}");
    assert!(!rendered.contains("SENSITIVE-STORAGE-DETAIL"));
    match converted {
      ActivityError::Application(failure) => {
        assert!(!failure.is_non_retryable());
        assert_eq!(failure.type_name(), Some("storage_unavailable"));
        assert_eq!(failure.to_string(), "storage_unavailable");
      }
      other => panic!("unexpected activity error: {other:?}"),
    }
  }

  #[test]
  fn failure_trace_carries_only_correlation_and_stable_code() {
    let (_guard, collector) = crate::agent::test_support::capture();
    let call = ToolCallReference::new("agent", "session", "message", "call-1");
    let error = ToolActivityError::retryable(
      "tool_infrastructure",
      "SENSITIVE-TOOL-DETAIL",
    );

    log_failure("execute_tool", &call, Some("search"), 2, &error);

    let event = collector
      .events()
      .into_iter()
      .find(|event| event.message == "tool activity failed")
      .expect("the failure is traced");
    assert_eq!(event.field("agent_id"), Some("agent"));
    assert_eq!(event.field("session_id"), Some("session"));
    assert_eq!(event.field("message_id"), Some("message"));
    assert_eq!(event.field("call_id"), Some("call-1"));
    assert_eq!(event.field("tool_name"), Some("search"));
    assert_eq!(event.field("attempt"), Some("2"));
    assert_eq!(event.field("code"), Some("tool_infrastructure"));
    assert!(event.field("error").is_none());
    assert!(!collector.contains_text("SENSITIVE-TOOL-DETAIL"));
  }

  #[test]
  fn non_retryable_activity_failure_keeps_its_stable_code() {
    let error = ToolActivityError::non_retryable(
      "invalid_arguments",
      "SENSITIVE-ARGUMENT-DETAIL",
    );

    let converted = into_activity_error(&error);

    let rendered = format!("{converted:?}");
    assert!(!rendered.contains("SENSITIVE-ARGUMENT-DETAIL"));
    match converted {
      ActivityError::Application(failure) => {
        assert!(failure.is_non_retryable());
        assert_eq!(failure.type_name(), Some("invalid_arguments"));
        assert_eq!(failure.to_string(), "invalid_arguments");
      }
      other => panic!("unexpected activity error: {other:?}"),
    }
  }
}
