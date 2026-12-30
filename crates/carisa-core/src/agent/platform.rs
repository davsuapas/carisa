//! Builder and validated agent platform.
//!
//! The builder gathers providers, the shared [`Transport`], models, defaults,
//! agents, runtime settings, and session journal storage, then validates them
//! into an [`AgentPlatform`]. Providers, models, and defaults can be loaded
//! from JSON; agents and session journal storage are supplied in Rust. Each
//! build validates all references and resolves each agent's model before the
//! platform is returned.
//!
//! # Behavior
//!
//! ## Configuration file
//!
//! The root object requires `schema_version: 1` and accepts `providers`,
//! `transport`, `models`, `defaults`, `stream`, and `agent_runtime`. Unknown
//! sections and unknown fields inside them are rejected. Provider and model
//! collections are objects keyed by each entry's `name` and `id`,
//! respectively; mismatched keys are errors. Loading
//! a file creates a fresh builder. Repeated entries with the same key replace
//! the complete entry, not individual fields. Repeated `transport` and
//! `defaults` values also replace the complete value; builder calls to
//! `agent` and `agents` append agents. `CARISA_CONFIG_PATH` only selects the
//! file: there is no environment-to-configuration overlay. The environment
//! otherwise supplies referenced credentials.
//!
//! Builder calls to `providers` and `models` add new keys or replace an
//! existing entry by its name or ID. `transport` and `defaults` replace the
//! complete value; `default_model` changes only the default model. For a
//! configuration with no file, start with
//! [`AgentPlatformBuilder::new`] (or `default`) and provide `providers`,
//! `transport`, `models`, `default_model`, agents, runtime settings, and
//! session journal storage in Rust.
//!
//! ```json
//! {
//!   "schema_version": 1,
//!   "transport": { "timeout_ms": 60000 },
//!   "providers": {
//!     "openai": {
//!       "name": "openai",
//!       "kind": "openai",
//!       "api_key": { "env": "OPENAI_API_KEY" },
//!       "retries": { "max_retries": 4, "backoff_ms": 250 }
//!     }
//!   },
//!   "models": {
//!     "gpt-4o": {
//!       "id": "gpt-4o",
//!       "provider": "openai",
//!       "generation": { "temperature": 0.2, "max_tokens": 2048 }
//!     }
//!   },
//!   "defaults": { "model": "gpt-4o" },
//!   "stream": {
//!     "window_ms": 30000,
//!     "initial_wait_ms": 100,
//!     "backoff_factor": 2.0,
//!     "max_wait_ms": 10000,
//!     "kind_windows_ms": { "llm.text": 30000 }
//!   },
//!   "agent_runtime": {
//!     "worker": { "task_queue": "carisa-agents" },
//!     "workflow": {
//!       "id_conflict_policy": "use_existing",
//!       "max_turns": 16
//!     },
//!     "activities": {
//!       "preamble": {
//!         "schedule": {
//!           "start_to_close_timeout_ms": 30000,
//!           "retry": { "maximum_attempts": 5 }
//!         }
//!       },
//!       "llm": {
//!         "schedule": {
//!           "start_to_close_timeout_ms": 600000,
//!           "retry": { "maximum_attempts": 2 }
//!         },
//!         "heartbeat_timeout_ms": 60000
//!       },
//!       "publish": {
//!         "schedule": {
//!           "start_to_close_timeout_ms": 35000,
//!           "retry": { "maximum_attempts": 2 }
//!         },
//!         "heartbeat_timeout_ms": 17500
//!       },
//!       "default_retry": {
//!         "initial_interval_ms": 100,
//!         "backoff_coefficient": 2.0,
//!         "maximum_interval_ms": 10000
//!       }
//!     }
//!   }
//! }
//! ```
//!
//! ## Retry defaults
//!
//! Retry blocks are overrides: a field present in an activity wins, a missing
//! one inherits `default_retry`, and a missing one there uses the type
//! default (5 attempts, 100 ms, 2.0, 10 s). `maximum_interval_ms: null`
//! removes the cap. The LLM activity defaults to a `600 s` start-to-close and
//! `60 s` heartbeat. The publishing activity defaults its start-to-close to
//! the largest configured stream window plus `5 s` and its heartbeat to
//! `min(20 s, start_to_close / 2)`; validation rejects a publishing
//! start-to-close that does not cover the maximum stream window plus the
//! derived deadline margin.
//!
//! ## Message sink and stream configuration
//!
//! The message sink is Rust-only: pass one `Arc<dyn MessageSink>` with
//! [`AgentPlatformBuilder::message_sink`] to share it across platforms. Without
//! a sink the platform uses a shared no-op sink that accepts and discards
//! emissions without error. The `stream` section or
//! [`AgentPlatformBuilder::stream_config`] sets the retry window, backoff, and
//! per-kind window overrides; invalid values fail at build with stable
//! `stream.*` paths. [`AgentPlatform::stream`] returns the resolved sink,
//! policy, and configured windows as a [`PlatformStream`] without exposing
//! transport types. Agents cannot configure the sink, stream, LLM, or
//! publishing timeouts and heartbeats; derived values such as the local
//! heartbeat interval, SDK throttle, and deadline margin are not configurable.
//! Read the transport-independent channel decisions in [`crate::stream`] and
//! the emitter guide on [`crate::stream::Emitter`] before changing channel
//! configuration or emission behavior.
//!
//! ## Provider kinds and credentials
//!
//! Provider `kind` identifies a registered provider dialect: use a vendor
//! name when it has one dialect, or `vendor/format` otherwise. A gateway
//! implementing the `OpenAI` API uses `kind: "openai"` with `base_url`.
//! Credentials are required only for providers that need them. Secret values
//! may be literal, read from an environment variable, or read from a file;
//! they are resolved when the provider client is built, not when JSON is read.
//!
//! ## Agents
//!
//! Agents are Rust values rather than JSON entries, so per-agent model
//! overrides require rebuilding the application. An agent without an
//! explicit model uses the platform default. The resolution rules are
//! documented in [`super::resolve`].
//!
//! ## Tool configuration
//!
//! The builder also declares platform-level tool names with `.tools([...])`,
//! sets default tool properties with `.tool_config(ToolConfig::default()...)`,
//! and chooses the failure policy with `.tool_failure_policy(...)`. Tool
//! config durations use a positive integer with `ms`, `s`, `m`, or `h`
//! (for example `"250ms"`, `"5s"`, `"2m"`, `"1h"`); sizes use a positive
//! integer with `B`, `KiB`, or `MiB` (for example `"512B"`, `"8KiB"`,
//! `"2MiB"`), case-sensitive in both cases. Tool
//! implementations are constructed in Rust and registered explicitly with
//! `.activity_tool(...)` or `.workflow_tool(...)`. Their metadata, schema, and
//! workflow projection are validated once during `build`; duplicate names and
//! conflicting majors fail there, and the constructed instances stay private
//! to the worker. Names are deduplicated in first order and canonical
//! validation runs in `build`, along with validation of agent and skill
//! declarations and tool defaults.
//!
//! Tool properties resolve independently through tool → agent → platform →
//! default (`timeout = "5s"`, `retries = 3`, `total_timeout = timeout ×
//! attempts`, `heartbeat = min(30 s, 80 % timeout)`, `max_output = "8KiB"`);
//! each level overrides only the properties it declares and resolved tools
//! validate heartbeat and total timeout bounds. The failure policy does
//! not cascade by property: an agent either inherits the platform policy or
//! replaces it completely, and the default when neither declares one is
//! `continue`. See [`crate::tools`] for the complete authoring and
//! configuration guide.
//!
//! ## Worker startup
//!
//! Building a [`super::Worker`] resolves each agent's model and creates its
//! provider client. A credential that is missing or invalid therefore fails
//! when the worker is built, not when a workflow starts. This is intentional:
//! a deployment misconfiguration is visible during startup instead of on the
//! first completion attempt.

use std::{borrow::Cow, collections::HashMap, fs, path::Path, sync::Arc};

use derive_builder::Builder;
use temporalio_sdk::WorkerOptions;

use crate::{
  ToolConfig, ToolFailurePolicy,
  agent::activities::preamble::PreambleActivities,
  identity::AgentId,
  memory::session::LogStorage,
  stream::{
    EmitActivities, MessageSink, RetryPolicy, RetryWindow, StreamConfig,
    StreamRuntime, retry::ResolvedStreamConfig,
  },
  tools::{
    ActivityTool, WorkflowTool,
    catalog::{
      CatalogError, ToolCatalog, ToolSnapshot, platform_declarations,
      validate_tool_settings_for,
    },
    declaration::{normalize_declared_names, validate_declared_names},
    registry::{ToolRegistry, activity_pending, workflow_pending},
    workflow_runtime::WorkflowToolDispatch,
  },
};

use super::{
  activities::{llm::LlmActivities, tools::ToolsActivities},
  config::{Defaults, Generation, Model, Provider, Transport},
  connect,
  error::{PlatformError, WorkflowError},
  resolve::ResolvedModel,
  runtime::AgentRuntime,
  runtime_config::AgentRuntimeConfig,
  workflow::AgentLoop,
};

/// The only schema version this build reads.
const SCHEMA_VERSION: u64 = 1;

/// Largest accepted retry count.
const MAX_RETRIES: u32 = 10;

/// Inclusive bounds for a sampling temperature.
const TEMPERATURE_RANGE: std::ops::RangeInclusive<f64> = 0.0..=2.0;

/// Inclusive bounds for nucleus sampling.
const TOP_P_RANGE: std::ops::RangeInclusive<f64> = 0.0..=1.0;

/// Resolved output-channel configuration exposed by an [`AgentPlatform`].
///
/// The view owns a clone of the shared sink and the validated stream policy.
/// It exposes no transport types; every message still carries only the
/// execution's `agent_id` and `session_id`.
#[derive(Clone)]
pub struct PlatformStream {
  sink: Arc<dyn MessageSink>,
  config: ResolvedStreamConfig,
}

impl std::fmt::Debug for PlatformStream {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("PlatformStream")
      .field("sink", &"Arc<dyn MessageSink>")
      .field("config", &self.config)
      .finish()
  }
}

impl PlatformStream {
  /// Returns the shared message sink referenced by the platform.
  pub fn sink(&self) -> &Arc<dyn MessageSink> {
    &self.sink
  }

  /// Returns the platform's configured default retry window.
  pub const fn window(&self) -> RetryWindow {
    self.config.window()
  }

  /// Returns the configured retry window for one message kind.
  pub fn window_for(&self, kind: &str) -> RetryWindow {
    self.config.window_for(kind)
  }

  /// Returns the validated retry policy shared by the platform.
  pub const fn policy(&self) -> &RetryPolicy {
    self.config.policy()
  }

  /// Builds the shared channel runtime injected into emitting activities.
  pub(crate) fn runtime(&self) -> StreamRuntime {
    StreamRuntime::new(Arc::clone(&self.sink), self.config.clone())
  }
}

/// Configuration to run agents at runtime.
#[derive(Builder, Clone)]
#[builder(
  pattern = "owned",
  build_fn(name = "build_inner", private),
  derive(Clone)
)]
pub struct AgentPlatform {
  /// Configured providers.
  #[builder(default, setter(name = "provider_values"))]
  providers: Vec<Provider>,
  /// HTTP settings shared by every provider.
  #[builder(default, setter(strip_option))]
  transport: Option<Transport>,
  /// Configured models.
  #[builder(default, setter(name = "model_values"))]
  models: Vec<Model>,
  /// Platform defaults.
  #[builder(default)]
  defaults: Defaults,
  /// Configured agents.
  #[builder(default, setter(name = "agent_values"))]
  agents: Vec<crate::agent::Agent>,
  /// Runtime configuration for the Temporal agent loop.
  #[builder(default)]
  runtime: AgentRuntimeConfig,
  /// Names of tools declared directly on the platform.
  #[builder(default, setter(name = "tools_values"))]
  tools: Vec<String>,
  /// Defaults applied to tool properties not set by tool or agent.
  #[builder(default, setter(name = "tool_config_values"))]
  tool_config: Option<ToolConfig>,
  /// Failure policy applied when an agent does not override it.
  #[builder(default, setter(name = "tool_failure_policy_values"))]
  tool_failure_policy: Option<ToolFailurePolicy>,
  /// Shared message sink for this platform.
  #[builder(default, setter(name = "message_sink_values"))]
  message_sink: Option<Arc<dyn MessageSink>>,
  /// Stream retry configuration overrides.
  #[builder(default, setter(name = "stream_config_values"))]
  stream_config: Option<StreamConfig>,
  /// Resolved stream configuration cached after build validation.
  #[builder(default, setter(custom))]
  resolved_stream: ResolvedStreamConfig,
  /// Worker-local tool descriptors and constructed instances.
  #[builder(default, setter(custom))]
  tool_registry: ToolRegistry,
  /// Required active log storage backend.
  log_storage: Arc<dyn LogStorage>,
}

impl std::fmt::Debug for AgentPlatform {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("AgentPlatform")
      .field("providers", &self.providers)
      .field("transport", &self.transport)
      .field("models", &self.models)
      .field("defaults", &self.defaults)
      .field("agents", &self.agents)
      .field("runtime", &self.runtime)
      .field("tools", &self.tools)
      .field("tool_config", &self.tool_config)
      .field("tool_failure_policy", &self.tool_failure_policy)
      .field(
        "message_sink",
        &self.message_sink.as_ref().map(|_| "Arc<dyn MessageSink>"),
      )
      .field("stream_config", &self.stream_config)
      .field("resolved_stream", &self.resolved_stream)
      .field("tool_registry", &self.tool_registry)
      .field("log_storage", &"Arc<dyn LogStorage>")
      .finish()
  }
}

impl std::fmt::Debug for AgentPlatformBuilder {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("AgentPlatformBuilder")
      .field("providers", &self.providers)
      .field("transport", &self.transport)
      .field("models", &self.models)
      .field("defaults", &self.defaults)
      .field("agents", &self.agents)
      .field("runtime", &self.runtime)
      .field("tools", &self.tools)
      .field("tool_config", &self.tool_config)
      .field("tool_failure_policy", &self.tool_failure_policy)
      .field(
        "message_sink",
        &self.message_sink.as_ref().map(|_| "Arc<dyn MessageSink>"),
      )
      .field("stream_config", &self.stream_config)
      .field("resolved_stream", &self.resolved_stream)
      .field("tool_registry", &self.tool_registry)
      .field("log_storage", &"Arc<dyn LogStorage>")
      .finish()
  }
}

impl AgentPlatformBuilder {
  /// Creates a builder with the required log storage backend.
  #[must_use]
  pub fn new(log_storage: Arc<dyn LogStorage>) -> Self {
    Self::default().log_storage(log_storage)
  }

  /// Adds or replaces providers by name.
  ///
  /// Providers with new names are appended. When a name already exists, the
  /// incoming provider replaces the existing provider completely.
  #[must_use]
  pub fn providers(
    mut self,
    providers: impl IntoIterator<Item = Provider>,
  ) -> Self {
    let configured = self.providers.get_or_insert_with(Vec::new);
    for provider in providers {
      upsert_by(configured, provider, |item| item.name());
    }
    self
  }

  /// Adds or replaces models by identifier.
  ///
  /// Models with new identifiers are appended. When an identifier already
  /// exists, the incoming model replaces the existing model completely.
  #[must_use]
  pub fn models(mut self, models: impl IntoIterator<Item = Model>) -> Self {
    let configured = self.models.get_or_insert_with(Vec::new);
    for model in models {
      upsert_by(configured, model, |item| item.id());
    }
    self
  }

  /// Loads provider, transport, model, and default settings from a JSON file.
  ///
  /// The root object requires `schema_version: 1` and may contain
  /// `providers`, `transport`, `models`, and `defaults`. Unknown sections
  /// are rejected rather than ignored, so a typo cannot silently produce a
  /// default. Provider and model collections are objects whose keys must
  /// match each entry's `name` and `id`. This creates a fresh builder; use
  /// its methods to add agents or override loaded values.
  ///
  /// Entries are keyed for replacement by that same `name` or `id`.
  /// Replacing an existing key replaces the complete value, not just the
  /// fields present in a later source.
  ///
  /// # Errors
  ///
  /// Returns an error when the file cannot be opened or parsed, when a
  /// section or map key is unknown, or when `schema_version` is missing or
  /// unsupported.
  pub fn from_file(path: impl AsRef<Path>) -> Result<Self, PlatformError> {
    let path = path.as_ref();
    let content =
      fs::read_to_string(path).map_err(|source| PlatformError::Io {
        path: path.to_string_lossy().to_string(),
        source,
      })?;
    let value: serde_json::Value =
      serde_json::from_str(&content).map_err(|source| PlatformError::Json {
        path: path.to_string_lossy().to_string(),
        source,
      })?;

    let mut builder = Self::default();
    builder.merge_json_value(value)?;
    Ok(builder)
  }

  /// Loads configuration from the file named by `CARISA_CONFIG_PATH`.
  ///
  /// The environment carries where the configuration lives and, through
  /// [`Secret::Env`](crate::agent::Secret::Env), where credentials live;
  /// everything else is in the file.
  ///
  /// # Errors
  ///
  /// [`PlatformError::MissingEnv`] when `CARISA_CONFIG_PATH` is not set, and
  /// any error [`Self::from_file`] reports.
  pub fn from_env_path() -> Result<Self, PlatformError> {
    let variable = "CARISA_CONFIG_PATH";
    let path =
      std::env::var(variable).map_err(|_| PlatformError::MissingEnv {
        variable: variable.to_owned(),
      })?;
    Self::from_file(path)
  }

  /// Sets the runtime configuration for the Temporal agent loop.
  #[must_use]
  pub fn runtime_config(mut self, runtime: AgentRuntimeConfig) -> Self {
    self.runtime = Some(runtime);
    self
  }

  /// Sets the shared message sink used by this platform.
  ///
  /// The same `Arc` can be configured on several platforms; each message still
  /// carries only the emitting execution's `agent_id` and `session_id`. When no
  /// sink is configured the platform uses a shared no-op sink that accepts and
  /// discards emissions without error. Agents cannot override the sink.
  #[must_use]
  pub fn message_sink(mut self, sink: Arc<dyn MessageSink>) -> Self {
    self.message_sink = Some(Some(sink));
    self
  }

  /// Sets the platform stream retry configuration.
  ///
  /// The value replaces the stream defaults and any `stream` section loaded
  /// from JSON. Windows, backoff, and per-kind windows are validated when the
  /// platform is built, reporting stable `stream.*` paths on failure.
  /// Defaults are a `30 s` window, `100 ms` initial wait, `2.0` factor, and
  /// `10 s` maximum wait; the configured window is always bounded by the
  /// activity deadline and derived margin at emission time. See the emitter
  /// guide on [`crate::stream::Emitter`] for the effective window and error
  /// contract.
  #[must_use]
  pub fn stream_config(mut self, config: StreamConfig) -> Self {
    self.stream_config = Some(Some(config));
    self
  }

  /// Sets the default model identifier.
  #[must_use]
  pub fn default_model(mut self, id: impl Into<String>) -> Self {
    self.defaults =
      Some(self.defaults.take().unwrap_or_default().with_model(id));
    self
  }

  /// Declares tool names available at platform level.
  ///
  /// Names are deduplicated in first order and validated when the platform
  /// is built. Platform declarations are always enabled.
  #[must_use]
  pub fn tools(
    mut self,
    tools: impl IntoIterator<Item = impl Into<String>>,
  ) -> Self {
    self.tools = Some(normalize_declared_names(tools));
    self
  }

  /// Sets default tool properties for this platform.
  ///
  /// The configuration only overrides the properties it declares; unset
  /// ones continue down the cascade or fall back to the built-in defaults.
  /// The value is validated when the platform is built.
  #[must_use]
  pub fn tool_config(mut self, config: ToolConfig) -> Self {
    self.tool_config = Some(Some(config));
    self
  }

  /// Sets the platform failure policy for tool calls.
  ///
  /// An agent may override it completely for its own tools.
  #[must_use]
  pub const fn tool_failure_policy(
    mut self,
    policy: ToolFailurePolicy,
  ) -> Self {
    self.tool_failure_policy = Some(Some(policy));
    self
  }

  /// Registers one constructed activity tool implementation.
  ///
  /// The implementation is validated and built once when the platform is
  /// built. Registering two implementations with the same canonical name, or
  /// two majors under the same name, fails at that point.
  #[must_use]
  pub fn activity_tool<T: ActivityTool>(mut self, tool: T) -> Self {
    self
      .tool_registry
      .get_or_insert_with(ToolRegistry::default)
      .push_pending(activity_pending(tool));
    self
  }

  /// Registers one constructed workflow tool implementation.
  ///
  /// Workflow tools use the same single name/major registration rule as
  /// activity tools. Their descriptor and bounded projection are derived from
  /// the declared view type when the platform is built.
  #[must_use]
  pub fn workflow_tool<T: WorkflowTool>(mut self, tool: T) -> Self {
    self
      .tool_registry
      .get_or_insert_with(ToolRegistry::default)
      .push_pending(workflow_pending(tool));
    self
  }

  /// Appends one agent to the platform.
  #[must_use]
  pub fn agent(mut self, agent: crate::agent::Agent) -> Self {
    self.agents.get_or_insert_with(Vec::new).push(agent);
    self
  }

  /// Appends multiple agents to the platform.
  #[must_use]
  pub fn agents(
    mut self,
    agents: impl IntoIterator<Item = crate::agent::Agent>,
  ) -> Self {
    self.agents.get_or_insert_with(Vec::new).extend(agents);
    self
  }

  /// Builds and validates the resolved platform.
  ///
  /// # Errors
  ///
  /// Returns an error when required data is missing or a reference points
  /// to a missing target.
  pub fn build(self) -> Result<AgentPlatform, PlatformError> {
    let mut platform = self
      .build_inner()
      .map_err(|error| PlatformError::invalid("platform", error.to_string()))?;
    platform
      .tool_registry
      .finalize()
      .map_err(|error| PlatformError::invalid("tools", error.to_string()))?;
    platform.validate()?;
    platform.resolved_stream = platform.resolve_stream_config()?;
    Ok(platform)
  }

  fn merge_json_value(
    &mut self,
    value: serde_json::Value,
  ) -> Result<(), PlatformError> {
    let serde_json::Value::Object(mut sections) = value else {
      return Err(PlatformError::invalid(
        "$",
        "the configuration root must be an object",
      ));
    };

    let version = sections.remove("schema_version").ok_or_else(|| {
      PlatformError::invalid("schema_version", "is required and must be 1")
    })?;
    let version = version.as_u64().ok_or_else(|| {
      PlatformError::invalid("schema_version", "must be a positive integer")
    })?;
    if version != SCHEMA_VERSION {
      return Err(PlatformError::SchemaVersion { version });
    }

    for (section, value) in sections {
      match section.as_str() {
        "providers" => self.merge_providers(value)?,
        "transport" => {
          self.transport =
            Some(Some(serde_json::from_value::<Transport>(value).map_err(
              |source| PlatformError::Json {
                path: "transport".to_owned(),
                source,
              },
            )?));
        }
        "models" => self.merge_models(value)?,
        "defaults" => {
          self.defaults =
            Some(serde_json::from_value::<Defaults>(value).map_err(
              |source| PlatformError::Json {
                path: "defaults".to_owned(),
                source,
              },
            )?);
        }
        "agent_runtime" => {
          self.runtime =
            Some(serde_json::from_value::<AgentRuntimeConfig>(value).map_err(
              |source| PlatformError::Json {
                path: "agent_runtime".to_owned(),
                source,
              },
            )?);
        }
        "stream" => {
          self.stream_config = Some(Some(
            serde_json::from_value::<StreamConfig>(value).map_err(
              |source| PlatformError::Json {
                path: "stream".to_owned(),
                source,
              },
            )?,
          ));
        }
        unknown => {
          return Err(PlatformError::invalid(
            unknown,
            "unknown configuration section",
          ));
        }
      }
    }

    Ok(())
  }

  /// Merges the `providers` section, rejecting keys that do not match the
  /// provider's `name` and kinds this build cannot configure.
  fn merge_providers(
    &mut self,
    value: serde_json::Value,
  ) -> Result<(), PlatformError> {
    let serde_json::Value::Object(entries) = value else {
      return Err(PlatformError::invalid("providers", "must be an object"));
    };

    for (key, entry) in entries {
      let path = format!("providers.{key}");
      if let Some(kind) = entry.get("kind").and_then(serde_json::Value::as_str)
      {
        connect::resolve_provider_kind(&format!("{path}.kind"), kind)?;
      }
      let provider =
        serde_json::from_value::<Provider>(entry).map_err(|source| {
          PlatformError::Json {
            path: path.clone(),
            source,
          }
        })?;
      if provider.name() != key {
        return Err(PlatformError::invalid(
          path,
          "map key must match the provider's `name`",
        ));
      }
      upsert_by(
        self.providers.get_or_insert_with(Vec::new),
        provider,
        |item| item.name(),
      );
    }

    Ok(())
  }

  /// Merges the `models` section, rejecting keys that do not match the
  /// model's `id`.
  fn merge_models(
    &mut self,
    value: serde_json::Value,
  ) -> Result<(), PlatformError> {
    let serde_json::Value::Object(entries) = value else {
      return Err(PlatformError::invalid("models", "must be an object"));
    };

    for (key, entry) in entries {
      let path = format!("models.{key}");
      let model = serde_json::from_value::<Model>(entry).map_err(|source| {
        PlatformError::Json {
          path: path.clone(),
          source,
        }
      })?;
      if model.id() != key {
        return Err(PlatformError::invalid(
          path,
          "map key must match the model's `id`",
        ));
      }
      upsert_by(self.models.get_or_insert_with(Vec::new), model, |item| {
        item.id()
      });
    }

    Ok(())
  }
}

impl AgentPlatform {
  /// Creates a platform from resolved configuration values.
  pub fn new(
    providers: Vec<Provider>,
    transport: Option<Transport>,
    models: Vec<Model>,
    defaults: Defaults,
    agents: Vec<crate::agent::Agent>,
    log_storage: Arc<dyn LogStorage>,
  ) -> Self {
    Self {
      providers,
      transport,
      models,
      defaults,
      agents,
      runtime: AgentRuntimeConfig::default(),
      tools: Vec::new(),
      tool_config: None,
      tool_failure_policy: None,
      message_sink: None,
      stream_config: None,
      resolved_stream: ResolvedStreamConfig::default(),
      tool_registry: ToolRegistry::new(),
      log_storage,
    }
  }

  /// Returns the configured providers.
  pub fn providers(&self) -> &[Provider] {
    &self.providers
  }

  /// Returns the HTTP settings shared by every provider.
  pub const fn transport(&self) -> Option<&Transport> {
    self.transport.as_ref()
  }

  /// Returns the configured models.
  pub fn models(&self) -> &[Model] {
    &self.models
  }

  /// Returns the platform defaults.
  pub const fn defaults(&self) -> &Defaults {
    &self.defaults
  }

  /// Returns the configured agents.
  pub fn agents(&self) -> &[crate::Agent] {
    &self.agents
  }

  /// Returns the runtime configuration for the Temporal agent loop.
  pub const fn runtime_config(&self) -> &AgentRuntimeConfig {
    &self.runtime
  }

  /// Returns the names of tools declared directly on the platform.
  pub fn tools(&self) -> &[String] {
    &self.tools
  }

  /// Returns the platform-level tool defaults, when configured.
  pub const fn tool_config(&self) -> Option<&ToolConfig> {
    self.tool_config.as_ref()
  }

  /// Returns the platform failure policy, when configured.
  pub const fn tool_failure_policy(&self) -> Option<ToolFailurePolicy> {
    self.tool_failure_policy
  }

  /// Returns the resolved output-channel configuration for this platform.
  ///
  /// The result references the shared sink and the validated stream policy
  /// without exposing any concrete transport type. A platform without a
  /// configured sink returns the shared no-op sink.
  pub fn stream(&self) -> PlatformStream {
    PlatformStream {
      sink: self
        .message_sink
        .clone()
        .unwrap_or_else(crate::stream::noop_sink),
      config: self.resolved_stream.clone(),
    }
  }

  /// Returns the largest configured stream window used for publish validation.
  pub(crate) fn max_stream_window(&self) -> RetryWindow {
    self.resolved_stream.max_window()
  }

  /// Returns the configured stream snapshot recorded in workflow input.
  pub(crate) fn stream_config_snapshot(&self) -> StreamConfig {
    self.stream_config.clone().unwrap_or_default()
  }

  /// Resolves and validates the configured stream section with its paths.
  fn resolve_stream_config(
    &self,
  ) -> Result<ResolvedStreamConfig, PlatformError> {
    self.stream_config.as_ref().map_or_else(
      || Ok(ResolvedStreamConfig::default()),
      |config| {
        ResolvedStreamConfig::from_config(config).map_err(|error| {
          PlatformError::invalid(
            format!("stream.{}", error.field),
            error.message,
          )
        })
      },
    )
  }

  /// Builds the immutable tool snapshot for one agent.
  pub(super) fn tool_snapshot_for(
    &self,
    agent: &crate::agent::Agent,
  ) -> Result<ToolSnapshot, PlatformError> {
    let catalog = ToolCatalog::resolve(
      &self.tool_registry,
      &self.tools,
      self.tool_config.as_ref(),
      self.tool_failure_policy,
      agent,
    )
    .map_err(catalog_error)?;
    let snapshot = catalog.into_snapshot();
    snapshot
      .verify_against(&self.tool_registry)
      .map_err(|error| PlatformError::invalid("tools", error.to_string()))?;
    Ok(snapshot)
  }

  /// Borrows the shared log storage for the client-side result layer.
  pub(super) const fn log_storage(&self) -> &Arc<dyn LogStorage> {
    &self.log_storage
  }

  /// Builds worker options for the platform's task queue and dependencies.
  ///
  /// The worker reconstructs one agent runtime per configured agent, including
  /// its provider client: a credential that is missing or invalid fails here,
  /// when the worker is built, not when a workflow starts.
  ///
  /// # Errors
  ///
  /// [`WorkflowError::Platform`] when the runtime configuration is invalid or
  /// an agent runtime cannot be built and [`WorkflowError::Registration`] when
  /// the workflow cannot be registered.
  pub(crate) fn worker_options(&self) -> Result<WorkerOptions, WorkflowError> {
    let resolved_stream = self.resolve_stream_config()?;
    self.runtime.validate(resolved_stream.max_window())?;

    let runtimes = Arc::new(self.agent_runtimes()?);
    let registry = Arc::new(self.tool_registry.clone());
    let workflow_dispatch =
      WorkflowToolDispatch::from_registry(registry.as_ref());
    let stream_runtime = self.stream().runtime();
    let publish = crate::agent::runtime_config::resolve_publish(
      self.runtime.activities().publish(),
      resolved_stream.max_window(),
      self.runtime.activities().default_retry(),
    )?;
    let emit = EmitActivities::new(
      stream_runtime.clone(),
      std::time::Duration::from_millis(publish.start_to_close_timeout_ms),
    );
    let preamble = PreambleActivities::new(
      Arc::clone(&self.log_storage),
      Arc::clone(&runtimes),
    );
    let tools = ToolsActivities::new(
      Arc::clone(&self.log_storage),
      Arc::clone(&registry),
      stream_runtime.clone(),
    );
    let llm = LlmActivities::new(
      Arc::clone(&self.log_storage),
      runtimes,
      registry,
      stream_runtime,
      std::time::Duration::from_millis(
        self
          .runtime
          .activities()
          .llm()
          .schedule()
          .start_to_close_timeout_ms(),
      ),
    );
    let worker_options =
      WorkerOptions::new(self.runtime.worker().task_queue().to_owned())
        .max_cached_workflows(self.runtime.worker().max_cached_workflows())
        .register_workflow_with_factory::<AgentLoop, _>(move || {
          AgentLoop::with_dispatch(workflow_dispatch.clone())
        })?
        .register_activities(preamble)
        .register_activities(tools)
        .register_activities(llm)
        .register_activities(emit)
        .build();

    Ok(worker_options)
  }

  /// Builds the worker-local registry of agent runtimes.
  ///
  /// Each runtime owns the completion model resolved for its agent, so the
  /// platform model catalog is read once at worker startup.
  fn agent_runtimes(
    &self,
  ) -> Result<HashMap<AgentId, Arc<AgentRuntime>>, PlatformError> {
    self
      .agents
      .iter()
      .map(|agent| {
        let resolved = self.resolve(agent)?;
        let model = connect::completion_model(&resolved, self.transport())?;
        let runtime =
          AgentRuntime::new(agent, model, resolved.generation().clone());
        Ok((agent.id().to_owned(), Arc::new(runtime)))
      })
      .collect()
  }

  /// Validates the platform without building a client.
  ///
  /// Providers must exist and be configurable by this build; each one must
  /// carry a credential exactly when its selection requires one. Models must
  /// point at a configured provider, and every agent must resolve through
  /// [`Self::resolve`], so precedence is checked at startup rather than on
  /// the first call. Resolved models the catalog knows are checked against
  /// it; models it does not know are accepted as local or gateway-specific.
  ///
  /// # Errors
  ///
  /// [`PlatformError::Invalid`] at the offending path, or
  /// [`PlatformError::SchemaVersion`] for an unsupported schema.
  pub(crate) fn validate(&self) -> Result<(), PlatformError> {
    let resolved_stream = self.resolve_stream_config()?;
    self.runtime.validate(resolved_stream.max_window())?;

    if self.providers.is_empty() {
      return Err(PlatformError::invalid(
        "providers",
        "at least one provider is required",
      ));
    }

    if self.models.is_empty() {
      return Err(PlatformError::invalid(
        "models",
        "at least one model is required",
      ));
    }

    if let Some(transport) = &self.transport {
      validate_transport(transport)?;
    }

    self.validate_tool_first_level()?;

    if self
      .transport
      .as_ref()
      .is_some_and(|transport| transport.identity().is_some())
      && !self
        .providers
        .iter()
        .all(|provider| connect::speaks_openai(provider.kind()))
    {
      return Err(PlatformError::invalid(
        "transport.identity",
        "caller identity requires every provider to speak the OpenAI format",
      ));
    }

    for provider in &self.providers {
      validate_provider(provider)?;
    }

    for model in &self.models {
      let Some(provider) = self
        .providers
        .iter()
        .find(|provider| provider.name() == model.provider())
      else {
        return Err(PlatformError::invalid(
          format!("models.{}.provider", model.id()),
          "referenced provider does not exist",
        ));
      };
      validate_generation(
        &format!("models.{}", model.id()),
        model.generation(),
      )?;
      let resolved =
        ResolvedModel::new(provider, model, Cow::Borrowed(model.generation()));
      connect::validate_against_catalog(&resolved)?;
    }

    if let Some(model_id) = self.defaults.model()
      && !self.models.iter().any(|model| model.id() == model_id)
    {
      return Err(PlatformError::invalid(
        "defaults.model",
        "default model does not exist",
      ));
    }

    for (idx, agent) in self.agents.iter().enumerate() {
      let id_path = format!("agents[{idx}].id");
      if agent.id().trim().is_empty() {
        return Err(PlatformError::invalid(id_path, "must not be empty"));
      }
      if self
        .agents
        .iter()
        .take(idx)
        .any(|other| other.id() == agent.id())
      {
        return Err(PlatformError::invalid(
          id_path,
          format!("duplicate agent id `{}`", agent.id()),
        ));
      }
      let resolved =
        self.resolve_at(agent, &format!("agents[{idx}].model.id"))?;
      validate_generation(
        &format!("agents[{idx}].model.generation"),
        resolved.generation(),
      )?;
      if agent.max_turns() == Some(0) {
        return Err(PlatformError::invalid(
          format!("agents[{idx}].max_turns"),
          "must be greater than zero",
        ));
      }
      validate_agent_tools(idx, agent)?;
      connect::validate_against_catalog(&resolved)?;
    }

    self.validate_tool_declarations()?;
    self.validate_platform_tool_settings()?;
    for agent in &self.agents {
      self.tool_snapshot_for(agent)?;
    }
    Ok(())
  }

  /// Validates platform-level resolved tool settings even without agents.
  fn validate_platform_tool_settings(&self) -> Result<(), PlatformError> {
    for name in &self.tools {
      let Some(registered) = self.tool_registry.get(name) else {
        continue;
      };
      validate_tool_settings_for(
        name,
        registered.descriptor().metadata(),
        None,
        self.tool_config.as_ref(),
      )
      .map_err(catalog_error)?;
    }
    Ok(())
  }

  /// Validates platform-level tool declarations and defaults.
  fn validate_tool_first_level(&self) -> Result<(), PlatformError> {
    validate_declared_names(&self.tools)
      .map_err(|error| PlatformError::invalid("tools", error.to_string()))?;
    if let Some(config) = &self.tool_config {
      config.validate().map_err(|error| {
        PlatformError::invalid("tool_config", error.to_string())
      })?;
    }
    Ok(())
  }

  /// Resolves every platform, agent, and skill declaration against the
  /// compiled registry, rejecting missing implementations before any run.
  fn validate_tool_declarations(&self) -> Result<(), PlatformError> {
    let declarations = platform_declarations(&self.tools, &self.agents)
      .map_err(|error| PlatformError::invalid("tools", error.to_string()))?;
    for declaration in declarations {
      if self
        .tool_registry
        .get(declaration.name().as_str())
        .is_none()
      {
        return Err(PlatformError::invalid(
          "tools",
          format!(
            "tool `{}` declared at {} is not registered",
            declaration.name(),
            declaration.origin()
          ),
        ));
      }
    }
    Ok(())
  }
}

/// Validates one agent's tool declarations, defaults, and skill declarations.
fn validate_agent_tools(
  idx: usize,
  agent: &crate::agent::Agent,
) -> Result<(), PlatformError> {
  validate_declared_names(agent.tools()).map_err(|error| {
    PlatformError::invalid(format!("agents[{idx}].tools"), error.to_string())
  })?;
  if let Some(config) = agent.tool_config() {
    config.validate().map_err(|error| {
      PlatformError::invalid(
        format!("agents[{idx}].tool_config"),
        error.to_string(),
      )
    })?;
  }
  validate_skill_tools(
    idx,
    "domain_skills",
    agent.domain_skills().iter().map(crate::DomainSkill::tools),
  )?;
  validate_skill_tools(
    idx,
    "platform_skills",
    agent
      .platform_skills()
      .iter()
      .map(crate::PlatformSkill::tools),
  )
}

fn validate_skill_tools<'a>(
  idx: usize,
  section: &str,
  skills: impl IntoIterator<Item = &'a [String]>,
) -> Result<(), PlatformError> {
  for (skill_idx, tools) in skills.into_iter().enumerate() {
    validate_declared_names(tools).map_err(|error| {
      PlatformError::invalid(
        format!("agents[{idx}].{section}[{skill_idx}].tools"),
        error.to_string(),
      )
    })?;
  }
  Ok(())
}

/// Validates the shared transport settings.
fn validate_transport(transport: &Transport) -> Result<(), PlatformError> {
  validate_timeout("transport.timeout_ms", transport.timeout_ms())?;
  validate_timeout(
    "transport.connect_timeout_ms",
    transport.connect_timeout_ms(),
  )?;
  connect::validate_headers(
    "transport.default_headers",
    transport.default_headers(),
  )?;
  Ok(())
}

/// Validates one provider's identity, credential, retries, and headers.
fn validate_provider(provider: &Provider) -> Result<(), PlatformError> {
  let path = format!("providers.{}", provider.name());

  if !provider.kind().is_registered() {
    return Err(PlatformError::invalid(
      format!("{path}.kind"),
      format!("`{}` is not configurable by this build", provider.kind()),
    ));
  }

  if provider.kind().requires_credential() && provider.api_key().is_none() {
    return Err(PlatformError::invalid(
      format!("{path}.api_key"),
      format!("`{}` requires a credential", provider.kind()),
    ));
  }

  if provider.retries().max_retries() > MAX_RETRIES {
    return Err(PlatformError::invalid(
      format!("{path}.retries.max_retries"),
      format!("must be at most {MAX_RETRIES}"),
    ));
  }

  if provider.retries().backoff_ms() == 0 {
    return Err(PlatformError::invalid(
      format!("{path}.retries.backoff_ms"),
      "must be greater than zero",
    ));
  }

  connect::validate_headers(&format!("{path}.headers"), provider.headers())?;
  Ok(())
}

/// Validates a timeout that must be positive when set.
fn validate_timeout(
  path: &str,
  value: Option<u64>,
) -> Result<(), PlatformError> {
  match value {
    Some(0) => Err(PlatformError::invalid(path, "must be greater than zero")),
    _ => Ok(()),
  }
}

/// Validates sampling bounds for a generation block.
fn validate_generation(
  path: &str,
  generation: &Generation,
) -> Result<(), PlatformError> {
  if let Some(temperature) = generation.temperature()
    && !TEMPERATURE_RANGE.contains(&temperature)
  {
    return Err(PlatformError::invalid(
      format!("{path}.temperature"),
      "must be within 0.0..=2.0",
    ));
  }

  if let Some(top_p) = generation.top_p()
    && !TOP_P_RANGE.contains(&top_p)
  {
    return Err(PlatformError::invalid(
      format!("{path}.top_p"),
      "must be within 0.0..=1.0",
    ));
  }

  Ok(())
}

/// Maps catalog errors to platform errors with stable setting paths.
fn catalog_error(error: CatalogError) -> PlatformError {
  match error {
    CatalogError::InvalidSetting { path, message } => {
      PlatformError::invalid(path, message)
    }
    other => PlatformError::invalid("tools", other.to_string()),
  }
}

fn upsert_by<T>(items: &mut Vec<T>, item: T, key: impl Fn(&T) -> &str) {
  if let Some(current) =
    items.iter_mut().find(|current| key(current) == key(&item))
  {
    *current = item;
  } else {
    items.push(item);
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{
    agent::{
      ProviderId, Secret,
      config::{
        CallerIdentity, GenerationBuilder, ModelBuilder, ProviderBuilder,
        Retries, RetriesBuilder, TlsBuilder, TransportBuilder,
      },
      runtime_config::{AgentRuntimeConfigBuilder, WorkerConfigBuilder},
    },
    memory::session::inmemory::InMemoryLogStorage,
  };
  use rstest::rstest;

  fn provider(name: &str) -> Provider {
    provider_of(name, "openai")
  }

  fn provider_of(name: &str, kind: &str) -> Provider {
    ProviderBuilder::default()
      .name(name.to_owned())
      .kind(ProviderId::resolve(kind).expect("kind is registered"))
      .api_key(Secret::Literal("test-api-key".to_owned()))
      .build()
      .expect("provider builder has all required fields")
  }

  fn valid_builder() -> AgentPlatformBuilder {
    AgentPlatformBuilder::default()
      .providers(vec![provider("openai"), provider("backup")])
      .models(vec![Model::new("gpt-4o", "openai")])
      .log_storage(Arc::new(InMemoryLogStorage::new()))
  }

  fn assert_serde_round_trip<T>(value: &T)
  where
    T: serde::Serialize
      + for<'de> serde::Deserialize<'de>
      + PartialEq
      + std::fmt::Debug,
  {
    let serialized = serde_json::to_value(value).expect("value serializes");
    let deserialized =
      serde_json::from_value::<T>(serialized).expect("value deserializes");

    assert_eq!(&deserialized, value);
  }

  fn load_file_config(content: &str) -> AgentPlatformBuilder {
    let path = std::env::temp_dir()
      .join(format!("carisa-platform-{}.json", ulid::Ulid::generate()));
    fs::write(&path, content).expect("temporary config is written");
    let result = AgentPlatformBuilder::from_file(&path);
    fs::remove_file(path).expect("temporary config is removed");

    result.expect("configuration file loads")
  }

  #[test]
  fn builder_accepts_provider_vectors_and_defaults() {
    let platform =
      AgentPlatformBuilder::new(Arc::new(InMemoryLogStorage::new()))
        .providers(vec![provider("openai"), provider("backup")])
        .models(vec![Model::new("gpt-4o", "openai")])
        .default_model("gpt-4o")
        .build()
        .expect("valid default config");

    assert_eq!(platform.providers.len(), 2);
    assert_eq!(
      platform.defaults.model().map(String::as_str),
      Some("gpt-4o")
    );
    assert_eq!(
      platform.providers.first().map(Provider::name),
      Some("openai")
    );
  }

  #[test]
  fn agent_model_identifier_must_exist() {
    let agent = crate::agent::AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Instructions".to_owned())
      .model("missing-model")
      .build()
      .expect("instructions provided");
    let error = valid_builder().agent(agent).build().err();

    assert!(error.is_some_and(|error| {
      error.to_string().contains("agents[0].model.id")
    }));
  }

  #[test]
  fn agent_model_identifier_matches_model_id() {
    let agent = crate::agent::AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Instructions".to_owned())
      .model("model-id")
      .build()
      .expect("instructions provided");
    let platform = AgentPlatform::new(
      vec![provider("openai"), provider("backup")],
      None,
      vec![Model::new("model-id", "openai")],
      Defaults::default(),
      vec![agent],
      Arc::new(InMemoryLogStorage::new()),
    );

    assert!(platform.validate().is_ok());
  }

  #[rstest]
  #[case("Providers are empty.Invalid", "providers")]
  #[case("Models are empty.Invalid", "models")]
  #[case("Transport timeout is zero.Invalid", "transport.timeout_ms")]
  #[case("Temperature is out of range.Invalid", "models.gpt-4o.temperature")]
  #[case("Top p is out of range.Invalid", "models.gpt-4o.top_p")]
  #[case(
    "Retries exceed the maximum.Invalid",
    "providers.openai.retries.max_retries"
  )]
  #[case("Provider header is malformed.Invalid", "providers.openai.headers")]
  #[case("Provider credential is missing.Invalid", "providers.openai.api_key")]
  #[case("Identity with a non-OpenAI provider.Invalid", "transport.identity")]
  #[case("Model provider is unknown.Invalid", "models.gpt-4o.provider")]
  #[case("Default model is unknown.Invalid", "defaults.model")]
  #[case("Agent model is unknown.Invalid", "agents[0].model.id")]
  fn validate_rejects_each_invalid_platform_case(
    #[case] case_id: &str,
    #[case] expected_path: &str,
  ) {
    let mut providers = vec![provider("openai")];
    let mut transport = None;
    let mut models = vec![Model::new("gpt-4o", "openai")];
    let mut defaults = Defaults::default();
    let mut agents = Vec::new();

    match case_id {
      "Providers are empty.Invalid" => providers.clear(),
      "Models are empty.Invalid" => models.clear(),
      "Transport timeout is zero.Invalid" => {
        transport = Some(
          TransportBuilder::default()
            .timeout_ms(0)
            .build()
            .expect("no required fields"),
        );
      }
      "Temperature is out of range.Invalid" => {
        models = vec![model_with(
          GenerationBuilder::default()
            .temperature(2.5)
            .build()
            .expect("no required fields"),
        )];
      }
      "Top p is out of range.Invalid" => {
        models = vec![model_with(
          GenerationBuilder::default()
            .top_p(1.5)
            .build()
            .expect("no required fields"),
        )];
      }
      "Retries exceed the maximum.Invalid" => {
        providers = vec![
          ProviderBuilder::default()
            .name("openai".to_owned())
            .kind(ProviderId::resolve("openai").expect("registered"))
            .api_key(Secret::Literal("test-api-key".to_owned()))
            .retries(
              RetriesBuilder::default()
                .max_retries(11)
                .backoff_ms(10)
                .build()
                .expect("no required fields"),
            )
            .build()
            .expect("provider builder has all required fields"),
        ];
      }
      "Provider header is malformed.Invalid" => {
        providers = vec![
          ProviderBuilder::default()
            .name("openai".to_owned())
            .kind(ProviderId::resolve("openai").expect("registered"))
            .api_key(Secret::Literal("test-api-key".to_owned()))
            .headers(std::collections::HashMap::from([(
              "bad header".to_owned(),
              "value".to_owned(),
            )]))
            .build()
            .expect("provider builder has all required fields"),
        ];
      }
      "Provider credential is missing.Invalid" => {
        providers = vec![
          ProviderBuilder::default()
            .name("openai".to_owned())
            .kind(ProviderId::resolve("openai").expect("registered"))
            .build()
            .expect("provider builder has all required fields"),
        ];
      }
      "Identity with a non-OpenAI provider.Invalid" => {
        providers.push(provider_of("backup", "anthropic"));
        transport = Some(
          TransportBuilder::default()
            .identity(CallerIdentity::new("carisa"))
            .build()
            .expect("no required fields"),
        );
      }
      "Model provider is unknown.Invalid" => {
        *models.first_mut().expect("model exists for this case") =
          Model::new("gpt-4o", "missing");
      }
      "Default model is unknown.Invalid" => {
        defaults = Defaults::default().with_model("missing");
      }
      "Agent model is unknown.Invalid" => {
        agents.push(
          crate::agent::AgentBuilder::default()
            .id("agent".to_owned())
            .instructions("Instructions".to_owned())
            .model("missing")
            .build()
            .expect("instructions provided"),
        );
      }
      _ => unreachable!("all validation cases are listed"),
    }

    let platform = AgentPlatform::new(
      providers,
      transport,
      models,
      defaults,
      agents,
      Arc::new(InMemoryLogStorage::new()),
    );
    let error = platform.validate().expect_err("case is invalid");

    assert!(error.to_string().contains(expected_path));
  }

  /// A `gpt-4o` model definition with `generation`.
  fn model_with(generation: Generation) -> Model {
    ModelBuilder::default()
      .id("gpt-4o".to_owned())
      .provider("openai".to_owned())
      .generation(generation)
      .build()
      .expect("model builder has all required fields")
  }

  #[rstest]
  #[case(
    "File loads all fields.All values preserved",
    r#"{
      "schema_version": 1,
      "providers": {"openai": {
        "name": "openai",
        "kind": "openai",
        "api_key": {"literal": "file-key"},
        "base_url": "https://provider.example",
        "headers": {"x-test": "yes"},
        "retries": {"max_retries": 7, "backoff_ms": 125},
        "tls": {"insecure_skip_verify": true, "ca_file": "/tmp/ca.pem"}
      }},
      "transport": {
        "timeout_ms": 30000,
        "connect_timeout_ms": 5000,
        "proxy": "http://proxy.example:3128",
        "default_headers": {"x-platform": "yes"}
      },
      "models": {"gpt-4o": {
        "id": "gpt-4o",
        "name": "GPT 4o",
        "provider": "openai",
        "generation": {
          "temperature": 0.25,
          "max_tokens": 2048,
          "top_p": 0.9,
          "seed": 7,
          "additional_params": {"reasoning_effort": "high"}
        }
      }},
      "defaults": {"model": "gpt-4o"}
    }"#
  )]
  #[case(
    "File omits optional fields.Defaults applied",
    r#"{
      "schema_version": 1,
      "providers": {"openai": {
        "name": "openai",
        "kind": "openai",
        "api_key": {"literal": "file-key"}
      }},
      "models": {"gpt-4o": {
        "id": "gpt-4o",
        "provider": "openai"
      }}
    }"#
  )]
  fn from_file_deserializes_complete_and_optional_configs(
    #[case] case_id: &str,
    #[case] content: &str,
  ) {
    let builder = load_file_config(content);
    let platform = builder
      .log_storage(Arc::new(InMemoryLogStorage::new()))
      .build()
      .expect("file config builds");
    let loaded_provider = platform.providers.first().expect("provider loaded");
    let loaded_model = platform.models.first().expect("model loaded");

    assert_eq!(platform.providers.len(), 1);
    assert_eq!(platform.models.len(), 1);
    assert!(platform.agents.is_empty(), "agents are builder-only");
    assert_serde_round_trip(loaded_provider);
    assert_serde_round_trip(&platform.transport);
    assert_serde_round_trip(loaded_model);
    assert_serde_round_trip(&platform.defaults);

    if case_id.starts_with("File loads all fields") {
      assert_eq!(
        loaded_provider.kind(),
        &ProviderId::resolve("openai").expect("openai is registered")
      );
      assert_eq!(
        loaded_provider.api_key(),
        Some(&Secret::Literal("file-key".into()))
      );
      assert_eq!(
        loaded_provider.base_url().map(url::Url::as_str),
        Some("https://provider.example/")
      );
      assert_eq!(
        loaded_provider.headers().get("x-test").map(String::as_str),
        Some("yes")
      );
      assert_eq!(loaded_provider.retries().max_retries(), 7);
      assert_eq!(loaded_provider.retries().backoff_ms(), 125);
      assert_eq!(
        loaded_provider.tls(),
        Some(
          &TlsBuilder::default()
            .insecure_skip_verify(true)
            .ca_file("/tmp/ca.pem")
            .build()
            .expect("TLS builder has no required fields")
        )
      );
      let transport = platform.transport.as_ref().expect("transport loaded");
      assert_eq!(transport.timeout_ms(), Some(30_000));
      assert_eq!(transport.connect_timeout_ms(), Some(5_000));
      assert_eq!(
        transport.proxy().map(url::Url::as_str),
        Some("http://proxy.example:3128/")
      );
      assert_eq!(
        transport
          .default_headers()
          .get("x-platform")
          .map(String::as_str),
        Some("yes")
      );
      assert_eq!(loaded_model.name().map(String::as_str), Some("GPT 4o"));
      assert_eq!(loaded_model.generation().temperature(), Some(0.25));
      assert_eq!(loaded_model.generation().max_tokens(), Some(2048));
      assert_eq!(loaded_model.generation().top_p(), Some(0.9));
      assert_eq!(loaded_model.generation().seed(), Some(7));
      assert_eq!(
        loaded_model
          .generation()
          .additional_params()
          .get("reasoning_effort"),
        Some(&serde_json::json!("high"))
      );
      assert_eq!(
        platform.defaults.model().map(String::as_str),
        Some("gpt-4o")
      );
    } else {
      assert_eq!(loaded_provider.retries(), &Retries::default());
      assert!(loaded_provider.base_url().is_none());
      assert!(loaded_provider.headers().is_empty());
      assert!(loaded_provider.tls().is_none());
      assert!(platform.transport.is_none());
      assert!(loaded_model.name().is_none());
      assert_eq!(
        loaded_model.generation(),
        &crate::agent::config::Generation::default()
      );
      assert!(platform.defaults.model().is_none());
    }
  }

  #[test]
  fn builder_values_upsert_file_providers_and_models() {
    let builder = load_file_config(
      r#"{
        "schema_version": 1,
        "providers": {"original": {
          "name": "original",
          "kind": "openai",
          "api_key": {"literal": "file-key"}
        }},
        "models": {"original-model": {
          "id": "original-model",
          "provider": "original"
        }},
        "defaults": {"model": "original-model"}
      }"#,
    );
    let agent = crate::agent::AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Builder agent".to_owned())
      .build()
      .expect("instructions provided");
    let updated_provider = ProviderBuilder::default()
      .name("original".to_owned())
      .kind(ProviderId::resolve("openai").expect("registered"))
      .api_key(Secret::Literal("builder-key".to_owned()))
      .build()
      .expect("provider builder has all required fields");
    let updated_model = ModelBuilder::default()
      .id("original-model".to_owned())
      .provider("original".to_owned())
      .name("Builder model")
      .build()
      .expect("model builder has all required fields");
    let platform = builder
      .providers(vec![provider("replacement"), updated_provider])
      .models(vec![
        Model::new("replacement-model", "replacement"),
        updated_model,
      ])
      .default_model("replacement-model")
      .agent(agent)
      .log_storage(Arc::new(InMemoryLogStorage::new()))
      .build()
      .expect("builder overrides file values");

    assert_eq!(platform.providers.len(), 2);
    assert_eq!(
      platform
        .providers
        .iter()
        .find(|item| item.name() == "replacement")
        .map(Provider::name),
      Some("replacement")
    );
    assert_eq!(
      platform
        .providers
        .iter()
        .find(|item| item.name() == "original")
        .and_then(Provider::api_key),
      Some(&Secret::Literal("builder-key".to_owned()))
    );
    assert_eq!(platform.models.len(), 2);
    assert_eq!(
      platform
        .models
        .iter()
        .find(|item| item.id() == "replacement-model")
        .map(Model::id),
      Some("replacement-model")
    );
    assert_eq!(
      platform
        .models
        .iter()
        .find(|item| item.id() == "original-model")
        .and_then(Model::name)
        .map(String::as_str),
      Some("Builder model")
    );
    assert_eq!(
      platform.defaults.model().map(String::as_str),
      Some("replacement-model")
    );
    assert_eq!(platform.agents.len(), 1);
    assert_eq!(
      platform
        .agents
        .first()
        .map(crate::agent::Agent::instructions),
      Some("Builder agent")
    );
  }

  #[test]
  fn repeated_json_sources_upsert_providers_and_models_by_id() {
    let mut builder = AgentPlatformBuilder::default();
    builder
      .merge_json_value(serde_json::json!({
        "schema_version": 1,
        "providers": {"openai": {
          "name": "openai",
          "kind": "openai",
          "api_key": {"literal": "first-key"}
        }},
        "models": {"model-id": {
          "id": "model-id",
          "provider": "openai"
        }}
      }))
      .expect("first source merges");
    builder
      .merge_json_value(serde_json::json!({
        "schema_version": 1,
        "providers": {"openai": {
          "name": "openai",
          "kind": "openai",
          "api_key": {"literal": "second-key"}
        }},
        "models": {"model-id": {
          "id": "model-id",
          "name": "Replacement",
          "provider": "openai"
        }}
      }))
      .expect("second source merges");

    assert_eq!(builder.providers.as_ref().map(Vec::len), Some(1));
    assert_eq!(
      builder
        .providers
        .as_ref()
        .and_then(|items| items.first())
        .and_then(Provider::api_key),
      Some(&Secret::Literal("second-key".to_owned()))
    );
    assert_eq!(builder.models.as_ref().map(Vec::len), Some(1));
    assert_eq!(
      builder
        .models
        .as_ref()
        .and_then(|items| items.first())
        .and_then(Model::name)
        .map(String::as_str),
      Some("Replacement")
    );
  }

  #[rstest]
  #[case(
    "Provider map key differs from name",
    r#"{"providers": {"alias": {"name": "openai", "kind": "openai",
        "api_key": {"literal": "key"}}}}"#,
    "providers.alias"
  )]
  #[case(
    "Model map key differs from id",
    r#"{"models": {"alias": {"id": "gpt-4o", "provider": "openai"}}}"#,
    "models.alias"
  )]
  #[case("Unknown section", r#"{"providers_typo": {}}"#, "providers_typo")]
  #[case(
    "Unknown provider kind",
    r#"{"providers": {"openai": {"name": "openai", "kind": "nope"}}}"#,
    "providers.openai.kind"
  )]
  #[case(
    "Ambiguous provider kind",
    r#"{"providers": {"minimax": {"name": "minimax", "kind": "minimax"}}}"#,
    "providers.minimax.kind"
  )]
  #[case(
    "Removed openai_compatible kind",
    r#"{"providers": {"gateway": {"name": "gateway",
        "kind": "openai_compatible"}}}"#,
    "providers.gateway.kind"
  )]
  fn json_sources_reject_unknown_keys_and_kinds(
    #[case] case_id: &str,
    #[case] section: &str,
    #[case] expected_path: &str,
  ) {
    assert_ne!(case_id, "");
    let mut root: serde_json::Value =
      serde_json::from_str(section).expect("case is valid JSON");
    root
      .as_object_mut()
      .expect("every case is an object")
      .insert("schema_version".to_owned(), serde_json::json!(1));
    let error = AgentPlatformBuilder::default()
      .merge_json_value(root)
      .expect_err("the source is invalid");

    assert!(
      error.to_string().contains(expected_path),
      "`{case_id}` reported `{error}`, expected `{expected_path}`"
    );
  }

  #[test]
  fn provider_kind_hints_at_the_openai_gateway_composition() {
    let error = AgentPlatformBuilder::default()
      .merge_json_value(serde_json::json!({
        "schema_version": 1,
        "providers": {"gateway": {
          "name": "gateway",
          "kind": "openai_compatible"
        }}
      }))
      .expect_err("the kind was removed");

    assert!(error.to_string().contains("base_url"));
  }

  #[test]
  fn ambiguous_kind_names_the_qualified_alternatives() {
    let error = AgentPlatformBuilder::default()
      .merge_json_value(serde_json::json!({
        "schema_version": 1,
        "providers": {"minimax": {"name": "minimax", "kind": "minimax"}}
      }))
      .expect_err("minimax registers more than one format");

    assert!(error.to_string().contains("minimax/anthropic"));
    assert!(error.to_string().contains("minimax/openai"));
  }

  #[rstest]
  #[case("Missing schema version", "{}")]
  #[case("Unsupported schema version", r#"{"schema_version": 2}"#)]
  #[case("Non-numeric schema version", r#"{"schema_version": "1"}"#)]
  fn schema_version_is_required_and_pinned(
    #[case] case_id: &str,
    #[case] content: &str,
  ) {
    assert_ne!(case_id, "");
    let value: serde_json::Value =
      serde_json::from_str(content).expect("case is valid JSON");

    assert!(
      AgentPlatformBuilder::default()
        .merge_json_value(value)
        .is_err()
    );
  }

  #[test]
  fn from_env_path_loads_the_named_file() {
    let path = std::env::temp_dir()
      .join(format!("carisa-platform-{}.json", ulid::Ulid::generate()));
    fs::write(
      &path,
      r#"{
        "schema_version": 1,
        "providers": {"openai": {
          "name": "openai",
          "kind": "openai",
          "api_key": {"env": "OPENAI_API_KEY"}
        }},
        "models": {"gpt-4o": {"id": "gpt-4o", "provider": "openai"}},
        "defaults": {"model": "gpt-4o"}
      }"#,
    )
    .expect("temporary config is written");

    let output = run_child(Some(path.as_os_str()), "ok");
    let removed = fs::remove_file(&path);

    assert!(
      output.status.success(),
      "child test failed: {}{}",
      String::from_utf8_lossy(&output.stdout),
      String::from_utf8_lossy(&output.stderr)
    );
    removed.expect("temporary config is removed");
  }

  #[test]
  fn from_env_path_requires_the_variable() {
    let output = run_child(None, "missing");

    assert!(
      output.status.success(),
      "child test failed: {}{}",
      String::from_utf8_lossy(&output.stdout),
      String::from_utf8_lossy(&output.stderr)
    );
  }

  /// Runs [`Self::from_env_path_child`] in a fresh process, so the
  /// environment can differ from the test runner's.
  fn run_child(
    path: Option<&std::ffi::OsStr>,
    expectation: &str,
  ) -> std::process::Output {
    let test_binary =
      std::env::current_exe().expect("test binary is available");
    let mut command = std::process::Command::new(test_binary);
    command
      .args([
        "--exact",
        "agent::platform::tests::from_env_path_child",
        "--nocapture",
      ])
      .env("RUST_TEST_THREADS", "1")
      .env("CARISA_TEST_CHILD", "1")
      .env("CARISA_TEST_EXPECT", expectation)
      .env_remove("CARISA_CONFIG_PATH");
    if let Some(path) = path {
      command.env("CARISA_CONFIG_PATH", path);
    }

    command.output().expect("child test process runs")
  }

  #[test]
  fn from_env_path_child() {
    if std::env::var_os("CARISA_TEST_CHILD").is_none() {
      return;
    }

    let expectation = std::env::var("CARISA_TEST_EXPECT")
      .expect("parent provides an expectation");
    match expectation.as_str() {
      "ok" => {
        let platform = AgentPlatformBuilder::from_env_path()
          .expect("the variable names a readable file")
          .log_storage(Arc::new(InMemoryLogStorage::new()))
          .build()
          .expect("the file config builds");
        assert_eq!(platform.providers.len(), 1);
        assert_eq!(
          platform.defaults.model().map(String::as_str),
          Some("gpt-4o")
        );
      }
      "missing" => {
        let error = AgentPlatformBuilder::from_env_path()
          .expect_err("the variable is absent");
        assert!(error.to_string().contains("CARISA_CONFIG_PATH"));
      }
      other => unreachable!("unknown expectation `{other}`"),
    }
  }

  #[test]
  fn platform_requires_at_least_one_provider() {
    let error = AgentPlatformBuilder::default()
      .providers(vec![])
      .models(vec![Model::new("gpt-4o", "openai")])
      .log_storage(Arc::new(InMemoryLogStorage::new()))
      .build()
      .expect_err("an empty provider vector is invalid");

    assert!(error.to_string().contains("providers"));
  }

  #[test]
  fn platform_requires_at_least_one_model() {
    let error = AgentPlatformBuilder::default()
      .providers(vec![provider("openai"), provider("backup")])
      .models(vec![])
      .log_storage(Arc::new(InMemoryLogStorage::new()))
      .build()
      .expect_err("an empty model vector is invalid");

    assert!(error.to_string().contains("models"));
  }

  #[test]
  fn provider_without_a_base_url_uses_the_dialect_endpoint() {
    let platform = valid_builder()
      .build()
      .expect("a provider inherits the dialect's endpoint");

    assert!(platform.providers().iter().all(|p| p.base_url().is_none()));
  }

  #[test]
  fn transport_is_shared_and_optional() {
    let transport = TransportBuilder::default()
      .timeout_ms(1200)
      .build()
      .expect("no required fields");
    let platform = valid_builder()
      .transport(transport.clone())
      .build()
      .expect("a shared transport is enough");

    assert_eq!(platform.transport(), Some(&transport));

    let without = valid_builder().build().expect("transport is optional");

    assert!(without.transport().is_none());
  }

  #[test]
  fn invalid_base_url_is_rejected_when_loading_json() {
    let mut builder = AgentPlatformBuilder::default();
    let error = builder
      .merge_json_value(serde_json::json!({
        "schema_version": 1,
        "providers": {"gateway": {
          "name": "gateway",
          "kind": "openai",
          "base_url": "not a url"
        }}
      }))
      .expect_err("the URL is malformed");

    assert!(error.to_string().contains("providers.gateway"));
  }

  #[rstest]
  #[case("OpenAI requires a credential", "openai", true)]
  #[case("Ollama takes an optional credential", "ollama/openai", false)]
  fn provider_credential_is_required_only_when_the_kind_needs_it(
    #[case] case_id: &str,
    #[case] kind: &str,
    #[case] rejects: bool,
  ) {
    assert_ne!(case_id, "");
    let provider = ProviderBuilder::default()
      .name("local".to_owned())
      .kind(ProviderId::resolve(kind).expect("kind is registered"))
      .build()
      .expect("provider builder has all required fields");
    let platform = AgentPlatform::new(
      vec![provider],
      None,
      vec![Model::new("gpt-4o", "local")],
      Defaults::default(),
      Vec::new(),
      Arc::new(InMemoryLogStorage::new()),
    );

    assert_eq!(platform.validate().is_err(), rejects);
  }

  #[test]
  fn catalog_rejects_temperature_a_model_cannot_take() {
    let error = AgentPlatformBuilder::default()
      .providers(vec![
        ProviderBuilder::default()
          .name("anthropic".to_owned())
          .kind(ProviderId::resolve("anthropic").expect("registered"))
          .api_key(Secret::Literal("test-api-key".to_owned()))
          .build()
          .expect("provider builder has all required fields"),
      ])
      .models(vec![
        ModelBuilder::default()
          .id("claude-fable-5".to_owned())
          .provider("anthropic".to_owned())
          .generation(
            GenerationBuilder::default()
              .temperature(0.5)
              .build()
              .expect("no required fields"),
          )
          .build()
          .expect("model builder has all required fields"),
      ])
      .default_model("claude-fable-5")
      .log_storage(Arc::new(InMemoryLogStorage::new()))
      .build()
      .expect_err("the model refuses a temperature");

    assert!(
      error
        .to_string()
        .contains("models.claude-fable-5.temperature"),
      "unexpected error: {error}"
    );
  }

  #[test]
  fn defaults_block_is_optional() {
    let platform = valid_builder().build().expect("defaults may be omitted");

    assert!(platform.defaults.model().is_none());
  }

  #[test]
  fn invalid_provider_json_is_not_silently_discarded() {
    let mut builder = AgentPlatformBuilder::default();
    let result = builder.merge_json_value(serde_json::json!({
      "schema_version": 1,
      "providers": {
        "openai": {
          "name": "openai"
        }
      }
    }));

    assert!(
      result
        .expect_err("a provider without `kind` must fail deserialization")
        .to_string()
        .contains("providers.openai")
    );
  }

  #[test]
  fn log_storage_is_required_to_build() {
    let error = AgentPlatformBuilder::default()
      .providers(vec![provider("openai"), provider("backup")])
      .models(vec![Model::new("gpt-4o", "openai")])
      .build()
      .expect_err("log storage is required");

    assert!(error.to_string().contains("log_storage"));
  }

  #[test]
  fn agent_ids_must_be_non_empty_and_unique() {
    let empty = crate::agent::AgentBuilder::default()
      .id("  ".to_owned())
      .instructions("Instructions".to_owned())
      .model("gpt-4o")
      .build()
      .expect("id and instructions are provided");
    let error = valid_builder()
      .agent(empty)
      .build()
      .expect_err("an empty id is invalid");
    assert!(error.to_string().contains("agents[0].id"));

    let first = crate::agent::AgentBuilder::default()
      .id("same".to_owned())
      .instructions("First".to_owned())
      .model("gpt-4o")
      .build()
      .expect("id and instructions are provided");
    let second = crate::agent::AgentBuilder::default()
      .id("same".to_owned())
      .instructions("Second".to_owned())
      .model("gpt-4o")
      .build()
      .expect("id and instructions are provided");
    let error = valid_builder()
      .agent(first)
      .agent(second)
      .build()
      .expect_err("a duplicate id is invalid");
    assert!(error.to_string().contains("agents[1].id"));
  }

  #[test]
  fn agent_turn_limit_must_be_positive() {
    let agent = crate::agent::AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Instructions".to_owned())
      .model("gpt-4o")
      .max_turns(0_u32)
      .build()
      .expect("id and instructions are provided");
    let error = valid_builder()
      .agent(agent)
      .build()
      .expect_err("a zero limit is invalid");

    assert!(error.to_string().contains("agents[0].max_turns"));
  }

  #[test]
  fn runtime_config_is_loaded_from_json() {
    let platform = load_file_config(
      r#"{
        "schema_version": 1,
        "providers": {"openai": {
          "name": "openai",
          "kind": "openai",
          "api_key": {"literal": "file-key"}
        }},
        "models": {"gpt-4o": {
          "id": "gpt-4o",
          "provider": "openai"
        }},
        "agent_runtime": {
          "worker": {
            "task_queue": "custom-queue",
            "max_cached_workflows": 9
          },
          "workflow": {"id_conflict_policy": "fail"},
          "activities": {
            "preamble": {
              "schedule": {
                "start_to_close_timeout_ms": 7000,
                "retry": {"maximum_attempts": 2}
              }
            }
          }
        }
      }"#,
    )
    .log_storage(Arc::new(InMemoryLogStorage::new()))
    .build()
    .expect("the runtime configuration is valid");
    let runtime = platform.runtime_config();

    assert_eq!(runtime.worker().task_queue(), "custom-queue");
    assert_eq!(runtime.worker().max_cached_workflows(), 9);
    assert_eq!(
      runtime.workflow().id_conflict_policy(),
      super::super::runtime_config::IdConflictPolicy::Fail
    );
    assert_eq!(
      runtime
        .activities()
        .preamble()
        .schedule()
        .start_to_close_timeout_ms(),
      7_000
    );
    assert_eq!(
      runtime
        .activities()
        .preamble()
        .schedule()
        .retry()
        .maximum_attempts(),
      Some(2)
    );
  }

  #[test]
  fn invalid_runtime_config_is_rejected_at_build() {
    let runtime = AgentRuntimeConfigBuilder::default()
      .worker(
        WorkerConfigBuilder::default()
          .task_queue(String::new())
          .build()
          .expect("no required fields"),
      )
      .build()
      .expect("no required fields");
    let error = valid_builder()
      .runtime_config(runtime)
      .build()
      .expect_err("the runtime configuration is invalid");

    assert!(
      error
        .to_string()
        .contains("agent_runtime.worker.task_queue")
    );
  }

  #[test]
  fn worker_options_register_the_workflow_and_its_activities() {
    let agent = crate::agent::AgentBuilder::default()
      .id("agent-a".to_owned())
      .instructions("Instructions".to_owned())
      .model("gpt-4o")
      .build()
      .expect("id and instructions are provided");
    let platform = valid_builder()
      .agent(agent)
      .build()
      .expect("the platform is valid");

    let options = platform
      .worker_options()
      .expect("the workflow and activity register");

    assert_eq!(options.task_queue, "carisa-agents");
  }

  #[test]
  fn platform_tools_and_tool_settings_are_built_and_exposed() {
    let config = ToolConfig::default()
      .timeout("10s")
      .max_output("16KiB")
      .retries(4)
      .build()
      .expect("tool config is valid");
    let platform = valid_builder()
      .tools(["echo", "echo"])
      .activity_tool(EchoTool)
      .tool_config(config.clone())
      .tool_failure_policy(ToolFailurePolicy::Stop)
      .build()
      .expect("platform is valid");

    assert_eq!(platform.tools(), ["echo"]);
    assert_eq!(platform.tool_config(), Some(&config));
    assert_eq!(
      platform.tool_failure_policy(),
      Some(ToolFailurePolicy::Stop)
    );
  }

  #[test]
  fn platform_rejects_invalid_tool_declarations() {
    let error = valid_builder()
      .tools(["Search"])
      .build()
      .expect_err("tool names must be canonical");

    assert!(error.to_string().contains("tools"));
    assert!(error.to_string().contains("Search"));
  }

  #[test]
  fn platform_rejects_invalid_tool_configuration() {
    let error = valid_builder()
      .tool_config(ToolConfig::default().retries(0))
      .build()
      .expect_err("tool retries must be validated");

    assert!(error.to_string().contains("tool_config"));
  }

  #[test]
  fn platform_validates_tool_declarations_from_agents_and_skills() {
    let agent: crate::Agent = serde_json::from_value(serde_json::json!({
      "id": "agent-a",
      "instructions": "Instructions",
      "domain_skills": [],
      "platform_skills": [],
      "tools": ["Invoice"],
      "model": { "id": "gpt-4o" }
    }))
    .expect("agent deserializes");
    let agent_error = valid_builder()
      .agent(agent)
      .build()
      .expect_err("invalid agent declaration is rejected");

    let skill =
      serde_json::from_value::<crate::DomainSkill>(serde_json::json!({
        "id": "orders",
        "title": "Orders",
        "description": "Orders",
        "instructions": "Handle orders",
        "version": "1.0.0",
        "tools": ["Invoice"]
      }))
      .expect("skill deserializes");
    let agent: crate::Agent = serde_json::from_value(serde_json::json!({
      "id": "agent-a",
      "instructions": "Instructions",
      "domain_skills": [skill],
      "platform_skills": [],
      "tools": [],
      "model": { "id": "gpt-4o" }
    }))
    .expect("agent deserializes");
    let skill_error = valid_builder()
      .agent(agent)
      .build()
      .expect_err("invalid skill declaration is rejected");

    assert!(agent_error.to_string().contains("agents[0].tools"));
    assert!(
      skill_error
        .to_string()
        .contains("agents[0].domain_skills[0].tools")
    );
  }

  #[derive(Debug, serde::Deserialize, crate::tools::JsonSchema)]
  struct EchoArgs {
    text: String,
  }

  #[derive(Debug, serde::Serialize)]
  struct EchoOutput {
    text: String,
  }

  #[derive(Debug, serde::Serialize)]
  struct EchoError;

  struct EchoTool;

  #[crate::tools::activity_tool(
    name = "echo",
    version = "1.5.0",
    description = "Echo text.",
    idempotency = "natural",
    concurrency = safe
  )]
  impl crate::tools::ActivityTool for EchoTool {
    type Args = EchoArgs;
    type Output = EchoOutput;
    type Error = EchoError;

    async fn call(
      &self,
      ctx: &crate::tools::ToolContext,
      args: EchoArgs,
    ) -> Result<EchoOutput, crate::tools::ToolFailure<EchoError>> {
      ctx.heartbeat().await?;
      Ok(EchoOutput { text: args.text })
    }
  }

  struct EchoV2Tool;

  #[crate::tools::activity_tool(
    name = "echo",
    version = "2.0.0",
    description = "Echo text v2.",
    idempotency = "natural",
    concurrency = safe
  )]
  impl crate::tools::ActivityTool for EchoV2Tool {
    type Args = EchoArgs;
    type Output = EchoOutput;
    type Error = EchoError;

    async fn call(
      &self,
      ctx: &crate::tools::ToolContext,
      args: EchoArgs,
    ) -> Result<EchoOutput, crate::tools::ToolFailure<EchoError>> {
      ctx.heartbeat().await?;
      Ok(EchoOutput { text: args.text })
    }
  }

  #[test]
  fn platform_registers_tools_once_and_shares_the_instance() {
    let agent = crate::agent::AgentBuilder::default()
      .id("agent-a".to_owned())
      .instructions("Instructions".to_owned())
      .tools(["echo"])
      .model("gpt-4o")
      .build()
      .expect("id and instructions are provided");
    let platform = valid_builder()
      .agent(agent)
      .activity_tool(EchoTool)
      .build()
      .expect("tool implementation registers");
    let first = platform
      .tool_registry
      .get("echo")
      .expect("echo is registered");
    let cloned = platform.clone();
    let second = cloned
      .tool_registry
      .get("echo")
      .expect("echo is registered on clone");

    assert_eq!(platform.tool_registry.len(), 1);
    assert!(Arc::ptr_eq(first, second));
  }

  #[test]
  fn platform_rejects_duplicate_tool_names() {
    let error = valid_builder()
      .activity_tool(EchoTool)
      .activity_tool(EchoTool)
      .build()
      .expect_err("duplicate registrations fail");

    assert!(error.to_string().contains("tools"));
    assert!(error.to_string().contains("duplicate"));
  }

  #[test]
  fn platform_rejects_conflicting_tool_majors() {
    let error = valid_builder()
      .activity_tool(EchoTool)
      .activity_tool(EchoV2Tool)
      .build()
      .expect_err("conflicting majors fail");

    assert!(error.to_string().contains("tools"));
    assert!(error.to_string().contains("conflicting majors"));
  }

  fn skill_declaring_echo(id: &str) -> crate::DomainSkill {
    crate::DomainSkillBuilder::default()
      .id(id.to_owned())
      .title(id.to_owned())
      .description(id.to_owned())
      .instructions(id.to_owned())
      .version("1.0.0".to_owned())
      .tools(["echo"])
      .build()
      .expect("skill builds")
  }

  #[test]
  fn platform_rejects_declarations_without_a_compiled_tool() {
    let platform = valid_builder()
      .activity_tool(EchoTool)
      .build()
      .expect("platform builds");
    assert_eq!(platform.tools(), Vec::<String>::new());

    let agent = crate::agent::AgentBuilder::default()
      .id("agent-a".to_owned())
      .instructions("Instructions".to_owned())
      .domain_skills(vec![
        crate::DomainSkillBuilder::default()
          .id("orders".to_owned())
          .title("Orders".to_owned())
          .description("Orders".to_owned())
          .instructions("Orders".to_owned())
          .version("1.0.0".to_owned())
          .tools(["missing"])
          .build()
          .expect("skill builds"),
      ])
      .model("gpt-4o")
      .build()
      .expect("agent builds");
    let error = valid_builder()
      .activity_tool(EchoTool)
      .agent(agent)
      .build()
      .expect_err("missing compiled declaration fails at build");

    let rendered = error.to_string();
    assert!(rendered.contains("skill `orders`"), "{rendered}");
    assert!(rendered.contains("missing"), "{rendered}");
    assert!(rendered.contains("not registered"), "{rendered}");
  }

  #[test]
  fn platform_accepts_a_tool_declared_by_multiple_skills() {
    let agent = crate::agent::AgentBuilder::default()
      .id("agent-a".to_owned())
      .instructions("Instructions".to_owned())
      .domain_skills(vec![
        skill_declaring_echo("orders"),
        skill_declaring_echo("billing"),
      ])
      .model("gpt-4o")
      .build()
      .expect("agent builds");
    let platform = valid_builder()
      .activity_tool(EchoTool)
      .agent(agent.clone())
      .build()
      .expect("shared declaration builds");
    let snapshot = platform
      .tool_snapshot_for(&agent)
      .expect("snapshot resolves shared tool");
    let tool = snapshot.tool("echo").expect("echo present");

    assert_eq!(
      tool.declarations(),
      [
        crate::tools::declaration::DeclarationOrigin::Skill(
          "orders".to_owned()
        ),
        crate::tools::declaration::DeclarationOrigin::Skill(
          "billing".to_owned()
        )
      ]
    );
    assert_eq!(tool.skill_hints(), ["billing", "orders"]);
    assert!(!tool.is_enabled());
  }

  #[test]
  fn platform_snapshots_resolve_agent_defaults_and_share_the_instance() {
    let first = crate::agent::AgentBuilder::default()
      .id("first".to_owned())
      .instructions("First.".to_owned())
      .tools(["echo"])
      .tool_config(
        ToolConfig::default()
          .timeout("1s")
          .retries(1)
          .build()
          .expect("config valid"),
      )
      .model("gpt-4o")
      .build()
      .expect("agent builds");
    let second = crate::agent::AgentBuilder::default()
      .id("second".to_owned())
      .instructions("Second.".to_owned())
      .tools(["echo"])
      .tool_config(
        ToolConfig::default()
          .timeout("3s")
          .max_output("2KiB")
          .retries(5)
          .build()
          .expect("config valid"),
      )
      .model("gpt-4o")
      .build()
      .expect("agent builds");
    let platform = valid_builder()
      .activity_tool(EchoTool)
      .agent(first.clone())
      .agent(second.clone())
      .build()
      .expect("platform builds");

    let first_snapshot = platform
      .tool_snapshot_for(&first)
      .expect("first snapshot builds");
    let second_snapshot = platform
      .tool_snapshot_for(&second)
      .expect("second snapshot builds");
    let first_tool = first_snapshot.tool("echo").expect("echo present");
    let second_tool = second_snapshot.tool("echo").expect("echo present");

    assert_eq!(
      first_tool.timeout(),
      Some(std::time::Duration::from_secs(1))
    );
    assert_eq!(first_tool.max_output(), 8 * 1024);
    assert_eq!(first_tool.retries(), Some(1));
    assert_eq!(
      second_tool.timeout(),
      Some(std::time::Duration::from_secs(3))
    );
    assert_eq!(second_tool.max_output(), 2 * 1024);
    assert_eq!(second_tool.retries(), Some(5));
    let registered = platform
      .tool_registry
      .get("echo")
      .expect("echo is registered");
    let again = platform
      .tool_registry
      .get("echo")
      .expect("echo is registered again");
    assert!(Arc::ptr_eq(registered, again));
  }

  #[test]
  fn platform_resolves_tool_heartbeat_and_total_timeout_cascade() {
    let agent = crate::agent::AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Use echo.".to_owned())
      .tools(["echo"])
      .tool_config(
        ToolConfig::default()
          .timeout("4s")
          .total_timeout("8s")
          .heartbeat("2s")
          .build()
          .expect("config valid"),
      )
      .model("gpt-4o")
      .build()
      .expect("agent builds");
    let platform = valid_builder()
      .tool_config(
        ToolConfig::default()
          .timeout("10s")
          .total_timeout("30s")
          .heartbeat("5s")
          .build()
          .expect("config valid"),
      )
      .activity_tool(EchoTool)
      .agent(agent.clone())
      .build()
      .expect("platform builds");

    let snapshot = platform.tool_snapshot_for(&agent).expect("snapshot builds");
    let tool = snapshot.tool("echo").expect("echo present");

    assert_eq!(tool.timeout(), Some(std::time::Duration::from_secs(4)));
    assert_eq!(
      tool.total_timeout(),
      Some(std::time::Duration::from_secs(8))
    );
    assert_eq!(tool.heartbeat(), Some(std::time::Duration::from_secs(2)));

    let agent_without_config = crate::agent::AgentBuilder::default()
      .id("defaulted".to_owned())
      .instructions("Use echo.".to_owned())
      .tools(["echo"])
      .model("gpt-4o")
      .build()
      .expect("agent builds");
    let snapshot = platform
      .tool_snapshot_for(&agent_without_config)
      .expect("snapshot builds");
    let tool = snapshot.tool("echo").expect("echo present");
    assert_eq!(tool.timeout(), Some(std::time::Duration::from_secs(10)));
    assert_eq!(
      tool.total_timeout(),
      Some(std::time::Duration::from_secs(30))
    );
    assert_eq!(tool.heartbeat(), Some(std::time::Duration::from_secs(5)));
  }

  #[test]
  fn invalid_resolved_tool_heartbeat_fails_with_stable_path() {
    let agent = crate::agent::AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Use echo.".to_owned())
      .tools(["echo"])
      .model("gpt-4o")
      .build()
      .expect("agent builds");
    let result = valid_builder()
      .tool_config(
        ToolConfig::default()
          .timeout("5s")
          .heartbeat("5s")
          .build()
          .expect("config valid"),
      )
      .activity_tool(EchoTool)
      .agent(agent)
      .build();
    let error = result.expect_err("heartbeat must be below the tool timeout");

    let rendered = error.to_string();
    assert!(rendered.contains("tools.echo.heartbeat"), "{rendered}");
  }

  #[test]
  fn invalid_resolved_total_timeout_fails_with_stable_path() {
    let agent = crate::agent::AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Use echo.".to_owned())
      .tools(["echo"])
      .model("gpt-4o")
      .build()
      .expect("agent builds");
    let result = valid_builder()
      .tool_config(
        ToolConfig::default()
          .timeout("5s")
          .total_timeout("4s")
          .build()
          .expect("config valid"),
      )
      .activity_tool(EchoTool)
      .agent(agent)
      .build();
    let error = result.expect_err("total timeout must cover the tool timeout");

    let rendered = error.to_string();
    assert!(rendered.contains("tools.echo.total_timeout"), "{rendered}");
  }

  #[test]
  fn platform_enables_always_loaded_skill_tools_only() {
    let always_loaded = crate::PlatformSkillBuilder::default()
      .id("always".to_owned())
      .title("Always".to_owned())
      .description("Always".to_owned())
      .instructions("Always".to_owned())
      .version("1.0.0".to_owned())
      .always_load(true)
      .tools(["echo"])
      .build()
      .expect("platform skill builds");
    let loaded_agent = crate::agent::AgentBuilder::default()
      .id("loaded".to_owned())
      .instructions("Instructions".to_owned())
      .platform_skills(vec![always_loaded])
      .model("gpt-4o")
      .build()
      .expect("agent builds");
    let unloaded_agent = crate::agent::AgentBuilder::default()
      .id("unloaded".to_owned())
      .instructions("Instructions".to_owned())
      .domain_skills(vec![skill_declaring_echo("orders")])
      .model("gpt-4o")
      .build()
      .expect("agent builds");
    let platform = valid_builder()
      .activity_tool(EchoTool)
      .agent(loaded_agent.clone())
      .agent(unloaded_agent.clone())
      .build()
      .expect("platform builds");

    let loaded = platform
      .tool_snapshot_for(&loaded_agent)
      .expect("loaded snapshot builds");
    let unloaded = platform
      .tool_snapshot_for(&unloaded_agent)
      .expect("unloaded snapshot builds");

    assert!(loaded.tool("echo").expect("echo present").is_enabled());
    assert!(!unloaded.tool("echo").expect("echo present").is_enabled());
  }

  #[derive(Debug, Default)]
  struct RecordingSink {
    sends: std::sync::atomic::AtomicUsize,
  }

  #[async_trait::async_trait]
  impl MessageSink for RecordingSink {
    async fn send(
      &self,
      _envelope: &crate::stream::Envelope,
    ) -> Result<(), crate::stream::SendError> {
      self.sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
      Ok(())
    }
  }

  fn stream_with(
    configure: impl FnOnce(
      crate::stream::StreamConfigBuilder,
    ) -> crate::stream::StreamConfigBuilder,
  ) -> crate::stream::StreamConfig {
    configure(crate::stream::StreamConfigBuilder::default())
      .build()
      .expect("no required fields")
  }

  #[test]
  fn stream_defaults_expose_sink_policy_and_activity_defaults() {
    let platform = valid_builder().build().expect("valid platform");
    let stream = platform.stream();

    assert_eq!(stream.window().millis(), 30_000);
    assert_eq!(stream.window_for("llm.text").millis(), 30_000);
    assert_eq!(
      stream.policy().initial_wait(),
      std::time::Duration::from_millis(100)
    );
    assert_eq!(stream.policy().factor(), 2.0);
    assert_eq!(
      stream.policy().max_wait(),
      std::time::Duration::from_secs(10)
    );
    let llm = platform.runtime_config().activities().llm();
    assert_eq!(llm.schedule().start_to_close_timeout_ms(), 600_000);
    assert_eq!(llm.heartbeat_timeout_ms(), 60_000);
    let runtime = platform.runtime_config();
    let publish = crate::agent::runtime_config::resolve_publish(
      runtime.activities().publish(),
      platform.max_stream_window(),
      runtime.activities().default_retry(),
    )
    .expect("publish defaults are valid");
    assert_eq!(publish.start_to_close_timeout_ms, 35_000);
    assert_eq!(publish.heartbeat_timeout_ms, 17_500);
    assert_eq!(publish.schedule_to_close_timeout_ms, None);

    let other = valid_builder().build().expect("valid platform");
    assert!(Arc::ptr_eq(stream.sink(), other.stream().sink()));
  }

  #[test]
  fn stream_json_section_resolves_windows_and_builder_replaces_it() {
    let content = r#"{
      "schema_version": 1,
      "providers": {"openai": {
        "name": "openai",
        "kind": "openai",
        "api_key": {"literal": "file-key"}
      }},
      "models": {"gpt-4o": {
        "id": "gpt-4o",
        "provider": "openai"
      }},
      "stream": {
        "window_ms": 5000,
        "initial_wait_ms": 250,
        "backoff_factor": 1.5,
        "max_wait_ms": 2000,
        "kind_windows_ms": {"llm.text": 45000}
      }
    }"#;
    let platform = load_file_config(content)
      .log_storage(Arc::new(InMemoryLogStorage::new()))
      .build()
      .expect("stream section is valid");
    let stream = platform.stream();

    assert_eq!(stream.window().millis(), 5_000);
    assert_eq!(stream.window_for("llm.text").millis(), 45_000);
    assert_eq!(stream.window_for("llm.reasoning").millis(), 5_000);
    assert_eq!(stream.policy().factor(), 1.5);
    assert_eq!(
      stream.policy().initial_wait(),
      std::time::Duration::from_millis(250)
    );
    let runtime = platform.runtime_config();
    let publish = crate::agent::runtime_config::resolve_publish(
      runtime.activities().publish(),
      platform.max_stream_window(),
      runtime.activities().default_retry(),
    )
    .expect("publish default uses the maximum kind window");
    assert_eq!(publish.start_to_close_timeout_ms, 50_000);
    assert_eq!(publish.heartbeat_timeout_ms, 20_000);

    let replaced = load_file_config(content)
      .log_storage(Arc::new(InMemoryLogStorage::new()))
      .stream_config(stream_with(|builder| builder.window_ms(10_000)))
      .build()
      .expect("builder stream config is valid");
    assert_eq!(replaced.stream().window().millis(), 10_000);
    assert_eq!(replaced.stream().window_for("llm.text").millis(), 10_000);
  }

  #[test]
  fn stream_json_section_rejects_unknown_fields() {
    let path = std::env::temp_dir()
      .join(format!("carisa-stream-{}.json", ulid::Ulid::generate()));
    fs::write(
      &path,
      r#"{
        "schema_version": 1,
        "stream": { "unknown": 1 }
      }"#,
    )
    .expect("temporary config is written");
    let result = AgentPlatformBuilder::from_file(&path);
    fs::remove_file(path).expect("temporary config is removed");

    let error = result.expect_err("unknown stream fields are rejected");
    assert!(error.to_string().contains("stream"), "{error}");
    assert!(error.to_string().contains("unknown"), "{error}");
  }

  #[rstest]
  #[case::zero_window(
    stream_with(|builder| builder.window_ms(0)),
    "stream.window_ms"
  )]
  #[case::zero_initial_wait(
    stream_with(|builder| builder.initial_wait_ms(0)),
    "stream.initial_wait_ms"
  )]
  #[case::low_factor(
    stream_with(|builder| builder.backoff_factor(0.5)),
    "stream.backoff_factor"
  )]
  #[case::nan_factor(
    stream_with(|builder| builder.backoff_factor(f64::NAN)),
    "stream.backoff_factor"
  )]
  #[case::max_below_initial(
    stream_with(|builder| builder.initial_wait_ms(500).max_wait_ms(400)),
    "stream.max_wait_ms"
  )]
  #[case::zero_kind_window(
    stream_with(|builder| builder.kind_windows_ms(
      std::collections::BTreeMap::from([("llm.text".to_owned(), 0)])
    )),
    "stream.kind_windows_ms.llm.text"
  )]
  fn invalid_stream_config_fails_with_stable_path(
    #[case] config: StreamConfig,
    #[case] expected_path: &str,
  ) {
    let error = valid_builder()
      .stream_config(config)
      .build()
      .expect_err("invalid stream config fails at build");

    assert!(
      error.to_string().contains(expected_path),
      "expected `{expected_path}` in `{error}`"
    );
  }

  #[test]
  fn publish_validation_uses_the_maximum_kind_window() {
    let runtime = AgentRuntimeConfigBuilder::default()
      .activities(
        crate::agent::runtime_config::ActivitiesConfigBuilder::default()
          .publish(
            crate::agent::runtime_config::PublishSettingsBuilder::default()
              .schedule(
                crate::agent::runtime_config::PublishScheduleBuilder::default()
                  .start_to_close_timeout_ms(50_000)
                  .build()
                  .expect("no required fields"),
              )
              .build()
              .expect("no required fields"),
          )
          .build()
          .expect("no required fields"),
      )
      .build()
      .expect("no required fields");
    let stream = stream_with(|builder| {
      builder.kind_windows_ms(std::collections::BTreeMap::from([(
        "llm.text".to_owned(),
        50_000,
      )]))
    });

    let error = valid_builder()
      .runtime_config(runtime)
      .stream_config(stream)
      .build()
      .expect_err("publish start does not cover the kind window and margin");

    assert!(
      error.to_string().contains(
        "agent_runtime.activities.publish.schedule.start_to_close_timeout_ms"
      ),
      "{error}"
    );

    let default_publish = valid_builder()
      .stream_config(stream_with(|builder| {
        builder.kind_windows_ms(std::collections::BTreeMap::from([(
          "llm.text".to_owned(),
          50_000,
        )]))
      }))
      .build()
      .expect("default publish covers the maximum kind window");
    let runtime = default_publish.runtime_config();
    let publish = crate::agent::runtime_config::resolve_publish(
      runtime.activities().publish(),
      default_publish.max_stream_window(),
      runtime.activities().default_retry(),
    )
    .expect("publish defaults resolve");
    assert_eq!(publish.start_to_close_timeout_ms, 55_000);
  }

  #[test]
  fn platforms_share_the_configured_sink_instance_and_default_noop() {
    let sink: Arc<dyn MessageSink> = Arc::new(RecordingSink::default());
    let first = valid_builder()
      .message_sink(Arc::clone(&sink))
      .build()
      .expect("first platform builds");
    let second = valid_builder()
      .message_sink(Arc::clone(&sink))
      .build()
      .expect("second platform builds");

    assert!(Arc::ptr_eq(first.stream().sink(), second.stream().sink()));
    assert!(Arc::ptr_eq(first.stream().sink(), &sink));

    let noop_a = valid_builder().build().expect("noop platform builds");
    let noop_b = valid_builder().build().expect("noop platform builds");
    assert!(Arc::ptr_eq(noop_a.stream().sink(), noop_b.stream().sink()));
    assert!(!Arc::ptr_eq(first.stream().sink(), noop_a.stream().sink()));
    let cloned = first.clone();
    assert!(Arc::ptr_eq(first.stream().sink(), cloned.stream().sink()));
  }

  #[test]
  fn agent_definition_cannot_set_sink_stream_or_activity_timeouts() {
    let agent =
      serde_json::from_value::<crate::agent::Agent>(serde_json::json!({
        "id": "agent-a",
        "instructions": "Instructions",
        "domain_skills": [],
        "platform_skills": [],
        "model": { "id": "gpt-4o" },
        "stream": { "window_ms": 1 },
        "message_sink": "ignored",
        "llm": { "heartbeat_timeout_ms": 1 },
        "publish": { "heartbeat_timeout_ms": 1 }
      }))
      .expect("agent definition deserializes");
    let platform = valid_builder()
      .stream_config(stream_with(|builder| builder.window_ms(5_000)))
      .agent(agent)
      .build()
      .expect("platform builds");

    assert_eq!(platform.stream().window().millis(), 5_000);
    assert_eq!(
      platform
        .runtime_config()
        .activities()
        .llm()
        .schedule()
        .start_to_close_timeout_ms(),
      600_000
    );
    assert_eq!(
      platform
        .runtime_config()
        .activities()
        .publish()
        .heartbeat_timeout_ms(),
      None
    );
  }
}
