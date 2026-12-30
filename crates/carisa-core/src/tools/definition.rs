//! Rig definition, typed argument validation, and workflow projection bounds.
//!
//! A tool's model-facing definition is built once from its descriptor and the
//! `JsonSchema` of its `Args` type through Rig's schema and validation
//! adapters.
//!
//! # Behavior
//!
//! ## Tool definitions
//!
//! The announced schema, schema validation, and typed decoding all use that
//! same derivation, so the model contract cannot drift from the Rust arguments
//! type. Rig is used only for description, schema, and validation; its
//! `ToolSet` and execution loop are never involved.
//!
//! ## Workflow views
//!
//! Workflow views are also derived from their Rust type. The declared object
//! fields become bounded JSON-pointer selectors, and the projected value is
//! validated against the view schema and decoded into the typed view before
//! deterministic decision logic sees it. The full arguments stay in storage.
//!
//! # Limits
//!
//! A workflow view may declare at most 64 selectors. Projected views and
//! workflow decisions are each bounded to 4 KiB.

#![expect(
  clippy::redundant_pub_crate,
  reason = "submodules stay private and their items are never re-exported"
)]

use rig_core::completion::ToolDefinition;
use rig_core::message::ToolName;
use rig_core::tool::{args_schema, decode_args, validate::validate};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use thiserror::Error;

use super::descriptor::{CanonicalName, DescriptorError, ToolDescriptor};
use super::implementation::{ActivityTool, WorkflowTool};
use super::metadata::{
  MetadataError, ToolKind, ToolMetadata, ToolMetadataInput,
};

/// Maximum number of selectors a workflow view may declare.
const MAX_PROJECTION_SELECTORS: usize = 64;

/// Maximum serialized size of a projected workflow view.
///
/// The limit keeps the projection small enough to be a decision input while
/// the complete result remains in storage. It is independent of the tool's
/// `max_output`, which bounds the model-facing result instead.
pub(crate) const PROJECTION_MAX_BYTES: usize = 4 * 1024;

/// Maximum serialized size of a workflow tool decision.
///
/// The decision crosses the workflow boundary and is recorded in Event
/// History, so it must remain small. Larger results belong to the output that
/// materialization stores instead of returning to the workflow.
pub(crate) const DECISION_MAX_BYTES: usize = 4 * 1024;

/// Errors raised while assembling a tool definition or its projection.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum DefinitionError {
  /// The declared tool name is not canonical.
  #[error(transparent)]
  Descriptor(#[from] DescriptorError),
  /// The declared metadata is invalid for the tool kind.
  #[error(transparent)]
  Metadata(#[from] MetadataError),
  /// Rig refused to build a name for an otherwise valid canonical name.
  #[error("could not build the Rig tool definition: {message}")]
  RigDefinition {
    /// Short diagnostic of the Rig failure.
    message: &'static str,
  },
  /// The workflow view schema cannot be projected safely.
  #[error("invalid workflow view projection: {message}")]
  Projection {
    /// Why the view schema is not a valid bounded projection.
    message: &'static str,
  },
}

/// Errors reported when stored arguments or a projected view are invalid.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum ArgumentError {
  /// The value does not satisfy the tool's announced JSON schema.
  #[error("arguments do not satisfy the tool schema")]
  Schema {
    /// Local validation problems; never copied to the workflow history.
    problems: Vec<String>,
  },
  /// The value satisfied the schema but could not decode into the Rust type.
  #[error("arguments could not be decoded into the tool argument type")]
  Decode {
    /// Local serde diagnostic; never copied to the workflow history.
    message: String,
  },
  /// The declared projection exceeded its bounded size.
  #[error("projected view exceeds its {limit} byte bound")]
  ProjectionTooLarge {
    /// Serialized size that exceeded the bound.
    bytes: usize,
    /// Configured maximum size.
    limit: usize,
  },
}

/// Rig-facing definition of one tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RigToolDefinition {
  definition: ToolDefinition,
}

impl RigToolDefinition {
  /// Builds a Rig tool definition for a validated canonical name.
  pub(crate) fn new(
    name: &CanonicalName,
    description: &str,
    parameters: Value,
  ) -> Result<Self, DefinitionError> {
    let tool_name = ToolName::new(name.as_str()).map_err(|_| {
      DefinitionError::RigDefinition {
        message: "the canonical tool name is empty",
      }
    })?;
    Ok(Self {
      definition: ToolDefinition::new(
        tool_name,
        description.to_owned(),
        parameters,
      ),
    })
  }

  /// Returns the Rig definition used to announce the tool to the model.
  pub(crate) const fn definition(&self) -> &ToolDefinition {
    &self.definition
  }

  /// Returns the JSON schema of the tool arguments.
  pub(crate) const fn parameters(&self) -> &Value {
    &self.definition.parameters
  }
}

/// Returns the JSON schema Rig announces for an argument type.
pub(crate) fn schema_for<A: JsonSchema>() -> Value {
  args_schema::<A>()
}

/// Validates `args` against `schema` and decodes them into `A`.
///
/// The same schema is used to announce the tool, validate a model call, and
/// decode its arguments, so a value that passes validation cannot fail typed
/// decoding because of a different contract.
pub(crate) fn validate_and_decode<A: DeserializeOwned>(
  schema: &Value,
  args: &Value,
) -> Result<A, ArgumentError> {
  if let Err(problems) = validate(schema, args) {
    return Err(ArgumentError::Schema {
      problems: problems.iter().map(ToString::to_string).collect(),
    });
  }
  decode_args::<A>(args).map_err(|error| ArgumentError::Decode {
    message: error.to_string(),
  })
}

/// Builds the descriptor and Rig definition for an activity tool.
pub(crate) fn activity_definition<T: ActivityTool>()
-> Result<(ToolDescriptor, RigToolDefinition), DefinitionError> {
  let name = CanonicalName::parse(T::NAME)?;
  let version = super::descriptor::Version::parse(T::VERSION)?;
  let concurrency = T::CONCURRENCY.map_or(
    super::metadata::ConcurrencySpec::Classified,
    super::metadata::ConcurrencySpec::Static,
  );
  let metadata = ToolMetadata::new(ToolMetadataInput {
    kind: ToolKind::Activity,
    version,
    idempotency: Some(T::IDEMPOTENCY),
    concurrency: Some(concurrency),
    timeout: T::timeout(),
    total_timeout: T::total_timeout(),
    heartbeat: T::heartbeat(),
    retries: T::retries(),
    max_output: T::max_output(),
  })?;
  let parameters = schema_for::<T::Args>();
  let rig = RigToolDefinition::new(&name, T::DESCRIPTION, parameters)?;
  let descriptor =
    ToolDescriptor::new(name, T::DESCRIPTION.to_owned(), metadata);
  Ok((descriptor, rig))
}

/// Builds the descriptor, Rig definition, and projection for a workflow tool.
pub(crate) fn workflow_definition<T: WorkflowTool>()
-> Result<(ToolDescriptor, RigToolDefinition, ProjectionSpec), DefinitionError>
{
  let name = CanonicalName::parse(T::NAME)?;
  let version = super::descriptor::Version::parse(T::VERSION)?;
  let metadata = ToolMetadata::new(ToolMetadataInput {
    kind: ToolKind::Workflow,
    version,
    idempotency: None,
    concurrency: None,
    timeout: None,
    total_timeout: None,
    heartbeat: None,
    retries: None,
    max_output: T::max_output(),
  })?;
  let args_schema = schema_for::<T::Args>();
  let projection = ProjectionSpec::for_view::<T::View>(&args_schema)?;
  let rig = RigToolDefinition::new(&name, T::DESCRIPTION, args_schema)?;
  let descriptor =
    ToolDescriptor::new(name, T::DESCRIPTION.to_owned(), metadata);
  Ok((descriptor, rig, projection))
}

/// One declared field selection of a workflow view.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ProjectionSelector {
  pointer: String,
}

impl ProjectionSelector {
  /// Returns the JSON pointer of the selected field.
  pub(crate) fn pointer(&self) -> &str {
    &self.pointer
  }
}

/// Bounded projection derived from a workflow tool's typed view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectionSpec {
  selectors: Vec<ProjectionSelector>,
  view_schema: Value,
  max_bytes: usize,
}

#[cfg_attr(
  not(test),
  expect(
    dead_code,
    reason = "projection accessors support workflow view diagnostics and tests"
  )
)]
impl ProjectionSpec {
  /// Derives selectors from the view schema and validates them against Args.
  pub(crate) fn for_view<V: JsonSchema>(
    args_schema: &Value,
  ) -> Result<Self, DefinitionError> {
    let view_schema = schema_for::<V>();
    let root = view_schema.as_object().ok_or(DefinitionError::Projection {
      message: "the view schema must describe an object",
    })?;
    let is_object = root.get("type").and_then(Value::as_str) == Some("object")
      || root.contains_key("properties");
    if !is_object {
      return Err(DefinitionError::Projection {
        message: "the view schema must describe an object",
      });
    }
    let empty = Map::new();
    let properties = root
      .get("properties")
      .and_then(Value::as_object)
      .unwrap_or(&empty);

    let mut pointers = Vec::new();
    collect_selectors(properties, "", &mut pointers);
    pointers.sort();
    if pointers.len() > MAX_PROJECTION_SELECTORS {
      return Err(DefinitionError::Projection {
        message: "the view declares too many fields for a bounded projection",
      });
    }
    let selectors = pointers
      .into_iter()
      .map(|pointer| ProjectionSelector { pointer })
      .collect();
    let spec = Self {
      selectors,
      view_schema,
      max_bytes: PROJECTION_MAX_BYTES,
    };
    spec.validate_against_args(args_schema)?;
    Ok(spec)
  }

  /// Returns the declared selectors in deterministic order.
  pub(crate) fn selectors(&self) -> &[ProjectionSelector] {
    &self.selectors
  }

  /// Returns the maximum serialized size of a projected view.
  pub(crate) const fn max_bytes(&self) -> usize {
    self.max_bytes
  }

  /// Returns the view schema used to validate and decode the projection.
  pub(crate) const fn view_schema(&self) -> &Value {
    &self.view_schema
  }

  /// Builds the bounded JSON object containing only declared selectors.
  pub(crate) fn project(&self, args: &Value) -> Result<Value, ArgumentError> {
    let mut projected = Map::new();
    for selector in &self.selectors {
      let Some(value) = value_at_pointer(args, selector.pointer()) else {
        continue;
      };
      let segments = pointer_segments(selector.pointer());
      insert_pointer(&mut projected, &segments, value.clone());
    }
    let projected = Value::Object(projected);
    let bytes = serde_json::to_vec(&projected).map_err(|error| {
      ArgumentError::Decode {
        message: error.to_string(),
      }
    })?;
    if bytes.len() > self.max_bytes {
      return Err(ArgumentError::ProjectionTooLarge {
        bytes: bytes.len(),
        limit: self.max_bytes,
      });
    }
    Ok(projected)
  }

  /// Projects `args`, validates the view schema, and decodes `V`.
  pub(crate) fn project_view<V: DeserializeOwned>(
    &self,
    args: &Value,
  ) -> Result<V, ArgumentError> {
    let projected = self.project(args)?;
    validate_and_decode::<V>(&self.view_schema, &projected)
  }

  fn validate_against_args(
    &self,
    args_schema: &Value,
  ) -> Result<(), DefinitionError> {
    for selector in &self.selectors {
      let segments = pointer_segments(selector.pointer());
      if !selector_exists(args_schema, &segments) {
        return Err(DefinitionError::Projection {
          message: "a view field is not declared by the tool arguments",
        });
      }
    }
    Ok(())
  }
}

fn collect_selectors(
  properties: &Map<String, Value>,
  prefix: &str,
  selectors: &mut Vec<String>,
) {
  let mut entries: Vec<(&String, &Value)> = properties.iter().collect();
  entries.sort_by(|left, right| left.0.cmp(right.0));
  for (name, schema) in entries {
    let pointer = format!("{prefix}/{}", escape_token(name));
    let nested = schema
      .as_object()
      .and_then(|schema| schema.get("properties"))
      .and_then(Value::as_object);
    if let Some(nested) = nested {
      collect_selectors(nested, &pointer, selectors);
    } else {
      selectors.push(pointer);
    }
  }
}

fn escape_token(token: &str) -> String {
  token.replace('~', "~0").replace('/', "~1")
}

fn unescape_token(token: &str) -> String {
  token.replace("~1", "/").replace("~0", "~")
}

fn pointer_segments(pointer: &str) -> Vec<String> {
  pointer
    .strip_prefix('/')
    .unwrap_or(pointer)
    .split('/')
    .map(unescape_token)
    .collect()
}

fn value_at_pointer<'a>(value: &'a Value, pointer: &str) -> Option<&'a Value> {
  pointer_segments(pointer)
    .iter()
    .try_fold(value, |current, segment| current.as_object()?.get(segment))
}

fn insert_pointer(
  target: &mut Map<String, Value>,
  segments: &[String],
  value: Value,
) {
  let Some((first, rest)) = segments.split_first() else {
    return;
  };
  if rest.is_empty() {
    target.insert(first.clone(), value);
    return;
  }
  let entry = target
    .entry(first.clone())
    .or_insert_with(|| Value::Object(Map::new()));
  if let Value::Object(nested) = entry {
    insert_pointer(nested, rest, value);
  }
}

fn selector_exists(schema: &Value, segments: &[String]) -> bool {
  let mut current = schema;
  for segment in segments {
    let Some(next) = current
      .as_object()
      .and_then(|schema| schema.get("properties"))
      .and_then(Value::as_object)
      .and_then(|properties| properties.get(segment))
    else {
      return false;
    };
    current = next;
  }
  true
}

#[cfg(test)]
mod tests {
  use rstest::rstest;
  use schemars::JsonSchema;
  use serde::Deserialize;

  use super::*;

  #[derive(Debug, Deserialize, JsonSchema)]
  #[serde(deny_unknown_fields)]
  struct EchoArgs {
    text: String,
    count: Option<u8>,
  }

  #[test]
  fn schema_validation_and_decoding_share_one_contract() {
    let schema = schema_for::<EchoArgs>();
    let decoded: EchoArgs =
      validate_and_decode(&schema, &serde_json::json!({"text": "hello"}))
        .expect("valid arguments decode");
    assert_eq!(decoded.text, "hello");
    assert_eq!(decoded.count, None);

    let invalid =
      validate_and_decode::<EchoArgs>(&schema, &serde_json::json!({"text": 7}))
        .expect_err("wrong type is rejected");
    assert!(matches!(invalid, ArgumentError::Schema { .. }));

    let unknown = validate_and_decode::<EchoArgs>(
      &schema,
      &serde_json::json!({"text": "hello", "extra": true}),
    )
    .expect_err("unknown field is rejected");
    assert!(matches!(unknown, ArgumentError::Schema { .. }));
  }

  #[test]
  fn integral_float_is_validated_and_decoded_as_an_integer() {
    let schema = schema_for::<EchoArgs>();
    let decoded: EchoArgs = validate_and_decode(
      &schema,
      &serde_json::json!({"text": "hello", "count": 3.0}),
    )
    .expect("whole float decodes as integer");

    assert_eq!(decoded.count, Some(3));
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  #[expect(
    dead_code,
    reason = "the schema is built from field names, not values"
  )]
  struct InvoiceArgs {
    invoice_id: String,
    lines: Vec<String>,
    customer: Customer,
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  #[expect(
    dead_code,
    reason = "the schema is built from field names, not values"
  )]
  struct Customer {
    name: String,
    secret: String,
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  struct InvoiceView {
    invoice_id: String,
    customer: CustomerView,
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  struct CustomerView {
    name: String,
  }

  #[test]
  fn projection_selects_only_declared_fields_and_rejects_excess_size() {
    let args_schema = schema_for::<InvoiceArgs>();
    let spec = ProjectionSpec::for_view::<InvoiceView>(&args_schema)
      .expect("view is a subset of args");
    let pointers: Vec<&str> = spec
      .selectors()
      .iter()
      .map(ProjectionSelector::pointer)
      .collect();
    assert_eq!(pointers, vec!["/customer/name", "/invoice_id"]);

    let args = serde_json::json!({
      "invoice_id": "INV-1",
      "lines": ["a", "b"],
      "customer": {"name": "Ada", "secret": "hidden"}
    });
    let view: InvoiceView =
      spec.project_view(&args).expect("declared view projects");
    assert_eq!(view.invoice_id, "INV-1");
    assert_eq!(view.customer.name, "Ada");

    let projected = spec.project(&args).expect("small projection succeeds");
    assert_eq!(
      projected,
      serde_json::json!({
        "invoice_id": "INV-1",
        "customer": {"name": "Ada"}
      })
    );

    let huge = serde_json::json!({
      "invoice_id": "x".repeat(PROJECTION_MAX_BYTES + 1),
      "lines": [],
      "customer": {"name": "Ada", "secret": "hidden"}
    });
    let error = spec
      .project(&huge)
      .expect_err("projection exceeding bound fails");
    assert!(matches!(error, ArgumentError::ProjectionTooLarge { .. }));
  }

  #[test]
  fn projection_rejects_view_fields_missing_from_args() {
    #[derive(Debug, Deserialize, JsonSchema)]
    #[expect(
      dead_code,
      reason = "the schema is built from field names, not values"
    )]
    struct MissingView {
      absent: String,
    }

    let args_schema = schema_for::<InvoiceArgs>();
    let error = ProjectionSpec::for_view::<MissingView>(&args_schema)
      .expect_err("unknown view field is invalid");

    assert!(error.to_string().contains("not declared"));
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  struct EmptyView {}

  #[rstest]
  #[case(serde_json::json!({"text": ""}), true)]
  #[case(serde_json::json!({"text": "ok"}), true)]
  #[case(serde_json::json!({"count": 1}), false)]
  fn validation_matches_presence_of_required_fields(
    #[case] value: Value,
    #[case] valid: bool,
  ) {
    let schema = schema_for::<EchoArgs>();
    assert_eq!(
      validate_and_decode::<EchoArgs>(&schema, &value).is_ok(),
      valid
    );
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  #[expect(
    dead_code,
    reason = "the schema is built from field names, not values"
  )]
  struct NestedArgs {
    a: String,
    b: String,
  }

  #[derive(Debug, Deserialize, JsonSchema)]
  #[expect(
    dead_code,
    reason = "the schema is built from field names, not values"
  )]
  struct NestedView {
    a: String,
  }

  #[test]
  fn empty_view_has_no_selectors() {
    let args_schema = schema_for::<NestedArgs>();
    let spec = ProjectionSpec::for_view::<EmptyView>(&args_schema)
      .expect("empty view is valid");
    assert_eq!(spec.selectors().len(), 0);

    let summary = ProjectionSpec::for_view::<NestedView>(&args_schema)
      .expect("nested view is valid");
    let projected = summary
      .project(&serde_json::json!({"a": "one", "b": "two"}))
      .expect("projection copies only selected fields");
    assert_eq!(projected, serde_json::json!({"a": "one"}));
  }
}
