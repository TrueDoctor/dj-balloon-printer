//! Per-frame snapshots of the shared state.
//!
//! The brief is explicit: don't hold the shared-state locks while
//! drawing. Each frame we lock each `Arc<Mutex<…>>` exactly once, copy
//! out just what the widgets need, release the lock, and render purely
//! from these owned structs. This keeps the worker's locks contended for
//! microseconds even at 10 FPS, and makes the render code lock-free.

use crate::Balloon;
use crate::board::{BalloonBoard, BalloonOutcome, DjHealth, DomJudgeStatus};
use crate::status::PrinterStatus;
use crate::tui::log_layer::LogLine;

/// Everything the dashboard needs for one frame, owned (no locks held).
pub struct FrameSnapshot {
    pub printer: PrinterStatus,
    pub printed: u64,
    pub retries: u64,
    pub last_error: Option<String>,
    pub paused: bool,

    pub pending: Vec<Balloon>,
    pub printing: Vec<Balloon>,
    pub recent: Vec<(Balloon, BalloonOutcome)>,
}

/// DomJudge view, separated so the pane signature is small.
pub struct DjSnapshot {
    pub health: DjHealth,
    pub age_secs: Option<u64>,
    pub last_error: Option<String>,
}

impl DjSnapshot {
    pub fn from(dj: &DomJudgeStatus) -> Self {
        Self {
            health: dj.health(),
            age_secs: dj.age().map(|d| d.as_secs()),
            last_error: dj.last_error.clone(),
        }
    }
}

impl FrameSnapshot {
    /// Build from a board snapshot plus the scalar bits gathered by the
    /// caller (which already holds those locks briefly).
    pub fn from_board(
        board: &BalloonBoard,
        printer: PrinterStatus,
        printed: u64,
        retries: u64,
        last_error: Option<String>,
        paused: bool,
    ) -> Self {
        Self {
            printer,
            printed,
            retries,
            last_error,
            paused,
            pending: board.pending.iter().cloned().collect(),
            printing: board.printing.iter().cloned().collect(),
            recent: board.recent.iter().cloned().collect(),
        }
    }
}

/// Copy the visible tail of the log ring buffer.
pub fn snapshot_logs(buf: &std::collections::VecDeque<LogLine>) -> Vec<LogLine> {
    buf.iter().cloned().collect()
}
