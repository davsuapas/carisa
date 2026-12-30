//! Name-only tool declarations and their originating scope.
//!
//! Platform, agent, and skill builders store only tool names. When those
//! declarations enter the catalog they are normalized into [`ToolDeclaration`]
//! values that keep the origin for diagnostics and skill hints.
//!
//! # Behavior
//!
//! Duplicates inside the same declaration are removed while the first
//! occurrence keeps its position. Canonical-name validation happens when the
//! value is built or validated; an invalid name reports its
//! [`DeclarationOrigin`] (`platform`, `agent` or `skill` with the identifier).

#![expect(
  clippy::redundant_pub_crate,
  reason = "submodules stay private and their items are never re-exported"
)]

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::descriptor::{CanonicalName, DescriptorError};

/// The platform, agent, or skill that declared a tool name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DeclarationOrigin {
  /// Declared directly on the platform.
  Platform,
  /// Declared directly on a configured agent.
  Agent(String),
  /// Declared on a skill attached to an agent.
  Skill(String),
}

impl fmt::Display for DeclarationOrigin {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Platform => formatter.write_str("platform"),
      Self::Agent(id) => write!(formatter, "agent `{id}`"),
      Self::Skill(id) => write!(formatter, "skill `{id}`"),
    }
  }
}

/// A validated tool name together with where it was declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolDeclaration {
  name: CanonicalName,
  origin: DeclarationOrigin,
}

impl ToolDeclaration {
  /// Returns the declared canonical tool name.
  pub(crate) const fn name(&self) -> &CanonicalName {
    &self.name
  }

  /// Returns the origin that declared the tool.
  pub(crate) const fn origin(&self) -> &DeclarationOrigin {
    &self.origin
  }
}

/// Error reported for an invalid tool name in a declaration.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum DeclarationError {
  /// The declaration contains a name that is not canonical.
  #[error("invalid tool declaration at {origin}: {source}")]
  InvalidName {
    /// Scope that contained the invalid name.
    origin: DeclarationOrigin,
    /// Underlying name validation error.
    #[source]
    source: DescriptorError,
  },
}

/// Removes duplicate names from one declaration, preserving first order.
///
/// Builders call this while storing names so duplicate input never creates
/// duplicate catalog entries or diagnostics. Validation of the canonical form
/// happens when the value is built or validated.
pub(crate) fn normalize_declared_names(
  names: impl IntoIterator<Item = impl Into<String>>,
) -> Vec<String> {
  let mut seen = HashSet::new();
  let mut normalized = Vec::new();
  for name in names {
    let name = name.into();
    if seen.insert(name.clone()) {
      normalized.push(name);
    }
  }
  normalized
}

/// Validates every declared name in a single scope.
pub(crate) fn validate_declared_names(
  names: &[String],
) -> Result<(), DescriptorError> {
  for name in names {
    CanonicalName::parse(name)?;
  }
  Ok(())
}

/// Converts one scope's names into validated declarations.
pub(crate) fn declarations(
  names: &[String],
  origin: &DeclarationOrigin,
) -> Result<Vec<ToolDeclaration>, DeclarationError> {
  let mut seen = HashSet::new();
  let mut resolved = Vec::with_capacity(names.len());
  for raw in names {
    let name = CanonicalName::parse(raw).map_err(|source| {
      DeclarationError::InvalidName {
        origin: origin.clone(),
        source,
      }
    })?;
    if seen.insert(name.as_str().to_owned()) {
      resolved.push(ToolDeclaration {
        name,
        origin: origin.clone(),
      });
    }
  }
  Ok(resolved)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
  }

  #[test]
  fn normalization_deduplicates_and_preserves_order() {
    let normalized =
      normalize_declared_names(["search", "lookup", "search", "notify"]);

    assert_eq!(normalized, vec!["search", "lookup", "notify"]);
  }

  #[test]
  fn declarations_keep_origin_and_deduplicate_names() {
    let origin = DeclarationOrigin::Agent("support".to_owned());

    let resolved =
      declarations(&names(&["search", "search", "lookup"]), &origin)
        .expect("names are canonical");
    let [first, second] = resolved.as_slice() else {
      unreachable!("exactly two unique declarations were provided");
    };

    assert_eq!(first.name().as_str(), "search");
    assert_eq!(second.name().as_str(), "lookup");
    assert_eq!(
      first.origin(),
      &DeclarationOrigin::Agent("support".to_owned())
    );
  }

  #[rstest::rstest]
  #[case::platform(DeclarationOrigin::Platform, "platform")]
  #[case::agent(
    DeclarationOrigin::Agent("support".to_owned()),
    "agent `support`"
  )]
  #[case::skill(
    DeclarationOrigin::Skill("orders".to_owned()),
    "skill `orders`"
  )]
  fn declarations_report_the_origin_of_invalid_names(
    #[case] origin: DeclarationOrigin,
    #[case] expected: &str,
  ) {
    let error = declarations(&names(&["Search"]), &origin)
      .expect_err("uppercase name is invalid");

    assert!(error.to_string().contains(expected), "{error}");
  }

  #[test]
  fn validation_rejects_non_canonical_names() {
    let error = validate_declared_names(&names(&["search", "bad name"]))
      .expect_err("whitespace is invalid");

    assert!(error.to_string().contains("bad name"));
  }
}
