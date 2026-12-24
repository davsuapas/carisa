use std::sync::Arc;

use carisa_core::agent::{Model, Provider, ProviderId, WorkflowError};
use carisa_core::memory::session::inmemory::InMemoryLogStorage;
use carisa_core::{
  AgentBuilder, AgentPlatformBuilder, AgentResult, AgentStatus,
  PlatformSkillBuilder, ToolConfig, ToolFailurePolicy, UsageSummary,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
  let skill = PlatformSkillBuilder::default()
    .id("billing".to_owned())
    .title("Billing".to_owned())
    .description("Review invoices.".to_owned())
    .instructions("Use invoice_review.".to_owned())
    .version("1.0.0".to_owned())
    .always_load(true)
    .build()?;

  let agent = AgentBuilder::default()
    .id("support".to_owned())
    .instructions("Use tools.".to_owned())
    .model("test-model")
    .platform_skills(vec![skill])
    .tool_config(
      ToolConfig::default()
        .timeout("2s")
        .max_output("8KiB")
        .retries(2)
        .build()?,
    )
    .tool_failure_policy(ToolFailurePolicy::Stop)
    .build()?;

  let platform = AgentPlatformBuilder::new(Arc::new(InMemoryLogStorage::new()))
    .providers([Provider::new("ollama", ProviderId::resolve("ollama/openai")?, None)])
    .models([Model::new("test-model", "ollama")])
    .tool_config(
      ToolConfig::default()
        .timeout("10s")
        .max_output("16KiB")
        .build()?,
    )
    .tool_failure_policy(ToolFailurePolicy::Continue)
    .agent(agent)
    .build()?;

  let result: AgentResult = serde_json::from_value(serde_json::json!({
    "status": "stopped",
    "usage": {},
    "iterations": 1,
    "final_message": {"text": "answer"},
    "failure": null
  }))?;
  assert_eq!(result.status, AgentStatus::Stopped);
  if let Some(message) = &result.final_message {
    let _: &str = &message.text;
  }
  let _usage: UsageSummary = result.usage;
  let _ = platform.agents();

  let error: WorkflowError = WorkflowError::FinalMessage {
    agent_id: "support".to_owned(),
    reason: "stored message unavailable".to_owned(),
  };
  let _ = error.to_string();

  Ok(())
}
