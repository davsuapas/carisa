//! Construction of an agent runtime: model, preamble, and streaming.
//!
//! The runtime combines the agent's instructions with its skill manager and
//! holds the completion model the worker built for that agent. Its preamble
//! is a Rig system message, kept separate from conversation history; every
//! request inserts it once ahead of the stored messages.
//!
//! # Behavior
//!
//! ## Skill manager
//!
//! The skill manager is a construction-time helper: it renders the catalog
//! and the always-loaded skills into the preamble and is dropped afterwards.
//! The runtime deliberately does not keep it, because nothing reads the
//! skill registry until skill loading is wired into the loop, and retaining
//! it would hold a second copy of every skill body per agent. When
//! `load_skill` lands it will rebuild the registry from the platform's
//! agents.
//!
//! ## Completion model
//!
//! The model is stored erased to [`Completion`], so the worker can inject
//! either a configured provider model or a scripted test model without the
//! rest of the crate naming a concrete rig wire.

use std::sync::Arc;

use rig_core::{
  completion::{Message, ToolDefinition},
  driver::DynModel,
  error::ProviderError,
  operation::Completion,
  streaming::Streamed,
};

use crate::{
  agent::{config::Generation, connect::request_with_history, types::Agent},
  skill::manager::{SkillManager, SkillPrompt},
};

/// Runtime state for one configured agent.
#[derive(Debug)]
pub(super) struct AgentRuntime {
  model: DynModel<Completion>,
  preamble: Arc<Message>,
  generation: Generation,
}

impl AgentRuntime {
  /// Builds a runtime from an agent, its completion model, and the resolved
  /// generation settings.
  ///
  /// The agent is borrowed: only its instructions and skills are rendered into
  /// the preamble.
  pub(crate) fn new(
    agent: &Agent,
    model: DynModel<Completion>,
    generation: Generation,
  ) -> Self {
    Self {
      model,
      preamble: render_preamble(agent),
      generation,
    }
  }

  /// Borrows the initial system message prepared for Rig.
  pub(crate) const fn preamble(&self) -> &Arc<Message> {
    &self.preamble
  }

  /// Opens a streamed LLM completion for `history`.
  ///
  /// The request contains the preamble once, as the leading system message,
  /// followed by the stored conversation. The history is validated before it
  /// is sent so an empty or malformed turn fails without contacting the
  /// provider.
  ///
  /// # Errors
  ///
  /// [`ProviderError`] when the request has no content, the model refuses a
  /// configured option, or the transport cannot open the stream.
  #[expect(
    clippy::result_large_err,
    reason = "rig's ProviderError is the boundary error and boxing it here \
              would only move the allocation to every caller"
  )]
  pub(crate) fn stream_llm(
    &self,
    history: Vec<Message>,
    tools: Vec<ToolDefinition>,
  ) -> Result<Streamed<Completion>, ProviderError> {
    let request = request_with_history(
      &self.generation,
      self.preamble.as_ref(),
      history,
      tools,
    );
    request.validate_message_content()?;

    self.model.stream(request)
  }
}

/// Renders the agent preamble.
///
/// The optional skill catalog comes first, followed by skills marked
/// `always_load`, and the agent's instructions last. This message is not
/// conversation history; wrap it with
/// [`LogMessage::preamble`](crate::memory::session::LogMessage::preamble)
/// when storing it.
pub(super) fn render_preamble(agent: &Agent) -> Arc<Message> {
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

  Arc::new(Message::system(content))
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
  use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};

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

  fn test_agent() -> Agent {
    AgentBuilder::default()
      .id("agent".to_owned())
      .instructions("agent instructions".to_owned())
      .build()
      .expect("agent instructions are provided")
  }

  fn streamed_model(turns: usize) -> MockCompletionModel {
    MockCompletionModel::from_stream_turns(
      std::iter::repeat_with(Vec::<MockStreamEvent>::new).take(turns),
    )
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
    let preamble = render_preamble(&agent);
    let preamble = system_content(preamble.as_ref());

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
    let agent = test_agent();
    let preamble = render_preamble(&agent);

    assert_eq!(system_content(preamble.as_ref()), "agent instructions");
  }

  #[test]
  fn request_has_one_system_message_then_the_history() {
    let agent = test_agent();
    let model = streamed_model(1);
    let runtime =
      AgentRuntime::new(&agent, model.clone().erase(), Generation::default());

    runtime
      .stream_llm(vec![Message::user("hello")], Vec::new())
      .expect("the stream opens");

    let requests = model.requests();
    let request = requests.first().expect("one request was recorded");
    assert_eq!(request.chat_history.len(), 2);
    assert_eq!(
      system_content(request.chat_history.first().expect("system first")),
      "agent instructions"
    );
    assert_eq!(
      request.chat_history.get(1).map(AsRef::as_ref),
      Some(&Message::user("hello"))
    );
  }

  #[test]
  fn every_request_has_exactly_one_system_message() {
    let agent = test_agent();
    let model = streamed_model(2);
    let runtime =
      AgentRuntime::new(&agent, model.clone().erase(), Generation::default());

    runtime
      .stream_llm(vec![Message::user("first")], Vec::new())
      .expect("the first stream opens");
    runtime
      .stream_llm(
        vec![Message::user("first"), Message::user("second")],
        Vec::new(),
      )
      .expect("the second stream opens");

    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
      let system_count = request
        .chat_history
        .iter()
        .filter(|message| matches!(message.as_ref(), Message::System { .. }))
        .count();
      assert_eq!(system_count, 1);
    }
    assert_eq!(
      requests
        .iter()
        .map(|request| request.chat_history.len())
        .collect::<Vec<_>>(),
      vec![2, 2],
      "consecutive user messages are shaped into one message"
    );
  }

  #[test]
  fn empty_history_still_carries_the_preamble() {
    let agent = test_agent();
    let model = streamed_model(1);
    let runtime =
      AgentRuntime::new(&agent, model.clone().erase(), Generation::default());

    runtime
      .stream_llm(Vec::new(), Vec::new())
      .expect("the stream opens");

    let requests = model.requests();
    let request = requests.first().expect("one request was recorded");
    assert_eq!(request.chat_history.len(), 1);
    assert!(matches!(
      request.chat_history.first().map(AsRef::as_ref),
      Some(Message::System { .. })
    ));
  }
}
