//! Live, in-memory view of every balloon's lifecycle for the TUI.
//!
//! The journal (`state.rs`) is the *durable* record of lifecycle events
//! and is the source of truth for crash recovery. This module is its
//! *ephemeral* counterpart: a snapshot of "what is the operator looking
//! at right now" — what's queued, what's on the printer, what just
//! finished. It is never persisted and is rebuilt from zero on restart
//! (the worker re-pushes recovered balloons as it drains them).
//!
//! The worker owns this behind an `Arc<Mutex<BalloonBoard>>` and calls
//! the transition helpers at exactly the points it already writes to the
//! journal, so the two stay in lockstep without the TUI ever touching
//! the worker's logic.

use crate::Balloon;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How a balloon left the `printing` slot. Mirrors the three terminal
/// outcomes the worker can produce after a print attempt.
#[derive(Debug, Clone)]
pub enum BalloonOutcome {
    /// Printed and DomJudge acknowledged — the happy path.
    Acked,
    /// The operator manually marked this done (key `d`) without the
    /// printer succeeding — the balloon was relayed by hand. Acked on
    /// DomJudge so it won't reprint. Rendered distinctly so an accidental
    /// keypress is obvious at a glance.
    ManualAck,
    /// Printed, but the ack was deferred (post-print status stayed
    /// dirty, or the ack call failed after retries). Will reprint on
    /// restart. The string is the operator-facing reason.
    DeferredAck(String),
    /// Never made it to a clean print. The string is the reason.
    Failed(String),
}

impl BalloonOutcome {
    /// A compact, single-cell glyph for the card's state corner. We
    /// deliberately use width-1 symbols (no emoji): emoji-presentation
    /// codepoints render as 2 cells in most terminals but `unicode-width`
    /// reports them inconsistently, which shifts the layout and leaves
    /// stray characters behind on redraw.
    pub fn icon(&self) -> &'static str {
        match self {
            BalloonOutcome::Acked => "✓",
            BalloonOutcome::ManualAck => "M",
            BalloonOutcome::DeferredAck(_) => "~",
            BalloonOutcome::Failed(_) => "✗",
        }
    }

    /// The operator-facing reason a balloon didn't cleanly ack, if any.
    /// `Acked` has none; `ManualAck` carries a fixed explanatory note so
    /// an accidental press is visible on the card.
    pub fn reason(&self) -> Option<&str> {
        match self {
            BalloonOutcome::Acked => None,
            BalloonOutcome::ManualAck => Some("manually marked done"),
            BalloonOutcome::DeferredAck(r) | BalloonOutcome::Failed(r) => Some(r.as_str()),
        }
    }

}

/// Number of finished balloons retained for the "done" column. Older
/// entries fall off the back of the ring buffer.
const RECENT_CAPACITY: usize = 50;

/// The live board the TUI renders. All three regions are snapshots of
/// the worker's progress, never the durable truth (that's the journal).
#[derive(Debug, Default)]
pub struct BalloonBoard {
    /// Fetched from DomJudge (or recovered) but not yet on the printer,
    /// oldest at the front.
    pub pending: VecDeque<Balloon>,
    /// The balloon currently being printed, if any.
    pub printing: Option<Balloon>,
    /// The last `RECENT_CAPACITY` finished balloons, newest at the
    /// front, each with how it ended.
    pub recent: VecDeque<(Balloon, BalloonOutcome)>,
}

impl BalloonBoard {
    /// A balloon was just fetched (or pulled from the recovery backlog)
    /// and is now owned locally. Mirror of `journal.fetched()`.
    pub fn fetched(&mut self, balloon: Balloon) {
        self.pending.push_back(balloon);
    }

    /// The worker has selected `balloon_id` from the pending queue and
    /// is about to print it. Moves it out of `pending` into the
    /// `printing` slot. Mirror of the point just before `write_resilient`.
    ///
    /// If the id isn't in `pending` (e.g. a recovered balloon the worker
    /// fetched directly without queuing), we synthesize nothing — the
    /// caller passes the balloon via [`start_printing_balloon`] instead.
    pub fn start_printing(&mut self, balloon_id: usize) {
        if let Some(pos) = self.pending.iter().position(|b| b.balloonid == balloon_id) {
            self.printing = self.pending.remove(pos);
        }
    }

    /// Put a specific balloon directly into the `printing` slot, used
    /// for recovered balloons that were never in `pending`.
    pub fn start_printing_balloon(&mut self, balloon: Balloon) {
        self.printing = Some(balloon);
    }

    /// Move the currently-printing balloon back to the front of `pending`
    /// (no-op if nothing is printing). Used when a print is interrupted
    /// by a pause, so the balloon isn't lost and is the next one served
    /// on resume.
    pub fn requeue_printing(&mut self) {
        if let Some(b) = self.printing.take() {
            self.pending.push_front(b);
        }
    }

    /// Terminal transition: the balloon identified by `balloon_id`
    /// finished with `outcome`. Push it onto the front of `recent`
    /// (newest-first) and evict the oldest card once the ring buffer is
    /// full.
    ///
    /// Normally the balloon is sitting in the `printing` slot. But a
    /// `Failed` outcome can fire *before* the worker ever called
    /// `start_printing` (e.g. a journal write failed at fetch time), so
    /// we fall back to plucking the balloon out of `pending`. That keeps
    /// every failure visible on the board instead of silently vanishing.
    pub fn outcome(&mut self, balloon_id: usize, outcome: BalloonOutcome) {
        let balloon = match self.printing.take_if(|b| b.balloonid == balloon_id) {
            Some(b) => Some(b),
            None => {
                // Not the one on the printer — maybe it never got there.
                // Clear a stale slot only if it matches nothing, and look
                // in pending for the failed balloon.
                self.pending
                    .iter()
                    .position(|b| b.balloonid == balloon_id)
                    .and_then(|pos| self.pending.remove(pos))
            }
        };

        if let Some(balloon) = balloon {
            self.recent.push_front((balloon, outcome));
            while self.recent.len() > RECENT_CAPACITY {
                self.recent.pop_back();
            }
        }
    }
}

/// Health classification of the DomJudge connection, derived from how
/// recently the worker last fetched successfully and whether the last
/// attempt errored. Mirrors `PrinterStatus`'s green/yellow/red model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DjHealth {
    /// Fetched successfully within the last 5s.
    Connected,
    /// Last success was 5–30s ago — slow but probably fine.
    Stale,
    /// No success in over 30s, or the last attempt errored.
    Down,
}

/// Live view of the DomJudge connection for the TUI. Updated by the
/// worker's fetch loop: `mark_success` on every good fetch,
/// `mark_failure` on every fetch error.
#[derive(Debug)]
pub struct DomJudgeStatus {
    /// When the most recent fetch succeeded. `None` until the first one.
    pub last_success: Option<Instant>,
    /// The most recent fetch error message, cleared on the next success.
    pub last_error: Option<String>,
    /// Number of fetch failures since the last success.
    pub consecutive_failures: u32,
}

impl Default for DomJudgeStatus {
    fn default() -> Self {
        Self {
            last_success: None,
            last_error: None,
            consecutive_failures: 0,
        }
    }
}

impl DomJudgeStatus {
    /// Record a successful fetch: stamp the time, clear any error streak.
    pub fn mark_success(&mut self) {
        self.last_success = Some(Instant::now());
        self.last_error = None;
        self.consecutive_failures = 0;
    }

    /// Record a fetch failure with its reason.
    pub fn mark_failure(&mut self, reason: String) {
        self.last_error = Some(reason);
        self.consecutive_failures += 1;
    }

    /// Seconds since the last successful fetch, if there's ever been one.
    pub fn age(&self) -> Option<Duration> {
        self.last_success.map(|t| t.elapsed())
    }

    /// Green/yellow/red classification. A pending error always drops us
    /// to `Down` regardless of how recent the last success was.
    pub fn health(&self) -> DjHealth {
        if self.last_error.is_some() {
            return DjHealth::Down;
        }
        match self.age() {
            Some(age) if age <= Duration::from_secs(5) => DjHealth::Connected,
            Some(age) if age <= Duration::from_secs(30) => DjHealth::Stale,
            // Either >30s stale, or no fetch has ever completed yet.
            _ => DjHealth::Down,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn mk(id: usize) -> Balloon {
        Balloon {
            problem: "A".to_string(),
            team: format!("Team {id}"),
            location: Some("F3".to_string()),
            affiliation: None,
            affiliationid: None,
            total: HashMap::new(),
            balloonid: id,
            time: None,
        }
    }

    #[test]
    fn fetch_print_ack_flows_through_regions() {
        let mut b = BalloonBoard::default();
        b.fetched(mk(1));
        assert_eq!(b.pending.len(), 1);

        b.start_printing(1);
        assert!(b.pending.is_empty());
        assert_eq!(b.printing.as_ref().unwrap().balloonid, 1);

        b.outcome(1, BalloonOutcome::Acked);
        assert!(b.printing.is_none());
        assert_eq!(b.recent.len(), 1);
        assert_eq!(b.recent[0].0.balloonid, 1);
    }

    #[test]
    fn recent_is_newest_first_and_capped() {
        let mut b = BalloonBoard::default();
        for id in 0..(RECENT_CAPACITY + 10) {
            b.start_printing_balloon(mk(id));
            b.outcome(id, BalloonOutcome::Acked);
        }
        assert_eq!(b.recent.len(), RECENT_CAPACITY);
        // newest at the front
        assert_eq!(b.recent[0].0.balloonid, RECENT_CAPACITY + 9);
        // oldest survivor: ids 10..=59 remain, so the back is id 10
        assert_eq!(b.recent[RECENT_CAPACITY - 1].0.balloonid, 10);
    }

    #[test]
    fn failure_before_printing_is_pulled_from_pending() {
        let mut b = BalloonBoard::default();
        b.fetched(mk(7));
        // never started printing; fails at fetch-time
        b.outcome(7, BalloonOutcome::Failed("journal".to_string()));
        assert!(b.pending.is_empty());
        assert_eq!(b.recent.len(), 1);
        assert!(matches!(b.recent[0].1, BalloonOutcome::Failed(_)));
    }
}
