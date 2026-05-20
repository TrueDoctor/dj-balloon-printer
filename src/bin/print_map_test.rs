//! Test-print the proposed ASCII venue map at full size, using PC850
//! box-drawing and half-block glyphs directly. Raw bytes on stdout;
//! pipe to the printer.
//!
//! Usage:
//!     cargo run --bin print-map-test > /dev/thermal-printer
//!
//! Venue model (matches stuhlplan_intern.jpg):
//!   - 15 columns: A (lone) and 7 pairs BC, DE, FG, HI, JK, LM, NO
//!   - Column A has 10 seats A0-A9 spread evenly over the full hall height
//!   - Columns B-O have 10 seats each split by a horizontal corridor:
//!       rows 0-5 above, rows 6-9 below
//!   - A's bottom block (A6-A9) is shifted up by 2 rows relative to B-O,
//!     so A6/A7 align vertically with the corridor, A8/A9 align with B/.../O 6/7
//!   - Below A9 (i.e. aligned with B/.../O 8/9) column A has no seats
//!
//! Rendered grid (6 body lines, 2 real rows per line):
//!
//!   text line | A col data | B-O col data
//!   ----------|------------|--------------
//!   1         | A0 / A1    | B0 / B1 .. O0 / O1
//!   2         | A2 / A3    | B2 / B3 .. O2 / O3
//!   3         | A4 / A5    | B4 / B5 .. O4 / O5
//!   4         | A6 / A7    | corridor (░░ shaded)
//!   5         | A8 / A9    | B6 / B7 .. O6 / O7
//!   6         | (blank)    | B8 / B9 .. O8 / O9
//!
//! Each column is 2 cells wide (letter + trailing space). Markers are 2
//! wide (▀▀ upper, ▄▄ lower) and fill the column's cells.
//!
//! "=>" in the top-left margin of the first body line indicates the
//! direction runners enter the hall.
//!
//! Width budget (target <= 42 chars):
//!   margin (2) + "A " (2) + 7 * "║B C " (35) = 39 chars

use std::io::{self, Write};

// PC850 byte values for the glyphs we use.
const DBL_VERT: u8 = 0xBA; // ║
const UPPER_HALF: u8 = 0xDF; // ▀
const LOWER_HALF: u8 = 0xDC; // ▄
const SHADE_LIGHT: u8 = 0xB0; // ░
const DBL_HORIZ: u8 = 0xCD; // ═
const DBL_TL: u8 = 0xC9; // ╔
const DBL_BR: u8 = 0xBC; // ╝

const COLS: usize = 15; // A..=O

/// True if there's a vertical aisle to the right of `col`.
/// Aisles after columns A(0), C(2), E(4), G(6), I(8), K(10), M(12).
fn aisle_after(col: usize) -> bool {
    col < COLS - 1 && col % 2 == 0
}

#[derive(Clone, Copy)]
enum Cell {
    /// No marker, walkway/empty.
    Empty,
    /// Marker in the upper of the two real rows packed into this line.
    Upper,
    /// Marker in the lower of the two real rows packed into this line.
    Lower,
}

fn cell_byte(c: Cell) -> u8 {
    match c {
        Cell::Empty => b' ',
        Cell::Upper => UPPER_HALF,
        Cell::Lower => LOWER_HALF,
    }
}

/// Header row showing column letters. Two-space left margin keeps
/// alignment with body lines (where the margin holds the "=>" arrow on
/// line 1 and spaces elsewhere).
fn write_header(out: &mut dyn Write) -> io::Result<()> {
    out.write_all(b"   ")?; // margin (3 chars to leave room for "=> ")
    for c in 0..COLS {
        let letter = (b'A' + c as u8) as char;
        write!(out, "{}", letter)?;
        if aisle_after(c) {
            // Two spaces where the body has ` ║` — keeps column alignment
            // and visually groups the pair without a hard separator.
            out.write_all(b"  ")?;
        } else if c < COLS - 1 {
            out.write_all(b" ")?;
        }
    }
    out.write_all(b"\n")?;
    Ok(())
}

/// Write a body line. `a_cell` is the rendering for column A; `bo_cells`
/// is an array of length 14 (columns B..=O); `margin` is the 3-char
/// left margin (either "=> " for the first body line or "   " otherwise).
fn write_body(
    out: &mut dyn Write,
    margin: &[u8; 3],
    a_cell: Cell,
    bo_cells: &[Cell; 14],
) -> io::Result<()> {
    out.write_all(margin)?;
    // Column A.
    let a = cell_byte(a_cell);
    out.write_all(&[a, a])?;
    if aisle_after(0) {
        out.write_all(&[DBL_VERT])?;
    }
    // Columns B..=O.
    for (i, &cell) in bo_cells.iter().enumerate() {
        let c = i + 1; // global column index
        let b = cell_byte(cell);
        out.write_all(&[b, b])?;
        if aisle_after(c) {
            out.write_all(&[DBL_VERT])?;
        }
    }
    out.write_all(b"\n")?;
    Ok(())
}

/// Write the bottom-most body line, which has a special L-bend in the
/// A region: column A's cells become `╔═` (the floor leading from the
/// door under A) and the A|BC aisle becomes `╝` (the floor turning up
/// into the aisle). Columns B-O render normally.
fn write_bottom(
    out: &mut dyn Write,
    margin: &[u8; 3],
    bo_cells: &[Cell; 14],
) -> io::Result<()> {
    out.write_all(margin)?;
    // Column A: ╔═ (floor from door, extending right under A).
    out.write_all(&[DBL_TL, DBL_HORIZ])?;
    // A|BC aisle position: ╝ (floor turns up into the aisle above).
    out.write_all(&[DBL_BR])?;
    // Columns B..=O: normal cells.
    for (i, &cell) in bo_cells.iter().enumerate() {
        let c = i + 1;
        let b = cell_byte(cell);
        out.write_all(&[b, b])?;
        if aisle_after(c) {
            out.write_all(&[DBL_VERT])?;
        }
    }
    out.write_all(b"\n")?;
    Ok(())
}

/// Write the corridor line: column A has its own seat pair (A6/A7) so
/// that cell follows the normal marker rules; columns B..=O are shaded
/// floor (no seats here). The A|BC aisle stays vertical since A is one
/// continuous strip — the corridor doesn't pass through A.
fn write_corridor(
    out: &mut dyn Write,
    margin: &[u8; 3],
    a_cell: Cell,
) -> io::Result<()> {
    out.write_all(margin)?;
    // Column A: regular marker or empty.
    let a = cell_byte(a_cell);
    out.write_all(&[a, a])?;
    // A|BC aisle is uninterrupted vertical.
    out.write_all(&[DBL_VERT])?;
    // Columns B..=O: solid shading at the same width as a body row.
    // 2 shade bytes per column + 1 shade byte at each aisle position
    // (between pairs only, matching where DBL_VERT sits in write_body).
    for c in 1..COLS {
        out.write_all(&[SHADE_LIGHT, SHADE_LIGHT])?;
        if aisle_after(c) {
            out.write_all(&[SHADE_LIGHT])?;
        }
    }
    out.write_all(b"\n")?;
    Ok(())
}

/// Render one full map. `marker_col` is 0..=14 (A=0, O=14); `marker_row`
/// is 0..=9 in real venue coordinates. Returns the rendered byte stream
/// to `out`.
fn write_map(
    out: &mut dyn Write,
    label: &str,
    marker_col: usize,
    marker_row: u8,
) -> io::Result<()> {
    writeln!(out, "-- {} --", label)?;
    write_header(out)?;

    // Cell content for column A on each of the 6 body lines.
    // A's mapping: A0/A1 -> line 0, A2/A3 -> line 1, A4/A5 -> line 2,
    //              A6/A7 -> line 3 (corridor), A8/A9 -> line 4,
    //              (blank) -> line 5.
    let a_line = |line: usize| -> Cell {
        if marker_col != 0 {
            return Cell::Empty;
        }
        let (upper_row, lower_row) = match line {
            0 => (0, 1),
            1 => (2, 3),
            2 => (4, 5),
            3 => (6, 7),
            4 => (8, 9),
            _ => return Cell::Empty,
        };
        if marker_row == upper_row {
            Cell::Upper
        } else if marker_row == lower_row {
            Cell::Lower
        } else {
            Cell::Empty
        }
    };

    // Cell content for each of B..=O on each line. B-O mapping:
    // line 0 -> rows 0/1, line 1 -> 2/3, line 2 -> 4/5,
    // line 3 -> CORRIDOR (no seats),
    // line 4 -> rows 6/7, line 5 -> rows 8/9.
    let bo_line = |line: usize| -> [Cell; 14] {
        let mut cells = [Cell::Empty; 14];
        if marker_col == 0 {
            return cells; // marker is in A, none of B-O
        }
        let (upper_row, lower_row) = match line {
            0 => (0, 1),
            1 => (2, 3),
            2 => (4, 5),
            3 => return cells, // corridor: no seats
            4 => (6, 7),
            5 => (8, 9),
            _ => return cells,
        };
        let idx = marker_col - 1; // 0..=13 for B..=O
        if marker_row == upper_row {
            cells[idx] = Cell::Upper;
        } else if marker_row == lower_row {
            cells[idx] = Cell::Lower;
        }
        cells
    };

    // Line 1: "=> " margin to mark the runners' entry.
    write_body(out, b"=> ", a_line(0), &bo_line(0))?;
    write_body(out, b"   ", a_line(1), &bo_line(1))?;
    write_body(out, b"   ", a_line(2), &bo_line(2))?;
    write_corridor(out, b"   ", a_line(3))?;
    write_body(out, b"   ", a_line(4), &bo_line(4))?;
    write_bottom(out, b"   ", &bo_line(5))?;

    out.write_all(b"\n")?;
    Ok(())
}

fn main() -> io::Result<()> {
    let stdout = io::stdout();
    let mut out = stdout.lock();

    // ESC @ init, ESC t 2 select PC850.
    out.write_all(&[0x1B, 0x40, 0x1B, 0x74, 0x02])?;

    writeln!(out, "=== Map test (PC850) ===")?;
    writeln!(out)?;

    // Samples covering: A column (shifted layout), corridor-adjacent
    // B-O rows, and a bottom-right marker that A cannot reach.
    write_map(&mut out, "A0", 0, 0)?;
    write_map(&mut out, "A6 (in corridor zone)", 0, 6)?;
    write_map(&mut out, "A8 (aligned with B6)", 0, 8)?;
    write_map(&mut out, "F5 (last top-zone row)", 5, 5)?;
    write_map(&mut out, "O9 (bottom-right)", 14, 9)?;

    out.write_all(b"\n\n\n\n")?;
    out.flush()
}
