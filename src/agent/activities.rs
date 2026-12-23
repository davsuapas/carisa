//! Temporal activities registered by the agent-loop worker.
//!
//! Every activity lives in its own module and owns the dependencies it needs.
//! Activities may run on any worker node, so their inputs carry identifiers and
//! deterministic values only; the worker resolves the rest through the
//! constructor.

pub(super) mod llm;
pub(super) mod preamble;
pub(super) mod tools;
