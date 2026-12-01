//! Construction of an agent runtime and its initial system message.
//!
//! The runtime combines the agent's instructions with its skill manager. Its
//! preamble is a Rig system message, kept separate from conversation history.
//!
//! The skill manager is a construction-time helper: it renders the catalog and
//! the always-loaded skills into the preamble and is dropped afterwards. The
//! runtime deliberately does not keep it, because nothing reads the skill
//! registry until skill loading is wired into the loop, and retaining it would
//! hold a second copy of every skill body per agent. When `load_skill` lands it
//! will rebuild the registry from the platform's agents.

use std::sync::Arc;

use rig_core::completion::Message;

use crate::{
  agent::types::Agent,
  skill::manager::{SkillManager, SkillPrompt},
};

/// Runtime state for one configured agent.
#[derive(Debug)]
pub(super) struct AgentRuntime {
  preamble: Arc<Message>,
}

impl AgentRuntime {
  /// Builds a runtime from an agent and its skill definitions.
  ///
  /// The agent is borrowed: only its instructions are copied, as the rendered
  /// skill prefix is prepended to them.
  #[must_use]
  pub(crate) fn from_agent(agent: &Agent) -> Self {
    let instructions = agent.instructions();
    let skill_manager =
      SkillManager::new(agent.platform_skills(), agent.domain_skills());
    let catalog = skill_manager.catalog_prompt();
    let mut content = String::with_capacity(
      prefix_len(catalog.as_ref(), skill_manager.bootstrap_prompts())
        .saturating_add(instructions.len()),
    );

    if let Some(catalog) = &catalog {
      content.push_str(catalog.as_str());
    }
    for prompt in skill_manager.bootstrap_prompts() {
      if !content.is_empty() {
        content.push_str("\n\n");
      }
      content.push_str(prompt.as_str());
    }
    if !content.is_empty() {
      content.push_str("\n\n");
    }
    content.push_str(instructions);

    Self {
      preamble: Arc::new(Message::system(content)),
    }
  }

  /// Borrows the initial system message prepared for Rig.
  pub(crate) const fn preamble(&self) -> &Arc<Message> {
    &self.preamble
  }

  /// Returns the initial system message for Rig or session storage.
  ///
  /// The message is moved when no other owner exists and cloned otherwise.
  ///
  /// The optional skill catalog comes first, followed by skills marked
  /// `always_load`, and the agent's instructions last. This message is not
  /// conversation history; wrap it with
  /// [`LogMessage::preamble`](crate::memory::session::LogMessage::preamble)
  /// when storing it.
  #[cfg_attr(
    not(test),
    expect(dead_code, reason = "kept as the owning form of the preamble")
  )]
  #[must_use]
  pub(crate) fn into_preamble(self) -> Message {
    Arc::unwrap_or_clone(self.preamble)
  }
}

/// Space the rendered skill prefix needs, separators included.
///
/// Every entry adds a `\n\n` separator, so one extra pair of bytes is reserved
/// when the prefix is not empty. Over-reserving is harmless: the goal is to
/// fill the preamble in a single allocation.
fn prefix_len(
  catalog: Option<&SkillPrompt>,
  bootstrap: &[SkillPrompt],
) -> usize {
  let catalog =
    catalog.map_or(0, |prompt| prompt.as_str().len().saturating_add(2));
  let bootstrap = bootstrap
    .iter()
    .map(|prompt| prompt.as_str().len().saturating_add(2))
    .fold(0, usize::saturating_add);

  catalog.saturating_add(bootstrap)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{
    AgentBuilder, DomainSkill, PlatformSkill,
    skill::types::{DomainSkillBuilder, PlatformSkillBuilder},
  };

  fn platform_skill(id: &str, always_load: bool) -> PlatformSkill {
    PlatformSkillBuilder::default()
      .id(id.to_owned())
      .title(format!("{id} title"))
      .description(format!("{id} description"))
      .instructions(format!("{id} instructions"))
      .version("1.0.0".to_owned())
      .always_load(always_load)
      .build()
      .expect("valid platform skill")
  }

  fn domain_skill(id: &str) -> DomainSkill {
    DomainSkillBuilder::default()
      .id(id.to_owned())
      .title(format!("{id} title"))
      .description(format!("{id} description"))
      .instructions(format!("{id} instructions"))
      .version("1.0.0".to_owned())
      .build()
      .expect("valid domain skill")
  }

  fn system_content(message: &Message) -> &str {
    let Message::System { content } = message else {
      panic!("expected a system message");
    };
    content
  }

  #[test]
  fn preamble_orders_catalog_bootstrap_and_agent_instructions() {
    let agent = AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("agent instructions".to_owned())
      .platform_skills(vec![
        platform_skill("catalog-skill", false),
        platform_skill("bootstrap-one", true),
        platform_skill("bootstrap-two", true),
      ])
      .domain_skills(vec![domain_skill("domain-skill")])
      .build()
      .expect("agent instructions are provided");
    let runtime = AgentRuntime::from_agent(&agent);
    let preamble = system_content(runtime.preamble().as_ref());

    let catalog = preamble
      .find("- id: catalog-skill")
      .expect("catalog comes first");
    let first_bootstrap = preamble
      .find("<skill id=\"bootstrap-one\"")
      .expect("first bootstrap skill is included");
    let second_bootstrap = preamble
      .find("<skill id=\"bootstrap-two\"")
      .expect("second bootstrap skill is included");
    let instructions = preamble
      .find("agent instructions")
      .expect("agent instructions are included");

    assert!(catalog < first_bootstrap);
    assert!(first_bootstrap < second_bootstrap);
    assert!(second_bootstrap < instructions);
    assert!(preamble.contains("- id: domain-skill"));
    assert!(!preamble.contains("<skill id=\"catalog-skill\""));
    assert!(!preamble.contains("<skill id=\"domain-skill\""));
  }

  #[test]
  fn preamble_without_skills_contains_only_instructions() {
    let agent = AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("only instructions".to_owned())
      .build()
      .expect("agent instructions are provided");
    let runtime = AgentRuntime::from_agent(&agent);

    assert_eq!(
      system_content(runtime.preamble().as_ref()),
      "only instructions"
    );
    assert_eq!(
      system_content(&runtime.into_preamble()),
      "only instructions"
    );
  }
}
