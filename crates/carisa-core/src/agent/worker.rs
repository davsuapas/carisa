//! Temporal workers bound to one agent platform and its task queue.
//!
//! A [`Worker`] registers the workflows and activities for exactly one
//! [`AgentPlatform`]. A [`WorkerSet`] runs workers for distinct queues
//! together and shuts down the remaining workers if one fails.
//!
//! # Behavior
//!
//! ## Worker
//!
//! A worker is built from exactly one [`AgentPlatform`] and polls that
//! platform's task queue. Calling [`WorkerBuilder::platform`] more than once
//! fails the build with [`WorkerError::MultiplePlatforms`], and omitting it
//! fails with [`WorkerError::MissingPlatform`]. [`Worker::run`] consumes the
//! worker because Temporal registrations and lifecycle belong to one run.
//!
//! ## Worker set
//!
//! [`WorkerSetBuilder`] requires at least one worker and rejects two workers
//! polling the same task queue. During [`WorkerSet::run`], shutdown is
//! signalled to every remaining worker and the first worker error is
//! returned after all workers have shut down.
//!
//! # Limits
//!
//! The queue-uniqueness check covers only the workers in the set. It does
//! not compare agent IDs or platform identity, and it cannot detect workers
//! started by another process; separate deployments must coordinate their
//! task queue names themselves.

use std::{collections::HashSet, fmt};

use futures::{StreamExt, stream::FuturesUnordered};
use temporalio_client::Client;
use temporalio_sdk::{
  Runtime, Worker as TemporalWorker, WorkerCreateError, WorkerOptions,
  WorkerRunError,
};
use thiserror::Error;
use tokio::sync::watch;

use super::{error::WorkflowError, platform::AgentPlatform};

/// Errors raised while building or running a Temporal worker.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum WorkerError {
  /// The worker builder did not receive a platform.
  #[error("a platform is required to build a worker")]
  MissingPlatform,
  /// The worker builder received more than one platform.
  #[error("a worker can be built from exactly one platform")]
  MultiplePlatforms,
  /// The worker set does not contain any workers.
  #[error("a worker set must contain at least one worker")]
  EmptySet,
  /// More than one worker in the set would poll the same task queue.
  #[error("task queue `{task_queue}` is configured more than once")]
  DuplicateTaskQueue {
    /// The duplicated Temporal task queue.
    task_queue: String,
  },
  /// Building the platform's workflow or activity registrations failed.
  #[error(transparent)]
  Workflow(#[from] WorkflowError),
  /// Temporal could not create the worker.
  #[error("failed to create Temporal worker: {0}")]
  Create(#[source] WorkerCreateError),
  /// Temporal reported a worker execution failure.
  #[error("Temporal worker failed: {0}")]
  Run(#[source] WorkerRunError),
  /// A worker stopped before the set received a shutdown request.
  #[error("Temporal worker stopped before shutdown was requested")]
  UnexpectedExit,
}

/// Builder for a worker bound to one platform.
#[derive(Default)]
pub struct WorkerBuilder<'a> {
  platform: Option<&'a AgentPlatform>,
  multiple_platforms: bool,
}

impl fmt::Debug for WorkerBuilder<'_> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("WorkerBuilder")
      .field("platform", &self.platform.is_some())
      .finish()
  }
}

impl<'a> WorkerBuilder<'a> {
  /// Selects the platform whose agents this worker will execute.
  ///
  /// Calling this more than once makes [`Self::build`] return
  /// [`WorkerError::MultiplePlatforms`].
  #[must_use]
  pub const fn platform(mut self, platform: &'a AgentPlatform) -> Self {
    if self.platform.is_some() {
      self.multiple_platforms = true;
    } else {
      self.platform = Some(platform);
    }
    self
  }

  /// Builds the worker's Temporal workflow and activity registrations.
  ///
  /// # Errors
  ///
  /// Returns [`WorkerError::MissingPlatform`] when no platform was supplied,
  /// [`WorkerError::MultiplePlatforms`] when more than one was supplied, or
  /// [`WorkerError::Workflow`] when registration cannot be built.
  pub fn build(self) -> Result<Worker, WorkerError> {
    if self.multiple_platforms {
      return Err(WorkerError::MultiplePlatforms);
    }

    let platform = self.platform.ok_or(WorkerError::MissingPlatform)?;
    let options = platform.worker_options()?;
    let task_queue = options.task_queue.clone();

    Ok(Worker {
      task_queue,
      options,
    })
  }
}

/// Temporal worker configuration and registrations for one platform.
#[must_use]
pub struct Worker {
  task_queue: String,
  options: WorkerOptions,
}

impl fmt::Debug for Worker {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Worker")
      .field("task_queue", &self.task_queue)
      .finish_non_exhaustive()
  }
}

impl Worker {
  /// Starts a builder for a worker bound to one platform.
  #[must_use]
  pub fn builder<'a>() -> WorkerBuilder<'a> {
    WorkerBuilder::default()
  }

  /// Returns the task queue this worker will poll.
  #[must_use]
  pub fn task_queue(&self) -> &str {
    &self.task_queue
  }

  /// Runs the worker until `shutdown` completes.
  ///
  /// This consumes the worker because Temporal registrations and lifecycle
  /// belong to one run. For several queues, use [`WorkerSet`].
  ///
  /// # Errors
  ///
  /// Returns [`WorkerError::Create`] if the SDK cannot create the worker and
  /// [`WorkerError::Run`] if polling or shutdown fails.
  #[expect(
    clippy::future_not_send,
    reason = "the Temporal SDK worker future is not Send"
  )]
  pub async fn run(
    self,
    runtime: &Runtime,
    client: Client,
    shutdown: impl Future<Output = ()>,
  ) -> Result<(), WorkerError> {
    let worker = TemporalWorker::new(runtime, client, self.options)
      .map_err(WorkerError::Create)?;
    worker.run_until(shutdown).await.map_err(WorkerError::Run)
  }
}

/// Builder for workers belonging to platforms with distinct task queues.
///
/// Build each [`Worker`] from exactly one [`AgentPlatform`] using
/// [`WorkerBuilder::platform`], then add those workers here. Build platforms
/// with [`AgentPlatformBuilder::build`](super::AgentPlatformBuilder::build)
/// to validate their providers, models, and agents. Building a worker creates
/// its workflow and activity registrations and validates the runtime settings
/// needed by the worker.
///
/// This builder checks the resulting worker set: it must contain at least one
/// worker, and no two workers may poll the same task queue. Since a platform's
/// queue is the routing identity used by both its client and worker, this
/// rejects two platforms configured to use one queue, where either worker
/// could receive work requiring the other's activity dependencies.
///
/// The check is limited to this set. It does not compare agent IDs or platform
/// identity, and it cannot detect workers started by another process; separate
/// deployments must coordinate their task queue names themselves.
#[derive(Debug, Default)]
pub struct WorkerSetBuilder {
  workers: Vec<Worker>,
}

impl WorkerSetBuilder {
  /// Adds a worker to the set.
  #[must_use]
  pub fn worker(mut self, worker: Worker) -> Self {
    self.workers.push(worker);
    self
  }

  /// Adds several workers to the set.
  #[must_use]
  pub fn workers(mut self, workers: impl IntoIterator<Item = Worker>) -> Self {
    self.workers.extend(workers);
    self
  }

  /// Builds the set after checking that it is nonempty and every task queue is
  /// unique.
  ///
  /// # Errors
  ///
  /// Returns [`WorkerError::EmptySet`] when no workers were added and
  /// [`WorkerError::DuplicateTaskQueue`] when workers share a queue.
  pub fn build(self) -> Result<WorkerSet, WorkerError> {
    if self.workers.is_empty() {
      return Err(WorkerError::EmptySet);
    }

    let mut task_queues = HashSet::with_capacity(self.workers.len());
    for worker in &self.workers {
      if !task_queues.insert(worker.task_queue.as_str()) {
        return Err(WorkerError::DuplicateTaskQueue {
          task_queue: worker.task_queue.clone(),
        });
      }
    }

    Ok(WorkerSet {
      workers: self.workers,
    })
  }
}

/// A group of workers that poll distinct Temporal task queues.
#[must_use]
#[derive(Debug)]
pub struct WorkerSet {
  workers: Vec<Worker>,
}

impl WorkerSet {
  /// Starts a builder for a set of workers.
  #[must_use]
  pub fn builder() -> WorkerSetBuilder {
    WorkerSetBuilder::default()
  }

  /// Runs every worker until `shutdown` completes or one worker fails.
  ///
  /// When shutdown is requested or a worker exits, the set signals every
  /// remaining worker and waits for their graceful shutdown. Queue uniqueness
  /// is checked within this set; separate processes must coordinate queue
  /// names through their deployment configuration.
  ///
  /// # Errors
  ///
  /// Returns the first worker error after all workers have been shut down.
  #[expect(
    clippy::future_not_send,
    reason = "the Temporal SDK worker futures are not Send"
  )]
  pub async fn run(
    self,
    runtime: &Runtime,
    client: Client,
    shutdown: impl Future<Output = ()>,
  ) -> Result<(), WorkerError> {
    let (shutdown_tx, _) = watch::channel(false);
    let mut running = FuturesUnordered::new();

    for worker in self.workers {
      let client = client.clone();
      let mut shutdown_rx = shutdown_tx.subscribe();
      running.push(async move {
        worker
          .run(runtime, client, async move {
            while !*shutdown_rx.borrow() {
              if shutdown_rx.changed().await.is_err() {
                break;
              }
            }
          })
          .await
      });
    }

    tokio::pin!(shutdown);
    let first_result = tokio::select! {
      () = &mut shutdown => None,
      result = running.next() => Some(result),
    };

    let mut first_error = match first_result {
      None => None,
      Some(Some(Ok(()))) => Some(WorkerError::UnexpectedExit),
      Some(Some(Err(error))) => Some(error),
      Some(None) => return Ok(()),
    };

    shutdown_tx.send_replace(true);
    while let Some(result) = running.next().await {
      if let Err(error) = result
        && first_error.is_none()
      {
        first_error = Some(error);
      }
    }

    first_error.map_or(Ok(()), Err)
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use crate::{
    AgentBuilder,
    agent::{
      AgentPlatform, AgentPlatformBuilder, AgentRuntimeConfigBuilder, Model,
      Provider, ProviderId, Secret, WorkerConfigBuilder,
    },
    memory::session::inmemory::InMemoryLogStorage,
  };

  use super::{Worker, WorkerError, WorkerSet};

  fn platform(task_queue: &str, max_cached_workflows: usize) -> AgentPlatform {
    let runtime = AgentRuntimeConfigBuilder::default()
      .worker(
        WorkerConfigBuilder::default()
          .task_queue(task_queue.to_owned())
          .max_cached_workflows(max_cached_workflows)
          .build()
          .expect("worker config builds"),
      )
      .build()
      .expect("runtime config builds");
    let agent = AgentBuilder::default()
      .id("assistant".to_owned())
      .instructions("Test agent".to_owned())
      .model("gpt-4o")
      .build()
      .expect("agent builds");

    AgentPlatformBuilder::new(Arc::new(InMemoryLogStorage::new()))
      .providers([Provider::new(
        "openai",
        ProviderId::resolve("openai").expect("provider is registered"),
        Some(Secret::Literal("test-key".to_owned())),
      )])
      .models([Model::new("gpt-4o", "openai")])
      .runtime_config(runtime)
      .agent(agent)
      .build()
      .expect("platform builds")
  }

  fn worker(task_queue: &str) -> Worker {
    Worker::builder()
      .platform(&platform(task_queue, 11))
      .build()
      .expect("worker builds")
  }

  #[test]
  fn worker_requires_a_platform() {
    assert!(matches!(
      Worker::builder().build(),
      Err(WorkerError::MissingPlatform)
    ));
  }

  #[test]
  fn worker_rejects_multiple_platforms() {
    let first = platform("orders", 11);
    let second = platform("payments", 11);

    assert!(matches!(
      Worker::builder().platform(&first).platform(&second).build(),
      Err(WorkerError::MultiplePlatforms)
    ));
  }

  #[test]
  fn worker_uses_the_platform_queue_and_cache_limit() {
    let platform = platform("orders", 11);
    let worker = Worker::builder()
      .platform(&platform)
      .build()
      .expect("worker builds");

    assert_eq!(worker.task_queue(), "orders");
    assert_eq!(worker.options.max_cached_workflows, 11);
  }

  #[test]
  fn worker_set_accepts_distinct_queues() {
    let set = WorkerSet::builder()
      .worker(worker("orders"))
      .worker(worker("payments"))
      .build();

    assert!(set.is_ok());
  }

  #[test]
  fn worker_set_rejects_duplicate_queues() {
    let result = WorkerSet::builder()
      .worker(worker("orders"))
      .worker(worker("orders"))
      .build();

    assert!(matches!(
      result,
      Err(WorkerError::DuplicateTaskQueue { task_queue })
        if task_queue == "orders"
    ));
  }

  #[test]
  fn worker_set_rejects_empty_sets() {
    assert!(matches!(
      WorkerSet::builder().build(),
      Err(WorkerError::EmptySet)
    ));
  }
}
