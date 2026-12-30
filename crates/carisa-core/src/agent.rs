//! Create configured agents and start their workflows.
//!
//! Agents are Rust values. Configure providers and models in a JSON file (or
//! with the builder), attach agents and a session journal backend, then call
//! [`AgentPlatformBuilder::build`]. Build one [`Worker`] for each platform
//! to poll its task queue; a Temporal client starts workflows through
//! [`AgentPlatform::run_all`] or [`AgentPlatform::run`]. Use [`WorkerSet`]
//! to run workers for several distinct queues together.
//!
//! The module coordinates configuration and model resolution at build time,
//! then the Temporal workflow and worker execute completion and tool
//! activities against the session journal and output channel. Its
//! submodules own configuration, rig connection, resolution, runtime
//! construction, the deterministic loop state machine, workflow and worker
//! orchestration, and activity adapters.
//!
//! # Examples
//!
//! ## Create an agent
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
//! ## Launch agents
//!
//! ```rust,no_run
//! use std::sync::Arc;
//!
//! use carisa_core::{AgentBuilder, AgentPlatformBuilder, AgentStatus};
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
//!     let result = agent_loop.result().await?;
//!     match result.status {
//!       AgentStatus::Stopped => {
//!         if let Some(message) = &result.final_message {
//!           println!("{}", message.text);
//!         }
//!       }
//!       AgentStatus::Failed => {
//!         eprintln!("agent failed: {:?}", result.failure);
//!       }
//!       _ => {}
//!     }
//!   }
//!   Ok(())
//! }
//! ```
//!
//! ## Print an agent result
//!
//! ```rust,no_run
//! use carisa_core::agent::{AgentStatus, StartedAgentLoop};
//!
//! async fn print_answer(
//!   agent_loop: &StartedAgentLoop,
//! ) -> Result<(), Box<dyn std::error::Error>> {
//!   let result = agent_loop.result().await?;
//!   match result.status {
//!     AgentStatus::Stopped => {
//!       if let Some(message) = &result.final_message {
//!         println!("{}", message.text);
//!       }
//!       println!("tokens: {:?}", result.usage.total_tokens);
//!     }
//!     AgentStatus::Failed => {
//!       if let Some(failure) = &result.failure {
//!         println!("failed in {:?}: {}", failure.stage, failure.cause);
//!       }
//!     }
//!     _ => {}
//!   }
//!   Ok(())
//! }
//! ```
//!
//! # Behavior
//!
//! ## Creating agents
//!
//! An [`crate::Agent`] groups required instructions with optional domain
//! skills, platform skills, and a model selection. A domain skill describes
//! a reusable capability; a platform skill describes a runtime capability
//! and can be marked to load automatically. Build skills separately and pass
//! them to the corresponding builder fields.
//!
//! An agent may declare tool names with `.tools([...])`, supply per-agent
//! defaults through `.tool_config(ToolConfig::default()...)`, and override
//! the platform failure policy with `.tool_failure_policy(...)`. Tool
//! defaults resolve property by property from tool to agent to platform to
//! built-in default (`timeout = "5s"`, `max_output = "8KiB"`,
//! `retries = 3`); a failure-policy override replaces the platform value
//! completely for this agent only, and the default when neither level
//! declares one is `continue`. Tools declared on an agent are always enabled
//! and carry no skill hints; tools declared only by skills are enabled when
//! a declaring skill is loaded at the start of the turn (initially platform
//! skills with `always_load`). See [`crate::tools`] for the complete tool
//! authoring and configuration guide, including complete examples.
//!
//! [`crate::AgentModel`] selects a model by its configured ID and can
//! override its generation settings. `AgentModel::new("gpt-4o")` inherits
//! all model settings; omitting the model uses the platform default. The
//! selected model must be configured on the platform.
//!
//! ## Building and launching
//!
//! Supply a configuration file containing providers and models, add the
//! agents and a session journal backend, and build the platform. Build a
//! [`Worker`] from that platform and run it while the client starts
//! workflows on the platform's queue. For several platforms with distinct
//! queues, add one worker per platform to a [`WorkerSet`]. Every loop gets a
//! newly generated session ID.
//!
//! The file path can be supplied directly with
//! [`AgentPlatformBuilder::from_file`] or through `CARISA_CONFIG_PATH` with
//! [`AgentPlatformBuilder::from_env_path`]. The environment may also provide
//! credentials referenced by the file. See the crate-level quick start for
//! an example that creates and runs the worker and client together.
//!
//! ## Results
//!
//! [`AgentPlatform::run_all`] and [`AgentPlatform::run`] return one
//! [`StartedAgentLoop`] per agent. Awaiting [`StartedAgentLoop::result`]
//! yields an [`AgentResult`], a provider-neutral value:
//!
//! - [`AgentResult::status`] is [`AgentStatus::Stopped`] when the model
//!   answered, or [`AgentStatus::Failed`] when the loop could not finish.
//! - [`AgentResult::final_message`] carries the answer text and reasoning;
//!   it is set only when the status is `Stopped`. The client result layer
//!   resolves it from the stored assistant message before returning the
//!   value.
//! - [`AgentResult::usage`] accumulates token counts and cost.
//! - [`AgentResult::failure`] explains a `Failed` status without prompt or
//!   response content.
//!
//! A result never contains raw rig messages, provider items, or tool calls.
//! A `Failed` status means the loop produced no answer rather than a pending
//! step. `iterations` counts completion turns applied across tool batches;
//! `max_turns` limits those completion turns and is not reset when tools run.
//!
//! [`AgentResult`] is `#[non_exhaustive]`: inspect it, do not build it.

// Temporal activities for preamble storage, completion turns, and tools.
mod activities;
// Provider, model, transport, and generation configuration values.
mod config;
// Rig client, request, and model construction boundary.
mod connect;
// Platform validation and workflow error types.
mod error;
// Provider-neutral completion turn contract and response classification.
mod llm;
// Deterministic agent-loop state machine and transitions.
mod machine;
// Agent platform builder, validation, and streaming configuration.
mod platform;
// Provider identifier re-export and validation.
mod provider;
// Agent-to-provider, model, and generation resolution.
mod resolve;
// HTTP retry policy in front of the provider transport.
mod retry;
// Agent runtime construction with model, preamble, and streaming.
mod runtime;
// Worker, workflow, and activity runtime configuration.
mod runtime_config;
// Secret reference types and resolution.
mod secret;
// Test-only helpers for capturing tracing events.
#[cfg(test)]
mod test_support;
// Agent definitions, builders, and model selection.
mod types;
// Temporal worker and worker-set types.
pub mod worker;
// Temporal workflow orchestration and result resolution.
mod workflow;

pub use config::{
  CallerIdentity, CallerIdentityBuilder, Defaults, DefaultsBuilder, Generation,
  GenerationBuilder, Model, ModelBuilder, Provider, ProviderBuilder, Retries,
  RetriesBuilder, Tls, TlsBuilder, Transport, TransportBuilder,
};
pub use error::{PlatformError, WorkflowError};
pub use llm::{FinalMessage, UsageSummary};
pub use machine::{AgentFailure, AgentResult, AgentStatus, FailureStage};
pub use platform::{AgentPlatform, AgentPlatformBuilder, PlatformStream};
pub use provider::ProviderId;
pub use runtime_config::{
  ActivitiesConfig, ActivitiesConfigBuilder, ActivitySchedule,
  ActivityScheduleBuilder, AgentRuntimeConfig, AgentRuntimeConfigBuilder,
  IdConflictPolicy, LlmSettings, LlmSettingsBuilder, PreambleSettings,
  PreambleSettingsBuilder, PublishSchedule, PublishScheduleBuilder,
  PublishSettings, PublishSettingsBuilder, RetryConfig, RetryConfigBuilder,
  WorkerConfig, WorkerConfigBuilder, WorkflowConfig, WorkflowConfigBuilder,
};
pub use secret::Secret;
pub use types::{Agent, AgentBuilder, AgentModel, AgentModelBuilder};
pub use worker::{
  Worker, WorkerBuilder, WorkerError, WorkerSet, WorkerSetBuilder,
};
pub use workflow::StartedAgentLoop;
