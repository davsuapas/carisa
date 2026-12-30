//! Provider-neutral contract of one completion turn.
//!
//! The activity boundary does not carry rig types or message content: the
//! workflow, the Event History, and the internal result only see the
//! identifiers, usage, and status values defined here. The raw rig [`Message`]
//! stays in the session journal, referenced by its identifier, so the model
//! can replay its own turns unchanged.
//!
//! [`FinalMessage`] is the projection of the assistant turn that the client
//! result layer builds from the stored message. It never crosses the workflow
//! or activity boundary.
//!
//! # Behavior
//!
//! ## Response classification
//!
//! [`classify_response`] rejects provider failures, filtered content, and
//! duplicate tool call identifiers within one message, and marks the turn
//! truncated when the output-token limit cut it. Tool calls with unique
//! identifiers are accepted; the activity validates each call against the
//! announced schemas before persisting the message.
//!
//! [`Message`]: rig_core::completion::Message

#![expect(
  unreachable_pub,
  reason = "the turn contract is re-exported selectively by agent.rs; the \
            activity input and output stay crate-internal but the Temporal \
            macro requires public interface types"
)]

use std::collections::HashSet;

use rig_core::completion::{
  CompletionResponse, FinishReason, Message, Usage,
  message::{AssistantContent, StopReason},
};
use serde::{Deserialize, Serialize};

use crate::identity::{AgentId, SessionId};
use crate::session::MessageId;
use crate::tools::catalog::ToolSnapshot;

/// Provider-neutral projection of the assistant message.
///
/// Only text and reasoning are exposed; provider items stay in the stored raw
/// message. The public result layer builds this projection from the message
/// read from session storage after the workflow stops.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FinalMessage {
  /// Concatenated text parts.
  #[serde(default, skip_serializing_if = "String::is_empty")]
  pub text: String,
  /// Concatenated reasoning parts, when the model produced any.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub reasoning: Option<String>,
}

/// Accumulated token usage and cost for the loop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UsageSummary {
  /// Prompt tokens.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub input_tokens: Option<u64>,
  /// Generated tokens, reasoning included.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub output_tokens: Option<u64>,
  /// Total tokens, when the provider reports both halves.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub total_tokens: Option<u64>,
  /// Generated tokens spent on reasoning.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub reasoning_tokens: Option<u64>,
  /// Cost in USD, when known.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub cost_usd: Option<f64>,
}

impl UsageSummary {
  /// Adds `other` to this accumulator.
  ///
  /// A counter the provider did not report is absent on both sides and stays
  /// absent; it never contributes zero.
  pub fn add(&mut self, other: &Self) {
    self.input_tokens = add_counts(self.input_tokens, other.input_tokens);
    self.output_tokens = add_counts(self.output_tokens, other.output_tokens);
    self.total_tokens = add_counts(self.total_tokens, other.total_tokens);
    self.reasoning_tokens =
      add_counts(self.reasoning_tokens, other.reasoning_tokens);
    self.cost_usd = add_costs(self.cost_usd, other.cost_usd);
  }
}

/// Adds two optional token counters, saturating on overflow.
fn add_counts(left: Option<u64>, right: Option<u64>) -> Option<u64> {
  match (left, right) {
    (Some(left), Some(right)) => Some(left.saturating_add(right)),
    (left, right) => left.or(right),
  }
}

/// Adds two optional costs, keeping `None` when neither side reports one.
fn add_costs(left: Option<f64>, right: Option<f64>) -> Option<f64> {
  match (left, right) {
    (Some(left), Some(right)) => Some(left + right),
    (left, right) => left.or(right),
  }
}

/// Input of one completion activity attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LlmTurnInput {
  agent_id: AgentId,
  session_id: SessionId,
  run_id: String,
  turn: u32,
  iteration: u32,
  message_id: MessageId,
  /// Immutable tool snapshot frozen for this run; empty for old histories.
  #[serde(default)]
  tools: ToolSnapshot,
}

impl LlmTurnInput {
  /// Builds the deterministic input of one completion turn.
  pub const fn new(
    agent_id: AgentId,
    session_id: SessionId,
    run_id: String,
    turn: u32,
    iteration: u32,
    message_id: MessageId,
  ) -> Self {
    Self {
      agent_id,
      session_id,
      run_id,
      turn,
      iteration,
      message_id,
      tools: ToolSnapshot::empty_const(),
    }
  }

  /// Attaches the immutable tool snapshot of the run.
  pub(crate) fn with_tools(mut self, tools: ToolSnapshot) -> Self {
    self.tools = tools;
    self
  }

  /// Returns the agent identifier.
  pub fn agent_id(&self) -> &str {
    &self.agent_id
  }

  /// Returns the session identifier.
  pub fn session_id(&self) -> &str {
    &self.session_id
  }

  /// Returns the workflow run identifier.
  pub fn run_id(&self) -> &str {
    &self.run_id
  }

  /// Returns the turn number.
  pub const fn turn(&self) -> u32 {
    self.turn
  }

  /// Returns the zero-based iteration within the turn.
  pub const fn iteration(&self) -> u32 {
    self.iteration
  }

  /// Returns the deterministic identifier of the stored assistant message.
  pub fn message_id(&self) -> &str {
    &self.message_id
  }

  /// Returns the immutable tool snapshot of the run.
  pub(crate) const fn tools(&self) -> &ToolSnapshot {
    &self.tools
  }
}

/// Result of one completion activity attempt.
///
/// The raw assistant message stays in session storage and is referenced only
/// by [`Self::message_id`]. Text and reasoning never cross the activity
/// boundary, keeping the Event History small. Fields removed from older
/// outputs, such as `final_message`, are ignored when deserializing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LlmTurnOutput {
  /// Identifier of the stored assistant message, if the model returned one.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub message_id: Option<MessageId>,
  /// Token usage and cost of this turn.
  pub usage: UsageSummary,
  /// Requested calls with their identifier, name, and schema validity.
  ///
  /// These values are a trace of the model decision when the completion result
  /// is persisted. They are not source of truth for retries: recovery ignores
  /// persisted call validity and recalculates it from the stored message and
  /// the current tool snapshot.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub calls: Vec<LlmToolCall>,
}

/// Summary of one tool call requested by the model.
///
/// Only identifiers, names, and validity cross the activity boundary; the
/// complete arguments stay in the stored assistant message.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LlmToolCall {
  /// Provider call identifier within the message.
  #[serde(default)]
  pub id: String,
  /// Requested tool name.
  #[serde(default)]
  pub name: String,
  /// Whether the arguments satisfy the announced tool schema.
  #[serde(default)]
  pub valid: bool,
}

/// Classification of a completion response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnClassification {
  /// Whether the reply hit the output-token limit.
  pub(crate) truncated: bool,
}

/// A response the loop cannot use.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TurnFailure {
  /// The provider reported a failed or aborted turn.
  #[error("the provider failed the turn: {reason}")]
  Failed {
    /// Provider explanation.
    reason: String,
  },
  /// Two tool calls in one message share the same identifier.
  #[error("the model requested duplicate tool call identifiers")]
  DuplicateCallIds,
}

/// Classifies a completion response for the state machine.
///
/// Provider errors, aborted turns, filtered content, and unknown stop reasons
/// fail without retrying: they are not transient. Tool calls are accepted only
/// when their identifiers are unique within the message, because persisting
/// duplicate identifiers would make the call history ambiguous. Everything
/// else is usable, and a turn cut by the output-token limit is marked
/// truncated.
///
/// # Errors
///
/// [`TurnFailure::Failed`] when the provider reports `Error`, `Aborted`,
/// filtered content, or an unknown stop reason.
/// [`TurnFailure::DuplicateCallIds`] when two tool calls share an identifier.
pub fn classify_response(
  response: &CompletionResponse,
) -> Result<TurnClassification, TurnFailure> {
  match response.stop() {
    StopReason::Stop | StopReason::Length | StopReason::ToolUse => {}
    StopReason::Error(reason) | StopReason::Aborted(reason) => {
      return Err(TurnFailure::Failed { reason });
    }
    _ => {
      return Err(TurnFailure::Failed {
        reason: "the provider reported an unknown stop reason".to_owned(),
      });
    }
  }

  let mut seen = HashSet::new();
  for call in response.tool_calls() {
    if !seen.insert(call.id.to_string()) {
      return Err(TurnFailure::DuplicateCallIds);
    }
  }

  Ok(TurnClassification {
    truncated: matches!(response.finish_reason(), Some(FinishReason::Length)),
  })
}

/// Projects the token counters of a response.
pub fn usage_summary(usage: &Usage) -> UsageSummary {
  UsageSummary {
    input_tokens: usage.input_tokens,
    output_tokens: usage.output_tokens,
    total_tokens: usage.total_tokens,
    reasoning_tokens: usage.reasoning_tokens,
    cost_usd: usage.cost.map(|cost| cost.total),
  }
}

/// Projects a stored assistant message into the public final result.
///
/// Returns `None` when the stored record is not an assistant message. The
/// projection matches the one previously built from the completion response:
/// text blocks are concatenated and non-empty reasoning blocks are exposed.
pub(super) fn project_final_message(message: &Message) -> Option<FinalMessage> {
  let Message::Assistant(turn) = message else {
    return None;
  };
  let reasoning: String = turn
    .content
    .iter()
    .filter_map(|part| match part {
      AssistantContent::Reasoning(reasoning) => Some(reasoning.text.as_str()),
      _ => None,
    })
    .collect();
  Some(FinalMessage {
    text: turn.text(),
    reasoning: (!reasoning.is_empty()).then_some(reasoning),
  })
}

#[cfg(test)]
mod tests {
  use rig_core::{
    completion::{
      CompletionRequest,
      message::{AssistantMessage, CallId},
    },
    test_utils::{MockCompletionModel, MockTurn},
  };
  use rstest::rstest;

  use super::*;

  async fn response(turn: MockTurn) -> CompletionResponse {
    MockCompletionModel::from_turns([turn])
      .call(CompletionRequest::new("hi"))
      .await
      .expect("the scripted turn answers")
  }

  #[rstest]
  #[case::text_only(MockTurn::text("hello"), false)]
  #[case::length_cut(
    MockTurn::text("cut").with_finish_reason(FinishReason::Length),
    true
  )]
  fn classifies_usable_turns(#[case] turn: MockTurn, #[case] truncated: bool) {
    let response = futures::executor::block_on(response(turn));
    let classification =
      classify_response(&response).expect("the turn is usable");

    assert_eq!(classification.truncated, truncated);
  }

  #[test]
  fn unique_tool_calls_are_accepted() {
    let turn = MockTurn::tool_call("call-1", "search", serde_json::json!({}));
    let response = futures::executor::block_on(response(turn));

    let classification =
      classify_response(&response).expect("unique calls are usable");
    assert!(!classification.truncated);
  }

  #[test]
  fn duplicate_tool_call_ids_fail_the_turn() {
    let call = || {
      rig_core::completion::message::AssistantContent::ToolCall(
        rig_core::completion::message::ToolCall::from_wire(
          "call-1",
          rig_core::completion::message::ToolFunction::new(
            rig_core::completion::message::ToolName::new("search")
              .expect("valid tool name"),
            serde_json::json!({}),
          ),
        ),
      )
    };
    let response = CompletionResponse::new(
      vec![call(), call()],
      Usage::default(),
      rig_core::completion::message::Origin::new("mock", "mock", ""),
      serde_json::json!({}),
    );

    assert_eq!(
      classify_response(&response),
      Err(TurnFailure::DuplicateCallIds)
    );
  }

  #[test]
  fn unfinished_tool_calls_are_still_classified() {
    let turn = MockTurn::tool_call("call-1", "search", serde_json::json!({}));
    let response = futures::executor::block_on(response(turn))
      .with_unfinished_calls([CallId::from_wire("call-1")]);

    classify_response(&response)
      .expect("unfinished unique calls are still classified");
  }

  #[test]
  fn tool_use_marker_without_requests_still_stops() {
    let turn =
      MockTurn::text("plain").with_finish_reason(FinishReason::ToolCalls);
    let response = futures::executor::block_on(response(turn));
    let classification =
      classify_response(&response).expect("the turn is usable");

    assert!(!classification.truncated);
  }

  #[test]
  fn content_filter_fails_without_retrying() {
    let turn = MockTurn::text("filtered")
      .with_finish_reason(FinishReason::ContentFilter);
    let response = futures::executor::block_on(response(turn));

    assert!(matches!(
      classify_response(&response),
      Err(TurnFailure::Failed { .. })
    ));
  }

  #[test]
  fn turn_output_serializes_only_identity_and_usage() {
    let output = LlmTurnOutput {
      message_id: Some("01JGFJJZ00AAAAAAAAAAAAAAAA".to_owned()),
      usage: UsageSummary {
        input_tokens: Some(4),
        ..UsageSummary::default()
      },
      calls: vec![LlmToolCall {
        id: "call-1".to_owned(),
        name: "search".to_owned(),
        valid: true,
      }],
    };
    let json = serde_json::to_value(&output).expect("output serializes");

    assert!(json.get("final_message").is_none());
    assert!(json.get("text").is_none());
    assert!(json.get("reasoning").is_none());
    assert!(json.get("usage").is_some());
    assert!(json.get("message_id").is_some());
    assert!(json.get("raw").is_none());
    assert!(json.get("choice").is_none());
    assert!(json.get("origin").is_none());
    assert!(json.get("finish").is_none());
    assert!(json.get("tool_calls").is_none());
    assert!(json.get("truncated").is_none());
    let calls = json
      .get("calls")
      .and_then(serde_json::Value::as_array)
      .expect("call summaries are present");
    assert_eq!(calls.len(), 1);
    let first = calls.first().expect("one call summary");
    assert_eq!(first.get("id"), Some(&serde_json::json!("call-1")));
    assert!(first.get("arguments").is_none());
  }

  #[test]
  fn old_turn_input_without_tools_uses_an_empty_snapshot() {
    let old = serde_json::json!({
      "agent_id": "agent",
      "session_id": "session",
      "run_id": "run",
      "turn": 0,
      "iteration": 0,
      "message_id": "01JGFJJZ00AAAAAAAAAAAAAAAA"
    });

    let input: LlmTurnInput =
      serde_json::from_value(old).expect("old inputs still deserialize");

    assert_eq!(input.tools().tools(), []);
  }

  #[test]
  fn old_turn_output_ignores_the_removed_projection() {
    let old = serde_json::json!({
      "message_id": "01JGFJJZ00AAAAAAAAAAAAAAAA",
      "final_message": {
        "text": "the answer",
        "reasoning": "thinking"
      },
      "usage": {
        "input_tokens": 4
      }
    });

    let restored: LlmTurnOutput =
      serde_json::from_value(old).expect("old outputs still deserialize");

    assert_eq!(
      restored.message_id.as_deref(),
      Some("01JGFJJZ00AAAAAAAAAAAAAAAA")
    );
    assert_eq!(restored.usage.input_tokens, Some(4));
    assert_eq!(restored.calls, Vec::new());
    let json = serde_json::to_value(&restored).expect("output serializes");
    assert!(json.get("final_message").is_none());
  }

  #[test]
  fn projects_text_and_reasoning_from_the_stored_message() {
    let message = Message::Assistant(AssistantMessage::new(vec![
      AssistantContent::reasoning("thinking"),
      AssistantContent::text("hello"),
      AssistantContent::text(" world"),
    ]));

    let projected =
      project_final_message(&message).expect("assistant messages project");

    assert_eq!(projected.text, "hello world");
    assert_eq!(projected.reasoning.as_deref(), Some("thinking"));
    assert!(project_final_message(&Message::user("hello")).is_none());
  }

  #[test]
  fn projection_without_reasoning_omits_the_option() {
    let message =
      Message::Assistant(AssistantMessage::new(vec![AssistantContent::text(
        "hello",
      )]));

    let projected =
      project_final_message(&message).expect("assistant messages project");

    assert_eq!(projected.text, "hello");
    assert!(projected.reasoning.is_none());
  }

  #[test]
  fn usage_sum_keeps_absent_counters_absent() {
    let mut total = UsageSummary {
      input_tokens: Some(10),
      output_tokens: None,
      cost_usd: None,
      ..UsageSummary::default()
    };
    total.add(&UsageSummary {
      input_tokens: Some(5),
      output_tokens: Some(3),
      cost_usd: Some(0.25),
      ..UsageSummary::default()
    });

    assert_eq!(total.input_tokens, Some(15));
    assert_eq!(total.output_tokens, Some(3));
    assert_eq!(total.cost_usd, Some(0.25));
  }
}
