//! Error taxonomy for the balloon printer.
//!
//! The key distinction encoded here is **transient vs poison**: a
//! `Transient` error is something the worker should retry (printer
//! offline for 200ms, DomJudge returning 502 during a deploy). A
//! `Poison` error is per-balloon — retrying with the same input will
//! never succeed, so the worker logs and skips. The supervisor uses
//! this classification to decide between backoff-and-retry vs
//! mark-as-failed-and-move-on.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("HTTP error: {0}")]
    HttpError(#[from] reqwest::Error),

    #[error("cannot get CSRF token")]
    CsrfError,

    #[error("printer I/O error: {0}")]
    PrinterIo(#[source] std::io::Error),

    #[error("cannot open printer device {path:?}: {source}")]
    PrinterOpen {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("template rendering failed: {0}")]
    Template(String),

    #[error("state file error: {0}")]
    State(#[source] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// Classify an error as transient (worth retrying) or poison
    /// (skip this balloon, move on).
    pub fn is_transient(&self) -> bool {
        match self {
            // Network-level reqwest errors are usually transient
            // (timeout, connection reset, 5xx). We treat *all* reqwest
            // errors as transient; the worker's retry budget will catch
            // genuine permanent failures (auth, 404) by exhausting
            // attempts rather than by introspecting reqwest's opaque
            // error types.
            Error::HttpError(_) => true,
            // Printer I/O: paper out, USB stall, buffer full. All worth
            // retrying after operator intervention.
            Error::PrinterIo(_) | Error::PrinterOpen { .. } => true,
            // Template and CSRF and state errors mean something is
            // structurally wrong; retrying won't help.
            Error::Template(_) | Error::CsrfError | Error::State(_) => false,
        }
    }
}
