//! A tracing subscriber for tests that records every event it sees.

use std::fmt::Write as _;
use std::sync::{Arc, LazyLock, Mutex};

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Dispatch, Event, Level, Metadata, Subscriber};

/// One recorded event: its level and its fields rendered as `name=value `.
#[derive(Debug, Clone)]
pub(crate) struct CapturedEvent {
    pub level: Level,
    pub fields: String,
}

/// Install with `tracing::subscriber::with_default` or `set_default`, then
/// read what was logged with [`EventCapture::events`].
#[derive(Clone)]
pub(crate) struct EventCapture(Arc<Mutex<Vec<CapturedEvent>>>);

/// While only one subscriber exists, tracing decides whether a log line is
/// ever wanted by asking the thread that reaches it first. A test without a
/// capture would then silence that line for the test that has one. A second
/// subscriber makes tracing ask them all.
static SECOND_SUBSCRIBER: LazyLock<Dispatch> =
    LazyLock::new(|| Dispatch::new(EventCapture(Arc::default())));

impl Default for EventCapture {
    fn default() -> Self {
        LazyLock::force(&SECOND_SUBSCRIBER);
        Self(Arc::default())
    }
}

impl EventCapture {
    pub(crate) fn events(&self) -> Vec<CapturedEvent> {
        self.0.lock().expect("event capture lock").clone()
    }

    /// Every recorded event's fields, one event per line.
    pub(crate) fn text(&self) -> String {
        self.events()
            .iter()
            .map(|event| format!("{}\n", event.fields))
            .collect()
    }
}

struct FieldVisitor<'a>(&'a mut String);

impl Visit for FieldVisitor<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let _ = write!(self.0, "{}={value:?} ", field.name());
    }
}

impl Subscriber for EventCapture {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut fields = String::new();
        event.record(&mut FieldVisitor(&mut fields));
        self.0
            .lock()
            .expect("event capture lock")
            .push(CapturedEvent {
                level: *event.metadata().level(),
                fields,
            });
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

/// Fails without the second subscriber only when run by itself, as another
/// test's capture is one too.
#[test]
fn a_line_first_reached_without_a_capture_is_still_captured() {
    fn log() {
        tracing::info!("shared line");
    }
    let capture = EventCapture::default();
    let _default = tracing::subscriber::set_default(capture.clone());
    std::thread::spawn(log).join().unwrap();
    log();
    assert_eq!(capture.events().len(), 1);
}
