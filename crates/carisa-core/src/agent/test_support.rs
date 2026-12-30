//! Test-only capture of tracing events.
//!
//! Tests that assert on traces need structured access to event fields without
//! racing other tests. [`capture`] installs one global subscriber per test
//! binary and points the current thread at a fresh collector; the returned
//! guard clears that pointer when dropped.
//!
//! # Behavior
//!
//! ## Global subscriber
//!
//! A global subscriber is deliberate: tracing caches callsite interest
//! process-wide, and a thread-local subscriber can lose a callsite to a
//! concurrent test that is not capturing. The global subscriber keeps every
//! callsite enabled; the thread-local pointer decides who records.
//!
//! # Limits
//!
//! Events emitted on other threads are simply dropped, so parallel tests do
//! not see each other's traces. This module is compiled only for tests.

use std::{
  cell::RefCell,
  collections::BTreeMap,
  fmt,
  sync::{Arc, Mutex, OnceLock},
};

use tracing::{
  Event, Level, Subscriber,
  field::{Field, Visit},
};
use tracing_subscriber::{
  Layer,
  layer::{Context, SubscriberExt as _},
  registry,
};

thread_local! {
  /// Collector active on this thread, if any.
  static ACTIVE: RefCell<Option<Arc<Mutex<Vec<CapturedEvent>>>>> =
    const { RefCell::new(None) };
}

/// Installs the global subscriber once per test binary.
static INSTALLED: OnceLock<()> = OnceLock::new();

/// One captured tracing event.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct CapturedEvent {
  /// Event level.
  pub(super) level: Level,
  /// Rendered `message` field.
  pub(super) message: String,
  /// Every other field, rendered as text.
  pub(super) fields: BTreeMap<String, String>,
}

impl CapturedEvent {
  /// Returns a field by name.
  pub(super) fn field(&self, name: &str) -> Option<&str> {
    self.fields.get(name).map(String::as_str)
  }
}

/// Thread-local collector of captured events.
#[derive(Debug, Clone, Default)]
pub(super) struct EventCollector {
  events: Arc<Mutex<Vec<CapturedEvent>>>,
}

impl EventCollector {
  /// Returns a snapshot of the events recorded so far.
  pub(super) fn events(&self) -> Vec<CapturedEvent> {
    self
      .events
      .lock()
      .map(|events| events.clone())
      .unwrap_or_default()
  }

  /// Returns whether any captured event contains `needle` in its message or
  /// any field.
  pub(super) fn contains_text(&self, needle: &str) -> bool {
    self.events().iter().any(|event| {
      event.message.contains(needle)
        || event.fields.values().any(|value| value.contains(needle))
    })
  }
}

/// Guard that stops capturing on the current thread when dropped.
#[derive(Debug)]
pub(super) struct CaptureGuard;

impl Drop for CaptureGuard {
  fn drop(&mut self) {
    ACTIVE.with(|slot| drop(slot.replace(None)));
  }
}

/// Starts capturing events emitted on the current thread.
///
/// Keep the guard alive for the duration of the assertions.
pub(super) fn capture() -> (CaptureGuard, EventCollector) {
  install();
  let collector = EventCollector::default();
  ACTIVE.with(|slot| {
    *slot.borrow_mut() = Some(Arc::clone(&collector.events));
  });

  (CaptureGuard, collector)
}

/// Installs the global capturing subscriber once.
fn install() {
  INSTALLED.get_or_init(|| {
    let subscriber = registry().with(CaptureLayer);
    tracing::subscriber::set_global_default(subscriber)
      .expect("the test binary installs one tracing subscriber");
  });
}

/// Layer that records events into the current thread's collector.
struct CaptureLayer;

impl<S: Subscriber> Layer<S> for CaptureLayer {
  fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
    let Some(events) = ACTIVE.with(|slot| slot.borrow().clone()) else {
      return;
    };

    let mut visitor = FieldVisitor::default();
    event.record(&mut visitor);
    let message = visitor.fields.remove("message").unwrap_or_default();
    let captured = CapturedEvent {
      level: *event.metadata().level(),
      message,
      fields: visitor.fields,
    };

    if let Ok(mut events) = events.lock() {
      events.push(captured);
    }
  }
}

/// Renders each recorded field to text.
#[derive(Debug, Default)]
struct FieldVisitor {
  fields: BTreeMap<String, String>,
}

impl FieldVisitor {
  /// Stores one field, keeping declaration order irrelevant.
  fn insert(&mut self, field: &Field, value: String) {
    self.fields.insert(field.name().to_owned(), value);
  }
}

impl Visit for FieldVisitor {
  fn record_str(&mut self, field: &Field, value: &str) {
    self.insert(field, value.to_owned());
  }

  fn record_i64(&mut self, field: &Field, value: i64) {
    self.insert(field, value.to_string());
  }

  fn record_u64(&mut self, field: &Field, value: u64) {
    self.insert(field, value.to_string());
  }

  fn record_f64(&mut self, field: &Field, value: f64) {
    self.insert(field, value.to_string());
  }

  fn record_bool(&mut self, field: &Field, value: bool) {
    self.insert(field, value.to_string());
  }

  fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
    self.insert(field, format!("{value:?}"));
  }
}
