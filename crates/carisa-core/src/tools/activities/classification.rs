//! Worker-side concurrency classification for dynamic activity tools.
//!
//! The workflow never reads tool arguments. For each valid, enabled activity
//! call whose frozen snapshot class is dynamic, one classification activity
//! reads the stored arguments, decodes the tool's typed `Args`, and runs the
//! pure worker-side classifier.
//!
//! # Behavior
//!
//! ## Classification
//!
//! The activity returns only call identifiers and one of two concurrency
//! classes or a brief failure category; arguments and intermediate values
//! never cross the activity boundary.
//!
//! Calls in one batch are classified independently. A missing call, malformed
//! arguments, or a classifier decode failure marks only that call as failed
//! without cancelling the classification of the others. Only a storage read
//! failure fails the activity so Temporal can retry it. Static activity tools
//! and workflow tools are never classified by a worker classifier; such
//! requests are rejected per call without evaluating any classifier.
//!
//! # How it works
//!
//! ```text
//! ToolClassificationInput (message identity + call_id/name/version list)
//!   for each request independently:
//!     resolve compiled activity tool with dynamic concurrency?
//!       no -> ClassificationFailed (no classifier call)
//!       yes -> read stored call args -> decode Args -> run pure classifier
//!              -> Safe | Unsafe | ClassificationFailed
//!   storage read error -> retryable activity failure (whole request)
//!   output -> only call_id + Safe/Unsafe/ClassificationFailed
//! ```

#![expect(
  unreachable_pub,
  reason = "Temporal activity interface types require pub declarations inside \
            this crate-private module"
)]

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::ToolActivityError;
use crate::{
  memory::session::{LogStorage, MessageId},
  tools::{
    ConcurrencySpec,
    descriptor::{CanonicalName, Version},
    metadata::{Concurrency, ToolKind},
    registry::ToolRegistry,
    store,
  },
};

/// Input of the batch concurrency classification activity.
///
/// It contains only call identities, canonical tool names, and frozen tool
/// versions. Tool arguments are read from the stored assistant message by the
/// worker and never travel in this payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolClassificationInput {
  agent_id: String,
  session_id: String,
  message_id: MessageId,
  calls: Vec<ToolClassificationRequest>,
}

impl ToolClassificationInput {
  /// Builds a classification request for the calls of one message.
  pub(crate) fn new(
    agent_id: impl Into<String>,
    session_id: impl Into<String>,
    message_id: impl Into<MessageId>,
    calls: Vec<ToolClassificationRequest>,
  ) -> Self {
    Self {
      agent_id: agent_id.into(),
      session_id: session_id.into(),
      message_id: message_id.into(),
      calls,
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

  /// Returns the assistant message that requested the calls.
  pub(crate) fn message_id(&self) -> &str {
    &self.message_id
  }

  /// Returns the calls to classify in original message order.
  pub(crate) fn calls(&self) -> &[ToolClassificationRequest] {
    &self.calls
  }
}

/// One call to classify in the worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolClassificationRequest {
  call_id: String,
  tool_name: String,
  tool_version: Version,
}

impl ToolClassificationRequest {
  /// Builds one classification request from call identity and tool version.
  pub(crate) fn new(
    call_id: impl Into<String>,
    tool_name: impl Into<String>,
    tool_version: Version,
  ) -> Self {
    Self {
      call_id: call_id.into(),
      tool_name: tool_name.into(),
      tool_version,
    }
  }

  /// Returns the provider call identifier.
  pub(crate) fn call_id(&self) -> &str {
    &self.call_id
  }

  /// Returns the canonical tool name frozen in the run snapshot.
  pub(crate) fn tool_name(&self) -> &str {
    &self.tool_name
  }

  /// Returns the exact tool version frozen in the run snapshot.
  pub(crate) const fn tool_version(&self) -> Version {
    self.tool_version
  }
}

/// Class obtained for one call, or a brief failure category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClassifiedConcurrency {
  /// The call may share a parallel block.
  Safe,
  /// The call must run as a barrier.
  Unsafe,
  /// The classifier could not decide this call.
  ClassificationFailed,
}

/// Output class of one call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassifiedCall {
  call_id: String,
  class: ClassifiedConcurrency,
}

impl ClassifiedCall {
  /// Builds the class result of one call.
  pub(crate) fn new(
    call_id: impl Into<String>,
    class: ClassifiedConcurrency,
  ) -> Self {
    Self {
      call_id: call_id.into(),
      class,
    }
  }

  /// Returns the provider call identifier.
  pub(crate) fn call_id(&self) -> &str {
    &self.call_id
  }

  /// Returns the class or failure category.
  pub(crate) const fn class(&self) -> ClassifiedConcurrency {
    self.class
  }
}

/// Output of the batch concurrency classification activity.
///
/// It carries only call identifiers and classes or failure categories in the
/// original request order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolClassificationOutput {
  calls: Vec<ClassifiedCall>,
}

impl ToolClassificationOutput {
  /// Builds an output from classified calls.
  pub(crate) const fn new(calls: Vec<ClassifiedCall>) -> Self {
    Self { calls }
  }

  /// Returns the classified calls in original request order.
  pub(crate) fn calls(&self) -> &[ClassifiedCall] {
    &self.calls
  }
}

/// Worker-side classifier over storage and the compiled tool registry.
pub(crate) struct ToolClassifier<'a> {
  storage: &'a dyn LogStorage,
  registry: &'a ToolRegistry,
}

impl<'a> ToolClassifier<'a> {
  /// Builds the classifier from worker dependencies.
  pub(crate) const fn new(
    storage: &'a dyn LogStorage,
    registry: &'a ToolRegistry,
  ) -> Self {
    Self { storage, registry }
  }

  /// Classifies every requested call independently.
  ///
  /// Storage read failures fail the activity so Temporal retries it. Every
  /// other per-call problem becomes
  /// [`ClassifiedConcurrency::ClassificationFailed`]
  /// for that call only.
  pub(crate) async fn classify(
    &self,
    input: &ToolClassificationInput,
  ) -> Result<ToolClassificationOutput, ToolActivityError> {
    let stored = store::stored_calls(
      self.storage,
      input.agent_id(),
      input.session_id(),
      input.message_id(),
    )
    .await
    .map_err(|error| ToolActivityError::from_store(&error))?;
    let mut calls = Vec::with_capacity(input.calls().len());
    for request in input.calls() {
      let class = self.classify_one(request, stored.as_ref());
      calls.push(ClassifiedCall::new(request.call_id(), class));
    }
    Ok(ToolClassificationOutput::new(calls))
  }

  fn classify_one(
    &self,
    request: &ToolClassificationRequest,
    stored_calls: Option<&HashMap<String, store::StoredToolCall>>,
  ) -> ClassifiedConcurrency {
    let Ok(name) = CanonicalName::parse(request.tool_name()) else {
      return ClassifiedConcurrency::ClassificationFailed;
    };
    let Ok(tool) = self.registry.resolve(&name, request.tool_version().major())
    else {
      return ClassifiedConcurrency::ClassificationFailed;
    };
    if tool.kind() != ToolKind::Activity
      || tool.descriptor().metadata().concurrency()
        != ConcurrencySpec::Classified
    {
      return ClassifiedConcurrency::ClassificationFailed;
    }

    let Some(stored) =
      stored_calls.and_then(|calls| calls.get(request.call_id()))
    else {
      return ClassifiedConcurrency::ClassificationFailed;
    };
    if stored.has_invalid_arguments() || stored.name() != request.tool_name() {
      return ClassifiedConcurrency::ClassificationFailed;
    }

    match tool.classify(stored.arguments()) {
      Ok(Concurrency::Safe) => ClassifiedConcurrency::Safe,
      Ok(Concurrency::Unsafe) => ClassifiedConcurrency::Unsafe,
      Err(_) => ClassifiedConcurrency::ClassificationFailed,
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};

  use async_trait::async_trait;
  use rig_core::completion::{
    Message,
    message::{
      AssistantContent, AssistantMessage, ToolCall, ToolFunction, ToolName,
    },
  };
  use rstest::rstest;
  use schemars::JsonSchema;
  use serde::{Deserialize, Serialize};
  use serde_json::json;

  use super::*;
  use crate::{
    memory::session::{
      AppendOutcome, LogError, LogMessage, LogRecord, StoredLogMessage,
      inmemory::InMemoryLogStorage,
    },
    tools::{
      ActivityTool, Idempotency, ToolContext, ToolFailure,
      implementation::WorkflowTool,
      registry::{activity_pending, workflow_pending},
    },
  };

  const MESSAGE_ID: &str = "01JGFJJZ00AAAAAAAAAAAAAAAA";

  #[derive(Debug, Deserialize, JsonSchema)]
  struct ModeArgs {
    mode: String,
  }

  #[derive(Debug, Serialize)]
  struct Output;

  #[derive(Debug, Serialize)]
  struct Error;

  struct DynamicTool;

  fn classify_mode(args: &ModeArgs) -> Concurrency {
    if args.mode == "private" {
      Concurrency::Unsafe
    } else {
      Concurrency::Safe
    }
  }

  #[carisa_tools_macros::activity_tool(
    name = "dynamic",
    version = "1.0.0",
    description = "Dynamic tool.",
    idempotency = "natural",
    concurrency = classify_mode
  )]
  impl ActivityTool for DynamicTool {
    type Args = ModeArgs;
    type Output = Output;
    type Error = Error;

    fn call(
      &self,
      _ctx: &ToolContext,
      _args: ModeArgs,
    ) -> impl Future<Output = Result<Output, ToolFailure<Error>>> + Send {
      std::future::ready(Ok(Output))
    }
  }

  static STATIC_CLASSIFIER_CALLS: AtomicUsize = AtomicUsize::new(0);

  struct StaticSpyTool;

  impl ActivityTool for StaticSpyTool {
    const NAME: &'static str = "static_spy";
    const VERSION: &'static str = "1.0.0";
    const DESCRIPTION: &'static str = "Static concurrency spy.";
    const IDEMPOTENCY: Idempotency = Idempotency::Natural;
    const CONCURRENCY: Option<Concurrency> = Some(Concurrency::Safe);
    type Args = ModeArgs;
    type Output = Output;
    type Error = Error;

    fn classify(args: &ModeArgs) -> Concurrency {
      let _ = args;
      STATIC_CLASSIFIER_CALLS.fetch_add(1, Ordering::SeqCst);
      Concurrency::Safe
    }

    fn call(
      &self,
      _ctx: &ToolContext,
      _args: ModeArgs,
    ) -> impl Future<Output = Result<Output, ToolFailure<Error>>> + Send {
      std::future::ready(Ok(Output))
    }
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  struct WorkflowArgs {
    #[expect(
      dead_code,
      reason = "the schema is built from field names, not values"
    )]
    value: String,
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  struct WorkflowView {
    value: String,
  }

  #[derive(Debug, Serialize, Deserialize)]
  struct WorkflowDecision {
    decision: bool,
  }

  struct ClassifiedWorkflowTool;

  #[carisa_tools_macros::workflow_tool(
    name = "workflow_classified",
    version = "1.0.0",
    description = "Workflow tool for classification guard."
  )]
  impl WorkflowTool for ClassifiedWorkflowTool {
    type Args = WorkflowArgs;
    type View = WorkflowView;
    type Decision = WorkflowDecision;
    type Output = WorkflowDecision;
    type Error = Error;

    fn decide(view: WorkflowView) -> WorkflowDecision {
      WorkflowDecision {
        decision: !view.value.is_empty(),
      }
    }

    fn materialize(
      &self,
      _ctx: &ToolContext,
      _args: WorkflowArgs,
      decision: WorkflowDecision,
    ) -> impl Future<Output = Result<WorkflowDecision, ToolFailure<Error>>> + Send
    {
      std::future::ready(Ok(decision))
    }
  }

  fn registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.push_pending(activity_pending(DynamicTool));
    registry.push_pending(activity_pending(StaticSpyTool));
    registry.push_pending(workflow_pending(ClassifiedWorkflowTool));
    registry.finalize().expect("registry builds");
    registry
  }

  fn version() -> Version {
    Version::parse("1.0.0").expect("valid version")
  }

  async fn storage_with_calls(
    calls: Vec<(&str, serde_json::Value)>,
  ) -> InMemoryLogStorage {
    let storage = InMemoryLogStorage::new();
    let content = calls
      .into_iter()
      .map(|(id, args)| {
        AssistantContent::ToolCall(ToolCall::from_wire(
          id,
          ToolFunction::new(ToolName::new("dynamic").expect("tool name"), args),
        ))
      })
      .collect();
    let message = Message::Assistant(AssistantMessage::new(content));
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

  fn request(call_id: &str, tool_name: &str) -> ToolClassificationRequest {
    ToolClassificationRequest::new(call_id, tool_name, version())
  }

  #[tokio::test]
  async fn calls_of_the_same_tool_receive_classes_from_their_arguments() {
    let storage = storage_with_calls(vec![
      ("call-1", json!({"mode": "public"})),
      ("call-2", json!({"mode": "private"})),
    ])
    .await;
    let registry = registry();
    let classifier = ToolClassifier::new(&storage, &registry);
    let input = ToolClassificationInput::new(
      "agent",
      "session",
      MESSAGE_ID,
      vec![request("call-1", "dynamic"), request("call-2", "dynamic")],
    );

    let output = classifier
      .classify(&input)
      .await
      .expect("classification succeeds");

    assert_eq!(
      output.calls(),
      [
        ClassifiedCall::new("call-1", ClassifiedConcurrency::Safe),
        ClassifiedCall::new("call-2", ClassifiedConcurrency::Unsafe),
      ]
    );
    let rendered_input = serde_json::to_string(&input).expect("input encodes");
    assert!(!rendered_input.contains("public"));
    assert!(!rendered_input.contains("private"));
    let rendered_output =
      serde_json::to_string(&output).expect("output encodes");
    assert!(!rendered_output.contains("public"));
    assert!(!rendered_output.contains("private"));
    let value = serde_json::to_value(&output).expect("output value");
    let calls = value
      .get("calls")
      .and_then(serde_json::Value::as_array)
      .expect("calls array");
    for call in calls {
      let object = call.as_object().expect("call object");
      assert_eq!(object.len(), 2);
      assert!(object.contains_key("call_id"));
      assert!(object.contains_key("class"));
    }
  }

  #[tokio::test]
  async fn a_bad_classification_does_not_remove_the_other_classes() {
    let storage = storage_with_calls(vec![
      ("call-bad", json!({"mode": 7})),
      ("call-good", json!({"mode": "private"})),
    ])
    .await;
    let registry = registry();
    let classifier = ToolClassifier::new(&storage, &registry);
    let input = ToolClassificationInput::new(
      "agent",
      "session",
      MESSAGE_ID,
      vec![
        request("call-bad", "dynamic"),
        request("call-missing", "dynamic"),
        request("call-good", "dynamic"),
      ],
    );

    let output = classifier
      .classify(&input)
      .await
      .expect("per-call failure stays in the output");

    assert_eq!(
      output.calls(),
      [
        ClassifiedCall::new(
          "call-bad",
          ClassifiedConcurrency::ClassificationFailed
        ),
        ClassifiedCall::new(
          "call-missing",
          ClassifiedConcurrency::ClassificationFailed
        ),
        ClassifiedCall::new("call-good", ClassifiedConcurrency::Unsafe),
      ]
    );
  }

  #[rstest]
  #[case("static_spy")]
  #[case("workflow_classified")]
  #[tokio::test]
  async fn static_and_workflow_tools_never_invoke_a_classifier(
    #[case] tool_name: &str,
  ) {
    STATIC_CLASSIFIER_CALLS.store(0, Ordering::SeqCst);
    let storage = storage_with_calls(vec![(
      "call-1",
      json!({"mode": "private", "value": "x"}),
    )])
    .await;
    let registry = registry();
    let classifier = ToolClassifier::new(&storage, &registry);
    let input = ToolClassificationInput::new(
      "agent",
      "session",
      MESSAGE_ID,
      vec![request("call-1", tool_name)],
    );

    let output = classifier
      .classify(&input)
      .await
      .expect("static and workflow calls are rejected per call");

    assert_eq!(
      output.calls(),
      [ClassifiedCall::new(
        "call-1",
        ClassifiedConcurrency::ClassificationFailed
      )]
    );
    assert_eq!(STATIC_CLASSIFIER_CALLS.load(Ordering::SeqCst), 0);
  }

  struct FailingReadStorage {
    inner: InMemoryLogStorage,
  }

  #[async_trait]
  impl LogStorage for FailingReadStorage {
    async fn append(
      &self,
      agent_id: &str,
      session_id: &str,
      records: Vec<LogRecord>,
    ) -> Result<Vec<AppendOutcome>, LogError> {
      self.inner.append(agent_id, session_id, records).await
    }

    async fn find_active_record(
      &self,
      _agent_id: &str,
      _session_id: &str,
      _record_id: &str,
    ) -> Result<Option<LogRecord>, LogError> {
      Err(LogError::Storage {
        source: Box::new(std::io::Error::other("backend unavailable")),
      })
    }

    async fn active_records(
      &self,
      agent_id: &str,
      session_id: &str,
    ) -> Result<Vec<LogRecord>, LogError> {
      self.inner.active_records(agent_id, session_id).await
    }

    async fn drain_next_batch(
      &self,
      agent_id: &str,
      session_id: &str,
      batch_index: usize,
    ) -> Result<Option<(usize, Vec<StoredLogMessage>)>, LogError> {
      self
        .inner
        .drain_next_batch(agent_id, session_id, batch_index)
        .await
    }

    async fn delete_session(
      &self,
      agent_id: &str,
      session_id: &str,
    ) -> Result<(), LogError> {
      self.inner.delete_session(agent_id, session_id).await
    }
  }

  #[tokio::test]
  async fn storage_read_failure_is_a_retryable_activity_error() {
    let storage = FailingReadStorage {
      inner: InMemoryLogStorage::new(),
    };
    let registry = registry();
    let classifier = ToolClassifier::new(&storage, &registry);
    let input = ToolClassificationInput::new(
      "agent",
      "session",
      MESSAGE_ID,
      vec![request("call-1", "dynamic")],
    );

    let error = classifier
      .classify(&input)
      .await
      .expect_err("storage failure fails the activity");

    assert!(error.is_retryable());
    assert_eq!(error.stable_code(), "storage_unavailable");
  }
}
