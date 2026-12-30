//! Memory management for the agent, organized into focused submodules.
//!
//! The module defines the session journal abstraction used by the agent
//! loop: [`session`] provides the serializable records, asynchronous storage
//! contracts, in-memory and Redis backends, and migration to cold storage.

// Session journal types, storage contracts, backends, and migration.
pub mod session;
