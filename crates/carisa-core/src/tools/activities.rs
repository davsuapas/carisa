//! Internal tool execution, finalization, and workflow control operations.
//!
//! Temporal activity adapters call the implementations in this module so
//! storage, tool clients, heartbeats, and publication remain outside replayable
//! workflow code. Activity payloads carry identities and bounded decisions;
//! complete arguments and results stay in the session journal.
//!
//! Activity execution and recovery live in [`activities::executor`],
//! workflow-tool projection and materialization in [`activities::control`],
//! worker-side concurrency classification in
//! [`activities::classification`], and Temporal option construction in
//! [`activities::options`]. Shared call identity, heartbeat context, and
//! journal helpers are implemented in the private [`activities::context`]
//! module and re-exported here only for crate-internal call sites.

#![expect(
  clippy::redundant_pub_crate,
  reason = "the activities facade preserves the crate-internal module API"
)]

pub(crate) mod classification;
mod context;
pub(crate) mod control;
pub(crate) mod executor;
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
