//! The audit journal (T-376): what happened, in order, one structured record per state
//! change, kept apart from the text log and never dropped silently.
//!
//! The text log (`tandemd::logging`) is for people reading a stream and loses `INFO` under a
//! burst by design. The journal is for audits: JSON lines in `journal-YYYY-MM-DD.jsonl`,
//! compressed once the day is over, trimmed by size and age ([`retention`]), and readable
//! with `tandem logs` ([`query`]).
//!
//! Code that has no handle to the agent calls the process-wide [`record`]; the agent keeps
//! its own [`Arc<Journal>`], so two agents in one test process write to two journals.

pub mod bundle;
pub mod clock;
pub mod query;
pub mod retention;
pub mod rollup;
mod writer;

use std::sync::{Arc, OnceLock};

pub use serde_json::json;
pub use writer::{Config, DEFAULT_QUEUE, Journal, file_name, is_periodic};

static GLOBAL: OnceLock<Arc<Journal>> = OnceLock::new();

/// Opens the process's journal. Only the first call counts; later ones return the first.
pub fn init(cfg: Config) -> std::io::Result<Arc<Journal>> {
    if let Some(j) = GLOBAL.get() {
        return Ok(j.clone());
    }
    let j = Arc::new(Journal::open(cfg)?);
    Ok(GLOBAL.get_or_init(|| j).clone())
}

/// The process's journal, if it was opened.
pub fn global() -> Option<Arc<Journal>> {
    GLOBAL.get().cloned()
}

/// Records on the process's journal; nothing if there is none (tests, the CLI).
pub fn record(event: &str, fields: serde_json::Value) {
    if let Some(j) = GLOBAL.get() {
        j.record(event, fields);
    }
}

/// Like [`record`], and returns once it is on disk.
pub fn record_durable(event: &str, fields: serde_json::Value) {
    if let Some(j) = GLOBAL.get() {
        j.record_durable(event, fields);
    }
}

/// Waits for the process's queued records to reach the disk.
pub fn flush() {
    if let Some(j) = GLOBAL.get() {
        j.flush();
    }
}
