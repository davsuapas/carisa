//! Tool catalog, enablement rules, skill hints, and the immutable run snapshot.
//!
//! A platform and each of its agents declare tools by canonical name. When a
//! run is prepared, declarations from the platform, the agent, and every skill
//! attached to the agent are resolved against the compiled registry into one
//! catalog. The catalog always announces every declared tool, enabled or not;
//! enablement only decides whether a call may run.
//!
//! # Concepts
//!
//! - **Concept: Run snapshot.** An immutable per-run value holding names,
//!   versions, small metadata, effective settings, effective failure policy,
//!   and declarations.
//!
//! # Behavior
//!
//! ## Enablement
//!
//! Enablement follows the declaration origins and the skills attached to the
//! agent, with no separate loaded-skills input:
//!
//! - a tool declared on the platform or directly on the agent is always
//!   enabled and never carries skill hints;
//! - a tool declared only by skills is enabled when at least one declaring
//!   skill is already loaded at the start of the turn. Initially that means a
//!   platform skill with `always_load` set; domain skills and other platform
//!   skills remain unloaded until skill loading exists. For a skill-only
//!   tool, hints enumerate every skill that declares it.
//!
//! The resolved enablement is frozen into the immutable run snapshot, so the
//! workflow and state machine read only the snapshot and never the agent or a
//! mutable skill manager.
//!
//! ## Validation and snapshot freezing
//!
//! Every declaration from the platform, its agents, and all their skills is
//! resolved against the compiled registry while the platform is built. A
//! missing implementation, invalid name, malformed setting, or conflicting
//! major fails construction before any run starts, instead of surfacing as a
//! call-time error. The run snapshot then freezes names, versions, small
//! metadata, effective settings, effective failure policy, and enablement for
//! the whole run, so a replay rebuilds the same plan even if the platform or
//! agent configuration changes later.
//!
//! The run snapshot copies only names, versions, small metadata, effective
//! settings resolved through tool → agent → platform → default, effective
//! failure policy, and declarations. It deliberately excludes descriptions and
//! Rig schemas: the worker derives those from the binary after checking that
//! its compiled versions match the snapshot exactly. Workflow code and the
//! state machine consult only the snapshot, never the mutable registry.
//!
//! # Design decisions
//!
//! - **Decision: Enablement is derived instead of passed in.** Enablement is
//!   derived from the declarations attached to the agent and from the skills
//!   already loaded at the start of the turn, not from an external
//!   loaded-skills list. Rejected: a caller-supplied loaded-skills list,
//!   because it could drift from the configured skills and would make replay
//!   depend on two inputs; deriving it from the agent gives one source of
//!   truth. Initial load is limited to platform skills with `always_load`;
//!   domain skills and other platform skills stay unloaded until skill loading
//!   exists. Affects: enablement, skill hints, and replay.
//! - **Decision: The run snapshot excludes descriptions and Rig schemas.**
//!   Keeping large definitions out of the input avoids recording them in
//!   Event History on every workflow start. Rejected: recording descriptions
//!   and Rig schemas in the snapshot input. Affects: workflow input size and
//!   worker resolution.

#![expect(
  clippy::redundant_pub_crate,
  reason = "submodules stay private and their items are never re-exported"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::declaration::{
  DeclarationError, DeclarationOrigin, ToolDeclaration, declarations,
};
use super::descriptor::{ToolDescriptor, Version};
use super::metadata::{ConcurrencySpec, Idempotency, ToolKind, ToolMetadata};
use super::policy::{
  ResolvedToolSettings, ToolConfig, ToolConfigError, ToolFailurePolicy,
  resolve_failure_policy, resolve_tool_settings,
};
use super::registry::{RegistryError, ToolRegistry};
use crate::Agent;

/// Errors raised while resolving declarations into a catalog snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum CatalogError {
  /// A scope contains a name that is not canonical.
  #[error(transparent)]
  Declaration(#[from] DeclarationError),
  /// A declared tool name has no compiled implementation in this binary.
  #[error("tool `{name}` declared at {origin} is not registered")]
  UnknownTool {
    /// Scope that declared the missing tool.
    origin: DeclarationOrigin,
    /// Missing canonical name.
    name: String,
  },
  /// A configured tool property is malformed.
  #[error(transparent)]
  Settings(#[from] ToolConfigError),
  /// A resolved tool setting failed cross-field validation at a stable path.
  #[error("invalid tool setting `{path}`: {message}")]
  InvalidSetting {
    /// Stable path of the offending setting.
    path: String,
    /// Why the value was rejected.
    message: &'static str,
  },
}

/// Builds a minimal snapshot tool for unit tests of journal projection.
#[cfg(test)]
pub(crate) fn snapshot_tool_for_test(
  name: &str,
  max_output: usize,
) -> SnapshotTool {
  SnapshotTool {
    name: name.to_owned(),
    version: super::descriptor::Version::parse("1.0.0")
      .expect("test tool version is valid"),
    kind: ToolKind::Activity,
    idempotency: Some(Idempotency::Natural),
    concurrency: ConcurrencySpec::Static(super::metadata::Concurrency::Safe),
    timeout: None,
    total_timeout: None,
    heartbeat: None,
    max_output,
    retries: None,
    enabled: true,
    declarations: Vec::new(),
  }
}

/// Builds a configurable snapshot tool for workflow loop tests.
#[cfg(test)]
pub(crate) fn snapshot_tool_for_loop_test(
  name: &str,
  kind: ToolKind,
  concurrency: ConcurrencySpec,
  idempotency: Option<Idempotency>,
  enabled: bool,
) -> SnapshotTool {
  SnapshotTool {
    name: name.to_owned(),
    version: super::descriptor::Version::parse("1.0.0")
      .expect("test tool version is valid"),
    kind,
    idempotency,
    concurrency,
    timeout: Some(std::time::Duration::from_secs(1)),
    total_timeout: None,
    heartbeat: None,
    max_output: 8 * 1024,
    retries: Some(2),
    enabled,
    declarations: Vec::new(),
  }
}

/// A workflow-safe tool metadata record frozen into the run snapshot.
///
/// It carries no description, schema, or instance. Effective values already
/// include the tool → agent → platform → default cascade for one agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SnapshotTool {
  /// Canonical tool name.
  name: String,
  /// Declared version fixed for the run.
  version: Version,
  /// Activity or workflow execution kind.
  kind: ToolKind,
  /// Idempotency contract, present only for activity tools.
  idempotency: Option<Idempotency>,
  /// Static concurrency or the fact that the worker classifies it.
  concurrency: ConcurrencySpec,
  /// Effective per-attempt timeout for activity tools.
  timeout: Option<Duration>,
  /// Total timeout declared by the tool, when any.
  total_timeout: Option<Duration>,
  /// Heartbeat interval declared by the tool, when any.
  heartbeat: Option<Duration>,
  /// Effective maximum result size delivered to the model.
  max_output: usize,
  /// Effective retry budget for activity tools.
  retries: Option<u32>,
  /// Whether the tool is enabled at the start of the run.
  #[serde(default)]
  enabled: bool,
  /// Every scope that declared this tool, including unloaded skills.
  declarations: Vec<DeclarationOrigin>,
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "snapshot declarations support catalog diagnostics and tests"
  )
)]
impl SnapshotTool {
  /// Returns the canonical tool name.
  pub(crate) fn name(&self) -> &str {
    &self.name
  }

  /// Returns the frozen tool version.
  pub(crate) const fn version(&self) -> Version {
    self.version
  }

  /// Returns the execution kind.
  pub(crate) const fn kind(&self) -> ToolKind {
    self.kind
  }

  /// Returns the idempotency contract, when this is an activity tool.
  pub(crate) const fn idempotency(&self) -> Option<Idempotency> {
    self.idempotency
  }

  /// Returns how concurrency is obtained.
  pub(crate) const fn concurrency(&self) -> ConcurrencySpec {
    self.concurrency
  }

  /// Returns the effective per-attempt timeout.
  pub(crate) const fn timeout(&self) -> Option<Duration> {
    self.timeout
  }

  /// Returns the total timeout declared by the tool.
  pub(crate) const fn total_timeout(&self) -> Option<Duration> {
    self.total_timeout
  }

  /// Returns the heartbeat interval declared by the tool.
  pub(crate) const fn heartbeat(&self) -> Option<Duration> {
    self.heartbeat
  }

  /// Returns the effective maximum output size.
  pub(crate) const fn max_output(&self) -> usize {
    self.max_output
  }

  /// Returns the effective retry budget.
  pub(crate) const fn retries(&self) -> Option<u32> {
    self.retries
  }

  /// Returns the declarations that included this tool.
  pub(crate) fn declarations(&self) -> &[DeclarationOrigin] {
    &self.declarations
  }

  /// Returns `true` when the platform or agent declares the tool directly.
  pub(crate) fn always_enabled(&self) -> bool {
    self.declarations.iter().any(|origin| {
      matches!(
        origin,
        DeclarationOrigin::Platform | DeclarationOrigin::Agent(_)
      )
    })
  }

  /// Returns every skill that declares the tool, in deterministic order.
  pub(crate) fn required_skills(&self) -> Vec<&str> {
    self
      .declarations
      .iter()
      .filter_map(|origin| match origin {
        DeclarationOrigin::Skill(id) => Some(id.as_str()),
        DeclarationOrigin::Platform | DeclarationOrigin::Agent(_) => None,
      })
      .collect::<BTreeSet<_>>()
      .into_iter()
      .collect()
  }

  /// Returns the skill hints shown to the model, if the tool is skill-only.
  pub(crate) fn skill_hints(&self) -> Vec<&str> {
    if self.always_enabled() {
      Vec::new()
    } else {
      self.required_skills()
    }
  }

  /// Returns whether the tool is enabled for the run.
  pub(crate) const fn is_enabled(&self) -> bool {
    self.enabled
  }
}

/// Serializable snapshot of every tool available to one agent for one run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ToolSnapshot {
  /// Declared tools in canonical name order.
  #[serde(default)]
  tools: Vec<SnapshotTool>,
  /// Effective failure policy for this agent.
  #[serde(default)]
  failure_policy: ToolFailurePolicy,
}

impl ToolSnapshot {
  /// Builds an empty snapshot usable in const constructors.
  pub(crate) const fn empty_const() -> Self {
    Self {
      tools: Vec::new(),
      failure_policy: ToolFailurePolicy::Continue,
    }
  }

  /// Builds a snapshot from test tools without catalog resolution.
  #[cfg(test)]
  pub(crate) const fn from_tools_for_test(tools: Vec<SnapshotTool>) -> Self {
    Self {
      tools,
      failure_policy: ToolFailurePolicy::Continue,
    }
  }

  /// Builds a snapshot with explicit failure policy for planner tests.
  #[cfg(test)]
  pub(crate) const fn from_tools_with_policy_for_test(
    tools: Vec<SnapshotTool>,
    failure_policy: ToolFailurePolicy,
  ) -> Self {
    Self {
      tools,
      failure_policy,
    }
  }

  /// Returns the frozen tools in canonical name order.
  pub(crate) fn tools(&self) -> &[SnapshotTool] {
    &self.tools
  }

  /// Looks up one frozen tool by canonical name.
  pub(crate) fn tool(&self, name: &str) -> Option<&SnapshotTool> {
    self.tools.iter().find(|tool| tool.name == name)
  }

  /// Returns the effective barrier failure policy.
  pub(crate) const fn failure_policy(&self) -> ToolFailurePolicy {
    self.failure_policy
  }

  /// Checks that this binary compiles the major version of every snapshot tool.
  pub(crate) fn verify_against(
    &self,
    registry: &ToolRegistry,
  ) -> Result<(), RegistryError> {
    for tool in &self.tools {
      let Some(registered) = registry.get(&tool.name) else {
        return Err(RegistryError::UnknownTool {
          name: tool.name.clone(),
        });
      };
      let compiled = registered.descriptor().version();
      if compiled.major() != tool.version.major() {
        return Err(RegistryError::VersionMismatch {
          name: tool.name.clone(),
          expected: tool.version,
          compiled,
        });
      }
    }
    Ok(())
  }
}

/// One resolved catalog entry with enablement computed for loaded skills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CatalogEntry {
  /// Canonical tool name.
  name: String,
  /// Whether this tool may run for the loaded skills.
  enabled: bool,
  /// Skill hints, empty for platform/agent declarations.
  skill_hints: Vec<String>,
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "catalog entry accessors support diagnostics and tests"
  )
)]
impl CatalogEntry {
  /// Returns the canonical tool name.
  pub(crate) fn name(&self) -> &str {
    &self.name
  }

  /// Returns whether the tool is enabled for the loaded skills.
  pub(crate) const fn enabled(&self) -> bool {
    self.enabled
  }

  /// Returns the skill hints announced with the tool, if any.
  pub(crate) fn skill_hints(&self) -> &[String] {
    &self.skill_hints
  }
}

/// Resolved catalog for one agent and one set of loaded skills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolCatalog {
  snapshot: ToolSnapshot,
  entries: Vec<CatalogEntry>,
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "catalog accessors support resolution diagnostics and tests"
  )
)]
#[cfg_attr(
  test,
  expect(
    dead_code,
    reason = "test builds do not exercise every catalog accessor"
  )
)]
impl ToolCatalog {
  /// Resolves declarations and effective settings for one agent.
  ///
  /// Every declaration in the platform, agent, and all attached skills is
  /// included, whether the skill is loaded or not. A declared name missing
  /// from the compiled registry is an error.
  ///
  /// Enablement at the start of the run is derived from the agent itself:
  /// platform and agent declarations are always enabled, and a skill-only
  /// declaration is enabled when at least one declaring skill is a platform
  /// skill with `always_load` set. Domain skills and other platform skills
  /// start unloaded until skill loading exists.
  pub(crate) fn resolve(
    registry: &ToolRegistry,
    platform_tools: &[String],
    platform_config: Option<&ToolConfig>,
    platform_policy: Option<ToolFailurePolicy>,
    agent: &Agent,
  ) -> Result<Self, CatalogError> {
    let loaded_skills: Vec<&str> = agent
      .platform_skills()
      .iter()
      .filter(|skill| skill.always_load())
      .map(crate::PlatformSkill::id)
      .collect();
    let declarations = agent_declarations(platform_tools, agent)?;
    let mut grouped: BTreeMap<String, GroupedTool> = BTreeMap::new();

    for declaration in declarations {
      let name = declaration.name().as_str().to_owned();
      let registered =
        registry
          .get(&name)
          .ok_or_else(|| CatalogError::UnknownTool {
            origin: declaration.origin().clone(),
            name: name.clone(),
          })?;
      let grouped_tool = grouped.entry(name).or_insert_with(|| GroupedTool {
        descriptor: registered.descriptor().clone(),
        declarations: Vec::new(),
      });
      if !grouped_tool.declarations.contains(declaration.origin()) {
        grouped_tool.declarations.push(declaration.origin().clone());
      }
    }

    let failure_policy =
      resolve_failure_policy(platform_policy, agent.tool_failure_policy());
    let mut tools = Vec::with_capacity(grouped.len());
    let mut entries = Vec::with_capacity(grouped.len());

    for (name, grouped) in grouped {
      let settings = resolve_tool_settings(
        grouped.descriptor.metadata(),
        agent.tool_config(),
        platform_config,
      )?;
      validate_tool_settings(&name, &settings)?;
      let GroupedTool {
        descriptor,
        declarations,
      } = grouped;
      let mut snapshot_tool =
        snapshot_tool(name.clone(), &descriptor, declarations, &settings);
      let always_enabled = snapshot_tool.always_enabled();
      let required_skills: Vec<String> = snapshot_tool
        .required_skills()
        .into_iter()
        .map(str::to_owned)
        .collect();
      let enabled = always_enabled
        || required_skills
          .iter()
          .any(|required| loaded_skills.contains(&required.as_str()));
      snapshot_tool.enabled = enabled;
      let skill_hints = if always_enabled {
        Vec::new()
      } else {
        required_skills
      };
      entries.push(CatalogEntry {
        name,
        enabled,
        skill_hints,
      });
      tools.push(snapshot_tool);
    }

    Ok(Self {
      snapshot: ToolSnapshot {
        tools,
        failure_policy,
      },
      entries,
    })
  }

  /// Returns the resolved entries in canonical name order.
  pub(crate) fn entries(&self) -> &[CatalogEntry] {
    &self.entries
  }

  /// Returns the resolved catalog entry for `name`, when present.
  pub(crate) fn entry(&self, name: &str) -> Option<&CatalogEntry> {
    self.entries.iter().find(|entry| entry.name == name)
  }

  /// Returns a copy of the immutable run snapshot.
  pub(crate) fn snapshot(&self) -> ToolSnapshot {
    self.snapshot.clone()
  }

  /// Consumes the catalog and returns its immutable run snapshot.
  pub(crate) fn into_snapshot(self) -> ToolSnapshot {
    self.snapshot
  }
}

struct GroupedTool {
  descriptor: ToolDescriptor,
  declarations: Vec<DeclarationOrigin>,
}

/// Resolves and validates one tool with optional agent/platform configs.
pub(crate) fn validate_tool_settings_for(
  name: &str,
  metadata: &ToolMetadata,
  agent: Option<&ToolConfig>,
  platform: Option<&ToolConfig>,
) -> Result<(), CatalogError> {
  let settings = resolve_tool_settings(metadata, agent, platform)?;
  validate_tool_settings(name, &settings)
}

/// Validates resolved cross-field limits with stable tool setting paths.
pub(crate) fn validate_tool_settings(
  name: &str,
  settings: &ResolvedToolSettings,
) -> Result<(), CatalogError> {
  let (Some(timeout), Some(heartbeat), Some(total_timeout)) = (
    settings.timeout(),
    settings.heartbeat(),
    settings.total_timeout(),
  ) else {
    return Ok(());
  };
  if heartbeat.is_zero() || heartbeat >= timeout {
    return Err(CatalogError::InvalidSetting {
      path: format!("tools.{name}.heartbeat"),
      message: "must be positive and less than the tool timeout",
    });
  }
  if total_timeout < timeout {
    return Err(CatalogError::InvalidSetting {
      path: format!("tools.{name}.total_timeout"),
      message: "must be at least the tool timeout",
    });
  }
  Ok(())
}

const fn snapshot_tool(
  name: String,
  descriptor: &ToolDescriptor,
  declarations: Vec<DeclarationOrigin>,
  settings: &ResolvedToolSettings,
) -> SnapshotTool {
  let metadata: &ToolMetadata = descriptor.metadata();
  SnapshotTool {
    name,
    version: descriptor.version(),
    kind: metadata.kind(),
    idempotency: metadata.idempotency(),
    concurrency: metadata.concurrency(),
    timeout: settings.timeout(),
    total_timeout: settings.total_timeout(),
    heartbeat: settings.heartbeat(),
    max_output: settings.max_output(),
    retries: settings.retries(),
    enabled: false,
    declarations,
  }
}

fn agent_declarations(
  platform_tools: &[String],
  agent: &Agent,
) -> Result<Vec<ToolDeclaration>, DeclarationError> {
  let mut resolved =
    declarations(platform_tools, &DeclarationOrigin::Platform)?;
  let agent_origin = DeclarationOrigin::Agent(agent.id().to_owned());
  resolved.extend(declarations(agent.tools(), &agent_origin)?);
  for skill in agent.domain_skills() {
    let origin = DeclarationOrigin::Skill(skill.id().to_owned());
    resolved.extend(declarations(skill.tools(), &origin)?);
  }
  for skill in agent.platform_skills() {
    let origin = DeclarationOrigin::Skill(skill.id().to_owned());
    resolved.extend(declarations(skill.tools(), &origin)?);
  }
  Ok(resolved)
}

/// Collects every declaration in the platform, including every skill of every
/// agent whether loaded or not.
///
/// The order is platform declarations, then each agent's direct declarations,
/// then the domain and platform skills of each agent in configured order.
pub(crate) fn platform_declarations(
  platform_tools: &[String],
  agents: &[Agent],
) -> Result<Vec<ToolDeclaration>, DeclarationError> {
  let mut resolved =
    declarations(platform_tools, &DeclarationOrigin::Platform)?;
  for agent in agents {
    let origin = DeclarationOrigin::Agent(agent.id().to_owned());
    resolved.extend(declarations(agent.tools(), &origin)?);
    for skill in agent.domain_skills() {
      let origin = DeclarationOrigin::Skill(skill.id().to_owned());
      resolved.extend(declarations(skill.tools(), &origin)?);
    }
    for skill in agent.platform_skills() {
      let origin = DeclarationOrigin::Skill(skill.id().to_owned());
      resolved.extend(declarations(skill.tools(), &origin)?);
    }
  }
  Ok(resolved)
}

#[cfg(test)]
mod tests {
  use rstest::rstest;
  use schemars::JsonSchema;
  use serde::{Deserialize, Serialize};

  use super::*;
  use crate::{
    AgentBuilder, DomainSkillBuilder, PlatformSkillBuilder,
    tools::{
      ActivityTool, ToolContext, ToolFailure, activity_tool,
      registry::activity_pending,
    },
  };

  #[derive(Debug, Deserialize, JsonSchema)]
  #[expect(
    dead_code,
    reason = "the schema is built from field names, not values"
  )]
  struct EchoArgs {
    text: String,
  }

  #[derive(Debug, Serialize)]
  struct EchoOutput;

  #[derive(Debug, Serialize)]
  struct EchoError;

  macro_rules! echo_tool {
    ($tool:ident, $name:literal, $version:literal) => {
      struct $tool;

      #[activity_tool(
                                                  name = $name,
                                                  version = $version,
                                                  description = "Echo text.",
                                                  idempotency = "natural",
                                                  concurrency = safe
                                                )]
      impl ActivityTool for $tool {
        type Args = EchoArgs;
        type Output = EchoOutput;
        type Error = EchoError;

        async fn call(
          &self,
          ctx: &ToolContext,
          _args: EchoArgs,
        ) -> Result<EchoOutput, ToolFailure<EchoError>> {
          ctx.heartbeat().await?;
          Ok(EchoOutput)
        }
      }
    };
  }

  echo_tool!(PlatformTool, "platform_tool", "1.0.0");
  echo_tool!(AgentTool, "agent_tool", "1.0.0");
  echo_tool!(SharedTool, "shared", "1.0.0");
  echo_tool!(BetaOnlyTool, "beta_only", "1.0.0");
  echo_tool!(HiddenTool, "hidden", "1.0.0");
  echo_tool!(NaturalTool, "natural", "1.5.0");

  fn registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for pending in [
      activity_pending(PlatformTool),
      activity_pending(AgentTool),
      activity_pending(SharedTool),
      activity_pending(BetaOnlyTool),
      activity_pending(HiddenTool),
      activity_pending(NaturalTool),
    ] {
      registry.push_pending(pending);
    }
    registry.finalize().expect("test registry builds");
    registry
  }

  fn skill(id: &str, tools: &[&str]) -> crate::DomainSkill {
    DomainSkillBuilder::default()
      .id(id.to_owned())
      .title(id.to_owned())
      .description(id.to_owned())
      .instructions(id.to_owned())
      .version("1.0.0".to_owned())
      .tools(tools.iter().map(|tool| (*tool).to_owned()))
      .build()
      .expect("skill builds")
  }

  fn platform_skill(
    id: &str,
    tools: &[&str],
    always_load: bool,
  ) -> crate::PlatformSkill {
    PlatformSkillBuilder::default()
      .id(id.to_owned())
      .title(id.to_owned())
      .description(id.to_owned())
      .instructions(id.to_owned())
      .version("1.0.0".to_owned())
      .always_load(always_load)
      .tools(tools.iter().map(|tool| (*tool).to_owned()))
      .build()
      .expect("platform skill builds")
  }

  fn agent() -> Agent {
    AgentBuilder::default()
      .id("support".to_owned())
      .instructions("Use tools.".to_owned())
      .tools(["agent_tool"])
      .domain_skills(vec![
        skill("alpha", &["shared"]),
        skill("beta", &["shared", "beta_only"]),
        skill("unloaded", &["hidden"]),
      ])
      .platform_skills(vec![platform_skill("gamma", &["shared"], true)])
      .build()
      .expect("agent builds")
  }

  #[test]
  fn catalog_includes_every_skill_and_computes_enablement_and_hints() {
    let registry = registry();
    let platform_tools = vec!["platform_tool".to_owned()];
    let agent = agent();

    let catalog =
      ToolCatalog::resolve(&registry, &platform_tools, None, None, &agent)
        .expect("catalog resolves");

    let names: Vec<&str> =
      catalog.entries().iter().map(CatalogEntry::name).collect();
    assert_eq!(
      names,
      vec![
        "agent_tool",
        "beta_only",
        "hidden",
        "platform_tool",
        "shared"
      ]
    );
    for entry in catalog.entries() {
      let expected_enabled =
        matches!(entry.name(), "agent_tool" | "platform_tool" | "shared");
      assert_eq!(entry.enabled(), expected_enabled, "{}", entry.name());
    }
    let no_hints: &[String] = &[];
    assert_eq!(
      catalog
        .entry("platform_tool")
        .expect("platform tool")
        .skill_hints(),
      no_hints
    );
    assert_eq!(
      catalog
        .entry("agent_tool")
        .expect("agent tool")
        .skill_hints(),
      no_hints
    );
    assert_eq!(
      catalog.entry("shared").expect("shared").skill_hints(),
      ["alpha", "beta", "gamma"]
    );
    assert_eq!(
      catalog.entry("beta_only").expect("beta only").skill_hints(),
      ["beta"]
    );
    assert_eq!(
      catalog.entry("hidden").expect("hidden").skill_hints(),
      ["unloaded"]
    );

    let snapshot = catalog.into_snapshot();
    assert_eq!(snapshot.tools().len(), 5);
    let shared = snapshot.tool("shared").expect("shared in snapshot");
    assert!(shared.is_enabled());
    assert_eq!(shared.skill_hints(), vec!["alpha", "beta", "gamma"]);
    assert!(
      snapshot
        .tool("platform_tool")
        .expect("platform tool")
        .is_enabled()
    );
    assert!(!snapshot.tool("beta_only").expect("beta only").is_enabled());
  }

  #[rstest]
  #[case(true)]
  #[case(false)]
  fn skill_only_tool_enablement_follows_always_load_platform_skills(
    #[case] always_load: bool,
  ) {
    let registry = registry();
    let agent = AgentBuilder::default()
      .id("skill-loading".to_owned())
      .instructions("Use tools.".to_owned())
      .domain_skills(vec![skill("alpha", &["shared"])])
      .platform_skills(vec![platform_skill("gamma", &["shared"], always_load)])
      .build()
      .expect("agent builds");
    let catalog = ToolCatalog::resolve(&registry, &[], None, None, &agent)
      .expect("catalog resolves");

    assert_eq!(
      catalog.entry("shared").expect("shared").enabled(),
      always_load
    );
  }

  #[test]
  fn snapshots_resolve_per_agent_settings_and_keep_the_shared_instance() {
    let registry = registry();
    let platform_config = ToolConfig::default()
      .timeout("10s")
      .max_output("16KiB")
      .retries(4)
      .build()
      .expect("config valid");
    let first_agent = AgentBuilder::default()
      .id("first".to_owned())
      .instructions("First.".to_owned())
      .tools(["natural"])
      .tool_config(
        ToolConfig::default()
          .timeout("2s")
          .retries(2)
          .build()
          .expect("config valid"),
      )
      .tool_failure_policy(ToolFailurePolicy::Stop)
      .build()
      .expect("agent builds");
    let second_agent = AgentBuilder::default()
      .id("second".to_owned())
      .instructions("Second.".to_owned())
      .tools(["natural"])
      .build()
      .expect("agent builds");

    let first = ToolCatalog::resolve(
      &registry,
      &[],
      Some(&platform_config),
      Some(ToolFailurePolicy::Continue),
      &first_agent,
    )
    .expect("first resolves")
    .into_snapshot();
    let second = ToolCatalog::resolve(
      &registry,
      &[],
      Some(&platform_config),
      Some(ToolFailurePolicy::Continue),
      &second_agent,
    )
    .expect("second resolves")
    .into_snapshot();

    let first_tool = first.tool("natural").expect("first tool");
    let second_tool = second.tool("natural").expect("second tool");
    assert_eq!(first_tool.timeout(), Some(Duration::from_secs(2)));
    assert_eq!(first_tool.max_output(), 16 * 1024);
    assert_eq!(first_tool.retries(), Some(2));
    assert_eq!(second_tool.timeout(), Some(Duration::from_secs(10)));
    assert_eq!(second_tool.max_output(), 16 * 1024);
    assert_eq!(second_tool.retries(), Some(4));
    assert_eq!(first.failure_policy(), ToolFailurePolicy::Stop);
    assert_eq!(second.failure_policy(), ToolFailurePolicy::Continue);
    assert_eq!(first_tool.version(), Version::parse("1.5.0").unwrap());
    let entry_first = registry.get("natural").expect("registered");
    let entry_second = registry.get("natural").expect("registered again");
    assert!(std::sync::Arc::ptr_eq(entry_first, entry_second));
  }

  #[test]
  fn snapshots_default_missing_settings_to_the_platform_defaults() {
    let registry = registry();
    let agent = AgentBuilder::default()
      .id("defaults".to_owned())
      .instructions("Defaults.".to_owned())
      .tools(["natural"])
      .build()
      .expect("agent builds");
    let snapshot = ToolCatalog::resolve(&registry, &[], None, None, &agent)
      .expect("catalog resolves")
      .into_snapshot();
    let tool = snapshot.tool("natural").expect("natural tool");

    assert_eq!(
      tool.timeout(),
      Some(super::super::policy::DEFAULT_TOOL_TIMEOUT)
    );
    assert_eq!(
      tool.max_output(),
      super::super::policy::DEFAULT_TOOL_MAX_OUTPUT
    );
    assert_eq!(
      tool.retries(),
      Some(super::super::policy::DEFAULT_TOOL_RETRIES)
    );
  }

  #[test]
  fn snapshot_reports_unknown_declarations_with_their_origin() {
    let registry = registry();
    let agent = AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Instructions.".to_owned())
      .domain_skills(vec![skill("missing_skill", &["absent"])])
      .build()
      .expect("agent builds");

    let error = ToolCatalog::resolve(&registry, &[], None, None, &agent)
      .expect_err("unknown declared tool fails");

    assert!(matches!(error, CatalogError::UnknownTool { .. }));
    let rendered = error.to_string();
    assert!(rendered.contains("skill `missing_skill`"));
    assert!(rendered.contains("absent"));
  }

  #[test]
  fn snapshot_verification_rejects_missing_or_different_versions() {
    let registry = registry();
    let agent = AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("Instructions.".to_owned())
      .tools(["natural"])
      .build()
      .expect("agent builds");
    let snapshot = ToolCatalog::resolve(&registry, &[], None, None, &agent)
      .expect("catalog resolves")
      .into_snapshot();
    snapshot.verify_against(&registry).expect("versions match");

    let mut wrong = snapshot.clone();
    if let Some(tool) = wrong.tools.first_mut() {
      tool.version = Version::parse("1.4.0").expect("valid minor");
    }
    wrong
      .verify_against(&registry)
      .expect("same major with different minor is compatible");

    let mut wrong_major = snapshot.clone();
    if let Some(tool) = wrong_major.tools.first_mut() {
      tool.version = Version::parse("2.0.0").expect("valid major");
    }
    let error = wrong_major
      .verify_against(&registry)
      .expect_err("different major fails");
    assert!(matches!(error, RegistryError::VersionMismatch { .. }));

    let mut missing = snapshot;
    if let Some(tool) = missing.tools.first_mut() {
      tool.name = "missing".to_owned();
    }
    let error = missing
      .verify_against(&registry)
      .expect_err("missing tool fails");
    assert!(matches!(error, RegistryError::UnknownTool { .. }));
  }
}
