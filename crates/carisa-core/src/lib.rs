//! Core library for the Carisa platform.
//!
//! Carisa runs LLM agents as durable Temporal workflows. An agent is a Rust
//! value that combines instructions, optional skills, and a model; the
//! platform validates that definition against a JSON configuration of
//! providers and models, and a worker executes the resulting workflows.
//!
//! # Quick start
//!
//! Start a local Temporal server with `temporal server start-dev`, then run
//! this example. It connects a client, starts a worker on the platform's task
//! queue, launches one workflow, waits for it to finish, and shuts the worker
//! down. The in-memory log storage keeps the setup self-contained.
//!
//! The binary needs direct dependencies on `temporalio-client`,
//! `temporalio-sdk`, and Tokio with the `macros`, `rt-multi-thread`, and
//! `sync` features.
//!
//! ```rust,no_run
//! use std::sync::Arc;
//!
//! use async_trait::async_trait;
//! use carisa_core::agent::{Model, Provider, ProviderId};
//! use carisa_core::memory::session::inmemory::InMemoryLogStorage;
//! use carisa_core::stream::{Envelope, MessageSink, SendError};
//! use carisa_core::{
//!   AgentBuilder, AgentPlatformBuilder, AgentStatus, Worker, WorkerSetBuilder,
//! };
//! use temporalio_client::{Client, ClientOptions, ConnectionOptions, Url};
//! use temporalio_sdk::Runtime;
//! use tokio::sync::oneshot;
//!
//! struct PrintSink;
//!
//! #[async_trait]
//! impl MessageSink for PrintSink {
//!   async fn send(&self, envelope: &Envelope) -> Result<(), SendError> {
//!     println!("{} {}", envelope.kind(), envelope.event_id());
//!     Ok(())
//!   }
//! }
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!   let runtime = Runtime::from_current_tokio(Default::default())?;
//!   let connection = ConnectionOptions::new(
//!     Url::parse("http://localhost:7233")?,
//!   )
//!   .build();
//!   let client = Client::connect(
//!     connection,
//!     ClientOptions::new("default").build(),
//!   )
//!   .await?;
//!
//!   let agent = AgentBuilder::default()
//!     .id("assistant".to_owned())
//!     .instructions("You are a helpful assistant.".to_owned())
//!     .model("llama3.2")
//!     .build()?;
//!
//!   let platform = AgentPlatformBuilder::new(Arc::new(
//!     InMemoryLogStorage::new(),
//!   ))
//!     .providers([Provider::new(
//!       "ollama",
//!       ProviderId::resolve("ollama")?,
//!       None,
//!     )])
//!     .models([Model::new("llama3.2", "ollama")])
//!     .agent(agent)
//!     .message_sink(Arc::new(PrintSink))
//!     .build()?;
//!
//!   let worker = Worker::builder().platform(&platform).build()?;
//!   let workers = WorkerSetBuilder::default().worker(worker).build()?;
//!   let worker_client = client.clone();
//!   let (workflow_result_tx, workflow_result_rx) = oneshot::channel();
//!   let shutdown = async move {
//!     let result = async {
//!       for agent_loop in platform.run_all(&client).await? {
//!         let result = agent_loop.result().await?;
//!         match result.status {
//!           AgentStatus::Stopped => {
//!             if let Some(message) = &result.final_message {
//!               println!("{}", message.text);
//!             }
//!             println!("tokens: {:?}", result.usage.total_tokens);
//!           }
//!           AgentStatus::Failed => {
//!             if let Some(failure) = &result.failure {
//!               println!("failed in {:?}: {}", failure.stage, failure.cause);
//!             }
//!           }
//!           _ => {}
//!         }
//!       }
//!       Ok::<(), carisa_core::agent::WorkflowError>(())
//!     }
//!     .await;
//!     let _ = workflow_result_tx.send(result);
//!   };
//!
//!   workers.run(&runtime, worker_client, shutdown).await?;
//!   workflow_result_rx.await??;
//!
//!   Ok(())
//! }
//! ```
//!
//! The example uses Ollama's provider identity; the workflow calls the model,
//! so an Ollama server must be running with the `llama3.2` model pulled. The
//! in-memory log storage keeps the session history in the process. The
//! platform registers `PrintSink` with `AgentPlatformBuilder::message_sink`;
//! see [`stream`] for the sink and emitter guides and examples. See [`agent`]
//! for provider, model, and workflow configuration.
//!
//! # Modules
//!
//! - [`agent`]: agent and platform builders, provider and model
//!   configuration, runtime settings, and the entry points that start the
//!   Temporal workflows.
//! - [`skill`]: reusable capabilities attached to an agent, either platform
//!   skills shipped with the runtime or domain skills written in Rust or
//!   Markdown.
//! - [`memory`]: durable session history. It defines the storage abstraction
//!   and provides in-memory and Redis implementations.
//! - [`tools`]: tool authoring contracts, default tool configuration, failure
//!   policy, and declarations on platforms, agents, and skills.
//! - [`identity`]: shared agent and session identifier aliases, plus ULID
//!   generation for new sessions.
//! - [`stream`]: transport-independent output channel contracts, envelope,
//!   deterministic identity, retry budget, and heartbeat during waits.
//!
//! # Concepts and decisions
//!
//! Each owner module documents the concepts and decisions it is responsible
//! for. The output channel's concepts, transport independence, source
//! ownership, deterministic identity, effective window, heartbeat, and failure
//! semantics live in [`stream`] and are the reference for changes to that
//! module.
//!
//! The most used types are re-exported at the crate root.

#[cfg(test)]
extern crate self as carisa_core;

pub mod agent;
pub mod identity;
pub mod memory;
pub mod skill;
pub mod stream;
pub mod tools;

pub use agent::{
  Agent, AgentBuilder, AgentModel, AgentModelBuilder, AgentPlatform,
  AgentPlatformBuilder, AgentResult, AgentRuntimeConfig,
  AgentRuntimeConfigBuilder, AgentStatus, FinalMessage, PlatformError,
  PlatformStream, UsageSummary, Worker, WorkerBuilder, WorkerError, WorkerSet,
  WorkerSetBuilder,
};
pub use identity::{AgentId, SessionId, generate_id};
pub use memory::session;
pub use skill::{
  DomainSkill, DomainSkillBuilder, LoadSkillError, MarkdownSkillError,
  PlatformSkill, PlatformSkillBuilder, SkillMetadata,
};
pub use tools::{ToolConfig, ToolConfigError, ToolFailurePolicy};
