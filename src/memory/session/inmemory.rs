//! Storage doubles available only while testing.
//!
//! [`InMemoryLogStorage`] mirrors the Redis partitions: the preamble lives in
//! partition `0`, conversation messages in the last partition, and a
//! condensation opens a new one. `history` only reads the active conversation
//! partition, so it never returns the preamble.

use std::{
  collections::HashMap,
  sync::{Arc, Mutex},
};

use async_trait::async_trait;
use rig_core::completion::Message;

use super::{
  error::LogError,
  storage::{ColdStorage, LogStorage, SessionMetaStore},
  types::{AppendOutcome, Etiqueta, LogMessage, SessionMeta, StoredLogMessage},
};

type SessionKey = (String, String);
type PartitionedMessages = Vec<Vec<LogMessage>>;
type MessageMap = HashMap<SessionKey, PartitionedMessages>;
type StoredMessageMap = HashMap<SessionKey, Vec<Vec<StoredLogMessage>>>;
type MetaMap = HashMap<SessionKey, SessionMeta>;

/// In-memory active storage for deterministic tests.
///
/// Mirrors the Redis backend: a condensation message closes the current
/// partition and opens a new one whose first entry is that condensation.
#[derive(Debug, Default)]
pub struct InMemoryLogStorage {
  messages: Mutex<MessageMap>,
}

impl InMemoryLogStorage {
  /// Creates an empty storage.
  #[must_use]
  pub fn new() -> Self {
    Self::default()
  }
}

#[async_trait]
impl LogStorage for InMemoryLogStorage {
  async fn append(
    &self,
    _agent_id: &str,
    _session_id: &str,
    messages: Vec<LogMessage>,
  ) -> Result<Vec<AppendOutcome>, LogError> {
    let mut outcomes = Vec::with_capacity(messages.len());
    if messages.is_empty() {
      return Ok(outcomes);
    }

    let key = session_key(_agent_id, _session_id);
    let mut stored = self.messages.lock().map_err(|_| LogError::Internal {
      message: "message lock poisoned".to_owned(),
    })?;
    let partitions = stored.entry(key).or_default();

    for message in messages {
      let message_id = message.id.clone();
      let duplicate = partitions.iter().any(|partition| {
        partition.iter().any(|stored| stored.id == message_id)
      });
      if duplicate {
        outcomes.push(AppendOutcome::AlreadyPresent { message_id });
        continue;
      }

      match message.etiqueta {
        // Redis keeps the preamble alone in partition 0, ahead of any
        // conversation. Insert that partition when the conversation was
        // appended first.
        Etiqueta::Preamble => {
          let needs_partition = partitions.first().is_none_or(|partition| {
            partition
              .iter()
              .any(|stored| stored.etiqueta != Etiqueta::Preamble)
          });
          if needs_partition {
            partitions.insert(0, Vec::new());
          }
          let partition =
            partitions.first_mut().ok_or_else(|| LogError::Internal {
              message: "preamble has no partition".to_owned(),
            })?;
          partition.push(message);
        }
        // A condensation closes the current partition and opens the next
        // one, whose first entry is the summary.
        Etiqueta::Condensation => partitions.push(vec![message]),
        // Conversation messages share the last partition unless it holds
        // only the preamble or does not exist yet.
        Etiqueta::None => {
          let needs_partition = partitions.last().is_none_or(|partition| {
            partition
              .iter()
              .all(|stored| stored.etiqueta == Etiqueta::Preamble)
          });
          if needs_partition {
            partitions.push(Vec::new());
          }
          let partition =
            partitions.last_mut().ok_or_else(|| LogError::Internal {
              message: "active session has no partition".to_owned(),
            })?;
          partition.push(message);
        }
      }
      outcomes.push(AppendOutcome::Inserted { message_id });
    }

    drop(stored);
    Ok(outcomes)
  }

  async fn find_active_message(
    &self,
    agent_id: &str,
    session_id: &str,
    message_id: &str,
  ) -> Result<Option<LogMessage>, LogError> {
    let key = session_key(agent_id, session_id);
    let stored = self.messages.lock().map_err(|_| LogError::Internal {
      message: "message lock poisoned".to_owned(),
    })?;
    Ok(
      stored
        .get(&key)
        .and_then(|partitions| partitions.last())
        .and_then(|partition| {
          partition.iter().find(|message| message.id == message_id)
        })
        .cloned(),
    )
  }

  async fn history(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<Vec<Message>, LogError> {
    let key = session_key(agent_id, session_id);
    let stored = self.messages.lock().map_err(|_| LogError::Internal {
      message: "message lock poisoned".to_owned(),
    })?;
    let messages = stored
      .get(&key)
      .and_then(|partitions| partitions.last())
      .filter(|partition| {
        partition
          .iter()
          .any(|log| log.etiqueta != Etiqueta::Preamble)
      })
      .cloned()
      .unwrap_or_default();
    drop(stored);
    Ok(
      messages
        .into_iter()
        .map(|log| Arc::unwrap_or_clone(log.message))
        .collect(),
    )
  }

  async fn drain_next_batch(
    &self,
    agent_id: &str,
    session_id: &str,
    batch_index: usize,
  ) -> Result<Option<(usize, Vec<StoredLogMessage>)>, LogError> {
    let key = session_key(agent_id, session_id);
    let stored = self.messages.lock().map_err(|_| LogError::Internal {
      message: "message lock poisoned".to_owned(),
    })?;
    let partitions = stored.get(&key).cloned().unwrap_or_default();
    drop(stored);

    let batch = partitions.get(batch_index).cloned().map(|messages| {
      messages
        .into_iter()
        .map(|message| {
          let id = message.id.clone();
          let payload = serde_json::to_vec(&message)?;
          Ok(StoredLogMessage { id, payload })
        })
        .collect::<Result<Vec<_>, serde_json::Error>>()
    });
    batch.map_or_else(
      || Ok(None),
      |batch| {
        batch
          .map(|batch| Some((batch_index.saturating_add(1), batch)))
          .map_err(LogError::from)
      },
    )
  }

  async fn delete_session(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<(), LogError> {
    let key = session_key(agent_id, session_id);
    let mut stored = self.messages.lock().map_err(|_| LogError::Internal {
      message: "message lock poisoned".to_owned(),
    })?;
    stored.remove(&key);
    drop(stored);
    Ok(())
  }
}

/// In-memory cold storage with idempotent appends and archived metadata.
#[derive(Debug, Default)]
pub struct InMemoryColdStorage {
  messages: Mutex<StoredMessageMap>,
  metadata: Mutex<MetaMap>,
}

impl InMemoryColdStorage {
  /// Creates an empty cold storage.
  #[must_use]
  pub fn new() -> Self {
    Self::default()
  }

  /// Returns messages stored for a test session.
  ///
  /// # Errors
  ///
  /// Returns an error if the internal mutex is poisoned.
  pub fn messages(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<Vec<Vec<u8>>, LogError> {
    let key = session_key(agent_id, session_id);
    let stored = self.messages.lock().map_err(|_| LogError::Internal {
      message: "message lock poisoned".to_owned(),
    })?;
    let stored_messages = stored
      .get(&key)
      .map(|partitions| partitions.concat())
      .unwrap_or_default();
    drop(stored);
    Ok(
      stored_messages
        .into_iter()
        .map(|message| message.payload)
        .collect(),
    )
  }
}

#[async_trait]
impl ColdStorage for InMemoryColdStorage {
  async fn append(
    &self,
    agent_id: &str,
    session_id: &str,
    messages: Vec<StoredLogMessage>,
  ) -> Result<(), LogError> {
    let key = session_key(agent_id, session_id);
    let mut stored = self.messages.lock().map_err(|_| LogError::Internal {
      message: "message lock poisoned".to_owned(),
    })?;
    let session = stored.entry(key).or_default();
    if session.is_empty() {
      session.push(Vec::new());
    }
    let partition = session.first_mut().ok_or_else(|| LogError::Internal {
      message: "cold session has no partition".to_owned(),
    })?;
    for message in messages {
      if partition.iter().all(|stored| stored.id != message.id) {
        partition.push(message);
      }
    }
    drop(stored);
    Ok(())
  }

  async fn put_meta(&self, meta: &SessionMeta) -> Result<(), LogError> {
    let key = session_key(&meta.agent_id, &meta.session_id);
    let mut stored = self.metadata.lock().map_err(|_| LogError::Internal {
      message: "metadata lock poisoned".to_owned(),
    })?;
    stored.insert(key, meta.clone());
    drop(stored);
    Ok(())
  }

  async fn get_meta(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<Option<SessionMeta>, LogError> {
    let key = session_key(agent_id, session_id);
    let stored = self.metadata.lock().map_err(|_| LogError::Internal {
      message: "metadata lock poisoned".to_owned(),
    })?;
    let meta = stored.get(&key).cloned();
    drop(stored);
    Ok(meta)
  }
}

/// In-memory session metadata storage.
#[derive(Debug, Default)]
pub struct InMemorySessionMetaStore {
  metadata: Mutex<MetaMap>,
}

impl InMemorySessionMetaStore {
  /// Creates an empty metadata store.
  #[must_use]
  pub fn new() -> Self {
    Self::default()
  }
}

#[async_trait]
impl SessionMetaStore for InMemorySessionMetaStore {
  async fn put_meta(&self, meta: &SessionMeta) -> Result<(), LogError> {
    let key = session_key(&meta.agent_id, &meta.session_id);
    let mut stored = self.metadata.lock().map_err(|_| LogError::Internal {
      message: "metadata lock poisoned".to_owned(),
    })?;
    stored.insert(key, meta.clone());
    drop(stored);
    Ok(())
  }

  async fn get_meta(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<Option<SessionMeta>, LogError> {
    let key = session_key(agent_id, session_id);
    let stored = self.metadata.lock().map_err(|_| LogError::Internal {
      message: "metadata lock poisoned".to_owned(),
    })?;
    let metadata = stored.get(&key).cloned();
    drop(stored);
    Ok(metadata)
  }

  async fn delete_meta(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<(), LogError> {
    let key = session_key(agent_id, session_id);
    let mut stored = self.metadata.lock().map_err(|_| LogError::Internal {
      message: "metadata lock poisoned".to_owned(),
    })?;
    stored.remove(&key);
    drop(stored);
    Ok(())
  }
}

fn session_key(agent_id: &str, session_id: &str) -> SessionKey {
  (agent_id.to_owned(), session_id.to_owned())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn message(id: &str) -> LogMessage {
    LogMessage::with_id(
      id,
      "agent",
      "Agent",
      "session",
      1,
      Etiqueta::None,
      Message::user(id),
    )
  }

  fn preamble(id: &str) -> LogMessage {
    LogMessage::with_id(
      id,
      "agent",
      "Agent",
      "session",
      1,
      Etiqueta::Preamble,
      Message::system("system prompt"),
    )
  }

  #[tokio::test]
  async fn log_storage_preserves_order() {
    let storage = InMemoryLogStorage::new();
    storage
      .append("agent", "session", vec![message("one"), message("two")])
      .await
      .expect("append should work");

    let history = storage
      .history("agent", "session")
      .await
      .expect("history should work");

    assert_eq!(history, vec![Message::user("one"), Message::user("two")]);
    storage
      .delete_session("agent", "session")
      .await
      .expect("delete should work");
    assert_eq!(
      storage
        .history("agent", "session")
        .await
        .expect("history should work"),
      Vec::new()
    );
  }

  #[tokio::test]
  async fn append_is_idempotent_by_message_id() {
    let storage = InMemoryLogStorage::new();
    let first = storage
      .append("agent", "session", vec![message("one")])
      .await
      .expect("first append should work");
    let retry = storage
      .append("agent", "session", vec![message("one")])
      .await
      .expect("retried append should work");

    assert_eq!(
      first,
      vec![AppendOutcome::Inserted {
        message_id: "one".to_owned()
      }]
    );
    assert_eq!(
      retry,
      vec![AppendOutcome::AlreadyPresent {
        message_id: "one".to_owned()
      }]
    );
    assert_eq!(
      storage
        .history("agent", "session")
        .await
        .expect("history should work"),
      vec![Message::user("one")]
    );
  }

  #[tokio::test]
  async fn history_excludes_the_preamble() {
    let storage = InMemoryLogStorage::new();
    storage
      .append("agent", "session", vec![preamble("preamble")])
      .await
      .expect("preamble append should work");
    storage
      .append("agent", "session", vec![message("one")])
      .await
      .expect("conversation append should work");

    let history = storage
      .history("agent", "session")
      .await
      .expect("history should work");

    assert_eq!(history, vec![Message::user("one")]);
  }

  #[tokio::test]
  async fn preamble_appended_after_conversation_opens_partition_zero() {
    let storage = InMemoryLogStorage::new();
    storage
      .append("agent", "session", vec![message("one")])
      .await
      .expect("conversation append should work");
    storage
      .append("agent", "session", vec![preamble("preamble")])
      .await
      .expect("preamble append should work");

    let first = storage
      .drain_next_batch("agent", "session", 0)
      .await
      .expect("first batch should work");
    assert_eq!(
      first.map(|(index, batch)| {
        (
          index,
          batch.iter().map(|item| item.id.clone()).collect::<Vec<_>>(),
        )
      }),
      Some((1, vec!["preamble".to_owned()]))
    );
    let second = storage
      .drain_next_batch("agent", "session", 1)
      .await
      .expect("second batch should work");
    assert_eq!(
      second.map(|(index, batch)| {
        (
          index,
          batch.iter().map(|item| item.id.clone()).collect::<Vec<_>>(),
        )
      }),
      Some((2, vec!["one".to_owned()]))
    );
    assert_eq!(
      storage
        .history("agent", "session")
        .await
        .expect("history should work"),
      vec![Message::user("one")]
    );
  }

  #[tokio::test]
  async fn preamble_only_history_is_empty() {
    let storage = InMemoryLogStorage::new();
    storage
      .append("agent", "session", vec![preamble("preamble")])
      .await
      .expect("preamble append should work");

    assert_eq!(
      storage
        .history("agent", "session")
        .await
        .expect("history should work"),
      Vec::new()
    );
  }

  #[tokio::test]
  async fn drain_next_batch_returns_one_batch_per_partition() {
    let storage = InMemoryLogStorage::new();
    storage
      .append(
        "agent",
        "session",
        vec![
          message("one"),
          LogMessage::with_id(
            "summary",
            "agent",
            "Agent",
            "session",
            1,
            Etiqueta::Condensation,
            Message::user("summary"),
          ),
          message("two"),
        ],
      )
      .await
      .expect("append should work");

    let first = storage
      .drain_next_batch("agent", "session", 0)
      .await
      .expect("first batch should work");
    assert_eq!(
      first.map(|(index, batch)| {
        (
          index,
          batch.iter().map(|item| item.id.clone()).collect::<Vec<_>>(),
        )
      }),
      Some((1, vec!["one".to_owned()]))
    );

    let second = storage
      .drain_next_batch("agent", "session", 1)
      .await
      .expect("second batch should work");
    assert_eq!(
      second.map(|(index, batch)| {
        (
          index,
          batch.iter().map(|item| item.id.clone()).collect::<Vec<_>>(),
        )
      }),
      Some((2, vec!["summary".to_owned(), "two".to_owned()]))
    );

    assert!(
      storage
        .drain_next_batch("agent", "session", 2)
        .await
        .expect("third batch should work")
        .is_none()
    );
  }

  #[tokio::test]
  async fn cold_storage_is_idempotent_and_metadata_round_trips() {
    let cold = InMemoryColdStorage::new();
    cold
      .append(
        "agent",
        "session",
        vec![StoredLogMessage {
          id: "one".to_owned(),
          payload: serde_json::to_vec(&message("one")).expect("serialize"),
        }],
      )
      .await
      .expect("append should work");
    cold
      .append(
        "agent",
        "session",
        vec![StoredLogMessage {
          id: "one".to_owned(),
          payload: serde_json::to_vec(&message("one")).expect("serialize"),
        }],
      )
      .await
      .expect("append should work");
    let payloads = cold.messages("agent", "session").expect("read should work");
    assert_eq!(payloads.len(), 1);
    assert_ne!(payloads.first().expect("one payload should exist").len(), 0);

    let mut archived = SessionMeta::new("agent", "Agent", "session");
    archived.closed_at = Some(2);
    cold
      .put_meta(&archived)
      .await
      .expect("cold meta should save");
    assert_eq!(
      cold
        .get_meta("agent", "session")
        .await
        .expect("cold meta should load"),
      Some(archived)
    );

    let metadata = InMemorySessionMetaStore::new();
    let mut meta = SessionMeta::new("agent", "Agent", "session");
    meta.closed_at = Some(2);
    metadata
      .put_meta(&meta)
      .await
      .expect("metadata should save");
    assert_eq!(
      metadata
        .get_meta("agent", "session")
        .await
        .expect("metadata should load"),
      Some(meta.clone())
    );
    metadata
      .delete_meta("agent", "session")
      .await
      .expect("metadata should delete");
    assert!(
      metadata
        .get_meta("agent", "session")
        .await
        .expect("metadata should load")
        .is_none()
    );
  }
}
