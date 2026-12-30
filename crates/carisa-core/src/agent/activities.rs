//! Temporal activities registered by the agent-loop worker.
//!
//! The module owns three activity modules: `llm` runs one completion turn
//! and stores its message, `preamble` stores the agent preamble, and `tools`
//! adapts tool execution and workflow control. Every activity lives in its
//! own module and owns the dependencies it needs. Activities may run on any
//! worker node, so their inputs carry identifiers and deterministic values
//! only; the worker resolves the rest through the constructor.

// Activity running one completion turn and storing its assistant message.
pub(super) mod llm;
// Activity storing the agent preamble in the session journal.
pub(super) mod preamble;
// Temporal adapters for tool execution and workflow control.
pub(super) mod tools;
