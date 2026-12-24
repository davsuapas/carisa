//! Internal tool execution, finalization, and workflow control operations.
//!
//! # Why these are activities
//!
//! The Temporal workflow must be deterministic and replayable, so it cannot
//! read or write storage, call a provider, invoke a tool client, or perform
//! network I/O directly. Every such effect is isolated in an activity so
//! Temporal can apply timeouts, heartbeats, retries, and idempotent recovery.
//! This is not specific to Redis: storage goes through the `LogStorage`
//! abstraction, which can be Redis in production or in-memory in tests and
//! local setups. A tool activity may also call external services and perform
//! its own I/O, so the activity boundary is about side effects and durability,
//! not about a particular storage backend.
//!
//! The pure pieces stay in the workflow: the state machine, snapshot
//! prechecks, batch planning, failure-policy application, and the workflow
//! tool `decide` function. They never touch storage or external services.
//!
//! # Activity map
//!
//! ```text
//! classify_tools        reads stored args, runs worker classifier
//!                       returns only call_id + class/category
//! execute_tool          reads args, start marker, tool call, result append
//!                       returns only terminal status
//! finalize_tool         appends a brief terminal result for a failure,
//!                       precheck error, or omitted call; retries until stored
//! read_tool_projection  reads stored args, returns declared bounded view
//! materialize_tool      reads full args + small decision, stores complete
//!                       workflow tool result, returns only status
//! ```
//!
//! Inputs crossing the activity boundary carry only identities, tool name and
//! version, bounded projections, or small decisions. Arguments and complete
//! results stay in the session journal.
//!
//! # Activity tool execution and recovery
//!
//! Activity tools execute in the worker through [`executor::ToolExecutor`].
//! The executor reads the call arguments from the stored assistant message,
//! checks the deterministic terminal result record before doing any work,
//! writes the idempotent start marker only when no result exists, invokes the
//! registered tool instance once, and stores the complete semantic result.
//! Storage and tool infrastructure failures are returned as short stable
//! errors so Temporal can retry them under the frozen tool policy; semantic
//! results never cross the activity boundary beyond their terminal status.
//!
//! ```text
//! execute_tool(ids + name/version)
//!   -> terminal result already stored? -> return stored status
//!   -> read stored call args -> validate
//!   -> append start marker
//!   -> run tool with message_id + call_id key
//!   -> append complete result (first writer wins)
//!   -> return status only
//! ```
//!
//! A non-idempotent tool resolves a single Temporal attempt. If it fails after
//! its start marker was written, [`executor::ToolExecutor::finalize`] derives
//! the uncertain `Unknown` state from the journal; without a start marker the
//! call is `NotExecuted`. The finalization activity receives only call
//! identities and a small reason category, never a raw error, and uses the
//! same result identifier and idempotent append as a successful call.
//!
//! Workflow tools use two generic control activities implemented in
//! [`control`]. Reading returns only the declared bounded view of the stored
//! arguments, and materialization receives the full arguments from storage
//! plus the bounded decision, stores the complete result, and returns only
//! the terminal status. A contract violation in the view or decision becomes
//! a brief semantic error result instead of crossing the Event History.
//!
//! Dynamic concurrency classification lives in [`classification`]: one
//! activity per batch reads stored arguments and returns only call ids and
//! classes or failure categories.
//!
//! Effective Temporal options are computed from the immutable run snapshot in
//! [`options`], never from live platform or agent configuration.

#![expect(
  clippy::redundant_pub_crate,
  reason = "submodules stay private and their items are never re-exported"
)]
#![expect(
  unreachable_pub,
  reason = "Temporal activity interface types require pub declarations inside \
            this crate-private module"
)]

use std::fmt;

use super::descriptor::{CanonicalName, Version};
use super::implementation::ToolInfrastructureError;
use super::metadata::ToolKind;
use super::registry::{InvocationError, RegisteredTool, ToolRegistry};
use super::store::{
  self, CallRecordState, StoreError, ToolCallResult, result_record_id,
};
use crate::memory::session::{
  AppendOutcome, LogError, LogRecord, LogStorage, MessageId,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub(crate) mod classification;
pub(crate) mod control;
pub(crate) mod executor;
pub(crate) mod options;

pub(crate) use control::{
  ToolControl, ToolMaterializeInput, ToolProjectionInput, ToolProjectionOutput,
};
pub(crate) use executor::{
  ToolExecutionInput, ToolFinalizationInput, ToolFinalizationReason,
  ToolStatusOutput,
};
pub(crate) use options::{
  control_activity_options, finalization_activity_options,
};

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
}

/// Resolves one registered tool and checks its kind and major.
pub(super) fn resolve_tool<'a>(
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
pub(super) async fn append_result(
  storage: &dyn LogStorage,
  call: &ToolCallReference,
  result: ToolCallResult,
) -> Result<ToolStatusOutput, ToolActivityError> {
  let status = result.status();
  let record_id =
    result_record_id(call.message_id(), call.call_id());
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
pub(super) async fn append_start(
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
