//! Asynchronous contracts for storing session journal records and metadata.
//!
//! The module defines [`LogStorage`] for an active session journal,
//! [`ColdStorage`] for migrated records, and [`SessionMetaStore`] for
//! lightweight session metadata. Backend implementations live in the
//! corresponding storage modules.

use async_trait::async_trait;

use super::{
  error::LogError,
  types::{AppendOutcome, LogRecord, SessionMeta, StoredLogMessage},
};

/// Active backend for a session's ordered journal.
#[async_trait]
pub trait LogStorage: Send + Sync {
  /// Appends journal records and returns one outcome for each input, in order.
  ///
  /// Messages and internal journal records share the same atomic, idempotent
  /// insert. The outcome distinguishes a new insert from an existing ID
  /// without requiring a separate lookup. Existing records are preserved.
  ///
  /// Records representing successive states are appended separately. Two
  /// concurrent writers of the same record observe one `Inserted` and one
  /// `AlreadyPresent`; the loser reads the winner instead of overwriting it.
  async fn append(
    &self,
    agent_id: &str,
    session_id: &str,
    records: Vec<LogRecord>,
  ) -> Result<Vec<AppendOutcome>, LogError>;

  /// Finds a journal record by ID in the active conversation partition.
  ///
  /// The preamble partition and archived conversation partitions are not
  /// searched. A record just appended to the active partition must be
  /// immediately visible here.
  async fn find_active_record(
    &self,
    agent_id: &str,
    session_id: &str,
    record_id: &str,
  ) -> Result<Option<LogRecord>, LogError>;

  /// Returns every record of the active conversation partition in
  /// deterministic order.
  ///
  /// Message records keep chronological order; internal records may be
  /// interleaved anywhere because callers index them by deterministic ID.
  /// Callers project this journal into provider messages without requiring
  /// the storage backend to interpret internal records.
  async fn active_records(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<Vec<LogRecord>, LogError>;

  /// Reads the next batch of journal records for a session, without exposing
  /// how the backend stores them internally.
  ///
  /// `batch_index` is an opaque cursor for the caller; the backend decides how
  /// to map that cursor to the next in-memory batch. Returning `None` means the
  /// session has no more batches to migrate.
  async fn drain_next_batch(
    &self,
    agent_id: &str,
    session_id: &str,
    batch_index: usize,
  ) -> Result<Option<(usize, Vec<StoredLogMessage>)>, LogError>;

  /// Deletes the journal for a session.
  async fn delete_session(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<(), LogError>;
}

/// Cold backend for retaining migrated journal records idempotently.
#[async_trait]
pub trait ColdStorage: Send + Sync {
  /// Appends opaque record payloads without duplicating stored identifiers.
  ///
  /// The payload must be stored without decompression or recompression.
  /// Decoding belongs to the read path, not migration.
  async fn append(
    &self,
    agent_id: &str,
    session_id: &str,
    records: Vec<StoredLogMessage>,
  ) -> Result<(), LogError>;

  /// Stores or replaces archived session metadata.
  async fn put_meta(&self, meta: &SessionMeta) -> Result<(), LogError>;

  /// Gets archived metadata if the session exists.
  async fn get_meta(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<Option<SessionMeta>, LogError>;
}

/// Independent backend for lightweight session metadata.
#[async_trait]
pub trait SessionMetaStore: Send + Sync {
  /// Stores or replaces a session's metadata.
  async fn put_meta(&self, meta: &SessionMeta) -> Result<(), LogError>;

  /// Gets metadata if the session exists.
  async fn get_meta(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<Option<SessionMeta>, LogError>;

  /// Deletes a session's metadata.
  async fn delete_meta(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<(), LogError>;
}
