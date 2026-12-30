//! Activity that runs one completion turn and persists its message.
//!
//! The activity owns the active session journal storage, the worker-local
//! registry of agent runtimes, and the compiled tool registry. Its input
//! carries only deterministic identifiers and the small run tool snapshot,
//! so a retry writes the same message identifier and the backend
//! deduplicates it.
//!
//! # Behavior
//!
//! ## Streaming and heartbeats
//!
//! The model streams its reply. Text and reasoning fragments go to two
//! independent channel streams (`llm.text` and `llm.reasoning`) through an
//! [`Emitter`] bound to the deterministic message identity and activity
//! context. Each stream opens on its first non-empty fragment, sends `Start`
//! and the `Delta` before reading the next fragment from rig, and closes with
//! `End` only after the response is valid. A failed chunk blocks more content
//! and best-effort `Error` closes open streams; an unconfirmed chunk or `End`
//! leaves the message unstored and returns a retryable failure so Temporal
//! retries the activity with a higher attempt and the same stream identity.
//! Retries and backoffs run with coalesced empty heartbeats in the same future
//! as the send, and a heartbeat failure remains an infrastructure failure.
//! See the emitter guide on [`Emitter`] for the effective window, heartbeat
//! behavior, deterministic identifiers, and error handling.
//!
//! ## Tools and turn classification
//!
//! The activity announces every tool in the run snapshot, including disabled
//! ones, with its Rig definition and skill hints when the catalog carries
//! them. Provider failures, aborted or filtered turns, and duplicate call
//! identifiers fail before anything is persisted. Tool calls with unique
//! identifiers are validated against the announced schema and stored with
//! the raw assistant message; an unknown tool or invalid arguments are
//! marked invalid in the output instead of failing the turn.
//!
//! ## Failure and idempotency
//!
//! A stream that fails midway writes nothing: the assistant message is only
//! appended after the reply is fully folded and classified. Storage and
//! transport failures are marked retryable according to their own verdicts;
//! an unknown agent and a rejected turn are not. Because the message
//! identifier is deterministic, a retry checks the active partition, returns
//! the saved result without calling the model again, and recalculates call
//! validity from the stored message with the same schemas. The result
//! metadata carries only the identifier, usage, and per-call id, name, and
//! validity, so text, reasoning, arguments, and results never cross the
//! activity boundary or enter Event History. Failures cross that boundary
//! only as a short stable code; traces record only that code and correlation
//! metadata, never the raw diagnostic or cause.
//! After writing, the storage reports whether that write inserted the
//! message. Only a duplicate write triggers a read-back, so concurrent
//! attempts return the result that won the idempotent insert without adding a
//! read to the normal path.
//!
//! ## Tracing
//!
//! Tracing reports correlation identifiers, token counts, latency, and a tool
//! count, never prompt or response text.

#![expect(
  unreachable_pub,
  reason = "the Temporal activity macro generates public interface types; the \
            activities module is crate-private, and the input/output contract \
            stays crate-internal"
)]

use std::{
  collections::{HashMap, HashSet},
  fmt,
  sync::{Arc, Mutex},
  time::{Duration, Instant},
};

use async_trait::async_trait;
use futures_util::StreamExt;
use rig_core::{
  completion::{
    CompletionResponse, Message, ToolDefinition, message::AssistantMessage,
  },
  error::ProviderError,
  streaming::{Item, StreamEvent},
};
use temporalio_sdk::ApplicationFailure;
use temporalio_sdk::activities::{ActivityContext, ActivityError, activities};
use thiserror::Error as ThisError;

use crate::{
  agent::{
    llm::{
      LlmToolCall, LlmTurnInput, LlmTurnOutput, TurnFailure, classify_response,
      usage_summary,
    },
    runtime::AgentRuntime,
  },
  identity::AgentId,
  memory::session::{
    AppendOutcome, Etiqueta, LogError, LogMessage, LogStorage,
  },
  stream::{
    EmitError, Emitter, Source, StartedStream, StreamOptions, StreamRuntime,
    emitter::EmissionContext,
    identity::Position,
    retry::{HeartbeatConfig, SystemClock},
  },
  tools::{
    catalog::ToolSnapshot,
    registry::{RegistryError, ToolRegistry},
    store::{self, StoreError},
  },
};

/// Heartbeat boundary, abstracted so tests can run without an activity
/// context.
#[async_trait]
pub(super) trait Heartbeat: Send + Sync {
  /// Records one heartbeat.
  async fn beat(&self) -> Result<(), String>;
}

/// Activity-context heartbeat used by the worker.
///
/// Heartbeats are coalesced at the derived `heartbeat_timeout / 2` interval so
/// the provider loop and the emitter retry loop never record more than one
/// empty heartbeat per interval.
pub(super) struct ActivityHeartbeat {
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

  async fn record(&self) -> Result<(), String> {
    if let Some(timeout) = self.ctx.info().heartbeat_timeout {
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
      .map_err(|error| error.to_string())
  }
}

#[async_trait]
impl Heartbeat for ActivityHeartbeat {
  async fn beat(&self) -> Result<(), String> {
    self.record().await
  }
}

#[async_trait]
impl crate::stream::retry::Heartbeat for ActivityHeartbeat {
  async fn beat(&self) -> Result<(), String> {
    self.record().await
  }
}

/// Coerces a concrete heartbeat handle into the stream heartbeat trait.
fn as_channel_heartbeat(
  heartbeat: &Arc<ActivityHeartbeat>,
) -> Arc<dyn crate::stream::retry::Heartbeat> {
  let cloned: Arc<ActivityHeartbeat> = Arc::clone(heartbeat);
  let shared: Arc<dyn crate::stream::retry::Heartbeat> = cloned;
  shared
}

/// Activities that call a completion model.
pub struct LlmActivities {
  storage: Arc<dyn LogStorage>,
  runtimes: Arc<HashMap<AgentId, Arc<AgentRuntime>>>,
  registry: Arc<ToolRegistry>,
  runtime: StreamRuntime,
  start_to_close: Duration,
}

impl fmt::Debug for LlmActivities {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("LlmActivities").finish_non_exhaustive()
  }
}

impl LlmActivities {
  /// Builds the activity set from the worker's dependencies.
  pub(in crate::agent) fn new(
    storage: Arc<dyn LogStorage>,
    runtimes: Arc<HashMap<AgentId, Arc<AgentRuntime>>>,
    registry: Arc<ToolRegistry>,
    runtime: StreamRuntime,
    start_to_close: Duration,
  ) -> Self {
    Self {
      storage,
      runtimes,
      registry,
      runtime,
      start_to_close,
    }
  }

  /// Runs one completion turn and persists the assistant message.
  ///
  /// `interval` is the minimum time between heartbeats; the first streamed
  /// item always beats so a silent provider cannot outlive the initial
  /// timeout.
  ///
  /// # Errors
  ///
  /// [`LlmFailure`] when the agent is not registered, storage or the provider
  /// fails, the provider fails the turn, or a heartbeat cannot be recorded.
  #[expect(
    clippy::result_large_err,
    reason = "the failure mirrors rig's ProviderError and is converted into a \
              Temporal failure at the activity boundary"
  )]
  async fn call_llm_inner(
    &self,
    input: &LlmTurnInput,
    attempt: u32,
    emitter: &Emitter,
    heartbeat: &impl Heartbeat,
    interval: Duration,
  ) -> Result<LlmTurnOutput, LlmFailure> {
    input.tools().verify_against(&self.registry)?;
    let definitions = announced_definitions(input.tools(), &self.registry)?;

    if let Some(stored) = self
      .storage
      .find_active_record(
        input.agent_id(),
        input.session_id(),
        input.message_id(),
      )
      .await?
    {
      let stored = stored.into_message().ok_or_else(|| {
        LlmFailure::StoredOutputMismatch {
          message_id: input.message_id().to_owned(),
        }
      })?;
      return stored_output(input, &stored, &self.registry);
    }

    let runtime = self.runtimes.get(input.agent_id()).ok_or_else(|| {
      LlmFailure::UnknownAgent {
        agent_id: input.agent_id().to_owned(),
      }
    })?;

    let records = self
      .storage
      .active_records(input.agent_id(), input.session_id())
      .await?;
    let history = store::project_history(records, Some(input.tools()))?;
    let history_messages = history.len();
    tracing::info!(
      agent_id = input.agent_id(),
      session_id = input.session_id(),
      run_id = input.run_id(),
      turn = input.turn(),
      iteration = input.iteration(),
      attempt,
      history_messages,
      "completion turn started"
    );

    let started = Instant::now();
    let stream = runtime.stream_llm(history, definitions)?;
    let response =
      pump_response(stream, input, emitter, heartbeat, interval).await?;

    self.finish_turn(input, attempt, started, &response).await
  }

  /// Classifies, persists, and projects a folded response.
  #[expect(
    clippy::result_large_err,
    reason = "the failure mirrors rig's ProviderError and is converted into a \
              Temporal failure at the activity boundary"
  )]
  async fn finish_turn(
    &self,
    input: &LlmTurnInput,
    attempt: u32,
    started: Instant,
    response: &CompletionResponse,
  ) -> Result<LlmTurnOutput, LlmFailure> {
    let tool_count = response.tool_calls().count();
    let classification =
      classify_response(response).map_err(|failure| match failure {
        TurnFailure::DuplicateCallIds => LlmFailure::DuplicateCallIds,
        other @ TurnFailure::Failed { .. } => LlmFailure::ContentRejected {
          reason: other.to_string(),
        },
      })?;
    let usage = usage_summary(&response.usage);

    let output = match response.message() {
      Some(message) => {
        let calls = summarize_message(&message, input.tools(), &self.registry)?;
        let output = LlmTurnOutput {
          message_id: Some(input.message_id().to_owned()),
          usage,
          calls,
        };
        let completion_output =
          serde_json::to_string(&output).map_err(LogError::from)?;
        let log = LogMessage::new_with_id(
          input.agent_id(),
          input.session_id(),
          message,
          input.message_id(),
        )
        .with_completion_output(completion_output);
        let append_outcome = self
          .storage
          .append(input.agent_id(), input.session_id(), vec![log.into()])
          .await?
          .into_iter()
          .next()
          .ok_or_else(|| LlmFailure::AppendOutcomeMismatch {
            message_id: input.message_id().to_owned(),
          })?;
        if append_outcome.message_id() != input.message_id() {
          return Err(LlmFailure::AppendOutcomeMismatch {
            message_id: input.message_id().to_owned(),
          });
        }
        match append_outcome {
          AppendOutcome::Inserted { .. } => output,
          AppendOutcome::AlreadyPresent { .. } => {
            let stored = self
              .storage
              .find_active_record(
                input.agent_id(),
                input.session_id(),
                input.message_id(),
              )
              .await?
              .ok_or_else(|| LlmFailure::StoredMessageMissing {
                message_id: input.message_id().to_owned(),
              })?;
            let stored = stored.into_message().ok_or_else(|| {
              LlmFailure::StoredOutputMismatch {
                message_id: input.message_id().to_owned(),
              }
            })?;
            stored_output(input, &stored, &self.registry)?
          }
        }
      }
      None => LlmTurnOutput {
        message_id: None,
        usage,
        calls: Vec::new(),
      },
    };
    let usage = output.usage;

    let latency_ms = started.elapsed().as_millis();
    tracing::info!(
      agent_id = input.agent_id(),
      session_id = input.session_id(),
      run_id = input.run_id(),
      turn = input.turn(),
      iteration = input.iteration(),
      attempt,
      input_tokens = ?usage.input_tokens,
      output_tokens = ?usage.output_tokens,
      latency_ms,
      truncated = classification.truncated,
      tool_count,
      "completion turn finished"
    );
    if classification.truncated {
      tracing::warn!(
        agent_id = input.agent_id(),
        session_id = input.session_id(),
        run_id = input.run_id(),
        turn = input.turn(),
        iteration = input.iteration(),
        "completion turn was truncated"
      );
    }

    Ok(output)
  }
}

/// Open channel streams of one completion attempt.
#[derive(Default)]
struct ActiveStreams {
  text: Option<StartedStream>,
  reasoning: Option<StartedStream>,
}

impl ActiveStreams {
  /// Emits one text fragment, opening its stream on first content.
  async fn text(
    &mut self,
    emitter: &Emitter,
    message_id: &str,
    fragment: &str,
  ) -> Result<(), EmitError> {
    emit_fragment(emitter, &mut self.text, "llm.text", message_id, fragment)
      .await
  }

  /// Emits one reasoning fragment, opening its stream on first content.
  async fn reasoning(
    &mut self,
    emitter: &Emitter,
    message_id: &str,
    fragment: &str,
  ) -> Result<(), EmitError> {
    emit_fragment(
      emitter,
      &mut self.reasoning,
      "llm.reasoning",
      message_id,
      fragment,
    )
    .await
  }

  /// Attempts a best-effort `Error` close on every open stream.
  async fn fail_all(&mut self, description: &str) {
    if let Some(stream) = self.text.take() {
      drop(stream.fail(description).await);
    }
    if let Some(stream) = self.reasoning.take() {
      drop(stream.fail(description).await);
    }
  }

  /// Closes every open stream with `End` after the response is validated.
  async fn finish_all(&mut self) -> Result<(), EmitError> {
    if let Some(stream) = self.text.as_mut() {
      stream.finish_mut().await?;
    }
    if let Some(stream) = self.reasoning.as_mut() {
      stream.finish_mut().await?;
    }
    self.text.take();
    self.reasoning.take();
    Ok(())
  }
}

/// Reads the provider stream, emits fragments, and closes streams on success.
#[expect(
  clippy::result_large_err,
  reason = "the failure mirrors rig's ProviderError and is converted into a \
            Temporal failure at the activity boundary"
)]
async fn pump_response<H>(
  mut stream: rig_core::streaming::Streamed<rig_core::operation::Completion>,
  input: &LlmTurnInput,
  emitter: &Emitter,
  heartbeat: &H,
  interval: Duration,
) -> Result<CompletionResponse, LlmFailure>
where
  H: Heartbeat,
{
  let mut last_heartbeat: Option<Instant> = None;
  let mut streams = ActiveStreams::default();
  loop {
    let Some(item) = stream.next().await else {
      break;
    };
    match item {
      Ok(Item::Event(StreamEvent::Text { text, .. })) if !text.is_empty() => {
        if let Err(error) =
          streams.text(emitter, input.message_id(), &text).await
        {
          streams.fail_all("emission failed").await;
          return Err(error.into());
        }
      }
      Ok(Item::Event(StreamEvent::Reasoning { text, .. }))
        if !text.is_empty() =>
      {
        if let Err(error) =
          streams.reasoning(emitter, input.message_id(), &text).await
        {
          streams.fail_all("emission failed").await;
          return Err(error.into());
        }
      }
      Ok(_) => {}
      // A failed reply is reported as-is, without folding it or writing a
      // partial message.
      Err(error) => {
        streams.fail_all("provider stream failed").await;
        return Err(LlmFailure::Provider(error));
      }
    }
    if last_heartbeat.is_none_or(|last| last.elapsed() >= interval) {
      heartbeat
        .beat()
        .await
        .map_err(|message| LlmFailure::Heartbeat { message })?;
      last_heartbeat = Some(Instant::now());
    }
  }

  let response = match stream.finish().await {
    Ok(response) => response,
    Err(error) => {
      streams.fail_all("provider stream failed").await;
      return Err(LlmFailure::Provider(error));
    }
  };
  if let Err(failure) = validate_response(&response) {
    streams.fail_all("response rejected").await;
    return Err(failure);
  }
  if let Err(error) = streams.finish_all().await {
    streams.fail_all("stream close failed").await;
    return Err(error.into());
  }
  Ok(response)
}

/// Emits one fragment, opening its stream on the first content.
async fn emit_fragment(
  emitter: &Emitter,
  slot: &mut Option<StartedStream>,
  kind: &str,
  message_id: &str,
  text: &str,
) -> Result<(), EmitError> {
  if slot.is_none() {
    *slot = Some(
      emitter
        .stream(kind, Some(message_id), StreamOptions::new())
        .start()
        .await?,
    );
  }
  match slot.as_mut() {
    Some(stream) => stream.delta(text).await,
    None => Ok(()),
  }
}

/// Validates a folded response before closing the streams with `End`.
#[expect(
  clippy::result_large_err,
  reason = "the failure mirrors rig's ProviderError and is converted into a \
            Temporal failure at the activity boundary"
)]
fn validate_response(response: &CompletionResponse) -> Result<(), LlmFailure> {
  classify_response(response)
    .map(|_| ())
    .map_err(|failure| match failure {
      TurnFailure::DuplicateCallIds => LlmFailure::DuplicateCallIds,
      other @ TurnFailure::Failed { .. } => LlmFailure::ContentRejected {
        reason: other.to_string(),
      },
    })
}

/// Reconstructs an LLM activity result from its persisted message.
///
/// The call validity is recalculated from the stored assistant message with
/// the schemas of the snapshot, never trusted from persisted metadata.
#[expect(
  clippy::result_large_err,
  reason = "the failure mirrors rig's ProviderError and is converted into a \
            Temporal failure at the activity boundary"
)]
fn stored_output(
  input: &LlmTurnInput,
  stored: &LogMessage,
  registry: &ToolRegistry,
) -> Result<LlmTurnOutput, LlmFailure> {
  if stored.etiqueta != Etiqueta::None
    || !matches!(stored.message.as_ref(), Message::Assistant(_))
    || stored.id != input.message_id()
  {
    return Err(LlmFailure::StoredOutputMismatch {
      message_id: input.message_id().to_owned(),
    });
  }

  let serialized = stored.completion_output().ok_or_else(|| {
    LlmFailure::StoredOutputMissing {
      message_id: input.message_id().to_owned(),
    }
  })?;
  let persisted: LlmTurnOutput =
    serde_json::from_str(serialized).map_err(LogError::from)?;
  if persisted.message_id.as_deref() != Some(input.message_id()) {
    return Err(LlmFailure::StoredOutputMismatch {
      message_id: input.message_id().to_owned(),
    });
  }
  let calls =
    summarize_message(stored.message.as_ref(), input.tools(), registry)?;

  Ok(LlmTurnOutput {
    message_id: persisted.message_id,
    usage: persisted.usage,
    calls,
  })
}

/// Builds the announced Rig definitions in snapshot order.
#[expect(
  clippy::result_large_err,
  reason = "the failure is converted into a stable Temporal error"
)]
fn announced_definitions(
  snapshot: &ToolSnapshot,
  registry: &ToolRegistry,
) -> Result<Vec<ToolDefinition>, LlmFailure> {
  let mut definitions = Vec::with_capacity(snapshot.tools().len());
  for tool in snapshot.tools() {
    let registered = registry.get(tool.name()).ok_or_else(|| {
      LlmFailure::ToolRegistry(RegistryError::UnknownTool {
        name: tool.name().to_owned(),
      })
    })?;
    definitions.push(registered.announced_definition(&tool.skill_hints()));
  }
  Ok(definitions)
}

/// Summarizes and validates every tool call of an assistant message.
#[expect(
  clippy::result_large_err,
  reason = "the failure is converted into a stable Temporal error"
)]
fn summarize_message(
  message: &Message,
  snapshot: &ToolSnapshot,
  registry: &ToolRegistry,
) -> Result<Vec<LlmToolCall>, LlmFailure> {
  let Message::Assistant(turn) = message else {
    return Ok(Vec::new());
  };
  summarize_turn_calls(turn, snapshot, registry)
}

#[expect(
  clippy::result_large_err,
  reason = "the failure is converted into a stable Temporal error"
)]
fn summarize_turn_calls(
  turn: &AssistantMessage,
  snapshot: &ToolSnapshot,
  registry: &ToolRegistry,
) -> Result<Vec<LlmToolCall>, LlmFailure> {
  let mut seen = HashSet::new();
  let mut calls = Vec::new();
  for call in turn.tool_calls() {
    let id = call.id.to_string();
    if !seen.insert(id.clone()) {
      return Err(LlmFailure::DuplicateCallIds);
    }
    let name = call.function.name.as_str().to_owned();
    let valid = call_is_valid(call, &name, snapshot, registry);
    calls.push(LlmToolCall { id, name, valid });
  }
  Ok(calls)
}

/// Validates one call against the announced schema of a known snapshot tool.
fn call_is_valid(
  call: &rig_core::completion::message::ToolCall,
  name: &str,
  snapshot: &ToolSnapshot,
  registry: &ToolRegistry,
) -> bool {
  if snapshot.tool(name).is_none() || call.function.invalid_arguments.is_some()
  {
    return false;
  }
  let Some(registered) = registry.get(name) else {
    return false;
  };
  let arguments = serde_json::Value::Object(call.function.arguments.clone());
  registered.validate_arguments(&arguments).is_ok()
}

#[activities]
impl LlmActivities {
  /// Runs one completion turn.
  ///
  /// The message identifier arrives in the input, so retries are idempotent.
  /// A stream error never leaves a partial assistant message in the log, and
  /// duplicate call identifiers fail before persisting anything.
  ///
  /// # Errors
  ///
  /// Returns a retryable activity failure for transport and storage failures,
  /// and a non-retryable one when the agent is not registered, the turn is
  /// rejected, or a stored message has no recoverable result metadata.
  #[activity]
  #[expect(
    clippy::significant_drop_tightening,
    reason = "the heartbeat Arc is shared with the emitter and stays alive \
              for the whole awaited turn"
  )]
  pub async fn call_llm(
    self: Arc<Self>,
    ctx: ActivityContext,
    input: LlmTurnInput,
  ) -> Result<LlmTurnOutput, ActivityError> {
    let attempt = ctx.info().attempt;
    let interval = ctx
      .info()
      .heartbeat_timeout
      .map_or(Duration::ZERO, |timeout| {
        timeout.checked_div(2).unwrap_or_default()
      });
    let heartbeat = Arc::new(ActivityHeartbeat::new(ctx.clone()));
    let channel_heartbeat = as_channel_heartbeat(&heartbeat);
    let heartbeat_timeout = ctx.info().heartbeat_timeout;
    let emitter = self.runtime.emitter(EmissionContext {
      source: Source::new(input.agent_id(), input.session_id()),
      position: Position::Activity {
        message_id: input.message_id().to_owned(),
        call_id: None,
      },
      activity_attempt: attempt,
      clock: Arc::new(SystemClock),
      deadline: activity_deadline(ctx.info().deadline, self.start_to_close),
      start_to_close: self.start_to_close,
      heartbeat: heartbeat_timeout
        .filter(|timeout| !timeout.is_zero())
        .map(move |timeout| HeartbeatConfig::new(timeout, channel_heartbeat)),
    });

    match self
      .call_llm_inner(&input, attempt, &emitter, heartbeat.as_ref(), interval)
      .await
    {
      Ok(output) => Ok(output),
      Err(error) => {
        trace_failure(&input, attempt, &error);
        Err(error.into_activity_error())
      }
    }
  }
}

/// Converts the Temporal deadline to the monotonic clock used by emitters.
fn activity_deadline(
  deadline: Option<std::time::SystemTime>,
  start_to_close: Duration,
) -> tokio::time::Instant {
  let now = tokio::time::Instant::now();
  deadline.map_or_else(
    || {
      now
        .checked_add(start_to_close)
        .unwrap_or_else(tokio::time::Instant::now)
    },
    |deadline| {
      let remaining = deadline
        .duration_since(std::time::SystemTime::now())
        .unwrap_or(Duration::ZERO);
      now
        .checked_add(remaining)
        .unwrap_or_else(tokio::time::Instant::now)
    },
  )
}

/// Traces a failed turn with correlation metadata and its stable code only.
fn trace_failure(input: &LlmTurnInput, attempt: u32, error: &LlmFailure) {
  tracing::error!(
    agent_id = input.agent_id(),
    session_id = input.session_id(),
    run_id = input.run_id(),
    turn = input.turn(),
    iteration = input.iteration(),
    attempt,
    code = error.stable_code(),
    retryable = error.is_retryable(),
    "completion turn failed"
  );
}

/// Failure that prevented a completion turn from returning a usable reply.
#[derive(Debug, ThisError)]
enum LlmFailure {
  /// The worker does not know the agent requested by the workflow.
  #[error("agent `{agent_id}` is not configured on this worker")]
  UnknownAgent {
    /// Identifier the workflow asked for.
    agent_id: AgentId,
  },
  /// The log backend failed.
  #[error(transparent)]
  Storage(#[from] LogError),
  /// The provider or transport failed.
  #[error(transparent)]
  Provider(#[from] ProviderError),
  /// The provider failed, filtered, or aborted the turn, or reported an
  /// unknown stop reason.
  #[error("the provider rejected the turn: {reason}")]
  ContentRejected {
    /// Provider explanation.
    reason: String,
  },
  /// The heartbeat could not be recorded.
  #[error("failed to record the activity heartbeat: {message}")]
  Heartbeat {
    /// Backend explanation.
    message: String,
  },
  /// The channel did not confirm a fragment or stream close.
  #[error("message emission failed: {0}")]
  Emission(EmitError),
  /// The message was appended but could not be read back from active storage.
  #[error("stored completion message `{message_id}` is not visible")]
  StoredMessageMissing {
    /// Identifier of the message that should have been stored.
    message_id: String,
  },
  /// The storage backend returned no matching result for an appended message.
  #[error("storage returned no matching append outcome for `{message_id}`")]
  AppendOutcomeMismatch {
    /// Identifier expected by the activity.
    message_id: String,
  },
  /// A stored message has no result metadata to recover.
  #[error("stored completion message `{message_id}` has no result metadata")]
  StoredOutputMissing {
    /// Identifier of the message that has no result metadata.
    message_id: String,
  },
  /// The stored result does not match the activity input.
  #[error("stored completion result does not match message `{message_id}`")]
  StoredOutputMismatch {
    /// Identifier expected by the activity.
    message_id: String,
  },
  /// The model requested two calls with the same identifier in one message.
  #[error("the model requested duplicate tool call identifiers")]
  DuplicateCallIds,
  /// The snapshot and compiled tool registry do not match.
  #[error(transparent)]
  ToolRegistry(#[from] RegistryError),
  /// The tool call journal could not be read or projected.
  #[error(transparent)]
  Store(#[from] StoreError),
}

impl From<String> for LlmFailure {
  fn from(message: String) -> Self {
    Self::Heartbeat { message }
  }
}

impl From<EmitError> for LlmFailure {
  fn from(error: EmitError) -> Self {
    match error {
      EmitError::Heartbeat { message } => Self::Heartbeat { message },
      other => Self::Emission(other),
    }
  }
}

impl LlmFailure {
  /// Whether a retry can plausibly succeed.
  ///
  /// Storage failures are retried unless the payload itself is invalid
  /// (JSON, compression, or an unrepresentable cursor), which a retry cannot
  /// fix. Transport failures follow the provider error's own verdict.
  fn is_retryable(&self) -> bool {
    match self {
      Self::UnknownAgent { .. }
      | Self::ContentRejected { .. }
      | Self::DuplicateCallIds
      | Self::StoredOutputMissing { .. }
      | Self::StoredOutputMismatch { .. }
      | Self::AppendOutcomeMismatch { .. }
      | Self::ToolRegistry(_) => false,
      Self::Provider(error) => error.is_retryable(),
      Self::Heartbeat { .. }
      | Self::Emission(_)
      | Self::StoredMessageMissing { .. } => true,
      Self::Storage(error) => !matches!(
        error,
        LogError::Json { .. }
          | LogError::Compression { .. }
          | LogError::Decompression { .. }
          | LogError::InvalidBatchIndex { .. }
      ),
      Self::Store(error) => error.is_retryable(),
    }
  }

  /// Short stable code that may cross the Temporal activity boundary.
  fn stable_code(&self) -> &'static str {
    match self {
      Self::UnknownAgent { .. } => "unknown_agent",
      Self::Storage(error) => match error {
        LogError::Json { .. }
        | LogError::Compression { .. }
        | LogError::Decompression { .. }
        | LogError::InvalidBatchIndex { .. } => "storage_invalid_payload",
        _ => "storage_unavailable",
      },
      Self::Provider(error) => {
        if error.is_retryable() {
          "provider_unavailable"
        } else {
          "provider_rejected"
        }
      }
      Self::ContentRejected { .. } => "turn_rejected",
      Self::DuplicateCallIds => "duplicate_call_id",
      Self::Heartbeat { .. } => "heartbeat_failed",
      Self::Emission(_) => "emission_unconfirmed",
      Self::StoredMessageMissing { .. } => "stored_message_missing",
      Self::AppendOutcomeMismatch { .. } => "append_outcome_mismatch",
      Self::StoredOutputMissing { .. } => "stored_output_missing",
      Self::StoredOutputMismatch { .. } => "stored_output_mismatch",
      Self::ToolRegistry(_) => "tool_registry_mismatch",
      Self::Store(error) => {
        if error.is_retryable() {
          "tool_history_unavailable"
        } else {
          "tool_history_invalid"
        }
      }
    }
  }

  /// Converts the failure into a Temporal activity error.
  ///
  /// Only the stable code crosses the boundary; detailed diagnostics never
  /// cross into Temporal or traces.
  fn into_activity_error(self) -> ActivityError {
    let retryable = self.is_retryable();
    let code = self.stable_code();
    let failure = ApplicationFailure::builder(code)
      .type_name(code.to_owned())
      .non_retryable(!retryable)
      .build();

    ActivityError::application(failure)
  }
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};

  use async_trait::async_trait;
  use rig_core::{
    completion::{
      Usage,
      message::{AssistantContent, ToolCall, ToolFunction, ToolName},
    },
    test_utils::{MockCompletionModel, MockError, MockStreamEvent},
  };
  use rstest::rstest;
  use schemars::JsonSchema;
  use serde::{Deserialize, Serialize};

  use super::*;
  use crate::{
    AgentBuilder, DomainSkillBuilder,
    agent::config::Generation,
    memory::session::{
      LogRecord, StoredLogMessage, inmemory::InMemoryLogStorage,
    },
    stream::{
      Attempt, EmitCause, Phase, RetryPolicy, RetryWindow,
      test_support::{CountingHeartbeat as ChannelHeartbeat, Reply, TestSink},
    },
    tools::{
      ActivityTool, ToolContext, ToolFailure, activity_tool,
      catalog::ToolCatalog, registry::activity_pending,
    },
  };

  fn runtime(agent_id: &str, model: &MockCompletionModel) -> Arc<AgentRuntime> {
    let agent = AgentBuilder::default()
      .id(agent_id.to_owned())
      .instructions("system prompt".to_owned())
      .build()
      .expect("id and instructions are provided");

    Arc::new(AgentRuntime::new(
      &agent,
      model.clone().erase(),
      Generation::default(),
    ))
  }

  fn activities(
    model: &MockCompletionModel,
    storage: Arc<InMemoryLogStorage>,
  ) -> LlmActivities {
    activities_with_storage(model, storage)
  }

  fn log_storage(storage: &Arc<InMemoryLogStorage>) -> Arc<dyn LogStorage> {
    let cloned = Arc::clone(storage);
    let erased: Arc<dyn LogStorage> = cloned;
    erased
  }

  fn activities_with_storage(
    model: &MockCompletionModel,
    storage: Arc<dyn LogStorage>,
  ) -> LlmActivities {
    activities_with_registry(model, storage, ToolRegistry::new())
  }

  fn activities_with_registry(
    model: &MockCompletionModel,
    storage: Arc<dyn LogStorage>,
    registry: ToolRegistry,
  ) -> LlmActivities {
    let runtimes =
      HashMap::from([("agent".to_owned(), runtime("agent", model))]);

    LlmActivities::new(
      storage,
      Arc::new(runtimes),
      Arc::new(registry),
      StreamRuntime::test_runtime(),
      Duration::from_secs(600),
    )
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  struct SearchArgs {
    #[expect(
      dead_code,
      reason = "the schema is built from field names, not values"
    )]
    query: String,
  }

  #[derive(Debug, Serialize)]
  struct SearchOutput;

  #[derive(Debug, Serialize)]
  struct SearchError;

  struct SearchTool;

  #[activity_tool(
    name = "search",
    version = "1.0.0",
    description = "Search documents.",
    max_output = "16B",
    idempotency = "natural",
    concurrency = safe
  )]
  impl ActivityTool for SearchTool {
    type Args = SearchArgs;
    type Output = SearchOutput;
    type Error = SearchError;

    async fn call(
      &self,
      ctx: &ToolContext,
      _args: SearchArgs,
    ) -> Result<SearchOutput, ToolFailure<SearchError>> {
      ctx.heartbeat().await?;
      Ok(SearchOutput)
    }
  }

  struct LookupTool;

  #[activity_tool(
    name = "lookup",
    version = "1.0.0",
    description = "Lookup records.",
    max_output = "4KiB",
    idempotency = "natural",
    concurrency = safe
  )]
  impl ActivityTool for LookupTool {
    type Args = SearchArgs;
    type Output = SearchOutput;
    type Error = SearchError;

    async fn call(
      &self,
      ctx: &ToolContext,
      _args: SearchArgs,
    ) -> Result<SearchOutput, ToolFailure<SearchError>> {
      ctx.heartbeat().await?;
      Ok(SearchOutput)
    }
  }

  fn registry_with_tools() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.push_pending(activity_pending(SearchTool));
    registry.push_pending(activity_pending(LookupTool));
    registry.finalize().expect("test registry builds");
    registry
  }

  fn agent_with_tools(tools: &[&str]) -> crate::Agent {
    AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("system prompt".to_owned())
      .tools(tools.iter().map(|tool| (*tool).to_owned()))
      .build()
      .expect("agent builds")
  }

  fn snapshot_for(
    registry: &ToolRegistry,
    agent: &crate::Agent,
  ) -> ToolSnapshot {
    ToolCatalog::resolve(registry, &[], None, None, agent)
      .expect("catalog resolves")
      .into_snapshot()
  }

  fn input_with(message_id: &str, snapshot: ToolSnapshot) -> LlmTurnInput {
    LlmTurnInput::new(
      "agent".to_owned(),
      "session".to_owned(),
      "run".to_owned(),
      0,
      0,
      message_id.to_owned(),
    )
    .with_tools(snapshot)
  }

  fn tool_call_message(calls: &[(&str, &str, serde_json::Value)]) -> Message {
    let content = calls
      .iter()
      .map(|(id, name, arguments)| {
        AssistantContent::ToolCall(ToolCall::from_wire(
          *id,
          ToolFunction::new(
            ToolName::new(*name).expect("test tool name is valid"),
            arguments.clone(),
          ),
        ))
      })
      .collect();
    Message::Assistant(AssistantMessage::new(content))
  }

  fn final_event() -> MockStreamEvent {
    MockStreamEvent::final_response_with_default_usage()
  }

  struct LookupTrackingStorage {
    inner: Arc<InMemoryLogStorage>,
    lookups: Arc<AtomicUsize>,
    miss_first_lookup: bool,
  }

  #[async_trait]
  impl LogStorage for LookupTrackingStorage {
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
      agent_id: &str,
      session_id: &str,
      record_id: &str,
    ) -> Result<Option<LogRecord>, LogError> {
      let lookup = self.lookups.fetch_add(1, Ordering::Relaxed);
      if self.miss_first_lookup && lookup == 0 {
        return Ok(None);
      }

      self
        .inner
        .find_active_record(agent_id, session_id, record_id)
        .await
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

  fn input() -> LlmTurnInput {
    LlmTurnInput::new(
      "agent".to_owned(),
      "session".to_owned(),
      "run".to_owned(),
      0,
      0,
      "01JGFJJZ00AAAAAAAAAAAAAAAA".to_owned(),
    )
  }

  fn test_emitter() -> (Emitter, crate::stream::test_support::TestSink) {
    let sink = crate::stream::test_support::TestSink::confirming();
    let context = EmissionContext {
      source: Source::new("agent", "session"),
      position: Position::Activity {
        message_id: "01JGFJJZ00AAAAAAAAAAAAAAAA".to_owned(),
        call_id: None,
      },
      activity_attempt: 1,
      clock: Arc::new(SystemClock),
      deadline: tokio::time::Instant::now()
        .checked_add(Duration::from_secs(600))
        .expect("deadline fits"),
      start_to_close: Duration::from_secs(600),
      heartbeat: None,
    };
    let emitter = Emitter::new(
      Arc::new(sink.clone()),
      crate::stream::RetryPolicy::default(),
      context,
    );
    (emitter, sink)
  }

  fn short_policy() -> RetryPolicy {
    RetryPolicy::new(
      RetryWindow::from_millis(100).expect("positive window"),
      Duration::from_millis(100),
      1.0,
      Duration::from_millis(100),
    )
    .expect("valid policy")
  }

  fn emitter_with(
    sink: TestSink,
    policy: RetryPolicy,
    attempt: u32,
    deadline: tokio::time::Instant,
    start_to_close: Duration,
    heartbeat: Option<(Duration, Arc<dyn crate::stream::retry::Heartbeat>)>,
  ) -> Emitter {
    let context = EmissionContext {
      source: Source::new("agent", "session"),
      position: Position::Activity {
        message_id: "01JGFJJZ00AAAAAAAAAAAAAAAA".to_owned(),
        call_id: None,
      },
      activity_attempt: attempt,
      clock: Arc::new(SystemClock),
      deadline,
      start_to_close,
      heartbeat: heartbeat
        .map(|(timeout, heartbeat)| HeartbeatConfig::new(timeout, heartbeat)),
    };
    Emitter::new(Arc::new(sink), policy, context)
  }

  fn default_deadline() -> tokio::time::Instant {
    tokio::time::Instant::now()
      .checked_add(Duration::from_secs(600))
      .expect("deadline fits")
  }

  fn text_turn() -> Vec<MockStreamEvent> {
    vec![
      MockStreamEvent::reasoning_delta("thinking"),
      MockStreamEvent::text("hello"),
      MockStreamEvent::text(" world"),
      MockStreamEvent::final_response(
        Usage::new()
          .input_tokens(4)
          .output_tokens(2)
          .total_tokens(6),
      ),
    ]
  }

  fn stream_model(
    turns: impl IntoIterator<Item = Vec<MockStreamEvent>>,
  ) -> MockCompletionModel {
    MockCompletionModel::from_stream_turns(turns)
  }

  #[derive(Default)]
  struct CountingHeartbeat {
    beats: AtomicUsize,
  }

  impl CountingHeartbeat {
    fn beats(&self) -> usize {
      self.beats.load(Ordering::Relaxed)
    }
  }

  #[async_trait]
  impl Heartbeat for CountingHeartbeat {
    async fn beat(&self) -> Result<(), String> {
      self.beats.fetch_add(1, Ordering::Relaxed);
      Ok(())
    }
  }

  struct FailingHeartbeat;

  #[async_trait]
  impl Heartbeat for FailingHeartbeat {
    async fn beat(&self) -> Result<(), String> {
      Err("SENSITIVE-HEARTBEAT-DETAIL".to_owned())
    }
  }

  async fn stored(activities: &LlmActivities) -> Vec<Message> {
    let records = activities
      .storage
      .active_records("agent", "session")
      .await
      .expect("active records read");
    store::project_history(records, None).expect("history projects")
  }

  #[tokio::test]
  async fn chunks_form_one_complete_message() {
    // Arrange
    let model = stream_model([text_turn()]);
    let storage = Arc::new(InMemoryLogStorage::new());
    let lookups = Arc::new(AtomicUsize::new(0));
    let storage = Arc::new(LookupTrackingStorage {
      inner: storage,
      lookups: Arc::clone(&lookups),
      miss_first_lookup: false,
    });
    let activities = activities_with_storage(&model, storage);
    let (emitter, sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    // Act
    let output = activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect("the turn succeeds");

    // Assert
    let source = Source::new("agent", "session");
    let position = crate::stream::identity::Position::Activity {
      message_id: input().message_id().to_owned(),
      call_id: None,
    };
    let text_id = crate::stream::identity::positioned_stream_id(
      &source,
      &position,
      "llm.text",
      Some(input().message_id()),
    );
    let reasoning_id = crate::stream::identity::positioned_stream_id(
      &source,
      &position,
      "llm.reasoning",
      Some(input().message_id()),
    );
    let text_stream = sink.stream(&text_id).expect("text stream arrives");
    let text: String = text_stream
      .deltas()
      .iter()
      .filter_map(serde_json::Value::as_str)
      .collect();
    let reasoning_stream = sink
      .stream(&reasoning_id)
      .expect("reasoning stream arrives");
    let reasoning: String = reasoning_stream
      .deltas()
      .iter()
      .filter_map(serde_json::Value::as_str)
      .collect();
    assert_eq!(text, "hello world");
    assert_eq!(reasoning, "thinking");
    assert!(text_stream.is_completed());
    assert!(reasoning_stream.is_completed());
    assert_eq!(
      text_stream.phases(),
      vec![Phase::Start, Phase::Delta, Phase::Delta, Phase::End]
    );
    assert_eq!(text_stream.indexes(), vec![0, 1, 2, 3]);
    assert_eq!(
      reasoning_stream.phases(),
      vec![Phase::Start, Phase::Delta, Phase::End]
    );
    assert_eq!(reasoning_stream.indexes(), vec![0, 1, 2]);
    assert!(
      text_stream
        .chunks()
        .iter()
        .filter_map(|envelope| envelope.chunk())
        .all(|chunk| chunk.attempt() == Attempt::new(1, 0))
    );
    assert_eq!(output.message_id.as_deref(), Some(input().message_id()));
    assert_eq!(output.usage.input_tokens, Some(4));
    let serialized = serde_json::to_value(&output).expect("output serializes");
    assert!(serialized.get("final_message").is_none());
    assert!(serialized.get("text").is_none());
    assert!(serialized.get("reasoning").is_none());
    assert_eq!(lookups.load(Ordering::Relaxed), 1);
    let history = stored(&activities).await;
    assert_eq!(history.len(), 1);
    let message = history.first().expect("one message is stored");
    let Message::Assistant(turn) = message else {
      panic!("the stored message is an assistant turn");
    };
    assert_eq!(turn.content.len(), 2);
  }

  #[tokio::test]
  async fn a_duplicate_append_returns_the_persisted_winning_result() {
    let model = stream_model([text_turn()]);
    let inner = Arc::new(InMemoryLogStorage::new());
    let winner = LlmTurnOutput {
      message_id: Some(input().message_id().to_owned()),
      usage: crate::agent::llm::UsageSummary {
        input_tokens: Some(99),
        ..Default::default()
      },
      calls: Vec::new(),
    };
    let saved = LogMessage::new_with_id(
      "agent",
      "session",
      Message::Assistant(AssistantMessage::new(vec![AssistantContent::text(
        "persisted winner",
      )])),
      input().message_id(),
    )
    .with_completion_output(
      serde_json::to_string(&winner).expect("winner output serializes"),
    );
    inner
      .append("agent", "session", vec![saved.into()])
      .await
      .expect("concurrent attempt already wrote the message");
    let lookups = Arc::new(AtomicUsize::new(0));
    let storage = Arc::new(LookupTrackingStorage {
      inner,
      lookups: Arc::clone(&lookups),
      miss_first_lookup: true,
    });
    let activities = activities_with_storage(&model, storage);
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    let output = activities
      .call_llm_inner(&input(), 2, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect("the duplicate append recovers the winning output");

    assert_eq!(output, winner);
    assert_eq!(lookups.load(Ordering::Relaxed), 2);
    assert_eq!(model.requests().len(), 1);
  }

  #[tokio::test]
  async fn old_stored_completion_output_ignores_the_removed_projection() {
    let model = stream_model([text_turn()]);
    let storage = Arc::new(InMemoryLogStorage::new());
    let old_output = serde_json::json!({
      "message_id": input().message_id(),
      "final_message": {
        "text": "persisted answer",
        "reasoning": "persisted thinking"
      },
      "usage": {
        "input_tokens": 9
      }
    });
    let saved = LogMessage::new_with_id(
      "agent",
      "session",
      Message::Assistant(AssistantMessage::new(vec![AssistantContent::text(
        "persisted answer",
      )])),
      input().message_id(),
    )
    .with_completion_output(
      serde_json::to_string(&old_output).expect("old output serializes"),
    );
    storage
      .append("agent", "session", vec![saved.into()])
      .await
      .expect("previous attempt stored the message");
    let activities = activities(&model, storage);
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    let output = activities
      .call_llm_inner(&input(), 2, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect("the old stored output is still recoverable");

    assert_eq!(output.message_id.as_deref(), Some(input().message_id()));
    assert_eq!(output.usage.input_tokens, Some(9));
    assert_eq!(model.requests().len(), 0);
  }

  #[tokio::test]
  async fn a_stream_failure_leaves_no_partial_message() {
    // Arrange
    let model = stream_model([vec![
      MockStreamEvent::text("partial"),
      MockStreamEvent::error("boom"),
    ]]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    // Act
    let result = activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await;

    // Assert
    assert!(result.is_err());
    assert_eq!(stored(&activities).await.len(), 0);
  }

  #[tokio::test]
  async fn heartbeat_is_recorded_for_every_item_with_a_zero_interval() {
    // Arrange
    let model = stream_model([text_turn()]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    // Act
    activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect("the turn succeeds");

    // Assert: text and reasoning parts produce at least one item each.
    assert!(heartbeat.beats() >= 3, "beats: {}", heartbeat.beats());
  }

  #[tokio::test]
  async fn heartbeat_is_coalesced_by_the_interval() {
    // Arrange
    let model = stream_model([text_turn()]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    // Act: a long interval lets only the first item beat.
    activities
      .call_llm_inner(
        &input(),
        1,
        &emitter,
        &heartbeat,
        Duration::from_secs(3_600),
      )
      .await
      .expect("the turn succeeds");

    // Assert
    assert_eq!(heartbeat.beats(), 1);
  }

  #[tokio::test]
  async fn a_retryable_failure_then_success_stores_one_message() {
    // Arrange
    let model = stream_model([
      vec![MockStreamEvent::Error(MockError::Stalled(
        Duration::from_secs(1),
      ))],
      text_turn(),
    ]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    // Act
    let first = activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await;
    let second = activities
      .call_llm_inner(&input(), 2, &emitter, &heartbeat, Duration::ZERO)
      .await;

    // Assert
    let failure = first.expect_err("the first attempt fails");
    assert!(failure.is_retryable());
    second.expect("the retry succeeds");
    assert_eq!(stored(&activities).await.len(), 1);
  }

  #[tokio::test]
  async fn request_failures_are_not_retryable() {
    // Arrange
    let model = stream_model([vec![MockStreamEvent::Error(
      MockError::request("bad request"),
    )]]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    // Act
    let failure = activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect_err("the request fails");
    let error = failure.into_activity_error();

    // Assert
    match error {
      ActivityError::Application(failure) => {
        assert!(failure.is_non_retryable());
      }
      other => panic!("unexpected activity error: {other:?}"),
    }
  }

  #[tokio::test]
  async fn tool_calls_are_validated_and_persisted() {
    // Arrange
    let registry = registry_with_tools();
    let snapshot = snapshot_for(&registry, &agent_with_tools(&["search"]));
    let model = stream_model([vec![
      MockStreamEvent::tool_call(
        "call-1",
        "search",
        serde_json::json!({"query": "rust"}),
      ),
      MockStreamEvent::tool_call(
        "call-2",
        "search",
        serde_json::json!({"query": 7}),
      ),
      MockStreamEvent::tool_call("call-3", "missing", serde_json::json!({})),
      final_event(),
    ]]);
    let storage = Arc::new(InMemoryLogStorage::new());
    let activities =
      activities_with_registry(&model, log_storage(&storage), registry);
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    // Act
    let output = activities
      .call_llm_inner(
        &input_with("01JGFJJZ00AAAAAAAAAAAAAAAA", snapshot),
        1,
        &emitter,
        &heartbeat,
        Duration::ZERO,
      )
      .await
      .expect("tool calls are accepted");

    // Assert
    assert_eq!(output.calls.len(), 3);
    let first = output.calls.first().expect("first call summary");
    let second = output.calls.get(1).expect("second call summary");
    let third = output.calls.get(2).expect("third call summary");
    assert_eq!(first.id, "call-1");
    assert_eq!(first.name, "search");
    assert!(first.valid);
    assert!(!second.valid);
    assert_eq!(third.name, "missing");
    assert!(!third.valid);
    let serialized = serde_json::to_string(&output).expect("output serializes");
    assert!(!serialized.contains("rust"));
    assert!(!serialized.contains("query"));
    assert!(!serialized.contains("arguments"));
    assert!(!serialized.contains("results"));
    let saved = storage
      .find_active_record("agent", "session", "01JGFJJZ00AAAAAAAAAAAAAAAA")
      .await
      .expect("storage reads")
      .expect("the assistant message is stored")
      .into_message()
      .expect("the record is a message");
    let Message::Assistant(turn) = saved.message.as_ref() else {
      panic!("stored message is an assistant turn");
    };
    assert_eq!(turn.tool_calls().count(), 3);
  }

  #[rstest]
  #[case::schema_violation(vec![
    MockStreamEvent::tool_call(
      "call-1",
      "search",
      serde_json::json!({"query": 7}),
    ),
  ])]
  #[case::invalid_json(vec![
    MockStreamEvent::tool_call_name_delta("call-1", "search"),
    MockStreamEvent::tool_call_arguments_delta("call-1", "{not json"),
    MockStreamEvent::tool_call_end("call-1"),
  ])]
  #[case::unknown_tool(vec![
    MockStreamEvent::tool_call(
      "call-1",
      "missing",
      serde_json::json!({}),
    ),
  ])]
  #[tokio::test]
  async fn invalid_tool_calls_are_marked_invalid(
    #[case] mut events: Vec<MockStreamEvent>,
  ) {
    events.push(final_event());
    let registry = registry_with_tools();
    let snapshot = snapshot_for(&registry, &agent_with_tools(&["search"]));
    let model = stream_model([events]);
    let activities = activities_with_registry(
      &model,
      Arc::new(InMemoryLogStorage::new()),
      registry,
    );
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    let output = activities
      .call_llm_inner(
        &input_with("01JGFJJZ00AAAAAAAAAAAAAAAA", snapshot),
        1,
        &emitter,
        &heartbeat,
        Duration::ZERO,
      )
      .await
      .expect("the turn is stored for prechecks");

    assert_eq!(output.calls.len(), 1);
    assert!(!output.calls.first().expect("one call summary").valid);
  }

  #[test]
  fn duplicate_call_ids_are_rejected_before_persisting() {
    let registry = registry_with_tools();
    let snapshot = snapshot_for(&registry, &agent_with_tools(&["search"]));
    let message = tool_call_message(&[
      ("call-1", "search", serde_json::json!({"query": "a"})),
      ("call-1", "search", serde_json::json!({"query": "b"})),
    ]);

    let error = summarize_message(&message, &snapshot, &registry)
      .expect_err("duplicate identifiers are ambiguous");

    assert!(matches!(error, LlmFailure::DuplicateCallIds));
  }

  #[tokio::test]
  async fn duplicate_call_ids_fail_the_turn_before_storage() {
    let call = || {
      AssistantContent::ToolCall(ToolCall::from_wire(
        "call-1",
        ToolFunction::new(
          ToolName::new("search").expect("test tool name is valid"),
          serde_json::json!({"query": "a"}),
        ),
      ))
    };
    let response = rig_core::completion::CompletionResponse::new(
      vec![call(), call()],
      Usage::default(),
      rig_core::completion::message::Origin::new("mock", "mock", ""),
      serde_json::json!({}),
    );
    let registry = registry_with_tools();
    let snapshot = snapshot_for(&registry, &agent_with_tools(&["search"]));
    let model = stream_model([text_turn()]);
    let storage = Arc::new(InMemoryLogStorage::new());
    let activities =
      activities_with_registry(&model, log_storage(&storage), registry);

    let error = activities
      .finish_turn(
        &input_with("01JGFJJZ00AAAAAAAAAAAAAAAA", snapshot),
        1,
        std::time::Instant::now(),
        &response,
      )
      .await
      .expect_err("duplicate calls are rejected");

    assert!(matches!(error, LlmFailure::DuplicateCallIds));
    assert!(
      storage
        .active_records("agent", "session")
        .await
        .expect("storage reads")
        .is_empty()
    );
  }

  struct FailingActiveRecordsStorage;

  #[async_trait]
  impl LogStorage for FailingActiveRecordsStorage {
    async fn append(
      &self,
      _agent_id: &str,
      _session_id: &str,
      _records: Vec<LogRecord>,
    ) -> Result<Vec<AppendOutcome>, LogError> {
      Ok(Vec::new())
    }

    async fn find_active_record(
      &self,
      _agent_id: &str,
      _session_id: &str,
      _record_id: &str,
    ) -> Result<Option<LogRecord>, LogError> {
      Ok(None)
    }

    async fn active_records(
      &self,
      _agent_id: &str,
      _session_id: &str,
    ) -> Result<Vec<LogRecord>, LogError> {
      Err(LogError::Storage {
        source: Box::new(std::io::Error::other("SENSITIVE-STORAGE-DETAIL")),
      })
    }

    async fn drain_next_batch(
      &self,
      _agent_id: &str,
      _session_id: &str,
      _batch_index: usize,
    ) -> Result<Option<(usize, Vec<StoredLogMessage>)>, LogError> {
      Ok(None)
    }

    async fn delete_session(
      &self,
      _agent_id: &str,
      _session_id: &str,
    ) -> Result<(), LogError> {
      Ok(())
    }
  }

  #[tokio::test]
  async fn storage_failure_crosses_as_a_stable_code_only() {
    let model = stream_model([text_turn()]);
    let storage: Arc<dyn LogStorage> = Arc::new(FailingActiveRecordsStorage);
    let activities = activities_with_storage(&model, storage);
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    let failure = activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect_err("storage fails");
    let error = failure.into_activity_error();

    let rendered = format!("{error:?}");
    assert!(!rendered.contains("SENSITIVE-STORAGE-DETAIL"));
    match error {
      ActivityError::Application(failure) => {
        assert!(!failure.is_non_retryable());
        assert_eq!(failure.type_name(), Some("storage_unavailable"));
        assert_eq!(failure.to_string(), "storage_unavailable");
      }
      other => panic!("unexpected activity error: {other:?}"),
    }
  }

  #[tokio::test]
  async fn retry_recalculates_call_validity_without_calling_the_model() {
    let registry = registry_with_tools();
    let snapshot = snapshot_for(&registry, &agent_with_tools(&["search"]));
    let storage = Arc::new(InMemoryLogStorage::new());
    let wrong_metadata = serde_json::json!({
      "message_id": "01JGFJJZ00AAAAAAAAAAAAAAAA",
      "usage": {"input_tokens": 5},
      "calls": [{"id": "call-1", "name": "search", "valid": false}]
    });
    let saved = LogMessage::new_with_id(
      "agent",
      "session",
      tool_call_message(&[(
        "call-1",
        "search",
        serde_json::json!({"query": "rust"}),
      )]),
      "01JGFJJZ00AAAAAAAAAAAAAAAA",
    )
    .with_completion_output(
      serde_json::to_string(&wrong_metadata).expect("metadata serializes"),
    );
    storage
      .append("agent", "session", vec![saved.into()])
      .await
      .expect("stored message is saved");
    let model = stream_model([text_turn()]);
    let activities =
      activities_with_registry(&model, log_storage(&storage), registry);
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    let output = activities
      .call_llm_inner(
        &input_with("01JGFJJZ00AAAAAAAAAAAAAAAA", snapshot),
        2,
        &emitter,
        &heartbeat,
        Duration::ZERO,
      )
      .await
      .expect("retry recovers the stored message");

    assert_eq!(output.calls.len(), 1);
    assert!(output.calls.first().expect("one call summary").valid);
    assert_eq!(output.usage.input_tokens, Some(5));
    assert_eq!(model.requests().len(), 0);
  }

  #[tokio::test]
  async fn request_announces_every_catalog_tool_with_skill_hints() {
    let registry = registry_with_tools();
    let skill = DomainSkillBuilder::default()
      .id("orders".to_owned())
      .title("Orders".to_owned())
      .description("Orders".to_owned())
      .instructions("Orders.".to_owned())
      .version("1.0.0".to_owned())
      .tools(["lookup"])
      .build()
      .expect("skill builds");
    let agent = AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("system prompt".to_owned())
      .tools(["search"])
      .domain_skills(vec![skill])
      .build()
      .expect("agent builds");
    let snapshot = snapshot_for(&registry, &agent);
    assert!(snapshot.tool("search").expect("search").is_enabled());
    assert!(!snapshot.tool("lookup").expect("lookup").is_enabled());
    let model = stream_model([text_turn()]);
    let activities = activities_with_registry(
      &model,
      Arc::new(InMemoryLogStorage::new()),
      registry,
    );
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    activities
      .call_llm_inner(
        &input_with("01JGFJJZ00AAAAAAAAAAAAAAAA", snapshot),
        1,
        &emitter,
        &heartbeat,
        Duration::ZERO,
      )
      .await
      .expect("the turn succeeds");

    let requests = model.requests();
    let tools = &requests.first().expect("one request was recorded").tools;
    assert_eq!(tools.len(), 2);
    let first = tools.first().expect("first announced tool");
    let second = tools.get(1).expect("second announced tool");
    assert_eq!(first.name.as_str(), "lookup");
    assert_eq!(
      first.description,
      "Lookup records.\n\nRequired skills: orders"
    );
    assert_eq!(second.name.as_str(), "search");
    assert_eq!(second.description, "Search documents.");
  }

  #[tokio::test]
  async fn next_turn_receives_ordered_truncated_tool_results() {
    let first_message_id = "01J000000000000000000001";
    let second_message_id = "01J000000000000000000002";
    let registry = registry_with_tools();
    let snapshot =
      snapshot_for(&registry, &agent_with_tools(&["search", "lookup"]));
    let storage = Arc::new(InMemoryLogStorage::new());
    storage
      .append(
        "agent",
        "session",
        vec![
          LogMessage::new_with_id(
            "agent",
            "session",
            tool_call_message(&[
              ("call-a", "search", serde_json::json!({"query": "a"})),
              ("call-b", "lookup", serde_json::json!({"query": "b"})),
            ]),
            first_message_id,
          )
          .into(),
        ],
      )
      .await
      .expect("assistant message stored");
    storage
      .append(
        "agent",
        "session",
        vec![
          store::start_record("agent", "session", first_message_id, "call-a")
            .expect("start record builds"),
          store::ToolCallResult::new(
            first_message_id,
            "call-b",
            store::ToolResultStatus::Success,
            "lookup-result",
          )
          .into_record("agent", "session")
          .expect("result record builds"),
          store::ToolCallResult::new(
            first_message_id,
            "call-a",
            store::ToolResultStatus::Success,
            "0123456789abcdefghij",
          )
          .into_record("agent", "session")
          .expect("result record builds"),
        ],
      )
      .await
      .expect("results stored");
    let model = stream_model([text_turn()]);
    let activities =
      activities_with_registry(&model, log_storage(&storage), registry);
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    activities
      .call_llm_inner(
        &input_with(second_message_id, snapshot),
        1,
        &emitter,
        &heartbeat,
        Duration::ZERO,
      )
      .await
      .expect("second turn succeeds");

    let requests = model.requests();
    let request = requests.first().expect("one request was recorded");
    assert_eq!(request.chat_history.len(), 3);
    let results: Vec<_> = request
      .chat_history
      .get(2)
      .expect("tool results follow the assistant")
      .results()
      .collect();
    assert_eq!(results.len(), 2);
    let first = results.first().expect("first tool result");
    let second = results.get(1).expect("second tool result");
    assert_eq!(first.call.to_string(), "call-a");
    assert_eq!(second.call.to_string(), "call-b");
    let first_text = first
      .content
      .first()
      .and_then(|content| content.as_text())
      .expect("text result");
    assert!(first_text.len() <= 16);
    assert!(first_text.contains("truncated"));
    assert_eq!(
      second.content.first().and_then(|content| content.as_text()),
      Some("lookup-result")
    );
  }

  #[tokio::test]
  async fn failure_crosses_the_boundary_as_a_stable_code_only() {
    let model = stream_model([vec![MockStreamEvent::Error(
      MockError::request("SENSITIVE-PROVIDER-DETAIL"),
    )]]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    let failure = activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect_err("the provider fails");
    let error = failure.into_activity_error();

    let rendered = format!("{error:?}");
    assert!(!rendered.contains("SENSITIVE-PROVIDER-DETAIL"));
    match error {
      ActivityError::Application(failure) => {
        assert!(failure.is_non_retryable());
        assert_eq!(failure.type_name(), Some("provider_rejected"));
        assert_eq!(failure.to_string(), "provider_rejected");
      }
      other => panic!("unexpected activity error: {other:?}"),
    }
  }

  #[tokio::test]
  async fn heartbeat_failure_crosses_as_a_stable_code_without_raw_trace() {
    let (_guard, collector) = crate::agent::test_support::capture();
    let model = stream_model([text_turn()]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let (emitter, _sink) = test_emitter();

    let failure = activities
      .call_llm_inner(&input(), 1, &emitter, &FailingHeartbeat, Duration::ZERO)
      .await
      .expect_err("the heartbeat fails");
    trace_failure(&input(), 1, &failure);
    let error = failure.into_activity_error();

    let rendered = format!("{error:?}");
    assert!(!rendered.contains("SENSITIVE-HEARTBEAT-DETAIL"));
    match error {
      ActivityError::Application(failure) => {
        assert!(!failure.is_non_retryable());
        assert_eq!(failure.type_name(), Some("heartbeat_failed"));
        assert_eq!(failure.to_string(), "heartbeat_failed");
      }
      other => panic!("unexpected activity error: {other:?}"),
    }
    let traced = collector
      .events()
      .into_iter()
      .find(|event| event.message == "completion turn failed")
      .expect("the failure is traced");
    assert_eq!(traced.field("code"), Some("heartbeat_failed"));
    assert!(traced.field("error").is_none());
    assert!(!collector.contains_text("SENSITIVE-HEARTBEAT-DETAIL"));
  }

  #[tokio::test]
  async fn the_request_carries_the_preamble_once_and_the_history() {
    // Arrange
    let model = stream_model([text_turn()]);
    let storage = Arc::new(InMemoryLogStorage::new());
    storage
      .append(
        "agent",
        "session",
        vec![
          LogMessage::new("agent", "session", Message::user("question")).into(),
        ],
      )
      .await
      .expect("the session stores the question");
    let activities = activities(&model, storage);
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    // Act
    activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect("the turn succeeds");

    // Assert
    let requests = model.requests();
    let request = requests.first().expect("one request was recorded");
    assert_eq!(request.chat_history.len(), 2);
    assert_eq!(
      request
        .chat_history
        .iter()
        .filter(|message| matches!(message.as_ref(), Message::System { .. }))
        .count(),
      1
    );
    assert_eq!(
      request.chat_history.get(1).map(AsRef::as_ref),
      Some(&Message::user("question"))
    );
  }

  #[tokio::test]
  async fn the_same_message_id_is_stored_once() {
    // Arrange
    let model = stream_model([text_turn(), text_turn()]);
    let storage = Arc::new(InMemoryLogStorage::new());
    let activities = activities(&model, Arc::clone(&storage));
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    // Act
    let first_output = activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect("the first attempt succeeds");
    let replayed_output = activities
      .call_llm_inner(&input(), 2, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect("the retried attempt succeeds");
    assert_eq!(replayed_output, first_output);
    assert_eq!(model.requests().len(), 1);

    // Assert
    let stored = storage
      .drain_next_batch("agent", "session", 0)
      .await
      .expect("the batch reads")
      .expect("one partition exists");
    assert_eq!(stored.1.len(), 1);
    assert_eq!(
      stored.1.first().expect("one stored message").id,
      input().message_id()
    );
    let stored_log: LogMessage = serde_json::from_slice(
      &stored.1.first().expect("one stored message").payload,
    )
    .expect("stored completion decodes");
    let completion_output = stored_log
      .completion_output()
      .expect("completion output is persisted");
    let recovered_output: LlmTurnOutput =
      serde_json::from_str(completion_output)
        .expect("completion output decodes");
    assert_eq!(recovered_output, first_output);
    let saved_json: serde_json::Value = serde_json::from_str(completion_output)
      .expect("completion output is JSON");
    assert!(saved_json.get("final_message").is_none());
    assert!(saved_json.get("text").is_none());
    assert!(saved_json.get("reasoning").is_none());
  }

  #[tokio::test]
  async fn a_stored_message_without_result_metadata_fails_without_calling_llm()
  {
    let model = stream_model([text_turn()]);
    let storage = Arc::new(InMemoryLogStorage::new());
    storage
      .append(
        "agent",
        "session",
        vec![
          LogMessage::new_with_id(
            "agent",
            "session",
            Message::Assistant(AssistantMessage::new(vec![
              AssistantContent::text("previous answer"),
            ])),
            input().message_id(),
          )
          .into(),
        ],
      )
      .await
      .expect("pre-existing message is stored");
    let activities = activities(&model, storage);
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    let error = activities
      .call_llm_inner(&input(), 2, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect_err("missing result metadata must not trigger another call");

    assert!(matches!(&error, LlmFailure::StoredOutputMissing { .. }));
    assert!(!error.is_retryable());
    assert_eq!(model.requests().len(), 0);
  }

  #[tokio::test]
  async fn traces_report_usage_and_never_content() {
    // Arrange
    let (_guard, collector) = crate::agent::test_support::capture();
    let model = stream_model([vec![
      MockStreamEvent::text("SENSITIVE-ANSWER"),
      MockStreamEvent::final_response(
        Usage::new().input_tokens(4).output_tokens(2),
      ),
    ]]);
    let storage = Arc::new(InMemoryLogStorage::new());
    storage
      .append(
        "agent",
        "session",
        vec![
          LogMessage::new(
            "agent",
            "session",
            Message::user("SENSITIVE-PROMPT"),
          )
          .into(),
        ],
      )
      .await
      .expect("the session stores the prompt");
    let activities = activities(&model, storage);
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    // Act
    activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect("the turn succeeds");

    // Assert
    let events = collector.events();
    let started = events
      .iter()
      .find(|event| event.message == "completion turn started")
      .expect("the start is traced");
    assert_eq!(started.field("history_messages"), Some("1"));
    assert_eq!(started.field("attempt"), Some("1"));
    assert_eq!(started.field("agent_id"), Some("agent"));
    assert_eq!(started.field("session_id"), Some("session"));
    assert_eq!(started.field("run_id"), Some("run"));

    let finished = events
      .iter()
      .find(|event| event.message == "completion turn finished")
      .expect("the end is traced");
    assert_eq!(finished.field("input_tokens"), Some("Some(4)"));
    assert_eq!(finished.field("output_tokens"), Some("Some(2)"));
    assert_eq!(finished.field("truncated"), Some("false"));
    assert_eq!(finished.field("tool_count"), Some("0"));
    assert!(finished.field("latency_ms").is_some());

    assert!(!collector.contains_text("SENSITIVE-ANSWER"));
    assert!(!collector.contains_text("SENSITIVE-PROMPT"));
  }

  #[tokio::test]
  async fn truncation_is_traced_as_a_warning() {
    // Arrange
    let (_guard, collector) = crate::agent::test_support::capture();
    let finish = rig_core::operation::Finish {
      reason: Some(rig_core::completion::FinishReason::Length),
      ..rig_core::operation::Finish::default()
    };
    let model = stream_model([vec![
      MockStreamEvent::text("cut"),
      MockStreamEvent::FinalResponse(finish),
    ]]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let (emitter, _sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    // Act
    activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect("the turn succeeds");

    // Assert
    let warning = collector
      .events()
      .into_iter()
      .find(|event| event.message == "completion turn was truncated")
      .expect("the truncation is traced");
    assert_eq!(warning.level, tracing::Level::WARN);
  }
  #[tokio::test]
  async fn single_content_type_opens_only_its_stream() {
    let model =
      stream_model([vec![MockStreamEvent::text("only text"), final_event()]]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let (emitter, sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    let output = activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect("turn succeeds");

    assert!(output.message_id.is_some());
    let received = sink.received();
    assert_ne!(received.len(), 0);
    assert!(
      received
        .iter()
        .all(|envelope| envelope.kind() == "llm.text")
    );
  }

  #[tokio::test]
  async fn empty_generation_opens_no_stream() {
    let model = stream_model([vec![final_event()]]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let (emitter, sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    let output = activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect("empty generation succeeds without streams");

    assert_eq!(output.message_id, None);
    assert_eq!(sink.sends(), 0);
  }

  #[tokio::test]
  async fn provider_failure_mid_stream_emits_error_and_stores_nothing() {
    let model = stream_model([vec![
      MockStreamEvent::reasoning_delta("thinking"),
      MockStreamEvent::text("hello"),
      MockStreamEvent::error("boom"),
    ]]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let (emitter, sink) = test_emitter();
    let heartbeat = CountingHeartbeat::default();

    let error = activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect_err("provider failure fails the turn");
    assert!(matches!(error, LlmFailure::Provider(_)));
    let source = Source::new("agent", "session");
    for kind in ["llm.text", "llm.reasoning"] {
      let position = crate::stream::identity::Position::Activity {
        message_id: input().message_id().to_owned(),
        call_id: None,
      };
      let stream_id = crate::stream::identity::positioned_stream_id(
        &source,
        &position,
        kind,
        Some(input().message_id()),
      );
      let stream = sink.stream(&stream_id).expect("stream opened");
      assert!(!stream.is_completed());
      assert!(stream.error().is_some());
    }
    assert_eq!(stored(&activities).await.len(), 0);
  }

  #[tokio::test]
  async fn unconfirmed_end_does_not_store_and_retry_uses_higher_attempt() {
    let model = stream_model([
      vec![MockStreamEvent::text("hello"), final_event()],
      vec![MockStreamEvent::text("hello"), final_event()],
    ]);
    let storage = Arc::new(InMemoryLogStorage::new());
    let activities = activities(&model, storage);
    let sink = TestSink::scripted(
      [Reply::confirm(), Reply::confirm(), Reply::retryable()],
      Reply::confirm(),
    );
    let deadline = default_deadline();

    let first = emitter_with(
      sink.clone(),
      short_policy(),
      1,
      deadline,
      Duration::from_secs(600),
      None,
    );
    let heartbeat = CountingHeartbeat::default();
    let error = activities
      .call_llm_inner(&input(), 1, &first, &heartbeat, Duration::ZERO)
      .await
      .expect_err("unconfirmed End fails the turn");
    assert!(matches!(error, LlmFailure::Emission(_)));
    assert!(error.is_retryable());
    assert_eq!(stored(&activities).await.len(), 0);

    let second = emitter_with(
      sink.clone(),
      short_policy(),
      2,
      deadline,
      Duration::from_secs(600),
      None,
    );
    let output = activities
      .call_llm_inner(&input(), 2, &second, &heartbeat, Duration::ZERO)
      .await
      .expect("retry succeeds");
    assert!(output.message_id.is_some());
    assert_eq!(stored(&activities).await.len(), 1);
    let chunks: Vec<_> = sink
      .sent()
      .into_iter()
      .filter_map(|envelope| envelope.chunk().cloned())
      .collect();
    let stream_id = chunks.first().expect("chunk sent").stream_id().clone();
    assert!(chunks.iter().all(|chunk| chunk.stream_id() == &stream_id));
    assert!(
      chunks
        .iter()
        .any(|chunk| chunk.attempt() == Attempt::new(1, 0))
    );
    assert!(
      chunks
        .iter()
        .any(|chunk| chunk.attempt() == Attempt::new(2, 0))
    );
    let stream = sink.stream(&stream_id).expect("stream rebuilt");
    assert_eq!(stream.attempt(), Attempt::new(2, 0));
    assert!(stream.is_completed());
  }

  #[tokio::test]
  async fn unconfirmed_chunk_sends_error_and_returns_retryable() {
    let model = stream_model([vec![
      MockStreamEvent::text("hello"),
      MockStreamEvent::text(" world"),
      final_event(),
    ]]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let sink = TestSink::scripted(
      [Reply::confirm(), Reply::retryable()],
      Reply::retryable(),
    );
    let emitter = emitter_with(
      sink.clone(),
      short_policy(),
      1,
      default_deadline(),
      Duration::from_secs(600),
      None,
    );
    let heartbeat = CountingHeartbeat::default();

    let error = activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect_err("failed chunk fails the turn");
    assert!(matches!(error, LlmFailure::Emission(_)));
    assert!(error.is_retryable());
    assert_eq!(stored(&activities).await.len(), 0);
    let phases: Vec<_> = sink
      .sent()
      .iter()
      .filter_map(|envelope| envelope.chunk().map(crate::stream::Chunk::phase))
      .collect();
    assert_eq!(phases, vec![Phase::Start, Phase::Delta, Phase::Error]);
    let source = Source::new("agent", "session");
    let position = crate::stream::identity::Position::Activity {
      message_id: input().message_id().to_owned(),
      call_id: None,
    };
    let stream_id = crate::stream::identity::positioned_stream_id(
      &source,
      &position,
      "llm.text",
      Some(input().message_id()),
    );
    let stream = sink.stream(&stream_id).expect("stream started");
    assert!(!stream.is_completed());
  }

  #[tokio::test(start_paused = true)]
  async fn expired_activity_budget_fails_before_sending() {
    let model =
      stream_model([vec![MockStreamEvent::text("hello"), final_event()]]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let sink = TestSink::confirming();
    let channel_heartbeat = Arc::new(ChannelHeartbeat::new());
    let channel_heartbeat_ref = Arc::clone(&channel_heartbeat);
    let heartbeat: Arc<dyn crate::stream::retry::Heartbeat> =
      channel_heartbeat_ref;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    let emitter = emitter_with(
      sink.clone(),
      RetryPolicy::default(),
      1,
      deadline,
      Duration::from_secs(1),
      Some((Duration::from_millis(20), heartbeat)),
    );
    let heartbeat_loop = CountingHeartbeat::default();

    let error = activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat_loop, Duration::ZERO)
      .await
      .expect_err("no useful budget fails immediately");
    assert!(matches!(
      error,
      LlmFailure::Emission(EmitError::Unconfirmed {
        last_error: EmitCause::BudgetExhausted,
        ..
      })
    ));
    assert_eq!(sink.sends(), 0);
    assert_eq!(channel_heartbeat.count(), 0);
  }

  #[tokio::test(start_paused = true)]
  async fn effective_window_is_clamped_and_heartbeats_during_backoff() {
    let model =
      stream_model([vec![MockStreamEvent::text("hello"), final_event()]]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let sink = TestSink::scripted(
      [],
      Reply::retryable_after(Duration::from_millis(500)),
    );
    let channel_heartbeat = Arc::new(ChannelHeartbeat::new());
    let channel_heartbeat_ref = Arc::clone(&channel_heartbeat);
    let heartbeat: Arc<dyn crate::stream::retry::Heartbeat> =
      channel_heartbeat_ref;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let emitter = emitter_with(
      sink.clone(),
      RetryPolicy::default(),
      1,
      deadline,
      Duration::from_secs(2),
      Some((Duration::from_millis(20), heartbeat)),
    );
    let heartbeat_loop = CountingHeartbeat::default();

    let error = activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat_loop, Duration::ZERO)
      .await
      .expect_err("not confirmed within the effective window");
    let LlmFailure::Emission(EmitError::Unconfirmed {
      last_error: EmitCause::BudgetExhausted,
      ..
    }) = error
    else {
      panic!("expected budget exhaustion, got {error:?}");
    };
    assert!(sink.sends() >= 1);
    assert!(channel_heartbeat.count() >= 2);
  }

  #[tokio::test(start_paused = true)]
  async fn heartbeat_is_recorded_during_slow_chunk_send() {
    let model =
      stream_model([vec![MockStreamEvent::text("hello"), final_event()]]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let sink =
      TestSink::scripted([], Reply::confirm_after(Duration::from_millis(100)));
    let channel_heartbeat = Arc::new(ChannelHeartbeat::new());
    let channel_heartbeat_ref = Arc::clone(&channel_heartbeat);
    let heartbeat: Arc<dyn crate::stream::retry::Heartbeat> =
      channel_heartbeat_ref;
    let emitter = emitter_with(
      sink,
      RetryPolicy::default(),
      1,
      tokio::time::Instant::now() + Duration::from_secs(600),
      Duration::from_secs(600),
      Some((Duration::from_millis(20), heartbeat)),
    );
    let heartbeat_loop = CountingHeartbeat::default();

    let output = activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat_loop, Duration::ZERO)
      .await
      .expect("slow send succeeds");
    assert!(output.message_id.is_some());
    assert!(channel_heartbeat.count() >= 2);
  }

  #[tokio::test]
  async fn noop_sink_completes_the_turn_without_error() {
    let model = stream_model([text_turn()]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let runtime = StreamRuntime::new(
      crate::stream::noop_sink(),
      crate::stream::retry::ResolvedStreamConfig::default(),
    );
    let emitter = runtime.emitter(EmissionContext {
      source: Source::new("agent", "session"),
      position: Position::Activity {
        message_id: input().message_id().to_owned(),
        call_id: None,
      },
      activity_attempt: 1,
      clock: Arc::new(SystemClock),
      deadline: default_deadline(),
      start_to_close: Duration::from_secs(600),
      heartbeat: None,
    });
    let heartbeat = CountingHeartbeat::default();

    let output = activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect("no-op sink accepts without error");

    assert!(output.message_id.is_some());
    assert_eq!(stored(&activities).await.len(), 1);
  }
  #[tokio::test]
  async fn stored_message_retry_does_not_emit_again() {
    let model = stream_model([text_turn()]);
    let storage = Arc::new(InMemoryLogStorage::new());
    let activities = activities_with_storage(&model, log_storage(&storage));
    let sink = TestSink::confirming();
    let emitter = emitter_with(
      sink.clone(),
      RetryPolicy::default(),
      1,
      default_deadline(),
      Duration::from_secs(600),
      None,
    );
    let heartbeat = CountingHeartbeat::default();
    activities
      .call_llm_inner(&input(), 1, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect("first turn succeeds");
    let sends_before = sink.sends();
    assert_ne!(sends_before, 0);
    let heartbeat = CountingHeartbeat::default();

    let output = activities
      .call_llm_inner(&input(), 2, &emitter, &heartbeat, Duration::ZERO)
      .await
      .expect("stored turn is returned without calling the model");

    assert!(output.message_id.is_some());
    assert_eq!(heartbeat.beats(), 0);
    assert_eq!(sink.sends(), sends_before);
  }

  #[tokio::test]
  async fn unconfirmed_end_does_not_persist_tool_calls() {
    let registry = registry_with_tools();
    let snapshot = snapshot_for(&registry, &agent_with_tools(&["search"]));
    let model = stream_model([vec![
      MockStreamEvent::text("calling a tool"),
      MockStreamEvent::tool_call(
        "call-1",
        "search",
        serde_json::json!({"query": "rust"}),
      ),
      final_event(),
    ]]);
    let storage = Arc::new(InMemoryLogStorage::new());
    let activities =
      activities_with_registry(&model, log_storage(&storage), registry);
    let sink = TestSink::scripted(
      [Reply::confirm(), Reply::confirm(), Reply::retryable()],
      Reply::confirm(),
    );
    let emitter = emitter_with(
      sink,
      short_policy(),
      1,
      default_deadline(),
      Duration::from_secs(600),
      None,
    );
    let heartbeat = CountingHeartbeat::default();

    let error = activities
      .call_llm_inner(
        &input_with("01JGFJJZ00AAAAAAAAAAAAAAAA", snapshot),
        1,
        &emitter,
        &heartbeat,
        Duration::ZERO,
      )
      .await
      .expect_err("unconfirmed End blocks persistence and tool calls");
    assert!(matches!(error, LlmFailure::Emission(_)));
    assert!(error.is_retryable());
    assert!(
      storage
        .find_active_record("agent", "session", "01JGFJJZ00AAAAAAAAAAAAAAAA",)
        .await
        .expect("storage reads")
        .is_none()
    );
  }
}
