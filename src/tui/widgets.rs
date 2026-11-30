//! Stateless rendering helpers for the dashboard. Everything here takes
//! a borrowed snapshot and a `Rect` and draws into a `Frame` — no locks,
//! no shared state. The snapshot is built once per frame in `tui.rs`.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph, Wrap};

use crate::Balloon;
use crate::board::{BalloonOutcome, DjHealth};
use crate::status::PrinterStatus;
use crate::tui::log_layer::LogLine;
use crate::tui::snapshot::{DjSnapshot, FrameSnapshot};
use std::collections::HashMap;
use tracing::Level;

/// Map a color name onto a terminal color. Matching ignores case,
/// hyphens, underscores and spaces, and treats "grey" as "gray", so
/// "grey-green", "Grey Green" and "graygreen" all hit the same entry.
/// Covers every name used in the `[color]` config section plus common
/// DomJudge names; returns `None` for anything else.
fn named_color(name: &str) -> Option<Color> {
    let key: String = name
        .to_ascii_lowercase()
        .replace("grey", "gray")
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | ' '))
        .collect();
    let (r, g, b) = match key.as_str() {
        "red" => (230, 30, 30),
        "darkred" => (139, 0, 0),
        "orange" => (255, 165, 0),
        "yellow" => (255, 220, 0),
        "gold" => (255, 215, 0),
        "lime" => (160, 230, 40),
        "green" => (0, 170, 0),
        "darkgreen" => (0, 100, 0),
        "graygreen" => (134, 160, 120),
        "darkseagreen" => (143, 188, 143),
        "blue" => (30, 80, 255),
        "darkblue" => (0, 0, 139),
        "lightblue" => (173, 216, 230),
        "skyblue" => (135, 206, 235),
        "cyan" | "turquoise" => (0, 206, 209),
        "purple" => (128, 0, 128),
        "lightpurple" => (190, 150, 230),
        "darkpurple" => (90, 30, 120),
        "violet" => (238, 130, 238),
        "magenta" => (255, 0, 255),
        "pink" => (255, 105, 180),
        "brown" => (139, 69, 19),
        "white" => (255, 255, 255),
        "silver" => (192, 192, 192),
        "gray" => (128, 128, 128),
        "black" => (40, 40, 40),
        _ => return None,
    };
    Some(Color::Rgb(r, g, b))
}

/// Parse DomJudge's "#rrggbb" into a terminal color.
fn hex_color(hex: &str) -> Option<Color> {
    let h = hex.strip_prefix('#')?;
    if h.len() != 6 {
        return None;
    }
    let n = u32::from_str_radix(h, 16).ok()?;
    Some(Color::Rgb((n >> 16) as u8, (n >> 8) as u8, n as u8))
}

/// Display name and dot color for a balloon. The name comes from
/// `resolve_color`, exactly as on the receipt. The dot uses the
/// configured name when the problem is overridden (DomJudge's hex would
/// be the wrong balloon then); otherwise DomJudge's own hex, falling
/// back to the name table. Unknown colors draw white so the dot stays
/// visible.
fn color_of(b: &Balloon, overrides: &HashMap<String, String>) -> (String, Color) {
    let dj = b.total.get(&b.problem);
    let name = crate::resolve_color(Some(overrides), &b.problem, dj.map(|t| t.color.as_str()));
    let dj_hex = if overrides.contains_key(&b.problem) {
        None
    } else {
        dj.and_then(|t| t.rgb.as_deref()).and_then(hex_color)
    };
    let color = dj_hex.or_else(|| named_color(&name)).unwrap_or(Color::White);
    (name, color)
}

/// Truncate a string to `max` display columns, appending an ellipsis if
/// it was cut. Operates on chars (good enough for team names; the
/// receipt path does the real Unicode work).
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let keep = max.saturating_sub(1);
    let mut out: String = s.chars().take(keep).collect();
    out.push('…');
    out
}

/// One balloon rendered as a `ListItem`:
///   `#42 F3 ● red`        (id, location, color dot, color name)
///   `  TeamName        ✓` (team, state icon)
///   `  ↳ paper out`       (reason line — only for non-Acked outcomes)
///
/// `reason` is `Some` only in the done column for deferred/failed/manual
/// cards; pending/printing pass `None`. `accent` colors the state icon
/// and the reason line so different outcomes are distinguishable at a
/// glance (e.g. magenta for a manual mark-done).
fn balloon_item(
    b: &Balloon,
    icon: &str,
    reason: Option<&str>,
    accent: Color,
    width: usize,
    colors: &HashMap<String, String>,
) -> ListItem<'static> {
    let (color_name, dot_color) = color_of(b, colors);
    let dot_style = Style::default().fg(dot_color);
    let loc = b.location.clone().unwrap_or_else(|| "??".to_string());

    let header = Line::from(vec![
        Span::styled(
            format!("#{} ", b.balloonid),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!("{loc} ")),
        Span::styled("●", dot_style),
        Span::raw(format!(" {color_name}")),
    ]);

    // Team line: leave room for the trailing icon.
    let team_width = width.saturating_sub(4);
    let team = truncate(&b.team, team_width.max(4));
    let body = Line::from(vec![
        Span::raw("  "),
        Span::styled(team, Style::default().fg(Color::Gray)),
        Span::styled(
            format!(" {icon}"),
            Style::default().fg(accent).add_modifier(Modifier::BOLD),
        ),
    ]);

    let mut lines = vec![header, body];
    if let Some(reason) = reason {
        lines.push(Line::from(Span::styled(
            format!("  ↳ {}", truncate(reason, width.saturating_sub(4).max(4))),
            Style::default().fg(accent),
        )));
    }
    ListItem::new(lines)
}

/// Accent color for a finished balloon's card, picked so the four
/// outcomes are unmistakable — in particular a manual mark-done is
/// magenta, clearly different from a normal green ack, so an accidental
/// `d` press stands out.
fn outcome_accent(outcome: &BalloonOutcome) -> Color {
    match outcome {
        BalloonOutcome::Acked => Color::Green,
        BalloonOutcome::ManualAck => Color::Magenta,
        BalloonOutcome::DeferredAck(_) => Color::Yellow,
        BalloonOutcome::Failed(_) => Color::Red,
    }
}

/// Render the three balloon columns (pending / printing / done).
pub fn balloons(f: &mut Frame, area: Rect, snap: &FrameSnapshot, colors: &HashMap<String, String>) {
    let outer = Block::default()
        .borders(Borders::ALL)
        .title(" Balloons ");
    let inner = outer.inner(area);
    f.render_widget(outer, area);

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(33),
            Constraint::Percentage(33),
            Constraint::Percentage(34),
        ])
        .split(inner);

    let col_w = cols[0].width.saturating_sub(2) as usize;

    // Pending column.
    let pending_items: Vec<ListItem> = snap
        .pending
        .iter()
        .map(|b| balloon_item(b, "·", None, Color::DarkGray, col_w, colors))
        .collect();
    let pending = List::new(pending_items).block(
        Block::default()
            .borders(Borders::ALL)
            .title(format!(" pending({}) ", snap.pending.len())),
    );
    f.render_widget(pending, cols[0]);

    // Printing column.
    let printing_items: Vec<ListItem> = snap
        .printing
        .iter()
        .map(|b| balloon_item(b, "»", None, Color::Cyan, col_w, colors))
        .collect();
    let printing = List::new(printing_items).block(
        Block::default()
            .borders(Borders::ALL)
            .title(format!(" printing({}) ", snap.printing.len())),
    );
    f.render_widget(printing, cols[1]);

    // Done column — newest first (already ordered that way in snapshot).
    let done_items: Vec<ListItem> = snap
        .recent
        .iter()
        .map(|(b, outcome)| balloon_item(b, outcome.icon(), outcome.reason(), outcome_accent(outcome), col_w, colors))
        .collect();
    let done = List::new(done_items).block(
        Block::default()
            .borders(Borders::ALL)
            .title(format!(" done({}) ", snap.recent.len())),
    );
    f.render_widget(done, cols[2]);
}

/// Map a printer status to its indicator color (green clean, yellow on
/// paper-low only, red on any hard fault).
fn printer_indicator(ps: &PrinterStatus) -> Color {
    if ps.is_clean() {
        if ps.paper_near_end {
            Color::Yellow
        } else {
            Color::Green
        }
    } else {
        Color::Red
    }
}

/// One `label: STATE` flag cell. When `known` is false (printer
/// unreachable) we can't trust the flag, so show a gray `?` rather than
/// a misleading green `OK`.
fn flag_row(label: &str, bad: bool, known: bool) -> Span<'static> {
    let (mark, color) = if !known {
        ("?", Color::DarkGray)
    } else if bad {
        ("FAULT", Color::Red)
    } else {
        ("OK", Color::Green)
    };
    Span::styled(format!("{label}: {mark}  "), Style::default().fg(color))
}

/// Render the printer status pane.
pub fn printer_pane(f: &mut Frame, area: Rect, snap: &FrameSnapshot) {
    let ps = &snap.printer;
    let indicator = printer_indicator(ps);
    let state_word = if snap.paused {
        "paused"
    } else {
        ps.label()
    };

    let mut lines = vec![
        Line::from(vec![
            Span::styled("● ", Style::default().fg(indicator)),
            Span::styled(
                state_word.to_string(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            flag_row("paper", ps.paper_end, !ps.unreachable),
            flag_row("cover", ps.cover_open, !ps.unreachable),
        ]),
        Line::from(vec![
            Span::raw(format!("printed: {}  ", snap.printed)),
            Span::raw(format!("retries: {}", snap.retries)),
        ]),
    ];

    // Last worker-level error, if any, so the operator sees recent
    // trouble without scrolling the log.
    if let Some(err) = &snap.last_error {
        lines.push(Line::from(Span::styled(
            format!("last: {}", truncate(err, 30)),
            Style::default().fg(Color::Red),
        )));
    }

    let pane = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Printer "),
    );
    f.render_widget(pane, area);
}

/// Render the DomJudge status pane.
pub fn domjudge_pane(f: &mut Frame, area: Rect, dj: &DjSnapshot) {
    let (indicator, word) = match dj.health {
        DjHealth::Connected => (Color::Green, "connected"),
        DjHealth::Stale => (Color::Yellow, "stale"),
        DjHealth::Down => (Color::Red, "down"),
    };

    let fetch_line = match dj.age_secs {
        Some(s) => format!("last fetch: {s}s ago"),
        None => "last fetch: never".to_string(),
    };

    let mut lines = vec![
        Line::from(vec![
            Span::styled("● ", Style::default().fg(indicator)),
            Span::styled(
                word.to_string(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(Span::raw(fetch_line)),
    ];

    if let Some(err) = &dj.last_error {
        lines.push(Line::from(Span::styled(
            format!("error: {}", truncate(err, 30)),
            Style::default().fg(Color::Red),
        )));
    } else {
        lines.push(Line::from(Span::raw("pending fetch: ok")));
    }

    let pane = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" DomJudge "),
    );
    f.render_widget(pane, area);
}

/// Prominent yellow banner shown above the panes when paper is low.
pub fn paper_low_banner(f: &mut Frame, area: Rect) {
    let banner = Paragraph::new(Line::from(Span::styled(
        "⚠ paper low — load a new roll soon",
        Style::default()
            .fg(Color::Black)
            .bg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    )))
    .alignment(ratatui::layout::Alignment::Center);
    f.render_widget(banner, area);
}

fn level_color(level: &Level) -> Color {
    match *level {
        Level::ERROR => Color::Red,
        Level::WARN => Color::Yellow,
        Level::INFO => Color::Reset,
        Level::DEBUG | Level::TRACE => Color::DarkGray,
    }
}

/// Format a `SystemTime` as `HH:MM:SS` in local-ish wall time. We avoid
/// pulling in chrono: derive H/M/S from the unix timestamp directly.
fn hms(at: std::time::SystemTime) -> String {
    let secs = at
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let s = secs % 60;
    let m = (secs / 60) % 60;
    let h = (secs / 3600) % 24;
    format!("{h:02}:{m:02}:{s:02}")
}

/// Render the log pane from the most recent lines that fit.
pub fn log_pane(f: &mut Frame, area: Rect, lines: &[LogLine]) {
    let block = Block::default().borders(Borders::ALL).title(" Logs ");
    let inner_h = block.inner(area).height as usize;

    // Take the tail that fits the pane height.
    let start = lines.len().saturating_sub(inner_h.max(1));
    let visible = &lines[start..];

    let rendered: Vec<Line> = visible
        .iter()
        .map(|l| {
            Line::from(vec![
                Span::styled(
                    format!("{} ", hms(l.at)),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    format!("{:5} ", l.level.as_str()),
                    Style::default().fg(level_color(&l.level)),
                ),
                Span::styled(l.text.clone(), Style::default().fg(level_color(&l.level))),
            ])
        })
        .collect();

    let para = Paragraph::new(rendered).block(block).wrap(Wrap { trim: false });
    f.render_widget(para, area);
}

/// Footer with the key hints.
pub fn footer(f: &mut Frame, area: Rect, paused: bool) {
    let pause_hint = if paused {
        Span::styled("[r] resume", Style::default().fg(Color::Green))
    } else {
        Span::styled("[p] pause", Style::default().fg(Color::Yellow))
    };
    let line = Line::from(vec![
        pause_hint,
        Span::raw("  [d] mark done  [q] quit  [?] help"),
    ]);
    f.render_widget(Paragraph::new(line), area);
}

/// Centered help overlay, drawn last so it sits on top.
pub fn help_overlay(f: &mut Frame, full: Rect) {
    let w = 46u16.min(full.width.saturating_sub(4));
    let h = 11u16.min(full.height.saturating_sub(2));
    let x = full.x + (full.width.saturating_sub(w)) / 2;
    let y = full.y + (full.height.saturating_sub(h)) / 2;
    let area = Rect::new(x, y, w, h);

    let text = vec![
        Line::from(Span::styled(
            "Keys",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from("  p   pause the worker"),
        Line::from("  r   resume the worker"),
        Line::from("  d   mark current balloon done (no reprint)"),
        Line::from("  q   quit (graceful)"),
        Line::from("  ?   toggle this help"),
        Line::from(""),
        Line::from(Span::styled(
            "press ? or Esc to close",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    // Clear the area behind the overlay so the dashboard doesn't bleed
    // through.
    f.render_widget(ratatui::widgets::Clear, area);
    let pane = Paragraph::new(text).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Help ")
            .style(Style::default().bg(Color::Black)),
    );
    f.render_widget(pane, area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TotalValue;

    fn balloon(problem: &str, dj_color: &str, rgb: &str) -> Balloon {
        let mut total = HashMap::new();
        total.insert(
            problem.to_string(),
            TotalValue {
                color: dj_color.to_string(),
                rgb: Some(rgb.to_string()),
            },
        );
        Balloon {
            problem: problem.to_string(),
            team: "t1: Example".to_string(),
            location: Some("F3".to_string()),
            affiliation: None,
            affiliationid: None,
            total,
            balloonid: 1,
            time: None,
        }
    }

    #[test]
    fn every_configured_color_has_an_rgb() {
        // Every `[color]` value in config.toml must render as a real
        // color, not the white fallback.
        let config: toml::Value = toml::from_str(&std::fs::read_to_string("config.toml").unwrap()).unwrap();
        let Some(colors) = config.get("color").and_then(|c| c.as_table()) else {
            return;
        };
        for (problem, name) in colors {
            let name = name.as_str().unwrap();
            assert!(named_color(name).is_some(), "no RGB for {problem} = {name:?}");
        }
    }

    #[test]
    fn name_matching_is_lenient() {
        assert_eq!(named_color("Grey-Green"), named_color("graygreen"));
        assert_eq!(named_color("light purple"), named_color("light_purple"));
        assert_eq!(named_color("unheard-of"), None);
    }

    #[test]
    fn override_wins_for_name_and_dot() {
        let overrides = HashMap::from([("B".to_string(), "grey-green".to_string())]);
        let (name, color) = color_of(&balloon("B", "skyblue", "#a1cdeb"), &overrides);
        assert_eq!(name, "grey-green");
        assert_eq!(Some(color), named_color("grey-green"));
    }

    #[test]
    fn unmapped_problem_uses_domjudge_hex() {
        let (name, color) = color_of(&balloon("Z", "skyblue", "#a1cdeb"), &HashMap::new());
        assert_eq!(name, "skyblue");
        assert_eq!(color, Color::Rgb(0xa1, 0xcd, 0xeb));
    }
}
