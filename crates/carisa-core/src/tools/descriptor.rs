//! Canonical tool names, versions, and compatibility primitives.
//!
//! Names and versions are validated when they are constructed so descriptors,
//! declarations, and snapshots never carry malformed identifiers.
//!
//! # Behavior
//!
//! Names use lowercase ASCII letters, digits, `_`, and `-`, start with a
//! lowercase ASCII letter, and contain at most 64 characters; parsing never
//! rewrites a name. Versions are strict `MAJOR.MINOR.PATCH` triples.
//!
//! Only the major component participates in compatibility: a compiled `1.5.0`
//! satisfies a locked major `1`, while a different major is a conflict.
//!
//! # Limits
//!
//! Persistent version locking across deployments and range resolution are out
//! of scope for this build: only the major is compared between declarations,
//! the compiled binary, and the run snapshot.

#![expect(
  clippy::redundant_pub_crate,
  reason = "submodules stay private and their items are never re-exported"
)]

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::metadata::{ToolKind, ToolMetadata};

/// Maximum accepted length of a canonical tool name.
const MAX_NAME_LEN: usize = 64;

/// Errors reported while parsing a canonical name or version.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum DescriptorError {
  /// The tool name is empty, too long, or contains unsupported characters.
  #[error("invalid tool name `{name}`: {message}")]
  InvalidName {
    /// The rejected value.
    name: String,
    /// Why the value was rejected.
    message: &'static str,
  },
  /// The version is not a `MAJOR.MINOR.PATCH` triple.
  #[error("invalid tool version `{version}`: {message}")]
  InvalidVersion {
    /// The rejected value.
    version: String,
    /// Why the value was rejected.
    message: &'static str,
  },
}

impl DescriptorError {
  fn invalid_name(name: &str, message: &'static str) -> Self {
    Self::InvalidName {
      name: name.to_owned(),
      message,
    }
  }

  fn invalid_version(version: &str, message: &'static str) -> Self {
    Self::InvalidVersion {
      version: version.to_owned(),
      message,
    }
  }
}

/// A validated canonical tool name.
///
/// Names use lowercase ASCII letters, digits, `_`, and `-`, start with a
/// letter, and contain at most 64 characters. The canonical form is the value
/// itself: parsing never rewrites a name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct CanonicalName(String);

impl CanonicalName {
  /// Parses and validates a canonical tool name.
  pub(crate) fn parse(value: &str) -> Result<Self, DescriptorError> {
    if value.is_empty() {
      return Err(DescriptorError::invalid_name(value, "must not be empty"));
    }
    if value.len() > MAX_NAME_LEN {
      return Err(DescriptorError::invalid_name(
        value,
        "must be at most 64 bytes",
      ));
    }

    let mut chars = value.chars();
    let Some(first) = chars.next() else {
      return Err(DescriptorError::invalid_name(value, "must not be empty"));
    };
    if !first.is_ascii_lowercase() {
      return Err(DescriptorError::invalid_name(
        value,
        "must start with a lowercase ASCII letter",
      ));
    }
    if !chars.all(|ch| {
      ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-'
    }) {
      return Err(DescriptorError::invalid_name(
        value,
        "may only contain lowercase ASCII letters, digits, `_`, and `-`",
      ));
    }

    Ok(Self(value.to_owned()))
  }

  /// Returns the canonical name text.
  pub(crate) fn as_str(&self) -> &str {
    &self.0
  }
}

impl fmt::Display for CanonicalName {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(&self.0)
  }
}

/// The compatibility-bearing component of a tool version.
#[derive(
  Debug,
  Clone,
  Copy,
  PartialEq,
  Eq,
  Hash,
  PartialOrd,
  Ord,
  Serialize,
  Deserialize,
)]
#[serde(transparent)]
pub(crate) struct Major(u64);

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "major accessors support compatibility diagnostics and tests"
  )
)]
impl Major {
  /// Creates a major component.
  pub(crate) const fn new(value: u64) -> Self {
    Self(value)
  }

  /// Returns the numeric component.
  pub(crate) const fn get(self) -> u64 {
    self.0
  }
}

impl fmt::Display for Major {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(formatter, "{}", self.0)
  }
}

/// A `MAJOR.MINOR.PATCH` version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct Version {
  major: Major,
  minor: u64,
  patch: u64,
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "version compatibility accessors support diagnostics and tests"
  )
)]
impl Version {
  /// Parses a strict `MAJOR.MINOR.PATCH` version.
  pub(crate) fn parse(value: &str) -> Result<Self, DescriptorError> {
    let mut parts = value.split('.');
    let major = parse_component(parts.next(), value)?;
    let minor = parse_component(parts.next(), value)?;
    let patch = parse_component(parts.next(), value)?;
    if parts.next().is_some() {
      return Err(DescriptorError::invalid_version(
        value,
        "expected exactly MAJOR.MINOR.PATCH",
      ));
    }

    Ok(Self {
      major: Major::new(major),
      minor,
      patch,
    })
  }

  /// Returns the compatibility-bearing major component.
  pub(crate) const fn major(self) -> Major {
    self.major
  }

  /// Returns `true` when both versions share the same major.
  pub(crate) const fn is_compatible_with(self, other: Self) -> bool {
    self.major.get() == other.major.get()
  }
}

impl fmt::Display for Version {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
  }
}

/// Small, workflow-safe information about one compiled tool definition.
///
/// The descriptor carries the validated name, the model-facing description,
/// and validated metadata. It does not carry the constructed instance or the
/// Rig schema, so a run snapshot can freeze it without copying tool clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolDescriptor {
  name: CanonicalName,
  description: String,
  metadata: ToolMetadata,
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "descriptor accessors support registry diagnostics and tests"
  )
)]
impl ToolDescriptor {
  /// Assembles a descriptor from already validated parts.
  pub(crate) const fn new(
    name: CanonicalName,
    description: String,
    metadata: ToolMetadata,
  ) -> Self {
    Self {
      name,
      description,
      metadata,
    }
  }

  /// Returns the canonical tool name.
  pub(crate) const fn name(&self) -> &CanonicalName {
    &self.name
  }

  /// Returns the model-facing tool description.
  pub(crate) fn description(&self) -> &str {
    &self.description
  }

  /// Returns the validated tool metadata.
  pub(crate) const fn metadata(&self) -> &ToolMetadata {
    &self.metadata
  }

  /// Returns the declared tool version.
  pub(crate) const fn version(&self) -> Version {
    self.metadata.version()
  }

  /// Returns the declared tool kind.
  pub(crate) const fn kind(&self) -> ToolKind {
    self.metadata.kind()
  }
}

fn parse_component(
  part: Option<&str>,
  whole: &str,
) -> Result<u64, DescriptorError> {
  let Some(part) = part else {
    return Err(DescriptorError::invalid_version(
      whole,
      "expected exactly MAJOR.MINOR.PATCH",
    ));
  };
  if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
    return Err(DescriptorError::invalid_version(
      whole,
      "each component must be an unsigned decimal integer",
    ));
  }
  part
    .parse::<u64>()
    .map_err(|_| DescriptorError::invalid_version(whole, "component overflows"))
}

#[cfg(test)]
mod tests {
  use rstest::rstest;

  use super::*;

  #[rstest]
  #[case("search")]
  #[case("search_v2")]
  #[case("search-v2")]
  #[case("s")]
  fn canonical_name_accepts_valid_values(#[case] value: &str) {
    let name = CanonicalName::parse(value).expect("name is valid");

    assert_eq!(name.as_str(), value);
    assert_eq!(name.to_string(), value);
  }

  #[rstest]
  #[case("", "must not be empty")]
  #[case("Search", "must start with a lowercase ASCII letter")]
  #[case("1search", "must start with a lowercase ASCII letter")]
  #[case("search tool", "may only contain")]
  #[case("search.tool", "may only contain")]
  #[case("search/tool", "may only contain")]
  fn canonical_name_rejects_invalid_values(
    #[case] value: &str,
    #[case] expected: &str,
  ) {
    let error = CanonicalName::parse(value).expect_err("name is invalid");

    assert!(error.to_string().contains(expected), "{error}");
  }

  #[test]
  fn canonical_name_rejects_values_longer_than_the_limit() {
    let value = "a".repeat(MAX_NAME_LEN + 1);

    let error = CanonicalName::parse(&value).expect_err("name is too long");

    assert!(error.to_string().contains("64"));
  }

  #[rstest]
  #[case("0.0.0", 0, 0, 0)]
  #[case("1.2.3", 1, 2, 3)]
  #[case("10.20.30", 10, 20, 30)]
  fn version_parses_major_minor_patch(
    #[case] value: &str,
    #[case] major: u64,
    #[case] minor: u64,
    #[case] patch: u64,
  ) {
    let version = Version::parse(value).expect("version is valid");

    assert_eq!(version.major().get(), major);
    assert_eq!(version.to_string(), format!("{major}.{minor}.{patch}"));
  }

  #[rstest]
  #[case("1.2")]
  #[case("1.2.3.4")]
  #[case("1.2.x")]
  #[case("1..3")]
  #[case("-1.2.3")]
  #[case("1.2.3-beta")]
  #[case("999999999999999999999999999999.0.0")]
  fn version_rejects_malformed_values(#[case] value: &str) {
    assert!(Version::parse(value).is_err(), "{value} should be rejected");
  }

  #[test]
  fn compatibility_depends_only_on_the_major() {
    let compiled = Version::parse("1.5.0").expect("valid");
    let locked = Version::parse("1.0.0").expect("valid");
    let other_major = Version::parse("2.0.0").expect("valid");

    assert!(compiled.is_compatible_with(locked));
    assert!(!compiled.is_compatible_with(other_major));
    assert_eq!(compiled.major(), Major::new(1));
    assert_eq!(other_major.major().to_string(), "2");
  }
}
