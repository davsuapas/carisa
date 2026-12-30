//! Internal tool call journal records and model-facing result projection.
//!
//! Tool call state is durable inside the session journal and is projected
//! into the history sent to the next model request.
//!
//! # Behavior
//!
//! ## Journal records
//!
//! The session journal stores three separate pieces of information:
//!
//! 1. **Assistant message**: a normal session message holding the raw Rig
//!    turn, including text, reasoning, and the ordered tool calls with their
//!    arguments. It is the single source of call order, names, and
//!    arguments; no parallel call index is written.
//! 2. **Start marker**: a small internal record with only message and call
//!    identities. It is written immediately before execution through the
//!    existing idempotent `append`, and its presence means execution may have
//!    started. It carries no arguments or result.
//! 3. **Terminal result**: an internal record with the stable semantic status
//!    and the complete output or semantic error. Its first write wins; later
//!    attempts see `AlreadyPresent`, read the winner, and never overwrite it.
//!    Errors, omissions, uncertain execution, not-executed calls, and
//!    exhausted retries use the same record type as success.
//!
//! ## Derived call state
//!
//! There is no mutable status field. State is derived from which records
//! exist:
//!
//! | Result | Start | Derived state |
//! | ------ | ----- | ------------- |
//! | absent | absent | not executed |
//! | absent | present | execution uncertain |
//! | present | either | terminal, with the stored result |
//!
//! The result is checked before the start marker. A retry that finds a result
//! returns its state without adding a start marker or running the tool again.
//! A single append writes the start marker, and another append writes the
//! result only after it exists; they are successive states, never one
//! transaction.
//!
//! The start marker matters for non-idempotent tools. If the activity fails
//! before writing it, the call is reported as not executed. If it fails after
//! writing it with no result, the external effect is unknown. Rig itself has
//! no need for that distinction because it never retries a process-lost tool
//! call under Temporal's durability contract.
//!
//! ## Identifiers
//!
//! Record identifiers are deterministic, unambiguous strings derived from
//! `(message_id, call_id, kind)` outside the ULID namespace. Each component is
//! length-delimited, for example:
//!
//! ```text
//! tool-call:start:26:01J...:6:call-1
//! tool-call:result:26:01J...:6:call-1
//! ```
//!
//! The kind and both identifiers are also stored explicitly in the payload,
//! so nothing depends on parsing an identifier and different kinds or
//! delimited call ids cannot collide.
//!
//! ## Model-facing projection and recovery to the LLM
//!
//! The history sent to the model is projected on every LLM call. Internal
//! records never become provider messages. Each assistant message is followed
//! by its tool results in the original call order, not in insertion or
//! completion order. The effective `max_output` of each tool truncates only
//! the projected copy with a UTF-8 safe boundary and an explicit notice; the
//! complete result stays unchanged in its journal record. A missing result
//! while no activity is running is an internal error, never a silent
//! omission. For example:
//!
//! ```json
//! // Assistant message stored in the journal (arguments live only here).
//! {
//!   "id": "01J000000000000000000001",
//!   "message": {
//!     "role": "assistant",
//!     "content": [
//!       {
//!         "type": "toolcall",
//!         "id": { "provider": "call-1" },
//!         "function": {
//!           "name": "search",
//!           "arguments": { "query": "rust" }
//!         }
//!       }
//!     ]
//!   }
//! }
//! ```
//!
//! ```json
//! // Start marker: no arguments, no result.
//! {
//!   "id": "tool-call:start:26:01J000000000000000000001:6:call-1",
//!   "kind": "tool_call_start",
//!   "payload": {
//!     "message_id": "01J000000000000000000001",
//!     "call_id": "call-1"
//!   }
//! }
//! ```
//!
//! ```json
//! // Terminal result: complete content, never sent raw in Temporal history.
//! {
//!   "id": "tool-call:result:26:01J000000000000000000001:6:call-1",
//!   "kind": "tool_call_result",
//!   "payload": {
//!     "message_id": "01J000000000000000000001",
//!     "call_id": "call-1",
//!     "status": "success",
//!     "content": "{\"results\":[\"complete result\"]}"
//!   }
//! }
//! ```
//!
//! # How it works
//!
//! ```text
//! worker execute_tool
//!   -> session journal: assistant message + start marker + result record
//!   -> workflow receives only terminal status
//!   -> next call_llm activity reads active records from LogStorage
//!   -> project_history: assistant message, then its results in call order
//!   -> truncate only the copy delivered to the provider
//! ```
//!
//! The journal is the only bridge between worker execution and the next LLM
//! turn: the workflow never carries arguments or results, and the complete
//! result remains recoverable after truncation or retries.
//!
//! # Design decisions
//!
//! - **Decision: Tool call state is stored in the session journal.** Rig is
//!   used only to define tools, derive schemas, and validate arguments. It
//!   does not provide Carisa's durability. In Rig's own agent runtime the
//!   call state lives in memory inside one process, but Carisa deliberately
//!   does not use that runtime: the agent loop is a Temporal workflow and each
//!   tool call runs in a worker activity. Temporal can retry an activity, run
//!   it on another worker, or resume it after a crash. Therefore the worker
//!   cannot decide from memory whether a call already ran, whether its
//!   external effect happened, or whether a terminal result already exists.
//!   The Event History also cannot carry complete arguments or results,
//!   because it would grow with user content. Rejected: Rig's in-memory
//!   runtime, worker memory, or Event History as the store. Affects: tool
//!   recovery, idempotency, and result projection.
//! - **Decision: The session append is reused for tool records.** No new
//!   tool write port or atomic primitive was introduced. The session
//!   `append` already inserts a record atomically and idempotently by id
//!   (`HSETNX` in a Redis transaction and a critical section in memory), and
//!   it already shares partitions, deduplication, and cold migration between
//!   messages and internal records. A parallel tool store would duplicate
//!   those guarantees and let the two writes disagree. Modelling the call
//!   state as two successive `append` records instead of one mutable row also
//!   avoids a read-modify-write race between a retried worker and a concurrent
//!   winner. Rejected: a parallel tool store or one mutable row. Affects:
//!   storage backends, deduplication, migration, and recovery.

#![expect(
  clippy::redundant_pub_crate,
  reason = "submodules stay private and their items are never re-exported"
)]

use std::{collections::HashMap, sync::Arc};

use rig_core::completion::{
  Message,
  message::{Text, ToolResultContent},
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::catalog::{SnapshotTool, ToolSnapshot};
use super::policy::DEFAULT_TOOL_MAX_OUTPUT;
use crate::memory::session::{
  InternalRecord, InternalRecordKind, LogError, LogMessage, LogRecord,
  LogStorage, MessageId,
};

/// Notice appended to a model-facing result that exceeded its output limit.
const TRUNCATION_NOTICE: &str = "\n[truncated]";

/// Shortest notice used when the configured limit cannot fit the full text.
const SHORT_TRUNCATION_NOTICE: &str = "…";

/// Prefix that keeps tool record identifiers outside the ULID namespace.
const TOOL_RECORD_PREFIX: &str = "tool-call";

/// Errors reading or projecting internal tool call records.
#[derive(Debug, Error)]
pub(crate) enum StoreError {
  /// The session storage backend failed.
  #[error(transparent)]
  Storage(#[from] LogError),
  /// A stored internal record has an unexpected kind or payload.
  #[error("stored tool call record is malformed")]
  MalformedRecord,
  /// A stored payload could not be encoded or decoded.
  #[error("tool call record JSON error: {0}")]
  Json(#[from] serde_json::Error),
  /// An assistant message with tool calls has no terminal result yet while no
  /// activity is running.
  #[error("tool call `{call_id}` in message `{message_id}` has no result")]
  MissingResult {
    /// Assistant message that requested the call.
    message_id: String,
    /// Call identifier without a terminal result.
    call_id: String,
  },
}

impl StoreError {
  /// Whether a retry can plausibly succeed.
  pub(crate) const fn is_retryable(&self) -> bool {
    match self {
      Self::Storage(error) => !matches!(
        error,
        LogError::Json { .. }
          | LogError::Compression { .. }
          | LogError::Decompression { .. }
          | LogError::InvalidBatchIndex { .. }
      ),
      Self::MalformedRecord | Self::Json(_) | Self::MissingResult { .. } => {
        false
      }
    }
  }
}

/// Terminal semantic state of a tool call result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ToolResultStatus {
  /// The tool returned a successful output.
  Success,
  /// The tool returned a semantic error.
  Error,
  /// The call was omitted by the failure policy or a precheck.
  Omitted,
  /// A non-idempotent call failed after its start marker was written.
  Unknown,
  /// A non-idempotent call failed before its start marker was written.
  NotExecuted,
  /// Temporal exhausted the configured retry budget.
  RetriesExhausted,
}

impl ToolResultStatus {
  /// Whether the model-facing tool result is marked as an error.
  pub(crate) const fn is_error(self) -> bool {
    !matches!(self, Self::Success)
  }
}

/// Complete and semantic terminal result of one tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ToolCallResult {
  /// Assistant message that requested the call.
  message_id: String,
  /// Provider call identifier within that message.
  call_id: String,
  /// Terminal semantic state.
  status: ToolResultStatus,
  /// Complete serialized output or semantic error text.
  content: String,
}

impl ToolCallResult {
  /// Builds a complete terminal result.
  pub(crate) fn new(
    message_id: impl Into<String>,
    call_id: impl Into<String>,
    status: ToolResultStatus,
    content: impl Into<String>,
  ) -> Self {
    Self {
      message_id: message_id.into(),
      call_id: call_id.into(),
      status,
      content: content.into(),
    }
  }

  /// Returns the owning assistant message identifier.
  pub(crate) fn message_id(&self) -> &str {
    &self.message_id
  }

  /// Returns the provider call identifier.
  pub(crate) fn call_id(&self) -> &str {
    &self.call_id
  }

  /// Returns the terminal semantic state.
  pub(crate) const fn status(&self) -> ToolResultStatus {
    self.status
  }

  /// Returns the complete stored content.
  pub(crate) fn content(&self) -> &str {
    &self.content
  }

  /// Builds the journal record that stores this complete result.
  pub(crate) fn into_record(
    self,
    agent_id: &str,
    session_id: &str,
  ) -> Result<LogRecord, StoreError> {
    let id = result_record_id(&self.message_id, &self.call_id);
    let payload = serde_json::to_value(&self)?;
    Ok(LogRecord::internal(InternalRecord::new(
      agent_id,
      session_id,
      id,
      InternalRecordKind::ToolCallResult,
      payload,
    )))
  }
}

/// Payload stored by a tool call start marker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ToolCallStart {
  /// Assistant message that requested the call.
  message_id: String,
  /// Provider call identifier within that message.
  call_id: String,
}

/// State derived from the presence of the deterministic call records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CallRecordState {
  /// Neither start nor result exists: not executed.
  NotStarted,
  /// Only the start marker exists: execution is uncertain.
  Started,
  /// A terminal result exists and is never overwritten.
  Terminal(ToolCallResult),
}

/// One stored tool call read from its assistant message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredToolCall {
  /// Tool name requested by the model.
  name: String,
  /// Decoded argument object.
  arguments: serde_json::Value,
  /// Whether the provider sent arguments that were not a valid JSON object.
  invalid_arguments: bool,
}

type ToolResultMap = HashMap<String, HashMap<String, ToolCallResult>>;

impl StoredToolCall {
  /// Returns the requested tool name.
  pub(crate) fn name(&self) -> &str {
    &self.name
  }

  /// Borrows the decoded argument object.
  pub(crate) const fn arguments(&self) -> &serde_json::Value {
    &self.arguments
  }

  /// Returns whether the provider sent malformed arguments.
  pub(crate) const fn has_invalid_arguments(&self) -> bool {
    self.invalid_arguments
  }
}

/// Builds the deterministic identifier of a tool call record.
///
/// The prefix and length-delimited components make the identifier
/// unambiguous and keep it outside the ULID space of message records.
pub(crate) fn record_id(
  message_id: &str,
  call_id: &str,
  kind: InternalRecordKind,
) -> MessageId {
  let kind = match kind {
    InternalRecordKind::ToolCallStart => "start",
    InternalRecordKind::ToolCallResult => "result",
  };
  format!(
    "{TOOL_RECORD_PREFIX}:{kind}:{}:{message_id}:{}:{call_id}",
    message_id.len(),
    call_id.len(),
  )
}

/// Returns the start record identifier of one call.
pub(crate) fn start_record_id(message_id: &str, call_id: &str) -> MessageId {
  record_id(message_id, call_id, InternalRecordKind::ToolCallStart)
}

/// Returns the result record identifier of one call.
pub(crate) fn result_record_id(message_id: &str, call_id: &str) -> MessageId {
  record_id(message_id, call_id, InternalRecordKind::ToolCallResult)
}

/// Builds the start marker record of one call.
pub(crate) fn start_record(
  agent_id: &str,
  session_id: &str,
  message_id: &str,
  call_id: &str,
) -> Result<LogRecord, StoreError> {
  let id = start_record_id(message_id, call_id);
  let payload = serde_json::to_value(ToolCallStart {
    message_id: message_id.to_owned(),
    call_id: call_id.to_owned(),
  })?;
  Ok(LogRecord::internal(InternalRecord::new(
    agent_id,
    session_id,
    id,
    InternalRecordKind::ToolCallStart,
    payload,
  )))
}

/// Derives call state from storage without writing anything.
pub(crate) async fn call_state(
  storage: &dyn LogStorage,
  agent_id: &str,
  session_id: &str,
  message_id: &str,
  call_id: &str,
) -> Result<CallRecordState, StoreError> {
  let result_id = result_record_id(message_id, call_id);
  if let Some(record) = storage
    .find_active_record(agent_id, session_id, &result_id)
    .await?
  {
    let internal = record.into_internal().ok_or(StoreError::MalformedRecord)?;
    let result = decode_result(internal)?;
    if result.message_id() != message_id || result.call_id() != call_id {
      return Err(StoreError::MalformedRecord);
    }
    return Ok(CallRecordState::Terminal(result));
  }

  let start_id = start_record_id(message_id, call_id);
  if let Some(record) = storage
    .find_active_record(agent_id, session_id, &start_id)
    .await?
  {
    let internal = record.into_internal().ok_or(StoreError::MalformedRecord)?;
    let start = decode_start(internal)?;
    if start.message_id != message_id || start.call_id != call_id {
      return Err(StoreError::MalformedRecord);
    }
    return Ok(CallRecordState::Started);
  }

  Ok(CallRecordState::NotStarted)
}

/// Locates one model call inside its stored assistant message.
pub(crate) async fn stored_call(
  storage: &dyn LogStorage,
  agent_id: &str,
  session_id: &str,
  message_id: &str,
  call_id: &str,
) -> Result<Option<StoredToolCall>, StoreError> {
  Ok(
    stored_calls(storage, agent_id, session_id, message_id)
      .await?
      .and_then(|calls| calls.get(call_id).cloned()),
  )
}

/// Loads all model tool calls from one stored assistant message.
pub(crate) async fn stored_calls(
  storage: &dyn LogStorage,
  agent_id: &str,
  session_id: &str,
  message_id: &str,
) -> Result<Option<HashMap<String, StoredToolCall>>, StoreError> {
  let Some(stored) = storage
    .find_active_record(agent_id, session_id, message_id)
    .await?
  else {
    return Ok(None);
  };
  let stored = stored.into_message().ok_or(StoreError::MalformedRecord)?;
  let Message::Assistant(turn) = stored.message.as_ref() else {
    return Ok(None);
  };
  let calls = turn
    .tool_calls()
    .map(|call| {
      (
        call.id.wire().into_owned(),
        StoredToolCall {
          name: call.function.name.as_str().to_owned(),
          arguments: serde_json::Value::Object(call.function.arguments.clone()),
          invalid_arguments: call.function.invalid_arguments.is_some(),
        },
      )
    })
    .collect();
  Ok(Some(calls))
}

/// Projects active journal records into provider-agnostic model messages.
///
/// When `snapshot` is provided, each tool result is truncated to the frozen
/// `max_output` of its tool. A missing result for an assistant call is an
/// error, never a silently omitted message.
pub(crate) fn project_history(
  records: Vec<LogRecord>,
  snapshot: Option<&ToolSnapshot>,
) -> Result<Vec<Message>, StoreError> {
  let (messages, results) = collect_history_records(records)?;
  let mut projected = Vec::with_capacity(messages.len());

  for log in messages {
    if log.etiqueta == crate::memory::session::Etiqueta::Preamble {
      continue;
    }

    let message = Arc::unwrap_or_clone(log.message);
    let mut tool_results = Vec::new();
    if let Message::Assistant(turn) = &message {
      for call in turn.tool_calls() {
        let call_id = call.id.wire();
        let result = results
          .get(log.id.as_str())
          .and_then(|calls| calls.get(call_id.as_ref()))
          .ok_or_else(|| StoreError::MissingResult {
            message_id: log.id.clone(),
            call_id: call_id.into_owned(),
          })?;
        let limit = result_limit(snapshot, call.function.name.as_str());
        let content = truncate_output(result.content(), limit);
        let mut tool_result =
          call.result(vec![ToolResultContent::Text(Text::new(content))]);
        tool_result.is_error = result.status().is_error();
        tool_results.push(tool_result);
      }
    }

    projected.push(message);
    if !tool_results.is_empty() {
      projected.push(Message::tool_results(tool_results));
    }
  }

  Ok(projected)
}

/// Truncates a tool result safely on a UTF-8 boundary with an explicit notice.
///
/// The returned text never exceeds `max_bytes`. When the limit is too small
/// for the full notice, a shorter notice is used; limits below its length
/// keep only as much content as fits.
pub(crate) fn truncate_output(content: &str, max_bytes: usize) -> String {
  if content.len() <= max_bytes {
    return content.to_owned();
  }
  let notice = if max_bytes >= TRUNCATION_NOTICE.len() {
    TRUNCATION_NOTICE
  } else {
    SHORT_TRUNCATION_NOTICE
  };
  let budget = max_bytes.saturating_sub(notice.len());
  let mut output = String::with_capacity(max_bytes);
  output.push_str(prefix_within(content, budget));
  output.push_str(notice);
  output
}

fn collect_history_records(
  records: Vec<LogRecord>,
) -> Result<(Vec<LogMessage>, ToolResultMap), StoreError> {
  let mut messages = Vec::with_capacity(records.len());
  let mut results: ToolResultMap = HashMap::new();
  for record in records {
    if record.as_message().is_some() {
      messages.push(record.into_message().ok_or(StoreError::MalformedRecord)?);
      continue;
    }

    let internal = record.into_internal().ok_or(StoreError::MalformedRecord)?;
    if internal.kind() != InternalRecordKind::ToolCallResult {
      continue;
    }
    let result = decode_result(internal)?;
    results
      .entry(result.message_id().to_owned())
      .or_default()
      .insert(result.call_id().to_owned(), result);
  }
  Ok((messages, results))
}

fn decode_result(
  internal: InternalRecord,
) -> Result<ToolCallResult, StoreError> {
  if internal.kind() != InternalRecordKind::ToolCallResult {
    return Err(StoreError::MalformedRecord);
  }
  let record_id = internal.id().to_owned();
  let result: ToolCallResult = serde_json::from_value(internal.into_payload())?;
  if record_id != result_record_id(&result.message_id, &result.call_id) {
    return Err(StoreError::MalformedRecord);
  }
  Ok(result)
}

fn decode_start(internal: InternalRecord) -> Result<ToolCallStart, StoreError> {
  if internal.kind() != InternalRecordKind::ToolCallStart {
    return Err(StoreError::MalformedRecord);
  }
  let record_id = internal.id().to_owned();
  let start: ToolCallStart = serde_json::from_value(internal.into_payload())?;
  if record_id != start_record_id(&start.message_id, &start.call_id) {
    return Err(StoreError::MalformedRecord);
  }
  Ok(start)
}

fn result_limit(snapshot: Option<&ToolSnapshot>, tool_name: &str) -> usize {
  snapshot.map_or(usize::MAX, |snapshot| {
    snapshot
      .tool(tool_name)
      .map_or(DEFAULT_TOOL_MAX_OUTPUT, SnapshotTool::max_output)
  })
}

fn prefix_within(content: &str, budget: usize) -> &str {
  if content.len() <= budget {
    return content;
  }
  let mut end = 0;
  for (index, character) in content.char_indices() {
    let next = index.saturating_add(character.len_utf8());
    if next > budget {
      break;
    }
    end = next;
  }
  content.get(..end).unwrap_or_default()
}

#[cfg(test)]
mod tests {
  use rig_core::completion::message::AssistantContent;
  use rstest::rstest;

  use super::*;
  use crate::memory::session::{AppendOutcome, inmemory::InMemoryLogStorage};
  use crate::tools::catalog::snapshot_tool_for_test;

  fn assistant_with_calls(calls: Vec<(&str, &str)>) -> Message {
    let content = calls
      .into_iter()
      .map(|(id, name)| {
        AssistantContent::ToolCall(
          rig_core::completion::message::ToolCall::from_wire(
            id,
            rig_core::completion::message::ToolFunction::new(
              rig_core::completion::message::ToolName::new(name)
                .expect("test tool name is valid"),
              serde_json::json!({"query": "hidden"}),
            ),
          ),
        )
      })
      .collect();
    Message::Assistant(rig_core::completion::message::AssistantMessage::new(
      content,
    ))
  }

  fn message_record(id: &str, message: Message) -> LogRecord {
    LogRecord::from(LogMessage::new_with_id("agent", "session", message, id))
  }

  async fn projected_history(
    storage: &InMemoryLogStorage,
  ) -> Result<Vec<Message>, StoreError> {
    let records = storage.active_records("agent", "session").await?;
    project_history(records, None)
  }

  #[rstest]
  #[case(InternalRecordKind::ToolCallStart, InternalRecordKind::ToolCallResult)]
  #[case(InternalRecordKind::ToolCallStart, InternalRecordKind::ToolCallStart)]
  #[case(
    InternalRecordKind::ToolCallResult,
    InternalRecordKind::ToolCallResult
  )]
  fn record_ids_are_deterministic_and_distinguish_kind(
    #[case] first: InternalRecordKind,
    #[case] second: InternalRecordKind,
  ) {
    let left = record_id("01JGFJJZ00AAAAAAAAAAAAAAAA", "call-1", first);
    let right = record_id("01JGFJJZ00AAAAAAAAAAAAAAAA", "call-1", second);

    assert_eq!(
      left,
      record_id("01JGFJJZ00AAAAAAAAAAAAAAAA", "call-1", first)
    );
    assert!(!left.starts_with("01"));
    if first == second {
      assert_eq!(left, right);
    } else {
      assert_ne!(left, right);
    }
  }

  #[test]
  fn record_ids_do_not_collide_for_delimited_call_ids() {
    let left = record_id("message", "a:1:b", InternalRecordKind::ToolCallStart);
    let right =
      record_id("message:a", "1:b", InternalRecordKind::ToolCallStart);

    assert_ne!(left, right);
  }

  #[tokio::test]
  async fn concurrent_result_appends_keep_one_winner_and_same_state() {
    let storage = Arc::new(InMemoryLogStorage::new());
    let first = ToolCallResult::new(
      "message",
      "call-1",
      ToolResultStatus::Success,
      "first",
    )
    .into_record("agent", "session")
    .expect("record builds");
    let second = ToolCallResult::new(
      "message",
      "call-1",
      ToolResultStatus::Error,
      "second",
    )
    .into_record("agent", "session")
    .expect("record builds");

    let inserted = storage
      .append("agent", "session", vec![first])
      .await
      .expect("first append works");
    let duplicate = storage
      .append("agent", "session", vec![second])
      .await
      .expect("second append works");

    assert!(matches!(
      inserted.as_slice(),
      [AppendOutcome::Inserted { .. }]
    ));
    assert!(matches!(
      duplicate.as_slice(),
      [AppendOutcome::AlreadyPresent { .. }]
    ));
    let state = call_state(&*storage, "agent", "session", "message", "call-1")
      .await
      .expect("state reads");
    let CallRecordState::Terminal(winner) = state else {
      panic!("the winner is terminal");
    };
    assert_eq!(winner.status(), ToolResultStatus::Success);
    assert_eq!(winner.content(), "first");
  }

  #[rstest]
  #[case(ToolResultStatus::Success)]
  #[case(ToolResultStatus::Error)]
  #[case(ToolResultStatus::Omitted)]
  #[case(ToolResultStatus::Unknown)]
  #[case(ToolResultStatus::NotExecuted)]
  #[case(ToolResultStatus::RetriesExhausted)]
  #[tokio::test]
  async fn every_terminal_status_uses_the_same_result_record_path(
    #[case] status: ToolResultStatus,
  ) {
    let storage = InMemoryLogStorage::new();
    let record = ToolCallResult::new("message", "call-1", status, "payload")
      .into_record("agent", "session")
      .expect("record builds");
    storage
      .append("agent", "session", vec![record])
      .await
      .expect("record appends");

    let state = call_state(&storage, "agent", "session", "message", "call-1")
      .await
      .expect("state reads");
    let CallRecordState::Terminal(result) = state else {
      panic!("result is terminal");
    };
    assert_eq!(result.status(), status);
    assert_eq!(result.content(), "payload");
  }

  #[tokio::test]
  async fn start_retry_is_idempotent_and_distinguishes_uncertain_state() {
    let storage = InMemoryLogStorage::new();
    let record = start_record("agent", "session", "message", "call-1")
      .expect("record builds");
    let first = storage
      .append("agent", "session", vec![record.clone()])
      .await
      .expect("first append works");
    let retry = storage
      .append("agent", "session", vec![record])
      .await
      .expect("retry append works");

    assert!(matches!(first.as_slice(), [AppendOutcome::Inserted { .. }]));
    assert!(matches!(
      retry.as_slice(),
      [AppendOutcome::AlreadyPresent { .. }]
    ));
    assert_eq!(
      call_state(&storage, "agent", "session", "message", "call-1")
        .await
        .expect("state reads"),
      CallRecordState::Started
    );
  }

  #[tokio::test]
  async fn history_projects_results_in_call_order_not_completion_order() {
    let storage = InMemoryLogStorage::new();
    let assistant = message_record(
      "01J000000000000000000001",
      assistant_with_calls(vec![("call-a", "lookup"), ("call-b", "search")]),
    );
    let result_b = ToolCallResult::new(
      "01J000000000000000000001",
      "call-b",
      ToolResultStatus::Success,
      "B",
    )
    .into_record("agent", "session")
    .expect("record builds");
    let result_a = ToolCallResult::new(
      "01J000000000000000000001",
      "call-a",
      ToolResultStatus::Success,
      "A",
    )
    .into_record("agent", "session")
    .expect("record builds");
    storage
      .append("agent", "session", vec![assistant, result_b, result_a])
      .await
      .expect("records append");

    let history = projected_history(&storage).await.expect("history projects");
    let tool_results = history
      .get(1)
      .expect("tool result message follows assistant")
      .results()
      .collect::<Vec<_>>();

    assert_eq!(tool_results.len(), 2);
    let first = tool_results.first().expect("first result");
    let second = tool_results.get(1).expect("second result");
    assert_eq!(first.call.to_string(), "call-a");
    assert_eq!(second.call.to_string(), "call-b");
    assert_eq!(
      first.content.first().and_then(ToolResultContent::as_text),
      Some("A")
    );
    assert_eq!(
      second.content.first().and_then(ToolResultContent::as_text),
      Some("B")
    );
    assert_eq!(history.len(), 2);
  }

  #[tokio::test]
  async fn internal_records_are_never_returned_as_messages() {
    let storage = InMemoryLogStorage::new();
    storage
      .append(
        "agent",
        "session",
        vec![
          start_record("agent", "session", "message", "call-1")
            .expect("record builds"),
          ToolCallResult::new(
            "message",
            "call-1",
            ToolResultStatus::Omitted,
            "omitted",
          )
          .into_record("agent", "session")
          .expect("record builds"),
        ],
      )
      .await
      .expect("records append");

    let history = projected_history(&storage).await.expect("history reads");

    assert_eq!(history, Vec::new());
  }

  #[tokio::test]
  async fn missing_result_is_an_internal_error() {
    let storage = InMemoryLogStorage::new();
    storage
      .append(
        "agent",
        "session",
        vec![message_record(
          "01J000000000000000000001",
          assistant_with_calls(vec![("call-a", "lookup")]),
        )],
      )
      .await
      .expect("assistant appends");

    let error = projected_history(&storage)
      .await
      .expect_err("missing result must fail");

    assert!(error.to_string().contains("no result"));
  }

  #[rstest]
  #[case("", 0, "")]
  #[case("", 8, "")]
  #[case("short", 5, "short")]
  #[case("short", 4, "s…")]
  #[case("abcdefghij", 8, "abcde…")]
  #[case("abcdefghijklmnopqrst", 16, "abcd\n[truncated]")]
  #[case("áéíóú", 8, "áé…")]
  #[case("áéíóú", 4, "…")]
  #[case("abcdefghij", 40, "abcdefghij")]
  fn truncation_is_bounded_and_utf8_safe(
    #[case] content: &str,
    #[case] limit: usize,
    #[case] expected: &str,
  ) {
    let truncated = truncate_output(content, limit);

    assert!(truncated.len() <= limit, "{truncated:?} exceeds {limit}");
    assert_eq!(truncated, expected);
  }

  #[tokio::test]
  async fn complete_result_stays_available_after_truncation() {
    let storage = InMemoryLogStorage::new();
    let assistant = message_record(
      "01J000000000000000000001",
      assistant_with_calls(vec![("call-a", "lookup")]),
    );
    let long = "x".repeat(128);
    let result = ToolCallResult::new(
      "01J000000000000000000001",
      "call-a",
      ToolResultStatus::Success,
      long.clone(),
    )
    .into_record("agent", "session")
    .expect("record builds");
    storage
      .append("agent", "session", vec![assistant, result])
      .await
      .expect("records append");
    let records = storage
      .active_records("agent", "session")
      .await
      .expect("records read");
    let snapshot = tool_snapshot_with_limit("lookup", 16);

    let projected =
      project_history(records, Some(&snapshot)).expect("projection works");
    let tool_result = projected
      .get(1)
      .expect("tool result follows assistant")
      .results()
      .next()
      .expect("one result");
    let projected_text = tool_result
      .content
      .first()
      .and_then(ToolResultContent::as_text)
      .expect("text result");
    assert!(projected_text.len() <= 16);
    assert!(projected_text.contains("truncated"));

    let state = call_state(
      &storage,
      "agent",
      "session",
      "01J000000000000000000001",
      "call-a",
    )
    .await
    .expect("state reads");
    let CallRecordState::Terminal(full) = state else {
      panic!("result is terminal");
    };
    assert_eq!(full.content(), long);
  }

  #[tokio::test]
  async fn stored_call_locates_arguments_by_message_and_call_id() {
    let storage = InMemoryLogStorage::new();
    storage
      .append(
        "agent",
        "session",
        vec![message_record(
          "01J000000000000000000001",
          assistant_with_calls(vec![("call-a", "lookup")]),
        )],
      )
      .await
      .expect("assistant appends");

    let call = stored_call(
      &storage,
      "agent",
      "session",
      "01J000000000000000000001",
      "call-a",
    )
    .await
    .expect("lookup works")
    .expect("call exists");

    assert_eq!(call.name(), "lookup");
    assert!(!call.has_invalid_arguments());
    assert_eq!(call.arguments(), &serde_json::json!({"query": "hidden"}));
  }

  fn tool_snapshot_with_limit(name: &str, max_output: usize) -> ToolSnapshot {
    ToolSnapshot::from_tools_for_test(vec![snapshot_tool_for_test(
      name, max_output,
    )])
  }
}
