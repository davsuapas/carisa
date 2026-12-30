//! Temporal activity that publishes an already-decided workflow envelope.
//!
//! The workflow owns deterministic identity, replay-safe time, body
//! serialization, and the resolved retry policy.
//!
//! # Behavior
//!
//! This activity only applies the effective activity window and heartbeat
//! against the worker's sink. It never computes an `event_id` or serializes
//! the body, and any emission error becomes a non-retryable activity failure
//! so Temporal does not extend the configured window. See
//! [`crate::stream::Emitter`] for the emitter guide, including workflow
//! context, effective-window, heartbeat, identifier, and error contracts.
//!
//! # Limits
//!
//! An invalid policy snapshot is rejected as a non-retryable activity failure
//! with the `invalid_retry_policy` code. Failures logged by the activity carry
//! correlation metadata and classification only, never the body.

#![expect(
  unreachable_pub,
  reason = "Temporal activity interface types require pub declarations inside \
            this crate-private module"
)]
#![expect(
  dead_code,
  reason = "publish activity interface helpers are exercised through worker \
            registration and tests rather than direct production calls"
)]

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use temporalio_sdk::{
  ApplicationFailure,
  activities::{ActivityContext, ActivityError, activities},
};

use super::{
  EmitError, Envelope, RetryPolicySnapshot, RetryWindow, StreamRuntime,
  emitter::EmissionContext,
  identity::Position,
  retry::{Heartbeat, HeartbeatConfig, SystemClock},
};

/// Input of the workflow publishing activity.
///
/// The envelope is immutable and already identified and serialized by the
/// workflow. The policy snapshot is converted back through a validated
/// constructor in the activity, and `window` is the per-kind maximum resolved
/// by the workflow.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublishEnvelopeInput {
  envelope: Envelope,
  policy: RetryPolicySnapshot,
  window: RetryWindow,
}

impl PublishEnvelopeInput {
  /// Builds the input from an identified envelope and validated policy.
  pub(crate) const fn new(
    envelope: Envelope,
    policy: RetryPolicySnapshot,
    window: RetryWindow,
  ) -> Self {
    Self {
      envelope,
      policy,
      window,
    }
  }

  /// Returns the already identified envelope.
  pub(crate) const fn envelope(&self) -> &Envelope {
    &self.envelope
  }

  /// Returns the configured retry policy snapshot.
  pub(crate) const fn policy(&self) -> &RetryPolicySnapshot {
    &self.policy
  }

  /// Returns the per-kind maximum window resolved by the workflow.
  pub(crate) const fn window(&self) -> RetryWindow {
    self.window
  }
}

/// Activities that publish workflow-decided envelopes to the worker sink.
pub struct EmitActivities {
  runtime: StreamRuntime,
  start_to_close: Duration,
}

impl EmitActivities {
  /// Builds the publishing activity set from the worker dependencies.
  pub(crate) const fn new(
    runtime: StreamRuntime,
    start_to_close: Duration,
  ) -> Self {
    Self {
      runtime,
      start_to_close,
    }
  }
}

impl std::fmt::Debug for EmitActivities {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter
      .debug_struct("EmitActivities")
      .field("start_to_close", &self.start_to_close)
      .finish_non_exhaustive()
  }
}

/// Heartbeat callback connected to the running Temporal activity.
struct PublishHeartbeat {
  ctx: ActivityContext,
}

#[async_trait]
impl Heartbeat for PublishHeartbeat {
  async fn beat(&self) -> Result<(), String> {
    self
      .ctx
      .record_heartbeat(())
      .await
      .map_err(|error| error.to_string())
  }
}

#[activities]
impl EmitActivities {
  /// Publishes one workflow-decided envelope with the configured window.
  ///
  /// # Errors
  ///
  /// Returns a non-retryable application failure when the emission is not
  /// confirmed, a heartbeat fails, or the configured policy snapshot is
  /// invalid.
  #[activity]
  pub async fn publish(
    self: Arc<Self>,
    ctx: ActivityContext,
    input: PublishEnvelopeInput,
  ) -> Result<(), ActivityError> {
    let policy = input.policy.to_policy().map_err(|_error| {
      tracing::error!(
        agent_id = input.envelope.source().agent_id(),
        session_id = input.envelope.source().session_id(),
        event_id = %input.envelope.event_id(),
        kind = input.envelope.kind(),
        classification = "invalid_policy",
        "publish activity rejected its policy"
      );
      ActivityError::application(
        ApplicationFailure::builder("invalid_retry_policy")
          .type_name("invalid_retry_policy".to_owned())
          .non_retryable(true)
          .build(),
      )
    })?;
    let heartbeat_timeout = ctx.info().heartbeat_timeout;
    let heartbeat =
      heartbeat_timeout
        .filter(|timeout| !timeout.is_zero())
        .map(|timeout| {
          HeartbeatConfig::new(
            timeout,
            Arc::new(PublishHeartbeat { ctx: ctx.clone() }),
          )
        });
    let context = EmissionContext {
      source: input.envelope.source().clone(),
      position: Position::Activity {
        message_id: String::new(),
        call_id: None,
      },
      activity_attempt: ctx.info().attempt,
      clock: Arc::new(SystemClock),
      deadline: activity_deadline(ctx.info().deadline, self.start_to_close),
      start_to_close: self.start_to_close,
      heartbeat,
    };
    let emitter =
      super::Emitter::new(Arc::clone(self.runtime.sink()), policy, context);
    match emitter
      .publish_envelope(&input.envelope, input.envelope.kind(), input.window)
      .await
    {
      Ok(()) => Ok(()),
      Err(error) => Err(into_activity_error(&input.envelope, &error)),
    }
  }
}

/// Converts the Temporal deadline to the emitter's monotonic clock.
fn activity_deadline(
  deadline: Option<std::time::SystemTime>,
  start_to_close: Duration,
) -> tokio::time::Instant {
  let now = tokio::time::Instant::now();
  deadline.map_or_else(
    || {
      now
        .checked_add(start_to_close)
        .unwrap_or_else(tokio::time::Instant::now)
    },
    |deadline| {
      let remaining = deadline
        .duration_since(std::time::SystemTime::now())
        .unwrap_or(Duration::ZERO);
      now
        .checked_add(remaining)
        .unwrap_or_else(tokio::time::Instant::now)
    },
  )
}

/// Converts an emission failure into a non-retryable activity failure.
fn into_activity_error(
  envelope: &Envelope,
  error: &EmitError,
) -> ActivityError {
  let code = match error {
    EmitError::Unconfirmed { .. } => "emission_unconfirmed",
    EmitError::Heartbeat { .. } => "emission_heartbeat",
    EmitError::IdentityExhausted => "emission_identity_exhausted",
  };
  tracing::error!(
    agent_id = envelope.source().agent_id(),
    session_id = envelope.source().session_id(),
    event_id = %envelope.event_id(),
    kind = envelope.kind(),
    classification = code,
    "workflow publish activity failed"
  );
  let failure = ApplicationFailure::builder(code)
    .type_name(code.to_owned())
    .non_retryable(true)
    .build();
  ActivityError::application(failure)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::stream::{
    EmitCause, EmitOptions, Source, build_complete_envelope,
  };

  fn envelope() -> Envelope {
    let position = Position::Workflow {
      emission_id: "emission-1".to_owned(),
    };
    build_complete_envelope(
      Source::new("agent", "session"),
      &position,
      "system.ready",
      serde_json::json!({"secret": "never logged"}),
      1_700_000_000_000,
      EmitOptions::new(),
    )
  }

  #[test]
  fn publish_input_round_trips_with_identified_envelope() {
    let envelope = envelope();
    let policy =
      RetryPolicySnapshot::from_policy(&crate::stream::RetryPolicy::default());
    let window = RetryWindow::from_millis(30_000).expect("positive window");
    let input = PublishEnvelopeInput::new(envelope.clone(), policy, window);
    let serialized = serde_json::to_value(&input).expect("input serializes");
    let restored: PublishEnvelopeInput =
      serde_json::from_value(serialized).expect("input deserializes");

    assert_eq!(restored.envelope(), &envelope);
    assert_eq!(restored.window(), window);
    assert_eq!(
      restored
        .policy()
        .to_policy()
        .expect("valid policy")
        .window(),
      window
    );
  }

  #[test]
  fn invalid_policy_snapshot_is_rejected() {
    let snapshot = RetryPolicySnapshot {
      window_ms: 0,
      initial_wait_ms: 100,
      backoff_factor: 2.0,
      max_wait_ms: 10_000,
    };

    assert!(snapshot.to_policy().is_err());
  }

  #[test]
  fn unconfirmed_error_becomes_non_retryable_activity_failure() {
    let envelope = envelope();
    let event_id = envelope.event_id().clone();
    let error = EmitError::Unconfirmed {
      event_id,
      last_error: EmitCause::BudgetExhausted,
    };

    let converted = into_activity_error(&envelope, &error);

    let rendered = format!("{converted:?}");
    assert!(!rendered.contains("never logged"));
    match converted {
      ActivityError::Application(failure) => {
        assert!(failure.is_non_retryable());
        assert_eq!(failure.type_name(), Some("emission_unconfirmed"));
      }
      other => panic!("unexpected activity error: {other:?}"),
    }
  }

  #[test]
  fn heartbeat_error_becomes_activity_heartbeat_code() {
    let envelope = envelope();

    let converted = into_activity_error(
      &envelope,
      &EmitError::Heartbeat {
        message: "lost".to_owned(),
      },
    );

    match converted {
      ActivityError::Application(failure) => {
        assert!(failure.is_non_retryable());
        assert_eq!(failure.type_name(), Some("emission_heartbeat"));
      }
      other => panic!("unexpected activity error: {other:?}"),
    }
  }
}
