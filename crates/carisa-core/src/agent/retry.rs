//! HTTP-level retry policy applied in front of the provider transport.
//!
//! [`Retries`] is executor configuration, not rig middleware: rig's
//! middleware observes a request, it cannot re-send it. [`RetryingClient`]
//! wraps a transport and re-sends transient failures before rig sees them, so
//! a single completion attempt already absorbs short outages. Temporal still
//! retries the whole activity, which is idempotent because the assistant
//! message identifier is deterministic.
//!
//! # Behavior
//!
//! ## What is retried
//!
//! Only failures that can plausibly succeed on a second try: transport errors
//! without a response, and the statuses 408, 425, 429, 500, 502, 503, and
//! 504. Everything else (an unbuildable client, a protocol error, any other
//! 4xx) fails on the first send. A failure while streaming a body is not
//! retried here either: the request already succeeded, and replaying it from
//! the middle of the body is not safe.
//!
//! ## Backoff
//!
//! Retries are deterministic: exponential backoff starting at the configured
//! `backoff_ms`, doubling per retry and capped at [`MAX_BACKOFF_MS`], with no
//! jitter. A `Retry-After` header in seconds is honored when it does not
//! exceed the cap. Each retry logs one `warn!` with the attempt, the coarse
//! outcome (transport or HTTP status), and the wait, never the body.
//!
//! # Limits
//!
//! ## Composition with Temporal
//!
//! The worst case for one activity attempt is
//! `(max_retries + 1) * timeout + sum(backoffs)`, and it must fit inside the
//! activity `start_to_close` timeout. Because a re-sent POST can be processed
//! twice by the provider (duplicating token consumption), the policy can be
//! disabled with `max_retries: 0`.

use std::time::Duration;

use rig_core::{
  http_client::{
    Bytes, Error, HttpClientExt, LazyBody, MultipartForm, Request, Response,
    Result as HttpResult, StatusCode, StreamingResponse,
  },
  wasm_compat::{WasmCompatSend, sleep},
};
use rig_reqwest::reqwest::header::RETRY_AFTER;

use super::config::Retries;

/// Highest delay a retry may wait, in milliseconds.
const MAX_BACKOFF_MS: u64 = 30_000;

/// Transport wrapper that re-sends transient failures before rig sees them.
///
/// The inner transport and the policy are cloned per request because rig
/// requires the `send` and `send_multipart` futures to be `'static`.
#[derive(Debug)]
pub(super) struct RetryingClient<H> {
  inner: H,
  policy: Retries,
}

impl<H> RetryingClient<H> {
  /// Wraps `inner` with the retry policy it must apply.
  pub(super) const fn new(inner: H, policy: Retries) -> Self {
    Self { inner, policy }
  }
}

impl<H> HttpClientExt for RetryingClient<H>
where
  H: HttpClientExt + Clone + 'static,
{
  fn send(
    &self,
    req: Request<Bytes>,
  ) -> impl Future<Output = HttpResult<Response<LazyBody>>> + WasmCompatSend + 'static
  {
    let inner = self.inner.clone();
    let policy = self.policy.clone();
    let (parts, body) = req.into_parts();

    async move {
      retry_loop(policy, || {
        inner.send(Request::from_parts(parts.clone(), body.clone()))
      })
      .await
    }
  }

  fn send_multipart(
    &self,
    req: Request<MultipartForm>,
  ) -> impl Future<Output = HttpResult<Response<LazyBody>>> + WasmCompatSend + 'static
  {
    let inner = self.inner.clone();
    let policy = self.policy.clone();
    let (parts, body) = req.into_parts();

    async move {
      retry_loop(policy, || {
        inner.send_multipart(Request::from_parts(parts.clone(), body.clone()))
      })
      .await
    }
  }

  fn send_streaming(
    &self,
    req: Request<Bytes>,
  ) -> impl Future<Output = HttpResult<StreamingResponse>> + WasmCompatSend {
    let inner = self.inner.clone();
    let policy = self.policy.clone();
    let (parts, body) = req.into_parts();

    async move {
      retry_loop(policy, || {
        inner.send_streaming(Request::from_parts(parts.clone(), body.clone()))
      })
      .await
    }
  }
}

/// Re-sends `send` while the policy allows it and the failure is transient.
#[expect(
  clippy::result_large_err,
  reason = "rig's HTTP error is large and boxing it would repeat at every \
            transport boundary"
)]
async fn retry_loop<R, Fut, F>(policy: Retries, mut send: F) -> HttpResult<R>
where
  Fut: Future<Output = HttpResult<R>>,
  F: FnMut() -> Fut,
{
  let mut attempt = 0;

  loop {
    match send().await {
      Ok(response) => return Ok(response),
      Err(error) if attempt < policy.max_retries() && should_retry(&error) => {
        let delay = retry_delay(&policy, attempt, retry_after(&error));
        trace_retry(&error, attempt.saturating_add(1), delay);
        sleep(delay).await;
        attempt = attempt.saturating_add(1);
      }
      Err(error) => return Err(error),
    }
  }
}

/// Whether a failure is worth a second send.
fn should_retry(error: &Error) -> bool {
  match error {
    Error::Transient(_) => true,
    Error::InvalidStatusCodeWithDetails { status, .. } => matches!(
      *status,
      StatusCode::REQUEST_TIMEOUT
        | StatusCode::TOO_EARLY
        | StatusCode::TOO_MANY_REQUESTS
        | StatusCode::INTERNAL_SERVER_ERROR
        | StatusCode::BAD_GATEWAY
        | StatusCode::SERVICE_UNAVAILABLE
        | StatusCode::GATEWAY_TIMEOUT
    ),
    _ => false,
  }
}

/// `Retry-After` in seconds, when the failure preserved it.
fn retry_after(error: &Error) -> Option<Duration> {
  let value = error.non_success_headers()?.get(RETRY_AFTER)?;
  let seconds = value.to_str().ok()?.trim().parse::<u64>().ok()?;

  Some(Duration::from_secs(seconds))
}

/// Delay before retry number `attempt`, counted from zero.
///
/// A `Retry-After` at or below the cap wins; otherwise the delay doubles the
/// configured backoff per attempt and is capped.
fn retry_delay(
  policy: &Retries,
  attempt: u32,
  retry_after: Option<Duration>,
) -> Duration {
  let cap = Duration::from_millis(MAX_BACKOFF_MS);
  if let Some(delay) = retry_after
    && delay <= cap
  {
    return delay;
  }

  let factor = 1_u64.checked_shl(attempt).unwrap_or(u64::MAX);
  let delay = policy.backoff_ms().saturating_mul(factor);

  Duration::from_millis(delay.min(MAX_BACKOFF_MS))
}

/// Logs one retry without leaking the response body.
fn trace_retry(error: &Error, attempt: u32, delay: Duration) {
  let state = error.non_success_status().map_or_else(
    || "transport".to_owned(),
    |status| format!("status {status}"),
  );
  let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);

  tracing::warn!(
    attempt,
    state = %state,
    delay_ms,
    "retrying HTTP request"
  );
}

#[cfg(test)]
mod tests {
  use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
  };

  use rig_core::http_client::HeaderMap;
  use rstest::rstest;

  use super::*;
  use crate::agent::config::RetriesBuilder;

  fn policy(max_retries: u32) -> Retries {
    RetriesBuilder::default()
      .max_retries(max_retries)
      .backoff_ms(0)
      .build()
      .expect("no required fields")
  }

  fn status_error(status: StatusCode) -> Error {
    Error::non_success_with_details(status, HeaderMap::new(), String::new())
  }

  #[rstest]
  #[case::transport(Error::transient(std::io::Error::other("boom")), true)]
  #[case::request_timeout(status_error(StatusCode::REQUEST_TIMEOUT), true)]
  #[case::too_early(status_error(StatusCode::TOO_EARLY), true)]
  #[case::too_many_requests(status_error(StatusCode::TOO_MANY_REQUESTS), true)]
  #[case::internal_server_error(
    status_error(StatusCode::INTERNAL_SERVER_ERROR),
    true
  )]
  #[case::bad_gateway(status_error(StatusCode::BAD_GATEWAY), true)]
  #[case::service_unavailable(
    status_error(StatusCode::SERVICE_UNAVAILABLE),
    true
  )]
  #[case::gateway_timeout(status_error(StatusCode::GATEWAY_TIMEOUT), true)]
  #[case::bad_request(status_error(StatusCode::BAD_REQUEST), false)]
  #[case::unauthorized(status_error(StatusCode::UNAUTHORIZED), false)]
  #[case::not_found(status_error(StatusCode::NOT_FOUND), false)]
  #[case::conflict(status_error(StatusCode::CONFLICT), false)]
  fn only_transient_failures_are_retried(
    #[case] error: Error,
    #[case] retry: bool,
  ) {
    assert_eq!(should_retry(&error), retry);
  }

  #[rstest]
  #[case::first_retry(0, None, 500)]
  #[case::second_retry(1, None, 1_000)]
  #[case::third_retry(2, None, 2_000)]
  #[case::capped(63, None, 30_000)]
  #[case::retry_after_wins(0, Some(2), 2_000)]
  #[case::retry_after_above_cap_falls_back(0, Some(60), 500)]
  fn delay_is_exponential_and_capped(
    #[case] attempt: u32,
    #[case] retry_after_secs: Option<u64>,
    #[case] expected_ms: u64,
  ) {
    let policy = RetriesBuilder::default()
      .backoff_ms(500)
      .build()
      .expect("no required fields");
    let retry_after = retry_after_secs.map(Duration::from_secs);

    assert_eq!(
      retry_delay(&policy, attempt, retry_after),
      Duration::from_millis(expected_ms)
    );
  }

  /// Scripted transport that records every body it receives.
  #[derive(Debug, Clone)]
  struct FakeClient {
    replies: Arc<Mutex<VecDeque<Reply>>>,
    bodies: Arc<Mutex<Vec<Bytes>>>,
  }

  /// What the fake transport returns for one send.
  #[derive(Debug, Clone)]
  enum Reply {
    /// A successful, empty reply.
    Ok,
    /// A failure with the given status.
    Status(StatusCode),
    /// A transport failure without a response.
    Transport,
  }

  impl FakeClient {
    fn with(replies: impl IntoIterator<Item = Reply>) -> (Self, Self) {
      let client = Self {
        replies: Arc::new(Mutex::new(replies.into_iter().collect())),
        bodies: Arc::new(Mutex::new(Vec::new())),
      };

      (client.clone(), client)
    }

    fn bodies(&self) -> Vec<Bytes> {
      self
        .bodies
        .lock()
        .expect("the lock is not poisoned")
        .clone()
    }

    fn sends(&self) -> usize {
      self.bodies.lock().expect("the lock is not poisoned").len()
    }

    fn next(&self) -> Reply {
      self
        .replies
        .lock()
        .expect("the lock is not poisoned")
        .pop_front()
        .expect("the script has a reply per send")
    }
  }

  impl HttpClientExt for FakeClient {
    fn send(
      &self,
      req: Request<Bytes>,
    ) -> impl Future<Output = HttpResult<Response<LazyBody>>>
    + WasmCompatSend
    + 'static {
      let client = self.clone();
      let (_, body) = req.into_parts();

      async move {
        client
          .bodies
          .lock()
          .expect("the lock is not poisoned")
          .push(body);

        match client.next() {
          Reply::Ok => {
            let body: LazyBody = Box::pin(async { Ok(Bytes::new()) });
            Ok(Response::new(body))
          }
          Reply::Status(status) => Err(status_error(status)),
          Reply::Transport => {
            Err(Error::transient(std::io::Error::other("boom")))
          }
        }
      }
    }

    #[expect(
      clippy::manual_async_fn,
      reason = "the trait needs a 'static future and an `async fn` would \
                borrow `&self`"
    )]
    fn send_multipart(
      &self,
      _req: Request<MultipartForm>,
    ) -> impl Future<Output = HttpResult<Response<LazyBody>>>
    + WasmCompatSend
    + 'static {
      async move { unreachable!("multipart is not used by the tests") }
    }

    #[expect(
      clippy::manual_async_fn,
      reason = "the test never streams; a 'static future keeps the impl \
                uniform with `send`"
    )]
    fn send_streaming(
      &self,
      _req: Request<Bytes>,
    ) -> impl Future<Output = HttpResult<StreamingResponse>> + WasmCompatSend
    {
      async move { unreachable!("streaming is not used by the tests") }
    }
  }

  #[expect(
    clippy::result_large_err,
    reason = "the helper mirrors the transport signature under test"
  )]
  fn send(client: &RetryingClient<FakeClient>) -> HttpResult<Bytes> {
    let request = Request::get("https://example.com/v1/chat")
      .body(Bytes::new())
      .expect("the request builds");
    let response = futures::executor::block_on(client.send(request))?;

    futures::executor::block_on(response.into_body())
  }

  #[test]
  fn transient_failures_are_retried_until_success() {
    let (inner, fake) = FakeClient::with([
      Reply::Status(StatusCode::SERVICE_UNAVAILABLE),
      Reply::Status(StatusCode::SERVICE_UNAVAILABLE),
      Reply::Ok,
    ]);
    let client = RetryingClient::new(inner, policy(3));

    assert!(send(&client).is_ok());

    assert_eq!(fake.sends(), 3);
  }

  #[test]
  fn a_permanent_failure_is_sent_once() {
    let (inner, fake) =
      FakeClient::with([Reply::Status(StatusCode::BAD_REQUEST)]);
    let client = RetryingClient::new(inner, policy(3));

    assert!(send(&client).is_err());

    assert_eq!(fake.sends(), 1);
  }

  #[test]
  fn a_zero_budget_disables_retries() {
    let (inner, fake) =
      FakeClient::with([Reply::Status(StatusCode::SERVICE_UNAVAILABLE)]);
    let client = RetryingClient::new(inner, policy(0));

    assert!(send(&client).is_err());

    assert_eq!(fake.sends(), 1);
  }

  #[test]
  fn exhausted_retries_surface_the_last_failure() {
    let (inner, fake) = FakeClient::with([
      Reply::Transport,
      Reply::Status(StatusCode::BAD_GATEWAY),
    ]);
    let client = RetryingClient::new(inner, policy(1));

    assert!(send(&client).is_err());

    assert_eq!(fake.sends(), 2);
  }

  #[test]
  fn every_attempt_sends_the_same_body() {
    let (inner, fake) = FakeClient::with([
      Reply::Status(StatusCode::SERVICE_UNAVAILABLE),
      Reply::Ok,
    ]);
    let client = RetryingClient::new(inner, policy(2));
    let request = Request::post("https://example.com/v1/chat")
      .body(Bytes::from_static(b"the-body"))
      .expect("the request builds");

    futures::executor::block_on(client.send(request))
      .expect("the transport eventually succeeds");

    assert_eq!(
      fake.bodies(),
      vec![
        Bytes::from_static(b"the-body"),
        Bytes::from_static(b"the-body")
      ]
    );
  }
}
