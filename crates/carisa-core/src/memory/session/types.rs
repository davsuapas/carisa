//! Serializable types that form a session journal.
//!
//! The module defines the values stored in a session journal: journal
//! records, message entries, labels, and session metadata.
//!
//! # Concepts
//!
//! - **Concept: Session journal.** A session journal is the sequence of
//!   messages a completion model receives and produces, plus internal tool
//!   records stored in the same journal. Each message record stores a
//!   [`rig_core::completion::Message`] **exactly** as it was sent or produced,
//!   provider items included: those items are what let the same model replay
//!   a turn unchanged, which keeps signed reasoning valid and the provider's
//!   prefix cache warm. Stripping them would make rig rebuild the turn from
//!   its canonical fields, changing the request prefix.
//! - **Concept: Log message.** [`LogMessage`] adds the identity a storage
//!   backend needs (a message ID, the owning agent and session, a timestamp)
//!   and an [`Etiqueta`] that marks the two records the session machinery
//!   writes on its own: the preamble and the condensation summary.
//! - **Concept: Internal record.** Internal tool call records are stored in
//!   the same journal as opaque [`LogRecord`] entries and are never returned
//!   as provider messages. Everything else is part of the conversation.
//!
//! # Behavior
//!
//! ## Message identifiers
//!
//! Workflow activities supply monotonic ULIDs; convenience constructors
//! remain available for non-workflow uses.
//!
//! ## Stored activity results
//!
//! Assistant records may also carry the serialized activity result so an
//! activity retry can return the stored result without calling the model
//! again.
//!
//! ## Reading a session
//!
//! Reading a session returns journal records. The layer preparing a model
//! request projects those records into messages, including any tool results,
//! before rig validates and shapes them for the target model.
//!
//! # Limits
//!
//! Compatibility with stored messages is tied to the `rig-core` minor
//! version; see [`RIG_CORE_VERSION`] and [`SessionMeta::rig_version`].

use std::{
  sync::Arc,
  time::{SystemTime, UNIX_EPOCH},
};

#[cfg(test)]
use std::cell::Cell;

use rig_core::completion::Message;
use serde::{Deserialize, Serialize};

use crate::identity::generate_id;
pub use crate::identity::{AgentId, SessionId};

/// Minor version of `rig-core` whose message format this build stores.
///
/// The serialized shape of [`Message`] is not part of rig's stability
/// promise: variants get renamed or removed between minors. A session log
/// records the version it was written with so a reader can tell whether the
/// stored messages are still readable by this build. Bump this value together
/// with the `rig-core` dependency in `Cargo.toml`.
pub const RIG_CORE_VERSION: &str = "0.47";

/// Unique identifier of a persisted journal record.
pub type MessageId = String;
/// Timestamp expressed as milliseconds since the Unix epoch.
pub type TimestampMillis = i64;

/// Result of attempting to append one journal record.
///
/// The storage backend determines this atomically with the insert, allowing
/// callers to avoid reading the record back unless another append already
/// stored it.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum AppendOutcome {
  /// This call created the record.
  Inserted {
    /// Identifier of the record that was appended.
    message_id: MessageId,
  },
  /// The identifier already existed, so its record was left unchanged.
  AlreadyPresent {
    /// Identifier of the existing record.
    message_id: MessageId,
  },
}

impl AppendOutcome {
  /// Creates the outcome for a newly inserted record.
  #[must_use]
  pub fn inserted(message_id: impl Into<MessageId>) -> Self {
    Self::Inserted {
      message_id: message_id.into(),
    }
  }

  /// Creates the outcome for a record whose identifier already existed.
  #[must_use]
  pub fn already_present(message_id: impl Into<MessageId>) -> Self {
    Self::AlreadyPresent {
      message_id: message_id.into(),
    }
  }

  /// Returns the identifier of the record passed to the append operation.
  #[must_use]
  pub fn message_id(&self) -> &str {
    match self {
      Self::Inserted { message_id } | Self::AlreadyPresent { message_id } => {
        message_id
      }
    }
  }
}

/// Opaque serialized journal record used during cold-storage migration.
///
/// The payload is intentionally opaque to migration. A cold backend must
/// preserve it without decoding or recompressing it.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[non_exhaustive]
pub struct StoredLogMessage {
  /// Record identifier, kept outside the payload for indexing and deduplication.
  pub id: MessageId,
  /// Serialized record bytes in the backend's native format.
  pub payload: Vec<u8>,
}

/// Label for the records the session machinery writes on its own.
///
/// It is stored apart from the message so a backend can decide where a
/// partition starts without decoding the payload.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Etiqueta {
  /// Message that belongs to the conversation itself.
  None,
  /// System prompt the agent sends ahead of the conversation.
  ///
  /// Stored once, as a [`Message::System`], so a history read back starts
  /// with it.
  Preamble,
  /// Summary that condenses the history before it.
  ///
  /// Stored as a [`Message::User`] so no model wire moves or joins it, and
  /// used by the storage backend to open a new partition.
  Condensation,
}

/// Type label of an internal journal record.
///
/// The label is explicit and serialized with the record; code never derives
/// it by parsing a record identifier.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InternalRecordKind {
  /// The call execution may have started.
  ToolCallStart,
  /// The terminal result of a tool call.
  ToolCallResult,
}

/// Internal journal record that never becomes a model message.
///
/// It shares the session journal because tool execution needs the same
/// atomic idempotent insert, active partition, and cold migration as
/// messages, while its payload belongs to the tools module that owns the
/// record format.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct InternalRecord {
  /// Deterministic record identifier.
  id: MessageId,
  /// Agent that owns the record.
  agent_id: AgentId,
  /// Session that owns the record.
  session_id: SessionId,
  /// Record creation time.
  timestamp: TimestampMillis,
  /// Explicit record kind; never derived by parsing the identifier.
  kind: InternalRecordKind,
  /// Payload owned and decoded by the subsystem that created the record.
  payload: serde_json::Value,
}

impl InternalRecord {
  /// Creates an internal record with the current timestamp.
  pub(crate) fn new(
    agent_id: &str,
    session_id: &str,
    id: impl Into<MessageId>,
    kind: InternalRecordKind,
    payload: serde_json::Value,
  ) -> Self {
    Self {
      id: id.into(),
      agent_id: agent_id.to_owned(),
      session_id: session_id.to_owned(),
      timestamp: now_millis(),
      kind,
      payload,
    }
  }

  /// Returns the deterministic record identifier.
  pub(crate) fn id(&self) -> &str {
    &self.id
  }

  /// Returns the record kind.
  pub(crate) const fn kind(&self) -> InternalRecordKind {
    self.kind
  }

  /// Takes ownership of the opaque payload.
  pub(crate) fn into_payload(self) -> serde_json::Value {
    self.payload
  }
}

/// One record in the append-only session journal.
///
/// Conversation messages are converted with `From<LogMessage>` and serialize
/// with the exact legacy [`LogMessage`] shape. Internal tool call records are
/// opaque from outside this crate, carry their explicit record kind and
/// payload, and are never returned as provider messages.
///
/// The wrapper exists so both shapes can use the same atomic insert,
/// partition, deduplication, and migration path without adding fake fields
/// to [`LogMessage`] or admitting invalid combinations of message fields.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(transparent)]
pub struct LogRecord(RecordInner);

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
enum RecordInner {
  Message(LogMessage),
  Internal(InternalRecord),
}

impl LogRecord {
  /// Wraps an internal record.
  pub(crate) const fn internal(record: InternalRecord) -> Self {
    Self(RecordInner::Internal(record))
  }

  /// Returns the journal record identifier.
  pub(crate) fn id(&self) -> &str {
    match &self.0 {
      RecordInner::Message(message) => &message.id,
      RecordInner::Internal(record) => record.id(),
    }
  }

  /// Returns the message payload when this is a message record.
  pub(crate) const fn as_message(&self) -> Option<&LogMessage> {
    match &self.0 {
      RecordInner::Message(message) => Some(message),
      RecordInner::Internal(_) => None,
    }
  }

  /// Extracts the message payload when this is a message record.
  pub(crate) fn into_message(self) -> Option<LogMessage> {
    match self.0 {
      RecordInner::Message(message) => Some(message),
      RecordInner::Internal(_) => None,
    }
  }

  /// Extracts the internal payload when this is an internal record.
  pub(crate) fn into_internal(self) -> Option<InternalRecord> {
    match self.0 {
      RecordInner::Message(_) => None,
      RecordInner::Internal(record) => Some(record),
    }
  }

  /// Returns the internal payload when this is an internal record.
  #[cfg_attr(
    not(test),
    expect(
      dead_code,
      reason = "internal record inspection is consumed by tests and future \
                tool diagnostics"
    )
  )]
  pub(crate) const fn as_internal(&self) -> Option<&InternalRecord> {
    match &self.0 {
      RecordInner::Internal(record) => Some(record),
      RecordInner::Message(_) => None,
    }
  }

  /// Returns `true` when this record holds the preamble.
  pub(crate) fn is_preamble(&self) -> bool {
    self
      .as_message()
      .is_some_and(|message| message.etiqueta == Etiqueta::Preamble)
  }

  /// Returns `true` when this record opens a new partition.
  pub(crate) fn is_condensation(&self) -> bool {
    self
      .as_message()
      .is_some_and(|message| message.etiqueta == Etiqueta::Condensation)
  }
}

impl From<LogMessage> for LogRecord {
  fn from(message: LogMessage) -> Self {
    Self(RecordInner::Message(message))
  }
}

/// Message stored in a session log.
///
/// The payload is the rig message exactly as it was sent or produced,
/// including the provider items that a model needs to replay its own turns
/// unchanged.
#[non_exhaustive]
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LogMessage {
  /// ULID of the message.
  pub id: MessageId,
  /// Agent that owns the message.
  pub agent_id: AgentId,
  /// Agent display name when the message was recorded.
  pub agent_nickname: String,
  /// Session that owns the message.
  pub session_id: SessionId,
  /// Message creation time.
  pub timestamp: TimestampMillis,
  /// Whether the record belongs to the conversation or was written by the
  /// session machinery.
  pub etiqueta: Etiqueta,
  /// Message sent to, or produced by, the completion model.
  pub message: Arc<Message>,
  /// Serialized completion trace used for idempotent activity recovery.
  ///
  /// This JSON records the model decision, including call identifiers and
  /// names. Persisted call validity is trace data and is not source of truth;
  /// recovery recalculates validity from the stored assistant message and the
  /// current tool snapshot.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub(crate) completion_output: Option<String>,
}

impl LogMessage {
  /// A conversation message, labeled [`Etiqueta::None`].
  #[must_use]
  pub fn new(agent_id: &str, session_id: &str, message: Message) -> Self {
    Self::labeled(agent_id, session_id, Etiqueta::None, Arc::new(message))
  }

  /// A conversation message with an identifier supplied by the workflow.
  pub(crate) fn new_with_id(
    agent_id: &str,
    session_id: &str,
    message: Message,
    id: impl Into<MessageId>,
  ) -> Self {
    Self::labeled_with_id(
      id.into(),
      agent_id,
      session_id,
      Etiqueta::None,
      Arc::new(message),
    )
  }

  /// Attaches the serialized activity output for idempotent recovery.
  pub(crate) fn with_completion_output(mut self, output: String) -> Self {
    self.completion_output = Some(output);
    self
  }

  /// Returns the saved completion result, when one was persisted.
  pub(crate) fn completion_output(&self) -> Option<&str> {
    self.completion_output.as_deref()
  }

  /// Stores an existing Rig system message as the session preamble.
  ///
  /// Accepts either an owned message or a shared message. Passing an
  /// [`Arc<Message>`] keeps the message allocation shared with its owner.
  #[must_use]
  pub fn preamble(
    agent_id: &str,
    session_id: &str,
    message: impl Into<Arc<Message>>,
  ) -> Self {
    Self::labeled(agent_id, session_id, Etiqueta::Preamble, message.into())
  }

  /// Stores a preamble with an identifier supplied by the workflow.
  pub(crate) fn preamble_with_id(
    agent_id: &str,
    session_id: &str,
    message: impl Into<Arc<Message>>,
    id: impl Into<MessageId>,
  ) -> Self {
    Self::labeled_with_id(
      id.into(),
      agent_id,
      session_id,
      Etiqueta::Preamble,
      message.into(),
    )
  }

  /// A condensation summary, stored as a user message.
  ///
  /// The storage backend opens a new partition with it.
  #[must_use]
  pub fn condensation(
    agent_id: &str,
    session_id: &str,
    summary: impl Into<String>,
  ) -> Self {
    Self::labeled(
      agent_id,
      session_id,
      Etiqueta::Condensation,
      Arc::new(Message::user(summary)),
    )
  }

  /// Sets the agent display name recorded with the message.
  #[must_use]
  pub fn with_agent_nickname(mut self, nickname: impl Into<String>) -> Self {
    self.agent_nickname = nickname.into();
    self
  }

  fn labeled(
    agent_id: &str,
    session_id: &str,
    etiqueta: Etiqueta,
    message: Arc<Message>,
  ) -> Self {
    Self::labeled_with_id(
      generate_id(),
      agent_id,
      session_id,
      etiqueta,
      message,
    )
  }

  fn labeled_with_id(
    id: MessageId,
    agent_id: &str,
    session_id: &str,
    etiqueta: Etiqueta,
    message: Arc<Message>,
  ) -> Self {
    Self {
      id,
      agent_id: agent_id.to_owned(),
      agent_nickname: String::new(),
      session_id: session_id.to_owned(),
      timestamp: now_millis(),
      etiqueta,
      message,
      completion_output: None,
    }
  }

  /// A message with the given identity, for deterministic tests.
  #[cfg(test)]
  pub(crate) fn with_id(
    id: impl Into<MessageId>,
    agent_id: &str,
    agent_nickname: &str,
    session_id: &str,
    timestamp: TimestampMillis,
    etiqueta: Etiqueta,
    message: Message,
  ) -> Self {
    Self {
      id: id.into(),
      agent_id: agent_id.to_owned(),
      agent_nickname: agent_nickname.to_owned(),
      session_id: session_id.to_owned(),
      timestamp,
      etiqueta,
      message: Arc::new(message),
      completion_output: None,
    }
  }
}

/// Persistent metadata for a session.
#[non_exhaustive]
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionMeta {
  /// Owning agent.
  pub agent_id: AgentId,
  /// Agent display name.
  pub agent_nickname: String,
  /// Session described by this metadata.
  pub session_id: SessionId,
  /// Creation time.
  pub created_at: TimestampMillis,
  /// Closing time, if the session was closed.
  pub closed_at: Option<TimestampMillis>,
  /// External workflow identifier, if any.
  pub workflow_id: Option<String>,
  /// Minor version of `rig-core` the session log was written with.
  ///
  /// Compare it with [`RIG_CORE_VERSION`] before replaying a stored history:
  /// a log written by another minor may not deserialize with this build.
  /// Session records written before this field existed read as empty.
  #[serde(default)]
  pub rig_version: String,
}

impl SessionMeta {
  /// Metadata for a new session, stamped with the running `rig-core`
  /// version.
  #[must_use]
  pub fn new(agent_id: &str, agent_nickname: &str, session_id: &str) -> Self {
    Self {
      agent_id: agent_id.to_owned(),
      agent_nickname: agent_nickname.to_owned(),
      session_id: session_id.to_owned(),
      created_at: now_millis(),
      closed_at: None,
      workflow_id: None,
      rig_version: RIG_CORE_VERSION.to_owned(),
    }
  }
}

/// Returns the current time as milliseconds since the Unix epoch.
///
/// Returns zero if the system clock is before the epoch.
#[must_use]
pub fn now_millis() -> TimestampMillis {
  #[cfg(test)]
  if let Some(millis) = fixed_test_now() {
    return millis;
  }
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map_or(0, |duration| {
      i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
    })
}

#[cfg(test)]
thread_local! {
  static FIXED_NOW_MILLIS: Cell<Option<TimestampMillis>> =
    const { Cell::new(None) };
}

/// Restores the thread clock when dropped.
#[cfg(test)]
pub(crate) struct FixedNowGuard {
  previous: Option<TimestampMillis>,
}

#[cfg(test)]
impl Drop for FixedNowGuard {
  fn drop(&mut self) {
    FIXED_NOW_MILLIS.with(|now| now.set(self.previous));
  }
}

#[cfg(test)]
fn fixed_test_now() -> Option<TimestampMillis> {
  FIXED_NOW_MILLIS.try_with(Cell::get).ok().flatten()
}

/// Fixes [`now_millis`] on the current test thread until the guard drops.
#[cfg(test)]
pub(crate) fn fix_now_millis(millis: TimestampMillis) -> FixedNowGuard {
  let previous = FIXED_NOW_MILLIS.with(|now| now.replace(Some(millis)));
  FixedNowGuard { previous }
}

#[cfg(test)]
mod tests {
  use rig_core::completion::message::{AssistantContent, AssistantMessage};
  use rstest::rstest;

  use super::*;

  fn provider_item() -> serde_json::Value {
    serde_json::json!({"type": "text", "text": "hello", "provider": "item"})
  }

  fn assistant_with_provider_item() -> Message {
    let text = AssistantContent::text("hello").with_native(provider_item());
    Message::Assistant(AssistantMessage::new(vec![text]))
  }

  #[test]
  fn log_message_round_trips_provider_items() {
    let log =
      LogMessage::new("agent", "session", assistant_with_provider_item());

    let serialized = serde_json::to_string(&log).expect("serialize");
    let restored: LogMessage =
      serde_json::from_str(&serialized).expect("deserialize");

    let Message::Assistant(turn) = restored.message.as_ref() else {
      panic!("expected an assistant message");
    };
    let block = turn.content.first().expect("one block should exist");
    assert_eq!(block.native_item(), Some(&provider_item()));
  }

  #[test]
  fn new_with_id_uses_the_workflow_identifier() {
    let log = LogMessage::new_with_id(
      "agent",
      "session",
      Message::user("hi"),
      "01JGFJJZ00AAAAAAAAAAAAAAAA",
    );

    assert_eq!(log.id, "01JGFJJZ00AAAAAAAAAAAAAAAA");
  }

  #[test]
  fn preamble_with_id_uses_the_workflow_identifier() {
    let log = LogMessage::preamble_with_id(
      "agent",
      "session",
      Message::system("system prompt"),
      "01JGFJJZ00AAAAAAAAAAAAAAAA",
    );

    assert_eq!(log.id, "01JGFJJZ00AAAAAAAAAAAAAAAA");
    assert_eq!(log.etiqueta, Etiqueta::Preamble);
  }

  #[test]
  fn condensation_is_a_user_message() {
    let log = LogMessage::condensation("agent", "session", "summary");

    assert_eq!(log.etiqueta, Etiqueta::Condensation);
    assert!(matches!(log.message.as_ref(), Message::User { .. }));
  }

  #[test]
  fn preamble_message_preserves_rig_message_and_identity() {
    let message = Message::system("system prompt");
    let expected = serde_json::to_value(&message).expect("message serializes");
    let log = LogMessage::preamble("agent", "session", message);

    assert_eq!(log.agent_id, "agent");
    assert_eq!(log.session_id, "session");
    assert_eq!(log.etiqueta, Etiqueta::Preamble);
    assert_eq!(
      serde_json::to_value(&log.message).expect("message serializes"),
      expected
    );
  }

  #[test]
  fn preamble_keeps_a_shared_message_allocation() {
    let message = Arc::new(Message::system("system prompt"));

    let log = LogMessage::preamble("agent", "session", Arc::clone(&message));

    assert!(Arc::ptr_eq(&message, &log.message));
  }

  #[test]
  fn new_stamps_identity_and_etiqueta() {
    let log = LogMessage::new("agent", "session", Message::user("hi"));

    assert_eq!(log.agent_id, "agent");
    assert_eq!(log.session_id, "session");
    assert_eq!(log.etiqueta, Etiqueta::None);
    assert!(log.timestamp > 0);
    assert_eq!(log.id.len(), 26);
  }

  #[test]
  fn log_record_keeps_legacy_message_json_compatible() {
    let legacy = serde_json::json!({
      "id": "01JGFJJZ00AAAAAAAAAAAAAAAA",
      "agent_id": "agent",
      "agent_nickname": "",
      "session_id": "session",
      "timestamp": 1,
      "etiqueta": "none",
      "message": {"role": "user", "content": [{"type": "text", "text": "hi"}]}
    });

    let record: LogRecord =
      serde_json::from_value(legacy).expect("legacy message decodes");
    let message = record.as_message().expect("message record");
    assert_eq!(message.id, "01JGFJJZ00AAAAAAAAAAAAAAAA");
    assert!(record.as_internal().is_none());
  }

  #[test]
  fn log_record_round_trips_internal_metadata() {
    let record = LogRecord::internal(InternalRecord::new(
      "agent",
      "session",
      "tool-call:start:1:m:1:c",
      InternalRecordKind::ToolCallStart,
      serde_json::json!({"message_id": "m", "call_id": "c"}),
    ));

    let json = serde_json::to_value(&record).expect("record serializes");
    let restored: LogRecord =
      serde_json::from_value(json).expect("record deserializes");
    let internal = restored.as_internal().expect("internal record");
    assert_eq!(internal.kind(), InternalRecordKind::ToolCallStart);
    assert_eq!(internal.id(), "tool-call:start:1:m:1:c");
    assert!(restored.as_message().is_none());
  }

  #[test]
  fn new_session_meta_records_the_rig_version() {
    let meta = SessionMeta::new("agent", "Agent", "session");

    assert_eq!(meta.rig_version, RIG_CORE_VERSION);
    assert_eq!(meta.closed_at, None);
  }

  #[rstest]
  #[case::stored_version(
    r#"{"agent_id":"agent","agent_nickname":"Agent","session_id":"session",
    "created_at":1,"closed_at":null,"workflow_id":null,
    "rig_version":"0.46"}"#,
    "0.46"
  )]
  #[case::legacy_without_version(
    r#"{"agent_id":"agent","agent_nickname":"Agent","session_id":"session",
    "created_at":1,"closed_at":null,"workflow_id":null}"#,
    ""
  )]
  fn session_meta_reads_stored_and_legacy_json(
    #[case] json: &str,
    #[case] expected_version: &str,
  ) {
    let meta: SessionMeta = serde_json::from_str(json).expect("deserialize");

    assert_eq!(meta.rig_version, expected_version);
  }
}
