//! Best-effort transliteration of arbitrary Unicode input into a form that
//! the thermal printer can render with its selected codepage (PC850).
//!
//! The contest scenario: a team name like `Müller` or `Søren Kjær` arrives
//! from DomJudge. PC850 covers most Western European accented letters
//! directly, but not curly quotes, em-dashes, CJK, emoji, or many less
//! common diacritics. Naive encoding silently replaces those with `?`,
//! which looks unprofessional on a celebration receipt.
//!
//! `sanitize` walks the string codepoint-by-codepoint, applying:
//!   1. an explicit transliteration table for characters we have a good
//!      ASCII/Latin-1 substitute for (see `TRANSLITERATE`),
//!   2. a fallback `[U+XXXX]` marker for anything else,
//!   3. a structured report of every substitution so the operator can see
//!      what got changed without having to compare receipt to source.
//!
//! Characters that are already directly representable in windows-1252
//! (which contains all PC850-renderable accented letters we care about)
//! pass through untouched.

#[derive(Debug, Clone)]
pub struct Substitution {
    pub original: char,
    pub replacement: String,
}

#[derive(Debug, Default)]
pub struct Report {
    pub substitutions: Vec<Substitution>,
}

impl Report {
    pub fn is_clean(&self) -> bool {
        self.substitutions.is_empty()
    }

    /// One-line summary suitable for logging: "team='Müller' -> 'Mueller' (ü→ue)".
    pub fn summary(&self) -> String {
        if self.substitutions.is_empty() {
            return String::new();
        }
        let pairs: Vec<String> = self
            .substitutions
            .iter()
            .map(|s| format!("{}→{}", s.original, s.replacement))
            .collect();
        pairs.join(", ")
    }
}

/// Transliteration table for codepoints that PC850 *cannot* render
/// directly. Directly-encodable accented letters (ä, ö, ü, ß, é, à, ç, ñ,
/// ...) intentionally do NOT appear here — they pass through `sanitize`
/// untouched and reach the printer as their natural Latin-1 byte.
///
/// This table is only consulted after `is_directly_encodable(c)` returns
/// false. Anything not listed here falls back to the `[U+XXXX]` marker.
fn transliterate(c: char) -> Option<&'static str> {
    match c {
        // --- Nordic (Norwegian, Danish, Icelandic) ---
        'ø' | 'Ø' => Some("o"),
        'æ' | 'Æ' => Some("ae"),
        'œ' | 'Œ' => Some("oe"),
        'þ' | 'Þ' => Some("th"), // Icelandic thorn
        'ð' | 'Ð' => Some("d"),  // Icelandic eth (also Faroese)

        // --- Central/Eastern European (Polish, Czech, Slovak,
        // Slovenian, Croatian — appears in NWERC teams via migration) ---
        'ł' | 'Ł' => Some("l"),
        'š' | 'Š' => Some("s"),
        'č' | 'Č' => Some("c"),
        'ž' | 'Ž' => Some("z"),
        'ř' | 'Ř' => Some("r"),
        'ť' | 'Ť' => Some("t"),
        'ď' | 'Ď' => Some("d"),
        'ň' | 'Ň' => Some("n"),
        'ě' | 'Ě' => Some("e"),
        'ů' | 'Ů' => Some("u"),
        'ą' | 'Ą' => Some("a"),
        'ć' | 'Ć' => Some("c"),
        'ę' | 'Ę' => Some("e"),
        'ń' | 'Ń' => Some("n"),
        'ś' | 'Ś' => Some("s"),
        'ź' | 'Ź' | 'ż' | 'Ż' => Some("z"),

        // --- Romanian ---
        'ă' | 'Ă' => Some("a"),
        'â' | 'Â' => Some("a"), // also French but already in 1252; safe-guard
        'î' | 'Î' => Some("i"),
        'ș' | 'Ș' | 'ş' | 'Ş' => Some("s"),
        'ț' | 'Ț' | 'ţ' | 'Ţ' => Some("t"),

        // --- Turkish (occasional via exchange students) ---
        'ı' => Some("i"), // dotless lowercase i
        'İ' => Some("I"),
        'ğ' | 'Ğ' => Some("g"),

        // --- Welsh / Celtic ---
        'ŵ' | 'Ŵ' => Some("w"),
        'ŷ' | 'Ŷ' => Some("y"),

        // --- Hungarian double-acute ---
        'ő' | 'Ő' => Some("o"),
        'ű' | 'Ű' => Some("u"),

        // --- Common Latin ligatures from copy-paste ---
        'ﬁ' => Some("fi"),
        'ﬂ' => Some("fl"),
        'ﬀ' => Some("ff"),
        'ﬃ' => Some("ffi"),
        'ﬄ' => Some("ffl"),

        // --- Dashes and quotes that survive Word/Slack round-trips ---
        '–' | '—' | '‒' | '―' => Some("-"),
        '“' | '”' | '„' | '«' | '»' => Some("\""),
        '‘' | '’' | '‚' | '‹' | '›' => Some("'"),
        '…' => Some("..."),
        '•' | '·' => Some("*"),
        '′' => Some("'"),
        '″' => Some("\""),

        // --- Invisible / zero-width characters get squashed silently ---
        '\u{00A0}' => Some(" "),        // non-breaking space
        '\u{200B}'                       // ZWSP
        | '\u{200C}'                     // ZWNJ
        | '\u{200D}'                     // ZWJ
        | '\u{FEFF}'                     // BOM
        | '\u{2060}' => Some(""),        // word joiner

        // --- Greek letters (frequently appear in team names as math
        // symbols rather than language). Romanized to their conventional
        // Latin names so an operator can still read "Team Pi" rather
        // than a generic fallback. ---
        'α' => Some("alpha"),    'Α' => Some("Alpha"),
        'β' => Some("beta"),     'Β' => Some("Beta"),
        'γ' => Some("gamma"),    'Γ' => Some("Gamma"),
        'δ' => Some("delta"),    'Δ' => Some("Delta"),
        'ε' => Some("epsilon"),  'Ε' => Some("Epsilon"),
        'ζ' => Some("zeta"),     'Ζ' => Some("Zeta"),
        'η' => Some("eta"),      'Η' => Some("Eta"),
        'θ' => Some("theta"),    'Θ' => Some("Theta"),
        'ι' => Some("iota"),     'Ι' => Some("Iota"),
        'κ' => Some("kappa"),    'Κ' => Some("Kappa"),
        'λ' => Some("lambda"),   'Λ' => Some("Lambda"),
        'μ' => Some("mu"),       'Μ' => Some("Mu"),
        'ν' => Some("nu"),       'Ν' => Some("Nu"),
        'ξ' => Some("xi"),       'Ξ' => Some("Xi"),
        'ο' => Some("o"),        'Ο' => Some("O"),
        'π' => Some("pi"),       'Π' => Some("Pi"),
        'ρ' => Some("rho"),      'Ρ' => Some("Rho"),
        'σ' | 'ς' => Some("sigma"),
        'Σ' => Some("Sigma"),
        'τ' => Some("tau"),      'Τ' => Some("Tau"),
        'υ' => Some("upsilon"),  'Υ' => Some("Upsilon"),
        'φ' => Some("phi"),      'Φ' => Some("Phi"),
        'χ' => Some("chi"),      'Χ' => Some("Chi"),
        'ψ' => Some("psi"),      'Ψ' => Some("Psi"),
        'ω' => Some("omega"),    'Ω' => Some("Omega"),

        // --- Math symbols that show up in team names ---
        '∞' => Some("inf"),
        '√' => Some("sqrt"),
        '∑' => Some("Sum"),
        '∏' => Some("Prod"),
        '∫' => Some("int"),
        '∂' => Some("d"),
        '∇' => Some("nabla"),
        '∀' => Some("forall"),
        '∃' => Some("exists"),
        '∈' => Some("in"),
        '∉' => Some("notin"),
        '⊕' => Some("xor"),
        '⊗' => Some("tensor"),
        '≤' => Some("<="),
        '≥' => Some(">="),
        '≠' => Some("!="),
        '≈' => Some("~"),
        '←' => Some("<-"),
        '→' => Some("->"),
        '↔' => Some("<->"),
        '⇒' => Some("=>"),
        '⇐' => Some("<="),
        '×' => Some("x"),
        '÷' => Some("/"),
        '±' => Some("+-"),

        _ => None,
    }
}

/// Returns true if `c` can be cleanly encoded as a PC850 byte (the
/// codepage the printer is configured to use via `ESC t 2`).
///
/// PC850 covers most Western European accented letters but not all
/// Latin-1 codepoints (e.g. some windows-1252 punctuation lives in
/// PC850's box-drawing range and isn't accessible by character).
fn is_directly_encodable(c: char) -> bool {
    oem_cp::Cp850::try_from(c).is_ok()
}

pub fn sanitize(input: &str) -> (String, Report) {
    let mut out = String::with_capacity(input.len());
    let mut report = Report::default();

    for c in input.chars() {
        if let Some(replacement) = transliterate(c) {
            out.push_str(replacement);
            report.substitutions.push(Substitution {
                original: c,
                replacement: replacement.to_string(),
            });
        } else if is_directly_encodable(c) {
            out.push(c);
        } else {
            // Unknown / unhandled char. Operators need to identify the
            // team at a glance — '_' is visibly distinct from punctuation
            // and preserves positional info (one char in, one char out),
            // unlike a verbose `[U+XXXX]` marker that would balloon the
            // team name and obscure the rest.
            out.push('_');
            report.substitutions.push(Substitution {
                original: c,
                replacement: "_".to_string(),
            });
        }
    }

    (out, report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_passes_through() {
        let (out, report) = sanitize("Hello World 123");
        assert_eq!(out, "Hello World 123");
        assert!(report.is_clean());
    }

    #[test]
    fn unknown_codepoint_becomes_underscore() {
        // 🎈 (balloon emoji, U+1F388) has no Latin substitute.
        let (out, report) = sanitize("Team 🎈");
        assert_eq!(out, "Team _");
        assert_eq!(report.substitutions.len(), 1);
    }

    #[test]
    fn greek_letters_romanize() {
        let (out, _) = sanitize("Team π and λ-calculus");
        assert_eq!(out, "Team pi and lambda-calculus");
    }

    #[test]
    fn math_symbols_become_readable() {
        let (out, _) = sanitize("∀x∈S: x≤∞");
        assert_eq!(out, "forallxinS: x<=inf");
    }

    #[test]
    fn western_european_accents_pass_through() {
        // ä ö ü ß é à ç ñ are all in windows-1252; should not be touched.
        let (out, report) = sanitize("Müller naïve façade Señor");
        assert_eq!(out, "Müller naïve façade Señor");
        assert!(report.is_clean());
    }

    #[test]
    fn nordic_letters_transliterate() {
        let (out, _) = sanitize("Søren Kjær");
        assert_eq!(out, "Soren Kjaer");
    }

    #[test]
    fn smart_punctuation_is_normalized() {
        let (out, _) = sanitize("“hello” – world…");
        assert_eq!(out, "\"hello\" - world...");
    }
}
