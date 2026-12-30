//! Agent definitions and builders for runtime use.
//!
//! Besides identity, instructions, skills, and model selection, an agent
//! carries name-only tool declarations, optional per-agent tool defaults, and
//! an optional complete failure-policy override.
//!
//! # Behavior
//!
//! ## Agent definition
//!
//! An [`Agent`] requires `id` and `instructions`; `nickname` is only a
//! display label and defaults to the `id`. `max_turns`, when set, overrides
//! the platform default
//! ([`WorkflowConfig::max_turns`](crate::agent::WorkflowConfig::max_turns)),
//! counts completion turns across tool batches, and is not reset when tools
//! execute.
//!
//! Tool declarations are deduplicated in first order; invalid names and
//! malformed [`ToolConfig`] values fail when the agent is built.
//!
//! ## Model selection
//!
//! [`AgentModel`] names a model configured on the platform and overlays
//! generation overrides field by field; `additional_params` merges by key
//! with the agent winning. Unknown fields in its JSON form are rejected.

use std::collections::HashMap;

use derive_builder::Builder;
use serde::{Deserialize, Serialize};

use crate::{
  DomainSkill, PlatformSkill, ToolConfig, ToolFailurePolicy,
  agent::config::Generation,
  identity::AgentId,
  tools::declaration::{normalize_declared_names, validate_declared_names},
};

/// Model selection and per-agent generation overrides.
///
/// The identifier names a model the platform configures. The overrides are
/// laid over that model's [`Generation`] field by field: a field left unset
/// is inherited, and `additional_params` is merged by key with the agent
/// winning. Both default to empty, so `{"id": "gpt-4o"}` inherits
/// everything.
#[derive(Builder, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[builder(pattern = "owned")]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct AgentModel {
  /// Model identifier.
  id: String,
  /// Generation options this selection overrides.
  #[serde(default)]
  #[builder(default)]
  generation: Generation,
  /// Additional parameters this selection overrides.
  #[serde(default)]
  #[builder(default)]
  additional_params: HashMap<String, serde_json::Value>,
}

impl AgentModel {
  /// Creates a model configuration with no overrides.
  pub fn new(id: impl Into<String>) -> Self {
    Self {
      id: id.into(),
      generation: Generation::default(),
      additional_params: HashMap::new(),
    }
  }

  /// Returns the model identifier.
  pub fn id(&self) -> &str {
    &self.id
  }

  /// Returns the generation overrides.
  pub const fn generation(&self) -> &Generation {
    &self.generation
  }

  /// Returns the additional parameter overrides.
  pub const fn additional_params(&self) -> &HashMap<String, serde_json::Value> {
    &self.additional_params
  }
}

impl From<String> for AgentModel {
  fn from(id: String) -> Self {
    Self::new(id)
  }
}

impl From<&str> for AgentModel {
  fn from(id: &str) -> Self {
    Self::new(id)
  }
}

/// Initial builder state.
///
/// The `id` is the stable identity used to address the agent in a Temporal
/// workflow and to resolve its runtime on any worker node. The `nickname` is
/// only a display label and defaults to the `id`.
#[derive(Builder, Debug, Clone, Serialize, Deserialize)]
#[builder(build_fn(validate = "Self::validate"))]
pub struct Agent {
  /// Stable agent identifier.
  id: AgentId,
  /// Optional display name; falls back to the identifier.
  #[builder(default, setter(into, strip_option))]
  nickname: Option<String>,
  /// Instructions for the agent.
  instructions: String,
  /// Domain skills for the agent.
  #[builder(default)]
  domain_skills: Vec<DomainSkill>,
  /// Platform skills for the agent.
  #[builder(default)]
  platform_skills: Vec<PlatformSkill>,
  /// Names of tools declared directly by this agent.
  #[builder(default, setter(custom))]
  #[serde(default)]
  tools: Vec<String>,
  /// Defaults applied to tool properties not set by the tool itself.
  #[builder(default, setter(into, strip_option))]
  tool_config: Option<ToolConfig>,
  /// Complete failure-policy override for this agent's tool calls.
  #[builder(default, setter(strip_option))]
  tool_failure_policy: Option<ToolFailurePolicy>,
  /// Optional explicit model binding for this agent.
  #[builder(default, setter(into, strip_option))]
  model: Option<AgentModel>,
  /// Optional cap on completion calls for one workflow run.
  ///
  /// When set, it overrides the platform default
  /// ([`WorkflowConfig::max_turns`]). The limit counts completion turns across
  /// tool batches and is not reset when tools execute.
  ///
  /// [`WorkflowConfig::max_turns`]: crate::agent::WorkflowConfig::max_turns
  #[builder(default, setter(into, strip_option))]
  #[serde(alias = "max_iterations")]
  max_turns: Option<u32>,
}

impl AgentBuilder {
  /// Declares tool names for this agent, deduplicating them in first order.
  ///
  /// A tool declared on an agent is always enabled for that agent. Invalid
  /// names and malformed [`ToolConfig`] values fail when the agent is built.
  pub fn tools(
    &mut self,
    tools: impl IntoIterator<Item = impl Into<String>>,
  ) -> &mut Self {
    self.tools = Some(normalize_declared_names(tools));
    self
  }

  fn validate(&self) -> Result<(), String> {
    if let Some(tools) = &self.tools {
      validate_declared_names(tools).map_err(|error| error.to_string())?;
    }
    if let Some(Some(config)) = &self.tool_config {
      config.validate().map_err(|error| error.to_string())?;
    }
    Ok(())
  }
}

impl Agent {
  /// Returns the stable agent identifier.
  pub fn id(&self) -> &str {
    &self.id
  }

  /// Returns the display name, falling back to the identifier.
  pub fn nickname(&self) -> &str {
    self.nickname.as_deref().unwrap_or(&self.id)
  }

  /// Returns the instructions for the agent.
  pub fn instructions(&self) -> &str {
    &self.instructions
  }

  /// Returns the domain skills for the agent.
  pub fn domain_skills(&self) -> &[DomainSkill] {
    &self.domain_skills
  }

  /// Returns the platform skills for the agent.
  pub fn platform_skills(&self) -> &[PlatformSkill] {
    &self.platform_skills
  }

  /// Returns the names of tools declared directly by this agent.
  pub fn tools(&self) -> &[String] {
    &self.tools
  }

  /// Returns the per-agent tool defaults, when configured.
  pub const fn tool_config(&self) -> Option<&ToolConfig> {
    self.tool_config.as_ref()
  }

  /// Returns the complete failure-policy override, when configured.
  pub const fn tool_failure_policy(&self) -> Option<ToolFailurePolicy> {
    self.tool_failure_policy
  }

  /// Returns the optional model configuration for the agent.
  pub const fn model(&self) -> Option<&AgentModel> {
    self.model.as_ref()
  }

  /// Returns the per-agent turn limit, when set.
  ///
  /// A `None` inherits the platform's workflow limit. The limit counts
  /// completion turns across tool batches and is not reset by tools.
  pub const fn max_turns(&self) -> Option<u32> {
    self.max_turns
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::skill::types::{DomainSkillBuilder, PlatformSkillBuilder};

  #[test]
  fn legacy_agent_json_defaults_tools_to_empty() {
    let agent: Agent = serde_json::from_value(serde_json::json!({
      "id": "agent-a",
      "instructions": "Instructions",
      "domain_skills": [],
      "platform_skills": []
    }))
    .expect("legacy agent JSON deserializes");

    assert_eq!(agent.tools().len(), 0);
  }

  fn make_platform(id: &str) -> PlatformSkill {
    PlatformSkillBuilder::default()
      .id(id.to_owned())
      .title(format!("{id} Title"))
      .description(format!("{id} description"))
      .instructions(format!("Instructions for {id}"))
      .version("1.0.0".to_owned())
      .always_load(false)
      .build()
      .expect("valid platform skill")
  }

  fn make_domain(id: &str) -> DomainSkill {
    DomainSkillBuilder::default()
      .id(id.to_owned())
      .title(format!("{id} title"))
      .description(format!("{id} description"))
      .instructions(format!("Instructions for {id}"))
      .version("1.0.0".to_owned())
      .build()
      .expect("valid domain skill")
  }

  #[test]
  fn build_domain_only_runtime() {
    let domain = make_domain("d1");
    let agent = AgentBuilder::default()
      .id("agent".to_owned())
      .domain_skills(vec![domain.clone()])
      .instructions("Instrucciones".to_owned())
      .build()
      .expect("all fields provided");

    assert_eq!(agent.domain_skills(), vec![domain]);
    assert_eq!(agent.platform_skills().len(), 0);
    assert_eq!(agent.instructions, "Instrucciones");
  }

  #[test]
  fn build_platform_runtime_without_disable() {
    let platform_1 = make_platform("p1");
    let platform_2 = make_platform("p2");

    let agent = AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Platform runtime instructions".to_owned())
      .platform_skills(vec![platform_1, platform_2])
      .build()
      .expect("all fields provided");

    assert_eq!(agent.platform_skills.len(), 2);
  }

  #[test]
  fn domain_skill_replacement() {
    let first = make_domain("d1");
    let second = make_domain("d2");

    let agent = AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Replacement instructions".to_owned())
      .domain_skills(vec![first])
      .domain_skills(vec![second.clone()])
      .build()
      .expect("all fields provided");

    assert_eq!(agent.domain_skills, vec![second]);
  }

  #[test]
  fn platform_skill_replacement() {
    let first = make_platform("p1");
    let second = make_platform("p2");

    let agent = AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Platform replacement instructions".to_owned())
      .platform_skills(vec![first])
      .platform_skills(vec![second.clone()])
      .build()
      .expect("all fields provided");

    assert_eq!(agent.platform_skills, vec![second]);
  }

  #[test]
  fn model_accepts_identifier_and_optional_overrides() {
    let mut additional_params = HashMap::new();
    additional_params.insert("reasoning_effort".to_owned(), "high".into());
    let generation = crate::agent::config::GenerationBuilder::default()
      .temperature(0.4)
      .build()
      .expect("no required fields");
    let model = AgentModelBuilder::default()
      .id("model-id".to_owned())
      .generation(generation.clone())
      .additional_params(additional_params.clone())
      .build()
      .expect("model identifier provided");
    let agent = AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Instructions".to_owned())
      .model(model)
      .build()
      .expect("instructions provided");
    let selected = agent.model().expect("the agent selects a model");

    assert_eq!(selected.id(), "model-id");
    assert_eq!(selected.generation(), &generation);
    assert_eq!(selected.additional_params(), &additional_params);
  }

  #[test]
  fn max_turns_is_optional_and_preserved() {
    let agent = AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Instructions".to_owned())
      .max_turns(3_u32)
      .build()
      .expect("id and instructions provided");

    assert_eq!(agent.max_turns(), Some(3));

    let default = AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Instructions".to_owned())
      .build()
      .expect("id and instructions provided");

    assert_eq!(default.max_turns(), None);
  }

  #[test]
  fn id_is_required() {
    let error = AgentBuilder::default()
      .instructions("Instructions".to_owned())
      .build()
      .err();

    assert!(error.is_some(), "an agent without an id must not build");
  }

  #[test]
  fn nickname_defaults_to_the_id() {
    let agent = AgentBuilder::default()
      .id("agent-a".to_owned())
      .instructions("Instructions".to_owned())
      .build()
      .expect("id and instructions provided");

    assert_eq!(agent.id(), "agent-a");
    assert_eq!(agent.nickname(), "agent-a");
  }

  #[test]
  fn nickname_is_preserved_when_present() {
    let agent = AgentBuilder::default()
      .id("agent-a".to_owned())
      .nickname("Agent A")
      .instructions("Instructions".to_owned())
      .build()
      .expect("id and instructions provided");

    assert_eq!(agent.nickname(), "Agent A");
  }

  #[test]
  fn model_overrides_default_to_empty_when_omitted() {
    let built_model = AgentModelBuilder::default()
      .id("model-id".to_owned())
      .build()
      .expect("model identifier is sufficient");

    assert_eq!(built_model.generation, Generation::default());
    assert!(built_model.additional_params.is_empty());

    let model: AgentModel = serde_json::from_value(serde_json::json!({
      "id": "model-id"
    }))
    .expect("model identifier is sufficient");

    assert_eq!(model.id, "model-id");
    assert_eq!(model.generation, Generation::default());
    assert!(model.additional_params.is_empty());
  }

  #[test]
  fn model_inherits_every_field_it_leaves_unset() {
    let model: AgentModel = serde_json::from_value(serde_json::json!({
      "id": "model-id",
      "generation": { "temperature": 0.1 },
      "additional_params": { "reasoning_effort": "max" }
    }))
    .expect("the overrides are valid");

    assert_eq!(model.generation().temperature(), Some(0.1));
    assert_eq!(model.generation().max_tokens(), None);
    assert_eq!(model.generation().top_p(), None);
    assert_eq!(
      model.additional_params().get("reasoning_effort"),
      Some(&serde_json::json!("max"))
    );
  }

  #[test]
  fn agent_model_rejects_unknown_fields() {
    let result = serde_json::from_value::<AgentModel>(serde_json::json!({
      "id": "model-id",
      "bogus": true
    }));

    assert!(result.is_err(), "an unknown key must not be ignored");
  }

  #[test]
  fn agent_tools_and_tool_settings_are_built_and_exposed() {
    let config = ToolConfig::default()
      .timeout("2s")
      .retries(2)
      .build()
      .expect("tool config is valid");
    let agent = AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Instructions".to_owned())
      .tools(["search", "lookup", "search"])
      .tool_config(config.clone())
      .tool_failure_policy(ToolFailurePolicy::Stop)
      .build()
      .expect("agent is valid");

    assert_eq!(agent.tools(), ["search", "lookup"]);
    assert_eq!(agent.tool_config(), Some(&config));
    assert_eq!(agent.tool_failure_policy(), Some(ToolFailurePolicy::Stop));
  }

  #[test]
  fn agent_builder_rejects_invalid_tool_declarations() {
    let error = AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Instructions".to_owned())
      .tools(["Search"])
      .build()
      .expect_err("tool names must be canonical");

    assert!(error.to_string().contains("Search"));
  }

  #[test]
  fn agent_builder_rejects_invalid_tool_configuration() {
    let error = AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Instructions".to_owned())
      .tool_config(ToolConfig::default().timeout("bad"))
      .build()
      .expect_err("tool timeout must be validated");

    assert!(error.to_string().contains("invalid tool timeout"));
  }
}
