//! Provider-neutral contract of one completion turn.
//!
//! The activity boundary does not carry rig types: the workflow, the Event
//! History, and the result only see the values defined here. A
//! [`FinalMessage`] is a projection of the assistant turn produced by the
//! model; the raw rig [`Message`] stays in session storage, referenced by its
//! identifier, so the model can replay its own turns unchanged.
//!
//! # A response is never a tool call
//!
//! The request never advertises tools, so a tool call is not a step of the
//! loop: it is a failed turn. [`classify_response`] enforces that invariant
//! for complete and incomplete calls alike, rejects provider failures and
//! filtered content, and marks the turn truncated when the output-token limit
//! cut it. If a gateway injects tools, the workflow fails with a clear cause
//! instead of an opaque provider error.
//!
//! [`Message`]: rig_core::completion::Message

#![expect(
  unreachable_pub,
  reason = "the turn contract is re-exported selectively by agent.rs; the \
            activity input and output stay crate-internal but the Temporal \
            macro requires public interface types"
)]

use rig_core::completion::{
  CompletionResponse, FinishReason, Usage, message::StopReason,
};
use serde::{Deserialize, Serialize};

use crate::identity::{AgentId, SessionId};
use crate::session::MessageId;

/// Provider-neutral projection of the assistant message.
///
/// Only text and reasoning are exposed; provider items stay in the stored raw
/// message. The result never carries tool calls.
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
    }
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
}

/// Result of one completion activity attempt.
///
/// The raw assistant message stays in session storage and is referenced by
/// [`Self::message_id`]; the projection of the assistant message is attached
/// by [`final_message`] when the turn is usable, keeping the Event History
/// small.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LlmTurnOutput {
  /// Identifier of the stored assistant message, if the model returned one.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub message_id: Option<MessageId>,
  /// Projection of the final assistant message, when the turn is usable.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub final_message: Option<FinalMessage>,
  /// Token usage and cost of this turn.
  pub usage: UsageSummary,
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
  /// The model requested tool calls, which this loop never advertises.
  #[error("the model requested {calls} tool call(s) but no tools are defined")]
  UnexpectedToolCalls {
    /// Number of calls the provider returned, complete or not.
    calls: usize,
  },
}

/// Classifies a completion response for the state machine.
///
/// The request never advertises tools, so any tool call fails the turn,
/// whether the provider ended it half-way or not. Provider errors, aborted
/// turns, filtered content, and unknown stop reasons fail without retrying:
/// they are not transient. Every other turn is usable, and a turn cut by the
/// output-token limit is marked truncated.
///
/// # Errors
///
/// [`TurnFailure::Failed`] when the provider reports `Error`, `Aborted`,
/// filtered content, or an unknown stop reason. [`TurnFailure::UnexpectedToolCalls`]
/// when the response carries at least one tool call.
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

  let calls = response.tool_calls().count();
  if calls > 0 {
    return Err(TurnFailure::UnexpectedToolCalls { calls });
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

/// Projects the final assistant message of a response.
///
/// The projection is provider-neutral; the raw message stays in storage.
pub fn final_message(response: &CompletionResponse) -> FinalMessage {
  let reasoning = response.reasoning();
  FinalMessage {
    text: response.text(),
    reasoning: (!reasoning.is_empty()).then_some(reasoning),
  }
}

#[cfg(test)]
mod tests {
  use rig_core::{
    completion::{CompletionRequest, message::CallId},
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
  fn tool_calls_fail_the_turn() {
    let turn = MockTurn::tool_call("call-1", "search", serde_json::json!({}));
    let response = futures::executor::block_on(response(turn));

    assert_eq!(
      classify_response(&response),
      Err(TurnFailure::UnexpectedToolCalls { calls: 1 })
    );
  }

  #[test]
  fn unfinished_tool_calls_also_fail() {
    let turn = MockTurn::tool_call("call-1", "search", serde_json::json!({}));
    let response = futures::executor::block_on(response(turn))
      .with_unfinished_calls([CallId::from_wire("call-1")]);

    assert_eq!(
      classify_response(&response),
      Err(TurnFailure::UnexpectedToolCalls { calls: 1 })
    );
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
  fn an_output_without_a_projection_keeps_the_event_history_small() {
    let output = LlmTurnOutput {
      message_id: Some("01JGFJJZ00AAAAAAAAAAAAAAAA".to_owned()),
      ..LlmTurnOutput::default()
    };
    let json = serde_json::to_value(&output).expect("output serializes");

    assert!(json.get("final_message").is_none());
    assert!(json.get("usage").is_some());
    assert!(json.get("message_id").is_some());
    assert!(json.get("finish").is_none());
    assert!(json.get("tool_calls").is_none());
    assert!(json.get("truncated").is_none());
  }

  #[test]
  fn final_output_serializes_the_projection() {
    let output = LlmTurnOutput {
      message_id: Some("01JGFJJZ00AAAAAAAAAAAAAAAA".to_owned()),
      final_message: Some(FinalMessage {
        text: "the answer".to_owned(),
        reasoning: Some("thinking".to_owned()),
      }),
      ..LlmTurnOutput::default()
    };
    let json = serde_json::to_value(&output).expect("output serializes");

    assert_eq!(
      json
        .get("final_message")
        .and_then(|value| value.get("text")),
      Some(&serde_json::json!("the answer"))
    );
    assert!(json.get("raw").is_none());
    assert!(json.get("choice").is_none());
    assert!(json.get("origin").is_none());
    assert!(json.get("finish").is_none());
    assert!(json.get("tool_calls").is_none());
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
