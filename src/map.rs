//! Vibe-map renderer for balloon receipts. Emits raw PC850 bytes so the
//! box-drawing and shading glyphs render correctly on the thermal printer
//! after `ESC t 2`. The map bytes bypass windows-1252 encoding; see
//! `main::render` for how they're spliced into the receipt.
//!
//! # Venue model (NWERC 2026, "Altes Sportareal")
//!
//! 15 seat columns labelled A..=O and 10 rows labelled 0..=9. Locations
//! arrive as "letter then number" strings like `F3` or `A0`.
//!
//! Column A is a lone strip on the far left; columns B..=O are organized
//! into 7 paired blocks (BC, DE, FG, HI, JK, LM, NO) with narrow aisles
//! between pairs. A horizontal corridor splits B..=O between rows 5 and
//! 6 (top zone: 0-5, bottom zone: 6-9). Column A has no corridor — its
//! 10 seats are spread evenly down the full hall height. Consequently
//! A's bottom block (A6-A9) is shifted up by 2 rows relative to B..=O:
//!
//!   A6/A7 align vertically with the B-O corridor
//!   A8/A9 align with B6/B7
//!   No A row aligns with B8/B9 (column A's bottom is higher)
//!
//! The bottom-left of the hall has a door, reached by an L-shaped path
//! that bends from the A|BC aisle leftward under column A.
//!
//! # Rendered grid (7 lines including header)
//!
//!  A  B C  D E  F G  H I  J K  L M  N O    <- header
//!    ║    ║    ║    ║    ║    ║    ║       <- A0/A1, B0/B1..O0/O1
//!    ║    ║    ║    ║    ║    ║    ║       <- A2/A3, B2/B3..O2/O3
//!    ║    ║    ║    ║    ║    ║    ║       <- A4/A5, B4/B5..O4/O5
//!    ║░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░       <- A6/A7, corridor for B-O
//!    ║    ║    ║    ║    ║    ║    ║       <- A8/A9, B6/B7..O6/O7
//!  ╔═╝    ║    ║    ║    ║    ║    ║  <=   <- L-bend under A, B8/B9..O8/O9
//!
//! "<=" at the right end of the bottom line indicates the runners' entry
//! direction (from the bottom right, heading left). Markers are 2-wide half-blocks (▀ upper, ▄ lower).
//! Unparseable or out-of-range locations render a blank map.

// PC850 byte values.
const DBL_VERT: u8 = 0xBA; // ║
const UPPER_HALF: u8 = 0xDF; // ▀
const LOWER_HALF: u8 = 0xDC; // ▄
const SHADE_LIGHT: u8 = 0xB0; // ░
const DBL_HORIZ: u8 = 0xCD; // ═
const DBL_TL: u8 = 0xC9; // ╔
const DBL_BR: u8 = 0xBC; // ╝

const COLS: usize = 15; // A..=O
const ROWS: usize = 10; // 0..=9

/// True if there's a vertical aisle to the right of `col`. Aisles sit
/// between adjacent column pairs (A|BC, BC|DE, ...). With 0-based
/// column indices, aisles fall after even-indexed columns 0,2,4,...,12.
fn aisle_after(col: usize) -> bool {
    col < COLS - 1 && col % 2 == 0
}

#[derive(Clone, Copy)]
enum Cell {
    Empty,
    Upper,
    Lower,
}

fn cell_byte(c: Cell) -> u8 {
    match c {
        Cell::Empty => b' ',
        Cell::Upper => UPPER_HALF,
        Cell::Lower => LOWER_HALF,
    }
}

/// Parse "F3" or "A0" into (col_index, row_number). Returns None for
/// malformed input or values outside the venue. Column A is index 0,
/// O is index 14; row is the raw 0..=9 number.
fn parse(location: &str) -> Option<(usize, u8)> {
    let s = location.trim();
    let mut chars = s.chars();
    let letter = chars.next()?.to_ascii_uppercase();
    let num_str: String = chars.collect();
    let row: u8 = num_str.trim().parse().ok()?;
    if !letter.is_ascii_alphabetic() {
        return None;
    }
    let col = (letter as u32).checked_sub('A' as u32)? as usize;
    if col >= COLS || (row as usize) >= ROWS {
        return None;
    }
    Some((col, row))
}

/// Which body line does a marker land on, given column and row?
/// Returns (line_index, half) where line_index is 0..=5 (5 = bottom
/// line) and half is Cell::Upper or Cell::Lower. Returns None if the
/// (col, row) doesn't correspond to a seat (e.g. column A doesn't have
/// a seat on line 5).
fn locate(col: usize, row: u8) -> Option<(usize, Cell)> {
    if col == 0 {
        // Column A: 10 seats spread over 5 body lines (no corridor gap).
        // A0/A1 -> line 0, ..., A8/A9 -> line 4. No A seat on line 5.
        let line = (row / 2) as usize;
        if line >= 5 {
            return None;
        }
        let half = if row.is_multiple_of(2) {
            Cell::Upper
        } else {
            Cell::Lower
        };
        Some((line, half))
    } else {
        // Columns B-O: rows 0-5 in lines 0-2 (top zone), corridor on
        // line 3 (no seats), rows 6-9 in lines 4-5 (bottom zone).
        let line = match row {
            0 | 1 => 0,
            2 | 3 => 1,
            4 | 5 => 2,
            6 | 7 => 4,
            8 | 9 => 5,
            _ => return None,
        };
        let half = if row.is_multiple_of(2) {
            Cell::Upper
        } else {
            Cell::Lower
        };
        Some((line, half))
    }
}

/// Left margin shared by the header and every body line, so the column
/// letters stay aligned with the grid. Kept at 1 char so the bottom line
/// plus the entry arrow fits the receipt width without wrapping.
const MARGIN: &[u8] = b" ";

fn write_header(out: &mut Vec<u8>) {
    out.extend_from_slice(MARGIN);
    for c in 0..COLS {
        let letter = b'A' + c as u8;
        out.push(letter);
        if aisle_after(c) {
            out.extend_from_slice(b"  ");
        } else if c < COLS - 1 {
            out.push(b' ');
        }
    }
    out.push(b'\n');
}

fn write_body(out: &mut Vec<u8>, a_cell: Cell, bo_cells: &[Cell; 14]) {
    out.extend_from_slice(MARGIN);
    let a = cell_byte(a_cell);
    out.extend_from_slice(&[a, a]);
    out.push(DBL_VERT);
    for (i, &cell) in bo_cells.iter().enumerate() {
        let c = i + 1;
        let b = cell_byte(cell);
        out.extend_from_slice(&[b, b]);
        if aisle_after(c) {
            out.push(DBL_VERT);
        }
    }
    out.push(b'\n');
}

fn write_corridor(out: &mut Vec<u8>, a_cell: Cell) {
    out.extend_from_slice(MARGIN);
    let a = cell_byte(a_cell);
    out.extend_from_slice(&[a, a]);
    out.push(DBL_VERT);
    for c in 1..COLS {
        out.extend_from_slice(&[SHADE_LIGHT, SHADE_LIGHT]);
        if aisle_after(c) {
            out.push(SHADE_LIGHT);
        }
    }
    out.push(b'\n');
}

fn write_bottom(out: &mut Vec<u8>, bo_cells: &[Cell; 14], suffix: &[u8]) {
    out.extend_from_slice(MARGIN);
    // L-bend under column A: floor extends from the door (off-map left)
    // under A's two cells (╔═) and turns up into the A|BC aisle (╝).
    out.extend_from_slice(&[DBL_TL, DBL_HORIZ, DBL_BR]);
    for (i, &cell) in bo_cells.iter().enumerate() {
        let c = i + 1;
        let b = cell_byte(cell);
        out.extend_from_slice(&[b, b]);
        if aisle_after(c) {
            out.push(DBL_VERT);
        }
    }
    out.extend_from_slice(suffix);
    out.push(b'\n');
}

/// Entry arrow appended to the right end of the bottom line, pointing
/// left into the hall.
const ENTRY_ARROW: &[u8] = b" <=";

/// Render the venue map with a marker at `location` (e.g. "F3", "A0").
/// Unparseable or out-of-range locations produce a blank map (still
/// useful as a venue orientation cue).
pub fn render(location: &str) -> Vec<u8> {
    let marker = parse(location)
        .and_then(|(col, row)| locate(col, row).map(|(line, half)| (col, line, half)));

    let mut out = Vec::with_capacity(7 * 40);
    write_header(&mut out);

    // For each of the 6 body lines, compute A's cell and the 14 B-O cells.
    for line in 0..6 {
        let mut a_cell = Cell::Empty;
        let mut bo_cells = [Cell::Empty; 14];
        if let Some((col, mline, half)) = marker {
            if mline == line {
                if col == 0 {
                    a_cell = half;
                } else {
                    bo_cells[col - 1] = half;
                }
            }
        }
        match line {
            3 => write_corridor(&mut out, a_cell),
            5 => write_bottom(&mut out, &bo_cells, ENTRY_ARROW),
            _ => write_body(&mut out, a_cell, &bo_cells),
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count_byte(bytes: &[u8], b: u8) -> usize {
        bytes.iter().filter(|&&x| x == b).count()
    }

    #[test]
    fn blank_for_unparseable() {
        let map = render("");
        // No half-block markers should appear.
        assert_eq!(count_byte(&map, UPPER_HALF), 0);
        assert_eq!(count_byte(&map, LOWER_HALF), 0);
        // But the structure (corridor shading, L-bend) is still there.
        assert!(count_byte(&map, SHADE_LIGHT) > 0);
        assert!(count_byte(&map, DBL_TL) > 0);
    }

    #[test]
    fn a0_marker_appears_once() {
        let map = render("A0");
        // A0 = column A (lone), row 0 -> line 0, upper half.
        // Two ▀ bytes for the 2-wide marker.
        assert_eq!(count_byte(&map, UPPER_HALF), 2);
        assert_eq!(count_byte(&map, LOWER_HALF), 0);
    }

    #[test]
    fn a9_renders_as_lower_half_on_line_4() {
        // A9 is the last seat in column A, on line 4 (A8/A9 line).
        let map = render("A9");
        assert_eq!(count_byte(&map, LOWER_HALF), 2);
        assert_eq!(count_byte(&map, UPPER_HALF), 0);
    }

    #[test]
    fn o9_renders_in_bottom_line() {
        let map = render("O9");
        // O9 is column 14, row 9 -> line 5 (bottom). Marker should land
        // in the bottom line which is rendered by write_bottom.
        assert_eq!(count_byte(&map, LOWER_HALF), 2);
        let lines: Vec<&[u8]> = map.split(|&b| b == b'\n').collect();
        // Last non-empty line (the bottom body line) should contain ▄.
        let bottom = lines.iter().rev().find(|l| !l.is_empty()).unwrap();
        assert!(bottom.contains(&LOWER_HALF));
        // And the L-bend chars too.
        assert!(bottom.contains(&DBL_TL));
        assert!(bottom.contains(&DBL_BR));
    }

    #[test]
    fn corridor_row_has_shading() {
        let map = render("F5");
        // F5 -> column F (5), row 5, line 2, lower half. The line below
        // it (corridor, line 3) should be made of shade bytes.
        let lines: Vec<&[u8]> = map.split(|&b| b == b'\n').collect();
        // lines[0] = header, lines[1..6] = body lines 0..4, lines[6] = bottom
        // body line 3 = corridor = lines[4]
        assert!(lines[4].iter().any(|&b| b == SHADE_LIGHT));
    }

    #[test]
    fn invalid_column_renders_blank() {
        for bad in ["Z9", "P0", "11", ""] {
            let map = render(bad);
            assert_eq!(count_byte(&map, UPPER_HALF), 0, "got marker for {:?}", bad);
            assert_eq!(count_byte(&map, LOWER_HALF), 0, "got marker for {:?}", bad);
        }
    }

    #[test]
    fn invalid_row_renders_blank() {
        let map = render("A99");
        assert_eq!(count_byte(&map, UPPER_HALF), 0);
        assert_eq!(count_byte(&map, LOWER_HALF), 0);
    }

    #[test]
    fn entry_arrow_at_end_of_bottom_line() {
        let map = render("");
        // The " <=" arrow should close out the bottom line, and appear
        // nowhere else.
        let lines: Vec<&[u8]> = map.split(|&b| b == b'\n').collect();
        let bottom = lines.iter().rev().find(|l| !l.is_empty()).unwrap();
        assert!(bottom.ends_with(ENTRY_ARROW));
        assert_eq!(count_byte(&map, b'<'), 1);
        assert_eq!(count_byte(&map, b'>'), 0);
    }
}
