//! Authoring contracts for activity and workflow tools.
//!
//! A tool is a plain struct whose fields are its dependencies. The author
//! implements [`ActivityTool`] or [`WorkflowTool`] with typed arguments,
//! output, and error; the attribute macros introduced by the macro crate fill
//! in names, versions, descriptions, and metadata. The runtime never asks the
//! author to serialize arguments manually or to name Temporal types.
//!
//! # Behavior
//!
//! ## Failure boundary
//!
//! [`ToolFailure`] keeps the boundary explicit: a semantic failure is stored
//! as the tool result and returned to the model, while an infrastructure
//! failure propagates to Temporal for retry under the tool policy.

use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use schemars::JsonSchema;
use serde::{Serialize, de::DeserializeOwned};

use super::metadata::{Concurrency, Idempotency};
use crate::stream::{EmitError, Emitter};

type HeartbeatFuture =
  Pin<Box<dyn Future<Output = Result<(), ToolInfrastructureError>> + Send>>;
type HeartbeatFn = Arc<dyn Fn() -> HeartbeatFuture + Send + Sync>;

/// Infrastructure failure returned by a tool or by its context.
///
/// The runtime treats this value as a retryable/terminal activity failure
/// according to the tool policy. Its message is diagnostic only and is never
/// copied into the workflow history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolInfrastructureError {
  message: String,
}

impl ToolInfrastructureError {
  /// Creates an infrastructure failure with a local diagnostic message.
  pub fn new(message: impl Into<String>) -> Self {
    Self {
      message: message.into(),
    }
  }

  /// Returns the local diagnostic message.
  pub fn message(&self) -> &str {
    &self.message
  }
}

impl fmt::Display for ToolInfrastructureError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(&self.message)
  }
}

impl std::error::Error for ToolInfrastructureError {}

impl From<String> for ToolInfrastructureError {
  fn from(message: String) -> Self {
    Self::new(message)
  }
}

impl From<&str> for ToolInfrastructureError {
  fn from(message: &str) -> Self {
    Self::new(message)
  }
}

/// Outcome of a tool invocation before the runtime classifies it.
///
/// `Semantic` is a business result that is stored and shown to the model.
/// `Infrastructure` is an operational failure that Temporal retries or
/// finalizes according to policy.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ToolFailure<E> {
  /// A semantic error returned to the model.
  Semantic(E),
  /// An infrastructure failure handled by the activity policy.
  Infrastructure(ToolInfrastructureError),
}

impl<E> ToolFailure<E> {
  /// Builds a semantic failure, which becomes a stored tool result.
  pub const fn semantic(error: E) -> Self {
    Self::Semantic(error)
  }

  /// Builds an infrastructure failure, which propagates to Temporal.
  pub fn infrastructure(error: impl Into<ToolInfrastructureError>) -> Self {
    Self::Infrastructure(error.into())
  }

  /// Returns `true` for a semantic failure.
  pub const fn is_semantic(&self) -> bool {
    matches!(self, Self::Semantic(_))
  }

  /// Returns `true` for an infrastructure failure.
  pub const fn is_infrastructure(&self) -> bool {
    matches!(self, Self::Infrastructure(_))
  }
}

impl<E> From<ToolInfrastructureError> for ToolFailure<E> {
  fn from(error: ToolInfrastructureError) -> Self {
    Self::Infrastructure(error)
  }
}

/// Converts an unconfirmed emission into a semantic tool failure.
///
/// Tools that emit through [`ToolContext::emitter`] can return the error to
/// the model as part of the tool result instead of failing Temporal's
/// infrastructure retry policy. The runtime itself never makes that
/// conversion; the tool decides it explicitly.
impl From<EmitError> for ToolFailure<EmitError> {
  fn from(error: EmitError) -> Self {
    match error {
      EmitError::Unconfirmed { .. } => Self::Semantic(error),
      EmitError::Heartbeat { .. } | EmitError::IdentityExhausted => {
        Self::Infrastructure(ToolInfrastructureError::from(error.to_string()))
      }
    }
  }
}

/// Runtime context passed to an activity tool call or workflow tool
/// materialization.
///
/// The context exposes the stable idempotency key for the current call, an
/// emitter bound to the call, and a heartbeat operation. It deliberately
/// hides Temporal's workflow and activity contexts so authoring code does not
/// depend on them.
///
/// The platform derives the idempotency key from `message_id + call_id` and
/// delivers the same value on every retry of the call. The tool only has to
/// forward it to its external effect; the workflow neither stores nor
/// interprets the key, so deduplication remains the tool's contract.
///
/// The emitter fixes the source (`agent_id` and `session_id`), logical
/// position, activity attempt, deadline, and configured heartbeat from the
/// call context; the tool cannot replace the sink or source. Complete and
/// chunked emission wait inside the tool call while the runtime keeps
/// heartbeating during execution and the emitter keeps heartbeating during
/// waits and backoffs, in the same future. Returning an [`EmitError`] as a
/// [`ToolFailure::Semantic`] result makes an unconfirmed send visible to the
/// model without an infrastructure retry; the runtime never performs that
/// conversion itself. See [`Emitter`] for the emitter guide and contracts.
pub struct ToolContext {
  idempotency_key: String,
  heartbeat: Option<HeartbeatFn>,
  emitter: Emitter,
}

impl fmt::Debug for ToolContext {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("ToolContext")
      .field("idempotency_key", &self.idempotency_key)
      .field("heartbeat", &self.heartbeat.is_some())
      .field("emitter", &self.emitter)
      .finish()
  }
}

impl ToolContext {
  /// Creates a context without a heartbeat callback.
  #[cfg(test)]
  pub(crate) fn new(idempotency_key: impl Into<String>) -> Self {
    Self {
      idempotency_key: idempotency_key.into(),
      heartbeat: None,
      emitter: Emitter::test_emitter(),
    }
  }

  /// Creates a context with a heartbeat callback for tests.
  #[cfg(test)]
  pub(crate) fn with_heartbeat<F, Fut>(
    idempotency_key: impl Into<String>,
    heartbeat: F,
  ) -> Self
  where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), ToolInfrastructureError>> + Send + 'static,
  {
    Self {
      idempotency_key: idempotency_key.into(),
      heartbeat: Some(Arc::new(move || Box::pin(heartbeat()))),
      emitter: Emitter::test_emitter(),
    }
  }

  /// Creates the runtime context of one tool call.
  pub(crate) fn for_call<F, Fut>(
    idempotency_key: impl Into<String>,
    heartbeat: F,
    emitter: Emitter,
  ) -> Self
  where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), ToolInfrastructureError>> + Send + 'static,
  {
    Self {
      idempotency_key: idempotency_key.into(),
      heartbeat: Some(Arc::new(move || Box::pin(heartbeat()))),
      emitter,
    }
  }

  /// Returns the stable idempotency key for the current call.
  ///
  /// The same key is delivered on every retry of the call.
  pub fn idempotency_key(&self) -> &str {
    &self.idempotency_key
  }

  /// Returns the emitter bound to the current tool call.
  ///
  /// The emitter fixes the source, position, activity attempt, deadline, and
  /// configured heartbeat from the execution context and provides complete
  /// and chunked emission without exposing the sink or transport. See
  /// [`Emitter`] for configuration, emission options, the effective window,
  /// deterministic identifiers, and error handling.
  pub const fn emitter(&self) -> &Emitter {
    &self.emitter
  }

  /// Reports liveness to the running activity.
  ///
  /// # Errors
  ///
  /// Returns [`ToolInfrastructureError`] when the heartbeat cannot be
  /// delivered; callers should treat it as an infrastructure failure.
  pub async fn heartbeat(&self) -> Result<(), ToolInfrastructureError> {
    match &self.heartbeat {
      Some(heartbeat) => heartbeat().await,
      None => Ok(()),
    }
  }
}

/// Authoring contract for an activity tool.
///
/// Implementors declare typed [`Args`](Self::Args),
/// [`Output`](Self::Output), and [`Error`](Self::Error), plus an async
/// [`call`](Self::call). The attribute macro fills in the associated constants
/// from the tool attributes; the schema announced to the model, validation,
/// and deserialization all derive from `Args`.
///
/// In the attribute, durations (`timeout`, `total_timeout`, `heartbeat`) use
/// a positive integer with `ms`, `s`, `m`, or `h`; `max_output` uses a
/// positive integer with `B`, `KiB`, or `MiB`; and `retries` is a positive
/// integer. Dynamic metadata paths return the typed Rust value
/// (`Duration`, `usize`, or `u32`, or an `Option` of them).
pub trait ActivityTool: Send + Sync + 'static {
  /// Model-facing tool name in canonical form.
  const NAME: &'static str;
  /// Declared `MAJOR.MINOR.PATCH` version.
  const VERSION: &'static str;
  /// Model-facing description of what the tool does.
  const DESCRIPTION: &'static str;
  /// Optional per-attempt timeout.
  ///
  /// Attribute literals use a positive integer with `ms`, `s`, `m`, or `h`.
  const TIMEOUT: Option<Duration> = None;
  /// Optional total timeout covering every attempt.
  ///
  /// Attribute literals use a positive integer with `ms`, `s`, `m`, or `h`.
  const TOTAL_TIMEOUT: Option<Duration> = None;
  /// Optional heartbeat interval.
  ///
  /// Attribute literals use a positive integer with `ms`, `s`, `m`, or `h`.
  const HEARTBEAT: Option<Duration> = None;
  /// Optional maximum result size.
  ///
  /// Attribute literals use a positive integer with `B`, `KiB`, or `MiB`.
  const MAX_OUTPUT: Option<usize> = None;
  /// Optional maximum attempts declared by the tool.
  const RETRIES: Option<u32> = None;
  /// Required idempotency contract.
  const IDEMPOTENCY: Idempotency;
  /// Static concurrency class, or `None` when a classifier is declared.
  const CONCURRENCY: Option<Concurrency> = None;
  /// Typed arguments deserialized from the stored tool call.
  type Args: DeserializeOwned + JsonSchema + Send + Sync + 'static;
  /// Successful result serialized into storage.
  type Output: Serialize + Send + Sync + 'static;
  /// Semantic error serialized into storage when the call fails semantically.
  type Error: Serialize + Send + Sync + 'static;

  /// Returns the effective per-attempt timeout declared by the tool.
  ///
  /// The attribute macro overrides this method with a metadata function when
  /// the attribute names a function path instead of a literal.
  fn timeout() -> Option<Duration> {
    Self::TIMEOUT
  }

  /// Returns the effective total timeout declared by the tool.
  fn total_timeout() -> Option<Duration> {
    Self::TOTAL_TIMEOUT
  }

  /// Returns the effective heartbeat interval declared by the tool.
  fn heartbeat() -> Option<Duration> {
    Self::HEARTBEAT
  }

  /// Returns the effective maximum result size declared by the tool.
  fn max_output() -> Option<usize> {
    Self::MAX_OUTPUT
  }

  /// Returns the effective retry budget declared by the tool.
  fn retries() -> Option<u32> {
    Self::RETRIES
  }

  /// Classifies one call as concurrency-safe or a barrier.
  ///
  /// For static concurrency the default reads [`Self::CONCURRENCY`]. A tool
  /// with `CONCURRENCY = None` overrides this method with a pure worker-side
  /// classifier; the workflow never evaluates it.
  fn classify(args: &Self::Args) -> Concurrency {
    Self::CONCURRENCY.unwrap_or_else(|| {
      let _ = args;
      Concurrency::Unsafe
    })
  }

  /// Executes the tool with already typed arguments.
  fn call(
    &self,
    ctx: &ToolContext,
    args: Self::Args,
  ) -> impl Future<Output = Result<Self::Output, ToolFailure<Self::Error>>> + Send;
}

/// Authoring contract for a workflow tool.
///
/// The deterministic [`decide`](Self::decide) receives only the declared
/// typed view and returns a small decision. The asynchronous
/// [`materialize`](Self::materialize) runs in an activity, receives the full
/// arguments, the decision, and a [`ToolContext`], and returns the complete
/// output for the runtime to store. [`decide`](Self::decide) is pure and
/// cannot emit; [`materialize`](Self::materialize) can emit complete or
/// chunked messages through [`ToolContext::emitter`]. The emitter is bound to
/// the call source and heartbeat context, and an emission error returned as
/// [`ToolFailure::Semantic`] stays a model-visible result instead of an
/// infrastructure retry. See [`Emitter`] for the emitter guide. Workflow
/// tools are always barriers and never expose activity metadata such as
/// timeouts, retries, or idempotency.
///
/// In the attribute, `max_output` uses a positive integer with `B`, `KiB`,
/// or `MiB`; a dynamic path returns `usize` or `Option<usize>`.
pub trait WorkflowTool: Send + Sync + 'static {
  /// Model-facing tool name in canonical form.
  const NAME: &'static str;
  /// Declared `MAJOR.MINOR.PATCH` version.
  const VERSION: &'static str;
  /// Model-facing description of what the tool does.
  const DESCRIPTION: &'static str;
  /// Optional maximum result size.
  ///
  /// Attribute literals use a positive integer with `B`, `KiB`, or `MiB`.
  const MAX_OUTPUT: Option<usize> = None;
  /// Full arguments stored with the assistant tool call.
  type Args: DeserializeOwned + JsonSchema + Send + Sync + 'static;
  /// Small declared projection visible to the deterministic decision.
  type View: DeserializeOwned + JsonSchema + Send + Sync + 'static;
  /// Small typed decision passed to materialization.
  type Decision: Serialize + DeserializeOwned + Send + Sync + 'static;
  /// Complete result stored by materialization.
  type Output: Serialize + Send + Sync + 'static;
  /// Semantic error serialized into storage when materialization fails
  /// semantically.
  type Error: Serialize + Send + Sync + 'static;

  /// Returns the maximum result size declared by the tool.
  ///
  /// The attribute macro overrides this method with a metadata function when
  /// the attribute names a function path instead of a literal.
  fn max_output() -> Option<usize> {
    Self::MAX_OUTPUT
  }

  /// Computes the small decision from the typed projection.
  ///
  /// This function must be deterministic: no clock, randomness, network,
  /// filesystem, or global mutable state.
  fn decide(view: Self::View) -> Self::Decision;

  /// Builds the complete output from the full arguments and the decision.
  ///
  /// The runtime supplies a [`ToolContext`] bound to the current call, so
  /// materialization can emit through [`ToolContext::emitter`] while
  /// [`Self::decide`] stays pure and cannot emit. The context's emitter fixes
  /// the call's source, position, attempt, deadline, and heartbeat; see
  /// [`Emitter`] for complete messages, chunked streams, the effective
  /// window, and error handling.
  fn materialize(
    &self,
    ctx: &ToolContext,
    args: Self::Args,
    decision: Self::Decision,
  ) -> impl Future<Output = Result<Self::Output, ToolFailure<Self::Error>>> + Send;
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};

  use serde::Deserialize;

  use super::*;

  #[derive(Debug, Deserialize, JsonSchema)]
  struct EchoArgs {
    text: String,
  }

  #[derive(Debug, Serialize)]
  struct EchoOutput {
    text: String,
  }

  #[derive(Debug, Serialize, PartialEq, Eq)]
  enum EchoError {
    Empty,
  }

  struct EchoTool;

  impl ActivityTool for EchoTool {
    const NAME: &'static str = "echo";
    const VERSION: &'static str = "1.0.0";
    const DESCRIPTION: &'static str = "Echo text.";
    const IDEMPOTENCY: Idempotency = Idempotency::Natural;
    const CONCURRENCY: Option<Concurrency> = Some(Concurrency::Safe);
    type Args = EchoArgs;
    type Output = EchoOutput;
    type Error = EchoError;

    async fn call(
      &self,
      ctx: &ToolContext,
      args: Self::Args,
    ) -> Result<Self::Output, ToolFailure<Self::Error>> {
      ctx.heartbeat().await?;
      if args.text.is_empty() {
        return Err(ToolFailure::semantic(EchoError::Empty));
      }
      Ok(EchoOutput { text: args.text })
    }
  }

  #[test]
  fn activity_tool_contract_supports_static_concurrency() {
    let args = EchoArgs {
      text: "hello".to_owned(),
    };

    assert_eq!(EchoTool::classify(&args), Concurrency::Safe);
    assert_eq!(EchoTool::TIMEOUT, None);
    assert_eq!(EchoTool::MAX_OUTPUT, None);
    assert_eq!(EchoTool::RETRIES, None);
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  struct SumArgs {
    values: Vec<u32>,
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  struct SumView {
    count: usize,
  }

  #[derive(Debug, Serialize, Deserialize)]
  struct SumDecision {
    total: u32,
  }

  struct SumTool;

  impl WorkflowTool for SumTool {
    const NAME: &'static str = "sum";
    const VERSION: &'static str = "1.0.0";
    const DESCRIPTION: &'static str = "Sum values.";
    type Args = SumArgs;
    type View = SumView;
    type Decision = SumDecision;
    type Output = SumDecision;
    type Error = EchoError;

    fn decide(view: Self::View) -> Self::Decision {
      SumDecision {
        total: u32::try_from(view.count).unwrap_or(u32::MAX),
      }
    }

    fn materialize(
      &self,
      _ctx: &ToolContext,
      args: Self::Args,
      decision: Self::Decision,
    ) -> impl Future<Output = Result<Self::Output, ToolFailure<Self::Error>>> + Send
    {
      let total = args
        .values
        .into_iter()
        .fold(decision.total, u32::saturating_add);
      std::future::ready(Ok(SumDecision { total }))
    }
  }

  #[test]
  fn workflow_tool_contract_separates_view_and_materialization() {
    let decision = SumTool::decide(SumView { count: 3 });

    assert_eq!(decision.total, 3);
    assert_eq!(SumTool::NAME, "sum");
    assert_eq!(SumTool::MAX_OUTPUT, None);
  }

  #[test]
  fn tool_failure_distinguishes_semantic_and_infrastructure() {
    let semantic = ToolFailure::semantic(EchoError::Empty);
    let infrastructure =
      ToolFailure::<EchoError>::infrastructure("unavailable");

    assert!(semantic.is_semantic());
    assert!(!semantic.is_infrastructure());
    assert!(infrastructure.is_infrastructure());
    assert_eq!(
      infrastructure,
      ToolFailure::Infrastructure(ToolInfrastructureError::new("unavailable"))
    );
  }

  #[tokio::test]
  async fn context_exposes_the_idempotency_key_and_heartbeat() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let context = ToolContext::with_heartbeat("message:call", move || {
      let observed = Arc::clone(&observed);
      async move {
        observed.fetch_add(1, Ordering::SeqCst);
        Ok(())
      }
    });

    assert_eq!(context.idempotency_key(), "message:call");
    context.heartbeat().await.expect("heartbeat succeeds");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
  }

  #[tokio::test]
  async fn context_heartbeat_without_callback_succeeds() {
    let context = ToolContext::new("key");

    context.heartbeat().await.expect("no-op heartbeat succeeds");
  }

  #[tokio::test]
  async fn activity_call_returns_typed_results() {
    let context = ToolContext::new("key");
    let output = EchoTool
      .call(
        &context,
        EchoArgs {
          text: "hello".to_owned(),
        },
      )
      .await
      .expect("call succeeds");
    let failure = EchoTool
      .call(
        &context,
        EchoArgs {
          text: String::new(),
        },
      )
      .await
      .expect_err("empty text is semantic failure");

    assert_eq!(output.text, "hello");
    assert_eq!(failure, ToolFailure::semantic(EchoError::Empty));
  }
}
