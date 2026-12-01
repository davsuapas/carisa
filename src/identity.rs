//! Shared identifiers used across subsystems.
//!
//! These aliases provide consistent names for agent and session identifiers
//! without coupling consumers to a particular subsystem.

/// Identifier of an agent.
pub type AgentId = String;
/// Identifier of an agent session.
pub type SessionId = String;

/// Generates a ULID for a new identifier.
#[must_use]
pub fn generate_id() -> String {
  ulid::Ulid::generate().to_string()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn generated_ids_are_unique_ulids() {
    let first = generate_id();
    let second = generate_id();

    assert_eq!(first.len(), 26);
    assert_eq!(second.len(), 26);
    assert_ne!(first, second);
  }
}
