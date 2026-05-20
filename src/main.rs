mod dj;
mod error;
mod map;
mod sanitize;
mod state;
mod status;

use crate::error::{Error, Result};
use crate::state::{InFlight, Journal};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, mpsc, oneshot};
use tracing::{error, info, warn};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TotalValue {
    pub color: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Balloon {
    pub problem: String,
    pub team: String,
    pub location: Option<String>,
    pub total: std::collections::HashMap<String, TotalValue>,
    pub balloonid: usize,
}

#[derive(Debug, Deserialize, Serialize)]
struct BalloonOutput {
    pub problem: String,
    pub team: String,
    pub location: String,
    pub color: String,
    pub total: String,
    /// Multi-line ASCII vibe-map of the venue with the team's location
    /// marked. Populated by `render` after sanitization so the map is
    /// based on the cleaned location string.
    pub map: String,
}

impl From<Balloon> for BalloonOutput {
    fn from(b: Balloon) -> Self {
        let Balloon {
            problem,
            team,
            location,
            total,
            ..
        } = b;
        let location = location.unwrap_or_else(|| "unknown".to_owned());
        let color = total.get(&problem).map_or("?", |x| &x.color).to_string();
        let total = total.into_keys().collect::<Vec<_>>().join(",");
        BalloonOutput {
            problem,
            team,
            location,
            color,
            total,
            map: String::new(), // filled in by render()
        }
    }
}

#[derive(Deserialize)]
struct DomJudge {
    url: String,
    contest_id: String,
    user: String,
    password: String,
}

#[derive(Deserialize)]
struct Config {
    printer: String,
    format: String,
    domjudge: DomJudge,
    color: Option<std::collections::HashMap<String, String>>,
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
    Status,
}

/// Stats surfaced via the REPL `status` command and on shutdown.
#[derive(Debug, Default, Clone)]
struct Stats {
    printed: u64,
    skipped: u64,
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
        map: MAP_SENTINEL.to_string(),
    };
    let tt = text_placeholder::Template::new(&config.format);
    tt.fill_with_struct(&dummy)
        .map_err(|e| Error::Template(format!("template rendering failed against dummy: {}", e)))?;
    Ok(())
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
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

    let printer = open_printer_with_retry(&config.printer).await;
    let printer = Arc::new(Mutex::new(printer));

    let stats = Arc::new(Mutex::new(Stats::default()));
    let printer_status = Arc::new(Mutex::new(status::PrinterStatus::default()));

    let (tx, rx) = mpsc::channel::<Command>(8);
    let (exit_tx, exit_rx) = oneshot::channel::<()>();

    let worker_config = Arc::new(config);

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
    tokio::spawn(async move {
        run_worker(
            worker_config_clone,
            worker_journal,
            worker_printer,
            worker_stats,
            worker_printer_status,
            recovered,
            rx,
        )
        .await;
        let _ = exit_tx.send(());
    });

    run_repl(tx, stats, printer_status).await;
    let _ = exit_rx.await;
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
    printer: Arc<Mutex<tokio_serial::SerialStream>>,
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
        let new = {
            let mut p = printer.lock().await;
            status::poll(&mut p).await
        };

        // Track unreachable streak and reopen the fd if we've been
        // talking to a dead device for a while.
        if new.unreachable {
            consecutive_unreachable += 1;
            if consecutive_unreachable == REOPEN_AFTER {
                warn!(
                    consecutive_unreachable,
                    "printer unreachable for too long; reopening fd"
                );
                reopen_printer_in_place(&printer, &path).await;
                // Reset the counter; next poll will report the real state.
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

/// Close and reopen the printer fd in place. Used to recover from USB
/// re-enumeration where the existing fd is stale. Blocks the caller
/// until a new fd is acquired; `open_printer_with_retry` itself loops
/// indefinitely so this returns only when the device is back.
async fn reopen_printer_in_place(file: &Arc<Mutex<tokio_serial::SerialStream>>, path: &str) {
    let new = open_printer_with_retry(path).await;
    *file.lock().await = new;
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

async fn run_worker(
    config: Arc<Config>,
    journal: Arc<Mutex<Journal>>,
    printer: Arc<Mutex<tokio_serial::SerialStream>>,
    stats: Arc<Mutex<Stats>>,
    printer_status: Arc<Mutex<status::PrinterStatus>>,
    recovered: InFlight,
    mut rx: mpsc::Receiver<Command>,
) {
    let mut serv = match dj::DomJudgeRunner::new(
        Url::parse(&config.domjudge.url).expect("invalid DomJudge URL in config"),
        &config.domjudge.contest_id,
        &config.domjudge.user,
        &config.domjudge.password,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            error!(error = %e, "cannot initialize DomJudge client; worker exiting");
            return;
        }
    };

    // Drain recovered (pre-restart) balloons first so they're served
    // before any newly-fetched ones.
    let mut backlog: Vec<Balloon> = recovered
        .pending
        .into_values()
        .map(|(_was_printed, b)| b)
        .collect();
    // Sort by id for determinism; oldest first.
    backlog.sort_by_key(|b| b.balloonid);

    let mut pause = false;

    loop {
        // Handle control messages without blocking the work loop.
        match rx.try_recv() {
            Ok(Command::Pause) => {
                pause = true;
                info!("worker paused");
            }
            Ok(Command::Resume) => {
                pause = false;
                info!("worker resumed");
            }
            Ok(Command::Status) => {
                let s = stats.lock().await;
                println!(
                    "[status] printed={} skipped={} retries={} last_error={:?} pause={}",
                    s.printed, s.skipped, s.retries, s.last_error, pause
                );
            }
            Err(mpsc::error::TryRecvError::Disconnected) => break,
            Err(mpsc::error::TryRecvError::Empty) => {}
        }

        if pause {
            // Sleep until a control message arrives.
            match rx.recv().await {
                Some(Command::Resume) => {
                    pause = false;
                    info!("worker resumed");
                }
                Some(Command::Pause) => {} // already paused
                Some(Command::Status) => {
                    let s = stats.lock().await;
                    println!(
                        "[status] printed={} skipped={} retries={} last_error={:?} pause=true",
                        s.printed, s.skipped, s.retries, s.last_error
                    );
                }
                None => break,
            }
            continue;
        }

        // Service the recovery backlog before pulling new work.
        let balloon = if let Some(b) = backlog.pop() {
            info!(balloon_id = b.balloonid, team = %b.team, "reprinting recovered balloon");
            Some(b)
        } else {
            match serv.get_balloon().await {
                Ok(opt) => opt,
                Err(e) => {
                    warn!(error = %e, "fetch failed; retrying after backoff");
                    stats.lock().await.last_error = Some(format!("fetch: {}", e));
                    stats.lock().await.retries += 1;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            }
        };

        let Some(balloon) = balloon else {
            // Nothing to do — wait either for a tick or a control msg.
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                msg = rx.recv() => match msg {
                    Some(Command::Pause) => pause = true,
                    Some(Command::Status) => {
                        let s = stats.lock().await;
                        println!(
                            "[status] printed={} skipped={} retries={} last_error={:?} idle",
                            s.printed, s.skipped, s.retries, s.last_error
                        );
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            continue;
        };

        let id = balloon.balloonid;
        // Record the fetch *before* any side effects. If we crash after
        // this, recovery will see this balloon as pending and reprint.
        if let Err(e) = journal.lock().await.fetched(&balloon).await {
            error!(error = %e, balloon_id = id, "cannot write to journal; pausing");
            stats.lock().await.last_error = Some(format!("journal: {}", e));
            pause = true;
            continue;
        }

        let mut output: BalloonOutput = balloon.clone().into();
        // Per-problem color override from config.
        if let Some(c) = config.color.as_ref().and_then(|m| m.get(&output.problem)) {
            output.color = c.clone();
        }

        let bytes = render(&config.format, &output);

        // Pre-print gate: block (forever) until the printer reports
        // clean status. Reopens the fd if the device disappears (USB
        // re-enumeration after a power cycle).
        wait_for_clean(
            &printer,
            &printer_status,
            &config.printer,
            id,
            None,
        )
        .await;

        // Print with unbounded patience: paper changes can take 20+
        // seconds, and a balloon should never be skipped just because
        // the operator is mid-maintenance. write_resilient blocks until
        // the bytes are accepted.
        {
            let mut p = printer.lock().await;
            write_resilient(&mut p, &config.printer, &bytes).await;
        }

        // Record Printed *before* acking DomJudge. If we crash between
        // here and the ack, recovery sees Printed-without-Acked and
        // reprints (one duplicate receipt is preferable to a missed one).
        if let Err(e) = journal.lock().await.printed(id).await {
            error!(error = %e, balloon_id = id, "cannot write Printed to journal");
        }
        stats.lock().await.printed += 1;
        info!(balloon_id = id, team = %output.team, problem = %output.problem, "printed");

        // Post-print verification: query the printer once more. If the
        // print finished but the printer is now in a fault state (e.g.
        // paper jammed during the last cut, or operator briefly
        // powered the printer off), wait up to 60s for it to clear.
        // If still dirty after 60s, defer the ack — the balloon stays
        // as Printed-but-not-Acked in the journal and reprints on restart.
        let post_clean = wait_for_clean(
            &printer,
            &printer_status,
            &config.printer,
            id,
            Some(Duration::from_secs(60)),
        )
        .await;
        if !post_clean {
            let label = printer_status.lock().await.label().to_string();
            warn!(
                balloon_id = id,
                state = %label,
                "post-print status still dirty after 60s; deferring ack (will reprint on restart)"
            );
            stats.lock().await.last_error = Some(format!("post-print: {}", label));
            continue;
        }

        // Ack DomJudge. Retry transient failures aggressively because
        // *not* acking means we'll re-pull this balloon and reprint.
        let mut ack_attempts = 0u32;
        loop {
            ack_attempts += 1;
            match serv.done_balloon(id).await {
                Ok(()) => {
                    let _ = journal.lock().await.acked(id).await;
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
                    break;
                }
            }
        }
    }
}

/// Poll the printer status until it's clean, with optional timeout.
/// `max_wait`: `None` means wait forever; `Some(d)` returns `false` if
/// status doesn't clear within `d`. Reopens the fd after 3 consecutive
/// unreachable polls to handle USB re-enumeration.
///
/// Returns `true` on a clean status; `false` on timeout.
async fn wait_for_clean(
    printer: &Arc<Mutex<tokio_serial::SerialStream>>,
    shared: &Arc<Mutex<status::PrinterStatus>>,
    path: &str,
    balloon_id: usize,
    max_wait: Option<Duration>,
) -> bool {
    const REOPEN_AFTER: u32 = 3;
    let start = std::time::Instant::now();
    let mut consecutive_unreachable: u32 = 0;
    let mut announced_wait = false;

    loop {
        let s = {
            let mut p = printer.lock().await;
            status::poll(&mut p).await
        };
        *shared.lock().await = s.clone();

        if s.is_clean() {
            if announced_wait {
                info!(balloon_id, "printer ready; resuming");
            }
            return true;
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
                    consecutive_unreachable, "reopening printer fd after persistent unreachable"
                );
                reopen_printer_in_place(printer, path).await;
                consecutive_unreachable = 0;
            }
        } else {
            consecutive_unreachable = 0;
        }

        if let Some(limit) = max_wait {
            if start.elapsed() >= limit {
                return false;
            }
        }

        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn run_repl(
    tx: mpsc::Sender<Command>,
    stats: Arc<Mutex<Stats>>,
    printer_status: Arc<Mutex<status::PrinterStatus>>,
) {
    let mut rl = rustyline::DefaultEditor::new().expect("cannot init readline");
    let mut paused = false;

    loop {
        // Reflect printer fault in the prompt so operator sees it
        // without typing `status` first.
        let ps = printer_status.lock().await.clone();
        let prompt: String = match (paused, ps.is_clean()) {
            (true, _) => "balloon (paused)  >> ".to_string(),
            (false, true) => "balloon (running) >> ".to_string(),
            (false, false) => format!("balloon ({}) >> ", ps.label()),
        };
        let readline = rl.readline(&prompt);
        use rustyline::error::ReadlineError;
        match readline.as_deref() {
            Ok("exit") => break,
            Ok("pause") => {
                if tx.send(Command::Pause).await.is_err() {
                    break;
                }
                paused = true;
            }
            Ok("resume") => {
                if tx.send(Command::Resume).await.is_err() {
                    break;
                }
                paused = false;
            }
            Ok("status") => {
                // Print local stats snapshot immediately, then also ask
                // the worker to log its view (useful if pause is set).
                let s = stats.lock().await.clone();
                let ps = printer_status.lock().await.clone();
                println!(
                    "printed={} skipped={} retries={} last_error={:?}",
                    s.printed, s.skipped, s.retries, s.last_error
                );
                println!(
                    "printer: {} (offline={} cover_open={} paper_end={} paper_near_end={} error={} unreachable={})",
                    ps.label(),
                    ps.offline,
                    ps.cover_open,
                    ps.paper_end,
                    ps.paper_near_end,
                    ps.error,
                    ps.unreachable
                );
                let _ = tx.send(Command::Status).await;
            }
            Ok("help") => {
                println!("commands: pause, resume, status, exit");
            }
            Ok("") => {}
            Ok(_) => println!("unknown command (try 'help')"),
            Err(ReadlineError::Interrupted) => {
                paused = !paused;
                let r = match paused {
                    true => tx.send(Command::Pause).await,
                    false => tx.send(Command::Resume).await,
                };
                if r.is_err() {
                    break;
                }
            }
            Err(ReadlineError::Eof) => println!("use ``exit'' to quit"),
            Err(e) => {
                println!("error: {}", e);
                break;
            }
        }
    }

    drop(tx);
}
