//! Tool metadata and the authoring enums exposed in tool traits.
//!
//! Metadata is validated once, when a tool definition is assembled. Activity
//! tools require an idempotency contract and a concurrency class; their timing,
//! retry, and output limits are optional and resolve later through a cascade.
//! Workflow tools require only a version and an optional output limit; they
//! always run as barriers and reject activity-only metadata.
//!
//! # Behavior
//!
//! [`Idempotency`] and [`Concurrency`] are public because they appear in the
//! authoring trait contract. The validated metadata record itself stays
//! crate-internal and is consumed by descriptors, snapshots, and execution.
//!
//! Static metadata is declared on the attribute. A value that cannot be
//! static names a function path instead: the classifier receives the typed
//! arguments per call in the worker, while metadata that does not depend on
//! the call is evaluated once when the platform is built and frozen as a
//! small value in the run snapshot.
//!
//! # Design decisions
//!
//! - **Decision: Idempotency has three variants.** The absence of a
//!   guarantee is not the same as a guarantee. `Natural` lets Temporal retry
//!   because repeating the effect does not worsen it; `Key` also retries, but
//!   the tool must deduplicate its external effect using the context key;
//!   `None` forces a single attempt and can report an uncertain outcome.
//!   Rejected: a boolean, which would force either unsafe retries or
//!   unnecessary single-attempt execution for one of the two safe contracts.
//!   Affects: activity tool retry planning and outcome reporting.

#![expect(
  clippy::redundant_pub_crate,
  reason = "submodules stay private and their items are never re-exported"
)]

use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::descriptor::Version;

/// Minimum accepted value for a tool output limit.
pub(crate) const MIN_TOOL_MAX_OUTPUT: usize = 16;

/// How repeating a tool call affects its external side effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Idempotency {
  /// Repeating the call does not worsen the effect.
  Natural,
  /// The tool deduplicates its effect using the context key.
  Key,
  /// The workflow allows a single attempt and reports an uncertain outcome.
  None,
}

/// Whether calls of a tool may run concurrently in one batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Concurrency {
  /// Calls may share a parallel block.
  Safe,
  /// Calls act as barriers and run alone.
  Unsafe,
}

/// How a tool's concurrency class is obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConcurrencySpec {
  /// A class declared statically in metadata.
  Static(Concurrency),
  /// A worker-side classifier computes the class from the call arguments.
  Classified,
}

/// Whether a tool runs as an activity or through the workflow bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ToolKind {
  /// A tool executed by the generic activity executor.
  Activity,
  /// A tool with a deterministic decision and a materialization activity.
  Workflow,
}

/// Errors found while validating tool metadata.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum MetadataError {
  /// An activity tool omitted its idempotency contract.
  #[error("activity tools require an idempotency contract")]
  MissingIdempotency,
  /// An activity tool omitted its concurrency class or classifier.
  #[error("activity tools require a concurrency class or classifier")]
  MissingConcurrency,
  /// A workflow tool declared metadata that only activity tools accept.
  #[error("workflow tools do not accept `{field}`")]
  ForbiddenForWorkflow {
    /// Name of the rejected metadata field.
    field: &'static str,
  },
  /// A duration metadata field was zero.
  #[error("`{field}` must be greater than zero")]
  ZeroDuration {
    /// Name of the zero duration field.
    field: &'static str,
  },
  /// `max_output` was zero.
  #[error("`max_output` must be greater than zero")]
  ZeroMaxOutput,
  /// `max_output` was below the minimum supported size.
  #[error("`max_output` must be at least {minimum} bytes")]
  SmallMaxOutput {
    /// Rejected value.
    value: usize,
    /// Minimum accepted value.
    minimum: usize,
  },
  /// Explicit retries were zero.
  #[error("`retries` must be greater than zero")]
  ZeroRetries,
  /// A non-idempotent tool declared more than one attempt.
  #[error("non-idempotent tools cannot declare more than one retry")]
  NonIdempotentRetries,
}

/// Unvalidated metadata fields received from a tool definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ToolMetadataInput {
  /// Tool execution kind.
  pub kind: ToolKind,
  /// Declared `MAJOR.MINOR.PATCH` version.
  pub version: Version,
  /// Idempotency contract of an activity tool.
  pub idempotency: Option<Idempotency>,
  /// Static or classified concurrency of an activity tool.
  pub concurrency: Option<ConcurrencySpec>,
  /// Timeout of one attempt.
  pub timeout: Option<Duration>,
  /// Total timeout covering every attempt.
  pub total_timeout: Option<Duration>,
  /// Heartbeat interval of one attempt.
  pub heartbeat: Option<Duration>,
  /// Maximum attempts declared by the tool.
  pub retries: Option<u32>,
  /// Maximum result size declared by the tool.
  pub max_output: Option<usize>,
}

/// Validated metadata for one tool definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolMetadata {
  kind: ToolKind,
  version: Version,
  idempotency: Option<Idempotency>,
  concurrency: ConcurrencySpec,
  timeout: Option<Duration>,
  total_timeout: Option<Duration>,
  heartbeat: Option<Duration>,
  retries: Option<u32>,
  max_output: Option<usize>,
}

impl ToolMetadata {
  /// Validates metadata according to its tool kind.
  pub(crate) fn new(input: ToolMetadataInput) -> Result<Self, MetadataError> {
    validate_duration("timeout", input.timeout)?;
    validate_duration("total_timeout", input.total_timeout)?;
    validate_duration("heartbeat", input.heartbeat)?;
    if let Some(max_output) = input.max_output {
      if max_output == 0 {
        return Err(MetadataError::ZeroMaxOutput);
      }
      if max_output < MIN_TOOL_MAX_OUTPUT {
        return Err(MetadataError::SmallMaxOutput {
          value: max_output,
          minimum: MIN_TOOL_MAX_OUTPUT,
        });
      }
    }
    if input.retries == Some(0) {
      return Err(MetadataError::ZeroRetries);
    }

    match input.kind {
      ToolKind::Activity => {
        let idempotency =
          input.idempotency.ok_or(MetadataError::MissingIdempotency)?;
        let concurrency =
          input.concurrency.ok_or(MetadataError::MissingConcurrency)?;
        if idempotency == Idempotency::None
          && input.retries.is_some_and(|retries| retries > 1)
        {
          return Err(MetadataError::NonIdempotentRetries);
        }
        Ok(Self {
          kind: input.kind,
          version: input.version,
          idempotency: Some(idempotency),
          concurrency,
          timeout: input.timeout,
          total_timeout: input.total_timeout,
          heartbeat: input.heartbeat,
          retries: input.retries,
          max_output: input.max_output,
        })
      }
      ToolKind::Workflow => {
        reject_workflow_field("idempotency", input.idempotency.is_some())?;
        reject_workflow_field("concurrency", input.concurrency.is_some())?;
        reject_workflow_field("timeout", input.timeout.is_some())?;
        reject_workflow_field("total_timeout", input.total_timeout.is_some())?;
        reject_workflow_field("heartbeat", input.heartbeat.is_some())?;
        reject_workflow_field("retries", input.retries.is_some())?;
        Ok(Self {
          kind: input.kind,
          version: input.version,
          idempotency: None,
          concurrency: ConcurrencySpec::Static(Concurrency::Unsafe),
          timeout: None,
          total_timeout: None,
          heartbeat: None,
          retries: None,
          max_output: input.max_output,
        })
      }
    }
  }

  /// Returns the tool kind.
  pub(crate) const fn kind(&self) -> ToolKind {
    self.kind
  }

  /// Returns the declared version.
  pub(crate) const fn version(&self) -> Version {
    self.version
  }

  /// Returns the idempotency contract, present only for activity tools.
  pub(crate) const fn idempotency(&self) -> Option<Idempotency> {
    self.idempotency
  }

  /// Returns how the concurrency class is obtained.
  pub(crate) const fn concurrency(&self) -> ConcurrencySpec {
    self.concurrency
  }

  /// Returns the per-attempt timeout declared by the tool.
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

  /// Returns the maximum attempts declared by the tool.
  pub(crate) const fn retries(&self) -> Option<u32> {
    self.retries
  }

  /// Returns the maximum result size declared by the tool.
  pub(crate) const fn max_output(&self) -> Option<usize> {
    self.max_output
  }
}

fn validate_duration(
  field: &'static str,
  value: Option<Duration>,
) -> Result<(), MetadataError> {
  if value == Some(Duration::ZERO) {
    return Err(MetadataError::ZeroDuration { field });
  }
  Ok(())
}

const fn reject_workflow_field(
  field: &'static str,
  present: bool,
) -> Result<(), MetadataError> {
  if present {
    return Err(MetadataError::ForbiddenForWorkflow { field });
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use rstest::rstest;

  use super::*;

  fn version() -> Version {
    Version::parse("1.2.3").expect("valid version")
  }

  fn activity_input() -> ToolMetadataInput {
    ToolMetadataInput {
      kind: ToolKind::Activity,
      version: version(),
      idempotency: Some(Idempotency::Natural),
      concurrency: Some(ConcurrencySpec::Static(Concurrency::Safe)),
      timeout: Some(Duration::from_secs(5)),
      total_timeout: Some(Duration::from_secs(30)),
      heartbeat: Some(Duration::from_secs(2)),
      retries: Some(3),
      max_output: Some(8 * 1024),
    }
  }

  fn workflow_input() -> ToolMetadataInput {
    ToolMetadataInput {
      kind: ToolKind::Workflow,
      version: version(),
      idempotency: None,
      concurrency: None,
      timeout: None,
      total_timeout: None,
      heartbeat: None,
      retries: None,
      max_output: Some(16 * 1024),
    }
  }

  #[test]
  fn activity_metadata_accepts_optional_and_required_fields() {
    let metadata =
      ToolMetadata::new(activity_input()).expect("activity metadata is valid");

    assert_eq!(metadata.kind(), ToolKind::Activity);
    assert_eq!(metadata.version(), version());
    assert_eq!(metadata.idempotency(), Some(Idempotency::Natural));
    assert_eq!(
      metadata.concurrency(),
      ConcurrencySpec::Static(Concurrency::Safe)
    );
    assert_eq!(metadata.timeout(), Some(Duration::from_secs(5)));
    assert_eq!(metadata.total_timeout(), Some(Duration::from_secs(30)));
    assert_eq!(metadata.heartbeat(), Some(Duration::from_secs(2)));
    assert_eq!(metadata.retries(), Some(3));
    assert_eq!(metadata.max_output(), Some(8 * 1024));
  }

  #[rstest]
  #[case(0)]
  #[case(1)]
  #[case(2)]
  #[case(15)]
  fn activity_metadata_rejects_small_max_output(#[case] max_output: usize) {
    let input = ToolMetadataInput {
      max_output: Some(max_output),
      ..activity_input()
    };

    let error =
      ToolMetadata::new(input).expect_err("small max_output is invalid");

    match (max_output, error) {
      (0, MetadataError::ZeroMaxOutput) => {}
      (
        value,
        MetadataError::SmallMaxOutput {
          value: actual,
          minimum,
        },
      ) => {
        assert_eq!(actual, value);
        assert_eq!(minimum, MIN_TOOL_MAX_OUTPUT);
      }
      (_, other) => panic!("unexpected metadata error: {other}"),
    }
  }

  #[test]
  fn activity_metadata_accepts_minimum_max_output() {
    let input = ToolMetadataInput {
      max_output: Some(MIN_TOOL_MAX_OUTPUT),
      ..activity_input()
    };

    ToolMetadata::new(input).expect("minimum max_output is valid");
  }

  #[test]
  fn activity_metadata_accepts_omitted_cascade_fields() {
    let input = ToolMetadataInput {
      timeout: None,
      total_timeout: None,
      heartbeat: None,
      retries: None,
      max_output: None,
      ..activity_input()
    };

    let metadata =
      ToolMetadata::new(input).expect("optional metadata may be omitted");

    assert_eq!(metadata.timeout(), None);
    assert_eq!(metadata.total_timeout(), None);
    assert_eq!(metadata.heartbeat(), None);
    assert_eq!(metadata.retries(), None);
    assert_eq!(metadata.max_output(), None);
  }

  #[test]
  fn activity_metadata_accepts_a_classified_concurrency() {
    let input = ToolMetadataInput {
      concurrency: Some(ConcurrencySpec::Classified),
      ..activity_input()
    };

    let metadata = ToolMetadata::new(input).expect("classifier is valid");

    assert_eq!(metadata.concurrency(), ConcurrencySpec::Classified);
  }

  #[test]
  fn workflow_metadata_forces_unsafe_concurrency() {
    let metadata =
      ToolMetadata::new(workflow_input()).expect("workflow metadata is valid");

    assert_eq!(metadata.kind(), ToolKind::Workflow);
    assert_eq!(metadata.idempotency(), None);
    assert_eq!(
      metadata.concurrency(),
      ConcurrencySpec::Static(Concurrency::Unsafe)
    );
    assert_eq!(metadata.timeout(), None);
    assert_eq!(metadata.retries(), None);
    assert_eq!(metadata.max_output(), Some(16 * 1024));
  }

  #[rstest]
  #[case::missing_idempotency(
    ToolMetadataInput { idempotency: None, ..activity_input() },
    "require an idempotency"
  )]
  #[case::missing_concurrency(
    ToolMetadataInput { concurrency: None, ..activity_input() },
    "require a concurrency"
  )]
  #[case::zero_timeout(
    ToolMetadataInput {
      timeout: Some(Duration::ZERO),
      ..activity_input()
    },
    "`timeout`"
  )]
  #[case::zero_total_timeout(
    ToolMetadataInput {
      total_timeout: Some(Duration::ZERO),
      ..activity_input()
    },
    "`total_timeout`"
  )]
  #[case::zero_heartbeat(
    ToolMetadataInput {
      heartbeat: Some(Duration::ZERO),
      ..activity_input()
    },
    "`heartbeat`"
  )]
  #[case::zero_retries(
    ToolMetadataInput { retries: Some(0), ..activity_input() },
    "`retries`"
  )]
  #[case::zero_max_output(
    ToolMetadataInput { max_output: Some(0), ..activity_input() },
    "`max_output`"
  )]
  #[case::non_idempotent_with_retries(
    ToolMetadataInput {
      idempotency: Some(Idempotency::None),
      retries: Some(2),
      ..activity_input()
    },
    "non-idempotent"
  )]
  fn activity_metadata_rejects_invalid_fields(
    #[case] input: ToolMetadataInput,
    #[case] expected: &str,
  ) {
    let error = ToolMetadata::new(input).expect_err("metadata is invalid");

    assert!(error.to_string().contains(expected), "{error}");
  }

  #[test]
  fn non_idempotent_tool_accepts_one_explicit_retry() {
    let input = ToolMetadataInput {
      idempotency: Some(Idempotency::None),
      retries: Some(1),
      ..activity_input()
    };

    let metadata = ToolMetadata::new(input).expect("one attempt is valid");

    assert_eq!(metadata.idempotency(), Some(Idempotency::None));
    assert_eq!(metadata.retries(), Some(1));
  }

  #[rstest]
  #[case::idempotency(
    ToolMetadataInput {
      idempotency: Some(Idempotency::Key),
      ..workflow_input()
    },
    "idempotency"
  )]
  #[case::concurrency(
    ToolMetadataInput {
      concurrency: Some(ConcurrencySpec::Static(Concurrency::Unsafe)),
      ..workflow_input()
    },
    "concurrency"
  )]
  #[case::classifier(
    ToolMetadataInput {
      concurrency: Some(ConcurrencySpec::Classified),
      ..workflow_input()
    },
    "concurrency"
  )]
  #[case::timeout(
    ToolMetadataInput {
      timeout: Some(Duration::from_secs(1)),
      ..workflow_input()
    },
    "timeout"
  )]
  #[case::total_timeout(
    ToolMetadataInput {
      total_timeout: Some(Duration::from_secs(1)),
      ..workflow_input()
    },
    "total_timeout"
  )]
  #[case::heartbeat(
    ToolMetadataInput {
      heartbeat: Some(Duration::from_secs(1)),
      ..workflow_input()
    },
    "heartbeat"
  )]
  #[case::retries(
    ToolMetadataInput {
      retries: Some(2),
      ..workflow_input()
    },
    "retries"
  )]
  #[case::zero_max_output(
    ToolMetadataInput {
      max_output: Some(0),
      ..workflow_input()
    },
    "`max_output`"
  )]
  fn workflow_metadata_rejects_activity_fields(
    #[case] input: ToolMetadataInput,
    #[case] expected: &str,
  ) {
    let error = ToolMetadata::new(input).expect_err("metadata is invalid");

    assert!(error.to_string().contains(expected), "{error}");
  }
}
