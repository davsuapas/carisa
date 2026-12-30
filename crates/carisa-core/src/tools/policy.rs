//! Tool defaults, failure policy, and effective-value cascade.
//!
//! Platform and agent builders configure optional tool defaults through
//! [`ToolConfig`].
//!
//! # Behavior
//!
//! ## Effective-value cascade
//!
//! Each level only overrides the properties it sets, so the effective value of
//! `timeout`, `total_timeout`, `heartbeat`, `max_output`, and `retries` is
//! resolved property by property in the order tool → agent → platform →
//! built-in default (`5s`, `timeout × attempts`, `min(30 s, 80 % timeout)`,
//! `8KiB`, `3`). A non-idempotent activity tool always resolves one attempt
//! regardless of inherited defaults. The derived heartbeat is computed after
//! resolving the timeout, and resolved tools validate `0 < heartbeat <
//! timeout` and `total_timeout >= timeout`.
//!
//! Durations use a positive integer with `ms`, `s`, `m`, or `h`; sizes use a
//! positive integer with `B`, `KiB`, or `MiB`. Units are case-sensitive and
//! fractions are rejected; see the [`ToolConfig`] setters for examples.
//!
//! ## Failure policy
//!
//! The failure policy is independent from that cascade. An agent either keeps
//! the platform policy or replaces it completely for its own tools; when
//! neither level sets one, calls continue after a failed barrier.
//!
//! # How it works
//!
//! ## Ownership of the failure policy
//!
//! The tool itself never declares this policy. The flow is:
//!
//! ```text
//! platform policy + agent override (complete replacement)
//!   -> resolve_failure_policy -> default Continue
//!   -> frozen in ToolSnapshot.failure_policy
//!   -> BatchPlan::complete_block applies it to failed barriers
//! ```
//!
//! The resolved value is frozen per agent in the run snapshot, so the
//! workflow and the pure planner never consult live platform or agent
//! configuration. Only a non-successful barrier activates the policy; a
//! parallel block failure never does.
//!
//! # Design decisions
//!
//! - **Decision: The cascade works property by property.** Each level
//!   substitutes only the properties it declares, so setting `retries` on an
//!   agent does not discard the platform `timeout`. Rejected: replacing the
//!   whole `ToolConfig` at a level, which would surprise operators and force
//!   every level to repeat inherited values. The tool-level declaration
//!   ignores every lower level only for the property it sets; the rest keep
//!   falling through to the built-in defaults (`5s`, `8KiB`, `3`). Affects:
//!   tool, agent, and platform tool defaults.
//! - **Decision: The failure policy is an all-or-nothing override.** The
//!   policy is a single enum, not a set of fields, so merging levels is
//!   meaningless. Rejected: merging policy levels. An agent without the
//!   property inherits the platform value; an agent that sets it replaces the
//!   platform value completely. A missing value in both levels resolves to
//!   `continue`, which keeps later calls running when a barrier fails instead
//!   of silently dropping work. Affects: platform and agent failure-policy
//!   resolution.

#![expect(
  clippy::redundant_pub_crate,
  reason = "submodules stay private and their items are never re-exported"
)]

use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::metadata::{
  Idempotency, MIN_TOOL_MAX_OUTPUT, ToolKind, ToolMetadata,
};

/// Effective timeout used when no level declares one.
pub(crate) const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(5);
/// Effective output limit used when no level declares one.
pub(crate) const DEFAULT_TOOL_MAX_OUTPUT: usize = 8 * 1024;
/// Effective retry budget used when no level declares one.
pub(crate) const DEFAULT_TOOL_RETRIES: u32 = 3;
/// Upper bound for the derived default heartbeat interval.
const DEFAULT_TOOL_MAX_HEARTBEAT: Duration = Duration::from_secs(30);
/// Derived heartbeat fraction of the effective timeout: 80 %.
const DEFAULT_TOOL_HEARTBEAT_PERCENT: u32 = 80;

/// What happens to later tool calls when a barrier fails.
#[derive(
  Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolFailurePolicy {
  /// Continue running later calls after a failed barrier.
  #[default]
  Continue,
  /// Omit every call after a failed barrier.
  Stop,
}

/// Validated defaults for the tools configured at one level.
///
/// Both [`AgentBuilder`](crate::AgentBuilder) and
/// [`AgentPlatformBuilder`](crate::AgentPlatformBuilder) accept a `ToolConfig`
/// through `.tool_config(...)`. Fields not set at a level inherit from the
/// next lower level. Validation happens in [`ToolConfig::build`] and again
/// when the platform or agent is built, so malformed durations, sizes, or
/// zero retries fail before any workflow starts.
///
/// Durations use `ms`, `s`, `m`, or `h` (for example `"250ms"`, `"5s"`,
/// `"2m"`, `"1h"`); sizes use `B`, `KiB`, or `MiB` (for example `"512B"`,
/// `"8KiB"`, `"2MiB"`). Units are case-sensitive.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolConfig {
  timeout: Option<String>,
  total_timeout: Option<String>,
  heartbeat: Option<String>,
  max_output: Option<String>,
  retries: Option<u32>,
}

impl ToolConfig {
  /// Sets the per-attempt timeout for tools at this level.
  ///
  /// Accepted values are a positive integer followed by a unit:
  /// `ms` (milliseconds), `s` (seconds), `m` (minutes), or `h` (hours).
  /// For example `"250ms"`, `"5s"`, `"2m"`, or `"1h"`. Units are
  /// case-sensitive and fractional or unitless values are rejected. The
  /// value is validated by [`Self::build`].
  #[must_use]
  pub fn timeout(mut self, value: impl Into<String>) -> Self {
    self.timeout = Some(value.into());
    self
  }

  /// Sets the total timeout covering every attempt for tools at this level.
  ///
  /// Accepted values are a positive integer followed by a unit:
  /// `ms` (milliseconds), `s` (seconds), `m` (minutes), or `h` (hours).
  /// When omitted, the effective total timeout is the per-attempt timeout
  /// multiplied by the effective attempt budget. The value is validated by
  /// [`Self::build`].
  #[must_use]
  pub fn total_timeout(mut self, value: impl Into<String>) -> Self {
    self.total_timeout = Some(value.into());
    self
  }

  /// Sets the heartbeat interval for tools at this level.
  ///
  /// Accepted values are a positive integer followed by a unit:
  /// `ms` (milliseconds), `s` (seconds), `m` (minutes), or `h` (hours).
  /// When omitted, the effective heartbeat is `min(30 s, 80 % of the
  /// effective timeout)`. The value is validated by [`Self::build`].
  #[must_use]
  pub fn heartbeat(mut self, value: impl Into<String>) -> Self {
    self.heartbeat = Some(value.into());
    self
  }

  /// Sets the maximum output size for tools at this level.
  ///
  /// Accepted values are a positive integer followed by a unit:
  /// `B` (bytes), `KiB` (1024 bytes), or `MiB` (1024 KiB). For example
  /// `"512B"`, `"8KiB"`, or `"2MiB"`. Units are case-sensitive; `"8kb"`,
  /// fractional, and unitless values are rejected. The value is validated by
  /// [`Self::build`].
  #[must_use]
  pub fn max_output(mut self, value: impl Into<String>) -> Self {
    self.max_output = Some(value.into());
    self
  }

  /// Sets the maximum attempts for tools at this level.
  ///
  /// The value must be greater than zero and fit in `u32`. A non-idempotent
  /// tool still resolves a single attempt.
  #[must_use]
  pub const fn retries(mut self, value: u32) -> Self {
    self.retries = Some(value);
    self
  }

  /// Validates the configured values and returns the finalized config.
  ///
  /// # Errors
  ///
  /// [`ToolConfigError`] when a timeout or max-output string is malformed or
  /// outside its valid range, or when retries are zero.
  pub fn build(self) -> Result<Self, ToolConfigError> {
    self.validate()?;
    Ok(self)
  }

  /// Validates every configured property.
  pub(crate) fn validate(&self) -> Result<(), ToolConfigError> {
    self.timeout_value()?;
    self.total_timeout_value()?;
    self.heartbeat_value()?;
    self.max_output_value()?;
    self.retries_value()?;
    Ok(())
  }

  /// Returns the parsed timeout, when configured.
  pub(crate) fn timeout_value(
    &self,
  ) -> Result<Option<Duration>, ToolConfigError> {
    self
      .timeout
      .as_deref()
      .map(|value| {
        parse_duration(value).map_err(|message| ToolConfigError::Timeout {
          value: value.to_owned(),
          message,
        })
      })
      .transpose()
  }

  /// Returns the parsed total timeout, when configured.
  pub(crate) fn total_timeout_value(
    &self,
  ) -> Result<Option<Duration>, ToolConfigError> {
    self
      .total_timeout
      .as_deref()
      .map(|value| {
        parse_duration(value).map_err(|message| ToolConfigError::TotalTimeout {
          value: value.to_owned(),
          message,
        })
      })
      .transpose()
  }

  /// Returns the parsed heartbeat interval, when configured.
  pub(crate) fn heartbeat_value(
    &self,
  ) -> Result<Option<Duration>, ToolConfigError> {
    self
      .heartbeat
      .as_deref()
      .map(|value| {
        parse_duration(value).map_err(|message| ToolConfigError::Heartbeat {
          value: value.to_owned(),
          message,
        })
      })
      .transpose()
  }

  /// Returns the parsed max-output limit, when configured.
  pub(crate) fn max_output_value(
    &self,
  ) -> Result<Option<usize>, ToolConfigError> {
    self.max_output.as_deref().map_or(Ok(None), |value| {
      let parsed =
        parse_size(value).map_err(|message| ToolConfigError::MaxOutput {
          value: value.to_owned(),
          message,
        })?;
      if parsed < MIN_TOOL_MAX_OUTPUT {
        return Err(ToolConfigError::MaxOutput {
          value: value.to_owned(),
          message: "must be at least 16 bytes",
        });
      }
      Ok(Some(parsed))
    })
  }

  /// Returns the configured retry count, when present.
  pub(crate) const fn retries_value(
    &self,
  ) -> Result<Option<u32>, ToolConfigError> {
    match self.retries {
      Some(0) => Err(ToolConfigError::Retries { value: 0 }),
      value => Ok(value),
    }
  }
}

/// Errors raised while validating [`ToolConfig`] values.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ToolConfigError {
  /// The configured timeout has an invalid format or range.
  #[error("invalid tool timeout `{value}`: {message}")]
  Timeout {
    /// The rejected value.
    value: String,
    /// Why the value was rejected.
    message: &'static str,
  },
  /// The configured total timeout has an invalid format or range.
  #[error("invalid tool total_timeout `{value}`: {message}")]
  TotalTimeout {
    /// The rejected value.
    value: String,
    /// Why the value was rejected.
    message: &'static str,
  },
  /// The configured heartbeat has an invalid format or range.
  #[error("invalid tool heartbeat `{value}`: {message}")]
  Heartbeat {
    /// The rejected value.
    value: String,
    /// Why the value was rejected.
    message: &'static str,
  },
  /// The configured max-output size has an invalid format or range.
  #[error("invalid tool max_output `{value}`: {message}")]
  MaxOutput {
    /// The rejected value.
    value: String,
    /// Why the value was rejected.
    message: &'static str,
  },
  /// The configured retry count is zero.
  #[error("invalid tool retries `{value}`: must be greater than zero")]
  Retries {
    /// The rejected value.
    value: u32,
  },
  /// The timeout multiplied by retries overflowed the duration range.
  #[error(
    "invalid tool total_timeout: timeout multiplied by retries overflows"
  )]
  TotalTimeoutOverflow,
}

/// Effective values resolved for one tool in one agent snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedToolSettings {
  timeout: Option<Duration>,
  total_timeout: Option<Duration>,
  heartbeat: Option<Duration>,
  max_output: usize,
  retries: Option<u32>,
}

impl ResolvedToolSettings {
  /// Returns the effective per-attempt timeout for an activity tool.
  pub(crate) const fn timeout(&self) -> Option<Duration> {
    self.timeout
  }

  /// Returns the total timeout declared by the tool.
  pub(crate) const fn total_timeout(&self) -> Option<Duration> {
    self.total_timeout
  }

  /// Returns the heartbeat interval declared by the tool.
  pub(crate) const fn heartbeat(&self) -> Option<Duration> {
    self.heartbeat
  }

  /// Returns the effective maximum output size.
  pub(crate) const fn max_output(&self) -> usize {
    self.max_output
  }

  /// Returns the effective retry budget for an activity tool.
  pub(crate) const fn retries(&self) -> Option<u32> {
    self.retries
  }
}

/// Resolves the failure policy from platform and agent overrides.
pub(crate) const fn resolve_failure_policy(
  platform: Option<ToolFailurePolicy>,
  agent: Option<ToolFailurePolicy>,
) -> ToolFailurePolicy {
  match agent {
    Some(policy) => policy,
    None => match platform {
      Some(policy) => policy,
      None => ToolFailurePolicy::Continue,
    },
  }
}

/// Resolves tool defaults through tool → agent → platform → default.
pub(crate) fn resolve_tool_settings(
  metadata: &ToolMetadata,
  agent: Option<&ToolConfig>,
  platform: Option<&ToolConfig>,
) -> Result<ResolvedToolSettings, ToolConfigError> {
  let agent_timeout =
    agent.map(ToolConfig::timeout_value).transpose()?.flatten();
  let platform_timeout = platform
    .map(ToolConfig::timeout_value)
    .transpose()?
    .flatten();
  let agent_total_timeout = agent
    .map(ToolConfig::total_timeout_value)
    .transpose()?
    .flatten();
  let platform_total_timeout = platform
    .map(ToolConfig::total_timeout_value)
    .transpose()?
    .flatten();
  let agent_heartbeat = agent
    .map(ToolConfig::heartbeat_value)
    .transpose()?
    .flatten();
  let platform_heartbeat = platform
    .map(ToolConfig::heartbeat_value)
    .transpose()?
    .flatten();
  let agent_max_output = agent
    .map(ToolConfig::max_output_value)
    .transpose()?
    .flatten();
  let platform_max_output = platform
    .map(ToolConfig::max_output_value)
    .transpose()?
    .flatten();
  let agent_retries =
    agent.map(ToolConfig::retries_value).transpose()?.flatten();
  let platform_retries = platform
    .map(ToolConfig::retries_value)
    .transpose()?
    .flatten();

  let max_output = metadata
    .max_output()
    .or(agent_max_output)
    .or(platform_max_output)
    .unwrap_or(DEFAULT_TOOL_MAX_OUTPUT);

  let timeout = metadata
    .timeout()
    .or(agent_timeout)
    .or(platform_timeout)
    .unwrap_or(DEFAULT_TOOL_TIMEOUT);
  let retries = if metadata.kind() == ToolKind::Workflow {
    agent_retries
      .or(platform_retries)
      .unwrap_or(DEFAULT_TOOL_RETRIES)
  } else if metadata.idempotency() == Some(Idempotency::None) {
    1
  } else {
    metadata
      .retries()
      .or(agent_retries)
      .or(platform_retries)
      .unwrap_or(DEFAULT_TOOL_RETRIES)
  };
  let total_timeout = if let Some(total_timeout) = metadata
    .total_timeout()
    .or(agent_total_timeout)
    .or(platform_total_timeout)
  {
    total_timeout
  } else {
    timeout
      .checked_mul(retries.max(1))
      .ok_or(ToolConfigError::TotalTimeoutOverflow)?
  };
  let heartbeat = metadata
    .heartbeat()
    .or(agent_heartbeat)
    .or(platform_heartbeat)
    .unwrap_or_else(|| derived_heartbeat(timeout));

  Ok(ResolvedToolSettings {
    timeout: Some(timeout),
    total_timeout: Some(total_timeout),
    heartbeat: Some(heartbeat),
    max_output,
    retries: Some(retries),
  })
}

/// Derives the default heartbeat from the effective timeout.
fn derived_heartbeat(timeout: Duration) -> Duration {
  let fraction = Duration::from_secs_f64(
    timeout.as_secs_f64() * f64::from(DEFAULT_TOOL_HEARTBEAT_PERCENT) / 100.0,
  );
  fraction.min(DEFAULT_TOOL_MAX_HEARTBEAT)
}

/// Parses a positive duration with a `ms`, `s`, `m`, or `h` unit.
pub(crate) fn parse_duration(value: &str) -> Result<Duration, &'static str> {
  let value = value.trim();
  let (digits, unit) = split_number_unit(value)?;
  let amount = parse_positive_integer(digits, "duration")?;
  let millis_per_unit: u64 = match unit {
    "ms" => 1,
    "s" => 1_000,
    "m" => 60_000,
    "h" => 3_600_000,
    _ => return Err("expected a unit of ms, s, m, or h"),
  };
  let millis = amount
    .checked_mul(millis_per_unit)
    .ok_or("duration overflows")?;
  Ok(Duration::from_millis(millis))
}

/// Parses a positive byte size with a `B`, `KiB`, or `MiB` unit.
pub(crate) fn parse_size(value: &str) -> Result<usize, &'static str> {
  let value = value.trim();
  let (digits, unit) = split_number_unit(value)?;
  let amount = parse_positive_integer(digits, "size")?;
  let bytes_per_unit: u64 = match unit {
    "B" => 1,
    "KiB" => 1024,
    "MiB" => 1024 * 1024,
    _ => return Err("expected a unit of B, KiB, or MiB"),
  };
  let bytes = amount.checked_mul(bytes_per_unit).ok_or("size overflows")?;
  usize::try_from(bytes).map_err(|_| "size overflows")
}

fn split_number_unit(value: &str) -> Result<(&str, &str), &'static str> {
  if value.is_empty() {
    return Err("must not be empty");
  }
  let digits_end = value
    .find(|ch: char| !ch.is_ascii_digit())
    .unwrap_or(value.len());
  if digits_end == 0 {
    return Err("must start with an unsigned integer");
  }
  let (digits, unit) = value.split_at(digits_end);
  if unit.is_empty() {
    return Err("a unit is required");
  }
  Ok((digits, unit))
}

fn parse_positive_integer(
  digits: &str,
  what: &'static str,
) -> Result<u64, &'static str> {
  let amount = digits.parse::<u64>().map_err(|_| "integer overflows")?;
  if amount == 0 {
    return Err(match what {
      "duration" => "duration must be greater than zero",
      _ => "size must be greater than zero",
    });
  }
  Ok(amount)
}

#[cfg(test)]
mod tests {
  use rstest::rstest;

  use super::*;
  use crate::tools::descriptor::Version;
  use crate::tools::metadata::{
    Concurrency, ConcurrencySpec, ToolMetadataInput,
  };

  fn activity_metadata(
    timeout: Option<Duration>,
    max_output: Option<usize>,
    retries: Option<u32>,
  ) -> ToolMetadata {
    ToolMetadata::new(ToolMetadataInput {
      kind: ToolKind::Activity,
      version: Version::parse("1.0.0").expect("valid version"),
      idempotency: Some(Idempotency::Natural),
      concurrency: Some(ConcurrencySpec::Static(Concurrency::Safe)),
      timeout,
      total_timeout: None,
      heartbeat: None,
      retries,
      max_output,
    })
    .expect("test metadata is valid")
  }

  fn workflow_metadata(max_output: Option<usize>) -> ToolMetadata {
    ToolMetadata::new(ToolMetadataInput {
      kind: ToolKind::Workflow,
      version: Version::parse("1.0.0").expect("valid version"),
      idempotency: None,
      concurrency: None,
      timeout: None,
      total_timeout: None,
      heartbeat: None,
      retries: None,
      max_output,
    })
    .expect("test metadata is valid")
  }

  fn config(
    timeout: Option<&str>,
    max_output: Option<&str>,
    retries: Option<u32>,
  ) -> ToolConfig {
    let mut config = ToolConfig::default();
    if let Some(value) = timeout {
      config = config.timeout(value);
    }
    if let Some(value) = max_output {
      config = config.max_output(value);
    }
    if let Some(value) = retries {
      config = config.retries(value);
    }
    config.build().expect("test config is valid")
  }

  #[rstest]
  #[case("1ms", Duration::from_millis(1))]
  #[case("500ms", Duration::from_millis(500))]
  #[case("5s", Duration::from_secs(5))]
  #[case("2m", Duration::from_secs(120))]
  #[case("1h", Duration::from_secs(3_600))]
  #[case(" 5s ", Duration::from_secs(5))]
  fn duration_parser_accepts_valid_values(
    #[case] value: &str,
    #[case] expected: Duration,
  ) {
    assert_eq!(parse_duration(value), Ok(expected));
  }

  #[rstest]
  #[case("")]
  #[case("5")]
  #[case("0s")]
  #[case("-1s")]
  #[case("1.5s")]
  #[case("5d")]
  #[case("abc")]
  #[case("999999999999999999999s")]
  fn duration_parser_rejects_invalid_values(#[case] value: &str) {
    assert!(parse_duration(value).is_err(), "{value} should be rejected");
  }

  #[rstest]
  #[case("1B", 1)]
  #[case("8KiB", 8 * 1024)]
  #[case("2MiB", 2 * 1024 * 1024)]
  #[case(" 16KiB ", 16 * 1024)]
  fn size_parser_accepts_valid_values(
    #[case] value: &str,
    #[case] expected: usize,
  ) {
    assert_eq!(parse_size(value), Ok(expected));
  }

  #[rstest]
  #[case("")]
  #[case("8")]
  #[case("0B")]
  #[case("-2KiB")]
  #[case("8kb")]
  #[case("8GiB")]
  #[case("999999999999999999999MiB")]
  fn size_parser_rejects_invalid_values(#[case] value: &str) {
    assert!(parse_size(value).is_err(), "{value} should be rejected");
  }

  #[rstest]
  #[case("0B")]
  #[case("1B")]
  #[case("2B")]
  #[case("15B")]
  fn tool_config_rejects_small_max_output(#[case] value: &str) {
    let error = ToolConfig::default()
      .max_output(value)
      .build()
      .expect_err("small max_output is invalid");

    assert!(error.to_string().contains("max_output"));
  }

  #[test]
  fn tool_config_accepts_minimum_max_output() {
    let config = ToolConfig::default()
      .max_output("16B")
      .build()
      .expect("minimum max_output is valid");
    assert_eq!(config.max_output_value(), Ok(Some(16)));
  }

  #[test]
  fn tool_config_build_validates_every_property() {
    let config = ToolConfig::default()
      .timeout("2s")
      .max_output("16KiB")
      .retries(2)
      .build()
      .expect("configuration is valid");

    assert_eq!(config.timeout_value(), Ok(Some(Duration::from_secs(2))));
    assert_eq!(config.max_output_value(), Ok(Some(16 * 1024)));
    assert_eq!(config.retries_value(), Ok(Some(2)));
  }

  #[rstest]
  #[case::timeout(
    ToolConfig::default().timeout("bad"),
    "invalid tool timeout"
  )]
  #[case::max_output(
    ToolConfig::default().max_output("8kb"),
    "invalid tool max_output"
  )]
  #[case::retries(
    ToolConfig::default().retries(0),
    "invalid tool retries"
  )]
  fn tool_config_build_rejects_invalid_properties(
    #[case] config: ToolConfig,
    #[case] expected: &str,
  ) {
    let error = config.build().expect_err("configuration is invalid");

    assert!(error.to_string().contains(expected), "{error}");
  }

  #[rstest]
  #[case::platform_none_agent_none(None, None, ToolFailurePolicy::Continue)]
  #[case::platform_stop_agent_none(
    Some(ToolFailurePolicy::Stop),
    None,
    ToolFailurePolicy::Stop
  )]
  #[case::platform_continue_agent_none(
    Some(ToolFailurePolicy::Continue),
    None,
    ToolFailurePolicy::Continue
  )]
  #[case::platform_stop_agent_continue(
    Some(ToolFailurePolicy::Stop),
    Some(ToolFailurePolicy::Continue),
    ToolFailurePolicy::Continue
  )]
  #[case::platform_continue_agent_stop(
    Some(ToolFailurePolicy::Continue),
    Some(ToolFailurePolicy::Stop),
    ToolFailurePolicy::Stop
  )]
  fn failure_policy_cascade_covers_every_branch(
    #[case] platform: Option<ToolFailurePolicy>,
    #[case] agent: Option<ToolFailurePolicy>,
    #[case] expected: ToolFailurePolicy,
  ) {
    assert_eq!(resolve_failure_policy(platform, agent), expected);
  }

  #[test]
  fn settings_cascade_uses_defaults_when_every_level_is_empty() {
    let metadata = activity_metadata(None, None, None);

    let resolved =
      resolve_tool_settings(&metadata, None, None).expect("defaults resolve");

    assert_eq!(resolved.timeout(), Some(DEFAULT_TOOL_TIMEOUT));
    assert_eq!(resolved.max_output(), DEFAULT_TOOL_MAX_OUTPUT);
    assert_eq!(resolved.retries(), Some(DEFAULT_TOOL_RETRIES));
  }

  #[test]
  fn settings_cascade_prefers_tool_over_agent_and_platform() {
    let metadata =
      activity_metadata(Some(Duration::from_secs(1)), Some(1024), Some(1));
    let agent = config(Some("2s"), Some("2KiB"), Some(2));
    let platform = config(Some("10s"), Some("10KiB"), Some(4));

    let resolved =
      resolve_tool_settings(&metadata, Some(&agent), Some(&platform))
        .expect("settings resolve");

    assert_eq!(resolved.timeout(), Some(Duration::from_secs(1)));
    assert_eq!(resolved.max_output(), 1024);
    assert_eq!(resolved.retries(), Some(1));
  }

  #[test]
  fn settings_cascade_falls_through_missing_properties_independently() {
    let metadata = activity_metadata(Some(Duration::from_secs(1)), None, None);
    let agent = config(None, Some("4KiB"), None);
    let platform = config(Some("10s"), Some("10KiB"), Some(4));

    let resolved =
      resolve_tool_settings(&metadata, Some(&agent), Some(&platform))
        .expect("settings resolve");

    assert_eq!(resolved.timeout(), Some(Duration::from_secs(1)));
    assert_eq!(resolved.max_output(), 4 * 1024);
    assert_eq!(resolved.retries(), Some(4));
  }

  #[test]
  fn agent_values_override_platform_values_property_by_property() {
    let metadata = activity_metadata(None, None, None);
    let agent = config(Some("2s"), Some("16KiB"), Some(2));
    let platform = config(Some("10s"), Some("10KiB"), Some(4));

    let resolved =
      resolve_tool_settings(&metadata, Some(&agent), Some(&platform))
        .expect("settings resolve");

    assert_eq!(resolved.timeout(), Some(Duration::from_secs(2)));
    assert_eq!(resolved.max_output(), 16 * 1024);
    assert_eq!(resolved.retries(), Some(2));
  }

  #[test]
  fn non_idempotent_tool_resolves_a_single_attempt() {
    let metadata = ToolMetadata::new(ToolMetadataInput {
      kind: ToolKind::Activity,
      version: Version::parse("1.0.0").expect("valid version"),
      idempotency: Some(Idempotency::None),
      concurrency: Some(ConcurrencySpec::Static(Concurrency::Unsafe)),
      timeout: None,
      total_timeout: None,
      heartbeat: None,
      retries: None,
      max_output: None,
    })
    .expect("metadata is valid");
    let agent = config(None, None, Some(5));
    let platform = config(None, None, Some(6));

    let resolved =
      resolve_tool_settings(&metadata, Some(&agent), Some(&platform))
        .expect("settings resolve");

    assert_eq!(resolved.retries(), Some(1));
  }

  #[test]
  fn workflow_tool_only_resolves_max_output_through_the_cascade() {
    let metadata = workflow_metadata(None);
    let agent = config(Some("2s"), Some("4KiB"), Some(2));
    let platform = config(Some("10s"), Some("10KiB"), Some(4));

    let resolved =
      resolve_tool_settings(&metadata, Some(&agent), Some(&platform))
        .expect("settings resolve");

    assert_eq!(resolved.timeout(), Some(Duration::from_secs(2)));
    assert_eq!(resolved.retries(), Some(2));
    assert_eq!(resolved.max_output(), 4 * 1024);
  }

  #[test]
  fn workflow_tool_uses_the_default_max_output_when_unset() {
    let metadata = workflow_metadata(None);

    let resolved =
      resolve_tool_settings(&metadata, None, None).expect("defaults resolve");

    assert_eq!(resolved.max_output(), DEFAULT_TOOL_MAX_OUTPUT);
  }

  #[test]
  fn tool_only_timeouts_are_preserved_without_a_cascade() {
    let metadata = ToolMetadata::new(ToolMetadataInput {
      kind: ToolKind::Activity,
      version: Version::parse("1.0.0").expect("valid version"),
      idempotency: Some(Idempotency::Natural),
      concurrency: Some(ConcurrencySpec::Static(Concurrency::Safe)),
      timeout: None,
      total_timeout: Some(Duration::from_secs(30)),
      heartbeat: Some(Duration::from_secs(2)),
      retries: None,
      max_output: None,
    })
    .expect("metadata is valid");
    let agent = config(Some("2s"), Some("4KiB"), Some(2));
    let platform = config(Some("10s"), Some("10KiB"), Some(4));

    let resolved =
      resolve_tool_settings(&metadata, Some(&agent), Some(&platform))
        .expect("settings resolve");

    assert_eq!(resolved.timeout(), Some(Duration::from_secs(2)));
    assert_eq!(resolved.total_timeout(), Some(Duration::from_secs(30)));
    assert_eq!(resolved.heartbeat(), Some(Duration::from_secs(2)));
  }
  #[test]
  fn settings_cascade_derives_default_heartbeat_and_total_timeout() {
    let metadata = activity_metadata(None, None, None);

    let resolved =
      resolve_tool_settings(&metadata, None, None).expect("defaults resolve");

    assert_eq!(resolved.timeout(), Some(Duration::from_secs(5)));
    assert_eq!(resolved.total_timeout(), Some(Duration::from_secs(15)));
    assert_eq!(resolved.heartbeat(), Some(Duration::from_secs(4)));
    assert_eq!(resolved.retries(), Some(3));
  }

  #[test]
  fn derived_heartbeat_caps_at_thirty_seconds() {
    let metadata = activity_metadata(None, None, None);
    let platform = ToolConfig::default()
      .timeout("100s")
      .build()
      .expect("config valid");

    let resolved = resolve_tool_settings(&metadata, None, Some(&platform))
      .expect("settings resolve");

    assert_eq!(resolved.timeout(), Some(Duration::from_secs(100)));
    assert_eq!(resolved.heartbeat(), Some(Duration::from_secs(30)));
  }

  #[test]
  fn heartbeat_and_total_timeout_follow_the_level_cascade() {
    let metadata = ToolMetadata::new(ToolMetadataInput {
      kind: ToolKind::Activity,
      version: Version::parse("1.0.0").expect("valid version"),
      idempotency: Some(Idempotency::Natural),
      concurrency: Some(ConcurrencySpec::Static(Concurrency::Safe)),
      timeout: None,
      total_timeout: Some(Duration::from_secs(10)),
      heartbeat: Some(Duration::from_millis(250)),
      retries: None,
      max_output: None,
    })
    .expect("metadata valid");
    let agent = ToolConfig::default()
      .total_timeout("20s")
      .heartbeat("2s")
      .timeout("4s")
      .build()
      .expect("config valid");
    let platform = ToolConfig::default()
      .total_timeout("30s")
      .heartbeat("5s")
      .timeout("10s")
      .build()
      .expect("config valid");

    let resolved =
      resolve_tool_settings(&metadata, Some(&agent), Some(&platform))
        .expect("settings resolve");

    assert_eq!(resolved.timeout(), Some(Duration::from_secs(4)));
    assert_eq!(resolved.total_timeout(), Some(Duration::from_secs(10)));
    assert_eq!(resolved.heartbeat(), Some(Duration::from_millis(250)));

    let metadata = activity_metadata(None, None, None);
    let resolved =
      resolve_tool_settings(&metadata, Some(&agent), Some(&platform))
        .expect("settings resolve");
    assert_eq!(resolved.timeout(), Some(Duration::from_secs(4)));
    assert_eq!(resolved.total_timeout(), Some(Duration::from_secs(20)));
    assert_eq!(resolved.heartbeat(), Some(Duration::from_secs(2)));
  }

  #[test]
  fn tool_config_validates_heartbeat_and_total_timeout_strings() {
    for config in [
      ToolConfig::default().heartbeat("bad"),
      ToolConfig::default().total_timeout("bad"),
    ] {
      let error = config.build().expect_err("malformed duration is invalid");
      let rendered = error.to_string();
      assert!(
        rendered.contains("heartbeat") || rendered.contains("total_timeout"),
        "{rendered}"
      );
    }
  }
}
