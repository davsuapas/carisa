//! Redis implementation of active message and metadata storage.
//!
//! # Design overview
//!
//! Session history is stored in **per-session partitions**. Each partition is
//! a Redis hash whose fields are message ids (ULIDs) and whose values are
//! zstd-compressed JSON payloads. Each payload is a [`LogMessage`] holding one
//! rig [`Message`] verbatim, provider items included, so a history read back
//! can be sent to the same model unchanged. The hash acts as both index and
//! data, so a read needs no separate index lookup.
//!
//! A condensation message closes the current partition and opens a new one
//! whose first entry is that condensation. This keeps the active context
//! small: `history` only ever reads the current partition.
//!
//! # Usage
//!
//! See [`RedisLogStorage::builder`] for a complete construction example with
//! custom compression settings, and [`RedisLogStorage::new`] for the default
//! setup. The examples live on those items so they stay next to the API they
//! describe.
//!
//! # Key layout
//!
//! ```text
//! session:{agent_id}:{session_id}:part:{partition}   HASH<MessageId, payload>
//! session:{agent_id}:{session_id}:current_partition  integer
//! meta:{agent_id}:{session_id}                       JSON SessionMeta
//! ```
//!
//! Partition `0` (`INITIAL_PARTITION`) holds the optional preamble. Conversation
//! messages start in partition `1`; condensations advance the active
//! conversation partition.
//!
//! # Write path (`append`)
//!
//! `append` reads the partition pointer (defaulting to `1`) and writes every
//! conversation message with `HSETNX` into the active partition, inside one
//! atomic pipeline. Existing message ids are left unchanged. A preamble is
//! written only if its id is absent from partition `0`. A condensation advances
//! the pointer and writes its message only if the message id is absent from the
//! newly opened partition. Missing or legacy pointers below `1` are normalized
//! to `1` in the same pipeline. The pipeline returns each insert result so
//! callers can distinguish new writes from duplicates without another read.
//!
//! `append` is expected to receive few messages per call, so messages are
//! compressed one by one.
//! `find_active_message` uses the partition pointer and `HGET` to recover one
//! stored completion and its activity result without scanning older
//! partitions.
//!
//! # Read path (`history`)
//!
//! `history` resolves the active conversation partition with `GET`, never
//! reading partition `0`, and then reads it with a single `HGETALL`. Since
//! `HGETALL` does not guarantee field order, decoded messages are sorted by
//! their ULID id, whose lexicographic order matches creation order.
//!
//! # Compression and the blocking pool
//!
//! Payloads are compressed with zstd (default level `3`). Compression and
//! decompression are CPU-bound, so work above `compress_blocking_threshold` is
//! moved to the blocking pool with `tokio::task::spawn_blocking`. The
//! threshold is applied per message when compressing and to the whole batch
//! when decompressing a partition.
//!
//! # Testability
//!
//! The storage is generic over the connection type `C` so tests can inject
//! `redis_test::MockRedisConnection`; production uses
//! `redis::aio::ConnectionManager`.

use std::{collections::HashMap, sync::Arc};

use async_trait::async_trait;
use redis::{AsyncCommands, Client, aio::ConnectionManager};
use rig_core::completion::Message;

use crate::session::{
  AppendOutcome, Etiqueta, LogError, LogMessage, SessionMeta, StoredLogMessage,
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
  async fn encode_message_sized(
    &self,
    message: &LogMessage,
  ) -> Result<Vec<u8>, LogError> {
    let json = serde_json::to_vec(message)?;
    let level = self.zstd_level;

    if json.len() < self.compress_blocking_threshold {
      return compress(&json, level);
    }

    tokio::task::spawn_blocking(move || compress(&json, level))
      .await
      .map_err(LogError::Task)?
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
    messages: Vec<LogMessage>,
  ) -> Result<Vec<AppendOutcome>, LogError> {
    if messages.is_empty() {
      return Ok(Vec::new());
    }

    let mut encoded: Vec<(String, Vec<u8>, Etiqueta)> =
      Vec::with_capacity(messages.len());
    for message in messages {
      let payload = self.encode_message_sized(&message).await?;
      let etiqueta = message.etiqueta;
      encoded.push((message.id, payload, etiqueta));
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
    for (id, payload, etiqueta) in &encoded {
      match etiqueta {
        Etiqueta::Preamble => {
          pipeline.hset_nx(&initial_partition_key, id, payload);
        }
        Etiqueta::Condensation => {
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
        Etiqueta::None => {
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

  async fn find_active_message(
    &self,
    agent_id: &str,
    session_id: &str,
    message_id: &str,
  ) -> Result<Option<LogMessage>, LogError> {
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
      .arg(message_id)
      .query_async(&mut connection)
      .await?;
    let Some(payload) = payload else {
      return Ok(None);
    };

    let message = if payload.len() < self.compress_blocking_threshold {
      decompress(&payload)?
    } else {
      tokio::task::spawn_blocking(move || decompress(&payload))
        .await
        .map_err(LogError::Task)??
    };
    Ok(Some(message))
  }

  async fn history(
    &self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<Vec<Message>, LogError> {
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

    let mut messages = if total_bytes < self.compress_blocking_threshold {
      decompress_all(payloads)?
    } else {
      tokio::task::spawn_blocking(move || decompress_all(payloads))
        .await
        .map_err(LogError::Task)??
    };

    // `HGETALL` does not guarantee a field order, so restore the
    // chronological order explicitly. Message ids are ULIDs, whose
    // lexicographic order matches their creation order.
    messages.sort_by(|left, right| left.id.cmp(&right.id));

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

fn compress(json: &[u8], level: i32) -> Result<Vec<u8>, LogError> {
  let compressed = zstd::stream::encode_all(json, level).map_err(|error| {
    LogError::Compression {
      message: error.to_string(),
    }
  })?;
  Ok(compressed)
}

fn decompress(compressed: &[u8]) -> Result<LogMessage, LogError> {
  let json = zstd::stream::decode_all(compressed).map_err(|error| {
    LogError::Decompression {
      message: error.to_string(),
    }
  })?;
  let message = serde_json::from_slice(&json)?;
  Ok(message)
}

/// Decompresses a batch of payloads, returning messages in the same order.
fn decompress_all(payloads: Vec<Vec<u8>>) -> Result<Vec<LogMessage>, LogError> {
  let mut messages = Vec::with_capacity(payloads.len());
  for compressed in payloads {
    messages.push(decompress(&compressed)?);
  }
  Ok(messages)
}

#[cfg(test)]
mod tests {
  use redis::Value;
  use redis_test::{MockCmd, MockRedisConnection};

  use super::*;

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
      .append(agent_id, session_id, vec![message.clone()])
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
      .append(agent_id, session_id, vec![message.clone()])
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
      .append(agent_id, session_id, vec![preamble.clone()])
      .await
      .expect("first preamble append should succeed");
    let replay = storage
      .append(agent_id, session_id, vec![preamble.clone()])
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
  async fn find_active_message_reads_the_current_partition_entry() {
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
      .find_active_message(agent_id, session_id, message_id)
      .await
      .expect("lookup should succeed")
      .expect("the active partition contains the message");

    assert_eq!(found.id, message_id);
    assert_eq!(found.completion_output(), Some(completion_output));
  }

  #[tokio::test]
  async fn find_active_message_returns_none_when_id_is_absent() {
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
      .find_active_message(agent_id, session_id, message_id)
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
    let messages = vec![preamble.clone(), user.clone()];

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
        message_id: message.id.clone(),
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
      .append(agent_id, session_id, vec![message.clone()])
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
      .append(agent_id, session_id, vec![message.clone()])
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
        vec![m1.clone(), m2.clone(), m3.clone()],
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
      .append(agent_id, session_id, vec![message.clone()])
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
  async fn history_reads_from_partition_one_not_the_initial_partition() {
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

    // Entries are returned out of order on purpose to prove `history`
    // restores chronological order from the ULID ids.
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

    let history = storage
      .history(agent_id, session_id)
      .await
      .expect("history should succeed");

    assert_eq!(
      history,
      vec![
        Arc::unwrap_or_clone(m1.message),
        Arc::unwrap_or_clone(m2.message),
      ]
    );
  }

  #[tokio::test]
  async fn history_without_pointer_reads_an_empty_partition() {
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

    let history = storage
      .history(agent_id, session_id)
      .await
      .expect("history should succeed");

    assert_eq!(history, Vec::new());
  }

  #[tokio::test]
  async fn history_decompresses_large_partition_via_spawn_blocking() {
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

    let history = storage
      .history(agent_id, session_id)
      .await
      .expect("history should succeed even via spawn_blocking");

    assert_eq!(
      history,
      vec![
        Arc::unwrap_or_clone(m1.message),
        Arc::unwrap_or_clone(m2.message),
      ]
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
}
