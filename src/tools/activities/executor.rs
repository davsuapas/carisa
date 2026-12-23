//! Generic activity tool executor and terminal-result finalization.
//!
//! The executor is independent of Temporal contexts: the Temporal adapter
//! provides a [`ToolHeartbeat`] and converts [`ToolActivityError`] into a
//! short stable application failure. Tests drive the same logic with an
//! in-memory heartbeat and storage.
//!
//! # Decisions owned here
//!
//! - A stored terminal result is returned before any work, so a Temporal
//!   retry never runs the tool or writes a second start marker. The first
//!   result append wins and a later writer reads that winner.
//! - A semantic outcome (`Success` or the tool's own `Error`) is stored
//!   complete and only its status returns to the workflow.
//! - Infrastructure failures cross as retryable short codes; a non-idempotent
//!   call cannot run twice after its start marker.
//! - Finalization turns a definitive or exhausted failure, precheck error, or
//!   omitted call into one brief terminal result with the same deterministic
//!   result id and `append`, so the workflow never advances without a stored
//!   outcome for every call.

#![expect(
  unreachable_pub,
  reason = "Temporal activity interface types require pub declarations inside \
            this crate-private module"
)]

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::{
  ToolActivityError, ToolCallReference, ToolHeartbeat, append_result,
  append_start, idempotency_key, resolve_tool,
};
use crate::{
  memory::session::LogStorage,
  tools::{
    implementation::ToolContext,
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
  tool_version: super::Version,
}

impl ToolExecutionInput {
  /// Builds the execution input from call identities and tool version.
  pub(crate) fn new(
    call: ToolCallReference,
    tool_name: impl Into<String>,
    tool_version: super::Version,
  ) -> Self {
    Self {
      call,
      tool_name: tool_name.into(),
      tool_version,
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
  pub(crate) const fn tool_version(&self) -> super::Version {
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
}

impl<'a> ToolExecutor<'a> {
  /// Builds an executor over the worker storage and compiled registry.
  pub(crate) const fn new(
    storage: &'a dyn LogStorage,
    registry: &'a ToolRegistry,
  ) -> Self {
    Self { storage, registry }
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
    heartbeat: Arc<dyn ToolHeartbeat>,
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

    let key = idempotency_key(call.message_id(), call.call_id());
    let tool_context = context_with_heartbeat(key, heartbeat);
    let outcome = tool
      .activity_call(&tool_context, stored.arguments())
      .await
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

fn context_with_heartbeat(
  key: String,
  heartbeat: Arc<dyn ToolHeartbeat>,
) -> ToolContext {
  ToolContext::with_heartbeat(key, move || {
    let heartbeat = Arc::clone(&heartbeat);
    async move { heartbeat.beat().await }
  })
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
    tools::{
      ActivityTool, ToolFailure, ToolInfrastructureError, activity_tool,
      descriptor::Version,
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
    let executor = ToolExecutor::new(&storage, &registry);
    let heartbeat: Arc<dyn ToolHeartbeat> =
      Arc::new(CountingHeartbeat::default());

    let output = executor
      .execute(&input("echo"), heartbeat)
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
    let executor = ToolExecutor::new(&storage, &registry);
    let heartbeat: Arc<dyn ToolHeartbeat> =
      Arc::new(CountingHeartbeat::default());

    let output = executor
      .execute(&input("echo"), heartbeat)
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
    let executor = ToolExecutor::new(&storage, &registry);

    let error = executor
      .execute(&input("echo"), Arc::new(CountingHeartbeat::default()))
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
    let executor = ToolExecutor::new(&storage, &registry);
    let heartbeat: Arc<dyn ToolHeartbeat> =
      Arc::new(CountingHeartbeat::default());

    let first = executor
      .execute(&input("echo"), Arc::clone(&heartbeat))
      .await
      .expect_err("first attempt fails");
    let second = executor
      .execute(&input("echo"), heartbeat)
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
        Some(super::super::idempotency_key(MESSAGE_ID, CALL_ID).as_str())
      );
      assert_ne!(
        keys.first().map(String::as_str),
        Some(super::super::idempotency_key(MESSAGE_ID, "call-2").as_str())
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
    let executor = ToolExecutor::new(&storage, &registry);

    let error = executor
      .execute(&input("echo"), Arc::new(FailingHeartbeat))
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
    let executor = ToolExecutor::new(&storage, &registry);

    let error = executor
      .execute(&input("once"), Arc::new(CountingHeartbeat::default()))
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
    let executor = ToolExecutor::new(&storage, &registry);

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
    let executor = ToolExecutor::new(&storage, &registry);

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
    let executor = ToolExecutor::new(&storage, &registry);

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
    let executor = ToolExecutor::new(&storage, &registry);
    let heartbeat: Arc<dyn ToolHeartbeat> =
      Arc::new(CountingHeartbeat::default());

    executor
      .execute(&input("echo"), heartbeat)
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
    let executor = ToolExecutor::new(&storage, &registry);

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
}
