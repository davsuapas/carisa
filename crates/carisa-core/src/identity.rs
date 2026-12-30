//! Shared identifiers used across subsystems.
//!
//! These aliases provide consistent names for agent and session identifiers
//! without coupling consumers to a particular subsystem.
//!
//! # Behavior
//!
//! `AgentId` and `SessionId` are `String` aliases. [`generate_id`] returns a
//! fresh ULID for a new identifier. `next_ulid` returns a ULID greater than
//! `last` even when timestamps do not advance, using the timestamp and
//! entropy supplied by the caller so workflow code can use Temporal's
//! replay-safe clock and random generator; it returns `None` only when the
//! ULID space is exhausted.

use ulid::Ulid;

/// Identifier of an agent.
pub type AgentId = String;
/// Identifier of an agent session.
pub type SessionId = String;

/// Generates a ULID for a new identifier.
#[must_use]
pub fn generate_id() -> String {
  Ulid::generate().to_string()
}

/// Returns a ULID greater than `last`, even when timestamps do not advance.
///
/// The timestamp and entropy are supplied by the caller so workflow code can
/// use Temporal's replay-safe clock and random generator. Returns `None` only
/// when the ULID space is exhausted.
#[must_use]
pub(crate) fn next_ulid(
  last: Option<Ulid>,
  now_ms: u64,
  entropy: u128,
) -> Option<Ulid> {
  let candidate = Ulid::from_parts(now_ms, entropy);
  match last {
    Some(last) if candidate <= last => last.increment().map_or_else(
      |overflowed| (overflowed > last).then_some(overflowed),
      Some,
    ),
    _ => Some(candidate),
  }
}

#[cfg(test)]
mod tests {
  use rstest::rstest;

  use super::*;

  #[test]
  fn generated_ids_are_unique_ulids() {
    let first = generate_id();
    let second = generate_id();

    assert_eq!(first.len(), 26);
    assert_eq!(second.len(), 26);
    assert_ne!(first, second);
  }

  #[rstest]
  #[case(None, 10, 20, 10, 20)]
  #[case(Some(Ulid::from_parts(10, 20)), 10, 20, 10, 21)]
  #[case(Some(Ulid::from_parts(10, 20)), 10, 19, 10, 21)]
  #[case(Some(Ulid::from_parts(10, 20)), 9, 0, 10, 21)]
  fn next_ulid_is_monotonic(
    #[case] last: Option<Ulid>,
    #[case] now_ms: u64,
    #[case] entropy: u128,
    #[case] expected_timestamp: u64,
    #[case] expected_entropy: u128,
  ) {
    let id = next_ulid(last, now_ms, entropy);

    assert_eq!(
      id,
      Some(Ulid::from_parts(expected_timestamp, expected_entropy))
    );
    if let Some(last) = last {
      assert!(id.is_some_and(|id| id > last));
    }
  }

  #[test]
  fn next_ulid_reports_exhaustion_at_the_maximum_value() {
    assert_eq!(next_ulid(Some(Ulid::max()), u64::MAX, u128::MAX), None);
  }
}
