//! A `tracing_subscriber::Layer` that captures log events into an
//! in-memory ring buffer for the TUI's log pane.
//!
//! Why a custom layer instead of the default `fmt` layer: while the TUI
//! owns the alternate screen, *nothing* may write to stdout — a stray
//! `println!`-style log line scribbles over the dashboard. So we install
//! this layer as the *only* consumer of tracing events. It never touches
//! stdout; it just appends a formatted line to a shared `VecDeque` that
//! the render loop reads each frame.
//!
//! Each captured line is pre-rendered to (level, timestamp, text) so the
//! widget can color by level without re-parsing.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

/// Number of log lines retained. The brief asks for ~200.
pub const LOG_CAPACITY: usize = 200;

/// One captured log event, flattened for rendering.
#[derive(Debug, Clone)]
pub struct LogLine {
    /// Wall-clock capture time, for the `HH:MM:SS` column.
    pub at: SystemTime,
    pub level: Level,
    /// The event's `message` plus any structured key=value fields,
    /// joined into one human-readable string.
    pub text: String,
}

/// Shared handle to the captured log buffer. Cheap to clone (`Arc`).
pub type LogBuffer = Arc<Mutex<VecDeque<LogLine>>>;

/// The tracing layer. Holds the shared buffer it appends into.
pub struct TuiLogLayer {
    buffer: LogBuffer,
}

impl TuiLogLayer {
    /// Create a layer plus the buffer handle the TUI should read from.
    pub fn new() -> (Self, LogBuffer) {
        let buffer: LogBuffer = Arc::new(Mutex::new(VecDeque::with_capacity(LOG_CAPACITY)));
        (
            Self {
                buffer: buffer.clone(),
            },
            buffer,
        )
    }
}

/// Walks an event's fields and concatenates them into one line. The
/// special `message` field (what you pass as the format string to
/// `info!("...")`) is rendered bare; every other field is rendered as
/// `key=value` so structured context like `balloon_id=42` survives.
#[derive(Default)]
struct LineVisitor {
    message: String,
    fields: String,
}

impl Visit for LineVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            // The primary message; keep it unprefixed.
            let _ = write!(self.message, "{:?}", value);
            // `{:?}` on a string adds quotes; strip the obvious pair.
            if self.message.starts_with('"') && self.message.ends_with('"') {
                self.message = self.message[1..self.message.len() - 1].to_string();
            }
        } else {
            if !self.fields.is_empty() {
                self.fields.push(' ');
            }
            let _ = write!(self.fields, "{}={:?}", field.name(), value);
        }
    }
}

impl<S> Layer<S> for TuiLogLayer
where
    S: Subscriber,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = LineVisitor::default();
        event.record(&mut visitor);

        let text = if visitor.fields.is_empty() {
            visitor.message
        } else if visitor.message.is_empty() {
            visitor.fields
        } else {
            format!("{}  {}", visitor.message, visitor.fields)
        };

        let line = LogLine {
            at: SystemTime::now(),
            level: *event.metadata().level(),
            text,
        };

        if let Ok(mut buf) = self.buffer.lock() {
            buf.push_back(line);
            while buf.len() > LOG_CAPACITY {
                buf.pop_front();
            }
        }
    }
}
