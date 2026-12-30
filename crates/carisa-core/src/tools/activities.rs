//! Internal tool execution, finalization, and workflow control operations.
//!
//! Temporal activity adapters call the implementations in this module so
//! storage, tool clients, heartbeats, and publication remain outside replayable
//! workflow code. Activity payloads carry identities and bounded decisions;
//! complete arguments and results stay in the session journal.
//!
//! # How it works
//!
//! Activity execution and recovery live in
//! [`crate::tools::activities::executor`], workflow-tool projection and
//! materialization in [`crate::tools::activities::control`], worker-side
//! concurrency classification in
//! [`crate::tools::activities::classification`], and Temporal option
//! construction in [`crate::tools::activities::options`]. Shared call
//! identity, heartbeat context, and journal helpers are implemented in the
//! private [`crate::tools::activities::context`] module and re-exported here
//! only for crate-internal call sites.

#![expect(
  clippy::redundant_pub_crate,
  reason = "the activities facade preserves the crate-internal module API"
)]

// Worker-side concurrency classification for dynamic activity tools.
pub(crate) mod classification;
// Shared call identity, heartbeat coordination, and journal helpers.
mod context;
// Workflow tool projection and materialization control activities.
pub(crate) mod control;
// Activity tool execution, recovery, and terminal-result finalization.
pub(crate) mod executor;
// Temporal activity options derived from the frozen run snapshot.
pub(crate) mod options;

pub(crate) use context::{
  ToolActivityContext, ToolActivityError, ToolCallReference, ToolHeartbeat,
  append_result, append_start, resolve_tool, tool_context, with_tool_heartbeat,
};
pub(crate) use control::{
  ToolControl, ToolMaterializeInput, ToolProjectionInput, ToolProjectionOutput,
};
pub(crate) use executor::{
  ToolExecutionInput, ToolFinalizationInput, ToolFinalizationReason,
  ToolStatusOutput,
};
pub(crate) use options::{
  control_activity_options, finalization_activity_options,
  materialize_activity_options,
};
