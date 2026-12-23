#![allow(unused_imports)]
use carisa_core::tools::{JsonSchema, ToolFailure, WorkflowTool, workflow_tool};
use serde::{Deserialize, Serialize};

#[derive(Deserialize, JsonSchema)]
struct Args;

#[derive(Deserialize, JsonSchema)]
struct View;

#[derive(Serialize, Deserialize)]
struct Decision;

struct Tool;

fn classify(_args: &Args) -> carisa_core::tools::Concurrency {
  carisa_core::tools::Concurrency::Safe
}

#[workflow_tool(
  name = "review",
  version = "1.0.0",
  description = "Review.",
  concurrency = classify
)]
impl WorkflowTool for Tool {
  type Args = Args;
  type View = View;
  type Decision = Decision;
  type Output = ();
  type Error = ();

  fn decide(_view: View) -> Decision {
    Decision
  }

  fn materialize(
    &self,
    _args: Args,
    _decision: Decision,
  ) -> impl Future<Output = Result<(), ToolFailure<()>>> + Send {
    std::future::ready(Ok(()))
  }
}

fn main() {}
