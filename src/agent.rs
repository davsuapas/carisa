//! Create configured agents and start their workflows.
//!
//! Agents are Rust values. Configure providers and models in a JSON file (or
//! with the builder), attach agents and a log storage backend, then call
//! [`AgentPlatformBuilder::build`]. Build one [`Worker`] for each platform to
//! poll its task queue; a Temporal client starts workflows through
//! [`AgentPlatform::run_all`] or [`AgentPlatform::run`]. Use [`WorkerSet`] to
//! run workers for several distinct queues together.
//!
//! # Creating agents
//!
//! An [`crate::Agent`] groups required instructions with optional domain
//! skills, platform skills, and a model selection. A domain skill describes a
//! reusable capability; a platform skill describes a runtime capability and
//! can be marked to load automatically. Build skills separately and pass
//! them to the corresponding builder fields.
//!
//! ```rust
//! use carisa_core::{AgentBuilder, AgentModel, DomainSkillBuilder};
//!
//! let research_skill = DomainSkillBuilder::default()
//!   .id("research".to_owned())
//!   .title("Research".to_owned())
//!   .description("Find and compare relevant sources.".to_owned())
//!   .instructions("Check reliable sources.".to_owned())
//!   .version("1.0.0".to_owned())
//!   .build()
//!   .expect("all required skill fields are set");
//!
//! let agent = AgentBuilder::default()
//!   .id("researcher".to_owned())
//!   .instructions("Answer clearly and cite relevant evidence.".to_owned())
//!   .domain_skills(vec![research_skill])
//!   .model(AgentModel::new("gpt-4o"))
//!   .build()
//!   .expect("agent instructions are set");
//!
//! assert_eq!(agent.model().map(AgentModel::id), Some("gpt-4o"));
//! ```
//!
//! [`crate::AgentModel`] selects a model by its configured ID and can override
//! its generation settings. `AgentModel::new("gpt-4o")` inherits all model
//! settings; omitting the model uses the platform default. The selected model
//! must be configured on the platform.
//!
//! # Building and launching
//!
//! Supply a configuration file containing providers and models, add the
//! agents and a log storage backend, and build the platform. Build a
//! [`Worker`] from that platform and run it while the client starts workflows
//! on the platform's queue. For several platforms with distinct queues, add
//! one worker per platform to a [`WorkerSet`]. Every loop gets a newly
//! generated session ID.
//!
//! ```rust,no_run
//! use std::sync::Arc;
//!
//! use carisa_core::{AgentBuilder, AgentPlatformBuilder};
//! use carisa_core::memory::session::inmemory::InMemoryLogStorage;
//! use temporalio_client::Client;
//!
//! async fn launch_agents(
//!   client: &Client,
//! ) -> Result<(), Box<dyn std::error::Error>> {
//!   let agent = AgentBuilder::default()
//!     .id("assistant".to_owned())
//!     .instructions("Answer questions about the project.".to_owned())
//!     .model("gpt-4o")
//!     .build()?;
//!
//!   let platform = AgentPlatformBuilder::from_file("runtime.json")?
//!     .agent(agent)
//!     .log_storage(Arc::new(InMemoryLogStorage::new()))
//!     .build()?;
//!
//!   let started = platform.run_all(client).await?;
//!   for agent_loop in started {
//!     agent_loop.result().await?;
//!   }
//!   Ok(())
//! }
//! ```
//!
//! The file path can be supplied directly with
//! [`AgentPlatformBuilder::from_file`] or through `CARISA_CONFIG_PATH` with
//! [`AgentPlatformBuilder::from_env_path`]. The environment may also provide
//! credentials referenced by the file. See the crate-level quick start for
//! an example that creates and runs the worker and client together.

mod activities;
mod config;
mod connect;
mod error;
mod platform;
mod provider;
mod resolve;
mod runtime;
mod runtime_config;
mod secret;
mod types;
pub mod worker;
mod workflow;

pub use config::{
  CallerIdentity, CallerIdentityBuilder, Defaults, DefaultsBuilder, Generation,
  GenerationBuilder, Model, ModelBuilder, Provider, ProviderBuilder, Retries,
  RetriesBuilder, Tls, TlsBuilder, Transport, TransportBuilder,
};
pub use error::{PlatformError, WorkflowError};
pub use platform::{AgentPlatform, AgentPlatformBuilder};
pub use provider::ProviderId;
pub use runtime_config::{
  ActivitiesConfig, ActivitiesConfigBuilder, ActivitySchedule,
  ActivityScheduleBuilder, AgentRuntimeConfig, AgentRuntimeConfigBuilder,
  IdConflictPolicy, PreambleSettings, PreambleSettingsBuilder, RetryConfig,
  RetryConfigBuilder, WorkerConfig, WorkerConfigBuilder, WorkflowConfig,
  WorkflowConfigBuilder,
};
pub use secret::Secret;
pub use types::{Agent, AgentBuilder, AgentModel, AgentModelBuilder};
pub use worker::{
  Worker, WorkerBuilder, WorkerError, WorkerSet, WorkerSetBuilder,
};
pub use workflow::StartedAgentLoop;
