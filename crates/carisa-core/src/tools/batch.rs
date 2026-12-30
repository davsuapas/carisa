//! Pure batch planner and per-call execution states.
//!
//! Every model turn that requests tools is a batch of one or more calls. The
//! arguments of every call in a batch are fixed when the batch starts: no call
//! consumes the result of another, and those results become available only to
//! the next completion turn.
//!
//! # Behavior
//!
//! ## Planning
//!
//! This module is deterministic and side-effect free. It receives calls in
//! their original message order together with the already-known existence,
//! validity, enablement, kind, and concurrency class, and returns ordered
//! execution blocks plus per-call states without reading storage or scheduling
//! anything:
//!
//! - unknown, disabled, invalid, or unclassifiable calls become immediate
//!   precheck errors and never split a surrounding parallel group;
//! - contiguous concurrency-safe activity calls form one parallel block;
//! - every unsafe activity tool and every workflow tool is an individual
//!   sequential barrier;
//! - a non-successful barrier result applies the effective failure policy
//!   purely: with `stop`, all later calls become `omitted`; with `continue`
//!   they remain planned. Parallel block failures never activate the policy.
//!
//! Enablement comes from the immutable run snapshot, so platform skills with
//! `always_load` enable their tools from the start and the remaining skills do
//! not until skill loading exists. The planner does not evaluate concurrency
//! classifiers or touch tool arguments; the worker derives the class before
//! this module sees the call.
//!
//! Precheck errors are attached to the surrounding parallel block instead of
//! splitting it; they never execute a tool and are finalized as brief errors.
//!
//! ## Plan as derived workflow state
//!
//! A [`BatchPlan`] is a pure derived value built by the workflow from the
//! snapshot, the LLM call summaries, and the classification output. While the
//! workflow executes the batch it keeps the plan in its transient in-memory
//! state so per-call states and policy effects survive between actions and
//! activity awaits. The plan is never serialized as a durable state record and
//! contains no arguments, results, text, or reasoning. A replay reconstructs
//! the same plan from the same recorded inputs and activity results; see
//! `crate::agent::machine` for the state lifetimes.
//!
//! # How it works
//!
//! ## Block order
//!
//! ```text
//! [safe A, safe B, unsafe C, workflow D, safe E]
//!   -> Parallel[A, B] | Barrier[C] | Barrier[D] | Parallel[E]
//! ```
//!
//! ## Failure policy ownership
//!
//! The user configures [`ToolFailurePolicy`] on the platform or on an agent;
//! an agent value replaces the platform value completely, and `continue` is
//! the default when neither sets one. The catalog resolves that value once per
//! agent into the run snapshot. This module receives the frozen policy in
//! [`BatchPlan::new`] and applies it purely in [`BatchPlan::complete_block`]:
//! only a non-successful barrier activates it. With `stop`, later calls become
//! `omitted`; with `continue`, they stay planned. Parallel failures and
//! precheck errors never activate it.

#![expect(
  clippy::redundant_pub_crate,
  reason = "the batch module stays private and its items are never re-exported"
)]

use super::metadata::{Concurrency, ToolKind};
use super::policy::ToolFailurePolicy;
use super::store::ToolResultStatus;

/// Reason a call cannot be executed before any tool activity runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BatchPrecheck {
  /// No tool with that canonical name exists in the run snapshot.
  UnknownTool,
  /// The tool exists in the snapshot but is disabled for the run.
  Disabled,
  /// The model arguments failed schema validation or could not be decoded.
  InvalidArguments,
  /// The worker could not decide a dynamic concurrency class.
  ClassificationFailed,
}

/// Execution shape of one ready call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallClass {
  /// Concurrency-safe activity call that may share a parallel block.
  ParallelActivity,
  /// Unsafe activity call that forms its own sequential barrier.
  BarrierActivity,
  /// Workflow tool that always forms its own sequential barrier.
  BarrierWorkflow,
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "the barrier helper is public to the private batch API and used \
              by future planner diagnostics"
  )
)]
impl CallClass {
  /// Returns whether this call is an individual barrier.
  pub(crate) const fn is_barrier(self) -> bool {
    matches!(self, Self::BarrierActivity | Self::BarrierWorkflow)
  }
}

/// One call in the original message order before planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BatchCall {
  call_id: String,
  name: String,
  valid: bool,
  exists: bool,
  enabled: bool,
  kind: Option<ToolKind>,
  concurrency: Option<Concurrency>,
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "batch-call accessors are consumed by workflow runtime and tests"
  )
)]
#[cfg_attr(
  test,
  expect(
    dead_code,
    reason = "test builds do not exercise every batch accessor"
  )
)]
impl BatchCall {
  /// Builds the planner input of one call from frozen snapshot facts and the
  /// worker classification result.
  pub(crate) fn new(
    call_id: impl Into<String>,
    name: impl Into<String>,
    valid: bool,
    exists: bool,
    enabled: bool,
    kind: Option<ToolKind>,
    concurrency: Option<Concurrency>,
  ) -> Self {
    Self {
      call_id: call_id.into(),
      name: name.into(),
      valid,
      exists,
      enabled,
      kind,
      concurrency,
    }
  }

  /// Returns the provider call identifier.
  pub(crate) fn call_id(&self) -> &str {
    &self.call_id
  }

  /// Returns the canonical tool name requested by the model.
  pub(crate) fn name(&self) -> &str {
    &self.name
  }

  /// Returns whether the arguments satisfied the announced schema.
  pub(crate) const fn valid(&self) -> bool {
    self.valid
  }

  /// Returns whether the run snapshot contains this tool.
  pub(crate) const fn exists(&self) -> bool {
    self.exists
  }

  /// Returns whether the tool is enabled for the run.
  pub(crate) const fn enabled(&self) -> bool {
    self.enabled
  }

  /// Returns the tool kind when the tool exists.
  pub(crate) const fn kind(&self) -> Option<ToolKind> {
    self.kind
  }

  /// Returns the resolved concurrency class of an activity tool.
  ///
  /// `None` for an activity tool means its worker classifier did not
  /// produce a class.
  pub(crate) const fn concurrency(&self) -> Option<Concurrency> {
    self.concurrency
  }

  /// Resolves the precheck state and execution class of this call.
  ///
  /// Existence, enablement, and validity are checked in that order so the
  /// model receives the most fundamental recoverable error first.
  const fn classify(&self) -> Result<CallClass, BatchPrecheck> {
    if !self.exists {
      return Err(BatchPrecheck::UnknownTool);
    }
    if !self.enabled {
      return Err(BatchPrecheck::Disabled);
    }
    if !self.valid {
      return Err(BatchPrecheck::InvalidArguments);
    }

    match self.kind {
      None => Err(BatchPrecheck::UnknownTool),
      Some(ToolKind::Workflow) => Ok(CallClass::BarrierWorkflow),
      Some(ToolKind::Activity) => match self.concurrency {
        Some(Concurrency::Safe) => Ok(CallClass::ParallelActivity),
        Some(Concurrency::Unsafe) => Ok(CallClass::BarrierActivity),
        None => Err(BatchPrecheck::ClassificationFailed),
      },
    }
  }
}

/// State of one call while the pure planner progresses through its blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallPlanState {
  /// Ready to execute with the given class.
  Ready(CallClass),
  /// A precheck rejected the call; finalization must store a brief error.
  PrecheckFailed(BatchPrecheck),
  /// The effective failure policy stopped before this call executed.
  Omitted,
  /// The call block finished with a stored terminal result.
  Completed(ToolResultStatus),
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "plan-state accessors support runtime and test diagnostics"
  )
)]
#[cfg_attr(
  test,
  expect(
    dead_code,
    reason = "test builds do not exercise every plan accessor"
  )
)]
impl CallPlanState {
  /// Returns whether the call is still ready to execute.
  pub(crate) const fn is_ready(self) -> bool {
    matches!(self, Self::Ready(_))
  }

  /// Returns whether the call already requires no further execution.
  pub(crate) const fn is_terminal(self) -> bool {
    matches!(
      self,
      Self::PrecheckFailed(_) | Self::Omitted | Self::Completed(_)
    )
  }
}

/// Execution shape of one planned block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BatchBlockKind {
  /// Calls execute together with deterministic workflow concurrency.
  Parallel,
  /// One call executes alone after every previous block completed.
  Barrier,
}

/// One ordered block of call indices into the original batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BatchBlock {
  kind: BatchBlockKind,
  calls: Vec<usize>,
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "block accessors support runtime diagnostics and tests"
  )
)]
#[cfg_attr(
  test,
  expect(
    dead_code,
    reason = "test builds do not exercise every block accessor"
  )
)]
impl BatchBlock {
  /// Returns the block execution shape.
  pub(crate) const fn kind(&self) -> BatchBlockKind {
    self.kind
  }

  /// Returns original call indices in message order.
  pub(crate) fn calls(&self) -> &[usize] {
    &self.calls
  }

  /// Returns the only call of a barrier block, when applicable.
  pub(crate) fn barrier_call(&self) -> Option<usize> {
    match self.kind {
      BatchBlockKind::Barrier => self.calls.first().copied(),
      BatchBlockKind::Parallel => None,
    }
  }
}

/// Terminal outcome of one call after its block executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BatchCallResult {
  call_index: usize,
  status: ToolResultStatus,
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "result accessors are consumed by workflow runtime and tests"
  )
)]
impl BatchCallResult {
  /// Builds a result for the original call index.
  pub(crate) const fn new(call_index: usize, status: ToolResultStatus) -> Self {
    Self { call_index, status }
  }

  /// Returns the original call index.
  pub(crate) const fn call_index(self) -> usize {
    self.call_index
  }

  /// Returns the stored terminal status.
  pub(crate) const fn status(self) -> ToolResultStatus {
    self.status
  }
}

/// Pure plan for one model message batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BatchPlan {
  calls: Vec<BatchCall>,
  states: Vec<CallPlanState>,
  blocks: Vec<BatchBlock>,
  policy: ToolFailurePolicy,
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "plan accessors are consumed by runtime diagnostics and tests"
  )
)]
impl BatchPlan {
  /// Plans ordered blocks and initial states from calls in message order.
  pub(crate) fn new(calls: Vec<BatchCall>, policy: ToolFailurePolicy) -> Self {
    let mut states = Vec::with_capacity(calls.len());
    let mut blocks = Vec::new();
    let mut parallel = Vec::new();

    for (index, call) in calls.iter().enumerate() {
      match call.classify() {
        Ok(CallClass::ParallelActivity) => {
          states.push(CallPlanState::Ready(CallClass::ParallelActivity));
          parallel.push(index);
        }
        Err(reason) => {
          states.push(CallPlanState::PrecheckFailed(reason));
          parallel.push(index);
        }
        Ok(
          class @ (CallClass::BarrierActivity | CallClass::BarrierWorkflow),
        ) => {
          flush_parallel(&mut blocks, &mut parallel);
          states.push(CallPlanState::Ready(class));
          blocks.push(BatchBlock {
            kind: BatchBlockKind::Barrier,
            calls: vec![index],
          });
        }
      }
    }
    flush_parallel(&mut blocks, &mut parallel);

    Self {
      calls,
      states,
      blocks,
      policy,
    }
  }

  /// Returns the planned calls in original message order.
  pub(crate) fn calls(&self) -> &[BatchCall] {
    &self.calls
  }

  /// Returns per-call states aligned with the original call order.
  pub(crate) fn states(&self) -> &[CallPlanState] {
    &self.states
  }

  /// Returns the planned blocks in deterministic execution order.
  pub(crate) fn blocks(&self) -> &[BatchBlock] {
    &self.blocks
  }

  /// Returns the effective barrier failure policy frozen for the run.
  pub(crate) const fn policy(&self) -> ToolFailurePolicy {
    self.policy
  }

  /// Returns the call at an original index.
  pub(crate) fn call(&self, index: usize) -> Option<&BatchCall> {
    self.calls.get(index)
  }

  /// Returns the state at an original call index.
  pub(crate) fn state(&self, index: usize) -> Option<CallPlanState> {
    self.states.get(index).copied()
  }

  /// Returns the block at an execution position.
  pub(crate) fn block(&self, index: usize) -> Option<&BatchBlock> {
    self.blocks.get(index)
  }

  /// Records the terminal results of one completed block.
  ///
  /// Results are matched by original call index regardless of the order in
  /// which they were supplied or the futures finished. When the completed
  /// block is a barrier and its result is not successful, `stop` marks every
  /// later non-completed call as `omitted`. The returned indices are exactly
  /// the calls that changed to `omitted`.
  pub(crate) fn complete_block(
    &mut self,
    block_index: usize,
    results: &[BatchCallResult],
  ) -> Vec<usize> {
    let Self { states, blocks, .. } = self;
    let Some(block) = blocks.get(block_index) else {
      return Vec::new();
    };

    let mut barrier_status = None;
    for &call_index in &block.calls {
      if let Some(result) = results
        .iter()
        .find(|result| result.call_index == call_index)
      {
        if let Some(state) = states.get_mut(call_index) {
          *state = if result.status == ToolResultStatus::Omitted {
            CallPlanState::Omitted
          } else {
            CallPlanState::Completed(result.status)
          };
        }
        if block.kind == BatchBlockKind::Barrier {
          barrier_status = Some(result.status);
        }
      }
    }

    let failed_barrier = block.kind == BatchBlockKind::Barrier
      && barrier_status.is_some_and(ToolResultStatus::is_error);
    if !failed_barrier || self.policy != ToolFailurePolicy::Stop {
      return Vec::new();
    }

    let barrier_index = block.calls.first().copied().unwrap_or(0);
    let mut newly_omitted = Vec::new();
    let after_barrier = barrier_index.saturating_add(1);
    for (index, state) in states.iter_mut().enumerate().skip(after_barrier) {
      if !matches!(*state, CallPlanState::Completed(_) | CallPlanState::Omitted)
      {
        *state = CallPlanState::Omitted;
        newly_omitted.push(index);
      }
    }
    newly_omitted
  }
}

fn flush_parallel(blocks: &mut Vec<BatchBlock>, parallel: &mut Vec<usize>) {
  if parallel.is_empty() {
    return;
  }
  blocks.push(BatchBlock {
    kind: BatchBlockKind::Parallel,
    calls: std::mem::take(parallel),
  });
}

#[cfg(test)]
mod tests {
  use rstest::rstest;

  use super::*;

  fn call(
    index: usize,
    class: Option<Concurrency>,
    kind: ToolKind,
  ) -> BatchCall {
    BatchCall::new(
      format!("call-{index}"),
      format!("tool-{index}"),
      true,
      true,
      true,
      Some(kind),
      class,
    )
  }

  fn activity(concurrency: Concurrency) -> BatchCall {
    BatchCall::new(
      "call",
      "activity",
      true,
      true,
      true,
      Some(ToolKind::Activity),
      Some(concurrency),
    )
  }

  fn workflow() -> BatchCall {
    BatchCall::new(
      "call",
      "workflow",
      true,
      true,
      true,
      Some(ToolKind::Workflow),
      Some(Concurrency::Unsafe),
    )
  }

  fn precheck(valid: bool, exists: bool, enabled: bool) -> BatchCall {
    BatchCall::new(
      "call",
      "tool",
      valid,
      exists,
      enabled,
      Some(ToolKind::Activity),
      Some(Concurrency::Safe),
    )
  }

  type BlockShape = (BatchBlockKind, Vec<usize>);

  #[rstest]
  #[case::all_parallel(
    vec![
      CallClass::ParallelActivity,
      CallClass::ParallelActivity
    ],
    vec![(BatchBlockKind::Parallel, vec![0, 1])]
  )]
  #[case::barrier_in_the_middle(
    vec![
      CallClass::ParallelActivity,
      CallClass::ParallelActivity,
      CallClass::BarrierActivity,
      CallClass::ParallelActivity
    ],
    vec![
      (BatchBlockKind::Parallel, vec![0, 1]),
      (BatchBlockKind::Barrier, vec![2]),
      (BatchBlockKind::Parallel, vec![3])
    ]
  )]
  #[case::barrier_at_the_start(
    vec![
      CallClass::BarrierWorkflow,
      CallClass::ParallelActivity,
      CallClass::ParallelActivity
    ],
    vec![
      (BatchBlockKind::Barrier, vec![0]),
      (BatchBlockKind::Parallel, vec![1, 2])
    ]
  )]
  #[case::barrier_at_the_end(
    vec![
      CallClass::ParallelActivity,
      CallClass::BarrierActivity
    ],
    vec![
      (BatchBlockKind::Parallel, vec![0]),
      (BatchBlockKind::Barrier, vec![1])
    ]
  )]
  #[case::workflow_is_always_a_barrier(
    vec![
      CallClass::BarrierActivity,
      CallClass::BarrierWorkflow,
      CallClass::BarrierActivity
    ],
    vec![
      (BatchBlockKind::Barrier, vec![0]),
      (BatchBlockKind::Barrier, vec![1]),
      (BatchBlockKind::Barrier, vec![2])
    ]
  )]
  fn planner_groups_contiguous_safe_calls_and_keeps_order(
    #[case] classes: Vec<CallClass>,
    #[case] expected: Vec<BlockShape>,
  ) {
    let calls = classes
      .into_iter()
      .enumerate()
      .map(|(index, class)| match class {
        CallClass::ParallelActivity => {
          call(index, Some(Concurrency::Safe), ToolKind::Activity)
        }
        CallClass::BarrierActivity => {
          call(index, Some(Concurrency::Unsafe), ToolKind::Activity)
        }
        CallClass::BarrierWorkflow => {
          call(index, Some(Concurrency::Unsafe), ToolKind::Workflow)
        }
      })
      .collect();

    let plan = BatchPlan::new(calls, ToolFailurePolicy::Continue);
    let actual: Vec<BlockShape> = plan
      .blocks()
      .iter()
      .map(|block| (block.kind(), block.calls().to_vec()))
      .collect();

    assert_eq!(actual, expected);
    assert!(
      plan
        .states()
        .iter()
        .all(|state| matches!(state, CallPlanState::Ready(_)))
    );
  }

  #[rstest]
  #[case(false, true, true, BatchPrecheck::UnknownTool)]
  #[case(true, false, true, BatchPrecheck::Disabled)]
  #[case(true, true, false, BatchPrecheck::InvalidArguments)]
  fn precheck_reports_the_first_fundamental_failure(
    #[case] exists: bool,
    #[case] enabled: bool,
    #[case] valid: bool,
    #[case] expected: BatchPrecheck,
  ) {
    let plan = BatchPlan::new(
      vec![precheck(valid, exists, enabled)],
      ToolFailurePolicy::Continue,
    );

    assert_eq!(plan.state(0), Some(CallPlanState::PrecheckFailed(expected)));
    assert_eq!(
      plan.blocks(),
      [BatchBlock {
        kind: BatchBlockKind::Parallel,
        calls: vec![0],
      }]
    );
  }

  #[test]
  fn precheck_checks_existence_then_enablement_then_validity() {
    let all_invalid = BatchCall::new(
      "call",
      "tool",
      false,
      false,
      false,
      Some(ToolKind::Activity),
      Some(Concurrency::Safe),
    );
    let disabled_and_invalid = BatchCall::new(
      "call",
      "tool",
      false,
      true,
      false,
      Some(ToolKind::Activity),
      Some(Concurrency::Safe),
    );

    let plan = BatchPlan::new(
      vec![all_invalid, disabled_and_invalid],
      ToolFailurePolicy::Continue,
    );

    assert_eq!(
      plan.state(0),
      Some(CallPlanState::PrecheckFailed(BatchPrecheck::UnknownTool))
    );
    assert_eq!(
      plan.state(1),
      Some(CallPlanState::PrecheckFailed(BatchPrecheck::Disabled))
    );
  }

  #[test]
  fn missing_activity_class_is_a_classification_precheck_error() {
    let unclassified = BatchCall::new(
      "call",
      "tool",
      true,
      true,
      true,
      Some(ToolKind::Activity),
      None,
    );

    let plan = BatchPlan::new(vec![unclassified], ToolFailurePolicy::Continue);

    assert_eq!(
      plan.state(0),
      Some(CallPlanState::PrecheckFailed(
        BatchPrecheck::ClassificationFailed
      ))
    );
  }

  #[test]
  fn precheck_error_does_not_split_the_surrounding_parallel_group() {
    let calls = vec![
      call(0, Some(Concurrency::Safe), ToolKind::Activity),
      precheck(false, true, true),
      call(2, Some(Concurrency::Safe), ToolKind::Activity),
    ];

    let plan = BatchPlan::new(calls, ToolFailurePolicy::Continue);

    assert_eq!(plan.blocks().len(), 1);
    let block = plan.blocks().first().expect("one parallel block");
    assert_eq!(block.kind(), BatchBlockKind::Parallel);
    assert_eq!(block.calls(), [0, 1, 2]);
    assert_eq!(
      plan.state(1),
      Some(CallPlanState::PrecheckFailed(
        BatchPrecheck::InvalidArguments
      ))
    );
  }

  #[test]
  fn disabled_barrier_tool_is_an_immediate_error_not_a_barrier() {
    let disabled = BatchCall::new(
      "call",
      "unsafe",
      true,
      true,
      false,
      Some(ToolKind::Activity),
      Some(Concurrency::Unsafe),
    );
    let calls = vec![
      call(0, Some(Concurrency::Safe), ToolKind::Activity),
      disabled,
      call(2, Some(Concurrency::Safe), ToolKind::Activity),
    ];

    let plan = BatchPlan::new(calls, ToolFailurePolicy::Continue);

    assert_eq!(plan.blocks().len(), 1);
    let block = plan.blocks().first().expect("one parallel block");
    assert_eq!(block.calls(), [0, 1, 2]);
    assert_eq!(
      plan.state(1),
      Some(CallPlanState::PrecheckFailed(BatchPrecheck::Disabled))
    );
  }

  #[rstest]
  #[case(ToolFailurePolicy::Stop, vec![2, 3, 4])]
  #[case(ToolFailurePolicy::Continue, vec![])]
  fn failed_barrier_applies_the_effective_policy(
    #[case] policy: ToolFailurePolicy,
    #[case] expected_omitted: Vec<usize>,
  ) {
    let calls = vec![
      call(0, Some(Concurrency::Safe), ToolKind::Activity),
      call(1, Some(Concurrency::Unsafe), ToolKind::Activity),
      call(2, Some(Concurrency::Safe), ToolKind::Activity),
      call(3, Some(Concurrency::Unsafe), ToolKind::Workflow),
      call(4, Some(Concurrency::Safe), ToolKind::Activity),
    ];
    let mut plan = BatchPlan::new(calls, policy);
    assert_eq!(plan.blocks().len(), 5);

    let omitted = plan
      .complete_block(1, &[BatchCallResult::new(1, ToolResultStatus::Error)]);

    assert_eq!(omitted, expected_omitted);
    assert_eq!(
      plan.state(1),
      Some(CallPlanState::Completed(ToolResultStatus::Error))
    );
    for index in 2..5 {
      if policy == ToolFailurePolicy::Stop {
        assert_eq!(
          plan.state(index),
          Some(CallPlanState::Omitted),
          "index {index}"
        );
      } else {
        assert!(
          plan.state(index).is_some_and(CallPlanState::is_ready),
          "index {index}"
        );
      }
    }
  }

  #[rstest]
  #[case(ToolFailurePolicy::Stop)]
  #[case(ToolFailurePolicy::Continue)]
  fn successful_barrier_never_omits_later_calls(
    #[case] policy: ToolFailurePolicy,
  ) {
    let calls = vec![
      call(0, Some(Concurrency::Unsafe), ToolKind::Activity),
      call(1, Some(Concurrency::Safe), ToolKind::Activity),
    ];
    let mut plan = BatchPlan::new(calls, policy);

    let omitted = plan
      .complete_block(0, &[BatchCallResult::new(0, ToolResultStatus::Success)]);

    assert_eq!(omitted, Vec::<usize>::new());
    assert_eq!(
      plan.state(0),
      Some(CallPlanState::Completed(ToolResultStatus::Success))
    );
    assert_eq!(
      plan.state(1),
      Some(CallPlanState::Ready(CallClass::ParallelActivity))
    );
  }

  #[rstest]
  #[case(ToolResultStatus::Error)]
  #[case(ToolResultStatus::Omitted)]
  #[case(ToolResultStatus::Unknown)]
  #[case(ToolResultStatus::NotExecuted)]
  #[case(ToolResultStatus::RetriesExhausted)]
  fn any_non_success_barrier_result_is_a_failure(
    #[case] status: ToolResultStatus,
  ) {
    let calls = vec![
      call(0, Some(Concurrency::Unsafe), ToolKind::Activity),
      call(1, Some(Concurrency::Safe), ToolKind::Activity),
    ];
    let mut plan = BatchPlan::new(calls, ToolFailurePolicy::Stop);

    let omitted = plan.complete_block(0, &[BatchCallResult::new(0, status)]);

    assert_eq!(omitted, vec![1]);
    assert_eq!(plan.state(1), Some(CallPlanState::Omitted));
  }

  #[test]
  fn parallel_failure_never_activates_the_policy() {
    let calls = vec![
      call(0, Some(Concurrency::Safe), ToolKind::Activity),
      call(1, Some(Concurrency::Safe), ToolKind::Activity),
      call(2, Some(Concurrency::Unsafe), ToolKind::Activity),
    ];
    let mut plan = BatchPlan::new(calls, ToolFailurePolicy::Stop);

    let omitted = plan.complete_block(
      0,
      &[
        BatchCallResult::new(1, ToolResultStatus::Success),
        BatchCallResult::new(0, ToolResultStatus::Error),
      ],
    );

    assert_eq!(omitted, Vec::<usize>::new());
    assert_eq!(
      plan.state(0),
      Some(CallPlanState::Completed(ToolResultStatus::Error))
    );
    assert_eq!(
      plan.state(1),
      Some(CallPlanState::Completed(ToolResultStatus::Success))
    );
    assert_eq!(
      plan.state(2),
      Some(CallPlanState::Ready(CallClass::BarrierActivity))
    );
  }

  #[test]
  fn omitted_calls_include_later_precheck_errors() {
    let unknown =
      BatchCall::new("unknown", "missing", true, false, false, None, None);
    let calls = vec![
      call(0, Some(Concurrency::Unsafe), ToolKind::Activity),
      unknown,
      call(2, Some(Concurrency::Safe), ToolKind::Activity),
    ];
    let mut plan = BatchPlan::new(calls, ToolFailurePolicy::Stop);

    let omitted = plan
      .complete_block(0, &[BatchCallResult::new(0, ToolResultStatus::Error)]);

    assert_eq!(omitted, vec![1, 2]);
    assert_eq!(plan.state(1), Some(CallPlanState::Omitted));
    assert_eq!(plan.state(2), Some(CallPlanState::Omitted));
  }

  #[test]
  fn results_recompose_in_original_call_order_not_completion_order() {
    let calls = vec![
      call(0, Some(Concurrency::Safe), ToolKind::Activity),
      call(1, Some(Concurrency::Safe), ToolKind::Activity),
    ];
    let mut plan = BatchPlan::new(calls, ToolFailurePolicy::Stop);

    plan.complete_block(
      0,
      &[
        BatchCallResult::new(1, ToolResultStatus::Success),
        BatchCallResult::new(0, ToolResultStatus::Error),
      ],
    );

    let states: Vec<_> = plan.states().to_vec();
    assert_eq!(
      states,
      vec![
        CallPlanState::Completed(ToolResultStatus::Error),
        CallPlanState::Completed(ToolResultStatus::Success),
      ]
    );
    assert_eq!(
      plan
        .calls()
        .iter()
        .map(BatchCall::call_id)
        .collect::<Vec<_>>(),
      vec!["call-0", "call-1"]
    );
  }

  #[test]
  fn the_same_tool_can_be_planned_in_different_classes() {
    let calls = vec![
      BatchCall::new(
        "safe",
        "classified",
        true,
        true,
        true,
        Some(ToolKind::Activity),
        Some(Concurrency::Safe),
      ),
      BatchCall::new(
        "unsafe",
        "classified",
        true,
        true,
        true,
        Some(ToolKind::Activity),
        Some(Concurrency::Unsafe),
      ),
    ];

    let plan = BatchPlan::new(calls, ToolFailurePolicy::Continue);

    assert_eq!(
      plan.blocks(),
      [
        BatchBlock {
          kind: BatchBlockKind::Parallel,
          calls: vec![0],
        },
        BatchBlock {
          kind: BatchBlockKind::Barrier,
          calls: vec![1],
        },
      ]
    );
    assert_eq!(
      plan.state(0),
      Some(CallPlanState::Ready(CallClass::ParallelActivity))
    );
    assert_eq!(
      plan.state(1),
      Some(CallPlanState::Ready(CallClass::BarrierActivity))
    );
  }

  #[test]
  fn empty_batch_has_no_blocks_or_states() {
    let plan = BatchPlan::new(Vec::new(), ToolFailurePolicy::Stop);

    assert_eq!(plan.blocks(), []);
    assert_eq!(plan.states(), []);
    assert_eq!(plan.calls(), []);
  }

  #[test]
  fn workflow_and_unsafe_calls_are_barriers_while_safe_is_parallel() {
    let plan = BatchPlan::new(
      vec![
        activity(Concurrency::Safe),
        activity(Concurrency::Unsafe),
        workflow(),
      ],
      ToolFailurePolicy::Continue,
    );

    assert_eq!(
      plan.states(),
      [
        CallPlanState::Ready(CallClass::ParallelActivity),
        CallPlanState::Ready(CallClass::BarrierActivity),
        CallPlanState::Ready(CallClass::BarrierWorkflow),
      ]
    );
    assert!(CallClass::BarrierWorkflow.is_barrier());
    assert!(CallClass::BarrierActivity.is_barrier());
    assert!(!CallClass::ParallelActivity.is_barrier());
  }
}
