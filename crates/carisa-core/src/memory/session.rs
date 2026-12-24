//! Session logging for agent interactions and streamed completions.
//!
//! This module keeps a durable history of a conversation with a completion
//! model. Each record stores the rig message exactly as it was sent or
//! produced, including the provider items that let the same model replay the
//! turn unchanged, which keeps signed reasoning valid and the provider's
//! prefix cache warm.
//!
//! The module covers:
//!
//! - reading the active journal records for the next request,
//! - keeping lightweight metadata about a session lifecycle,
//! - persisting a streamed completion once it finishes,
//! - marking the preamble and the condensation summary, which the storage
//!   backend uses to tell them apart and to split the history into
//!   partitions,
//! - storing internal tool call start and result records in the same journal
//!   with deterministic ids, without exposing them as model messages,
//! - archiving closed sessions to cold storage without duplicating data.
//!
//! Journal entries are [`LogRecord`] values: message records convert from
//! [`LogMessage`], while internal tool records stay opaque outside the
//! crate and travel with the active conversation partition.
//!
//! # Why the journal has two record shapes
//!
//! A [`LogMessage`] is always a conversation record: one rig message plus
//! its identity and [`Etiqueta`]. Tool execution needs durable call state
//! that is not a provider message, has its own small payload, and must share
//! the exact same atomic, idempotent `append`, partition movement, and
//! migration as conversation messages. Folding that state into
//! [`LogMessage`] would require a fake message or optional fields that admit
//! invalid combinations.
//!
//! [`LogRecord`] therefore wraps either a [`LogMessage`] or an opaque
//! internal record. Message records serialize exactly as before, so old
//! logs remain readable, and internal records carry an explicit kind plus
//! message and call identities instead of relying on identifier parsing.
//! Storage backends place internal records in the active conversation
//! partition without opening new partitions. They return journal records
//! without interpreting tool payloads or projecting provider messages.
//! The caller that prepares a model request combines the records with the
//! relevant tool configuration and builds the provider message history.
//!
//! The usual flow is:
//!
//! 1. a live stream starts producing output,
//! 2. the stream is finished and folded into one assistant turn,
//! 3. durable messages are saved into the active session log,
//! 4. an inactive session can later be moved to archival storage.
//!
//! Appends report atomically whether each message was inserted or already
//! existed. Retry-sensitive callers can read an existing record only when
//! needed, avoiding an unconditional read after every successful write.

pub mod error;
pub mod migration;
pub mod redis;
pub mod storage;
pub mod types;

pub mod inmemory;

pub use error::LogError;
pub use storage::{ColdStorage, LogStorage, SessionMetaStore};
pub use types::{
  AgentId, AppendOutcome, Etiqueta, LogMessage, LogRecord, MessageId,
  RIG_CORE_VERSION, SessionId, SessionMeta, StoredLogMessage, TimestampMillis,
};
pub(crate) use types::{InternalRecord, InternalRecordKind};
