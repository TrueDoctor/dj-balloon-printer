//! Test-print the venue map at full size for a handful of sample
//! locations. Uses the same renderer as the receipts (`src/map.rs`), so
//! what comes out here is exactly what the runners will see. Raw bytes
//! on stdout; pipe to the printer.
//!
//! Usage:
//!     cargo run --bin print-map-test > /dev/thermal-printer

use std::io::{self, Write};

#[path = "../map.rs"]
#[allow(dead_code)]
mod map;

fn main() -> io::Result<()> {
    let stdout = io::stdout();
    let mut out = stdout.lock();

    // ESC @ init, ESC t 2 select PC850.
    out.write_all(&[0x1B, 0x40, 0x1B, 0x74, 0x02])?;

    writeln!(out, "=== Map test (PC850) ===")?;
    writeln!(out)?;

    // Samples covering: A column (shifted layout), corridor-adjacent
    // B-O rows, a bottom-right marker next to the entry arrow, and an
    // unparseable location (blank map).
    for (location, label) in [
        ("A0", "A0"),
        ("A6", "A6 (in corridor zone)"),
        ("A8", "A8 (aligned with B6)"),
        ("F5", "F5 (last top-zone row)"),
        ("O9", "O9 (bottom-right)"),
        ("", "no location (blank)"),
    ] {
        writeln!(out, "-- {} --", label)?;
        out.write_all(&map::render(location))?;
        writeln!(out)?;
    }

    out.write_all(b"\n\n\n\n")?;
    out.flush()
}
