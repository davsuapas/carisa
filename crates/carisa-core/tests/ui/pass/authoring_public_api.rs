use carisa_core::tools::{
  ActivityTool, Concurrency, JsonSchema, ToolContext, ToolFailure,
  WorkflowTool, activity_tool, workflow_tool,
};
use serde::{Deserialize, Serialize};

#[derive(Deserialize, JsonSchema)]
struct SearchArgs {
  query: String,
}

#[derive(Serialize)]
struct SearchOutput;

#[derive(Serialize)]
struct SearchError;

struct SearchTool;

#[activity_tool(
  name = "search",
  version = "1.0.0",
  description = "Search.",
  idempotency = "key",
  concurrency = classify_search
)]
impl ActivityTool for SearchTool {
  type Args = SearchArgs;
  type Output = SearchOutput;
  type Error = SearchError;

  async fn call(
    &self,
    ctx: &ToolContext,
    _args: SearchArgs,
  ) -> Result<SearchOutput, ToolFailure<SearchError>> {
    let _ = ctx.idempotency_key();
    Ok(SearchOutput)
  }
}

fn classify_search(args: &SearchArgs) -> Concurrency {
  if args.query.is_empty() {
    Concurrency::Unsafe
  } else {
    Concurrency::Safe
  }
}

#[derive(Deserialize, JsonSchema)]
struct InvoiceArgs {
  invoice_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct InvoiceView {
  invoice_id: String,
}

#[derive(Serialize, Deserialize)]
struct InvoiceDecision {
  requires_approval: bool,
}

struct InvoiceTool;

#[workflow_tool(
  name = "invoice_review",
  version = "1.0.0",
  description = "Review an invoice."
)]
impl WorkflowTool for InvoiceTool {
  type Args = InvoiceArgs;
  type View = InvoiceView;
  type Decision = InvoiceDecision;
  type Output = ();
  type Error = ();

  fn decide(view: InvoiceView) -> InvoiceDecision {
    InvoiceDecision {
      requires_approval: view.invoice_id.starts_with("VIP-"),
    }
  }

  fn materialize(
    &self,
    _ctx: &ToolContext,
    _args: InvoiceArgs,
    _decision: InvoiceDecision,
  ) -> impl Future<Output = Result<(), ToolFailure<()>>> + Send {
    std::future::ready(Ok(()))
  }
}

fn main() {
  let _ = SearchTool;
  let _ = InvoiceTool;
}
