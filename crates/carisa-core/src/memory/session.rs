//! Session journal for agent interactions and streamed completions.
//!
//! The module keeps a durable journal of a conversation with a completion
//! model. Each message record stores the rig message as it was sent or
//! produced; see [`types`] for the stored representation and why provider
//! items are kept.
//!
//! The module owns six submodules: [`types`] defines the serializable
//! records and session metadata, [`storage`] defines the asynchronous
//! storage contracts, [`error`] defines the shared errors, [`inmemory`] and
//! [`redis`] implement the backends, and [`migration`] moves a session from
//! the active journal to cold storage.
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
//! - archiving sessions with metadata to cold storage without duplicating
//!   data.
//!
//! # Concepts
//!
//! - **Concept: Journal entry.** A [`LogRecord`] value: message records
//!   convert from [`LogMessage`], while internal tool records stay opaque
//!   outside the crate and travel with the active conversation partition.
//!
//! # Behavior
//!
//! ## Record shapes
//!
//! [`LogRecord`] wraps either a [`LogMessage`] or an opaque internal record.
//! Message records serialize exactly as before, so old journal entries
//! remain readable, and internal records carry an explicit kind plus message
//! and call identities instead of relying on identifier parsing.
//!
//! # Invariants
//!
//! - **Invariant: Storage backends place internal records in the active
//!   conversation partition without opening new partitions.**
//!
//! # How it works
//!
//! The usual flow is:
//!
//! 1. a live stream starts producing output,
//! 2. the stream is finished and folded into one assistant turn,
//! 3. durable messages are saved into the active session journal,
//! 4. an inactive session can later be moved to archival storage.
//!
//! Storage backends return journal records without interpreting tool
//! payloads or projecting provider messages. The caller that prepares a
//! model request combines the records with the relevant tool configuration
//! and builds the provider message history.
//!
//! # Design decisions
//!
//! - **Decision: Two journal record shapes.** A [`LogMessage`] is always a
//!   conversation record: one rig message plus its identity and
//!   [`Etiqueta`]. Tool execution needs durable call state that is not a
//!   provider message, has its own small payload, and must share the exact
//!   same atomic, idempotent `append`, partition movement, and migration as
//!   conversation messages. Folding that state into [`LogMessage`] would
//!   require a fake message or optional fields that admit invalid
//!   combinations. Affects: storage backends, migration, and request
//!   preparation.

// Shared error type for session journal operations and storage backends.
pub mod error;
// Migration of a session from the active journal to cold storage.
pub mod migration;
// Redis-backed active session journal and metadata storage.
pub mod redis;
// Storage contracts for active journals, cold storage, and metadata.
pub mod storage;
// Serializable session journal records, labels, metadata, and timestamps.
pub mod types;

// In-memory storage implementations for deterministic tests.
pub mod inmemory;

pub use error::LogError;
pub use storage::{ColdStorage, LogStorage, SessionMetaStore};
pub use types::{
  AgentId, AppendOutcome, Etiqueta, LogMessage, LogRecord, MessageId,
  RIG_CORE_VERSION, SessionId, SessionMeta, StoredLogMessage, TimestampMillis,
};
pub(crate) use types::{InternalRecord, InternalRecordKind};
