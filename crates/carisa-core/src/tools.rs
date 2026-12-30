//! Authoring, configuration, and contracts for Carisa tools.
//!
//! This module is the public facade for defining tools and declaring them on
//! platforms, agents, and skills. The attribute macros parse metadata, build
//! the schema from `Args`, and hide the bridge to the runtime.
//!
//! # Examples
//!
//! ## Activity tool
//!
//! In the example below, `idempotency = "key"` asks the tool to
//! deduplicate its external effect with `ctx.idempotency_key()`, which is the
//! same value on every retry of the call.
//!
//! ```rust
//! use carisa_core::tools::{
//!   activity_tool, ActivityTool, Concurrency, JsonSchema, ToolContext,
//!   ToolFailure,
//! };
//! use serde::Deserialize;
//!
//! #[derive(Deserialize, JsonSchema)]
//! struct SearchArgs {
//!   query: String,
//! }
//!
//! #[derive(serde::Serialize)]
//! struct SearchResponse {
//!   found: bool,
//! }
//!
//! #[derive(serde::Serialize)]
//! struct SearchError;
//!
//! struct SearchClient;
//!
//! struct SearchTool {
//!   client: SearchClient,
//! }
//!
//! #[activity_tool(
//!   name = "search",
//!   version = "1.2.0",
//!   description = "Search indexed documents.",
//!   timeout = "5s",       // 250ms | 5s | 2m | 1h
//!   max_output = "8KiB",  // 512B | 8KiB | 2MiB
//!   retries = 3,
//!   idempotency = "key",
//!   concurrency = classify_search,
//! )]
//! impl ActivityTool for SearchTool {
//!   type Args = SearchArgs;
//!   type Output = SearchResponse;
//!   type Error = SearchError;
//!
//!   async fn call(
//!     &self,
//!     ctx: &ToolContext,
//!     args: SearchArgs,
//!   ) -> Result<SearchResponse, ToolFailure<SearchError>> {
//!     let key = ctx.idempotency_key();
//!     ctx.heartbeat().await
//!       .map_err(ToolFailure::infrastructure)?;
//!     let _ = (key, args.query, &self.client);
//!     Ok(SearchResponse { found: true })
//!   }
//! }
//!
//! fn classify_search(args: &SearchArgs) -> Concurrency {
//!   if args.query.starts_with("private:") {
//!     Concurrency::Unsafe
//!   } else {
//!     Concurrency::Safe
//!   }
//! }
//! ```
//!
//! ## Workflow tool
//!
//! ```rust
//! use carisa_core::tools::{
//!   JsonSchema, ToolContext, ToolFailure, WorkflowTool, workflow_tool,
//! };
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Deserialize, JsonSchema)]
//! struct InvoiceArgs {
//!   invoice_id: String,
//!   lines: Vec<InvoiceLine>,
//! }
//!
//! #[derive(Deserialize, JsonSchema)]
//! struct InvoiceLine {
//!   amount: u32,
//! }
//!
//! #[derive(Deserialize, JsonSchema)]
//! struct InvoiceView {
//!   invoice_id: String,
//! }
//!
//! #[derive(Serialize, Deserialize)]
//! struct InvoiceDecision {
//!   requires_approval: bool,
//! }
//!
//! #[derive(Serialize)]
//! struct InvoiceReport {
//!   total: u32,
//!   detail: String,
//! }
//!
//! #[derive(Serialize)]
//! struct InvoiceError;
//!
//! struct InvoiceRepository;
//!
//! struct InvoiceTool {
//!   repository: std::sync::Arc<InvoiceRepository>,
//! }
//!
//! #[workflow_tool(
//!   name = "invoice_review",
//!   version = "2.1.0",
//!   description = "Review an invoice and materialize its report.",
//!   max_output = "32KiB", // 512B | 8KiB | 2MiB
//! )]
//! impl WorkflowTool for InvoiceTool {
//!   type Args = InvoiceArgs;
//!   type View = InvoiceView;
//!   type Decision = InvoiceDecision;
//!   type Output = InvoiceReport;
//!   type Error = InvoiceError;
//!
//!   fn decide(view: InvoiceView) -> InvoiceDecision {
//!     InvoiceDecision {
//!       requires_approval: view.invoice_id.starts_with("VIP-"),
//!     }
//!   }
//!
//!   async fn materialize(
//!     &self,
//!     _ctx: &ToolContext,
//!     args: InvoiceArgs,
//!     _decision: InvoiceDecision,
//!   ) -> Result<InvoiceReport, ToolFailure<InvoiceError>> {
//!     let _ = &self.repository;
//!     let total = args.lines.iter().map(|line| line.amount).sum();
//!     let detail = args
//!       .lines
//!       .iter()
//!       .map(|line| line.amount.to_string())
//!       .collect::<Vec<_>>()
//!       .join(",");
//!     // The complete report is stored by materialization even when it is
//!     // larger than the small decision bound; only its status returns.
//!     Ok(InvoiceReport { total, detail })
//!   }
//! }
//!
//! // A tool that only decides materializes a small value derived from the
//! // decision; its view and decision remain bounded.
//! struct ApprovalTool;
//!
//! #[workflow_tool(
//!   name = "invoice_approval",
//!   version = "1.0.0",
//!   description = "Decide whether an invoice needs approval.",
//! )]
//! impl WorkflowTool for ApprovalTool {
//!   type Args = InvoiceArgs;
//!   type View = InvoiceView;
//!   type Decision = InvoiceDecision;
//!   type Output = bool;
//!   type Error = InvoiceError;
//!
//!   fn decide(view: InvoiceView) -> InvoiceDecision {
//!     InvoiceDecision {
//!       requires_approval: view.invoice_id.starts_with("VIP-"),
//!     }
//!   }
//!
//!   fn materialize(
//!     &self,
//!     _ctx: &ToolContext,
//!     _args: InvoiceArgs,
//!     decision: InvoiceDecision,
//!   ) -> impl Future<Output = Result<bool, ToolFailure<InvoiceError>>> + Send
//!   {
//!     std::future::ready(Ok(decision.requires_approval))
//!   }
//! }
//! ```
//!
//! ## Complete example
//!
//! The following program declares and registers one activity tool and one
//! workflow tool, declares them on an agent and in a platform skill, builds
//! the platform, and reads the final answer from `AgentResult::final_message`.
//! It is `no_run` because it needs a Temporal server and a `runtime.json`
//! configuration file with providers and models, but it compiles using only
//! the public API. The projection of the final message is resolved by the
//! client result layer outside the workflow; the internal message identifier
//! never appears in the value returned to the user.
//!
//! ```rust,no_run
//! use std::sync::Arc;
//!
//! use carisa_core::memory::session::inmemory::InMemoryLogStorage;
//! use carisa_core::tools::{
//!   activity_tool, workflow_tool, ActivityTool, Concurrency, JsonSchema,
//!   ToolContext, ToolFailure, WorkflowTool,
//! };
//! use carisa_core::{
//!   AgentBuilder, AgentPlatformBuilder, AgentStatus, PlatformSkillBuilder,
//!   ToolConfig, ToolFailurePolicy,
//! };
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Deserialize, JsonSchema)]
//! struct SearchArgs {
//!   query: String,
//! }
//!
//! #[derive(Serialize)]
//! struct SearchOutput {
//!   summary: String,
//! }
//!
//! #[derive(Serialize)]
//! struct SearchError {
//!   code: String,
//! }
//!
//! struct SearchTool {
//!   client: SearchClient,
//! }
//!
//! struct SearchClient;
//!
//! #[activity_tool(
//!   name = "search",
//!   version = "1.0.0",
//!   description = "Search indexed documents.",
//!   max_output = "8KiB",
//!   idempotency = "key",
//!   concurrency = safe,
//! )]
//! impl ActivityTool for SearchTool {
//!   type Args = SearchArgs;
//!   type Output = SearchOutput;
//!   type Error = SearchError;
//!
//!   async fn call(
//!     &self,
//!     ctx: &ToolContext,
//!     args: SearchArgs,
//!   ) -> Result<SearchOutput, ToolFailure<SearchError>> {
//!     let _key = ctx.idempotency_key();
//!     let _ = &self.client;
//!     ctx.heartbeat().await?;
//!     Ok(SearchOutput { summary: args.query })
//!   }
//! }
//!
//! #[derive(Deserialize, JsonSchema)]
//! struct InvoiceArgs {
//!   invoice_id: String,
//!   lines: Vec<InvoiceLine>,
//! }
//!
//! #[derive(Deserialize, JsonSchema)]
//! struct InvoiceLine {
//!   amount: u32,
//! }
//!
//! #[derive(Deserialize, JsonSchema)]
//! struct InvoiceView {
//!   invoice_id: String,
//! }
//!
//! #[derive(Serialize, Deserialize)]
//! struct InvoiceDecision {
//!   requires_approval: bool,
//! }
//!
//! #[derive(Serialize)]
//! struct InvoiceReport {
//!   invoice_id: String,
//!   detail: String,
//! }
//!
//! #[derive(Serialize)]
//! struct InvoiceError;
//!
//! struct InvoiceTool;
//!
//! #[workflow_tool(
//!   name = "invoice_review",
//!   version = "2.1.0",
//!   description = "Review an invoice and store its full report.",
//!   max_output = "32KiB",
//! )]
//! impl WorkflowTool for InvoiceTool {
//!   type Args = InvoiceArgs;
//!   type View = InvoiceView;
//!   type Decision = InvoiceDecision;
//!   type Output = InvoiceReport;
//!   type Error = InvoiceError;
//!
//!   fn decide(view: InvoiceView) -> InvoiceDecision {
//!     InvoiceDecision {
//!       requires_approval: view.invoice_id.starts_with("VIP-"),
//!     }
//!   }
//!
//!   async fn materialize(
//!     &self,
//!     _ctx: &ToolContext,
//!     args: InvoiceArgs,
//!     decision: InvoiceDecision,
//!   ) -> Result<InvoiceReport, ToolFailure<InvoiceError>> {
//!     let _ = decision;
//!     // A large report is stored by materialization; only its status
//!     // returns to the workflow.
//!     let detail = "x".repeat(100_000);
//!     Ok(InvoiceReport {
//!       invoice_id: args.invoice_id,
//!       detail,
//!     })
//!   }
//! }
//!
//! async fn launch(
//!   client: &temporalio_client::Client,
//! ) -> Result<(), Box<dyn std::error::Error>> {
//!   let billing_skill = PlatformSkillBuilder::default()
//!     .id("billing".to_owned())
//!     .title("Billing".to_owned())
//!     .description("Review invoices.".to_owned())
//!     .instructions("Use invoice_review to review invoices.".to_owned())
//!     .version("1.0.0".to_owned())
//!     .always_load(true)
//!     .tools(["invoice_review"])
//!     .build()
//!     .expect("all skill fields are set");
//!
//!   let agent = AgentBuilder::default()
//!     .id("support".to_owned())
//!     .instructions("Use tools when needed.".to_owned())
//!     .tools(["search"])
//!     .platform_skills(vec![billing_skill])
//!     .tool_config(
//!       ToolConfig::default()
//!         .timeout("2s")
//!         .retries(2)
//!         .build()?,
//!     )
//!     .tool_failure_policy(ToolFailurePolicy::Stop)
//!     .build()
//!     .expect("all agent fields are set");
//!
//!   let platform = AgentPlatformBuilder::from_file("runtime.json")?
//!     .activity_tool(SearchTool { client: SearchClient })
//!     .workflow_tool(InvoiceTool)
//!     .tool_config(
//!       ToolConfig::default()
//!         .timeout("10s")
//!         .max_output("16KiB")
//!         .build()?,
//!     )
//!     .tool_failure_policy(ToolFailurePolicy::Continue)
//!     .agent(agent)
//!     .log_storage(Arc::new(InMemoryLogStorage::new()))
//!     .build()?;
//!
//!   for agent_loop in platform.run_all(client).await? {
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
//! # Concepts
//!
//! The four steps have distinct jobs and should not be confused:
//!
//! - **Concept: Tool.** A tool is an ordinary Rust struct whose fields are
//!   its dependencies; the author implements [`ActivityTool`] or
//!   [`WorkflowTool`] with typed arguments, output, and error.
//! - **Concept: Declare.** Names a tool in `.tools([...])` on a platform, an
//!   agent, or a skill. Declarations carry only the canonical name; they never
//!   carry an implementation or configuration.
//! - **Concept: Implement.** Writes a plain struct and an `impl ActivityTool`
//!   or `impl WorkflowTool` block annotated with `#[activity_tool(...)]` or
//!   `#[workflow_tool(...)]`. The struct's fields hold the clients or
//!   configuration the implementation uses.
//! - **Concept: Construct.** Builds that struct in Rust where the platform is
//!   assembled, for example `SearchTool { client }`.
//! - **Concept: Register.** Hands the constructed value to
//!   `.activity_tool(tool)` or `.workflow_tool(tool)` on
//!   `AgentPlatformBuilder`.
//!
//! # Behavior
//!
//! ## Platform, agent, and skill configuration
//!
//! The macros never discover or register tools globally. Declaring a name
//! without registering a matching implementation fails when the platform is
//! built.
//!
//! A platform is assembled from a configuration file or builder and carries
//! the runtime settings and the compiled tool registry:
//!
//! - Register each constructed implementation explicitly with
//!   `.activity_tool(tool)` or `.workflow_tool(tool)`. Each implementation is
//!   validated once while the platform is built, its schema and workflow
//!   projection are derived from the typed arguments, and one shared instance
//!   is created for every agent and skill that declares it. Registering two
//!   implementations with the same canonical name, or two majors under the
//!   same name, fails at that point.
//! - Declare tool names with `.tools([...])`. Platform declarations are
//!   always enabled; duplicate names are removed while keeping their first
//!   position.
//! - Set property defaults with `.tool_config(ToolConfig::default()...)`.
//!   Each level overrides only the properties it declares, so an unset
//!   property keeps falling through the cascade tool → agent → platform →
//!   default. The defaults are `timeout = "5s"`, `retries = 3`,
//!   `total_timeout = timeout × attempts`, `heartbeat = min(30 s, 80 % of
//!   timeout)`, and `max_output = "8KiB"`. Resolved tools validate
//!   `0 < heartbeat < timeout` and `total_timeout >= timeout`.
//! - Choose the failure policy with `.tool_failure_policy(...)`. It is a
//!   single choice, not a property cascade: an agent without a policy inherits
//!   the platform policy, an agent that declares one replaces the platform
//!   value completely for its own tools, and when neither declares one the
//!   default is `continue`.
//! - Agents declare tool names with `.tools([...])`, configure their own
//!   property defaults with `.tool_config(...)`, and attach skills through
//!   `.platform_skills(...)` and `.domain_skills(...)`.
//! - Skills (both platform and domain) declare tool names with `.tools([...])`.
//!   A platform skill marked `always_load` is loaded at the start of the turn
//!   and enables the tools declared only by it; other skills remain unloaded
//!   until skill loading exists.
//!
//! Tool declarations are resolved when the platform or agent is built. Every
//! declaration from the platform, its agents, and all their skills is
//! validated against the compiled registry at platform build: an unknown
//! name, invalid name, malformed tool default, or conflicting major fails
//! before any run starts instead of on the first model call. Each run then
//! freezes the exact compiled versions, effective settings, policy, and
//! enablement into an immutable snapshot; the worker checks the compiled
//! versions against that snapshot before using a definition or instance.
//! Persistent version locking between deployments is not part of this build
//! and only the major is compared; a range or automatic major selection is
//! never performed.
//!
//! ## Activity tools
//!
//! An activity tool runs in the worker under the resolved timeout, retry, and
//! output policy. The attribute requires `name`, `version`, `description`,
//! `idempotency`, and `concurrency`; `timeout`, `max_output`, and `retries`
//! are optional and resolve through tool → agent → platform → default (`5s`,
//! `8KiB`, `3`).
//!
//! `ToolFailure::Semantic(error)` stores the tool's own error type as the
//! complete result and returns it to the model. `ToolFailure::Infrastructure`
//! (including a failed `ctx.heartbeat()`) propagates to Temporal so the call
//! is retried according to the tool policy and, when exhausted, finalized as
//! a brief error result. `ToolContext` exposes the idempotency key, the
//! heartbeat, and an [`Emitter`](crate::stream::Emitter) bound to the call
//! via `ctx.emitter()`. The emitter fixes the call source, position,
//! attempt, deadline, and configured heartbeat and provides complete and
//! chunked emission; see the emitter guide on
//! [`Emitter`](crate::stream::Emitter) for configuration, effective window,
//! identifiers, and errors. The runtime emits heartbeats while the tool runs
//! and while the emitter waits or retries, in the same future. An emission
//! error the tool returns as `ToolFailure::Semantic` is stored as a semantic
//! result; the runtime never converts infrastructure and semantic failures
//! into each other. The author never names Temporal or Rig types.
//!
//! ## Metadata values
//!
//! Attribute literals and [`ToolConfig`] values share one syntax:
//!
//! - **Durations** (`timeout`, `total_timeout`, `heartbeat`): a positive
//!   integer followed by `ms` (milliseconds), `s` (seconds), `m` (minutes), or
//!   `h` (hours). Examples: `"250ms"`, `"5s"`, `"2m"`, `"1h"`. Units are
//!   case-sensitive and fractional or unitless values are rejected.
//! - **Sizes** (`max_output`): a positive integer followed by `B` (bytes),
//!   `KiB` (1024 bytes), or `MiB` (1024 KiB). Examples: `"512B"`, `"8KiB"`,
//!   `"2MiB"`. Units are case-sensitive; `"8kb"` and fractional values are
//!   rejected.
//! - **Retries** (`retries`): a positive integer (`1`, `3`, ...) giving the
//!   total attempt budget Temporal allows, including the first attempt. A
//!   non-idempotent tool always resolves one attempt and cannot declare more
//!   than one.
//! - **Idempotency**: `"natural"`, `"key"`, or `"none"`.
//! - **Concurrency**: `safe`, `unsafe`, or a function path.
//!
//! `timeout`, `total_timeout`, `heartbeat`, `max_output`, and `retries` may be
//! omitted; omitted metadata is unset, not zero, so the platform resolves it
//! property by property through tool → agent → platform → default (`5s`,
//! `timeout × attempts`, `min(30 s, 80 % timeout)`, `8KiB`, `3`). The same
//! properties can be set on `ToolConfig` at agent or platform level;
//! `total_timeout` and `heartbeat` remain activity-only properties. Any
//! computed metadata names a function path instead of
//! a literal. The concurrency classifier is the main case and runs per call in
//! the worker with the typed arguments; a dynamic metadata function that does
//! not depend on the call is evaluated once while the platform is built and
//! frozen as a small value in the snapshot.
//!
//! A `safe` declaration means the implementation is reentrant and may run
//! concurrently with another call from the same batch. Use `unsafe` for
//! implementations that must not overlap, or a classifier for arguments whose
//! concurrency class varies. For example, a mixed parallel block may execute
//! one `safe` call while isolating one `unsafe` call behind a barrier.
//!
//! ## Workflow tools
//!
//! A workflow tool separates a deterministic decision from materialization.
//! The declared view type selects the bounded projection the decision may
//! read; the decision is a small typed value; materialization receives the
//! full arguments, the decision, and a `ToolContext`, and returns the complete
//! output for storage. `decide` is pure and cannot emit; materialization can
//! emit complete or chunked messages through `ctx.emitter()`, bound to the
//! call source and heartbeat context. An emission error returned as
//! `ToolFailure::Semantic` is a model-visible result, not an infrastructure
//! retry; see the emitter guide on
//! [`Emitter`](crate::stream::Emitter) for configuration, effective window,
//! identifiers, and error handling. The workflow never receives arguments or
//! results, only the bounded view and the small decision.
//!
//! Materialization runs in an activity whose only write is the stored result.
//! It must not perform a non-idempotent external effect: if a tool needs such
//! an effect, implement it as an activity tool instead. Workflow tools are
//! always sequential barriers and never overlap another call, and they reject
//! activity-only metadata such as timeouts, retries, idempotency, or a
//! concurrency classifier.
//!
//! The declared `View` type determines the projection selectors and bounds:
//! the author lists the fields the decision may read in Rust and the runtime
//! projects only those fields into the bounded decision input (4 KiB). The
//! deterministic `decide` function must not read a clock, use randomness, or
//! touch the network, filesystem, or global mutable state. `materialize` runs
//! in an activity with the full arguments and the small decision, and its
//! only write is the stored result; workflow tools never accept activity
//! metadata such as timeouts, retries, idempotency, or a classifier. A
//! projection or decision that exceeds its type or size bound becomes a brief
//! semantic error result instead of entering Event History.
//!
//! ## Observable behavior
//!
//! Every tool declared on the platform, an agent, or any attached skill is
//! announced to the model, including disabled tools. Enablement only decides
//! whether a call may run:
//!
//! - A tool declared on the platform or directly on an agent is always
//!   enabled and its description carries no skill hints.
//! - A tool declared only by skills is enabled when at least one declaring
//!   skill is loaded at the start of the turn. Initially that means a
//!   platform skill with `always_load` set; domain skills and other platform
//!   skills stay disabled until skill loading exists. Its description lists
//!   every skill that declares it as a hint.
//!
//! A model turn that requests tools is one batch of one to many calls. The
//! arguments are fixed when the batch starts: no call consumes another call's
//! result, and results become visible only in the next model turn. The model
//! receives no signal about how the calls were batched. Contiguous
//! concurrency-safe activity calls run in one parallel group; unsafe activity
//! calls and every workflow tool are sequential barriers that separate
//! groups. A failure in a parallel group neither cancels its other members
//! nor activates the failure policy. Results are stored in the original call
//! order, not completion order. A single call uses the same batch path, and a
//! turn without calls ends the loop. The turn limit counts model turns across
//! tool cycles and is not reset when tools run.
//!
//! The failure policy is applied only to a non-successful barrier. With
//! `stop`, later calls are not executed and each receives an `omitted`
//! result; with `continue`, they still run. A precheck error or omitted call
//! never executes the tool and still produces a terminal result, so the next
//! model turn can continue. Infrastructure failures are retried by Temporal
//! under the tool policy; when retries are exhausted or a definitive
//! infrastructure failure occurs, finalization stores a brief terminal error
//! result before the workflow continues.
//!
//! The text the model sees for each terminal outcome is stable and compact:
//!
//! - Situation: Name not present in the run snapshot; stored status: `error`;
//!   text the model sees: `tool does not exist`.
//! - Situation: Tool disabled for this run; stored status: `error`; text the
//!   model sees: `tool is disabled`.
//! - Situation: Arguments fail the announced schema; stored status: `error`;
//!   text the model sees: `tool arguments are invalid`.
//! - Situation: Definitive infrastructure failure; stored status: `error`; text
//!   the model sees: `tool call failed`.
//! - Situation: Temporal retry budget exhausted; stored status:
//!   `retries_exhausted`; text the model sees: `tool retries exhausted`.
//! - Situation: Concurrency classifier failed; stored status: `error`; text the
//!   model sees: `tool concurrency classification failed`.
//! - Situation: Non-idempotent call may have started; stored status: `unknown`;
//!   text the model sees: `tool result unknown`.
//! - Situation: Non-idempotent call failed before starting; stored status:
//!   `not_executed`; text the model sees: `tool was not executed`.
//! - Situation: Omitted by the failure policy; stored status: `omitted`; text
//!   the model sees: `tool call omitted by policy`.
//! - Situation: Semantic tool error; stored status: `error`; text the model
//!   sees: The tool's own `Error` value.
//! - Situation: Successful call; stored status: `success`; text the model sees:
//!   The tool's output, truncated to `max_output`.
//!
//! A semantic error is the tool's serialized `Error` value and is stored
//! complete; the fixed texts above are used only when no semantic result
//! exists. A workflow projection or decision contract violation is reported
//! as `tool arguments are invalid` without calling materialization.
//!
//! ## Retries, idempotency, output limits, and versions
//!
//! The idempotency contract is declared by the tool and never inferred by the
//! workflow from arguments or results:
//!
//! - `natural`: repeating the call does not worsen the effect. Temporal uses
//!   the resolved retry budget and finalization stores a definitive error
//!   when exhausted.
//! - `key`: retries may happen, but the tool must deduplicate its external
//!   effect using `ctx.idempotency_key()`. The key is the same on every
//!   attempt of the call and is derived from the message and call identity;
//!   the workflow neither stores nor interprets it.
//! - `none`: the run allows a single attempt and disables Temporal retries
//!   (declaring more than one retry is a compile error). If the call fails
//!   after its start marker is recorded, the outcome is unknown and the model
//!   receives `tool result unknown`; if it fails before the start marker, the
//!   model receives `tool was not executed`.
//!
//! The resolved `max_output` limits only the copy projected to the model; a
//! result above the limit is truncated on a UTF-8 boundary with an explicit
//! truncation notice, while the complete result remains in storage and is
//! used for recovery and retries. The default limit is `8KiB`.
//!
//! Tool versions use `MAJOR.MINOR.PATCH`. Only a major change is
//! incompatible: the platform validation, the run snapshot, and the worker
//! compare the compiled major, while minor and patch differences are accepted.
//! There is no version range, automatic major selection, or persistent lock
//! between deployments in this build.
//!
//! ## Tool call journal and model history
//!
//! Each tool call is journaled in the session journal by message and call
//! identity, and its results are projected into the model history in call
//! order.
//!
//! ## Public surface
//!
//! Only what a consumer writes to configure a platform, declare tools, and
//! implement a tool is public: builders and setters, the attribute macros, the
//! authoring traits, typed failures, and the runtime enums that appear in
//! their signatures. Canonical names, descriptors, catalogs, snapshots,
//! registries, planning, call states, journal payloads, and activity
//! contracts remain private to this module or crate-internal. Keeping them out
//! of the public API lets consumers upgrade without depending on Temporal,
//! storage, or scheduling internals, and lets the implementation evolve
//! without breaking authored tools. Public signatures only mention the
//! authoring contracts and builders.

// Internal tool execution, finalization, and workflow control operations.
pub(crate) mod activities;
// Pure batch planner and per-call execution states.
pub(crate) mod batch;
// Tool catalog, enablement rules, skill hints, and run snapshots.
pub(crate) mod catalog;
// Name-only tool declarations and their originating scope.
pub(crate) mod declaration;
// Tool definitions, argument validation, and workflow projections.
pub(crate) mod definition;
// Redis tool-flow tests build typed execution inputs outside this module.
#[cfg(test)]
pub(crate) use descriptor::Version;

// Canonical tool names, versions, and compatibility primitives.
mod descriptor;
// Authoring contracts for activity and workflow tools.
mod implementation;
// Tool metadata and authoring enums used by tool contracts.
mod metadata;
// Tool defaults, failure policy, and effective-value cascade.
mod policy;
// Platform-local tool registry with descriptors and instances.
pub(crate) mod registry;
// Tool call journal records and model-facing result projection.
pub(crate) mod store;
// Workflow tool contract bridge and block execution.
pub(crate) mod workflow_runtime;

pub(crate) use metadata::{ConcurrencySpec, ToolKind};

pub use carisa_tools_macros::{activity_tool, workflow_tool};
pub use implementation::{
  ActivityTool, ToolContext, ToolFailure, ToolInfrastructureError, WorkflowTool,
};
pub use metadata::{Concurrency, Idempotency};
pub use policy::{ToolConfig, ToolConfigError, ToolFailurePolicy};
pub use schemars::JsonSchema;
