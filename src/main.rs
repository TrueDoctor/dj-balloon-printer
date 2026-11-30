mod board;
mod dj;
mod error;
mod map;
mod sanitize;
mod state;
mod status;
mod tui;

use crate::error::{Error, Result};
use crate::state::{InFlight, Journal};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, mpsc, oneshot};
use tracing::{error, info, warn};

/// Deserialize an optional id that may arrive as either a JSON string or
/// a JSON integer, normalizing to a string.
fn de_string_or_int<'de, D>(d: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Id {
        Str(String),
        Int(i64),
    }
    Ok(Option::<Id>::deserialize(d)?.map(|id| match id {
        Id::Str(s) => s,
        Id::Int(n) => n.to_string(),
    }))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TotalValue {
    pub color: String,
    /// DomJudge's hex color for the problem, e.g. "#a1cdeb". Used by the
    /// TUI to draw the color dot when no config override applies. Absent
    /// in older journal entries.
    #[serde(default)]
    pub rgb: Option<String>,
}

/// Resolve a problem's display color name: configured override first,
/// else DomJudge's reported color, else "?". Shared by the receipt and
/// the TUI so both always show the same name.
pub fn resolve_color(
    color_overrides: Option<&std::collections::HashMap<String, String>>,
    problem: &str,
    dj_color: Option<&str>,
) -> String {
    color_overrides
        .and_then(|m| m.get(problem))
        .map(|s| s.as_str())
        .or(dj_color)
        .unwrap_or("?")
        .to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Balloon {
    pub problem: String,
    pub team: String,
    pub location: Option<String>,
    /// Team affiliation as reported by DomJudge, e.g. "Karlsruhe Institute
    /// of Technology". `None` if the balloon endpoint omits it. Used by the
    /// optional affiliation filter to restrict printing to one institution.
    #[serde(default)]
    pub affiliation: Option<String>,
    /// Stable id of the affiliation. Preferred filter key since it is
    /// immune to spelling/encoding variation in the name string. DomJudge
    /// sends it as a string (`"2664"`), but older journal entries stored
    /// it as an integer, so both are accepted.
    #[serde(default, deserialize_with = "de_string_or_int")]
    pub affiliationid: Option<String>,
    pub total: std::collections::HashMap<String, TotalValue>,
    pub balloonid: usize,
    /// Solve time as a Unix epoch timestamp string (seconds, with a
    /// fractional part), e.g. "1764507596.663000000". `None` if DomJudge
    /// omits it. Combined with the contest start to show a
    /// contest-relative "solved at H:MM:SS" on the receipt.
    #[serde(default)]
    pub time: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct BalloonOutput {
    pub problem: String,
    pub team: String,
    pub location: String,
    pub color: String,
    pub total: String,
    /// The balloons this team should *already* have, i.e. their earlier
    /// solves (every problem in `total` except the current one), one per
    /// line as `  <letter> <color>`. Empty when this is their first
    /// balloon. Lets the runner cross-check the team's existing balloons.
    /// Rendered via the `{{previous}}` template placeholder.
    pub previous: String,
    /// Contest-relative solve time as `H:MM:SS` (e.g. `2:14:07`), or empty
    /// if the balloon's time or the contest start is unknown. Rendered via
    /// the `{{solved}}` placeholder.
    pub solved: String,
    /// Multi-line ASCII vibe-map of the venue with the team's location
    /// marked. Populated by `render` after sanitization so the map is
    /// based on the cleaned location string.
    pub map: String,
}

impl BalloonOutput {
    /// Build the printable view of a balloon. `contest_start` is the
    /// contest's Unix-epoch start (seconds); when present (and the
    /// balloon carries a solve time) it yields a contest-relative
    /// "solved at" string.
    ///
    /// `color_overrides` maps a problem letter to a configured color name;
    /// it is applied to both the current balloon's color *and* every entry
    /// in the "should already have" list so the names are consistent across
    /// the whole receipt. Problems absent from the map fall back to the
    /// color DomJudge reported.
    fn new(
        b: Balloon,
        contest_start: Option<f64>,
        color_overrides: Option<&std::collections::HashMap<String, String>>,
    ) -> Self {
        let Balloon {
            problem,
            team,
            location,
            total,
            time,
            ..
        } = b;
        let location = location.unwrap_or_else(|| "unknown".to_owned());

        let resolve_color =
            |prob: &str, dj_color: Option<&str>| resolve_color(color_overrides, prob, dj_color);

        let color = resolve_color(&problem, total.get(&problem).map(|x| x.color.as_str()));

        // Earlier solves = everything in `total` except the current
        // problem. Sort by problem letter for a stable, readable order.
        let mut prev: Vec<(String, String)> = total
            .iter()
            .filter(|(p, _)| **p != problem)
            .map(|(p, v)| (p.clone(), resolve_color(p, Some(&v.color))))
            .collect();
        prev.sort_by(|a, b| a.0.cmp(&b.0));
        let previous = prev
            .iter()
            .map(|(p, color)| format!("  {p} {color}"))
            .collect::<Vec<_>>()
            .join("\n");

        // Contest-relative solve time: balloon epoch minus contest start.
        let solved = match (time.as_deref().and_then(|t| t.parse::<f64>().ok()), contest_start) {
            (Some(t), Some(start)) => format_contest_time(t - start),
            _ => String::new(),
        };

        let total = total.into_keys().collect::<Vec<_>>().join(",");
        BalloonOutput {
            problem,
            team,
            location,
            color,
            total,
            previous,
            solved,
            map: String::new(), // filled in by render()
        }
    }
}

/// Format a number of seconds-into-the-contest as `H:MM:SS`. Negative
/// values (a solve clock-skewed before the official start) clamp to 0.
fn format_contest_time(secs: f64) -> String {
    let secs = secs.max(0.0) as u64;
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h}:{m:02}:{s:02}")
}

#[derive(Deserialize)]
struct DomJudge {
    url: String,
    contest_id: String,
    user: String,
    password: String,
}

/// Optional venue filter. When the list is non-empty, only balloons whose
/// `location` exactly matches one of the listed venue names are fetched
/// into the pipeline; everything else is left untouched on DomJudge (still
/// `todo=true`) so another printer/operator can handle it. An empty list
/// disables filtering (all balloons pass).
///
/// We filter on location (the physical venue), not affiliation: a team's
/// affiliation is where it's *from*, not where it's *sitting*, and those
/// diverge at this contest. The printer should serve whoever is in the
/// room.
#[derive(Deserialize, Clone, Debug, Default)]
struct Filter {
    /// Exact, case-sensitive venue names to keep, e.g.
    /// `["Karlsruhe Institute of Technology"]`. Empty (or absent) means
    /// no filtering.
    #[serde(default)]
    locations: Vec<String>,
}

#[derive(Deserialize)]
struct Config {
    printer: String,
    format: String,
    domjudge: DomJudge,
    #[serde(default)]
    filter: Filter,
    color: Option<std::collections::HashMap<String, String>>,
    /// Per-team location overrides, keyed by the seat label to print
    /// (e.g. "A1") with the value being a substring of the team's name
    /// (e.g. "Vitruvius"). When a balloon's team name contains exactly one
    /// of these substrings, its printed location is replaced by that seat
    /// label. Used to map DomJudge's institution-name locations to actual
    /// venue seats. A team matching zero overrides keeps its DomJudge
    /// location; a team matching two or more is left unchanged (logged).
    location: Option<std::collections::HashMap<String, String>>,
    /// Path to the append-only state journal. Defaults to "state.jsonl"
    /// in the current directory if not set.
    #[serde(default = "default_state_path")]
    state_path: String,
    /// Shell command to run when the printer transitions into a fault
    /// state (paper out, cover open, etc.). Useful for paging the
    /// operator if they're not at the machine. Runs the command via
    /// `sh -c`; e.g. `paplay /usr/share/sounds/alert.oga`. Unset = silent.
    alert_command: Option<String>,
}

fn default_state_path() -> String {
    "state.jsonl".to_string()
}

/// Resolve a location override for `team` from the configured
/// `seat -> name-substring` map. Returns the seat label to print, or
/// `None` to keep the balloon's original location.
///
/// A team matches an override when its name *contains* the override's
/// substring. Per operator policy, an override is applied only when it is
/// unambiguous: if the team name matches two or more configured
/// substrings we apply none and let the caller log it, so a sloppy config
/// never silently sends a team to the wrong seat.
fn resolve_location_override(
    overrides: &std::collections::HashMap<String, String>,
    team: &str,
) -> std::result::Result<Option<String>, Vec<String>> {
    let mut matches: Vec<&String> = overrides
        .iter()
        .filter(|(_seat, substr)| team.contains(substr.as_str()))
        .map(|(seat, _substr)| seat)
        .collect();
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches.remove(0).clone())),
        // Ambiguous: hand the conflicting seat labels back for logging.
        _ => {
            matches.sort();
            Err(matches.into_iter().cloned().collect())
        }
    }
}

pub mod prelude {
    pub use crate::Balloon;
    pub use crate::error::{Error, Result};
    pub use reqwest::Url;
    pub use serde::{Deserialize, Serialize};
    pub use std::time::Duration;
    pub use tokio::sync::{mpsc, oneshot};
}

use prelude::*;

#[derive(PartialEq, Debug)]
enum Command {
    Pause,
    Resume,
    /// Operator pressed `d`: manually mark the currently-printing balloon
    /// as done — ack it on DomJudge and drop it without (re)printing.
    /// Used when the printer is down and the balloon was relayed by hand.
    MarkDone,
}

/// Counters surfaced in the TUI status pane.
#[derive(Debug, Default, Clone)]
struct Stats {
    printed: u64,
    retries: u64,
    last_error: Option<String>,
}

/// Open the printer serial port, retrying with backoff if it isn't
/// available (e.g. cable not plugged in yet at startup). Caps backoff
/// at 10s so an operator can fix things without the daemon giving up.
///
/// Configures the port to 9600 8N1, no flow control. We use
/// `tokio-serial` rather than `tokio_serial::SerialStream` because:
///   - It opens the fd with O_NONBLOCK and drives it via epoll, so
///     `tokio::time::timeout` actually cancels reads (with tokio::fs
///     reads run on a blocking thread pool that doesn't observe the
///     async timeout — a dead USB device causes permanent fd leak).
///   - USB disconnects propagate as EIO on read/write immediately
///     rather than silently blocking the kernel buffer.
async fn open_printer_with_retry(path: &str) -> tokio_serial::SerialStream {
    let mut delay = Duration::from_millis(500);
    loop {
        let builder = tokio_serial::new(path, 9600)
            .data_bits(tokio_serial::DataBits::Eight)
            .parity(tokio_serial::Parity::None)
            .stop_bits(tokio_serial::StopBits::One)
            .flow_control(tokio_serial::FlowControl::None)
            .timeout(Duration::from_millis(500));
        match tokio_serial::SerialStream::open(&builder) {
            Ok(stream) => {
                info!(path = %path, "printer opened (9600 8N1, raw)");
                return stream;
            }
            Err(e) => {
                warn!(path = %path, error = %e, "cannot open printer; retrying");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(10));
            }
        }
    }
}

/// Single, non-retrying open attempt. Returns `None` if the device
/// isn't present. Used by the status poller, which must never block on
/// a missing printer (doing so would hold the shared slot lock and
/// starve the worker).
async fn try_open_printer(path: &str) -> Option<tokio_serial::SerialStream> {
    let builder = tokio_serial::new(path, 9600)
        .data_bits(tokio_serial::DataBits::Eight)
        .parity(tokio_serial::Parity::None)
        .stop_bits(tokio_serial::StopBits::One)
        .flow_control(tokio_serial::FlowControl::None)
        .timeout(Duration::from_millis(500));
    match tokio_serial::SerialStream::open(&builder) {
        Ok(stream) => {
            info!(path = %path, "printer opened (9600 8N1, raw)");
            Some(stream)
        }
        Err(_) => None,
    }
}

/// Shared, lazily-opened printer handle. `None` means "not currently
/// open" — either we haven't needed it yet, or the device was unplugged
/// and a consumer cleared the slot so it re-opens on next use. This is
/// what lets the dashboard come up (and DomJudge fetching proceed)
/// before any printer is attached, and what makes unplug/replug
/// transparent: clearing the slot to `None` is enough to trigger a fresh
/// `open_printer_with_retry` the next time anyone reaches for the FD.
type PrinterSlot = Arc<Mutex<Option<tokio_serial::SerialStream>>>;

/// Ensure the slot holds an open stream, opening it (blocking until the
/// device is present) if it's currently `None`. Returns with the lock
/// held so the caller can use the stream atomically; the returned guard
/// derefs to `Some(stream)` guaranteed.
async fn ensure_printer_open<'a>(
    slot: &'a PrinterSlot,
    path: &str,
) -> tokio::sync::MutexGuard<'a, Option<tokio_serial::SerialStream>> {
    let mut guard = slot.lock().await;
    if guard.is_none() {
        *guard = Some(open_printer_with_retry(path).await);
    }
    guard
}

/// ASCII sentinel placed in the `map` template field. Survives PC850
/// encoding unchanged because all bytes are < 0x80, then gets
/// byte-spliced out and replaced with the raw PC850 map bytes.
const MAP_SENTINEL: &str = "\x01__MAP_BYTES__\x01";

/// Render a balloon to the byte sequence that goes to the printer.
///
/// Sanitization happens here, on the *user-visible string fields*
/// only — we deliberately do NOT sanitize the format string itself
/// (it contains intentional ESC/POS control bytes). Each rendered
/// substitution is logged so the operator sees what changed.
///
/// The whole receipt is encoded as PC850 (matching the printer's
/// `ESC t 2` selection in the format string), so accented Latin
/// letters land at the correct byte positions. The map's PC850
/// box-drawing bytes are spliced in via [`MAP_SENTINEL`] *after*
/// encoding so they pass through verbatim.
fn render(format: &str, b: &BalloonOutput) -> Vec<u8> {
    let (team_clean, team_report) = sanitize::sanitize(&b.team);
    let (location_clean, location_report) = sanitize::sanitize(&b.location);
    let (problem_clean, _) = sanitize::sanitize(&b.problem);
    let (color_clean, _) = sanitize::sanitize(&b.color);
    let (total_clean, _) = sanitize::sanitize(&b.total);
    let (previous_clean, _) = sanitize::sanitize(&b.previous);

    if !team_report.is_clean() {
        info!(
            balloon_team = %b.team,
            substitutions = %team_report.summary(),
            "sanitized team name"
        );
    }
    if !location_report.is_clean() {
        info!(
            balloon_location = %b.location,
            substitutions = %location_report.summary(),
            "sanitized location"
        );
    }

    let map_bytes = map::render(&location_clean);

    let cleaned = BalloonOutput {
        team: team_clean,
        location: location_clean,
        problem: problem_clean,
        color: color_clean,
        total: total_clean,
        previous: previous_clean,
        // `solved` is a self-generated "H:MM:SS" string — no user bytes,
        // so it needs no sanitization.
        solved: b.solved.clone(),
        map: MAP_SENTINEL.to_string(),
    };

    let tt = text_placeholder::Template::new(format);
    let rendered = match tt.fill_with_struct(&cleaned) {
        Ok(s) => s,
        Err(e) => {
            // Should be impossible after startup validation, but guard
            // anyway: fall back to a plain text representation so the
            // team still gets *something*.
            error!(error = %e, "template render failed; falling back to plain text");
            format!(
                "Congratulation to {} at {} for {} (color: {})\n\n\n\n",
                cleaned.team, cleaned.location, cleaned.problem, cleaned.color
            )
        }
    };

    let (encoded, had_unmappable) = encode_pc850(&rendered);
    if had_unmappable {
        // Sanitize should have caught everything; this is a sign the
        // sanitize table is missing a codepoint. Log loudly so we can
        // extend the table.
        warn!(
            team = %cleaned.team,
            "encoder reported unmappable characters after sanitize; check sanitize table"
        );
    }

    splice_map(&encoded, &map_bytes)
}

/// Encode a UTF-8 string to PC850 bytes. Returns `(bytes, had_unmappable)`.
/// Unmappable codepoints are replaced with `?` (matching the historical
/// behavior of `encoding_rs` and `oem_cp::Cp850::from_char_lossy`).
fn encode_pc850(s: &str) -> (Vec<u8>, bool) {
    let mut out = Vec::with_capacity(s.len());
    let mut had_unmappable = false;
    for c in s.chars() {
        match oem_cp::Cp850::try_from(c) {
            Ok(cp) => out.push(cp.0),
            Err(_) => {
                had_unmappable = true;
                out.push(b'?');
            }
        }
    }
    (out, had_unmappable)
}

/// Find the (ASCII) sentinel inside the encoded receipt bytes and
/// replace it with the raw map bytes. If the sentinel is missing the
/// template didn't include `{{map}}`; return the encoded bytes
/// unchanged.
fn splice_map(encoded: &[u8], map_bytes: &[u8]) -> Vec<u8> {
    let sentinel = MAP_SENTINEL.as_bytes();
    let Some(pos) = encoded.windows(sentinel.len()).position(|w| w == sentinel) else {
        return encoded.to_vec();
    };
    let mut out = Vec::with_capacity(encoded.len() - sentinel.len() + map_bytes.len());
    out.extend_from_slice(&encoded[..pos]);
    out.extend_from_slice(map_bytes);
    out.extend_from_slice(&encoded[pos + sentinel.len()..]);
    out
}

/// Write to the printer, retrying indefinitely until the bytes are
/// accepted. This handles:
///   - transient I/O errors (USB stall, buffer-full) -> retry the write
///   - device disappearing from /dev (printer power-cycled to swap
///     paper) -> reopen the path, which itself blocks until the device
///     is back, then retry the write
///
/// Patient-forever by design: a balloon should never be skipped just
/// because the operator took 20 seconds to change paper. If the printer
/// is truly dead the operator will notice because no receipts emerge —
/// the heartbeat log below ensures they also see *why* in the console.
///
/// Backoff schedule: 250ms, 500ms, 1000ms, 2000ms, 4000ms, then 5000ms
/// thereafter. Heartbeat at attempt 5, 15, 30, then every 30.
async fn write_resilient(
    file: &mut tokio_serial::SerialStream,
    path: &str,
    bytes: &[u8],
) {
    let mut attempt: u64 = 0;
    let mut delay_ms: u64 = 250;
    loop {
        let result = file.write_all(bytes).await;
        match result {
            Ok(()) => return,
            Err(e) => {
                attempt += 1;
                let kind = e.kind();
                // Heartbeat: log noisily for the first few attempts so
                // the operator sees something is wrong fast, then back
                // off so the log isn't a wall of identical lines.
                if attempt == 1 || attempt == 5 || attempt == 15 || attempt.is_multiple_of(30) {
                    warn!(
                        attempt,
                        error = %e,
                        kind = ?kind,
                        path,
                        "printer write failing; will keep retrying (operator: is the printer powered on with paper?)"
                    );
                }

                // ENOENT/NotFound means /dev/thermal-printer has gone
                // away entirely — the printer was powered off and the
                // udev symlink is broken. Don't bother retrying the
                // write against this stale FD; reopen first (which
                // itself loops until the device is back).
                if matches!(
                    kind,
                    std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionAborted
                ) {
                    // open_printer_with_retry never returns Err; it
                    // loops internally with its own backoff.
                    *file = open_printer_with_retry(path).await;
                    delay_ms = 250; // reset backoff after a successful reopen
                    continue;
                }

                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                delay_ms = (delay_ms * 2).min(5000);
            }
        }
    }
}

/// Validate that the configuration can produce a receipt before we go
/// live. Renders against a dummy balloon to surface template errors at
/// startup rather than mid-contest.
fn validate_config(config: &Config) -> Result<()> {
    let dummy = BalloonOutput {
        problem: "A".to_string(),
        team: "Test Team".to_string(),
        location: "F3".to_string(),
        color: "red".to_string(),
        total: "A,B".to_string(),
        previous: "  B blue".to_string(),
        solved: "2:14:07".to_string(),
        map: MAP_SENTINEL.to_string(),
    };
    let tt = text_placeholder::Template::new(&config.format);
    tt.fill_with_struct(&dummy)
        .map_err(|e| Error::Template(format!("template rendering failed against dummy: {}", e)))?;
    Ok(())
}

#[tokio::main]
async fn main() {
    // Capture tracing into an in-memory ring buffer for the TUI log pane
    // instead of writing to stdout — stdout writes would corrupt the
    // alternate screen the dashboard owns.
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let (log_layer, log_buffer) = tui::TuiLogLayer::new();
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(env_filter)
        .with(log_layer)
        .init();

    let config = std::fs::read_to_string("config.toml")
        .unwrap_or_else(|e| panic!("cannot load config.toml: {}", e));
    let config: Config =
        toml::from_str(&config).unwrap_or_else(|e| panic!("cannot parse config.toml: {}", e));

    validate_config(&config).unwrap_or_else(|e| {
        panic!(
            "config validation failed (fix this BEFORE the contest starts): {}",
            e
        )
    });
    info!("config validated");

    // Replay the journal *before* opening it for append.
    let state_path = PathBuf::from(&config.state_path);
    let recovered: InFlight = state::Journal::replay(&state_path)
        .unwrap_or_else(|e| panic!("cannot replay state journal: {}", e));
    if !recovered.pending.is_empty() {
        warn!(
            count = recovered.pending.len(),
            "recovered in-flight balloons from previous run; will reprint"
        );
    }
    let journal = state::Journal::open(&state_path)
        .await
        .unwrap_or_else(|e| panic!("cannot open state journal: {}", e));
    let journal = Arc::new(Mutex::new(journal));

    let stats = Arc::new(Mutex::new(Stats::default()));
    // Start as "unreachable" rather than the all-clear default — until
    // the poller's first successful query, we genuinely don't know the
    // printer's state, and showing green would be a lie (especially with
    // no printer attached, where the poller never even starts).
    let printer_status = Arc::new(Mutex::new(status::PrinterStatus::unknown()));
    let board = Arc::new(Mutex::new(board::BalloonBoard::default()));
    let dj_status = Arc::new(Mutex::new(board::DomJudgeStatus::default()));

    // The printer FD is opened lazily: the shared slot starts empty and
    // `ensure_printer_open` materializes it the first time a task needs
    // it. This decouples DomJudge fetching (which can proceed and queue
    // balloons immediately) from printer availability — only the actual
    // print/poll steps block until the device is present.
    let printer: Arc<Mutex<Option<tokio_serial::SerialStream>>> = Arc::new(Mutex::new(None));

    let (tx, rx) = mpsc::channel::<Command>(8);
    let (exit_tx, exit_rx) = oneshot::channel::<()>();

    let worker_config = Arc::new(config);
    let tui_colors = worker_config.color.clone().unwrap_or_default();

    // Background status poller.
    let poll_printer = printer.clone();
    let poll_status = printer_status.clone();
    let poll_alert_cmd = worker_config.alert_command.clone();
    let poll_path = worker_config.printer.clone();
    tokio::spawn(async move {
        run_status_poller(poll_printer, poll_status, poll_alert_cmd, poll_path).await;
    });

    let worker_stats = stats.clone();
    let worker_journal = journal.clone();
    let worker_printer = printer.clone();
    let worker_printer_status = printer_status.clone();
    let worker_config_clone = worker_config.clone();
    let worker_board = board.clone();
    let worker_dj_status = dj_status.clone();
    tokio::spawn(async move {
        run_worker(
            worker_config_clone,
            worker_journal,
            worker_printer,
            worker_stats,
            worker_printer_status,
            worker_board,
            worker_dj_status,
            recovered,
            rx,
        )
        .await;
        let _ = exit_tx.send(());
    });

    tui::run(tx, stats, printer_status, board, dj_status, log_buffer, tui_colors).await;

    // The operator pressed `q`: `tui::run` has returned and dropped the
    // command sender. Give the worker a brief window to notice the
    // disconnect and finish its current step, but don't wait forever —
    // the worker may be parked inside a patient-forever retry loop
    // (e.g. printer never opened), which would otherwise hang exit. The
    // journal is flushed after every write, so exiting mid-step is safe.
    let _ = tokio::time::timeout(Duration::from_millis(500), exit_rx).await;

    // Force-exit so a worker parked deep in a blocking retry loop (or a
    // lingering input-reader thread crossterm's EventStream spawns) can't
    // keep the process alive after the operator has quit. The terminal
    // was already restored by the TUI's guard on the way out.
    std::process::exit(0);
}

/// Background task: poll the printer for status every 5 seconds. On any
/// transition into a fault state, log a warning and (if configured)
/// trigger the alert command. On transition back to clean, log info.
///
/// If the printer is unreachable for 3 consecutive polls (~15s), close
/// and reopen the fd. This handles the USB re-enumeration that happens
/// when the printer is power-cycled — the old fd points at a stale
/// device after re-enumeration and will never read bytes even though a
/// physically-present printer exists at the same path.
async fn run_status_poller(
    printer: PrinterSlot,
    shared: Arc<Mutex<status::PrinterStatus>>,
    alert_command: Option<String>,
    path: String,
) {
    const POLL_INTERVAL: Duration = Duration::from_secs(5);
    const REOPEN_AFTER: u32 = 3;
    let mut last_clean = true;
    let mut consecutive_unreachable: u32 = 0;
    loop {
        tokio::time::sleep(POLL_INTERVAL).await;
        // Poll without *blocking* on an absent device: if the slot is
        // empty, try a single non-retrying open. If that fails (no
        // printer plugged in), report `unreachable` and move on — we must
        // not hold the slot lock in `open_printer_with_retry`'s forever
        // loop, which would starve the worker's print path.
        let new = {
            let mut guard = printer.lock().await;
            if guard.is_none() {
                if let Some(stream) = try_open_printer(&path).await {
                    *guard = Some(stream);
                }
            }
            match guard.as_mut() {
                Some(p) => status::poll(p).await,
                None => status::PrinterStatus::unknown(),
            }
        };

        // Track unreachable streak and reopen the fd if we've been
        // talking to a dead device for a while.
        if new.unreachable {
            consecutive_unreachable += 1;
            if consecutive_unreachable == REOPEN_AFTER {
                warn!(
                    consecutive_unreachable,
                    "printer unreachable for too long; dropping fd so it reopens"
                );
                // Clear the slot to `None`: the next poll (or the worker's
                // next print) reopens a fresh fd. This is what makes
                // unplug/replug transparent.
                *printer.lock().await = None;
                consecutive_unreachable = 0;
            }
        } else {
            consecutive_unreachable = 0;
        }

        let now_clean = new.is_clean();
        if last_clean && !now_clean {
            warn!(
                state = new.label(),
                "printer fault detected: {:?}", new
            );
            if let Some(cmd) = &alert_command {
                spawn_alert(cmd.clone());
            }
        } else if !last_clean && now_clean {
            info!("printer back to clean state");
        }
        last_clean = now_clean;
        *shared.lock().await = new;
    }
}

/// Drop the current printer fd so the next `ensure_printer_open` (or
/// poll) acquires a fresh one. Used to recover from USB re-enumeration
/// where the existing fd is stale after a power-cycle/replug. We clear
/// to `None` rather than eagerly reopening so we never block while
/// holding the slot — the reopen happens lazily on next use.
async fn drop_printer_fd(slot: &PrinterSlot) {
    *slot.lock().await = None;
}

/// Fire-and-forget alert command via `sh -c`. We don't wait for it: a
/// hung alert command must never block the print pipeline.
fn spawn_alert(cmd: String) {
    tokio::spawn(async move {
        let mut builder = tokio::process::Command::new("sh");
        builder.arg("-c").arg(&cmd);
        match builder.spawn() {
            Ok(mut child) => {
                // Reap on completion to avoid zombies, but don't block.
                let _ = tokio::process::Child::wait(&mut child).await;
            }
            Err(e) => {
                warn!(error = %e, cmd = %cmd, "alert command failed to spawn");
            }
        }
    });
}

/// Shared DomJudge client. Both the fetcher (`get_balloon`) and the
/// printer (`done_balloon`) need it, and both methods take `&mut self`,
/// so it lives behind a mutex.
type SharedRunner = Arc<Mutex<dj::DomJudgeRunner>>;

/// Ids the fetcher currently owns (fetched/recovered but not yet acked).
/// DomJudge keeps re-serving a balloon until it's acked, so the fetcher
/// consults this set to avoid re-journaling and re-boarding the same
/// balloon; the printer removes an id once it is successfully acked.
type InFlightSet = Arc<Mutex<std::collections::HashSet<usize>>>;

/// Spawn the fetch loop and the print loop. They run as two independent
/// tasks sharing the `BalloonBoard` and a handoff channel:
///
/// - The **fetcher** continuously pulls balloons from DomJudge, journals
///   each as `Fetched`, pushes it onto `board.pending`, and forwards it
///   over the handoff channel. It never blocks on the printer, so the
///   `pending` column and DomJudge health stay live even when the
///   printer is wedged.
/// - The **printer** receives balloons one at a time, moves each into the
///   `printing` slot, prints it, and acks DomJudge. A stuck printer only
///   stalls *this* loop; fetching carries on filling `pending`.
///
/// `pause`/`resume` gate the print loop only — fetching continues so the
/// queue keeps building while the operator holds the printer.
///
/// Returns once both loops have exited (operator quit / channels closed).
async fn run_worker(
    config: Arc<Config>,
    journal: Arc<Mutex<Journal>>,
    printer: PrinterSlot,
    stats: Arc<Mutex<Stats>>,
    printer_status: Arc<Mutex<status::PrinterStatus>>,
    board: Arc<Mutex<board::BalloonBoard>>,
    dj_status: Arc<Mutex<board::DomJudgeStatus>>,
    recovered: InFlight,
    rx: mpsc::Receiver<Command>,
) {
    let serv = match dj::DomJudgeRunner::new(
        Url::parse(&config.domjudge.url).expect("invalid DomJudge URL in config"),
        &config.domjudge.contest_id,
        &config.domjudge.user,
        &config.domjudge.password,
        dj::LocationFilter {
            locations: config.filter.locations.clone(),
        },
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            error!(error = %e, "cannot initialize DomJudge client; worker exiting");
            return;
        }
    };
    let serv: SharedRunner = Arc::new(Mutex::new(serv));

    // Unbounded handoff: the fetcher pulls ahead of the printer freely
    // (operator chose unbounded fetch-ahead). Each fetched balloon is
    // already journaled as `Fetched`, so a crash reprints whatever is
    // queued-but-unprinted — acceptable per the recovery policy.
    let (work_tx, work_rx) = mpsc::unbounded_channel::<Balloon>();

    let in_flight: InFlightSet = Arc::new(Mutex::new(std::collections::HashSet::new()));

    let fetcher = tokio::spawn(run_fetcher(
        journal.clone(),
        stats.clone(),
        board.clone(),
        dj_status.clone(),
        serv.clone(),
        recovered,
        in_flight.clone(),
        work_tx,
    ));

    let printer_loop = tokio::spawn(run_printer(
        config,
        journal,
        printer,
        stats,
        printer_status,
        board,
        serv,
        in_flight,
        work_rx,
        rx,
    ));

    // The print loop owns the control channel; when the operator quits,
    // its `rx` disconnects and it returns, which drops `work_rx` and in
    // turn lets the fetcher's `work_tx.send` fail so it too exits.
    let _ = printer_loop.await;
    fetcher.abort();
}

/// Continuously fetch balloons and feed them to the print loop. Never
/// blocks on the printer.
async fn run_fetcher(
    journal: Arc<Mutex<Journal>>,
    stats: Arc<Mutex<Stats>>,
    board: Arc<Mutex<board::BalloonBoard>>,
    dj_status: Arc<Mutex<board::DomJudgeStatus>>,
    serv: SharedRunner,
    recovered: InFlight,
    in_flight: InFlightSet,
    work_tx: mpsc::UnboundedSender<Balloon>,
) {
    use board::BalloonOutcome;

    // Service recovered (pre-restart) balloons first, oldest id first, so
    // they're reprinted before any newly-fetched work.
    let mut backlog: Vec<Balloon> = recovered
        .pending
        .into_values()
        .map(|(_was_printed, b)| b)
        .collect();
    backlog.sort_by_key(|b| std::cmp::Reverse(b.balloonid)); // pop() yields smallest first

    // Seed the shared in-flight set with recovered ids so they aren't
    // re-fetched on top of being reprinted. DomJudge keeps returning a
    // balloon on every poll until it is printed *and* acked, so without
    // this guard a balloon that can't be acked yet (e.g. printer offline)
    // is re-fetched, re-journaled, and re-pushed onto the board's pending
    // list on every poll cycle — the journal spam and UI flood the
    // operator saw. The printer removes an id once it is successfully
    // acked (see `ack_balloon`).
    {
        let mut guard = in_flight.lock().await;
        guard.extend(backlog.iter().map(|b| b.balloonid));
    }

    loop {
        // Recovery backlog drains before new fetches.
        let balloon = if let Some(b) = backlog.pop() {
            info!(balloon_id = b.balloonid, team = %b.team, "reprinting recovered balloon");
            b
        } else {
            match serv.lock().await.get_balloon().await {
                Ok(Some(b)) => {
                    dj_status.lock().await.mark_success();
                    // Already own it this run? DomJudge will keep returning
                    // it until it's acked; don't re-journal or re-board.
                    // Standalone lock, released before the await below.
                    if in_flight.lock().await.contains(&b.balloonid) {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                    b
                }
                Ok(None) => {
                    // Queue empty: DomJudge is healthy, just nothing to do.
                    dj_status.lock().await.mark_success();
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
                Err(e) => {
                    warn!(error = %e, "fetch failed; retrying after backoff");
                    stats.lock().await.last_error = Some(format!("fetch: {}", e));
                    stats.lock().await.retries += 1;
                    dj_status.lock().await.mark_failure(format!("{}", e));
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            }
        };

        let id = balloon.balloonid;
        // Mark owned before the handoff so a later poll can't re-fetch the
        // same id. Standalone lock, released immediately. (Recovered ids
        // are already present; inserting again is harmless.)
        in_flight.lock().await.insert(id);
        // Surface on the board and journal *before* handing off, so a
        // crash sees this balloon as pending and reprints it.
        board.lock().await.fetched(balloon.clone());
        if let Err(e) = journal.lock().await.fetched(&balloon).await {
            error!(error = %e, balloon_id = id, "cannot write to journal; skipping balloon");
            stats.lock().await.last_error = Some(format!("journal: {}", e));
            board
                .lock()
                .await
                .outcome(id, BalloonOutcome::Failed(format!("journal: {}", e)));
            continue;
        }

        // Hand off to the print loop. A send error means the printer
        // loop has exited (operator quit) — stop fetching.
        if work_tx.send(balloon).is_err() {
            break;
        }
    }
}

/// Receive balloons from the fetcher and drive them through the printer:
/// pre-print gate, print, post-print verify, ack. Handles pause/resume.
async fn run_printer(
    config: Arc<Config>,
    journal: Arc<Mutex<Journal>>,
    printer: PrinterSlot,
    stats: Arc<Mutex<Stats>>,
    printer_status: Arc<Mutex<status::PrinterStatus>>,
    board: Arc<Mutex<board::BalloonBoard>>,
    serv: SharedRunner,
    in_flight: InFlightSet,
    mut work_rx: mpsc::UnboundedReceiver<Balloon>,
    mut rx: mpsc::Receiver<Command>,
) {
    use board::BalloonOutcome;
    let mut pause = false;

    loop {
        // Honor pause: while paused, only listen for control messages.
        // Fetching continues independently, so `pending` keeps filling.
        while pause {
            match rx.recv().await {
                Some(Command::Resume) => {
                    pause = false;
                    info!("worker resumed");
                }
                Some(Command::Pause) => {}
                // Nothing is printing while paused, so mark-done is a no-op.
                Some(Command::MarkDone) => {}
                None => return, // operator quit
            }
        }

        // Wait for the next balloon or a control message, whichever first.
        let balloon = tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Some(Command::Pause) => { pause = true; info!("worker paused"); }
                    Some(Command::Resume) => {}
                    // No balloon is printing yet, so mark-done is a no-op.
                    Some(Command::MarkDone) => {}
                    None => return, // operator quit
                }
                continue;
            }
            work = work_rx.recv() => {
                match work {
                    Some(b) => b,
                    None => return, // fetcher gone
                }
            }
        };

        let id = balloon.balloonid;

        let contest_start = serv.lock().await.contest_start();
        // Color overrides apply to the current balloon *and* the "should
        // already have" list, resolved inside `new`.
        let mut output: BalloonOutput =
            BalloonOutput::new(balloon.clone(), contest_start, config.color.as_ref());
        // Override the printed location from the team-name map, when the
        // team matches exactly one configured substring. No match keeps the
        // DomJudge-reported location; an ambiguous match is left unchanged
        // and logged so the operator can fix the config.
        if let Some(overrides) = config.location.as_ref() {
            match resolve_location_override(overrides, &output.team) {
                Ok(Some(seat)) => output.location = seat,
                Ok(None) => {}
                Err(seats) => warn!(
                    balloon_id = id,
                    team = %output.team,
                    seats = %seats.join(", "),
                    "team matches multiple location overrides; keeping original location"
                ),
            }
        }
        let bytes = render(&config.format, &output);

        // Move from pending into the live "printing" slot.
        {
            let mut b = board.lock().await;
            b.start_printing(id);
            if b.printing.is_none() {
                b.start_printing_balloon(balloon.clone());
            }
        }

        // Pre-print gate: block until the printer reports clean status,
        // but stay responsive to operator commands.
        match wait_for_clean(&printer, &printer_status, &config.printer, id, None, &mut rx).await {
            WaitResult::Clean => {}
            WaitResult::MarkDone => {
                // Operator relayed this balloon by hand while the printer
                // was down: ack it without printing and mark it distinctly.
                info!(balloon_id = id, "operator manually marked done (no print)");
                ack_balloon(&serv, &journal, &stats, &board, &in_flight, id, BalloonOutcome::ManualAck).await;
                continue;
            }
            WaitResult::Paused => {
                // Put the balloon back so it isn't lost, then enter pause.
                board.lock().await.requeue_printing();
                pause = true;
                info!("worker paused");
                continue;
            }
            // No timeout was set for the pre-print gate, so TimedOut here
            // only happens on channel close (operator quit).
            WaitResult::TimedOut => return,
        }

        // Print with unbounded patience. `ensure_printer_open` materializes
        // the fd (blocking until a printer is present) so this works even
        // on the first balloon with no printer attached yet.
        {
            let mut guard = ensure_printer_open(&printer, &config.printer).await;
            let p = guard.as_mut().expect("ensure_printer_open guarantees Some");
            write_resilient(p, &config.printer, &bytes).await;
        }

        // Record Printed *before* acking. A crash here reprints on restart.
        if let Err(e) = journal.lock().await.printed(id).await {
            error!(error = %e, balloon_id = id, "cannot write Printed to journal");
        }
        stats.lock().await.printed += 1;
        info!(balloon_id = id, team = %output.team, problem = %output.problem, "printed");

        // Post-print verification with a 60s budget; defer the ack if the
        // printer stays dirty (balloon reprints on restart).
        match wait_for_clean(
            &printer,
            &printer_status,
            &config.printer,
            id,
            Some(Duration::from_secs(60)),
            &mut rx,
        )
        .await
        {
            WaitResult::Clean => {}
            WaitResult::MarkDone => {
                // Already printed; operator just confirms done — ack it.
                ack_balloon(&serv, &journal, &stats, &board, &in_flight, id, BalloonOutcome::ManualAck).await;
                continue;
            }
            WaitResult::TimedOut | WaitResult::Paused => {
                let label = printer_status.lock().await.label().to_string();
                warn!(
                    balloon_id = id,
                    state = %label,
                    "post-print status still dirty after 60s; deferring ack (will reprint on restart)"
                );
                stats.lock().await.last_error = Some(format!("post-print: {}", label));
                board
                    .lock()
                    .await
                    .outcome(id, BalloonOutcome::DeferredAck(label));
                continue;
            }
        }

        // Normal ack path.
        ack_balloon(&serv, &journal, &stats, &board, &in_flight, id, BalloonOutcome::Acked).await;
    }
}

/// Ack a balloon on DomJudge (retrying transient failures), journal it as
/// `Acked`, and record `success_outcome` on the board. On persistent
/// failure, records a `DeferredAck` instead so it reprints on restart.
/// Shared by the normal post-print path and the manual mark-done path.
async fn ack_balloon(
    serv: &SharedRunner,
    journal: &Arc<Mutex<Journal>>,
    stats: &Arc<Mutex<Stats>>,
    board: &Arc<Mutex<board::BalloonBoard>>,
    in_flight: &InFlightSet,
    id: usize,
    success_outcome: board::BalloonOutcome,
) {
    use board::BalloonOutcome;
    let mut ack_attempts = 0u32;
    loop {
        ack_attempts += 1;
        let ack = serv.lock().await.done_balloon(id).await;
        match ack {
            Ok(()) => {
                let _ = journal.lock().await.acked(id).await;
                board.lock().await.outcome(id, success_outcome);
                // Terminal: drop from the in-flight guard so a future
                // re-issue of this id (should DomJudge ever resurface it)
                // is treated as fresh work. A failed ack below deliberately
                // keeps the id, so it reprints on restart rather than being
                // re-fetched as a duplicate. Standalone lock.
                in_flight.lock().await.remove(&id);
                break;
            }
            Err(e) if ack_attempts < 5 => {
                warn!(error = %e, attempt = ack_attempts, balloon_id = id, "ack failed; retrying");
                stats.lock().await.retries += 1;
                tokio::time::sleep(Duration::from_secs(1 << ack_attempts)).await;
            }
            Err(e) => {
                error!(error = %e, balloon_id = id, "ack failed after retries; will reprint on next restart");
                stats.lock().await.last_error = Some(format!("ack: {}", e));
                board
                    .lock()
                    .await
                    .outcome(id, BalloonOutcome::DeferredAck(format!("ack: {}", e)));
                break;
            }
        }
    }
}

/// Outcome of waiting for the printer to be ready.
enum WaitResult {
    /// Printer reported a clean status.
    Clean,
    /// `max_wait` elapsed without a clean status.
    TimedOut,
    /// The operator pressed `d` (manual mark-done) during the wait; the
    /// caller should ack the balloon without printing it.
    MarkDone,
    /// The operator paused during the wait; the caller should defer the
    /// balloon back and enter the paused state.
    Paused,
}

/// Poll the printer status until it's clean, while staying responsive to
/// operator commands arriving on `rx`. `max_wait`: `None` waits forever;
/// `Some(d)` yields `TimedOut` after `d`. Reopens the fd after 3
/// consecutive unreachable polls to handle USB re-enumeration.
///
/// Selecting on `rx` here is what makes the manual mark-done keybind work
/// even while the print loop is otherwise blocked waiting for a dead
/// printer — the whole point of the feature.
async fn wait_for_clean(
    printer: &PrinterSlot,
    shared: &Arc<Mutex<status::PrinterStatus>>,
    path: &str,
    balloon_id: usize,
    max_wait: Option<Duration>,
    rx: &mut mpsc::Receiver<Command>,
) -> WaitResult {
    const REOPEN_AFTER: u32 = 3;
    let start = std::time::Instant::now();
    let mut consecutive_unreachable: u32 = 0;
    let mut announced_wait = false;

    loop {
        let s = {
            // Try to open the fd *without* blocking: if we block forever in
            // `open_printer_with_retry` here, we'd never reach the command
            // `select!` below and the operator's keybinds (pause, manual
            // mark-done, quit) would be dead while the printer is absent.
            // A non-retrying open + "unreachable" status keeps us looping
            // through the responsive select each second instead.
            let mut guard = printer.lock().await;
            if guard.is_none() {
                if let Some(stream) = try_open_printer(path).await {
                    *guard = Some(stream);
                }
            }
            match guard.as_mut() {
                Some(p) => status::poll(p).await,
                None => status::PrinterStatus::unknown(),
            }
        };
        *shared.lock().await = s.clone();

        if s.is_clean() {
            if announced_wait {
                info!(balloon_id, "printer ready; resuming");
            }
            return WaitResult::Clean;
        }

        if !announced_wait {
            warn!(
                balloon_id,
                state = s.label(),
                "printer not ready; waiting for clean status"
            );
            announced_wait = true;
        }

        if s.unreachable {
            consecutive_unreachable += 1;
            if consecutive_unreachable >= REOPEN_AFTER {
                warn!(
                    balloon_id,
                    consecutive_unreachable, "dropping printer fd after persistent unreachable"
                );
                drop_printer_fd(printer).await;
                consecutive_unreachable = 0;
            }
        } else {
            consecutive_unreachable = 0;
        }

        if let Some(limit) = max_wait {
            if start.elapsed() >= limit {
                return WaitResult::TimedOut;
            }
        }

        // Sleep one poll interval, but wake early for operator commands.
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            msg = rx.recv() => match msg {
                Some(Command::MarkDone) => return WaitResult::MarkDone,
                Some(Command::Pause) => return WaitResult::Paused,
                // Resume while not paused is a no-op; keep waiting.
                Some(Command::Resume) => {}
                // Channel closed (operator quit): treat as timeout so the
                // caller unwinds and the loop exits.
                None => return WaitResult::TimedOut,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Balloon, BalloonOutput, TotalValue, resolve_location_override};
    use std::collections::HashMap;

    fn color_map() -> HashMap<String, String> {
        [("A", "Apfelsine"), ("B", "Burgunder"), ("L", "Löwenzahngelb")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn total(entries: &[(&str, &str)]) -> HashMap<String, TotalValue> {
        entries
            .iter()
            .map(|(p, c)| {
                (
                    p.to_string(),
                    TotalValue {
                        color: c.to_string(),
                        rgb: None,
                    },
                )
            })
            .collect()
    }

    fn balloon(problem: &str, total: HashMap<String, TotalValue>) -> Balloon {
        Balloon {
            problem: problem.to_string(),
            team: "t1: Example".to_string(),
            location: Some("Karlsruhe Institute of Technology".to_string()),
            affiliation: Some("KIT".to_string()),
            affiliationid: Some("5".to_string()),
            total,
            balloonid: 1,
            time: None,
        }
    }

    #[test]
    fn color_override_applies_to_current_and_previous() {
        // Current problem L (solved), with earlier solves A and B.
        let b = balloon(
            "L",
            total(&[("L", "yellow"), ("A", "orange"), ("B", "darkred")]),
        );
        let out = BalloonOutput::new(b, None, Some(&color_map()));
        // Current color overridden.
        assert_eq!(out.color, "Löwenzahngelb");
        // Previous list uses overrides too, sorted by letter.
        assert_eq!(out.previous, "  A Apfelsine\n  B Burgunder");
    }

    #[test]
    fn previous_falls_back_to_domjudge_color_when_unmapped() {
        // Problem Z has no override; its DomJudge color must survive.
        let b = balloon("L", total(&[("L", "yellow"), ("Z", "teal")]));
        let out = BalloonOutput::new(b, None, Some(&color_map()));
        assert_eq!(out.previous, "  Z teal");
    }

    #[test]
    fn no_override_map_keeps_domjudge_colors_everywhere() {
        let b = balloon("L", total(&[("L", "yellow"), ("A", "orange")]));
        let out = BalloonOutput::new(b, None, None);
        assert_eq!(out.color, "yellow");
        assert_eq!(out.previous, "  A orange");
    }

    fn overrides() -> HashMap<String, String> {
        // A representative slice of the real KIT seating config.
        [
            ("A1", "Vitruvius"),
            ("A2", "It is never"),
            ("B4", "Where's my"),
            ("C4", "TIꓘKIT"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    #[test]
    fn unique_substring_resolves_to_seat() {
        let o = overrides();
        // Real DomJudge names carry a "t1167: " prefix; the substring still
        // matches inside the full name.
        assert_eq!(
            resolve_location_override(&o, "t1167: Vitruvius").unwrap(),
            Some("A1".to_string())
        );
        assert_eq!(
            resolve_location_override(&o, "t1147: TIꓘKIT").unwrap(),
            Some("C4".to_string())
        );
    }

    #[test]
    fn no_match_keeps_original_location() {
        let o = overrides();
        assert_eq!(
            resolve_location_override(&o, "t999: Some Other Team").unwrap(),
            None
        );
    }

    #[test]
    fn ambiguous_match_is_rejected_with_seats() {
        let mut o = overrides();
        // Two overrides whose substrings both occur in one team name.
        o.insert("Z1".to_string(), "Team".to_string());
        o.insert("Z2".to_string(), "Awesome".to_string());
        let err = resolve_location_override(&o, "Team Awesome").unwrap_err();
        assert_eq!(err, vec!["Z1".to_string(), "Z2".to_string()]);
    }
}
