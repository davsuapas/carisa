//! In-memory test support for the output channel.
//!
//! Provides a scripted sink with confirmation, retryable, permanent, and
//! lost-confirmation modes, an auxiliary receiver that deduplicates by
//! `event_id`, a paused-compatible test clock, heartbeat doubles, and a shared
//! buffer for capturing trace output. This module is compiled only for tests.

#![expect(
  clippy::redundant_pub_crate,
  reason = "test support stays crate-private while other module tests consume \
            it"
)]

use std::{
  collections::{HashMap, HashSet, VecDeque},
  io,
  sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
  },
  time::Duration,
};

use async_trait::async_trait;
use tokio::time::Instant;

use super::{
  Attempt, Chunk, Envelope, EventId, MessageSink, Phase, SendError, StreamId,
  retry::{Clock, Heartbeat},
};

/// Scripted outcome of one test sink call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
  /// The sink accepts and confirms the envelope.
  Confirm,
  /// The sink rejects with a retryable error without accepting.
  Retryable,
  /// The sink rejects with a permanent error without accepting.
  Permanent,
  /// The sink accepts the envelope but loses the confirmation.
  LoseConfirmation,
}

/// One scripted reply with optional delay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reply {
  delay: Duration,
  outcome: Outcome,
}

impl Reply {
  /// Confirms immediately.
  pub(crate) const fn confirm() -> Self {
    Self {
      delay: Duration::ZERO,
      outcome: Outcome::Confirm,
    }
  }

  /// Confirms after `delay`.
  pub(crate) const fn confirm_after(delay: Duration) -> Self {
    Self {
      delay,
      outcome: Outcome::Confirm,
    }
  }

  /// Fails with a retryable error immediately.
  pub(crate) const fn retryable() -> Self {
    Self::retryable_after(Duration::ZERO)
  }

  /// Fails with a retryable error after `delay`.
  pub(crate) const fn retryable_after(delay: Duration) -> Self {
    Self {
      delay,
      outcome: Outcome::Retryable,
    }
  }

  /// Fails with a permanent error immediately.
  pub(crate) const fn permanent() -> Self {
    Self {
      delay: Duration::ZERO,
      outcome: Outcome::Permanent,
    }
  }

  /// Accepts the envelope and loses the confirmation.
  pub(crate) const fn lose_confirmation() -> Self {
    Self {
      delay: Duration::ZERO,
      outcome: Outcome::LoseConfirmation,
    }
  }
}

/// Reconstructed chunked stream at its current attempt.
///
/// The auxiliary test receiver keeps only the chunks of the highest attempt
/// seen for each `stream_id` and discards chunks from older attempts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReceivedStream {
  attempt: Attempt,
  chunks: Vec<Envelope>,
  deltas: Vec<serde_json::Value>,
  started: bool,
  completed: bool,
  error: Option<serde_json::Value>,
}

impl ReceivedStream {
  fn new(attempt: Attempt) -> Self {
    Self {
      attempt,
      chunks: Vec::new(),
      deltas: Vec::new(),
      started: false,
      completed: false,
      error: None,
    }
  }

  fn accept(&mut self, envelope: &Envelope, chunk: &Chunk) {
    self.chunks.push(envelope.clone());
    match chunk.phase() {
      Phase::Start => {
        self.started = true;
        self.completed = false;
        self.error = None;
      }
      Phase::Delta => {
        if self.started && !self.completed && self.error.is_none() {
          self.deltas.push(envelope.body().clone());
        }
      }
      Phase::End => {
        if self.started && self.error.is_none() {
          self.completed = true;
        }
      }
      Phase::Error => {
        self.error = Some(envelope.body().clone());
        self.completed = false;
      }
    }
  }

  /// Returns the attempt of the retained generation.
  pub(crate) const fn attempt(&self) -> Attempt {
    self.attempt
  }

  /// Returns the retained chunks in arrival order.
  pub(crate) fn chunks(&self) -> &[Envelope] {
    &self.chunks
  }

  /// Returns the phases of the retained chunks.
  pub(crate) fn phases(&self) -> Vec<Phase> {
    self
      .chunks
      .iter()
      .filter_map(|envelope| envelope.chunk().map(Chunk::phase))
      .collect()
  }

  /// Returns the indexes of the retained chunks.
  pub(crate) fn indexes(&self) -> Vec<u32> {
    self
      .chunks
      .iter()
      .filter_map(|envelope| envelope.chunk().map(Chunk::index))
      .collect()
  }

  /// Returns the delta bodies accumulated in order.
  pub(crate) fn deltas(&self) -> &[serde_json::Value] {
    &self.deltas
  }

  /// Returns whether a `Start` chunk was accepted.
  pub(crate) const fn is_started(&self) -> bool {
    self.started
  }

  /// Returns whether an `End` chunk was accepted without a later error.
  pub(crate) const fn is_completed(&self) -> bool {
    self.completed
  }

  /// Returns the error body when an `Error` chunk was accepted.
  pub(crate) const fn error(&self) -> Option<&serde_json::Value> {
    self.error.as_ref()
  }
}

/// Auxiliary test receiver that deduplicates by `event_id` and reconstructs
/// streams by `stream_id`.
#[derive(Debug, Default)]
struct Receiver {
  events: Vec<Envelope>,
  ids: HashSet<EventId>,
  streams: HashMap<StreamId, ReceivedStream>,
  duplicates: usize,
}

impl Receiver {
  fn accept(&mut self, envelope: &Envelope) {
    if !self.ids.insert(envelope.event_id().clone()) {
      self.duplicates = self.duplicates.saturating_add(1);
      return;
    }
    self.events.push(envelope.clone());
    let Some(chunk) = envelope.chunk() else {
      return;
    };
    let stream_id = chunk.stream_id();
    let attempt = chunk.attempt();
    match self.streams.get_mut(stream_id) {
      Some(state) if attempt < state.attempt => {}
      Some(state) if attempt == state.attempt => state.accept(envelope, chunk),
      Some(state) => {
        *state = ReceivedStream::new(attempt);
        state.accept(envelope, chunk);
      }
      None => {
        let mut state = ReceivedStream::new(attempt);
        state.accept(envelope, chunk);
        self.streams.insert(stream_id.clone(), state);
      }
    }
  }
}

#[derive(Debug)]
struct SinkState {
  replies: VecDeque<Reply>,
  default: Reply,
  sent: Vec<Envelope>,
  attempt_times: Vec<Instant>,
  receiver: Receiver,
}

/// In-memory test sink with confirmation, failure, and lost-confirmation
/// modes.
#[derive(Debug, Clone)]
pub(crate) struct TestSink {
  inner: Arc<Mutex<SinkState>>,
}

impl TestSink {
  /// Builds a sink that confirms every call immediately.
  pub(crate) fn confirming() -> Self {
    Self::scripted([], Reply::confirm())
  }

  /// Builds a sink that consumes `replies` in order and then repeats
  /// `default`.
  pub(crate) fn scripted(
    replies: impl IntoIterator<Item = Reply>,
    default: Reply,
  ) -> Self {
    Self {
      inner: Arc::new(Mutex::new(SinkState {
        replies: replies.into_iter().collect(),
        default,
        sent: Vec::new(),
        attempt_times: Vec::new(),
        receiver: Receiver::default(),
      })),
    }
  }

  /// Returns every envelope offered to the sink, including retries.
  pub(crate) fn sent(&self) -> Vec<Envelope> {
    self
      .inner
      .lock()
      .expect("sink lock is not poisoned")
      .sent
      .clone()
  }

  /// Returns how many send calls started.
  pub(crate) fn sends(&self) -> usize {
    self
      .inner
      .lock()
      .expect("sink lock is not poisoned")
      .sent
      .len()
  }

  /// Returns the start time of every send call.
  pub(crate) fn attempt_times(&self) -> Vec<Instant> {
    self
      .inner
      .lock()
      .expect("sink lock is not poisoned")
      .attempt_times
      .clone()
  }

  /// Returns deduplicated accepted envelopes.
  pub(crate) fn received(&self) -> Vec<Envelope> {
    self
      .inner
      .lock()
      .expect("sink lock is not poisoned")
      .receiver
      .events
      .clone()
  }

  /// Returns how many accepted duplicates the receiver discarded.
  pub(crate) fn duplicates(&self) -> usize {
    self
      .inner
      .lock()
      .expect("sink lock is not poisoned")
      .receiver
      .duplicates
  }

  /// Returns the reconstructed stream for `stream_id`, if any chunk arrived.
  pub(crate) fn stream(&self, stream_id: &StreamId) -> Option<ReceivedStream> {
    self
      .inner
      .lock()
      .expect("sink lock is not poisoned")
      .receiver
      .streams
      .get(stream_id)
      .cloned()
  }

  fn record(&self, envelope: &Envelope) {
    self
      .inner
      .lock()
      .expect("sink lock is not poisoned")
      .receiver
      .accept(envelope);
  }
}

#[async_trait]
impl MessageSink for TestSink {
  async fn send(&self, envelope: &Envelope) -> Result<(), SendError> {
    let reply = {
      let mut state = self.inner.lock().expect("sink lock is not poisoned");
      state.attempt_times.push(Instant::now());
      state.sent.push(envelope.clone());
      state.replies.pop_front().unwrap_or(state.default)
    };

    if !reply.delay.is_zero() {
      tokio::time::sleep(reply.delay).await;
    }

    match reply.outcome {
      Outcome::Confirm => {
        self.record(envelope);
        Ok(())
      }
      Outcome::Retryable => Err(SendError::Retryable {
        message: "transient".to_owned(),
      }),
      Outcome::Permanent => Err(SendError::Permanent {
        message: "permanent".to_owned(),
      }),
      Outcome::LoseConfirmation => {
        self.record(envelope);
        Err(SendError::Retryable {
          message: "confirmation lost".to_owned(),
        })
      }
    }
  }
}

/// Test clock with fixed Unix wall time and Tokio's monotonic clock.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TestClock {
  unix_millis: u64,
}

impl TestClock {
  /// Builds a clock with the given Unix epoch milliseconds.
  pub(crate) const fn new(unix_millis: u64) -> Self {
    Self { unix_millis }
  }
}

#[async_trait]
impl Clock for TestClock {
  fn now(&self) -> Instant {
    Instant::now()
  }

  fn unix_millis(&self) -> u64 {
    self.unix_millis
  }

  async fn sleep_until(&self, deadline: Instant) {
    tokio::time::sleep_until(deadline).await;
  }
}

/// Heartbeat test double that records beat instants.
#[derive(Debug, Default)]
pub(crate) struct CountingHeartbeat {
  beats: Mutex<Vec<Instant>>,
}

impl CountingHeartbeat {
  /// Builds an empty heartbeat recorder.
  pub(crate) fn new() -> Self {
    Self::default()
  }

  /// Returns how many beats were recorded.
  pub(crate) fn count(&self) -> usize {
    self
      .beats
      .lock()
      .expect("heartbeat lock is not poisoned")
      .len()
  }

  /// Returns the recorded beat instants.
  pub(crate) fn beats(&self) -> Vec<Instant> {
    self
      .beats
      .lock()
      .expect("heartbeat lock is not poisoned")
      .clone()
  }
}

#[async_trait]
impl Heartbeat for CountingHeartbeat {
  async fn beat(&self) -> Result<(), String> {
    self
      .beats
      .lock()
      .expect("heartbeat lock is not poisoned")
      .push(Instant::now());
    Ok(())
  }
}

/// Heartbeat test double that fails on every call.
#[derive(Debug)]
pub(crate) struct FailingHeartbeat {
  message: String,
  calls: AtomicUsize,
}

impl FailingHeartbeat {
  /// Builds a failing heartbeat with its diagnostic message.
  pub(crate) fn new(message: impl Into<String>) -> Self {
    Self {
      message: message.into(),
      calls: AtomicUsize::new(0),
    }
  }

  /// Returns how many times the heartbeat was attempted.
  pub(crate) fn calls(&self) -> usize {
    self.calls.load(Ordering::SeqCst)
  }
}

#[async_trait]
impl Heartbeat for FailingHeartbeat {
  async fn beat(&self) -> Result<(), String> {
    self.calls.fetch_add(1, Ordering::SeqCst);
    Err(self.message.clone())
  }
}

/// Cloneable in-memory buffer used to capture tracing output.
#[derive(Debug, Clone, Default)]
pub(crate) struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl SharedBuffer {
  /// Returns the captured bytes as UTF-8 text.
  pub(crate) fn contents(&self) -> String {
    String::from_utf8_lossy(
      &self.0.lock().expect("buffer lock is not poisoned"),
    )
    .into_owned()
  }
}

impl io::Write for SharedBuffer {
  fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
    self
      .0
      .lock()
      .expect("buffer lock is not poisoned")
      .extend_from_slice(buf);
    Ok(buf.len())
  }

  fn flush(&mut self) -> io::Result<()> {
    Ok(())
  }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedBuffer {
  type Writer = Self;

  fn make_writer(&'a self) -> Self::Writer {
    self.clone()
  }
}
