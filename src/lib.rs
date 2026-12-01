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
//! use carisa_core::agent::{Model, Provider, ProviderId};
//! use carisa_core::memory::session::inmemory::InMemoryLogStorage;
//! use carisa_core::{
//!   AgentBuilder, AgentPlatformBuilder, Worker, WorkerSetBuilder,
//! };
//! use temporalio_client::{Client, ClientOptions, ConnectionOptions, Url};
//! use temporalio_sdk::Runtime;
//! use tokio::sync::oneshot;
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
//!     .build()?;
//!
//!   let worker = Worker::builder().platform(&platform).build()?;
//!   let workers = WorkerSetBuilder::default().worker(worker).build()?;
//!   let worker_client = client.clone();
//!   let (workflow_result_tx, workflow_result_rx) = oneshot::channel();
//!   let shutdown = async move {
//!     let result = async {
//!       for agent_loop in platform.run_all(&client).await? {
//!         agent_loop.result().await?;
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
//! The example uses Ollama's provider identity only to satisfy platform
//! configuration; the current workflow stores the agent preamble and does not
//! call a model. See [`agent`] for provider, model, and workflow configuration.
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
//! - [`identity`]: shared agent and session identifier aliases, plus the ULID
//!   generator used for new sessions.
//!
//! The most used types are re-exported at the crate root.

pub mod agent;
pub mod identity;
pub mod memory;
pub mod skill;

pub use agent::{
  Agent, AgentBuilder, AgentModel, AgentModelBuilder, AgentPlatform,
  AgentPlatformBuilder, AgentRuntimeConfig, AgentRuntimeConfigBuilder,
  PlatformError, Worker, WorkerBuilder, WorkerError, WorkerSet,
  WorkerSetBuilder,
};
pub use identity::{AgentId, SessionId, generate_id};
pub use memory::session;
pub use skill::{
  DomainSkill, DomainSkillBuilder, LoadSkillError, MarkdownSkillError,
  PlatformSkill, PlatformSkillBuilder, SkillMetadata,
};
