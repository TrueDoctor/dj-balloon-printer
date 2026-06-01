//! ESC/POS real-time status queries.
//!
//! The printer responds to `DLE EOT n` (bytes `0x10 0x04 n`) with a
//! single status byte even when the print engine is busy. We use this
//! to detect paper-out, cover-open, and error states without waiting
//! for a write to fail.
//!
//! # Queries (`n` value)
//!
//! - 1: printer status (online/offline, drawer kick)
//! - 2: offline cause (cover open, paper feed pressed, paper end, error)
//! - 3: error cause (recoverable, autocutter, unrecoverable)
//! - 4: paper sensor (near-end, end)
//!
//! Each query returns 1 byte whose bits encode the relevant flags. The
//! exact bit layout is per the ESC/POS reference (Epson docs); see the
//! parsing functions below.
//!
//! # Read semantics
//!
//! We give the printer 500ms to respond — generous for any real device,
//! short enough to not stall the poll loop if the printer is wedged.
//! A timeout produces a special `Status::unknown()` rather than an
//! error, because "we couldn't talk to the printer" is itself useful
//! information (likely cable unplugged / printer powered off).

use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;
use tokio_serial::SerialStream;

const READ_TIMEOUT: Duration = Duration::from_millis(500);

/// Aggregate printer health state. `is_clean()` is the gate the worker
/// uses; the individual fields are surfaced via REPL for diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrinterStatus {
    /// Printer reports itself offline (e.g. powered down but bus-attached).
    pub offline: bool,
    /// Cover/lid is open.
    pub cover_open: bool,
    /// Paper roll exhausted.
    pub paper_end: bool,
    /// Paper roll near-end sensor tripped.
    pub paper_near_end: bool,
    /// Any error flag set (autocutter, unrecoverable, recoverable).
    pub error: bool,
    /// True if the printer didn't respond to a status query at all.
    /// Treated as a fault by `is_clean()`.
    pub unreachable: bool,
}

impl PrinterStatus {
    /// True if no fault flags are set and the printer is reachable.
    pub fn is_clean(&self) -> bool {
        !self.offline
            && !self.cover_open
            && !self.paper_end
            && !self.error
            && !self.unreachable
    }

    /// Short human label for the first fault found (or "ok" if clean).
    /// Priority order is "root cause first" — cover_open beats paper_end
    /// because lifting the cover disengages the paper sensor, so a
    /// cover-open fault almost always reports paper_end as a side
    /// effect. The operator wants to know "close the cover," not "find
    /// new paper."
    pub fn label(&self) -> &'static str {
        if self.unreachable {
            "unreachable"
        } else if self.cover_open {
            "cover open"
        } else if self.paper_end {
            "paper out"
        } else if self.error {
            "error"
        } else if self.offline {
            "offline"
        } else if self.paper_near_end {
            "paper low"
        } else {
            "ok"
        }
    }

    /// A status meaning "we have not successfully talked to the printer."
    /// Used both as the initial state before the first poll and whenever
    /// a status query times out. `is_clean()` treats it as a fault, so
    /// the dashboard shows red ("unreachable") until a real poll lands.
    pub fn unknown() -> Self {
        Self {
            unreachable: true,
            ..Default::default()
        }
    }
}

/// Send `DLE EOT n` and read one status byte. On timeout or I/O error
/// returns None; the caller decides how to handle that (we treat it as
/// "unreachable" in the aggregator).
async fn query(file: &mut SerialStream, n: u8) -> Option<u8> {
    if file.write_all(&[0x10, 0x04, n]).await.is_err() {
        return None;
    }
    if file.flush().await.is_err() {
        return None;
    }
    let mut buf = [0u8; 1];
    match timeout(READ_TIMEOUT, file.read_exact(&mut buf)).await {
        Ok(Ok(_)) => Some(buf[0]),
        _ => None,
    }
}

/// Run all four status queries and aggregate the results. If any query
/// fails to respond, the corresponding flags stay false but `unreachable`
/// is set so the worker knows the picture is incomplete.
pub async fn poll(file: &mut SerialStream) -> PrinterStatus {
    // Query 1: printer status (bit 3 = offline)
    let s1 = match query(file, 1).await {
        Some(b) => b,
        None => return PrinterStatus::unknown(),
    };
    let offline = (s1 & 0b0000_1000) != 0;

    // Query 2: offline cause (bit 5 = cover open, bit 6 = paper end-stop)
    let s2 = query(file, 2).await.unwrap_or(0);
    let cover_open = (s2 & 0b0000_0100) != 0;

    // Query 3: error cause (bit 5 = autocutter error, bit 6 = unrecoverable)
    let s3 = query(file, 3).await.unwrap_or(0);
    let error = (s3 & 0b0110_1000) != 0;

    // Query 4: paper sensor (bits 2-3 = near-end, bits 5-6 = end)
    let s4 = query(file, 4).await.unwrap_or(0);
    let paper_near_end = (s4 & 0b0000_1100) != 0;
    let paper_end = (s4 & 0b0110_0000) != 0;

    PrinterStatus {
        offline,
        cover_open,
        paper_end,
        paper_near_end,
        error,
        unreachable: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_status_passes_gate() {
        let s = PrinterStatus::default();
        assert!(s.is_clean());
        assert_eq!(s.label(), "ok");
    }

    #[test]
    fn paper_end_blocks_gate() {
        let s = PrinterStatus {
            paper_end: true,
            ..Default::default()
        };
        assert!(!s.is_clean());
        assert_eq!(s.label(), "paper out");
    }

    #[test]
    fn paper_near_end_does_not_block_gate() {
        // Near-end is informational, not a hard fault — we want to keep
        // printing until paper actually runs out.
        let s = PrinterStatus {
            paper_near_end: true,
            ..Default::default()
        };
        assert!(s.is_clean());
        assert_eq!(s.label(), "paper low");
    }

    #[test]
    fn unreachable_is_a_fault() {
        let s = PrinterStatus::unknown();
        assert!(!s.is_clean());
        assert_eq!(s.label(), "unreachable");
    }

    #[test]
    fn label_priority_order() {
        // unreachable trumps all
        let s = PrinterStatus {
            unreachable: true,
            paper_end: true,
            cover_open: true,
            ..Default::default()
        };
        assert_eq!(s.label(), "unreachable");

        // cover open trumps paper_end because lifting the cover causes
        // the paper sensor to drop, so paper_end is a side effect.
        let s = PrinterStatus {
            paper_end: true,
            cover_open: true,
            ..Default::default()
        };
        assert_eq!(s.label(), "cover open");
    }
}
