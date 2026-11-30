//! Full-screen ratatui dashboard that replaces the old REPL.
//!
//! Layout (responsive):
//!   ┌ Printer ┐ ┌ DomJudge ┐     ← status row (fixed height)
//!   ┌──────── Balloons ────────┐  ← pending / printing / done columns
//!   ┌──────────  Logs  ────────┐  ← tracing ring buffer
//!   [p] pause [r] resume …        ← footer key hints
//!
//! The worker runs untouched in the background; this module only reads
//! shared state (snapshotted per frame) and sends `Command`s.

pub mod log_layer;
mod snapshot;
mod widgets;

pub use log_layer::{LogBuffer, TuiLogLayer};

use std::collections::HashMap;
use std::io::{self, Stdout};
use std::sync::Arc;

use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyModifiers};
use futures::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::{
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::layout::{Constraint, Direction, Layout};
use tokio::sync::{Mutex, mpsc};
use tracing::info;

use crate::Command;
use crate::board::{BalloonBoard, DomJudgeStatus};
use crate::status::PrinterStatus;
use snapshot::{DjSnapshot, FrameSnapshot, snapshot_logs};

type Backend = CrosstermBackend<Stdout>;

/// RAII guard: enters the alternate screen + raw mode on construction and
/// *always* restores the terminal on drop — including during a panic, so
/// the operator is never left with a wrecked terminal.
struct TerminalGuard {
    terminal: Terminal<Backend>,
}

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let terminal = Terminal::new(CrosstermBackend::new(stdout))?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        // Best-effort restore; we're likely unwinding or exiting, so
        // ignore errors (there's nowhere useful to report them).
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

/// Install a panic hook that restores the terminal before the default
/// hook prints the panic message — otherwise the backtrace renders into
/// the alternate screen and vanishes when we leave it.
fn install_panic_hook() {
    let original = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        original(info);
    }));
}

/// UI-local state that doesn't live in the worker.
struct UiState {
    paused: bool,
    show_help: bool,
    should_quit: bool,
}

/// Entry point. Owns the terminal for the duration of the dashboard and
/// returns once the operator quits. The worker keeps running until the
/// caller drops the `Command` sender (which it does after we return).
pub async fn run(
    tx: mpsc::Sender<Command>,
    stats: Arc<Mutex<crate::Stats>>,
    printer_status: Arc<Mutex<PrinterStatus>>,
    board: Arc<Mutex<BalloonBoard>>,
    dj_status: Arc<Mutex<DomJudgeStatus>>,
    logs: LogBuffer,
    colors: HashMap<String, String>,
) {
    install_panic_hook();
    let mut guard = match TerminalGuard::enter() {
        Ok(g) => g,
        Err(e) => {
            // If we can't even get a terminal, fall back to logging and
            // bail — the worker still runs, but headless.
            eprintln!("cannot initialize TUI terminal: {e}");
            return;
        }
    };

    let mut ui = UiState {
        paused: false,
        show_help: false,
        should_quit: false,
    };

    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(100));

    while !ui.should_quit {
        tokio::select! {
            _ = tick.tick() => {
                draw(&mut guard.terminal, &stats, &printer_status, &board, &dj_status, &logs, &colors, &ui).await;
            }
            maybe_event = events.next() => {
                match maybe_event {
                    Some(Ok(Event::Key(key))) => {
                        handle_key(key, &tx, &mut ui).await;
                    }
                    Some(Ok(_)) => {} // resize/mouse/etc. — next tick redraws
                    Some(Err(_)) | None => {
                        // Input stream died; treat as quit.
                        ui.should_quit = true;
                    }
                }
            }
        }
    }

    info!("TUI shutting down; notifying worker");
    // Resume first so a paused worker can observe the disconnect and
    // drain, then drop the sender to signal shutdown.
    let _ = tx.send(Command::Resume).await;
    drop(tx);
    // `guard` drops here, restoring the terminal.
}

/// Translate a keypress into a worker command / UI-state change.
async fn handle_key(key: KeyEvent, tx: &mpsc::Sender<Command>, ui: &mut UiState) {
    // Ctrl-C quits regardless of which key.
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        ui.should_quit = true;
        return;
    }

    match key.code {
        KeyCode::Char('q') => ui.should_quit = true,
        KeyCode::Char('p') => {
            if tx.send(Command::Pause).await.is_ok() {
                ui.paused = true;
            }
        }
        KeyCode::Char('r') => {
            if tx.send(Command::Resume).await.is_ok() {
                ui.paused = false;
            }
        }
        KeyCode::Char('d') => {
            // Manually mark the currently-printing balloon done (relayed
            // by hand). The worker acks it without printing.
            let _ = tx.send(Command::MarkDone).await;
        }
        KeyCode::Char('?') => ui.show_help = !ui.show_help,
        KeyCode::Esc if ui.show_help => ui.show_help = false,
        _ => {}
    }
}

/// Snapshot all shared state (locks held briefly) then render.
async fn draw(
    terminal: &mut Terminal<Backend>,
    stats: &Arc<Mutex<crate::Stats>>,
    printer_status: &Arc<Mutex<PrinterStatus>>,
    board: &Arc<Mutex<BalloonBoard>>,
    dj_status: &Arc<Mutex<DomJudgeStatus>>,
    logs: &LogBuffer,
    colors: &HashMap<String, String>,
    ui: &UiState,
) {
    // --- snapshot phase: one lock each, copy out, release ---
    let printer = printer_status.lock().await.clone();
    let (printed, retries, last_error) = {
        let s = stats.lock().await;
        (s.printed, s.retries, s.last_error.clone())
    };
    let frame = {
        let b = board.lock().await;
        FrameSnapshot::from_board(&b, printer, printed, retries, last_error, ui.paused)
    };
    let dj = {
        let d = dj_status.lock().await;
        DjSnapshot::from(&d)
    };
    let log_lines = {
        let buf = logs.lock().expect("log buffer poisoned");
        snapshot_logs(&buf)
    };

    // --- render phase: no locks held ---
    let _ = terminal.draw(|f| {
        let area = f.area();
        let paper_low = frame.printer.paper_near_end && frame.printer.is_clean();

        // Reserve a banner row only when paper is low.
        let banner_h = if paper_low { 1 } else { 0 };
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(banner_h), // optional paper-low banner
                Constraint::Length(6),         // status row (panes + borders)
                Constraint::Min(8),            // balloons
                Constraint::Length(8),         // logs
                Constraint::Length(1),         // footer
            ])
            .split(area);

        if paper_low {
            widgets::paper_low_banner(f, rows[0]);
        }

        // Status row: printer | domjudge, side by side.
        let status_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(rows[1]);
        widgets::printer_pane(f, status_cols[0], &frame);
        widgets::domjudge_pane(f, status_cols[1], &dj);

        widgets::balloons(f, rows[2], &frame, colors);
        widgets::log_pane(f, rows[3], &log_lines);
        widgets::footer(f, rows[4], frame.paused);

        if ui.show_help {
            widgets::help_overlay(f, area);
        }
    });
}
