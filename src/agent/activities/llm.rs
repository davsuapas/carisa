//! Activity that runs one completion turn and persists its message.
//!
//! The activity owns the active log storage and the worker-local registry of
//! agent runtimes, exactly like the preamble activity. Its input carries only
//! deterministic identifiers, so a retry writes the same message identifier
//! and the backend deduplicates it.
//!
//! # Streaming and heartbeats
//!
//! The model streams its reply. Text and reasoning fragments go to a
//! [`ChunkSink`]; today that is [`MemorySink`], which only accumulates. A
//! later phase can replace it with a channel that forwards fragments to a
//! caller without touching the activity. The stream loop records a Temporal
//! heartbeat at most every half of the activity heartbeat timeout, starting
//! with the first item, so a stalled provider is detected while the stream is
//! open. This is a cheap local guard: the SDK already throttles heartbeats to
//! `heartbeat_timeout * 0.8`, so it is not the only limit.
//!
//! # A turn is never a tool call
//!
//! The request does not advertise tools, so a response that carries tool calls
//! is a failed turn, not a step of the loop. The activity classifies the reply
//! before appending anything: a turn that fails classification is rejected
//! without retrying and nothing is persisted, because an assistant message
//! with tool calls would leave the history unusable for any later turn.
//!
//! # Failure and idempotency
//!
//! A stream that fails midway writes nothing: the assistant message is only
//! appended after the reply is fully folded and classified. Storage and
//! transport failures are marked retryable according to their own verdicts;
//! an unknown agent and a rejected turn are not. Because the message
//! identifier is deterministic, a retry first checks the active partition
//! and returns the saved result without calling the model again. The result
//! metadata is stored with the message, so a worker crash after the append
//! does not lose usage or the final-message projection. After writing, the
//! storage reports whether that write inserted the message. Only a duplicate
//! write triggers a read-back, so concurrent attempts return the result that
//! won the idempotent insert without adding a read to the normal path.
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
  collections::HashMap,
  fmt,
  sync::Arc,
  time::{Duration, Instant},
};

use async_trait::async_trait;
use futures_util::StreamExt;
use rig_core::{
  completion::{CompletionResponse, Message},
  error::ProviderError,
  streaming::{Item, StreamEvent},
};
use temporalio_sdk::ApplicationFailure;
use temporalio_sdk::activities::{ActivityContext, ActivityError, activities};
use thiserror::Error as ThisError;

use crate::{
  agent::{
    llm::{
      LlmTurnInput, LlmTurnOutput, classify_response, final_message,
      usage_summary,
    },
    runtime::AgentRuntime,
  },
  identity::AgentId,
  memory::session::{
    AppendOutcome, Etiqueta, LogError, LogMessage, LogStorage,
  },
};

/// Destination of streamed text and reasoning fragments.
///
/// The sink is synchronous and cheap: the stream loop must not await while
/// forwarding a fragment.
pub(super) trait ChunkSink: Send {
  /// Receives an answer fragment.
  fn text(&mut self, chunk: &str);

  /// Receives a reasoning fragment.
  fn reasoning(&mut self, chunk: &str);
}

/// Accumulating sink used until a transport forwards fragments.
///
/// It intentionally exposes no public accessor: the completion response is
/// the source of truth for the stored message, so the accumulated text is
/// only inspected by tests today.
#[derive(Debug, Default)]
pub(super) struct MemorySink {
  text: String,
  reasoning: String,
}

impl MemorySink {
  /// Creates an empty accumulator.
  pub(super) const fn new() -> Self {
    Self {
      text: String::new(),
      reasoning: String::new(),
    }
  }

  /// Returns the accumulated answer text.
  #[cfg(test)]
  pub(super) fn text(&self) -> &str {
    &self.text
  }

  /// Returns the accumulated reasoning text.
  #[cfg(test)]
  pub(super) fn reasoning(&self) -> &str {
    &self.reasoning
  }
}

impl ChunkSink for MemorySink {
  fn text(&mut self, chunk: &str) {
    self.text.push_str(chunk);
  }

  fn reasoning(&mut self, chunk: &str) {
    self.reasoning.push_str(chunk);
  }
}

/// Heartbeat boundary, abstracted so tests can run without an activity
/// context.
#[async_trait]
pub(super) trait Heartbeat: Send + Sync {
  /// Records one heartbeat.
  async fn beat(&self) -> Result<(), String>;
}

/// Activity-context heartbeat used by the worker.
pub(super) struct ActivityHeartbeat {
  ctx: ActivityContext,
}

#[async_trait]
impl Heartbeat for ActivityHeartbeat {
  async fn beat(&self) -> Result<(), String> {
    self
      .ctx
      .record_heartbeat(())
      .await
      .map_err(|error| error.to_string())
  }
}

/// Activities that call a completion model.
pub struct LlmActivities {
  storage: Arc<dyn LogStorage>,
  runtimes: Arc<HashMap<AgentId, Arc<AgentRuntime>>>,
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
  ) -> Self {
    Self { storage, runtimes }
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
    sink: &mut impl ChunkSink,
    heartbeat: &impl Heartbeat,
    interval: Duration,
  ) -> Result<LlmTurnOutput, LlmFailure> {
    if let Some(stored) = self
      .storage
      .find_active_message(
        input.agent_id(),
        input.session_id(),
        input.message_id(),
      )
      .await?
    {
      return stored_output(input, &stored);
    }

    let runtime = self.runtimes.get(input.agent_id()).ok_or_else(|| {
      LlmFailure::UnknownAgent {
        agent_id: input.agent_id().to_owned(),
      }
    })?;

    let history = self
      .storage
      .history(input.agent_id(), input.session_id())
      .await?;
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
    let mut stream = runtime.stream_llm(history)?;
    let mut last_heartbeat: Option<Instant> = None;

    while let Some(item) = stream.next().await {
      match item {
        Ok(Item::Event(StreamEvent::Text { text, .. })) => {
          sink.text(&text);
        }
        Ok(Item::Event(StreamEvent::Reasoning { text, .. })) => {
          sink.reasoning(&text);
        }
        Ok(_) => {}
        // A failed reply is reported as-is, without folding it or writing a
        // partial message.
        Err(error) => return Err(LlmFailure::Provider(error)),
      }
      if last_heartbeat.is_none_or(|last| last.elapsed() >= interval) {
        heartbeat
          .beat()
          .await
          .map_err(|message| LlmFailure::Heartbeat { message })?;
        last_heartbeat = Some(Instant::now());
      }
    }

    let response = stream.finish().await?;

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
    let classification = classify_response(response).map_err(|failure| {
      LlmFailure::ContentRejected {
        reason: failure.to_string(),
      }
    })?;
    let usage = usage_summary(&response.usage);

    let output = match response.message() {
      Some(message) => {
        let output = LlmTurnOutput {
          message_id: Some(input.message_id().to_owned()),
          final_message: Some(final_message(response)),
          usage,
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
          .append(input.agent_id(), input.session_id(), vec![log])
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
              .find_active_message(
                input.agent_id(),
                input.session_id(),
                input.message_id(),
              )
              .await?
              .ok_or_else(|| LlmFailure::StoredMessageMissing {
                message_id: input.message_id().to_owned(),
              })?;
            stored_output(input, &stored)?
          }
        }
      }
      None => LlmTurnOutput {
        message_id: None,
        final_message: None,
        usage,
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

/// Reconstructs an LLM activity result from its persisted message.
#[expect(
  clippy::result_large_err,
  reason = "the failure mirrors rig's ProviderError and is converted into a \
            Temporal failure at the activity boundary"
)]
fn stored_output(
  input: &LlmTurnInput,
  stored: &LogMessage,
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
  let output: LlmTurnOutput =
    serde_json::from_str(serialized).map_err(LogError::from)?;
  if output.message_id.as_deref() != Some(input.message_id())
    || output.final_message.is_none()
  {
    return Err(LlmFailure::StoredOutputMismatch {
      message_id: input.message_id().to_owned(),
    });
  }

  Ok(output)
}

#[activities]
impl LlmActivities {
  /// Runs one completion turn.
  ///
  /// The message identifier arrives in the input, so retries are idempotent.
  /// A stream error never leaves a partial assistant message in the log, and a
  /// turn that requests tools fails without persisting anything.
  ///
  /// # Errors
  ///
  /// Returns a retryable activity failure for transport and storage failures,
  /// and a non-retryable one when the agent is not registered, the turn is
  /// rejected, or a stored message has no recoverable result metadata.
  #[activity]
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
    let mut sink = MemorySink::new();
    let heartbeat = ActivityHeartbeat { ctx };

    match self
      .call_llm_inner(&input, attempt, &mut sink, &heartbeat, interval)
      .await
    {
      Ok(output) => Ok(output),
      Err(error) => {
        tracing::error!(
          agent_id = input.agent_id(),
          session_id = input.session_id(),
          run_id = input.run_id(),
          turn = input.turn(),
          iteration = input.iteration(),
          attempt,
          error = %error,
          retryable = error.is_retryable(),
          "completion turn failed"
        );
        Err(error.into_activity_error())
      }
    }
  }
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
  /// The provider failed, filtered, or aborted the turn, or requested tools
  /// this loop never advertises.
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
}

impl From<String> for LlmFailure {
  fn from(message: String) -> Self {
    Self::Heartbeat { message }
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
      | Self::StoredOutputMissing { .. }
      | Self::StoredOutputMismatch { .. }
      | Self::AppendOutcomeMismatch { .. } => false,
      Self::Provider(error) => error.is_retryable(),
      Self::Heartbeat { .. } | Self::StoredMessageMissing { .. } => true,
      Self::Storage(error) => !matches!(
        error,
        LogError::Json { .. }
          | LogError::Compression { .. }
          | LogError::Decompression { .. }
          | LogError::InvalidBatchIndex { .. }
      ),
    }
  }

  /// Converts the failure into a Temporal activity error.
  fn into_activity_error(self) -> ActivityError {
    let retryable = self.is_retryable();
    let failure = if retryable {
      ApplicationFailure::new(self)
    } else {
      ApplicationFailure::non_retryable(self)
    };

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
      message::{AssistantContent, AssistantMessage},
    },
    test_utils::{MockCompletionModel, MockError, MockStreamEvent},
  };

  use super::*;
  use crate::{
    AgentBuilder,
    agent::config::Generation,
    memory::session::{StoredLogMessage, inmemory::InMemoryLogStorage},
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

  fn activities_with_storage(
    model: &MockCompletionModel,
    storage: Arc<dyn LogStorage>,
  ) -> LlmActivities {
    let runtimes =
      HashMap::from([("agent".to_owned(), runtime("agent", model))]);

    LlmActivities::new(storage, Arc::new(runtimes))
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
      messages: Vec<LogMessage>,
    ) -> Result<Vec<AppendOutcome>, LogError> {
      self.inner.append(agent_id, session_id, messages).await
    }

    async fn find_active_message(
      &self,
      agent_id: &str,
      session_id: &str,
      message_id: &str,
    ) -> Result<Option<LogMessage>, LogError> {
      let lookup = self.lookups.fetch_add(1, Ordering::Relaxed);
      if self.miss_first_lookup && lookup == 0 {
        return Ok(None);
      }

      self
        .inner
        .find_active_message(agent_id, session_id, message_id)
        .await
    }

    async fn history(
      &self,
      agent_id: &str,
      session_id: &str,
    ) -> Result<Vec<Message>, LogError> {
      self.inner.history(agent_id, session_id).await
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

  async fn stored(activities: &LlmActivities) -> Vec<Message> {
    activities
      .storage
      .history("agent", "session")
      .await
      .expect("history reads")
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
    let mut sink = MemorySink::new();
    let heartbeat = CountingHeartbeat::default();

    // Act
    let output = activities
      .call_llm_inner(&input(), 1, &mut sink, &heartbeat, Duration::ZERO)
      .await
      .expect("the turn succeeds");

    // Assert
    assert_eq!(sink.text(), "hello world");
    assert_eq!(sink.reasoning(), "thinking");
    assert_eq!(
      output
        .final_message
        .as_ref()
        .map(|message| message.text.as_str()),
      Some("hello world")
    );
    assert_eq!(output.usage.input_tokens, Some(4));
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
      final_message: Some(crate::agent::llm::FinalMessage {
        text: "persisted winner".to_owned(),
        reasoning: None,
      }),
      usage: crate::agent::llm::UsageSummary {
        input_tokens: Some(99),
        ..Default::default()
      },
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
      .append("agent", "session", vec![saved])
      .await
      .expect("concurrent attempt already wrote the message");
    let lookups = Arc::new(AtomicUsize::new(0));
    let storage = Arc::new(LookupTrackingStorage {
      inner,
      lookups: Arc::clone(&lookups),
      miss_first_lookup: true,
    });
    let activities = activities_with_storage(&model, storage);
    let mut sink = MemorySink::new();
    let heartbeat = CountingHeartbeat::default();

    let output = activities
      .call_llm_inner(&input(), 2, &mut sink, &heartbeat, Duration::ZERO)
      .await
      .expect("the duplicate append recovers the winning output");

    assert_eq!(output, winner);
    assert_eq!(lookups.load(Ordering::Relaxed), 2);
    assert_eq!(model.requests().len(), 1);
  }

  #[tokio::test]
  async fn a_stream_failure_leaves_no_partial_message() {
    // Arrange
    let model = stream_model([vec![
      MockStreamEvent::text("partial"),
      MockStreamEvent::error("boom"),
    ]]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let mut sink = MemorySink::new();
    let heartbeat = CountingHeartbeat::default();

    // Act
    let result = activities
      .call_llm_inner(&input(), 1, &mut sink, &heartbeat, Duration::ZERO)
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
    let mut sink = MemorySink::new();
    let heartbeat = CountingHeartbeat::default();

    // Act
    activities
      .call_llm_inner(&input(), 1, &mut sink, &heartbeat, Duration::ZERO)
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
    let mut sink = MemorySink::new();
    let heartbeat = CountingHeartbeat::default();

    // Act: a long interval lets only the first item beat.
    activities
      .call_llm_inner(
        &input(),
        1,
        &mut sink,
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
    let mut sink = MemorySink::new();
    let heartbeat = CountingHeartbeat::default();

    // Act
    let first = activities
      .call_llm_inner(&input(), 1, &mut sink, &heartbeat, Duration::ZERO)
      .await;
    let second = activities
      .call_llm_inner(&input(), 2, &mut sink, &heartbeat, Duration::ZERO)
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
    let mut sink = MemorySink::new();
    let heartbeat = CountingHeartbeat::default();

    // Act
    let failure = activities
      .call_llm_inner(&input(), 1, &mut sink, &heartbeat, Duration::ZERO)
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
  async fn a_tool_call_turn_fails_and_stores_nothing() {
    // Arrange
    let model = stream_model([vec![
      MockStreamEvent::tool_call(
        "call-1",
        "search",
        serde_json::json!({"q": "rust"}),
      ),
      MockStreamEvent::final_response_with_default_usage(),
    ]]);
    let activities = activities(&model, Arc::new(InMemoryLogStorage::new()));
    let mut sink = MemorySink::new();
    let heartbeat = CountingHeartbeat::default();

    // Act
    let failure = activities
      .call_llm_inner(&input(), 1, &mut sink, &heartbeat, Duration::ZERO)
      .await
      .expect_err("a tool call is never a valid turn");

    // Assert: non-retryable, and the history stays empty so no future turn
    // replays an assistant message that requests tools.
    assert!(!failure.is_retryable());
    let error = failure.into_activity_error();
    match error {
      ActivityError::Application(failure) => {
        assert!(failure.is_non_retryable());
      }
      other => panic!("unexpected activity error: {other:?}"),
    }
    assert_eq!(stored(&activities).await.len(), 0);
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
        vec![LogMessage::new(
          "agent",
          "session",
          Message::user("question"),
        )],
      )
      .await
      .expect("the session stores the question");
    let activities = activities(&model, storage);
    let mut sink = MemorySink::new();
    let heartbeat = CountingHeartbeat::default();

    // Act
    activities
      .call_llm_inner(&input(), 1, &mut sink, &heartbeat, Duration::ZERO)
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
    let mut sink = MemorySink::new();
    let heartbeat = CountingHeartbeat::default();

    // Act
    let first_output = activities
      .call_llm_inner(&input(), 1, &mut sink, &heartbeat, Duration::ZERO)
      .await
      .expect("the first attempt succeeds");
    let replayed_output = activities
      .call_llm_inner(&input(), 2, &mut sink, &heartbeat, Duration::ZERO)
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
    let recovered_output: LlmTurnOutput = serde_json::from_str(
      stored_log
        .completion_output()
        .expect("completion output is persisted"),
    )
    .expect("completion output decodes");
    assert_eq!(recovered_output, first_output);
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
        vec![LogMessage::new_with_id(
          "agent",
          "session",
          Message::Assistant(AssistantMessage::new(vec![
            AssistantContent::text("previous answer"),
          ])),
          input().message_id(),
        )],
      )
      .await
      .expect("pre-existing message is stored");
    let activities = activities(&model, storage);
    let mut sink = MemorySink::new();
    let heartbeat = CountingHeartbeat::default();

    let error = activities
      .call_llm_inner(&input(), 2, &mut sink, &heartbeat, Duration::ZERO)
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
        vec![LogMessage::new(
          "agent",
          "session",
          Message::user("SENSITIVE-PROMPT"),
        )],
      )
      .await
      .expect("the session stores the prompt");
    let activities = activities(&model, storage);
    let mut sink = MemorySink::new();
    let heartbeat = CountingHeartbeat::default();

    // Act
    activities
      .call_llm_inner(&input(), 1, &mut sink, &heartbeat, Duration::ZERO)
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
    let mut sink = MemorySink::new();
    let heartbeat = CountingHeartbeat::default();

    // Act
    activities
      .call_llm_inner(&input(), 1, &mut sink, &heartbeat, Duration::ZERO)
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
}
