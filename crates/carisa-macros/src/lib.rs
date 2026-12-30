//! Attribute macros for declaring Carisa activity and workflow tools.
//!
//! `#[activity_tool(...)]` and `#[workflow_tool(...)]` are applied to the
//! author's typed implementation of `carisa_core::tools::ActivityTool` or
//! `carisa_core::tools::WorkflowTool`. They fill the metadata constants and
//! methods of the authoring contract; the crate root re-exports the macros from
//! its public `tools` facade.
//!
//! # Behavior
//!
//! ## Validation
//!
//! The generated code only names the public authoring contract of the core
//! crate. Literal metadata is parsed and validated here so malformed versions,
//! forbidden workflow metadata, unknown attributes, and non-idempotent retry
//! policies fail before any workflow starts.
//!
//! ## Registration
//!
//! The macros never register tools globally.

use proc_macro::TokenStream;
use proc_macro2::{Ident, Span, TokenStream as TokenStream2};
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{
  Error, ImplItem, ImplItemConst, ItemImpl, LitInt, LitStr, Path, Token,
  parse_macro_input,
};

/// Declares an activity tool implementation.
///
/// The attribute is attached to an `impl ActivityTool for MyTool` block and
/// supplies `NAME`, `VERSION`, `DESCRIPTION`, `IDEMPOTENCY`,
/// `CONCURRENCY`/`classify`, and the optional timeout, heartbeat, retry, and
/// output metadata.
///
/// # Metadata
///
/// - `name`, `version`, `description`: required string literals. `version`
///   must be `MAJOR.MINOR.PATCH`.
/// - `idempotency`: required; `"natural"`, `"key"`, or `"none"`.
/// - `concurrency`: required; `safe`, `unsafe`, or a function path
///   `fn(&Args) -> Concurrency`.
/// - `timeout`, `total_timeout`, `heartbeat`: optional durations written as
///   a positive integer followed by `ms`, `s`, `m`, or `h` (case-sensitive).
///   Examples: `"250ms"`, `"5s"`, `"2m"`, `"1h"`. A function path may return
///   `Duration` or `Option<Duration>` instead.
/// - `max_output`: optional size written as a positive integer followed by
///   `B`, `KiB` (1024 bytes), or `MiB` (1024 KiB), case-sensitive. Examples:
///   `"512B"`, `"8KiB"`, `"2MiB"`. A function path may return `usize` or
///   `Option<usize>`.
/// - `retries`: optional positive integer (`1`, `3`, ...), or a function path
///   returning `u32` or `Option<u32>`. A non-idempotent tool cannot declare
///   more than one attempt.
///
/// Optional `timeout`, `max_output`, and `retries` may be omitted; they stay
/// unset and resolve through the platform cascade (`5s`, `8KiB`, `3`).
#[proc_macro_attribute]
pub fn activity_tool(attr: TokenStream, item: TokenStream) -> TokenStream {
  expand(ToolKind::Activity, attr, item)
}

/// Declares a workflow tool implementation.
///
/// The attribute is attached to an `impl WorkflowTool for MyTool` block and
/// supplies `NAME`, `VERSION`, `DESCRIPTION`, and optional `MAX_OUTPUT`.
/// Activity-only metadata (`timeout`, `total_timeout`, `heartbeat`,
/// `retries`, `idempotency`, and `concurrency`) is rejected at compile time.
///
/// `max_output` accepts a positive integer followed by `B`, `KiB` (1024
/// bytes), or `MiB` (1024 KiB), case-sensitive, for example `"512B"`,
/// `"8KiB"`, or `"2MiB"`, or a function path returning `usize` or
/// `Option<usize>`. Omitting it leaves the value to the platform cascade.
#[proc_macro_attribute]
pub fn workflow_tool(attr: TokenStream, item: TokenStream) -> TokenStream {
  expand(ToolKind::Workflow, attr, item)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolKind {
  Activity,
  Workflow,
}

impl ToolKind {
  const fn trait_name(self) -> &'static str {
    match self {
      Self::Activity => "ActivityTool",
      Self::Workflow => "WorkflowTool",
    }
  }

  const fn label(self) -> &'static str {
    match self {
      Self::Activity => "activity",
      Self::Workflow => "workflow",
    }
  }
}

fn expand(kind: ToolKind, attr: TokenStream, item: TokenStream) -> TokenStream {
  let entries = match parse_entries(attr) {
    Ok(entries) => entries,
    Err(error) => return error.to_compile_error().into(),
  };
  let mut implementation = parse_macro_input!(item as ItemImpl);
  if let Err(error) = validate_trait(&implementation, kind)
    .and_then(|()| apply_metadata(kind, entries, &mut implementation))
  {
    return error.to_compile_error().into();
  }
  quote!(#implementation).into()
}

fn parse_entries(attr: TokenStream) -> Result<Vec<AttrEntry>, Error> {
  let parser = Punctuated::<AttrEntry, Token![,]>::parse_terminated;
  syn::parse::Parser::parse(parser, attr)
    .map(|entries| entries.into_iter().collect())
}

struct AttrEntry {
  name: Ident,
  value: TokenStream2,
}

impl Parse for AttrEntry {
  fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
    let name: Ident = input.parse()?;
    input.parse::<Token![=]>()?;
    let mut value = TokenStream2::new();
    while !input.is_empty() && !input.peek(Token![,]) {
      let token = input.step(|cursor| match cursor.token_tree() {
        Some((token, rest)) => Ok((token, rest)),
        None => Err(cursor.error("expected a metadata value")),
      })?;
      value.extend(std::iter::once(token));
    }
    Ok(Self { name, value })
  }
}

fn validate_trait(
  implementation: &ItemImpl,
  kind: ToolKind,
) -> Result<(), Error> {
  let Some((_, path, _)) = &implementation.trait_ else {
    return Err(Error::new_spanned(
      implementation,
      format!(
        "`#[{}_tool]` must be applied to an impl of `{}`",
        kind.label(),
        kind.trait_name()
      ),
    ));
  };
  let Some(segment) = path.segments.last() else {
    return Err(Error::new_spanned(
      path,
      format!("expected an impl of `{}`", kind.trait_name()),
    ));
  };
  if segment.ident != kind.trait_name() {
    return Err(Error::new_spanned(
      path,
      format!(
        "`#[{}_tool]` must be applied to `impl {}`",
        kind.label(),
        kind.trait_name()
      ),
    ));
  }
  Ok(())
}

#[derive(Default)]
struct ParsedAttributes {
  name: Option<LitStr>,
  version: Option<LitStr>,
  description: Option<LitStr>,
  timeout: Option<DurationValue>,
  total_timeout: Option<DurationValue>,
  heartbeat: Option<DurationValue>,
  max_output: Option<SizeValue>,
  retries: Option<RetryValue>,
  idempotency: Option<LitStr>,
  concurrency: Option<ConcurrencyValue>,
}

enum DurationValue {
  Literal(Duration),
  Dynamic(Path),
}

enum SizeValue {
  Literal(usize),
  Dynamic(Path),
}

enum RetryValue {
  Literal { value: u32, span: Span },
  Dynamic(Path),
}

enum ConcurrencyValue {
  Static(Ident),
  Classifier(Path),
}

#[derive(Clone, Copy)]
struct Duration {
  millis: u64,
}

fn apply_metadata(
  kind: ToolKind,
  entries: Vec<AttrEntry>,
  implementation: &mut ItemImpl,
) -> Result<(), Error> {
  let mut parsed = ParsedAttributes::default();
  let mut seen = std::collections::HashSet::new();

  for entry in entries {
    let key = entry.name.to_string();
    if !seen.insert(key.clone()) {
      return Err(Error::new(
        entry.name.span(),
        format!("duplicate tool metadata `{key}`"),
      ));
    }
    match key.as_str() {
      "name" => parsed.name = Some(string_value(&entry, &key)?),
      "version" => {
        let version = string_value(&entry, &key)?;
        validate_version(&version)?;
        parsed.version = Some(version);
      }
      "description" => {
        parsed.description = Some(string_value(&entry, &key)?);
      }
      "timeout" => {
        reject_for_workflow(kind, &entry.name)?;
        parsed.timeout = Some(duration_value(&entry, &key)?);
      }
      "total_timeout" => {
        reject_for_workflow(kind, &entry.name)?;
        parsed.total_timeout = Some(duration_value(&entry, &key)?);
      }
      "heartbeat" => {
        reject_for_workflow(kind, &entry.name)?;
        parsed.heartbeat = Some(duration_value(&entry, &key)?);
      }
      "max_output" => {
        parsed.max_output = Some(size_value(&entry, &key)?);
      }
      "retries" => {
        reject_for_workflow(kind, &entry.name)?;
        parsed.retries = Some(retry_value(&entry, &key)?);
      }
      "idempotency" => {
        reject_for_workflow(kind, &entry.name)?;
        parsed.idempotency = Some(string_value(&entry, &key)?);
      }
      "concurrency" => {
        reject_for_workflow(kind, &entry.name)?;
        parsed.concurrency = Some(concurrency_value(&entry)?);
      }
      unknown => {
        return Err(Error::new(
          entry.name.span(),
          format!("unknown tool metadata `{unknown}`"),
        ));
      }
    }
  }

  let name = require(parsed.name, "name", kind)?;
  let version = require(parsed.version, "version", kind)?;
  let description = require(parsed.description, "description", kind)?;
  let idempotency = match kind {
    ToolKind::Activity => {
      let raw = require(parsed.idempotency, "idempotency", kind)?;
      Some(parse_idempotency(&raw)?)
    }
    ToolKind::Workflow => None,
  };
  let concurrency = match kind {
    ToolKind::Activity => {
      Some(require(parsed.concurrency, "concurrency", kind)?)
    }
    ToolKind::Workflow => None,
  };

  if matches!(idempotency, Some(IdempotencyValue::None))
    && let Some(RetryValue::Literal { value, span }) = &parsed.retries
    && *value > 1
  {
    return Err(Error::new(
      *span,
      "non-idempotent tools cannot declare `retries` greater than one",
    ));
  }

  insert_const(
    implementation,
    "NAME",
    syn::parse_quote!(const NAME: &'static str = #name;),
  )?;
  insert_const(
    implementation,
    "VERSION",
    syn::parse_quote!(const VERSION: &'static str = #version;),
  )?;
  insert_const(
    implementation,
    "DESCRIPTION",
    syn::parse_quote!(const DESCRIPTION: &'static str = #description;),
  )?;

  if let Some(idempotency) = idempotency {
    let variant = match idempotency {
      IdempotencyValue::Natural => quote!(Natural),
      IdempotencyValue::Key => quote!(Key),
      IdempotencyValue::None => quote!(None),
    };
    insert_const(
      implementation,
      "IDEMPOTENCY",
      syn::parse_quote!(
        const IDEMPOTENCY: ::carisa_core::tools::Idempotency =
          ::carisa_core::tools::Idempotency::#variant;
      ),
    )?;
  }

  if let Some(concurrency) = concurrency {
    match concurrency {
      ConcurrencyValue::Static(ident) => {
        let variant = if ident == "safe" {
          quote!(Safe)
        } else {
          quote!(Unsafe)
        };
        insert_const(
          implementation,
          "CONCURRENCY",
          syn::parse_quote!(
            const CONCURRENCY:
              ::core::option::Option<::carisa_core::tools::Concurrency> =
              ::core::option::Option::Some(
                ::carisa_core::tools::Concurrency::#variant
              );
          ),
        )?;
      }
      ConcurrencyValue::Classifier(path) => {
        insert_item(
          implementation,
          syn::parse_quote!(
            fn classify(
              args: &Self::Args
            ) -> ::carisa_core::tools::Concurrency {
              #path(args)
            }
          ),
          "classify",
        )?;
      }
    }
  }

  if let Some(value) = parsed.timeout {
    insert_duration(implementation, "TIMEOUT", "timeout", value)?;
  }
  if let Some(value) = parsed.total_timeout {
    insert_duration(implementation, "TOTAL_TIMEOUT", "total_timeout", value)?;
  }
  if let Some(value) = parsed.heartbeat {
    insert_duration(implementation, "HEARTBEAT", "heartbeat", value)?;
  }
  if let Some(value) = parsed.max_output {
    match value {
      SizeValue::Literal(bytes) => insert_const(
        implementation,
        "MAX_OUTPUT",
        syn::parse_quote!(
          const MAX_OUTPUT: ::core::option::Option<usize> =
            ::core::option::Option::Some(#bytes);
        ),
      )?,
      SizeValue::Dynamic(path) => insert_item(
        implementation,
        syn::parse_quote!(
          fn max_output() -> ::core::option::Option<usize> {
            ::core::option::Option::from(#path())
          }
        ),
        "max_output",
      )?,
    }
  }
  if let Some(value) = parsed.retries {
    match value {
      RetryValue::Literal { value, .. } => insert_const(
        implementation,
        "RETRIES",
        syn::parse_quote!(
          const RETRIES: ::core::option::Option<u32> =
            ::core::option::Option::Some(#value);
        ),
      )?,
      RetryValue::Dynamic(path) => insert_item(
        implementation,
        syn::parse_quote!(
          fn retries() -> ::core::option::Option<u32> {
            ::core::option::Option::from(#path())
          }
        ),
        "retries",
      )?,
    }
  }

  Ok(())
}

#[derive(Clone, Copy)]
enum IdempotencyValue {
  Natural,
  Key,
  None,
}

fn parse_idempotency(value: &LitStr) -> Result<IdempotencyValue, Error> {
  match value.value().as_str() {
    "natural" => Ok(IdempotencyValue::Natural),
    "key" => Ok(IdempotencyValue::Key),
    "none" => Ok(IdempotencyValue::None),
    other => Err(Error::new(
      value.span(),
      format!(
        "invalid idempotency `{other}`: expected `natural`, `key`, or `none`"
      ),
    )),
  }
}

fn insert_duration(
  implementation: &mut ItemImpl,
  const_name: &str,
  method_name: &str,
  value: DurationValue,
) -> Result<(), Error> {
  match value {
    DurationValue::Literal(duration) => {
      let ident = Ident::new(const_name, Span::call_site());
      let millis = duration.millis;
      insert_const(
        implementation,
        const_name,
        syn::parse_quote!(
          const #ident: ::core::option::Option<
            ::core::time::Duration
          > = ::core::option::Option::Some(
            ::core::time::Duration::from_millis(#millis)
          );
        ),
      )
    }
    DurationValue::Dynamic(path) => {
      let method = Ident::new(method_name, Span::call_site());
      insert_item(
        implementation,
        syn::parse_quote!(
          fn #method() -> ::core::option::Option<::core::time::Duration> {
            ::core::option::Option::from(#path())
          }
        ),
        method_name,
      )
    }
  }
}

fn insert_const(
  implementation: &mut ItemImpl,
  name: &str,
  item: ImplItemConst,
) -> Result<(), Error> {
  let ident = Ident::new(name, Span::call_site());
  if implementation.items.iter().any(|existing| {
    matches!(
      existing,
      ImplItem::Const(existing) if existing.ident == name
    )
  }) {
    return Err(Error::new(
      ident.span(),
      format!(
        "`{name}` is generated by the tool attribute and must not be \
         declared manually"
      ),
    ));
  }
  implementation.items.insert(0, ImplItem::Const(item));
  Ok(())
}

fn insert_item(
  implementation: &mut ItemImpl,
  item: ImplItem,
  name: &str,
) -> Result<(), Error> {
  if implementation
    .items
    .iter()
    .any(|existing| match (existing, &item) {
      (ImplItem::Fn(existing), ImplItem::Fn(new)) => {
        existing.sig.ident == new.sig.ident
      }
      _ => false,
    })
  {
    return Err(Error::new(
      Span::call_site(),
      format!(
        "`{name}` is generated by the tool attribute and must not be \
         declared manually"
      ),
    ));
  }
  implementation.items.insert(0, item);
  Ok(())
}

fn require<T>(
  value: Option<T>,
  name: &str,
  kind: ToolKind,
) -> Result<T, Error> {
  value.ok_or_else(|| {
    Error::new(
      Span::call_site(),
      format!(
        "missing required `{name}` metadata for {} tool",
        kind.label()
      ),
    )
  })
}

fn reject_for_workflow(kind: ToolKind, name: &Ident) -> Result<(), Error> {
  if kind == ToolKind::Workflow {
    return Err(Error::new(
      name.span(),
      format!("`{name}` is not allowed on workflow tools"),
    ));
  }
  Ok(())
}

fn string_value(entry: &AttrEntry, key: &str) -> Result<LitStr, Error> {
  syn::parse2::<LitStr>(entry.value.clone()).map_err(|_| {
    Error::new(
      entry.name.span(),
      format!("`{key}` expects a string literal"),
    )
  })
}

fn path_value(entry: &AttrEntry, key: &str) -> Result<Path, Error> {
  syn::parse2::<Path>(entry.value.clone()).map_err(|_| {
    Error::new(
      entry.name.span(),
      format!("`{key}` expects a literal value or a function path"),
    )
  })
}

fn duration_value(
  entry: &AttrEntry,
  key: &str,
) -> Result<DurationValue, Error> {
  match syn::parse2::<LitStr>(entry.value.clone()) {
    Ok(value) => parse_duration_literal(&value).map(DurationValue::Literal),
    Err(_) => path_value(entry, key).map(DurationValue::Dynamic),
  }
}

fn size_value(entry: &AttrEntry, key: &str) -> Result<SizeValue, Error> {
  match syn::parse2::<LitStr>(entry.value.clone()) {
    Ok(value) => parse_size_literal(&value).map(SizeValue::Literal),
    Err(_) => path_value(entry, key).map(SizeValue::Dynamic),
  }
}

fn retry_value(entry: &AttrEntry, key: &str) -> Result<RetryValue, Error> {
  match syn::parse2::<LitInt>(entry.value.clone()) {
    Ok(value) => {
      let retries = value.base10_parse::<u32>().map_err(|_| {
        Error::new(
          value.span(),
          "`retries` must be a positive integer that fits in u32",
        )
      })?;
      if retries == 0 {
        return Err(Error::new(
          value.span(),
          "`retries` must be greater than zero",
        ));
      }
      Ok(RetryValue::Literal {
        value: retries,
        span: entry.name.span(),
      })
    }
    Err(_) => path_value(entry, key).map(RetryValue::Dynamic),
  }
}

fn concurrency_value(entry: &AttrEntry) -> Result<ConcurrencyValue, Error> {
  let text = entry.value.to_string();
  if text == "safe" {
    return Ok(ConcurrencyValue::Static(Ident::new(
      "safe",
      entry.name.span(),
    )));
  }
  if text == "unsafe" {
    return Ok(ConcurrencyValue::Static(Ident::new(
      "unsafe",
      entry.name.span(),
    )));
  }
  syn::parse2::<Path>(entry.value.clone())
    .map(ConcurrencyValue::Classifier)
    .map_err(|_| {
      Error::new(
        entry.name.span(),
        "`concurrency` expects `safe`, `unsafe`, or a classifier \
         function path",
      )
    })
}

fn parse_duration_literal(value: &LitStr) -> Result<Duration, Error> {
  let raw = value.value();
  let (digits, unit) = split_number_unit(raw.trim()).map_err(|message| {
    Error::new(value.span(), format!("invalid duration `{raw}`: {message}"))
  })?;
  let amount =
    parse_positive_integer(digits, "duration").map_err(|message| {
      Error::new(value.span(), format!("invalid duration `{raw}`: {message}"))
    })?;
  let millis_per_unit: u64 = match unit {
    "ms" => 1,
    "s" => 1_000,
    "m" => 60_000,
    "h" => 3_600_000,
    _ => {
      return Err(Error::new(
        value.span(),
        format!("invalid duration `{raw}`: expected a unit of ms, s, m, or h"),
      ));
    }
  };
  let millis = amount.checked_mul(millis_per_unit).ok_or_else(|| {
    Error::new(
      value.span(),
      format!("invalid duration `{raw}`: duration overflows"),
    )
  })?;
  Ok(Duration { millis })
}

fn parse_size_literal(value: &LitStr) -> Result<usize, Error> {
  let raw = value.value();
  let (digits, unit) = split_number_unit(raw.trim()).map_err(|message| {
    Error::new(value.span(), format!("invalid size `{raw}`: {message}"))
  })?;
  let amount = parse_positive_integer(digits, "size").map_err(|message| {
    Error::new(value.span(), format!("invalid size `{raw}`: {message}"))
  })?;
  let bytes_per_unit: u64 = match unit {
    "B" => 1,
    "KiB" => 1024,
    "MiB" => 1024 * 1024,
    _ => {
      return Err(Error::new(
        value.span(),
        format!("invalid size `{raw}`: expected a unit of B, KiB, or MiB"),
      ));
    }
  };
  let bytes = amount.checked_mul(bytes_per_unit).ok_or_else(|| {
    Error::new(
      value.span(),
      format!("invalid size `{raw}`: size overflows"),
    )
  })?;
  usize::try_from(bytes).map_err(|_| {
    Error::new(
      value.span(),
      format!("invalid size `{raw}`: size overflows"),
    )
  })
}

fn split_number_unit(value: &str) -> Result<(&str, &str), &'static str> {
  if value.is_empty() {
    return Err("must not be empty");
  }
  let digits_end = value
    .find(|ch: char| !ch.is_ascii_digit())
    .unwrap_or(value.len());
  if digits_end == 0 {
    return Err("must start with an unsigned integer");
  }
  let (digits, unit) = value.split_at(digits_end);
  if unit.is_empty() {
    return Err("a unit is required");
  }
  Ok((digits, unit))
}

fn parse_positive_integer(
  digits: &str,
  what: &'static str,
) -> Result<u64, &'static str> {
  let amount = digits.parse::<u64>().map_err(|_| "integer overflows")?;
  if amount == 0 {
    return Err(match what {
      "duration" => "duration must be greater than zero",
      _ => "size must be greater than zero",
    });
  }
  Ok(amount)
}

fn validate_version(value: &LitStr) -> Result<(), Error> {
  let raw = value.value();
  let mut parts = raw.split('.');
  let valid = matches!(
    (parts.next(), parts.next(), parts.next(), parts.next()),
    (Some(major), Some(minor), Some(patch), None)
      if [major, minor, patch].iter().all(|part| valid_component(part))
  );
  if !valid {
    return Err(Error::new(
      value.span(),
      format!("invalid tool version `{raw}`: expected MAJOR.MINOR.PATCH"),
    ));
  }
  Ok(())
}

fn valid_component(part: &str) -> bool {
  !part.is_empty()
    && part.bytes().all(|byte| byte.is_ascii_digit())
    && part.parse::<u64>().is_ok()
}
