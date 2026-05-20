//! Charset survey: prints a 16x16 byte grid for each of a handful of
//! ESC/POS code pages, so we can eyeball which glyphs (especially
//! box-drawing and half-block characters) the printer actually has in
//! its firmware. The output is raw ESC/POS bytes on stdout; pipe to the
//! printer device or to a file.
//!
//! Usage:
//!     cargo run --bin print-charset > /dev/thermal-printer
//!     cargo run --bin print-charset > charset.bin   # inspect first
//!
//! Each page section: ESC @ (init), ESC t n (select code page n), a
//! header line, then 14 rows showing bytes 0x20..=0xFF as raw bytes.
//! Rows 0x0 and 0x1 are skipped because 0x00..=0x1F are control bytes
//! the printer interprets, not glyphs.
//!
//! Note: this binary does NOT go through windows-1252 sanitization. It
//! writes raw bytes per code page, which is the whole point.

use std::io::{self, Write};

/// ESC/POS code pages we want to survey. The number is the argument to
/// `ESC t n`. Names are what they're commonly called in Epson docs and
/// matching clones; firmware support varies, so if a page is missing
/// the printer will typically fall back to the default page silently
/// (you'll see the same glyphs as page 0).
const CODE_PAGES: &[(u8, &str)] = &[
    (0, "PC437 (USA, Standard Europe)"),
    (2, "PC850 (Multilingual Latin 1)"),
    (16, "WPC1252 (Windows-1252)"),
];

fn write_page(out: &mut impl Write, page: u8, name: &str) -> io::Result<()> {
    // ESC @ — initialize printer (clears formatting, ensures known state).
    out.write_all(&[0x1B, 0x40])?;
    // ESC t n — select character code table n.
    out.write_all(&[0x1B, 0x74, page])?;

    // Header. ASCII only, safe on any code page.
    writeln!(out, "== Code page {} ({}) ==", page, name)?;
    writeln!(out, "    0 1 2 3 4 5 6 7 8 9 A B C D E F")?;

    // Rows 0x20..=0xFF. 0x00..=0x1F are control bytes, not glyphs.
    for high in 0x2u8..=0xFu8 {
        // Row label, e.g. "2x  ".
        write!(out, "{:X}x  ", high)?;
        for low in 0x0u8..=0xFu8 {
            let byte = (high << 4) | low;
            // Bytes that the printer interprets as control even mid-text:
            //   0x0A LF, 0x0D CR — only relevant in low rows, but the
            //   printer will also act on a stray ESC (0x1B) byte. None
            //   of those fall in 0x20..=0xFF, so we can write directly.
            out.write_all(&[byte])?;
            // Space between cells so glyphs don't visually merge.
            out.write_all(b" ")?;
        }
        out.write_all(b"\n")?;
    }

    // Trailing blank lines so successive pages don't run together and
    // so the last page has room to feed clear of the cutter.
    out.write_all(b"\n\n")?;
    Ok(())
}

fn main() -> io::Result<()> {
    let stdout = io::stdout();
    let mut out = stdout.lock();

    for &(page, name) in CODE_PAGES {
        write_page(&mut out, page, name)?;
    }

    // Final feed so the receipt clears the print head / cutter.
    out.write_all(b"\n\n\n\n")?;
    out.flush()
}
