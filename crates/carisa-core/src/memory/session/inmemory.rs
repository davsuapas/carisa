//! In-memory storage implementations intended for deterministic tests.
//!
//! The module provides [`InMemoryLogStorage`], [`InMemoryColdStorage`], and
//! [`InMemorySessionMetaStore`] as in-memory implementations of the session
//! journal storage contracts.
//!
//! # Behavior
//!
//! ## Partitioning
//!
//! [`InMemoryLogStorage`] mirrors the Redis partitions: the preamble lives in
//! partition `0`, conversation messages in the last partition, and a
//! condensation opens a new one. `active_records` only reads the active
//! conversation partition, so it never returns the preamble.
//!
//! # Limits
//!
//! The stores keep all state in process memory and do not persist it.

use std::{collections::HashMap, sync::Mutex};

use super::{
  error::LogError,
  storage::{ColdStorage, LogStorage, SessionMetaStore},
  types::{AppendOutcome, LogRecord, SessionMeta, StoredLogMessage},
};
use async_trait::async_trait;

type SessionKey = (String, String);
type PartitionedRecords = Vec<Vec<LogRecord>>;
type RecordMap = HashMap<SessionKey, PartitionedRecords>;
type StoredMessageMap = HashMap<SessionKey, Vec<Vec<StoredLogMessage>>>;
type MetaMap = HashMap<SessionKey, SessionMeta>;

/// In-memory active storage for deterministic tests.
///
/// Mirrors the Redis backend: a condensation message closes the current
/// partition and opens a new one whose first entry is that condensation.
#[derive(Debug, Default)]
pub struct InMemoryLogStorage {
  messages: Mutex<RecordMap>,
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
    records: Vec<LogRecord>,
  ) -> Result<Vec<AppendOutcome>, LogError> {
    let mut outcomes = Vec::with_capacity(records.len());
    if records.is_empty() {
      return Ok(outcomes);
    }

    let key = session_key(_agent_id, _session_id);
    let mut stored = self.messages.lock().map_err(|_| LogError::Internal {
      message: "message lock poisoned".to_owned(),
    })?;
    let partitions = stored.entry(key).or_default();

    for record in records {
      let message_id = record.id().to_owned();
      let duplicate = partitions.iter().any(|partition| {
        partition.iter().any(|stored| stored.id() == message_id)
      });
      if duplicate {
        outcomes.push(AppendOutcome::AlreadyPresent { message_id });
        continue;
      }

      if record.is_preamble() {
        // Redis keeps the preamble alone in partition 0, ahead of any
        // conversation. Insert that partition when the conversation was
        // appended first.
        let needs_partition = partitions.first().is_none_or(|partition| {
          partition.iter().any(|stored| !stored.is_preamble())
        });
        if needs_partition {
          partitions.insert(0, Vec::new());
        }
        let partition =
          partitions.first_mut().ok_or_else(|| LogError::Internal {
            message: "preamble has no partition".to_owned(),
          })?;
        partition.push(record);
      } else if record.is_condensation() {
        // A condensation closes the current partition and opens the next
        // one, whose first entry is the summary.
        partitions.push(vec![record]);
      } else {
        // Conversation messages and internal records share the last partition
        // unless it holds only the preamble or does not exist yet.
        let needs_partition = partitions
          .last()
          .is_none_or(|partition| partition.iter().all(LogRecord::is_preamble));
        if needs_partition {
          partitions.push(Vec::new());
        }
        let partition =
          partitions.last_mut().ok_or_else(|| LogError::Internal {
            message: "active session has no partition".to_owned(),
          })?;
        partition.push(record);
      }
      outcomes.push(AppendOutcome::Inserted { message_id });
    }

    drop(stored);
    Ok(outcomes)
  }

  async fn find_active_record(
    &self,
    agent_id: &str,
    session_id: &str,
    record_id: &str,
  ) -> Result<Option<LogRecord>, LogError> {
    let key = session_key(agent_id, session_id);
    let stored = self.messages.lock().map_err(|_| LogError::Internal {
      message: "message lock poisoned".to_owned(),
    })?;
    Ok(
      stored
        .get(&key)
        .and_then(|partitions| partitions.last())
        .filter(|partition| {
          partition.iter().any(|record| !record.is_preamble())
        })
        .and_then(|partition| {
          partition.iter().find(|record| record.id() == record_id)
        })
        .cloned(),
    )
  }

  async fn active_records(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<Vec<LogRecord>, LogError> {
    let key = session_key(agent_id, session_id);
    let stored = self.messages.lock().map_err(|_| LogError::Internal {
      message: "message lock poisoned".to_owned(),
    })?;
    let records = stored
      .get(&key)
      .and_then(|partitions| partitions.last())
      .filter(|partition| partition.iter().any(|record| !record.is_preamble()))
      .cloned()
      .unwrap_or_default();
    drop(stored);
    Ok(records)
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
    let batch = stored
      .get(&key)
      .and_then(|partitions| partitions.get(batch_index))
      .cloned();
    drop(stored);

    let batch = batch.map(|records| {
      records
        .into_iter()
        .map(|record| {
          let id = record.id().to_owned();
          let payload = serde_json::to_vec(&record)?;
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
  use rig_core::completion::Message;

  use super::*;
  use crate::memory::session::{Etiqueta, LogMessage};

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

  async fn active_messages(storage: &InMemoryLogStorage) -> Vec<Message> {
    storage
      .active_records("agent", "session")
      .await
      .expect("active records should be readable")
      .into_iter()
      .filter_map(LogRecord::into_message)
      .map(|message| std::sync::Arc::unwrap_or_clone(message.message))
      .collect()
  }

  #[tokio::test]
  async fn log_storage_preserves_order() {
    let storage = InMemoryLogStorage::new();
    storage
      .append(
        "agent",
        "session",
        vec![message("one").into(), message("two").into()],
      )
      .await
      .expect("append should work");

    assert_eq!(
      active_messages(&storage).await,
      vec![Message::user("one"), Message::user("two")]
    );
    storage
      .delete_session("agent", "session")
      .await
      .expect("delete should work");
    assert_eq!(active_messages(&storage).await, Vec::new());
  }

  #[tokio::test]
  async fn append_is_idempotent_by_message_id() {
    let storage = InMemoryLogStorage::new();
    let first = storage
      .append("agent", "session", vec![message("one").into()])
      .await
      .expect("first append should work");
    let retry = storage
      .append("agent", "session", vec![message("one").into()])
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
    assert_eq!(active_messages(&storage).await, vec![Message::user("one")]);
  }

  #[tokio::test]
  async fn active_records_exclude_the_preamble() {
    let storage = InMemoryLogStorage::new();
    storage
      .append("agent", "session", vec![preamble("preamble").into()])
      .await
      .expect("preamble append should work");
    storage
      .append("agent", "session", vec![message("one").into()])
      .await
      .expect("conversation append should work");

    assert_eq!(active_messages(&storage).await, vec![Message::user("one")]);
  }

  #[tokio::test]
  async fn find_active_record_does_not_return_the_preamble_partition() {
    let storage = InMemoryLogStorage::new();
    storage
      .append("agent", "session", vec![preamble("preamble").into()])
      .await
      .expect("preamble append should work");

    let found = storage
      .find_active_record("agent", "session", "preamble")
      .await
      .expect("record lookup should work");

    assert!(found.is_none());
  }

  #[tokio::test]
  async fn preamble_appended_after_conversation_opens_partition_zero() {
    let storage = InMemoryLogStorage::new();
    storage
      .append("agent", "session", vec![message("one").into()])
      .await
      .expect("conversation append should work");
    storage
      .append("agent", "session", vec![preamble("preamble").into()])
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
    assert_eq!(active_messages(&storage).await, vec![Message::user("one")]);
  }

  #[tokio::test]
  async fn preamble_only_active_records_are_empty() {
    let storage = InMemoryLogStorage::new();
    storage
      .append("agent", "session", vec![preamble("preamble").into()])
      .await
      .expect("preamble append should work");

    assert_eq!(active_messages(&storage).await, Vec::new());
  }

  #[tokio::test]
  async fn drain_next_batch_returns_one_batch_per_partition() {
    let storage = InMemoryLogStorage::new();
    storage
      .append(
        "agent",
        "session",
        vec![
          message("one").into(),
          LogMessage::with_id(
            "summary",
            "agent",
            "Agent",
            "session",
            1,
            Etiqueta::Condensation,
            Message::user("summary"),
          )
          .into(),
          message("two").into(),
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
