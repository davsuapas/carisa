//! Transport-independent output channel for complete and chunked messages.
//!
//! [`MessageSink`] is the only external boundary. An [`Emitter`] wraps a
//! sink, fixes the [`Source`] from the execution context, derives
//! deterministic identifiers, and retries complete messages or ordered
//! chunked streams within an activity-bounded window. A chunked stream is
//! prepared with [`Emitter::stream`] and opened with
//! [`StreamEmitter::start`], yielding a [`StartedStream`] for `Delta` chunks
//! and one terminal close.
//!
//! # Examples
//!
//! ## Sink consumer
//!
//! The test sink below simulates confirmation, retryable and permanent
//! failures, and deduplication; recording an envelope and returning
//! `Retryable` simulates a lost confirmation.
//!
//! ```rust
//! use std::{
//!   collections::HashSet,
//!   sync::{Arc, Mutex},
//! };
//!
//! use async_trait::async_trait;
//! use carisa_core::stream::{Envelope, EventId, MessageSink, SendError};
//!
//! #[derive(Default)]
//! struct TestSinkState {
//!   received: Vec<Envelope>,
//!   seen: HashSet<EventId>,
//!   fail_next: bool,
//!   reject_next: bool,
//! }
//!
//! #[derive(Clone, Default)]
//! struct TestSink {
//!   state: Arc<Mutex<TestSinkState>>,
//! }
//!
//! #[async_trait]
//! impl MessageSink for TestSink {
//!   async fn send(&self, envelope: &Envelope) -> Result<(), SendError> {
//!     let Ok(mut state) = self.state.lock() else {
//!       return Err(SendError::Retryable {
//!         message: "test sink lock poisoned".to_owned(),
//!       });
//!     };
//!     if state.fail_next {
//!       state.fail_next = false;
//!       return Err(SendError::Retryable {
//!         message: "transient test failure".to_owned(),
//!       });
//!     }
//!     if state.reject_next {
//!       state.reject_next = false;
//!       return Err(SendError::Permanent {
//!         message: "permanent rejection".to_owned(),
//!       });
//!     }
//!     if state.seen.insert(envelope.event_id().clone()) {
//!       state.received.push(envelope.clone());
//!     }
//!     Ok(())
//!   }
//! }
//! ```
//!
//! ## Configure platform and stream
//!
//! ```rust
//! use std::sync::Arc;
//!
//! use carisa_core::agent::{Model, Provider, ProviderId};
//! use carisa_core::memory::session::inmemory::InMemoryLogStorage;
//! use carisa_core::stream::{MessageSink, StreamConfigBuilder};
//! use carisa_core::AgentPlatformBuilder;
//!
//! fn configure_platform(
//!   sink: Arc<dyn MessageSink>,
//! ) -> Result<(), Box<dyn std::error::Error>> {
//!   let stream = StreamConfigBuilder::default()
//!     .window_ms(5_000)
//!     .initial_wait_ms(100)
//!     .backoff_factor(2.0)
//!     .max_wait_ms(2_000)
//!     .kind_windows_ms(std::collections::BTreeMap::from([(
//!       "tool.progress".to_owned(),
//!       10_000,
//!     )]))
//!     .build()
//!     .expect("all stream fields have defaults");
//!
//!   let platform =
//!     AgentPlatformBuilder::new(Arc::new(InMemoryLogStorage::new()))
//!       .providers([Provider::new(
//!         "ollama",
//!         ProviderId::resolve("ollama")?,
//!         None,
//!       )])
//!       .models([Model::new("llama3.2", "ollama")])
//!       .message_sink(sink)
//!       .stream_config(stream)
//!       .build()?;
//!
//!   assert_eq!(platform.stream().window().millis(), 5_000);
//!   assert_eq!(
//!     platform.stream().window_for("tool.progress").millis(),
//!     10_000
//!   );
//!   Ok(())
//! }
//! ```
//!
//! ## Workflow context
//!
//! ```rust,ignore
//! // Internal workflow context (compile-checked by workflow tests).
//! let emission_id = ids.next(now_ms, entropy).expect("ULID fits");
//! let input = build_publish_input(
//!   Source::new(agent_id, session_id),
//!   emission_id,
//!   "system.ready",
//!   serde_json::json!({ "ready": true }),
//!   now_ms,
//!   EmitOptions::new(),
//!   &resolved_stream,
//! );
//! let publish_options = publish_activity_options(&resolved_publish);
//! ctx.execute_activity(EmitActivities::publish, input, publish_options)
//!   .await?;
//! ```
//!
//! ## Tool example
//!
//! A tool emits a complete message and a chunked stream from its call
//! context; `finish()` sends `End` and `fail(description)` attempts a
//! best-effort `Error` close:
//!
//! ```rust
//! use carisa_core::stream::{EmitError, EmitOptions, StreamOptions};
//! use carisa_core::tools::{
//!   activity_tool, ActivityTool, Concurrency, JsonSchema, ToolContext,
//!   ToolFailure,
//! };
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Deserialize, JsonSchema)]
//! struct ReportArgs {
//!   topic: String,
//! }
//!
//! #[derive(Serialize)]
//! struct ReportOutput;
//!
//! struct ReportTool;
//!
//! #[activity_tool(
//!   name = "report",
//!   version = "1.0.0",
//!   description = "Emit a report as a message and a stream.",
//!   idempotency = "natural",
//!   concurrency = safe,
//! )]
//! impl ActivityTool for ReportTool {
//!   type Args = ReportArgs;
//!   type Output = ReportOutput;
//!   type Error = EmitError;
//!
//!   async fn call(
//!     &self,
//!     ctx: &ToolContext,
//!     args: ReportArgs,
//!   ) -> Result<ReportOutput, ToolFailure<EmitError>> {
//!     ctx
//!       .emitter()
//!       .emit(
//!         "report.started",
//!         serde_json::json!({ "topic": args.topic }),
//!         EmitOptions::new(),
//!       )
//!       .await?;
//!     let mut stream = ctx
//!       .emitter()
//!       .stream("report.body", Some(&args.topic), StreamOptions::new())
//!       .start()
//!       .await?;
//!     stream.delta("First part").await?;
//!     stream.delta("Second part").await?;
//!     stream.finish().await?;
//!     Ok(ReportOutput)
//!   }
//! }
//! ```
//!
//! Register the tool with `AgentPlatformBuilder::activity_tool`. Workflow
//! tools follow the same emission API in `materialize`.
//!
//! # Concepts
//!
//! Read these before changing the module; type docs describe each contract.
//!
//! - **Concept: Envelope.** Common message with deterministic `event_id`,
//!   fixed [`Source`], optional [`Chunk`], opaque `labels`, and typed `body`.
//! - **Concept: Source.** `agent_id` and `session_id`; platforms have no
//!   identity in messages.
//! - **Concept: Logical position.** Deterministic workflow emission identifier
//!   or activity `message_id` and optional `call_id`.
//! - **Concept: Effective window.** Configured window bounded by the activity
//!   deadline minus `min(5 s, max(1 s, 10 % of start_to_close))`; it is a
//!   duration, not an attempt count, and the margin is not configurable.
//! - **Concept: Attempt.** Ordered pair `(activity attempt, local generation)`;
//!   receivers discard chunks of older attempts.
//! - **Concept: Unconfirmed send.** [`EmitError::Unconfirmed`]; the message may
//!   have arrived and lost confirmation, and the emitter does not retain it.
//!
//! # Behavior
//!
//! ## Configuration by scope
//!
//! Tools inherit `timeout`, `total_timeout`, `heartbeat`, and `retries`; LLM,
//! publishing, and stream are platform only; derived heartbeat interval, SDK
//! throttle, and margin are fixed.
//!
//! ## Delivery and duplicates
//!
//! Retries may duplicate; receivers deduplicate by `event_id`. After
//! confirmation, delivery belongs to the bus.
//!
//! ## Ordered streams
//!
//! Chunks of one `stream_id` confirm in order with per-chunk windows; a failed
//! chunk blocks content and `End`, and only a confirmed `End` completes a
//! stream.
//!
//! ## No-op sink
//!
//! Platforms without a sink accept and discard emissions.
//!
//! ## Message kinds and formats
//!
//! `kind` is open text chosen at emission time; there is no closed enum or
//! central kind registry. Sinks must tolerate unknown kinds and route with
//! `kind`, `source`, `correlation_id`, and `labels` without parsing `body`.
//! The core defines these concrete kinds:
//!
//! | Kind | Origin | Form | Body |
//! | --- | --- | --- | --- |
//! | `llm.text` | LLM | Stream | `Delta`: string; `Start`/`End`: `null` |
//! | `llm.reasoning` | LLM | Stream | same as `llm.text`, reasoning |
//!
//! In `llm.text` and `llm.reasoning`, `Delta` carries a JSON string fragment,
//! `Start` and `End` carry `null`, and `Error` carries a JSON string
//! description; both use `schema_version = 1`. No other concrete kinds are
//! defined by the core: tools, workflow system events, and application code
//! choose their own open kinds when calling [`Emitter::emit`] or
//! [`Emitter::stream`]. The kinds used in examples (`tool.progress`,
//! `tool.report`, `report.started`, `report.body`, `system.ready`) are
//! illustrative, not reserved. Their `body` is any serialized JSON value and
//! its version travels in `schema_version` (default `1`).
//!
//! Kinds themselves are not registered or restricted by configuration. The
//! platform can configure a retry window per kind with
//! `stream.kind_windows_ms` in JSON or
//! [`StreamConfigBuilder::kind_windows_ms`], and one emission can override
//! its window with [`EmitOptions::window`] or [`StreamOptions::window`].
//! Unknown kinds use the platform's default window.
//!
//! ## Sink contract
//!
//! Implement [`MessageSink`] with `#[async_trait]`. Return `Ok(())` only when
//! the connected system confirmed acceptance according to its durability
//! configuration; a local buffer is not confirmation. Use
//! [`SendError::Retryable`] when a later attempt may confirm and
//! [`SendError::Permanent`] when retrying cannot help; the core never inspects
//! transport details. Preserve chunk order per `stream_id` and use it as the
//! partition key when the transport supports it. Keep internal sink retries
//! bounded by the emitter window.
//!
//! The envelope carries `spec_version` (1), `event_id`, open `kind`,
//! `schema_version` (default 1), `occurred_at` in Unix epoch milliseconds,
//! [`Source`], `correlation_id` (default `session_id`), typed [`Link`]s,
//! optional [`Chunk`], opaque `labels`, and `body`. Routers can use `kind`,
//! `source`, `correlation_id`, and `labels` without parsing `body`. Receivers
//! deduplicate by `event_id`, reconstruct streams by `stream_id` and
//! `attempt`, and treat a stream without a confirmed `End` as incomplete.
//!
//! ## Emitter configuration
//!
//! [`Emitter`] is cheap to clone, `Send + Sync`, bound to one execution
//! context and one sink, and constructed only by the runtime. The platform
//! accepts the shared sink with `AgentPlatformBuilder::message_sink` and the
//! retry policy with `AgentPlatformBuilder::stream_config` or the `stream`
//! JSON section. Defaults are a `30 s` maximum window, `100 ms` initial wait,
//! `2.0` backoff factor, and `10 s` maximum wait; per-kind windows and
//! per-emission [`EmitOptions::window`] or [`StreamOptions::window`] override
//! the window as a maximum. LLM (`600 s` / `60 s`) and publishing
//! (`maximum stream window + 5 s`, `heartbeat = min(20 s, start_to_close /
//! 2)`) are platform-only; tools inherit settings through tool, agent,
//! platform, and default (`timeout = 5 s`, `retries = 3`, `total_timeout =
//! timeout × attempts`, `heartbeat = min(30 s, 80 % of timeout)`).
//!
//! ## Contexts
//!
//! - **Runtime and activities:** `AgentPlatform::worker_options` injects the
//!   shared channel into LLM, tool, and publishing activities. Each activity
//!   builds its emitter with the fixed source, logical position, activity
//!   attempt, clock, deadline, `start_to_close`, and heartbeat. The LLM
//!   activity streams text and reasoning internally.
//! - **Workflow:** no I/O and no sink-backed emitter in the workflow. It
//!   decides the complete message, uses the shared replay-safe ULID cursor
//!   for its emission position and workflow time for `occurred_at`, and
//!   delegates to a publish activity with the retry policy snapshot and
//!   per-kind window. That activity only applies the effective window,
//!   heartbeat, and retries; an `EmitError` becomes a non-retryable failure.
//!   System-event failures are logged without the body and the loop continues.
//! - **User tools:** [`ActivityTool`](crate::tools::ActivityTool) emits in
//!   `call` and [`WorkflowTool`](crate::tools::WorkflowTool) emits in
//!   `materialize`; both receive [`ToolContext`](crate::tools::ToolContext),
//!   whose [`emitter`](crate::tools::ToolContext::emitter) is bound to the
//!   call source, position, attempt, deadline, and heartbeat. A workflow
//!   tool's `decide` is pure and cannot emit. Return an [`EmitError`] as
//!   `ToolFailure::Semantic` (`ToolFailure::from(error)`) to make an
//!   unconfirmed send a model-visible result instead of an infrastructure
//!   retry. `ToolFailure::from(error)` converts `Unconfirmed` into `Semantic`;
//!   `Heartbeat` and `IdentityExhausted` remain `Infrastructure`.
//!
//! ## Emission options
//!
//! [`EmitOptions`] and [`StreamOptions`] accept optional `key`,
//! `schema_version`, `correlation_id`, `links`, `labels`, and `window`;
//! `source` and `occurred_at` are fixed by the runtime.
//!
//! ## Effective window and errors
//!
//! Every send, complete or chunked, computes the effective deadline as the
//! earlier of the configured window deadline and the activity deadline minus
//! `min(5 s, max(1 s, 10 % of start_to_close))`. With no useful budget, the
//! send is not started and returns [`EmitError::Unconfirmed`] with
//! [`EmitCause::BudgetExhausted`] before Temporal can cancel the activity.
//! Serialization and permanent sink failures return immediately without
//! retrying; retryable sink failures back off until the effective deadline
//! with the same `event_id`. A terminal failure logs correlation identifiers
//! and the classification only, never the body. [`EmitError::Heartbeat`]
//! reports an infrastructure heartbeat failure separately.
//!
//! Unconfirmed at a tool becomes a semantic result if the tool returns it as
//! `ToolFailure::Semantic`; an unconfirmed LLM response leaves no stored
//! message and returns a retryable failure bounded by the activity attempts;
//! a system event logs the failure and continues; a workflow publish failure
//! is non-retryable. A stream chunk failure poisons the stream, so further
//! content and `End` are blocked and only a best-effort `Error` close is
//! possible. A stream without a confirmed `End` is incomplete and the
//! receiver needs a maximum wait time.
//!
//! ## Deterministic identifiers
//!
//! - Activity complete message:
//!   `ID(agent_id, session_id, message_id, call_id?, kind, key)`.
//! - Workflow complete message:
//!   `ID(agent_id, session_id, emission_id, kind, key)`, where `emission_id`
//!   comes from the workflow's shared replay-safe ULID cursor.
//! - Stream:
//!   `stream_id = ID(agent_id, session_id, logical position, kind, key)` (no
//!   attempt or time), and each chunk has
//!   `event_id = ID(agent_id, session_id, stream_id, attempt, phase, index)`.
//!
//! Replay recomputes the same position and `event_id` and does not resend
//! completed emissions. Reopening the same stream key in one emitter advances
//! the local generation; a new activity attempt advances the activity
//! attempt, so a receiver compares the ordered pair and discards older ones.
//!
//! # Limits
//!
//! Receiving, routing, concrete transports, buses and final channels,
//! receiver dedup implementation, and platform identity are out of scope.
//!
//! # Design decisions
//!
//! - **Decision: Transport independence.** [`MessageSink`] is the only
//!   integration point; the core imports no broker crate or concrete
//!   transport. Why: transport stays independent of the core. Rejected:
//!   importing broker crates or concrete transports into the core. Affects:
//!   core dependencies and sink implementations.
//! - **Decision: Source fixed by the emitter.** Options never accept
//!   `source` or `occurred_at`; emitting code cannot impersonate another
//!   execution. Why: emitting code cannot impersonate another execution.
//!   Rejected: accepting `source` or `occurred_at` in options. Affects:
//!   emission options and context.
//! - **Decision: Deterministic identity.** Canonical encoding with domain
//!   separation and explicit lengths followed by SHA-256, without clock or
//!   randomness; replay reuses positions and `event_id`. Why: replay reuses
//!   positions and `event_id`. Rejected: clock or randomness in identity.
//!   Affects: event and stream identity.
//! - **Decision: Activity budget.** Without useful budget the send does not
//!   start and returns `BudgetExhausted`; the emitter never waits for
//!   Temporal cancel. Why: the emitter never waits for Temporal cancel.
//!   Rejected: waiting for Temporal to cancel the activity. Affects: emission
//!   failure cause and deadline handling.
//! - **Decision: Heartbeat without extending timeouts.** Empty heartbeats
//!   coalesced at `heartbeat_timeout / 2` share the future with sends and
//!   backoffs and never extend `start_to_close`; failures are infrastructure,
//!   not `Unconfirmed`. Why: heartbeats must not extend timeouts and failures
//!   are infrastructure. Rejected: heartbeats extending `start_to_close` or
//!   reporting failures as `Unconfirmed`. Affects: heartbeat scheduling and
//!   error classification.

// Temporal activity that publishes a decided workflow envelope.
pub(crate) mod activity;
// Envelope construction, complete emission, and chunked streams.
pub(crate) mod emitter;
// Canonical deterministic identity for channel emissions and chunks.
pub(crate) mod identity;
// Retry window, effective activity budget, and heartbeat-aware retries.
pub(crate) mod retry;

pub(crate) use activity::{EmitActivities, PublishEnvelopeInput};
pub(crate) use emitter::{StreamRuntime, build_complete_envelope, noop_sink};
// Test-only in-memory sinks, receivers, clocks, and heartbeat doubles.
#[cfg(test)]
pub(crate) mod test_support;

pub use emitter::{
  Chunk, EmitCause, EmitError, EmitOptions, EmitOptionsBuilder, Emitter,
  Envelope, Link, LinkKind, MessageSink, Phase, SendError, Source,
  StartedStream, StreamEmitter, StreamOptions, StreamOptionsBuilder,
};
pub use identity::{Attempt, EventId, StreamId};
pub(crate) use retry::RetryPolicySnapshot;
pub use retry::{
  RetryConfigError, RetryPolicy, RetryWindow, StreamConfig, StreamConfigBuilder,
};
