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

/// Live activations per job key, each with the commands recorded for it (by pending
/// command id, in record order). Each command owns its own entry, so reverting one never
/// erases another's.
type Entries = HashMap<String, HashMap<u64, Vec<(u64, TerminalCommand)>>>;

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
            .insert(id, Vec::new());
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
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            scope: CURRENT.try_with(|id| *id).ok(),
            state: Mutex::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
}

/// A handler's terminal command, recorded once it is about to be dispatched.
///
/// The activations it marks are fixed at the first [`record`](Self::record): a retry never
/// marks an activation that started after the first dispatch. Marks stay provisional until
/// an attempt may have reached the server; [`discard`](Self::discard) reverts them after a
/// known pre-send failure.
#[derive(Debug)]
pub(crate) struct PendingCommand {
    ledger: CommandLedger,
    job_key: String,
    command: TerminalCommand,
    /// Identifies this command's own marks in the ledger.
    id: u64,
    scope: Option<u64>,
    state: Mutex<PendingState>,
}

#[derive(Debug, Default)]
struct PendingState {
    /// The activations targeted, fixed at the first record.
    targets: Option<Vec<u64>>,
    /// Activations this command marked (and may unmark).
    marked: Vec<u64>,
    /// An attempt may have reached the server: marks are permanent.
    confirmed: bool,
}

impl PendingCommand {
    fn state(&self) -> std::sync::MutexGuard<'_, PendingState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record the command right before an attempt is dispatched: on the scoped activation
    /// if it is a live activation of this job key, otherwise on every activation of the key
    /// live at the first record. Idempotent.
    pub(crate) fn record(&self) {
        let mut state = self.state();
        let mut entries = self.ledger.lock();
        let Some(activations) = entries.get_mut(&self.job_key) else {
            state.targets.get_or_insert_with(Vec::new);
            return;
        };
        let targets = state
            .targets
            .get_or_insert_with(
                || match self.scope.filter(|id| activations.contains_key(id)) {
                    Some(id) => vec![id],
                    None => activations.keys().copied().collect(),
                },
            )
            .clone();
        for id in targets {
            if let Some(sent) = activations.get_mut(&id) {
                if !sent.iter().any(|(cid, _)| *cid == self.id) {
                    sent.push((self.id, self.command));
                    state.marked.push(id);
                }
            }
        }
    }

    /// The attempt may have reached the server (succeeded, rejected or unknown outcome):
    /// keep the marks.
    pub(crate) fn confirm(&self) {
        self.state().confirmed = true;
    }

    /// The attempt is known not to have been applied (e.g. the connection was refused):
    /// revert this command's marks, unless an earlier attempt may have reached the server.
    pub(crate) fn discard(&self) {
        let mut state = self.state();
        if state.confirmed {
            return;
        }
        let mut entries = self.ledger.lock();
        if let Some(activations) = entries.get_mut(&self.job_key) {
            for id in state.marked.drain(..) {
                if let Some(sent) = activations.get_mut(&id) {
                    sent.retain(|(cid, _)| *cid != self.id);
                }
            }
        } else {
            state.marked.clear();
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
            .and_then(|a| a.get(&self.id))
            .and_then(|sent| sent.first().map(|(_, c)| *c))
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

    /// A retry marks only the activations live at the first dispatch, never a reactivation
    /// that started between attempts.
    #[tokio::test]
    async fn a_retry_does_not_mark_a_later_reactivation() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1");
        let pending = ledger.pending("1", TerminalCommand::Complete);
        pending.record();
        drop(a);
        let b = ledger.register("1");
        pending.record();
        assert_eq!(b.terminal_command_sent(), None);

        // Scoped variant: the scope's activation ended, a reactivation is live at retry.
        let c = ledger.register("2");
        let pending = c
            .scope(async { ledger.pending("2", TerminalCommand::Fail) })
            .await;
        pending.record();
        drop(c);
        let d = ledger.register("2");
        pending.record();
        assert_eq!(d.terminal_command_sent(), None);
    }

    /// A retry also never marks a reactivation when nothing was live at the first dispatch.
    #[tokio::test]
    async fn a_retry_with_no_initial_targets_marks_nothing() {
        let ledger = CommandLedger::default();
        let pending = ledger.pending("1", TerminalCommand::Complete);
        pending.record();
        let a = ledger.register("1");
        pending.record();
        assert_eq!(a.terminal_command_sent(), None);
    }

    /// A pre-send failure reverts the marks; one after a possibly-applied attempt does not.
    #[tokio::test]
    async fn discard_reverts_only_unconfirmed_marks() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1");
        let pending = a
            .scope(async { ledger.pending("1", TerminalCommand::Fail) })
            .await;
        pending.record();
        pending.discard();
        assert_eq!(a.terminal_command_sent(), None);
        pending.record();
        pending.confirm();
        pending.record();
        pending.discard();
        assert_eq!(a.terminal_command_sent(), Some(TerminalCommand::Fail));
    }

    /// Discarding never clears a mark another command set.
    #[tokio::test]
    async fn discard_keeps_other_commands_marks() {
        let ledger = CommandLedger::default();
        let a = ledger.register("1");
        let first = ledger.pending("1", TerminalCommand::Complete);
        first.record();
        first.confirm();
        let second = ledger.pending("1", TerminalCommand::Fail);
        second.record();
        second.discard();
        assert_eq!(a.terminal_command_sent(), Some(TerminalCommand::Complete));
    }

    /// A records first, B records and succeeds, then A fails before sending: B's mark stays.
    #[tokio::test]
    async fn discard_after_a_later_command_confirms_keeps_its_mark() {
        let ledger = CommandLedger::default();
        let act = ledger.register("1");
        let a = ledger.pending("1", TerminalCommand::Complete);
        let b = ledger.pending("1", TerminalCommand::Fail);
        a.record();
        b.record();
        b.confirm();
        a.discard();
        assert_eq!(act.terminal_command_sent(), Some(TerminalCommand::Fail));
        drop(act);
        assert!(ledger.is_empty());
    }
}
