#![allow(unused_imports)]
use carisa_core::tools::{
  ActivityTool, JsonSchema, ToolContext, ToolFailure, activity_tool,
};
use serde::Deserialize;

#[derive(Deserialize, JsonSchema)]
struct Args;

struct Tool;

#[activity_tool(
  name = "search",
  version = "1.0.0",
  description = "Search.",
  retries = 999999999999999999999,
  idempotency = "natural",
  concurrency = safe
)]
impl ActivityTool for Tool {
  type Args = Args;
  type Output = ();
  type Error = ();

  async fn call(
    &self,
    _ctx: &ToolContext,
    _args: Args,
  ) -> Result<(), ToolFailure<()>> {
    Ok(())
  }
}

fn main() {}
