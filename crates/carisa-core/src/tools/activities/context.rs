//! Shared activity context, heartbeat coordination, and journal operations.
//!
//! This module adapts the per-call identity and Temporal heartbeat to tool
//! execution, and owns idempotent journal writes shared by execution and
//! workflow-tool materialization.
//!
//! # Invariants
//!
//! - **Invariant: Concrete activity adapters stay in sibling modules.** This
//!   module contains no Temporal SDK calls.

#![expect(
  clippy::redundant_pub_crate,
  reason = "the context module stays private behind the activities facade"
)]
#![expect(
  unreachable_pub,
  reason = "Temporal activity interface types require pub declarations inside \
            this crate-private module"
)]

use std::{
  fmt,
  sync::Arc,
  time::{Duration, SystemTime},
};

use tokio::time::Instant;

use super::executor::ToolStatusOutput;
use crate::tools::descriptor::{CanonicalName, Version};
use crate::tools::implementation::{ToolContext, ToolInfrastructureError};
use crate::tools::metadata::ToolKind;
use crate::tools::registry::{InvocationError, RegisteredTool, ToolRegistry};
use crate::tools::store::{
  self, CallRecordState, StoreError, ToolCallResult, result_record_id,
};
use crate::{
  memory::session::{
    AppendOutcome, LogError, LogRecord, LogStorage, MessageId,
  },
  stream::{
    Emitter, StreamRuntime,
    emitter::EmissionContext,
    identity::Position,
    retry::{HeartbeatConfig, SystemClock},
  },
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// Stable error produced by internal tool execution or control logic.
///
/// Only [`Self::stable_code`] crosses the Temporal activity boundary. The
/// diagnostic message is kept for local traces and never serialized into the
/// History.
#[derive(Debug)]
pub(crate) struct ToolActivityError {
  code: &'static str,
  retryable: bool,
  message: String,
}

impl ToolActivityError {
  /// Builds a retryable infrastructure failure with a stable code.
  pub(crate) fn retryable(
    code: &'static str,
    message: impl Into<String>,
  ) -> Self {
    Self {
      code,
      retryable: true,
      message: message.into(),
    }
  }

  /// Builds a non-retryable failure with a stable code.
  pub(crate) fn non_retryable(
    code: &'static str,
    message: impl Into<String>,
  ) -> Self {
    Self {
      code,
      retryable: false,
      message: message.into(),
    }
  }

  /// Returns the short code that may cross the activity boundary.
  pub(crate) const fn stable_code(&self) -> &'static str {
    self.code
  }

  /// Returns whether Temporal may retry the activity.
  pub(crate) const fn is_retryable(&self) -> bool {
    self.retryable
  }

  /// Maps a session storage failure to a stable infrastructure error.
  pub(super) fn from_log(error: &LogError) -> Self {
    let code = match error {
      LogError::Json { .. }
      | LogError::Compression { .. }
      | LogError::Decompression { .. }
      | LogError::InvalidBatchIndex { .. } => "storage_invalid_payload",
      _ => "storage_unavailable",
    };
    let retryable = code == "storage_unavailable";
    Self {
      code,
      retryable,
      message: error.to_string(),
    }
  }

  /// Maps a tool record read failure to a stable infrastructure error.
  pub(super) fn from_store(error: &StoreError) -> Self {
    let retryable = error.is_retryable();
    let code = if retryable {
      "storage_unavailable"
    } else {
      "tool_record_invalid"
    };
    Self {
      code,
      retryable,
      message: error.to_string(),
    }
  }

  /// Maps a registry resolution failure to a non-retryable error.
  pub(super) fn from_registry(error: impl fmt::Display) -> Self {
    Self::non_retryable("tool_registry_mismatch", error.to_string())
  }

  /// Maps an argument, decision, or serialization error to a stable failure.
  pub(super) fn from_invocation(error: InvocationError) -> Self {
    match error {
      InvocationError::Argument(error) => {
        Self::non_retryable("invalid_arguments", error.to_string())
      }
      InvocationError::Decision(message) => {
        Self::non_retryable("invalid_decision", message)
      }
      InvocationError::Serialization(message) => {
        Self::non_retryable("serialization_failed", message)
      }
      InvocationError::Unsupported => {
        Self::non_retryable("tool_registry_mismatch", error.to_string())
      }
    }
  }
}

impl fmt::Display for ToolActivityError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(formatter, "{}: {}", self.code, self.message)
  }
}

impl std::error::Error for ToolActivityError {}

/// Call identity shared by every tool journal operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
  clippy::struct_field_names,
  reason = "agent, session, message, and call identifiers share the `_id` \
            suffix"
)]
pub struct ToolCallReference {
  agent_id: String,
  session_id: String,
  message_id: MessageId,
  call_id: String,
}

impl ToolCallReference {
  /// Builds the deterministic identities of one model tool call.
  pub(crate) fn new(
    agent_id: impl Into<String>,
    session_id: impl Into<String>,
    message_id: impl Into<MessageId>,
    call_id: impl Into<String>,
  ) -> Self {
    Self {
      agent_id: agent_id.into(),
      session_id: session_id.into(),
      message_id: message_id.into(),
      call_id: call_id.into(),
    }
  }

  /// Returns the owning agent identifier.
  pub(crate) fn agent_id(&self) -> &str {
    &self.agent_id
  }

  /// Returns the owning session identifier.
  pub(crate) fn session_id(&self) -> &str {
    &self.session_id
  }

  /// Returns the assistant message identifier.
  pub(crate) fn message_id(&self) -> &str {
    &self.message_id
  }

  /// Returns the provider call identifier within the message.
  pub(crate) fn call_id(&self) -> &str {
    &self.call_id
  }
}

/// Heartbeat sink connected to the running Temporal activity by the adapter.
#[async_trait]
pub(crate) trait ToolHeartbeat: Send + Sync {
  /// Records one activity heartbeat.
  async fn beat(&self) -> Result<(), ToolInfrastructureError>;

  /// Returns the configured heartbeat timeout, when the activity heartbeats.
  fn heartbeat_timeout(&self) -> Option<Duration> {
    None
  }
}

/// Activity facts required to build a call emitter and runtime heartbeat.
pub(crate) struct ToolActivityContext {
  heartbeat: Arc<dyn ToolHeartbeat>,
  attempt: u32,
  deadline: Option<SystemTime>,
}

impl ToolActivityContext {
  /// Builds the context for one activity attempt.
  pub(crate) const fn new(
    heartbeat: Arc<dyn ToolHeartbeat>,
    attempt: u32,
    deadline: Option<SystemTime>,
  ) -> Self {
    Self {
      heartbeat,
      attempt,
      deadline,
    }
  }

  /// Returns the heartbeat sink of the running activity.
  pub(crate) fn heartbeat(&self) -> &Arc<dyn ToolHeartbeat> {
    &self.heartbeat
  }

  /// Returns the Temporal attempt number.
  pub(crate) const fn attempt(&self) -> u32 {
    self.attempt
  }

  /// Returns the activity deadline, when Temporal reports one.
  pub(crate) const fn deadline(&self) -> Option<SystemTime> {
    self.deadline
  }
}

/// Runs one tool future while registering coalesced empty heartbeats.
///
/// The heartbeat interval is half the configured heartbeat timeout. The
/// heartbeat and the future run in the same future through `select!`, so
/// cancelling the activity drops both and leaves no detached task.
pub(crate) async fn with_tool_heartbeat<F, T>(
  future: F,
  heartbeat: Arc<dyn ToolHeartbeat>,
) -> Result<T, ToolInfrastructureError>
where
  F: Future<Output = T>,
{
  let Some(timeout) = heartbeat.heartbeat_timeout() else {
    return Ok(future.await);
  };
  let interval = timeout.checked_div(2).unwrap_or(Duration::ZERO);
  if interval.is_zero() {
    return Ok(future.await);
  }

  let mut future = std::pin::pin!(future);
  let mut next = Instant::now()
    .checked_add(interval)
    .unwrap_or_else(Instant::now);
  loop {
    tokio::select! {
      biased;
      output = &mut future => return Ok(output),
      () = tokio::time::sleep_until(next) => {
        heartbeat.beat().await?;
        next = Instant::now()
          .checked_add(interval)
          .unwrap_or_else(Instant::now);
      }
    }
  }
}

/// Adapter from the tool heartbeat contract to the channel heartbeat trait.
struct ToolHeartbeatAdapter(Arc<dyn ToolHeartbeat>);

#[async_trait]
impl crate::stream::retry::Heartbeat for ToolHeartbeatAdapter {
  async fn beat(&self) -> Result<(), String> {
    self.0.beat().await.map_err(|error| error.to_string())
  }
}

/// Builds the emitter and context of one tool call.
pub(crate) fn tool_context(
  call: &ToolCallReference,
  runtime: &StreamRuntime,
  activity: &ToolActivityContext,
  start_to_close: Duration,
) -> ToolContext {
  let emitter = emitter_for_call(call, runtime, activity, start_to_close);
  let heartbeat = Arc::clone(activity.heartbeat());
  ToolContext::for_call(
    idempotency_key(call.message_id(), call.call_id()),
    move || {
      let heartbeat = Arc::clone(&heartbeat);
      async move { heartbeat.beat().await }
    },
    emitter,
  )
}

/// Builds the emitter bound to the call source and activity facts.
fn emitter_for_call(
  call: &ToolCallReference,
  runtime: &StreamRuntime,
  activity: &ToolActivityContext,
  start_to_close: Duration,
) -> Emitter {
  let now = Instant::now();
  let deadline = activity.deadline().map_or_else(
    || now.checked_add(start_to_close).unwrap_or_else(Instant::now),
    |deadline| {
      let remaining = deadline
        .duration_since(SystemTime::now())
        .unwrap_or(Duration::ZERO);
      now.checked_add(remaining).unwrap_or_else(Instant::now)
    },
  );
  let heartbeat = activity
    .heartbeat()
    .heartbeat_timeout()
    .filter(|timeout| !timeout.is_zero())
    .map(|timeout| {
      HeartbeatConfig::new(
        timeout,
        Arc::new(ToolHeartbeatAdapter(Arc::clone(activity.heartbeat()))),
      )
    });
  let context = EmissionContext {
    source: crate::stream::Source::new(call.agent_id(), call.session_id()),
    position: Position::Activity {
      message_id: call.message_id().to_owned(),
      call_id: Some(call.call_id().to_owned()),
    },
    activity_attempt: activity.attempt(),
    clock: Arc::new(SystemClock),
    deadline,
    start_to_close,
    heartbeat,
  };
  runtime.emitter(context)
}

/// Resolves one registered tool and checks its kind and major.
pub(crate) fn resolve_tool<'a>(
  registry: &'a ToolRegistry,
  tool_name: &str,
  version: Version,
  expected: ToolKind,
) -> Result<&'a std::sync::Arc<RegisteredTool>, ToolActivityError> {
  let name = CanonicalName::parse(tool_name)
    .map_err(ToolActivityError::from_registry)?;
  let tool = registry
    .resolve(&name, version.major())
    .map_err(ToolActivityError::from_registry)?;
  if tool.kind() != expected {
    return Err(ToolActivityError::non_retryable(
      "tool_registry_mismatch",
      "the registered tool kind does not match the operation",
    ));
  }
  Ok(tool)
}

/// Builds the unambiguous idempotency key of one call.
pub(super) fn idempotency_key(message_id: &str, call_id: &str) -> String {
  format!(
    "tool-call:key:{}:{message_id}:{}:{call_id}",
    message_id.len(),
    call_id.len()
  )
}

/// Appends a terminal result idempotently and returns the winning status.
pub(crate) async fn append_result(
  storage: &dyn LogStorage,
  call: &ToolCallReference,
  result: ToolCallResult,
) -> Result<ToolStatusOutput, ToolActivityError> {
  let status = result.status();
  let record_id = result_record_id(call.message_id(), call.call_id());
  let record = result
    .into_record(call.agent_id(), call.session_id())
    .map_err(|error| ToolActivityError::from_store(&error))?;
  let outcomes = storage
    .append(call.agent_id(), call.session_id(), vec![record])
    .await
    .map_err(|error| ToolActivityError::from_log(&error))?;
  let Some(outcome) = outcomes.into_iter().next() else {
    return Err(ToolActivityError::retryable(
      "storage_unavailable",
      "storage returned no outcome for the result append",
    ));
  };
  if outcome.message_id() != record_id {
    return Err(ToolActivityError::retryable(
      "storage_unavailable",
      "storage returned a mismatched result identifier",
    ));
  }
  match outcome {
    AppendOutcome::Inserted { .. } => Ok(ToolStatusOutput::new(status)),
    AppendOutcome::AlreadyPresent { .. } => {
      match store::call_state(
        storage,
        call.agent_id(),
        call.session_id(),
        call.message_id(),
        call.call_id(),
      )
      .await
      .map_err(|error| ToolActivityError::from_store(&error))?
      {
        CallRecordState::Terminal(winner) => {
          Ok(ToolStatusOutput::new(winner.status()))
        }
        CallRecordState::NotStarted | CallRecordState::Started => {
          Err(ToolActivityError::non_retryable(
            "tool_record_invalid",
            "a stored result record could not be read back",
          ))
        }
      }
    }
  }
}

/// Appends one start marker idempotently.
pub(crate) async fn append_start(
  storage: &dyn LogStorage,
  call: &ToolCallReference,
) -> Result<(), ToolActivityError> {
  let record: LogRecord = store::start_record(
    call.agent_id(),
    call.session_id(),
    call.message_id(),
    call.call_id(),
  )
  .map_err(|error| ToolActivityError::from_store(&error))?;
  let outcomes = storage
    .append(call.agent_id(), call.session_id(), vec![record])
    .await
    .map_err(|error| ToolActivityError::from_log(&error))?;
  let Some(outcome) = outcomes.into_iter().next() else {
    return Err(ToolActivityError::retryable(
      "storage_unavailable",
      "storage returned no outcome for the start append",
    ));
  };
  if outcome.message_id()
    != store::start_record_id(call.message_id(), call.call_id())
  {
    return Err(ToolActivityError::retryable(
      "storage_unavailable",
      "storage returned a mismatched start identifier",
    ));
  }
  Ok(())
}
