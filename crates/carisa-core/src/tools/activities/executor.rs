//! Generic activity tool executor and terminal-result finalization.
//!
//! The executor is independent of Temporal contexts: the Temporal adapter
//! provides a [`ToolHeartbeat`](crate::tools::activities::ToolHeartbeat) and
//! converts [`ToolActivityError`] into a short stable application failure.
//! Tests drive the same logic with an in-memory heartbeat and storage.
//!
//! # Behavior
//!
//! ## Outcomes
//!
//! - A semantic outcome (`Success` or the tool's own `Error`) is stored
//!   complete and only its status returns to the workflow.
//! - Infrastructure failures cross as retryable short codes; a non-idempotent
//!   call cannot run twice after its start marker.
//! - Finalization turns a definitive or exhausted failure, precheck error, or
//!   omitted call into one brief terminal result with the same deterministic
//!   result id and `append`, so the workflow never advances without a stored
//!   outcome for every call.
//!
//! # Invariants
//!
//! - **Invariant: A stored terminal result is returned before any work.**
//!   A Temporal retry never runs the tool or writes a second start marker.
//!   The first result append wins and a later writer reads that winner.

#![expect(
  unreachable_pub,
  reason = "Temporal activity interface types require pub declarations inside \
            this crate-private module"
)]

use std::sync::Arc;

use crate::tools::descriptor::Version;
use serde::{Deserialize, Serialize};

use super::{
  ToolActivityContext, ToolActivityError, ToolCallReference, append_result,
  append_start, resolve_tool, tool_context, with_tool_heartbeat,
};
use crate::{
  memory::session::LogStorage,
  stream::StreamRuntime,
  tools::{
    metadata::{Idempotency, ToolKind},
    registry::{ToolInvocationOutcome, ToolRegistry},
    store::{self, CallRecordState, ToolCallResult, ToolResultStatus},
  },
};

/// Input of the generic activity tool execution activity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolExecutionInput {
  call: ToolCallReference,
  tool_name: String,
  tool_version: Version,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  timeout_ms: Option<u64>,
}

impl ToolExecutionInput {
  /// Builds the execution input from call identities and tool version.
  pub(crate) fn new(
    call: ToolCallReference,
    tool_name: impl Into<String>,
    tool_version: Version,
  ) -> Self {
    Self {
      call,
      tool_name: tool_name.into(),
      tool_version,
      timeout_ms: None,
    }
  }

  /// Attaches the effective per-attempt timeout used for emission budgets.
  pub(crate) fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
    self.timeout_ms =
      Some(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX));
    self
  }

  /// Returns the effective per-attempt timeout, when known.
  pub(crate) const fn timeout(&self) -> Option<std::time::Duration> {
    match self.timeout_ms {
      Some(millis) => Some(std::time::Duration::from_millis(millis)),
      None => None,
    }
  }

  /// Returns the call identities.
  pub(crate) const fn call(&self) -> &ToolCallReference {
    &self.call
  }

  /// Returns the canonical tool name frozen in the run snapshot.
  pub(crate) fn tool_name(&self) -> &str {
    &self.tool_name
  }

  /// Returns the tool version frozen in the run snapshot.
  pub(crate) const fn tool_version(&self) -> Version {
    self.tool_version
  }
}

/// Small terminal state returned to the workflow.
///
/// The complete result stays in storage; this type carries no content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolStatusOutput {
  status: ToolResultStatus,
}

impl ToolStatusOutput {
  /// Wraps one terminal semantic state.
  pub(crate) const fn new(status: ToolResultStatus) -> Self {
    Self { status }
  }

  /// Returns the terminal semantic state.
  pub(crate) const fn status(self) -> ToolResultStatus {
    self.status
  }
}

/// Known reason that finalizes a call without a tool semantic result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolFinalizationReason {
  /// A definitive non-retryable failure of an idempotent tool.
  ToolFailed,
  /// Temporal exhausted the configured retry budget.
  RetriesExhausted,
  /// A non-idempotent failure whose start marker decides the uncertainty.
  NonIdempotentFailure,
  /// The result cannot be known because execution may have started.
  Unknown,
  /// The call failed before its start marker was written.
  NotExecuted,
  /// The call was omitted by the effective failure policy.
  Omitted,
  /// A precheck found no tool with that canonical name.
  UnknownTool,
  /// A precheck found the tool disabled for the run.
  Disabled,
  /// A precheck or workflow contract found invalid arguments.
  InvalidArguments,
  /// A worker-side concurrency classifier could not decide.
  ClassificationFailed,
}

impl ToolFinalizationReason {
  /// Returns the stable terminal status of this reason.
  ///
  /// [`Self::NonIdempotentFailure`] is resolved from the journal by the
  /// finalizer instead of using this fixed status.
  pub(crate) const fn status(self) -> ToolResultStatus {
    match self {
      Self::ToolFailed
      | Self::UnknownTool
      | Self::Disabled
      | Self::InvalidArguments
      | Self::ClassificationFailed => ToolResultStatus::Error,
      Self::RetriesExhausted => ToolResultStatus::RetriesExhausted,
      Self::NonIdempotentFailure | Self::Unknown => ToolResultStatus::Unknown,
      Self::NotExecuted => ToolResultStatus::NotExecuted,
      Self::Omitted => ToolResultStatus::Omitted,
    }
  }

  /// Returns the brief, stable model-facing content for this reason.
  pub(crate) const fn content(self) -> &'static str {
    match self {
      Self::ToolFailed => "tool call failed",
      Self::RetriesExhausted => "tool retries exhausted",
      Self::NonIdempotentFailure | Self::Unknown => "tool result unknown",
      Self::NotExecuted => "tool was not executed",
      Self::Omitted => "tool call omitted by policy",
      Self::UnknownTool => "tool does not exist",
      Self::Disabled => "tool is disabled",
      Self::InvalidArguments => "tool arguments are invalid",
      Self::ClassificationFailed => "tool concurrency classification failed",
    }
  }
}

/// Input of the finalization activity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFinalizationInput {
  call: ToolCallReference,
  reason: ToolFinalizationReason,
}

impl ToolFinalizationInput {
  /// Builds a finalization request from call identities and a category.
  pub(crate) const fn new(
    call: ToolCallReference,
    reason: ToolFinalizationReason,
  ) -> Self {
    Self { call, reason }
  }

  /// Returns the call identities.
  pub(crate) const fn call(&self) -> &ToolCallReference {
    &self.call
  }

  /// Returns the category that determines the terminal state.
  pub(crate) const fn reason(&self) -> ToolFinalizationReason {
    self.reason
  }
}

/// Executor for activity tools and their finalization.
pub(crate) struct ToolExecutor<'a> {
  storage: &'a dyn LogStorage,
  registry: &'a ToolRegistry,
  runtime: StreamRuntime,
}

impl<'a> ToolExecutor<'a> {
  /// Builds an executor over the worker storage, registry, and channel runtime.
  pub(crate) const fn new(
    storage: &'a dyn LogStorage,
    registry: &'a ToolRegistry,
    runtime: StreamRuntime,
  ) -> Self {
    Self {
      storage,
      registry,
      runtime,
    }
  }

  /// Executes one activity tool call idempotently.
  ///
  /// The result record is checked first: a retry that finds a terminal result
  /// returns its state without adding a start marker or invoking the tool.
  /// Otherwise the start marker is appended before the tool runs, and a
  /// concurrent winner is preserved when the result append reports it already
  /// exists.
  pub(crate) async fn execute(
    &self,
    input: &ToolExecutionInput,
    activity: &ToolActivityContext,
  ) -> Result<ToolStatusOutput, ToolActivityError> {
    let call = input.call();
    let state = store::call_state(
      self.storage,
      call.agent_id(),
      call.session_id(),
      call.message_id(),
      call.call_id(),
    )
    .await
    .map_err(|error| ToolActivityError::from_store(&error))?;
    if let CallRecordState::Terminal(result) = &state {
      return Ok(ToolStatusOutput::new(result.status()));
    }

    let tool = resolve_tool(
      self.registry,
      input.tool_name(),
      input.tool_version(),
      ToolKind::Activity,
    )?;
    let idempotency =
      tool.descriptor().metadata().idempotency().ok_or_else(|| {
        ToolActivityError::non_retryable(
          "tool_registry_mismatch",
          "activity tool has no idempotency contract",
        )
      })?;
    if matches!(state, CallRecordState::Started)
      && idempotency == Idempotency::None
    {
      return Err(ToolActivityError::non_retryable(
        "non_idempotent_already_started",
        "a non-idempotent call cannot run again after its start marker",
      ));
    }

    let stored = store::stored_call(
      self.storage,
      call.agent_id(),
      call.session_id(),
      call.message_id(),
      call.call_id(),
    )
    .await
    .map_err(|error| ToolActivityError::from_store(&error))?
    .ok_or_else(|| {
      ToolActivityError::non_retryable(
        "tool_call_missing",
        "the assistant message does not contain the requested call",
      )
    })?;
    if stored.has_invalid_arguments() {
      return Err(ToolActivityError::non_retryable(
        "invalid_arguments",
        "the stored call arguments are not a valid JSON object",
      ));
    }
    tool
      .validate_arguments(stored.arguments())
      .map_err(|error| {
        ToolActivityError::non_retryable("invalid_arguments", error.to_string())
      })?;

    append_start(self.storage, call).await?;

    let start_to_close = input
      .timeout()
      .unwrap_or(crate::tools::policy::DEFAULT_TOOL_TIMEOUT);
    let tool_context =
      tool_context(call, &self.runtime, activity, start_to_close);
    let outcome = with_tool_heartbeat(
      tool.activity_call(&tool_context, stored.arguments()),
      Arc::clone(activity.heartbeat()),
    )
    .await
    .map_err(|error| {
      ToolActivityError::retryable("tool_infrastructure", error.to_string())
    })?
    .map_err(ToolActivityError::from_invocation)?;
    let (status, serialized) = match outcome {
      ToolInvocationOutcome::Success(serialized) => {
        (ToolResultStatus::Success, serialized)
      }
      ToolInvocationOutcome::SemanticError(serialized) => {
        (ToolResultStatus::Error, serialized)
      }
      ToolInvocationOutcome::Infrastructure(error) => {
        return Err(ToolActivityError::retryable(
          "tool_infrastructure",
          error.to_string(),
        ));
      }
    };
    let result = ToolCallResult::new(
      call.message_id(),
      call.call_id(),
      status,
      serialized,
    );
    append_result(self.storage, call, result).await
  }

  /// Stores a brief terminal result for a definite or exhausted failure or a
  /// precheck omission.
  ///
  /// A non-idempotent failure consults the start marker: started without a
  /// result is `Unknown`, absent start is `NotExecuted`. Any result already
  /// stored wins and is never overwritten.
  pub(crate) async fn finalize(
    &self,
    input: &ToolFinalizationInput,
  ) -> Result<ToolStatusOutput, ToolActivityError> {
    let call = input.call();
    let reason = input.reason();
    let result = if reason == ToolFinalizationReason::NonIdempotentFailure {
      match store::call_state(
        self.storage,
        call.agent_id(),
        call.session_id(),
        call.message_id(),
        call.call_id(),
      )
      .await
      .map_err(|error| ToolActivityError::from_store(&error))?
      {
        CallRecordState::Terminal(result) => {
          return Ok(ToolStatusOutput::new(result.status()));
        }
        CallRecordState::Started => ToolCallResult::new(
          call.message_id(),
          call.call_id(),
          ToolResultStatus::Unknown,
          ToolFinalizationReason::Unknown.content(),
        ),
        CallRecordState::NotStarted => ToolCallResult::new(
          call.message_id(),
          call.call_id(),
          ToolResultStatus::NotExecuted,
          ToolFinalizationReason::NotExecuted.content(),
        ),
      }
    } else {
      ToolCallResult::new(
        call.message_id(),
        call.call_id(),
        reason.status(),
        reason.content(),
      )
    };
    append_result(self.storage, call, result).await
  }
}

#[cfg(test)]
mod tests {
  use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
  };

  use async_trait::async_trait;
  use rig_core::completion::Message;
  use rig_core::completion::message::{
    AssistantContent, AssistantMessage, ToolCall, ToolFunction, ToolName,
  };
  use rstest::rstest;
  use schemars::JsonSchema;
  use serde::{Deserialize, Serialize};
  use serde_json::json;

  use super::*;
  use crate::{
    memory::session::{
      AppendOutcome, LogMessage, inmemory::InMemoryLogStorage,
    },
    stream::{
      Attempt, EmitError, EmitOptions, StreamOptions,
      retry::ResolvedStreamConfig,
      test_support::{Reply, TestSink},
    },
    tools::{
      ActivityTool, ToolContext, ToolFailure, ToolInfrastructureError,
      activities::ToolHeartbeat,
      activity_tool,
      registry::activity_pending,
      store::{start_record, start_record_id},
    },
  };

  const MESSAGE_ID: &str = "01JGFJJZ00AAAAAAAAAAAAAAAA";
  const CALL_ID: &str = "call-1";

  #[derive(Debug, Deserialize, JsonSchema)]
  struct EchoArgs {
    text: String,
  }

  #[derive(Debug, Serialize)]
  struct EchoOutput {
    value: String,
  }

  #[derive(Debug, Serialize)]
  struct EchoError {
    code: u32,
  }

  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  enum Mode {
    Success,
    Semantic,
    Infrastructure,
    InfrastructureFirst,
  }

  type TrackedCounters =
    (Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>, Arc<AtomicUsize>);

  struct TestTool {
    calls: Arc<AtomicUsize>,
    keys: Arc<Mutex<Vec<String>>>,
    heartbeats: Arc<AtomicUsize>,
    mode: Mode,
  }

  impl TestTool {
    fn new(mode: Mode) -> (Self, TrackedCounters) {
      let calls = Arc::new(AtomicUsize::new(0));
      let keys = Arc::new(Mutex::new(Vec::new()));
      let heartbeats = Arc::new(AtomicUsize::new(0));
      let tool = Self {
        calls: Arc::clone(&calls),
        keys: Arc::clone(&keys),
        heartbeats: Arc::clone(&heartbeats),
        mode,
      };
      (tool, (calls, keys, heartbeats))
    }
  }

  #[activity_tool(
    name = "echo",
    version = "1.0.0",
    description = "Echo text.",
    idempotency = "natural",
    concurrency = safe
  )]
  impl ActivityTool for TestTool {
    type Args = EchoArgs;
    type Output = EchoOutput;
    type Error = EchoError;

    async fn call(
      &self,
      ctx: &ToolContext,
      args: EchoArgs,
    ) -> Result<EchoOutput, ToolFailure<EchoError>> {
      let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
      self
        .keys
        .lock()
        .expect("keys lock")
        .push(ctx.idempotency_key().to_owned());
      ctx.heartbeat().await?;
      self.heartbeats.fetch_add(1, Ordering::SeqCst);
      match self.mode {
        Mode::InfrastructureFirst if attempt == 0 => {
          drop(args);
          Err(ToolFailure::infrastructure("first attempt failed"))
        }
        Mode::Success | Mode::InfrastructureFirst => {
          Ok(EchoOutput { value: args.text })
        }
        Mode::Semantic => {
          drop(args);
          Err(ToolFailure::semantic(EchoError { code: 7 }))
        }
        Mode::Infrastructure => {
          drop(args);
          Err(ToolFailure::infrastructure("backend down"))
        }
      }
    }
  }

  struct NonIdempotentTool {
    calls: Arc<AtomicUsize>,
  }

  #[activity_tool(
    name = "once",
    version = "1.0.0",
    description = "Run once.",
    idempotency = "none",
    concurrency = unsafe
  )]
  impl ActivityTool for NonIdempotentTool {
    type Args = EchoArgs;
    type Output = EchoOutput;
    type Error = EchoError;

    async fn call(
      &self,
      ctx: &ToolContext,
      args: EchoArgs,
    ) -> Result<EchoOutput, ToolFailure<EchoError>> {
      self.calls.fetch_add(1, Ordering::SeqCst);
      ctx.heartbeat().await?;
      Ok(EchoOutput { value: args.text })
    }
  }

  #[derive(Default)]
  struct CountingHeartbeat {
    beats: Arc<AtomicUsize>,
  }

  #[async_trait]
  impl ToolHeartbeat for CountingHeartbeat {
    async fn beat(&self) -> Result<(), ToolInfrastructureError> {
      self.beats.fetch_add(1, Ordering::SeqCst);
      Ok(())
    }
  }

  struct FailingHeartbeat;

  #[async_trait]
  impl ToolHeartbeat for FailingHeartbeat {
    async fn beat(&self) -> Result<(), ToolInfrastructureError> {
      Err(ToolInfrastructureError::new("heartbeat down"))
    }
  }

  fn registry_for<T: ActivityTool>(tool: T) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.push_pending(activity_pending(tool));
    registry.finalize().expect("test registry builds");
    registry
  }

  fn call() -> ToolCallReference {
    ToolCallReference::new("agent", "session", MESSAGE_ID, CALL_ID)
  }

  fn runtime() -> crate::stream::StreamRuntime {
    crate::stream::StreamRuntime::test_runtime()
  }

  fn activity_context(
    heartbeat: Arc<dyn super::super::ToolHeartbeat>,
  ) -> super::super::ToolActivityContext {
    super::super::ToolActivityContext::new(heartbeat, 1, None)
  }

  fn input(tool_name: &str) -> ToolExecutionInput {
    ToolExecutionInput::new(
      call(),
      tool_name,
      Version::parse("1.0.0").expect("version"),
    )
  }

  async fn storage_with_call(
    tool_name: &str,
    args: serde_json::Value,
  ) -> InMemoryLogStorage {
    let storage = InMemoryLogStorage::new();
    let call = ToolCall::from_wire(
      CALL_ID,
      ToolFunction::new(ToolName::new(tool_name).expect("tool name"), args),
    );
    let message = Message::Assistant(AssistantMessage::new(vec![
      AssistantContent::ToolCall(call),
    ]));
    storage
      .append(
        "agent",
        "session",
        vec![
          LogMessage::new_with_id("agent", "session", message, MESSAGE_ID)
            .into(),
        ],
      )
      .await
      .expect("assistant message appends");
    storage
  }

  #[tokio::test]
  async fn stored_result_prevents_reexecution_and_start_marker() {
    let storage = storage_with_call("echo", json!({"text": "hello"})).await;
    let winner = ToolCallResult::new(
      MESSAGE_ID,
      CALL_ID,
      ToolResultStatus::Success,
      "stored",
    )
    .into_record("agent", "session")
    .expect("record builds");
    storage
      .append("agent", "session", vec![winner])
      .await
      .expect("winner appends");
    let (tool, (calls, keys, heartbeats)) = TestTool::new(Mode::Success);
    let registry = registry_for(tool);
    let executor = ToolExecutor::new(&storage, &registry, runtime());
    let heartbeat: Arc<dyn ToolHeartbeat> =
      Arc::new(CountingHeartbeat::default());

    let output = executor
      .execute(&input("echo"), &activity_context(heartbeat))
      .await
      .expect("stored result returns");

    assert_eq!(output.status(), ToolResultStatus::Success);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(keys.lock().expect("keys lock").is_empty());
    assert_eq!(heartbeats.load(Ordering::SeqCst), 0);
    assert!(
      storage
        .find_active_record(
          "agent",
          "session",
          &start_record_id(MESSAGE_ID, CALL_ID),
        )
        .await
        .expect("storage reads")
        .is_none()
    );
    let CallRecordState::Terminal(stored) =
      store::call_state(&storage, "agent", "session", MESSAGE_ID, CALL_ID)
        .await
        .expect("state reads")
    else {
      panic!("stored result is terminal");
    };
    assert_eq!(stored.content(), "stored");
  }

  #[rstest]
  #[case(Mode::Success, ToolResultStatus::Success)]
  #[case(Mode::Semantic, ToolResultStatus::Error)]
  #[tokio::test]
  async fn semantic_outcomes_are_stored_complete_and_return_only_status(
    #[case] mode: Mode,
    #[case] expected_status: ToolResultStatus,
  ) {
    let storage = storage_with_call("echo", json!({"text": "hello"})).await;
    let (tool, (calls, _, _)) = TestTool::new(mode);
    let registry = registry_for(tool);
    let executor = ToolExecutor::new(&storage, &registry, runtime());
    let heartbeat: Arc<dyn ToolHeartbeat> =
      Arc::new(CountingHeartbeat::default());

    let output = executor
      .execute(&input("echo"), &activity_context(heartbeat))
      .await
      .expect("tool executes");

    assert_eq!(output.status(), expected_status);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let serialized_output =
      serde_json::to_value(output).expect("output serializes");
    assert_eq!(
      serialized_output.as_object().map(serde_json::Map::len),
      Some(1)
    );
    assert!(serialized_output.get("content").is_none());
    assert!(!serialized_output.to_string().contains("hello"));
    let CallRecordState::Terminal(stored) =
      store::call_state(&storage, "agent", "session", MESSAGE_ID, CALL_ID)
        .await
        .expect("state reads")
    else {
      panic!("result is terminal");
    };
    let expected_content = match mode {
      Mode::Success => serde_json::to_string(&EchoOutput {
        value: "hello".to_owned(),
      })
      .expect("output serializes"),
      Mode::Semantic => {
        serde_json::to_string(&EchoError { code: 7 }).expect("error serializes")
      }
      Mode::Infrastructure | Mode::InfrastructureFirst => {
        panic!("only semantic cases reach this test")
      }
    };
    assert_eq!(stored.status(), expected_status);
    assert_eq!(stored.content(), expected_content);
  }

  #[tokio::test]
  async fn infrastructure_failure_is_retryable_and_keeps_start_marker() {
    let storage = storage_with_call("echo", json!({"text": "hello"})).await;
    let (tool, (calls, _, _)) = TestTool::new(Mode::Infrastructure);
    let registry = registry_for(tool);
    let executor = ToolExecutor::new(&storage, &registry, runtime());

    let error = executor
      .execute(
        &input("echo"),
        &activity_context(Arc::new(CountingHeartbeat::default())),
      )
      .await
      .expect_err("infrastructure fails");

    assert!(error.is_retryable());
    assert_eq!(error.stable_code(), "tool_infrastructure");
    assert!(error.to_string().contains("backend down"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
      storage
        .find_active_record(
          "agent",
          "session",
          &start_record_id(MESSAGE_ID, CALL_ID),
        )
        .await
        .expect("storage reads")
        .is_some()
    );
    assert_eq!(
      store::call_state(&storage, "agent", "session", MESSAGE_ID, CALL_ID)
        .await
        .expect("state reads"),
      CallRecordState::Started
    );
  }

  #[tokio::test]
  async fn retries_reuse_the_idempotency_key_and_heartbeat() {
    let storage = storage_with_call("echo", json!({"text": "hello"})).await;
    let (tool, (calls, keys, heartbeats)) =
      TestTool::new(Mode::InfrastructureFirst);
    let registry = registry_for(tool);
    let executor = ToolExecutor::new(&storage, &registry, runtime());
    let heartbeat: Arc<dyn ToolHeartbeat> =
      Arc::new(CountingHeartbeat::default());

    let first = executor
      .execute(&input("echo"), &activity_context(Arc::clone(&heartbeat)))
      .await
      .expect_err("first attempt fails");
    let second = executor
      .execute(&input("echo"), &activity_context(heartbeat))
      .await
      .expect("retry succeeds");

    assert!(first.is_retryable());
    assert_eq!(second.status(), ToolResultStatus::Success);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(heartbeats.load(Ordering::SeqCst), 2);
    {
      let keys = keys.lock().expect("keys lock");
      assert_eq!(keys.len(), 2);
      assert_eq!(keys.first(), keys.get(1));
      assert_eq!(
        keys.first().map(String::as_str),
        Some(
          super::super::context::idempotency_key(MESSAGE_ID, CALL_ID).as_str()
        )
      );
      assert_ne!(
        keys.first().map(String::as_str),
        Some(
          super::super::context::idempotency_key(MESSAGE_ID, "call-2").as_str()
        )
      );
    }
    let active = storage
      .active_records("agent", "session")
      .await
      .expect("records read");
    let starts = active
      .iter()
      .filter(|record| record.id() == start_record_id(MESSAGE_ID, CALL_ID))
      .count();
    assert_eq!(starts, 1);
  }

  #[tokio::test]
  async fn failed_heartbeat_is_infrastructure() {
    let storage = storage_with_call("echo", json!({"text": "hello"})).await;
    let (tool, (calls, _, _)) = TestTool::new(Mode::Success);
    let registry = registry_for(tool);
    let executor = ToolExecutor::new(&storage, &registry, runtime());

    let error = executor
      .execute(
        &input("echo"),
        &activity_context(Arc::new(FailingHeartbeat)),
      )
      .await
      .expect_err("heartbeat failure fails the activity");

    assert!(error.is_retryable());
    assert_eq!(error.stable_code(), "tool_infrastructure");
    assert!(error.to_string().contains("heartbeat down"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
      store::call_state(&storage, "agent", "session", MESSAGE_ID, CALL_ID)
        .await
        .expect("state reads"),
      CallRecordState::Started
    );
  }

  #[tokio::test]
  async fn non_idempotent_tool_never_reruns_after_start_marker() {
    let storage = storage_with_call("once", json!({"text": "hello"})).await;
    let start = start_record("agent", "session", MESSAGE_ID, CALL_ID)
      .expect("start builds");
    storage
      .append("agent", "session", vec![start])
      .await
      .expect("start appends");
    let calls = Arc::new(AtomicUsize::new(0));
    let registry = registry_for(NonIdempotentTool {
      calls: Arc::clone(&calls),
    });
    let executor = ToolExecutor::new(&storage, &registry, runtime());

    let error = executor
      .execute(
        &input("once"),
        &activity_context(Arc::new(CountingHeartbeat::default())),
      )
      .await
      .expect_err("started non-idempotent call is not repeated");

    assert!(!error.is_retryable());
    assert_eq!(error.stable_code(), "non_idempotent_already_started");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
  }

  #[rstest]
  #[case(true, ToolResultStatus::Unknown, "tool result unknown")]
  #[case(false, ToolResultStatus::NotExecuted, "tool was not executed")]
  #[tokio::test]
  async fn non_idempotent_finalization_derives_state_from_start_marker(
    #[case] started: bool,
    #[case] expected_status: ToolResultStatus,
    #[case] expected_content: &str,
  ) {
    let storage = storage_with_call("once", json!({"text": "hello"})).await;
    if started {
      storage
        .append(
          "agent",
          "session",
          vec![
            start_record("agent", "session", MESSAGE_ID, CALL_ID)
              .expect("start builds"),
          ],
        )
        .await
        .expect("start appends");
    }
    let registry = ToolRegistry::new();
    let executor = ToolExecutor::new(&storage, &registry, runtime());

    let output = executor
      .finalize(&ToolFinalizationInput::new(
        call(),
        ToolFinalizationReason::NonIdempotentFailure,
      ))
      .await
      .expect("finalization stores a result");

    assert_eq!(output.status(), expected_status);
    let CallRecordState::Terminal(result) =
      store::call_state(&storage, "agent", "session", MESSAGE_ID, CALL_ID)
        .await
        .expect("state reads")
    else {
      panic!("finalization result is terminal");
    };
    assert_eq!(result.status(), expected_status);
    assert_eq!(result.content(), expected_content);
  }

  #[rstest]
  #[case(ToolFinalizationReason::ToolFailed, ToolResultStatus::Error)]
  #[case(
    ToolFinalizationReason::RetriesExhausted,
    ToolResultStatus::RetriesExhausted
  )]
  #[case(ToolFinalizationReason::Unknown, ToolResultStatus::Unknown)]
  #[case(ToolFinalizationReason::NotExecuted, ToolResultStatus::NotExecuted)]
  #[case(ToolFinalizationReason::Omitted, ToolResultStatus::Omitted)]
  #[case(ToolFinalizationReason::UnknownTool, ToolResultStatus::Error)]
  #[case(ToolFinalizationReason::Disabled, ToolResultStatus::Error)]
  #[case(ToolFinalizationReason::InvalidArguments, ToolResultStatus::Error)]
  #[case(ToolFinalizationReason::ClassificationFailed, ToolResultStatus::Error)]
  #[tokio::test]
  async fn finalization_reasons_store_brief_stable_results(
    #[case] reason: ToolFinalizationReason,
    #[case] expected_status: ToolResultStatus,
  ) {
    let storage = InMemoryLogStorage::new();
    let registry = ToolRegistry::new();
    let executor = ToolExecutor::new(&storage, &registry, runtime());

    let output = executor
      .finalize(&ToolFinalizationInput::new(call(), reason))
      .await
      .expect("finalization stores a result");

    assert_eq!(output.status(), expected_status);
    let CallRecordState::Terminal(result) =
      store::call_state(&storage, "agent", "session", MESSAGE_ID, CALL_ID)
        .await
        .expect("state reads")
    else {
      panic!("finalization result is terminal");
    };
    assert_eq!(result.status(), reason.status());
    assert_eq!(result.content(), reason.content());
    assert!(result.content().len() <= 64);
  }

  #[tokio::test]
  async fn finalization_keeps_an_existing_winner() {
    let storage = InMemoryLogStorage::new();
    let winner = ToolCallResult::new(
      MESSAGE_ID,
      CALL_ID,
      ToolResultStatus::Success,
      "winner",
    )
    .into_record("agent", "session")
    .expect("record builds");
    storage
      .append("agent", "session", vec![winner])
      .await
      .expect("winner appends");
    let registry = ToolRegistry::new();
    let executor = ToolExecutor::new(&storage, &registry, runtime());

    let output = executor
      .finalize(&ToolFinalizationInput::new(
        call(),
        ToolFinalizationReason::RetriesExhausted,
      ))
      .await
      .expect("finalization returns the winner");

    assert_eq!(output.status(), ToolResultStatus::Success);
    let CallRecordState::Terminal(result) =
      store::call_state(&storage, "agent", "session", MESSAGE_ID, CALL_ID)
        .await
        .expect("state reads")
    else {
      panic!("winner is terminal");
    };
    assert_eq!(result.status(), ToolResultStatus::Success);
    assert_eq!(result.content(), "winner");
  }

  struct FailingResultStorage {
    inner: InMemoryLogStorage,
    fail_result_append: std::sync::atomic::AtomicBool,
  }

  #[async_trait]
  impl LogStorage for FailingResultStorage {
    async fn append(
      &self,
      agent_id: &str,
      session_id: &str,
      records: Vec<crate::memory::session::LogRecord>,
    ) -> Result<Vec<AppendOutcome>, crate::memory::session::LogError> {
      let is_result = records.iter().any(|record| {
        record
          .as_internal()
          .is_some_and(|internal| internal.id().contains(":result:"))
      });
      if is_result && self.fail_result_append.swap(false, Ordering::SeqCst) {
        return Err(crate::memory::session::LogError::Storage {
          source: Box::new(std::io::Error::other("storage down")),
        });
      }
      self.inner.append(agent_id, session_id, records).await
    }

    async fn find_active_record(
      &self,
      agent_id: &str,
      session_id: &str,
      record_id: &str,
    ) -> Result<
      Option<crate::memory::session::LogRecord>,
      crate::memory::session::LogError,
    > {
      self
        .inner
        .find_active_record(agent_id, session_id, record_id)
        .await
    }

    async fn active_records(
      &self,
      agent_id: &str,
      session_id: &str,
    ) -> Result<
      Vec<crate::memory::session::LogRecord>,
      crate::memory::session::LogError,
    > {
      self.inner.active_records(agent_id, session_id).await
    }

    async fn drain_next_batch(
      &self,
      agent_id: &str,
      session_id: &str,
      batch_index: usize,
    ) -> Result<
      Option<(usize, Vec<crate::memory::session::StoredLogMessage>)>,
      crate::memory::session::LogError,
    > {
      self
        .inner
        .drain_next_batch(agent_id, session_id, batch_index)
        .await
    }

    async fn delete_session(
      &self,
      agent_id: &str,
      session_id: &str,
    ) -> Result<(), crate::memory::session::LogError> {
      self.inner.delete_session(agent_id, session_id).await
    }
  }

  struct AppendOnlyStorage {
    inner: InMemoryLogStorage,
    appends: AtomicUsize,
  }

  #[async_trait]
  impl LogStorage for AppendOnlyStorage {
    async fn append(
      &self,
      agent_id: &str,
      session_id: &str,
      records: Vec<crate::memory::session::LogRecord>,
    ) -> Result<Vec<AppendOutcome>, crate::memory::session::LogError> {
      self.appends.fetch_add(1, Ordering::SeqCst);
      self.inner.append(agent_id, session_id, records).await
    }

    async fn find_active_record(
      &self,
      agent_id: &str,
      session_id: &str,
      record_id: &str,
    ) -> Result<
      Option<crate::memory::session::LogRecord>,
      crate::memory::session::LogError,
    > {
      self
        .inner
        .find_active_record(agent_id, session_id, record_id)
        .await
    }

    async fn active_records(
      &self,
      agent_id: &str,
      session_id: &str,
    ) -> Result<
      Vec<crate::memory::session::LogRecord>,
      crate::memory::session::LogError,
    > {
      self.inner.active_records(agent_id, session_id).await
    }

    async fn drain_next_batch(
      &self,
      agent_id: &str,
      session_id: &str,
      batch_index: usize,
    ) -> Result<
      Option<(usize, Vec<crate::memory::session::StoredLogMessage>)>,
      crate::memory::session::LogError,
    > {
      self
        .inner
        .drain_next_batch(agent_id, session_id, batch_index)
        .await
    }

    async fn delete_session(
      &self,
      _agent_id: &str,
      _session_id: &str,
    ) -> Result<(), crate::memory::session::LogError> {
      panic!("tool activities never delete journal sessions");
    }
  }

  #[tokio::test]
  async fn tool_activities_write_only_through_idempotent_append() {
    let inner = storage_with_call("echo", json!({"text": "hello"})).await;
    let storage = AppendOnlyStorage {
      inner,
      appends: AtomicUsize::new(0),
    };
    let (tool, (calls, _keys, _heartbeats)) = TestTool::new(Mode::Success);
    let registry = registry_for(tool);
    let executor = ToolExecutor::new(&storage, &registry, runtime());
    let heartbeat: Arc<dyn ToolHeartbeat> =
      Arc::new(CountingHeartbeat::default());

    executor
      .execute(&input("echo"), &activity_context(heartbeat))
      .await
      .expect("tool executes");
    assert_eq!(storage.appends.load(Ordering::SeqCst), 2);
    let omitted =
      ToolCallReference::new("agent", "session", MESSAGE_ID, "call-2");
    executor
      .finalize(&ToolFinalizationInput::new(
        omitted,
        ToolFinalizationReason::Omitted,
      ))
      .await
      .expect("finalization writes through append");

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(storage.appends.load(Ordering::SeqCst), 3);
  }

  #[tokio::test]
  async fn finalization_storage_failure_is_retryable_until_written() {
    let storage = FailingResultStorage {
      inner: InMemoryLogStorage::new(),
      fail_result_append: std::sync::atomic::AtomicBool::new(true),
    };
    let registry = ToolRegistry::new();
    let executor = ToolExecutor::new(&storage, &registry, runtime());

    let first = executor
      .finalize(&ToolFinalizationInput::new(
        call(),
        ToolFinalizationReason::RetriesExhausted,
      ))
      .await
      .expect_err("first write fails");
    let second = executor
      .finalize(&ToolFinalizationInput::new(
        call(),
        ToolFinalizationReason::RetriesExhausted,
      ))
      .await
      .expect("retry confirms write");

    assert!(first.is_retryable());
    assert_eq!(first.stable_code(), "storage_unavailable");
    assert_eq!(second.status(), ToolResultStatus::RetriesExhausted);
  }
  #[derive(Clone, Copy, PartialEq, Eq)]
  enum EmitMode {
    Complete,
    CompleteFailFirst,
    StreamFailFirst,
    Slow,
  }

  struct EmitTool {
    mode: EmitMode,
    calls: Arc<AtomicUsize>,
  }

  #[activity_tool(
    name = "emitter",
    version = "1.0.0",
    description = "Emit channel messages.",
    idempotency = "natural",
    concurrency = safe
  )]
  impl ActivityTool for EmitTool {
    type Args = EchoArgs;
    type Output = EchoOutput;
    type Error = EmitError;

    async fn call(
      &self,
      ctx: &ToolContext,
      args: EchoArgs,
    ) -> Result<EchoOutput, ToolFailure<EmitError>> {
      let emitter = ctx.emitter();
      match self.mode {
        EmitMode::Complete | EmitMode::CompleteFailFirst => {
          emitter
            .emit(
              "tool.complete",
              serde_json::json!({ "value": args.text }),
              EmitOptions::new(),
            )
            .await?;
          if self.mode == EmitMode::CompleteFailFirst
            && self.calls.fetch_add(1, Ordering::SeqCst) == 0
          {
            return Err(ToolFailure::infrastructure("retry"));
          }
        }
        EmitMode::StreamFailFirst => {
          let call = self.calls.fetch_add(1, Ordering::SeqCst);
          let mut stream = emitter
            .stream(
              "tool.stream",
              Some(ctx.idempotency_key()),
              StreamOptions::new(),
            )
            .start()
            .await?;
          stream.delta("a").await?;
          if self.mode == EmitMode::StreamFailFirst && call == 0 {
            return Err(ToolFailure::infrastructure("retry"));
          }
          stream.finish().await?;
        }
        EmitMode::Slow => {
          tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
      }
      Ok(EchoOutput { value: args.text })
    }
  }

  fn runtime_with_sink(sink: &TestSink) -> StreamRuntime {
    let shared: Arc<dyn crate::stream::MessageSink> = Arc::new(sink.clone());
    StreamRuntime::new(shared, ResolvedStreamConfig::default())
  }

  fn emit_registry(mode: EmitMode) -> (ToolRegistry, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let registry = registry_for(EmitTool {
      mode,
      calls: Arc::clone(&calls),
    });
    (registry, calls)
  }

  struct TimedHeartbeat {
    beats: Arc<AtomicUsize>,
    timeout: Option<std::time::Duration>,
  }

  impl TimedHeartbeat {
    fn new(timeout: Option<std::time::Duration>) -> (Self, Arc<AtomicUsize>) {
      let beats = Arc::new(AtomicUsize::new(0));
      (
        Self {
          beats: Arc::clone(&beats),
          timeout,
        },
        beats,
      )
    }
  }

  #[async_trait]
  impl ToolHeartbeat for TimedHeartbeat {
    async fn beat(&self) -> Result<(), ToolInfrastructureError> {
      self.beats.fetch_add(1, Ordering::SeqCst);
      Ok(())
    }

    fn heartbeat_timeout(&self) -> Option<std::time::Duration> {
      self.timeout
    }
  }

  fn heartbeat_context(
    heartbeat: Arc<TimedHeartbeat>,
    attempt: u32,
    deadline: Option<std::time::SystemTime>,
  ) -> ToolActivityContext {
    ToolActivityContext::new(heartbeat, attempt, deadline)
  }

  #[tokio::test]
  async fn tool_emitter_fixes_source_from_execution_context() {
    let sink = TestSink::confirming();
    let runtime = runtime_with_sink(&sink);
    let storage = storage_with_call("emitter", json!({"text": "hello"})).await;
    let (registry, _calls) = emit_registry(EmitMode::Complete);
    let executor = ToolExecutor::new(&storage, &registry, runtime);
    let (heartbeat, _beats) = TimedHeartbeat::new(None);
    let activity = heartbeat_context(Arc::new(heartbeat), 1, None);

    let output = executor
      .execute(&input("emitter"), &activity)
      .await
      .expect("emission succeeds");

    assert_eq!(output.status(), ToolResultStatus::Success);
    let received = sink.received();
    let envelope = received.first().expect("one envelope");
    assert_eq!(envelope.kind(), "tool.complete");
    assert_eq!(envelope.source().agent_id(), "agent");
    assert_eq!(envelope.source().session_id(), "session");
    assert_eq!(envelope.body(), &json!({"value": "hello"}));
  }

  #[tokio::test]
  async fn complete_emission_keeps_event_id_across_attempts() {
    let sink = TestSink::confirming();
    let runtime = runtime_with_sink(&sink);
    let storage = storage_with_call("emitter", json!({"text": "hello"})).await;
    let (registry, calls) = emit_registry(EmitMode::CompleteFailFirst);
    let executor = ToolExecutor::new(&storage, &registry, runtime);
    let (heartbeat, _beats) = TimedHeartbeat::new(None);
    let heartbeat = Arc::new(heartbeat);

    let first = executor
      .execute(
        &input("emitter"),
        &heartbeat_context(Arc::clone(&heartbeat), 1, None),
      )
      .await
      .expect_err("first attempt fails after emitting");
    assert!(first.is_retryable());

    let second = executor
      .execute(&input("emitter"), &heartbeat_context(heartbeat, 2, None))
      .await
      .expect("second attempt succeeds");
    assert_eq!(second.status(), ToolResultStatus::Success);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let sent = sink.sent();
    assert_eq!(sent.len(), 2);
    let first = sent.first().expect("first send");
    let second = sent.get(1).expect("second send");
    assert_eq!(first.event_id(), second.event_id());
    assert_eq!(sink.duplicates(), 1);
  }

  #[tokio::test]
  async fn stream_emission_retry_uses_a_higher_attempt_and_same_stream() {
    let sink = TestSink::confirming();
    let runtime = runtime_with_sink(&sink);
    let storage = storage_with_call("emitter", json!({"text": "hello"})).await;
    let (registry, calls) = emit_registry(EmitMode::StreamFailFirst);
    let executor = ToolExecutor::new(&storage, &registry, runtime);
    let (heartbeat, _beats) = TimedHeartbeat::new(None);
    let heartbeat = Arc::new(heartbeat);

    let first = executor
      .execute(
        &input("emitter"),
        &heartbeat_context(Arc::clone(&heartbeat), 1, None),
      )
      .await
      .expect_err("first attempt fails after opening the stream");
    assert!(first.is_retryable());

    let second = executor
      .execute(&input("emitter"), &heartbeat_context(heartbeat, 2, None))
      .await
      .expect("second attempt succeeds");
    assert_eq!(second.status(), ToolResultStatus::Success);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let sent = sink.sent();
    let chunks: Vec<_> = sent
      .iter()
      .filter_map(|envelope| envelope.chunk().cloned())
      .collect();
    assert_ne!(chunks.len(), 0);
    let stream_id = chunks.first().expect("chunk present").stream_id().clone();
    assert!(chunks.iter().all(|chunk| chunk.stream_id() == &stream_id));
    let first_attempt = Attempt::new(1, 0);
    let second_attempt = Attempt::new(2, 0);
    assert!(chunks.iter().any(|chunk| chunk.attempt() == first_attempt));
    assert!(chunks.iter().any(|chunk| chunk.attempt() == second_attempt));
    let stream = sink.stream(&stream_id).expect("stream reconstructed");
    assert_eq!(stream.attempt(), second_attempt);
    assert!(stream.is_completed());
  }

  #[tokio::test(start_paused = true)]
  async fn tool_timeout_shorter_than_window_returns_semantic_unconfirmed() {
    let sink = TestSink::scripted([], Reply::retryable());
    let runtime = runtime_with_sink(&sink);
    let storage = storage_with_call("emitter", json!({"text": "hello"})).await;
    let (registry, _calls) = emit_registry(EmitMode::Complete);
    let executor = ToolExecutor::new(&storage, &registry, runtime);
    let (heartbeat, _beats) = TimedHeartbeat::new(None);
    let deadline = std::time::SystemTime::now()
      .checked_add(std::time::Duration::from_secs(5))
      .expect("deadline fits");
    let activity = heartbeat_context(Arc::new(heartbeat), 1, Some(deadline));
    let input =
      input("emitter").with_timeout(std::time::Duration::from_secs(5));

    let output = executor
      .execute(&input, &activity)
      .await
      .expect("emission failure becomes a semantic tool result");
    assert_eq!(output.status(), ToolResultStatus::Error);
    let CallRecordState::Terminal(result) =
      store::call_state(&storage, "agent", "session", MESSAGE_ID, CALL_ID)
        .await
        .expect("state reads")
    else {
      panic!("tool result is terminal");
    };
    assert!(result.content().contains("budget_exhausted"));
    assert!(sink.sends() >= 1);
  }

  #[tokio::test(start_paused = true)]
  async fn runtime_heartbeats_during_tool_execution() {
    let sink = TestSink::confirming();
    let runtime = runtime_with_sink(&sink);
    let storage = storage_with_call("emitter", json!({"text": "hello"})).await;
    let (registry, _calls) = emit_registry(EmitMode::Slow);
    let executor = ToolExecutor::new(&storage, &registry, runtime);
    let (heartbeat, beats) =
      TimedHeartbeat::new(Some(std::time::Duration::from_millis(20)));
    let activity = heartbeat_context(Arc::new(heartbeat), 1, None);

    let output = executor
      .execute(&input("emitter"), &activity)
      .await
      .expect("slow tool succeeds");
    assert_eq!(output.status(), ToolResultStatus::Success);
    assert!(beats.load(Ordering::SeqCst) >= 2);
  }

  #[tokio::test(start_paused = true)]
  async fn runtime_heartbeats_during_emission_wait() {
    let sink = TestSink::scripted(
      [Reply::confirm_after(std::time::Duration::from_millis(100))],
      Reply::confirm(),
    );
    let runtime = runtime_with_sink(&sink);
    let storage = storage_with_call("emitter", json!({"text": "hello"})).await;
    let (registry, _calls) = emit_registry(EmitMode::Complete);
    let executor = ToolExecutor::new(&storage, &registry, runtime);
    let (heartbeat, beats) =
      TimedHeartbeat::new(Some(std::time::Duration::from_millis(20)));
    let activity = heartbeat_context(Arc::new(heartbeat), 1, None);

    let output = executor
      .execute(&input("emitter"), &activity)
      .await
      .expect("slow emission succeeds");
    assert_eq!(output.status(), ToolResultStatus::Success);
    assert!(beats.load(Ordering::SeqCst) >= 2);
  }
}
