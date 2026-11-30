//! Per-activation job command ledger.
//!
//! While a worker runs a handler, the job's activation is registered here. When the handler
//! sends a terminal command for that job itself ([`CamundaClient::complete_job`],
//! [`CamundaClient::fail_job`] or [`CamundaClient::throw_job_error`]), the command is
//! recorded *before* it is sent, so "sent" covers a succeeded, rejected or unknown outcome.
//! The worker consults the ledger before its automatic command and skips it when one was
//! recorded.
//!
//! [`CamundaClient::complete_job`]: super::client::CamundaClient::complete_job
//! [`CamundaClient::fail_job`]: super::client::CamundaClient::fail_job
//! [`CamundaClient::throw_job_error`]: super::client::CamundaClient::throw_job_error

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A terminal job command a handler sent itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TerminalCommand {
    Complete,
    Fail,
    ThrowError,
}

#[derive(Debug, Default)]
struct Entry {
    /// Activations of this job key currently running a handler.
    activations: usize,
    sent: Option<TerminalCommand>,
}

/// Shared by every clone of a client. Only registered job keys are recorded, so commands
/// sent outside a worker never grow it.
#[derive(Debug, Clone, Default)]
pub(crate) struct CommandLedger {
    entries: Arc<Mutex<HashMap<String, Entry>>>,
}

impl CommandLedger {
    /// Register a running activation of `job_key`; dropping the guard unregisters it.
    pub(crate) fn register(&self, job_key: &str) -> Activation {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entries.entry(job_key.to_string()).or_default();
        entry.activations += 1;
        Activation {
            ledger: self.clone(),
            job_key: job_key.to_string(),
        }
    }

    /// Record that a terminal command for `job_key` is about to be sent.
    pub(crate) fn record(&self, job_key: &str, command: TerminalCommand) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(job_key) {
            entry.sent.get_or_insert(command);
        }
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.lock().unwrap().is_empty()
    }

    fn sent(&self, job_key: &str) -> Option<TerminalCommand> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.get(job_key).and_then(|e| e.sent)
    }
}

/// A registered activation. Dropping it removes the entry once no activation of the key runs.
#[derive(Debug)]
pub(crate) struct Activation {
    ledger: CommandLedger,
    job_key: String,
}

impl Activation {
    /// The terminal command the handler sent for this job, if any.
    pub(crate) fn terminal_command_sent(&self) -> Option<TerminalCommand> {
        self.ledger.sent(&self.job_key)
    }
}

impl Drop for Activation {
    fn drop(&mut self) {
        let mut entries = self
            .ledger
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&self.job_key) {
            entry.activations = entry.activations.saturating_sub(1);
            if entry.activations == 0 {
                entries.remove(&self.job_key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_only_registered_keys_and_cleans_up() {
        let ledger = CommandLedger::default();
        ledger.record("1", TerminalCommand::Fail);
        let a = ledger.register("1");
        assert_eq!(a.terminal_command_sent(), None);
        ledger.record("1", TerminalCommand::Fail);
        ledger.record("1", TerminalCommand::Complete);
        assert_eq!(a.terminal_command_sent(), Some(TerminalCommand::Fail));
        drop(a);
        assert!(ledger.entries.lock().unwrap().is_empty());
    }
}
