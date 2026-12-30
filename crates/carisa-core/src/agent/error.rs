//! Errors raised while validating and building an agent platform, and while
//! starting or reading an agent loop.
//!
//! [`PlatformError`] covers validation and configuration failures; every
//! variant that can identify its origin carries the configuration `path` that
//! produced it, so an operator can point at the offending JSON key without
//! reading a backtrace. [`PlatformError::MissingEnv`] names the missing
//! variable and [`PlatformError::SchemaVersion`] only the unsupported version.
//! [`WorkflowError`] covers starting, running, and reading an agent loop and
//! carries the agent identifier or the underlying cause where applicable.
//!
//! # Invariants
//!
//! - **Invariant: Secret values never appear in a message.** A failure names
//!   the variable or file, never the credential read from it.

use temporalio_client::errors::{WorkflowGetResultError, WorkflowStartError};
use temporalio_sdk::workflows::WorkflowRegistrationError;
use thiserror::Error;

use crate::identity::AgentId;

/// Validation and configuration errors for a runtime platform.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PlatformError {
  /// A value referenced by path is missing or invalid.
  #[error("invalid value at `{path}`: {message}")]
  Invalid {
    /// The configuration path that failed validation.
    path: String,
    /// Human-readable explanation.
    message: String,
  },
  /// Failed to read or parse a configuration file.
  #[error("failed to read `{path}`: {source}")]
  Io {
    /// The file or field path being processed.
    path: String,
    /// Underlying IO error.
    #[source]
    source: std::io::Error,
  },
  /// Failed to deserialize JSON or configuration input.
  #[error("failed to parse `{path}`: {source}")]
  Json {
    /// The config path that failed parsing.
    path: String,
    /// Underlying parse error.
    #[source]
    source: serde_json::Error,
  },
  /// Invalid base URL value.
  #[error("invalid URL at `{path}`: {message}")]
  Url {
    /// The path containing the invalid URL.
    path: String,
    /// Validation message.
    message: String,
  },
  /// A secret names an environment variable that is not set.
  #[error("environment variable `{variable}` is not set")]
  MissingEnv {
    /// The variable named by the secret.
    variable: String,
  },
  /// A secret names a file that cannot be read.
  #[error("failed to read secret file `{path}`: {source}")]
  SecretFile {
    /// The file named by the secret.
    path: String,
    /// Underlying IO error.
    #[source]
    source: std::io::Error,
  },
  /// A secret resolved to an empty value.
  #[error("secret at `{path}` is empty")]
  EmptySecret {
    /// The secret source that produced nothing.
    path: String,
  },
  /// The configuration declares a schema version this build cannot read.
  #[error(
    "unsupported `schema_version` {version}: this build reads version 1 only"
  )]
  SchemaVersion {
    /// The version found in the configuration.
    version: u64,
  },
}

impl PlatformError {
  /// Creates an invalid-value error with a path and message.
  pub fn invalid(path: impl Into<String>, message: impl Into<String>) -> Self {
    Self::Invalid {
      path: path.into(),
      message: message.into(),
    }
  }
}

/// Errors raised while starting or reading an agent loop.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum WorkflowError {
  /// The runtime configuration is invalid.
  #[error(transparent)]
  Platform(#[from] PlatformError),
  /// The workflow run cannot be started with the current platform state.
  #[error("invalid `{path}`: {message}")]
  Invalid {
    /// The runtime field that failed validation.
    path: String,
    /// Human-readable explanation.
    message: String,
  },
  /// The selection names an agent the platform does not configure.
  #[error("agent `{agent_id}` is not configured on the platform")]
  UnknownAgent {
    /// The identifier the selection asked for.
    agent_id: AgentId,
  },
  /// Temporal rejected the workflow start.
  #[error("failed to start the agent loop for `{agent_id}`: {source}")]
  Start {
    /// The agent whose loop could not start.
    agent_id: AgentId,
    /// Underlying Temporal error.
    #[source]
    source: WorkflowStartError,
  },
  /// Reading the workflow result failed.
  #[error("failed to read the agent loop result for `{agent_id}`: {source}")]
  Result {
    /// The agent whose loop failed.
    agent_id: AgentId,
    /// Underlying Temporal error.
    #[source]
    source: WorkflowGetResultError,
  },
  /// The loop stopped but its final message could not be read from storage.
  ///
  /// This is a result-layer failure, distinct from a loop failure, and never
  /// exposes the internal message identifier.
  #[error("failed to read the final message for `{agent_id}`: {reason}")]
  FinalMessage {
    /// Agent whose loop stopped.
    agent_id: AgentId,
    /// Short, content-free description of why the message is unavailable.
    reason: String,
  },
  /// The workflow could not be registered on the worker.
  #[error("failed to register the agent loop workflow: {source}")]
  Registration {
    /// Underlying registration error.
    #[source]
    source: WorkflowRegistrationError,
  },
}

impl WorkflowError {
  /// Creates a workflow-state error with a path and message.
  pub fn invalid(path: impl Into<String>, message: impl Into<String>) -> Self {
    Self::Invalid {
      path: path.into(),
      message: message.into(),
    }
  }
}

impl From<WorkflowRegistrationError> for WorkflowError {
  fn from(source: WorkflowRegistrationError) -> Self {
    Self::Registration { source }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn messages_carry_the_path_and_never_a_value() {
    let error = PlatformError::invalid("providers.openai.kind", "unknown");
    assert_eq!(
      error.to_string(),
      "invalid value at `providers.openai.kind`: unknown"
    );

    let missing = PlatformError::MissingEnv {
      variable: "OPENAI_API_KEY".to_owned(),
    };
    assert_eq!(
      missing.to_string(),
      "environment variable `OPENAI_API_KEY` is not set"
    );
  }
}
