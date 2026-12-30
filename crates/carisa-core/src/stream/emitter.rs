//! Envelope construction, complete emission, and chunked streams.
//!
//! This module owns the public message contracts — [`MessageSink`],
//! [`Envelope`], [`Source`], [`Link`]/[`LinkKind`], [`Chunk`]/[`Phase`],
//! [`SendError`], [`EmitCause`], [`EmitError`], [`EmitOptions`], and
//! [`StreamOptions`] — together with [`Emitter`], [`StreamEmitter`], and
//! [`StartedStream`].
//!
//! # Behavior
//!
//! ## Complete emission
//!
//! An [`Emitter`] clones cheaply through an `Arc` and is `Send + Sync`. Each
//! call serializes the typed body once into `serde_json::Value`, builds the
//! envelope once with the source and logical position fixed by the execution
//! context, and passes that envelope by reference to every retry. No labels,
//! identifiers, or envelopes are rebuilt on retries, and the body is never
//! cloned between attempts.
//!
//! ## Chunked streams
//!
//! A chunked stream derives one stable `stream_id` before opening. `Start`
//! must be confirmed before any `Delta` is attempted, each chunk has its own
//! window and heartbeat, and retries reuse the chunk index, attempt, and
//! `event_id`. A failed chunk poisons the stream: further `delta` calls and
//! `finish` return the stored error without sending, and only `fail` may try
//! an `Error` chunk as a best effort. A stream is complete only after a
//! confirmed `End`.
//!
//! ## Failures and logging
//!
//! A failure that ends an emission is logged once with correlation metadata
//! and classification only, never with the body.
//!
//! # Limits
//!
//! A stream or chunk counter that exhausts its 32-bit identity range returns
//! [`EmitError::IdentityExhausted`].
//!
//! # Invariants
//!
//! - **Invariant: Emission context is immutable to emitting code.**
//!   Construction of [`Emitter`] and `EmissionContext` is crate-private.
//!   Emitting code supplies only the `kind`, the body, and [`EmitOptions`];
//!   `source` and `occurred_at` are fixed by the context.

#![expect(
  clippy::redundant_pub_crate,
  reason = "the submodule stays crate-private while runtimes consume its \
            crate-internal contracts"
)]

use std::{
  collections::{BTreeMap, HashMap},
  fmt,
  sync::{Arc, Mutex, OnceLock},
  time::Duration,
};

use async_trait::async_trait;
use derive_builder::Builder;
use serde::{Deserialize, Serialize};
use thiserror::Error as ThisError;
use tokio::time::Instant;

use super::{
  identity::{self, Attempt, EventId, Position, StreamId},
  retry::{
    Clock, HeartbeatConfig, ResolvedStreamConfig, RetryFailure, RetryPolicy,
    RetryRequest, RetryWindow,
  },
};

/// Envelope format version fixed by the contract.
const SPEC_VERSION: u32 = 1;
/// Schema version used when the emitter does not set one.
const DEFAULT_SCHEMA_VERSION: u32 = 1;

/// Destination of channel messages.
///
/// `send` returns `Ok(())` only after the connected system confirmed
/// acceptance according to its durability configuration; buffering in a local
/// queue is not confirmation. Preserve chunk order per `stream_id` and use it
/// as the partition key when supported; keep internal retries bounded by the
/// emitter window. See the sink consumer guide in [`crate::stream`].
#[async_trait]
pub trait MessageSink: Send + Sync {
  /// Sends one envelope and waits for confirmation or a classified failure.
  async fn send(&self, envelope: &Envelope) -> Result<(), SendError>;
}

/// Shared no-op sink used when a platform configures no sink.
///
/// Emissions through it are accepted and discarded without error, so a
/// platform without a configured sink keeps working as before.
pub(crate) fn noop_sink() -> Arc<dyn MessageSink> {
  static NOOP: OnceLock<Arc<dyn MessageSink>> = OnceLock::new();
  Arc::clone(NOOP.get_or_init(|| {
    let sink: Arc<dyn MessageSink> = Arc::new(NoopSink);
    sink
  }))
}

/// Sink that accepts and discards every envelope.
struct NoopSink;

#[async_trait]
impl MessageSink for NoopSink {
  async fn send(&self, _envelope: &Envelope) -> Result<(), SendError> {
    Ok(())
  }
}

/// Identity of the agent execution that emitted a message.
///
/// It contains no platform identity because a platform is only configuration
/// and two platforms may share a sink.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
  agent_id: String,
  session_id: String,
}

impl Source {
  /// Builds a source from the execution context identifiers.
  pub(crate) fn new(
    agent_id: impl Into<String>,
    session_id: impl Into<String>,
  ) -> Self {
    Self {
      agent_id: agent_id.into(),
      session_id: session_id.into(),
    }
  }

  /// Returns the agent identifier.
  pub fn agent_id(&self) -> &str {
    &self.agent_id
  }

  /// Returns the session identifier.
  pub fn session_id(&self) -> &str {
    &self.session_id
  }
}

/// Relation between a message and another entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LinkKind {
  /// Direct parent of the message.
  Parent,
  /// Entity whose processing caused the message.
  CausedBy,
  /// Entity the message replies to.
  ReplyTo,
  /// Larger process the message belongs to.
  PartOf,
}

/// Typed link to another agent, message, call, or future protocol entity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
  kind: LinkKind,
  target: String,
}

impl Link {
  /// Builds a link with an explicit relation kind and target identifier.
  pub fn new(kind: LinkKind, target: impl Into<String>) -> Self {
    Self {
      kind,
      target: target.into(),
    }
  }

  /// Returns the relation kind.
  pub const fn kind(&self) -> LinkKind {
    self.kind
  }

  /// Returns the target identifier.
  pub fn target(&self) -> &str {
    &self.target
  }
}

/// Position of a chunk inside its stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Phase {
  /// Opens the stream.
  Start,
  /// Carries one content fragment in the body.
  Delta,
  /// Closes the stream successfully.
  End,
  /// Reports a failed stream close.
  Error,
}

/// Chunk metadata carried by a chunked envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chunk {
  stream_id: StreamId,
  phase: Phase,
  index: u32,
  attempt: Attempt,
}

impl Chunk {
  /// Builds chunk metadata for one stream phase.
  pub(crate) const fn new(
    stream_id: StreamId,
    phase: Phase,
    index: u32,
    attempt: Attempt,
  ) -> Self {
    Self {
      stream_id,
      phase,
      index,
      attempt,
    }
  }

  /// Returns the stream identifier.
  pub const fn stream_id(&self) -> &StreamId {
    &self.stream_id
  }

  /// Returns the stream phase.
  pub const fn phase(&self) -> Phase {
    self.phase
  }

  /// Returns the zero-based chunk index.
  pub const fn index(&self) -> u32 {
    self.index
  }

  /// Returns the generation pair of the chunk.
  pub const fn attempt(&self) -> Attempt {
    self.attempt
  }
}

/// Common envelope of every channel message.
///
/// Construction is crate-private so the source, fixed spec version, and
/// deterministic `event_id` cannot be forged. The body is typed while
/// building the message and travels as `serde_json::Value`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope<T = serde_json::Value> {
  spec_version: u32,
  event_id: EventId,
  kind: String,
  schema_version: u32,
  occurred_at: u64,
  source: Source,
  correlation_id: String,
  links: Vec<Link>,
  chunk: Option<Chunk>,
  labels: BTreeMap<String, String>,
  body: T,
}

/// Parts used by the crate to assemble an [`Envelope`].
pub(crate) struct EnvelopeDraft<T> {
  pub(crate) event_id: EventId,
  pub(crate) kind: String,
  pub(crate) schema_version: u32,
  pub(crate) occurred_at: u64,
  pub(crate) source: Source,
  pub(crate) correlation_id: String,
  pub(crate) links: Vec<Link>,
  pub(crate) chunk: Option<Chunk>,
  pub(crate) labels: BTreeMap<String, String>,
  pub(crate) body: T,
}

impl<T> Envelope<T> {
  /// Assembles an envelope from private crate parts.
  pub(crate) fn from_draft(draft: EnvelopeDraft<T>) -> Self {
    Self {
      spec_version: SPEC_VERSION,
      event_id: draft.event_id,
      kind: draft.kind,
      schema_version: draft.schema_version,
      occurred_at: draft.occurred_at,
      source: draft.source,
      correlation_id: draft.correlation_id,
      links: draft.links,
      chunk: draft.chunk,
      labels: draft.labels,
      body: draft.body,
    }
  }

  /// Returns the fixed envelope format version.
  pub const fn spec_version(&self) -> u32 {
    self.spec_version
  }

  /// Returns the deterministic event identifier.
  pub const fn event_id(&self) -> &EventId {
    &self.event_id
  }

  /// Returns the open message kind.
  pub fn kind(&self) -> &str {
    &self.kind
  }

  /// Returns the body schema version.
  pub const fn schema_version(&self) -> u32 {
    self.schema_version
  }

  /// Returns the occurrence time in Unix epoch milliseconds.
  pub const fn occurred_at(&self) -> u64 {
    self.occurred_at
  }

  /// Returns the source fixed by the execution context.
  pub const fn source(&self) -> &Source {
    &self.source
  }

  /// Returns the correlation identifier.
  pub fn correlation_id(&self) -> &str {
    &self.correlation_id
  }

  /// Returns the typed links to other entities.
  pub fn links(&self) -> &[Link] {
    &self.links
  }

  /// Returns the chunk metadata, or `None` for a complete message.
  pub const fn chunk(&self) -> Option<&Chunk> {
    self.chunk.as_ref()
  }

  /// Returns the opaque routing and filtering labels.
  pub const fn labels(&self) -> &BTreeMap<String, String> {
    &self.labels
  }

  /// Returns the message body.
  pub const fn body(&self) -> &T {
    &self.body
  }
}

/// Failure returned by a [`MessageSink`] implementation.
///
/// The value only classifies the failure; the channel never inspects
/// transport-specific details. Traceability of a concrete transport belongs
/// to the sink implementation.
#[derive(Debug, Clone, PartialEq, Eq, ThisError, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
#[non_exhaustive]
pub enum SendError {
  /// The sink could not confirm acceptance and the send may be retried.
  #[error("retryable sink error: {message}")]
  Retryable {
    /// Local diagnostic from the sink.
    message: String,
  },
  /// The sink rejected the message and retrying cannot help.
  #[error("permanent sink error: {message}")]
  Permanent {
    /// Local diagnostic from the sink.
    message: String,
  },
}

/// Cause of an unconfirmed emission.
#[derive(Debug, Clone, PartialEq, Eq, ThisError, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
#[non_exhaustive]
pub enum EmitCause {
  /// The body could not be serialized before the first attempt.
  #[error("serialization failed: {0}")]
  Serialization(String),
  /// The sink failed or rejected the send.
  #[error("sink failed: {0}")]
  Sink(#[from] SendError),
  /// No useful activity budget remained to start or schedule a send.
  #[error("activity budget exhausted")]
  BudgetExhausted,
}

/// Error returned when an emission is not confirmed.
#[derive(Debug, Clone, PartialEq, Eq, ThisError, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
#[non_exhaustive]
pub enum EmitError {
  /// The send was not confirmed; the message may still have been delivered.
  #[error("message {event_id} was not confirmed: {last_error}")]
  Unconfirmed {
    /// Identifier of the unconfirmed event.
    event_id: EventId,
    /// Cause that ended the send.
    last_error: EmitCause,
  },
  /// Recording a heartbeat failed with an infrastructure error.
  #[error("heartbeat failed: {message}")]
  Heartbeat {
    /// Diagnostic returned by the heartbeat implementation.
    message: String,
  },
  /// A stream or chunk counter exhausted its 32-bit identity range.
  #[error("stream identity exhausted")]
  IdentityExhausted,
}

/// Options for one complete emission.
///
/// Every field is optional and has a default: `schema_version` is 1,
/// `correlation_id` defaults to the session identifier when the envelope is
/// built, `key` stays absent, `links` and `labels` stay empty, and `window`
/// uses the emitter's configured policy. `source` and `occurred_at` are not
/// accepted here; the execution context owns them.
#[derive(Debug, Clone, PartialEq, Eq, Builder)]
#[builder(pattern = "owned", derive(Debug, Clone))]
pub struct EmitOptions {
  /// Optional key distinguishing emissions with the same position and kind.
  #[builder(default, setter(into, strip_option))]
  key: Option<String>,
  /// Version of the body schema.
  #[builder(default = "DEFAULT_SCHEMA_VERSION")]
  schema_version: u32,
  /// Optional correlation override; defaults to the source session.
  #[builder(default, setter(into, strip_option))]
  correlation_id: Option<String>,
  /// Typed relations to other entities.
  #[builder(default)]
  links: Vec<Link>,
  /// Opaque routing and filtering labels.
  #[builder(default)]
  labels: BTreeMap<String, String>,
  /// Optional per-emission window override; defaults to the policy window.
  #[builder(default, setter(strip_option))]
  window: Option<RetryWindow>,
}

impl Default for EmitOptions {
  fn default() -> Self {
    Self {
      key: None,
      schema_version: DEFAULT_SCHEMA_VERSION,
      correlation_id: None,
      links: Vec::new(),
      labels: BTreeMap::new(),
      window: None,
    }
  }
}

impl EmitOptions {
  /// Creates an emission-options value with all defaults.
  pub fn new() -> Self {
    Self::default()
  }

  /// Returns the optional key.
  pub fn key(&self) -> Option<&str> {
    self.key.as_deref()
  }

  /// Returns the body schema version.
  pub const fn schema_version(&self) -> u32 {
    self.schema_version
  }

  /// Returns the optional correlation override.
  pub fn correlation_id(&self) -> Option<&str> {
    self.correlation_id.as_deref()
  }

  /// Returns the typed links.
  pub fn links(&self) -> &[Link] {
    &self.links
  }

  /// Returns the opaque labels.
  pub const fn labels(&self) -> &BTreeMap<String, String> {
    &self.labels
  }

  /// Returns the optional per-emission window override.
  pub const fn window(&self) -> Option<RetryWindow> {
    self.window
  }
}

/// Options for one chunked stream.
///
/// The fields mirror [`EmitOptions`]: every value is optional and has a
/// default, and `source` and `occurred_at` are never accepted because the
/// execution context fixes them. When both the explicit `key` argument of
/// [`Emitter::stream`] and this value carry a key, the explicit argument wins.
#[derive(Debug, Clone, PartialEq, Eq, Builder)]
#[builder(pattern = "owned", derive(Debug, Clone))]
pub struct StreamOptions {
  /// Optional key distinguishing streams with the same kind.
  #[builder(default, setter(into, strip_option))]
  key: Option<String>,
  /// Version of the body schema.
  #[builder(default = "DEFAULT_SCHEMA_VERSION")]
  schema_version: u32,
  /// Optional correlation override; defaults to the source session.
  #[builder(default, setter(into, strip_option))]
  correlation_id: Option<String>,
  /// Typed relations to other entities.
  #[builder(default)]
  links: Vec<Link>,
  /// Opaque routing and filtering labels.
  #[builder(default)]
  labels: BTreeMap<String, String>,
  /// Optional per-stream maximum window; defaults to the policy window.
  #[builder(default, setter(strip_option))]
  window: Option<RetryWindow>,
}

impl Default for StreamOptions {
  fn default() -> Self {
    Self {
      key: None,
      schema_version: DEFAULT_SCHEMA_VERSION,
      correlation_id: None,
      links: Vec::new(),
      labels: BTreeMap::new(),
      window: None,
    }
  }
}

impl StreamOptions {
  /// Creates stream options with all defaults.
  pub fn new() -> Self {
    Self::default()
  }

  /// Returns the optional stream key.
  pub fn key(&self) -> Option<&str> {
    self.key.as_deref()
  }

  /// Returns the body schema version.
  pub const fn schema_version(&self) -> u32 {
    self.schema_version
  }

  /// Returns the optional correlation override.
  pub fn correlation_id(&self) -> Option<&str> {
    self.correlation_id.as_deref()
  }

  /// Returns the typed links.
  pub fn links(&self) -> &[Link] {
    &self.links
  }

  /// Returns the opaque labels.
  pub const fn labels(&self) -> &BTreeMap<String, String> {
    &self.labels
  }

  /// Returns the optional per-stream window override.
  pub const fn window(&self) -> Option<RetryWindow> {
    self.window
  }
}

/// Execution-context facts required to build and emit messages.
///
/// The context fixes the source, logical position, activity attempt, clock,
/// activity deadline and start-to-close timeout used for the derived margin,
/// and the configured heartbeat. It is constructed only inside the crate by
/// the runtime that owns the activity or tool call.
pub(crate) struct EmissionContext {
  pub(crate) source: Source,
  pub(crate) position: Position,
  pub(crate) activity_attempt: u32,
  pub(crate) clock: Arc<dyn Clock>,
  pub(crate) deadline: Instant,
  pub(crate) start_to_close: Duration,
  pub(crate) heartbeat: Option<HeartbeatConfig>,
}

/// Shared interior of an [`Emitter`].
struct EmitterInner {
  sink: Arc<dyn MessageSink>,
  policy: RetryPolicy,
  kind_windows: BTreeMap<String, RetryWindow>,
  context: EmissionContext,
  stream_generations: Mutex<HashMap<StreamId, u32>>,
}

/// Emitter bound to one execution context and one sink.
///
/// Cloning is cheap and shares the same sink, configuration, and context.
/// Each call owns its serialized envelope and lends it to every retry. See
/// the emitter guide in [`crate::stream`] for configuration, contexts,
/// complete and chunked emission, effective windows, identifiers, and errors.
#[derive(Clone)]
pub struct Emitter {
  inner: Arc<EmitterInner>,
}

impl fmt::Debug for Emitter {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("Emitter")
      .field("policy", &self.inner.policy)
      .finish_non_exhaustive()
  }
}

impl Emitter {
  /// Builds an emitter from its sink, policy, and execution context.
  pub(crate) fn new(
    sink: Arc<dyn MessageSink>,
    policy: RetryPolicy,
    context: EmissionContext,
  ) -> Self {
    Self {
      inner: Arc::new(EmitterInner {
        sink,
        policy,
        kind_windows: BTreeMap::new(),
        context,
        stream_generations: Mutex::new(HashMap::new()),
      }),
    }
  }

  /// Builds an emitter from the shared runtime sink and configuration.
  pub(crate) fn from_config(
    sink: Arc<dyn MessageSink>,
    config: &ResolvedStreamConfig,
    context: EmissionContext,
  ) -> Self {
    Self {
      inner: Arc::new(EmitterInner {
        sink,
        policy: config.policy().clone(),
        kind_windows: config.kind_windows().clone(),
        context,
        stream_generations: Mutex::new(HashMap::new()),
      }),
    }
  }

  /// Resolves the window for one kind, honoring an explicit override first.
  fn resolve_window(
    &self,
    kind: &str,
    override_window: Option<RetryWindow>,
  ) -> RetryWindow {
    override_window.unwrap_or_else(|| {
      self
        .inner
        .kind_windows
        .get(kind)
        .copied()
        .unwrap_or_else(|| self.inner.policy.window())
    })
  }

  /// Builds an emitter backed by the no-op sink for unit tests.
  #[cfg(test)]
  pub(crate) fn test_emitter() -> Self {
    let context = EmissionContext {
      source: Source::new("test-agent", "test-session"),
      position: Position::Activity {
        message_id: "test-message".to_owned(),
        call_id: None,
      },
      activity_attempt: 1,
      clock: Arc::new(super::retry::SystemClock),
      deadline: Instant::now()
        .checked_add(Duration::from_secs(60))
        .unwrap_or_else(Instant::now),
      start_to_close: Duration::from_secs(60),
      heartbeat: None,
    };
    Self::new(noop_sink(), RetryPolicy::default(), context)
  }

  /// Emits one complete message and waits for confirmation.
  ///
  /// The body is serialized once before the first attempt. The emitter retries
  /// only retryable sink failures, using the same envelope and `event_id`,
  /// until the effective window ends. Permanent failures and serialization
  /// failures return immediately without waiting. A heartbeat failure returns
  /// [`EmitError::Heartbeat`] instead of an unconfirmed send.
  ///
  /// # Errors
  ///
  /// [`EmitError::Unconfirmed`] when the send is not confirmed within the
  /// effective window, the sink returns a permanent error, or the body cannot
  /// be serialized. [`EmitError::Heartbeat`] when the configured heartbeat
  /// fails while waiting.
  pub async fn emit<B: Serialize>(
    &self,
    kind: &str,
    body: B,
    options: EmitOptions,
  ) -> Result<(), EmitError> {
    let inner = &*self.inner;
    let context = &inner.context;
    let EmitOptions {
      key,
      schema_version,
      correlation_id,
      links,
      labels,
      window,
    } = options;
    let event_id = identity::complete_event_id(
      &context.source,
      &context.position,
      kind,
      key.as_deref(),
    );

    let body = match serde_json::to_value(body) {
      Ok(body) => body,
      Err(error) => {
        let cause = EmitCause::Serialization(error.to_string());
        log_failure(context, &event_id, kind, classification(&cause));
        return Err(EmitError::Unconfirmed {
          event_id,
          last_error: cause,
        });
      }
    };

    let correlation_id =
      correlation_id.unwrap_or_else(|| context.source.session_id().to_owned());
    let envelope = Envelope::from_draft(EnvelopeDraft {
      event_id: event_id.clone(),
      kind: kind.to_owned(),
      schema_version,
      occurred_at: context.clock.unix_millis(),
      source: context.source.clone(),
      correlation_id,
      links,
      chunk: None,
      labels,
      body,
    });

    let window = self.resolve_window(kind, window);
    self.send_envelope(kind, &event_id, &envelope, window).await
  }

  /// Prepares one chunked stream with a stable stream identity.
  ///
  /// The stream identifier depends on the source, `kind`, and the optional
  /// key; the attempt starts at the activity attempt and local generation 0.
  /// Reopening the same key through the same emitter advances the local
  /// generation, so a repeated generation always has a greater attempt.
  #[must_use]
  pub fn stream(
    &self,
    kind: &str,
    key: Option<&str>,
    options: StreamOptions,
  ) -> StreamEmitter {
    let inner = &*self.inner;
    let context = &inner.context;
    let StreamOptions {
      key: option_key,
      schema_version,
      correlation_id,
      links,
      labels,
      window,
    } = options;
    let key = key.or(option_key.as_deref());
    let stream_id = identity::positioned_stream_id(
      &context.source,
      &context.position,
      kind,
      key,
    );
    let generation = {
      let mut generations = inner
        .stream_generations
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      let entry = generations.entry(stream_id.clone()).or_insert(0);
      let generation = *entry;
      if let Some(next) = generation.checked_add(1) {
        *entry = next;
      } else {
        drop(generations);
        return StreamEmitter {
          state: StreamState {
            emitter: self.clone(),
            kind: kind.to_owned(),
            stream_id,
            attempt: Attempt::new(context.activity_attempt, u32::MAX),
            schema_version,
            correlation_id,
            links,
            labels,
            window,
          },
          identity_error: Some(EmitError::IdentityExhausted),
        };
      }
      drop(generations);
      generation
    };
    let attempt = Attempt::new(context.activity_attempt, generation);
    StreamEmitter {
      state: StreamState {
        emitter: self.clone(),
        kind: kind.to_owned(),
        stream_id,
        attempt,
        schema_version,
        correlation_id,
        links,
        labels,
        window,
      },
      identity_error: None,
    }
  }

  /// Sends one already-built envelope with its window inside this context.
  async fn send_envelope(
    &self,
    kind: &str,
    event_id: &EventId,
    envelope: &Envelope,
    window: RetryWindow,
  ) -> Result<(), EmitError> {
    let inner = &*self.inner;
    let context = &inner.context;
    let request = RetryRequest {
      sink: inner.sink.as_ref(),
      envelope,
      policy: &inner.policy,
      window,
      deadline: context.deadline,
      start_to_close: context.start_to_close,
      clock: context.clock.as_ref(),
      heartbeat: context.heartbeat.as_ref(),
    };

    match super::retry::execute(request).await {
      Ok(()) => Ok(()),
      Err(RetryFailure::Unconfirmed(cause)) => {
        log_failure(context, event_id, kind, classification(&cause));
        Err(EmitError::Unconfirmed {
          event_id: event_id.clone(),
          last_error: cause,
        })
      }
      Err(RetryFailure::Heartbeat(message)) => {
        log_failure(context, event_id, kind, "heartbeat");
        Err(EmitError::Heartbeat { message })
      }
    }
  }

  /// Publishes an envelope that was already built and identified elsewhere.
  ///
  /// Used by the workflow publishing activity: the workflow owns identity,
  /// serialization, and time, while the activity only applies the effective
  /// window and retries against its sink.
  pub(crate) async fn publish_envelope(
    &self,
    envelope: &Envelope,
    kind: &str,
    window: RetryWindow,
  ) -> Result<(), EmitError> {
    self
      .send_envelope(kind, envelope.event_id(), envelope, window)
      .await
  }
}

/// Shared immutable channel runtime injected into emitting activities.
#[derive(Clone)]
pub(crate) struct StreamRuntime {
  sink: Arc<dyn MessageSink>,
  config: ResolvedStreamConfig,
}

impl fmt::Debug for StreamRuntime {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("StreamRuntime")
      .field("sink", &"Arc<dyn MessageSink>")
      .field("config", &self.config)
      .finish()
  }
}

impl StreamRuntime {
  /// Builds a runtime from the platform sink and validated configuration.
  pub(crate) fn new(
    sink: Arc<dyn MessageSink>,
    config: ResolvedStreamConfig,
  ) -> Self {
    Self { sink, config }
  }

  /// Builds an emitter bound to one execution context.
  pub(crate) fn emitter(&self, context: EmissionContext) -> Emitter {
    Emitter::from_config(Arc::clone(&self.sink), &self.config, context)
  }

  /// Returns the shared sink.
  pub(crate) fn sink(&self) -> &Arc<dyn MessageSink> {
    &self.sink
  }

  /// Builds a no-op runtime for unit tests.
  #[cfg(test)]
  pub(crate) fn test_runtime() -> Self {
    Self::new(noop_sink(), ResolvedStreamConfig::default())
  }
}

/// Builds one complete envelope with deterministic workflow identity.
///
/// The workflow supplies replay-safe time and its emission position; the
/// activity receiving this envelope never reserializes the body or recomputes
/// the identifier.
#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "workflow publishing builds identified envelopes for tests until \
              concrete system events exist"
  )
)]
pub(crate) fn build_complete_envelope(
  source: Source,
  position: &Position,
  kind: &str,
  body: serde_json::Value,
  occurred_at: u64,
  options: EmitOptions,
) -> Envelope {
  let EmitOptions {
    key,
    schema_version,
    correlation_id,
    links,
    labels,
    window: _,
  } = options;
  let event_id =
    identity::complete_event_id(&source, position, kind, key.as_deref());
  let correlation_id =
    correlation_id.unwrap_or_else(|| source.session_id().to_owned());
  Envelope::from_draft(EnvelopeDraft {
    event_id,
    kind: kind.to_owned(),
    schema_version,
    occurred_at,
    source,
    correlation_id,
    links,
    chunk: None,
    labels,
    body,
  })
}

/// Immutable identity and metadata shared by all chunks of one stream.
#[derive(Debug)]
struct StreamState {
  emitter: Emitter,
  kind: String,
  stream_id: StreamId,
  attempt: Attempt,
  schema_version: u32,
  correlation_id: Option<String>,
  links: Vec<Link>,
  labels: BTreeMap<String, String>,
  window: Option<RetryWindow>,
}

impl StreamState {
  /// Serializes one chunk body once and sends the chunk with its own window.
  async fn send_chunk<B: Serialize>(
    &self,
    phase: Phase,
    index: u32,
    body: B,
  ) -> Result<(), EmitError> {
    let inner = &*self.emitter.inner;
    let context = &inner.context;
    let event_id = identity::chunk_event_id(
      &context.source,
      &self.stream_id,
      self.attempt,
      phase,
      index,
    );
    let body = match serde_json::to_value(body) {
      Ok(body) => body,
      Err(error) => {
        let cause = EmitCause::Serialization(error.to_string());
        log_failure(context, &event_id, &self.kind, classification(&cause));
        return Err(EmitError::Unconfirmed {
          event_id,
          last_error: cause,
        });
      }
    };
    let correlation_id = self
      .correlation_id
      .clone()
      .unwrap_or_else(|| context.source.session_id().to_owned());
    let envelope = Envelope::from_draft(EnvelopeDraft {
      event_id: event_id.clone(),
      kind: self.kind.clone(),
      schema_version: self.schema_version,
      occurred_at: context.clock.unix_millis(),
      source: context.source.clone(),
      correlation_id,
      links: self.links.clone(),
      chunk: Some(Chunk::new(
        self.stream_id.clone(),
        phase,
        index,
        self.attempt,
      )),
      labels: self.labels.clone(),
      body,
    });
    let window = self.emitter.resolve_window(&self.kind, self.window);
    self
      .emitter
      .send_envelope(&self.kind, &event_id, &envelope, window)
      .await
  }
}

/// Prepared chunked stream whose identity is fixed before opening it.
#[derive(Debug)]
pub struct StreamEmitter {
  state: StreamState,
  identity_error: Option<EmitError>,
}

impl StreamEmitter {
  /// Opens the stream by sending its `Start` chunk.
  ///
  /// # Errors
  ///
  /// [`EmitError::Unconfirmed`] when `Start` is not confirmed and
  /// [`EmitError::Heartbeat`] when the configured heartbeat fails.
  pub async fn start(self) -> Result<StartedStream, EmitError> {
    if let Some(error) = self.identity_error {
      return Err(error);
    }
    self
      .state
      .send_chunk(Phase::Start, 0, serde_json::Value::Null)
      .await?;
    Ok(StartedStream {
      state: self.state,
      next_index: 1,
      status: StreamStatus::Open,
    })
  }
}

/// State of an opened stream: open or poisoned by a failed chunk.
#[derive(Debug)]
enum StreamStatus {
  Open,
  Failed(EmitError),
  Closed,
}

/// Open chunked stream that enforces ordered phases and a single close.
///
/// `Delta` chunks must follow a confirmed `Start`; each chunk is confirmed
/// before the next index advances. A failed chunk prevents further content and
/// `End`; only a best-effort `Error` close remains possible. Retrying one chunk
/// keeps its index, attempt, and event identity.
#[derive(Debug)]
pub struct StartedStream {
  state: StreamState,
  next_index: u32,
  status: StreamStatus,
}

impl StartedStream {
  /// Emits one `Delta` chunk and waits for its confirmation.
  ///
  /// # Errors
  ///
  /// [`EmitError::Unconfirmed`] or [`EmitError::Heartbeat`] when the chunk is
  /// not confirmed. After a failure the stream returns the same error to later
  /// `delta` calls and does not advance to more content.
  pub async fn delta<B: Serialize>(
    &mut self,
    body: B,
  ) -> Result<(), EmitError> {
    if let StreamStatus::Failed(error) = &self.status {
      return Err(error.clone());
    }
    let index = match self.take_next_index() {
      Ok(index) => index,
      Err(error) => {
        self.status = StreamStatus::Failed(error.clone());
        return Err(error);
      }
    };
    match self.state.send_chunk(Phase::Delta, index, body).await {
      Ok(()) => Ok(()),
      Err(error) => {
        self.status = StreamStatus::Failed(error.clone());
        Err(error)
      }
    }
  }

  /// Closes the stream successfully by sending its `End` chunk.
  ///
  /// # Errors
  ///
  /// [`EmitError::Unconfirmed`] or [`EmitError::Heartbeat`] when `End` is not
  /// confirmed. A stream poisoned by an earlier chunk failure returns that
  /// error without sending `End`.
  pub async fn finish(self) -> Result<(), EmitError> {
    if let StreamStatus::Failed(error) = &self.status {
      return Err(error.clone());
    }
    let index = self.next_index;
    self
      .state
      .send_chunk(Phase::End, index, serde_json::Value::Null)
      .await
  }

  /// Finishes this stream without consuming it.
  pub(crate) async fn finish_mut(&mut self) -> Result<(), EmitError> {
    if let StreamStatus::Failed(error) = &self.status {
      return Err(error.clone());
    }
    let index = self.next_index;
    match self
      .state
      .send_chunk(Phase::End, index, serde_json::Value::Null)
      .await
    {
      Ok(()) => {
        self.status = StreamStatus::Closed;
        Ok(())
      }
      Err(error) => {
        self.status = StreamStatus::Failed(error.clone());
        Err(error)
      }
    }
  }

  /// Attempts a best-effort `Error` close with a short description.
  ///
  /// # Errors
  ///
  /// [`EmitError::Unconfirmed`] or [`EmitError::Heartbeat`] when the `Error`
  /// chunk itself is not confirmed. The stream is incomplete either way.
  pub async fn fail(self, description: &str) -> Result<(), EmitError> {
    let index = self.next_index;
    self
      .state
      .send_chunk(Phase::Error, index, description)
      .await
  }

  /// Reserves the next strictly increasing chunk index.
  fn take_next_index(&mut self) -> Result<u32, EmitError> {
    let index = self.next_index;
    let next = index.checked_add(1).ok_or(EmitError::IdentityExhausted)?;
    self.next_index = next;
    Ok(index)
  }
}

/// Classifies a failure cause for the terminal log, never the body.
const fn classification(cause: &EmitCause) -> &'static str {
  match cause {
    EmitCause::Serialization(_) => "serialization",
    EmitCause::Sink(SendError::Retryable { .. }) => "retryable",
    EmitCause::Sink(SendError::Permanent { .. }) => "permanent",
    EmitCause::BudgetExhausted => "budget_exhausted",
  }
}

/// Records one terminal failure with identifiers and classification only.
fn log_failure(
  context: &EmissionContext,
  event_id: &EventId,
  kind: &str,
  classification: &str,
) {
  tracing::error!(
    target: "carisa_core::stream",
    agent_id = context.source.agent_id(),
    session_id = context.source.session_id(),
    event_id = %event_id,
    kind,
    classification,
    "message emission failed"
  );
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};

  use async_trait::async_trait;
  use serde::{Serializer, ser::Error as _};

  use super::*;
  use crate::stream::test_support::{
    CountingHeartbeat, FailingHeartbeat, Reply, SharedBuffer, TestClock,
    TestSink,
  };

  const AGENT: &str = "agent-1";
  const SESSION: &str = "session-1";
  const NOW_MS: u64 = 1_700_000_000_000;
  const MESSAGE_ID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
  const CALL_ID: &str = "call-1";

  fn test_source() -> Source {
    Source::new(AGENT, SESSION)
  }

  fn activity_position() -> Position {
    Position::Activity {
      message_id: MESSAGE_ID.to_owned(),
      call_id: Some(CALL_ID.to_owned()),
    }
  }

  fn shared_sink<S: MessageSink + 'static>(
    sink: &Arc<S>,
  ) -> Arc<dyn MessageSink> {
    let concrete: Arc<S> = Arc::clone(sink);
    let shared: Arc<dyn MessageSink> = concrete;
    shared
  }

  fn shared_heartbeat<T: crate::stream::retry::Heartbeat + 'static>(
    heartbeat: &Arc<T>,
  ) -> Arc<dyn crate::stream::retry::Heartbeat> {
    let concrete: Arc<T> = Arc::clone(heartbeat);
    let shared: Arc<dyn crate::stream::retry::Heartbeat> = concrete;
    shared
  }

  fn after(instant: Instant, duration: Duration) -> Instant {
    instant.checked_add(duration).expect("test deadline fits")
  }

  fn context(deadline: Instant, start_to_close: Duration) -> EmissionContext {
    EmissionContext {
      source: test_source(),
      position: activity_position(),
      activity_attempt: 1,
      clock: Arc::new(TestClock::new(NOW_MS)),
      deadline,
      start_to_close,
      heartbeat: None,
    }
  }

  fn generous_context() -> EmissionContext {
    let deadline = after(Instant::now(), Duration::from_secs(100));
    context(deadline, Duration::from_secs(100))
  }

  fn emitter_for(
    sink: &TestSink,
    policy: RetryPolicy,
    context: EmissionContext,
  ) -> Emitter {
    Emitter::new(Arc::new(sink.clone()), policy, context)
  }

  fn expect_unconfirmed(error: EmitError) -> (EventId, EmitCause) {
    match error {
      EmitError::Unconfirmed {
        event_id,
        last_error,
      } => (event_id, last_error),
      other => panic!("expected Unconfirmed, got {other:?}"),
    }
  }

  fn expected_event_id(kind: &str, key: Option<&str>) -> EventId {
    identity::complete_event_id(&test_source(), &activity_position(), kind, key)
  }

  #[tokio::test(start_paused = true)]
  async fn default_emission_fills_envelope_defaults() {
    let sink = TestSink::confirming();
    let emitter =
      emitter_for(&sink, RetryPolicy::default(), generous_context());
    let result = emitter
      .emit(
        "custom.unknown/v2",
        serde_json::json!({ "n": 1 }),
        EmitOptions::new(),
      )
      .await;

    assert_eq!(result, Ok(()));
    let received = sink.received();
    assert_eq!(received.len(), 1);
    let envelope = received.first().expect("one accepted envelope");
    assert_eq!(envelope.spec_version(), 1);
    assert_eq!(
      envelope.event_id(),
      &expected_event_id("custom.unknown/v2", None)
    );
    assert_eq!(envelope.kind(), "custom.unknown/v2");
    assert_eq!(envelope.schema_version(), 1);
    assert_eq!(envelope.occurred_at(), NOW_MS);
    assert_eq!(envelope.source().agent_id(), AGENT);
    assert_eq!(envelope.source().session_id(), SESSION);
    assert_eq!(envelope.correlation_id(), SESSION);
    assert_eq!(envelope.links().len(), 0);
    assert!(envelope.chunk().is_none());
    assert_eq!(envelope.labels().len(), 0);
    assert_eq!(envelope.body(), &serde_json::json!({ "n": 1 }));

    let json = serde_json::to_value(envelope).expect("envelope serializes");
    let object = json.as_object().expect("envelope is an object");
    assert_eq!(object.len(), 11);
    for field in [
      "spec_version",
      "event_id",
      "kind",
      "schema_version",
      "occurred_at",
      "source",
      "correlation_id",
      "links",
      "chunk",
      "labels",
      "body",
    ] {
      assert!(object.contains_key(field), "missing field {field}");
    }
    assert!(object.get("chunk").is_some_and(serde_json::Value::is_null));
    assert_eq!(object.get("spec_version"), Some(&serde_json::json!(1)));
    assert_eq!(
      object.get("source"),
      Some(&serde_json::json!({
        "agent_id": AGENT,
        "session_id": SESSION,
      }))
    );
  }

  #[tokio::test(start_paused = true)]
  async fn emission_options_override_metadata_and_preserve_labels() {
    let sink = TestSink::confirming();
    let emitter =
      emitter_for(&sink, RetryPolicy::default(), generous_context());
    let labels = BTreeMap::from([
      ("route".to_owned(), "pricing".to_owned()),
      ("arbitrary key".to_owned(), "v:1".to_owned()),
    ]);
    let options = EmitOptionsBuilder::default()
      .key("question-42")
      .schema_version(3)
      .correlation_id("corr-1")
      .links(vec![Link::new(LinkKind::CausedBy, "evt-parent")])
      .labels(labels.clone())
      .window(RetryWindow::from_millis(500).expect("positive window"))
      .build()
      .expect("all fields have defaults");

    let result = emitter
      .emit(
        "tool.question.asked",
        serde_json::json!({ "text": "hi" }),
        options,
      )
      .await;

    assert_eq!(result, Ok(()));
    let received = sink.received();
    let envelope = received.first().expect("one accepted envelope");
    assert_eq!(
      envelope.event_id(),
      &expected_event_id("tool.question.asked", Some("question-42"))
    );
    assert_eq!(envelope.schema_version(), 3);
    assert_eq!(envelope.correlation_id(), "corr-1");
    assert_eq!(envelope.labels(), &labels);
    assert_eq!(envelope.links().len(), 1);
    let link = envelope.links().first().expect("one link");
    assert_eq!(link.kind(), LinkKind::CausedBy);
    assert_eq!(link.target(), "evt-parent");
    let json = serde_json::to_value(envelope).expect("envelope serializes");
    assert_eq!(
      json.get("links"),
      Some(&serde_json::json!([
        { "kind": "caused_by", "target": "evt-parent" }
      ]))
    );
  }

  #[derive(Debug, Default)]
  struct RoutingSink {
    routes: Mutex<Vec<String>>,
  }

  #[async_trait]
  impl MessageSink for RoutingSink {
    async fn send(&self, envelope: &Envelope) -> Result<(), SendError> {
      let route = format!(
        "{}|{}|{}|{}|{}",
        envelope.kind(),
        envelope.source().agent_id(),
        envelope.source().session_id(),
        envelope.correlation_id(),
        envelope.labels().get("route").map_or("", String::as_str)
      );
      self
        .routes
        .lock()
        .expect("routes lock is not poisoned")
        .push(route);
      Ok(())
    }
  }

  #[tokio::test(start_paused = true)]
  async fn routing_uses_metadata_without_reading_body() {
    let sink = Arc::new(RoutingSink::default());
    let emitter = Emitter::new(
      shared_sink(&sink),
      RetryPolicy::default(),
      generous_context(),
    );
    let options = EmitOptionsBuilder::default()
      .correlation_id("corr-9")
      .labels(BTreeMap::from([("route".to_owned(), "pricing".to_owned())]))
      .build()
      .expect("all fields have defaults");

    emitter
      .emit(
        "pricing.quoted",
        serde_json::json!({ "secret": "should-not-be-read" }),
        options,
      )
      .await
      .expect("sink confirms");

    let routes = sink
      .routes
      .lock()
      .expect("routes lock is not poisoned")
      .clone();
    assert_eq!(
      routes,
      vec!["pricing.quoted|agent-1|session-1|corr-9|pricing".to_owned()]
    );
  }

  #[tokio::test(start_paused = true)]
  async fn retryable_failure_is_retried_with_same_event_id() {
    let sink = TestSink::scripted([Reply::retryable()], Reply::confirm());
    let emitter =
      emitter_for(&sink, RetryPolicy::default(), generous_context());
    let start = Instant::now();

    let result = emitter
      .emit(
        "tool.called",
        serde_json::json!({ "x": 1 }),
        EmitOptions::new(),
      )
      .await;

    assert_eq!(result, Ok(()));
    assert_eq!(start.elapsed(), Duration::from_millis(100));
    assert_eq!(sink.sends(), 2);
    let sent = sink.sent();
    let first = sent.first().expect("at least one send");
    assert!(sent.iter().all(|envelope| envelope == first));
    assert_eq!(sink.received().len(), 1);
    assert_eq!(sink.duplicates(), 0);
  }

  #[tokio::test(start_paused = true)]
  async fn lost_confirmation_keeps_same_event_id_and_receiver_first() {
    let sink =
      TestSink::scripted([Reply::lose_confirmation()], Reply::confirm());
    let emitter =
      emitter_for(&sink, RetryPolicy::default(), generous_context());
    let start = Instant::now();

    let result = emitter
      .emit("tool.called", serde_json::json!({}), EmitOptions::new())
      .await;

    assert_eq!(result, Ok(()));
    assert_eq!(start.elapsed(), Duration::from_millis(100));
    assert_eq!(sink.sends(), 2);
    let sent = sink.sent();
    let first = sent.first().expect("at least one send");
    assert!(
      sent
        .iter()
        .all(|envelope| envelope.event_id() == first.event_id())
    );
    let received = sink.received();
    assert_eq!(received.len(), 1);
    let kept = received.first().expect("one deduplicated envelope");
    assert_eq!(kept.event_id(), first.event_id());
    assert_eq!(sink.duplicates(), 1);
  }

  #[tokio::test(start_paused = true)]
  async fn permanent_error_is_not_retried() {
    let sink = TestSink::scripted([Reply::permanent()], Reply::retryable());
    let emitter =
      emitter_for(&sink, RetryPolicy::default(), generous_context());
    let start = Instant::now();

    let error = emitter
      .emit("tool.called", serde_json::json!({}), EmitOptions::new())
      .await
      .expect_err("permanent error fails");

    let (event_id, cause) = expect_unconfirmed(error);
    assert_eq!(event_id, expected_event_id("tool.called", None));
    assert_eq!(
      cause,
      EmitCause::Sink(SendError::Permanent {
        message: "permanent".to_owned(),
      })
    );
    assert_eq!(sink.sends(), 1);
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert_eq!(sink.received().len(), 0);
  }

  struct SecretBody(&'static str);

  impl Serialize for SecretBody {
    fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
    where
      S: Serializer,
    {
      let length = self.0.len();
      Err(S::Error::custom(format!("cannot encode {length} bytes")))
    }
  }

  #[tokio::test(start_paused = true)]
  async fn serialization_failure_does_not_call_sink_or_wait() {
    let sink = TestSink::confirming();
    let emitter =
      emitter_for(&sink, RetryPolicy::default(), generous_context());
    let start = Instant::now();

    let error = emitter
      .emit(
        "secret.kind",
        SecretBody("TOP_SECRET_BODY"),
        EmitOptions::new(),
      )
      .await
      .expect_err("serialization fails");

    let rendered = error.to_string();
    let (event_id, cause) = expect_unconfirmed(error);
    assert_eq!(event_id, expected_event_id("secret.kind", None));
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert_eq!(sink.sends(), 0);
    assert!(matches!(
      &cause,
      EmitCause::Serialization(message)
        if message.contains("cannot encode")
    ));
    assert!(!rendered.contains("TOP_SECRET_BODY"));
    assert!(!format!("{cause:?}").contains("TOP_SECRET_BODY"));
  }

  #[tokio::test(start_paused = true)]
  async fn configured_window_limits_retries() {
    let window = RetryWindow::from_millis(1_000).expect("positive window");
    let policy = RetryPolicy::new(
      window,
      Duration::from_millis(500),
      1.0,
      Duration::from_millis(500),
    )
    .expect("valid policy");
    let sink = TestSink::scripted([], Reply::retryable());
    let emitter = emitter_for(&sink, policy, generous_context());
    let start = Instant::now();

    let error = emitter
      .emit("tool.called", serde_json::json!({}), EmitOptions::new())
      .await
      .expect_err("window expires");

    let (_, cause) = expect_unconfirmed(error);
    assert_eq!(
      cause,
      EmitCause::Sink(SendError::Retryable {
        message: "transient".to_owned(),
      })
    );
    assert_eq!(sink.sends(), 2);
    assert_eq!(start.elapsed(), Duration::from_millis(500));
    let times = sink.attempt_times();
    let first = times.first().expect("first attempt time");
    let second = times.get(1).expect("second attempt time");
    assert_eq!(times.len(), 2);
    assert_eq!(second.duration_since(*first), Duration::from_millis(500));
  }

  #[tokio::test(start_paused = true)]
  async fn activity_budget_prevents_retry_scheduling() {
    let now = Instant::now();
    let deadline = after(now, Duration::from_secs(5));
    let policy = RetryPolicy::new(
      RetryWindow::from_millis(30_000).expect("positive window"),
      Duration::from_secs(3),
      2.0,
      Duration::from_secs(10),
    )
    .expect("valid policy");
    let sink = TestSink::scripted([], Reply::retryable());
    let emitter =
      emitter_for(&sink, policy, context(deadline, Duration::from_secs(5)));
    let start = Instant::now();

    let error = emitter
      .emit("tool.called", serde_json::json!({}), EmitOptions::new())
      .await
      .expect_err("budget expires");

    let (_, cause) = expect_unconfirmed(error);
    assert_eq!(cause, EmitCause::BudgetExhausted);
    assert_eq!(sink.sends(), 2);
    assert_eq!(start.elapsed(), Duration::from_secs(3));
  }

  #[tokio::test(start_paused = true)]
  async fn exhausted_budget_skips_send_and_heartbeat() {
    let counter = Arc::new(CountingHeartbeat::new());
    let now = Instant::now();
    let mut emission_context =
      context(after(now, Duration::from_secs(1)), Duration::from_secs(10));
    emission_context.heartbeat = Some(HeartbeatConfig::new(
      Duration::from_secs(4),
      shared_heartbeat(&counter),
    ));
    let sink = TestSink::confirming();
    let emitter = emitter_for(&sink, RetryPolicy::default(), emission_context);
    let start = Instant::now();

    let error = emitter
      .emit("tool.called", serde_json::json!({}), EmitOptions::new())
      .await
      .expect_err("budget exhausted");

    let (_, cause) = expect_unconfirmed(error);
    assert_eq!(cause, EmitCause::BudgetExhausted);
    assert_eq!(sink.sends(), 0);
    assert_eq!(counter.count(), 0);
    assert_eq!(start.elapsed(), Duration::ZERO);
  }

  #[tokio::test(start_paused = true)]
  async fn effective_window_clamps_to_deadline_minus_margin() {
    let now = Instant::now();
    let deadline = after(now, Duration::from_secs(20));
    let sink =
      TestSink::scripted([], Reply::confirm_after(Duration::from_secs(3_600)));
    let emitter = emitter_for(
      &sink,
      RetryPolicy::default(),
      context(deadline, Duration::from_secs(20)),
    );
    let start = Instant::now();

    let error = emitter
      .emit("tool.called", serde_json::json!({}), EmitOptions::new())
      .await
      .expect_err("send is cancelled at budget");

    let (_, cause) = expect_unconfirmed(error);
    assert_eq!(cause, EmitCause::BudgetExhausted);
    assert_eq!(start.elapsed(), Duration::from_secs(18));
    assert_eq!(sink.sends(), 1);
    assert_eq!(sink.received().len(), 0);
  }

  #[tokio::test(start_paused = true)]
  async fn heartbeat_is_not_recorded_when_send_finishes_early() {
    let counter = Arc::new(CountingHeartbeat::new());
    let mut emission_context = generous_context();
    emission_context.heartbeat = Some(HeartbeatConfig::new(
      Duration::from_secs(10),
      shared_heartbeat(&counter),
    ));
    let sink = TestSink::confirming();
    let emitter = emitter_for(&sink, RetryPolicy::default(), emission_context);

    emitter
      .emit("tool.called", serde_json::json!({}), EmitOptions::new())
      .await
      .expect("sink confirms");

    assert_eq!(counter.count(), 0);
  }

  #[tokio::test(start_paused = true)]
  async fn heartbeat_is_coalesced_during_slow_send() {
    let counter = Arc::new(CountingHeartbeat::new());
    let mut emission_context = generous_context();
    emission_context.heartbeat = Some(HeartbeatConfig::new(
      Duration::from_secs(10),
      shared_heartbeat(&counter),
    ));
    let sink = TestSink::scripted(
      [Reply::confirm_after(Duration::from_secs(12))],
      Reply::confirm(),
    );
    let emitter = emitter_for(&sink, RetryPolicy::default(), emission_context);
    let start = Instant::now();

    emitter
      .emit("tool.called", serde_json::json!({}), EmitOptions::new())
      .await
      .expect("slow send confirms");

    assert_eq!(start.elapsed(), Duration::from_secs(12));
    let beats = counter.beats();
    assert_eq!(beats.len(), 2);
    let first = beats.first().expect("first heartbeat");
    let second = beats.get(1).expect("second heartbeat");
    assert_eq!(first.duration_since(start), Duration::from_secs(5));
    assert_eq!(second.duration_since(*first), Duration::from_secs(5));
    assert_eq!(sink.received().len(), 1);
  }

  #[tokio::test(start_paused = true)]
  async fn heartbeat_runs_during_backoff() {
    let counter = Arc::new(CountingHeartbeat::new());
    let mut emission_context = generous_context();
    emission_context.heartbeat = Some(HeartbeatConfig::new(
      Duration::from_secs(4),
      shared_heartbeat(&counter),
    ));
    let policy = RetryPolicy::new(
      RetryWindow::from_millis(30_000).expect("positive window"),
      Duration::from_secs(5),
      2.0,
      Duration::from_secs(10),
    )
    .expect("valid policy");
    let sink = TestSink::scripted([Reply::retryable()], Reply::confirm());
    let emitter = emitter_for(&sink, policy, emission_context);
    let start = Instant::now();

    emitter
      .emit("tool.called", serde_json::json!({}), EmitOptions::new())
      .await
      .expect("retry confirms");

    assert_eq!(start.elapsed(), Duration::from_secs(5));
    let beats = counter.beats();
    assert_eq!(beats.len(), 2);
    let first = beats.first().expect("first heartbeat");
    let second = beats.get(1).expect("second heartbeat");
    assert_eq!(first.duration_since(start), Duration::from_secs(2));
    assert_eq!(second.duration_since(*first), Duration::from_secs(2));
    assert_eq!(sink.sends(), 2);
  }

  #[tokio::test(start_paused = true)]
  async fn heartbeat_does_not_extend_start_to_close() {
    let counter = Arc::new(CountingHeartbeat::new());
    let now = Instant::now();
    let mut emission_context =
      context(after(now, Duration::from_secs(10)), Duration::from_secs(10));
    emission_context.heartbeat = Some(HeartbeatConfig::new(
      Duration::from_secs(4),
      shared_heartbeat(&counter),
    ));
    let sink =
      TestSink::scripted([], Reply::confirm_after(Duration::from_secs(3_600)));
    let emitter = emitter_for(&sink, RetryPolicy::default(), emission_context);
    let start = Instant::now();

    let error = emitter
      .emit("tool.called", serde_json::json!({}), EmitOptions::new())
      .await
      .expect_err("start_to_close budget ends send");

    let (_, cause) = expect_unconfirmed(error);
    assert_eq!(cause, EmitCause::BudgetExhausted);
    let elapsed = start.elapsed();
    assert_eq!(elapsed, Duration::from_secs(9));
    assert!(elapsed < Duration::from_secs(10));
    let beats = counter.beats();
    let expected = [
      Duration::from_secs(2),
      Duration::from_secs(4),
      Duration::from_secs(6),
      Duration::from_secs(8),
    ];
    assert_eq!(beats.len(), expected.len());
    for (beat, expected) in beats.iter().zip(expected) {
      assert_eq!(beat.duration_since(start), expected);
    }
  }

  #[tokio::test(start_paused = true)]
  async fn heartbeat_failure_is_not_unconfirmed() {
    let failing = Arc::new(FailingHeartbeat::new("heartbeat lost"));
    let mut emission_context = generous_context();
    emission_context.heartbeat = Some(HeartbeatConfig::new(
      Duration::from_secs(4),
      shared_heartbeat(&failing),
    ));
    let sink =
      TestSink::scripted([], Reply::confirm_after(Duration::from_secs(10)));
    let emitter = emitter_for(&sink, RetryPolicy::default(), emission_context);
    let start = Instant::now();

    let error = emitter
      .emit("tool.called", serde_json::json!({}), EmitOptions::new())
      .await
      .expect_err("heartbeat fails");

    assert_eq!(
      error,
      EmitError::Heartbeat {
        message: "heartbeat lost".to_owned(),
      }
    );
    assert!(matches!(error, EmitError::Heartbeat { .. }));
    assert_eq!(start.elapsed(), Duration::from_secs(2));
    assert_eq!(failing.calls(), 1);
    assert_eq!(sink.received().len(), 0);
  }

  struct CountingBody {
    calls: Arc<AtomicUsize>,
  }

  impl Serialize for CountingBody {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
      S: Serializer,
    {
      self.calls.fetch_add(1, Ordering::SeqCst);
      serializer.serialize_str("payload")
    }
  }

  #[tokio::test(start_paused = true)]
  async fn body_is_serialized_once_across_retries() {
    let calls = Arc::new(AtomicUsize::new(0));
    let sink = TestSink::scripted(
      [Reply::retryable(), Reply::retryable()],
      Reply::confirm(),
    );
    let emitter =
      emitter_for(&sink, RetryPolicy::default(), generous_context());
    let start = Instant::now();

    let result = emitter
      .emit(
        "tool.called",
        CountingBody {
          calls: Arc::clone(&calls),
        },
        EmitOptions::new(),
      )
      .await;

    assert_eq!(result, Ok(()));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(sink.sends(), 3);
    assert_eq!(start.elapsed(), Duration::from_millis(300));
    let sent = sink.sent();
    let first = sent.first().expect("at least one send");
    assert!(sent.iter().all(|envelope| envelope == first));
  }

  #[derive(Debug, Default)]
  struct RejectingSink {
    calls: AtomicUsize,
  }

  impl RejectingSink {
    fn calls(&self) -> usize {
      self.calls.load(Ordering::SeqCst)
    }
  }

  #[async_trait]
  impl MessageSink for RejectingSink {
    async fn send(&self, _envelope: &Envelope) -> Result<(), SendError> {
      self.calls.fetch_add(1, Ordering::SeqCst);
      Err(SendError::Permanent {
        message: "rejected".to_owned(),
      })
    }
  }

  #[tokio::test(start_paused = true)]
  async fn alternate_sink_keeps_core_and_envelope_unchanged() {
    let deadline = after(Instant::now(), Duration::from_secs(100));
    let first_sink = TestSink::confirming();
    let first = emitter_for(
      &first_sink,
      RetryPolicy::default(),
      context(deadline, Duration::from_secs(100)),
    );
    first
      .emit(
        "tool.called",
        serde_json::json!({ "a": 1 }),
        EmitOptions::new(),
      )
      .await
      .expect("first sink confirms");

    let second_sink =
      TestSink::scripted([Reply::retryable()], Reply::confirm());
    let second = emitter_for(
      &second_sink,
      RetryPolicy::default(),
      context(deadline, Duration::from_secs(100)),
    );
    second
      .emit(
        "tool.called",
        serde_json::json!({ "a": 1 }),
        EmitOptions::new(),
      )
      .await
      .expect("second sink confirms");

    let first_envelope = first_sink
      .received()
      .into_iter()
      .next()
      .expect("first envelope");
    let second_envelope = second_sink
      .received()
      .into_iter()
      .next()
      .expect("second envelope");
    assert_eq!(first_envelope, second_envelope);

    let rejecting = Arc::new(RejectingSink::default());
    let third = Emitter::new(
      shared_sink(&rejecting),
      RetryPolicy::default(),
      context(deadline, Duration::from_secs(100)),
    );
    let error = third
      .emit(
        "tool.called",
        serde_json::json!({ "a": 1 }),
        EmitOptions::new(),
      )
      .await
      .expect_err("rejecting sink fails");

    let (event_id, cause) = expect_unconfirmed(error);
    assert_eq!(&event_id, first_envelope.event_id());
    assert_eq!(
      cause,
      EmitCause::Sink(SendError::Permanent {
        message: "rejected".to_owned(),
      })
    );
    assert_eq!(rejecting.calls(), 1);
  }

  #[tokio::test(start_paused = true)]
  async fn emission_window_override_is_a_maximum() {
    let sink = TestSink::scripted([], Reply::retryable());
    let emitter =
      emitter_for(&sink, RetryPolicy::default(), generous_context());
    let options = EmitOptionsBuilder::default()
      .window(RetryWindow::from_millis(1_000).expect("positive window"))
      .build()
      .expect("all fields have defaults");
    let start = Instant::now();

    let error = emitter
      .emit("tool.called", serde_json::json!({}), options)
      .await
      .expect_err("override window expires");

    let (_, cause) = expect_unconfirmed(error);
    assert_eq!(
      cause,
      EmitCause::Sink(SendError::Retryable {
        message: "transient".to_owned(),
      })
    );
    assert_eq!(sink.sends(), 4);
    assert_eq!(start.elapsed(), Duration::from_millis(700));
  }

  #[tokio::test(start_paused = true)]
  async fn window_is_counted_from_first_attempt() {
    let policy = RetryPolicy::new(
      RetryWindow::from_millis(5_000).expect("positive window"),
      Duration::from_secs(1),
      1.0,
      Duration::from_secs(1),
    )
    .expect("valid policy");
    let sink = TestSink::scripted(
      [Reply::retryable_after(Duration::from_secs(3))],
      Reply::confirm_after(Duration::from_secs(10)),
    );
    let emitter = emitter_for(&sink, policy, generous_context());
    let start = Instant::now();

    let error = emitter
      .emit("tool.called", serde_json::json!({}), EmitOptions::new())
      .await
      .expect_err("hanging second attempt is cancelled");

    let (_, cause) = expect_unconfirmed(error);
    assert!(matches!(
      cause,
      EmitCause::Sink(SendError::Retryable { .. })
    ));
    assert_eq!(sink.sends(), 2);
    assert_eq!(start.elapsed(), Duration::from_secs(5));
    let times = sink.attempt_times();
    let first = times.first().expect("first attempt time");
    let second = times.get(1).expect("second attempt time");
    assert_eq!(first.duration_since(start), Duration::ZERO);
    assert_eq!(second.duration_since(*first), Duration::from_secs(4));
  }

  #[tokio::test(start_paused = true)]
  async fn terminal_failure_logs_metadata_without_body() {
    let buffer = SharedBuffer::default();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
      .with_writer(buffer.clone())
      .with_ansi(false)
      .with_max_level(tracing::Level::ERROR)
      .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();
    let policy = RetryPolicy::new(
      RetryWindow::from_millis(100).expect("positive window"),
      Duration::from_millis(100),
      2.0,
      Duration::from_secs(1),
    )
    .expect("valid policy");
    let sink = TestSink::scripted([], Reply::retryable());
    let emitter = emitter_for(&sink, policy, generous_context());

    let error = emitter
      .emit(
        "tool.called",
        serde_json::json!({ "secret": "TOP_SECRET_BODY" }),
        EmitOptions::new(),
      )
      .await
      .expect_err("window expires");

    let (event_id, cause) = expect_unconfirmed(error);
    assert_eq!(
      cause,
      EmitCause::Sink(SendError::Retryable {
        message: "transient".to_owned(),
      })
    );
    let logged = buffer.contents();
    assert!(logged.contains("message emission failed"));
    assert!(logged.contains(AGENT));
    assert!(logged.contains(SESSION));
    assert!(logged.contains(event_id.as_str()));
    assert!(logged.contains("tool.called"));
    assert!(logged.contains("retryable"));
    assert!(!logged.contains("TOP_SECRET_BODY"));
    assert!(!logged.contains("secret"));
  }

  #[test]
  fn chunk_types_preserve_metadata_and_serialize() {
    let source = Source::new("agent-1", "session-1");
    let stream_id = identity::positioned_stream_id(
      &source,
      &activity_position(),
      "llm.text",
      Some("message-1"),
    );
    let attempt = Attempt::new(2, 0);
    let chunk = Chunk::new(stream_id, Phase::Delta, 3, attempt);

    assert_eq!(chunk.phase(), Phase::Delta);
    assert_eq!(chunk.index(), 3);
    assert_eq!(chunk.attempt(), attempt);
    assert!(attempt > Attempt::new(1, 9));
    let json = serde_json::to_value(&chunk).expect("chunk serializes");
    assert_eq!(
      json,
      serde_json::json!({
        "stream_id": chunk.stream_id().as_str(),
        "phase": "delta",
        "index": 3,
        "attempt": { "activity": 2, "generation": 0 },
      })
    );
  }

  #[tokio::test(start_paused = true)]
  async fn stream_emits_ordered_chunks_and_receiver_reconstructs() {
    let sink = TestSink::confirming();
    let emitter =
      emitter_for(&sink, RetryPolicy::default(), generous_context());
    let stream_id = identity::positioned_stream_id(
      &test_source(),
      &activity_position(),
      "llm.text",
      Some("key-1"),
    );
    let labels = BTreeMap::from([("route".to_owned(), "text".to_owned())]);
    let options = StreamOptionsBuilder::default()
      .schema_version(2)
      .correlation_id("corr-stream")
      .links(vec![Link::new(LinkKind::Parent, "msg-1")])
      .labels(labels.clone())
      .build()
      .expect("all fields have defaults");
    let mut started = emitter
      .stream("llm.text", Some("key-1"), options)
      .start()
      .await
      .expect("start confirms");

    started.delta("hel").await.expect("first delta confirms");
    started.delta("lo").await.expect("second delta confirms");
    started.finish().await.expect("end confirms");

    let received = sink.stream(&stream_id).expect("stream received");
    assert!(received.is_started());
    assert!(received.is_completed());
    assert_eq!(received.attempt(), Attempt::new(1, 0));
    assert_eq!(
      received.phases(),
      vec![Phase::Start, Phase::Delta, Phase::Delta, Phase::End]
    );
    assert_eq!(received.indexes(), vec![0, 1, 2, 3]);
    assert_eq!(received.chunks().len(), 4);
    assert_eq!(
      received.deltas(),
      &[serde_json::json!("hel"), serde_json::json!("lo")]
    );

    let sent = sink.sent();
    assert_eq!(sent.len(), 4);
    let expected_ids = [
      identity::chunk_event_id(
        &test_source(),
        &stream_id,
        Attempt::new(1, 0),
        Phase::Start,
        0,
      ),
      identity::chunk_event_id(
        &test_source(),
        &stream_id,
        Attempt::new(1, 0),
        Phase::Delta,
        1,
      ),
      identity::chunk_event_id(
        &test_source(),
        &stream_id,
        Attempt::new(1, 0),
        Phase::Delta,
        2,
      ),
      identity::chunk_event_id(
        &test_source(),
        &stream_id,
        Attempt::new(1, 0),
        Phase::End,
        3,
      ),
    ];
    for (envelope, expected_id) in sent.iter().zip(&expected_ids) {
      assert_eq!(envelope.event_id(), expected_id);
      assert_eq!(envelope.kind(), "llm.text");
      assert_eq!(envelope.schema_version(), 2);
      assert_eq!(envelope.correlation_id(), "corr-stream");
      assert_eq!(envelope.source(), &test_source());
      assert_eq!(envelope.labels(), &labels);
      assert_eq!(envelope.links().len(), 1);
      let chunk = envelope.chunk().expect("chunk metadata");
      assert_eq!(chunk.stream_id(), &stream_id);
      assert_eq!(chunk.attempt(), Attempt::new(1, 0));
    }
    assert_eq!(
      sent.first().map(Envelope::body),
      Some(&serde_json::Value::Null)
    );
    assert_eq!(
      sent.last().map(Envelope::body),
      Some(&serde_json::Value::Null)
    );
  }

  #[tokio::test(start_paused = true)]
  async fn stream_delta_retry_keeps_identity_and_waits_for_confirmation() {
    let sink = TestSink::scripted(
      [Reply::confirm(), Reply::retryable()],
      Reply::confirm(),
    );
    let emitter =
      emitter_for(&sink, RetryPolicy::default(), generous_context());
    let stream_id = identity::positioned_stream_id(
      &test_source(),
      &activity_position(),
      "llm.text",
      None,
    );
    let start = Instant::now();
    let mut started = emitter
      .stream("llm.text", None, StreamOptions::new())
      .start()
      .await
      .expect("start confirms");

    started.delta("a").await.expect("retried delta confirms");
    started.finish().await.expect("end confirms");

    assert_eq!(start.elapsed(), Duration::from_millis(100));
    let sent = sink.sent();
    assert_eq!(sent.len(), 4);
    let first_delta = sent.get(1).expect("first delta attempt");
    let second_delta = sent.get(2).expect("retried delta attempt");
    assert_eq!(first_delta.event_id(), second_delta.event_id());
    let first_chunk = first_delta.chunk().expect("first chunk");
    let second_chunk = second_delta.chunk().expect("second chunk");
    assert_eq!(first_chunk.index(), second_chunk.index());
    assert_eq!(first_chunk.phase(), Phase::Delta);
    assert_eq!(first_chunk.attempt(), second_chunk.attempt());
    let received = sink.stream(&stream_id).expect("stream received");
    assert!(received.is_completed());
    assert_eq!(received.deltas(), &[serde_json::json!("a")]);
    assert_eq!(sink.duplicates(), 0);
  }

  #[tokio::test(start_paused = true)]
  async fn reopening_same_key_advances_generation_and_new_keys_start_at_zero() {
    let sink = TestSink::confirming();
    let now = Instant::now();
    let mut emission_context = context(
      after(now, Duration::from_secs(100)),
      Duration::from_secs(100),
    );
    emission_context.activity_attempt = 3;
    let emitter = emitter_for(&sink, RetryPolicy::default(), emission_context);
    let same = identity::positioned_stream_id(
      &test_source(),
      &activity_position(),
      "llm.text",
      Some("same"),
    );
    let other = identity::positioned_stream_id(
      &test_source(),
      &activity_position(),
      "llm.text",
      Some("other"),
    );

    emitter
      .stream("llm.text", Some("same"), StreamOptions::new())
      .start()
      .await
      .expect("first start confirms")
      .finish()
      .await
      .expect("first end confirms");
    emitter
      .stream("llm.text", Some("same"), StreamOptions::new())
      .start()
      .await
      .expect("reopened start confirms")
      .finish()
      .await
      .expect("reopened end confirms");
    emitter
      .stream("llm.text", Some("other"), StreamOptions::new())
      .start()
      .await
      .expect("other start confirms")
      .finish()
      .await
      .expect("other end confirms");

    let sent = sink.sent();
    assert_eq!(sent.len(), 6);
    let first = sent.first().expect("first chunk").chunk().expect("chunk");
    let reopened = sent.get(2).expect("reopened chunk").chunk().expect("chunk");
    let other_chunk = sent.get(4).expect("other chunk").chunk().expect("chunk");
    assert_eq!(first.stream_id(), &same);
    assert_eq!(reopened.stream_id(), &same);
    assert_eq!(first.attempt(), Attempt::new(3, 0));
    assert_eq!(reopened.attempt(), Attempt::new(3, 1));
    assert_eq!(other_chunk.stream_id(), &other);
    assert_eq!(other_chunk.attempt(), Attempt::new(3, 0));
    let received = sink.stream(&same).expect("reopened stream received");
    assert_eq!(received.attempt(), Attempt::new(3, 1));
    assert_eq!(received.phases(), vec![Phase::Start, Phase::End]);
    let other_received = sink.stream(&other).expect("other stream received");
    assert_eq!(other_received.attempt(), Attempt::new(3, 0));
  }

  #[tokio::test(start_paused = true)]
  async fn stream_identity_is_deterministic_across_emitters() {
    let first_sink = TestSink::confirming();
    let second_sink = TestSink::confirming();
    let first =
      emitter_for(&first_sink, RetryPolicy::default(), generous_context());
    let second =
      emitter_for(&second_sink, RetryPolicy::default(), generous_context());

    for emitter in [&first, &second] {
      let mut started = emitter
        .stream("llm.text", Some("message-1"), StreamOptions::new())
        .start()
        .await
        .expect("start confirms");
      started.delta("x").await.expect("delta confirms");
      started.finish().await.expect("end confirms");
    }

    let first_ids: Vec<EventId> = first_sink
      .sent()
      .iter()
      .map(|envelope| envelope.event_id().clone())
      .collect();
    let second_ids: Vec<EventId> = second_sink
      .sent()
      .iter()
      .map(|envelope| envelope.event_id().clone())
      .collect();
    assert_eq!(first_ids, second_ids);
    assert_eq!(
      first_sink
        .sent()
        .first()
        .and_then(|envelope| envelope.chunk())
        .map(Chunk::stream_id),
      second_sink
        .sent()
        .first()
        .and_then(|envelope| envelope.chunk())
        .map(Chunk::stream_id)
    );
  }

  #[tokio::test(start_paused = true)]
  async fn chunk_failure_blocks_content_and_finish_but_allows_error() {
    let policy = RetryPolicy::new(
      RetryWindow::from_millis(1_000).expect("positive window"),
      Duration::from_millis(500),
      1.0,
      Duration::from_millis(500),
    )
    .expect("valid policy");
    let sink = TestSink::scripted(
      [Reply::confirm(), Reply::retryable(), Reply::retryable()],
      Reply::confirm(),
    );
    let emitter = emitter_for(&sink, policy, generous_context());
    let stream_id = identity::positioned_stream_id(
      &test_source(),
      &activity_position(),
      "llm.text",
      None,
    );
    let mut started = emitter
      .stream("llm.text", None, StreamOptions::new())
      .start()
      .await
      .expect("start confirms");

    let delta_error = started
      .delta("lost")
      .await
      .expect_err("delta window expires");
    assert!(matches!(
      delta_error,
      EmitError::Unconfirmed {
        last_error: EmitCause::Sink(SendError::Retryable { .. }),
        ..
      }
    ));
    assert_eq!(
      started.delta("more").await.expect_err("stream is failed"),
      delta_error
    );
    started
      .fail("generation failed")
      .await
      .expect("best-effort error confirms");

    let sent = sink.sent();
    assert!(
      sent
        .iter()
        .filter_map(|envelope| envelope.chunk())
        .all(|chunk| !matches!(chunk.phase(), Phase::End))
    );
    let phases: Vec<Phase> = sent
      .iter()
      .filter_map(|envelope| envelope.chunk().map(Chunk::phase))
      .collect();
    assert_eq!(
      phases,
      vec![Phase::Start, Phase::Delta, Phase::Delta, Phase::Error]
    );
    let first_delta = sent.get(1).expect("first delta").chunk().expect("chunk");
    let second_delta =
      sent.get(2).expect("second delta").chunk().expect("chunk");
    assert_eq!(first_delta.index(), second_delta.index());
    assert_eq!(
      sent.get(1).map(Envelope::event_id),
      sent.get(2).map(Envelope::event_id)
    );
    let received = sink.stream(&stream_id).expect("stream received");
    assert!(received.is_started());
    assert!(!received.is_completed());
    let empty_deltas: &[serde_json::Value] = &[];
    assert_eq!(received.deltas(), empty_deltas);
    assert_eq!(received.phases(), vec![Phase::Start, Phase::Error]);
    assert_eq!(
      received.error(),
      Some(&serde_json::json!("generation failed"))
    );
  }

  #[tokio::test(start_paused = true)]
  async fn failed_chunk_finish_does_not_send_end() {
    let policy = RetryPolicy::new(
      RetryWindow::from_millis(1_000).expect("positive window"),
      Duration::from_millis(500),
      1.0,
      Duration::from_millis(500),
    )
    .expect("valid policy");
    let sink = TestSink::scripted(
      [Reply::confirm(), Reply::retryable(), Reply::retryable()],
      Reply::confirm(),
    );
    let emitter = emitter_for(&sink, policy, generous_context());
    let mut started = emitter
      .stream("llm.text", None, StreamOptions::new())
      .start()
      .await
      .expect("start confirms");
    let delta_error = started
      .delta("lost")
      .await
      .expect_err("delta window expires");
    let sends_before_finish = sink.sends();

    let finish_error = started.finish().await.expect_err("finish is blocked");

    assert_eq!(finish_error, delta_error);
    assert_eq!(sink.sends(), sends_before_finish);
    assert!(sink.received().iter().all(|envelope| {
      envelope
        .chunk()
        .is_none_or(|chunk| !matches!(chunk.phase(), Phase::End))
    }));
  }

  #[tokio::test(start_paused = true)]
  async fn exhausted_budget_prevents_chunk_send_and_error_close() {
    let now = Instant::now();
    let emitter_context =
      context(after(now, Duration::from_secs(10)), Duration::from_secs(10));
    let sink = TestSink::confirming();
    let emitter = emitter_for(&sink, RetryPolicy::default(), emitter_context);
    let stream_id = identity::positioned_stream_id(
      &test_source(),
      &activity_position(),
      "llm.text",
      None,
    );
    let mut started = emitter
      .stream("llm.text", None, StreamOptions::new())
      .start()
      .await
      .expect("start confirms");
    tokio::time::advance(Duration::from_secs(10)).await;

    let delta_error = started
      .delta("late")
      .await
      .expect_err("no budget for delta");
    assert!(matches!(
      delta_error,
      EmitError::Unconfirmed {
        last_error: EmitCause::BudgetExhausted,
        ..
      }
    ));
    assert_eq!(sink.sends(), 1);
    let error = started
      .fail("out of budget")
      .await
      .expect_err("no budget for error chunk");
    assert!(matches!(
      error,
      EmitError::Unconfirmed {
        last_error: EmitCause::BudgetExhausted,
        ..
      }
    ));
    assert_eq!(sink.sends(), 1);
    let received = sink.stream(&stream_id).expect("started stream");
    assert!(received.is_started());
    assert!(!received.is_completed());
    assert_eq!(received.phases(), vec![Phase::Start]);
  }

  #[tokio::test(start_paused = true)]
  async fn exhausted_budget_prevents_delta_and_end() {
    let policy = RetryPolicy::new(
      RetryWindow::from_millis(1_000).expect("positive window"),
      Duration::from_millis(500),
      1.0,
      Duration::from_millis(500),
    )
    .expect("valid policy");
    let sink = TestSink::scripted(
      [Reply::confirm(), Reply::retryable()],
      Reply::retryable(),
    );
    let emitter = emitter_for(&sink, policy, generous_context());
    let mut started = emitter
      .stream("llm.text", None, StreamOptions::new())
      .start()
      .await
      .expect("start confirms");
    let delta_error = started.delta("a").await.expect_err("delta expires");
    let sends_before_finish = sink.sends();

    let finish_error =
      started.finish().await.expect_err("no end after failure");

    assert_eq!(finish_error, delta_error);
    assert_eq!(sink.sends(), sends_before_finish);
  }

  #[tokio::test(start_paused = true)]
  async fn heartbeat_runs_during_slow_delta() {
    let counter = Arc::new(CountingHeartbeat::new());
    let mut emission_context = generous_context();
    emission_context.heartbeat = Some(HeartbeatConfig::new(
      Duration::from_secs(10),
      shared_heartbeat(&counter),
    ));
    let sink = TestSink::scripted(
      [
        Reply::confirm(),
        Reply::confirm_after(Duration::from_secs(12)),
      ],
      Reply::confirm(),
    );
    let emitter = emitter_for(&sink, RetryPolicy::default(), emission_context);
    let start = Instant::now();
    let mut started = emitter
      .stream("llm.text", None, StreamOptions::new())
      .start()
      .await
      .expect("start confirms");

    started.delta("slow").await.expect("slow delta confirms");
    started.finish().await.expect("end confirms");

    assert_eq!(start.elapsed(), Duration::from_secs(12));
    let beats = counter.beats();
    assert_eq!(beats.len(), 2);
    let first = beats.first().expect("first heartbeat");
    let second = beats.get(1).expect("second heartbeat");
    assert_eq!(first.duration_since(start), Duration::from_secs(5));
    assert_eq!(second.duration_since(*first), Duration::from_secs(5));
  }

  #[tokio::test(start_paused = true)]
  async fn each_chunk_has_its_own_retry_window() {
    let policy = RetryPolicy::new(
      RetryWindow::from_millis(1_000).expect("positive window"),
      Duration::from_millis(500),
      1.0,
      Duration::from_millis(500),
    )
    .expect("valid policy");
    let sink = TestSink::scripted(
      [
        Reply::confirm(),
        Reply::retryable(),
        Reply::confirm(),
        Reply::retryable(),
        Reply::confirm(),
        Reply::retryable(),
      ],
      Reply::confirm(),
    );
    let emitter = emitter_for(&sink, policy, generous_context());
    let stream_id = identity::positioned_stream_id(
      &test_source(),
      &activity_position(),
      "llm.text",
      None,
    );
    let start = Instant::now();
    let mut started = emitter
      .stream("llm.text", None, StreamOptions::new())
      .start()
      .await
      .expect("start confirms");
    started.delta("a").await.expect("first delta confirms");
    started.delta("b").await.expect("second delta confirms");
    started.delta("c").await.expect("third delta confirms");
    started.finish().await.expect("end confirms");

    assert_eq!(start.elapsed(), Duration::from_millis(1_500));
    let received = sink.stream(&stream_id).expect("stream received");
    assert!(received.is_completed());
    assert_eq!(
      received.deltas(),
      &[
        serde_json::json!("a"),
        serde_json::json!("b"),
        serde_json::json!("c")
      ]
    );
  }

  #[tokio::test(start_paused = true)]
  async fn failed_start_has_no_started_stream() {
    let sink = TestSink::scripted([Reply::permanent()], Reply::confirm());
    let emitter =
      emitter_for(&sink, RetryPolicy::default(), generous_context());
    let stream_id = identity::positioned_stream_id(
      &test_source(),
      &activity_position(),
      "llm.text",
      None,
    );

    let error = emitter
      .stream("llm.text", None, StreamOptions::new())
      .start()
      .await
      .expect_err("start is rejected");

    let (event_id, cause) = expect_unconfirmed(error);
    assert_eq!(
      event_id,
      identity::chunk_event_id(
        &test_source(),
        &stream_id,
        Attempt::new(1, 0),
        Phase::Start,
        0,
      )
    );
    assert_eq!(
      cause,
      EmitCause::Sink(SendError::Permanent {
        message: "permanent".to_owned(),
      })
    );
    assert_eq!(sink.sends(), 1);
    assert!(sink.stream(&stream_id).is_none());
  }

  #[tokio::test(start_paused = true)]
  async fn chunk_serialization_failure_blocks_end_and_keeps_body_out_of_errors()
  {
    let sink = TestSink::confirming();
    let emitter =
      emitter_for(&sink, RetryPolicy::default(), generous_context());
    let stream_id = identity::positioned_stream_id(
      &test_source(),
      &activity_position(),
      "llm.text",
      None,
    );
    let mut started = emitter
      .stream("llm.text", None, StreamOptions::new())
      .start()
      .await
      .expect("start confirms");

    let error = started
      .delta(SecretBody("TOP_SECRET_CHUNK"))
      .await
      .expect_err("serialization fails");
    let rendered = error.to_string();
    let (_, cause) = expect_unconfirmed(error.clone());
    assert!(matches!(cause, EmitCause::Serialization(_)));
    assert!(!rendered.contains("TOP_SECRET_CHUNK"));
    let finish_error =
      started.finish().await.expect_err("no end after failure");
    assert_eq!(finish_error, error);
    let received = sink.stream(&stream_id).expect("started stream");
    assert_eq!(received.phases(), vec![Phase::Start]);
    assert!(!received.is_completed());

    let mut failed = emitter
      .stream("llm.text", Some("second"), StreamOptions::new())
      .start()
      .await
      .expect("second start confirms");
    failed
      .delta(SecretBody("SECRET"))
      .await
      .expect_err("serialization fails");
    failed.fail("bad body").await.expect("error chunk confirms");
    let second_id = identity::positioned_stream_id(
      &test_source(),
      &activity_position(),
      "llm.text",
      Some("second"),
    );
    let second = sink.stream(&second_id).expect("second stream");
    assert_eq!(second.phases(), vec![Phase::Start, Phase::Error]);
    assert!(!second.is_completed());
  }

  #[test]
  fn emitter_is_clone_send_sync() {
    fn assert_traits<T: Clone + Send + Sync>() {}

    assert_traits::<Emitter>();
    assert_traits::<Envelope>();
  }
}
