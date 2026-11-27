//! Append-only JSONL persistence for in-flight balloons.
//!
//! Each line is one `Event`. The file is opened append-mode and every
//! write is followed by `flush()` so a crash leaves the file in a
//! coherent state up to the last fully-written line (POSIX guarantees
//! `O_APPEND` writes <= PIPE_BUF are atomic; our lines are well under
//! that limit even with big team names).
//!
//! On startup, `replay` walks the file, applies each event to an
//! in-memory map, and returns the balloons that were `Fetched` but
//! never `Acked` — those are the ones the supervisor reprints.
//!
//! Recovery policy: reprint on recovery. If we crashed between print
//! and ack, the team will get a duplicate receipt — that's preferable
//! to losing the receipt entirely.

use crate::Balloon;
use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use tokio::io::AsyncWriteExt;

/// One event in the journal. `tag` is the discriminator so the JSONL
/// remains greppable: `grep '"tag":"Fetched"' state.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "tag")]
pub enum Event {
    /// We pulled this balloon from DomJudge and now own it locally.
    /// The full payload is stored so we can re-render after a restart
    /// without re-fetching (DomJudge may have moved on).
    Fetched {
        balloon_id: usize,
        unix_ts: i64,
        balloon: Balloon,
    },
    /// The receipt was successfully written to the printer device.
    /// We have NOT yet told DomJudge — between this event and Acked
    /// is the window where a crash forces a reprint on recovery.
    Printed { balloon_id: usize, unix_ts: i64 },
    /// DomJudge acknowledged `done_balloon`; the balloon is fully
    /// processed and can be forgotten.
    Acked { balloon_id: usize, unix_ts: i64 },
    /// Operator/code marked this balloon as poison (template error,
    /// encoding catastrophe, etc.). Logged for audit; we do NOT
    /// ack DomJudge so a human can investigate.
    Skipped {
        balloon_id: usize,
        unix_ts: i64,
        reason: String,
    },
}

impl Event {
    pub fn balloon_id(&self) -> usize {
        match self {
            Event::Fetched { balloon_id, .. }
            | Event::Printed { balloon_id, .. }
            | Event::Acked { balloon_id, .. }
            | Event::Skipped { balloon_id, .. } => *balloon_id,
        }
    }
}

fn now_ts() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// In-flight set computed by replaying the journal: balloon_id -> the
/// most recent state we have for that balloon, plus its payload.
#[derive(Debug, Default)]
pub struct InFlight {
    /// Balloons we fetched but never acked. Keyed by balloon_id, value
    /// is (was_already_printed, payload). On recovery, if
    /// `was_already_printed` is true we reprint anyway (per policy),
    /// but operators can grep the journal to see what happened.
    pub pending: HashMap<usize, (bool, Balloon)>,
}

pub struct Journal {
    file: tokio::fs::File,
}

impl Journal {
    /// Open the journal for append. Creates the file if missing.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path.as_ref())
            .await
            .map_err(Error::State)?;
        Ok(Self { file })
    }

    /// Read the entire journal and compute the in-flight set.
    /// Called at startup *before* opening the journal for append; uses
    /// a separate blocking read so we don't need the file handle.
    pub fn replay(path: impl AsRef<Path>) -> Result<InFlight> {
        let path = path.as_ref();
        let mut state = InFlight::default();
        let contents = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(state),
            Err(e) => return Err(Error::State(e)),
        };
        for (lineno, line) in contents.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            // Skip malformed lines rather than aborting recovery — a
            // partially-written final line is the common case after
            // a hard crash.
            let event: Event = match serde_json::from_str(line) {
                Ok(ev) => ev,
                Err(e) => {
                    eprintln!(
                        "state: skipping malformed line {} ({}): {}",
                        lineno + 1,
                        e,
                        line
                    );
                    continue;
                }
            };
            apply(&mut state, event);
        }
        Ok(state)
    }

    pub async fn append(&mut self, event: Event) -> Result<()> {
        let mut line = serde_json::to_string(&event).map_err(|e| {
            Error::State(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        })?;
        line.push('\n');
        self.file
            .write_all(line.as_bytes())
            .await
            .map_err(Error::State)?;
        // flush() on tokio File maps to a syscall-level flush of the
        // userspace buffer; it does NOT fsync. For our threat model
        // (process crash) this is sufficient — the kernel's page cache
        // survives. For machine crashes we'd want sync_data(), but
        // that's a 10ms+ hit per balloon and a contest server crash
        // mid-receipt is not the failure mode we're optimizing for.
        self.file.flush().await.map_err(Error::State)?;
        Ok(())
    }

    pub async fn fetched(&mut self, balloon: &Balloon) -> Result<()> {
        self.append(Event::Fetched {
            balloon_id: balloon.balloonid,
            unix_ts: now_ts(),
            balloon: balloon.clone(),
        })
        .await
    }

    pub async fn printed(&mut self, balloon_id: usize) -> Result<()> {
        self.append(Event::Printed {
            balloon_id,
            unix_ts: now_ts(),
        })
        .await
    }

    pub async fn acked(&mut self, balloon_id: usize) -> Result<()> {
        self.append(Event::Acked {
            balloon_id,
            unix_ts: now_ts(),
        })
        .await
    }

}

fn apply(state: &mut InFlight, event: Event) {
    let id = event.balloon_id();
    match event {
        Event::Fetched { balloon, .. } => {
            state.pending.insert(id, (false, balloon));
        }
        Event::Printed { .. } => {
            if let Some(entry) = state.pending.get_mut(&id) {
                entry.0 = true;
            }
        }
        Event::Acked { .. } | Event::Skipped { .. } => {
            state.pending.remove(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn mk_balloon(id: usize, team: &str) -> Balloon {
        Balloon {
            problem: "A".to_string(),
            team: team.to_string(),
            location: Some("Hall 1".to_string()),
            affiliation: None,
            affiliationid: None,
            total: HashMap::new(),
            balloonid: id,
            time: None,
        }
    }

    #[tokio::test]
    async fn fetched_only_is_pending_for_reprint() {
        let dir = tempdir_path();
        let path = dir.join("state.jsonl");
        let mut j = Journal::open(&path).await.unwrap();
        j.fetched(&mk_balloon(1, "Alpha")).await.unwrap();
        drop(j);

        let state = Journal::replay(&path).unwrap();
        assert!(state.pending.contains_key(&1));
        assert_eq!(state.pending[&1].0, false); // not yet printed
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn printed_but_not_acked_still_reprints() {
        let dir = tempdir_path();
        let path = dir.join("state2.jsonl");
        let mut j = Journal::open(&path).await.unwrap();
        let b = mk_balloon(2, "Beta");
        j.fetched(&b).await.unwrap();
        j.printed(2).await.unwrap();
        drop(j);

        let state = Journal::replay(&path).unwrap();
        assert!(state.pending.contains_key(&2));
        assert_eq!(state.pending[&2].0, true); // was printed
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn acked_is_forgotten() {
        let dir = tempdir_path();
        let path = dir.join("state3.jsonl");
        let mut j = Journal::open(&path).await.unwrap();
        j.fetched(&mk_balloon(3, "Gamma")).await.unwrap();
        j.printed(3).await.unwrap();
        j.acked(3).await.unwrap();
        drop(j);

        let state = Journal::replay(&path).unwrap();
        assert!(!state.pending.contains_key(&3));
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn malformed_lines_are_skipped() {
        let dir = tempdir_path();
        let path = dir.join("state4.jsonl");
        std::fs::write(
            &path,
            "{\"tag\":\"Fetched\",\"balloon_id\":4,\"unix_ts\":0,\"balloon\":{\"problem\":\"A\",\"team\":\"X\",\"location\":null,\"total\":{},\"balloonid\":4}}\nnot json\n{\"tag\":\"Acked\",\"balloon_id\":4,\"unix_ts\":1}\n",
        )
        .unwrap();
        let state = Journal::replay(&path).unwrap();
        assert!(!state.pending.contains_key(&4));
        std::fs::remove_file(&path).ok();
    }

    fn tempdir_path() -> PathBuf {
        std::env::temp_dir()
    }
}
