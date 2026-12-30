//! Platform-local tool registry: descriptors, Rig definitions, and instances.
//!
//! A tool implementation is registered once on the platform builder. During
//! platform construction, the registry validates its metadata, derives its
//! Rig definition and schema, derives workflow projections, and keeps the
//! constructed instance shared behind an `Arc`. The registry is never part of
//! a run snapshot and never reaches workflow code: only the worker resolves
//! an instance, checking the canonical name and major fixed for the call.
//!
//! # Behavior
//!
//! Registration rejects duplicate canonical names and conflicting majors at
//! construction time.
//!
//! # Limits
//!
//! There is no selection between majors or automatic version resolution; a
//! compiled implementation has exactly one major.
//!
//! # Design decisions
//!
//! - **Decision: Descriptors and instances are separate.** The descriptor
//!   (name, version, kind, small metadata, and concurrency classifier) is
//!   safe to copy into a run snapshot and reason about in the deterministic
//!   workflow. The constructed instance holds clients and connections, exists
//!   only in the worker, and is shared through an `Arc` between every agent
//!   and skill that declares the tool. Keeping them apart lets the workflow
//!   plan and validate without serializing client state into Event History,
//!   and lets one construction serve every consumer instead of rebuilding a
//!   client per declaration. Rejected: a combined registry/instance type,
//!   because it would either leak Temporal-unsafe values into the workflow or
//!   force a new instance per agent. Affects: snapshots, workflow state, and
//!   worker resolution.

#![expect(
  clippy::redundant_pub_crate,
  reason = "submodules stay private and their items are never re-exported"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use rig_core::completion::ToolDefinition;
use serde_json::Value;
use thiserror::Error;

use super::definition::{
  ArgumentError, DefinitionError, ProjectionSpec, RigToolDefinition,
  activity_definition, validate_and_decode, workflow_definition,
};
use super::descriptor::{CanonicalName, Major, ToolDescriptor, Version};
use super::implementation::{
  ActivityTool, ToolContext, ToolFailure, ToolInfrastructureError, WorkflowTool,
};
use super::metadata::{Concurrency, ToolKind};

/// Errors reported while constructing or resolving tool registrations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum RegistryError {
  /// A tool definition could not be assembled from its metadata and types.
  #[error(transparent)]
  Definition(#[from] DefinitionError),
  /// Two implementations registered the same canonical tool name.
  #[error("duplicate tool registration for `{name}`")]
  DuplicateName {
    /// The duplicated canonical name.
    name: String,
  },
  /// Two implementations registered different majors under one name.
  #[error("tool `{name}` registers conflicting majors {first} and {second}")]
  MajorConflict {
    /// The conflicting canonical name.
    name: String,
    /// The first registered major.
    first: Major,
    /// The newly registered major.
    second: Major,
  },
  /// A snapshot or call names a tool not registered in this binary.
  #[error("tool `{name}` is not registered")]
  UnknownTool {
    /// The missing canonical name.
    name: String,
  },
  /// The registered tool's major does not satisfy the snapshot requirement.
  #[error(
    "tool `{name}` has compiled major {compiled}, expected major {expected}"
  )]
  MajorMismatch {
    /// The resolved canonical name.
    name: String,
    /// The required major.
    expected: Major,
    /// The compiled major.
    compiled: Major,
  },
  /// The compiled version differs from the version frozen in the snapshot.
  #[error(
    "tool `{name}` has compiled version {compiled}, snapshot requires \
     {expected}"
  )]
  VersionMismatch {
    /// The resolved canonical name.
    name: String,
    /// The version frozen in the snapshot.
    expected: Version,
    /// The version compiled in this binary.
    compiled: Version,
  },
}

/// A tool implementation waiting to be validated and built at platform build.
pub(crate) trait PendingTool: Send + Sync {
  /// Builds one registered tool from this implementation.
  fn build(&self) -> Result<RegisteredTool, DefinitionError>;
}

/// Wraps a constructed activity tool as a pending registration.
pub(crate) fn activity_pending<T: ActivityTool>(
  tool: T,
) -> Arc<dyn PendingTool> {
  Arc::new(PendingActivity {
    tool: Arc::new(tool),
  })
}

/// Wraps a constructed workflow tool as a pending registration.
pub(crate) fn workflow_pending<T: WorkflowTool>(
  tool: T,
) -> Arc<dyn PendingTool> {
  Arc::new(PendingWorkflow {
    tool: Arc::new(tool),
  })
}

/// Type-erased deterministic decision function of a workflow tool.
pub(crate) type WorkflowDecisionFn =
  fn(Value) -> Result<Value, InvocationError>;

fn decide_workflow<T: WorkflowTool>(
  view: Value,
) -> Result<Value, InvocationError> {
  let view = serde_json::from_value::<T::View>(view).map_err(|error| {
    InvocationError::Argument(ArgumentError::Decode {
      message: error.to_string(),
    })
  })?;
  let decision = T::decide(view);
  serde_json::to_value(&decision)
    .map_err(|error| InvocationError::Serialization(error.to_string()))
}

struct PendingActivity<T: ActivityTool> {
  tool: Arc<T>,
}

impl<T: ActivityTool> PendingTool for PendingActivity<T> {
  fn build(&self) -> Result<RegisteredTool, DefinitionError> {
    let (descriptor, definition) = activity_definition::<T>()?;
    let implementation: Arc<dyn ToolImplementation> =
      Arc::new(ActivityInstance {
        tool: Arc::clone(&self.tool),
      });
    Ok(RegisteredTool {
      descriptor,
      definition,
      implementation,
      workflow_decision: None,
    })
  }
}

struct PendingWorkflow<T: WorkflowTool> {
  tool: Arc<T>,
}

impl<T: WorkflowTool> PendingTool for PendingWorkflow<T> {
  fn build(&self) -> Result<RegisteredTool, DefinitionError> {
    let (descriptor, definition, projection) = workflow_definition::<T>()?;
    let implementation: Arc<dyn ToolImplementation> =
      Arc::new(WorkflowInstance {
        tool: Arc::clone(&self.tool),
        projection,
      });
    Ok(RegisteredTool {
      descriptor,
      definition,
      implementation,
      workflow_decision: Some(decide_workflow::<T>),
    })
  }
}

/// Type-erased result of invoking a tool implementation.
#[derive(Debug)]
pub(crate) enum ToolInvocationOutcome {
  /// Successful output, serialized completely for storage.
  Success(String),
  /// Semantic error, serialized completely for storage.
  SemanticError(String),
  /// Infrastructure failure, propagated to Temporal for retry.
  Infrastructure(ToolInfrastructureError),
}

/// Failure before a tool implementation produced a semantic outcome.
#[derive(Debug)]
pub(crate) enum InvocationError {
  /// Stored arguments did not satisfy the tool schema.
  Argument(ArgumentError),
  /// A workflow tool decision did not decode into its declared type.
  Decision(String),
  /// A semantic result could not be serialized for storage.
  Serialization(String),
  /// The registered implementation does not support this operation.
  Unsupported,
}

impl std::fmt::Display for InvocationError {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Argument(error) => write!(formatter, "{error}"),
      Self::Decision(message) => {
        write!(formatter, "decision could not be decoded: {message}")
      }
      Self::Serialization(message) => {
        write!(formatter, "result could not be serialized: {message}")
      }
      Self::Unsupported => {
        formatter.write_str("operation is not supported by this tool kind")
      }
    }
  }
}

impl std::error::Error for InvocationError {}

/// Type-erased behavior needed by definition, validation, and execution.
#[async_trait]
#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "projection is an optional implementation hook used by workflow tools"
  )
)]
trait ToolImplementation: Send + Sync {
  /// Validates and decodes stored arguments against the tool schema.
  fn validate_arguments(
    &self,
    schema: &Value,
    args: &Value,
  ) -> Result<(), ArgumentError>;

  /// Classifies one call from its stored arguments for a dynamic tool.
  fn classify(
    &self,
    _schema: &Value,
    _args: &Value,
  ) -> Result<Concurrency, InvocationError> {
    Err(InvocationError::Unsupported)
  }

  /// Returns the workflow projection, if this is a workflow tool.
  fn projection(&self) -> Option<&ProjectionSpec> {
    None
  }

  /// Executes an activity tool call with typed arguments.
  async fn activity_call(
    &self,
    _schema: &Value,
    _context: &ToolContext,
    _args: &Value,
  ) -> Result<ToolInvocationOutcome, InvocationError> {
    Err(InvocationError::Unsupported)
  }

  /// Projects and validates the bounded view of a workflow tool call.
  fn project_view(&self, _args: &Value) -> Result<Value, InvocationError> {
    Err(InvocationError::Unsupported)
  }

  /// Materializes a workflow tool result from full arguments and a decision.
  async fn materialize(
    &self,
    _schema: &Value,
    _context: &ToolContext,
    _args: &Value,
    _decision: &Value,
  ) -> Result<ToolInvocationOutcome, InvocationError> {
    Err(InvocationError::Unsupported)
  }
}

struct ActivityInstance<T: ActivityTool> {
  tool: Arc<T>,
}

#[async_trait]
impl<T: ActivityTool> ToolImplementation for ActivityInstance<T> {
  fn validate_arguments(
    &self,
    schema: &Value,
    args: &Value,
  ) -> Result<(), ArgumentError> {
    validate_and_decode::<T::Args>(schema, args).map(|_| ())
  }

  fn classify(
    &self,
    schema: &Value,
    args: &Value,
  ) -> Result<Concurrency, InvocationError> {
    let args = validate_and_decode::<T::Args>(schema, args)
      .map_err(InvocationError::Argument)?;
    Ok(T::classify(&args))
  }

  async fn activity_call(
    &self,
    schema: &Value,
    context: &ToolContext,
    args: &Value,
  ) -> Result<ToolInvocationOutcome, InvocationError> {
    let args = validate_and_decode::<T::Args>(schema, args)
      .map_err(InvocationError::Argument)?;
    match self.tool.call(context, args).await {
      Ok(output) => serde_json::to_string(&output)
        .map(ToolInvocationOutcome::Success)
        .map_err(|error| InvocationError::Serialization(error.to_string())),
      Err(ToolFailure::Semantic(error)) => serde_json::to_string(&error)
        .map(ToolInvocationOutcome::SemanticError)
        .map_err(|error| InvocationError::Serialization(error.to_string())),
      Err(ToolFailure::Infrastructure(error)) => {
        Ok(ToolInvocationOutcome::Infrastructure(error))
      }
    }
  }
}

struct WorkflowInstance<T: WorkflowTool> {
  tool: Arc<T>,
  projection: ProjectionSpec,
}

#[async_trait]
impl<T: WorkflowTool> ToolImplementation for WorkflowInstance<T> {
  fn validate_arguments(
    &self,
    schema: &Value,
    args: &Value,
  ) -> Result<(), ArgumentError> {
    validate_and_decode::<T::Args>(schema, args).map(|_| ())
  }

  fn projection(&self) -> Option<&ProjectionSpec> {
    Some(&self.projection)
  }

  fn project_view(&self, args: &Value) -> Result<Value, InvocationError> {
    let projected = self
      .projection
      .project(args)
      .map_err(InvocationError::Argument)?;
    validate_and_decode::<T::View>(self.projection.view_schema(), &projected)
      .map_err(InvocationError::Argument)?;
    Ok(projected)
  }

  async fn materialize(
    &self,
    schema: &Value,
    context: &ToolContext,
    args: &Value,
    decision: &Value,
  ) -> Result<ToolInvocationOutcome, InvocationError> {
    let args = validate_and_decode::<T::Args>(schema, args)
      .map_err(InvocationError::Argument)?;
    let decision = serde_json::from_value::<T::Decision>(decision.clone())
      .map_err(|error| InvocationError::Decision(error.to_string()))?;
    match self.tool.materialize(context, args, decision).await {
      Ok(output) => serde_json::to_string(&output)
        .map(ToolInvocationOutcome::Success)
        .map_err(|error| InvocationError::Serialization(error.to_string())),
      Err(ToolFailure::Semantic(error)) => serde_json::to_string(&error)
        .map(ToolInvocationOutcome::SemanticError)
        .map_err(|error| InvocationError::Serialization(error.to_string())),
      Err(ToolFailure::Infrastructure(error)) => {
        Ok(ToolInvocationOutcome::Infrastructure(error))
      }
    }
  }
}

/// One validated tool definition together with its shared worker instance.
pub(crate) struct RegisteredTool {
  descriptor: ToolDescriptor,
  definition: RigToolDefinition,
  implementation: Arc<dyn ToolImplementation>,
  workflow_decision: Option<WorkflowDecisionFn>,
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "registered-tool accessors support registry diagnostics and tests"
  )
)]
impl RegisteredTool {
  /// Returns the workflow-safe descriptor.
  pub(crate) const fn descriptor(&self) -> &ToolDescriptor {
    &self.descriptor
  }

  /// Returns the Rig definition announced to the model.
  pub(crate) const fn definition(&self) -> &RigToolDefinition {
    &self.definition
  }

  /// Returns the announced Rig definition with skill hints when present.
  pub(crate) fn announced_definition(
    &self,
    skill_hints: &[&str],
  ) -> ToolDefinition {
    let mut definition = self.definition.definition().clone();
    if !skill_hints.is_empty() {
      definition.description = format!(
        "{}\n\nRequired skills: {}",
        definition.description,
        skill_hints.join(", ")
      );
    }
    definition
  }

  /// Validates and decodes arguments using the announced schema.
  pub(crate) fn validate_arguments(
    &self,
    args: &Value,
  ) -> Result<(), ArgumentError> {
    self
      .implementation
      .validate_arguments(self.definition.parameters(), args)
  }

  /// Returns the bounded workflow projection, when applicable.
  pub(crate) fn projection(&self) -> Option<&ProjectionSpec> {
    self.implementation.projection()
  }

  /// Returns the pure deterministic decision function of a workflow tool.
  pub(crate) const fn workflow_decision(&self) -> Option<WorkflowDecisionFn> {
    self.workflow_decision
  }

  /// Classifies stored arguments of a dynamic activity tool.
  pub(crate) fn classify(
    &self,
    args: &Value,
  ) -> Result<Concurrency, InvocationError> {
    self
      .implementation
      .classify(self.definition.parameters(), args)
  }

  /// Returns the tool execution kind.
  pub(crate) const fn kind(&self) -> ToolKind {
    self.descriptor.kind()
  }

  /// Executes an activity tool call through the registered instance.
  pub(crate) async fn activity_call(
    &self,
    context: &ToolContext,
    args: &Value,
  ) -> Result<ToolInvocationOutcome, InvocationError> {
    self
      .implementation
      .activity_call(self.definition.parameters(), context, args)
      .await
  }

  /// Projects a workflow tool call into its validated bounded view.
  pub(crate) fn project_view(
    &self,
    args: &Value,
  ) -> Result<Value, InvocationError> {
    self.implementation.project_view(args)
  }

  /// Materializes a workflow tool result through the registered instance.
  pub(crate) async fn materialize(
    &self,
    context: &ToolContext,
    args: &Value,
    decision: &Value,
  ) -> Result<ToolInvocationOutcome, InvocationError> {
    self
      .implementation
      .materialize(self.definition.parameters(), context, args, decision)
      .await
  }
}

/// Registry of the binary's constructed tool implementations.
#[derive(Clone, Default)]
pub(crate) struct ToolRegistry {
  entries: BTreeMap<String, Arc<RegisteredTool>>,
  pending: Vec<Arc<dyn PendingTool>>,
}

impl std::fmt::Debug for ToolRegistry {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter
      .debug_struct("ToolRegistry")
      .field("entries", &self.entries.keys().collect::<Vec<_>>())
      .field("pending", &self.pending.len())
      .finish()
  }
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "registry accessors support diagnostics and tests"
  )
)]
impl ToolRegistry {
  /// Creates an empty ready registry.
  pub(crate) fn new() -> Self {
    Self::default()
  }

  /// Queues one implementation to be built when the platform is built.
  pub(crate) fn push_pending(&mut self, pending: Arc<dyn PendingTool>) {
    self.pending.push(pending);
  }

  /// Builds every pending implementation and inserts it by canonical name.
  ///
  /// Calling this again after a successful build is a no-op because the
  /// pending list has been drained, so a platform clone never reconstructs a
  /// tool instance.
  pub(crate) fn finalize(&mut self) -> Result<(), RegistryError> {
    let pending = std::mem::take(&mut self.pending);
    for implementation in pending {
      let tool = implementation.build()?;
      self.insert(tool)?;
    }
    Ok(())
  }

  /// Resolves a tool by name and checks the required major before dispatch.
  pub(crate) fn resolve(
    &self,
    name: &CanonicalName,
    expected_major: Major,
  ) -> Result<&Arc<RegisteredTool>, RegistryError> {
    let Some(tool) = self.entries.get(name.as_str()) else {
      return Err(RegistryError::UnknownTool {
        name: name.as_str().to_owned(),
      });
    };
    let compiled = tool.descriptor.version().major();
    if compiled != expected_major {
      return Err(RegistryError::MajorMismatch {
        name: name.as_str().to_owned(),
        expected: expected_major,
        compiled,
      });
    }
    Ok(tool)
  }

  /// Looks up a registered tool by canonical name.
  pub(crate) fn get(&self, name: &str) -> Option<&Arc<RegisteredTool>> {
    self.entries.get(name)
  }

  /// Returns the number of registered entries.
  pub(crate) fn len(&self) -> usize {
    self.entries.len()
  }

  /// Iterates registered tools in deterministic canonical name order.
  pub(crate) fn tools(
    &self,
  ) -> impl Iterator<Item = (&str, &Arc<RegisteredTool>)> {
    self
      .entries
      .iter()
      .map(|(name, tool)| (name.as_str(), tool))
  }

  fn insert(&mut self, tool: RegisteredTool) -> Result<(), RegistryError> {
    let name = tool.descriptor.name().as_str().to_owned();
    let version = tool.descriptor.version();
    if let Some(existing) = self.entries.get(&name) {
      let existing_version = existing.descriptor.version();
      if existing_version.major() != version.major() {
        return Err(RegistryError::MajorConflict {
          name,
          first: existing_version.major(),
          second: version.major(),
        });
      }
      return Err(RegistryError::DuplicateName { name });
    }
    self.entries.insert(name, Arc::new(tool));
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};
  use std::time::Duration;

  use schemars::JsonSchema;
  use serde::{Deserialize, Serialize};

  use super::*;
  use crate::tools::metadata::ConcurrencySpec;
  use crate::tools::{
    Idempotency, activity_tool, definition::schema_for, workflow_tool,
  };

  #[derive(Debug, Deserialize, JsonSchema)]
  struct SearchArgs {
    query: String,
  }

  #[derive(Debug, Serialize)]
  struct SearchOutput {
    found: bool,
  }

  #[derive(Debug, Serialize)]
  struct SearchError;

  struct SearchTool;

  #[activity_tool(
    name = "search",
    version = "1.4.2",
    description = "Search indexed documents.",
    timeout = "5s",
    total_timeout = "30s",
    heartbeat = "2s",
    max_output = "8KiB",
    retries = 3,
    idempotency = "key",
    concurrency = safe
  )]
  impl ActivityTool for SearchTool {
    type Args = SearchArgs;
    type Output = SearchOutput;
    type Error = SearchError;

    async fn call(
      &self,
      ctx: &ToolContext,
      args: SearchArgs,
    ) -> Result<SearchOutput, ToolFailure<SearchError>> {
      ctx.heartbeat().await?;
      Ok(SearchOutput {
        found: !args.query.is_empty(),
      })
    }
  }

  fn classify_search(args: &SearchArgs) -> Concurrency {
    if args.query.starts_with("private:") {
      Concurrency::Unsafe
    } else {
      Concurrency::Safe
    }
  }

  struct ClassifiedSearchTool;

  #[activity_tool(
    name = "classified_search",
    version = "1.0.0",
    description = "Search with a classifier.",
    idempotency = "natural",
    concurrency = classify_search
  )]
  impl ActivityTool for ClassifiedSearchTool {
    type Args = SearchArgs;
    type Output = SearchOutput;
    type Error = SearchError;

    async fn call(
      &self,
      ctx: &ToolContext,
      args: SearchArgs,
    ) -> Result<SearchOutput, ToolFailure<SearchError>> {
      ctx.heartbeat().await?;
      Ok(SearchOutput {
        found: !args.query.is_empty(),
      })
    }
  }

  fn dynamic_timeout() -> Duration {
    Duration::from_secs(7)
  }

  fn dynamic_retries() -> u32 {
    2
  }

  struct DynamicTool;

  #[activity_tool(
    name = "dynamic",
    version = "1.0.0",
    description = "Dynamic metadata.",
    timeout = dynamic_timeout,
    retries = dynamic_retries,
    idempotency = "natural",
    concurrency = safe
  )]
  impl ActivityTool for DynamicTool {
    type Args = SearchArgs;
    type Output = SearchOutput;
    type Error = SearchError;

    async fn call(
      &self,
      ctx: &ToolContext,
      _args: SearchArgs,
    ) -> Result<SearchOutput, ToolFailure<SearchError>> {
      ctx.heartbeat().await?;
      Ok(SearchOutput { found: false })
    }
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  #[expect(
    dead_code,
    reason = "the schema is built from field names, not values"
  )]
  struct InvoiceArgs {
    invoice_id: String,
    lines: Vec<String>,
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  struct InvoiceView {
    invoice_id: String,
  }

  #[derive(Debug, Serialize, Deserialize)]
  struct InvoiceDecision {
    requires_approval: bool,
  }

  #[derive(Debug, Serialize)]
  struct InvoiceReport {
    total: usize,
  }

  #[derive(Debug, Serialize)]
  struct InvoiceError;

  struct InvoiceTool;

  #[workflow_tool(
    name = "invoice_review",
    version = "2.1.0",
    description = "Review an invoice.",
    max_output = "32KiB"
  )]
  impl WorkflowTool for InvoiceTool {
    type Args = InvoiceArgs;
    type View = InvoiceView;
    type Decision = InvoiceDecision;
    type Output = InvoiceReport;
    type Error = InvoiceError;

    fn decide(view: InvoiceView) -> InvoiceDecision {
      InvoiceDecision {
        requires_approval: view.invoice_id.starts_with("VIP-"),
      }
    }

    fn materialize(
      &self,
      _ctx: &ToolContext,
      args: InvoiceArgs,
      _decision: InvoiceDecision,
    ) -> impl Future<Output = Result<InvoiceReport, ToolFailure<InvoiceError>>> + Send
    {
      std::future::ready(Ok(InvoiceReport {
        total: args.lines.len(),
      }))
    }
  }

  fn build(
    pending: Vec<Arc<dyn PendingTool>>,
  ) -> Result<ToolRegistry, RegistryError> {
    let mut registry = ToolRegistry::new();
    for tool in pending {
      registry.push_pending(tool);
    }
    registry.finalize()?;
    Ok(registry)
  }

  #[test]
  fn activity_descriptor_carries_declared_metadata() {
    let registry =
      build(vec![activity_pending(SearchTool)]).expect("tool registers");
    let tool = registry.get("search").expect("search is registered");
    let descriptor = tool.descriptor();

    assert_eq!(descriptor.name().as_str(), "search");
    assert_eq!(descriptor.version().to_string(), "1.4.2");
    assert_eq!(descriptor.description(), "Search indexed documents.");
    assert_eq!(descriptor.kind(), ToolKind::Activity);
    assert_eq!(descriptor.metadata().idempotency(), Some(Idempotency::Key));
    assert_eq!(
      descriptor.metadata().concurrency(),
      ConcurrencySpec::Static(Concurrency::Safe)
    );
    assert_eq!(
      descriptor.metadata().timeout(),
      Some(Duration::from_secs(5))
    );
    assert_eq!(
      descriptor.metadata().total_timeout(),
      Some(Duration::from_secs(30))
    );
    assert_eq!(
      descriptor.metadata().heartbeat(),
      Some(Duration::from_secs(2))
    );
    assert_eq!(descriptor.metadata().max_output(), Some(8 * 1024));
    assert_eq!(descriptor.metadata().retries(), Some(3));
    assert_eq!(tool.definition().parameters(), &schema_for::<SearchArgs>());
  }

  #[test]
  fn activity_metadata_may_be_omitted_and_dynamic_paths_are_evaluated() {
    let class_registry = build(vec![activity_pending(ClassifiedSearchTool)])
      .expect("tool registers");
    let class_tool = class_registry
      .get("classified_search")
      .expect("tool is registered");
    assert_eq!(
      class_tool.descriptor().metadata().concurrency(),
      ConcurrencySpec::Classified
    );
    assert_eq!(class_tool.descriptor().metadata().timeout(), None);
    assert_eq!(
      ClassifiedSearchTool::classify(&SearchArgs {
        query: "public".to_owned(),
      }),
      Concurrency::Safe
    );
    assert_eq!(
      ClassifiedSearchTool::classify(&SearchArgs {
        query: "private:secret".to_owned(),
      }),
      Concurrency::Unsafe
    );

    let dynamic_registry =
      build(vec![activity_pending(DynamicTool)]).expect("tool registers");
    let dynamic_tool = dynamic_registry.get("dynamic").expect("registered");
    assert_eq!(
      dynamic_tool.descriptor().metadata().timeout(),
      Some(Duration::from_secs(7))
    );
    assert_eq!(dynamic_tool.descriptor().metadata().retries(), Some(2));
    assert_eq!(dynamic_tool.descriptor().metadata().max_output(), None);
  }

  #[test]
  fn workflow_descriptor_and_projection_follow_the_view_type() {
    let registry = build(vec![workflow_pending(InvoiceTool)])
      .expect("workflow tool registers");
    let tool = registry.get("invoice_review").expect("registered");
    let descriptor = tool.descriptor();

    assert_eq!(descriptor.kind(), ToolKind::Workflow);
    assert_eq!(descriptor.version().to_string(), "2.1.0");
    assert_eq!(descriptor.metadata().max_output(), Some(32 * 1024));
    assert_eq!(descriptor.metadata().timeout(), None);
    assert_eq!(descriptor.metadata().retries(), None);
    assert_eq!(
      descriptor.metadata().concurrency(),
      ConcurrencySpec::Static(Concurrency::Unsafe)
    );

    let projection = tool.projection().expect("workflow has projection");
    let selectors: Vec<&str> = projection
      .selectors()
      .iter()
      .map(super::super::definition::ProjectionSelector::pointer)
      .collect();
    assert_eq!(selectors, vec!["/invoice_id"]);
    assert_eq!(
      projection.max_bytes(),
      crate::tools::definition::PROJECTION_MAX_BYTES
    );
  }

  struct ConflictFirst;
  struct ConflictDuplicate;
  struct ConflictMajor;

  #[activity_tool(
    name = "conflict",
    version = "1.0.0",
    description = "First.",
    idempotency = "natural",
    concurrency = safe
  )]
  impl ActivityTool for ConflictFirst {
    type Args = SearchArgs;
    type Output = SearchOutput;
    type Error = SearchError;

    async fn call(
      &self,
      ctx: &ToolContext,
      _args: SearchArgs,
    ) -> Result<SearchOutput, ToolFailure<SearchError>> {
      ctx.heartbeat().await?;
      Ok(SearchOutput { found: false })
    }
  }

  #[activity_tool(
    name = "conflict",
    version = "1.1.0",
    description = "Duplicate.",
    idempotency = "natural",
    concurrency = safe
  )]
  impl ActivityTool for ConflictDuplicate {
    type Args = SearchArgs;
    type Output = SearchOutput;
    type Error = SearchError;

    async fn call(
      &self,
      ctx: &ToolContext,
      _args: SearchArgs,
    ) -> Result<SearchOutput, ToolFailure<SearchError>> {
      ctx.heartbeat().await?;
      Ok(SearchOutput { found: false })
    }
  }

  #[activity_tool(
    name = "conflict",
    version = "2.0.0",
    description = "Major conflict.",
    idempotency = "natural",
    concurrency = safe
  )]
  impl ActivityTool for ConflictMajor {
    type Args = SearchArgs;
    type Output = SearchOutput;
    type Error = SearchError;

    async fn call(
      &self,
      ctx: &ToolContext,
      _args: SearchArgs,
    ) -> Result<SearchOutput, ToolFailure<SearchError>> {
      ctx.heartbeat().await?;
      Ok(SearchOutput { found: false })
    }
  }

  #[test]
  fn duplicate_registrations_fail_at_platform_build() {
    let error = build(vec![
      activity_pending(ConflictFirst),
      activity_pending(ConflictDuplicate),
    ])
    .expect_err("duplicate registrations fail");

    assert!(matches!(error, RegistryError::DuplicateName { .. }));
  }

  #[test]
  fn conflicting_majors_fail_at_platform_build() {
    let error = build(vec![
      activity_pending(ConflictFirst),
      activity_pending(ConflictMajor),
    ])
    .expect_err("conflicting majors fail");

    assert!(matches!(error, RegistryError::MajorConflict { .. }));
  }

  #[test]
  fn resolve_checks_name_and_major_before_dispatch() {
    let registry =
      build(vec![activity_pending(SearchTool)]).expect("tool registers");
    let name = CanonicalName::parse("search").expect("valid");
    let first = registry
      .resolve(&name, Major::new(1))
      .expect("major one resolves");
    let second = registry
      .resolve(&name, Major::new(1))
      .expect("same resolve");
    assert!(Arc::ptr_eq(first, second));

    assert!(matches!(
      registry.resolve(&name, Major::new(2)),
      Err(RegistryError::MajorMismatch { .. })
    ));
    let missing = CanonicalName::parse("missing").expect("valid");
    assert!(matches!(
      registry.resolve(&missing, Major::new(1)),
      Err(RegistryError::UnknownTool { .. })
    ));
  }

  #[test]
  fn registered_descriptors_validate_arguments_with_the_same_schema() {
    let registry =
      build(vec![activity_pending(SearchTool)]).expect("tool registers");
    let tool = registry.get("search").expect("registered");

    tool
      .validate_arguments(&serde_json::json!({"query": "hello"}))
      .expect("valid arguments pass");
    let error = tool
      .validate_arguments(&serde_json::json!({"query": 3}))
      .expect_err("invalid arguments fail");
    assert!(matches!(error, ArgumentError::Schema { .. }));
  }

  #[test]
  fn pending_tool_is_built_once_and_finalize_is_idempotent() {
    struct CountingPending {
      inner: Arc<dyn PendingTool>,
      builds: Arc<AtomicUsize>,
    }

    impl PendingTool for CountingPending {
      fn build(&self) -> Result<RegisteredTool, DefinitionError> {
        self.builds.fetch_add(1, Ordering::SeqCst);
        self.inner.build()
      }
    }

    let builds = Arc::new(AtomicUsize::new(0));
    let pending = Arc::new(CountingPending {
      inner: activity_pending(SearchTool),
      builds: Arc::clone(&builds),
    });
    let mut registry = ToolRegistry::new();
    registry.push_pending(pending);
    registry.finalize().expect("finalize succeeds");
    registry.finalize().expect("second finalize is a no-op");

    assert_eq!(builds.load(Ordering::SeqCst), 1);
    assert_eq!(registry.len(), 1);
  }
}
