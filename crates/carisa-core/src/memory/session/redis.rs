//! Redis implementation of active session journal and metadata storage.
//!
//! The module implements [`LogStorage`] and [`SessionMetaStore`] on Redis,
//! storing session records in per-session partitions and metadata as JSON.
//! See [`RedisLogStorage::builder`] for a complete construction example with
//! custom compression settings, and [`RedisLogStorage::new`] for the default
//! setup. The examples live on those items so they stay next to the API they
//! describe.
//!
//! # Concepts
//!
//! - **Concept: Session partition.** Session records are stored in
//!   per-session partitions. Each partition is a Redis hash whose fields are
//!   record ids and whose values are zstd-compressed JSON payloads. Message
//!   records preserve their legacy `LogMessage` representation, including
//!   provider items; internal records share the same journal without being
//!   interpreted as provider messages.
//!
//! # Behavior
//!
//! ## Partitioning
//!
//! A condensation message closes the current partition and opens a new one
//! whose first entry is that condensation. This keeps the active journal
//! small: `active_records` only ever reads the current partition.
//!
//! ## Drain and deletion
//!
//! `drain_next_batch` reads the partition at the requested cursor, returns
//! its records sorted by id with the next cursor, and returns `None` when the
//! cursor is beyond the current partition pointer or the partition is empty.
//! `delete_session` deletes the pointer and every partition from `0` through
//! the current pointer; when the pointer is missing it uses partition `1`.
//!
//! # Limits
//!
//! `append` is expected to receive few records per call, so records are
//! compressed one by one.
//!
//! A `batch_index` that cannot be represented as an `i64` fails with
//! [`LogError::InvalidBatchIndex`].
//!
//! # How it works
//!
//! ## Key layout
//!
//! ```text
//! session:{agent_id}:{session_id}:part:{partition}   HASH<MessageId, payload>
//! session:{agent_id}:{session_id}:current_partition  integer
//! meta:{agent_id}:{session_id}                       JSON SessionMeta
//! ```
//!
//! Partition `0` (`INITIAL_PARTITION`) holds the optional preamble.
//! Conversation messages start in partition `1`; condensations advance the
//! active conversation partition.
//!
//! ## Write path (`append`)
//!
//! `append` reads the partition pointer (defaulting to `1`) and writes
//! conversation and internal records with `HSETNX` into the active partition,
//! inside one atomic pipeline. Existing record ids are left unchanged. A
//! preamble is written only if its id is absent from partition `0`. A
//! condensation advances the pointer and writes its message only if the
//! message id is absent from the newly opened partition. Missing or legacy
//! pointers below `1` are normalized to `1` in the same pipeline. The pipeline
//! returns each insert result so callers can distinguish new writes from
//! duplicates without another read.
//!
//! The hash acts as both index and data, so a read needs no separate index
//! lookup.
//!
//! `find_active_record` uses the partition pointer and `HGET` to recover one
//! journal record without scanning older partitions.
//!
//! ## Read path (`active_records`)
//!
//! `active_records` resolves the active conversation partition with `GET`,
//! never reading partition `0`, and then reads it with a single `HGETALL`.
//! Since `HGETALL` does not guarantee field order, decoded records are sorted
//! by id. ULID message ids retain chronological order; internal records are
//! located by their deterministic ids. The caller projects records into model
//! messages, keeping tool-result policy outside the storage backend.
//!
//! ## Compression and the blocking pool
//!
//! Payloads are compressed with zstd (default level `3`). Compression and
//! decompression are CPU-bound, so work above `compress_blocking_threshold` is
//! moved to the blocking pool with `tokio::task::spawn_blocking`. The
//! threshold is applied per record when compressing and to the whole batch
//! when decompressing a partition. The default threshold is 8 KiB
//! (`DEFAULT_COMPRESS_BLOCKING_THRESHOLD`). Compression takes the blocking
//! path when the serialized JSON length is not less than the threshold;
//! decompression takes it when the combined compressed payload length is not
//! less than the threshold.

use std::collections::HashMap;

use async_trait::async_trait;
use redis::{AsyncCommands, Client, aio::ConnectionManager};

use crate::session::{
  AppendOutcome, LogError, LogRecord, SessionMeta, StoredLogMessage,
  storage::{LogStorage, SessionMetaStore},
};

impl From<redis::RedisError> for LogError {
  fn from(error: redis::RedisError) -> Self {
    Self::Storage {
      source: Box::new(error),
    }
  }
}

const SESSION_KEY_PREFIX: &str = "session";
const META_KEY_PREFIX: &str = "meta";
const PART_KEY_SUFFIX: &str = "part";
const CURRENT_PARTITION_KEY_SUFFIX: &str = "current_partition";

/// Number of the first partition created for a session.
const INITIAL_PARTITION: i64 = 0;
const FIRST_CONVERSATION_PARTITION: i64 = INITIAL_PARTITION + 1;

const INSERT_CONDENSATION_IF_ID_ABSENT: &str = concat!(
  "if redis.call('HEXISTS', KEYS[1], ARGV[1]) == 0 then ",
  "redis.call('INCR', KEYS[2]); ",
  "redis.call('HSET', KEYS[1], ARGV[1], ARGV[2]) ",
  "return 1 else return 0 end",
);

const DEFAULT_ZSTD_LEVEL: i32 = 3;
const DEFAULT_COMPRESS_BLOCKING_THRESHOLD: usize = 8 * 1024;

/// Redis storage for session messages and metadata.
///
/// Generic over the connection type `C` so tests can substitute
/// `redis_test::MockRedisConnection` for the real
/// `redis::aio::ConnectionManager`. Production code is unaffected:
/// `RedisLogStorage::new(client)` still returns
/// `RedisLogStorage<ConnectionManager>` (i.e. plain `RedisLogStorage`,
/// via the default type parameter).
#[derive(Debug, Clone)]
pub struct RedisLogStorage<C = ConnectionManager> {
  connection: C,
  zstd_level: i32,
  compress_blocking_threshold: usize,
}

impl RedisLogStorage<ConnectionManager> {
  /// Creates storage from a Redis client, using default settings.
  ///
  /// # Errors
  ///
  /// Returns an error if Redis connection management cannot be initialized.
  ///
  /// # Examples
  ///
  /// ```no_run
  /// use carisa_core::memory::session::redis::RedisLogStorage;
  /// use redis::Client;
  ///
  /// #[tokio::main]
  /// async fn main() -> Result<(), Box<dyn std::error::Error>> {
  ///   let client = Client::open("redis://127.0.0.1:6379")?;
  ///   let storage = RedisLogStorage::new(client).await?;
  ///   Ok(())
  /// }
  /// ```
  pub async fn new(client: Client) -> Result<Self, LogError> {
    Self::builder(client).build().await
  }

  /// Starts a builder for storage with non-default settings.
  ///
  /// # Examples
  ///
  /// ```no_run
  /// use carisa_core::memory::session::redis::RedisLogStorage;
  /// use redis::Client;
  ///
  /// #[tokio::main]
  /// async fn main() -> Result<(), Box<dyn std::error::Error>> {
  ///   let client = Client::open("redis://127.0.0.1:6379")?;
  ///   let storage = RedisLogStorage::builder(client)
  ///     .zstd_level(6)
  ///     .compress_blocking_threshold(64 * 1024)
  ///     .build()
  ///     .await?;
  ///   Ok(())
  /// }
  /// ```
  pub const fn builder(client: Client) -> RedisLogStorageBuilder {
    RedisLogStorageBuilder::new(client)
  }
}

impl<C> RedisLogStorage<C> {
  /// Builds storage directly from an already-constructed connection,
  /// bypassing `Client`/`ConnectionManager`. Used by tests to inject
  /// `MockRedisConnection`; not exposed outside this crate because
  /// production code should go through `new`/`builder`.
  #[cfg(test)]
  pub(crate) const fn from_parts(
    connection: C,
    zstd_level: i32,
    compress_blocking_threshold: usize,
  ) -> Self {
    Self {
      connection,
      zstd_level,
      compress_blocking_threshold,
    }
  }
}

impl<C> RedisLogStorage<C>
where
  C: redis::aio::ConnectionLike + Clone + Send + Sync + 'static,
{
  /// Compresses a single message.
  ///
  /// `append` is expected to receive few messages per call, so compression
  /// stays per message: large payloads are offloaded to the blocking pool
  /// individually, small ones run inline.
  async fn encode_record_sized(
    &self,
    record: &LogRecord,
  ) -> Result<Vec<u8>, LogError> {
    let json = serde_json::to_vec(record)?;
    let level = self.zstd_level;

    if json.len() < self.compress_blocking_threshold {
      return compress(&json, level);
    }

    tokio::task::spawn_blocking(move || compress(&json, level))
      .await
      .map_err(LogError::Task)?
  }

  /// Decodes one compressed payload into a journal record.
  async fn decode_record_sized(
    &self,
    payload: Vec<u8>,
  ) -> Result<LogRecord, LogError> {
    if payload.len() < self.compress_blocking_threshold {
      decompress(&payload)
    } else {
      tokio::task::spawn_blocking(move || decompress(&payload))
        .await
        .map_err(LogError::Task)?
    }
  }
}

/// Builder for configuring a Redis log storage.
///
/// Create one with [`RedisLogStorage::builder`].
#[derive(Debug)]
pub struct RedisLogStorageBuilder {
  client: Client,
  zstd_level: i32,
  compress_blocking_threshold: usize,
}

impl RedisLogStorageBuilder {
  const fn new(client: Client) -> Self {
    Self {
      client,
      zstd_level: DEFAULT_ZSTD_LEVEL,
      compress_blocking_threshold: DEFAULT_COMPRESS_BLOCKING_THRESHOLD,
    }
  }

  /// Sets the Zstandard compression level.
  #[must_use]
  pub const fn zstd_level(mut self, level: i32) -> Self {
    self.zstd_level = level;
    self
  }

  /// Sets the payload size at which compression runs on the blocking pool.
  #[must_use]
  pub const fn compress_blocking_threshold(mut self, threshold: usize) -> Self {
    self.compress_blocking_threshold = threshold;
    self
  }

  /// Builds a configured Redis storage using a managed connection.
  ///
  /// # Errors
  ///
  /// Returns an error if the Redis client cannot create a connection manager.
  pub async fn build(
    self,
  ) -> Result<RedisLogStorage<ConnectionManager>, LogError> {
    Ok(RedisLogStorage {
      connection: self.client.get_connection_manager().await?,
      zstd_level: self.zstd_level,
      compress_blocking_threshold: self.compress_blocking_threshold,
    })
  }
}

#[async_trait]
impl<C> LogStorage for RedisLogStorage<C>
where
  C: redis::aio::ConnectionLike + Clone + Send + Sync + 'static,
{
  async fn append(
    &self,
    agent_id: &str,
    session_id: &str,
    records: Vec<LogRecord>,
  ) -> Result<Vec<AppendOutcome>, LogError> {
    if records.is_empty() {
      return Ok(Vec::new());
    }

    let mut encoded: Vec<(String, Vec<u8>, RecordPlacement)> =
      Vec::with_capacity(records.len());
    for record in records {
      let payload = self.encode_record_sized(&record).await?;
      let placement = record_placement(&record);
      encoded.push((record.id().to_owned(), payload, placement));
    }

    let mut connection = self.connection.clone();
    let pointer_key = current_partition_key(agent_id, session_id);

    let current: Option<i64> = redis::cmd("GET")
      .arg(&pointer_key)
      .query_async(&mut connection)
      .await?;
    let mut partition = current
      .unwrap_or(FIRST_CONVERSATION_PARTITION)
      .max(FIRST_CONVERSATION_PARTITION);
    let needs_pointer_init =
      current.is_none_or(|value| value < FIRST_CONVERSATION_PARTITION);
    let initial_partition_key =
      partition_key(agent_id, session_id, INITIAL_PARTITION);

    let mut pipeline = redis::pipe();
    pipeline.atomic();
    if needs_pointer_init {
      pipeline.set(&pointer_key, partition).ignore();
    }
    for (id, payload, placement) in &encoded {
      match placement {
        RecordPlacement::Preamble => {
          pipeline.hset_nx(&initial_partition_key, id, payload);
        }
        RecordPlacement::Condensation => {
          partition = partition.saturating_add(1);
          let part_key = partition_key(agent_id, session_id, partition);
          pipeline
            .cmd("EVAL")
            .arg(INSERT_CONDENSATION_IF_ID_ABSENT)
            .arg(2)
            .arg(&part_key)
            .arg(&pointer_key)
            .arg(id)
            .arg(payload);
        }
        RecordPlacement::Active => {
          let part_key = partition_key(agent_id, session_id, partition);
          pipeline.hset_nx(&part_key, id, payload);
        }
      }
    }
    let inserted: Vec<i64> = pipeline.query_async(&mut connection).await?;
    if inserted.len() != encoded.len() {
      return Err(LogError::Internal {
        message: "Redis append returned an unexpected number of outcomes"
          .to_owned(),
      });
    }

    encoded
      .into_iter()
      .zip(inserted)
      .map(|((message_id, _, _), inserted)| match inserted {
        0 => Ok(AppendOutcome::AlreadyPresent { message_id }),
        1 => Ok(AppendOutcome::Inserted { message_id }),
        _ => Err(LogError::Internal {
          message: "Redis append returned an invalid insert outcome".to_owned(),
        }),
      })
      .collect()
  }

  async fn find_active_record(
    &self,
    agent_id: &str,
    session_id: &str,
    record_id: &str,
  ) -> Result<Option<LogRecord>, LogError> {
    let mut connection = self.connection.clone();
    let pointer_key = current_partition_key(agent_id, session_id);
    let current: Option<i64> = redis::cmd("GET")
      .arg(&pointer_key)
      .query_async(&mut connection)
      .await?;
    let partition = current
      .unwrap_or(FIRST_CONVERSATION_PARTITION)
      .max(FIRST_CONVERSATION_PARTITION);
    let part_key = partition_key(agent_id, session_id, partition);
    let payload: Option<Vec<u8>> = redis::cmd("HGET")
      .arg(&part_key)
      .arg(record_id)
      .query_async(&mut connection)
      .await?;
    let Some(payload) = payload else {
      return Ok(None);
    };

    Ok(Some(self.decode_record_sized(payload).await?))
  }

  async fn active_records(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<Vec<LogRecord>, LogError> {
    let mut connection = self.connection.clone();
    let pointer_key = current_partition_key(agent_id, session_id);

    let current: Option<i64> = redis::cmd("GET")
      .arg(&pointer_key)
      .query_async(&mut connection)
      .await?;
    let partition = current
      .unwrap_or(FIRST_CONVERSATION_PARTITION)
      .max(FIRST_CONVERSATION_PARTITION);
    let part_key = partition_key(agent_id, session_id, partition);

    let entries: HashMap<String, Vec<u8>> = redis::cmd("HGETALL")
      .arg(&part_key)
      .query_async(&mut connection)
      .await?;

    let payloads: Vec<Vec<u8>> = entries.into_values().collect();
    let total_bytes: usize = payloads.iter().map(Vec::len).sum();

    let mut records = if total_bytes < self.compress_blocking_threshold {
      decompress_all(payloads)?
    } else {
      tokio::task::spawn_blocking(move || decompress_all(payloads))
        .await
        .map_err(LogError::Task)??
    };

    // `HGETALL` does not guarantee a field order, so restore a deterministic
    // order. Message ids are ULIDs whose lexicographic order matches creation
    // order; internal records are indexed by their deterministic ids.
    records.sort_by(|left, right| left.id().cmp(right.id()));
    Ok(records)
  }

  async fn drain_next_batch(
    &self,
    agent_id: &str,
    session_id: &str,
    batch_index: usize,
  ) -> Result<Option<(usize, Vec<StoredLogMessage>)>, LogError> {
    let mut connection = self.connection.clone();
    let pointer_key = current_partition_key(agent_id, session_id);

    let current: Option<i64> = redis::cmd("GET")
      .arg(&pointer_key)
      .query_async(&mut connection)
      .await?;
    let last_partition = current.unwrap_or(FIRST_CONVERSATION_PARTITION);

    let requested_partition = i64::try_from(batch_index)
      .map_err(|_| LogError::InvalidBatchIndex { batch_index })?;
    if requested_partition > last_partition {
      return Ok(None);
    }

    let part_key = partition_key(agent_id, session_id, requested_partition);
    let entries: HashMap<String, Vec<u8>> = redis::cmd("HGETALL")
      .arg(&part_key)
      .query_async(&mut connection)
      .await?;

    if entries.is_empty() {
      return Ok(None);
    }

    let mut messages: Vec<StoredLogMessage> = entries
      .into_iter()
      .map(|(id, payload)| StoredLogMessage { id, payload })
      .collect();
    messages.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(Some((batch_index.saturating_add(1), messages)))
  }

  async fn delete_session(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<(), LogError> {
    let mut connection = self.connection.clone();
    let pointer_key = current_partition_key(agent_id, session_id);

    let current: Option<i64> = redis::cmd("GET")
      .arg(&pointer_key)
      .query_async(&mut connection)
      .await?;

    let mut pipeline = redis::pipe();
    pipeline.atomic();
    pipeline.del(&pointer_key);
    for partition in 0..=current.unwrap_or(FIRST_CONVERSATION_PARTITION) {
      pipeline.del(partition_key(agent_id, session_id, partition));
    }
    pipeline.query_async::<()>(&mut connection).await?;

    Ok(())
  }
}

#[async_trait]
impl<C> SessionMetaStore for RedisLogStorage<C>
where
  C: redis::aio::ConnectionLike + Clone + Send + Sync + 'static,
{
  async fn put_meta(&self, meta: &SessionMeta) -> Result<(), LogError> {
    let mut connection = self.connection.clone();
    let serialized = serde_json::to_string(meta)?;

    let _: () = connection
      .set(meta_key(&meta.agent_id, &meta.session_id), serialized)
      .await?;

    Ok(())
  }

  async fn get_meta(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<Option<SessionMeta>, LogError> {
    let mut connection = self.connection.clone();
    let value: Option<String> =
      connection.get(meta_key(agent_id, session_id)).await?;
    value
      .map(|serialized| {
        serde_json::from_str(&serialized).map_err(LogError::from)
      })
      .transpose()
  }

  async fn delete_meta(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<(), LogError> {
    let mut connection = self.connection.clone();
    let _: usize = connection.del(meta_key(agent_id, session_id)).await?;

    Ok(())
  }
}

fn partition_key(agent_id: &str, session_id: &str, partition: i64) -> String {
  format!(
    "{SESSION_KEY_PREFIX}:{agent_id}:{session_id}:{PART_KEY_SUFFIX}:{partition}"
  )
}

fn current_partition_key(agent_id: &str, session_id: &str) -> String {
  format!(
    "{SESSION_KEY_PREFIX}:{agent_id}:{session_id}:{CURRENT_PARTITION_KEY_SUFFIX}"
  )
}

fn meta_key(agent_id: &str, session_id: &str) -> String {
  format!("{META_KEY_PREFIX}:{agent_id}:{session_id}")
}

/// Partition placement derived from a journal record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordPlacement {
  /// Written to the initial partition.
  Preamble,
  /// Opens a new conversation partition.
  Condensation,
  /// Written to the active conversation partition.
  Active,
}

fn record_placement(record: &LogRecord) -> RecordPlacement {
  if record.is_preamble() {
    RecordPlacement::Preamble
  } else if record.is_condensation() {
    RecordPlacement::Condensation
  } else {
    RecordPlacement::Active
  }
}

fn compress(json: &[u8], level: i32) -> Result<Vec<u8>, LogError> {
  let compressed = zstd::stream::encode_all(json, level).map_err(|error| {
    LogError::Compression {
      message: error.to_string(),
    }
  })?;
  Ok(compressed)
}

fn decompress(compressed: &[u8]) -> Result<LogRecord, LogError> {
  let json = zstd::stream::decode_all(compressed).map_err(|error| {
    LogError::Decompression {
      message: error.to_string(),
    }
  })?;
  let record = serde_json::from_slice(&json)?;
  Ok(record)
}

/// Decompresses a batch of payloads, returning records in the same order.
fn decompress_all(payloads: Vec<Vec<u8>>) -> Result<Vec<LogRecord>, LogError> {
  let mut records = Vec::with_capacity(payloads.len());
  for compressed in payloads {
    records.push(decompress(&compressed)?);
  }
  Ok(records)
}

#[cfg(test)]
mod tests {
  use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
  };

  use async_trait::async_trait;
  use redis::Value;
  use redis_test::{MockCmd, MockRedisConnection};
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
    memory::session::{Etiqueta, LogMessage, types::fix_now_millis},
    tools::{
      ActivityTool, ToolContext, ToolFailure, ToolInfrastructureError, Version,
      WorkflowTool,
      activities::{
        ToolActivityContext, ToolCallReference, ToolControl,
        ToolExecutionInput, ToolFinalizationInput, ToolFinalizationReason,
        ToolHeartbeat, ToolMaterializeInput, ToolProjectionInput,
        ToolProjectionOutput, executor::ToolExecutor,
      },
      activity_tool,
      registry::{ToolRegistry, activity_pending, workflow_pending},
      store::{self, CallRecordState, ToolCallResult, ToolResultStatus},
      workflow_tool,
    },
  };

  fn stream_runtime() -> crate::stream::StreamRuntime {
    crate::stream::StreamRuntime::test_runtime()
  }

  fn activity_context_with(
    heartbeat: Arc<dyn ToolHeartbeat>,
  ) -> ToolActivityContext {
    ToolActivityContext::new(heartbeat, 1, None)
  }

  fn activity_context() -> ToolActivityContext {
    struct NoopHeartbeat;

    #[async_trait]
    impl ToolHeartbeat for NoopHeartbeat {
      async fn beat(&self) -> Result<(), ToolInfrastructureError> {
        Ok(())
      }
    }

    activity_context_with(Arc::new(NoopHeartbeat))
  }

  /// Small helper: builds storage over a mock connection with a very
  /// low blocking threshold by default, so tests can opt in to the
  /// "large payload -> `spawn_blocking`" path deliberately by
  /// overriding it per test, and stay on the inline path otherwise
  /// by using a generous default.
  fn storage_with_mock(
    mock: MockRedisConnection,
    compress_blocking_threshold: usize,
  ) -> RedisLogStorage<MockRedisConnection> {
    RedisLogStorage::from_parts(
      mock,
      DEFAULT_ZSTD_LEVEL,
      compress_blocking_threshold,
    )
  }

  fn sample_message(id: &str, agent_id: &str, session_id: &str) -> LogMessage {
    LogMessage::with_id(
      id,
      agent_id,
      "Agent Smith",
      session_id,
      1_700_000_000_000,
      Etiqueta::None,
      Message::user("hello"),
    )
  }

  fn sample_condensation(
    id: &str,
    agent_id: &str,
    session_id: &str,
  ) -> LogMessage {
    LogMessage::with_id(
      id,
      agent_id,
      "Agent Smith",
      session_id,
      1_700_000_000_000,
      Etiqueta::Condensation,
      Message::user("condensed history"),
    )
  }

  #[tokio::test]
  async fn append_single_message_writes_partition_hash_and_initial_pointer() {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    let message =
      sample_message("01J000000000000000000001", agent_id, session_id);

    let json = serde_json::to_vec(&message).unwrap();
    let payload = compress(&json, DEFAULT_ZSTD_LEVEL).unwrap();

    let pointer_key = current_partition_key(agent_id, session_id);
    let part_key =
      partition_key(agent_id, session_id, FIRST_CONVERSATION_PARTITION);

    let expected_pipeline = redis::pipe()
      .atomic()
      .set(&pointer_key, FIRST_CONVERSATION_PARTITION)
      .hset_nx(&part_key, &message.id, &payload)
      .clone();

    let mock = MockRedisConnection::new(vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(Value::Nil)),
      MockCmd::with_values(
        expected_pipeline,
        Ok(vec![Value::Array(vec![Value::Okay, Value::Int(1)])]),
      ),
    ])
    .assert_all_commands_consumed();

    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    let ids = storage
      .append(agent_id, session_id, vec![message.clone().into()])
      .await
      .expect("append should succeed");

    assert_eq!(
      ids,
      vec![AppendOutcome::Inserted {
        message_id: message.id
      }]
    );
  }

  #[tokio::test]
  async fn append_duplicate_message_uses_hsetnx_and_returns_existing_id() {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    let message =
      sample_message("01J000000000000000000004", agent_id, session_id);

    let json = serde_json::to_vec(&message).unwrap();
    let payload = compress(&json, DEFAULT_ZSTD_LEVEL).unwrap();
    let pointer_key = current_partition_key(agent_id, session_id);
    let part_key =
      partition_key(agent_id, session_id, FIRST_CONVERSATION_PARTITION);

    let expected_pipeline = redis::pipe()
      .atomic()
      .set(&pointer_key, FIRST_CONVERSATION_PARTITION)
      .hset_nx(&part_key, &message.id, &payload)
      .clone();

    let mock = MockRedisConnection::new(vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(Value::Nil)),
      MockCmd::with_values(
        expected_pipeline,
        Ok(vec![Value::Array(vec![Value::Okay, Value::Int(0)])]),
      ),
    ])
    .assert_all_commands_consumed();

    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    let ids = storage
      .append(agent_id, session_id, vec![message.clone().into()])
      .await
      .expect("duplicate append should do no write");

    assert_eq!(
      ids,
      vec![AppendOutcome::AlreadyPresent {
        message_id: message.id
      }]
    );
  }

  #[tokio::test]
  async fn append_duplicate_preamble_returns_the_same_id_without_overwriting() {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    let preamble = LogMessage::with_id(
      "01J000000000000000000012",
      agent_id,
      "Agent Smith",
      session_id,
      1_700_000_000_000,
      Etiqueta::Preamble,
      Message::system("system prompt"),
    );
    let json = serde_json::to_vec(&preamble).unwrap();
    let payload = compress(&json, DEFAULT_ZSTD_LEVEL).unwrap();
    let pointer_key = current_partition_key(agent_id, session_id);
    let initial_key = partition_key(agent_id, session_id, INITIAL_PARTITION);

    let first_pipeline = redis::pipe()
      .atomic()
      .set(&pointer_key, FIRST_CONVERSATION_PARTITION)
      .hset_nx(&initial_key, &preamble.id, &payload)
      .clone();
    let retry_pipeline = redis::pipe()
      .atomic()
      .hset_nx(&initial_key, &preamble.id, &payload)
      .clone();

    let mock = MockRedisConnection::new(vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(Value::Nil)),
      MockCmd::with_values(
        first_pipeline,
        Ok(vec![Value::Array(vec![Value::Okay, Value::Int(1)])]),
      ),
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(1_i64)),
      MockCmd::with_values(
        retry_pipeline,
        Ok(vec![Value::Array(vec![Value::Int(0)])]),
      ),
    ])
    .assert_all_commands_consumed();
    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    let first = storage
      .append(agent_id, session_id, vec![preamble.clone().into()])
      .await
      .expect("first preamble append should succeed");
    let replay = storage
      .append(agent_id, session_id, vec![preamble.clone().into()])
      .await
      .expect("replayed preamble append should succeed");

    assert_eq!(
      first,
      vec![AppendOutcome::Inserted {
        message_id: preamble.id.clone()
      }]
    );
    assert_eq!(
      replay,
      vec![AppendOutcome::AlreadyPresent {
        message_id: preamble.id
      }]
    );
  }

  #[tokio::test]
  async fn find_active_record_reads_the_current_partition_entry() {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    let message_id = "01J000000000000000000013";
    let completion_output = r#"{"message_id":"01J000000000000000000013"}"#;
    let message = sample_message(message_id, agent_id, session_id)
      .with_completion_output(completion_output.to_owned());
    let payload =
      compress(&serde_json::to_vec(&message).unwrap(), DEFAULT_ZSTD_LEVEL)
        .unwrap();
    let pointer_key = current_partition_key(agent_id, session_id);
    let part_key = partition_key(agent_id, session_id, 2);

    let mock = MockRedisConnection::new(vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(2_i64)),
      MockCmd::new(
        redis::cmd("HGET").arg(&part_key).arg(message_id),
        Ok(payload),
      ),
    ])
    .assert_all_commands_consumed();
    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    let found = storage
      .find_active_record(agent_id, session_id, message_id)
      .await
      .expect("lookup should succeed")
      .expect("the active partition contains the message");
    let found = found.into_message().expect("record is a message");

    assert_eq!(found.id, message_id);
    assert_eq!(found.completion_output(), Some(completion_output));
  }

  #[tokio::test]
  async fn find_active_record_returns_none_when_id_is_absent() {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    let message_id = "01J000000000000000000014";
    let pointer_key = current_partition_key(agent_id, session_id);
    let part_key = partition_key(agent_id, session_id, 2);
    let mock = MockRedisConnection::new(vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(2_i64)),
      MockCmd::new(
        redis::cmd("HGET").arg(&part_key).arg(message_id),
        Ok(Value::Nil),
      ),
    ])
    .assert_all_commands_consumed();
    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    let found = storage
      .find_active_record(agent_id, session_id, message_id)
      .await
      .expect("lookup should succeed");

    assert!(found.is_none());
  }

  #[tokio::test]
  async fn append_keeps_a_single_preamble_in_the_initial_partition() {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    let preamble = LogMessage::with_id(
      "01J000000000000000000010",
      agent_id,
      "Agent Smith",
      session_id,
      1_700_000_000_000,
      Etiqueta::Preamble,
      Message::system("system prompt"),
    );
    let user = sample_message("01J000000000000000000011", agent_id, session_id);
    let messages = vec![
      LogRecord::from(preamble.clone()),
      LogRecord::from(user.clone()),
    ];

    let preamble_payload =
      compress(&serde_json::to_vec(&preamble).unwrap(), DEFAULT_ZSTD_LEVEL)
        .unwrap();
    let user_payload =
      compress(&serde_json::to_vec(&user).unwrap(), DEFAULT_ZSTD_LEVEL)
        .unwrap();
    let pointer_key = current_partition_key(agent_id, session_id);
    let initial_key = partition_key(agent_id, session_id, INITIAL_PARTITION);
    let conversation_key =
      partition_key(agent_id, session_id, FIRST_CONVERSATION_PARTITION);

    let expected_pipeline = redis::pipe()
      .atomic()
      .set(&pointer_key, FIRST_CONVERSATION_PARTITION)
      .hset_nx(&initial_key, &preamble.id, &preamble_payload)
      .hset_nx(&conversation_key, &user.id, &user_payload)
      .clone();

    let commands = vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(Value::Nil)),
      MockCmd::with_values(
        expected_pipeline,
        Ok(vec![Value::Array(vec![
          Value::Okay,
          Value::Int(1),
          Value::Int(1),
        ])]),
      ),
    ];

    let mock =
      MockRedisConnection::new(commands).assert_all_commands_consumed();
    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);
    let expected_ids: Vec<AppendOutcome> = messages
      .iter()
      .map(|message| AppendOutcome::Inserted {
        message_id: message.id().to_owned(),
      })
      .collect();

    let ids = storage
      .append(agent_id, session_id, messages)
      .await
      .expect("append should handle a preamble and an existing partition");

    assert_eq!(ids, expected_ids);
  }

  #[tokio::test]
  async fn append_condensation_increments_pointer_and_opens_new_partition() {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    let message =
      sample_condensation("01J000000000000000000002", agent_id, session_id);

    let json = serde_json::to_vec(&message).unwrap();
    let payload = compress(&json, DEFAULT_ZSTD_LEVEL).unwrap();

    let pointer_key = current_partition_key(agent_id, session_id);
    let part_key = partition_key(agent_id, session_id, 3);

    let expected_pipeline = redis::pipe()
      .atomic()
      .cmd("EVAL")
      .arg(INSERT_CONDENSATION_IF_ID_ABSENT)
      .arg(2)
      .arg(&part_key)
      .arg(&pointer_key)
      .arg(&message.id)
      .arg(&payload)
      .clone();

    let mock = MockRedisConnection::new(vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(2_i64)),
      MockCmd::with_values(
        expected_pipeline,
        Ok(vec![Value::Array(vec![Value::Int(1)])]),
      ),
    ])
    .assert_all_commands_consumed();

    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    let ids = storage
      .append(agent_id, session_id, vec![message.clone().into()])
      .await
      .expect("append should succeed");

    assert_eq!(
      ids,
      vec![AppendOutcome::Inserted {
        message_id: message.id
      }]
    );
  }

  #[tokio::test]
  async fn append_condensation_without_pointer_opens_partition_two() {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    let message =
      sample_condensation("01J000000000000000000003", agent_id, session_id);

    let json = serde_json::to_vec(&message).unwrap();
    let payload = compress(&json, DEFAULT_ZSTD_LEVEL).unwrap();

    let pointer_key = current_partition_key(agent_id, session_id);
    let part_key = partition_key(agent_id, session_id, 2);

    let expected_pipeline = redis::pipe()
      .atomic()
      .set(&pointer_key, FIRST_CONVERSATION_PARTITION)
      .cmd("EVAL")
      .arg(INSERT_CONDENSATION_IF_ID_ABSENT)
      .arg(2)
      .arg(&part_key)
      .arg(&pointer_key)
      .arg(&message.id)
      .arg(&payload)
      .clone();

    let mock = MockRedisConnection::new(vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(Value::Nil)),
      MockCmd::with_values(
        expected_pipeline,
        Ok(vec![Value::Array(vec![Value::Okay, Value::Int(1)])]),
      ),
    ])
    .assert_all_commands_consumed();

    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    let ids = storage
      .append(agent_id, session_id, vec![message.clone().into()])
      .await
      .expect("append should succeed");

    assert_eq!(
      ids,
      vec![AppendOutcome::Inserted {
        message_id: message.id
      }]
    );
  }

  #[tokio::test]
  async fn append_mixed_batch_advances_partition_per_condensation() {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    let m1 = sample_message("01J000000000000000000001", agent_id, session_id);
    let m2 =
      sample_condensation("01J000000000000000000002", agent_id, session_id);
    let m3 = sample_message("01J000000000000000000003", agent_id, session_id);

    let payload1 =
      compress(&serde_json::to_vec(&m1).unwrap(), DEFAULT_ZSTD_LEVEL).unwrap();
    let payload2 =
      compress(&serde_json::to_vec(&m2).unwrap(), DEFAULT_ZSTD_LEVEL).unwrap();
    let payload3 =
      compress(&serde_json::to_vec(&m3).unwrap(), DEFAULT_ZSTD_LEVEL).unwrap();

    let pointer_key = current_partition_key(agent_id, session_id);
    let part1 = partition_key(agent_id, session_id, 1);
    let part2 = partition_key(agent_id, session_id, 2);

    let expected_pipeline = redis::pipe()
      .atomic()
      .set(&pointer_key, FIRST_CONVERSATION_PARTITION)
      .hset_nx(&part1, &m1.id, &payload1)
      .cmd("EVAL")
      .arg(INSERT_CONDENSATION_IF_ID_ABSENT)
      .arg(2)
      .arg(&part2)
      .arg(&pointer_key)
      .arg(&m2.id)
      .arg(&payload2)
      .hset_nx(&part2, &m3.id, &payload3)
      .clone();

    let mock = MockRedisConnection::new(vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(0_i64)),
      MockCmd::with_values(
        expected_pipeline,
        Ok(vec![Value::Array(vec![
          Value::Okay,
          Value::Int(1),
          Value::Int(1),
          Value::Int(1),
        ])]),
      ),
    ])
    .assert_all_commands_consumed();

    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    let ids = storage
      .append(
        agent_id,
        session_id,
        vec![m1.clone().into(), m2.clone().into(), m3.clone().into()],
      )
      .await
      .expect("append should succeed");

    assert_eq!(
      ids,
      vec![
        AppendOutcome::Inserted { message_id: m1.id },
        AppendOutcome::Inserted { message_id: m2.id },
        AppendOutcome::Inserted { message_id: m3.id },
      ]
    );
  }

  #[tokio::test]
  async fn append_large_message_compresses_via_spawn_blocking_with_identical_result()
   {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    // Long text pushes serialized JSON above a deliberately tiny
    // threshold, forcing the spawn_blocking path.
    let message = LogMessage::with_id(
      "01J000000000000000000002",
      agent_id,
      "Agent Smith",
      session_id,
      1_700_000_000_000,
      Etiqueta::None,
      Message::user("x".repeat(200)),
    );

    let json = serde_json::to_vec(&message).unwrap();
    assert!(
      json.len() > 16,
      "test payload must exceed the tiny threshold below"
    );
    let payload = compress(&json, DEFAULT_ZSTD_LEVEL).unwrap();

    let pointer_key = current_partition_key(agent_id, session_id);
    let part_key =
      partition_key(agent_id, session_id, FIRST_CONVERSATION_PARTITION);

    let expected_pipeline = redis::pipe()
      .atomic()
      .set(&pointer_key, FIRST_CONVERSATION_PARTITION)
      .hset_nx(&part_key, &message.id, &payload)
      .clone();

    let mock = MockRedisConnection::new(vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(Value::Nil)),
      MockCmd::with_values(
        expected_pipeline,
        Ok(vec![Value::Array(vec![Value::Okay, Value::Int(1)])]),
      ),
    ])
    .assert_all_commands_consumed();

    // Tiny threshold (16 bytes) forces the blocking-task path.
    let storage = storage_with_mock(mock, 16);

    let ids = storage
      .append(agent_id, session_id, vec![message.clone().into()])
      .await
      .expect("append should succeed even via spawn_blocking");

    assert_eq!(
      ids,
      vec![AppendOutcome::Inserted {
        message_id: message.id
      }]
    );
  }

  #[tokio::test]
  async fn active_records_restore_order_from_message_ids() {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    let m1 = sample_message("01J000000000000000000001", agent_id, session_id);
    let m2 = sample_message("01J000000000000000000002", agent_id, session_id);

    let payload1 =
      compress(&serde_json::to_vec(&m1).unwrap(), DEFAULT_ZSTD_LEVEL).unwrap();
    let payload2 =
      compress(&serde_json::to_vec(&m2).unwrap(), DEFAULT_ZSTD_LEVEL).unwrap();

    let pointer_key = current_partition_key(agent_id, session_id);
    let part_key = partition_key(agent_id, session_id, 1);

    // Entries are returned out of order on purpose to verify deterministic
    // order is restored from the ULID ids.
    let mock = MockRedisConnection::new(vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(0_i64)),
      MockCmd::new(
        redis::cmd("HGETALL").arg(&part_key),
        Ok(Value::Map(vec![
          (
            Value::BulkString(m2.id.clone().into_bytes()),
            Value::BulkString(payload2),
          ),
          (
            Value::BulkString(m1.id.clone().into_bytes()),
            Value::BulkString(payload1),
          ),
        ])),
      ),
    ])
    .assert_all_commands_consumed();

    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    let records = storage
      .active_records(agent_id, session_id)
      .await
      .expect("records should be readable");

    assert_eq!(
      records.iter().map(LogRecord::id).collect::<Vec<_>>(),
      vec![m1.id.as_str(), m2.id.as_str()]
    );
  }

  #[tokio::test]
  async fn active_records_without_pointer_are_empty() {
    let agent_id = "agent-1";
    let session_id = "sess-1";

    let pointer_key = current_partition_key(agent_id, session_id);
    let part_key =
      partition_key(agent_id, session_id, FIRST_CONVERSATION_PARTITION);

    let mock = MockRedisConnection::new(vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(Value::Nil)),
      MockCmd::new(
        redis::cmd("HGETALL").arg(&part_key),
        Ok(Value::Map(Vec::new())),
      ),
    ])
    .assert_all_commands_consumed();

    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    let records = storage
      .active_records(agent_id, session_id)
      .await
      .expect("records should be readable");

    assert_eq!(records.len(), 0);
  }

  #[tokio::test]
  async fn active_records_decompress_large_partition_via_spawn_blocking() {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    let m1 = sample_message("01J000000000000000000001", agent_id, session_id);
    let m2 = sample_message("01J000000000000000000002", agent_id, session_id);

    let payload1 =
      compress(&serde_json::to_vec(&m1).unwrap(), DEFAULT_ZSTD_LEVEL).unwrap();
    let payload2 =
      compress(&serde_json::to_vec(&m2).unwrap(), DEFAULT_ZSTD_LEVEL).unwrap();

    let pointer_key = current_partition_key(agent_id, session_id);
    let part_key =
      partition_key(agent_id, session_id, FIRST_CONVERSATION_PARTITION);

    let mock = MockRedisConnection::new(vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(Value::Nil)),
      MockCmd::new(
        redis::cmd("HGETALL").arg(&part_key),
        Ok(Value::Map(vec![
          (
            Value::BulkString(m1.id.clone().into_bytes()),
            Value::BulkString(payload1),
          ),
          (
            Value::BulkString(m2.id.clone().into_bytes()),
            Value::BulkString(payload2),
          ),
        ])),
      ),
    ])
    .assert_all_commands_consumed();

    // Tiny threshold (16 bytes) forces the whole decompression batch
    // onto the blocking pool.
    let storage = storage_with_mock(mock, 16);

    let records = storage
      .active_records(agent_id, session_id)
      .await
      .expect("records should be readable via spawn_blocking");

    assert_eq!(
      records.iter().map(LogRecord::id).collect::<Vec<_>>(),
      vec![m1.id.as_str(), m2.id.as_str()]
    );
  }

  #[tokio::test]
  async fn drain_reads_every_partition_in_order() {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    let m0 = sample_message("01J000000000000000000001", agent_id, session_id);
    let m1 = sample_message("01J000000000000000000002", agent_id, session_id);

    let payload0 =
      compress(&serde_json::to_vec(&m0).unwrap(), DEFAULT_ZSTD_LEVEL).unwrap();
    let payload1 =
      compress(&serde_json::to_vec(&m1).unwrap(), DEFAULT_ZSTD_LEVEL).unwrap();

    let pointer_key = current_partition_key(agent_id, session_id);
    let part0 = partition_key(agent_id, session_id, 0);
    let part1 = partition_key(agent_id, session_id, 1);

    let mock = MockRedisConnection::new(vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(1_i64)),
      MockCmd::new(
        redis::cmd("HGETALL").arg(&part0),
        Ok(Value::Map(vec![(
          Value::BulkString(m0.id.clone().into_bytes()),
          Value::BulkString(payload0.clone()),
        )])),
      ),
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(1_i64)),
      MockCmd::new(
        redis::cmd("HGETALL").arg(&part1),
        Ok(Value::Map(vec![(
          Value::BulkString(m1.id.clone().into_bytes()),
          Value::BulkString(payload1.clone()),
        )])),
      ),
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(1_i64)),
    ])
    .assert_all_commands_consumed();

    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    let first = storage
      .drain_next_batch(agent_id, session_id, 0)
      .await
      .expect("first batch should succeed");
    assert_eq!(
      first.map(|(index, batch)| {
        (
          index,
          batch
            .into_iter()
            .map(|message| (message.id, message.payload))
            .collect::<Vec<_>>(),
        )
      }),
      Some((1, vec![(m0.id, payload0)],))
    );

    let second = storage
      .drain_next_batch(agent_id, session_id, 1)
      .await
      .expect("second batch should succeed");
    assert_eq!(
      second.map(|(index, batch)| {
        (
          index,
          batch
            .into_iter()
            .map(|message| (message.id, message.payload))
            .collect::<Vec<_>>(),
        )
      }),
      Some((2, vec![(m1.id, payload1)],))
    );

    assert!(
      storage
        .drain_next_batch(agent_id, session_id, 2)
        .await
        .expect("third batch should succeed")
        .is_none()
    );
  }

  #[tokio::test]
  async fn delete_session_deletes_pointer_and_all_partitions_up_to_current() {
    let agent_id = "agent-1";
    let session_id = "sess-1";

    let pointer_key = current_partition_key(agent_id, session_id);
    let expected_pipeline = redis::pipe()
      .atomic()
      .del(&pointer_key)
      .del(partition_key(agent_id, session_id, 0))
      .del(partition_key(agent_id, session_id, 1))
      .del(partition_key(agent_id, session_id, 2))
      .clone();

    let mock = MockRedisConnection::new(vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(2_i64)),
      MockCmd::with_values(
        expected_pipeline,
        Ok(vec![Value::Array(vec![
          Value::Int(1),
          Value::Int(1),
          Value::Int(1),
          Value::Int(1),
        ])]),
      ),
    ])
    .assert_all_commands_consumed();

    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    storage
      .delete_session(agent_id, session_id)
      .await
      .expect("delete_session should succeed");
  }

  #[tokio::test]
  async fn delete_session_without_pointer_deletes_initial_partitions() {
    let agent_id = "agent-1";
    let session_id = "sess-1";

    let pointer_key = current_partition_key(agent_id, session_id);
    let expected_pipeline = redis::pipe()
      .atomic()
      .del(&pointer_key)
      .del(partition_key(agent_id, session_id, INITIAL_PARTITION))
      .del(partition_key(
        agent_id,
        session_id,
        FIRST_CONVERSATION_PARTITION,
      ))
      .clone();

    let mock = MockRedisConnection::new(vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(Value::Nil)),
      MockCmd::with_values(
        expected_pipeline,
        Ok(vec![Value::Array(vec![
          Value::Int(1),
          Value::Int(1),
          Value::Int(1),
        ])]),
      ),
    ])
    .assert_all_commands_consumed();

    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    storage
      .delete_session(agent_id, session_id)
      .await
      .expect("delete_session should succeed");
  }

  #[tokio::test]
  async fn append_internal_record_uses_the_active_partition() {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    let record = crate::tools::store::start_record(
      agent_id, session_id, "message", "call-1",
    )
    .expect("record builds");
    let payload = compress(
      &serde_json::to_vec(&record).expect("record serializes"),
      DEFAULT_ZSTD_LEVEL,
    )
    .expect("payload compresses");
    let pointer_key = current_partition_key(agent_id, session_id);
    let part_key =
      partition_key(agent_id, session_id, FIRST_CONVERSATION_PARTITION);
    let expected_pipeline = redis::pipe()
      .atomic()
      .set(&pointer_key, FIRST_CONVERSATION_PARTITION)
      .hset_nx(&part_key, record.id(), &payload)
      .clone();
    let mock = MockRedisConnection::new(vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(Value::Nil)),
      MockCmd::with_values(
        expected_pipeline,
        Ok(vec![Value::Array(vec![Value::Okay, Value::Int(1)])]),
      ),
    ])
    .assert_all_commands_consumed();
    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    let outcomes = storage
      .append(agent_id, session_id, vec![record.clone()])
      .await
      .expect("append succeeds");

    assert_eq!(
      outcomes,
      vec![AppendOutcome::Inserted {
        message_id: record.id().to_owned()
      }]
    );
  }

  #[tokio::test]
  async fn internal_records_are_read_as_journal_records() {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    let record = crate::tools::store::start_record(
      agent_id, session_id, "message", "call-1",
    )
    .expect("record builds");
    let payload = compress(
      &serde_json::to_vec(&record).expect("record serializes"),
      DEFAULT_ZSTD_LEVEL,
    )
    .expect("payload compresses");
    let pointer_key = current_partition_key(agent_id, session_id);
    let part_key =
      partition_key(agent_id, session_id, FIRST_CONVERSATION_PARTITION);
    let map = Value::Map(vec![(
      Value::BulkString(record.id().as_bytes().to_vec()),
      Value::BulkString(payload.clone()),
    )]);
    let commands = vec![
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(Value::Nil)),
      MockCmd::new(
        redis::cmd("HGET").arg(&part_key).arg(record.id()),
        Ok(payload.clone()),
      ),
      MockCmd::new(redis::cmd("GET").arg(&pointer_key), Ok(Value::Nil)),
      MockCmd::new(redis::cmd("HGETALL").arg(&part_key), Ok(map)),
    ];
    let mock =
      MockRedisConnection::new(commands).assert_all_commands_consumed();
    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    let found = storage
      .find_active_record(agent_id, session_id, record.id())
      .await
      .expect("lookup succeeds")
      .expect("record exists");
    assert_eq!(found.id(), record.id());
    let active = storage
      .active_records(agent_id, session_id)
      .await
      .expect("records read");
    assert_eq!(active.len(), 1);
    assert_eq!(active.first().expect("one active record").id(), record.id());
    assert!(
      active
        .first()
        .expect("one active record")
        .as_internal()
        .is_some()
    );
  }

  // --- SessionMetaStore --------------------------------------------

  #[tokio::test]
  async fn put_meta_stores_serialized_json_under_meta_key() {
    let meta = SessionMeta::new("agent-1", "Agent Smith", "sess-1");
    let serialized = serde_json::to_string(&meta).unwrap();
    let key = meta_key(&meta.agent_id, &meta.session_id);

    let mock = MockRedisConnection::new(vec![MockCmd::new(
      redis::cmd("SET").arg(&key).arg(&serialized),
      Ok("OK"),
    )])
    .assert_all_commands_consumed();

    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    storage
      .put_meta(&meta)
      .await
      .expect("put_meta should succeed");
  }

  #[tokio::test]
  async fn get_meta_returns_none_when_missing() {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    let key = meta_key(agent_id, session_id);

    let mock = MockRedisConnection::new(vec![MockCmd::new(
      redis::cmd("GET").arg(&key),
      Ok(Value::Nil),
    )])
    .assert_all_commands_consumed();

    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    let result = storage
      .get_meta(agent_id, session_id)
      .await
      .expect("get_meta should succeed");

    assert_eq!(result, None);
  }

  #[tokio::test]
  async fn delete_meta_removes_the_key() {
    let agent_id = "agent-1";
    let session_id = "sess-1";
    let key = meta_key(agent_id, session_id);

    let mock = MockRedisConnection::new(vec![MockCmd::new(
      redis::cmd("DEL").arg(&key),
      Ok(1),
    )])
    .assert_all_commands_consumed();

    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);

    storage
      .delete_meta(agent_id, session_id)
      .await
      .expect("delete_meta should succeed");
  }

  // --- Tool flows over Redis ---------------------------------------

  const TOOL_AGENT_ID: &str = "agent-tools";
  const TOOL_SESSION_ID: &str = "session-tools";
  const TOOL_MESSAGE_ID: &str = "01JGFJJZ00AAAAAAAAAAAAAAAA";
  const TOOL_CALL_ID: &str = "call-1";
  const TOOL_VERSION: &str = "1.0.0";
  const ECHO_TOOL: &str = "echo";
  const INVOICE_TOOL: &str = "invoice_review";
  const FIXED_NOW_MILLIS: i64 = 1_700_000_000_000;

  #[derive(Debug, Deserialize, JsonSchema)]
  struct RedisEchoArgs {
    text: String,
  }

  #[derive(Debug, Serialize)]
  struct RedisEchoOutput {
    value: String,
  }

  #[derive(Debug, Serialize)]
  struct RedisEchoError;

  struct RedisEchoTool {
    calls: Arc<AtomicUsize>,
  }

  #[activity_tool(
    name = "echo",
    version = "1.0.0",
    description = "Echo text.",
    idempotency = "natural",
    concurrency = safe
  )]
  impl ActivityTool for RedisEchoTool {
    type Args = RedisEchoArgs;
    type Output = RedisEchoOutput;
    type Error = RedisEchoError;

    async fn call(
      &self,
      ctx: &ToolContext,
      args: RedisEchoArgs,
    ) -> Result<RedisEchoOutput, ToolFailure<RedisEchoError>> {
      self.calls.fetch_add(1, Ordering::SeqCst);
      ctx.heartbeat().await?;
      Ok(RedisEchoOutput { value: args.text })
    }
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  struct RedisInvoiceArgs {
    invoice_id: String,
    lines: Vec<String>,
    secret: String,
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  struct RedisInvoiceView {
    invoice_id: String,
  }

  #[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
  struct RedisInvoiceDecision {
    requires_approval: bool,
  }

  #[derive(Debug, Serialize)]
  struct RedisInvoiceReport {
    invoice_id: String,
    requires_approval: bool,
    payload: String,
  }

  #[derive(Debug, Serialize)]
  struct RedisInvoiceError;

  struct RedisInvoiceTool {
    calls: Arc<AtomicUsize>,
  }

  #[workflow_tool(
    name = "invoice_review",
    version = "1.0.0",
    description = "Review an invoice."
  )]
  impl WorkflowTool for RedisInvoiceTool {
    type Args = RedisInvoiceArgs;
    type View = RedisInvoiceView;
    type Decision = RedisInvoiceDecision;
    type Output = RedisInvoiceReport;
    type Error = RedisInvoiceError;

    fn decide(view: RedisInvoiceView) -> RedisInvoiceDecision {
      RedisInvoiceDecision {
        requires_approval: view.invoice_id.starts_with("VIP-"),
      }
    }

    fn materialize(
      &self,
      _ctx: &ToolContext,
      args: RedisInvoiceArgs,
      decision: RedisInvoiceDecision,
    ) -> impl Future<
      Output = Result<RedisInvoiceReport, ToolFailure<RedisInvoiceError>>,
    > + Send {
      self.calls.fetch_add(1, Ordering::SeqCst);
      drop(args.secret);
      std::future::ready(Ok(RedisInvoiceReport {
        invoice_id: args.invoice_id,
        requires_approval: decision.requires_approval,
        payload: args.lines.join(","),
      }))
    }
  }

  struct RedisTestHeartbeat;

  #[async_trait]
  impl ToolHeartbeat for RedisTestHeartbeat {
    async fn beat(&self) -> Result<(), ToolInfrastructureError> {
      Ok(())
    }
  }

  fn activity_registry(tool: RedisEchoTool) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.push_pending(activity_pending(tool));
    registry.finalize().expect("activity registry builds");
    registry
  }

  fn workflow_registry(tool: RedisInvoiceTool) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.push_pending(workflow_pending(tool));
    registry.finalize().expect("workflow registry builds");
    registry
  }

  fn assistant_call_payload(
    tool_name: &str,
    args: serde_json::Value,
  ) -> Vec<u8> {
    let call = ToolCall::from_wire(
      TOOL_CALL_ID,
      ToolFunction::new(
        ToolName::new(tool_name).expect("tool name is valid"),
        args,
      ),
    );
    let message = Message::Assistant(AssistantMessage::new(vec![
      AssistantContent::ToolCall(call),
    ]));
    let stored = LogMessage::with_id(
      TOOL_MESSAGE_ID,
      TOOL_AGENT_ID,
      "Agent Smith",
      TOOL_SESSION_ID,
      FIXED_NOW_MILLIS,
      Etiqueta::None,
      message,
    );
    compress(
      &serde_json::to_vec(&stored).expect("message serializes"),
      DEFAULT_ZSTD_LEVEL,
    )
    .expect("message compresses")
  }

  fn compressed_record(record: &LogRecord) -> Vec<u8> {
    compress(
      &serde_json::to_vec(record).expect("record serializes"),
      DEFAULT_ZSTD_LEVEL,
    )
    .expect("record compresses")
  }

  fn start_record_parts() -> (String, Vec<u8>) {
    let record = store::start_record(
      TOOL_AGENT_ID,
      TOOL_SESSION_ID,
      TOOL_MESSAGE_ID,
      TOOL_CALL_ID,
    )
    .expect("start record builds");
    let id = record.id().to_owned();
    (id, compressed_record(&record))
  }

  fn result_record_parts(
    status: ToolResultStatus,
    content: &str,
  ) -> (String, Vec<u8>) {
    let record =
      ToolCallResult::new(TOOL_MESSAGE_ID, TOOL_CALL_ID, status, content)
        .into_record(TOOL_AGENT_ID, TOOL_SESSION_ID)
        .expect("result record builds");
    let id = record.id().to_owned();
    (id, compressed_record(&record))
  }

  fn tool_call() -> ToolCallReference {
    ToolCallReference::new(
      TOOL_AGENT_ID,
      TOOL_SESSION_ID,
      TOOL_MESSAGE_ID,
      TOOL_CALL_ID,
    )
  }

  fn tool_version() -> Version {
    Version::parse(TOOL_VERSION).expect("version is valid")
  }

  fn pointer_get(pointer_key: &str) -> MockCmd {
    MockCmd::new(redis::cmd("GET").arg(pointer_key), Ok(1_i64))
  }

  fn hget_cmd(part_key: &str, field: &str, value: Value) -> MockCmd {
    MockCmd::new(redis::cmd("HGET").arg(part_key).arg(field), Ok(value))
  }

  fn hset_nx_pipeline(
    part_key: &str,
    field: &str,
    payload: &[u8],
    inserted: bool,
  ) -> MockCmd {
    let pipeline = redis::pipe()
      .atomic()
      .hset_nx(part_key, field, payload)
      .clone();
    MockCmd::with_values(
      pipeline,
      Ok(vec![Value::Array(vec![Value::Int(i64::from(inserted))])]),
    )
  }

  #[tokio::test]
  async fn activity_tool_flow_persists_records_and_retry_does_not_rerun() {
    let _clock = fix_now_millis(FIXED_NOW_MILLIS);
    let pointer_key = current_partition_key(TOOL_AGENT_ID, TOOL_SESSION_ID);
    let part_key = partition_key(
      TOOL_AGENT_ID,
      TOOL_SESSION_ID,
      FIRST_CONVERSATION_PARTITION,
    );
    let (start_id, start_payload) = start_record_parts();
    let output = RedisEchoOutput {
      value: "hello".to_owned(),
    };
    let output_json =
      serde_json::to_string(&output).expect("output serializes");
    let (result_id, result_payload) =
      result_record_parts(ToolResultStatus::Success, &output_json);
    let assistant_payload =
      assistant_call_payload(ECHO_TOOL, json!({"text": "hello"}));
    let commands = vec![
      pointer_get(&pointer_key),
      hget_cmd(&part_key, &result_id, Value::Nil),
      pointer_get(&pointer_key),
      hget_cmd(&part_key, &start_id, Value::Nil),
      pointer_get(&pointer_key),
      hget_cmd(
        &part_key,
        TOOL_MESSAGE_ID,
        Value::BulkString(assistant_payload),
      ),
      pointer_get(&pointer_key),
      hset_nx_pipeline(&part_key, &start_id, &start_payload, true),
      pointer_get(&pointer_key),
      hset_nx_pipeline(&part_key, &result_id, &result_payload, true),
      pointer_get(&pointer_key),
      hget_cmd(&part_key, &result_id, Value::BulkString(result_payload)),
    ];
    let mock =
      MockRedisConnection::new(commands).assert_all_commands_consumed();
    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);
    let calls = Arc::new(AtomicUsize::new(0));
    let registry = activity_registry(RedisEchoTool {
      calls: Arc::clone(&calls),
    });
    let executor = ToolExecutor::new(&storage, &registry, stream_runtime());
    let input = ToolExecutionInput::new(tool_call(), ECHO_TOOL, tool_version());
    let heartbeat: Arc<dyn ToolHeartbeat> = Arc::new(RedisTestHeartbeat);

    let first = executor
      .execute(&input, &activity_context_with(Arc::clone(&heartbeat)))
      .await
      .expect("first execution succeeds");
    let retry = executor
      .execute(&input, &activity_context_with(heartbeat))
      .await
      .expect("retry reads the stored result");

    assert_eq!(first.status(), ToolResultStatus::Success);
    assert_eq!(retry.status(), ToolResultStatus::Success);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
  }

  #[rstest]
  #[case(false, ToolResultStatus::NotExecuted, "tool was not executed")]
  #[case(true, ToolResultStatus::Unknown, "tool result unknown")]
  #[tokio::test]
  async fn non_idempotent_finalization_derives_state_from_redis_start_marker(
    #[case] started: bool,
    #[case] expected_status: ToolResultStatus,
    #[case] expected_content: &str,
  ) {
    let _clock = fix_now_millis(FIXED_NOW_MILLIS);
    let pointer_key = current_partition_key(TOOL_AGENT_ID, TOOL_SESSION_ID);
    let part_key = partition_key(
      TOOL_AGENT_ID,
      TOOL_SESSION_ID,
      FIRST_CONVERSATION_PARTITION,
    );
    let (start_id, start_payload) = start_record_parts();
    let (result_id, expected_payload) =
      result_record_parts(expected_status, expected_content);
    let start_response = if started {
      Value::BulkString(start_payload)
    } else {
      Value::Nil
    };
    let commands = vec![
      pointer_get(&pointer_key),
      hget_cmd(&part_key, &result_id, Value::Nil),
      pointer_get(&pointer_key),
      hget_cmd(&part_key, &start_id, start_response),
      pointer_get(&pointer_key),
      hset_nx_pipeline(&part_key, &result_id, &expected_payload, true),
    ];
    let mock =
      MockRedisConnection::new(commands).assert_all_commands_consumed();
    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);
    let registry = ToolRegistry::new();
    let executor = ToolExecutor::new(&storage, &registry, stream_runtime());

    let output = executor
      .finalize(&ToolFinalizationInput::new(
        tool_call(),
        ToolFinalizationReason::NonIdempotentFailure,
      ))
      .await
      .expect("finalization stores a result");

    assert_eq!(output.status(), expected_status);
  }

  #[tokio::test]
  async fn existing_redis_result_wins_over_finalization() {
    let _clock = fix_now_millis(FIXED_NOW_MILLIS);
    let pointer_key = current_partition_key(TOOL_AGENT_ID, TOOL_SESSION_ID);
    let part_key = partition_key(
      TOOL_AGENT_ID,
      TOOL_SESSION_ID,
      FIRST_CONVERSATION_PARTITION,
    );
    let (result_id, winner_payload) =
      result_record_parts(ToolResultStatus::Success, "stored winner");
    let commands = vec![
      pointer_get(&pointer_key),
      hget_cmd(&part_key, &result_id, Value::BulkString(winner_payload)),
    ];
    let mock =
      MockRedisConnection::new(commands).assert_all_commands_consumed();
    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);
    let registry = ToolRegistry::new();
    let executor = ToolExecutor::new(&storage, &registry, stream_runtime());

    let output = executor
      .finalize(&ToolFinalizationInput::new(
        tool_call(),
        ToolFinalizationReason::NonIdempotentFailure,
      ))
      .await
      .expect("existing result is returned");

    assert_eq!(output.status(), ToolResultStatus::Success);
  }

  #[tokio::test]
  async fn finalization_confirms_append_and_retry_reads_same_redis_status() {
    let _clock = fix_now_millis(FIXED_NOW_MILLIS);
    let pointer_key = current_partition_key(TOOL_AGENT_ID, TOOL_SESSION_ID);
    let part_key = partition_key(
      TOOL_AGENT_ID,
      TOOL_SESSION_ID,
      FIRST_CONVERSATION_PARTITION,
    );
    let reason = ToolFinalizationReason::RetriesExhausted;
    let (result_id, result_payload) =
      result_record_parts(reason.status(), reason.content());
    let commands = vec![
      pointer_get(&pointer_key),
      hset_nx_pipeline(&part_key, &result_id, &result_payload, true),
      pointer_get(&pointer_key),
      hset_nx_pipeline(&part_key, &result_id, &result_payload, false),
      pointer_get(&pointer_key),
      hget_cmd(&part_key, &result_id, Value::BulkString(result_payload)),
    ];
    let mock =
      MockRedisConnection::new(commands).assert_all_commands_consumed();
    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);
    let registry = ToolRegistry::new();
    let executor = ToolExecutor::new(&storage, &registry, stream_runtime());
    let input = ToolFinalizationInput::new(tool_call(), reason);

    let first = executor.finalize(&input).await.expect("first stores");
    let retry = executor.finalize(&input).await.expect("retry reads");

    assert_eq!(first.status(), ToolResultStatus::RetriesExhausted);
    assert_eq!(retry.status(), ToolResultStatus::RetriesExhausted);
  }

  #[tokio::test]
  async fn workflow_projection_reads_only_declared_fields_from_redis_message() {
    let _clock = fix_now_millis(FIXED_NOW_MILLIS);
    let pointer_key = current_partition_key(TOOL_AGENT_ID, TOOL_SESSION_ID);
    let part_key = partition_key(
      TOOL_AGENT_ID,
      TOOL_SESSION_ID,
      FIRST_CONVERSATION_PARTITION,
    );
    let assistant_payload = assistant_call_payload(
      INVOICE_TOOL,
      json!({
        "invoice_id": "VIP-7",
        "lines": ["line-a", "line-b"],
        "secret": "hidden",
      }),
    );
    let commands = vec![
      pointer_get(&pointer_key),
      hget_cmd(
        &part_key,
        TOOL_MESSAGE_ID,
        Value::BulkString(assistant_payload),
      ),
    ];
    let mock =
      MockRedisConnection::new(commands).assert_all_commands_consumed();
    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);
    let calls = Arc::new(AtomicUsize::new(0));
    let registry = workflow_registry(RedisInvoiceTool {
      calls: Arc::clone(&calls),
    });
    let control = ToolControl::new(&storage, &registry, stream_runtime());
    let input =
      ToolProjectionInput::new(tool_call(), INVOICE_TOOL, tool_version());

    let output = control
      .read_projection(&input)
      .await
      .expect("projection succeeds");

    assert_eq!(
      output,
      ToolProjectionOutput::projection(json!({"invoice_id": "VIP-7"}))
    );
    let rendered = serde_json::to_string(&output).expect("output serializes");
    assert!(!rendered.contains("hidden"));
    assert!(!rendered.contains("line-a"));
  }

  #[tokio::test]
  async fn workflow_materialization_stores_large_redis_result_and_retry_is_idempotent()
   {
    let _clock = fix_now_millis(FIXED_NOW_MILLIS);
    let pointer_key = current_partition_key(TOOL_AGENT_ID, TOOL_SESSION_ID);
    let part_key = partition_key(
      TOOL_AGENT_ID,
      TOOL_SESSION_ID,
      FIRST_CONVERSATION_PARTITION,
    );
    let lines = vec!["payload-segment".to_owned(); 600];
    let args = json!({
      "invoice_id": "VIP-7",
      "lines": lines,
      "secret": "hidden",
    });
    let assistant_payload = assistant_call_payload(INVOICE_TOOL, args);
    let expected_report = serde_json::to_string(&RedisInvoiceReport {
      invoice_id: "VIP-7".to_owned(),
      requires_approval: true,
      payload: lines.join(","),
    })
    .expect("report serializes");
    assert!(
      expected_report.len() > DEFAULT_COMPRESS_BLOCKING_THRESHOLD,
      "the stored report must exceed the Redis blocking threshold"
    );
    let (result_id, result_payload) =
      result_record_parts(ToolResultStatus::Success, &expected_report);
    let (start_id, _) = start_record_parts();
    let commands = vec![
      pointer_get(&pointer_key),
      hget_cmd(&part_key, &result_id, Value::Nil),
      pointer_get(&pointer_key),
      hget_cmd(&part_key, &start_id, Value::Nil),
      pointer_get(&pointer_key),
      hget_cmd(
        &part_key,
        TOOL_MESSAGE_ID,
        Value::BulkString(assistant_payload),
      ),
      pointer_get(&pointer_key),
      hset_nx_pipeline(&part_key, &result_id, &result_payload, true),
      pointer_get(&pointer_key),
      hget_cmd(
        &part_key,
        &result_id,
        Value::BulkString(result_payload.clone()),
      ),
      pointer_get(&pointer_key),
      hget_cmd(&part_key, &result_id, Value::BulkString(result_payload)),
    ];
    let mock =
      MockRedisConnection::new(commands).assert_all_commands_consumed();
    let storage = storage_with_mock(mock, DEFAULT_COMPRESS_BLOCKING_THRESHOLD);
    let calls = Arc::new(AtomicUsize::new(0));
    let registry = workflow_registry(RedisInvoiceTool {
      calls: Arc::clone(&calls),
    });
    let control = ToolControl::new(&storage, &registry, stream_runtime());
    let input = ToolMaterializeInput::new(
      tool_call(),
      INVOICE_TOOL,
      tool_version(),
      json!({"requires_approval": true}),
    );

    let output = control
      .materialize(&input, &activity_context())
      .await
      .expect("materialization succeeds");
    assert_eq!(output.status(), ToolResultStatus::Success);
    let rendered = serde_json::to_string(&output).expect("output serializes");
    assert!(!rendered.contains("payload-segment"));
    assert_eq!(
      serde_json::from_str::<serde_json::Value>(&rendered)
        .expect("output is JSON")
        .as_object()
        .map(serde_json::Map::len),
      Some(1)
    );
    let CallRecordState::Terminal(stored) = store::call_state(
      &storage,
      TOOL_AGENT_ID,
      TOOL_SESSION_ID,
      TOOL_MESSAGE_ID,
      TOOL_CALL_ID,
    )
    .await
    .expect("stored result reads") else {
      panic!("materialized result is terminal");
    };
    assert_eq!(stored.status(), ToolResultStatus::Success);
    assert_eq!(stored.content(), expected_report);
    assert!(stored.content().len() > DEFAULT_COMPRESS_BLOCKING_THRESHOLD);
    let retry = control
      .materialize(&input, &activity_context())
      .await
      .expect("retry reads stored status");
    assert_eq!(retry.status(), ToolResultStatus::Success);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
  }
}
