//! Public workflow tool contract and internal workflow-side bridge.
//!
//! The author-facing contract is [`super::implementation::WorkflowTool`],
//! re-exported from the tools facade. Its deterministic `decide` function must
//! be pure: no clock, randomness, network, filesystem, or global mutable
//! state. `materialize` runs in an activity with the full stored arguments and
//! the small decision, performs no non-idempotent external effect, and returns
//! the complete result for the runtime to store.
//!
//! # Behavior
//!
//! ## Control bridge
//!
//! This module holds the crate-private bridge that executes that split inside
//! a Temporal workflow. It schedules only two control activities: one reads a
//! bounded declared projection of the stored arguments, then the workflow runs
//! the deterministic decision locally, validates that its serialization fits
//! the decision bound, and schedules materialization with identities and the
//! bounded decision. The workflow receives only the resulting terminal status;
//! arguments and complete results never enter Event History. A contract
//! violation becomes a brief semantic error result through the finalization
//! activity rather than widening the History.
//!
//! ## Transport contract
//!
//! The same module owns the transport contract used by the workflow tool loop
//! to schedule classification, tool execution, finalization, and workflow
//! control activities. The production adapter maps Temporal activity errors
//! to two brief categories ([`ToolActivityCallError`]); raw diagnostics stay
//! in worker traces.
//!
//! # How it works
//!
//! ## Block preparation and execution
//!
//! [`PreparedBlock::prepare`] turns one planned block into call identities,
//! frozen tool metadata, and `ActivityOptions` from the run snapshot. No
//! arguments or results are included. [`execute_prepared_block`] executes:
//!
//! - a parallel block with Temporal's deterministic `join_all`, awaiting all
//!   members even when one fails and recomposing results by `call_id` in the
//!   original call order;
//! - a barrier block sequentially, one call at a time.
//!
//! Each call receives its own options and no mutable workflow state crosses an
//! await. A tool activity failure is finalized into a brief terminal status;
//! a workflow tool rejection or control failure follows the same finalization
//! path. Only terminal statuses return to the workflow, which applies the
//! frozen failure policy; arguments and complete results stay in storage and
//! are read again by the next completion activity's history projection.
//!
//! # Design decisions
//!
//! - **Decision: Workflow tools split decision and materialization.**
//!   Returning a large result from deterministic logic to a separate write
//!   activity would place that payload in Event History. The contract
//!   therefore has three parts: an activity reads only a declared bounded
//!   projection of the stored arguments; the workflow runs `decide` on that
//!   typed view and produces a small typed decision; a materialization
//!   activity reads the full arguments from storage, builds and stores the
//!   complete result, and returns only a status. Letting the workflow compute
//!   the full result or letting a projection select arbitrary fields was
//!   rejected because both would widen the History bound. Affects: Event
//!   History size and workflow tool contract.

#![expect(
  clippy::redundant_pub_crate,
  reason = "submodules stay private and their items are never re-exported"
)]

use std::{collections::BTreeMap, pin::Pin, sync::Arc};

use serde_json::Value;
use temporalio_sdk::{ActivityExecutionError, ActivityOptions, RetryState};

use super::{
  activities::{
    ToolCallReference, ToolExecutionInput, ToolFinalizationInput,
    ToolFinalizationReason, ToolMaterializeInput, ToolProjectionInput,
    ToolProjectionOutput, ToolStatusOutput,
    classification::{ToolClassificationInput, ToolClassificationOutput},
  },
  batch::{
    BatchBlockKind, BatchCallResult, BatchPlan, BatchPrecheck, CallClass,
    CallPlanState,
  },
  definition::{ArgumentError, DECISION_MAX_BYTES},
  descriptor::Version,
  implementation::WorkflowTool,
  metadata::Idempotency,
  registry::{InvocationError, ToolRegistry, WorkflowDecisionFn},
};

/// Failure while scheduling or receiving a workflow control activity.
#[derive(Debug)]
pub(crate) enum WorkflowControlError {
  /// Temporal activity execution failed or was cancelled.
  Activity(Box<ActivityExecutionError>),
  /// The static tool contract could not be used.
  Contract(&'static str),
}

impl From<ActivityExecutionError> for WorkflowControlError {
  fn from(error: ActivityExecutionError) -> Self {
    Self::Activity(Box::new(error))
  }
}

impl WorkflowControlError {
  /// Returns the brief finalization category for a failed control activity.
  pub(crate) fn finalization_reason(&self) -> ToolFinalizationReason {
    match self {
      Self::Activity(error) => {
        match ToolActivityCallError::from_activity_error(error) {
          ToolActivityCallError::Definite => ToolFinalizationReason::ToolFailed,
          ToolActivityCallError::Exhausted => {
            ToolFinalizationReason::RetriesExhausted
          }
        }
      }
      Self::Contract(_) => ToolFinalizationReason::ToolFailed,
    }
  }
}

impl std::fmt::Display for WorkflowControlError {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Activity(error) => write!(formatter, "{error}"),
      Self::Contract(message) => formatter.write_str(message),
    }
  }
}

impl std::error::Error for WorkflowControlError {}

/// Brief category of a failed tool activity call crossing to the workflow.
///
/// The workflow only needs to distinguish a definitive failure from exhausted
/// retries to choose the finalization category. Diagnostics never cross the
/// workflow boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolActivityCallError {
  /// The activity failed with a non-retryable error.
  Definite,
  /// Temporal exhausted the retry budget or timed out.
  Exhausted,
}

impl ToolActivityCallError {
  /// Classifies a Temporal activity execution error into a brief category.
  pub(crate) fn from_activity_error(error: &ActivityExecutionError) -> Self {
    match error {
      ActivityExecutionError::Failed(failure)
        if failure.retry_state() == RetryState::NonRetryableFailure =>
      {
        Self::Definite
      }
      _ => Self::Exhausted,
    }
  }
}

impl From<ActivityExecutionError> for ToolActivityCallError {
  fn from(error: ActivityExecutionError) -> Self {
    Self::from_activity_error(&error)
  }
}

/// Scheduling surface available to the workflow-side tool bridge.
///
/// The production implementation submits the generated Temporal activities;
/// tests substitute a deterministic double that records the small inputs and
/// returns stored-free results without a Temporal worker.
pub(crate) trait WorkflowControlTransport {
  /// Schedules the bounded projection read.
  fn read_projection<'a>(
    &'a self,
    input: ToolProjectionInput,
  ) -> Pin<
    Box<
      dyn Future<Output = Result<ToolProjectionOutput, WorkflowControlError>>
        + 'a,
    >,
  >;

  /// Schedules materialization of the complete result.
  fn materialize<'a>(
    &'a self,
    input: ToolMaterializeInput,
  ) -> Pin<
    Box<
      dyn Future<Output = Result<ToolStatusOutput, WorkflowControlError>> + 'a,
    >,
  >;

  /// Schedules finalization of a rejected contract or omitted call.
  fn finalize<'a>(
    &'a self,
    input: ToolFinalizationInput,
  ) -> Pin<
    Box<
      dyn Future<Output = Result<ToolStatusOutput, WorkflowControlError>> + 'a,
    >,
  >;
}

/// Scheduling surface for classification, tool execution, and finalization.
pub(crate) trait ToolExecutionTransport:
  WorkflowControlTransport
{
  /// Schedules the batch concurrency classification activity.
  fn classify<'a>(
    &'a self,
    input: ToolClassificationInput,
    options: ActivityOptions,
  ) -> Pin<
    Box<
      dyn Future<Output = Result<ToolClassificationOutput, ToolActivityCallError>>
        + 'a,
    >,
  >;

  /// Schedules one activity tool execution.
  fn execute_tool<'a>(
    &'a self,
    input: ToolExecutionInput,
    options: ActivityOptions,
  ) -> Pin<
    Box<
      dyn Future<Output = Result<ToolStatusOutput, ToolActivityCallError>> + 'a,
    >,
  >;

  /// Schedules one terminal finalization.
  fn finalize_tool<'a>(
    &'a self,
    input: ToolFinalizationInput,
    options: ActivityOptions,
  ) -> Pin<
    Box<
      dyn Future<Output = Result<ToolStatusOutput, ToolActivityCallError>> + 'a,
    >,
  >;
}

/// Pure deterministic workflow tool dispatch keyed by canonical name.
///
/// It carries only version checks and function pointers to the pure `decide`
/// functions generated from compiled workflow tool types. No tool instance,
/// client, connection, storage, or Rig schema is reachable from the workflow.
#[derive(Debug, Clone, Default)]
pub(crate) struct WorkflowToolDispatch {
  decisions: Arc<BTreeMap<String, WorkflowDecisionEntry>>,
}

#[derive(Debug, Clone, Copy)]
struct WorkflowDecisionEntry {
  version: Version,
  decide: WorkflowDecisionFn,
}

impl WorkflowToolDispatch {
  /// Builds the pure workflow dispatch from the compiled tool registry.
  pub(crate) fn from_registry(registry: &ToolRegistry) -> Self {
    let mut decisions = BTreeMap::new();
    for (name, tool) in registry.tools() {
      if let Some(decide) = tool.workflow_decision() {
        decisions.insert(
          name.to_owned(),
          WorkflowDecisionEntry {
            version: tool.descriptor().version(),
            decide,
          },
        );
      }
    }
    Self {
      decisions: Arc::new(decisions),
    }
  }

  fn decide(
    &self,
    tool_name: &str,
    tool_version: Version,
    view: Value,
  ) -> Result<Value, InvocationError> {
    let Some(entry) = self.decisions.get(tool_name) else {
      return Err(InvocationError::Unsupported);
    };
    if entry.version.major() != tool_version.major() {
      return Err(InvocationError::Unsupported);
    }
    (entry.decide)(view)
  }
}

/// Executes one typed workflow tool call inside the workflow.
///
/// The projection is read as a bounded view, `T::decide` runs locally, and
/// materialization receives only identities plus the bounded decision. Any
/// view or decision contract violation is finalized as a brief semantic error
/// without sending the oversized value into Event History.
#[expect(
  clippy::future_not_send,
  reason = "the bridge runs inside the deterministic Temporal workflow future"
)]
#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "generic workflow execution is a public crate adapter for typed tools"
  )
)]
pub(crate) async fn execute_workflow_tool<T, E>(
  transport: &E,
  call: ToolCallReference,
) -> Result<ToolStatusOutput, WorkflowControlError>
where
  T: WorkflowTool,
  E: WorkflowControlTransport + ?Sized,
{
  let version = Version::parse(T::VERSION)
    .map_err(|_| WorkflowControlError::Contract("invalid tool version"))?;
  execute_workflow_tool_with(transport, call, T::NAME, version, |view| {
    let view = serde_json::from_value::<T::View>(view).map_err(|error| {
      InvocationError::Argument(ArgumentError::Decode {
        message: error.to_string(),
      })
    })?;
    let decision = T::decide(view);
    serde_json::to_value(&decision)
      .map_err(|error| InvocationError::Serialization(error.to_string()))
  })
  .await
}

/// Executes one snapshot-selected workflow tool call by canonical name.
#[expect(
  clippy::future_not_send,
  reason = "the bridge runs inside the deterministic Temporal workflow future"
)]
pub(crate) async fn execute_workflow_tool_by_name<E>(
  transport: &E,
  call: ToolCallReference,
  tool_name: &str,
  tool_version: Version,
  dispatch: &WorkflowToolDispatch,
) -> Result<ToolStatusOutput, WorkflowControlError>
where
  E: WorkflowControlTransport + ?Sized,
{
  execute_workflow_tool_with(transport, call, tool_name, tool_version, |view| {
    dispatch.decide(tool_name, tool_version, view)
  })
  .await
}

#[expect(
  clippy::future_not_send,
  reason = "the bridge runs inside the deterministic Temporal workflow future"
)]
async fn execute_workflow_tool_with<E, F>(
  transport: &E,
  call: ToolCallReference,
  tool_name: &str,
  version: Version,
  decide: F,
) -> Result<ToolStatusOutput, WorkflowControlError>
where
  E: WorkflowControlTransport + ?Sized,
  F: FnOnce(Value) -> Result<Value, InvocationError>,
{
  let projection = transport
    .read_projection(ToolProjectionInput::new(call.clone(), tool_name, version))
    .await?;
  let view = match projection {
    ToolProjectionOutput::Projection { view } => view,
    ToolProjectionOutput::Rejected { reason } => {
      return transport
        .finalize(ToolFinalizationInput::new(call, reason))
        .await;
    }
  };
  let decision = match decide(view) {
    Ok(decision) => decision,
    Err(InvocationError::Argument(_)) => {
      return transport
        .finalize(ToolFinalizationInput::new(
          call,
          ToolFinalizationReason::InvalidArguments,
        ))
        .await;
    }
    Err(_) => {
      return transport
        .finalize(ToolFinalizationInput::new(
          call,
          ToolFinalizationReason::ToolFailed,
        ))
        .await;
    }
  };
  let decision_bytes = serde_json::to_vec(&decision).map_err(|_| {
    WorkflowControlError::Contract("decision could not be serialized")
  })?;
  if decision_bytes.len() > DECISION_MAX_BYTES {
    return transport
      .finalize(ToolFinalizationInput::new(
        call,
        ToolFinalizationReason::ToolFailed,
      ))
      .await;
  }
  transport
    .materialize(ToolMaterializeInput::new(
      call, tool_name, version, decision,
    ))
    .await
}

/// One prepared call inside an executable batch block.
#[derive(Debug, Clone)]
pub(crate) struct PreparedBlockCall {
  index: usize,
  call: ToolCallReference,
  action: PreparedCallAction,
}

/// Action required to bring one planned call to a terminal result.
#[derive(Debug, Clone)]
enum PreparedCallAction {
  Activity {
    tool_name: String,
    version: Version,
    idempotency: Idempotency,
    timeout: std::time::Duration,
    options: Box<ActivityOptions>,
  },
  WorkflowTool {
    tool_name: String,
    version: Version,
  },
  Finalize(ToolFinalizationReason),
}

/// One block of a batch plan prepared for workflow execution.
#[derive(Debug, Clone)]
pub(crate) struct PreparedBlock {
  kind: BatchBlockKind,
  calls: Vec<PreparedBlockCall>,
}

impl PreparedBlock {
  /// Resolves the current plan block against the immutable run snapshot.
  ///
  /// The block contains only call identities, typed metadata, and Temporal
  /// options; no arguments or results are included.
  pub(crate) fn prepare(
    block_index: usize,
    plan: &BatchPlan,
    snapshot: &super::catalog::ToolSnapshot,
    agent_id: &str,
    session_id: &str,
    message_id: &str,
  ) -> Option<Self> {
    let block = plan.block(block_index)?;
    let mut calls = Vec::with_capacity(block.calls().len());
    for &index in block.calls() {
      let planned = plan.call(index)?;
      let state = plan.state(index)?;
      let call = ToolCallReference::new(
        agent_id.to_owned(),
        session_id.to_owned(),
        message_id.to_owned(),
        planned.call_id().to_owned(),
      );
      let action = prepared_action(planned.name(), state, snapshot);
      calls.push(PreparedBlockCall {
        index,
        call,
        action,
      });
    }
    Some(Self {
      kind: block.kind(),
      calls,
    })
  }
}

fn prepared_action(
  tool_name: &str,
  state: CallPlanState,
  snapshot: &super::catalog::ToolSnapshot,
) -> PreparedCallAction {
  match state {
    CallPlanState::PrecheckFailed(precheck) => {
      PreparedCallAction::Finalize(precheck_reason(precheck))
    }
    CallPlanState::Omitted | CallPlanState::Completed(_) => {
      PreparedCallAction::Finalize(ToolFinalizationReason::Omitted)
    }
    CallPlanState::Ready(CallClass::BarrierWorkflow) => {
      let Some(tool) = snapshot.tool(tool_name) else {
        return PreparedCallAction::Finalize(
          ToolFinalizationReason::ToolFailed,
        );
      };
      PreparedCallAction::WorkflowTool {
        tool_name: tool_name.to_owned(),
        version: tool.version(),
      }
    }
    CallPlanState::Ready(
      CallClass::ParallelActivity | CallClass::BarrierActivity,
    ) => {
      let Some(tool) = snapshot.tool(tool_name) else {
        return PreparedCallAction::Finalize(
          ToolFinalizationReason::ToolFailed,
        );
      };
      let Some(idempotency) = tool.idempotency() else {
        return PreparedCallAction::Finalize(
          ToolFinalizationReason::ToolFailed,
        );
      };
      PreparedCallAction::Activity {
        tool_name: tool_name.to_owned(),
        version: tool.version(),
        idempotency,
        timeout: tool
          .timeout()
          .unwrap_or(super::policy::DEFAULT_TOOL_TIMEOUT),
        options: Box::new(super::activities::options::tool_activity_options(
          tool,
        )),
      }
    }
  }
}

const fn precheck_reason(precheck: BatchPrecheck) -> ToolFinalizationReason {
  match precheck {
    BatchPrecheck::UnknownTool => ToolFinalizationReason::UnknownTool,
    BatchPrecheck::Disabled => ToolFinalizationReason::Disabled,
    BatchPrecheck::InvalidArguments => ToolFinalizationReason::InvalidArguments,
    BatchPrecheck::ClassificationFailed => {
      ToolFinalizationReason::ClassificationFailed
    }
  }
}

/// Executes one prepared block and returns terminal statuses in call order.
///
/// Parallel blocks use Temporal's deterministic join so every member future is
/// awaited even when one fails; barrier blocks execute their single call
/// sequentially. Results are indexed by call id and recomposed in the
/// original call order, independent of completion order.
#[expect(
  clippy::future_not_send,
  reason = "the block executes inside the deterministic Temporal workflow future"
)]
pub(crate) async fn execute_prepared_block<E>(
  transport: &E,
  dispatch: &WorkflowToolDispatch,
  block: PreparedBlock,
) -> Result<Vec<BatchCallResult>, ToolActivityCallError>
where
  E: ToolExecutionTransport + ?Sized,
{
  match block.kind {
    BatchBlockKind::Parallel => {
      let futures = block
        .calls
        .iter()
        .map(|call| execute_prepared_call(transport, dispatch, call));
      let outcomes = temporalio_sdk::workflows::join_all(futures).await;
      let mut by_call_id = BTreeMap::new();
      let mut first_error = None;
      for (call, outcome) in block.calls.iter().zip(outcomes) {
        match outcome {
          Ok(status) => {
            by_call_id.insert(
              call.call.call_id().to_owned(),
              (call.index, status.status()),
            );
          }
          Err(error) => {
            if first_error.is_none() {
              first_error = Some(error);
            }
          }
        }
      }
      if let Some(error) = first_error {
        return Err(error);
      }
      let mut results = Vec::with_capacity(block.calls.len());
      for call in &block.calls {
        let Some((index, status)) =
          by_call_id.get(call.call.call_id()).copied()
        else {
          return Err(ToolActivityCallError::Exhausted);
        };
        results.push(BatchCallResult::new(index, status));
      }
      results.sort_by_key(|result| result.call_index());
      Ok(results)
    }
    BatchBlockKind::Barrier => {
      let mut results = Vec::with_capacity(block.calls.len());
      for call in &block.calls {
        let status = execute_prepared_call(transport, dispatch, call)
          .await?
          .status();
        results.push(BatchCallResult::new(call.index, status));
      }
      Ok(results)
    }
  }
}

#[expect(
  clippy::future_not_send,
  reason = "the call executes inside the deterministic Temporal workflow future"
)]
async fn execute_prepared_call<E>(
  transport: &E,
  dispatch: &WorkflowToolDispatch,
  call: &PreparedBlockCall,
) -> Result<ToolStatusOutput, ToolActivityCallError>
where
  E: ToolExecutionTransport + ?Sized,
{
  match &call.action {
    PreparedCallAction::Finalize(reason) => {
      transport
        .finalize_tool(
          ToolFinalizationInput::new(call.call.clone(), *reason),
          super::activities::options::finalization_activity_options(),
        )
        .await
    }
    PreparedCallAction::Activity {
      tool_name,
      version,
      idempotency,
      timeout,
      options,
    } => {
      let input =
        ToolExecutionInput::new(call.call.clone(), tool_name.clone(), *version)
          .with_timeout(*timeout);
      match transport
        .execute_tool(input, options.as_ref().clone())
        .await
      {
        Ok(status) => Ok(status),
        Err(error) => {
          let reason = finalization_reason(*idempotency, error);
          transport
            .finalize_tool(
              ToolFinalizationInput::new(call.call.clone(), reason),
              super::activities::options::finalization_activity_options(),
            )
            .await
        }
      }
    }
    PreparedCallAction::WorkflowTool { tool_name, version } => {
      match execute_workflow_tool_by_name(
        transport,
        call.call.clone(),
        tool_name,
        *version,
        dispatch,
      )
      .await
      {
        Ok(status) => Ok(status),
        Err(error) => {
          let reason = error.finalization_reason();
          transport
            .finalize_tool(
              ToolFinalizationInput::new(call.call.clone(), reason),
              super::activities::options::finalization_activity_options(),
            )
            .await
        }
      }
    }
  }
}

const fn finalization_reason(
  idempotency: Idempotency,
  error: ToolActivityCallError,
) -> ToolFinalizationReason {
  match idempotency {
    Idempotency::None => ToolFinalizationReason::NonIdempotentFailure,
    Idempotency::Natural | Idempotency::Key => match error {
      ToolActivityCallError::Definite => ToolFinalizationReason::ToolFailed,
      ToolActivityCallError::Exhausted => {
        ToolFinalizationReason::RetriesExhausted
      }
    },
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Mutex;

  use schemars::JsonSchema;
  use serde::{Deserialize, Serialize};
  use serde_json::json;

  use super::*;
  use crate::tools::{
    ToolContext, ToolFailure, store::ToolResultStatus, workflow_tool,
  };

  fn call() -> ToolCallReference {
    ToolCallReference::new(
      "agent",
      "session",
      "01JGFJJZ00AAAAAAAAAAAAAAAA",
      "call-1",
    )
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  struct SumArgs {
    values: Vec<u32>,
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  struct SumView {
    count: usize,
  }

  #[derive(Debug, Serialize, Deserialize)]
  struct SumDecision {
    total: u32,
  }

  struct SumTool;

  #[workflow_tool(name = "sum", version = "1.0.0", description = "Sum values.")]
  impl WorkflowTool for SumTool {
    type Args = SumArgs;
    type View = SumView;
    type Decision = SumDecision;
    type Output = SumDecision;
    type Error = ();

    fn decide(view: SumView) -> SumDecision {
      SumDecision {
        total: u32::try_from(view.count).unwrap_or(u32::MAX),
      }
    }

    fn materialize(
      &self,
      _ctx: &ToolContext,
      args: SumArgs,
      decision: SumDecision,
    ) -> impl Future<Output = Result<SumDecision, ToolFailure<()>>> + Send {
      let total = args
        .values
        .into_iter()
        .fold(decision.total, u32::saturating_add);
      std::future::ready(Ok(SumDecision { total }))
    }
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  struct HugeView {
    count: usize,
  }

  #[derive(Debug, Serialize, Deserialize)]
  struct HugeDecision {
    payload: String,
  }

  struct HugeDecisionTool;

  #[workflow_tool(
    name = "huge_decision",
    version = "1.0.0",
    description = "Return an oversized decision."
  )]
  impl WorkflowTool for HugeDecisionTool {
    type Args = SumArgs;
    type View = HugeView;
    type Decision = HugeDecision;
    type Output = HugeDecision;
    type Error = ();

    fn decide(view: HugeView) -> HugeDecision {
      HugeDecision {
        payload: "x".repeat(DECISION_MAX_BYTES.saturating_add(view.count)),
      }
    }

    fn materialize(
      &self,
      _ctx: &ToolContext,
      _args: SumArgs,
      decision: HugeDecision,
    ) -> impl Future<Output = Result<HugeDecision, ToolFailure<()>>> + Send
    {
      std::future::ready(Ok(decision))
    }
  }

  struct FakeTransport {
    projection: ToolProjectionOutput,
    materialize_status: ToolStatusOutput,
    finalize_status: ToolStatusOutput,
    reads: Mutex<Vec<ToolProjectionInput>>,
    materializations: Mutex<Vec<ToolMaterializeInput>>,
    finalizations: Mutex<Vec<ToolFinalizationInput>>,
  }

  impl FakeTransport {
    fn new(
      projection: ToolProjectionOutput,
      materialize_status: ToolResultStatus,
      finalize_status: ToolResultStatus,
    ) -> Self {
      Self {
        projection,
        materialize_status: ToolStatusOutput::new(materialize_status),
        finalize_status: ToolStatusOutput::new(finalize_status),
        reads: Mutex::new(Vec::new()),
        materializations: Mutex::new(Vec::new()),
        finalizations: Mutex::new(Vec::new()),
      }
    }
  }

  impl WorkflowControlTransport for FakeTransport {
    fn read_projection<'a>(
      &'a self,
      input: ToolProjectionInput,
    ) -> Pin<
      Box<
        dyn Future<Output = Result<ToolProjectionOutput, WorkflowControlError>>
          + 'a,
      >,
    > {
      Box::pin(async move {
        self.reads.lock().expect("reads lock").push(input);
        Ok(self.projection.clone())
      })
    }

    fn materialize<'a>(
      &'a self,
      input: ToolMaterializeInput,
    ) -> Pin<
      Box<
        dyn Future<Output = Result<ToolStatusOutput, WorkflowControlError>>
          + 'a,
      >,
    > {
      Box::pin(async move {
        self
          .materializations
          .lock()
          .expect("materializations lock")
          .push(input);
        Ok(self.materialize_status)
      })
    }

    fn finalize<'a>(
      &'a self,
      input: ToolFinalizationInput,
    ) -> Pin<
      Box<
        dyn Future<Output = Result<ToolStatusOutput, WorkflowControlError>>
          + 'a,
      >,
    > {
      Box::pin(async move {
        self
          .finalizations
          .lock()
          .expect("finalizations lock")
          .push(input);
        Ok(self.finalize_status)
      })
    }
  }

  #[tokio::test]
  async fn bridge_decides_from_projection_and_materializes_only_the_decision() {
    let transport = FakeTransport::new(
      ToolProjectionOutput::projection(json!({"count": 3})),
      ToolResultStatus::Success,
      ToolResultStatus::Error,
    );

    let output = execute_workflow_tool::<SumTool, _>(&transport, call())
      .await
      .expect("bridge succeeds");

    assert_eq!(output.status(), ToolResultStatus::Success);
    let read_json = {
      let reads = transport.reads.lock().expect("reads lock");
      assert_eq!(reads.len(), 1);
      serde_json::to_value(reads.first().expect("read input"))
        .expect("read serializes")
    };
    assert!(read_json.get("values").is_none());
    assert_eq!(read_json.get("tool_name"), Some(&json!("sum")));
    let input_json = {
      let materializations = transport
        .materializations
        .lock()
        .expect("materializations lock");
      assert_eq!(materializations.len(), 1);
      serde_json::to_value(materializations.first().expect("materialize input"))
        .expect("materialize input serializes")
    };
    assert_eq!(input_json.get("decision"), Some(&json!({"total": 3})));
    assert!(input_json.get("values").is_none());
    assert!(input_json.get("result").is_none());
    assert!(
      transport
        .finalizations
        .lock()
        .expect("finalizations lock")
        .is_empty()
    );
  }

  #[tokio::test]
  async fn rejected_projection_is_finalized_without_materializing() {
    let transport = FakeTransport::new(
      ToolProjectionOutput::rejected(ToolFinalizationReason::InvalidArguments),
      ToolResultStatus::Success,
      ToolResultStatus::Error,
    );

    let output = execute_workflow_tool::<SumTool, _>(&transport, call())
      .await
      .expect("rejection finalizes");

    assert_eq!(output.status(), ToolResultStatus::Error);
    assert!(
      transport
        .materializations
        .lock()
        .expect("materializations lock")
        .is_empty()
    );
    let input = transport
      .finalizations
      .lock()
      .expect("finalizations lock")
      .first()
      .expect("finalization input")
      .clone();
    assert_eq!(input.reason(), ToolFinalizationReason::InvalidArguments);
    let json = serde_json::to_value(&input).expect("finalize input serializes");
    assert!(json.get("view").is_none());
    assert!(json.to_string().len() < 256);
  }

  #[tokio::test]
  async fn oversized_decision_is_finalized_before_materialization() {
    let transport = FakeTransport::new(
      ToolProjectionOutput::projection(json!({"count": 0})),
      ToolResultStatus::Success,
      ToolResultStatus::Error,
    );

    let output =
      execute_workflow_tool::<HugeDecisionTool, _>(&transport, call())
        .await
        .expect("oversized decision finalizes");

    assert_eq!(output.status(), ToolResultStatus::Error);
    assert!(
      transport
        .materializations
        .lock()
        .expect("materializations lock")
        .is_empty()
    );
    let input = transport
      .finalizations
      .lock()
      .expect("finalizations lock")
      .first()
      .expect("finalization input")
      .clone();
    assert_eq!(input.reason(), ToolFinalizationReason::ToolFailed);
    let rendered =
      serde_json::to_string(&input).expect("finalize input serializes");
    assert!(rendered.len() < 256);
    assert!(!rendered.contains(&"x".repeat(64)));
  }

  #[tokio::test]
  async fn invalid_projection_type_is_finalized_as_semantic_error() {
    let transport = FakeTransport::new(
      ToolProjectionOutput::projection(json!({"count": "wrong"})),
      ToolResultStatus::Success,
      ToolResultStatus::Error,
    );

    let output = execute_workflow_tool::<SumTool, _>(&transport, call())
      .await
      .expect("invalid view finalizes");

    assert_eq!(output.status(), ToolResultStatus::Error);
    assert!(
      transport
        .materializations
        .lock()
        .expect("materializations lock")
        .is_empty()
    );
    let input = transport
      .finalizations
      .lock()
      .expect("finalizations lock")
      .first()
      .expect("finalization input")
      .clone();
    assert_eq!(input.reason(), ToolFinalizationReason::InvalidArguments);
  }
}

#[cfg(test)]
mod tool_loop_tests {
  #![expect(
    clippy::future_not_send,
    reason = "tests await workflow double futures that are intentionally \
              deterministic and single-threaded"
  )]

  use std::{
    collections::HashMap,
    sync::{
      Mutex,
      atomic::{AtomicUsize, Ordering},
    },
  };

  use rstest::rstest;
  use schemars::JsonSchema;
  use serde::{Deserialize, Serialize};
  use serde_json::json;

  use super::*;
  use crate::tools::{
    Concurrency, ToolContext, ToolFailure,
    batch::BatchCall,
    catalog::{ToolSnapshot, snapshot_tool_for_loop_test},
    metadata::ToolKind,
    registry::workflow_pending,
    store::ToolResultStatus,
    workflow_tool,
  };

  const MESSAGE_ID: &str = "01JGFJJZ00AAAAAAAAAAAAAAAA";

  #[derive(Debug, Deserialize, JsonSchema)]
  struct WorkflowArgs {
    #[expect(
      dead_code,
      reason = "the schema is built from field names, not values"
    )]
    flag: bool,
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  struct WorkflowView {
    flag: bool,
  }

  #[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
  struct WorkflowDecision {
    approved: bool,
  }

  struct BarrierWorkflowTool;

  #[workflow_tool(
    name = "workflow_barrier",
    version = "1.0.0",
    description = "Decide a boolean flag."
  )]
  impl WorkflowTool for BarrierWorkflowTool {
    type Args = WorkflowArgs;
    type View = WorkflowView;
    type Decision = WorkflowDecision;
    type Output = WorkflowDecision;
    type Error = ();

    fn decide(view: WorkflowView) -> WorkflowDecision {
      WorkflowDecision {
        approved: view.flag,
      }
    }

    fn materialize(
      &self,
      _ctx: &ToolContext,
      _args: WorkflowArgs,
      decision: WorkflowDecision,
    ) -> impl Future<Output = Result<WorkflowDecision, ToolFailure<()>>> + Send
    {
      std::future::ready(Ok(decision))
    }
  }

  fn workflow_dispatch() -> WorkflowToolDispatch {
    let mut registry = ToolRegistry::new();
    registry.push_pending(workflow_pending(BarrierWorkflowTool));
    registry.finalize().expect("test workflow registry builds");
    WorkflowToolDispatch::from_registry(&registry)
  }

  #[derive(Debug, Clone, Copy)]
  enum ExecuteBehavior {
    Status(ToolResultStatus),
    Error(ToolActivityCallError),
  }

  #[derive(Debug, Clone, Copy)]
  enum FinalizeBehavior {
    FromReason,
    Status(ToolResultStatus),
    Transient {
      failures: usize,
      then: ToolResultStatus,
    },
  }

  struct FakeState {
    events: Mutex<Vec<String>>,
    executions: Mutex<Vec<(String, Option<u32>)>>,
    finalizations: Mutex<Vec<ToolFinalizationInput>>,
    finalization_attempts: Mutex<HashMap<String, usize>>,
    active: AtomicUsize,
    max_active: AtomicUsize,
    yields: Mutex<HashMap<String, usize>>,
    execute_behaviors: Mutex<HashMap<String, ExecuteBehavior>>,
    finalize_behaviors: Mutex<HashMap<String, FinalizeBehavior>>,
    projection: Mutex<ToolProjectionOutput>,
    projection_error: Mutex<bool>,
    materialize_status: Mutex<ToolResultStatus>,
    materialize_inputs: Mutex<Vec<ToolMaterializeInput>>,
    control_finalize_reason: Mutex<Option<ToolFinalizationReason>>,
    classification_output: Mutex<ToolClassificationOutput>,
  }

  impl FakeState {
    fn new() -> Self {
      Self {
        events: Mutex::new(Vec::new()),
        executions: Mutex::new(Vec::new()),
        finalizations: Mutex::new(Vec::new()),
        finalization_attempts: Mutex::new(HashMap::new()),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        yields: Mutex::new(HashMap::new()),
        execute_behaviors: Mutex::new(HashMap::new()),
        finalize_behaviors: Mutex::new(HashMap::new()),
        projection: Mutex::new(ToolProjectionOutput::projection(json!({}))),
        projection_error: Mutex::new(false),
        materialize_status: Mutex::new(ToolResultStatus::Success),
        materialize_inputs: Mutex::new(Vec::new()),
        control_finalize_reason: Mutex::new(None),
        classification_output: Mutex::new(ToolClassificationOutput::new(
          Vec::new(),
        )),
      }
    }

    fn record(&self, event: impl Into<String>) {
      self.events.lock().expect("events lock").push(event.into());
    }

    fn events(&self) -> Vec<String> {
      self.events.lock().expect("events lock").clone()
    }

    fn set_yields(&self, call_id: &str, count: usize) {
      self
        .yields
        .lock()
        .expect("yields lock")
        .insert(call_id.to_owned(), count);
    }

    fn set_execute(&self, call_id: &str, behavior: ExecuteBehavior) {
      self
        .execute_behaviors
        .lock()
        .expect("execute behaviors lock")
        .insert(call_id.to_owned(), behavior);
    }

    fn set_finalize(&self, call_id: &str, behavior: FinalizeBehavior) {
      self
        .finalize_behaviors
        .lock()
        .expect("finalize behaviors lock")
        .insert(call_id.to_owned(), behavior);
    }

    fn execute_count(&self, call_id: &str) -> usize {
      self
        .executions
        .lock()
        .expect("executions lock")
        .iter()
        .filter(|(id, _)| id == call_id)
        .count()
    }
  }

  struct FakeTransport {
    state: Arc<FakeState>,
  }

  impl FakeTransport {
    fn new() -> Self {
      Self {
        state: Arc::new(FakeState::new()),
      }
    }
  }

  fn execute_options_attempts(options: &ActivityOptions) -> Option<u32> {
    options
      .retry_policy
      .as_ref()
      .map(temporalio_client::RetryPolicy::maximum_attempts)
  }

  impl WorkflowControlTransport for FakeTransport {
    fn read_projection<'a>(
      &'a self,
      input: ToolProjectionInput,
    ) -> Pin<
      Box<
        dyn Future<Output = Result<ToolProjectionOutput, WorkflowControlError>>
          + 'a,
      >,
    > {
      let state = Arc::clone(&self.state);
      Box::pin(async move {
        state.record(format!("read_projection:{}", input.tool_name()));
        if *state
          .projection_error
          .lock()
          .expect("projection error lock")
        {
          return Err(WorkflowControlError::Contract("projection unavailable"));
        }
        Ok(state.projection.lock().expect("projection lock").clone())
      })
    }

    fn materialize<'a>(
      &'a self,
      input: ToolMaterializeInput,
    ) -> Pin<
      Box<
        dyn Future<Output = Result<ToolStatusOutput, WorkflowControlError>>
          + 'a,
      >,
    > {
      let state = Arc::clone(&self.state);
      Box::pin(async move {
        let call_id = input.call().call_id().to_owned();
        state.record(format!("materialize:{call_id}"));
        state
          .materialize_inputs
          .lock()
          .expect("materialize inputs lock")
          .push(input);
        let status = *state
          .materialize_status
          .lock()
          .expect("materialize status lock");
        Ok(ToolStatusOutput::new(status))
      })
    }

    fn finalize<'a>(
      &'a self,
      input: ToolFinalizationInput,
    ) -> Pin<
      Box<
        dyn Future<Output = Result<ToolStatusOutput, WorkflowControlError>>
          + 'a,
      >,
    > {
      let state = Arc::clone(&self.state);
      Box::pin(async move {
        state.record(format!("control_finalize:{}", input.call().call_id()));
        *state
          .control_finalize_reason
          .lock()
          .expect("control finalize reason lock") = Some(input.reason());
        Ok(ToolStatusOutput::new(ToolResultStatus::Error))
      })
    }
  }

  impl ToolExecutionTransport for FakeTransport {
    fn classify<'a>(
      &'a self,
      _input: ToolClassificationInput,
      _options: ActivityOptions,
    ) -> Pin<
      Box<
        dyn Future<
            Output = Result<ToolClassificationOutput, ToolActivityCallError>,
          > + 'a,
      >,
    > {
      let state = Arc::clone(&self.state);
      Box::pin(async move {
        state.record("classify");
        Ok(
          state
            .classification_output
            .lock()
            .expect("classification lock")
            .clone(),
        )
      })
    }

    fn execute_tool<'a>(
      &'a self,
      input: ToolExecutionInput,
      options: ActivityOptions,
    ) -> Pin<
      Box<
        dyn Future<Output = Result<ToolStatusOutput, ToolActivityCallError>>
          + 'a,
      >,
    > {
      let state = Arc::clone(&self.state);
      Box::pin(async move {
        let call_id = input.call().call_id().to_owned();
        state.record(format!("start:{call_id}"));
        state
          .executions
          .lock()
          .expect("executions lock")
          .push((call_id.clone(), execute_options_attempts(&options)));
        let active = state
          .active
          .fetch_add(1, Ordering::SeqCst)
          .saturating_add(1);
        state.max_active.fetch_max(active, Ordering::SeqCst);
        let yields = state
          .yields
          .lock()
          .expect("yields lock")
          .get(&call_id)
          .copied()
          .unwrap_or(1);
        for _ in 0..yields {
          tokio::task::yield_now().await;
        }
        state.active.fetch_sub(1, Ordering::SeqCst);
        state.record(format!("end:{call_id}"));
        let behavior = state
          .execute_behaviors
          .lock()
          .expect("execute behaviors lock")
          .get(&call_id)
          .copied()
          .unwrap_or(ExecuteBehavior::Status(ToolResultStatus::Success));
        match behavior {
          ExecuteBehavior::Status(status) => Ok(ToolStatusOutput::new(status)),
          ExecuteBehavior::Error(error) => Err(error),
        }
      })
    }

    fn finalize_tool<'a>(
      &'a self,
      input: ToolFinalizationInput,
      _options: ActivityOptions,
    ) -> Pin<
      Box<
        dyn Future<Output = Result<ToolStatusOutput, ToolActivityCallError>>
          + 'a,
      >,
    > {
      let state = Arc::clone(&self.state);
      Box::pin(async move {
        let call_id = input.call().call_id().to_owned();
        let reason = input.reason();
        state.record(format!("finalize:{call_id}"));
        state
          .finalizations
          .lock()
          .expect("finalizations lock")
          .push(input);
        let behavior = state
          .finalize_behaviors
          .lock()
          .expect("finalize behaviors lock")
          .get(&call_id)
          .copied()
          .unwrap_or(FinalizeBehavior::FromReason);
        let (attempts, status) = match behavior {
          FinalizeBehavior::FromReason => (1, reason.status()),
          FinalizeBehavior::Status(status) => (1, status),
          FinalizeBehavior::Transient { failures, then } => {
            let mut attempts: usize = 0;
            loop {
              attempts = attempts.saturating_add(1);
              state.record(format!("finalize_attempt:{call_id}:{attempts}"));
              if attempts > failures {
                break (attempts, then);
              }
              tokio::task::yield_now().await;
            }
          }
        };
        state
          .finalization_attempts
          .lock()
          .expect("finalize attempts lock")
          .insert(call_id, attempts);
        Ok(ToolStatusOutput::new(status))
      })
    }
  }

  fn safe_call(call_id: &str, name: &str) -> BatchCall {
    BatchCall::new(
      call_id,
      name,
      true,
      true,
      true,
      Some(ToolKind::Activity),
      Some(Concurrency::Safe),
    )
  }

  fn unsafe_call(call_id: &str, name: &str) -> BatchCall {
    BatchCall::new(
      call_id,
      name,
      true,
      true,
      true,
      Some(ToolKind::Activity),
      Some(Concurrency::Unsafe),
    )
  }

  fn workflow_call(call_id: &str, name: &str) -> BatchCall {
    BatchCall::new(
      call_id,
      name,
      true,
      true,
      true,
      Some(ToolKind::Workflow),
      Some(Concurrency::Unsafe),
    )
  }

  fn activity_tool(
    name: &str,
    concurrency: Concurrency,
    idempotency: Idempotency,
  ) -> super::super::catalog::SnapshotTool {
    snapshot_tool_for_loop_test(
      name,
      ToolKind::Activity,
      super::super::metadata::ConcurrencySpec::Static(concurrency),
      Some(idempotency),
      true,
    )
  }

  fn workflow_tool_snapshot(name: &str) -> super::super::catalog::SnapshotTool {
    snapshot_tool_for_loop_test(
      name,
      ToolKind::Workflow,
      super::super::metadata::ConcurrencySpec::Static(Concurrency::Unsafe),
      None,
      true,
    )
  }

  fn snapshot(tools: Vec<super::super::catalog::SnapshotTool>) -> ToolSnapshot {
    ToolSnapshot::from_tools_for_test(tools)
  }

  async fn run_plan(
    transport: &FakeTransport,
    plan: &mut BatchPlan,
    snapshot: &ToolSnapshot,
    dispatch: &WorkflowToolDispatch,
  ) -> Vec<Vec<BatchCallResult>> {
    let mut blocks = Vec::new();
    for index in 0..plan.blocks().len() {
      let block = PreparedBlock::prepare(
        index, plan, snapshot, "agent", "session", MESSAGE_ID,
      )
      .expect("planned block prepares");
      let expected_calls = plan
        .blocks()
        .get(index)
        .expect("planned block exists")
        .calls()
        .len();
      let results = execute_prepared_block(transport, dispatch, block)
        .await
        .expect("planned block executes");
      assert_eq!(
        results.len(),
        expected_calls,
        "every planned call has a terminal result"
      );
      plan.complete_block(index, &results);
      blocks.push(results);
    }
    blocks
  }

  #[tokio::test]
  async fn parallel_block_overlaps_and_waits_before_the_barrier() {
    let transport = FakeTransport::new();
    transport.state.set_yields("call-a", 1);
    transport.state.set_yields("call-b", 2);
    let snapshot = snapshot(vec![
      activity_tool("safe_a", Concurrency::Safe, Idempotency::Natural),
      activity_tool("safe_b", Concurrency::Safe, Idempotency::Natural),
      activity_tool("barrier_c", Concurrency::Unsafe, Idempotency::Natural),
      activity_tool("safe_d", Concurrency::Safe, Idempotency::Natural),
      activity_tool("safe_e", Concurrency::Safe, Idempotency::Natural),
    ]);
    let mut plan = BatchPlan::new(
      vec![
        safe_call("call-a", "safe_a"),
        safe_call("call-b", "safe_b"),
        unsafe_call("call-c", "barrier_c"),
        safe_call("call-d", "safe_d"),
        safe_call("call-e", "safe_e"),
      ],
      crate::ToolFailurePolicy::Continue,
    );

    let blocks = run_plan(
      &transport,
      &mut plan,
      &snapshot,
      &WorkflowToolDispatch::default(),
    )
    .await;

    assert_eq!(blocks.len(), 3);
    assert_eq!(transport.state.max_active.load(Ordering::SeqCst), 2);
    let events = transport.state.events();
    let position =
      |needle: &str| events.iter().position(|event| event == needle);
    assert!(position("start:call-a") < position("start:call-b"));
    assert!(position("end:call-a") < position("end:call-b"));
    assert!(position("end:call-b") < position("start:call-c"));
    assert!(position("end:call-c") < position("start:call-d"));
    assert!(position("start:call-d") < position("start:call-e"));
    assert!(
      blocks
        .iter()
        .flatten()
        .all(|result| result.status() == ToolResultStatus::Success)
    );
  }

  #[tokio::test]
  async fn parallel_results_keep_call_order_when_completion_is_reversed() {
    let transport = FakeTransport::new();
    transport.state.set_yields("call-a", 3);
    transport.state.set_yields("call-b", 1);
    transport
      .state
      .set_execute("call-a", ExecuteBehavior::Status(ToolResultStatus::Error));
    let snapshot = snapshot(vec![
      activity_tool("safe_a", Concurrency::Safe, Idempotency::Natural),
      activity_tool("safe_b", Concurrency::Safe, Idempotency::Natural),
    ]);
    let mut plan = BatchPlan::new(
      vec![safe_call("call-a", "safe_a"), safe_call("call-b", "safe_b")],
      crate::ToolFailurePolicy::Stop,
    );

    let blocks = run_plan(
      &transport,
      &mut plan,
      &snapshot,
      &WorkflowToolDispatch::default(),
    )
    .await;

    let events = transport.state.events();
    let position =
      |needle: &str| events.iter().position(|event| event == needle);
    assert!(position("end:call-b") < position("end:call-a"));
    let results = blocks.first().expect("one block");
    assert_eq!(
      results
        .iter()
        .map(|result| (result.call_index(), result.status()))
        .collect::<Vec<_>>(),
      vec![(0, ToolResultStatus::Error), (1, ToolResultStatus::Success)]
    );
    assert_eq!(
      plan.states(),
      [
        CallPlanState::Completed(ToolResultStatus::Error),
        CallPlanState::Completed(ToolResultStatus::Success),
      ]
    );
  }

  #[tokio::test]
  async fn single_call_batch_uses_the_same_block_path() {
    let transport = FakeTransport::new();
    let snapshot = snapshot(vec![activity_tool(
      "safe_a",
      Concurrency::Safe,
      Idempotency::Natural,
    )]);
    let mut plan = BatchPlan::new(
      vec![safe_call("call-a", "safe_a")],
      crate::ToolFailurePolicy::Continue,
    );
    assert_eq!(plan.blocks().len(), 1);
    let block = plan.blocks().first().expect("one planned block");
    assert_eq!(block.kind(), BatchBlockKind::Parallel);
    assert_eq!(block.calls(), [0]);

    let blocks = run_plan(
      &transport,
      &mut plan,
      &snapshot,
      &WorkflowToolDispatch::default(),
    )
    .await;

    assert_eq!(blocks.len(), 1);
    assert_eq!(transport.state.execute_count("call-a"), 1);
    assert_eq!(
      plan.state(0),
      Some(CallPlanState::Completed(ToolResultStatus::Success))
    );
  }

  #[tokio::test]
  async fn workflow_tool_is_a_sequential_barrier_with_only_a_decision() {
    let transport = FakeTransport::new();
    *transport.state.projection.lock().expect("projection lock") =
      ToolProjectionOutput::projection(json!({"flag": true}));
    let dispatch = workflow_dispatch();
    let snapshot = snapshot(vec![
      activity_tool("safe_a", Concurrency::Safe, Idempotency::Natural),
      activity_tool("safe_b", Concurrency::Safe, Idempotency::Natural),
      workflow_tool_snapshot("workflow_barrier"),
      activity_tool("barrier_c", Concurrency::Unsafe, Idempotency::Natural),
    ]);
    let mut plan = BatchPlan::new(
      vec![
        safe_call("call-a", "safe_a"),
        safe_call("call-b", "safe_b"),
        workflow_call("call-w", "workflow_barrier"),
        unsafe_call("call-c", "barrier_c"),
      ],
      crate::ToolFailurePolicy::Continue,
    );

    let blocks = run_plan(&transport, &mut plan, &snapshot, &dispatch).await;

    assert_eq!(blocks.len(), 3);
    assert_eq!(transport.state.max_active.load(Ordering::SeqCst), 2);
    let events = transport.state.events();
    let position =
      |needle: &str| events.iter().position(|event| event == needle);
    assert!(
      position("end:call-b") < position("read_projection:workflow_barrier")
    );
    assert!(position("materialize:call-w") < position("start:call-c"));
    assert!(
      position("read_projection:workflow_barrier")
        < position("materialize:call-w")
    );
    let (decision, rendered) = {
      let inputs = transport
        .state
        .materialize_inputs
        .lock()
        .expect("materialize inputs lock");
      let input = inputs.first().expect("one materialization input");
      let decision = input.decision().clone();
      let rendered = serde_json::to_string(input).expect("input serializes");
      drop(inputs);
      (decision, rendered)
    };
    assert_eq!(decision, json!({"approved": true}));
    assert!(!rendered.contains("\"flag\""));
    assert_eq!(
      plan.state(2),
      Some(CallPlanState::Completed(ToolResultStatus::Success))
    );
  }

  #[tokio::test]
  async fn parallel_failure_neither_cancels_members_nor_activates_policy() {
    let transport = FakeTransport::new();
    transport.state.set_execute(
      "call-a",
      ExecuteBehavior::Error(ToolActivityCallError::Exhausted),
    );
    let snapshot = snapshot(vec![
      activity_tool("safe_a", Concurrency::Safe, Idempotency::Natural),
      activity_tool("safe_b", Concurrency::Safe, Idempotency::Natural),
      activity_tool("barrier_c", Concurrency::Unsafe, Idempotency::Natural),
    ]);
    let mut plan = BatchPlan::new(
      vec![
        safe_call("call-a", "safe_a"),
        safe_call("call-b", "safe_b"),
        unsafe_call("call-c", "barrier_c"),
      ],
      crate::ToolFailurePolicy::Stop,
    );

    run_plan(
      &transport,
      &mut plan,
      &snapshot,
      &WorkflowToolDispatch::default(),
    )
    .await;

    let events = transport.state.events();
    let position =
      |needle: &str| events.iter().position(|event| event == needle);
    assert!(position("start:call-a").is_some());
    assert!(position("start:call-b").is_some());
    assert!(position("end:call-b").is_some());
    assert!(position("start:call-c").is_some());
    assert_eq!(transport.state.execute_count("call-c"), 1);
    assert_eq!(
      plan.state(0),
      Some(CallPlanState::Completed(ToolResultStatus::RetriesExhausted))
    );
    assert_eq!(
      plan.state(1),
      Some(CallPlanState::Completed(ToolResultStatus::Success))
    );
    assert_eq!(
      plan.state(2),
      Some(CallPlanState::Completed(ToolResultStatus::Success))
    );
    let reason = {
      let finalizations = transport
        .state
        .finalizations
        .lock()
        .expect("finalizations lock");
      assert_eq!(finalizations.len(), 1);
      finalizations.first().expect("one finalization").reason()
    };
    assert_eq!(reason, ToolFinalizationReason::RetriesExhausted);
  }

  #[rstest]
  #[case(crate::ToolFailurePolicy::Stop)]
  #[case(crate::ToolFailurePolicy::Continue)]
  #[tokio::test]
  async fn barrier_failure_policy_controls_later_calls(
    #[case] policy: crate::ToolFailurePolicy,
  ) {
    let transport = FakeTransport::new();
    transport
      .state
      .set_execute("call-a", ExecuteBehavior::Status(ToolResultStatus::Error));
    let snapshot = snapshot(vec![
      activity_tool("barrier_a", Concurrency::Unsafe, Idempotency::Natural),
      activity_tool("safe_b", Concurrency::Safe, Idempotency::Natural),
      activity_tool("safe_c", Concurrency::Safe, Idempotency::Natural),
    ]);
    let mut plan = BatchPlan::new(
      vec![
        unsafe_call("call-a", "barrier_a"),
        safe_call("call-b", "safe_b"),
        safe_call("call-c", "safe_c"),
      ],
      policy,
    );

    run_plan(
      &transport,
      &mut plan,
      &snapshot,
      &WorkflowToolDispatch::default(),
    )
    .await;

    match policy {
      crate::ToolFailurePolicy::Stop => {
        assert_eq!(transport.state.execute_count("call-b"), 0);
        assert_eq!(transport.state.execute_count("call-c"), 0);
        let reasons = {
          let finalizations = transport
            .state
            .finalizations
            .lock()
            .expect("finalizations lock");
          finalizations
            .iter()
            .map(ToolFinalizationInput::reason)
            .collect::<Vec<_>>()
        };
        assert_eq!(
          reasons,
          [
            ToolFinalizationReason::Omitted,
            ToolFinalizationReason::Omitted
          ]
        );
        assert_eq!(plan.state(1), Some(CallPlanState::Omitted));
        assert_eq!(plan.state(2), Some(CallPlanState::Omitted));
      }
      crate::ToolFailurePolicy::Continue => {
        assert_eq!(transport.state.execute_count("call-b"), 1);
        assert_eq!(transport.state.execute_count("call-c"), 1);
        assert_eq!(
          transport
            .state
            .finalizations
            .lock()
            .expect("finalizations lock")
            .len(),
          0
        );
      }
    }
  }

  #[rstest]
  #[case(
    ToolActivityCallError::Definite,
    ToolFinalizationReason::ToolFailed,
    ToolResultStatus::Error
  )]
  #[case(
    ToolActivityCallError::Exhausted,
    ToolFinalizationReason::RetriesExhausted,
    ToolResultStatus::RetriesExhausted
  )]
  #[tokio::test]
  async fn failed_execution_is_finalized_once_before_continuing(
    #[case] failure: ToolActivityCallError,
    #[case] expected_reason: ToolFinalizationReason,
    #[case] expected_status: ToolResultStatus,
  ) {
    let transport = FakeTransport::new();
    transport
      .state
      .set_execute("call-a", ExecuteBehavior::Error(failure));
    let snapshot = snapshot(vec![activity_tool(
      "barrier_a",
      Concurrency::Unsafe,
      Idempotency::Natural,
    )]);
    let mut plan = BatchPlan::new(
      vec![unsafe_call("call-a", "barrier_a")],
      crate::ToolFailurePolicy::Continue,
    );

    let blocks = run_plan(
      &transport,
      &mut plan,
      &snapshot,
      &WorkflowToolDispatch::default(),
    )
    .await;

    assert_eq!(transport.state.execute_count("call-a"), 1);
    let reason = {
      let finalizations = transport
        .state
        .finalizations
        .lock()
        .expect("finalizations lock");
      assert_eq!(finalizations.len(), 1);
      finalizations.first().expect("one finalization").reason()
    };
    assert_eq!(reason, expected_reason);
    assert_eq!(
      blocks
        .first()
        .and_then(|block| block.first())
        .expect("one block result")
        .status(),
      expected_status
    );
  }

  #[tokio::test]
  async fn failure_after_save_before_return_keeps_the_winner_without_reexecution()
   {
    let transport = FakeTransport::new();
    transport.state.set_execute(
      "call-a",
      ExecuteBehavior::Error(ToolActivityCallError::Exhausted),
    );
    transport.state.set_finalize(
      "call-a",
      FinalizeBehavior::Status(ToolResultStatus::Success),
    );
    let snapshot = snapshot(vec![activity_tool(
      "barrier_a",
      Concurrency::Unsafe,
      Idempotency::Natural,
    )]);
    let mut plan = BatchPlan::new(
      vec![unsafe_call("call-a", "barrier_a")],
      crate::ToolFailurePolicy::Continue,
    );

    let blocks = run_plan(
      &transport,
      &mut plan,
      &snapshot,
      &WorkflowToolDispatch::default(),
    )
    .await;

    assert_eq!(transport.state.execute_count("call-a"), 1);
    assert_eq!(
      transport
        .state
        .finalizations
        .lock()
        .expect("finalizations lock")
        .len(),
      1
    );
    assert_eq!(
      blocks
        .first()
        .and_then(|block| block.first())
        .expect("one block result")
        .status(),
      ToolResultStatus::Success
    );
    assert_eq!(
      plan.state(0),
      Some(CallPlanState::Completed(ToolResultStatus::Success))
    );
  }

  #[tokio::test]
  async fn transient_finalization_failure_retries_until_written() {
    let transport = FakeTransport::new();
    transport.state.set_execute(
      "call-a",
      ExecuteBehavior::Error(ToolActivityCallError::Exhausted),
    );
    transport.state.set_finalize(
      "call-a",
      FinalizeBehavior::Transient {
        failures: 2,
        then: ToolResultStatus::RetriesExhausted,
      },
    );
    let snapshot = snapshot(vec![activity_tool(
      "barrier_a",
      Concurrency::Unsafe,
      Idempotency::Natural,
    )]);
    let mut plan = BatchPlan::new(
      vec![unsafe_call("call-a", "barrier_a")],
      crate::ToolFailurePolicy::Continue,
    );

    let blocks = run_plan(
      &transport,
      &mut plan,
      &snapshot,
      &WorkflowToolDispatch::default(),
    )
    .await;

    assert_eq!(
      transport
        .state
        .finalization_attempts
        .lock()
        .expect("attempts lock")
        .get("call-a")
        .copied(),
      Some(3)
    );
    assert_eq!(
      blocks
        .first()
        .and_then(|block| block.first())
        .expect("one block result")
        .status(),
      ToolResultStatus::RetriesExhausted
    );
  }

  #[tokio::test]
  async fn non_idempotent_tool_failure_finalizes_from_the_start_marker_category()
   {
    let transport = FakeTransport::new();
    transport.state.set_execute(
      "call-a",
      ExecuteBehavior::Error(ToolActivityCallError::Definite),
    );
    let snapshot = snapshot(vec![snapshot_tool_for_loop_test(
      "once_a",
      ToolKind::Activity,
      super::super::metadata::ConcurrencySpec::Static(Concurrency::Unsafe),
      Some(Idempotency::None),
      true,
    )]);
    let mut plan = BatchPlan::new(
      vec![unsafe_call("call-a", "once_a")],
      crate::ToolFailurePolicy::Continue,
    );

    assert_eq!(transport.state.execute_count("call-a"), 0);
    run_plan(
      &transport,
      &mut plan,
      &snapshot,
      &WorkflowToolDispatch::default(),
    )
    .await;

    assert_eq!(transport.state.execute_count("call-a"), 1);
    let executions =
      transport.state.executions.lock().expect("executions lock");
    assert_eq!(
      executions.first().and_then(|(_, attempts)| *attempts),
      Some(1)
    );
    let reason = {
      let finalizations = transport
        .state
        .finalizations
        .lock()
        .expect("finalizations lock");
      assert_eq!(finalizations.len(), 1);
      finalizations.first().expect("one finalization").reason()
    };
    assert_eq!(reason, ToolFinalizationReason::NonIdempotentFailure);
  }

  #[tokio::test]
  async fn workflow_control_failure_is_finalized_as_a_brief_status() {
    let transport = FakeTransport::new();
    *transport
      .state
      .projection_error
      .lock()
      .expect("projection error lock") = true;
    let snapshot = snapshot(vec![workflow_tool_snapshot("workflow_barrier")]);
    let mut plan = BatchPlan::new(
      vec![workflow_call("call-w", "workflow_barrier")],
      crate::ToolFailurePolicy::Continue,
    );

    let blocks =
      run_plan(&transport, &mut plan, &snapshot, &workflow_dispatch()).await;

    assert_eq!(
      blocks
        .first()
        .and_then(|block| block.first())
        .expect("one block result")
        .status(),
      ToolResultStatus::Error
    );
    let reason = {
      let finalizations = transport
        .state
        .finalizations
        .lock()
        .expect("finalizations lock");
      assert_eq!(finalizations.len(), 1);
      finalizations.first().expect("one finalization").reason()
    };
    assert_eq!(reason, ToolFinalizationReason::ToolFailed);
    assert_eq!(
      transport
        .state
        .materialize_inputs
        .lock()
        .expect("materialize inputs lock")
        .len(),
      0
    );
  }

  #[tokio::test]
  async fn rejected_workflow_projection_finalizes_semantically_without_materializing()
   {
    let transport = FakeTransport::new();
    *transport.state.projection.lock().expect("projection lock") =
      ToolProjectionOutput::rejected(ToolFinalizationReason::InvalidArguments);
    let snapshot = snapshot(vec![workflow_tool_snapshot("workflow_barrier")]);
    let mut plan = BatchPlan::new(
      vec![workflow_call("call-w", "workflow_barrier")],
      crate::ToolFailurePolicy::Continue,
    );

    let blocks =
      run_plan(&transport, &mut plan, &snapshot, &workflow_dispatch()).await;

    assert_eq!(
      blocks
        .first()
        .and_then(|block| block.first())
        .expect("one block result")
        .status(),
      ToolResultStatus::Error
    );
    assert_eq!(
      *transport
        .state
        .control_finalize_reason
        .lock()
        .expect("control finalize reason lock"),
      Some(ToolFinalizationReason::InvalidArguments)
    );
    assert_eq!(
      transport
        .state
        .materialize_inputs
        .lock()
        .expect("materialize inputs lock")
        .len(),
      0
    );
  }
}
