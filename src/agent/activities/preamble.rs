//! Activity that stores an agent's preamble in the session log.
//!
//! The activity owns the active [`LogStorage`] and the worker-local registry of
//! agent runtimes. Its input carries only identifiers and the deterministic
//! message identifier, so a retry or a replay on another node resolves the same
//! runtime and writes the same record.
//!
//! Temporal scheduling attributes live in [`ActivitySchedule`] and are applied
//! by the workflow; the activity does not need them.
//!
//! [`ActivitySchedule`]: crate::agent::runtime_config::ActivitySchedule

#![expect(
  unreachable_pub,
  reason = "the Temporal activity macro generates public interface types; the \
            activities module is crate-private, and the types must remain \
            visible to the SDK macros within that boundary"
)]

use std::{collections::HashMap, fmt, sync::Arc};

use serde::{Deserialize, Serialize};
use temporalio_sdk::ApplicationFailure;
use temporalio_sdk::activities::{ActivityContext, ActivityError, activities};
use thiserror::Error as ThisError;
use tracing::Instrument as _;

use crate::session::MessageId;
use crate::{
  agent::runtime::AgentRuntime,
  identity::{AgentId, SessionId},
  memory::session::{LogError, LogMessage, LogStorage},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LogPreambleInput {
  agent_id: AgentId,
  session_id: SessionId,
}

impl LogPreambleInput {
  /// Builds the activity input from deterministic values.
  pub(crate) const fn new(agent_id: AgentId, session_id: SessionId) -> Self {
    Self {
      agent_id,
      session_id,
    }
  }
}

/// Activities that write the agent preamble.
pub struct PreambleActivities {
  storage: Arc<dyn LogStorage>,
  runtimes: Arc<HashMap<AgentId, Arc<AgentRuntime>>>,
}

impl fmt::Debug for PreambleActivities {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("PreambleActivities").finish_non_exhaustive()
  }
}

impl PreambleActivities {
  /// Builds the activity set from the worker's dependencies.
  pub(in crate::agent) fn new(
    storage: Arc<dyn LogStorage>,
    runtimes: Arc<HashMap<AgentId, Arc<AgentRuntime>>>,
  ) -> Self {
    Self { storage, runtimes }
  }

  /// Resolves the runtime and appends the preamble once.
  ///
  /// # Errors
  ///
  /// Returns [`PreambleFailure::UnknownAgent`] when the agent is not
  /// registered, [`PreambleFailure::Storage`] when the backend fails, and
  /// [`PreambleFailure::MissingMessageId`] when the backend accepts the append
  /// but returns no identifier for it.
  async fn append_preamble(
    &self,
    input: &LogPreambleInput,
  ) -> Result<MessageId, PreambleFailure> {
    let runtime = self.runtimes.get(&input.agent_id).ok_or_else(|| {
      PreambleFailure::UnknownAgent {
        agent_id: input.agent_id.clone(),
      }
    })?;
    let message = Arc::clone(runtime.preamble());
    let log = LogMessage::preamble(&input.agent_id, &input.session_id, message);

    let res = self
      .storage
      .append(&input.agent_id, &input.session_id, vec![log])
      .await?;

    res
      .into_iter()
      .next()
      .ok_or(PreambleFailure::MissingMessageId)
  }
}

#[activities]
impl PreambleActivities {
  /// Stores the agent preamble in the session log.
  ///
  /// The message identifier arrives in the input, so retries are idempotent.
  ///
  /// # Errors
  ///
  /// Returns a retryable activity failure when the storage backend fails or
  /// returns no identifier for the appended message, and a non-retryable one
  /// when the worker does not know the agent.
  #[activity]
  pub async fn log_preamble(
    self: Arc<Self>,
    _ctx: ActivityContext,
    input: LogPreambleInput,
  ) -> Result<(), ActivityError> {
    self.store_and_report(input).await
  }
}

impl PreambleActivities {
  /// Stores the preamble and traces the outcome.
  async fn store_and_report(
    &self,
    input: LogPreambleInput,
  ) -> Result<(), ActivityError> {
    let span = tracing::info_span!(
      "store_session_preamble",
      agent_id = %input.agent_id,
      session_id = %input.session_id,
    );

    async move {
      match self.append_preamble(&input).await {
        Ok(message_id) => {
          tracing::info!(
            message_id = %message_id,
            "session preamble stored"
          );
          Ok(())
        }
        Err(error) => {
          tracing::error!(
            error = %error,
            "failed to store the session preamble"
          );
          Err(error.into_activity_error())
        }
      }
    }
    .instrument(span)
    .await
  }
}

/// Failure that prevented the preamble from being stored.
#[derive(Debug, ThisError)]
enum PreambleFailure {
  /// The worker does not know the agent requested by the workflow.
  #[error("agent `{agent_id}` is not configured on this worker")]
  UnknownAgent {
    /// Identifier the workflow asked for.
    agent_id: AgentId,
  },
  /// The log backend failed.
  #[error(transparent)]
  Storage(#[from] LogError),
  /// The log backend accepted the append but returned no identifier for it.
  #[error("the storage backend returned no message identifier")]
  MissingMessageId,
}

impl PreambleFailure {
  /// Converts the failure into a Temporal activity error.
  ///
  /// Storage failures are retryable: the append is idempotent, so a transient
  /// backend inconsistency can be resolved by a retry. An unknown agent is a
  /// deployment mismatch and must not consume retries.
  fn into_activity_error(self) -> ActivityError {
    let retryable = matches!(&self, Self::Storage(_) | Self::MissingMessageId);
    let failure = if retryable {
      ApplicationFailure::new(self)
    } else {
      ApplicationFailure::non_retryable(self)
    };

    ActivityError::application(failure)
  }
}

#[cfg(test)]
mod tests {
  use async_trait::async_trait;
  use rig_core::completion::Message;

  use super::*;
  use crate::{
    AgentBuilder,
    memory::session::{
      Etiqueta, StoredLogMessage, inmemory::InMemoryLogStorage,
    },
  };

  fn runtime(agent_id: &str) -> Arc<AgentRuntime> {
    let agent = AgentBuilder::default()
      .id(agent_id.to_owned())
      .instructions("system prompt".to_owned())
      .build()
      .expect("id and instructions are provided");

    Arc::new(AgentRuntime::from_agent(&agent))
  }

  fn activities(
    storage: Arc<dyn LogStorage>,
    agents: &[&str],
  ) -> PreambleActivities {
    let runtimes = agents
      .iter()
      .map(|agent_id| ((*agent_id).to_owned(), runtime(agent_id)))
      .collect::<HashMap<_, _>>();

    PreambleActivities::new(storage, Arc::new(runtimes))
  }

  fn input(agent_id: &str, session_id: &str) -> LogPreambleInput {
    LogPreambleInput::new(agent_id.to_owned(), session_id.to_owned())
  }

  #[tokio::test]
  async fn preamble_is_stored_once_and_logged() {
    // Arrange
    let storage = Arc::new(InMemoryLogStorage::new());
    let storage_handle = Arc::clone(&storage);
    let log_storage: Arc<dyn LogStorage> = storage_handle;
    let activities = activities(log_storage, &["agent-a"]);
    let preamble = input("agent-a", "session-1");

    // Act
    activities
      .store_and_report(preamble.clone())
      .await
      .expect("first attempt stores the preamble");
    activities
      .store_and_report(preamble)
      .await
      .expect("a retry is idempotent");

    // Assert
    let (_, stored) = storage
      .drain_next_batch("agent-a", "session-1", 0)
      .await
      .expect("drain works")
      .expect("one partition exists");
    let logs = stored
      .iter()
      .map(|item| {
        serde_json::from_slice::<LogMessage>(&item.payload)
          .expect("payload decodes")
      })
      .collect::<Vec<_>>();
    assert_eq!(logs.len(), 1);
    let log = logs.first().expect("one record");
    assert_eq!(log.etiqueta, Etiqueta::Preamble);
    assert_eq!(log.id, "preamble:agent-a:session-1");
    let Message::System { content } = log.message.as_ref() else {
      panic!("the preamble is a system message");
    };
    assert_eq!(content, "system prompt");
  }

  #[tokio::test]
  async fn storage_failure_is_retryable_and_logged() {
    // Arrange
    let activities = activities(Arc::new(FailingStorage), &["agent-a"]);

    // Act
    let error = activities
      .store_and_report(input("agent-a", "session-1"))
      .await
      .expect_err("the storage fails");

    // Assert
    match error {
      ActivityError::Application(failure) => {
        assert!(!failure.is_non_retryable());
      }
      other => panic!("unexpected activity error: {other:?}"),
    }
  }

  #[tokio::test]
  async fn unknown_agent_is_not_retryable() {
    // Arrange
    let activities =
      activities(Arc::new(InMemoryLogStorage::new()), &["agent-a"]);

    // Act
    let error = activities
      .store_and_report(input("agent-b", "session-1"))
      .await
      .expect_err("the agent is not registered");

    // Assert
    match error {
      ActivityError::Application(failure) => {
        assert!(failure.is_non_retryable());
      }
      other => panic!("unexpected activity error: {other:?}"),
    }
  }

  #[tokio::test]
  async fn missing_message_identifier_is_retryable() {
    // Arrange
    let activities = activities(Arc::new(SilentStorage), &["agent-a"]);

    // Act
    let error = activities
      .store_and_report(input("agent-a", "session-1"))
      .await
      .expect_err("the backend returns no identifier");

    // Assert
    match error {
      ActivityError::Application(failure) => {
        assert!(!failure.is_non_retryable());
        let cause = failure
          .source_error()
          .downcast_ref::<PreambleFailure>()
          .expect("the failure is the preamble failure");
        assert!(matches!(cause, PreambleFailure::MissingMessageId));
      }
      other => panic!("unexpected activity error: {other:?}"),
    }
  }

  /// Storage that accepts appends but reports no identifiers for them.
  #[derive(Debug)]
  struct SilentStorage;

  #[async_trait]
  impl LogStorage for SilentStorage {
    async fn append(
      &self,
      _agent_id: &str,
      _session_id: &str,
      _messages: Vec<LogMessage>,
    ) -> Result<Vec<MessageId>, LogError> {
      Ok(Vec::new())
    }

    async fn history(
      &self,
      _agent_id: &str,
      _session_id: &str,
    ) -> Result<Vec<Message>, LogError> {
      Ok(Vec::new())
    }

    async fn drain_next_batch(
      &self,
      _agent_id: &str,
      _session_id: &str,
      _batch_index: usize,
    ) -> Result<Option<(usize, Vec<StoredLogMessage>)>, LogError> {
      Ok(None)
    }

    async fn delete_session(
      &self,
      _agent_id: &str,
      _session_id: &str,
    ) -> Result<(), LogError> {
      Ok(())
    }
  }

  #[derive(Debug)]
  struct FailingStorage;

  #[async_trait]
  impl LogStorage for FailingStorage {
    async fn append(
      &self,
      _agent_id: &str,
      _session_id: &str,
      _messages: Vec<LogMessage>,
    ) -> Result<Vec<MessageId>, LogError> {
      Err(LogError::Storage {
        source: Box::new(std::io::Error::other("down")),
      })
    }

    async fn history(
      &self,
      _agent_id: &str,
      _session_id: &str,
    ) -> Result<Vec<Message>, LogError> {
      Ok(Vec::new())
    }

    async fn drain_next_batch(
      &self,
      _agent_id: &str,
      _session_id: &str,
      _batch_index: usize,
    ) -> Result<Option<(usize, Vec<StoredLogMessage>)>, LogError> {
      Ok(None)
    }

    async fn delete_session(
      &self,
      _agent_id: &str,
      _session_id: &str,
    ) -> Result<(), LogError> {
      Ok(())
    }
  }
}
