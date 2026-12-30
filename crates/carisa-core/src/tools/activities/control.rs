//! Generic workflow tool control: bounded projection and materialization.
//!
//! A workflow tool never moves its full arguments or result through Temporal.
//! The projection activity reads the stored assistant message, applies the
//! static selectors derived from the declared view, validates the view type
//! and size, and returns only that bounded object. The workflow then runs the
//! pure deterministic decision and schedules materialization with identities
//! and the small serialized decision. Materialization reads the full
//! arguments from storage, runs the tool's materializer, which may emit and
//! must not perform a non-idempotent external effect, stores the complete
//! result idempotently, and returns only its terminal status.
//!
//! # Behavior
//!
//! ## Contract violations
//!
//! Type or size violations of the projection or decision become brief
//! semantic error results instead of widening the Event History. Storage
//! failures remain retryable infrastructure failures, so Temporal retries the
//! control activity without losing the call.

#![expect(
  unreachable_pub,
  reason = "Temporal activity interface types require pub declarations inside \
            this crate-private module"
)]

use std::sync::Arc;

use crate::tools::descriptor::Version;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::executor::{ToolFinalizationReason, ToolStatusOutput};
use super::{
  ToolActivityContext, ToolActivityError, ToolCallReference, append_result,
  resolve_tool, tool_context, with_tool_heartbeat,
};
use crate::{
  memory::session::LogStorage,
  stream::StreamRuntime,
  tools::{
    definition::DECISION_MAX_BYTES,
    metadata::ToolKind,
    registry::{InvocationError, ToolInvocationOutcome, ToolRegistry},
    store::{self, CallRecordState, ToolCallResult, ToolResultStatus},
  },
};

/// Executor for workflow tool projection and materialization activities.
pub(crate) struct ToolControl<'a> {
  storage: &'a dyn LogStorage,
  registry: &'a ToolRegistry,
  runtime: StreamRuntime,
}

impl<'a> ToolControl<'a> {
  /// Builds the control executor over storage, registry, and channel runtime.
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

  /// Reads and validates the bounded projection of one workflow tool call.
  pub(crate) async fn read_projection(
    &self,
    input: &ToolProjectionInput,
  ) -> Result<ToolProjectionOutput, ToolActivityError> {
    let tool = resolve_tool(
      self.registry,
      input.tool_name(),
      input.tool_version(),
      ToolKind::Workflow,
    )?;
    let call = input.call();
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
    if stored.name() != input.tool_name() {
      return Err(ToolActivityError::non_retryable(
        "tool_record_invalid",
        "the stored call name does not match the requested tool",
      ));
    }
    if stored.has_invalid_arguments() {
      return Ok(ToolProjectionOutput::rejected(
        ToolFinalizationReason::InvalidArguments,
      ));
    }

    match tool.project_view(stored.arguments()) {
      Ok(view) => Ok(ToolProjectionOutput::projection(view)),
      Err(InvocationError::Argument(_)) => Ok(ToolProjectionOutput::rejected(
        ToolFinalizationReason::InvalidArguments,
      )),
      Err(error) => Err(ToolActivityError::from_invocation(error)),
    }
  }

  /// Materializes one workflow result and stores it idempotently.
  ///
  /// A retry that finds a terminal result returns its status without invoking
  /// the tool again or overwriting the winner. The complete output stays in
  /// storage and only the status crosses back to the workflow.
  pub(crate) async fn materialize(
    &self,
    input: &ToolMaterializeInput,
    activity: &ToolActivityContext,
  ) -> Result<ToolStatusOutput, ToolActivityError> {
    let call = input.call();
    if let CallRecordState::Terminal(result) = store::call_state(
      self.storage,
      call.agent_id(),
      call.session_id(),
      call.message_id(),
      call.call_id(),
    )
    .await
    .map_err(|error| ToolActivityError::from_store(&error))?
    {
      return Ok(ToolStatusOutput::new(result.status()));
    }

    let tool = resolve_tool(
      self.registry,
      input.tool_name(),
      input.tool_version(),
      ToolKind::Workflow,
    )?;

    if !decision_within_bound(input.decision())? {
      return store_semantic_error(
        self.storage,
        call,
        ToolFinalizationReason::InvalidArguments,
      )
      .await;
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
    if stored.name() != input.tool_name() {
      return Err(ToolActivityError::non_retryable(
        "tool_record_invalid",
        "the stored call name does not match the requested tool",
      ));
    }
    if stored.has_invalid_arguments() {
      return store_semantic_error(
        self.storage,
        call,
        ToolFinalizationReason::InvalidArguments,
      )
      .await;
    }

    let tool_context = tool_context(
      call,
      &self.runtime,
      activity,
      super::options::CONTROL_START_TO_CLOSE,
    );
    let result = with_tool_heartbeat(
      tool.materialize(&tool_context, stored.arguments(), input.decision()),
      Arc::clone(activity.heartbeat()),
    )
    .await
    .map_err(|error| {
      ToolActivityError::retryable("tool_infrastructure", error.to_string())
    })?;
    finish_materialization(self.storage, call, result).await
  }
}

/// Stores a materialization outcome or maps its failure to a stable error.
async fn finish_materialization(
  storage: &dyn LogStorage,
  call: &ToolCallReference,
  result: Result<ToolInvocationOutcome, InvocationError>,
) -> Result<ToolStatusOutput, ToolActivityError> {
  match result {
    Ok(ToolInvocationOutcome::Success(content)) => {
      let result = ToolCallResult::new(
        call.message_id(),
        call.call_id(),
        ToolResultStatus::Success,
        content,
      );
      append_result(storage, call, result).await
    }
    Ok(ToolInvocationOutcome::SemanticError(content)) => {
      let result = ToolCallResult::new(
        call.message_id(),
        call.call_id(),
        ToolResultStatus::Error,
        content,
      );
      append_result(storage, call, result).await
    }
    Ok(ToolInvocationOutcome::Infrastructure(error)) => Err(
      ToolActivityError::retryable("tool_infrastructure", error.to_string()),
    ),
    Err(InvocationError::Argument(_)) => {
      store_semantic_error(
        storage,
        call,
        ToolFinalizationReason::InvalidArguments,
      )
      .await
    }
    Err(InvocationError::Decision(_)) => {
      store_semantic_error(storage, call, ToolFinalizationReason::ToolFailed)
        .await
    }
    Err(error) => Err(ToolActivityError::from_invocation(error)),
  }
}

fn decision_within_bound(decision: &Value) -> Result<bool, ToolActivityError> {
  let bytes = serde_json::to_vec(decision).map_err(|error| {
    ToolActivityError::non_retryable("invalid_decision", error.to_string())
  })?;
  Ok(bytes.len() <= DECISION_MAX_BYTES)
}

async fn store_semantic_error(
  storage: &dyn LogStorage,
  call: &ToolCallReference,
  reason: ToolFinalizationReason,
) -> Result<ToolStatusOutput, ToolActivityError> {
  let result = ToolCallResult::new(
    call.message_id(),
    call.call_id(),
    ToolResultStatus::Error,
    reason.content(),
  );
  append_result(storage, call, result).await
}

/// Input of the workflow projection control activity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolProjectionInput {
  call: ToolCallReference,
  tool_name: String,
  tool_version: Version,
}

impl ToolProjectionInput {
  /// Builds a projection request from call identities and tool version.
  pub(crate) fn new(
    call: ToolCallReference,
    tool_name: impl Into<String>,
    tool_version: Version,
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
  pub(crate) const fn tool_version(&self) -> Version {
    self.tool_version
  }
}

/// Output of the workflow projection control activity.
///
/// A projection contains only the bounded declared view; a rejection contains
/// only a small reason category. Neither variant carries full arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ToolProjectionOutput {
  /// Valid bounded view ready for deterministic decision.
  Projection {
    /// Projected object with only declared selectors.
    view: Value,
  },
  /// The view violated its contract and must become a semantic error.
  Rejected {
    /// Stable finalization category for the semantic error.
    reason: ToolFinalizationReason,
  },
}

impl ToolProjectionOutput {
  /// Builds a valid projection output.
  pub(crate) const fn projection(view: Value) -> Self {
    Self::Projection { view }
  }

  /// Builds a rejected projection output.
  pub(crate) const fn rejected(reason: ToolFinalizationReason) -> Self {
    Self::Rejected { reason }
  }
}

/// Input of the workflow materialization control activity.
///
/// It carries the call identities, tool version, and the small decision only;
/// the full arguments are read from storage by the worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolMaterializeInput {
  call: ToolCallReference,
  tool_name: String,
  tool_version: Version,
  decision: Value,
}

impl ToolMaterializeInput {
  /// Builds a materialization request from call identities and a decision.
  pub(crate) fn new(
    call: ToolCallReference,
    tool_name: impl Into<String>,
    tool_version: Version,
    decision: Value,
  ) -> Self {
    Self {
      call,
      tool_name: tool_name.into(),
      tool_version,
      decision,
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

  /// Returns the small serialized decision.
  pub(crate) const fn decision(&self) -> &Value {
    &self.decision
  }
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};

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
    memory::session::{LogMessage, inmemory::InMemoryLogStorage},
    tools::{
      ToolContext, ToolFailure, WorkflowTool, definition::PROJECTION_MAX_BYTES,
      registry::workflow_pending, workflow_tool,
    },
  };

  const MESSAGE_ID: &str = "01JGFJJZ00AAAAAAAAAAAAAAAA";
  const CALL_ID: &str = "call-1";

  #[derive(Debug, Deserialize, JsonSchema)]
  struct InvoiceArgs {
    invoice_id: String,
    lines: Vec<String>,
    secret: String,
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  struct InvoiceView {
    invoice_id: String,
  }

  #[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
  struct InvoiceDecision {
    requires_approval: bool,
  }

  #[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
  struct InvoiceReport {
    invoice_id: String,
    requires_approval: bool,
    payload: String,
  }

  #[derive(Debug, Serialize)]
  struct InvoiceError;

  struct InvoiceTool {
    calls: Arc<AtomicUsize>,
  }

  #[workflow_tool(
    name = "invoice_review",
    version = "1.0.0",
    description = "Review an invoice."
  )]
  impl WorkflowTool for InvoiceTool {
    type Args = InvoiceArgs;
    type View = InvoiceView;
    type Decision = InvoiceDecision;
    type Output = InvoiceReport;
    type Error = InvoiceError;

    fn decide(view: InvoiceView) -> InvoiceDecision {
      InvoiceDecision {
        requires_approval: view.invoice_id.starts_with("VIP-"),
      }
    }

    fn materialize(
      &self,
      _ctx: &ToolContext,
      args: InvoiceArgs,
      decision: InvoiceDecision,
    ) -> impl Future<Output = Result<InvoiceReport, ToolFailure<InvoiceError>>> + Send
    {
      self.calls.fetch_add(1, Ordering::SeqCst);
      drop(args.secret);
      std::future::ready(Ok(InvoiceReport {
        invoice_id: args.invoice_id,
        requires_approval: decision.requires_approval,
        payload: args.lines.join(","),
      }))
    }
  }

  fn runtime() -> crate::stream::StreamRuntime {
    crate::stream::StreamRuntime::test_runtime()
  }

  fn activity_context() -> ToolActivityContext {
    struct NoopHeartbeat;
    #[async_trait]
    impl super::super::ToolHeartbeat for NoopHeartbeat {
      async fn beat(
        &self,
      ) -> Result<(), crate::tools::ToolInfrastructureError> {
        Ok(())
      }
    }
    ToolActivityContext::new(Arc::new(NoopHeartbeat), 1, None)
  }

  fn registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.push_pending(workflow_pending(InvoiceTool {
      calls: Arc::new(AtomicUsize::new(0)),
    }));
    registry.finalize().expect("registry builds");
    registry
  }

  fn call() -> ToolCallReference {
    ToolCallReference::new("agent", "session", MESSAGE_ID, CALL_ID)
  }

  fn version() -> Version {
    Version::parse("1.0.0").expect("version")
  }

  fn input_projection() -> ToolProjectionInput {
    ToolProjectionInput::new(call(), "invoice_review", version())
  }

  fn input_materialize(decision: Value) -> ToolMaterializeInput {
    ToolMaterializeInput::new(call(), "invoice_review", version(), decision)
  }

  async fn storage_with_invoice(
    invoice_id: &str,
    lines: &[String],
    secret: &str,
  ) -> InMemoryLogStorage {
    let storage = InMemoryLogStorage::new();
    let args = json!({
      "invoice_id": invoice_id,
      "lines": lines,
      "secret": secret,
    });
    let call = ToolCall::from_wire(
      CALL_ID,
      ToolFunction::new(
        ToolName::new("invoice_review").expect("tool name"),
        args,
      ),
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
  async fn projection_returns_only_declared_fields() {
    let storage = storage_with_invoice(
      "INV-1",
      &["a".to_owned(), "b".to_owned()],
      "hidden",
    )
    .await;
    let registry = registry();
    let control = ToolControl::new(&storage, &registry, runtime());
    let input = input_projection();
    let serialized_input =
      serde_json::to_value(&input).expect("input serializes");
    assert!(serialized_input.get("lines").is_none());
    assert!(serialized_input.get("secret").is_none());

    let output = control
      .read_projection(&input)
      .await
      .expect("projection succeeds");

    assert_eq!(
      output,
      ToolProjectionOutput::projection(json!({"invoice_id": "INV-1"}))
    );
    let serialized_output =
      serde_json::to_value(&output).expect("output serializes");
    let rendered = serialized_output.to_string();
    assert!(!rendered.contains("hidden"));
    assert!(!rendered.contains("lines"));
    assert!(!rendered.contains("\"a\""));
    assert_eq!(
      serialized_output
        .get("view")
        .and_then(Value::as_object)
        .map(serde_json::Map::len),
      Some(1)
    );
  }

  #[tokio::test]
  async fn projection_rejects_excess_size_without_returning_fields() {
    let oversized = "x".repeat(PROJECTION_MAX_BYTES + 1);
    let storage = storage_with_invoice(&oversized, &[], "hidden").await;
    let registry = registry();
    let control = ToolControl::new(&storage, &registry, runtime());

    let output = control
      .read_projection(&input_projection())
      .await
      .expect("oversized projection becomes a rejection");

    assert_eq!(
      output,
      ToolProjectionOutput::rejected(ToolFinalizationReason::InvalidArguments)
    );
    let rendered = serde_json::to_string(&output).expect("output serializes");
    assert!(rendered.len() < 200);
    assert!(!rendered.contains(&oversized));
    assert!(!rendered.contains("hidden"));
  }

  #[tokio::test]
  async fn materialize_stores_large_result_and_returns_only_status() {
    let lines = vec!["payload-segment".to_owned(); 600];
    let storage = storage_with_invoice("VIP-7", &lines, "hidden").await;
    let registry = registry();
    let control = ToolControl::new(&storage, &registry, runtime());
    let decision = json!({"requires_approval": true});
    let input = input_materialize(decision.clone());
    let serialized_input =
      serde_json::to_value(&input).expect("input serializes");
    let rendered_input = serialized_input.to_string();
    assert!(!rendered_input.contains("payload-segment"));
    assert!(!rendered_input.contains("hidden"));

    let output = control
      .materialize(&input, &activity_context())
      .await
      .expect("materialization succeeds");

    assert_eq!(output.status(), ToolResultStatus::Success);
    let serialized_output =
      serde_json::to_value(output).expect("output serializes");
    assert_eq!(
      serialized_output.as_object().map(serde_json::Map::len),
      Some(1)
    );
    assert!(!serialized_output.to_string().contains("payload-segment"));
    let CallRecordState::Terminal(result) =
      store::call_state(&storage, "agent", "session", MESSAGE_ID, CALL_ID)
        .await
        .expect("state reads")
    else {
      panic!("result is terminal");
    };
    assert_eq!(result.status(), ToolResultStatus::Success);
    assert!(result.content().len() > PROJECTION_MAX_BYTES);
    let expected = serde_json::to_string(&InvoiceReport {
      invoice_id: "VIP-7".to_owned(),
      requires_approval: true,
      payload: lines.join(","),
    })
    .expect("report serializes");
    assert_eq!(result.content(), expected);
    assert!(decision.is_object());
  }

  #[tokio::test]
  async fn materialization_retry_does_not_repeat_the_effect() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry.push_pending(workflow_pending(InvoiceTool {
      calls: Arc::clone(&calls),
    }));
    registry.finalize().expect("registry builds");
    let storage =
      storage_with_invoice("INV-2", &["line".to_owned()], "hidden").await;
    let control = ToolControl::new(&storage, &registry, runtime());
    let input = input_materialize(json!({"requires_approval": false}));

    let first = control
      .materialize(&input, &activity_context())
      .await
      .expect("first materialization succeeds");
    let second = control
      .materialize(&input, &activity_context())
      .await
      .expect("retry returns the stored result");

    assert_eq!(first.status(), ToolResultStatus::Success);
    assert_eq!(second.status(), ToolResultStatus::Success);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let records = storage
      .active_records("agent", "session")
      .await
      .expect("records read");
    let results = records
      .iter()
      .filter(|record| {
        record
          .as_internal()
          .is_some_and(|internal| internal.id().contains(":result:"))
      })
      .count();
    assert_eq!(results, 1);
  }

  #[rstest]
  #[case(true, ToolFinalizationReason::InvalidArguments)]
  #[case(false, ToolFinalizationReason::ToolFailed)]
  #[tokio::test]
  async fn materialize_rejects_invalid_or_oversized_decision_semantically(
    #[case] oversized: bool,
    #[case] expected_reason: ToolFinalizationReason,
  ) {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry.push_pending(workflow_pending(InvoiceTool {
      calls: Arc::clone(&calls),
    }));
    registry.finalize().expect("registry builds");
    let storage =
      storage_with_invoice("INV-3", &["line".to_owned()], "hidden").await;
    let control = ToolControl::new(&storage, &registry, runtime());
    let decision = if oversized {
      json!("x".repeat(DECISION_MAX_BYTES + 1))
    } else {
      json!({"requires_approval": "not-a-bool"})
    };

    let output = control
      .materialize(&input_materialize(decision), &activity_context())
      .await
      .expect("contract violation becomes a semantic result");

    assert_eq!(output.status(), ToolResultStatus::Error);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let CallRecordState::Terminal(result) =
      store::call_state(&storage, "agent", "session", MESSAGE_ID, CALL_ID)
        .await
        .expect("state reads")
    else {
      panic!("result is terminal");
    };
    assert_eq!(result.status(), ToolResultStatus::Error);
    assert_eq!(result.content(), expected_reason.content());
  }
  struct EmittingWorkflowTool;

  #[workflow_tool(
    name = "emit_review",
    version = "1.0.0",
    description = "Emit while materializing."
  )]
  impl WorkflowTool for EmittingWorkflowTool {
    type Args = InvoiceArgs;
    type View = InvoiceView;
    type Decision = InvoiceDecision;
    type Output = InvoiceReport;
    type Error = crate::stream::EmitError;

    fn decide(view: InvoiceView) -> InvoiceDecision {
      InvoiceDecision {
        requires_approval: view.invoice_id.starts_with("VIP-"),
      }
    }

    fn materialize(
      &self,
      ctx: &ToolContext,
      args: InvoiceArgs,
      decision: InvoiceDecision,
    ) -> impl Future<Output = Result<InvoiceReport, ToolFailure<Self::Error>>> + Send
    {
      let invoice_id = args.invoice_id;
      let is_vip = decision.requires_approval;
      async move {
        ctx
          .emitter()
          .emit(
            "tool.review",
            serde_json::json!({ "invoice_id": invoice_id }),
            crate::stream::EmitOptions::new(),
          )
          .await?;
        Ok(InvoiceReport {
          invoice_id,
          requires_approval: is_vip,
          payload: String::new(),
        })
      }
    }
  }

  #[tokio::test]
  async fn workflow_tool_materialize_emits_through_context() {
    let sink = crate::stream::test_support::TestSink::confirming();
    let shared: Arc<dyn crate::stream::MessageSink> = Arc::new(sink.clone());
    let runtime = StreamRuntime::new(
      shared,
      crate::stream::retry::ResolvedStreamConfig::default(),
    );
    let mut registry = ToolRegistry::new();
    registry.push_pending(workflow_pending(EmittingWorkflowTool));
    registry.finalize().expect("registry builds");
    let storage = InMemoryLogStorage::new();
    let tool_call = ToolCall::from_wire(
      CALL_ID,
      ToolFunction::new(
        ToolName::new("emit_review").expect("tool name"),
        json!({
          "invoice_id": "INV-9",
          "lines": ["line"],
          "secret": "hidden",
        }),
      ),
    );
    storage
      .append(
        "agent",
        "session",
        vec![
          LogMessage::new_with_id(
            "agent",
            "session",
            Message::Assistant(AssistantMessage::new(vec![
              AssistantContent::ToolCall(tool_call),
            ])),
            MESSAGE_ID,
          )
          .into(),
        ],
      )
      .await
      .expect("assistant message appends");
    let control = ToolControl::new(&storage, &registry, runtime);
    let input = ToolMaterializeInput::new(
      call(),
      "emit_review",
      version(),
      json!({"requires_approval": true}),
    );

    let output = control
      .materialize(&input, &activity_context())
      .await
      .expect("materialization succeeds");

    assert_eq!(output.status(), ToolResultStatus::Success);
    let received = sink.received();
    let envelope = received
      .iter()
      .find(|envelope| envelope.kind() == "tool.review")
      .expect("tool emitted a message");
    assert_eq!(envelope.source().agent_id(), "agent");
    assert_eq!(envelope.source().session_id(), "session");
  }
}
