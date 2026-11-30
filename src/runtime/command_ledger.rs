//! Per-activation job command ledger.
//!
//! While a worker runs a handler, the job's activation is registered here, and the handler
//! runs inside that activation's scope. When the handler sends a terminal command for that
//! job itself ([`CamundaClient::complete_job`], [`CamundaClient::fail_job`] or
//! [`CamundaClient::throw_job_error`]), the command is recorded right before the request is
//! dispatched (after authentication and the pre-send checks), so "sent" covers a succeeded,
//! rejected or unknown outcome, but not a command that never left the client. The worker
//! consults the ledger before its automatic command and skips it when one was recorded.
//!
//! Each activation keeps its own state: overlapping activations of the same job key (a
//! reactivation while an earlier handler still runs) never inherit each other's commands.
//! A command sent from inside an activation's scope is recorded on that activation only;
//! one sent from outside any scope (e.g. a task the handler spawned) is recorded on every
//! activation of the key running at that moment, and never on later ones.
//!
//! [`CamundaClient::complete_job`]: super::client::CamundaClient::complete_job
//! [`CamundaClient::fail_job`]: super::client::CamundaClient::fail_job
//! [`CamundaClient::throw_job_error`]: super::client::CamundaClient::throw_job_error

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// A terminal job command a handler sent itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TerminalCommand {
    Complete,
    Fail,
    ThrowError,
}

/// Process-wide activation ids, unique across ledgers.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

tokio::task_local! {
    /// The activation whose handler is running in the current task.
    static CURRENT: u64;
}

/// Live activations per job key, each with the command recorded for it.
type Entries = HashMap<String, HashMap<u64, Option<TerminalCommand>>>;

/// Shared by every clone of a client. Only registered job keys are recorded, so commands
/// sent outside a worker never grow it.
#[derive(Debug, Clone, Default)]
pub(crate) struct CommandLedger {
    entries: Arc<Mutex<Entries>>,
}

impl CommandLedger {
    fn lock(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Register a running activation of `job_key`; dropping the guard unregisters it.
    pub(crate) fn register(&self, job_key: &str) -> Activation {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        self.lock()
            .entry(job_key.to_string())
            .or_default()
            .insert(id, None);
        Activation {
            ledger: self.clone(),
            job_key: job_key.to_string(),
            id,
        }
    }

    /// Prepare to record `command` for `job_key`, capturing the calling task's activation
    /// scope. Call [`PendingCommand::record`] right before the request is dispatched.
    pub(crate) fn pending(&self, job_key: &str, command: TerminalCommand) -> PendingCommand {
        PendingCommand {
            ledger: self.clone(),
            job_key: job_key.to_string(),
            command,
            scope: CURRENT.try_with(|id| *id).ok(),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
}

/// A handler's terminal command, recorded once it is about to be dispatched.
#[derive(Debug, Clone)]
pub(crate) struct PendingCommand {
    ledger: CommandLedger,
    job_key: String,
    command: TerminalCommand,
    scope: Option<u64>,
}

impl PendingCommand {
    /// Record the command: on the scoped activation if it is a live activation of this
    /// job key, otherwise on every live activation of the key. Idempotent.
    pub(crate) fn record(&self) {
        let mut entries = self.ledger.lock();
        let Some(activations) = entries.get_mut(&self.job_key) else {
            return;
        };
        match self.scope.and_then(|id| activations.get_mut(&id)) {
            Some(sent) => {
                sent.get_or_insert(self.command);
            }
            None => {
                for sent in activations.values_mut() {
                    sent.get_or_insert(self.command);
                }
            }
        }
    }
}

/// A registered activation. Dropping it removes it from the ledger.
#[derive(Debug)]
pub(crate) struct Activation {
    ledger: CommandLedger,
    job_key: String,
    id: u64,
}

impl Activation {
    /// Run `fut` (the handler) inside this activation's scope.
    pub(crate) async fn scope<F: Future>(&self, fut: F) -> F::Output {
        CURRENT.scope(self.id, fut).await
    }

    /// The terminal command the handler sent for this job, if any.
    pub(crate) fn terminal_command_sent(&self) -> Option<TerminalCommand> {
        self.ledger
            .lock()
            .get(&self.job_key)
            .and_then(|a| a.get(&self.id).copied().flatten())
    }
}

impl Drop for Activation {
    fn drop(&mut self) {
        let mut entries = self.ledger.lock();
        if let Some(activations) = entries.get_mut(&self.job_key) {
            activations.remove(&self.id);
            if activations.is_empty() {
                entries.remove(&self.job_key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn records_only_registered_keys_and_cleans_up() {
        let ledger = CommandLedger::default();
        ledger.pending("1", TerminalCommand::Fail).record();
        let a = ledger.register("1");
        assert_eq!(a.terminal_command_sent(), None);
        a.scope(async {
            ledger.pending("1", TerminalCommand::Fail).record();
            ledger.pending("1", TerminalCommand::Complete).record();
        })
        .await;
        assert_eq!(a.terminal_command_sent(), Some(TerminalCommand::Fail));
        drop(a);
        assert!(ledger.is_empty());
    }

    /// An activation registered after another's command does not inherit it, and a scoped
    /// command marks only its own activation.
    #[tokio::test]
    async fn overlapping_activations_are_isolated() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1");
        a.scope(async { ledger.pending("1", TerminalCommand::Fail).record() })
            .await;
        let b = ledger.register("1");
        assert_eq!(a.terminal_command_sent(), Some(TerminalCommand::Fail));
        assert_eq!(
            b.terminal_command_sent(),
            None,
            "a reactivation starts clean"
        );
        drop(a);
        assert_eq!(
            b.terminal_command_sent(),
            None,
            "a's exit does not leak into b"
        );
        b.scope(async { ledger.pending("1", TerminalCommand::Complete).record() })
            .await;
        assert_eq!(b.terminal_command_sent(), Some(TerminalCommand::Complete));
        drop(b);
        assert!(ledger.is_empty());
    }

    /// A command from outside any scope marks the activations live at that moment only.
    #[tokio::test]
    async fn an_unscoped_command_marks_live_activations_only() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1");
        let pending = ledger.pending("1", TerminalCommand::Complete);
        pending.record();
        let b = ledger.register("1");
        assert_eq!(a.terminal_command_sent(), Some(TerminalCommand::Complete));
        assert_eq!(b.terminal_command_sent(), None);
    }

    /// Preparing a command records nothing: only dispatch does.
    #[tokio::test]
    async fn pending_records_nothing_until_dispatch() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1");
        let _pending = a
            .scope(async { ledger.pending("1", TerminalCommand::Fail) })
            .await;
        assert_eq!(a.terminal_command_sent(), None);
    }
}
