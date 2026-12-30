//! Retry window, effective activity budget, and heartbeat-aware retries.
//!
//! The configured [`RetryPolicy`] holds a maximum confirmation window and an
//! exponential backoff.
//!
//! # Behavior
//!
//! ## Effective deadline
//!
//! Before the first attempt the engine computes the effective confirmation
//! deadline as the minimum of the configured window deadline and the activity
//! deadline minus the derived safety margin
//! `min(5 s, max(1 s, 10 % of start_to_close))`.
//!
//! A send that cannot start or whose next retry cannot start before the
//! effective deadline is not attempted; the engine returns
//! [`EmitCause::BudgetExhausted`] when the activity budget is the limiting
//! factor, or the last retryable sink failure when the configured window is
//! the limiting factor. Every sink call is cancelled at the effective
//! deadline, so the emitter never waits for Temporal to cancel the activity.
//!
//! ## Heartbeat
//!
//! When the activity configures heartbeat, the empty heartbeat runs in the
//! same future as sends and backoff through `select!`. It is coalesced at most
//! every `heartbeat_timeout / 2`, never starts if the send finishes before the
//! first interval, and does not extend any Temporal timeout. Cancelling the
//! returned future drops the send and the heartbeat together; no task is
//! detached. A heartbeat error is reported separately from an unconfirmed
//! send.
//!
//! # Limits
//!
//! The margin is never configurable.
//!
//! # How it works
//!
//! The clock is an internal abstraction so tests can run with paused time.

#![expect(
  clippy::redundant_pub_crate,
  reason = "the submodule stays crate-private while runtimes consume its \
            crate-internal contracts"
)]

use std::{
  collections::BTreeMap,
  fmt,
  num::NonZeroU64,
  sync::Arc,
  time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use derive_builder::Builder;
use serde::{Deserialize, Serialize};
use thiserror::Error as ThisError;
use tokio::time::Instant;

use super::emitter::{EmitCause, Envelope, MessageSink, SendError};

/// Default retry window, in milliseconds.
const DEFAULT_WINDOW_MS: u64 = 30_000;
/// Default initial backoff wait, in milliseconds.
const DEFAULT_INITIAL_WAIT_MS: u64 = 100;
/// Default backoff multiplier.
const DEFAULT_FACTOR: f64 = 2.0;
/// Default maximum backoff wait, in milliseconds.
const DEFAULT_MAX_WAIT_MS: u64 = 10_000;
/// Lower bound of the derived activity deadline margin.
const MIN_DEADLINE_MARGIN: Duration = Duration::from_secs(1);
/// Upper bound of the derived activity deadline margin.
const MAX_DEADLINE_MARGIN: Duration = Duration::from_secs(5);

/// Returns a guaranteed non-zero value for compile-time defaults.
const fn non_zero(value: u64) -> NonZeroU64 {
  match NonZeroU64::new(value) {
    Some(value) => value,
    None => NonZeroU64::MIN,
  }
}

/// Validation error for a retry window or retry policy.
#[derive(Debug, Clone, PartialEq, Eq, ThisError)]
#[non_exhaustive]
pub enum RetryConfigError {
  /// The retry window was zero.
  #[error("retry window must be greater than zero")]
  ZeroWindow,
  /// The initial backoff wait was zero.
  #[error("initial retry wait must be greater than zero")]
  ZeroInitialWait,
  /// The backoff multiplier was NaN, infinite, or below `1.0`.
  #[error("retry backoff factor must be finite and at least 1.0")]
  InvalidFactor,
  /// The maximum wait was less than the initial wait.
  #[error("maximum retry wait must not be less than the initial wait")]
  MaxWaitBelowInitial,
}

/// Positive configured retry window for one emission, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RetryWindow(NonZeroU64);

impl RetryWindow {
  /// Builds a window from a positive number of milliseconds.
  ///
  /// # Errors
  ///
  /// [`RetryConfigError::ZeroWindow`] when `millis` is zero.
  pub fn from_millis(millis: u64) -> Result<Self, RetryConfigError> {
    NonZeroU64::new(millis)
      .map(Self)
      .ok_or(RetryConfigError::ZeroWindow)
  }

  /// Returns the configured window in milliseconds.
  pub const fn millis(self) -> u64 {
    self.0.get()
  }

  /// Returns the configured window as a duration.
  pub const fn as_duration(self) -> Duration {
    Duration::from_millis(self.0.get())
  }
}

impl From<RetryWindow> for Duration {
  fn from(window: RetryWindow) -> Self {
    window.as_duration()
  }
}

/// Retry maximum window and exponential backoff configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct RetryPolicy {
  window: RetryWindow,
  initial_wait: Duration,
  factor: f64,
  max_wait: Duration,
}

impl RetryPolicy {
  /// Builds a validated retry policy.
  ///
  /// # Errors
  ///
  /// [`RetryConfigError`] when the initial wait is zero, the factor is not
  /// finite or below `1.0`, or the maximum wait is below the initial wait.
  pub fn new(
    window: RetryWindow,
    initial_wait: Duration,
    factor: f64,
    max_wait: Duration,
  ) -> Result<Self, RetryConfigError> {
    if initial_wait.is_zero() {
      return Err(RetryConfigError::ZeroInitialWait);
    }
    if !factor.is_finite() || factor < 1.0 {
      return Err(RetryConfigError::InvalidFactor);
    }
    if max_wait < initial_wait {
      return Err(RetryConfigError::MaxWaitBelowInitial);
    }

    Ok(Self {
      window,
      initial_wait,
      factor,
      max_wait,
    })
  }

  /// Returns the configured maximum window.
  pub const fn window(&self) -> RetryWindow {
    self.window
  }

  /// Returns the initial wait before the second attempt.
  pub const fn initial_wait(&self) -> Duration {
    self.initial_wait
  }

  /// Returns the backoff multiplier.
  pub const fn factor(&self) -> f64 {
    self.factor
  }

  /// Returns the maximum wait between attempts.
  pub const fn max_wait(&self) -> Duration {
    self.max_wait
  }
}

impl Default for RetryPolicy {
  fn default() -> Self {
    Self {
      window: RetryWindow(non_zero(DEFAULT_WINDOW_MS)),
      initial_wait: Duration::from_millis(DEFAULT_INITIAL_WAIT_MS),
      factor: DEFAULT_FACTOR,
      max_wait: Duration::from_millis(DEFAULT_MAX_WAIT_MS),
    }
  }
}

/// Platform stream retry defaults and per-kind window overrides.
///
/// Every field has a contract default: a `30 s` maximum confirmation window,
/// `100 ms` initial wait, `2.0` backoff factor, and `10 s` maximum wait. The
/// optional `kind_windows_ms` map grants specific message kinds their own
/// maximum window. Values are validated when the platform is built, using
/// stable configuration paths.
#[derive(Builder, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[builder(pattern = "owned", derive(Clone, Debug))]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct StreamConfig {
  /// Maximum confirmation window, in milliseconds.
  #[builder(default = "DEFAULT_WINDOW_MS")]
  window_ms: u64,
  /// Wait before the second attempt, in milliseconds.
  #[builder(default = "DEFAULT_INITIAL_WAIT_MS")]
  initial_wait_ms: u64,
  /// Multiplier applied to each retry wait.
  #[builder(default = "DEFAULT_FACTOR")]
  backoff_factor: f64,
  /// Maximum wait between attempts, in milliseconds.
  #[builder(default = "DEFAULT_MAX_WAIT_MS")]
  max_wait_ms: u64,
  /// Per-kind maximum confirmation windows, in milliseconds.
  #[builder(default)]
  kind_windows_ms: BTreeMap<String, u64>,
}

impl Default for StreamConfig {
  fn default() -> Self {
    Self {
      window_ms: DEFAULT_WINDOW_MS,
      initial_wait_ms: DEFAULT_INITIAL_WAIT_MS,
      backoff_factor: DEFAULT_FACTOR,
      max_wait_ms: DEFAULT_MAX_WAIT_MS,
      kind_windows_ms: BTreeMap::new(),
    }
  }
}

impl StreamConfig {
  /// Returns the default maximum confirmation window, in milliseconds.
  pub const fn window_ms(&self) -> u64 {
    self.window_ms
  }

  /// Returns the initial retry wait, in milliseconds.
  pub const fn initial_wait_ms(&self) -> u64 {
    self.initial_wait_ms
  }

  /// Returns the backoff multiplier.
  pub const fn backoff_factor(&self) -> f64 {
    self.backoff_factor
  }

  /// Returns the maximum retry wait, in milliseconds.
  pub const fn max_wait_ms(&self) -> u64 {
    self.max_wait_ms
  }

  /// Returns the per-kind maximum window overrides, in milliseconds.
  pub const fn kind_windows_ms(&self) -> &BTreeMap<String, u64> {
    &self.kind_windows_ms
  }
}

/// Validation failure of a [`StreamConfig`] with its relative field path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InvalidStreamConfig {
  /// Field path relative to the `stream` section.
  pub(crate) field: String,
  /// Stable validation message.
  pub(crate) message: &'static str,
}

/// Validated stream retry configuration consumed by platform runtimes.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ResolvedStreamConfig {
  policy: RetryPolicy,
  kind_windows: BTreeMap<String, RetryWindow>,
}

impl ResolvedStreamConfig {
  /// Validates raw configuration and resolves validated windows per kind.
  ///
  /// # Errors
  ///
  /// [`InvalidStreamConfig`] with the exact field path when a window or wait
  /// is zero, the factor is not finite or below `1.0`, the maximum wait is
  /// below the initial wait, or a kind window is zero.
  pub(crate) fn from_config(
    config: &StreamConfig,
  ) -> Result<Self, InvalidStreamConfig> {
    if config.window_ms == 0 {
      return Err(InvalidStreamConfig {
        field: "window_ms".to_owned(),
        message: "must be greater than zero",
      });
    }
    if config.initial_wait_ms == 0 {
      return Err(InvalidStreamConfig {
        field: "initial_wait_ms".to_owned(),
        message: "must be greater than zero",
      });
    }
    if !config.backoff_factor.is_finite() || config.backoff_factor < 1.0 {
      return Err(InvalidStreamConfig {
        field: "backoff_factor".to_owned(),
        message: "must be finite and at least 1.0",
      });
    }
    if config.max_wait_ms < config.initial_wait_ms {
      return Err(InvalidStreamConfig {
        field: "max_wait_ms".to_owned(),
        message: "must be at least the initial wait",
      });
    }

    let Some(window) = NonZeroU64::new(config.window_ms).map(RetryWindow)
    else {
      return Err(InvalidStreamConfig {
        field: "window_ms".to_owned(),
        message: "must be greater than zero",
      });
    };
    let mut kind_windows = BTreeMap::new();
    for (kind, millis) in &config.kind_windows_ms {
      let window =
        NonZeroU64::new(*millis).map(RetryWindow).ok_or_else(|| {
          InvalidStreamConfig {
            field: format!("kind_windows_ms.{kind}"),
            message: "must be greater than zero",
          }
        })?;
      kind_windows.insert(kind.clone(), window);
    }

    Ok(Self {
      policy: RetryPolicy {
        window,
        initial_wait: Duration::from_millis(config.initial_wait_ms),
        factor: config.backoff_factor,
        max_wait: Duration::from_millis(config.max_wait_ms),
      },
      kind_windows,
    })
  }

  /// Returns the validated retry policy.
  pub(crate) const fn policy(&self) -> &RetryPolicy {
    &self.policy
  }

  /// Returns the configured default maximum window.
  pub(crate) const fn window(&self) -> RetryWindow {
    self.policy.window()
  }

  /// Returns the maximum window configured for one kind.
  pub(crate) fn window_for(&self, kind: &str) -> RetryWindow {
    self
      .kind_windows
      .get(kind)
      .copied()
      .unwrap_or_else(|| self.policy.window())
  }

  /// Returns the configured per-kind maximum windows.
  pub(crate) const fn kind_windows(&self) -> &BTreeMap<String, RetryWindow> {
    &self.kind_windows
  }

  /// Returns the largest configured window across the default and overrides.
  pub(crate) fn max_window(&self) -> RetryWindow {
    let base = self.policy.window();
    self
      .kind_windows
      .values()
      .copied()
      .filter(|window| window.millis() > base.millis())
      .max_by_key(|window| window.millis())
      .unwrap_or(base)
  }
}

/// Returns the wait before retry number `retry_index` (the first retry is 0).
pub(crate) fn backoff_delay(
  policy: &RetryPolicy,
  retry_index: u32,
) -> Duration {
  let max_seconds = policy.max_wait.as_secs_f64();
  let initial_seconds = policy.initial_wait.as_secs_f64();
  let mut seconds = initial_seconds;
  if policy.factor > 1.0 {
    let exponent = i32::try_from(retry_index).unwrap_or(i32::MAX);
    seconds *= policy.factor.powi(exponent);
  }
  if !seconds.is_finite() || seconds >= max_seconds {
    return policy.max_wait;
  }
  Duration::try_from_secs_f64(seconds).unwrap_or(policy.max_wait)
}

/// Returns the non-configurable safety margin for an activity timeout.
///
/// The margin is `min(5 s, max(1 s, 10 % of start_to_close))`, computed with
/// integer nanosecond division.
pub(crate) fn deadline_margin(start_to_close: Duration) -> Duration {
  let ten_percent = start_to_close.checked_div(10).unwrap_or(Duration::ZERO);
  ten_percent
    .max(MIN_DEADLINE_MARGIN)
    .min(MAX_DEADLINE_MARGIN)
}

/// Returns the effective window left at `now` for one emission.
///
/// The result is the smaller of the configured window and the remaining
/// activity budget after subtracting the derived margin. It is zero when no
/// useful budget remains.
#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "retry tests and integration inspect the effective window"
  )
)]
pub(crate) fn effective_window(
  now: Instant,
  deadline: Instant,
  start_to_close: Duration,
  configured: RetryWindow,
) -> Duration {
  let Some(budget_deadline) =
    deadline.checked_sub(deadline_margin(start_to_close))
  else {
    return Duration::ZERO;
  };
  let remaining = budget_deadline.saturating_duration_since(now);
  configured.as_duration().min(remaining)
}

/// Serializable snapshot of a validated retry policy.
///
/// The workflow builds the snapshot from an already validated policy and
/// passes it in the publish activity input. The activity converts it back
/// through [`Self::to_policy`] and rejects invalid values before using it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RetryPolicySnapshot {
  pub(crate) window_ms: u64,
  pub(crate) initial_wait_ms: u64,
  pub(crate) backoff_factor: f64,
  pub(crate) max_wait_ms: u64,
}

impl RetryPolicySnapshot {
  /// Snapshots an existing validated policy.
  #[cfg_attr(
    not(test),
    expect(
      dead_code,
      reason = "workflow publishing snapshots policies for the publish activity"
    )
  )]
  pub(crate) fn from_policy(policy: &RetryPolicy) -> Self {
    Self {
      window_ms: policy.window.millis(),
      initial_wait_ms: duration_millis(policy.initial_wait),
      backoff_factor: policy.factor,
      max_wait_ms: duration_millis(policy.max_wait),
    }
  }

  /// Rebuilds and validates the retry policy.
  pub(crate) fn to_policy(&self) -> Result<RetryPolicy, RetryConfigError> {
    let window = RetryWindow::from_millis(self.window_ms)?;
    RetryPolicy::new(
      window,
      Duration::from_millis(self.initial_wait_ms),
      self.backoff_factor,
      Duration::from_millis(self.max_wait_ms),
    )
  }
}

/// Converts a duration to whole milliseconds, saturating on overflow.
#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "workflow publishing snapshots policies for the publish activity"
  )
)]
fn duration_millis(duration: Duration) -> u64 {
  u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Injectable clock and wall-clock source used by the emitter.
#[async_trait]
pub(crate) trait Clock: Send + Sync {
  /// Returns the current monotonic instant for deadlines and waits.
  fn now(&self) -> Instant;

  /// Returns the current time as Unix epoch milliseconds.
  fn unix_millis(&self) -> u64;

  /// Waits until the monotonic `deadline`.
  async fn sleep_until(&self, deadline: Instant);
}

/// System-backed clock using Tokio's clock, which supports paused tests.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SystemClock;

#[async_trait]
impl Clock for SystemClock {
  fn now(&self) -> Instant {
    Instant::now()
  }

  fn unix_millis(&self) -> u64 {
    SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map_or(0, |duration| {
        u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
      })
  }

  async fn sleep_until(&self, deadline: Instant) {
    tokio::time::sleep_until(deadline).await;
  }
}

/// Internal heartbeat callback recorded while a send is active.
#[async_trait]
pub(crate) trait Heartbeat: Send + Sync {
  /// Records one empty heartbeat.
  async fn beat(&self) -> Result<(), String>;
}

/// Heartbeat timeout and callback configured for an emitting activity.
pub(crate) struct HeartbeatConfig {
  timeout: Duration,
  heartbeat: Arc<dyn Heartbeat>,
}

impl HeartbeatConfig {
  /// Builds a heartbeat configuration from its timeout and callback.
  pub(crate) fn new(timeout: Duration, heartbeat: Arc<dyn Heartbeat>) -> Self {
    Self { timeout, heartbeat }
  }

  /// Returns the local coalescing interval, half the timeout.
  pub(crate) fn interval(&self) -> Duration {
    self.timeout.checked_div(2).unwrap_or(Duration::ZERO)
  }
}

impl fmt::Debug for HeartbeatConfig {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("HeartbeatConfig")
      .field("timeout", &self.timeout)
      .finish_non_exhaustive()
  }
}

/// Internal failure of one emission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RetryFailure {
  /// The send was not confirmed, with its final cause.
  Unconfirmed(EmitCause),
  /// Recording a heartbeat failed with an infrastructure diagnostic.
  Heartbeat(String),
}

/// Inputs of the retry and heartbeat engine for one already-built envelope.
pub(crate) struct RetryRequest<'a> {
  pub(crate) sink: &'a dyn MessageSink,
  pub(crate) envelope: &'a Envelope,
  pub(crate) policy: &'a RetryPolicy,
  pub(crate) window: RetryWindow,
  pub(crate) deadline: Instant,
  pub(crate) start_to_close: Duration,
  pub(crate) clock: &'a dyn Clock,
  pub(crate) heartbeat: Option<&'a HeartbeatConfig>,
}

/// Executes one emission with backoff and heartbeat inside a single future.
pub(crate) async fn execute(
  request: RetryRequest<'_>,
) -> Result<(), RetryFailure> {
  let clock = request.clock;
  let heartbeat = request.heartbeat;
  let start = clock.now();
  let Some(activity_budget) = request
    .deadline
    .checked_sub(deadline_margin(request.start_to_close))
  else {
    return Err(RetryFailure::Unconfirmed(EmitCause::BudgetExhausted));
  };
  if activity_budget <= start {
    return Err(RetryFailure::Unconfirmed(EmitCause::BudgetExhausted));
  }
  let configured_deadline = start
    .checked_add(request.window.as_duration())
    .unwrap_or(activity_budget);
  let effective_deadline = activity_budget.min(configured_deadline);
  if effective_deadline <= start {
    return Err(RetryFailure::Unconfirmed(EmitCause::BudgetExhausted));
  }

  let operation = attempts(&request, effective_deadline, activity_budget);
  if let Some(config) = heartbeat
    && !config.interval().is_zero()
  {
    with_heartbeat(operation, config, clock).await
  } else {
    operation.await.map_err(RetryFailure::Unconfirmed)
  }
}

/// Outcome of one bounded sink call.
enum SendStep {
  /// The sink future completed.
  Completed(Result<(), SendError>),
  /// The effective deadline expired before the sink completed.
  TimedOut,
}

/// Runs the bounded attempts until confirmation, permanent failure, or budget.
async fn attempts(
  request: &RetryRequest<'_>,
  effective_deadline: Instant,
  activity_budget: Instant,
) -> Result<(), EmitCause> {
  let clock = request.clock;
  let policy = request.policy;
  let mut retry_index: u32 = 0;
  let mut last_retryable: Option<SendError> = None;

  loop {
    let now = clock.now();
    if now >= effective_deadline {
      return Err(if activity_budget <= effective_deadline {
        EmitCause::BudgetExhausted
      } else if let Some(error) = last_retryable {
        EmitCause::Sink(error)
      } else {
        EmitCause::BudgetExhausted
      });
    }

    let step = {
      let send = request.sink.send(request.envelope);
      let timeout = clock.sleep_until(effective_deadline);
      tokio::pin!(send);
      tokio::pin!(timeout);
      tokio::select! {
        biased;
        result = &mut send => SendStep::Completed(result),
        () = &mut timeout => SendStep::TimedOut,
      }
    };

    match step {
      SendStep::Completed(Ok(())) => return Ok(()),
      SendStep::Completed(Err(error @ SendError::Permanent { .. })) => {
        return Err(EmitCause::Sink(error));
      }
      SendStep::Completed(Err(SendError::Retryable { message })) => {
        let error = SendError::Retryable { message };
        last_retryable = Some(error.clone());
        let delay = backoff_delay(policy, retry_index);
        let now = clock.now();
        let Some(next_attempt) = now.checked_add(delay) else {
          return Err(if activity_budget <= now {
            EmitCause::BudgetExhausted
          } else {
            EmitCause::Sink(error)
          });
        };
        if next_attempt >= effective_deadline {
          return Err(if activity_budget <= next_attempt {
            EmitCause::BudgetExhausted
          } else {
            EmitCause::Sink(error)
          });
        }
        clock.sleep_until(next_attempt).await;
        retry_index = retry_index.saturating_add(1);
      }
      SendStep::TimedOut => {
        return Err(if activity_budget <= effective_deadline {
          EmitCause::BudgetExhausted
        } else if let Some(error) = last_retryable {
          EmitCause::Sink(error)
        } else {
          EmitCause::BudgetExhausted
        });
      }
    }
  }
}

/// Runs `operation` while coalescing empty heartbeats every half timeout.
async fn with_heartbeat<F>(
  operation: F,
  config: &HeartbeatConfig,
  clock: &dyn Clock,
) -> Result<(), RetryFailure>
where
  F: Future<Output = Result<(), EmitCause>>,
{
  let interval = config.interval();
  let mut operation = std::pin::pin!(operation);
  let mut next_beat = clock.now().checked_add(interval);

  loop {
    let Some(at) = next_beat else {
      return operation.await.map_err(RetryFailure::Unconfirmed);
    };
    tokio::select! {
      biased;
      result = &mut operation => {
        return result.map_err(RetryFailure::Unconfirmed);
      }
      () = clock.sleep_until(at) => {
        if let Err(message) = config.heartbeat.beat().await {
          return Err(RetryFailure::Heartbeat(message));
        }
        next_beat = clock.now().checked_add(interval);
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use rstest::rstest;

  use super::*;

  fn after(instant: Instant, duration: Duration) -> Instant {
    instant.checked_add(duration).expect("test deadline fits")
  }

  #[test]
  fn default_policy_matches_contract() {
    let policy = RetryPolicy::default();

    assert_eq!(policy.window().millis(), 30_000);
    assert_eq!(policy.initial_wait(), Duration::from_millis(100));
    assert_eq!(policy.factor(), 2.0);
    assert_eq!(policy.max_wait(), Duration::from_secs(10));
  }

  #[test]
  fn zero_window_is_rejected() {
    assert_eq!(
      RetryWindow::from_millis(0),
      Err(RetryConfigError::ZeroWindow)
    );
  }

  #[test]
  fn minimum_window_is_valid() {
    let window = RetryWindow::from_millis(1).expect("one millisecond wins");

    assert_eq!(window.millis(), 1);
    assert_eq!(Duration::from(window), Duration::from_millis(1));
  }

  #[rstest]
  #[case::zero_initial(
    Duration::ZERO,
    2.0,
    Duration::from_secs(1),
    RetryConfigError::ZeroInitialWait
  )]
  #[case::nan_initial(
    Duration::from_millis(1),
    f64::NAN,
    Duration::from_secs(1),
    RetryConfigError::InvalidFactor
  )]
  #[case::infinite_factor(
    Duration::from_millis(1),
    f64::INFINITY,
    Duration::from_secs(1),
    RetryConfigError::InvalidFactor
  )]
  #[case::negative_factor(
    Duration::from_millis(1),
    -1.0,
    Duration::from_secs(1),
    RetryConfigError::InvalidFactor
  )]
  #[case::fractional_factor(
    Duration::from_millis(1),
    0.99,
    Duration::from_secs(1),
    RetryConfigError::InvalidFactor
  )]
  #[case::max_below_initial(
    Duration::from_millis(10),
    2.0,
    Duration::from_millis(9),
    RetryConfigError::MaxWaitBelowInitial
  )]
  fn invalid_policies_are_rejected(
    #[case] initial: Duration,
    #[case] factor: f64,
    #[case] max: Duration,
    #[case] expected: RetryConfigError,
  ) {
    let window = RetryWindow::from_millis(1_000).expect("positive window");

    assert_eq!(
      RetryPolicy::new(window, initial, factor, max),
      Err(expected)
    );
  }

  #[rstest]
  #[case::factor_one(
    Duration::from_millis(100),
    1.0,
    Duration::from_millis(100)
  )]
  #[case::max_equals_initial(
    Duration::from_millis(100),
    2.0,
    Duration::from_millis(100)
  )]
  fn boundary_policies_are_valid(
    #[case] initial: Duration,
    #[case] factor: f64,
    #[case] max: Duration,
  ) {
    let window = RetryWindow::from_millis(1_000).expect("positive window");
    let policy = RetryPolicy::new(window, initial, factor, max)
      .expect("boundary values are valid");

    assert_eq!(policy.initial_wait(), initial);
    assert_eq!(policy.factor(), factor);
    assert_eq!(policy.max_wait(), max);
  }

  #[rstest]
  #[case::under_limit(Duration::from_secs(5), Duration::from_secs(1))]
  #[case::exact_lower_bound(Duration::from_secs(10), Duration::from_secs(1))]
  #[case::ten_percent(Duration::from_secs(20), Duration::from_secs(2))]
  #[case::exact_upper_bound(Duration::from_secs(50), Duration::from_secs(5))]
  #[case::capped(Duration::from_secs(100), Duration::from_secs(5))]
  #[case::sub_second(Duration::from_millis(100), Duration::from_secs(1))]
  fn derived_margin_uses_percentage_with_bounds(
    #[case] start_to_close: Duration,
    #[case] expected: Duration,
  ) {
    assert_eq!(deadline_margin(start_to_close), expected);
  }

  #[rstest]
  #[case::first(0, 100)]
  #[case::second(1, 200)]
  #[case::third(2, 400)]
  #[case::fourth(3, 800)]
  #[case::fifth(4, 1_600)]
  #[case::sixth(5, 3_200)]
  #[case::seventh(6, 6_400)]
  #[case::capped(7, 10_000)]
  #[case::far_capped(100, 10_000)]
  fn backoff_grows_and_caps(
    #[case] retry_index: u32,
    #[case] expected_ms: u64,
  ) {
    let policy = RetryPolicy::default();

    assert_eq!(
      backoff_delay(&policy, retry_index),
      Duration::from_millis(expected_ms)
    );
  }

  #[test]
  fn factor_one_keeps_initial_wait() {
    let window = RetryWindow::from_millis(1_000).expect("positive window");
    let policy = RetryPolicy::new(
      window,
      Duration::from_millis(250),
      1.0,
      Duration::from_secs(1),
    )
    .expect("valid policy");

    assert_eq!(backoff_delay(&policy, 10), Duration::from_millis(250));
  }

  #[tokio::test(start_paused = true)]
  async fn system_clock_advances_with_tokio_time() {
    let clock = SystemClock;
    let before = clock.now();
    assert!(clock.unix_millis() > 0);
    clock
      .sleep_until(after(before, Duration::from_millis(5)))
      .await;
    assert!(clock.now() >= after(before, Duration::from_millis(5)));
  }

  #[tokio::test(start_paused = true)]
  async fn effective_window_never_exceeds_remaining_budget() {
    let window = RetryWindow::from_millis(30_000).expect("positive window");
    let now = Instant::now();
    let deadline = after(now, Duration::from_secs(20));

    assert_eq!(
      effective_window(now, deadline, Duration::from_secs(20), window),
      Duration::from_secs(18)
    );
    assert_eq!(
      effective_window(
        after(now, Duration::from_secs(19)),
        deadline,
        Duration::from_secs(20),
        window
      ),
      Duration::ZERO
    );
  }

  #[test]
  fn stream_config_defaults_match_contract() {
    let config = StreamConfig::default();
    let resolved =
      ResolvedStreamConfig::from_config(&config).expect("defaults are valid");

    assert_eq!(config.window_ms(), 30_000);
    assert_eq!(config.initial_wait_ms(), 100);
    assert_eq!(config.backoff_factor(), 2.0);
    assert_eq!(config.max_wait_ms(), 10_000);
    assert!(config.kind_windows_ms().is_empty());
    assert_eq!(resolved.window().millis(), 30_000);
    assert_eq!(resolved.policy().initial_wait(), Duration::from_millis(100));
    assert_eq!(resolved.policy().factor(), 2.0);
    assert_eq!(resolved.policy().max_wait(), Duration::from_secs(10));
    assert_eq!(resolved.window_for("unknown.kind").millis(), 30_000);
    assert_eq!(resolved.max_window().millis(), 30_000);
  }

  #[test]
  fn stream_config_overrides_windows_per_kind() {
    let config: StreamConfig = serde_json::from_value(serde_json::json!({
      "window_ms": 5_000,
      "initial_wait_ms": 250,
      "backoff_factor": 1.5,
      "max_wait_ms": 2_000,
      "kind_windows_ms": { "llm.text": 45_000 }
    }))
    .expect("stream config parses");
    let resolved =
      ResolvedStreamConfig::from_config(&config).expect("valid config");

    assert_eq!(resolved.window().millis(), 5_000);
    assert_eq!(resolved.window_for("llm.text").millis(), 45_000);
    assert_eq!(resolved.window_for("llm.reasoning").millis(), 5_000);
    assert_eq!(resolved.max_window().millis(), 45_000);
    assert_eq!(resolved.policy().initial_wait(), Duration::from_millis(250));
    assert_eq!(resolved.policy().factor(), 1.5);
    assert_eq!(resolved.policy().max_wait(), Duration::from_secs(2));
  }

  #[rstest]
  #[case::zero_window(r#"{"window_ms":0}"#, "window_ms")]
  #[case::zero_initial(r#"{"initial_wait_ms":0}"#, "initial_wait_ms")]
  #[case::fractional_factor(r#"{"backoff_factor":0.5}"#, "backoff_factor")]
  #[case::max_below_initial(
    r#"{"initial_wait_ms":500,"max_wait_ms":499}"#,
    "max_wait_ms"
  )]
  #[case::zero_kind_window(
    r#"{"kind_windows_ms":{"llm.text":0}}"#,
    "kind_windows_ms.llm.text"
  )]
  fn stream_config_rejects_invalid_values(
    #[case] json: &str,
    #[case] expected_field: &str,
  ) {
    let config: StreamConfig =
      serde_json::from_str(json).expect("raw config parses");
    let error = ResolvedStreamConfig::from_config(&config)
      .expect_err("config is invalid");

    assert_eq!(error.field, expected_field);
  }

  #[test]
  fn stream_config_rejects_non_finite_factor() {
    let config = StreamConfigBuilder::default()
      .backoff_factor(f64::NAN)
      .build()
      .expect("no required fields");
    let error = ResolvedStreamConfig::from_config(&config)
      .expect_err("NaN factor is invalid");

    assert_eq!(error.field, "backoff_factor");
  }

  #[test]
  fn stream_config_rejects_unknown_fields() {
    let error = serde_json::from_str::<StreamConfig>(r#"{"unknown":1}"#)
      .expect_err("unknown fields are rejected");

    assert!(error.to_string().contains("unknown"));
  }
}
