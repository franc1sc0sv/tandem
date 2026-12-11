//! The agent's way into the audit journal (T-376).

use std::sync::Arc;

use serde_json::Value;

use super::Agent;

impl Agent {
    /// Writes this agent's records to `journal` instead of the process's.
    pub fn with_journal(mut self, journal: Arc<tandem_journal::Journal>) -> Self {
        self.journal = Some(journal);
        self
    }

    /// Whether anything is listening: this agent's own journal or the process's.
    pub fn has_journal(&self) -> bool {
        self.journal.is_some() || tandem_journal::global().is_some()
    }

    /// One audit record: a state transition, with what is known about it.
    pub fn audit(&self, event: &str, fields: Value) {
        match &self.journal {
            Some(j) => j.record(event, fields),
            None => tandem_journal::record(event, fields),
        }
    }

    /// Like [`Agent::audit`], on disk before it returns.
    pub fn audit_durable(&self, event: &str, fields: Value) {
        match &self.journal {
            Some(j) => j.record_durable(event, fields),
            None => tandem_journal::record_durable(event, fields),
        }
    }
}
