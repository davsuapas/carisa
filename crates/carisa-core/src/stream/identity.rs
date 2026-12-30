//! Canonical deterministic identity for channel emissions and chunks.
//!
//! This module owns the identifier newtypes [`EventId`], [`StreamId`], and
//! [`Attempt`], the crate-internal [`Position`] of an emission, and their
//! derivation for complete messages, stable streams, and chunk events.
//!
//! # Behavior
//!
//! Identifiers are derived from a canonical byte encoding followed by SHA-256.
//! The encoding starts with a length-prefixed domain, then writes every field
//! with its big-endian `u64` length followed by its bytes; text fields use
//! UTF-8 and numeric fields use their big-endian encoding. Optional fields
//! begin with a one-byte presence tag; present fields then carry their length
//! and bytes. Logical positions carry a variant tag so an activity emission
//! and a workflow emission can never collide even if their identifier strings
//! are equal.
//!
//! # Invariants
//!
//! - **Invariant: Identity inputs are deterministic.** There is no clock,
//!   randomness, hash-map iteration, or memory address in the input. The
//!   golden vectors in the tests freeze the byte layout so an accidental
//!   serialization change fails immediately.

#![expect(
  clippy::redundant_pub_crate,
  reason = "the submodule stays crate-private while runtimes consume its \
            crate-internal contracts"
)]

use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::emitter::{Phase, Source};

/// Deterministic identifier of one emitted event.
#[derive(
  Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct EventId(String);

impl EventId {
  /// Returns the canonical hexadecimal identifier.
  pub fn as_str(&self) -> &str {
    &self.0
  }
}

impl fmt::Display for EventId {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(&self.0)
  }
}

/// Deterministic identifier of a chunked stream.
#[derive(
  Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct StreamId(String);

impl StreamId {
  /// Returns the canonical hexadecimal identifier.
  pub fn as_str(&self) -> &str {
    &self.0
  }
}

impl fmt::Display for StreamId {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(&self.0)
  }
}

/// Ordered generation pair of a stream attempt.
///
/// The first component is the activity attempt and the second is the local
/// generation. Comparing the pair ensures a new Temporal attempt always
/// supersedes an earlier local repetition; the first attempt is `(1, 0)`.
#[derive(
  Debug,
  Clone,
  Copy,
  PartialEq,
  Eq,
  PartialOrd,
  Ord,
  Hash,
  Serialize,
  Deserialize,
)]
pub struct Attempt {
  activity: u32,
  generation: u32,
}

impl Attempt {
  /// Builds an attempt pair from its activity and local-generation parts.
  pub(crate) const fn new(activity: u32, generation: u32) -> Self {
    Self {
      activity,
      generation,
    }
  }

  /// Returns the activity attempt component.
  pub const fn activity(self) -> u32 {
    self.activity
  }

  /// Returns the local generation component.
  pub const fn generation(self) -> u32 {
    self.generation
  }
}

/// Domain tag for complete-message event identifiers.
const EVENT_DOMAIN: &[u8] = b"carisa.stream.event.v1";
/// Domain tag for stream identifiers.
const STREAM_DOMAIN: &[u8] = b"carisa.stream.stream.v1";
/// Domain tag for chunk event identifiers.
const CHUNK_EVENT_DOMAIN: &[u8] = b"carisa.stream.chunk-event.v1";
/// Variant tag for an activity logical position.
const ACTIVITY_POSITION_TAG: [u8; 1] = [0];
/// Variant tag for a workflow logical position.
const WORKFLOW_POSITION_TAG: [u8; 1] = [1];
/// Presence tag for an absent optional field.
const ABSENT_TAG: [u8; 1] = [0];
/// Presence tag for a present optional field.
const PRESENT_TAG: [u8; 1] = [1];

/// Logical position of an emission inside its execution.
///
/// Activity emissions use the deterministic `message_id` and, when the
/// emission belongs to a tool call, its `call_id`. Workflow emissions use the
/// deterministic emission identifier produced by the workflow's own replay-safe
/// generator.
#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "activity and workflow runtimes build logical positions"
  )
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Position {
  /// Position inside an activity.
  Activity {
    /// Deterministic message identifier.
    message_id: String,
    /// Deterministic tool-call identifier, when applicable.
    call_id: Option<String>,
  },
  /// Position inside a workflow.
  Workflow {
    /// Deterministic emission identifier.
    emission_id: String,
  },
}

/// Canonical encoder over the SHA-256 state.
struct Canonical {
  hasher: Sha256,
}

impl Canonical {
  /// Starts a domain-separated canonical input.
  fn new(domain: &[u8]) -> Self {
    let mut hasher = Sha256::new();
    update_field(&mut hasher, domain);

    Self { hasher }
  }

  /// Appends one required field.
  fn field(&mut self, bytes: &[u8]) {
    update_field(&mut self.hasher, bytes);
  }

  /// Appends one optional field with an explicit presence tag.
  fn optional(&mut self, value: Option<&str>) {
    match value {
      Some(value) => {
        self.hasher.update(PRESENT_TAG);
        self.field(value.as_bytes());
      }
      None => self.hasher.update(ABSENT_TAG),
    }
  }

  /// Appends a tagged logical position.
  fn position(&mut self, position: &Position) {
    match position {
      Position::Activity {
        message_id,
        call_id,
      } => {
        self.hasher.update(ACTIVITY_POSITION_TAG);
        self.field(message_id.as_bytes());
        self.optional(call_id.as_deref());
      }
      Position::Workflow { emission_id } => {
        self.hasher.update(WORKFLOW_POSITION_TAG);
        self.field(emission_id.as_bytes());
      }
    }
  }

  /// Returns the lowercase hexadecimal SHA-256 digest of the input.
  fn finish(self) -> String {
    encode_hex(self.hasher.finalize().as_slice())
  }
}

/// Writes a length-prefixed field into the digest.
fn update_field(hasher: &mut Sha256, bytes: &[u8]) {
  let length = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
  hasher.update(length.to_be_bytes());
  hasher.update(bytes);
}

/// Encodes digest bytes as lowercase hexadecimal.
fn encode_hex(bytes: &[u8]) -> String {
  const HEX: &[u8; 16] = b"0123456789abcdef";
  let mut output = String::with_capacity(bytes.len().saturating_mul(2));
  for &byte in bytes {
    let high = usize::from(byte >> 4);
    let low = usize::from(byte & 0x0f);
    if let (Some(high), Some(low)) = (HEX.get(high), HEX.get(low)) {
      output.push(char::from(*high));
      output.push(char::from(*low));
    }
  }
  output
}

/// Derives the `event_id` of a complete emission from its logical position.
///
/// An activity emission hashes `agent_id`, `session_id`, the activity position
/// (`message_id` and optional `call_id`), `kind`, and the optional `key`. A
/// workflow emission hashes `agent_id`, `session_id`, its emission identifier,
/// `kind`, and the optional `key`.
pub(crate) fn complete_event_id(
  source: &Source,
  position: &Position,
  kind: &str,
  key: Option<&str>,
) -> EventId {
  let mut canonical = Canonical::new(EVENT_DOMAIN);
  canonical.field(source.agent_id().as_bytes());
  canonical.field(source.session_id().as_bytes());
  canonical.position(position);
  canonical.field(kind.as_bytes());
  canonical.optional(key);
  EventId(canonical.finish())
}

/// Derives the stable `stream_id` from the source and the stream key.
///
/// The identifier depends on the source identity, logical position, `kind`,
/// and optional `key`.
/// It intentionally has no attempt or time component, so retries of a stream
/// keep the same `stream_id`.
#[cfg_attr(
  not(test),
  expect(dead_code, reason = "legacy golden vectors use this identifier")
)]
pub(crate) fn stream_id(
  source: &Source,
  kind: &str,
  key: Option<&str>,
) -> StreamId {
  let mut canonical = Canonical::new(STREAM_DOMAIN);
  canonical.field(source.agent_id().as_bytes());
  canonical.field(source.session_id().as_bytes());
  canonical.field(kind.as_bytes());
  canonical.optional(key);
  StreamId(canonical.finish())
}

/// Derives a position-aware stable stream identifier.
pub(crate) fn positioned_stream_id(
  source: &Source,
  position: &Position,
  kind: &str,
  key: Option<&str>,
) -> StreamId {
  let mut canonical = Canonical::new(STREAM_DOMAIN);
  canonical.field(source.agent_id().as_bytes());
  canonical.field(source.session_id().as_bytes());
  canonical.position(position);
  canonical.field(kind.as_bytes());
  canonical.optional(key);
  StreamId(canonical.finish())
}

/// Returns the canonical one-byte tag of a chunk phase.
const fn phase_tag(phase: Phase) -> u8 {
  match phase {
    Phase::Start => 0,
    Phase::Delta => 1,
    Phase::End => 2,
    Phase::Error => 3,
  }
}

/// Derives the `event_id` of one chunk inside a stream.
///
/// The identifier hashes the source, the stable `stream_id`, the ordered
/// attempt pair, the phase tag, and the chunk index. Retries of the same chunk
/// keep the same identifier; a new index, phase, or attempt changes it.
pub(crate) fn chunk_event_id(
  source: &Source,
  stream_id: &StreamId,
  attempt: Attempt,
  phase: Phase,
  index: u32,
) -> EventId {
  let mut canonical = Canonical::new(CHUNK_EVENT_DOMAIN);
  canonical.field(source.agent_id().as_bytes());
  canonical.field(source.session_id().as_bytes());
  canonical.field(stream_id.as_str().as_bytes());
  canonical.field(&[phase_tag(phase)]);
  canonical.field(&u64::from(attempt.activity()).to_be_bytes());
  canonical.field(&u64::from(attempt.generation()).to_be_bytes());
  canonical.field(&u64::from(index).to_be_bytes());
  EventId(canonical.finish())
}

#[cfg(test)]
mod tests {
  use rstest::rstest;

  use super::*;

  fn source() -> Source {
    Source::new("agent-1", "session-1")
  }

  #[test]
  fn golden_complete_activity_event_with_call_id() {
    let position = Position::Activity {
      message_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
      call_id: Some("call-1".to_owned()),
    };

    assert_eq!(
      complete_event_id(&source(), &position, "llm.text", None).as_str(),
      "e493699a656d356c91e8c84f03860fe5b586f4de885dd00dbc0a43335d11d6e7"
    );
  }

  #[test]
  fn golden_complete_activity_event_with_key() {
    let position = Position::Activity {
      message_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
      call_id: None,
    };

    assert_eq!(
      complete_event_id(&source(), &position, "tool.called", Some("question"))
        .as_str(),
      "5d8a04646c9241a336ba050b4db9e343531c044641833d93229c0a918fd3279f"
    );
  }

  #[test]
  fn golden_complete_workflow_event() {
    let position = Position::Workflow {
      emission_id: "01ARZ3NDEKTSV4RRFFQ69G5FAW".to_owned(),
    };

    assert_eq!(
      complete_event_id(&source(), &position, "agent.event", None).as_str(),
      "3cbdcd38a49f0b78dcd6b489c45c63b0173cf14e589d5d76033dd3243adb25ec"
    );
  }

  #[test]
  fn golden_stream_ids() {
    let source = source();

    assert_eq!(
      stream_id(&source, "llm.text", Some("message-1")).as_str(),
      "638e485ba8cef73f67ec2d29cf0848357f3a59e9962441986b1617f926eca1c7"
    );
    assert_eq!(
      stream_id(&source, "llm.text", None).as_str(),
      "546d6ff95c08278369066d6f712206c6396d2097364a716299f407ac39ff3855"
    );
  }

  #[rstest]
  #[case::split_after_one("a", "bc", "ab", "c")]
  #[case::split_after_two("ab", "cde", "abc", "de")]
  fn field_boundaries_are_unambiguous(
    #[case] first_agent: &str,
    #[case] first_session: &str,
    #[case] second_agent: &str,
    #[case] second_session: &str,
  ) {
    let first = complete_event_id(
      &Source::new(first_agent, first_session),
      &Position::Workflow {
        emission_id: "emission".to_owned(),
      },
      "kind",
      None,
    );
    let second = complete_event_id(
      &Source::new(second_agent, second_session),
      &Position::Workflow {
        emission_id: "emission".to_owned(),
      },
      "kind",
      None,
    );

    assert_ne!(first, second);
  }

  #[test]
  fn optional_absent_and_empty_are_distinct() {
    let position = Position::Workflow {
      emission_id: "emission".to_owned(),
    };

    let absent = complete_event_id(&source(), &position, "kind", None);
    let empty = complete_event_id(&source(), &position, "kind", Some(""));

    assert_ne!(absent, empty);
  }

  #[test]
  fn position_kinds_are_domain_separated() {
    let activity = complete_event_id(
      &source(),
      &Position::Activity {
        message_id: "same".to_owned(),
        call_id: None,
      },
      "kind",
      None,
    );
    let workflow = complete_event_id(
      &source(),
      &Position::Workflow {
        emission_id: "same".to_owned(),
      },
      "kind",
      None,
    );

    assert_ne!(activity, workflow);
  }

  #[test]
  fn event_and_stream_domains_are_separated() {
    let event = complete_event_id(
      &source(),
      &Position::Workflow {
        emission_id: "message-1".to_owned(),
      },
      "llm.text",
      None,
    );

    assert_ne!(
      event.as_str(),
      stream_id(&source(), "llm.text", Some("message-1")).as_str()
    );
  }

  #[test]
  fn golden_chunk_event_ids() {
    let source = source();
    let stream = stream_id(&source, "llm.text", Some("message-1"));

    assert_eq!(
      chunk_event_id(&source, &stream, Attempt::new(1, 0), Phase::Start, 0)
        .as_str(),
      "220d9db0dccc2f4a2929f714a85427407f658371045fa8e6cbbfdaa8c15a3a43"
    );
    assert_eq!(
      chunk_event_id(&source, &stream, Attempt::new(2, 1), Phase::Delta, 3)
        .as_str(),
      "463885fd1a035bf55651a8fc92f23af9ff478184f5d82cd5b6a2460cf30a25e3"
    );
    assert_eq!(
      chunk_event_id(&source, &stream, Attempt::new(2, 1), Phase::Error, 4)
        .as_str(),
      "8d6ae24b93d8fe2f2a7e19c1175ec368a0e318f55eaab07eeb58a81ffe2017cd"
    );
  }

  #[rstest]
  #[case::phase(Phase::Start, 0)]
  #[case::attempt_activity(Phase::Delta, 1)]
  #[case::attempt_generation(Phase::Delta, 2)]
  #[case::index(Phase::Delta, 3)]
  fn chunk_event_id_depends_on_every_component(
    #[case] phase: Phase,
    #[case] variant: u8,
  ) {
    let source = source();
    let stream = stream_id(&source, "llm.text", None);
    let base =
      chunk_event_id(&source, &stream, Attempt::new(1, 0), Phase::Delta, 0);
    let changed = match variant {
      0 => chunk_event_id(&source, &stream, Attempt::new(1, 0), phase, 0),
      1 => chunk_event_id(&source, &stream, Attempt::new(2, 0), phase, 0),
      2 => chunk_event_id(&source, &stream, Attempt::new(1, 1), phase, 0),
      _ => chunk_event_id(&source, &stream, Attempt::new(1, 0), phase, 1),
    };

    assert_ne!(base, changed);
  }

  #[test]
  fn derivation_is_repeatable_without_clock_or_randomness() {
    let position = Position::Activity {
      message_id: "message".to_owned(),
      call_id: Some("call".to_owned()),
    };

    let first = complete_event_id(&source(), &position, "kind", Some("key"));
    let second = complete_event_id(&source(), &position, "kind", Some("key"));

    assert_eq!(first, second);
  }
}
